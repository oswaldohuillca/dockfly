//! Database backups of the apps and their policies (Go's `store/db_backups.go`).

use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set};
use serde::{Deserialize, Serialize};

use super::go_time::GoTime;
use super::users::must_affect;
use super::{Store, db_backup, db_backup_policy};

/// Statuses of a database backup.
pub const DB_BACKUP_RUNNING: &str = "running";
pub const DB_BACKUP_SUCCESS: &str = "success";
pub const DB_BACKUP_FAILED: &str = "failed";

/// How often a database is backed up and how many backups are kept.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DBBackupPolicy {
    pub app_id: i64,
    pub enabled: bool,
    pub interval_hours: i64,
    pub keep: i64,
    pub updated_at: GoTime,
}

impl DBBackupPolicy {
    /// The policy of an app that does not have one yet.
    pub fn default_for(app_id: i64) -> Self {
        DBBackupPolicy { app_id, enabled: false, interval_hours: 24, keep: 7, updated_at: GoTime::default() }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DBBackup {
    pub id: i64,
    pub app_id: i64,
    pub status: String,
    pub trigger: String,
    pub engine: String,
    pub location: String,
    pub object_key: String,
    pub size: i64,
    pub error: String,
    pub created_at: GoTime,
    pub finished_at: Option<GoTime>,
}

impl From<db_backup::Model> for DBBackup {
    fn from(m: db_backup::Model) -> Self {
        DBBackup {
            id: m.id,
            app_id: m.app_id,
            status: m.status,
            trigger: m.trigger,
            engine: m.engine,
            location: m.location,
            object_key: m.object_key,
            size: m.size,
            error: m.error,
            created_at: m.created_at,
            finished_at: m.finished_at,
        }
    }
}

impl From<db_backup_policy::Model> for DBBackupPolicy {
    fn from(m: db_backup_policy::Model) -> Self {
        DBBackupPolicy { app_id: m.app_id, enabled: m.enabled, interval_hours: m.interval_hours, keep: m.keep, updated_at: m.updated_at }
    }
}

impl Store {
    /// The app's policy, or the default one (24 h, 7 kept, disabled) if it has none.
    pub async fn get_db_backup_policy(&self, app_id: i64) -> Result<DBBackupPolicy, DbErr> {
        Ok(db_backup_policy::Entity::find_by_id(app_id).one(&self.db).await?.map_or_else(|| DBBackupPolicy::default_for(app_id), Into::into))
    }

    /// Inserts or overwrites the app's policy and sets `updated_at`.
    pub async fn save_db_backup_policy(&self, p: &mut DBBackupPolicy) -> Result<(), DbErr> {
        p.updated_at = GoTime::now();
        db_backup_policy::Entity::insert(db_backup_policy::ActiveModel {
            app_id: Set(p.app_id),
            enabled: Set(p.enabled),
            interval_hours: Set(p.interval_hours),
            keep: Set(p.keep),
            updated_at: Set(p.updated_at),
        })
        .on_conflict(
            OnConflict::column(db_backup_policy::Column::AppId)
                .update_columns([
                    db_backup_policy::Column::Enabled,
                    db_backup_policy::Column::IntervalHours,
                    db_backup_policy::Column::Keep,
                    db_backup_policy::Column::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec(&self.db)
        .await?;
        Ok(())
    }

    /// The policies that are turned on.
    pub async fn enabled_db_backup_policies(&self) -> Result<Vec<DBBackupPolicy>, DbErr> {
        let rows = db_backup_policy::Entity::find().filter(db_backup_policy::Column::Enabled.eq(true)).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Sets `id` and `created_at`.
    pub async fn create_db_backup(&self, b: &mut DBBackup) -> Result<(), DbErr> {
        b.created_at = GoTime::now();
        let m = db_backup::ActiveModel {
            app_id: Set(b.app_id),
            status: Set(b.status.clone()),
            trigger: Set(b.trigger.clone()),
            engine: Set(b.engine.clone()),
            location: Set(b.location.clone()),
            object_key: Set(b.object_key.clone()),
            size: Set(b.size),
            error: Set(b.error.clone()),
            created_at: Set(b.created_at),
            finished_at: Set(b.finished_at),
            ..Default::default()
        };
        b.id = m.insert(&self.db).await?.id;
        Ok(())
    }

    /// Stores the result of a backup and sets `finished_at`.
    pub async fn finish_db_backup(&self, b: &mut DBBackup) -> Result<(), DbErr> {
        let at = GoTime::now();
        b.finished_at = Some(at);
        db_backup::Entity::update_many()
            .col_expr(db_backup::Column::Status, Expr::value(b.status.as_str()))
            .col_expr(db_backup::Column::Location, Expr::value(b.location.as_str()))
            .col_expr(db_backup::Column::ObjectKey, Expr::value(b.object_key.as_str()))
            .col_expr(db_backup::Column::Size, Expr::value(b.size))
            .col_expr(db_backup::Column::Error, Expr::value(b.error.as_str()))
            .col_expr(db_backup::Column::FinishedAt, Expr::value(at.to_string()))
            .filter(db_backup::Column::Id.eq(b.id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// The app's last 200 backups, newest first.
    pub async fn list_db_backups(&self, app_id: i64) -> Result<Vec<DBBackup>, DbErr> {
        let rows = db_backup::Entity::find()
            .filter(db_backup::Column::AppId.eq(app_id))
            .order_by_desc(db_backup::Column::Id)
            .limit(200)
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn get_db_backup(&self, app_id: i64, id: i64) -> Result<Option<DBBackup>, DbErr> {
        let q = db_backup::Entity::find_by_id(id).filter(db_backup::Column::AppId.eq(app_id));
        Ok(q.one(&self.db).await?.map(Into::into))
    }

    pub async fn delete_db_backup(&self, id: i64) -> Result<(), DbErr> {
        must_affect(db_backup::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "backup", id)
    }

    /// The app's latest backup.
    pub async fn last_db_backup(&self, app_id: i64) -> Result<Option<DBBackup>, DbErr> {
        let q = db_backup::Entity::find().filter(db_backup::Column::AppId.eq(app_id)).order_by_desc(db_backup::Column::Id);
        Ok(q.one(&self.db).await?.map(Into::into))
    }

    /// Marks as failed the backups that were left half-done (Dockfly restarted while they ran).
    pub async fn fail_running_db_backups(&self) -> Result<(), DbErr> {
        db_backup::Entity::update_many()
            .col_expr(db_backup::Column::Status, Expr::value(DB_BACKUP_FAILED))
            .col_expr(db_backup::Column::Error, Expr::value("interrupted: Dockfly restarted"))
            .col_expr(db_backup::Column::FinishedAt, Expr::value(GoTime::now().to_string()))
            .filter(db_backup::Column::Status.eq(DB_BACKUP_RUNNING))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}
