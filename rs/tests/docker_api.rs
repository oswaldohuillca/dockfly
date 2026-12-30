//! Docker in the rest of the API: the container list, connecting a proxy target to Dockfly's
//! network, the streams' `published` and the status (Go's `docker.go`, `streams.go`, `server.go`).

mod common;

use std::collections::BTreeMap;

use common::fake_docker::{self, FakeDocker};
use dockfly::api::docker::ensure_reachable;
use dockfly::docker::{ContainerSpec, Docker, SelfInfo};
use reqwest::Method;
use serde_json::{Value, json};

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;
const NO_DOCKER: &str = "Docker isn't available: couldn't check the container's network";

async fn send(app: &common::TestApp, m: Method, path: &str, body: Value) -> (u16, Value) {
    let mut r = app.client.request(m, format!("{}/api{path}", app.base));
    if !body.is_null() {
        r = r.json(&body);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// The app with the fake as its Docker and the administrator logged in.
async fn started(fake: &FakeDocker, network: &str) -> common::TestApp {
    let (socket, network) = (fake.socket(), network.to_string());
    let app = common::start_configured(|c| (c.docker_socket, c.docker_network) = (socket, network)).await;
    let setup: Value = serde_json::from_str(ADMIN).unwrap();
    assert_eq!(send(&app, Method::POST, "/setup", setup).await.0, 201);
    app
}

/// The app without Docker: a missing socket, even with `DOCKFLY_DOCKER_TESTS=1`.
async fn no_docker() -> common::TestApp {
    common::start_configured(|c| c.docker_socket = c.data_dir.join("no-docker.sock").display().to_string()).await
}

/// Plays Dockfly's container, on `networks`.
fn set_self(fake: &FakeDocker, networks: &[&str]) {
    let ips = networks.iter().enumerate().map(|(i, n)| (n.to_string(), format!("172.30.0.{}", i + 2))).collect();
    fake.set_self(SelfInfo { image: "ghcr.io/dockfly/dockfly:1".into(), ips, ..Default::default() });
}

/// A container `name` on `network` (bridge when empty).
async fn container(fake: &FakeDocker, name: &str, network: &str) {
    fake.add_image("nginx");
    let dc = Docker::connect(&fake.socket()).unwrap();
    let spec = ContainerSpec { name: name.into(), image: "nginx".into(), network: network.into(), ..Default::default() };
    dc.create_container(&spec).await.unwrap();
    dc.start_container(name).await.unwrap();
}

/// The connect requests that named `container`.
fn connects(fake: &FakeDocker, container: &str) -> Vec<String> {
    fake.requests_to("/connect")
        .iter()
        .filter(|r| r.json()["Container"] == container)
        .map(|r| r.path.trim_start_matches("/networks/").trim_end_matches("/connect").to_string())
        .collect()
}

#[tokio::test]
async fn containers_endpoint() {
    // No Docker.
    let app = no_docker().await;
    let setup: Value = serde_json::from_str(ADMIN).unwrap();
    assert_eq!(send(&app, Method::POST, "/setup", setup).await.0, 201);
    assert_eq!(send(&app, Method::GET, "/docker/containers", Value::Null).await, (200, json!({"available": false, "containers": []})));

    // Docker, and Dockfly not in a container: no networks of its own.
    let fake = fake_docker::start().await;
    container(&fake, "web", "").await;
    let app = started(&fake, "dockfly").await;
    let (code, body) = send(&app, Method::GET, "/docker/containers", Value::Null).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["available"], true);
    assert!(body.as_object().unwrap().contains_key("self_networks"));
    assert_eq!(body["self_networks"], Value::Null, "{body}");
    let web = &body["containers"][0];
    assert_eq!((&web["name"], &web["state"], &web["networks"], &web["self"]), (&json!("web"), &json!("running"), &json!(["bridge"]), &json!(false)));
    assert_eq!(web["ports"], Value::Null, "Go marshals no ports as null");
    assert_eq!(web["id"].as_str().unwrap().len(), 12);

    // Inside a container: its networks, and its own row marked.
    set_self(&fake, &["dockfly", "bridge"]);
    let (_, body) = send(&app, Method::GET, "/docker/containers", Value::Null).await;
    assert_eq!(body["self_networks"], json!(["bridge", "dockfly"]));
    let rows = body["containers"].as_array().unwrap();
    let names: Vec<_> = rows.iter().map(|c| (c["name"].as_str().unwrap(), c["self"].as_bool().unwrap())).collect();
    assert_eq!(names, [("dockfly", true), ("web", false)]);
}

#[tokio::test]
async fn reachability() {
    // Without Docker: Go's warning.
    let app = no_docker().await;
    assert_eq!(ensure_reachable(&app.state, "web").await, Err(NO_DOCKER.to_string()));

    let fake = fake_docker::start().await;
    let app = started(&fake, "dockfly").await;
    // Outside a container there is nothing to connect.
    container(&fake, "outside", "").await;
    assert_eq!(ensure_reachable(&app.state, "outside").await, Ok(()));
    assert!(connects(&fake, "outside").is_empty());

    set_self(&fake, &["dockfly", "other"]);
    // Already sharing a network: no connect.
    container(&fake, "shared", "other").await;
    assert_eq!(ensure_reachable(&app.state, "shared").await, Ok(()));
    assert!(connects(&fake, "shared").is_empty());
    // Another network: connected to DOCKFLY_NETWORK, which Dockfly is on.
    container(&fake, "lonely", "").await;
    assert_eq!(ensure_reachable(&app.state, "lonely").await, Ok(()));
    assert_eq!(connects(&fake, "lonely"), ["dockfly"]);
    assert_eq!(fake.networks_of("lonely"), ["bridge", "dockfly"]);
    // A container that does not exist yet.
    assert_eq!(
        ensure_reachable(&app.state, "ghost").await,
        Err("container \"ghost\" doesn't exist yet; the proxy will route to it once it's on Dockfly's network".into())
    );

    // An app by name: its deployment containers carry the alias, so no warning and no connect.
    let mut web = dockfly::store::App { name: "web".into(), source: "image".into(), image: "nginx".into(), ..Default::default() };
    app.state.store.create_app(&mut web).await.unwrap();
    assert_eq!(ensure_reachable(&app.state, "web").await, Ok(()));
    assert!(connects(&fake, "web").is_empty());

    // A proxy host whose targets are reachable answers no warnings; one that is missing warns,
    // with the location's path in front.
    container(&fake, "api", "").await;
    let body = json!({"domains": ["r.test"], "target_type": "docker", "forward_host": "api", "forward_port": 80});
    let (code, res) = send(&app, Method::POST, "/proxy-hosts", body).await;
    assert_eq!((code, &res["warnings"]), (201, &Value::Null), "{res}");
    assert!(res.as_object().unwrap().contains_key("warnings"));
    assert_eq!(fake.networks_of("api"), ["bridge", "dockfly"]);
    let body = json!({"domains": ["g.test"], "target_type": "docker", "forward_host": "api", "forward_port": 80,
        "locations": [{"path": "/x", "target_type": "docker", "forward_host": "ghost", "forward_port": 80}]});
    let (code, res) = send(&app, Method::POST, "/proxy-hosts", body).await;
    assert_eq!(code, 201, "{res}");
    let ghost = "/x: container \"ghost\" doesn't exist yet; the proxy will route to it once it's on Dockfly's network";
    assert_eq!(res["warnings"], json!([ghost]));

    // DOCKFLY_NETWORK is not one of Dockfly's: its first network, sorted.
    let fake = fake_docker::start().await;
    set_self(&fake, &["beta", "alpha"]);
    let app = started(&fake, "missing").await;
    container(&fake, "far", "").await;
    assert_eq!(ensure_reachable(&app.state, "far").await, Ok(()));
    assert_eq!(connects(&fake, "far"), ["alpha"]);

    // A site location of type docker gets connected too.
    container(&fake, "site-api", "").await;
    let site = json!({"name": "web", "domains": ["web.test"],
        "locations": [{"path": "/api", "target_type": "docker", "forward_host": "site-api", "forward_port": 3000}]});
    let (code, res) = send(&app, Method::POST, "/sites", site).await;
    assert_eq!(code, 201, "{res}");
    assert_eq!(connects(&fake, "site-api"), ["alpha"]);
}

#[tokio::test]
async fn stream_published() {
    let stream = |protocol: &str, port: i64| json!({"protocol": protocol, "listen_port": port, "forward_host": "db", "forward_port": 5432});
    let published = |list: &Value| list.as_array().unwrap().iter().map(|s| s["published"].clone()).collect::<Vec<_>>();

    // Without Docker: unknown.
    let app = no_docker().await;
    let setup: Value = serde_json::from_str(ADMIN).unwrap();
    assert_eq!(send(&app, Method::POST, "/setup", setup).await.0, 201);
    assert_eq!(send(&app, Method::POST, "/streams", stream("tcp", 25432)).await.0, 201);
    let (_, list) = send(&app, Method::GET, "/streams", Value::Null).await;
    assert_eq!(published(&list), [Value::Null]);
    assert!(list[0].as_object().unwrap().contains_key("published"));

    // Docker, but Dockfly outside a container: unknown too.
    let fake = fake_docker::start().await;
    let app = started(&fake, "dockfly").await;
    for (protocol, port) in [("tcp", 25432), ("udp", 25432), ("udp", 25353)] {
        assert_eq!(send(&app, Method::POST, "/streams", stream(protocol, port)).await.0, 201);
    }
    let (_, list) = send(&app, Method::GET, "/streams", Value::Null).await;
    assert_eq!(published(&list), [Value::Null, Value::Null, Value::Null]);

    // Inside: per `<port>/<protocol>`.
    set_self(&fake, &["dockfly"]);
    fake.set_self_ports(&["25432/tcp", "25353/udp"]);
    let (_, list) = send(&app, Method::GET, "/streams", Value::Null).await;
    let by_stream: BTreeMap<String, Value> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (format!("{}/{}", s["listen_port"], s["protocol"].as_str().unwrap()), s["published"].clone()))
        .collect();
    let want = BTreeMap::from([("25432/tcp".to_string(), json!(true)), ("25432/udp".into(), json!(false)), ("25353/udp".into(), json!(true))]);
    assert_eq!(by_stream, want);
}

#[tokio::test]
async fn status_reports_docker() {
    let fake = fake_docker::start().await;
    let app = started(&fake, "dockfly").await;
    let (code, status) = send(&app, Method::GET, "/status", Value::Null).await;
    assert_eq!((code, &status["docker_available"]), (200, &json!(true)), "{status}");
    assert!(!fake.requests_to("/_ping").is_empty(), "available means Docker answered a ping");

    // The socket goes away.
    std::fs::remove_file(fake.socket_path()).unwrap();
    let (_, status) = send(&app, Method::GET, "/status", Value::Null).await;
    assert_eq!(status["docker_available"], false);
    let (_, list) = send(&app, Method::GET, "/docker/containers", Value::Null).await;
    assert_eq!(list, json!({"available": false, "containers": []}));
}
