//! The Docker client against the fake Docker: Go's requests, texts and tolerated errors.

mod common;

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use common::fake_docker::{self, CtrState, FakeDocker, frame};
use dockfly::docker::{AppSpec, ContainerSpec, ContainerUsage, Docker, SelfInfo};
use futures_util::{StreamExt, TryStreamExt, stream};
use hyper::body::Bytes;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn connect() -> (FakeDocker, Docker) {
    let fake = fake_docker::start().await;
    let docker = Docker::connect(&fake.socket()).unwrap();
    (fake, docker)
}

async fn collect(s: impl futures_util::Stream<Item = Result<Bytes, dockfly::docker::Error>>) -> Vec<u8> {
    s.try_fold(Vec::new(), |mut acc, b| async move {
        acc.extend_from_slice(&b);
        Ok(acc)
    })
    .await
    .unwrap()
}

/// A stopped container from an image the fake has.
async fn container(fake: &FakeDocker, docker: &Docker, name: &str) -> String {
    fake.add_image("alpine:3");
    let spec = ContainerSpec { name: name.into(), image: "alpine:3".into(), ..Default::default() };
    docker.create_container(&spec).await.unwrap()
}

#[tokio::test]
async fn available_without_socket() {
    let (fake, docker) = connect().await;
    assert!(docker.available().await);
    assert_eq!(fake.requests_to("/_ping").len(), 1);

    std::fs::remove_file(fake.socket_path()).unwrap();
    let before = fake.requests().len();
    assert!(!docker.available().await);
    assert_eq!(fake.requests().len(), before, "no request without the socket");
    assert!(Docker::connect(&fake.socket()).is_err(), "a missing socket is refused at connect");
}

#[tokio::test]
async fn build_cache_prune_is_limited_by_age() {
    let (fake, docker) = connect().await;
    assert_eq!(docker.prune_build_cache("168h").await.unwrap(), 42);
    let sent = fake.requests_to("/build/prune").pop().unwrap();
    assert!(sent.query.contains("until") && sent.query.contains("168h"), "{}", sent.query);
}

#[tokio::test]
async fn errors_keep_go_text() {
    let (fake, docker) = connect().await;
    let err = docker.inspect_container("x").await.unwrap_err();
    assert_eq!(err.to_string(), "docker: 404 No such container: x");
    assert!(err.is_not_found());

    // Gone already is fine for every removal.
    docker.remove_container("x").await.unwrap();
    docker.remove_volume("v").await.unwrap();
    docker.remove_image("nope:1").await.unwrap();
    docker.remove_network("n").await.unwrap();
    let removals = fake.requests().into_iter().filter(|r| r.method == "DELETE").count();
    assert_eq!(removals, 4);
    let delete = &fake.requests_to("/containers/x")[0];
    assert!(delete.query.contains("force=true") && delete.query.contains("v=true"), "{}", delete.query);

    // Existing networks and connections are not errors either.
    let id = container(&fake, &docker, "web").await;
    docker.create_network("dockfly").await.unwrap();
    docker.create_network("dockfly").await.unwrap();
    docker.connect_network("dockfly", &id).await.unwrap();
    docker.connect_network("dockfly", &id).await.unwrap();
    assert_eq!(fake.networks_of("web"), ["bridge", "dockfly"]);
    docker.disconnect_network("dockfly", &id).await.unwrap();
    docker.disconnect_network("dockfly", &id).await.unwrap();
    // An internal network that exists already is the caller's call, as in Go.
    let labels = HashMap::from([("dockfly.role".to_string(), "build".to_string())]);
    docker.create_internal_network("dockfly-build", labels.clone()).await.unwrap();
    let err = docker.create_internal_network("dockfly-build", labels).await.unwrap_err();
    assert_eq!(err.status(), Some(409));
    assert_eq!(docker.networks_with_label("dockfly.role=build").await.unwrap(), ["dockfly-build"]);
    let create = fake.requests_to("/networks/create").pop().unwrap().json();
    assert_eq!((create["Internal"].clone(), create["Labels"].clone()), (json!(true), json!({"dockfly.role": "build"})));
    let err = docker.container_ip("web", "dockfly-build").await.unwrap_err();
    assert_eq!(err.to_string(), "container web has no IP on network dockfly-build");
}

#[tokio::test]
async fn container_bodies_match_go() {
    let (fake, docker) = connect().await;
    fake.add_image("oven/bun:1");
    let spec = ContainerSpec {
        name: "dockfly-build-7".into(),
        image: "oven/bun:1".into(),
        memory_mb: 2048,
        cpus: 2.0,
        pids_limit: 512,
        ..Default::default()
    };
    let id = docker.create_container(&spec).await.unwrap();
    assert_eq!(id.len(), 64);
    let sent = fake.requests_to("/containers/create").pop().unwrap();
    assert_eq!(sent.query, "name=dockfly-build-7&platform=");
    let body = sent.json();
    assert_eq!(body["HostConfig"]["Memory"], json!(2048i64 << 20));
    assert_eq!(body["HostConfig"]["MemorySwap"], json!(2048i64 << 20));
    assert_eq!(body["HostConfig"]["NanoCpus"], json!(2_000_000_000i64));
    assert_eq!(body["HostConfig"]["CapDrop"], json!(["ALL"]));
    assert!(body["HostConfig"].get("Binds").is_none());
    assert_eq!(body["Tty"], json!(false));

    fake.add_image("nginx:latest");
    docker.create_network("dockfly").await.unwrap();
    let app = AppSpec {
        name: "dockfly-app-web-1".into(),
        image: "nginx:latest".into(),
        network: "dockfly".into(),
        aliases: vec!["web".into()],
        volumes: BTreeMap::from([("dockfly-app-web-data".into(), "/data".into())]),
        ..Default::default()
    };
    docker.create_app_container(&app).await.unwrap();
    let body = fake.requests_to("/containers/create").pop().unwrap().json();
    assert_eq!(body["HostConfig"]["RestartPolicy"], json!({"Name": "no"}));
    assert!(body["HostConfig"].get("Memory").is_none());
    assert_eq!(body["NetworkingConfig"]["EndpointsConfig"]["dockfly"]["Aliases"], json!(["web"]));
    assert_eq!(fake.networks_of("dockfly-app-web-1"), ["dockfly"]);

    // A missing image is Docker's 404.
    let err = docker.create_container(&ContainerSpec { image: "missing:1".into(), ..Default::default() }).await.unwrap_err();
    assert_eq!(err.to_string(), "docker: 404 No such image: missing:1");
}

#[tokio::test]
async fn pull_summary() {
    let (fake, docker) = connect().await;
    let mut log = Vec::new();
    docker.pull_image("nginx", &mut log).await.unwrap();
    assert_eq!(
        String::from_utf8(log).unwrap(),
        "abc Pull complete\n Digest: sha256:1\n Status: Downloaded newer image for nginx:latest\n"
    );
    assert_eq!(fake.requests_to("/images/create")[0].query, "fromImage=nginx:latest&platform=");
    assert!(docker.image_exists("nginx:latest").await.unwrap());
    assert!(!docker.image_exists("ghcr.io/a/b:1").await.unwrap());
    assert_eq!(fake.requests_to("/json").last().unwrap().path, "/images/ghcr.io/a/b:1/json");

    let mut log = Vec::new();
    let err = docker.pull_image("fail/x", &mut log).await.unwrap_err();
    assert_eq!(err.to_string(), "manifest unknown");
}

#[tokio::test]
async fn build_image_streams_the_output() {
    let (fake, docker) = connect().await;
    let context = stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"tar")) });
    let mut log = Vec::new();
    docker.build_image("dockfly/web:3", "", 512, context, &mut log).await.unwrap();
    assert_eq!(String::from_utf8(log).unwrap(), "Step 1/1 : FROM x\nSuccessfully tagged dockfly/web:3\n");
    let sent = fake.requests_to("/build").pop().unwrap();
    assert_eq!(sent.body, b"tar");
    for q in ["t=dockfly/web:3", "rm=true", "forcerm=true", &format!("memory={}", 512i64 << 20), "dockerfile=Dockerfile"] {
        assert!(sent.query.contains(q), "{q} in {}", sent.query);
    }
    assert!(fake.has_image("dockfly/web:3"));

    let context = stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"tar")) });
    let err = docker.build_image("dockfly/fail:4", "Dockerfile.prod", 0, context, &mut Vec::new()).await.unwrap_err();
    assert_eq!(err.to_string(), "The command '/bin/sh -c false' returned a non-zero code: 1");
    let sent = fake.requests_to("/build").pop().unwrap();
    assert!(sent.query.contains("dockerfile=Dockerfile.prod") && !sent.query.contains("memory="), "{}", sent.query);
}

#[tokio::test]
async fn exec_with_stdin() {
    let (fake, docker) = connect().await;
    let id = container(&fake, &docker, "db").await;
    docker.start_container(&id).await.unwrap();
    fake.set_exec_output([frame(1, b"out"), frame(2, b"err"), frame(1, b"!")].concat());
    fake.set_exit_code(3);
    let cmd = ["sh".to_string(), "-c".into(), "psql".into()];
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let code = docker.exec_stream("db", &cmd, Some(&b"dump"[..]), &mut stdout, &mut stderr).await.unwrap();
    assert_eq!((code, stdout.as_slice(), stderr.as_slice()), (3, &b"out!"[..], &b"err"[..]));
    assert_eq!(fake.exec_stdin(), [b"dump".to_vec()]);
    let create = fake.requests_to("/containers/db/exec")[0].json();
    assert_eq!(create["Cmd"], json!(["sh", "-c", "psql"]));
    assert_eq!((create["AttachStdin"].clone(), create["AttachStdout"].clone()), (json!(true), json!(true)));

    // Without stdin nothing is attached to it.
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    fake.set_exit_code(0);
    let code = docker.exec_stream("db", &cmd, None::<&[u8]>, &mut stdout, &mut stderr).await.unwrap();
    assert_eq!((code, stdout.as_slice()), (0, &b"out!"[..]));
    assert_eq!(fake.requests_to("/exec").len(), 2);
    assert_eq!(fake.requests_to("/containers/db/exec")[1].json()["AttachStdin"], json!(false));

    let err = docker.exec_stream("nope", &cmd, None::<&[u8]>, &mut stdout, &mut stderr).await.unwrap_err();
    assert!(err.is_not_found());
}

#[tokio::test]
async fn lifecycle_logs_and_usage() {
    let (fake, docker) = connect().await;
    let id = container(&fake, &docker, "api").await;
    docker.start_container(&id).await.unwrap();
    docker.keep_running(&id).await.unwrap();
    assert_eq!(fake.requests_to("/update")[0].json(), json!({"RestartPolicy": {"Name": "unless-stopped"}}));
    let info = docker.inspect_container("api").await.unwrap();
    assert_eq!((info.name.as_str(), info.status.as_str(), info.running), ("api", "running", true));
    assert!(info.started_at.is_some() && info.ips.contains_key("bridge"));

    docker.stop_container(&id, Duration::from_secs(20)).await.unwrap();
    assert_eq!(fake.requests_to("/stop")[0].query, "t=20");
    docker.stop_container(&id, Duration::from_secs(20)).await.unwrap(); // already stopped (304)
    docker.restart_container(&id, Duration::from_secs(5)).await.unwrap();

    fake.set_exit_code(2);
    assert_eq!(docker.wait(&id).await.unwrap(), 2);
    assert_eq!(fake.requests_to("/wait")[0].query, "condition=not-running");
    fake.set_exec_output([frame(1, b"hello\n"), frame(2, b"oops\n")].concat());
    assert_eq!(collect(docker.logs(&id)).await, b"hello\noops\n");
    assert_eq!(collect(docker.follow_logs(&id, 100)).await, b"hello\noops\n");
    assert!(fake.requests_to("/logs").last().unwrap().query.contains("tail=100"));

    let usage = docker.container_usage(&id).await.unwrap();
    assert_eq!(usage, ContainerUsage { cpu_percent: 25.0, mem_used: 400, mem_limit: 2000 });
    assert!(fake.requests_to("/stats")[0].query.contains("stream=false"));

    let tar = stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"tar bytes")) });
    docker.put_archive(&id, "/", tar).await.unwrap();
    assert_eq!(fake.requests_to("/archive")[0].query, "path=/");
    assert_eq!(collect(docker.get_archive(&id, "/workspace/dist")).await, b"tar bytes");
}

#[tokio::test]
async fn labels_volumes_and_self() {
    let (fake, docker) = connect().await;
    fake.add_image("nginx:latest");
    let labelled = |app: &str| ContainerSpec {
        name: format!("dockfly-app-{app}-1"),
        image: "nginx:latest".into(),
        labels: HashMap::from([("dockfly.app".to_string(), app.to_string())]),
        ..Default::default()
    };
    let web = docker.create_container(&labelled("web")).await.unwrap();
    docker.create_container(&labelled("db")).await.unwrap();
    assert_eq!(docker.containers_with_label("dockfly.app=web").await.unwrap(), [web]);
    assert_eq!(docker.containers_with_label("dockfly.app").await.unwrap().len(), 2);
    assert_eq!(fake.requests_to("/containers/json")[0].query, r#"all=true&size=false&filters={"label":["dockfly.app=web"]}"#);

    assert!(!docker.volume_exists("data").await.unwrap());
    docker.create_volume("data", HashMap::from([("dockfly.app".to_string(), "db".to_string())])).await.unwrap();
    assert!(docker.volume_exists("data").await.unwrap());
    docker.remove_volume("data").await.unwrap();
    assert!(!fake.volume_exists("data"));

    // Outside Docker there is no self.
    assert_eq!(docker.self_info().await, None);
    assert!(!docker.ensure_self_network("dockfly").await.unwrap());
    assert!(fake.network_exists("dockfly"));

    let me = SelfInfo {
        image: "ghcr.io/dockfly/dockfly:1".into(),
        // The fake reports this ID for every container's image.
        image_id: "sha256:0".into(),
        ips: BTreeMap::from([("bridge".into(), "172.17.0.2".into())]),
        mounts: vec!["/srv/dockfly".into()],
    };
    fake.set_self(me.clone());
    fake.set_self_ports(&["5432/tcp"]);
    assert_eq!(docker.self_info().await, Some(me));
    assert_eq!(docker.self_published_ports().await.unwrap().into_iter().collect::<Vec<_>>(), ["5432/tcp"]);
    assert!(docker.ensure_self_network("dockfly").await.unwrap());
    assert!(!docker.ensure_self_network("dockfly").await.unwrap());
    assert_eq!(docker.self_networks().await.unwrap(), ["bridge", "dockfly"]);

    let list = docker.list_containers().await.unwrap();
    assert_eq!(list.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["dockfly", "dockfly-app-db-1", "dockfly-app-web-1"]);
    assert!(list[0].is_self && !list[1].is_self);
    assert!(list.iter().all(|c| c.id.len() == 12));
    assert_eq!(list[0].networks, ["bridge", "dockfly"]);
    let json = serde_json::to_value(&list[1]).unwrap();
    assert_eq!(json["ports"], json!(null), "Go marshals no ports as null");
    assert_eq!(json["self"], json!(false));
}

#[tokio::test]
async fn inspect_states_and_failed_starts() {
    let (fake, docker) = connect().await;
    let id = container(&fake, &docker, "web").await;
    let info = docker.inspect_container("web").await.unwrap();
    assert_eq!((info.status.as_str(), info.started_at), ("created", None), "Docker's zero time is no start");

    fake.fail_start("web", "failed to create task for container: exec: \"nope\": executable file not found in $PATH");
    let err = docker.start_container(&id).await.unwrap_err();
    assert_eq!(err.status(), Some(500));
    assert!(err.to_string().ends_with("executable file not found in $PATH"), "{err}");
    assert!(!fake.is_running("web"));
    fake.allow_start("web");
    docker.start_container(&id).await.unwrap();

    fake.set_state(
        "web",
        CtrState {
            oom_killed: true,
            started_at: Some("2026-12-21T11:00:00Z".into()),
            health: Some("unhealthy".into()),
            restarting: true,
            exit_code: Some(137),
        },
    );
    let info = docker.inspect_container(&id).await.unwrap();
    assert!(info.oom_killed && info.restarting && info.running);
    assert_eq!((info.status.as_str(), info.exit_code, info.health.as_str()), ("restarting", 137, "unhealthy"));
    assert_eq!(info.started_at.unwrap().to_rfc3339(), "2026-12-21T11:00:00+00:00");
    assert_eq!(docker.wait(&id).await.unwrap(), 137);
}

#[tokio::test]
async fn refuses_what_docker_refuses() {
    let (fake, docker) = connect().await;
    fake.add_image("postgres:16");
    docker.create_network("appnet").await.unwrap();
    docker.create_volume("pgdata", HashMap::new()).await.unwrap();
    let spec = ContainerSpec {
        name: "db".into(),
        image: "postgres:16".into(),
        network: "appnet".into(),
        volumes: BTreeMap::from([("pgdata".to_string(), "/var/lib/postgresql/data".to_string())]),
        ..Default::default()
    };
    let id = docker.create_container(&spec).await.unwrap();

    let err = docker.remove_network("appnet").await.unwrap_err();
    assert_eq!(err.to_string(), "docker: 403 error while removing network: network appnet id appnet has active endpoints");
    let err = docker.remove_volume("pgdata").await.unwrap_err();
    assert_eq!(err.to_string(), format!("docker: 409 remove pgdata: volume is in use - [{id}]"));
    let err = docker.remove_image("postgres:16").await.unwrap_err();
    let expected = format!(
        "docker: 409 conflict: unable to remove repository reference \"postgres:16\" (must force) - container {} is using its referenced image 0",
        &id[..12]
    );
    assert_eq!(err.to_string(), expected);

    docker.remove_container(&id).await.unwrap();
    docker.remove_network("appnet").await.unwrap();
    docker.remove_volume("pgdata").await.unwrap();
    docker.remove_image("postgres:16").await.unwrap();
    assert!(!fake.network_exists("appnet") && !fake.volume_exists("pgdata") && !fake.has_image("postgres:16"));

    // An unknown restart policy gets Docker's refusal, without a request.
    fake.add_image("postgres:16");
    let before = fake.requests().len();
    let spec = ContainerSpec { name: "x".into(), image: "postgres:16".into(), restart: "sometimes".into(), ..Default::default() };
    let err = docker.create_container(&spec).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "docker: 400 invalid restart policy: unknown policy 'sometimes'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'"
    );
    assert_eq!(fake.requests().len(), before);
}

#[tokio::test]
async fn followed_logs_stay_open_while_running() {
    let (fake, docker) = connect().await;
    let id = container(&fake, &docker, "api").await;
    docker.start_container(&id).await.unwrap();
    fake.set_exec_output(frame(1, b"line\n"));
    let mut logs = Box::pin(docker.logs(&id));
    assert_eq!(&logs.next().await.unwrap().unwrap()[..], b"line\n");
    assert!(tokio::time::timeout(Duration::from_millis(200), logs.next()).await.is_err(), "open while it runs");
    docker.stop_container(&id, Duration::from_secs(1)).await.unwrap();
    assert!(collect(logs).await.is_empty());
}

#[tokio::test]
async fn exec_streams_that_hold_or_answer_before_stdin() {
    let (fake, docker) = connect().await;
    let id = container(&fake, &docker, "db").await;
    docker.start_container(&id).await.unwrap();
    let cmd = ["psql".to_string()];

    // Part of the output, then the stream holds until released.
    fake.set_exec_output(frame(1, b"part"));
    fake.hold_streams();
    let (mut out, mut out_r) = tokio::io::duplex(64);
    let mut stderr = Vec::new();
    let run = docker.exec_stream("db", &cmd, None::<&[u8]>, &mut out, &mut stderr);
    let check = async {
        let mut got = [0u8; 4];
        out_r.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"part");
        fake.release_streams();
    };
    let (code, ()) = tokio::join!(run, check);
    assert_eq!(code.unwrap(), 0);

    // The output comes before stdin ends.
    fake.set_exec_output(frame(1, b"ready\n"));
    fake.exec_output_before_stdin();
    let (mut feed, stdin) = tokio::io::duplex(64);
    let (mut out, mut out_r) = tokio::io::duplex(64);
    let run = docker.exec_stream("db", &cmd, Some(stdin), &mut out, &mut stderr);
    let check = async move {
        let mut got = [0u8; 6];
        out_r.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ready\n");
        feed.write_all(b"input").await.unwrap();
        drop(feed);
    };
    let (code, ()) = tokio::join!(run, check);
    assert_eq!(code.unwrap(), 0);
    assert_eq!(fake.exec_stdin(), [b"input".to_vec()]);
}
