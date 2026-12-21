//! The loopback HTTP server that serves the sites; the site is picked from the Host header.
//! Task 5 fills in the handler.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::Router;
use axum::http::StatusCode;

/// What one host serves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Route {
    /// `None` if the site has no deployments yet.
    pub dir: Option<PathBuf>,
    pub deployment_id: i64,
    pub spa: bool,
}

#[derive(Default)]
pub struct Server {
    routes: ArcSwap<HashMap<String, Route>>,
}

impl Server {
    /// Replaces every route at once.
    pub fn set_routes(&self, routes: HashMap<String, Route>) {
        self.routes.store(Arc::new(routes));
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new().fallback(move || {
            let _ = &self.routes; // Task 5: pick the route from the Host header
            async { StatusCode::NOT_FOUND }
        })
    }
}
