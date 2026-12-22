//! Publishing deployments (uploads and builds), what else the builder and the apps manager ask of
//! the API, and starting the builder.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sea_orm::DbErr;

use super::{AppState, previews, sites};
use crate::apps;
use crate::builder::{self, Hooks};
use crate::store;

/// How many deployments are kept per site, so that a rollback is possible. The active one is
/// never deleted.
const KEEP_DEPLOYMENTS: usize = 10;
/// How many are kept per preview.
const KEEP_PREVIEW_DEPLOYMENTS: usize = 3;

const LOG_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

#[async_trait]
impl Hooks for AppState {
    /// Activates a new deployment and cleans up the old ones.
    async fn publish(&self, site_id: i64, deployment_id: i64) -> anyhow::Result<()> {
        // A preview is never activated: its latest deployment is always served.
        // A read that fails must not turn a preview into the production site.
        match self.store.get_deployment(site_id, deployment_id).await? {
            Some(dep) if !dep.preview.is_empty() => {
                self.apply().await?;
                let deps = self.store.preview_deployments(site_id, &dep.preview).await.unwrap_or_default();
                self.prune(deps.into_iter().skip(KEEP_PREVIEW_DEPLOYMENTS)).await;
            }
            _ => {
                sites::activate(self, site_id, deployment_id).await?;
                let deps = self.store.list_deployments(site_id).await.unwrap_or_default();
                self.prune(deps.into_iter().skip(KEEP_DEPLOYMENTS)).await;
            }
        }
        Ok(())
    }

    async fn status_url(&self, site: &store::Site, build: &store::Build, deployment_id: Option<i64>) -> String {
        previews::status_url(self, site, build, deployment_id).await
    }

    async fn on_finish(&self, build_id: i64) {
        self.on_build_finished(build_id).await
    }
}

#[async_trait]
impl apps::Hooks for AppState {
    async fn apply(&self) -> anyhow::Result<()> {
        AppState::apply(self).await
    }

    async fn on_finish(&self, deployment_id: i64) {
        self.on_app_deploy_finished(deployment_id).await
    }

    async fn on_job_failed(&self, app: &store::App, job: &store::AppJob, exit_code: i64) {
        // The inherent method (monitors.rs): inherent methods take precedence over the trait's.
        AppState::on_job_failed(self, app, job, exit_code).await
    }
}

impl AppState {
    /// Deletes old deployments. A failure doesn't undo the publication.
    async fn prune(&self, old: impl Iterator<Item = store::Deployment>) {
        for d in old {
            match self.store.delete_deployment(d.site_id, d.id).await {
                Ok(()) => sites::remove_files(self, d.site_id, d.id).await,
                Err(DbErr::RecordNotFound(_)) => {} // the active one: the store keeps it
                Err(e) => tracing::error!(deployment = d.id, "removing an old deployment: {e}"),
            }
        }
    }

    /// Starts the build queue and the daily pruning of old build logs.
    pub fn start_builds(&self) {
        let hooks: Arc<dyn Hooks> = Arc::new(self.clone());
        tokio::spawn(self.builds.clone().run(hooks));
        let dir = self.config.data_dir.join("builds");
        tokio::spawn(async move {
            let mut day = tokio::time::interval(Duration::from_secs(24 * 3600));
            loop {
                day.tick().await; // the first tick is immediate: prune at startup too
                let dir = dir.clone();
                let _ = tokio::task::spawn_blocking(move || builder::prune_logs(&dir, LOG_MAX_AGE)).await;
            }
        });
    }
}
