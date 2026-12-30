//! What the panel can ask the agent for, over the tunnel's `agent` target: `GET /info`,
//! `GET /stats`, `GET /probe` and the route push `PUT /routes`. It never serves the agent's
//! token or anything of the panel's.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use http_body_util::{BodyExt, Limited, LengthLimitError};
use serde::{Deserialize, Serialize};

use super::proxy::{ApplyError, Core};
use super::wire::Routes;
use crate::docker::Docker;

/// The largest route push accepted (Go's `PUT /dynamic` took the same).
pub const MAX_BODY: usize = 8 << 20;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// What a Go panel's `PUT /dynamic` gets (Decision 1).
pub const DYNAMIC_REFUSED: &str = "this agent takes routes as JSON: update the panel";

/// What the agent reports to the panel; keys and order as Go's.
#[derive(Serialize)]
pub struct Info {
    pub version: String,
    pub hostname: String,
    pub traefik_running: bool,
    pub docker_available: bool,
}

#[derive(Clone)]
pub struct ApiState {
    pub version: String,
    pub docker: Docker,
    pub data_dir: PathBuf,
    pub core: Arc<Core>,
}

pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/info", get(info))
        .route("/stats", get(stats))
        .route("/probe", get(probe))
        .route("/routes", put(put_routes))
        .route("/dynamic", put(dynamic_refused))
        .with_state(state)
}

async fn info(State(st): State<ApiState>) -> Json<Info> {
    Json(Info {
        version: st.version.clone(),
        hostname: crate::docker::client::hostname().unwrap_or_default(),
        traefik_running: st.core.proxy_running(),
        docker_available: st.docker.available().await,
    })
}

async fn stats(State(st): State<ApiState>) -> Response {
    match crate::sysinfo::read(&st.data_dir).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize, Default)]
struct ProbeQuery {
    #[serde(default)]
    addr: String,
    #[serde(default)]
    path: String,
}

/// Whether an app's container is ready: its IP is only reachable from inside this server.
async fn probe(Query(q): Query<ProbeQuery>) -> StatusCode {
    // A path that does not start with `/` could turn the address into a URL's userinfo.
    if !q.path.is_empty() && !q.path.starts_with('/') {
        return StatusCode::BAD_REQUEST;
    }
    match tokio::time::timeout(PROBE_TIMEOUT, crate::probe::ready(&q.addr, &q.path)).await {
        Ok(true) => StatusCode::NO_CONTENT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn put_routes(State(st): State<ApiState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // Refuse early what says it is too big; the limit below covers chunked bodies.
    let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_BODY as u64) {
        return too_large();
    }
    let data = match Limited::new(body, MAX_BODY).collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => return too_large(),
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let routes: Routes = match serde_json::from_slice(&data) {
        Ok(r) => r,
        Err(e) => return invalid(&e.to_string()),
    };
    match st.core.apply(routes).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(ApplyError::Invalid(e)) => invalid(&e),
        Err(ApplyError::Save(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

fn invalid(e: &str) -> Response {
    (StatusCode::BAD_REQUEST, format!("invalid configuration: {e}")).into_response()
}

fn too_large() -> Response {
    (StatusCode::PAYLOAD_TOO_LARGE, "the configuration is too large").into_response()
}

async fn dynamic_refused(_: Body) -> Response {
    (StatusCode::NOT_IMPLEMENTED, DYNAMIC_REFUSED).into_response()
}
