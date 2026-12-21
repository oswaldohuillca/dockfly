//! GitHub and GitLab: listing repositories, downloading the code of a commit and managing
//! the push webhooks (Go's `internal/gitprovider`). Task 6 fills in the clients.

pub mod github;
pub mod github_app;
pub mod gitlab;
pub mod gitlab_oauth;
pub mod http;
pub mod webhook;

use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub const GITHUB: &str = "github";
pub const GITLAB: &str = "gitlab";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Repo {
    /// `user/repo` or `group/subgroup/project`.
    pub full_name: String,
    pub default_branch: String,
    pub private: bool,
    pub web_url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Commit {
    pub sha: String,
    pub message: String,
}

/// A push event received through a webhook.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Push {
    pub branch: String,
    /// Empty when the branch was deleted.
    pub commit: Commit,
    pub deleted: bool,
    /// Only in GitHub App webhooks, which are shared by all the repositories.
    pub repo: String,
    pub installation_id: i64,
}

/// The states of a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    Success,
    Failure,
}

/// The state of a build as it is shown on the commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// Identifies the check (`dockfly/my-site`).
    pub name: String,
    pub description: String,
    /// Where the status link points to.
    pub url: String,
}

/// An error from GitHub, GitLab or the way to them.
#[derive(Debug)]
pub enum Error {
    /// The provider answered with an error status.
    Api { status: u16, message: String },
    /// Anything else: network, bad input, bad answer. Go's text.
    Other(String),
}

impl Error {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Api { status: 404, .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api { status: 401, .. } => f.write_str("invalid or expired token"),
            Error::Api { status: 403, message } => write!(f, "the token does not have enough permissions: {message}"),
            Error::Api { status: 404, .. } => f.write_str("not found, or the token has no access"),
            Error::Api { status, message } => write!(f, "error {status}: {message}"),
            Error::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Validates the token and returns the user name.
    async fn current_user(&self) -> Result<String, Error>;
    async fn list_repos(&self, query: &str) -> Result<Vec<Repo>, Error>;
    async fn list_branches(&self, repo: &str) -> Result<Vec<String>, Error>;
    async fn latest_commit(&self, repo: &str, branch: &str) -> Result<Commit, Error>;
    /// The code of the commit as a `.tar.gz` inside a single root directory, which the caller strips.
    async fn tarball(&self, repo: &str, sha: &str) -> Result<reqwest::Response, Error>;
    /// Returns the webhook's ID.
    async fn create_webhook(&self, repo: &str, url: &str, secret: &str) -> Result<String, Error>;
    async fn delete_webhook(&self, repo: &str, id: &str) -> Result<(), Error>;
    /// Marks the commit with the state of the build.
    async fn set_status(&self, repo: &str, sha: &str, status: &Status) -> Result<(), Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_like_go() {
        let e = Error::Api { status: 404, message: "x".into() };
        assert!(e.is_not_found());
        assert_eq!(e.to_string(), "not found, or the token has no access");
        assert_eq!(Error::Api { status: 500, message: "boom".into() }.to_string(), "error 500: boom");
        assert_eq!(serde_json::to_string(&State::Failure).unwrap(), "\"failure\"");
    }
}
