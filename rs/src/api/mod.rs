//! The HTTP API: router, shared state and middleware chain.

pub mod account;
pub mod auth_layer;
pub mod domains;
pub mod errors;
pub mod json;
pub mod middleware;
pub mod rate_limit;
pub mod session;
mod setup_token;
pub mod tokens;
pub mod two_factor;
pub mod users;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::handler::Handler;
use axum::routing::{MethodRouter, any, delete, get, post, put};
use tower_http::catch_panic::CatchPanicLayer;

use rate_limit::{Failures, RateLimit};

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
    pub secrets: Arc<secrets::SecretBox>,
    pub config: Arc<Config>,
    /// The setup code; empty when none is required.
    setup_token: Arc<Mutex<String>>,
    /// Serializes the initial setup.
    setup_lock: Arc<tokio::sync::Mutex<()>>,
    /// Wrong passwords per email.
    login_fail: Arc<Failures<String>>,
    /// Wrong 2FA codes per user.
    mfa_fail: Arc<Failures<i64>>,
    /// When each API token's last use was last recorded.
    touched: Arc<Mutex<std::collections::HashMap<i64, std::time::Instant>>>,
}

impl AppState {
    /// Opens the database and loads (creating them if needed) the key files.
    pub async fn open(config: Config) -> Result<AppState> {
        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("creating {}", config.data_dir.display()))?;
        Ok(AppState {
            store: Arc::new(Store::open(&config.database_path).await?),
            signer: Arc::new(Signer::load_or_create(&config.data_dir.join("secret.key"))?),
            secrets: Arc::new(secrets::SecretBox::load_or_create(
                &config.data_dir.join("encryption.key"),
            )?),
            config: Arc::new(config),
            setup_token: Arc::default(),
            setup_lock: Arc::default(),
            login_fail: Arc::default(),
            mfa_fail: Arc::default(),
            touched: Arc::default(),
        })
    }
}

/// Mounts a collection at `path` and `path/`, like Go's `r.Route("/x", …)` + `r.Get("/", …)`.
/// Item routes (`/x/{id}`) get no trailing slash.
pub fn collection(router: Router<AppState>, path: &str, mr: MethodRouter<AppState>) -> Router<AppState> {
    router.route(path, mr.clone()).route(&format!("{path}/"), mr)
}

/// The whole app. Layers are listed innermost first, so the request goes
/// through them in the reverse order of the calls.
pub fn router(state: AppState) -> Router {
    router_with(state, Router::new())
}

/// `router` plus extra `/api` routes (a hook for tests; production routes are added below).
pub fn router_with(state: AppState, extra: Router<AppState>) -> Router {
    router_with_authed(state, extra, Router::new())
}

/// Like `router_with`, with a second set of extra routes behind the session/role checks.
pub fn router_with_authed(state: AppState, extra: Router<AppState>, authed_extra: Router<AppState>) -> Router {
    // Each group keeps its own counter: the second login step doesn't burn
    // through the password's attempts.
    let limiter = || from_fn_with_state(RateLimit::per_ip(10, Duration::from_secs(60)), rate_limit::limit);
    let (auth_limit, mfa_limit, account_limit) = (limiter(), limiter(), limiter());

    let public = Router::new()
        .route("/setup", get(session::setup_status).post(session::setup.layer(auth_limit.clone())))
        .route("/auth/login", post(session::login.layer(auth_limit.clone())))
        .route("/auth/login/2fa", post(two_factor::login_2fa.layer(mfa_limit)))
        .route("/auth/logout", post(session::logout))
        // Invitations and password changes: authenticated by the signed link.
        .route("/invite/{token}", get(account::get_invite).post(account::accept_invite.layer(auth_limit)));

    // Routes that require a session or an API token.
    let authed = authed_extra;
    let authed = collection(authed, "/tokens", get(tokens::list).post(tokens::create));
    let authed = collection(authed, "/users", get(users::list).post(users::invite));
    let authed = authed
        .route("/auth/me", get(session::me))
        .route("/auth/password", put(account::change_password.layer(account_limit.clone())))
        .route("/tokens/{id}", delete(tokens::remove))
        .route("/users/{id}", put(users::update).delete(users::remove))
        .route("/users/{id}/link", post(users::link))
        .route("/auth/2fa", get(two_factor::get))
        .route("/auth/2fa/setup", post(two_factor::setup.layer(account_limit.clone())))
        .route("/auth/2fa/enable", post(two_factor::enable.layer(account_limit.clone())))
        .route("/auth/2fa/disable", post(two_factor::disable.layer(account_limit.clone())))
        .route("/auth/2fa/recovery-codes", post(two_factor::regenerate_recovery_codes.layer(account_limit)))
        .layer(from_fn(auth_layer::authorize))
        .layer(from_fn_with_state(state.clone(), auth_layer::require_auth));

    let api = extra
        .merge(public)
        .merge(authed)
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
