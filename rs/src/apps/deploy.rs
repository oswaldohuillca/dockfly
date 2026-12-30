//! The deploy queue: images, Dockerfiles, health checks and zero-downtime switches (Go's `apps.go`).

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufWriter, Read, Write};
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::{FutureExt, StreamExt, TryStreamExt};
use hyper::body::Bytes;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::io::{StreamReader, SyncIoBridge};
use tokio_util::sync::CancellationToken;

use super::{Hooks, LABEL_APP, LABEL_DEPLOYMENT, Manager, no_docker, container_name, env, go_secs, split_command, volume_name};
use crate::builder::CappedWriter;
use crate::docker::{self, AppSpec, ContainerInfo, Docker, archive, with_default_tag};
use crate::gitprovider::http::network_error;
use crate::probe;
use crate::store::{self, AppDeployment};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(120);
/// With no port to check: it must not crash within this time.
const STABLE_FOR: Duration = Duration::from_secs(5);
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(20);
/// Built images kept around so a rollback is possible.
const KEEP_IMAGES: usize = 5;
/// The traffic hand-over: a moment for the new routes to take effect before the old version goes.
const HANDOVER: Duration = Duration::from_secs(3);
const MINUTE: Duration = Duration::from_secs(60);
/// The container's last lines copied into a failed deploy's log.
const DUMP_BYTES: usize = 64 << 10;

impl Manager {
    pub(super) async fn run_deployment(self: Arc<Self>, id: i64, hooks: Arc<dyn Hooks>, canceled: CancellationToken) {
        let st = &self.cfg.store;
        if !matches!(st.start_app_deployment(id).await, Ok(true)) {
            return; // canceled while it was waiting
        }
        let Ok(Some(mut d)) = st.get_app_deployment(id).await else { return };
        let _lock = self.lock_app(d.app_id).await;

        let mut log = match tokio::fs::File::create(self.log_path(id)).await {
            Ok(f) => CappedWriter::new(f.into_std().await),
            Err(e) => {
                let _ = st.finish_app_deployment(id, store::DEPLOY_FAILED, &e.to_string()).await;
                return;
            }
        };
        let start = Instant::now();
        let work = AssertUnwindSafe(self.deploy(&mut d, &mut log, &canceled)).catch_unwind();
        let result = work.await.unwrap_or_else(|_| Err(anyhow!("internal error")));
        // The row first and then the log's last line, which marks the end for whoever reads it.
        match result {
            Ok(()) => {
                let rounded = (start.elapsed() + Duration::from_millis(500)).as_secs();
                say!(log, "\n✔ Deployed in {}", go_secs(rounded));
            }
            // Cut by a shutdown, it fails like Go's deploy whose context is cancelled.
            Err(_) if canceled.is_cancelled() && !self.stopping.is_cancelled() => {
                let _ = st.finish_app_deployment(id, store::DEPLOY_CANCELED, "canceled").await;
                say!(log, "\n✘ canceled");
            }
            Err(e) => {
                let message = format!("{e:#}");
                let _ = st.finish_app_deployment(id, store::DEPLOY_FAILED, &message).await;
                say!(log, "\n✘ {message}");
            }
        }
        // Notifications must never hold up the queue.
        tokio::spawn(async move { hooks.on_finish(id).await });
    }

    async fn deploy(&self, d: &mut AppDeployment, log: &mut CappedWriter, stop: &CancellationToken) -> Result<()> {
        let st = &self.cfg.store;
        let app = st.get_app(d.app_id).await?.ok_or_else(|| anyhow!("not found"))?;
        let Some(dc) = self.docker_for(&app) else { bail!(no_docker(&app)) };
        if app.source == store::APP_SOURCE_COMPOSE {
            return self.deploy_compose(&app, d, log, stop).await;
        }

        // 1. The image: pull it, build it or reuse the one of an earlier deploy.
        if d.image.is_empty() {
            d.image = self.prepare_image(&dc, &app, d, log, stop).await?;
        } else {
            say!(log, "▶ Reusing the image {}", d.image);
        }
        let _ = st.update_app_deployment(d).await;

        let env = env(&self.cfg.secrets, &app).map_err(|e| anyhow!("reading the environment variables: {e:#}"))?;
        let cmd = split_command(&app.command).map_err(|e| anyhow!(e))?;

        // 2. Strategy. With volumes, the old one is stopped before starting the new one: two
        // instances of a database writing to the same volume would corrupt it.
        let recreate = !app.volumes.is_empty();
        let old = app.current.as_ref().map(|c| c.container.clone()).filter(|c| !c.is_empty());
        // If anything fails after stopping the old one, it is started back up.
        let restore = old.clone().filter(|_| recreate && !app.stopped);
        if recreate && let Some(old) = &old {
            say!(log, "▶ The app has volumes: the current version is stopped before starting the new one (brief downtime)");
            match until(stop, dc.stop_container(old, STOP_TIMEOUT)).await {
                Err(Stopped::Docker(e)) if e.is_not_found() => {}
                // The stop may have gone through before the cancel.
                Err(Stopped::Canceled) => {
                    restore_old(&dc, restore.as_deref(), log).await;
                    bail!("stopping the current version: canceled");
                }
                Err(e) => bail!("stopping the current version: {e}"),
                Ok(()) => {}
            }
        }

        // 3. New container. The environment goes to Docker only here.
        let name = container_name(&app, d.id);
        let volumes: BTreeMap<String, String> = app.volumes.iter().map(|v| (volume_name(&app, v), v.path.clone())).collect();
        let spec = AppSpec {
            name: name.clone(),
            image: d.image.clone(),
            cmd,
            env: env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
            labels: HashMap::from([(LABEL_APP.into(), app.id.to_string()), (LABEL_DEPLOYMENT.into(), d.id.to_string())]),
            network: self.network_for(&app),
            aliases: vec![app.name.clone()],
            volumes,
            memory_mb: app.memory_mb,
            cpus: app.cpus,
        };
        drop(env);
        say!(log, "▶ Starting {name}");
        let created = until(stop, dc.create_app_container(&spec)).await;
        drop(spec);
        let cid = match created {
            Ok(cid) => cid,
            Err(e) => {
                if let Stopped::Canceled = e {
                    // Docker may have created it before the cancel.
                    let (dc2, name) = (dc.clone(), name.clone());
                    let _ = background(Duration::from_secs(30), async move { dc2.remove_container(&name).await }).await;
                }
                restore_old(&dc, restore.as_deref(), log).await;
                bail!("creating the container: {e}");
            }
        };
        d.container = name.clone();
        let _ = st.update_app_deployment(d).await;

        let started: Result<()> = async {
            if let Err(e) = until(stop, dc.start_container(&cid)).await {
                bail!("starting the container: {e}");
            }
            // 4. Health.
            self.wait_healthy(&dc, &app, &cid, log, stop).await?;
            if let Err(e) = until(stop, dc.keep_running(&cid)).await {
                bail!("enabling the automatic restart: {e}");
            }
            // 5. Go live: the database first and then the proxy, which hands the traffic over
            // to the new container.
            st.go_live(app.id, d.id).await?;
            Ok(())
        }
        .await;
        if let Err(e) = started {
            dump_logs(&dc, &name, log).await;
            let (dc2, cid) = (dc.clone(), cid.clone());
            let _ = background(Duration::from_secs(30), async move { dc2.remove_container(&cid).await }).await;
            restore_old(&dc, restore.as_deref(), log).await;
            return Err(e);
        }
        if let Err(e) = self.apply().await {
            say!(log, "⚠ The proxy could not be updated: {e:#}");
        }

        // 6. Retire the previous version, giving the proxy a moment to reload (without it,
        // requests in flight could fail).
        if let Some(old) = old {
            if !recreate {
                tokio::time::sleep(HANDOVER).await;
            }
            let (dc2, name) = (dc.clone(), old.clone());
            let _ = background(MINUTE, async move {
                let _ = dc2.stop_container(&name, STOP_TIMEOUT).await;
                dc2.remove_container(&name).await
            })
            .await;
            say!(log, "▶ Previous version ({old}) retired");
        }
        self.clean_up(&dc, &app, &cid, log).await;
        Ok(())
    }

    async fn prepare_image(
        &self,
        dc: &Docker,
        app: &store::App,
        d: &mut AppDeployment,
        log: &mut CappedWriter,
        stop: &CancellationToken,
    ) -> Result<String> {
        if app.source == store::APP_SOURCE_IMAGE {
            let image = with_default_tag(&app.image);
            say!(log, "▶ Pulling {image}…");
            // Always pulled: ":latest" may have changed since the last deploy.
            if let Err(e) = until(stop, dc.pull_image(&image, log)).await {
                if !matches!(until(stop, dc.image_exists(&image)).await, Ok(true)) {
                    bail!("pulling {image}: {e}");
                }
                say!(log, "⚠ could not pull it ({e}): the local copy is used");
            }
            return Ok(image);
        }

        let source = self.fetch_source(app, d, log, stop).await?;
        let tag = format!("dockfly/{}:{}", app.name, d.id);
        let dockerfile = if app.dockerfile.is_empty() { "Dockerfile" } else { app.dockerfile.as_str() };
        say!(log, "▶ Building {tag} with {dockerfile}");
        // The context is made on the blocking pool and streamed to Docker as it is written; an
        // error making it ends the stream with that error, as Go's pipe.
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(16);
        let root_dir = app.root_dir.clone();
        let making = tokio::task::spawn_blocking(move || {
            let out = BufWriter::with_capacity(64 << 10, Chunks(tx.clone()));
            let made = archive::build_context(source, out, &root_dir);
            if let Err(e) = &made {
                let _ = tx.blocking_send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            made
        });
        let context = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|chunk| (chunk, rx)) });
        let built = until(stop, dc.build_image(&tag, dockerfile, 0, context, log)).await;
        if let Err(e) = built {
            // The context's own error explains more than the request it broke.
            if let Ok(Ok(Err(made))) = tokio::time::timeout(Duration::from_secs(1), making).await {
                bail!("the image build failed: {made}");
            }
            bail!("the image build failed: {e}");
        }
        Ok(tag)
    }

    /// Downloads the code of the commit to deploy (the latest one on the branch if the deployment
    /// carries none), as a reader for the blocking pool.
    pub(super) async fn fetch_source(
        &self,
        app: &store::App,
        d: &mut AppDeployment,
        log: &mut CappedWriter,
        stop: &CancellationToken,
    ) -> Result<impl Read + Send + 'static> {
        let Some(conn_id) = app.git_connection_id.filter(|_| !app.repo.is_empty()) else {
            bail!("the app has no repository configured");
        };
        let Ok(Some(conn)) = self.cfg.store.get_git_connection(conn_id).await else {
            bail!("the app's Git account no longer exists");
        };
        let provider = until(stop, self.cfg.providers.provider(&conn)).await.map_err(|e| anyhow!("{e:#}"))?;
        if d.commit_sha.is_empty() {
            let latest = match until(stop, provider.latest_commit(&app.repo, &app.branch)).await {
                Ok(c) => c,
                Err(e) => bail!("getting the latest commit: {e}"),
            };
            (d.commit_sha, d.commit_message) = (latest.sha, latest.message);
            let _ = self.cfg.store.update_app_deployment(d).await;
        }
        say!(log, "▶ {}@{} ({}): {}", app.repo, short(&d.commit_sha), app.branch, d.commit_message);
        let resp = match until(stop, provider.tarball(&app.repo, &d.commit_sha)).await {
            Ok(r) => r,
            Err(e) => bail!("downloading the code: {e}"),
        };
        // `stop` ends the stream, also for a read that waits for the network. The link may carry
        // a temporary token, so it must not be in the error.
        let body = resp.bytes_stream().map_err(|e| io::Error::other(network_error(e)));
        let body = body.take_until(stop.clone().cancelled_owned());
        Ok(SyncIoBridge::new(StreamReader::new(Box::pin(body))))
    }

    /// Waits until the container is ready to take traffic.
    async fn wait_healthy(&self, dc: &Docker, app: &store::App, id: &str, log: &mut CappedWriter, stop: &CancellationToken) -> Result<()> {
        let how = match (app.port > 0, app.health_path.is_empty()) {
            (true, false) => format!("HTTP response on port {}{}", app.port, app.health_path),
            (true, true) => format!("port {} accepts connections", app.port),
            _ => "the container stays up".to_string(),
        };
        say!(log, "▶ Waiting until it is ready ({how})…");
        let check = async {
            let (mut first_start, mut running_since) = (None, None::<Instant>);
            loop {
                let info = dc.inspect_container(id).await?;
                if first_start.is_none() {
                    first_start = info.started_at;
                }
                if let Some(reason) = crashed(&info, first_start) {
                    bail!(reason);
                }
                let ok = if !info.health.is_empty() {
                    // The image defines its own HEALTHCHECK: that is the most reliable.
                    if info.health == "unhealthy" {
                        bail!("the image's HEALTHCHECK reports it is not healthy");
                    }
                    info.health == "healthy"
                } else if app.port > 0 {
                    self.probe(&ip(&info, &self.network_for(app)), app).await
                } else {
                    running_since.get_or_insert_with(Instant::now).elapsed() >= STABLE_FOR
                };
                if ok {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::select! {
            r = check => r?,
            () = tokio::time::sleep(HEALTH_TIMEOUT) => bail!("it was not ready within {} (check: {how})", go_secs(HEALTH_TIMEOUT.as_secs())),
            () = stop.cancelled() => bail!("canceled"),
        }
        say!(log, "▶ Ready");
        Ok(())
    }

    async fn probe(&self, addr: &str, app: &store::App) -> bool {
        if addr.is_empty() {
            return false;
        }
        let hostport = match addr.contains(':') {
            true => format!("[{addr}]:{}", app.port),
            false => format!("{addr}:{}", app.port),
        };
        // The address of an app on a server is only reachable from there.
        match (app.server_id, &self.cfg.remote) {
            (Some(id), Some(remote)) => remote.probe(id, &hostport, &app.health_path).await,
            _ => probe::ready(&hostport, &app.health_path).await,
        }
    }

    /// After a deploy: removes the app's containers other than `live` (left by a deploy that was cut
    /// short), the images built by old deployments (keeping the most recent ones, so a rollback is
    /// still possible) and Docker's untagged images.
    async fn clean_up(&self, dc: &Docker, app: &store::App, live: &str, log: &mut CappedWriter) {
        let containers = async {
            for id in dc.containers_with_label(&format!("{LABEL_APP}={}", app.id)).await.unwrap_or_default() {
                if id != live {
                    let _ = dc.remove_container(&id).await;
                }
            }
        };
        let _ = tokio::time::timeout(MINUTE, containers).await;
        if app.source == store::APP_SOURCE_GIT {
            let _ = tokio::time::timeout(MINUTE, self.prune_built_images(dc, app)).await;
        }
        prune_dangling(dc, log).await;
    }

    /// Deletes the images built by old deployments, keeping the most recent ones.
    async fn prune_built_images(&self, dc: &Docker, app: &store::App) {
        {
            let Ok(deps) = self.cfg.store.list_app_deployments(app.id, 100).await else { return };
            let mut kept = 0;
            for d in deps.iter().filter(|d| d.image.starts_with("dockfly/")) {
                if kept < KEEP_IMAGES || d.status == store::DEPLOY_LIVE {
                    kept += 1;
                    continue;
                }
                let _ = dc.remove_image(&d.image).await;
            }
        }
    }
}

/// Deletes Docker's untagged, unused images, and says how much it freed.
pub(super) async fn prune_dangling(dc: &Docker, log: &mut CappedWriter) {
    if let Ok(Ok(freed)) = tokio::time::timeout(MINUTE, dc.prune_dangling_images()).await
        && freed >= 1 << 20
    {
        say!(log, "▶ Unused images removed ({} MB freed)", freed >> 20);
    }
}

/// The new container has no restart policy until it is ready, so a crash leaves it stopped with
/// its exit code. Just in case (an old Docker, outside changes), a restart during the wait also
/// counts as a crash.
fn crashed(info: &ContainerInfo, first_start: Option<chrono::DateTime<chrono::Utc>>) -> Option<String> {
    if info.running && !info.restarting && info.started_at == first_start {
        return None;
    }
    let mut reason = format!("the container exited with code {}", info.exit_code);
    if info.oom_killed {
        reason += " (out of memory: raise the memory limit)";
    }
    Some(reason)
}

fn ip(info: &ContainerInfo, network: &str) -> String {
    match info.ips.get(network).filter(|v| !v.is_empty()) {
        Some(v) => v.clone(),
        None => info.ips.values().find(|v| !v.is_empty()).cloned().unwrap_or_default(),
    }
}

/// Starts the version stopped before a recreate, after a failure.
async fn restore_old(dc: &Docker, old: Option<&str>, log: &mut CappedWriter) {
    let Some(old) = old else { return };
    say!(log, "▶ Starting the previous version back up");
    let (dc, old) = (dc.clone(), old.to_string());
    if let Err(e) = background(MINUTE, async move { dc.start_container(&old).await }).await {
        say!(log, "  it did not work: {e:#}");
    }
}

/// Copies the container's last lines into the deploy log: they usually explain why it did not
/// start.
async fn dump_logs(dc: &Docker, container: &str, log: &mut CappedWriter) {
    let mut stream = pin!(dc.logs(container));
    let mut out = Vec::new();
    let mut opened = true;
    let read = async {
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => out.extend_from_slice(&b),
                Err(_) => {
                    // An error before any output: the request itself failed.
                    opened = !out.is_empty();
                    break;
                }
            }
            if out.len() >= DUMP_BYTES {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), read).await;
    if !opened {
        return;
    }
    out.truncate(DUMP_BYTES);
    say!(log, "\n── Last lines of the container ──");
    let _ = log.write_all(&out);
    say!(log, "─────────────────────────────────");
}

/// Runs cleanup that must happen even after a cancel in a task of its own, with its own time
/// limit (Go's `context.Background()`).
async fn background<T: Send + 'static>(
    limit: Duration,
    work: impl Future<Output = Result<T, docker::Error>> + Send + 'static,
) -> Result<T> {
    match tokio::spawn(tokio::time::timeout(limit, work)).await {
        Ok(Ok(r)) => Ok(r?),
        Ok(Err(_)) => bail!("context deadline exceeded"),
        Err(_) => bail!("internal error"),
    }
}

/// Why a call raced against the job's cancel did not return a value.
pub(super) enum Stopped<E> {
    Canceled,
    Docker(E),
}

impl<E: std::fmt::Display> std::fmt::Display for Stopped<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stopped::Canceled => f.write_str("canceled"),
            Stopped::Docker(e) => e.fmt(f),
        }
    }
}

/// Waits for `call` until `stop` fires.
pub(super) async fn until<T, E>(stop: &CancellationToken, call: impl Future<Output = Result<T, E>>) -> Result<T, Stopped<E>> {
    match stop.run_until_cancelled(call).await {
        Some(r) => r.map_err(Stopped::Docker),
        None => Err(Stopped::Canceled),
    }
}

/// Sends what the blocking pool writes to a request body (a build's context, a Compose project).
pub(super) struct Chunks(pub(super) mpsc::Sender<io::Result<Bytes>>);

impl Write for Chunks {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.blocking_send(Ok(Bytes::copy_from_slice(buf))).map_err(|_| io::Error::other("the build stopped reading"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}
