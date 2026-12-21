//! GitHub and GitLab: listing repositories, downloading the code of a commit and managing
//! the push webhooks (Go's `internal/gitprovider`).

pub mod github;
pub mod github_app;
pub mod gitlab;
pub mod gitlab_oauth;
pub mod http;
pub mod webhook;

use std::fmt;
use std::sync::Arc;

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

/// Where the token comes from.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// A GitLab OAuth token, sent in `Authorization: Bearer` instead of `PRIVATE-TOKEN`.
    pub oauth: bool,
    /// An installation token of a GitHub App: it only sees the repositories the user picked.
    pub installation: bool,
}

/// Creates a client for the API at `base_url` (see `normalize_base_url`).
pub fn new_provider(provider: &str, base_url: &str, token: &str, opts: Options) -> Result<Arc<dyn Provider>, Error> {
    match provider {
        GITHUB => Ok(Arc::new(github::GitHub(http::Client::new(GITHUB, base_url, token, opts)))),
        GITLAB => Ok(Arc::new(gitlab::GitLab(http::Client::new(GITLAB, base_url, token, opts)))),
        _ => Err(Error::Other(format!("unknown provider: {provider:?}"))),
    }
}

/// Accepts either the URL of the instance or that of its API: `https://gitlab.mycompany.com` is
/// enough, and so is `https://github.mycompany.com`. Empty means the public service.
pub fn normalize_base_url(provider: &str, raw: &str) -> Result<String, Error> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Ok(if provider == GITLAB { "https://gitlab.com/api/v4" } else { "https://api.github.com" }.into());
    }
    let mut u = http::parse_http_url(raw).ok_or_else(|| Error::Other(format!("invalid URL: {raw:?}")))?;
    let suffix = match provider {
        GITLAB => "/api/v4",
        GITHUB if u.host_str() != Some("api.github.com") => "/api/v3", // GitHub Enterprise Server
        _ => "",
    };
    if !u.path().ends_with(suffix) {
        let path = format!("{}{suffix}", u.path().trim_end_matches('/'));
        u.set_path(&path);
    }
    Ok(u.as_str().trim_end_matches('/').into())
}

/// Cuts `s` down to `n` bytes without splitting a character.
fn truncate(s: &str, n: usize) -> &str {
    &s[..s.floor_char_boundary(n)]
}

/// The first line of a commit message.
fn first_line(s: &str) -> String {
    s.trim().split('\n').next().unwrap_or_default().into()
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Named {
    name: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Identified {
    id: i64,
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

    #[test]
    fn normalizes_base_urls() {
        for (provider, raw, want) in [
            (GITHUB, "", "https://api.github.com"),
            (GITHUB, "https://api.github.com/", "https://api.github.com"),
            (GITHUB, "https://github.mycompany.com", "https://github.mycompany.com/api/v3"),
            (GITHUB, " https://github.mycompany.com/api/v3/ ", "https://github.mycompany.com/api/v3"),
            (GITLAB, "", "https://gitlab.com/api/v4"),
            (GITLAB, "https://gitlab.mycompany.com", "https://gitlab.mycompany.com/api/v4"),
            (GITLAB, "https://gitlab.mycompany.com/api/v4", "https://gitlab.mycompany.com/api/v4"),
            (GITLAB, "http://10.0.0.5:8080/git", "http://10.0.0.5:8080/git/api/v4"),
        ] {
            assert_eq!(normalize_base_url(provider, raw).unwrap(), want, "{provider} {raw:?}");
        }
        for bad in ["ftp://x", "x.example", "https:x.example", "https://", "javascript://x"] {
            assert_eq!(normalize_base_url(GITHUB, bad).unwrap_err().to_string(), format!("invalid URL: {:?}", bad.trim_end_matches('/')));
        }
    }

    #[test]
    fn truncates_between_characters() {
        assert_eq!(truncate("short", 140), "short");
        assert_eq!(truncate("aé", 2), "a");
        assert_eq!(first_line("\n Fix\n\nmore"), "Fix");
    }
}
