//! Migration runner compatible with the Go one (bun's migrator): same
//! `schema_migrations` / `schema_migration_locks` tables and row format, so a
//! database can be opened by either server.

use anyhow::{Context, Result, bail};
use include_dir::{Dir, include_dir};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, TransactionTrait};

static FILES: Dir = include_dir!("$CARGO_MANIFEST_DIR/../internal/store/migrations");

const LOCK_NAME: &str = "schema_migrations";

pub struct Migration {
    /// The 14-digit prefix of the file name.
    pub name: String,
    pub sql: String,
}

/// The `*.up.sql` files of `internal/store/migrations`, sorted by name.
pub fn embedded() -> Vec<Migration> {
    let mut ms: Vec<Migration> = FILES
        .files()
        .filter_map(|f| {
            let file = f.path().file_name()?.to_str()?;
            file.ends_with(".up.sql").then_some(())?;
            Some(Migration {
                name: file.split('_').next()?.to_string(),
                sql: f.contents_utf8()?.to_string(),
            })
        })
        .collect();
    ms.sort_by(|a, b| a.name.cmp(&b.name));
    ms
}

/// Splits a file into statements like bun: `--bun:split` lines separate
/// them and blank lines are dropped.
fn statements(sql: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in sql.lines() {
        if let Some(d) = line.strip_prefix("--bun:") {
            if d != "split" {
                bail!("bun: unknown directive: {d:?}");
            }
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else if !line.trim().is_empty() {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

async fn exec(db: &impl ConnectionTrait, sql: &str) -> Result<()> {
    db.execute_unprepared(sql).await?;
    Ok(())
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> Result<i64> {
    let row = db
        .query_one_raw(Statement::from_string(DbBackend::Sqlite, sql))
        .await?
        .context("query returned no row")?;
    Ok(row.try_get_by_index(0)?)
}

async fn mark_applied(db: &impl ConnectionTrait, name: &str, group_id: i64) -> Result<()> {
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO schema_migrations (name, group_id) VALUES (?, ?)",
        [name.into(), group_id.into()],
    ))
    .await?;
    Ok(())
}

/// Applies the migrations that are not yet recorded in `schema_migrations`.
pub async fn run(db: &DatabaseConnection, migrations: &[Migration]) -> Result<()> {
    exec(
        db,
        r#"CREATE TABLE IF NOT EXISTS schema_migrations ("id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, "name" VARCHAR, "group_id" INTEGER, "migrated_at" TIMESTAMP NOT NULL DEFAULT current_timestamp)"#,
    )
    .await?;
    exec(
        db,
        r#"CREATE TABLE IF NOT EXISTS schema_migration_locks ("id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, "table_name" VARCHAR, UNIQUE ("table_name"))"#,
    )
    .await?;

    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO schema_migration_locks (table_name) VALUES (?)",
        [LOCK_NAME.into()],
    ))
    .await
    .context("migrations table is already locked")?;
    let result = apply(db, migrations).await;
    let unlock = exec(db, &format!("DELETE FROM schema_migration_locks WHERE table_name = '{LOCK_NAME}'")).await;
    result?;
    unlock
}

async fn apply(db: &DatabaseConnection, migrations: &[Migration]) -> Result<()> {
    adopt_legacy(db, migrations).await.context("adopting the older database")?;

    let applied: Vec<String> = db
        .query_all_raw(Statement::from_string(DbBackend::Sqlite, "SELECT name FROM schema_migrations"))
        .await?
        .iter()
        .map(|r| r.try_get_by_index::<String>(0))
        .collect::<Result<_, _>>()?;
    let group_id = scalar(db, "SELECT COALESCE(MAX(group_id), 0) FROM schema_migrations").await? + 1;

    for m in migrations.iter().filter(|m| !applied.contains(&m.name)) {
        // A migration that fails is rolled back and not recorded, so the
        // next start retries it.
        let tx = db.begin().await?;
        for stmt in statements(&m.sql).with_context(|| m.name.clone())? {
            if let Err(e) = exec(&tx, &stmt).await {
                bail!("{}: up: {e}", m.name);
            }
        }
        mark_applied(&tx, &m.name, group_id).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Databases created before bun kept the schema version in
/// `PRAGMA user_version`; their tables exist, so the initial migration is
/// recorded instead of run.
async fn adopt_legacy(db: &DatabaseConnection, migrations: &[Migration]) -> Result<()> {
    if scalar(db, "PRAGMA user_version").await? == 0
        || scalar(db, "SELECT COUNT(*) FROM schema_migrations").await? > 0
    {
        return Ok(());
    }
    // The earliest versions did not have the preserve_host column.
    if scalar(db, "SELECT COUNT(*) > 0 FROM pragma_table_info('proxy_hosts') WHERE name = 'preserve_host'").await? == 0 {
        exec(db, "ALTER TABLE proxy_hosts ADD COLUMN preserve_host BOOLEAN NOT NULL DEFAULT TRUE").await?;
    }
    let first = migrations.first().context("there are no migrations")?;
    mark_applied(db, &first.name, 0).await
}

#[cfg(test)]
mod tests {
    use super::statements;

    #[test]
    fn splits_and_rejects_unknown_directives() {
        assert_eq!(statements("A;\n--bun:split\n\nB;\n").unwrap(), ["A;\n", "B;\n"]);
        let e = statements("A;\n--bun:nosplit\nB;").unwrap_err().to_string();
        assert!(e.contains("nosplit"), "{e}");
    }
}
