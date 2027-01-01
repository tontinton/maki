local truncate = require("@maki/truncate")
local ToolView = require("@maki/tool_view")
local shorten_path = require("@maki/shorten_path")
local model_path = require("@maki/model_path")
local output_limits = require("@maki/output_limits")

local NO_FILES_FOUND = "No files found"
local FILE_COUNT_FMT = "%d files"
local ONE_FILE = "1 file"

local opts = maki.api.register_options(output_limits.extend({
  search_result_limit = { default = 100, min = 10, desc = "Max files the model sees per search." },
}))

local function glob_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.grep) or 3, keep = "head" }
end

maki.api.register_tool({
  name = "glob",
  permission = "fs_read",
  kind = "search",
  parallel = true,
  description = [[Find files by glob pattern.

- Respects .gitignore. Matches dotfiles.
- Returns paths sorted by modification time (newest first), relative to the cwd, or absolute outside it.
- Prefer speculative parallel searches over sequential rounds.]],

  schema = {
    type = "object",
    properties = {
      { name = "pattern", type = "string", description = "Glob pattern (e.g. **/*.rs, src/**/*.ts)", required = true },
      { name = "path", type = "string", description = "Directory to search in (default: cwd)" },
    },
  },

  header = function(input)
    local buf = maki.ui.buf()
    local spans = { { shorten_path(input.pattern or ""), "tool" } }
    if input.path then
      spans[#spans + 1] = { " in ", "dim" }
      spans[#spans + 1] = { shorten_path(input.path), "path" }
    end
    buf:line(spans)
    return buf
  end,

  restore = function(_input, output, _is_error, ctx)
    return ToolView.restore(output, glob_view_opts(ctx))
  end,

  handler = function(input, ctx)
    local pattern = input.pattern
    if not pattern then
      return { llm_output = "error: pattern is required", is_error = true }
    end

    local max_lines, max_bytes = output_limits.resolve(opts, ctx)

    local files, err = maki.fs.glob(pattern, {
      path = input.path,
      gitignore = true,
      sort = "mtime",
      limit = ctx:output_mode() == "compact" and opts.search_result_limit or nil,
    })

    if not files then
      return { llm_output = "error: " .. err, is_error = true }
    end

    if #files == 0 then
      return { llm_output = NO_FILES_FOUND, annotation = FILE_COUNT_FMT:format(0) }
    end

    local lines = {}
    for i, f in ipairs(files) do
      lines[i] = model_path(f)
    end
    local text = table.concat(lines, "\n")
    local llm_output = truncate(text, max_lines, max_bytes)

    local buf = maki.ui.buf()
    local view = ToolView.new(buf, glob_view_opts(ctx))
    for _, line in ipairs(lines) do
      view:append(line)
    end
    view:finish()
    buf:on("click", function()
      view:toggle()
    end)

    return {
      llm_output = llm_output,
      body = buf,
      annotation = #files == 1 and ONE_FILE or FILE_COUNT_FMT:format(#files),
    }
  end,
})
