//! GitHub App and GitLab OAuth flows (Go's `oauth.go`): connecting a git account through the
//! provider's own authorization window.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{Path, RawQuery, State};
use axum::handler::Handler;
use axum::http::{StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use sea_orm::DbErr;
use serde::Deserialize;
use serde_json::{Value, json};
use url::{Url, form_urlencoded};

use super::errors::{ApiError, UNEXPECTED, internal};
use super::json::null_default;
use super::rate_limit::{RateLimit, limit};
use super::repo_hooks::{random_hex, refuse_if_in_use};
use super::users::path_id;
use super::{AppState, JsonBody, middleware};
use crate::gitprovider::{self, GITHUB, GITLAB, Options, github_app, gitlab_oauth, new_provider};
use crate::store::go_time::GoTime;
use crate::store::{self, GitConnection, GitHubApp, GitLabApp, SETTING_PUBLIC_URL};

const INVALID_PANEL_URL: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "invalid_panel_url", "Invalid panel address");
const APP_NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "git_app_not_found", "App not found");
const GITLAB_CREDENTIALS_REQUIRED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "gitlab_app_credentials_required", "The Application ID and Secret are required");
const GITLAB_NOT_CONFIGURED: ApiError =
    ApiError::new(StatusCode::NOT_FOUND, "gitlab_app_not_configured", "Set up the GitLab application first");

// --- OAuth states ---
//
// The returns from GitHub/GitLab don't carry the session cookie (it is SameSite=Strict and the
// navigation comes from another site), so they are authenticated with the state parameter: random,
// single-use, with an expiry and created by a user with a session.

const STATE_TTL: Duration = Duration::from_secs(15 * 60);

/// What an OAuth state was issued for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    GithubManifest,
    GithubInstall,
    Gitlab,
}

/// What the browser's return trip needs to remember.
#[derive(Clone, Debug, Default)]
pub struct OAuthState {
    pub kind: Kind,
    pub panel_url: String,
    pub web_url: String,
    pub api_url: String,
    /// `github_apps.id` or `gitlab_apps.id`.
    pub app_id: i64,
    pub redirect_uri: String,
}

/// Random, single-use states with an expiry, in memory only (a restart voids them).
pub struct StateStore {
    states: Mutex<HashMap<String, (OAuthState, Instant)>>,
    now: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for StateStore {
    fn default() -> Self {
        StateStore::with_clock(Instant::now)
    }
}

impl StateStore {
    /// A store with its own clock, for the tests of the expiry.
    pub fn with_clock(now: impl Fn() -> Instant + Send + Sync + 'static) -> StateStore {
        StateStore { states: Mutex::default(), now: Box::new(now) }
    }

    /// Stores the state and returns its key.
    pub fn issue(&self, state: OAuthState) -> String {
        let now = (self.now)();
        let key = random_hex(24);
        let mut states = self.states.lock().unwrap();
        states.retain(|_, (_, created)| now.duration_since(*created) <= STATE_TTL);
        states.insert(key.clone(), (state, now));
        key
    }

    /// Consumes the state: the same key cannot be used twice.
    pub fn take(&self, key: &str, kind: Kind) -> Option<OAuthState> {
        let (state, created) = self.states.lock().unwrap().remove(key)?;
        (state.kind == kind && (self.now)().duration_since(created) <= STATE_TTL).then_some(state)
    }
}

/// Validates the address the browser opens the panel with (the returns from GitHub/GitLab will come
/// back to it) and reduces it to its origin.
fn panel_url(raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim().trim_end_matches('/');
    // The `url` crate also takes `https:host` and `https:///host`; Go does not.
    let has_host = raw.split_once("://").is_some_and(|(_, rest)| !rest.starts_with(['/', '\\']));
    Url::parse(raw)
        .ok()
        .filter(|u| has_host && matches!(u.scheme(), "http" | "https") && u.path() == "/")
        .map(|u| u.origin().ascii_serialization())
        .ok_or(INVALID_PANEL_URL)
}

/// An address the user typed that the provider module refused.
fn bad_url(e: gitprovider::Error) -> ApiError {
    ApiError { status: StatusCode::BAD_REQUEST, ..UNEXPECTED.with("detail", e) }
}

// --- Return page ---

/// Escapes like Go's `html/template` does in an element.
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\0' => out.push('\u{fffd}'),
            '"' => out.push_str("&#34;"),
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '+' => out.push_str("&#43;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// A JavaScript string literal that cannot close the `<script>` it is in.
fn script_string(s: &str) -> String {
    let mut out = Value::from(s).to_string();
    for (c, escaped) in
        [('<', "\\u003c"), ('>', "\\u003e"), ('&', "\\u0026"), ('\u{2028}', "\\u2028"), ('\u{2029}', "\\u2029")]
    {
        out = out.replace(c, escaped);
    }
    out
}

/// The page that ends a flow. It opens in the popup window: its script tells the panel and closes it.
fn callback_html(ok: bool, message: &str) -> String {
    let (class, title) = if ok { ("ok", "✔ Connected") } else { ("err", "Couldn't connect") };
    let (html, script) = (escape_html(message), script_string(message));
    format!(
        r#"<!doctype html>
<html lang="en"><meta charset="utf-8"><title>Dockfly</title>
<style>body{{font-family:system-ui,sans-serif;display:grid;place-items:center;min-height:100vh;margin:0;color:#333}}
.box{{text-align:center;max-width:28rem;padding:1rem}}.ok{{color:#16a34a}}.err{{color:#dc2626}}</style>
<div class="box"><h2 class="{class}">{title}</h2>
<p>{html}</p><p><a href="/integrations">Back to Dockfly</a></p></div>
<script>

if (window.opener) {{
  window.opener.postMessage({{type: "dockfly-oauth", ok:  {ok} , message: {script}}}, location.origin);
  window.close();
}}
</script></html>"#
    )
}

fn callback_page(ok: bool, message: &str) -> Response {
    let status = if ok { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    let headers = [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")];
    (status, headers, callback_html(ok, message)).into_response()
}

fn failed(message: &str) -> Response {
    callback_page(false, message)
}

/// The query of a return trip. A missing parameter is empty and the first of a repeated one counts,
/// as in Go.
struct Params(String);

impl Params {
    fn new(RawQuery(query): RawQuery) -> Params {
        Params(query.unwrap_or_default())
    }

    fn get(&self, name: &str) -> String {
        form_urlencoded::parse(self.0.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default()
    }
}

/// Runs the end of a flow in a task of its own: the provider hands out the credentials only once, so
/// they must be saved even if the user closes the window.
async fn finish(work: impl Future<Output = Response> + Send + 'static) -> Response {
    tokio::spawn(work).await.unwrap_or_else(|e| internal(e).into_response())
}

// --- GitHub App ---

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ManifestInput {
    #[serde(deserialize_with = "null_default")]
    panel_url: String,
    #[serde(deserialize_with = "null_default")]
    organization: String,
    #[serde(deserialize_with = "null_default")]
    enterprise_url: String,
}

/// `POST /api/git/github/manifest` prepares this installation's GitHub App. The browser posts the
/// manifest to GitHub, which creates the app in one click.
async fn start_github_manifest(State(st): State<AppState>, JsonBody(input): JsonBody<ManifestInput>) -> Result<Json<Value>, ApiError> {
    let panel_url = panel_url(&input.panel_url)?;
    let (web_url, api_url) = github_app::github_web_urls(&input.enterprise_url).map_err(bad_url)?;
    let public_url = st.store.get_setting(SETTING_PUBLIC_URL).await.unwrap_or_default();
    let hook_url = if public_url.is_empty() { String::new() } else { app_hook_url(&public_url) };
    // A GitHub App's name is unique across all of GitHub, so a random suffix avoids clashes between
    // Dockfly installations.
    let manifest = github_app::Manifest::new(&format!("Dockfly {}", random_hex(3)), &panel_url, &hook_url);
    let manifest = serde_json::to_string(&manifest).map_err(internal)?;
    let state = OAuthState { kind: Kind::GithubManifest, panel_url, web_url: web_url.clone(), api_url, ..Default::default() };
    let state = st.oauth_states.issue(state);
    Ok(Json(json!({
        "action": github_app::manifest_form_url(&web_url, input.organization.trim(), &state),
        "manifest": manifest,
        "webhook": !hook_url.is_empty(),
    })))
}

fn app_hook_url(public_url: &str) -> String {
    format!("{public_url}/api/hooks/github-app")
}

/// `GET /api/git/github/manifest` receives, on the way back from GitHub, the code that the
/// just-created app's credentials are obtained with, and then sends the user off to install it on
/// their account or organization.
async fn github_manifest_callback(State(st): State<AppState>, query: RawQuery) -> Response {
    let q = Params::new(query);
    let Some(state) = st.oauth_states.take(&q.get("state"), Kind::GithubManifest) else {
        return failed("The link expired or was already used. Click “Connect with GitHub” again.");
    };
    finish(async move { save_github_app(&st, state, &q.get("code")).await }).await
}

async fn save_github_app(st: &AppState, state: OAuthState, code: &str) -> Response {
    let creds = match github_app::convert_manifest(&state.api_url, code).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "converting the GitHub App manifest");
            return failed(&format!("GitHub didn't return the app: {e}"));
        }
    };
    let has_webhook = !creds.webhook_secret.is_empty();
    let mut app = GitHubApp {
        web_url: state.web_url,
        api_url: state.api_url,
        app_id: creds.id,
        slug: creds.slug,
        name: creds.name,
        owner: creds.owner.login,
        html_url: creds.html_url,
        client_id: creds.client_id,
        client_secret_enc: st.secrets.seal(creds.client_secret.as_bytes()),
        private_key_enc: st.secrets.seal(creds.pem.as_bytes()),
        webhook_secret_enc: if has_webhook { st.secrets.seal(creds.webhook_secret.as_bytes()) } else { Vec::new() },
        webhook_active: has_webhook,
        ..Default::default()
    };
    if let Err(e) = st.store.create_github_app(&mut app).await {
        tracing::error!(error = %e, "saving the GitHub App");
        return failed("Couldn't save the app.");
    }
    let next = OAuthState { kind: Kind::GithubInstall, panel_url: state.panel_url, app_id: app.id, ..Default::default() };
    let next = st.oauth_states.issue(next);
    (StatusCode::FOUND, [(header::LOCATION, github_app::install_url(&app.web_url, &app.slug, &next))]).into_response()
}

/// `GET /api/git/github/setup` is where GitHub comes back to after the app is installed (or its
/// repositories change): it registers the account or organization as a connection.
async fn github_setup(State(st): State<AppState>, query: RawQuery) -> Response {
    let q = Params::new(query);
    if q.get("setup_action") == "request" {
        return callback_page(
            true,
            "The installation was requested from an organization administrator. It will show up here once they approve it.",
        );
    }
    let Some(installation) = q.get("installation_id").parse::<i64>().ok().filter(|id| *id >= 1) else {
        return failed("GitHub didn't say which installation it was.");
    };

    // With a valid state we know which app it is. Without one (the user changed the repositories from
    // GitHub) we look for it: only the app that owns the installation can query it, so this can't be
    // forged.
    let state = st.oauth_states.take(&q.get("state"), Kind::GithubInstall);
    let apps = match &state {
        Some(s) => st.store.get_github_app(s.app_id).await.map(|a| a.into_iter().collect()),
        None => st.store.list_github_apps().await,
    };
    for app in apps.unwrap_or_default() {
        let Ok(client) = st.git.app(&app) else { continue };
        let Ok(inst) = client.installation(installation).await else { continue };
        // The app is public: anyone can install it on their own account and land here. Without the
        // panel's state, only refresh a connection that already exists.
        if state.is_none() && st.store.connections_by_installation(app.id, inst.id).await.unwrap_or_default().is_empty() {
            return failed("Add this account from the Dockfly panel: Integrations → Add account or organization.");
        }
        let mut conn = GitConnection {
            provider: GITHUB.into(),
            auth_type: store::AUTH_GITHUB_APP.into(),
            base_url: app.api_url,
            username: inst.account,
            account_type: inst.account_type,
            settings_url: inst.html_url,
            github_app_id: Some(app.id),
            installation_id: Some(inst.id),
            ..Default::default()
        };
        if let Err(e) = st.store.upsert_installation(&mut conn).await {
            tracing::error!(error = %e, "saving the installation");
            return failed("Couldn't save the connection.");
        }
        st.git.forget(conn.id); // the visible repos may have changed
        return callback_page(true, &format!("GitHub connected: {}", conn.username));
    }
    failed("This installation doesn't belong to any GitHub App of this Dockfly.")
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct InstallInput {
    #[serde(deserialize_with = "null_default")]
    panel_url: String,
}

/// `POST /api/git/github/apps/{id}/install-url` returns the link to install the app on another
/// account or organization.
async fn github_install_url(
    State(st): State<AppState>,
    Path(id): Path<String>,
    JsonBody(input): JsonBody<InstallInput>,
) -> Result<Json<Value>, ApiError> {
    let id = path_id(&id)?;
    let panel_url = panel_url(&input.panel_url)?;
    let app = st.store.get_github_app(id).await.map_err(internal)?.ok_or(APP_NOT_FOUND)?;
    let state = st.oauth_states.issue(OAuthState { kind: Kind::GithubInstall, panel_url, app_id: app.id, ..Default::default() });
    Ok(Json(json!({"url": github_app::install_url(&app.web_url, &app.slug, &state)})))
}

/// The accounts that `matches`, once it is known that no site or app uses them.
async fn unused_connections(st: &AppState, matches: impl Fn(&GitConnection) -> bool) -> Result<Vec<i64>, ApiError> {
    let conns = st.store.list_git_connections().await.map_err(internal)?;
    let ids: Vec<i64> = conns.iter().filter(|c| matches(c)).map(|c| c.id).collect();
    refuse_if_in_use(st, &ids).await?;
    Ok(ids)
}

/// The answer to deleting an app, whose accounts `ids` went away with it.
fn deleted(st: &AppState, result: Result<(), DbErr>, ids: &[i64]) -> Result<StatusCode, ApiError> {
    match result {
        Err(DbErr::RecordNotFound(_)) => return Err(APP_NOT_FOUND),
        r => r.map_err(internal)?,
    }
    ids.iter().for_each(|id| st.git.forget(*id));
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_github_app(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = path_id(&id)?;
    let ids = unused_connections(&st, |c| c.github_app_id == Some(id)).await?;
    deleted(&st, st.store.delete_github_app(id).await, &ids)
}

async fn list_apps(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let github = st.store.list_github_apps().await.map_err(internal)?;
    let gitlab = st.store.list_gitlab_apps().await.map_err(internal)?;
    Ok(Json(json!({"github": github, "gitlab": gitlab})))
}

/// Two syncs at once could leave GitHub with one secret and the database with the other. Not in
/// `AppState`, because a process runs a single panel.
static WEBHOOK_SYNC: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Points the GitHub Apps' webhooks at a new public URL; returns a warning per failure.
pub async fn sync_github_webhooks(st: &AppState, public_url: &str) -> Vec<String> {
    if public_url.is_empty() {
        return Vec::new();
    }
    let (st, public_url) = (st.clone(), public_url.to_string());
    // In a task of its own: a secret that GitHub has and we did not save would void every push.
    let sync = tokio::spawn(async move {
        let _sync = WEBHOOK_SYNC.lock().await;
        // A `PUT /settings` that ran meanwhile may have saved a newer URL: sync to the latest.
        let public_url = match st.store.get_setting(SETTING_PUBLIC_URL).await {
            Ok(url) if url.is_empty() => return Vec::new(),
            Ok(url) => url,
            Err(e) => return vec![e.to_string()],
        };
        let apps = match st.store.list_github_apps().await {
            Ok(apps) => apps,
            Err(e) => return vec![e.to_string()],
        };
        let mut warnings = Vec::new();
        for mut app in apps {
            if let Err(e) = sync_github_webhook(&st, &mut app, &public_url).await {
                warnings.push(format!(
                    "couldn't update the webhook of app {}: enable it at {} with the URL {} ({e:#})",
                    app.name,
                    app.html_url,
                    app_hook_url(&public_url)
                ));
            }
        }
        warnings
    });
    sync.await.unwrap_or_else(|e| vec![e.to_string()])
}

async fn sync_github_webhook(st: &AppState, app: &mut GitHubApp, public_url: &str) -> anyhow::Result<()> {
    let secret = random_hex(32);
    st.git.app(app)?.update_webhook(&app_hook_url(public_url), &secret).await?;
    app.webhook_secret_enc = st.secrets.seal(secret.as_bytes());
    app.webhook_active = true;
    Ok(st.store.update_github_app_webhook(app).await?)
}

// --- GitLab OAuth ---

/// Never `Debug`: it holds the secret.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct GitLabAppInput {
    #[serde(deserialize_with = "null_default")]
    web_url: String,
    #[serde(deserialize_with = "null_default")]
    client_id: String,
    #[serde(deserialize_with = "null_default")]
    client_secret: String,
}

async fn put_gitlab_app(State(st): State<AppState>, JsonBody(input): JsonBody<GitLabAppInput>) -> Result<Json<GitLabApp>, ApiError> {
    let web_url = gitlab_oauth::gitlab_web_url(&input.web_url).map_err(bad_url)?;
    let (client_id, secret) = (input.client_id.trim(), input.client_secret.trim());
    if client_id.is_empty() || secret.is_empty() {
        return Err(GITLAB_CREDENTIALS_REQUIRED);
    }
    let mut app =
        GitLabApp { web_url, client_id: client_id.into(), client_secret_enc: st.secrets.seal(secret.as_bytes()), ..Default::default() };
    st.store.save_gitlab_app(&mut app).await.map_err(internal)?;
    Ok(Json(app))
}

async fn delete_gitlab_app(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = path_id(&id)?;
    let ids = unused_connections(&st, |c| c.gitlab_app_id == Some(id)).await?;
    deleted(&st, st.store.delete_gitlab_app(id).await, &ids)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct AuthorizeInput {
    #[serde(deserialize_with = "null_default")]
    app_id: i64,
    #[serde(deserialize_with = "null_default")]
    panel_url: String,
}

/// `POST /api/git/gitlab/authorize` returns the URL of the authorization window.
async fn gitlab_authorize(State(st): State<AppState>, JsonBody(input): JsonBody<AuthorizeInput>) -> Result<Json<Value>, ApiError> {
    let panel_url = panel_url(&input.panel_url)?;
    let app = st.store.get_gitlab_app(input.app_id).await.map_err(internal)?.ok_or(GITLAB_NOT_CONFIGURED)?;
    let redirect_uri = format!("{panel_url}/api/git/gitlab/callback");
    let state =
        OAuthState { kind: Kind::Gitlab, panel_url, app_id: app.id, redirect_uri: redirect_uri.clone(), ..Default::default() };
    let state = st.oauth_states.issue(state);
    Ok(Json(json!({"url": gitlab_oauth::authorize_url(&app.web_url, &app.client_id, &redirect_uri, &state)})))
}

/// `GET /api/git/gitlab/callback`
async fn gitlab_callback(State(st): State<AppState>, query: RawQuery) -> Response {
    let q = Params::new(query);
    let Some(state) = st.oauth_states.take(&q.get("state"), Kind::Gitlab) else {
        return failed("The link expired or was already used. Click “Connect with GitLab” again.");
    };
    match q.get("error").as_str() {
        "" => finish(async move { connect_gitlab(&st, state, &q.get("code")).await }).await,
        "access_denied" => failed("You canceled the authorization."),
        _ => failed(&format!("GitLab returned an error: {}", q.get("error_description"))),
    }
}

async fn connect_gitlab(st: &AppState, state: OAuthState, code: &str) -> Response {
    let Ok(Some(app)) = st.store.get_gitlab_app(state.app_id).await else {
        return failed("The GitLab application no longer exists.");
    };
    let secret = match st.secrets.open(&app.client_secret_enc) {
        Ok(s) => String::from_utf8_lossy(&s).into_owned(),
        Err(e) => return internal(e).into_response(),
    };
    let tok = match gitlab_oauth::exchange_code(&app.web_url, &app.client_id, &secret, code, &state.redirect_uri).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "exchanging the GitLab authorization code");
            return failed(&e.to_string());
        }
    };
    let base_url = gitlab_oauth::gitlab_api_url(&app.web_url);
    let user = match new_provider(GITLAB, &base_url, &tok.access_token, Options { oauth: true, ..Default::default() }) {
        Ok(p) => p.current_user().await,
        Err(e) => Err(e),
    };
    let username = match user {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(error = %e, "reading the GitLab user");
            return failed(&format!("Couldn't read your GitLab user: {e}"));
        }
    };
    let mut conn = GitConnection {
        provider: GITLAB.into(),
        auth_type: store::AUTH_GITLAB_OAUTH.into(),
        base_url,
        username,
        settings_url: format!("{}/-/user_settings/applications", app.web_url),
        token_enc: st.secrets.seal(tok.access_token.as_bytes()),
        refresh_token_enc: st.secrets.seal(tok.refresh_token.as_bytes()),
        // No expiry is stored as NULL: the token does not expire.
        token_expires_at: tok.expires_at.map(GoTime),
        redirect_uri: state.redirect_uri,
        gitlab_app_id: Some(app.id),
        ..Default::default()
    };
    match st.store.save_gitlab_connection(&mut conn).await {
        Ok(()) => callback_page(true, &format!("GitLab connected: {}", conn.username)),
        Err(e) => internal(e).into_response(),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/git/apps", get(list_apps))
        .route("/git/github/manifest", post(start_github_manifest))
        .route("/git/github/apps/{id}/install-url", post(github_install_url))
        .route("/git/github/apps/{id}", delete(delete_github_app))
        .route("/git/gitlab/apps", put(put_gitlab_app))
        .route("/git/gitlab/apps/{id}", delete(delete_gitlab_app))
        .route("/git/gitlab/authorize", post(gitlab_authorize))
}

/// Where the browser comes back to from GitHub and GitLab. axum would also run these for a HEAD,
/// which would spend the state; Go answers 405.
pub fn public_routes() -> Router<AppState> {
    // Anyone can call it and each call may ask GitHub. The limit of the other public forms; Go has none.
    let setup_limit = from_fn_with_state(RateLimit::per_ip(10, Duration::from_secs(60)), limit);
    Router::new()
        .route("/git/github/manifest", get(github_manifest_callback).head(middleware::method_not_allowed))
        .route("/git/github/setup", get(github_setup.layer(setup_limit)).head(middleware::method_not_allowed))
        .route("/git/gitlab/callback", get(gitlab_callback).head(middleware::method_not_allowed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The results of Go's `panelURL`; the host is also normalized as the browser does.
    #[test]
    fn panel_url_keeps_only_the_origin() {
        for (raw, want) in [
            (" https://panel.example.com// ", "https://panel.example.com"),
            ("http://localhost:81", "http://localhost:81"),
            ("https://H.x/", "https://h.x"),
            ("http://[::1]:81", "http://[::1]:81"),
            ("http://u:p@h", "http://h"),
            ("http://h?x=1", "http://h"),
            ("http://h/?q#f", "http://h"),
        ] {
            assert_eq!(panel_url(raw).unwrap(), want, "{raw}");
        }
        for raw in ["", "h", "//h", "http://", "http:///h", "https:h", "http://h/a", "http://h b", "ftp://h", "javascript://h", "file:///h"] {
            assert_eq!(panel_url(raw).unwrap_err().code, "invalid_panel_url", "{raw}");
        }
    }

    /// Byte for byte what Go's template writes.
    #[test]
    fn the_callback_page_is_go_s() {
        assert_eq!(callback_html(true, "GitHub connected: my-org"), include_str!("../../tests/fixtures/oauth-callback-ok.html"));
        let message = "</script><script>alert('x\"')</script> a+b&c \\ `t` ${z}=\n\t\u{b}\u{c}\0\u{2028}\u{2029}\u{7f}\u{1}\u{1b}é“q”";
        assert_eq!(callback_html(false, message), include_str!("../../tests/fixtures/oauth-callback-failed.html"));
    }
}
