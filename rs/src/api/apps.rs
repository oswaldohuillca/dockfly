//! `/api/apps`: apps, their deployments, logs, stats and console (Go's `internal/api/apps.go`).
//! Skeleton: filled by the apps API task.

use axum::Router;

use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
