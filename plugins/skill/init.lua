local SKILL_FILE = "SKILL.md"
local NOT_FOUND = "skill not found: "
local REFERENCE_FILE = "lua-api.md"
local REFERENCE_UNAVAILABLE = "(unavailable; full reference inlined below)"
local shorten_path = require("maki.shorten_path")
local ToolView = require("maki.tool_view")
local helpers = require("skill_helpers")
local parse_frontmatter = helpers.parse_frontmatter
local skill_fields = helpers.skill_fields
local build_skill_list = helpers.build_skill_list
local format_output = helpers.format_output
local parse_output = helpers.parse_output

local PROJECT_SKILL_DIRS = {
  ".maki/skills",
  ".claude/skills",
  ".opencode/skills",
  ".agents/skills",
}
local GLOBAL_SKILL_DIRS = {
  ".claude/skills",
  ".config/opencode/skills",
  ".agents/skills",
}

local function scan_skill_dir(dir, skills)
  local entries = maki.fs.dir(dir)
  if not entries then
    return
  end
  for _, entry in ipairs(entries) do
    if entry[2] == "directory" then
      local skill_path = maki.fs.joinpath(dir, entry[1], SKILL_FILE)
      local content = maki.fs.read(skill_path)
      if content then
        local fm, body = parse_frontmatter(content)
        if body and #body > 0 then
          local name, description = skill_fields(fm, entry[1])
          skills[name] = {
            name = name,
            description = description,
            content = body,
            location = skill_path,
          }
        end
      end
    end
  end
end

local function find_project_ancestors(cwd)
  if not cwd then
    return {}
  end
  local dirs = { cwd }
  if maki.fs.metadata(maki.fs.joinpath(cwd, ".git")) then
    return dirs
  end
  for _, parent in ipairs(maki.fs.parents(cwd)) do
    dirs[#dirs + 1] = parent
    if maki.fs.metadata(maki.fs.joinpath(parent, ".git")) then
      break
    end
  end
  return dirs
end

local opts = maki.api.register_options({
  plugin_dev = { default = true, desc = "Offer the builtin maki-plugin-dev skill for writing maki plugins." },
})

local ok, builtin, reference = pcall(function()
  return require("plugin_dev"), require("plugin_dev_reference")
end)
if not ok then
  maki.log.warn("builtin plugin_dev skill unavailable: " .. tostring(builtin))
  builtin = nil
end

local function resolve_builtin_content()
  local state = maki.env.state_dir()
  if state then
    local dir = maki.fs.joinpath(state, "docs")
    local path = maki.fs.joinpath(dir, REFERENCE_FILE)
    local _, err = maki.fs.mkdir(dir, { parents = true })
    if not err then
      _, err = maki.fs.write(path, reference.content)
    end
    if not err then
      return (builtin.content:gsub(builtin.reference_placeholder, function()
        return path
      end))
    end
    maki.log.warn("failed to write lua api reference to " .. path .. ": " .. tostring(err))
  end
  local content = builtin.content:gsub(builtin.reference_placeholder, REFERENCE_UNAVAILABLE)
  return content .. "\n---\n\n" .. reference.content
end

local catalogue = maki.api.declare_slot("skill.catalogue", function(skills)
  return skills
end)

local function discover_skills(cwd, request)
  local skills = {}

  if builtin and opts.plugin_dev then
    skills[builtin.name] = {
      name = builtin.name,
      description = builtin.description,
      content = builtin.content,
      location = "builtin:" .. builtin.name,
      resolve = resolve_builtin_content,
    }
  end

  local config = maki.env.config_dir()
  if config then
    scan_skill_dir(maki.fs.joinpath(config, "skills"), skills)
  end

  local home = maki.uv.os_homedir()
  if home then
    for _, rel in ipairs(GLOBAL_SKILL_DIRS) do
      scan_skill_dir(maki.fs.joinpath(home, rel), skills)
    end
  end

  for _, ancestor in ipairs(find_project_ancestors(cwd)) do
    for _, rel in ipairs(PROJECT_SKILL_DIRS) do
      scan_skill_dir(maki.fs.joinpath(ancestor, rel), skills)
    end
  end

  return catalogue(skills, cwd, request)
end

local function view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return { max_lines = (tol and tol.other) or 3, keep = "head" }
end

-- Live call and restore both draw from the llm text, so the two views
-- cannot drift. Nil when the text is not a skill listing.
local function skill_view(output, ctx)
  local location, content = parse_output(output)
  if not location then
    return nil
  end

  local buf = maki.ui.buf()
  local view = ToolView.new(buf, view_opts(ctx))
  buf:on("click", function()
    view:toggle()
  end)
  view:set_highlight(content, location:match("%.([^%.]+)$") or "md")
  view:finish()

  local header = maki.ui.buf()
  header:line({ { shorten_path(location), "path" } })
  return { body = buf, header = header }
end

local intro = "Load a skill that provides instructions and workflows for specific tasks."
local description = intro .. build_skill_list(discover_skills(maki.uv.cwd()))

maki.api.create_autocmd("SkillCatalogue", {
  callback = function(ev)
    local request = ev.data
    local cwd = type(request) == "table" and request.cwd
    if type(cwd) ~= "string" or cwd:sub(1, 1) ~= "/" then
      return
    end
    local skills = discover_skills(cwd, request)
    if cwd == maki.uv.cwd() then
      description = intro .. build_skill_list(skills)
    end
  end,
})

maki.api.register_tool({
  name = "skill",
  kind = "read",
  permission = "fs_read",
  description = description,
  describe = function()
    return description
  end,

  schema = {
    type = "object",
    properties = {
      name = { type = "string", description = "Name of the skill to load", required = true },
      source = { type = "string", description = "Optional expected source; fail if it changed" },
    },
  },

  header = function(input)
    return input.name
  end,

  restore = function(_input, output, _is_error, ctx)
    return skill_view(output, ctx) or ToolView.restore(output, view_opts(ctx))
  end,

  handler = function(input, ctx)
    if not input.name then
      return { llm_output = "error: name is required", is_error = true }
    end

    local sid = ctx:session_id()
    local session = sid and maki.session.read({ session = sid })
    local skills = discover_skills(session and session.cwd or maki.uv.cwd())
    local skill = skills[input.name]
    if not skill then
      local available = build_skill_list(skills)
      return { llm_output = NOT_FOUND .. input.name .. available, is_error = true }
    end
    if input.source and skill.location ~= input.source then
      return { llm_output = "skill source changed; check /skills list", is_error = true }
    end
    if skill.resolve then
      local content, err = skill.resolve(ctx)
      if not content then
        return { llm_output = err or "skill unavailable", is_error = true }
      end
      skill.content = content
    end

    local llm_output = format_output(skill.location, skill.content)
    local result = skill_view(llm_output, ctx)
    result.llm_output = llm_output
    return result
  end,
})
