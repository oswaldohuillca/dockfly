//! MCP: AI agents deploy with an API token.

use axum::Router;

use super::AppState;

pub fn route() -> Router<AppState> {
    Router::new()
}
