//! Remote servers: the API, the agents' endpoints and what apps on a server need from it.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;

use super::AppState;
use crate::apps;
use crate::docker::Docker;
use crate::store::Store;
use crate::tunnel::Hub;

/// The Docker, the network and the probe of each remote server, through its agent's tunnel.
#[allow(dead_code)] // used once the servers API fills this in
pub struct Remotes {
    hub: Arc<Hub>,
    store: Arc<Store>,
}

impl Remotes {
    pub fn new(hub: Arc<Hub>, store: Arc<Store>) -> Remotes {
        Remotes { hub, store }
    }
}

#[async_trait]
impl apps::Remote for Remotes {
    fn docker(&self, _server: i64) -> Option<Docker> {
        None
    }

    fn network(&self, _server: i64) -> String {
        "dockfly".into()
    }

    async fn probe(&self, _server: i64, _hostport: &str, _path: &str) -> bool {
        false
    }
}

/// `/servers`, behind the session checks.
pub fn routes() -> Router<AppState> {
    Router::new()
}

/// `/agent/*`, public: the agents authenticate with their own token.
pub fn agent_routes() -> Router<AppState> {
    Router::new()
}

impl AppState {
    /// Starts what the remote servers need in the background (route pushes, monitors).
    pub fn start_servers(&self) {}
}
