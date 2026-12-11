local th = require("maki.test_helpers")
local indexer = require("indexer")
local case = th.case
local eq = th.eq
local has = th.has

local SLOT = "index_spec.languages"
local SPEC_VERSION = indexer.SPEC_VERSION
local RUST_SOURCE = "pub fn answer() -> u32 {\n    42\n}\n"
local RUST_FN = "answer"
local LAYER_ERR = "grammar not installed"
local THROWING_PATH = "/src/throws.rs"
local NO_U_PATH = "/src/no_u.rs"
local MISSING_PARSER = "no_such_grammar"
local FIRST_FALLBACK = "first fallback"
local SECOND_FALLBACK = "second fallback"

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
local seen_u

-- Every case answers for its own made up extension, so they all share one chain.
local ANSWERS = {
  rsx = function(U)
    local spec = require("lang.rust")(U)
    spec.version, spec.parser = SPEC_VERSION, "rust"
    return { spec }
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
  v2rs = function()
    return { v2_spec, default_spec("rs") }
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

maki.api.set_slot(SLOT, function(prev, file, U)
  seen_u = U
  local answer = ANSWERS[file.ext]
  if answer then
    return answer(U)
  end
  return prev(file, U)
end)

maki.api.set_slot(SLOT, function(prev, file, U)
  if file.path == THROWING_PATH then
    error("layer boom")
  end
  if file.path == NO_U_PATH then
    return prev(file)
  end
  return prev(file, U)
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
    { "x/Makefile", "make" },
    { "/a.b/Makefile", "make" },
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

case("unsupported_type_names_it", function()
  for _, c in ipairs({
    { "a.xyz", ".xyz" },
    { "README", indexer.NO_EXTENSION },
    { "/a.b/README", indexer.NO_EXTENSION },
  }) do
    local path, shown = c[1], c[2]
    local specs, err = indexer.resolve(languages, path)
    eq(specs, nil, path)
    eq(err, indexer.UNSUPPORTED_FMT:format(shown), path)
  end
end)

case("highlight_ext_by_extension_then_filename", function()
  eq(indexer.highlight_ext("/a.b/lib.rs"), "rs")
  eq(indexer.EXT_TO_LANG[indexer.highlight_ext("/a.b/Makefile")], "make")
  eq(indexer.highlight_ext("/a.b/README"), "")
end)

case("layer_adds_an_extension", function()
  assert_indexes_rust("/src/lib.rsx")
end)

case("fallback_takes_first_clean_parse", function()
  for _, ext in ipairs({ "jsonrs", "missingrs", "v2rs" }) do
    assert_indexes_rust("a." .. ext)
  end
  eq((index_path("a.jsontoml", RUST_SOURCE)), FIRST_FALLBACK)
end)

case("no_spec_parses_reports_the_first_error", function()
  local out, err = index_path("a.missing", RUST_SOURCE)
  eq(out, nil)
  has(err, MISSING_PARSER)
end)

case("bad_layer_answers_are_reported", function()
  for _, c in ipairs({
    { "number", indexer.BAD_ANSWER_ERR },
    { "single", indexer.BAD_ANSWER_ERR },
    { "failing", indexer.LANGUAGES_SLOT .. ": " .. LAYER_ERR },
  }) do
    local ext, expected = c[1], c[2]
    local specs, err = indexer.resolve(languages, "a." .. ext)
    eq(specs, nil, ext)
    eq(err, expected, ext)
  end
end)

case("bad_specs_are_reported", function()
  for _, c in ipairs({
    { "v2", indexer.BAD_VERSION_FMT:format("2", SPEC_VERSION) },
    { "unversioned", indexer.BAD_VERSION_FMT:format("nil", SPEC_VERSION) },
    { "noquery", indexer.BAD_FIELD_FMT:format("rust", "query", "string") },
    { "badattrs", indexer.BAD_FIELD_FMT:format("rust", "shown_attrs", "table") },
  }) do
    local ext, expected = c[1], c[2]
    local out, err = index_path("a." .. ext, RUST_SOURCE)
    eq(out, nil, ext)
    eq(err, expected, ext)
  end
end)

case("shared_tables_are_frozen", function()
  local spec = indexer.resolve(languages, "a.rs")[1]
  for _, t in ipairs({ seen_u, seen_u.SECTION, spec, spec.shown_attrs }) do
    eq(table.isfrozen(t), true)
  end
end)

case("misbehaving_layer_keeps_builtins", function()
  assert_indexes_rust(NO_U_PATH)
  assert_indexes_rust(THROWING_PATH)
end)
