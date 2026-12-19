//! The Pingora proxy replays what Traefik 3.7 did with Go's configuration
//! (`fixtures/proxy-spec`), plus its lifecycle: challenges, table swaps, websockets,
//! graceful shutdown and bind failures.
#![allow(deprecated)] // the plan pins rustls' ring provider, as `install_crypto_provider` does

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use dockfly::acme::Challenges;
use dockfly::proxy::certs::CertStore;
use dockfly::proxy::route::{CustomCert, Dynamic, MW_DENY, Middleware, Route};
use dockfly::proxy::server::{self, ProxyHandle};
use dockfly::proxy::service::ProxyShared;
use dockfly::proxy::table::RouteTable;
use dockfly::routing::{self, Previews, Snapshot};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::{Map, Value, json};

const SPEC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/proxy-spec");
const CERTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/certs");
const DEFAULT_CN: &str = "Dockfly default certificate";

type Hits = Arc<Mutex<Vec<Value>>>;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

// ---- the echo upstream (Task 1's answers) ----

/// What Go's capture test records of a request: these headers, `Authorization` as "present".
fn seen_headers(headers: &[(String, String)]) -> Map<String, Value> {
    let mut out = Map::new();
    for want in [
        "X-Forwarded-For",
        "X-Forwarded-Proto",
        "X-Forwarded-Host",
        "X-Forwarded-Port",
        "X-Forwarded-Prefix",
        "X-Real-Ip",
        "Authorization",
        "X_Forwarded_For",
    ] {
        let values: Vec<&str> = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(want))
            .map(|(_, v)| v.as_str())
            .collect();
        if !values.is_empty() {
            let v = if want == "Authorization" {
                "present".to_string()
            } else {
                values.join(", ")
            };
            out.insert(want.into(), v.into());
        }
    }
    out
}

fn serve_upstream_conn<S: Read + Write>(name: &str, stream: S, hits: &Hits) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        if let Some((k, v)) = h.trim_end().split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let seen = json!({
        "name": name, "method": method, "path": target,
        "host": header("host").unwrap_or_default(), "headers": seen_headers(&headers),
    });
    hits.lock().unwrap().push(seen.clone());
    let mut stream = reader;
    let path = target.split('?').next().unwrap_or("");
    if header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket")) {
        let _ = stream.get_mut().write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        );
        let _ = stream.get_mut().flush();
        let mut buf = [0u8; 1024];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    let _ = stream.get_mut().write_all(&buf[..n]);
                    let _ = stream.get_mut().flush();
                }
            }
        }
    }
    if path == "/slow" {
        std::thread::sleep(Duration::from_secs(1));
    }
    let (ctype, body) = match (name, path) {
        ("s", "/big") => (
            "text/html; charset=utf-8",
            "<p>big</p>\n".repeat(4096)[..4096].to_string(),
        ),
        ("s", "/small") => ("text/html; charset=utf-8", "s".repeat(100)),
        _ => ("application/json", format!("{seen}\n")),
    };
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.get_mut().write_all(resp.as_bytes());
    let _ = stream.get_mut().flush();
}

/// An echo upstream on `port`, TLS (self-signed for 127.0.0.1) if `tls`.
fn start_upstream(name: &'static str, port: u16, tls: bool, hits: Hits) {
    let ln = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let config = tls.then(|| {
        let c = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(c.signing_key.serialize_der()));
        Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![c.cert.der().clone()], key)
                .unwrap(),
        )
    });
    std::thread::spawn(move || {
        for conn in ln.incoming().flatten() {
            let (hits, config) = (hits.clone(), config.clone());
            std::thread::spawn(move || match config {
                Some(cfg) => {
                    let tls = rustls::ServerConnection::new(cfg).unwrap();
                    serve_upstream_conn(name, rustls::StreamOwned::new(tls, conn), &hits);
                }
                None => serve_upstream_conn(name, conn, &hits),
            });
        }
    });
}

// ---- the client ----

#[derive(Debug)]
struct AcceptAny;

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug, Default)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    cert_cn: Option<String>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_all<S: Read>(s: &mut S) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            // A peer that closes without close_notify still sent everything.
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => panic!("read: {e}"),
        }
    }
    buf
}

fn parse_response(raw: &[u8]) -> Resp {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head");
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    let mut resp = Resp {
        status,
        headers,
        ..Default::default()
    };
    if resp
        .header("transfer-encoding")
        .is_some_and(|t| t.eq_ignore_ascii_case("chunked"))
    {
        let mut out = Vec::new();
        let mut rest = &body[..];
        while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
            let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..eol]).trim(), 16)
                .unwrap_or(0);
            if size == 0 {
                break;
            }
            out.extend_from_slice(&rest[eol + 2..eol + 2 + size]);
            rest = &rest[eol + 4 + size..];
        }
        body = out;
    }
    resp.body = body;
    resp
}

/// One request on its own connection; TLS when `sni` is set (any certificate is accepted).
fn send(
    addr: &str,
    sni: Option<&str>,
    method: &str,
    host: &str,
    path: &str,
    headers: &[(String, String)],
) -> Resp {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if method == "POST" {
        req.push_str("Content-Length: 0\r\n");
    }
    req.push_str("\r\n");
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    match sni {
        None => {
            let mut tcp = tcp;
            tcp.write_all(req.as_bytes()).unwrap();
            parse_response(&read_all(&mut tcp))
        }
        Some(sni) => {
            let config = rustls::ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAny))
                .with_no_client_auth();
            let name = ServerName::try_from(sni.to_string()).unwrap();
            let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            tls.write_all(req.as_bytes()).unwrap();
            let raw = read_all(&mut tls);
            let cn = tls
                .conn
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|der| {
                    let (_, cert) = x509_parser::parse_x509_certificate(der).unwrap();
                    cert.subject()
                        .iter_common_name()
                        .next()
                        .and_then(|cn| cn.as_str().ok())
                        .unwrap_or("")
                        .to_string()
                });
            Resp {
                cert_cn: cn,
                ..parse_response(&raw)
            }
        }
    }
}

// ---- the proxy ----

struct Proxy {
    http: String,
    https: String,
    shared: ProxyShared,
    handle: ProxyHandle,
}

fn shared(table: RouteTable) -> ProxyShared {
    ProxyShared {
        table: Arc::new(ArcSwap::from_pointee(table)),
        certs: Arc::new(CertStore::new()),
        challenges: Arc::new(Challenges::default()),
        trusted: Arc::new(Vec::new()),
    }
}

/// Starts the proxy on free ports and waits until both answer.
fn start_proxy(shared: ProxyShared) -> Proxy {
    dockfly::install_crypto_provider();
    let (http, https) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let handle = server::start(&http, &https, shared.clone()).unwrap();
    assert!(handle.status().running, "{:?}", handle.status());
    let deadline = Instant::now() + Duration::from_secs(10);
    while [&http, &https]
        .iter()
        .any(|a| TcpStream::connect(a).is_err())
    {
        assert!(
            Instant::now() < deadline,
            "the proxy did not start listening"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Proxy {
        http,
        https,
        shared,
        handle,
    }
}

fn route(name: &str, domain: &str, port: u16) -> Route {
    Route {
        name: name.into(),
        domains: vec![domain.into()],
        url: format!("http://127.0.0.1:{port}"),
        preserve_host: true,
        ..Default::default()
    }
}

fn table(routes: Vec<Route>) -> RouteTable {
    RouteTable::build(&Dynamic {
        routes,
        ..Default::default()
    })
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

// ---- the replay ----

/// A fixture file with the recorded upstream ports replaced by `ports` (recorded, ours).
fn fixture(name: &str, ports: &[(u16, u16)]) -> Value {
    let mut text = std::fs::read_to_string(Path::new(SPEC).join(name)).unwrap();
    for (recorded, ours) in ports {
        text = text.replace(&recorded.to_string(), &ours.to_string());
    }
    serde_json::from_str(&text).unwrap()
}

fn load_snapshot(ports: &[(u16, u16)]) -> (RouteTable, Vec<CustomCert>) {
    let snap = fixture("snapshot.json", ports);
    let list = |k: &str| snap[k].clone();
    let resolvers: Vec<(Vec<String>, String)> = snap["resolvers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                serde_json::from_value(r["domains"].clone()).unwrap(),
                r["resolver"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let custom_certs: Vec<CustomCert> = snap["custom_certs"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, c)| CustomCert {
            id: i as i64 + 1,
            domains: serde_json::from_value(c["domains"].clone()).unwrap(),
            cert_pem: std::fs::read_to_string(Path::new(CERTS).join(c["cert"].as_str().unwrap()))
                .unwrap(),
            key_pem: std::fs::read_to_string(Path::new(CERTS).join(c["key"].as_str().unwrap()))
                .unwrap(),
        })
        .collect();
    let s = Snapshot {
        hosts: serde_json::from_value(list("hosts")).unwrap(),
        sites: serde_json::from_value(list("sites")).unwrap(),
        apps: Vec::new(),
        redirects: serde_json::from_value(list("redirects")).unwrap(),
        streams: Vec::new(),
        access_lists: serde_json::from_value(list("access_lists")).unwrap(),
        previews: Previews::default(),
        custom_certs: custom_certs.clone(),
        static_url: snap["static_url"].as_str().unwrap().to_string(),
        resolver: Box::new(move |domains: &[String]| {
            resolvers
                .iter()
                .find(|(d, _)| d == domains)
                .unwrap_or_else(|| panic!("no resolver recorded for {domains:?}"))
                .1
                .clone()
        }),
    };
    let plan = routing::build(&s);
    (RouteTable::build(&plan.dynamic), plan.dynamic.custom_certs)
}

#[tokio::test]
async fn matches_traefik() {
    // The upstreams Go's capture used, moved to free ports.
    let hits: Hits = Arc::default();
    let mut ports = Vec::new();
    for (name, recorded) in [
        ("a", 19101),
        ("b", 19102),
        ("c", 19103),
        ("w", 19104),
        ("s", 19105),
        ("tls", 19106),
    ] {
        let port = free_port();
        start_upstream(name, port, name == "tls", hits.clone());
        ports.push((recorded, port));
    }
    let (table, custom) = load_snapshot(&ports);
    let sh = shared(table);
    sh.certs.replace(&custom, &[]);
    let proxy = start_proxy(sh);

    let cases: Vec<Value> = serde_json::from_value(fixture("cases.json", &ports)).unwrap();
    let mut failures = Vec::new();
    for case in &cases {
        let (req, exp) = (&case["request"], &case["expect"]);
        let headers: Vec<(String, String)> = req["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        let secure = req["scheme"] == "https";
        let addr = if secure {
            proxy.https.clone()
        } else {
            proxy.http.clone()
        };
        let sni = req["sni"].as_str().map(str::to_string);
        let (method, host, path) = (
            req["method"].as_str().unwrap().to_string(),
            req["host"].as_str().unwrap().to_string(),
            req["path"].as_str().unwrap().to_string(),
        );
        hits.lock().unwrap().clear();
        let resp =
            blocking(move || send(&addr, sni.as_deref(), &method, &host, &path, &headers)).await;
        let seen: Vec<Value> = std::mem::take(&mut *hits.lock().unwrap());

        let mut problems = Vec::new();
        if resp.status as u64 != exp["status"].as_u64().unwrap() {
            problems.push(format!("status {} != {}", resp.status, exp["status"]));
        }
        for h in [
            "Location",
            "Strict-Transport-Security",
            "WWW-Authenticate",
            "Content-Encoding",
        ] {
            let want = exp["headers"][h].as_str();
            if resp.header(h) != want {
                problems.push(format!("{h} {:?} != {want:?}", resp.header(h)));
            }
        }
        if let Some(body) = exp["body"].as_str()
            && resp.body != body.as_bytes()
        {
            problems.push(format!(
                "body {:?} != {body:?}",
                String::from_utf8_lossy(&resp.body)
            ));
        }
        if let Some(cn) = exp["cert_cn"].as_str() {
            let want = if cn == "default" { DEFAULT_CN } else { cn };
            if resp.cert_cn.as_deref() != Some(want) {
                problems.push(format!("cert CN {:?} != {want:?}", resp.cert_cn));
            }
        }
        match (exp.get("upstream"), seen.as_slice()) {
            (None, []) => {}
            (Some(want), [got]) if got == want => {}
            (want, got) => problems.push(format!("upstream {got:?} != {want:?}")),
        }
        if !problems.is_empty() {
            failures.push(format!("{}: {}", case["name"], problems.join("; ")));
        }
    }
    proxy.handle.shutdown().await;
    assert!(
        failures.is_empty(),
        "{}/{} cases match Traefik:\n{}",
        cases.len() - failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn acme_challenge_is_answered_first() {
    let up = free_port();
    start_upstream("a", up, false, Arc::default());
    let forced = Route {
        ssl: true,
        force_https: true,
        ..route("forced", "forced.test", up)
    };
    let denied = Route {
        middlewares: vec![MW_DENY.into()],
        ..route("denied", "denied.test", up)
    };
    let proxy = start_proxy(shared(table(vec![forced, denied])));
    proxy.shared.challenges.insert("t1", "t1.key");

    let http = proxy.http.clone();
    let get = move |host: &'static str, path: &'static str| {
        let http = http.clone();
        blocking(move || send(&http, None, "GET", host, path, &[]))
    };
    for host in ["forced.test", "denied.test", "unknown.test"] {
        let r = get(host, "/.well-known/acme-challenge/t1").await;
        assert_eq!(
            (r.status, r.body.as_slice()),
            (200, b"t1.key".as_slice()),
            "{host}"
        );
    }
    // Traefik's challenge router owns the prefix: an unknown token is its 404, not a route.
    let r = get("forced.test", "/.well-known/acme-challenge/nope").await;
    assert_eq!((r.status, r.body.as_slice()), (404, b"".as_slice()));
    // Outside the prefix, normal routing.
    assert_eq!(get("forced.test", "/").await.status, 301);
    assert_eq!(get("denied.test", "/").await.status, 403);
    // HTTPS never answers challenges.
    let https = proxy.https.clone();
    let r = blocking(move || {
        send(
            &https,
            Some("forced.test"),
            "GET",
            "forced.test",
            "/.well-known/acme-challenge/t1",
            &[],
        )
    })
    .await;
    assert_eq!(r.status, 200);
    assert_ne!(r.body, b"t1.key", "the secure router must proxy it");
    proxy.handle.shutdown().await;
}

#[tokio::test]
async fn table_swap_needs_no_restart() {
    let up = free_port();
    start_upstream("a", up, false, Arc::default());
    let proxy = start_proxy(shared(RouteTable::default()));
    let http = proxy.http.clone();
    let get = move || {
        let http = http.clone();
        blocking(move || send(&http, None, "GET", "plain.test", "/", &[]))
    };
    assert_eq!(get().await.status, 404);
    proxy
        .shared
        .table
        .store(Arc::new(table(vec![route("plain", "plain.test", up)])));
    assert_eq!(get().await.status, 200);
    proxy.handle.shutdown().await;
}

#[tokio::test]
async fn websocket_upgrade() {
    let up = free_port();
    start_upstream("a", up, false, Arc::default());
    let proxy = start_proxy(shared(table(vec![route("plain", "plain.test", up)])));
    let http = proxy.http.clone();
    blocking(move || {
        let mut s = TcpStream::connect(&http).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(
            b"GET /ws HTTP/1.1\r\nHost: plain.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            assert_eq!(
                s.read(&mut b).unwrap(),
                1,
                "connection closed before the 101"
            );
            head.push(b[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        for msg in [b"ping".as_slice(), b"pong pong".as_slice()] {
            s.write_all(msg).unwrap();
            let mut got = vec![0u8; msg.len()];
            s.read_exact(&mut got).unwrap();
            assert_eq!(got, msg);
        }
    })
    .await;
    proxy.handle.shutdown().await;
}

#[tokio::test]
async fn shutdown_is_graceful() {
    let up = free_port();
    start_upstream("a", up, false, Arc::default());
    let proxy = start_proxy(shared(table(vec![route("plain", "plain.test", up)])));
    let http = proxy.http.clone();
    let in_flight = {
        let http = http.clone();
        tokio::task::spawn_blocking(move || send(&http, None, "GET", "plain.test", "/slow", &[]))
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    proxy.handle.shutdown().await;
    assert!(
        started.elapsed() < Duration::from_secs(11),
        "shutdown took {:?}",
        started.elapsed()
    );
    assert_eq!(
        in_flight.await.unwrap().status,
        200,
        "the request in flight must complete"
    );
    TcpListener::bind(&http).expect("the port is free again");
}

#[tokio::test]
async fn bind_failure_is_reported() {
    dockfly::install_crypto_provider();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let http = taken.local_addr().unwrap().to_string();
    let https = format!("127.0.0.1:{}", free_port());
    let handle = server::start(&http, &https, shared(RouteTable::default())).unwrap();
    let status = handle.status();
    assert!(!status.running);
    assert!(status.last_error.contains(&http), "{}", status.last_error);
    assert_eq!(
        serde_json::to_value(&status).unwrap(),
        json!({"running": false, "last_error": status.last_error})
    );
    handle.shutdown().await;
}

fn ip_allow_route(
    name: &str,
    domain: &str,
    port: u16,
    nets: &[&str],
) -> (Route, (String, Middleware)) {
    let mw = (
        format!("{name}-ip"),
        Middleware::IpAllow(nets.iter().map(|n| n.parse().unwrap()).collect()),
    );
    (
        Route {
            middlewares: vec![mw.0.clone()],
            ..route(name, domain, port)
        },
        mw,
    )
}

#[tokio::test]
async fn encoded_and_dotted_paths_cannot_bypass_a_location() {
    let hits: Hits = Arc::default();
    let up = free_port();
    start_upstream("a", up, false, hits.clone());
    let root = route("app", "app.test", up);
    let admin = Route {
        path_prefix: "/admin".into(),
        middlewares: vec![MW_DENY.into()],
        ..route("app-admin", "app.test", up)
    };
    let api = Route {
        path_prefix: "/api".into(),
        strip_prefix: true,
        ..route("app-api", "app.test", up)
    };
    let proxy = start_proxy(shared(table(vec![root, admin, api])));
    let http = proxy.http.clone();
    let get = move |path: &'static str| {
        let http = http.clone();
        blocking(move || send(&http, None, "GET", "app.test", path, &[]))
    };
    for path in [
        "/admin",
        "/%61dmin",
        "/%61%64%6D%69%6E/x",
        "//admin",
        "/x/../admin",
        "/./admin",
        "/x/..;/admin",
    ] {
        let r = get(path).await;
        assert_eq!(r.status, 403, "{path} must hit the /admin location");
    }
    // A malformed escape is Go's 400, before any routing.
    assert_eq!(get("/admin%zz").await.status, 400);
    // The cleaned path is what the upstream gets; the query stays as sent.
    for (path, seen) in [
        ("/a/./b/../c?q=%2E.", "/a/c?q=%2E."),
        ("/%61pi/x//y?z=1", "/x/y?z=1"),
        ("/a%2fb", "/a%2Fb"),
    ] {
        hits.lock().unwrap().clear();
        assert_eq!(get(path).await.status, 200, "{path}");
        let got = hits.lock().unwrap()[0]["path"].clone();
        assert_eq!(got, seen, "{path}");
    }
    proxy.handle.shutdown().await;
}

#[tokio::test]
async fn ip_allow_list_checks_the_peer_even_behind_trusted_proxies() {
    let hits: Hits = Arc::default();
    let up = free_port();
    start_upstream("a", up, false, hits.clone());
    let (listed, mw) = ip_allow_route("listed", "listed.test", up, &["10.0.0.0/8"]);
    let open = route("open", "open.test", up);
    let mut middlewares = std::collections::BTreeMap::new();
    middlewares.insert(mw.0, mw.1);
    let t = RouteTable::build(&Dynamic {
        routes: vec![listed, open],
        middlewares,
        ..Default::default()
    });
    let sh = ProxyShared {
        trusted: Arc::new(vec!["127.0.0.1/32".parse().unwrap()]),
        ..shared(t)
    };
    let proxy = start_proxy(sh);
    let http = proxy.http.clone();
    let get = move |host: &'static str| {
        let http = http.clone();
        let xff = vec![("X-Forwarded-For".to_string(), "10.1.1.1".to_string())];
        blocking(move || send(&http, None, "GET", host, "/", &xff))
    };
    assert_eq!(
        get("listed.test").await.status,
        403,
        "a forwarded address must not open the list"
    );
    hits.lock().unwrap().clear();
    assert_eq!(get("open.test").await.status, 200);
    // The trusted proxy's chain is still kept for the upstream, as Traefik's forwardedHeaders does.
    let seen = hits.lock().unwrap()[0]["headers"].clone();
    assert_eq!(seen["X-Forwarded-For"], "10.1.1.1, 127.0.0.1");
    assert_eq!(seen["X-Real-Ip"], "127.0.0.1");
    proxy.handle.shutdown().await;
}

#[tokio::test]
async fn verified_upstream_with_a_self_signed_certificate_is_502() {
    let up = free_port();
    start_upstream("tls", up, true, Arc::default());
    let checked = Route {
        url: format!("https://127.0.0.1:{up}"),
        ..route("checked", "checked.test", up)
    };
    let skipped = Route {
        skip_tls_verify: true,
        ..checked.clone()
    };
    let skipped = Route {
        name: "skipped".into(),
        domains: vec!["skipped.test".into()],
        ..skipped
    };
    let proxy = start_proxy(shared(table(vec![checked, skipped])));
    for (host, status) in [("checked.test", 502), ("skipped.test", 200)] {
        let http = proxy.http.clone();
        let r = blocking(move || send(&http, None, "GET", host, "/", &[])).await;
        assert_eq!(r.status, status, "{host}");
    }
    proxy.handle.shutdown().await;
}

#[tokio::test]
async fn https_routes_by_host_not_sni() {
    let up = free_port();
    start_upstream("a", up, false, Arc::default());
    let secure = Route {
        ssl: true,
        ..route("secure", "secure.test", up)
    };
    let proxy = start_proxy(shared(table(vec![secure])));
    let https = proxy.https.clone();
    let r =
        blocking(move || send(&https, Some("other.test"), "GET", "secure.test", "/", &[])).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.cert_cn.as_deref(), Some(DEFAULT_CN));
    let https = proxy.https.clone();
    let r =
        blocking(move || send(&https, Some("secure.test"), "GET", "other.test", "/", &[])).await;
    assert_eq!(r.status, 404);
    proxy.handle.shutdown().await;
}

#[tokio::test]
async fn raw_bytes_fragments_and_query_semicolons_like_traefik() {
    let hits: Hits = Arc::default();
    let up = free_port();
    start_upstream("a", up, false, hits.clone());
    let proxy = start_proxy(shared(table(vec![route("plain", "plain.test", up)])));
    let http = proxy.http.clone();
    let get = move |path: &'static str| {
        let http = http.clone();
        blocking(move || send(&http, None, "GET", "plain.test", path, &[]))
    };
    for (path, seen) in [
        ("/\u{e9}", "/%C3%A9"),
        ("/\\admin", "/%5Cadmin"),
        ("/q?a=1;b=2", "/q?a=1&b=2"),
        ("/a?b#c", "/a?b"),
    ] {
        hits.lock().unwrap().clear();
        assert_eq!(get(path).await.status, 200, "{path}");
        assert_eq!(hits.lock().unwrap()[0]["path"], seen, "{path}");
    }
    hits.lock().unwrap().clear();
    let r = get("/admin#x").await;
    assert_eq!(
        (r.status, r.body.as_slice()),
        (400, b"".as_slice()),
        "Traefik's denyFragment"
    );
    assert!(hits.lock().unwrap().is_empty());
    proxy.handle.shutdown().await;
}
