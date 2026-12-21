//! The GitLab client.

use async_trait::async_trait;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use super::http::{Client, query, query_escape, segment};
use super::{Commit, Error, Provider, Repo, State, Status, first_line, truncate};

pub(super) struct GitLab(pub(super) Client);

/// The path `group/project` is one segment: GitLab takes it as the project ID (`group%2Fproject`).
fn project(repo: &str) -> Result<String, Error> {
    Ok(format!("/projects/{}", segment(repo)?))
}

#[async_trait]
impl Provider for GitLab {
    async fn current_user(&self) -> Result<String, Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct User {
            username: String,
        }
        Ok(self.0.json::<User>(Method::GET, "/user", None).await?.username)
    }

    async fn list_repos(&self, search: &str) -> Result<Vec<Repo>, Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Raw {
            path_with_namespace: String,
            default_branch: String,
            visibility: String,
            web_url: String,
        }
        let mut q = vec![("membership", "true"), ("order_by", "last_activity_at"), ("per_page", "100")];
        if !search.is_empty() {
            q.push(("search", search));
        }
        q.push(("simple", "true"));
        let raw: Vec<Raw> = self.0.json(Method::GET, &format!("/projects?{}", query(&q)), None).await?;
        let repo = |r: Raw| Repo {
            full_name: r.path_with_namespace,
            default_branch: r.default_branch,
            private: r.visibility != "public",
            web_url: r.web_url,
        };
        Ok(raw.into_iter().map(repo).collect())
    }

    async fn list_branches(&self, repo: &str) -> Result<Vec<String>, Error> {
        let path = format!("{}/repository/branches?per_page=100", project(repo)?);
        let raw: Vec<super::Named> = self.0.json(Method::GET, &path, None).await?;
        Ok(raw.into_iter().map(|b| b.name).collect())
    }

    async fn latest_commit(&self, repo: &str, branch: &str) -> Result<Commit, Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Raw {
            id: String,
            message: String,
        }
        let path = format!("{}/repository/commits/{}", project(repo)?, segment(branch)?);
        let raw: Raw = self.0.json(Method::GET, &path, None).await?;
        Ok(Commit { sha: raw.id, message: first_line(&raw.message) })
    }

    async fn tarball(&self, repo: &str, sha: &str) -> Result<reqwest::Response, Error> {
        self.0.download(&format!("{}/repository/archive.tar.gz?sha={}", project(repo)?, query_escape(sha))).await
    }

    async fn create_webhook(&self, repo: &str, url: &str, secret: &str) -> Result<String, Error> {
        let body = json!({"url": url, "token": secret, "push_events": true, "enable_ssl_verification": true});
        let hook: super::Identified = self.0.json(Method::POST, &format!("{}/hooks", project(repo)?), Some(&body)).await?;
        Ok(hook.id.to_string())
    }

    async fn delete_webhook(&self, repo: &str, id: &str) -> Result<(), Error> {
        let path = format!("{}/hooks/{}", project(repo)?, segment(id)?);
        match self.0.run(Method::DELETE, &path, None).await {
            Err(e) if e.is_not_found() => Ok(()), // it was already gone
            r => r,
        }
    }

    async fn set_status(&self, repo: &str, sha: &str, st: &Status) -> Result<(), Error> {
        let state = match st.state {
            State::Pending => "running",
            State::Success => "success",
            State::Failure => "failed",
        };
        let mut body = json!({"state": state, "name": st.name, "description": truncate(&st.description, 255)});
        if !st.url.is_empty() {
            body["target_url"] = Value::from(st.url.as_str());
        }
        self.0.run(Method::POST, &format!("{}/statuses/{}", project(repo)?, segment(sha)?), Some(&body)).await
    }
}
