# Rust port: roadmap

Port the Dockfly backend (Go, ~23,000 lines in `internal/` and `cmd/`, ~8,000 lines of tests) to Rust. The React frontend in `web/` and the HTTP API stay as they are.

## Decisions

- **Stack:** axum 0.8, tokio, SeaORM 2.0 (SQLite only), bollard 0.22, tracing. No web framework on top (the Laravel Rust spike measured 23–34 MB for two endpoints; plain libraries measured 2.9 MB).
- **Database:** SQLite only for now. PostgreSQL and MySQL, which the Go version supports, are dropped until someone asks for them.
- **Existing installations upgrade in place:** the Rust binary opens the same `dockfly.db`, `secret.key` and `encryption.key` the Go version wrote. It reuses the SQL files in `internal/store/migrations/` and the same `schema_migrations` bookkeeping, so it applies only migrations Go has not.
- **The Go code is the spec.** Each phase ports a set of Go packages together with their tests. A Go test becomes a Rust test with the same inputs and assertions. Error codes and JSON shapes stay byte-compatible, because the frontend and the MCP clients read them.
- **Where:** the crate lives in `rs/` on the `port/rust` branch. Go keeps working on `main` until the Rust binary reaches parity, then the Dockerfile switches.
- **No Traefik.** Phase 2 replaces Traefik with an in-process Pingora proxy (rustls, instant-acme for Let's Encrypt). Go's generated Traefik config is the behavioral spec. Existing `acme.json` certificates are imported on first start.

## Phases

Each phase is its own plan, written when the previous one is done, and ends with a working binary.

| # | Phase | Go packages | Lines (code / tests) |
|---|---|---|---|
| 1 | Foundation: store, migrations, secrets, auth, setup, login, 2FA, users, invites, API tokens, frontend serving | `store` (core), `secrets`, `auth`, `api` (server, middleware, errors, users, two_factor, tokens) | ~2,000 / ~900 |
| 2 | Proxy hosts, redirects, streams, access lists, certificates, served by an in-process Pingora proxy with ACME (replaces Traefik) | `routing`, `traefik`, `api` (proxy_hosts, access_lists, certificates, locations) | ~2,500 / ~900 |
| 3 | Static sites, git providers, OAuth, webhooks, previews | `pages`, `gitprovider`, `gitauth`, `api` (sites, git, oauth, webhooks, previews) | ~3,500 / ~1,700 |
| 4 | Apps: Docker, builder, egress, console, jobs, usage, database backups | `docker`, `dockerproxy`, `apps`, `builder`, `egress`, `dbbackup`, `probe`, `api` (apps, db_backups) | ~5,500 / ~1,400 |
| 5 | Backups, object storage, notifications, traffic, monitors | `backup`, `objstore`, `notify`, `traffic`, `sysinfo`, `api` (backup, notifications, monitors) | ~2,500 / ~1,000 |
| 6 | Multi-server, self-update, CLI, MCP | `tunnel`, `agent`, `selfupdate`, `cli`, `cmd/dockfly`, `api` (servers, mcp) | ~3,500 / ~800 |

The former phase 7 (the proxy) was merged into phase 2.

Phase 6 is written (`rs/`, never compiled). After phase 6: switch the Dockerfile to the Rust binary (static musl on `scratch`, amd64 + arm64), release, and delete the Go code.

## Carried from phase 6

Phase 6's code is written (`rs/`) and was never compiled or run; everything waits for the final verification below. Needs the user's approval before each step:

- **Release:** switch the root `Dockerfile` to the Rust build (static musl on `scratch`, amd64 and arm64); publish `:latest` (self-update assumes `oswaldohuillca/dockfly:latest`); CI passes `--build-arg DOCKFLY_VERSION=…` (Go's was `VERSION`); delete the Go code; rename the panel's "Traefik" wording.
- **Rulings:** route pushes are JSON `PUT /routes` (mixed Go/Rust fleets lose route updates during the cutover: upgrade the panel, then the agents); no new dependencies (MCP and its JSON-RPC are hand-written); agent certificates are HTTP-01 only; self-update keeps Go's helper contract; the agent keeps `traefik_running` in `/info` and ignores `DOCKFLY_TRAEFIK_*` with a warning.
- **Notes for the final review:** `Info` has no `Serialize` (chrono lacks the serde feature); `serve_control` 200 flush; `agent_call` errors over 1 MiB (Go truncated) and lacks `ready()`; a push counts as success on any 2xx (Go: 204); agent routes sit under `json_only`/`cross_origin`; the agent refuses more pushes than Go (duplicate names, unknown resolver or middleware); `docker_for` returns None for a `server_id` app with no remote; `Retry-After` 900 vs Go's 60; the MCP gate does not record a token's last use and ignores `Accept`/`Content-Type`; `/system/update` has no `update_unavailable` and has its own limiter; the helper restarts the old container if `stop` fails; the `agent` command needs the Docker socket.
- **Known differences:** listed in `rs/README.md`.

## Carried from phase 5

Phase 5's code is written (`rs/`) and was never compiled or run; everything waits for the final verification below.

- **Phase 6:** done in phase 6 (remote monitors, `server_down`/`server_up`, `/servers/{id}/stats`).
- **Before release:** the meter's single lock under load (measure requests per second against phase 4).
- **Rulings:** no S3 crate (SigV4 on hmac/sha2/reqwest); SMTP hand-written over tokio-rustls; traffic from in-process counters; S3 redirects not followed; reqwest keeps the env proxy (the link-local filter does not apply behind `HTTP(S)_PROXY`); webhook URLs unrestricted as in Go; a viewer can read `GET /backup-storage` (masked), as in Go.
- **Known differences:** listed in `rs/README.md`.

## Carried from phase 3

Phase 3's code is written (`rs/`; 446 tests passed at one point, but the tests added in d3df61a and e2750a3 and in the final fix wave have never run). Its parity run against Go and its measurements wait for the final verification below.

- **Phase 4:** a `ContainerBuild` implementation, passed to `BuilderConfig` (repack, script, cache volume, egress, `DOCKFLY_BUILD_MEMORY_MB`/`_CPUS`/`_EGRESS`); `ContainerBuild::build` must return by itself after a cancel or timeout; the free-disk check looks only at `/data`. The four Docker builder tests and the egress proxy tests. App domains in `check_domains`; app pushes from the GitHub App webhook and `/hooks/{provider}/apps/{id}` (always 401 today); the full apps model behind `app_names_using_connections`; the `/api/apps` assertion of `TestDeployerCannotLinkRepos`.
- **Parked, same as Go:** a token overwritten when an account reconnects during a refresh; the routing check reads the site before the body; the upload spool recreates a deleted site's folder.
- **Parked:** a final build write that fails 5 times leaves the row until a restart; the settings writes are not one transaction; the rate limiter scans its whole map past 4096 IPs (CPU only); the `webhook_body_limit` test uses `tokio::time::pause` with a real pool and may be flaky.
- **Phase 4:** shutdown does not wait for running builds; give the build manager a cancel token and await it in `main` within the grace period.
- **Phase 4/5:** `Hooks::{publish, status_url, on_finish}` have no time limit, and with one worker a hung one stops the queue: bound every network call made there.
- **Phase 5:** `Hooks::on_finish` (build notifications, `TestBuildFailureIsNotified`); `acme-account.json` in the backup.
- **Phase 6:** done in phase 6 (`dockfly deploy`, MCP deploy, `healthcheck`).
- **Before release:** HTTP/2 request bodies have no read limit (needs a cap per IP); Pebble and arm64 are still untested; drop `rs/vendor/pingora-proxy` when a release after 0.9.1 has the fix.
- **Known differences:** listed in `rs/README.md` (git providers, OAuth, webhooks, uploads, builds, static server).
- **User decisions still open:**
  - The CSP (`script-src 'self'`) blocks the inline script of the OAuth result page, in Go too: the popup neither closes nor notifies the panel. A hash can't cover it as it is (it holds the message); it needs a nonce or a static script that reads the message from the page.
  - A site may own a domain under the preview domain, and then its access list can be skipped. Recommendation: refuse such domains.
  - Changing the public URL does not move the webhooks already created in repositories; only unlink and link does.
  - A cancel or timeout during publishing leaves the site live while the build shows as canceled or failed (as in Go).

## Carried from phase 4

Phase 4's code is written (`rs/`) and was never compiled or run (no cargo, tests, Docker or Go while writing); everything waits for the final verification below.

- **Phase 5:** S3 in `objstore`, `/backup-storage` and the storage half of `TestBackupStorageSettings` (until then a Go install set to S3 gets failing database backups); notifications for app deploys, failed jobs and failed backups (the hooks exist as no-ops); `sysinfo` and `TestResourceWatch`; builder `on_finish`.
- **Phase 6:** done in phase 6 (remote Docker over the tunnel, self-update, MCP tools).
- **Before release:** binary and image size with bollard (glibc and musl); `serde_yaml` is deprecated upstream.
- **Parked, same as Go:** the egress proxy reaches the host's public IP and any CONNECT port; builds share the `dockfly-build` network; the cache helper runs on the default bridge; a volume cut mid-chown is reused; the dial budget is serial; trailers are dropped; a restore's stderr (up to 4 KiB) can quote dump rows to the admin; Go's JSON decoder matches field names case-insensitively and serde does not.
- **Known differences:** listed in `rs/README.md`.

## User decisions pending (phase 4)

- **Bind mounts and symlinks in compose apps.** The Docker proxy checks binds by path, and a symlink or an absolute bind can still reach the host. A: refuse absolute binds. B: allow only listed roots. C: as Go (open). Go v0.9.0 has the hole.
- **BuildKit in compose builds.** Compose helpers build with `DOCKER_BUILDKIT=0` so `/session` and `/grpc` stay refused (BuildKit grants `network.host` by default). Dockerfiles with BuildKit-only syntax (`RUN --mount`, heredocs) fail in compose apps. Keep, or allow BuildKit with a narrower proxy?
- **Go v0.9.x proxy holes in production.** The Docker proxy escapes closed in the port (see the README) are open in Go v0.9.0 (names with `/`, volume driver options, top-level HostConfig keys, and the rest). Patch the Go proxy before the Rust release, or wait for it.
- **Compose without the proxy.** `DOCKFLY_COMPOSE_PROXY=0` (or Dockerfly outside Docker) mounts the host's Docker socket into compose helpers, with a log warning, as in Go: full root for them.

## Final verification (after all phases are written)

Postponed on 2026-12-21: no compiling or testing until every phase of the port is written. Then, in this order:

1. **Phase 3 parity** (Task 14 steps 1–3 of `2026-12-21-rust-port-3-sites-git.md`): start Go and Rust on two copies of `go-v0.9.0-sites`, with `fake-git-server.py` behind both, Docker absent and both proxies off. Compare status, JSON and relevant headers for every GET in scope as admin, deployer and viewer; the same writes on both (site create, update, delete, uploads as folder and zip, activate, link, manual build, signed push, preview push and branch deletion, settings, deploy hook); each error case of Tasks 10–13; the static servers with `pages-spec/cases.json`. Fix or list every difference.
2. **Downgrade:** Go on the data directory Rust wrote: sites, previews, accounts and builds list the same and a new upload works (also phase 1's pending downgrade check).
3. **Recorded regression:** `rs/tests/sites_compat.rs`, Rust on `go-v0.9.0-sites` against the JSON answers recorded from Go, stored next to the fixture.
4. **Panel walk** with the real frontend: the proxy pages left from phase 2 (hosts, redirects, streams, access lists, certificates), then create a site, upload a folder, roll back, link a repository from the fake server, watch a build log, open a preview; note what the OAuth popup does under the CSP.
5. **Measurements:** the "Rust phase 3" column of `rs/README.md` (binary glibc and musl, image, idle RSS), RSS after a 100 MiB zip upload, requests per second for one small file through the proxy against Go. Builds one at a time, at most 4 cargo jobs, watching free memory and disk.
6. **Phase 3 leftovers to check on the first build:** `a_failed_read_never_publishes_a_preview_as_production` also passes on the old code (activation fails on the renamed table too); make only the read fail. A possible unused `public_url` in `sync_github_webhooks`. If `apply` fails in `remove_deployment`, the files of a preview deployment stay.
   **Phase 4 part** (apps on Docker; needs a real Docker):
   1. Build, `cargo test`, clippy; fix everything; commit the updated `Cargo.lock`. Fix wave first (last item, before the build): refuse deleting Dockfly's images by ID, short ID or digest (inspect `/images/{name}/json` and refuse if any RepoTag is Dockfly's), plus the `check_images` wording and the missing ownership check on `DELETE /images`.
   2. `DOCKFLY_DOCKER_TESTS=1 cargo test` on a host with Docker: the gated builder, apps, compose and database tests. Run `store_apps` first.
   3. Parity against Go with a real Docker, one binary at a time (both would fight over the same container names): on copies of one data directory, Go creates an image app with a volume, a git app from `fake-git-server.py`, a compose app, jobs and a backup policy; then compare as admin, deployer and viewer every apps GET, each error case of Task 7, and the deploy log lines of one deploy of each kind.
   4. Upgrade with running containers: Go deploys the three apps, Rust starts on that directory; they keep serving through Rust's proxy, stop/start/restart/logs/exec/stats/backup work, and a Rust deploy replaces the Go container with no failed request (a load loop during the switch). Downgrade: Go on the directory Rust wrote lists and manages the same apps.
   5. Egress from a real build: `curl` to `169.254.169.254`, the host's IP and a LAN address fails with 403; a public HTTPS URL works; `docker run <rust image> egress` starts on `scratch`.
   6. Compose through the proxy: a project with `privileged: true`, `/var/run/docker.sock` mounted, or another app's volume fails with the proxy's message in the deploy log; a normal one deploys.
   7. Panel walk: apps (create each kind, deploy log, logs, stats, console, jobs, backups, rollback, delete with data) and the container picker of proxy hosts.
   8. Measurements: the "Rust phase 4" column (binary glibc and musl, image, idle RSS with Docker present), RSS during a deploy log stream and a 1 GiB backup download.
   9. First code change after the build: let the Docker proxy allow a plain pull of a protected name (`docker:cli`, `oven/bun:1`) when `fromImage`+`tag` equal it exactly, `fromSrc` and `repo` are empty, `fromImage` has no `@` and `platform` is empty — today such compose services can't pull it. Decide whether site builds fail instead of falling back to a local copy when the pull fails.
   10. Parked checks: tests that don't discriminate (`cancel_while_copying_the_output`: the fake stalls before the body, so nothing covers a cancel mid-extraction; check the rest of the gated tests the same way); `deploy_times_out_waiting_for_health` on a paused clock (bollard's 15 s timeout and sqlx timers could fire; `tokio` needs the `test-util` feature); bollard's missing `Warning` key (check what a response without it does); Docker bodies on the short handle have no overall timeout (Go bounds the whole request) and a `RequestTimeoutError` shows bollard's own text; and every behaviour recalled from moby's source and not checked (restart-policy text, tag semantics, form and `HostConfig` handling on Docker 20.10) against a real Docker.
7. **Phase 5 part** (backups, S3, notifications, traffic), then the same checks for phase 6, the full suite, clippy, and the image from `rs/Dockerfile`:
   1. Build, `cargo test`, clippy with phases 1–4; commit the updated `Cargo.lock`. Fix wave first, from the phase 5 reviews:
      - `scrypt`, `pbkdf2` and `salsa20` are not in `~/.cache/dockfly-rs-cargo`: run `cargo fetch` online before the first build.
      - Tasks 1–2: drop the redundant meter line at `tests/proxy_behavior.rs:1045`; check the `s4xx` column name against the migration; a proxy comment; refuse `.` and `..` segments in S3 keys; pin the redirect error text; `record()` without a per-request allocation; `Authorization` set as sensitive; `statvfs` in `spawn_blocking`; `loadavg` per field.
      - Task 3: config parse drops nulls and lowercases keys (Go parity); record the send result outside the 60 s fan-out timeout; test the dispatcher's 30 s through an email channel; test the STARTTLS buffered-data guard; `read_reply` on a short line; cache the platform verifier `ClientConfig`; normalize a lone CR in the email message; drop the unused `Sender` import in `tests/notify.rs`.
      - Task 6 (priority): parse the stored `StorageConfig` leniently (no `deny_unknown_fields`, an empty type means local, null fields mean `""`), otherwise one extra field breaks every backup; the `proxy_meters` test breaks at 5 and must assert its setup; a final collect on shutdown; `JsonBody(mut input)`.
      - Task 4 (parked): the archive's end drain; the `apply_pending` resume edge; duplicated code.
      - Tests: `scrypt` opt-level for debug tests (`[profile.dev.package.scrypt] opt-level = 3`); the paused-clock sqlx test in `slow_channel_is_bounded` (sqlx timers may fire on a paused clock); the `backup_endpoints` test uses exactly the 10 limiter slots and breaks if login's limit changes.
   2. Backups across versions: Go v0.9.0 downloads a backup (plain and with a password), Rust restores both through the panel and through `dockfly restore`; Rust downloads both kinds and Go restores them; check that Go ignores the extra `acme-account.json`; sites, apps, users and certificates come back, `acme.json` is 0600.
   3. S3 against MinIO in Docker: storage settings (good and bad keys), a database backup, download, restore and delete; then the same Go-written `backup_storage` setting read by Rust.
   4. Notifications: webhook and Telegram API against local capture servers, email against Mailpit with `none`, `starttls` and `tls`; a Discord/Slack webhook only if the user supplies one. A failed site build, a failed deploy, a failed job, a failed backup, a stopped container behind a proxy host, a certificate error.
   5. Traffic: a load run (`oha` or `hey`) against a proxy host, a site and an app; the panel's charts and lists show the counts exactly and plausible p50/p95; requests per second against phase 4's number (the meter's lock).
   6. Panel walk: settings (backup download and restore, with password), notifications page (create each kind, test, edit with masked secrets), backup storage page, traffic charts.
   7. Measurements: the "Rust phase 5" column (binary, image, idle RSS).
8. **Phase 6 part** (multi-server, self-update, CLI, MCP; needs a second host or VM, a real Docker and Let's Encrypt staging), then the full suite, clippy, and the image from `rs/Dockerfile`:
   1. Build, `cargo test`, clippy with phases 1–5; commit the updated `Cargo.lock`. Fix wave first, from the phase 6 review (the notes in "Carried from phase 6").
   2. Tunnel parity: a **Go agent** (v0.9.0, Traefik inside) against the Rust panel on a second host or VM: it connects, `GET /servers` shows it online, an image app deploys on it, stats and probe work, route pushes warn once, the app keeps serving with the agent's last Traefik config; then the Rust agent against the Rust panel: the same plus routes with a real certificate over HTTP-01 (Let's Encrypt staging), a `dns-*` route, a panel restart and an agent restart with the panel down (routes persist).
   3. Mixed: Rust agent against a Go panel (connects, Docker works, `PUT /dynamic` refused with the 501 text).
   4. Remote monitors: stop the agent container, then `server_down`; start it, then `server_up`; stop an app container on the remote, then `container_down`.
   5. Self-update: a Go panel updates itself to the Rust image from the panel (backup, pull, helper, health); the reverse (Rust to a Go tag); a forced unhealthy image rolls back; `docker run <rust image> healthcheck` and the image's `HEALTHCHECK` report healthy.
   6. CLI: `dockfly deploy` of a real `dist/` against the Rust panel (also over HTTPS through the proxy); `dockfly reset-2fa` on a user with 2FA; `DOCKFLY_LOG_LEVEL=debug`.
   7. MCP: a real MCP client (Claude Code or the inspector) connects with an API token, lists the 11 tools, creates an app, deploys, reads the log, sets a variable.
   8. Panel walk: Servers page (add, command, token rotation, delete, stats, disconnected state), the update banner, an app on a remote server (deploy, logs, console through the tunnel, stats, stop/start).
   9. Measurements: the "Rust phase 6" column (binary, image, idle RSS of the panel and of the agent), RSS of the agent proxying a 1 GiB download, a Docker log stream over the tunnel.
   10. Then the pre-release list below, **each step with the user's approval:** the arm64 image, Pebble, the Dockerfile switch to the Rust binary, the release (`:latest`, CI's `DOCKFLY_VERSION`), and deleting the Go code.

## Carried from phase 2

Phase 2 is done (`rs/`, 244 tests; Go v0.9.0 and Rust answer the same JSON on the proxy fixture). Items left for later phases:

- **Phase 3:** sites, apps and previews in the routing snapshot (filled empty today); `check_domains`, `/certificates` and access-list usage must also look at sites; the static table.
- **Phase 4:** the same for apps; Docker reachability for `docker` targets, `/docker/containers` (a stub today), stream `published` (`null` today), `docker_available` (`false` today).
- **Phase 5:** traffic metrics (in-process counters replace Traefik's Prometheus entrypoint), certificate-error notifications, `acme-account.json` in the backup (Go's backup has no such file).
- **Phase 6:** done in phase 6 (route pushes, the agent's proxy, `healthcheck`).
- **Frontend wording:** the panel header still says "Traefik".
- **Before release:** a limit on connections per client IP (an open HTTP/2 request body has no read limit); try `panic = "abort"` and `cargo bloat` for size; release note that DNS providers outside the nine in the catalog can't renew.
- **Pending from phase 2:** the ACME end-to-end run against Pebble and the arm64 image build. The browser walk of the proxy pages joins phase 3's panel check.

## Carried from phase 1

Phase 1 is done (`rs/`, 69 tests). Items left for later phases:

- **Phase 2:** the session cookie name and `Secure` flag must follow the Traefik supervisor as in Go (`sessionCookieName`/`cookieSecure`); today they follow `X-Forwarded-Proto` (`shortcut:` comment in `rs/src/api/session.rs`). Rename `secrets::Box` before it spreads. Decide trailing-slash routes once (chi accepts `/x/`; likely a NormalizePath layer). Every new time column uses `GoTime`.
- **Phase 6:** `reset-2fa` and `DOCKFLY_LOG_LEVEL` done in phase 6. `LoginInput` should accept `name`/`setup_token` like Go if the CLI or MCP sends them (check).
- **Before the Dockerfile switch:** run Go v0.9.0 once against a fixture copy that Rust has written to (downgrade check); build and test the arm64 image; CI must build `web/dist` before `cargo test`.
- **Known differences kept:** idle keep-alive connections close after 10 s (Go: 2 min); DB errors on session lookup answer 500 (Go: 401); `JsonBody` is stricter than Go's decoder (case-sensitive names, no trailing data, no `null` strings); no `X-RateLimit-*` headers.
