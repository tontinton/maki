local ToolView = require("@maki/tool_view")
local helpers = require("memory_helpers")
local ListPicker = require("@maki/list_picker")
local Toast = require("@maki/toast")

local WRITE_TOOLS = { "write", "edit", "multiedit", "edit_lines", "insert_lines" }
local VIEW_PREF_FILE = "picker_view"

-- A toast and not a flash, because this feedback has to stay readable while
-- the picker is still covering the screen. Kept local on purpose: claiming the
-- global `maki.notify` slot here would put a "memory" toast in front of every
-- other plugin's notices too.
local function notify(msg)
  Toast.show(msg, { title = "memory" })
end

local function memories_path_suffix(): string?
  local cwd = maki.uv.cwd()
  if not cwd then
    return nil
  end
  local root = maki.fs.root(cwd, ".git") or cwd
  return "projects/" .. helpers.project_id(root) .. "/memories"
end

-- Notes live outside cwd, where file-write tools normally prompt; pre-allow
-- them here so the agent can edit notes directly.
local function register_write_rules()
  local state = maki.env.state_dir()
  local suffix = memories_path_suffix()
  if not state or not suffix then
    return
  end
  local dir = maki.fs.joinpath(state, suffix)
  for _, tool in ipairs(WRITE_TOOLS) do
    -- The edit sub-tools are opt-in, and a rule naming an unregistered tool
    -- is dropped with a warning. Ask first, or a default config logs that
    -- warning at every startup.
    if maki.api.get_tool(tool) then
      maki.api.register_permission_rule({ tool = tool, scope = dir .. "/**" })
    end
  end
end
register_write_rules()

-- Reads and writes share one directory: the state dir. `~/.maki` is read only
-- by `maki migrate xdg`, so preferring it here would return a directory this
-- version never writes to.
local function resolve_dir(): string?
  local suffix = memories_path_suffix()
  local state = maki.env.state_dir()
  if not state then
    return nil, "cannot resolve state dir"
  end
  if not suffix then
    return nil, "cannot resolve project dir"
  end
  return maki.fs.joinpath(state, suffix)
end

maki.api.register_prompt_hint({
  prompt = "system",
  slot = "after_instructions",
  content = function()
    local dir = resolve_dir()
    if not dir then
      return nil
    end
    local tag_line = helpers.format_tag_line(dir, helpers.MAX_TAGS)
    if not tag_line then
      return nil
    end
    return "\n\nMemory tags (memory `read` by `tags`): " .. tag_line .. "\n"
  end,
})

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Proactively save non-obvious project gotchas and architecture decisions to **memory**.",
})

local function render_content(content, path, ctx)
  local buf = maki.ui.buf()
  local tol = ctx:tool_output_lines()
  local view = ToolView.new(buf, {
    max_lines = (tol and tol.write) or 5,
    keep = "head",
  })
  buf:on("click", function()
    view:toggle()
  end)

  local ext = path:match("%.([^%.]+)$") or "md"
  if not view:set_highlight(content, ext) then
    view:append_text(content)
  end
  view:finish()
  return buf
end

local function cmd_read(path, dir, ctx)
  local file_path, err = helpers.safe_resolve(dir, path)
  if not file_path then
    return nil, err
  end
  local content, read_err = maki.fs.read(file_path)
  if not content then
    return nil, "read error: " .. read_err
  end
  local formatted =
    helpers.cap_read_output(helpers.format_read_entry(path, #content, content), helpers.CAP_HINT_REWRITE, ctx)
  return {
    llm_output = formatted,
    body = render_content(formatted, path, ctx),
  }
end

-- A frontmatter block in `content` is honoured but worth teaching around, so the
-- result says where the tags went instead of leaving that to guesswork.
local function cmd_write(path, content, tags, force, dir, ctx)
  local file_path, err = helpers.safe_resolve(dir, path)
  if not file_path then
    return nil, err
  end

  local inline_tags, body, stripped = helpers.take_frontmatter(content)
  local size_err = helpers.validate_write_size(body)
  if size_err then
    return nil, size_err
  end
  local explicit = tags and #tags > 0
  local adopted = not explicit and inline_tags ~= nil
  local normalized, tag_err, note = helpers.validate_write_tags(explicit and tags or inline_tags or {})
  if tag_err then
    return nil, tag_err
  end
  local full = helpers.encode_frontmatter(normalized) .. body
  local _, mkdir_err = maki.fs.mkdir(dir, { parents = true })
  if mkdir_err then
    return nil, "write error: " .. mkdir_err
  end
  -- A replace reports both sizes, because the drop is the only cue the model
  -- gets that the rewrite discarded content.
  local existing = maki.fs.metadata(file_path)
  local gate_err = helpers.check_replace_gate(existing, force)
  if gate_err then
    return nil, gate_err
  end
  local ok, write_err = maki.fs.write(file_path, full)
  if not ok then
    return nil, "write error: " .. tostring(write_err)
  end
  local head
  if existing then
    head = "replaced " .. path .. " (" .. existing.size .. " -> " .. #full .. " bytes, tags: "
  else
    head = "wrote " .. path .. " (tags: "
  end
  return {
    llm_output = head
      .. (#normalized > 0 and table.concat(normalized, ", ") or helpers.TAGS_FROM_STEM)
      .. ")"
      .. helpers.advisory_suffix(note, stripped, adopted),
    body = render_content(body, path, ctx),
  }
end

-- A running note grows by delta, so `append` never asks the model to re-send what
-- is already on it. The reply view shows the delta, not the whole note.
local function cmd_append(path, content, tags, dir, ctx)
  local res, err = helpers.append_note(dir, path, content, tags)
  if not res then
    return nil, err
  end
  res.body = render_content(res.body, path, ctx)
  return res
end

local function cmd_delete(path, dir)
  local file_path, err = helpers.safe_resolve(dir, path)
  if not file_path then
    return nil, err
  end
  if not maki.fs.metadata(file_path) then
    return nil, "'" .. path .. "' does not exist"
  end
  local ok, rm_err = maki.fs.rm(file_path)
  if not ok then
    return nil, "delete error: " .. tostring(rm_err)
  end
  return "deleted " .. path
end

local function with_dir(res, dir)
  local prefix = "dir: " .. dir .. "\n\n"
  if type(res) == "string" then
    return prefix .. res
  end
  res.llm_output = prefix .. res.llm_output
  return res
end

maki.api.register_tool({
  name = "memory",
  description = "Persistent, project-scoped scratchpad for learnings, patterns, decisions, and gotchas across sessions.\n\n"
    .. "- Notes are retrieved by tag; reuse the tags from your system prompt when they fit.\n"
    .. "- Save important context before compaction or to build up project knowledge.\n"
    .. "- Keep entries concise and current. Delete outdated information.\n"
    .. "- Notes are plain files, and `list` and `read` report the dir.\n"
    .. "- To update a note, use `append` to add to the end without reading it first, or the `edit` tool on `<dir>/<name>` for targeted changes. `write` replaces the whole note and discards everything not in `content`; an existing note needs `force = true` to be replaced, so reserve it for new notes and deliberate rewrites.",

  schema = {
    type = "object",
    properties = {
      {
        name = "command",
        type = "string",
        enum = { "list", "read", "write", "append", "delete" },
        hint = "memory has no search. Use list or read with tags to find an entry. To update it, use `append` or the `edit` tool on its file. `write` replaces the whole body and needs `force = true` on an existing memory.",
        description = "- `list`: tag-grouped index, no bodies; optional `tags`.\n"
          .. "- `read`: one body by `path`, or collated bodies by `tags`.\n"
          .. "- `write`: create `path` with `content`, or replace its whole body and discard what was there. An existing note needs `force = true` to be replaced. Optional `tags`.\n"
          .. "- `append`: add `content` to the end of `path`, creating it with `tags` when missing. Refused when the note would pass the read cap, condense it with `write` using `force = true`.\n"
          .. "- `delete`: `path`.",
        required = true,
      },
      { name = "path", type = "string", description = "Relative path, e.g. 'architecture.md'." },
      {
        name = "content",
        type = "string",
        description = "Body for write or append. For `write` this is the whole note and everything not in it is discarded. Tags go in `tags`. Never include frontmatter.",
      },
      {
        name = "tags",
        type = "array",
        items = { type = "string" },
        description = "snake_case tags. Filter for list/read; assigned on write, or on append when the memory is new (defaults to the filename stem).",
      },
      {
        name = "force",
        type = "boolean",
        description = "Replace an existing memory, discarding what it holds. Updates go through append or edit; force is for deliberate rewrites.",
      },
    },
  },

  header = function(input)
    local parts = { input.command or "" }
    if input.path then
      parts[#parts + 1] = input.path
    elseif input.tags then
      parts[#parts + 1] = table.concat(input.tags, ",")
    end
    return table.concat(parts, " ")
  end,

  restore = function(input, output, _is_error, ctx)
    local content = ((input.command == "write" or input.command == "append") and input.content) or output
    return render_content(content, input.path or "memory.md", ctx)
  end,

  handler = function(input, ctx)
    if type(input.tags) == "string" then
      input.tags = { input.tags }
    end
    local cmd = input.command
    local dir, dir_err = resolve_dir()
    local verr = helpers.validate_input(input, dir)
    if verr then
      return { llm_output = "error: " .. verr, is_error = true }
    end
    if not dir then
      return { llm_output = "error: " .. dir_err, is_error = true }
    end

    local result, err
    if cmd == "list" then
      result, err = helpers.format_list(dir, input.tags, ctx)
    elseif cmd == "read" then
      if input.tags and #input.tags > 0 then
        result, err = helpers.format_read(dir, input.tags, ctx)
      else
        result, err = cmd_read(input.path, dir, ctx)
      end
    elseif cmd == "write" then
      result, err = cmd_write(input.path, input.content, input.tags, input.force, dir, ctx)
    elseif cmd == "append" then
      result, err = cmd_append(input.path, input.content, input.tags, dir, ctx)
    elseif cmd == "delete" then
      result, err = cmd_delete(input.path, dir)
    end
    if err then
      return { llm_output = "error: " .. err, is_error = true }
    end
    if cmd == "list" or cmd == "read" then
      return with_dir(result, dir)
    end
    return result
  end,
})

local function flat_rows(files)
  local items = {}
  for i, f in ipairs(files) do
    items[i] = { label = f.name, detail = helpers.detail_parts(f.size, f.tags) }
  end
  return items
end

-- No tags on the row: the section header names the tag, and the tint shows
-- which other sections hold the same file.
local function grouped_rows(files)
  local items = {}
  for _, g in ipairs(helpers.group_by_tag(files)) do
    for _, f in ipairs(g.files) do
      items[#items + 1] = {
        label = f.name,
        detail = helpers.format_size(f.size),
        section = g.tag,
        section_detail = "(" .. #g.files .. ")",
      }
    end
  end
  return items
end

local VIEWS = {
  { id = "flat", rows = flat_rows },
  { id = "grouped", rows = grouped_rows },
}

-- Remembered across runs, so /memory opens the way you left it. A preference
-- and not project data, so it lives with maki's other state and not in the
-- memories directory.
local function view_pref_path()
  local state = maki.env.state_dir()
  return state and maki.fs.joinpath(state, "memory", VIEW_PREF_FILE)
end

local function load_view()
  local path = view_pref_path()
  local saved = path and maki.fs.read(path)
  for i, v in ipairs(VIEWS) do
    if v.id == saved then
      return i
    end
  end
  return 1
end

local function save_view(view)
  local path = view_pref_path()
  if not path then
    return
  end
  local _, err = maki.fs.mkdir(maki.fs.dirname(path), { parents = true })
  if not err then
    _, err = maki.fs.write(path, VIEWS[view].id)
  end
  if err then
    maki.log.warn("memory: cannot save the picker view to " .. path .. ": " .. tostring(err))
  end
end

maki.api.register_command({
  name = "/memory",
  description = "View, edit, and delete memory files",
  handler = function()
    local dir = resolve_dir()
    if not dir then
      maki.ui.flash("Cannot resolve memory directory")
      return
    end

    local view = load_view()
    -- The only place rows are built, so the two views can never disagree about
    -- what is on disk.
    local function build()
      local files, warnings = helpers.files_with_tags(dir)
      if #warnings > 0 then
        notify(#warnings .. " unreadable memory file(s)")
      end
      return VIEWS[view].rows(files)
    end

    local items = build()
    if #items == 0 then
      maki.ui.flash("No memories yet")
      return
    end
    local last_cursor = 1
    while true do
      local event = ListPicker.open(items, {
        title = " Memory Files ",
        cursor = last_cursor,
        key = function(item)
          return item.label
        end,
        submit_keys = { "<C-o>" },
        live_keys = {
          ["<Tab>"] = function()
            view = view % #VIEWS + 1
            save_view(view)
            return build()
          end,
        },
        footer = {
          { "Enter", "open" },
          { "Ctrl+O", "edit" },
          { "Ctrl+D", "delete" },
          { "Tab", "switch view" },
        },
      })

      if event.type == "close" then
        break
      end

      last_cursor = event.index
      if event.type == "choice" then
        local path = maki.fs.joinpath(dir, event.item.label)
        if maki.ui.open_editor(path) == 0 then
          items = build()
        end
      elseif event.type == "delete" then
        local ok, err = maki.fs.rm(maki.fs.joinpath(dir, event.item.label))
        if ok then
          notify("Deleted " .. event.item.label)
          items = build()
          if #items == 0 then
            break
          end
        else
          notify("Delete failed: " .. tostring(err))
        end
      else
        break
      end
    end
  end,
})
