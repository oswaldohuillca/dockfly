---
layout: ../../layouts/DocsLayout.astro
title: AI agents (MCP)
description: Connect Claude Code, Cursor or any MCP client to Dockfly with an API token, so an AI agent can create apps, deploy them and read why a deployment failed.
---

Dockfly speaks the [Model Context Protocol](https://modelcontextprotocol.io) at `/mcp`, on the same address as the panel. An agent connected to it can create an app, deploy it, follow the deployment and read its log, with the permissions of the API token you give it.

## Connect an agent

1. In *My account → API tokens*, create a token. Give it the **deployer** role to let the agent deploy, or **viewer** to let it only look. See [CLI and API tokens](/docs/cli/).
2. Add the server to your agent. In Claude Code:

```bash
claude mcp add --transport http dockfly https://panel.example.com/mcp \
  --header "Authorization: Bearer dfy_…"
```

Clients configured with a JSON file use the same two values:

```json
{
  "mcpServers": {
    "dockfly": {
      "type": "http",
      "url": "https://panel.example.com/mcp",
      "headers": { "Authorization": "Bearer dfy_…" }
    }
  }
}
```

Then ask in plain words: *"deploy `ghcr.io/acme/api:1.4` as an app called api on api.acme.dev"*.

## What the agent can do

| Tool | What it does | Role |
| --- | --- | --- |
| `list_apps`, `get_app` | Apps, their state, domains and last deployments | viewer |
| `create_app` | Create an app from an image, a Dockerfile repository or a Compose file | deployer |
| `deploy_app` | Deploy again: pull the image or build the latest commit | deployer |
| `rollback_app` | Put an earlier deployment back without building | deployer |
| `get_deployment` | Status of a deployment and the end of its log | viewer |
| `set_env` | Add, replace or delete environment variables | deployer |
| `list_git_connections` | The linked GitHub and GitLab accounts | viewer |
| `list_sites`, `build_site`, `get_build` | Static sites linked to a repository: build them and follow the build | viewer / deployer |

Every tool goes through the same checks as the panel and the API: the token's role, the validation of each field and the rule that only an admin can link a repository.

## What it cannot do

- **Read secrets.** `set_env` changes variables on the server and answers with their names only; the values never reach the agent or its model.
- **Delete** apps or sites, run commands in a container, or touch users, tokens, backups and settings. Those stay in the panel.
- **Upload files.** To publish a folder as a static site, use the [CLI](/docs/cli/).

A token works on every app its role allows, not on a single one. Revoke it in *My account → API tokens* to cut the agent off at once.
