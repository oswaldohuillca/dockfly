//! Apps and their deployments (Go's `store/apps.go`). JSON text columns hold Go's compact
//! `json.Marshal` output; `null` reads as an empty list.

use std::collections::HashMap;
use std::fmt;

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize, Serializer};

use super::go_time::GoTime;
use super::sites::{blob, dec, enc};
use super::users::must_affect;
use super::{Store, app, app_deployment};

pub const APP_SOURCE_IMAGE: &str = "image";
/// The repository's Dockerfile.
pub const APP_SOURCE_GIT: &str = "git";
/// The repository's docker-compose.yml.
pub const APP_SOURCE_COMPOSE: &str = "compose";

/// Statuses of an app deployment.
pub const DEPLOY_QUEUED: &str = "queued";
/// Building or starting up.
pub const DEPLOY_RUNNING: &str = "running";
/// The one serving right now.
pub const DEPLOY_LIVE: &str = "live";
/// Was live and another one took over.
pub const DEPLOY_REPLACED: &str = "replaced";
pub const DEPLOY_FAILED: &str = "failed";
pub const DEPLOY_CANCELED: &str = "canceled";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppVolume {
    /// Identifier within the app (e.g. `data`).
    pub name: String,
    /// Path inside the container.
    pub path: String,
}

/// Serializes a float like Go: an integral value has no `.0`.
pub fn go_float<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.fract() == 0.0 && v.abs() < 1e15 { s.serialize_i64(*v as i64) } else { s.serialize_f64(*v) }
}

/// An app. `env_enc` (the sealed environment) and `webhook_secret` never serialize or print.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct App {
    pub id: i64,
    pub name: String,
    pub source: String,
    pub image: String,
    pub git_connection_id: Option<i64>,
    pub repo: String,
    pub branch: String,
    pub root_dir: String,
    pub dockerfile: String,
    pub compose_file: String,
    /// The service that receives the web traffic.
    pub compose_service: String,
    pub webhook_id: String,
    #[serde(skip)]
    pub webhook_secret: String,
    pub port: i64,
    pub domains: Vec<String>,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    #[serde(skip)]
    pub env_enc: Vec<u8>,
    pub volumes: Vec<AppVolume>,
    pub command: String,
    pub memory_mb: i64,
    #[serde(serialize_with = "go_float")]
    pub cpus: f64,
    pub health_path: String,
    pub access_list_id: Option<i64>,
    pub stopped: bool,
    /// The remote server it runs on (`None` = the panel's own). It never changes after creation.
    pub server_id: Option<i64>,
    pub current_deployment_id: Option<i64>,
    pub created_at: GoTime,
    pub updated_at: GoTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<AppDeployment>,
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App").field("id", &self.id).field("name", &self.name).field("source", &self.source).finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppDeployment {
    pub id: i64,
    pub app_id: i64,
    pub status: String,
    pub trigger: String,
    pub image: String,
    pub container: String,
    pub commit_sha: String,
    pub commit_message: String,
    pub error: String,
    pub created_at: GoTime,
    pub started_at: Option<GoTime>,
    pub finished_at: Option<GoTime>,
}

impl AppDeployment {
    /// Whether the deployment will no longer change (other than going from live to replaced).
    pub fn finished(&self) -> bool {
        self.status != DEPLOY_QUEUED && self.status != DEPLOY_RUNNING
    }
}

/// Why `go_live` failed.
#[derive(Debug)]
pub enum GoLiveError {
    /// The deployment was not running any more (it was canceled meanwhile).
    NotRunning,
    Db(DbErr),
}

impl fmt::Display for GoLiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GoLiveError::NotRunning => f.write_str("the deployment was no longer running (was it canceled?)"),
            GoLiveError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for GoLiveError {}

impl From<DbErr> for GoLiveError {
    fn from(e: DbErr) -> Self {
        GoLiveError::Db(e)
    }
}

impl TryFrom<app::Model> for App {
    type Error = DbErr;
    fn try_from(m: app::Model) -> Result<Self, DbErr> {
        Ok(App {
            id: m.id,
            name: m.name,
            source: m.source,
            image: m.image,
            git_connection_id: m.git_connection_id,
            repo: m.repo,
            branch: m.branch,
            root_dir: m.root_dir,
            dockerfile: m.dockerfile,
            compose_file: m.compose_file,
            compose_service: m.compose_service,
            webhook_id: m.webhook_id,
            webhook_secret: m.webhook_secret,
            port: m.port,
            domains: dec(&m.domains)?,
            ssl: m.ssl,
            force_https: m.force_https,
            hsts: m.hsts,
            env_enc: m.env_enc.unwrap_or_default(),
            volumes: dec(&m.volumes)?,
            command: m.command,
            memory_mb: m.memory_mb,
            cpus: m.cpus,
            health_path: m.health_path,
            access_list_id: m.access_list_id,
            stopped: m.stopped,
            server_id: m.server_id,
            current_deployment_id: m.current_deployment_id,
            created_at: m.created_at,
            updated_at: m.updated_at,
            current: None,
        })
    }
}

impl From<app_deployment::Model> for AppDeployment {
    fn from(m: app_deployment::Model) -> Self {
        AppDeployment {
            id: m.id,
            app_id: m.app_id,
            status: m.status,
            trigger: m.trigger,
            image: m.image,
            container: m.container,
            commit_sha: m.commit_sha,
            commit_message: m.commit_message,
            error: m.error,
            created_at: m.created_at,
            started_at: m.started_at,
            finished_at: m.finished_at,
        }
    }
}

/// The columns the form edits: everything but the deployment state (`created_at`,
/// `current_deployment_id`, `stopped`, the webhook and `server_id`).
fn form_active(a: &App) -> app::ActiveModel {
    app::ActiveModel {
        name: Set(a.name.clone()),
        source: Set(a.source.clone()),
        image: Set(a.image.clone()),
        git_connection_id: Set(a.git_connection_id),
        repo: Set(a.repo.clone()),
        branch: Set(a.branch.clone()),
        root_dir: Set(a.root_dir.clone()),
        dockerfile: Set(a.dockerfile.clone()),
        compose_file: Set(a.compose_file.clone()),
        compose_service: Set(a.compose_service.clone()),
        port: Set(a.port),
        domains: Set(enc(&a.domains)),
        ssl: Set(a.ssl),
        force_https: Set(a.force_https),
        hsts: Set(a.hsts),
        env_enc: Set(blob(&a.env_enc)),
        volumes: Set(enc(&a.volumes)),
        command: Set(a.command.clone()),
        memory_mb: Set(a.memory_mb),
        cpus: Set(a.cpus),
        health_path: Set(a.health_path.clone()),
        access_list_id: Set(a.access_list_id),
        ..Default::default()
    }
}

impl Store {
    /// Attaches `current` to each app that has a current deployment.
    async fn with_current(&self, rows: Vec<app::Model>) -> Result<Vec<App>, DbErr> {
        let ids: Vec<i64> = rows.iter().filter_map(|r| r.current_deployment_id).collect();
        let mut deps: HashMap<i64, AppDeployment> = if ids.is_empty() {
            HashMap::new()
        } else {
            let rows = app_deployment::Entity::find().filter(app_deployment::Column::Id.is_in(ids)).all(&self.db).await?;
            rows.into_iter().map(|d| (d.id, d.into())).collect()
        };
        rows.into_iter()
            .map(|r| {
                let dep = r.current_deployment_id.and_then(|i| deps.remove(&i));
                let mut a = App::try_from(r)?;
                a.current = dep;
                Ok(a)
            })
            .collect()
    }

    pub async fn list_apps(&self) -> Result<Vec<App>, DbErr> {
        let rows = app::Entity::find().order_by_asc(app::Column::Id).all(&self.db).await?;
        self.with_current(rows).await
    }

    pub async fn get_app(&self, id: i64) -> Result<Option<App>, DbErr> {
        let rows = app::Entity::find_by_id(id).all(&self.db).await?;
        Ok(self.with_current(rows).await?.pop())
    }

    /// Sets `id`, `created_at` and `updated_at`. A name already taken fails with the database's
    /// unique-constraint error. The current deployment starts empty.
    pub async fn create_app(&self, a: &mut App) -> Result<(), DbErr> {
        a.created_at = GoTime::now();
        a.updated_at = a.created_at;
        let mut m = form_active(a);
        m.webhook_id = Set(a.webhook_id.clone());
        m.webhook_secret = Set(a.webhook_secret.clone());
        m.stopped = Set(a.stopped);
        m.server_id = Set(a.server_id);
        m.created_at = Set(a.created_at);
        m.updated_at = Set(a.updated_at);
        a.id = m.insert(&self.db).await?.id;
        Ok(())
    }

    /// Saves the form's configuration without touching the deployment state (current
    /// container, stopped flag, webhook, server).
    pub async fn update_app(&self, a: &App) -> Result<(), DbErr> {
        let mut m = form_active(a);
        m.updated_at = Set(GoTime::now());
        let res = app::Entity::update_many().set(m).filter(app::Column::Id.eq(a.id)).exec(&self.db).await?;
        must_affect(res.rows_affected, "app", a.id)
    }

    pub async fn set_app_webhook(&self, id: i64, hook_id: &str, secret: &str) -> Result<(), DbErr> {
        let res = app::Entity::update_many()
            .col_expr(app::Column::WebhookId, Expr::value(hook_id))
            .col_expr(app::Column::WebhookSecret, Expr::value(secret))
            .filter(app::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "app", id)
    }

    pub async fn set_app_stopped(&self, id: i64, stopped: bool) -> Result<(), DbErr> {
        let res = app::Entity::update_many()
            .col_expr(app::Column::Stopped, Expr::value(stopped))
            .filter(app::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "app", id)
    }

    pub async fn delete_app(&self, id: i64) -> Result<(), DbErr> {
        must_affect(app::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "app", id)
    }

    /// Whether a remote server with that id exists (the `servers` table belongs to phase 6).
    pub async fn server_exists(&self, id: i64) -> Result<bool, DbErr> {
        let st = Statement::from_sql_and_values(DbBackend::Sqlite, "SELECT 1 FROM servers WHERE id = ?", [id.into()]);
        Ok(self.db.query_one_raw(st).await?.is_some())
    }

    // --- Deployments ---

    /// Sets `id` and `created_at`.
    pub async fn create_app_deployment(&self, d: &mut AppDeployment) -> Result<(), DbErr> {
        d.created_at = GoTime::now();
        let m = app_deployment::ActiveModel {
            app_id: Set(d.app_id),
            status: Set(d.status.clone()),
            trigger: Set(d.trigger.clone()),
            image: Set(d.image.clone()),
            container: Set(d.container.clone()),
            commit_sha: Set(d.commit_sha.clone()),
            commit_message: Set(d.commit_message.clone()),
            error: Set(d.error.clone()),
            created_at: Set(d.created_at),
            started_at: Set(d.started_at),
            finished_at: Set(d.finished_at),
            ..Default::default()
        };
        d.id = m.insert(&self.db).await?.id;
        Ok(())
    }

    pub async fn get_app_deployment(&self, id: i64) -> Result<Option<AppDeployment>, DbErr> {
        Ok(app_deployment::Entity::find_by_id(id).one(&self.db).await?.map(Into::into))
    }

    /// An app's deployments, newest first.
    pub async fn list_app_deployments(&self, app_id: i64, limit: u64) -> Result<Vec<AppDeployment>, DbErr> {
        let rows = app_deployment::Entity::find()
            .filter(app_deployment::Column::AppId.eq(app_id))
            .order_by_desc(app_deployment::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn list_app_deployments_by_status(&self, status: &str) -> Result<Vec<AppDeployment>, DbErr> {
        let rows = app_deployment::Entity::find()
            .filter(app_deployment::Column::Status.eq(status))
            .order_by_asc(app_deployment::Column::Id)
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Moves a deployment from queued to running. `false` if it was no longer queued (for
    /// example it was canceled while it waited).
    pub async fn start_app_deployment(&self, id: i64) -> Result<bool, DbErr> {
        let res = app_deployment::Entity::update_many()
            .col_expr(app_deployment::Column::Status, Expr::value(DEPLOY_RUNNING))
            .col_expr(app_deployment::Column::StartedAt, Expr::value(GoTime::now().to_string()))
            .filter(app_deployment::Column::Id.eq(id))
            .filter(app_deployment::Column::Status.eq(DEPLOY_QUEUED))
            .exec(&self.db)
            .await?;
        Ok(res.rows_affected > 0)
    }

    /// Saves the data that becomes known as the deploy runs (image, container, commit).
    pub async fn update_app_deployment(&self, d: &AppDeployment) -> Result<(), DbErr> {
        app_deployment::Entity::update_many()
            .col_expr(app_deployment::Column::Image, Expr::value(d.image.as_str()))
            .col_expr(app_deployment::Column::Container, Expr::value(d.container.as_str()))
            .col_expr(app_deployment::Column::CommitSha, Expr::value(d.commit_sha.as_str()))
            .col_expr(app_deployment::Column::CommitMessage, Expr::value(d.commit_message.as_str()))
            .filter(app_deployment::Column::Id.eq(d.id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Sets the result of a queued or running deployment; `false` if it was already finished.
    pub async fn finish_app_deployment(&self, id: i64, status: &str, error: &str) -> Result<bool, DbErr> {
        let res = app_deployment::Entity::update_many()
            .col_expr(app_deployment::Column::Status, Expr::value(status))
            .col_expr(app_deployment::Column::Error, Expr::value(error))
            .col_expr(app_deployment::Column::FinishedAt, Expr::value(GoTime::now().to_string()))
            .filter(app_deployment::Column::Id.eq(id))
            .filter(app_deployment::Column::Status.is_in([DEPLOY_QUEUED, DEPLOY_RUNNING]))
            .exec(&self.db)
            .await?;
        Ok(res.rows_affected > 0)
    }

    /// Marks a deployment as its app's live one and the previous one as replaced, in a single
    /// transaction.
    pub async fn go_live(&self, app_id: i64, deployment_id: i64) -> Result<(), GoLiveError> {
        let tx = self.db.begin().await?;
        app_deployment::Entity::update_many()
            .col_expr(app_deployment::Column::Status, Expr::value(DEPLOY_REPLACED))
            .filter(app_deployment::Column::AppId.eq(app_id))
            .filter(app_deployment::Column::Status.eq(DEPLOY_LIVE))
            .filter(app_deployment::Column::Id.ne(deployment_id))
            .exec(&tx)
            .await?;
        let res = app_deployment::Entity::update_many()
            .col_expr(app_deployment::Column::Status, Expr::value(DEPLOY_LIVE))
            .col_expr(app_deployment::Column::Error, Expr::value(""))
            .col_expr(app_deployment::Column::FinishedAt, Expr::value(GoTime::now().to_string()))
            .filter(app_deployment::Column::Id.eq(deployment_id))
            .filter(app_deployment::Column::Status.eq(DEPLOY_RUNNING))
            .exec(&tx)
            .await?;
        if res.rows_affected == 0 {
            return Err(GoLiveError::NotRunning); // dropping the transaction rolls it back
        }
        app::Entity::update_many()
            .col_expr(app::Column::CurrentDeploymentId, Expr::value(deployment_id))
            .col_expr(app::Column::Stopped, Expr::value(false))
            .col_expr(app::Column::UpdatedAt, Expr::value(GoTime::now().to_string()))
            .filter(app::Column::Id.eq(app_id))
            .exec(&tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Cancels an app's queued deployments, except `keep_id`.
    pub async fn supersede_queued_app(&self, app_id: i64, keep_id: i64) -> Result<(), DbErr> {
        app_deployment::Entity::update_many()
            .col_expr(app_deployment::Column::Status, Expr::value(DEPLOY_CANCELED))
            .col_expr(app_deployment::Column::Error, Expr::value("superseded by a more recent deployment"))
            .col_expr(app_deployment::Column::FinishedAt, Expr::value(GoTime::now().to_string()))
            .filter(app_deployment::Column::AppId.eq(app_id))
            .filter(app_deployment::Column::Status.eq(DEPLOY_QUEUED))
            .filter(app_deployment::Column::Id.ne(keep_id))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}
