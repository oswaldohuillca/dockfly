use std::sync::Arc;

use anyhow::{Context, Result};
use dockfly::acme::{AcmeIssuer, DnsFactory, directory_url};
use dockfly::api::{self, AppState};
use dockfly::config::Config;
use dockfly::docker::client::hostname;
use dockfly::docker::{Docker, SelfInfo};
use dockfly::dockerproxy::Proxy;
use dockfly::serve::{HEADER_TIMEOUT, SHUTDOWN_GRACE, raise_nofile_limit, serve};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::AbortHandle;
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
                Some(me) => dockfly::egress::start(docker, me).await,
                None => Err(anyhow::anyhow!("Dockfly is not running in a container")),
            };
            match proxy {
                Ok(url) => build.set_egress(dockfly::egress::NETWORK, url),
                Err(e) => tracing::warn!(reason = %format!("{e:#}"), "builds will have unrestricted network access"),
            }
        }
        ensure_network(docker, &state.config.docker_network).await;
        start_compose_proxy(&state, docker, me.as_ref()).await;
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
    state.start_monitors();
    if state.config.proxy {
        state.start_traffic();
    }
    // `run` sets the hooks too; set here first, so the jobs never run without them.
    let hooks: Arc<dyn dockfly::apps::Hooks> = Arc::new(state.clone());
    state.apps.set_hooks(hooks.clone());
    let mut loops = vec![
        spawn_loop("the deploy queue", state.apps.clone().run(hooks)),
        spawn_loop("the scheduled jobs", state.apps.clone().run_jobs()),
    ];
    if let Some(backups) = &state.db_backups {
        // Before the API serves: a backup it starts must not be taken for an interrupted one.
        backups.recover().await;
        loops.push(spawn_loop("the scheduled backups", backups.clone().run()));
    }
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
    // Running deployments and backups are cancelled and waited for in the same grace, then the
    // loops stop, as Go's context and `wg.Wait()`.
    let background = async {
        wait(stopped.clone()).await;
        let backups = async {
            if let Some(b) = &state.db_backups {
                b.shutdown().await;
            }
        };
        if tokio::time::timeout(SHUTDOWN_GRACE, async { tokio::join!(state.apps.shutdown(), backups) }).await.is_err() {
            tracing::warn!("some deployments or backups were still running after {SHUTDOWN_GRACE:?}");
        }
        loops.iter().for_each(AbortHandle::abort);
    };
    tokio::join!(
        serve(listener, app, wait(stopped.clone()), HEADER_TIMEOUT, SHUTDOWN_GRACE),
        sites,
        proxy,
        builds,
        background,
    );
    // Checkpoints the WAL, like Go's deferred Close.
    store.db().clone().close().await.context("closing the database")?;
    tracing::info!("dockfly stopped");
    Ok(())
}

/// Spawns a background loop; a panic in it is logged. The handle stops it at shutdown.
fn spawn_loop(name: &'static str, run: impl Future<Output = ()> + Send + 'static) -> AbortHandle {
    let task = tokio::spawn(run);
    let abort = task.abort_handle();
    tokio::spawn(async move {
        if let Err(e) = task.await
            && !e.is_cancelled()
        {
            tracing::error!("{name} stopped: {e}");
        }
    });
    abort
}

/// Creates Dockfly's network if it does not exist and connects Dockfly's own container to it: the
/// proxy (which runs inside) reaches the apps by their name on that network.
async fn ensure_network(docker: &Docker, network: &str) {
    if network.is_empty() {
        return;
    }
    match docker.ensure_self_network(network).await {
        Err(error) => {
            tracing::warn!(network, %error, "could not connect Dockfly to its network: the apps will not receive traffic")
        }
        Ok(true) => tracing::info!(network, "Dockfly connected to the apps network"),
        Ok(false) => {}
    }
}

/// Starts the Docker socket proxy with minimal permissions for the Compose helper (only if
/// Dockfly runs in Docker: the helper reaches the proxy over a per-run internal network).
async fn start_compose_proxy(state: &AppState, docker: &Docker, me: Option<&SelfInfo>) {
    if !state.config.compose_proxy {
        tracing::warn!("Docker proxy disabled: Compose apps have full access to Docker");
        return;
    }
    let (Some(me), Some(host)) = (me, hostname()) else {
        tracing::warn!("Dockfly is not running in Docker: Compose apps will have full access to Docker");
        return;
    };
    let proxy = Proxy::new(docker.clone(), me.mounts.clone(), state.config.docker_network.clone());
    state.apps.set_compose_proxy(Arc::new(proxy), host);
    state.apps.cleanup_proxy_networks().await;
    tracing::info!("Docker proxy for Compose active");
}

async fn shutdown() {
    let (mut int, mut term) = (
        signal(SignalKind::interrupt()).expect("SIGINT handler"),
        signal(SignalKind::terminate()).expect("SIGTERM handler"),
    );
    tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
}
