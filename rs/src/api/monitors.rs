//! What raises alerts (Go's `monitors.go`): build, deployment, job and backup results,
//! certificate errors and expiry, containers that go down and the resources of this server and the
//! remote ones, and whether their agents are connected. Nothing here waits for a send: `notify`
//! spawns it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures_util::FutureExt;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use super::{AppState, certificates, previews};
use crate::docker::Docker;
use crate::notify::{self, Event, Severity};
use crate::proxy::certs::{CERT_EXPIRED, CERT_EXPIRING, hint};
use crate::store;
use crate::sysinfo::{self, Stats};

/// How often certificates and containers (and resources) get checked.
const CERT_CHECK_EVERY: Duration = Duration::from_secs(12 * 3600);
const CONTAINER_CHECK_EVERY: Duration = Duration::from_secs(60);
/// The first check, shortly after startup (the proxy has its configuration by then).
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(30);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn event(kind: &'static str, severity: Severity, title: String, message: String, url: String) -> Event {
    Event { kind, severity, title, message, url, time: None }
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

impl AppState {
    /// Sets the backup and certificate hooks and starts the checks, until shutdown.
    pub fn start_monitors(&self) {
        let st = self.clone();
        self.tracker.set_on_error(Arc::new(move |domains: Vec<String>, msg: String| st.on_cert_error(domains, msg)));
        if let Some(backups) = &self.db_backups {
            let st = self.clone();
            backups.set_on_finish(Arc::new(move |app: store::App, b: store::DBBackup| {
                let st = st.clone();
                async move { st.on_db_backup_finished(&app, &b).await }.boxed()
            }));
        }
        // `stop_proxy` raises it at shutdown, with or without the proxy.
        let monitors = tokio::spawn(self.clone().run_monitors(self.acme_stop.subscribe()));
        // As main's `spawn_loop`: a panic must not stop the alerts silently.
        tokio::spawn(async move {
            if let Err(e) = monitors.await {
                tracing::error!(error = %e, "the monitors stopped");
            }
        });
    }

    /// Sends `events` with a link to `path`; the public URL is read only when there is something
    /// to send.
    async fn send_all(&self, events: Vec<Event>, path: &str) {
        if events.is_empty() {
            return;
        }
        let url = self.panel_link(path).await;
        for mut ev in events {
            ev.url = url.clone();
            self.notify.notify(ev);
        }
    }

    async fn run_monitors(self, mut stop: watch::Receiver<bool>) {
        tokio::select! {
            _ = stop.wait_for(|s| *s) => {}
            _ = self.monitor() => {}
        }
    }

    async fn monitor(&self) {
        let start = Instant::now();
        let ticker = |every: Duration| {
            let mut t = interval_at(start + every, every);
            t.set_missed_tick_behavior(MissedTickBehavior::Skip); // as Go's tickers
            t
        };
        let (mut certs, mut minute) = (ticker(CERT_CHECK_EVERY), ticker(CONTAINER_CHECK_EVERY));
        let mut down = HashSet::new();
        let mut resources = ResourceWatch::default();
        tokio::time::sleep(FIRST_CHECK_AFTER).await;
        self.check_certificates().await;
        if let Some(docker) = &self.docker {
            self.check_containers(docker, &mut down).await;
        }
        self.check_remote(&mut down).await;
        loop {
            tokio::select! {
                _ = certs.tick() => self.check_certificates().await,
                _ = minute.tick() => {
                    if let Some(docker) = &self.docker {
                        self.check_containers(docker, &mut down).await;
                    }
                    self.check_remote(&mut down).await;
                    self.check_resources(&mut resources).await;
                }
            }
        }
    }

    /// Reports a build's result (the builder calls it).
    pub async fn on_build_finished(&self, build_id: i64) {
        let Ok(Some(b)) = self.store.get_build(build_id).await else { return };
        let Ok(Some(site)) = self.store.get_site(b.site_id).await else { return };
        let commit = format!("{} {}", short(&b.commit_sha), b.commit_message).trim().to_string();
        let mut link = self.panel_link(&format!("/sites/{}", site.id)).await;
        match b.status.as_str() {
            store::BUILD_FAILED => self.notify.notify(event(
                notify::BUILD_FAILED,
                Severity::Error,
                format!("Build #{} of {} failed", b.id, site.name),
                format!("{commit} ({})\n{}", b.branch, b.error),
                link,
            )),
            store::BUILD_SUCCESS => {
                let mut title = format!("{} published", site.name);
                if !b.preview.is_empty() {
                    title = format!("Preview of {} ({}) published", site.name, b.branch);
                    let url = previews::preview_url(self, &site, &b.preview).await;
                    if !url.is_empty() {
                        link = url;
                    }
                }
                let message = format!("Build #{} · {commit} ({})", b.id, b.branch);
                self.notify.notify(event(notify::BUILD_SUCCEEDED, Severity::Success, title, message, link));
            }
            _ => {}
        }
    }

    /// Reports the result of an app deployment.
    pub async fn on_app_deploy_finished(&self, deployment_id: i64) {
        let Ok(Some(d)) = self.store.get_app_deployment(deployment_id).await else { return };
        let Ok(Some(a)) = self.store.get_app(d.app_id).await else { return };
        let link = self.panel_link(&format!("/apps/{}", a.id)).await;
        let mut what = format!("{} {}", short(&d.commit_sha), d.commit_message).trim().to_string();
        if what.is_empty() {
            what = d.image.clone();
        }
        match d.status.as_str() {
            store::DEPLOY_FAILED => self.notify.notify(event(
                notify::BUILD_FAILED,
                Severity::Error,
                format!("Deployment #{} of {} failed", d.id, a.name),
                format!("{what}\n{}\nThe previous version is still running.", d.error),
                link,
            )),
            store::DEPLOY_LIVE => self.notify.notify(event(
                notify::BUILD_SUCCEEDED,
                Severity::Success,
                format!("{} deployed", a.name),
                format!("Deployment #{} · {what}", d.id),
                link,
            )),
            _ => {}
        }
    }

    /// Reports a scheduled task that ended badly; a negative code means it never ran or timed out.
    pub async fn on_job_failed(&self, app: &store::App, job: &store::AppJob, exit_code: i64) {
        let what = if exit_code < 0 {
            "couldn't be run or went over the time limit".to_string()
        } else {
            format!("exited with code {exit_code}")
        };
        self.notify.notify(event(
            notify::JOB_FAILED,
            Severity::Error,
            format!("A scheduled task of {} failed", app.name),
            // `{:?}` stands in for Go's `%q`.
            format!("{:?} {what}.", job.command),
            self.panel_link(&format!("/apps/{}", app.id)).await,
        ));
    }

    /// Reports the database backups that failed.
    pub async fn on_db_backup_finished(&self, app: &store::App, b: &store::DBBackup) {
        if b.status != store::DB_BACKUP_FAILED {
            return;
        }
        self.notify.notify(event(
            notify::BACKUP_FAILED,
            Severity::Error,
            format!("The {} backup failed", app.name),
            b.error.clone(),
            self.panel_link(&format!("/apps/{}", app.id)).await,
        ));
    }

    /// Reports a Let's Encrypt failure. The ACME manager retries often, so each domain is only
    /// reported once a day. Called from `CertTracker::record_error`: it doesn't block.
    pub fn on_cert_error(&self, domains: Vec<String>, msg: String) {
        for d in domains {
            if !self.notify.once(&format!("cert_error:{d}"), DAY) {
                continue;
            }
            let hint = hint(&msg);
            let text = if hint.is_empty() { msg.clone() } else { format!("{hint}\n\n{msg}") };
            let st = self.clone();
            tokio::spawn(async move {
                let url = st.panel_link("/proxy-hosts").await;
                let title = format!("Couldn't obtain the certificate for {d}");
                st.notify.notify(event(notify::CERT_ERROR, Severity::Error, title, text, url));
            });
        }
    }

    /// Reports the certificates that expire soon (automatic renewal is failing) or have expired.
    pub async fn check_certificates(&self) {
        // Go stays silent here; the next check, 12 h later, tries again.
        let status = match certificates::statuses(self).await {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!(error = %format!("{e:#}"), "checking the certificates");
                return;
            }
        };
        let mut events = Vec::new();
        for c in status.iter().filter(|c| c.status == CERT_EXPIRING || c.status == CERT_EXPIRED) {
            if !self.notify.once(&format!("cert_expiring:{}", c.domain), DAY) {
                continue;
            }
            let title = match c.not_after {
                // Whole days, truncated as Go's int().
                Some(t) if c.status == CERT_EXPIRING => {
                    format!("The certificate for {} expires in {} days", c.domain, (t.0 - Utc::now()).num_hours() / 24)
                }
                _ => format!("The certificate for {} has expired", c.domain),
            };
            let mut message = "Dockfly should have renewed it: renewal is failing.".to_string();
            if !c.hint.is_empty() {
                message = format!("{message}\n{}", c.hint);
            }
            events.push(event(notify::CERT_EXPIRING, Severity::Warning, title, message, String::new()));
        }
        self.send_all(events, "/proxy-hosts").await;
    }

    /// Reports when a container a proxy host or an app uses goes down, and when it comes back.
    /// `down` remembers which are down between checks, so each outage is reported once.
    pub async fn check_containers(&self, docker: &Docker, down: &mut HashSet<String>) {
        let Ok(hosts) = self.store.list_proxy_hosts().await else { return };
        // Docker not answering is not the containers' fault.
        let Ok(containers) = docker.list_containers().await else { return };
        let state: HashMap<&str, &str> = containers.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
        // Container → what uses it.
        let mut watched: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for h in hosts.into_iter().filter(|h| h.enabled && h.target_type == store::TARGET_DOCKER) {
            watched.entry(h.forward_host).or_default().extend(h.domains);
        }
        // Plus the current container of every running app on this server.
        for a in self.watched_apps().await.into_iter().filter(|a| a.server_id.is_none()) {
            let Some(container) = a.current.as_ref().map(|d| d.container.clone()) else { continue };
            let uses = watched.entry(container).or_default();
            uses.push(format!("app {}", a.name));
            uses.extend(a.domains);
        }
        let mut events = Vec::new();
        for (name, uses) in &watched {
            let st = state.get(name.as_str()).copied();
            let affects = uses.join(", ");
            if st != Some("running") && down.insert(name.clone()) {
                let what = st.map_or("does not exist".to_string(), |s| format!("is \"{s}\""));
                let message = format!("Container {name} {what}. It affects: {affects}.");
                events.push(event(notify::CONTAINER_DOWN, Severity::Error, format!("Container {name} is down"), message, String::new()));
            } else if st == Some("running") && down.remove(name) {
                let title = format!("Container {name} is working again");
                events.push(event(notify::CONTAINER_RECOVERED, Severity::Success, title, format!("It affects: {affects}."), String::new()));
            }
        }
        // Containers nothing watches any more stop counting as down (the remote servers' entries
        // are `check_remote`'s: dropping them here would report the outage every minute).
        down.retain(|n| watched.contains_key(n) || n.starts_with("server:"));
        self.send_all(events, "/proxy-hosts").await;
    }

    /// The apps whose container should be running, with one: not stopped and not mid-deployment
    /// (with volumes, their container is stopped on purpose for a few seconds).
    async fn watched_apps(&self) -> Vec<store::App> {
        let deploying: HashSet<i64> = self
            .store
            .list_app_deployments_by_status(store::DEPLOY_RUNNING)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|d| d.app_id)
            .collect();
        let has_container = |a: &store::App| a.current.as_ref().is_some_and(|d| !d.container.is_empty());
        let apps = self.store.list_apps().await.unwrap_or_default();
        apps.into_iter().filter(|a| !a.stopped && !deploying.contains(&a.id) && has_container(a)).collect()
    }

    /// Watches the remote servers (is their agent connected?) and the containers of their apps.
    /// `down` is `check_containers`'s: the servers are `server:<id>`, their containers
    /// `server:<id>/<container>`.
    pub async fn check_remote(&self, down: &mut HashSet<String>) {
        let Ok(servers) = self.store.list_servers().await else { return };
        let mut online = HashSet::new();
        for sv in &servers {
            let connected = self.hub.online(sv.id).is_some();
            if connected {
                online.insert(sv.id);
            }
            let key = format!("server:{}", sv.id);
            // A server that never connected is not "down": it isn't installed yet.
            if !connected && sv.last_seen_at.is_some() && down.insert(key.clone()) {
                let message = "Its agent is not connected to the panel. Its apps keep serving with their last configuration, but they can't be deployed or monitored.";
                let title = format!("Server {} is disconnected", sv.name);
                self.notify_at(event(notify::SERVER_DOWN, Severity::Error, title, message.into(), String::new()), "/servers").await;
            } else if connected && down.remove(&key) {
                let title = format!("Server {} is connected again", sv.name);
                self.notify_at(event(notify::SERVER_UP, Severity::Success, title, String::new(), String::new()), "/servers").await;
            }
        }
        for a in self.watched_apps().await {
            let (Some(server), Some(container)) = (a.server_id, a.current.as_ref().map(|d| d.container.clone())) else { continue };
            // With no connection we know nothing about its containers.
            if !online.contains(&server) {
                continue;
            }
            // The agent dropped since the check above: still nothing known.
            let Some(docker) = self.apps.docker_for(&a) else { continue };
            let running = docker.inspect_container(&container).await.is_ok_and(|info| info.running);
            let key = format!("server:{server}/{container}");
            let link = format!("/apps/{}", a.id);
            if !running && down.insert(key.clone()) {
                let message = format!("Its container {container} is not running. It affects: {}.", a.domains.join(", "));
                let title = format!("App {} is down", a.name);
                self.notify_at(event(notify::CONTAINER_DOWN, Severity::Error, title, message, String::new()), &link).await;
            } else if running && down.remove(&key) {
                let title = format!("App {} is working again", a.name);
                self.notify_at(event(notify::CONTAINER_RECOVERED, Severity::Success, title, String::new(), String::new()), &link).await;
            }
        }
    }

    /// Sends one event with a link to `path`.
    async fn notify_at(&self, mut ev: Event, path: &str) {
        ev.url = self.panel_link(path).await;
        self.notify.notify(ev);
    }

    /// Alerts when the disk, memory or CPU of this server and of the connected remote ones get
    /// close to the limit.
    pub async fn check_resources(&self, w: &mut ResourceWatch) {
        let mut events = Vec::new();
        if let Ok(st) = sysinfo::read(&self.config.data_dir).await {
            events.extend(w.observe("this server", &st));
        }
        for sv in self.store.list_servers().await.unwrap_or_default() {
            // With no connection (or an old agent) there is no reading: nothing is alerted and
            // nothing is considered resolved.
            if let Ok(st) = self.remote_stats(sv.id).await {
                events.extend(w.observe(&sv.name, &st));
            }
        }
        self.send_all(events, "/servers").await;
    }
}

/// Points below the limit a resource must drop to before it is back to normal, so sitting at the
/// limit doesn't alert in a loop.
const RESOURCE_MARGIN: f64 = 5.0;

fn percent_of(used: u64, total: u64) -> f64 {
    if total == 0 { 0.0 } else { used as f64 / total as f64 * 100.0 }
}

/// The resources watched: (kind, label, limit %, consecutive checks, usage %). An alert fires when
/// usage reaches the limit for that many checks in a row (one a minute): disk has no spikes,
/// memory and CPU do.
fn readings(st: &Stats) -> [(&'static str, &'static str, f64, i64, f64); 3] {
    [
        ("disk", "Disk", 90.0, 1, percent_of(st.disk_used, st.disk_total)),
        ("memory", "Memory", 90.0, 5, percent_of(st.mem_used, st.mem_total)),
        ("cpu", "CPU", 90.0, 10, st.cpu_percent),
    ]
}

/// Per server and resource, how many consecutive checks it has been over the limit; -1 = already
/// alerted.
#[derive(Default)]
pub struct ResourceWatch(HashMap<String, i64>);

impl ResourceWatch {
    /// Records a reading and returns the alerts it warrants (without a link).
    pub fn observe(&mut self, server: &str, st: &Stats) -> Vec<Event> {
        let mut events = Vec::new();
        for (kind, label, limit, checks, used) in readings(st) {
            let key = format!("{server}/{kind}");
            let count = self.0.get(&key).copied().unwrap_or(0);
            if count == -1 {
                if used < limit - RESOURCE_MARGIN {
                    self.0.remove(&key);
                    let title = format!("{label} on {server} is back to normal levels ({used:.0} %)");
                    events.push(event(notify::RESOURCE_NORMAL, Severity::Success, title, String::new(), String::new()));
                }
            } else if used < limit {
                self.0.remove(&key);
            } else if count + 1 >= checks {
                self.0.insert(key, -1);
                events.push(event(
                    notify::RESOURCE_HIGH,
                    Severity::Warning,
                    format!("{label} on {server} is at {used:.0} %"),
                    format!("That is over the {limit:.0} % considered safe. With the disk or the memory full, deployments and databases fail."),
                    String::new(),
                ));
            } else {
                self.0.insert(key, count + 1);
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(evs: &[Event]) -> Vec<&'static str> {
        evs.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn resource_watch() {
        let mut w = ResourceWatch::default();
        let disk = |used| Stats { disk_used: used, disk_total: 100, ..Default::default() };
        let steps = [
            (50, None),
            (92, Some(notify::RESOURCE_HIGH)), // disk alerts on the first reading
            (95, None),                        // and does not repeat
            (88, None),                        // within the margin: still alerting
            (80, Some(notify::RESOURCE_NORMAL)),
            (91, Some(notify::RESOURCE_HIGH)),
        ];
        for (i, (used, want)) in steps.into_iter().enumerate() {
            let got = w.observe("srv", &disk(used));
            assert_eq!(kinds(&got), want.into_iter().collect::<Vec<_>>(), "step {i}");
        }

        // Go's titles and message.
        let mut w = ResourceWatch::default();
        let high = w.observe("this server", &disk(92));
        assert_eq!(high[0].title, "Disk on this server is at 92 %");
        assert_eq!(
            high[0].message,
            "That is over the 90 % considered safe. With the disk or the memory full, deployments and databases fail."
        );
        assert_eq!((high[0].severity, high[0].url.as_str()), (Severity::Warning, ""));
        let normal = w.observe("this server", &disk(80));
        assert_eq!(normal[0].title, "Disk on this server is back to normal levels (80 %)");
        assert_eq!((normal[0].severity, normal[0].message.as_str()), (Severity::Success, ""));

        // Memory needs 5 readings in a row: a lone spike does not alert.
        let mut w = ResourceWatch::default();
        let mem = |used| Stats { mem_used: used, mem_total: 100, ..Default::default() };
        for i in 0..4 {
            assert!(w.observe("srv", &mem(95)).is_empty(), "reading {i}: premature alert");
        }
        w.observe("srv", &mem(10)); // drops: the count restarts
        for _ in 0..4 {
            w.observe("srv", &mem(95));
        }
        assert_eq!(kinds(&w.observe("srv", &mem(95))), [notify::RESOURCE_HIGH], "it must alert on the fifth reading in a row");

        // CPU needs 10; each server counts apart.
        let mut w = ResourceWatch::default();
        let cpu = Stats { cpu_percent: 99.0, ..Default::default() };
        for _ in 0..9 {
            assert!(w.observe("a", &cpu).is_empty() && w.observe("b", &cpu).is_empty());
        }
        assert_eq!(w.observe("a", &cpu)[0].title, "CPU on a is at 99 %");
    }
}
