use std::sync::Arc;

use anyhow::{Context, Result};
use dockfly::acme::{AcmeIssuer, DnsFactory, directory_url};
use dockfly::api::{self, AppState};
use dockfly::config::Config;
use dockfly::serve::{HEADER_TIMEOUT, SHUTDOWN_GRACE, raise_nofile_limit, serve};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_max_level(tracing::Level::INFO).init();
    // The proxy the builds go through, in its own container: no configuration, no database.
    if std::env::args().nth(1).as_deref() == Some("egress") {
        // Go's ":3128": both IPv6 and IPv4, or IPv4 alone where IPv6 is off.
        let port = dockfly::egress::PORT;
        let served = match dockfly::egress::serve(&format!("[::]:{port}")).await {
            Err(_) => dockfly::egress::serve(&format!("0.0.0.0:{port}")).await,
            served => served,
        };
        if let Err(e) = served {
            tracing::error!("egress proxy: {e:#}");
        }
        std::process::exit(1);
    }
    if let Err(e) = run().await {
        tracing::error!("dockfly exited with an error: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    dockfly::install_crypto_provider();
    raise_nofile_limit();
    let config = Config::from_env()?;
    let listen = config.listen;
    let setup_file = config.data_dir.join("setup-token");
    let state = AppState::open(config).await?;
    if let Some(docker) = &state.docker {
        let me = docker.self_info().await;
        // Builds reach the internet only through a proxy that blocks internal addresses (cloud
        // metadata, the host, the local network).
        if let Some(build) = &state.build_container
            && !state.config.build_egress_open
        {
            let proxy = match &me {
                Some(me) => dockfly::egress::start(docker, &me.image).await,
                None => Err(anyhow::anyhow!("Dockfly is not running in a container")),
            };
            match proxy {
                Ok(url) => build.set_egress(dockfly::egress::NETWORK, url),
                Err(e) => tracing::warn!(reason = %format!("{e:#}"), "builds will have unrestricted network access"),
            }
        }
        if let Some(me) = me {
            let _ = state.self_image.set(me.image);
        }
    }
    state.prepare().await.context("applying the configuration")?;
    // Before the proxy and ACME: a taken port must end the process with no order started.
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    let static_listener = state.bind_static().await?;
    if state.config.proxy {
        let http = reqwest::Client::new();
        let dns: DnsFactory = {
            let (st, http) = (state.clone(), http.clone());
            Arc::new(move |code| dockfly::acme::dns::provider(code, &st.dns_env(code), http.clone()))
        };
        let issuer = AcmeIssuer::new(
            directory_url(),
            &state.config.acme_email,
            state.config.data_dir.join("acme-account.json"),
            state.shared.challenges.clone(),
            dns,
            http,
        );
        state.start_proxy(Arc::new(issuer))?;
    } else {
        tracing::info!("Proxy disabled (DOCKFLY_PROXY=off): routes are computed but not served");
    }
    // Fresh install: creating the administrator requires this code, which only
    // someone with access to the server can see.
    let token = state.prepare_setup_token().await.context("preparing the setup code")?;
    if !token.is_empty() {
        tracing::warn!(also_in = %setup_file.display(), "fresh install: use the setup code {token} to create the administrator");
    }
    state.start_builds();
    let store = state.store.clone();
    let app = api::router(state.clone());
    tracing::info!(%listen, "dockfly listening");
    tracing::info!(listen = %state.config.static_addr, "static site server listening");
    // The panel and the proxy drain at the same time.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown().await;
        stop.send_replace(true);
    });
    let wait = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        let _ = rx.wait_for(|s| *s).await;
    };
    let drained = CancellationToken::new();
    let proxy = async {
        wait(stopped.clone()).await;
        state.stop_proxy().await;
        drained.cancel();
    };
    // The proxy keeps accepting requests while it drains, and the sites' go through the static
    // server: it stops after the proxy, in what is left of the same grace period.
    let sites = async {
        let deadline = async {
            wait(stopped.clone()).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        };
        tokio::select! {
            _ = state.serve_static(static_listener, drained.cancelled()) => {}
            _ = deadline => {}
        }
    };
    // Running builds are interrupted and waited for, as Go's `wg.Wait()`, within the same grace.
    let builds = async {
        wait(stopped.clone()).await;
        if tokio::time::timeout(SHUTDOWN_GRACE, state.builds.shutdown()).await.is_err() {
            tracing::warn!("some builds were still running after {SHUTDOWN_GRACE:?}");
        }
    };
    tokio::join!(
        serve(listener, app, wait(stopped.clone()), HEADER_TIMEOUT, SHUTDOWN_GRACE),
        sites,
        proxy,
        builds,
    );
    // Checkpoints the WAL, like Go's deferred Close.
    store.db().clone().close().await.context("closing the database")?;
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
