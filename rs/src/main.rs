use std::net::SocketAddr;

use anyhow::{Context, Result};
use dockfly::api::{self, AppState};
use dockfly::config::Config;
use tokio::signal::unix::{SignalKind, signal};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_max_level(tracing::Level::INFO).init();
    if let Err(e) = run().await {
        tracing::error!("dockfly exited with an error: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let config = Config::from_env()?;
    let listen = config.listen;
    let setup_file = config.data_dir.join("setup-token");
    let state = AppState::open(config).await?;
    // Fresh install: creating the administrator requires this code, which only
    // someone with access to the server can see.
    let token = state.prepare_setup_token().await.context("preparing the setup code")?;
    if !token.is_empty() {
        tracing::warn!(also_in = %setup_file.display(), "fresh install: use the setup code {token} to create the administrator");
    }
    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    tracing::info!(%listen, "dockfly listening");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await?;
    tracing::info!("dockfly stopped");
    Ok(())
}

async fn shutdown() {
    let (mut int, mut term) = (
        signal(SignalKind::interrupt()).expect("SIGINT handler"),
        signal(SignalKind::terminate()).expect("SIGTERM handler"),
    );
    tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
}
