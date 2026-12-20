local attribution = require("maki.attribution")
local shorten_path = require("maki.shorten_path")
local ToolView = require("maki.tool_view")

local DESCRIPTION = [[Write content to a file, replacing existing content.

- Creates parent directories if needed.
- Always read the file first before writing.
- NEVER create files unless absolutely necessary - prefer editing existing files.
- NEVER proactively create documentation files (*.md) or README files. Only create documentation files if explicitly requested by the User.]]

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

    local attributed = false
    local attr_mode = ctx:config("attribution", "off")
    if
      not input.append
      and (attr_mode == "new" or attr_mode == "overwrite" or attr_mode == "touched")
      and attribution.can_stamp(path)
    then
      local follow_symlinks = ctx:config("attribution_follow_symlinks", false) == true
      local meta = maki.fs.metadata(path, { follow = follow_symlinks })
      local is_blocked_symlink = not follow_symlinks and meta ~= nil and meta.is_symlink
      if not is_blocked_symlink and (attr_mode ~= "new" or meta == nil) then
        local spec = ctx:model_spec()
        local stamped = attribution.stamp(content, path, spec)
        if stamped ~= content then
          content = stamped
          attributed = true
        end
      end
    end

    local parent = maki.fs.dirname(path)
    if parent then
      local _, mkdir_err = maki.fs.mkdir(parent, { parents = true })
      if mkdir_err then
        return { llm_output = "write error: " .. mkdir_err, is_error = true }
      end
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
    if attributed then
      llm_output = llm_output .. "; attribution header prepended"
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
