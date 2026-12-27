+++
title = "ACP"
weight = 22
[extra]
group = "Guides"
+++

# ACP (Agent Client Protocol)

Run Maki inside your editor. `maki acp` starts an [ACP](https://agentclientprotocol.com/) server over stdio, so any ACP-capable editor (like [Zed](https://zed.dev/)) can drive Maki as its coding agent.

```bash
maki acp
```

## Zed setup

Add Maki as a custom agent in Zed's `settings.json`:

```json
"agent_servers": {
  "Maki": {
    "default_config_options": {
      "model": "deepseek/deepseek-flash"
    },
    "type": "custom",
    "command": "maki",
    "args": ["acp"],
    "env": {}
  }
}
```

The `model` value is a `provider/model-id` spec, same format as `maki --model`.

## Flags

```bash
maki acp -m anthropic/claude-sonnet-4-6
maki acp --yolo
maki --no-jit acp
```

`maki acp` takes only `-m` / `--model`, `--yolo` and `--attach`. Global flags go before the subcommand: `maki --no-jit acp`, not `maki acp --no-jit`. `--allowed-tools` and `--disallowed-tools` apply to every session: `maki --allowed-tools read,grep acp`. With `--attach` the daemon's config runs each session, so `--allowed-tools`, `--disallowed-tools` and `--no-plugins` are refused.

## What works

- **Sessions persist.** Loading a session replays the full conversation in the editor.
- **Resume picker.** The editor can list this project's stored sessions, newest first.
- **Model switching.** Pick any configured model from the editor's dropdown, mid-session. Providers that fetch their model list (like OpenRouter) fill in a few moments after the session starts.
- **Modes.** Switch between build (full access) and plan (plan-file writes only). Plan files live in the state directory, as in the TUI.
- **Permissions.** Tool permission prompts appear in the editor: allow or reject, once or always.
- **Questions.** The `question` tool becomes a native form in the editor (ACP elicitation). Without elicitation support the tool is dropped, and the model asks in plain text.
- **Live tool calls.** Tool progress streams as it happens, including subagents and batched calls.
- **Images and context.** Prompts can include images and editor-attached files.

Authentication, providers, and permissions come from your normal Maki config, so set up [providers](/docs/providers/) first.

The editor picks each session's working directory, and that folder's own
[trust](/docs/folder-trust/) decides whether its `.maki` config loads. ACP never
asks, so trust a project with `maki trust add` in it, match it with a
`trust.paths` pattern, or start the server with `maki --trust acp`.

## Sessions

One `maki acp` process serves many sessions. Zed opens each agent thread as its own session, with its own cwd, model, mode, and history.

Sessions in the folder you launched `maki acp` from run in that process. Each other folder, subfolders included, gets one child `maki acp` that serves all of its sessions. So every project loads its own plugins, config, `.env`, and `AGENTS.md`:

```
editor ── maki acp (~/code/app)             sessions in ~/code/app
              ├── maki acp (~/code/lib)     sessions in ~/code/lib
              └── maki acp (~/code/app/web) sessions in ~/code/app/web
```

Children get the same flags and log to the same stderr. They start without the variables from the launch folder's `.env`. If a child fails to start, for example on a broken `init.lua`, the editor shows the last lines of its error.

- `session/cancel` cancels the running or queued prompt, which answers `cancelled`.
- `session/close` ends one session, cancels its prompt, and drops anything queued. Plugins get the last run's `TurnEnd` before `SessionEnd`, unless the run takes more than 5 seconds to stop.
- Loading a session that is already open reloads only that session.
- End of input closes every session. SIGINT and SIGTERM do the same, then exit with 130 or 143.
- A compaction a plugin asks for with [`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact) sends the editor no text. Its cost counts toward the session, and a failure shows as a notice. `session/cancel` ends it, and a prompt sent meanwhile waits for it.

Each session starts its own [MCP](/docs/mcp/) servers: the ones configured for its cwd, plus any the editor sends. Two threads in the same project run two copies of each server.

### Sessions that outlive the editor

`maki acp --attach` runs every session in this machine's [`maki serve`](/docs/remote/) daemon and starts it if it is not running. Threads keep running when the editor quits, and other Maki clients can follow them. Use `"args": ["acp", "--attach"]` in the Zed setup above. It takes neither `-m` nor `--yolo`, and each folder's sessions run on that folder's config in the daemon. See [Remote Sessions](/docs/remote/#editors).

## Commands

Type `/` in the editor's prompt to see the commands for the session:

- `/compact`, with optional guidance for the summary.
- [Custom commands](/docs/commands/#custom-commands) found for the session's cwd. `maki --no-commands acp` leaves them out.
- [MCP prompts](/docs/mcp/#prompts) of the session's servers, listed once the servers connect.

A command must start the prompt. Text, files, and images after it go along with it, except for `/compact`, which drops them. An MCP prompt missing a required argument replies with its usage instead of reaching the model.

The editor's own controls replace TUI-only commands like `/model`. Lua plugin commands are not available over ACP yet.

## Background tasks

`background = true` and `background_on_timeout` move work to the background as in the TUI. No turn starts on its own, so results arrive with the next prompt. Closing the session stops the work.

Moves are on by default. `maki --background-timeout 0 acp` turns them off, and other values change nothing in ACP. See [Background Tasks](/docs/background-tasks/#headless-sdk-and-acp).

## ACP v2

`maki acp` speaks ACP v1 and v2. The `protocolVersion` of the client's `initialize` picks one: 2 or higher gets v2, anything lower gets v1. A client that never sends `initialize` gets v1. The client may send `initialize` again until its first other request, and the last one counts.

A v2 client also gets:

- **Queued prompts.** A prompt sent while the session is busy is queued and answered at once with its `messageId`. If it comes from the same client in the same mode, it joins the running prompt after the current turn. Otherwise it waits its turn. A retry with the same `idempotencyKey` gets the same answer, and `$/cancel_request` takes a waiting prompt off the queue.
- **Settings of a loaded session.** `session/load`, `session/resume` and `session/fork` go on with the model, thinking level, fast mode, mode and plan file the session had. The answer names the model and the mode, so the controls of the editor show them. A model that cannot be used any more gives way to the default one.
- **Resume and fork.** `session/resume` sends the current state of a session. With `replayFrom` it replays the session from the start, and a Maki client can instead replay from the `seq` it last saw. `session/fork` copies a session up to the cursor the client names, or up to its latest point when it names none. A fork never splits a tool call from its result, so a cursor between the two is refused, and a fork without one leaves out a call still waiting for its result.
- **Finer cancel.** `tool_call/cancel` and `terminal/cancel` stop one call, and `session/cancel` on a subagent's session stops that subagent.
- **Session state.** The editor sees when a session runs and when it is idle, with the `stopReason` and token usage of each turn.
- **Config options.** Model and mode, plus yolo as an on/off switch.

### Sign in from the editor

A v2 client that supports URL elicitation gets the providers Maki can sign in to (OpenAI and xAI) as `authMethods`. `auth/login` sends the sign-in page back as a URL elicitation tied to that request, and `elicitation/complete` follows once the login ends. Declining the page gives the login up. The credentials stay on the machine that runs Maki.

The login opens a browser page with a local callback. It shows a device code instead when you reached the machine over SSH, or Maki runs in WSL or a container.

Only one login per provider runs at a time. A second `auth/login` for it fails until the first ends.

A session that needs a login shows the same page, tied to the session. Opening it answers nothing. The login finishes when the provider confirms it, or when a Maki client pastes the code with `_sh.maki/auth/code`.

`auth/logout` in v2 names no provider. A Maki client names one in `_meta`, as `"sh.maki/provider": "openai"`. Without it, the client signs out only of the providers it signed in to on the same connection.

### Maki extensions

Maki's own clients get methods that ACP has no standard for. A client gets them when its capability `_meta` holds `"sh.maki/events": 1` and the key of each method it wants, like `"sh.maki/steer": 1`. Maki advertises the keys it serves in its own capability `_meta`, and only for commands the host supports. Any other client gets `-32601` (method not found).

| Method | Key | What it does |
|---|---|---|
| `_sh.maki/steer` | `steer` | Sends a prompt that joins the running prompt after the current turn, or runs next when the session is idle |
| `_sh.maki/queue/move` | `queue_move` | Moves the waiting prompt `messageId` right before the waiting prompt `beforeMessageId`, or to the end when that is left out, so prompts no longer run in the order received |
| `_sh.maki/subagent/send` | `subagent_send` | Sends a prompt to a running subagent, where its session offers it |
| `_sh.maki/tool/background` | `background` | Moves a running tool call to the background |
| `_sh.maki/btw` | `btw` | Asks a side question, like `/btw` |
| `_sh.maki/shell` | `shell` | Runs a shell command in the session |
| `_sh.maki/reload` | `reload` | Reloads plugins and config, like `/reload` |
| `_sh.maki/attend` | `attend` | Sets how this client answers asks: `interactive`, `unattended` or `auto_allow` |
| `_sh.maki/auth/code` | `auth_code` | Pastes a code or redirect URL into a sign-in page |
