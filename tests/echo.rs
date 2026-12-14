//! End-to-end tests for `httpstream2tcp::echo`, driven through a real
//! hyper HTTP/1.1 server connection and hyper client.

use http_body_util::{BodyExt, Full};
use httpstream2tcp::echo;
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Bind a listener and serve `echo` (forwarding to `target`) in
/// the background. Returns the bound address.
async fn spawn_server(target: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap(); // pick a random high port
    let addr = listener.local_addr().unwrap();
    let peer_addr: SocketAddr = "127.0.0.1:1".parse().unwrap(); // not asserted on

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

/// Spawn a TCP target that echoes everything it receives.
async fn spawn_tcp_echo_target() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if socket.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    (addr, handle)
}

/// Send `PUT /stream` with `body` to the server at `server_addr`.
async fn put_stream(
    server_addr: SocketAddr,
    body: Bytes,
) -> hyper::Response<hyper::body::Incoming> {
    let stream = TcpStream::connect(server_addr).await.unwrap();
    let (mut io, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = hyper::Request::builder()
        .method(hyper::Method::PUT)
        .uri("/stream")
        .body(Full::new(body))
        .unwrap();
    io.send_request(req).await.unwrap()
}

#[tokio::test]
async fn unknown_route_returns_404() {
    // Target is irrelevant since the route check happens before any connection
    let unreachable: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let server_addr = spawn_server(unreachable).await;

    let mut stream = TcpStream::connect(server_addr).await.unwrap();
    stream
        .write_all(b"GET /weh HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf).await.unwrap();
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(response.starts_with("HTTP/1.1 404"), "got: {response}");
}

#[tokio::test]
async fn put_to_unreachable_target_returns_502() {
    let dead: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let server_addr = spawn_server(dead).await;

    let resp = put_stream(server_addr, Bytes::from_static(b"hello")).await;
    assert_eq!(resp.status(), hyper::StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn put_streams_data_to_tcp_target_and_back() {
    let (target_addr, _target_handle) = spawn_tcp_echo_target().await;
    let server_addr = spawn_server(target_addr).await;

    let mut bytes = vec![0u8; 1024]; // 1k of data
    rand::fill(&mut bytes[..]);
    let payload = bytes.to_vec();
    let resp = put_stream(server_addr, Bytes::from(payload.clone())).await;
    assert_eq!(resp.status(), hyper::StatusCode::OK);

    // The TCP echo target sends the same bytes back as the response body.
    let collected = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(collected, Bytes::from(payload));
}

#[tokio::test]
async fn put_with_wrong_method_returns_404() {
    let unreachable: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let server_addr = spawn_server(unreachable).await;

    let stream = TcpStream::connect(server_addr).await.unwrap();
    let mut stream = stream;
    stream
        .write_all(b"POST /stream HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf).await.unwrap();
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(response.starts_with("HTTP/1.1 404"), "got: {response}");
}
