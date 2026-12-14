//! Performance integration tests: stream large payloads through the proxy
//! and a TCP echo target, measuring end-to-end throughput.
//!
//! The asserted floor is deliberately conservative so the test fails only
//! on nasty regresions, and ideally not on machine performance variance.
//! Needs `--release` for meaningful numbers.
//!
//! The measured throughput is printed to stdout, which `cargo test` captures
//! by default. To see it, run:
//!
//! cargo test --test perf -- --nocapture

use http_body_util::{BodyExt, Full};
use httpstream2tcp::echo;
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Payload size: 64 MiB. Large enough to eliminate timing noise, small
/// enough to stay comfortable in debug builds.
const PAYLOAD_MIB: usize = 64;
const CHUNK: usize = 64 * 1024;

/// Throughput floor in bytes/sec. A healthy debug build on loopback clears
/// this comfortably (measured ~2 GiB/s); it fails only on real regressions.
const MIN_THROUGHPUT_BPS: u64 = 200 * 1024 * 1024; // 200MB/s

async fn spawn_server(target: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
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
                        service_fn(move |req| echo(req, target, peer_addr, false)),
                    )
                    .await;
            });
        }
    });
    addr
}

/// TCP target that echoes everything back, reading/writing in `CHUNK`-sized
/// buffers (mirroring the proxy's own 32 KiB read capacity).
async fn spawn_tcp_echo_target() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        loop {
            let mut buf = vec![0u8; CHUNK];
            match socket.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if socket.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    addr
}

#[tokio::test]
async fn streams_64mib_with_acceptable_throughput() {
    let mut payload = vec![0u8; PAYLOAD_MIB * 1024 * 1024];
    rand::fill(&mut payload[..]);

    let target = spawn_tcp_echo_target().await;
    let server = spawn_server(target).await;

    let start = Instant::now();

    let stream = TcpStream::connect(server).await.unwrap();
    let (mut io, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let conn_task = tokio::spawn(async move { conn.await.ok() });

    let req = hyper::Request::builder()
        .method(hyper::Method::PUT)
        .uri("/stream")
        .body(Full::new(Bytes::from(payload.clone())))
        .unwrap();
    let resp = io.send_request(req).await.unwrap();
    assert_eq!(resp.status(), hyper::StatusCode::OK);

    let echoed = resp.into_body().collect().await.unwrap().to_bytes();
    let elapsed = start.elapsed();

    // The echo target must return every byte, in order.
    assert_eq!(
        echoed.len(),
        payload.len(),
        "echoed length {} != sent length {}",
        echoed.len(),
        payload.len()
    );
    assert_eq!(echoed, Bytes::from(payload.clone()), "payload mismatch");

    // Throughput counts both directions (sent + echoed)
    let total_bytes = 2 * payload.len() as u64;
    let bps = total_bytes as f64 / elapsed.as_secs_f64();

    println!(
        "throughput: {:.1} MiB/s ({} MiB over {:.3}s, debug={} build profile)",
        bps / (1024.0 * 1024.0),
        PAYLOAD_MIB,
        elapsed.as_secs_f64(),
        cfg!(debug_assertions),
    );

    conn_task.abort();

    assert!(
        (bps as u64) >= MIN_THROUGHPUT_BPS,
        "throughput {bps:.0} B/s below floor {MIN_THROUGHPUT_BPS} B/s"
    );
}
