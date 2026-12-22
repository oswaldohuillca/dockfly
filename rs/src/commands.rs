//! The subcommands that are not the server: `healthcheck`, `reset-2fa`, `agent` and
//! `self-update` (Go's `cmd/dockfly/main.go`). Each returns the process's exit code.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::Level;

use crate::cli::Flags;
use crate::docker::Docker;

const USAGE_AGENT: &str = "usage: dockfly agent --join https://dockfly.mydomain.com --token dfa_…\n\
(the full command is in the panel: Servers → Add server)";

/// A variable's value; empty counts as unset, as Go's `env`.
fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn env_or(key: &str, default: &str) -> String {
    env(key).unwrap_or_else(|| default.into())
}

/// The level of `DOCKFLY_LOG_LEVEL`: `debug`, `info`, `warn`, `error` (any case, as Go's slog
/// names) or `trace`. Anything else is `info`.
pub fn log_level() -> Level {
    level_from(&env_or("DOCKFLY_LOG_LEVEL", "info"))
}

pub fn level_from(name: &str) -> Level {
    match name.trim().to_ascii_lowercase().as_str() {
        "trace" => Level::TRACE,
        "debug" => Level::DEBUG,
        "warn" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    }
}

/// Turns `:8099` into `127.0.0.1:8099` to build a URL.
pub fn loopback(addr: &str) -> String {
    match addr.starts_with(':') {
        true => format!("127.0.0.1{addr}"),
        false => addr.to_string(),
    }
}

/// Makes `HEALTHCHECK` usable in a scratch image without curl: 0 when the panel answers 200.
pub async fn healthcheck(listen: &str) -> i32 {
    crate::install_crypto_provider();
    let url = format!("http://{}/api/setup", loopback(listen));
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(3)).build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match client.get(url).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::OK => 0,
        Ok(_) => 1,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// Where the database is: `DOCKFLY_DATABASE_URL` (a path; the other engines are not supported) or
/// `<data dir>/dockfly.db`.
fn database_path() -> Result<PathBuf, String> {
    match env("DOCKFLY_DATABASE_URL") {
        Some(u) if u.contains("://") => Err(format!("DOCKFLY_DATABASE_URL: only SQLite is supported, got {u:?}")),
        Some(p) => Ok(PathBuf::from(p)),
        None => Ok(PathBuf::from(env_or("DOCKFLY_DATA_DIR", "/data")).join("dockfly.db")),
    }
}

/// `dockfly reset-2fa <email>`: turns off two-step verification for someone who lost their phone
/// and their codes.
pub async fn reset_2fa(args: &[String]) -> i32 {
    let mut err = std::io::stderr();
    match database_path() {
        Ok(db) => reset_2fa_in(args, &db, &mut err).await,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            1
        }
    }
}

/// `reset_2fa` over the database at `db`, writing to `err`.
pub async fn reset_2fa_in(args: &[String], db: &Path, err: &mut (dyn Write + Send)) -> i32 {
    let [email] = args else {
        let _ = writeln!(err, "usage: dockfly reset-2fa <email>");
        return 2;
    };
    let store = match crate::store::Store::open(db).await {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            return 1;
        }
    };
    let result = crate::api::two_factor::reset_2fa(&store, email).await;
    let _ = store.db().clone().close().await;
    match result {
        Ok(()) => {
            let _ = writeln!(err, "Two-step verification disabled for {email}.");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            1
        }
    }
}

/// What `dockfly agent` was told. No `Debug`: it holds the token.
pub struct Join {
    pub panel: String,
    pub token: String,
    pub insecure: bool,
}

/// Reads `--join`, `--token` and `--insecure` (or `DOCKFLY_PANEL_URL`, `DOCKFLY_AGENT_TOKEN`,
/// `DOCKFLY_AGENT_INSECURE=1`). The error is the exit code and what to print.
pub fn parse_agent(args: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Join, (i32, String)> {
    let flags = Flags::parse(args, &["join", "token"], &["insecure"]).map_err(|e| (2, e))?;
    // A flag given empty stays empty; the variable is only the default.
    let pick = |flag: &str, var: &str| flags.value(flag).map(String::from).unwrap_or_else(|| env(var).unwrap_or_default());
    let panel = pick("join", "DOCKFLY_PANEL_URL");
    let token = pick("token", "DOCKFLY_AGENT_TOKEN");
    // The agent token and the server's whole Docker API travel over this channel: without HTTPS,
    // anyone on the network could steal them.
    let insecure = match flags.value("insecure") {
        Some(v) => v == "true",
        None => env("DOCKFLY_AGENT_INSECURE").as_deref() == Some("1"),
    };
    if panel.is_empty() || token.is_empty() {
        return Err((2, USAGE_AGENT.into()));
    }
    if !panel.starts_with("https://") && !insecure {
        return Err((2, "the panel address must start with https:// (or add --insecure, for local network testing only)".into()));
    }
    Ok(Join { panel, token, insecure })
}

/// `dockfly agent --join <panel> --token <token>`: Dockfly on a remote server, controlled from
/// the panel.
pub async fn agent(args: &[String]) -> i32 {
    let join = match parse_agent(args, |k| std::env::var(k).ok()) {
        Ok(j) => j,
        Err((code, msg)) => {
            eprintln!("{msg}");
            return code;
        }
    };
    let data_dir = PathBuf::from(env_or("DOCKFLY_DATA_DIR", "/data"));
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        tracing::error!(error = %e, "creating the data directory");
        return 1;
    }
    // There is no Traefik here: its settings are ignored.
    for var in ["DOCKFLY_TRAEFIK_BIN", "DOCKFLY_TRAEFIK_LOG_LEVEL"] {
        if env(var).is_some() {
            tracing::warn!("{var} is ignored: this agent serves traffic itself");
        }
    }
    let socket = env_or("DOCKFLY_DOCKER_SOCKET", "/var/run/docker.sock");
    let docker = match Docker::connect(&socket) {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(error = %e, socket, "agent: Docker is not available");
            return 1;
        }
    };
    let cfg = crate::agent::Config {
        panel_url: join.panel.clone(),
        token: join.token,
        version: crate::VERSION.into(),
        docker,
        data_dir,
        network: env_or("DOCKFLY_NETWORK", "dockfly"),
        http_addr: env_or("DOCKFLY_HTTP_ADDR", ":80"),
        https_addr: env_or("DOCKFLY_HTTPS_ADDR", ":443"),
        acme_email: env("DOCKFLY_ACME_EMAIL").unwrap_or_default(),
        proxy: env("DOCKFLY_TRAEFIK").as_deref() != Some("off"),
    };
    let stop = CancellationToken::new();
    let on_signal = stop.clone();
    tokio::spawn(async move {
        let (mut int, mut term) = match (signal(SignalKind::interrupt()), signal(SignalKind::terminate())) {
            (Ok(i), Ok(t)) => (i, t),
            _ => return,
        };
        tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
        on_signal.cancel();
    });
    tracing::info!(version = crate::VERSION, panel = %join.panel, "Dockfly agent");
    match crate::agent::run(cfg, stop).await {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "agent");
            1
        }
    }
}

/// `dockfly self-update <container> <image>`: the panel launches this in a helper container
/// (see `selfupdate`).
pub async fn self_update(args: &[String]) -> i32 {
    let [target, image] = args else {
        eprintln!("usage: dockfly self-update <container> <image>");
        return 2;
    };
    // To standard error, without colors: the panel shows the last line of this log if the
    // update fails.
    let _ = tracing_subscriber::fmt().with_max_level(log_level()).with_ansi(false).with_writer(std::io::stderr).try_init();
    let docker = match Docker::connect(&env_or("DOCKFLY_DOCKER_SOCKET", "/var/run/docker.sock")) {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("{e}");
            return 1;
        }
    };
    match crate::selfupdate::helper(&docker, target, image).await {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!("{e:#}");
            1
        }
    }
}
