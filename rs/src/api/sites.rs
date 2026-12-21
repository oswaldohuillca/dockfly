//! Site routes: CRUD, uploads and deployments. Task 10 fills this in.

use axum::Router;

use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
