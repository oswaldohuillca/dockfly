//! Opens the stored credentials into working providers (Go's `internal/gitauth`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::gitprovider::github_app::App;
use crate::gitprovider::{Options, Provider, gitlab_oauth, new_provider};
use crate::secrets::SecretBox;
use crate::store::go_time::GoTime;
use crate::store::{self, Store};

/// How long before expiry a token is renewed: a build can take several minutes just to
/// download the code.
const REFRESH_MARGIN: TimeDelta = TimeDelta::minutes(10);

/// What the builder needs from the resolver; tests pass their own.
#[async_trait]
pub trait Providers: Send + Sync {
    async fn provider(&self, conn: &store::GitConnection) -> Result<Arc<dyn Provider>>;
}

/// Never `Debug`: the cache holds installation tokens.
pub struct Resolver {
    store: Arc<Store>,
    secrets: Arc<SecretBox>,
    /// Installation tokens, per connection. They live in memory only.
    cache: Mutex<HashMap<i64, (String, DateTime<Utc>)>>,
    /// One refresh at a time per connection.
    locks: Mutex<HashMap<i64, Arc<AsyncMutex<()>>>>,
}

impl Resolver {
    pub fn new(store: Arc<Store>, secrets: Arc<SecretBox>) -> Resolver {
        Resolver { store, secrets, cache: Mutex::default(), locks: Mutex::default() }
    }

    /// The GitHub App with its secrets opened.
    pub fn app(&self, app: &store::GitHubApp) -> Result<App> {
        let pem = self.secrets.open(&app.private_key_enc).map_err(|e| anyhow!(e))?;
        Ok(App::new(&app.api_url, app.app_id, &pem)?)
    }

    /// Drops what is cached for a connection (after it is deleted or its app changes).
    pub fn forget(&self, conn_id: i64) {
        self.cache.lock().unwrap().remove(&conn_id);
    }

    async fn lock(&self, conn_id: i64) -> OwnedMutexGuard<()> {
        let l = self.locks.lock().unwrap().entry(conn_id).or_default().clone();
        l.lock_owned().await
    }

    async fn installation_token(&self, conn: &store::GitConnection) -> Result<String> {
        let (Some(app_id), Some(installation)) = (conn.github_app_id, conn.installation_id) else {
            anyhow::bail!("the connection {} has no valid GitHub installation", conn.username);
        };
        let _guard = self.lock(conn.id).await;
        let fresh = |c: &(String, DateTime<Utc>)| c.1 - Utc::now() > REFRESH_MARGIN;
        if let Some(c) = self.cache.lock().unwrap().get(&conn.id).filter(|c| fresh(c)) {
            return Ok(c.0.clone());
        }
        let app = self.store.get_github_app(app_id).await?;
        let app = app.ok_or_else(|| anyhow!("the GitHub App of {} no longer exists", conn.username))?;
        let (token, expires) = self
            .app(&app)?
            .installation_token(installation)
            .await
            .map_err(|e| anyhow!("GitHub denied access to {} (was the app uninstalled?): {e}", conn.username))?;
        self.cache.lock().unwrap().insert(conn.id, (token.clone(), expires));
        Ok(token)
    }

    /// Renewing and saving run in a task of their own that owns the lock: GitLab invalidates the
    /// old refresh token, so losing the new one would leave the connection unusable.
    async fn gitlab_token(&self, conn: &store::GitConnection) -> Result<String> {
        let guard = self.lock(conn.id).await;
        let (store, secrets, id, username) = (self.store.clone(), self.secrets.clone(), conn.id, conn.username.clone());
        tokio::spawn(async move {
            let _guard = guard;
            let result = gitlab_token(&store, &secrets, id, &username).await;
            if let Err(e) = &result {
                // The caller may be gone: this is the only trace of a failed refresh or save.
                tracing::warn!(connection = id, error = %e, "couldn't renew the GitLab token");
            }
            result
        })
        .await?
    }
}

async fn gitlab_token(store: &Store, secrets: &SecretBox, id: i64, username: &str) -> Result<String> {
    // Re-read the connection inside the lock: another build may have renewed the token while we
    // waited, and the previous refresh token is dead.
    let mut fresh = store.get_git_connection(id).await?.ok_or_else(|| anyhow!("not found"))?;
    // No expiry stored (NULL) means the token does not expire. A refresh answer without expiry is
    // saved as Go's zero time instead, so the next use refreshes again.
    if fresh.token_expires_at.is_none_or(|t| t.0 - Utc::now() > REFRESH_MARGIN) {
        return Ok(String::from_utf8(secrets.open(&fresh.token_enc).map_err(|e| anyhow!(e))?)?);
    }
    let app_id = fresh.gitlab_app_id.ok_or_else(|| anyhow!("the connection {username} has no GitLab application"))?;
    let app = store.get_gitlab_app(app_id).await?;
    let app = app.ok_or_else(|| anyhow!("the GitLab application of {username} no longer exists"))?;
    let secret = String::from_utf8(secrets.open(&app.client_secret_enc).map_err(|e| anyhow!(e))?)?;
    let refresh = String::from_utf8(secrets.open(&fresh.refresh_token_enc).map_err(|e| anyhow!(e))?)?;
    let tok = gitlab_oauth::refresh(&app.web_url, &app.client_id, &secret, &refresh, &fresh.redirect_uri)
        .await
        .map_err(|e| anyhow!("GitLab has to be connected again ({username}): {e}"))?;
    fresh.token_enc = secrets.seal(tok.access_token.as_bytes());
    fresh.refresh_token_enc = secrets.seal(tok.refresh_token.as_bytes());
    fresh.token_expires_at = Some(tok.expires_at.map(GoTime).unwrap_or_default());
    store.update_connection_tokens(&fresh).await?;
    Ok(tok.access_token)
}

#[async_trait]
impl Providers for Resolver {
    async fn provider(&self, conn: &store::GitConnection) -> Result<Arc<dyn Provider>> {
        let (token, opts) = match conn.auth_type.as_str() {
            store::AUTH_GITHUB_APP => (self.installation_token(conn).await?, Options { installation: true, ..Default::default() }),
            store::AUTH_GITLAB_OAUTH => (self.gitlab_token(conn).await?, Options { oauth: true, ..Default::default() }),
            _ => {
                let token = self.secrets.open(&conn.token_enc).map_err(|e| anyhow!(e));
                let token = token.and_then(|t| Ok(String::from_utf8(t)?));
                (token.with_context(|| format!("could not decrypt the token of {}", conn.username))?, Options::default())
            }
        };
        Ok(new_provider(&conn.provider, &conn.base_url, &token, opts)?)
    }
}
