use dockfly::store::*;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

async fn fresh() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("new.db")).await.unwrap(), dir)
}

async fn text(s: &Store, sql: &str) -> String {
    let row = s.db().query_one_raw(Statement::from_string(DbBackend::Sqlite, sql)).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

fn channel(name: &str) -> NotificationChannel {
    NotificationChannel { kind: "discord".into(), name: name.into(), config_enc: vec![1, 2, 3], events: vec!["build_failed".into()], enabled: true, ..Default::default() }
}

#[tokio::test]
async fn channel_json_matches_go() {
    let (s, _d) = fresh().await;
    s.db()
        .execute_unprepared(
            "INSERT INTO notification_channels (type, name, config_enc, events, enabled, last_error, last_sent_at, created_at) \
             VALUES ('discord', 'Team', X'0102', '[\"build_failed\"]', 1, '', NULL, '2026-10-20 10:00:00.123456+00:00')",
        )
        .await
        .unwrap();
    let list = s.list_notification_channels().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].config_enc, vec![1, 2]);
    assert_eq!(
        serde_json::to_string(&list[0]).unwrap(),
        r#"{"id":1,"type":"discord","name":"Team","events":["build_failed"],"enabled":true,"last_error":"","last_sent_at":null,"created_at":"2026-10-20T10:00:00.123456Z"}"#
    );
}

#[tokio::test]
async fn update_keeps_type_and_created_at() {
    let (s, _d) = fresh().await;
    let mut c = channel("one");
    s.create_notification_channel(&mut c).await.unwrap();
    let created = c.created_at;
    let mut changed = NotificationChannel { kind: "slack".into(), name: "two".into(), config_enc: vec![9], events: vec![], enabled: false, ..c.clone() };
    changed.created_at = Default::default();
    s.update_notification_channel(&changed).await.unwrap();
    let got = s.get_notification_channel(c.id).await.unwrap().unwrap();
    assert_eq!((got.kind.as_str(), got.created_at), ("discord", created));
    assert_eq!((got.name.as_str(), got.config_enc.as_slice(), got.enabled), ("two", &[9u8][..], false));
    assert!(got.events.is_empty());

    let gone = NotificationChannel { id: 999, ..channel("x") };
    assert!(matches!(s.update_notification_channel(&gone).await, Err(sea_orm::DbErr::RecordNotFound(_))));
    s.delete_notification_channel(c.id).await.unwrap();
    assert!(s.get_notification_channel(c.id).await.unwrap().is_none());
    assert!(matches!(s.delete_notification_channel(c.id).await, Err(sea_orm::DbErr::RecordNotFound(_))));
}

#[tokio::test]
async fn record_result() {
    let (s, _d) = fresh().await;
    let mut c = channel("one");
    s.create_notification_channel(&mut c).await.unwrap();
    s.record_notification_result(c.id, "boom").await.unwrap();
    let got = s.get_notification_channel(c.id).await.unwrap().unwrap();
    assert_eq!((got.last_error.as_str(), got.last_sent_at), ("boom", None));
    s.record_notification_result(c.id, "").await.unwrap();
    let got = s.get_notification_channel(c.id).await.unwrap().unwrap();
    let sent = got.last_sent_at.expect("a success sets last_sent_at");
    assert_eq!(got.last_error, "");
    s.record_notification_result(c.id, "boom").await.unwrap();
    let got = s.get_notification_channel(c.id).await.unwrap().unwrap();
    assert_eq!((got.last_error.as_str(), got.last_sent_at), ("boom", Some(sent)));
}

fn minute(owner: &str, m: i64, requests: i64, buckets: Vec<f64>) -> TrafficMinute {
    TrafficMinute { owner: owner.into(), minute: m, requests, s4xx: 1, s5xx: 0, duration_sum: 0.5, buckets }
}

#[tokio::test]
async fn traffic_adds_up() {
    let (s, _d) = fresh().await;
    s.add_traffic(vec![minute("ph-1", 100, 3, vec![1.0, 2.0]), minute("site-2", 100, 5, vec![5.0, 5.0])]).await.unwrap();
    s.add_traffic(vec![minute("ph-1", 100, 4, vec![2.0, 3.0])]).await.unwrap();
    s.add_traffic(vec![]).await.unwrap();
    let rows = s.traffic("ph-1", 0).await.unwrap();
    assert_eq!(rows, vec![TrafficMinute { owner: "ph-1".into(), minute: 100, requests: 7, s4xx: 2, s5xx: 0, duration_sum: 1.0, buckets: vec![3.0, 5.0] }]);
    let all = s.traffic("", 0).await.unwrap();
    assert_eq!(all.iter().map(|r| r.owner.as_str()).collect::<Vec<_>>(), ["ph-1", "site-2"]);
    assert!(s.traffic("", 101).await.unwrap().is_empty());
    s.prune_traffic(100).await.unwrap();
    assert_eq!(s.traffic("", 0).await.unwrap().len(), 2);
    s.prune_traffic(101).await.unwrap();
    assert!(s.traffic("", 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn go_reads_rust_traffic() {
    let (s, _d) = fresh().await;
    s.add_traffic(vec![minute("app-1", 7, 1, vec![1.0, 2.5])]).await.unwrap();
    assert_eq!(text(&s, "SELECT buckets FROM traffic_minutes WHERE owner = 'app-1'").await, "[1,2.5]");
}

#[tokio::test]
async fn snapshot_is_a_database() {
    let (s, d) = fresh().await;
    let mut c = channel("kept");
    s.create_notification_channel(&mut c).await.unwrap();
    // The write may still be in the WAL: the copy must have it anyway.
    for name in ["copy.db", "it's a copy.db"] {
        let path = d.path().join(name);
        s.snapshot(&path).await.unwrap();
        let copy = Store::open(&path).await.unwrap();
        let list = copy.list_notification_channels().await.unwrap();
        assert_eq!(list.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["kept"], "{name}");
    }
}
