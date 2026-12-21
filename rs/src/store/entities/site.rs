use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

/// Never prints its secrets.
#[derive(Clone, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "sites")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub name: String,
    /// JSON text, see `store::sites`.
    pub domains: String,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    pub spa: bool,
    pub previews: bool,
    pub access_list_id: Option<i64>,
    pub locations: String,
    pub active_deployment_id: Option<i64>,
    pub created_at: GoTime,
    pub updated_at: GoTime,
    pub git_connection_id: Option<i64>,
    pub repo: String,
    pub branch: String,
    pub root_dir: String,
    pub install_command: String,
    pub build_command: String,
    pub output_dir: String,
    pub build_image: String,
    pub build_env_enc: Option<Vec<u8>>,
    pub webhook_id: String,
    pub webhook_secret: String,
    pub deploy_hook: String,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model").field("id", &self.id).field("name", &self.name).field("repo", &self.repo).finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
