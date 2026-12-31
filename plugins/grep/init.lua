local truncate = require("@maki/truncate")
local ToolView = require("@maki/tool_view")
local shorten_path = require("@maki/shorten_path")
local model_path = require("@maki/model_path")
local color = require("@maki/color")
local output_limits = require("@maki/output_limits")

local NO_MATCHES = "No files found"
local COUNT_TOTAL = "%d %s in %d %s"
local COUNT_LINE = "%s: %d"
local LIMIT_NOTE = "[limit of %d reached, %d more %s from %d %s not shown]"
local COUNT_LIMIT_NOTE = "[limit of %d reached, %d more %s not shown]"
local CUT_NOTE =
  "[%d %s cut at %d bytes, the `...` at the end is not in the file. Use read with limit=1 on a line for more of it]"
local MIN_PER_CALL_LIMIT = 1
local MAX_PER_CALL_LIMIT = 1000
local DIM_FACTOR = 0.3

local function plural(n, word)
  return n == 1 and word or word .. "s"
end

local opts = maki.api.register_options(output_limits.extend({
  search_result_limit = {
    default = 100,
    min = 10,
    desc = "Max match groups per search, or files with `count`. A call's `limit` param overrides it.",
  },
  max_line_bytes = { default = 500, min = 80, desc = "Truncate lines the model sees at this many bytes." },
}))

local function has_context(groups)
  for _, group in ipairs(groups) do
    if #group.lines > 1 then
      return true
    end
  end
  return false
end

local function count_cut_lines(entries)
  local cut = 0
  for _, entry in ipairs(entries) do
    for _, group in ipairs(entry.groups) do
      for _, line in ipairs(group.lines) do
        if line.cut then
          cut = cut + 1
        end
      end
    end
  end
  return cut
end

local function format_llm_output(entries)
  local parts = {}
  for i, entry in ipairs(entries) do
    if i > 1 then
      parts[#parts + 1] = ""
    end
    parts[#parts + 1] = entry.path .. ":"
    local ctx = has_context(entry.groups)
    for gi, group in ipairs(entry.groups) do
      if gi > 1 and ctx then
        parts[#parts + 1] = "  --"
      end
      for _, line in ipairs(group.lines) do
        local sep = line.is_match and ":" or " "
        parts[#parts + 1] = string.format("  %d%s %s", line.line_nr, sep, line.text)
      end
    end
  end
  return table.concat(parts, "\n")
end

local function format_counts(counts, limit)
  local total = 0
  local parts = { "" }
  for i, file in ipairs(counts) do
    total = total + file.matches
    if i <= limit then
      parts[#parts + 1] = COUNT_LINE:format(model_path(file.path), file.matches)
    end
  end
  parts[1] = COUNT_TOTAL:format(total, plural(total, "matching line"), #counts, plural(#counts, "file"))
  return table.concat(parts, "\n"), parts[1]
end

local function count_matches(entries)
  local matches = 0
  for _, entry in ipairs(entries) do
    for _, group in ipairs(entry.groups) do
      for _, line in ipairs(group.lines) do
        if line.is_match then
          matches = matches + 1
        end
      end
    end
  end
  return string.format("%d matches in %d %s", matches, #entries, plural(#entries, "file"))
end

local function grep_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.grep) or 3, keep = "head" }
end

local function dim_spans(spans)
  local result = {}
  for _, span in ipairs(spans) do
    local style = span[2]
    local fg = type(style) == "table" and style.fg or nil
    local faded = fg and color.dim(fg, DIM_FACTOR)
    -- A palette color and the name of a scope have no value to blend, so whoever
    -- draws them dims them instead.
    result[#result + 1] = faded and { span[1], { fg = faded } } or { span[1], { fg = fg, dim = true } }
  end
  return result
end

local function apply_grep_highlights(hl_tasks, view)
  for _, task in ipairs(hl_tasks) do
    local texts = {}
    for _, fl in ipairs(task.lines) do
      texts[#texts + 1] = fl.text
    end

    local highlighted = maki.ui.highlight(table.concat(texts, "\n"), task.ext, { independent = true })
    if highlighted then
      for i, fl in ipairs(task.lines) do
        local hl_spans = highlighted[i]
        if hl_spans then
          local nr_span = view.all_lines[fl.idx][1]
          local spans = fl.is_match and hl_spans or dim_spans(hl_spans)
          view:update_line(fl.idx, { nr_span, table.unpack(spans) })
        end
      end
    end
  end
end

local function build_grep_view(entries, ctx)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, grep_view_opts(ctx))

  local max_nr = 0
  for _, entry in ipairs(entries) do
    for _, group in ipairs(entry.groups) do
      for _, line in ipairs(group.lines) do
        if line.line_nr > max_nr then
          max_nr = line.line_nr
        end
      end
    end
  end
  local nr_fmt = ToolView.line_nr_fmt(max_nr) .. " "

  local hl_tasks = {}

  for _, entry in ipairs(entries) do
    if #entries > 1 then
      view:append({ { shorten_path(entry.path), "path" } })
    end

    local ctx_lines = has_context(entry.groups)
    local file_lines = {}

    for gi, group in ipairs(entry.groups) do
      if gi > 1 and ctx_lines then
        view:append({ { "  --", "dim" } })
      end
      for _, line in ipairs(group.lines) do
        view:append({ { string.format(nr_fmt, line.line_nr), "line_nr" }, { line.text } })
        file_lines[#file_lines + 1] = {
          idx = #view.all_lines,
          text = line.text,
          is_match = line.is_match,
        }
      end
    end

    hl_tasks[#hl_tasks + 1] = {
      ext = entry.path:match("%.([^%.]+)$") or "",
      lines = file_lines,
    }
  end

  view:finish()

  apply_grep_highlights(hl_tasks, view)
  view:flush()

  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

local function parse_llm_output(text)
  local entries = {}
  local current
  for _, line in ipairs(maki.split(text, "\n")) do
    local path = line:match("^(%S.+):$")
    if path then
      current = { path = path, groups = { { lines = {} } } }
      entries[#entries + 1] = current
    elseif current then
      if line == "  --" then
        current.groups[#current.groups + 1] = { lines = {} }
      else
        local nr, sep, content = line:match("^%s+(%d+)([:]) (.*)$")
        if not nr then
          nr, sep, content = line:match("^%s+(%d+)( ) (.*)$")
        end
        if nr then
          local group = current.groups[#current.groups]
          group.lines[#group.lines + 1] = {
            line_nr = tonumber(nr),
            text = content or "",
            is_match = sep == ":",
          }
        end
      end
    end
  end
  return entries
end

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Use the **grep** tool when searching for specific content across files.",
})

maki.api.register_tool({
  name = "grep",
  permission = "fs_read",
  kind = "search",
  description = [[Search file contents using regex.

- Respects .gitignore.
- Results grouped by file, sorted by modification time.
- Prefer speculative parallel searches over sequential rounds of glob+grep.
- Do NOT wrap the pattern in quotes. Do NOT double-escape (e.g. `\[` not `\\[`).
- Multi-line matching is auto-enabled when the pattern contains `\n`, `(?s)`, or `(?m)`.]],

  schema = {
    type = "object",
    properties = {
      { name = "pattern", type = "string", description = "Regex pattern", required = true },
      { name = "path", type = "string", description = "Directory to search in (default: cwd)" },
      {
        name = "include",
        type = "string",
        description = "File glob filter (e.g. *.c, or !**/tests/** to leave files out)",
        alias = "glob",
      },
      {
        name = "exclude",
        type = "string",
        description = "Regex; skip matching lines that also match it (e.g. ^\\s*//)",
      },
      { name = "context_before", type = "integer", description = "Context lines before match" },
      { name = "context_after", type = "integer", description = "Context lines after match" },
      { name = "limit", type = "integer", description = "Max match groups to return, or files with `count`" },
      {
        name = "count",
        type = "boolean",
        description = "Return how many lines match in each file instead of the lines",
      },
    },
  },

  header = function(input)
    local buf = maki.ui.buf()
    local pattern = (input.pattern or ""):gsub('"$', "")
    local spans = { { pattern, "tool" } }
    if input.include then
      spans[#spans + 1] = { " [" .. input.include .. "]", "dim" }
    end
    if input.path then
      spans[#spans + 1] = { " " .. shorten_path(input.path), "path" }
    end
    buf:line(spans)
    return buf
  end,

  restore = function(_input, output, _is_error, ctx)
    local entries = parse_llm_output(output)
    if #entries == 0 then
      return nil
    end
    return build_grep_view(entries, ctx)
  end,

  handler = function(input, ctx)
    local pattern = input.pattern
    if not pattern then
      return { llm_output = "error: pattern is required", is_error = true }
    end
    pattern = pattern:gsub('"$', "")

    local max_lines, max_bytes = output_limits.resolve(opts, ctx)

    if input.count then
      local counts, count_err =
        maki.fs.grep_count(pattern, { path = input.path, include = input.include, exclude = input.exclude })
      if not counts then
        return { llm_output = "error: " .. tostring(count_err), is_error = true }
      end
      if #counts == 0 then
        return { llm_output = NO_MATCHES }
      end
      local default_limit = ctx:output_mode() == "compact" and opts.search_result_limit or #counts
      local limit = math.max(input.limit or default_limit, MIN_PER_CALL_LIMIT)
      local llm_output, total = format_counts(counts, limit)
      llm_output = truncate(llm_output, max_lines, max_bytes)
      local omitted = #counts - limit
      if omitted > 0 then
        llm_output = llm_output .. "\n\n" .. COUNT_LIMIT_NOTE:format(limit, omitted, plural(omitted, "file"))
      end
      return { llm_output = llm_output, annotation = total }
    end

    local limit = math.max(MIN_PER_CALL_LIMIT, math.min(input.limit or opts.search_result_limit, MAX_PER_CALL_LIMIT))

    local max_line_bytes = output_limits.line_bytes(opts, ctx)

    local entries, err, omitted = maki.fs.grep(pattern, {
      path = input.path,
      include = input.include,
      exclude = input.exclude,
      context_before = input.context_before or 0,
      context_after = input.context_after or 0,
      limit = limit,
      max_line_bytes = max_line_bytes,
    })

    if not entries then
      return { llm_output = "error: " .. tostring(err), is_error = true }
    end

    if #entries == 0 then
      return { llm_output = NO_MATCHES }
    end

    for _, entry in ipairs(entries) do
      ctx:record_read(entry.path)
    end

    local llm_output = format_llm_output(entries)
    llm_output = truncate(llm_output, max_lines, max_bytes)
    local cut = count_cut_lines(entries)
    if cut > 0 then
      llm_output = llm_output .. "\n\n" .. CUT_NOTE:format(cut, plural(cut, "line"), max_line_bytes)
    end
    if omitted then
      local groups, files = omitted.groups, omitted.files
      local note = string.format(LIMIT_NOTE, limit, groups, plural(groups, "match group"), files, plural(files, "file"))
      llm_output = llm_output .. "\n\n" .. note
    end

    return {
      llm_output = llm_output,
      body = build_grep_view(entries, ctx),
      annotation = count_matches(entries),
    }
  end,
})
