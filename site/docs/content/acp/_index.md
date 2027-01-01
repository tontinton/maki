+++
title = "ACP"
weight = 22
[extra]
group = "Guides"
+++

# ACP (Agent Client Protocol)

Run Maki inside your editor. `maki acp` starts an [ACP](https://agentclientprotocol.com/) server over stdio, so any ACP-capable editor (like [Zed](https://zed.dev/)) can drive Maki as its coding agent. Maki speaks version 1 of the protocol.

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

`maki acp` takes only `-m` / `--model`, `--yolo` and `--attach`. Global flags go before the subcommand: `maki --no-jit acp`, not `maki acp --no-jit`. `--allowed-tools` and `--disallowed-tools` apply to every session: `maki --allowed-tools read,grep acp`.

With `--attach`, each session runs on its folder's config in the [host](/docs/remote/#hosts) of that folder. Flags that would not reach it are refused: `-m`, `--yolo`, `--system-prompt`, `--append-system-prompt`, `--allowed-tools`, `--disallowed-tools`, `--no-commands`, `--no-plugins`, `--trust`, `--session-id`, `--fork-session` and `--exit-on-done`.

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
asks. If nobody decided yet, the session runs without that config and the chat
names the files that were left out. To load them, run `maki trust add` in the
project, match it with a `trust.paths` pattern, or start the server with
`maki --trust acp`. A plain `maki acp` reads the decision when the editor starts
it again.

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
- A loaded session goes on with the model, thinking level, fast mode, mode and plan file it had. If its model can no longer be used, it gets the one a new session starts on.
- Loading a session that is already open reloads only that session.
- End of input closes every session. SIGINT and SIGTERM do the same, then exit with 130 or 143.
- A compaction a plugin asks for with [`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact) sends the editor no text. Its cost counts toward the session, and a failure shows as a notice. `session/cancel` ends it, and a prompt sent meanwhile waits for it.

A session runs on the [MCP](/docs/mcp/) servers configured for its cwd, plus any the editor sends. Threads with the same servers share one copy of each. It starts with the first of them and stops with the last. After an edit of `mcp.toml`, a new thread gets servers of its own, and open threads keep theirs.

### Sessions that outlive the editor

`maki acp --attach` runs every session in the background [host](/docs/remote/#hosts) of its folder and starts it if it is not running. Threads keep running when the editor quits, and other Maki clients can work in them too. If one of those answers a permission prompt first, the editor gets `$/cancel_request` for the request it was sent. Use `"args": ["acp", "--attach"]` in the Zed setup above. See [Remote Sessions](/docs/remote/#editors).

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
