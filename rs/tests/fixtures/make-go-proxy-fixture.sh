#!/usr/bin/env bash
# Builds rs/tests/fixtures/go-v0.9.0-proxy/: the go-v0.9.0 data directory after
# the Go server was asked to create proxy hosts, access lists, redirects,
# streams, a DNS provider and a custom certificate through its API.
# Needs go, curl and python3. Run from anywhere.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
work=/tmp/dockfly-go-proxy-fixture
out="$here/go-v0.9.0-proxy"
addr=127.0.0.1:18081
token=dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af

rm -rf "$work"
cp -r "$here/go-v0.9.0" "$work"
mkdir -p "$work/traefik"
cp "$here/certs/traefik-acme.json" "$work/traefik/acme.json"
chmod 600 "$work/traefik/acme.json"

(cd "$repo" && go build -o "$work/dockfly" ./cmd/dockfly)

DOCKFLY_DATA_DIR="$work" DOCKFLY_TRAEFIK=off DOCKFLY_LISTEN="$addr" DOCKFLY_DOCKER_SOCKET=/nonexistent \
  DOCKFLY_STATIC_ADDR=127.0.0.1:18099 "$work/dockfly" >"$work/server.log" 2>&1 &
pid=$!
trap 'kill -TERM "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; rm -rf "$work"' EXIT

for _ in $(seq 100); do
  curl -fs -H "Authorization: Bearer $token" "http://$addr/api/access-lists" >/dev/null && break
  sleep 0.1
done

# post METHOD PATH JSON: fails the script unless the API answers 2xx.
call() {
  local code
  code=$(curl -s -o "$work/response.json" -w '%{http_code}' -X "$1" -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' -d "$3" "http://$addr/api$2")
  if [[ $code != 2* ]]; then echo "$1 $2 -> $code: $(cat "$work/response.json")" >&2; exit 1; fi
}

call POST /access-lists '{"name":"team","users":[{"username":"ana","password":"secret1"}],"allow_ips":["10.0.0.0/8"]}'

call POST /proxy-hosts '{"domains":["app.example.com"],"target_type":"external","forward_scheme":"http","forward_host":"10.0.0.1","forward_port":3000,
  "ssl":true,"force_https":true,"hsts":true,"access_list_id":1,"locations":[
  {"path":"/api/","target_type":"docker","forward_scheme":"http","forward_host":"api","forward_port":3001},
  {"path":"/api/v2","target_type":"external","forward_scheme":"https","forward_host":"v2.internal","forward_port":443,"strip_prefix":true,"access":"public"},
  {"path":"/admin","target_type":"host","forward_host":"host.docker.internal","forward_port":9000,"access":"list","access_list_id":1}]}'
call POST /proxy-hosts '{"domains":["plain.example.com"],"target_type":"external","forward_scheme":"https","forward_host":"10.0.0.5","forward_port":8443,
  "skip_tls_verify":true,"preserve_host":false}'
call POST /proxy-hosts '{"domains":["off.example.com"],"target_type":"external","forward_scheme":"http","forward_host":"10.0.0.2","forward_port":80,"enabled":false}'

call PUT /dns-providers '{"provider":"cloudflare","zones":["zone.example"],"env":{"CLOUDFLARE_DNS_API_TOKEN":"fixture-token"}}'
call POST /proxy-hosts '{"domains":["*.zone.example"],"target_type":"external","forward_scheme":"http","forward_host":"10.0.0.6","forward_port":8080,"ssl":true}'

cert_body="$(python3 -I -c 'import json,sys; print(json.dumps({"name":"own","cert":open(sys.argv[1]).read(),"key":open(sys.argv[2]).read()}))' \
  "$here/certs/own.crt" "$here/certs/own.key")"
call POST /custom-certificates "$cert_body"
call POST /proxy-hosts '{"domains":["api.own.com"],"target_type":"external","forward_scheme":"http","forward_host":"10.0.0.7","forward_port":9000,"ssl":true}'

call POST /redirects '{"domains":["old.example"],"target":"https://new.example","permanent":true,"preserve_path":true,"ssl":true}'
call POST /redirects '{"domains":["temp.example"],"target":"https://new.example/landing","permanent":false,"preserve_path":false}'

call POST /streams '{"protocol":"tcp","listen_port":15432,"forward_host":"db","forward_port":5432}'
call POST /streams '{"protocol":"udp","listen_port":15353,"forward_host":"10.0.0.53","forward_port":53}'

# SIGTERM checkpoints the SQLite WAL, so dockfly.db alone is complete.
kill -TERM "$pid"
wait "$pid" || true

rm -rf "$out"
mkdir -p "$out/traefik"
cp "$work/dockfly.db" "$work/encryption.key" "$work/secret.key" "$out/"
cp "$work/traefik/acme.json" "$out/traefik/acme.json"
trap 'rm -rf "$work"' EXIT
echo "wrote $out"
