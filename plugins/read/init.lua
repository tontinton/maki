local ToolView = require("@maki/tool_view")
local shorten_path = require("@maki/shorten_path")
local output_limits = require("@maki/output_limits")

local HIGHLIGHT_CONTEXT_LINES = 200
local CUT_NOTE = "\n\nLines cut at %d bytes, the `...` at their end is not in the file: %s"
local CUT_NOTE_ITEM = "%d (%d bytes)"
local CUT_NOTE_MORE = " and %d more"
local CUT_NOTE_WHOLE_LINE = " Read one alone (limit=1) for up to %d bytes of it."
local CUT_NOTE_MAX_LINES = 5
local INVALID_LIMIT_ERR = "limit must be a positive line count"
local INVALID_LIMIT_HINT = "Use index or grep to find a section, then pass a positive limit. "
  .. "For an index range [start-end], use offset=start and limit=end-start+1; "
  .. "for the last N lines use offset=-N and limit=N."

local DESCRIPTION = [[Read a file. Returns contents with line numbers (1-indexed).

- Supports absolute, relative, and ~/ paths.
- **offset** and **limit** are required. Use offset=1 to start at the top of the file.
- **limit is a line count, not an end line. It must be positive. Never pass 0 or a negative value.**
- A negative offset counts from the end: offset=-20 with limit=20 reads the last 20 lines.
- Use the **index** tool or **grep** tool first to find the offset and limit.
- An index range [start-end] maps to offset=start and limit=end-start+1. Example: [10-14] means offset=10, limit=5.
- Only read the sections you actually need.
- Use truncation hints (e.g. "truncated lines X-Y") to continue with the correct offset.
- Do not reread the same range (same file and same offset).
- Prefer grep to locate content instead of scanning full files.
- Call in parallel when reading multiple files.
- Avoid tiny repeated slices - read a larger window if you need more context.]]

local opts = maki.api.register_options({
  max_line_bytes = { default = 500, min = 80, desc = "Truncate lines the model sees at this many bytes." },
  max_single_line_bytes = {
    default = 8192,
    min = 80,
    desc = "Truncate a line read alone (`limit=1`) at this many bytes, so the model can read a long line in full.",
  },
  max_output_lines = output_limits.specs.max_output_lines,
})

local function read_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.read) or 0, keep = "head" }
end

local function apply_highlights(view, lines, ext, prefix)
  local opts = prefix and { prefix = prefix } or nil
  local highlighted = maki.ui.highlight(table.concat(lines, "\n"), ext, opts)
  if not highlighted then
    return
  end
  for i, hl_spans in ipairs(highlighted) do
    local plain = view.all_lines[i]
    if not plain then
      break
    end
    view:update_line(i, { plain[1], table.unpack(hl_spans) })
  end
  view:flush()
end

-- We also read some lines above `start`, so the highlighter knows when the
-- window opens inside a block comment or a string. Everything comes from one
-- `read_lines` call, so the window, its context and the total always agree.
-- Lines arrive already cut to `max_line_bytes`, so even a huge file or line
-- never fills the Lua heap that all plugins share.
local function read_window(path, start, limit, count, ctx, max_line_bytes)
  local first = math.max(start - HIGHLIGHT_CONTEXT_LINES, 1)
  local context_len = start - first
  local page, err = maki.fs.read_lines(path, {
    offset = first,
    limit = limit and context_len + limit,
    max_line_bytes = max_line_bytes or output_limits.line_bytes(opts, ctx),
    count = count,
  })
  if not page then
    return nil, err
  end
  local lines = page.lines
  local cut = {}
  for _, entry in ipairs(page.cut) do
    if entry.line >= start then
      cut[#cut + 1] = entry
    end
  end
  return {
    lines = table.move(lines, context_len + 1, #lines, 1, {}),
    cut = cut,
    total = page.total,
    context = table.concat(lines, "\n", 1, math.min(context_len, #lines)),
  }
end

local function build_file_view(lines, start_line, total_lines, path, ctx, prefix)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, read_view_opts(ctx))
  local nr_fmt = ToolView.line_nr_fmt(start_line + #lines - 1) .. " "

  for i, line in ipairs(lines) do
    view:append({ { string.format(nr_fmt, start_line + i - 1), "line_nr" }, { line } })
  end

  local trunc_start = start_line + #lines
  if trunc_start <= total_lines then
    view:append({
      {
        string.format(
          "... Truncated %d lines. Use offset=%d to read further.",
          total_lines - trunc_start + 1,
          trunc_start
        ),
        "dim",
      },
    })
  end

  view:finish()

  local ext = path:match("%.([^%.]+)$") or ""
  maki.async.run(function()
    apply_highlights(view, lines, ext, prefix)
  end)

  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

-- A negative offset counts back from the last line, so the file is counted
-- first. One past the start of the file still means line 1, like `tail`.
local function first_line(path, offset, ctx)
  offset = math.floor(offset)
  if offset >= 0 then
    return math.max(offset, 1)
  end
  local page, err = maki.fs.read_lines(path, {
    limit = 1,
    max_line_bytes = output_limits.line_bytes(opts, ctx),
  })
  if not page then
    return nil, err
  end
  return math.max(page.total + offset + 1, 1)
end

-- The cut itself is only a `...` at the end of the line, which reads like
-- the file's own text once it is copied somewhere else.
local function cut_note(cut: { { line: number, bytes: number } }, max_line_bytes, whole_line_bytes)
  if #cut == 0 then
    return ""
  end
  local items = {}
  for i = 1, math.min(#cut, CUT_NOTE_MAX_LINES) do
    items[i] = CUT_NOTE_ITEM:format(cut[i].line, cut[i].bytes)
  end
  local note = CUT_NOTE:format(max_line_bytes, table.concat(items, ", "))
  if #cut > CUT_NOTE_MAX_LINES then
    note = note .. CUT_NOTE_MORE:format(#cut - CUT_NOTE_MAX_LINES)
  end
  note = note .. "."
  if whole_line_bytes then
    note = note .. CUT_NOTE_WHOLE_LINE:format(whole_line_bytes)
  end
  return note
end

local function read_file(path, offset, limit, ctx)
  local full_output = ctx:output_mode() == "full"
  if type(limit) ~= "number" or limit < 0 or (limit == 0 and not full_output) then
    return { llm_output = INVALID_LIMIT_ERR .. ". " .. INVALID_LIMIT_HINT, is_error = true }
  end
  local start, start_err = first_line(path, offset, ctx)
  if not start then
    return { llm_output = "read error: " .. tostring(start_err), is_error = true }
  end
  local max_output_lines = output_limits.resolve(opts, ctx)
  local max_lines = limit > 0 and limit or nil
  if max_output_lines then
    max_lines = math.min(max_lines or max_output_lines, max_output_lines)
  end
  -- A line read alone is the way to get one the page view cut.
  local max_line_bytes = output_limits.line_bytes(opts, ctx)
  local alone_gets_more = opts.max_single_line_bytes > max_line_bytes
  if limit == 1 and max_line_bytes > 0 and alone_gets_more then
    max_line_bytes = opts.max_single_line_bytes
    alone_gets_more = false
  end

  local window, err = read_window(path, start, max_lines, true, ctx, max_line_bytes)
  if not window then
    return { llm_output = "read error: " .. tostring(err), is_error = true }
  end
  local lines, total_lines = window.lines, window.total

  ctx:record_read(path)

  local parts = {}
  local nr_fmt = ToolView.line_nr_fmt(start + #lines - 1) .. ": %s"
  for i, line in ipairs(lines) do
    parts[#parts + 1] = string.format(nr_fmt, start + i - 1, line)
  end
  local llm_output = table.concat(parts, "\n")
  if #lines == 0 then
    llm_output = total_lines == 0 and "(empty file)"
      or ("offset %d is past the end of the file (%d lines)"):format(start, total_lines)
  end

  local trunc_start = start + #lines
  if trunc_start <= total_lines then
    llm_output = llm_output
      .. string.format(
        "\n\n...\n\nTruncated lines: %d-%d. Use offset=%d to read further.",
        trunc_start,
        total_lines,
        trunc_start
      )
  end

  llm_output = llm_output .. cut_note(window.cut, max_line_bytes, alone_gets_more and opts.max_single_line_bytes)

  local shown = #lines
  local annotation = shown < total_lines and string.format("%d of %d lines", shown, total_lines)
    or string.format("%d lines", shown)

  local basename = path:match("([^/]+)$")
  local parent = maki.fs.dirname(path)
  if parent and not ctx:is_instruction_file(basename) then
    ctx:load_instructions(parent)
  end

  return {
    llm_output = llm_output,
    body = build_file_view(lines, start, total_lines, path, ctx, window.context),
    annotation = annotation,
  }
end

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- When using the **read** tool, only read the sections you actually need.",
})

maki.api.register_tool({
  name = "read",
  permission = "fs_read",
  kind = "read",
  description = DESCRIPTION,

  schema = {
    type = "object",
    properties = {
      {
        name = "path",
        type = "string",
        description = "Absolute path to the file",
        required = true,
        alias = "file_path",
      },
      {
        name = "offset",
        type = "integer",
        description = "Line number to start from (1-indexed). Use 1 for the top of the file, or the line number that grep or index gave. Negative counts from the end: -20 starts at the 20th line from the end.",
        required = true,
        hint = "Pass offset. Use offset=1 for the top of the file.",
      },
      {
        name = "limit",
        type = "integer",
        description = "Positive number of lines to read from offset. Zero and negative values are invalid.",
        required = true,
        hint = "Pass a positive line count, such as 20.",
      },
    },
  },

  header = function(input)
    local buf = maki.ui.buf()
    local s = shorten_path(input.path or "")
    local start = input.offset or 1
    if start > 0 and input.limit and input.limit > 0 then
      s = s .. ":" .. start .. "-" .. (start + input.limit - 1)
    else
      s = s .. ":" .. start
    end
    buf:line({ { s, "path" } })
    return buf
  end,

  restore = function(input, output, is_error, ctx)
    if is_error then
      return nil
    end
    local lines, start_line, total_lines = {}, nil, nil
    for _, raw in ipairs(maki.split(output, "\n")) do
      local nr, text = raw:match("^%s*(%d+): (.*)$")
      if nr then
        start_line = start_line or tonumber(nr)
        lines[#lines + 1] = text
      else
        local trunc_end = raw:match("Truncated lines: %d+%-(%d+)")
        if trunc_end then
          total_lines = tonumber(trunc_end)
        end
      end
    end
    if #lines == 0 then
      return ToolView.restore(output, read_view_opts(ctx))
    end
    start_line = start_line or 1
    total_lines = total_lines or (start_line + #lines - 1)
    local path = input.path or ""
    -- The llm text starts at `offset`, so the context above it can only
    -- come from the file as it is now, and a file edited since the call may
    -- colour the window differently than the live call did. Restore runs on
    -- every load and re-render, so read just those lines and not a whole log.
    local above = start_line > 1 and read_window(path, start_line, 0, false, ctx)
    return build_file_view(lines, start_line, total_lines, path, ctx, above and above.context)
  end,

  handler = function(input, ctx)
    local raw = input.path
    if not raw then
      return { llm_output = "error: path is required", is_error = true }
    end
    local path = maki.fs.abspath(raw)
    local meta = maki.fs.metadata(path)
    if not meta then
      return { llm_output = "error: path not found: " .. path, is_error = true }
    end
    if meta.is_dir then
      return { llm_output = "error: path is a directory, use the list tool instead", is_error = true }
    end
    return read_file(path, input.offset or 1, input.limit, ctx)
  end,
})
