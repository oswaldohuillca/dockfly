//! Site builds in containers: against `FakeDocker`, and against a real Docker with
//! `DOCKFLY_DOCKER_TESTS=1` (Go's builder tests).

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::fake_docker::{self, FakeDocker, Recorded};
use common::fake_git::{self, FakeGit, make_tarball};
use dockfly::build_container::{BuildLimits, CACHE_ENV, DockerBuild, LABEL_BUILD, cache_volume, script};
use dockfly::builder::{BuilderConfig, ContainerBuild, Hooks, Manager};
use dockfly::docker::Docker;
use dockfly::gitauth::Resolver;
use dockfly::gitprovider::Commit;
use dockfly::pages::{DEFAULT_LIMITS, Storage};
use dockfly::secrets::SecretBox;
use dockfly::store::{self, Build, GitConnection, Site, SiteGit, Store};
use serde_json::{Value, json};

struct NoHooks {
    store: Arc<Store>,
}

#[async_trait]
impl Hooks for NoHooks {
    async fn publish(&self, site_id: i64, deployment_id: i64) -> anyhow::Result<()> {
        Ok(self.store.set_active_deployment(site_id, Some(deployment_id)).await?)
    }

    async fn status_url(&self, _: &Site, _: &Build, _: Option<i64>) -> String {
        String::new()
    }

    async fn on_finish(&self, _: i64) {}
}

struct Env {
    _git: FakeGit,
    _dir: tempfile::TempDir,
    st: Arc<Store>,
    pages: Arc<Storage>,
    mgr: Arc<Manager>,
    build: Arc<DockerBuild>,
    site: Site,
}

const LIMITS: BuildLimits = BuildLimits { memory_mb: 2048, cpus: 2.0, network: None, egress_proxy: None };

/// A site linked to `oswa/web` on a `FakeGit` serving `files`, built in `docker`; the queue runs.
async fn setup(docker: Docker, site_git: SiteGit, build_env: Option<&[u8]>, files: &[(&str, &str)]) -> Env {
    dockfly::install_crypto_provider();
    let git = fake_git::start().await;
    git.set_tarball(make_tarball("oswa-web-abc123", files));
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
    let linked = SiteGit {
        git_connection_id: Some(conn.id),
        repo: "oswa/web".into(),
        branch: "main".into(),
        build_env_enc: build_env.map(|env| secrets.seal(env)).unwrap_or_default(),
        ..site_git
    };
    st.update_site_git(site.id, &linked).await.unwrap();
    site.git = linked;

    let build = Arc::new(DockerBuild::new(docker, LIMITS));
    let pages = Arc::new(Storage::new(dir.path().join("sites"), DEFAULT_LIMITS));
    let mgr = Arc::new(Manager::new(BuilderConfig {
        store: st.clone(),
        secrets: secrets.clone(),
        providers: Arc::new(Resolver::new(st.clone(), secrets)),
        pages: pages.clone(),
        log_dir: dir.path().join("logs"),
        timeout: Duration::from_secs(180),
        concurrency: 1,
        container: Some(build.clone()),
    }));
    tokio::spawn(mgr.clone().run(Arc::new(NoHooks { store: st.clone() })));
    Env { _git: git, _dir: dir, st, pages, mgr, build, site }
}

impl Env {
    async fn enqueue(&self) -> i64 {
        let commit = Commit { sha: "abc123def".into(), message: "New homepage".into() };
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

    fn file(&self, b: &Build, name: &str) -> String {
        let dir = self.pages.deployment_dir(self.site.id, b.deployment_id.expect("a deployment"));
        std::fs::read_to_string(dir.join(name)).unwrap_or_default().trim().to_string()
    }
}

/// Polls until `check` gives a value.
async fn eventually<T, F: Future<Output = Option<T>>>(what: &str, mut check: impl FnMut() -> F) -> T {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(240) {
        if let Some(v) = check().await {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

const IMAGE: &str = "oven/bun:1";

async fn fake() -> (FakeDocker, Docker) {
    let fake = fake_docker::start().await;
    fake.add_image(IMAGE);
    let docker = Docker::connect(&fake.socket()).unwrap();
    (fake, docker)
}

fn commands() -> SiteGit {
    SiteGit { install_command: "bun install".into(), build_command: "bun run build".into(), output_dir: "dist".into(), ..Default::default() }
}

/// The body of the request that created the container `name`.
fn created(fake: &FakeDocker, name: &str) -> Value {
    fake.requests_to("/containers/create").iter().find(|r| r.query.contains(&format!("name={name}"))).expect(name).json()
}

/// The create bodies of the cache helpers.
fn cache_helpers(fake: &FakeDocker) -> Vec<Value> {
    let creates = fake.requests_to("/containers/create");
    creates.iter().map(Recorded::json).filter(|b| b["Labels"][LABEL_BUILD] == "cache").collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_reach_docker() {
    let (fake, docker) = fake().await;
    docker.create_internal_network("dockfly-build", Default::default()).await.unwrap();
    let e = setup(docker, SiteGit { root_dir: "app".into(), ..commands() }, Some(br#"{"API_URL":"https://api.example.com","B":"2"}"#), &[("app/package.json", "{}")]).await;
    e.build.set_egress("dockfly-build", "http://dockfly-egress:3128".into());
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert!(got.finished(), "{log}");

    let body = created(&fake, &format!("dockfly-build-{id}"));
    assert_eq!(body["Image"], IMAGE);
    assert_eq!(body["User"], "1000:1000");
    assert_eq!(body["WorkingDir"], "/workspace/app");
    assert_eq!(body["Cmd"], json!(["sh", "-c", script("bun install", "bun run build")]));
    assert_eq!(body["Labels"], json!({"dockfly.build": id.to_string()}));
    let host = &body["HostConfig"];
    assert_eq!(host["Memory"], json!(2048i64 << 20));
    assert_eq!(host["MemorySwap"], host["Memory"]);
    assert_eq!(host["NanoCpus"], json!(2_000_000_000i64));
    assert_eq!(host["PidsLimit"], json!(1024));
    assert_eq!(host["CapDrop"], json!(["ALL"]));
    assert_eq!(host["SecurityOpt"], json!(["no-new-privileges"]));
    assert_eq!(host["NetworkMode"], "dockfly-build");
    assert_eq!(host["Mounts"], json!([{"Type": "volume", "Source": cache_volume(e.site.id), "Target": "/cache"}]));

    let proxy = "http://dockfly-egress:3128";
    let mut want = vec![
        "CI=true".to_string(),
        "HOME=/tmp".into(),
        "NO_COLOR=1".into(),
        "DOCKFLY_COMMIT_SHA=abc123def".into(),
        "DOCKFLY_BRANCH=main".into(),
        "API_URL=https://api.example.com".into(),
        "B=2".into(),
        format!("HTTP_PROXY={proxy}"),
        format!("HTTPS_PROXY={proxy}"),
        format!("http_proxy={proxy}"),
        format!("https_proxy={proxy}"),
        "NO_PROXY=".into(),
        "no_proxy=".into(),
    ];
    want.extend(CACHE_ENV.iter().map(|e| e.to_string()));
    assert_eq!(body["Env"], json!(want));

    // The code goes in at `/` (repack puts it under `workspace/`); the output comes from
    // `<workdir>/<output_dir>`.
    let archive = fake.requests_to("/archive");
    let put: Vec<_> = archive.iter().filter(|r| r.method == "PUT").map(|r| r.query.as_str()).collect();
    let get: Vec<_> = archive.iter().filter(|r| r.method == "GET").map(|r| r.query.as_str()).collect();
    assert_eq!((put, get), (vec!["path=/"], vec!["path=/workspace/app/dist"]));
    // The environment goes to Docker only, never to the log.
    assert!(!log.contains("api.example.com"), "{log}");
}

/// The build image is pulled before every build, as image apps': a tag replaced on the host (by a
/// Compose project, say) is not what runs. A local copy only stands in when the pull fails.
#[tokio::test(flavor = "multi_thread")]
async fn build_image_is_pulled_every_time() {
    let (fake, docker) = fake().await;
    // The fake fails every pull of a reference containing "fail".
    fake.add_image("local/fail:1");
    let e = setup(docker, commands(), None, &[("package.json", "{}")]).await;

    // The default image is pulled even though it is there.
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert!(got.finished() && got.error.is_empty(), "{log}");
    assert!(log.contains("▶ Pulling image oven/bun:1…\n"), "{log}");
    let pulls = fake.requests_to("/images/create");
    assert_eq!(pulls.len(), 1);
    assert!(pulls[0].query.starts_with("fromImage=oven/bun:1"), "{}", pulls[0].query);

    // A failed pull with a local copy: a warning, and the build goes on with it.
    let local = SiteGit { build_image: "local/fail:1".into(), ..e.site.git.clone() };
    e.st.update_site_git(e.site.id, &local).await.unwrap();
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert!(got.error.is_empty(), "{log}");
    assert!(log.contains("⚠ could not pull it (") && log.contains("): the local copy is used\n"), "{log}");
    assert_eq!(created(&fake, &format!("dockfly-build-{id}"))["Image"], "local/fail:1");

    // With no local copy the build fails, as before.
    let missing = SiteGit { build_image: "remote/fail:1".into(), ..e.site.git.clone() };
    e.st.update_site_git(e.site.id, &missing).await.unwrap();
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert_eq!(got.status, "failed", "{log}");
    assert!(got.error.starts_with("pulling image remote/fail:1"), "{}", got.error);
    assert!(!log.contains("the local copy is used"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn build_containers_get_no_socket() {
    let (fake, docker) = fake().await;
    let e = setup(docker, commands(), None, &[("package.json", "{}")]).await;
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert!(log.contains("▶ Dependency cache created: the next builds will be faster\n"), "{log}");
    assert!(got.finished());

    let creates = fake.requests_to("/containers/create");
    assert_eq!(creates.len(), 2, "the cache helper and the build");
    for c in &creates {
        let host = &c.json()["HostConfig"];
        assert!(host.get("Binds").is_none(), "{host}");
        for m in host["Mounts"].as_array().into_iter().flatten() {
            assert_eq!(m["Type"], "volume", "{m}");
            assert!(!m["Source"].as_str().unwrap().starts_with('/'), "{m}");
        }
    }
    let helpers = cache_helpers(&fake);
    assert_eq!(helpers.len(), 1);
    let helper = &helpers[0];
    assert_eq!(helper["User"], "0:0");
    assert_eq!(helper["Cmd"], json!(["chown", "1000:1000", "/cache"]));
    assert_eq!(helper["Image"], IMAGE);
    let host = &helper["HostConfig"];
    assert!(host.get("CapDrop").is_none(), "{host}"); // KeepCaps: chown needs CAP_CHOWN
    assert_eq!(host["Memory"], json!(64i64 << 20));
    assert_eq!(host["NanoCpus"], json!(500_000_000i64));
    assert_eq!(host["PidsLimit"], json!(16));
    assert_eq!(host["Mounts"], json!([{"Type": "volume", "Source": cache_volume(e.site.id), "Target": "/cache"}]));
    // Both containers are gone, and the cache stays.
    assert!(fake.containers().is_empty(), "{:?}", fake.containers());
    assert!(fake.volume_exists(&cache_volume(e.site.id)));

    // The next build reuses the cache without a helper.
    let second = e.enqueue().await;
    let (_, log) = e.wait(second).await;
    assert!(!log.contains("Dependency cache"), "{log}");
    assert_eq!(cache_helpers(&fake).len(), 1);

    e.mgr.clear_cache(e.site.id).await.unwrap();
    assert!(!fake.volume_exists(&cache_volume(e.site.id)));
}

#[tokio::test(flavor = "multi_thread")]
async fn build_returns_after_cancel() {
    let (fake, docker) = fake().await;
    fake.stall("/wait");
    let e = setup(docker.clone(), commands(), None, &[("package.json", "{}")]).await;
    // An existing cache: no helper, whose wait would stall too.
    docker.create_volume(&cache_volume(e.site.id), Default::default()).await.unwrap();
    let id = e.enqueue().await;
    let name = format!("dockfly-build-{id}");
    eventually("the build's wait", || async { (!fake.requests_to("/wait").is_empty()).then_some(()) }).await;
    assert!(fake.is_running(&name));
    let deletes = |fake: &FakeDocker| fake.requests().into_iter().filter(|r| r.method == "DELETE" && r.path.starts_with("/containers/")).count();
    let before = deletes(&fake);

    let start = Instant::now();
    e.mgr.cancel(id).await.unwrap();
    let (got, log) = e.wait(id).await;
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    assert_eq!((got.status.as_str(), got.error.as_str()), ("canceled", "canceled"), "{log}");
    // The removal was sent in a task of its own, after the cancel dropped the wait.
    assert!(deletes(&fake) > before);
    let removal = fake.requests().into_iter().rfind(|r| r.method == "DELETE" && r.path.starts_with("/containers/")).unwrap();
    assert!(removal.query.contains("force=true") && removal.query.contains("v=true"), "{}", removal.query);
    assert!(!fake.containers().contains(&name));
}

/// A cancel reaches the build while it fetches the output.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_while_copying_the_output() {
    let (fake, docker) = fake().await;
    // The log stays open after the build ends, so the build waits there, after its `wait`.
    fake.hold_streams();
    let e = setup(docker.clone(), commands(), None, &[("package.json", "{}")]).await;
    docker.create_volume(&cache_volume(e.site.id), Default::default()).await.unwrap();
    let id = e.enqueue().await;
    eventually("the build's wait", || async { (!fake.requests_to("/wait").is_empty()).then_some(()) }).await;
    // Then the output download never answers.
    fake.stall("/archive");
    fake.release_streams();
    eventually("the output download", || async {
        fake.requests_to("/archive").iter().any(|r| r.method == "GET").then_some(())
    })
    .await;

    let start = Instant::now();
    e.mgr.cancel(id).await.unwrap();
    let (got, log) = e.wait(id).await;
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    assert_eq!((got.status.as_str(), got.error.as_str()), ("canceled", "canceled"), "{log}");
    assert!(!fake.containers().contains(&format!("dockfly-build-{id}")));
    // The staging folder was deleted.
    let site_dir = e.pages.site_dir(e.site.id);
    let left: Vec<_> = std::fs::read_dir(&site_dir).into_iter().flatten().flatten().collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_failure_is_not_fatal() {
    let (fake, docker) = fake().await;
    // The chown helper exits 1 (and so does the build).
    fake.set_exit_code(1);
    let e = setup(docker, commands(), None, &[("package.json", "{}")]).await;
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert!(log.contains("▶ No dependency cache (could not prepare the volume: chown exited with code 1)\n"), "{log}");
    // The build went on without a cache.
    assert!(log.contains("▶ Downloading the code…\n") && log.contains("▶ Running the build in oven/bun:1\n"), "{log}");
    assert_eq!((got.status.as_str(), got.error.as_str()), ("failed", "the build exited with code 1"));
    assert!(!fake.volume_exists(&cache_volume(e.site.id)));
    let body = created(&fake, &format!("dockfly-build-{id}"));
    assert!(body["HostConfig"].get("Mounts").is_none(), "{body}");
    assert!(!body["Env"].as_array().unwrap().iter().any(|v| v.as_str().unwrap().starts_with("XDG_CACHE_HOME=")));
    assert!(fake.containers().is_empty(), "{:?}", fake.containers());
}

#[test]
fn script_matches_go() {
    assert_eq!(
        script("bun install", "echo 'hi' && bun run build"),
        concat!(
            "set -e\n",
            r"printf '\n$ %s\n' 'bun install'",
            "\nbun install\n",
            r"printf '\n$ %s\n' 'echo '\''hi'\'' && bun run build'",
            "\necho 'hi' && bun run build\n",
        )
    );
    // An empty step is skipped; `set -e` always comes first.
    assert_eq!(script("  ", "make"), concat!("set -e\n", r"printf '\n$ %s\n' 'make'", "\nmake\n"));
    assert_eq!(script("", ""), "set -e\n");
}

// Against a real Docker, as Go's builder tests.

fn real_docker() -> Option<Docker> {
    if std::env::var("DOCKFLY_DOCKER_TESTS").is_ok_and(|v| v == "1") {
        return Some(Docker::connect("/var/run/docker.sock").expect("Docker"));
    }
    None
}

async fn assert_no_build_containers(docker: &Docker) {
    let ids = docker.containers_with_label(LABEL_BUILD).await.unwrap();
    for id in &ids {
        let _ = docker.remove_container(id).await;
    }
    assert!(ids.is_empty(), "{} build containers were left behind", ids.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn build_with_bun() {
    let Some(docker) = real_docker() else { return };
    let pkg = r#"{"name":"web","scripts":{"build":"mkdir -p dist && cp index.html dist/ && echo \"$API_URL\" > dist/env.txt && id -u > dist/uid.txt"}}"#;
    let git = SiteGit { root_dir: "app".into(), build_image: IMAGE.into(), ..commands() };
    let e = setup(docker.clone(), git, Some(br#"{"API_URL":"https://api.example.com"}"#), &[("app/package.json", pkg), ("app/index.html", "<h1>from bun</h1>")]).await;
    let id = e.enqueue().await;
    let (got, log) = e.wait(id).await;
    assert_eq!(got.status, "success", "{} {log}", got.error);
    assert_eq!(e.file(&got, "index.html"), "<h1>from bun</h1>");
    assert_eq!(e.file(&got, "env.txt"), "https://api.example.com", "the encrypted environment variables must reach the build");
    assert_eq!(e.file(&got, "uid.txt"), "1000", "the build must run unprivileged");
    for want in ["$ bun install", "$ bun run build", "✔ Published"] {
        assert!(log.contains(want), "the log must contain {want:?}:\n{log}");
    }
    assert!(!log.contains("ghp_test"), "the token must not appear in the log");
    let dep = e.st.get_deployment(e.site.id, got.deployment_id.unwrap()).await.unwrap().unwrap();
    assert_eq!((dep.source.as_str(), dep.commit_sha.as_str(), dep.branch.as_str()), ("github", "abc123def", "main"));
    assert_no_build_containers(&docker).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_failures() {
    let Some(docker) = real_docker() else { return };
    let cases = [
        ("echo 'something failed' >&2; exit 3", "the build exited with code 3", "something failed"),
        ("echo ok", "output folder \"dist\" not found", "ok"),
    ];
    for (build, want_err, want_log) in cases {
        let git = SiteGit { build_command: build.into(), output_dir: "dist".into(), build_image: IMAGE.into(), ..Default::default() };
        let e = setup(docker.clone(), git, None, &[("package.json", r#"{"name":"x"}"#)]).await;
        let id = e.enqueue().await;
        let (got, log) = e.wait(id).await;
        assert_eq!(got.status, "failed", "{build}: {log}");
        assert!(got.error.contains(want_err), "{build}: {}\n{log}", got.error);
        assert!(log.contains(want_log), "the command output (stderr included) must be in the log:\n{log}");
        assert!(e.st.list_deployments(e.site.id).await.unwrap().is_empty(), "a failed build must not publish anything");
    }
    assert_no_build_containers(&docker).await;
}

/// The exact text of a missing output folder (the fake cannot answer an archive with a 404).
#[tokio::test(flavor = "multi_thread")]
async fn output_folder_missing() {
    let Some(docker) = real_docker() else { return };
    let git = SiteGit { build_command: "echo ok".into(), output_dir: "dist".into(), build_image: IMAGE.into(), ..Default::default() };
    let e = setup(docker.clone(), git, None, &[("package.json", "{}")]).await;
    let id = e.enqueue().await;
    let (got, _) = e.wait(id).await;
    assert_eq!(got.error, "output folder \"dist\" not found: check the site's output directory");
    assert_no_build_containers(&docker).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_running_build() {
    let Some(docker) = real_docker() else { return };
    let git = SiteGit { build_command: "echo starting; sleep 120".into(), output_dir: "dist".into(), build_image: IMAGE.into(), ..Default::default() };
    let e = setup(docker.clone(), git, None, &[("package.json", "{}")]).await;
    let id = e.enqueue().await;
    // Until the container is actually running the command.
    eventually("the command", || async { e.log(id).contains("starting").then_some(()) }).await;
    let start = Instant::now();
    e.mgr.cancel(id).await.unwrap();
    let (got, _) = e.wait(id).await;
    assert_eq!(got.status, "canceled", "{}", got.error);
    assert!(start.elapsed() < Duration::from_secs(20), "canceling must stop the container right away, it took {:?}", start.elapsed());
    assert_no_build_containers(&docker).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_cache_is_reused() {
    let Some(docker) = real_docker() else { return };
    let pkg = r#"{"name":"web","dependencies":{"vite":"7.1.0"},"scripts":{"build":"mkdir -p dist && echo ok > dist/index.html"}}"#;
    let e = setup(docker.clone(), SiteGit { build_image: IMAGE.into(), ..commands() }, None, &[("package.json", pkg)]).await;
    e.build.clear_cache(e.site.id).await.unwrap(); // in case one was left from another run
    let mut logs = Vec::new();
    for i in 1..=2 {
        let id = e.enqueue().await;
        let (got, log) = e.wait(id).await;
        assert_eq!(got.status, "success", "build {i}: {} {log}", got.error);
        logs.push(log);
    }
    assert!(logs[0].contains("Dependency cache created"), "the first build must create the cache:\n{}", logs[0]);
    assert!(!logs[1].contains("Dependency cache"), "the second build must reuse the cache:\n{}", logs[1]);
    assert!(docker.volume_exists(&cache_volume(e.site.id)).await.unwrap(), "the cache volume must exist after the build");
    e.mgr.clear_cache(e.site.id).await.unwrap();
    assert!(!docker.volume_exists(&cache_volume(e.site.id)).await.unwrap(), "clear_cache must delete the volume");
    assert_no_build_containers(&docker).await;
}
