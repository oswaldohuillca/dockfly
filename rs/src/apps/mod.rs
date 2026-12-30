//! Long-running app containers: deploys, lifecycle, the console and scheduled jobs (Go's
//! `internal/apps`).

/// Logs are informational: like Go, a full disk does not fail the deploy.
macro_rules! say {
    ($log:expr, $($arg:tt)*) => { let _ = writeln!($log, $($arg)*); };
}

pub mod compose;
pub mod cron;
pub mod deploy;
pub mod jobs;
pub mod lifecycle;

use std::collections::hash_map::{Entry, HashMap};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use sea_orm::DbErr;
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::docker::Docker;
use crate::dockerproxy;
use crate::gitauth::Providers;
use crate::gitprovider::Commit;
use crate::secrets::SecretBox;
use crate::store::{self, Store};

pub use compose::compose_project;
pub use cron::Schedule;
pub use jobs::ExecError;
pub use lifecycle::split_command;

/// Labels of the app containers.
pub const LABEL_APP: &str = "dockfly.app";
pub const LABEL_DEPLOYMENT: &str = "dockfly.app.deployment";

const QUEUE_SIZE: usize = 256;
pub(crate) const NO_DOCKER: &str = "Docker is not available: mount /var/run/docker.sock";

/// Why an app has no Docker: its server is offline, or the panel has none.
pub(crate) fn no_docker(app: &store::App) -> &'static str {
    if app.server_id.is_some() { "The server is not connected" } else { NO_DOCKER }
}

pub struct Config {
    pub store: Arc<Store>,
    /// The local Docker; `None` without one.
    pub docker: Option<Docker>,
    pub secrets: Arc<SecretBox>,
    pub providers: Arc<dyn Providers>,
    pub log_dir: PathBuf,
    /// Dockfly's network: the proxy and the apps meet there.
    pub network: String,
    /// The least-privilege Docker proxy the Compose helper talks to, when there is one. Moved into
    /// the manager by `new`: read it with `compose_proxy()`.
    pub compose_proxy: Option<Arc<dockerproxy::Proxy>>,
    /// Dockfly's own container, which joins the internal network of every Compose run. Moved like
    /// `compose_proxy`.
    pub self_container: String,
    /// The Docker socket's path on the host, which the Compose helper mounts without the proxy.
    pub host_docker_socket: String,
    /// The remote servers' Docker, network and probe; `None` when there are none.
    pub remote: Option<Arc<dyn Remote>>,
}

/// What an app on a remote server needs from its server (through the agent's tunnel).
#[async_trait]
pub trait Remote: Send + Sync {
    /// The server's Docker; `None` when it is not connected.
    fn docker(&self, server: i64) -> Option<Docker>;
    /// The Dockfly network on the server.
    fn network(&self, server: i64) -> String;
    /// What `probe::ready(hostport, path)` would say if run on the server: the apps' addresses are
    /// only reachable there.
    async fn probe(&self, server: i64, hostport: &str, path: &str) -> bool;
}

/// What the API provides to the apps manager.
#[async_trait]
pub trait Hooks: Send + Sync {
    /// Regenerates the routes.
    async fn apply(&self) -> anyhow::Result<()>;
    /// Called when each deployment finishes (notifications).
    async fn on_finish(&self, deployment_id: i64);
    /// Called when a scheduled job ends badly.
    async fn on_job_failed(&self, app: &store::App, job: &store::AppJob, exit_code: i64);
}

pub struct Manager {
    cfg: Config,
    /// The Compose proxy and Dockfly's container, set at startup (Go's `SetComposeProxy`).
    compose: RwLock<(Option<Arc<dockerproxy::Proxy>>, String)>,
    /// Set by `run` (or `set_hooks`): the API's side.
    hooks: OnceLock<Arc<dyn Hooks>>,
    queue: mpsc::Sender<i64>,
    /// The other end of `queue`, read by the single worker.
    waiting: AsyncMutex<mpsc::Receiver<i64>>,
    /// What stops each running deployment.
    running: Mutex<HashMap<i64, CancellationToken>>,
    /// How many deployments run right now (`running`'s size), for `shutdown` to wait on.
    active: watch::Sender<usize>,
    /// Set by `shutdown`: no deployment starts any more, and the one cut ends as failed (Go's
    /// cancelled context), not as canceled by the user.
    stopping: CancellationToken,
    /// One operation at a time per app.
    app_locks: Mutex<HashMap<i64, Arc<AsyncMutex<()>>>>,
    /// Scheduled jobs running right now.
    jobs: Mutex<HashSet<i64>>,
}

impl Manager {
    pub fn new(mut cfg: Config) -> Manager {
        let (queue, waiting) = mpsc::channel(QUEUE_SIZE);
        let compose = (cfg.compose_proxy.take(), std::mem::take(&mut cfg.self_container));
        Manager {
            cfg,
            compose: RwLock::new(compose),
            hooks: OnceLock::new(),
            queue,
            waiting: AsyncMutex::new(waiting),
            running: Mutex::default(),
            active: watch::Sender::new(0),
            stopping: CancellationToken::new(),
            app_locks: Mutex::default(),
            jobs: Mutex::default(),
        }
    }

    /// Enables the socket proxy for the Compose helper. Called at startup, before `run`.
    pub fn set_compose_proxy(&self, proxy: Arc<dockerproxy::Proxy>, self_container: String) {
        *self.compose.write().unwrap() = (Some(proxy), self_container);
    }

    /// The Compose proxy, if any, and Dockfly's own container.
    pub fn compose_proxy(&self) -> (Option<Arc<dockerproxy::Proxy>>, String) {
        self.compose.read().unwrap().clone()
    }

    /// Gives the manager the API's hooks. `run` does it; only the first call counts.
    pub fn set_hooks(&self, hooks: Arc<dyn Hooks>) {
        let _ = self.hooks.set(hooks);
    }

    /// The Docker where the app runs: the local one, or its server's. `None` when there is none
    /// (an app on a server is never run on the local Docker).
    pub fn docker_for(&self, app: &store::App) -> Option<Docker> {
        match app.server_id {
            None => self.cfg.docker.clone(),
            Some(id) => self.cfg.remote.as_ref().and_then(|r| r.docker(id)),
        }
    }

    /// The Dockfly network the app goes into: its server's one.
    pub fn network_for(&self, app: &store::App) -> String {
        match (app.server_id, &self.cfg.remote) {
            (Some(id), Some(r)) => r.network(id),
            _ => self.cfg.network.clone(),
        }
    }

    pub fn log_path(&self, deployment_id: i64) -> PathBuf {
        self.cfg.log_dir.join(format!("app-{deployment_id}.log"))
    }

    /// Regenerates the routes; a no-op until the hooks are set.
    pub(super) async fn apply(&self) -> Result<()> {
        match self.hooks.get() {
            Some(h) => h.apply().await,
            None => Ok(()),
        }
    }

    async fn lock_app(&self, id: i64) -> OwnedMutexGuard<()> {
        let l = self.app_locks.lock().unwrap().entry(id).or_default().clone();
        l.lock_owned().await
    }

    /// Runs the deploy queue until the process ends. First it cleans up what a restart in the
    /// middle of a deploy left behind and queues the deployments that were waiting.
    pub async fn run(self: Arc<Self>, hooks: Arc<dyn Hooks>) {
        self.set_hooks(hooks.clone());
        if let Err(e) = tokio::fs::create_dir_all(&self.cfg.log_dir).await {
            tracing::error!("creating the log directory: {e}");
        }
        let queued = self.recover().await;
        // The worker already runs while the queue fills: there may be more than it holds.
        let requeue = async {
            for id in queued {
                let _ = self.queue.send(id).await;
            }
        };
        tokio::join!(requeue, self.work(&hooks));
    }

    /// Marks the deployments a restart cut short as failed, removes their containers and starts
    /// the current one again (a deploy with volumes stops it first). Returns the queued ones.
    async fn recover(&self) -> Vec<i64> {
        let st = &self.cfg.store;
        for d in st.list_app_deployments_by_status(store::DEPLOY_RUNNING).await.unwrap_or_default() {
            let _ = st.finish_app_deployment(d.id, store::DEPLOY_FAILED, "interrupted by a Dockfly restart").await;
            let Ok(Some(app)) = st.get_app(d.app_id).await else { continue };
            let Some(dc) = self.docker_for(&app) else { continue };
            if !d.container.is_empty() {
                let _ = dc.remove_container(&d.container).await;
            }
            // Already running: Docker answers 304 and nothing happens.
            if let Some(cur) = app.current.as_ref().filter(|c| !app.stopped && !c.container.is_empty() && c.container != d.container) {
                let _ = dc.start_container(&cur.container).await;
            }
        }
        let queued = st.list_app_deployments_by_status(store::DEPLOY_QUEUED).await.unwrap_or_default();
        queued.into_iter().map(|d| d.id).collect()
    }

    /// The single worker: one deployment at a time, as in Go.
    async fn work(self: &Arc<Self>, hooks: &Arc<dyn Hooks>) {
        loop {
            let Some(id) = self.waiting.lock().await.recv().await else { return };
            let canceled = CancellationToken::new();
            {
                let mut running = self.running.lock().unwrap();
                // Under the lock `shutdown` takes: a deployment either starts before it, and is
                // cancelled and waited for, or not at all (it stays queued for the next start).
                if self.stopping.is_cancelled() {
                    return;
                }
                match running.entry(id) {
                    // Queued by the recovery and by an enqueue at the same time.
                    Entry::Occupied(_) => continue,
                    Entry::Vacant(e) => e.insert(canceled.clone()),
                };
                self.active.send_replace(running.len());
            }
            // In a task of its own, so that a panic does not take the worker with it.
            if let Err(e) = tokio::spawn(self.clone().run_deployment(id, hooks.clone(), canceled)).await {
                tracing::error!(deployment = id, "the deployment crashed: {e}");
                let _ = self.cfg.store.finish_app_deployment(id, store::DEPLOY_FAILED, "internal error").await;
            }
            let mut running = self.running.lock().unwrap();
            running.remove(&id);
            self.active.send_replace(running.len());
            drop(running);
        }
    }

    /// Stops the queue, cancels the running deployment and waits until it has ended and been
    /// recorded, as Go's `wg.Wait()`. Those still queued are deployed at the next start.
    pub async fn shutdown(&self) {
        {
            let running = self.running.lock().unwrap();
            self.stopping.cancel();
            running.values().for_each(CancellationToken::cancel);
        }
        let _ = self.active.subscribe().wait_for(|n| *n == 0).await;
    }

    /// Queues a deployment. With `image` not empty that image is reused without building (a
    /// rollback to an earlier version).
    pub async fn enqueue(&self, app_id: i64, trigger: &str, commit: Commit, image: &str) -> Result<store::AppDeployment> {
        let st = self.cfg.store.clone();
        let app = st.get_app(app_id).await?.ok_or_else(|| anyhow!(DbErr::RecordNotFound(format!("app {app_id}"))))?;
        if self.docker_for(&app).is_none() {
            bail!(no_docker(&app));
        }
        let mut d = store::AppDeployment {
            app_id,
            status: store::DEPLOY_QUEUED.into(),
            trigger: trigger.into(),
            commit_sha: commit.sha,
            commit_message: commit.message,
            image: image.into(),
            ..Default::default()
        };
        let queue = self.queue.clone();
        // A client that disconnects must not leave a row that nobody deploys.
        tokio::spawn(async move {
            st.create_app_deployment(&mut d).await?;
            let _ = st.supersede_queued_app(app_id, d.id).await;
            if queue.try_send(d.id).is_err() {
                let _ = st.finish_app_deployment(d.id, store::DEPLOY_FAILED, "the deployment queue is full").await;
                bail!("the deployment queue is full");
            }
            Ok(d)
        })
        .await?
    }

    /// Stops a running deployment or takes it out of the queue.
    pub async fn cancel(&self, deployment_id: i64) -> Result<()> {
        if self.stop_deployment(deployment_id) {
            return Ok(());
        }
        if !self.cfg.store.finish_app_deployment(deployment_id, store::DEPLOY_CANCELED, "canceled").await? {
            bail!("the deployment has already finished");
        }
        // The worker may have picked it up in the meantime.
        self.stop_deployment(deployment_id);
        Ok(())
    }

    fn stop_deployment(&self, id: i64) -> bool {
        self.running.lock().unwrap().get(&id).inspect(|c| c.cancel()).is_some()
    }
}

/// What a command run in an app's container leaves behind.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ExecResult {
    pub exit_code: i64,
    pub output: String,
    pub truncated: bool,
    /// The image has no sh: the command ran directly, with no pipes, quotes or variables.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_shell: bool,
}

/// An app's environment variables, opened. Never logged.
pub fn env(secrets: &SecretBox, app: &store::App) -> Result<BTreeMap<String, String>> {
    if app.env_enc.is_empty() {
        return Ok(BTreeMap::new());
    }
    let raw = secrets.open(&app.env_enc)?;
    // serde's error quotes the values.
    let env: Option<_> = serde_json::from_slice(&raw).map_err(|_| anyhow!("invalid JSON"))?;
    Ok(env.unwrap_or_default())
}

/// The container name of a deployment. Each has its own: during a zero-downtime deploy the old and
/// the new coexist.
pub fn container_name(app: &store::App, deployment_id: i64) -> String {
    format!("dockfly-app-{}-{deployment_id}", app.name)
}

/// The Docker volume behind an app volume, kept across deployments: the data lives there.
pub fn volume_name(app: &store::App, volume: &store::AppVolume) -> String {
    format!("dockfly-app-{}-{}", app.name, volume.name)
}

/// Go's `Duration.String` for whole seconds (`0s`, `45s`, `2m0s`, `1h0m3s`).
pub(crate) fn go_secs(s: u64) -> String {
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, sec) => format!("{sec}s"),
        (0, m, sec) => format!("{m}m{sec}s"),
        (h, m, sec) => format!("{h}h{m}m{sec}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitauth::Resolver;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeRemote(AtomicUsize);

    #[async_trait]
    impl Remote for FakeRemote {
        fn docker(&self, server: i64) -> Option<Docker> {
            self.0.fetch_add(1, Ordering::SeqCst);
            // Lazy: nothing is dialed until a request.
            (server == 2).then(|| Docker::connect("tcp://127.0.0.1:1").unwrap())
        }
        fn network(&self, server: i64) -> String {
            format!("net-{server}")
        }
        async fn probe(&self, _: i64, _: &str, _: &str) -> bool {
            true
        }
    }

    /// A manager with a local Docker (or none) and the given remote.
    async fn manager(local: bool, remote: Option<Arc<dyn Remote>>) -> (Manager, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
        let secrets = Arc::new(SecretBox::new(&[7; 32]).unwrap());
        let m = Manager::new(Config {
            store: store.clone(),
            docker: local.then(|| Docker::connect("tcp://127.0.0.1:2").unwrap()),
            secrets: secrets.clone(),
            providers: Arc::new(Resolver::new(store, secrets)),
            log_dir: dir.path().join("builds"),
            network: "dockfly".into(),
            compose_proxy: None,
            self_container: String::new(),
            host_docker_socket: "/var/run/docker.sock".into(),
            remote,
        });
        (m, dir)
    }

    fn on(server: Option<i64>) -> store::App {
        store::App { server_id: server, ..Default::default() }
    }

    #[tokio::test]
    async fn docker_for_uses_the_remote() {
        let remote = Arc::new(FakeRemote(AtomicUsize::new(0)));
        // No local Docker: an answer can only be the remote's.
        let (m, _dir) = manager(false, Some(remote.clone())).await;
        assert!(m.docker_for(&on(Some(2))).is_some());
        assert_eq!(remote.0.load(Ordering::SeqCst), 1);
        // A server that is not connected has no Docker.
        assert!(m.docker_for(&on(Some(3))).is_none());
        // An app on the panel's own server never asks the remote.
        assert!(m.docker_for(&on(None)).is_none());
        assert_eq!(remote.0.load(Ordering::SeqCst), 2);
        let (m, _dir) = manager(true, Some(remote.clone())).await;
        assert!(m.docker_for(&on(None)).is_some());
        assert_eq!(remote.0.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn network_for_is_the_servers() {
        let (m, _dir) = manager(true, Some(Arc::new(FakeRemote(AtomicUsize::new(0))))).await;
        assert_eq!(m.network_for(&on(Some(2))), "net-2");
        assert_eq!(m.network_for(&on(None)), "dockfly");
    }

    #[tokio::test]
    async fn no_remote_means_none() {
        let (m, _dir) = manager(true, None).await;
        assert!(m.docker_for(&on(Some(2))).is_none());
        assert!(m.docker_for(&on(None)).is_some());
        assert_eq!(m.network_for(&on(Some(2))), "dockfly");
    }

    #[test]
    fn durations_like_go() {
        for (s, want) in [(0, "0s"), (45, "45s"), (60, "1m0s"), (120, "2m0s"), (65, "1m5s"), (3603, "1h0m3s")] {
            assert_eq!(go_secs(s), want);
        }
    }
}
