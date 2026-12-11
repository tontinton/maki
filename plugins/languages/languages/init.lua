-- Index specs and Wasm grammars for the languages that are not compiled in.
-- Each grammar loads the first time index needs its language.

local SPEC_VERSION = 1
local BAZEL_PARSER = "starlark"

local EXT_TO_LANG = {
  gleam = "gleam",
  htm = "html",
  html = "html",
  rb = "ruby",
  rake = "ruby",
  gemspec = "ruby",
  swift = "swift",
  kt = "kotlin",
  kts = "kotlin",
  scala = "scala",
  sc = "scala",
  ex = "elixir",
  exs = "elixir",
  clj = "clojure",
  cljs = "clojure",
  cljc = "clojure",
  bb = "clojure",
  bzl = "bazel_bzl",
  v = "v",
  zig = "zig",
  nix = "nix",
  dart = "dart",
  sql = "sql",
  css = "css",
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

local FACTORIES = {}

local function lang_of(file)
  return FILENAME_TO_LANG[file.name] or EXT_TO_LANG[file.ext]
end

-- The three Bazel file kinds share one parser but each has its own spec.
local function parser_and_module(lang)
  local bazel_kind = lang:match("^bazel_(.+)$")
  if bazel_kind then
    return BAZEL_PARSER, "languages.bazel." .. bazel_kind
  end
  return lang, "languages." .. lang
end

-- Index builds a spec once per factory, so each language keeps one.
local function factory(lang)
  if not FACTORIES[lang] then
    local parser, module = parser_and_module(lang)
    FACTORIES[lang] = function(U)
      local spec = require(module)(U)
      spec.version, spec.parser = SPEC_VERSION, parser
      return spec
    end
  end
  return FACTORIES[lang]
end

-- The factory for {lang} once its grammar is loaded, or why it could not be.
local function entry(lang)
  local ok, err = maki.treesitter.language.add((parser_and_module(lang)))
  if not ok then
    return err
  end
  return factory(lang)
end

-- Appends after the lower layers' entries, so a spec from the user's init.lua
-- for the same file goes first and wins when it indexes cleanly.
local function layer(prev, file)
  local specs, err = prev(file)
  specs = specs or { err }
  local lang = lang_of(file)
  if lang then
    table.insert(specs, entry(lang))
  end
  return specs
end

return {
  layer = layer,
  entry = entry,
  lang_of = lang_of,
  EXT_TO_LANG = EXT_TO_LANG,
  FILENAME_TO_LANG = FILENAME_TO_LANG,
}
