//! Alerts to the notification channels (Go's `internal/notify`). Task 3 fills in the bodies.

pub mod senders;
pub mod smtp;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::secrets::SecretBox;
use crate::store::{NotificationChannel, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Success,
    Warning,
    Error,
}

/// An alert, independent of the channel it is sent through.
#[derive(Clone, Debug)]
pub struct Event {
    pub kind: &'static str,
    pub severity: Severity,
    pub title: String,
    pub message: String,
    /// A link to the panel; may be empty.
    pub url: String,
    /// `None` is now.
    pub time: Option<DateTime<Utc>>,
}

/// Fans events out to the channels subscribed to them.
pub struct Dispatcher {
    #[allow(dead_code)]
    store: Arc<Store>,
    #[allow(dead_code)]
    secrets: Arc<SecretBox>,
}

impl Dispatcher {
    pub fn new(store: Arc<Store>, secrets: Arc<SecretBox>) -> Dispatcher {
        Dispatcher { store, secrets }
    }

    /// Sends `ev` to every enabled channel that subscribes to it, without waiting.
    pub fn notify(&self, _ev: Event) {}

    /// Sends `ev` to one channel and returns the delivery error.
    pub async fn send_to(&self, _c: &NotificationChannel, _ev: Event) -> anyhow::Result<()> {
        Ok(())
    }

    /// True the first time `key` is seen in `ttl`.
    pub fn once(&self, _key: &str, _ttl: Duration) -> bool {
        true
    }
}
