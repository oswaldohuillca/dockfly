# Rust port, phase 3: static sites, git providers, OAuth, webhooks and previews — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Rust binary hosts static sites: uploads, rollback, SPA, `_redirects`/`_headers`, branch previews, GitHub/GitLab accounts (token, GitHub App, GitLab OAuth), push webhooks, deploy hooks and the build queue. A Go data directory with sites and git accounts keeps working. Builds that need a container fail with Go's own "Docker is unavailable" message until phase 4.

**Architecture:** `pages` stores deployments in Go's folder layout and serves them from an in-process HTTP server on `DOCKFLY_STATIC_ADDR`, which the Pingora proxy already targets through `static_url`. `routing::build` also returns the static host table; `AppState::apply` swaps it before the proxy table. `gitprovider` talks to GitHub/GitLab over an SSRF-limited reqwest client, `gitauth` hands out valid credentials, and `builder` runs the queue with a `ContainerBuild` trait as the seam for phase 4.

**Tech Stack:** phases 1 and 2's stack plus zip, tar, flate2, rustix, ring, mime_guess, httpdate, percent-encoding, tokio-util, futures-util; axum `multipart`; reqwest `stream` and `form`.

**Spec:** `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md` (phase 3, "Carried from phase 2"). Behavior: `internal/pages`, `internal/gitprovider`, `internal/gitauth`, `internal/builder` (without the container part), `internal/egress` (`SafeTransport` only), `internal/api/{sites,git,webhooks,previews,oauth}.go`, the static table in `internal/routing/routing.go`, `internal/store/{sites,git}.go`, the site and builder parts of `cmd/dockfly/main.go`, and their tests.

## Global Constraints

- The Go code is the spec. Error codes, statuses and JSON shapes stay the same as Go; copy messages verbatim. Phase 1 and 2's known differences still apply.
- All cargo commands run as `./dev.sh cargo ...` from `rs/`, because cmake is not on the host. Each task ends with `./dev.sh cargo test` and `./dev.sh cargo clippy --all-targets -- -D warnings` green.
- Code, comments, docs and commits are in English. Commits have no co-author trailer and never use `git add -A`; stage files by name.
- Parallel implementers work in worktrees. Task 2 declares every module, `AppState` field and route mount, so later tasks add routes only inside their own module's `routes()`/`public_routes()` and never edit `rs/src/api/mod.rs`, `rs/src/lib.rs` or `rs/Cargo.toml`. If one of those must change, that is the implementer's own block only.
- Tests never contact GitHub, GitLab or Let's Encrypt; use local fake servers.
- Implementers do not edit `THIRD_PARTY_NOTICES`.
- TLS stays rustls with ring; no openssl (`./dev.sh cargo tree -i openssl-sys` finds nothing), no aws-lc.
- Every time column uses `GoTime`. JSON text columns hold Go's compact `json.Marshal` output in Go's field order; `null` reads as an empty list.
- Secrets (access, refresh and installation tokens, client secrets, private keys, webhook secrets, build env) never appear in a response or a log line. `Debug` is not derived on types holding an opened secret. The exceptions are Go's: `GET /sites/{id}/git/env` returns the env, and the deploy-hook endpoints return the hook token.
- Blocking work (archive extraction, tree deletion, opening files) runs in `spawn_blocking`.
- Out of scope: apps, Docker, build containers and cache volumes, the build egress proxy (phase 4), notifications and traffic (phase 5), MCP and CLI deploys (phase 6).

### On-disk layout (unchanged from Go)

| Path under `<data>` | Content |
|---|---|
| `sites/<siteID>/<deploymentID>/…` | One immutable deployment, directories 0755 and files 0644. Preview deployments sit in the same place. |
| `sites/<siteID>/.staging-<random>/` | A deployment being written (0700 until commit), then renamed to its ID. `.staging-<random>.hoist` is the temporary sibling used by hoisting; `.staging-upload-<random>.zip` is a spooled zip. |
| `builds/<buildID>.log` | Build log, at most 5 MiB, deleted after 30 days. |
| `dockfly.db` | `sites.active_deployment_id` is the active pointer: there is no symlink. A preview is `deployments.preview <> ''`; the served one is the highest ID per (site, preview). |

At startup everything named `.staging-*` in a site folder is deleted; a missing `sites/` is fine, any other error stops startup, as in Go.

## Decisions

- **Builder: port the Docker-free half now.** Pushes, deploy hooks, previews, commit statuses and most of Go's API tests go through the queue, and Go already defines what happens with no Docker: a site with no install and no build command is published straight from the repository, and any other build fails with `Docker is unavailable: mount /var/run/docker.sock to be able to run builds`. A stub API would have to be thrown away; this is final code. Phase 3 delivers the queue, restart recovery, supersede, cancel, timeout, disk check, logs, commit statuses, `publishSource` and log pruning.
- **The seam** is one trait, declared in Task 2:
  `#[async_trait] pub trait ContainerBuild: Send + Sync { async fn recover(&self); async fn build(&self, job: ContainerJob<'_>) -> anyhow::Result<()>; async fn clear_cache(&self, site_id: i64) -> anyhow::Result<()>; }` with `ContainerJob { site: &store::Site, build: &store::Build, commit: &Commit, provider: &dyn Provider, env: BTreeMap<String, String>, staging: &mut Staging, log: &mut CappedWriter, cancel: CancellationToken }`. The builder holds `Option<Arc<dyn ContainerBuild>>`, `None` in this phase. API answers with `None`: `POST /sites/{id}/builds` → 202 with a queued build that ends `failed` with the message above in `error` and the log; `DELETE /sites/{id}/cache` → 204. Phase 4 only passes `Some(…)` (repack, script, cache volume, egress, `DOCKFLY_BUILD_MEMORY_MB`/`_CPUS`/`_EGRESS`); queue, API and publishing do not change.
- **Static serving: Go's design, a separate loopback HTTP server.** The proxy already routes sites and previews to `static_url` with the Host preserved, access lists, HSTS and compression, so no proxy change is needed and a site's proxy locations keep working. Serving files inside Pingora would save one loopback hop but needs a second path for access lists, compression and bodies. It reuses `serve::serve`. It runs with `DOCKFLY_PROXY=off` too, and failing to bind `DOCKFLY_STATIC_ADDR` stops startup, both like Go. `tower-http`'s `ServeDir` is not used: Go's ETag, resolution order, rules and fallbacks differ on every point, so little would remain of it.
- **Path containment:** files are written and opened by walking components with `openat` + `O_NOFOLLOW` (`rustix`, safe API). This is stricter than Go's `os.Root`, which follows symlinks that stay inside; Dockfly never writes symlinks, so nothing changes for real data.
- **No git process.** Go downloads `.tar.gz` through the provider API and so does Rust: there is no `git clone` whose arguments could be injected. The equivalent risk is a repository, branch or SHA changing the API URL. Segments are escaped like Go's `PathEscape`, and a segment equal to `.` or `..` is rejected before sending, because the `url` crate would normalize it away (Go sends it raw).
- **SSRF limits exactly where Go has them:** only the provider clients (API and downloads). Link-local and unspecified addresses are refused after DNS resolution and on every redirect; loopback and private ones are allowed (self-hosted GitLab). reqwest's DNS hook does not see IP-literal hosts, so literals are checked before sending and in the redirect policy.
- **Dropped requests:** axum drops the handler when the client disconnects. `Staging` removes its directory on `Drop`; the steps that must finish together run in `tokio::spawn` and are awaited: create deployment + rename + publish, GitLab refresh + save, GitHub manifest conversion + save, OAuth code exchange + save, repository webhook creation + save.
- **Rows about apps:** deleting a git account sets `apps.git_connection_id` to null, so the "in use" check reads `apps` now with a two-column query, although apps are phase 4. `/hooks/{provider}/apps/{id}` reads the body and always answers 401 `webhook_bad_signature`, which is what an unknown app gets. App domains in `check_domains` and app pushes from the GitHub App webhook stay in phase 4.
- **Numeric error parameters** (`max_mb`, `min`, `max`, `port`) are strings in Rust today and numbers in Go. Task 2 fixes this with `ApiError::with_num`.
- **`no_cache` must not override a handler.** Go sets those headers before the handler, so the handler wins (`no-cache` on the log stream, `no-store` on the OAuth page). Task 2 makes the Rust layer insert only missing headers.
- **OAuth result page:** it contains an inline script (`postMessage`, close) while the panel's CSP says `script-src 'self'`. By reading the code, the browser blocks that script in Go too. Kept as is; whether to allow it with a CSP hash is a user decision, listed in Task 14.
- **`PRIVATE-TOKEN` stops at the host.** Go's client drops `Authorization` on a cross-host redirect but keeps this GitLab header, which hands the token to the other host. Rust drops both; object storage links carry their own signature.
- **Known differences** (documented in Task 14): the `PRIVATE-TOKEN` rule above; a request for several ranges gets the full 200; MIME types come from `mime_guess`, which knows more extensions than Go's built-in table in a `scratch` image; symlinks inside a deployment folder are not followed.

### Dependencies

All added in Task 2.

| Crate | Version | Reason |
|---|---|---|
| `zip` | `9.10.0`, no default features, `deflate-flate2` | Uploaded `.zip` files. Go reads store and deflate only. New. |
| `tar` | `0.4.47`, no default features | Provider tarballs; phase 4 needs it for Docker copies. New. |
| `flate2` | `1.1.11`, no default features, `rust_backend` | gunzip, and the deflate backend for `zip`. In the lockfile. |
| `rustix` | `1.1.6`, `fs` | `openat`/`O_NOFOLLOW` and `statvfs` without `unsafe`. In the lockfile. |
| `ring` | `0.17.14` | RS256 for the GitHub App JWT; avoids the `rsa` crate. In the lockfile. |
| `mime_guess` | `2.0.5` | Content types. In the lockfile through rust-embed. |
| `httpdate` | `1.0.4` | `Last-Modified`, `If-Modified-Since`. In the lockfile. |
| `percent-encoding` | `2.3.2` | Go's `PathEscape` and URL path decoding. In the lockfile. |
| `tokio-util` | `0.7.20`, `io`, `io-util` | Async body → blocking reader, file → body, `CancellationToken`. In the lockfile. |
| `futures-util` | `0.3.34`, no default features, `std` | Ends a download stream on cancel. In the lockfile. |

Feature changes: `axum` gains `multipart`; `reqwest` gains `stream` and `form`; `tokio` gains `fs`, `io-util`, `rt`. Existing crates cover the rest: `hmac`, `sha2`, `subtle`, `rand`, `regex`, `url`, `base64`, `async-trait`, `arc-swap`.

## Review Focus

1. **A hostile archive** (`../` names, symlinks, a bomb whose declared size lies, duplicate names, 20,001 files) must not write outside its staging folder or exceed the limits. Pinned in Task 4 (`zip_slip_stays_inside`, `symlink_in_staging_cannot_escape`, `limits`, `zip_bomb_with_a_lying_size_is_cut`, `tar_drops_links_and_devices`).
2. **Upgrading a Go install:** its sites and previews answer on the first start with the same content, a build left `running` becomes `failed`, `.staging-*` leftovers disappear, and sealed tokens open. Pinned in Task 8 (`upgrade_serves_go_sites`), Task 7 (`opens_go_sealed_credentials`) and Task 9 (`restart_recovers_builds`).
3. **Unverifiable webhooks:** an unknown site, an unlinked one, a wrong provider, an empty secret and a bad signature must be indistinguishable (same 401 body), and verification is constant time. Pinned in Task 6 (`webhook_signatures`) and Task 13 (`unverifiable_webhooks_look_the_same`).
4. **The client disconnects or cancels mid-way:** no half-published deployment, no orphan staging folder, no refresh token spent but not saved. Pinned in Task 7 (`refresh_is_saved_when_the_caller_is_dropped`), Task 9 (`cancel_stops_a_stalled_download`) and Task 10 (`dropped_upload_leaves_nothing_behind`).
5. **Credentials escaping:** a token in a response, log or error text, or a provider URL pointing at cloud metadata, directly, by DNS name or by redirect. Pinned in Task 6 (`refuses_link_local_everywhere`), Task 11 (`tokens_are_sealed_and_never_returned`) and Task 12 (`oauth_state_is_single_use_and_bound_to_its_kind`).

## Parallelism

| Wave | Tasks | Notes |
|---|---|---|
| A | 1 ∥ 2 | Disjoint: 1 writes a Go capture test and `rs/tests/fixtures/`; 2 owns every shared Rust file. |
| B | 3 ∥ 4 ∥ 5 ∥ 6 | Disjoint: `store/`, `pages/{storage,staging}.rs`, `pages/{rules,server}.rs`, `gitprovider/`. 5 needs Task 1's `pages-spec`. |
| C | 7 ∥ 8 | 7: `gitauth.rs`, `api/repo_hooks.rs` (needs 3, 6). 8: `routing.rs`, `api/{apply,proxy_hosts,certificates}.rs`, `main.rs`, `tests/common/mod.rs` (needs 3, 4, 5). |
| D | 9 ∥ 10 | 9: `builder.rs` (needs 4, 7). 10: `api/{sites,previews,publish}.rs` (needs 7, 8). |
| E | 11 ∥ 12 | 11: `api/git.rs`. 12: `api/oauth.rs`. Both need 7 and 10. |
| F | 13 | `api/{webhooks,builds}.rs`; its flows need 9–12. |
| G | 14 | Parity, measurements, README, roadmap. |

Model tiers: cheap = none; standard = 1, 2, 3, 5, 7, 11, 14; most capable = 4, 6, 8, 9, 10, 12, 13.

### Go tests and where they land

| Go tests | Task |
|---|---|
| store: `TestUpdateSiteKeepsGitConfig`, `TestBuildLifecycle`, `TestSettings` | 3 |
| pages: `TestZipSlipStaysInside`, `TestSymlinkInsideStagingCannotEscape`, `TestLimits`, `TestFinishHoistsSingleFolder`, `TestCleanStaging`, `TestAddTar` | 4 |
| pages: `TestServerResolution`, `TestServerWildcardHosts`, `TestServerSwapIsAtomic`, `TestRedirectsAndHeaders` | 5 |
| gitprovider: `TestNormalizeBaseURL`, `TestGitHubClient`, `TestGitLabClientKeepsEncodedProjectID`, `TestParseGitHubWebhook`, `TestParseGitLabWebhook`, `TestAppJWT`, `TestManifestAndAppAPI`, `TestManifest`, `TestGitLabOAuth`, `TestParseGitHubAppEvents`; egress: `TestLinkLocalOrUnspecified` | 6 |
| gitauth: `TestInstallationTokenIsCached`, `TestGitLabTokenRefreshesOnce` | 7 |
| routing: the static-table assertions dropped in phase 2 (`TestSiteLocations`, previews) | 8 |
| builder: `TestPlainHTMLWithoutDocker`, `TestPreviewBuildAndStatus`, `TestSupersedeKeepsOtherPreviews`, `TestPruneLogs` | 9 |
| api: `TestSiteDeployFlow`, `TestUploadValidation`, `TestPruneKeepsLatestDeployments`, `TestPreviewSlug`, `TestDeployerCannotChangeSiteRouting`, `TestSiteLocations` | 10 |
| api: `TestDeployerCannotLinkRepos` (its `/api/apps` assertion: phase 4), `TestGitConnectionInUseByApp` (app row inserted by SQL), the previews and settings part of `TestAccessListUsageAndFailClosed` | 11 |
| api: `TestGitLabOAuthFlow`, `TestGitHubAppFlow` up to the installed connection | 12 |
| api: `TestGitIntegrationFlow`, `TestPreviewsFlow`, the webhook half of `TestGitHubAppFlow` | 13 |
| **Phase 4:** builder `TestBuildWithBun`, `TestBuildFailures`, `TestCancelRunningBuild`, `TestBuildCacheIsReused`; egress `TestPublic`, `TestProxyBlocksInternal`, `TestProxyForwards`. **Phase 5:** api `TestBuildFailureIsNotified` | — |

---

### Task 1: Capture Go's static server and build the upgrade fixture

**Files:**
- Create: `internal/pages/capture_test.go`, `rs/tests/fixtures/make-go-sites-fixture.sh`, `rs/tests/fixtures/fake-git-server.py`
- Create (generated, committed): `rs/tests/fixtures/pages-spec/{sites/,cases.json}`, `rs/tests/fixtures/go-v0.9.0-sites/` (+ `README.md`), `rs/tests/fixtures/certs/rsa-pkcs1.key`

**Interfaces:**
- Produces `pages-spec/sites/<name>/…`: input trees. `cases.json`: `{"routes": {"<host>": {"dir": "<name>" | "", "spa": bool, "deployment_id": n}}, "cases": [{"name", "request": {"method", "host", "path", "headers"}, "expect": {"status", "headers", "body"}}]}`. Recorded headers: `Allow`, `Cache-Control`, `Content-Type`, `Content-Length`, `Content-Range`, `Accept-Ranges`, `Location`, `ETag` (only the deployment ID and size parts, since the third part is the mtime), `X-Content-Type-Options`, plus every header the `_headers` files set.
- Produces `go-v0.9.0-sites/`: `dockfly.db`, `secret.key`, `encryption.key`, `sites/`, `builds/`.
- Produces `certs/rsa-pkcs1.key`: `certs/rsa.key` in `RSA PRIVATE KEY` form (`openssl rsa -traditional`), the form GitHub hands out.

- [ ] **Step 1:** Write `TestCapturePagesSpec`, skipped unless `DOCKFLY_CAPTURE=1`. It builds the trees, calls `SetRoutes`, sends each case through `Server.ServeHTTP` and writes the JSON. Cases, from `TestServerResolution`, `TestServerWildcardHosts` and `TestRedirectsAndHeaders` plus the edges:
  - `/`, `/about` → `about.html`, `/docs` and `/docs/` → `docs/index.html`, a missing path with and without SPA, with and without `404.html`; HEAD; POST; an unknown host; a host with a port, in upper case and as a wildcard one and two levels deep; a site with no deployment; a missing folder.
  - `/.env`, `/_redirects`, `/_headers`, `/.well-known/x`, `/../x`, `/%2e%2e/x`, `/a%2fb`, `//x`, a space and a non-ASCII name.
  - Extensions html, css, js, mjs, json, svg, png, webp, woff2, wasm, txt, xml, webmanifest, an unknown one and none (text and binary, to record sniffing).
  - `Range` first bytes, suffix, open end, unsatisfiable; `If-None-Match` weak, `*` and a mismatch; `If-Modified-Since`.
  - Redirects 301, 302, 303, 307, 308, a splat, a `:name`, a query string appended and not appended, a 200 rewrite with and without an existing file, `301!`, rejected targets (`//evil`, a backslash); `_headers` set, override, `! Name` removal, forbidden `Set-Cookie`.
- [ ] **Step 2:** Run `DOCKFLY_CAPTURE=1 go test ./internal/pages -run TestCapturePagesSpec` twice; the second run must leave `git diff` empty.
- [ ] **Step 3:** Write `fake-git-server.py`: `http.server` only, port as an argument, answering the GitHub, GitHub Enterprise (`/api/v3`) and GitLab (`/api/v4`, `/oauth/token`) endpoints that `internal/gitprovider` calls, with fixed tokens (`fixture-…`), one repository with branches `main` and `feature/login`, and a `.tar.gz` holding `index.html` and `docs/index.html` under one root folder. The App private key it returns is `rsa-pkcs1.key`.
- [ ] **Step 4:** Write `make-go-sites-fixture.sh` on the model of `make-go-proxy-fixture.sh` (same environment, token and `call` helper), starting from `go-v0.9.0-proxy`. Through the API it creates:
  - `docs` (`docs.example.com`): two folder uploads, then a rollback to the first; `app` (`app2.example.com`, SPA, access list 1, one location): a zip upload with `_redirects` and `_headers`; `empty`: no deployment.
  - A GitHub token account; a GitHub App through the manifest and setup callbacks; a GitLab app and an OAuth account.
  - `blog`, linked to the fake repository with no commands and env `KEY=value`; settings `preview_domain=previews.example.com` and a public URL; one production build and one preview build (signed pushes), both `success`; a deploy hook.
  - After SIGTERM it copies `dockfly.db`, the two keys, `sites/` and `builds/`, and adds `sites/1/.staging-leftover/index.html`. The README lists IDs, tokens, secrets and the fake server's original port, which tests replace in `git_connections.base_url`, `github_apps.{web_url,api_url}` and `gitlab_apps.web_url` with SQL.
- [ ] **Step 5:** Run it and check with `python3` (`sqlite3` module) that `active_deployment_id`, the previews and both build rows are as the README says, and that no file contains the host's user name or home path.
- [ ] **Step 6:** `go vet ./internal/pages` and `go test ./internal/pages` pass without the variable set. Commit: `Rust port: capture Go's static server and a data directory with sites`.

---

### Task 2: Skeleton: dependencies, modules, state, routes and fakes

**Files:**
- Create: `rs/src/pages/{mod,storage,staging,rules,server}.rs`, `rs/src/gitprovider/{mod,http,github,github_app,gitlab,gitlab_oauth,webhook}.rs`, `rs/src/{gitauth,builder}.rs`, `rs/src/store/{sites,git}.rs`, `rs/src/api/{sites,previews,publish,git,repo_hooks,oauth,webhooks,builds}.rs`, `rs/tests/common/fake_git.rs`
- Modify: `rs/Cargo.toml`, `rs/Cargo.lock`, `rs/src/lib.rs`, `rs/src/config.rs`, `rs/src/store/mod.rs`, `rs/src/api/{mod,errors,middleware,proxy_hosts,session,account,tokens,streams,access_lists,certificates}.rs`, `rs/tests/common/mod.rs`
- Test: units in `config.rs` and `errors.rs`, `rs/tests/api_basics.rs`

**Interfaces:**
- Consumes: `api::{collection, router_with_authed}`, `rate_limit::RateLimit::per_ip`.
- Produces `Config` fields `max_upload_mb: u64` (`DOCKFLY_MAX_UPLOAD_MB`, 512), `build_timeout: Duration` (`DOCKFLY_BUILD_TIMEOUT_MIN`, 15), `build_concurrency: usize` (`DOCKFLY_BUILD_CONCURRENCY`, 1). A value that is not a positive number stops startup with Go's message.
- Produces `AppState` fields `pages: Arc<pages::Storage>` (root `<data>/sites`), `static_sites: Arc<pages::server::Server>`, `git: Arc<gitauth::Resolver>`, `builds: Arc<builder::Manager>`, `oauth_states: Arc<oauth::StateStore>`.
- Produces the types later tasks fill in; bodies that belong to another task return an error or an empty value, never `todo!()`:
  - `pages::{Storage, Staging, StagingError, Limits { max_files: usize, max_bytes: u64 }}`, `pages::server::{Server, Route { dir: Option<PathBuf>, deployment_id: i64, spa: bool }}`.
  - `gitprovider::{Provider (trait, Task 6), Repo, Commit, Push, Status, State, Error}` with Go's JSON names.
  - `gitauth::{Resolver, Providers}`: `#[async_trait] trait Providers { async fn provider(&self, conn: &store::GitConnection) -> anyhow::Result<Arc<dyn Provider>>; }`.
  - `builder::{Manager, BuilderConfig, ContainerBuild, ContainerJob, Hooks, CappedWriter}`; `#[async_trait] trait Hooks: Send + Sync { async fn publish(&self, site_id: i64, deployment_id: i64) -> anyhow::Result<()>; async fn status_url(&self, site: &store::Site, build: &store::Build, deployment_id: Option<i64>) -> String; async fn on_finish(&self, build_id: i64); }`. `Manager::clear_cache(&self, site_id: i64) -> anyhow::Result<()>` is final here: it forwards to the container builder, or returns `Ok(())`.
  - `store::{Site, Deployment, Build, GitConnection, GitHubApp, GitLabApp}` as entities with their JSON (Task 3 adds the queries).
  - `api/publish.rs`: `impl builder::Hooks for AppState` and `AppState::start_builds(&self)`, which spawns `builds.run(hooks)` and the daily `prune_logs`.
- Produces in `api/mod.rs`: `authed` merges `sites::routes()`, `previews::routes()`, `git::routes()`, `oauth::routes()`, `builds::routes()`; `public` merges `oauth::public_routes()` and `webhooks::public_routes()`. Each returns `Router<AppState>`, empty for now.
- Produces `ApiError::with_num(self, key: &str, value: i64) -> Self`; `params` becomes `BTreeMap<String, serde_json::Value>`, and `text()` renders strings without quotes. Every existing `.with("min" | "max" | "port", number)` moves to `with_num`; the read of `params["domain"]` in `certificates.rs` is adapted.
- Produces: `middleware::no_cache` inserts only headers the response lacks; `proxy_hosts::normalize_locations` and its `NO_DOCKER` text become `pub(super)`; `proxy_hosts::OWNER_SITE: &str = "site"`.
- Produces for tests `common::fake_git::{FakeGit, start() -> FakeGit}`: an axum server on `127.0.0.1:0` playing GitHub, GitHub Enterprise and GitLab, with `url()`, `requests() -> Vec<Recorded { method, path, headers, body }>`, `set_tarball(Vec<u8>)`, `set_repo(name, branches)`, `stall_tarball()` and counters for tokens issued. `TestApp` configs get a free `static_addr`.

- [ ] **Step 1: Tests.** `build_settings_must_be_positive` (`0`, `-1`, `x` rejected; defaults as above). `numeric_params_are_numbers` (a short password answers `"params":{"min":…}` as a number and the text still contains it). `handler_cache_headers_win` (through `start_with_routes`: a handler's own `Cache-Control` survives, a handler without one still gets chi's value).
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. `AppState::open` creates the resolver, builder and storage from `store`, `secrets` and `config`. `main.rs` is not touched (Task 8).
- [ ] **Step 4:** Run tests and clippy; PASS. `cargo tree -i openssl-sys` and `cargo tree -i aws-lc-sys` find nothing. Build once for `x86_64-unknown-linux-musl` to prove the new crates link statically.
- [ ] **Step 5:** Commit: `Rust port: skeleton for sites, git and builds`.

---

### Task 3: Store: sites, deployments, builds, git accounts and settings

**Files:**
- Modify: `rs/src/store/{sites,git,mod,users}.rs`, `rs/src/store/entities/`
- Test: `rs/tests/store_sites.rs`

**Interfaces:**
- Consumes: `GoTime`, `users::must_affect`, `Store::db`, `Store::get_setting`, `entities::setting`.
- Produces on `Store`, all `Result<_, DbErr>`:
  - Sites: `list_sites`, `get_site(id) -> Option<Site>`, `create_site(&mut Site)`, `update_site(&Site)`, `update_site_git(id, &SiteGit)`, `set_site_deploy_hook(id, &str)`, `get_site_by_deploy_hook(&str) -> Option<Site>` (an empty token never matches), `delete_site(id)`, `set_active_deployment(id, Option<i64>)`.
  - Deployments: `list_deployments(site)` (production only, newest first), `list_previews(site) -> Vec<Deployment>`, `preview_deployments(site, &str)`, `get_deployment(site, id) -> Option<Deployment>`, `create_deployment(&mut Deployment)`, `delete_deployment(site, id)`.
  - Builds: `create_build(&mut Build)`, `get_build(id) -> Option<Build>`, `list_builds(site, limit)`, `list_builds_by_status(&str)`, `mark_build_started(id) -> bool`, `finish_build(id, status, error, Option<i64>) -> bool`, `supersede_queued(site, keep_id) -> Vec<i64>`, `set_build_commit(id, sha, message)`.
  - Git: list, get, create, update and delete for connections, GitHub apps and GitLab apps as in `internal/store/git.go`, plus `upsert_installation`, `connections_by_installation(app_id, installation_id)`, `save_gitlab_connection`, `update_connection_tokens`, `sites_using_connections(&[i64])`, `app_names_using_connections(&[i64]) -> Vec<String>`.
  - `set_setting(key, value)`; consts `SETTING_PUBLIC_URL`, `BUILD_QUEUED|RUNNING|SUCCESS|FAILED|CANCELED`, `AUTH_TOKEN|AUTH_GITHUB_APP|AUTH_GITLAB_OAUTH`, with Go's values.

- [ ] **Step 1: Tests.** `update_site_keeps_git_config`, `build_lifecycle` and `settings` port Go's three. `site_json_matches_go`: a site read from `go-v0.9.0-sites` serializes to Go's keys and order, `build_env_enc`, `webhook_secret` and `deploy_hook` are absent, `active_deployment` is omitted when null, and null `locations` becomes `[]`. `hidden_columns_stay_hidden`: connections and app rows serialize without any `*_enc` column. `go_reads_what_rust_wrote`: raw column text (domains, locations, times) written by Rust equals what Go wrote for the same input. `empty_deploy_hook_matches_nothing`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. `update_site` must not write `created_at`, `active_deployment_id`, `deploy_hook` or the git columns; only `update_site_git` writes those last ones. `mark_build_started` and `finish_build` are conditional `UPDATE`s, so a canceled build is never revived. `supersede_queued` compares the preview too, with Go's error text `superseded by a more recent commit`. `token_enc` is `NOT NULL`: installations store empty bytes.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: store for sites, builds and git accounts`.

---

### Task 4: Deployment storage and safe extraction

**Files:**
- Modify: `rs/src/pages/{mod,storage,staging}.rs`
- Test: units in `staging.rs` and `storage.rs`

**Interfaces:**
- Produces `Storage::{new(root: PathBuf, limits: Limits), site_dir(i64), deployment_dir(i64, i64), new_staging(i64) -> io::Result<Staging>, spool(i64) -> io::Result<SpoolFile>, commit(Staging, site: i64, deployment: i64) -> io::Result<()>, remove_deployment(i64, i64), remove_site(i64), clean_staging() -> io::Result<()>}`. `SpoolFile` is the `.staging-upload-*.zip` file and deletes itself on drop.
- Produces `Staging::{add(&mut self, name: &str, r: &mut dyn Read), create(&mut self, name: &str) -> Result<Option<StagedFile<'_>>, StagingError>, add_zip(&mut self, impl Read + Seek), add_tar(&mut self, impl Read, prefix: &str), finish(&mut self) -> Result<(i64, i64), StagingError>}`. `StagedFile::write(&mut self, chunk: &[u8])` counts against the limits; `create` returns `None` for an ignored name, whose data the caller discards. Dropping an uncommitted `Staging` deletes its folder.
- Produces `StagingError::{Invalid(String), Io(io::Error)}`; `Invalid` displays Go's text without the `invalid deployment: ` prefix, which the API strips anyway. `DEFAULT_LIMITS` = 20,000 files, 1 GiB.

- [ ] **Step 1: Tests.** Port Go's six. Then:
  - `zip_slip_stays_inside`: `../evil`, `/abs`, `a/../../evil`, `..\evil` and `C:\x` in a zip and a tar; nothing exists outside the staging folder.
  - `symlink_in_staging_cannot_escape`: a symlink placed in the staging folder by hand, as the last component and as a parent, refuses the write and leaves the target untouched.
  - `limits`: one file over, one byte over, both with Go's messages; hitting the limit exactly is accepted.
  - `zip_bomb_with_a_lying_size_is_cut`: a local header declaring 10 bytes for 2 MiB of data stops at limit + 1 bytes read.
  - `tar_drops_links_and_devices`: symlink, hardlink, fifo and device entries are skipped, regular ones are kept.
  - `duplicate_names_are_rejected`: in a zip (`ZipArchive` collapses equal names, so check `has_duplicate_names()`) and in a tar.
  - `ignored_names`: `.git/x`, `__MACOSX/x`, `.DS_Store`, a 1,025-byte path, 65 slashes, a 256-byte segment.
  - `drop_removes_the_folder`, `commit_is_a_rename`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. Names go through a port of `cleanPath`; the kernel check is the second barrier: `mkdirat`/`openat` per component from the staging directory's descriptor with `O_NOFOLLOW | O_DIRECTORY`, the file with `O_CREAT | O_EXCL | O_NOFOLLOW`, mode 0644, folders 0755. Readers are wrapped to give at most the remaining bytes + 1. The folder name is `.staging-` plus random digits, created 0700. Hoisting follows `Finish` (one single top folder other than `.well-known`). Reject a zip whose entry count is over the limit before reading any entry.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: deployment storage with contained extraction`.

---

### Task 5: Static server and rules

**Files:**
- Modify: `rs/src/pages/{rules,server}.rs`
- Test: `rs/tests/pages_server.rs`, units in `rules.rs`

**Interfaces:**
- Consumes: `serve::serve(listener, app, shutdown, header_timeout, grace)`, fixture `pages-spec`.
- Produces `Server::{default(), set_routes(&self, HashMap<String, Route>), router(self: Arc<Self>) -> axum::Router}`; `rules::{parse_redirects(&[u8]) -> Vec<RedirectRule>, parse_headers(&[u8]) -> Vec<HeaderRule>, Rules::{find(&self, path) -> Option<(String, u16)>, apply_headers(&self, &mut HeaderMap, path)}}`.

- [ ] **Step 1: Tests.** `matches_go_on_every_case` runs `cases.json` against the router; the list of allowed differences is in the test, names the case and is limited to the MIME and multi-range ones in Decisions. `swap_is_atomic` ports `TestServerSwapIsAtomic`. `symlinks_are_not_served`: a link to `/etc/hostname` in a deployment answers like a missing file. `encoded_dotdot_is_contained`. `etag_uses_deployment_size_and_mtime` (exact format, 304 on repeat). `rules_limits`: rule 2,001 and a file over 1 MiB behave as in Go. `large_file_is_streamed`: a 64 MiB file with a slow reader does not raise the process's memory by its size.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement with one fallback handler. Order: method → host lookup → placeholder (no deployment) → 503 `deployment unavailable` (folder missing) → resolution, rules, fallback as in `ServeHTTP`. Resolution and opening happen in one `spawn_blocking` that returns the open file and its metadata, so the file served is the file checked. Headers: `Cache-Control: public, max-age=0, must-revalidate`, `ETag: "{dep}-{size:x}-{mtime_ns:x}"`, `Last-Modified`, `Accept-Ranges`, then the `_headers` rules on top. Text types get `; charset=utf-8`; an unknown extension is sniffed on its first 512 bytes (HTML, UTF-8 text, else `application/octet-stream`). Rules are cached per deployment folder, which is immutable; `set_routes` drops the entries of folders no longer in the table.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: static site server`.

---

### Task 6: GitHub and GitLab clients, webhooks, SSRF limits

**Files:**
- Modify: `rs/src/gitprovider/*.rs`
- Test: `rs/tests/gitprovider.rs`, units in `webhook.rs` and `http.rs`

**Interfaces:**
- Consumes: `common::fake_git`, `certs/{rsa.key,rsa-pkcs1.key}`.
- Produces `#[async_trait] trait Provider: Send + Sync` with `current_user() -> Result<String, Error>`, `list_repos(query: &str) -> Result<Vec<Repo>, Error>`, `list_branches(repo: &str) -> Result<Vec<String>, Error>`, `latest_commit(repo, branch) -> Result<Commit, Error>`, `tarball(repo, sha) -> Result<reqwest::Response, Error>`, `create_webhook(repo, url, secret) -> Result<String, Error>`, `delete_webhook(repo, id) -> Result<(), Error>`, `set_status(repo, sha, &Status) -> Result<(), Error>`.
- Produces `new_provider(provider: &str, base_url: &str, token: &str, Options { oauth, installation }) -> Result<Arc<dyn Provider>, Error>`, `normalize_base_url(provider, raw) -> Result<String, Error>`, `Error::is_not_found()`.
- Produces `github_app::{github_web_urls, Manifest::new, manifest_form_url, install_url, convert_manifest, App::{new, jwt(now), installation, installation_token, update_webhook}}`, `gitlab_oauth::{gitlab_web_url, gitlab_api_url, authorize_url, exchange_code, refresh}`, `webhook::{verify_github(&HeaderMap, &[u8], &str) -> Result<(), BadSignature>, parse_github, parse_github_push, parse_github_installation_deleted, parse_gitlab}`.

- [ ] **Step 1: Tests.** Port Go's eleven against `FakeGit`. Then:
  - `webhook_signatures`: GitHub: correct, wrong, missing prefix, upper-case hex, truncated, absent; GitLab: correct, wrong, absent; an empty secret is refused for both even with a matching empty signature. Verification goes through `subtle::ConstantTimeEq` or `Mac::verify_slice`; the review checks that no `==` touches a secret.
  - `refuses_link_local_everywhere`: `169.254.169.254`, `[fe80::1]`, `0.0.0.0`, `[::]`, `::ffff:169.254.169.254`, `127.0.0.1` allowed; as a base URL, as a redirect target, and as a DNS answer (the resolver's filter called with a fixed answer), with Go's error text.
  - `hostile_repo_names_cannot_change_the_endpoint`: repos `../../user`, `a/..`, `a/b?x=1`, `a/b#c`, `a/%2e%2e` and branch `../../x` are either refused or arrive escaped under the expected prefix, as `FakeGit` recorded them.
  - `no_git_process`: no source file under `rs/src` contains `Command::new("git")`.
  - `redirects_drop_credentials`: a tarball redirect to another host arrives without `Authorization` and without `PRIVATE-TOKEN`; a redirect on the same host keeps them.
  - `errors_never_contain_the_token`: for 401, 403, 404, 500 and a refused connection.
  - `jwt_verifies`: both key files sign RS256, `iat` = now − 60 s, `exp` = now + 9 min.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. Two shared clients: API with a 30 s timeout, downloads without a total timeout (the build's limit applies); both rustls, at most 10 redirects, the SSRF filter as DNS resolver, redirect policy and pre-send check. Responses are read up to 10 MiB (errors 1 MiB). Headers, pagination, error texts and description lengths (140 GitHub, 255 GitLab) as in Go. PEM parsing uses `rustls::pki_types`; PKCS#1 goes to `ring`'s `RsaKeyPair::from_der`, PKCS#8 to `from_pkcs8`. GitLab project IDs stay encoded as `group%2Fproject` in the sent path.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: GitHub and GitLab clients`.

---

### Task 7: Credentials and repository webhooks

**Files:**
- Modify: `rs/src/gitauth.rs`, `rs/src/api/repo_hooks.rs`
- Test: `rs/tests/gitauth.rs`

**Interfaces:**
- Consumes: Tasks 3 and 6; `SecretBox::{seal, open}`.
- Produces `Resolver::{new(Arc<Store>, Arc<SecretBox>), app(&GitHubApp) -> anyhow::Result<App>, forget(conn_id: i64)}` and `impl Providers for Resolver`.
- Produces in `repo_hooks.rs`: `HookTarget { connection_id: Option<i64>, repo: String, hook: HookState, path: String }`, `HookState { id, secret }`, `site_hook(&Site) -> HookTarget`, `ensure_webhook(st, &HookTarget) -> (HookState, Option<ApiError>)`, `remove_webhook(st, &HookTarget)`, `problem(Option<&ApiError>) -> Value` (`null` or `{"error","code","params"}`), `connection_provider(st, id: i64)`, `refuse_if_in_use(st, &[i64]) -> Result<(), ApiError>` (409 `git_connection_in_use` with `sites`), `random_hex(bytes: usize) -> String`, `APP_WEBHOOK = "github-app"`.

- [ ] **Step 1: Tests.** Port Go's two (`installation_token_is_cached`, `gitlab_token_refreshes_once` with 10 concurrent callers and one refresh). `refresh_is_saved_when_the_caller_is_dropped`: abort the caller while `FakeGit` holds the refresh answer; the new refresh token still reaches the database. `opens_go_sealed_credentials`: every connection of `go-v0.9.0-sites` yields a working provider against `FakeGit` after the URL rewrite. `ensure_webhook_cases`: no connection, app webhook active, app webhook inactive, own webhook kept, no public URL, provider failure. `in_use_counts_apps`: an `apps` row inserted by SQL blocks the deletion and is named.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. One `tokio::sync::Mutex` per connection. Tokens are renewed when fewer than 10 minutes remain; installation tokens stay in memory only. Refresh and save run in a spawned task that owns the lock. The webhook URL is `<public_url>/api/hooks/<provider>/<site id>`, its secret `random_hex(32)`. A failure to delete a webhook is logged and does not block.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: git credentials and repository webhooks`.

---

### Task 8: Sites in routing, apply and startup

**Files:**
- Modify: `rs/src/routing.rs`, `rs/src/proxy/table.rs` (only the `Site` literals in its tests), `rs/src/api/{apply,proxy_hosts,certificates}.rs`, `rs/src/main.rs`, `rs/tests/common/mod.rs`, `rs/tests/proxy_behavior.rs` (its `Snapshot` literal needs the new field)
- Test: units in `routing.rs`, `rs/tests/sites_serving.rs`

**Interfaces:**
- Consumes: `Store::{list_sites, list_previews}`, `Storage::{deployment_dir, clean_staging}`, `pages::server::{Server, Route}`, `AppState::start_builds`.
- Produces: `routing::Site` gains `spa: bool` and `active_deployment_id: Option<i64>`; `routing::Snapshot` gains `sites_dir: PathBuf`; `routing::Plan` gains `static_routes: HashMap<String, pages::server::Route>`.
- Produces `AppState::bind_static(&self) -> Result<TcpListener>` (error names the address) and `AppState::serve_static(&self, TcpListener, shutdown)`. `check_domains` also looks at sites, in Go's order: hosts, sites, redirects.

- [ ] **Step 1: Tests.** Routing units: restore the static-table assertions dropped in phase 2: an active site, one without a deployment (`dir: None`), a preview host, a preview host already taken by a site's own domain, wildcard domains. Integration, over the real proxy ports:
  - `upgrade_serves_go_sites`: start from `go-v0.9.0-sites`; `docs` serves the rolled-back version, `app` needs its access list and applies `_redirects`, `empty` shows the placeholder, the `blog` preview answers on its preview host, and `.staging-leftover` is gone.
  - `site_locations_reach_their_backend`; `site_domains_conflict_both_ways` (site against host and redirect, code `domain_in_use`); `certificates_list_sites` (a site with SSL appears in `/api/certificates`); `access_list_used_by_a_site_cannot_be_deleted`.
  - `static_server_runs_without_the_proxy`; `static_bind_failure_stops_startup`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. `snapshot()` fills `sites` and `previews.by_site`, the latter only when a preview domain is set and the site has previews on, as in Go's `previews`. `apply_now` calls `static_sites.set_routes` before storing the proxy table, so no route points at a host the static server does not know. `prepare()` runs `clean_staging` first. In `main.rs`: bind the static listener before `start_proxy`, serve it alongside the panel with the same shutdown signal, call `start_builds()`. Running builds are not awaited on shutdown: as in Go, the next start marks them. `tests/common` starts the static server and the builder for every `TestApp`.
- [ ] **Step 4:** Run the whole suite and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: serve sites and previews`.

---

### Task 9: Build queue and publishing without Docker

**Files:**
- Modify: `rs/src/builder.rs`
- Test: `rs/tests/builder.rs`

**Interfaces:**
- Consumes: Tasks 3, 4, 7; `Hooks`, `ContainerBuild` (Task 2).
- Produces `Manager::{new(BuilderConfig), run(self: Arc<Self>, hooks: Arc<dyn Hooks>), enqueue(&self, site_id: i64, trigger: &str, branch: &str, preview: &str, commit: Commit) -> anyhow::Result<Build>, cancel(&self, build_id: i64) -> anyhow::Result<()>, log_path(&self, build_id: i64) -> PathBuf}`, `site_env(&SecretBox, &Site) -> anyhow::Result<BTreeMap<String, String>>`, `prune_logs(dir: &Path, max_age: Duration)`.
- `BuilderConfig { store, secrets, providers: Arc<dyn Providers>, pages, log_dir, timeout, concurrency, container: Option<Arc<dyn ContainerBuild>> }`.

- [ ] **Step 1: Tests**, with a fake `Hooks`. Port Go's four. Then:
  - `restart_recovers_builds`: a `running` row becomes `failed` with `interrupted by a Dockfly restart`, a `queued` one runs.
  - `commands_without_docker_fail`: exact message in `error` and in the log; the commit gets a failure status; nothing is published.
  - `container_seam`: a fake `ContainerBuild` that writes `index.html` gets the opened env and the commit, and its output is published.
  - `cancel_stops_a_stalled_download`: `stall_tarball()`, cancel; within 2 s the build is `canceled` and its staging folder gone. `timeout_is_reported` with Go's text and duration format (`15m0s`).
  - `cancel_while_queued`, `queue_full` (257th entry), `hostile_tarball_fails_cleanly` (not gzip; over the limits), `log_is_capped` at 5 MiB with Go's last line, `root_and_output_dirs_select_the_subtree`.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement following `run` and `pipeline`, log lines included. The queue is `mpsc::channel(256)` with `try_send`; recovery uses `send`. The download path is response stream → `take_until(cancel)` → `StreamReader` → `SyncIoBridge` → `GzDecoder` → `add_tar` in `spawn_blocking`; the pipeline always awaits that task before dropping the staging folder. Create deployment, rename and `hooks.publish` run in one spawned task; a failed rename deletes the row. Check for 2 GiB free with `statvfs` on `log_dir`; tests need no override because a machine below that limit cannot build the crate.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: build queue without containers`.

---

### Task 10: Sites API: CRUD, uploads, publish, previews

**Files:**
- Modify: `rs/src/api/{sites,previews,publish}.rs`
- Test: `rs/tests/{sites,previews}.rs`

**Interfaces:**
- Consumes: `proxy_hosts::{LocationInput, normalize_locations, check_domains, check_ssl, apply, OWNER_SITE}`, `access_lists::check_access_list`, `domains::normalize_domains`, `users::path_id`, `auth_layer::{CurrentUser, effective_role, ADMIN}`, `middleware::is_multipart_upload`, `repo_hooks::{site_hook, remove_webhook}`, `Manager::clear_cache`.
- Produces routes `/sites` and `/sites/{id}` (both also with a trailing slash), `/sites/{id}/deployments`, `/sites/{id}/deployments/{deploymentID}/activate`, `/sites/{id}/deployments/{deploymentID}`, `/sites/{id}/previews`, `/sites/{id}/previews/{preview}`.
- Produces `sites::{load_site(st, id: &str) -> Result<Site, ApiError>, activate(st, site, deployment)}`, `AppState::publish(site_id, deployment_id)`, `previews::{preview_slug(&str) -> String, preview_domain(st), preview_url(st, &Site, preview: &str) -> String, status_url, remove_preview(st, site_id, &str)}`.

- [ ] **Step 1: Tests.** Port Go's six. Then:
  - `upload_errors_come_in_go_order`: unknown site 404, no `X-Dockfly-Upload` header, not multipart, no file, a bad zip (`deployment_invalid` with the detail).
  - `upload_too_large`: with `max_upload_mb = 1`, 413 with `"max_mb": 1`, for a declared and for a chunked body; nothing is left in the site folder.
  - `dropped_upload_leaves_nothing_behind`: close the socket mid-body; the staging folder and spool file disappear and no row exists.
  - `folder_upload_paths`: `file:../../x` and `file:/etc/x` stay inside; `file:a/b.html` keeps its path.
  - `active_deployment_cannot_be_deleted` (409), `deployment_of_another_site_is_404`, `delete_site_removes_files_and_webhook`.
  - `published_site_is_served`: create, upload and read through the proxy; activating an old version changes the answer at once; ten production deployments and three per preview are kept.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. Validation order as `readSite`: domains, access list, SSL, the locations' lists; then `checkSiteRouting` (locations or access list changed by a non-admin → 403 `site_routing_admin_only`). The upload route gets `DefaultBodyLimit::max(max_upload_mb << 20)`; a length error at any stage maps to `upload_too_large`. A zip is spooled and extracted in `spawn_blocking`; `file:` parts are written chunk by chunk with `StagedFile`. `shortcut:` those chunk writes block the worker briefly; move them to a blocking task if uploads slow the panel. Row, rename and publish run in one spawned task. Deleting a site: webhook, row, apply, files, cache.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: sites and previews API`.

---

### Task 11: Git accounts, settings and repository links

**Files:**
- Modify: `rs/src/api/git.rs`
- Test: `rs/tests/git.rs`

**Interfaces:**
- Consumes: Tasks 6, 7, 10; `oauth::sync_github_webhooks(st: &AppState, public_url: &str) -> Vec<String>` (declared in Task 2, returning an empty list until Task 12).
- Produces routes `/git/connections` (with a trailing slash too), `/git/connections/{id}`, `/git/connections/{id}/repos`, `/git/connections/{id}/branches`, `/settings`, `/sites/{id}/git`, `/sites/{id}/git/env`.

- [ ] **Step 1: Tests.** Port the Go tests mapped above. Then:
  - `tokens_are_sealed_and_never_returned`: create an account with a marker token; the marker is in no API response, no captured log line and not in the database file's bytes; `SecretBox::open` on the column returns it.
  - `connection_errors`: each code of `handleCreateConnection`, including a base URL of `http://169.254.169.254` → `git_token_check_failed`.
  - `site_link_validation`: every `git_*` code for a missing field, `..` in `root_dir` and `output_dir`, a bad image, a bad env name, a branch that does not exist.
  - `linking_warnings`: `webhook_warning` null, `webhook_public_url_missing`, `webhook_create_failed`.
  - `settings_partial_update`: only the sent fields change; access list `0` clears it; a missing list is refused; setting the preview domain changes routing at once.
  - `env_is_for_deployers`: a viewer gets 403 on `/git/env`, as `required_role` says.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. Order in `PUT /sites/{id}/git`: load the site, validate the fields, `repo_link_admin_only` when a non-admin changes account or repository, look up the account, check the branch, replace the webhook, save with `update_site_git`. The last two run in one spawned task, so a client that leaves cannot strand a webhook whose secret was never saved. The env is sealed as Go's JSON object. Unlinking removes the webhook and keeps the deployments.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: git accounts, settings and repository links`.

---

### Task 12: GitHub App and GitLab OAuth

**Files:**
- Modify: `rs/src/api/oauth.rs`
- Test: `rs/tests/oauth.rs`, units in `oauth.rs`

**Interfaces:**
- Consumes: `gitprovider::{github_app, gitlab_oauth}`, `repo_hooks::refuse_if_in_use`, `Resolver::{app, forget}`.
- Produces `StateStore::{issue(&self, OAuthState) -> String, take(&self, key: &str, kind: Kind) -> Option<OAuthState>}`, `sync_github_webhooks`, authed routes `/git/apps`, `/git/github/manifest` (POST), `/git/github/apps/{id}/install-url`, `/git/github/apps/{id}`, `/git/gitlab/apps`, `/git/gitlab/apps/{id}`, `/git/gitlab/authorize`, and public GET `/git/github/manifest`, `/git/github/setup`, `/git/gitlab/callback`.

- [ ] **Step 1: Tests.** Port the Go flows mapped above. Then:
  - `oauth_state_is_single_use_and_bound_to_its_kind`: unknown, reused, expired (15 min, with an injected clock) and wrong-kind states all fail with 400 and create nothing; the state is 24 random bytes in hex.
  - `setup_without_state_only_refreshes`: a callback with no panel state updates a known installation and never creates an account.
  - `callback_page_escapes_its_message`: an `error_description` with `<script>` is escaped; headers `Cache-Control: no-store` and `text/html`.
  - `app_secrets_are_sealed_and_never_returned`: client secret, webhook secret, private key, access and refresh tokens, checked as in Task 11.
  - `public_url_change_updates_app_webhooks`: `FakeGit` gets the new URL, and a failure becomes a warning.
  - `post_and_get_manifest_do_not_mix`: POST needs a session, GET does not.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. States live in memory only (a restart voids them, as in Go). `panel_url` accepts only http and https origins. Conversion or code exchange plus save run in one spawned task. Deleting an app checks its accounts with `refuse_if_in_use` and calls `forget`.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: GitHub App and GitLab OAuth`.

---

### Task 13: Webhooks, deploy hooks and builds

**Files:**
- Modify: `rs/src/api/{webhooks,builds}.rs`
- Test: `rs/tests/{webhooks,builds}.rs`

**Interfaces:**
- Consumes: `gitprovider::webhook`, `Manager::{enqueue, cancel, clear_cache, log_path}`, `previews::{preview_slug, remove_preview}`, `sites::load_site`, `RateLimit::per_ip`, `Store::get_site_by_deploy_hook`.
- Produces public POST `/hooks/github-app`, `/hooks/deploy/{token}`, `/hooks/{provider}/apps/{id}`, `/hooks/{provider}/{id}` behind one shared limiter of 120 per minute per IP; authed `/sites/{id}/builds`, `/sites/{id}/deploy-hook`, `/sites/{id}/cache`, `/builds/{buildID}` (also with a trailing slash), `/builds/{buildID}/logs`, `/builds/{buildID}/cancel`.

- [ ] **Step 1: Tests.** Port the Go flows mapped above. Then:
  - `unverifiable_webhooks_look_the_same`: unknown site, non-numeric ID, unlinked site, provider mismatch, empty stored secret, wrong signature and the apps path all give the same 401 status and body.
  - `webhook_body_limit`: over 5 MiB, and a body stalled past 15 s (paused clock) → 413 `webhook_body_too_large`, also for an unknown site.
  - `webhooks_need_no_json_header_or_session`; `webhook_rate_limit` (the 121st → 429).
  - `push_statuses`: each text of `handleSitePush`: queued, queued (preview), preview deleted, production branch deleted, branch not deployed; and `ignored` for a ping.
  - `github_app_push`: one push deploys every linked site of that repository and branch; another installation's push deploys none; `installation deleted` removes the accounts.
  - `deploy_hook`: create, use, replace (the old token → 404 `deploy_hook_not_found`), delete.
  - `log_stream`: `status` first, `log` chunks, `end`; the headers `text/event-stream`, `Cache-Control: no-cache`, `X-Accel-Buffering: no`; a multi-byte character split across two reads arrives whole; a finished build streams its whole log and ends; a client that leaves ends the task.
- [ ] **Step 2:** Run; expect FAIL.
- [ ] **Step 3:** Implement. The body is read before any lookup, so timing does not reveal which sites exist. The log stream polls every 300 ms and sends chunks of at most 32 KiB as JSON strings, holding back an incomplete UTF-8 tail until the next read or the end. A webhook answers 202 as soon as the build is queued.
- [ ] **Step 4:** Run tests and clippy; PASS.
- [ ] **Step 5:** Commit: `Rust port: webhooks, deploy hooks and builds API`.

---

### Task 14: Parity against Go, measurements and docs

**Files:**
- Create: `rs/tests/sites_compat.rs`
- Modify: `rs/README.md`, `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md`

- [ ] **Step 1: Parity.** Start the Go binary and the Rust binary on two copies of `go-v0.9.0-sites`, with `fake-git-server.py` behind both, Docker absent and both proxies off. Compare status, JSON and the relevant headers for: every GET in scope as admin, deployer and viewer; the same sequence of writes on both (site create, update and delete, uploads as folder and zip, activate, link, manual build, signed push, preview push and branch deletion, settings, deploy hook); each error case of Tasks 10–13. Normalize IDs of random secrets, times and ports only. Compare the static servers with the requests in `cases.json`. Fix differences in the module that owns them, or list them in the README with a reason.
- [ ] **Step 2: Downgrade.** Run Go on the data directory Rust wrote in Step 1: sites, previews, accounts and builds list the same, and a new upload works. This also covers phase 1's pending downgrade check for these tables.
- [ ] **Step 3: Automated regression.** `sites_compat.rs`: Rust on `go-v0.9.0-sites` against JSON answers recorded from Go in Step 1, stored next to the fixture.
- [ ] **Step 4: Panel check.** With the real frontend: walk the proxy pages left from phase 2 (hosts, redirects, streams, access lists, certificates: create, edit, delete), then create a site, upload a folder, roll back, link a repository from the fake server, watch a build log, open a preview. Note what the OAuth popup does with the inline script under the CSP.
- [ ] **Step 5: Measurements** in the README table, a "Rust phase 3" column with the same commands as phase 2: binary (glibc and musl), image, idle RSS; plus RSS after a 100 MiB zip upload, and requests per second for one small file through the proxy against Go.
- [ ] **Step 6: Docs.** README: the new variables, sites and builds without Docker, known differences. Roadmap: "Carried from phase 3" with:
  - **Phase 4:** a `ContainerBuild` implementation, passed to `BuilderConfig`; the four Docker builder tests and the egress proxy tests; app domains in `check_domains`; app pushes and `/hooks/{provider}/apps/{id}`; the full apps model behind `app_names_using_connections`; the `/api/apps` assertion of `TestDeployerCannotLinkRepos`.
  - **Phase 5:** `Hooks::on_finish` (build notifications, `TestBuildFailureIsNotified`).
  - **Phase 6:** the CLI and MCP deploy paths over the upload API.
  - **User decisions still open:** the CSP on the OAuth result page.
  - Phase 2's pending items that are still pending, and any difference found in Steps 1–4.
- [ ] **Step 7:** Run the full suite and clippy, and build the image with `rs/Dockerfile` from the repo root. Commit: `Rust port: phase 3 parity check`.
