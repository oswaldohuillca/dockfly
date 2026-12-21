#!/usr/bin/env bash
# Builds rs/tests/fixtures/go-v0.9.0-sites/: the go-v0.9.0-proxy data directory after
# the Go server created static sites (folder and zip uploads, a rollback), git
# accounts (token, GitHub App, GitLab OAuth), a site linked to a repository with a
# production and a preview build, a deploy hook and the preview settings.
# GitHub and GitLab are played by fake-git-server.py on loopback; nothing leaves the host.
# Needs go, curl and python3. Run from anywhere.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
work=/tmp/dockfly-go-sites-fixture
out="$here/go-v0.9.0-sites"
addr=127.0.0.1:18082
static=127.0.0.1:18098
fake_port=18190
fake="http://127.0.0.1:$fake_port"
panel="http://$addr"
token=dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af
public_url=https://dockfly.example.com
main_sha=0123456789abcdef0123456789abcdef01234567
feature_sha=89abcdef0123456789abcdef0123456789abcdef

for port in 18082 18098 18190; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then echo "port $port is already in use; stop what listens there and rerun" >&2; exit 1; fi
done

rm -rf "$work"
cp -r "$here/go-v0.9.0-proxy" "$work"

(cd "$repo" && go build -o "$work/dockfly" ./cmd/dockfly)

python3 -I "$here/fake-git-server.py" "$fake_port" "$here/certs/rsa-pkcs1.key" >"$work/fake.log" 2>&1 &
fake_pid=$!
# DOCKFLY_DOCKER_SOCKET points nowhere: Go then has no Docker client, so `blog` (no
# install or build command) is published straight from the repository, as it would be
# without a mounted socket. Docker itself is never touched.
DOCKFLY_DATA_DIR="$work" DOCKFLY_TRAEFIK=off DOCKFLY_LISTEN="$addr" DOCKFLY_DOCKER_SOCKET=/nonexistent \
  DOCKFLY_STATIC_ADDR="$static" "$work/dockfly" >"$work/server.log" 2>&1 &
pid=$!
trap 'kill -TERM "$pid" "$fake_pid" 2>/dev/null || true; wait "$pid" "$fake_pid" 2>/dev/null || true; rm -rf "$work"' EXIT

for _ in $(seq 100); do
  curl -fs -H "Authorization: Bearer $token" "$panel/api/access-lists" >/dev/null && break
  sleep 0.1
done

# call METHOD PATH [JSON]: fails the script unless the API answers 2xx; the body lands in response.json.
call() {
  local code
  code=$(curl -s -o "$work/response.json" -w '%{http_code}' -X "$1" -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' ${3:+-d "$3"} "$panel/api$2")
  if [[ $code != 2* ]]; then echo "$1 $2 -> $code: $(cat "$work/response.json")" >&2; exit 1; fi
}
# get EXPR [FILE]: a Python expression over the parsed JSON `d`.
get() { python3 -I -c 'import json,sys; d=json.load(open(sys.argv[2])); print(eval(sys.argv[1]))' "$1" "${2:-$work/response.json}"; }
# upload SITE_ID CURL_FORM_ARGS...: one multipart deployment.
upload() {
  local id=$1 code; shift
  code=$(curl -s -o "$work/response.json" -w '%{http_code}' -X POST -H "Authorization: Bearer $token" \
    -H 'X-Dockfly-Upload: 1' "$@" "$panel/api/sites/$id/deployments")
  if [[ $code != 2* ]]; then echo "upload $id -> $code: $(cat "$work/response.json")" >&2; exit 1; fi
}
# callback URL: opens an unauthenticated callback; the answer goes to callback.headers and callback.html.
callback() {
  curl -s -D "$work/callback.headers" -o "$work/callback.html" "$1"
}
# wait_build ID: waits until the build succeeds.
wait_build() {
  for _ in $(seq 150); do
    curl -s -H "Authorization: Bearer $token" "$panel/api/builds/$1" >"$work/build.json"
    case "$(get 'd["status"]' "$work/build.json")" in
      success) return ;;
      failed|canceled) echo "build $1 ended badly: $(cat "$work/build.json")" >&2; exit 1 ;;
    esac
    sleep 0.2
  done
  echo "build $1 never finished" >&2; exit 1
}

# --- Settings first, so pushes get their own webhook and previews work ---
call PUT /settings "{\"public_url\":\"$public_url\",\"preview_domain\":\"previews.example.com\"}"

# --- Static sites ---
mkdir -p "$work/up1/css" "$work/up2" "$work/zip"
printf '<!doctype html><h1>docs v1</h1>\n' >"$work/up1/index.html"
printf 'body{color:navy}\n' >"$work/up1/css/site.css"
printf '<!doctype html><h1>docs v2</h1>\n' >"$work/up2/index.html"
printf '<!doctype html><h1>docs v2 about</h1>\n' >"$work/up2/about.html"
printf '<!doctype html><div id=app></div>\n' >"$work/zip/index.html"
printf '<!doctype html><h1>app 404</h1>\n' >"$work/zip/404.html"
printf '/old /new 301\n/api/* /index.html 200\n' >"$work/zip/_redirects"
printf '/*\n  X-Fixture: app\n  X-Frame-Options: DENY\n' >"$work/zip/_headers"
python3 -I - "$work/zip" "$work/app.zip" <<'PY'
import os, sys, zipfile
src, dst = sys.argv[1:]
with zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED) as z:
    for n in sorted(os.listdir(src)):
        z.write(os.path.join(src, n), n)
PY

call POST /sites '{"name":"docs","domains":["docs.example.com"]}'
docs_id=$(get 'd["id"]')
(cd "$work/up1" && upload "$docs_id" -F 'file:index.html=@index.html' -F 'file:css/site.css=@css/site.css')
docs_dep1=$(get 'd["id"]')
(cd "$work/up2" && upload "$docs_id" -F 'file:index.html=@index.html' -F 'file:about.html=@about.html')
docs_dep2=$(get 'd["id"]')
call POST "/sites/$docs_id/deployments/$docs_dep1/activate"

call POST /sites '{"name":"app","domains":["app2.example.com"],"spa":true,"access_list_id":1,"locations":[
  {"path":"/api","target_type":"external","forward_scheme":"http","forward_host":"10.0.0.8","forward_port":4000,"strip_prefix":true,"access":"public"}]}'
app_id=$(get 'd["id"]')
upload "$app_id" -F "archive=@$work/app.zip"
app_dep=$(get 'd["id"]')

call POST /sites '{"name":"empty","domains":["empty.example.com"]}'
empty_id=$(get 'd["id"]')

# --- Git accounts ---
call POST /git/connections "{\"provider\":\"github\",\"base_url\":\"$fake\",\"token\":\"fixture-gh-token\"}"
gh_conn=$(get 'd["id"]')

call POST /git/github/manifest "{\"panel_url\":\"$panel\",\"enterprise_url\":\"$fake\"}"
state=$(get 'dict(__import__("urllib.parse").parse.parse_qsl(__import__("urllib.parse").parse.urlparse(d["action"]).query))["state"]')
callback "$panel/api/git/github/manifest?state=$state&code=fixture-manifest-code"
state=$(python3 -I -c 'import sys,urllib.parse as u; l=[x for x in open(sys.argv[1]) if x.lower().startswith("location:")][0].split(None,1)[1].strip(); print(dict(u.parse_qsl(u.urlparse(l).query))["state"])' "$work/callback.headers")
callback "$panel/api/git/github/setup?state=$state&installation_id=777"
grep -q 'GitHub connected: fixture-org' "$work/callback.html"
call GET /git/connections
app_conn=$(get '[c["id"] for c in d if c["auth_type"]=="github_app"][0]')

call PUT /git/gitlab/apps "{\"web_url\":\"$fake\",\"client_id\":\"fixture-gl-client\",\"client_secret\":\"fixture-gl-secret\"}"
call POST /git/gitlab/authorize "{\"app_id\":$(get 'd["id"]'),\"panel_url\":\"$panel\"}"
state=$(get 'dict(__import__("urllib.parse").parse.parse_qsl(__import__("urllib.parse").parse.urlparse(d["url"]).query))["state"]')
callback "$panel/api/git/gitlab/callback?state=$state&code=fixture-gl-code"
grep -q 'GitLab connected: fixture-gl-user' "$work/callback.html"
call GET /git/connections
gl_conn=$(get '[c["id"] for c in d if c["auth_type"]=="gitlab_oauth"][0]')

# --- A site linked to the fake repository, with a production and a preview build ---
call POST /sites '{"name":"blog","domains":["blog.example.com"],"previews":true}'
blog_id=$(get 'd["id"]')
call PUT "/sites/$blog_id/git" "{\"connection_id\":$gh_conn,\"repo\":\"fixture-org/site\",\"branch\":\"main\",\"env\":{\"KEY\":\"value\"}}"
curl -s "$fake/__fixture/state" >"$work/fake-state.json"
hook_secret=$(get 'd["hooks"][0]["config"]["secret"]' "$work/fake-state.json")

# push BRANCH SHA MESSAGE: a signed GitHub push for blog; prints the build ID.
push() {
  local body sig
  body=$(python3 -I -c 'import json,sys; print(json.dumps({"ref":"refs/heads/"+sys.argv[1],"head_commit":{"id":sys.argv[2],"message":sys.argv[3]},"repository":{"full_name":"fixture-org/site"}},separators=(",",":")))' "$@")
  sig=$(printf '%s' "$body" | python3 -I -c 'import hmac,hashlib,sys; print(hmac.new(sys.argv[1].encode(), sys.stdin.buffer.read(), hashlib.sha256).hexdigest())' "$hook_secret")
  curl -s -X POST -H 'X-GitHub-Event: push' -H "X-Hub-Signature-256: sha256=$sig" -H 'Content-Type: application/json' \
    -d "$body" "$panel/api/hooks/github/$blog_id" >"$work/push.json"
  get 'd["build_id"]' "$work/push.json"
}
prod_build=$(push main "$main_sha" "Fixture commit on main")
wait_build "$prod_build"
preview_build=$(push feature/login "$feature_sha" "Fixture commit on feature/login")
wait_build "$preview_build"

call POST "/sites/$blog_id/deploy-hook"
deploy_hook=$(get 'd["token"]')

curl -s "$fake/__fixture/state" >"$work/fake-state.json"

# SIGTERM checkpoints the SQLite WAL, so dockfly.db alone is complete.
kill -TERM "$pid"
wait "$pid" || true

rm -rf "$out"
mkdir -p "$out"
cp "$work/dockfly.db" "$work/encryption.key" "$work/secret.key" "$out/"
cp -r "$work/sites" "$work/builds" "$out/"
# A deployment that was being written when the process died; startup must delete it.
mkdir -p "$out/sites/$docs_id/.staging-leftover"
printf 'leftover\n' >"$out/sites/$docs_id/.staging-leftover/index.html"

cat >"$out/README.md" <<README
# go-v0.9.0-sites fixture

The \`go-v0.9.0-proxy\` data directory after the Go server (built from this repository) created static
sites, git accounts and builds through its API, then stopped with SIGTERM. Test-only values; nothing
here protects a real system. GitHub and GitLab were played by \`../fake-git-server.py\`; Docker was
unavailable to the server, so \`blog\` was published straight from the repository.
Regenerate with \`../make-go-sites-fixture.sh\`: the deploy hook, webhook secret and file times change.

Files: \`dockfly.db\`, \`secret.key\`, \`encryption.key\`, \`sites/\`, \`builds/\`. Login values are the ones of \`go-v0.9.0\`
(API token \`$token\`).

## Sites

| ID | Name | Domain | Content |
|---|---|---|---|
| $docs_id | docs | docs.example.com | deployments $docs_dep1 and $docs_dep2 (folder uploads); rolled back, so \`active_deployment_id\` = $docs_dep1 |
| $app_id | app | app2.example.com | SPA, access list 1, one location (/api, strip prefix); deployment $app_dep from a zip with \`_redirects\`, \`_headers\`, \`404.html\` |
| $empty_id | empty | empty.example.com | no deployment |
| $blog_id | blog | blog.example.com | previews on; linked to \`fixture-org/site\` branch \`main\`, no commands, env \`KEY=value\` |

Deployment IDs are global: docs $docs_dep1 and $docs_dep2, app $app_dep, then blog's 4 (production, active) and 5 (preview \`feature-login\`).
\`sites/$docs_id/.staging-leftover/index.html\` was added by hand after the shutdown.

## Settings

\`public_url\` = \`$public_url\`, \`preview_domain\` = \`previews.example.com\`.

## Git accounts (\`git_connections\`)

| ID | Kind | User |
|---|---|---|
| $gh_conn | GitHub token \`fixture-gh-token\` | fixture-user |
| $app_conn | GitHub App installation 777 (organization) | fixture-org |
| $gl_conn | GitLab OAuth, access \`fixture-gl-access\`, refresh \`fixture-gl-refresh\`, \`token_expires_at\` already past (the fake answers \`created_at\` 1700000000) | fixture-gl-user |

GitHub App (\`github_apps\` 1): app ID 4242, slug \`dockfly-fixture-app\`, client ID \`fixture-gh-client\`,
client secret \`fixture-gh-client-secret\`, webhook secret \`fixture-gh-webhook-secret\`, private key =
\`../certs/rsa-pkcs1.key\`. GitLab app (\`gitlab_apps\` 1): client ID \`fixture-gl-client\`, secret \`fixture-gl-secret\`.
Installation token served by the fake: \`fixture-gh-install-token\`.

## Builds of blog

| Build | Branch | Preview | Commit | Status |
|---|---|---|---|---|
| $prod_build | main | | $main_sha | success |
| $preview_build | feature/login | feature-login | $feature_sha | success |

Pushes were signed with the repository webhook secret \`$hook_secret\` (webhook ID 1 in the fake).
Deploy hook token of blog: \`$deploy_hook\`.

## Fake server

\`../fake-git-server.py PORT ../certs/rsa-pkcs1.key\` serves every endpoint above. The fixture was
recorded with it on port $fake_port. Tests start it on another port and rewrite, with SQL, the original
base address (\`http://127.0.0.1:$fake_port\`) in:

- \`git_connections.base_url\` (\`<fake>/api/v3\` for GitHub, \`<fake>/api/v4\` for GitLab)
- \`github_apps.web_url\` (\`<fake>\`) and \`github_apps.api_url\` (\`<fake>/api/v3\`)
- \`gitlab_apps.web_url\` (\`<fake>\`)

Fake tokens: GitHub \`fixture-gh-token\`; GitLab personal token \`fixture-gl-token\`; OAuth code \`fixture-gl-code\`;
manifest code \`fixture-manifest-code\`. Repositories: \`fixture-org/site\` (GitHub) and \`fixture-group/site\` (GitLab), branches
\`main\` ($main_sha) and \`feature/login\` ($feature_sha).
README
echo "wrote $out"
