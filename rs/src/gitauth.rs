//! Opens the stored credentials into working providers (Go's `internal/gitauth`).
//! Task 7 fills in the bodies.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::gitprovider::Provider;
use crate::gitprovider::github_app::App;
use crate::secrets::SecretBox;
use crate::store::{self, Store};

/// What the builder needs from the resolver; tests pass their own.
#[async_trait]
pub trait Providers: Send + Sync {
    async fn provider(&self, conn: &store::GitConnection) -> Result<Arc<dyn Provider>>;
}

pub struct Resolver {
    #[allow(dead_code)] // Task 7 reads them
    store: Arc<Store>,
    #[allow(dead_code)]
    secrets: Arc<SecretBox>,
}

impl Resolver {
    pub fn new(store: Arc<Store>, secrets: Arc<SecretBox>) -> Resolver {
        Resolver { store, secrets }
    }

    /// The GitHub App with its secrets opened.
    pub fn app(&self, _app: &store::GitHubApp) -> Result<App> {
        anyhow::bail!("not implemented yet")
    }

    /// Drops what is cached for a connection (after it is deleted or its app changes).
    pub fn forget(&self, _conn_id: i64) {}
}

#[async_trait]
impl Providers for Resolver {
    async fn provider(&self, _conn: &store::GitConnection) -> Result<Arc<dyn Provider>> {
        anyhow::bail!("not implemented yet")
    }
}
