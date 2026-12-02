local FIELD_TRUNCATE_THRESHOLD = 8
local LINE_WRAP_THRESHOLD = 120
local MAX_INT = math.maxinteger or (2 ^ 53)
local PARSE_ERROR_NOTE = "[no entries: file has syntax errors - use the read tool instead]"

local EXT_TO_LANG = {
  rs = "rust",
  py = "python",
  pyi = "python",
  ts = "typescript",
  tsx = "tsx",
  js = "javascript",
  jsx = "tsx",
  mjs = "javascript",
  cjs = "javascript",
  gleam = "gleam",
  go = "go",
  htm = "html",
  html = "html",
  java = "java",
  c = "c",
  h = "c",
  cpp = "cpp",
  cc = "cpp",
  cxx = "cpp",
  hpp = "cpp",
  hxx = "cpp",
  hh = "cpp",
  ixx = "cpp",
  cs = "c_sharp",
  rb = "ruby",
  rake = "ruby",
  gemspec = "ruby",
  php = "php",
  swift = "swift",
  kt = "kotlin",
  kts = "kotlin",
  scala = "scala",
  sc = "scala",
  sh = "bash",
  bash = "bash",
  zsh = "bash",
  lua = "lua_lang",
  ex = "elixir",
  exs = "elixir",
  md = "markdown",
  markdown = "markdown",
  clj = "clojure",
  cljs = "clojure",
  cljc = "clojure",
  bb = "clojure",
  bzl = "bazel_bzl",
  v = "v",
  zig = "zig",
  nix = "nix",
  dart = "dart",
  toml = "toml",
  yaml = "yaml",
  yml = "yaml",
  sql = "sql",
  css = "css",
  json = "json",
  hcl = "hcl",
  tf = "hcl",
  tfvars = "hcl",
  dockerfile = "containerfile",
  mk = "make",
}

local FILENAME_TO_LANG = {
  ["MODULE.bazel"] = "bazel_module",
  ["BUILD"] = "bazel_build",
  ["BUILD.bazel"] = "bazel_build",
  ["Containerfile"] = "containerfile",
  ["Dockerfile"] = "containerfile",
  ["GNUmakefile"] = "make",
  ["Makefile"] = "make",
}

-- JavaScript goes through the TSX grammar because that grammar is a superset
-- of JavaScript and handles JSX. The one thing it gives up is the `<T>expr`
-- type assertion, and that is TypeScript only, so a .js file never has one.
local LANG_TO_PARSER = {
  lua_lang = "lua",
  javascript = "tsx",
  bazel_build = "starlark",
  bazel_module = "starlark",
  bazel_bzl = "starlark",
}

local function parser_name(lang)
  return LANG_TO_PARSER[lang] or lang
end

local function get_text(node, source)
  return maki.treesitter.get_node_text(node, source)
end

local function line_start(node)
  local row = node:start()
  return row + 1
end

local function line_end(node)
  local row = node:end_()
  return row + 1
end

local function format_range(s, e)
  if s == e then
    return "[" .. s .. "]"
  end
  return "[" .. s .. "-" .. e .. "]"
end

local function ranged(text, range)
  return { body = text, range = range }
end

local function find_child(node, kind)
  for _, child in ipairs(node:children()) do
    if child:type() == kind then
      return child
    end
  end
  return nil
end

local function compact_ws(s)
  return (s:gsub("%s+", " "))
end

local function fold_lines(s)
  return (s:gsub("%s*\n%s*", " "))
end

local function truncate(s, max)
  if #s <= max then
    return s
  end
  local boundary = max - 11
  if boundary < 0 then
    boundary = 0
  end
  local cut = s:sub(1, boundary)
  if cut:find("\n", 1, true) then
    return cut .. "\n[truncated]"
  end
  return cut .. "[truncated]"
end

local function truncated_msg(total)
  return "[" .. (total - FIELD_TRUNCATE_THRESHOLD) .. " more truncated]"
end

local function wrap_csv(items, indent)
  local lines = {}
  local current = indent
  for i, item in ipairs(items) do
    local addition
    if i == 1 then
      addition = item
    else
      addition = ", " .. item
    end
    if i > 1 and #current + #addition > LINE_WRAP_THRESHOLD then
      lines[#lines + 1] = current
      current = indent .. item
    else
      current = current .. addition
    end
  end
  if current:match("%S") then
    lines[#lines + 1] = current
  end
  return lines
end

-- Imports get broken into path segments and merged into a trie,
-- so `use std::io` and `use std::fs` collapse into `std::{fs, io}`.
local function new_trie()
  return { children = {}, is_leaf = false, _keys = {} }
end

local function trie_insert(trie, segments)
  local node = trie
  for _, seg in ipairs(segments) do
    if not node.children[seg] then
      node.children[seg] = new_trie()
      node._keys[#node._keys + 1] = seg
    end
    node = node.children[seg]
  end
  node.is_leaf = true
end

local function sorted_keys(trie)
  local keys = {}
  local seen = {}
  for _, k in ipairs(trie._keys) do
    if not seen[k] then
      seen[k] = true
      keys[#keys + 1] = k
    end
  end
  table.sort(keys)
  return keys
end

local render_children

local function render_node(seg, node, sep)
  if not next(node.children) then
    return { seg }
  end

  local rendered = render_children(node, sep)

  if node.is_leaf then
    local out = { seg }
    for _, item in ipairs(rendered) do
      out[#out + 1] = seg .. sep .. item
    end
    return out
  end

  if #rendered == 1 then
    return { seg .. sep .. rendered[1] }
  else
    return { seg .. sep .. "{" .. table.concat(rendered, ", ") .. "}" }
  end
end

render_children = function(trie, sep)
  local result = {}
  local keys = sorted_keys(trie)
  for _, seg in ipairs(keys) do
    local node = trie.children[seg]
    for _, line in ipairs(render_node(seg, node, sep)) do
      result[#result + 1] = line
    end
  end
  return result
end

-- Brace-aware separator search: nested groups like std::{fs, net::{TcpStream}}
-- need to split only at the top level, not inside braces.
local function find_sep(text, sep)
  local depth = 0
  local sep_len = #sep
  for i = 1, #text do
    local c = text:sub(i, i)
    if c == "{" then
      depth = depth + 1
    elseif c == "}" then
      if depth > 0 then
        depth = depth - 1
      end
    elseif depth == 0 and text:sub(i, i + sep_len - 1) == sep then
      return i
    end
  end
  return nil
end

local function split_top_level(text, delim)
  local results = {}
  local depth = 0
  local start = 1
  for i = 1, #text do
    local c = text:byte(i)
    if c == 123 then
      depth = depth + 1
    elseif c == 125 then
      if depth > 0 then
        depth = depth - 1
      end
    elseif c == delim:byte(1) and depth == 0 then
      local part = text:sub(start, i - 1)
      part = part:match("^%s*(.-)%s*$")
      results[#results + 1] = part
      start = i + 1
    end
  end
  local last = text:sub(start)
  last = last:match("^%s*(.-)%s*$")
  if #last > 0 then
    results[#results + 1] = last
  end
  return results
end

-- Turns `std::{fs, net::{TcpStream}}` into flat paths like
-- {"std", "fs"} and {"std", "net", "TcpStream"} by walking
-- brace groups with a stack instead of recursion.
local function expand_import(text, sep)
  local results = {}
  local stack = { { {}, text:match("^%s*(.-)%s*$") } }

  while #stack > 0 do
    local top = table.remove(stack)
    local prefix, remaining = top[1], top[2]

    if #remaining == 0 then
      if #prefix > 0 then
        results[#results + 1] = prefix
      end
    else
      local pos = find_sep(remaining, sep)
      if not pos then
        local path = {}
        for _, p in ipairs(prefix) do
          path[#path + 1] = p
        end
        path[#path + 1] = remaining
        results[#results + 1] = path
      else
        local segment = remaining:sub(1, pos - 1)
        local rest = remaining:sub(pos + #sep)

        local new_prefix = {}
        for _, p in ipairs(prefix) do
          new_prefix[#new_prefix + 1] = p
        end
        new_prefix[#new_prefix + 1] = segment

        local inner = rest:match("^{(.*)}$")
        if inner then
          local items = split_top_level(inner, ",")
          for i = #items, 1, -1 do
            local cp = {}
            for _, p in ipairs(new_prefix) do
              cp[#cp + 1] = p
            end
            stack[#stack + 1] = { cp, items[i] }
          end
        else
          stack[#stack + 1] = { new_prefix, rest }
        end
      end
    end
  end

  return results
end

local SECTIONS = {
  { key = "Import", header = "imports:" },
  { key = "Module", header = "mod:" },
  { key = "Constant", header = "consts:" },
  { key = "Rule", header = "rules:" },
  { key = "Instruction", header = "instructions:" },
  { key = "Target", header = "targets:" },
  { key = "Block", header = "blocks:" },
  { key = "Type", header = "types:" },
  { key = "Trait", header = "traits:" },
  { key = "Impl", header = "impls:" },
  { key = "Function", header = "fns:" },
  { key = "Class", header = "classes:" },
  { key = "Macro", header = "macros:" },
  { key = "Form", header = "forms:" },
  { key = "Heading", header = "headings:" },
}

local SECTION = {}
local SECTION_HEADER = {}
for i, def in ipairs(SECTIONS) do
  SECTION[def.key] = i
  SECTION_HEADER[i] = def.header
end

local CHILD_DETAILED = "detailed"
local CHILD_BRIEF = "brief"

local function item_entry(section, first_line, last_line, text)
  return {
    section = section,
    line_start = first_line,
    line_end = last_line,
    kind = "item",
    text = text,
    children = {},
    attrs = {},
    child_kind = CHILD_DETAILED,
  }
end

local function new_entry(section, node, text)
  return item_entry(section, line_start(node), line_end(node), text)
end

local function import_entry(first_line, last_line, paths, keyword)
  return {
    section = SECTION.Import,
    line_start = first_line,
    line_end = last_line,
    kind = "import",
    paths = paths,
    keyword = keyword,
  }
end

local function new_import_entry(node, paths, keyword)
  return import_entry(line_start(node), line_end(node), paths, keyword)
end

local function split_path(text, sep)
  local path = {}
  for part in text:gmatch("[^" .. sep:gsub("%W", "%%%0") .. "]+") do
    path[#path + 1] = part
  end
  return path
end

local function simple_import_path(text, prefixes, sep)
  local cleaned = text
  for _, prefix in ipairs(prefixes) do
    local m = cleaned:match("^" .. prefix .. "(.*)")
    if m then
      cleaned = m
      break
    end
  end
  return split_path(cleaned:gsub(";%s*$", ""):match("^%s*(.-)%s*$"), sep)
end

local function simple_import(node, source, prefixes, sep)
  return new_import_entry(node, { simple_import_path(get_text(node, source), prefixes, sep) })
end

local function extract_fields_truncated(body, source, field_kinds, format_fn)
  if type(field_kinds) == "string" then
    field_kinds = { field_kinds }
  end
  local fields = {}
  local total = 0
  for _, child in ipairs(body:children()) do
    if table.find(field_kinds, child:type()) then
      total = total + 1
      if total <= FIELD_TRUNCATE_THRESHOLD then
        fields[#fields + 1] = format_fn(child, source)
      end
    end
  end
  if total > FIELD_TRUNCATE_THRESHOLD then
    fields[#fields + 1] = truncated_msg(total)
  end
  return fields
end

-- Module-level docs (like //! in Rust) sit before any real item.
-- We collect them as a range and stop at the first non-doc node.
local function detect_module_doc(root, source, is_module_doc_fn, is_attr_fn)
  if not is_module_doc_fn then
    return nil
  end
  local start_line, end_line_val
  for _, child in ipairs(root:children()) do
    if is_module_doc_fn(child, source) then
      local l = line_start(child)
      if not start_line then
        start_line = l
      end
      local er, ec = child:end_()
      local el
      if ec == 0 then
        el = er
      else
        el = er + 1
      end
      end_line_val = el
    elseif not (is_attr_fn and is_attr_fn(child)) and not child:extra() then
      break
    end
  end
  if start_line then
    return { start_line, end_line_val }
  end
  return nil
end

local render_item_lines

local TRUNCATED_SUFFIX = "[truncated]"
local TRUNCATED_INFIX = " more truncated]"

local function ends_with_truncation(s)
  if s:sub(-#TRUNCATED_SUFFIX) == TRUNCATED_SUFFIX then
    return true
  end
  return s:find("%[%d+" .. TRUNCATED_INFIX .. "$") ~= nil
end

local function emit_body_with_range(body, range, out, meta)
  if body:find("\n", 1, true) then
    local leading = body:match("^(%s*)") or ""
    local lines = maki.split(body, "\n")
    for i, line in ipairs(lines) do
      if i == 1 then
        out[#out + 1] = line .. " " .. range
        meta[#out] = { body = line, range = range }
      else
        line = leading .. line
        out[#out + 1] = line
        if ends_with_truncation(line) then
          meta[#out] = { tag = "dim" }
        end
      end
    end
  else
    out[#out + 1] = body .. " " .. range
    if ends_with_truncation(body) then
      meta[#out] = { tag = "dim" }
    else
      meta[#out] = { body = body, range = range }
    end
  end
end

render_item_lines = function(entry, out, indent, meta)
  local prefix = string.rep(" ", indent)
  for _, attr in ipairs(entry.attrs or {}) do
    out[#out + 1] = prefix .. attr
  end
  local range = format_range(entry.line_start, entry.line_end)
  local body = prefix .. entry.text
  emit_body_with_range(body, range, out, meta)
  if entry.child_kind == CHILD_BRIEF and #(entry.children or {}) > 0 then
    local children = entry.children
    local last = children[#children]
    local has_trunc = type(last) == "string" and ends_with_truncation(last)
    if has_trunc then
      children = { table.unpack(children, 1, #children - 1) }
    end
    local csv_items = {}
    for _, c in ipairs(children) do
      csv_items[#csv_items + 1] = type(c) == "table" and (c.body .. " " .. c.range) or c
    end
    for _, line in ipairs(wrap_csv(csv_items, prefix .. "  ")) do
      out[#out + 1] = line
      meta[#out] = { tag = "dim" }
    end
    if has_trunc then
      out[#out + 1] = prefix .. "  " .. last
      meta[#out] = { tag = "dim" }
    end
  else
    for _, child in ipairs(entry.children or {}) do
      if type(child) == "table" and child.body then
        local cbody = prefix .. "  " .. child.body
        emit_body_with_range(cbody, child.range, out, meta)
      elseif type(child) == "table" then
        render_item_lines(child, out, indent + 2, meta)
      else
        out[#out + 1] = prefix .. "  " .. child
        if type(child) == "string" and ends_with_truncation(child) then
          meta[#out] = { tag = "dim" }
        end
      end
    end
  end
end

local function format_skeleton(entries, test_lines, module_doc, import_sep)
  local out = {}
  local meta = {}

  local function emit_section(label, range)
    out[#out + 1] = label .. (range or "")
    meta[#out] = range and { tag = "section", body = label, range = range } or { tag = "section" }
  end

  local function items_range(items)
    local lo, hi = MAX_INT, 0
    for _, e in ipairs(items) do
      if e.line_start < lo then
        lo = e.line_start
      end
      if e.line_end > hi then
        hi = e.line_end
      end
    end
    return format_range(lo, hi)
  end

  local function lines_range(lines)
    local lo, hi = MAX_INT, 0
    for _, l in ipairs(lines) do
      if l < lo then
        lo = l
      end
      if l > hi then
        hi = l
      end
    end
    return format_range(lo, hi)
  end

  if module_doc then
    emit_section("module doc: ", format_range(module_doc[1], module_doc[2]))
  end

  local grouped = {}
  for _, entry in ipairs(entries) do
    local s = entry.section
    if not grouped[s] then
      grouped[s] = {}
    end
    local g = grouped[s]
    g[#g + 1] = entry
  end

  for _, sec_def in ipairs(SECTIONS) do
    local sec = SECTION[sec_def.key]
    local items = grouped[sec]
    if items and #items > 0 then
      local header = SECTION_HEADER[sec]
      if sec == SECTION.Import then
        if #out > 0 then
          out[#out + 1] = ""
        end
        emit_section("imports: ", items_range(items))

        local keyword_order = {}
        local keyword_tries = {}
        for _, entry in ipairs(items) do
          local kw = entry.keyword or "import"
          if not keyword_tries[kw] then
            keyword_tries[kw] = new_trie()
            keyword_order[#keyword_order + 1] = kw
          end
          local trie = keyword_tries[kw]
          for _, path in ipairs(entry.paths) do
            trie_insert(trie, path)
          end
        end

        table.sort(keyword_order)

        for _, kw in ipairs(keyword_order) do
          local trie = keyword_tries[kw]
          local lines = render_children(trie, import_sep)
          if kw == "import" then
            for _, line in ipairs(lines) do
              out[#out + 1] = "  " .. line
            end
          else
            for _, line in ipairs(lines) do
              out[#out + 1] = "  " .. kw .. ": " .. line
            end
          end
        end
      elseif sec == SECTION.Module then
        if #out > 0 then
          out[#out + 1] = ""
        end
        emit_section(header .. " ", items_range(items))
        local names = {}
        for _, e in ipairs(items) do
          names[#names + 1] = e.text
        end
        for _, line in ipairs(wrap_csv(names, "  ")) do
          out[#out + 1] = line
        end
      elseif sec == SECTION.Heading then
        if #out > 0 then
          out[#out + 1] = ""
        end
        emit_section(header)
        for _, entry in ipairs(items) do
          local range = format_range(entry.line_start, entry.line_end)
          local body = "  " .. entry.text
          out[#out + 1] = body .. " " .. range
          meta[#out] = { body = body, range = range }
        end
      else
        if #out > 0 then
          out[#out + 1] = ""
        end
        emit_section(header)
        for _, entry in ipairs(items) do
          if entry.kind == "item" then
            render_item_lines(entry, out, 2, meta)
          end
        end
      end
    end
  end

  if test_lines and #test_lines > 0 then
    if #out > 0 then
      out[#out + 1] = ""
    end
    emit_section("tests: ", lines_range(test_lines))
  end

  if #out == 0 then
    return "", {}
  end
  return table.concat(out, "\n") .. "\n", meta
end

local function prefixed(vis, rest)
  if vis == "" then
    return rest
  end
  return vis .. " " .. rest
end

local function extract_enum_variants(body, source, variant_kind)
  local values = {}
  for _, child in ipairs(body:children()) do
    if child:type() == variant_kind then
      local name_node = child:field("name")[1]
      local name = name_node and get_text(name_node, source) or "_"
      values[#values + 1] = name
    end
  end
  return values
end

local function extract_body_members(body, source, rules)
  local members = {}
  local field_counts = {}
  for _, child in ipairs(body:children()) do
    local kind = child:type()
    local rule = nil
    for _, r in ipairs(rules) do
      if r.kind == kind then
        rule = r
        break
      end
    end
    if rule then
      if rule.handler == "method" then
        local sig = rule.fn(child, source)
        if sig then
          local lr = format_range(line_start(child), line_end(child))
          members[#members + 1] = ranged(sig, lr)
        end
      elseif rule.handler == "field" then
        local counter = rule.counter or kind
        field_counts[counter] = (field_counts[counter] or 0) + 1
        if field_counts[counter] <= FIELD_TRUNCATE_THRESHOLD then
          local text = rule.fn(child, source)
          local lr = format_range(line_start(child), line_end(child))
          members[#members + 1] = ranged(text, lr)
        end
      end
    end
  end
  for _, count in pairs(field_counts) do
    if count > FIELD_TRUNCATE_THRESHOLD then
      members[#members + 1] = truncated_msg(count)
    end
  end
  return members
end

local U = {
  prefixed = prefixed,
  extract_enum_variants = extract_enum_variants,
  extract_body_members = extract_body_members,
  SECTION = SECTION,
  FIELD_TRUNCATE_THRESHOLD = FIELD_TRUNCATE_THRESHOLD,
  CHILD_BRIEF = CHILD_BRIEF,
  get_text = get_text,
  line_start = line_start,
  line_end = line_end,
  find_child = find_child,
  compact_ws = compact_ws,
  truncate = truncate,
  truncated_msg = truncated_msg,
  new_entry = new_entry,
  new_import_entry = new_import_entry,
  simple_import = simple_import,
  expand_import = expand_import,
  format_range = format_range,
  ranged = ranged,
  extract_fields_truncated = extract_fields_truncated,
  format_skeleton = format_skeleton,
}

-- What a query's `@definition.<kind>` capture becomes. A member inside a
-- container is a line under it, and anywhere else an entry of its own.
local KIND_SECTION = {
  ["function"] = SECTION.Function,
  routine = SECTION.Function,
  method = SECTION.Impl,
  impl = SECTION.Impl,
  type = SECTION.Type,
  trait = SECTION.Trait,
  class = SECTION.Class,
  constant = SECTION.Constant,
  module = SECTION.Module,
  macro = SECTION.Macro,
}
local MEMBER = { method = true, field = true, variant = true }
local CONTAINER = { type = true, trait = true, impl = true, class = true, routine = true }
local DEFINITION_PREFIX = "definition."
local IMPORT = "import"
local IMPORT_PATH = "path"
local IMPORT_PREFIX = "path.prefix"
local IMPORT_KEYWORD = "import.keyword"
local RANGE_START = "start"
local NAME = "name"
local CONTEXT = "context"
local SHORT_CONTEXT = "context.short"
local TRAILING_CONTEXT = "context.trailing"
local DOC = "doc"
local MODULE_DOC = "doc.module"
local ATTRIBUTE_NODE = "attribute"
local MARK = { [DOC] = true, [MODULE_DOC] = true, [ATTRIBUTE_NODE] = true }
local METHOD = "method"
local VARIANT = "variant"
local GROUP = "group"
local KEPT = "kept"
local RANGED = "ranged"
local ATTRIBUTES = "attributes"
local PREFIX = "prefix"
local SUFFIX = "suffix"
local SPACED = "spaced"
local SHORT = "short"
local SHORT_CONTEXT_LENGTH = 60
-- Every pattern starts at a child of the root, so nothing declared inside a
-- function body is ever matched.
local TOP_LEVEL = { max_start_depth = 1 }

-- Every method call on a node finds it in the tree again, so one call fetches
-- all that the engine needs to know about where {node} is, onto {item}.
local function locate(item, node)
  local first_row, _, first, last_row, _, last = node:range(true)
  item.first, item.last = first, last
  item.line_start, item.line_end = first_row + 1, last_row + 1
end

local function by_first(a, b)
  return a.first < b.first
end

-- The line a definition shows: its `@name` and `@context` captures in source
-- order, set apart by a space unless they touch in the source. A language's
-- `summaries` may give a capture name a function that words the node itself.
-- `@context.trailing` pieces come after all the others, like a type after its name.
local function definition_text(pieces, source, summaries, spaced, short_length)
  for _, piece in ipairs(pieces) do
    locate(piece, piece.node)
  end
  table.sort(pieces, by_first)
  local parts, trailing = {}, {}
  local last, last_trailing = -1, -1
  for _, piece in ipairs(pieces) do
    if piece.name == TRAILING_CONTEXT then
      if piece.first >= last_trailing then
        trailing[#trailing + 1] = " " .. compact_ws(source:sub(piece.first + 1, piece.last))
        last_trailing = piece.last
      end
    elseif piece.first >= last then
      local summarize = summaries and summaries[piece.name]
      local text = summarize and summarize(piece.node, source) or source:sub(piece.first + 1, piece.last)
      if piece.name == SHORT_CONTEXT then
        text = truncate(fold_lines(text), short_length or SHORT_CONTEXT_LENGTH)
      else
        text = compact_ws(text)
      end
      if #parts > 0 and (spaced or piece.first > last) then
        parts[#parts + 1] = " "
      end
      parts[#parts + 1] = text
      last = piece.last
    end
  end
  return table.concat(parts) .. table.concat(trailing)
end

local function import_paths(text, sep)
  return { split_path(text:match("^[\"'](.+)[\"']$") or text, sep) }
end

-- One match of the language's query: a definition with the pieces of its
-- line, or an import with its paths.
local function read_match(names, captures)
  local found = { pieces = {}, paths = {} }
  local path_nodes, path_prefix = {}, nil
  for index, nodes in pairs(captures) do
    local name = names[index]
    if name == IMPORT then
      found.import = nodes[1]
    elseif name == IMPORT_PATH then
      path_nodes = nodes
    elseif name == IMPORT_PREFIX then
      path_prefix = nodes[1]
    elseif name == IMPORT_KEYWORD then
      found.keyword = nodes[1]
    elseif name == RANGE_START then
      found.start = nodes[1]
    elseif name:sub(1, #DEFINITION_PREFIX) == DEFINITION_PREFIX then
      found.node = nodes[1]
      found.kind = name:sub(#DEFINITION_PREFIX + 1)
    elseif MARK[name] then
      found.node = nodes[1]
      found.mark = name
    elseif name == NAME or name:sub(1, #CONTEXT) == CONTEXT then
      for _, node in ipairs(nodes) do
        table.insert(found.pieces, { name = name, node = node })
      end
    end
  end
  for _, node in ipairs(path_nodes) do
    table.insert(found.paths, { node = node, prefix = path_prefix })
  end
  return found
end

-- Matches of one pattern repeat the nodes they share, and each is a piece once.
local function add_pieces(definition, pieces)
  for _, piece in ipairs(pieces) do
    local id = piece.node:id()
    if not definition.piece_ids[id] then
      definition.piece_ids[id] = true
      table.insert(definition.pieces, piece)
    end
  end
end

-- {text_of} words the member, which a field past the threshold never needs.
local function add_member(container, definition, text_of)
  local entry = container.entry
  if definition.kind == VARIANT then
    entry.child_kind = CHILD_BRIEF
  end
  if definition.kind ~= METHOD then
    container.fields = container.fields + 1
    if container.fields > FIELD_TRUNCATE_THRESHOLD and not definition.kept then
      container.dropped = true
      return
    end
  end
  local text = (container.member_prefix or "") .. text_of(definition)
  local shows_range = definition.kind == METHOD or definition.ranged
  local range = format_range(definition.line_start, definition.line_end)
  table.insert(entry.children, shows_range and ranged(text, range) or text)
end

local function close_container(container)
  if container.dropped then
    table.insert(container.entry.children, (container.member_prefix or "") .. truncated_msg(container.fields))
  end
end

-- Collects {scope} and every node below it whose children are top-level
-- declarations too, which are the kinds a language names in `scopes`: an
-- `#ifdef` block in C, a namespace body in C++.
local function declaration_scopes(scope, kinds, scopes)
  scopes[#scopes + 1] = scope
  for _, child in ipairs(scope:named_children()) do
    if kinds[child:type()] then
      declaration_scopes(child, kinds, scopes)
    end
  end
  return scopes
end

-- The query's matches at the top level of the root and of each scope in it.
local function top_level_matches(query, scope_kinds, root, source)
  local scopes = scope_kinds and declaration_scopes(root, scope_kinds, {}) or { root }
  local next_scope = 1
  local matches = function() end
  return function()
    while true do
      local pattern, captures, properties = matches()
      if pattern then
        return pattern, captures, properties
      end
      local scope = scopes[next_scope]
      if not scope then
        return nil
      end
      next_scope = next_scope + 1
      matches = query:iter_matches(scope, source, nil, nil, TOP_LEVEL)
    end
  end
end

-- Runs the language's query over the top-level declarations and returns the
-- entries in source order, each with the byte it starts at, and the ids of
-- the nodes it marked. The query uses the capture names of tree-sitter's tag
-- queries, and any capture not listed here only serves a pattern's predicates.
--
-- `@definition.<kind>` is on the declaration, `@name` on its name and
-- `@context` on whatever else its line should show. Matches of one pattern on
-- one declaration add up, and when several patterns match it, the first in the
-- query wins. `@start` is a node whose first line the range starts at instead.
-- A `@definition.group` inside a container puts its own line and a dot in
-- front of the members inside it, and counts their fields by itself.
--
-- `@import` marks an import, `@path` each path in it, `@path.prefix` what
-- every one of those paths starts with, and `@import.keyword` the kind of
-- import, as the imports section groups them.
--
-- `@doc` marks a doc comment, `@doc.module` a module's own and `@attribute` an
-- attribute, as they stand in front of a declaration.
--
-- A pattern sets these with `#set!`: `prefix` and `suffix` start and end its
-- line with that text, `spaced` puts a space between pieces that touch, and
-- `short` is the length its `@context.short` is cut at. Fields past the
-- threshold are left out unless `kept`, a field shows its lines when `ranged`,
-- and `attributes` lists the language's `shown_attrs` above the entry.
local function query_entries(lang, parser, source, root)
  lang.compiled = lang.compiled or {}
  local query = lang.compiled[parser] or maki.treesitter.query.parse(parser, lang.query)
  lang.compiled[parser] = query
  local names = query.captures

  local definitions, imports = {}, {}
  local marked = { [DOC] = {}, [MODULE_DOC] = {}, [ATTRIBUTE_NODE] = {} }
  for pattern, captures, properties in top_level_matches(query, lang.scopes, root, source) do
    local found = read_match(names, captures)
    local pieces = found.pieces
    found.pattern = pattern
    found.kept = properties[KEPT]
    found.ranged = properties[RANGED]
    found.attributes = properties[ATTRIBUTES]
    found.prefix = properties[PREFIX]
    found.suffix = properties[SUFFIX]
    found.spaced = properties[SPACED]
    found.short = tonumber(properties[SHORT])
    local seen = found.import and imports or definitions
    local id = (found.import or found.node):id()
    local earlier = seen[id]
    if found.mark then
      marked[found.mark][id] = true
    elseif found.import and earlier and earlier.pattern == pattern then
      table.move(found.paths, 1, #found.paths, #earlier.paths + 1, earlier.paths)
    elseif earlier and earlier.pattern == pattern then
      add_pieces(earlier, found.pieces)
    elseif not earlier or pattern < earlier.pattern then
      found.pieces, found.piece_ids = {}, {}
      add_pieces(found, pieces)
      seen[id] = found
    end
  end

  local entries = {}
  for _, import in pairs(imports) do
    local paths = {}
    for _, path in ipairs(import.paths) do
      local text = get_text(path.node, source)
      if path.prefix then
        text = get_text(path.prefix, source) .. lang.import_separator .. text
      end
      local expanded = lang.import_paths and lang.import_paths(text) or import_paths(text, lang.import_separator)
      table.move(expanded, 1, #expanded, #paths + 1, paths)
    end
    locate(import, import.import)
    local keyword = import.keyword and get_text(import.keyword, source)
    local entry = import_entry(import.line_start, import.line_end, paths, keyword)
    table.insert(entries, { first = import.first, entry = entry })
  end

  local ordered = {}
  for _, definition in pairs(definitions) do
    locate(definition, definition.node)
    if definition.start then
      definition.line_start = line_start(definition.start)
    end
    ordered[#ordered + 1] = definition
  end
  table.sort(ordered, function(a, b)
    if a.first ~= b.first then
      return a.first < b.first
    end
    return a.last > b.last
  end)

  local function text_of(definition)
    local text = definition_text(definition.pieces, source, lang.summaries, definition.spaced, definition.short)
    return (definition.prefix or "") .. text .. (definition.suffix or "")
  end

  local open = {}
  for _, definition in ipairs(ordered) do
    while #open > 0 and open[#open].last <= definition.first do
      close_container(table.remove(open))
    end
    local container = open[#open]
    local section = KIND_SECTION[definition.kind]
    if container and definition.kind == GROUP then
      definition.entry, definition.fields = container.entry, 0
      definition.member_prefix = text_of(definition) .. "."
      open[#open + 1] = definition
    elseif container and MEMBER[definition.kind] then
      add_member(container, definition, text_of)
    elseif section then
      definition.entry = item_entry(section, definition.line_start, definition.line_end, text_of(definition))
      definition.entry.shows_attrs = definition.attributes
      table.insert(entries, { first = definition.first, entry = definition.entry })
      if CONTAINER[definition.kind] then
        definition.fields = 0
        open[#open + 1] = definition
      end
    end
  end
  for depth = #open, 1, -1 do
    close_container(open[depth])
  end

  table.sort(entries, by_first)
  return entries, marked
end

local function matching_attrs(attrs, source, words)
  local texts = {}
  for _, attr in ipairs(attrs) do
    local text = get_text(attr, source)
    for _, word in ipairs(words) do
      if text:find(word, 1, true) then
        texts[#texts + 1] = text
        break
      end
    end
  end
  return texts
end

local function default_extract(lang, parser, source, root)
  if lang.validate_root then
    local err = lang.validate_root(root)
    if err then
      return nil, err
    end
  end
  local entries = {}
  local test_lines = {}

  local queried, marked
  if lang.query then
    queried, marked = query_entries(lang, parser, source, root)
  end
  -- A query marks these nodes itself, a hand-written extractor has a hook.
  local function marks(kind, hook)
    return marked and function(node)
      return marked[kind][node:id()]
    end or hook
  end
  local is_doc = marks(DOC, lang.is_doc_comment)
  local is_attr = marks(ATTRIBUTE_NODE, lang.is_attr)
  local is_test = lang.is_test_node
  local next_queried = 1
  local attrs, doc_start = {}, nil

  for _, child in ipairs(root:children()) do
    local extracted
    if queried then
      extracted = {}
      local _, _, _, _, _, last = child:range(true)
      while queried[next_queried] and queried[next_queried].first < last do
        extracted[#extracted + 1] = queried[next_queried].entry
        next_queried = next_queried + 1
      end
    end
    -- Attributes and doc comments get attached to the next real item instead:
    -- the attributes right in front of it, and the line its doc comments
    -- start at, so the line range covers the full annotated item.
    if is_attr and is_attr(child) then
      attrs[#attrs + 1] = child
    elseif is_doc and is_doc(child, source) then
      attrs = {}
      doc_start = doc_start or line_start(child)
    else
      if is_test and is_test(child, source, attrs) then
        test_lines[#test_lines + 1] = line_start(child)
      else
        extracted = extracted or lang.extract_nodes(child, source, attrs)
        for i, entry in ipairs(extracted) do
          if entry.shows_attrs then
            entry.attrs = matching_attrs(attrs, source, lang.shown_attrs)
          end
          if i == 1 and doc_start and doc_start < entry.line_start then
            entry.line_start = doc_start
          end
          entries[#entries + 1] = entry
        end
      end
      attrs, doc_start = {}, nil
    end
  end

  local module_doc = detect_module_doc(root, source, marks(MODULE_DOC, lang.is_module_doc), is_attr)
  return format_skeleton(entries, test_lines, module_doc, lang.import_separator)
end

local function validate_lang(name, lang)
  if lang.extract then
    assert(type(lang.extract) == "function", name .. ": extract must be a function")
    return
  end
  assert(
    type(lang.query) == "string" or type(lang.extract_nodes) == "function",
    name .. ": missing query or extract_nodes"
  )
  assert(type(lang.import_separator) == "string", name .. ": missing import_separator")
  for _, opt in ipairs({ "is_doc_comment", "is_module_doc", "is_attr", "is_test_node", "validate_root" }) do
    local v = lang[opt]
    assert(v == nil or type(v) == "function", name .. ": " .. opt .. " must be nil or function")
  end
end

local LANG_ALIASES = {
  javascript = "typescript",
  tsx = "typescript",
}

local KNOWN_LANGS = {}
for _, map in ipairs({ EXT_TO_LANG, FILENAME_TO_LANG }) do
  for _, lang in pairs(map) do
    KNOWN_LANGS[LANG_ALIASES[lang] or lang] = true
  end
end

-- One index call needs one language, and requiring all ~34 extractors up front
-- costs most of the plugin's load time, so they load on first use.
local EXTRACTORS = {}

local function extractor_for(name)
  if EXTRACTORS[name] then
    return EXTRACTORS[name]
  end
  -- Guards the require below: only a name we map an extension or filename to
  -- may turn into a module path.
  if not KNOWN_LANGS[name] then
    return nil
  end

  -- Bazel file-kind extractors live in lang/bazel/ because BUILD.bazel and
  -- MODULE.bazel are detected by filename (not by extension), and all three
  -- share the "starlark" tree-sitter parser.
  local bazel_kind = name:match("^bazel_(.+)$")
  local lang = require(bazel_kind and ("lang.bazel." .. bazel_kind) or ("lang." .. name))(U)
  validate_lang(name, lang)

  local extract = lang.extract
    or function(source, root, parser)
      return default_extract(lang, parser, source, root)
    end
  EXTRACTORS[name] = extract
  return extract
end

local function index_source(source, lang_name)
  local extractor = extractor_for(LANG_ALIASES[lang_name] or lang_name)
  if not extractor then
    return nil, "unsupported language: " .. tostring(lang_name)
  end
  local parser = parser_name(lang_name)
  local root = maki.treesitter.get_parser(source, parser):parse()[1]:root()
  local skeleton, meta = extractor(source, root, parser)
  -- An empty skeleton reads as "this file declares nothing", and that is the
  -- wrong story to tell when the parser choked on the file instead.
  if skeleton == "" and root:has_error() then
    skeleton = PARSE_ERROR_NOTE .. "\n"
  end
  return skeleton, meta
end

local LANG_TO_EXT = {}
for ext, lang in pairs(EXT_TO_LANG) do
  if not LANG_TO_EXT[lang] then
    LANG_TO_EXT[lang] = ext
  end
end

return {
  index_source = index_source,
  EXT_TO_LANG = EXT_TO_LANG,
  LANG_TO_EXT = LANG_TO_EXT,
  FILENAME_TO_LANG = FILENAME_TO_LANG,
  TRUNCATED_SUFFIX = TRUNCATED_SUFFIX,
  PARSE_ERROR_NOTE = PARSE_ERROR_NOTE,
}
