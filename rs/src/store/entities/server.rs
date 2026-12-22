use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "servers")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique)]
    pub name: String,
    /// SHA-256 of the agent's token; the token itself is only shown on creation.
    #[sea_orm(unique)]
    pub token_hash: String,
    pub last_seen_at: Option<GoTime>,
    pub last_addr: String,
    pub version: String,
    pub created_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
