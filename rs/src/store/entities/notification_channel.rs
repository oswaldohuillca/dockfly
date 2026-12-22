use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

/// Never prints `config_enc` (the sealed channel secrets).
#[derive(Clone, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "notification_channels")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(column_name = "type")]
    pub kind: String,
    pub name: String,
    pub config_enc: Vec<u8>,
    /// JSON text, see `store::notifications`.
    pub events: String,
    pub enabled: bool,
    pub last_error: String,
    pub last_sent_at: Option<GoTime>,
    pub created_at: GoTime,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model").field("id", &self.id).field("kind", &self.kind).field("name", &self.name).finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
