// Shared by the integration tests; each test binary uses a different subset.
#![allow(dead_code)]

pub mod capture;
pub mod fake_docker;
pub mod fake_git;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dockfly::acme::Issuer;
use dockfly::api::{self, AppState};
use dockfly::config::Config;
use dockfly::proxy::route::CertRequest;

pub const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0");

pub struct TestApp {
    pub base: String,
    /// Keeps cookies between requests, like a browser.
    pub client: reqwest::Client,
    pub dir: tempfile::TempDir,
    pub state: AppState,
    /// The proxy's ports (0 when the proxy is off).
    pub http_port: u16,
    pub https_port: u16,
    /// Stands in for Let's Encrypt.
    pub issuer: Arc<FakeIssuer>,
}

/// Records each order and fails it, so tests never contact Let's Encrypt.
#[derive(Default)]
pub struct FakeIssuer {
    pub calls: Mutex<Vec<CertRequest>>,
}

#[async_trait]
impl Issuer for FakeIssuer {
    async fn issue(&self, req: &CertRequest) -> anyhow::Result<(String, String)> {
        self.calls.lock().unwrap().push(req.clone());
        anyhow::bail!("fake issuer: no certificates in tests")
    }
}

/// Runs `first` until it makes a call whose path contains `what`, which `git` holds. Then starts
/// `second` and lets the call go when it has had time to get in between.
pub async fn while_held<A, B>(git: &fake_git::FakeGit, what: &'static str, first: impl Future<Output = A>, second: impl Future<Output = B>) -> (A, B) {
    let calls = || git.requests().iter().filter(|r| r.path.contains(what)).count();
    let before = calls();
    let held = || async {
        while calls() == before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    git.stall_calls(what);
    let second = async {
        held().await;
        second.await
    };
    let release = async {
        held().await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        git.release();
    };
    let all = async { tokio::join!(first, second, release) };
    let (a, b, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), all).await.expect("the held call goes on");
    (a, b)
}

/// The Docker socket for a test in `dir`: a missing one, so no test reaches the machine's Docker,
/// unless `DOCKFLY_DOCKER_TESTS=1`.
pub fn docker_socket(dir: &Path) -> String {
    if std::env::var("DOCKFLY_DOCKER_TESTS").is_ok_and(|v| v == "1") {
        return Config::default().docker_socket;
    }
    dir.join("no-docker.sock").display().to_string()
}

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Starts the app on 127.0.0.1:0 over a fresh temp data dir.
pub async fn start() -> TestApp {
    start_with(|_| {}, axum::Router::new(), axum::Router::new(), false, |_| {}).await
}

/// Same, with Docker played by `docker`.
pub async fn start_with_docker(docker: &fake_docker::FakeDocker) -> TestApp {
    let socket = docker.socket();
    start_configured(|c| c.docker_socket = socket).await
}

/// Same, with the config changed by `f`. With `proxy = true` the proxy listens on free ports.
pub async fn start_configured(f: impl FnOnce(&mut Config)) -> TestApp {
    start_with(|_| {}, axum::Router::new(), axum::Router::new(), false, f).await
}

/// Same, but the data dir starts as a copy of `src`.
pub async fn start_from_dir(src: &Path, f: impl FnOnce(&mut Config)) -> TestApp {
    let seed = |dir: &Path| copy_dir(src, dir);
    start_with(seed, axum::Router::new(), axum::Router::new(), false, f).await
}

pub fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dst.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), dst.join(e.file_name())).unwrap();
        }
    }
}

/// Same, with extra `/api` routes (e.g. one that panics).
pub async fn start_with_routes(extra: axum::Router<AppState>) -> TestApp {
    start_with(|_| {}, extra, axum::Router::new(), false, |_| {}).await
}

/// Same, with routes behind the session/role checks and public ones.
pub async fn start_with_authed_routes(
    public: axum::Router<AppState>,
    authed: axum::Router<AppState>,
) -> TestApp {
    start_with(|_| {}, public, authed, false, |_| {}).await
}

/// Same as `start`, but a fresh install that requires the setup code (written to `<dir>/setup-token`).
pub async fn start_with_setup_token() -> TestApp {
    start_with(|_| {}, axum::Router::new(), axum::Router::new(), true, |_| {}).await
}

/// Same, but the data dir starts as a copy of the Go v0.9.0 fixture.
pub async fn start_seeded() -> TestApp {
    start_seeded_with_authed_routes(axum::Router::new()).await
}

pub async fn start_seeded_with_authed_routes(authed: axum::Router<AppState>) -> TestApp {
    let seed = |dir: &Path| {
        for f in ["dockfly.db", "secret.key", "encryption.key"] {
            std::fs::copy(Path::new(FIXTURE).join(f), dir.join(f)).unwrap();
        }
    };
    start_with(seed, axum::Router::new(), authed, false, |_| {}).await
}

async fn start_with(
    seed: impl FnOnce(&Path),
    extra: axum::Router<AppState>,
    authed: axum::Router<AppState>,
    setup_token: bool,
    configure: impl FnOnce(&mut Config),
) -> TestApp {
    dockfly::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let mut cfg = Config {
        data_dir: dir.path().to_path_buf(),
        database_path: dir.path().join("dockfly.db"),
        listen: "127.0.0.1:0".parse().unwrap(),
        proxy: false,
        // No Docker unless a test brings the fake one or sets DOCKFLY_DOCKER_TESTS=1.
        docker_socket: docker_socket(dir.path()),
        ..Default::default()
    };
    let (mut http_port, mut https_port) = (free_port(), free_port());
    // Bound from the start, so no other test can take the port in between.
    let static_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    cfg.static_addr = static_listener.local_addr().unwrap().to_string();
    cfg.http_addr = format!("127.0.0.1:{http_port}");
    cfg.https_addr = format!("127.0.0.1:{https_port}");
    configure(&mut cfg);
    if !cfg.proxy {
        (http_port, https_port) = (0, 0);
    }
    let state = AppState::open(cfg).await.unwrap();
    state.prepare().await.unwrap();
    let sites = state.clone();
    tokio::spawn(async move { sites.serve_static(static_listener, std::future::pending()).await });
    state.start_builds();
    let issuer = Arc::new(FakeIssuer::default());
    if state.config.proxy {
        state.start_proxy(issuer.clone()).unwrap();
        let running = state.proxy.lock().unwrap().as_ref().is_some_and(|h| h.status().running);
        for port in [http_port, https_port].into_iter().filter(|_| running) {
            for _ in 0..200 {
                if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
    if setup_token {
        state.prepare_setup_token().await.unwrap();
    }
    let app = api::router_with_authed(state.clone(), extra, authed);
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
        state,
        http_port,
        https_port,
        issuer,
    }
}
