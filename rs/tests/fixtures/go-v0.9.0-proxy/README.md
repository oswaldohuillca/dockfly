# go-v0.9.0-proxy fixture

`go-v0.9.0/` after the Go server (current tree, Traefik off) created the routes below through its
API, then stopped with SIGTERM. Regenerate with `rs/tests/fixtures/make-go-proxy-fixture.sh`.
Same admin, token and keys as `go-v0.9.0/`. Test-only values.

Files: `dockfly.db`, `secret.key`, `encryption.key`, `traefik/acme.json` (a copy of
`../certs/traefik-acme.json`: Traefik v3.7 format, RSA account, `imported.test` under
`letsencrypt`, `*.imported.test` + `imported.test` under `dns-cloudflare`).

Created, in order:

- Access list 1 `team`: user `ana` / `secret1`, IP `10.0.0.0/8`.
- Proxy host 1 `app.example.com` -> http `10.0.0.1:3000`, SSL + force + HSTS, list 1, locations
  `/api/v2` (https `v2.internal:443`, strip, public), `/admin` (host `host.docker.internal:9000`, list 1),
  `/api` (docker `api:3001`, inherit).
- Proxy host 2 `plain.example.com` -> https `10.0.0.5:8443`, `skip_tls_verify`, `preserve_host: false`.
- Proxy host 3 `off.example.com` -> `10.0.0.2:80`, disabled.
- DNS provider `cloudflare`, zone `zone.example` (token `fixture-token`).
- Proxy host 4 `*.zone.example` -> `10.0.0.6:8080`, SSL (DNS-01).
- Custom certificate `own` (`../certs/own.crt` / `own.key`, `own.com` + `*.own.com`).
- Proxy host 5 `api.own.com` -> `10.0.0.7:9000`, SSL (custom certificate).
- Redirect 1 `old.example` -> `https://new.example`, permanent, preserve path, SSL.
- Redirect 2 `temp.example` -> `https://new.example/landing`, 302, no path.
- Stream 1 tcp `15432` -> `db:5432`; stream 2 udp `15353` -> `10.0.0.53:53`.
