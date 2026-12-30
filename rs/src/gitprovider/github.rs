//! The GitHub client.

use async_trait::async_trait;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use super::http::{Client, segment};
use super::{Commit, Error, Provider, Repo, Status, first_line, truncate};

pub(super) struct GitHub(pub(super) Client);

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawRepo {
    full_name: String,
    default_branch: String,
    private: bool,
    html_url: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Installed {
    repositories: Vec<RawRepo>,
}

/// Escapes each part of `user/repo` separately.
fn repo_path(repo: &str) -> Result<String, Error> {
    let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
    Ok(format!("/repos/{}/{}", segment(owner)?, segment(name)?))
}

#[async_trait]
impl Provider for GitHub {
    async fn current_user(&self) -> Result<String, Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct User {
            login: String,
        }
        Ok(self.0.json::<User>(Method::GET, "/user", None).await?.login)
    }

    /// Up to 300 repositories, the most recently active first; `query` filters them. With an
    /// installation token, those the user granted to the GitHub App.
    async fn list_repos(&self, query: &str) -> Result<Vec<Repo>, Error> {
        let query = query.to_lowercase();
        let mut out = Vec::new();
        for page in 1..=3 {
            let raw = if self.0.opts.installation {
                let path = format!("/installation/repositories?per_page=100&page={page}");
                self.0.json::<Installed>(Method::GET, &path, None).await?.repositories
            } else {
                let path = format!("/user/repos?per_page=100&sort=updated&page={page}");
                self.0.json::<Vec<RawRepo>>(Method::GET, &path, None).await?
            };
            let last = raw.len() < 100;
            out.extend(raw.into_iter().filter(|r| r.full_name.to_lowercase().contains(&query)).map(|r| Repo {
                full_name: r.full_name,
                default_branch: r.default_branch,
                private: r.private,
                web_url: r.html_url,
            }));
            if last {
                break;
            }
        }
        Ok(out)
    }

    async fn list_branches(&self, repo: &str) -> Result<Vec<String>, Error> {
        let path = format!("{}/branches?per_page=100", repo_path(repo)?);
        let raw: Vec<super::Named> = self.0.json(Method::GET, &path, None).await?;
        Ok(raw.into_iter().map(|b| b.name).collect())
    }

    async fn latest_commit(&self, repo: &str, branch: &str) -> Result<Commit, Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Raw {
            sha: String,
            commit: Commit,
        }
        let path = format!("{}/commits/{}", repo_path(repo)?, segment(branch)?);
        let raw: Raw = self.0.json(Method::GET, &path, None).await?;
        Ok(Commit { sha: raw.sha, message: first_line(&raw.commit.message) })
    }

    async fn tarball(&self, repo: &str, sha: &str) -> Result<reqwest::Response, Error> {
        self.0.download(&format!("{}/tarball/{}", repo_path(repo)?, segment(sha)?)).await
    }

    async fn create_webhook(&self, repo: &str, url: &str, secret: &str) -> Result<String, Error> {
        let body = json!({"name": "web", "active": true, "events": ["push"],
            "config": {"url": url, "content_type": "json", "secret": secret, "insecure_ssl": "0"}});
        let hook: super::Identified = self.0.json(Method::POST, &format!("{}/hooks", repo_path(repo)?), Some(&body)).await?;
        Ok(hook.id.to_string())
    }

    async fn delete_webhook(&self, repo: &str, id: &str) -> Result<(), Error> {
        let path = format!("{}/hooks/{}", repo_path(repo)?, segment(id)?);
        match self.0.run(Method::DELETE, &path, None).await {
            Err(e) if e.is_not_found() => Ok(()), // it was already gone
            r => r,
        }
    }

    async fn set_status(&self, repo: &str, sha: &str, st: &Status) -> Result<(), Error> {
        let mut body = json!({"state": st.state, "context": st.name, "description": truncate(&st.description, 140)});
        if !st.url.is_empty() {
            body["target_url"] = Value::from(st.url.as_str());
        }
        self.0.run(Method::POST, &format!("{}/statuses/{}", repo_path(repo)?, segment(sha)?), Some(&body)).await
    }
}
