+++
title = "Headless Mode"
weight = 21
[extra]
group = "Guides"
+++

# Headless Mode

Run Maki non-interactively with `--print` / `-p`. Useful for scripts, CI, and automation.

```bash
maki "explain this codebase" --print
```

Pipe via stdin:

```bash
echo "list all TODO comments" | maki -p
```

If you pass a prompt as an argument, Maki does not read stdin. To send both, pipe
both, as in the [examples](#examples).

## Permissions

Nobody can answer a permission prompt in a `--print` run, so a call that would
ask is denied and the run goes on without it. Add
[allow rules](/docs/permissions/#toml-configuration) for what the run needs, or
pass `--yolo` in a container or another place where it can do no harm.

A project's `.maki` directory is skipped with a warning on stderr until you
[trust the folder](/docs/folder-trust/). In a container, pass `--trust` to load it for that run.

## Output Formats

| Format | Description |
|--------|-------------|
| `text` | Raw response only (default) |
| `json` | Single JSON object with metadata |
| `stream-json` | JSONL stream, one event per line |

```bash
maki "fix the tests" --print --output-format json
```

JSON output includes `type`, `subtype`, `is_error`, `duration_ms`, `num_turns`, `result`, `stop_reason`, `session_id`, `total_cost_usd`, and `usage`.

| `subtype` | When |
|-----------|------|
| `success` | The run finished |
| `error_during_execution` | The run failed or was cancelled, or a plugin dropped the prompt |
| `error_max_turns` | `--max-turns` stopped the run |
| `error_max_budget_usd` | `--max-budget-usd` stopped the run |

Every subtype except `success` sets `"is_error":true`. After a provider error,
`result` holds the error message and `stop_reason` is `null`.

`usage` and `total_cost_usd` cover the whole run. `input_tokens` is often near
zero, because later turns read the prompt from cache and count it under
`cache_read_input_tokens`.

`--verbose` turns the `json` output into an array with every message of the run,
the result last. `stream-json` always has them, and `text` ignores the flag.

### Exit codes

| Code | Meaning |
|------|---------|
| 0 | The run finished |
| 1 | The run failed, was cut by `--max-turns` or `--max-budget-usd`, or could not start. Also when the output cannot be written, or when the reader of `stream-json` goes away during the run |
| 130, 143 | [Stopped by a signal](#stopping-a-run) |

SDK mode exits with 0 even after a failed message, so check `is_error` in each
result.

If the reader of `stream-json` goes away, as in
`maki -p --output-format stream-json "..." | head -1`, Maki stops the run at the next
line it cannot write, saves the session and exits with 1. The error on stderr names
the session. `text` and `json` print only at the end, so there the run is complete, and
the exit code is the same as with a reader.

## Slash Commands

A prompt that starts with `/compact`, a
[custom command](/docs/commands/#custom-commands) or an
[MCP prompt](/docs/mcp/#prompts) runs that command, as in the TUI. So
`maki -p -c /compact` compacts the latest session in this directory. Any other
leading `/word`, such as `/model`, reaches the model as plain text.

## Sessions

A `--print` run stores its session, so `maki session list` shows it and the next
run can resume it with `-c` or `-r <id>`. `text` output prints `session: <id>`
on stderr to keep stdout clean for pipes. `json` and `stream-json` return it as
`session_id`.

Maki saves while the run goes on, several times a second, and when it ends. A run that
dies before the model's first answer stores nothing. If a save fails, for example on a full disk,
Maki tries again for up to 30 seconds at the end. The exit code does not change,
so look for `maki: failed to save session <id>` on stderr before a script resumes
with `-c`.

A resumed run uses your current model, or the one `-m` names. A thinking level
picked with `/thinking` stays with the session.

To choose the id yourself, pass `--session-id <ID>` with an id that is not taken.
To build on a session that exists:

| Goal | Flags |
|------|-------|
| Continue it in place | `-r <id>` |
| Copy its history under a generated id | `-r <id> --fork-session` |
| Copy its history under an id you choose | `-r <old> --session-id <new>` |

A copy belongs to the directory you run it in, so `maki -c` there continues the
copy.

### One process per session

Only one Maki process can have a session open. A second one that resumes it with `-c` or `-r` exits before it sends any request, and the error names the process that has it. Pass `--fork-session` to work on a copy instead.

Some network filesystems, such as some NFS mounts, have no file locks. There Maki only logs a warning, and two runs can overwrite each other's turns.

## Background Tasks

By default, `--print` and SDK mode wait for every tool call to finish, even one with `background = true`. Otherwise a dev server the model moved to the background would hold up a CI job, and an SDK client would read a turn as finished while its subagents still run.

Pass `--background-timeout <SECS>` to allow [background tasks](/docs/background-tasks/). Maki then waits up to that long for them after the run ends:

| Mode | When a task finishes |
|------|----------------------|
| `--print` | Its result starts a new turn. The final result counts all turns, but holds only the text of the last one |
| SDK, stdin open | Its result goes to the model with your next message |
| SDK, stdin closed | Its result starts a new turn, which sends a result of its own |

If the time runs out, Maki stops the remaining tasks and warns on stderr. Their results are lost.

The stream has two extra messages:

```json
{"type":"system","subtype":"notice","text":"Background bash finished: cargo test","session_id":"..."}
{"type":"system","subtype":"background_usage","total_cost_usd":0.12,"usage":{"input_tokens":5300,"output_tokens":800,...},"session_id":"..."}
```

- `notice` says which task started the next turn, or why a `set_model` during a run failed.
- `background_usage` comes last in SDK mode, when tasks spent money after the last result. Add its `total_cost_usd` to the sum of the results for the full bill. `--print` includes that spend in its final result.

## Subagents

Parallel subagents interleave their messages in `--verbose`, `stream-json` and SDK output. Claude Code's task messages tell them apart:

| `subtype` | Sent |
|-----------|------|
| `task_started` | Right before the subagent's first message |
| `task_progress` | After each of its turns that called tools |
| `task_notification` | Once, when it ends |

```json
{"type":"system","subtype":"task_started","task_id":"toolu_01...","tool_use_id":"toolu_01...","description":"Find the auth middleware","task_type":"local_agent","prompt":"...","session_id":"..."}
{"type":"system","subtype":"task_progress","task_id":"toolu_01...","tool_use_id":"toolu_01...","description":"Find the auth middleware","usage":{"total_tokens":52470,"tool_uses":2,"duration_ms":4314},"last_tool_name":"Read","session_id":"..."}
{"type":"system","subtype":"task_notification","task_id":"toolu_01...","tool_use_id":"toolu_01...","status":"completed","output_file":"","summary":"Auth is checked in src/auth.rs","usage":{...},"session_id":"..."}
```

`task_id` and `tool_use_id` are the same id, and every message of the subagent carries it as `parent_tool_use_id`. A nested subagent counts as part of the top-level one above it.

| `status` | When | `summary` |
|----------|------|-----------|
| `completed` | The call succeeded | Its result |
| `failed` | The call failed | The error |
| `stopped` | It was stopped or cancelled, or the run ended first | The reason |

`output_file` is always empty, because Maki keeps subagent transcripts in the session.

## Stopping a Run

`Ctrl+C` (SIGINT) or SIGTERM stops a `--print` or SDK run cleanly. Maki cancels the turn, stops background tasks and the processes its tools started, and still sends the result. It holds what the turn produced so far, with `"is_error":true`. `--print` also sets `"stop_reason":"cancelled"`.

The exit code is 130 after SIGINT and 143 after SIGTERM. A second signal exits at once and can leave processes running.

To go on, run Maki again with `-c` or `-r <id>` and a prompt such as `continue`. The model can also [resume a subagent](/docs/context/#resume-a-subagent) that was cut.

After SIGKILL, a crash or a second signal, the session holds the turn up to its last save, but the model does not know which subagent to resume. Put its id in your prompt. It is the `task_id` of the [`task_started`](#subagents) message.

## On Another Machine

Run Maki there over ssh, with the prompt on stdin:

```bash
echo "run the tests and fix what fails" | ssh devbox 'cd /srv/app && maki -p'
```

- Without the `cd`, the run starts in your home folder.
- A non-interactive ssh does not read `~/.profile`. API keys exported only there are missing, and so is a `PATH` set there. If ssh does not find `maki`, write `~/.local/bin/maki`, where the installer puts it. Put the keys in `~/.config/maki/.env` on the host, or sign in there with `maki auth login`.
- When the connection ends, by `Ctrl+C` or a dropped link, the output is lost and the run can stop halfway. Start a long run in `tmux` or as a service on the host.

To work in a session on another machine yourself, open [the TUI on it](/docs/remote/).

## Claude Code Compatibility

Maki's `--print` is a drop-in replacement for Claude Code:

```bash
# Before
claude "fix the bug" --print --output-format json

# After
maki "fix the bug" --print --output-format json
```

The JSON fields, `--output-format` options and `--verbose` work the same. Two things differ:

- Maki accepts [some flags](/docs/cli/#ignored-claude-code-flags) but ignores them, such as `--mcp-config` and `--json-schema`.
- `--allowed-tools` chooses which tools exist. It does not [approve](#permissions) them.

## SDK / Stream Mode

For tools like Conductor, Windsurf, or custom orchestrators that speak the Claude Code SDK wire protocol, use `--input-format stream-json`:

```bash
maki --print --input-format stream-json
```

Messages go both ways over stdio, one JSON object per line:

```
your orchestrator                     maki --print --input-format stream-json
        │                                             │
        │  {"type":"user",...}            (stdin)     │
        ├─────────────────────────────────────────────►
        │                                             │
        ◄─────────────────────────────────────────────┤
        │  system / assistant / stream_event / result │
        │  one JSON object per line       (stdout)    │
```

Maki reads `user`, `control_request`, `control_response` and `control_cancel_request` messages, and answers in the Claude Code SDK format.

- **Messages:** results come in the order you sent the messages. A `user` message sent during a run, in the same mode, joins that run after its current turn, and one result answers both.
- **Commands:** `init` lists the [slash commands](#slash-commands) of the session in `slash_commands`.
- **Control requests:** `initialize`, `interrupt`, `set_permission_mode` and `set_model` work, others get an error response. A `set_model` during a run counts from its next turn, or from the next run if the new model is of another provider, or differs in its tools or in whether it can think. If Maki cannot connect to that model during the run, the session keeps its old one and sends a [`notice`](#background-tasks). `hooks` and `agents` in `initialize` are ignored.
- **Permissions:** Maki sends a `can_use_tool` control request and waits for your answer. Once stdin closes, it denies every call that needs one.
- **Interrupt:** `interrupt` cancels every message sent before it, queued ones included. Each still gets a result with subtype `error_during_execution`, except one that joined a run, which shares that run's result.
- **Plugin compactions:** a compaction that a plugin [requests](/docs/lua-api/#maki-session-request_compact) sends no result. Its cost is part of the next result or of [`background_usage`](#background-tasks).

SDK mode can also run in [plan mode](/docs/cli/#permission-modes-sdk). One-shot `--print` always runs in build mode.

For SDK-only flags, see the [CLI flag matrix](/docs/cli/#flags-by-run-path).

### Quick example

```bash
echo '{"type":"user","message":{"content":"explain this repo"}}' \
  | maki --print --input-format stream-json --max-turns 3
```

## Examples

Pipe compiler errors back for a fix:

```bash
{ echo "Fix these compiler errors."; cargo build 2>&1; } | maki -p --yolo
```

Generate a changelog from recent commits:

```bash
{ echo "Write a user-facing changelog grouped by: Added, Changed, Fixed. Skip chores."
  git log --oneline v1.2.0..HEAD; } | maki -p
```

Automated PR summaries in CI:

```bash
SUMMARY=$({ echo "Write a 2-3 sentence summary of this diff for a PR description."
  git diff main..HEAD; } | maki -p)
gh pr edit --body "$SUMMARY"
```

Migrate an API across many files:

```bash
grep -rl 'old_api_call' src/ | while read file; do
  maki "In $file, migrate old_api_call() to new_api_call(). \
    Keep behavior identical." -p --yolo --allowed-tools Read,Edit
done
```

Cost tracking:

```bash
maki "refactor the database layer" -p --output-format json | jq '.total_cost_usd'
```
