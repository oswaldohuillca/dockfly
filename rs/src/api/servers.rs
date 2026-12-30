//! Remote servers (Go's `servers.go`): the API, the agents' endpoints and what apps on a server
//! need from it. Each server runs `dockfly agent`, which connects to the panel through the
//! tunnel; the panel uses its Docker to deploy the apps and pushes it the routes of its apps.
//!
//! The agent's token is shown once (create and rotate) and only its hash is stored: it never
//! appears in a log or an error.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::{FutureExt, StreamExt, stream};
use regex::Regex;
use sea_orm::SqlErr;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use super::auth_layer::hash_token;
use super::errors::{ApiError, internal};
use super::middleware::ClientIp;
use super::users::path_id;
use super::{AppState, JsonBody, collection};
use crate::agent::wire;
use crate::apps;
use crate::docker::Docker;
use crate::docker::client::Dial;
use crate::proxy::route::{Middleware, Route};
use crate::store::{SETTING_PUBLIC_URL, Server, Store};
use crate::sysinfo::{self, Stats};
use crate::tunnel::{Hub, Info, TARGET_DOCKER};

const AGENT_TOKEN_PREFIX: &str = "dfa_";
/// The agent's `/stats` answer is a few hundred bytes; Go reads at most this much.
const STATS_MAX: usize = 1 << 16;
const DEFAULT_IMAGE: &str = "ghcr.io/oswaldohuillca/dockfly:latest";
const NO_PUBLIC_URL: &str =
    "set the panel's public URL (https://) in Integrations first: the agent connects to it and the channel has to be encrypted";
/// Logged once per connection when an agent has no `PUT /routes` (a Go agent).
const TOO_OLD_FOR_ROUTES: &str = "the agent is too old to receive routes: update it";

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?$").expect("valid regex"));

const INVALID_NAME: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "server_invalid_name",
    "The name can only contain lowercase letters, numbers and hyphens",
);
const NAME_TAKEN: ApiError = ApiError::new(StatusCode::CONFLICT, "server_name_taken", "A server with that name already exists");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "server_not_found", "Server not found");
const HAS_APPS: ApiError = ApiError::new(StatusCode::CONFLICT, "server_has_apps", "The server has {count} apps: delete them first");
// The stats errors all answer 503, as Go's `writeErrorFrom(w, 503, ...)`.
const OFFLINE: ApiError = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "server_offline", "The server is not connected");
const STATS_UNAVAILABLE: ApiError =
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "server_stats_unavailable", "Couldn't read the server's resources");
const AGENT_OUTDATED: ApiError = ApiError::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "agent_outdated",
    "The server's agent is too old to report resources: update it",
);
const TOKEN_MISSING: ApiError = ApiError::new(StatusCode::UNAUTHORIZED, "agent_token_missing", "The server token is missing");
const TOKEN_INVALID: ApiError =
    ApiError::new(StatusCode::UNAUTHORIZED, "agent_token_invalid", "Invalid server token: generate a new one in the panel");

/// The ordering of the route pushes to one server: they go one at a time and one that has gone
/// stale (another came after it) is not sent at all.
struct Slot {
    lock: Arc<AsyncMutex<()>>,
    generation: u64,
}

/// The Docker, the network and the probe of each remote server, through its agent's tunnel, and the
/// route pushes.
pub struct Remotes {
    hub: Arc<Hub>,
    #[allow(dead_code)] // the servers' names reach `push` from the callers
    store: Arc<Store>,
    /// One Docker client per server, made on first use.
    clients: Mutex<HashMap<i64, Docker>>,
    pushes: Mutex<HashMap<i64, Slot>>,
    /// The servers whose agent has no `PUT /routes`, already warned about on this connection.
    warned: Mutex<HashSet<i64>>,
}

impl Remotes {
    pub fn new(hub: Arc<Hub>, store: Arc<Store>) -> Remotes {
        Remotes { hub, store, clients: Mutex::default(), pushes: Mutex::default(), warned: Mutex::default() }
    }

    /// Forgets what is kept for a deleted server.
    fn forget(&self, id: i64) {
        self.clients.lock().unwrap().remove(&id);
        self.pushes.lock().unwrap().remove(&id);
        self.warned.lock().unwrap().remove(&id);
    }

    /// A new connection of the agent: the too-old warning is due again.
    fn connected(&self, id: i64) {
        self.warned.lock().unwrap().remove(&id);
    }

    /// Claims the next push slot of a server.
    fn claim(&self, id: i64) -> (Arc<AsyncMutex<()>>, u64) {
        let mut pushes = self.pushes.lock().unwrap();
        let slot = pushes.entry(id).or_insert_with(|| Slot { lock: Arc::default(), generation: 0 });
        slot.generation += 1;
        (slot.lock.clone(), slot.generation)
    }

    fn is_latest(&self, id: i64, generation: u64) -> bool {
        self.pushes.lock().unwrap().get(&id).is_some_and(|s| s.generation == generation)
    }

    /// Sends a server the routes of its apps, with only the middlewares those routes use (the
    /// access-list hashes of other servers must not leak to this one). The slot is claimed now, so
    /// pushes are numbered in call order; the sending is a task of its own, bounded by the agent
    /// call's 30 s. A push that a newer one has overtaken by the time its turn comes is dropped.
    pub fn push(self: &Arc<Self>, id: i64, name: &str, routes: &[Route], middlewares: &BTreeMap<String, Middleware>) -> JoinHandle<()> {
        let body = serde_json::to_vec(&wire::Routes::from_plan(routes, middlewares)).expect("routes serialize");
        let (lock, generation) = self.claim(id);
        let (me, name) = (self.clone(), name.to_string());
        tokio::spawn(async move {
            let _turn = lock.lock().await;
            if !me.is_latest(id, generation) {
                return; // a newer configuration is already on its way
            }
            match me.hub.agent_call(id, Method::PUT, "/routes", Some(body)).await {
                Ok((status, _)) if status.is_success() => {}
                // A Go agent: it takes Traefik's YAML only. Once per connection, and never to the
                // user: the server just keeps the configuration it had.
                Ok((StatusCode::NOT_FOUND, _)) => {
                    if me.warned.lock().unwrap().insert(id) {
                        tracing::warn!(server = %name, "{TOO_OLD_FOR_ROUTES}");
                    }
                }
                Ok((status, _)) => tracing::warn!(server = %name, %status, "sending the routes to the server: the agent refused them"),
                Err(e) => tracing::warn!(server = %name, error = %e, "sending the routes to the server"),
            }
        })
    }
}

#[async_trait]
impl apps::Remote for Remotes {
    /// `None` while the agent is not connected, as the trait says: nothing is queued for a server
    /// that cannot be reached.
    fn docker(&self, server: i64) -> Option<Docker> {
        self.hub.online(server)?;
        let mut clients = self.clients.lock().unwrap();
        if let Some(d) = clients.get(&server) {
            return Some(d.clone());
        }
        let hub = self.hub.clone();
        let dial: Dial = Arc::new(move || {
            let hub = hub.clone();
            async move { hub.dial(server, TARGET_DOCKER).await.map_err(io::Error::other) }.boxed()
        });
        // It outlives the connection: a dial after the agent drops fails with "the server is not connected".
        let docker = Docker::connect_remote(dial, &format!("server {server}")).ok()?;
        clients.insert(server, docker.clone());
        Some(docker)
    }

    /// The network its agent reported when it connected.
    fn network(&self, server: i64) -> String {
        self.hub.online(server).map(|i| i.network).filter(|n| !n.is_empty()).unwrap_or_else(|| "dockfly".into())
    }

    /// Asks the agent whether the app answers: true only on 204.
    async fn probe(&self, server: i64, hostport: &str, path: &str) -> bool {
        let query = url::form_urlencoded::Serializer::new(String::new()).append_pair("addr", hostport).append_pair("path", path).finish();
        let call = self.hub.agent_call(server, Method::GET, &format!("/probe?{query}"), None).await;
        matches!(call, Ok((StatusCode::NO_CONTENT, _)))
    }
}

/// A server as the API shows it: its fields, then whether its agent is connected and its apps.
#[derive(Serialize)]
struct ServerView {
    #[serde(flatten)]
    server: Server,
    online: bool,
    apps: i64,
}

// Typed, not `json!`: a `Value` would sort the keys, and Go keeps the struct's order.
async fn view_all(st: &AppState) -> Result<Vec<ServerView>, ApiError> {
    let mut out = Vec::new();
    for sv in st.store.list_servers().await.map_err(internal)? {
        let apps = st.store.count_server_apps(sv.id).await.unwrap_or(0);
        let online = st.hub.online(sv.id).is_some();
        out.push(ServerView { server: sv, online, apps });
    }
    Ok(out)
}

async fn list(State(st): State<AppState>) -> Result<Json<Vec<ServerView>>, ApiError> {
    Ok(Json(view_all(&st).await?))
}

async fn load_server(st: &AppState, id: &str) -> Result<Server, ApiError> {
    st.store.get_server(path_id(id)?).await.map_err(internal)?.ok_or(NOT_FOUND)
}

/// `GET /servers/{id}/stats`: the CPU, memory and disk usage. The id 0 is this panel; a remote
/// server is asked of its agent.
async fn stats(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Stats>, ApiError> {
    if id == "0" {
        return sysinfo::read(&st.config.data_dir).await.map(Json).map_err(|_| STATS_UNAVAILABLE);
    }
    let server = load_server(&st, &id).await?;
    Ok(Json(st.remote_stats(server.id).await?))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct CreateInput {
    name: String,
}

/// An agent token: shown once, only its hash is stored.
fn new_token() -> String {
    let mut raw = [0u8; 24];
    rand::fill(&mut raw[..]);
    format!("{AGENT_TOKEN_PREFIX}{}", data_encoding::HEXLOWER.encode(&raw))
}

async fn create(State(st): State<AppState>, JsonBody(input): JsonBody<CreateInput>) -> Result<(StatusCode, Json<Value>), ApiError> {
    let name = input.name.trim().to_lowercase();
    if !NAME.is_match(&name) {
        return Err(INVALID_NAME);
    }
    let token = new_token();
    let mut server = Server { name, token_hash: hash_token(&token), ..Default::default() };
    st.store.create_server(&mut server).await.map_err(|e| match e.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => NAME_TAKEN,
        _ => internal(e),
    })?;
    let (command, warning) = st.join_command(&token).await;
    let view = ServerView { server: server.clone(), online: false, apps: 0 };
    Ok((StatusCode::CREATED, Json(json!({"server": view, "token": token, "command": command, "warning": warning}))))
}

/// Issues a new token: the previous one stops working and its connected agent is kicked.
async fn rotate_token(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let server = load_server(&st, &id).await?;
    let token = new_token();
    st.store.set_server_token(server.id, &hash_token(&token)).await.map_err(internal)?;
    st.hub.disconnect(server.id);
    let (command, warning) = st.join_command(&token).await;
    Ok(Json(json!({"token": token, "command": command, "warning": warning})))
}

async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let server = load_server(&st, &id).await?;
    let count = st.store.count_server_apps(server.id).await.map_err(internal)?;
    if count > 0 {
        return Err(HAS_APPS.with_num("count", count));
    }
    st.store.delete_server(server.id).await.map_err(internal)?;
    st.hub.disconnect(server.id);
    st.remotes.forget(server.id);
    Ok(StatusCode::NO_CONTENT)
}

/// The server of the agent's token. Anything but a `dfa_` bearer token is "missing", so a user's
/// API token (or none) never reaches the lookup.
async fn agent_server(st: &AppState, headers: &HeaderMap) -> Result<Server, ApiError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| t.starts_with(AGENT_TOKEN_PREFIX))
        .ok_or(TOKEN_MISSING)?;
    st.store.server_by_token_hash(&hash_token(token)).await.map_err(internal)?.ok_or(TOKEN_INVALID)
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
}

/// Notes the end of an agent's control connection, whoever ended it: it records the last time the
/// agent was seen and logs. Dropped with the response body.
struct Disconnected {
    st: AppState,
    id: i64,
    name: String,
    addr: String,
    version: String,
}

impl Drop for Disconnected {
    fn drop(&mut self) {
        // No runtime (shutting down): nobody is left to record it.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let (st, id, name, addr, version) = (self.st.clone(), self.id, self.name.clone(), self.addr.clone(), self.version.clone());
        runtime.spawn(async move {
            let _ = st.store.server_seen(id, &addr, &version).await;
            tracing::info!(server = %name, "agent disconnected");
        });
    }
}

/// `GET /agent/control`: the agent's long-lived channel (ndjson).
async fn agent_control(State(st): State<AppState>, req: Request) -> Result<Response, ApiError> {
    let server = agent_server(&st, req.headers()).await?;
    let addr = req.extensions().get::<ClientIp>().map(|c| c.0.to_string()).unwrap_or_default();
    let version = header_text(req.headers(), "x-dockfly-agent-version");
    let network = Some(header_text(req.headers(), "x-dockfly-agent-network")).filter(|n| !n.is_empty()).unwrap_or_else(|| "dockfly".into());
    let _ = st.store.server_seen(server.id, &addr, &version).await;
    tracing::info!(server = %server.name, ip = %addr, %version, "agent connected");
    let info = Info { version: version.clone(), hostname: String::new(), addr: addr.clone(), network, since: Utc::now() };
    let (head, body) = st.hub.serve_control(server.id, info).into_parts();
    // The hub's session ends when this body is dropped: the guard goes with it.
    let guard = Disconnected { st, id: server.id, name: server.name, addr, version };
    let body = axum::body::Body::from_stream(stream::unfold((body.into_data_stream(), guard), |(mut data, guard)| async move {
        data.next().await.map(|chunk| (chunk, (data, guard)))
    }));
    Ok(Response::from_parts(head, body))
}

/// `POST /agent/data/{conn_id}`: a data connection the agent opened because the panel asked.
async fn agent_data(State(st): State<AppState>, Path(conn_id): Path<String>, req: Request) -> Response {
    match agent_server(&st, req.headers()).await {
        Ok(server) => st.hub.serve_data(server.id, &conn_id, req),
        Err(e) => e.into_response(),
    }
}

/// `/servers`, behind the session checks.
pub fn routes() -> Router<AppState> {
    collection(Router::new(), "/servers", get(list).post(create))
        .route("/servers/{id}", delete(remove))
        .route("/servers/{id}/stats", get(stats))
        .route("/servers/{id}/token", post(rotate_token))
}

/// `/agent/*`, public: the agents authenticate with their own token.
pub fn agent_routes() -> Router<AppState> {
    Router::new().route("/agent/control", get(agent_control)).route("/agent/data/{conn_id}", post(agent_data))
}

impl AppState {
    /// Starts what the remote servers need in the background: every time an agent connects, the
    /// routes are published again (which sends it its own).
    pub fn start_servers(&self) {
        let st = self.clone();
        self.hub.set_on_connect(Arc::new(move |id| {
            st.remotes.connected(id);
            let st = st.clone();
            tokio::spawn(async move {
                if let Err(e) = st.apply().await {
                    tracing::warn!(error = %format!("{e:#}"), "applying the configuration");
                }
            });
        }));
    }

    /// Sends every connected server the routes of its apps. A disconnected server keeps its last
    /// configuration: its apps keep serving, and it gets the new one when it connects again.
    pub(super) async fn push_servers(&self, routes: &BTreeMap<i64, Vec<Route>>, middlewares: &BTreeMap<String, Middleware>) {
        let Ok(servers) = self.store.list_servers().await else { return };
        for sv in servers.iter().filter(|sv| self.hub.online(sv.id).is_some()) {
            self.remotes.push(sv.id, &sv.name, routes.get(&sv.id).map(Vec::as_slice).unwrap_or(&[]), middlewares);
        }
    }

    /// A server's resources, asked of its agent.
    pub async fn remote_stats(&self, id: i64) -> Result<Stats, ApiError> {
        if self.hub.online(id).is_none() {
            return Err(OFFLINE);
        }
        let (status, body) = self.hub.agent_call(id, Method::GET, "/stats", None).await.map_err(|_| STATS_UNAVAILABLE)?;
        match status {
            StatusCode::OK => {}
            // An agent older than this version has no /stats.
            StatusCode::NOT_FOUND => return Err(AGENT_OUTDATED),
            _ => return Err(STATS_UNAVAILABLE),
        }
        serde_json::from_slice(&body[..body.len().min(STATS_MAX)]).map_err(|_| STATS_UNAVAILABLE)
    }

    /// The command to run on a new server to connect it, and a warning (instead of the command)
    /// when the public HTTPS URL is missing: the agent's token and the server's Docker API travel
    /// over that channel, so it has to be encrypted.
    pub async fn join_command(&self, token: &str) -> (String, String) {
        let panel = self.store.get_setting(SETTING_PUBLIC_URL).await.unwrap_or_default();
        if !panel.starts_with("https://") {
            return (String::new(), NO_PUBLIC_URL.into());
        }
        let image = self.self_image.get().filter(|i| !i.is_empty()).map_or(DEFAULT_IMAGE, String::as_str);
        let command = format!(
            "docker run -d --name dockfly-agent --restart unless-stopped \\\n  -p 80:80 -p 443:443 \\\n  -v /var/run/docker.sock:/var/run/docker.sock \\\n  -v dockfly-agent:/data \\\n  {image} agent --join {panel} --token {token}"
        );
        (command, String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let (max, over) = ("a".repeat(32), "a".repeat(33));
        for ok in ["a", "madrid-1", "0", "a-b", max.as_str()] {
            assert!(NAME.is_match(ok), "{ok}");
        }
        for bad in ["", "-x", "x-", "Bad Name", "ñ", over.as_str(), "a_b", "a.b"] {
            assert!(!NAME.is_match(bad), "{bad}");
        }
    }

    #[test]
    fn tokens_have_the_prefix_and_differ() {
        let (a, b) = (new_token(), new_token());
        assert!(a.starts_with("dfa_") && a.len() == 4 + 48, "{a}");
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn only_the_last_claim_is_current() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
        let remotes = Remotes::new(Arc::default(), store);
        let (_, first) = remotes.claim(1);
        let (_, second) = remotes.claim(1);
        let (_, other) = remotes.claim(2);
        assert!(!remotes.is_latest(1, first) && remotes.is_latest(1, second));
        assert!(remotes.is_latest(2, other), "servers count apart");
    }
}
