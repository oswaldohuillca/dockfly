//! Static sites: CRUD, uploads and deployments (Go's `sites.go`).

use std::fs::File;
use std::io::{self, BufReader};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::{Body, BodyDataStream, Bytes};
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::routing::{delete, get, post};
use futures_util::{Stream, StreamExt, stream};
use regex::Regex;
use sea_orm::{DbErr, SqlErr};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::task::spawn_blocking;

use super::access_lists::check_access_list;
use super::auth_layer::{ADMIN, CurrentUser, effective_role};
use super::domains::normalize_domains;
use super::errors::{ApiError, internal};
use super::json::null_default;
use super::middleware::UPLOAD_HEADER;
use super::proxy_hosts::{LocationInput, NO_DOCKER, OWNER_SITE, apply, check_domains, check_ssl, normalize_locations};
use super::repo_hooks::{remove_webhook, site_hook};
use super::users::path_id;
use super::{AppState, JsonBody, collection};
use crate::builder::Hooks;
use crate::pages::{SpoolFile, Staging, StagingError};
use crate::store::{Deployment, SOURCE_UPLOAD, Site, TARGET_DOCKER};

/// How much of a refused upload is still read, and for how long: closing the connection with
/// unread data would reset it, and the client would lose the answer. (Go waits 500 ms.)
const DRAIN_BYTES: usize = 16 << 20;
const DRAIN_TIME: Duration = Duration::from_secs(5);

/// How much may come before the content of a part (the previous boundary and the headers), which
/// multer holds in memory.
const MAX_PART_HEAD: usize = 1 << 20;

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$").expect("valid regex"));

const NAME_INVALID: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "site_name_invalid",
    "The name can only contain lowercase letters, numbers and hyphens (max. 63)",
);
const NAME_TAKEN: ApiError = ApiError::new(StatusCode::CONFLICT, "site_name_taken", "A site with that name already exists");
const ROUTING_ADMIN: ApiError = ApiError::new(
    StatusCode::FORBIDDEN,
    "site_routing_admin_only",
    "Only an administrator can change custom locations or the access list",
);
const HEADER_MISSING: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "upload_header_missing", "The {header} header is missing");
const MULTIPART_EXPECTED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "multipart_expected", "multipart/form-data was expected");
const TOO_LARGE: ApiError =
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "upload_too_large", "The upload exceeds {max_mb} MiB");
const DEPLOYMENT_INVALID: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "deployment_invalid", "Invalid deployment: {detail}");
const DEPLOYMENT_ACTIVE: ApiError = ApiError::new(
    StatusCode::CONFLICT,
    "deployment_active",
    "The published deployment can't be deleted; activate another one first",
);
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "site_not_found", "Site not found");
const INVALID_DEPLOYMENT_ID: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_deployment_id", "Invalid deployment ID");
const DEPLOYMENT_NOT_FOUND: ApiError =
    ApiError::new(StatusCode::NOT_FOUND, "deployment_not_found", "Deployment not found");

pub fn routes() -> Router<AppState> {
    let r = collection(Router::new(), "/sites", get(list).post(create));
    collection(r, "/sites/{id}", get(detail).put(update).delete(remove))
        .route("/sites/{id}/deployments", post(upload))
        .route("/sites/{id}/deployments/{deploymentID}", delete(remove_deployment))
        .route("/sites/{id}/deployments/{deploymentID}/activate", post(activate_deployment))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct SiteInput {
    #[serde(deserialize_with = "null_default")]
    name: String,
    #[serde(deserialize_with = "null_default")]
    domains: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    ssl: bool,
    #[serde(deserialize_with = "null_default")]
    force_https: bool,
    #[serde(deserialize_with = "null_default")]
    hsts: bool,
    #[serde(deserialize_with = "null_default")]
    spa: bool,
    #[serde(deserialize_with = "null_default")]
    previews: bool,
    access_list_id: Option<i64>,
    #[serde(deserialize_with = "null_default")]
    locations: Vec<LocationInput>,
}

impl SiteInput {
    fn normalize(self) -> Result<Site, ApiError> {
        let name = self.name.trim().to_lowercase();
        if !NAME.is_match(&name) {
            return Err(NAME_INVALID);
        }
        Ok(Site {
            name,
            domains: normalize_domains(&self.domains)?,
            locations: normalize_locations(self.locations)?,
            ssl: self.ssl,
            force_https: self.ssl && self.force_https,
            hsts: self.ssl && self.hsts,
            spa: self.spa,
            previews: self.previews,
            access_list_id: self.access_list_id,
            ..Default::default()
        })
    }
}

async fn list(State(st): State<AppState>) -> Result<Json<Vec<Site>>, ApiError> {
    Ok(Json(st.store.list_sites().await.map_err(internal)?))
}

async fn detail(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let site = load_site(&st, &id).await?;
    let deployments = st.store.list_deployments(site.id).await.map_err(internal)?;
    Ok(Json(json!({"site": site, "deployments": deployments})))
}

async fn create(State(st): State<AppState>, cur: CurrentUser, req: Request) -> Result<(StatusCode, Json<Site>), ApiError> {
    let mut site = read(&st, req, 0).await?;
    check_routing(&cur, &Site { access_list_id: site.access_list_id, ..Default::default() }, &site)?;
    st.store.create_site(&mut site).await.map_err(save_error)?;
    after_change(&st, site, StatusCode::CREATED).await
}

async fn update(
    State(st): State<AppState>,
    cur: CurrentUser,
    Path(id): Path<String>,
    req: Request,
) -> Result<(StatusCode, Json<Site>), ApiError> {
    let existing = load_site(&st, &id).await?;
    let mut site = read(&st, req, existing.id).await?;
    check_routing(&cur, &existing, &site)?;
    (site.id, site.created_at) = (existing.id, existing.created_at);
    site.active_deployment_id = existing.active_deployment_id;
    st.store.update_site(&mut site).await.map_err(save_error)?;
    after_change(&st, site, StatusCode::OK).await
}

async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let site = load_site(&st, &id).await?;
    remove_webhook(&st, &site_hook(&site)).await;
    // Stop serving it first, and only then delete the files.
    st.store.delete_site(site.id).await.map_err(internal)?;
    apply(&st).await?;
    let pages = st.pages.clone();
    if let Err(e) = blocking(move || pages.remove_site(site.id)).await {
        tracing::error!(site = site.id, "removing the site's files: {e}");
    }
    if let Err(e) = st.builds.clear_cache(site.id).await {
        tracing::warn!(site = site.id, "clearing the site's build cache: {e:#}");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Takes a new deployment and publishes it: a .zip (the `archive` field) or the files of a
/// folder, one per field, named `file:<relative path>`.
async fn upload(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Result<(StatusCode, Json<Deployment>), ApiError> {
    let (parts, body) = req.into_parts();
    let body = Arc::new(Mutex::new(body.into_data_stream()));
    let result = receive(&st, &id, parts, &body).await;
    if result.is_err() {
        let mut rest = shared(&body);
        let mut left = DRAIN_BYTES;
        let drain = async {
            while let Some(Ok(chunk)) = rest.next().await
                && chunk.len() < left
            {
                left -= chunk.len();
            }
        };
        let _ = tokio::time::timeout(DRAIN_TIME, drain).await;
    }
    Ok((StatusCode::CREATED, Json(result?)))
}

type SharedBody = Arc<Mutex<BodyDataStream>>;

/// The rest of a body, whoever read its beginning.
fn shared(body: &SharedBody) -> impl Stream<Item = Result<Bytes, axum::Error>> + Send + use<> {
    let body = body.clone();
    stream::poll_fn(move |cx| body.lock().expect("body lock").poll_next_unpin(cx))
}

/// A body that fails when more is asked of it after `budget` bytes. Multer reads for as long as
/// there is something to read and only then looks at it, so it gets a single chunk at a time.
fn budgeted(body: &SharedBody, budget: Arc<AtomicUsize>) -> impl Stream<Item = Result<Bytes, axum::Error>> + Send + use<> {
    let mut body = shared(body);
    let mut pause = false;
    stream::poll_fn(move |cx| {
        if std::mem::take(&mut pause) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let left = budget.load(Relaxed);
        if left == 0 {
            return Poll::Ready(Some(Err(axum::Error::new("the headers of a part are too large"))));
        }
        let next = ready!(body.poll_next_unpin(cx));
        if let Some(Ok(chunk)) = &next {
            budget.store(left.saturating_sub(chunk.len()), Relaxed);
            pause = true;
        }
        Poll::Ready(next)
    })
}

async fn receive(st: &AppState, id: &str, parts: Parts, body: &SharedBody) -> Result<Deployment, ApiError> {
    let site = load_site(st, id).await?;
    let budget = Arc::new(AtomicUsize::new(MAX_PART_HEAD));
    let mut req = Request::from_parts(parts, Body::from_stream(budgeted(body, budget.clone())));
    if req.headers().get(UPLOAD_HEADER).is_none_or(|v| v != "1") {
        return Err(HEADER_MISSING.with("header", UPLOAD_HEADER));
    }
    let max = usize::try_from(st.config.max_upload_mb).unwrap_or(usize::MAX).saturating_mul(1 << 20);
    DefaultBodyLimit::max(max).apply(&mut req);
    let mut form = Multipart::from_request(req, &()).await.map_err(|_| MULTIPART_EXPECTED)?;

    let (pages, site_id) = (st.pages.clone(), site.id);
    let mut staging = Upload(Some(blocking(move || pages.new_staging(site_id)).await.map_err(internal)?));
    loop {
        budget.store(MAX_PART_HEAD, Relaxed);
        let Some(mut field) = form.next_field().await.map_err(|e| form_error(st, e))? else { break };
        budget.store(usize::MAX, Relaxed); // the content has its own limits
        let name = field.name().unwrap_or_default().to_string();
        if name == "archive" {
            add_archive(st, site.id, &mut staging, field).await?;
        } else if let Some(path) = name.strip_prefix("file:") {
            add_file(st, &mut staging, path, field).await?;
        } else {
            while field.chunk().await.map_err(|e| form_error(st, e))?.is_some() {}
        }
    }
    let (file_count, total_bytes) = staging.run(Staging::finish).await?;

    let dep = Deployment { site_id: site.id, source: SOURCE_UPLOAD.into(), file_count, total_bytes, ..Default::default() };
    publish_upload(st, staging, dep).await
}

async fn add_file(st: &AppState, staging: &mut Upload<Staging>, path: &str, mut field: Field<'_>) -> Result<(), ApiError> {
    // shortcut: these writes block the worker for a moment; move them to a blocking task if
    // uploads slow the panel down.
    let mut file = staging.get().create(path).map_err(staging_error)?;
    while let Some(chunk) = field.chunk().await.map_err(|e| form_error(st, e))? {
        if let Some(f) = &mut file {
            f.write(&chunk).map_err(staging_error)?;
        }
    }
    Ok(())
}

/// Saves the .zip to a temporary file, because its index sits at the end, and extracts it.
async fn add_archive(st: &AppState, site: i64, staging: &mut Upload<Staging>, mut field: Field<'_>) -> Result<(), ApiError> {
    let pages = st.pages.clone();
    let mut spool = Upload(Some(blocking(move || pages.spool(site)).await.map_err(internal)?));
    let mut out = tokio::fs::File::options().write(true).open(spool.get().path()).await.map_err(internal)?;
    while let Some(chunk) = field.chunk().await.map_err(|e| form_error(st, e))? {
        out.write_all(&chunk).await.map_err(internal)?;
    }
    out.flush().await.map_err(internal)?;
    let spool: SpoolFile = spool.take();
    staging.run(move |s| s.add_zip(BufReader::new(File::open(spool.path())?))).await
}

/// Row, rename and publication. As in Pages, every upload is published as soon as it finishes.
async fn publish_upload(st: &AppState, mut staging: Upload<Staging>, mut dep: Deployment) -> Result<Deployment, ApiError> {
    st.store.create_deployment(&mut dep).await.map_err(internal)?;
    let (pages, staging, site, id) = (st.pages.clone(), staging.take(), dep.site_id, dep.id);
    if let Err(e) = blocking(move || pages.commit(staging, site, id)).await {
        let _ = st.store.delete_deployment(site, id).await;
        return Err(internal(e));
    }
    st.publish(site, id).await.map_err(|e| internal(format!("{e:#}")))?;
    Ok(dep)
}

/// Something of an unfinished upload that deletes its files on drop. Wherever the upload fails,
/// that happens on the blocking pool.
struct Upload<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Upload<T> {
    fn get(&mut self) -> &mut T {
        self.0.as_mut().expect("only `take` and a failed `run` empty it")
    }

    fn take(&mut self) -> T {
        self.0.take().expect("only `take` and a failed `run` empty it")
    }

    /// Runs `f` on the blocking pool.
    async fn run<R: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut T) -> Result<R, StagingError> + Send + 'static,
    ) -> Result<R, ApiError> {
        let mut inner = self.take();
        let (inner, result) = spawn_blocking(move || {
            let result = f(&mut inner);
            (inner, result)
        })
        .await
        .map_err(internal)?;
        self.0 = Some(inner);
        result.map_err(staging_error)
    }
}

impl<T: Send + 'static> Drop for Upload<T> {
    fn drop(&mut self) {
        if let Some(inner) = self.0.take() {
            spawn_blocking(move || drop(inner));
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> io::Result<T> + Send + 'static) -> io::Result<T> {
    spawn_blocking(f).await?
}

fn form_error(st: &AppState, e: MultipartError) -> ApiError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return TOO_LARGE.with_num("max_mb", st.config.max_upload_mb as i64);
    }
    internal(e.body_text())
}

fn staging_error(e: StagingError) -> ApiError {
    match e {
        StagingError::Invalid(detail) => DEPLOYMENT_INVALID.with("detail", detail),
        StagingError::Io(e) => internal(e),
    }
}

async fn activate_deployment(
    State(st): State<AppState>,
    Path((id, deployment)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (site, dep) = load_deployment(&st, &id, &deployment).await?;
    activate(&st, site.id, dep.id).await.map_err(|e| internal(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_deployment(
    State(st): State<AppState>,
    Path((id, deployment)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (site, dep) = load_deployment(&st, &id, &deployment).await?;
    if let Err(e) = st.store.delete_deployment(site.id, dep.id).await {
        let active = load_site(&st, &id).await?.active_deployment_id == Some(dep.id);
        return Err(if active { DEPLOYMENT_ACTIVE } else { internal(e) });
    }
    remove_files(&st, site.id, dep.id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Publishes a deployment: moves the pointer and regenerates the static server's table. The
/// switch is atomic as far as visitors can tell.
pub async fn activate(st: &AppState, site: i64, deployment: i64) -> anyhow::Result<()> {
    st.store.set_active_deployment(site, Some(deployment)).await?;
    st.apply().await
}

/// Deletes a deployment's files, once its row is gone. A failure is only logged.
pub(super) async fn remove_files(st: &AppState, site: i64, deployment: i64) {
    let pages = st.pages.clone();
    if let Err(e) = blocking(move || pages.remove_deployment(site, deployment)).await {
        tracing::error!(site, deployment, "removing the deployment's files: {e}");
    }
}

/// Decodes (after the path checks, like Go), validates and checks the domains and lists.
async fn read(st: &AppState, req: Request, self_id: i64) -> Result<Site, ApiError> {
    let JsonBody(input) = JsonBody::<SiteInput>::from_request(req, &()).await?;
    let site = input.normalize()?;
    check_domains(st, &site.domains, OWNER_SITE, self_id).await?;
    check_access_list(st, site.access_list_id).await?;
    check_ssl(st, &site.domains, site.ssl).await?;
    for l in &site.locations {
        check_access_list(st, l.access_list_id).await?;
    }
    Ok(site)
}

/// Locations send traffic to any target (just like a proxy host) and the access list protects
/// the site: changing them is the administrator's business.
fn check_routing(cur: &CurrentUser, old: &Site, new: &Site) -> Result<(), ApiError> {
    let same = old.access_list_id == new.access_list_id && json!(old.locations) == json!(new.locations);
    if same || effective_role(&cur.user, cur.token.as_ref()) == ADMIN { Ok(()) } else { Err(ROUTING_ADMIN) }
}

fn save_error(e: DbErr) -> ApiError {
    match e.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => NAME_TAKEN,
        _ => internal(e),
    }
}

/// Applies the configuration. As in Go, a container that may not be reachable is only logged.
async fn after_change(st: &AppState, site: Site, status: StatusCode) -> Result<(StatusCode, Json<Site>), ApiError> {
    for l in site.locations.iter().filter(|l| l.target_type == TARGET_DOCKER) {
        tracing::warn!(site = %site.name, path = %l.path, "site location without network: {NO_DOCKER}");
    }
    apply(st).await?;
    Ok((status, Json(site)))
}

/// The site of the path's `{id}`.
pub async fn load_site(st: &AppState, id: &str) -> Result<Site, ApiError> {
    st.store.get_site(path_id(id)?).await.map_err(internal)?.ok_or(NOT_FOUND)
}

async fn load_deployment(st: &AppState, id: &str, deployment: &str) -> Result<(Site, Deployment), ApiError> {
    let site = load_site(st, id).await?;
    let deployment = path_id(deployment).map_err(|_| INVALID_DEPLOYMENT_ID)?;
    let dep = st.store.get_deployment(site.id, deployment).await.map_err(internal)?.ok_or(DEPLOYMENT_NOT_FOUND)?;
    Ok((site, dep))
}
