//! `/api/docker`: the containers a proxy host can point at (Go's `internal/api/docker.go`).
//! Skeleton: filled by the Docker API task.

use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/docker/containers", get(containers))
}

/// `GET /api/docker/containers`.
async fn containers() -> Json<Value> {
    Json(json!({"available": false, "containers": []}))
}
