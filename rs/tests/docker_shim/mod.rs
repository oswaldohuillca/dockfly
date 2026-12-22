//! Stands between the code under test and `FakeDocker`, adding what the fake lacks: network
//! inspection (`GET /networks/<name>`, answered from its network list), the inspection of the
//! images in `IMAGES` by ID (`GET /images/<id>/json`) and, optionally, a loopback
//! IP for Dockfly's container (`dockfly`) on the Compose helper networks, so that a test can listen
//! on it. Responses are buffered: no upgrades go through here.
#![allow(dead_code)]

use std::path::PathBuf;

use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::CONTENT_LENGTH;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

pub struct Shim {
    _dir: tempfile::TempDir,
    pub socket: String,
}

pub async fn start(upstream: PathBuf, self_ip: Option<String>) -> Shim {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docker.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (upstream, self_ip) = (upstream.clone(), self_ip.clone());
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req| relay(upstream.clone(), self_ip.clone(), req));
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    Shim { _dir: dir, socket: path.display().to_string() }
}

async fn send<B>(upstream: &PathBuf, req: Request<B>) -> hyper::Result<Response<Incoming>>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let io = tokio::net::UnixStream::connect(upstream).await.expect("the fake listens");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(conn);
    sender.send_request(req).await
}

fn answer(status: StatusCode, v: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(v.to_string())))
        .unwrap()
}

/// The path without the API version, as the fake reads it.
fn unversioned(raw: &str) -> String {
    match raw.strip_prefix("/v1.") {
        Some(rest) => rest.find('/').map_or(String::new(), |i| rest[i..].to_string()),
        None => raw.to_string(),
    }
}

/// Images the fake only knows by name, as Docker knows them by ID too: (ID, its tags).
pub const IMAGES: [(&str, &[&str]); 4] = [
    ("sha256:1111111111111111111111111111111111111111111111111111111111111111", &["dockfly/web:3"]),
    ("sha256:2222222222222222222222222222222222222222222222222222222222222222", &["docker:cli"]),
    ("sha256:3333333333333333333333333333333333333333333333333333333333333333", &["mine:1", "oven/bun:1"]),
    ("sha256:4444444444444444444444444444444444444444444444444444444444444444", &["redis:7"]),
];

/// Whether `name` is image `id` by Docker's rules: the ID with or without `sha256:`, its first 12
/// hex digits, or `<repo>@<id>` (the ID as a digest).
fn image_known_as(id: &str, name: &str) -> bool {
    let hex = id.trim_start_matches("sha256:");
    name == id || name == hex || name == &hex[..12] || name.rsplit_once('@').is_some_and(|(_, d)| d == id)
}

async fn relay(upstream: PathBuf, self_ip: Option<String>, req: Request<Incoming>) -> hyper::Result<Response<Full<Bytes>>> {
    let path = unversioned(req.uri().path());
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if req.method() == Method::GET && segs[0] == "images" && path.ends_with("/json") {
        let name = path.trim_start_matches("/images/").trim_end_matches("/json");
        if let Some((id, tags)) = IMAGES.iter().find(|(id, _)| image_known_as(id, name)) {
            return Ok(answer(StatusCode::OK, json!({"Id": id, "RepoTags": tags})));
        }
    }
    if req.method() == Method::GET && segs.len() == 2 && segs[0] == "networks" {
        let list = Request::get("/networks").header("host", "docker").body(Empty::<Bytes>::new()).unwrap();
        let list = send(&upstream, list).await?.into_body().collect().await?.to_bytes();
        let list: Value = serde_json::from_slice(&list).unwrap_or(Value::Null);
        let found = list.as_array().into_iter().flatten().find(|n| n["Name"] == segs[1]);
        return Ok(match found {
            Some(n) => answer(StatusCode::OK, json!({"Name": n["Name"], "Id": n["Id"], "Labels": n["Labels"]})),
            None => answer(StatusCode::NOT_FOUND, json!({"message": format!("network {} not found", segs[1])})),
        });
    }
    let self_inspect = req.method() == Method::GET && path == "/containers/dockfly/json";
    let (mut parts, body) = send(&upstream, req).await?.into_parts();
    let mut bytes = body.collect().await?.to_bytes();
    if let Some(ip) = self_ip.filter(|_| self_inspect && parts.status == StatusCode::OK) {
        let mut v: Value = serde_json::from_slice(&bytes).unwrap();
        if let Some(nets) = v["NetworkSettings"]["Networks"].as_object_mut() {
            for (name, endpoint) in nets.iter_mut() {
                if name.starts_with("dockfly-compose-") {
                    endpoint["IPAddress"] = json!(ip);
                }
            }
        }
        bytes = Bytes::from(v.to_string());
        parts.headers.remove(CONTENT_LENGTH);
    }
    Ok(Response::from_parts(parts, Full::new(bytes)))
}
