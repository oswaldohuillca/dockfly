# Dockfly (Rust port)

Phases 1 and 2 of the Rust port. The binary reads the same data directory as the Go server.
Routes of later phases answer with a JSON 404.

- **Phase 1:** setup, login + 2FA, logout, sessions, users, invites, password change, API tokens
  and the embedded panel.
- **Phase 2:** proxy hosts (with locations), redirects, streams (TCP and UDP), access lists,
  DNS providers, custom certificates and certificate status. These are served by an in-process
  [Pingora](https://github.com/cloudflare/pingora) proxy with rustls, and ACME (HTTP-01 and
  DNS-01) runs through instant-acme. There is no Traefik. Go's generated Traefik config is the
  behavioral spec (`tests/fixtures/proxy-spec/`). Certificates Traefik issued stay in
  `<data>/traefik/acme.json` and are served from there.

## Build and run

The crate embeds `../web/dist` and `../internal/store/migrations`, so build the panel first.

    (cd web && npm ci && npm run build)
    cd rs && cargo build --release
    DOCKFLY_DATA_DIR=/path/to/data DOCKFLY_LISTEN=127.0.0.1:81 target/release/dockfly

The build needs `cmake` (zlib-ng, through Pingora) and a C toolchain. Without them, use
`rs/dev.sh`, e.g. `./dev.sh cargo build --release`.

Image (build from the repo root):

    docker build -f rs/Dockerfile -t dockfly-rs .
    docker run -v dockfly-data:/data -p 80:80 -p 443:443 -p 81:81 dockfly-rs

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
| `DOCKFLY_STATIC_ADDR` | `127.0.0.1:8099` | Static site server (phase 3) |
| `DOCKFLY_PROXY` | `on` | `off` = development: no listeners, no ACME. `DOCKFLY_TRAEFIK=off` is accepted as an alias |
| `DOCKFLY_TRUSTED_PROXIES` | empty | IPs/CIDRs whose `X-Forwarded-*` headers are trusted |

An empty value counts as unset. `DOCKFLY_TRAEFIK_BIN` and `DOCKFLY_TRAEFIK_LOG_LEVEL` are ignored
with one warning.

## Test

    cd rs && cargo test && cargo clippy --all-targets -- -D warnings

`tests/proxy_behavior.rs` replays the requests recorded against Traefik v3.7 running Go's config.
`tests/acme_pebble.rs` is ignored by default and needs a running Pebble
(`PEBBLE_DIRECTORY=… cargo test --test acme_pebble -- --ignored`).

## Known differences from Go v0.9.0 + Traefik v3.7

Phase 1's differences still apply (see the roadmap). Proxy:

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

Shutdown lets open traffic finish for up to 8 s, within Docker's 10 s stop timeout.

API:

- A `null` list field in the API means empty, like Go.
- A redirect target with control characters is rejected, like Go.
- `PUT /streams/{id}` decodes the body before the 404: an invalid body on an unknown id answers
  `invalid_json` where Go answers `stream_not_found`.
- `traefik_restarted` is always `false`, and `/api/status` keeps the `traefik` key for the panel.
  It describes the in-process proxy.

Not carried from Go's Traefik setup:

- The Prometheus entrypoint used by the traffic charts. The charts stay empty until phase 5.
- Traefik's log rewriting and log level.
- DNS-01 for providers outside Go's 9-entry catalog. They are still saved, but issuance fails
  with a message in the certificate status.
- Traefik's RSA ACME account. instant-acme creates a new ECDSA account; existing certificates
  are kept.
- Traefik's default certificate.

## Measurements (amd64)

| | Rust phase 2 | Rust phase 1 | Go `ghcr.io/oswaldohuillca/dockfly:latest` |
|---|---|---|---|
| Binary, release glibc (`dev.sh`) | 13.3 MB | 4.7 MB | n/a |
| Binary, static musl (in the image) | 13.5 MB | n/a | n/a |
| Image, uncompressed | 20.2 MB | 7.5 MB | 264 MB |
| Image, `docker save \| gzip` | 6.5 MB | 2.4 MB | 58.8 MB |
| Idle RSS (`docker stats`) | 3.1 MiB (proxy listening on :80/:443) | 1.6 MiB | 123 MiB |

The Go image bundles Traefik and runs it, so phase 1 against Go was not like for like. Phase 2
serves the proxy too.

Pending: the arm64 image build and the ACME end-to-end run against Pebble.
