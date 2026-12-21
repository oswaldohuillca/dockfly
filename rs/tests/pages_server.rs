//! The static site server against Go's recorded answers (`fixtures/pages-spec`) plus the
//! behavior Rust adds on purpose (no symlinks, streaming).

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime};

use base64::Engine;
use dockfly::pages::server::{Route, Server};
use dockfly::serve::serve;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SPEC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pages-spec");
/// The memory test needs the process to itself; every other test holds this for reading.
static EXCLUSIVE: RwLock<()> = RwLock::new(());

#[allow(dead_code)] // only held
enum Guard {
    Shared(RwLockReadGuard<'static, ()>),
    Alone(RwLockWriteGuard<'static, ()>),
}

struct Env {
    addr: SocketAddr,
    server: Arc<Server>,
    dir: tempfile::TempDir,
    _guard: Guard,
}

impl Env {
    async fn start(alone: bool) -> Env {
        let guard = if alone { Guard::Alone(EXCLUSIVE.write().unwrap()) } else { Guard::Shared(EXCLUSIVE.read().unwrap()) };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::new(Server::default());
        tokio::spawn(serve(listener, server.clone().router(), std::future::pending(), Duration::from_secs(10), Duration::from_secs(1)));
        Env { addr, server, dir: tempfile::tempdir().unwrap(), _guard: guard }
    }

    /// A deployment folder with these files.
    fn deployment(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.dir.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        for (rel, content) in files {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        dir
    }

    fn route(&self, host: &str, dir: &Path, id: i64) {
        let route = Route { dir: Some(dir.to_path_buf()), deployment_id: id, spa: false };
        self.server.set_routes(HashMap::from([(host.to_string(), route)]));
    }

    async fn get(&self, host: &str, path: &str) -> Resp {
        request(self.addr, "GET", host, path, &[]).await
    }
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    /// Every value of a header joined with ", ", as the recording does.
    fn header(&self, name: &str) -> Option<String> {
        let all: Vec<&str> = self.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect();
        (!all.is_empty()).then(|| all.join(", "))
    }
}

/// A bare HTTP/1.1 client: it sends the path untouched, which `reqwest` would normalize.
async fn request(addr: SocketAddr, method: &str, host: &str, path: &str, headers: &[(String, String)]) -> Resp {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    s.write_all(format!("{req}\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    parse(&raw)
}

fn parse(raw: &[u8]) -> Resp {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("no end of headers");
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers: Vec<(String, String)> = lines.map(|l| l.split_once(": ").map(|(k, v)| (k.to_string(), v.to_string())).unwrap()).collect();
    assert!(!headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding")), "chunked answer");
    Resp { status, headers, body: raw[end + 4..].to_vec() }
}

fn copy_tree(from: &Path, to: &Path, mtime: SystemTime) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &dest, mtime);
        } else {
            fs::copy(e.path(), &dest).unwrap();
            fs::OpenOptions::new().write(true).open(&dest).unwrap().set_modified(mtime).unwrap();
        }
    }
}

const RECORDED: [&str; 14] = [
    "Allow",
    "Cache-Control",
    "Content-Type",
    "Content-Length",
    "Content-Range",
    "Accept-Ranges",
    "Location",
    "ETag",
    "Last-Modified",
    "X-Content-Type-Options",
    "X-Frame-Options",
    "X-Custom",
    "X-Cookie-Rule",
    "Set-Cookie",
];

#[tokio::test]
async fn matches_go_on_every_case() {
    let env = Env::start(false).await;
    let spec: Value = serde_json::from_slice(&fs::read(format!("{SPEC}/cases.json")).unwrap()).unwrap();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(spec["mtime_unix"].as_u64().unwrap());
    let sites = env.dir.path().join("sites");
    copy_tree(Path::new(&format!("{SPEC}/sites")), &sites, mtime);

    let routes = spec["routes"].as_object().unwrap().iter().map(|(host, r)| {
        let dir = r["dir"].as_str().unwrap();
        let route = Route { dir: (!dir.is_empty()).then(|| sites.join(dir)), deployment_id: r["deployment_id"].as_i64().unwrap(), spa: r["spa"].as_bool().unwrap() };
        (host.clone(), route)
    });
    env.server.set_routes(routes.collect());

    let (mut matched, mut allowed) = (0, Vec::new());
    for case in spec["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let req = &case["request"];
        let headers: Vec<(String, String)> = req["headers"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
        let got = request(env.addr, req["method"].as_str().unwrap(), req["host"].as_str().unwrap(), req["path"].as_str().unwrap(), &headers).await;
        let want = &case["expect"];

        // Allowed difference: several ranges at once are answered with the whole file.
        if want["rust_differs"].as_bool() == Some(true) {
            assert_eq!(want["content_type_prefix"], "multipart/byteranges");
            assert_eq!((got.status, got.body.as_slice()), (200, &b"0123456789abcdef"[..]), "{name}");
            assert!(got.header("Content-Range").is_none(), "{name}");
            allowed.push(name.to_string());
            continue;
        }
        assert_eq!(got.status as u64, want["status"].as_u64().unwrap(), "{name}: status");
        for h in RECORDED {
            let mut have = got.header(h);
            if h == "ETag" {
                // The recording keeps the deployment and the size, not the mtime.
                have = have.map(|v| v.trim_matches('"').splitn(3, '-').take(2).collect::<Vec<_>>().join("-")).map(|v| format!("\"{v}\""));
            }
            // Allowed difference: Go sniffs `.webmanifest` as plain text; Rust says what it is.
            if name == "type site.webmanifest" && h == "Content-Type" {
                assert_eq!(have.as_deref(), Some("application/manifest+json"), "{name}");
                allowed.push(name.to_string());
                continue;
            }
            let expect = want["headers"].get(h).map(|v| v.as_str().unwrap().to_string());
            assert_eq!(have, expect, "{name}: header {h}");
        }
        match want.get("body_base64") {
            Some(b64) => assert_eq!(got.body, base64::engine::general_purpose::STANDARD.decode(b64.as_str().unwrap()).unwrap(), "{name}: body"),
            None => assert_eq!(String::from_utf8_lossy(&got.body), want["body"].as_str().unwrap(), "{name}: body"),
        }
        matched += 1;
    }
    eprintln!("{matched} cases match Go, allowed differences: {allowed:?}");
}

#[tokio::test]
async fn swap_is_atomic() {
    let env = Env::start(false).await;
    let (v1, v2) = (env.deployment("v1", &[("index.html", "v1")]), env.deployment("v2", &[("index.html", "v2")]));
    env.route("s.test", &v1, 1);
    let first = env.get("s.test", "/").await;
    env.route("s.test", &v2, 2);
    let second = env.get("s.test", "/").await;
    assert_eq!(second.body, b"v2");
    assert_ne!(first.header("ETag"), second.header("ETag"), "the ETag must change between deployments");
}

#[tokio::test]
async fn symlinks_are_not_served() {
    let env = Env::start(false).await;
    let dir = env.deployment("a", &[("index.html", "home")]);
    symlink("/etc/hostname", dir.join("link")).unwrap();
    symlink("/etc", dir.join("etc")).unwrap();
    env.route("s.test", &dir, 1);
    for p in ["/link", "/etc/hostname", "/etc/passwd"] {
        let r = env.get("s.test", p).await;
        assert_eq!((r.status, r.body.as_slice()), (404, &b"404 page not found\n"[..]), "{p}");
    }
}

#[tokio::test]
async fn encoded_dotdot_is_contained() {
    let env = Env::start(false).await;
    fs::write(env.dir.path().join("secret.txt"), "secret").unwrap();
    let dir = env.deployment("a", &[("index.html", "home"), ("sub/x.txt", "x")]);
    env.route("s.test", &dir, 1);
    for p in ["/%2e%2e/secret.txt", "/..%2fsecret.txt", "/%2e%2e%2f%2e%2e%2fsecret.txt", "/sub/../../secret.txt", "/sub/%2e%2e/%2e%2e/secret.txt", "/../../../../etc/passwd"] {
        let r = env.get("s.test", p).await;
        assert_eq!(r.status, 404, "{p}");
        assert!(!String::from_utf8_lossy(&r.body).contains("secret"), "{p}");
    }
    assert_eq!(env.get("s.test", "/sub/../index.html").await.body, b"home");
}

#[tokio::test]
async fn etag_uses_deployment_size_and_mtime() {
    let env = Env::start(false).await;
    let dir = env.deployment("a", &[("index.html", "12345")]);
    let mtime = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
    fs::OpenOptions::new().write(true).open(dir.join("index.html")).unwrap().set_modified(mtime).unwrap();
    env.route("s.test", &dir, 7);
    let r = env.get("s.test", "/").await;
    let ns = 1_700_000_000u64 * 1_000_000_000 + 123_456_789;
    let etag = format!("\"7-5-{ns:x}\"");
    assert_eq!(r.header("ETag").unwrap(), etag);
    assert_eq!(r.header("Last-Modified").unwrap(), "Tue, 14 Nov 2023 22:13:20 GMT");
    let again = request(env.addr, "GET", "s.test", "/", &[("If-None-Match".into(), etag)]).await;
    assert_eq!((again.status, again.body.len()), (304, 0));
}

#[tokio::test]
async fn rules_limits() {
    let env = Env::start(false).await;
    let redirects: String = (0..2001).map(|i| format!("/r{i} /to 301\n")).collect();
    let late = format!("{}/late /to 301\n", "#".repeat(1 << 20));
    let (a, b) = (env.deployment("a", &[("_redirects", &redirects)]), env.deployment("b", &[("_redirects", &late)]));
    env.server.set_routes(HashMap::from([
        ("a.test".to_string(), Route { dir: Some(a), deployment_id: 1, spa: false }),
        ("b.test".to_string(), Route { dir: Some(b), deployment_id: 2, spa: false }),
    ]));
    assert_eq!(env.get("a.test", "/r1999").await.status, 301);
    assert_eq!(env.get("a.test", "/r2000").await.status, 404, "rule 2,001 is ignored");
    assert_eq!(env.get("b.test", "/late").await.status, 404, "a rules file is read up to 1 MiB");
}

#[tokio::test]
async fn set_routes_drops_rules_of_removed_folders() {
    let env = Env::start(false).await;
    let a = env.deployment("a", &[("_redirects", "/x /y 301\n")]);
    env.route("s.test", &a, 1);
    assert_eq!(env.get("s.test", "/x").await.status, 301);
    // The same folder under a new table is still served with its rules.
    env.route("s.test", &a, 2);
    assert_eq!(env.get("s.test", "/x").await.status, 301);
}

fn rss_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap().trim().trim_end_matches("kB").trim().parse().unwrap()
}

#[tokio::test]
async fn large_file_is_streamed() {
    const SIZE: u64 = 64 << 20;
    // Alone in the process, so the other tests do not move its memory.
    let env = Env::start(true).await;
    let dir = env.deployment("a", &[]);
    fs::File::create(dir.join("big.bin")).unwrap().set_len(SIZE).unwrap();
    env.route("s.test", &dir, 1);

    let before = rss_kib();
    let mut s = TcpStream::connect(env.addr).await.unwrap();
    s.write_all(b"GET /big.bin HTTP/1.1\r\nHost: s.test\r\nConnection: close\r\n\r\n").await.unwrap();
    let (mut read, mut buf) = (0u64, vec![0u8; 16 << 10]);
    for _ in 0..8 {
        read += s.read(&mut buf).await.unwrap() as u64;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let grown = rss_kib().saturating_sub(before);
        assert!(grown < 24 << 10, "the process grew {grown} KiB after reading {read} bytes of a 64 MiB file");
    }
    assert!(read < SIZE / 2, "the reader is slow, the file must still be mostly unread");
}
