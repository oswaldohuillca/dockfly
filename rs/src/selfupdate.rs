//! Updates Dockfly from the panel.
//!
//! A container is tied to the image it was created with: restarting it after pulling the new
//! image is not enough, it has to be recreated. Dockfly cannot do that itself (it would cut
//! itself off halfway when it stops), so it launches a short-lived helper running the new image
//! (`dockfly self-update`) that stops the current container, creates an identical one with the
//! new image and, if that does not come up healthy, rolls back to the old one.
//!
//! The helper's name, label and command, and the container's `-pre-update` name, are Go's: a Go
//! panel can update itself to this image and back.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use bollard::models::ContainerInspectResponse;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::backup;
use crate::docker::client::hostname;
use crate::docker::{ContainerSpec, Docker};
use crate::store::Store;

/// The GitHub repository holding the releases.
pub const REPO: &str = "oswaldohuillca/dockfly";

/// The update's helper container.
const HELPER_NAME: &str = "dockfly-updater";

/// Why updating from the panel is not possible (the panel translates it).
pub const REASON_NOT_IN_DOCKER: &str = "not_in_docker"; // development or a standalone binary
pub const REASON_DEV_VERSION: &str = "dev_version"; // edge/dev: nothing to compare against
pub const REASON_PINNED_TAG: &str = "pinned_tag"; // image with a tag that is not a version
pub const REASON_NO_SOCKET: &str = "no_socket"; // no way to hand Docker to the helper

/// How long a release answer is reused.
const CACHE: Duration = Duration::from_secs(3600);
/// The largest release answer read.
const MAX_RELEASE_BYTES: usize = 1 << 20;
/// The update's backup, pull and helper launch, all together.
const RUN_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How long the helper waits for the new container to be healthy.
const HEALTHY_TIMEOUT: Duration = Duration::from_secs(180);
/// How long the helper lets the panel answer before stopping it.
const PANEL_GRACE: Duration = Duration::from_secs(3);
/// How long Docker gives the old container to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// The latest published version.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub notes: String,
}

/// What the panel sees.
#[derive(Clone, Debug, Serialize)]
pub struct Info {
    pub current: String,
    pub latest: Option<Release>,
    pub available: bool,
    pub can_update: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// `""` (nothing in progress), `backup`, `pulling`, `restarting`, `failed`.
    pub state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Why `start` did not start.
#[derive(Debug)]
pub enum StartError {
    /// An update is already in progress.
    Busy,
    Other(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Busy => f.write_str("an update is already in progress"),
            StartError::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for StartError {}

#[derive(Default)]
struct Shared {
    latest: Option<(Release, Instant)>,
    state: String,
    err: String,
}

/// Cheap to clone: the clones share the state. The lock is never held across an `.await`.
#[derive(Clone)]
pub struct Updater {
    /// `None` without Docker.
    docker: Option<Docker>,
    store: Arc<Store>,
    data_dir: PathBuf,
    version: String,
    /// `DOCKFLY_DOCKER_SOCKET` (a socket path or `tcp://…`).
    socket: String,
    /// The base of the GitHub API (the tests override it).
    api: String,
    shared: Arc<Mutex<Shared>>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
}

/// What `plan` decides: the image to update to, or why not.
struct Plan {
    image: String,
    reason: &'static str,
    /// Dockfly's own container, when updating is possible.
    me: Option<ContainerInspectResponse>,
}

impl Updater {
    pub fn new(docker: Option<Docker>, store: Arc<Store>, data_dir: PathBuf, version: &str, socket: String) -> Updater {
        Updater {
            docker,
            store,
            data_dir,
            version: version.into(),
            socket,
            api: "https://api.github.com".into(),
            shared: Arc::default(),
        }
    }

    /// Reads the releases from another GitHub API (tests).
    pub fn with_api(mut self, base: String) -> Updater {
        self.api = base.trim_end_matches('/').into();
        self
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_state(&self, state: &str, err: &str) {
        let mut g = self.lock();
        g.state = state.into();
        g.err = err.into();
    }

    /// Queries the latest release (cached for an hour).
    pub async fn latest(&self) -> Result<Release> {
        let cached = self.lock().latest.clone().filter(|(_, at)| at.elapsed() < CACHE);
        if let Some((release, _)) = cached {
            return Ok(release);
        }
        crate::install_crypto_provider();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            // GitHub refuses requests without one.
            .user_agent(format!("dockfly/{}", self.version))
            .build()?;
        let url = format!("{}/repos/{REPO}/releases/latest", self.api);
        let mut resp = http.get(url).header("Accept", "application/vnd.github+json").send().await?;
        if resp.status() != reqwest::StatusCode::OK {
            bail!("GitHub responded {}", resp.status());
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            body.extend_from_slice(&chunk);
            if body.len() >= MAX_RELEASE_BYTES {
                body.truncate(MAX_RELEASE_BYTES);
                break;
            }
        }
        let rel: GitHubRelease = serde_json::from_slice(&body)?;
        let release = Release {
            version: rel.tag_name.strip_prefix('v').unwrap_or(&rel.tag_name).to_string(),
            url: rel.html_url,
            notes: rel.body.unwrap_or_default(),
        };
        self.lock().latest = Some((release.clone(), Instant::now()));
        Ok(release)
    }

    /// Decides whether updating is possible and to which image.
    async fn plan(&self, latest: &Release) -> Plan {
        let no = |reason| Plan { image: String::new(), reason, me: None };
        if semver(&self.version).is_none() {
            return no(REASON_DEV_VERSION);
        }
        let (Some(docker), Some(host)) = (&self.docker, hostname()) else { return no(REASON_NOT_IN_DOCKER) };
        let Ok(me) = docker.inspect_full(&host).await else { return no(REASON_NOT_IN_DOCKER) };
        let reference = me.config.as_ref().and_then(|c| c.image.as_deref()).unwrap_or("");
        let Some(image) = target_image(reference, &latest.version) else { return no(REASON_PINNED_TAG) };
        if !self.socket.starts_with("tcp://") && self.socket_source(&me).is_none() {
            return no(REASON_NO_SOCKET);
        }
        Plan { image, reason: "", me: Some(me) }
    }

    /// The host path of the mounted Docker socket.
    fn socket_source(&self, me: &ContainerInspectResponse) -> Option<String> {
        me.mounts
            .iter()
            .flatten()
            .find(|m| m.destination.as_deref() == Some(self.socket.as_str()) && m.typ.as_deref() == Some("bind"))
            .and_then(|m| m.source.clone())
            .filter(|s| !s.is_empty())
    }

    /// Summarizes the state for the panel.
    pub async fn info(&self) -> Info {
        let (state, error) = {
            let g = self.lock();
            (g.state.clone(), g.err.clone())
        };
        let mut info = Info {
            current: self.version.clone(),
            latest: None,
            available: false,
            can_update: false,
            reason: String::new(),
            state,
            error,
        };
        let latest = match self.latest().await {
            Ok(l) => l,
            Err(e) => {
                info.reason = REASON_NOT_IN_DOCKER.into();
                if info.error.is_empty() {
                    info.error = format!("could not check the latest version: {e:#}");
                }
                return info;
            }
        };
        info.available = newer(&self.version, &latest.version);
        info.reason = self.plan(&latest).await.reason.into();
        info.can_update = info.available && info.reason.is_empty();
        info.latest = Some(latest);
        info
    }

    /// Backs up /data, pulls the new image and launches the helper, all in the background. The
    /// panel follows the progress with `info`.
    pub async fn start(&self) -> Result<(), StartError> {
        let latest = self.latest().await.map_err(|e| StartError::Other(format!("{e:#}")))?;
        if !newer(&self.version, &latest.version) {
            return Err(StartError::Other(format!("you already have the latest version ({})", self.version)));
        }
        let Plan { image, reason, me } = self.plan(&latest).await;
        let me = match (reason, me) {
            ("", Some(me)) => me,
            (reason, _) => {
                return Err(StartError::Other(format!("updating from the panel is not possible ({reason})")));
            }
        };
        {
            let mut g = self.lock();
            if !g.state.is_empty() && g.state != "failed" {
                return Err(StartError::Busy);
            }
            g.state = "backup".into();
            g.err.clear();
        }
        let this = self.clone();
        tokio::spawn(async move {
            let result = tokio::time::timeout(RUN_LIMIT, this.run(me, image))
                .await
                .unwrap_or_else(|_| Err("the update took more than 30 minutes".into()));
            if let Err(e) = result {
                tracing::error!(error = %e, "updating Dockfly");
                this.set_state("failed", &e);
            }
        });
        Ok(())
    }

    async fn run(&self, me: ContainerInspectResponse, image: String) -> Result<(), String> {
        let docker = self.docker.clone().ok_or("Docker is not available")?;
        // Backup of /data in case it has to be rolled back by hand (the new version's migrations
        // do not undo themselves). Only the last one is kept.
        self.backup().await.map_err(|e| format!("backup: {e}"))?;

        self.set_state("pulling", "");
        docker.pull_image(&image, &mut io::sink()).await.map_err(|e| format!("pulling {image}: {e}"))?;

        self.set_state("restarting", "");
        let mut spec = ContainerSpec {
            name: HELPER_NAME.into(),
            image: image.clone(),
            cmd: vec!["self-update".into(), me.id.clone().unwrap_or_default(), image.clone()],
            labels: HashMap::from([("dockfly.role".to_string(), "updater".to_string())]),
            no_healthcheck: true,
            ..Default::default()
        };
        if self.socket.starts_with("tcp://") {
            // Behind a socket proxy: the helper reaches it over the same network.
            spec.env = vec![format!("DOCKFLY_DOCKER_SOCKET={}", self.socket)];
            spec.network = me
                .network_settings
                .as_ref()
                .and_then(|s| s.networks.as_ref())
                .and_then(|n| n.keys().min().cloned())
                .unwrap_or_default();
        } else {
            let source = self.socket_source(&me).unwrap_or_default();
            spec.binds = vec![format!("{source}:/var/run/docker.sock")];
            spec.env = vec!["DOCKFLY_DOCKER_SOCKET=/var/run/docker.sock".into()];
        }
        docker.remove_container_keep_volumes(HELPER_NAME).await.map_err(|e| e.to_string())?;
        let id = docker.create_container(&spec).await.map_err(|e| format!("creating the helper: {e}"))?;
        docker.start_container(&id).await.map_err(|e| format!("starting the helper: {e}"))?;
        Ok(()) // the helper will stop this container in a few seconds
    }

    /// The database copy and the archive: `pre-update.tar.gz`, written aside and renamed.
    async fn backup(&self) -> Result<(), String> {
        let snap = backup::Snapshot::new(&self.data_dir).map_err(|e| e.to_string())?;
        self.store.snapshot(snap.path()).await.map_err(|e| format!("copying the database: {e}"))?;
        let (dir, version) = (self.data_dir.clone(), self.version.clone());
        tokio::task::spawn_blocking(move || write_backup(snap.path(), &dir, &version))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    /// On startup, removes the helper of a previous update once it finishes (the container
    /// starting up is precisely the one the helper created or restarted, so the helper may still
    /// be alive for a few seconds). If that update failed and rolled back, it leaves the reason
    /// for the panel.
    pub async fn cleanup(&self) {
        let Some(docker) = &self.docker else { return };
        let mut finished = None;
        for _ in 0..150 {
            // Up to 5 minutes.
            let Ok(info) = docker.inspect_full(HELPER_NAME).await else { return }; // there is no helper
            let state = info.state.unwrap_or_default();
            if !state.running.unwrap_or(false) {
                finished = Some(state);
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let Some(state) = finished else { return };
        if state.exit_code.unwrap_or(0) != 0 {
            let mut msg = "the update failed and rolled back to the previous version".to_string();
            if let Some(last) = last_log_line(docker).await {
                msg.push_str(": ");
                msg.push_str(&last);
            }
            self.set_state("failed", &msg);
        }
        let _ = docker.remove_container_keep_volumes(HELPER_NAME).await;
    }
}

/// Blocking: the backup into `pre-update.tar.gz.tmp` (0600), then renamed.
fn write_backup(snapshot: &Path, data_dir: &Path, version: &str) -> io::Result<()> {
    let path = data_dir.join("pre-update.tar.gz");
    let tmp = data_dir.join("pre-update.tar.gz.tmp");
    let written: io::Result<()> = (|| {
        let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        let mut out = BufWriter::new(file);
        backup::create(snapshot, data_dir, version, &mut out)?;
        out.flush()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, &path)
}

/// The last non-empty line the helper logged.
async fn last_log_line(docker: &Docker) -> Option<String> {
    let mut logs = std::pin::pin!(docker.logs(HELPER_NAME));
    let mut out = Vec::new();
    while let Some(Ok(chunk)) = logs.next().await {
        out.extend_from_slice(&chunk);
        if out.len() >= MAX_RELEASE_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&out).lines().rev().map(str::trim).find(|l| !l.is_empty()).map(String::from)
}

/// Parses `1.2.3` (or `v1.2.3`); `None` if it is not a version.
fn semver(v: &str) -> Option<[i64; 3]> {
    let parts: Vec<&str> = v.strip_prefix('v').unwrap_or(v).split('.').collect();
    let [a, b, c] = parts.as_slice() else { return None };
    Some([a.parse().ok()?, b.parse().ok()?, c.parse().ok()?])
}

/// Whether `latest` is a later version than `current`.
pub fn newer(current: &str, latest: &str) -> bool {
    match (semver(current), semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// The image to update to from `reference` (the current container's): with `:latest`, the same
/// one (it is pulled again); with a version (`:0.3.0`), the new version. Other tags (`:edge`, a
/// digest) are left alone.
pub fn target_image(reference: &str, version: &str) -> Option<String> {
    if reference.contains('@') {
        return None;
    }
    let (repo, tag) = match (reference.rfind(':'), reference.rfind('/')) {
        // A colon after the last slash starts the tag (before it, it is a registry's port).
        (Some(i), slash) if Some(i) > slash => (&reference[..i], &reference[i + 1..]),
        _ => (reference, "latest"),
    };
    if tag == "latest" {
        Some(format!("{repo}:latest"))
    } else if semver(tag).is_some() {
        Some(format!("{repo}:{version}"))
    } else {
        None
    }
}

/// The helper itself (`dockfly self-update <container> <image>`): it stops the Dockfly
/// container, creates an identical one with the new image and waits for it to be healthy. If
/// anything fails, it rolls back.
pub async fn helper(docker: &Docker, target: &str, image: &str) -> Result<()> {
    let old = docker.inspect_full(target).await?;
    let old_id = old.id.clone().unwrap_or_default();
    let raw_name = old.name.as_deref().unwrap_or("");
    let name = raw_name.strip_prefix('/').unwrap_or(raw_name).to_string();
    // Give the panel time to answer before stopping it.
    tokio::time::sleep(PANEL_GRACE).await;
    tracing::info!(container = %name, "stopping Dockfly");
    if let Err(e) = docker.stop_container(&old_id, STOP_TIMEOUT).await {
        // It may have stopped halfway: do not leave Dockfly down.
        let _ = docker.start_container(&old_id).await;
        return Err(anyhow!("stopping {name}: {e}"));
    }
    if let Err(e) = docker.rename_container(&old_id, &format!("{name}-pre-update")).await {
        let _ = docker.start_container(&old_id).await;
        return Err(anyhow!("renaming {name}: {e}"));
    }
    tracing::info!(image, "creating Dockfly with the new image");
    let new_id = match docker.clone_container(&old, &name, image).await {
        Ok(id) => id,
        Err(e) => return Err(roll_back(docker, &old_id, &name, None, format!("creating the new container: {e}")).await),
    };
    if let Err(e) = docker.start_container(&new_id).await {
        return Err(roll_back(docker, &old_id, &name, Some(&new_id), format!("starting the new container: {e}")).await);
    }
    if let Err(e) = docker.wait_healthy(&new_id, HEALTHY_TIMEOUT).await {
        return Err(roll_back(docker, &old_id, &name, Some(&new_id), format!("the new version failed: {e}")).await);
    }
    tracing::info!(image, "Dockfly updated");
    Ok(docker.remove_container_keep_volumes(&old_id).await?)
}

/// Puts the old container back: the new one (if it was created) goes first, because it has the
/// name the old one needs.
async fn roll_back(docker: &Docker, old_id: &str, name: &str, new_id: Option<&str>, cause: String) -> anyhow::Error {
    tracing::error!(error = %cause, "the new version did not start properly: rolling back to the previous one");
    if let Some(id) = new_id {
        let _ = docker.remove_container_keep_volumes(id).await;
    }
    let _ = docker.rename_container(old_id, name).await;
    match docker.start_container(old_id).await {
        Ok(()) => anyhow::Error::msg(cause),
        Err(e) => anyhow!("{cause}; and the previous version could not be started again: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::routing::get;

    use super::*;

    #[test]
    fn newer_compares_versions() {
        for (cur, latest, want) in [
            ("0.3.0", "0.3.1", true),
            ("0.3.0", "0.10.0", true),
            ("0.9.9", "1.0.0", true),
            ("0.3.0", "0.3.0", false),
            ("0.4.0", "0.3.9", false),
            ("edge", "0.3.0", false),
            ("dev", "0.3.0", false),
            ("0.3.0", "rc1", false),
        ] {
            assert_eq!(newer(cur, latest), want, "newer({cur}, {latest})");
        }
    }

    #[test]
    fn target_image_follows_the_tag() {
        for (reference, want) in [
            ("ghcr.io/oswaldohuillca/dockfly:latest", Some("ghcr.io/oswaldohuillca/dockfly:latest")),
            ("ghcr.io/oswaldohuillca/dockfly", Some("ghcr.io/oswaldohuillca/dockfly:latest")),
            ("ghcr.io/oswaldohuillca/dockfly:0.3.0", Some("ghcr.io/oswaldohuillca/dockfly:0.4.1")),
            ("localhost:5000/dockfly:latest", Some("localhost:5000/dockfly:latest")),
            ("localhost:5000/dockfly", Some("localhost:5000/dockfly:latest")),
            ("ghcr.io/oswaldohuillca/dockfly:edge", None),
            ("ghcr.io/oswaldohuillca/dockfly@sha256:abc", None),
            ("dockfly@sha256:abc", None),
        ] {
            assert_eq!(target_image(reference, "0.4.1").as_deref(), want, "{reference}");
        }
    }

    /// A GitHub that answers `status` with the release, counting its hits.
    async fn github(status: u16, hits: Arc<AtomicUsize>) -> String {
        let app = Router::new().route(
            &format!("/repos/{REPO}/releases/latest"),
            get(move || {
                hits.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body = r#"{"tag_name":"v0.4.0","html_url":"https://github.com/x/releases/v0.4.0","body":"release notes"}"#;
                    (axum::http::StatusCode::from_u16(status).unwrap(), body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    async fn updater(version: &str, api: String) -> (Updater, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("dockfly.db")).await.unwrap());
        (Updater::new(None, store, dir.path().to_path_buf(), version, "/var/run/docker.sock".into()).with_api(api), dir)
    }

    #[tokio::test]
    async fn latest_from_github() {
        let hits = Arc::new(AtomicUsize::new(0));
        let (u, _dir) = updater("0.3.0", github(200, hits.clone()).await).await;
        let info = u.info().await;
        let latest = info.latest.expect("the release");
        assert_eq!((latest.version.as_str(), latest.notes.as_str()), ("0.4.0", "release notes"));
        assert!(info.available);
        // Without Docker there is a new version, but it cannot be updated from the panel.
        assert!(!info.can_update);
        assert_eq!(info.reason, REASON_NOT_IN_DOCKER);
        // Cached: asking again does not go back to GitHub.
        u.latest().await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn github_errors_name_the_status() {
        let (u, _dir) = updater("0.3.0", github(500, Arc::default()).await).await;
        assert_eq!(u.latest().await.unwrap_err().to_string(), "GitHub responded 500 Internal Server Error");
        let info = u.info().await;
        assert!(info.latest.is_none() && !info.can_update);
        assert_eq!(info.error, "could not check the latest version: GitHub responded 500 Internal Server Error");
    }

    #[test]
    fn info_json_omits_empty_reason_and_error() {
        let info = Info {
            current: "0.3.0".into(),
            latest: None,
            available: false,
            can_update: false,
            reason: String::new(),
            state: String::new(),
            error: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&info).unwrap(),
            r#"{"current":"0.3.0","latest":null,"available":false,"can_update":false,"state":""}"#
        );
    }
}
