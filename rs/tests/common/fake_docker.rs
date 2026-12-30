//! A Docker API on a unix socket, so tests never need a real Docker. Containers, images, networks
//! and volumes live in memory; it answers with the shapes bollard decodes (`Warnings`, `Warning`,
//! the volume's required keys, the multiplexed content type).
//!
//! - Images must exist to create a container: `add_image`, a pull or a build adds them. Pulling or
//!   building a reference that contains `fail` ends with an `{"error"}` line.
//! - `wait` answers at once with `set_exit_code`'s code (or the container's, see `set_state`),
//!   which exec inspections also report.
//! - `set_state` sets what a container's inspection reports (OOM kill, start time, health,
//!   restarting, exit code); `fail_start` makes its starts fail with Docker's 500.
//! - Logs, and the output of every exec, are `set_exec_output`'s bytes (multiplexed frames: see
//!   `frame`). An exec with stdin reads it to the end first, or after the output with
//!   `exec_output_before_stdin`; `exec_stdin` returns what it got. A followed log stream stays open
//!   while the container runs; `hold_streams` keeps every log and exec stream open after its output
//!   until `release_streams`.
//! - It refuses what Docker refuses, with its texts: removing a network with containers on it
//!   (403), a volume a container mounts or an image a container was created from (409).
//! - `stall(suffix)` holds forever every request whose path ends with `suffix` (after recording it).
//! - `set_self` plays Dockfly's own container, found by the hostname.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use dockfly::docker::SelfInfo;
use dockfly::docker::client::hostname;
use futures_util::{StreamExt, stream};
use hyper_util::rt::TokioIo;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One request the server saw: `path` without the API version, decoded; `query` decoded.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub body: Vec<u8>,
}

impl Recorded {
    /// The body as JSON (`Null` when it is not).
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// A multiplexed frame: kind 1 is stdout, 2 stderr.
pub fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = vec![kind, 0, 0, 0];
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

#[derive(Clone, Default)]
struct Ctr {
    id: String,
    name: String,
    image: String,
    labels: BTreeMap<String, String>,
    /// None: created, never started.
    running: Option<bool>,
    /// Network → IP.
    networks: BTreeMap<String, String>,
    mounts: Vec<String>,
    published: Vec<String>,
    archive: Vec<u8>,
}

/// What a container's inspection reports beyond running or not; set by name with `set_state`.
#[derive(Clone, Debug, Default)]
pub struct CtrState {
    pub oom_killed: bool,
    /// RFC 3339; default: a fixed time once started, Docker's zero time before.
    pub started_at: Option<String>,
    /// `starting`, `healthy` or `unhealthy`; no `Health` key when unset.
    pub health: Option<String>,
    pub restarting: bool,
    /// Overrides `set_exit_code` for this container.
    pub exit_code: Option<i64>,
}

/// Docker's zero time, the `StartedAt` of a container never started.
pub const ZERO_TIME: &str = "0001-01-01T00:00:00Z";

#[derive(Default)]
struct Net {
    internal: bool,
    labels: BTreeMap<String, String>,
}

#[derive(Default)]
struct Exec {
    container: String,
    attach_stdin: bool,
    stdin: Vec<u8>,
}

#[derive(Default)]
struct Inner {
    requests: Vec<Recorded>,
    containers: Vec<Ctr>,
    images: BTreeSet<String>,
    networks: BTreeMap<String, Net>,
    volumes: BTreeMap<String, BTreeMap<String, String>>,
    execs: HashMap<String, Exec>,
    exit_code: i64,
    exec_output: Vec<u8>,
    stalls: Vec<String>,
    next: u64,
    /// By container name.
    states: HashMap<String, CtrState>,
    /// By container name: the message its starts fail with.
    start_errors: HashMap<String, String>,
    /// Log and exec streams stay open after their output.
    hold: bool,
    exec_output_first: bool,
}

impl Inner {
    fn id(&mut self) -> String {
        self.next += 1;
        format!("{:064x}", 0xd0c0_0000_u64 + self.next)
    }

    /// By name, full ID or ID prefix, as Docker.
    fn find(&mut self, key: &str) -> Option<&mut Ctr> {
        let key = key.trim_start_matches('/');
        self.containers.iter_mut().find(|c| c.name == key || (!key.is_empty() && c.id.starts_with(key)))
    }

    fn ip(&mut self) -> String {
        self.next += 1;
        format!("172.18.{}.{}", self.next / 250, self.next % 250 + 2)
    }
}

type Shared = Arc<Mutex<Inner>>;

/// Until `release_streams`, and while `also` holds.
async fn held(fake: &Shared, also: impl Fn(&mut Inner) -> bool) {
    loop {
        let held = {
            let mut inner = fake.lock().unwrap();
            inner.hold || also(&mut inner)
        };
        if !held {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub struct FakeDocker {
    dir: tempfile::TempDir,
    inner: Shared,
}

pub async fn start() -> FakeDocker {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::UnixListener::bind(dir.path().join("docker.sock")).unwrap();
    let inner: Shared = Arc::default();
    inner.lock().unwrap().networks.insert("bridge".into(), Net::default());
    let app = Router::new().fallback(handle).with_state(inner.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    FakeDocker { dir, inner }
}

impl FakeDocker {
    pub fn socket(&self) -> String {
        self.socket_path().display().to_string()
    }

    pub fn socket_path(&self) -> PathBuf {
        self.dir.path().join("docker.sock")
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.inner.lock().unwrap().requests.clone()
    }

    /// The requests whose path ends with `suffix`.
    pub fn requests_to(&self, suffix: &str) -> Vec<Recorded> {
        self.requests().into_iter().filter(|r| r.path.ends_with(suffix)).collect()
    }

    pub fn set_exit_code(&self, code: i64) {
        self.inner.lock().unwrap().exit_code = code;
    }

    pub fn stall(&self, path_suffix: &str) {
        self.inner.lock().unwrap().stalls.push(path_suffix.into());
    }

    pub fn set_exec_output(&self, multiplexed: Vec<u8>) {
        self.inner.lock().unwrap().exec_output = multiplexed;
    }

    /// What `name`'s inspection reports; the container may not exist yet.
    pub fn set_state(&self, name: &str, state: CtrState) {
        self.inner.lock().unwrap().states.insert(name.into(), state);
    }

    /// Starting `name` fails with a 500 and `message` (as Docker when the process cannot run).
    pub fn fail_start(&self, name: &str, message: &str) {
        self.inner.lock().unwrap().start_errors.insert(name.into(), message.into());
    }

    pub fn allow_start(&self, name: &str) {
        self.inner.lock().unwrap().start_errors.remove(name);
    }

    /// Log and exec streams send their output and then stay open, until `release_streams`.
    pub fn hold_streams(&self) {
        self.inner.lock().unwrap().hold = true;
    }

    pub fn release_streams(&self) {
        self.inner.lock().unwrap().hold = false;
    }

    /// Execs send their output before reading their stdin to the end.
    pub fn exec_output_before_stdin(&self) {
        self.inner.lock().unwrap().exec_output_first = true;
    }

    /// What the execs with stdin received, in order.
    pub fn exec_stdin(&self) -> Vec<Vec<u8>> {
        let inner = self.inner.lock().unwrap();
        let mut execs: Vec<_> = inner.execs.iter().filter(|(_, e)| e.attach_stdin).collect();
        execs.sort_by_key(|(id, _)| (*id).clone());
        execs.into_iter().map(|(_, e)| e.stdin.clone()).collect()
    }

    pub fn add_image(&self, reference: &str) {
        self.inner.lock().unwrap().images.insert(reference.into());
    }

    pub fn has_image(&self, reference: &str) -> bool {
        self.inner.lock().unwrap().images.contains(reference)
    }

    /// Plays Dockfly's own container: its ID starts with the hostname, as in Docker.
    pub fn set_self(&self, me: SelfInfo) {
        let host = hostname().expect("a hostname");
        let mut inner = self.inner.lock().unwrap();
        inner.containers.retain(|c| !c.id.starts_with(&host));
        for net in me.ips.keys() {
            inner.networks.entry(net.clone()).or_default();
        }
        inner.containers.push(Ctr {
            id: format!("{host}{}", "0".repeat(64usize.saturating_sub(host.len()))),
            name: "dockfly".into(),
            image: me.image,
            running: Some(true),
            networks: me.ips.into_iter().collect(),
            mounts: me.mounts,
            ..Default::default()
        });
    }

    /// The host ports Dockfly's container publishes (`5432/tcp`); call after `set_self`.
    pub fn set_self_ports(&self, ports: &[&str]) {
        let host = hostname().expect("a hostname");
        let mut inner = self.inner.lock().unwrap();
        let me = inner.containers.iter_mut().find(|c| c.id.starts_with(&host)).expect("set_self first");
        me.published = ports.iter().map(|p| p.to_string()).collect();
    }

    /// Container names, sorted.
    pub fn containers(&self) -> Vec<String> {
        let mut names: Vec<String> = self.inner.lock().unwrap().containers.iter().map(|c| c.name.clone()).collect();
        names.sort();
        names
    }

    pub fn is_running(&self, name: &str) -> bool {
        self.inner.lock().unwrap().find(name).is_some_and(|c| c.running == Some(true))
    }

    /// The networks a container is on, sorted.
    pub fn networks_of(&self, name: &str) -> Vec<String> {
        self.inner.lock().unwrap().find(name).map(|c| c.networks.keys().cloned().collect()).unwrap_or_default()
    }

    pub fn network_exists(&self, name: &str) -> bool {
        self.inner.lock().unwrap().networks.contains_key(name)
    }

    pub fn volume_exists(&self, name: &str) -> bool {
        self.inner.lock().unwrap().volumes.contains_key(name)
    }

    /// The last tar put into a container.
    pub fn archive(&self, name: &str) -> Vec<u8> {
        self.inner.lock().unwrap().find(name).map(|c| c.archive.clone()).unwrap_or_default()
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, axum::Json(json!({"message": message.into()}))).into_response()
}

fn ok(value: Value) -> Response {
    axum::Json(value).into_response()
}

fn created(value: Value) -> Response {
    (StatusCode::CREATED, axum::Json(value)).into_response()
}

fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// A stream of JSON messages, as pulls and builds send.
fn json_lines(lines: &[Value]) -> Response {
    let body: String = lines.iter().map(|l| format!("{l}\r\n")).collect();
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn param(query: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

/// `{"label": ["k"]}` or `["k=v"]`.
fn label_filter(query: &str) -> Option<(String, Option<String>)> {
    let filters: Value = serde_json::from_str(&param(query, "filters")?).ok()?;
    let label = filters["label"][0].as_str()?;
    Some(match label.split_once('=') {
        Some((k, v)) => (k.into(), Some(v.into())),
        None => (label.into(), None),
    })
}

fn has_label(labels: &BTreeMap<String, String>, filter: &Option<(String, Option<String>)>) -> bool {
    match filter {
        None => true,
        Some((k, v)) => labels.get(k).is_some_and(|got| v.as_ref().is_none_or(|v| v == got)),
    }
}

fn labels(v: &Value) -> BTreeMap<String, String> {
    v.as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect()).unwrap_or_default()
}

fn state(c: &Ctr) -> &'static str {
    match c.running {
        None => "created",
        Some(true) => "running",
        Some(false) => "exited",
    }
}

fn inspect(c: &Ctr, exit_code: i64, st: &CtrState) -> Value {
    let networks: serde_json::Map<String, Value> =
        c.networks.iter().map(|(n, ip)| (n.clone(), json!({"IPAddress": ip, "NetworkID": n}))).collect();
    let ports: serde_json::Map<String, Value> =
        c.published.iter().map(|p| (p.clone(), json!([{"HostIp": "", "HostPort": p.split('/').next()}]))).collect();
    let started_at = match (&st.started_at, c.running) {
        (Some(t), _) => t.as_str(),
        (None, None) => ZERO_TIME,
        (None, Some(_)) => "2026-12-21T10:00:00.123456789Z",
    };
    let mut state = json!({
        "Status": if st.restarting { "restarting" } else { state(c) },
        "Running": c.running == Some(true) || st.restarting,
        "Restarting": st.restarting,
        "OOMKilled": st.oom_killed,
        "ExitCode": if c.running == Some(false) || st.restarting { st.exit_code.unwrap_or(exit_code) } else { 0 },
        "StartedAt": started_at,
    });
    if let Some(health) = &st.health {
        state["Health"] = json!({"Status": health, "FailingStreak": 0, "Log": []});
    }
    json!({
        "Id": c.id,
        "Name": format!("/{}", c.name),
        "Image": "sha256:0",
        "State": state,
        "Config": {"Image": c.image, "Labels": c.labels, "Tty": false},
        "HostConfig": {"PortBindings": ports},
        "Mounts": c.mounts.iter().map(|m| json!({"Type": "volume", "Source": m, "Destination": "/x"})).collect::<Vec<_>>(),
        "NetworkSettings": {"Networks": networks},
    })
}

async fn handle(State(fake): State<Shared>, mut req: Request) -> Response {
    let upgrade = hyper::upgrade::on(&mut req);
    let method = req.method().clone();
    let raw = req.uri().path().to_string();
    // Without the API version (`/v1.44`).
    let path = match raw.strip_prefix("/v1.") {
        Some(rest) => rest.find('/').map_or(String::new(), |i| rest[i..].to_string()),
        None => raw.clone(),
    };
    let path = percent_decode_str(&path).decode_utf8_lossy().into_owned();
    let query = req.uri().query().unwrap_or("").to_string();
    let body = to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default().to_vec();
    let stalled = {
        let mut inner = fake.lock().unwrap();
        let decoded = percent_decode_str(&query).decode_utf8_lossy().into_owned();
        inner.requests.push(Recorded { method: method.to_string(), path: path.clone(), query: decoded, body: body.clone() });
        inner.stalls.iter().any(|s| path.ends_with(s.as_str()))
    };
    if stalled {
        std::future::pending::<()>().await;
    }
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut inner = fake.lock().unwrap();
    let exit_code = inner.exit_code;
    match (method.as_str(), segs.as_slice()) {
        ("GET", ["_ping"]) => "OK".into_response(),

        // Containers.
        ("GET", ["containers", "json"]) => {
            let filter = label_filter(&query);
            let list: Vec<Value> = inner
                .containers
                .iter()
                .filter(|c| has_label(&c.labels, &filter))
                .map(|c| {
                    let networks: serde_json::Map<String, Value> =
                        c.networks.iter().map(|(n, ip)| (n.clone(), json!({"IPAddress": ip}))).collect();
                    json!({
                        "Id": c.id, "Names": [format!("/{}", c.name)], "Image": c.image, "State": state(c),
                        "Status": if c.running == Some(true) { "Up 1 second".to_string() } else { format!("Exited ({exit_code})") },
                        "Labels": c.labels, "Ports": [], "NetworkSettings": {"Networks": networks},
                    })
                })
                .collect();
            ok(json!(list))
        }
        ("POST", ["containers", "create"]) => {
            let name = param(&query, "name").unwrap_or_default();
            let image = json_body["Image"].as_str().unwrap_or("").to_string();
            if !name.is_empty() && inner.find(&name).is_some() {
                return error(StatusCode::CONFLICT, format!("Conflict. The container name \"/{name}\" is already in use"));
            }
            if !inner.images.contains(&image) {
                return error(StatusCode::NOT_FOUND, format!("No such image: {image}"));
            }
            let mut nets: Vec<String> = json_body["NetworkingConfig"]["EndpointsConfig"]
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            if let Some(mode) = json_body["HostConfig"]["NetworkMode"].as_str() {
                nets.push(mode.to_string());
            }
            if nets.is_empty() {
                nets.push("bridge".into());
            }
            if let Some(missing) = nets.iter().find(|n| !inner.networks.contains_key(*n)) {
                return error(StatusCode::NOT_FOUND, format!("network {missing} not found"));
            }
            let id = inner.id();
            let networks = nets.into_iter().map(|n| (n, inner.ip())).collect();
            let name = if name.is_empty() { format!("random_{}", &id[60..]) } else { name };
            // The volumes it mounts and the bind sources, as `Mounts[].Source` reports them.
            let host = &json_body["HostConfig"];
            let mut mounts: Vec<String> = host["Mounts"].as_array().into_iter().flatten().filter_map(|m| m["Source"].as_str()).map(String::from).collect();
            mounts.extend(host["Binds"].as_array().into_iter().flatten().filter_map(|b| b.as_str()?.split(':').next()).map(String::from));
            let labels = labels(&json_body["Labels"]);
            inner.containers.push(Ctr { id: id.clone(), name, image, labels, networks, mounts, ..Default::default() });
            created(json!({"Id": id, "Warnings": []}))
        }
        ("GET", ["containers", key, "json"]) => {
            let Some(c) = inner.find(key).cloned() else { return error(StatusCode::NOT_FOUND, format!("No such container: {key}")) };
            let st = inner.states.get(&c.name).cloned().unwrap_or_default();
            ok(inspect(&c, exit_code, &st))
        }
        ("POST", ["containers", key, action @ ("start" | "stop" | "restart" | "update" | "wait")]) => {
            let Some(name) = inner.find(key).map(|c| c.name.clone()) else {
                return error(StatusCode::NOT_FOUND, format!("No such container: {key}"));
            };
            let start_error = inner.start_errors.get(&name).cloned();
            let exit_code = inner.states.get(&name).and_then(|s| s.exit_code).unwrap_or(exit_code);
            let c = inner.find(key).expect("found above");
            match *action {
                "start" if c.running == Some(true) => StatusCode::NOT_MODIFIED.into_response(),
                "stop" if c.running != Some(true) => StatusCode::NOT_MODIFIED.into_response(),
                "start" | "restart" if start_error.is_some() => {
                    error(StatusCode::INTERNAL_SERVER_ERROR, start_error.unwrap_or_default())
                }
                "start" | "restart" => {
                    c.running = Some(true);
                    no_content()
                }
                "stop" => {
                    c.running = Some(false);
                    no_content()
                }
                "update" => ok(json!({"Warnings": []})),
                _ => {
                    c.running = Some(false);
                    ok(json!({"StatusCode": exit_code}))
                }
            }
        }
        ("GET", ["containers", key, "logs"]) => {
            let Some(name) = inner.find(key).map(|c| c.name.clone()) else {
                return error(StatusCode::NOT_FOUND, format!("No such container: {key}"));
            };
            let follow = matches!(param(&query, "follow").as_deref(), Some("1" | "true"));
            let (output, fake) = (inner.exec_output.clone(), fake.clone());
            // The output, then an empty chunk once nothing holds the stream open.
            let rest = async move {
                held(&fake, |inner| follow && inner.find(&name).is_some_and(|c| c.running == Some(true))).await;
                Ok::<_, std::io::Error>(Vec::new())
            };
            let body = stream::once(async move { Ok::<_, std::io::Error>(output) }).chain(stream::once(rest));
            ([(header::CONTENT_TYPE, "application/vnd.docker.multiplexed-stream")], Body::from_stream(body)).into_response()
        }
        ("GET", ["containers", key, "stats"]) => match inner.find(key).is_some() {
            true => ok(json!({
                "cpu_stats": {"cpu_usage": {"total_usage": 600}, "system_cpu_usage": 3000, "online_cpus": 4},
                "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000},
                "memory_stats": {"usage": 500, "limit": 2000, "stats": {"inactive_file": 100}},
            })),
            false => error(StatusCode::NOT_FOUND, format!("No such container: {key}")),
        },
        ("PUT", ["containers", key, "archive"]) => match inner.find(key) {
            Some(c) => {
                c.archive = body;
                StatusCode::OK.into_response()
            }
            None => error(StatusCode::NOT_FOUND, format!("No such container: {key}")),
        },
        ("GET", ["containers", key, "archive"]) => match inner.find(key) {
            Some(c) => ([(header::CONTENT_TYPE, "application/x-tar")], c.archive.clone()).into_response(),
            None => error(StatusCode::NOT_FOUND, format!("No such container: {key}")),
        },
        ("DELETE", ["containers", key]) => {
            let Some(id) = inner.find(key).map(|c| c.id.clone()) else {
                return error(StatusCode::NOT_FOUND, format!("No such container: {key}"));
            };
            inner.containers.retain(|c| c.id != id);
            no_content()
        }

        // Exec.
        ("POST", ["containers", key, "exec"]) => {
            let Some(container) = inner.find(key).map(|c| c.id.clone()) else {
                return error(StatusCode::NOT_FOUND, format!("No such container: {key}"));
            };
            let id = inner.id();
            let attach_stdin = json_body["AttachStdin"].as_bool().unwrap_or(false);
            inner.execs.insert(id.clone(), Exec { container, attach_stdin, stdin: Vec::new() });
            created(json!({"Id": id}))
        }
        ("POST", ["exec", id, "start"]) => {
            let Some(attach_stdin) = inner.execs.get(*id).map(|e| e.attach_stdin) else {
                return error(StatusCode::NOT_FOUND, format!("No such exec instance: {id}"));
            };
            let (output, id, fake, first) = (inner.exec_output.clone(), id.to_string(), fake.clone(), inner.exec_output_first);
            tokio::spawn(async move {
                let Ok(upgraded) = upgrade.await else { return };
                let mut io = TokioIo::new(upgraded);
                if first {
                    let _ = io.write_all(&output).await;
                    let _ = io.flush().await;
                }
                if attach_stdin {
                    let mut stdin = Vec::new();
                    let _ = io.read_to_end(&mut stdin).await;
                    if let Some(e) = fake.lock().unwrap().execs.get_mut(&id) {
                        e.stdin = stdin;
                    }
                }
                if !first {
                    let _ = io.write_all(&output).await;
                    let _ = io.flush().await;
                }
                held(&fake, |_| false).await;
                let _ = io.shutdown().await;
            });
            Response::builder()
                .status(StatusCode::SWITCHING_PROTOCOLS)
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "tcp")
                .header(header::CONTENT_TYPE, "application/vnd.docker.multiplexed-stream")
                .body(Body::empty())
                .unwrap()
        }
        ("GET", ["exec", id, "json"]) => match inner.execs.get(*id) {
            Some(e) => ok(json!({"ID": id, "Running": false, "ExitCode": exit_code, "ContainerID": e.container})),
            None => error(StatusCode::NOT_FOUND, format!("No such exec instance: {id}")),
        },

        // Images: references keep their slashes in the path.
        ("POST", ["images", "create"]) => {
            let image = param(&query, "fromImage").unwrap_or_default();
            if image.contains("fail") {
                return json_lines(&[
                    json!({"status": "Pulling from library/x", "id": "latest"}),
                    json!({"errorDetail": {"message": "manifest unknown"}, "error": "manifest unknown"}),
                ]);
            }
            inner.images.insert(image.clone());
            json_lines(&[
                json!({"status": "Pulling from library/x", "id": "latest"}),
                json!({"status": "Pulling fs layer", "id": "abc"}),
                json!({"status": "Downloading", "id": "abc", "progressDetail": {"current": 1, "total": 2}, "progress": "[=>  ]"}),
                json!({"status": "Pull complete", "id": "abc"}),
                json!({"status": "Digest: sha256:1"}),
                json!({"status": format!("Status: Downloaded newer image for {image}")}),
            ])
        }
        ("GET", ["images", .., "json"]) => {
            let reference = path.trim_start_matches("/images/").trim_end_matches("/json");
            match inner.images.contains(reference) {
                true => ok(json!({"Id": "sha256:0", "RepoTags": [reference]})),
                false => error(StatusCode::NOT_FOUND, format!("No such image: {reference}")),
            }
        }
        ("DELETE", ["images", ..]) => {
            let reference = path.trim_start_matches("/images/");
            if !inner.images.contains(reference) {
                return error(StatusCode::NOT_FOUND, format!("No such image: {reference}"));
            }
            if let Some(c) = inner.containers.iter().find(|c| c.image == reference) {
                let short: String = c.id.chars().take(12).collect();
                return error(
                    StatusCode::CONFLICT,
                    format!("conflict: unable to remove repository reference \"{reference}\" (must force) - container {short} is using its referenced image 0"),
                );
            }
            inner.images.remove(reference);
            ok(json!([{"Untagged": reference}]))
        }
        ("POST", ["build", "prune"]) => ok(json!({"SpaceReclaimed": 42})),
        ("POST", ["build"]) => {
            let tag = param(&query, "t").unwrap_or_default();
            if tag.contains("fail") {
                return json_lines(&[
                    json!({"stream": "Step 1/2 : FROM x\n"}),
                    json!({"errorDetail": {"message": "The command '/bin/sh -c false' returned a non-zero code: 1\n"}, "error": "The command '/bin/sh -c false' returned a non-zero code: 1\n"}),
                ]);
            }
            inner.images.insert(tag.clone());
            json_lines(&[json!({"stream": "Step 1/1 : FROM x\n"}), json!({"aux": {"ID": "sha256:0"}}), json!({"stream": format!("Successfully tagged {tag}\n")})])
        }

        // Networks.
        ("GET", ["networks"]) => {
            let filter = label_filter(&query);
            let list: Vec<Value> = inner
                .networks
                .iter()
                .filter(|(_, n)| has_label(&n.labels, &filter))
                .map(|(name, n)| json!({"Name": name, "Id": name, "Internal": n.internal, "Labels": n.labels}))
                .collect();
            ok(json!(list))
        }
        ("POST", ["networks", "create"]) => {
            let name = json_body["Name"].as_str().unwrap_or("").to_string();
            if inner.networks.contains_key(&name) {
                return error(StatusCode::CONFLICT, format!("network with name {name} already exists"));
            }
            let net = Net { internal: json_body["Internal"].as_bool().unwrap_or(false), labels: labels(&json_body["Labels"]) };
            inner.networks.insert(name.clone(), net);
            created(json!({"Id": name, "Warning": ""}))
        }
        ("POST", ["networks", net, action @ ("connect" | "disconnect")]) => {
            if !inner.networks.contains_key(*net) {
                return error(StatusCode::NOT_FOUND, format!("network {net} not found"));
            }
            let key = json_body["Container"].as_str().unwrap_or("").to_string();
            let ip = inner.ip();
            let Some(c) = inner.find(&key) else { return error(StatusCode::NOT_FOUND, format!("No such container: {key}")) };
            match (*action, c.networks.contains_key(*net)) {
                ("connect", true) => error(StatusCode::FORBIDDEN, format!("endpoint with name {} already exists in network {net}", c.name)),
                ("connect", false) => {
                    c.networks.insert(net.to_string(), ip);
                    StatusCode::OK.into_response()
                }
                (_, true) => {
                    c.networks.remove(*net);
                    StatusCode::OK.into_response()
                }
                (_, false) => error(StatusCode::FORBIDDEN, format!("container {key} is not connected to network {net}")),
            }
        }
        ("DELETE", ["networks", net]) => {
            if !inner.networks.contains_key(*net) {
                return error(StatusCode::NOT_FOUND, format!("network {net} not found"));
            }
            if inner.containers.iter().any(|c| c.networks.contains_key(*net)) {
                // The network's ID is its name here.
                return error(StatusCode::FORBIDDEN, format!("error while removing network: network {net} id {net} has active endpoints"));
            }
            inner.networks.remove(*net);
            no_content()
        }

        // Volumes.
        ("POST", ["volumes", "create"]) => {
            let name = json_body["Name"].as_str().unwrap_or("").to_string();
            let labels = labels(&json_body["Labels"]);
            inner.volumes.entry(name.clone()).or_insert(labels.clone());
            created(volume(&name, &labels))
        }
        ("GET", ["volumes", name]) => match inner.volumes.get(*name) {
            Some(labels) => ok(volume(name, labels)),
            None => error(StatusCode::NOT_FOUND, format!("get {name}: no such volume")),
        },
        ("DELETE", ["volumes", name]) => {
            if !inner.volumes.contains_key(*name) {
                return error(StatusCode::NOT_FOUND, format!("get {name}: no such volume"));
            }
            let users: Vec<String> = inner.containers.iter().filter(|c| c.mounts.iter().any(|m| m == name)).map(|c| c.id.clone()).collect();
            if !users.is_empty() {
                return error(StatusCode::CONFLICT, format!("remove {name}: volume is in use - [{}]", users.join(", ")));
            }
            inner.volumes.remove(*name);
            no_content()
        }

        _ => error(StatusCode::NOT_FOUND, "page not found"),
    }
}

fn volume(name: &str, labels: &BTreeMap<String, String>) -> Value {
    json!({
        "Name": name, "Driver": "local", "Mountpoint": format!("/var/lib/docker/volumes/{name}/_data"),
        "Labels": labels, "Options": {}, "Scope": "local",
    })
}
