//! Build and helper containers, images, archives, logs and volumes (Go's `containers.go`).

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::time::Duration;

use bollard::models::{
    ContainerCreateBody, CreateImageInfo, HealthConfig, HostConfig, Mount, MountType, RestartPolicy, RestartPolicyNameEnum,
    VolumeCreateRequest,
};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptions, DownloadFromContainerOptions, InspectImageOptions, ListContainersOptions,
    LogsOptions, PruneBuildOptionsBuilder, PruneImagesOptionsBuilder, RemoveContainerOptions, RemoveImageOptions, RemoveVolumeOptions, UploadToContainerOptions, WaitContainerOptions,
};
use futures_util::{Stream, StreamExt, TryStreamExt};
use hyper::body::Bytes;

use super::{Docker, Error, memory_bytes};

/// The subset of a container's configuration that builds and Dockfly's helpers use.
#[derive(Clone, Debug, Default)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub user: String,
    pub working_dir: String,
    pub labels: HashMap<String, String>,
    pub memory_mb: i64,
    pub cpus: f64,
    pub pids_limit: i64,
    /// Named volumes: name → path inside the container.
    pub volumes: BTreeMap<String, String>,
    /// Keeps the default capabilities (only Dockfly's own helpers, which never run user code).
    pub keep_caps: bool,
    /// Host paths (`source:target`). Helpers only.
    pub binds: Vec<String>,
    /// The container's network instead of bridge, when not empty.
    pub network: String,
    /// The restart policy (`""` = do not restart).
    pub restart: String,
    /// Mounts the root filesystem read-only.
    pub read_only: bool,
    /// Turns off the image's healthcheck.
    pub no_healthcheck: bool,
}

/// Named volumes as Docker mounts.
pub(super) fn volume_mounts(volumes: &BTreeMap<String, String>) -> Option<Vec<Mount>> {
    let mounts: Vec<Mount> = volumes
        .iter()
        .map(|(name, target)| Mount {
            typ: Some(MountType::VOLUME),
            source: Some(name.clone()),
            target: Some(target.clone()),
            ..Default::default()
        })
        .collect();
    (!mounts.is_empty()).then_some(mounts)
}

pub(super) fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

pub(super) fn restart_policy(name: RestartPolicyNameEnum) -> RestartPolicy {
    RestartPolicy { name: Some(name), maximum_retry_count: None }
}

/// The body Go sends to `/containers/create` for a build or helper container.
pub(super) fn container_body(spec: &ContainerSpec) -> ContainerCreateBody {
    // An unknown name never gets here: `create_container` refuses it first.
    let restart = non_empty(&spec.restart).and_then(|r| r.parse::<RestartPolicyNameEnum>().ok());
    let host = HostConfig {
        memory: Some(memory_bytes(spec.memory_mb)),
        memory_swap: Some(memory_bytes(spec.memory_mb)), // no extra swap
        nano_cpus: Some((spec.cpus * 1e9) as i64),
        pids_limit: Some(spec.pids_limit),
        security_opt: Some(vec!["no-new-privileges".into()]),
        init: Some(true), // reaps the orphan processes left by scripts
        cap_drop: (!spec.keep_caps).then(|| vec!["ALL".into()]),
        mounts: volume_mounts(&spec.volumes),
        binds: (!spec.binds.is_empty()).then(|| spec.binds.clone()),
        network_mode: non_empty(&spec.network),
        restart_policy: restart.map(restart_policy),
        readonly_rootfs: spec.read_only.then_some(true),
        ..Default::default()
    };
    ContainerCreateBody {
        image: Some(spec.image.clone()),
        cmd: (!spec.cmd.is_empty()).then(|| spec.cmd.clone()),
        env: Some(spec.env.clone()),
        user: non_empty(&spec.user),
        working_dir: non_empty(&spec.working_dir),
        labels: Some(spec.labels.clone()),
        // No TTY: tools then skip the \r progress bars (unreadable in a log) and the logs arrive
        // multiplexed.
        tty: Some(false),
        healthcheck: spec.no_healthcheck.then(|| HealthConfig { test: Some(vec!["NONE".into()]), ..Default::default() }),
        host_config: Some(host),
        ..Default::default()
    }
}

/// Adds `:latest` when the reference carries no tag or digest: without a tag, the Docker API
/// would pull every tag of the image.
pub fn with_default_tag(reference: &str) -> String {
    let last = reference.rsplit('/').next().unwrap_or(reference);
    if reference.contains('@') || last.contains(':') {
        return reference.to_string();
    }
    format!("{reference}:latest")
}

/// The line a pull's progress message leaves in the log: per-layer progress is just noise.
fn pull_line(msg: &CreateImageInfo) -> Option<String> {
    let id = msg.id.as_deref().unwrap_or("");
    let status = msg.status.as_deref().unwrap_or("");
    (id.is_empty() || status.starts_with("Pull complete") || status.starts_with("Digest")).then(|| format!("{id} {status}\n"))
}

impl Docker {
    /// Creates a build or helper container and returns its ID.
    pub async fn create_container(&self, spec: &ContainerSpec) -> Result<String, Error> {
        // Go passes any name through and Docker refuses an unknown one; bollard's enum cannot carry
        // it, so the refusal is Docker's, made here.
        if spec.restart.parse::<RestartPolicyNameEnum>().is_err() {
            let message = format!(
                "invalid restart policy: unknown policy '{}'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'",
                spec.restart
            );
            return Err(Error::Api { status: 400, message });
        }
        let options = CreateContainerOptions { name: non_empty(&spec.name), ..Default::default() };
        Ok(self.short.create_container(Some(options), container_body(spec)).await?.id)
    }

    pub async fn image_exists(&self, reference: &str) -> Result<bool, Error> {
        match self.short.inspect_image(reference, None::<InspectImageOptions>).await.map_err(Error::from) {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Downloads an image and writes a summary of the progress to `log`. An error midway through
    /// the download arrives inside the stream, with status 200.
    pub async fn pull_image(&self, reference: &str, log: &mut (dyn Write + Send)) -> Result<(), Error> {
        let options = CreateImageOptions { from_image: Some(with_default_tag(reference)), ..Default::default() };
        let mut stream = self.long.create_image(Some(options), None, None);
        while let Some(msg) = stream.next().await {
            if let Some(line) = pull_line(&msg?) {
                log.write_all(line.as_bytes())?;
            }
        }
        Ok(())
    }

    /// Deletes an image (the ones built for older deploys). It not existing is not an error.
    pub async fn remove_image(&self, reference: &str) -> Result<(), Error> {
        match self.short.remove_image(reference, None::<RemoveImageOptions>, None).await.map_err(Error::from) {
            Err(e) if e.is_not_found() => Ok(()),
            r => r.map(|_| ()),
        }
    }

    /// Deletes the untagged images no container uses: what a moved tag (`:latest` pulled again)
    /// and the stages of a multi-stage build leave behind. Returns the bytes freed.
    pub async fn prune_dangling_images(&self) -> Result<u64, Error> {
        let filters = HashMap::from([("dangling", vec!["true"])]);
        let options = PruneImagesOptionsBuilder::new().filters(&filters).build();
        let res = self.long.prune_images(Some(options)).await?;
        Ok(res.space_reclaimed.unwrap_or(0).max(0) as u64)
    }

    /// Deletes the build cache entries matching `until` (a duration such as `168h`: unused for
    /// that long). Returns the bytes freed.
    pub async fn prune_build_cache(&self, until: &str) -> Result<u64, Error> {
        let filters = HashMap::from([("until", vec![until])]);
        let options = PruneBuildOptionsBuilder::new().filters(&filters).build();
        let res = self.long.prune_build(Some(options)).await?;
        Ok(res.space_reclaimed.unwrap_or(0).max(0) as u64)
    }

    pub async fn start_container(&self, id: &str) -> Result<(), Error> {
        self.short.start_container(id, None).await?;
        Ok(())
    }

    /// Extracts a tar inside the container, into `dir`.
    pub async fn put_archive(
        &self,
        id: &str,
        dir: &str,
        body: impl Stream<Item = io::Result<Bytes>> + Send + 'static,
    ) -> Result<(), Error> {
        let options = UploadToContainerOptions { path: dir.into(), ..Default::default() };
        self.long.upload_to_container(id, Some(options), bollard::body_try_stream(body)).await?;
        Ok(())
    }

    /// The contents of `path` as a tar. Entries start with the base name of `path`
    /// (`dist/index.html`).
    pub fn get_archive(&self, id: &str, path: &str) -> impl Stream<Item = Result<Bytes, Error>> + Send + use<> {
        let options = DownloadFromContainerOptions { path: path.into() };
        self.long.download_from_container(id, Some(options)).map_err(Error::from)
    }

    /// Follows the container's output (stdout and stderr, in the order they arrive) until it
    /// finishes.
    pub fn logs(&self, id: &str) -> impl Stream<Item = Result<Bytes, Error>> + Send + use<> {
        let options = LogsOptions { follow: true, stdout: true, stderr: true, ..Default::default() };
        self.long.logs(id, Some(options)).map_ok(|out| out.into_bytes()).map_err(Error::from)
    }

    /// Same, starting from its last `tail` lines.
    pub fn follow_logs(&self, id: &str, tail: usize) -> impl Stream<Item = Result<Bytes, Error>> + Send + use<> {
        let options = LogsOptions { follow: true, stdout: true, stderr: true, tail: tail.to_string(), ..Default::default() };
        self.long.logs(id, Some(options)).map_ok(|out| out.into_bytes()).map_err(Error::from)
    }

    /// Waits for the container to finish and returns its exit code.
    pub async fn wait(&self, id: &str) -> Result<i64, Error> {
        let options = WaitContainerOptions { condition: "not-running".into() };
        let mut stream = self.long.wait_container(id, Some(options));
        match stream.next().await {
            Some(Ok(r)) => match r.error.and_then(|e| e.message).filter(|m| !m.is_empty()) {
                Some(message) => Err(Error::Other(message)),
                None => Ok(r.status_code),
            },
            // bollard turns a non-zero code into an error; it is an error only with a message.
            Some(Err(bollard::errors::Error::DockerContainerWaitError { error, code })) => match error.is_empty() {
                true => Ok(code),
                false => Err(Error::Other(error)),
            },
            Some(Err(e)) => Err(e.into()),
            None => Err(Error::Other("Docker ended the wait without an answer".into())),
        }
    }

    /// Stops the container, giving it `timeout` to shut down cleanly (a database needs a few
    /// seconds to close its files). Already stopped is not an error.
    pub async fn stop_container(&self, id: &str, timeout: Duration) -> Result<(), Error> {
        let options = bollard::query_parameters::StopContainerOptions { t: Some(secs(timeout)), signal: None };
        self.long.stop_container(id, Some(options)).await?;
        Ok(())
    }

    pub async fn restart_container(&self, id: &str, timeout: Duration) -> Result<(), Error> {
        let options = bollard::query_parameters::RestartContainerOptions { t: Some(secs(timeout)), signal: None };
        self.long.restart_container(id, Some(options)).await?;
        Ok(())
    }

    /// Deletes the container (stopping it if need be) and its anonymous volumes. It no longer
    /// existing is not an error.
    pub async fn remove_container(&self, id: &str) -> Result<(), Error> {
        let options = RemoveContainerOptions { force: true, v: true, link: false };
        match self.short.remove_container(id, Some(options)).await.map_err(Error::from) {
            Err(e) if e.is_not_found() => Ok(()),
            r => r,
        }
    }

    /// The IDs of the containers, in any state, carrying a label.
    pub async fn containers_with_label(&self, label: &str) -> Result<Vec<String>, Error> {
        let filters = HashMap::from([("label".to_string(), vec![label.to_string()])]);
        let options = ListContainersOptions { all: true, filters: Some(filters), ..Default::default() };
        let raw = self.short.list_containers(Some(options)).await?;
        Ok(raw.into_iter().map(|c| c.id.unwrap_or_default()).collect())
    }

    pub async fn volume_exists(&self, name: &str) -> Result<bool, Error> {
        match self.short.inspect_volume(name).await.map_err(Error::from) {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub async fn create_volume(&self, name: &str, labels: HashMap<String, String>) -> Result<(), Error> {
        let req = VolumeCreateRequest { name: Some(name.into()), labels: Some(labels), ..Default::default() };
        self.short.create_volume(req).await?;
        Ok(())
    }

    /// Deletes a volume. It not existing is not an error.
    pub async fn remove_volume(&self, name: &str) -> Result<(), Error> {
        match self.short.remove_volume(name, Some(RemoveVolumeOptions { force: true })).await.map_err(Error::from) {
            Err(e) if e.is_not_found() => Ok(()),
            r => r,
        }
    }
}

/// Docker takes whole seconds, as Go's `int(timeout.Seconds())`.
fn secs(d: Duration) -> i32 {
    d.as_secs().min(i32::MAX as u64) as i32
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn with_default_tag_adds_latest() {
        assert_eq!(with_default_tag("nginx"), "nginx:latest");
        assert_eq!(with_default_tag("ghcr.io:5000/a/b"), "ghcr.io:5000/a/b:latest");
        assert_eq!(with_default_tag("a:1"), "a:1");
        assert_eq!(with_default_tag("a@sha256:abc"), "a@sha256:abc");
        assert_eq!(with_default_tag("ghcr.io:5000/a/b:2"), "ghcr.io:5000/a/b:2");
    }

    #[test]
    fn pull_summary() {
        let line = |v: Value| pull_line(&serde_json::from_value(v).unwrap());
        assert_eq!(line(json!({"status": "Downloading", "id": "abc", "progressDetail": {"current": 1}})), None);
        assert_eq!(line(json!({"status": "Pulling fs layer", "id": "abc"})), None);
        assert_eq!(line(json!({"status": "Pull complete", "id": "abc"})).as_deref(), Some("abc Pull complete\n"));
        assert_eq!(line(json!({"status": "Digest: sha256:1"})).as_deref(), Some(" Digest: sha256:1\n"));
        assert_eq!(
            line(json!({"status": "Status: Downloaded newer image for x:latest"})).as_deref(),
            Some(" Status: Downloaded newer image for x:latest\n")
        );
    }

    #[test]
    fn container_bodies_match_go() {
        let spec = ContainerSpec {
            name: "dockfly-build-1".into(),
            image: "oven/bun:1".into(),
            cmd: vec!["sh".into(), "-c".into(), "x".into()],
            memory_mb: 2048,
            cpus: 1.5,
            pids_limit: 512,
            volumes: BTreeMap::from([("cache".into(), "/cache".into())]),
            ..Default::default()
        };
        let body = serde_json::to_value(container_body(&spec)).unwrap();
        let host = &body["HostConfig"];
        assert_eq!(host["Memory"], json!(2048i64 << 20));
        assert_eq!(host["MemorySwap"], host["Memory"]);
        assert_eq!(host["NanoCpus"], json!(1_500_000_000i64));
        assert_eq!(host["PidsLimit"], json!(512));
        assert_eq!(host["SecurityOpt"], json!(["no-new-privileges"]));
        assert_eq!(host["Init"], json!(true));
        assert_eq!(host["CapDrop"], json!(["ALL"]));
        assert_eq!(host["Mounts"], json!([{"Type": "volume", "Source": "cache", "Target": "/cache"}]));
        assert!(host.get("Binds").is_none() && host.get("RestartPolicy").is_none() && host.get("NetworkMode").is_none());
        assert_eq!(body["Tty"], json!(false));
        assert!(body.get("Healthcheck").is_none());

        // NanoCpus is truncated, as Go's int64(cpus * 1e9).
        let spec = ContainerSpec { cpus: 0.3333333333333, keep_caps: true, binds: vec!["/a:/b".into()], ..spec };
        let body = serde_json::to_value(container_body(&spec)).unwrap();
        assert_eq!(body["HostConfig"]["NanoCpus"], json!(333_333_333i64));
        assert!(body["HostConfig"].get("CapDrop").is_none());
        assert_eq!(body["HostConfig"]["Binds"], json!(["/a:/b"]));

        let spec = ContainerSpec {
            network: "dockfly-egress".into(),
            restart: "unless-stopped".into(),
            read_only: true,
            no_healthcheck: true,
            ..Default::default()
        };
        let body = serde_json::to_value(container_body(&spec)).unwrap();
        assert_eq!(body["HostConfig"]["NetworkMode"], json!("dockfly-egress"));
        assert_eq!(body["HostConfig"]["RestartPolicy"], json!({"Name": "unless-stopped"}));
        assert_eq!(body["HostConfig"]["ReadonlyRootfs"], json!(true));
        assert_eq!(body["Healthcheck"], json!({"Test": ["NONE"]}));
        assert!(body["HostConfig"].get("Mounts").is_none());
    }
}
