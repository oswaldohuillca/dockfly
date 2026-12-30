use sea_orm::entity::prelude::*;

use crate::store::go_time::GoTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "users")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique)]
    pub email: String,
    pub name: String,
    /// Empty until the invitation is accepted.
    pub password_hash: String,
    pub role: String,
    pub created_at: GoTime,
    /// Bumping it invalidates the older sessions.
    pub session_version: i64,
    /// `nonce || AES-256-GCM ciphertext` of the TOTP secret.
    pub totp_secret_enc: Option<Vec<u8>>,
    pub totp_enabled: bool,
    pub totp_last_step: i64,
    /// JSON array of SHA-256 hashes.
    pub recovery_codes: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
