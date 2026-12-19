// Shared by the integration tests; each test binary uses a different subset.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::Path;

use dockfly::api::{self, AppState};
use dockfly::config::Config;

pub const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0");

pub struct TestApp {
    pub base: String,
    /// Keeps cookies between requests, like a browser.
    pub client: reqwest::Client,
    pub dir: tempfile::TempDir,
}

/// Starts the app on 127.0.0.1:0 over a fresh temp data dir.
pub async fn start() -> TestApp {
    start_with(|_| {}, axum::Router::new()).await
}

/// Same, with extra `/api` routes (e.g. one that panics).
pub async fn start_with_routes(extra: axum::Router<AppState>) -> TestApp {
    start_with(|_| {}, extra).await
}

/// Same, but the data dir starts as a copy of the Go v0.9.0 fixture.
pub async fn start_seeded() -> TestApp {
    start_with(
        |dir| {
            for f in ["dockfly.db", "secret.key", "encryption.key"] {
                std::fs::copy(Path::new(FIXTURE).join(f), dir.join(f)).unwrap();
            }
        },
        axum::Router::new(),
    )
    .await
}

async fn start_with(seed: impl FnOnce(&Path), extra: axum::Router<AppState>) -> TestApp {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let cfg = Config {
        data_dir: dir.path().to_path_buf(),
        database_path: dir.path().join("dockfly.db"),
        listen: "127.0.0.1:0".parse().unwrap(),
        trusted_proxies: vec![],
    };
    let app = api::router_with(AppState::open(cfg).await.unwrap(), extra);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    TestApp {
        base: format!("http://{addr}"),
        client: reqwest::Client::builder()
            .cookie_store(true)
            .build()
            .unwrap(),
        dir,
    }
}
