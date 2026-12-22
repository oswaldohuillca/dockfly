//! The full backup download and the restore upload (Task 4).

use axum::Router;

use super::AppState;

/// `POST /backup/restore`, public: it asks for the password or the setup code itself.
pub fn public_routes() -> Router<AppState> {
    Router::new()
}

pub fn routes() -> Router<AppState> {
    Router::new()
}
