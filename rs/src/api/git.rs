//! Git accounts, the panel's settings and the link of a site to its repository (Go's `git.go`).

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use axum::extract::{FromRequest, Path, RawQuery, Request, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, put};
use axum::{Json, Router};
use regex::Regex;
use sea_orm::DbErr;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::{Url, form_urlencoded};

use super::access_lists::check_access_list;
use super::auth_layer::{ADMIN, CurrentUser, effective_role};
use super::domains::normalize_domains;
use super::errors::{ApiError, UNEXPECTED, internal};
use super::json::null_default;
use super::oauth::sync_github_webhooks;
use super::previews::preview_domain;
use super::proxy_hosts::apply;
use super::repo_hooks::{
    ConnectionError, connection_provider, ensure_webhook, lock_link, problem, refuse_if_in_use, remove_webhook, site_hook,
};
use super::sites::load_site;
use super::users::path_id;
use super::{AppState, JsonBody, collection};
use crate::builder::site_env;
use crate::gitprovider::{GITHUB, GITLAB, Options, Provider, Repo, new_provider, normalize_base_url};
use crate::store::{GitConnection, SETTING_PREVIEW_ACCESS_LIST, SETTING_PREVIEW_DOMAIN, SETTING_PUBLIC_URL, SiteGit};

const fn bad(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

const INVALID_PROVIDER: ApiError = bad("git_invalid_provider", "Invalid provider: use github or gitlab");
const TOKEN_REQUIRED: ApiError = bad("git_token_required", "The token is required");
const TOKEN_CHECK_FAILED: ApiError = bad("git_token_check_failed", "Couldn't verify the token: {detail}");
const CONNECTION_NOT_FOUND: ApiError =
    ApiError::new(StatusCode::NOT_FOUND, "git_connection_not_found", "Account not found");
const PREVIEW_DOMAIN_INVALID: ApiError =
    bad("preview_domain_invalid", "The previews domain must look like previews.mydomain.com (without *.)");
const PUBLIC_URL_INVALID: ApiError =
    bad("public_url_invalid", "The public URL must look like https://dockfly.mydomain.com");
const ROOT_DIR_DOTDOT: ApiError = bad("git_root_dir_dotdot", "The root directory can't contain \"..\"");
const OUTPUT_DIR_DOTDOT: ApiError = bad("git_output_dir_dotdot", "The output directory can't contain \"..\"");
const CONNECTION_REQUIRED: ApiError = bad("git_connection_required", "Choose a GitHub or GitLab account");
const REPO_REQUIRED: ApiError = bad("git_repo_required", "Choose a repository");
const BRANCH_REQUIRED: ApiError = bad("git_branch_required", "Enter the branch to deploy");
const INVALID_BUILD_IMAGE: ApiError = bad("git_invalid_build_image", "Invalid image: {image}");
const INVALID_ENV_NAME: ApiError = bad("git_invalid_env_name", "Invalid variable name: {name}");
const CONNECTION_MISSING: ApiError = bad("git_connection_missing", "The selected account doesn't exist");
const BRANCH_UNREACHABLE: ApiError = bad("git_branch_unreachable", "Couldn't access {repo} ({branch}): {detail}");
pub(super) const REPO_LINK_ADMIN: ApiError =
    ApiError::new(StatusCode::FORBIDDEN, "repo_link_admin_only", "Only an administrator can link a new repository");

pub(super) static IMAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9]+([._/:@-][a-zA-Z0-9]+)*$").expect("valid regex"));
pub(super) static ENV_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("valid regex"));

pub fn routes() -> Router<AppState> {
    collection(Router::new(), "/git/connections", get(list_connections).post(create_connection))
        .route("/git/connections/{id}", delete(remove_connection))
        .route("/git/connections/{id}/repos", get(list_repos))
        .route("/git/connections/{id}/branches", get(list_branches))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/sites/{id}/git", put(link_site).delete(unlink_site))
        .route("/sites/{id}/git/env", get(get_env))
}

/// An error without a code of its own, answered with `status`.
pub(super) fn unexpected(status: StatusCode, e: impl ToString) -> ApiError {
    ApiError { status, ..UNEXPECTED.with("detail", e) }
}

// --- GitHub / GitLab accounts ---

async fn list_connections(State(st): State<AppState>) -> Result<Json<Vec<GitConnection>>, ApiError> {
    Ok(Json(st.store.list_git_connections().await.map_err(internal)?))
}

/// Never `Debug`: it holds the token.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ConnectionInput {
    #[serde(deserialize_with = "null_default")]
    provider: String,
    #[serde(deserialize_with = "null_default")]
    base_url: String,
    #[serde(deserialize_with = "null_default")]
    token: String,
}

async fn create_connection(
    State(st): State<AppState>,
    JsonBody(input): JsonBody<ConnectionInput>,
) -> Result<(StatusCode, Json<GitConnection>), ApiError> {
    if input.provider != GITHUB && input.provider != GITLAB {
        return Err(INVALID_PROVIDER);
    }
    let token = input.token.trim();
    if token.is_empty() {
        return Err(TOKEN_REQUIRED);
    }
    let base_url = normalize_base_url(&input.provider, &input.base_url).map_err(|e| unexpected(StatusCode::BAD_REQUEST, e))?;
    // Validate the token before storing it.
    let provider = new_provider(&input.provider, &base_url, token, Options::default()).map_err(internal)?;
    let username = provider.current_user().await.map_err(|e| TOKEN_CHECK_FAILED.with("detail", e))?;
    let token_enc = st.secrets.seal(token.as_bytes());
    let mut conn = GitConnection { provider: input.provider, base_url, username, token_enc, ..Default::default() };
    st.store.create_git_connection(&mut conn).await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(conn)))
}

async fn remove_connection(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = path_id(&id)?;
    refuse_if_in_use(&st, &[id]).await?;
    match st.store.delete_git_connection(id).await {
        Err(DbErr::RecordNotFound(_)) => return Err(CONNECTION_NOT_FOUND),
        r => r.map_err(internal)?,
    }
    st.git.forget(id);
    Ok(StatusCode::NO_CONTENT)
}

async fn load_provider(st: &AppState, id: &str) -> Result<Arc<dyn Provider>, ApiError> {
    match connection_provider(st, path_id(id)?).await {
        Ok((_, p)) => Ok(p),
        Err(ConnectionError::NotFound) => Err(CONNECTION_NOT_FOUND),
        Err(e) => Err(unexpected(StatusCode::BAD_GATEWAY, e)),
    }
}

/// A query parameter as Go's `Query().Get` reads it: the first one, or `""`.
fn param(RawQuery(query): &RawQuery, name: &str) -> String {
    let query = query.as_deref().unwrap_or_default().as_bytes();
    form_urlencoded::parse(query).find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default()
}

async fn list_repos(State(st): State<AppState>, Path(id): Path<String>, query: RawQuery) -> Result<Json<Vec<Repo>>, ApiError> {
    let p = load_provider(&st, &id).await?;
    Ok(Json(p.list_repos(&param(&query, "q")).await.map_err(|e| unexpected(StatusCode::BAD_GATEWAY, e))?))
}

async fn list_branches(State(st): State<AppState>, Path(id): Path<String>, query: RawQuery) -> Result<Json<Vec<String>>, ApiError> {
    let p = load_provider(&st, &id).await?;
    Ok(Json(p.list_branches(&param(&query, "repo")).await.map_err(|e| unexpected(StatusCode::BAD_GATEWAY, e))?))
}

// --- Settings ---

#[derive(Serialize)]
struct Settings {
    public_url: String,
    preview_domain: String,
    preview_access_list_id: Option<i64>,
    /// There is a wildcard certificate for the previews.
    preview_ssl: bool,
}

async fn settings(st: &AppState) -> Result<Settings, ApiError> {
    let public_url = st.store.get_setting(SETTING_PUBLIC_URL).await.map_err(internal)?;
    let preview_domain = preview_domain(st).await.map_err(internal)?;
    let list = st.store.get_setting(SETTING_PREVIEW_ACCESS_LIST).await.unwrap_or_default();
    let preview_ssl = !preview_domain.is_empty() && {
        let plan = st.load_cert_plan().await.map_err(|e| internal(format!("{e:#}")))?;
        !plan.resolver(&[format!("*.{preview_domain}")]).is_empty()
    };
    Ok(Settings { public_url, preview_domain, preview_access_list_id: list.parse().ok(), preview_ssl })
}

async fn get_settings(State(st): State<AppState>) -> Result<Json<Settings>, ApiError> {
    Ok(Json(settings(&st).await?))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct SettingsInput {
    public_url: Option<String>,
    preview_domain: Option<String>,
    /// 0 = no access list.
    preview_access_list_id: Option<i64>,
}

/// Saves only the settings present in the request. Everything is validated before the first write;
/// Go saves the fields that come before a wrong one.
async fn put_settings(State(st): State<AppState>, JsonBody(input): JsonBody<SettingsInput>) -> Result<Json<Value>, ApiError> {
    let domain = input.preview_domain.map(clean_preview_domain).transpose()?;
    let list = input.preview_access_list_id;
    check_access_list(&st, list.filter(|id| *id != 0)).await?;
    let public_url = input.public_url.map(clean_public_url).transpose()?;

    if let Some(domain) = &domain {
        st.store.set_setting(SETTING_PREVIEW_DOMAIN, domain).await.map_err(internal)?;
    }
    if let Some(id) = list {
        let value = if id == 0 { String::new() } else { id.to_string() };
        st.store.set_setting(SETTING_PREVIEW_ACCESS_LIST, &value).await.map_err(internal)?;
    }
    if domain.is_some() || list.is_some() {
        apply(&st).await?;
    }
    let mut warnings = Vec::new();
    if let Some(url) = &public_url {
        st.store.set_setting(SETTING_PUBLIC_URL, url).await.map_err(internal)?;
        warnings = sync_github_webhooks(&st, url).await;
    }
    // Go's nil slice: `null` when there are no warnings.
    let warnings = (!warnings.is_empty()).then_some(warnings);
    Ok(Json(json!({"settings": settings(&st).await?, "warnings": warnings})))
}

fn clean_preview_domain(raw: String) -> Result<String, ApiError> {
    let raw = raw.trim().to_lowercase();
    let domain = raw.strip_suffix('.').unwrap_or(&raw);
    if domain.is_empty() {
        return Ok(String::new());
    }
    let domain = normalize_domains(&[domain.to_string()]).map_err(|_| PREVIEW_DOMAIN_INVALID)?.remove(0);
    if domain.starts_with("*.") || !domain.contains('.') { Err(PREVIEW_DOMAIN_INVALID) } else { Ok(domain) }
}

fn clean_public_url(raw: String) -> Result<String, ApiError> {
    let url = raw.trim().trim_end_matches('/');
    if url.is_empty() || is_public_url(url) { Ok(url.into()) } else { Err(PUBLIC_URL_INVALID) }
}

/// An http(s) URL with a host and no path. The path is looked up in the text, because the `url`
/// crate normalizes `/..` away and takes `https:///host`, and the scheme because it takes `https:x://y`.
fn is_public_url(raw: &str) -> bool {
    let Some((scheme, rest)) = raw.split_once("://") else { return false };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let host = rest.strip_suffix('/').unwrap_or(rest);
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !host.is_empty()
        && !host.contains(['/', '\\'])
        && !raw.contains(char::is_control)
        && Url::parse(raw).is_ok()
}

// --- A site's repository ---

/// Never `Debug`: it holds the build's environment.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct SiteGitInput {
    #[serde(deserialize_with = "null_default")]
    connection_id: i64,
    #[serde(deserialize_with = "null_default")]
    repo: String,
    #[serde(deserialize_with = "null_default")]
    branch: String,
    #[serde(deserialize_with = "null_default")]
    root_dir: String,
    #[serde(deserialize_with = "null_default")]
    install_command: String,
    #[serde(deserialize_with = "null_default")]
    build_command: String,
    #[serde(deserialize_with = "null_default")]
    output_dir: String,
    #[serde(deserialize_with = "null_default")]
    build_image: String,
    /// Absent = keep the stored one. Like Go, a `null` value is an empty one.
    env: Option<BTreeMap<String, Option<String>>>,
}

/// Normalizes a directory relative to the repository (`""` and `.` are the root); `None` if it
/// contains `..`.
pub(super) fn rel_dir(dir: &str) -> Option<String> {
    let parts: Vec<&str> = dir.trim().split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    (!dir.contains("..")).then(|| parts.join("/"))
}

impl SiteGitInput {
    fn normalize(&mut self) -> Result<(), ApiError> {
        self.repo = self.repo.trim().trim_matches('/').into();
        self.branch = self.branch.trim().into();
        self.build_image = self.build_image.trim().into();
        if self.connection_id == 0 {
            return Err(CONNECTION_REQUIRED);
        }
        if !self.repo.contains('/') {
            return Err(REPO_REQUIRED);
        }
        if self.branch.is_empty() {
            return Err(BRANCH_REQUIRED);
        }
        if !self.build_image.is_empty() && !IMAGE.is_match(&self.build_image) {
            return Err(INVALID_BUILD_IMAGE.with("image", &self.build_image));
        }
        self.root_dir = rel_dir(&self.root_dir).ok_or(ROOT_DIR_DOTDOT)?;
        self.output_dir = rel_dir(&self.output_dir).ok_or(OUTPUT_DIR_DOTDOT)?;
        match self.env.iter().flat_map(|env| env.keys()).find(|k| !ENV_NAME.is_match(k)) {
            Some(k) => Err(INVALID_ENV_NAME.with("name", k)),
            None => Ok(()),
        }
    }
}

/// Links a site to a repository (or updates its build configuration) and registers the push
/// webhook when possible.
async fn link_site(
    State(st): State<AppState>,
    cur: CurrentUser,
    Path(id): Path<String>,
    req: Request,
) -> Result<Json<Value>, ApiError> {
    let site = load_site(&st, &id).await?;
    let JsonBody(mut input) = JsonBody::<SiteGitInput>::from_request(req, &()).await?;
    input.normalize()?;
    // Not before the body, which may be slow to arrive. The site may have changed meanwhile.
    let _link = lock_link(site.id).await;
    let mut site = load_site(&st, &id).await?;
    let same_repo = site.git.repo == input.repo && site.git.git_connection_id == Some(input.connection_id);
    // The accounts are the administrator's and see all of their private repositories: a deployer
    // could publish any of them.
    if !same_repo && effective_role(&cur.user, cur.token.as_ref()) != ADMIN {
        return Err(REPO_LINK_ADMIN);
    }
    let (conn, provider) = connection_provider(&st, input.connection_id).await.map_err(|e| match e {
        ConnectionError::NotFound => CONNECTION_MISSING,
        e => internal(e),
    })?;
    // Check that the branch exists, using the account's token.
    provider.latest_commit(&input.repo, &input.branch).await.map_err(|e| {
        BRANCH_UNREACHABLE.with("repo", &input.repo).with("branch", &input.branch).with("detail", e)
    })?;

    if !same_repo {
        // A different repository: the old webhook is no longer any use.
        remove_webhook(&st, &site_hook(&site)).await;
        (site.git.webhook_id, site.git.webhook_secret) = Default::default();
    }
    let build_env_enc = match input.env {
        Some(env) => {
            let env: BTreeMap<_, _> = env.into_iter().map(|(k, v)| (k, v.unwrap_or_default())).collect();
            st.secrets.seal(&serde_json::to_vec(&env).expect("env serializes"))
        }
        None => site.git.build_env_enc,
    };
    site.git = SiteGit {
        git_connection_id: Some(conn.id),
        repo: input.repo,
        branch: input.branch,
        root_dir: input.root_dir,
        install_command: input.install_command.trim().into(),
        build_command: input.build_command.trim().into(),
        output_dir: input.output_dir,
        build_image: input.build_image,
        build_env_enc,
        ..site.git
    };
    let (hook, warning) = ensure_webhook(&st, &site_hook(&site)).await;
    (site.git.webhook_id, site.git.webhook_secret) = (hook.id, hook.secret);

    st.store.update_site_git(site.id, &site.git).await.map_err(internal)?;
    Ok(Json(json!({"site": site, "webhook_warning": problem(warning.as_ref())})))
}

/// Unlinks the repository. The deployments stay.
async fn unlink_site(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let _link = lock_link(path_id(&id)?).await;
    let site = load_site(&st, &id).await?;
    remove_webhook(&st, &site_hook(&site)).await;
    st.store.update_site_git(site.id, &SiteGit::default()).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_env(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<BTreeMap<String, String>>, ApiError> {
    let site = load_site(&st, &id).await?;
    Ok(Json(site_env(&st.secrets, &site).map_err(internal)?))
}
