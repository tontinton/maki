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

A resumed session keeps its prompt across Maki upgrades, as long as the upgrade left the tools alone. Run `/compact` to pick up the new default.

A request carries at most 100 images. Past that, Maki replaces the oldest 25 with a note, so the model no longer sees them.

## Plugin prompt overrides

A plugin can replace one section of a prompt, or the whole prompt, with
[`maki.api.set_prompt`](/docs/lua-api/#maki-api-set_prompt):

```lua
-- Replace the default conventions, keep every other section.
maki.api.set_prompt({
    prompt = "system",
    slot = "conventions",
    content = "State uncertainty and cite the evidence you used.",
})

-- Replace the whole prompt.
maki.api.set_prompt({
    prompt = "system",
    content = "You help analyse information.\n{{tool_usage}}\n{{instructions}}",
})
```

A whole prompt gets only what its markers ask for. Without `{{instructions}}`,
your `AGENTS.md` never reaches the model.

| Prompt ID | Used by |
| --- | --- |
| `system` | Main agent in the TUI, print, SDK, and ACP |
| `research`, `general` | Built-in task agents |
| `plan` | Plan mode, from the next time you enter it |

- To add text to a section and keep its default, use
  [`register_prompt_hint`](/docs/lua-api/#maki-api-register_prompt_hint).
- When two plugins replace the same text, the alphabetically last one wins.
- `--system-prompt` wins over a plugin's `system` prompt.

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

That `web/AGENTS.md` loads later. The first time the agent `read`s a file under a subdirectory whose instruction file was never loaded, Maki pulls it in. Monorepo rules live next to the code they govern and cost nothing until someone works there.

Put coding conventions, repo quirks, and off-limits directories in these files. Keep them short, since every request pays for them.

### Your own file list

To load other files, set `instructions.files` in the global `~/.config/maki/init.lua`. To use another list in some checkouts only, add `instructions.overrides`. A project `init.lua` cannot set either. See [configuration](/docs/configuration/#instructions) for both.

## Four places to put knowledge

All four end up in context, but at different times and prices:

| | Loaded | Costs | Good for |
|---|--------|-------|----------|
| `AGENTS.md` | every session | every request | short rules: conventions, build commands, no-go areas |
| [Skills](/docs/skills/) | when the agent picks one | a description line until then | long playbooks: release process, plugin authoring |
| Memory | when the agent recalls a tag | tag names until then | gotchas the agent learns while working |
| [Commands](/docs/commands/) | when you type `/name` | nothing until invoked | prompts you keep retyping |

Rule of thumb: when `AGENTS.md` grows past a screen, the new material probably wants to be a skill. Then only the sessions that use it pay for it.

## Pointing at a file with `@`

Naming the file saves the agent a search, which costs a tool call and a few hundred tokens. Type `@` in the chat input to open a completion popup, ranked like the `Ctrl+S` file picker:

```
> explain @maki-ui/src/app/mo
                ╭─────────────────────────────────╮
                │ maki-ui/src/app/mod.rs          │
                │ maki-ui/src/app/model.rs        │
                ╰ ↑/↓ move Enter insert Esc close ╯
```

Keep typing to narrow the list. `Ctrl+N` and `Ctrl+P` move too, and a space ends the mention. While the agent is working, the first `Esc` closes the popup and the next one stops the turn.

The inserted path is plain text in your message. Nothing is attached or read until the agent calls `read`.

To turn the popup off, set this in `init.lua`:

```lua
maki.setup({
  plugins = {
    completion = { enabled = false },
  },
})
```

Plugins can add their own entries to the popup, such as issues after `#` or people after `@`. See [completion sources](/docs/hooks/#completion-sources).

## When the window fills

Before a long session reaches the model's context limit, Maki replaces the older turns with a summary and continues from there. This happens when the free room in the window drops to `agent.compaction_buffer`, 20% by default.

- `/compact` compacts now. `/compact keep the repro steps` steers that one summary.
- `agent.compaction_instructions` steers every summary.
- `/usage` shows where the tokens went.
- `MAKI_DISABLE_AUTOCOMPACT=1` turns off automatic compaction. `/compact` still works.

The [compaction tier](/docs/providers/) model writes the summary, or the session model when none is set. Plugins can write summaries their own way with the [`agent.compact`](/docs/hooks/#agent-compact) slot, or let the model compact on its own with [`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact).

### Keep the last messages

A summary loses detail. To keep the newest messages word for word after it, set how many tokens of them to keep:

```lua
maki.setup({
    agent = { compaction_keep_recent = 20000 },
})
```

The default is 0, which keeps none. The kept messages take room in the new window, so Maki limits them to a quarter of its usable part. When the context has already overflowed, it keeps none.

A plugin can make summaries cheaper with [fork mode](/docs/hooks/#fork-mode), which reads the conversation from the prompt cache at the lower cached rate. With this setting on, that usually does not work, and the summary pays the full input rate.

### Archives

Compaction also replaces the older turns in the session's log on disk. Maki first saves the previous log to `sessions/archive/<session-id>/<n>.jsonl` in the [state directory](/docs/configuration/#directory-layout). The highest number is the newest. Archives stay until you delete the session.

An archive is a complete session file. To open one in Maki, move the live log out of the way and put the archive in its place:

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

In config, the first of these that is set decides:

| Order | Setting | Effect |
|-------|---------|--------|
| 1 | [`provider.models`](/docs/configuration/#provider-models) entry for the model | Sets the window |
| 2 | Model row in [`providers.toml`](/docs/providers/#providers-toml) | Sets the window. Ignored for Ollama and llama.cpp |
| 3 | `provider.models` entry for the provider | Can only lower it |
| 4 | Provider in `providers.toml` | Can only lower it |
| 5 | `context_window` in [`maki.setup`](/docs/configuration/#top-level) | Can only lower it |

The key is `context_window` everywhere. A `/context` cap applies on top and can only lower the window further.

Raise a window only when the model can serve it. If the number is too high, compaction starts too late and requests fail.

## Background tasks

Subagents started with the [`task`](/docs/tools/#task) tool have a context window of their own. The parent sees only their result, so long searches and reviews do not fill its window.

They can also run in the background while the parent keeps working. [Background Tasks](/docs/background-tasks/) covers how to start, watch, message and stop them.

### Resume a subagent

When a subagent fails or is interrupted, ask the model to continue it. Maki saves the subagent's conversation after every round, and the error gives the model the id it needs to go on from there. This also works for tasks in a `batch` and for background subagents that were [lost](/docs/background-tasks/#lost-tasks).

- A saved conversation can be resumed once, and only from the chat that started it.
- It survives restarts and is deleted after `plugins.task.keep_days`, 7 by default.
- A subagent that finished, or that was [stopped on purpose](/docs/background-tasks/#stop-a-task), cannot be resumed.

Before you quit or run `/reload` during a blocking task, press `Esc`. Otherwise the id does not reach the chat, and the model cannot find it later.

Related: [Token Economy](/docs/token-economy/) for why Maki keeps context small, [Configuration](/docs/configuration/) for every setting.
