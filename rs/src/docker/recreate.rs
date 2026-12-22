//! Recreating a container with another image: what Dockfly's self-update needs (Go's `recreate.go`).

use std::collections::HashSet;
use std::time::Duration;

use bollard::models::{ContainerCreateBody, ContainerInspectResponse, ContainerStateStatusEnum, HealthStatusEnum};
use bollard::query_parameters::{CreateContainerOptions, RemoveContainerOptions, RenameContainerOptions};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::{Docker, Error};

/// How often `wait_healthy` looks.
const POLL: Duration = Duration::from_secs(2);

impl Docker {
    /// A container's full configuration.
    pub async fn inspect_full(&self, id: &str) -> Result<ContainerInspectResponse, Error> {
        Ok(self.short.inspect_container(id, None).await?)
    }

    pub async fn rename_container(&self, id: &str, name: &str) -> Result<(), Error> {
        Ok(self.short.rename_container(id, RenameContainerOptions { name: name.into() }).await?)
    }

    /// Deletes a container without touching its anonymous volumes (Dockfly's own data may live in
    /// one: `VOLUME /data`). It no longer existing is not an error.
    pub async fn remove_container_keep_volumes(&self, id: &str) -> Result<(), Error> {
        let options = RemoveContainerOptions { force: true, v: false, link: false };
        match self.short.remove_container(id, Some(options)).await.map_err(Error::from) {
            Err(e) if e.is_not_found() => Ok(()),
            r => r,
        }
    }

    /// Creates (without starting it) a container called `name` with the same configuration as
    /// `old` but another image: volumes, ports, networks, environment, restart policy and labels.
    pub async fn clone_container(&self, old: &ContainerInspectResponse, name: &str, image: &str) -> Result<String, Error> {
        let body = clone_body(old, image).map_err(|e| Error::Other(format!("copying the configuration: {e}")))?;
        let options = CreateContainerOptions { name: Some(name.into()), ..Default::default() };
        Ok(self.short.create_container(Some(options), body).await?.id)
    }

    /// Waits for the container to be running and, when it has a healthcheck, healthy. It fails if
    /// the container stops, is reported unhealthy, or `timeout` goes by.
    pub async fn wait_healthy(&self, id: &str, timeout: Duration) -> Result<(), Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let state = self.inspect_full(id).await?.state.unwrap_or_default();
            let running = state.running.unwrap_or(false);
            let health = state.health.as_ref().map(|h| h.status);
            if !running && state.status != Some(ContainerStateStatusEnum::CREATED) {
                return Err(Error::Other(format!("the container stopped (exit code {})", state.exit_code.unwrap_or(0))));
            }
            match health {
                None if running => return Ok(()),
                Some(Some(HealthStatusEnum::HEALTHY)) => return Ok(()),
                Some(Some(HealthStatusEnum::UNHEALTHY)) => return Err(Error::Other("the healthcheck is failing".into())),
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(Error::Other(format!("did not become healthy within {}", go_duration(timeout))));
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

/// `3m0s`, as Go prints a duration (whole seconds are all that is used here).
fn go_duration(d: Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, s % 3600 / 60, s % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m{s}s"),
        _ => format!("{h}h{m}m{s}s"),
    }
}

/// A value as a JSON object (empty for `None`).
fn object<T: Serialize>(v: Option<&T>) -> Result<Map<String, Value>, serde_json::Error> {
    Ok(match serde_json::to_value(v)? {
        Value::Object(m) => m,
        _ => Map::new(),
    })
}

/// Go's edits to the inspected container, as the body of a create. Both sides use Docker's
/// PascalCase names, so the inspected `Config` and `HostConfig` go through JSON.
fn clone_body(old: &ContainerInspectResponse, image: &str) -> Result<ContainerCreateBody, serde_json::Error> {
    let id = old.id.as_deref().unwrap_or("");
    let short = id.get(..12).unwrap_or(id);

    let mut cfg = object(old.config.as_ref())?;
    cfg.insert("Image".into(), image.into());
    // Docker uses the short ID as the hostname: the new container must get its own (Dockfly
    // recognises itself by it).
    if cfg.get("Hostname").and_then(Value::as_str) == Some(short) {
        cfg.remove("Hostname");
    }
    // The old image's labels (version…) must not carry over to the new one.
    if let Some(Value::Object(labels)) = cfg.get_mut("Labels") {
        labels.retain(|k, _| !k.starts_with("org.opencontainers.image."));
    }

    let mut host = object(old.host_config.as_ref())?;
    // Anonymous volumes (`VOLUME /data` with nothing mounted) are not in HostConfig: without this
    // the new container would start with /data empty.
    let mut declared: HashSet<String> = HashSet::new();
    if let Some(Value::Array(binds)) = host.get("Binds") {
        declared.extend(binds.iter().filter_map(Value::as_str).filter_map(|b| b.split(':').nth(1)).map(String::from));
    }
    let mut mounts = match host.remove("Mounts") {
        Some(Value::Array(m)) => m,
        _ => Vec::new(),
    };
    declared.extend(mounts.iter().filter_map(|m| m.get("Target").and_then(Value::as_str)).map(String::from));
    for m in old.mounts.iter().flatten() {
        let dest = m.destination.as_deref().unwrap_or("");
        if m.typ.as_deref() == Some("volume") && !declared.contains(dest) {
            mounts.push(json!({"Type": "volume", "Source": m.name.clone().unwrap_or_default(), "Target": dest}));
        }
    }
    if !mounts.is_empty() {
        host.insert("Mounts".into(), Value::Array(mounts));
    }

    let mut endpoints = Map::new();
    for (net, ep) in old.network_settings.iter().flat_map(|s| s.networks.iter().flatten()) {
        let mut e = Map::new();
        if let Some(v) = &ep.ipam_config {
            e.insert("IPAMConfig".into(), serde_json::to_value(v)?);
        }
        if let Some(v) = &ep.links {
            e.insert("Links".into(), json!(v));
        }
        if let Some(v) = &ep.driver_opts {
            e.insert("DriverOpts".into(), json!(v));
        }
        // The old short ID is an alias Docker added by itself.
        let aliases: Vec<&String> = ep.aliases.iter().flatten().filter(|a| a.as_str() != short).collect();
        if !aliases.is_empty() {
            e.insert("Aliases".into(), json!(aliases));
        }
        endpoints.insert(net.clone(), Value::Object(e));
    }
    cfg.insert("HostConfig".into(), Value::Object(host));
    cfg.insert("NetworkingConfig".into(), json!({"EndpointsConfig": endpoints}));
    serde_json::from_value(Value::Object(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn old() -> ContainerInspectResponse {
        serde_json::from_value(json!({
            "Id": ID,
            "Name": "/dockfly",
            "Config": {
                "Hostname": "0123456789ab",
                "Image": "oswaldohuillca/dockfly:0.1.0",
                "Env": ["DOCKFLY_DATA_DIR=/data", "A=b"],
                "Cmd": ["serve"],
                "Entrypoint": ["/usr/local/bin/dockfly"],
                "Labels": {"org.opencontainers.image.version": "0.1.0", "org.opencontainers.image.title": "x", "mine": "yes"},
                "ExposedPorts": {"80/tcp": {}, "81/tcp": {}},
                "Volumes": {"/data": {}},
                "Healthcheck": {"Test": ["CMD", "/usr/local/bin/dockfly", "healthcheck"], "Interval": 30000000000i64}
            },
            "HostConfig": {
                "Binds": ["/var/run/docker.sock:/var/run/docker.sock", "named:/named:rw"],
                "PortBindings": {"80/tcp": [{"HostIp": "", "HostPort": "80"}]},
                "RestartPolicy": {"Name": "unless-stopped", "MaximumRetryCount": 0},
                "Mounts": [{"Type": "volume", "Source": "declared", "Target": "/declared"}]
            },
            "Mounts": [
                {"Type": "volume", "Name": "anon0", "Source": "/var/lib/docker/volumes/anon0/_data", "Destination": "/data"},
                {"Type": "volume", "Name": "named", "Source": "/var/lib/docker/volumes/named/_data", "Destination": "/named"},
                {"Type": "volume", "Name": "declared", "Source": "/x", "Destination": "/declared"},
                {"Type": "bind", "Source": "/var/run/docker.sock", "Destination": "/var/run/docker.sock"}
            ],
            "NetworkSettings": {"Networks": {
                "dockfly": {
                    "IPAMConfig": {"IPv4Address": "172.18.0.9"},
                    "Links": ["db:db"],
                    "DriverOpts": {"k": "v"},
                    "Aliases": ["0123456789ab", "dockfly"],
                    "IPAddress": "172.18.0.9",
                    "NetworkID": "abc"
                },
                "other": {"Aliases": ["0123456789ab"], "IPAddress": "10.0.0.2"}
            }}
        }))
        .unwrap()
    }

    fn body() -> Value {
        serde_json::to_value(clone_body(&old(), "oswaldohuillca/dockfly:0.2.0").unwrap()).unwrap()
    }

    #[test]
    fn clone_keeps_the_settings_and_changes_the_image() {
        let b = body();
        assert_eq!(b["Image"], "oswaldohuillca/dockfly:0.2.0");
        assert_eq!(b["Env"], json!(["DOCKFLY_DATA_DIR=/data", "A=b"]));
        assert_eq!(b["Cmd"], json!(["serve"]));
        assert_eq!(b["Entrypoint"], json!(["/usr/local/bin/dockfly"]));
        assert_eq!(b["Healthcheck"]["Test"], json!(["CMD", "/usr/local/bin/dockfly", "healthcheck"]));
        assert_eq!(b["ExposedPorts"], json!({"80/tcp": {}, "81/tcp": {}}));
        assert_eq!(b["HostConfig"]["Binds"], json!(["/var/run/docker.sock:/var/run/docker.sock", "named:/named:rw"]));
        assert_eq!(b["HostConfig"]["PortBindings"]["80/tcp"][0]["HostPort"], "80");
        assert_eq!(b["HostConfig"]["RestartPolicy"]["Name"], "unless-stopped");
    }

    #[test]
    fn clone_drops_image_labels_and_the_short_id_hostname() {
        let b = body();
        assert_eq!(b["Labels"], json!({"mine": "yes"}));
        assert!(b.get("Hostname").is_none());
        // A hostname the user chose stays.
        let mut o = old();
        o.config.as_mut().unwrap().hostname = Some("panel".into());
        let b = serde_json::to_value(clone_body(&o, "x").unwrap()).unwrap();
        assert_eq!(b["Hostname"], "panel");
    }

    #[test]
    fn clone_adds_only_the_anonymous_volume() {
        let mounts = body()["HostConfig"]["Mounts"].clone();
        assert_eq!(
            mounts,
            json!([
                {"Type": "volume", "Source": "declared", "Target": "/declared"},
                {"Type": "volume", "Source": "anon0", "Target": "/data"}
            ])
        );
    }

    #[test]
    fn clone_keeps_the_network_settings_without_the_short_id_alias() {
        let b = body();
        let eps = &b["NetworkingConfig"]["EndpointsConfig"];
        assert_eq!(eps["dockfly"]["Aliases"], json!(["dockfly"]));
        assert_eq!(eps["dockfly"]["IPAMConfig"]["IPv4Address"], "172.18.0.9");
        assert_eq!(eps["dockfly"]["Links"], json!(["db:db"]));
        assert_eq!(eps["dockfly"]["DriverOpts"], json!({"k": "v"}));
        // Only what Docker did not assign itself: no IP, no network ID.
        assert!(eps["dockfly"].get("IPAddress").is_none() && eps["dockfly"].get("NetworkID").is_none());
        assert!(eps["other"].get("Aliases").is_none());
    }

    #[test]
    fn durations_print_like_go() {
        assert_eq!(go_duration(Duration::from_secs(180)), "3m0s");
        assert_eq!(go_duration(Duration::from_secs(45)), "45s");
        assert_eq!(go_duration(Duration::from_secs(3725)), "1h2m5s");
    }
}
