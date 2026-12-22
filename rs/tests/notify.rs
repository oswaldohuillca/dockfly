//! The notification senders and the dispatcher (Go's `notify_test.go`).

mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use common::capture;
use dockfly::notify::{self, Dispatcher, Event, Sender, Severity, new_sender};
use dockfly::secrets::SecretBox;
use dockfly::store::{NotificationChannel, Store};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

fn ev() -> Event {
    Event {
        kind: notify::BUILD_FAILED,
        severity: Severity::Error,
        title: "Build #4 of “web” failed".into(),
        message: "the build exited with code 1 <script>".into(),
        url: "https://dockfly.x/sites/1".into(),
        time: DateTime::<Utc>::from_timestamp(1_800_000_000, 0),
    }
}

async fn send(kind: &str, config: Value) -> anyhow::Result<()> {
    new_sender(kind, config.to_string().as_bytes()).map_err(anyhow::Error::msg)?.send(&ev()).await
}

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn http_senders() {
    let srv = capture::start().await;
    let url = srv.url();

    send("discord", json!({"webhook_url": format!("{url}/d")})).await.unwrap();
    let got = srv.next(WAIT).await.unwrap();
    let d: Value = serde_json::from_slice(&got.body).unwrap();
    let embed = &d["embeds"][0];
    assert_eq!((embed["title"].as_str(), embed["url"].as_str(), embed["color"].as_u64()), (Some(ev().title.as_str()), Some(ev().url.as_str()), Some(0xdc2626)));
    assert_eq!((d["username"].as_str(), embed["timestamp"].as_str()), (Some("Dockfly"), Some("2027-01-15T08:00:00Z")));
    assert_eq!(got.headers["user-agent"], "Dockfly");
    assert_eq!(got.headers["content-type"], "application/json");

    send("slack", json!({"webhook_url": format!("{url}/s")})).await.unwrap();
    let got = srv.next(WAIT).await.unwrap();
    let text = serde_json::from_slice::<Value>(&got.body).unwrap()["text"].as_str().unwrap().to_string();
    assert!(text.contains("*Build #4 of “web” failed*") && text.contains("|Open in Dockfly>") && text.contains("&lt;script&gt;"), "Slack must escape < and >: {text:?}");
    assert_eq!(got.headers["user-agent"], "Dockfly");

    send("telegram", json!({"bot_token": "123:ABC", "chat_id": "-100", "api_url": url})).await.unwrap();
    let got = srv.next(WAIT).await.unwrap();
    let tg: Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(got.path, "/bot123:ABC/sendMessage");
    assert!(tg["text"].as_str().unwrap().contains("&lt;script&gt;"), "Telegram must escape the HTML: {tg}");
    assert_eq!((tg["parse_mode"].as_str(), tg["chat_id"].as_str()), (Some("HTML"), Some("-100")));
    assert_eq!(got.headers["user-agent"], "Dockfly");

    send("webhook", json!({"url": format!("{url}/w"), "secret": "s3"})).await.unwrap();
    let got = srv.next(WAIT).await.unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(b"s3").unwrap();
    mac.update(&got.body);
    let want: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(got.headers["x-dockfly-signature"], format!("sha256={want}").as_str());
    assert_eq!(got.headers["x-dockfly-event"], notify::BUILD_FAILED);
    assert_eq!(got.headers["user-agent"], "Dockfly");
    let body: Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(body["event"], "build_failed");
    assert_eq!(body["timestamp"], "2027-01-15T08:00:00Z");

    let err = send("discord", json!({"webhook_url": format!("{url}/fails")})).await.unwrap_err();
    assert_eq!(err.to_string(), r#"responded 404: {"message":"Unknown Webhook"}"#);
}

#[tokio::test]
async fn post_json_hides_url() {
    // Nothing listens on port 1; the token is in the path.
    let err = send("telegram", json!({"bot_token": "123:SECRET", "chat_id": "1", "api_url": "http://127.0.0.1:1"})).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.starts_with("Post: ") && !text.contains("SECRET"), "the error must not include the URL: {text}");
    // A malformed URL: `http://[::1/botSECRET/sendMessage`.
    let err = send("telegram", json!({"bot_token": "SECRET", "chat_id": "1", "api_url": "http://[::1"})).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.starts_with("parse: ") && !text.contains("SECRET"), "nor a malformed one: {text}");
}

#[test]
fn config_errors_match_go() {
    let err = |kind: &str, config: &str| new_sender(kind, config.as_bytes()).err().expect("an error");
    assert_eq!(err("sms", "{}"), r#"unknown channel kind: "sms""#);
    for kind in ["discord", "slack"] {
        assert_eq!(err(kind, r#"{"webhook_url":"ftp://x"}"#), "invalid URL");
        assert_eq!(err(kind, r#"{"webhook_url":"https:host"}"#), "invalid URL");
        assert_eq!(err(kind, "{}"), "invalid URL");
    }
    assert_eq!(err("webhook", r#"{"url":"http://"}"#), "invalid URL");
    assert_eq!(err("telegram", r#"{"bot_token":"x"}"#), "required fields are missing: bot token and chat ID");
    assert_eq!(err("email", r#"{"host":"h","port":25,"from":"a"}"#), "required fields are missing: server, port, sender and recipients");
    assert_eq!(err("email", r#"{"host":"h","port":25,"from":"a","to":["b"],"security":"weird"}"#), "invalid security: use starttls, tls or none");
    assert!(err("webhook", "{").starts_with("invalid configuration: "));
    // A secret typed in the wrong field is not quoted back.
    let e = err("email", r#"{"host":"h","port":"hunter2"}"#);
    assert!(e.starts_with("invalid configuration: ") && !e.contains("hunter2"), "{e}");
    assert!(new_sender("webhook", br#"{"url":"https://x.test/h","extra":1}"#).is_ok(), "unknown fields are ignored, as Go");

    assert_eq!(notify::secret_fields("webhook"), ["secret", "url"]);
    assert_eq!(notify::secret_fields("email"), ["password"]);
    assert_eq!(notify::TYPES, ["email", "discord", "slack", "telegram", "webhook"]);
    assert_eq!((notify::ALL_EVENTS[0], notify::ALL_EVENTS[11]), ("build_failed", "job_failed"));
}

struct Env {
    store: Arc<Store>,
    box_: Arc<SecretBox>,
    d: Dispatcher,
    _dir: tempfile::TempDir,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let box_ = Arc::new(SecretBox::new(&[3u8; 32]).unwrap());
    let d = Dispatcher::new(store.clone(), box_.clone());
    Env { store, box_, d, _dir: dir }
}

impl Env {
    async fn add(&self, name: &str, url: &str, events: &[&str], enabled: bool) -> NotificationChannel {
        let config = json!({"url": url}).to_string();
        let mut c = NotificationChannel {
            kind: "webhook".into(),
            name: name.into(),
            config_enc: self.box_.seal(config.as_bytes()),
            events: events.iter().map(|e| e.to_string()).collect(),
            enabled,
            ..Default::default()
        };
        self.store.create_notification_channel(&mut c).await.unwrap();
        c
    }
}

#[tokio::test]
async fn dispatcher() {
    let e = env().await;
    let srv = capture::start().await;
    let url = srv.url();
    e.add("builds", &format!("{url}/builds"), &[notify::BUILD_FAILED], true).await;
    e.add("certs", &format!("{url}/certs"), &[notify::CERT_ERROR], true).await;
    e.add("disabled", &format!("{url}/disabled"), &[notify::BUILD_FAILED], false).await;

    e.d.notify(ev());
    assert_eq!(srv.next(WAIT).await.expect("a delivery").path, "/builds");
    let sent = async {
        loop {
            let channels = e.store.list_notification_channels().await.unwrap();
            if channels[0].last_sent_at.is_some() {
                return channels;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let channels = tokio::time::timeout(WAIT, sent).await.expect("the send is recorded");
    assert!(channels[1].last_sent_at.is_none() && channels[2].last_sent_at.is_none(), "only on the channel that received it");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(srv.all().len(), 1, "only the enabled channel subscribed to build_failed receives it");

    // A channel that fails stores the error so the panel can show it.
    let bad = e.add("fails", &format!("{url}/fails"), &[notify::BUILD_FAILED], true).await;
    let err = e.d.send_to(&bad, ev()).await.unwrap_err();
    assert!(err.to_string().contains("404"), "{err:#}");
    let got = e.store.get_notification_channel(bad.id).await.unwrap().unwrap();
    assert_eq!(got.last_error, r#"responded 404: {"message":"Unknown Webhook"}"#);

    assert!(e.d.once("k", Duration::from_secs(3600)) && !e.d.once("k", Duration::from_secs(3600)), "once lets through only the first time");
    e.d.forget("k");
    assert!(e.d.once("k", Duration::from_secs(3600)), "after forget it alerts again");
    assert!(e.d.once("other", Duration::ZERO) && e.d.once("other", Duration::ZERO), "an expired key alerts again");
}

#[tokio::test]
async fn slow_channel_is_bounded() {
    // Takes connections and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((conn, _)) = silent.accept().await {
            held.push(conn);
        }
    });
    let e = env().await;
    let c = e.add("slow", &format!("http://{addr}/hook"), &[notify::BUILD_FAILED], true).await;

    // From here on, time jumps to the next timer whenever everything is waiting.
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let err = e.d.send_to(&c, ev()).await.unwrap_err();
    assert!(start.elapsed() <= Duration::from_secs(30), "{:?}", start.elapsed());
    let text = format!("{err:#}");
    assert!(text.contains("timed out") || text.contains("timeout"), "{text}");

    let start = tokio::time::Instant::now();
    e.d.notify(ev());
    assert_eq!(start.elapsed(), Duration::ZERO, "notify does not wait");
    tokio::time::resume();

    let got = e.store.get_notification_channel(c.id).await.unwrap().unwrap();
    assert_eq!(got.last_error, text, "the error is recorded");
}
