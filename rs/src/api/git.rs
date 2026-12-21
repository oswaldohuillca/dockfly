//! Git accounts, repositories and a site's git configuration. Task 11 fills this in.

use axum::Router;

use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
