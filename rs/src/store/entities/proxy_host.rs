use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

/// JSON columns stay `String`: `store::proxy` converts them.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "proxy_hosts")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub domains: String,
    pub target_type: String,
    pub forward_scheme: String,
    pub forward_host: String,
    pub forward_port: i64,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    pub skip_tls_verify: bool,
    pub preserve_host: bool,
    pub enabled: bool,
    pub access_list_id: Option<i64>,
    pub locations: String,
    pub created_at: GoTime,
    pub updated_at: GoTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
