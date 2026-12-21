//! `/api/apps`: apps, their deployments, logs, stats and console (Go's `internal/api/apps.go`).

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;
use std::time::Duration;

use axum::extract::{FromRequest, Path, RawQuery, Request, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use regex::Regex;
use sea_orm::{DbErr, SqlErr};
use serde::Deserialize;
use serde_json::{Value, json};
use url::form_urlencoded;

use super::access_lists::check_access_list;
use super::auth_layer::{ADMIN, CurrentUser, effective_role};
use super::builds::{incomplete_tail, send, sse, stream_log};
use super::domains::normalize_domains;
use super::errors::{ApiError, internal};
use super::git::{ENV_NAME, IMAGE, rel_dir, unexpected};
use super::json::null_default;
use super::proxy_hosts::{OWNER_APP, apply, check_domains, check_ssl};
use super::repo_hooks::{app_hook, ensure_webhook, problem, remove_webhook};
use super::users::path_id;
use super::{AppState, JsonBody, collection};
use crate::apps::{self, ExecError, ExecResult};
use crate::docker::{ContainerUsage, Docker};
use crate::gitprovider::Commit;
use crate::store::{APP_SOURCE_COMPOSE, APP_SOURCE_GIT, APP_SOURCE_IMAGE, App, AppDeployment, AppVolume, TRIGGER_MANUAL};

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z0-9]([a-z0-9-]{0,40}[a-z0-9])?$").expect("valid regex"));
static VOLUME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z0-9][a-z0-9_-]{0,30}$").expect("valid regex"));

const fn bad(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

const NAME_INVALID: ApiError =
    bad("app_name_invalid", "The name can only contain lowercase letters, numbers and hyphens (max. 42)");
const IMAGE_INVALID: ApiError = bad("app_image_invalid", "Invalid image: {image}");
const GIT_SOURCE_INCOMPLETE: ApiError = bad("app_git_source_incomplete", "Choose the account, the repository and the branch");
const ROOT_DIR_DOTDOT: ApiError = bad("app_root_dir_dotdot", "The root directory can't contain \"..\"");
const DOCKERFILE_DOTDOT: ApiError = bad("app_dockerfile_dotdot", "The Dockerfile can't contain \"..\"");
const COMPOSE_FILE_DOTDOT: ApiError = bad("app_compose_file_dotdot", "The Compose file can't contain \"..\"");
const COMPOSE_VOLUMES: ApiError = bad("app_compose_volumes", "With Compose, volumes are defined in docker-compose.yml");
const COMPOSE_SERVICE_REQUIRED: ApiError =
    bad("app_compose_service_required", "Specify which docker-compose.yml service receives the web traffic");
const SOURCE_INVALID: ApiError = bad("app_source_invalid", "The source must be an image or a repository");
const PORT_INVALID: ApiError = bad("app_port_invalid", "Invalid port");
const PORT_REQUIRED: ApiError = bad("app_port_required", "To publish the app on a domain, specify the port it listens on");
const RESOURCES_NEGATIVE: ApiError = bad("app_resources_negative", "Resource limits can't be negative");
const VOLUME_NAME_INVALID: ApiError = bad("app_volume_name_invalid", "Invalid or duplicate volume name: {name}");
const VOLUME_PATH_RELATIVE: ApiError =
    bad("app_volume_path_not_absolute", "The path of volume {name} must be absolute (e.g. /data)");
const ENV_NAME_INVALID: ApiError = bad("app_env_name_invalid", "Invalid variable name: {name}");
const COMMAND_UNCLOSED_QUOTE: ApiError = bad("app_command_unclosed_quote", "The command has an unclosed quote");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "app_not_found", "App not found");
const SERVER_NOT_FOUND: ApiError = bad("app_server_not_found", "The server doesn't exist");
const COMPOSE_REMOTE: ApiError =
    bad("app_compose_remote", "Compose apps can only be deployed on the main server, for now");
const NAME_TAKEN: ApiError = ApiError::new(StatusCode::CONFLICT, "app_name_taken", "An app with that name already exists");
const VOLUME_SHARED: ApiError = ApiError::new(
    StatusCode::CONFLICT,
    "app_volume_shared",
    "The volume {volume} would share its data with the app {app}: give it another name",
);
const NO_REUSABLE_IMAGE: ApiError = bad("app_no_reusable_image", "That deployment has no reusable image");
const IMAGE_GONE: ApiError =
    ApiError::new(StatusCode::CONFLICT, "app_image_gone", "That deployment's image no longer exists; deploy again");
pub(super) const NOT_DEPLOYED: ApiError =
    ApiError::new(StatusCode::CONFLICT, "app_not_deployed", "The app hasn't been deployed yet");
const EXEC_EMPTY: ApiError = bad("app_exec_empty", "Type a command to run");
const EXEC_TIMEOUT: ApiError = ApiError::new(
    StatusCode::GATEWAY_TIMEOUT,
    "app_exec_timeout",
    "The command took more than {minutes} minutes and was stopped",
);
const ACCESS_ADMIN: ApiError =
    ApiError::new(StatusCode::FORBIDDEN, "app_access_admin_only", "Only an administrator can change the access list");
// The same as the site link's (git.rs).
const REPO_LINK_ADMIN: ApiError =
    ApiError::new(StatusCode::FORBIDDEN, "repo_link_admin_only", "Only an administrator can link a new repository");
const INVALID_DEPLOYMENT_ID: ApiError = bad("invalid_deployment_id", "Invalid deployment ID");
const DEPLOYMENT_NOT_FOUND: ApiError =
    ApiError::new(StatusCode::NOT_FOUND, "deployment_not_found", "Deployment not found");

/// Limits of a command run from the panel.
const EXEC_LIMIT: Duration = Duration::from_secs(2 * 60);
const EXEC_MAX_OUTPUT: usize = 256 << 10;

pub fn routes() -> Router<AppState> {
    let r = collection(Router::new(), "/apps", get(list).post(create));
    collection(r, "/apps/{id}", get(detail).put(update).delete(remove))
        .route("/apps/{id}/env", get(get_env))
        .route("/apps/{id}/logs", get(logs))
        .route("/apps/{id}/stats", get(stats))
        .route("/apps/{id}/exec", post(exec))
        .route("/apps/{id}/deploy", post(deploy))
        .route("/apps/{id}/stop", post(stop))
        .route("/apps/{id}/start", post(start))
        .route("/apps/{id}/restart", post(restart))
        .route("/apps/{id}/deployments/{deploymentID}/redeploy", post(redeploy))
        .route("/app-deployments/{deploymentID}/logs", get(deployment_logs))
        .route("/app-deployments/{deploymentID}/cancel", post(cancel))
}

/// Never `Debug`: it holds the environment.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct AppInput {
    #[serde(deserialize_with = "null_default")]
    name: String,
    /// image, git (builds a Dockerfile) or compose.
    #[serde(deserialize_with = "null_default")]
    source: String,
    #[serde(deserialize_with = "null_default")]
    image: String,
    #[serde(deserialize_with = "null_default")]
    connection_id: i64,
    #[serde(deserialize_with = "null_default")]
    repo: String,
    #[serde(deserialize_with = "null_default")]
    branch: String,
    #[serde(deserialize_with = "null_default")]
    root_dir: String,
    #[serde(deserialize_with = "null_default")]
    dockerfile: String,
    #[serde(deserialize_with = "null_default")]
    compose_file: String,
    #[serde(deserialize_with = "null_default")]
    compose_service: String,
    #[serde(deserialize_with = "null_default")]
    port: i64,
    #[serde(deserialize_with = "null_default")]
    domains: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    ssl: bool,
    #[serde(deserialize_with = "null_default")]
    force_https: bool,
    #[serde(deserialize_with = "null_default")]
    hsts: bool,
    /// Absent or `null` = keep the current ones. Like Go, a `null` value is an empty one.
    env: Option<BTreeMap<String, Option<String>>>,
    #[serde(deserialize_with = "null_default")]
    volumes: Vec<VolumeInput>,
    #[serde(deserialize_with = "null_default")]
    command: String,
    #[serde(deserialize_with = "null_default")]
    memory_mb: i64,
    #[serde(deserialize_with = "null_default")]
    cpus: f64,
    #[serde(deserialize_with = "null_default")]
    health_path: String,
    access_list_id: Option<i64>,
    /// Deploy right after creating it.
    #[serde(deserialize_with = "null_default")]
    deploy: bool,
    /// The remote server to create it on (only on create; `None` or 0 = this one).
    server_id: Option<i64>,
}

/// Go's decoder refuses unknown fields in the volumes too.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct VolumeInput {
    #[serde(deserialize_with = "null_default")]
    name: String,
    #[serde(deserialize_with = "null_default")]
    path: String,
}

impl AppInput {
    /// Validates and normalizes, in Go's order (`toApp`).
    fn to_app(&self) -> Result<App, ApiError> {
        let mut a = App {
            name: self.name.trim().to_lowercase(),
            source: self.source.clone(),
            port: self.port,
            ssl: self.ssl,
            force_https: self.ssl && self.force_https,
            hsts: self.ssl && self.hsts,
            command: self.command.trim().into(),
            memory_mb: self.memory_mb,
            cpus: self.cpus,
            health_path: self.health_path.trim().into(),
            access_list_id: self.access_list_id,
            ..Default::default()
        };
        if !NAME.is_match(&a.name) {
            return Err(NAME_INVALID);
        }
        match a.source.as_str() {
            APP_SOURCE_IMAGE => {
                a.image = self.image.trim().into();
                if !IMAGE.is_match(&a.image) {
                    return Err(IMAGE_INVALID.with("image", &self.image));
                }
            }
            APP_SOURCE_GIT | APP_SOURCE_COMPOSE => {
                if self.connection_id == 0 || !self.repo.contains('/') || self.branch.trim().is_empty() {
                    return Err(GIT_SOURCE_INCOMPLETE);
                }
                a.git_connection_id = Some(self.connection_id);
                (a.repo, a.branch) = (self.repo.trim().trim_matches('/').into(), self.branch.trim().into());
                a.root_dir = rel_dir(&self.root_dir).ok_or(ROOT_DIR_DOTDOT)?;
                a.dockerfile = rel_dir(&self.dockerfile).ok_or(DOCKERFILE_DOTDOT)?;
                if a.source == APP_SOURCE_COMPOSE {
                    a.compose_file = rel_dir(&self.compose_file).ok_or(COMPOSE_FILE_DOTDOT)?;
                    a.compose_service = self.compose_service.trim().into();
                    if !self.volumes.is_empty() {
                        return Err(COMPOSE_VOLUMES);
                    }
                    if !self.domains.is_empty() && a.compose_service.is_empty() {
                        return Err(COMPOSE_SERVICE_REQUIRED);
                    }
                }
            }
            _ => return Err(SOURCE_INVALID),
        }
        if !(0..=65535).contains(&a.port) {
            return Err(PORT_INVALID);
        }
        if !self.domains.is_empty() {
            if a.port == 0 {
                return Err(PORT_REQUIRED);
            }
            a.domains = normalize_domains(&self.domains)?;
        }
        // Without it, `@host` would send the probe to another host.
        if !a.health_path.is_empty() && !a.health_path.starts_with('/') {
            a.health_path.insert(0, '/');
        }
        if a.memory_mb < 0 || a.cpus < 0.0 {
            return Err(RESOURCES_NEGATIVE);
        }
        for v in &self.volumes {
            let (name, path) = (v.name.trim(), v.path.trim());
            if !VOLUME.is_match(name) || a.volumes.iter().any(|seen| seen.name == name) {
                return Err(VOLUME_NAME_INVALID.with("name", name));
            }
            if !path.starts_with('/') || path == "/" {
                return Err(VOLUME_PATH_RELATIVE.with("name", name));
            }
            a.volumes.push(AppVolume { name: name.into(), path: path.into() });
        }
        if let Some(k) = self.env.iter().flat_map(|env| env.keys()).find(|k| !ENV_NAME.is_match(k)) {
            return Err(ENV_NAME_INVALID.with("name", k));
        }
        // Its only error.
        apps::split_command(&a.command).map_err(|_| COMMAND_UNCLOSED_QUOTE)?;
        Ok(a)
    }

    /// The sealed environment, when the input brings one.
    fn sealed_env(&self, st: &AppState) -> Option<Vec<u8>> {
        let env = self.env.as_ref()?;
        let env: BTreeMap<&str, &str> = env.iter().map(|(k, v)| (k.as_str(), v.as_deref().unwrap_or_default())).collect();
        Some(st.secrets.seal(&serde_json::to_vec(&env).expect("env serializes")))
    }
}

fn is_admin(cur: &CurrentUser) -> bool {
    effective_role(&cur.user, cur.token.as_ref()) == ADMIN
}

/// The app with the real state of its container: running, exited, restarting… or `""` if it is
/// not deployed yet.
async fn view(st: &AppState, app: &App) -> Value {
    let mut v = json!(app);
    v["state"] = json!(state(st, app).await);
    v
}

async fn state(st: &AppState, app: &App) -> String {
    let Some(container) = app.current.as_ref().map(|c| c.container.as_str()).filter(|c| !c.is_empty()) else {
        return String::new();
    };
    // Remote servers come in phase 6: until then, none is ever connected.
    if app.server_id.is_some() {
        return "offline".into();
    }
    let Some(dc) = st.apps.docker_for(app) else { return String::new() };
    match dc.inspect_container(container).await {
        Err(_) => "missing".into(),
        Ok(info) if info.restarting => "restarting".into(),
        Ok(info) => info.status,
    }
}

/// The app of the path's `{id}`.
pub(super) async fn load_app(st: &AppState, id: &str) -> Result<App, ApiError> {
    st.store.get_app(path_id(id)?).await.map_err(internal)?.ok_or(NOT_FOUND)
}

async fn list(State(st): State<AppState>) -> Result<Json<Vec<Value>>, ApiError> {
    let mut out = Vec::new();
    for app in st.store.list_apps().await.map_err(internal)? {
        out.push(view(&st, &app).await);
    }
    Ok(Json(out))
}

async fn detail(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let app = load_app(&st, &id).await?;
    let deployments = st.store.list_app_deployments(app.id, 20).await.map_err(internal)?;
    Ok(Json(json!({"app": view(&st, &app).await, "deployments": deployments})))
}

async fn create(
    State(st): State<AppState>,
    cur: CurrentUser,
    JsonBody(input): JsonBody<AppInput>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let mut app = input.to_app()?;
    // The accounts are the administrator's and see all of their private repositories.
    if app.git_connection_id.is_some() && !is_admin(&cur) {
        return Err(REPO_LINK_ADMIN);
    }
    if let Some(server) = input.server_id.filter(|id| *id != 0) {
        if !st.store.server_exists(server).await.unwrap_or(false) {
            return Err(SERVER_NOT_FOUND);
        }
        if app.source == APP_SOURCE_COMPOSE {
            return Err(COMPOSE_REMOTE);
        }
        app.server_id = Some(server);
    }
    check(&st, &app, 0).await?;
    if let Some(env) = input.sealed_env(&st) {
        app.env_enc = env;
    }
    st.store.create_app(&mut app).await.map_err(|e| match e.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => NAME_TAKEN,
        _ => internal(e),
    })?;
    let warning = sync_webhook(&st, &mut app).await;
    let (mut deployment, mut deploy_error) = (Value::Null, String::new());
    if input.deploy {
        match st.apps.enqueue(app.id, TRIGGER_MANUAL, Commit::default(), "").await {
            Ok(d) => deployment = json!(d),
            Err(e) => deploy_error = format!("{e:#}"),
        }
    }
    let body = json!({"app": app, "deployment": deployment, "deploy_error": deploy_error, "webhook_warning": problem(warning.as_ref())});
    Ok((StatusCode::CREATED, Json(body)))
}

async fn update(
    State(st): State<AppState>,
    cur: CurrentUser,
    Path(id): Path<String>,
    req: Request,
) -> Result<Json<Value>, ApiError> {
    let existing = load_app(&st, &id).await?;
    let JsonBody(mut input) = JsonBody::<AppInput>::from_request(req, &()).await?;
    // The name never changes: the volumes and the network depend on it.
    input.name = existing.name.clone();
    let mut app = input.to_app()?;
    let relinked = app.repo != existing.repo || app.git_connection_id != existing.git_connection_id;
    if app.git_connection_id.is_some() && relinked && !is_admin(&cur) {
        return Err(REPO_LINK_ADMIN);
    }
    check(&st, &app, existing.id).await?;
    // The access list protects the app: as with sites, changing it is the administrator's
    // business, or a deployer could drop it and leave the app public.
    if existing.access_list_id != app.access_list_id && !is_admin(&cur) {
        return Err(ACCESS_ADMIN);
    }
    app.id = existing.id;
    app.env_enc = input.sealed_env(&st).unwrap_or_else(|| existing.env_enc.clone());
    st.store.update_app(&app).await.map_err(internal)?;
    // The saved row, with its new `updated_at` and the deployment state.
    let mut updated = st.store.get_app(app.id).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    if updated.repo != existing.repo || updated.git_connection_id != existing.git_connection_id {
        remove_webhook(&st, &app_hook(&existing)).await;
        let _ = st.store.set_app_webhook(app.id, "", "").await;
        (updated.webhook_id, updated.webhook_secret) = Default::default();
    }
    let warning = sync_webhook(&st, &mut updated).await;
    // The domains and SSL take effect now; everything else (image, variables, volumes...) on the
    // next deployment.
    apply(&st).await?;
    Ok(Json(json!({"app": updated, "webhook_warning": problem(warning.as_ref())})))
}

/// Domains, access list, volumes and SSL, in Go's order.
async fn check(st: &AppState, app: &App, self_id: i64) -> Result<(), ApiError> {
    check_domains(st, &app.domains, OWNER_APP, self_id).await?;
    check_access_list(st, app.access_list_id).await?;
    check_volumes(st, app, self_id).await?;
    check_ssl(st, &app.domains, app.ssl).await
}

/// Keeps two apps from sharing data: the Docker volume is named `dockfly-app-<app>-<volume>`, so
/// the app `shop` with `db-data` and the app `shop-db` with `data` would end up on the same one.
async fn check_volumes(st: &AppState, app: &App, self_id: i64) -> Result<(), ApiError> {
    if app.volumes.is_empty() {
        return Ok(());
    }
    let mut taken = HashMap::new();
    for other in st.store.list_apps().await.map_err(internal)?.into_iter().filter(|o| o.id != self_id) {
        for v in &other.volumes {
            taken.insert(apps::volume_name(&other, v), other.name.clone());
        }
    }
    match app.volumes.iter().find_map(|v| taken.get(&apps::volume_name(app, v)).map(|other| (v, other))) {
        Some((v, other)) => Err(VOLUME_SHARED.with("volume", &v.name).with("app", other)),
        None => Ok(()),
    }
}

/// Leaves the app's webhook as it should be (see `ensure_webhook`) and returns the warning, if any.
async fn sync_webhook(st: &AppState, app: &mut App) -> Option<ApiError> {
    let t = app_hook(app);
    let (hook, warning) = ensure_webhook(st, &t).await;
    if hook.id != t.hook.id || hook.secret != t.hook.secret {
        let _ = st.store.set_app_webhook(app.id, &hook.id, &hook.secret).await;
        (app.webhook_id, app.webhook_secret) = (hook.id, hook.secret);
    }
    warning
}

/// Deletes the containers (and, with `?data=1`, the volumes), the webhook and the row.
async fn remove(State(st): State<AppState>, Path(id): Path<String>, RawQuery(query): RawQuery) -> Result<StatusCode, ApiError> {
    let app = load_app(&st, &id).await?;
    let query = query.unwrap_or_default();
    let data = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "data");
    let remove_data = data.is_some_and(|(_, v)| v == "1");
    // As in Go, an app that was never deployed has nothing in Docker: it goes without one.
    let deployed = !st.store.list_app_deployments(app.id, 1).await.map_err(internal)?.is_empty();
    if deployed || st.apps.docker_for(&app).is_some() {
        st.apps.remove(&app, remove_data).await.map_err(|e| internal(format!("{e:#}")))?;
    }
    remove_webhook(&st, &app_hook(&app)).await;
    st.store.delete_app(app.id).await.map_err(internal)?;
    apply(&st).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_env(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<BTreeMap<String, String>>, ApiError> {
    let app = load_app(&st, &id).await?;
    Ok(Json(apps::env(&st.secrets, &app).map_err(|e| internal(format!("{e:#}")))?))
}

/// An enqueue that failed: the app was deleted meanwhile, or Docker is missing or the queue full.
fn enqueue_error(e: anyhow::Error) -> ApiError {
    if matches!(e.downcast_ref::<DbErr>(), Some(DbErr::RecordNotFound(_))) {
        return NOT_FOUND;
    }
    unexpected(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}"))
}

async fn deploy(State(st): State<AppState>, Path(id): Path<String>) -> Result<(StatusCode, Json<AppDeployment>), ApiError> {
    let app = load_app(&st, &id).await?;
    let d = st.apps.enqueue(app.id, TRIGGER_MANUAL, Commit::default(), "").await.map_err(enqueue_error)?;
    Ok((StatusCode::ACCEPTED, Json(d)))
}

/// Deploys the image of an earlier deployment again (a rollback) without building anything.
async fn redeploy(
    State(st): State<AppState>,
    Path((id, deployment)): Path<(String, String)>,
) -> Result<(StatusCode, Json<AppDeployment>), ApiError> {
    let app = load_app(&st, &id).await?;
    let prev = load_deployment(&st, &deployment).await?;
    if prev.app_id != app.id || prev.image.is_empty() {
        return Err(NO_REUSABLE_IMAGE);
    }
    // As in Go, a failed check counts as missing.
    let exists = match st.apps.docker_for(&app) {
        Some(dc) => dc.image_exists(&prev.image).await.unwrap_or(false),
        None => false,
    };
    if !exists {
        return Err(IMAGE_GONE);
    }
    let commit = Commit { sha: prev.commit_sha, message: prev.commit_message };
    let d = st.apps.enqueue(app.id, "rollback", commit, &prev.image).await.map_err(enqueue_error)?;
    Ok((StatusCode::ACCEPTED, Json(d)))
}

fn action_done(result: anyhow::Result<()>) -> Result<StatusCode, ApiError> {
    result.map(|()| StatusCode::NO_CONTENT).map_err(|e| unexpected(StatusCode::CONFLICT, format!("{e:#}")))
}

async fn stop(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let app = load_app(&st, &id).await?;
    action_done(st.apps.stop(&app).await)
}

async fn start(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let app = load_app(&st, &id).await?;
    action_done(st.apps.start(&app).await)
}

async fn restart(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let app = load_app(&st, &id).await?;
    action_done(st.apps.restart(&app).await)
}

async fn load_deployment(st: &AppState, id: &str) -> Result<AppDeployment, ApiError> {
    let id = id.parse::<i64>().ok().filter(|id| *id >= 1).ok_or(INVALID_DEPLOYMENT_ID)?;
    st.store.get_app_deployment(id).await.map_err(internal)?.ok_or(DEPLOYMENT_NOT_FOUND)
}

async fn cancel(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let d = load_deployment(&st, &id).await?;
    action_done(st.apps.cancel(d.id).await)
}

/// Streams a deployment's log over SSE, like a build's. Its status turns final before the cleanup
/// is done: the log's last line marks the real end.
async fn deployment_logs(State(st): State<AppState>, Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let d = load_deployment(&st, &id).await?;
    let (path, id) = (st.apps.log_path(d.id), d.id);
    Ok(stream_log(path, d, true, move || {
        let st = st.clone();
        async move { st.store.get_app_deployment(id).await.ok().flatten() }
    }))
}

/// The current container and the Docker it runs on.
fn current(st: &AppState, app: &App) -> Result<(Docker, String), ApiError> {
    let container = app.current.as_ref().map(|c| c.container.clone()).filter(|c| !c.is_empty()).ok_or(NOT_DEPLOYED)?;
    let dc = st.apps.docker_for(app).ok_or_else(|| unexpected(StatusCode::BAD_GATEWAY, apps::NO_DOCKER))?;
    Ok((dc, container))
}

/// Follows the current container's logs live: `log` events, then `end` (`null`) when it stops.
async fn logs(State(st): State<AppState>, Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let app = load_app(&st, &id).await?;
    let (dc, container) = current(&st, &app)?;
    // bollard sends the request when the stream is first read; Go's answer depends on Docker's, so
    // the container is looked up first.
    dc.inspect_container(&container).await.map_err(|e| unexpected(StatusCode::BAD_GATEWAY, e))?;
    let mut lines = Box::pin(dc.follow_logs(&container, 300));
    Ok(sse(move |tx| async move {
        let mut held = Vec::new(); // a character whose rest has not arrived yet
        while let Some(Ok(chunk)) = lines.next().await {
            held.extend_from_slice(&chunk);
            let text = held.len() - incomplete_tail(&held);
            if text > 0 {
                send(&tx, "log", &String::from_utf8_lossy(&held[..text])).await?;
                held.drain(..text);
            }
        }
        if !held.is_empty() {
            send(&tx, "log", &String::from_utf8_lossy(&held)).await?;
        }
        send(&tx, "end", &Value::Null).await
    }))
}

/// The CPU and memory the current container uses right now.
/// shortcut: on a Compose app it only measures the service that takes the traffic; add up the
/// rest when seeing the whole project becomes necessary.
async fn stats(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<ContainerUsage>, ApiError> {
    let app = load_app(&st, &id).await?;
    let (dc, container) = current(&st, &app)?;
    Ok(Json(dc.container_usage(&container).await.map_err(|e| unexpected(StatusCode::BAD_GATEWAY, e))?))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ExecInput {
    #[serde(deserialize_with = "null_default")]
    command: String,
}

/// Runs a command in the current container (a migration, a look at a file) and returns its output
/// and exit code.
/// shortcut: this isn't an interactive terminal (no TTY, no state between commands); move to a
/// websocket and an emulator if a real shell becomes necessary.
async fn exec(State(st): State<AppState>, Path(id): Path<String>, req: Request) -> Result<Json<ExecResult>, ApiError> {
    let app = load_app(&st, &id).await?;
    let JsonBody(input) = JsonBody::<ExecInput>::from_request(req, &()).await?;
    if input.command.trim().is_empty() {
        return Err(EXEC_EMPTY);
    }
    st.apps.exec(&app, &input.command, EXEC_LIMIT, EXEC_MAX_OUTPUT).await.map(Json).map_err(exec_error)
}

fn exec_error(e: ExecError) -> ApiError {
    match e {
        ExecError::NotDeployed => NOT_DEPLOYED,
        ExecError::Timeout(_) => EXEC_TIMEOUT.with_num("minutes", (EXEC_LIMIT.as_secs() / 60) as i64),
        ExecError::Docker(e) => unexpected(StatusCode::BAD_GATEWAY, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(v: Value) -> AppInput {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn exec_errors_like_go() {
        let e = exec_error(ExecError::Timeout(ExecResult::default()));
        assert_eq!((e.status, e.code, e.params["minutes"].clone()), (StatusCode::GATEWAY_TIMEOUT, "app_exec_timeout", json!(2)));
        assert_eq!(e.text(), "The command took more than 2 minutes and was stopped");
        let e = exec_error(ExecError::NotDeployed);
        assert_eq!((e.status, e.code), (StatusCode::CONFLICT, "app_not_deployed"));
        let e = exec_error(ExecError::Docker("docker: 500 boom".into()));
        assert_eq!((e.status, e.code, e.text()), (StatusCode::BAD_GATEWAY, "unexpected_error", "docker: 500 boom".into()));
    }

    #[test]
    fn to_app_normalizes_like_go() {
        let a = input(json!({"name": " Web ", "source": "image", "image": " nginx:1 ", "port": 80, "domains": ["A.test"],
            "ssl": false, "force_https": true, "hsts": true, "health_path": " @evil.test/x ", "command": " npm start ",
            "volumes": [{"name": " data ", "path": " /data "}]}))
        .to_app()
        .unwrap();
        assert_eq!((a.name.as_str(), a.image.as_str(), a.command.as_str()), ("web", "nginx:1", "npm start"));
        assert_eq!((a.force_https, a.hsts, a.domains.clone()), (false, false, vec!["a.test".to_string()]));
        // The probe stays on the container.
        assert_eq!(a.health_path, "/@evil.test/x");
        assert_eq!((a.volumes[0].name.as_str(), a.volumes[0].path.as_str()), ("data", "/data"));

        let g = input(json!({"name": "api", "source": "compose", "connection_id": 1, "repo": " /oswa/web/ ", "branch": " main ",
            "root_dir": "./svc/", "compose_file": "deploy/compose.yml", "compose_service": " web "}))
        .to_app()
        .unwrap();
        assert_eq!((g.repo.as_str(), g.branch.as_str(), g.root_dir.as_str()), ("oswa/web", "main", "svc"));
        assert_eq!((g.compose_file.as_str(), g.compose_service.as_str(), g.git_connection_id), ("deploy/compose.yml", "web", Some(1)));
        assert!(g.image.is_empty());
    }
}
