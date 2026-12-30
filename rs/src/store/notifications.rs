//! Notification channels (Go's `store/notifications.go`).

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};

use super::go_time::GoTime;
use super::sites::{dec, enc};
use super::users::must_affect;
use super::{Store, notification_channel};

/// A place alerts are sent to. `config_enc` (the sealed settings: URLs, tokens, passwords) never
/// serializes or prints.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationChannel {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(skip)]
    pub config_enc: Vec<u8>,
    pub events: Vec<String>,
    pub enabled: bool,
    pub last_error: String,
    pub last_sent_at: Option<GoTime>,
    pub created_at: GoTime,
}

impl std::fmt::Debug for NotificationChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationChannel").field("id", &self.id).field("kind", &self.kind).field("name", &self.name).finish_non_exhaustive()
    }
}

impl TryFrom<notification_channel::Model> for NotificationChannel {
    type Error = DbErr;
    fn try_from(m: notification_channel::Model) -> Result<Self, DbErr> {
        Ok(NotificationChannel {
            id: m.id,
            kind: m.kind,
            name: m.name,
            config_enc: m.config_enc,
            events: dec(&m.events)?,
            enabled: m.enabled,
            last_error: m.last_error,
            last_sent_at: m.last_sent_at,
            created_at: m.created_at,
        })
    }
}

impl Store {
    pub async fn list_notification_channels(&self) -> Result<Vec<NotificationChannel>, DbErr> {
        let rows = notification_channel::Entity::find().order_by_asc(notification_channel::Column::Id).all(&self.db).await?;
        rows.into_iter().map(TryInto::try_into).collect()
    }

    pub async fn get_notification_channel(&self, id: i64) -> Result<Option<NotificationChannel>, DbErr> {
        notification_channel::Entity::find_by_id(id).one(&self.db).await?.map(TryInto::try_into).transpose()
    }

    /// Sets `id` and `created_at`.
    pub async fn create_notification_channel(&self, c: &mut NotificationChannel) -> Result<(), DbErr> {
        c.created_at = GoTime::now();
        let m = notification_channel::ActiveModel {
            kind: Set(c.kind.clone()),
            name: Set(c.name.clone()),
            config_enc: Set(c.config_enc.clone()),
            events: Set(enc(&c.events)),
            enabled: Set(c.enabled),
            last_error: Set(c.last_error.clone()),
            last_sent_at: Set(c.last_sent_at),
            created_at: Set(c.created_at),
            ..Default::default()
        };
        c.id = m.insert(&self.db).await?.id;
        Ok(())
    }

    /// Changes the name, the sealed settings, the events and `enabled`; the type stays.
    pub async fn update_notification_channel(&self, c: &NotificationChannel) -> Result<(), DbErr> {
        use notification_channel::Column;
        let res = notification_channel::Entity::update_many()
            .col_expr(Column::Name, Expr::value(c.name.as_str()))
            .col_expr(Column::ConfigEnc, Expr::value(c.config_enc.clone()))
            .col_expr(Column::Events, Expr::value(enc(&c.events)))
            .col_expr(Column::Enabled, Expr::value(c.enabled))
            .filter(Column::Id.eq(c.id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "notification channel", c.id)
    }

    pub async fn delete_notification_channel(&self, id: i64) -> Result<(), DbErr> {
        let res = notification_channel::Entity::delete_by_id(id).exec(&self.db).await?;
        must_affect(res.rows_affected, "notification channel", id)
    }

    /// Stores the result of the last delivery, so the panel can show it. A success also sets
    /// `last_sent_at`.
    pub async fn record_notification_result(&self, id: i64, error: &str) -> Result<(), DbErr> {
        use notification_channel::Column;
        let mut q = notification_channel::Entity::update_many().col_expr(Column::LastError, Expr::value(error)).filter(Column::Id.eq(id));
        if error.is_empty() {
            q = q.col_expr(Column::LastSentAt, Expr::value(GoTime::now().to_string()));
        }
        q.exec(&self.db).await?;
        Ok(())
    }
}
