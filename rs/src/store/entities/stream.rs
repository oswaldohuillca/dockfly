use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

/// JSON columns stay `String`: `store::proxy` converts them.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "streams")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub protocol: String,
    pub listen_port: i64,
    pub forward_host: String,
    pub forward_port: i64,
    pub enabled: bool,
    pub created_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
