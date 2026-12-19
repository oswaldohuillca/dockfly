# Rust port, phase 2: proxy hosts, redirects, streams, access lists and certificates on an in-process Pingora proxy — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Rust binary manages proxy hosts (with locations), redirects, TCP/UDP streams, access lists, DNS providers and custom certificates, and serves them itself: an in-process Pingora proxy on :80/:443 with Let's Encrypt (instant-acme), replacing the Traefik process. Roadmap phase 7 is merged into this phase.

**Architecture:** `routing` (port of Go's `internal/routing`) turns the DB snapshot into routes; `proxy::table` compiles them into per-entrypoint routers with Traefik's priority and middleware order; a Pingora `ProxyHttp` service reads the table through `ArcSwap`, so a DB change swaps it with no restart. TLS is rustls with an SNI resolver over a swappable certificate index. Pingora runs its own server and threads in a dedicated OS thread; the axum panel, the ACME manager and the TCP/UDP stream forwarders run on the main tokio runtime. Certificates live in Traefik's own `acme.json` format at Traefik's path, so upgrades import nothing and a downgrade to Go still finds them.

**Tech Stack:** phase 1's stack plus pingora 0.9.1 (rustls), arc-swap, instant-acme, rcgen, reqwest (rustls, ring), x509-parser, regex, url, async-trait.

**Spec:** `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md` (phase 2, phase 7, "Carried from phase 1"). The behavioral spec is what Traefik v3.7 does with the configuration Go generates: `internal/routing`, `internal/traefik/{config,certs}.go` and their tests, `internal/api/{proxy_hosts,access_lists,certificates,certs,redirects,streams,domains,docker}.go`, `Apply`/`snapshot`/`handleStatus`/`sessionCookieName`/`cookieSecure` in `internal/api/server.go`, `internal/store/{store,redirects,streams,access_lists,certs}.go`, and the Traefik part of `run` in `cmd/dockfly/main.go`. Task 1 captures that behavior from a real Traefik into fixtures; the fixtures are authoritative.

## Global Constraints

- The Go code is the spec for the API: same routes, status codes, error codes, messages (copy them verbatim) and JSON keys. Phase 1's known differences still apply.
- Proxy behavior equals Traefik v3.7 running Go's generated config, as recorded in `rs/tests/fixtures/proxy-spec/cases.json` (Task 1): routing and priority, HTTP→HTTPS redirects, redirect hosts, access lists (IP allow → basic auth, realm `Dockfly`, `Authorization` removed upstream), deny for missing lists, strip prefix, `X-Forwarded-*` headers, `passHostHeader`, HSTS (`max-age=31536000; includeSubDomains`), compression, the 404 for unknown hosts, upstream TLS with and without verification.
- Environment: `DOCKFLY_HTTP_ADDR=:80`, `DOCKFLY_HTTPS_ADDR=:443`, `DOCKFLY_ACME_EMAIL`, `DOCKFLY_ACME_STAGING` (`"true"`), `DOCKFLY_STATIC_ADDR=127.0.0.1:8099`, `DOCKFLY_PROXY=on` (`off` = development: no listeners, no ACME; `DOCKFLY_TRAEFIK=off` is accepted as an alias). `DOCKFLY_TRAEFIK_BIN` and `DOCKFLY_TRAEFIK_LOG_LEVEL` are ignored with one warning if set. An empty value counts as unset.
- Certificates: issued and imported certificates live in `<data>/traefik/acme.json` in Traefik's format (`{"<resolver>": {"Account": …, "Certificates": [{"domain": {"main", "sans"}, "certificate": base64 PEM chain, "key": base64 PEM key, "Store": "default"}]}}`), mode 0600, written atomically, unknown fields (Traefik's `Account`) preserved. Resolver names stay `letsencrypt` (HTTP-01) and `dns-<provider>` (DNS-01). The instant-acme account is `<data>/acme-account.json` (0600). Custom certificates are read from the DB (`key_enc` opened with `SecretBox`), not from files.
- ACME: renew when fewer than 30 days remain (Traefik's rule); check at start, after every apply, and every 12 h; after a failure retry the same domain set after 1 h, doubling to 24 h. Never two orders in flight for one domain set.
- Pingora: `pingora = { version = "0.9.1", default-features = false, features = ["proxy", "rustls"] }`, no openssl anywhere in the tree (`cargo tree -i openssl-sys` must be empty). The build needs `cmake` (pingora's `flate2` uses zlib-ng) plus a musl C toolchain.
- Other crates (Task 2 adds them all, so later tasks don't touch `Cargo.toml`): `arc-swap = "1.9.5"`, `async-trait = "0.1"`, `instant-acme = { version = "0.8.6", default-features = false, features = ["ring", "hyper-rustls", "rcgen"] }`, `rcgen = { version = "0.14.12", default-features = false, features = ["ring", "pem"] }`, `reqwest = { version = "0.13.5", default-features = false, features = ["json", "rustls-no-provider"] }` (moved from dev-dependencies; `rustls::crypto::ring::default_provider().install_default()` at startup), `rustls = { version = "0.23.49", default-features = false, features = ["ring", "std"] }`, `x509-parser = "0.18.1"`, `regex = "1.13"`, `url = "2.5"`, `libc = "0.2.191"`; tokio gains `"time"`. No YAML crate, no aws-lc.
- Every time column uses `GoTime`. JSON text columns hold Go's compact `json.Marshal` output in Go's field order; a `null` column reads as an empty list.
- bcrypt hashes are written with the `$2a$` prefix, cost 10.
- Trailing slash: a collection Go declares as `r.Route("/x", …)` + `r.Get("/", …)` answers `/api/x` and `/api/x/`; nothing else does. Use `api::collection` (Task 2).
- Code adapted from Temps keeps its SPDX header (`SPDX-License-Identifier: MIT OR Apache-2.0`) and adds the line `// Adapted from Temps (github.com/gotempsh/temps), MIT OR Apache-2.0.` Temps is listed in `THIRD_PARTY_NOTICES` at the repo root (Task 2). Adapt means copy the logic and drop Temps' types and dependencies (DB, ClickHouse, shield, openssl), not add a dependency on Temps.
- Scope: sites, apps, preview deployments, Docker and remote servers belong to later phases. `routing::build` is ported whole (pure), but the snapshot fills `sites`, `apps` and `previews.by_site` empty; domain-conflict and SSL-domain checks look at proxy hosts and redirects only; `docker_available` is `false`; a `docker` target gets Go's no-Docker warning; stream `published` is `null`.
- Comments, errors and logs in English. Commit messages in English with no co-author trailer. Each task ends with `cargo test` and `cargo clippy --all-targets -- -D warnings` green in `rs/`.

## Decisions

- **TLS backend: rustls (ring), not openssl.** Pingora 0.9.1's rustls listener takes `TlsSettings::set_cert_resolver(Arc<dyn ResolvesServerCert>)`, which is all SNI selection needs when certificates sit in memory (Temps uses openssl because it loads certificates from its DB inside an async handshake callback, and for JA4 and post-quantum groups; Dockfly needs none of those). Upstream `insecureSkipVerify` works with rustls (`HttpPeer` `verify_cert = false`). ring is already in the tree. Checked on 2026-12-18: a pingora 0.9.1 (`proxy`, `rustls`) + instant-acme (ring) binary builds as a static `x86_64-unknown-linux-musl` executable (6.5 MB, `ldd`: statically linked) with `musl-tools` and `cmake`; arm64 uses the same toolchain on `rust:1-alpine` for arm64 (not built yet: Task 13 builds it). Fallback if the rustls backend misbehaves: pingora feature `openssl` with `openssl = { features = ["vendored"] }`; TLS code is confined to `proxy/certs.rs` and `proxy/server.rs`.
- **Streams: plain tokio** for TCP (`copy_bidirectional`) and UDP (per-client sessions, 3 s idle timeout, Traefik's default). Pingora's listeners are fixed at bootstrap, tokio listeners can be added and removed on every apply, so port changes need no restart. `traefik_restarted` stays in the JSON for the panel and is always `false`.
- **Cookie (carried item):** Go uses the `__Host-` name and `Secure` whenever Traefik runs (production). Rust keeps that rule with "the proxy is enabled" (`DOCKFLY_PROXY` not `off`) in place of "Traefik runs"; `Secure` also when `X-Forwarded-Proto: https`. The panel stays on :81, and a proxy host pointing at the panel (`127.0.0.1:81` or the container name) is an ordinary route.
- **Status:** `/api/status` keeps the `traefik` key (the panel reads `traefik.running`), now describing the proxy: `running` once both listeners are bound, `started_at`, `last_error` = the bind error; development mode answers `{"running":false,"last_error":"Proxy disabled (development mode)"}`.
- **Not mapped from Go's Traefik setup:** the Prometheus metrics entrypoint `127.0.0.1:8082` used by the traffic charts (phase 5 replaces it with in-process counters; until then the charts are empty); Traefik's JSON log rewriting and its log level; DNS-01 for lego providers outside Go's 9-entry catalog (they are still saved, issuance fails with `DNS provider "{code}" isn't supported by Dockfly's built-in ACME client` in the certificate status); reuse of Traefik's RSA ACME account (instant-acme only does ECDSA, a new account is created; existing certificates are kept); Traefik's default certificate subject; remote servers get route tables instead of YAML in phase 6. Traefik's dashboard, API and plugins were never enabled by Go, so nothing is lost there. Go has no separate www-redirect feature: redirect hosts cover it.

## Review Focus

1. **The client disconnects right after saving.** A dropped axum handler must not leave the route table, streams or certificates half-applied: `AppState::apply` runs in `tokio::spawn` and the handler awaits the handle. Pinned in Task 10 (`apply_completes_when_the_request_is_dropped`).
2. **Upgrading a Go install:** its proxy hosts route on the first start and the certificates in its `acme.json` are served at once, with no new ACME order. Pinned in Task 5 (`imports_traefik_acme_json`) and Task 10 (`upgrade_serves_existing_certificates`).
3. **A failing ACME order** (DNS not pointing here, rate limit) must not retry in a tight loop and burn Let's Encrypt's limits; the status shows the error and the hint. Pinned in Task 8 (`failures_back_off`).
4. **An access list that is gone or still in use:** a route pointing at a missing list answers 403, never opens; a list used only by a location or by the `preview_access_list` setting can't be deleted (409). Pinned in Task 4 and Task 11.
5. **Shutdown and bind failures:** SIGTERM drains the proxy within 10 s and exits; a port already in use (80/443 or a stream port) is reported in `/api/status` or the log and the panel keeps serving. Pinned in Task 6 and Task 7.

## Parallelism

| Wave | Tasks | Notes |
|---|---|---|
| A | 1 ∥ 2 | Disjoint: 1 writes the Go tree and `rs/tests/fixtures/`, 2 writes `rs/` sources, `Cargo.toml` and `THIRD_PARTY_NOTICES`. |
| B | 3 ∥ 5 ∥ 7 ∥ 9 | Disjoint files; Task 2 pre-creates every module file, the shared types and the dependencies. 3 needs Task 1's DB fixture; 5 the certificate fixtures. Task 9 can itself be split per provider file. |
| C | 4 ∥ 8 | 4 needs 3; 8 needs 5 and 9's trait (from Task 2). |
| D | 6 | Needs 4 and 5. |
| E | 10 | Needs 4–9. Owns the shared files: `api/mod.rs` (`AppState`), `main.rs`, `api/session.rs`, `tests/common/mod.rs`. |
| F | 11 ∥ 12 | Both only add routes to the `authed` block of `api/mod.rs`; merge that hunk by hand. |
| G | 13 | Parity, measurements, image. |

Model tiers: cheap = 2; standard = 1, 3, 5, 7, 9, 11, 12, 13; most capable = 4, 6, 8, 10.

---

### Task 1: Capture Traefik's behavior and build the fixtures

**Files:**
- Create: `internal/proxyspec/capture_test.go`, `rs/tests/fixtures/make-go-proxy-fixture.sh`
- Create (generated, committed): `rs/tests/fixtures/proxy-spec/{snapshot.json,cases.json}`, `rs/tests/fixtures/certs/*`, `rs/tests/fixtures/go-v0.9.0-proxy/` (+ `README.md`)

**Interfaces:**
- Produces `snapshot.json`: the routing input in Go's JSON — keys `hosts`, `sites`, `apps`, `redirects`, `streams`, `access_lists` (Go store structs' JSON), `previews` `{domain, access_list_id, by_site: {"<id>": [{id, preview}]}}`, `static_url`, `resolvers` `[{domains, resolver}]`, `custom_certs` `[{domains, cert, key}]` (file names under `fixtures/certs`), `trusted_proxies`. Every upstream is `127.0.0.1:1910N` with a name.
- Produces `cases.json`: `[{name, request: {method, scheme, host, sni?, path, headers}, expect: {status, headers: {…}, body?, cert_cn?, upstream?: {name, method, path, host, headers: {…}}}}]`. Recorded headers: response `Location`, `Strict-Transport-Security`, `WWW-Authenticate`, `Content-Encoding`; upstream-seen `Host`, `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host`, `X-Forwarded-Port`, `X-Forwarded-Prefix`, `X-Real-Ip`, `Authorization` (presence), `X_Forwarded_For`. Not recorded: `X-Forwarded-Server`, `Date`, `Content-Length`.
- Produces in `fixtures/certs/`: `own.crt`/`own.key` (self-signed P-256, key as `EC PRIVATE KEY`, CN `own.com`, SANs `own.com`, `*.own.com`, valid 2026-01-01 → 2099-01-01), `other.key`, `rsa.crt`/`rsa.key` (RSA-2048, PKCS#8, CN `rsa.test`, no SANs), `nodomain.crt`/`nodomain.key`, `status-acme.json` (the five certificates of `TestCertStatus`, `now = 2026-10-20T12:00:00Z`), `traefik-acme.json` (a Traefik v3.7-format file with an RSA `Account` and two certificates with keys: `imported.test` under `letsencrypt`, `*.imported.test` + `imported.test` under `dns-cloudflare`, valid to 2099).
- Produces `go-v0.9.0-proxy/`: a copy of `go-v0.9.0/` after the Go server added routes (Step 4).

- [ ] **Step 1:** Write `TestCaptureProxySpec` in `internal/proxyspec/capture_test.go`, skipped unless `DOCKFLY_CAPTURE=1` and `TRAEFIK_BIN` are set. It writes the certificate fixtures, starts named echo upstreams (HTTP, plus one HTTPS with a self-signed cert) that answer JSON with their name and the request they saw, builds the snapshot below, writes Traefik's config with `routing.Build`, `traefik.WriteStatic` (`HTTPAddr 127.0.0.1:18080`, `HTTPSAddr 127.0.0.1:18443`) and `traefik.WriteDynamic`, runs Traefik v3.7 until both ports answer, sends each case, and writes both JSON files. Snapshot, derived from the Go generator tests (`TestBuildDynamic`, `TestAccessListMiddlewares`, `TestRedirectRoute`, `TestWildcardAndResolvers`, `TestWildcardLocationBelowConcreteHost`, `TestProxyHostLocations`, `TestSiteLocations`, `TestMissingAccessListDenies`):
  - `plain.test` → a (preserve host); `nohost.test` → b (`preserve_host: false`); `secure.own.com` → a with SSL + force + HSTS, resolver `-`; `tls.test` → HTTPS upstream with `skip_tls_verify`.
  - `app.test` → a with list 1 (IP `10.0.0.0/8` + user `ana`/`secret1`) and locations `/api/v2` (strip, public, → b), `/admin` (list 2, basic auth only, → c), `/api` (inherit, → c); `ip.test` → a with list 3 (IP `127.0.0.1/32` only); `gone.test` → a with list 99 (missing).
  - `*.wild.test` → w with a location `/very/long/location/path` (→ c), `app.wild.test` → a.
  - Redirects: `old.test` → `https://new.test` (permanent, preserve path); `temp.test` → `https://new.test/landing` (302, no path); `oldssl.own.com` → `https://new.test` with SSL.
  - Site 1 `site.test` with `static_url` = upstream s (it returns a 4 KiB `text/html` body on `/big` and 100 bytes on `/small`).
- [ ] **Step 2:** The cases (one or more requests each): every host over http; `secure.own.com` over http with GET and with POST (redirect codes) and over https (SNI `secure.own.com`: HSTS, `cert_cn = own.com`); unknown host over http (404 and body) and unknown SNI over https (`cert_cn` of the default certificate); `nohost.test` Host header; `app.test` from 127.0.0.1 (list 1 denies by IP: 403 and body), with and without credentials; `app.test/api/v2/x?q=1` (strip, `X-Forwarded-Prefix`); `/api/v2` vs `/api` precedence; `ip.test` with no credentials, with `X-Forwarded-For: 1.2.3.4` and with `X_Forwarded_For: 1.2.3.4`; `gone.test`; `x.wild.test`, `app.wild.test`, `app.wild.test/very/long/location/path`; `old.test/a/b?c=d`, `temp.test/x`, `oldssl.own.com` over http and https; `site.test/big` and `/small` with `Accept-Encoding: gzip, br, zstd`; `tls.test`.
- [ ] **Step 3:** Run `DOCKFLY_CAPTURE=1 TRAEFIK_BIN=<traefik v3.7, from docker cp> go test ./internal/proxyspec -run TestCaptureProxySpec`, then `go test ./...`. Expected: the files are written; the Go suite is green (the test skips without the variables).
- [ ] **Step 4:** Write `make-go-proxy-fixture.sh`: build `./cmd/dockfly`, copy `go-v0.9.0/` to `/tmp/dockfly-go-proxy-fixture`, run Go there with `DOCKFLY_TRAEFIK=off DOCKFLY_LISTEN=127.0.0.1:18081 DOCKFLY_DOCKER_SOCKET=/nonexistent`, and with `curl` and the fixture's API token create: access list 1 `team` (`ana`/`secret1`, `10.0.0.0/8`); host 1 `app.example.com` → `10.0.0.1:3000`, SSL + force + HSTS, list 1, the three locations of `TestProxyHostLocations`; host 2 `plain.example.com` → https `10.0.0.5:8443`, `skip_tls_verify`, `preserve_host: false`; host 3 `off.example.com` disabled; DNS provider `cloudflare` zone `zone.example`; host 4 `*.zone.example` SSL; custom certificate `own.crt`/`own.key`; host 5 `api.own.com` SSL; redirects `old.example` → `https://new.example` (SSL) and `temp.example` → `https://new.example/landing` (302, no path); streams tcp 15432 → `db:5432`, udp 15353 → `10.0.0.53:53`. Copy `traefik-acme.json` in as `traefik/acme.json`. Stop with SIGTERM, copy `dockfly.db`, both keys and `traefik/acme.json` into `go-v0.9.0-proxy/`; the README lists everything created.
- [ ] **Step 5:** Run the script. Expected: `sqlite3 go-v0.9.0-proxy/dockfly.db 'select count(*) from proxy_hosts'` prints 5.
- [ ] **Step 6:** Commit `Rust port: capture Traefik's proxy behavior and the phase 2 fixtures`.

### Task 2: Phase 1 follow-ups, shared types and module skeleton

**Files:**
- Modify: `rs/Cargo.toml`, `rs/src/lib.rs`, `rs/src/secrets.rs`, `rs/src/auth/mod.rs`, `rs/src/config.rs`, `rs/src/store/go_time.rs`, `rs/src/api/session.rs`, `rs/src/api/mod.rs`, `rs/tests/go_compat.rs`, `rs/tests/common/mod.rs`
- Create: `THIRD_PARTY_NOTICES`, `rs/src/api/domains.rs`, `rs/src/proxy/route.rs`, `rs/src/acme/mod.rs` (only `Challenges`), `rs/src/acme/dns/mod.rs`; doc-comment-only files `rs/src/routing.rs`, `rs/src/proxy/{mod.rs,table.rs,certs.rs,service.rs,server.rs,streams.rs}`, `rs/src/acme/dns/{cloudflare,digitalocean,gandiv5,godaddy,porkbun,duckdns,route53,ovh,namecheap}.rs`

**Interfaces:**
- Produces: `secrets::SecretBox` (renamed from `secrets::Box`); `hash_password` → `$2a$10$…`; `Config` gains `listen_addr: String` (raw `DOCKFLY_LISTEN`, default `":81"`), `http_addr`, `https_addr`, `acme_email: String`, `acme_staging: bool`, `proxy: bool`, `static_addr: String`, and `impl Default for Config` with Go's defaults; `store::go_time::rfc3339(DateTime<Utc>) -> String` (moved from `session::go_time`, re-exported there); `impl Serialize/Deserialize for GoTime` (that format; `FromStr` for reading); `api::collection(router: Router<AppState>, path: &str, mr: MethodRouter<AppState>) -> Router<AppState>`; `api::domains::{normalize_domains(&[String]) -> Result<Vec<String>, ApiError>, is_valid_host(&str) -> bool, INVALID_DOMAIN, NO_DOMAINS, DOMAIN_IN_USE}`.
- Produces in `proxy::route` (plain data, `Clone`, `Debug`, `PartialEq`): `Route { name, domains: Vec<String>, url, preserve_host, skip_tls_verify, ssl, force_https, hsts, compress: bool, middlewares: Vec<String>, path_prefix: String, strip_prefix: bool, redirect: Option<Redirect>, resolver: String }` (`Default`); `Redirect { target: String, permanent: bool, preserve_path: bool }`; `Middleware { IpAllow(Vec<IpNet>), BasicAuth(Vec<(String, String)>), Deny }`; `StreamSpec { name: String, protocol: String, port: u16, address: String }` (`Ord` by port, then protocol); `CustomCert { id: i64, domains: Vec<String>, cert_pem: String, key_pem: String }`; `Dynamic { routes: Vec<Route>, middlewares: BTreeMap<String, Middleware>, streams: Vec<StreamSpec>, custom_certs: Vec<CustomCert> }`; consts `MW_DENY = "dockfly-deny"`, `NO_RESOLVER = "-"`, `CERT_RESOLVER = "letsencrypt"`; `dns_resolver(provider: &str) -> String` (`"dns-" + provider`).
- Produces in `acme`: `Challenges` (`Default`, interior `RwLock<HashMap<String, String>>`; `insert(&self, token, key_auth)`, `remove(&self, token)`, `get(&self, token) -> Option<String>`).
- Produces in `acme::dns`: `#[async_trait] pub trait DnsApi: Send + Sync { async fn set_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()>; async fn remove_txt(&self, fqdn: &str, value: &str) -> anyhow::Result<()>; }` (`fqdn` = `_acme-challenge.<domain>`, no trailing dot) and `pub fn provider(code: &str, env: &BTreeMap<String, String>, http: reqwest::Client) -> anyhow::Result<Box<dyn DnsApi>>` (Task 9 fills the match; unknown codes error with the text in Decisions).

- [ ] **Step 1: Write the failing tests:** `auth::tests::hashes_use_2a`; `config::tests::proxy_defaults` (defaults `":80"`, `":443"`, `""`, `false`, `proxy == true`, `"127.0.0.1:8099"`, `listen_addr == ":81"`; `DOCKFLY_PROXY=off` and `DOCKFLY_TRAEFIK=off` → `proxy == false`); `go_time::tests::json_round_trip` (`GoTime(2026-12-18T10:00:00.12Z)` ⇄ `"2026-12-18T10:00:00.12Z"`; `"0001-01-01T00:00:00Z"` reads); `domains::tests::normalize` (`[" App.Test.com. ", "app.test.com", ""]` → `["app.test.com"]`; `*.a.com` ok; `*.*.a.com`, `a_b.com`, `-a.com` → `invalid_domain` with `domain`; `[]` → `no_domains`; `localhost` ok; `is_valid_host`: `fd00::1`, `web`, `a.b-c_d` true, `http://x`, `a/b`, `""` false); in `tests/users.rs` `collection_routes_accept_trailing_slash` (`GET /api/tokens/`, `/api/users/` → 200; `GET /api/auth/me/` → 404 `route_not_found`).
- [ ] **Step 2:** Run `cargo test`. Expected: FAIL (does not compile).
- [ ] **Step 3:** Implement. `hash_password` = `bcrypt::hash_with_result(p, 10)?.format_for_version(Version::TwoA)`. `Config::from_lookup` starts from `Config::default()`; `tests/common` builds `Config { …, proxy: false, ..Default::default() }`. Register `/tokens` and `/users` through `collection`. Write `THIRD_PARTY_NOTICES` with Temps (repository URL, "MIT OR Apache-2.0", the list of adapted files, filled in by later tasks). Add every crate from Global Constraints.
- [ ] **Step 4:** Run `cargo test`, clippy, and `cargo tree -i openssl-sys` (expected: nothing). Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: phase 2 skeleton, SecretBox, $2a$ hashes, trailing-slash collections`.

### Task 3: Store for proxy hosts, redirects, streams, access lists, DNS providers and certificates

**Files:**
- Create: `rs/src/store/entities/{proxy_host,redirect_host,stream,access_list,dns_provider,certificate}.rs`, `rs/src/store/proxy.rs`
- Modify: `rs/src/store/entities/mod.rs`, `rs/src/store/mod.rs`
- Test: `rs/tests/store_proxy.rs`

**Interfaces:**
- Produces (re-exported from `store`; `Serialize` with Go's keys, `Deserialize`, `Clone`, `Debug`, `Default`):
  - `ProxyHost { id: i64, domains: Vec<String>, target_type, forward_scheme, forward_host: String, forward_port: i64, ssl, force_https, hsts, skip_tls_verify, preserve_host, enabled: bool, access_list_id: Option<i64>, locations: Vec<ProxyLocation>, created_at, updated_at: GoTime }`; `ProxyLocation { path, target_type, forward_scheme, forward_host: String, forward_port: i64, strip_prefix: bool, access: String, access_list_id: Option<i64> }` (`#[serde(default, deny_unknown_fields)]`, it is also API input); `RedirectHost { id, domains, target, permanent, preserve_path, ssl, enabled, created_at, updated_at }`; `Stream { id, protocol, listen_port: i64, forward_host, forward_port: i64, enabled, created_at }`; `AccessList { id, name, users: Vec<AccessUser>, allow_ips: Vec<String>, created_at }`, `AccessUser { username, password_hash }` (hash skipped when empty); `DnsProvider { id, provider, zones: Vec<String>, env_enc: Vec<u8> (serde skip), created_at }`; `Certificate { id, name, domains, issuer, not_after: GoTime, cert_pem: String (skip), key_enc: Vec<u8> (skip), created_at }`.
  - Consts `TARGET_DOCKER/HOST/EXTERNAL`, `LOCATION_ACCESS_INHERIT/PUBLIC/LIST`, `SETTING_PREVIEW_DOMAIN = "preview_domain"`, `SETTING_PREVIEW_ACCESS_LIST = "preview_access_list"`.
  - `Store` methods (`Result<_, DbErr>`; a missing row on update/delete → `DbErr::RecordNotFound` via `must_affect`): `list_proxy_hosts` (by id), `get_proxy_host(id) -> Option`, `create_proxy_host(&mut ProxyHost)` (sets id, `created_at = updated_at = GoTime::now()`), `update_proxy_host(&mut ProxyHost)` (sets `updated_at`, never writes `created_at`), `delete_proxy_host(id)`; the same five for redirects; streams likewise with `list_streams` by `listen_port` and no `updated_at`; access lists list/get/create/delete + `update_access_list` writing only `name`, `users`, `allow_ips`; `list_dns_providers`, `create_dns_provider`, `update_dns_provider` (only `zones`, `env_enc`), `delete_dns_provider`; `list_certificates`, `create_certificate`, `delete_certificate`.

- [ ] **Step 1: Write the failing tests:**
  - `reads_go_rows`: on a copy of `go-v0.9.0-proxy`, host 1 has domains `["app.example.com"]`, `access_list_id == Some(1)`, location paths `/api/v2`, `/admin`, `/api`; list 1's `ana` hash starts `$2a$10$`; the DNS provider's zones are `["zone.example"]`; certificate 1 has domains `["own.com", "*.own.com"]`, `not_after` in 2099; streams come ordered 15353, 15432.
  - `writes_gos_text`: raw SQL after creating reads `domains = '["a.test"]'`, `locations = '[{"path":"/api","target_type":"external","forward_scheme":"http","forward_host":"x","forward_port":1,"strip_prefix":false,"access":"inherit","access_list_id":null}]'`, `users = '[{"username":"ana","password_hash":"$2a$10$x"}]'`, `created_at` matching `^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(\.\d{1,6})?\+00:00$`.
  - `missing_rows_are_not_found`, `update_keeps_created_at`, `null_json_reads_empty` (a `locations = 'null'` row reads as `[]`).
- [ ] **Step 2:** Run `cargo test --test store_proxy`. Expected: FAIL.
- [ ] **Step 3:** Implement. Entities keep JSON columns as `String` (like `user.recovery_codes`); `proxy.rs` converts with `serde_json`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: store for proxy hosts, redirects, streams, access lists and certificates`.

### Task 4: Routing and the route table

**Files:**
- Modify: `rs/src/routing.rs`, `rs/src/proxy/table.rs`
- Test: unit tests in both files

**Interfaces:**
- Consumes: store types (Task 3), `proxy::route` (Task 2).
- Produces in `routing`: `PREVIEW_ROUTE_NAME = "previews"`; `Site { id, name, domains, ssl, force_https, hsts, previews: bool, access_list_id, locations }`, `App { id, port: i64, domains, ssl, force_https, hsts, access_list_id, stopped, server_id: Option<i64>, current: Option<AppCurrent> }`, `AppCurrent { container }`, `PreviewDeployment { id, preview }` (`Deserialize`, `#[serde(default)]`, unknown fields ignored); `Previews { domain, access_list_id: Option<i64>, by_site: BTreeMap<i64, Vec<PreviewDeployment>> }`; `Snapshot { hosts, sites, apps, redirects, streams, access_lists, previews, custom_certs: Vec<CustomCert>, static_url: String, resolver: Box<dyn Fn(&[String]) -> String + Send + Sync> }`; `Plan { dynamic: Dynamic, remote: BTreeMap<i64, Vec<Route>> }`; `build(&Snapshot) -> Plan`; `access_list_usage(&Snapshot) -> HashMap<i64, usize>`; `preview_host`, `redirect_route_name`, `proxy_host_route(&ProxyHost) -> Option<Route>`, `site_route(&Site, &str) -> Option<Route>`, `backend_url(scheme, host: &str, port: i64) -> String`, `access_list_middlewares(id, allow_ips: &[String], users: &BTreeMap<String, String>, into: &mut BTreeMap<String, Middleware>) -> Vec<String>`.
- Produces in `proxy::table`: `Step { IpAllow(Vec<IpNet>), BasicAuth(Vec<(String, String)>), Deny, StripPrefix(String), Redirect(Redirect), RedirectHttps, Compress, Hsts }`; `Upstream { scheme: String, host: String, port: u16, pass_host: bool, verify: bool }`; `Router { name: String, rule: String, priority: usize, hosts: Vec<String>, path_prefix: String, steps: Vec<Step>, upstream: Option<Upstream> }`; `CertRequest { resolver: String, domains: Vec<String> }` (`Eq`, `Hash`); `RouteTable { web: Vec<Arc<Router>>, secure: Vec<Arc<Router>>, cert_requests: Vec<CertRequest> }` with `build(&Dynamic) -> RouteTable` and `find(&self, secure: bool, host: &str, path: &str) -> Option<Arc<Router>>`.

- [ ] **Step 1: Write the failing tests:**
  - Port `internal/routing/routing_test.go` (all six tests; drop the static-table assertion, which is phase 3) and `TestPreviewHost`.
  - Port `internal/traefik/config_test.go` onto the table: `build_dynamic` (ph-1 web router = `[RedirectHttps]`, secure router upstream `http://web:3000` with `Hsts`, ph-2 has no secure router, `pass_host == false`, `verify == false`, ph-3 absent, ph-4 host `[fd00::1]`), `site_route` (secure steps start with `Compress`, web router only redirects, `pass_host`), `access_list_order` (`[IpAllow, BasicAuth, Compress]` on the secure router), `redirect_route` (both routers end in `Redirect`, no upstream), `wildcard_and_resolvers` (rule ``HostRegexp(`^[a-z0-9-]+\.example\.com$`) || Host(`example.com`)``, priority 1; cert request `dns-cloudflare` for `["*.example.com","example.com"]`; no request for resolver `-`), `wildcard_location_below_concrete_host` (priorities `wildcard < concrete < concrete-loc`).
  - `find_matches_like_traefik`: host match is case-insensitive and ignores `:port`; `*.wild.test` matches `x.wild.test` but not `a.b.wild.test` nor `wild.test`; the longest matching path prefix wins within a host; no match → `None`.
  - `cert_requests`: resolver `""` becomes `letsencrypt`; duplicate domain sets (a host and its locations) give one request.
- [ ] **Step 2:** Run `cargo test routing proxy::table`. Expected: FAIL.
- [ ] **Step 3:** Port `internal/routing/routing.go` (without `Plan.Static`/`SiteDir`) and `ProxyHostRoute`, `SiteRoute`, `BackendURL`, `LocationURL`, `AccessListMiddlewares` from `config.go`. `RouteTable::build` follows `BuildDynamic` router by router: same `rule` text and priority formula (`1000 + len(rule)`, wildcards `1` or `2 + len(path_prefix)`), steps in Go's middleware order (access list names → `StripPrefix` → `Redirect` → `Compress` → `Hsts` on the secure router; the web router of an SSL + force route is `[RedirectHttps]` only), routers sorted by priority descending, then name. A middleware name with no entry in `Dynamic.middlewares` resolves to `Deny`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: routing plan and route table`.

### Task 5: Certificates: SNI index, acme.json, custom certificates and status

**Files:**
- Modify: `rs/src/proxy/certs.rs`
- Test: unit tests in the file, using `rs/tests/fixtures/certs/`

**Interfaces:**
- Produces: `CertStore` (`impl rustls::server::ResolvesServerCert`; `new() -> CertStore` with a generated default certificate; `replace(&self, custom: &[CustomCert], acme: &[StoredCert])` swaps an `ArcSwap<CertIndex>`; lookup: exact SNI, then `*.<parent>`, custom before ACME, otherwise the default certificate; `covering(&self, domains: &[String]) -> Option<CertInfo>`); `default_certificate() -> CertifiedKey` (rcgen, self-signed, CN `Dockfly default certificate`); `StoredCert { resolver: String, main: String, sans: Vec<String>, chain_pem: String, key_pem: String }`; `AcmeJson` with `load(&Path) -> anyhow::Result<AcmeJson>` (missing or empty → empty), `certificates(&self) -> Vec<StoredCert>`, `upsert(&mut self, StoredCert)` (replaces the entry with the same resolver and `main`), `save(&self, &Path) -> anyhow::Result<()>` (0600, atomic, unknown fields kept); `CertInfo { not_before, not_after: DateTime<Utc>, issuer: String }`; `ParsedCert { info, dns_names, subject_cn, issuer_cn }`; `parse_cert_pem(&str) -> Option<ParsedCert>`; `check_key_pair(cert_pem, key_pem) -> Result<ParsedCert, String>` with Go's texts (`tls: failed to find any PEM data in certificate input`, `… in key input`, `tls: failed to parse private key`, `tls: private key does not match public key`); `hint(&str) -> &'static str`; `CertTracker` (`Default`) with `record_error(&self, domains: &[String], msg: &str, at: DateTime<Utc>)` and `status(&self, acme: &[StoredCert], domains: &[String], now: DateTime<Utc>, custom: &HashMap<String, CertInfo>) -> Vec<CertStatus>`; `CertStatus` serialized like Go's (`domain`, `status`, `not_after`, `issuer`, `staging`, `error`, `error_at`, `hint`; `omitempty` fields skipped).

- [ ] **Step 1: Write the failing tests:**
  - `sni_lookup`: with `own.crt`/`own.key` as a custom certificate, SNI `own.com` and `x.own.com` resolve to it, `a.b.own.com` and no SNI get the default certificate; after `replace` with nothing, `own.com` gets the default.
  - `imports_traefik_acme_json`: `AcmeJson::load(traefik-acme.json).certificates()` gives two entries (resolvers `letsencrypt` and `dns-cloudflare`); after `replace`, SNI `x.imported.test` resolves; `upsert` + `save` + reload keeps the `Account` object byte-identical as JSON and the file mode 0600.
  - `cert_status`: port `TestCertStatus` with `status-acme.json` (`record_error` stands in for the log lines; same statuses, hints, staging flag, old error hidden).
  - `key_pairs` and `hints`: as Go (`own` pair ok with `dns_names == ["own.com", "*.own.com"]`, `other.key` mismatch text, `rsa` pair ok with CN `rsa.test`, garbage cert and garbage key texts; one message per `Hint` branch).
- [ ] **Step 2:** Run `cargo test proxy::certs`. Expected: FAIL.
- [ ] **Step 3:** Implement. Adapt the PEM-to-rustls conversion and SNI normalization from Temps `crates/temps-proxy/src/tls_cert_loader.rs` (`CachedCert::to_rustls`, `normalize_sni`). Key-pair check: `rustls::crypto::ring::sign::any_supported_type(&key)?.public_key()` compared with the certificate's SubjectPublicKeyInfo; certificate fields via `x509-parser`. Expiring threshold 14 days, staging check and issuer name as `internal/traefik/certs.go`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: certificate index, acme.json and certificate status`.

### Task 6: The Pingora proxy service and server

**Files:**
- Modify: `rs/src/proxy/service.rs`, `rs/src/proxy/server.rs`, `rs/src/proxy/mod.rs`
- Test: `rs/tests/proxy_behavior.rs` (replays `cases.json`), unit tests in `service.rs`

**Interfaces:**
- Consumes: `RouteTable::find` (Task 4), `CertStore` (Task 5), `acme::Challenges` (Task 2).
- Produces: `ProxyShared { table: Arc<ArcSwap<RouteTable>>, certs: Arc<CertStore>, challenges: Arc<Challenges>, trusted: Arc<Vec<IpNet>> }` (`Clone`); `ProxyStatus { running: bool, started_at: Option<GoTime>, last_error: String }` (`Serialize` like Go's Traefik status); `server::start(http_addr: &str, https_addr: &str, shared: ProxyShared) -> anyhow::Result<ProxyHandle>`; `ProxyHandle::status(&self) -> ProxyStatus`, `ProxyHandle::shutdown(self)` (graceful, returns within 11 s); `service::DockflyProxy` implementing `pingora::proxy::ProxyHttp`.

- [ ] **Step 1: Write the failing tests:**
  - `proxy_behavior::matches_traefik`: load `snapshot.json` (resolver from `resolvers`, custom certs from the fixture files), build the table, start echo upstreams on the snapshot's ports (same JSON answer as Task 1's) and the proxy on `127.0.0.1:0`-style free ports, then for every case send the request (TLS cases with SNI, trusting nothing, reading the peer certificate CN) and assert `status`, the recorded response headers, `body` when present, `cert_cn` (`default` stands for any certificate whose CN is the default one) and the `upstream` block. `X-Forwarded-For` and `X-Real-Ip` compare after replacing the test client's address with `127.0.0.1`.
  - `acme_challenge_is_answered_first`: with token `t1` → `t1.key` in `Challenges`, `GET http://<any host>/.well-known/acme-challenge/t1` → 200 `t1.key` even for a host with force-HTTPS or a deny list; an unknown token falls through to normal routing.
  - `table_swap_needs_no_restart`: storing a new `RouteTable` in `shared.table` makes the next request use it.
  - `websocket_upgrade`: an `Upgrade: websocket` request through `plain.test` reaches an upstream that answers 101 and bytes flow both ways.
  - `shutdown_is_graceful`: a request in flight (upstream sleeps 1 s) completes after `shutdown()` is called; `shutdown` returns within 11 s; a second bind to the same port then succeeds.
  - `bind_failure_is_reported`: with the HTTP port already taken, `status()` has `running: false` and a non-empty `last_error`.
- [ ] **Step 2:** Run `cargo test --test proxy_behavior proxy::service`. Expected: FAIL.
- [ ] **Step 3:** Implement:
  - `request_filter`: ACME challenge (plain listener only); `find(secure, host, path)` where `secure` = the session has a TLS digest; 404 with Traefik's body when nothing matches; then the router's steps in order: `IpAllow` (client address = peer, or the last untrusted hop of `X-Forwarded-For` when the peer is in `trusted`), `BasicAuth` (bcrypt in `spawn_blocking`; 401 with `WWW-Authenticate: Basic realm="Dockfly"`), `Deny`, `Redirect`/`RedirectHttps` (regex `^https?://[^/]+(/.*)?$` semantics, status codes as captured).
  - `upstream_peer`: `HttpPeer` to the router's upstream; HTTPS upstreams get SNI = host and `verify_cert`/`verify_hostname` = `upstream.verify`.
  - `upstream_request_filter`: Host (kept or upstream `host:port`), strip prefix + `X-Forwarded-Prefix`, the `X-Forwarded-*`/`X-Real-Ip` set exactly as captured, `Authorization` removed after basic auth, header names containing `_` that alias a managed `X-Forwarded-*`/`X-Real-Ip` header dropped (Traefik's `aliasHeadersStrategy: delete`).
  - `response_filter`: HSTS. Compression through pingora's `ResponseCompressionBuilder` in `init_downstream_modules`, disabled per request unless the router has `Compress`; if the captured size or type rules differ from the module's, record the difference in the README's known differences.
  - `server::start`: a dedicated OS thread runs `pingora::server::Server::new_with_opt_and_conf(None, conf)` (`threads` = available parallelism capped at 4, `grace_period_seconds = Some(0)`, `graceful_shutdown_timeout_seconds = Some(10)`) with one proxy service listening on `http_addr` (TCP) and `https_addr` (TLS: `TlsSettings::with_callbacks` + `set_cert_resolver(certs)` + `enable_h2()`), and `server.run(RunArgs { shutdown_signal })` where the signal is a `ShutdownSignalWatch` fed by a channel that `ProxyHandle::shutdown` triggers with `GracefulTerminate`. Bind both addresses with `std::net::TcpListener` first so a failure is reported in the status instead of panicking Pingora's thread.
  - Adapt from Temps: the bootstrap and the shutdown bridge from `crates/temps-proxy/src/server.rs` (`setup_proxy_server`, `ShutdownSignalBridge`, `public_tls_settings`, `bind_or_report`); the challenge path and answer from `crates/temps-proxy/src/proxy/acme.rs` (`ACME_HTTP01_PREFIX`, `answer_stored_acme_challenge`); loopback/mapped-address handling from `crates/temps-proxy/src/client_ip.rs`. Add each to `THIRD_PARTY_NOTICES`.
- [ ] **Step 4:** Run the tests and clippy. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: Pingora proxy service matching Traefik's behavior`.

### Task 7: TCP and UDP streams

**Files:**
- Modify: `rs/src/proxy/streams.rs`
- Test: unit tests in the file

**Interfaces:**
- Produces: `StreamManager` (`Default`) with `apply(&self, specs: &[StreamSpec]) -> Vec<(StreamSpec, String)>` (starts listeners that are new, stops the ones gone, restarts the ones whose target changed; returns the specs that failed to bind with the error text), `shutdown(&self)`.

- [ ] **Step 1: Write the failing tests:** `tcp_forwards` (a TCP echo behind a stream; bytes round-trip; two concurrent clients); `udp_forwards` (a UDP echo; replies reach the right client; a session idle for 3 s is dropped); `apply_is_live` (adding a port starts listening without touching the others; removing it refuses new connections; changing the target sends new connections to the new target); `bind_failure_is_returned` (an occupied port comes back in the result, the others still start).
- [ ] **Step 2:** Run `cargo test proxy::streams`. Expected: FAIL.
- [ ] **Step 3:** Implement with tokio: one task per listener holding a `CancellationToken`-like `watch` sender; TCP via `copy_bidirectional` with a target resolved per connection (container names resolve through DNS each time); UDP with a map client address → connected socket, reply task per session, 3 s idle timeout. Listen on all interfaces as Traefik's `:<port>` entrypoints did.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: TCP and UDP streams on tokio`.

### Task 8: ACME manager

**Files:**
- Modify: `rs/src/acme/mod.rs`
- Test: unit tests in the file; `rs/tests/acme_pebble.rs` (`#[ignore]`, runs when `PEBBLE_DIRECTORY` is set)

**Interfaces:**
- Consumes: `CertRequest` (Task 4), `CertStore`, `AcmeJson`, `StoredCert`, `CertTracker` (Task 5), `acme::Challenges` and `acme::dns::DnsApi` (Task 2).
- Produces: `#[async_trait] trait Issuer: Send + Sync { async fn issue(&self, req: &CertRequest) -> anyhow::Result<(String, String)> }` (chain PEM, key PEM); `AcmeIssuer::new(directory_url: &str, email: &str, account_path: PathBuf, challenges: Arc<Challenges>, dns: Arc<dyn Fn(&str) -> anyhow::Result<Box<dyn DnsApi>> + Send + Sync>, http: reqwest::Client) -> AcmeIssuer`; `Manager::new(issuer: Arc<dyn Issuer>, acme_json: PathBuf, certs: Arc<CertStore>, tracker: Arc<CertTracker>) -> Manager`; `Manager::ensure(&self, wanted: &[CertRequest], custom: &[CustomCert], now: DateTime<Utc>)` (one pass); `Manager::run(self: Arc<Self>, wanted: watch::Receiver<(Vec<CertRequest>, Vec<CustomCert>)>, stop: watch::Receiver<bool>)` (passes on change and every 12 h).

- [ ] **Step 1: Write the failing tests** with a fake `Issuer` that records calls and returns certificates built with rcgen:
  - `issues_missing`: a request with no covering certificate is issued once, saved to `acme.json` under its resolver, and served by `CertStore`.
  - `skips_covered`: a request covered by a custom certificate or by an ACME certificate valid for 31+ days issues nothing; one with 29 days left is renewed.
  - `failures_back_off`: a failing issuer is called once per pass; the next pass within 1 h skips it, after 1 h it retries, after a second failure the wait is 2 h (time injected through `now`); `tracker.status` shows the error with its hint.
  - `one_order_per_set`: two concurrent `ensure` calls for the same set issue once.
  - `acme_pebble::http01_and_dns01` (ignored): against Pebble, HTTP-01 through a running proxy on Pebble's `httpPort`, and DNS-01 through a fake provider wired to Pebble's challenge test server.
- [ ] **Step 2:** Run `cargo test acme`. Expected: FAIL.
- [ ] **Step 3:** Implement. `AcmeIssuer` loads or creates the account (`acme-account.json`, per directory URL), orders with the request's domains (`main` = first), answers HTTP-01 through `Challenges` (resolver `letsencrypt`) or DNS-01 through the provider of `dns-<code>` (TXT at `_acme-challenge.<domain without *.>`; wait until `https://cloudflare-dns.com/dns-query` and `https://dns.google/resolve` both return the value, up to 2 min, polling every 5 s; then `set_ready`), polls the order, finalizes with a new P-256 key, removes TXT records and challenges in every outcome. Directory: Let's Encrypt production, staging when `DOCKFLY_ACME_STAGING=true`; contact `mailto:<DOCKFLY_ACME_EMAIL>` when set. Adapt from Temps `crates/temps-domains/src/tls/providers.rs` (`LetsEncryptProvider`: `get_or_create_acme_account`, `handle_http_challenge`, `handle_dns_challenge`, `wait_for_order_ready`, `generate_certificate_from_order`, `collect_authorization_errors`) and `crates/temps-domains/src/domain_service/dns01.rs` (the DNS-01 sequence and cleanup). Add both to `THIRD_PARTY_NOTICES`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: ACME manager with HTTP-01 and DNS-01`.

### Task 9: DNS-01 providers

**Files:**
- Modify: `rs/src/acme/dns/mod.rs` (the `provider` match), `rs/src/acme/dns/{cloudflare,digitalocean,gandiv5,godaddy,porkbun,duckdns,route53,ovh,namecheap}.rs`
- Test: unit tests per file against a local axum mock of the provider's API

**Interfaces:**
- Produces: one `DnsApi` per code of Go's `dnsCatalog`, built from the same environment variables (`CLOUDFLARE_DNS_API_TOKEN`; `DO_AUTH_TOKEN`; `GANDIV5_PERSONAL_ACCESS_TOKEN`; `GODADDY_API_KEY`, `GODADDY_API_SECRET`; `PORKBUN_API_KEY`, `PORKBUN_SECRET_API_KEY`; `DUCKDNS_TOKEN`; `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, `AWS_HOSTED_ZONE_ID`; `OVH_ENDPOINT`, `OVH_APPLICATION_KEY`, `OVH_APPLICATION_SECRET`, `OVH_CONSUMER_KEY`; `NAMECHEAP_API_USER`, `NAMECHEAP_API_KEY`). Each struct has `base_url: String` (the real API by default, overridden in tests).

- [ ] **Step 1: Write the failing tests**, one per provider: `set_txt` then `remove_txt` for `_acme-challenge.app.zone.example` sends the requests the provider's API documents (method, path, auth header or signature, body) and the mock answers success; an API error becomes an `Err` with the provider's message; `provider("hetznerv2", …)` errs with the Decisions text.
- [ ] **Step 2:** Run `cargo test acme::dns`. Expected: FAIL.
- [ ] **Step 3:** Implement on `reqwest`. Zone discovery where the API needs it (Cloudflare: `GET /zones?name=`, walking up the labels; DigitalOcean, GoDaddy, Gandi, Porkbun: the registered domain is the longest suffix the account owns). Route53 signs with SigV4 (`hmac` + `sha2`, region `us-east-1` unless `AWS_REGION`). OVH signs `$1$` + SHA-1 of `secret+consumer+method+url+body+timestamp` (`sha1`), using `/auth/time`. Namecheap: `getHosts`, then `setHosts` with the full list plus/minus the TXT record (its API has no single-record call; never drop existing records — test it). Adapt the Cloudflare record logic from Temps `crates/temps-domains/src/dns_provider.rs` (`CloudflareDnsProvider::set_txt_record`, `remove_txt_record`, `get_txt_records_by_full_name`) onto plain reqwest and add it to `THIRD_PARTY_NOTICES`. Provider files are disjoint: this task may be split among agents by file, with `mod.rs` merged last.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: DNS-01 providers of the catalog`.

### Task 10: Apply, startup and shutdown

**Files:**
- Create: `rs/src/api/apply.rs` (snapshot, apply, cert plan, status handler)
- Modify: `rs/src/api/mod.rs` (`AppState`, `/status` route), `rs/src/api/session.rs`, `rs/src/api/auth_layer.rs`, `rs/src/main.rs`, `rs/tests/common/mod.rs`, `rs/tests/auth.rs`
- Test: `rs/tests/proxy_app.rs`

**Interfaces:**
- Consumes: Tasks 3–9.
- Produces: `AppState` fields `shared: ProxyShared`, `streams: Arc<StreamManager>`, `tracker: Arc<CertTracker>`, `acme_wanted: watch::Sender<(Vec<CertRequest>, Vec<CustomCert>)>`, `apply_lock: Arc<tokio::sync::Mutex<()>>`, `proxy: Arc<Mutex<Option<ProxyHandle>>>`. Methods: `prepare(&self) -> anyhow::Result<()>` (load `acme.json` into `CertStore`, then `apply`); `apply(&self) -> anyhow::Result<()>`; `snapshot(&self) -> anyhow::Result<Snapshot>`; `load_cert_plan(&self) -> anyhow::Result<CertPlan>`; `dns_env(&self, code: &str) -> BTreeMap<String, String>`; `static_url(&self) -> String`; `reserved_ports(&self) -> BTreeMap<u16, String>`; `CertPlan { custom: Vec<Certificate>, dns: Vec<DnsProvider> }` with `resolver(&self, &[String]) -> String`, and free `covers`, `in_zone`. Handler `apply::status`. Test helpers: `TestApp.state: AppState`, `start_configured(f: impl FnOnce(&mut Config))`, `start_from_dir(src: &Path, f: impl FnOnce(&mut Config))` (recursive copy); with `proxy = true` the helper binds the proxy on free ports and exposes `TestApp.http_port`/`https_port`.

- [ ] **Step 1: Write the failing tests** in `tests/proxy_app.rs`:
  - `upgrade_serves_existing_certificates`: `start_from_dir(go-v0.9.0-proxy, proxy on)`; an HTTPS request with SNI `imported.test` presents the imported certificate; SNI `api.own.com` presents `own.crt`; no ACME order is attempted for `imported.test` (fake issuer).
  - `go_routes_work_at_startup`: over the proxy port, `Host: off.example.com` → 404, `Host: old.example` → 301 to `https://new.example/`, `Host: app.example.com` over http → 301 to https.
  - `api_changes_route_live`: create a proxy host to a local echo through the API; the next request through the proxy reaches it; delete it; the next gets 404.
  - `apply_completes_when_the_request_is_dropped`: insert a host through the store, `timeout(Duration::ZERO, st.apply())`, sleep 300 ms: the table routes it.
  - `concurrent_applies_end_consistent`: 20 concurrent `apply()` while hosts are inserted; afterwards the table equals the one a final `apply()` builds.
  - `cookie_follows_the_proxy`: proxy on → `__Host-dockfly_session=…; Secure` without `X-Forwarded-Proto`; off + `X-Forwarded-Proto: https` → `dockfly_session=…; Secure`; neither → no `Secure` (update `tests/auth.rs` lines 158–176 to these rules and remove the `shortcut:` comment in `session.rs`).
  - `status_reports_the_proxy`: off → `{"version":"dev","docker_available":false,"traefik":{"running":false,"last_error":"Proxy disabled (development mode)"}}`; on → `traefik.running == true` with `started_at`.
  - Unit `apply::tests::cert_plan`: as Go's `certPlan.resolver` (custom `["own.com","*.own.com"]` covers `api.own.com` and `["own.com","x.own.com"]` → `-`, not `a.b.own.com` nor `*.own.com`; provider `cloudflare` zone `zone.com` covers `["*.zone.com","zone.com"]` → `dns-cloudflare`; otherwise `""`).
- [ ] **Step 2:** Run `cargo test --test proxy_app --test auth`. Expected: FAIL.
- [ ] **Step 3:** Implement following Go's `Apply`/`snapshot`/`loadCertPlan`/`reservedPorts`/`handleStatus`:
  - `apply` holds `apply_lock`, runs inside `tokio::spawn` (the caller awaits), builds the snapshot (proxy hosts, redirects, streams, access lists, custom certificates with keys opened by `SecretBox`, `static_url`, `previews.domain` from `preview_domain`, `previews.access_list_id` from `preview_access_list` parsed as i64; sites, apps and `by_site` empty), `routing::build`, `RouteTable::build`, stores the table, `streams.apply` (failures logged with the port), `CertStore::replace(custom, acme.json)`, sends `(cert_requests, custom)` to the ACME manager.
  - `main.rs`: install the ring provider; `AppState::open`; `prepare` (errors stop startup); when `config.proxy`: `proxy::server::start` (a bind failure is logged and kept in the status; the panel still serves) and spawn `Manager::run` with an `AcmeIssuer` whose DNS factory reads `dns_env`; otherwise log `Proxy disabled (DOCKFLY_PROXY=off): routes are computed but not served`. On SIGINT/SIGTERM: stop `serve`, `ProxyHandle::shutdown`, stop ACME and streams, close the DB.
  - `cookie_name`/`Secure` and `/api/status` as in Decisions; `version` = `option_env!("DOCKFLY_VERSION").unwrap_or("dev")`.
  - `tests/common` calls `prepare` after `AppState::open`.
- [ ] **Step 4:** Run `cargo test` and clippy. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: apply routes live and run the proxy next to the panel`.

### Task 11: Proxy hosts, locations, access lists and redirects API

**Files:**
- Create: `rs/src/api/proxy_hosts.rs` (input, locations, handlers, `check_domains`, `check_ssl`, `check_access_list`, the containers stub), `rs/src/api/access_lists.rs`, `rs/src/api/redirects.rs`
- Modify: `rs/src/api/mod.rs` (routes only)
- Test: `rs/tests/proxy_hosts.rs`, `rs/tests/access_lists.rs`, `rs/tests/redirects.rs`

**Interfaces:**
- Consumes: `AppState::{apply, load_cert_plan, snapshot}`, `routing::access_list_usage`, `domains::*`, `users::path_id`, `hash_password`, store types; assertions read `app.state.shared.table.load()`.
- Produces: `GET|POST /proxy-hosts`, `PUT|DELETE /proxy-hosts/{id}`, the same for `/redirects` and `/access-lists` (collections via `collection`), `GET /docker/containers` → `{"available":false,"containers":[]}`; `check_ssl` (`wildcard_ssl_needs_dns`), `check_domains(st, domains, kind, self_id)` (proxy hosts then redirects; 409 `domain_in_use` with `domain`, `kind`).

- [ ] **Step 1: Write the failing tests** by porting `TestProxyHostCRUD` (`api_test.go`), `TestProxyHostLocations` (`locations_test.go`), `TestAccessLists` (`access_lists_test.go`) and `TestAccessListUsageAndFailClosed` (`access_usage_test.go`; set `preview_access_list` = `1` with SQL through a second `Store::open`), asserting on the route table where Go read `dockfly.yml` (router names `ph-1`, `ph-1-loc0`…, steps, upstream URLs, the basic-auth user `oswa` with a `$2a$` hash that survives an edit without password), plus:
  - `create_response_shape`: an `external` host answers 201 `{"proxy_host": {…}, "warnings": null}`; a `docker` host answers `"warnings": ["Docker isn't available: couldn't check the container's network"]`; a docker location with another host adds `"/api: Docker isn't available: couldn't check the container's network"`.
  - `redirect_rules`: `ftp://x` and `new.com` → `redirect_target_invalid`; `https://new.com/$1` → `redirect_target_dollar`; `old.com` → `https://old.com/` → `redirect_loop`; `https://new.com/` stored as `https://new.com`; defaults `permanent`, `preserve_path`, `enabled` true; a domain of a proxy host → 409 `domain_in_use` `{"domain":"a.test","kind":"proxy_host"}`; update 999 → 404 `redirect_not_found`; delete → 204 and the `rd-1` routers are gone.
  - `access_list_rules`: password `12345` → `access_list_password_too_short` (`username`, `min=6`); duplicate username → `access_list_user_invalid`; `::1` → `::1/128`; create and update answer `{"id":1}`; deleting an unused list → 204.
  - `collections_accept_trailing_slash`: `GET /api/proxy-hosts/`, `/api/redirects/`, `/api/access-lists/` → 200; `PUT /api/proxy-hosts/1/` → 404.
- [ ] **Step 2:** Run `cargo test --test proxy_hosts --test access_lists --test redirects`. Expected: FAIL.
- [ ] **Step 3:** Implement following `proxy_hosts.go`, `access_lists.go`, `redirects.go`, `domains.go` and `ensureReachable`'s no-Docker branch (validation order and messages as Go; `maxLocations = 50`; stable longest-first sort; a location error wraps the inner one as `location_invalid` with `path` and `detail`; redirect targets checked with `url::Url`, stored as the trimmed input; access-list IPs: `IpAddr` → `/32` or `/128`, `IpNet` → `.trunc()`).
- [ ] **Step 4:** Run the tests and clippy. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: proxy hosts, locations, access lists and redirects`.

### Task 12: Certificates, DNS providers and streams API

**Files:**
- Create: `rs/src/api/certificates.rs` (catalog, DNS providers, custom certificates, `/certificates`), `rs/src/api/streams.rs`
- Modify: `rs/src/api/mod.rs` (routes only)
- Test: `rs/tests/certificates.rs`, `rs/tests/streams.rs`

**Interfaces:**
- Consumes: `AppState::{apply, dns_env, reserved_ports}`, `SecretBox`, `proxy::certs::{check_key_pair, parse_cert_pem, CertTracker::status, AcmeJson}`, `domains::normalize_domains`.
- Produces: `GET /certificates`, `GET /dns-providers/catalog`, `GET|PUT /dns-providers`, `DELETE /dns-providers/{id}`, `GET|POST /custom-certificates`, `DELETE /custom-certificates/{id}`, `GET|POST /streams`, `PUT|DELETE /streams/{id}`.

- [ ] **Step 1: Write the failing tests** by porting `TestCertificatesAndWildcards` (`certificates_test.go`) with `fixtures/certs/own.*` and `other.key` (the DNS env check uses `app.state.dns_env("cloudflare")`; the wildcard host gets cert request `dns-cloudflare`; `api.own.com` is served `own.crt` through the proxy instead of checking `certFile:`; no key file is written to disk), plus:
  - `catalog`: 9 entries in Go's order and texts, first `cloudflare` with field `CLOUDFLARE_DNS_API_TOKEN` (`secret: true`).
  - `dns_provider_rules`: `"Bad Code!"` → `dns_provider_code_invalid`; zone `*.a.com` → `dns_zone_wildcard`; env `LD_PRELOAD` → `dns_env_name_invalid` (`name`); `hetznerv2` with empty env → `dns_env_required`; a second provider claiming `zone.com` → 409 `dns_zone_taken` (`zone`, `provider`); save answers `{"id":1,"traefik_restarted":false}`; list masks every value as `••••••••`; delete 999 → 404 `dns_provider_not_found`.
  - `custom_certificate_rules`: `rsa.*` → 201 with domains `["rsa.test"]` and issuer = issuer CN; `nodomain.*` → `cert_no_domains`; garbage cert → `cert_key_pair_invalid` with `detail` `tls: failed to find any PEM data in certificate input`; JSON never holds `cert_pem` or `key_enc`; delete → 204 and SNI `own.com` falls back to the default certificate.
  - `certificate_status`: an SSL host `imported.test` (with `traefik-acme.json` in place) is `valid`; an SSL host with no certificate is `pending`.
  - `stream_rules`: `sctp` → `stream_protocol_invalid`; port 0 → `stream_ports_invalid`; host `a/b` → `stream_forward_host_invalid`; tcp on 81 → 400 `stream_port_reserved` `{"port":"81","addr":":81"}`; udp on 81 allowed; a second tcp 15432 → 400 `stream_port_taken`; create answers 201 `{"stream":{…},"traefik_restarted":false}` and the port forwards to a local echo at once; list items carry `"published": null`; delete answers 200 `{"stream":null,"traefik_restarted":false}` and the port stops accepting.
- [ ] **Step 2:** Run `cargo test --test certificates --test streams`. Expected: FAIL.
- [ ] **Step 3:** Implement following `certificates.go`, `certs.go` and `streams.go`, minus the Traefik files: DNS env sealed as a JSON object with sorted keys (a masked value keeps the stored one); saving or deleting a provider calls `apply` (the ACME manager picks up new credentials on its next pass); `/certificates` covers enabled SSL proxy hosts and redirects, sorted and deduplicated, with custom certificates from `parse_cert_pem` and ACME ones from `acme.json`.
- [ ] **Step 4:** Run the tests and clippy. Expected: PASS.
- [ ] **Step 5:** Commit `Rust port: certificates, DNS providers and streams`.

### Task 13: Parity, measurements and the image

**Files:**
- Modify: `rs/Dockerfile` (build stage: `apk add musl-dev cmake build-base`; no Traefik; `EXPOSE 80 443 81`), `rs/README.md`, `docs/superpowers/plans/2026-12-18-rust-port-roadmap.md`

- [ ] **Step 1:** `cd web && npm run build`; record the phase 1 numbers (binary 4.7 MB, image 2.4 MB gzip, idle RSS 1.6 MiB); `cargo build --release`.
- [ ] **Step 2:** API parity: run Go (`DOCKFLY_TRAEFIK=off`) and then Rust on separate copies of `go-v0.9.0-proxy`, and compare the JSON of `GET /api/proxy-hosts`, `/redirects`, `/streams`, `/access-lists`, `/dns-providers`, `/custom-certificates`, `/certificates` (same values; key order may differ). Expected: equal.
- [ ] **Step 3:** Behavior parity: `cargo test --test proxy_behavior` green (it replays Traefik's recorded behavior). Then run the release binary with `DOCKFLY_HTTP_ADDR=:18080 DOCKFLY_HTTPS_ADDR=:18443 DOCKFLY_LISTEN=127.0.0.1:18081` on a fixture copy, a `python3 -m http.server` upstream, and through the API token: add a proxy host to it (hit through :18080), a redirect, an access list (401/200), a TCP stream (connect works, delete stops it), the custom certificate (`openssl s_client -servername api.own.com` shows `own.com`). SIGTERM: exits within 11 s.
- [ ] **Step 4:** ACME: start Pebble (`docker run ghcr.io/letsencrypt/pebble` with `httpPort: 18080`) and run `PEBBLE_DIRECTORY=… cargo test --test acme_pebble -- --ignored`. Expected: PASS.
- [ ] **Step 5:** Build the image for amd64 and arm64 (`docker buildx build --platform linux/amd64,linux/arm64 -f rs/Dockerfile .`); record in the README binary size, compressed image size and idle RSS with the proxy enabled, next to the phase 1 numbers. The controller walks the panel in a browser (proxy hosts with locations, redirects, streams, access lists, DNS providers, custom certificates, certificate status, header status line).
- [ ] **Step 6:** `cargo test` and clippy green. Update the README (scope, variables, known differences from Decisions and any found in Task 6) and the roadmap: phase 7 merged into phase 2; "Carried from phase 2": sites, apps and previews in the snapshot, `check_domains`, `/certificates` and access-list usage (phases 3–4); the static table (phase 3); Docker reachability, `/docker/containers`, stream `published`, `docker_available` (phase 4); traffic metrics and certificate-error notifications (phase 5); remote route pushes and the agent's proxy (phase 6); the panel still says "Traefik" in the header (frontend wording).
- [ ] **Step 7:** Commit `Rust port: phase 2 parity check`.
