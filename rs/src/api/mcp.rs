//! MCP: AI agents deploy with an API token. A hand-written, stateless JSON-RPC server (POST only,
//! JSON answers). Each tool calls the panel's own router in-process with the caller's own
//! `Authorization`, so validation, roles and error messages are the API's, never a second copy.

use std::future::Future;
use std::io::SeekFrom;
use std::net::{IpAddr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{ALLOW, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Extension, Json, Router};
use futures_util::FutureExt;
use hyper_util::service::TowerToHyperService;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::AppState;
use super::auth_layer::{bearer_user, effective_role, required_role, role_rank, ROLE_FORBIDDEN};
use super::errors::{ApiError, INVALID_API_TOKEN, METHOD_NOT_ALLOWED, TOO_MANY_ATTEMPTS};
use super::json::read_limited;
use super::middleware::ClientIp;
use super::rate_limit::Failures;
use super::sites::DEPLOYMENT_NOT_FOUND;

/// What a tool returns of a build or deploy log: the end is where the failure is.
const LOG_TAIL: u64 = 16 << 10;
/// A request body is read up to this, before any parsing.
const MAX_BODY: usize = 1 << 20;
/// The biggest answer of an in-process API call that a tool reads.
const MAX_ANSWER: usize = 16 << 20;
/// Bad tokens from one IP before it is refused outright (Go's `authAttempts`).
const MAX_FAILURES: u32 = 10;
/// `Failures` forgets an IP after 15 minutes; Go's window was one minute.
const RETRY_AFTER_SECS: &str = "900";
/// Newest first; a client asking for another gets the first.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Dockfly deploys apps (containers) and static sites on the user's own server.\n\
Typical flow: list_apps or create_app, then deploy_app, then get_deployment until its status is \"live\" or \"failed\" (read the log to see why).\n\
An app from a Git repository needs a connection: see list_git_connections.";

const TOO_LARGE: ApiError = ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large", "The request is too large");

/// The fields `PUT /apps/{id}` takes that the app's JSON also carries (`connection_id` comes from
/// `git_connection_id`, `env` from the variables, and `deploy`/`server_id` are for creating).
const APP_FIELDS: [&str; 20] = [
    "name", "source", "image", "repo", "branch", "root_dir", "dockerfile", "compose_file", "compose_service", "port",
    "domains", "ssl", "force_https", "hsts", "volumes", "command", "memory_mb", "cpus", "health_path", "access_list_id",
];

/// Makes `set_env`'s read-merge-write atomic: an agent calls tools in parallel, and two merges of
/// the same app would drop one's variables.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug)]
pub(crate) enum ToolError {
    /// Bad arguments: a JSON-RPC error `-32602`.
    Params(String),
    /// The tool failed: a result with `isError`, the message being the API's.
    Tool(String),
    /// A panic or a broken invariant: a JSON-RPC error `-32603`.
    Internal,
}

/// Runs a tool so that a panic in it is an error, not a dead connection.
pub(crate) async fn guarded<F: Future<Output = Result<Value, ToolError>>>(f: F) -> Result<Value, ToolError> {
    match AssertUnwindSafe(f).catch_unwind().await {
        Ok(r) => r,
        Err(p) => {
            let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned());
            tracing::error!(panic = msg.unwrap_or_default(), "panic in an MCP tool");
            Err(ToolError::Internal)
        }
    }
}

pub fn route() -> Router<AppState> {
    let failures: Arc<Failures<IpAddr>> = Arc::default();
    Router::new()
        .route("/mcp", any(handle))
        .route("/mcp/", any(handle))
        .route("/mcp/{*rest}", any(handle))
        .layer(Extension(failures))
}

/// Groups IPv6 addresses by /64, as the login limits do.
fn bucket(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & (!0u128 << 64)).into()),
        v4 => v4,
    }
}

/// The caller of a tool call: what the in-process request carries so that the API's own auth and
/// role middleware decide. Never `Debug`: it holds the token.
struct Caller {
    /// The first `Authorization` header, the one the gate checked.
    auth: HeaderValue,
    peer: Option<ConnectInfo<SocketAddr>>,
    ip: Option<ClientIp>,
}

async fn handle(State(st): State<AppState>, Extension(failures): Extension<Arc<Failures<IpAddr>>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // Only the failures count, so a working agent is never slowed down; an IP past the limit is
    // refused before its token is even looked up.
    let ip = bucket(parts.extensions.get::<ClientIp>().map_or(IpAddr::from([0, 0, 0, 0]), |c| c.0));
    if failures.blocked(&ip, MAX_FAILURES) {
        let mut res = TOO_MANY_ATTEMPTS.into_response();
        res.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static(RETRY_AFTER_SECS));
        return res;
    }
    // `bearer_user` reads the first `Authorization`, as the API's `require_auth` will for the
    // tools' calls: the gate and the tools never see different tokens.
    match bearer_user(&st, &parts.headers).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            failures.fail(&ip);
            let mut res = INVALID_API_TOKEN.into_response();
            res.headers_mut().insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return res;
        }
        Err(e) => return e.into_response(),
    }
    let Some(auth) = parts.headers.get(AUTHORIZATION).cloned() else { return INVALID_API_TOKEN.into_response() };
    if parts.method != Method::POST {
        let mut res = METHOD_NOT_ALLOWED.into_response();
        res.headers_mut().insert(ALLOW, HeaderValue::from_static("POST"));
        return res;
    }
    // The size is checked before anything is parsed.
    let bytes = match read_limited(body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) if e.contains("length limit") => return TOO_LARGE.into_response(),
        Err(_) => return rpc_error(StatusCode::BAD_REQUEST, Value::Null, -32700, "Parse error"),
    };
    let who = Caller { auth, peer: parts.extensions.get::<ConnectInfo<SocketAddr>>().copied(), ip: parts.extensions.get::<ClientIp>().copied() };
    dispatch(&st, &who, &bytes).await
}

fn rpc_error(status: StatusCode, id: Value, code: i64, message: &str) -> Response {
    (status, Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))).into_response()
}

fn rpc_result(id: Value, result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

async fn dispatch(st: &AppState, who: &Caller, bytes: &[u8]) -> Response {
    // serde_json refuses nesting past 128 levels, so a 5,000-deep body is a parse error.
    let Ok(msg) = serde_json::from_slice::<Value>(bytes) else {
        return rpc_error(StatusCode::BAD_REQUEST, Value::Null, -32700, "Parse error");
    };
    // No batches (MCP dropped them), no `null`, no scalars.
    let Value::Object(mut msg) = msg else {
        return rpc_error(StatusCode::BAD_REQUEST, Value::Null, -32600, "Invalid Request");
    };
    let id = msg.remove("id");
    let method = match msg.remove("method") {
        Some(Value::String(m)) => m,
        // A response from the client to something: nothing to do.
        None if msg.contains_key("result") || msg.contains_key("error") => return StatusCode::ACCEPTED.into_response(),
        _ => return rpc_error(StatusCode::BAD_REQUEST, Value::Null, -32600, "Invalid Request"),
    };
    // A notification has no id and gets no answer.
    let Some(id) = id else { return StatusCode::ACCEPTED.into_response() };
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return rpc_error(StatusCode::BAD_REQUEST, Value::Null, -32600, "Invalid Request");
    }
    let params = msg.remove("params").unwrap_or(Value::Null);
    match method.as_str() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOLS.iter().find(|p| **p == asked).unwrap_or(&PROTOCOLS[1]);
            rpc_result(id, json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "dockfly", "version": crate::VERSION},
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({"tools": tools()})),
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return rpc_error(StatusCode::OK, id, -32602, "Invalid params: a tool name is required");
            };
            let args = params.get("arguments").cloned().unwrap_or(Value::Null);
            match guarded(run_tool(st, who, name, args)).await {
                Ok(result) => rpc_result(id, result),
                Err(ToolError::Tool(m)) => rpc_result(id, json!({"content": [{"type": "text", "text": m}], "isError": true})),
                Err(ToolError::Params(m)) => rpc_error(StatusCode::OK, id, -32602, &m),
                Err(ToolError::Internal) => rpc_error(StatusCode::OK, id, -32603, "Internal error"),
            }
        }
        _ => rpc_error(StatusCode::OK, id, -32601, "Method not found"),
    }
}

// --- Tools ---

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppArgs {
    app_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackArgs {
    app_id: i64,
    deployment_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploymentArgs {
    deployment_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SiteArgs {
    site_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildArgs {
    build_id: i64,
}

/// Never `Debug`: it holds values.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEnvArgs {
    app_id: i64,
    set: Option<std::collections::BTreeMap<String, String>>,
    remove: Option<Vec<String>>,
}

/// Absent or `null` arguments are `{}`; anything the type does not take is an error.
fn args<T: DeserializeOwned>(v: Value) -> Result<T, ToolError> {
    let v = if v.is_null() { json!({}) } else { v };
    serde_json::from_value(v).map_err(|e| ToolError::Params(format!("Invalid params: {e}")))
}

fn text(body: String) -> Value {
    let body = if body.is_empty() { "ok".to_string() } else { body };
    json!({"content": [{"type": "text", "text": body}]})
}

async fn run_tool(st: &AppState, who: &Caller, name: &str, a: Value) -> Result<Value, ToolError> {
    match name {
        "list_apps" => {
            args::<NoArgs>(a)?;
            api(st, who, Method::GET, "/api/apps", None).await.map(text)
        }
        "get_app" => {
            let a: AppArgs = args(a)?;
            api(st, who, Method::GET, &format!("/api/apps/{}", a.app_id), None).await.map(text)
        }
        "list_git_connections" => {
            args::<NoArgs>(a)?;
            api(st, who, Method::GET, "/api/git/connections", None).await.map(text)
        }
        "list_sites" => {
            args::<NoArgs>(a)?;
            api(st, who, Method::GET, "/api/sites", None).await.map(text)
        }
        "create_app" => {
            // Only name and source are always needed; the API checks the rest as it does for the panel.
            let ok = a.as_object().is_some_and(|o| o.contains_key("name") && o.contains_key("source"));
            if !ok {
                return Err(ToolError::Params("Invalid params: name and source are required".into()));
            }
            api(st, who, Method::POST, "/api/apps", Some(&a)).await.map(text)
        }
        "deploy_app" => {
            let a: AppArgs = args(a)?;
            api(st, who, Method::POST, &format!("/api/apps/{}/deploy", a.app_id), None).await.map(text)
        }
        "rollback_app" => {
            let a: RollbackArgs = args(a)?;
            let path = format!("/api/apps/{}/deployments/{}/redeploy", a.app_id, a.deployment_id);
            api(st, who, Method::POST, &path, None).await.map(text)
        }
        "build_site" => {
            let a: SiteArgs = args(a)?;
            api(st, who, Method::POST, &format!("/api/sites/{}/builds", a.site_id), None).await.map(text)
        }
        "get_deployment" => {
            let a: DeploymentArgs = args(a)?;
            allow(st, who, "/api/app-deployments/0/logs").await?;
            let d = match st.store.get_app_deployment(a.deployment_id).await {
                Ok(Some(d)) => d,
                _ => return Err(ToolError::Tool(DEPLOYMENT_NOT_FOUND.text())),
            };
            let log = tail_file(st.apps.log_path(d.id)).await;
            Ok(text(json!({"status": d, "log": log}).to_string()))
        }
        "get_build" => {
            let a: BuildArgs = args(a)?;
            allow(st, who, "/api/builds/0/logs").await?;
            let b = match st.store.get_build(a.build_id).await {
                Ok(Some(b)) => b,
                _ => return Err(ToolError::Tool("Build not found".into())),
            };
            let log = tail_file(st.builds.log_path(b.id)).await;
            Ok(text(json!({"status": b, "log": log}).to_string()))
        }
        "set_env" => set_env(st, who, args(a)?).await,
        other => Err(ToolError::Params(format!("Invalid params: unknown tool {other:?}"))),
    }
}

/// Runs an API request with the caller's own token, through the whole router (auth, roles and
/// all). Returns the body, or the API's `error` text when the status is 400 or above.
async fn api(st: &AppState, who: &Caller, method: Method, path: &str, body: Option<&Value>) -> Result<String, ToolError> {
    let router = st.mcp_api.get().cloned().ok_or(ToolError::Internal)?;
    let payload = match body {
        Some(b) => Body::from(serde_json::to_vec(b).map_err(|_| ToolError::Internal)?),
        None => Body::empty(),
    };
    let mut req = axum::http::Request::builder().method(method).uri(path).body(payload).map_err(|_| ToolError::Internal)?;
    let h = req.headers_mut();
    h.insert(AUTHORIZATION, who.auth.clone());
    h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(p) = who.peer {
        req.extensions_mut().insert(p);
    }
    if let Some(ip) = who.ip {
        req.extensions_mut().insert(ip);
    }
    let res = match hyper::service::Service::call(&TowerToHyperService::new(router), req).await {
        Ok(r) => r,
        Err(never) => match never {},
    };
    let status = res.status();
    let bytes = read_limited(res.into_body(), MAX_ANSWER).await.map_err(|_| ToolError::Internal)?;
    if status.as_u16() >= 400 {
        // Only the `error` field, never the rest of the body.
        let msg = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v["error"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
            .unwrap_or_else(|| status.canonical_reason().unwrap_or("Error").to_string());
        return Err(ToolError::Tool(msg));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Applies the API's own token and role check to a tool that reads something no JSON route
/// serves (the logs are streamed).
async fn allow(st: &AppState, who: &Caller, path: &str) -> Result<(), ToolError> {
    let mut h = HeaderMap::new();
    h.insert(AUTHORIZATION, who.auth.clone());
    match bearer_user(st, &h).await {
        Ok(Some((u, t))) if role_rank(effective_role(&u, Some(&t))) >= role_rank(required_role(&Method::GET, path)) => Ok(()),
        Ok(Some(_)) => Err(ToolError::Tool(ROLE_FORBIDDEN.text())),
        Ok(None) => Err(ToolError::Tool(INVALID_API_TOKEN.text())),
        Err(_) => Err(ToolError::Internal),
    }
}

/// The end of a log; empty when it does not exist yet.
async fn tail_file(path: PathBuf) -> String {
    let Ok(mut f) = tokio::fs::File::open(path).await else { return String::new() };
    if f.metadata().await.is_ok_and(|m| m.len() > LOG_TAIL) {
        let _ = f.seek(SeekFrom::End(-(LOG_TAIL as i64))).await;
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// Merges the change into the app's variables on the server, so the current values never travel
/// to the agent (and from there to its model).
async fn set_env(st: &AppState, who: &Caller, a: SetEnvArgs) -> Result<Value, ToolError> {
    let _guard = ENV_LOCK.lock().await;
    let path = format!("/api/apps/{}", a.app_id);
    let current: Value = serde_json::from_str(&api(st, who, Method::GET, &path, None).await?).map_err(|_| ToolError::Internal)?;
    let app = current["app"].as_object().ok_or(ToolError::Internal)?;
    // Only what the update takes: it refuses the rest (`id`, `state`, the timestamps...).
    let mut update: Map<String, Value> = APP_FIELDS.iter().filter_map(|k| app.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
    if let Some(id) = app.get("git_connection_id").and_then(Value::as_i64) {
        update.insert("connection_id".into(), json!(id));
    }
    // The raw answer holds the values: it is never put in an error.
    let mut env: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&api(st, who, Method::GET, &format!("{path}/env"), None).await?).map_err(|_| ToolError::Internal)?;
    env.extend(a.set.unwrap_or_default());
    for name in a.remove.unwrap_or_default() {
        env.remove(&name);
    }
    update.insert("env".into(), json!(env));
    api(st, who, Method::PUT, &path, Some(&Value::Object(update))).await?;
    Ok(text(json!({"variables": env.keys().collect::<Vec<_>>()}).to_string()))
}

// --- Tool definitions ---

fn schema(props: Value, required: &[&str]) -> Value {
    let mut s = json!({"type": "object", "properties": props, "additionalProperties": false});
    if !required.is_empty() {
        s["required"] = json!(required);
    }
    s
}

fn tool(name: &str, title: &str, description: &str, read_only: bool, input: Value) -> Value {
    let mut annotations = json!({"title": title});
    if read_only {
        annotations["readOnlyHint"] = json!(true);
    }
    json!({"name": name, "description": description, "inputSchema": input, "annotations": annotations})
}

fn tools() -> Vec<Value> {
    let int = |d: &str| json!({"type": "integer", "description": d});
    let string = || json!({"type": "string"});
    let app = || schema(json!({"app_id": int("numeric id of the app, from list_apps")}), &["app_id"]);
    let none = || schema(json!({}), &[]);
    let create = schema(json!({
        "name": string(), "source": {"type": "string", "description": "image, git (builds a Dockerfile) or compose"},
        "image": string(), "connection_id": {"type": "integer"}, "repo": string(), "branch": string(),
        "root_dir": string(), "dockerfile": string(), "compose_file": string(), "compose_service": string(),
        "port": {"type": "integer"}, "domains": {"type": "array", "items": string()},
        "ssl": {"type": "boolean"}, "force_https": {"type": "boolean"}, "hsts": {"type": "boolean"},
        "env": {"type": "object", "additionalProperties": string()},
        "volumes": {"type": "array", "items": schema(json!({"name": string(), "path": string()}), &[])},
        "command": string(), "memory_mb": {"type": "integer"}, "cpus": {"type": "number"}, "health_path": string(),
        "access_list_id": {"type": "integer"}, "deploy": {"type": "boolean", "description": "deploy right after creating it"},
        "server_id": {"type": "integer", "description": "the remote server to create it on"},
    }), &["name", "source"]);
    vec![
        tool("list_apps", "List apps", "List the apps with their state, domains and current deployment.", true, none()),
        tool("get_app", "Get app", "One app with its settings and its last 20 deployments.", true, app()),
        tool("list_git_connections", "List Git connections",
            "GitHub and GitLab accounts linked to Dockfly; create_app needs the id of one to deploy from a repository.", true, none()),
        tool("list_sites", "List sites", "List the static sites.", true, none()),
        tool("create_app", "Create app",
            "Create an app. source \"image\" needs image; \"git\" (Dockerfile) and \"compose\" need connection_id, repo and branch. \
Set port and domains to publish it on the web, and deploy to start the first deployment right away.", false, create),
        tool("deploy_app", "Deploy app",
            "Deploy the app again: pulls the image or builds the repository's latest commit. Returns the deployment; follow it with get_deployment.",
            false, app()),
        tool("rollback_app", "Roll back app", "Put an earlier deployment of the app back, reusing its image without building.", false,
            schema(json!({"app_id": int("numeric id of the app"),
                "deployment_id": int("an earlier deployment of this app, from get_app")}), &["app_id", "deployment_id"])),
        tool("build_site", "Build site",
            "Build and publish a site linked to a repository. Returns the build; follow it with get_build.", false,
            schema(json!({"site_id": int("numeric id of the site, from list_sites")}), &["site_id"])),
        tool("get_deployment", "Get deployment", "Status of an app deployment (queued, running, live, failed…) and the end of its log.", true,
            schema(json!({"deployment_id": int("id returned by deploy_app, create_app or rollback_app")}), &["deployment_id"])),
        tool("get_build", "Get build", "Status of a site build and the end of its log.", true,
            schema(json!({"build_id": int("id returned by build_site")}), &["build_id"])),
        tool("set_env", "Set environment variables",
            "Add, replace or delete environment variables of an app. Returns the variable names only, never the values. Takes effect on the next deploy_app.",
            false, schema(json!({"app_id": int("numeric id of the app"),
                "set": {"type": "object", "additionalProperties": string(), "description": "variables to add or replace"},
                "remove": {"type": "array", "items": string(), "description": "names of variables to delete"}}), &["app_id"])),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn panic_in_a_tool_is_an_error() {
        let r = guarded(async {
            if true {
                panic!("boom");
            }
            Ok(json!(1))
        })
        .await;
        assert!(matches!(r, Err(ToolError::Internal)));
        // The next call is unaffected.
        assert!(matches!(guarded(async { Ok(json!(1)) }).await, Ok(v) if v == json!(1)));
    }

    #[test]
    fn tools_have_a_schema_and_a_title() {
        let all = tools();
        assert_eq!(all.len(), 11);
        for t in &all {
            assert!(t["inputSchema"]["type"] == "object", "{t}");
            assert!(t["annotations"]["title"].is_string(), "{t}");
            let read = ["list_apps", "get_app", "list_git_connections", "list_sites", "get_deployment", "get_build"];
            assert_eq!(t["annotations"]["readOnlyHint"] == true, read.contains(&t["name"].as_str().unwrap()), "{t}");
        }
        let create = all.iter().find(|t| t["name"] == "create_app").unwrap();
        assert_eq!(create["inputSchema"]["required"], json!(["name", "source"]));
    }

    #[test]
    fn arguments_are_strict() {
        assert!(args::<AppArgs>(json!({"app_id": 1})).is_ok());
        assert!(args::<AppArgs>(Value::Null).is_err());
        assert!(args::<AppArgs>(json!({"app_id": 1.5})).is_err());
        assert!(args::<AppArgs>(json!({"app_id": "1/../../tokens"})).is_err());
        assert!(args::<AppArgs>(json!({"app_id": 1, "extra": true})).is_err());
        assert!(args::<NoArgs>(Value::Null).is_ok());
        assert!(args::<SetEnvArgs>(json!({"app_id": 1, "set": null, "remove": null})).is_ok());
        assert!(args::<SetEnvArgs>(json!({"app_id": 1, "set": {"A": 1}})).is_err());
    }

    #[test]
    fn ipv6_is_bucketed_by_64() {
        let k = |s: &str| bucket(s.parse().unwrap());
        assert_eq!(k("2001:db8::1:2:3:4"), k("2001:db8::ffff:0:0:1"));
        assert_eq!(k("10.0.0.1"), "10.0.0.1".parse::<IpAddr>().unwrap());
    }
}
