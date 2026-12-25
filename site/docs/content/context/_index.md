+++
title = "Context"
weight = 31
[extra]
group = "Concepts"
+++

# Context

Everything the model knows about your project passes through one context window, and every token in it costs money and attention. This page covers what Maki puts there, when, and where you should put things so they land well.

## What loads when

```
session start (paid every request)   on demand (paid when used)
──────────────────────────────────   ─────────────────────────────────
system prompt                        file contents   read / index / grep
tool definitions                     skill bodies    skill tool
instruction files (AGENTS.md, ...)   memory notes    memory tool
memory tag names                     subdir rules    first read there
skill names + descriptions           MCP tool defs   tool_search
```

The left column is the fixed overhead of every single request, so Maki keeps it small on purpose: a skill contributes one description line, memories one list of tags, a big MCP server one search tool. The bodies stay on disk until the agent asks.

## One prompt per session

Maki builds the system prompt and tool definitions once per session and sends the same bytes on every request. Providers cache by prefix, so an edit near the front makes the next request pay for the whole conversation again. On Claude models it also drops earlier thinking.

When something changes mid-session (the date, the model, plan mode, the directory after `/cd`, a new memory tag), Maki appends a short update before your next message.

A fresh prompt is built only on compaction, or for a change an update cannot carry: different tools (`/reload`, `/workflow`, a model with other capabilities) or a resume with different [`--system-prompt` or `--append-system-prompt`](/docs/cli/#shared-flags-detail) text. Such a change starts the cache over, and Maki tells you when it happens.

Claude binds each thinking block to the prompt it was written under. Accounts that enforce this reject a request whose prompt moved under earlier thinking. When that happens Maki drops all earlier thinking once, tells you, and the session goes on. Later thinking is bound to the new prompt.

A resumed session keeps its prompt across Maki upgrades, as long as the upgrade left the tools alone. Run `/compact` to pick up the new default.

A request carries at most 100 images. Past that, Maki replaces the oldest 25 with a note at once, so the cache breaks once per 25 images rather than on every one.

## Plugin prompt overrides

Plugins can replace a named prompt section or a complete template with
[`maki.api.set_prompt`](/docs/lua-api/#maki-api-set_prompt). Maki keeps its
coding defaults when no plugin replaces them.

```lua
maki.api.set_prompt({
    prompt = "system",
    slot = "conventions",
    content = "State uncertainty and cite the evidence you used.",
})

maki.api.set_prompt({
    prompt = "system",
    content = "You help analyse information.\n{{tool_usage}}\n{{instructions}}",
})
```

The first call replaces the default conventions and keeps other sections. The
second supplies the whole template. Sections, tool hints, and project
instructions appear only at explicit markers. No environment or coding
instructions are appended to a complete replacement.

| Prompt ID | Consumer |
| --- | --- |
| `system` | Main agent in the TUI, print, SDK, and ACP |
| `research`, `general` | Built-in task agents |
| `plan` | Plan entry update |

Sections are `identity`, `tone`, `objectivity`, `tool_usage`, `efficient_tools`,
`conventions`, `completion`, and `after_instructions`. A section must occur in
the selected template. A known section absent from an explicit target is
ignored with a warning. Research and general prompts also have identity and
tone sections. Omitting `prompt` in `set_prompt` targets only `system`.
Additive hints without `prompt` target all conversational prompts that contain
the section.

Use `content = ""` to remove default section text or supply an empty template.
Use [`register_prompt_hint`](/docs/lua-api/#maki-api-register_prompt_hint) to add
text to a section without replacing its default. Additive hints remain in an
included section after its default is replaced.

The alphabetically last plugin wins a replacement. Within that plugin, the
last registration wins. Unloading it restores the previous owner's value or
the built-in default. Complete templates and section overrides compose after
all registrations are resolved.

Whole templates and default section replacements take static strings.
Identity and tone also accept functions. Changed values arrive through context
updates. Unloading the last override tells the model that it no longer applies.
Changes to the date, working directory, or project instructions also use
context updates, including with a complete main template. Changing the static
system or plan replacement policy starts an announced new request frame.
A changed plan prompt applies when the agent next enters plan mode.
Side questions use the stored frame when one exists.
`--system-prompt` wins over a plugin's main template.

Prompt text does not change tool permissions, plan-mode restrictions, or
instruction-file discovery. Select tools through plugin configuration and
keep permission rules in their existing configuration.

## Instruction files

At session start Maki walks from the project git root down to the working directory (no `.git` root, only the cwd). In each directory it loads **one** project instruction file, first match wins:

| Order | File |
|------|------|
| 1 | `AGENTS.md` |
| 2 | `CLAUDE.md` |
| 3 | `.github/copilot-instructions.md` |
| 4 | `COPILOT.md` |
| 5 | `.cursorrules` |
| 6 | `.windsurfrules` |
| 7 | `.clinerules` |
| 8 | `CONVENTIONS.md` |
| 9 | `GEMINI.md` |
| 10 | `CODING_AGENT.md` |

After the match it always loads `AGENTS.local.md` from the same directory if present: that one is yours, keep it gitignored. Closer directories win on conflicts. Finally one global `~/.config/maki/AGENTS.md` for preferences that follow you across projects.

```
~/repo/AGENTS.md           loaded (root)
~/repo/AGENTS.local.md     loaded (yours, gitignored)
~/repo/api/CLAUDE.md       loaded when cwd is ~/repo/api, wins over root
~/repo/web/AGENTS.md       not loaded yet...
~/.config/maki/AGENTS.md   loaded (global)
```

That `web/AGENTS.md` is not dead weight. The first time the agent `read`s a file under a subdirectory whose instruction file was never loaded, Maki pulls it in. Monorepo rules live next to the code they govern and cost nothing until someone works there.

Put coding conventions, repo quirks, and off-limits directories in these files. Keep them short; the next section explains why.

### Your own file list

The table above is the default. `instructions.files` in the global `~/.config/maki/init.lua` replaces it, and `instructions.overrides` narrows it per checkout. Both are personal settings, so a project `init.lua` cannot set them:

```lua
maki.setup({
    -- Only load CLAUDE.md, wherever it exists:
    instructions = {
        files = { "CLAUDE.md" },
        -- Except in this checkout, where no project file loads at all:
        overrides = {
            { remote = "github.com/example/*", files = {} },
        },
    },
})
```

An empty `files` list skips every project instruction file, and `AGENTS.local.md` still loads. An `overrides` entry matches by `path` (a glob against the project root) or by `remote` (a glob against the project's git remotes, normalized to `host/path`); an entry with neither matches every project. The first matching entry wins, and one that sets no `files` still ends the search. See [configuration](/docs/configuration/#instructions).

## Four places to put knowledge

All four end up in context, but at different times and prices:

| | Loaded | Costs | Good for |
|---|--------|-------|----------|
| `AGENTS.md` | every session | every request | short rules: conventions, build commands, no-go areas |
| [Skills](/docs/skills/) | when the agent picks one | a description line until then | long playbooks: release process, plugin authoring |
| Memory | when the agent recalls a tag | tag names until then | gotchas the agent learns while working |
| [Commands](/docs/commands/) | when you type `/name` | nothing until invoked | prompts you keep retyping |

Rule of thumb: when `AGENTS.md` grows past a screen, the new material probably wants to be a skill. `AGENTS.md` is a tax on every request; a skill is a tax only on the sessions that need it.

## Pointing at a file with `@`

Naming the file saves the agent a search, which costs a tool call and a few hundred tokens. Type `@` in the chat input to open a completion popup, ranked like the `Ctrl+S` file picker:

```
> explain @maki-ui/src/app/mo
                ╭─────────────────────────────────╮
                │ maki-ui/src/app/mod.rs          │
                │ maki-ui/src/app/model.rs        │
                ╰ ↑/↓ move Enter insert Esc close ╯
```

| Key | Action |
|-----|--------|
| `↓`, `Ctrl+N` | Next row |
| `↑`, `Ctrl+P` | Previous row |
| `Enter` | Insert the highlighted path |
| `Esc` | Close the popup |

The popup takes these keys only while it is open. Otherwise `↑` and `↓` still walk the input history and `Ctrl+P` still opens `/sessions`. The characters your query matched are highlighted the way the file picker highlights them. Keep typing to narrow the list. A space ends the mention, so an email address does not open the popup. Moving the caret out of the mention closes it. With no match, `Enter` closes the popup without sending. While the agent is working, the first `Esc` only closes the popup, and after that `Esc` stops the turn as usual.

The inserted path is plain text in your message. Nothing is attached or read until the agent calls `read`.

The popup is on by default. To turn it off, set this in `init.lua`:

```lua
maki.setup({
  plugins = {
    completion = { enabled = false },
  },
})
```

On a large repository the first index walk takes a moment. The popup shows `scanning…` and fills in when the walk finishes. If the walk has not reported back after a few seconds, it shows `no matches`. Other options are under `plugins.completion` in [configuration](/docs/configuration/).

Plugins can add their own entries to the popup, such as issues after `#` or people after `@`. See [completion sources](/docs/hooks/#completion-sources).

## When the window fills

Long sessions eventually approach the model's context limit. Maki reserves a slice of the window (`agent.compaction_buffer`, default 20%) and before running out it summarizes the older turns and continues from the summary. The summary is followed by the most recent messages verbatim. `agent.compaction_keep_recent` is the token budget for that tail, counted from the newest message back. It defaults to 0, which disables the tail.

Keeping the tail gives up the cheap fork summary. A fork has to extend the last request Maki sent, and with a tail the summarized part is shorter than that request. The summary then runs as a new request with no cached discount. See [fork mode](/docs/hooks/#fork-mode) for the full conditions.

- `/compact` compacts now. `/compact keep the repro steps` steers that one summary.
- `agent.compaction_instructions` steers every summary.
- `/usage` shows where the tokens went.
- `MAKI_DISABLE_AUTOCOMPACT=1` turns off automatic compaction. `/compact` still works.

The [compaction tier](/docs/providers/) model writes the summary when one is set. Maki asks once more when a summary comes back empty or cut off, and a second empty one leaves the session as it was. To write summaries your own way, see the [`agent.compact`](/docs/hooks/#agent-compact) slot.

A plugin can also let the model compact on its own: wrap [`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact) in a `compact` tool, and Maki compacts before the next request.

### Archives

Compaction replaces the older turns in the session's on-disk log with the summary. Before the rewrite, Maki parks the previous log at `sessions/archive/<session-id>/<n>.jsonl` in the [state directory](/docs/configuration/#directory-layout), with its subagent transcripts and tool output. Archives stay until you delete the session. The highest number is the newest.

An archive is a complete session file, so `jq` or an editor reads it as it is. To open one in Maki, put it in place of the live log. Move the live log out of the way first:

```sh
cd ~/.local/state/maki/sessions
mv <session-id>.jsonl <session-id>.jsonl.bak
cp archive/<session-id>/<n>.jsonl <session-id>.jsonl
maki -r <session-id>
```

### Window size

`/context` shows the window the session uses. A smaller window compacts sooner, which keeps each request cheaper.

- `/context 50000` caps this session. The cap survives resume and model switches, and a new session starts without it. `/context default` clears it.
- `/context model 256000` sets the window of the current model in `providers.toml`. `/context model default` removes it.

The same window can be set in config, most specific first:

| Where | Effect |
|-------|--------|
| `context_window` under [`provider.models`](/docs/configuration/#provider-models) for a `provider/model-id` | That model's window, above a `providers.toml` row |
| `context_window` on a model row in [`providers.toml`](/docs/providers/#providers-toml) | That model's window, above or below what the provider reports. Ollama and llama.cpp keep the number their server reports |
| `context_window` under `provider.models` for a provider slug | Only lowers a model without a row, since a number written for one large model must not hand a smaller one a limit it cannot serve. Name the model to raise one |
| `context_window` on a provider in `providers.toml` | Ceiling for that provider's models without a row |
| `context_window` in [`maki.setup`](/docs/configuration/) | Ceiling for every provider that sets none |
| `/context <tokens>` | Ceiling for this session, on top of the above |

## Background tasks

The [`task`](/docs/tools/#task) tool has a `background` input. To make every task wait for its subagent, turn it off:

```lua
maki.setup({
    plugins = {
        task = { allow_background = false },
    },
})
```

With `background = true` the tool answers right away and the parent keeps working. To wait, the parent ends its turn. When the subagent is done, its result arrives as a notice that wakes the parent. Structured output and the partial output of an interrupted run come back the same way.

The receipt names the task id. The parent can pass it to `task_message` to tell a running task something new, like a fresh lead or "wrap up now". The task reads it after its current step as a message from its parent, not the user, and a task still waiting for a slot reads it with its first prompt. Only the chat that started a task can reach it, and a stopped or finished task refuses.

Tasks started in one `batch` move together. The batch id reaches all of them at once, and each task also has an id of its own. See [Background Tasks](/docs/background-tasks/#let-the-model-start-tasks).

To stop a task, open `/tasks`, select it, and press Ctrl+S. The parent still gets the result on its next turn, but the notice does not wake it.

`/tasks` lists the session's jobs that a plugin started with `shared = true`, running ones first and exited ones after them. Ctrl+S kills a running one the same way; Ctrl+R filters the jobs down to the running ones.

Background and blocking tasks share `plugins.task.max_concurrent`. Plan mode still blocks its file writes. [Background Tasks](/docs/background-tasks/) covers permission prompts, what stops a task, and headless runs.

### Resume a subagent

The `task` plugin saves each subagent's conversation after every round, also for tasks in a `batch`. When a subagent fails, or is cut together with its parent's turn, its error gives the model a resume id. For a background subagent that was [lost](/docs/background-tasks/#lost-tasks), the task id in the notice is the resume id. For a lost `batch`, use the ids its receipt lists for each task. Ask the model to continue, and it calls `task` with `{"resume":"<id>", "description":"resume", "prompt":"new instructions"}` to go on from the saved messages and tool results. `description` is required by the schema but ignored on resume. With `background: true` the parent keeps working.

The checkpoint stays on disk until it is used, you delete the session, or `plugins.task.keep_days` pass (7 by default, -1 for no limit), so it survives `/reload` and restarts. Only the original parent can use it, and only once. A task that is still running cannot be resumed. Each attempt gets a new task id. A subagent that finished, or that was [stopped on purpose](/docs/background-tasks/#stop-a-task), leaves nothing to resume.

If you quit or run `/reload` during a blocking task, Maki cuts the turn as `Esc` does and saves the error with the resume id in the session. After a crash or SIGKILL the checkpoint is there too, but the call comes back without that error, so the model does not know the id.

Related: [Token Economy](/docs/token-economy/) for why all this frugality exists, [Configuration](/docs/configuration/) for the knobs.
