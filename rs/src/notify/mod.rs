//! Alerts (failed build, certificate about to expire, container down…) over email, Discord, Slack,
//! Telegram or a webhook (Go's `internal/notify`).

pub mod senders;
pub mod smtp;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Serialize, Serializer};

use crate::secrets::SecretBox;
use crate::store::go_time::rfc3339;
use crate::store::{NotificationChannel, Store};

pub use senders::{new_sender, secret_fields};

// Events a channel can subscribe to.
pub const BUILD_FAILED: &str = "build_failed";
pub const BUILD_SUCCEEDED: &str = "build_succeeded";
pub const CERT_ERROR: &str = "cert_error";
pub const CERT_EXPIRING: &str = "cert_expiring";
pub const CONTAINER_DOWN: &str = "container_down";
pub const CONTAINER_RECOVERED: &str = "container_recovered";
pub const BACKUP_FAILED: &str = "backup_failed";
pub const SERVER_DOWN: &str = "server_down";
pub const SERVER_UP: &str = "server_up";
pub const RESOURCE_HIGH: &str = "resource_high";
pub const RESOURCE_NORMAL: &str = "resource_normal";
pub const JOB_FAILED: &str = "job_failed";
/// The "Test" button: reaches any channel.
pub const TEST: &str = "test";

pub const ALL_EVENTS: [&str; 12] = [
    BUILD_FAILED, BUILD_SUCCEEDED, CERT_ERROR, CERT_EXPIRING, CONTAINER_DOWN, CONTAINER_RECOVERED,
    BACKUP_FAILED, SERVER_DOWN, SERVER_UP, RESOURCE_HIGH, RESOURCE_NORMAL, JOB_FAILED,
];

/// The available channel kinds.
pub const TYPES: [&str; 5] = ["email", "discord", "slack", "telegram", "webhook"];

/// The whole fan-out of one event.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(60);
/// One channel's delivery.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Success,
    Warning,
    Error,
}

impl Severity {
    fn emoji(self) -> &'static str {
        match self {
            Severity::Info => "ℹ️",
            Severity::Success => "✅",
            Severity::Warning => "⚠️",
            Severity::Error => "❌",
        }
    }

    fn discord_color(self) -> u32 {
        match self {
            Severity::Info => 0x3b82f6,
            Severity::Success => 0x16a34a,
            Severity::Warning => 0xd97706,
            Severity::Error => 0xdc2626,
        }
    }
}

/// An alert, independent of the channel it is sent through. Serializes as Go's.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
    #[serde(rename = "event")]
    pub kind: &'static str,
    pub severity: Severity,
    pub title: String,
    pub message: String,
    /// A link to the panel; may be empty.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// `None` is now.
    #[serde(rename = "timestamp", serialize_with = "go_time")]
    pub time: Option<DateTime<Utc>>,
}

fn go_time<S: Serializer>(t: &Option<DateTime<Utc>>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&rfc3339(t.unwrap_or_else(Utc::now)))
}

/// Sends an event through one kind of channel. Implementations hold the channel's secrets: never
/// `Debug`.
#[async_trait]
pub trait Sender: Send + Sync {
    async fn send(&self, ev: &Event) -> anyhow::Result<()>;
}

/// Fans events out to the channels subscribed to them.
pub struct Dispatcher {
    store: Arc<Store>,
    secrets: Arc<SecretBox>,
    /// `once` keys and when they were last let through.
    sent: Mutex<HashMap<String, Instant>>,
}

impl Dispatcher {
    pub fn new(store: Arc<Store>, secrets: Arc<SecretBox>) -> Dispatcher {
        Dispatcher { store, secrets, sent: Mutex::default() }
    }

    /// Sends `ev` in the background to every enabled channel that subscribes to it. It does not
    /// wait: a slow SMTP must not hold up a build.
    pub fn notify(&self, mut ev: Event) {
        ev.time.get_or_insert_with(Utc::now);
        let (store, secrets) = (self.store.clone(), self.secrets.clone());
        tokio::spawn(async move {
            let all = async {
                let channels = match store.list_notification_channels().await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::error!(error = %e, "reading notification channels");
                        return;
                    }
                };
                let (store, secrets, ev) = (&store, &secrets, &ev);
                let sends = channels.into_iter().filter(|c| c.enabled && c.events.iter().any(|e| e == ev.kind)).map(|c| async move {
                    if let Err(e) = deliver(store, secrets, &c, ev.clone()).await {
                        tracing::warn!(channel = %c.name, error = %format!("{e:#}"), "could not send the notification");
                    }
                });
                futures_util::future::join_all(sends).await;
            };
            let _ = tokio::time::timeout(NOTIFY_TIMEOUT, all).await;
        });
    }

    /// Sends `ev` to one channel, records the result on it and returns the delivery error.
    pub async fn send_to(&self, c: &NotificationChannel, ev: Event) -> anyhow::Result<()> {
        deliver(&self.store, &self.secrets, c, ev).await
    }

    /// True the first time `key` is seen in `ttl`. It avoids alerting in a loop about something that
    /// has not changed (a certificate that keeps failing, a container that is still down).
    pub fn once(&self, key: &str, ttl: Duration) -> bool {
        let mut sent = self.sent.lock().unwrap();
        if sent.get(key).is_some_and(|t| t.elapsed() < ttl) {
            return false;
        }
        sent.insert(key.to_string(), Instant::now());
        true
    }

    /// Drops `key`, so the next `once` alerts again (a container that recovers and goes down again).
    pub fn forget(&self, key: &str) {
        self.sent.lock().unwrap().remove(key);
    }
}

async fn deliver(store: &Store, secrets: &SecretBox, c: &NotificationChannel, mut ev: Event) -> anyhow::Result<()> {
    ev.time.get_or_insert_with(Utc::now);
    let result = match tokio::time::timeout(SEND_TIMEOUT, send(secrets, c, &ev)).await {
        Ok(r) => r,
        Err(_) => Err(anyhow!("timeout: no answer in {}s", SEND_TIMEOUT.as_secs())),
    };
    let msg = result.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_default();
    // Go records it even when the caller's context is gone; a failure here only loses the status.
    let _ = store.record_notification_result(c.id, &msg).await;
    result
}

async fn send(secrets: &SecretBox, c: &NotificationChannel, ev: &Event) -> anyhow::Result<()> {
    let config = secrets.open(&c.config_enc)?;
    let sender = new_sender(&c.kind, &config).map_err(|e| anyhow!(e))?;
    sender.send(ev).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_json_matches_go() {
        let time = DateTime::<Utc>::from_timestamp(1_800_000_000, 0);
        let ev = Event { kind: BUILD_FAILED, severity: Severity::Error, title: "t".into(), message: "m".into(), url: String::new(), time };
        assert_eq!(
            serde_json::to_string(&ev).unwrap(),
            r#"{"event":"build_failed","severity":"error","title":"t","message":"m","timestamp":"2027-01-15T08:00:00Z"}"#
        );
        let ev = Event { url: "https://x/1".into(), ..ev };
        assert!(serde_json::to_string(&ev).unwrap().contains(r#""message":"m","url":"https://x/1","timestamp""#));
    }
}
