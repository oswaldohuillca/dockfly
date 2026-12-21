#!/usr/bin/env python3
"""Fake GitHub, GitHub Enterprise and GitLab for tests: python3 fake-git-server.py PORT [APP_KEY_PEM].

Answers the endpoints internal/gitprovider calls, on loopback only, with fixed
made-up tokens. GET /__fixture/state returns the webhooks and commit statuses
it received. Nothing here talks to the real services.
"""
import gzip
import io
import json
import re
import sys
import tarfile
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

GH_TOKEN = "fixture-gh-token"
GH_INSTALL_TOKEN = "fixture-gh-install-token"
GL_TOKEN = "fixture-gl-token"
GL_OAUTH = {"authorization_code": ("fixture-gl-access", "fixture-gl-refresh"),
            "refresh_token": ("fixture-gl-access-2", "fixture-gl-refresh-2")}
GL_CODE, GL_CLIENT_ID, GL_CLIENT_SECRET = "fixture-gl-code", "fixture-gl-client", "fixture-gl-secret"
MANIFEST_CODE = "fixture-manifest-code"
GH_REPO, GL_REPO = "fixture-org/site", "fixture-group/site"
INSTALLATION_ID = 777
BRANCHES = {  # branch -> (sha, message)
    "main": ("0123456789abcdef0123456789abcdef01234567", "Fixture commit on main"),
    "feature/login": ("89abcdef0123456789abcdef0123456789abcdef", "Fixture commit on feature/login"),
}
SHA_BRANCH = {sha: b for b, (sha, _) in BRANCHES.items()}

port = int(sys.argv[1])
app_key = open(sys.argv[2]).read() if len(sys.argv) > 2 else ""
state = {"hooks": [], "statuses": [], "next_hook": 1}


def tarball(sha):
    """A .tar.gz as GitHub makes it: a pax global header, then one root folder."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as tar:
        tar.pax_headers = {"comment": sha}
        root = "fixture-site-" + sha[:7]
        files = {"index.html": "<!doctype html><h1>fixture %s</h1>\n" % SHA_BRANCH.get(sha, "unknown"),
                 "docs/index.html": "<!doctype html><h1>fixture docs</h1>\n"}
        d = tarfile.TarInfo(root)
        d.type, d.mode = tarfile.DIRTYPE, 0o755
        tar.addfile(d)
        for name, body in files.items():
            data = body.encode()
            if "/" in name:
                sub = tarfile.TarInfo(root + "/" + name.rsplit("/", 1)[0])
                sub.type, sub.mode = tarfile.DIRTYPE, 0o755
                tar.addfile(sub)
            ti = tarfile.TarInfo(root + "/" + name)
            ti.size, ti.mode = len(data), 0o644
            tar.addfile(ti, io.BytesIO(data))
    out = io.BytesIO()
    with gzip.GzipFile(fileobj=out, mode="wb", mtime=0) as gz:
        gz.write(buf.getvalue())
    return out.getvalue()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, status, body=None, headers=None, raw=None, ctype="application/json"):
        data = raw if raw is not None else (b"" if body is None else json.dumps(body).encode())
        self.send_response(status)
        if data:
            self.send_header("Content-Type", ctype)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(n) if n else b""

    def json_body(self):
        try:
            return json.loads(self.body() or b"{}")
        except ValueError:
            return {}

    def bearer(self):
        a = self.headers.get("Authorization", "")
        return a[7:] if a.startswith("Bearer ") else ""

    def denied(self, ok):
        if ok:
            return False
        self.send(401, {"message": "Bad credentials", "error": "401 Unauthorized"})
        return True

    def route(self):
        m, raw = self.command, self.path
        path, _, query = raw.partition("?")
        q = urllib.parse.parse_qs(query)
        if path == "/__fixture/state" and m == "GET":
            return self.send(200, state)
        if path == "/oauth/token" and m == "POST":
            return self.gitlab_token()
        if path.startswith("/api/v3/"):
            return self.github(m, path[len("/api/v3"):], q)
        if path.startswith("/api/v4/"):
            return self.gitlab(m, path[len("/api/v4"):], q)
        if path.startswith("/codeload/") and m == "GET":
            return self.send(200, raw=tarball(path.rsplit("/", 1)[1]), ctype="application/x-gzip")
        self.send(404, {"message": "Not Found"})

    def github(self, m, p, q):
        if m == "POST" and (mo := re.fullmatch(r"/app-manifests/([^/]+)/conversions", p)):
            if mo[1] != MANIFEST_CODE:
                return self.send(404, {"message": "Not Found"})
            return self.send(201, {
                "id": 4242, "slug": "dockfly-fixture-app", "name": "Dockfly fixture app",
                "html_url": "http://127.0.0.1:%d/apps/dockfly-fixture-app" % port,
                "client_id": "fixture-gh-client", "client_secret": "fixture-gh-client-secret",
                "webhook_secret": "fixture-gh-webhook-secret", "pem": app_key,
                "owner": {"login": "fixture-org"}})
        if p.startswith("/app/"):  # authenticated as the app, with a JWT
            if self.denied(self.bearer().count(".") == 2):
                return
            if m == "GET" and p == "/app/installations/%d" % INSTALLATION_ID:
                return self.send(200, {"id": INSTALLATION_ID, "account": {"login": "fixture-org", "type": "Organization"},
                                       "html_url": "http://127.0.0.1:%d/organizations/fixture-org/settings/installations/%d" % (port, INSTALLATION_ID)})
            if m == "POST" and p == "/app/installations/%d/access_tokens" % INSTALLATION_ID:
                return self.send(201, {"token": GH_INSTALL_TOKEN, "expires_at": "2099-01-01T00:00:00Z"})
            if m == "PATCH" and p == "/app/hook/config":
                return self.send(200, {})
            return self.send(404, {"message": "Not Found"})
        if self.denied(self.bearer() in (GH_TOKEN, GH_INSTALL_TOKEN)):
            return
        repo = {"full_name": GH_REPO, "default_branch": "main", "private": True,
                "html_url": "http://127.0.0.1:%d/%s" % (port, GH_REPO)}
        if m == "GET" and p == "/user":
            return self.send(200, {"login": "fixture-user"})
        if m == "GET" and p == "/user/repos":
            return self.send(200, [repo])
        if m == "GET" and p == "/installation/repositories":
            return self.send(200, {"total_count": 1, "repositories": [repo]})
        mo = re.fullmatch(r"/repos/([^/]+)/([^/]+)(/.*)", p)
        if not mo or urllib.parse.unquote(mo[1]) + "/" + urllib.parse.unquote(mo[2]) != GH_REPO:
            return self.send(404, {"message": "Not Found"})
        return self.repo_call("github", m, mo[3])

    def gitlab_token(self):
        form = urllib.parse.parse_qs(self.body().decode())
        f = lambda k: form.get(k, [""])[0]
        grant = f("grant_type")
        ok = (f("client_id") == GL_CLIENT_ID and f("client_secret") == GL_CLIENT_SECRET and
              ((grant == "authorization_code" and f("code") == GL_CODE) or
               (grant == "refresh_token" and f("refresh_token") == GL_OAUTH["authorization_code"][1])))
        if not ok:
            return self.send(400, {"error": "invalid_grant", "error_description": "The provided authorization grant is invalid."})
        access, refresh = GL_OAUTH[grant]
        # created_at is fixed so the stored expiry is deterministic (and already past).
        self.send(200, {"access_token": access, "token_type": "Bearer", "expires_in": 7200,
                        "refresh_token": refresh, "created_at": 1700000000})

    def gitlab(self, m, p, q):
        priv = self.headers.get("PRIVATE-TOKEN", "")
        if self.denied(priv == GL_TOKEN or self.bearer() in (GL_OAUTH["authorization_code"][0], GL_OAUTH["refresh_token"][0])):
            return
        if m == "GET" and p == "/user":
            return self.send(200, {"username": "fixture-gl-user"})
        if m == "GET" and p == "/projects":
            return self.send(200, [{"path_with_namespace": GL_REPO, "default_branch": "main", "visibility": "private",
                                    "web_url": "http://127.0.0.1:%d/%s" % (port, GL_REPO)}])
        mo = re.fullmatch(r"/projects/([^/]+)(/.*)", p)
        if not mo or urllib.parse.unquote(mo[1]) != GL_REPO:
            return self.send(404, {"message": "404 Project Not Found"})
        return self.repo_call("gitlab", m, mo[2], q)

    def repo_call(self, provider, m, p, q=None):
        gh = provider == "github"
        if m == "GET" and p == "/branches" or (m == "GET" and p == "/repository/branches"):
            return self.send(200, [{"name": b} for b in BRANCHES])
        mo = re.fullmatch(r"/commits/(.+)" if gh else r"/repository/commits/(.+)", p)
        if m == "GET" and mo:
            branch = urllib.parse.unquote(mo[1])
            if branch not in BRANCHES:
                return self.send(404, {"message": "No commit found for the ref " + branch})
            sha, msg = BRANCHES[branch]
            return self.send(200, {"sha": sha, "commit": {"message": msg}} if gh else {"id": sha, "message": msg})
        mo = re.fullmatch(r"/statuses/(.+)", p)
        if m == "POST" and mo:
            state["statuses"].append({"provider": provider, "sha": urllib.parse.unquote(mo[1]), **self.json_body()})
            return self.send(201, {})
        if gh and m == "GET" and (mo := re.fullmatch(r"/tarball/(.+)", p)):
            sha = urllib.parse.unquote(mo[1])
            return self.send(302, headers={"Location": "/codeload/%s/tar.gz/%s" % (GH_REPO, sha)})
        if not gh and m == "GET" and p == "/repository/archive.tar.gz":
            return self.send(200, raw=tarball((q or {}).get("sha", [""])[0]), ctype="application/x-gzip")
        if m == "POST" and p == "/hooks":
            hook = {"provider": provider, "id": state["next_hook"], **self.json_body()}
            state["next_hook"] += 1
            state["hooks"].append(hook)
            return self.send(201, {"id": hook["id"]})
        mo = re.fullmatch(r"/hooks/(\d+)", p)
        if m == "DELETE" and mo:
            state["hooks"] = [h for h in state["hooks"] if h["id"] != int(mo[1]) or h["provider"] != provider]
            return self.send(204)
        self.send(404, {"message": "Not Found"})

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = route


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
