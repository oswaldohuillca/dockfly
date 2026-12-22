# Rust port, phase 6: remote servers, agent, self-update, CLI and MCP — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Rust binary does everything the Go binary does that phases 1–5 left out: it manages remote servers (tunnel, remote Docker, route pushes, stats, monitors), runs as an agent on them with its own proxy, updates itself from the panel, serves `/mcp`, and has the remaining subcommands (`deploy`, `agent`, `self-update`, `healthcheck`, `reset-2fa`).

**Architecture:** `tunnel` is Go's `internal/tunnel` byte for byte on the wire: the agent holds an NDJSON control channel open towards the panel (`GET /api/agent/control`), and for each `{"open","target"}` message opens a data connection (`POST /api/agent/data/{id}`, `Upgrade: dockfly-tunnel`) that the panel's `Hub::dial` receives as a raw stream. Over that stream the panel speaks Docker's API (a bollard custom transport) and the agent's own HTTP API. The agent is no longer Traefik: `agent::run` serves the Pingora proxy and ACME of phase 2 with the routes the panel pushes as JSON. `selfupdate` and `docker/recreate.rs` are Go's helper-container update. `api/mcp.rs` is a hand-written stateless JSON-RPC endpoint whose tools call the panel's own router in-process.

**Tech Stack:** phase 5's stack. No new crates: see Decisions.

**Spec:** `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md` (phase 6 and every "Phase 6:" line of "Carried from phase 1–5"). Behavior: `internal/{tunnel,agent,selfupdate,cli}`, `internal/docker/recreate.go`, `internal/api/{servers,mcp,update}.go`, the monitors' remote half in `internal/api/monitors.go`, `internal/store/servers.go`, `cmd/dockfly/main.go` (all subcommands), and their tests.

## Global Constraints

- **Nobody compiles or runs anything until every phase is written** (user rule, 2026-12-21). No `cargo`, no `rs/dev.sh`, no `docker`, no `go`. Implementers write code and tests by reading; "check by reading" replaces every "run it" step. The roadmap's "Final verification" builds, tests and fixes everything at the end.
- An API is never guessed: every call into `bollard` (custom transport, inspect, create models), `hyper` (client `conn::http1`, `upgrade`), `hyper-util` (`TowerToHyperService`, `TokioIo`), `reqwest` (`Response::upgrade`, streaming body), `axum` (`OnUpgrade`, bodies) and the vendored `pingora-proxy` is checked against `~/.cargo/registry/src/*/` or `rs/vendor/`. Each task's commit body lists the signatures it checked.
- `Cargo.toml` and `Cargo.lock` are **not edited** in this phase (no new dependency). If a task finds it cannot go on without one, it stops and says so in its commit body.
- The Go code is the spec. Error codes, statuses, JSON shapes (key order included) and the tunnel's bytes stay the same as Go, because `web/` is unchanged and **a Go agent must keep working with a Rust panel** for everything but route pushes (Decision 1). Copy messages verbatim. Phases 1–5's known differences still apply.
- Code, comments, docs and commits are in English. Commits have no co-author trailer and never use `git add -A`; stage files by name.
- At most two implementers at once, each in its own worktree. Task 1 declares every module, `AppState` field, route mount and background start, so later tasks never edit `rs/src/lib.rs` or `rs/src/api/mod.rs`. A task edits only the files its "Files" list names. Each task is done by one Sonnet implementer with no per-task review; one review of the whole phase comes after Task 7.
- **Secrets** (agent tokens, the panel's setup code, API tokens, `--token`/`DOCKFLY_TOKEN`) are never logged, never in an error `detail`, never in `Debug` output (no `derive(Debug)` on types that hold them). Only the SHA-256 of an agent token is stored (`hashToken`, as phase 1's API tokens). The agent token is shown once, in `POST /servers` and `POST /servers/{id}/token`, as Go.
- Every network call made from a hook or a loop is bounded: agent calls 30 s, dial 15 s, push 30 s, GitHub 10 s, healthcheck 3 s. Hooks stay spawned.
- Every time column and JSON time uses `GoTime`.
- Out of scope: PostgreSQL/MySQL, Compose apps on remote servers (Go refuses them: `Compose apps can only be deployed on the main server`), `DOCKFLY_TRAEFIK*` variables (Traefik is gone), publishing the Rust image and the switch of the root `Dockerfile`.

### Wire compatibility (unchanged from Go)

| Piece | Bytes |
|---|---|
| Control | `GET /api/agent/control`, `Authorization: Bearer dfa_…`, `X-Dockfly-Agent-Version`, `X-Dockfly-Agent-Network`; answer 200 `application/x-ndjson`, `Cache-Control: no-store`, `X-Accel-Buffering: no`; one JSON line per message, `{"open":"<32 hex>","target":"docker"}` or `{"ping":true}` (empty fields omitted), a ping every 20 s. The agent drops the connection after 60 s of silence and reconnects with a backoff of 1 s doubling to 30 s (reset after a connection that lasted over a minute). |
| Data | `POST /api/agent/data/{id}` with `Authorization`, `Connection: Upgrade`, `Upgrade: dockfly-tunnel`; answer `101 Switching Protocols` with `Upgrade: dockfly-tunnel`, then raw bytes both ways with half-close. Unknown, expired or other server's id → 404 `unknown or expired connection`; no `Upgrade` → 400 `expected Upgrade: dockfly-tunnel`. A requester that gave up gets its connection closed. |
| Targets | `docker` (the Docker socket), `agent` (the agent's HTTP API), `metrics` (Go's Traefik; the Rust agent doesn't offer it, nothing asks for it). |
| Agent API | `GET /info` (`version`, `hostname`, `traefik_running`, `docker_available`), `GET /stats` (`sysinfo::Stats`), `GET /probe?addr=&path=` (204 or 503), and the route push of Decision 1. |
| Errors | `agent_token_missing` 401, `agent_token_invalid` 401, `server_offline`, `server_stats_unavailable`, `agent_outdated`, `server_invalid_name`, `server_name_taken` 409, `server_not_found` 404, `server_has_apps` 409 `{count}`, as `servers.go`. |

## Decisions

Marked **VETO** need the user's answer before the plan runs.

1. **VETO — Route pushes use a new JSON protocol, not Traefik YAML.** Go's panel sends `PUT /dynamic` with Traefik's YAML, which only a Traefik agent can use. Rust has no Traefik and no YAML renderer, and the agent's proxy needs the structure `routing::build` already produces. So the Rust panel sends `PUT /routes` with `agent::wire::Routes` (JSON). Consequences: **Go agent + Rust panel:** tunnel, Docker, stats, probe, deploys and monitors work; the agent answers 404 to `PUT /routes`, the panel logs one warning per connection (`the agent is too old to receive routes: update it`) and the server keeps its last Traefik configuration. **Rust agent + Go panel:** the agent connects and Docker works, but a Go panel's `PUT /dynamic` gets 501 (`this agent takes routes as JSON: update the panel`), so routes don't change. Mixed fleets are therefore for the cutover window only: upgrade the panel, then each agent (`docker pull` and recreate, same command). Alternative B (port `traefik.RenderDynamic` and parse it back in the agent, about 600 lines each way) is rejected as work for a format that dies with the Go version.
2. **VETO — No new dependencies.** MCP is hand-written JSON-RPC over POST (stateless, JSON answers; `initialize`, `ping`, `tools/list`, `tools/call`, notifications answered 202) because no MCP crate is in the local registry; the 11 tool schemas are written by hand. The tools reach the API through `hyper_util::service::TowerToHyperService` over the finished `Router` (stored in `AppState.mcp_api`), so `tower` is not a direct dependency. The data-connection upgrade on the agent uses `reqwest::Response::upgrade` (checked in 0.13.5), the panel side `hyper::upgrade::on`.
3. **The tunnel's wire format and the agent's CLI are unchanged:** `dockfly agent --join <url> --token <t> [--insecure]`, the same environment variables (`DOCKFLY_PANEL_URL`, `DOCKFLY_AGENT_TOKEN`, `DOCKFLY_AGENT_INSECURE=1`) and the same `docker run` command in `POST /servers`. The agent refuses a non-`https://` panel without `--insecure`, as Go.
4. **Agent certificates are HTTP-01 only.** Go's agent had no DNS providers, so routes pushed with a `dns-*` resolver never got a certificate there. The Rust agent maps them to HTTP-01 (so they do get one). Known difference. The agent's `acme.json` is `<data>/traefik/acme.json`, the path Go's agent used, so phase 2's import picks up its certificates on the first Rust start.
5. **Agent persistence:** the last pushed routes are saved in `<data>/agent-routes.json` (0600: it holds access-list hashes) and loaded at start, so after a restart with the panel down the apps keep serving, as with Go's `dockfly.yml`.
6. **Self-update keeps Go's contract** so a Go panel can update itself to the Rust image and back: helper container `dockfly-updater`, label `dockfly.role=updater`, command `self-update <container> <image>`, the old container renamed `<name>-pre-update` and rolled back on any failure, the image's `ENTRYPOINT` `/usr/local/bin/dockfly` and `HEALTHCHECK … healthcheck` (Go's `Clone` copies the old container's healthcheck and command, so both paths must exist in the new image). The releases repo and image tag stay `oswaldohuillca/dockfly` / `:latest`.
7. **`PUT /dynamic` and `GET /info` keys:** `traefik_running` stays as the key name (it means "the proxy is running"); nothing in the panel reads it.
8. **`DOCKFLY_LOG_LEVEL`** accepts `debug|info|warn|error` (case-insensitive, Go's slog names) and also `trace`; anything else is `info`, as Go.
9. **MCP request body limit is 1 MiB** (the Go SDK's own limit is not pinned by any test except "5 MiB → 413").

## Security-sensitive parts

| Part | Threat | Pinned by |
|---|---|---|
| **Agent endpoints** (`/api/agent/*`, public) | A guessed or old token, a token of server A claiming server B's data connection, a data connection with no pending request, a replaced agent. | Task 2 `data_for_another_server_is_404`, `replaced_agent_ends_old_session`; Task 3 `agent_token_errors`. |
| **Tunnel to Docker** | The panel holds the remote host's whole Docker API: only a token-authenticated agent can be dialed, a dial times out at 15 s, a deleted server or a rotated token disconnects at once. | Task 2 `dial_times_out`; Task 3 `delete_and_rotate_disconnect`. |
| **Route push** | Server A receiving server B's access-list hashes; a stale push overwriting a newer one; a huge or malformed body on the agent. | Task 3 `push_sends_only_used_middlewares`, `stale_push_is_dropped`; Task 4 `routes_body_is_bounded`, `bad_routes_keep_the_old_ones`. |
| **Self-update** | An update that leaves no Dockfly: a failed stop, rename, create, start or an unhealthy new image must restore the old container; a pinned or digest tag must never be changed. | Task 5 `helper_rolls_back_*`, `target_image`. |
| **MCP** | Two `Authorization` headers (the gate reads one, the tool another), a cookie-only caller (CSRF), role climbing, a secret value in an answer, a panic, a 5 MiB or 5,000-deep body, lost updates in parallel `set_env`. | Task 6 `smuggled_authorization`, `cookie_alone_is_refused`, `viewer_cannot_write`, `no_tool_leaks_values`, `hostile_bodies`, `parallel_set_env`. |
| **CLI deploy** | A file name with `"`, CR/LF or `..` breaking the multipart framing; following symlinks out of the directory; buffering a huge site in memory. | Task 1 `names_cannot_break_the_framing`, `symlinks_and_git_are_skipped`. |

## Review Focus

1. **A dead, hostile or replaced agent** must never stall the panel: dials fail in 15 s, requests in 30 s, the offline server's apps stay listed, and a reconnect resends the routes. Task 2 and Task 3.
2. **Mixed Go/Rust fleets:** a Go agent on a Rust panel gets exactly one warning per connection, not one per apply; a Go panel's `PUT /dynamic` is refused cleanly by a Rust agent. Task 3 `go_agent_gets_one_warning`, Task 4 `dynamic_is_refused`.
3. **Pushes under load:** ten applies in a row send the agent the last one, in order, one at a time. Task 3.
4. **A restart in the middle of an update, and a panel that is not in Docker, on a pinned tag or on a dev version:** `can_update: false` with the right `reason`, never a half-created container. Task 5.
5. **Names and sizes:** server names (`Madrid-1` lowercases, 32 chars max, leading/trailing hyphen refused), deploy file names, 8 MiB route bodies, 1 MiB MCP bodies. Tasks 1, 3, 4, 6.

## Parallelism

| Wave | Tasks | Notes |
|---|---|---|
| A | 1 ∥ 2 | 1: skeleton, store, wire types, apps hook, `cli.rs`. 2: `tunnel/` only. Task 1 does not create Task 2's files. |
| B | 3 ∥ 4 | 3: `api/{servers,apply,monitors,apps}.rs`, `docker/client.rs`. 4: `agent/`. Both need 1 and 2. |
| C | 5 ∥ 6 | 5: `selfupdate.rs`, `docker/{recreate,mod}.rs`, `api/{update,session}.rs`, `commands.rs`, `main.rs`, `rs/Dockerfile`. 6: `api/mcp.rs`. 5 needs 1, 2 and 4 (`agent::run`); 6 needs 1. |
| D | 7 | README, roadmap, final-verification list. |

Model: Sonnet for every task.

### Go tests and where they land

| Go tests | Task |
|---|---|
| cli `TestDeploy` | 1 |
| tunnel `TestTunnel` | 2 |
| api `TestServersAndAgent`, `TestServerCommandNeedsHTTPS` | 3 |
| (new) agent tests: the `agent` package has none in Go | 4 |
| selfupdate `TestNewer`, `TestTargetImage`, `TestLatestFromGitHub`; the `Clone`/`Helper` paths have no Go test (new) | 5 |
| api `TestMCP`, `TestMCPAttacks`, `TestMCPRecoversPanic`, `TestMCPLimitsBadTokens` | 6 |

### Carried items and where they land

| Item | From | Task |
|---|---|---|
| `Manager::docker_for` over the tunnel, remote network and probe | 4 | 1 (hook), 3 (implementation) |
| Remote servers in the monitors, `/servers/{id}/stats` | 5 | 3 |
| Remote route pushes and the agent's proxy | 2 | 3, 4 |
| CLI deploy over the upload API | 3 | 1 |
| MCP app tools | 4 | 6 |
| `recreate.go` and self-update | 4 | 5 |
| `healthcheck` (the image's `HEALTHCHECK`) | 2, 3 | 5 |
| `reset-2fa`, `DOCKFLY_LOG_LEVEL`, `LoginInput` name/setup_token | 1 | 5 |
| The `// Remote servers come in phase 6` stubs in `api/apps.rs`, `api/monitors.rs`, `apps/mod.rs` | 4, 5 | 3, 1 |

---

### Task 1: Skeleton, store, wire types, apps hook and the CLI deploy

**Files:**
- Create: `rs/src/store/servers.rs`, `rs/src/store/entities/server.rs`, `rs/src/agent/{mod,wire}.rs` (`mod.rs` holds only `pub mod wire;`, Task 4 adds the rest), `rs/src/cli.rs`, empty-bodied `rs/src/api/{servers,update,mcp}.rs`, `rs/tests/{store_servers,cli_deploy}.rs`
- Modify: `rs/src/lib.rs`, `rs/src/api/mod.rs`, `rs/src/store/mod.rs`, `rs/src/store/entities/mod.rs`, `rs/src/proxy/route.rs` (serde derives), `rs/src/apps/{mod,deploy}.rs`, `rs/src/api/{apply,backup}.rs` (use `dockfly::VERSION`), `rs/src/main.rs` (one call)
- Not created here: `rs/src/{tunnel,selfupdate,commands}` (Tasks 2, 5; declared only).

**Interfaces:**
- Produces in `lib.rs`: `pub mod agent; pub mod cli; pub mod commands; pub mod selfupdate; pub mod tunnel;` and `pub const VERSION: &str = match option_env!("DOCKFLY_VERSION") { Some(v) => v, None => "dev" };`.
- Produces `store::Server { id: i64, name: String, token_hash: String (never serialized), last_seen_at: Option<GoTime>, last_addr: String, version: String, created_at: GoTime }`, JSON keys `id, name, last_seen_at, last_addr, version, created_at`. On `Store`, all `Result<_, DbErr>`: `list_servers()` (by `name`), `get_server(id) -> Option<Server>`, `server_by_token_hash(&str) -> Option<Server>`, `create_server(&mut Server)` (sets `created_at`; a duplicate name is a unique violation, detected the way the other stores do), `set_server_token(id, hash)`, `server_seen(id, addr: &str, version: &str)` (sets `last_seen_at = now`), `delete_server(id)`, `count_server_apps(id) -> i64`. The `servers` table already exists (Go migration 18); `Store::server_exists` stays.
- Produces `agent::wire::{Routes { routes: Vec<Route>, middlewares: BTreeMap<String, WireMiddleware> }, WireMiddleware::{IpAllow { ranges: Vec<String> }, BasicAuth { users: Vec<(String, String)> }, Deny}}` (serde, `{"routes":[…],"middlewares":{…}}`), `Routes::from_plan(routes: &[Route], all: &BTreeMap<String, Middleware>) -> Routes` (only the middlewares those routes name) and `Routes::into_dynamic(self) -> Result<Dynamic, String>` (streams and custom certs empty; a bad CIDR is an error). `Route` and `Redirect` in `proxy/route.rs` derive `Serialize, Deserialize`.
- Produces `apps::Remote` (`#[async_trait] trait Remote: Send + Sync { fn docker(&self, server: i64) -> Option<Docker>; fn network(&self, server: i64) -> String; async fn probe(&self, server: i64, hostport: &str, path: &str) -> bool }`), `apps::Config.remote: Option<Arc<dyn Remote>>`, `Manager::docker_for(&App) -> Option<Docker>` (remote when `server_id` is set and a `Remote` exists, else local), `Manager::network_for(&App) -> String`; `deploy.rs` uses both and `Remote::probe` for remote apps.
- Produces `AppState` fields `hub: Arc<tunnel::Hub>`, `remotes: Arc<api::servers::Remotes>`, `updater: Arc<selfupdate::Updater>`, `mcp_api: Arc<OnceLock<Router>>` (set at the end of `router_with_authed` with a clone of the finished router), built in `open` (`Hub::default()`, `Remotes::new(hub.clone(), store.clone())`, `Updater::new(docker.clone(), store.clone(), data_dir.clone(), VERSION, config.docker_socket.clone())`).
- Produces `api::servers::Remotes::new(hub: Arc<tunnel::Hub>, store: Arc<Store>) -> Remotes` (skeleton implementing `apps::Remote` with `None`/`"dockfly"`/`false`), `api::servers::{routes() -> Router<AppState>, agent_routes() -> Router<AppState>}` (empty), `AppState::start_servers(&self)` (no-op), `api::update::routes()` (empty), `api::mcp::route() -> Router<AppState>` (empty). Mounts: `agent_routes()` in `public`, `servers::routes()` and `update::routes()` in `authed`, `mcp::route()` at the top level next to `/api`. `main.rs` calls `state.start_servers()` after `start_monitors()`.
- Produces `cli::{Flags, deploy}`: `Flags::parse(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Result<Flags, String>` (Go's `flag` syntax: `-x v`, `--x v`, `--x=v`, parsing stops at the first non-flag), `Flags::{value(&self, &str) -> Option<&str>, bool(&self, &str) -> bool, positional: Vec<String>}`; `pub async fn deploy(args: Vec<String>, out: &mut (dyn Write + Send), err: &mut (dyn Write + Send)) -> i32`.

- [ ] **Step 1: Tests.**
  - `rs/tests/store_servers.rs`: `server_json_matches_go` (a row inserted with Go's raw column text serializes to the keys above in order, no `token_hash`); `names_are_unique`; `seen_sets_last_seen`; `count_counts_only_that_servers_apps`.
  - `rs/src/agent/wire.rs` units: `routes_round_trip` (a route with every field, a redirect, one of each middleware; equal after JSON); `from_plan_keeps_only_used_middlewares`; `bad_cidr_is_an_error`.
  - `rs/src/apps/mod.rs` units with a fake `Remote`: `docker_for_uses_the_remote` (server_id 2 → the remote's, not the local); `network_for_is_the_servers`; `no_remote_means_none`.
  - `rs/tests/cli_deploy.rs`: `deploy_uploads_the_directory` ports `TestDeploy` against a local axum server (same fixtures and assertions: parts `file:index.html` and `file:assets/app.js`, `.git` skipped, `✔ Deployment #3 published`, `https://web.test`, env variables with the directory after the options, exit 1 with the API's message on a bad token, exit 2 and the usage without `--site`, exit 1 with `"other"` for an unknown site); `names_cannot_break_the_framing` (files named `a"b.txt` and `x\r\ny.txt` arrive with the right names); `symlinks_and_git_are_skipped`; `deploy_against_the_panel` (the real router from `tests/common`: setup, an API token, a site; the deployment lists `file_count: 2`).
- [ ] **Step 2: Implement.** `store`: follow `internal/store/servers.go` and the other SeaORM stores. `cli.rs` follows `internal/cli/deploy.go`: usage text, `✘`/`▶`/`✔` strings and `humanBytes` verbatim; the multipart body is hand-written and streamed through `reqwest::Body::wrap_stream` from a `spawn_blocking` directory walk over a bounded channel (no `multipart` feature, no `walkdir`); quotes and backslashes in the file name are backslash-escaped as Go's `escapeQuotes` and CR/LF are replaced; client timeout 30 min; headers `Authorization`, `User-Agent: dockfly-cli`, `X-Dockfly-Upload: 1`; only regular files are sent. Skeleton files get the signatures above and bodies that return `Router::new()`/defaults. `apps/deploy.rs`: replace `self.cfg.network` and the probe call at the two places `grep` finds; Compose keeps refusing `server_id`.
- [ ] **Step 3: Check by reading** that every later task's files appear only in its own "Files" list, that `lib.rs`/`api/mod.rs` need no further edit, and that `Cargo.toml` is untouched.
- [ ] **Step 4:** Commit: `Rust port: phase 6 skeleton, servers store and CLI deploy`.

---

### Task 2: Tunnel

**Files:**
- Create: `rs/src/tunnel/{mod,hub,agent}.rs`, `rs/tests/tunnel.rs`

**Interfaces:**
- Consumes: `docker::client::AsyncReadWrite` (`AsyncRead + AsyncWrite + Send + Unpin`).
- Produces in `tunnel`: `TARGET_DOCKER`, `TARGET_AGENT`, `TARGET_METRICS`, `PROTOCOL = "dockfly-tunnel"`, `KEEPALIVE = 20 s`; `Info { version, hostname, addr, network: String, since: DateTime<Utc> }`; `DialError::{Offline, Timeout, Other(String)}` (`Display`: `the server is not connected`, `the agent did not respond in time`); `type Conn = Box<dyn AsyncReadWrite>`.
- Produces `Hub` (`Default`): `set_on_connect(&self, f: Arc<dyn Fn(i64) + Send + Sync>)`, `online(&self, id: i64) -> Option<Info>`, `disconnect(&self, id: i64)`, `serve_control(&self, id: i64, info: Info) -> axum::response::Response` (the streaming NDJSON answer; ends when the client goes, a newer session replaces it, or `disconnect`), `serve_data(&self, id: i64, conn_id: &str, req: axum::extract::Request) -> axum::response::Response`, `async dial(&self, id: i64, target: &str) -> Result<Conn, DialError>` (15 s), and `async agent_call(&self, id: i64, method: http::Method, path_and_query: &str, body: Option<Vec<u8>>) -> Result<(http::StatusCode, Vec<u8>), DialError>` (target `agent`, host `agent`, 30 s overall, response body capped at 1 MiB, one `hyper::client::conn::http1` connection per call).
- Produces `Agent { panel_url: String, token: String, version: String, network: String, targets: Targets }` with `Targets = HashMap<String, Opener>`, `Opener = Arc<dyn Fn() -> BoxFuture<'static, io::Result<Conn>> + Send + Sync>`; `async run(&self, stop: CancellationToken)` and `pub(crate) async control(&self, stop: &CancellationToken) -> anyhow::Result<()>`.

- [ ] **Step 1: Tests** in `rs/tests/tunnel.rs`, over a local axum server that authenticates `Bearer ok` as server 7 and mounts `serve_control`/`serve_data`:
  - `tunnel_end_to_end` ports `TestTunnel`: dial with no agent → `Offline`; the agent connects and `on_connect(7)` fires; `online(7).version == "1.2.3"`; five concurrent HTTP requests through `agent_call` (the `agent` target is a local axum app echoing the path); a raw `docker` target echo with half-close (`write_all`, `shutdown`, read to end gives the upper-cased data); a bad token → `control` errors with `401`; `stop` cancelled → `online(7)` is `None` within 5 s.
  - `go_agent_bytes`: the control request and the data request written by hand as Go's `req.Write` emits them (header case and order as Go) are accepted, and the 101 answer carries `Upgrade: dockfly-tunnel` and `Connection: Upgrade`.
  - `ping_every_keepalive` (paused clock): a line `{"ping":true}` after 20 s; `open_message_omits_empty_fields`: `{"open":"<id>","target":"docker"}` with no `ping`.
  - `data_for_another_server_is_404`, `unknown_connection_is_404`, `missing_upgrade_is_400`, `replaced_agent_ends_old_session` (a second control for the same id closes the first; `online` shows the new `Info`), `disconnect_ends_the_session`.
  - `dial_times_out` (paused clock): an agent that never opens the data connection → `Timeout` at 15 s and the waiting entry is gone (a late data connection gets 404).
  - `requester_gave_up_closes_the_conn`: a data connection arriving after the dial was cancelled is closed.
  - `agent_reconnects_with_backoff` (paused clock): drops at 0 s, retries at 1 s, 2 s, 4 s … capped at 30 s; a connection that lasted over a minute resets it; `silent_panel_is_dropped_after_60s`.
  - `panel_error_text`: a 403 with body `{"error":"x"}` → `the panel responded 403: x`; without it → `the panel responded 502 Bad Gateway`.
- [ ] **Step 2: Implement** following `tunnel.go`, `agent.go`, `dial.go`. Hub: one `std::sync::Mutex` over `sessions`, `waiting` (id → `oneshot::Sender<Conn>`) and `owner`; ids are 16 random bytes in hex (`rand`). `serve_data` answers `101` itself, spawns a task that awaits `hyper::upgrade::on(req)` and wraps it in `TokioIo`, and hands it to the waiter. `serve_control` streams from an `mpsc` receiver through `Body::from_stream`. The agent: control with `reqwest` (no global timeout, 15 s connect), lines split by hand from `bytes_stream`, the data connection with `reqwest` + `Response::upgrade()` (fall back to a hand-written HTTP/1.1 request over `tokio-rustls` only if `upgrade` is not usable without a new feature), then `tokio::io::copy_bidirectional` with the local target.
- [ ] **Step 3: Check by reading** that no lock is held across an `.await`, that a session's `send` channel is bounded (64) and a full one fails the dial instead of blocking, and that no token is logged.
- [ ] **Step 4:** Commit: `Rust port: tunnel`.

---

### Task 3: Servers API, remote Docker, route pushes and remote monitors

**Files:**
- Modify: `rs/src/api/{servers,apply,monitors,apps}.rs`, `rs/src/docker/client.rs`
- Test: `rs/tests/servers.rs`, units in `api/servers.rs`

**Interfaces:**
- Consumes: Task 1's store functions, `agent::wire`, `apps::Remote`, `AppState.{hub, remotes}`; Task 2's `Hub`, `Info`, `DialError`, `Agent`, `Targets`; `tests/common/fake_docker.rs`.
- Produces `Docker::connect_remote(dial: Arc<dyn Fn() -> BoxFuture<'static, io::Result<Box<dyn AsyncReadWrite>>> + Send + Sync>, label: &str) -> Result<Docker, Error>` (bollard `connect_with_custom_transport`; one `hyper::client::conn::http1` connection per request, driven with `with_upgrades()` so exec/attach work; short and long timeouts as the local one; `Docker::dial` and `available` work for it).
- Produces the real `Remotes` (`docker(id)` cached per server, label `server <id>`; `network(id)` = the agent's reported network or `dockfly`; `probe` = `GET /probe?addr=&path=` through `hub.agent_call`, true only on 204) and `Remotes::push(&self, state, id, routes, middlewares)` with per-server serialization and last-wins generations.
- Produces routes: public `GET /api/agent/control` and `POST /api/agent/data/{connID}` (agent token → `Hub::serve_*`; control records `server_seen` before and after, logs `agent connected`/`agent disconnected` with name, ip, version), authed `GET|POST /servers` (and `/servers/`), `GET /servers/{id}/stats` (id `0` = this panel, `sysinfo::read`), `POST /servers/{id}/token`, `DELETE /servers/{id}`, all with Go's JSON (`serverView`: the server's fields then `online`, `apps`; create answers 201 `{server, token, command, warning}`; token and name rules as Go: `dfa_` prefix, lowercase+trim, `^[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?$`).
- Produces `AppState::{remote_stats(id) -> Result<Stats, ApiError>, join_command(token) -> (String, String)}`; `start_servers` sets `hub.set_on_connect` (→ `apply`) and clears the "warned" set on connect; `apply` pushes `plan.remote` to every online server after publishing (a spawned task, not awaited).

- [ ] **Step 1: Tests** in `rs/tests/servers.rs`. A test agent is Task 2's `Agent` with a `docker` target onto the fake Docker and an `agent` target onto a small axum app recording `PUT /routes` and answering `/stats`, `/probe`.
  - `servers_and_agent` ports `TestServersAndAgent`: create (201, `dfa_` token, command contains `agent --join https://dockfly.example.com --token <token>`), duplicate name 409, bogus token 401, the agent connects and `GET /servers` shows `online: true`, `apps` counts, an app on the remote server deploys through the fake Docker with the remote network and is routed through the push, stats of the server and of id 0, token rotation disconnects the agent and the old token gets 401, delete refuses with `server_has_apps` `{count}` and works when empty, a viewer can list and not write.
  - `server_command_needs_https` ports `TestServerCommandNeedsHTTPS` (no public URL or `http://` → empty `command` and Go's `warning`).
  - `agent_token_errors`: no header → `agent_token_missing`, a user API token (`dfy_`) or any non-`dfa_` → `agent_token_missing`, unknown `dfa_` → `agent_token_invalid`.
  - `push_sends_only_used_middlewares`: two servers, an access list used by an app of the first; the second's push has no middlewares. `stale_push_is_dropped`: with the first push held open by the fake agent, ten applies leave exactly the first and the last on the wire, in order.
  - `reconnect_resends_routes`: after a disconnect and reconnect the agent receives the current routes without any new apply. `offline_server_is_skipped`: no push, no error.
  - `go_agent_gets_one_warning`: an agent answering 404 to `PUT /routes` → one warning (captured `tracing` output) for three applies on the same connection, none leaked into any API response; a 500 → a warning each time.
  - `remote_stats_errors`: offline → `server_offline`; the agent answering 404 → `agent_outdated`; garbage → `server_stats_unavailable`; id 0 works with no agent.
  - `delete_and_rotate_disconnect`; `invalid_names` (`Bad Name`, `-x`, `x-`, 33 chars, empty → `server_invalid_name`; `Madrid-1` is stored as `madrid-1`).
  - `server_down_and_up` (monitors, paused clock): an agent that connected once and drops → one `server_down` titled `Server <name> is disconnected`, nothing on the next checks, one `server_up` titled `Server <name> is connected again` on reconnect; a server that never connected is never down; `remote_container_watch`: a remote app's stopped container → one `container_down` (`App <name> is down`, message `Its container <c> is not running. It affects: <domains>.`) and one `container_recovered`; an offline server's apps are skipped; `remote_resources` feed `ResourceWatch::observe(<server name>, …)` and an old or offline agent produces nothing.
  - `remote_docker_over_the_tunnel`: through `Docker::connect_remote` over a real `Hub` and agent, `ping`, a request with a 5 MiB body and one hijacked connection (exec-style `Upgrade`) work.
- [ ] **Step 2: Implement** following `servers.go` and `checkRemote`/`checkResources` in `monitors.go`; `api/apps.rs` loses its "remote servers come in phase 6" stubs and reads remote state through `docker_for`; an app view of an offline server shows what Go shows. `PUT /routes` is sent as `application/json` of `wire::Routes::from_plan`.
- [ ] **Step 3: Check by reading** that no push or dial runs under the apply lock, that `serverView` never carries `token_hash`, and that the join command's token appears in no log.
- [ ] **Step 4:** Commit: `Rust port: servers API, remote Docker and route pushes`.

---

### Task 4: The agent

**Files:**
- Create: `rs/src/agent/{api,proxy}.rs`
- Modify: `rs/src/agent/mod.rs`
- Test: `rs/tests/agent.rs`, units in `agent/*.rs`

**Interfaces:**
- Consumes: Task 1's `agent::wire`; Task 2's `tunnel::{Agent, Targets, Opener}`; phase 2's `proxy::{server::start, table::RouteTable, service::ProxyShared, certs::{CertStore, CertTracker}}`, `acme::{AcmeIssuer, Manager, DnsFactory}`; `sysinfo::read`, `probe::ready`, `Docker::{dial, available, ensure_self_network}`.
- Produces `agent::Config { panel_url, token, version: String, docker: Docker, data_dir: PathBuf, network: String, http_addr, https_addr: String, acme_email: String, proxy: bool }` and `pub async fn run(cfg: Config, stop: CancellationToken) -> anyhow::Result<()>`; `agent::Info { version, hostname, traefik_running: bool, docker_available: bool }`; the agent's `axum::Router` in `agent::api::router(state) -> Router`.

- [ ] **Step 1: Tests** in `rs/tests/agent.rs`:
  - `info_stats_probe`: the router answers `GET /info` with Go's four keys, `GET /stats` with `sysinfo::Stats`, `GET /probe?addr=<listening local port>&path=` 204 and a closed port 503 (5 s bound).
  - `routes_are_applied_and_persisted`: `PUT /routes` → 204, `<data>/agent-routes.json` has mode 0600 and holds the body; a new `run` on the same directory serves the same routes before the panel answers.
  - `bad_routes_keep_the_old_ones`: malformed JSON, a bad CIDR, an unknown middleware name → 400 `invalid configuration: …` and the previous routes still serve; `routes_body_is_bounded`: 8 MiB + 1 → 413.
  - `dynamic_is_refused`: `PUT /dynamic` → 501 with the text of Decision 1.
  - `agent_end_to_end`: a real `Hub` (Task 2's test server) and `agent::run` with `proxy: false`: `agent_call` reaches `/info`; the `docker` target reaches a fake Docker (echo); a `PUT /routes` through the tunnel is persisted.
  - `agent_proxy_serves_pushed_routes`: `proxy: true` on two free ports, no TLS route: a pushed route for `a.test` to a local upstream answers a request with `Host: a.test` on the HTTP port; a second push removes it (404); `ssl` routes ask the ACME manager (a fake `Issuer`) for the domain, a `dns-*` resolver is treated as HTTP-01.
  - `usage_of_flags` lives in Task 5; none here.
- [ ] **Step 2: Implement** following `internal/agent/agent.go`. `run`: ensure the network (warning on failure, as Go), build `ProxyShared` (a `Meter` nobody reads), load `agent-routes.json` or start empty, start the proxy and the ACME manager with `acme_json = <data>/traefik/acme.json` as `AppState::start_proxy` does (read `api/apply.rs`, do not edit it), then run the tunnel agent with targets `docker` → `docker.dial()` and `agent` → one end of `tokio::io::duplex` served by `hyper::server::conn::http1` over the router; `metrics` is not offered. Applying routes is the same swap as `apply_now`: `RouteTable::build`, store in `shared.table`, send the wanted certificates on the watch channel. Writes to `agent-routes.json` go through a temp file and rename.
- [ ] **Step 3: Check by reading** that a failed push never leaves a half-applied table, that nothing from `/routes` is logged, and that the agent never serves the panel's token or data.
- [ ] **Step 4:** Commit: `Rust port: agent`.

---

### Task 5: Self-update, the remaining subcommands and the image

**Files:**
- Create: `rs/src/selfupdate.rs`, `rs/src/docker/recreate.rs`, `rs/src/commands.rs`, `rs/tests/{selfupdate,update_api,commands}.rs`
- Modify: `rs/src/docker/mod.rs` (one `mod recreate;`), `rs/src/api/update.rs`, `rs/src/api/session.rs` (`LoginInput`), `rs/src/main.rs`, `rs/Dockerfile`

**Interfaces:**
- Consumes: Task 1's `cli::{Flags, deploy}`, `VERSION`, `AppState.updater`; Task 4's `agent::{Config, run}`; `backup::{Snapshot, create}`, `Store::snapshot`, `api::two_factor::reset_2fa`, `check_password_blocking`.
- Produces `Docker::{inspect_full(id) -> Result<ContainerInspectResponse, Error>, rename_container(id, name), remove_container_keep_volumes(id)` (force, `v=false`, a missing container is `Ok`)`, clone_container(old: &ContainerInspectResponse, name: &str, image: &str) -> Result<String, Error>, wait_healthy(id, timeout: Duration)}` in `recreate.rs`.
- Produces `selfupdate::{Updater::new(docker: Option<Docker>, store: Arc<Store>, data_dir: PathBuf, version: &str, socket: String) -> Updater, with_api(self, base: String) -> Updater, latest(&self) -> Result<Release>, info(&self) -> Info, start(&self) -> Result<(), StartError>, cleanup(&self), Release { version, url, notes }, Info {…}, StartError::{Busy, Other(String)}, newer(current, latest) -> bool, target_image(reference, version) -> Option<String>, helper(docker: &Docker, target: &str, image: &str) -> anyhow::Result<()>, REPO, REASON_*}`; `Info` JSON as Go (`current, latest, available, can_update, reason` omitted when empty, `state`, `error` omitted when empty).
- Produces `commands::{log_level() -> tracing::Level, healthcheck(listen: &str) -> i32, reset_2fa(args: &[String]) -> i32, agent(args: &[String]) -> i32, self_update(args: &[String]) -> i32, loopback(addr: &str) -> String}` and `/api/system/update` `GET` and `POST {password}`.

- [ ] **Step 1: Tests.**
  - `selfupdate.rs` units port `TestNewer`, `TestTargetImage` (`:latest` and untagged → `:latest`, a version tag → the new version, `:edge`, a digest and `repo@sha256:…` → `None`); `latest_from_github` ports `TestLatestFromGitHub` against a local server (`v` stripped, cached an hour, 10 s timeout, a non-200 → `GitHub responded <status line>`).
  - `rs/tests/selfupdate.rs` against `tests/common/fake_docker.rs`: `plan_reasons` (dev version → `dev_version`; no Docker or hostname → `not_in_docker`; pinned tag → `pinned_tag`; socket not mounted and not `tcp://` → `no_socket`; `can_update` only when all pass and a newer release exists); `start_backs_up_pulls_and_launches_the_helper` (states `backup` → `pulling` → `restarting`; `pre-update.tar.gz` exists and the temp file does not; the helper is created with name `dockfly-updater`, label `dockfly.role=updater`, command `self-update <id> <image>`, the socket bind or `DOCKFLY_DOCKER_SOCKET=tcp://…` and the network for the tcp case, and started); `start_twice_is_busy`; `failed_pull_sets_failed_state`; `cleanup_reports_a_failed_helper` (exit code ≠ 0 → state `failed` with `the update failed and rolled back to the previous version: <last log line>`, helper removed).
  - `clone_*`: the create body captured from the fake keeps volumes, ports, networks, env, restart policy, labels except `org.opencontainers.image.*`; drops `Hostname` equal to the short id; adds an anonymous `VOLUME` as a `Mounts` entry; drops the short id from aliases; keeps `IPAMConfig`, `Links`, `DriverOpts`.
  - `helper_updates_and_removes_the_old_one`; `helper_rolls_back_when_*` for each of stop fails (nothing renamed), rename fails (old restarted), create fails, start fails, the new container stops (exit code in the message), unhealthy, and a 3-minute timeout (paused clock): the old container is renamed back, started, the new one removed, and the error mentions the cause; `wait_healthy` returns at once for a running container with no healthcheck.
  - `rs/tests/update_api.rs`: `GET /system/update` returns Go's JSON for a viewer; `POST` without or with a wrong password → 403 `wrong_password`, busy → 409 `update_in_progress`, a refusal → 400 `update_failed` with `{detail}`, success → 202 with the info; a viewer or deployer gets 403 `role_forbidden`.
  - `rs/tests/commands.rs`: `healthcheck_ok_and_failing` (0 for a 200 on `/api/setup`, 1 otherwise or when nothing listens, 3 s bound), `loopback(":81") == "127.0.0.1:81"`, `log_level` (`DEBUG`, `warn`, `nonsense` → info), `reset_2fa_usage_and_messages` (no argument → usage, exit 2; unknown email → `error: …`, exit 1; success → `Two-step verification disabled for <email>.`), `agent_usage` (missing `--join`/`--token` → Go's two-line usage, exit 2; `http://` without `--insecure` → `the panel address must start with https:// (or add --insecure, for local network testing only)`, exit 2; flags and environment variables both work), `self_update_usage` (wrong arity → exit 2), and in `session.rs` `login_accepts_name_and_setup_token` (a login body with both fields is not a 400).
- [ ] **Step 2: Implement** following `selfupdate.go` and `recreate.go`. `clone_container` serializes the inspected `Config` and `HostConfig` to `serde_json::Value`, applies Go's edits, and deserializes into bollard's create body (both use Docker's PascalCase names). The pre-update backup is `Store::snapshot` + `backup::create` into `pre-update.tar.gz.tmp` (0600) then rename, as the `backup` subcommand does. `main.rs` dispatches `healthcheck`, `reset-2fa`, `deploy`, `agent`, `self-update`, `backup`/`restore`, `egress` before any configuration; the logger honours `DOCKFLY_LOG_LEVEL`; `agent` builds `agent::Config` from the flags and `DOCKFLY_*` (`DOCKFLY_TRAEFIK_BIN`, `DOCKFLY_TRAEFIK_LOG_LEVEL` warn and are ignored, `DOCKFLY_TRAEFIK=off` means `proxy: false`), a SIGINT/SIGTERM cancels the token. The server also starts `updater.cleanup()` in the background after `prepare`. `rs/Dockerfile`: `ARG DOCKFLY_VERSION=dev` and `ENV DOCKFLY_VERSION=$DOCKFLY_VERSION` before `cargo build` in the build stage, and `HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/usr/local/bin/dockfly", "healthcheck"]` before the entrypoint.
- [ ] **Step 3: Check by reading** that every rollback path in `helper` restores the old container's name and state, that the updater never holds its mutex across an `.await`, and that `ENTRYPOINT` and the healthcheck path match Decision 6.
- [ ] **Step 4:** Commit: `Rust port: self-update, subcommands and image healthcheck`.

---

### Task 6: MCP

**Files:**
- Modify: `rs/src/api/mcp.rs`
- Test: `rs/tests/mcp.rs`, units in `api/mcp.rs`

**Interfaces:**
- Consumes: Task 1's `AppState.mcp_api`, `mcp::route()` mount; the token lookup, `required_role`, `effective_role` and `role_rank` of `api/auth_layer.rs`; `rate_limit::Failures`; `st.apps.log_path`, `st.builds.log_path`; the app input field list of `api/apps.rs`.
- Produces `mcp::route() -> Router<AppState>` mounting `any(handle)` on `/mcp`, `/mcp/` and `/mcp/{*rest}`; `pub(crate) async fn guarded<F: Future<Output = Result<Value, ToolError>>>(f: F) -> Result<Value, ToolError>` (a panic becomes `ToolError::Internal`); the 11 tools of Go with the same names and descriptions: `list_apps`, `get_app`, `list_git_connections`, `list_sites`, `create_app`, `deploy_app`, `rollback_app`, `build_site`, `get_deployment`, `get_build`, `set_env`.

- [ ] **Step 1: Tests** in `rs/tests/mcp.rs`, with raw JSON-RPC over `POST /mcp` (no client crate):
  - `mcp_flow` ports `TestMCP`: no token → 401; `initialize` answers `serverInfo.name == "dockfly"`, the instructions text and the client's protocol version; `tools/list` has 11 tools each with `inputSchema` and `annotations.title` (read-only ones `readOnlyHint: true`); `create_app` works for a deployer and a bad name comes back `isError: true` with the API's message; `set_env` returns exactly `{"variables":["B","C"]}`; the stored env matches; the app is otherwise unchanged; an unknown deployment is an error; a viewer reads and is refused on `create_app`, `deploy_app`, `set_env`.
  - `cookie_alone_is_refused`, `unauthenticated_matrix` (`/mcp`, `/mcp/`, `/mcp/x`, `/mcp?token=<valid>` × POST/GET/DELETE/PUT × the ten bad-credential shapes of `TestMCPAttacks`, each from its own client IP → 401).
  - `smuggled_authorization`: two `Authorization` headers (viewer first, deployer second) cannot create an app; a bad first one → 401. Both the gate and the in-process call read the **first** header.
  - `no_tool_leaks_values` (variables never in an answer, error or listing, for viewer and deployer); `set_env_changes_only_the_variables` (`updated_at` aside, the app JSON is equal before and after, including the connection id); `viewer_cannot_write` for the five writing tools; `deployer_cannot_link_a_repo`.
  - `hostile_bodies`: the 26 bodies of `TestMCPAttacks` (empty, `{`, `null`, `[]`, a batch, unknown method, missing params, wrong types, `1.5`, `1e30`, negative and `i64::MAX` ids, extra fields, injection-looking names and images, a docker-socket volume, `server_id: 999`, 5,000-deep nesting): none answers 5xx, none creates the app it names, none contains `token_hash` or `password`; 5 MiB → 413; the server still lists apps afterwards.
  - `parallel_set_env`: 20 concurrent calls on an app with 2 variables leave 22. `revoked_token_stops_at_once`.
  - `bad_tokens_are_limited` ports `TestMCPLimitsBadTokens` (valid calls never count; 10 bad ones → 401 each, the 11th → 429 with `Retry-After`, then a valid token from that IP → 429).
  - `panic_in_a_tool_is_an_error` (unit on `guarded`), `notifications_get_202`, `get_and_delete_are_405_with_a_token`.
- [ ] **Step 2: Implement** following `mcp.go`. Handler order: rate-limit check by client IP → first-`Authorization` token check (failures counted) → `POST` only → body ≤ 1 MiB → JSON-RPC dispatch. A tool that calls the API builds a request for the router in `mcp_api` with the same first `Authorization` header, `Content-Type: application/json` and the caller's `ConnectInfo`/client-IP extensions, and sends it through `TowerToHyperService` (`hyper::service::Service::call`); status ≥ 400 becomes `isError` with the API's `error` text or the status reason. `get_deployment`/`get_build` first run the role check Go's `allow` does, then return `{"status": <row>, "log": <last 16 KiB or "">}`. `set_env` holds one `tokio::sync::Mutex` across read-merge-write and sends back only the app fields `PUT /apps/{id}` accepts, with `connection_id` taken from `git_connection_id`. Tool schemas are `serde_json::json!` literals; `create_app` requires `name` and `source`.
- [ ] **Step 3: Check by reading** that the 413 and the 401 come before any JSON parsing, that no API error body is passed through unfiltered beyond its `error` field, and that `mcp_api` is set exactly once.
- [ ] **Step 4:** Commit: `Rust port: MCP endpoint`.

---

### Task 7: Docs, roadmap and the final-verification list

**Files:**
- Modify: `rs/README.md`, `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md`

- [ ] **Step 1: README.** Phase 6 in the summary and the command table (`agent`, `deploy`, `self-update`, `healthcheck`, `reset-2fa`, `DOCKFLY_LOG_LEVEL`); drop every "waits for phase 6" line. Known differences: the route-push protocol and the mixed-fleet matrix of Decision 1; agents are HTTP-01 only (Decision 4); `traefik_running` key; `DOCKFLY_TRAEFIK*` ignored on agents; MCP is hand-written (protocol versions answered, a 1 MiB body limit, schemas written by hand); Compose stays main-server only; agent token flows and the CLI as Go.
- [ ] **Step 2: Roadmap.** Replace the "Phase 6" carried lines with "done in phase 6". Add **Carried from phase 6** for the release: switch the root `Dockerfile` to the Rust build (static musl on `scratch`, amd64 and arm64), publish `:latest`, delete the Go code, rename the panel's "Traefik" wording, and the VETO outcomes.
- [ ] **Step 3: Final verification**, phase 6 part, appended to item 7 of the roadmap, in this order:
  1. Build, `cargo test`, clippy with phases 1–5; commit the updated `Cargo.lock`. Fix wave first, from the phase 6 review.
  2. Tunnel parity: a **Go agent** (v0.9.0, Traefik inside) against the Rust panel on a second host or VM: it connects, `GET /servers` shows it online, an image app deploys on it, stats and probe work, route pushes warn once, the app keeps serving with the agent's last Traefik config; then the Rust agent against the Rust panel: the same plus routes with a real certificate over HTTP-01 (Let's Encrypt staging), a `dns-*` route, a panel restart and an agent restart with the panel down (routes persist).
  3. Mixed: Rust agent against a Go panel (connects, Docker works, `PUT /dynamic` refused with the 501 text).
  4. Remote monitors: stop the agent container → `server_down`; start → `server_up`; stop an app container on the remote → `container_down`.
  5. Self-update: a Go panel updates itself to the Rust image from the panel (backup, pull, helper, health); the reverse (Rust to a Go tag); a forced unhealthy image rolls back; `docker run <rust image> healthcheck` and the image's `HEALTHCHECK` report healthy.
  6. CLI: `dockfly deploy` of a real `dist/` against the Rust panel (also over HTTPS through the proxy); `dockfly reset-2fa` on a user with 2FA; `DOCKFLY_LOG_LEVEL=debug`.
  7. MCP: a real MCP client (Claude Code or the inspector) connects with an API token, lists the 11 tools, creates an app, deploys, reads the log, sets a variable.
  8. Panel walk: Servers page (add, command, token rotation, delete, stats, disconnected state), the update banner, an app on a remote server (deploy, logs, console through the tunnel, stats, stop/start).
  9. Measurements: the "Rust phase 6" column (binary, image, idle RSS of the panel and of the agent), RSS of the agent proxying a 1 GiB download, a Docker log stream over the tunnel.
  10. Then the roadmap's pre-release list (arm64 image, Pebble, the Dockerfile switch).
- [ ] **Step 4:** Commit: `Rust port: phase 6 docs`.

---

## What phase 6 leaves

- The release: the Dockerfile switch, publishing, deleting the Go code and the final verification above.
