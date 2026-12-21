//! Git accounts, their apps and builds (Go's `store/git.go`). Task 3 adds the queries.
//! The sealed columns (`*_enc`) never serialize and never print.

use serde::{Deserialize, Serialize};

use super::go_time::GoTime;

/// Ways of authenticating a connection.
pub const AUTH_TOKEN: &str = "token";
pub const AUTH_GITHUB_APP: &str = "github_app";
pub const AUTH_GITLAB_OAUTH: &str = "gitlab_oauth";

/// Build states.
pub const BUILD_QUEUED: &str = "queued";
pub const BUILD_RUNNING: &str = "running";
pub const BUILD_SUCCESS: &str = "success";
pub const BUILD_FAILED: &str = "failed";
pub const BUILD_CANCELED: &str = "canceled";

/// What started a build.
pub const TRIGGER_PUSH: &str = "push";
pub const TRIGGER_MANUAL: &str = "manual";
/// The site's deploy hook.
pub const TRIGGER_HOOK: &str = "hook";

/// The key of the panel's public URL in `settings`.
pub const SETTING_PUBLIC_URL: &str = "public_url";

/// A linked GitHub or GitLab account or organization.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitConnection {
    pub id: i64,
    /// `github` or `gitlab`.
    pub provider: String,
    pub auth_type: String,
    /// The API URL: allows GitHub Enterprise and self-hosted GitLab.
    pub base_url: String,
    /// User or organization.
    pub username: String,
    pub account_type: String,
    pub settings_url: String,
    pub created_at: GoTime,
    /// Access token (personal or OAuth), sealed. Empty for GitHub App installations.
    #[serde(skip)]
    pub token_enc: Vec<u8>,
    #[serde(skip)]
    pub refresh_token_enc: Vec<u8>,
    #[serde(skip)]
    pub token_expires_at: Option<GoTime>,
    /// GitLab requires it on refresh too.
    #[serde(skip)]
    pub redirect_uri: String,
    pub github_app_id: Option<i64>,
    pub installation_id: Option<i64>,
    pub gitlab_app_id: Option<i64>,
}

impl std::fmt::Debug for GitConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitConnection")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("auth_type", &self.auth_type)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// This Dockfly installation's own GitHub App.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubApp {
    pub id: i64,
    pub web_url: String,
    pub api_url: String,
    pub app_id: i64,
    pub slug: String,
    pub name: String,
    pub owner: String,
    pub html_url: String,
    pub client_id: String,
    #[serde(skip)]
    pub client_secret_enc: Vec<u8>,
    #[serde(skip)]
    pub webhook_secret_enc: Vec<u8>,
    #[serde(skip)]
    pub private_key_enc: Vec<u8>,
    pub webhook_active: bool,
    pub created_at: GoTime,
}

impl std::fmt::Debug for GitHubApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubApp").field("id", &self.id).field("slug", &self.slug).finish_non_exhaustive()
    }
}

/// An OAuth application registered on a GitLab instance.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GitLabApp {
    pub id: i64,
    pub web_url: String,
    pub client_id: String,
    #[serde(skip)]
    pub client_secret_enc: Vec<u8>,
    pub created_at: GoTime,
}

impl std::fmt::Debug for GitLabApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitLabApp").field("id", &self.id).field("web_url", &self.web_url).finish_non_exhaustive()
    }
}

/// One run of a site's build.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Build {
    pub id: i64,
    pub site_id: i64,
    pub status: String,
    pub trigger: String,
    pub branch: String,
    /// `""` = production.
    pub preview: String,
    pub commit_sha: String,
    pub commit_message: String,
    pub deployment_id: Option<i64>,
    pub error: String,
    pub created_at: GoTime,
    pub started_at: Option<GoTime>,
    pub finished_at: Option<GoTime>,
}
