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
| 4 | Apps: Docker, builder, egress, console, jobs, usage, database backups | `docker`, `apps`, `builder`, `egress`, `dbbackup`, `probe`, `sysinfo`, `api` (apps, db_backups) | ~5,500 / ~1,400 |
| 5 | Backups, object storage, notifications, traffic, monitors | `backup`, `objstore`, `notify`, `traffic`, `api` (backup, notifications, monitors) | ~2,500 / ~1,000 |
| 6 | Multi-server, self-update, CLI, MCP | `tunnel`, `agent`, `dockerproxy`, `selfupdate`, `cli`, `cmd/dockfly`, `api` (servers, mcp) | ~3,500 / ~800 |

The former phase 7 (the proxy) was merged into phase 2.

After phase 6: switch the Dockerfile to the Rust binary (static musl on `scratch`, amd64 + arm64), release, and delete the Go code.

## Carried from phase 2

Phase 2 is done (`rs/`, 244 tests; Go v0.9.0 and Rust answer the same JSON on the proxy fixture). Items left for later phases:

- **Phase 3:** sites, apps and previews in the routing snapshot (filled empty today); `check_domains`, `/certificates` and access-list usage must also look at sites; the static table.
- **Phase 4:** the same for apps; Docker reachability for `docker` targets, `/docker/containers` (a stub today), stream `published` (`null` today), `docker_available` (`false` today).
- **Phase 5:** traffic metrics (in-process counters replace Traefik's Prometheus entrypoint), certificate-error notifications, `acme-account.json` in the backup (Go's backup has no such file).
- **Phase 6:** remote route pushes and the agent's proxy; the `healthcheck` subcommand, which the Dockerfile's `HEALTHCHECK` runs.
- **Frontend wording:** the panel header still says "Traefik".
- **Before release:** a limit on connections per client IP (an open HTTP/2 request body has no read limit); try `panic = "abort"` and `cargo bloat` for size; release note that DNS providers outside the nine in the catalog can't renew.
- **Pending from phase 2:** the ACME end-to-end run against Pebble and the arm64 image build. The browser walk of the proxy pages joins phase 3's panel check.

## Carried from phase 1

Phase 1 is done (`rs/`, 69 tests). Items left for later phases:

- **Phase 2:** the session cookie name and `Secure` flag must follow the Traefik supervisor as in Go (`sessionCookieName`/`cookieSecure`); today they follow `X-Forwarded-Proto` (`shortcut:` comment in `rs/src/api/session.rs`). Rename `secrets::Box` before it spreads. Decide trailing-slash routes once (chi accepts `/x/`; likely a NormalizePath layer). Every new time column uses `GoTime`.
- **Phase 6:** `reset-2fa` CLI subcommand (`two_factor::reset_2fa` exists); `DOCKFLY_LOG_LEVEL`; `LoginInput` should accept `name`/`setup_token` like Go if the CLI or MCP sends them.
- **Before the Dockerfile switch:** run Go v0.9.0 once against a fixture copy that Rust has written to (downgrade check); build and test the arm64 image; CI must build `web/dist` before `cargo test`.
- **Known differences kept:** idle keep-alive connections close after 10 s (Go: 2 min); DB errors on session lookup answer 500 (Go: 401); `JsonBody` is stricter than Go's decoder (case-sensitive names, no trailing data, no `null` strings); no `X-RateLimit-*` headers.
