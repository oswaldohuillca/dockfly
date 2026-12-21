use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "app_deployments")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub app_id: i64,
    pub status: String,
    pub trigger: String,
    pub image: String,
    pub container: String,
    pub commit_sha: String,
    pub commit_message: String,
    pub error: String,
    pub created_at: GoTime,
    pub started_at: Option<GoTime>,
    pub finished_at: Option<GoTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
