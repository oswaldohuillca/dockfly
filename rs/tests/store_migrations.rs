use dockfly::store::{Store, api_token, migrate, user};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, Statement};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/go-v0.9.0/dockfly.db");
const INIT_SQL: &str = include_str!("../../internal/store/migrations/20261020000001_init.up.sql");

fn up_files() -> usize {
    std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../internal/store/migrations"))
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".up.sql"))
        .count()
}

async fn rows(db: &DatabaseConnection, sql: &str) -> Vec<(String, i64)> {
    db.query_all_raw(Statement::from_string(DbBackend::Sqlite, sql))
        .await
        .unwrap()
        .iter()
        .map(|r| (r.try_get_by_index(0).unwrap(), r.try_get_by_index(1).unwrap()))
        .collect()
}

#[tokio::test]
async fn fresh_db_applies_every_migration() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("new.db")).await.unwrap();
    let applied = rows(store.db(), "SELECT name, group_id FROM schema_migrations ORDER BY id").await;
    assert_eq!(applied.len(), up_files());
    assert_eq!(applied[0], ("20261020000001".to_string(), 1));
    assert_eq!(applied.last().unwrap().0, "20261112000022");
    // Every table the entities map exists and is readable.
    assert!(user::Entity::find().all(store.db()).await.unwrap().is_empty());
    assert!(api_token::Entity::find().all(store.db()).await.unwrap().is_empty());
    assert!(dockfly::store::setting::Entity::find().all(store.db()).await.unwrap().is_empty());
    assert!(rows(store.db(), "SELECT table_name, id FROM schema_migration_locks").await.is_empty());
}

#[tokio::test]
async fn go_db_is_left_as_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("go.db");
    std::fs::copy(FIXTURE, &path).unwrap();
    let sql = "SELECT name, id FROM schema_migrations ORDER BY id";

    let store = Store::open(&path).await.unwrap();
    let before = rows(store.db(), sql).await;
    assert_eq!(before.len(), up_files());
    let admin = user::Entity::find().one(store.db()).await.unwrap().unwrap();
    assert_eq!((admin.email.as_str(), admin.role.as_str()), ("admin@example.com", "admin"));
    assert!(admin.totp_enabled && admin.totp_secret_enc.is_some());
    assert_eq!(admin.session_version, 0);
    let token = api_token::Entity::find().one(store.db()).await.unwrap().unwrap();
    assert_eq!((token.prefix.as_str(), token.user_id), ("dfy_c2c2d3", admin.id));
    drop(store);

    let store = Store::open(&path).await.unwrap();
    assert_eq!(rows(store.db(), sql).await, before);
    assert_eq!(user::Entity::find().one(store.db()).await.unwrap().unwrap(), admin);
}

#[tokio::test]
async fn legacy_db_is_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    // A pre-bun database: the initial schema plus PRAGMA user_version.
    let legacy = sea_orm::Database::connect(format!("sqlite://{}?mode=rwc", path.display())).await.unwrap();
    for stmt in INIT_SQL.split("--bun:split") {
        legacy.execute_unprepared(stmt).await.unwrap();
    }
    legacy.execute_unprepared("PRAGMA user_version = 3").await.unwrap();
    legacy.close().await.unwrap();

    let store = Store::open(&path).await.unwrap();
    let applied = rows(store.db(), "SELECT name, group_id FROM schema_migrations ORDER BY id").await;
    assert_eq!(applied.len(), up_files());
    // The initial migration is recorded (group 0) rather than run, which would fail.
    assert_eq!(applied[0], ("20261020000001".to_string(), 0));
    assert_eq!(applied[1].1, 1);
}

#[tokio::test]
async fn failed_migration_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("retry.db")).await.unwrap();
    let new = |sql: &str| {
        let mut ms = migrate::embedded();
        ms.push(migrate::Migration { name: "20300101000000".into(), sql: sql.into() });
        ms
    };

    let err = migrate::run(store.db(), &new("CREATE TABLE t (id INTEGER);\n--bun:split\nNOT SQL;")).await.unwrap_err();
    assert!(err.to_string().contains("20300101000000"), "{err}");
    assert_eq!(rows(store.db(), "SELECT name, id FROM schema_migrations").await.len(), up_files());
    // The first statement was rolled back with the failed one.
    assert!(rows(store.db(), "SELECT name, 1 FROM sqlite_master WHERE name = 't'").await.is_empty());

    migrate::run(store.db(), &new("CREATE TABLE t (id INTEGER);")).await.unwrap();
    assert_eq!(rows(store.db(), "SELECT name, id FROM schema_migrations").await.len(), up_files() + 1);
}
