# Rust port, phase 1: foundation — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Rust binary in `rs/` that opens an existing Go-created `/data`, serves the React panel, and handles setup, login (with 2FA), logout, users, invites and API tokens exactly like the Go server.

**Architecture:** One crate, `rs/`, modules mirroring the Go packages (`store`, `secrets`, `auth`, `api`). axum router with the same middleware order as `internal/api/routes.go`. SeaORM entities map the existing tables; a small migration runner applies `internal/store/migrations/*.up.sql` using Go's `schema_migrations` table.

**Tech Stack:** Rust (edition 2024, toolchain ≥ 1.99), axum 0.8, tokio, sea-orm 2.0 (`sqlx-sqlite`, `runtime-tokio`, `macros`), bcrypt, hmac + sha2, aes-gcm, totp (RFC 6238, SHA-1, 6 digits, 30 s, as `internal/auth/totp.go`), rust-embed, tracing, reqwest (tests only).

**Spec:** `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md`, plus the Go code named in each task, which is the behavioral spec.

## Global Constraints

- Environment variables and defaults as in `cmd/dockfly/main.go`: `DOCKFLY_DATA_DIR=/data`, `DOCKFLY_DATABASE_URL=<data>/dockfly.db` (only a SQLite path is accepted; a `postgres://` or `mysql://` URL fails at startup with a message saying the Rust build supports SQLite only), `DOCKFLY_LISTEN=:81`, `DOCKFLY_TRUSTED_PROXIES`.
- SQLite pragmas as Go: `journal_mode=WAL`, `busy_timeout=5000`, `foreign_keys=1`, one open connection.
- Error body: `{"error": <message with {param} filled>, "code": <code>, "params"?: {...}}`, same codes and messages as `internal/api/errors.go` and each handler file's `newError` calls.
- Unknown JSON fields are rejected (`invalid_json`, 400), as `decode` in `internal/api/server.go:334`, body limit 1 MiB.
- Session token format `userID.version.expiry.signature` (HMAC-SHA256, base64url without padding) and ticket format `purpose.id.expiry.signature`, from `internal/auth/auth.go`. Session TTL 7 days.
- Encrypted values are `nonce(12) || AES-256-GCM ciphertext` with the 32-byte `encryption.key`, from `internal/secrets`.
- Passwords: bcrypt cost 10 (Go's `DefaultCost`).
- Comments, errors and logs in English. Commit messages in English, no co-author line.

## Review Focus

1. **A Go-created database with data in it** (users, sessions, tokens, 2FA secrets): the Rust binary must log the same user in with the same password and the same TOTP, and must not re-run any migration. Pinned in Task 2 and Task 3.
2. **A session cookie issued by the Go server** stays valid after switching to the Rust binary (same `secret.key`). Pinned in Task 3.
3. **A browser request from another origin** to a state-changing endpoint is rejected (Go uses `http.CrossOriginProtection`: `Sec-Fetch-Site: cross-site`, or an `Origin` host that differs from `Host`). Pinned in Task 4.
4. **Brute force:** the 11th login attempt from one IP within a minute gets 429 `too_many_attempts`; the 2FA step has its own counter. Pinned in Task 5.
5. **An API token** (`dfy_…`) cannot reach `/api/auth/*`, `/api/tokens*` or `/api/users*` (403 `panel_only`), and the last active admin cannot be deleted or demoted. Pinned in Task 6.

---

### Task 1: Scaffold the crate and the branch

**Files:**
- Create: `rs/Cargo.toml`, `rs/src/main.rs`, `rs/src/config.rs`, `rs/.gitignore`
- Delete: the uncommitted spikes `rust/`, `rust-lite/`, `rust-seaorm/` (measurements are in this plan's roadmap context; nothing else depends on them)

**Interfaces:**
- Produces: `config::Config { data_dir: PathBuf, database_path: PathBuf, listen: SocketAddr, trusted_proxies: Vec<IpNet> }` and `Config::from_env() -> anyhow::Result<Config>`.

- [ ] **Step 1:** `git switch main && git switch -c port/rust`, then delete the three spike directories.
- [ ] **Step 2: Write the failing test** `config::tests::defaults_and_sqlite_only`: with no variables set, `data_dir == "/data"`, `database_path == "/data/dockfly.db"`, `listen == 0.0.0.0:81`; with `DOCKFLY_DATABASE_URL=postgres://x` it returns an error whose text contains `SQLite`.
- [ ] **Step 3:** Run `cargo test -p dockfly config` in `rs/`. Expected: FAIL (does not compile).
- [ ] **Step 4:** Implement `Config::from_env` (read variables through a `fn(&str) -> Option<String>` so the test does not touch the process environment). `DOCKFLY_LISTEN=":81"` means all interfaces, port 81. `DOCKFLY_TRUSTED_PROXIES` is a comma-separated list of IPs or CIDRs, as `trustedProxies` in `cmd/dockfly/main.go`.
- [ ] **Step 5:** Run the test. Expected: PASS. `cargo clippy -- -D warnings` is clean.
- [ ] **Step 6:** Commit `Rust port: scaffold the crate and its configuration`.

### Task 2: Store and migrations compatible with Go

**Files:**
- Create: `rs/src/store/mod.rs`, `rs/src/store/migrate.rs`, `rs/src/store/entities/{user,setting,api_token}.rs`
- Test: `rs/tests/store_migrations.rs`, fixture `rs/tests/fixtures/go-v0.9.0.db`

**Interfaces:**
- Produces: `Store::open(path: &Path) -> anyhow::Result<Store>`; `Store::db(&self) -> &DatabaseConnection`; SeaORM entities `user`, `setting`, `api_token` with the columns of the existing tables (read them from `internal/store/migrations/*.up.sql` and `internal/store/store.go` / `tokens.go`).

- [ ] **Step 1:** Produce the fixture: build the Go server from `main`, run it with an empty data dir, create the admin through `POST /api/setup`, enable 2FA, create an API token, stop it, and copy `dockfly.db`, `secret.key` and `encryption.key` to `rs/tests/fixtures/go-v0.9.0/`. Record the admin's email, password, TOTP secret and token in `rs/tests/fixtures/go-v0.9.0/README.md` (test-only values).
- [ ] **Step 2: Write the failing tests:**
  - `fresh_db_applies_every_migration`: `Store::open` on an empty path creates every table and `schema_migrations` holds one row per `*.up.sql` file, `name` = the 14-digit prefix (e.g. `20261112000022`).
  - `go_db_is_left_as_is`: opening a copy of the fixture adds no row to `schema_migrations` and the admin row is unchanged.
  - `legacy_db_is_adopted`: a DB with `PRAGMA user_version = 3` and the `users` table already present gets the init migration marked as applied instead of run (as `adoptLegacy` in `internal/store/store.go`).
  - `failed_migration_is_retried`: a migration that errors is not recorded, and the next `open` runs it again.
- [ ] **Step 3:** Run `cargo test --test store_migrations`. Expected: FAIL.
- [ ] **Step 4:** Implement the runner in `migrate.rs`: embed `../internal/store/migrations/*.up.sql` at compile time (`include_dir` or a `build.rs` that lists them), create `schema_migrations` and `schema_migration_locks` with Go's exact DDL if missing, run each pending file in a transaction, then insert its row with `group_id` = previous max + 1. Same pragmas and single connection as Global Constraints.
- [ ] **Step 5:** Run the tests. Expected: PASS.
- [ ] **Step 6:** Commit `Rust port: open the Go database and apply its migrations`.

### Task 3: Secrets, sessions, passwords and TOTP compatible with Go

**Files:**
- Create: `rs/src/secrets.rs`, `rs/src/auth/mod.rs`, `rs/src/auth/totp.rs`
- Test: unit tests in each file, plus `rs/tests/go_compat.rs` against the fixture

**Interfaces:**
- Produces: `Box::load_or_create(path) -> Result<Box>`, `Box::seal(&[u8]) -> Vec<u8>`, `Box::open(&[u8]) -> Result<Vec<u8>, DecryptError>`; `Signer::load_or_create(path)`, `Signer::issue(user_id: i64, version: i64) -> (String, SystemTime)`, `Signer::verify(&str) -> Result<(i64, i64), InvalidSession>`, `Signer::issue_ticket(purpose, user_id, ttl) -> String`, `Signer::verify_ticket(purpose, &str) -> Result<i64, InvalidSession>`; `hash_password(&str) -> String`, `check_password(hash, password) -> bool`, `dummy_hash() -> &'static str`; `totp::generate(secret_b32, unix_time) -> String`, `totp::verify(secret_b32, code, unix_time) -> bool` with the same skew window as `internal/auth/totp.go`.

- [ ] **Step 1: Write the failing tests** by porting `internal/auth/*_test.go` and `internal/secrets/*_test.go` one to one, and add in `go_compat.rs`:
  - `opens_go_encrypted_totp_secret`: the fixture's 2FA secret column opens with the fixture's `encryption.key` and generates the code the README's secret generates.
  - `verifies_go_session_cookie`: a token issued by the Go server (record one in the fixture README in Task 2 Step 1) verifies with the fixture's `secret.key`.
  - `checks_go_bcrypt_hash`: the fixture admin's hash accepts the README password and rejects another.
- [ ] **Step 2:** Run `cargo test auth secrets --test go_compat`. Expected: FAIL.
- [ ] **Step 3:** Implement. Key files are read and created with mode 0600; a `secret.key` shorter than 32 bytes and an `encryption.key` not exactly 32 bytes are errors, with the Go messages.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: sessions, passwords, TOTP and encryption compatible with Go`.

### Task 4: API skeleton, middleware and the panel

**Files:**
- Create: `rs/src/api/mod.rs` (router), `rs/src/api/errors.rs`, `rs/src/api/middleware.rs`, `rs/src/api/json.rs`, `rs/src/web.rs`
- Test: `rs/tests/api_basics.rs` with a helper `rs/tests/common/mod.rs` that starts the app on a random port over a temp data dir and returns a cookie-keeping `reqwest::Client`

**Interfaces:**
- Produces: `ApiError { status: StatusCode, code: &'static str, message: &'static str, params: BTreeMap<String, String> }` implementing `IntoResponse` with the Global Constraints body; `ApiError::with(key, value) -> ApiError`; extractor `JsonBody<T: DeserializeOwned>` that enforces the 1 MiB limit and unknown-field rejection (`#[serde(deny_unknown_fields)]` on request structs) and maps failures to `invalid_json`; `AppState { store, signer, secrets, config }`; `api::router(state) -> Router`; `web::spa()` serving `web/dist` embedded with rust-embed, `index.html` for unknown non-`/api` paths.
- Consumes: `Store`, `Signer`, `Box`, `Config` from Tasks 1–3.

- [ ] **Step 1: Write the failing tests** by porting `internal/api/csrf_test.go` and the basics in `api_test.go`, and add:
  - `unknown_api_route_is_json_404`: `GET /api/nope` → 404, body code `route_not_found`.
  - `security_headers_present`: any response carries the four headers and the exact CSP string from `securityHeaders`; HSTS only with `X-Forwarded-Proto: https`.
  - `non_json_post_is_415`: `POST /api/auth/login` with `Content-Type: text/plain` and a body → 415 `json_required`.
  - `cross_site_post_is_rejected`: `Sec-Fetch-Site: cross-site` on a POST → 403; same with `Origin: https://evil.example` and `Host: panel.example`.
  - `spa_fallback`: `GET /apps/3` returns `index.html` with `text/html`.
- [ ] **Step 2:** Run `cargo test --test api_basics`. Expected: FAIL.
- [ ] **Step 3:** Implement the middleware in the Go order: request id, client IP (trusted proxies, as `clientIP` in `middleware.go`), request log, panic recovery (`internal_error`), security headers; under `/api`: no-cache, cross-origin protection, JSON-only. Wire `main.rs` to `Config::from_env`, `Store::open`, the key files, and serve on `listen` with graceful shutdown on SIGINT/SIGTERM.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: API skeleton, middleware and the embedded panel`.

### Task 5: Setup, login, 2FA, logout and me

**Files:**
- Create: `rs/src/api/session.rs` (setup status, setup, login, logout, me, session cookie), `rs/src/api/two_factor.rs`, `rs/src/api/auth_layer.rs` (require session or API token, role check), `rs/src/api/rate_limit.rs`
- Test: `rs/tests/auth.rs`, `rs/tests/two_factor.rs`

**Interfaces:**
- Produces: extractor `CurrentUser { user: user::Model, token: Option<api_token::Model> }`; `require_role(min: Role)` layer using `requiredRole` and `effectiveRole` from `internal/api/users.go`; `RateLimit::per_ip(10, Duration::from_secs(60))` layer answering 429 `too_many_attempts`.
- Consumes: Task 4's `ApiError`, `JsonBody`, `AppState`.

- [ ] **Step 1: Write the failing tests** by porting the setup/login/logout/me cases of `internal/api/api_test.go` and all of `two_factor_test.go`, plus:
  - `go_admin_logs_in`: against a copy of the Go fixture, login with the README credentials returns the MFA ticket, and `/api/auth/login/2fa` with the current TOTP sets the session cookie; `/api/auth/me` then returns the admin.
  - `login_is_rate_limited`: 10 wrong logins from one IP, the 11th → 429; a 2FA attempt right after is not limited.
  - `unknown_email_takes_bcrypt_time`: login with an unknown email still calls `check_password` against `dummy_hash` (assert through a counter or by timing ≥ half of a known-user failure).
- [ ] **Step 2:** Run `cargo test --test auth --test two_factor`. Expected: FAIL.
- [ ] **Step 3:** Implement following `internal/api/server.go` (setup, login, logout, me, `sessionCookieName`, `cookieSecure`), `two_factor.go` and `middleware.go` (`requireAuth`). Cookie: `HttpOnly`, `SameSite=Strict`, `Path=/`, `Secure` when the request is HTTPS, 7-day expiry.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: setup, login with 2FA, logout and sessions`.

### Task 6: Users, invites and API tokens

**Files:**
- Create: `rs/src/api/users.rs`, `rs/src/api/tokens.rs`, `rs/src/api/account.rs` (change password, invite/reset links)
- Test: `rs/tests/users.rs`, `rs/tests/tokens.rs`

**Interfaces:**
- Consumes: `CurrentUser`, `require_role`, `ApiError`, `JsonBody`, `Signer::issue_ticket`.

- [ ] **Step 1: Write the failing tests** by porting `internal/api/users_test.go` and `tokens_test.go` one to one, plus:
  - `token_cannot_manage_panel`: with a `dfy_…` bearer token of an admin, `GET /api/users`, `POST /api/tokens` and `POST /api/auth/password` → 403 `panel_only`.
  - `last_admin_is_protected`: deleting or demoting the only active admin → 409 `last_admin`; an admin who hasn't accepted the invite doesn't count.
- [ ] **Step 2:** Run `cargo test --test users --test tokens`. Expected: FAIL.
- [ ] **Step 3:** Implement following `internal/api/users.go`, `tokens.go` and the invite handlers in `routes.go` (`/api/invite/{token}`). Token secrets are stored hashed as Go stores them (read `internal/store/tokens.go`), so tokens created by Go keep working.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: users, invites and API tokens`.

### Task 7: Parity check against the panel

**Files:**
- Create: `rs/Dockerfile` (musl static on `scratch`, panel only; Traefik arrives in phase 2), `rs/README.md` (how to build and run)

- [ ] **Step 1:** `cd web && npm run build`, then `cargo build --release` in `rs/` and run it with `DOCKFLY_DATA_DIR` pointing at a copy of a real Go `/data`.
- [ ] **Step 2:** In the browser: log in with 2FA, open Settings → Users, invite a user, accept the link, create and revoke an API token, log out. Every screen of phase 1 behaves as on the Go server; screens of later phases show their API errors (404 JSON) without breaking the app.
- [ ] **Step 3:** Run `cargo test` and `cargo clippy --all-targets -- -D warnings`. Expected: all green.
- [ ] **Step 4:** Build the image for amd64 and record binary size, compressed image size and idle RSS in `rs/README.md`.
- [ ] **Step 5:** Commit `Rust port: phase 1 parity check`.
