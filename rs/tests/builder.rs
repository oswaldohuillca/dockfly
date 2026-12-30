//! The build queue and publishing without Docker, against `FakeGit`.

mod common;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use common::fake_git::{self, FakeGit, make_tarball};
use dockfly::builder::{self, BuilderConfig, ContainerBuild, ContainerJob, Hooks, Manager};
use dockfly::gitauth::Resolver;
use dockfly::gitprovider::Commit;
use dockfly::pages::{DEFAULT_LIMITS, Limits, Staging, Storage};
use dockfly::secrets::SecretBox;
use dockfly::store::{self, Build, Deployment, GitConnection, Site, SiteGit, Store};
use sea_orm::ConnectionTrait;
use tokio::sync::Semaphore;

const NO_DOCKER: &str = "Docker is unavailable: mount /var/run/docker.sock to be able to run builds";

struct FakeHooks {
    store: Arc<Store>,
    published: Mutex<Vec<i64>>,
    finished: Mutex<Vec<i64>>,
    fail: AtomicBool,
    panic: AtomicBool,
    /// `on_finish` never returns.
    hang: AtomicBool,
    entered: Semaphore,
    /// `publish` takes a permit, so a test without any holds it there.
    gate: Semaphore,
}

#[async_trait]
impl Hooks for FakeHooks {
    async fn publish(&self, site_id: i64, deployment_id: i64) -> anyhow::Result<()> {
        self.entered.add_permits(1);
        self.gate.acquire().await?.forget();
        assert!(!self.panic.load(Ordering::SeqCst), "panic in publish");
        anyhow::ensure!(!self.fail.load(Ordering::SeqCst), "boom");
        self.published.lock().unwrap().push(deployment_id);
        Ok(self.store.set_active_deployment(site_id, Some(deployment_id)).await?)
    }

    async fn status_url(&self, _: &Site, build: &Build, deployment_id: Option<i64>) -> String {
        match deployment_id {
            Some(_) => format!("https://{}--web.previews.test", build.preview),
            None => "https://panel.test/sites/1".into(),
        }
    }

    async fn on_finish(&self, build_id: i64) {
        self.finished.lock().unwrap().push(build_id);
        if self.hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }
}

struct Env {
    git: FakeGit,
    _dir: tempfile::TempDir,
    st: Arc<Store>,
    pages: Arc<Storage>,
    mgr: Arc<Manager>,
    hooks: Arc<FakeHooks>,
    site: Site,
}

/// Everything but the running queue.
async fn setup(site_git: SiteGit, limits: Limits, configure: impl FnOnce(&mut BuilderConfig)) -> Env {
    dockfly::install_crypto_provider();
    let git = fake_git::start().await;
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Store::open(&dir.path().join("t.db")).await.unwrap());
    let secrets = Arc::new(SecretBox::new(&[7; 32]).unwrap());
    let mut conn = GitConnection {
        provider: "github".into(),
        base_url: git.url().into(),
        username: "oswa".into(),
        token_enc: secrets.seal(b"ghp_test"),
        ..Default::default()
    };
    st.create_git_connection(&mut conn).await.unwrap();
    let mut site = Site { name: "web".into(), domains: vec!["web.test".into()], ..Default::default() };
    st.create_site(&mut site).await.unwrap();
    let linked = SiteGit { git_connection_id: Some(conn.id), repo: "oswa/web".into(), branch: "main".into(), ..site_git };
    st.update_site_git(site.id, &linked).await.unwrap();

    let pages = Arc::new(Storage::new(dir.path().join("sites"), limits));
    let mut config = BuilderConfig {
        store: st.clone(),
        secrets: secrets.clone(),
        providers: Arc::new(Resolver::new(st.clone(), secrets)),
        pages: pages.clone(),
        log_dir: dir.path().join("logs"),
        timeout: Duration::from_secs(180),
        concurrency: 1,
        container: None,
    };
    configure(&mut config);
    let hooks = Arc::new(FakeHooks {
        store: st.clone(),
        published: Mutex::default(),
        finished: Mutex::default(),
        fail: AtomicBool::new(false),
        panic: AtomicBool::new(false),
        hang: AtomicBool::new(false),
        entered: Semaphore::new(0),
        gate: Semaphore::new(1000),
    });
    Env { git, _dir: dir, st, pages, mgr: Arc::new(Manager::new(config)), hooks, site }
}

async fn start(site_git: SiteGit) -> Env {
    let e = setup(site_git, DEFAULT_LIMITS, |_| {}).await;
    e.run();
    e
}

/// Polls until `check` gives a value.
async fn eventually<T, F: Future<Output = Option<T>>>(what: &str, mut check: impl FnMut() -> F) -> T {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        if let Some(v) = check().await {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

impl Env {
    async fn sql(&self, q: &str) {
        self.st.db().execute_unprepared(q).await.unwrap();
    }

    fn run(&self) {
        tokio::spawn(self.mgr.clone().run(self.hooks.clone()));
    }

    async fn enqueue(&self) -> i64 {
        let commit = Commit { sha: "abc123".into(), message: "New homepage".into() };
        self.mgr.enqueue(self.site.id, store::TRIGGER_MANUAL, "main", "", commit).await.unwrap().id
    }

    async fn build(&self, id: i64) -> Build {
        self.st.get_build(id).await.unwrap().unwrap()
    }

    fn log(&self, id: i64) -> String {
        std::fs::read_to_string(self.mgr.log_path(id)).unwrap_or_default()
    }

    /// Waits for the build to finish and returns it with its log.
    async fn wait(&self, id: i64) -> (Build, String) {
        let b = eventually("the build", || async { Some(self.build(id).await).filter(Build::finished) }).await;
        (b, self.log(id))
    }

    /// Waits for `n` commit statuses.
    async fn statuses(&self, n: usize) -> Vec<serde_json::Value> {
        eventually("the commit statuses", || async {
            let all: Vec<_> = self.git.requests().into_iter().filter(|r| r.path.contains("/statuses/")).collect();
            (all.len() >= n).then(|| all.iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect())
        })
        .await
    }

    /// The published file, if it exists.
    fn file(&self, b: &Build, name: &str) -> Option<String> {
        let dir: PathBuf = self.pages.deployment_dir(self.site.id, b.deployment_id.expect("a deployment"));
        std::fs::read_to_string(dir.join(name)).ok()
    }

    /// What there is in the site's folder: deployments and staging folders.
    fn site_folder(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.pages.site_dir(self.site.id)) else { return vec![] };
        entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }

    /// A failed build leaves no deployment behind, neither in the database nor on disk.
    async fn assert_nothing_published(&self) {
        assert!(self.hooks.published.lock().unwrap().is_empty());
        assert!(self.st.list_deployments(self.site.id).await.unwrap().is_empty());
        assert_eq!(self.site_folder(), [""; 0]);
    }
}

fn commands() -> SiteGit {
    SiteGit { build_command: "make".into(), ..Default::default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_html_without_docker() {
    let e = start(SiteGit { output_dir: "public".into(), ..Default::default() }).await;
    e.git.set_tarball(make_tarball("web-abc", &[("public/index.html", "hello"), ("README.md", "not published")]));
    let b = e.mgr.enqueue(e.site.id, store::TRIGGER_MANUAL, "main", "", Commit::default()).await.unwrap();
    assert_eq!((b.status.as_str(), b.trigger.as_str()), ("queued", "manual"));

    let (got, log) = e.wait(b.id).await;
    assert_eq!((got.status.as_str(), got.error.as_str()), ("success", ""), "{log}");
    // A manual build resolves the latest commit.
    assert_eq!((got.commit_sha.as_str(), got.commit_message.as_str()), ("abc123", "Fix the menu"));
    assert_eq!(e.file(&got, "index.html").unwrap(), "hello");
    assert_eq!(e.file(&got, "README.md"), None);
    let dep: Deployment = e.st.get_deployment(e.site.id, got.deployment_id.unwrap()).await.unwrap().unwrap();
    assert_eq!((dep.source.as_str(), dep.commit_sha.as_str(), dep.branch.as_str()), ("github", "abc123", "main"));
    assert_eq!((dep.file_count, dep.total_bytes), (1, 5));
    let (body, end) = log.rsplit_once("\n✔ Published in ").unwrap();
    assert_eq!(
        body,
        "▶ Looking up the latest commit on main…\n\
         ▶ oswa/web@abc123 (main): Fix the menu\n\
         ▶ No build commands: the repository files are published as they are\n\
         ▶ Publishing 1 files (5 B)…\n"
    );
    assert!(end.ends_with("s\n"), "{end}");
    assert_eq!(*e.hooks.published.lock().unwrap(), [dep.id]);
    eventually("on_finish", || async { (*e.hooks.finished.lock().unwrap() == [b.id]).then_some(()) }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_build_and_status() {
    let e = start(SiteGit::default()).await;
    e.git.set_repo("oswa/web", &["main", "feature/login"]);
    let b = e.mgr.enqueue(e.site.id, store::TRIGGER_PUSH, "feature/login", "feature-login", Commit::default()).await.unwrap();
    let (got, log) = e.wait(b.id).await;
    assert_eq!(got.status, "success", "{log}");
    assert!(log.contains("▶ Preview of branch feature/login\n"), "{log}");
    let previews = e.st.list_previews(e.site.id).await.unwrap();
    assert_eq!(previews.len(), 1);
    assert_eq!((previews[0].id, previews[0].preview.as_str()), (got.deployment_id.unwrap(), "feature-login"));
    assert_eq!(previews[0].branch, "feature/login");
    assert!(e.st.list_deployments(e.site.id).await.unwrap().is_empty());

    let st = e.statuses(2).await;
    assert_eq!(st[0]["state"], "pending");
    assert_eq!(st[0]["description"], "Building…");
    assert_eq!(st[0]["context"], "dockfly/web (preview)");
    assert_eq!(st[0]["target_url"], "https://panel.test/sites/1");
    assert_eq!(st[1]["state"], "success");
    assert_eq!(st[1]["description"], "Preview published");
    assert_eq!(st[1]["target_url"], "https://feature-login--web.previews.test");
}

/// A preview's queued builds do not cancel the production ones.
#[tokio::test(flavor = "multi_thread")]
async fn enqueue_supersedes_only_the_same_preview() {
    let e = setup(SiteGit::default(), DEFAULT_LIMITS, |_| {}).await;
    let mut ids = Vec::new();
    for preview in ["", "x", "x"] {
        let b = e.mgr.enqueue(e.site.id, store::TRIGGER_PUSH, "b", preview, Commit::default()).await.unwrap();
        ids.push(b.id);
    }
    assert_eq!(e.build(ids[0]).await.status, "queued");
    let old = e.build(ids[1]).await;
    assert_eq!((old.status.as_str(), old.error.as_str()), ("canceled", "superseded by a more recent commit"));
    assert_eq!(e.build(ids[2]).await.status, "queued");
}

#[test]
fn prune_logs() {
    let dir = tempfile::tempdir().unwrap();
    let day = Duration::from_secs(24 * 3600);
    for (name, age) in [("1.log", 40), ("app-2.log", 0), ("other.txt", 40)] {
        let f = std::fs::File::create(dir.path().join(name)).unwrap();
        f.set_modified(SystemTime::now() - day * age).unwrap();
    }
    builder::prune_logs(dir.path(), day * 30);
    let mut left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    left.sort();
    assert_eq!(left, ["app-2.log", "other.txt"]);
    builder::prune_logs(&dir.path().join("missing"), day);
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_recovers_builds() {
    let e = setup(SiteGit::default(), DEFAULT_LIMITS, |_| {}).await;
    let mut ids = Vec::new();
    for status in [store::BUILD_RUNNING, store::BUILD_QUEUED] {
        let mut b = Build { site_id: e.site.id, status: status.into(), branch: "main".into(), ..Default::default() };
        e.st.create_build(&mut b).await.unwrap();
        ids.push(b.id);
    }
    e.run();
    let (interrupted, _) = e.wait(ids[0]).await;
    assert_eq!((interrupted.status.as_str(), interrupted.error.as_str()), ("failed", "interrupted by a Dockfly restart"));
    let (queued, log) = e.wait(ids[1]).await;
    assert_eq!(queued.status, "success", "{log}");
}

/// The channel holds 256: more than that must not block the recovery.
#[tokio::test(flavor = "multi_thread")]
async fn restart_recovers_more_builds_than_the_queue_holds() {
    let e = setup(SiteGit::default(), DEFAULT_LIMITS, |_| {}).await;
    e.st.update_site_git(e.site.id, &SiteGit::default()).await.unwrap(); // not linked: they fail at once
    let mut last = 0;
    for _ in 0..260 {
        let mut b = Build { site_id: e.site.id, status: store::BUILD_QUEUED.into(), ..Default::default() };
        e.st.create_build(&mut b).await.unwrap();
        last = b.id;
    }
    e.run();
    assert_eq!(e.wait(last).await.0.error, "the site is not linked to any repository");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_without_docker_fail() {
    let e = start(commands()).await;
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert_eq!((got.status.as_str(), got.error.as_str()), ("failed", NO_DOCKER));
    assert!(log.ends_with(&format!("\n✘ {NO_DOCKER}\n")), "{log}");
    let st = e.statuses(2).await;
    assert_eq!(st[1]["state"], "failure");
    assert_eq!(st[1]["description"], NO_DOCKER);
    assert_eq!(st[1]["target_url"], "https://panel.test/sites/1");
    e.assert_nothing_published().await;
}

/// Failing commit statuses are only logged by the server.
#[tokio::test(flavor = "multi_thread")]
async fn failing_statuses_do_not_fail_the_build() {
    let e = start(SiteGit::default()).await;
    e.git.fail_statuses();
    let id = e.enqueue().await;
    assert_eq!(e.wait(id).await.0.status, "success");
}

/// What a `FakeContainer` does with its job.
#[derive(Clone, Copy)]
enum Act {
    Publish,
    /// Writes 6 MiB of log.
    Noise,
    /// Panics the first time.
    Panic,
    /// Writes a file, then waits for the cancellation.
    Wait,
    /// Fills the log, a FIFO, so that the builder's next line waits for a reader.
    FillLog,
}

struct FakeContainer {
    act: Act,
    recovered: AtomicBool,
    runs: AtomicUsize,
    /// The path of the log, for `FillLog`.
    log: Mutex<Option<PathBuf>>,
    seen: Mutex<Option<(serde_json::Value, Commit, String)>>,
}

impl FakeContainer {
    fn new(act: Act) -> Arc<FakeContainer> {
        Arc::new(FakeContainer { act, recovered: AtomicBool::new(false), runs: AtomicUsize::new(0), log: Mutex::default(), seen: Mutex::default() })
    }
}

/// Opens a FIFO without ever blocking.
fn fifo(path: &std::path::Path) -> std::fs::File {
    use rustix::fs::{Mode, OFlags};
    rustix::fs::open(path, OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).unwrap().into()
}

#[async_trait]
impl ContainerBuild for FakeContainer {
    async fn recover(&self) {
        self.recovered.store(true, Ordering::SeqCst);
    }

    async fn build(&self, mut job: ContainerJob<'_>) -> anyhow::Result<Staging> {
        let run = self.runs.fetch_add(1, Ordering::SeqCst);
        *self.seen.lock().unwrap() = Some((serde_json::to_value(&job.env)?, job.commit.clone(), job.build.commit_sha.clone()));
        writeln!(job.log, "$ make")?;
        job.staging.add("dist/index.html", &mut &b"built"[..])?;
        match self.act {
            Act::Publish => {}
            Act::Noise => {
                for _ in 0..6 * 1024 {
                    job.log.write_all(&[b'x'; 1024])?;
                }
            }
            Act::Panic => assert!(run > 0, "first run"),
            Act::FillLog => {
                let mut fifo = fifo(self.log.lock().unwrap().as_ref().unwrap());
                while fifo.write(b"x").is_ok() {}
            }
            Act::Wait => {
                job.cancel.cancelled().await;
                anyhow::bail!("stopped");
            }
        }
        Ok(job.staging)
    }

    async fn clear_cache(&self, _: i64) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn container_seam() {
    let c = FakeContainer::new(Act::Publish);
    let env = SecretBox::new(&[7; 32]).unwrap().seal(br#"{"API_URL":"https://api.example.com","B":"2"}"#);
    let e = setup(SiteGit { build_env_enc: env, ..commands() }, DEFAULT_LIMITS, |cfg| cfg.container = Some(c.clone())).await;
    e.run();
    let b = e.mgr.enqueue(e.site.id, store::TRIGGER_MANUAL, "main", "", Commit::default()).await.unwrap();
    let (got, log) = e.wait(b.id).await;
    assert_eq!(got.status, "success", "{log}");
    assert_eq!(e.file(&got, "index.html").unwrap(), "built");
    let (env, commit, build_sha) = c.seen.lock().unwrap().take().unwrap();
    assert_eq!(env, serde_json::json!({"API_URL": "https://api.example.com", "B": "2"}));
    assert_eq!((commit.sha.as_str(), commit.message.as_str(), build_sha.as_str()), ("abc123", "Fix the menu", "abc123"));
    assert!(c.recovered.load(Ordering::SeqCst));
    assert!(log.contains("$ make\n") && !log.contains("api.example.com"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn log_is_capped() {
    let c = FakeContainer::new(Act::Noise);
    let e = setup(commands(), DEFAULT_LIMITS, |cfg| cfg.container = Some(c)).await;
    e.run();
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert_eq!(got.status, "success");
    let notice = "\n… log truncated: maximum size reached\n";
    assert!(log.ends_with(notice));
    assert_eq!(log.len(), (5 << 20) + notice.len());
}

/// A bug in one build must not stop the queue.
#[tokio::test(flavor = "multi_thread")]
async fn queue_survives_a_panic() {
    let c = FakeContainer::new(Act::Panic);
    let e = setup(commands(), DEFAULT_LIMITS, |cfg| cfg.container = Some(c)).await;
    e.run();
    let first = e.enqueue().await;
    let (got, log) = e.wait(first).await;
    assert_eq!((got.status.as_str(), got.error.as_str()), ("failed", "internal error"));
    assert_eq!(e.site_folder(), [""; 0]);
    assert!(log.ends_with("\n✘ internal error\n"), "{log}");
    let st = e.statuses(2).await;
    assert_eq!((&st[1]["state"], &st[1]["description"]), (&"failure".into(), &"internal error".into()));
    eventually("on_finish", || async { (*e.hooks.finished.lock().unwrap() == [first]).then_some(()) }).await;
    let second = e.enqueue().await;
    assert_eq!(e.wait(second).await.0.status, "success");
}

/// The site is already published when the activation panics, so the build keeps its deployment.
#[tokio::test(flavor = "multi_thread")]
async fn panic_while_publishing_keeps_the_deployment() {
    let e = start(SiteGit::default()).await;
    e.hooks.panic.store(true, Ordering::SeqCst);
    let id = e.enqueue().await;
    let (got, _) = e.wait(id).await;
    assert_eq!((got.status.as_str(), got.error.as_str()), ("failed", "internal error"));
    assert!(e.file(&got, "index.html").is_some());
}

/// Makes the database refuse to move a build to one of `statuses`.
async fn refuse(e: &Env, statuses: &str) {
    e.sql(&format!(
        "CREATE TRIGGER refuse BEFORE UPDATE OF status ON builds WHEN NEW.status IN ({statuses}) \
         BEGIN SELECT RAISE(ABORT, 'refused'); END"
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn final_status_survives_database_errors() {
    let e = start(SiteGit::default()).await;
    refuse(&e, "'success', 'failed', 'canceled'").await;
    let id = e.enqueue().await;
    eventually("the last log line", || async { e.log(id).contains("✔ Published").then_some(()) }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.build(id).await.status, "running");
    // Nobody hears of a result that is not saved yet.
    assert!(e.hooks.finished.lock().unwrap().is_empty());
    assert_eq!(e.statuses(1).await.len(), 1);
    e.sql("DROP TRIGGER refuse").await;
    let (got, _) = e.wait(id).await;
    assert_eq!(got.status, "success");
    assert!(got.deployment_id.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn start_survives_database_errors() {
    let e = start(SiteGit::default()).await;
    refuse(&e, "'running'").await;
    let id = e.enqueue().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.build(id).await.status, "queued");
    e.sql("DROP TRIGGER refuse").await;
    assert_eq!(e.wait(id).await.0.status, "success");
}

#[tokio::test(flavor = "multi_thread")]
async fn build_that_cannot_start_fails() {
    let e = start(SiteGit::default()).await;
    refuse(&e, "'running'").await;
    let id = e.enqueue().await;
    let (got, _) = e.wait(id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.starts_with("could not start the build: "), "{}", got.error);
}

#[tokio::test(flavor = "multi_thread")]
async fn log_that_cannot_be_created() {
    let e = setup(SiteGit::default(), DEFAULT_LIMITS, |_| {}).await;
    let id = e.enqueue().await;
    std::fs::create_dir_all(e.mgr.log_path(id)).unwrap();
    e.run();
    let (got, _) = e.wait(id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.starts_with("could not create the log: "), "{}", got.error);
    e.assert_nothing_published().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrency_runs_builds_at_once() {
    let c = FakeContainer::new(Act::Wait);
    let e = setup(commands(), DEFAULT_LIMITS, |cfg| {
        cfg.container = Some(c.clone());
        cfg.concurrency = 2;
    })
    .await;
    e.run();
    let mut ids = Vec::new();
    for preview in ["a", "b"] {
        let b = e.mgr.enqueue(e.site.id, store::TRIGGER_PUSH, "main", preview, Commit::default()).await.unwrap();
        ids.push(b.id);
    }
    eventually("both builds", || async { (c.runs.load(Ordering::SeqCst) == 2).then_some(()) }).await;
    for id in ids {
        assert_eq!(e.build(id).await.status, "running");
        e.mgr.cancel(id).await.unwrap();
        assert_eq!(e.wait(id).await.0.status, "canceled");
    }
}

/// Holds the builder between `finish` and the deployment: its log is a FIFO that is full.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_after_the_files_are_ready() {
    let c = FakeContainer::new(Act::FillLog);
    let e = setup(commands(), DEFAULT_LIMITS, |cfg| cfg.container = Some(c.clone())).await;
    let id = e.enqueue().await;
    let path = e.mgr.log_path(id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    rustix::fs::mknodat(rustix::fs::CWD, &path, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o600), 0).unwrap();
    let mut log = fifo(&path);
    *c.log.lock().unwrap() = Some(path);
    e.run();
    // `finish` moves the only folder, `dist`, one level up.
    eventually("finish", || async {
        let staging = e.site_folder().into_iter().find(|n| n.starts_with(".staging-") && !n.ends_with(".hoist"))?;
        e.pages.site_dir(e.site.id).join(staging).join("index.html").exists().then_some(())
    })
    .await;
    e.mgr.cancel(id).await.unwrap();
    let got = eventually("the build", || {
        while matches!(log.read(&mut [0; 4096]), Ok(1..)) {}
        async { Some(e.build(id).await).filter(Build::finished) }
    })
    .await;
    assert_eq!((got.status.as_str(), got.deployment_id), ("canceled", None));
    e.assert_nothing_published().await;
}

/// Waits until the build has a staging folder, that is, until it is writing files.
async fn wait_for_staging(e: &Env) {
    eventually("the staging folder", || async { e.site_folder().iter().any(|n| n.starts_with(".staging-")).then_some(()) }).await;
}

/// The stall never ends, so any bound proves the cancel stopped it; a loaded machine needs slack.
const PROMPT: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread")]
async fn cancel_stops_a_stalled_download() {
    let e = start(SiteGit::default()).await;
    e.git.stall_tarball();
    let id = e.enqueue().await;
    wait_for_staging(&e).await;
    let start = Instant::now();
    e.mgr.cancel(id).await.unwrap();
    let (got, log) = e.wait(id).await;
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    assert_eq!((got.status.as_str(), got.error.as_str()), ("canceled", "canceled"));
    assert!(log.ends_with("\n✘ canceled\n"), "{log}");
    e.assert_nothing_published().await;
    // Canceled builds send no notification, but the commit is marked.
    let st = e.statuses(2).await;
    assert_eq!((&st[1]["state"], &st[1]["description"]), (&"failure".into(), &"canceled".into()));
    assert!(e.hooks.finished.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_reaches_the_container() {
    let c = FakeContainer::new(Act::Wait);
    let e = setup(commands(), DEFAULT_LIMITS, |cfg| cfg.container = Some(c)).await;
    e.run();
    let id = e.enqueue().await;
    wait_for_staging(&e).await;
    e.mgr.cancel(id).await.unwrap();
    assert_eq!(e.wait(id).await.0.status, "canceled");
    e.assert_nothing_published().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_is_reported() {
    for before_headers in [false, true] {
        let e = setup(SiteGit::default(), DEFAULT_LIMITS, |cfg| cfg.timeout = Duration::from_millis(1500)).await;
        if before_headers { e.git.stall_tarball_headers() } else { e.git.stall_tarball() }
        e.run();
        let id = e.enqueue().await;
        let (got, log) = e.wait(id).await;
        assert_eq!((got.status.as_str(), got.error.as_str()), ("failed", "exceeded the 1.5s time limit"));
        assert!(log.ends_with("\n✘ exceeded the 1.5s time limit\n"), "{log}");
        e.assert_nothing_published().await;
    }
}

/// 32 GiB of zeros outside the published folder: skipped bytes have no limit but the timeout,
/// which here finds the extraction busy instead of waiting for the network.
#[tokio::test(flavor = "multi_thread")]
async fn timeout_stops_a_running_extraction() {
    const MEMBER: usize = 64 << 20;
    let gz = |data: &[u8]| {
        let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        w.write_all(data).unwrap();
        w.finish().unwrap()
    };
    let mut h = tar::Header::new_gnu();
    h.set_path("web-abc/big.bin").unwrap();
    h.set_size((MEMBER * 512) as u64);
    h.set_cksum();
    let mut tarball = gz(h.as_bytes());
    tarball.extend(gz(&vec![0; MEMBER]).repeat(512));

    let site_git = SiteGit { output_dir: "public".into(), ..Default::default() };
    let e = setup(site_git, DEFAULT_LIMITS, |cfg| cfg.timeout = Duration::from_secs(1)).await;
    e.git.set_tarball(tarball);
    e.run();
    let start = Instant::now();
    let id = e.enqueue().await;
    let (got, _) = e.wait(id).await;
    assert_eq!(got.error, "exceeded the 1s time limit");
    assert!(start.elapsed() < PROMPT, "{:?}", start.elapsed());
    e.assert_nothing_published().await;
}

/// Publishing is not left half done: a cancel that arrives then only changes the result.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_does_not_interrupt_publishing() {
    let e = start(SiteGit::default()).await;
    e.hooks.gate.forget_permits(1000);
    let id = e.enqueue().await;
    e.hooks.entered.acquire().await.unwrap().forget();
    e.mgr.cancel(id).await.unwrap();
    e.hooks.gate.add_permits(1);
    let (got, _) = e.wait(id).await;
    assert_eq!(got.status, "canceled");
    assert!(e.file(&got, "index.html").is_some());
    assert_eq!(e.st.get_site(e.site.id).await.unwrap().unwrap().active_deployment_id, got.deployment_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_while_queued() {
    let e = setup(SiteGit::default(), DEFAULT_LIMITS, |_| {}).await;
    let first = e.enqueue().await;
    e.mgr.cancel(first).await.unwrap();
    let b = e.build(first).await;
    assert_eq!((b.status.as_str(), b.error.as_str()), ("canceled", "canceled"));
    assert_eq!(e.mgr.cancel(first).await.unwrap_err().to_string(), "the build already finished");

    e.run();
    let second = e.enqueue().await;
    assert_eq!(e.wait(second).await.0.status, "success");
    assert_eq!(e.build(first).await.status, "canceled");
    assert!(!e.mgr.log_path(first).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_full() {
    let e = setup(SiteGit::default(), DEFAULT_LIMITS, |_| {}).await;
    let mut waiting = 0;
    for _ in 0..256 {
        waiting = e.enqueue().await;
    }
    let err = e.mgr.enqueue(e.site.id, store::TRIGGER_PUSH, "main", "", Commit::default()).await.unwrap_err();
    assert_eq!(err.to_string(), "the build queue is full; try again in a few minutes");
    let last = e.st.list_builds(e.site.id, 1).await.unwrap().remove(0);
    assert_eq!((last.status.as_str(), last.error.as_str()), ("failed", "the build queue is full"));
    // The one that waited is still worth building.
    assert_eq!(e.build(waiting).await.status, "queued");
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_tarball_fails_cleanly() {
    let limits = Limits { max_files: 2, max_bytes: 2 << 20 };
    let e = setup(SiteGit::default(), limits, |_| {}).await;
    e.run();
    let big = "x".repeat((2 << 20) + 1);
    let good = make_tarball("r", &[("index.html", "some content")]);
    let truncated = good[..good.len() / 2].to_vec();
    for (tarball, want) in [
        (b"<html>not an archive</html>".to_vec(), "the downloaded code is not a .tar.gz: "),
        (vec![], "the downloaded code is not a .tar.gz: "),
        (truncated, "invalid tar: "),
        (make_tarball("r", &[("a", ""), ("b", ""), ("c", "")]), "more than 2 files"),
        (make_tarball("r", &[("a", &big)]), "the deployment is larger than 2 MiB uncompressed"),
        (make_tarball("r", &[]), "no file was received"),
    ] {
        e.git.set_tarball(tarball);
        let id = e.enqueue().await;
        let (got, log) = e.wait(id).await;
        assert_eq!(got.status, "failed", "{want}");
        assert!(got.error.starts_with(want), "{want}: {}", got.error);
        assert!(log.ends_with(&format!("\n✘ {}\n", got.error)), "{log}");
        e.assert_nothing_published().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn root_and_output_dirs_select_the_subtree() {
    let files = [("index.html", "root"), ("app/index.html", "app"), ("app/dist/index.html", "dist"), ("dist/index.html", "other")];
    for (root, output, want) in [("", "", "root"), ("app", "", "app"), ("app", "dist", "dist"), ("", "dist", "other"), ("app", ".", "app")] {
        let e = start(SiteGit { root_dir: root.into(), output_dir: output.into(), ..Default::default() }).await;
        e.git.set_tarball(make_tarball("r", &files));
        let id = e.enqueue().await;
        let (got, log) = e.wait(id).await;
        assert_eq!(got.status, "success", "{log}");
        assert_eq!(e.file(&got, "index.html").unwrap(), want, "{root:?} {output:?}");
    }
}

/// GitHub redirects the download to a link with a temporary token. A connection that breaks in
/// the middle must not show it, nor the account's token.
#[tokio::test(flavor = "multi_thread")]
async fn broken_download_does_not_show_the_link() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut s, _) = listener.accept().await.unwrap();
        let _ = s.read(&mut [0; 4096]).await;
        let tarball = make_tarball("r", &[("index.html", "hello")]);
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100000\r\n\r\n").await.unwrap();
        s.write_all(&tarball[..tarball.len() / 2]).await.unwrap();
    });
    let e = start(SiteGit::default()).await;
    e.git.redirect_tarball(Some(&format!("http://{addr}/archive?token=TEMPORARY")));
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.contains("reading a body"), "{}", got.error);
    for secret in ["TEMPORARY", "ghp_test", &addr.to_string()] {
        assert!(!got.error.contains(secret) && !log.contains(secret), "{log}");
    }
    e.assert_nothing_published().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_publish_keeps_the_deployment() {
    let e = start(SiteGit::default()).await;
    e.hooks.fail.store(true, Ordering::SeqCst);
    let id = e.enqueue().await;
    let (got, _) = e.wait(id).await;
    assert_eq!((got.status.as_str(), got.error.as_str()), ("failed", "publishing: boom"));
    assert!(e.file(&got, "index.html").is_some());
    assert_eq!(e.statuses(2).await[1]["target_url"], "https://panel.test/sites/1");
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_rename_deletes_the_row() {
    let e = start(SiteGit::default()).await;
    let taken = e.pages.deployment_dir(e.site.id, 1);
    std::fs::create_dir_all(taken.join("in-the-way")).unwrap();
    let id = e.enqueue().await;
    let (got, _) = e.wait(id).await;
    assert_eq!((got.status.as_str(), got.deployment_id), ("failed", None));
    assert!(e.st.list_deployments(e.site.id).await.unwrap().is_empty());
    assert_eq!(e.site_folder(), ["1"]);
}

#[test]
fn site_env_opens_and_never_quotes_values() {
    let secrets = SecretBox::new(&[7; 32]).unwrap();
    let site = |enc: Vec<u8>| Site { git: SiteGit { build_env_enc: enc, ..Default::default() }, ..Default::default() };
    let open = |enc| builder::site_env(&secrets, &site(enc));
    assert!(open(vec![]).unwrap().is_empty());
    assert!(open(secrets.seal(b"null")).unwrap().is_empty());
    assert_eq!(open(secrets.seal(br#"{"A":"1"}"#)).unwrap()["A"], "1");
    assert_eq!(open(vec![1; 40]).unwrap_err().to_string(), "could not decrypt: wrong key or corrupted data");
    let err = open(secrets.seal(br#""hunter2""#)).unwrap_err();
    assert!(!format!("{err:#} {err:?}").contains("hunter2"), "{err:?}");
}

/// The runtime waits for its blocking threads when the process ends.
#[test]
fn shutdown_does_not_wait_for_a_stalled_download() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (e, id) = rt.block_on(async {
        let e = start(SiteGit::default()).await;
        e.git.redirect_tarball(Some(&format!("http://{addr}/x")));
        let id = e.enqueue().await;
        (e, id)
    });
    // A server outside the runtime, so that its connection outlives it.
    let (mut held, _) = listener.accept().unwrap();
    // Big and hard to compress, so that half of it surely decodes into files.
    let big: String = (0..200_000u64).map(|i| char::from(b'a' + (i.wrapping_mul(2654435761) >> 7 & 15) as u8)).collect();
    let tarball = make_tarball("r", &[("index.html", "hello"), ("big.txt", &big)]);
    held.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", tarball.len()).as_bytes()).unwrap();
    held.write_all(&tarball[..tarball.len() / 2]).unwrap();
    rt.block_on(async {
        eventually("the staging folder", || async {
            let b = e.build(id).await;
            assert!(!b.finished(), "the build ended early: {} {}\n{}", b.status, b.error, e.log(id));
            e.site_folder().iter().any(|n| n.starts_with(".staging-")).then_some(())
        })
        .await
    });
    assert_eq!(rt.block_on(e.build(id)).status, "running");

    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(rt);
        done.send(()).unwrap();
    });
    ended.recv_timeout(Duration::from_secs(20)).expect("the runtime must stop");
    drop(held);
}

/// A notifier that never answers does not hold the queue: `on_finish` runs on its own.
#[tokio::test(flavor = "multi_thread")]
async fn hung_on_finish_does_not_stop_the_queue() {
    let e = start(SiteGit::default()).await;
    e.hooks.hang.store(true, Ordering::SeqCst);
    let first = e.enqueue().await;
    assert_eq!(e.wait(first).await.0.status, "success");
    // One worker: the second build runs only if the first one's hook did not keep it.
    let second = e.enqueue().await;
    assert_eq!(e.wait(second).await.0.status, "success");
    eventually("both hooks", || async { (*e.hooks.finished.lock().unwrap() == [first, second]).then_some(()) }).await;
}
