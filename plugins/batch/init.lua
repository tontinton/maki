-- Concurrent tool dispatch. Rules that keep this file boring to debug:
--
--   1. `children` is the single source of truth: llm output, UI lines,
--      persisted state, and click routing are all pure functions of it.
--   2. Every child ends through one door, `Batch:settle`, which refuses
--      to run twice, so status, output, and body buf never disagree.
--   3. Once a `Batch` owns the children, only its methods touch them,
--      and each method ends with a rerender, so the screen never goes
--      stale.
--   4. Child handles from `get_tool` come isolated and normalized by the
--      host: a broken child degrades to plain rendering, never sinks the
--      batch.

local ToolView = require("maki.tool_view")

local MAX_BATCH_SIZE = 25
local BODY_INDENT = "  "
-- The chat's gutter takes 2 columns on the left, and the right edge keeps the
-- same free, as in card.rs.
local ROW_CHROME_COLS = 4
local MIN_ROW_COLS = 20
-- The user wants to read why a child failed, so that row may wrap. But some
-- servers answer with a whole HTML page, and that would bury the batch.
local FAILED_SCREEN_LINES = 4
local ELLIPSIS = "…"
local RULE_CHAR = "─"
local ANNOTATION_SEP = " · "
local MARKDOWN_FORMAT = "markdown"
-- As Markdown, so whoever shows the batch draws it as wide as its own screen.
local RULE = { { "---" }, layout = { type = MARKDOWN_FORMAT, lines = 1 } }
-- A frame of the spinner beside a running child.
local REDRAW_MS = 80
-- Same floor as the host's plain text path. Errors and tools without a view
-- end up in this fallback with no line count in their header, so a limit of
-- 0 still shows their first line.
local MIN_PLAIN_LINES = 1
local ERROR_PREFIX = "[ERROR] "
local EMPTY_ERROR = "provide at least one tool call"
local NESTED_ERROR = "cannot nest batch inside batch"
local CANCELLED_ERROR = "cancelled"
local DISCARDED_ERROR = string.format("maximum of %d tools per batch", MAX_BATCH_SIZE)
local WAITING_FMT = "batch is waiting on %s"
local NOTHING_RUNNING = "batch has no running tool left to move"
local MOVED_HEADER = "Still running in the background, each reports back as it finishes:"
local BACKGROUND_PARAM = "background"
local COMPACT = { compact = true }
local FOREGROUND_NOTE = "[Could not start in the background (%s). Ran in the foreground.]\n\n"
local MOVED_ITEM_FMT = "- %s"
local MOVED_ITEM_HEADER_FMT = ": %s"
local TASK_ID_FMT = " (task %s)"
local SECTION_FMT = "## %s\n"
local SECTION_PAT = "^## (.+)$"

-- Anchored pattern matching exactly what a `%d`-only format produces, so
-- the no-state parser can never drift from the render formats below.
local function fmt_to_pat(fmt)
  local pat = fmt:gsub("%%d", "\1"):gsub("[%^%$%(%)%.%[%]%*%+%-%?%%]", "%%%0"):gsub("\1", "%%d+")
  return "^" .. pat .. "$"
end

local SUMMARY_MIXED_FMT = "Executed %d/%d successfully. %d failed."
local SUMMARY_ALL_OK_FMT = "All %d tools executed successfully."
local SUMMARY_PATS = { fmt_to_pat(SUMMARY_ALL_OK_FMT), fmt_to_pat(SUMMARY_MIXED_FMT) }
local RESETTLE_FMT = "batch: child %s settled twice (%s -> %s)"

local STATUS = { PENDING = "pending", RUNNING = "running", SUCCESS = "success", ERROR = "error" }
local TERMINAL = { [STATUS.SUCCESS] = true, [STATUS.ERROR] = true }
local PART_STATUS = {
  [STATUS.PENDING] = "working",
  [STATUS.RUNNING] = "working",
  [STATUS.SUCCESS] = "done",
  [STATUS.ERROR] = "error",
}
-- A child the stop cut short did not fail on its own, so it reads cancelled.
local CANCELLED_PART = "cancelled"
local INDICATOR = {
  [STATUS.PENDING] = { "○ ", "dim" },
  [STATUS.RUNNING] = { "· ", "spinner" },
  [STATUS.SUCCESS] = { "● ", "tool_success" },
  [STATUS.ERROR] = { "● ", "tool_error" },
}
local CANCELLED_INDICATOR = { "● ", "tool_cancelled" }
-- Matches maki-ui's header_prefix: an empty header drops the trailing space.
local TOOL_PREFIX_FMT = "%s> "
local TOOL_PREFIX_BARE_FMT = "%s>"

local description = string.format(
  [[Executes multiple independent tool calls concurrently to reduce round-trips.

ALWAYS USE THE BATCH TOOL WHEN YOU HAVE MULTIPLE INDEPENDENT TOOL CALLS. This dramatically improves performance.

Rules:
- 1-%d tool calls per batch
- All calls run in parallel; order NOT guaranteed
- Partial failures do not stop other calls
- Do NOT nest batch inside batch
- Do NOT use for dependent operations or when filtering results (use code_execution)]],
  MAX_BATCH_SIZE
)

local schema = {
  type = "object",
  properties = {
    {
      name = "tool_calls",
      type = "array",
      description = "Array of tool calls to execute in parallel",
      required = true,
      items = {
        type = "object",
        description = "Tool invocation: { tool: string, parameters: object } or flat { tool: string, ...params }",
      },
    },
  },
}

local examples = {
  {
    tool_calls = {
      { tool = "glob", parameters = { pattern = "src/**/*.ts" } },
      { tool = "grep", parameters = { pattern = "import", include = "*.ts" } },
      { tool = "index", parameters = { path = "/project/index.ts" } },
    },
  },
}

--- Input normalization (pure) ---------------------------------------------

-- Models send entries in two shapes, { tool, parameters } and flat
-- { tool, ...params }, so accept either, or even both merged, as long
-- as no key appears twice.
local function normalize_entry(entry)
  if type(entry) ~= "table" then
    return nil, "batch entry must be an object"
  end
  local tool = entry.tool
  if type(tool) ~= "string" then
    return nil, "batch entry missing 'tool'. Each entry needs a tool name: { tool = \"read\", parameters = {...} }."
  end
  -- Lua twin of `canonical_tool_name` (streaming.rs): strip GPT's
  -- `functions.` prefix so headers and the nested-batch guard match.
  tool = tool:match("^functions%.(.+)") or tool
  local rest = {}
  local has_rest = false
  for k, v in pairs(entry) do
    if k ~= "tool" and k ~= "parameters" then
      rest[k] = v
      has_rest = true
    end
  end
  local nested = entry.parameters
  local params
  if nested == nil then
    if not has_rest then
      return nil, "batch entry missing 'parameters'"
    end
    params = rest
  elseif not has_rest then
    params = nested
  elseif type(nested) ~= "table" then
    return nil, "'parameters' must be an object when flat fields are also present"
  else
    params = rest
    for k, v in pairs(nested) do
      if params[k] ~= nil then
        return nil, "duplicate parameter '" .. k .. "' in both 'parameters' and flat fields"
      end
      params[k] = v
    end
  end
  return { tool = tool, params = params }
end

-- Whether {params} asks {tool} to run in the background. Only a tool that
-- offers that input counts, since another tool may use `background` for
-- something else.
local function wants_background(tool, params)
  if params[BACKGROUND_PARAM] ~= true then
    return false
  end
  local t = maki.api.get_tool(tool)
  return t ~= nil and table.find(t.background_params or {}, BACKGROUND_PARAM) ~= nil
end

--- Child presentation ------------------------------------------------------

local function line_text(line)
  local parts = {}
  for _, s in ipairs(line) do
    parts[#parts + 1] = s[1] or ""
  end
  return table.concat(parts)
end

-- Let the child tool draw its own header. A tool with none, or a broken
-- one, comes back nil; either way the plain tool name is enough.
local function header_spans(tool, params, opts)
  local t = maki.api.get_tool(tool)
  local spans = t and t.header and t.header(params, opts)
  return spans or { { tool, "tool" } }
end

-- The chat and the reason travel along so a child keying per-chat state
-- files the call where it would standalone. From the handler
-- `restore_reason` is nil, which reads as a rerender: the child's own
-- handler already ran.
local function child_ctx(ctx)
  return {
    tool_output_lines = ctx:tool_output_lines(),
    session_id = ctx:session_id(),
    task_id = ctx:task_id(),
    reason = ctx:restore_reason(),
  }
end

-- The child's own restore fn builds the body, fed the real is_error, so
-- a failed child looks exactly like the same tool run standalone. When
-- restore is missing, throws, or returns no buf, the ToolView fallback
-- follows the tool's `format`, so it still matches standalone.
-- The pcall is for the cancel sweep, which runs outside the coroutine,
-- where a restore that awaits raises instead of yielding. One child's
-- body must not stop the sweep from repainting the rest.
local function child_body_buf(c, cctx)
  local output = c.output or ""
  local is_error = c.status == STATUS.ERROR
  local t = maki.api.get_tool(c.tool)
  if t and t.restore then
    local ok, buf = pcall(t.restore, c.params, output, is_error, cctx)
    if ok and buf then
      return buf
    end
  end
  local tol = cctx.tool_output_lines
  local opts = { max_lines = math.max(tol[c.tool] or tol.other, MIN_PLAIN_LINES), keep = "head" }
  if t and t.format == MARKDOWN_FORMAT then
    return ToolView.restore_markdown(output, is_error, opts)
  end
  return ToolView.restore(output, opts)
end

-- Parsing plus per-entry policy: entries past MAX_BATCH_SIZE and nested
-- batches are born terminal (error), so they render but never run. Only
-- a malformed entry fails the batch as a whole, and that happens before
-- anything runs.
local function prepare_children(tool_calls)
  if type(tool_calls) ~= "table" then
    return nil, "tool_calls must be an array"
  end
  local children = {}
  for i, entry in ipairs(tool_calls) do
    local c, err = normalize_entry(entry)
    if not c then
      return nil, err
    end
    c.status = STATUS.PENDING
    if i > MAX_BATCH_SIZE then
      c.status, c.output = STATUS.ERROR, DISCARDED_ERROR
    elseif c.tool == "batch" then
      c.status, c.output = STATUS.ERROR, NESTED_ERROR
    end
    c.header = header_spans(c.tool, c.params)
    c.compact_header = header_spans(c.tool, c.params, COMPACT)
    -- A bash call without a description has an empty header.
    local title = line_text(c.header)
    c.label = title ~= "" and title or line_text(c.compact_header)
    children[i] = c
  end
  return children
end

--- Rendering (pure) ---------------------------------------------------------

local function indented(line)
  local out = { { BODY_INDENT }, layout = line.layout }
  for _, s in ipairs(line) do
    out[#out + 1] = s
  end
  return out
end

-- The divider a ToolView draws under its header is no news either: a
-- command with no output yet is still best told by the command.
local function is_blank(line)
  for _, s in ipairs(line) do
    if (s[1] or ""):gsub(RULE_CHAR, ""):find("%S") then
      return false
    end
  end
  return true
end

-- A child's newest non-blank row says what it does now: a task card's latest
-- step, a command's latest output line. Once it failed, that row is also why:
-- a command's error comes last, and so does a task's reason.
local function now_row(body)
  for row = #body, 1, -1 do
    if not is_blank(body[row]) then
      return row
    end
  end
  return nil
end

local function first_row(body)
  for row = 1, #body do
    if not is_blank(body[row]) then
      return row
    end
  end
  return nil
end

-- Cuts inside the span that crosses {cols} and drops the ones after it, so
-- every span left keeps its style, the way card.rs clips its rows. A folded
-- child may show only a part of what a `layout` spans, so the row goes without.
local function clipped(line, cols)
  if maki.ui.display_width(line_text(line)) <= cols then
    return if line.layout then table.move(line, 1, #line, 1, {}) else line
  end
  local out, room = {}, cols - maki.ui.display_width(ELLIPSIS)
  for _, s in ipairs(line) do
    local text = s[1] or ""
    local w = maki.ui.display_width(text)
    if w > room then
      out[#out + 1] = { maki.ui.truncate_text(text, room).head .. ELLIPSIS, s[2] }
      return out
    end
    out[#out + 1] = s
    room = room - w
  end
  return out
end

local function any_running(children)
  for _, c in ipairs(children) do
    if not TERMINAL[c.status] then
      return true
    end
  end
  return false
end

-- A bash body shows the command and its header does not, so a child whose
-- body is cut takes the compact header, which names the command. Then the
-- header is clipped, so the row and its annotation fit in {cut_cols}.
local function child_header_line(c, cut_cols)
  local header = cut_cols and c.compact_header or c.header
  local ind = c.stopped and CANCELLED_INDICATOR or INDICATOR[c.status]
  local prefix = line_text(header) == "" and TOOL_PREFIX_BARE_FMT or TOOL_PREFIX_FMT
  local spans = { { ind[1], ind[2] }, { prefix:format(c.tool), "tool_prefix" } }
  local notes = {}
  if c.annotation then
    notes[#notes + 1] = { " (" .. c.annotation .. ")", "tool_annotation" }
  end
  if c.usage then
    notes[#notes + 1] = { "  " .. c.usage, "dim" }
  end
  if cut_cols then
    local taken = maki.ui.display_width(line_text(spans) .. line_text(notes))
    header = clipped(header, math.max(cut_cols - taken, MIN_ROW_COLS))
  end
  table.move(header, 1, #header, #spans + 1, spans)
  return table.move(notes, 1, #notes, #spans + 1, spans)
end

-- nil doubles as the dirty flag: watch() sets it on buf swap and on
-- every change event, so there is no second flag to keep in sync.
local function child_body_lines(c)
  if not c.body_lines then
    local out = {}
    for _, bl in ipairs(c.buf:get_lines()) do
      out[#out + 1] = indented(bl)
    end
    c.body_lines = out
  end
  return c.body_lines
end

-- A subagent's answer is for the model, which sums it up for the user, so
-- its preview would only push the batch down. The task id dies with the run,
-- so a restored child knows it from the state instead.
local function is_subagent(c)
  return c.task_id ~= nil or c.subagent == true
end

-- A folded child shows few rows, and while it runs each is cut to one screen
-- line, so six busy children still fit a screen. A running subagent shows its
-- whole card, which keeps only as many rows as `plugins.task.live_lines`
-- asks. Any other running child shows what it does now, and a child that
-- failed on its own shows why. The rest show just their header until a click
-- opens them. Returns the rows, the first row's place in the child buf while it
-- runs, and whether the whole body is drawn.
local function child_rows(c, folds, cols)
  local body = c.buf and child_body_lines(c) or {}
  if not folds or c.open then
    return body, nil, true
  end
  local running = c.status == STATUS.RUNNING
  local last = (running or (c.status == STATUS.ERROR and not c.stopped)) and now_row(body)
  if not last then
    return {}, nil, false
  end
  local first = running and is_subagent(c) and first_row(body) or last
  local room = running and cols or cols * FAILED_SCREEN_LINES
  local rows = {}
  for row = first, last do
    rows[#rows + 1] = clipped(body[row], room)
  end
  return rows, running and first or nil, false
end

-- Lines and click ranges come out of the same pass, so the row -> child
-- map can never drift from what is on screen. Bodies come from each
-- child's cache, and headers are one line each, cheaper to rebuild than to
-- track.
-- While a child runs, the batch is a board of folded children. A moved batch
-- stays one for good: each result already came back as a notice, so
-- unfolding would only repeat them and make the row jump. A batch that
-- settled in place reads as a report, where only subagent children fold.
-- A rule parts every two children, so the spacing never shifts under the
-- reader's eye. It lies outside every range, so a click on it does nothing.
local function render_children(children, moved)
  local board = moved or any_running(children)
  local cols = math.max(maki.ui.terminal_size().cols - ROW_CHROME_COLS, MIN_ROW_COLS)
  local lines, ranges = {}, {}
  for i, c in ipairs(children) do
    if i > 1 then
      lines[#lines + 1] = RULE
    end
    local folds = board or is_subagent(c)
    local rows, now, full = child_rows(c, folds, cols)
    local first = #lines + 1
    lines[first] = child_header_line(c, not full and cols or nil)
    for _, l in ipairs(rows) do
      lines[#lines + 1] = l
    end
    ranges[i] = { first = first, last = #lines, now = now, full = full, folds = folds }
  end
  return lines, ranges
end

-- A subagent child is a task of its own. Its id is how the model messages
-- or stops it alone, and how it tells which result belongs to which task.
local function tool_label(c)
  return c.task_id and c.tool .. string.format(TASK_ID_FMT, c.task_id) or c.tool
end

-- batch_policy.rs pins this exact llm format; keep it byte-identical.
-- Returns the sections and how many of them failed, so the move receipt
-- can reuse them without the summary line.
-- Only a moved batch's final reply passes `named`, so each subagent in it
-- shows the id from its receipt line. That reply reaches the model as a
-- notice, and restore never reads notices. The row's own result keeps plain
-- `## tool` headers, so restore still parses it, in old builds too.
local function render_sections(children, named)
  local out = {}
  local failed = 0
  for _, c in ipairs(children) do
    out[#out + 1] = string.format(SECTION_FMT, named and tool_label(c) or c.tool)
    if c.status == STATUS.SUCCESS then
      out[#out + 1] = c.output or ""
    else
      failed = failed + 1
      out[#out + 1] = ERROR_PREFIX .. (c.output or "")
    end
    out[#out + 1] = "\n\n"
  end
  return table.concat(out), failed
end

local function render_llm(children, named)
  local total = #children
  local sections, failed = render_sections(children, named)
  if failed > 0 then
    return sections .. string.format(SUMMARY_MIXED_FMT, total - failed, total, failed)
  end
  return sections .. string.format(SUMMARY_ALL_OK_FMT, total)
end

local function to_state(children, moved)
  local out = {}
  for i, c in ipairs(children) do
    out[i] = {
      tool = c.tool,
      status = c.status,
      output = c.output,
      annotation = c.annotation,
      usage = c.usage,
      stopped = c.stopped or nil,
      subagent = is_subagent(c) or nil,
      open = c.open or nil,
    }
  end
  return { children = out, moved = moved or nil }
end

-- Try to recover per-child results from `## tool` sections in the LLM
-- output. Returns nil when the format doesn't match.
local function children_from_llm(children, output)
  if #children == 0 then
    return nil
  end
  local sections = {}
  local body, prev
  for _, line in ipairs(maki.split(output, "\n")) do
    local tool = line:match(SECTION_PAT)
    local nxt = children[#sections + 1]
    -- render_llm puts a blank line before every header except the first;
    -- demand the same, so a body line that merely looks like the next
    -- header stays body text.
    if tool and nxt and tool == nxt.tool and (prev == nil or prev == "") then
      body = {}
      sections[#sections + 1] = body
    elseif body then
      body[#body + 1] = line
    else
      return nil
    end
    prev = line
  end
  if #sections ~= #children then
    return nil
  end
  local last = sections[#sections]
  for _, pat in ipairs(SUMMARY_PATS) do
    if last[#last] and last[#last]:match(pat) then
      last[#last] = nil
      break
    end
  end
  local out = {}
  for i, lines in ipairs(sections) do
    while #lines > 0 and lines[#lines] == "" do
      lines[#lines] = nil
    end
    local text = table.concat(lines, "\n")
    local failed = text:sub(1, #ERROR_PREFIX) == ERROR_PREFIX
    out[i] = {
      status = failed and STATUS.ERROR or STATUS.SUCCESS,
      output = failed and text:sub(#ERROR_PREFIX + 1) or text,
    }
  end
  return out
end

--- Batch view-model ---------------------------------------------------------

local Batch = {}
Batch.__index = Batch

function Batch.new(children, cctx, moved)
  local self = setmetatable({ children = children, cctx = cctx, moved = moved }, Batch)
  self.buf = maki.ui.buf()
  -- A click fans out to child bufs, and every child change event would
  -- recompose the whole batch; mute them and recompose once at the end.
  -- pcall keeps a child handler error from leaking the mute, which would
  -- silently drop every rerender after it.
  self.buf:on("click", function(ev)
    self.muted = true
    local ok, err = pcall(self.route_click, self, ev and ev.row or 0)
    self.muted = false
    self:rerender()
    if not ok then
      error(err)
    end
  end)
  for _, c in ipairs(children) do
    if TERMINAL[c.status] then
      self:attach_body(c)
    end
  end
  self:rerender()
  return self
end

function Batch:rerender()
  if self.redraw then
    self.redraw:stop()
    self.redraw = nil
  end
  self.moved = self.moved or (self.ctx ~= nil and self.ctx:backgrounded())
  local lines, ranges = render_children(self.children, self.moved)
  self.ranges = ranges
  -- All head: a moved batch keeps drawing its children in its row.
  self.buf:set_lines(lines, { head = #lines })
end

-- A redraw hands over the bodies of all children, and a child can print
-- thousands of lines a second. So while any of them runs, the changes of a
-- frame share one redraw. Once none does, whoever takes the body takes it as it
-- is, and a late redraw would miss it.
function Batch:redraw_for_child()
  if not self:any_running() then
    self:rerender()
  elseif not self.redraw then
    self.redraw = maki.defer_fn(function()
      self:rerender()
    end, REDRAW_MS)
  end
end

-- A child's buf keeps changing after we get it (async highlights land
-- later), so watch it and recompose the batch for its changes.
function Batch:watch(c, buf)
  c.buf = buf
  c.body_lines = nil
  buf:on("change", function()
    c.body_lines = nil
    if not self.muted then
      self:redraw_for_child()
    end
  end)
end

function Batch:attach_body(c)
  self:watch(c, child_body_buf(c, self.cctx))
end

-- Forward the click to the child's own buf so its real toggle logic
-- runs. A row inside a child's range becomes that child's buffer row, and
-- a folded running child shows only its newest rows, so a click counts from
-- the first of them.
-- Row 0 (the header, or the expand replay on restore) goes to every child
-- drawn in full, since a cut one would toggle out of sight. A rule between
-- children is in no range, so a click on it does nothing. A finished child
-- that folds opens on any click and folds again on a click on its header.
-- Clicks made while the batch runs are never replayed, so the state keeps
-- which children are open. Replayed clicks then land on the layout they
-- were measured against.
function Batch:route_click(row)
  if row < 1 then
    for i, c in ipairs(self.children) do
      if c.buf and self.ranges[i].full then
        c.buf:click({ row = 0 })
      end
    end
    return
  end
  for i, r in ipairs(self.ranges) do
    if row >= r.first and row <= r.last then
      local c = self.children[i]
      local child_row = row - r.first
      if r.folds and TERMINAL[c.status] and (not r.full or child_row == 0) then
        c.open = not c.open
      elseif c.buf then
        c.buf:click({ row = child_row > 0 and r.now and r.now + child_row - 1 or child_row })
      end
      return
    end
  end
end

-- Live annotations (say, a task child's model) arrive before the done
-- annotation ("12 lines"), so append rather than replace, with the same
-- separator the standalone header uses. A note already shown is skipped, the
-- same as the standalone header does: a code_execution child sends one
-- "allowed by" mark for every call a plugin let through.
function Batch:annotate(c, ann)
  local sep = ANNOTATION_SEP
  if c.annotation and (sep .. c.annotation .. sep):find(sep .. ann .. sep, 1, true) then
    return
  end
  c.annotation = c.annotation and (c.annotation .. sep .. ann) or ann
  self:rerender()
end

-- A child the sweep settled may be settled once more, when its own call
-- comes back with the partial output the sweep could not know about.
function Batch:settle(c, status, output)
  if TERMINAL[c.status] and not c.swept then
    -- tostring only placates Luau nonstrict: a non-literal format string rejects generic arguments.
    error(string.format(RESETTLE_FMT, tostring(c.tool), tostring(c.status), tostring(status)))
  end
  c.swept = nil
  c.status = status
  c.output = output
  c.stopped = status == STATUS.ERROR and (self.ctx:cancelled() or ToolView.is_stopped(output))
  self:attach_body(c)
  self:report_finished()
  self:rerender()
  self:publish_parts()
  self:sync_movable()
end

function Batch:run_child(c, ctx)
  -- `gather` runs every fun it was handed, cancel or not, so a child the
  -- sweep already settled would go back to running and dispatch anyway.
  if TERMINAL[c.status] then
    return
  end
  c.status = STATUS.RUNNING
  self:rerender()
  local text, err, format = maki.agent.call_tool(ctx, c.tool, c.params, {
    output_mode = ctx:output_mode(),
    on_live_buf = function(b)
      self:watch(c, b)
      self:rerender()
      self:publish_parts()
    end,
    on_annotation = function(a)
      self:annotate(c, a)
    end,
    on_usage = function(usage)
      c.usage = usage
      self:rerender()
    end,
    on_movable = function(movable)
      c.movable = movable
      self:sync_movable()
    end,
    on_task = function(id)
      c.task_id = id
      self:publish_parts()
    end,
  })
  -- The sweep may have settled this child mid-call, and the call knows
  -- nothing about that, so its result is moot. Unless it came back with
  -- more than the sweep's bare reason: that partial output is worth
  -- keeping.
  if TERMINAL[c.status] then
    if err and c.swept and err ~= c.output then
      self:settle(c, STATUS.ERROR, err)
    end
    return
  end
  if err then
    self:settle(c, STATUS.ERROR, err)
  else
    c.format = format
    self:settle(c, STATUS.SUCCESS, text)
  end
end

-- The children a reply still owes the model. Before a move that is all of
-- them. After one, only those the receipt did not already carry. A receipt
-- the runtime refused after the hook built it never reached the model.
function Batch:unreported()
  local moved = self.ctx:backgrounded()
  local out = {}
  for _, c in ipairs(self.children) do
    if not (moved and c.reported) then
      out[#out + 1] = c
    end
  end
  return out
end

function Batch:any_running()
  return any_running(self.children)
end

-- What the hook would answer now, so the row's hint shows only when a
-- press would move the batch.
function Batch:movable_now()
  for _, c in ipairs(self.children) do
    if not TERMINAL[c.status] and not c.movable then
      return false
    end
  end
  return self:any_running()
end

function Batch:sync_movable()
  if not self.hooked then
    return
  end
  local movable = self:movable_now()
  if movable ~= self.shown_movable then
    self.shown_movable = movable
    self.ctx:set_movable(movable)
  end
  self:background_if_due()
end

-- A child cannot move on its own inside a batch. So when only children that
-- asked for the background are still running, the batch moves itself for
-- them, and the model gets the other results right away, just as if it had
-- made those calls alone. It tries once. A batch that cannot move tells the
-- model why in its reply.
function Batch:background_if_due()
  if self.move_tried or self.ctx:backgrounded() then
    return
  end
  local asked = false
  for _, c in ipairs(self.children) do
    if not TERMINAL[c.status] then
      if not (c.background and c.movable) then
        return
      end
      asked = true
    end
  end
  if not asked then
    return
  end
  self.move_tried = true
  maki.async.run(function()
    local moved, err = self.ctx:background()
    -- Everything finished in the meantime, so there is nothing to explain.
    if not moved and err ~= NOTHING_RUNNING then
      self.foreground_reason = err
    end
  end)
end

-- A moved batch's reply becomes a notice, and the transcript can only draw
-- it as markdown when every child in it replied in markdown.
local function all_markdown(children)
  for _, c in ipairs(children) do
    if c.format ~= MARKDOWN_FORMAT then
      return false
    end
  end
  return #children > 0
end

function Batch:reply()
  local note = self.foreground_reason and string.format(FOREGROUND_NOTE, tostring(self.foreground_reason)) or ""
  local children = self:unreported()
  return {
    llm_output = note .. render_llm(children, self.ctx:backgrounded()),
    format = all_markdown(children) and MARKDOWN_FORMAT or nil,
    is_error = self.cancelled,
    body = self.buf,
    state = to_state(self.children, self.moved),
  }
end

-- Once the batch moves, each child gets its own row under it in `/tasks`,
-- with its own body. A batch that can never move never gets a row, so it
-- reports nothing. A subagent child already has a row of its own.
function Batch:publish_parts()
  if not self.hooked then
    return
  end
  local parts = {}
  for i, c in ipairs(self.children) do
    if not c.task_id then
      parts[#parts + 1] = {
        id = tostring(i),
        name = c.label ~= "" and c.label or c.tool,
        tool = c.tool,
        status = c.stopped and CANCELLED_PART or PART_STATUS[c.status],
        body = c.buf,
      }
    end
  end
  self.ctx:set_parts(parts)
end

-- Whatever is still non-terminal becomes a {reason} child, so none is
-- left dangling, on screen or in the output.
function Batch:sweep_cancelled(reason)
  for _, c in ipairs(self.children) do
    if not TERMINAL[c.status] then
      self:settle(c, STATUS.ERROR, reason)
      c.swept = true
    end
  end
end

-- Once the batch moved, a quick child should not wait for a slow one, so
-- each finished child goes to the model on its own. We send every finished
-- child not sent yet, not just the one that landed, because a child can
-- finish while the move is still committing and nobody else would send it.
-- The last child stays for the final reply, and so does everything after a
-- stop, since that reply explains the stop. If the runtime refuses a child,
-- it stays unsent and the final reply carries it.
function Batch:report_finished()
  if not self.ctx:backgrounded() or self.ctx:cancelled() or not self:any_running() then
    return
  end
  for _, c in ipairs(self.children) do
    if TERMINAL[c.status] and not c.reported then
      c.reported = self.ctx:report_part({
        tool = c.tool,
        name = c.label,
        task = c.task_id,
        output = c.output,
        is_error = c.status == STATUS.ERROR,
        format = c.format,
      }) == true
    end
  end
end

-- The `ctx:on_background` hook: the whole batch task moves as one, so every
-- child still running must be able to outlive the turn. Never yields, so the
-- snapshot it reports is exact: a child that settles after it is listed as
-- running and arrives on its own or with the final reply, see
-- `report_finished`. Finished children are marked `reported` only once the
-- receipt is built, so a decline leaves the batch untouched.
function Batch:hand_over()
  local finished, running = {}, {}
  for _, c in ipairs(self.children) do
    if TERMINAL[c.status] then
      finished[#finished + 1] = c
    elseif c.movable then
      running[#running + 1] = c
    else
      return nil, string.format(WAITING_FMT, c.tool)
    end
  end
  if #running == 0 then
    return nil, NOTHING_RUNNING
  end
  local items = {}
  for i, c in ipairs(running) do
    items[i] = string.format(MOVED_ITEM_FMT, tool_label(c))
      .. (c.label ~= "" and string.format(MOVED_ITEM_HEADER_FMT, c.label) or "")
  end
  local sections = render_sections(finished)
  for _, c in ipairs(finished) do
    c.reported = true
  end
  return sections .. MOVED_HEADER .. "\n" .. table.concat(items, "\n")
end

function Batch:run(ctx)
  local funs = {}
  for _, c in ipairs(self.children) do
    if c.status == STATUS.PENDING then
      funs[#funs + 1] = function()
        self:run_child(c, ctx)
      end
    end
  end
  -- The cancel reaches neither `call_tool` nor `gather`, so a child parked
  -- in a request would stay drawn as running until the host gives up on
  -- the whole handler, seconds later. The finish covers the case where the
  -- host gives up on us anyway: the model still gets per-child results
  -- rather than a bare "cancelled".
  -- The reason is the model's only clue why the children stopped: a
  -- deadline must not read as an Esc it can never retry its way out of.
  maki.async.on_cancel(function(reason)
    self.cancelled = true
    self.cut_reason = reason
    self:sweep_cancelled(reason)
    ctx:finish(self:reply())
  end)
  maki.async.gather(funs)
  self:sweep_cancelled(self.cut_reason or CANCELLED_ERROR)
end

--- Tool entry points --------------------------------------------------------

local function handler(input, ctx)
  local children, err = prepare_children(input.tool_calls)
  if not children then
    return { llm_output = err, is_error = true }
  end
  if #children == 0 then
    return { llm_output = EMPTY_ERROR, is_error = true }
  end

  local batch = Batch.new(children, child_ctx(ctx))
  batch.ctx = ctx
  ctx:live_buf(batch.buf)
  -- Registered up front, so a press that cannot move the batch is answered
  -- with the blocking child's name, while `sync_movable` hides the hint.
  -- Only a model's call can register. A nested batch simply never moves.
  -- Registering shows the hint, and no child is running yet to back it.
  batch.hooked = ctx:on_background(function()
    return batch:hand_over()
  end) == true
  batch.shown_movable = batch.hooked
  -- A batch that cannot move leaves the ask with the child, which then
  -- explains for itself why it ran in the foreground.
  if batch.hooked then
    for _, c in ipairs(children) do
      if wants_background(c.tool, c.params) then
        c.background = true
        c.params[BACKGROUND_PARAM] = nil
      end
    end
  end
  batch:publish_parts()
  batch:sync_movable()
  batch:run(ctx)

  return batch:reply()
end

-- Last resort: no state, output isn't section-formatted.
local function fallback_restore(children, output, tol)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, { max_lines = tol.other, keep = "head" })
  view:set_header(render_children(children))
  for _, line in ipairs(maki.split(output, "\n")) do
    view:append(BODY_INDENT .. line)
  end
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

local function restore(input, output, _is_error, rctx)
  local cctx = child_ctx(rctx)
  local tol = cctx.tool_output_lines
  local children = prepare_children(input.tool_calls or {})
  if not children then
    return ToolView.restore(output, { max_lines = tol.other, keep = "head" })
  end

  local st = rctx:state()
  local kids = st and type(st.children) == "table" and #st.children == #children and st.children
    or children_from_llm(children, output)
  if kids then
    -- Non-terminal statuses are treated as errors (corrupt data).
    for i, sc in ipairs(kids) do
      local c = children[i]
      c.status = TERMINAL[sc.status] and sc.status or STATUS.ERROR
      c.output, c.annotation = sc.output, sc.annotation
      c.usage = sc.usage
      c.stopped = c.status == STATUS.ERROR and sc.stopped == true
      c.subagent = sc.subagent == true
      c.open = sc.open == true
    end
    return Batch.new(children, cctx, st and st.moved == true).buf
  end
  return fallback_restore(children, output, tol)
end

maki.api.register_tool({
  name = "batch",
  description = description,
  kind = "execute",
  audiences = { "main", "research_sub", "general_sub" },
  schema = schema,
  examples = examples,
  header = function(input)
    return #(input.tool_calls or {}) .. " tools"
  end,
  handler = handler,
  restore = restore,
})
