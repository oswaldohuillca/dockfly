# Rust port, phase 5: backups, object storage, notifications, traffic and monitors — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Rust binary downloads and restores Dockfly's full backup (plain or password-encrypted, Go's format both ways), stores database backups on S3-compatible storage, sends notifications (email, Discord, Slack, Telegram, webhook) for builds, deploys, jobs, backups, certificates, containers and server resources, and fills the traffic charts from the Pingora proxy.

**Architecture:** `backup` is Go's `internal/backup` (tar.gz of the SQLite snapshot plus key and data files, chunked AES-256-GCM with scrypt, staged restore applied at startup). `objstore::S3` signs requests with SigV4 over the existing reqwest client. `notify::Dispatcher` fans events out to channels in spawned, time-bounded tasks; the phase-3/4 hooks (`builder::Hooks::on_finish`, `apps::Hooks`, `dbbackup::Manager::set_on_finish`) and a new `CertTracker` error hook call it. `traffic::Meter` is a set of in-process counters the proxy's `logging` phase feeds per router; a minute collector moves them into `traffic_minutes`, the table Go's Prometheus scraper filled. `sysinfo` reads `/proc` for the resource monitor.

**Tech Stack:** phase 4's stack plus `scrypt` (backup encryption), `tokio-rustls` and `rustls-platform-verifier` as direct dependencies (SMTP over TLS). No S3 SDK and no mail crate: see Decisions.

**Spec:** `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md` (phase 5, the phase 5 lines of "Carried from phase 2/3/4"). Behavior: `internal/backup`, `internal/objstore/s3.go`, `internal/notify`, `internal/traffic` (`collector.go`, `query.go`, `Owner` and `Quantile` of `scrape.go`), `internal/sysinfo`, `internal/api/{backup,notifications,monitors,traffic}.go`, the storage half of `internal/api/db_backups.go` and `OnDBBackupFinished`, `internal/store/{notifications,traffic}.go`, the backup parts of `cmd/dockfly/main.go` (`ApplyPending`, `backupCommand`, exit code 75), `traefik.LatencyBuckets`, and their tests.

## Global Constraints

- **Nobody compiles or runs anything until every phase is written** (user rule, 2026-12-21). No `cargo`, no `rs/dev.sh`, no `docker build`, no Go capture runs. Implementers write code and tests by reading; reviewers only read. Each task names its tests with exact assertions; "check by reading" replaces every "run it and see it fail/pass" step. The roadmap's "Final verification" builds, tests and fixes everything at the end.
- An API is never guessed: every call into `scrypt`, `aes-gcm`, `tokio-rustls`, `rustls-platform-verifier`, `reqwest`, `tar` and the vendored `pingora-proxy` is checked against the source in `~/.cargo/registry/src/*/` or `rs/vendor/`. Each task's commit body lists the signatures it checked.
- `Cargo.lock` is not edited by hand. Task 1 edits `Cargo.toml`; the first build of the final verification updates the lockfile (every new crate is already in the local registry).
- New dependencies are MIT or Apache-2.0 (or dual). TLS stays rustls with ring: no openssl, no aws-lc (`tokio-rustls` with `default-features = false`).
- The Go code is the spec. Error codes, statuses and JSON shapes (key order included) stay the same as Go, because `web/` is unchanged; copy messages verbatim. Phases 1–4's known differences still apply.
- Code, comments, docs and commits are in English. Commits have no co-author trailer and never use `git add -A`; stage files by name.
- At most two implementers at once, each in its own worktree. Task 1 declares every module, `AppState` field, route mount and background start, so later tasks never edit `rs/src/lib.rs`, `rs/src/api/mod.rs` or `rs/Cargo.toml`. A task edits only the files its "Files" list names.
- **Secrets** (S3 secret key, SMTP password, webhook URLs and secrets, Telegram bot token, the backup encryption password) are sealed with `SecretBox` at rest, answered only as Go's mask `••••••••`, and never appear in a log line, an error `detail`, a channel's `last_error` or a `Debug` output (no `derive(Debug)` on types that hold them). The exceptions are Go's: the full backup download carries the keys, by design.
- Every network call made from a hook or a loop is bounded: notifier 1 min per event, 30 s per channel, 20 s per HTTP request, 15 s SMTP connect; S3 connect 30 s. Hooks stay spawned, as in phase 4.
- Blocking work (tar, gzip, scrypt, AES over a stream, `/proc` reads) runs in `spawn_blocking` or behind `SyncIoBridge`.
- Every time column and JSON time uses `GoTime`; floats in JSON use `go_float` (`rs/src/store/apps.rs`).
- Out of scope (phase 6): remote servers in the monitors (`checkRemote`, remote stats, `server_down`/`server_up`), `/servers/{id}/stats`, `/system/update`, MCP. PostgreSQL/MySQL paths (`errBackupExternalDB`, `TestBackupWithoutLocalDatabase`) are dropped with the databases.

### On-disk layout (unchanged from Go, plus one file)

| Path under `<data>` | Content |
|---|---|
| `.backup-<random>.db` | `VACUUM INTO` snapshot while a backup is written; deleted afterwards. |
| `.restore-staging/` | A restore being validated; deleted on failure. |
| `restore-pending/` (+ `.keep`) | A validated restore, applied at the next start before the database opens. |
| `before-restore-<YYYYMMDD-HHMMSS>/` | The data a restore replaced. |
| Backup members | `dockfly-backup.json`, `dockfly.db`, `secret.key`, `encryption.key`, `traefik/acme.json`, **`acme-account.json`** (new: Rust's ACME account; Go ignores it on restore), `sites/**`, `db-backups/**`, skipping `.staging-*`. |

## Decisions

- **S3: no crate; port Go's SigV4 (≈150 lines) on `hmac` + `sha2` + `reqwest`, all in the tree.** Go dropped the SDK on purpose, and `TestSigV4AWSExample` pins the signature byte for byte. Candidates checked: `aws-sdk-s3` (heavy: smithy runtime, its own HTTP stack); `aws-sigv4` 1.7.1 (in the registry, Apache-2.0, but pulls `aws-smithy-*`, `p256`, `crypto-bigint`, `time` and an `aws-lc-rs` path); `rusty-s3` (sans-IO and small, but BSD-2-Clause, outside the licence rule); `rust-s3` (MIT, brings its own client stack and features to tame); `object_store` (Apache-2.0, a whole abstraction with retries, far beyond put/get/delete). The error body is parsed for `<Code>` and `<Message>` by a small text scan (no XML crate). The client is the phase-3 safe client: `SafeResolver` drops link-local and unspecified answers (cloud metadata), loopback and private stay allowed for MinIO, as Go's `egress.SafeTransport`. Redirects are not followed (a signed request must not be re-sent elsewhere); Go follows them.
- **SMTP: a small client over `tokio` + `tokio-rustls`, not `lettre`.** Go uses `net/smtp`, which is just EHLO, STARTTLS, AUTH PLAIN, MAIL, RCPT, DATA, QUIT; that is ≈150 lines. `lettre` (MIT) is not in the local registry, so its API can't be checked by reading, and it adds address parsing and builders nothing here needs. Certificates are checked with `rustls-platform-verifier` (what reqwest 0.13 uses; the image ships `/etc/ssl/certs/ca-certificates.crt`). Kept from `net/smtp`: `AUTH PLAIN` is refused over a connection that is neither TLS nor to `localhost`/`127.0.0.1`/`::1` (`unencrypted connection`); `MAIL`/`RCPT` arguments with CR or LF are refused (`smtp: A line must not contain CR or LF`); DATA is dot-stuffed and ends with `\r\n.\r\n`; the EHLO name is `localhost`.
- **Backup crypto:** `scrypt` 0.12 (`default-features = false`, N = 2^15, r = 8, p = 1, 32-byte key) and `aes-gcm` 0.11 (already used). Format exactly Go's: `DFLYENC1` | salt(16) | nonce prefix(8) | chunks of `flag(1) | len(4, BE) | ciphertext`, nonce = prefix | counter(4, BE) starting at 1, AAD = flag, plaintext chunks of 64 KiB, the last one (flag 1) always present.
- **Traffic: in-process counters.** Go scraped Traefik's `/metrics` every minute, kept the previous reading and stored the deltas. Rust has no exporter: `traffic::Meter` accumulates per owner (`requests`, `s4xx`, `s5xx`, `duration_sum`, cumulative `buckets` over Go's `LATENCY_BUCKETS = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10]` + `+Inf`), and the collector **takes** (swaps out) the map every minute, so there is no baseline, no `Delta` and no Prometheus parser (`Parse`, `TestParse` and `Delta` are not ported). The proxy feeds it from Pingora's `logging` callback, which runs once per request whatever answered it (upstream, redirect, auth 401/403, error page): owner = `traffic::owner(router.name)`, status = `session.response_written()`'s (none written → counted as a request in no class), duration = from `new_ctx` to `logging`. Requests with no router (ACME challenges, unknown hosts) are not counted, as Traefik's internal routers weren't. Rows still belong to the minute that just ended (`now / 60 − 1`), and two takes in one minute add up in the store. The map sits behind one `std::sync::Mutex` (a `shortcut:` comment: shard it if the proxy's requests per second drop measurably in the final verification).
- **The collector runs only with the proxy on** (Go: only with Traefik on). Pruning: every hour, rows older than 7 days.
- **Notification texts are Go's**, except the certificate-expiry message: "Traefik should have renewed it" becomes "Dockfly should have renewed it" (there is no Traefik). README known difference.
- **Panel restore restarts the process:** `AppState.restart: CancellationToken`; main treats it like SIGTERM (same drain) and then exits with 75, so Docker restarts the container, as Go. Main applies `restore-pending` before `AppState::open`.
- **`dockfly backup [file]` and `dockfly restore <file>` come with phase 5** (they are `backup`'s, not the remote CLI's): read before the config, as Go's `backupCommand`.
- **Monitors cover this server only.** Remote servers and their apps are phase 6; apps with a `server_id` are skipped.
- **`/backup-storage` check is bounded to 1 min** (Go uses the request context, which Rust handlers do not have, as phase 3 noted).

### Dependencies

Added to `Cargo.toml` in Task 1.

| Crate | Version | License | Reason |
|---|---|---|---|
| `scrypt` | `0.12.0`, `default-features = false` | MIT OR Apache-2.0 | Backup password key. New; pulls `pbkdf2` 0.13 and `salsa20` 0.11 (MIT OR Apache-2.0, in the registry). |
| `tokio-rustls` | `0.26.6`, `default-features = false`, `logging`, `tls12`, `ring` | MIT OR Apache-2.0 | SMTP TLS and STARTTLS. In the lockfile. |
| `rustls-platform-verifier` | `0.7.1` | MIT OR Apache-2.0 | SMTP certificate checks, as reqwest. In the lockfile. |

## Security-sensitive parts

| Part | Threat | Pinned by |
|---|---|---|
| **Restore upload** | A tar entry escaping the staging folder (`../`, absolute, symlink, hardlink), a tar bomb, a file outside the allowed set replacing something else, a non-admin or API-token restore, a restore without the password or setup code. | Task 4 `stage_rejects_bad_archives`, `stage_never_writes_outside`, `restore_permissions`. |
| **Backup encryption** | Truncation, a reordered or tampered chunk, a wrong password that decrypts garbage, a length field that allocates gigabytes. | Task 4 `decrypt_truncated_fails`, `decrypt_tampered_fails`, `chunk_length_is_bounded`. |
| **Channel secrets** | Webhook URLs, bot tokens, SMTP passwords or secrets in a response, in `last_error` (every user can read it), in `tracing` output or in the database in clear. | Task 3 `post_json_hides_url`; Task 5 `channel_secrets_never_leave`. |
| **S3 keys** | The secret key in `GET /backup-storage`, an error `detail` or a log; requests to cloud metadata through the endpoint; a signed request followed to another host. | Task 2 `s3_refuses_link_local`, `s3_does_not_follow_redirects`; Task 6 `storage_secret_is_masked`. |
| **SMTP** | A password sent in clear to a remote host; header or command injection through `from`, `to` or the title. | Task 3 `plain_auth_needs_tls`, `smtp_lines_refuse_crlf`, `subject_is_q_encoded`. |

## Review Focus

1. **A hostile or broken restore archive** (path escape, symlinks, 10 GiB + 1 byte, newer version, no database, an interrupted `apply_pending` resumed after a crash) must leave the running data untouched or finish the restore. Pinned in Task 4.
2. **Go ↔ Rust backups:** a Go backup (plain and encrypted) restores in Rust and the reverse; `acme.json` keeps mode 0600. Pinned in Task 4 by the format tests and the final verification's cross run.
3. **A dead notification channel or S3 endpoint** must never stall a build, deploy, backup or API handler, and its error must not carry the URL. Pinned in Task 3 (`slow_channel_is_bounded`) and Task 2 (`s3_errors_match_go`).
4. **Every proxied request is metered once, and only routed ones**: redirects, auth refusals and upstream errors count under their router; ACME and unknown hosts don't; a take never loses a request recorded at the same moment. Pinned in Task 2 (`meter_take_is_atomic`) and Task 6 (`proxy_meters_each_routed_request`).
5. **Monitors don't alert in a loop:** one `container_down` per outage and one recovery, one certificate alert per domain per day, resources with Go's hysteresis. Pinned in Task 5.

## Parallelism

| Wave | Tasks | Notes |
|---|---|---|
| A | 1 ∥ 2 | 1: `Cargo.toml`, `lib.rs`, `api/mod.rs`, `main.rs` (background starts), `store/`, empty-bodied API files, `tests/common/`. 2: `objstore.rs`, `traffic.rs`, `sysinfo.rs`, `gitprovider/http.rs` (visibility only). Task 1 does not create Task 2's files. |
| B | 3 ∥ 4 | 3: `notify/`. 4: `backup/`, `api/backup.rs`, `main.rs`. Both need 1. |
| C | 5 ∥ 6 | 5: `api/{notifications,monitors,publish}.rs`, `proxy/certs.rs`. 6: `api/{db_backups,traffic}.rs`, `proxy/service.rs`. 5 needs 3; 6 needs 2. |
| D | 7 | README, roadmap, final-verification list. |

Model tiers: standard = 1, 2, 6, 7; most capable = 3, 4, 5.

### Go tests and where they land

| Go tests | Task |
|---|---|
| objstore `TestSigV4AWSExample`, `TestObjectURL`, `TestS3Errors`; traffic `TestCollector` (rewritten for the meter), `TestDeltaAndQuantile` (quantile half), `TestSeries`, `TestOwner` (router names without `@file`); sysinfo `TestCPUPercent`, `TestMeminfo` | 2 |
| notify `TestHTTPSenders`, `TestEmail`, `TestDispatcher`, `TestPostJSONHidesURL` | 3 |
| backup `TestBackupRestoreRoundTrip`, `TestStageRejectsBadArchives`, `TestApplyPendingResumes`, `TestEncryptRoundTrip`, `TestDecryptWrongPassword`, `TestDecryptTruncatedFails`, `TestDecryptTamperedFails`, `TestIsEncryptedPlain`; api `TestBackupEndpoints` | 4 |
| api `TestNotificationChannels`, `TestBuildFailureIsNotified`, `TestResourceWatch` | 5 |
| api `TestBackupStorageSettings` (storage half) | 6 |
| Not ported: `TestParse` (no Prometheus text), `TestBackupWithoutLocalDatabase` (SQLite only). | — |

### Carried items and where they land

| Item | From | Task |
|---|---|---|
| `Hooks::on_finish` for builds, `TestBuildFailureIsNotified` | 3, 4 | 5 |
| Notifications for app deploys, failed jobs, failed backups (no-op hooks today) | 4 | 5 |
| Network calls in hooks are bounded | 3 (4/5) | 3 (the notifier's limits) |
| `acme-account.json` in the backup | 2, 3 | 4 |
| S3 in `objstore`, `/backup-storage`, storage half of `TestBackupStorageSettings` | 4 | 2, 6 |
| `sysinfo` and `TestResourceWatch` | 4 | 2, 5 |
| Traffic metrics from in-process counters | 2 | 2, 6 |
| Certificate-error notifications | 2 | 5 |

---

### Task 1: Skeleton and store

**Files:**
- Create: `rs/src/store/{notifications,traffic}.rs`, `rs/src/store/entities/{notification_channel,traffic_minute}.rs`, empty-bodied `rs/src/notify/{mod,senders,smtp}.rs`, `rs/src/backup/{mod,crypto}.rs`, `rs/src/api/{backup,notifications,monitors,traffic}.rs`, `rs/tests/common/capture.rs`, `rs/tests/store_notify.rs`
- Modify: `rs/Cargo.toml`, `rs/src/lib.rs`, `rs/src/api/mod.rs`, `rs/src/main.rs` (two calls only), `rs/src/store/mod.rs`, `rs/src/store/entities/mod.rs`, `rs/tests/common/mod.rs`

**Interfaces:**
- Produces `store::{NotificationChannel, TrafficMinute}`. `NotificationChannel { id, kind (JSON "type"), name, config_enc: Vec<u8> (never serialized), events: Vec<String>, enabled, last_error, last_sent_at: Option<GoTime>, created_at: GoTime }`, JSON keys in Go's order `id, type, name, events, enabled, last_error, last_sent_at, created_at`. `TrafficMinute { owner, minute: i64, requests, s4xx, s5xx: i64, duration_sum: f64, buckets: Vec<f64> }` (`buckets` stored as Go's JSON, `go_float` numbers).
- Produces on `Store`, all `Result<_, DbErr>`: `list_notification_channels()` (by id), `get_notification_channel(id) -> Option<_>`, `create_notification_channel(&mut NotificationChannel)` (sets `created_at`), `update_notification_channel(&NotificationChannel)` (only `name`, `config_enc`, `events`, `enabled`; `RecordNotFound` when gone), `delete_notification_channel(id)` (`RecordNotFound` when gone), `record_notification_result(id, error: &str)` (sets `last_error`; also `last_sent_at = now` when empty); `add_traffic(Vec<TrafficMinute>)` (one transaction; adds to an existing `(owner, minute)` row, buckets element-wise); `traffic(owner: &str, from_minute: i64)` (all owners when `""`, ordered by minute); `prune_traffic(before_minute)`; `snapshot(path: &Path)` (`VACUUM INTO ?` with the path bound, never formatted into the SQL).
- Produces `AppState` fields: `notify: Arc<notify::Dispatcher>` (built in `open` from `store` and `secrets`), `meter: Arc<traffic::Meter>` (shared with `ProxyShared` as `meter`), `restart: CancellationToken`. `ProxyShared` gains `pub meter: Arc<traffic::Meter>`.
- Produces route mounts: public `backup::public_routes()` (`POST /backup/restore`); authed `backup::routes()` (`GET /backup`), `notifications::routes()`, `traffic::routes()`; `db_backups::routes()` gains `/backup-storage` in Task 6 (already merged). Each new `routes()` returns an empty `Router` until its task.
- Produces `AppState::start_monitors(&self)` (in `api/monitors.rs`) and `AppState::start_traffic(&self)` (in `api/traffic.rs`), both no-ops here; `main.rs` calls them after `start_builds()`, `start_traffic` only when `config.proxy`.
- Declares in `lib.rs`: `pub mod backup; pub mod notify; pub mod sysinfo; pub mod traffic;`. `sysinfo.rs` and `traffic.rs` are created by Task 2, not here.
- `notify` skeleton signatures (bodies in Task 3): `Dispatcher::new(store: Arc<Store>, secrets: Arc<SecretBox>) -> Dispatcher`, `notify(&self, ev: Event)`, `send_to(&self, c: &NotificationChannel, ev: Event) -> anyhow::Result<()>`, `once(&self, key: &str, ttl: Duration) -> bool`; `Event { kind: &'static str, severity: Severity, title, message, url: String, time: Option<DateTime<Utc>> }`.
- Produces for tests `common::capture::{Capture, start() -> Capture}`: an axum server on `127.0.0.1:0` recording `Captured { path, headers, body }`, answering 404 `{"message":"Unknown Webhook"}` when the path contains `fails` and 410 on `/broken`; `url()`, `next(timeout) -> Option<Captured>`, `all()`.

- [ ] **Step 1: Tests** in `rs/tests/store_notify.rs`:
  - `channel_json_matches_go`: a row inserted with Go's raw column text (events `["build_failed"]`, `last_sent_at` NULL, Go's time text) serializes to the keys above in that order; no `config_enc` key.
  - `update_keeps_type_and_created_at`; `record_result`: `""` sets `last_sent_at` and clears the error, `"boom"` keeps `last_sent_at`.
  - `traffic_adds_up` ports `TestCollector`'s store half: two `add_traffic` calls for one `(owner, minute)` sum requests and buckets; `traffic("", 0)` returns every owner; `prune_traffic(m + 1)` leaves nothing.
  - `go_reads_rust_traffic`: the raw `buckets` text for `[1.0, 2.5]` is `[1,2.5]`.
  - `snapshot_is_a_database`: after a write still in the WAL, `snapshot(p)` produces a file that `Store::open` reads with that row; a path with a `'` works.
- [ ] **Step 2: Implement** following `internal/store/{notifications,traffic}.go` and the migrations `20261020000005_notifications`, `20261020000017_traffic`.
- [ ] **Step 3: Check by reading** that no later task needs to touch `lib.rs`, `api/mod.rs` or `Cargo.toml`, and that the dependency lines match the table.
- [ ] **Step 4:** Commit: `Rust port: phase 5 skeleton and store`.

---

### Task 2: S3, traffic counters and sysinfo

**Files:**
- Create: `rs/src/traffic.rs`, `rs/src/sysinfo.rs`
- Modify: `rs/src/objstore.rs` (add `S3`), `rs/src/gitprovider/http.rs` (make `SafeResolver` and `link_local_or_unspecified` `pub(crate)`; nothing else)
- Test: units in all three; `rs/tests/objstore_s3.rs`

**Interfaces:**
- Produces `objstore::S3 { endpoint, region, bucket, prefix, access_key, secret_key: String }` (manual `Debug` that prints no keys) implementing `Store`; `S3::describe()` = Go's `s3://bucket/prefix` trimmed; `object_url(key) -> String`; pure `sign(method: &str, url: &Url, headers: &mut HeaderMap, payload_hash: &str, now: DateTime<Utc>, access_key, secret_key, region)`; `uri_encode(&str) -> String`. Errors keep Go's texts: `the bucket does not exist`, `wrong credentials (<Code>)`, `access denied: the key has no write permission on the bucket`, `S3: <Code> <Message>`, `S3 responded <status line>`; 404 on get → `NotFound`.
- Produces `traffic::{Meter, Counters, LATENCY_BUCKETS, owner(router: &str) -> Option<&str>, quantile(q, buckets, bounds) -> f64, series(rows, from, step, n, bounds) -> (Vec<Point>, Totals), summaries(rows, from, hours, bounds) -> BTreeMap<String, OwnerSummary>, collect(meter, store, now) -> Result<()>, run(meter, store, stop: CancellationToken)}`. `Meter::record(&self, owner: &str, status: Option<u16>, secs: f64)`, `Meter::take(&self) -> HashMap<String, Counters>`. `Point { t: GoTime, requests, s4xx, s5xx, p50_ms, p95_ms }`, `Totals { requests, s4xx, s5xx, p50_ms, p95_ms, avg_ms }`, `OwnerSummary` = `Totals` flattened then `spark: Vec<i64>`; floats with `go_float`.
- Produces `sysinfo::{Stats, read(disk_path: &Path) -> anyhow::Result<Stats>}` with Go's JSON names; `read` waits 200 ms between two `/proc/stat` reads (async sleep), disk from `rustix::fs::statvfs` (used = total − available, as `df`); `cores` from `available_parallelism`. Non-Linux: Go's `system resources are not available on this platform`.

- [ ] **Step 1: Tests.**
  - `sigv4_aws_example` ports `TestSigV4AWSExample` (the exact `Authorization` string). `object_url` ports `TestObjectURL`.
  - `s3_errors_match_go` ports `TestS3Errors` against a local axum server (signed with `Credential=AK/`, PUT 403 `AccessDenied` → the write-permission text, GET 404 → `NotFound`), plus `NoSuchBucket`, `SignatureDoesNotMatch`, an unknown code with `&amp;` in the message (decoded), and a body that isn't XML → `S3 responded 500 Internal Server Error`.
  - `s3_put_streams_with_length`: the server sees `Content-Length` = size, `Content-Type: application/gzip`, `X-Amz-Content-Sha256: UNSIGNED-PAYLOAD`, the body bytes, and a `Host` equal to what was signed (port included).
  - `s3_refuses_link_local`: endpoint `http://169.254.169.254` and a name resolving only to `fe80::1` fail before any request; `127.0.0.1` works.
  - `s3_does_not_follow_redirects`: a 307 to another server → an error; the other server gets nothing.
  - `meter_counts_like_traefik`: `record("ph-1", Some(200), 0.07)`, `Some(404)`, `Some(503)`, `None` → requests 4, s4xx 1, s5xx 1, cumulative buckets (0.07 lands in the `0.1` bucket and every one above, and `+Inf`), sum 4 terms.
  - `meter_take_is_atomic`: 8 threads × 10,000 records while another thread takes in a loop; the sum of all takes is exactly 80,000.
  - `collector_assigns_the_previous_minute` (rewritten `TestCollector`): records at 12:00:30, `collect(now = 12:01:30)` stores one row for minute 12:00 (`now/60 − 1`), a second `collect` in the same minute adds up, an empty take stores nothing.
  - `owner` ports `TestOwner` with Rust router names (`ph-3-secure`, `ph-3-loc0-secure`, `site-2-loc1`, `preview-1-feature-local--web.pv.test`, `previews-secure`, `app-4`, `rd-5-secure` → `rd-5`); an empty name → `None`.
  - `quantile` ports the quantile cases of `TestDeltaAndQuantile`; `series` ports `TestSeries`.
  - `cpu_percent`, `meminfo` port `TestCPUPercent`, `TestMeminfo`.
- [ ] **Step 2: Implement** `s3.go` in order (sign → do → error mapping); the body of `put` is `reqwest::Body::wrap_stream(ReaderStream::new(file))` with an explicit `Content-Length`; `get` returns the body through `StreamReader`. The client: connect 30 s, `redirect::Policy::none()`, `SafeResolver`, IP-literal hosts checked with `link_local_or_unspecified`. `traffic::run` ticks every minute (first tick after one minute) and prunes every hour.
- [ ] **Step 3: Check by reading** the SigV4 canonical request against Go line by line (header set: `host`, `content-type`, `range`, `x-amz-*`; trimmed values; sorted query with `uri_encode`).
- [ ] **Step 4:** Commit: `Rust port: S3 storage, traffic counters and sysinfo`.

---

### Task 3: Notifications

**Files:**
- Modify: `rs/src/notify/{mod,senders,smtp}.rs`
- Test: units in the three files; `rs/tests/notify.rs`

**Interfaces:**
- Consumes: Task 1's store functions, `SecretBox`, `common::capture`.
- Produces the event constants (`BUILD_FAILED` … `JOB_FAILED`, `TEST`), `ALL_EVENTS` and `TYPES` in Go's order, `Severity::{Info, Success, Warning, Error}` (JSON lowercase), `Event` serialized as Go's (`event`, `severity`, `title`, `message`, `url` omitted when empty, `timestamp`), `new_sender(kind, config: &[u8]) -> Result<Box<dyn Sender>, String>` with Go's error texts, `SECRET_FIELDS: fn(kind) -> &'static [&'static str]` (`email: password`, `discord`/`slack: webhook_url`, `telegram: bot_token`, `webhook: secret, url`), `#[async_trait] trait Sender { async fn send(&self, ev: &Event) -> anyhow::Result<()> }`, and the `Dispatcher` methods of Task 1 plus `forget(key)`.

- [ ] **Step 1: Tests.**
  - `http_senders` ports `TestHTTPSenders` (Discord embed title/url/color `0xdc2626`, `username: "Dockfly"`, `timestamp` RFC 3339 without fraction; Slack `*title*` and `&lt;script&gt;`, `|Open in Dockfly>`; Telegram path `/bot123:ABC/sendMessage`, HTML-escaped, `parse_mode: "HTML"`; webhook `X-Dockfly-Signature: sha256=<hmac>` over the exact body and `X-Dockfly-Event`; a 404 → `responded 404: {"message":"Unknown Webhook"}`), all with `User-Agent: Dockfly`.
  - `email` ports `TestEmail` against a plain-TCP fake SMTP in the test (EHLO advertising `AUTH PLAIN`): `AUTH=|dock|pw`, `Subject: =?utf-8?q?`, `To: oswa@x.com, other@x.com`, the URL in the body, CRLF line ends, `Date` in RFC 1123 with numeric zone; `security: "weird"` refused with Go's text.
  - `smtp_dot_stuffing`: a message line `.hidden` arrives as `..hidden`; the data ends with `\r\n.\r\n`.
  - `plain_auth_needs_tls`: host `mail.example` resolved to the fake, `security: "none"`, with a username → `authentication: unencrypted connection`, and the password never reaches the socket.
  - `smtp_lines_refuse_crlf`: `from` or a `to` with `\r\n` → error before `MAIL`.
  - `subject_is_q_encoded`: an ASCII title stays plain; a title with `\r\nBcc: x` or non-ASCII is encoded (no raw CR/LF in the header block); encoded words are at most 75 characters.
  - `smtp_reply_errors`: a `535 5.7.8 bad` to AUTH → `authentication: 535 5.7.8 bad`; a `550` to RCPT → `recipient <addr>: 550 …`; multi-line `250-` replies are read whole.
  - `dispatcher` ports `TestDispatcher` (only the enabled subscribed channel receives; `last_sent_at` only there; a failing channel stores `404` in `last_error`; `once`/`forget`).
  - `post_json_hides_url` ports `TestPostJSONHidesURL` (`127.0.0.1:1/bot123:SECRET` and a malformed `http://[::1/botSECRET`: no `SECRET` in the error).
  - `slow_channel_is_bounded` (paused clock): a webhook that never answers → `send_to` fails within 30 s (`timeout`), `notify` returns at once, and the error is recorded.
  - `config_errors_match_go`: `new_sender` texts for unknown kind, invalid URL, missing Telegram fields, missing email fields, bad JSON (`invalid configuration: …`).
- [ ] **Step 2: Implement** following `notify.go` and `senders.go`. One `reqwest::Client` (20 s timeout, `User-Agent: Dockfly`, default redirects); a network error becomes `Post: <causes>` built from `e.without_url()` (Go's `hideURL`). SMTP as in Decisions: `security: "tls"` connects with TLS at once, `starttls` sends `STARTTLS` after EHLO and EHLOs again; 15 s connect, the rest under the 30 s limit `send_to` sets. Telegram's default API is `https://api.telegram.org`.
- [ ] **Step 3: Check by reading** that no sender's error text or `tracing` field holds a URL, token or password.
- [ ] **Step 4:** Commit: `Rust port: notifications`.

---

### Task 4: Full backup and restore

**Files:**
- Modify: `rs/src/backup/{mod,crypto}.rs`, `rs/src/api/backup.rs`, `rs/src/main.rs` (restore at startup, the `backup`/`restore` subcommands, restart exit code)
- Test: units in `backup/{mod,crypto}.rs`; `rs/tests/backup.rs`

**Interfaces:**
- Consumes: `Store::snapshot`, `AppState.restart`, `session_user`, `check_setup_token`, `check_password_blocking`, `is_multipart_upload`.
- Produces `backup::{VERSION = 1, Manifest { version, created_at: GoTime, dockfly }, create(snapshot: &Path, data_dir: &Path, version: &str, w: impl Write) -> io::Result<()>` (blocking; the caller takes the snapshot first), `stage(r: impl Read, data_dir) -> Result<Manifest, StageError>` (`StageError::Invalid(String)` displays `invalid backup: <detail>`), `apply_pending(data_dir) -> io::Result<Option<PathBuf>>` (`Some(kept_at)` when applied)}`; `crypto::{EncryptWriter::new(w, password) -> io::Result<EncryptWriter>, finish(self) -> io::Result<W>, is_encrypted(r) -> io::Result<(bool, impl Read)>, decrypt_reader(r, password) -> Result<impl Read, CryptoError>}` with Go's texts `the backup is encrypted: the password is required` and `wrong password or damaged backup`.
- Produces `GET /api/backup` (admin; `X-Backup-Password` optional) and public `POST /api/backup/restore` (rate-limited like login, body limit 10 GiB).

- [ ] **Step 1: Tests.**
  - `round_trip` ports `TestBackupRestoreRoundTrip` (WAL data restored; keys, `acme.json` and `acme-account.json` restored; `acme.json` mode 0600; `builds/`, `.staging-*` and other files not in the archive).
  - `stage_rejects_bad_archives` ports `TestStageRejectsBadArchives` (no manifest, newer version with Go's text, no database, garbage → `not a .tar.gz`) and checks nothing is left in `.restore-staging` or `restore-pending`.
  - `stage_never_writes_outside`: entries `../x`, `/etc/x`, `sites/../../x`, a symlink `sites/l → /` followed by `sites/l/x`, a hardlink → nothing written outside the staging folder (symlinks and hardlinks are skipped, names are cleaned as Go's `path.Clean("/"+name)`).
  - `tar_bomb_is_refused`: declared sizes summing to 10 GiB + 1 → `too big`, before writing the excess.
  - `apply_pending_resumes` ports `TestApplyPendingResumes`.
  - Crypto: port `TestEncryptRoundTrip` (sizes 0, 1, 64 KiB − 1, 64 KiB, 64 KiB + 1, 200 KiB), `TestDecryptWrongPassword`, `TestDecryptTruncatedFails` (cut at the end of a chunk and mid-chunk), `TestDecryptTamperedFails`, `TestIsEncryptedPlain`; `chunk_length_is_bounded`: a header claiming 4 GiB → `wrong password or damaged backup` with no large allocation; `swapped_chunks_fail`.
  - `go_format_fixture`: a 3-chunk encrypted stream built in the test from the format spec with a fixed salt, prefix and key (scrypt skipped through a `pub(crate)` constructor taking the key) decrypts; the bytes `EncryptWriter` writes for that key and nonce prefix are equal to it.
  - `backup_endpoints` ports `TestBackupEndpoints` (anonymous 401; download `application/gzip`, name `dockfly-backup-<YYYYMMDD-HHMM>.tar.gz`; restore 401 without a session, 403 `role_forbidden` for viewer and deployer, 403 `wrong_password` without or with a wrong password, 400 for junk, 202 with `created_at` and Go's message; fresh install: 403 `setup_token_invalid` without the code, 202 with it in upper case).
  - `restore_permissions`: an admin's API token gets 401 on restore (panel session only); a restore triggers `restart` after the response.
  - `encrypted_download_and_restore`: with `X-Backup-Password` the name ends in `.enc`, type `application/octet-stream`; restoring it without `encryption_password` → 400 `backup_encrypted`; with a wrong one → 400 `backup_invalid` with `wrong password or damaged backup`; with the right one → 202.
  - `fields_after_the_file_are_ignored` (Go reads the confirmation fields before the file): a `password` part after `backup` → 403 `wrong_password`.
- [ ] **Step 2: Implement** following `backup.go`, `crypto.go`, `api/backup.go` and `backupCommand`. Download: snapshot into `<data>/.backup-<random>.db` (a failure → 500 before any header), then `create` in `spawn_blocking` writing through `EncryptWriter` when asked into a channel that feeds the response body; an error mid-stream ends the body with an error (the connection is cut, as Go's `ErrAbortHandler`); the snapshot is deleted at the end either way. Restore: multipart fields streamed in order; the file part goes `StreamReader` → `SyncIoBridge` → (decrypt) → `stage` in `spawn_blocking`. Files are created with `O_NOFOLLOW`, mode `(header & 0o777) | 0o600`. `main.rs`: `dockfly backup [file]` and `dockfly restore <file>` with Go's messages and exit codes, before `Config::from_env`; `apply_pending` right before `AppState::open` (warning with the kept folder); `restart` cancelled → the normal drain, then exit 75 with `restarting to apply the backup`.
- [ ] **Step 3: Check by reading** that the password header is never logged and that `stage` holds at most one 64 KiB chunk plus the tar buffer in memory.
- [ ] **Step 4:** Commit: `Rust port: full backup and restore`.

---

### Task 5: Notifications API, hooks and monitors

**Files:**
- Modify: `rs/src/api/{notifications,monitors,publish}.rs`, `rs/src/proxy/certs.rs` (an error hook on `CertTracker`)
- Test: `rs/tests/notifications.rs`, units in `api/monitors.rs`

**Interfaces:**
- Consumes: `notify::*` (Task 3), `sysinfo::read` (Task 2), `previews::preview_url`, `certs::hint`, `CertTracker::status`, `docker.list_containers()`, `dbbackup::Manager::set_on_finish`.
- Produces routes `/notifications` (GET, POST; trailing slash too), `/notifications/{id}` (PUT, DELETE), `/notifications/{id}/test` (POST) with Go's error codes; `CertTracker::set_on_error(Arc<dyn Fn(Vec<String>, String) + Send + Sync>)`, called by `record_error` after the lock is released; `AppState::{panel_link(path) -> String, on_build_finished, on_app_deploy_finished, on_job_failed, on_db_backup_finished, on_cert_error}` with Go's titles and messages; `ResourceWatch::observe(&mut self, server: &str, st: &Stats) -> Vec<Event>`; `start_monitors` sets the backup and certificate hooks and spawns the loop (30 s first wait; certificates every 12 h; containers and resources every minute).

- [ ] **Step 1: Tests.**
  - `notification_channels` ports `TestNotificationChannels` (no events 400, unknown type 400, 201 with `secret` and `url` masked, list without the secret, masked edit keeps it, test → 204 and the capture gets `event: "test"`, a broken channel → 502 `channel_test_failed` whose `error` holds `410`).
  - `channel_secrets_never_leave`: for each kind, a marker in each secret field is absent from create, list and update answers, from `last_error` after a failing send, from captured `tracing` output and from the database file's bytes; a type change with a masked secret is refused (`channel_config_invalid`), as Go.
  - `channel_input_errors`: `channel_name_required` (blank after trim), `channel_event_unknown` with `{event}`, `channel_not_found` on PUT/DELETE/test of a missing id; a viewer gets 403 on writes and 200 on the list.
  - `build_failure_is_notified` ports `TestBuildFailureIsNotified` (message `abc1234 Breaks everything (main)\n…`, url `https://dockfly.example.com/sites/1`; a success doesn't reach a failures-only channel; two certificate errors for one domain → one event whose message starts with the hint).
  - `app_and_backup_events`: a failed deployment → `build_failed`, title `Deployment #<id> of <app> failed`, message ending `The previous version is still running.`; a live one → `<app> deployed`; a failed job → `A scheduled task of <app> failed`, `"<cmd>" exited with code 3.` and the negative-code text; a failed DB backup → `The <app> backup failed`; a successful backup → nothing.
  - `resource_watch` ports `TestResourceWatch`; titles `Disk on this server is at 92 %` and `… is back to normal levels (80 %)`.
  - `container_watch` (fake Docker): an enabled proxy host's container `exited` → one `container_down` (`Container web is "exited". It affects: a.test.`), the next check nothing, `running` again → one `container_recovered`; a missing container → `does not exist`; an app being deployed is skipped; an app with a `server_id` is skipped; Docker failing to list → no event.
  - `cert_expiry_watch`: a certificate expiring in 10 days minus 1 hour → one `cert_expiring` titled `The certificate for x.test expires in 9 days` (truncated as Go), message `Dockfly should have renewed it: renewal is failing.`; a second check the same day → nothing.
  - `panel_link_needs_public_url`: no public URL → events carry no `url`.
- [ ] **Step 2: Implement** following `notifications.go` and `monitors.go` (without `checkRemote` and remote stats). `publish.rs`: the three hook methods call the `on_*` functions. Config JSON is a `serde_json::Map` (sorted keys, as Go's map); the mask is `"••••••••"`.
- [ ] **Step 3: Check by reading** every title and message against Go, and that no monitor awaits a send.
- [ ] **Step 4:** Commit: `Rust port: notifications API and monitors`.

---

### Task 6: Backup storage settings and traffic

**Files:**
- Modify: `rs/src/api/{db_backups,traffic}.rs`, `rs/src/proxy/service.rs` (start time in `RequestCtx`, a `logging` method)
- Test: `rs/tests/backup_storage.rs`, `rs/tests/traffic.rs`

**Interfaces:**
- Consumes: `objstore::S3` and `traffic::*` (Task 2), `ProxyShared.meter`.
- Produces `GET`/`PUT /backup-storage` with Go's codes (`backup_storage_endpoint_invalid`, `backup_storage_missing_credentials`, `backup_storage_write_failed` with `{detail}`, `backup_storage_type_unknown`); `backup_storage()` returns `S3` for type `s3`, replacing the phase-4 error; `GET /traffic` (summaries of the last 24 h, hourly) and `GET /traffic/{owner}` (`range` 1h/24h/7d, default 24h; `traffic_invalid_owner` for anything outside `^(ph|site|app|rd)-[0-9]+$|^previews$`, `traffic_invalid_range`); answer `{"points", "totals", "step_seconds"}`; `start_traffic` spawns `traffic::run`.

- [ ] **Step 1: Tests.**
  - `backup_storage_settings` ports the storage half of `TestBackupStorageSettings` (local by default with `location` ending `/db-backups`; `Credential=MALA/` → 400 `backup_storage_write_failed` with `InvalidAccessKeyId` in `detail`; `ftp://x` → 400; saving → `location: "s3://backups/dockfly"`, `PUT` and `DELETE /backups/dockfly/.dockfly-check` seen; `secret_key` masked; a masked save keeps `s3-secret`), and the app half still passes.
  - `storage_secret_is_masked`: the secret key is in no answer, `detail` or log line; the stored setting is base64 of sealed JSON in Go's key order; Go's sealed text for the same config opens.
  - `db_backup_goes_to_s3` (fake Docker + local S3 server): a backup PUTs `<prefix>/<app>/<file>.sql.gz` with the gzip bytes, download GETs it back, delete DELETEs it; `location` is `s3://…`.
  - `proxy_meters_each_routed_request` (proxy on, a proxy host `ph-1` to a local upstream answering 200 and 404, a redirect `rd-1`, an access list with basic auth on `ph-2`): 3 requests to `ph-1` (one 404), 1 to `rd-1`, 1 refused 401 on `ph-2`, 1 ACME challenge, 1 unknown host → after `traffic::collect`, rows `ph-1` (3, s4xx 1), `rd-1` (1), `ph-2` (1, s4xx 1) and no other owner.
  - `traffic_api`: `/traffic/ph-1?range=1h` → 60 points with `t` on whole minutes, the stored row in the right point, `step_seconds: 60`; 24h → 48 points, 7d → 42; `/traffic/x-1` → 400 `traffic_invalid_owner`; `range=2h` → 400 `traffic_invalid_range`; `/traffic` → a map of owners with `spark` of 24; a viewer can read both.
- [ ] **Step 2: Implement** following `api/db_backups.go` (storage half) and `api/traffic.go`. The check runs under a 1 min timeout. In `service.rs`, `RequestCtx` gains `started: Instant` and `logging` calls `meter.record(owner, status, elapsed)` only when a router matched; confirm in `rs/vendor/pingora-proxy` that `logging` runs after a `request_filter` that answered.
- [ ] **Step 3: Check by reading** that `logging` does no I/O and holds the meter lock only for the update.
- [ ] **Step 4:** Commit: `Rust port: backup storage settings and traffic charts`.

---

### Task 7: Docs, roadmap and the final-verification list

**Files:**
- Modify: `rs/README.md`, `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md`

- [ ] **Step 1: README.** Phase 5 in the summary; the `backup`/`restore` subcommands and exit code 75; drop "the charts stay empty until phase 5" and "S3 backup storage waits for phase 5"; known differences: traffic comes from the proxy's own counters (requests with no response written count in no status class; no Prometheus endpoint), S3 redirects are not followed, the certificate-expiry message says Dockfly, SMTP and S3 error texts that don't come from Dockfly differ from Go's, channel config errors from serde differ from Go's decoder, the backup includes `acme-account.json`.
- [ ] **Step 2: Roadmap.** "Carried from phase 5": **Phase 6:** remote servers in the monitors (`checkRemote`, remote resources, `server_down`/`server_up`), `/servers/{id}/stats` on `sysinfo::read`. **Before release:** the meter's single lock under load.
- [ ] **Step 3: Final verification**, phase 5 part, appended to item 7 in this order:
  1. Build, `cargo test`, clippy with phases 1–4; commit the updated `Cargo.lock`.
  2. Backups across versions: Go v0.9.0 downloads a backup (plain and with a password), Rust restores both through the panel and through `dockfly restore`; Rust downloads both kinds and Go restores them; sites, apps, users and certificates come back, `acme.json` is 0600.
  3. S3 against MinIO in Docker: storage settings (good and bad keys), a database backup, download, restore and delete; then the same Go-written `backup_storage` setting read by Rust.
  4. Notifications: webhook and Telegram API against local capture servers, email against Mailpit with `none`, `starttls` and `tls`; a Discord/Slack webhook only if the user supplies one. A failed site build, a failed deploy, a failed job, a failed backup, a stopped container behind a proxy host, a certificate error.
  5. Traffic: a load run (`oha` or `hey`) against a proxy host, a site and an app; the panel's charts and lists show the counts exactly and plausible p50/p95; requests per second against phase 4's number (the meter's lock).
  6. Panel walk: settings (backup download and restore, with password), notifications page (create each kind, test, edit with masked secrets), backup storage page, traffic charts.
  7. Measurements: the "Rust phase 5" column (binary, image, idle RSS).
- [ ] **Step 4:** Commit: `Rust port: phase 5 docs`.

---

## What phase 5 leaves

- **Phase 6:** remote servers in the monitors and their stats, `/servers`, self-update, the CLI and MCP.
