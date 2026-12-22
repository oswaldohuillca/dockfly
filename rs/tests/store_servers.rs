//! Remote servers in the store.

mod common;

use dockfly::store::*;
use sea_orm::{ConnectionTrait, DbErr, SqlErr};

async fn fresh() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("new.db")).await.unwrap(), dir)
}

async fn exec(s: &Store, sql: &str) {
    s.db().execute_unprepared(sql).await.unwrap();
}

fn server(name: &str, hash: &str) -> Server {
    Server { name: name.into(), token_hash: hash.into(), ..Default::default() }
}

#[tokio::test]
async fn server_json_matches_go() {
    let (s, _d) = fresh().await;
    let t = "'2026-12-01 10:00:00.5+00:00'";
    exec(
        &s,
        &format!(
            "INSERT INTO servers (name, token_hash, last_seen_at, last_addr, version, created_at) VALUES
             ('paris', 'secrethash', {t}, '203.0.113.7:4444', '1.2.3', {t}),
             ('berlin', 'otherhash', NULL, '', '', {t})"
        ),
    )
    .await;
    let list = s.list_servers().await.unwrap();
    // By name.
    assert_eq!(list.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["berlin", "paris"]);
    let json = serde_json::to_string(&list[1]).unwrap();
    assert_eq!(
        json,
        r#"{"id":1,"name":"paris","last_seen_at":"2026-12-01T10:00:00.5Z","last_addr":"203.0.113.7:4444","version":"1.2.3","created_at":"2026-12-01T10:00:00.5Z"}"#
    );
    assert!(!json.contains("secrethash") && !format!("{:?}", list[1]).contains("secrethash"));
    let never = serde_json::to_string(&list[0]).unwrap();
    assert!(never.contains(r#""last_seen_at":null"#), "{never}");
    assert_eq!(s.get_server(1).await.unwrap().unwrap().token_hash, "secrethash");
    assert!(s.get_server(9).await.unwrap().is_none());
    assert_eq!(s.server_by_token_hash("otherhash").await.unwrap().unwrap().name, "berlin");
    assert!(s.server_by_token_hash("nope").await.unwrap().is_none());
}

#[tokio::test]
async fn names_are_unique() {
    let (s, _d) = fresh().await;
    let mut a = server("paris", "h1");
    s.create_server(&mut a).await.unwrap();
    assert_eq!(a.id, 1);
    assert_ne!(a.created_at, Default::default());
    let err = s.create_server(&mut server("paris", "h2")).await.unwrap_err();
    assert!(matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))), "{err}");
    // The token hash is unique too: two servers can't answer to one token.
    let err = s.create_server(&mut server("berlin", "h1")).await.unwrap_err();
    assert!(matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))), "{err}");

    s.set_server_token(1, "h3").await.unwrap();
    assert!(s.server_by_token_hash("h1").await.unwrap().is_none());
    assert_eq!(s.server_by_token_hash("h3").await.unwrap().unwrap().id, 1);
    assert!(matches!(s.set_server_token(9, "x").await, Err(DbErr::RecordNotFound(_))));

    s.delete_server(1).await.unwrap();
    assert!(matches!(s.delete_server(1).await, Err(DbErr::RecordNotFound(_))));
    assert!(s.list_servers().await.unwrap().is_empty());
}

#[tokio::test]
async fn seen_sets_last_seen() {
    let (s, _d) = fresh().await;
    let mut a = server("paris", "h1");
    s.create_server(&mut a).await.unwrap();
    assert!(s.get_server(a.id).await.unwrap().unwrap().last_seen_at.is_none());
    s.server_seen(a.id, "198.51.100.2:5555", "1.4.0").await.unwrap();
    let got = s.get_server(a.id).await.unwrap().unwrap();
    assert_eq!((got.last_addr.as_str(), got.version.as_str()), ("198.51.100.2:5555", "1.4.0"));
    let seen = got.last_seen_at.expect("seen").0;
    assert!((chrono::Utc::now() - seen).num_seconds().abs() < 5);
}

#[tokio::test]
async fn count_counts_only_that_servers_apps() {
    let (s, _d) = fresh().await;
    let (mut a, mut b) = (server("paris", "h1"), server("berlin", "h2"));
    s.create_server(&mut a).await.unwrap();
    s.create_server(&mut b).await.unwrap();
    let t = "'2026-12-01 10:00:00+00:00'";
    let app = |name: &str, server: &str| {
        format!(
            "INSERT INTO apps (name, source, image, domains, volumes, port, cpus, memory_mb, webhook_secret, created_at, updated_at, server_id) \
             VALUES ('{name}', 'image', 'nginx', '[]', '[]', 0, 1, 0, '', {t}, {t}, {server})"
        )
    };
    for (name, server) in [("one", "1"), ("two", "1"), ("three", "2"), ("local", "NULL")] {
        exec(&s, &app(name, server)).await;
    }
    assert_eq!((s.count_server_apps(1).await.unwrap(), s.count_server_apps(2).await.unwrap()), (2, 1));
    assert_eq!(s.count_server_apps(3).await.unwrap(), 0);
}
