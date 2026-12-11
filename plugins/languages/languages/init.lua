-- Index specs and Wasm grammars for the languages that are not compiled in.
-- Each grammar loads the first time index needs its language.

local SPEC_VERSION = 1
local GRAMMAR_FMT = "grammars/%s.wasm.zst"
local BAZEL_PARSER = "starlark"
local NO_U_WARN = "languages: a layer above index.languages dropped U, so the built-in languages sit out"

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

-- One table per language, because index compiles a query once per spec table.
local SPECS = {}
local warned_no_u = false

local function lang_of(file)
  return FILENAME_TO_LANG[file.name] or EXT_TO_LANG[file.ext]
end

-- The slot hands every layer the cached spec itself, so freezing it keeps
-- one pack from quietly changing what the others see.
local function freeze_deep(t)
  table.freeze(t)
  for _, value in pairs(t) do
    if type(value) == "table" and not table.isfrozen(value) then
      freeze_deep(value)
    end
  end
  return t
end

-- The layer only passes values of the routing tables above, and each of them
-- has a grammar and a module.
local function spec(lang, U)
  if SPECS[lang] then
    return SPECS[lang]
  end
  -- The three Bazel file kinds share one parser but each has its own spec.
  local bazel_kind = lang:match("^bazel_(.+)$")
  local parser = bazel_kind and BAZEL_PARSER or lang
  local ok, err = maki.treesitter.language.add(parser, {
    path = assert(maki.pack.path(GRAMMAR_FMT:format(parser))),
  })
  if not ok then
    return nil, err
  end
  local built = require(bazel_kind and ("languages.bazel." .. bazel_kind) or ("languages." .. lang))(U)
  built.version, built.parser = SPEC_VERSION, parser
  SPECS[lang] = freeze_deep(built)
  return built
end

-- Appends after the lower layers' specs, so a spec from the user's init.lua
-- that answers the same file comes first and wins when it parses cleanly.
-- A failed add only loses its turn, unless no one else answered.
local function layer(prev, file, U)
  local specs, err = prev(file, U)
  local lang = lang_of(file)
  if not lang or (specs == nil and err ~= nil) then
    return specs, err
  end
  if U == nil then
    if not warned_no_u then
      warned_no_u = true
      maki.log.warn(NO_U_WARN)
    end
    return specs
  end
  local found, add_err = spec(lang, U)
  if not found then
    if specs and #specs > 0 then
      return specs
    end
    return nil, add_err
  end
  -- A lower layer may hand back a list it keeps, so never append to it.
  local merged = table.clone(specs or {})
  table.insert(merged, found)
  return merged
end

return {
  layer = layer,
  spec = spec,
}
