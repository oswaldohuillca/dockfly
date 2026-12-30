//! Rule: every time column uses `go_time::GoTime`, never `DateTimeUtc`, so the database
//! keeps the text format the Go server writes.
pub mod entities;
pub mod go_time;
pub mod migrate;
mod app_jobs;
mod apps;
mod db_backups;
mod git;
mod notifications;
mod proxy;
mod servers;
mod sites;
mod traffic;
mod users;

use std::path::Path;

use anyhow::{Context, Result};
use sea_orm::DatabaseConnection;
use sea_orm::SqlxSqliteConnector;
use sea_orm::sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

pub use users::recovery_codes;
pub use entities::{
    access_list, api_token, app, app_deployment, app_job, build, certificate, db_backup, db_backup_policy, deployment, dns_provider, git_connection, github_app, gitlab_app, notification_channel,
    proxy_host, redirect_host, server, setting, site, stream, traffic_minute, user,
};
pub use app_jobs::*;
pub use apps::*;
pub use db_backups::*;
pub use git::*;
pub use notifications::*;
pub use proxy::*;
pub use servers::*;
pub use sites::*;
pub use traffic::*;

pub struct Store {
    db: DatabaseConnection,
}

impl Store {
    /// Opens (creating it if needed) the SQLite database and applies the
    /// pending migrations, like the Go server does.
    pub async fn open(path: &Path) -> Result<Store> {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5))
            .foreign_keys(true);
        // One connection: SQLite has a single writer.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .with_context(|| format!("opening database {}", path.display()))?;
        let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
        migrate::run(&db, &migrate::embedded()).await?;
        Ok(Store { db })
    }

    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }
}
