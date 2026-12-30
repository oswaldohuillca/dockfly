use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

/// JSON columns stay `String`: `store::proxy` converts them.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "redirect_hosts")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub domains: String,
    pub target: String,
    pub permanent: bool,
    pub preserve_path: bool,
    pub ssl: bool,
    pub enabled: bool,
    pub created_at: GoTime,
    pub updated_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
