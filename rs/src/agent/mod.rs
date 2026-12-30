//! Dockfly on a remote server: its own proxy with its own certificates, the panel's use of its
//! Docker and the route push, all over the tunnel the agent opens towards the panel. If the
//! panel goes down, the server's apps keep serving.

pub mod api;
pub mod proxy;
pub mod wire;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::FutureExt;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio_util::sync::CancellationToken;

use crate::acme::{AcmeIssuer, DnsFactory, Issuer, directory_url};
use crate::docker::Docker;
use crate::tunnel::{Agent, Conn, Opener, TARGET_AGENT, TARGET_DOCKER, Targets};
use api::ApiState;
use proxy::Core;

/// No `Debug`: it holds the token.
pub struct Config {
    pub panel_url: String,
    pub token: String,
    pub version: String,
    pub docker: Docker,
    pub data_dir: PathBuf,
    /// The Dockfly network on this server; empty to skip it.
    pub network: String,
    pub http_addr: String,
    pub https_addr: String,
    pub acme_email: String,
    /// Whether to run the proxy (off in tests and development).
    pub proxy: bool,
}

pub use api::Info;

/// How long a connection of the agent API may take to send its request head.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs the agent until `stop` is cancelled.
pub async fn run(cfg: Config, stop: CancellationToken) -> Result<()> {
    run_with(cfg, stop, None).await
}

/// `run` with the certificate issuer chosen by the caller (tests); `None` is Let's Encrypt.
pub async fn run_with(cfg: Config, stop: CancellationToken, issuer: Option<Arc<dyn Issuer>>) -> Result<()> {
    if !cfg.network.is_empty()
        && let Err(e) = cfg.docker.ensure_self_network(&cfg.network).await
    {
        tracing::warn!(network = %cfg.network, "could not connect the agent to the apps network: {e}");
    }

    let core = Core::new(&cfg.data_dir);
    // Before the proxy and ACME start, so the first pass sees the real wanted list.
    core.load_saved();
    if cfg.proxy {
        let issuer = issuer.unwrap_or_else(|| lets_encrypt(&cfg, &core));
        core.start(&cfg.http_addr, &cfg.https_addr, issuer)?;
    }

    let router = api::router(ApiState {
        version: cfg.version.clone(),
        docker: cfg.docker.clone(),
        data_dir: cfg.data_dir.clone(),
        core: core.clone(),
    });
    let docker = cfg.docker.clone();
    let mut targets = Targets::new();
    let to_docker: Opener = Arc::new(move || {
        let d = docker.clone();
        async move { d.dial().await }.boxed()
    });
    targets.insert(TARGET_DOCKER.into(), to_docker);
    let to_agent: Opener = Arc::new(move || {
        let router = router.clone();
        async move {
            let (client, server) = tokio::io::duplex(64 * 1024);
            tokio::spawn(serve_api(server, router));
            Ok(Box::new(client) as Conn)
        }
        .boxed()
    });
    targets.insert(TARGET_AGENT.into(), to_agent);

    let tunnel = Agent { panel_url: cfg.panel_url, token: cfg.token, version: cfg.version, network: cfg.network, targets };
    tunnel.run(stop).await;
    core.shutdown().await;
    Ok(())
}

fn lets_encrypt(cfg: &Config, core: &Core) -> Arc<dyn Issuer> {
    crate::install_crypto_provider();
    // HTTP-01 only: Go's agent had no DNS providers either.
    let dns: DnsFactory = Arc::new(|code| Err(anyhow::anyhow!("DNS certificates are not available on agents ({code})")));
    Arc::new(AcmeIssuer::new(
        directory_url(),
        &cfg.acme_email,
        cfg.data_dir.join("acme-account.json"),
        core.shared.challenges.clone(),
        dns,
        reqwest::Client::new(),
    ))
}

/// Serves the agent API on one in-memory connection of the tunnel.
async fn serve_api(io: tokio::io::DuplexStream, router: axum::Router) {
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(HEADER_TIMEOUT);
    let _ = http.serve_connection(TokioIo::new(io), TowerToHyperService::new(router)).await;
}
