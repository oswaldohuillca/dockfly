use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "db_backups")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub app_id: i64,
    pub status: String,
    pub trigger: String,
    pub engine: String,
    pub location: String,
    pub object_key: String,
    pub size: i64,
    pub error: String,
    pub created_at: GoTime,
    pub finished_at: Option<GoTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
