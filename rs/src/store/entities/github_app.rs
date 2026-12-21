use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "github_apps")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub web_url: String,
    pub api_url: String,
    pub app_id: i64,
    pub slug: String,
    pub name: String,
    pub owner: String,
    pub html_url: String,
    pub client_id: String,
    pub client_secret_enc: Vec<u8>,
    pub webhook_secret_enc: Option<Vec<u8>>,
    pub private_key_enc: Vec<u8>,
    pub webhook_active: bool,
    pub created_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
