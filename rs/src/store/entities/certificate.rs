use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

/// JSON columns stay `String`: `store::proxy` converts them.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "certificates")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub name: String,
    pub domains: String,
    pub issuer: String,
    pub not_after: GoTime,
    pub cert_pem: String,
    pub key_enc: Vec<u8>,
    pub created_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
