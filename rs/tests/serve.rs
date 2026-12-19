use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::routing::get;
use dockfly::serve::serve;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn start(header_timeout: Duration) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/ip", get(|ConnectInfo(a): ConnectInfo<SocketAddr>| async move { a.ip().to_string() }));
    tokio::spawn(serve(listener, app, std::future::pending(), header_timeout, Duration::from_secs(1)));
    addr
}

#[tokio::test]
async fn a_partial_header_is_closed_by_the_timeout() {
    let addr = start(Duration::from_millis(200)).await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /ip HTTP/1.1\r\nHost: x\r\n").await.unwrap(); // headers never finished
    let mut buf = Vec::new();
    let r = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    assert!(r.is_ok(), "server kept the half-open connection");
}

#[tokio::test]
async fn requests_see_the_peer_address() {
    let addr = start(Duration::from_secs(10)).await;
    dockfly::install_crypto_provider();
    let body = reqwest::get(format!("http://{addr}/ip")).await.unwrap().text().await.unwrap();
    assert_eq!(body, "127.0.0.1");
}
