//! The proxy wired into the app: startup from a Go install, live apply, cookie and status.
#![allow(deprecated)] // the plan pins rustls' ring provider, as `install_crypto_provider` does

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use dockfly::store::ProxyHost;
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PROXY_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0-proxy");
const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

/// One plain HTTP request to the proxy: (status, raw head).
async fn get(port: u16, host: &str) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8_lossy(&raw).to_string();
    (raw.split_whitespace().nth(1).unwrap().parse().unwrap(), raw)
}

fn location(head: &str) -> &str {
    head.lines().find_map(|l| l.strip_prefix("location: ").or_else(|| l.strip_prefix("Location: "))).unwrap_or("").trim()
}

/// The CN of the certificate the proxy presents for `sni`.
async fn peer_cn(port: u16, sni: &'static str) -> String {
    tokio::task::spawn_blocking(move || {
        let config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny))
            .with_no_client_auth();
        let mut conn = rustls::ClientConnection::new(Arc::new(config), sni.try_into().unwrap()).unwrap();
        let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp).unwrap();
        }
        let der = conn.peer_certificates().unwrap()[0].clone();
        let (_, cert) = x509_parser::parse_x509_certificate(&der).unwrap();
        cert.subject().iter_common_name().next().unwrap().as_str().unwrap().to_string()
    })
    .await
    .unwrap()
}

#[derive(Debug)]
struct AcceptAny;

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// An upstream that answers `echo` to everything.
async fn echo() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\necho").await;
            });
        }
    });
    port
}

fn host(domain: &str, port: u16, ssl: bool) -> ProxyHost {
    ProxyHost {
        domains: vec![domain.into()],
        target_type: "external".into(),
        forward_scheme: "http".into(),
        forward_host: "127.0.0.1".into(),
        forward_port: port.into(),
        ssl,
        enabled: true,
        ..Default::default()
    }
}

/// Creates the administrator; returns the session cookie (`name=value`) and the whole header.
async fn setup(app: &common::TestApp, xfp: bool) -> (String, String) {
    let mut r = reqwest::Client::new().post(format!("{}/api/setup", app.base)).header("content-type", "application/json");
    if xfp {
        r = r.header("x-forwarded-proto", "https");
    }
    let r = r.body(ADMIN).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let c = r.headers()[SET_COOKIE].to_str().unwrap().to_string();
    (c.split(';').next().unwrap().to_string(), c)
}

async fn status(app: &common::TestApp) -> Value {
    let (cookie, _) = setup(app, false).await;
    let r = reqwest::Client::new().get(format!("{}/api/status", app.base)).header(COOKIE, cookie).send().await.unwrap();
    assert_eq!(r.status(), 200);
    r.json().await.unwrap()
}

fn calls(app: &common::TestApp) -> Vec<Vec<String>> {
    app.issuer.calls.lock().unwrap().iter().map(|r| r.domains.clone()).collect()
}

#[tokio::test]
async fn upgrade_serves_existing_certificates() {
    let app = common::start_from_dir(Path::new(PROXY_FIXTURE), |c| c.proxy = true).await;
    assert_eq!(peer_cn(app.https_port, "imported.test").await, "imported.test");
    assert_eq!(peer_cn(app.https_port, "api.own.com").await, "own.com");

    // The first pass orders what acme.json lacks (the fake issuer fails it)...
    for _ in 0..100 {
        if calls(&app).contains(&vec!["app.example.com".to_string()]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(calls(&app).contains(&vec!["app.example.com".to_string()]), "{:?}", calls(&app));
    // ...but a host whose certificate came from Traefik needs no new order.
    app.state.store.create_proxy_host(&mut host("imported.test", 9, true)).await.unwrap();
    app.state.apply().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!calls(&app).iter().flatten().any(|d| d.contains("imported.test")), "{:?}", calls(&app));
}

#[tokio::test]
async fn go_routes_work_at_startup() {
    let app = common::start_from_dir(Path::new(PROXY_FIXTURE), |c| c.proxy = true).await;
    assert_eq!(get(app.http_port, "off.example.com").await.0, 404);
    let (code, head) = get(app.http_port, "old.example").await;
    assert_eq!((code, location(&head)), (301, "https://new.example/"), "{head}");
    let (code, head) = get(app.http_port, "app.example.com").await;
    assert_eq!(code, 301, "{head}");
    assert!(location(&head).starts_with("https://app.example.com"), "{head}");
}

#[tokio::test]
async fn api_changes_route_live() {
    let app = common::start_configured(|c| c.proxy = true).await;
    let (cookie, _) = setup(&app, false).await;
    let api = |m: reqwest::Method, path: &str| {
        reqwest::Client::new().request(m, format!("{}{path}", app.base)).header(COOKIE, &cookie)
    };
    let up = echo().await;
    assert_eq!(get(app.http_port, "live.test").await.0, 404);
    let body = json!({"domains": ["live.test"], "target_type": "external", "forward_host": "127.0.0.1", "forward_port": up});
    let r = api(reqwest::Method::POST, "/api/proxy-hosts").json(&body).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let (code, raw) = get(app.http_port, "live.test").await;
    assert_eq!(code, 200);
    assert!(raw.ends_with("echo"), "{raw}");
    let r = api(reqwest::Method::DELETE, "/api/proxy-hosts/1").send().await.unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(get(app.http_port, "live.test").await.0, 404);
}

#[tokio::test]
async fn apply_completes_when_the_request_is_dropped() {
    let app = common::start().await;
    let st = &app.state;
    st.store.create_proxy_host(&mut host("dropped.test", 9, false)).await.unwrap();
    assert!(tokio::time::timeout(Duration::ZERO, st.apply()).await.is_err());
    // Poll rather than sleep a fixed time: a busy machine flaked at 300 ms.
    for _ in 0..100 {
        if st.shared.table.load().find(false, "dropped.test", "/").is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the dropped apply never published its table");
}

#[tokio::test]
async fn concurrent_applies_end_consistent() {
    let app = common::start().await;
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..20u16 {
        let st = app.state.clone();
        tasks.spawn(async move {
            // Every insert is followed by an apply, so the last apply must see them all.
            if i % 2 == 0 {
                st.store.create_proxy_host(&mut host(&format!("h{i}.test"), 9, false)).await.unwrap();
            }
            st.apply().await.unwrap();
        });
    }
    while let Some(r) = tasks.join_next().await {
        r.unwrap();
    }
    let before = app.state.shared.table.load_full();
    assert_eq!(before.web.len(), 10);
    app.state.apply().await.unwrap();
    assert_eq!(*before, **app.state.shared.table.load());
}

#[tokio::test]
async fn cookie_follows_the_proxy() {
    let on = common::start_configured(|c| c.proxy = true).await;
    let (_, c) = setup(&on, false).await;
    assert!(c.starts_with("__Host-dockfly_session=") && c.contains("; Secure"), "{c}");

    let off = common::start().await;
    let (_, c) = setup(&off, true).await;
    assert!(c.starts_with("dockfly_session=") && c.contains("; Secure"), "{c}");

    let off = common::start().await;
    let (_, c) = setup(&off, false).await;
    assert!(c.starts_with("dockfly_session=") && !c.contains("Secure"), "{c}");
}

#[tokio::test]
async fn status_reports_the_proxy() {
    let off = common::start().await;
    assert_eq!(
        status(&off).await,
        json!({"version":"dev","docker_available":false,"traefik":{"running":false,"last_error":"Proxy disabled (development mode)"}})
    );

    let on = common::start_configured(|c| c.proxy = true).await;
    let s = status(&on).await;
    assert_eq!(s["traefik"]["running"], true, "{s}");
    assert!(s["traefik"]["started_at"].is_string(), "{s}");
}

#[tokio::test]
async fn a_port_in_use_is_reported_and_the_panel_keeps_serving() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let app = common::start_configured(|c| {
        c.proxy = true;
        c.http_addr = addr.clone();
    })
    .await;
    let s = status(&app).await;
    assert_eq!(s["traefik"]["running"], false, "{s}");
    assert!(s["traefik"]["last_error"].as_str().unwrap().contains(&addr), "{s}");

    // Shutdown returns at once with nothing to drain.
    let started = std::time::Instant::now();
    app.state.stop_proxy().await;
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn shutdown_frees_the_ports() {
    let app = common::start_configured(|c| c.proxy = true).await;
    let started = std::time::Instant::now();
    app.state.stop_proxy().await;
    assert!(started.elapsed() < Duration::from_secs(10));
    // Retried: another test may pick the freed port for a moment.
    let mut freed = std::net::TcpListener::bind(("127.0.0.1", app.http_port));
    for _ in 0..50 {
        if freed.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        freed = std::net::TcpListener::bind(("127.0.0.1", app.http_port));
    }
    freed.expect("the port is free again");
}

/// Waits until `n` orders were made, then a little longer for one too many.
async fn wait_calls(app: &common::TestApp, n: usize) {
    for _ in 0..100 {
        if calls(app).len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(calls(app).len(), n, "{:?}", calls(app));
}

#[tokio::test]
async fn saving_a_host_or_redirect_retries_its_certificate() {
    let app = common::start_configured(|c| c.proxy = true).await;
    let (cookie, _) = setup(&app, false).await;
    let send = |m: reqwest::Method, path: &'static str, body: Value| {
        let r = reqwest::Client::new().request(m, format!("{}{path}", app.base)).header(COOKIE, &cookie).json(&body);
        async move { assert!(r.send().await.unwrap().status().is_success(), "{path}") }
    };
    use reqwest::Method;
    let host = |d: &str| json!({"domains": [d], "target_type": "external", "forward_host": "127.0.0.1", "forward_port": 9, "ssl": true});
    let redirect = json!({"domains": ["old.test"], "target": "https://new.test", "ssl": true});
    // Each new set is ordered once (the fake issuer fails it); saving another set doesn't repeat it.
    send(Method::POST, "/api/proxy-hosts", host("a.test")).await;
    wait_calls(&app, 1).await;
    send(Method::POST, "/api/redirects", redirect.clone()).await;
    wait_calls(&app, 2).await;
    // Saving a set again retries it, once.
    for _ in 0..3 {
        send(Method::PUT, "/api/proxy-hosts/1", host("a.test")).await;
    }
    wait_calls(&app, 3).await;
    for _ in 0..3 {
        send(Method::PUT, "/api/redirects/1", redirect.clone()).await;
    }
    wait_calls(&app, 4).await;
    let of = |d: &str| calls(&app).iter().filter(|c| c[0] == d).count();
    assert_eq!((of("a.test"), of("old.test")), (2, 2));
}

#[tokio::test]
async fn no_http01_order_while_the_proxy_is_down() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let app = common::start_configured(|c| {
        c.proxy = true;
        c.http_addr = addr;
    })
    .await;
    app.state.store.create_proxy_host(&mut host("down.test", 9, true)).await.unwrap();
    app.state.apply().await.unwrap();
    wait_calls(&app, 0).await;
    assert!(!app.dir.path().join("acme-backoff.json").exists());
}

/// Collects what is logged on this thread.
#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn dns_credentials_that_cannot_be_decrypted_are_reported() {
    let log = Log::default();
    let writer = log.clone();
    let sub = tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
    let _guard = tracing::subscriber::set_default(sub);
    let app = common::start().await;
    let mut p = dockfly::store::DnsProvider {
        provider: "cloudflare".into(),
        env_enc: b"not-a-sealed-value".to_vec(),
        zones: vec!["zone.test".into()],
        ..Default::default()
    };
    app.state.store.create_dns_provider(&mut p).await.unwrap();
    app.state.apply().await.unwrap();
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.lines().any(|l| l.contains("WARN") && l.contains("cloudflare") && l.contains("can't be decrypted")), "{text}");
    assert!(!text.contains("not-a-sealed-value"), "{text}");
}
