# go-v0.9.0-sites fixture

The `go-v0.9.0-proxy` data directory after the Go server (built from this repository) created static
sites, git accounts and builds through its API, then stopped with SIGTERM. Test-only values; nothing
here protects a real system. GitHub and GitLab were played by `../fake-git-server.py`; Docker was
unavailable to the server, so `blog` was published straight from the repository.
Regenerate with `../make-go-sites-fixture.sh`: the deploy hook, webhook secret and file times change.

Files: `dockfly.db`, `secret.key`, `encryption.key`, `sites/`, `builds/`. Login values are the ones of `go-v0.9.0`
(API token `dfy_c2c2d35cf82f11e2b68a18bd5a71cf0a6437cbd7bbaa06af`).

## Sites

| ID | Name | Domain | Content |
|---|---|---|---|
| 1 | docs | docs.example.com | deployments 1 and 2 (folder uploads); rolled back, so `active_deployment_id` = 1 |
| 2 | app | app2.example.com | SPA, access list 1, one location (/api, strip prefix); deployment 3 from a zip with `_redirects`, `_headers`, `404.html` |
| 3 | empty | empty.example.com | no deployment |
| 4 | blog | blog.example.com | previews on; linked to `fixture-org/site` branch `main`, no commands, env `KEY=value` |

Deployment IDs are global: docs 1 and 2, app 3, then blog's 4 (production, active) and 5 (preview `feature-login`).
`sites/1/.staging-leftover/index.html` was added by hand after the shutdown.

## Settings

`public_url` = `https://dockfly.example.com`, `preview_domain` = `previews.example.com`.

## Git accounts (`git_connections`)

| ID | Kind | User |
|---|---|---|
| 1 | GitHub token `fixture-gh-token` | fixture-user |
| 2 | GitHub App installation 777 (organization) | fixture-org |
| 3 | GitLab OAuth, access `fixture-gl-access`, refresh `fixture-gl-refresh`, `token_expires_at` already past (the fake answers `created_at` 1700000000) | fixture-gl-user |

GitHub App (`github_apps` 1): app ID 4242, slug `dockfly-fixture-app`, client ID `fixture-gh-client`,
client secret `fixture-gh-client-secret`, webhook secret `fixture-gh-webhook-secret`, private key =
`../certs/rsa-pkcs1.key`. GitLab app (`gitlab_apps` 1): client ID `fixture-gl-client`, secret `fixture-gl-secret`.
Installation token served by the fake: `fixture-gh-install-token`.

## Builds of blog

| Build | Branch | Preview | Commit | Status |
|---|---|---|---|---|
| 1 | main | | 0123456789abcdef0123456789abcdef01234567 | success |
| 2 | feature/login | feature-login | 89abcdef0123456789abcdef0123456789abcdef | success |

Pushes were signed with the repository webhook secret `803934b25bfdd0f8b0902d579603e404a82e5d7f815ed8194858950e87b01f47` (webhook ID 1 in the fake).
Deploy hook token of blog: `429203f4de45fbf01fe70c2c8753134d8e35fe5a101b1ce4`.

## Fake server

`../fake-git-server.py PORT ../certs/rsa-pkcs1.key` serves every endpoint above. The fixture was
recorded with it on port 18190. Tests start it on another port and rewrite, with SQL, the original
base address (`http://127.0.0.1:18190`) in:

- `git_connections.base_url` (`<fake>/api/v3` for GitHub, `<fake>/api/v4` for GitLab)
- `github_apps.web_url` (`<fake>`) and `github_apps.api_url` (`<fake>/api/v3`)
- `gitlab_apps.web_url` (`<fake>`)

Fake tokens: GitHub `fixture-gh-token`; GitLab personal token `fixture-gl-token`; OAuth code `fixture-gl-code`;
manifest code `fixture-manifest-code`. Repositories: `fixture-org/site` (GitHub) and `fixture-group/site` (GitLab), branches
`main` (0123456789abcdef0123456789abcdef01234567) and `feature/login` (89abcdef0123456789abcdef0123456789abcdef).
