-- Policy for the Python interpreter: which tools it may call, what the model
-- sees (via the `describe(dctx)` callback), and the preamble. The sandbox and
-- dispatch live in Rust, which exposes primitives only (`maki.api.get_tools`,
-- `maki.agent.call_tool`); orchestration policy is here.

local ToolView = require("@maki/tool_view")
local output_limits = require("@maki/output_limits")
local partial = require("@maki/partial")

local MAX_SCRIPT_LINES = 2000
local OPEN_READ_CHECK_LINES = 1
local READ_INPUT_SLOTS = { "tool.read.input", "tool.*.input" }
local LIST_INPUT_SLOTS = { "tool.list.input", "tool.*.input" }
local OPEN_READ_HOOKED_ERR = "open() cannot read while a plugin hooks the read tool, call read() instead"
local INSPECT_HOOKED_ERR = "os and pathlib cannot look at files while a plugin hooks the list tool, call list() instead"
local MKDIR_HINT = ", create the directory with a shell command instead"
local OPEN_APPEND_UNSUPPORTED_ERR = "open() cannot append because the write tool has no append option"
local NO_OUTPUT = "(no output)"
local CANCELLED_ERR = "cancelled"
local TIME_LIMIT_SUBSTR = "time limit exceeded"
-- Same marker the batch tool uses for a failed child, so a failure reads the
-- same wherever the model meets it.
local ERROR_PREFIX = "[ERROR] "
local ASYNCIO_GATHER = "asyncio.gather"
local GATHER_HINT = "\n\nHint: `gather(...)` keeps the other results, returning `"
  .. ERROR_PREFIX
  .. "...` for the failed call."
-- Mistakes the description leaves out to save tokens on every request: the
-- hint costs tokens only when the model actually makes one. Each key is a
-- pattern for the start of the exception line, the first unindented line under
-- the traceback header. A source preview is indented and a tool's error text
-- sits behind `RuntimeError: <tool>: `, so neither can match, and neither can
-- the later lines of a multi-line message.
local EXCEPTION_LINE = "\n(%S[^\n]*)"
local TOOLS_MODULE_HINT = "\n\nHint: tools are globals, call them directly. There is no `tools` module."
local ASYNCIO_HINT = "\n\nHint: asyncio here has only `gather`, `run` and `sleep`."
local MEMORY_ERROR = "MemoryError: memory limit exceeded"
local SHARED_MEMORY_NOTE = "another run was using the memory limit"
local MEMORY_HINT =
  "\n\nHint: the sandbox was emptied, globals from earlier runs are gone. They count toward the memory limit, free one with `name = None`."
local LOST_GLOBALS_HINT =
  "\n\nHint: this run started with an empty sandbox. Globals do not survive a restart or a resumed session."
local SEPARATE_SANDBOX_NOTE =
  "\n\nNote: another run of yours had the sandbox, so this one ran in a separate one: it saw no globals and kept none."
local MISSING_MODULE_HINT =
  "\n\nHint: the sandbox has only part of the stdlib, and what is there can lack arguments. For more, run Python in a shell."
-- Monty only knows a built-in method as part of a call (pydantic/monty#1107),
-- so `key=d.get` fails as if the method were missing. A method the script does
-- call is a real mistake, like `.get()` on a tool result, which is a string.
local METHOD_VALUE_HINT =
  "\n\nHint: a built-in method can be called here but not passed as a value, like `key=d.get`. Use a lambda: `key=lambda k: d[k]`."
local MISSING_ATTRIBUTE = "'(%l+)' .*has no attribute '([%w_]+)'$"
local IDENTIFIER_CHAR = "[%w_]"
local CALL_OPEN = "^%s*%("
-- The methods someone would hand to `key=`, `map` or `filter`. A name that
-- is none of them is a field that does not exist, like `.stdout` on a tool
-- result, and no lambda fixes that.
local BUILTIN_METHODS = {
  str = "upper lower strip lstrip rstrip split rsplit splitlines join replace startswith endswith find rfind index count format encode title capitalize casefold swapcase isdigit isalpha isalnum isspace isupper islower zfill partition rpartition removeprefix removesuffix",
  dict = "get keys values items pop setdefault update copy __getitem__ __contains__",
  list = "append extend insert pop remove index count sort reverse copy __getitem__ __contains__",
  set = "add discard remove pop update union intersection difference issubset issuperset copy __contains__",
}

local function is_builtin_method(type_name, name)
  for method in (BUILTIN_METHODS[type_name] or ""):gmatch("%S+") do
    if method == name then
      return true
    end
  end
  return false
end

local function passed_as_value(exception, code)
  local type_name, name = exception:match(MISSING_ATTRIBUTE)
  if not is_builtin_method(type_name, name) then
    return false
  end
  for after in code:gmatch("%." .. name .. "()") do
    if not code:sub(after, after):match(IDENTIFIER_CHAR) and not code:match(CALL_OPEN, after) then
      return true
    end
  end
  return false
end

local ERROR_HINTS = {
  { "^ModuleNotFoundError: No module named 'tools'", TOOLS_MODULE_HINT },
  { "^ModuleNotFoundError: No module named", MISSING_MODULE_HINT },
  { "^NameError: name 'tools' is not defined", TOOLS_MODULE_HINT },
  { "^NameError: name", LOST_GLOBALS_HINT, empty_sandbox_only = true },
  { "^AttributeError: module 'asyncio' has no attribute", ASYNCIO_HINT },
  { "^ImportError: cannot import name '[^']*' from 'asyncio'", ASYNCIO_HINT },
  { "^AttributeError: '%l+' object has no attribute", METHOD_VALUE_HINT, when = passed_as_value },
  { "^AttributeError: type object '%l+' has no attribute", METHOD_VALUE_HINT, when = passed_as_value },
}
-- `asyncio.gather` cancels its siblings the moment one call raises, throwing away
-- results the model already paid for, so `gather` awaits each call in its own
-- `try` instead. Awaiting one at a time is still concurrent: every call was made
-- before the first await, so they all sit pending and the host dispatches them in
-- one batch. Tasks look like the obvious fix, but monty 0.0.21 fails the whole
-- gather on an external call error rather than raising inside the awaiting task,
-- and a coroutine wrapper is lazy, so a call handed over that way would run alone.
-- Only `RuntimeError` is caught, the shape a failed tool call arrives in; a
-- TypeError from the script itself must still stop the run.
local PREAMBLE = ([[
import re
import asyncio
import sys
import os
import json
import pathlib
async def gather(*calls):
    if len(calls) == 1 and isinstance(calls[0], list):
        calls = calls[0]
    results = []
    for c in calls:
        try:
            results.append(await c)
        except RuntimeError as e:
            results.append('%s' + str(e))
    return results
]]):format(ERROR_PREFIX)
local TOOLS_HEADER = "\n\nAvailable tools (async Python functions, keyword args only):\n"
local WORKFLOW_TOOLS_NOTE =
  "\nWorkflow mode: orchestrate subagents from this script. Await every `task(...)` call and use `gather(task(...), task(...))` for parallel fan-out. Pass `output_schema` to task for machine-readable results (a JSON string, parse with `json.loads`).\n"
local WORKFLOW_OFF_NOTE = "\nNot callable: %s\n"
-- MCP names and schemas already sit in the tool array (or the tool_search
-- catalog), so point at those instead of repeating them here.
local MCP_NOTE =
  "\nMCP tools are callable too, with the arguments their definitions declare. Hyphens become underscores (`srv__get-docs` is `srv__get_docs`).\n"
local CALLABLE_TOOLS_ERR = "cannot list callable tools: "
-- `alias` covers hyphens; what is left is a name no substitution can fix, like
-- a leading digit. Binding it would raise a SyntaxError the model cannot act on.
local PY_IDENTIFIER = "^[%a_][%w_]*$"
local PY_TYPES = { string = "str", integer = "int", boolean = "bool", array = "list" }

local opts = maki.api.register_options(output_limits.extend({
  timeout_secs = {
    default = 30,
    min = 5,
    desc = "Time budget of a script in seconds. Waiting on tool calls does not count. A call's `timeout` param overrides it.",
  },
  max_memory_mb = {
    default = 128,
    min = 10,
    desc = "Memory limit for the Python sandbox (MB). Globals kept from earlier runs count toward it.",
  },
}))

-- `sandboxes[session_id]`: the Python sandbox that holds the main agent's
-- globals between runs. It lives in memory, so a restart, a resumed session
-- and `/reload` all start empty. Subagents get a fresh sandbox per run: they
-- share one memory bill with the script that waits for them, and outside the
-- TUI nothing says when one has ended, so theirs would pile up.
local sandboxes = {}
local MAIN_TASK = "main"
local SESSION_BUSY_ERR = "session is busy with another run"
local BYTES_PER_MB = 1024 * 1024
-- Copying a list of dicts through `json.dumps` and `json.loads` peaks at about
-- 2.5 times its size, so past this share of the limit a run can no longer
-- copy what the sandbox holds, and going over the limit empties it.
local KEPT_WARN_SHARE = 0.4
local KEPT_NOTE =
  "\n\nNote: globals hold %d MB of the %d MB memory limit, and a run that goes over it empties the sandbox. Free what you no longer need with `name = None`."

-- The second value says whether the sandbox is new, so a name the script
-- misses may be one an earlier sandbox of this agent had.
local function sandbox_of(ctx)
  local sid = ctx:session_id()
  if not sid or ctx:task_id() ~= MAIN_TASK then
    return nil, false
  end
  local existing = sandboxes[sid]
  sandboxes[sid] = existing or maki.interpreter.session({ max_memory_mb = opts.max_memory_mb, preamble = PREAMBLE })
  return sandboxes[sid], existing == nil
end

local function kept_note(sandbox)
  local kept_mb = ((sandbox and sandbox:kept_bytes()) or 0) / BYTES_PER_MB
  if kept_mb <= opts.max_memory_mb * KEPT_WARN_SHARE then
    return ""
  end
  return KEPT_NOTE:format(kept_mb, opts.max_memory_mb)
end

local function new_view(ctx, buf)
  return ToolView.new(buf, { max_lines = ctx:tool_output_lines().code_execution or 3 })
end

-- One body builder for every path (start preview, handler, restore), so the
-- script renders the same no matter which lifecycle callbacks ran. The
-- header is always rebuilt from scratch; nothing mutates existing lines.
local function build_body(ctx, code)
  local lines = maki.split(code:gsub("\n+$", ""), "\n")
  local hl
  local buf = maki.ui.buf()
  local view = new_view(ctx, buf)

  local function header()
    local total = #lines
    local shown = view.expanded and total or math.min(total, MAX_SCRIPT_LINES)
    local fmt = ToolView.line_nr_fmt(shown) .. " "
    local out = {}
    for i = 1, shown do
      local spans = { { string.format(fmt, i), "line_nr" } }
      for _, seg in ipairs(hl and hl[i] or { { lines[i] } }) do
        spans[#spans + 1] = seg
      end
      out[#out + 1] = spans
    end
    if shown < total then
      out[#out + 1] = { { "... (" .. (total - shown) .. " lines) (click to expand)", "dim" } }
    end
    return out
  end

  view:set_header(header())
  -- Flip the flag directly: `toggle` would flush the old header first, and
  -- each flush walks every line of a script this long.
  buf:on("click", function()
    view.expanded = not view.expanded
    view:set_header(header())
  end)

  local function highlight()
    local highlighted = maki.ui.highlight(table.concat(lines, "\n"), "py")
    if highlighted then
      hl = highlighted
      view:set_header(header())
    end
  end
  return buf, view, highlight
end

local description = [[Execute Python in a sandbox where every tool is an async function.

Use for chained/dependent tool calls and filtering/processing results, e.g. filtering web tool output. **DRAMATICALLY** cheaper than sequential tool calls!

- All tools are async and return strings: `result = await read(path='file.txt', offset=1, limit=0)`. Parse output yourself.
- Tool results are complete. Only what you print/return is capped.
- Concurrency: `a, b = await gather(read(path='a.py', offset=1, limit=0), grep(pattern='x'))`. Pass calls directly, never wrapped in `async def`. A failed call returns `[ERROR] ...` in its slot.
- Available libs: re, asyncio, sys, os, json, pathlib, base64, collections, csv, dataclasses, datetime, decimal, functools, hashlib, itertools, math, random, statistics, time, tomllib. No other imports, no network access. `re` has no `subn`. `open()` works on text files, without `errors=`, and `os`/`pathlib` can stat, list, walk, glob and mkdir.
%s
- 30s script timeout (`timeout` param); time awaiting tool calls doesn't count.
- Skip it when a single tool call needs no transformation.
- NOT a thinking scratchpad. Reason in your response text.
]]

local KEEPS_GLOBALS = "- Globals persist between runs: keep fetched data in a variable instead of fetching it again."
local FRESH_SANDBOX = "- Fresh sandbox each run: no state persists between executions."
local MAIN_AUDIENCE = "main"

local schema = {
  type = "object",
  required = { "code" },
  additionalProperties = false,
  properties = {
    {
      name = "code",
      type = "string",
      description = "Python code. Tools return strings, not objects, and you MUST await every call: `result = await read(path='/file', offset=1, limit=0)`.",
    },
    { name = "timeout", type = "integer", description = "Script execution timeout in seconds (default 30)" },
  },
}

local examples = {
  {
    code = [[files = (await glob(pattern='**/*.rs')).strip().split('\n')
results = await gather(*[read(path=f, offset=1, limit=0) for f in files if f.strip()])
for f, c in zip(files, results):
    if 'fn main' in c: print(f)]],
  },
  {
    code = [[result = await grep(pattern='TODO', include='*.rs')
print(f"{len(result.strip().splitlines())} TODOs found")]],
  },
  {
    code = [[content = await webfetch(url='https://example.com/docs')
for line in content.splitlines():
    if 'auth' in line.lower(): print(line)]],
  },
}

-- Shared predicate for describe and handler so advertised == callable.
-- The interpreter is a calling convention, not a capability grant: a read-only
-- subagent must not reach edit/write through Python.
local function interpreter_tools(tools, audience, workflow)
  local out = {}
  for _, t in ipairs(tools) do
    local aud = {}
    for _, a in ipairs(t.audiences) do
      aud[a] = true
    end
    if aud[audience] and (aud.interpreter or (workflow and aud.workflow)) then
      t.workflow_only = not aud.interpreter
      out[#out + 1] = t
    end
  end
  return out
end

local function matches_filter(name, dctx)
  if dctx.only then
    for _, n in ipairs(dctx.only) do
      if n == name then
        return true
      end
    end
    return false
  end
  if dctx.except then
    for _, n in ipairs(dctx.except) do
      if n == name then
        return false
      end
    end
  end
  return true
end

local function signature(t)
  local schema_props = (t.schema and t.schema.properties) or {}
  local required = {}
  for _, r in ipairs((t.schema and t.schema.required) or {}) do
    required[r] = true
  end
  local names = {}
  for pname in pairs(schema_props) do
    names[#names + 1] = pname
  end
  table.sort(names, function(a, b)
    local ra, rb = required[a] or false, required[b] or false
    if ra ~= rb then
      return ra
    end
    return a < b
  end)
  local params = {}
  for _, pname in ipairs(names) do
    local ptype = PY_TYPES[schema_props[pname].type] or "any"
    params[#params + 1] = required[pname] and (pname .. ": " .. ptype) or (pname .. ": " .. ptype .. " = None")
  end
  return "- " .. t.name .. "(" .. table.concat(params, ", ") .. ") -> str"
end

-- Keep cheap: runs on every request build. get_tools skips descriptions
-- to avoid recursion from describe callbacks.
local function describe(dctx)
  local state_line = dctx.audience == MAIN_AUDIENCE and KEEPS_GLOBALS or FRESH_SANDBOX
  local parts = { description:format(state_line), TOOLS_HEADER }
  local has_workflow_only, gated = false, {}
  -- Ask as if workflow were on, then hold back what it would unlock: those
  -- names are listed as not callable, so the model stops trying them.
  for _, t in ipairs(interpreter_tools(maki.api.get_tools(), dctx.audience, true)) do
    if matches_filter(t.name, dctx) then
      if t.workflow_only and not dctx.workflow then
        gated[#gated + 1] = t.name
      else
        has_workflow_only = has_workflow_only or t.workflow_only
        parts[#parts + 1] = signature(t) .. "\n"
      end
    end
  end
  if has_workflow_only then
    parts[#parts + 1] = WORKFLOW_TOOLS_NOTE
  end
  if #gated > 0 then
    parts[#parts + 1] = WORKFLOW_OFF_NOTE:format(table.concat(gated, ", "))
  end
  if dctx.mcp then
    parts[#parts + 1] = MCP_NOTE
  end
  return table.concat(parts)
end

-- Publishes the script before the permission prompt paints. Highlight is
-- awaited inline: an async task from here could outlive ToolDone on fast
-- auto-allowed runs and bake a stale script-only snapshot.
local function start(input, ctx)
  local buf, _, highlight = build_body(ctx, input.code)
  ctx:live_buf(buf)
  highlight()
end

local function hooked(slot_names)
  local slots = maki.api.get_slots()
  for _, name in ipairs(slot_names) do
    if slots[name] and #slots[name].fillers > 0 then
      return true
    end
  end
  return false
end

-- `open()` rides on the read and write tools, so hooks, plugins that replace
-- them, permission prompts, the file lock and plan mode all still apply. The
-- read tool numbers and caps lines, so we ask it for one line just to get its
-- yes and record the read, then take the real content straight from disk.
-- A read hook may have pointed that check at another file, so while one is
-- installed we refuse rather than read the path it steered away from.
-- A replacement write tool without `append` would drop the flag and overwrite
-- the file, so appends are refused there.
-- Metadata and listings follow the list tool the same way, minus the call,
-- since it never prompts and a walk would make one call per directory. mkdir
-- has no tool of its own, so it only goes where the write tool would go
-- without asking. The sandbox looks before it creates, so mkdir also needs
-- `inspect`.
local function file_access(tools, schemas, ctx)
  local files = {}
  if tools.read then
    files.read = function(path)
      if hooked(READ_INPUT_SLOTS) then
        return nil, OPEN_READ_HOOKED_ERR
      end
      local _, err = tools.read({ path = path, offset = 1, limit = OPEN_READ_CHECK_LINES })
      if err then
        return nil, err
      end
      return maki.fs.read(maki.fs.abspath(path))
    end
  end
  if tools.write then
    local can_append = (schemas.write.properties or {}).append ~= nil
    files.write = function(path, content, append)
      if append and not can_append then
        return nil, OPEN_APPEND_UNSUPPORTED_ERR
      end
      return tools.write({ path = path, content = content, append = append })
    end
    files.mkdir = function(path, parents)
      local _, err = ctx:can_write(path)
      if err then
        return nil, err .. MKDIR_HINT
      end
      return maki.fs.mkdir(path, { parents = parents })
    end
  end
  if tools.list then
    files.inspect = function()
      if hooked(LIST_INPUT_SLOTS) then
        return nil, INSPECT_HOOKED_ERR
      end
      return true
    end
  end
  return files
end

local function handler(input, ctx)
  local started_at = os.time()
  local timeout = input.timeout or opts.timeout_secs

  local buf, view, highlight = build_body(ctx, input.code)
  ctx:live_buf(buf)
  maki.async.run(highlight)

  view:append({ { "Waiting for output...", "dim" } })

  local max_lines, max_bytes = output_limits.resolve(opts, ctx)

  local waiting = true
  local collected = output_limits.collector(max_lines, max_bytes)
  local function show(line)
    if waiting then
      waiting = false
      view:clear()
    end
    collected:append(line)
    view:append(line)
  end

  -- Memoized, because a cancel reaches us twice: once through the hook and
  -- again as the interpreter's error, and the view is painted only once.
  local cut_reply
  local function cut(reason)
    cut_reply = cut_reply or partial.cut(view, collected:result(), reason, timeout, started_at)
    return cut_reply
  end

  -- Only for a handler still parked when the host gives up on it: normally
  -- the interpreter sees the cancel and we return the partial reply below.
  maki.async.on_cancel(function(reason)
    ctx:finish(cut(reason))
  end)

  -- Registry, MCP and host tools in one list, already filtered by
  -- `disabled_tools`, each entry carrying the audience of the tool a call to
  -- that name would really reach.
  local callable, callable_err = maki.agent.callable_tools(ctx)
  if callable_err then
    return { llm_output = CALLABLE_TOOLS_ERR .. callable_err, is_error = true }
  end

  local tools, schemas = {}, {}
  for _, t in ipairs(interpreter_tools(callable, ctx:audience(), ctx:workflow())) do
    local bind, name = t.alias or t.name, t.name
    if bind:match(PY_IDENTIFIER) then
      schemas[bind] = t.schema or {}
      tools[bind] = function(tool_input)
        if t.workflow_only then
          return maki.agent.call_tool(ctx, name, tool_input)
        end
        -- The script clock stops while a tool call is awaited, so an explicit
        -- longer timeout on the call has to win over the script budget.
        local explicit = type(tool_input) == "table" and tonumber(tool_input.timeout) or nil
        local deadline = math.max(timeout, explicit or 0)
        return maki.agent.call_tool(ctx, name, tool_input, { timeout = deadline })
      end
    end
  end

  local sandbox, empty_sandbox = sandbox_of(ctx)
  local run_opts = {
    session = sandbox,
    timeout = timeout,
    max_memory_mb = opts.max_memory_mb,
    preamble = PREAMBLE,
    on_output = show,
    tools = tools,
    files = file_access(tools, schemas, ctx),
  }
  local result, err = maki.interpreter.run(input.code, run_opts)
  -- Parallel calls of one agent cannot share its sandbox, so every call but
  -- the first runs in one of its own and keeps nothing. The reply says so,
  -- or the model would look for those globals in a later run.
  local note = ""
  if err == SESSION_BUSY_ERR then
    run_opts.session, empty_sandbox, note = nil, false, SEPARATE_SANDBOX_NOTE
    result, err = maki.interpreter.run(input.code, run_opts)
  end

  if err then
    if err == CANCELLED_ERR then
      return cut("cancelled")
    end
    if err:find(TIME_LIMIT_SUBSTR, 1, true) then
      return cut("timeout")
    end
    if waiting then
      view:clear()
    end
    view:append_text(err)
    view:finish()
    -- The run is already paid for, so point a script that reached for
    -- `asyncio.gather` at the wrapper that would have kept its other results.
    local hint = input.code:find(ASYNCIO_GATHER, 1, true) and GATHER_HINT or ""
    local exception = err:match(EXCEPTION_LINE) or ""
    for _, entry in ipairs(ERROR_HINTS) do
      local applies = exception:find(entry[1])
        and (not entry.when or entry.when(exception, input.code))
        and (empty_sandbox or not entry.empty_sandbox_only)
      if applies then
        hint = hint .. entry[2]
        break
      end
    end
    local emptied = err:find(MEMORY_ERROR, 1, true) and not err:find(SHARED_MEMORY_NOTE, 1, true)
    if run_opts.session and emptied then
      hint = hint .. MEMORY_HINT
    end
    hint = hint .. note .. kept_note(run_opts.session)
    return { llm_output = output_limits.cut_middle(err .. hint, max_lines, max_bytes), is_error = true, body = buf }
  end

  if result.output then
    show("return: " .. result.output)
  end

  -- Every line already went through `show`, so the collector holds the
  -- reply and a finished run keeps its tail just like a cut one. Full mode
  -- promises the whole output, so a cut there is an error.
  local over_full_limit = not max_bytes and collected:truncated()
  local llm_output = collected:result()
  if llm_output == "" then
    llm_output = NO_OUTPUT
    view:clear()
    view:append({ { "No output", "dim" } })
  elseif over_full_limit then
    llm_output = llm_output .. "\n" .. output_limits.FULL_LIMIT_NOTE
  end
  view:finish()

  return { llm_output = llm_output .. note .. kept_note(run_opts.session), is_error = over_full_limit, body = buf }
end

local function header(input)
  local lines = select(2, input.code:gsub("\n", "\n")) + 1
  return lines .. " lines"
end

local function restore(input, output, is_error, ctx)
  local buf, view, highlight = build_body(ctx, input.code)
  if is_error then
    view:append(output)
  elseif output == NO_OUTPUT then
    view:append({ { "No output", "dim" } })
  else
    view:append_text(output)
  end
  view:finish()
  highlight()
  return buf
end

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Use **code_execution** for dependent/chained calls or filtering large tool outputs.",
})

maki.api.register_prompt_hint({
  slot = "efficient_tools",
  content = "code_execution",
})

maki.api.register_tool({
  name = "code_execution",
  description = description:format(KEEPS_GLOBALS),
  describe = describe,
  schema = schema,
  examples = examples,
  kind = "execute",
  audiences = { "main", "research_sub", "general_sub" },
  start_annotation = { field = "timeout", kind = "timeout" },
  start = start,
  handler = handler,
  header = header,
  restore = restore,
})

maki.api.create_autocmd("SessionEnd", {
  callback = function(ev)
    sandboxes[ev.data.session_id] = nil
  end,
})
