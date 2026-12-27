+++
title = "CLI"
weight = 11
[extra]
group = "Reference"
+++

# CLI

`maki` without a subcommand starts the TUI. Subcommands cover auth, models, usage reports, MCP OAuth, updates, and a few debug helpers. Many flags only apply to one of three run paths: **TUI**, one-shot **`--print`**, or **SDK** (`--print --input-format stream-json`).

```bash
maki [OPTIONS] [PROMPT]
maki <COMMAND>
```

If you pass a prompt (or pipe stdin) without `--print`, the TUI still opens and that text is the first message. With `--print`, Maki runs non-interactively and exits when done.

## Flags by run path

| Flag | TUI | `--print` | SDK (`stream-json`) |
|------|-----|-----------|---------------------|
| `-m` / `--model` | yes | yes | yes |
| `--yolo` | yes | yes | yes (or `--permission-mode bypassPermissions`) |
| `--no-plugins` / `--no-commands` / `--no-jit` | yes | yes | yes |
| `--allowed-tools` / `--disallowed-tools` | yes | yes | yes |
| `-c` / `--continue`, `-r` / `--resume` | yes | yes (`-r` needs an ID) | yes (`-r` needs an ID) |
| `--exit-on-done` | yes | n/a (always exits) | n/a |
| `--background-timeout` | with `--exit-on-done` | yes (turns moves on) | yes (turns moves on) |
| `--image` | error (use Ctrl+V paste) | yes | error (send images over the wire protocol) |
| `--verbose`, `--output-format` | no | yes | stream only |
| `--system-prompt`, `--append-system-prompt` | yes | yes | yes |
| `--session-id`, `--fork-session` | yes | yes | yes |
| `--max-turns`, `--max-budget-usd` | error | yes | yes |
| `--permission-mode` | error | error | yes |
| `--include-partial-messages` | no | no | yes |
| `--remote` | yes (preview) | yes | yes |

`no` means the flag is ignored. `error` means Maki exits before the run starts. Subcommands reject `--image`, `--max-turns`, `--max-budget-usd`, `--permission-mode`, `--remote` and the system prompt flags, except that [`maki acp`](#maki-acp) and [`maki prompt`](#maki-prompt) take the system prompt flags.

### Shared flags (detail)

| Flag | Description |
|------|-------------|
| `-p`, `--print` | Non-interactive run. See [Headless Mode](/docs/headless/) |
| `--image <PATH>` | Attach an image in `--print` mode (repeatable). Paths must be png, jpeg, gif, or webp |
| `-m`, `--model <SPEC>` | Model as `provider/model-id`. Fallback: last used (skipped when its provider is gone, has no key, or the model policy excludes it) → `provider.default_model` in config → auto-detect from available providers |
| `--verbose` | Full turn-by-turn messages in `--print` output |
| `-c`, `--continue` | Resume the most recent session in this directory |
| `-r`, `--resume [ID]` | Resume a specific session, or open the session picker when no ID is given (aliases: `-s`, `--session`). `--print` and `--fork-session` need the ID |
| `--output-format <text\|json\|stream-json>` | Output shape for `--print` (default `text`) |
| `--input-format <text\|stream-json>` | With `--print`, `stream-json` enters SDK mode |
| `--no-commands` | Skip custom commands from `.maki/commands`, `.claude/commands`, etc. |
| `--no-plugins` | Skip user `init.lua` (global and project); keep the Lua host and builtin plugins so tools and the default keymap still load |
| `--no-jit` | Run plugin Lua on the interpreter with full debug info |
| `--yolo` | Skip permission prompts on gated tools (alias: `--dangerously-skip-permissions`). Deny rules still apply |
| `--trust` | Load the project's `.maki` config for this run without asking, recording no decision. See [Folder Trust](/docs/folder-trust/#containers-and-ci) |
| `--exit-on-done` | Exit when the agent finishes (TUI automation wrappers). Waits for running background tasks, bounded by `--background-timeout` |
| `--background-timeout <SECS>` | How long a run waits for [background tasks](/docs/background-tasks/#headless-sdk-and-acp) after it ends, at most a week. Unset, moves are off in `-p` and SDK mode, on in ACP, and `--exit-on-done` waits `600`. `0` turns moves off everywhere. Global, so it goes before a subcommand |
| `--allowed-tools <LIST>` | Comma-separated allow list (PascalCase or snake_case) |
| `--disallowed-tools <LIST>` | Comma-separated deny list |
| `--session-id <ID>` | Write this run under a chosen id. Errors if a session already exists under it, unless `-r` / `-c` is continuing that same session |
| `--fork-session` | Copy the resumed session's history under a new id, leaving the original untouched. See [Sessions](/docs/headless/#sessions) |
| `--max-turns <N>` | Cap agent turns (`--print` and SDK). The result is then `error_max_turns` |
| `--max-budget-usd <USD>` | Stop the session once its spend, subagents included, reaches this many dollars (`--print` and SDK). The request that crosses the cap finishes, the next one does not start, and the result is `error_max_budget_usd`. Sessions a plugin opens by chat session id with [`maki.agent.session`](/docs/lua-api/#maki-agent-session) are not capped, though the cost `--print` reports includes them. A model Maki has no price for never counts toward the cap, and Maki warns once when that happens |
| `--system-prompt <TEXT>` | Replace the main agent's whole system prompt, so project instructions are dropped too. Subagents keep their own |
| `--append-system-prompt <TEXT>` | Add text to the end of the main agent's system prompt. Subagents do not get it, so put text they need in `AGENTS.local.md` |
| `--permission-mode <MODE>` | SDK: `default`, `acceptEdits`, `plan`, or `bypassPermissions` |
| `--include-partial-messages` | Stream partial deltas in SDK mode |
| `--remote <TARGET>` | Run the session in a [`maki serve`](/docs/remote/) daemon: `host[:/folder]` over ssh, or `unix:<socket>`. Flags that only shape this machine's stack, like `--max-turns` and `--system-prompt`, are refused with it. See [Remote Sessions](/docs/remote/#run-headless-on-a-host), and [the TUI on a host](/docs/remote/#the-tui-on-a-host-preview), a preview |

Pass the system prompt flags again when you resume a session. Other text, or none, rebuilds the prompt and [starts the cache over](/docs/context/#one-prompt-per-session).

### Resume after a terminal restart

A terminal that supports OSC 7577, the [Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume), can reopen your session after the terminal itself restarts. From the first message on, Maki tells it to run `maki -r <id>` in the directory Maki is in. That is the session on screen, or another open one while the one on screen is still empty. Quitting takes it back, and so does `/new` when nothing else is open.

`--allowed-tools` and `--disallowed-tools` are added after the id, so a tool you turned off stays off. All other flags and environment variables of the first start are left out. So a session with its own system prompt comes back with the default one. To get yours again, quit and run `maki -r <id>` with your flags. A session started with `--yolo` asks for permission again. `/yolo` is stored with the session and comes back.

Whenever the TUI starts on a stored session, also with `-c` or `-r`, prompts that were still queued go into the input box, after your draft, and Enter sends them. With `--exit-on-done` they are still sent. Only their text is stored, so attach their images again.

The terminal decides what it runs. Rex needs a [resume rule](https://www.superlogical.com/rex/docs/customize/resume-rules) in its config:

```lua
rex.set("resume.trust.maki", { command = { "maki", "-r", rex.match.id } })
```

This rule accepts nothing after the id, so a session with one of these flags leaves you in a shell. To bring it back too, list the flags:

```lua
rex.set("resume.trust.maki", {
  command = { "maki", "-r", rex.match.id },
  flags = {
    ["--allowed-tools"] = { "keep", values = 1 },
    ["--disallowed-tools"] = { "keep", values = 1 },
    ["--yolo"] = "drop",
  },
})
```

With `flags`, Rex also refuses a Maki that was started with a flag the rule does not list, so add the ones you use as `"drop"`.

There is nothing to set in Maki. It reports when the terminal sets `OSC7577_TOKEN`, and no process it starts gets to see that variable. tmux, GNU screen and Zellij do not support the protocol, so sessions inside them do not come back.

### Tool name lists

`--allowed-tools` / `--disallowed-tools` accept Claude Code PascalCase (`Read,Edit,Bash`) or snake_case (`read,edit,bash`). Maki lowercases PascalCase to snake_case and checks the result against the built-in tool names, so `CodeExecution` works but `MultiEdit` errors: it normalizes to `multi_edit`, and the tool is called `multiedit`. Write `multiedit` or `edit_lines` as-is. Unknown names in `--allowed-tools` error out with the list of valid names. `--disallowed-tools` skips them. The edit plugin's sub-tools (`multiedit`, `edit_lines`, `insert_lines`) are valid names here even when disabled. Listing a disabled tool has no effect until you enable it in config.

### Permission modes (SDK)

| Mode | Effect |
|------|--------|
| `default` | Normal permission prompts |
| `acceptEdits` | Accepted for Claude Code compatibility. Works as `default` |
| `plan` | Plan mode, with the plan file in the state directory as in the TUI |
| `bypassPermissions` | Allow every permission prompt once without asking the client, saving no rule. The default with `--yolo` |

If both `--yolo` and `--permission-mode` are set, the explicit mode wins. Unknown mode names warn and fall back to `default`.

Several other Claude Code flags are accepted and ignored so existing scripts keep parsing. Maki prints a warning when you pass one of them.

## Subcommands

### `maki auth`

```bash
maki auth login [provider]   # interactive picker if omitted
maki auth logout <provider>
maki auth status
```

`login` stores credentials under the state directory and can write plan / base URL choices into `providers.toml` (see [Configuration](/docs/configuration/#directory-layout) for the platform path). OpenAI and Copilot have dedicated flows; other providers prompt for a key (and a plan when the provider has more than one). Custom providers can be created from the interactive picker.

`status` shows each provider as configured (key on disk), env-only, or missing.

### `maki models`

```bash
maki models
maki models --refresh    # refetch the models.dev catalog
```

One spec per line, warnings on stderr. Built-in and script providers are listed live, catalog-backed providers from the models.dev cache, which expires after 24 hours and supplies model pricing and context windows. `--refresh` refetches it. When the refetch fails, the cached catalog stays in place, the list still prints, and the command exits non-zero.

### `maki session`

```bash
maki session list            # sessions for the current directory
maki session list --global   # sessions from all projects
maki session list --json     # machine-readable JSON array
maki session delete <id>     # asks first, -f skips
maki session export <id>     # JSON transcript to stdout
maki session import [FILE|-] # store a transcript, print the new id
```

Prints stored sessions as a table (id, title, project directory with `$HOME` collapsed to `~`, last update as a relative age), newest first. `--json` prints one JSON array of the same summaries instead, for scripts. A listed id works with `maki -r <id>` to resume it. `delete` removes the session log along with its archives and index entries, and asks for confirmation first unless you pass `-f` / `--force`. Without a terminal to ask on, it refuses outright. A maki that already has the session open will not notice the delete and will lose the rest of that conversation, so close it first. Inside the TUI the same data lives behind `/sessions` (`Ctrl+P`), where `Ctrl+D` deletes. `maki -r` without an ID opens that picker directly.

#### Export and import

`export <SESSION_ID>` prints one JSON document to stdout. It reads the session without claiming it, so it also works for a session whose model this machine cannot run. When another maki has the session open, you get the session as last saved, and a notice on stderr says so.

`import` reads the document from `FILE`, or from stdin when `FILE` is omitted or `-`. It stores the result as a new session in the current directory's project. It prints only the new id on stdout, so `id=$(maki session import < file.json)` works. Continue it with `maki -r <id>`.

On failure, `import` stores nothing and exits non-zero. The error names the place in the document, such as `messages[12].content[2]`. Indexes start at 0, as in the JSON. A document with no messages left after repair is refused, such as one whose only message holds an orphan tool result.

The document has these fields:

| Field | Meaning |
|-------|---------|
| `format` | Version of the document format, currently `1` |
| `model` | Model spec as stored. Import keeps any string and resolves it when the session opens. When it is missing or blank, no model is stored and the session opens on the default model. In the TUI, `maki.session.new` uses the focused tab's model instead |
| `mode` | `build` or `plan` |
| `thinking` | Thinking setting, spelled as in `/thinking` |
| `fast` | Fast mode on or off. Off when missing |
| `title` | Session title. Import keeps a given title and only collapses its whitespace to single spaces. When it is missing or blank, import generates one from the history |
| `facts` | The date, working directory, model, instructions and hints the model was last told. On import the model is told what changed |
| `messages` | The conversation in the same shape [`maki.session.messages`](/docs/lua-api/#maki-session-messages) returns |

Import drops top-level fields it does not know, so keep your own metadata outside the document. A `format` newer than the importer supports fails with "exported by a newer maki". Thinking blocks and their signatures are dropped on import, because they are bound to a system prompt the new session will not have. Orphan tool results and a dangling final tool call are repaired the way a resume repairs them. A content block of a known type that does not parse, or one without a `type`, is refused. A block of a type this maki does not know is kept as it is.

#### Move a session

To continue a session on another machine, export it and import the file there:

```bash
maki session export <id> > session.json
scp session.json server:
ssh -t server 'cd ~/code/my-app && id=$(maki session import ~/session.json) && maki -r "$id"'
```

The import stores the session under the directory you run it in, with a new id. The first run there tells the model the new working directory and date, so it does not keep acting on the old ones. If the `model` in the file is not available on the target machine, the session opens with a warning and falls back like any other resume.

A plugin can do the same without the CLI. `maki.session.export` returns the document as a table, and `maki.session.new` takes it back. This sends the focused session to a server and pulls it back later, with the `upload` and `download` helpers left to you:

```lua
-- hand off from the focused session
local id = maki.session.current()
local doc = assert(maki.session.export({ session = id }))
doc.messages = redact(doc.messages)
local url = assert(upload(maki.json.encode(doc)))
maki.notify("continued at " .. url)

-- pull it back
local back = maki.json.decode(assert(download(url)))
back.focus = true
assert(maki.session.new(back))
```

`export` needs the `session_read` permission and `new` needs `session_write`. Let `redact` edit a copy made with [`maki.deepcopy`](/docs/lua-api/#maki-deepcopy), which keeps `maki.NIL` and empty arrays intact. Without `prompt` or `focus`, `new` only stores the session. Where settings come from and which frontends can open it are in the [`maki.session.new` reference](/docs/lua-api/#maki-session-new).

### `maki usage`

```bash
maki usage                     # monthly table for the current project
maki usage --by week --global  # weekly table across all projects
maki usage --model sonnet      # only models whose spec contains "sonnet"
maki usage --since 2026-10-01  # only rounds billed from October on
maki usage --json              # machine-readable JSON
```

Reports token usage and cost per model and provider, bucketed by day, week, month (default), or year. It reads the stored session logs and the usage ledger beside them under the state directory (see [Configuration](/docs/configuration/#directory-layout)) and writes nothing. It only knows the runs of this machine. A run with `--remote` is recorded on its [host](/docs/remote/), so run `maki usage` there for those.

| Flag | Effect |
|------|--------|
| `--by <day\|week\|month\|year>` | Bucket size, default `month` |
| `-g`, `--global` | All projects instead of the current one |
| `--project <DIR>` | One specific project directory. Conflicts with `--global` |
| `--model <SUBSTR>` | Keep model specs containing this substring, case-insensitive |
| `--provider <PROVIDER>` | Keep models from this provider, the part before the first `/` |
| `--since <DATE>` | Only rounds billed on or after DATE (`YYYY`, `YYYY-MM` or `YYYY-MM-DD`) |
| `--before <DATE>` | Only rounds billed before DATE (`YYYY`, `YYYY-MM` or `YYYY-MM-DD`) |
| `--json` | Print a JSON object instead of the table |

The table has one row per period and model, a TOTAL row for each period, and a grand TOTAL row. Models with no known price show `-` under COST. The JSON output carries the model rows under `rows` and the per-period sums under `subtotals`.

Rounds are recorded in a ledger beside each session, so a round counts toward the period it was billed in and keeps the model it ran on. A session that crossed a month boundary splits across both months.

Sessions written before that ledger existed recorded no rounds. Those count entirely toward the period they began in, and one without a per-model breakdown prices its whole total against the model it recorded.

### `maki mcp`

```bash
maki mcp auth <server>     # OAuth for an HTTP MCP server
maki mcp logout <server>   # drop stored tokens
```

Server names come from your [MCP config](/docs/mcp/). On a machine without a browser, `auth` prints a URL you open elsewhere and paste back.

### `maki update` / `maki rollback`

```bash
maki update            # install latest release
maki update -y         # skip confirmation
maki update --no-color
maki rollback          # previous version
```

Uses the same install locations as the install scripts.

Packagers can turn both commands off, along with the startup check for a new version, by setting `MAKI_DISABLE_UPDATE` at build time to anything but empty or `0`. They then exit with an error that points to the package manager.

```bash
MAKI_DISABLE_UPDATE=1 cargo build --release
```

### `maki acp`

```bash
maki acp
maki acp -m anthropic/claude-sonnet-4-6
maki acp --yolo
maki --no-jit acp
maki --append-system-prompt "..." acp
```

Starts an [ACP](/docs/acp/) server on stdio for editors like Zed. Subcommand flags are only `-m` / `--model`, `--yolo` and `--attach`. Global flags like `--no-jit` must come before the subcommand.

`maki acp --attach` runs the editor's sessions in this machine's [`maki serve`](/docs/remote/#editors), started if need be, so they outlive the editor. It refuses `-m` and `--yolo`.

### `maki serve`

```bash
maki serve                      # start the daemon in the background
maki serve --foreground         # run it here, for a service manager
maki serve status
maki serve stop [--drain]
maki serve restart [--drain]
```

Keeps sessions running with no client attached, one worker per project folder. Clients start it when it is not running. `--drain` lets every run finish first. See [Remote Sessions](/docs/remote/#start-the-daemon), and [Configuration](/docs/configuration/#serve) for the socket and the idle timeout.

### `maki attach`

```bash
maki attach                     # sessions of this machine's daemon
maki attach devbox              # every session of the daemon on devbox, over ssh
maki attach devbox:/srv/app     # the sessions of one folder there
maki attach unix:/path/to/sock  # the daemon behind that socket
maki attach --json
maki attach --stdio             # the bridge --remote runs over ssh
```

Lists live and stored sessions, newest first, marked as in `maki session list`, `[needs input]` included. `--stdio` carries the session API between stdio and this machine's daemon, starting it if need be, and prints nothing else. `ssh host maki attach --stdio` is what `--remote host` runs. See [Remote Sessions](/docs/remote/#list-sessions).

### `maki index`

```bash
maki index path/to/file.rs
```

Runs the `index` tool on a file and prints the skeleton, so you can see what the agent will get before a session. Builtin plugins always load here; `--no-plugins` only skips user `init.lua`.

### `maki prompt`

```bash
maki prompt                  # rendered system prompt (default: system variant)
maki prompt research
maki prompt general
maki prompt --plan           # system prompt + plan-mode reminder (system only)
maki prompt --tools          # tool definitions as JSON
maki prompt --tools --names  # tool names only, one per line
maki --append-system-prompt "..." prompt   # preview with appended text
```

Debug helper for inspecting the prompt and tool surface the agent sees. `--plan` works only on the system variant. The system prompt flags also need the system variant, without `--tools`.

### `maki migrate`

```bash
maki migrate xdg
maki migrate providers
```

`xdg` moves `~/.maki/` into the platform directories. Maki already does this on startup, so you only need it for a symlinked `~/.maki/` or to retry a move that failed. See [Configuration](/docs/configuration/#moving-from-maki).

`providers` lists the old provider scripts that no Lua plugin replaces yet, and prints a prompt that asks a coding agent to port them. The prompt goes to stdout, so `maki "$(maki migrate providers)"` starts maki on it. See [Migrating from provider scripts](/docs/providers/#migrating-from-provider-scripts).

### `maki trust`

```bash
maki trust add [PATH]
maki trust add [PATH] --yes
maki trust remove [PATH]
maki trust list
```

Records whether a folder's `.maki` configuration may load. `PATH` defaults to
the current directory, `--yes` skips the confirmation, and `list` shows trusted
and rejected folders. See [Folder Trust](/docs/folder-trust/) for what is gated
and for the `--trust` flag that grants trust for a single run.

## Everyday examples

```bash
# TUI on a project
cd ~/code/my-app && maki

# One-shot with YOLO and a model pin
maki -p --yolo -m anthropic/claude-sonnet-4-6 "summarize the architecture"

# Resume yesterday's session
maki --continue

# List models, then log in
maki models
maki auth login

# Inspect tools without starting a session
maki prompt --tools --names
```

For JSON / stream-json output, stdin prompts, and SDK wire mode, see [Headless Mode](/docs/headless/).
