local attribution = require("maki.attribution")
local shorten_path = require("maki.shorten_path")
local ToolView = require("maki.tool_view")
local fuzzy_replace = require("maki.fuzzy_replace")
local replace_lines = require("edit_helpers").replace_lines
local insert_after = require("edit_helpers").insert_after
local preserve_line_endings = require("edit_helpers").preserve_line_endings
local snippet = require("edit_helpers").snippet
local shift_note = require("edit_helpers").shift_note
local last_line_note = require("edit_helpers").last_line_note

local FALLBACK_VIEW_LINES = 5
local APPROX_NOTE = "matched approximately. Re-read the file before editing it again"

local function drift_suffix(labels)
  if #labels == 0 then
    return ""
  end
  return "; " .. table.concat(labels, ", ") .. " " .. APPROX_NOTE
end

local DIFF_OLD = { style = "diff_old", prefix = "- ", sign = "diff_old_sign", nr = "diff_old_line_nr" }
local DIFF_NEW = { style = "diff_new", prefix = "+ ", sign = "diff_new_sign", nr = "diff_new_line_nr" }

local EDIT_LINES_DESCRIPTION =
  [[Edit lines by number. Replaces lines from `start` to `end` (inclusive) with `new_string`. Use empty `new_string` to delete a range. `expect` is the current text of line `start`: line numbers from before your last edit of the file are stale, and a mismatch refuses the edit. Do not use with the batch tool.]]

local INSERT_LINES_DESCRIPTION =
  [[Insert `new_string` after line `line`, or at the top with 0. Only include new lines, never lines already in the file. Do not use with the batch tool.]]

local EDIT_DESCRIPTION = [[Replace an exact string match in a file.

- The old_string must appear exactly once unless replace_all is true.
- Read the file first to get exact content.
- When copying text from read output, do NOT include the line number prefix (e.g. `42: `) - only the content after it.
- Prefer this over write for targeted changes - it uses far fewer tokens.
- Use replace_all for renaming across a file.
]]

local MULTIEDIT_DESCRIPTION = [[Make multiple find-and-replace edits to a single file atomically.
Prefer this over edit when making multiple changes to the same file.

- Read the file first to get exact content.
- old_string must match the file contents exactly, including all whitespace and indentation.
- Each edit must match exactly once unless replace_all is true. Use replace_all for renaming across a file.
- Edits are applied in sequence - each operates on the result of the previous.
- If any edit fails, none are written.
- Ensure earlier edits don't affect text that later edits need to find.
]]

local function edit_header(input)
  local buf = maki.ui.buf()
  buf:line({ { shorten_path(input.path or ""), "path" } })
  return buf
end

local function split_lines(text)
  local lines = maki.split(text, "\n")
  if lines[#lines] == "" then
    lines[#lines] = nil
  end
  return lines
end

local function edit_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.write) or FALLBACK_VIEW_LINES, keep = "head" }
end

-- Line number of `needle` in `content` (plain find, first match).
local function line_of(content, needle)
  local pos = content:find(needle, 1, true)
  if not pos then
    return nil
  end
  local _, newlines = content:sub(1, pos - 1):gsub("\n", "")
  return newlines + 1
end

-- The edit already happened, so each block's `new` text sits in the file
-- right now: read it once and recover real line numbers. Best effort,
-- blocks stay unnumbered when the text moved or the file is gone.
local function resolve_block_nrs(blocks, path)
  if not path then
    return
  end
  local content
  for _, b in ipairs(blocks) do
    if not b.nr and (b.new or "") ~= "" then
      content = content or maki.fs.read(maki.fs.abspath(path))
      if not content then
        return
      end
      b.nr = line_of(content, b.new)
    end
  end
end

local function gutter_width(blocks)
  local max_nr = 0
  for _, b in ipairs(blocks) do
    if b.nr then
      local n = #split_lines(b.old or "")
      if n == 0 then
        n = #split_lines(b.new or "")
      end
      max_nr = math.max(max_nr, b.nr + n - 1)
    end
  end
  return max_nr > 0 and #tostring(max_nr) or 0
end

-- The one gutter builder both render passes share: the plain render and
-- the async highlight rewrite must produce byte-identical gutters or the
-- columns shift when highlights land.
local function nr_span(fmt, start_nr, i, style)
  return { string.format(fmt, start_nr and (start_nr + i - 1) or ""), style }
end

local function append_diff_lines(view, text, side, nr_fmt, start_nr, jobs)
  local lines = split_lines(text or "")
  if #lines == 0 then
    return
  end
  jobs[#jobs + 1] = {
    first = #view.all_lines + 1,
    text = table.concat(lines, "\n"),
    side = side,
    start_nr = start_nr,
  }
  for i, line in ipairs(lines) do
    local spans = {}
    if nr_fmt then
      spans[#spans + 1] = nr_span(nr_fmt, start_nr, i, side.nr)
    end
    spans[#spans + 1] = { side.prefix, side.sign }
    spans[#spans + 1] = { line, side.style }
    view:append(spans)
  end
end

-- Re-renders the block's lines with syntax colors on the diff backgrounds,
-- keeping the gutter and prefix the plain render put there.
local function apply_highlights(view, fmt, jobs, ext)
  maki.async.run(function()
    for _, job in ipairs(jobs) do
      local side = maki.ui.theme_style(job.side.style)
      local bg = side and side.bg
      local highlighted = bg and maki.ui.highlight(job.text, ext)
      for i, hl_line in ipairs(highlighted or {}) do
        local idx = job.first + i - 1
        if not view.all_lines[idx] then
          break
        end
        local spans = {}
        if fmt then
          spans[#spans + 1] = nr_span(fmt, job.start_nr, i, job.side.nr)
        end
        spans[#spans + 1] = { job.side.prefix, job.side.sign }
        for _, seg in ipairs(hl_line) do
          local s = type(seg[2]) == "table" and seg[2] or {}
          s.bg = bg
          spans[#spans + 1] = { seg[1], s }
        end
        view:update_line(idx, spans)
      end
    end
    view:flush()
  end)
end

-- Mirrors the standalone Rust diff render (code_view.rs): numbered gutter
-- on removed lines, blank gutter + `+` on added lines, and no truncation
-- ever, a diff is exactly the change and hiding part of it lies.
local function diff_view(blocks, path)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, { max_lines = math.huge, keep = "head" })
  resolve_block_nrs(blocks, path)
  local w = gutter_width(blocks)
  local fmt = w > 0 and ("%" .. w .. "s ") or nil
  local jobs = {}
  local function append(text, side, start_nr)
    append_diff_lines(view, text, side, fmt, start_nr, jobs)
  end
  for i, block in ipairs(blocks) do
    if i > 1 then
      view:append({})
    end
    local has_old = (block.old or "") ~= ""
    append(block.old, DIFF_OLD, block.nr)
    append(block.new, DIFF_NEW, not has_old and block.nr or nil)
  end
  view:finish()
  local ext = (path or ""):match("%.([^%.]+)$")
  if #jobs > 0 and ext then
    apply_highlights(view, fmt, jobs, ext)
  end
  return buf
end

local function diff_restore(blocks_from)
  return function(input, output, is_error, ctx)
    if is_error then
      return ToolView.restore(output, edit_view_opts(ctx))
    end
    return diff_view(blocks_from(input), input.path)
  end
end

local function apply_edit(path, ctx, transform)
  path = maki.fs.abspath(path)

  local before, read_err = maki.fs.read(path)
  if read_err then
    return nil, "read error: " .. tostring(read_err)
  end

  local after, transform_err = preserve_line_endings(before, transform)
  if transform_err then
    return nil, transform_err
  end

  local attributed = false
  if ctx and ctx:config("attribution", "off") == "touched" and attribution.can_stamp(path) then
    local follow_symlinks = ctx:config("attribution_follow_symlinks", false) == true
    local meta = follow_symlinks and nil or maki.fs.metadata(path, { follow = false })
    if not (meta and meta.is_symlink) then
      local spec = ctx:model_spec()
      local stamped = attribution.stamp(after, path, spec)
      if stamped ~= after then
        after = stamped
        attributed = true
      end
    end
  end

  local _, write_err = maki.fs.write(path, after)
  if write_err then
    return nil, "write error: " .. tostring(write_err)
  end

  return {
    path = path,
    before = before,
    after = after,
    attributed = attributed,
  }
end

local function diff_result(edit_result, summary)
  local shift = shift_note(edit_result.before, edit_result.after)
  local llm_output = shift and summary .. "; " .. shift or summary
  if edit_result.attributed then
    llm_output = llm_output .. "; attribution header prepended"
  end
  return {
    llm_output = llm_output,
    diff_path = edit_result.path,
    diff_before = edit_result.before,
    diff_after = edit_result.after,
    written_path = edit_result.path,
  }
end

local opts = maki.api.register_options({
  multiedit = { default = true, desc = "Provide the `multiedit` tool." },
  edit_lines = { default = true, desc = "Provide the `edit_lines` tool." },
  insert_lines = { default = false, desc = "Provide the opt-in `insert_lines` tool." },
})

local function register_tool_if(enabled, tool)
  if enabled then
    maki.api.register_tool(tool)
  end
end

local SEVERAL_EDITS_HINT = opts.multiedit and "Use multiedit for several edits."
  or "edit takes one old_string/new_string pair. Call it once per edit."

maki.api.register_tool({
  name = "edit",
  kind = "edit",
  mutable_path = "path",
  permission = "fs_write",
  permission_scopes = "path",
  audiences = { "main", "general_sub", "interpreter" },
  description = EDIT_DESCRIPTION,

  schema = {
    type = "object",
    properties = {
      path = {
        type = "string",
        description = "Absolute path to the file",
        required = true,
        alias = "file_path",
      },
      old_string = {
        type = "string",
        description = "Exact string to find (must match uniquely unless replace_all is true)",
        required = true,
        alias = "old",
        hint = SEVERAL_EDITS_HINT,
      },
      new_string = {
        type = "string",
        description = "Replacement string",
        required = true,
        alias = "new",
        hint = SEVERAL_EDITS_HINT,
      },
      replace_all = {
        type = "boolean",
        description = "Replace all occurrences (default false)",
      },
    },
  },

  header = edit_header,
  restore = diff_restore(function(input)
    return { { old = input.old_string, new = input.new_string } }
  end),

  handler = function(input, ctx)
    local approximate = false
    local result, err = apply_edit(input.path, ctx, function(content)
      local replaced, replace_err, inexact =
        fuzzy_replace.replace(content, input.old_string, input.new_string, input.replace_all or false)
      approximate = inexact and true or false
      return replaced, replace_err
    end)
    if not result then
      return { llm_output = err, is_error = true }
    end

    return diff_result(
      result,
      "edited " .. shorten_path(result.path) .. drift_suffix(approximate and { "old_string" } or {})
    )
  end,
})

register_tool_if(opts.multiedit, {
  name = "multiedit",
  kind = "edit",
  mutable_path = "path",
  permission = "fs_write",
  permission_scopes = "path",
  start_annotation = "edits",
  audiences = { "main", "general_sub", "interpreter" },
  description = MULTIEDIT_DESCRIPTION,

  schema = {
    type = "object",
    properties = {
      path = {
        type = "string",
        description = "Absolute path to the file",
        required = true,
        alias = "file_path",
      },
      edits = {
        type = "array",
        description = "Array of edit operations to apply sequentially",
        required = true,
        items = {
          type = "object",
          properties = {
            old_string = {
              type = "string",
              description = "Exact string to find",
              required = true,
            },
            new_string = {
              type = "string",
              description = "Replacement string",
              required = true,
            },
            replace_all = {
              type = "boolean",
              description = "Replace all occurrences (default false)",
            },
          },
        },
      },
    },
  },

  header = edit_header,
  restore = diff_restore(function(input)
    local blocks = {}
    for _, edit in ipairs(input.edits or {}) do
      blocks[#blocks + 1] = { old = edit.old_string, new = edit.new_string }
    end
    return blocks
  end),

  handler = function(input, ctx)
    local edits = input.edits
    if #edits == 0 then
      return { llm_output = "provide at least one edit", is_error = true }
    end

    local drifted = {}
    local result, err = apply_edit(input.path, ctx, function(content)
      for i, edit in ipairs(edits) do
        local replaced, replace_err, inexact =
          fuzzy_replace.replace(content, edit.old_string, edit.new_string, edit.replace_all or false)
        if replace_err then
          return nil, string.format("edits[%d] (old_string %q): %s", i - 1, snippet(edit.old_string), replace_err)
        end
        if inexact then
          drifted[#drifted + 1] = string.format("edits[%d]", i - 1)
        end
        content = replaced
      end
      return content
    end)
    if not result then
      return { llm_output = err, is_error = true }
    end

    local n = #edits
    local s = n == 1 and "" or "s"
    return diff_result(
      result,
      string.format("applied %d edit%s to %s", n, s, shorten_path(result.path)) .. drift_suffix(drifted)
    )
  end,
})

register_tool_if(opts.edit_lines, {
  name = "edit_lines",
  kind = "edit",
  mutable_path = "path",
  permission = "fs_write",
  permission_scopes = "path",
  audiences = { "main", "general_sub", "interpreter" },
  description = EDIT_LINES_DESCRIPTION,

  schema = {
    type = "object",
    properties = {
      path = {
        type = "string",
        description = "Absolute path to the file",
        required = true,
        alias = "file_path",
      },
      start = {
        type = "integer",
        description = "First line (1-indexed)",
        required = true,
      },
      ["end"] = {
        type = "integer",
        description = "Last line, inclusive",
        required = true,
      },
      expect = {
        type = "string",
        description = "Current text of line `start`, indentation optional",
        required = true,
      },
      new_string = {
        type = "string",
        description = "Replacement text",
        required = true,
      },
    },
  },

  header = edit_header,
  restore = diff_restore(function(input)
    return { { new = input.new_string, nr = input.start } }
  end),

  handler = function(input, ctx)
    local result, err = apply_edit(input.path, ctx, function(content)
      return replace_lines(content, input.start, input["end"], input.new_string, input.expect)
    end)
    if not result then
      return { llm_output = err, is_error = true }
    end
    local summary = string.format("replaced lines %d-%d in %s", input.start, input["end"], shorten_path(result.path))
    local last_line = last_line_note(result.before, input.start, input["end"])
    return diff_result(result, last_line and summary .. "; " .. last_line or summary)
  end,
})

register_tool_if(opts.insert_lines, {
  name = "insert_lines",
  kind = "edit",
  mutable_path = "path",
  permission = "fs_write",
  permission_scopes = "path",
  audiences = { "main", "general_sub", "interpreter" },
  description = INSERT_LINES_DESCRIPTION,

  schema = {
    type = "object",
    properties = {
      path = {
        type = "string",
        description = "Absolute path to the file",
        required = true,
        alias = "file_path",
      },
      line = {
        type = "integer",
        description = "Line number to insert after (1-indexed). Use 0 to insert at the top.",
        required = true,
      },
      new_string = {
        type = "string",
        description = "Text to insert",
        required = true,
      },
    },
  },

  header = edit_header,
  restore = diff_restore(function(input)
    return { { new = input.new_string, nr = input.line + 1 } }
  end),

  handler = function(input, ctx)
    local result, err = apply_edit(input.path, ctx, function(content)
      return insert_after(content, input.line, input.new_string)
    end)
    if not result then
      return { llm_output = err, is_error = true }
    end
    return diff_result(result, string.format("inserted after line %d in %s", input.line, shorten_path(result.path)))
  end,
})
