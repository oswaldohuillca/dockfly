//! GitHub App and GitLab OAuth flows. Task 12 fills this in.

use std::collections::HashMap;
use std::sync::Mutex;

use axum::Router;

use super::AppState;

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
#[derive(Default)]
pub struct StateStore {
    #[allow(dead_code)] // Task 12 uses it
    states: Mutex<HashMap<String, OAuthState>>,
}

impl StateStore {
    /// Stores the state and returns its key.
    pub fn issue(&self, _state: OAuthState) -> String {
        String::new()
    }

    /// Consumes the state: the same key cannot be used twice.
    pub fn take(&self, _key: &str, _kind: Kind) -> Option<OAuthState> {
        None
    }
}

/// Points the GitHub Apps' webhooks at a new public URL; returns a warning per failure.
pub async fn sync_github_webhooks(_st: &AppState, _public_url: &str) -> Vec<String> {
    Vec::new()
}

pub fn routes() -> Router<AppState> {
    Router::new()
}

pub fn public_routes() -> Router<AppState> {
    Router::new()
}
