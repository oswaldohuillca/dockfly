//! Compose apps (Go's `compose.go`). They are deployed through an ephemeral helper container that
//! carries the Docker and Compose CLIs (Dockfly's own image does not ship them) and talks to Docker
//! through the least-privilege proxy, or, with no proxy, through the host's socket.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufWriter, Write};
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::deploy::until;
use super::{Manager, NO_DOCKER, env};
use crate::builder::CappedWriter;
use crate::docker::archive::{self, OVERRIDE_FILE};
use crate::docker::{ContainerSpec, Docker};
use crate::dockerproxy::{self, PROJECT_LABEL};
use crate::store::{self, AppDeployment};

/// The official image with the Docker and Compose CLIs.
pub const COMPOSE_IMAGE: &str = "docker:cli";
const LABEL_HELPER: &str = "dockfly.app.helper";
const COMPOSE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const COMPOSE_SERVICE_LABEL: &str = "com.docker.compose.service";
/// Cleanup after a run, in a task of its own (Go's `context.Background()` with 30 s).
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);
/// What the log stream may still hold once the helper has finished.
const LOG_DRAIN: Duration = Duration::from_secs(2);
/// The proxy's port on the run's network.
const PROXY_PORT: u16 = 2375;

/// The Compose project of an app.
pub fn compose_project(app: &store::App) -> String {
    format!("dockfly-{}", app.name)
}

type Archive = BoxStream<'static, io::Result<Bytes>>;

impl Manager {
    pub(super) async fn deploy_compose(
        &self,
        app: &store::App,
        d: &mut AppDeployment,
        log: &mut CappedWriter,
        stop: &CancellationToken,
    ) -> Result<()> {
        if app.server_id.is_some() {
            bail!("Compose apps can only be deployed on the main server");
        }
        let Some(dc) = self.docker_for(app) else { bail!(NO_DOCKER) };
        let source = self.fetch_source(app, d, log, stop).await?;
        let file = if app.compose_file.is_empty() { "docker-compose.yml".to_string() } else { app.compose_file.clone() };
        let env = env(&self.cfg.secrets, app).map_err(|e| anyhow!("reading the environment variables: {e:#}"))?;
        let env_list: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        drop(env);

        // The code goes into the helper container at /project, together with the override that
        // joins the web service to Dockfly's network. The tar is made on the blocking pool and
        // streamed as it is written; an error ends the stream with it, as Go's pipe.
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(16);
        let (root_dir, compose_file) = (app.root_dir.clone(), file.clone());
        let override_yaml = override_json(&self.cfg.network, &app.compose_service);
        let making = tokio::task::spawn_blocking(move || {
            let out = BufWriter::with_capacity(64 << 10, Chunks(tx.clone()));
            let made = archive::project_archive(source, out, &root_dir, &compose_file, &override_yaml);
            if let Err(e) = &made {
                let _ = tx.blocking_send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            made
        });
        let project = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|chunk| (chunk, rx)) }).boxed();

        // Dropping `project` on an error stops the archive (its sends fail).
        self.ensure_image(&dc, COMPOSE_IMAGE, log, stop).await?;
        let project_name = compose_project(app);
        let cmd = [
            "docker", "compose", "-p", project_name.as_str(), "-f", file.as_str(), "-f", OVERRIDE_FILE, "up", "-d", "--build", "--remove-orphans",
            "--wait", "--wait-timeout", "180",
        ]
        .map(String::from)
        .to_vec();
        say!(log, "▶ docker compose -f {file} up -d --build --wait");
        let ran = self.run_helper(&dc, app, cmd, env_list, Some(project), log, stop).await;
        // The archive is done (or failing) once the helper stopped reading it.
        if let Ok(Ok(Ok(compose_yaml))) = tokio::time::timeout(Duration::from_secs(5), making).await {
            for w in relative_binds(&compose_yaml) {
                say!(log, "⚠ {w}");
            }
        }
        ran?;

        // The container of the web service is the one that takes the traffic.
        if !app.compose_service.is_empty() {
            d.container = service_container(&dc, app, &app.compose_service).await?;
        }
        d.image = format!("compose: {file}");
        let st = &self.cfg.store;
        let _ = st.update_app_deployment(d).await;
        st.go_live(app.id, d.id).await?;
        if let Err(e) = self.apply().await {
            say!(log, "⚠ Traefik could not be updated: {e:#}");
        }
        Ok(()) // Compose takes care of the rest
    }

    /// `compose down` for the app's project, with `--volumes` when its data goes too. The caller
    /// holds the app's lock.
    pub(super) async fn remove_compose(&self, app: &store::App, remove_data: bool) -> Result<()> {
        // compose down works off the labels, without the project files.
        let project = compose_project(app);
        let mut cmd: Vec<String> = ["docker", "compose", "-p", project.as_str(), "down", "--remove-orphans"].map(String::from).to_vec();
        if remove_data {
            cmd.push("--volumes".into());
        }
        // Even if no deployment ever worked, Compose may have left the project's networks or
        // volumes created; with no deployment at all there is nothing.
        if self.cfg.store.list_app_deployments(app.id, 1).await?.is_empty() {
            return Ok(());
        }
        let Some(dc) = self.docker_for(app) else { bail!(NO_DOCKER) };
        self.run_helper(&dc, app, cmd, Vec::new(), None, &mut io::sink(), &CancellationToken::new()).await
    }

    /// Deletes the helper networks left behind by an interrupted run (e.g. if Dockfly restarted
    /// halfway through).
    pub async fn cleanup_proxy_networks(&self) {
        let (proxy, me) = self.compose_proxy();
        let (Some(_), Some(dc)) = (proxy, &self.cfg.docker) else { return };
        let Ok(names) = dc.networks_with_label(LABEL_HELPER).await else { return };
        for n in names {
            let _ = dc.disconnect_network(&n, &me).await;
            let _ = dc.remove_network(&n).await;
        }
    }

    async fn ensure_image(&self, dc: &Docker, image: &str, log: &mut (dyn Write + Send), stop: &CancellationToken) -> Result<()> {
        if until(stop, dc.image_exists(image)).await.map_err(|e| anyhow!("{e}"))? {
            return Ok(());
        }
        say!(log, "▶ Pulling {image}…");
        until(stop, dc.pull_image(image, log)).await.map_err(|e| anyhow!("{e}"))
    }

    /// Runs a command in the Compose helper container and, with `archive`, with the project at
    /// /project. The helper talks to Docker through the least-privilege proxy (its project only, no
    /// privileged containers) or, with no proxy, through the host's socket.
    #[allow(clippy::too_many_arguments)]
    async fn run_helper(
        &self,
        dc: &Docker,
        app: &store::App,
        cmd: Vec<String>,
        env: Vec<String>,
        archive: Option<Archive>,
        log: &mut (dyn Write + Send),
        stop: &CancellationToken,
    ) -> Result<()> {
        let mut left = Leftovers { dc: dc.clone(), container: None, session: None };
        let work = self.helper_steps(dc, app, cmd, env, archive, log, &mut left);
        let result = match tokio::time::timeout(COMPOSE_TIMEOUT, stop.run_until_cancelled(work)).await {
            Ok(Some(r)) => r,
            Ok(None) => Err(anyhow!("canceled")),
            Err(_) => Err(anyhow!("context deadline exceeded")),
        };
        left.finish().await;
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn helper_steps(
        &self,
        dc: &Docker,
        app: &store::App,
        cmd: Vec<String>,
        env: Vec<String>,
        archive: Option<Archive>,
        log: &mut (dyn Write + Send),
        left: &mut Leftovers,
    ) -> Result<()> {
        let mut spec = ContainerSpec {
            name: format!("dockfly-compose-{}-{}", app.name, nanos()),
            image: COMPOSE_IMAGE.into(),
            cmd,
            env,
            working_dir: "/project".into(),
            labels: HashMap::from([(LABEL_HELPER.to_string(), app.name.clone())]),
            ..Default::default()
        };
        match self.compose_proxy() {
            (Some(proxy), me) => {
                let addr = self.proxy_session(dc, app, proxy, &me, left).await.map_err(|e| anyhow!("preparing the Docker proxy: {e:#}"))?;
                spec.network = left.session.as_ref().map(|s| s.network.clone()).unwrap_or_default();
                spec.env.push(format!("DOCKER_HOST=tcp://{addr}"));
            }
            (None, _) => {
                tracing::warn!(app = %app.name, "the Compose helper gets the host's Docker socket: the Docker proxy is off");
                let socket = match self.cfg.host_docker_socket.as_str() {
                    "" => "/var/run/docker.sock",
                    s => s,
                };
                spec.keep_caps = true;
                spec.binds = vec![format!("{socket}:/var/run/docker.sock")];
            }
        }
        let id = dc.create_container(&spec).await.map_err(|e| anyhow!("creating the Compose container: {e}"))?;
        drop(spec);
        left.container = Some(id.clone());
        if let Some(archive) = archive {
            dc.put_archive(&id, "/", archive).await.map_err(|e| anyhow!("copying the project: {e}"))?;
        }
        dc.start_container(&id).await?;

        // The helper's output goes to the log while it runs.
        let mut logs = pin!(dc.logs(&id));
        let mut wait = pin!(dc.wait(&id));
        let code = loop {
            let chunk = tokio::select! {
                r = &mut wait => break r,
                chunk = logs.next() => chunk,
            };
            match chunk {
                Some(Ok(b)) => {
                    let _ = log.write_all(&b);
                }
                _ => break wait.as_mut().await,
            }
        };
        let _ = tokio::time::timeout(LOG_DRAIN, async {
            while let Some(Ok(b)) = logs.next().await {
                let _ = log.write_all(&b);
            }
        })
        .await;
        let code = code?;
        if code != 0 {
            bail!("docker compose exited with code {code}");
        }
        Ok(())
    }

    /// The connection between one helper run and the proxy: an internal network holding only the
    /// helper and Dockfly, plus a server listening solely on Dockfly's IP in that network. Whoever
    /// reaches it can only be this project's helper. Returns the server's address.
    async fn proxy_session(
        &self,
        dc: &Docker,
        app: &store::App,
        proxy: Arc<dockerproxy::Proxy>,
        me: &str,
        left: &mut Leftovers,
    ) -> Result<SocketAddr> {
        let network = format!("dockfly-compose-{}-{}", app.name, nanos());
        dc.create_internal_network(&network, HashMap::from([(LABEL_HELPER.to_string(), app.name.clone())])).await?;
        let server = CancellationToken::new();
        left.session = Some(Session { network: network.clone(), me: me.to_string(), server: server.clone() });
        dc.connect_network(&network, me).await?;
        let ip: IpAddr = dc.container_ip(me, &network).await?.parse()?;
        let listener = tokio::net::TcpListener::bind(SocketAddr::new(ip, PROXY_PORT)).await?;
        let addr = listener.local_addr()?;
        tokio::spawn(proxy.serve(listener, compose_project(app), server));
        Ok(addr)
    }
}

/// The container name of a service's running container.
async fn service_container(dc: &Docker, app: &store::App, service: &str) -> Result<String> {
    for id in dc.containers_with_label(&format!("{COMPOSE_SERVICE_LABEL}={service}")).await? {
        if let Ok(info) = dc.inspect_container(&id).await
            && info.running
            && info.labels.get(PROJECT_LABEL) == Some(&compose_project(app))
        {
            return Ok(info.name);
        }
    }
    bail!("no running container for the service {service:?}: check the name of the web service")
}

/// What a helper run leaves behind: removed in a task of its own, the helper before its network,
/// whether the run ended, failed, was canceled or dropped.
struct Leftovers {
    dc: Docker,
    container: Option<String>,
    session: Option<Session>,
}

struct Session {
    network: String,
    /// Dockfly's container.
    me: String,
    /// Stops the proxy's server.
    server: CancellationToken,
}

impl Leftovers {
    fn cleanup(&mut self) -> Option<impl Future<Output = ()> + Send + use<>> {
        if self.container.is_none() && self.session.is_none() {
            return None;
        }
        let (dc, container, session) = (self.dc.clone(), self.container.take(), self.session.take());
        Some(async move {
            if let Some(id) = container {
                let _ = tokio::time::timeout(CLEANUP_TIMEOUT, dc.remove_container(&id)).await;
            }
            if let Some(s) = session {
                s.server.cancel();
                let removed = tokio::time::timeout(CLEANUP_TIMEOUT, async {
                    let _ = dc.disconnect_network(&s.network, &s.me).await;
                    dc.remove_network(&s.network).await.map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|_| Err("context deadline exceeded".into()));
                if let Err(error) = removed {
                    tracing::warn!(network = %s.network, %error, "deleting the Compose helper network");
                }
            }
        })
    }

    /// Cleans up and waits for it; the cleanup goes on even if this is dropped.
    async fn finish(mut self) {
        if let Some(cleanup) = self.cleanup() {
            let _ = tokio::spawn(cleanup).await;
        }
    }
}

impl Drop for Leftovers {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(cleanup);
        }
    }
}

fn nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
}

/// Sends what the blocking pool writes to the archive's stream.
struct Chunks(mpsc::Sender<io::Result<Bytes>>);

impl Write for Chunks {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.blocking_send(Ok(Bytes::copy_from_slice(buf))).map_err(|_| io::Error::other("the helper stopped reading"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Joins the web service to Dockfly's network (so the proxy can reach it) without touching the
/// user's docker-compose.yml. JSON is YAML: Compose reads it.
pub fn override_json(network: &str, service: &str) -> Vec<u8> {
    let doc = match network.is_empty() || service.is_empty() {
        true => json!({}),
        false => json!({
            "networks": {"dockfly": {"external": true, "name": network}},
            "services": {service: {"networks": ["default", "dockfly"]}},
        }),
    };
    serde_json::to_vec(&doc).unwrap_or_default()
}

/// Spots bind mounts with paths relative to the project ("./data:/data"): Compose runs inside the
/// helper container and those paths do not exist on the host, so they would not work as expected.
pub fn relative_binds(compose_yaml: &[u8]) -> Vec<String> {
    #[derive(Deserialize)]
    struct Doc {
        #[serde(default)]
        services: Option<BTreeMap<String, Option<Service>>>,
    }
    #[derive(Deserialize)]
    struct Service {
        #[serde(default)]
        volumes: Option<Vec<serde_yaml::Value>>,
    }
    let Ok(doc) = serde_yaml::from_slice::<Doc>(compose_yaml) else { return Vec::new() };
    let mut out = Vec::new();
    for (name, svc) in doc.services.unwrap_or_default() {
        for v in svc.and_then(|s| s.volumes).unwrap_or_default() {
            let src = match &v {
                serde_yaml::Value::String(s) => s.split(':').next().unwrap_or_default(),
                serde_yaml::Value::Mapping(_) => v.get("source").and_then(|s| s.as_str()).unwrap_or_default(),
                _ => "",
            };
            if src.starts_with('.') || src.starts_with('~') {
                out.push(format!(
                    "the service {name} mounts {src:?}, a relative path: that will not work in Dockfly. Use a named volume (e.g. data:/path)."
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go's `TestRelativeBinds`.
    #[test]
    fn relative_binds_like_go() {
        let yml = b"
services:
  web:
    image: x
    volumes:
      - ./uploads:/app/uploads
      - data:/data
      - /srv/absolute:/abs
      - type: bind
        source: ../config
        target: /config
";
        let got = relative_binds(yml);
        assert_eq!(got.len(), 2, "only the relative paths must be detected: {got:?}");
        assert_eq!(
            got[0],
            "the service web mounts \"./uploads\", a relative path: that will not work in Dockfly. Use a named volume (e.g. data:/path)."
        );
        assert!(got[1].contains("\"../config\""));
        assert!(relative_binds(b"services:\n  web:\n").is_empty(), "a service with nothing in it");
        assert!(relative_binds(b": not yaml [").is_empty());
    }

    #[test]
    fn override_joins_the_web_service() {
        let got: serde_json::Value = serde_json::from_slice(&override_json("dockfly", "web")).unwrap();
        assert_eq!(
            got,
            json!({"networks": {"dockfly": {"external": true, "name": "dockfly"}}, "services": {"web": {"networks": ["default", "dockfly"]}}})
        );
        assert_eq!(override_json("dockfly", ""), b"{}");
        assert_eq!(override_json("", "web"), b"{}");
    }
}
