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

A prompt argument or piped stdin becomes the first message in the TUI. With `--print`, Maki runs it without the TUI and exits when done. If you give both, Maki ignores stdin.

## Flags by run path

| Flag | TUI | `--print` | SDK (`stream-json`) |
|------|-----|-----------|---------------------|
| `-m` / `--model` | yes | yes | yes |
| `--yolo` | yes | yes | yes (or `--permission-mode bypassPermissions`) |
| `--trust` | yes | yes | yes |
| `--no-plugins` / `--no-commands` / `--no-jit` | yes | yes | yes |
| `--allowed-tools` / `--disallowed-tools` | yes | yes | yes |
| `-c` / `--continue`, `-r` / `--resume` | yes | yes | yes |
| `--exit-on-done` | yes | n/a (always exits) | n/a |
| `--background-timeout` | with `--exit-on-done` | yes | yes |
| `--image` | error (use Ctrl+V paste) | yes | error (send images over the wire protocol) |
| `--verbose`, `--output-format` | no | yes | stream only |
| `--system-prompt`, `--append-system-prompt` | yes | yes | yes |
| `--session-id`, `--fork-session` | yes | yes | yes |
| `--max-turns`, `--max-budget-usd` | error | yes | yes |
| `--permission-mode` | error | error | yes |
| `--include-partial-messages` | no | no | yes |
| `--remote` | yes (preview) | error | error |

`no` means the flag is ignored. `error` means Maki exits before the run starts.

### Shared flags (detail)

| Flag | Description |
|------|-------------|
| `-p`, `--print` | Non-interactive run. See [Headless Mode](/docs/headless/) |
| `--image <PATH>` | Attach an image in `--print` mode (repeatable). Paths must be png, jpeg, gif, or webp |
| `-m`, `--model <SPEC>` | Model as `provider/model-id`. Default: the last used model if it is still available, then `provider.default_model` from the config, then the first provider Maki finds |
| `--verbose` | Add every message of the run to `--print --output-format json` |
| `-c`, `--continue` | Go on with the last session of this directory, the one you opened or ran last. If Maki cannot read it, it starts a new one and the TUI says why |
| `-r`, `--resume [ID]` | Resume a session by ID, or pick one from a list when you give no ID (aliases: `-s`, `--session`). `--print` and `--fork-session` need the ID |
| `--output-format <text\|json\|stream-json>` | Output shape for `--print` (default `text`) |
| `--input-format <text\|stream-json>` | With `--print`, `stream-json` enters SDK mode |
| `--no-commands` | Skip custom commands from `.maki/commands`, `.claude/commands`, etc. |
| `--no-plugins` | Skip user `init.lua` (global and project). Builtin plugins still load, so tools and the default keymap work |
| `--no-jit` | Run plugin Lua on the interpreter with full debug info |
| `--yolo` | Skip permission prompts on gated tools (alias: `--dangerously-skip-permissions`). Deny rules still apply |
| `--trust` | Load the project's `.maki` config for this run without asking, recording no decision. See [Folder Trust](/docs/folder-trust/#containers-and-ci) |
| `--exit-on-done` | Exit the TUI when the agent finishes, for automation. Waits for background tasks, up to `--background-timeout` |
| `--background-timeout <SECS>` | How long a run waits for [background tasks](/docs/background-tasks/#headless-sdk-and-acp) after it ends, at most a week. Default: `600` with `--exit-on-done`, and no background tasks in `--print` and SDK mode. `0` turns them off in ACP too |
| `--allowed-tools <LIST>` | Comma-separated [tool names](#tool-name-lists) to keep |
| `--disallowed-tools <LIST>` | Comma-separated [tool names](#tool-name-lists) to remove |
| `--session-id <ID>` | Store the session under an id you choose. Fails if the id is taken |
| `--fork-session` | With `-c` or `-r <id>`, work on a copy and leave the original untouched. See [Sessions](/docs/headless/#sessions) |
| `--max-turns <N>` | Cap agent turns (`--print` and SDK) |
| `--max-budget-usd <USD>` | Stop once this run has spent this much, subagents included (`--print` and SDK). The request that crosses the cap still finishes. Spend from before a resume does not count, and neither do models Maki has no price for or [background sessions](/docs/lua-api/#maki-agent-session) of plugins |
| `--system-prompt <TEXT>` | Replace the main agent's whole system prompt, project instructions included. Subagents keep their own |
| `--append-system-prompt <TEXT>` | Add text to the end of the main agent's system prompt. Subagents do not get it, so put text they need in `AGENTS.local.md` |
| `--permission-mode <MODE>` | SDK: `default`, `acceptEdits`, `plan`, or `bypassPermissions` |
| `--include-partial-messages` | Stream partial deltas in SDK mode |
| `--remote [TARGET]` | Open the TUI on a session that runs in the [background](/docs/remote/): `host[:folder]` over ssh, `docker://name[/folder]` or `podman://` in a [container](/docs/remote/#containers), `maki://host[:port][/folder]` on a [port](/docs/remote/#a-port-preview), or `local[:folder]` on this machine. Without a target it is the last one. A script [runs `maki -p` over ssh](/docs/headless/#on-another-machine) instead |

### Resume a session

- `-r <id>` in another directory moves the session there.
- The system prompt flags are not stored, so pass them again. Other text, or none, rebuilds the prompt and [starts the cache over](/docs/context/#one-prompt-per-session).
- In the TUI, prompts that were still queued wait in the input box until you press Enter, also after `/reload` and in a session you open from `/sessions`. Their images are gone, so attach them again. With `--exit-on-done` Maki sends them itself.

### Tool name lists

`--allowed-tools` and `--disallowed-tools` take built-in tool names, in Claude Code style (`Read,Edit,Bash`) or snake_case (`read,edit,bash`). They choose which tools the model gets. [Permission rules](/docs/permissions/) still apply to those tools.

- `--allowed-tools` removes every other built-in and plugin tool. An unknown name is an error that lists the valid ones.
- `--disallowed-tools` skips unknown names without a warning, so check the spelling.
- Write `multiedit`, `webfetch` and `websearch` in lowercase. `MultiEdit`, `WebFetch` and `WebSearch` are unknown names.
- MCP tools stay available with both flags. Block them with [deny rules](/docs/permissions/#mcp-tool-permissions).
- A tool that is disabled in the config stays off even when you allow it here.

### Permission modes (SDK)

| Mode | Effect |
|------|--------|
| `default` | Normal permission prompts |
| `acceptEdits` | Same as `default`, accepted for Claude Code compatibility |
| `plan` | Plan mode, with the plan file in the state directory, as in the TUI |
| `bypassPermissions` | Allow each call that would prompt, without asking the client or saving a rule. The default with `--yolo` |

If both `--yolo` and `--permission-mode` are set, the mode wins. An unknown mode prints a warning and falls back to `default`.

### Ignored Claude Code flags

Maki accepts these flags so existing scripts keep running, but they do nothing: `--add-dir`, `--betas`, `--effort`, `--fallback-model`, `--include-hook-events`, `--json-schema`, `--max-thinking-tokens`, `--mcp-config`, `--setting-sources`, `--settings`, `--strict-mcp-config`, `--thinking`, `--thinking-display` and `--tools`. Only SDK mode prints a warning.

## Subcommands

A command whose reader goes away, as in `maki session list | head -1`, still does its work
and exits with 0. If its output is lost for another reason, like a full disk, it exits
with 1. `maki -p` with `stream-json` [stops its run](/docs/headless/#exit-codes) instead.

### `maki auth`

```bash
maki auth login [provider]   # interactive picker if omitted
maki auth logout <provider>
maki auth status
```

`login` stores credentials under the state directory and can write plan / base URL choices into `providers.toml` (see [Configuration](/docs/configuration/#directory-layout) for the platform path). OpenAI and Copilot have dedicated flows, and other providers prompt for a key (and a plan when the provider has more than one). Custom providers can be created from the interactive picker.

`status` shows each provider as configured (key on disk), env-only, or missing.

### `maki models`

```bash
maki models
maki models --refresh    # refetch the models.dev catalog
```

Prints one spec per line, and warnings on stderr.

Prices, context windows and the models of many providers come from the models.dev catalog, which Maki caches for 24 hours. `--refresh` fetches it again. If that fails, the list still prints from the old cache and the command exits non-zero.

### `maki session`

```bash
maki session list            # sessions of this directory, newest first
maki session list --global   # sessions from all projects
maki session list --json     # JSON array for scripts
maki session delete <id>     # asks first, -f skips
maki session export <id>     # JSON transcript to stdout
maki session import [FILE|-] # store a transcript, print the new id
```

Resume a listed session with `maki -r <id>`. In the TUI, `/sessions` (`Ctrl+P`) shows the same list, and `Ctrl+D` deletes.

`delete` also removes the session's archives. It fails while another maki has the session open. In a script, pass `-f`, because without a terminal to confirm on it refuses.

#### Export and import

`export` prints the session as one JSON document. If another maki has the session open, you get the last saved state. The document holds everything the model saw, tool output included, so check it for secrets before you share it.

`import` reads a document from a file, or from stdin when the file is omitted or `-`. It stores a new session in the current directory's project and prints only the new id on stdout, so `id=$(maki session import < file.json)` works.

On failure, `import` stores nothing and exits non-zero. The error names the place, such as `messages[12].content[2]`, counted from 0.

Only `messages` is required:

| Field | Meaning |
|-------|---------|
| `messages` | The conversation, in the shape [`maki.session.messages`](/docs/lua-api/#maki-session-messages) returns |
| `format` | Version of the document format, currently `1` |
| `model` | Model spec. Import does not check it. If it is missing or not available here, the session opens on the default model |
| `mode` | `build` or `plan` |
| `thinking` | Thinking setting, spelled as in `/thinking` |
| `fast` | Fast mode on or off. Off when missing |
| `title` | Session title. Generated from the conversation when missing |
| `facts` | The date, working directory, model, instructions and hints the model was last told. After an import, the model is told what changed |

Import does not take everything over:

- Thinking blocks are dropped, because they only work with the original system prompt.
- Top-level fields it does not know are dropped, so keep your own metadata outside the document.
- Tool calls without a result at the end, and results without a call, are repaired as on resume.
- A content block with no `type`, or a known type that does not parse, fails the import. A block of an unknown type is kept.

#### Move a session

To continue a session on another machine, export it and import the file there:

```bash
maki session export <id> > session.json
scp session.json server:
ssh -t server 'cd ~/code/my-app && id=$(maki session import ~/session.json) && maki -r "$id"'
```

The session gets a new id and belongs to the directory you import it in. Its next run tells the model the new working directory and date.

A plugin can do the same with [`maki.session.export`](/docs/lua-api/#maki-session-export) and [`maki.session.new`](/docs/lua-api/#maki-session-new).

### `maki usage`

```bash
maki usage                     # monthly table for the current project
maki usage --by week --global  # weekly table across all projects
maki usage --model sonnet      # only models whose spec contains "sonnet"
maki usage --since 2026-10-01  # only usage from October on
maki usage --json              # machine-readable JSON
```

Reports token usage and cost per model for the sessions of this machine. A [remote session](/docs/remote/) is recorded on its host, so run `maki usage` there.

| Flag | Effect |
|------|--------|
| `--by <day\|week\|month\|year>` | Bucket size, default `month` |
| `-g`, `--global` | All projects instead of the current one |
| `--project <DIR>` | One specific project directory. Conflicts with `--global` |
| `--model <SUBSTR>` | Keep model specs containing this substring, case-insensitive |
| `--provider <PROVIDER>` | Keep models from this provider, the part before the first `/` |
| `--since <DATE>` | Only usage on or after DATE (`YYYY`, `YYYY-MM` or `YYYY-MM-DD`) |
| `--before <DATE>` | Only usage before DATE, in the same formats |
| `--json` | Print a JSON object instead of the table |

Models with no known price show `-` under COST. In the JSON output, `rows` holds the usage per model and `subtotals` the sum per period.

Each model request counts toward the day it ran and the model it ran on, so one session can show up in several periods. Deleted sessions still count.

Maki 0.8.2 and older did not record the date of each request. That usage counts toward the day its session started.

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

`maki acp --attach` runs the editor's sessions in [background hosts](/docs/remote/#editors), started if need be, so they outlive the editor. It [refuses](/docs/acp/#flags) flags that would not reach a host, like `-m` and `--yolo`.

### `maki serve`

```bash
maki serve status      # the hosts that run, and whether they work
maki serve stop        # stop all of them
maki serve stop [DIR]  # stop the host of one folder

maki serve --listen <ADDR[:PORT]>  # let other machines in on a port (preview)
maki serve secret                  # show the secret they need
maki serve secret --new            # make a new one, which revokes the old one
```

A host keeps the sessions of one folder running with no client attached. `--remote` and `maki acp --attach` start it, and it ends 30 minutes after it was last needed. `stop` saves every session and cuts off runs. See [Remote Sessions](/docs/remote/#hosts).

Whoever has the secret can run commands as you. See [A port](/docs/remote/#a-port-preview).

### `maki index`

```bash
maki index path/to/file.rs
```

Runs the `index` tool on a file and prints the skeleton, so you can see what the agent will get before a session. Builtin plugins always load here, and `--no-plugins` only skips user `init.lua`.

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

For JSON output, stdin prompts and the SDK wire format, see [Headless Mode](/docs/headless/).

## Resume after a terminal restart

If the terminal closes during a run, or a SIGTERM ends Maki, the run stops as it does when you quit. The answer so far and its cost are saved, and `maki -c` in the same directory opens the session again.

Some terminals can reopen your session after the terminal itself restarts. They need to support the [Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume) (OSC 7577). tmux, GNU screen and Zellij do not.

Maki has nothing to configure. The terminal runs `maki -r <id>` in the same directory and keeps `--allowed-tools` and `--disallowed-tools`. All other flags are lost, so a session started with `--yolo` asks for permission again, and one with its own system prompt comes back with the default prompt.

Rex also needs a [resume rule](https://www.superlogical.com/rex/docs/customize/resume-rules) in its config:

```lua
rex.set("resume.trust.maki", {
  command = { "maki", "-r", rex.match.id },
  flags = {
    ["--allowed-tools"] = { "keep", values = 1 },
    ["--disallowed-tools"] = { "keep", values = 1 },
    ["--yolo"] = "drop",
    ["-c"] = "drop",
    ["-m"] = { "drop", values = 1 },
  },
})
```

Rex does not resume a Maki that was started with a flag missing from this list, so add the ones you use as `"drop"`.
