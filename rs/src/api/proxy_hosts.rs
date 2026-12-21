//! Proxy hosts and their locations.

use std::cmp::Reverse;
use std::collections::HashSet;

use axum::Json;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use sea_orm::DbErr;
use serde::Deserialize;
use serde_json::{Value, json};

use super::access_lists::check_access_list;
use super::domains::{DOMAIN_IN_USE, is_valid_host, normalize_domains};
use super::errors::{ApiError, internal};
use super::users::path_id;
use super::json::null_default;
use super::{AppState, JsonBody};
use crate::store::{
    LOCATION_ACCESS_INHERIT, LOCATION_ACCESS_LIST, LOCATION_ACCESS_PUBLIC, ProxyHost, ProxyLocation, TARGET_DOCKER,
    TARGET_EXTERNAL, TARGET_HOST,
};

const TARGET_TYPE_INVALID: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "proxy_target_type_invalid", "Invalid target type");
const SCHEME_INVALID: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "proxy_scheme_invalid", "The scheme must be http or https");
const HOST_REQUIRED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "proxy_forward_host_required", "Enter the target host");
const HOST_INVALID: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "proxy_forward_host_invalid",
    "Invalid target host: \"{host}\" (no http:// or paths)",
);
const PORT_INVALID: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "proxy_port_invalid", "The port must be between 1 and 65535");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "proxy_host_not_found", "Proxy host not found");

const LOCATION_PATH_INVALID: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "location_path_invalid",
    "Invalid location \"{path}\": it must start with / and have no spaces, ? or #",
);
const LOCATION_PATH_ROOT: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "location_path_root",
    "The location / is the whole domain: use a more specific path, such as /api",
);
const LOCATION_PATH_DUPLICATE: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "location_path_duplicate", "The location {path} is repeated");
const LOCATION_ACCESS_INVALID: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "location_access_invalid", "Invalid access for the location {path}");
/// Wraps an error coming from a location's target.
const LOCATION_INVALID: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "location_invalid", "Location {path}: {detail}");

pub const WILDCARD_SSL_NEEDS_DNS: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "wildcard_ssl_needs_dns",
    "For a wildcard domain with SSL, set up its DNS zone in Settings → Certificates (Let's Encrypt only issues wildcards via DNS) or upload your own certificate",
);

/// The warning Go gives a Docker target when Docker isn't available (always, in this phase).
pub(super) const NO_DOCKER: &str = "Docker isn't available: couldn't check the container's network";

/// How many locations a proxy host can have; the rest are dropped.
const MAX_LOCATIONS: usize = 50;

/// Kinds of resource that use domains (they also appear in `domain_in_use`).
pub const OWNER_PROXY_HOST: &str = "proxy_host";
pub const OWNER_REDIRECT: &str = "redirect";
pub const OWNER_SITE: &str = "site";
pub const OWNER_APP: &str = "app";

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ProxyHostInput {
    #[serde(deserialize_with = "null_default")]
    domains: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    target_type: String,
    #[serde(deserialize_with = "null_default")]
    forward_scheme: String,
    #[serde(deserialize_with = "null_default")]
    forward_host: String,
    #[serde(deserialize_with = "null_default")]
    forward_port: i64,
    #[serde(deserialize_with = "null_default")]
    ssl: bool,
    #[serde(deserialize_with = "null_default")]
    force_https: bool,
    #[serde(deserialize_with = "null_default")]
    hsts: bool,
    #[serde(deserialize_with = "null_default")]
    skip_tls_verify: bool,
    preserve_host: Option<bool>,
    access_list_id: Option<i64>,
    enabled: Option<bool>,
    #[serde(deserialize_with = "null_default")]
    locations: Vec<LocationInput>,
}

/// `ProxyLocation`, strict: unknown fields are rejected like Go's decoder does.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct LocationInput {
    #[serde(deserialize_with = "null_default")]
    path: String,
    #[serde(deserialize_with = "null_default")]
    target_type: String,
    #[serde(deserialize_with = "null_default")]
    forward_scheme: String,
    #[serde(deserialize_with = "null_default")]
    forward_host: String,
    #[serde(deserialize_with = "null_default")]
    forward_port: i64,
    #[serde(deserialize_with = "null_default")]
    strip_prefix: bool,
    #[serde(deserialize_with = "null_default")]
    access: String,
    access_list_id: Option<i64>,
}

impl ProxyHostInput {
    fn normalize(self) -> Result<ProxyHost, ApiError> {
        let domains = normalize_domains(&self.domains)?;
        let scheme = self.forward_scheme.trim().to_lowercase();
        let host = self.forward_host.trim().to_string();
        let scheme = check_target(&self.target_type, &scheme, &host, self.forward_port)?;
        let locations = normalize_locations(self.locations)?;
        Ok(ProxyHost {
            domains,
            target_type: self.target_type,
            skip_tls_verify: scheme == "https" && self.skip_tls_verify,
            forward_scheme: scheme,
            forward_host: host,
            forward_port: self.forward_port,
            ssl: self.ssl,
            force_https: self.ssl && self.force_https,
            hsts: self.ssl && self.hsts,
            enabled: self.enabled.unwrap_or(true),
            preserve_host: self.preserve_host.unwrap_or(true),
            access_list_id: self.access_list_id,
            locations,
            ..Default::default()
        })
    }
}

/// Validates a target (the proxy host's own or a location's); returns the normalized scheme.
fn check_target(target_type: &str, scheme: &str, host: &str, port: i64) -> Result<String, ApiError> {
    if ![TARGET_DOCKER, TARGET_HOST, TARGET_EXTERNAL].contains(&target_type) {
        return Err(TARGET_TYPE_INVALID);
    }
    let scheme = if scheme.is_empty() { "http" } else { scheme };
    if scheme != "http" && scheme != "https" {
        return Err(SCHEME_INVALID);
    }
    if host.is_empty() {
        return Err(HOST_REQUIRED);
    }
    if !is_valid_host(host) {
        return Err(HOST_INVALID.with("host", host));
    }
    if !(1..=65535).contains(&port) {
        return Err(PORT_INVALID);
    }
    Ok(scheme.to_string())
}

/// Validates the locations and sorts them from the longest path to the shortest
/// (the order in which they are matched).
pub(super) fn normalize_locations(input: Vec<LocationInput>) -> Result<Vec<ProxyLocation>, ApiError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for l in input.into_iter().take(MAX_LOCATIONS) {
        let mut path = l.path.trim();
        if path.len() > 1 {
            path = path.trim_end_matches('/');
        }
        let path = path.to_string();
        if path.is_empty() || path == "/" {
            return Err(LOCATION_PATH_ROOT);
        }
        if !path.starts_with('/') || path.contains([' ', '\t', '?', '#', '`']) || path.len() > 200 {
            return Err(LOCATION_PATH_INVALID.with("path", path));
        }
        if !seen.insert(path.clone()) {
            return Err(LOCATION_PATH_DUPLICATE.with("path", path));
        }
        let host = l.forward_host.trim().to_string();
        let scheme = check_target(&l.target_type, &l.forward_scheme.trim().to_lowercase(), &host, l.forward_port)
            .map_err(|e| LOCATION_INVALID.with("path", &path).with("detail", e.text()))?;
        let (access, access_list_id) = match l.access.as_str() {
            "" | LOCATION_ACCESS_INHERIT => (LOCATION_ACCESS_INHERIT, None),
            LOCATION_ACCESS_PUBLIC => (LOCATION_ACCESS_PUBLIC, None),
            LOCATION_ACCESS_LIST if l.access_list_id.is_some() => (LOCATION_ACCESS_LIST, l.access_list_id),
            _ => return Err(LOCATION_ACCESS_INVALID.with("path", path)),
        };
        out.push(ProxyLocation {
            path,
            target_type: l.target_type,
            forward_scheme: scheme,
            forward_host: host,
            forward_port: l.forward_port,
            strip_prefix: l.strip_prefix,
            access: access.into(),
            access_list_id,
        });
    }
    out.sort_by_key(|l| Reverse(l.path.len()));
    Ok(out)
}

/// 409 if another proxy host, site, app or redirect already uses one of the domains: one domain can't
/// route to two targets. `self_id` (0 when creating) leaves out the resource being edited.
pub async fn check_domains(st: &AppState, domains: &[String], kind: &str, self_id: i64) -> Result<(), ApiError> {
    let conflict = |k: &str, id: i64, theirs: &[String]| {
        if k == kind && id == self_id {
            return Ok(());
        }
        match domains.iter().find(|d| theirs.contains(d)) {
            Some(d) => Err(DOMAIN_IN_USE.with("domain", d).with("kind", k)),
            None => Ok(()),
        }
    };
    for h in st.store.list_proxy_hosts().await.map_err(internal)? {
        conflict(OWNER_PROXY_HOST, h.id, &h.domains)?;
    }
    for s in st.store.list_sites().await.map_err(internal)? {
        conflict(OWNER_SITE, s.id, &s.domains)?;
    }
    for a in st.store.list_apps().await.map_err(internal)? {
        conflict(OWNER_APP, a.id, &a.domains)?;
    }
    for r in st.store.list_redirects().await.map_err(internal)? {
        conflict(OWNER_REDIRECT, r.id, &r.domains)?;
    }
    Ok(())
}

/// 400 if a wildcard domain with SSL has no way to get its certificate (Let's Encrypt only
/// issues wildcards over DNS).
pub async fn check_ssl(st: &AppState, domains: &[String], ssl: bool) -> Result<(), ApiError> {
    if !ssl || !domains.iter().any(|d| d.starts_with("*.")) {
        return Ok(());
    }
    let plan = st.load_cert_plan().await.map_err(internal)?;
    if plan.resolver(domains).is_empty() { Err(WILDCARD_SSL_NEEDS_DNS) } else { Ok(()) }
}

/// Publishes the configuration, as every change to routing does.
pub async fn apply(st: &AppState) -> Result<(), ApiError> {
    st.apply().await.map_err(|e| internal(format!("applying the configuration: {e:#}")))
}

pub async fn list(State(st): State<AppState>) -> Result<Json<Vec<ProxyHost>>, ApiError> {
    Ok(Json(st.store.list_proxy_hosts().await.map_err(internal)?))
}

pub async fn create(State(st): State<AppState>, req: Request) -> Result<(StatusCode, Json<Value>), ApiError> {
    let mut h = read(&st, req, 0).await?;
    st.store.create_proxy_host(&mut h).await.map_err(internal)?;
    after_change(&st, h, StatusCode::CREATED).await
}

pub async fn update(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let id = path_id(&id)?;
    let existing = st.store.get_proxy_host(id).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    let mut h = read(&st, req, id).await?;
    (h.id, h.created_at) = (id, existing.created_at);
    st.store.update_proxy_host(&mut h).await.map_err(internal)?;
    after_change(&st, h, StatusCode::OK).await
}

pub async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    match st.store.delete_proxy_host(path_id(&id)?).await {
        Err(DbErr::RecordNotFound(_)) => return Err(NOT_FOUND),
        r => r.map_err(internal)?,
    }
    apply(&st).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Decodes (after the path checks, like Go), validates and checks the domains and lists.
async fn read(st: &AppState, req: Request, self_id: i64) -> Result<ProxyHost, ApiError> {
    let JsonBody(input) = JsonBody::<ProxyHostInput>::from_request(req, &()).await?;
    let h = input.normalize()?;
    check_domains(st, &h.domains, OWNER_PROXY_HOST, self_id).await?;
    check_access_list(st, h.access_list_id).await?;
    check_ssl(st, &h.domains, h.ssl).await?;
    for l in &h.locations {
        check_access_list(st, l.access_list_id).await?;
    }
    Ok(h)
}

/// Applies the configuration and warns about container targets, whose network can't be
/// checked without Docker.
async fn after_change(st: &AppState, h: ProxyHost, status: StatusCode) -> Result<(StatusCode, Json<Value>), ApiError> {
    let mut warnings = Vec::new();
    if h.target_type == TARGET_DOCKER {
        warnings.push(NO_DOCKER.to_string());
    }
    for l in h.locations.iter().filter(|l| l.target_type == TARGET_DOCKER && l.forward_host != h.forward_host) {
        warnings.push(format!("{}: {NO_DOCKER}", l.path));
    }
    st.tracker.request_retry(&h.domains);
    apply(st).await?;
    // Go's nil slice: `null` when there are no warnings.
    let warnings = (!warnings.is_empty()).then_some(warnings);
    Ok((status, Json(json!({"proxy_host": h, "warnings": warnings}))))
}

/// `GET /api/docker/containers`: Docker comes in a later phase.
pub async fn containers() -> Json<Value> {
    Json(json!({"available": false, "containers": []}))
}
