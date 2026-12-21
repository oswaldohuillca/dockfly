//! Push webhooks for the sites and apps linked to a repository. With a GitHub App the pushes
//! arrive through the app's single webhook; with a token, Dockfly creates a webhook of its own in
//! the repository.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex};

use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::{ApiError, AppState, errors};
use crate::gitauth::Providers;
use crate::gitprovider::Provider;
use crate::store::{self, SETTING_PUBLIC_URL};

/// Marks whatever receives its pushes through the GitHub App's webhook.
pub const APP_WEBHOOK: &str = "github-app";

pub const WEBHOOK_NO_PUBLIC_URL: ApiError = ApiError::new(
    StatusCode::INTERNAL_SERVER_ERROR,
    "webhook_public_url_missing",
    "Set Dockfly's public URL in Integrations to deploy on every push",
);
pub const WEBHOOK_CREATE: ApiError =
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "webhook_create_failed", "Couldn't create the webhook: {detail}");
pub const CONNECTION_IN_USE: ApiError = ApiError::new(
    StatusCode::CONFLICT,
    "git_connection_in_use",
    "These sites and apps use it; disconnect them first: {sites}",
);

/// What receives a repository's pushes: a site or an app.
pub struct HookTarget {
    pub connection_id: Option<i64>,
    pub repo: String,
    /// The webhook stored right now (empty when there is none).
    pub hook: HookState,
    /// The path of its own webhook after `/api/hooks/<provider>/`.
    pub path: String,
}

/// Never `Debug`: it holds the secret.
#[derive(Clone, Default)]
pub struct HookState {
    pub id: String,
    pub secret: String,
}

impl HookTarget {
    /// Has a webhook of its own in the repository.
    fn own(&self) -> bool {
        !self.hook.id.is_empty() && self.hook.id != APP_WEBHOOK
    }
}

pub fn site_hook(site: &store::Site) -> HookTarget {
    HookTarget {
        connection_id: site.git.git_connection_id,
        repo: site.git.repo.clone(),
        hook: HookState { id: site.git.webhook_id.clone(), secret: site.git.webhook_secret.clone() },
        path: site.id.to_string(),
    }
}

/// An image app has no repository: it never gets a webhook.
pub fn app_hook(app: &store::App) -> HookTarget {
    HookTarget {
        connection_id: app.git_connection_id.filter(|_| app.source != store::APP_SOURCE_IMAGE),
        repo: app.repo.clone(),
        hook: HookState { id: app.webhook_id.clone(), secret: app.webhook_secret.clone() },
        path: format!("apps/{}", app.id),
    }
}

/// A warning with a code, so that the panel can translate it: `null` or `{"error","code","params"}`.
pub fn problem(e: Option<&ApiError>) -> Value {
    let Some(e) = e else { return Value::Null };
    let mut v = json!({"error": e.text(), "code": e.code});
    if !e.params.is_empty() {
        v["params"] = Value::from_iter(e.params.clone());
    }
    v
}

pub enum ConnectionError {
    NotFound,
    Other(anyhow::Error),
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectionError::NotFound => f.write_str("not found"),
            ConnectionError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

/// Loads an account and builds its client.
pub async fn connection_provider(
    st: &AppState,
    id: i64,
) -> Result<(store::GitConnection, Arc<dyn Provider>), ConnectionError> {
    let conn = st
        .store
        .get_git_connection(id)
        .await
        .map_err(|e| ConnectionError::Other(e.into()))?
        .ok_or(ConnectionError::NotFound)?;
    let p = st.git.provider(&conn).await.map_err(ConnectionError::Other)?;
    Ok((conn, p))
}

/// Decides which webhook should end up stored for `t` (creating it in the repository when needed).
/// If the pushes are not going to deploy, it also returns the reason. An own webhook is kept.
pub async fn ensure_webhook(st: &AppState, t: &HookTarget) -> (HookState, Option<ApiError>) {
    let Some(id) = t.connection_id else { return (HookState::default(), None) };
    let (conn, prov) = match connection_provider(st, id).await {
        Ok(c) => c,
        Err(e) => return (t.hook.clone(), Some(WEBHOOK_CREATE.with("detail", e))),
    };
    if conn.auth_type == store::AUTH_GITHUB_APP {
        if let Some(app_id) = conn.github_app_id
            && let Ok(Some(app)) = st.store.get_github_app(app_id).await
            && app.webhook_active
        {
            return (HookState { id: APP_WEBHOOK.into(), secret: String::new() }, None);
        }
        return (HookState::default(), Some(WEBHOOK_NO_PUBLIC_URL));
    }
    if t.own() {
        return (t.hook.clone(), None);
    }
    let public_url = st.store.get_setting(SETTING_PUBLIC_URL).await.unwrap_or_default();
    if public_url.is_empty() {
        return (HookState::default(), Some(WEBHOOK_NO_PUBLIC_URL));
    }
    let secret = random_hex(32);
    let url = format!("{public_url}/api/hooks/{}/{}", conn.provider, t.path);
    match prov.create_webhook(&t.repo, &url, &secret).await {
        Ok(id) => (HookState { id, secret }, None),
        Err(e) => (HookState::default(), Some(WEBHOOK_CREATE.with("detail", e))),
    }
}

/// One lock per site: a provider that hangs must not block the other sites. Not in `AppState`,
/// because a process runs a single panel.
static LINKS: LazyLock<Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Mutex::default);

/// Held from loading a site until its link to the repository is saved (or the site deleted), so
/// that two changes at once don't leave a webhook that nobody knows.
pub async fn lock_link(site: i64) -> OwnedMutexGuard<()> {
    let lock = {
        let mut links = LINKS.lock().expect("links lock");
        // Whoever holds or awaits a lock has a clone of it.
        links.retain(|_, l| Arc::strong_count(l) > 1);
        links.entry(site).or_default().clone()
    };
    lock.lock_owned().await
}

/// Tries to delete `t`'s own webhook. A failure (token revoked, repository deleted...) is only
/// logged: it must not block unlinking.
pub async fn remove_webhook(st: &AppState, t: &HookTarget) {
    let Some(id) = t.connection_id.filter(|_| t.own()) else { return };
    let result = match connection_provider(st, id).await {
        Ok((_, p)) => p.delete_webhook(&t.repo, &t.hook.id).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    if let Err(e) = result {
        tracing::warn!(repo = %t.repo, error = %e, "couldn't delete the webhook");
    }
}

/// 409 if a site or app uses any of the connections `ids`: they would be left unable to build and
/// with orphan webhooks.
pub async fn refuse_if_in_use(st: &AppState, ids: &[i64]) -> Result<(), ApiError> {
    let mut names: Vec<String> =
        st.store.sites_using_connections(ids).await.map_err(errors::internal)?.into_iter().map(|s| s.name).collect();
    names.extend(st.store.app_names_using_connections(ids).await.map_err(errors::internal)?);
    if names.is_empty() { Ok(()) } else { Err(CONNECTION_IN_USE.with("sites", names.join(", "))) }
}

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::fill(&mut b[..]);
    b.iter().map(|x| format!("{x:02x}")).collect()
}
