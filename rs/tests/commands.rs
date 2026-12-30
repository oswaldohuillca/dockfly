//! The subcommands: healthcheck, reset-2fa, agent and self-update.

use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use dockfly::commands::{self, parse_agent};
use dockfly::store::Store;
use tracing::Level;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// Serves `/api/setup` with `status` on a free port and returns the address.
async fn panel(status: StatusCode) -> String {
    let app = Router::new().route("/api/setup", get(move || async move { (status, r#"{"needs_setup":false}"#) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[test]
fn version_help_and_unknown_commands_exit_without_starting_the_panel() {
    let run = |arg: &str| std::process::Command::new(env!("CARGO_BIN_EXE_dockfly")).arg(arg).output().unwrap();
    for arg in ["version", "--version", "-V"] {
        let out = run(arg);
        assert_eq!(out.status.code(), Some(0), "{arg}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("dockfly {}\n", dockfly::VERSION));
    }
    for arg in ["help", "--help", "-h"] {
        let out = run(arg);
        assert_eq!(out.status.code(), Some(0), "{arg}");
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("usage: dockfly"), "{arg}");
    }
    let out = run("serve");
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown command \"serve\"") && err.contains("usage: dockfly"), "{err}");
}

#[tokio::test]
async fn healthcheck_ok_and_failing() {
    assert_eq!(commands::healthcheck(&panel(StatusCode::OK).await).await, 0);
    assert_eq!(commands::healthcheck(&panel(StatusCode::INTERNAL_SERVER_ERROR).await).await, 1);
    // Nothing listens there.
    let free = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    assert_eq!(commands::healthcheck(&free).await, 1);
}

#[tokio::test]
async fn healthcheck_gives_up_after_three_seconds() {
    // Accepts and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((conn, _)) = listener.accept().await {
            held.push(conn);
        }
    });
    let started = std::time::Instant::now();
    assert_eq!(commands::healthcheck(&addr).await, 1);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

#[test]
fn loopback_and_log_level() {
    assert_eq!(commands::loopback(":81"), "127.0.0.1:81");
    assert_eq!(commands::loopback("0.0.0.0:81"), "0.0.0.0:81");
    assert_eq!(commands::loopback("[::1]:81"), "[::1]:81");
    for (name, want) in [
        ("DEBUG", Level::DEBUG),
        ("debug", Level::DEBUG),
        ("warn", Level::WARN),
        ("Error", Level::ERROR),
        ("info", Level::INFO),
        ("trace", Level::TRACE),
        ("nonsense", Level::INFO),
        ("", Level::INFO),
    ] {
        assert_eq!(commands::level_from(name), want, "{name:?}");
    }
}

#[tokio::test]
async fn reset_2fa_usage_and_messages() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dockfly.db");
    let run = |a: &[&str]| {
        let (a, db) = (args(a), db.clone());
        async move {
            let mut err = Vec::new();
            let code = commands::reset_2fa_in(&a, &db, &mut err).await;
            (code, String::from_utf8(err).unwrap())
        }
    };

    let (code, err) = run(&[]).await;
    assert_eq!((code, err.as_str()), (2, "usage: dockfly reset-2fa <email>\n"));
    let (code, _) = run(&["a@b.c", "extra"]).await;
    assert_eq!(code, 2);

    let (code, err) = run(&["nobody@test.com"]).await;
    assert_eq!((code, err.as_str()), (1, "error: there is no user with that email\n"));

    // A user with two-step verification on.
    {
        let store = Store::open(&db).await.unwrap();
        let mut u = store.create_user("ana@test.com", "Ana", "hash", "admin").await.unwrap();
        u.totp_enabled = true;
        u.totp_secret_enc = Some(vec![1, 2, 3]);
        store.set_user_totp(&u).await.unwrap();
        let _ = store.db().clone().close().await;
    }
    let (code, err) = run(&["Ana@Test.com"]).await;
    assert_eq!((code, err.as_str()), (0, "Two-step verification disabled for Ana@Test.com.\n"));
    let store = Store::open(&db).await.unwrap();
    let u = store.user_by_email("ana@test.com").await.unwrap().unwrap();
    assert!(!u.totp_enabled && u.totp_secret_enc.is_none());
}

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| map.get(k).cloned()
}

const USAGE: &str = "usage: dockfly agent --join https://dockfly.mydomain.com --token dfa_…\n\
(the full command is in the panel: Servers → Add server)";
const NOT_HTTPS: &str = "the panel address must start with https:// (or add --insecure, for local network testing only)";

#[test]
fn agent_usage() {
    let cases: [&[&str]; 4] = [&[], &["--join", "https://p.test"], &["--token", "dfa_x"], &["--join", "", "--token", "dfa_x"]];
    for a in cases {
        let e = parse_agent(&args(a), env(&[])).err().expect("usage");
        assert_eq!(e, (2, USAGE.to_string()), "{a:?}");
    }
    // A bad flag is a usage error too.
    assert_eq!(parse_agent(&args(&["--nope"]), env(&[])).err().unwrap().0, 2);
}

#[test]
fn agent_refuses_a_plain_http_panel_without_insecure() {
    let e = parse_agent(&args(&["--join", "http://p.test", "--token", "dfa_x"]), env(&[])).err().unwrap();
    assert_eq!(e, (2, NOT_HTTPS.to_string()));
    let e = parse_agent(&args(&[]), env(&[("DOCKFLY_PANEL_URL", "http://p.test"), ("DOCKFLY_AGENT_TOKEN", "dfa_x")])).err().unwrap();
    assert_eq!(e, (2, NOT_HTTPS.to_string()));
    // `--insecure=false` beats the variable.
    let vars = [("DOCKFLY_AGENT_INSECURE", "1")];
    let e = parse_agent(&args(&["--join", "http://p.test", "--token", "t", "--insecure=false"]), env(&vars)).err().unwrap();
    assert_eq!(e.0, 2);
}

#[test]
fn agent_takes_flags_and_environment_variables() {
    let j = parse_agent(&args(&["--join", "https://p.test", "--token", "dfa_x"]), env(&[])).ok().unwrap();
    assert_eq!((j.panel.as_str(), j.token.as_str(), j.insecure), ("https://p.test", "dfa_x", false));
    let j = parse_agent(&args(&["-join=http://p.test", "-token", "dfa_x", "--insecure"]), env(&[])).ok().unwrap();
    assert_eq!((j.panel.as_str(), j.insecure), ("http://p.test", true));
    let vars = [("DOCKFLY_PANEL_URL", "https://env.test"), ("DOCKFLY_AGENT_TOKEN", "dfa_env")];
    let j = parse_agent(&args(&[]), env(&vars)).ok().unwrap();
    assert_eq!((j.panel.as_str(), j.token.as_str()), ("https://env.test", "dfa_env"));
    // A flag wins over the variable.
    let j = parse_agent(&args(&["--join", "https://flag.test"]), env(&vars)).ok().unwrap();
    assert_eq!((j.panel.as_str(), j.token.as_str()), ("https://flag.test", "dfa_env"));
    // The insecure variable alone allows http.
    let vars = [("DOCKFLY_PANEL_URL", "http://lan.test"), ("DOCKFLY_AGENT_TOKEN", "t"), ("DOCKFLY_AGENT_INSECURE", "1")];
    assert!(parse_agent(&args(&[]), env(&vars)).is_ok());
}

#[tokio::test]
async fn self_update_usage() {
    let cases: [&[&str]; 3] = [&[], &["dockfly"], &["a", "b", "c"]];
    for a in cases {
        assert_eq!(commands::self_update(&args(a)).await, 2, "{a:?}");
    }
}
