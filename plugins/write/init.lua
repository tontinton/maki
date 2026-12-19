local shorten_path = require("maki.shorten_path")
local ToolView = require("maki.tool_view")

local DESCRIPTION = [[Write content to a file, replacing existing content.

- Creates parent directories if needed.
- Overwriting a file that ends with a newline keeps one when `content` omits it.
- Always read the file first before writing.
- NEVER create files unless absolutely necessary - prefer editing existing files.
- NEVER proactively create documentation files (*.md) or README files. Only create documentation files if explicitly requested by the User.]]

-- `read` never shows the trailing newline, so the model drops it from
-- `content` more often than not. An overwrite keeps the state a file came
-- with; an append writes the file's tail verbatim, so it keeps whatever
-- the appended text ends with. A caller that holds the file's real bytes,
-- like the Python sandbox, sends `exact` and gets them unchanged.
local function preserve_trailing_newline(path, content)
  if content == "" then
    return content
  end
  local tail = maki.fs.read_bytes(path, { offset = -1 })
  if tail and buffer.len(tail) > 0 and buffer.tostring(tail) == "\n" and content:sub(-1) ~= "\n" then
    return content .. "\n"
  end
  return content
end

local function write_view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.write) or 5, keep = "head" }
end

local function build_view(content, path, ctx)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, write_view_opts(ctx))
  view:set_highlight(content, path:match("%.([^%.]+)$") or "")
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

maki.api.register_tool({
  name = "write",
  kind = "edit",
  mutable_path = "path",
  permission = "fs_write",
  permission_scopes = "path",
  audiences = { "main", "general_sub", "interpreter" },
  description = DESCRIPTION,

  schema = {
    type = "object",
    properties = {
      path = {
        type = "string",
        description = "Absolute path to the file",
        required = true,
        alias = "file_path",
      },
      content = {
        type = "string",
        description = "The complete file content to write",
        required = true,
      },
      append = {
        type = "boolean",
        description = "Add content to the end of the file instead of replacing it",
      },
      exact = {
        type = "boolean",
        description = "Write `content` byte-for-byte, skipping the trailing-newline preservation. Callers that hold the file's real bytes set this, like the Python sandbox's `open()`.",
      },
    },
  },

  header = function(input)
    local buf = maki.ui.buf()
    buf:line({ { shorten_path(input.path or ""), "path" } })
    return buf
  end,

  restore = function(input, output, _is_error, ctx)
    local content = input.content or ""
    if content == "" then
      return ToolView.restore(output, write_view_opts(ctx))
    end
    return build_view(content, input.path or "", ctx)
  end,

  handler = function(input, ctx)
    local raw = input.path
    if not raw then
      return { llm_output = "error: path is required", is_error = true }
    end
    local content = input.content
    if not content then
      return { llm_output = "error: content is required", is_error = true }
    end

    local path = maki.fs.abspath(raw)

    local parent = maki.fs.dirname(path)
    if parent then
      local _, mkdir_err = maki.fs.mkdir(parent, { parents = true })
      if mkdir_err then
        return { llm_output = "write error: " .. mkdir_err, is_error = true }
      end
    end

    if not input.append and not input.exact then
      content = preserve_trailing_newline(path, content)
    end

    local write = input.append and maki.fs.append or maki.fs.write
    local _, write_err = write(path, content)
    if write_err then
      return { llm_output = "write error: " .. tostring(write_err), is_error = true }
    end

    local byte_count = #content
    local rel = shorten_path(path)
    local llm_output = string.format("wrote %d bytes to %s", byte_count, rel)
    if input.append then
      llm_output = string.format("appended %d bytes to %s", byte_count, rel)
      local meta = maki.fs.metadata(path)
      if meta then
        llm_output = string.format("%s (file now %d bytes)", llm_output, meta.size)
      end
    end
    local annotation = string.format("%d bytes", byte_count)

    return {
      llm_output = llm_output,
      body = build_view(content, path, ctx),
      annotation = annotation,
      written_path = path,
    }
  end,
})
