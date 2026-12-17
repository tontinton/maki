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

Autocmds are notifications. Many plugins can listen to one event, they run in no
particular order, and what they return is ignored. Slots are a chain: each layer
gets the value, decides, and passes it down by calling `prev`. The last layer
registered runs first.

Both come from Neovim. An autocmd matches `nvim_create_autocmd`, and a slot
plays the role `vim.ui.select` plays there, with the wrapping made explicit so
two plugins can layer the same point without capturing each other's function.

## Tool slots

Every tool has two slots that maki fires itself, so the tool's author does not
have to add a hook point. Both fire from the single function every tool call
passes through, so builtins, MCP tools, and ACP client tools behave alike:

| Slot | Fires | Gets |
| --- | --- | --- |
| `tool.<name>.input` | before the input is parsed or checked against your permission rules | the call the model wrote |
| `tool.<name>.output` | on the result of a call that ran, including a failure or a permission refusal | `{ text, is_error }` |

Name the tool `*` to wrap every tool. See
[wrapping every tool](#wrapping-every-tool).

A call an input layer stopped never reaches the output slot: the reason came
from a layer, so there is nothing left to filter. A name that resolves to no
tool fires neither slot.

A call [moved to the background](/docs/background-tasks/) fires `output`
twice. The first time is on the receipt the model gets at the move, with
`ctx.receipt = true`. Redact receipts too, since they can carry output such as
the last lines of a command. The second time is on the final result, before
the model, the task tab or `task_stop` sees it. A stop or a timeout cuts
neither layer short, so a stopped call is filtered as well.

If the receipt leaves the layers as an error (a layer returned `nil, reason`
or set `is_error`), the move is undone. The work stops, and the model gets that
error and no later result.

Layers take `function(prev, value, ctx)` and answer in one of these ways:

- return a table: it replaces the value for the rest of the call
- return nothing: the value is left alone
- return `nil, reason`: the call is stopped and the model reads `reason`
- on `input` only, return `{ ask = reason }` as the second value: the user
  must approve the call. See [asking the user](#asking-the-user).

A layer that answers without calling `prev` ends the chain, and the layers
below it never run. To pass a value on untouched, `return prev(value, ctx)`.

Stopping means something different per stage. On `input` the tool never runs and
`reason` becomes the tool result, marked as an error. On `output` the work is
already done, so `reason` only replaces the text the model reads.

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

An output layer runs before the output becomes part of the conversation, so what
it drops is never paid for again.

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
the reason is logged. Set `is_error` to turn a success into a failure, or a
failure into a success.

An output slot fires only when the text is the whole output. Tools the UI renders
from fields, like `read` or `edit`, are excluded, because prose edited underneath
would disagree with the display. So are tools whose result carries structured
state saved with the session, like `batch` or `question`. That state is what gets
re-rendered on restore, so a value redacted in the text would come back after a
restart. A result with images beside its text, like an MCP screenshot, fires
on the text. A denial drops the images, and a replacement keeps them.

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

The prompt appears even when an allow rule or yolo mode would let the call
through. A deny rule still wins. To ask about a rewritten call, return it
first: `return input, { ask = reason }`. Other slots ignore `ask` with a warning
and keep the rewrite.

Each driver answers this prompt like any other. `maki -p` denies it, and an SDK
client in `bypassPermissions` mode allows it without showing it.

## Rules

**Permissions judge what runs.** An input layer runs before the schema check and
before rules are resolved, so a layer cannot turn `allow bash: git status` into
something else. The prompt you see names the rewritten call.

**A layer borrows the tool's capability.** Wrapping `tool.bash.input` decides
what bash runs, so the plugin holding that layer needs `run`, the capability the
bash tool declares. A layer also reads what the model wrote and decides what
it reads back. An output layer rewrites the result, and an input layer can
refuse the call with any text or turn a command into `echo`. So every layer
also needs `session_read` and `session_write`. A layer from a plugin without
all of it is skipped and the rest of the chain still runs. The check happens per
call, and the first skip shows a warning naming every missing key.

| Tool | A layer needs |
| --- | --- |
| declares a permission, like `bash` (`run`) | that permission, `session_read` and `session_write` |
| declares `permission = {}`, like `todo_write` | `session_read` and `session_write` |
| declares nothing, like `batch`, and any MCP tool, ACP client tool or `tool_search` | every permission except `agent` and `input` |

The [Tools](/docs/tools/) page lists what each built-in declares. A tool that
declares nothing may still reach anything: `batch`, `code_execution` and `task`
call other tools. A tool author who sets `permission = {}` promises the tool
reaches nothing past the conversation. See
[plugin permissions](/docs/lua-api/#plugin-permissions).

**A layer may wait, within a window.** Chains are async, so a layer can read a
file or run a job before it decides. It runs inside the call it is filtering, so
cancelling the call cancels the layer too, except for a moved call. The `input`
stage gets whatever the call has left of its own deadline, capped at 60
seconds. The `output` stage always gets 60 seconds, so a tool that overruns its
deadline still has its result redacted. A layer still running when the window
closes is dropped, and the call proceeds as if that layer had passed the value
along. If the plugin host never answers, during a reload for example, the call
moves on a few seconds after the window closes.

Cancellation lands differently on the two stages. An input layer cut short stops
the call, because nothing has run yet and nobody is left to read a result. An
output layer cut short leaves the output as it found it, since the work is
already done.

**A broken layer is skipped.** If a layer throws, the chain continues as if it
had passed the value along, and the error is logged with the plugin name.

**Order is registration order.** The last layer registered is the outermost one
and sees the value first. Package load order decides this, so avoid writing two
layers that only work in one order. The exception is `tool.*`: its layers
always sit outside the tool's own layers.

**`prev` is single use.** Calling it twice throws. Everything below a layer runs
once per call.

**History keeps the call the model wrote.** The tool header, the permission
prompt, and the tool result show what ran. If a rewrite changes what the call
means, tell the model by appending a line in the output layer.

**Idle slots cost nothing.** A tool with no layers never crosses into Lua, and a
chain that hands back the value it was given leaves the original untouched.

**JSON null arrives as `nil`.** A Lua table cannot hold a null, so a null field
and a field that was never there look the same inside a layer. Maki carries
nulls across for you, which is what makes an untouched value a true no-op. The
cost: you cannot delete a field whose value is null, because maki cannot tell
that apart from leaving it alone. Set it to another value, or deny the call.

## Wrapping every tool

`tool.*.input` and `tool.*.output` fire for every tool, including MCP and ACP
client tools that register later:

```lua
maki.api.set_slot("tool.*.output", function(prev, out, ctx)
  out.text = out.text:gsub("sk%-%w+", "[redacted]")
  return prev(out, ctx)
end)
```

`tool.*` layers wrap the tool's own layers, whatever the load order, so a
`tool.bash.input` layer sees the value after them.

A bare `return` in a `tool.*` layer skips the tool's own layers too, which can
switch off another plugin's block. Hand the tools you do not care about to
`prev` instead.

Each call charges the layer what that tool charges. A plugin granted `run`,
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

They follow the tool slot contract. `ctx` is a plain table with
`session_id`, `task_id` (set inside a subagent), `model`, `context_size`,
`context_window`, and `deadline_ms` (except on `agent.compact`). Read
`ctx.session_id` here, where a tool handler calls `ctx:session_id()`.

A layer on any of them needs `agent`, `session_read` and `session_write`,
because every slot can hand it text the user or the model wrote, and steering
the agent costs what sending a prompt does. A plugin without all three has its
layer skipped. The chain gets 30 seconds, then the loop carries on without it.
[`agent.compact`](#agent-compact) layers get 30 seconds of their own time,
and the summary they wait on does not count.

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
never sees it, the user sees `reason`, and `TurnEnd` reports `"dropped"`. A
rewrite with no text and no images also drops it.

```lua
maki.api.set_slot("agent.user_message", function(prev, msg, ctx)
  if msg.text:find("AKIA%u%u%u%u") then
    return nil, "That message holds an AWS key. Remove it and send again."
  end
  return prev(msg, ctx)
end)
```

The session title uses what the user typed if the rewrite still contains it
whole, as when a layer wraps context around it. Otherwise the title comes from
the rewrite, so a redacted secret stays out of it.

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

`reason` is `"auto"` (the context crossed its threshold), `"overflow"` (the
provider rejected the prompt as too long), `"manual"` (`/compact`), or
`"requested"` (a plugin called
[`maki.session.request_compact`](/docs/lua-api/#maki-session-request_compact)).
`usable` is the token budget `context_size` is measured against.
`request_instructions` is what the user typed after `/compact`, or the
`instructions` the plugin passed.

Return a table with any of:

- `skip = true`: skip this compaction, same as `nil, reason`. An overflow
  cannot be skipped, because the run cannot go on without compacting.
- `defer = text`: put off an automatic or requested compaction by one turn.
  `text` becomes the model's next message, so the model can save its state
  with tools before the summary.
- `instructions`: appended to the summary prompt, after the configured and
  requested ones.
- `continue`: text appended to the message the agent resumes with.

A granted `defer` wins over `skip`. Maki grants one defer between two
compactions, so the next compaction cannot be deferred again, even when the
save turn ended the run. Maki ignores `defer` for `manual` and `overflow`, and
for a `requested` compaction of an idle session. It also ignores it when the
window has no room left for the save turn. Subagents honor it too.

A deferred `requested` compaction stays queued. It runs before the next model
request, or right away when the save turn ended the run. To let an idle
session save its state first, send the save request with
[`maki.session.prompt`](/docs/lua-api/#maki-session-prompt). Then call
`request_compact` from that turn's `TurnEnd`. Under `maki -p` and the SDK
this also works for the last turn before input ends, because the session
waits for that turn's `TurnEnd` handlers before it ends (see
[headless](/docs/headless/)).

Any compaction that lands answers a queued request too, so a request queued
before an automatic compaction does not compact twice. Under `maki -p`, the
SDK and ACP, `request_compact` returns an error once the session is ending,
so a `SessionEnd` handler cannot start one. The TUI accepts the call, but a
`SessionEnd` handler should not count on its request running there. An ACP
`session/close` refuses new requests and cancels the session in one step,
before `SessionEnd` fires, so a request queued just before the close does not
start either.

A compaction is no turn. It fires no `TurnStart`, `TurnEnd` or `TurnError`,
and `CompactionDone` reports one that landed.

This slot decides when a compaction runs. What the summary says belongs in
[`agent.compact`](#agent-compact). `instructions` from here reach it in
`req.instructions`, and `continue` still follows the resume message.

### agent.compact.prepare

Before summarizing, maki replaces older tool results with a placeholder so the
summarizer reads the recent ones in full. This slot picks which ones.

`results` lists every tool result, oldest first, as
`{ index, tool, input, bytes, text, is_error }`, with `text` cut to 4 KB. `index`
is the position in `results`, and `is_error` is true when the tool call failed.
`budget` is how many bytes of results maki keeps in full,
and `collapse` holds the indexes it picked. Set `collapse` to replace that pick.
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

Maki applies the pick itself, so a layer cannot split a tool call from its
result.

### agent.compact

This slot produces the compaction: the messages that replace the older turns.
Each layer gets a `req` of its own. Read its fields by name:

| Field | Holds |
| --- | --- |
| `reason` | the same values as in `agent.compact.before` |
| `model` | the model that writes the summary |
| `usable`, `window` | the session model's token budget and context window |
| `carried` | how many messages follow the replaced part, such as a prompt that has no answer yet |
| `budget` | the tokens a result may take and still leave the next request under `usable`. `nil` when the new prompt and the carried messages alone reach `usable` |
| `previous` | the messages the last compaction wrote, or `nil` |
| `req:messages()` | the messages being replaced, as a fresh list on every call. It throws once the compaction is over |
| `req:estimate(x)` | maki's token estimate for `x`, as an integer |
| `system`, `prompt`, `instructions`, `input`, `mode` | what the layer passes to `prev`, [below](#passing-the-request-down) |

`instructions` starts as the configured, requested and
`agent.compact.before` instructions, one per line, or `nil`. `mode` starts as
`"summary"`, or `"fork"` when an outer layer chose
[fork mode](#fork-mode). Only these five fields take a value. Maki checks the
type as you write it, so a wrong one throws on that line. Writing `nil` clears
a field, and `req.mode` reads `"summary"` again. Writing any other field
throws, such as `req.reason is read-only` or `req.foo: unknown field`.

Messages have the shape of a
[`maki.session.messages`](/docs/lua-api/#maki-session-messages) entry. The
messages in `req:messages()` and in `req.previous` are the originals. They are
read-only, and writing to one throws. Their lists are plain, so slice them
with `table.move` or build new lists. To change an original, edit a copy from
`maki.deepcopy`. Maki knows the originals when they come back in `input` or in
the result, and keeps them as stored, thinking included. Only the signatures
of their thinking are dropped when the result lands. Everything else, such as
the result `prev` returns, is yours to edit in place.

`req:estimate` takes a list of messages or a string, which counts as one user
message. It checks a list like `input` below and counts it the way
`req.budget` counts a result, originals as stored. A bad list or any other
value throws.

`previous` is the start of `req:messages()`, so a layer can tell its own last
result apart from the turns after it. Post-compaction instructions from the
config follow it. Only a layer of the plugin that wrote that result gets it.
It is `nil` for other plugins, after maki's own summary, after a rewind into
that result, and when that result reaches into the carried messages.

#### Passing the request down

`prev(req, ctx)` takes the `req` your layer was given, runs the summarizer and
reads five fields back from it:

- `system`: the system prompt of the summary request.
- `prompt`: the request that ends the transcript. Maki uses a short built-in
  prompt when no layer sets one.
- `instructions`: lines maki appends to the final prompt. Each line is
  trimmed and blank ones are skipped. A line the prompt already contains is
  left out, so a layer can place the lines in its own prompt. To drop them,
  set `req.instructions = nil`. Maki's short built-in prompt takes them all.
- `input`: the messages to summarize, `req:messages()` when `nil`. Maki checks
  it like [`maki.session.new`](/docs/lua-api/#maki-session-new), except that
  `{}` is an empty list.
- `mode`: `"summary"` or `"fork"`.

A blank `system`, `prompt` or `instructions` counts as `nil`. Maki checks the
fields when the layer calls `prev`. A bad one makes `prev` throw in that layer
with its location, such as `input: messages[3].content[0]`. The layer can catch
it with `pcall`, fix `req` and call `prev` again. Layers below see only what
was passed to `prev`, never another layer's unsent edits.

It returns `{ messages, summary, mode }`, where `messages` is the question
`What did we do so far?` followed by the reply, and `mode` names the request
that ran. It throws the provider error when the summary fails. A summary cut
off at its output limit may end before the state the session goes on from, so
maki asks once for a shorter one. If that is cut too, a `manual` compaction
fails and any other returns it anyway, because the old history would only
trigger the same compaction on the next prompt.

The layer returns a table:

- `messages` (required): the messages that replace the older turns, checked
  like `maki.session.new`. `{}` is an empty list.
- `summary`: the text `CompactionDone` reports. Defaults to `""`.
- `resume`: the message the run continues with when compaction happens
  mid-run and nothing is carried. An idle `/compact` does not resume. A short
  built-in text is used when it is `nil` or blank.

Maki checks each layer's answer once. Its messages must be valid, non-empty
unless nothing was replaced, and within `req.budget`. An answer that fails the
check is skipped like a throw in any chain, and the answer below it stands.
When a layer fails after its `prev` returned, that answer is reused without a
second summary, unless the layer narrowed `input` as described below. The
carried messages always follow the result, so no layer can drop input.

A layer that narrows `input` owns the turns it left out. If it fails after
its `prev` returned, the summary below it is dropped, because it read less
than the layer outside asked for. The `prev` of the layer outside throws, and
maki summarizes the whole part with the `system` and `prompt` the layers
asked for. Paying twice costs less than losing the turns that summary left
out. A layer narrows when it passes down fewer turns than it was given: those
of `req.input`, or all of `req:messages()` when `req.input` is `nil`. An
`input` that keeps every one of them, with added messages around them,
narrows nothing.

The result replaces all of `req:messages()`, so the layer that narrows `input`
also decides what happens to the turns it left out. If it returns the result
of its `prev` with `messages` unchanged, those turns are gone from the
transcript. The second [example](#examples) appends its recent turns to the
result for this reason.

`CompactionDone` names in `data.plugin` the plugin whose layer replaced
`messages` or `summary`, and the transcript notice shows it next to the
duration. A layer that only sets `resume` or passes the result on takes no
credit, so maki's own summary names no plugin. Maki compares each answer with
what `prev` returned by value, so a layer that rebuilds the same messages
changed nothing. `req.previous` follows the messages rather than the credit.
It goes to the plugin whose layer wrote `messages`, so a layer that only edits
`summary` does not take it from the plugin below.

The layers share 30 seconds of their own time. The summary they wait on in
`prev` does not count, because it can take minutes. When the time runs out,
maki drops the chain and goes on as if no layer answered: it uses a summary
`prev` wrote over the whole part, or writes its own. Esc ends a compaction at
any point. Outside the TUI, the host's cancel (an SDK `interrupt` or an ACP
`session/cancel`) acts as Esc. It cancels every prompt sent before it, queued
ones included. A compaction a plugin requested answers no prompt, so any
cancel during it ends it. A prompt sent during that compaction waits for it
to end.

The built-in `compaction` plugin is a layer on this slot. It sets the summary
prompt and template and the resume message that asks the model to restore its
todo list. Turn it off with `plugins.compaction = { enabled = false }` and maki
uses a short built-in prompt instead. Compaction stays on either way.

This layer adds a request to every summary and keeps the result as it comes
back:

```lua
maki.api.set_slot("agent.compact", function(prev, req, ctx)
  req.instructions = (req.instructions and req.instructions .. "\n" or "")
    .. "List every failing test by name."
  return prev(req, ctx)
end)
```

User plugins load after the built-in ones, so this layer runs before the
built-in plugin. That plugin sets a `prompt` without the instructions, so
maki appends them, the new line included. With the plugin off, maki appends
them to its short prompt, so the layer works either way. Below a layer that
places the instructions in its prompt, such as the first example, maki
appends only the new line.

#### Fork mode

Set `req.mode = "fork"` to send the summary request as the session's next
turn. It carries the live system prompt, tools, thinking blocks and request
options, and the prompt follows the transcript as one more user message. A
warm prompt cache then covers most of the input, and that part is billed at
the cache read rate.

A cold fork bills the whole transcript at the session model's input rate,
which usually costs more than a regular summary on the compaction model. So
maki forks only when all of these hold:

- The compaction is not an `overflow`.
- The session sent a request since the last compaction or resume, and the
  prompt, tools, model and history have not changed since.
- `input` starts with every message of that request, as `req:messages()`
  gives them. An unset `input` does. An `input` that drops or edits one of
  them does not.
- The provider declares how long its cache lasts, and that request is
  younger. Anthropic (Bedrock included) and OpenAI declare 5 minutes. Other
  providers declare none and never fork.
- The session model bills cached input below fresh input, or has no price.
- The fork, with the output limit of that request, fits the session model's
  window.

Otherwise maki sends a regular summary request. A fork that fails for any
reason but a cancel falls back to one too. The `mode` that `prev` returns says
which request ran.

A fork differs from a regular summary request:

- It runs on the session's model and provider, at the session's rate.
  `req.model` does not apply.
- It ignores `system` and skips `agent.compact.prepare`, image stripping and
  thinking stripping, because each would change the cached prefix.
- Maki adds a line before the prompt that asks for text only, since the tools
  are listed only for the cache. The summary keeps only the text of the reply.
  A reply that calls a tool or is cut off at its output limit counts as a
  failed fork.

#### Examples

Each example is the `init.lua` of a config dir. The first and the last one
load their prompt text with `require("prompts")` from `lua/prompts.lua` in the
same config dir, as in [where plugin code goes](/docs/plugins/#where-plugin-code-goes).

This layer replaces the summary prompts and the resume message with text from
`lua/prompts.lua`, which returns `system`, `user` and `resume`:

```lua
local P = require("prompts")

maki.api.set_slot("agent.compact", function(prev, req, ctx)
  req.system = P.system
  req.prompt = req.instructions
      and P.user .. "\n\nAdditional instructions:\n" .. req.instructions
    or P.user
  local res = prev(req, ctx)
  res.messages = {
    { role = "user", content = { { type = "text", text = "What did we do so far?" } } },
    { role = "assistant", content = { { type = "text", text = res.summary } } },
  }
  res.resume = P.resume
  return res
end)
```

An always-on agent compacts a session over 100k tokens after 4 idle minutes.
It keeps the newest turns verbatim and starts the new window from a profile, a
dated log and notes in the session's data directory. Its `plugin.toml` grants
`agent`, `session_read`, `session_write`, `fs_read` and `fs_write`:

```lua
local IDLE_MS = 4 * 60 * 1000
local IDLE_MIN_TOKENS = 100000
local KEEP_RECENT = 6
local LOG_DAYS = 3
local DAY = 24 * 60 * 60
local idle, background = {}, {}

maki.api.create_autocmd({ "TurnStart", "TurnEnd" }, {
  callback = function(ev)
    local sid = ev.data.session_id
    if idle[sid] then idle[sid]:stop() end
    if ev.event ~= "TurnEnd" or ev.data.context_size < IDLE_MIN_TOKENS then return end
    idle[sid] = maki.defer_fn(function()
      background[sid] = maki.session.request_compact({ session = sid }) or nil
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

local function read(dir, name)
  return maki.fs.read(maki.fs.joinpath(dir, name)) or ""
end

-- profile.md and notes.md are kept by the agent with the write tools.
-- The plugin owns the log: one file per day.
maki.api.set_slot("agent.compact", function(prev, req, ctx)
  local sid = ctx.session_id
  if ctx.task_id or req.reason ~= "requested" or not background[sid] then return prev(req, ctx) end
  background[sid] = nil
  local dir = assert(maki.session.data_dir({ session = sid }))
  local older, recent = split_recent(req:messages())
  req.input = older
  local res = prev(req, ctx)

  maki.fs.mkdir(maki.fs.joinpath(dir, "log"), { parents = true })
  local today = os.date("!%Y-%m-%d")
  maki.fs.append(maki.fs.joinpath(dir, "log", today .. ".md"),
    "## " .. os.date("!%H:%M") .. "\n" .. res.summary .. "\n\n")
  local log = {}
  for k = LOG_DAYS - 1, 0, -1 do
    table.insert(log, read(dir, "log/" .. os.date("!%Y-%m-%d", os.time() - k * DAY) .. ".md"))
  end

  res.messages = {
    hidden("About the user:\n" .. read(dir, "profile.md")),
    hidden("Log:\n" .. table.concat(log)),
    hidden("Notes on work in progress:\n" .. read(dir, "notes.md")),
  }
  table.move(recent, 1, #recent, #res.messages + 1, res.messages)
  return res
end)
```

This layer updates the previous checkpoint rather than summarizing it again,
and frames it as a handoff. `req.previous` reaches it because its own layer
wrote that checkpoint. Its `lua/prompts.lua` returns `system`, `template`,
`update`, `header` and `resume`:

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

On an overflow, maki retries with less `input`: it collapses tool results,
then drops the oldest rounds. The prompt, and so the checkpoint, stays whole.
A layer that must fit a small compaction model can trim the oldest turns of
`req.input` itself, until `req:estimate` of the input, prompt and system
leaves room for the reply in `maki.model.info(req.model).context_window`.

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

An item is `{ text, label, score }`. The row shows `text`, and Enter puts it and
a space in place of the mention. An item whose `text` does not fit on one row is
left out: one with a line break or another control character, a character that
hides or reorders text, or more than 120 bytes. `label` is optional and only
shown: it is drawn dim after `text` on the same row and cut to 60 characters.
Rows sort by `score`, highest first. File rows score `0` and win ties, so use a
positive score to rank above them.

On each keystroke, maki asks every source for that trigger in parallel and
shows rows as they arrive. A newer keystroke replaces the query, and a source
that has not answered within one second is left out. `ctx.cancelled()` turns
true at that point, so a long loop can stop early. `ctx` also carries
`trigger`, `session_id`, and `cwd`. A source that throws or returns `nil, err`
shows no rows, and the error is logged.

`complete` runs with the permissions of the plugin that wrote it, so the example
needs `run` as well.

The popup does not open on a `!` line. Completion holds no `run`, so Enter
would refuse a shell line it completed.

## Permission prompt

`permission.prompt` fires where the permission prompt would show, once the
rules and YOLO have had their say. The prompt is its default, so a layer either
answers for the user or passes the call on:

```lua
maki.api.set_slot("permission.prompt", function(prev, req, ctx)
  if req.tool == "bash" and req.input.command:match("^git status") then
    return { decision = "allow" }
  end
  return prev(req, ctx)
end)
```

`req` carries `tool`, `tool_id`, `input` and the `scopes` the prompt would ask
about. A layer answers `decision = "allow"` or `decision = "deny"`, and a
`"deny"` may carry `guidance`, which the model reads under the plugin's name
rather than as the user's words. Anything else leaves the call to the prompt.

A verdict settles the call in front of it and records nothing. The prompt's
own answers, like `"allow_session"` or `"allow_always_global"`, write rules,
so a layer cannot give them. Allowing `git status` with `allow_session` would
leave a `git *` rule behind, and a later `git push --force` would never reach
the layer. To avoid asking its model about the same call twice, a layer can
cache the exact scopes on its own side.

An escalated call never reaches the layers. When another plugin's
`tool.*.input` layer returns `ask`, it sent that call to a human on purpose,
and no `permission.prompt` layer may answer it. Under YOLO those escalated
calls are the only ones that would reach a layer at all.

`ctx` is the agent ctx of the call. `ctx:session_id()` and `ctx:task_id()` say
whose call it is, a subagent included, and `maki.agent.session(ctx, ...)` with
no tools can ask a model, billed to that session.

When a layer allows a call, its tool row shows which plugin allowed it, since
the user never saw a prompt. A call inside `batch` gets the mark on its own
line, and a call inside `code_execution` puts it on the script's row. A layer
that throws, answers something the prompt does not offer, or is still running
after the same 60 second window, leaves the call to the prompt. Where nobody
can answer a prompt, as with `maki -p`, the default denies, the same as without
a layer. Wrapping costs the same as a `tool.<name>.input` layer, see the
[price table](#rules).

## Plugin slots

A plugin can define an extension point of its own with
[`declare_slot`](/docs/lua-api/#maki-api-declare_slot). The declaring plugin
owns the name and supplies the default, and wraps its own slot for free. A
layer from any other plugin steers a chain the owner's callers trust, so it
pays, and the owner sets the price, because the owner is the only one who knows
what its default does with the arguments:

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

`capability` is a list of permission names, and a layer needs all of them. An
empty list is free for anyone. Leaving `capability` out charges every
permission, because the owner made no promise about what its default does. You
can only name permissions your own plugin holds.

The rule is the one the `tool.*` slots use, and it is read the same way: every
call re-reads what each layer's plugin holds, so a layer registered by a plugin
without the grant is skipped and the call carries on, and a reload that narrows
a plugin's permissions costs it the layer on the next call.

A slot name belongs to the plugin that declared it for as long as maki runs.
Unloading the owner stops the chain firing, but does not free the name: nobody
else can take it over, or re-declare it at a cheaper price and inherit the
layers that trusted the old one.

Names starting with `tool.`, `ui.`, `agent.`, and `permission.` are reserved for
maki, which fires them at points whose ordering it guarantees.

Use `maki.api.get_slots()` to see who owns and who wraps each slot.

The built-in `index` plugin declares `index.languages`. A
[language pack](/docs/language-packs/#the-index-languages-slot) layers it to
teach `index` a new language.

## Limits

A layer has no agent context, so `maki.agent.call_tool` and
`maki.agent.session` are out of reach inside one. Read files, run jobs, and
decide from those.
