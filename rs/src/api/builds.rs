//! Builds, deploy hooks and the build cache. Task 13 fills this in.

use axum::Router;

use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
