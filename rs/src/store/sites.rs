//! Static sites and their deployments (Go's `store/sites.go`). Task 3 adds the queries.

use serde::{Deserialize, Serialize};

use super::ProxyLocation;
use super::go_time::GoTime;

/// Source of a deployment made by a direct upload.
pub const SOURCE_UPLOAD: &str = "upload";
/// Sources of the deployments that come from a build.
pub const SOURCE_GITHUB: &str = "github";
pub const SOURCE_GITLAB: &str = "gitlab";

/// A static site. The git fields are flattened where Go embeds `SiteGit`, so the JSON key
/// order is Go's.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Site {
    pub id: i64,
    pub name: String,
    pub domains: Vec<String>,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    /// Serves `index.html` for any path that does not exist.
    pub spa: bool,
    /// Builds the branches other than production on their own URL.
    pub previews: bool,
    pub access_list_id: Option<i64>,
    pub locations: Vec<ProxyLocation>,
    pub active_deployment_id: Option<i64>,
    pub created_at: GoTime,
    pub updated_at: GoTime,
    #[serde(flatten)]
    pub git: SiteGit,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_deployment: Option<Deployment>,
}

/// The build configuration of a site linked to a repository. An empty `repo` means the site
/// is only deployed by direct upload. The secrets never serialize and never print.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteGit {
    pub git_connection_id: Option<i64>,
    /// `user/repo` or `group/subgroup/project`.
    pub repo: String,
    pub branch: String,
    pub root_dir: String,
    pub install_command: String,
    pub build_command: String,
    pub output_dir: String,
    pub build_image: String,
    /// The build environment as JSON, sealed.
    #[serde(skip)]
    pub build_env_enc: Vec<u8>,
    pub webhook_id: String,
    #[serde(skip)]
    pub webhook_secret: String,
    /// The secret of the URL that triggers a build (`""` = no hook). Only `set_site_deploy_hook` writes it.
    #[serde(skip)]
    pub deploy_hook: String,
}

impl std::fmt::Debug for SiteGit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteGit")
            .field("git_connection_id", &self.git_connection_id)
            .field("repo", &self.repo)
            .field("branch", &self.branch)
            .finish_non_exhaustive()
    }
}

/// An immutable version of a site's files.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Deployment {
    pub id: i64,
    pub site_id: i64,
    pub source: String,
    pub file_count: i64,
    pub total_bytes: i64,
    pub created_at: GoTime,
    /// Only for deployments that come from a build.
    pub commit_sha: String,
    pub commit_message: String,
    pub branch: String,
    /// Identifies the branch (`""` = production).
    pub preview: String,
}
