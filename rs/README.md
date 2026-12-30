# Dockfly backend

The Rust server behind Dockfly.

- **Phase 1:** setup, login + 2FA, logout, sessions, users, invites, password change, API tokens
  and the embedded panel.
- **Phase 2:** proxy hosts (with locations), redirects, streams (TCP and UDP), access lists,
  DNS providers, custom certificates and certificate status. These are served by an in-process
  [Pingora](https://github.com/cloudflare/pingora) proxy with rustls, and ACME (HTTP-01 and
  DNS-01) runs through instant-acme. Certificates are stored in `<data>/traefik/acme.json` (the
  folder keeps its old name).
- **Phase 3:** static sites (folder and `.zip` uploads, rollback, `_redirects`/`_headers`, SPA
  fallback), previews, git accounts (token, GitHub App, GitLab OAuth), repository links, push
  webhooks, deploy hooks, the build queue and build logs. Sites are served by a separate loopback
  HTTP server (`DOCKFLY_STATIC_ADDR`) that the proxy forwards their domains to.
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
`DOCKFLY_PROXY=off` turns its proxy off.

## Backup and restore from the command line

    dockfly backup [file]     # writes a .tar.gz of the data directory (standard output by default)
    dockfly restore <file>    # stages the backup; it is applied at the next start

Both run before the server starts and read `DOCKFLY_DATA_DIR`; `dockfly backup` also reads
`DOCKFLY_DATABASE_URL` and refuses a URL that is not SQLite. The CLI has no password option: only
the panel download takes `X-Backup-Password` (and the restore form a password field), which makes the
backup an encrypted `.tar.gz.enc` (`DFLYENC1` format).

`dockfly restore` stages the archive, prints that it will be applied the next time Dockfly starts,
and exits 0; the backup is applied on the next manual start. Only a restore through the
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
| `DOCKFLY_COMPOSE_PROXY` | on | `0` = compose helpers get the host's Docker socket (with a warning) instead of the filtering proxy |
| `DOCKFLY_PROXY` | `on` | `off` = development: no listeners, no ACME |
| `DOCKFLY_TRUSTED_PROXIES` | empty | IPs/CIDRs whose `X-Forwarded-*` headers are trusted |

An empty value counts as unset.

## Sites and builds without Docker

Pushes, deploy hooks and manual builds go through the build queue. A site with no install and no build command is
published straight from the repository's tarball (downloaded through the provider's API; there is no
`git` process). Any other build ends `failed` with `Docker is unavailable: mount
/var/run/docker.sock to be able to run builds`.
`DELETE /api/sites/{id}/cache` answers 204. Build logs live in `<data>/builds/<id>.log` (5 MiB at
most, deleted after 30 days).

## Apps and builds with Docker

Apps run as containers on Dockfly's Docker network, deployed from an image, a git repository (built
in a container with the egress proxy in front) or a Compose project. Compose helpers talk to a
filtering Docker proxy, not to the host's socket, unless `DOCKFLY_COMPOSE_PROXY=0` or Dockfly runs
outside Docker. `dockfly egress` is the subcommand the egress container runs (it starts on
`scratch`). The free-disk check looks at `/data` only.

## Test

    cd rs && cargo test && cargo clippy --all-targets -- -D warnings

`tests/proxy_behavior.rs` replays recorded requests (`tests/fixtures/proxy-spec/`) against the proxy.
Tests that use the machine's real Docker are skipped unless `DOCKFLY_DOCKER_TESTS=1`, and they
share container and network names, so run them one at a time (`DOCKFLY_DOCKER_TESTS=1 cargo test
-- --test-threads=1`, with `/var/run/docker.sock` mounted when inside the dev container).
`tests/acme_pebble.rs` is ignored by default and needs a running Pebble
(`PEBBLE_DIRECTORY=… cargo test --test acme_pebble -- --ignored`).

## Behavior and limitations

Remote servers:

- Agents issue certificates by HTTP-01 only: a `dns-*` route on a remote server falls back, and
  wildcards are unsupported there.
- A route push with duplicate route names, an unknown resolver or middleware, a non-http(s) URL or
  a bad domain answers 400. A response from an agent over 1 MiB is an error.
- The agent needs the Docker socket to start.
- Compose apps can only be deployed on the main server.

Proxy:

- Compression applies to an allow-list of content types (`text/*`, `application/*`, `font/*`, a few
  `image/*`, `binary/octet-stream`; nothing with "zip" in it or no Content-Type), never to
  `text/event-stream`. q-values in `Accept-Encoding` are ignored (the first listed algorithm wins),
  `Vary: Accept-Encoding` is added, and the 1024-byte minimum applies only when `Content-Length` is
  present.
- `X-Forwarded-Server` is not sent. A `%2F` in the path is kept, a `#` in the query is dropped, a
  `#` in the path or a request line that is not UTF-8 gets 400, and `OPTIONS *` is forwarded.
- A redirect whose target equals the request URL still redirects.
- An upstream's addresses are tried one after the other, sharing the 30 s connect timeout (DNS and
  TLS included), so a first address that never answers costs time. A connect timeout answers 504,
  any other connect failure 502. A request is sent again only when a reused connection turns out
  closed, and only GET, HEAD, OPTIONS or TRACE without a body.
- Client connections: headers must arrive within 180 s of connecting or of the previous response.
  An HTTP/1 request body may pause for 60 s; over HTTP/2 an open request body has no read limit.
  There is no limit on connections per client IP.
- Basic-auth password checks share one queue, one check per CPU at a time, so many wrong attempts
  on one host slow down logins on every protected host.
- The IP allow list checks the TCP peer: `X-Forwarded-For` is not read, even from trusted proxies.
  There is no HSTS on the proxy's own 401/403.

Certificates:

- A failed set waits 1 h, doubling up to 24 h. Saving its proxy host or redirect tries it at once,
  at most every 15 minutes; a save before that is honoured when the 15 minutes are over.
- HTTP-01 certificates are not ordered while the proxy isn't running (e.g. port 80 is taken), and
  nothing is ordered while `acme.json` can't be written. The challenge lookup is by token only.
- DNS-01 works only for the providers in the built-in catalogue (9 entries). Others can be saved,
  but issuance fails with a message in the certificate status.
- There is no default certificate.

Git, sites and builds:

- Provider credentials survive a redirect only to the same origin, or from http on port 80 to https
  on port 443 of the same host; a 307/308 with a body is refused where they would be dropped.
- A webhook that can't be verified, including one with a non-numeric ID, answers 401
  `webhook_bad_signature`. The request log prints `/api/hooks/deploy/***`, not the token.
- Uploads refuse a `.zip` with repeated names or an oversized index, and sparse tar files. The
  headers of a multipart part may take 1 MiB.
- The active deployment is never deleted, and a deployment removed by a cleanup is never activated.
- An API request whose client leaves still runs to its end.
- A new build supersedes only the older queued builds of the same site and preview. Starting a
  build and saving its result are retried 5 times, 1 s apart.
- The static server answers a request for several ranges with the whole file, does not follow
  symlinks inside a deployment, and keeps `_redirects` targets on the site after substituting the
  splat. `_redirects`/`_headers` patterns the regex crate refuses are skipped, and file names that
  are not UTF-8 can't be requested.
- A deploy hook token is looked up by equality in SQLite. Webhooks only take JSON, so a form posted
  to a deploy hook gets 415. A cancel or timeout during publishing leaves the site live while the
  build shows as canceled or failed. The OAuth result page's inline script is blocked by the
  panel's CSP, so the popup neither closes itself nor notifies the panel.

Backups, S3, notifications and traffic:

- The traffic charts come from counters inside the proxy; there is no metrics endpoint. A request
  for which no response was written counts in no status class.
- S3 redirects are an error. `HTTP_PROXY`/`HTTPS_PROXY` are honoured, and behind such a proxy the
  filter that refuses link-local addresses (cloud metadata) does not apply.
- A viewer can read `GET /backup-storage`: the secret key is masked, but the endpoint, bucket and
  access key ID are visible.
- `/setup`, `/auth/login`, invite accept and `/backup/restore` share one counter of 10 attempts a
  minute per IP. `POST /backup/restore` needs the admin password, or the setup code on a fresh
  install.
- Webhook notification bodies don't escape `<`, `>` and `&`. The SMTP client is hand-written (TLS:
  `none`, `starttls`, `tls`). Webhook URLs are not restricted (only admins edit channels).

Apps and Docker:

- The filtering Docker proxy that compose helpers use refuses, among other escapes: names with `/`,
  volume driver options that bind a host path, sensitive bind paths, unknown `HostConfig` keys,
  `/images/load`, form bodies, `/session`, `/grpc`, `/build?version=2`, `label=type:` and inline
  seccomp profiles, `no-new-privileges=false`, duplicate or non-ASCII JSON keys, and retagging or
  deleting `docker:cli`, `oven/bun:1` and `dockfly/*`. An unusual Compose file may get 403.
- A compose project can still tag other public image names (`redis:7`, say) on the host. Image apps
  and site builds pull before using an image; a site build whose pull fails uses the local copy,
  with a warning in the log.
- Compose builds use the classic builder (`DOCKER_BUILDKIT=0`), so a Dockerfile with BuildKit-only
  syntax (`RUN --mount`, heredocs) fails in a compose app.
- The egress proxy still reaches the host's public IP and any CONNECT port; all builds share one
  network (`dockfly-build`); the cache helper runs on the default bridge.
- On shutdown running deployments and backups are cancelled and recorded as failed, and open
  traffic gets up to 8 s to finish, within Docker's 10 s stop timeout.

API and MCP:

- A `null` list field means empty. A redirect target with control characters is rejected.
- `PUT /streams/{id}` decodes the body before the 404: an invalid body on an unknown id answers
  `invalid_json`.
- MCP is hand-written (no SDK): bodies up to 1 MiB, tool schemas written by hand, bad arguments are
  JSON-RPC `-32602` errors, and too many bad tokens answer `Retry-After: 900`. The gate does not
  record a token's last use or check `Accept`/`Content-Type`.
