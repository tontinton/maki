+++
title = "MCP"
weight = 7
[extra]
group = "Reference"
+++

# MCP (Model Context Protocol)

Maki connects to external tool servers over MCP. Both **stdio** and **HTTP** transports are supported.

## Configuration

Add servers under `[mcp.*]` in your MCP config:

- **Global**: `~/.config/maki/mcp.toml`
- **Project**: `.maki/mcp.toml` in the active Git checkout, or in the working
  directory outside Git

A project server replaces a global server with the same name. Their fields are
not merged. Servers in the project file start only after you
[trust that folder](/docs/folder-trust/).

### Stdio

```toml
[mcp.filesystem]
command = ["npx", "-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[mcp.github]
command = ["gh", "mcp-server"]
environment = { GITHUB_TOKEN = "ghp_xxxx" }
timeout = 10000
enabled = false
```

### HTTP

```toml
[mcp.analytics]
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer ${ANALYTICS_TOKEN}" }
```

### Secrets

`${VAR}` is read from the environment in `headers`, `environment`, `ca_file`,
and the OAuth `client_id` and `client_secret`. Other fields, `url` included,
are used as written. A server that references an unset or empty variable does
not start.

Maki removes provider API keys such as `ANTHROPIC_API_KEY` from the processes it
starts. If a stdio server needs one, pass it on:

```toml
environment = { ANTHROPIC_API_KEY = "${ANTHROPIC_API_KEY}" }
```

### Private certificates

Maki trusts the CAs in the operating system's store. For a CA that is not in
there, point `ca_file` at a PEM bundle:

```toml
[mcp.internal]
url = "https://mcp.corp.example.com/mcp"
ca_file = "~/certs/corp-ca.pem"
```

The bundle replaces the default CAs for this server and its OAuth endpoints. If
login goes through a public provider, add the public CAs too, for example
`cat /etc/ssl/cert.pem corp-ca.pem > bundle.pem`.

On Linux, `SSL_CERT_FILE` works as well. MCP servers ignore it on macOS and
Windows.

### All options

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `command` | array | | Stdio: program + args |
| `url` | string | | HTTP: server URL |
| `environment` | map | | Stdio only. Extra environment variables |
| `headers` | map | | HTTP only. Extra request headers |
| `oauth` | table | | HTTP only. See [OAuth](#oauth) |
| `ca_file` | path | | HTTP only. A relative path starts from the folder of this `mcp.toml` |
| `timeout` | u64 | 30000 | Milliseconds to wait for each request, such as a tool call |
| `startup_timeout` | u64 | `timeout` | Milliseconds to wait at startup, for connecting and for listing tools and prompts |
| `enabled` | bool | true | |
| `always_load` | bool | false | Skip [tool search](#tool-search) and load all tools upfront |

Set `command` for stdio, `url` for HTTP. Pick one.

One option lives at the top level of `mcp.toml`, outside any server:

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `defer_tools` | usize | 10 | Use [tool search](#tool-search) only above this many tools |

## Tool search

Every tool definition takes context window space on every request. Datadog's MCP server ships over 100 tools with all toolsets on, and a task often needs three.

So Maki defers MCP tools by default. The model sees one small `tool_search` tool that lists the deferred names, and loads the ones it needs. They stay loaded for the rest of the session, also after a resume. Subagents search for themselves, so their loads do not fill your main conversation.

```
server ships 117 tool definitions
        │
  native tool search, or more than defer_tools (10)?
   │ no          │ yes
   ▼             ▼
   all load      context gets one small tool: tool_search
   upfront       │
                 │  model: tool_search("logs")
                 ▼
                 3 matches load, stay for the session
                 114 definitions never enter context
```

With 10 or fewer tools across your servers, searching costs more than it saves, so everything loads upfront. Servers with `always_load` do not count. The top-level `defer_tools` key moves that line:

```toml
defer_tools = 30

[mcp.github]
url = "https://api.githubcopilot.com/mcp/"
```

Set it to 0 to always defer, or above your tool count to never defer. Models with [native tool search](#loads-and-the-prompt-cache) ignore it and always defer.

For a small server you use every turn, skip the search:

```toml
[mcp.linear]
command = ["linear-mcp-server"]
always_load = true
```

### Loads and the prompt cache

What a load costs depends on the model:

| Model | Cost of a load |
|-------|----------------|
| Claude Haiku 4.5, Sonnet 4.5, Opus 4.5 and newer, on the Anthropic API or Bedrock | A few hundred tokens. These have native tool search, so the cache stays valid |
| Everything else | The prompt cache is rebuilt, once per load |

Tool definitions sit at the front of the prompt, so adding one there makes the next request write the whole conversation to the cache again. On a long session that can cost more than the search saved. If it happens often, raise `defer_tools` or set `always_load` on the server you use most.

A custom provider, or `anthropic` pointed at another `base_url`, counts as "everything else". If your gateway supports native tool search, set `supports_deferred_tools = true` in `providers.toml` (see [Provider fields](../providers/#provider-fields)). If it does not, requests can fail or the model never sees the tools.

## Call order

When the model issues several tool calls in one turn, Maki runs them in that order. MCP tools that their server marks with `readOnlyHint` run side by side. Every other MCP tool runs alone, so a call sees what the one before it changed. A server whose lookups feel slow in a turn is usually missing the hint.

## Tool results

PNG, JPEG, GIF and WebP images reach the model as images. Other binary content, such as audio, becomes a line like `[audio/wav omitted]`.

Calls made from `code_execution` or `batch` return text only. The model has to call the tool directly to see an image.

## Naming and namespacing

Tools get their server name as a prefix: `read` on the `filesystem` server becomes `filesystem__read`. A tool is skipped when that full name is longer than 64 characters, so keep server names short.

Server names use ASCII letters, digits and hyphens, and cannot match a built-in tool.

Permission rules for these tools go under `[mcp.<server>]` in `permissions.toml`. See [Permissions](/docs/permissions/#mcp-tool-permissions).

## Runtime toggling

`/mcp` lists your servers and turns them on or off. The change is saved to the config file that defines the server.

Maki reads `mcp.toml` at startup and on `/reload`. After editing the file by hand, run `/reload` to apply it.

## Status

| Status | Meaning |
|--------|---------|
| Connecting | Waiting for the server to come up |
| Running | Tools available |
| Disabled | Off in config or toggled off in UI |
| Failed | Error shown in UI |
| NeedsAuth | Waiting for OAuth (see below) |

If one server fails, the rest still work. A tool search that finds nothing names the servers that are not running, so the model can tell you about them.

## OAuth

When an HTTP server needs a login, Maki opens your browser. Other servers keep working while you log in, and tokens refresh on their own. If you change the server URL, you log in again.

```bash
maki mcp auth <server-name>     # manually trigger auth
maki mcp logout <server-name>   # remove stored tokens
```

Most servers need no configuration for this. Some do not let Maki register itself as a client. For those, register an app on their platform and add it to the server:

```toml
[mcp.acme]
url = "https://mcp.acme.example.com/mcp"
oauth = { client_id = "acme-client", client_secret = "${ACME_SECRET}", callback_port = 3118, callback_path = "/callback" }
```

All `oauth` fields are optional:

| Field | Type | Default | Set it when |
|-------|------|---------|-------------|
| `client_id` | string | | You registered your own app |
| `client_secret` | string | | Your app has a secret. Needs `client_id` |
| `callback_port` | u16 | 19876, or any free port | The server only accepts an exact redirect URI |
| `callback_path` | string | `/mcp/oauth/callback` | You registered another path |
| `callback_hostname` | string | `127.0.0.1` | You registered `localhost` |
| `callback_scheme` | string | `http` | The server only accepts `https` redirect URIs. Needs `callback_port` |
| `auth_params` | table | | The login URL needs extra query parameters |

With `callback_scheme = "https"`, Maki uses a self-signed certificate, so your browser shows a warning after you log in. Proceed past it to finish.

Google's MCP servers need a Desktop app client from Google Cloud. They also need `access_type=offline`, or Google issues no refresh token:

```toml
[mcp.gmail]
url = "https://gmailmcp.googleapis.com/mcp/v1"
oauth = { client_id = "${GMAIL_CLIENT_ID}", client_secret = "${GMAIL_CLIENT_SECRET}", auth_params = { access_type = "offline", prompt = "consent" } }
```

### Headless machines

On a machine without a browser (say, a dev server over SSH), run `maki mcp auth <server-name>`. Maki prints the login URL. Open it on your laptop and log in. The browser lands on a `http://127.0.0.1:19876/...` page that fails to load. Copy that full URL from the address bar and paste it into the terminal to finish the login.

## Prompts

MCP servers can expose prompts (reusable message templates). Maki shows them as slash commands in the command palette: `/server:prompt-name`. Type `/` to filter.

```
/github:create-pr           # no arguments
/analytics:report monthly   # one argument
/review:code src tests      # multiple, positional
```

Prompts load when a server connects. To pick up new ones, turn the server off and on in `/mcp`. Only text content is supported.
