//! Remote servers, each running a Dockfly agent (Go's `store/servers.go`).

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};

use super::go_time::GoTime;
use super::users::must_affect;
use super::{Store, app, server};

/// A remote server. `token_hash` never serializes.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    pub id: i64,
    pub name: String,
    #[serde(skip)]
    pub token_hash: String,
    pub last_seen_at: Option<GoTime>,
    pub last_addr: String,
    pub version: String,
    pub created_at: GoTime,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("id", &self.id).field("name", &self.name).finish_non_exhaustive()
    }
}

impl From<server::Model> for Server {
    fn from(m: server::Model) -> Server {
        Server {
            id: m.id,
            name: m.name,
            token_hash: m.token_hash,
            last_seen_at: m.last_seen_at,
            last_addr: m.last_addr,
            version: m.version,
            created_at: m.created_at,
        }
    }
}

impl Store {
    pub async fn list_servers(&self) -> Result<Vec<Server>, DbErr> {
        let rows = server::Entity::find().order_by_asc(server::Column::Name).all(&self.db).await?;
        Ok(rows.into_iter().map(Server::from).collect())
    }

    pub async fn get_server(&self, id: i64) -> Result<Option<Server>, DbErr> {
        Ok(server::Entity::find_by_id(id).one(&self.db).await?.map(Server::from))
    }

    pub async fn server_by_token_hash(&self, hash: &str) -> Result<Option<Server>, DbErr> {
        let row = server::Entity::find().filter(server::Column::TokenHash.eq(hash)).one(&self.db).await?;
        Ok(row.map(Server::from))
    }

    /// Sets `id` and `created_at`. A name already in use is a unique-constraint error.
    pub async fn create_server(&self, s: &mut Server) -> Result<(), DbErr> {
        s.created_at = GoTime::now();
        let m = server::ActiveModel {
            name: Set(s.name.clone()),
            token_hash: Set(s.token_hash.clone()),
            last_seen_at: Set(s.last_seen_at),
            last_addr: Set(s.last_addr.clone()),
            version: Set(s.version.clone()),
            created_at: Set(s.created_at),
            ..Default::default()
        };
        s.id = m.insert(&self.db).await?.id;
        Ok(())
    }

    pub async fn set_server_token(&self, id: i64, hash: &str) -> Result<(), DbErr> {
        let res = server::Entity::update_many()
            .col_expr(server::Column::TokenHash, Expr::value(hash))
            .filter(server::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "server", id)
    }

    /// Records when and from where its agent connected.
    pub async fn server_seen(&self, id: i64, addr: &str, version: &str) -> Result<(), DbErr> {
        use server::Column;
        server::Entity::update_many()
            .col_expr(Column::LastSeenAt, Expr::value(GoTime::now().to_string()))
            .col_expr(Column::LastAddr, Expr::value(addr))
            .col_expr(Column::Version, Expr::value(version))
            .filter(Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    pub async fn delete_server(&self, id: i64) -> Result<(), DbErr> {
        let res = server::Entity::delete_by_id(id).exec(&self.db).await?;
        must_affect(res.rows_affected, "server", id)
    }

    /// How many apps run on the server.
    pub async fn count_server_apps(&self, id: i64) -> Result<i64, DbErr> {
        Ok(app::Entity::find().filter(app::Column::ServerId.eq(id)).count(&self.db).await? as i64)
    }
}
