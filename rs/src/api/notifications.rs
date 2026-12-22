//! Notification channels (Go's `notifications.go`). A channel's settings hold its secrets (webhook
//! URLs, the bot token, the SMTP password): they are sealed at rest and answered masked.

use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::errors::{ApiError, internal};
use super::json::null_default;
use super::users::path_id;
use super::{AppState, JsonBody, collection};
use crate::notify::{self, Event, Severity};
use crate::store::{NotificationChannel, SETTING_PUBLIC_URL};

/// Stands in for the secret fields in responses. If it comes back unchanged on an edit, the
/// stored value is kept.
pub const SECRET_MASK: &str = "••••••••";

const fn bad(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

const TYPE_INVALID: ApiError = bad("channel_type_invalid", "Invalid channel type");
const NAME_REQUIRED: ApiError = bad("channel_name_required", "Give the channel a name");
const NO_EVENTS: ApiError = bad("channel_events_required", "Choose at least one event");
const EVENT_UNKNOWN: ApiError = bad("channel_event_unknown", "Unknown event: {event}");
const CONFIG_INVALID: ApiError = bad("channel_config_invalid", "Invalid channel settings: {detail}");
const NOT_FOUND: ApiError = ApiError::new(StatusCode::NOT_FOUND, "channel_not_found", "Channel not found");
const TEST_FAILED: ApiError =
    ApiError::new(StatusCode::BAD_GATEWAY, "channel_test_failed", "Couldn't send the test notification: {detail}");

pub fn routes() -> Router<AppState> {
    collection(Router::new(), "/notifications", get(list).post(create))
        .route("/notifications/{id}", put(update).delete(remove))
        .route("/notifications/{id}/test", post(test))
}

/// A channel as the API answers it: its settings with the secrets masked. No `Debug`.
#[derive(Serialize)]
struct ChannelView {
    #[serde(flatten)]
    channel: NotificationChannel,
    config: Map<String, Value>,
}

/// The stored settings, opened; empty if they can't be.
fn open_config(st: &AppState, c: &NotificationChannel) -> Map<String, Value> {
    st.secrets.open(&c.config_enc).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
}

fn view(st: &AppState, c: NotificationChannel) -> ChannelView {
    let mut config = open_config(st, &c);
    for f in notify::secret_fields(&c.kind) {
        if config.get(*f).and_then(Value::as_str).is_some_and(|v| !v.is_empty()) {
            config.insert(f.to_string(), SECRET_MASK.into());
        }
    }
    ChannelView { channel: c, config }
}

/// No `Debug`: `config` holds the secrets.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ChannelInput {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    name: String,
    #[serde(deserialize_with = "null_default")]
    events: Vec<String>,
    enabled: Option<bool>,
    #[serde(deserialize_with = "null_default")]
    config: Map<String, Value>,
}

/// Validates the input and returns the channel with its settings sealed. `previous` holds the
/// stored settings (when editing the same type), whose secrets replace the masked ones.
fn build(st: &AppState, mut input: ChannelInput, previous: &Map<String, Value>) -> Result<NotificationChannel, ApiError> {
    if !notify::TYPES.contains(&input.kind.as_str()) {
        return Err(TYPE_INVALID);
    }
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err(NAME_REQUIRED);
    }
    if input.events.is_empty() {
        return Err(NO_EVENTS);
    }
    if let Some(e) = input.events.iter().find(|e| !notify::ALL_EVENTS.contains(&e.as_str())) {
        return Err(EVENT_UNKNOWN.with("event", e));
    }
    for f in notify::secret_fields(&input.kind) {
        if input.config.get(*f).and_then(Value::as_str) == Some(SECRET_MASK) {
            // Go sets null when there is nothing stored; leaving it out reads the same.
            match previous.get(*f) {
                Some(v) => input.config.insert(f.to_string(), v.clone()),
                None => input.config.remove(*f),
            };
        }
    }
    let raw = serde_json::to_vec(&input.config).map_err(internal)?;
    notify::new_sender(&input.kind, &raw).map_err(|e| CONFIG_INVALID.with("detail", e))?;
    Ok(NotificationChannel {
        kind: input.kind,
        name,
        events: input.events,
        enabled: input.enabled.unwrap_or(true),
        config_enc: st.secrets.seal(&raw),
        ..Default::default()
    })
}

async fn load(st: &AppState, id: &str) -> Result<NotificationChannel, ApiError> {
    st.store.get_notification_channel(path_id(id)?).await.map_err(internal)?.ok_or(NOT_FOUND)
}

async fn list(State(st): State<AppState>) -> Result<Json<Vec<ChannelView>>, ApiError> {
    let channels = st.store.list_notification_channels().await.map_err(internal)?;
    Ok(Json(channels.into_iter().map(|c| view(&st, c)).collect()))
}

async fn create(
    State(st): State<AppState>,
    JsonBody(input): JsonBody<ChannelInput>,
) -> Result<(StatusCode, Json<ChannelView>), ApiError> {
    let mut c = build(&st, input, &Map::new())?;
    st.store.create_notification_channel(&mut c).await.map_err(internal)?;
    Ok((StatusCode::CREATED, Json(view(&st, c))))
}

async fn update(State(st): State<AppState>, Path(id): Path<String>, req: Request) -> Result<Json<ChannelView>, ApiError> {
    let existing = load(&st, &id).await?;
    let JsonBody(input) = JsonBody::<ChannelInput>::from_request(req, &()).await?;
    // A masked secret of another type has nothing to keep: the settings are refused.
    let previous = if input.kind == existing.kind { open_config(&st, &existing) } else { Map::new() };
    let mut c = build(&st, input, &previous)?;
    c.id = existing.id;
    st.store.update_notification_channel(&c).await.map_err(internal)?;
    let updated = st.store.get_notification_channel(c.id).await.map_err(internal)?.ok_or(NOT_FOUND)?;
    Ok(Json(view(&st, updated)))
}

async fn remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let c = load(&st, &id).await?;
    st.store.delete_notification_channel(c.id).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Sends a test notification and answers the exact error if it fails (wrong SMTP password,
/// deleted webhook…). The dispatcher bounds it to 30 s.
async fn test(State(st): State<AppState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let c = load(&st, &id).await?;
    let ev = Event {
        kind: notify::TEST,
        severity: Severity::Info,
        title: "Dockfly test".into(),
        // `{:?}` stands in for Go's strconv.Quote.
        message: format!("If you can see this, the {:?} channel is set up correctly.", c.name),
        url: st.panel_link("").await,
        time: None,
    };
    st.notify.send_to(&c, ev).await.map_err(|e| TEST_FAILED.with("detail", format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

impl AppState {
    /// A link to the panel for notifications: the public URL plus `path`, or `""` when there is
    /// no public URL (the link would be unreachable).
    pub async fn panel_link(&self, path: &str) -> String {
        match self.store.get_setting(SETTING_PUBLIC_URL).await {
            Ok(public) if !public.is_empty() => public + path,
            _ => String::new(),
        }
    }
}
