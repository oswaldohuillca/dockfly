use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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

const USAGE: &str = "usage: dockfly [command]

Without a command, starts the panel.

  agent        connect this server to a panel
  backup       write a backup of the data directory
  restore      restore a backup on the next start
  deploy       publish a directory as a new deployment of a site
  reset-2fa    turn off a user's two-factor authentication
  healthcheck  exit 0 when the panel answers
  egress       the build proxy (run by Dockfly itself)
  self-update  the update helper (run by Dockfly itself)
  version      print the version
  help         print this text";

/// The first cleanup waits for the startup work; then once a day.
const CLEANUP_DELAY: Duration = Duration::from_secs(5 * 60);
const CLEANUP_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Build cache unused for longer than this is deleted (7 days).
const BUILD_CACHE_AGE: &str = "168h";

#[tokio::main]
async fn main() {
    // For when the panel is not available; read before the configuration, as Go. Before the
    // logger too, which writes to standard output, where `dockfly backup` writes the archive.
    if let Some(cmd @ ("backup" | "restore")) = std::env::args().nth(1).as_deref() {
        std::process::exit(backup_command(cmd, std::env::args().skip(2).collect()).await);
    }
    // The small subcommands, before the configuration and the logger (`self-update` has its own).
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("healthcheck") => {
            let listen = std::env::var("DOCKFLY_LISTEN").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| ":81".into());
            std::process::exit(dockfly::commands::healthcheck(&listen).await);
        }
        Some("reset-2fa") => std::process::exit(dockfly::commands::reset_2fa(rest).await),
        Some("deploy") => {
            std::process::exit(dockfly::cli::deploy(rest.to_vec(), &mut std::io::stdout(), &mut std::io::stderr()).await)
        }
        Some("self-update") => std::process::exit(dockfly::commands::self_update(rest).await),
        Some("version" | "--version" | "-V") => {
            println!("dockfly {}", dockfly::VERSION);
            std::process::exit(0);
        }
        Some("help" | "--help" | "-h") => {
            println!("{USAGE}");
            std::process::exit(0);
        }
        // Handled below, once the logger is up; no argument starts the panel.
        Some("agent" | "egress") | None => {}
        Some(other) => {
            eprintln!("unknown command {other:?}\n{USAGE}");
            std::process::exit(2);
        }
    }
    tracing_subscriber::fmt().with_max_level(dockfly::commands::log_level()).init();
    if args.first().map(String::as_str) == Some("agent") {
        std::process::exit(dockfly::commands::agent(rest).await);
    }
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
    match run().await {
        // 75 (EX_TEMPFAIL): Docker restarts the container with "unless-stopped" and "on-failure".
        Ok(true) => std::process::exit(75),
        Ok(false) => {}
        Err(e) => {
            tracing::error!("dockfly exited with an error: {e:#}");
            std::process::exit(1);
        }
    }
}

/// `dockfly backup [file]` (standard output by default) and `dockfly restore <file>`.
async fn backup_command(cmd: &str, args: Vec<String>) -> i32 {
    use dockfly::backup;
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let data_dir = PathBuf::from(env("DOCKFLY_DATA_DIR").unwrap_or_else(|| "/data".into()));
    if cmd == "restore" {
        let [file] = args.as_slice() else {
            eprintln!("usage: dockfly restore <backup.tar.gz>");
            return 2;
        };
        if env("DOCKFLY_DATABASE_URL").is_some() {
            eprintln!(
                "error: with DOCKFLY_DATABASE_URL the database is restored with your database server's own tools, and the data directory by hand"
            );
            return 1;
        }
        if let Err(e) = std::fs::create_dir_all(&data_dir) {
            eprintln!("{e}");
            return 1;
        }
        let f = match std::fs::File::open(file) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        return match tokio::task::spawn_blocking(move || backup::stage(std::io::BufReader::new(f), &data_dir)).await {
            Ok(Ok(m)) => {
                eprintln!(
                    "Backup from {} staged: it will be applied the next time Dockfly starts.",
                    m.created_at.0.format("%Y-%m-%d %H:%M")
                );
                0
            }
            Ok(Err(e)) => {
                eprintln!("error: {e}");
                1
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
    }
    // As `Config`: only SQLite, whose path may be given.
    let db = match env("DOCKFLY_DATABASE_URL") {
        Some(u) if u.contains("://") => {
            eprintln!("error: DOCKFLY_DATABASE_URL: only SQLite is supported, got {u:?}");
            return 1;
        }
        Some(p) => PathBuf::from(p),
        None => data_dir.join("dockfly.db"),
    };
    let store = match dockfly::store::Store::open(&db).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e:#}");
            return 1;
        }
    };
    // The backup holds the keys: the file is the owner's alone.
    let out: Box<dyn Write + Send> = match args.first() {
        Some(path) => match std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path) {
            Ok(f) => Box::new(f),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        },
        None => Box::new(std::io::stdout()),
    };
    let result = async {
        let snap = backup::Snapshot::new(&data_dir)?;
        store.snapshot(snap.path()).await.map_err(|e| std::io::Error::other(format!("copying the database: {e}")))?;
        let version = dockfly::VERSION;
        tokio::task::spawn_blocking(move || {
            let mut out = std::io::BufWriter::new(out);
            backup::create(snap.path(), &data_dir, version, &mut out)?;
            out.flush()
        })
        .await?
    }
    .await;
    let _ = store.db().clone().close().await;
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// Serves until a signal or a restore; `true` when a restore asked for the restart.
async fn run() -> Result<bool> {
    dockfly::install_crypto_provider();
    raise_nofile_limit();
    let config = Config::from_env()?;
    // A backup restored from the panel is applied here, before the database opens.
    if let Some(kept) = dockfly::backup::apply_pending(&config.data_dir).context("applying the backup")? { tracing::warn!(dir = %kept.display(), "backup restored; the previous data is in {}", kept.display()) }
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
    // The helper of a previous update: remove it once it is done, or report why it failed.
    let updater = state.updater.clone();
    tokio::spawn(async move { updater.cleanup().await });
    // Before the proxy and ACME: a taken port must end the process with no order started.
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    let static_listener = state.bind_static().await?;
    // Before the proxy: its ACME manager can record a certificate error on its first pass.
    state.start_monitors();
    state.start_servers();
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
    if let Some(docker) = &state.docker {
        loops.push(spawn_loop("the Docker cleanup", docker_cleanup(docker.clone())));
    }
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
    let restart = state.restart.clone();
    tokio::spawn(async move {
        // A restore drains like SIGTERM, then the exit code asks Docker for the restart.
        tokio::select! {
            _ = shutdown() => {},
            _ = restart.cancelled() => tracing::warn!("restarting to apply the backup"),
        }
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
    Ok(state.restart.is_cancelled())
}

/// Frees the disk that builds and moved tags leave on the panel's Docker: old build cache and
/// dangling images, never other images, volumes or containers.
async fn docker_cleanup(docker: Docker) {
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + CLEANUP_DELAY, CLEANUP_EVERY);
    loop {
        ticks.tick().await;
        report_cleanup("build cache", docker.prune_build_cache(BUILD_CACHE_AGE)).await;
        report_cleanup("dangling images", docker.prune_dangling_images()).await;
    }
}

/// Runs one prune with a time limit and logs what it freed, or why it failed.
async fn report_cleanup(what: &str, prune: impl Future<Output = Result<u64, dockfly::docker::Error>>) {
    match tokio::time::timeout(CLEANUP_TIMEOUT, prune).await {
        Ok(Ok(0)) => {}
        Ok(Ok(bytes)) => tracing::info!(bytes, "Docker cleanup: {what} removed"),
        Ok(Err(error)) => tracing::warn!(%error, "Docker cleanup: could not prune the {what}"),
        Err(_) => tracing::warn!("Docker cleanup: pruning the {what} took more than {CLEANUP_TIMEOUT:?}"),
    }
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
