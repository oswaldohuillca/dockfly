//! An app's scheduled tasks (Go's `store/app_jobs.go`).

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};

use super::go_time::GoTime;
use super::users::must_affect;
use super::{Store, app_job};

/// A command that runs inside the app's container whenever its cron expression comes due.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppJob {
    pub id: i64,
    pub app_id: i64,
    pub command: String,
    pub schedule: String,
    pub enabled: bool,
    pub last_run_at: Option<GoTime>,
    /// `None` = it has not finished yet (or never ran); -1 = it never got to run.
    pub last_exit_code: Option<i64>,
    pub last_output: String,
    pub created_at: GoTime,
}

impl From<app_job::Model> for AppJob {
    fn from(m: app_job::Model) -> Self {
        AppJob {
            id: m.id,
            app_id: m.app_id,
            command: m.command,
            schedule: m.schedule,
            enabled: m.enabled,
            last_run_at: m.last_run_at,
            last_exit_code: m.last_exit_code,
            last_output: m.last_output,
            created_at: m.created_at,
        }
    }
}

impl Store {
    pub async fn list_app_jobs(&self, app_id: i64) -> Result<Vec<AppJob>, DbErr> {
        let rows = app_job::Entity::find().filter(app_job::Column::AppId.eq(app_id)).order_by_asc(app_job::Column::Id).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn enabled_app_jobs(&self) -> Result<Vec<AppJob>, DbErr> {
        let rows = app_job::Entity::find().filter(app_job::Column::Enabled.eq(true)).order_by_asc(app_job::Column::Id).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn get_app_job(&self, id: i64) -> Result<Option<AppJob>, DbErr> {
        Ok(app_job::Entity::find_by_id(id).one(&self.db).await?.map(Into::into))
    }

    /// Sets `id` and `created_at`.
    pub async fn create_app_job(&self, j: &mut AppJob) -> Result<(), DbErr> {
        j.created_at = GoTime::now();
        let m = app_job::ActiveModel {
            app_id: Set(j.app_id),
            command: Set(j.command.clone()),
            schedule: Set(j.schedule.clone()),
            enabled: Set(j.enabled),
            last_run_at: Set(j.last_run_at),
            last_exit_code: Set(j.last_exit_code),
            last_output: Set(j.last_output.clone()),
            created_at: Set(j.created_at),
            ..Default::default()
        };
        j.id = m.insert(&self.db).await?.id;
        Ok(())
    }

    /// Saves what the form edits, not the result of the last run.
    pub async fn update_app_job(&self, j: &AppJob) -> Result<(), DbErr> {
        let res = app_job::Entity::update_many()
            .col_expr(app_job::Column::Command, Expr::value(j.command.as_str()))
            .col_expr(app_job::Column::Schedule, Expr::value(j.schedule.as_str()))
            .col_expr(app_job::Column::Enabled, Expr::value(j.enabled))
            .filter(app_job::Column::Id.eq(j.id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "app job", j.id)
    }

    pub async fn delete_app_job(&self, id: i64) -> Result<(), DbErr> {
        must_affect(app_job::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "app job", id)
    }

    /// Records the start of a run: no exit code = still running.
    pub async fn start_app_job(&self, id: i64, at: GoTime) -> Result<(), DbErr> {
        app_job::Entity::update_many()
            .col_expr(app_job::Column::LastRunAt, Expr::value(at.to_string()))
            .col_expr(app_job::Column::LastExitCode, Expr::value(Option::<i64>::None))
            .filter(app_job::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    pub async fn finish_app_job(&self, id: i64, exit_code: i64, output: &str) -> Result<(), DbErr> {
        app_job::Entity::update_many()
            .col_expr(app_job::Column::LastExitCode, Expr::value(exit_code))
            .col_expr(app_job::Column::LastOutput, Expr::value(output))
            .filter(app_job::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}
