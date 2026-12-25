+++
title = "Hooks"
weight = 13
[extra]
group = "Reference"
+++

# Hooks

Maki has two ways for Lua to react to what the agent does.

| You want to | Use |
| --- | --- |
| Know that something happened | [Autocmds](/docs/lua-api/#maki-api-create_autocmd) |
| Change what happens, or stop it | Slots |

Autocmds are notifications. They run in no particular order, and what they return
is ignored. Slots are a chain: each layer gets the value, decides, and passes it
down by calling `prev`. The last layer registered runs first.

## Tool slots

Maki fires two slots for every tool, including MCP tools and ACP client tools:

| Slot | Fires | Gets |
| --- | --- | --- |
| `tool.<name>.input` | before the input is checked against the schema and your permission rules | the call the model wrote |
| `tool.<name>.output` | on the result of a call that ran, including a failure or a permission refusal | `{ text, is_error }` |

Name the tool `*` to [wrap every tool](#wrapping-every-tool).

A layer is a `function(prev, value, ctx)`. What it returns decides the call:

| Return | On `input` | On `output` |
| --- | --- | --- |
| `prev(value, ctx)` | passes the value to the next layer | same |
| a table | replaces the input | replaces the result |
| nothing | leaves the value alone | same |
| `nil, reason` | the tool never runs, and the model reads `reason` as an error | the model reads `reason` as an error instead of the text |
| `value, { ask = reason }` | [the user must approve](#asking-the-user) | ignored |

A layer that answers without calling `prev` ends the chain, and the layers below
it never run. An input layer that stops a call also keeps it from the output slot.

| `ctx` field | Meaning |
| --- | --- |
| `tool` | tool name |
| `tool_id` | id of the call, empty for nested calls |
| `tool_kind` | kind the tool declares, like `read`, `edit`, or `execute`. `nil` if it declares none. |
| `origin` | `"model"`, or `"nested"` when `batch`, `code_execution`, or `maki.agent.call_tool` made the call |
| `output_mode` | `"compact"` when the result goes to the model, `"full"` when code such as `code_execution` made the call and needs the complete text |
| `session_id` | session of the call. A subagent's calls arrive as `"model"` under its own session. |
| `deadline_ms` | milliseconds left before the layer is dropped |
| `input` | `output` only: the input the call ran with, after every input layer |
| `receipt` | `true` when `output` fires on the receipt of a call that moved to the background |

### Rewriting a command

The model reaches for `grep -r` even when `rg` is installed. Denying costs a
model round trip every time it happens. A rewrite fixes the command in place:

```lua
maki.api.set_slot("tool.bash.input", function(prev, input, ctx)
  input.command = input.command:gsub("^grep %-r ", "rg ")
  return prev(input, ctx)
end)
```

`rg` and `grep -r` do not search the same files: `rg` skips what `.gitignore`
lists, hidden files, and binaries. That is why maki does not do this for you.

### Blocking a command

When there is no good rewrite, stop the call and say why. The reason reaches
the model as the tool result:

```lua
maki.api.set_slot("tool.bash.input", function(prev, input, ctx)
  if input.command:find("git push %-%-force") then
    return nil, "Force pushing is not allowed here. Open a PR instead."
  end
  return prev(input, ctx)
end)
```

### Trimming output

What an output layer drops never enters the conversation, so you do not pay for
it on later turns.

Calls from code pass through output layers too, with `ctx.output_mode` set to
`"full"`. Leave that text whole so the script can parse it. Redact secrets in
both modes:

```lua
local MAX = 200

maki.api.set_slot("tool.bash.output", function(prev, out, ctx)
  if ctx.output_mode == "full" then
    return prev(out, ctx)
  end
  local lines = {}
  for line in out.text:gmatch("[^\n]+") do
    if not line:match("^%s*Compiling ") then
      table.insert(lines, line)
    end
  end
  out.text = table.concat(lines, "\n", 1, math.min(#lines, MAX))
  return prev(out, ctx)
end)
```

A replacement table has to carry `text`. Without it the output is left alone and
the reason is logged. Set `is_error` to turn a success into a failure, or the
other way round.

An output slot does not fire when an edit tool, `view_image`, `batch` or `question`
succeeds, because those results hold more than text. The calls inside a `batch`
still fire their own slots.

### Calls moved to the background

A call [moved to the background](/docs/background-tasks/) fires `output` twice:
first on the receipt the model gets at the move, with `ctx.receipt = true`, then on
the final result. Redact both, since a receipt can hold the last lines of the
output. Turning a receipt into an error undoes the move and stops the work.

### Showing text to the user only

An output layer can set `display` to a markdown string. Maki draws it below the
tool row and saves it with the session. The model does not get it, so it costs
no tokens:

```lua
maki.api.set_slot("tool.bash.output", function(prev, out, ctx)
  if out.is_error then
    out.display = "Ran in `" .. (ctx.input.workdir or ".") .. "`"
  end
  return prev(out, ctx)
end)
```

A collapsed row shows the first 20 lines, and a click shows the rest. Every
layer shares the one `display` string, so append to it if it is already set.
ACP clients get it as an extra content block of the call. It is not shown for a
call inside `batch` or `code_execution`, or for a call that moved to the
background.

### Asking the user

Some calls are risky in a way only a plugin can spot. Return
`{ ask = reason }` as the second value to raise the permission prompt, with
`reason` shown in it:

```lua
maki.api.set_slot("tool.bash.input", function(prev, input, ctx)
  if input.command:find("terraform apply", 1, true) then
    return nil, { ask = "This changes live infrastructure." }
  end
  return prev(input, ctx)
end)
```

The prompt appears even when an allow rule or YOLO would let the call through. A
deny rule still wins. To ask about a rewritten call, return it first:
`return input, { ask = reason }`.

`maki -p` denies the call, since nobody can answer. An SDK client in
`bypassPermissions` mode allows it without showing it.

## Rules

**Permissions judge what runs.** Rules and the prompt see the call as the input
layers left it, so a rewrite cannot get around a rule.

**A layer needs the permissions of the tool it wraps.** Without all of them the
layer is skipped, and the first skip shows a warning that names the missing keys:

| Tool | A layer needs |
| --- | --- |
| declares a permission, like `bash` (`run`) | that permission, `session_read` and `session_write` |
| declares `permission = {}`, like `todo_write` | `session_read` and `session_write` |
| declares nothing, like `batch`, and any MCP tool, ACP client tool or `tool_search` | every permission except `agent` and `input` |

The [Tools](/docs/tools/) page lists what each built-in declares.

**A layer has 60 seconds.** It may read a file or run a job before it decides. An
`input` layer gets less when the call has less of its own deadline left. A layer
that runs out of time is dropped, and the call goes on as if the layer had passed
the value along.

**A broken layer is skipped.** If a layer throws, the chain continues without it,
and the error is logged with the plugin name. A block that must hold belongs in a
[deny rule](/docs/permissions/#toml-configuration).

**Order is registration order.** The last layer registered sees the value first.
Package load order decides this, so avoid two layers that only work in one order.

**`prev` runs once.** A second call throws.

**History keeps the call the model wrote.** The tool header, the permission
prompt and the result show what ran. If a rewrite changes what the call means,
tell the model by appending a line in the output layer.

**JSON null arrives as `nil`.** A null field and a missing field look the same
inside a layer. Maki puts the nulls back, so you cannot delete a field whose value
is null. Set it to another value, or deny the call.

## Wrapping every tool

`tool.*.input` and `tool.*.output` fire for every tool, including MCP and ACP
client tools that register later:

```lua
maki.api.set_slot("tool.*.output", function(prev, out, ctx)
  out.text = out.text:gsub("sk%-%w+", "[redacted]")
  return prev(out, ctx)
end)
```

`tool.*` layers always run before the tool's own layers, whatever the load order. A
bare `return` skips those layers, which can switch off another plugin's block. Pass
the tools you do not care about to `prev` instead.

The [permissions](#rules) are checked per call. A plugin granted `run`,
`session_read` and `session_write` has its `tool.*` layer run for `bash` and
skipped for `read`, which declares `fs_read`.

## Agent slots

The agent loop fires five slots of its own:

| Slot | Fires | Gets |
| --- | --- | --- |
| `agent.user_message` | before the model sees a user message | `{ text, images, source }` |
| `agent.stop` | when the model ends its turn without calling a tool | `{ reason, last_message, num_turns }` |
| `agent.compact.before` | before a compaction starts | `{ reason, context_size, usable, request_instructions }` |
| `agent.compact.prepare` | before the transcript goes to the summarizer | `{ results, budget, collapse }` |
| `agent.compact` | when a compaction runs | `req` ([below](#agent-compact)) |

They follow the tool slot contract, without `ask`. `ctx` is a plain table with
`session_id`, `task_id` (set inside a subagent), `model`, `context_size`,
`context_window`, and `deadline_ms` (except on `agent.compact`).

A layer on any of them needs `agent`, `session_read` and `session_write`, or it is
skipped. The chain gets 30 seconds, then the loop carries on without it.

Layers share the same `defer`, `continue`, and `instructions` strings, so
assigning one erases what another layer wrote. Append instead, and allow for
`nil`:

```lua
value.continue = (value.continue and value.continue .. "\n" or "") .. "Re-read PLAN.md."
```

### agent.user_message

`images` is the number of attached images. `source` is `"tui"`, `"acp"`,
`"headless"` (`maki -p` and sdk mode), or `"plugin"`. Messages sent while the
agent is working fire it too.

Return `{ text = ... }` to rewrite the message. History keeps the new text, and
the transcript marks it as rewritten. Return `nil, reason` to drop it: the model
never sees it, the user sees `reason`, and `TurnEnd` reports `"dropped"`.

```lua
maki.api.set_slot("agent.user_message", function(prev, msg, ctx)
  if msg.text:find("AKIA%u%u%u%u") then
    return nil, "That message holds an AWS key. Remove it and send again."
  end
  return prev(msg, ctx)
end)
```

No slot rewrites the model's own replies. To watch them, listen to
[`TurnComplete`](/docs/lua-api/#maki-api-create_autocmd). It fires once per
model response, before that response's tool calls run, and `data.message`
needs `session_read`:

```lua
maki.api.create_autocmd("TurnComplete", {
  callback = function(ev)
    local msg = ev.data.message
    if not msg or ev.data.id then return end
    for _, block in ipairs(msg.content) do
      local text = block.text or block.thinking
      if text and text:find("AKIA%u%u%u%u") then
        maki.log.warn("a model reply holds an AWS key")
      end
    end
  end,
})
```

`data.id` is set on a subagent's response, so this handler watches only the
main session. The message has the shape of a
[`maki.session.messages`](/docs/lua-api/#maki-session-messages) entry.

### agent.stop

`reason` is `"finished"` or `"max_tokens"`, and `last_message` is the text of
the final answer. Append to `continue` to send the text as the next message
and keep going:

```lua
maki.api.set_slot("agent.stop", function(prev, stop, ctx)
  local todo = maki.fs.read("TODO.md")
  if todo and todo:find("%- %[ %]") then
    stop.continue = (stop.continue and stop.continue .. "\n" or "")
      .. "TODO.md still has open items. Keep going."
  end
  return prev(stop, ctx)
end)
```

A run continues at most 3 times in a row, so a layer that always answers
`continue` cannot bill forever. The count resets on the next user message.

### agent.compact.before

This slot decides whether a compaction runs now. What the summary says is up
to [`agent.compact`](#agent-compact).

`reason` is `"auto"` (the context crossed its threshold), `"overflow"` (the
provider rejected the prompt as too long), `"manual"` (`/compact`), or
`"requested"` (a plugin called
[`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact)).
`usable` is the token budget `context_size` is measured against.
`request_instructions` is what the user typed after `/compact`, or the
`instructions` the plugin passed.

This layer gives the model one turn to save its notes before an automatic
compaction:

```lua
maki.api.set_slot("agent.compact.before", function(prev, info, ctx)
  if info.reason == "auto" then
    info.defer = (info.defer and info.defer .. "\n" or "")
      .. "Context is almost full. Write your progress to NOTES.md now."
  end
  return prev(info, ctx)
end)
```

Return a table with any of:

- `skip = true`: skip this compaction. An `overflow` cannot be skipped.
- `defer = text`: put off an `auto` or `requested` compaction by one turn, with
  `text` as the model's next message.
- `instructions`: appended to the summary prompt.
- `continue`: text appended to the message the agent resumes with.

Maki allows one `defer` between two compactions. It ignores `defer` when the
window has no room for another turn, and when the session is idle.

To let an idle session save its state first, send the save request with
[`maki.session.prompt`](/docs/lua-api/#maki-session-prompt) and call
`request_compact` from that turn's `TurnEnd`. Do not call it from `SessionEnd`,
where the session may already be gone.

### agent.compact.prepare

Before summarizing, maki replaces older tool results with a placeholder so the
summarizer reads the recent ones in full. This slot picks which ones.

- `results`: every tool result, oldest first, as
  `{ index, tool, input, bytes, text, is_error }`, with `text` cut to 4 KB.
- `budget`: how many bytes of results maki keeps in full.
- `collapse`: the indexes maki picked to replace. Set it to change the pick.

This layer keeps every `todo_write` result:

```lua
maki.api.set_slot("agent.compact.prepare", function(prev, prep, ctx)
  local collapse = {}
  for _, i in ipairs(prep.collapse) do
    if prep.results[i].tool ~= "todo_write" then
      table.insert(collapse, i)
    end
  end
  prep.collapse = collapse
  return prev(prep, ctx)
end)
```

### agent.compact

This slot writes the compaction: the messages that replace the older turns.
The built-in `compaction` plugin is a layer here. It sets the system prompt,
the summary prompt, and a resume message that asks the model to restore its
todo list. Turn it off with `plugins.compaction = { enabled = false }` and
maki uses a short built-in prompt instead. Compaction stays on either way.

This layer adds a request to every summary:

```lua
maki.api.set_slot("agent.compact", function(prev, req, ctx)
  req.instructions = (req.instructions and req.instructions .. "\n" or "")
    .. "List every failing test by name."
  return prev(req, ctx)
end)
```

The other fields of `req`:

| Field | Holds |
| --- | --- |
| `reason` | the same values as in `agent.compact.before` |
| `model` | the model that writes the summary |
| `usable`, `window` | the session model's token budget and context window |
| `carried` | how many messages after the replaced part stay as they are: a prompt that has no answer yet, or the [recent messages](/docs/context/#keep-the-last-messages) you chose to keep |
| `budget` | the most tokens a result may take, or `nil` when even an empty result leaves the session over `usable` |
| `previous` | the messages the last compaction wrote, if a layer of this plugin wrote it, else `nil` |
| `req:messages()` | the messages being replaced, as a fresh list on every call |
| `req:estimate(x)` | maki's token estimate for a list of messages or a string |
| `system`, `prompt`, `instructions`, `input`, `mode` | what the layer passes to `prev`, [below](#passing-the-request-down) |

Only the fields in the last row can be set.

Messages have the shape of a
[`maki.session.messages`](/docs/lua-api/#maki-session-messages) entry and are
read-only. To change one, edit a copy from `maki.deepcopy`. An original you pass
back is kept as stored, thinking included.

#### Passing the request down

`prev(req, ctx)` runs the layers below and the summarizer. It reads five fields:

- `system`: the system prompt of the summary request.
- `prompt`: the request that ends the transcript.
- `instructions`: the configured, requested and `agent.compact.before`
  instructions, one per line, or `nil`. Maki appends each line the prompt does not
  already contain.
- `input`: the messages to summarize. Unset means all of `req:messages()`.
- `mode`: `"summary"`, or `"fork"` for [fork mode](#fork-mode).

An invalid field makes `prev` throw. A failed summary request makes it throw the
provider error.

`prev` returns `{ messages, summary, mode }`. `messages` is the question
`What did we do so far?` followed by the summary, and `mode` names the request
that ran.

Your layer returns a table:

- `messages` (required): the messages that replace the older turns, checked
  like [`maki.session.new`](/docs/lua-api/#maki-session-new).
- `summary`: the text `CompactionDone` reports. Defaults to `""`.
- `resume`: the message the run continues with after a compaction in the
  middle of a run. Maki uses a short built-in text when it is unset.

#### When a layer fails

Maki skips a layer that throws, and one whose `messages` are invalid, empty or
larger than `req.budget`. The answer of the layer below stands, and a summary
already written is reused rather than paid for twice.

**A layer that narrows `input` must put the rest back.** Its result replaces all of
`req:messages()`, so a turn that is neither summarized nor in the result is lost.
The [idle compaction example](#examples) shows how to keep the recent turns. When
such a layer fails after `prev`, maki pays for a second summary over the whole
part.

The layers share 30 seconds. Time spent in `prev` waiting for the summary does not
count. When the time runs out, maki drops the layers and uses its own summary.

#### Fork mode

A fork reuses the session's prompt cache. Maki sends the summary request as the
session's next turn, so most of the input is billed at the cache read rate:

```lua
maki.api.set_slot("agent.compact", function(prev, req, ctx)
  req.mode = "fork"
  return prev(req, ctx)
end)
```

With a cold cache a fork usually costs more than a regular summary, so maki forks
only when all of these hold:

- The session sent a request since the last compaction or resume, and the
  prompt, tools, model and history have not changed since.
- That request is younger than the provider's cache lifetime. Anthropic (Bedrock
  included) and OpenAI declare 5 minutes. Other providers never fork.
- `input` is unset or starts with every message of that request. Keeping a
  [recent tail](/docs/context/#keep-the-last-messages) usually breaks this.
- The session model bills cached input below fresh input, or has no price.
- The transcript and the reply fit the session model's window.
- The compaction is not an `overflow`.

Otherwise, or when the fork fails, maki sends a regular summary request. The `mode`
that `prev` returns says which one ran.

A fork runs on the session's model, so `req.model` and `system` do not apply, and
`agent.compact.prepare` does not fire.

#### Examples

This layer compacts a session over 100k tokens after 4 idle minutes. It keeps
the newest turns as they are, summarizes the older ones, and starts the new
window with a profile the agent keeps in the session's data directory. Its
`plugin.toml` grants `agent`, `session_read`, `session_write` and `fs_read`:

```lua
local IDLE_MS = 4 * 60 * 1000
local IDLE_MIN_TOKENS = 100000
local KEEP_RECENT = 6
local timers, requested = {}, {}

maki.api.create_autocmd({ "TurnStart", "TurnEnd" }, {
  callback = function(ev)
    local sid = ev.data.session_id
    if timers[sid] then timers[sid]:stop() end
    if ev.event ~= "TurnEnd" or ev.data.context_size < IDLE_MIN_TOKENS then return end
    timers[sid] = maki.defer_fn(function()
      requested[sid] = maki.session.request_compact({ session = sid }) or nil
    end, IDLE_MS)
  end,
})

local function hidden(text)
  return { role = "user", display_text = "", content = { { type = "text", text = text } } }
end

local function starts_turn(msg)
  if msg.role ~= "user" or msg.display_text == "" then return false end
  for _, block in ipairs(msg.content) do
    if block.type == "tool_result" then return false end
  end
  return true
end

-- Cut at a user turn, so no tool call is split from its result.
local function split_recent(msgs)
  local cut = #msgs + 1
  for i = #msgs, math.max(1, #msgs - KEEP_RECENT + 1), -1 do
    if starts_turn(msgs[i]) then cut = i end
  end
  return table.move(msgs, 1, cut - 1, 1, {}), table.move(msgs, cut, #msgs, 1, {})
end

maki.api.set_slot("agent.compact", function(prev, req, ctx)
  local sid = ctx.session_id
  if ctx.task_id or req.reason ~= "requested" or not requested[sid] then return prev(req, ctx) end
  requested[sid] = nil
  local older, recent = split_recent(req:messages())
  req.input = older
  local res = prev(req, ctx)

  local dir = assert(maki.session.data_dir({ session = sid }))
  local profile = maki.fs.read(maki.fs.joinpath(dir, "profile.md")) or ""
  res.messages = {
    hidden("About the user:\n" .. profile),
    hidden("Earlier in this session:\n" .. res.summary),
  }
  table.move(recent, 1, #recent, #res.messages + 1, res.messages)
  return res
end)
```

The next layer updates the previous checkpoint rather than summarizing it again.
Its texts come from `lua/prompts.lua` in the same config dir (see
[where plugin code goes](/docs/plugins/#where-plugin-code-goes)):

```lua
local P = require("prompts")

local function text_of(msg)
  local parts = {}
  for _, block in ipairs(msg.content) do
    if block.type == "text" then table.insert(parts, block.text) end
  end
  return table.concat(parts, "\n")
end

maki.api.set_slot("agent.compact", function(prev, req, ctx)
  local prompt = { P.template }
  if req.previous then
    local msgs = req:messages()
    req.input = table.move(msgs, #req.previous + 1, #msgs, 1, {})
    prompt = {
      "Current checkpoint:\n" .. text_of(req.previous[#req.previous]),
      P.update,
      P.template,
    }
  end
  if req.instructions then
    table.insert(prompt, "Additional instructions:\n" .. req.instructions)
  end
  req.system = P.system
  req.prompt = table.concat(prompt, "\n\n")
  local res = prev(req, ctx)
  res.messages = {
    { role = "user", display_text = "", content = { { type = "text", text = P.header } } },
    { role = "assistant", content = { { type = "text", text = res.summary } } },
  }
  res.resume = P.resume
  return res
end)
```

To fit a small compaction model, drop the oldest turns of `req.input` until
`req:estimate` of the input, prompt and system leaves room for the reply in
`maki.model.info(req.model).context_window`.

## Completion sources

The bundled completion plugin offers files after `@`. Other plugins add entries
through the `completion.sources` slot. Layering it needs `session_read`,
because a source sees what the user is typing. Append your sources and pass
the list on:

```lua
maki.api.set_slot("completion.sources", function(prev, sources)
  table.insert(sources, {
    trigger = "#",
    name = "issues",
    complete = function(query, ctx)
      local id = maki.fn.jobstart({ "gh", "issue", "list", "--search", query })
      local out = id and maki.fn.jobwait(id)
      local items = {}
      if not out then
        return items
      end
      for num in out.stdout:gmatch("(%d+)%s+%S+%s+[^\t]+") do
        table.insert(items, { text = "#" .. num })
      end
      return items
    end,
  })
  return prev(sources)
end)
```

| Field | Meaning |
| --- | --- |
| `trigger` | one punctuation character. Typed at the start of a word, it opens the popup. Sources on `@` add rows next to the files. |
| `name` | unique across sources. A second source with the same name is ignored. |
| `complete` | `function(query, ctx)` returning items. `query` is the text after the trigger. |

An item is `{ text, label, score }`:

- `text` is shown in the row, and Enter inserts it. An item is left out when its
  `text` has a line break or is longer than 120 bytes.
- `label` is optional dim text after it, cut to 60 characters.
- `score` sorts the rows, highest first. File rows score `0` and win ties.

Maki asks every source for that trigger on each keystroke. A source that has not
answered within one second is left out, and `ctx.cancelled()` turns true so a long
loop can stop. `ctx` also carries `trigger`, `session_id`, and `cwd`. A source that
throws or returns `nil, err` shows no rows, and the error is logged.

`complete` runs with the permissions of the plugin that wrote it, so the example
needs `run` as well.

## Permission prompt

`permission.prompt` fires when a call is about to prompt. A layer answers for the
user or passes the call on:

```lua
maki.api.set_slot("permission.prompt", function(prev, req, ctx)
  if req.tool == "bash" and req.input.command == "git status" then
    return { decision = "allow" }
  end
  return prev(req, ctx)
end)
```

`req` carries `tool`, `tool_id`, `input` and the `scopes` the prompt would ask
about. A layer answers `decision = "allow"` or `decision = "deny"`, and a
`"deny"` may carry `guidance`, which the model reads under the plugin's name
rather than as the user's words. Anything else leaves the call to the prompt.

An answer counts for this one call and saves no rule.

The layers do not see calls that never reach the prompt, such as those a rule or
YOLO settled. A call that another plugin [sent to the user](#asking-the-user) also
skips them, so only a human can answer it.

`ctx` is the agent ctx of the call. `ctx:session_id()` and `ctx:task_id()` say
whose call it is. To let a model decide, call `maki.agent.session(ctx, ...)` with
no tools. It is billed to that session.

When a layer allows a call, its tool row names the plugin. A layer that throws,
gives any other answer or runs longer than 60 seconds leaves the call to the
prompt. Under `maki -p` nobody can answer the prompt, so the call is denied. A
layer needs the same permissions as a `tool.<name>.input` layer, see the
[price table](#rules).

## Plugin slots

A plugin can define an extension point of its own with
[`declare_slot`](/docs/lua-api/#maki-api-declare_slot). It supplies the default and
sets the price other plugins pay to layer it:

```lua
-- owner: layering this only rewrites text, so say so
local render = maki.api.declare_slot("myplugin.render", function(text)
  return text:upper()
end, { capability = {} })

-- any other plugin, granted nothing
maki.api.set_slot("myplugin.render", function(prev, text)
  return "[" .. prev(text) .. "]"
end)

-- render("hi") now returns "[HI]"
```

`capability` lists the permissions a layer needs. An empty list is free for anyone,
and leaving `capability` out charges every permission. You can only name
permissions your own plugin holds. Maki checks the grant on every call and skips a
layer whose plugin lacks it.

A slot name belongs to the plugin that declared it for as long as maki runs, even
after that plugin unloads.

Names starting with `tool.`, `ui.`, `agent.`, and `permission.` are reserved for
maki.

Use `maki.api.get_slots()` to see who owns and who wraps each slot.

The built-in `index` plugin declares `index.languages`. A
[language pack](/docs/language-packs/#the-index-languages-slot) layers it to
teach `index` a new language.

## Limits

Most layers cannot call `maki.agent.call_tool` or `maki.agent.session`, because
their `ctx` is a plain table. The exception is `permission.prompt`, whose `ctx` can
start a `maki.agent.session`.
