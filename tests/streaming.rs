//! Tests for the async read/write data flows via httpstream2tcp
//! Spawns a simple tcp service and drives the service to test async
//! read/write (eg, write one packet, get many back)
//!
//!   * every uploaded byte is checked to reach the upstream TCP service
//!     verbatim
//!   * the upstream service can emit one, many, or coalesced responses per
//!     write, and they arrive over the HTTP response stream.
//!
use futures::{SinkExt, StreamExt, channel::mpsc};
use http_body_util::{BodyExt, StreamBody};
use httpstream2tcp::echo;
use hyper::body::{Bytes, Frame};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// A TCP service the test fully controls, standing in for a real upstream
/// (e.g. sshd).
struct TcpService {
    addr: SocketAddr,
    /// Bytes the service received from httpstream2tcp.
    received: mpsc::Receiver<Bytes>,
    /// Bytes to push back to httpstreamtcp (server-initiated data).
    inject: mpsc::Sender<Bytes>,
}

/// Spawn a controllable TCP service and return handles for observing what it
/// received and for injecting data to send back.
async fn spawn_tcp_service() -> TcpService {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // proxy -> service - the forwarded upload, which the test reads via `received`.
    let (received_tx, received_rx) = mpsc::channel::<Bytes>(16);
    // test -> service - bytes to push back to the proxy via `inject`.
    let (inject_tx, inject_rx) = mpsc::channel::<Bytes>(16);

    tokio::spawn(async move {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        let (socket_read, socket_write) = socket.into_split();

        // Record every byte the proxy forwards to us.
        tokio::spawn(async move {
            let mut socket_read = socket_read;
            let mut received_tx = received_tx;
            let mut buf = vec![0u8; 64 * 1024]; // 64k chunks
            loop {
                match socket_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if received_tx
                            .send(Bytes::copy_from_slice(&buf[..n]))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        // Push back whatever the test injects.
        tokio::spawn(async move {
            let mut socket_write = socket_write;
            let mut inject_rx = inject_rx;
            while let Some(data) = inject_rx.next().await {
                if socket_write.write_all(&data).await.is_err() {
                    break;
                }
            }
        });
    });

    TcpService {
        addr,
        received: received_rx,
        inject: inject_tx,
    }
}

/// Run the httpstream2tcp proxy (its `echo` handler) in the background,
/// forwarding every request to `upstream_addr`. Returns the proxy's address.
async fn spawn_httpstream2tcp(upstream_addr: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let httpstream_addr = listener.local_addr().unwrap();
    let peer_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |request| echo(request, upstream_addr, peer_addr, false)),
                    )
                    .await;
            });
        }
    });
    httpstream_addr
}

/// Read the tcp service's `received` channel, returning a vec, until
/// it holds at least `target_len` bytes.
async fn recv_until(received: &mut mpsc::Receiver<Bytes>, target_len: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let result = tokio::time::timeout(READ_TIMEOUT, async {
        while buf.len() < target_len {
            match received.next().await {
                Some(chunk) => buf.extend_from_slice(&chunk),
                None => break,
            }
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "timed out after {READ_TIMEOUT:?} waiting for the service to receive {target_len} bytes, got {}",
        buf.len()
    );

    buf
}

/// Read the HTTP response stream until it holds `target_len` bytes.
async fn read_response(response: &mut hyper::body::Incoming, target_len: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let result = tokio::time::timeout(READ_TIMEOUT, async {
        while buf.len() < target_len {
            match response.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        buf.extend_from_slice(&data);
                    }
                }
                _ => break,
            }
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "timed out after {READ_TIMEOUT:?} reading {target_len} response bytes, got {}",
        buf.len()
    );
    buf
}

#[tokio::test]
async fn scripted_write_response_sequence() {
    // The tcp service stands in for a real upstream (eg, sshd). The test
    // uses a scripted write/read sequence; after every write it requires the
    // service to have received exactly the uploaded bytes.
    let mut tcp_service = spawn_tcp_service().await;
    let httpstream_addr = spawn_httpstream2tcp(tcp_service.addr).await;

    // Streaming request body: stays open until we drop `upload_tx`
    let (mut upload_tx, upload_rx) = mpsc::channel::<Result<Frame<Bytes>, anyhow::Error>>(8);
    let upload_request = hyper::Request::builder()
        .method(hyper::Method::PUT)
        .uri("/stream")
        .body(StreamBody::new(upload_rx))
        .unwrap();

    let httpstream_socket = TcpStream::connect(httpstream_addr).await.unwrap();
    let (mut http_sender, http_conn) =
        hyper::client::conn::http1::handshake(TokioIo::new(httpstream_socket))
            .await
            .unwrap();
    tokio::spawn(async move {
        http_conn.await.ok();
    });

    let proxy_response = http_sender.send_request(upload_request).await.unwrap();
    assert_eq!(proxy_response.status(), hyper::StatusCode::OK);
    let mut response_stream = proxy_response.into_body();

    // Write 'hello' -> receive 'hello response'.
    let mut payload = Bytes::from("hello");
    upload_tx
        .send(Ok(Frame::data(payload.clone())))
        .await
        .unwrap();

    assert_eq!(
        recv_until(&mut tcp_service.received, payload.len()).await,
        payload,
        "service did not receive 'hello' verbatim"
    );

    tcp_service
        .inject
        .send(Bytes::from("hello response"))
        .await
        .unwrap();
    let got = read_response(&mut response_stream, b"hello response".len()).await;
    assert_eq!(got, b"hello response".to_vec(), "expected 'hello response'");

    // Write 'hello two' -> receive three separate responses.
    payload = Bytes::from("hello two");
    upload_tx
        .send(Ok(Frame::data(payload.clone())))
        .await
        .unwrap();
    assert_eq!(
        recv_until(&mut tcp_service.received, payload.len()).await,
        payload,
        "service did not receive 'hello two' verbatim"
    );

    tcp_service
        .inject
        .send(Bytes::from("hello two response one"))
        .await
        .unwrap();
    tcp_service
        .inject
        .send(Bytes::from("hello two response two"))
        .await
        .unwrap();
    tcp_service
        .inject
        .send(Bytes::from("hello two response three"))
        .await
        .unwrap();
    let three = b"hello two response onehello two response twohello two response three";
    let got = read_response(&mut response_stream, three.len()).await;
    assert_eq!(
        got,
        three.to_vec(),
        "expected the three 'hello two' responses"
    );

    // Write 'ok' then 'bye' -> receive one coalesced 'okbye'.
    let payload = b"okbye";
    upload_tx
        .send(Ok(Frame::data(Bytes::from("ok"))))
        .await
        .unwrap();
    upload_tx
        .send(Ok(Frame::data(Bytes::from("bye"))))
        .await
        .unwrap();

    assert_eq!(
        recv_until(&mut tcp_service.received, payload.len(),).await,
        payload,
        "service did not receive 'ok'+'bye' verbatim"
    );
    tcp_service.inject.send(Bytes::from("okbye")).await.unwrap();
    let got = read_response(&mut response_stream, b"okbye".len()).await;
    assert_eq!(got, b"okbye".to_vec(), "expected coalesced 'okbye'");
}
