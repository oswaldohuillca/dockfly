//! The Compose helper's Docker proxy against `FakeDocker` (Go's `TestProxy` and more): allowed calls
//! reach Docker, refused ones answer 403 `{"message":"Dockfly: …"}` and never reach it.

mod common;
mod docker_shim;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use common::fake_docker::{self, FakeDocker, frame};
use dockfly::docker::{ContainerSpec, Docker};
use dockfly::dockerproxy::{PROJECT_LABEL, Proxy};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const PROJECT: &str = "dockfly-web";

struct Env {
    fake: FakeDocker,
    addr: SocketAddr,
    /// Container name → full ID: the proxy forwards with the ID it checked.
    ids: HashMap<String, String>,
    _shim: Option<docker_shim::Shim>,
    _stop: tokio_util::sync::DropGuard,
}

fn labels(project: &str) -> HashMap<String, String> {
    match project {
        "" => HashMap::new(),
        p => HashMap::from([(PROJECT_LABEL.to_string(), p.to_string())]),
    }
}

/// The scene of Go's test: containers `mine` (this project), `dockfly-web-db-postgres-1` (app
/// "web-db") and `dockfly` (Dockfly's); networks `dockfly`, `dockfly-web_default` and
/// `dockfly-web-db_default`; volumes `dockfly-web_db` and `dockfly_data`. With `shim`, the proxy
/// reaches the fake through `docker_shim` (network inspections); without it, straight (upgrades).
async fn setup(shim: bool) -> Env {
    let fake = fake_docker::start().await;
    let dc = Docker::connect(&fake.socket()).unwrap();
    fake.add_image("x");
    let mut ids = HashMap::new();
    for (name, project) in [("mine", PROJECT), ("dockfly-web-db-postgres-1", "dockfly-web-db"), ("dockfly", "")] {
        let spec = ContainerSpec { name: name.into(), image: "x".into(), labels: labels(project), ..Default::default() };
        ids.insert(name.to_string(), dc.create_container(&spec).await.unwrap());
    }
    dc.create_network("dockfly").await.unwrap();
    dc.create_internal_network("dockfly-web_default", labels(PROJECT)).await.unwrap();
    dc.create_internal_network("dockfly-web-db_default", labels("dockfly-web-db")).await.unwrap();
    dc.create_volume("dockfly-web_db", HashMap::new()).await.unwrap();
    dc.create_volume("dockfly_data", HashMap::new()).await.unwrap();

    let shim = match shim {
        true => Some(docker_shim::start(fake.socket_path(), None).await),
        false => None,
    };
    let socket = shim.as_ref().map_or(fake.socket(), |s| s.socket.clone());
    let proxy = Arc::new(Proxy::new(Docker::connect(&socket).unwrap(), vec!["/srv/dockfly/data".into()], "dockfly".into()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    tokio::spawn(proxy.serve(listener, PROJECT.into(), stop.clone()));
    Env { fake, addr, ids, _shim: shim, _stop: stop.drop_guard() }
}

/// One request on a connection of its own, written as is (no client normalises the path).
async fn call(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    call_typed(addr, method, path, "application/json", body).await
}

async fn call_typed(addr: SocketAddr, method: &str, path: &str, content_type: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

/// How many requests the fake got with this method and (unversioned, decoded) path.
fn seen(fake: &FakeDocker, method: &str, path: &str) -> usize {
    fake.requests().iter().filter(|r| r.method == method && r.path == path).count()
}

fn unversioned(path: &str) -> &str {
    let p = path.split('?').next().unwrap_or(path);
    p.strip_prefix("/v1.47").or_else(|| p.strip_prefix("/v1.44")).unwrap_or(p)
}

impl Env {
    /// The path Docker gets: unversioned, a known container's name replaced by its ID.
    fn canon(&self, path: &str) -> String {
        let p = unversioned(path);
        for (name, id) in &self.ids {
            if let Some(rest) = p.strip_prefix(&format!("/containers/{name}/")) {
                return format!("/containers/{id}/{rest}");
            }
        }
        p.to_string()
    }

    /// Not refused by the proxy, and Docker got it.
    async fn allowed(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        let before = seen(&self.fake, method, &self.canon(path));
        let (code, answer) = call(self.addr, method, path, body).await;
        assert!(!answer.contains("Dockfly: "), "{method} {path} {body}: refused: {code} {answer}");
        assert_eq!(seen(&self.fake, method, &self.canon(path)), before + 1, "{method} {path} {body} must reach Docker");
        (code, answer)
    }

    /// 403 from the proxy, and Docker never got it. Returns the message.
    async fn refused(&self, method: &str, path: &str, body: &str) -> String {
        let before = seen(&self.fake, method, &self.canon(path)) + seen(&self.fake, method, unversioned(path));
        let (code, answer) = call(self.addr, method, path, body).await;
        assert_eq!(code, 403, "{method} {path} {body}: {answer}");
        let message = serde_json::from_str::<Value>(&answer).ok().and_then(|v| v["message"].as_str().map(String::from)).unwrap_or_default();
        assert!(message.starts_with("Dockfly: "), "{method} {path} {body}: {answer}");
        let after = seen(&self.fake, method, &self.canon(path)) + seen(&self.fake, method, unversioned(path));
        assert_eq!(after, before, "{method} {path} {body} must not reach Docker");
        message
    }
}

/// Go's `TestProxy`.
#[tokio::test]
async fn proxy_round_trip() {
    let e = setup(true).await;
    e.allowed("GET", "/v1.47/containers/json", "").await;

    let create = r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"Binds":["dockfly-web_db:/d"]}}"#;
    e.allowed("POST", "/v1.47/containers/create?name=x", create).await;
    let got = e.fake.requests_to("/containers/create").pop().unwrap();
    assert_eq!(got.body, create.as_bytes(), "the body must arrive untouched");
    assert_eq!(got.query, "name=x");

    let msg = e.refused("POST", "/v1.47/containers/create", r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"Privileged":true}}"#).await;
    assert!(msg.contains("privileged"), "{msg}");
    e.allowed("POST", "/v1.47/containers/mine/start", "").await;
    e.refused("GET", "/v1.47/containers/dockfly/archive?path=/data", "").await;
    // A container Docker does not know: the proxy answers Docker's 404 and never forwards the name.
    let (code, answer) = call(e.addr, "POST", "/v1.47/containers/ghost/stop", "").await;
    assert!(code == 404 && answer.contains("No such container: ghost"), "{code} {answer}");
    assert_eq!(seen(&e.fake, "POST", "/containers/ghost/stop"), 0);
    for raw in ["/v1.47/containers/mine/../dockfly/archive", "/v1.47/containers/mine%2F..%2Fdockfly/json", "/v1.47//swarm"] {
        let (code, answer) = call(e.addr, "GET", raw, "").await;
        assert!(code == 403 && answer.contains("non-canonical path"), "non-canonical path {raw}: {code} {answer}");
    }

    // Volumes and networks: only the project's own.
    let c = |host: &str| format!(r#"{{"Labels":{{"com.docker.compose.project":"dockfly-web"}},"HostConfig":{host}}}"#);
    let cases: Vec<(&str, &str, String, bool)> = vec![
        ("POST", "/v1.47/volumes/create", r#"{"Name":"dockfly-web_db"}"#.into(), true),
        ("POST", "/v1.47/volumes/create", r#"{"Name":"dockfly-other_db"}"#.into(), false),
        ("POST", "/v1.47/volumes/create", r#"{"Name":"dockfly-web_x","Driver":"local","DriverOpts":{"type":"none","o":"bind","device":"/"}}"#.into(), false),
        ("POST", "/v1.47/volumes/create", r#"{"Name":"dockfly-web_x","DriverOpts":{"o":"bind","device":"/srv/dockfly/data"}}"#.into(), false),
        ("POST", "/v1.47/volumes/create", r#"{"Name":"dockfly-web_x","DriverOpts":{"Device":"/etc"}}"#.into(), false),
        ("POST", "/v1.47/volumes/create", r#"{"Name":"dockfly-web_x","DriverOpts":{"device":"/srv/apps/web"}}"#.into(), true),
        ("DELETE", "/v1.47/volumes/dockfly-web_db", String::new(), true),
        ("DELETE", "/v1.47/volumes/dockfly_data", String::new(), false),
        ("GET", "/v1.47/volumes/dockfly_data", String::new(), true),
        ("POST", "/v1.47/volumes/prune", String::new(), false),
        ("POST", "/v1.47/containers/prune", String::new(), false),
        ("POST", "/v1.47/networks/create", r#"{"Name":"dockfly-web_default2"}"#.into(), true),
        ("POST", "/v1.47/networks/create", r#"{"Name":"other-net"}"#.into(), false),
        ("POST", "/v1.47/networks/dockfly/connect", r#"{"Container":"mine"}"#.into(), true),
        ("POST", "/v1.47/networks/dockfly-web_default/connect", r#"{"Container":"dockfly"}"#.into(), false),
        // Another app whose name starts the same ("web-db"): neither its network nor its containers.
        ("POST", "/v1.47/networks/dockfly-web-db_default/connect", r#"{"Container":"mine"}"#.into(), false),
        ("POST", "/v1.47/containers/create", c(r#"{"NetworkMode":"container:dockfly-web-db-postgres-1"}"#), false),
        ("POST", "/v1.47/containers/create", c(r#"{"PidMode":"container:mine"}"#), true),
        ("POST", "/v1.47/containers/create", c(r#"{"PidMode":"container:dockfly"}"#), false),
        ("POST", "/v1.47/containers/create", c(r#"{"IpcMode":"container:dockfly"}"#), false),
        ("POST", "/v1.47/containers/create", c(r#"{"UTSMode":"container:mine"}"#), true),
        ("POST", "/v1.47/containers/create", c(r#"{"UTSMode":"container:dockfly"}"#), false),
        ("POST", "/v1.47/containers/create", c(r#"{"CgroupnsMode":"container:dockfly"}"#), false),
        // exec: privileged is not allowed (it would grant every capability).
        ("POST", "/v1.47/containers/mine/exec", r#"{"Privileged":true}"#.into(), false),
        ("POST", "/v1.47/containers/mine/exec", r#"{"privileged":true}"#.into(), false),
        ("POST", "/v1.47/containers/mine/exec", r#"{"Cmd":["ls"]}"#.into(), true),
        ("POST", "/v1.47/containers/dockfly/exec", r#"{"Cmd":["ls"]}"#.into(), false),
        // Keys read as Docker reads them.
        ("POST", "/v1.47/volumes/create", r#"{"name":"dockfly-other_db"}"#.into(), false),
        ("POST", "/v1.47/volumes/create", r#"{"Name":"dockfly-web_y","DriverOptſ":{"device":"/etc"}}"#.into(), false),
        ("POST", "/v1.47/networks/create", r#"{"NAME":"other-net"}"#.into(), false),
        ("POST", "/v1.47/networks/dockfly/connect", r#"{"container":"dockfly-web-db-postgres-1"}"#.into(), false),
        // Compose deletes networks by ID (the fake's IDs are the names).
        ("DELETE", "/v1.47/networks/dockfly-web_default", String::new(), true),
        ("DELETE", "/v1.47/networks/dockfly", String::new(), false),
        ("POST", "/v1.47/swarm/init", "{}".into(), false),
        ("POST", "/v1.47/system/df", String::new(), false),
        ("POST", "/v1.47/build?networkmode=host", String::new(), false),
    ];
    for (method, path, body, ok) in cases {
        match ok {
            true => drop(e.allowed(method, path, &body).await),
            false => drop(e.refused(method, path, &body).await),
        }
    }
}

#[tokio::test]
async fn non_canonical_paths_are_refused() {
    let e = setup(true).await;
    for raw in ["/v1.44/containers/../exec", "/containers/x/%2e%2e/y", "//containers/json", "/v1.44/containers/mine/../../system/df"] {
        let before = e.fake.requests().len();
        let (code, answer) = call(e.addr, "GET", raw, "").await;
        assert_eq!(code, 403, "{raw}: {answer}");
        assert!(answer.contains("Dockfly: non-canonical path"), "{raw}: {answer}");
        assert_eq!(e.fake.requests().len(), before, "{raw}: nothing reaches Docker, not even an inspection");
    }
}

#[tokio::test]
async fn body_over_4_mib_is_refused() {
    let e = setup(true).await;
    let over = " ".repeat((4 << 20) + 1);
    for path in ["/v1.44/containers/create", "/v1.44/volumes/create", "/v1.44/networks/create"] {
        let msg = e.refused("POST", path, &over).await;
        assert_eq!(msg, "Dockfly: the request body is larger than 4 MiB", "{path}");
    }
    // Exactly 4 MiB is read.
    let name = r#"{"Name":"dockfly-web_big"}"#;
    let at = format!("{name}{}", " ".repeat((4 << 20) - name.len()));
    e.allowed("POST", "/v1.44/volumes/create", &at).await;
    assert!(e.fake.volume_exists("dockfly-web_big"));
}

/// Reads an answer's head, byte by byte, so that nothing after it is consumed.
async fn read_head(s: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut b = [0u8; 1];
        if s.read(&mut b).await.unwrap() == 0 {
            break;
        }
        head.push(b[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

async fn upgrade(addr: SocketAddr, path: &str) -> (TcpStream, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let head = read_head(&mut s).await;
    (s, head)
}

/// A POST straight to the fake, around the proxy (another app's exec).
async fn fake_post(fake: &FakeDocker, path: &str, body: &str) -> Value {
    let io = tokio::net::UnixStream::connect(fake.socket_path()).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await.unwrap();
    tokio::spawn(conn);
    let req = Request::post(path)
        .header("host", "docker")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    let resp = send.send_request(req).await.unwrap();
    serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn upgrades_are_checked_first() {
    let e = setup(false).await;
    // Another project's container: refused before anything but the proxy's own inspections.
    let (_s, head) = upgrade(e.addr, "/v1.44/containers/dockfly/attach?stream=1&stdin=1&stdout=1").await;
    assert!(head.starts_with("HTTP/1.1 403"), "attach: {head}");
    assert_eq!(seen(&e.fake, "POST", "/containers/dockfly/attach"), 0);
    let foreign = fake_post(&e.fake, "/containers/dockfly/exec", r#"{"Cmd":["sh"]}"#).await;
    let foreign = foreign["Id"].as_str().unwrap().to_string();
    let (_s, head) = upgrade(e.addr, &format!("/v1.44/exec/{foreign}/start")).await;
    assert!(head.starts_with("HTTP/1.1 403"), "exec start: {head}");
    assert_eq!(seen(&e.fake, "POST", &format!("/exec/{foreign}/start")), 0);

    // Its own: the 101 and the raw stream pass both ways.
    e.fake.set_exec_output(frame(1, b"out"));
    let (code, answer) = call(e.addr, "POST", "/v1.44/containers/mine/exec", r#"{"AttachStdin":true,"AttachStdout":true,"Cmd":["cat"]}"#).await;
    assert_eq!(code, 201, "{answer}");
    let id = serde_json::from_str::<Value>(&answer).unwrap()["Id"].as_str().unwrap().to_string();
    let (mut s, head) = upgrade(e.addr, &format!("/v1.44/exec/{id}/start")).await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    s.write_all(b"hello").await.unwrap();
    s.shutdown().await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), s.read_to_end(&mut out)).await.expect("the stream ends").unwrap();
    assert_eq!(out, frame(1, b"out"));
    assert_eq!(e.fake.exec_stdin(), vec![b"hello".to_vec()]);
}

/// The container Docker acts on is the one checked: its ID goes in the path and the body.
#[tokio::test]
async fn forwards_with_the_checked_ids() {
    let e = setup(true).await;
    let mine = e.ids["mine"].clone();
    e.allowed("POST", "/v1.44/containers/mine/start", "").await;
    assert_eq!(e.fake.requests().last().unwrap().path, format!("/containers/{mine}/start"));
    e.allowed("GET", "/v1.44/containers/mine/archive?path=/data", "").await;
    let last = e.fake.requests().pop().unwrap();
    assert_eq!((last.path.as_str(), last.query.as_str()), (format!("/containers/{mine}/archive").as_str(), "path=/data"));

    let create = r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"PidMode":"container:mine","IpcMode":"shareable"}}"#;
    e.allowed("POST", "/v1.44/containers/create", create).await;
    let got = e.fake.requests_to("/containers/create").pop().unwrap().json();
    assert_eq!(got["HostConfig"]["PidMode"], format!("container:{mine}"), "the body is pinned too");
    assert_eq!(got["HostConfig"]["IpcMode"], "shareable");

    e.allowed("POST", "/v1.44/networks/dockfly/connect", r#"{"Container":"mine"}"#).await;
    assert_eq!(e.fake.requests_to("/networks/dockfly/connect").pop().unwrap().json()["Container"], mine.as_str());

    // A name with "/" is refused before any inspection.
    let before = e.fake.requests().len();
    let (code, answer) = call(e.addr, "GET", "/v1.44/containers/mine/x/json", "").await;
    assert!(code == 403 && answer.contains("container names with / are not allowed: mine/x"), "{answer}");
    assert_eq!(e.fake.requests().len(), before);
    e.refused("POST", "/v1.44/networks/dockfly/connect", r#"{"Container":"mine/../dockfly"}"#).await;
    e.refused("POST", "/v1.44/containers/create", r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"Privileged":true}"#).await;

    // Links: only to the project's containers, pinned to their IDs.
    e.refused("POST", "/v1.44/containers/create", r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"Links":["dockfly:db"]}}"#).await;
    e.refused("POST", "/v1.44/containers/create", r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"Links":["dockfly-web-db-postgres-1:db"]}}"#).await;
    e.allowed("POST", "/v1.44/containers/create", r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"Links":["mine:db","/mine"]}}"#).await;
    let got = e.fake.requests_to("/containers/create").pop().unwrap().json();
    assert_eq!(got["HostConfig"]["Links"], serde_json::json!([format!("{mine}:db"), format!("{mine}:mine")]));

    // A name Docker does not know is answered with Docker's 404, never forwarded.
    for (path, body) in [
        ("/v1.44/containers/create", r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"PidMode":"container:ghost"}}"#),
        ("/v1.44/containers/create", r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"Links":["ghost:db"]}}"#),
        ("/v1.44/networks/dockfly/connect", r#"{"Container":"ghost"}"#),
        ("/v1.44/networks/dockfly/disconnect", r#"{"Container":"ghost"}"#),
    ] {
        let before = seen(&e.fake, "POST", unversioned(path));
        let (code, answer) = call(e.addr, "POST", path, body).await;
        assert!(code == 404 && answer.contains("No such container: ghost"), "{path} {body}: {code} {answer}");
        assert_eq!(seen(&e.fake, "POST", unversioned(path)), before, "{path} {body} must not reach Docker");
    }
    // The same for a network Docker does not know.
    for (method, path, body) in [
        ("POST", "/v1.44/networks/ghostnet/connect", r#"{"Container":"mine"}"#),
        ("POST", "/v1.44/networks/ghostnet/disconnect", r#"{"Container":"mine"}"#),
        ("DELETE", "/v1.44/networks/ghostnet", ""),
    ] {
        let before = seen(&e.fake, method, unversioned(path));
        let (code, answer) = call(e.addr, method, path, body).await;
        assert!(code == 404 && answer.contains("No such network: ghostnet"), "{method} {path}: {code} {answer}");
        assert_eq!(seen(&e.fake, method, unversioned(path)), before, "{method} {path} must not reach Docker");
    }
}

/// A delete by ID, short ID or digest is refused when Docker reports one of Dockfly's tags for
/// the image (`docker_shim::IMAGES`), and answered 404 by the proxy when Docker does not know it.
#[tokio::test]
async fn images_of_dockfly_are_not_deleted_by_id() {
    let e = setup(true).await;
    let [(web, _), (cli, _), (bun, _), (redis, _)] = docker_shim::IMAGES;
    let hex = |id: &'static str| id.trim_start_matches("sha256:");
    let names = [
        web.to_string(),
        hex(web)[..12].to_string(),
        format!("mine@{web}"),
        cli.to_string(),
        hex(cli).to_string(),
        bun.to_string(),
        hex(bun)[..12].to_string(),
    ];
    for name in names {
        let message = e.refused("DELETE", &format!("/v1.44/images/{name}?force=1"), "").await;
        assert!(message.ends_with("one of Dockfly's images: it cannot be deleted"), "{name}: {message}");
    }
    // Every tag counts: `mine:1` shares its image with the default build image.
    let message = e.refused("DELETE", &format!("/v1.44/images/{bun}"), "").await;
    assert_eq!(message, format!("Dockfly: {bun} is oven/bun:1, one of Dockfly's images: it cannot be deleted"));
    // Another image goes through, by ID or by name.
    e.allowed("DELETE", &format!("/v1.44/images/{redis}"), "").await;
    e.allowed("DELETE", &format!("/v1.44/images/{}", &hex(redis)[..12]), "").await;
    e.allowed("DELETE", "/v1.44/images/x", "").await;
    // One Docker does not know: Docker's 404, and the name is never forwarded.
    let ghost = "sha256:9999999999999999999999999999999999999999999999999999999999999999";
    let before = seen(&e.fake, "DELETE", &format!("/images/{ghost}"));
    let (code, answer) = call(e.addr, "DELETE", &format!("/v1.44/images/{ghost}"), "").await;
    assert!(code == 404 && answer.contains(&format!("No such image: {ghost}")), "{code} {answer}");
    assert_eq!(seen(&e.fake, "DELETE", &format!("/images/{ghost}")), before);
}

#[tokio::test]
async fn builds_and_images_stay_in_their_lane() {
    let e = setup(true).await;
    // A form body would carry networkmode=host where the query check does not look.
    let before = seen(&e.fake, "POST", "/build");
    let (code, answer) = call_typed(e.addr, "POST", "/v1.44/build?t=x", "application/x-www-form-urlencoded", "networkmode=host").await;
    assert!(code == 403 && answer.contains("Dockfly: the Content-Type application/x-www-form-urlencoded is not allowed"), "{answer}");
    // Only the Docker client's body types, and only in ASCII.
    for t in ["multipart/form-data; boundary=x", "application/x-www-form-urlencoded\u{e9}", "application/json\u{e9}"] {
        let (code, answer) = call_typed(e.addr, "POST", "/v1.44/build?t=x", t, "networkmode=host").await;
        assert!(code == 403 && answer.contains("Dockfly: the Content-Type "), "{t:?}: {answer}");
    }
    assert_eq!(seen(&e.fake, "POST", "/build"), before);
    let (code, answer) = call_typed(e.addr, "POST", "/v1.44/containers/mine/start", "Text/Plain; charset=utf-8", "").await;
    assert!(!answer.contains("Dockfly: "), "{code} {answer}");
    // BuildKit through /build.
    e.refused("POST", "/v1.44/build?version=2", "").await;
    // BuildKit goes around the proxy's view of the build.
    e.refused("POST", "/v1.44/session", "").await;
    e.refused("POST", "/v1.44/grpc", "").await;
    // Dockfly's images are not replaced; nothing is loaded.
    e.refused("POST", "/v1.44/build?t=docker:cli", "").await;
    e.refused("POST", "/v1.44/build?t=dockfly/web:3", "").await;
    e.refused("POST", "/v1.44/images/create?fromImage=docker&tag=cli", "").await;
    e.refused("POST", "/v1.44/images/x/tag?repo=dockfly/web&tag=3", "").await;
    e.refused("POST", "/v1.44/images/create?fromImage=docker:latest&tag=cli", "").await;
    e.refused("POST", "/v1.44/images/load", "").await;
    e.allowed("POST", "/v1.44/images/create?fromImage=redis&tag=7", "").await;
    // Volume options checked on /volumes/create.
    e.refused("POST", "/v1.44/volumes/create", r#"{"Name":"dockfly-web_o","DriverOpts":{"type":"overlay","o":"lowerdir=/etc"}}"#).await;
    e.refused("POST", "/v1.44/volumes/create", r#"{"Name":"dockfly-web_o","DriverOpts":{"type":"none","o":"bind","device":"etc"}}"#).await;
    e.allowed("POST", "/v1.44/volumes/create", r#"{"Name":"dockfly-web_t","DriverOpts":{"type":"tmpfs","device":"tmpfs"}}"#).await;
    // A bind through any type.
    e.refused("POST", "/v1.44/volumes/create", r#"{"Name":"dockfly-web_n","DriverOpts":{"type":"nfs","o":"bind","device":"/etc"}}"#).await;
    e.refused("POST", "/v1.44/volumes/create", r#"{"Name":"dockfly-web_n","DriverOpts":{"type":"tmpfs","o":"rbind","device":"var"}}"#).await;
}
