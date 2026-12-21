//! Git accounts, their apps, builds and settings (Go's `store/git.go`).
//! The sealed columns (`*_enc`) never serialize and never print.

use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement};
use serde::{Deserialize, Serialize};

use super::go_time::GoTime;
use super::users::must_affect;
use super::{Site, Store, build, git_connection, github_app, gitlab_app, setting, site};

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

fn blob(b: &[u8]) -> Option<Vec<u8>> {
    (!b.is_empty()).then(|| b.to_vec())
}

impl From<git_connection::Model> for GitConnection {
    fn from(m: git_connection::Model) -> Self {
        GitConnection {
            id: m.id,
            provider: m.provider,
            auth_type: m.auth_type,
            base_url: m.base_url,
            username: m.username,
            account_type: m.account_type,
            settings_url: m.settings_url,
            created_at: m.created_at,
            token_enc: m.token_enc,
            refresh_token_enc: m.refresh_token_enc.unwrap_or_default(),
            token_expires_at: m.token_expires_at,
            redirect_uri: m.redirect_uri,
            github_app_id: m.github_app_id,
            installation_id: m.installation_id,
            gitlab_app_id: m.gitlab_app_id,
        }
    }
}

impl From<github_app::Model> for GitHubApp {
    fn from(m: github_app::Model) -> Self {
        GitHubApp {
            id: m.id,
            web_url: m.web_url,
            api_url: m.api_url,
            app_id: m.app_id,
            slug: m.slug,
            name: m.name,
            owner: m.owner,
            html_url: m.html_url,
            client_id: m.client_id,
            client_secret_enc: m.client_secret_enc,
            webhook_secret_enc: m.webhook_secret_enc.unwrap_or_default(),
            private_key_enc: m.private_key_enc,
            webhook_active: m.webhook_active,
            created_at: m.created_at,
        }
    }
}

impl From<gitlab_app::Model> for GitLabApp {
    fn from(m: gitlab_app::Model) -> Self {
        GitLabApp { id: m.id, web_url: m.web_url, client_id: m.client_id, client_secret_enc: m.client_secret_enc, created_at: m.created_at }
    }
}

impl From<build::Model> for Build {
    fn from(m: build::Model) -> Self {
        Build {
            id: m.id,
            site_id: m.site_id,
            status: m.status,
            trigger: m.trigger,
            branch: m.branch,
            preview: m.preview,
            commit_sha: m.commit_sha,
            commit_message: m.commit_message,
            deployment_id: m.deployment_id,
            error: m.error,
            created_at: m.created_at,
            started_at: m.started_at,
            finished_at: m.finished_at,
        }
    }
}

impl Build {
    /// The build will no longer change state.
    pub fn finished(&self) -> bool {
        matches!(self.status.as_str(), BUILD_SUCCESS | BUILD_FAILED | BUILD_CANCELED)
    }
}

fn connection_active(c: &GitConnection) -> git_connection::ActiveModel {
    git_connection::ActiveModel {
        provider: Set(c.provider.clone()),
        auth_type: Set(c.auth_type.clone()),
        base_url: Set(c.base_url.clone()),
        username: Set(c.username.clone()),
        account_type: Set(c.account_type.clone()),
        settings_url: Set(c.settings_url.clone()),
        token_enc: Set(c.token_enc.clone()),
        refresh_token_enc: Set(blob(&c.refresh_token_enc)),
        token_expires_at: Set(c.token_expires_at),
        redirect_uri: Set(c.redirect_uri.clone()),
        github_app_id: Set(c.github_app_id),
        installation_id: Set(c.installation_id),
        gitlab_app_id: Set(c.gitlab_app_id),
        created_at: Set(c.created_at),
        ..Default::default()
    }
}

impl Store {
    // --- Settings ---

    /// Inserts or overwrites a setting.
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<(), DbErr> {
        setting::Entity::insert(setting::ActiveModel { key: Set(key.into()), value: Set(value.into()) })
            .on_conflict(OnConflict::column(setting::Column::Key).update_column(setting::Column::Value).to_owned())
            .exec(&self.db)
            .await?;
        Ok(())
    }

    // --- Git connections ---

    pub async fn list_git_connections(&self) -> Result<Vec<GitConnection>, DbErr> {
        let rows = git_connection::Entity::find().order_by_asc(git_connection::Column::Id).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn get_git_connection(&self, id: i64) -> Result<Option<GitConnection>, DbErr> {
        Ok(git_connection::Entity::find_by_id(id).one(&self.db).await?.map(Into::into))
    }

    /// Sets `id` and `created_at`; an empty `auth_type` becomes `token`.
    pub async fn create_git_connection(&self, c: &mut GitConnection) -> Result<(), DbErr> {
        c.created_at = GoTime::now();
        if c.auth_type.is_empty() {
            c.auth_type = AUTH_TOKEN.into();
        }
        c.id = connection_active(c).insert(&self.db).await?.id;
        Ok(())
    }

    /// Records (or updates) the connection of a GitHub App installation; installing the
    /// same account twice does not duplicate it. `token_enc` is `NOT NULL` and installations
    /// have no token (it is minted on demand), so it is stored empty.
    pub async fn upsert_installation(&self, c: &mut GitConnection) -> Result<(), DbErr> {
        let existing = git_connection::Entity::find()
            .filter(git_connection::Column::GithubAppId.eq(c.github_app_id))
            .filter(git_connection::Column::InstallationId.eq(c.installation_id))
            .one(&self.db)
            .await?;
        let Some(e) = existing else { return self.create_git_connection(c).await };
        c.id = e.id;
        c.created_at = e.created_at;
        git_connection::Entity::update_many()
            .set(git_connection::ActiveModel {
                username: Set(c.username.clone()),
                account_type: Set(c.account_type.clone()),
                settings_url: Set(c.settings_url.clone()),
                ..Default::default()
            })
            .filter(git_connection::Column::Id.eq(e.id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    pub async fn connections_by_installation(&self, app_id: i64, installation_id: i64) -> Result<Vec<GitConnection>, DbErr> {
        let rows = git_connection::Entity::find()
            .filter(git_connection::Column::GithubAppId.eq(app_id))
            .filter(git_connection::Column::InstallationId.eq(installation_id))
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Stores a GitLab OAuth authorization; the same user authorizing again updates their
    /// tokens instead of duplicating the row.
    pub async fn save_gitlab_connection(&self, c: &mut GitConnection) -> Result<(), DbErr> {
        let existing = git_connection::Entity::find()
            .filter(git_connection::Column::GitlabAppId.eq(c.gitlab_app_id))
            .filter(git_connection::Column::Username.eq(c.username.as_str()))
            .one(&self.db)
            .await?;
        let Some(e) = existing else { return self.create_git_connection(c).await };
        c.id = e.id;
        c.created_at = e.created_at;
        git_connection::Entity::update_many()
            .set(git_connection::ActiveModel {
                token_enc: Set(c.token_enc.clone()),
                refresh_token_enc: Set(blob(&c.refresh_token_enc)),
                token_expires_at: Set(c.token_expires_at),
                redirect_uri: Set(c.redirect_uri.clone()),
                ..Default::default()
            })
            .filter(git_connection::Column::Id.eq(e.id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Stores a refreshed OAuth token.
    pub async fn update_connection_tokens(&self, c: &GitConnection) -> Result<(), DbErr> {
        let res = git_connection::Entity::update_many()
            .set(git_connection::ActiveModel {
                token_enc: Set(c.token_enc.clone()),
                refresh_token_enc: Set(blob(&c.refresh_token_enc)),
                token_expires_at: Set(c.token_expires_at),
                ..Default::default()
            })
            .filter(git_connection::Column::Id.eq(c.id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "git connection", c.id)
    }

    /// Unlinks the sites and apps that use it (`ON DELETE SET NULL`).
    pub async fn delete_git_connection(&self, id: i64) -> Result<(), DbErr> {
        must_affect(git_connection::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "git connection", id)
    }

    /// The sites linked to any of the connections.
    pub async fn sites_using_connections(&self, ids: &[i64]) -> Result<Vec<Site>, DbErr> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = site::Entity::find()
            .filter(site::Column::GitConnectionId.is_in(ids.iter().copied()))
            .order_by_asc(site::Column::Id)
            .all(&self.db)
            .await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// The names of the apps linked to any of the connections (the apps table belongs to phase 4,
    /// so this reads two columns only).
    pub async fn app_names_using_connections(&self, ids: &[i64]) -> Result<Vec<String>, DbErr> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; ids.len()].join(",");
        let sql = format!("SELECT name FROM apps WHERE git_connection_id IN ({marks}) ORDER BY id");
        let rows = self.db.query_all_raw(Statement::from_sql_and_values(DbBackend::Sqlite, sql, ids.iter().map(|i| (*i).into()))).await?;
        rows.iter().map(|r| r.try_get_by_index(0)).collect()
    }

    // --- Builds ---

    /// Sets `id` and `created_at`.
    pub async fn create_build(&self, b: &mut Build) -> Result<(), DbErr> {
        b.created_at = GoTime::now();
        let a = build::ActiveModel {
            site_id: Set(b.site_id),
            status: Set(b.status.clone()),
            trigger: Set(b.trigger.clone()),
            branch: Set(b.branch.clone()),
            preview: Set(b.preview.clone()),
            commit_sha: Set(b.commit_sha.clone()),
            commit_message: Set(b.commit_message.clone()),
            deployment_id: Set(b.deployment_id),
            error: Set(b.error.clone()),
            created_at: Set(b.created_at),
            started_at: Set(b.started_at),
            finished_at: Set(b.finished_at),
            ..Default::default()
        };
        b.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    pub async fn get_build(&self, id: i64) -> Result<Option<Build>, DbErr> {
        Ok(build::Entity::find_by_id(id).one(&self.db).await?.map(Into::into))
    }

    /// The most recent builds of a site first.
    pub async fn list_builds(&self, site_id: i64, limit: u64) -> Result<Vec<Build>, DbErr> {
        let rows = build::Entity::find()
            .filter(build::Column::SiteId.eq(site_id))
            .order_by_desc(build::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn list_builds_by_status(&self, status: &str) -> Result<Vec<Build>, DbErr> {
        let rows = build::Entity::find().filter(build::Column::Status.eq(status)).order_by_asc(build::Column::Id).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Moves a build from queued to running. `false` if it was no longer queued (for example
    /// it was canceled while it waited).
    pub async fn mark_build_started(&self, id: i64) -> Result<bool, DbErr> {
        let res = build::Entity::update_many()
            .col_expr(build::Column::Status, Expr::value(BUILD_RUNNING))
            .col_expr(build::Column::StartedAt, Expr::value(GoTime::now().to_string()))
            .filter(build::Column::Id.eq(id))
            .filter(build::Column::Status.eq(BUILD_QUEUED))
            .exec(&self.db)
            .await?;
        Ok(res.rows_affected > 0)
    }

    /// Sets the final status. It only acts on unfinished builds, so a canceled build cannot
    /// come back to life as a successful one; `false` if it did not act.
    pub async fn finish_build(&self, id: i64, status: &str, error: &str, deployment_id: Option<i64>) -> Result<bool, DbErr> {
        let res = build::Entity::update_many()
            .col_expr(build::Column::Status, Expr::value(status))
            .col_expr(build::Column::Error, Expr::value(error))
            .col_expr(build::Column::DeploymentId, Expr::value(deployment_id))
            .col_expr(build::Column::FinishedAt, Expr::value(GoTime::now().to_string()))
            .filter(build::Column::Id.eq(id))
            .filter(build::Column::Status.is_in([BUILD_QUEUED, BUILD_RUNNING]))
            .exec(&self.db)
            .await?;
        Ok(res.rows_affected > 0)
    }

    /// Cancels the queued builds of the same site and the same preview (or production) that are
    /// older than `keep_id` (Go also cancels newer ones): when several pushes arrive in a row, only the last is worth
    /// building. Returns every id it looked at, like Go.
    pub async fn supersede_queued(&self, site_id: i64, keep_id: i64) -> Result<Vec<i64>, DbErr> {
        let keep = self.get_build(keep_id).await?.ok_or_else(|| DbErr::RecordNotFound(format!("build {keep_id}")))?;
        let ids: Vec<i64> = build::Entity::find()
            .filter(build::Column::SiteId.eq(site_id))
            .filter(build::Column::Status.eq(BUILD_QUEUED))
            .filter(build::Column::Id.lt(keep_id))
            .filter(build::Column::Preview.eq(keep.preview))
            .all(&self.db)
            .await?
            .into_iter()
            .map(|b| b.id)
            .collect();
        for id in &ids {
            self.finish_build(*id, BUILD_CANCELED, "superseded by a more recent commit", None).await?;
        }
        Ok(ids)
    }

    /// Stores the commit that is going to be built (a manual build only knows it at start).
    pub async fn set_build_commit(&self, id: i64, sha: &str, message: &str) -> Result<(), DbErr> {
        let res = build::Entity::update_many()
            .col_expr(build::Column::CommitSha, Expr::value(sha))
            .col_expr(build::Column::CommitMessage, Expr::value(message))
            .filter(build::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "build", id)
    }

    // --- GitHub Apps ---

    pub async fn list_github_apps(&self) -> Result<Vec<GitHubApp>, DbErr> {
        let rows = github_app::Entity::find().order_by_asc(github_app::Column::Id).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn get_github_app(&self, id: i64) -> Result<Option<GitHubApp>, DbErr> {
        Ok(github_app::Entity::find_by_id(id).one(&self.db).await?.map(Into::into))
    }

    /// Looks the app up by the ID GitHub assigned to it.
    pub async fn github_app_by_app_id(&self, app_id: i64) -> Result<Option<GitHubApp>, DbErr> {
        Ok(github_app::Entity::find().filter(github_app::Column::AppId.eq(app_id)).one(&self.db).await?.map(Into::into))
    }

    /// Sets `id` and `created_at`.
    pub async fn create_github_app(&self, a: &mut GitHubApp) -> Result<(), DbErr> {
        a.created_at = GoTime::now();
        let m = github_app::ActiveModel {
            web_url: Set(a.web_url.clone()),
            api_url: Set(a.api_url.clone()),
            app_id: Set(a.app_id),
            slug: Set(a.slug.clone()),
            name: Set(a.name.clone()),
            owner: Set(a.owner.clone()),
            html_url: Set(a.html_url.clone()),
            client_id: Set(a.client_id.clone()),
            client_secret_enc: Set(a.client_secret_enc.clone()),
            webhook_secret_enc: Set(blob(&a.webhook_secret_enc)),
            private_key_enc: Set(a.private_key_enc.clone()),
            webhook_active: Set(a.webhook_active),
            created_at: Set(a.created_at),
            ..Default::default()
        };
        a.id = m.insert(&self.db).await?.id;
        Ok(())
    }

    pub async fn update_github_app_webhook(&self, a: &GitHubApp) -> Result<(), DbErr> {
        let res = github_app::Entity::update_many()
            .set(github_app::ActiveModel {
                webhook_secret_enc: Set(blob(&a.webhook_secret_enc)),
                webhook_active: Set(a.webhook_active),
                ..Default::default()
            })
            .filter(github_app::Column::Id.eq(a.id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "GitHub app", a.id)
    }

    pub async fn delete_github_app(&self, id: i64) -> Result<(), DbErr> {
        must_affect(github_app::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "GitHub app", id)
    }

    // --- GitLab apps ---

    pub async fn list_gitlab_apps(&self) -> Result<Vec<GitLabApp>, DbErr> {
        let rows = gitlab_app::Entity::find().order_by_asc(gitlab_app::Column::Id).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn get_gitlab_app(&self, id: i64) -> Result<Option<GitLabApp>, DbErr> {
        Ok(gitlab_app::Entity::find_by_id(id).one(&self.db).await?.map(Into::into))
    }

    /// Creates the app or, if one already exists for that instance, replaces its credentials;
    /// `id` is the surviving row's.
    pub async fn save_gitlab_app(&self, a: &mut GitLabApp) -> Result<(), DbErr> {
        a.created_at = GoTime::now();
        gitlab_app::Entity::insert(gitlab_app::ActiveModel {
            web_url: Set(a.web_url.clone()),
            client_id: Set(a.client_id.clone()),
            client_secret_enc: Set(a.client_secret_enc.clone()),
            created_at: Set(a.created_at),
            ..Default::default()
        })
        .on_conflict(
            OnConflict::column(gitlab_app::Column::WebUrl)
                .update_columns([gitlab_app::Column::ClientId, gitlab_app::Column::ClientSecretEnc])
                .to_owned(),
        )
        .exec(&self.db)
        .await?;
        let row = gitlab_app::Entity::find().filter(gitlab_app::Column::WebUrl.eq(a.web_url.as_str())).one(&self.db).await?;
        a.id = row.ok_or_else(|| DbErr::RecordNotFound(format!("GitLab app {}", a.web_url)))?.id;
        Ok(())
    }

    pub async fn delete_gitlab_app(&self, id: i64) -> Result<(), DbErr> {
        must_affect(gitlab_app::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "GitLab app", id)
    }
}
