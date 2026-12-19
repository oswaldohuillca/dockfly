//! The HTTP API: router, shared state and middleware chain.

pub mod errors;
pub mod json;
pub mod middleware;

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::any;
use tower_http::catch_panic::CatchPanicLayer;

use crate::auth::Signer;
use crate::config::Config;
use crate::secrets;
use crate::store::Store;

pub use errors::ApiError;
pub use json::JsonBody;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub signer: Arc<Signer>,
    pub secrets: Arc<secrets::Box>,
    pub config: Arc<Config>,
}

impl AppState {
    /// Opens the database and loads (creating them if needed) the key files.
    pub async fn open(config: Config) -> Result<AppState> {
        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("creating {}", config.data_dir.display()))?;
        Ok(AppState {
            store: Arc::new(Store::open(&config.database_path).await?),
            signer: Arc::new(Signer::load_or_create(&config.data_dir.join("secret.key"))?),
            secrets: Arc::new(secrets::Box::load_or_create(
                &config.data_dir.join("encryption.key"),
            )?),
            config: Arc::new(config),
        })
    }
}

/// The whole app. Layers are listed innermost first, so the request goes
/// through them in the reverse order of the calls.
pub fn router(state: AppState) -> Router {
    router_with(state, Router::new())
}

/// `router` plus extra `/api` routes (a hook for tests; production routes are added below).
pub fn router_with(state: AppState, extra: Router<AppState>) -> Router {
    let api = extra
        // Routes are added here by later tasks.
        .fallback(middleware::not_found)
        .method_not_allowed_fallback(middleware::method_not_allowed)
        .layer(from_fn(middleware::json_only))
        .layer(from_fn(middleware::cross_origin))
        .layer(from_fn(middleware::no_cache));

    let trusted = Arc::new(state.config.trusted_proxies.clone());
    Router::new()
        .nest("/api", api)
        .route("/api/", any(middleware::not_found)) // must not fall through to the panel
        .fallback(crate::web::spa)
        .layer(CatchPanicLayer::custom(middleware::on_panic))
        .layer(from_fn(middleware::security_headers))
        .layer(from_fn(middleware::request_log))
        .layer(from_fn_with_state(trusted, middleware::client_ip))
        .layer(from_fn(middleware::request_id))
        .with_state(state)
}
