use anyhow::Context;
use clap::Parser;
use futures::{SinkExt, StreamExt, channel::mpsc};
use http_body_util::StreamBody;
use http_body_util::{BodyExt, Empty, combinators::BoxBody};
use hyper::body::Body;
use hyper::body::{Bytes, Frame};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::ServerConfig;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_util::codec::{BytesCodec, FramedRead};

#[derive(Parser, Debug)]
#[clap(version = concat!(env!("CARGO_PKG_VERSION")))]
pub struct Args {
    #[clap(
        short,
        long,
        help = "Address to bind the server to.",
        default_value = "0.0.0.0"
    )]
    pub address: String,
    #[clap(short, long, help = "Port to listen on.", default_value = "3000")]
    pub port: u16,
    #[clap(
        short,
        long,
        help = "IP to connect to.",
        default_value = "127.0.0.1:22"
    )]
    pub client_address: String,
    #[clap(short, long, help = "Verbose mode.")]
    pub verbose: bool,
    #[clap(
        long,
        help = "Path to PEM-encoded certificate file. Requires --key.",
        requires = "key",
        conflicts_with = "certkey"
    )]
    pub cert: Option<PathBuf>,
    #[clap(
        long,
        help = "Path to PEM-encoded private key file. Requires --cert.",
        requires = "cert"
    )]
    pub key: Option<PathBuf>,
    #[clap(
        long,
        help = "Path to PEM file containing both certificate and private key in one file.",
        conflicts_with_all = ["cert", "key"]
    )]
    pub certkey: Option<PathBuf>,
}

/// Build a rustls `ServerConfig` from PEM cert + key files (separate or combined).
pub fn build_tls_config(
    cert_path: Option<&PathBuf>,
    key_path: Option<&PathBuf>,
    certkey_path: Option<&PathBuf>,
) -> anyhow::Result<ServerConfig> {
    let (certs, key) = if let Some(ck_path) = certkey_path {
        // Single file with both cert and key.
        // CertificateDer::pem_file_iter skips private keys automatically.
        let certs: Vec<_> = CertificateDer::pem_file_iter(ck_path)
            .with_context(|| format!("failed to open {}", ck_path.display()))?
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("failed to parse certificates from {}", ck_path.display()))?;

        if certs.is_empty() {
            anyhow::bail!("no certificate found in {}", ck_path.display());
        }

        // PrivateKeyDer::from_pem_file reads the first PKCS#1, PKCS#8, or SEC1 key
        // and skips certificate blocks automatically.
        let key = PrivateKeyDer::from_pem_file(ck_path)
            .with_context(|| format!("failed to load private key from {}", ck_path.display()))?;

        (certs, key)
    } else if let (Some(c_path), Some(k_path)) = (cert_path, key_path) {
        // Separate cert and key files.
        let certs: Vec<_> = CertificateDer::pem_file_iter(c_path)
            .with_context(|| format!("failed to open {}", c_path.display()))?
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("failed to parse certificates from {}", c_path.display()))?;

        if certs.is_empty() {
            anyhow::bail!("no certificate found in {}", c_path.display());
        }

        let key = PrivateKeyDer::from_pem_file(k_path)
            .with_context(|| format!("failed to load private key from {}", k_path.display()))?;

        (certs, key)
    } else {
        anyhow::bail!("no TLS configuration provided");
    };

    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(config)
}

pub async fn echo(
    req: Request<hyper::body::Incoming>,
    client_addr: SocketAddr,
    peer_addr: SocketAddr,
    verbose: bool,
) -> anyhow::Result<Response<impl Body<Data = Bytes, Error = anyhow::Error>>> {
    println!(
        "[+] {} to {} from {:?}",
        req.method(),
        req.uri().path(),
        peer_addr
    );
    match (req.method(), req.uri().path()) {
        (&Method::PUT, "/stream") => {
            let s = match TcpStream::connect(client_addr).await {
                Err(e) => {
                    eprintln!("[!] connection to {:?} failed: {:?}", client_addr, e);
                    let mut failed = Response::new(empty());
                    *failed.status_mut() = StatusCode::BAD_GATEWAY;
                    return Ok(failed);
                }
                Ok(s) => s,
            };
            let _ = s.set_nodelay(true);
            let (s_read, mut s_write) = s.into_split();

            let mut req_body = req.into_body();
            tokio::task::spawn(async move {
                while let Some(frame) = req_body.frame().await {
                    if frame.is_err() {
                        if verbose {
                            println!("[.] Ending client body read task");
                        }
                        break;
                    }

                    // Trailers carry no data.
                    let data = match frame.unwrap().into_data() {
                        Err(_) => continue,
                        Ok(data) => data,
                    };

                    if data.is_empty() {
                        continue;
                    }

                    if verbose {
                        println!("-> {:?}", data);
                    }

                    if let Err(e) = s_write.write_all(&data).await {
                        eprintln!("[!] write to {:?} failed: {:?}", client_addr, e);
                        break;
                    }
                }
            });

            let (mut res_body_tx, res_body_rx) =
                mpsc::channel::<Result<Frame<Bytes>, anyhow::Error>>(1);

            tokio::task::spawn(async move {
                let mut server_stream = FramedRead::with_capacity(s_read, BytesCodec::new(), 32768)
                    .map(|i| match i {
                        Ok(i) => {
                            if verbose {
                                println!("<- {:?}", i);
                            }
                            Ok(Ok(Frame::data(i.freeze())))
                        }
                        Err(e) => {
                            eprintln!("[!] failed to read from socket; error={e}");
                            // Report the socket error to the client rather than
                            // ending the response.
                            Ok(Err(anyhow::format_err!(
                                "destination socket read failed: {e}",
                                e = e,
                            )))
                        }
                    });

                res_body_tx.send_all(&mut server_stream).await
            });

            let stream_body = StreamBody::new(res_body_rx);
            let resp = Response::builder().body(BoxBody::new(stream_body))?;

            Ok(resp)
        }

        // Return 404 Not Found for other routes.
        _ => {
            let mut not_found = Response::new(empty());
            *not_found.status_mut() = StatusCode::NOT_FOUND;
            Ok(not_found)
        }
    }
}

fn empty() -> BoxBody<Bytes, anyhow::Error> {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

/// Run the server. Parse CLI args, set up TLS if requested, and serve
/// connections until the process exits.
pub async fn run() -> std::io::Result<()> {
    let args = Args::parse();

    // Build TLS config if any cert/key options were provided.
    let tls_acceptor: Option<Arc<TlsAcceptor>> = if args.cert.is_some() || args.certkey.is_some() {
        let config =
            match build_tls_config(args.cert.as_ref(), args.key.as_ref(), args.certkey.as_ref()) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[!] Failed to build TLS config: {e:#}");
                    std::process::exit(1);
                }
            };
        let acceptor = TlsAcceptor::from(Arc::new(config));
        println!("[.] TLS enabled");
        println!("[.] Listening on https://{}:{}", args.address, args.port);
        Some(Arc::new(acceptor))
    } else {
        println!("[.] TLS disabled (cleartext)");
        println!("[.] Listening on http://{}:{}", args.address, args.port);
        None
    };

    println!("[.] Will connect to {}", args.client_address);

    let bind_address: Ipv4Addr = args
        .address
        .parse()
        .expect("[!] Error parsing bind address");
    let addr = SocketAddr::from((bind_address, args.port));
    let client_addr: SocketAddr = args
        .client_address
        .parse()
        .expect("[!] Error parsing client address:port");
    let listener = TcpListener::bind(addr).await?;

    // Continuously accept incoming connections
    loop {
        let (stream, _) = match listener.accept().await {
            Err(e) => {
                eprintln!("[!] accept failed: {:?}", e);
                continue;
            }
            Ok(accepted) => accepted,
        };
        let peer_addr = match stream.peer_addr() {
            Err(e) => {
                eprintln!("[!] peer_addr failed: {:?}", e);
                continue;
            }
            Ok(peer_addr) => peer_addr,
        };
        let _ = stream.set_nodelay(true);

        // If TLS is configured, perform the handshake in a spawned task before serving.
        if let Some(acceptor) = tls_acceptor.clone() {
            tokio::task::spawn(async move {
                let tls_stream = match acceptor.accept(stream).await {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[!] TLS handshake failed from {peer_addr:?}: {e:?}");
                        return;
                    }
                };
                let io = TokioIo::new(tls_stream);
                if let Err(err) = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req| echo(req, client_addr, peer_addr, args.verbose)),
                    )
                    .await
                {
                    eprintln!("[!] Error serving connection: {err:?}");
                }
            });
            continue;
        }

        let io = TokioIo::new(stream);

        // Spawn a tokio task to serve multiple connections concurrently
        tokio::task::spawn(async move {
            if let Err(err) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| echo(req, client_addr, peer_addr, args.verbose)),
                )
                .await
            {
                eprintln!("[!] Error serving connection: {:?}", err);
            }
        });
    }
}
