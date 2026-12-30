# Rust port, phase 4: apps on Docker — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Rust binary runs apps on the local Docker: from an image, from a repository's Dockerfile and from a `docker-compose.yml`, with zero-downtime deploys, rollback, health checks, logs, stats, a command console, scheduled jobs and database backups. Site builds run in containers behind the egress proxy. A Go data directory with apps keeps working, and the containers Go started keep serving.

**Architecture:** `docker` wraps bollard with the Go client's method set and error texts. `apps::Manager` runs the deploy queue (Go's `internal/apps`), `build_container` implements phase 3's `ContainerBuild` seam, `egress` is the build proxy (also the `dockfly egress` subcommand), `dockerproxy` is the least-privilege Docker API proxy that Compose's helper talks to, `dbbackup` takes dumps inside the database containers. Apps enter routing through the existing `Snapshot.apps`; the Pingora proxy already routes them by container name.

**Tech Stack:** phase 3's stack plus bollard (Docker API) and serde_yaml; hyper and http-body-util become direct dependencies.

**Spec:** `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md` (phase 4, "Carried from phase 3" and "Carried from phase 2"). Behavior: `internal/docker` (without `recreate.go`), `internal/apps`, `internal/egress`, `internal/dockerproxy`, `internal/dbbackup`, `internal/probe`, the Docker half of `internal/builder` (`buildInContainer`, `cache.go`, `source.go`), `internal/objstore` (`Store` and `Local` only), `internal/api/{apps,app_jobs,docker,db_backups}.go`, the app parts of `internal/api/{webhooks,oauth,domains,certs,streams,proxy_hosts,server}.go`, `internal/store/{apps,app_jobs,db_backups}.go`, the Docker parts of `cmd/dockfly/main.go` (`ensureNetwork`, `startComposeProxy`, `buildConfig`, the `egress` subcommand), and their tests.

## Global Constraints

- **Nobody compiles or runs anything until every phase is written** (user rule, 2026-12-21). No `cargo`, no `rs/dev.sh`, no `docker build`, no Go capture runs. Implementers write code and tests by reading; reviewers only read. Each task names its tests with exact assertions; there are no "run it and see it fail/pass" steps. The roadmap's "Final verification" builds, tests and fixes everything at the end.
- Because nothing compiles, an API is never guessed: every bollard, hyper and serde_yaml call is checked against the crate source already in `~/.cargo/registry/src/*/` (bollard 0.22.0 and bollard-stubs 1.57.0-rc.29.10.0 are there). Each task's self-review lists the signatures it checked.
- `Cargo.lock` is not edited by hand. Task 1 edits `Cargo.toml`; the lockfile is updated by the first build of the final verification (every new crate is already in the local registry).
- The Go code is the spec. Error codes, statuses and JSON shapes stay the same as Go; copy messages and log lines verbatim (the panel shows deploy logs as they are, and tests look for `\n✔ ` and `\n✘ `). Phases 1–3's known differences still apply.
- Code, comments, docs and commits are in English. Commits have no co-author trailer and never use `git add -A`; stage files by name.
- Parallel implementers work in worktrees; at most two tasks run at once. Task 1 declares every module, `AppState` field, config field and route mount, so later tasks never edit `rs/src/lib.rs`, `rs/src/api/mod.rs`, `rs/src/config.rs` or `rs/Cargo.toml`. A task edits only the files its "Files" list names.
- Tests never need a real Docker by default. They use `common::fake_docker` (Task 1). Tests against a real Docker are gated like Go's: they return early unless `DOCKFLY_DOCKER_TESTS=1`, and run only in the final verification.
- Implementers do not edit `THIRD_PARTY_NOTICES`.
- TLS stays rustls with ring; no openssl, no aws-lc. bollard is used with `default-features = false`.
- Every time column uses `GoTime`. JSON text columns hold Go's compact `json.Marshal` output; `null` reads as an empty list. Floats in JSON (`cpus`, `cpu_percent`) serialize like Go: an integral value has no `.0`.
- Secrets (app env, webhook secrets, dumps) never appear in a response, a log line or a deploy log. The exceptions are Go's: `GET /apps/{id}/env` returns the env, and the backup download returns the dump. `Debug` is not derived on types holding an opened env.
- Every long Docker call (pull, build, wait, logs, exec, compose) is raced against the job's `CancellationToken`. Cleanup that must happen after a cancel (remove a container, restart the previous version, remove a helper network) runs in a spawned task with its own timeout, as Go uses `context.Background()`.
- Blocking work (tar repacking, gzip, temp files) runs in `spawn_blocking` or through `SyncIoBridge`, as in phase 3.
- Out of scope: S3 storage and `/backup-storage` (phase 5), notifications (phase 5), `sysinfo` and the resource monitors (phase 5), remote servers, agents, self-update and MCP (phase 6).

### On-disk layout (unchanged from Go)

| Path under `<data>` | Content |
|---|---|
| `builds/app-<deploymentID>.log` | Deploy log, capped at 5 MiB (`CappedWriter`), pruned with the build logs after 30 days. |
| `tmp/dbbackup-<random>.gz` | A dump being written: directory 0700, file 0600, deleted when the backup ends, success or not. |
| `db-backups/<app>/<app>-<YYYYMMDD-HHMMSS>-<id>.{sql,rdb}.gz` | Local backup storage (`objstore::Local`), directory 0700. |

Docker objects keep Go's names, so a Go install's containers are adopted as they are: `dockfly-app-<name>-<deploymentID>` (labels `dockfly.app`, `dockfly.app.deployment`), volumes `dockfly-app-<name>-<volume>`, images `dockfly/<name>:<deploymentID>`, build containers `dockfly-build-<buildID>` (label `dockfly.build`), cache volumes `dockfly-build-cache-<siteID>`, networks `dockfly` (`DOCKFLY_NETWORK`), `dockfly-build` (internal) and `dockfly-egress`, container `dockfly-egress`, Compose projects `dockfly-<name>`, helpers `dockfly-compose-<name>-<nanos>` (label `dockfly.app.helper`).

## Decisions

- **Docker client: bollard 0.22, wrapped.** It is in the roadmap, Apache-2.0, async on hyper 1 (already in the tree), talks to the unix socket and to `tcp://` with `default-features = false, features = ["pipe", "http"]` (no TLS, no openssl), decodes the multiplexed log frames itself (no Go `Demux` to port), attaches stdin to an exec over the upgraded connection, and has `connect_with_custom_transport`, which phase 6 needs to reach a remote Docker through an agent's tunnel. A hand-written client like Go's would be ~1,000 lines of HTTP framing, hijacking and stream parsing to review; Go avoided the official SDK for its dependency weight, which bollard does not have (bollard-stubs is generated models, linked only where used). `rs/src/docker/` wraps it in Go's method set (`image_exists`, `pull_image`, `create_container`…), so callers read like Go and phase 6 swaps the transport in one place.
- **Two bollard handles per Docker:** bollard's timeout covers the response head only. `short` (15 s, Go's `http.Client` timeout) for quick calls; `long` (1 h) for `stop`, `restart`, `wait`, `pull`, `build`, `logs`, archives and exec, whose real limit is the job's cancel token, as Go's `stream` client.
- **Docker errors keep Go's text.** `docker::Error::Api { status, message }` displays `docker: {status} {message}` (that text reaches deploy logs and `detail`); other bollard errors display their own text (a known difference). `is_not_found()` is `status == 404`. `remove_container`, `remove_volume`, `remove_image` treat 404 as success; `create_network` and `create_internal_network` return a 409 as an error, as Go (`compose.go` refuses it; egress tolerates it itself); `connect_network` treats 403 "already exists" as success, as Go.
- **Dockfly's own container** is found as Go does: the hostname (read from `/proc/sys/kernel/hostname`) is the container's short ID. `self_info()` returns `None` outside Docker.
- **`dockerproxy` moves from phase 6 to phase 4.** Only Compose uses it, and without it a Compose app gets the host's Docker socket. Go's JSON decoding is case-insensitive and Docker's daemon (Go) decodes the same way, so the Rust policy cannot use case-sensitive serde structs: create, exec, volume and network bodies are parsed as `serde_json::Value`, keys are looked up ASCII-case-insensitively, and a body is refused when an object has two keys equal under that folding or any key that is not ASCII (Go also folds `ſ`→`s` and `K`→`k`; refusing non-ASCII keys closes that). The path check, allowlists, `sensitive` list, masked-path defaults and messages are Go's.
- **Compose override as JSON.** `.dockfly.override.yml` is written with `serde_json` (JSON is YAML; Compose reads it). `relative_binds` parses the user's file with `serde_yaml` (already in the lockfile through pingora).
- **One archive module, three functions.** `repack` (builds), `build_context` (Dockerfile apps) and `project_archive` (Compose) share a private iterator over the cleaned entries of a repository `.tar.gz` (drop the root folder, `path.Clean`, keep only regular files, directories and symlinks, 1 GiB total); each keeps its own Go rules (owner 1000 and folders first; root-dir filter; `project/` prefix, override skipped, compose file captured under 1 MiB).
- **Object storage: only `objstore::Store` and `Local` now.** Database backups need a store; S3 and its settings API are phase 5. With `backup_storage` set to `s3` (a Go install), `BackupStorage` fails with `S3 backup storage is not available yet` until phase 5. Nothing is released between phases.
- **Hooks never stop a queue.** Carried from phase 3: `Hooks::publish` and `status_url` make no network call (they only touch the database and `apply`), so the only unbounded hook is `on_finish`. The builder, the apps manager and the backups manager call their `on_finish`-style hooks in a spawned task and do not await it. Phase 5 then only bounds the notifiers themselves.
- **Remote servers wait for phase 6.** `apps::Manager::docker_for(app)` returns the local Docker for `server_id = None` and `None` otherwise. Creating an app with a `server_id` checks the row exists (`app_server_not_found`) and refuses Compose (`app_compose_remote`); such an app shows state `offline` and fails to deploy with Go's "Docker is not available" message.
- **App deployment logs reuse phase 3's log stream** (`api/builds.rs`), made generic over the log path and the status reader; the app variant ends when the status is final and the last 512 bytes of the log contain `\n✔ ` or `\n✘ ` (Go's `logDone`). Container logs (`/apps/{id}/logs`) hold back an incomplete UTF-8 tail as the build stream does; Go sends replacement characters (a known difference).
- **sysinfo moves to phase 5**: in phase 4 nothing reads it (its consumers are the resource monitors and the server stats of phase 6).

### Dependencies

Added to `Cargo.toml` in Task 1.

| Crate | Version | License | Reason |
|---|---|---|---|
| `bollard` | `0.22.0`, no default features, `pipe`, `http` | Apache-2.0 | Docker API. New. Pulls `bollard-stubs` `1.57.0-rc.29.10.0` (Apache-2.0, new) and `hyperlocal` `0.9.1` (MIT, new); its other dependencies (`hex`, `log`, `serde_urlencoded`, `thiserror`, `bytes`, `http-body-util`, `pin-project-lite`, `tokio-util`) are in the lockfile. |
| `serde_yaml` | `0.9.34` | MIT OR Apache-2.0 | Reads `docker-compose.yml` for the relative-bind warnings. In the lockfile through pingora (deprecated upstream; only used for that warning). |
| `hyper` | `1.13.1`, `server`, `client`, `http1` | MIT | The egress proxy and `dockerproxy` (CONNECT, upgrades, raw forwarding). In the lockfile. |
| `http-body-util` | `0.1.5` | MIT | Bodies for those two. In the lockfile. |

Feature changes: none. No crate is added for the cron parser (Go's 85 lines are ported), the probe (tokio `TcpStream` + reqwest), the case-insensitive JSON lookup or the float formatting.

## Security-sensitive parts

| Part | Threat | Pinned by |
|---|---|---|
| **Docker socket** | Anyone holding the Docker API is root on the host. Build containers, app containers and the egress container must never get it; the Compose helper gets only the proxy, which listens on that run's internal network IP and nowhere else. | Task 3 `build_containers_get_no_socket`; Task 5 `compose_helper_gets_the_proxy_not_the_socket`, `proxy_listens_only_on_the_run_network`. |
| **dockerproxy policy** | A `docker-compose.yml` escaping through `privileged`, `cap_add`, devices, host namespaces, a sensitive or Dockfly-data bind, a `local` volume with `device=/…`, another project's container/volume/network, a privileged exec, `prune`, `networkmode=host` builds, a non-canonical or encoded path, a differently-cased or duplicated JSON key, or an upgrade request that skips the check. | Task 5 `check_create` and `check_route` (Go's cases), `proxy_round_trip` (Go's `TestProxy`), `json_keys_are_read_like_docker`, `non_canonical_paths_are_refused`, `upgrades_are_checked_first`, `body_over_4_mib_is_refused`. |
| **Container exec and console** | Running a command in a container other than the app's current one (Dockfly's, another app's), a viewer running commands, or a command that never ends or floods memory. | Task 4 `exec_limits`; Task 7 `exec_runs_only_in_the_current_container`, `viewer_cannot_exec_or_read_env`. |
| **Egress filtering** | A build script reading cloud metadata, the host, the LAN or other containers through the proxy (by IP literal, a DNS name resolving inside, IPv4-mapped IPv6, NAT64/6to4), or straight out because Dockfly or a route sits on the build network. | Task 3 `public` (Go's `TestPublic`), `proxy_blocks_internal`, `proxy_forwards`, `dns_answers_are_checked_per_address`, `build_network_is_internal_and_dockfly_stays_out`, `egress_container_is_locked_down`. |
| **Secrets in env** | App or build env in an API response, the deploy or build log, `tracing` output, the database file in clear, or an error `detail`. | Task 2 `hidden_columns_stay_hidden`; Task 7 `app_env_is_sealed_and_never_returned`, `env_values_kept_verbatim`. |
| **Database dumps** | A dump readable by other users on the host, a dump file left behind, a download by a viewer, a restore half-applied because the browser closed, two restores at once, an object key escaping the backup folder. | Task 6 `dump_files_are_private_and_removed`, `local_store_contains_keys`, `restore_outlives_the_request`, `one_operation_per_database`; Task 7 `viewer_cannot_exec_or_read_env` (also downloads). |
| **Public app webhooks** | Telling which apps exist, triggering deploys with a forged or missing signature, image apps or apps with an empty secret accepting pushes. | Task 7 `unverifiable_app_webhooks_look_the_same`, `app_push_statuses`. |
| **Resource limits** | A build, helper or app exhausting memory, CPU, PIDs, disk (logs) or time; a huge `memory_mb` overflowing into a negative or zero limit. | Task 1 `container_bodies_match_go`, `memory_limit_saturates`; Task 3 `build_limits_reach_docker`; Task 4 `deploy_times_out_waiting_for_health`. |

## Review Focus

1. **The dockerproxy policy** is the only barrier between a repository's `docker-compose.yml` and root on the host. Read `check` against Go line by line, then the case-folding rule. Pinned in Task 5.
2. **Upgrading a Go install with running apps:** the current containers keep serving, routing points at them, stop/start/restart/logs/exec/stats work, the next deploy replaces them without downtime, a deployment left `running` becomes `failed` and its half-made container is removed, a stopped previous version is started again. Pinned in Task 4 (`recover_after_restart`) and Task 8 (`upgrade_routes_go_apps`).
3. **Cancel and timeout:** a deploy, a build or a compose run must end soon after cancel with its containers and helper networks removed, and the previous app version running. Pinned in Task 3 (`build_returns_after_cancel`), Task 4 (`cancel_restores_the_previous_version`) and Task 5 (`cancel_removes_the_helper_and_its_network`).
4. **Egress by DNS:** the check runs on every resolved address right before connecting; the proxy never connects by name. Pinned in Task 3.
5. **Secrets:** env, webhook secrets and dumps as in the table above.

## Parallelism

| Wave | Tasks | Notes |
|---|---|---|
| A | 1 ∥ 2 | 1: `Cargo.toml`, `lib.rs`, `config.rs`, `api/{mod,publish,git}.rs`, `docker/`, `tests/common/`. 2: `store/`, `api/{apply,proxy_hosts,certificates}.rs` (apps as data only). |
| B | 3 ∥ 4 | 3: `build_container.rs`, `egress.rs`, `builder.rs`, `main.rs`. 4: `apps/{mod,deploy,lifecycle,jobs,cron}.rs`, `probe.rs`. Both need 1 and 2. |
| C | 5 ∥ 6 | 5: `apps/compose.rs`, `dockerproxy.rs` (needs 4). 6: `dbbackup.rs`, `objstore.rs`, `api/db_backups.rs`. |
| D | 7 ∥ 8 | 7: `api/{apps,app_jobs,builds,webhooks,repo_hooks}.rs`. 8: `api/{docker,proxy_hosts,sites,streams,apply}.rs`, `main.rs` (after 3). Both need 4–6. |
| E | 9 | README, roadmap, final-verification list. |

Model tiers: cheap = none; standard = 2, 6, 9; most capable = 1, 3, 4, 5, 7, 8.

### Go tests and where they land

| Go tests | Task |
|---|---|
| docker: `TestContainerUsage` | 1 |
| apps: `TestBuildContext`, `TestRelativeBinds` (archive half) | 1 |
| builder: `TestBuildWithBun`, `TestBuildFailures`, `TestCancelRunningBuild`, `TestBuildCacheIsReused` (gated); egress: `TestPublic`, `TestProxyBlocksInternal`, `TestProxyForwards` | 3 |
| apps: `TestSplitCommand`, `TestSchedule`, `TestNoShell`; gated: `TestRollingDeployHasNoDowntime`, `TestVolumesSurviveAndRecreate`, `TestFailedDeployKeepsPreviousVersion`, `TestDeployFromDockerfile`, `TestStopStartRemove` | 4 |
| apps: `TestRelativeBinds`, `TestComposeApp` (gated); dockerproxy: `TestCheckCreate`, `TestCheckRoute`, `TestProxy` | 5 |
| dbbackup: `TestEngine`, `TestBackupAndRestore` (gated); objstore: `TestLocal`; api: the app half of `TestBackupStorageSettings` (engine, `can_restore`, policy 400/503) | 6 |
| api: `TestAppsAPI`, `TestAppVolumesNotShared`, `TestAppEnvValuesKeptVerbatim`, `TestAppAccessListAdminOnly`, the `/api/apps` assertion of `TestDeployerCannotLinkRepos`, `TestGitConnectionInUseByApp` through the API instead of SQL | 7 |
| **Phase 5:** api `TestBackupStorageSettings` (storage half), `TestResourceWatch`; objstore `TestSigV4AWSExample`, `TestObjectURL`, `TestS3Errors`; sysinfo `TestCPUPercent`, `TestMeminfo`. **Phase 6:** api `servers_test` (remote apps), `mcp_test` (app tools). | — |

### Carried items and where they land

| Item | From | Task |
|---|---|---|
| A `ContainerBuild` implementation in `BuilderConfig` (repack, script, cache volume, egress, `DOCKFLY_BUILD_MEMORY_MB`/`_CPUS`/`_EGRESS`) | 3 | 1 (config), 3 |
| `ContainerBuild::build` returns by itself after a cancel or timeout | 3 | 3 |
| The free-disk check looks only at `/data` | 3 | Kept as Go's `shortcut:`; README note in 9 |
| The four Docker builder tests and the egress proxy tests | 3 | 3 |
| App domains in `check_domains` | 2, 3 | 2 |
| Apps in the routing snapshot, `/certificates` and access-list usage | 2 | 2 |
| App pushes from the GitHub App webhook and `/hooks/{provider}/apps/{id}` | 3 | 7 |
| The full apps model behind `app_names_using_connections` | 3 | 2 |
| The `/api/apps` assertion of `TestDeployerCannotLinkRepos` | 3 | 7 |
| `Hooks` without a time limit stop the queue | 3 (4/5) | 3 (builder), 4 and 6 (same rule); notifiers themselves: phase 5 |
| Docker reachability for `docker` targets, `/docker/containers`, stream `published`, `docker_available` | 2 | 8 |

---

### Task 1: Skeleton and the Docker client

**Files:**
- Create: `rs/src/docker/{mod,client,containers,apps,exec,archive}.rs`, empty-bodied `rs/src/{apps/mod,apps/deploy,apps/lifecycle,apps/jobs,apps/cron,apps/compose,build_container,egress,dockerproxy,dbbackup,objstore,probe}.rs`, `rs/src/api/{apps,app_jobs,db_backups,docker}.rs`, `rs/tests/common/fake_docker.rs`, `rs/tests/docker_client.rs`
- Modify: `rs/Cargo.toml`, `rs/src/lib.rs`, `rs/src/config.rs`, `rs/src/api/{mod,publish,git}.rs`, `rs/tests/common/mod.rs`
- Test: units in `config.rs`, `docker/{containers,apps,archive}.rs`; `rs/tests/docker_client.rs`

**Interfaces:**
- Produces `Config` fields, parsed as in Go's `main.go`: `docker_socket: String` (`DOCKFLY_DOCKER_SOCKET`, `/var/run/docker.sock`), `docker_network: String` (`DOCKFLY_NETWORK`, `dockfly`), `build_memory_mb: i64` (`DOCKFLY_BUILD_MEMORY_MB`, 2048), `build_cpus: f64` (`DOCKFLY_BUILD_CPUS`, 2), `build_egress_open: bool` (`DOCKFLY_BUILD_EGRESS == "open"`), `compose_proxy: bool` (`DOCKFLY_COMPOSE_PROXY != "0"`), `host_docker_socket: String` (`DOCKFLY_HOST_DOCKER_SOCKET`, `/var/run/docker.sock`). The two build numbers accept floats and fail with `<KEY> must be a positive number`.
- Produces `docker::Docker` (cheap `Clone`): `connect(socket: &str) -> Result<Docker, Error>` (`tcp://` → HTTP, else unix); `available()`; `self_info() -> Option<SelfInfo { image, ips: BTreeMap<String, String>, mounts: Vec<String> }>`; `self_networks()`; `self_published_ports() -> Option<HashSet<String>>`; `list_containers() -> Vec<Container>` (Go's JSON: `id` 12 chars, `name`, `image`, `state`, `status`, `networks` sorted, `ports` TCP sorted, `self`; sorted by name); networks: `ensure_self_network`, `create_network`, `create_internal_network(name, labels)`, `connect_network`, `disconnect_network`, `remove_network`, `networks_with_label`, `container_ip(container, network)`; images: `image_exists`, `pull_image(ref, log: &mut (dyn Write + Send))` (Go's summary lines, `{"error"}` mid-stream is an error), `build_image(tag, dockerfile, context: impl Stream<Item = io::Result<Bytes>>, log)`, `remove_image`; containers: `create_container(&ContainerSpec) -> String`, `create_app_container(&AppSpec) -> String`, `start_container`, `stop_container(id, Duration)`, `restart_container(id, Duration)`, `remove_container`, `keep_running`, `inspect_container -> ContainerInfo`, `wait(id) -> i64`, `logs(id) -> impl Stream<Item = Result<Bytes>>` (follow, stdout+stderr merged), `follow_logs(id, tail: usize)`, `put_archive(id, dir, body)`, `get_archive(id, path) -> impl Stream`, `containers_with_label`, `volume_exists`, `create_volume(name, labels)`, `remove_volume`, `exec_stream(container, cmd: &[String], stdin: Option<impl AsyncRead>, stdout, stderr) -> Result<i64>`, `container_usage(id) -> ContainerUsage`, `dial() -> io::Result<Box<dyn AsyncReadWrite>>` (a raw connection for `dockerproxy`).
- Produces `docker::{ContainerSpec, AppSpec, ContainerInfo, ContainerUsage, Error, with_default_tag}` with Go's fields; `memory_bytes(mb: i64) -> i64` saturates instead of overflowing.
- Produces `docker::archive::{repack(gz: impl Read, w: impl Write, max: u64), build_context(gz, w, root_dir), project_archive(gz, w, root_dir, compose_file, override_yaml: &[u8]) -> Vec<u8> /* the compose file */}`, `MAX_CONTEXT_BYTES = 1 << 30`, `BUILD_UID = 1000`.
- Produces the skeleton types later tasks fill (bodies return an error or an empty value, never `todo!()`): `apps::{Manager, Config, Hooks, ExecResult, ErrNotDeployed, container_name, volume_name, split_command, compose_project, Schedule}`, `build_container::DockerBuild`, `egress::{public, Proxy, start, serve, NETWORK, PORT}`, `dockerproxy::Proxy`, `dbbackup::{Manager, engine, can_restore, Busy}`, `objstore::{Store, Local}`, `probe::ready`.
- `#[async_trait] trait apps::Hooks: Send + Sync { async fn apply(&self) -> anyhow::Result<()>; async fn on_finish(&self, deployment_id: i64); async fn on_job_failed(&self, app: &store::App, job: &store::AppJob, exit_code: i64); }`, implemented for `AppState` in `api/publish.rs` (`apply` calls `AppState::apply`; the other two are no-ops until phase 5).
- Produces `AppState` fields `docker: Option<docker::Docker>` (set when the socket exists or is `tcp://`, as Go), `apps: Arc<apps::Manager>`, `db_backups: Option<Arc<dbbackup::Manager>>` (`Some` only with Docker), `self_image: Option<String>`. `builds` gets `container: Some(DockerBuild)` when Docker is present.
- Produces in `api/mod.rs`: `authed` merges `apps::routes()`, `app_jobs::routes()`, `db_backups::routes()`, `docker::routes()` (the latter replaces `proxy_hosts::containers`). In `api/git.rs`, `IMAGE`, `ENV_NAME` and `rel_dir` become `pub(super)`.
- Produces for tests `common::fake_docker::{FakeDocker, start() -> FakeDocker}`: an axum server on a unix socket in a temp dir, answering `/_ping`, containers (create, start, stop, inspect, wait, logs in multiplexed frames, archive put/get, exec create/start with a 101 upgrade, stats), images, networks and volumes from an in-memory table, with `socket()`, `requests() -> Vec<Recorded { method, path, query, body }>`, `set_exit_code`, `stall(path_suffix)`, `set_exec_output(Vec<u8>)`, `set_self(SelfInfo)`. `TestApp` gets `start_with_docker(&FakeDocker)`.

- [ ] **Step 1: Tests.**
  - `docker_settings` (config unit): defaults as above; `0`, `-1`, `x` refused for both build numbers with the message; `1.5` CPUs accepted.
  - `container_usage` ports `TestContainerUsage` (cgroup v1 and v2 cache subtraction, 0 % when the samples go backwards).
  - `with_default_tag`: `nginx` → `nginx:latest`, `ghcr.io:5000/a/b` → `…/b:latest`, `a:1`, `a@sha256:…` unchanged.
  - `container_bodies_match_go`: the JSON sent to `/containers/create` for a build spec has `HostConfig.Memory == MemorySwap == mb << 20`, `NanoCpus == cpus * 1e9` truncated, `PidsLimit`, `SecurityOpt == ["no-new-privileges"]`, `Init: true`, `CapDrop == ["ALL"]` unless `keep_caps`, `Tty: false`; an app spec has `RestartPolicy.Name == "no"`, `LogConfig` json-file `max-size 10m`, `max-file 3`, no `Memory` key when 0, volumes as `Mounts` of `Type: "volume"`, aliases under `NetworkingConfig.EndpointsConfig.<network>`; never a `Binds` key unless the spec has binds.
  - `memory_limit_saturates`: `memory_bytes(i64::MAX)` is `i64::MAX`, not negative.
  - `errors_keep_go_text`: a 404 with `{"message":"No such container: x"}` displays `docker: 404 No such container: x` and `is_not_found()`; removing a missing container or volume is `Ok`.
  - `pull_summary`: per-layer progress lines are dropped, `Pull complete` and `Digest` kept, an `{"error":"…"}` line fails with that text.
  - `exec_with_stdin` (fake): stdin bytes arrive, stdout and stderr go to their writers, the exit code comes from the exec inspect.
  - `available_without_socket`: a path that does not exist → `false` without a request.
  - `build_context` ports `TestBuildContext`; `repack_owns_and_orders`: every entry under `workspace/`, owner 1000:1000, each folder emitted before its contents and once, hardlinks/devices/pax globals dropped, 1 GiB + 1 byte fails with `the repository is larger than 1024 MiB`; `project_archive_skips_the_override` and captures the compose file only under 1 MiB.
  - `float_json_matches_go`: `1.0` → `1`, `0.5` → `0.5`, `2.25` → `2.25`.
- [ ] **Step 2: Implement.** Check each bollard call (`create_container`, `start_exec` with `StartExecResults::Attached`, `upload_to_container`, `download_from_container`, `build_image` body type, `logs` `LogOutput`, `stats` with `stream: false, one_shot: false`) against the bollard 0.22.0 source. `ContainersWithLabel` and `NetworksWithLabel` send Go's `filters` JSON. The archive functions are pure `Read`/`Write` code with the `tar` crate; `build_context` and `project_archive` keep symlinks (they land inside the container, extracted by Docker).
- [ ] **Step 3: Self-review** by reading: every signature above exists with these names; no module edits a file outside this list; the bollard signatures checked are listed in the commit body.
- [ ] **Step 4:** Commit: `Rust port: Docker client and skeleton for apps`.

---

### Task 2: Store for apps, jobs and backups; apps as routing data

**Files:**
- Create: `rs/src/store/{apps,app_jobs,db_backups}.rs`, `rs/src/store/entities/{app,app_deployment,app_job,db_backup,db_backup_policy}.rs`
- Modify: `rs/src/store/{mod,git}.rs`, `rs/src/store/entities/mod.rs`, `rs/src/api/{apply,proxy_hosts,certificates}.rs`
- Test: `rs/tests/store_apps.rs`, units in `apply.rs`

**Interfaces:**
- Produces `store::{App, AppVolume, AppDeployment, AppJob, DBBackup, DBBackupPolicy}` with Go's JSON names and order; `App.current: Option<AppDeployment>` (omitted when `None`), `env_enc` and `webhook_secret` never serialized; consts `APP_SOURCE_IMAGE|GIT|COMPOSE`, `DEPLOY_QUEUED|RUNNING|LIVE|REPLACED|FAILED|CANCELED`, `DB_BACKUP_RUNNING|SUCCESS|FAILED`, `TRIGGER_PUSH` reused from phase 3.
- Produces on `Store`, all `Result<_, DbErr>`: `list_apps` (with `current`, by id), `get_app(id) -> Option<App>`, `create_app(&mut App)` (unique name → `DbErr` the API maps to 409), `update_app(&App)` (never writes `created_at`, `current_deployment_id`, `stopped`, `webhook_id`, `webhook_secret`, `server_id`), `set_app_webhook(id, &str, &str)`, `set_app_stopped(id, bool)`, `delete_app(id)`, `server_exists(id) -> bool`; deployments `create_app_deployment`, `get_app_deployment(id) -> Option<_>`, `list_app_deployments(app, limit)` (newest first), `list_app_deployments_by_status`, `start_app_deployment(id) -> bool` (only from queued), `update_app_deployment(&AppDeployment)` (image, container, commit only), `finish_app_deployment(id, status, error) -> bool` (only from queued or running), `go_live(app, deployment) -> Result<(), GoLiveError>` (one transaction, Go's error text `the deployment was no longer running (was it canceled?)`), `supersede_queued_app(app, keep)` (`superseded by a more recent deployment`); jobs `list_app_jobs`, `enabled_app_jobs`, `get_app_job`, `create_app_job`, `update_app_job`, `delete_app_job`, `start_app_job(id, at)`, `finish_app_job(id, code, output)`; backups `get_db_backup_policy(app)` (default 24 h / 7 kept / disabled when missing), `save_db_backup_policy`, `enabled_db_backup_policies`, `create_db_backup`, `finish_db_backup`, `list_db_backups(app)` (newest first), `get_db_backup(app, id)`, `delete_db_backup(id)`, `last_db_backup(app)`, `fail_running_db_backups()`.
- `app_names_using_connections` keeps its signature and reads through `list_apps`.
- `AppState::snapshot` fills `apps` (`routing::App` from `store::App`, `current.container` from the current deployment); `check_domains` checks apps after sites, as Go (`OWNER_APP = "app"`); `/api/certificates` lists app domains with SSL, as Go's `certs.go`.

- [ ] **Step 1: Tests.**
  - `app_json_matches_go`: an app inserted with Go's raw column text (domains, volumes, times, `cpus` 0.5 and 1) serializes to Go's keys in Go's order; `current` absent when not deployed; `cpus: 1` with no `.0`.
  - `hidden_columns_stay_hidden`: no `env_enc`, `webhook_secret` key; a marker in `env_enc` is not in the JSON.
  - `go_reads_what_rust_wrote`: raw `domains`, `volumes` and time text written by Rust equals Go's format for the same input.
  - `update_keeps_state_columns`: `update_app` after `go_live` and `set_app_webhook` leaves `current_deployment_id`, `stopped`, webhook and `server_id` as they were.
  - `deployment_lifecycle`: a canceled deployment cannot start; `finish` on a finished one returns `false`; `go_live` marks the previous live one `replaced`, clears `error`, sets `stopped = false`, and fails with Go's text when the deployment was canceled meanwhile; `supersede_queued_app` keeps `keep` and the other apps' rows.
  - `backup_policy_default_and_prune_queries`; `fail_running_db_backups` marks only `running`.
  - `app_domains_conflict` (API, no Docker): a proxy host, a site and a redirect cannot take an app's domain (`domain_in_use`, `kind: "app"`), and an app cannot take theirs.
  - `apps_reach_routing_and_certificates`: a deployed app with SSL appears in the route table under `app-<id>` → `http://<container>:<port>` and in `/api/certificates`; a stopped one does not route but still counts for its access list (deleting the list → 409).
- [ ] **Step 2: Implement** following `internal/store/{apps,app_jobs,db_backups}.go`. `list_apps` is one `LEFT JOIN` on `current_deployment_id`. `last_exit_code` is `Option<i64>`.
- [ ] **Step 3: Self-review** by reading against Go's queries and the migrations in `internal/store/migrations/` (`_apps`, `_compose`, `_db_backups`, `_servers`, `_app_jobs`).
- [ ] **Step 4:** Commit: `Rust port: store for apps, jobs and database backups`.

---

### Task 3: Site builds in containers and the egress proxy

**Files:**
- Modify: `rs/src/build_container.rs`, `rs/src/egress.rs`, `rs/src/builder.rs` (only the `on_finish` call), `rs/src/main.rs` (only the `egress` subcommand)
- Test: `rs/tests/build_container.rs`, `rs/tests/egress.rs`, units in `egress.rs`

**Interfaces:**
- Consumes: `docker::{Docker, ContainerSpec, archive::repack}`, `builder::{ContainerBuild, ContainerJob}`, `pages::Staging::add_tar`.
- Produces `DockerBuild::new(docker: Docker, cfg: BuildLimits { memory_mb, cpus, network: Option<String>, egress_proxy: Option<String> })` implementing `ContainerBuild` (`recover` removes every container labelled `dockfly.build`; `clear_cache` removes `dockfly-build-cache-<id>`), `script(install, build) -> String`, `CACHE_ENV`.
- Produces `egress::{public(IpAddr) -> bool, dial(host_port: &str) -> Result<TcpStream, Denied>, serve(addr) -> Result<()>, start(&Docker, image: &str) -> Result<String>}` with Go's constants (`dockfly-build`, `3128`, `dockfly-egress`).
- `main.rs`: `dockfly egress` serves `:3128` before any config or database is read, and exits 1 on error, as Go.

- [ ] **Step 1: Tests.**
  - Gated (`DOCKFLY_DOCKER_TESTS=1`): port `build_with_bun`, `build_failures`, `cancel_running_build`, `build_cache_is_reused` from Go with their assertions.
  - `build_limits_reach_docker` (fake): the build container is `dockfly-build-<id>`, user `1000:1000`, working dir `/workspace/<root_dir>`, `Memory` 2048 MiB = `MemorySwap`, `NanoCpus` 2e9, `PidsLimit` 1024, `CapDrop ["ALL"]`, `no-new-privileges`, label `dockfly.build=<id>`, env in Go's order (`CI=true`, `HOME=/tmp`, `NO_COLOR=1`, `DOCKFLY_COMMIT_SHA`, `DOCKFLY_BRANCH`, the site env, the four proxy variables and empty `NO_PROXY`/`no_proxy` when egress is on, then `CACHE_ENV`).
  - `build_containers_get_no_socket` (fake): no create body of a build or cache container has `Binds`, and none mounts a path; the cache helper is `0:0` with `KeepCaps`, 64 MiB, 0.5 CPU, 16 PIDs and runs only `chown 1000:1000 /cache`.
  - `build_returns_after_cancel` (fake, `stall("/wait")`): cancel → `build` returns within 2 s, and a `DELETE /containers/<id>?force=1&v=1` was sent after it, even though the cancel dropped the main future.
  - `output_folder_missing`: `get_archive` 404 → `output folder "dist" not found: check the site's output directory`.
  - `cache_failure_is_not_fatal`: the chown container exits 1 → the volume is removed, the log has `▶ No dependency cache (could not prepare the volume: chown exited with code 1)` and the build goes on.
  - `script_matches_go`: quotes in commands (`'`), an empty install, and `set -e` first.
  - `public` ports `TestPublic` (every range of Go's `blocked`, IPv4-mapped forms, `100.64.0.1`, `64:ff9b::a00:1`, `2002::1`).
  - `proxy_blocks_internal` and `proxy_forwards` port Go's two against the real `serve` on `127.0.0.1:0`, with the allow function injectable in tests as Go's `allow`: CONNECT to `127.0.0.1`, `169.254.169.254`, `[::1]`, `[::ffff:10.0.0.1]` → 403 with `destination not allowed: builds can only connect to the internet`; absolute `http://` forwarded with the Host header; a relative URL → 400 with Go's text.
  - `dns_answers_are_checked_per_address`: `dial` with a resolver answer `[10.0.0.1, <public>]` connects to the public one; `[10.0.0.1]` alone is denied; the connection is opened to the checked `SocketAddr`, never to the name (read the code: no `TcpStream::connect(&str)`).
  - `build_network_is_internal_and_dockfly_stays_out` (fake): `start` creates `dockfly-build` with `Internal: true` (a 409 is fine) and `dockfly-egress`, connects only the egress container to `dockfly-build`, and never sends a connect for Dockfly's own container.
  - `egress_container_is_locked_down` (fake): image = Dockfly's, `Cmd ["egress"]`, user `65534:65534`, `ReadonlyRootfs`, `CapDrop ["ALL"]`, 256 MiB, 1 CPU, 256 PIDs, restart `unless-stopped`, healthcheck `NONE`; an existing `dockfly-egress` is removed first.
  - `hung_on_finish_does_not_stop_the_queue` (in `rs/tests/builder.rs`'s style, fake `Hooks` whose `on_finish` never returns): the next queued build still runs.
- [ ] **Step 2: Implement** `buildInContainer` and `ensureCache` in order, log lines included. Source path: tarball response stream → `SyncIoBridge` → `repack` in `spawn_blocking` writing to a channel → `put_archive` body; the blocking task is awaited before returning. Logs are read in a task joined after `wait`; on cancel the log stream is dropped first. Output: `get_archive` stream → `StreamReader` → `SyncIoBridge` → `staging.add_tar(.., "")` in `spawn_blocking`. The egress proxy is hyper `http1` with upgrades: CONNECT answers 200, then `copy_bidirectional` with half-close; absolute `http://` requests go through a hyper client connection on the `dial`ed stream. Timeouts as Go: 30 s connect, 30 s header read, 2 min response header, 1 min idle.
- [ ] **Step 3: Self-review** by reading: the free-disk check stays on `log_dir` with Go's `shortcut:` comment; `builder.rs` changes only the `on_finish` call, which becomes `tokio::spawn`.
- [ ] **Step 4:** Commit: `Rust port: container builds and the egress proxy`.

---

### Task 4: Apps manager: deploys, lifecycle, console and jobs

**Files:**
- Modify: `rs/src/apps/{mod,deploy,lifecycle,jobs,cron}.rs`, `rs/src/probe.rs`
- Test: `rs/tests/apps.rs`, units in `apps/cron.rs`, `apps/jobs.rs`, `apps/lifecycle.rs`, `probe.rs`

**Interfaces:**
- Consumes: `docker::*`, `store::*` (Task 2), `gitauth::Providers`, `apps::Hooks`, `builder::CappedWriter`, `apps::compose::{deploy_compose, remove_compose}` (Task 5; called, not written here).
- Produces `Manager::{new(Config), run(self: Arc<Self>, hooks: Arc<dyn Hooks>), run_jobs(self: Arc<Self>), enqueue(app_id, trigger, Commit, image: &str) -> anyhow::Result<AppDeployment>, cancel(deployment_id) -> anyhow::Result<()>, log_path(id) -> PathBuf, docker_for(&App) -> Option<Docker>, stop(&App), start(&App), restart(&App), remove(&App, remove_data: bool), exec(&App, command, timeout, max_output) -> Result<ExecResult, ExecError>, run_job(AppJob)}`, `Config { store, docker: Option<Docker>, secrets, providers, log_dir, network, compose_proxy: Option<Arc<dockerproxy::Proxy>>, self_container: String, host_docker_socket }`, `ExecError::{NotDeployed, Timeout(ExecResult), Docker(String)}`, `env(&SecretBox, &App) -> BTreeMap<String, String>`.
- Produces `cron::Schedule::{parse(&str) -> Result<Schedule, String>, matches(DateTime<Utc>) -> bool}` and `probe::ready(hostport, path) -> bool`.

- [ ] **Step 1: Tests.**
  - Port `TestSplitCommand`, `TestSchedule` (every error text), `TestNoShell`.
  - Gated: port Go's five Docker tests with their assertions (no downtime counted by polling the old and new container during the switch; volumes survive and the old container is stopped first; a failed deploy keeps the previous version live; Dockerfile build; stop/start/remove with and without data).
  - `deploy_steps_match_go` (fake): image app → pull, `▶ Pulling …`, create `dockfly-app-<name>-<id>` with labels, alias `<name>` on `DOCKFLY_NETWORK`, start, ready, `keep_running` sets `unless-stopped`, `go_live`, `hooks.apply`, the old container stopped and removed after 3 s (no wait with volumes), last line `✔ Deployed in …`; images built by git apps beyond the 5 newest and not live are removed.
  - `recreate_stops_first_and_restores` (fake): with volumes the old container is stopped before create; a failed start restarts it and logs `▶ Starting the previous version back up`.
  - `health_rules` (fake inspect sequence): a container that exits → `the container exited with code 3`, with `(out of memory: raise the memory limit)` when `OOMKilled`; a changed `StartedAt` counts as a crash; `Health: unhealthy` → Go's text; no port → ready after 5 s running.
  - `deploy_times_out_waiting_for_health` (paused clock): `it was not ready within 2m0s (check: port 3000 accepts connections)`, container removed, previous version untouched.
  - `cancel_restores_the_previous_version` (fake, `stall` on pull): cancel → status `canceled`, `✘ canceled`, the half-made container removed, the stopped old one started.
  - `recover_after_restart` (fake): a `running` row → `failed` `interrupted by a Dockfly restart`, its container removed, the current one started; `queued` rows run.
  - `enqueue_rules`: no Docker → `Docker is not available: mount /var/run/docker.sock` and no row; a newer enqueue supersedes the queued one; the 257th → `the deployment queue is full` and the row is `failed`.
  - `exec_limits` (fake): `sh -c <command>` in the current container only; output over 256 KiB → kept 262,144 bytes and `truncated: true`; stall → `ExecError::Timeout` after 2 min (paused clock) with the partial output; exit 127 with `exec: "sh": executable file not found` → re-run split on spaces, `no_shell: true`.
  - `jobs_run_once_and_save`: a running job is not started twice; the output gets Go's truncation and time-limit lines; a stopped app's job is skipped; `finish_app_job` runs even when the caller's task is dropped; `on_job_failed` is spawned for exit ≠ 0.
  - `probe_ready_cases`: closed port false; `path` answering 302 true (redirects not followed), 500 false; 3 s timeout.
- [ ] **Step 2: Implement** following `apps.go`, `lifecycle.go`, `jobs.go`, `cron.go`. One `tokio::sync::Mutex` per app (`lockApp`); the queue is `mpsc::channel(256)` with one worker, as Go. `run_jobs` sleeps to the next UTC minute. The env reaches Docker only in the create body; the deploy log never prints it. `on_finish` is spawned.
- [ ] **Step 3: Self-review** by reading: every log line and error text is Go's; no Docker call outside `docker_for(app)`.
- [ ] **Step 4:** Commit: `Rust port: apps manager`.

---

### Task 5: Compose apps and the Docker API proxy

**Files:**
- Modify: `rs/src/apps/compose.rs`, `rs/src/dockerproxy.rs`
- Test: `rs/tests/dockerproxy.rs`, `rs/tests/compose.rs`, units in both files

**Interfaces:**
- Consumes: `apps::Manager` internals (`fetch_source`, `docker_for`, the log writer), `docker::{Docker, archive::project_archive}`.
- Produces `impl Manager { pub(super) async fn deploy_compose(..), pub(super) async fn remove_compose(&App, remove_data), pub async fn cleanup_proxy_networks(&self) }`, `relative_binds(&[u8]) -> Vec<String>`, `override_json(network, service) -> Vec<u8>`.
- Produces `dockerproxy::Proxy::{new(docker: Docker, protected: Vec<String>, network: String), serve(self: Arc<Self>, listener: TcpListener, project: String, stop: CancellationToken)}` and the pure `check_route`, `check_create(&Value, project, network, protected) -> Result<Vec<String>, String>`, `check_host_fields`, `sensitive_path`, `check_mount`.

- [ ] **Step 1: Tests.**
  - Port `TestCheckCreate`, `TestCheckRoute`, `TestRelativeBinds` with every case and message; `proxy_round_trip` ports `TestProxy` against `FakeDocker` (allowed calls reach it, refused ones answer 403 `{"message":"Dockfly: …"}` and never reach it).
  - `json_keys_are_read_like_docker`: `"privileged":true`, `"PRIVILEGED":true` under `hostconfig`, `"Labels"` vs `"labels"` for the project label, `"binds"` with `/etc`, a repeated `"Privileged"` with `false` then `true`, and a key with `ſ` or `K` → all refused; Go's accepted bodies with mixed case stay accepted.
  - `non_canonical_paths_are_refused`: `/v1.44/containers/../exec`, `/containers/x/%2e%2e/y`, `//containers/json`, `/v1.44/containers/mine/../../system/df` → 403 `non-canonical path`.
  - `upgrades_are_checked_first`: an exec start or attach with `Upgrade: tcp` on another project's container → 403 before any byte reaches Docker; on its own container the 101 and the raw stream pass both ways.
  - `body_over_4_mib_is_refused` on create, volume and network bodies.
  - `compose_helper_gets_the_proxy_not_the_socket` (fake): with the proxy the helper's create body has no `Binds`, keeps `CapDrop ["ALL"]`, sits on `dockfly-compose-<name>-<n>` (created `Internal`, labelled), and has `DOCKER_HOST=tcp://<dockfly ip>:2375`; with the proxy off it binds `<host socket>:/var/run/docker.sock` with `KeepCaps`, as Go.
  - `proxy_listens_only_on_the_run_network`: the listener's address is the IP `container_ip(self, network)` returned, never `0.0.0.0`.
  - `cancel_removes_the_helper_and_its_network` (fake, stalled wait): within 2 s of cancel the helper is removed, Dockfly disconnected and the network removed.
  - `compose_steps_match_go` (fake): `docker:cli` pulled only when missing, the command line, the relative-bind warnings after the run, `compose: <file>` as the image, the service's running container as `container`, `no running container for the service "web": …` when missing; `remove_compose` runs `down --remove-orphans` (+ `--volumes` with data) only when a deployment exists.
  - Gated: port `TestComposeApp`.
- [ ] **Step 2: Implement.** The proxy is a hyper `http1` server with upgrades on the per-run listener; each request is checked, then sent on a fresh `docker.dial()` connection with a hyper client handshake; a 101 answer upgrades both sides and copies bidirectionally; bodies are read up to 4 MiB only where Go reads them and forwarded unchanged. Inspections (`containerLabels`, `networkInfo`) go through the same raw connection, 404 meaning "let Docker answer". The run's server, listener and network are dropped through a guard whose cleanup runs in a spawned task with a 30 s timeout. Compose's timeout is 10 min.
- [ ] **Step 3: Self-review** by reading `internal/dockerproxy/proxy.go` side by side; list any check that differs and why.
- [ ] **Step 4:** Commit: `Rust port: Compose apps and the Docker proxy`.

---

### Task 6: Database backups and local storage

**Files:**
- Modify: `rs/src/dbbackup.rs`, `rs/src/objstore.rs`, `rs/src/api/db_backups.rs`
- Test: `rs/tests/db_backups.rs`, units in `dbbackup.rs`, `objstore.rs`

**Interfaces:**
- Produces `objstore::Store` (`#[async_trait]`: `put(key, file: tokio::fs::File, size)`, `get(key) -> Box<dyn AsyncRead>`, `delete(key)`, `check()`, `describe() -> String`), `Local { dir }`, `NotFound`.
- Produces `dbbackup::Manager::{new(store, docker_for: Arc<dyn Fn(&App) -> Option<Docker>>, storage: Arc<dyn Fn() -> BoxFuture<Result<Arc<dyn objstore::Store>>>>, tmp_dir), run(self: Arc<Self>), start(&App, trigger) -> Result<DBBackup, StartError>, open(&DBBackup), restore(&App, &DBBackup), delete(&DBBackup)}`, `engine(image)`, `can_restore(engine)`.
- Produces `AppState::backup_storage()` (reads the sealed `backup_storage` setting; `local` → `<data>/db-backups`; `s3` → the phase-5 error) and routes `/apps/{id}/backups` (GET, POST), `/apps/{id}/backups/policy` (PUT), `/apps/{id}/backups/{backupID}/download`, `/apps/{id}/backups/{backupID}/restore`, `/apps/{id}/backups/{backupID}`.

- [ ] **Step 1: Tests.**
  - Port `TestEngine` and `TestLocal`; gated: port `TestBackupAndRestore` for postgres, mysql, mariadb and redis.
  - `api_without_docker`: list answers `engine`, `can_restore`, the default policy and `location`; policy, start, download, restore and delete answer 503 `db_backups_docker_unavailable`; a compose or non-database app → 400 `db_backup_unsupported`; policy bounds 1..=720 h and 1..=365 → 400 `db_backup_policy_invalid`.
  - `backup_flow` (fake, exec output = a fixed dump): 202 with a `running` row; the stored file is gzip of the dump under Go's key; a dump under 64 bytes fails `the dump is empty`; exit 1 → `the dump exited with code 1: <stderr ≤ 4 KiB>`; download sends `application/gzip`, `attachment; filename="<base>"`, `Content-Length`; a running backup cannot be deleted (409 `db_backup_running`); a backup from another storage location cannot be opened (Go's text).
  - `dump_files_are_private_and_removed`: during the dump the temp file is 0600 in a 0700 folder; afterwards no `dbbackup-*` file remains, on success and on failure.
  - `local_store_contains_keys`: `../x`, `/abs`, `a/../../x` are refused; folders 0700.
  - `one_operation_per_database`: a second start or a restore during a backup → 409 `db_backup_busy`.
  - `restore_outlives_the_request`: the client disconnects mid-restore; the safety backup and the restore still finish; a failed safety backup restores nothing and says Go's text.
  - `prune_and_schedule` (paused clock): success beyond `keep` deleted with their files, failures beyond 20 deleted; a failed last backup retries after 1 h; a stopped app is skipped; `running` rows become `failed` on start.
- [ ] **Step 2: Implement** following `dbbackup.go` with Go's shell commands verbatim. Dump: exec stdout → `GzEncoder` on a `tokio::fs::File` created 0600 under `<data>/tmp` (0700); restore: storage reader → gunzip → exec stdin, in a spawned task the handler awaits, with the 2 h limit. `on_finish` is spawned (no-op until phase 5).
- [ ] **Step 3: Self-review** by reading: no dump byte goes to a log; the download streams without buffering the file.
- [ ] **Step 4:** Commit: `Rust port: database backups`.

---

### Task 7: Apps API, console, jobs and app webhooks

**Files:**
- Modify: `rs/src/api/{apps,app_jobs,builds,webhooks,repo_hooks}.rs`
- Test: `rs/tests/apps_api.rs`, `rs/tests/app_webhooks.rs`

**Interfaces:**
- Consumes: `check_domains(.., OWNER_APP, id)`, `check_access_list`, `check_ssl`, `normalize_domains`, `repo_hooks::{ensure_webhook, remove_webhook, problem}`, `git::{IMAGE, ENV_NAME, rel_dir}`, `Manager` (Task 4), `RateLimit` shared with the site hooks.
- Produces routes `/apps` (with a trailing slash too), `/apps/{id}`, `/apps/{id}/env`, `/apps/{id}/logs`, `/apps/{id}/stats`, `/apps/{id}/exec`, `/apps/{id}/deploy`, `/apps/{id}/{stop,start,restart}`, `/apps/{id}/deployments/{deploymentID}/redeploy`, `/apps/{id}/jobs`, `/apps/{id}/jobs/{jobID}`, `/apps/{id}/jobs/{jobID}/run`, `/app-deployments/{deploymentID}/logs`, `/app-deployments/{deploymentID}/cancel`; public `/hooks/{provider}/apps/{id}` replaces the always-401 stub; the GitHub App webhook also deploys apps.
- Produces `repo_hooks::app_hook(&App) -> HookTarget` (no connection for image apps, path `apps/<id>`) and `api::builds::stream_log(..)` generic over the log path and a status reader.

- [ ] **Step 1: Tests.**
  - Port `TestAppsAPI`, `TestAppVolumesNotShared`, `TestAppEnvValuesKeptVerbatim`, `TestAppAccessListAdminOnly`, the `/api/apps` half of `TestDeployerCannotLinkRepos`; `TestGitConnectionInUseByApp` creates the app through the API.
  - `app_input_errors`: one request per error code of `toApp` and the handlers, with Go's params (`image`, `name`, `volume`, `app`, `minutes` as the number 2).
  - `remote_apps_wait_for_phase_6`: `server_id` of a missing server → 400 `app_server_not_found`; compose on an existing server row → 400 `app_compose_remote`; an image app on it shows `state: "offline"` and `deploy` answers 503 with Go's Docker message.
  - `app_view_state` (fake): `""` when not deployed, `missing` on 404, `restarting`, else Docker's status.
  - `deploy_and_rollback` (fake): `deploy` → 202 queued; `redeploy` of another app's deployment or one without image → 400 `app_no_reusable_image`; image gone → 409 `app_image_gone`; trigger `rollback` with the old commit.
  - `exec_runs_only_in_the_current_container` (fake): the exec targets `current.container`; a body naming another container has no effect; empty → 400 `app_exec_empty`; not deployed → 409 `app_not_deployed`; timeout → 504 `app_exec_timeout` with `"minutes":2`.
  - `viewer_cannot_exec_or_read_env`: a viewer gets 403 on `exec`, `env`, `deploy`, `jobs/{id}/run` and `backups/{id}/download`; a deployer gets them.
  - `app_env_is_sealed_and_never_returned`: a marker env value is in `GET /env` only: not in list, get, create or update answers, the deploy log, captured `tracing` lines, or the database file's bytes.
  - `logs_and_stats` (fake): `/logs` streams `log` events then `end` with `null`, holding a split UTF-8 character whole; `/stats` answers Go's `ContainerUsage` with `cpu_percent` formatted like Go; both 409 when not deployed and 502 `unexpected` on a Docker error.
  - `deployment_log_stream`: `status`, `log` chunks, `end` only after the log's last `✔`/`✘` line; headers as the build stream.
  - `jobs_api`: Go's job cases (empty command, each schedule error text, another app's job → 404 `job_not_found`, run when stopped → 409 `job_app_not_running`, run → 202 and the job keeps running after the client leaves).
  - `delete_app` (fake): containers removed, volumes only with `?data=1`, webhook removed, routing updated, 204.
  - `unverifiable_app_webhooks_look_the_same`: unknown app, non-numeric id, image app, empty stored secret, provider mismatch, `/hooks/other/apps/1` and a wrong signature → the same 401 body, the body read before the lookup.
  - `app_push_statuses`: ping or tag → 200 `ignored`, deleted branch or another branch → `ignored`, push on the branch → 202 `{"status":"queued","deployment_id":n}`; a GitHub App push deploys every linked git or compose app of that repository and branch, never an image app, and none for another installation.
- [ ] **Step 2: Implement** following `apps.go` and `app_jobs.go` (validation order as `toApp`, then repo-link, server, domains, access list, volumes, SSL; on update, `app_access_admin_only` when a non-admin changes the list). Create, webhook sync and save run in one spawned task as phase 3's site link. `run` of a job and `deploy` are queued, not awaited.
- [ ] **Step 3: Self-review** by reading against Go's handlers and `required_role`.
- [ ] **Step 4:** Commit: `Rust port: apps API`.

---

### Task 8: Docker in the rest of the API and at startup

**Files:**
- Modify: `rs/src/api/{docker,proxy_hosts,sites,streams,apply}.rs`, `rs/src/main.rs`
- Test: `rs/tests/docker_api.rs`, `rs/tests/apps_serving.rs`

**Interfaces:**
- Consumes: Tasks 1–6.
- Produces `GET /docker/containers` (Go's three shapes), `docker::ensure_reachable(st, container) -> Result<(), String>` used by proxy hosts and site locations of type `docker` (the `NO_DOCKER` warning stays only without Docker), stream `published` from `self_published_ports`, `docker_available` = Docker present and `_ping` answers.
- `main.rs` startup, in Go's order: connect Docker (warn when the socket is missing); `ensure_self_network`; compose proxy (`DOCKFLY_COMPOSE_PROXY`, Dockfly in Docker) and `cleanup_proxy_networks`; egress `start` (Task 1 already moved it and `self_image` from `AppState::open` to `main.rs`; keep them there) unless `DOCKFLY_BUILD_EGRESS=open` or not in Docker (warning `builds will have unrestricted network access`); `self_image`; then `apps.run`, `apps.run_jobs`, `db_backups.run`, all with the shared shutdown.

- [ ] **Step 1: Tests.**
  - `containers_endpoint` (fake): no Docker → `{"available":false,"containers":[]}`; with Docker and not in a container → `self_networks: null`; inside → the networks and `self: true` on Dockfly's row.
  - `reachability` (fake): a target already sharing a network → no connect; another → connected to `DOCKFLY_NETWORK` when Dockfly is on it, else to Dockfly's first network; a missing container → Go's warning text; a proxy host saved with a Docker target answers `warnings: null` when reachable.
  - `stream_published` (fake): `published: true/false` per `<port>/<proto>`; `null` without Docker or outside a container.
  - `status_reports_docker` (fake): `docker_available` true with a ping, false when the socket goes away.
  - `upgrade_routes_go_apps` (fake + `go-v0.9.0-sites` with app rows inserted by SQL in Go's format and a live deployment whose container the fake knows): the proxy routes the app's domain to `http://<container>:<port>`, its access list applies, `/api/apps` shows `state: "running"`, and startup marks a `running` deployment `failed`.
  - `startup_without_docker`: the binary starts, apps list, deploys fail with Go's text, `/docker/containers` is unavailable, builds without commands still publish.
  - `egress_off_or_missing`: `DOCKFLY_BUILD_EGRESS=open` or no self container → builds have no `network` and no proxy variables, and the warning is logged.
- [ ] **Step 2: Implement.** `tests/common` gains nothing new: `start_with_docker` (Task 1) already starts the loops.
- [ ] **Step 3: Self-review** by reading Go's `run()` side by side for order and messages.
- [ ] **Step 4:** Commit: `Rust port: Docker at startup and in the proxy API`.

---

### Task 9: Docs, roadmap and the final-verification list

**Files:**
- Modify: `rs/README.md`, `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md`

- [ ] **Step 1: README.** The new variables (`DOCKFLY_DOCKER_SOCKET`, `DOCKFLY_NETWORK`, `DOCKFLY_BUILD_MEMORY_MB`, `DOCKFLY_BUILD_CPUS`, `DOCKFLY_BUILD_EGRESS`, `DOCKFLY_COMPOSE_PROXY`, `DOCKFLY_HOST_DOCKER_SOCKET`), the `egress` subcommand, apps and builds with Docker, and the known differences: non-Docker error texts come from bollard; container logs keep UTF-8 characters whole; the dockerproxy refuses non-ASCII and case-duplicated JSON keys; S3 backup storage waits for phase 5; the free-disk check looks at `/data` only (as Go).
- [ ] **Step 2: Roadmap.** Phase 4 row: `dockerproxy` moves in, `sysinfo` moves to phase 5. "Carried from phase 4":
  - **Phase 5:** S3 in `objstore`, `/backup-storage` and the storage half of `TestBackupStorageSettings`; notifications for app deploys, failed jobs and failed backups (the hooks exist as no-ops); `sysinfo` and `TestResourceWatch`; builder `on_finish`.
  - **Phase 6:** remote servers behind `Manager::docker_for` (Docker over the tunnel through `connect_with_custom_transport`, the remote network and probe); `recreate.go` for self-update; MCP app tools.
  - **Before release:** binary and image size with bollard (glibc and musl); `serde_yaml` is deprecated upstream.
- [ ] **Step 3: Final verification**, appended as item 6's phase 4 part, in this order:
  1. Build, `cargo test`, clippy; fix everything; commit the updated `Cargo.lock`.
  2. `DOCKFLY_DOCKER_TESTS=1 cargo test` on a host with Docker: the gated builder, apps, compose and database tests.
  3. Parity against Go with a real Docker, one binary at a time (both would fight over the same container names): on copies of one data directory, Go creates an image app with a volume, a git app from `fake-git-server.py`, a compose app, jobs and a backup policy; then compare as admin, deployer and viewer every apps GET, each error case of Task 7, and the deploy log lines of one deploy of each kind.
  4. Upgrade with running containers: Go deploys the three apps, Rust starts on that directory; they keep serving through Rust's proxy, stop/start/restart/logs/exec/stats/backup work, and a Rust deploy replaces the Go container with no failed request (a load loop during the switch). Downgrade: Go on the directory Rust wrote lists and manages the same apps.
  5. Egress from a real build: `curl` to `169.254.169.254`, the host's IP and a LAN address fails with 403; a public HTTPS URL works; `docker run <rust image> egress` starts on `scratch`.
  6. Compose through the proxy: a project with `privileged: true`, `/var/run/docker.sock` mounted, or another app's volume fails with the proxy's message in the deploy log; a normal one deploys.
  7. Panel walk: apps (create each kind, deploy log, logs, stats, console, jobs, backups, rollback, delete with data) and the container picker of proxy hosts.
  8. Measurements: the "Rust phase 4" column (binary glibc and musl, image, idle RSS with Docker present), RSS during a deploy log stream and a 1 GiB backup download.
- [ ] **Step 4:** Commit: `Rust port: phase 4 docs`.

---

## What phase 4 leaves

- **Phase 5:** S3 backup storage and its API; notifications for builds, app deploys, failed jobs and failed backups; `sysinfo` and the resource monitors; traffic metrics.
- **Phase 6:** apps on remote servers (agent, tunnel, remote Docker through bollard's custom transport, remote probe and network), `/servers` and its stats, self-update (`internal/docker/recreate.go`), MCP app tools, the CLI.
