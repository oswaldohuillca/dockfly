//! TCP/UDP streams (Go's `streams.go`). The stream manager adds and removes listeners on
//! every apply, so a change needs no restart: `traefik_restarted` is always `false`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use sea_orm::{DbErr, SqlErr};
use serde::Deserialize;
use serde_json::{Value, json};

use super::domains::is_valid_host;
use super::errors::{ApiError, internal};
use super::users::path_id;
use super::{AppState, JsonBody};
use crate::store::Stream;

const fn bad(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

const PROTOCOL_INVALID: ApiError = bad("stream_protocol_invalid", "The protocol must be tcp or udp");
const PORTS_INVALID: ApiError = bad("stream_ports_invalid", "Ports must be between 1 and 65535");
const HOST_INVALID: ApiError = bad("stream_forward_host_invalid", "Enter the target host (a container, an app or an IP)");
const PORT_RESERVED: ApiError = bad("stream_port_reserved", "Port {port} is used by Dockfly ({addr})");
const PORT_TAKEN: ApiError = bad("stream_port_taken", "There's already a {protocol} stream on port {port}");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "stream_not_found", "Stream not found");

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct StreamInput {
    protocol: String,
    listen_port: i64,
    forward_host: String,
    forward_port: i64,
    enabled: Option<bool>,
}

fn taken(s: &Stream) -> ApiError {
    PORT_TAKEN.with("protocol", &s.protocol).with_num("port", s.listen_port)
}

/// Validates the input; `self_id` is the stream being edited (0 on create).
async fn read_stream(st: &AppState, input: StreamInput, self_id: i64) -> Result<Stream, ApiError> {
    let s = Stream {
        protocol: input.protocol.to_lowercase(),
        listen_port: input.listen_port,
        forward_host: input.forward_host.trim().to_string(),
        forward_port: input.forward_port,
        enabled: input.enabled.unwrap_or(true),
        ..Default::default()
    };
    let port_ok = |p: i64| (1..=65535).contains(&p);
    if s.protocol != "tcp" && s.protocol != "udp" {
        return Err(PROTOCOL_INVALID);
    }
    if !port_ok(s.listen_port) || !port_ok(s.forward_port) {
        return Err(PORTS_INVALID);
    }
    if !is_valid_host(&s.forward_host) {
        return Err(HOST_INVALID);
    }
    if s.protocol == "tcp"
        && let Some(addr) = st.reserved_ports().get(&(s.listen_port as u16))
    {
        return Err(PORT_RESERVED.with_num("port", s.listen_port).with("addr", addr));
    }
    let existing = st.store.list_streams().await.map_err(internal)?;
    if existing.iter().any(|o| o.id != self_id && o.protocol == s.protocol && o.listen_port == s.listen_port) {
        return Err(taken(&s));
    }
    Ok(s)
}

/// A concurrent save got the same port first: same answer as the check above.
fn save_error(e: DbErr, s: &Stream) -> ApiError {
    match e.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => taken(s),
        _ => internal(e),
    }
}

/// `GET /api/streams`. `published` tells whether the port is published on Dockfly's container;
/// unknown (`null`) without Docker or outside a container.
pub async fn list(State(st): State<AppState>) -> Result<Json<Vec<Value>>, ApiError> {
    let list = st.store.list_streams().await.map_err(internal)?;
    let published = match &st.docker {
        Some(d) => d.self_published_ports().await,
        None => None,
    };
    let out = list
        .iter()
        .map(|s| {
            let mut v = serde_json::to_value(s).expect("stream serializes");
            v["published"] = match &published {
                Some(p) => Value::Bool(p.contains(&format!("{}/{}", s.listen_port, s.protocol))),
                None => Value::Null,
            };
            v
        })
        .collect();
    Ok(Json(out))
}

/// Applies the change and answers like Go's `streamChanged`.
async fn changed(st: &AppState, status: StatusCode, s: Option<Stream>) -> Result<(StatusCode, Json<Value>), ApiError> {
    st.apply().await.map_err(internal)?;
    Ok((status, Json(json!({"stream": s, "traefik_restarted": false}))))
}

pub async fn create(
    State(st): State<AppState>,
    JsonBody(input): JsonBody<StreamInput>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let mut s = read_stream(&st, input, 0).await?;
    if let Err(e) = st.store.create_stream(&mut s).await {
        return Err(save_error(e, &s));
    }
    changed(&st, StatusCode::CREATED, Some(s)).await
}

pub async fn update(
    State(st): State<AppState>,
    Path(id): Path<String>,
    JsonBody(input): JsonBody<StreamInput>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let id = path_id(&id)?;
    let existing = st.store.get_stream(id).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    let mut s = read_stream(&st, input, id).await?;
    (s.id, s.created_at) = (id, existing.created_at);
    match st.store.update_stream(&s).await {
        Ok(()) => {}
        Err(DbErr::RecordNotFound(_)) => return Err(NOT_FOUND),
        Err(e) => return Err(save_error(e, &s)),
    }
    changed(&st, StatusCode::OK, Some(s)).await
}

pub async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<(StatusCode, Json<Value>), ApiError> {
    match st.store.delete_stream(path_id(&id)?).await {
        Ok(()) => {}
        Err(DbErr::RecordNotFound(_)) => return Err(NOT_FOUND),
        Err(e) => return Err(internal(e)),
    }
    changed(&st, StatusCode::OK, None).await
}
