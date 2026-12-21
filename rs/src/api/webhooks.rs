//! The public webhook endpoints (`/hooks/...`). Task 13 fills this in.

use axum::Router;

use super::AppState;

pub fn public_routes() -> Router<AppState> {
    Router::new()
}
