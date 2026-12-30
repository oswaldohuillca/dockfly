use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::routing::get;
use dockfly::serve::{raise_nofile_limit, serve};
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

#[test]
fn the_open_files_limit_is_raised_to_the_hard_one() {
    let get = || {
        let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) }, 0);
        l
    };
    let hard = get().rlim_max;
    let low = libc::rlimit { rlim_cur: hard / 2, rlim_max: hard };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
    raise_nofile_limit();
    assert_eq!(get().rlim_cur, hard);
}

#[test]
fn a_taken_panel_port_stops_the_process_before_the_proxy_starts() {
    let (panel, http) = (std::net::TcpListener::bind("127.0.0.1:0").unwrap(), std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_dockfly"))
        .env("DOCKFLY_DATA_DIR", dir.path())
        .env("DOCKFLY_LISTEN", panel.local_addr().unwrap().to_string())
        // Taken too: starting the proxy would report it.
        .env("DOCKFLY_HTTP_ADDR", http.local_addr().unwrap().to_string())
        .env("DOCKFLY_HTTPS_ADDR", "127.0.0.1:0")
        // Never the machine's Docker, unless DOCKFLY_DOCKER_TESTS=1.
        .env(
            "DOCKFLY_DOCKER_SOCKET",
            match std::env::var("DOCKFLY_DOCKER_TESTS").as_deref() {
                Ok("1") => "/var/run/docker.sock".into(),
                _ => dir.path().join("no-docker.sock").display().to_string(),
            },
        )
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{log}");
    assert!(log.contains("listening on 127.0.0.1"), "{log}");
    assert!(!log.contains("Cannot start the proxy"), "{log}");
}
