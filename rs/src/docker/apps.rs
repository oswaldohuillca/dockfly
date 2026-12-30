//! App containers and image builds (Go's `apps.go`).

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};

use bollard::models::{
    ContainerCreateBody, ContainerUpdateBody, EndpointSettings, HostConfig, HostConfigLogConfig, NetworkingConfig,
    RestartPolicyNameEnum,
};
use bollard::query_parameters::{BuildImageOptions, CreateContainerOptions};
use chrono::{DateTime, Utc};
use futures_util::{Stream, StreamExt};
use hyper::body::Bytes;

use super::client::networks;
use super::containers::{non_empty, restart_policy, volume_mounts};
use super::{Docker, Error, memory_bytes};

/// An app container. Unlike builds, these are long-running services the user trusts (a database
/// needs its capabilities just to start up).
/// Never prints `env`: it holds the app's secrets.
#[derive(Clone, Default)]
pub struct AppSpec {
    pub name: String,
    pub image: String,
    /// Empty: the image's own.
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub labels: HashMap<String, String>,
    pub network: String,
    /// Names other apps use to find it.
    pub aliases: Vec<String>,
    /// Volume → path.
    pub volumes: BTreeMap<String, String>,
    pub memory_mb: i64,
    pub cpus: f64,
}

impl std::fmt::Debug for AppSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppSpec")
            .field("name", &self.name)
            .field("image", &self.image)
            .field("cmd", &self.cmd)
            .field("env", &format_args!("[{} hidden]", self.env.len()))
            .field("labels", &self.labels)
            .field("network", &self.network)
            .field("aliases", &self.aliases)
            .field("volumes", &self.volumes)
            .field("memory_mb", &self.memory_mb)
            .field("cpus", &self.cpus)
            .finish()
    }
}

/// The state of a container.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    /// created, running, restarting, exited…
    pub status: String,
    pub running: bool,
    pub restarting: bool,
    pub exit_code: i64,
    pub oom_killed: bool,
    /// `""` when the image defines no HEALTHCHECK; starting, healthy, unhealthy.
    pub health: String,
    pub started_at: Option<DateTime<Utc>>,
    /// Network → IP.
    pub ips: BTreeMap<String, String>,
    pub labels: HashMap<String, String>,
}

/// The body Go sends to `/containers/create` for an app. No restart policy: while the deploy
/// checks that it starts up fine, a crash must stay crashed (with its exit code). Once it is
/// ready, `keep_running` sets unless-stopped.
/// `0001-01-01T00:00:00Z` in Unix seconds.
const GO_ZERO_TIME: i64 = -62_135_596_800;

pub(super) fn app_body(spec: &AppSpec) -> ContainerCreateBody {
    let host = HostConfig {
        restart_policy: Some(restart_policy(RestartPolicyNameEnum::NO)),
        init: Some(true),
        // Log rotation: a chatty service must not fill up the disk.
        log_config: Some(HostConfigLogConfig {
            typ: Some("json-file".into()),
            config: Some(HashMap::from([("max-size".into(), "10m".into()), ("max-file".into(), "3".into())])),
        }),
        memory: (spec.memory_mb > 0).then(|| memory_bytes(spec.memory_mb)),
        nano_cpus: (spec.cpus > 0.0).then_some((spec.cpus * 1e9) as i64),
        mounts: volume_mounts(&spec.volumes),
        ..Default::default()
    };
    let networking = non_empty(&spec.network).map(|network| {
        let endpoint = EndpointSettings { aliases: Some(spec.aliases.clone()), ..Default::default() };
        NetworkingConfig { endpoints_config: Some(HashMap::from([(network, endpoint)])) }
    });
    ContainerCreateBody {
        image: Some(spec.image.clone()),
        env: Some(spec.env.clone()),
        labels: Some(spec.labels.clone()),
        cmd: (!spec.cmd.is_empty()).then(|| spec.cmd.clone()),
        host_config: Some(host),
        networking_config: networking,
        ..Default::default()
    }
}

impl Docker {
    /// Creates an app's container and returns its ID.
    pub async fn create_app_container(&self, spec: &AppSpec) -> Result<String, Error> {
        let options = CreateContainerOptions { name: Some(spec.name.clone()), ..Default::default() };
        Ok(self.short.create_container(Some(options), app_body(spec)).await?.id)
    }

    pub async fn inspect_container(&self, id: &str) -> Result<ContainerInfo, Error> {
        let raw = self.short.inspect_container(id, None).await?;
        let state = raw.state.clone().unwrap_or_default();
        Ok(ContainerInfo {
            ips: networks(raw.network_settings.as_ref()).map(|(n, e)| (n.clone(), e.ip_address.clone().unwrap_or_default())).collect(),
            id: raw.id.unwrap_or_default(),
            name: raw.name.unwrap_or_default().trim_start_matches('/').to_string(),
            status: state.status.map(|s| s.to_string()).unwrap_or_default(),
            running: state.running.unwrap_or(false),
            restarting: state.restarting.unwrap_or(false),
            exit_code: state.exit_code.unwrap_or(0),
            oom_killed: state.oom_killed.unwrap_or(false),
            health: state.health.and_then(|h| h.status).map(|s| s.to_string()).unwrap_or_default(),
            // Docker reports a container never started with Go's zero time.
            started_at: state
                .started_at
                .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
                .map(|t| t.to_utc())
                .filter(|t| t.timestamp() != GO_ZERO_TIME),
            labels: raw.config.and_then(|c| c.labels).unwrap_or_default(),
        })
    }

    /// Makes Docker restart the container if it crashes or the server reboots (unless-stopped).
    pub async fn keep_running(&self, id: &str) -> Result<(), Error> {
        let body = ContainerUpdateBody {
            restart_policy: Some(restart_policy(RestartPolicyNameEnum::UNLESS_STOPPED)),
            ..Default::default()
        };
        self.short.update_container(id, body).await?;
        Ok(())
    }

    /// Builds an image from a tar context (the repository) and writes the build output to `log`.
    /// An error midway through the build arrives inside the stream, as with a pull.
    pub async fn build_image(
        &self,
        tag: &str,
        dockerfile: &str,
        memory_mb: i64,
        context: impl Stream<Item = io::Result<Bytes>> + Send + 'static,
        log: &mut (dyn Write + Send),
    ) -> Result<(), Error> {
        let mut options = BuildImageOptions {
            t: Some(tag.into()),
            rm: true,
            forcerm: true,
            memory: (memory_mb > 0).then(|| memory_bytes(memory_mb)),
            ..Default::default()
        };
        if !dockerfile.is_empty() {
            options.dockerfile = dockerfile.into();
        }
        let mut stream = self.long.build_image(options, None, Some(bollard::body_try_stream(context)));
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(msg) => {
                    if let Some(s) = msg.stream.filter(|s| !s.is_empty()) {
                        log.write_all(s.as_bytes())?;
                    }
                }
                Err(bollard::errors::Error::DockerStreamError { error }) => return Err(Error::Other(error.trim().into())),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn app_bodies_match_go() {
        let spec = AppSpec {
            name: "dockfly-app-api-3".into(),
            image: "nginx:latest".into(),
            network: "dockfly".into(),
            aliases: vec!["api".into()],
            volumes: BTreeMap::from([("dockfly-app-api-data".into(), "/data".into())]),
            ..Default::default()
        };
        let body = serde_json::to_value(app_body(&spec)).unwrap();
        let host = &body["HostConfig"];
        assert_eq!(host["RestartPolicy"], json!({"Name": "no"}));
        assert_eq!(host["Init"], json!(true));
        assert_eq!(host["LogConfig"], json!({"Type": "json-file", "Config": {"max-size": "10m", "max-file": "3"}}));
        assert!(host.get("Memory").is_none() && host.get("NanoCpus").is_none() && host.get("Binds").is_none());
        assert_eq!(host["Mounts"], json!([{"Type": "volume", "Source": "dockfly-app-api-data", "Target": "/data"}]));
        assert_eq!(body["NetworkingConfig"], json!({"EndpointsConfig": {"dockfly": {"Aliases": ["api"]}}}));
        assert!(body.get("Cmd").is_none());

        let spec = AppSpec { memory_mb: 256, cpus: 0.5, cmd: vec!["npm".into(), "start".into()], network: String::new(), ..spec };
        let body = serde_json::to_value(app_body(&spec)).unwrap();
        assert_eq!(body["HostConfig"]["Memory"], json!(256i64 << 20));
        assert_eq!(body["HostConfig"]["NanoCpus"], json!(500_000_000i64));
        assert_eq!(body["Cmd"], json!(["npm", "start"]));
        assert!(body.get("NetworkingConfig").is_none());
    }
}
