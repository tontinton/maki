local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local indexer = require("indexer")
local case = th.case
local eq = th.eq
local has = th.has

local SLOT = "index_spec.languages"
local SPEC_VERSION = indexer.SPEC_VERSION
local RUST_SOURCE = "pub fn answer() -> u32 {\n    42\n}\n"
local RUST_FN = "answer"
local LAYER_ERR = "grammar not installed"
local REJECTED = "not this file"
local WRONG_OUT = "wrong skeleton"
local BAD_QUERY = "((("
local THROWING_PATH = "/src/throws.rs"
local MISSING_PARSER = "no_such_grammar"
local FIRST_FALLBACK = "first fallback"
local SECOND_FALLBACK = "second fallback"
local SHELL_SOURCE = 'export EDITOR="vi" # default'
local SHELL_DOTFILES = {
  ".bash_aliases",
  ".bash_login",
  ".bash_logout",
  ".bash_profile",
  ".bashrc",
  ".profile",
  ".zlogin",
  ".zlogout",
  ".zprofile",
  ".zshenv",
  ".zshrc",
}
-- /etc/skel/.profile as Debian ships it.
local DEBIAN_PROFILE = [==[
# ~/.profile: executed by the command interpreter for login shells.
# This file is not read by bash(1), if ~/.bash_profile or ~/.bash_login
# exists.
# see /usr/share/doc/bash/examples/startup-files for examples.
# the files are located in the bash-doc package.

# the default umask is set in /etc/profile; for setting the umask
# for ssh logins, install and configure the libpam-umask package.
#umask 022

# if running bash
if [ -n "$BASH_VERSION" ]; then
    # include .bashrc if it exists
    if [ -f "$HOME/.bashrc" ]; then
	. "$HOME/.bashrc"
    fi
fi

# set PATH so it includes user's private bin if it exists
if [ -d "$HOME/bin" ] ; then
    PATH="$HOME/bin:$PATH"
fi

# set PATH so it includes user's private bin if it exists
if [ -d "$HOME/.local/bin" ] ; then
    PATH="$HOME/.local/bin:$PATH"
fi
]==]

local BUTANE_SOURCE = [==[
variant: fcos
version: 1.4.0
storage:
  files:
    - path: /etc/hostname
]==]

local IGNITION_SOURCE = [==[
{
  "ignition": { "version": "3.0.0" },
  "passwd": { "users": [] },
  "storage": {},
  "systemd": {}
}
]==]

local languages = maki.api.declare_slot(SLOT, indexer.default_languages, { capability = { "fs_read" } })

local function default_spec(ext)
  return indexer.default_languages({ path = "a." .. ext, ext = ext })[1]
end

local function extract_spec(parser, out)
  return {
    version = SPEC_VERSION,
    parser = parser,
    extract = function()
      return out
    end,
  }
end

local missing_grammar = extract_spec(MISSING_PARSER, "")
local v2_spec = { version = 2, parser = "rust" }
local rejecting = extract_spec("rust", WRONG_OUT)
rejecting.validate_root = function()
  return REJECTED
end
local throwing = extract_spec("rust", WRONG_OUT)
throwing.extract = function()
  error("extract boom")
end
local bad_query = { version = SPEC_VERSION, parser = "rust", import_separator = "::", query = BAD_QUERY }
local rust_builds, rust_built = 0, nil

local function rust_factory(U)
  rust_builds = rust_builds + 1
  rust_built = require("lang.rust")(U)
  rust_built.version, rust_built.parser = SPEC_VERSION, "rust"
  return rust_built
end

-- Every case answers for its own made up extension, so they all share one chain.
local ANSWERS = {
  rsx = function()
    return { rust_factory }
  end,
  jsonrs = function()
    return { default_spec("json"), default_spec("rs") }
  end,
  jsontoml = function()
    return { extract_spec("json", FIRST_FALLBACK), extract_spec("toml", SECOND_FALLBACK) }
  end,
  missingrs = function()
    return { missing_grammar, default_spec("rs") }
  end,
  missing = function()
    return { missing_grammar, v2_spec }
  end,
  errors = function()
    return { LAYER_ERR, v2_spec }
  end,
  v2rs = function()
    return { v2_spec, default_spec("rs") }
  end,
  rejectrs = function()
    return { rejecting, default_spec("rs") }
  end,
  badqueryrs = function()
    return { bad_query, default_spec("rs") }
  end,
  throwsrs = function()
    return { throwing, default_spec("rs") }
  end,
  numberrs = function()
    return { extract_spec("rust", 42), default_spec("rs") }
  end,
  errrs = function()
    return { LAYER_ERR, default_spec("rs") }
  end,
  v2 = function()
    return { v2_spec }
  end,
  unversioned = function()
    return { { parser = "rust" } }
  end,
  noquery = function()
    return { { version = SPEC_VERSION, parser = "rust", import_separator = "::" } }
  end,
  nilfactory = function()
    return { function() end }
  end,
  badattrs = function()
    local spec = extract_spec("rust", "")
    spec.shown_attrs = "derive"
    return { spec }
  end,
  single = function()
    return default_spec("rs")
  end,
  number = function()
    return 42
  end,
  failing = function()
    return nil, LAYER_ERR
  end,
}

maki.api.set_slot(SLOT, function(prev, file)
  local answer = ANSWERS[file.ext]
  if answer then
    return answer()
  end
  return prev(file)
end)

maki.api.set_slot(SLOT, function(prev, file)
  if file.path == THROWING_PATH then
    error("layer boom")
  end
  return prev(file)
end)

local function index_path(path, source)
  local specs, err = indexer.resolve(languages, path)
  if not specs then
    return nil, err
  end
  return indexer.index_specs(source, specs)
end

local function assert_indexes_rust(path)
  local out, err = index_path(path, RUST_SOURCE)
  assert(out, path .. ": " .. tostring(err))
  has(out, RUST_FN, path)
end

case("default_routes", function()
  for _, c in ipairs({
    { "a.js", "tsx" },
    { "a.jsx", "tsx" },
    { "a.tsx", "tsx" },
    { "a.ts", "typescript" },
  }) do
    local path, parser = c[1], c[2]
    local specs, err = indexer.resolve(languages, path)
    assert(specs, path .. ": " .. tostring(err))
    eq(#specs, 1, path)
    eq(specs[1].parser, parser, path)
  end
end)

case("shell_dotfiles_route_to_bash", function()
  for _, name in ipairs(SHELL_DOTFILES) do
    local specs, err = indexer.resolve(languages, "/a.b/" .. name)
    assert(specs, name .. ": " .. tostring(err))
    eq(#specs, 1, name)
    eq(specs[1].parser, "bash", name)
  end
end)

case("profile_without_entries_returns_a_note", function()
  eq((index_path("/a.b/.profile", DEBIAN_PROFILE)), indexer.NO_ENTRIES_NOTE .. "\n")
end)

case("unsupported_type_names_it", function()
  for _, c in ipairs({
    { "a.xyz", ".xyz" },
    { "app.profile", ".profile" },
    { "README", indexer.NO_EXTENSION },
    { "/a.b/README", indexer.NO_EXTENSION },
  }) do
    local path, shown = c[1], c[2]
    local specs, err = indexer.resolve(languages, path)
    eq(specs, nil, path)
    eq(err, indexer.UNSUPPORTED_FMT:format(shown), path)
  end
end)

case("butane_bu_files_index_as_yaml", function()
  eq(indexer.EXT_TO_LANG.bu, "yaml")
  local out, err = index_path("config.bu", BUTANE_SOURCE)
  assert(out, err)
  helpers.has(out, { "consts:", "variant", "version", "storage" })
end)

case("ignition_ign_files_index_as_json", function()
  eq(indexer.EXT_TO_LANG.ign, "json")
  local out, err = index_path("config.ign", IGNITION_SOURCE)
  assert(out, err)
  helpers.has(out, { "consts:", "ignition", "passwd", "storage", "systemd" })
end)

case("highlight_ext_by_extension_then_filename", function()
  eq(indexer.highlight_ext("/a.b/lib.rs"), "rs")
  eq(indexer.highlight_ext("/a.b/Makefile"), "Makefile")
  eq(indexer.highlight_ext("/a.b/README"), "README")
end)

-- The spans the highlighter cuts the source into. Plain text is one span.
local function highlight_spans(ext)
  local texts = {}
  for _, span in ipairs(maki.ui.highlight(SHELL_SOURCE, ext)[1]) do
    texts[#texts + 1] = span[1]
  end
  return table.concat(texts, "|")
end

case("shell_dotfiles_highlight_like_sh", function()
  local expected = highlight_spans("sh")
  for _, name in ipairs(SHELL_DOTFILES) do
    eq(highlight_spans(indexer.highlight_ext("/a.b/" .. name)), expected, name)
  end
end)

case("candidate_falls_back", function()
  for _, ext in ipairs({ "jsonrs", "missingrs", "v2rs", "rejectrs", "badqueryrs", "throwsrs", "numberrs", "errrs" }) do
    assert_indexes_rust("a." .. ext)
  end
  eq((index_path("a.jsontoml", RUST_SOURCE)), FIRST_FALLBACK)
end)

case("only_errors_are_reported_in_order", function()
  local out, err = index_path("a.errors", RUST_SOURCE)
  eq(out, nil)
  eq(err, indexer.LANGUAGES_SLOT .. ": " .. LAYER_ERR .. "\n" .. indexer.BAD_VERSION_FMT:format("2", SPEC_VERSION))
  out, err = index_path("a.missing", RUST_SOURCE)
  eq(out, nil)
  has(err, MISSING_PARSER .. ": ")
end)

case("nil_err_answer_becomes_error_entry", function()
  local specs = assert(indexer.resolve(languages, "a.failing"))
  eq(#specs, 1)
  eq(specs[1], LAYER_ERR)
  local out, err = index_path("a.failing", RUST_SOURCE)
  eq(out, nil)
  eq(err, indexer.LANGUAGES_SLOT .. ": " .. LAYER_ERR)
end)

case("bad_layer_answers_are_reported", function()
  for _, ext in ipairs({ "number", "single" }) do
    local specs, err = indexer.resolve(languages, "a." .. ext)
    eq(specs, nil, ext)
    eq(err, indexer.BAD_ANSWER_ERR, ext)
  end
end)

case("bad_specs_are_reported", function()
  for _, c in ipairs({
    { "v2", indexer.BAD_VERSION_FMT:format("2", SPEC_VERSION) },
    { "unversioned", indexer.BAD_VERSION_FMT:format("nil", SPEC_VERSION) },
    { "noquery", indexer.BAD_FIELD_FMT:format("rust", "query", "string") },
    { "badattrs", indexer.BAD_FIELD_FMT:format("rust", "shown_attrs", "table") },
    { "nilfactory", indexer.BAD_FACTORY_ERR },
  }) do
    local ext, expected = c[1], c[2]
    local out, err = index_path("a." .. ext, RUST_SOURCE)
    eq(out, nil, ext)
    eq(err, expected, ext)
  end
end)

case("query_compiles_once_per_text", function()
  local query = maki.treesitter.query
  local parse = query.parse
  local compiled = 0
  query.parse = function(...)
    compiled = compiled + 1
    return parse(...)
  end
  -- A text nothing else compiles, in a fresh spec table each time.
  local ok, err = pcall(function()
    for _ = 1, 2 do
      local spec = table.clone(default_spec("rs"))
      spec.query = spec.query .. "\n"
      has((indexer.index_specs(RUST_SOURCE, { spec })), RUST_FN)
    end
  end)
  query.parse = parse
  assert(ok, err)
  eq(compiled, 1)
end)

case("factory_spec_is_built_once_and_frozen", function()
  assert_indexes_rust("/src/lib.rsx")
  assert_indexes_rust("/src/main.rsx")
  eq(rust_builds, 1)
  eq(table.isfrozen(rust_built), true)
end)

case("default_list_is_fresh", function()
  local file = { path = "a.rs", ext = "rs" }
  local first, second = indexer.default_languages(file), indexer.default_languages(file)
  assert(first ~= second, "default answers share a list")
end)

case("shared_tables_are_frozen", function()
  local spec = indexer.resolve(languages, "a.rs")[1]
  for _, t in ipairs({ indexer.U, indexer.U.SECTION, spec, spec.shown_attrs }) do
    eq(table.isfrozen(t), true)
  end
end)

case("misbehaving_layer_keeps_builtins", function()
  assert_indexes_rust(THROWING_PATH)
end)
