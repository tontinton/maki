--!strict
-- The shared truncate/expand body that tool plugins render through.
--
-- Click handlers get `ev.row`, a 1-based line in this buf; 0 means the
-- click landed outside it (the header). The handler lives on the buf
-- itself, so any wrapper of the same buf (a batch child's foreign handle)
-- reaches the same toggle. Expansion is never stored: the UI records
-- clicked rows and replays them through `restore` in order, so `toggle`
-- stays a pure flag flip + re-render, deterministic across replays.
-- Async highlighting goes through `maki.async.run`; during restore the
-- runtime runs those tasks inline before snapshotting.
local ToolView = {}
ToolView.__index = ToolView

-- The shape of a task's reply lives here, because the task and batch plugins
-- both load this file and must read a reply the same way. A reply may open
-- with notes only the model reads: how to resume the task, and why it ran in
-- the foreground. The line after them says why the task ended.
ToolView.RESUME_LEAD = "After the problem clears, call task with "
-- The cut may be the user's own Esc, so the model has to wait for them.
ToolView.CUT_RESUME_LEAD = "If the user asks to continue, call task with "
ToolView.FOREGROUND_LEAD = "[Could not start in the background ("
-- A subagent someone stopped on purpose (Esc in its tab, `/tasks`,
-- `task_stop`) did not fail, and batch draws it as stopped.
ToolView.STOPPED_LEAD = "sub-agent stopped by "

local function starts_with(text: string, lead: string): boolean
  return text:sub(1, #lead) == lead
end

function ToolView.is_resume_hint(line: string): boolean
  return starts_with(line, ToolView.RESUME_LEAD) or starts_with(line, ToolView.CUT_RESUME_LEAD)
end

-- The reason a task's reply gives, past the model's notes, and the lines
-- that follow it.
function ToolView.task_reply(output: string): (string, { string })
  local lines = maki.split(output, "\n")
  for i, line in ipairs(lines) do
    if line:find("%S") and not ToolView.is_resume_hint(line) and not starts_with(line, ToolView.FOREGROUND_LEAD) then
      return line, table.move(lines, i + 1, #lines, 1, {})
    end
  end
  return "", {}
end

function ToolView.is_stopped(output: string?): boolean
  return output ~= nil and starts_with((ToolView.task_reply(output)), ToolView.STOPPED_LEAD)
end

-- A span is plain text or `{ text, style }`, a line is plain text or a list of
-- spans. `layout` is the one `Buf:set_lines` describes.
export type Span = string | { string }
export type Layout = {
  type: "markdown" | "fold" | "row",
  lines: number?,
  max_width: number?,
  max_lines: number?,
  open_lines: number?,
  tail: (boolean | number)?,
  dropped: number?,
  flush: boolean?,
}
type Spans = { [number]: Span, layout: Layout? }
export type Line = string | Spans
export type MarkdownOpts = { max_width: number?, prefix: Span? }
export type Opts = {
  max_lines: number?,
  keep: ("head" | "tail")?,
  max_expand_lines: number?,
  max_line_bytes: number?,
  width: number?,
  footer: { Line }?,
}
type Buf = {
  set_lines: (self: Buf, lines: { Line }, opts: { head: number }?) -> (),
  on: (self: Buf, event: string, handler: () -> ()) -> (),
}
type Fields = {
  buf: Buf,
  max: number,
  keep: "head" | "tail",
  max_expand_lines: number,
  max_line_bytes: number?,
  header: { Line },
  footer: { Line },
  ring: { Line },
  ring_start: number,
  ring_count: number,
  skipped: number,
  all_lines: { Line },
  all_skipped: number,
  expanded: boolean,
  ring_map: { [number]: number },
  ui_folds: boolean,
}
export type ToolView = setmetatable<Fields, typeof(ToolView)>

-- The most a layout can say.
local MAX_COLS = 0xFFFF
local MAX_LINES = 0xFFFFFFFF

local function layout_lines(max: number): number
  return math.min(math.ceil(max), MAX_LINES)
end

local SEPARATOR: Line = { { "──────", "dim" } }

local function format_line_nr(fmt: string, idx: number): Span
  return { string.format(fmt, idx), "line_nr" }
end

-- Right aligned, so the content column stays put when a number gains a digit.
-- Formats the number alone, callers add their own separator.
function ToolView.line_nr_fmt(max_line_nr: number): string
  return "%" .. #tostring(max_line_nr) .. "d"
end

-- Truncate a UTF-8 string at a byte boundary that is also a codepoint
-- boundary, appending an ellipsis if truncation happened.
local function utf8_truncate_bytes(s: string, max_bytes: number): string
  if #s <= max_bytes then
    return s
  end
  if max_bytes <= 0 then
    return ""
  end
  local i = max_bytes
  while i > 0 do
    local next_b = s:byte(i + 1)
    if not next_b or next_b < 0x80 or next_b >= 0xC0 then
      break
    end
    i = i - 1
  end
  if i <= 0 then
    return "…"
  end
  return s:sub(1, i) .. "…"
end

local function line_text_bytes(line: Line): number
  if type(line) == "string" then
    return #line
  end
  local n = 0
  for _, span in ipairs(line) do
    if type(span) == "string" then
      n = n + #span
    else
      n = n + #(span[1] or "")
    end
  end
  return n
end

local function truncate_line(line: Line, max_bytes: number?): Line
  if not max_bytes or max_bytes <= 0 then
    return line
  end
  if type(line) == "string" then
    return utf8_truncate_bytes(line, max_bytes)
  end
  if line_text_bytes(line) <= max_bytes then
    return line
  end
  local out: Spans = { layout = line.layout }
  local used = 0
  for _, span in ipairs(line) do
    if used >= max_bytes then
      break
    end
    local text: string, style: string?
    if type(span) == "string" then
      text = span
    else
      text = span[1] or ""
      style = span[2]
    end
    local remaining = max_bytes - used
    if #text > remaining then
      text = utf8_truncate_bytes(text, remaining)
    end
    -- A buf takes no bare string among spans, so an unstyled one stays a table.
    out[#out + 1] = if type(span) == "string" then text else { text, style } :: Span
    used = used + #text
  end
  return out
end

-- opts: max_lines (default 80) shown while collapsed, keep "head"|"tail"
-- (default "tail"), max_expand_lines (default 2000) kept for expansion,
-- max_line_bytes (optional) per-line byte cap, footer (optional) lines shown
-- last, folded or not. Lines are stored already cut, so a run of huge lines
-- costs no more than short ones while kept for expansion.
-- With max_lines 0 only the set_header lines show until a click expands the
-- view. The UI puts the line count in the tool header, so the row still says
-- how much is hidden.
function ToolView.new(buf: Buf, opts: Opts?): ToolView
  return setmetatable({
    buf = buf,
    max = (opts and opts.max_lines) or 80,
    keep = (opts and opts.keep) or "tail",
    max_expand_lines = (opts and opts.max_expand_lines) or 2000,
    max_line_bytes = opts and opts.max_line_bytes,
    header = {},
    footer = (opts and opts.footer) or {},
    ring = {},
    ring_start = 1,
    ring_count = 0,
    skipped = 0,
    all_lines = {},
    all_skipped = 0,
    expanded = false,
    ring_map = {},
    ui_folds = false,
  }, ToolView)
end

-- Where the ring holds its line {i}, 0 being the oldest.
local function ring_index(view: ToolView, i: number): number
  -- Modulo only after the ring wrapped: `x % math.huge` is NaN in Luau,
  -- and uncapped views (max_lines = math.huge) never wrap.
  return view.ring_start == 1 and (i + 1) or (((view.ring_start - 1 + i) % view.max) + 1)
end

-- The client folds `all_lines` alone, so it gets the lines that only the ring
-- still has. What neither has stays in `all_skipped`, for the note to count.
local function let_ui_fold(view: ToolView)
  if view.ui_folds then
    return
  end
  view.ui_folds = true
  local missing = if view.keep == "tail"
    then math.min(view.ring_count, view.all_skipped)
    else math.max(view.ring_count - #view.all_lines, 0)
  for i = view.ring_count - missing, view.ring_count - 1 do
    view.all_lines[#view.all_lines + 1] = view.ring[ring_index(view, i)]
  end
  view.all_skipped = view.all_skipped - missing
end

function ToolView.set_header(self: ToolView, lines: { Line })
  self.header = lines
  self:flush()
end

function ToolView.clear(self: ToolView)
  self.ring = {}
  self.ring_start = 1
  self.ring_count = 0
  self.skipped = 0
  self.all_lines = {}
  self.all_skipped = 0
  self.ring_map = {}
  self.ui_folds = false
  self:flush()
end

function ToolView.append(self: ToolView, line: Line)
  line = truncate_line(line, self.max_line_bytes)
  if self.ui_folds then
    self.all_lines[#self.all_lines + 1] = line
    self:flush()
    return
  end
  local all_idx
  if #self.all_lines < self.max_expand_lines then
    self.all_lines[#self.all_lines + 1] = line
    all_idx = #self.all_lines
  else
    self.all_skipped = self.all_skipped + 1
  end

  if self.ring_count < self.max then
    self.ring_count = self.ring_count + 1
    self.ring[self.ring_count] = line
    if all_idx then
      self.ring_map[self.ring_count] = all_idx
    end
  elseif self.keep == "head" or self.max == 0 then
    self.skipped = self.skipped + 1
    if not self.expanded then
      return
    end
  else
    self.ring[self.ring_start] = line
    if all_idx then
      self.ring_map[self.ring_start] = all_idx
    end
    self.ring_start = (self.ring_start % self.max) + 1
    self.skipped = self.skipped + 1
  end
  self:flush()
end

function ToolView.append_text(self: ToolView, text: string)
  for _, line in ipairs(maki.split(text, "\n")) do
    self:append(line)
  end
end

-- Append {text} as Markdown. Each client lays it out for its own width, again
-- after a resize. How many lines that makes only the client knows, so from here
-- on it also folds the view to max_lines and counts the rest.
-- opts: max_width (optional) caps the columns, prefix (optional) is a span drawn
-- ahead of the first row, which the other rows are indented by. The rows are
-- wrapped, so max_line_bytes caps their columns too, and no text is cut away.
-- The view keeps every line from here on, past max_expand_lines too, since the
-- count needs them. So use it for a result, and for no output that grows for long.
function ToolView.append_markdown(self: ToolView, text: string, opts: MarkdownOpts?)
  local prefix = opts and opts.prefix
  if not prefix and not text:find("%S") then
    return
  end
  local source = maki.split(text, "\n")
  local max_width = opts and opts.max_width
  if self.max_line_bytes and self.max_line_bytes > 0 then
    max_width = math.min(max_width or MAX_COLS, self.max_line_bytes)
  end
  max_width = max_width and math.clamp(math.floor(max_width), 0, MAX_COLS)
  local first: Line = { { source[1] }, layout = { type = "markdown", lines = #source, max_width = max_width } }
  if prefix then
    table.insert(first :: { Span }, 1, prefix)
  end
  let_ui_fold(self)
  self.all_lines[#self.all_lines + 1] = first
  for i = 2, #source do
    self.all_lines[#self.all_lines + 1] = { { source[i] } }
  end
  self:flush()
end

-- Append {content} with line numbers, then syntax-highlight it for {ext}
-- asynchronously. Returns false when {content} is empty.
function ToolView.set_highlight(self: ToolView, content: string, ext: string?): boolean
  local lang = ext or "md"
  if content:sub(-1) == "\n" then
    content = content:sub(1, -2)
  end
  if content == "" then
    return false
  end
  local lines = maki.split(content, "\n")

  local fmt = ToolView.line_nr_fmt(#lines) .. " "
  for idx, line in ipairs(lines) do
    self:append({ format_line_nr(fmt, idx), { line } })
  end

  maki.async.run(function()
    local highlighted = maki.ui.highlight(content, lang)
    if not highlighted then
      return
    end
    for idx, hl_line in ipairs(highlighted :: { { Span } }) do
      if not self.all_lines[idx] then
        break
      end
      local spans: Spans = { format_line_nr(fmt, idx) }
      for _, seg in ipairs(hl_line) do
        spans[#spans + 1] = seg
      end
      self:update_line(idx, spans)
    end
    self:flush()
  end)

  return true
end

-- Content rows on screen, for callers with their own per-row click targets. A
-- single hidden line is drawn as itself instead of a notice, so it counts as
-- content too. Rows line up with `all_lines` under keep = "head"; keep = "tail"
-- prints its notice first and shifts them. With Markdown in the view it counts
-- the lines of the buf, as a click names those and not the rows drawn.
function ToolView.visible_count(self: ToolView): number
  if self.expanded or self.ui_folds then
    return #self.all_lines
  end
  return self.ring_count + (self.max > 0 and self.skipped == 1 and 1 or 0)
end

function ToolView.toggle(self: ToolView)
  self.expanded = not self.expanded
  self:flush()
end

function ToolView.flush(self: ToolView)
  local lines: { Line } = {}

  for _, h in ipairs(self.header) do
    lines[#lines + 1] = truncate_line(h, self.max_line_bytes)
  end
  if #self.header > 0 and (self.expanded or self.max > 0) then
    lines[#lines + 1] = SEPARATOR
  end

  if self.ui_folds then
    local max = self.expanded and self.max_expand_lines or self.max
    if max > 0 then
      table.move(self.all_lines, 1, #self.all_lines, #lines + 1, lines)
    end
    if max > 0 and max < math.huge then
      lines[#lines + 1] = {
        layout = {
          type = "fold",
          lines = #self.all_lines,
          max_lines = layout_lines(max),
          open_lines = if self.expanded then nil else layout_lines(self.max_expand_lines),
          tail = self.keep == "tail" and not self.expanded,
          dropped = self.all_skipped,
        },
      }
    end
  elseif self.expanded then
    for _, line in ipairs(self.all_lines) do
      lines[#lines + 1] = truncate_line(line, self.max_line_bytes)
    end
    if self.all_skipped > 0 then
      lines[#lines + 1] = { { self.all_skipped .. " lines omitted", "dim" } }
    end
  elseif self.max > 0 then
    local hidden = self.skipped
    local notice: Line? = if hidden >= 2
      then { { "... (" .. hidden .. " lines) (click to expand)", "dim" } }
      elseif hidden == 1 then self.all_lines[if self.keep == "tail" then 1 else self.ring_count + 1]
      else nil

    if self.keep == "tail" and notice then
      lines[#lines + 1] = truncate_line(notice, self.max_line_bytes)
    end

    for i = 0, self.ring_count - 1 do
      lines[#lines + 1] = truncate_line(self.ring[ring_index(self, i)], self.max_line_bytes)
    end

    if self.keep == "head" and notice then
      lines[#lines + 1] = truncate_line(notice, self.max_line_bytes)
    end
  end

  for _, line in ipairs(self.footer) do
    lines[#lines + 1] = truncate_line(line, self.max_line_bytes)
  end

  -- The header says what runs, so a row that moved to the background keeps
  -- it. The separator stays out: with the output gone it divides nothing.
  self.buf:set_lines(lines, { head = #self.header })
end

function ToolView.update_line(self: ToolView, all_idx: number, line: Line)
  line = truncate_line(line, self.max_line_bytes)
  self.all_lines[all_idx] = line
  for ri = 1, self.ring_count do
    if self.ring_map[ri] == all_idx then
      self.ring[ri] = line
      return
    end
  end
end

-- Call once after the last append so the collapsed notice renders.
function ToolView.finish(self: ToolView)
  if (self.keep == "head" or self.max == 0) and self.skipped > 0 then
    self:flush()
  end
end

function ToolView.restore_lines(lines: { Line }, opts: Opts?): Buf
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, opts)
  for _, line in ipairs(lines) do
    view:append(line)
  end
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

-- Rebuild a collapsed view from a tool's saved llm_output, click-to-toggle
-- wired. For `restore` hooks.
function ToolView.restore(output: string, opts: Opts?): Buf
  return ToolView.restore_lines(maki.split(output, "\n"), opts)
end

-- Same, for tools whose live output goes through markdown (`format =
-- "markdown"`), see `append_markdown`. {opts.width} is optional and caps the
-- columns. Errors stay plain, as they do live.
function ToolView.restore_markdown(output: string, is_error: boolean?, opts: Opts): Buf
  if is_error then
    return ToolView.restore(output, opts)
  end
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, opts)
  view:append_markdown(output, { max_width = opts.width })
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

return ToolView
