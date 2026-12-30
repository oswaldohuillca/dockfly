//! Site builds in Docker containers: phase 3's `ContainerBuild` (Go's `buildInContainer`,
//! `copySource` and `cache.go`).
//!
//! Every build runs in a throwaway container: unprivileged, with resource limits and with no
//! access to the repository token (Dockfly downloads the code and copies it in).

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufWriter, Write};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt, stream};
use hyper::body::Bytes;
use tokio::sync::mpsc;
use tokio_util::io::{StreamReader, SyncIoBridge};
use tokio_util::sync::CancellationToken;

use crate::builder::{CappedWriter, ContainerBuild, ContainerJob, until};
use crate::docker::archive::{BUILD_UID, repack};
use crate::docker::{ContainerSpec, Docker, with_default_tag};
use crate::gitprovider::{Commit, Provider};
use crate::gitprovider::http::network_error;
use crate::pages::Staging;
use crate::store;

/// The image of a site that names none: a Vite-style project.
pub const DEFAULT_IMAGE: &str = "oven/bun:1";
/// Marks the build containers, so that they can be cleaned up after a restart in the middle of one.
pub const LABEL_BUILD: &str = "dockfly.build";
/// Where each site's dependency cache is mounted.
const CACHE_DIR: &str = "/cache";
/// Points every package manager's cache at the volume, so that the second build does not download
/// all the dependencies again.
pub const CACHE_ENV: [&str; 5] = [
    "BUN_INSTALL_CACHE_DIR=/cache/bun",
    "npm_config_cache=/cache/npm",
    "YARN_CACHE_FOLDER=/cache/yarn",
    "npm_config_store_dir=/cache/pnpm", // pnpm
    "XDG_CACHE_HOME=/cache/xdg",
];
/// 1 GiB of source code.
const MAX_SOURCE_BYTES: u64 = 1 << 30;
const PIDS_LIMIT: i64 = 1024;
/// Removing a container after the build, which may have been canceled.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(30);
const CACHE_REMOVE_TIMEOUT: Duration = Duration::from_secs(10);

/// The Docker volume holding a site's cache.
pub fn cache_volume(site_id: i64) -> String {
    format!("dockfly-build-cache-{site_id}")
}

/// Limits and network of the build containers.
#[derive(Clone, Debug, Default)]
pub struct BuildLimits {
    pub memory_mb: i64,
    pub cpus: f64,
    /// The internal build network, when builds go through the egress proxy.
    pub network: Option<String>,
    /// The egress proxy's URL (`http://dockfly-egress:3128`).
    pub egress_proxy: Option<String>,
}

pub struct DockerBuild {
    docker: Docker,
    /// Swappable: the egress proxy is set at startup, after the state is open.
    limits: ArcSwap<BuildLimits>,
}

impl DockerBuild {
    pub fn new(docker: Docker, limits: BuildLimits) -> DockerBuild {
        DockerBuild { docker, limits: ArcSwap::from_pointee(limits) }
    }

    /// The current limits and network.
    pub fn limits(&self) -> Arc<BuildLimits> {
        self.limits.load_full()
    }

    /// Sends the builds through the egress proxy at `proxy`, on `network`.
    pub fn set_egress(&self, network: &str, proxy: String) {
        let mut limits = BuildLimits::clone(&self.limits.load());
        (limits.network, limits.egress_proxy) = (Some(network.to_owned()), Some(proxy));
        self.limits.store(Arc::new(limits));
    }

    /// Creates the cache volume if it does not exist and hands it over to the build user: Docker
    /// creates new volumes as root, and the build (unprivileged) could not write in it. Returns
    /// false if it could not be prepared; the build then goes on without a cache.
    async fn ensure_cache(&self, site_id: i64, image: &str, log: &mut CappedWriter, stop: &CancellationToken) -> bool {
        let docker = &self.docker;
        let name = cache_volume(site_id);
        match until(stop, docker.volume_exists(&name)).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(e) => {
                let _ = writeln!(log, "▶ No dependency cache: {e:#}");
                return false;
            }
        }
        let labels = HashMap::from([("dockfly.cache".to_string(), site_id.to_string())]);
        if let Err(e) = until(stop, docker.create_volume(&name, labels)).await {
            let _ = writeln!(log, "▶ No dependency cache: {e:#}");
            return false;
        }
        // A helper with the same image (already pulled): all it does is a chown, it never runs any
        // repository code.
        let spec = ContainerSpec {
            image: image.into(),
            user: "0:0".into(),
            keep_caps: true,
            cmd: vec!["chown".into(), format!("{BUILD_UID}:{BUILD_UID}"), CACHE_DIR.into()],
            volumes: BTreeMap::from([(name.clone(), CACHE_DIR.to_string())]),
            labels: HashMap::from([(LABEL_BUILD.to_string(), "cache".to_string())]),
            memory_mb: 64,
            cpus: 0.5,
            pids_limit: 16,
            ..Default::default()
        };
        let prepared = async {
            let id = docker.create_container(&spec).await.map_err(anyhow::Error::from)?;
            let removal = Removal::new(docker.clone(), id.clone(), CACHE_REMOVE_TIMEOUT);
            let chown = async {
                until(stop, docker.start_container(&id)).await?;
                match until(stop, docker.wait(&id)).await? {
                    0 => anyhow::Ok(()),
                    code => bail!("chown exited with code {code}"),
                }
            };
            let result = chown.await;
            // Before the volume: Docker refuses to remove a volume a container still mounts.
            removal.finish().await;
            result
        };
        if let Err(e) = prepared.await {
            let _ = tokio::time::timeout(CACHE_REMOVE_TIMEOUT, docker.remove_volume(&name)).await;
            let _ = writeln!(log, "▶ No dependency cache (could not prepare the volume: {e:#})");
            return false;
        }
        let _ = writeln!(log, "▶ Dependency cache created: the next builds will be faster");
        true
    }

    /// Downloads the code and streams it into the container without going through disk:
    /// provider → repack → Docker API.
    async fn copy_source(&self, provider: &dyn Provider, repo: &str, sha: &str, id: &str, stop: &CancellationToken) -> Result<()> {
        let resp = until(stop, provider.tarball(repo, sha)).await.context("downloading the code")?;
        // The link may carry a temporary token, so it must not be in the error.
        let source = resp.bytes_stream().map_err(|e| io::Error::other(network_error(e)));
        let source = source.take_until(stop.clone().cancelled_owned());
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(8);
        let packer = tokio::task::spawn_blocking(move || {
            let mut out = BufWriter::with_capacity(64 << 10, Chunks(tx));
            let packed = repack(SyncIoBridge::new(StreamReader::new(Box::pin(source))), &mut out, MAX_SOURCE_BYTES);
            // Not flushed: after an error, the upload must end with it.
            let (chunks, _) = out.into_parts();
            if let Err(e) = &packed {
                let _ = chunks.0.blocking_send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            packed
        });
        let body = stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });
        let put = until(stop, self.docker.put_archive(id, "/", body)).await;
        // Ends soon after the upload: its writes fail once `body` is gone.
        let packed = packer.await.map_err(|_| anyhow!("internal error"))?;
        match (put, packed) {
            (Ok(()), _) => Ok(()),
            (Err(e), _) if stop.is_cancelled() => Err(e),
            // The repository's own error explains more than the aborted upload.
            (Err(_), Err(e)) if e.kind() != io::ErrorKind::BrokenPipe => Err(e).context("copying the code into the container"),
            (Err(e), _) => Err(e.context("copying the code into the container")),
        }
    }
}

/// The tar for the container, in chunks for the upload.
struct Chunks(mpsc::Sender<io::Result<Bytes>>);

impl Write for Chunks {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let sent = self.0.blocking_send(Ok(Bytes::copy_from_slice(buf)));
        sent.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the upload stopped"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Removes a container in a task of its own, with its own timeout: also when a cancel drops the
/// future that created it.
struct Removal {
    docker: Docker,
    id: String,
    timeout: Duration,
    armed: bool,
}

impl Removal {
    fn new(docker: Docker, id: String, timeout: Duration) -> Removal {
        Removal { docker, id, timeout, armed: true }
    }

    fn spawn(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if !std::mem::take(&mut self.armed) {
            return None;
        }
        let (docker, id, timeout) = (self.docker.clone(), self.id.clone(), self.timeout);
        Some(tokio::spawn(async move {
            match tokio::time::timeout(timeout, docker.remove_container(&id)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!(container = %id, "removing the build container: {e}"),
                Err(_) => tracing::error!(container = %id, "removing the build container: timed out"),
            }
        }))
    }

    /// Removes it now and waits for it.
    async fn finish(mut self) {
        if let Some(task) = self.spawn() {
            let _ = task.await;
        }
    }
}

impl Drop for Removal {
    fn drop(&mut self) {
        self.spawn();
    }
}

#[async_trait]
impl ContainerBuild for DockerBuild {
    /// Removes the build containers a restart left behind.
    async fn recover(&self) {
        if let Ok(ids) = self.docker.containers_with_label(LABEL_BUILD).await {
            for id in ids {
                let _ = self.docker.remove_container(&id).await;
            }
        }
    }

    async fn build(&self, job: ContainerJob<'_>) -> Result<Staging> {
        let ContainerJob { site, build, commit, provider, env, staging, log, cancel: stop } = job;
        // Taken by the output copy; if the build fails before, it is deleted below.
        let mut staging = Some(staging);
        let result = self.run(site, build, commit, provider, &env, log, &stop, &mut staging).await;
        if let Some(staging) = staging {
            // Deleting the folder blocks.
            let _ = tokio::task::spawn_blocking(move || drop(staging)).await;
        }
        result
    }

    async fn clear_cache(&self, site_id: i64) -> Result<()> {
        Ok(self.docker.remove_volume(&cache_volume(site_id)).await?)
    }
}

impl DockerBuild {
    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        site: &store::Site,
        build: &store::Build,
        commit: &Commit,
        provider: &dyn Provider,
        env: &BTreeMap<String, String>,
        log: &mut CappedWriter,
        stop: &CancellationToken,
        staging: &mut Option<Staging>,
    ) -> Result<Staging> {
        let docker = &self.docker;
        let limits = self.limits();
        let image = match site.git.build_image.as_str() {
            "" => DEFAULT_IMAGE,
            image => image,
        };
        // Always pulled, as image apps: a tag replaced on this host (by a Compose project's build,
        // say) is not what runs.
        let _ = writeln!(log, "▶ Pulling image {image}…");
        if let Err(e) = until(stop, docker.pull_image(image, &mut *log)).await {
            if !matches!(until(stop, docker.image_exists(&with_default_tag(image))).await, Ok(true)) {
                return Err(e.context(format!("pulling image {image}")));
            }
            let _ = writeln!(log, "⚠ could not pull it ({e:#}): the local copy is used");
        }

        let mut env_list = vec![
            "CI=true".to_string(),
            "HOME=/tmp".into(),
            "NO_COLOR=1".into(),
            format!("DOCKFLY_COMMIT_SHA={}", commit.sha),
            format!("DOCKFLY_BRANCH={}", build.branch),
        ];
        env_list.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
        if let Some(proxy) = &limits.egress_proxy {
            // Different tools read different ones: set them all.
            for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                env_list.push(format!("{k}={proxy}"));
            }
            env_list.extend(["NO_PROXY=".to_string(), "no_proxy=".to_string()]);
        }
        let mut volumes = BTreeMap::new();
        if self.ensure_cache(site.id, image, log, stop).await {
            volumes.insert(cache_volume(site.id), CACHE_DIR.to_string());
            env_list.extend(CACHE_ENV.iter().map(|e| e.to_string()));
        }

        let workdir = join("/workspace", &site.git.root_dir);
        let spec = ContainerSpec {
            name: format!("dockfly-build-{}", build.id),
            image: image.into(),
            cmd: vec!["sh".into(), "-c".into(), script(&site.git.install_command, &site.git.build_command)],
            env: env_list,
            user: format!("{BUILD_UID}:{BUILD_UID}"),
            working_dir: workdir.clone(),
            labels: HashMap::from([(LABEL_BUILD.to_string(), build.id.to_string())]),
            memory_mb: limits.memory_mb,
            cpus: limits.cpus,
            pids_limit: PIDS_LIMIT,
            volumes,
            network: limits.network.clone().unwrap_or_default(),
            ..Default::default()
        };
        // Not raced against `stop`: a container Docker created must be known, to be removed.
        let id = docker.create_container(&spec).await.context("creating the build container")?;
        let removal = Removal::new(docker.clone(), id.clone(), REMOVE_TIMEOUT);
        let result = async {
            let _ = writeln!(log, "▶ Downloading the code…");
            self.copy_source(provider, &site.git.repo, &commit.sha, &id, stop).await?;
            let _ = writeln!(log, "▶ Running the build in {image}");
            until(stop, docker.start_container(&id)).await.context("starting the build")?;
            let code = run_logged(docker, &id, log, stop).await?;
            if code != 0 {
                bail!("the build exited with code {code}");
            }
            let out = join(&workdir, output_dir(site));
            copy_output(docker, &id, &out, output_dir(site), staging, stop).await
        }
        .await;
        removal.finish().await;
        result
    }
}

/// Waits for the container to finish while its output goes to `log`. On a cancel the log stream is
/// dropped at once; otherwise it is read to the end.
async fn run_logged(docker: &Docker, id: &str, log: &mut CappedWriter, stop: &CancellationToken) -> Result<i64> {
    let logs = docker.logs(id);
    let mut copying = pin!(async move {
        let mut logs = pin!(logs);
        let mut attached = false;
        while let Some(chunk) = logs.next().await {
            match chunk {
                Ok(chunk) => {
                    let _ = log.write_all(&chunk);
                }
                // Docker refused the attach (the stream's first answer): the build fails, as Go.
                Err(e) if !attached => return Err(e),
                // Like Go's `Demux`, a stream that breaks later only ends the log.
                Err(_) => break,
            }
            attached = true;
        }
        Ok(())
    });
    let mut waiting = pin!(until(stop, docker.wait(id)));
    let mut copied = false;
    let code = loop {
        tokio::select! {
            code = &mut waiting => break code?,
            done = &mut copying, if !copied => {
                done?;
                copied = true;
            }
        }
    };
    if !copied && let Some(done) = stop.run_until_cancelled(copying).await {
        done?;
    }
    Ok(code)
}

/// Copies the built folder `out` into the staging folder, which it takes from `staging` and
/// returns. On an error once taken, the folder is deleted on the blocking pool.
async fn copy_output(
    docker: &Docker,
    id: &str,
    out: &str,
    output_dir: &str,
    staging: &mut Option<Staging>,
    stop: &CancellationToken,
) -> Result<Staging> {
    let mut archive = Box::pin(docker.get_archive(id, out));
    // A missing folder is the first answer, before any byte.
    let first = match stop.run_until_cancelled(archive.next()).await {
        None => bail!("canceled"),
        Some(Some(Err(e))) if e.is_not_found() => {
            bail!("output folder {output_dir:?} not found: check the site's output directory")
        }
        Some(Some(Err(e))) => return Err(e.into()),
        Some(first) => first,
    };
    let tar = stream::iter(first).chain(archive).map_err(io::Error::other).take_until(stop.clone().cancelled_owned());
    let tar = SyncIoBridge::new(StreamReader::new(Box::pin(tar)));
    let mut staging = staging.take().ok_or_else(|| anyhow!("internal error"))?;
    // `stop` ends the stream, so the extraction ends soon after it.
    let extract = move || {
        staging.add_tar(tar, "")?;
        anyhow::Ok(staging)
    };
    tokio::task::spawn_blocking(extract).await.map_err(|_| anyhow!("internal error"))?
}

fn output_dir(site: &store::Site) -> &str {
    match site.git.output_dir.as_str() {
        "" => ".",
        dir => dir,
    }
}

/// Go's `path.Join` with an absolute `base`: the result is clean and stays under `/`.
fn join(base: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(rel.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// Wraps `s` in single quotes for sh.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The container's command: every step is announced in the log and the first one that fails stops
/// the build.
pub fn script(install: &str, build: &str) -> String {
    let mut script = String::from("set -e\n");
    for cmd in [install, build] {
        if cmd.trim().is_empty() {
            continue;
        }
        script += &format!("printf '\\n$ %s\\n' {}\n{cmd}\n", shell_quote(cmd));
    }
    script
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_cleans_like_go() {
        assert_eq!(join("/workspace", ""), "/workspace");
        assert_eq!(join("/workspace", "app"), "/workspace/app");
        assert_eq!(join("/workspace", "./app/"), "/workspace/app");
        assert_eq!(join("/workspace/app", "."), "/workspace/app");
        assert_eq!(join("/workspace/app", "dist/../out"), "/workspace/app/out");
        assert_eq!(join("/workspace", "../../.."), "/");
    }
}
