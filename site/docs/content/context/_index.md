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

Long sessions eventually approach the model's context limit. Maki reserves a slice of the window (`agent.compaction_buffer`, default 20%) and before running out it summarizes the older turns and continues from the summary. `/compact` triggers it early, `/compact keep the repro steps` steers that one summary, `/usage` shows where the tokens went, and `agent.compaction_instructions` steers every summary. The [compaction tier](/docs/providers/) model writes the summary when one is set. If the summary comes back empty twice, the session stays as it was. A summary cut off at its output limit lands when the window overflowed, since the session cannot go on otherwise. In any other case the session stays as it was. The summary prompt and the resume message come from the built-in `compaction` plugin, and a plugin can replace either through the [`agent.compact`](/docs/hooks/#agent-compact) slot. Its [fork mode](/docs/hooks/#fork-mode) sends the summary request on the session's prompt cache while that cache is still warm.

The window is the smallest of the layers that are set. A `context_window` on the model's [`providers.toml`](/docs/providers/) row is that model's window, and it beats discovery in either direction. A `context_window` on the provider is a ceiling for its other models, and replaces the global `context_window` in [`maki.setup`](/docs/configuration/). With no row and no ceiling, resolution is unchanged.

`/context` shows the window this chat is using. `/context 50000` stores a cap on this session and applies it now, and the cap can only make the window smaller. `/context default` (also `auto`, `off`, or `0`) clears it. The cap stays across resume and model switches, in a session resumed [headless](/docs/headless/) or over [ACP](/docs/acp/) too, but a new session (`/new`, `Ctrl-N`) starts without it: it is this chat's, not a default. `/context model 256000` writes the row for the provider and model you are on, and `/context model default` removes it. Compaction and the status line read the window that is left.

A session's live files sit under `sessions/` in the [state directory](/docs/configuration/#directory-layout), and each one holds one kind of thing:

```text
sessions/<session-id>.jsonl                 the turns, one record per line
sessions/<session-id>.meta.json             title, draft, usage, and the task list
sessions/<session-id>.perm.json             what this session may do without asking
sessions/data/<session-id>/subagents/<tool-call>.jsonl
                                            one task's transcript and its tool output
```

A task's transcript lives only in its own file, so a long task never grows the main log. The `subagents` name is reserved for those transcripts, so the plugin data a plugin keeps under `data/<session-id>/<plugin>/` cannot land in the same directory. The meta file is what a resume reads for the first three, and it wins over the log's own copy of those fields whenever it is the newer of the two.

The grant file is separate so that you can protect policy without protecting the transcript beside it. Once a session has one, its allow answers come from that file alone, and older copies of them inside the log or the meta file are ignored. Deleting it leaves the session back at asking, and a grant file that does not parse grants nothing. A session that predates the file gets one at its first save. So does a session imported from a [transcript](/docs/cli/#export-and-import), which carries conversation and no permissions.

Compaction replaces the older turns with the summary, and a rewind cuts the turns after the one you picked. What they drop is not lost. Before the rewrite Maki parks the log it is replacing at `sessions/archive/<session-id>/<n>.jsonl`, next to a `<n>.meta` that says whether a compaction or a rewind sealed it. The highest number is the newest, and archives stay until you delete the session.

The same seal also moves the transcripts of the tasks the new window no longer names, out of `data/<session-id>/subagents/` and into `archive/<session-id>/subagents/<tool-call>/<n>.jsonl`. A task whose call survived the compaction keeps its file, and so does one the model is still waiting a result for. The task keeps its row in the meta file, so after a restart it still shows in the task list with nothing to display. A session load never reads those transcript files back, and that is what keeps the log and the task files of a long session from growing forever. A plugin can still ask for one: [`maki.session.subagents`](/docs/lua-api/#maki-session-subagents) with a `window` id returns the transcript that window sealed, straight out of the archive. The archived windows in the directory above are the other kind: each one is a complete session file, and the restore steps below read one of them back.

An archive is a complete session file, so `jq` or an editor reads it as it is. To open one in Maki you have to put it back in place of the live log, which drops the session's current state, so move that out of the way first:

```sh
cd ~/.local/state/maki/sessions
mv <session-id>.jsonl <session-id>.jsonl.bak
cp archive/<session-id>/<n>.jsonl <session-id>.jsonl
rm <session-id>.meta.json
rm -r data/<session-id>/subagents
mkdir -p data/<session-id>/subagents
cp archive/<session-id>/subagents/<tool-call>/1.jsonl data/<session-id>/subagents/<tool-call>.jsonl
maki -r <session-id>
```

The sidecar has to go, or the restored turns come back with the draft and usage of the session you replaced. The task files are optional: that window's tasks show up empty without them, and a task file that is there wins whole over what the log says about that task.

`MAKI_DISABLE_AUTOCOMPACT=1` turns off the automatic compaction. A manual `/compact` still compacts.

A plugin can let the model compact on its own. [`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact) queues the same compaction as `/compact`, with optional guidance text, so a plugin can wrap it in a `compact` tool. When the model calls that tool, Maki compacts before the next request and the run continues from the summary.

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

Related: [Token Economy](/docs/token-economy/) for why all this frugality exists, [Configuration](/docs/configuration/) for the knobs.
