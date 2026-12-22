//! Traffic charts (Task 6).

use axum::Router;

use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}

impl AppState {
    /// Starts the minute collector and the pruning (only with the proxy on). Task 2 and 6.
    pub fn start_traffic(&self) {}
}
