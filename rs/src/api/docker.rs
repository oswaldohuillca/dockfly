//! `/api/docker`: the containers a proxy host can point at, and connecting a target container to
//! Dockfly's network (Go's `internal/api/docker.go`).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use super::AppState;
use super::errors::{ApiError, internal};

pub fn routes() -> Router<AppState> {
    Router::new().route("/docker/containers", get(containers))
}

/// `GET /api/docker/containers`.
async fn containers(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let Some(docker) = &st.docker else { return Ok(Json(json!({"available": false, "containers": []}))) };
    if !docker.available().await {
        return Ok(Json(json!({"available": false, "containers": []})));
    }
    let containers = docker.list_containers().await.map_err(internal)?;
    // Outside Docker (development) Dockfly has no networks: `null`, like Go's nil slice.
    let self_networks = docker.self_networks().await.ok().filter(|n| !n.is_empty());
    Ok(Json(json!({"available": true, "self_networks": self_networks, "containers": containers})))
}

/// Connects the target container to Dockfly's network if they don't share one, so that the proxy
/// can resolve it by name. The error is a warning for the panel, with Go's text.
pub async fn ensure_reachable(st: &AppState, container: &str) -> Result<(), String> {
    let Some(docker) = &st.docker else {
        return Err("Docker isn't available: couldn't check the container's network".into());
    };
    // An app's name is a network alias of its current container, which every deploy puts on
    // Dockfly's network.
    let apps = st.store.list_apps().await.unwrap_or_default();
    if apps.iter().any(|a| a.name == container && a.server_id.is_none() && a.source != crate::store::APP_SOURCE_COMPOSE) {
        return Ok(());
    }
    let self_nets = match docker.self_networks().await {
        Ok(nets) if !nets.is_empty() => nets,
        _ => return Ok(()), // Dockfly isn't running in a container; nothing to connect.
    };
    let containers = docker.list_containers().await.map_err(|e| format!("couldn't list containers: {e}"))?;
    let Some(target) = containers.iter().find(|c| c.name == container) else {
        return Err(format!(
            "container \"{container}\" doesn't exist yet; the proxy will route to it once it's on Dockfly's network"
        ));
    };
    if target.networks.iter().any(|n| self_nets.contains(n)) {
        return Ok(());
    }
    let network = &st.config.docker_network;
    let network = if !network.is_empty() && self_nets.contains(network) { network } else { &self_nets[0] };
    docker
        .connect_network(network, container)
        .await
        .map_err(|e| format!("couldn't connect \"{container}\" to the \"{network}\" network: {e}"))?;
    tracing::info!(container, network = %network, "container connected to Dockfly's network");
    Ok(())
}
