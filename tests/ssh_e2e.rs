//! End-to-end test: a real SSH session tunneled through the httpstream2tcp
//! binary.
//!
//! Spawns the real binary via `CARGO_BIN_EXE_httpstream2tcp`, tunnels a russh SSH
//! client through its HTTP `/stream` endpoint to an in-memory ssh-test-server,
//! authenticates with a password, runs a command, and asserts the command's
//! stdout and exit status make it back. It proves the advertised use case
//! (SSH-over-HTTP) works against the real artifact.
//!
//! The HTTP tunnel bridge below is the Rust stand-in for curl's `-T .` in the README
//! The bridge hands russh an `AsyncRead + AsyncWrite` stream whose writes become
//! the HTTP request body (and thus the proxy's TCP target) and whose reads
//! come from the HTTP response body.

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::SinkExt;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame};
use hyper_util::rt::TokioIo;
use ssh_test_server::{SshExecuteContext, SshExecuteResult, SshServerBuilder, User};
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio::process::Command;

const TUNNEL_USER: &str = "tunneluser";
const TUNNEL_PASS: &str = "tunnelpass";
const TUNNEL_PROG: &str = "tunnel_check";
const TUNNEL_MARK: &str = "ssh-tunnel-ok";

/// russh client handler: accepts the test server's randomly-generated host key.
struct TestHandler;

#[async_trait]
impl russh::client::Handler for TestHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::key::PublicKey,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

/// Deterministic command registered with ssh-test-server.
fn tunnel_check(_context: &SshExecuteContext, _program: &str, _args: &[&str]) -> SshExecuteResult {
    SshExecuteResult::stdout(0, TUNNEL_MARK)
}

/// Open the httpstream2tcp HTTP tunnel and hand back a full-duplex stream.
///
/// This is the Rust equivalent of curl's -T .
async fn open_tunnel(httpstream_addr: SocketAddr) -> Result<DuplexStream> {
    let stream = TcpStream::connect(httpstream_addr)
        .await
        .context("connect to proxy")?;
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .context("http1 client handshake")?;
    // Drive the connection so request body and response body stream concurrently.
    tokio::spawn(async move {
        conn.await.ok();
    });

    let (mut tx, rx) = futures::channel::mpsc::channel::<anyhow::Result<Frame<Bytes>>>(16);
    let req = hyper::Request::builder()
        .method(hyper::Method::PUT)
        .uri("/stream")
        .body(StreamBody::new(rx))
        .context("build PUT request")?;
    let resp = send.send_request(req).await.context("send PUT request")?;
    anyhow::ensure!(
        resp.status() == hyper::StatusCode::OK,
        "proxy returned {}",
        resp.status()
    );
    let mut resp_body = resp.into_body();

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (mut server_read, mut server_write) = tokio::io::split(server_end);

    // russh writes -> HTTP request body -> httpstream2tcp -> TCP target
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match server_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let frame = Frame::data(Bytes::copy_from_slice(&buf[..n]));
                    if tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    // httpstream2tcp -> TCP target -> HTTP response body -> russh reads
    tokio::spawn(async move {
        while let Some(frame) = resp_body.frame().await {
            let Ok(frame) = frame else { break };
            let Ok(data) = frame.into_data() else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            if server_write.write_all(&data).await.is_err() {
                break;
            }
        }
        // server_write dropped here -> russh observes EOF on its read side.
    });

    Ok(client_end)
}

/// Pick a free loopback port (bind :0, read the port, release it).
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

#[tokio::test]
async fn ssh_through_httpstream2tcp_binary() -> Result<()> {
    // In-memory SSH target with a known user and a deterministic command.
    // Held for the test's lifetime; the server stops when it is dropped.
    let ssh = SshServerBuilder::default()
        .add_user(User::new(TUNNEL_USER, TUNNEL_PASS))
        .add_program(TUNNEL_PROG, Box::new(tunnel_check))
        .bind_addr("127.0.0.1")
        .run()
        .await
        .context("start ssh-test-server")?;

    // Spawn the real binary, forwarding to the SSH target.
    let httpstream_port = free_port();
    let httpstream_addr: SocketAddr = format!("127.0.0.1:{httpstream_port}")
        .parse()
        .expect("parse proxy addr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_httpstream2tcp"))
        .arg("-a")
        .arg("127.0.0.1")
        .arg("-p")
        .arg(httpstream_port.to_string())
        .arg("-c")
        .arg(ssh.addr())
        .kill_on_drop(true)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("spawn proxy binary")?;

    // Wait for httpstream2tcp to accept connections.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match TcpStream::connect(httpstream_addr).await {
            Ok(_) => break,
            Err(e) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = e;
            }
            Err(e) => return Err(e).context("proxy never came up"),
        }
    }

    // Tunnel a russh client through httpstream2tcp to the SSH target.
    let tunnel = open_tunnel(httpstream_addr).await?;
    let config = std::sync::Arc::new(russh::client::Config {
        inactivity_timeout: None,
        ..Default::default()
    });
    let mut handle = russh::client::connect_stream(config, tunnel, TestHandler)
        .await
        .expect("russh connect through tunnel");

    let authed = handle
        .authenticate_password(TUNNEL_USER, TUNNEL_PASS)
        .await
        .expect("password auth request");
    assert!(authed, "authentication was rejected by the server");

    let mut channel = handle
        .channel_open_session()
        .await
        .expect("open ssh session channel");
    channel.exec(true, TUNNEL_PROG).await.expect("exec command");

    // Read stdout until the command reports its exit status.
    let mut stdout = Vec::new();
    let mut exit_code = None;
    loop {
        let Some(msg) = channel.wait().await else {
            break;
        };
        match msg {
            russh::ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
            russh::ChannelMsg::ExitStatus { exit_status } => {
                exit_code = Some(exit_status);
                break;
            }
            _ => {}
        }
    }

    // Assert the command ran and its output round-tripped through the tunnel.
    let stdout_str = String::from_utf8_lossy(&stdout);
    assert!(
        stdout_str.contains(TUNNEL_MARK),
        "expected {TUNNEL_MARK:?} in stdout, got {stdout_str:?}"
    );
    assert_eq!(exit_code, Some(0), "unexpected exit code");

    // Clean up
    let _ = child.kill().await;
    let _ = child.wait().await;
    Ok(())
}
