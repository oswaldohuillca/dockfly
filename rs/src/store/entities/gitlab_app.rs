use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "gitlab_apps")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub web_url: String,
    pub client_id: String,
    pub client_secret_enc: Vec<u8>,
    pub created_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
