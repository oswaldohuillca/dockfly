# Dockfly (Rust port)

Phases 1 to 6 of the Rust port. The binary reads the same data directory as the Go server.

- **Phase 1:** setup, login + 2FA, logout, sessions, users, invites, password change, API tokens
  and the embedded panel.
- **Phase 2:** proxy hosts (with locations), redirects, streams (TCP and UDP), access lists,
  DNS providers, custom certificates and certificate status. These are served by an in-process
  [Pingora](https://github.com/cloudflare/pingora) proxy with rustls, and ACME (HTTP-01 and
  DNS-01) runs through instant-acme. There is no Traefik. Go's generated Traefik config is the
  behavioral spec (`tests/fixtures/proxy-spec/`). Certificates Traefik issued stay in
  `<data>/traefik/acme.json` and are served from there.
- **Phase 3:** static sites (folder and `.zip` uploads, rollback, `_redirects`/`_headers`, SPA
  fallback), previews, git accounts (token, GitHub App, GitLab OAuth), repository links, push
  webhooks, deploy hooks, the build queue and build logs. Sites are served by a separate loopback
  HTTP server (`DOCKFLY_STATIC_ADDR`) that the proxy forwards their domains to, as in Go.
- **Phase 4:** apps on Docker (image, git and compose apps), container builds, the egress proxy for
  builds (`dockfly egress`), the console, jobs, resource usage, database backups and a filtering
  Docker proxy for compose helpers. Docker is reached through bollard.
- **Phase 5:** full backup and restore (`GET /backup`, `POST /backup/restore`, the `dockfly backup`
  and `dockfly restore` subcommands; optional password), S3-compatible storage for database
  backups (`/backup-storage`), notification channels (webhook, Discord, Slack, Telegram, email) with
  their events and monitors (certificate expiry, stopped containers, disk, memory and CPU), and the
  traffic charts, fed by counters inside the proxy.
- **Phase 6:** remote servers (the panel's tunnel hub, the `dockfly agent` subcommand with its own
  small proxy, route pushes, remote monitors), self-update from the panel, the CLI (`deploy`,
  `healthcheck`, `reset-2fa`) and the MCP endpoint for AI agents.

## Commands

| Command | |
|---|---|
| `dockfly` | The server (panel, proxy, API) |
| `dockfly agent --join URL --token dfa_…` | Agent for a remote server. Also `DOCKFLY_PANEL_URL`, `DOCKFLY_AGENT_TOKEN`, `DOCKFLY_AGENT_INSECURE=1` (`--insecure`). The full command is in the panel: Servers, Add server |
| `dockfly deploy <dir> --site <name> [--url URL] [--token TOKEN]` | Publishes a directory as a new deployment of a site. `DOCKFLY_URL` and `DOCKFLY_TOKEN` are read when the flags are missing (create a token in My account, API tokens) |
| `dockfly healthcheck` | Asks `DOCKFLY_LISTEN` for its health; exit 0 when healthy. The image's `HEALTHCHECK` runs it |
| `dockfly reset-2fa <email>` | Turns off two-factor for a user; reads `DOCKFLY_DATA_DIR` and `DOCKFLY_DATABASE_URL` |
| `dockfly self-update <container> <image>` | The helper that the panel's update runs (backup, pull, recreate, health check, rollback). Not for hand use |
| `dockfly backup`, `dockfly restore` | See below |
| `dockfly egress` | The build egress proxy's container command |
| `dockfly version` (`--version`, `-V`), `dockfly help` (`--help`, `-h`) | Print the version or the usage. Any other unknown command exits 2 |

The panel also frees disk on its own Docker, 5 minutes after it starts and then daily: build cache
unused for 7 days and dangling images.

`DOCKFLY_LOG_LEVEL` (`debug`, `info`, `warn`, `error`; default `info`) sets the log level of the server and of
the agent.

The agent reads `DOCKFLY_DATA_DIR` (`/data`), `DOCKFLY_DOCKER_SOCKET`, `DOCKFLY_NETWORK` (`dockfly`),
`DOCKFLY_HTTP_ADDR` (`:80`), `DOCKFLY_HTTPS_ADDR` (`:443`) and `DOCKFLY_ACME_EMAIL`;
`DOCKFLY_TRAEFIK=off` turns its proxy off.

## Backup and restore from the command line

    dockfly backup [file]     # writes a .tar.gz of the data directory (standard output by default)
    dockfly restore <file>    # stages the backup; it is applied at the next start

Both run before the server starts and read `DOCKFLY_DATA_DIR`; `dockfly backup` also reads
`DOCKFLY_DATABASE_URL` and refuses a URL that is not SQLite. The CLI has no password option: only
the panel download takes `X-Backup-Password` (and the restore form a password field), which makes the
backup an encrypted `.tar.gz.enc` (`DFLYENC1`, the format Go writes).

`dockfly restore` stages the archive, prints that it will be applied the next time Dockfly starts,
and exits 0; the backup is applied on the next manual start, as in Go. Only a restore through the
panel exits the running process with code **75**, so that the supervisor (Docker's `unless-stopped`
or `on-failure` policy) starts it again. The pending restore is applied at that start, before the
database opens, and the replaced data is kept in `<data>/before-restore-<date>`.

## Build and run

The crate embeds `../web/dist` and `migrations/`, so build the panel first.

    (cd web && npm ci && npm run build)
    cd rs && cargo build --release
    DOCKFLY_DATA_DIR=/path/to/data DOCKFLY_LISTEN=127.0.0.1:81 target/release/dockfly

The build needs `cmake` (zlib-ng, through Pingora) and a C toolchain. Without them, use
`rs/dev.sh`, e.g. `./dev.sh cargo build --release`.

Image (build from the repo root):

    docker build --build-arg VERSION=dev -t dockfly .
    docker run -v dockfly-data:/data -p 80:80 -p 443:443 -p 81:81 dockfly

## Environment

| Variable | Default | |
|---|---|---|
| `DOCKFLY_DATA_DIR` | `/data` | Database, keys, `traefik/acme.json`, `acme-account.json` |
| `DOCKFLY_DATABASE_URL` | `<data>/dockfly.db` | SQLite path only |
| `DOCKFLY_LISTEN` | `:81` | Panel and API |
| `DOCKFLY_HTTP_ADDR` | `:80` | Proxy, plain HTTP (and HTTP-01 challenges) |
| `DOCKFLY_HTTPS_ADDR` | `:443` | Proxy, TLS |
| `DOCKFLY_ACME_EMAIL` | empty | Let's Encrypt account email |
| `DOCKFLY_ACME_STAGING` | unset | `true` uses Let's Encrypt staging |
| `DOCKFLY_STATIC_ADDR` | `127.0.0.1:8099` | Static site server. Keep it on loopback: requests to this port skip the sites' access lists, which the proxy applies. Failing to bind it stops startup, also with the proxy off |
| `DOCKFLY_MAX_UPLOAD_MB` | `512` | Largest site upload |
| `DOCKFLY_BUILD_TIMEOUT_MIN` | `15` | How long a build may run (fractions allowed, e.g. `0.5`) |
| `DOCKFLY_BUILD_CONCURRENCY` | `1` | Builds that run at once |
| `DOCKFLY_DOCKER_SOCKET` | `/var/run/docker.sock` | Docker socket Dockfly uses |
| `DOCKFLY_HOST_DOCKER_SOCKET` | `/var/run/docker.sock` | The socket's path on the host, for the fallback that mounts it into compose helpers |
| `DOCKFLY_NETWORK` | `dockfly` | Docker network app containers join |
| `DOCKFLY_BUILD_MEMORY_MB` | `2048` | Memory limit of a build container |
| `DOCKFLY_BUILD_CPUS` | `2` | CPU limit of a build container |
| `DOCKFLY_BUILD_EGRESS` | filtered | `open` = builds reach the network without the egress proxy |
| `DOCKFLY_COMPOSE_PROXY` | on | `0` = compose helpers get the host's Docker socket (as Go, with a warning) instead of the filtering proxy |
| `DOCKFLY_PROXY` | `on` | `off` = development: no listeners, no ACME. `DOCKFLY_TRAEFIK=off` is accepted as an alias |
| `DOCKFLY_TRUSTED_PROXIES` | empty | IPs/CIDRs whose `X-Forwarded-*` headers are trusted |

An empty value counts as unset. `DOCKFLY_TRAEFIK_BIN` and `DOCKFLY_TRAEFIK_LOG_LEVEL` are ignored
with one warning.

## Sites and builds without Docker

Phase 3 ports the builder's Docker-free half; container builds come in phase 4. Pushes, deploy hooks
and manual builds go through the queue as in Go. A site with no install and no build command is
published straight from the repository's tarball (downloaded through the provider's API; there is no
`git` process). Any other build ends `failed` with `Docker is unavailable: mount
/var/run/docker.sock to be able to run builds`, which is what Go answers without a Docker socket.
`DELETE /api/sites/{id}/cache` answers 204. Build logs live in `<data>/builds/<id>.log` (5 MiB at
most, deleted after 30 days).

## Apps and builds with Docker

Apps run as containers on Dockfly's Docker network, deployed from an image, a git repository (built
in a container with the egress proxy in front) or a Compose project. Compose helpers talk to a
filtering Docker proxy, not to the host's socket, unless `DOCKFLY_COMPOSE_PROXY=0` or Dockfly runs
outside Docker. `dockfly egress` is the subcommand the egress container runs (it starts on
`scratch`). The free-disk check looks at `/data` only, as in Go.

## Test

    cd rs && cargo test && cargo clippy --all-targets -- -D warnings

`tests/proxy_behavior.rs` replays the requests recorded against Traefik v3.7 running Go's config.
Tests that use the machine's real Docker are skipped unless `DOCKFLY_DOCKER_TESTS=1`, and they
share container and network names, so run them one at a time (`DOCKFLY_DOCKER_TESTS=1 cargo test
-- --test-threads=1`, with `/var/run/docker.sock` mounted when inside the dev container).
`tests/acme_pebble.rs` is ignored by default and needs a running Pebble
(`PEBBLE_DIRECTORY=… cargo test --test acme_pebble -- --ignored`).

## Known differences from Go v0.9.0 + Traefik v3.7

Phase 1's differences still apply (see the roadmap). Phase 6 (written and never run):

- **Route pushes** to remote servers are JSON `PUT /routes`, not Traefik YAML on `PUT /dynamic`: the
  Rust agent has no Traefik. Mixed fleets work only during the cutover:
  - A Go agent on a Rust panel connects and runs Docker, stats, probes and deploys, but answers 404 to
    route pushes. The panel logs one warning per connection and the server keeps its last Traefik
    config. Upgrade the panel first, then each agent (`docker pull` and recreate, same command).
  - A Rust agent on a Go panel connects and runs Docker, but answers 501 to `PUT /dynamic`
    (`this agent takes routes as JSON: update the panel`), so its routes don't change.
- **Agents issue certificates by HTTP-01 only.** A `dns-*` route on a remote server falls back (Go's
  agent issued none for them either); wildcards are unsupported there.
- **Agents** ignore `DOCKFLY_TRAEFIK_BIN` and `DOCKFLY_TRAEFIK_LOG_LEVEL` with a warning. `GET /info`
  keeps the `traefik_running` key. The agent needs the Docker socket to start (Go's did not check).
- **The agent refuses more route pushes than Go:** duplicate route names, an unknown resolver, an
  unknown middleware, a non-http(s) URL and a bad domain answer 400. A push counts as done on any 2xx
  (Go: 204). A response from the agent over 1 MiB is an error (Go truncated it).
- **Compose** apps stay on the main server, as in Go.
- **Self-update** keeps Go's helper contract (`dockfly-updater`, labels, command), so Go and Rust
  images can replace each other, assuming the Rust image is published as
  `oswaldohuillca/dockfly:latest`. There is no `update_unavailable` 404 on `/system/update` (the updater
  always exists), its POST has its own limit of 10 a minute, backup errors read `backup: …`, and the
  helper starts the old container again if `stop` fails.
- **Dockerfile build arg:** `VERSION`, as in Go's Dockerfile; it feeds `DOCKFLY_VERSION` at build time,
  so CI and the Makefile work unchanged.
- **MCP** is hand-written (no SDK): it answers the protocol versions it knows, takes bodies up to
  1 MiB, and its tool schemas are written by hand. Bad arguments are JSON-RPC `-32602` errors. After
  too many bad tokens it answers `Retry-After: 900` (Go: 60; the lockout here lasts 15 minutes). The
  gate does not record a token's last use and does not check the client's `Accept` or `Content-Type`.
- **Agent tokens and the CLI** work as in Go (`dfa_…` tokens shown once, only their SHA-256 stored).
  The CLI turns CR/LF in multipart file names into `_`.

Proxy:

- **Compression:**
  - Pingora compresses only an allow-list of content types (`text/*`, `application/*`,
    `font/*`, a few `image/*`, `binary/octet-stream`; nothing with "zip" in it or no
    Content-Type). Traefik compresses everything outside its exclude list.
  - q-values in `Accept-Encoding` are ignored: the first listed algorithm wins.
  - `Vary: Accept-Encoding` is added.
  - A chunked body under 1 KiB is compressed. Traefik's 1024-byte minimum is applied only
    when `Content-Length` is present.
  - `text/event-stream` is never compressed, so events aren't held back. Traefik compresses it and
    flushes after each event.
- `X-Forwarded-Server` is not sent.
- A `%2F` in the path is kept where Go would rebuild the path from its decoded form.
- A `#` in the query is dropped from what is forwarded. Go keeps it in `RawQuery`.
  A `#` in the path still gets 400, as in Traefik.
- A request line that is not UTF-8 gets 400.
- `OPTIONS *` is forwarded.
- A redirect whose target equals the request URL still redirects. Traefik passes it on.
- An upstream's addresses are tried one after the other, sharing the 30 s connect timeout (DNS and
  TLS included). Go races IPv6 and IPv4, so a first address that never answers costs more time here.
- Client connections: headers must arrive within 180 s of connecting or of the previous response
  (Traefik allows 180 s idle plus 60 s of reading). An HTTP/1 request body may pause for 60 s; over
  HTTP/2 an open request body has no read limit. Traefik gives the whole request 60 s. There is no
  limit on connections per client IP, as in Traefik.
- Basic-auth password checks share one queue, one check per CPU at a time. Many wrong attempts on one
  host slow down logins on every protected host.
- The HTTP-01 challenge lookup is by token only. Traefik's is by token and domain.

Kept like Traefik or Go:

- An unknown ACME token gets 404, like Traefik.
- The IP allow list checks the TCP peer, like Traefik. Go sets no `ipStrategy`, so
  `X-Forwarded-For` is not read even from trusted proxies.
- No HSTS on the proxy's own 401/403, like Traefik.
- A connect timeout answers 504, any other connect failure 502. A request is sent again only when a
  reused connection turns out closed, and only GET, HEAD, OPTIONS or TRACE without a body.

ACME:

- A failed set waits 1 h, doubling up to 24 h. Saving its proxy host or redirect tries it at once, at
  most every 15 minutes; a save before that is honoured when the 15 minutes are over.
- HTTP-01 certificates are not ordered while the proxy isn't running (e.g. port 80 is taken), and
  nothing is ordered while `acme.json` can't be written.

Phase 3 (sites, git, builds; each one checked against the code):

- **Git providers:**
  - Credentials (the `Authorization` header and GitLab's `PRIVATE-TOKEN`) survive a redirect only to
    the same origin, or from http on port 80 to https on port 443 of the same host. Go compares host
    names only, so it also keeps them on other port changes, on https to http, on subdomains, and it
    keeps `PRIVATE-TOKEN` even on another host. A 307/308 with a body is refused where the
    credentials would be dropped (Go re-sends it).
  - A JSON error from a provider says only "invalid JSON": the parser's text could quote a token.
  - An installation token answer without a valid `expires_at` is an error (Go keeps a zero time).
- **OAuth and GitHub App:**
  - `panel_url` is reduced to the browser's origin (lowercase host, no default port, punycode);
    Go keeps the text.
  - A database error while loading an app (`install-url`, `authorize`) answers 500; Go answers 404
    for any error. The 302 to the installation page has no body (Go adds a short HTML link).
  - The public `GET /api/git/github/setup` has a rate limit per IP; Go has none.
- **Webhooks:**
  - A site webhook (`/hooks/{provider}/{id}`, also `/apps/{id}`) with a non-numeric ID answers 401
    `webhook_bad_signature`, like any other webhook that can't be verified. Go answers 400 `invalid_id`.
  - A database error while looking up the GitHub App answers 500 (Go 404), and while listing an
    uninstalled app's accounts 500 (Go 200). An error while deleting a preview from a push answers
    500 `internal_error` (Go 503 with the error text).
  - The request log prints `/api/hooks/deploy/***`: Go logs the deploy hook's token.
- **Uploads and archives:**
  - Refused: a `.zip` with repeated names (even folders or `__MACOSX` files, which Go ignores), a zip
    whose index is over the bound, sparse tar files (GNU and PAX; Go expands the PAX ones). A regular
    tar entry whose name ends in `/` is skipped.
  - The headers of a multipart part (with the boundary before them) may take 1 MiB; Go allows 10 MB.
    A long text before the first boundary is refused.
- **Sites and builds:**
  - The active deployment is never deleted, even when it is activated at the same moment, and a
    deployment that a cleanup just deleted is never activated (Go has both races): the pointer moves
    only if the deployment still exists, in the same statement.
  - A database error while publishing a build fails the publication; it never falls through to
    activating a preview deployment as production (Go does).
  - Deleting a preview with a deployment that was activated as production keeps that one and
    deletes the rest with their files (Go fails halfway). Deleting a preview's newest deployment
    applies the configuration, so the preview is served from the one before it (Go leaves it on 503).
  - An API request whose client leaves still runs to its end. Go cancels the request's context,
    which stops its database and apply calls halfway.
  - A new build supersedes only the older queued builds of the same site and preview (Go also
    cancels newer ones), and with a full queue the build that was already waiting is kept.
  - Starting a build and saving its result are retried 5 times, 1 s apart. A build that still can't
    start fails with `could not start the build: …`.
  - A cancel that arrives as a worker picks up the build still stops it (in Go the row says
    canceled and the build publishes). A panic in a build marks it failed and the queue goes on
    (Go's process ends).
  - `PUT /api/settings` validates everything before saving anything. Go saves the preview domain
    (and applies it) before refusing a bad access list or public URL.
- **Static server** (120 of the 122 recorded cases of `tests/fixtures/pages-spec` match exactly):
  - A request for several ranges gets the whole file with 200 (Go: `multipart/byteranges`).
  - `site.webmanifest` is `application/manifest+json`; Go sniffs `text/plain`.
  - A suffix range on an empty file answers 200 with no `Content-Range`. Go sends the invalid
    `bytes 0--1/0`.
  - A `_redirects` rule whose target is a path on the site stays on the site after the splat is
    substituted: `/r/* /:splat` with `/r/%5Cevil.com` no longer redirects to `/\evil.com`, which
    browsers read as another host. Go has this open redirect.
  - Symlinks inside a deployment folder are not followed (Dockfly never writes them).
  - `Content-Length` is still sent when `_headers` sets `Content-Encoding`; a `Location` that is not
    a valid header value becomes `/`; patterns can match non-ASCII literals; patterns the regex crate
    refuses are skipped; file names that are not UTF-8 can't be requested.

Kept as in Go: a deploy hook token is
looked up by equality in SQLite; `json_only` covers the webhooks, so a form posted to a deploy hook
gets 415; a cancel or timeout during publishing leaves the site live while the build shows as
canceled or failed; the OAuth result page's inline script is blocked by the panel's CSP (the popup
neither closes itself nor notifies the panel; open question in the roadmap).

Phase 5 (backups, S3, notifications, traffic; written and never run):

- **Traffic:**
  - The charts come from counters inside the proxy, not from Traefik's Prometheus entrypoint
    (there is no metrics endpoint). A request for which no response was written counts in no status
    class.
- **S3:**
  - Redirects are not followed (a 3xx is an error); Go followed them.
  - reqwest follows `HTTP_PROXY`/`HTTPS_PROXY`, as Go does. Behind a proxy the filter that refuses
    link-local addresses (cloud metadata) does not apply.
  - Error texts that don't come from Dockfly (the network, TLS, S3's XML) differ from Go's.
  - `GET /backup-storage` can be read by a viewer, as in Go. The secret key is masked, but the
    endpoint, bucket and access key ID are visible.
- **Backups:**
  - The backup includes `acme-account.json` (Go's does not have it).
  - A wrong encryption password on restore answers `wrong password or damaged backup`; Go says
    `not a .tar.gz`.
  - `/setup`, `/auth/login`, invite accept and `/backup/restore` share one counter of 10 attempts a
    minute per IP. `POST /backup/restore` needs
    the admin password, or the setup code on a fresh install.
- **Notifications:**
  - The certificate-expiry message says Dockfly should have renewed the certificate (Go names
    Traefik).
  - Webhook JSON bodies do not escape `<`, `>` and `&` as Go's encoder does. Receivers parse JSON,
    and the signature covers the bytes sent.
  - The SMTP client is hand-written (TLS: `none`, `starttls`, `tls`). It refuses a server that sends
    data before the STARTTLS handshake, and it checks every address for CR/LF before `MAIL`.
  - Errors in a channel's config come from serde and read differently from Go's decoder.
  - Webhook URLs are not restricted, as in Go (only admins edit channels).

Phase 4 (apps, Docker; written and never run):

- **Docker errors and logs:**
  - Error texts that don't come from Dockfly come from bollard, not Go's Docker client.
  - Container logs keep UTF-8 characters whole across chunks.
  - Docker bodies on the short handle have no overall time limit (Go bounds the whole request), and a
    request timeout shows bollard's own text.
- **Docker proxy** (compose helpers). It refuses more than Go v0.9.0, each a closed escape:
  - Names with `/` (links, container and network names).
  - Volume driver options that bind a host path.
  - `/var/spool/cron` and other paths added to the sensitive list of binds.
  - Top-level `HostConfig` keys that Docker 20.10 reads outside `HostConfig`.
  - Containers, volumes and networks pinned to IDs, and 404s answered by the proxy itself, so a
    request never races the inspect.
  - `docker:cli`, the default site build image (`oven/bun:1`) and `dockfly/*` images protected
    (build `t=`, pull, import, tag, delete by name).
  - `/images/load` refused.
  - Form bodies and non-ASCII `Content-Type` values refused.
  - `/session`, `/grpc` and `/build?version=2` refused.
  - `label=type:` and inline seccomp profiles refused.
  - `no-new-privileges=false` refused.
  - JSON keys compared case-insensitively; duplicate or non-ASCII keys refused (Docker and Go match
    loosely). An exotic Compose file Go accepted may get 403.
  - Deleting an image by ID, short ID or digest is refused when Docker reports one of those tags for
    it, and answered 404 by the proxy when Docker doesn't know it.
  - The egress proxy runs Dockfly's own image by ID, and `docker:cli` and the default build image
    (`oven/bun:1`) can't be retagged by a compose project. Every site build pulls its image first; when
    the pull fails, a local copy is used with a warning in the log, so a site whose own build image a
    compose project retagged (`node:20`, say) can run that copy if the pull fails. Go pulls only when
    the image is missing.
  - A compose project can still tag other public image names (`redis:7`, say) on the host. Image
    apps pull before each deploy, but another compose project that uses the tag without pulling
    runs the retagged image.
- **Compose builds** use the classic builder (`DOCKER_BUILDKIT=0`), because BuildKit needs `/session`
  and `/grpc` and grants `network.host` by default. A Dockerfile with BuildKit-only syntax (`RUN
  --mount`, heredocs) fails in a compose app. This is the current behaviour; the decision is pending
  (roadmap).
- **Shutdown:** running deployments and backups are cancelled and recorded as failed. Go stops them
  halfway.
- An app deleted between loading it and queueing its deploy answers 404 `app_not_found`; Go answers 503.
- A build that ends just as its time limit fires may be reported as over time (Go's deadline has
  the same window).
- An unknown restart policy is refused before the request, with Docker's text written from memory.
- The DB backup policy body (`PUT /apps/{id}/backups/policy`) refuses unknown fields, as Go
  does, but its field names are case-sensitive: Go's decoder matches them case-insensitively.
- **Egress hardening, as in Go:** the proxy still reaches the host's public IP and any CONNECT port;
  all builds share one network (`dockfly-build`); the cache helper runs on the default bridge.

Shutdown lets open traffic finish for up to 8 s, within Docker's 10 s stop timeout.

API:

- A `null` list field in the API means empty, like Go.
- A redirect target with control characters is rejected, like Go.
- `PUT /streams/{id}` decodes the body before the 404: an invalid body on an unknown id answers
  `invalid_json` where Go answers `stream_not_found`.
- `traefik_restarted` is always `false`, and `/api/status` keeps the `traefik` key for the panel.
  It describes the in-process proxy.

Not carried from Go's Traefik setup:

- The Prometheus entrypoint used by the traffic charts (the proxy counts requests itself).
- Traefik's log rewriting and log level.
- DNS-01 for providers outside Go's 9-entry catalog. They are still saved, but issuance fails
  with a message in the certificate status.
- Traefik's RSA ACME account. instant-acme creates a new ECDSA account; existing certificates
  are kept.
- Traefik's default certificate.

## Measurements (amd64)

Phase 4's, phase 5's and phase 6's columns (the panel's and the agent's idle RSS, and the agent's RSS proxying a 1 GiB download, are new) (binary glibc and musl, image, idle RSS with Docker present) are
measured in the final verification, not here yet.

| | Rust phase 3 | Rust phase 2 | Rust phase 1 | Go `ghcr.io/oswaldohuillca/dockfly:latest` |
|---|---|---|---|---|
| Binary, release glibc (`dev.sh`) | pending | 13.3 MB | 4.7 MB | n/a |
| Binary, static musl (in the image) | pending | 13.5 MB | n/a | n/a |
| Image, uncompressed | pending | 20.2 MB | 7.5 MB | 264 MB |
| Image, `docker save \| gzip` | pending | 6.5 MB | 2.4 MB | 58.8 MB |
| Idle RSS (`docker stats`) | pending | 3.1 MiB (proxy listening on :80/:443) | 1.6 MiB | 123 MiB |

The Go image bundles Traefik and runs it, so phase 1 against Go was not like for like. Phase 2
serves the proxy too.

Phase 3's column, plus RSS after a 100 MiB zip upload and requests per second for one small file
through the proxy against Go, is measured in the final verification (see the roadmap).

Pending: the arm64 image build and the ACME end-to-end run against Pebble.
