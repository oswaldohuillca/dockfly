use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

/// Never prints its secrets.
#[derive(Clone, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "apps")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub name: String,
    pub source: String,
    pub image: String,
    pub git_connection_id: Option<i64>,
    pub repo: String,
    pub branch: String,
    pub root_dir: String,
    pub dockerfile: String,
    pub compose_file: String,
    pub compose_service: String,
    pub webhook_id: String,
    pub webhook_secret: String,
    pub port: i64,
    /// JSON text, see `store::apps`.
    pub domains: String,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    pub env_enc: Option<Vec<u8>>,
    /// JSON text, see `store::apps`.
    pub volumes: String,
    pub command: String,
    pub memory_mb: i64,
    pub cpus: f64,
    pub health_path: String,
    pub access_list_id: Option<i64>,
    pub stopped: bool,
    pub server_id: Option<i64>,
    pub current_deployment_id: Option<i64>,
    pub created_at: GoTime,
    pub updated_at: GoTime,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model").field("id", &self.id).field("name", &self.name).field("source", &self.source).finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
