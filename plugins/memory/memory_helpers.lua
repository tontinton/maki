local M = {}

M.MAX_TAGS = 50
M.MAX_FILE_BYTES = 20 * 1024
M.CAP_HINT_REWRITE = "rewrite the memory to fit under the cap"
M.CAP_HINT_NARROW = "narrow tags or read files by path"
M.CAP_HINT_FILTER = "filter `list` by `tags`"
M.NO_MEMORIES_MSG = "No memories yet."
M.TAGS_FROM_STEM = "none, indexed under the filename stem"
M.REPLACE_GATED_FMT =
  "memory already holds %d bytes: use append to add to it or edit to change part of it, or pass force = true to replace the whole memory"

local MAX_TAG_LEN = 64
local MAX_REJECT_DISPLAY = 64
local SIZE_UNIT = 1024
local DETAIL_SEP = "·"
local TAG_STYLE = "keybind_section"
local SIZE_STYLE = "dim"
local WRITE_REJECT_PREFIX = "invalid tag(s) rejected: "
local READ_REJECT_PREFIX = "warning: ignored invalid tag(s): "
local UNREADABLE_PREFIX = "warning: unreadable memory files: "
local EDIT_HINT = "Notes are plain files; to change one, use `edit` on "
local NO_MATCH_MSG = "no memory files matched any of the given tags; use `list` to see available tags"
local PRUNE_ADVISORY = "Consider removing or consolidating stale memories to stay under " .. M.MAX_TAGS .. " tags."
local APPEND_TAGS_KEPT =
  "kept the tags the memory already has: `tags` and any frontmatter in `content` only head a new memory, and `write` retags one"
local function append_over_cap(path, size)
  return "appending to "
    .. path
    .. " would make it "
    .. size
    .. " bytes, over the "
    .. M.MAX_FILE_BYTES
    .. " byte cap: condense it with `write` using `force = true` or start a new memory"
end

local COMMANDS = { "list", "read", "write", "append", "delete" }
local VALID_COMMANDS = {}
for _, c in ipairs(COMMANDS) do
  VALID_COMMANDS[c] = true
end

-- Lua's bit32 is 32-bit only, so we split the 64-bit FNV-1a state into
-- hi/lo halves and propagate carries by hand during multiplication.
function M.fnv1a_64(data)
  local lo = 0x84222325
  local hi = 0xcbf29ce4
  local p_lo = 0x000001b3
  local p_hi = 0x00000100
  for i = 1, #data do
    lo = bit32.bxor(lo, string.byte(data, i))
    local ll = lo * p_lo
    local ll_lo = ll % 0x100000000
    local ll_hi = (ll - ll_lo) / 0x100000000
    local new_hi = (hi * p_lo + lo * p_hi + ll_hi) % 0x100000000
    lo = ll_lo
    hi = new_hi
  end
  return string.format("%08x%08x", hi, lo)
end

function M.project_id(path)
  local base = maki.fs.basename(path) or "root"
  return base .. "-" .. M.fnv1a_64(path)
end

function M.safe_resolve(memories_dir, relative: string?): (string?, string?)
  if not relative or relative == "" then
    return nil, "path is required"
  end
  local first = relative:sub(1, 1)
  if relative:find("\0") or first == "/" or first == "\\" or relative:match("^%a:") then
    return nil, "path must be relative"
  end
  local resolved = maki.fs.normalize(maki.fs.joinpath(memories_dir, relative))
  local norm_base = maki.fs.normalize(memories_dir)
  local sep = norm_base:find("\\") and "\\" or "/"
  local prefix = norm_base .. sep
  if resolved:sub(1, #prefix) ~= prefix then
    return nil, "path traversal outside memories directory is not allowed"
  end
  return resolved, nil
end

local function file_entries(dir)
  local files = {}
  for _, entry in ipairs(maki.fs.dir(dir) or {}) do
    if entry[2] == "file" then
      local meta = maki.fs.metadata(maki.fs.joinpath(dir, entry[1]))
      if meta then
        files[#files + 1] = { entry[1], meta.size, meta.mtime }
      end
    end
  end
  table.sort(files, function(a, b)
    return a[1] < b[1]
  end)
  return files
end

-- Coerces rather than rejects: any non-alphanumeric run becomes "_".
-- Returns nil only when nothing survives.
function M.normalize_tag(raw)
  if raw == nil then
    return nil
  end
  local s = tostring(raw):lower():gsub("[^%a%d]+", "_"):gsub("^_+", ""):gsub("_+$", "")
  if s == "" then
    return nil
  end
  return s:sub(1, MAX_TAG_LEN)
end

local function stem_tag(path)
  local base = maki.fs.basename(path) or path
  local stem = base:gsub("%.[^.]*$", "")
  if stem == "" then
    stem = base
  end
  return M.normalize_tag(stem) or "untagged"
end

function M.normalize_tags(list)
  local seen, out, rejected, coerced = {}, {}, {}, {}
  for _, t in ipairs(list) do
    local n = M.normalize_tag(t)
    if n then
      if not seen[n] then
        seen[n] = true
        out[#out + 1] = n
      end
      if n ~= tostring(t) then
        coerced[#coerced + 1] = tostring(t) .. " -> " .. n
      end
    else
      rejected[#rejected + 1] = tostring(t)
    end
  end
  return out, rejected, coerced
end

function M.format_rejected(rejected)
  if not rejected or #rejected == 0 then
    return nil
  end
  local out = {}
  for i, v in ipairs(rejected) do
    out[i] = #v > MAX_REJECT_DISPLAY and v:sub(1, MAX_REJECT_DISPLAY) .. "..." or v
  end
  return table.concat(out, ", ")
end

-- `dir` only feeds the unknown-command hint: models trained on memory tools
-- with in-tool edits (edit, str_replace, insert) land there, and the real
-- path lets them recover with the `edit` tool in one turn.
function M.validate_input(input, dir)
  local cmd = input.command
  local has_path = input.path ~= nil and input.path ~= ""
  if not VALID_COMMANDS[cmd] then
    local msg = "unknown command '" .. tostring(cmd) .. "'. Valid commands: " .. table.concat(COMMANDS, ", ")
    if dir then
      msg = msg .. ". " .. EDIT_HINT .. maki.fs.joinpath(dir, has_path and input.path or "<name>")
    end
    return msg
  end
  if input.tags ~= nil and type(input.tags) ~= "table" then
    return "'tags' must be an array"
  end
  local has_tags = type(input.tags) == "table" and #input.tags > 0
  if cmd == "read" then
    if has_path and has_tags then
      return "provide 'path' or 'tags', not both"
    end
    if not has_path and not has_tags then
      return "'path' or 'tags' is required for read"
    end
  elseif cmd == "write" or cmd == "append" then
    if not has_path then
      return "'path' is required for " .. cmd
    end
    if not input.content then
      return "'content' is required for " .. cmd
    end
  elseif cmd == "delete" then
    if not has_path then
      return "'path' is required for delete"
    end
  end
  return nil
end

-- Returns (want set, warning?, error?): error when no tag survives
-- normalization, warning when only some were rejected.
local function normalize_to_want(raw_tags)
  local normalized, rejected = M.normalize_tags(raw_tags)
  local r = M.format_rejected(rejected)
  if #normalized == 0 then
    return nil, nil, "no valid tags after normalization" .. (r and ("; rejected: " .. r) or "")
  end
  local want = {}
  for _, n in ipairs(normalized) do
    want[n] = true
  end
  return want, r and (READ_REJECT_PREFIX .. r) or nil
end

function M.validate_write_tags(raw_tags)
  local normalized, rejected, coerced = M.normalize_tags(raw_tags)
  local r = M.format_rejected(rejected)
  if r then
    return nil, WRITE_REJECT_PREFIX .. r
  end
  local note = #coerced > 0 and ("normalized: " .. table.concat(coerced, ", ")) or nil
  return normalized, nil, note
end

local function join_parts(sep, ...)
  local parts = {}
  for i = 1, select("#", ...) do
    local v = select(i, ...)
    if v then
      parts[#parts + 1] = v
    end
  end
  return table.concat(parts, sep)
end

local function combine_unreadable(warnings)
  if #warnings == 0 then
    return nil
  end
  return UNREADABLE_PREFIX .. table.concat(warnings, ", ")
end

-- Only a mapping is metadata. A bullet list between fences decodes to a table as
-- well, and taking it for a header would swallow the list, so a header needs a
-- key to carry tags in. Scalars, empty blocks and undecodable text stay visible
-- as body instead of vanishing from a note the moment it is read back.
local function is_mapping(value)
  if type(value) ~= "table" then
    return false
  end
  for key in pairs(value) do
    if type(key) == "string" then
      return true
    end
  end
  return false
end

function M.parse_frontmatter(content)
  local rest = content:match("^%s*%-%-%-\n(.*)")
  if not rest then
    return {}, content
  end
  local end_pos = rest:find("\n%-%-%-")
  if not end_pos then
    return {}, content
  end
  local fm = maki.yaml.decode(rest:sub(1, end_pos))
  if not is_mapping(fm) then
    return {}, content
  end
  return fm, rest:sub(end_pos + 4):match("^%s*(.-)%s*$")
end

function M.extract_tags(frontmatter)
  if type(frontmatter) ~= "table" then
    return nil
  end
  local raw = frontmatter.tags
  if type(raw) == "string" then
    raw = { raw }
  end
  if type(raw) ~= "table" then
    return nil
  end
  local out = M.normalize_tags(raw)
  return #out > 0 and out or nil
end

function M.tags_for_file(path, content, read_err)
  if content then
    local tags = M.take_frontmatter(content)
    if tags then
      return tags, nil
    end
  end
  return { stem_tag(path) }, read_err or (content == nil and "read error" or nil)
end

local function read_tags(dir, name)
  local content, read_err = maki.fs.read(maki.fs.joinpath(dir, name))
  local tags, warn = M.tags_for_file(name, content, read_err and tostring(read_err))
  return tags, warn
end

-- Tags per file, keyed on mtime and size so unchanged files are never re-read.
-- Unreadable files are never cached: a transient failure cannot pin stale stem tags.
local tag_cache = {}

local function cached_tags(dir, name, size, mtime)
  local key = maki.fs.joinpath(dir, name)
  local c = tag_cache[key]
  if c and mtime and c.mtime == mtime and c.size == size then
    return c.tags
  end
  local tags, warn = read_tags(dir, name)
  if not warn and mtime then
    tag_cache[key] = { mtime = mtime, size = size, tags = tags }
  end
  return tags, warn
end

local function has_wanted_tag(tags, want)
  for _, t in ipairs(tags) do
    if want[t] then
      return true
    end
  end
  return false
end

local function matching_entries(dir, want)
  local matches, warnings = {}, {}
  for _, f in ipairs(file_entries(dir)) do
    local name, size, mtime = f[1], f[2], f[3]
    local tags, warn = cached_tags(dir, name, size, mtime)
    if warn then
      warnings[#warnings + 1] = name .. ": " .. warn
    elseif has_wanted_tag(tags, want) then
      local content, read_err = maki.fs.read(maki.fs.joinpath(dir, name))
      if content then
        matches[#matches + 1] = { name = name, content = content, size = size }
      else
        warnings[#warnings + 1] = name .. ": " .. tostring(read_err)
      end
    end
  end
  return matches, warnings
end

-- Name-sorted, tags in frontmatter order, and unreadable files land in warnings
-- instead of the list.
function M.files_with_tags(dir)
  local files, warnings = {}, {}
  for _, f in ipairs(file_entries(dir)) do
    local name, size = f[1], f[2]
    local tags, warn = cached_tags(dir, name, size, f[3])
    if warn then
      warnings[#warnings + 1] = name .. ": " .. warn
    else
      files[#files + 1] = { name = name, size = size, tags = tags }
    end
  end
  return files, warnings
end

-- Groups files under their tags, most-used tag first (name breaks ties).
function M.group_by_tag(files)
  local by_tag, groups = {}, {}
  for _, f in ipairs(files) do
    for _, t in ipairs(f.tags) do
      local g = by_tag[t]
      if not g then
        g = { tag = t, files = {} }
        by_tag[t] = g
        groups[#groups + 1] = g
      end
      g.files[#g.files + 1] = { name = f.name, size = f.size }
    end
  end
  table.sort(groups, function(a, b)
    if #a.files == #b.files then
      return a.tag < b.tag
    end
    return #a.files > #b.files
  end)
  return groups
end

function M.grouped_tags(dir)
  local files, warnings = M.files_with_tags(dir)
  return M.group_by_tag(files), warnings
end

-- For the picker only. format_list keeps the exact "(N bytes)" the model reads.
function M.format_size(bytes)
  return bytes < SIZE_UNIT and bytes .. "B" or string.format("%.1fK", bytes / SIZE_UNIT)
end

-- A detail is right-aligned, so the size goes last and lands against the border
-- on every row, and the tags are elastic so a narrow row eats tag characters
-- and never leaves half a size behind.
function M.detail_parts(size, tags)
  local size_text = M.format_size(size)
  if not tags or #tags == 0 then
    return { { size_text, SIZE_STYLE } }
  end
  return {
    { table.concat(tags, ", "), TAG_STYLE, elastic = true },
    { " " .. DETAIL_SEP .. " " .. size_text, SIZE_STYLE },
  }
end

function M.format_tag_line(dir, max_tags)
  local groups, warnings = M.grouped_tags(dir)
  if #groups == 0 and #warnings == 0 then
    return nil
  end
  local tags = {}
  for i, g in ipairs(groups) do
    tags[i] = g.tag
  end
  local line = table.concat(tags, ", ", 1, math.min(#tags, max_tags))
  if #tags > max_tags then
    line = line .. " ... (" .. (#tags - max_tags) .. " tags omitted; use `list` to see all)"
  end
  if #warnings > 0 then
    line = (#line > 0 and line .. " " or "") .. "(unreadable: " .. #warnings .. ")"
  end
  return line
end

-- maki.yaml.encode renders an empty list as an empty mapping, so an untagged note
-- gets no frontmatter at all: tags_for_file falls back to the stem either way.
function M.encode_frontmatter(tags)
  if #tags == 0 then
    return ""
  end
  local yaml, _ = maki.yaml.encode({ tags = tags })
  return "---\n" .. yaml .. "---\n"
end

-- The one header rule for every path: `write` peels before adding its own, and
-- `read` plus the tag index peel what is already on disk, so a note written with
-- two headers before is found by its real tags without being rewritten. Models
-- often include a frontmatter block in `content` instead of passing `tags`, and
-- appending ours on top buries theirs, because a header ends at the first fence.
-- The note then lands indexed under its filename stem while its tags sit in the
-- body as dead text, which reads as "the tool ignored my tags".
function M.take_frontmatter(content)
  local raw, body, stripped = {}, content, false
  while true do
    local fm, rest = M.parse_frontmatter(body)
    if next(fm) == nil then
      if #raw == 0 then
        return nil, body, stripped
      end
      return M.normalize_tags(raw), body, stripped
    end
    stripped = true
    for _, t in ipairs(M.extract_tags(fm) or {}) do
      raw[#raw + 1] = t
    end
    body = rest
  end
end

-- A frontmatter block in `content` is honoured but worth teaching around, so the
-- result says where the tags went instead of leaving that to guesswork.
function M.advisory_suffix(note, stripped, adopted)
  local parts = {}
  if note then
    parts[#parts + 1] = note
  end
  if stripped then
    if adopted then
      parts[#parts + 1] = "used the tags from the frontmatter in `content`. Pass `tags` instead"
    else
      parts[#parts + 1] = "removed the frontmatter from `content`. The `tags` argument is what tags a note"
    end
  end
  return #parts > 0 and (". " .. table.concat(parts, ". ")) or ""
end

function M.cap_read_output(s, hint, ctx)
  if (ctx and ctx:output_mode() == "full") or #s <= M.MAX_FILE_BYTES then
    return s
  end
  -- Back off UTF-8 continuation bytes so the cut never splits a codepoint.
  local cut = M.MAX_FILE_BYTES
  while cut > 0 do
    local b = s:byte(cut + 1)
    if b < 0x80 or b >= 0xC0 then
      break
    end
    cut = cut - 1
  end
  return s:sub(1, cut) .. "\n... (output truncated at " .. M.MAX_FILE_BYTES .. " bytes; " .. hint .. ")"
end

function M.validate_write_size(content)
  if #content > M.MAX_FILE_BYTES then
    return "content exceeds "
      .. M.MAX_FILE_BYTES
      .. " bytes (got "
      .. #content
      .. "); split the memory or trim to stay under the cap"
  end
  return nil
end

function M.check_replace_gate(existing, force)
  if existing and existing.size > 0 and not force then
    return M.REPLACE_GATED_FMT:format(existing.size)
  end
  return nil
end

-- A running note grows by delta: `append` keeps the model from re-sending what is
-- already on disk, which is where a `write`-only update loop spends its tokens.
-- An existing note keeps its own header, so `tags` only heads a note that does not
-- exist yet, and the reply names the tags the note ends up with either way.
function M.append_note(dir, path, content, tags)
  local file_path, err = M.safe_resolve(dir, path)
  if not file_path then
    return nil, err
  end
  local inline_tags, body, stripped = M.take_frontmatter(content)
  local size_err = M.validate_write_size(body)
  if size_err then
    return nil, size_err
  end
  local _, mkdir_err = maki.fs.mkdir(dir, { parents = true })
  if mkdir_err then
    return nil, "append error: " .. mkdir_err
  end

  -- Reading the note costs the model nothing, and it is the only way to land the
  -- delta on a line of its own: `write` trims the body it stores, so a note can
  -- well end without a newline.
  local on_disk = maki.fs.read(file_path)
  local explicit = tags and #tags > 0
  local wanted = explicit and tags or inline_tags
  local head = ""
  local note
  local tagstr
  local chunk = body
  if on_disk then
    local kept = M.take_frontmatter(on_disk)
    tagstr = kept and #kept > 0 and table.concat(kept, ", ") or M.TAGS_FROM_STEM
    if wanted then
      -- The header on disk stays, so the only thing worth saying is that this
      -- call's tags went nowhere, whatever shape they arrived in.
      note = APPEND_TAGS_KEPT
      stripped = false
    end
    if not on_disk:find("\n$") then
      chunk = "\n" .. chunk
    end
  else
    local normalized, tag_err, tag_note = M.validate_write_tags(wanted or {})
    if tag_err then
      return nil, tag_err
    end
    head = M.encode_frontmatter(normalized)
    note = tag_note
    tagstr = #normalized > 0 and table.concat(normalized, ", ") or M.TAGS_FROM_STEM
  end
  if not chunk:find("\n$") then
    chunk = chunk .. "\n"
  end

  -- `read` keeps the head and cuts the tail, so a note grown past the cap would
  -- hide its newest appends from every later session. Refuse the delta instead
  -- and leave the note as it is, the same way `write` refuses an over-cap body.
  local size = (on_disk and #on_disk or 0) + #head + #chunk
  if size > M.MAX_FILE_BYTES then
    return nil, append_over_cap(path, size)
  end

  local ok, append_err = maki.fs.append(file_path, head .. chunk)
  if not ok then
    return nil, "append error: " .. tostring(append_err)
  end

  local out = "appended "
    .. path
    .. " ("
    .. (on_disk and "now " or "created, ")
    .. size
    .. " bytes; tags: "
    .. tagstr
    .. ")"
  return {
    llm_output = out .. M.advisory_suffix(note, stripped, not explicit and inline_tags ~= nil),
    body = body,
  }
end

function M.format_read_entry(name, size, content)
  local tags, body = M.take_frontmatter(content)
  local header = name .. " (" .. size .. " bytes)"
  if tags then
    header = header .. " [" .. table.concat(tags, ", ") .. "]"
  end
  return header .. "\n\n" .. body
end

function M.format_list(dir, raw_tags, ctx)
  local want, warning
  if raw_tags and #raw_tags > 0 then
    local werr
    want, warning, werr = normalize_to_want(raw_tags)
    if werr then
      return nil, werr
    end
  end

  local groups, read_warnings = M.grouped_tags(dir)
  if #groups == 0 and not want then
    return join_parts("\n", combine_unreadable(read_warnings), M.NO_MEMORIES_MSG)
  end

  local lines = {}
  local matched = 0
  for _, g in ipairs(groups) do
    if not want or want[g.tag] then
      matched = matched + 1
      lines[#lines + 1] = g.tag .. " (" .. #g.files .. ")"
      for _, f in ipairs(g.files) do
        lines[#lines + 1] = "  - " .. f.name .. " (" .. f.size .. " bytes)"
      end
      lines[#lines + 1] = ""
    end
  end

  local unreadable = combine_unreadable(read_warnings)
  if matched == 0 then
    return join_parts("\n", warning, unreadable, NO_MATCH_MSG)
  end
  local body = M.cap_read_output(table.concat(lines, "\n"), M.CAP_HINT_FILTER, ctx)
  if not want and #groups > M.MAX_TAGS then
    body = body .. "\n" .. PRUNE_ADVISORY
  end
  return join_parts("\n", warning, unreadable, body), nil
end

function M.format_read(dir, raw_tags, ctx)
  local want, warning, err = normalize_to_want(raw_tags)
  if err then
    return nil, err
  end

  local matches, read_warnings = matching_entries(dir, want)
  local parts = {}
  for _, m in ipairs(matches) do
    parts[#parts + 1] = M.format_read_entry(m.name, m.size, m.content)
  end

  local hint = #parts <= 1 and M.CAP_HINT_REWRITE or M.CAP_HINT_NARROW
  local body = #parts > 0 and M.cap_read_output(table.concat(parts, "\n\n"), hint, ctx) or NO_MATCH_MSG
  return join_parts("\n\n", warning, combine_unreadable(read_warnings), body)
end

return M
