# Rust port: roadmap

Port the Dockfly backend (Go, ~23,000 lines in `internal/` and `cmd/`, ~8,000 lines of tests) to Rust. The React frontend in `web/` and the HTTP API stay as they are.

## Decisions

- **Stack:** axum 0.8, tokio, SeaORM 2.0 (SQLite only), bollard 0.22, tracing. No web framework on top (the Laravel Rust spike measured 23–34 MB for two endpoints; plain libraries measured 2.9 MB).
- **Database:** SQLite only for now. PostgreSQL and MySQL, which the Go version supports, are dropped until someone asks for them.
- **Existing installations upgrade in place:** the Rust binary opens the same `dockfly.db`, `secret.key` and `encryption.key` the Go version wrote. It reuses the SQL files in `internal/store/migrations/` and the same `schema_migrations` bookkeeping, so it applies only migrations Go has not.
- **The Go code is the spec.** Each phase ports a set of Go packages together with their tests. A Go test becomes a Rust test with the same inputs and assertions. Error codes and JSON shapes stay byte-compatible, because the frontend and the MCP clients read them.
- **Where:** the crate lives in `rs/` on the `port/rust` branch. Go keeps working on `main` until the Rust binary reaches parity, then the Dockerfile switches.
- **Traefik stays until phase 7.** Phases 2–6 generate the same Traefik configuration the Go code does; phase 7 replaces Traefik with a proxy in the binary (Pingora + instant-acme).

## Phases

Each phase is its own plan, written when the previous one is done, and ends with a working binary.

| # | Phase | Go packages | Lines (code / tests) |
|---|---|---|---|
| 1 | Foundation: store, migrations, secrets, auth, setup, login, 2FA, users, invites, API tokens, frontend serving | `store` (core), `secrets`, `auth`, `api` (server, middleware, errors, users, two_factor, tokens) | ~2,000 / ~900 |
| 2 | Proxy hosts, redirects, streams, access lists, certificates, Traefik config | `routing`, `traefik`, `api` (proxy_hosts, access_lists, certificates, locations) | ~2,500 / ~900 |
| 3 | Static sites, git providers, OAuth, webhooks, previews | `pages`, `gitprovider`, `gitauth`, `api` (sites, git, oauth, webhooks, previews) | ~3,500 / ~1,700 |
| 4 | Apps: Docker, builder, egress, console, jobs, usage, database backups | `docker`, `apps`, `builder`, `egress`, `dbbackup`, `probe`, `sysinfo`, `api` (apps, db_backups) | ~5,500 / ~1,400 |
| 5 | Backups, object storage, notifications, traffic, monitors | `backup`, `objstore`, `notify`, `traffic`, `api` (backup, notifications, monitors) | ~2,500 / ~1,000 |
| 6 | Multi-server, self-update, CLI, MCP | `tunnel`, `agent`, `dockerproxy`, `selfupdate`, `cli`, `cmd/dockfly`, `api` (servers, mcp) | ~3,500 / ~800 |
| 7 | Replace Traefik with an in-process proxy | new | — |

After phase 6: switch the Dockerfile to the Rust binary (static musl on `scratch`, amd64 + arm64), release, and delete the Go code.
