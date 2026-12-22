//! The HTTP API: router, shared state and middleware chain.

pub mod access_lists;
pub mod account;
pub mod app_jobs;
pub mod apply;
pub mod apps;
pub mod auth_layer;
pub mod backup;
pub mod builds;
pub mod certificates;
pub mod db_backups;
pub mod docker;
pub mod domains;
pub mod errors;
pub mod git;
pub mod json;
pub mod mcp;
pub mod middleware;
pub mod monitors;
pub mod notifications;
pub mod oauth;
pub mod previews;
pub mod proxy_hosts;
pub mod publish;
pub mod rate_limit;
pub mod redirects;
pub mod repo_hooks;
pub mod servers;
pub mod session;
mod setup_token;
pub mod sites;
pub mod streams;
pub mod tokens;
pub mod traffic;
pub mod two_factor;
pub mod update;
mod upload;
pub mod users;
pub mod webhooks;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::handler::Handler;
use axum::routing::{MethodRouter, any, delete, get, post, put};
use futures_util::FutureExt;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tower_http::catch_panic::CatchPanicLayer;

use rate_limit::{Failures, RateLimit};

use crate::auth::Signer;
use crate::build_container::{BuildLimits, DockerBuild};
use crate::builder;
use crate::dbbackup;
use crate::gitauth;
use crate::pages;
use crate::config::Config;
use crate::proxy::certs::{CertStore, CertTracker};
use crate::proxy::route::{CertRequest, CustomCert};
use crate::proxy::server::ProxyHandle;
use crate::proxy::service::ProxyShared;
use crate::proxy::streams::StreamManager;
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
    /// What the proxy serves: the route table and certificates, swapped by `apply`.
    pub shared: ProxyShared,
    pub streams: Arc<StreamManager>,
    pub tracker: Arc<CertTracker>,
    /// The certificates the ACME manager keeps issued, with the custom ones it stays out of.
    pub acme_wanted: watch::Sender<(Vec<CertRequest>, Vec<CustomCert>)>,
    acme_stop: watch::Sender<bool>,
    /// Serializes `apply`.
    pub apply_lock: Arc<tokio::sync::Mutex<()>>,
    /// `None` until the proxy starts (never in development).
    pub proxy: Arc<Mutex<Option<ProxyHandle>>>,
    /// The DNS providers' opened environment variables, by provider code, as of the last apply.
    dns_envs: Arc<Mutex<BTreeMap<String, BTreeMap<String, String>>>>,
    /// Deployment storage, `<data>/sites`.
    pub pages: Arc<pages::Storage>,
    /// The loopback server for the static sites.
    pub static_sites: Arc<pages::server::Server>,
    /// Opens the stored git credentials.
    pub git: Arc<gitauth::Resolver>,
    pub builds: Arc<builder::Manager>,
    pub oauth_states: Arc<oauth::StateStore>,
    /// The local Docker: set when the socket exists or is `tcp://`, as Go.
    pub docker: Option<crate::docker::Docker>,
    pub apps: Arc<crate::apps::Manager>,
    /// Database backups; only with Docker.
    pub db_backups: Option<Arc<dbbackup::Manager>>,
    /// The site builds in containers; only with Docker. Main sets its egress proxy.
    pub build_container: Option<Arc<DockerBuild>>,
    /// The image Dockfly's container runs; unset outside Docker. Set by main at startup.
    pub self_image: Arc<std::sync::OnceLock<String>>,
    /// Sends alerts to the notification channels.
    pub notify: Arc<crate::notify::Dispatcher>,
    /// What the proxy counts per router; the collector stores it every minute.
    pub meter: Arc<crate::traffic::Meter>,
    /// Cancelled by a restore: main drains like on SIGTERM and exits so Docker restarts it.
    pub restart: CancellationToken,
    /// The agents connected to this panel.
    pub hub: Arc<crate::tunnel::Hub>,
    /// The remote servers' Docker, network and probe.
    pub remotes: Arc<servers::Remotes>,
    pub updater: Arc<crate::selfupdate::Updater>,
    /// The finished router, which the MCP tools call as if they were HTTP clients. Set by
    /// `router_with_authed`.
    pub mcp_api: Arc<std::sync::OnceLock<Router>>,
}

impl AppState {
    /// Opens the database and loads (creating them if needed) the key files.
    pub async fn open(config: Config) -> Result<AppState> {
        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("creating {}", config.data_dir.display()))?;
        let store = Arc::new(Store::open(&config.database_path).await?);
        let secrets = Arc::new(secrets::SecretBox::load_or_create(&config.data_dir.join("encryption.key"))?);
        let pages = Arc::new(pages::Storage::new(config.data_dir.join("sites"), pages::DEFAULT_LIMITS));
        let git = Arc::new(gitauth::Resolver::new(store.clone(), secrets.clone()));
        // Docker: the mounted socket or, behind a socket proxy, DOCKFLY_DOCKER_SOCKET=tcp://socket-proxy:2375.
        let docker = crate::docker::Docker::connect(&config.docker_socket)
            .inspect_err(|_| {
                tracing::warn!(socket = %config.docker_socket, "Docker socket not available: containers cannot be listed")
            })
            .ok();
        // No call to Docker here: the egress proxy and the own container are read in main.
        let limits = BuildLimits { memory_mb: config.build_memory_mb, cpus: config.build_cpus, network: None, egress_proxy: None };
        let build_container = docker.clone().map(|d| Arc::new(DockerBuild::new(d, limits)));
        let container = build_container.clone().map(|b| b as Arc<dyn builder::ContainerBuild>);
        let hub: Arc<crate::tunnel::Hub> = Arc::default();
        let remotes = Arc::new(servers::Remotes::new(hub.clone(), store.clone()));
        let updater = Arc::new(crate::selfupdate::Updater::new(
            docker.clone(),
            store.clone(),
            config.data_dir.clone(),
            crate::VERSION,
            config.docker_socket.clone(),
        ));
        let apps = Arc::new(crate::apps::Manager::new(crate::apps::Config {
            store: store.clone(),
            docker: docker.clone(),
            secrets: secrets.clone(),
            providers: git.clone(),
            log_dir: config.data_dir.join("builds"),
            network: config.docker_network.clone(),
            // Set at startup, when Dockfly runs in Docker and the proxy is on.
            compose_proxy: None,
            self_container: String::new(),
            host_docker_socket: config.host_docker_socket.clone(),
            remote: Some(remotes.clone() as Arc<dyn crate::apps::Remote>),
        }));
        let db_backups = docker.as_ref().map(|_| {
            let for_app = apps.clone();
            let (st, sec, dir) = (store.clone(), secrets.clone(), config.data_dir.clone());
            Arc::new(dbbackup::Manager::new(
                store.clone(),
                Arc::new(move |app: &crate::store::App| for_app.docker_for(app)),
                Arc::new(move || {
                    let (st, sec, dir) = (st.clone(), sec.clone(), dir.clone());
                    async move { db_backups::backup_storage(&st, &sec, &dir).await }.boxed()
                }),
                config.data_dir.join("tmp"),
            ))
        });
        let builds = Arc::new(builder::Manager::new(builder::BuilderConfig {
            store: store.clone(),
            secrets: secrets.clone(),
            providers: git.clone(),
            pages: pages.clone(),
            log_dir: config.data_dir.join("builds"),
            timeout: config.build_timeout,
            concurrency: config.build_concurrency,
            container,
        }));
        let notify = Arc::new(crate::notify::Dispatcher::new(store.clone(), secrets.clone()));
        let meter: Arc<crate::traffic::Meter> = Arc::default();
        Ok(AppState {
            hub,
            remotes,
            updater,
            mcp_api: Arc::default(),
            notify,
            restart: CancellationToken::new(),
            store,
            signer: Arc::new(Signer::load_or_create(&config.data_dir.join("secret.key"))?),
            secrets,
            pages,
            static_sites: Arc::default(),
            git,
            builds,
            oauth_states: Arc::default(),
            docker,
            apps,
            db_backups,
            build_container,
            self_image: Arc::default(),
            shared: ProxyShared {
                table: Arc::default(),
                certs: Arc::new(CertStore::new()),
                challenges: Arc::default(),
                trusted: Arc::new(config.trusted_proxies.clone()),
                timeouts: Default::default(),
                resolves_to: None,
                meter: meter.clone(),
            },
            meter,
            config: Arc::new(config),
            streams: Arc::default(),
            tracker: Arc::default(),
            acme_wanted: watch::Sender::new(Default::default()),
            acme_stop: watch::Sender::new(false),
            apply_lock: Arc::default(),
            proxy: Arc::default(),
            dns_envs: Arc::default(),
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
        .route("/invite/{token}", get(account::get_invite).post(account::accept_invite.layer(auth_limit.clone())))
        // Public: it asks for the password or the setup code itself.
        .route("/backup/restore", post(backup::restore.layer(auth_limit)))
        .merge(oauth::public_routes())
        .merge(webhooks::public_routes())
        // The agents authenticate with their own token.
        .merge(servers::agent_routes());

    // Routes that require a session or an API token.
    let authed = authed_extra;
    let authed = collection(authed, "/tokens", get(tokens::list).post(tokens::create));
    let authed = collection(authed, "/users", get(users::list).post(users::invite));
    // Proxy hosts, access lists and redirects.
    let authed = collection(authed, "/proxy-hosts", get(proxy_hosts::list).post(proxy_hosts::create));
    let authed = collection(authed, "/redirects", get(redirects::list).post(redirects::create));
    let authed = collection(authed, "/access-lists", get(access_lists::list).post(access_lists::create));
    let authed = authed
        .route("/proxy-hosts/{id}", put(proxy_hosts::update).delete(proxy_hosts::remove))
        .route("/redirects/{id}", put(redirects::update).delete(redirects::remove))
        .route("/access-lists/{id}", put(access_lists::update).delete(access_lists::remove));
    // Certificates, DNS providers and streams.
    let authed = collection(authed, "/dns-providers", get(certificates::list_dns_providers).put(certificates::save_dns_provider));
    let authed = collection(authed, "/custom-certificates", get(certificates::list_custom).post(certificates::upload_custom));
    let authed = collection(authed, "/streams", get(streams::list).post(streams::create));
    let authed = authed
        .route("/certificates", get(certificates::status))
        .route("/dns-providers/catalog", get(certificates::catalog))
        .route("/dns-providers/{id}", delete(certificates::delete_dns_provider))
        .route("/custom-certificates/{id}", delete(certificates::delete_custom))
        .route("/streams/{id}", put(streams::update).delete(streams::remove));
    let authed = authed
        .merge(sites::routes())
        .merge(previews::routes())
        .merge(git::routes())
        .merge(oauth::routes())
        .merge(builds::routes())
        .merge(apps::routes())
        .merge(app_jobs::routes())
        .merge(db_backups::routes())
        .merge(backup::routes())
        .merge(notifications::routes())
        .merge(traffic::routes())
        .merge(docker::routes())
        .merge(servers::routes())
        .merge(update::routes())
        .route("/status", get(apply::status))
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
        .layer(from_fn(middleware::no_cache))
        .layer(from_fn(middleware::run_to_the_end));

    let trusted = Arc::new(state.config.trusted_proxies.clone());
    let mcp_api = state.mcp_api.clone();
    let router = Router::new()
        .nest("/api", api)
        .route("/api/", any(middleware::not_found)) // must not fall through to the panel
        .merge(mcp::route())
        .fallback(crate::web::spa)
        .layer(CatchPanicLayer::custom(middleware::on_panic))
        .layer(from_fn(middleware::security_headers))
        .layer(from_fn(middleware::request_log))
        .layer(from_fn_with_state(trusted, middleware::client_ip))
        .layer(from_fn(middleware::request_id))
        .with_state(state);
    // Only the first router counts: the one `main` serves.
    let _ = mcp_api.set(router.clone());
    router
}
