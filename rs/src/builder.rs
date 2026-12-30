//! The build queue and publishing (Go's `internal/builder`).
//!
//! A site with no install and no build command is published straight from the repository; the
//! others are built by the `ContainerBuild` (Docker).

use std::collections::BTreeMap;
use std::collections::hash_map::{Entry, HashMap};
use std::fs::File;
use std::io::{self, Read, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use flate2::bufread::MultiGzDecoder;
use futures_util::future::join_all;
use futures_util::{FutureExt, StreamExt, TryStreamExt};
use sea_orm::DbErr;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio_util::io::{StreamReader, SyncIoBridge};
use tokio_util::sync::CancellationToken;

use crate::gitauth::Providers;
use crate::gitprovider::http::network_error;
use crate::gitprovider::{Commit, Provider, State, Status};
use crate::pages::{Staging, Storage};
use crate::secrets::SecretBox;
use crate::store::{self, Store};

const MAX_LOG_BYTES: usize = 5 << 20;
const QUEUE_SIZE: usize = 256;
/// The free disk space needed to start a build.
const MIN_BUILD_FREE_BYTES: u64 = 2 << 30;
const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
/// A database error must not leave a build unfinished: only a restart would pick it up again.
const DB_ATTEMPTS: u32 = 5;
const DB_PAUSE: Duration = Duration::from_secs(1);

/// What the API provides to the builder.
#[async_trait]
pub trait Hooks: Send + Sync {
    /// Activates a freshly created deployment.
    async fn publish(&self, site_id: i64, deployment_id: i64) -> anyhow::Result<()>;
    /// The link of the commit status: the published site on success, the panel otherwise.
    async fn status_url(&self, site: &store::Site, build: &store::Build, deployment_id: Option<i64>) -> String;
    /// Called when each build finishes.
    async fn on_finish(&self, build_id: i64);
}

/// The Docker half of a build: runs the install and build commands in a container.
#[async_trait]
pub trait ContainerBuild: Send + Sync {
    /// Cleans up what a previous run left behind.
    async fn recover(&self);
    /// Returns the staging folder with the output. On an error it drops the folder itself, off the
    /// async threads (deleting it blocks).
    async fn build(&self, job: ContainerJob<'_>) -> anyhow::Result<Staging>;
    async fn clear_cache(&self, site_id: i64) -> anyhow::Result<()>;
}

/// One build handed to a `ContainerBuild`.
pub struct ContainerJob<'a> {
    pub site: &'a store::Site,
    pub build: &'a store::Build,
    pub commit: &'a Commit,
    pub provider: &'a dyn Provider,
    pub env: BTreeMap<String, String>,
    pub staging: Staging,
    pub log: &'a mut CappedWriter,
    /// The user canceled the build or its time ran out. The builder waits for `build` to return,
    /// so that it can clean up: it must stop soon after this fires.
    pub cancel: CancellationToken,
}

/// The build log: it stops growing at `MAX_LOG_BYTES`, so that a very noisy build cannot fill up
/// the disk.
pub struct CappedWriter {
    file: File,
    remaining: usize,
    truncated: bool,
}

impl CappedWriter {
    pub fn new(file: File) -> CappedWriter {
        CappedWriter { file, remaining: MAX_LOG_BYTES, truncated: false }
    }
}

impl Write for CappedWriter {
    /// Accepts everything, also what it drops.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.remaining > 0 {
            let kept = &buf[..buf.len().min(self.remaining)];
            self.remaining -= kept.len();
            self.file.write_all(kept)?;
        } else if !self.truncated {
            self.truncated = true;
            self.file.write_all("\n… log truncated: maximum size reached\n".as_bytes())?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct BuilderConfig {
    pub store: Arc<Store>,
    pub secrets: Arc<SecretBox>,
    pub providers: Arc<dyn Providers>,
    pub pages: Arc<Storage>,
    pub log_dir: PathBuf,
    pub timeout: Duration,
    pub concurrency: usize,
    /// The builds with commands; `None` without Docker.
    pub container: Option<Arc<dyn ContainerBuild>>,
}

pub struct Manager {
    config: BuilderConfig,
    queue: mpsc::Sender<i64>,
    /// The other end of `queue`, shared by the workers.
    waiting: AsyncMutex<mpsc::Receiver<i64>>,
    /// What stops each running build.
    running: Mutex<HashMap<i64, CancellationToken>>,
    /// Stops the queue and interrupts the running builds, at shutdown.
    shutdown: CancellationToken,
    /// How many builds the workers are running.
    active: watch::Sender<usize>,
}

/// Logs are informational: like Go, a full disk does not fail the build.
macro_rules! say {
    ($log:expr, $($arg:tt)*) => { let _ = writeln!($log, $($arg)*); };
}

impl Manager {
    pub fn new(config: BuilderConfig) -> Manager {
        let (queue, waiting) = mpsc::channel(QUEUE_SIZE);
        Manager {
            config,
            queue,
            waiting: AsyncMutex::new(waiting),
            running: Mutex::default(),
            shutdown: CancellationToken::new(),
            active: watch::Sender::new(0),
        }
    }

    /// Stops the queue and waits for the running builds, which end as interrupted (failed, as in
    /// Go). Those left in the queue are picked up again at the next start.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        for canceled in self.running.lock().unwrap().values() {
            canceled.cancel();
        }
        let _ = self.active.subscribe().wait_for(|n| *n == 0).await;
    }

    /// Runs the queue until the process ends. First it recovers the state left by a restart:
    /// builds that were running are marked as failed and those that waited are queued again.
    pub async fn run(self: Arc<Self>, hooks: Arc<dyn Hooks>) {
        if let Err(e) = tokio::fs::create_dir_all(&self.config.log_dir).await {
            tracing::error!("creating the log directory: {e}");
        }
        let queued = self.recover().await.unwrap_or_else(|e| {
            tracing::error!("recovering builds: {e}");
            vec![]
        });
        // The workers already run while the queue fills: there may be more builds than it holds.
        let requeue = async {
            for b in queued {
                let _ = self.queue.send(b.id).await;
            }
        };
        tokio::join!(requeue, join_all((0..self.config.concurrency.max(1)).map(|_| self.work(&hooks))));
    }

    /// Returns the builds that were waiting.
    async fn recover(&self) -> Result<Vec<store::Build>> {
        let st = &self.config.store;
        for b in st.list_builds_by_status(store::BUILD_RUNNING).await? {
            finish(st, b.id, store::BUILD_FAILED, "interrupted by a Dockfly restart", None).await;
        }
        if let Some(c) = &self.config.container {
            c.recover().await;
        }
        Ok(st.list_builds_by_status(store::BUILD_QUEUED).await?)
    }

    async fn work(self: &Arc<Self>, hooks: &Arc<dyn Hooks>) {
        loop {
            let next = tokio::select! {
                biased;
                () = self.shutdown.cancelled() => None,
                id = async { self.waiting.lock().await.recv().await } => id,
            };
            let Some(id) = next else { return };
            let canceled = CancellationToken::new();
            match self.running.lock().unwrap().entry(id) {
                // Enqueued during the recovery, which also found it in the database.
                Entry::Occupied(_) => continue,
                Entry::Vacant(e) => e.insert(canceled.clone()),
            };
            // Counted before the check, so that `shutdown` either waits for it or it does not start.
            self.active.send_modify(|n| *n += 1);
            if self.shutdown.is_cancelled() {
                self.running.lock().unwrap().remove(&id);
                self.active.send_modify(|n| *n -= 1);
                return;
            }
            // In a task of its own, so that a panic in a hook does not take the worker with it.
            if let Err(e) = tokio::spawn(self.clone().run_build(id, hooks.clone(), canceled)).await {
                tracing::error!(build = id, "the build crashed: {e}");
                finish(&self.config.store, id, store::BUILD_FAILED, "internal error", None).await;
            }
            self.running.lock().unwrap().remove(&id);
            self.active.send_modify(|n| *n -= 1);
        }
    }

    /// Creates a build and queues it. Builds already waiting for the same site (and the same
    /// preview) are canceled: only the newest commit is worth building. An empty preview means a
    /// production build.
    pub async fn enqueue(&self, site_id: i64, trigger: &str, branch: &str, preview: &str, commit: Commit) -> Result<store::Build> {
        let mut b = store::Build {
            site_id,
            status: store::BUILD_QUEUED.into(),
            trigger: trigger.into(),
            branch: branch.into(),
            preview: preview.into(),
            commit_sha: commit.sha,
            commit_message: commit.message,
            ..Default::default()
        };
        let (st, queue) = (self.config.store.clone(), self.queue.clone());
        // A client that disconnects must not leave a row that nobody builds.
        tokio::spawn(async move {
            st.create_build(&mut b).await?;
            if queue.try_send(b.id).is_err() {
                finish(&st, b.id, store::BUILD_FAILED, "the build queue is full", None).await;
                bail!("the build queue is full; try again in a few minutes");
            }
            // Only now that this one will be built: with a full queue, the earlier one still is.
            if let Err(e) = st.supersede_queued(site_id, b.id).await {
                tracing::error!(site = site_id, "canceling earlier builds: {e}");
            }
            Ok(b)
        })
        .await?
    }

    /// Stops a running build or takes it out of the queue.
    pub async fn cancel(&self, build_id: i64) -> Result<()> {
        if self.stop(build_id) {
            return Ok(());
        }
        if !self.config.store.finish_build(build_id, store::BUILD_CANCELED, "canceled", None).await? {
            bail!("the build already finished");
        }
        // A worker may have picked it up in the meantime.
        self.stop(build_id);
        Ok(())
    }

    fn stop(&self, build_id: i64) -> bool {
        self.running.lock().unwrap().get(&build_id).inspect(|c| c.cancel()).is_some()
    }

    pub fn log_path(&self, build_id: i64) -> PathBuf {
        self.config.log_dir.join(format!("{build_id}.log"))
    }

    /// Drops the site's build cache: the container builder's, or nothing without one.
    pub async fn clear_cache(&self, site_id: i64) -> Result<()> {
        match &self.config.container {
            Some(c) => c.clear_cache(site_id).await,
            None => Ok(()),
        }
    }

    async fn run_build(self: Arc<Self>, id: i64, hooks: Arc<dyn Hooks>, canceled: CancellationToken) {
        let st = &self.config.store;
        let fail = async |message: String| finish(st, id, store::BUILD_FAILED, &message, None).await;
        match retry(id, "starting the build", || st.mark_build_started(id)).await {
            Ok(true) => {}
            Ok(false) => return, // canceled while it waited in the queue
            Err(e) => return fail(format!("could not start the build: {e}")).await,
        }
        // A build can write GiBs, so it does not start if the disk is nearly full.
        // shortcut: only looks at the filesystem holding the logs (/data); it does not cover
        // /var/lib/docker on another disk. Move to a per-layer quota (StorageOpt) once Docker's
        // storage driver supports it (overlay2+xfs/pquota, btrfs…).
        if let Ok(fs) = rustix::fs::statvfs(&self.config.log_dir) {
            let free = fs.f_bavail.saturating_mul(fs.f_frsize);
            if free < MIN_BUILD_FREE_BYTES {
                let (free, min) = (free >> 20, MIN_BUILD_FREE_BYTES >> 20);
                return fail(format!("not enough disk space: {free} MiB free, at least {min} MiB are needed")).await;
            }
        }
        let mut b = match retry(id, "reading the build", || st.get_build(id)).await {
            Ok(Some(b)) => b,
            Ok(None) => return, // its site was deleted
            Err(e) => return fail(format!("could not start the build: {e}")).await,
        };
        let path = self.log_path(id);
        let mut log = match blocking(move || File::create(path)).await.and_then(|f| Ok(f?)) {
            Ok(file) => CappedWriter::new(file),
            Err(e) => return fail(format!("could not create the log: {e:#}")).await,
        };

        let start = Instant::now();
        // Fires on a cancel (also the one `shutdown` sends) and on the time limit, at once: the
        // build sees it wherever it is.
        let stop = canceled.child_token();
        let limit = {
            let (stop, timeout) = (stop.clone(), self.config.timeout);
            tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                stop.cancel();
            })
        };
        let mut deployment_id = None;
        let result = {
            let work = async {
                let (staging, dep) = self.assemble(&hooks, &mut b, &mut log, &stop).await?;
                self.publish(&hooks, staging, dep, &stop, &mut deployment_id).await
            };
            // A panic ends the build like any other failure; its details go to the server's output.
            let work = AssertUnwindSafe(work).catch_unwind();
            // It ends soon after `stop` fires and cleans up after itself, so it is never dropped.
            work.await.unwrap_or_else(|_| Err(anyhow!("internal error")))
        };
        limit.abort();
        let timed_out = stop.is_cancelled() && !canceled.is_cancelled();
        // A shutdown interrupts the build: it ends failed with its error, as in Go.
        let user_canceled = canceled.is_cancelled() && !self.shutdown.is_cancelled();

        let (status, message) = if timed_out {
            (store::BUILD_FAILED, format!("exceeded the {} time limit", go_duration(self.config.timeout)))
        } else if user_canceled {
            (store::BUILD_CANCELED, "canceled".into())
        } else if let Err(e) = result {
            (store::BUILD_FAILED, format!("{e:#}"))
        } else {
            (store::BUILD_SUCCESS, String::new())
        };
        let success = status == store::BUILD_SUCCESS;
        if success {
            let rounded = Duration::from_secs((start.elapsed() + Duration::from_millis(500)).as_secs());
            say!(log, "\n✔ Published in {}", go_duration(rounded));
        } else {
            say!(log, "\n✘ {message}");
        }
        // Before telling anyone about the result.
        finish(st, id, status, &message, deployment_id).await;
        // In a task of its own: a notifier that hangs must not stop the queue.
        if status != store::BUILD_CANCELED {
            let hooks = hooks.clone();
            tokio::spawn(async move { hooks.on_finish(id).await });
        }
        let (state, description, deployment_id) = match success {
            true if b.preview.is_empty() => (State::Success, "Published", deployment_id),
            true => (State::Success, "Preview published", deployment_id),
            false => (State::Failure, message.as_str(), None),
        };
        if let Ok(Some(fresh)) = st.get_build(id).await {
            self.report(&hooks, &fresh, state, description, deployment_id).await;
        }
    }

    /// Marks the build's commit on GitHub/GitLab. It is informational: if it fails (e.g. a GitHub
    /// App without the statuses permission), it is only logged.
    async fn report(&self, hooks: &Arc<dyn Hooks>, b: &store::Build, state: State, description: &str, deployment_id: Option<i64>) {
        if b.commit_sha.is_empty() {
            return;
        }
        let Ok(Some(site)) = self.config.store.get_site(b.site_id).await else { return };
        let Ok((provider, _)) = self.provider(&site).await else { return };
        let status = Status {
            state,
            name: format!("dockfly/{}{}", site.name, if b.preview.is_empty() { "" } else { " (preview)" }),
            description: description.into(),
            url: hooks.status_url(&site, b, deployment_id).await,
        };
        let sent = tokio::time::timeout(STATUS_TIMEOUT, provider.set_status(&site.git.repo, &b.commit_sha, &status)).await;
        if let Err(e) = sent.map_err(anyhow::Error::from).and_then(|r| Ok(r?)) {
            tracing::warn!(site = site.id, sha = short(&b.commit_sha), "could not set the commit status: {e}");
        }
    }

    /// The client for the site's repository and the name of its provider.
    async fn provider(&self, site: &store::Site) -> Result<(Arc<dyn Provider>, String)> {
        let repo = &site.git.repo;
        let Some(conn_id) = site.git.git_connection_id.filter(|_| !repo.is_empty()) else {
            bail!("the site is not linked to any repository");
        };
        let conn = self.config.store.get_git_connection(conn_id).await?;
        let conn = conn.ok_or_else(|| anyhow!("the account linked to {repo} no longer exists"))?;
        Ok((self.config.providers.provider(&conn).await?, conn.provider))
    }

    /// Downloads the code and builds it: returns the files and the deployment they are for.
    async fn assemble(
        &self,
        hooks: &Arc<dyn Hooks>,
        b: &mut store::Build,
        log: &mut CappedWriter,
        stop: &CancellationToken,
    ) -> Result<(Staging, store::Deployment)> {
        let st = &self.config.store;
        let site = st.get_site(b.site_id).await?.ok_or_else(|| anyhow!("not found"))?;
        let (provider, source) = until(stop, self.provider(&site)).await?;

        if b.commit_sha.is_empty() {
            say!(log, "▶ Looking up the latest commit on {}…", b.branch);
            let latest = until(stop, provider.latest_commit(&site.git.repo, &b.branch)).await;
            let latest = latest.context("getting the latest commit")?;
            let _ = st.set_build_commit(b.id, &latest.sha, &latest.message).await;
            (b.commit_sha, b.commit_message) = (latest.sha, latest.message);
        }
        let commit = Commit { sha: b.commit_sha.clone(), message: b.commit_message.clone() };
        say!(log, "▶ {}@{} ({}): {}", site.git.repo, short(&commit.sha), b.branch, commit.message);
        if !b.preview.is_empty() {
            say!(log, "▶ Preview of branch {}", b.branch);
        }
        stop.run_until_cancelled(self.report(hooks, b, State::Pending, "Building…", None)).await;

        let mut staging = if site.git.install_command.is_empty() && site.git.build_command.is_empty() {
            // No commands (plain HTML): published straight from the source, with no container.
            say!(log, "▶ No build commands: the repository files are published as they are");
            self.extract_source(&*provider, &site, &commit.sha, stop).await?
        } else {
            self.build_in_container(&*provider, &site, b, &commit, log, stop).await?
        };
        // On an error the staging folder is deleted here, on the blocking pool.
        let (staging, file_count, total_bytes) = blocking(move || {
            let (files, bytes) = staging.finish()?;
            anyhow::Ok((staging, files, bytes))
        })
        .await??;
        say!(log, "▶ Publishing {file_count} files ({})…", human_bytes(total_bytes));
        let dep = store::Deployment {
            site_id: site.id,
            source,
            file_count,
            total_bytes,
            commit_sha: commit.sha,
            commit_message: commit.message,
            branch: b.branch.clone(),
            preview: b.preview.clone(),
            ..Default::default()
        };
        Ok((staging, dep))
    }

    async fn extract_source(&self, provider: &dyn Provider, site: &store::Site, sha: &str, stop: &CancellationToken) -> Result<Staging> {
        let resp = until(stop, provider.tarball(&site.git.repo, sha)).await.context("downloading the code")?;
        let prefix = format!("{}/{}", site.git.root_dir, site.git.output_dir);
        let (pages, site_id, stop) = (self.config.pages.clone(), site.id, stop.clone());
        // Not dropped halfway: the task ends soon after `stop` fires, having deleted the folder.
        blocking(move || {
            // `stop` ends the stream, also for a read that waits for the network, and a cut gzip is
            // an error. The link may carry a temporary token, so it must not be in the error.
            let body = resp.bytes_stream().map_err(|e| io::Error::other(network_error(e)));
            let body = body.take_until(stop.cancelled_owned());
            // Like Go's reader, it goes on through every member of the gzip.
            let mut gz = MultiGzDecoder::new(SyncIoBridge::new(StreamReader::new(Box::pin(body))));
            if gz.header().is_none()
                && let Err(e) = gz.read(&mut [0])
            {
                bail!("the downloaded code is not a .tar.gz: {e}");
            }
            let mut staging = pages.new_staging(site_id)?;
            staging.add_tar(gz, &prefix)?;
            Ok(staging)
        })
        .await?
    }

    async fn build_in_container(
        &self,
        provider: &dyn Provider,
        site: &store::Site,
        build: &store::Build,
        commit: &Commit,
        log: &mut CappedWriter,
        stop: &CancellationToken,
    ) -> Result<Staging> {
        let Some(container) = &self.config.container else {
            bail!("Docker is unavailable: mount /var/run/docker.sock to be able to run builds");
        };
        let env = site_env(&self.config.secrets, site).context("reading the environment variables")?;
        let (pages, site_id) = (self.config.pages.clone(), site.id);
        let staging = blocking(move || pages.new_staging(site_id)).await??;
        let job = ContainerJob { site, build, commit, provider, env, staging, log, cancel: stop.clone() };
        container.build(job).await
    }

    /// Creates the deployment, moves its files into place and activates it. These steps must not be
    /// left half done, so `stop` only counts before the first. `published` gets the deployment as
    /// soon as its files are in place, even if activating it fails.
    async fn publish(
        &self,
        hooks: &Arc<dyn Hooks>,
        staging: Staging,
        mut dep: store::Deployment,
        stop: &CancellationToken,
        published: &mut Option<i64>,
    ) -> Result<()> {
        let st = &self.config.store;
        let created = match stop.is_cancelled() {
            true => Err(anyhow!("canceled")),
            false => st.create_deployment(&mut dep).await.map_err(Into::into),
        };
        if let Err(e) = created {
            blocking(move || drop(staging)).await?;
            return Err(e);
        }
        let (pages, site_id, id) = (self.config.pages.clone(), dep.site_id, dep.id);
        if let Err(e) = blocking(move || pages.commit(staging, site_id, id)).await.and_then(|r| Ok(r?)) {
            let _ = st.delete_deployment(site_id, id).await;
            return Err(e);
        }
        *published = Some(id);
        hooks.publish(site_id, id).await.context("publishing")
    }
}

/// Repeats a database call that fails, and logs the error if it keeps failing.
async fn retry<T, F: Future<Output = Result<T, DbErr>>>(build: i64, what: &str, call: impl Fn() -> F) -> Result<T, DbErr> {
    for _ in 1..DB_ATTEMPTS {
        if let Ok(v) = call().await {
            return Ok(v);
        }
        tokio::time::sleep(DB_PAUSE).await;
    }
    call().await.inspect_err(|e| tracing::error!(build, "{what}: {e}"))
}

/// Saves how a build ended. A row that already ended, or that is gone, stays as it is.
async fn finish(st: &Store, id: i64, status: &str, error: &str, deployment_id: Option<i64>) {
    let _ = retry(id, "saving the build result", || st.finish_build(id, status, error, deployment_id)).await;
}

/// Runs `f` where it may block. If it panics, the details only go to the server's output.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|_| anyhow!("internal error"))
}

/// Waits for `call` until `stop` fires.
pub(crate) async fn until<T, E: Into<anyhow::Error>>(stop: &CancellationToken, call: impl Future<Output = Result<T, E>>) -> Result<T> {
    match stop.run_until_cancelled(call).await {
        Some(result) => result.map_err(Into::into),
        None => bail!("canceled"),
    }
}

/// The environment of a site's builds, opened.
pub fn site_env(secrets: &SecretBox, site: &store::Site) -> Result<BTreeMap<String, String>> {
    if site.git.build_env_enc.is_empty() {
        return Ok(BTreeMap::new());
    }
    let raw = secrets.open(&site.git.build_env_enc)?;
    // serde's error quotes the values.
    let env: Option<_> = serde_json::from_slice(&raw).map_err(|_| anyhow!("invalid JSON"))?;
    Ok(env.unwrap_or_default())
}

/// Deletes the build and deploy logs in `dir` older than `max_age`.
pub fn prune_logs(dir: &Path, max_age: Duration) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let modified = entry.metadata().and_then(|m| m.modified());
        let old = modified.is_ok_and(|t| t.elapsed().is_ok_and(|age| age > max_age));
        if old && entry.file_name().as_encoded_bytes().ends_with(b".log") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn human_bytes(n: i64) -> String {
    match n {
        1_048_576.. => format!("{:.1} MB", n as f64 / 1_048_576.0),
        1024.. => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{n} B"),
    }
}

/// Go's `Duration.String`, down to milliseconds.
fn go_duration(d: Duration) -> String {
    if !d.is_zero() && d < Duration::from_secs(1) {
        return format!("{}ms", d.as_nanos() as f64 / 1e6);
    }
    let seconds = (d.as_nanos() % 60_000_000_000) as f64 / 1e9;
    match (d.as_secs() / 3600, d.as_secs() / 60 % 60) {
        (0, 0) => format!("{seconds}s"),
        (0, m) => format!("{m}m{seconds}s"),
        (h, m) => format!("{h}h{m}m{seconds}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_go() {
        for (ms, want) in [
            (0, "0s"), (300, "300ms"), (1500, "1.5s"), (59_000, "59s"), (60_000, "1m0s"),
            (900_000, "15m0s"), (90_500, "1m30.5s"), (3_600_000, "1h0m0s"), (5_425_000, "1h30m25s"),
        ] {
            assert_eq!(go_duration(Duration::from_millis(ms)), want);
        }
        for (n, want) in [(0, "0 B"), (1023, "1023 B"), (1536, "1.5 KB"), (1 << 20, "1.0 MB"), (5 << 30, "5120.0 MB")] {
            assert_eq!(human_bytes(n), want);
        }
        assert_eq!((short("abc123def"), short("abc"), short("aaaaaaé")), ("abc123d", "abc", "aaaaaaé"));
    }
}
