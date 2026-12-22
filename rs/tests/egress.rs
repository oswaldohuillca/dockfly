//! The egress proxy against real connections, and its container against `FakeDocker`.

mod common;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use axum::Router;
use axum::http::HeaderMap;
use common::fake_docker;
use dockfly::docker::client::hostname;
use dockfly::docker::{Docker, SelfInfo};
use dockfly::egress::{self, Proxy};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const NOT_PUBLIC: &str = "destination not allowed: builds can only connect to the internet";

async fn start_proxy(allow: fn(IpAddr) -> bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(Proxy::allowing(allow).run(listener));
    addr
}

/// A server on loopback: `/` answers `secret`, `/host` the Host header it got.
async fn backend() -> SocketAddr {
    let app = Router::new()
        .route("/", axum::routing::get(|| async { "secret" }))
        .route("/host", axum::routing::get(|h: HeaderMap| async move { format!("host={}", h["host"].to_str().unwrap()) }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Sends `request` as it is and reads until the proxy closes the connection.
async fn raw(proxy: SocketAddr, request: &str) -> String {
    let mut conn = TcpStream::connect(proxy).await.unwrap();
    conn.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), conn.read_to_end(&mut out)).await.expect("the proxy answers").unwrap();
    String::from_utf8_lossy(&out).into_owned()
}

fn connect(host: &str) -> String {
    format!("CONNECT {host} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
}

/// A build cannot reach internal services, neither over HTTP nor CONNECT.
#[tokio::test(flavor = "multi_thread")]
async fn proxy_blocks_internal() {
    let backend = backend().await;
    let proxy = start_proxy(egress::public).await;

    let resp = raw(proxy, &format!("GET http://{backend}/ HTTP/1.1\r\nHost: {backend}\r\nConnection: close\r\n\r\n")).await;
    assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
    assert!(resp.contains(NOT_PUBLIC) && !resp.contains("secret"), "{resp}");

    for host in [backend.to_string(), "169.254.169.254:80".into(), "[::1]:80".into(), "[::ffff:10.0.0.1]:80".into()] {
        let resp = raw(proxy, &connect(&host)).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{host}: {resp}");
        assert!(resp.contains(NOT_PUBLIC), "{host}: {resp}");
    }

    let resp = raw(proxy, "GET /host HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
    assert!(resp.contains("this is a proxy: use CONNECT or an absolute http:// URL\n"), "{resp}");
}

/// With allowed destinations, the proxy forwards HTTP and opens tunnels.
#[tokio::test(flavor = "multi_thread")]
async fn proxy_forwards() {
    let backend = backend().await;
    let proxy = start_proxy(|_| true).await;

    let resp = raw(proxy, &format!("GET http://{backend}/host HTTP/1.1\r\nHost: wrong.test\r\nConnection: close\r\n\r\n")).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    // The Host header is the URL's, as Go's proxy sets it.
    assert!(resp.ends_with(&format!("host={backend}")), "{resp}");

    // A tunnel carries what goes through it, both ways, and closes when the backend does.
    let mut conn = TcpStream::connect(proxy).await.unwrap();
    conn.write_all(format!("CONNECT {backend} HTTP/1.1\r\nHost: {backend}\r\n\r\n").as_bytes()).await.unwrap();
    conn.write_all(format!("GET / HTTP/1.1\r\nHost: {backend}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), conn.read_to_end(&mut out)).await.expect("the tunnel closes").unwrap();
    let out = String::from_utf8_lossy(&out);
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(out.ends_with("secret"), "{out}");
}

const IMAGE: &str = "ghcr.io/dockfly/dockfly:test";

/// The ID the fake reports for every container's image.
const IMAGE_ID: &str = "sha256:0";

/// Dockfly's own container runs `IMAGE`, whose ID is `IMAGE_ID`; returns what Dockfly reads of it.
async fn docker_with_self() -> (fake_docker::FakeDocker, Docker, SelfInfo) {
    let fake = fake_docker::start().await;
    fake.add_image(IMAGE);
    fake.add_image(IMAGE_ID);
    let ips = BTreeMap::from([("dockfly".into(), "172.18.0.2".into())]);
    fake.set_self(SelfInfo { image: IMAGE.into(), ips, ..Default::default() });
    let docker = Docker::connect(&fake.socket()).unwrap();
    let me = docker.self_info().await.expect("Dockfly's container");
    (fake, docker, me)
}

#[tokio::test(flavor = "multi_thread")]
async fn build_network_is_internal_and_dockfly_stays_out() {
    let (fake, docker, me) = docker_with_self().await;
    assert_eq!(egress::start(&docker, &me).await.unwrap(), "http://dockfly-egress:3128");
    // At the next startup the networks exist: the build network's 409 is fine.
    assert_eq!(egress::start(&docker, &me).await.unwrap(), "http://dockfly-egress:3128");

    let networks = fake.requests_to("/networks/create");
    let build = networks.iter().find(|r| r.json()["Name"] == "dockfly-build").expect("the build network");
    assert_eq!(build.json()["Internal"], json!(true));
    assert_eq!(build.json()["Labels"], json!({"dockfly.role": "build"}));
    assert!(networks.iter().any(|r| r.json()["Name"] == "dockfly-egress"));

    // Only the proxy joins the build network; Dockfly's own container never does.
    let host = hostname().unwrap();
    let connects: Vec<_> = fake.requests().into_iter().filter(|r| r.path.ends_with("/connect")).collect();
    assert_eq!(connects.len(), 2);
    for c in &connects {
        assert_eq!(c.path, "/networks/dockfly-build/connect");
        let container = c.json()["Container"].as_str().unwrap().to_string();
        assert!(!container.starts_with(&host) && container != "dockfly", "{container}");
    }
    assert_eq!(fake.networks_of("dockfly-egress"), ["dockfly-build", "dockfly-egress"]);
    assert!(!fake.networks_of("dockfly").contains(&"dockfly-build".to_string()));
    assert!(fake.is_running("dockfly-egress"));
}

#[tokio::test(flavor = "multi_thread")]
async fn egress_container_is_locked_down() {
    let (fake, docker, me) = docker_with_self().await;
    egress::start(&docker, &me).await.unwrap();
    egress::start(&docker, &me).await.unwrap();

    let requests = fake.requests();
    let creates: Vec<usize> = (0..requests.len()).filter(|&i| requests[i].path == "/containers/create").collect();
    assert_eq!(creates.len(), 2);
    // An existing proxy is removed before the new one is created.
    let removed = requests.iter().rposition(|r| r.method == "DELETE" && r.path == "/containers/dockfly-egress").expect("a removal");
    assert!(creates[0] < removed && removed < creates[1]);

    let create = &requests[creates[1]];
    assert!(create.query.contains("name=dockfly-egress"), "{}", create.query);
    let body = create.json();
    // By ID: a project that retags IMAGE does not change what runs.
    assert_eq!((me.image.as_str(), me.image_id.as_str()), (IMAGE, IMAGE_ID));
    assert_eq!(body["Image"], IMAGE_ID);
    assert_eq!(body["Cmd"], json!(["egress"]));
    assert_eq!(body["User"], "65534:65534");
    assert_eq!(body["Labels"], json!({"dockfly.role": "egress"}));
    assert_eq!(body["Healthcheck"], json!({"Test": ["NONE"]}));
    let host = &body["HostConfig"];
    assert_eq!(host["ReadonlyRootfs"], json!(true));
    assert_eq!(host["CapDrop"], json!(["ALL"]));
    assert_eq!(host["Memory"], json!(256i64 << 20));
    assert_eq!(host["MemorySwap"], json!(256i64 << 20));
    assert_eq!(host["NanoCpus"], json!(1_000_000_000i64));
    assert_eq!(host["PidsLimit"], json!(256));
    assert_eq!(host["RestartPolicy"]["Name"], "unless-stopped");
    assert_eq!(host["NetworkMode"], "dockfly-egress");
    assert_eq!(host["SecurityOpt"], json!(["no-new-privileges"]));
    assert!(host.get("Binds").is_none() && host.get("Mounts").is_none(), "{host}");
}
