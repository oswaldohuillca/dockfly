//! A least-privilege proxy for the Docker API (Go's `internal/dockerproxy`).
//!
//! Compose's helper container uses it: instead of being handed the host's Docker socket (with which
//! any docker-compose.yml could become root on the server through a privileged container), it talks
//! to Dockfly over an internal network of its own for each run, holding only itself and Dockfly.
//! The proxy lets through just what Compose needs:
//!   - no privileged containers, devices, namespaces or sensitive host paths;
//!   - each run only sees the containers and volumes of its own Compose project: neither Dockfly's
//!     own (its data and keys) nor those of other apps.
//!
//! Docker decodes JSON keys whatever their case (Go's `encoding/json`), so request bodies are read
//! as `serde_json::Value` with keys matched ASCII-case-insensitively. An object holding two keys
//! equal under that folding, or a key that is not ASCII (Go also folds `ſ` into `s` and the Kelvin
//! sign into `k`), is refused.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Either, Empty, Full, LengthLimitError, Limited};
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HOST};
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::docker::Docker;

/// The label Compose stamps on everything it creates.
pub const PROJECT_LABEL: &str = "com.docker.compose.project";

/// The most of a body the proxy reads (Go's `io.LimitReader`); a larger one is refused.
const MAX_BODY: usize = 4 << 20;

/// Go's `url.PathEscape`, or stricter.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

type ProxyBody = Either<Incoming, Full<Bytes>>;

pub struct Proxy {
    docker: Docker,
    /// Host paths that can never be mounted (Dockfly's own data).
    pub protected: Vec<String>,
    /// Dockfly's shared network, which services may join to receive traffic.
    pub network: String,
}

impl Proxy {
    pub fn new(docker: Docker, protected: Vec<String>, network: String) -> Proxy {
        Proxy { docker, protected, network }
    }

    /// Serves the helper of one Compose project until `stop` fires. Whoever reaches the listener is
    /// already authorised (it listens on that run's internal network): all that is left is enforcing
    /// the policy.
    pub async fn serve(self: Arc<Self>, listener: TcpListener, project: String, stop: CancellationToken) {
        let project: Arc<str> = project.into();
        loop {
            let stream = tokio::select! {
                r = listener.accept() => match r {
                    Ok((stream, _)) => stream,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                },
                () = stop.cancelled() => return,
            };
            let (proxy, project, stop) = (self.clone(), project.clone(), stop.clone());
            tokio::spawn(async move {
                let svc = {
                    let stop = stop.clone();
                    hyper::service::service_fn(move |req| {
                        let (proxy, project, stop) = (proxy.clone(), project.clone(), stop.clone());
                        async move { Ok::<_, Infallible>(proxy.handle(req, &project, &stop).await) }
                    })
                };
                let mut http = hyper::server::conn::http1::Builder::new();
                http.timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(30));
                let conn = http.serve_connection(TokioIo::new(stream), svc).with_upgrades();
                let _ = stop.run_until_cancelled(conn).await;
            });
        }
    }

    async fn handle(&self, req: Request<Incoming>, project: &str, stop: &CancellationToken) -> Response<ProxyBody> {
        let (parts, body) = req.into_parts();
        let mut body = Either::Left(body);
        if let Err(reason) = self.check(&parts.method, &parts.uri, &mut body, project).await {
            tracing::warn!(project = %project, method = %parts.method, path = %parts.uri.path(), reason = %reason, "docker proxy: request refused");
            return deny(StatusCode::FORBIDDEN, format!("Dockfly: {reason}"));
        }
        match self.forward(Request::from_parts(parts, body), stop).await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::warn!(project = %project, error = %e, "docker proxy: Docker could not be reached");
                deny(StatusCode::BAD_GATEWAY, format!("Dockfly: {e}"))
            }
        }
    }

    /// Sends the request on a connection of its own. A 101 answer (exec, attach, BuildKit's session)
    /// upgrades both sides, which are then copied into each other.
    async fn forward(&self, mut req: Request<ProxyBody>, stop: &CancellationToken) -> Result<Response<ProxyBody>, String> {
        let client_side = hyper::upgrade::on(&mut req);
        let io = self.docker.dial().await.map_err(|e| e.to_string())?;
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await.map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let mut resp = send.send_request(req).await.map_err(|e| e.to_string())?;
        if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let docker_side = hyper::upgrade::on(&mut resp);
            let stop = stop.clone();
            tokio::spawn(async move {
                let (Ok(a), Ok(b)) = tokio::join!(client_side, docker_side) else { return };
                let (mut a, mut b) = (TokioIo::new(a), TokioIo::new(b));
                let _ = stop.run_until_cancelled(tokio::io::copy_bidirectional(&mut a, &mut b)).await;
            });
        }
        Ok(resp.map(Either::Left))
    }

    /// Enforces the policy on a request from the project. To check a body it reads it (and puts it
    /// back, unchanged).
    async fn check(&self, method: &Method, uri: &Uri, body: &mut ProxyBody, project: &str) -> Result<(), String> {
        // The path we check must be exactly the one Docker will see: nothing encoded (Go allows the
        // default encoding; no Docker name needs one) and nothing to clean.
        let raw = uri.path();
        if raw.contains('%') || clean(raw) != raw {
            return Err(format!("non-canonical path: {raw}"));
        }
        let route = clean_route(raw);
        check_route(method.as_str(), &route, uri.query().unwrap_or(""))?;
        if route.ends_with("/prune") {
            return Err(format!("{route} is not allowed: it would delete resources of other apps"));
        }
        let read = method == Method::GET || method == Method::HEAD;
        let post = method == Method::POST;
        // What belongs to each project: Compose names its resources "<project>_…".
        let owned = |name: &str| name.starts_with(&format!("{project}_"));
        let rest = &route[1..];
        if let Some(after) = rest.strip_prefix("containers/") {
            // Operations on a container are only valid for the project's own. Only these two exact
            // routes skip it (Go skipped any id "create"/"json", e.g. a container named "json").
            if route != "/containers/create" && route != "/containers/json" {
                self.own_container(after.split('/').next().unwrap_or_default(), project).await?;
            }
            if post && route == "/containers/create" {
                let body = read_json(body).await?;
                // container:<x> only with the project's containers: the name is not enough (app "web"
                // and app "web-db" share a prefix).
                for target in check_create(&body, project, &self.network, &self.protected)? {
                    self.own_container(&target, project).await?;
                }
            } else if post && route.ends_with("/exec") {
                // A privileged exec grants every capability inside a container of the project
                // (CAP_SYS_MODULE/ADMIN → root on the host), going around the create policy.
                let body = read_json(body).await?;
                if as_bool(Fields::new(&body, "")?.get("privileged"), "Privileged")? {
                    return Err("privileged exec (privileged: true) is not allowed".into());
                }
            }
        } else if let Some(after) = rest.strip_prefix("exec/") {
            // Not in Go: an exec is only started, resized or read through the project's containers.
            self.own_exec(after.split('/').next().unwrap_or_default(), project).await?;
        } else if (rest.starts_with("volumes/") && !read) || route == "/volumes/create" {
            let mut name = route.trim_start_matches("/volumes/").to_string();
            if route == "/volumes/create" {
                let body = read_json(body).await?;
                let v = Fields::new(&body, "")?;
                name = as_str(v.get("name"), "Name")?.to_string();
                // A local volume with a device is a bind to the host (type=none,o=bind): when it is
                // mounted, the container create only sees a name, so the path is validated here.
                check_driver_opts(&as_str_map(v.get("driveropts"), "DriverOpts")?, project, &self.protected)?;
            }
            if !name.is_empty() && !owned(&name) {
                return Err(format!("volume {name} does not belong to this project"));
            }
        } else if let Some(after) = rest.strip_prefix("networks/").filter(|_| !read) {
            let (id, action) = after.split_once('/').unwrap_or((after, ""));
            if id == "create" {
                let body = read_json(body).await?;
                let name = as_str(Fields::new(&body, "")?.get("name"), "Name")?;
                if !owned(name) {
                    return Err(format!("network {name} does not belong to this project"));
                }
            } else if action == "connect" || action == "disconnect" {
                // Only the project's containers may be attached (or detached)…
                let body = read_json(body).await?;
                let container = as_str(Fields::new(&body, "")?.get("container"), "Container")?;
                self.own_container(container, project).await?;
                // …and only to the project's networks or Dockfly's, never to another app's.
                if let Some((name, label)) = self.network_info(id).await?
                    && name != self.network
                    && !owned(&name)
                    && label != project
                {
                    return Err(format!("network {name} does not belong to this project"));
                }
            } else if action.is_empty() && method == Method::DELETE {
                // Compose deletes them by ID: ask Docker whose they are.
                if let Some((name, label)) = self.network_info(id).await?
                    && label != project
                    && !owned(&name)
                {
                    return Err(format!("network {name} does not belong to this project"));
                }
            } else {
                return Err(format!("{method} {route} is not allowed"));
            }
        }
        Ok(())
    }

    /// Checks that a container belongs to the project. One Docker does not know is Docker's to
    /// answer (404).
    async fn own_container(&self, id: &str, project: &str) -> Result<(), String> {
        if matches!(id, "" | "." | "..") {
            return Err(format!("container {id} does not belong to this project"));
        }
        let path = format!("/containers/{}/json", utf8_percent_encode(id, SEGMENT));
        match self.inspect(&path).await? {
            Some(info) if info["Config"]["Labels"][PROJECT_LABEL].as_str() != Some(project) => {
                Err(format!("container {id} does not belong to this project"))
            }
            _ => Ok(()),
        }
    }

    /// Checks that an exec runs in one of the project's containers.
    async fn own_exec(&self, id: &str, project: &str) -> Result<(), String> {
        let path = format!("/exec/{}/json", utf8_percent_encode(id, SEGMENT));
        match self.inspect(&path).await? {
            Some(info) => self.own_container(info["ContainerID"].as_str().unwrap_or_default(), project).await,
            None => Ok(()),
        }
    }

    /// A network's name and project label; `None` when it does not exist (Docker answers its 404).
    async fn network_info(&self, id: &str) -> Result<Option<(String, String)>, String> {
        let info = self.inspect(&format!("/networks/{}", utf8_percent_encode(id, SEGMENT))).await?;
        Ok(info.map(|i| {
            let name = i["Name"].as_str().unwrap_or_default().to_string();
            (name, i["Labels"][PROJECT_LABEL].as_str().unwrap_or_default().to_string())
        }))
    }

    /// A GET against the real Docker, on a connection of its own; `None` when it answers 404.
    async fn inspect(&self, path: &str) -> Result<Option<Value>, String> {
        let failed = |e: &dyn Display| format!("querying Docker about {path}: {e}");
        let io = self.docker.dial().await.map_err(|e| failed(&e))?;
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await.map_err(|e| failed(&e))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::get(path).header(HOST, "docker").body(Empty::<Bytes>::new()).map_err(|e| failed(&e))?;
        let resp = send.send_request(req).await.map_err(|e| failed(&e))?;
        match resp.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::OK => {}
            s => return Err(format!("Docker answered {} when querying {path}", s.as_u16())),
        }
        let body = Limited::new(resp.into_body(), MAX_BODY).collect().await.map_err(|e| failed(&e))?.to_bytes();
        serde_json::from_slice(&body).map(Some).map_err(|e| failed(&e))
    }
}

/// Answers the way Docker would, so that the CLI shows the message.
fn deny(status: StatusCode, message: String) -> Response<ProxyBody> {
    let mut body = serde_json::to_vec(&json!({ "message": message })).unwrap_or_default();
    body.push(b'\n');
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Either::Right(Full::new(Bytes::from(body))))
        .expect("a valid response")
}

/// Reads the body as JSON and leaves it ready to be forwarded.
async fn read_json(body: &mut ProxyBody) -> Result<Value, String> {
    let taken = std::mem::replace(body, Either::Right(Full::default()));
    let bytes = read_body(taken).await?;
    *body = Either::Right(Full::new(bytes.clone()));
    parse_body(&bytes)
}

/// Reads a whole body of up to 4 MiB.
pub async fn read_body<B>(body: B) -> Result<Bytes, String>
where
    B: Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match Limited::new(body, MAX_BODY).collect().await {
        Ok(c) => Ok(c.to_bytes()),
        Err(e) if e.is::<LengthLimitError>() => Err("the request body is larger than 4 MiB".into()),
        Err(e) => Err(format!("reading the body: {e}")),
    }
}

/// An empty body reads as no fields.
fn parse_body(bytes: &[u8]) -> Result<Value, String> {
    if bytes.trim_ascii().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(bytes).map_err(|e| format!("invalid body: {e}"))
}

/// Go's `path.Clean`.
fn clean(p: &str) -> String {
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    match (rooted, out.is_empty()) {
        (true, _) => format!("/{}", out.join("/")),
        (false, true) => ".".into(),
        _ => out.join("/"),
    }
}

/// Strips the API version (`/v1.47`) and normalises the path.
pub fn clean_route(p: &str) -> String {
    clean(&format!("/{}", strip_version(p)))
}

/// Go's `^/v[0-9]+\.[0-9]+` removed.
fn strip_version(p: &str) -> &str {
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let Some(rest) = p.strip_prefix("/v") else { return p };
    let major = digits(rest);
    let Some(after) = rest[major..].strip_prefix('.').filter(|_| major > 0) else { return p };
    match digits(after) {
        0 => p,
        minor => &after[minor..],
    }
}

/// The parts of the API that Compose uses. Left out: swarm, services, secrets, plugins, the system
/// endpoints…
const ALLOWED: &[&str] = &[
    "/_ping", "/version", "/info", "/events", "/containers", "/images", "/networks", "/volumes", "/exec", "/build", "/session",
    "/grpc", "/distribution", "/auth",
];

/// Lets through only the parts of the API that Compose uses.
pub fn check_route(method: &str, route: &str, query: &str) -> Result<(), String> {
    if !ALLOWED.iter().any(|a| route == *a || route.strip_prefix(a).is_some_and(|r| r.starts_with('/'))) {
        return Err(format!("{route} is not allowed"));
    }
    // Every value counts (Go reads the first valid one, which a malformed one before it can hide).
    // `container:<x>` is refused too: the build would join another container's network.
    let shared = |v: &str| v.eq_ignore_ascii_case("host") || v.to_ascii_lowercase().starts_with("container:");
    if method == "POST"
        && route == "/build"
        && url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == "networkmode" && shared(&*v))
    {
        return Err("builds on the host network are not allowed".into());
    }
    Ok(())
}

/// A JSON object read as Go's decoder reads a struct: keys match whatever their ASCII case. Keys are
/// stored lowercased.
struct Fields<'a>(BTreeMap<String, &'a Value>);

static NULL: Value = Value::Null;

impl<'a> Fields<'a> {
    /// `at` names the object in messages (`HostConfig`); empty for the body itself.
    fn new(v: &'a Value, at: &str) -> Result<Fields<'a>, String> {
        let mut fields = BTreeMap::new();
        let obj = match v {
            Value::Null => return Ok(Fields(fields)),
            Value::Object(o) => o,
            _ => return Err(format!("invalid body: {} is not an object", if at.is_empty() { "the body" } else { at })),
        };
        for (k, v) in obj {
            let name = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
            if !k.is_ascii() {
                return Err(format!("the key {name} is not allowed"));
            }
            if fields.insert(k.to_ascii_lowercase(), v).is_some() {
                return Err(format!("{name} is repeated"));
            }
        }
        Ok(Fields(fields))
    }

    /// The field named `lower` (lowercase), `null` when absent.
    fn get(&self, lower: &str) -> &'a Value {
        self.0.get(lower).copied().unwrap_or(&NULL)
    }
}

fn wrong(name: &str, kind: &str) -> String {
    format!("invalid body: {name} is not {kind}")
}

fn as_bool(v: &Value, name: &str) -> Result<bool, String> {
    match v {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(wrong(name, "a boolean")),
    }
}

fn as_str<'a>(v: &'a Value, name: &str) -> Result<&'a str, String> {
    match v {
        Value::Null => Ok(""),
        Value::String(s) => Ok(s),
        _ => Err(wrong(name, "a string")),
    }
}

fn as_list<'a>(v: &'a Value, name: &str) -> Result<&'a [Value], String> {
    match v {
        Value::Null => Ok(&[]),
        Value::Array(a) => Ok(a),
        _ => Err(wrong(name, "a list")),
    }
}

fn as_strs<'a>(v: &'a Value, name: &str) -> Result<Vec<&'a str>, String> {
    as_list(v, name)?.iter().map(|x| x.as_str().ok_or_else(|| wrong(name, "a list of strings"))).collect()
}

/// A `map[string]string`: its keys are data, matched exactly.
fn as_str_map<'a>(v: &'a Value, name: &str) -> Result<Vec<(&'a str, &'a str)>, String> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Object(o) => o.iter().map(|(k, v)| Ok::<_, String>((k.as_str(), as_str(v, name)?))).collect(),
        _ => Err(wrong(name, "an object")),
    }
}

/// Host paths that hand over control of the server.
const SENSITIVE: &[&str] = &[
    "/", "/etc", "/root", "/home", "/boot", "/dev", "/proc", "/sys", "/run", "/var/run", "/var/lib/docker", "/var/lib/containerd",
    "/usr", "/bin", "/sbin", "/lib", "/lib64",
];

pub fn sensitive_path(src: &str) -> bool {
    let src = clean(src);
    if src.ends_with(".sock") {
        return true; // Docker, containerd… sockets
    }
    // Blocks the sensitive path, anything inside it, and also an ANCESTOR of it: mounting /var/lib
    // would expose /var/lib/docker (the volumes and rootfs of every app = root on the host).
    SENSITIVE
        .iter()
        .any(|s| src == *s || (*s != "/" && src.starts_with(&format!("{s}/"))) || s.starts_with(&format!("{src}/")))
}

/// The HostConfig fields Compose uses legitimately and that may carry a value, lowercased, plus the
/// ones validated separately. Every other field must be empty, so that an escape field Docker adds
/// in the future (it needs a value to do harm) is blocked without us having to know about it.
const SAFE: &[&str] = &[
    // Mounts, network, ports and restart.
    "binds", "mounts", "networkmode", "restartpolicy", "portbindings", "publishallports", "links", "volumedriver", "dns",
    "dnsoptions", "dnssearch", "extrahosts", "groupadd", "isolation", "init", "autoremove", "consolesize", "annotations",
    "logconfig", "containeridfile",
    // Resource limits (bounded DoS, not an escape from the isolation).
    "memory", "memoryswap", "memoryreservation", "memoryswappiness", "kernelmemory", "kernelmemorytcp", "nanocpus", "cpushares",
    "cpuquota", "cpuperiod", "cpurealtimeperiod", "cpurealtimeruntime", "cpusetcpus", "cpusetmems", "cpucount", "cpupercent",
    "blkioweight", "blkioweightdevice", "blkiodevicereadbps", "blkiodevicewritebps", "blkiodevicereadiops",
    "blkiodevicewriteiops", "iomaximumiops", "iomaximumbandwidth", "pidslimit", "shmsize", "ulimits", "oomscoreadj",
    "storageopt", "diskquota", "capdrop", "readonlyrootfs",
    // Namespaces, validated by `ok_namespace`; masked and read-only paths and the rest, validated below.
    "pidmode", "ipcmode", "utsmode", "cgroupnsmode", "usernsmode", "maskedpaths", "readonlypaths", "cgroupparent", "cgroup",
    "runtime", "securityopt",
];

/// The ones Docker masks under /proc by default.
const DEFAULT_MASKED_PATHS: &[&str] = &[
    "/proc/asound", "/proc/acpi", "/proc/kcore", "/proc/keys", "/proc/latency_stats", "/proc/timer_list", "/proc/timer_stats",
    "/proc/sched_debug", "/proc/scsi", "/sys/firmware", "/sys/devices/virtual/powercap",
];
const DEFAULT_READONLY_PATHS: &[&str] = &["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"];

/// Whether a JSON value is "empty" (zero, null, empty list/object): a dangerous field only does harm
/// with a non-empty value.
fn is_empty_json(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_u64() == Some(0) || n.as_i64() == Some(0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// Enforces the policy on HostConfig: the safe fields may carry a value; the known dangerous ones
/// are validated; every other field must be empty. Keys match whatever their case, so a dangerous
/// field cannot sneak in under a different one (`"maskedpaths": []` unmasks /proc on the host).
pub fn check_host_fields(host: &Value) -> Result<(), String> {
    let low = Fields::new(host, "HostConfig")?;
    let empty = |field: &str| is_empty_json(low.get(field));
    // Dangerous fields that may never carry a value.
    if !empty("privileged") {
        return Err("privileged containers (privileged: true) are not allowed".into());
    }
    if !empty("capadd") {
        return Err("adding capabilities (cap_add) is not allowed".into());
    }
    if !empty("devices") || !empty("devicerequests") || !empty("devicecgrouprules") {
        return Err("reaching host devices (devices, gpus) is not allowed".into());
    }
    for (field, name) in
        [("capabilities", "Capabilities"), ("sysctls", "Sysctls"), ("oomkilldisable", "OomKillDisable"), ("tmpfs", "Tmpfs"), ("volumesfrom", "VolumesFrom")]
    {
        if !empty(field) {
            return Err(format!("HostConfig.{name} is not allowed"));
        }
    }
    for (field, name) in [("cgroupparent", "CgroupParent"), ("cgroup", "Cgroup"), ("runtime", "Runtime")] {
        if !empty(field) && low.get(field) != "runc" {
            return Err(format!("HostConfig.{name} may only be empty"));
        }
    }
    // Absent or null = Docker applies its own defaults (safe); an empty or shortened list unmasks
    // /proc, so only exactly the default list is accepted.
    for (field, defaults) in [("maskedpaths", DEFAULT_MASKED_PATHS), ("readonlypaths", DEFAULT_READONLY_PATHS)] {
        let v = low.get(field);
        if v.is_null() {
            continue;
        }
        let got: Option<Vec<&str>> = v.as_array().and_then(|a| a.iter().map(Value::as_str).collect());
        if !got.is_some_and(|got| same_set(&got, defaults)) {
            return Err(format!("HostConfig.{field} may only hold the default values"));
        }
    }
    // Every other field (unknown, or not listed as safe) must be empty.
    for (field, v) in &low.0 {
        if !SAFE.contains(&field.as_str()) && !is_empty_json(v) {
            return Err(format!("the HostConfig.{field} field is not allowed"));
        }
    }
    Ok(())
}

/// Two lists with the same items, regardless of order.
fn same_set(a: &[&str], b: &[&str]) -> bool {
    let (mut a, mut b) = (a.to_vec(), b.to_vec());
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

/// Accepts a namespace mode: empty, the predefined ones, `container:<x>` (returned: the caller
/// checks it belongs to the project) and, for the network, the project's own and Dockfly's. It
/// refuses host and anything unknown.
fn ok_namespace<'a>(mode: &'a str, project: &str, network: &str, net: bool) -> (bool, &'a str) {
    if matches!(mode, "" | "none" | "private" | "default" | "shareable") {
        return (true, "");
    }
    if let Some(target) = mode.strip_prefix("container:") {
        return (!target.is_empty(), target);
    }
    // The project's networks are named "<project>_<name>".
    (net && (mode.starts_with(&format!("{project}_")) || (!network.is_empty() && mode == network)), "")
}

/// Enforces the policy when creating a container. Returns the containers it shares namespaces with
/// (`container:<x>`).
pub fn check_create(body: &Value, project: &str, network: &str, protected: &[String]) -> Result<Vec<String>, String> {
    let req = Fields::new(body, "")?;
    let host = req.get("hostconfig");
    let h = Fields::new(host, "HostConfig")?;
    let mut refs = Vec::new();
    for (name, field, net) in [
        ("pid", "pidmode", false),
        ("ipc", "ipcmode", false),
        ("network_mode", "networkmode", true),
        ("uts", "utsmode", false),
        ("userns", "usernsmode", false),
        ("cgroup", "cgroupnsmode", false),
    ] {
        let mode = as_str(h.get(field), field)?;
        let (ok, target) = ok_namespace(mode, project, network, net);
        if !ok {
            return Err(format!("{name}: {mode:?} is not allowed (only this project's networks or containers)"));
        }
        if !target.is_empty() {
            refs.push(target.to_string());
        }
    }
    let networking = Fields::new(req.get("networkingconfig"), "NetworkingConfig")?;
    match networking.get("endpointsconfig") {
        Value::Null => {}
        Value::Object(endpoints) => {
            for name in endpoints.keys() {
                if !name.starts_with(&format!("{project}_")) && name != network {
                    return Err(format!("network {name} does not belong to this project"));
                }
            }
        }
        _ => return Err(wrong("NetworkingConfig.EndpointsConfig", "an object")),
    }
    check_host_fields(host)?;
    check_host(&req, &h, project, protected)?;
    Ok(refs)
}

fn check_host(req: &Fields, h: &Fields, project: &str, protected: &[String]) -> Result<(), String> {
    if !as_str_map(req.get("labels"), "Labels")?.iter().any(|(k, v)| *k == PROJECT_LABEL && *v == project) {
        return Err(format!("only containers of project {project} can be created"));
    }
    if !as_list(h.get("volumesfrom"), "VolumesFrom")?.is_empty() {
        return Err("volumes_from is not allowed".into());
    }
    if as_bool(h.get("privileged"), "Privileged")? {
        return Err("privileged containers (privileged: true) are not allowed".into());
    }
    let cap_add = as_strs(h.get("capadd"), "CapAdd")?;
    if !cap_add.is_empty() {
        return Err(format!("adding capabilities (cap_add: {}) is not allowed", cap_add.join(", ")));
    }
    if !as_list(h.get("devices"), "Devices")?.is_empty() || !as_list(h.get("devicerequests"), "DeviceRequests")?.is_empty() {
        return Err("reaching host devices (devices, gpus) is not allowed".into());
    }
    // Host namespaces were refused by `ok_namespace` already.
    for o in as_strs(h.get("securityopt"), "SecurityOpt")? {
        // "disable" (label=disable, SELinux off) is not in Go.
        if o.contains("unconfined") || o.starts_with("no-new-privileges:false") || o.contains("disable") {
            return Err(format!("turning off the isolation (security_opt: {o}) is not allowed"));
        }
    }
    for b in as_strs(h.get("binds"), "Binds")? {
        let src = b.split(':').next().unwrap_or_default();
        check_mount(src, src.starts_with('/'), project, protected)?;
    }
    for m in as_list(h.get("mounts"), "Mounts")? {
        let m = Fields::new(m, "HostConfig.Mounts")?;
        let source = as_str(m.get("source"), "Source")?;
        match as_str(m.get("type"), "Type")? {
            "bind" => check_mount(source, true, project, protected)?,
            "volume" => check_mount(source, false, project, protected)?,
            _ => {}
        }
        // A volume with a local DriverConfig and device=/path is a bind to the host (like
        // /volumes/create, but created on the fly inside the create). Source is only a name, so the
        // path is validated here.
        let options = Fields::new(m.get("volumeoptions"), "HostConfig.Mounts.VolumeOptions")?;
        let driver = Fields::new(options.get("driverconfig"), "HostConfig.Mounts.VolumeOptions.DriverConfig")?;
        check_driver_opts(&as_str_map(driver.get("options"), "Options")?, project, protected)?;
    }
    Ok(())
}

/// Blocks a "local" volume whose device is a bind to a forbidden host path. The local driver
/// lowercases the key, so it is compared the same way.
fn check_driver_opts(opts: &[(&str, &str)], project: &str, protected: &[String]) -> Result<(), String> {
    for (k, dev) in opts {
        if k.to_lowercase() == "device" && dev.starts_with('/') {
            check_mount(dev, true, project, protected)?;
        }
    }
    Ok(())
}

/// Vets the source of a mount: a host path (bind) or a named volume (empty = anonymous volume,
/// always new).
pub fn check_mount(src: &str, bind: bool, project: &str, protected: &[String]) -> Result<(), String> {
    if !bind {
        // Compose names the project's volumes "<project>_<name>".
        if !src.is_empty() && !src.starts_with(&format!("{project}_")) {
            return Err(format!(
                "volume {src} does not belong to this project: only the volumes declared in the docker-compose.yml can be mounted"
            ));
        }
        return Ok(());
    }
    let src = clean(src);
    if sensitive_path(&src) {
        return Err(format!("mounting {src} from the host is not allowed"));
    }
    // Neither Dockfly's data nor a directory holding it.
    if protected.iter().any(|p| within(&src, p) || within(p, &src)) {
        return Err(format!("mounting {src} is not allowed: it holds Dockfly's data"));
    }
    Ok(())
}

/// Whether `p` is `dir` or sits inside it.
fn within(p: &str, dir: &str) -> bool {
    p == dir || p.starts_with(&format!("{}/", dir.trim_end_matches('/')))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = "dockfly-web";

    fn create(body: &str) -> Result<Vec<String>, String> {
        let v: Value = serde_json::from_str(body).expect("valid JSON");
        check_create(&v, PROJECT, "dockfly", &["/srv/dockfly/data".to_string()])
    }

    fn ok(host_config: &str) -> String {
        format!(r#"{{"Labels":{{"com.docker.compose.project":"dockfly-web"}},"HostConfig":{host_config}}}"#)
    }

    /// Go's `TestCheckCreate`, every case.
    #[test]
    fn check_create_like_go() {
        let cases: Vec<(&str, String, bool)> = vec![
            ("normal", ok(r#"{"Binds":["dockfly-web_db:/var/lib/postgresql/data"],"NetworkMode":"dockfly-web_default"}"#), true),
            ("anonymous volume and own path", ok(r#"{"Mounts":[{"Type":"volume","Source":""},{"Type":"bind","Source":"/srv/apps/web"}]}"#), true),
            ("another project", r#"{"Labels":{"com.docker.compose.project":"dockfly-other"},"HostConfig":{}}"#.into(), false),
            ("no label", r#"{"HostConfig":{}}"#.into(), false),
            ("privileged", ok(r#"{"Privileged":true}"#), false),
            ("cap_add", ok(r#"{"CapAdd":["SYS_ADMIN"]}"#), false),
            ("devices", ok(r#"{"Devices":[{"PathOnHost":"/dev/sda"}]}"#), false),
            ("gpus", ok(r#"{"DeviceRequests":[{"Count":-1}]}"#), false),
            ("pid host", ok(r#"{"PidMode":"host"}"#), false),
            ("host network", ok(r#"{"NetworkMode":"host"}"#), false),
            ("seccomp", ok(r#"{"SecurityOpt":["seccomp=unconfined"]}"#), false),
            ("socket", ok(r#"{"Binds":["/var/run/docker.sock:/var/run/docker.sock"]}"#), false),
            ("root", ok(r#"{"Binds":["/:/host"]}"#), false),
            ("etc", ok(r#"{"Mounts":[{"Type":"bind","Source":"/etc/../etc/shadow"}]}"#), false),
            ("socket under another path", ok(r#"{"Binds":["/srv/podman.sock:/s"]}"#), false),
            ("Dockfly data", ok(r#"{"Binds":["/srv/dockfly/data/dockfly.db:/x"]}"#), false),
            ("directory holding the Dockfly data", ok(r#"{"Binds":["/srv:/srv"]}"#), false),
            ("volume of another app", ok(r#"{"Binds":["dockfly_data:/data"]}"#), false),
            ("volume of another app through Mounts", ok(r#"{"Mounts":[{"Type":"volume","Source":"dockfly-other_db"}]}"#), false),
            ("volumes_from", ok(r#"{"VolumesFrom":["dockfly"]}"#), false),
            ("pid container (the proxy checks it against Docker)", ok(r#"{"PidMode":"container:dockfly-web-db-1"}"#), true),
            ("network container of the project", ok(r#"{"NetworkMode":"container:dockfly-web-api-1"}"#), true),
            ("network of another app", ok(r#"{"NetworkMode":"other_net"}"#), false),
            ("Dockfly network", ok(r#"{"NetworkMode":"dockfly"}"#), true),
            (
                "endpoint on another app's network",
                r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"NetworkingConfig":{"EndpointsConfig":{"dockfly-web-db_default":{}}}}"#.into(),
                false,
            ),
            (
                "endpoint on its own network and Dockfly's",
                r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"NetworkingConfig":{"EndpointsConfig":{"dockfly-web_default":{},"dockfly":{}}}}"#.into(),
                true,
            ),
            ("ipc shareable", ok(r#"{"IpcMode":"shareable"}"#), true),
            ("sysctls", ok(r#"{"Sysctls":{"net.ipv4.ip_forward":"1"}}"#), false),
            ("empty maskedpaths (unmasks /proc)", ok(r#"{"MaskedPaths":[]}"#), false),
            ("shortened maskedpaths", ok(r#"{"MaskedPaths":["/proc/kcore"]}"#), false),
            ("oomkilldisable", ok(r#"{"OomKillDisable":true}"#), false),
            ("cgroupparent", ok(r#"{"CgroupParent":"/"}"#), false),
            ("runtime of another kind", ok(r#"{"Runtime":"custom"}"#), false),
            ("tmpfs", ok(r#"{"Tmpfs":{"/run":""}}"#), false),
            ("deviceCgroupRules", ok(r#"{"DeviceCgroupRules":["c 1:3 rwm"]}"#), false),
            ("unknown future field", ok(r#"{"FutureEscapeField":true}"#), false),
            (
                "mount local volume binding /",
                ok(r#"{"Mounts":[{"Type":"volume","Source":"dockfly-web_x","VolumeOptions":{"DriverConfig":{"Name":"local","Options":{"type":"none","o":"bind","device":"/"}}}}]}"#),
                false,
            ),
            (
                "mount anonymous volume binding /etc",
                ok(r#"{"Mounts":[{"Type":"volume","Source":"","VolumeOptions":{"DriverConfig":{"Options":{"device":"/etc"}}}}]}"#),
                false,
            ),
            (
                "mount volume binding the Dockfly data",
                ok(r#"{"Mounts":[{"Type":"volume","Source":"dockfly-web_x","VolumeOptions":{"DriverConfig":{"Options":{"device":"/srv/dockfly/data"}}}}]}"#),
                false,
            ),
            (
                "mount volume with a device under its own path",
                ok(r#"{"Mounts":[{"Type":"volume","Source":"dockfly-web_x","VolumeOptions":{"DriverConfig":{"Options":{"device":"/srv/apps/web"}}}}]}"#),
                true,
            ),
            ("lowercased maskedpaths", ok(r#"{"maskedpaths":[]}"#), false),
            ("lowercased readonlypaths", ok(r#"{"readonlypaths":[]}"#), false),
            ("maskedpaths duplicated under another case", ok(r#"{"MaskedPaths":null,"maskedpaths":[]}"#), false),
            ("lowercased sysctls", ok(r#"{"sysctls":{"net.ipv4.ip_forward":"1"}}"#), false),
            ("bind to /var/lib", ok(r#"{"Binds":["/var/lib:/x"]}"#), false),
            ("bind to /var", ok(r#"{"Mounts":[{"Type":"bind","Source":"/var"}]}"#), false),
            (
                "device to /var/lib",
                ok(r#"{"Mounts":[{"Type":"volume","Source":"dockfly-web_x","VolumeOptions":{"DriverConfig":{"Options":{"device":"/var/lib"}}}}]}"#),
                false,
            ),
            ("uts host", ok(r#"{"UTSMode":"host"}"#), false),
            ("userns host", ok(r#"{"UsernsMode":"host"}"#), false),
            ("cgroupns host", ok(r#"{"CgroupnsMode":"host"}"#), false),
            (
                "typical compose",
                ok(r#"{"RestartPolicy":{"Name":"unless-stopped"},"Memory":134217728,"NetworkMode":"dockfly-web_default","CpuRealtimePeriod":0,"CpuRealtimeRuntime":0,"CgroupParent":"","Runtime":"","Cgroup":"","OomKillDisable":false,"Sysctls":null,"MaskedPaths":null,"ReadonlyPaths":null,"Tmpfs":null}"#),
                true,
            ),
            (
                "default maskedpaths",
                ok(r#"{"MaskedPaths":["/proc/asound","/proc/acpi","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/timer_list","/proc/timer_stats","/proc/sched_debug","/proc/scsi","/sys/firmware","/sys/devices/virtual/powercap"]}"#),
                true,
            ),
            ("explicit runc", ok(r#"{"Runtime":"runc"}"#), true),
            (
                "ordinary allowed fields",
                ok(r#"{"RestartPolicy":{"Name":"always"},"Memory":536870912,"CapDrop":["ALL"],"ReadonlyRootfs":true,"Init":true,"Ulimits":[{"Name":"nofile","Soft":1024,"Hard":2048}]}"#),
                true,
            ),
        ];
        for (name, body, allowed) in cases {
            let got = create(&body);
            assert_eq!(got.is_ok(), allowed, "{name}: {got:?}");
        }
        assert_eq!(create(&ok(r#"{"PidMode":"container:dockfly-web-db-1"}"#)).unwrap(), vec!["dockfly-web-db-1"]);
        assert!(create(&ok(r#"{"Privileged":true}"#)).unwrap_err().contains("privileged"));
    }

    /// Docker reads keys whatever their case: so does the policy. Duplicates under that folding and
    /// non-ASCII keys (Go folds ſ→s, K→k) are refused.
    #[test]
    fn json_keys_are_read_like_docker() {
        let label = r#""Labels":{"com.docker.compose.project":"dockfly-web"}"#;
        for body in [
            format!(r#"{{{label},"HostConfig":{{"privileged":true}}}}"#),
            format!(r#"{{{label},"hostconfig":{{"PRIVILEGED":true}}}}"#),
            r#"{"Labels":{"com.docker.compose.project":"dockfly-web"},"labels":{"com.docker.compose.project":"dockfly-other"},"HostConfig":{}}"#.into(),
            r#"{"labels":{"com.docker.compose.project":"dockfly-other"},"HostConfig":{}}"#.into(),
            format!(r#"{{{label},"HostConfig":{{"binds":["/etc:/x"]}}}}"#),
            format!(r#"{{{label},"HostConfig":{{"Privileged":false,"Privileged":true}}}}"#),
            format!(r#"{{{label},"HostConfig":{{"Bindſ":["/etc:/x"]}}}}"#),
            format!(r#"{{{label},"HostConfig":{{"NetworKMode":"host"}}}}"#),
            r#"{"Labelſ":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{}}"#.into(),
            format!(r#"{{{label},"HostConfig":{{"Mounts":[{{"type":"bind","SOURCE":"/etc"}}]}}}}"#),
        ] {
            assert!(create(&body).is_err(), "must be refused: {body}");
        }
        for body in [
            r#"{"labels":{"com.docker.compose.project":"dockfly-web"},"hostconfig":{"binds":["dockfly-web_db:/d"],"networkmode":"dockfly-web_default"}}"#,
            r#"{"LABELS":{"com.docker.compose.project":"dockfly-web"},"HostConfig":{"restartpolicy":{"Name":"always"},"capdrop":["ALL"]}}"#,
        ] {
            assert!(create(body).is_ok(), "must be accepted: {body} → {:?}", create(body));
        }
        assert_eq!(create(&format!(r#"{{{label},"HostConfig":{{"Bindſ":[]}}}}"#)).unwrap_err(), "the key HostConfig.Bindſ is not allowed");
        assert!(create(&format!(r#"{{{label},"HostConfig":{{"Privileged":"yes"}}}}"#)).is_err(), "a wrong type is refused");
    }

    /// Go's `TestCheckRoute`.
    #[test]
    fn check_route_like_go() {
        for (path, allowed) in [
            ("/v1.47/containers/json", true),
            ("/v1.47/images/create", true),
            ("/v1.47/build", true),
            ("/session", true),
            ("/_ping", true),
            ("/v1.47/swarm/init", false),
            ("/v1.47/secrets", false),
            ("/v1.47/plugins/pull", false),
            ("/v1.47/containers/../swarm", false),
            ("/v1.47/system/df", false),
            ("/v1.47/networks/x/connect", true),
        ] {
            let got = check_route("POST", &clean_route(path), "");
            assert_eq!(got.is_ok(), allowed, "{path}: {got:?}");
        }
        assert!(check_route("POST", "/build", "networkmode=host").is_err(), "a build on the host network must not be allowed");
        assert!(check_route("POST", "/build", "networkmode=HOST").is_err());
        assert!(check_route("POST", "/build", "networkmode=%zz&networkmode=host").is_err(), "every value counts");
        assert!(check_route("POST", "/build", "networkmode=container:dockfly").is_err());
        assert!(check_route("POST", "/build", "networkmode=default&t=x").is_ok());
    }

    #[test]
    fn routes_and_paths() {
        assert_eq!(clean_route("/v1.47/containers/json"), "/containers/json");
        assert_eq!(clean_route("/version"), "/version");
        assert_eq!(clean_route("/volumes/x"), "/volumes/x");
        assert_eq!(clean_route("/v1.4.7/containers"), "/.7/containers");
        assert_eq!(clean("//containers/json"), "/containers/json");
        assert_eq!(clean("/a/b/../c/."), "/a/c");
        assert_eq!(clean(""), ".");
        assert!(sensitive_path("/var/lib") && sensitive_path("/etc/x") && sensitive_path("/srv/x.sock") && sensitive_path("/"));
        assert!(!sensitive_path("/srv/apps/web") && !sensitive_path("/variable"));
        let protected = ["/srv/dockfly/data".to_string()];
        assert!(check_mount("/srv", true, PROJECT, &protected).unwrap_err().contains("Dockfly's data"));
        assert!(check_mount("/srv/dockfly/data/x", true, PROJECT, &protected).is_err());
        assert!(check_mount("/srv/dockfly/database", true, PROJECT, &protected).is_ok());
        assert!(check_mount("dockfly-web_db", false, PROJECT, &protected).is_ok());
        assert!(check_mount("dockfly-webdb", false, PROJECT, &protected).is_err());
    }

    #[test]
    fn host_fields() {
        assert!(check_host_fields(&Value::Null).is_ok());
        assert_eq!(check_host_fields(&json!({"FutureEscapeField": 1})).unwrap_err(), "the HostConfig.futureescapefield field is not allowed");
        assert!(check_host_fields(&json!({"FutureEscapeField": 0, "Other": "", "X": [], "Y": {}, "Z": false})).is_ok());
        assert!(check_host_fields(&json!({"ReadonlyPaths": ["/proc/sys", "/proc/fs", "/proc/irq", "/proc/bus", "/proc/sysrq-trigger"]})).is_ok());
        assert!(check_host_fields(&json!({"Cgroup": "runc"})).is_ok());
    }

    #[tokio::test]
    async fn body_limit() {
        let at = Full::new(Bytes::from(vec![b' '; MAX_BODY]));
        assert_eq!(read_body(at).await.unwrap().len(), MAX_BODY);
        let over = Full::new(Bytes::from(vec![b' '; MAX_BODY + 1]));
        assert_eq!(read_body(over).await.unwrap_err(), "the request body is larger than 4 MiB");
        assert_eq!(parse_body(b"  ").unwrap(), Value::Null);
        assert!(parse_body(b"{").unwrap_err().starts_with("invalid body: "));
    }
}
