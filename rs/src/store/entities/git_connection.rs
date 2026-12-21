use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "git_connections")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub provider: String,
    pub auth_type: String,
    pub base_url: String,
    pub username: String,
    pub account_type: String,
    pub settings_url: String,
    pub token_enc: Vec<u8>,
    pub refresh_token_enc: Option<Vec<u8>>,
    pub token_expires_at: Option<GoTime>,
    pub redirect_uri: String,
    pub github_app_id: Option<i64>,
    pub installation_id: Option<i64>,
    pub gitlab_app_id: Option<i64>,
    pub created_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
