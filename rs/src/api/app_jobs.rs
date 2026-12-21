//! `/api/apps/{id}/jobs`: scheduled jobs (Go's `internal/api/app_jobs.go`). Skeleton: filled by the
//! apps API task.

use axum::Router;

use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
