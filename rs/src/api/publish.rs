//! What the builder asks of the API, and starting it. Task 10 fills in the hooks.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::AppState;
use crate::builder::{self, Hooks};
use crate::store;

const LOG_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

#[async_trait]
impl Hooks for AppState {
    async fn publish(&self, _site_id: i64, _deployment_id: i64) -> anyhow::Result<()> {
        anyhow::bail!("not implemented yet")
    }

    async fn status_url(&self, _site: &store::Site, _build: &store::Build, _deployment_id: Option<i64>) -> String {
        String::new()
    }

    async fn on_finish(&self, _build_id: i64) {}
}

impl AppState {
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
