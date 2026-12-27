+++
title = "Headless Mode"
weight = 21
[extra]
group = "Guides"
+++

# Headless Mode

Run Maki non-interactively with `--print` / `-p`, for scripts and CI.

```bash
maki "explain this codebase" --print
```

Pipe via stdin:

```bash
echo "list all TODO comments" | maki -p
```

A headless run never asks about [folder trust](/docs/folder-trust/), so a
project `.maki` directory it has no stored answer for is skipped and reported on
standard error. In a container, add `--trust` to load it for that run.

## Output Formats

| Format | Description |
|--------|-------------|
| `text` | Raw response only (default) |
| `json` | Single JSON object with metadata |
| `stream-json` | JSONL stream, one event per line |

```bash
maki "fix the tests" --print --output-format json
```

JSON output includes `type`, `subtype`, `is_error`, `duration_ms`, `num_turns`, `result`, `stop_reason`, `session_id`, `total_cost_usd`, and `usage`. `result` is the text of the last turn.

| `subtype` | When |
|-----------|------|
| `success` | The run finished |
| `error_during_execution` | The provider failed, the run was cancelled, or the prompt never ran, for example because a plugin dropped it |
| `error_max_turns` | `--max-turns` stopped the run |
| `error_max_budget_usd` | `--max-budget-usd` stopped the run |

Every subtype except `success` sets `"is_error":true`. After a provider error, `result` holds the error message and `stop_reason` is `null`.

`usage` totals the whole run rather than the last turn. On a multi-turn run
`input_tokens` is near zero and `cache_read_input_tokens` carries the volume,
because every turn after the first reads the prompt from cache.

Add `--verbose` to include full turn-by-turn messages in the output.

The exit code is 0 when the run succeeds and 1 when it ends with
`"is_error":true`, in every output format. A run [stopped by a
signal](#stopping-a-run) has its own exit codes.

## Sessions

A `--print` run stores its session, so `maki session list` shows it and the next
run can resume it with `-c` or `-r <id>`. Only `text` output prints
`session: <id>`, on stderr so stdout stays clean for pipes. `json` and
`stream-json` carry it as `session_id` instead.

Maki saves about once a second and when a run ends, so a run that dies can lose
about the last second. One that dies before the model's first answer stores
nothing. The session holds tool outputs, subagents and cost by model too, so you
can open it in the TUI. There a call that moved to the background shows its
result as a later message, not on the call.

A save that fails, for example on a full disk, is tried again. A session that ends
waits up to 30 seconds for its last save. If that is not done by then, Maki prints
`maki: failed to save session <id>` on stderr. The exit code ignores save
failures, so check stderr before a script resumes with `-c`.

A thinking level picked with `/thinking` stays with its session, so a resume with
`--print`, the SDK or ACP uses it too. No flag overrides it.

The model does not come along: `-p` and the SDK resume a session on your current model, or on the one `-m` names. With `--remote` it [keeps its own](/docs/remote/#what-reaches-the-host).

`--session-id <ID>` picks the id up front. It fails if a session already exists
under that id. To build on a session that exists:

| Goal | Flags |
|------|-------|
| Continue it in place | `-r <id>` |
| Copy its history under a generated id | `-r <id> --fork-session` |
| Copy its history under an id you choose | `-r <old> --session-id <new>` |

A copy belongs to the directory you run it in, so `maki -c` there continues the
copy rather than the session it came from.

The `session_id` in output messages is the id string you passed, so a hex uuid
comes back as that hex uuid rather than the base58 form Maki generates.

### One process per session

Only one Maki process can have a session open, so two runs cannot overwrite
each other's turns. A second process that resumes a busy session with `-c` or
`-r` exits before it sends any request:

```
session <id> is open in another maki process (pid <pid>)
  --fork-session  work on a copy of it
  or drop -c/-r to start a new session here
```

The lock is released when the process exits, even after a crash. On a filesystem
without file locks, such as some NFS mounts, Maki logs a warning and runs
unlocked.

## Slash Commands

A prompt that starts with `/compact`, a [custom command](/docs/commands/#custom-commands) or an [MCP prompt](/docs/mcp/#prompts) runs that command, as in the TUI. So `maki -p -c /compact` compacts the latest session in this directory. Any other leading `/word`, like `/model`, reaches the model as plain text.

A command that cannot run as typed, such as an MCP prompt missing a required argument, gets an error result that holds its usage line. The prompt never reaches the model.

## Permission Prompts

`-p` has nobody to ask, so a call that would prompt is denied at once, with or without `--remote`. Give it [allow rules](/docs/permissions/) or `--yolo`.

In SDK mode a prompt goes to the client as a `can_use_tool` control request. Once stdin closes, Maki denies the open requests and every later prompt. With `--permission-mode bypassPermissions`, Maki allows each call once without asking the client. It saves no rule and does not turn on yolo, so leaving the mode brings the prompts back.

A permission prompt or question that no client in the session can show waits as [`unattended_asks`](/docs/configuration/#top-level) says: until a client that can answer it attaches, or for a set time before Maki denies it. The bundled `ask_notify` plugin can send such a prompt to [ntfy or a webhook](/docs/configuration/#plugins-ask-notify).

## Background Tasks

`--print` and SDK mode keep background moves off unless you pass `--background-timeout <SECS>`. Every call blocks until it finishes, and `background = true` runs in the foreground. With moves on, a dev server the model moved would hold a CI job for the full timeout, and a turn could end while its subagents still run, which an SDK client would read as finished work.

With the flag set, work moves as in the [TUI](/docs/background-tasks/), and Maki waits for it after the run ends:

| Mode | While background work runs |
|------|----------------------------|
| `--print` | The process stays alive and each result starts a new turn. The final result covers those turns, and `text` output prints the last turn's text. |
| SDK, stdin open | Results ride along with the next user message. No turn starts on its own, so the client gets exactly one result per message. |
| SDK, stdin closed | As `--print`, but each woken turn sends a result of its own. |

`--print` counts spend after the last turn, such as a subagent stopped mid-run, in the final `total_cost_usd` and `usage`, and in the stored session. An SDK result cannot include spend that came after it, so Maki sends that spend in one extra message before it exits, only when there is some. Add its `total_cost_usd` to the sum of the results for the full bill:

```json
{"type":"system","subtype":"background_usage","total_cost_usd":0.12,"usage":{"input_tokens":5300,"output_tokens":800,...},"session_id":"..."}
```

With `--verbose` and in SDK mode, a notice comes before each woken turn, so its messages do not run on from the last turn's. Claude Code has no such message.

```json
{"type":"system","subtype":"notice","text":"Background bash finished: cargo test","session_id":"..."}
```

The process exits once nothing is running. If `--background-timeout` runs out first, Maki stops the tasks and warns on stderr:

```
N background task result(s) never reached the model before --background-timeout ran out ...
```

No turn starts past the deadline, so the count includes results that came in during the last turn. Resuming the session reports all of them as lost.

## Subagents

Parallel subagents interleave their messages in `--verbose`, `stream-json` and SDK output. Maki tells them apart with Claude Code's task messages:

| `subtype` | Sent |
|-----------|------|
| `task_started` | Right before the subagent's first message |
| `task_progress` | After each of its turns that called tools |
| `task_notification` | Once, when it ends. It comes right before the result of the call that opened the subagent, or for a call moved to the [background](/docs/background-tasks/), as soon as the subagent ends |

```json
{"type":"system","subtype":"task_started","task_id":"toolu_01...","tool_use_id":"toolu_01...","description":"Find the auth middleware","task_type":"local_agent","prompt":"...","session_id":"..."}
{"type":"system","subtype":"task_progress","task_id":"toolu_01...","tool_use_id":"toolu_01...","description":"Find the auth middleware","usage":{"total_tokens":52470,"tool_uses":2,"duration_ms":4314},"last_tool_name":"Read","session_id":"..."}
{"type":"system","subtype":"task_notification","task_id":"toolu_01...","tool_use_id":"toolu_01...","status":"completed","output_file":"","summary":"Auth is checked in src/auth.rs","usage":{...},"session_id":"..."}
```

`task_id` and `tool_use_id` hold the same id: the `task` call's id, or a separate id when another call such as `batch` opened the subagent. Each message of the subagent has `parent_tool_use_id` set to it. A nested subagent counts as part of the top-level task above it, for its messages and its `usage`.

`status` and `summary` come from the result of the call that ran the subagent:

| `status` | When | `summary` |
|----------|------|-----------|
| `completed` | The call succeeded | Its result |
| `failed` | The call failed | The error |
| `stopped` | A stop or cancel cut it, or the output ended first | The reason |

A plugin that runs its own subagents sets these by passing its tool result to [`Session:close()`](/docs/lua-api/#Session-close). Without one, the subagent reads as `completed` with an empty summary.

`output_file` is always empty. Maki keeps subagent transcripts in the session.

## Stopping a Run

`Ctrl+C` (SIGINT) or SIGTERM stops a `--print` or SDK run without leaving work behind. Maki cancels the turn in flight, stops the background tasks, and kills the processes its tools started. It then sends the result as usual. If a turn was running, the result holds what that turn produced so far, with subtype `error_during_execution` and `"stop_reason":"cancelled"`. The cut turn still shows as an assistant message in `--verbose`, `stream-json` and SDK output, and its spend counts in `total_cost_usd`. Results that never reached the model get the same warning as a timeout, ending in `before the session stopped`.

The exit code is 130 after SIGINT and 143 after SIGTERM, as a shell reports a process the signal killed. A second signal exits at once, without stopping the work.

A subagent cut with the turn can go on in a later run. Its error is saved in the session with the resume id, so run Maki again with `-r <id>` or `-c` and a prompt such as `continue`. See [Resume a subagent](/docs/context/#resume-a-subagent).

After SIGKILL, a crash or a second signal, the session holds the running turn up to its last save, but a subagent's call comes back without the subagent's own error and its resume id, so the model does not know the id. Put it in your prompt: it is the `task_id` of the subagent's [`task_started`](#subagents) message in `stream-json`. Only a run killed before the model's first answer leaves no session to resume.

In SDK mode, an `interrupt` control request cancels every message sent before it, queued ones included. Each still gets an `error_during_execution` result, except one that joined a run, which shares that run's result.

## Running on Another Machine

`--remote` runs `--print` or SDK mode in a [`maki serve`](/docs/remote/) daemon, on this machine or over ssh, with the same output:

```bash
maki -p --remote devbox:/srv/app "run the tests and fix what fails"
```

The run goes on in the daemon when the link drops, and the client catches up once it is back. The host's config runs the session, so flags like `--max-turns` and `--system-prompt` are refused. See [Remote Sessions](/docs/remote/#run-headless-on-a-host).

A folder the host has not trusted ends the run at once with an `error_during_execution` result that names it, in `-p` and SDK mode alike. The run leaves no session or prompt behind on the host. Run `maki trust add` there first.

## Claude Code Compatibility

Maki's `--print` is a drop-in replacement for Claude Code:

```bash
# Before
claude "fix the bug" --print --output-format json

# After
maki "fix the bug" --print --output-format json
```

It takes the same `--output-format` and `--verbose` options and prints the same JSON fields, so scripts that parse Claude Code output keep working.

## SDK / Stream Mode

For tools like Conductor, Windsurf, or custom orchestrators that speak the Claude Code SDK wire protocol, use `--input-format stream-json`:

```bash
maki --print --input-format stream-json
```

This enters a bidirectional NDJSON loop over stdio instead of the one-shot print path:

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

Inbound messages (`user`, `control_request`, `control_response`, `control_cancel_request`) drive the agent, and outbound messages match the Claude Code SDK shape. Sessions, tools and permissions work as in the TUI.

Results come in the order you sent the messages. A `user` message sent while a run is going, in the same mode, joins that run after its current turn, and the run's one result answers both. The `init` message lists the session's commands in `slash_commands`, as does the `initialize` response. Its `apiKeySource` is `ANTHROPIC_API_KEY` when an `anthropic/` model takes its key from that variable, and `none` otherwise.

SDK-only flags (`--permission-mode`, `--include-partial-messages`, ...) are listed in the [CLI flag matrix](/docs/cli/#flags-by-run-path).

A compaction a plugin asks for with [`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact) sends no assistant message and no result. Its cost goes into the next result, or into `background_usage` when none follows. A failure arrives as a `notice`, and an `interrupt` ends it. When input ends, Maki waits up to 2 seconds for the last turn's `TurnEnd` and `TurnError` handlers, so a compaction they request still runs.

One-shot `--print` always runs in build mode. For plan mode, use the TUI or SDK `--permission-mode plan`, which keeps its plan file in the state directory as the TUI does.

### Quick example

```bash
echo '{"type":"user","message":{"content":"explain this repo"}}' \
  | maki --print --input-format stream-json --max-turns 3
```

## Examples

Pipe compiler errors back for a fix:

```bash
cargo build 2>&1 | maki "Fix these compiler errors." --print --yolo
```

Generate a changelog from recent commits:

```bash
git log --oneline v1.2.0..HEAD | maki "Write a user-facing \
  changelog grouped by: Added, Changed, Fixed. Skip chores." --print
```

Automated PR summaries in CI:

```bash
SUMMARY=$(git diff main..HEAD | maki "Write a 2-3 sentence \
  summary of this change for a PR description." --print)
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
