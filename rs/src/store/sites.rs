//! Static sites and their deployments (Go's `store/sites.go`). JSON text columns hold Go's
//! compact `json.Marshal` output; `null` reads as an empty list.

use std::collections::HashMap;

use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait, Set};
use serde::{Deserialize, Serialize};

use super::go_time::GoTime;
use super::users::must_affect;
use super::{ProxyLocation, Store, deployment, site};

/// Source of a deployment made by a direct upload.
pub const SOURCE_UPLOAD: &str = "upload";
/// Sources of the deployments that come from a build.
pub const SOURCE_GITHUB: &str = "github";
pub const SOURCE_GITLAB: &str = "gitlab";

/// A static site. The git fields are flattened where Go embeds `SiteGit`, so the JSON key
/// order is Go's.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Site {
    pub id: i64,
    pub name: String,
    pub domains: Vec<String>,
    pub ssl: bool,
    pub force_https: bool,
    pub hsts: bool,
    /// Serves `index.html` for any path that does not exist.
    pub spa: bool,
    /// Builds the branches other than production on their own URL.
    pub previews: bool,
    pub access_list_id: Option<i64>,
    pub locations: Vec<ProxyLocation>,
    pub active_deployment_id: Option<i64>,
    pub created_at: GoTime,
    pub updated_at: GoTime,
    #[serde(flatten)]
    pub git: SiteGit,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_deployment: Option<Deployment>,
}

/// The build configuration of a site linked to a repository. An empty `repo` means the site
/// is only deployed by direct upload. The secrets never serialize and never print.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteGit {
    pub git_connection_id: Option<i64>,
    /// `user/repo` or `group/subgroup/project`.
    pub repo: String,
    pub branch: String,
    pub root_dir: String,
    pub install_command: String,
    pub build_command: String,
    pub output_dir: String,
    pub build_image: String,
    /// The build environment as JSON, sealed.
    #[serde(skip)]
    pub build_env_enc: Vec<u8>,
    pub webhook_id: String,
    #[serde(skip)]
    pub webhook_secret: String,
    /// The secret of the URL that triggers a build (`""` = no hook). Only `set_site_deploy_hook` writes it.
    #[serde(skip)]
    pub deploy_hook: String,
}

impl std::fmt::Debug for SiteGit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteGit")
            .field("git_connection_id", &self.git_connection_id)
            .field("repo", &self.repo)
            .field("branch", &self.branch)
            .finish_non_exhaustive()
    }
}

/// An immutable version of a site's files.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Deployment {
    pub id: i64,
    pub site_id: i64,
    pub source: String,
    pub file_count: i64,
    pub total_bytes: i64,
    pub created_at: GoTime,
    /// Only for deployments that come from a build.
    pub commit_sha: String,
    pub commit_message: String,
    pub branch: String,
    /// Identifies the branch (`""` = production).
    pub preview: String,
}

pub(super) fn dec<T: serde::de::DeserializeOwned>(s: &str) -> Result<Vec<T>, DbErr> {
    serde_json::from_str::<Option<Vec<T>>>(s).map(Option::unwrap_or_default).map_err(|e| DbErr::Json(e.to_string()))
}

pub(super) fn enc<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("plain structs serialize")
}

/// Empty bytes are stored as NULL, like Go's nil slice.
pub(super) fn blob(b: &[u8]) -> Option<Vec<u8>> {
    (!b.is_empty()).then(|| b.to_vec())
}

impl TryFrom<site::Model> for Site {
    type Error = DbErr;
    fn try_from(m: site::Model) -> Result<Self, DbErr> {
        Ok(Site {
            id: m.id,
            name: m.name,
            domains: dec(&m.domains)?,
            ssl: m.ssl,
            force_https: m.force_https,
            hsts: m.hsts,
            spa: m.spa,
            previews: m.previews,
            access_list_id: m.access_list_id,
            locations: dec(&m.locations)?,
            active_deployment_id: m.active_deployment_id,
            created_at: m.created_at,
            updated_at: m.updated_at,
            git: SiteGit {
                git_connection_id: m.git_connection_id,
                repo: m.repo,
                branch: m.branch,
                root_dir: m.root_dir,
                install_command: m.install_command,
                build_command: m.build_command,
                output_dir: m.output_dir,
                build_image: m.build_image,
                build_env_enc: m.build_env_enc.unwrap_or_default(),
                webhook_id: m.webhook_id,
                webhook_secret: m.webhook_secret,
                deploy_hook: m.deploy_hook,
            },
            active_deployment: None,
        })
    }
}

impl From<deployment::Model> for Deployment {
    fn from(m: deployment::Model) -> Self {
        Deployment {
            id: m.id,
            site_id: m.site_id,
            source: m.source,
            file_count: m.file_count,
            total_bytes: m.total_bytes,
            created_at: m.created_at,
            commit_sha: m.commit_sha,
            commit_message: m.commit_message,
            branch: m.branch,
            preview: m.preview,
        }
    }
}

/// The columns `update_site_git` owns: editing a site never touches them.
fn git_active(g: &SiteGit) -> site::ActiveModel {
    site::ActiveModel {
        git_connection_id: Set(g.git_connection_id),
        repo: Set(g.repo.clone()),
        branch: Set(g.branch.clone()),
        root_dir: Set(g.root_dir.clone()),
        install_command: Set(g.install_command.clone()),
        build_command: Set(g.build_command.clone()),
        output_dir: Set(g.output_dir.clone()),
        build_image: Set(g.build_image.clone()),
        build_env_enc: Set(blob(&g.build_env_enc)),
        webhook_id: Set(g.webhook_id.clone()),
        webhook_secret: Set(g.webhook_secret.clone()),
        ..Default::default()
    }
}

impl Store {
    /// Attaches `active_deployment` to each site that has one.
    async fn with_active(&self, rows: Vec<site::Model>) -> Result<Vec<Site>, DbErr> {
        let ids: Vec<i64> = rows.iter().filter_map(|r| r.active_deployment_id).collect();
        let mut deps: HashMap<i64, Deployment> = if ids.is_empty() {
            HashMap::new()
        } else {
            let rows = deployment::Entity::find().filter(deployment::Column::Id.is_in(ids)).all(&self.db).await?;
            rows.into_iter().map(|d| (d.id, d.into())).collect()
        };
        rows.into_iter()
            .map(|r| {
                let dep = r.active_deployment_id.and_then(|i| deps.remove(&i));
                let mut s = Site::try_from(r)?;
                s.active_deployment = dep;
                Ok(s)
            })
            .collect()
    }

    pub async fn list_sites(&self) -> Result<Vec<Site>, DbErr> {
        let rows = site::Entity::find().order_by_asc(site::Column::Id).all(&self.db).await?;
        self.with_active(rows).await
    }

    pub async fn get_site(&self, id: i64) -> Result<Option<Site>, DbErr> {
        let rows = site::Entity::find_by_id(id).all(&self.db).await?;
        Ok(self.with_active(rows).await?.pop())
    }

    /// Sets `id`, `created_at` and `updated_at`. The git columns and the active deployment
    /// keep their defaults.
    pub async fn create_site(&self, s: &mut Site) -> Result<(), DbErr> {
        s.created_at = GoTime::now();
        s.updated_at = s.created_at;
        let a = site::ActiveModel {
            name: Set(s.name.clone()),
            domains: Set(enc(&s.domains)),
            ssl: Set(s.ssl),
            force_https: Set(s.force_https),
            hsts: Set(s.hsts),
            spa: Set(s.spa),
            previews: Set(s.previews),
            access_list_id: Set(s.access_list_id),
            locations: Set(enc(&s.locations)),
            created_at: Set(s.created_at),
            updated_at: Set(s.updated_at),
            ..Default::default()
        };
        s.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    /// Saves the editable configuration and stamps `updated_at`. The active deployment is only
    /// changed by `set_active_deployment` and the git columns by `update_site_git`, so an
    /// edit cannot clobber either.
    pub async fn update_site(&self, s: &mut Site) -> Result<(), DbErr> {
        s.updated_at = GoTime::now();
        let a = site::ActiveModel {
            name: Set(s.name.clone()),
            domains: Set(enc(&s.domains)),
            ssl: Set(s.ssl),
            force_https: Set(s.force_https),
            hsts: Set(s.hsts),
            spa: Set(s.spa),
            previews: Set(s.previews),
            access_list_id: Set(s.access_list_id),
            locations: Set(enc(&s.locations)),
            updated_at: Set(s.updated_at),
            ..Default::default()
        };
        let res = site::Entity::update_many().set(a).filter(site::Column::Id.eq(s.id)).exec(&self.db).await?;
        must_affect(res.rows_affected, "site", s.id)
    }

    /// Saves (or, with an empty `SiteGit`, clears) a site's build configuration.
    pub async fn update_site_git(&self, id: i64, g: &SiteGit) -> Result<(), DbErr> {
        let mut a = git_active(g);
        a.updated_at = Set(GoTime::now());
        let res = site::Entity::update_many().set(a).filter(site::Column::Id.eq(id)).exec(&self.db).await?;
        must_affect(res.rows_affected, "site", id)
    }

    /// Saves (or, with `""`, clears) the deploy hook secret.
    pub async fn set_site_deploy_hook(&self, id: i64, token: &str) -> Result<(), DbErr> {
        let res = site::Entity::update_many()
            .col_expr(site::Column::DeployHook, Expr::value(token))
            .filter(site::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "site", id)
    }

    /// An empty token matches nothing.
    pub async fn get_site_by_deploy_hook(&self, token: &str) -> Result<Option<Site>, DbErr> {
        if token.is_empty() {
            return Ok(None);
        }
        site::Entity::find().filter(site::Column::DeployHook.eq(token)).one(&self.db).await?.map(TryInto::try_into).transpose()
    }

    pub async fn delete_site(&self, id: i64) -> Result<(), DbErr> {
        must_affect(site::Entity::delete_by_id(id).exec(&self.db).await?.rows_affected, "site", id)
    }

    pub async fn set_active_deployment(&self, site_id: i64, deployment_id: Option<i64>) -> Result<(), DbErr> {
        let mut update = site::Entity::update_many()
            .col_expr(site::Column::ActiveDeploymentId, Expr::value(deployment_id))
            .col_expr(site::Column::UpdatedAt, Expr::value(GoTime::now().to_string()))
            .filter(site::Column::Id.eq(site_id));
        // Checked in the same statement, so a deployment that a cleanup just deleted is never set.
        if let Some(id) = deployment_id {
            let exists = deployment::Entity::find()
                .filter(deployment::Column::Id.eq(id))
                .filter(deployment::Column::SiteId.eq(site_id))
                .select_only()
                .column(deployment::Column::Id);
            update = update.filter(Expr::exists(exists.into_query()));
        }
        let res = update.exec(&self.db).await?;
        must_affect(res.rows_affected, "site", site_id)
    }

    /// The production deployments (previews excluded), newest first.
    pub async fn list_deployments(&self, site_id: i64) -> Result<Vec<Deployment>, DbErr> {
        self.deployments_where(deployment::Column::SiteId.eq(site_id).and(deployment::Column::Preview.eq(""))).await
    }

    /// The most recent deployment of each preview of the site.
    pub async fn list_previews(&self, site_id: i64) -> Result<Vec<Deployment>, DbErr> {
        self.deployments_where(
            deployment::Column::SiteId
                .eq(site_id)
                .and(deployment::Column::Preview.ne(""))
                .and(Expr::cust_with_values(
                    "id IN (SELECT MAX(id) FROM deployments WHERE site_id = ? AND preview <> '' GROUP BY preview)",
                    [site_id],
                )),
        )
        .await
    }

    /// Every deployment of one preview, newest first.
    pub async fn preview_deployments(&self, site_id: i64, preview: &str) -> Result<Vec<Deployment>, DbErr> {
        self.deployments_where(deployment::Column::SiteId.eq(site_id).and(deployment::Column::Preview.eq(preview))).await
    }

    async fn deployments_where(&self, cond: sea_orm::sea_query::SimpleExpr) -> Result<Vec<Deployment>, DbErr> {
        let rows = deployment::Entity::find().filter(cond).order_by_desc(deployment::Column::Id).all(&self.db).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub async fn get_deployment(&self, site_id: i64, id: i64) -> Result<Option<Deployment>, DbErr> {
        let q = deployment::Entity::find_by_id(id).filter(deployment::Column::SiteId.eq(site_id));
        Ok(q.one(&self.db).await?.map(Into::into))
    }

    /// Sets `id` and `created_at`.
    pub async fn create_deployment(&self, d: &mut Deployment) -> Result<(), DbErr> {
        d.created_at = GoTime::now();
        let a = deployment::ActiveModel {
            site_id: Set(d.site_id),
            source: Set(d.source.clone()),
            file_count: Set(d.file_count),
            total_bytes: Set(d.total_bytes),
            created_at: Set(d.created_at),
            commit_sha: Set(d.commit_sha.clone()),
            commit_message: Set(d.commit_message.clone()),
            branch: Set(d.branch.clone()),
            preview: Set(d.preview.clone()),
            ..Default::default()
        };
        d.id = a.insert(&self.db).await?.id;
        Ok(())
    }

    /// Never deletes the active one, which counts as not found. The condition goes in the statement
    /// itself, so that a simultaneous activation can't slip in between.
    pub async fn delete_deployment(&self, site_id: i64, id: i64) -> Result<(), DbErr> {
        let active = site::Entity::find().filter(site::Column::ActiveDeploymentId.eq(id)).select_only().column(site::Column::Id);
        let res = deployment::Entity::delete_many()
            .filter(Expr::exists(active.into_query()).not())
            .filter(deployment::Column::Id.eq(id))
            .filter(deployment::Column::SiteId.eq(site_id))
            .exec(&self.db)
            .await?;
        must_affect(res.rows_affected, "deployment", id)
    }
}
