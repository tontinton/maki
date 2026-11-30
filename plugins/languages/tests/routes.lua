local th = require("@maki/test_helpers")
local indexer = require("indexer")
local languages = require("languages")
local case = th.case
local eq = th.eq

local SLOT = "languages.routes"
-- The bottom layer answers files named lower.* and fails files named
-- failing.*, like one from the user's init.lua would.
local LOWER_PREFIX = "lower."
local LOWER_SPEC = { parser = "lower" }
local FAILING_PREFIX = "failing."
local LOWER_ERR = "lower layer failed"
local NO_GRAMMAR = "no_such_grammar"

-- A sample file for every route and the module it must reach, so a route
-- without a row, or a typo on either side, fails below.
local ROUTES = {
  ["a.gleam"] = "gleam",
  ["a.htm"] = "html",
  ["a.html"] = "html",
  ["a.rb"] = "ruby",
  ["a.rake"] = "ruby",
  ["a.gemspec"] = "ruby",
  ["a.swift"] = "swift",
  ["a.kt"] = "kotlin",
  ["a.kts"] = "kotlin",
  ["a.scala"] = "scala",
  ["a.sc"] = "scala",
  ["a.ex"] = "elixir",
  ["a.exs"] = "elixir",
  ["a.clj"] = "clojure",
  ["a.cljs"] = "clojure",
  ["a.cljc"] = "clojure",
  ["a.bb"] = "clojure",
  ["a.bzl"] = "bazel.bzl",
  ["a.v"] = "v",
  ["a.zig"] = "zig",
  ["a.nix"] = "nix",
  ["a.dart"] = "dart",
  ["a.sql"] = "sql",
  ["a.css"] = "css",
  ["a.hcl"] = "hcl",
  ["a.tf"] = "hcl",
  ["a.tfvars"] = "hcl",
  ["a.dockerfile"] = "containerfile",
  ["a.mk"] = "make",
  ["/a.b/MODULE.bazel"] = "bazel.module",
  ["/a.b/BUILD"] = "bazel.build",
  ["/a.b/BUILD.bazel"] = "bazel.build",
  ["/a.b/Containerfile"] = "containerfile",
  ["/a.b/Dockerfile"] = "containerfile",
  ["/a.b/GNUmakefile"] = "make",
  ["/a.b/Makefile"] = "make",
}

local routes = maki.api.declare_slot(SLOT, indexer.default_languages, { capability = { "fs_read" } })
maki.api.set_slot(SLOT, function(prev, file)
  if file.name:sub(1, #LOWER_PREFIX) == LOWER_PREFIX then
    return { LOWER_SPEC }
  end
  if file.name:sub(1, #FAILING_PREFIX) == FAILING_PREFIX then
    return nil, LOWER_ERR
  end
  return prev(file)
end)
maki.api.set_slot(SLOT, languages.layer)

-- What answers {path}, in order and comma separated: each spec's parser or
-- the error string, or else why nothing answers.
local function answer(path)
  local items, err = indexer.resolve(routes, path)
  if not items then
    return err
  end
  local labels = {}
  for i, item in ipairs(items) do
    if type(item) == "function" then
      item = item(indexer.U)
    end
    labels[i] = type(item) == "table" and item.parser or item
  end
  return table.concat(labels, ",")
end

case("layer_answers_its_languages_and_passes_the_rest", function()
  for _, c in ipairs({
    { "a.html", "html" },
    { "/a.b/Makefile", "make" },
    { "a.rs", "rust" },
    { "a.xyz", indexer.UNSUPPORTED_FMT:format(".xyz") },
  }) do
    eq(answer(c[1]), c[2], c[1])
  end
end)

case("lower_layer_specs_come_first", function()
  eq(answer(LOWER_PREFIX .. "html"), LOWER_SPEC.parser .. ",html")
end)

case("lower_layer_error_is_kept_as_an_entry", function()
  eq(answer(FAILING_PREFIX .. "html"), LOWER_ERR .. ",html")
end)

case("failed_add_is_an_error_entry", function()
  eq(type(languages.entry(NO_GRAMMAR)), "string")
end)

case("every_route_has_a_row_that_loads", function()
  local covered = {}
  for sample, module in pairs(ROUTES) do
    local file = indexer.file_of(sample)
    eq(languages.lang_of(file), (module:gsub("%.", "_")), sample)
    eq(type(require("languages." .. module)), "function", sample)
    covered[languages.FILENAME_TO_LANG[file.name] and file.name or file.ext] = true
  end
  for _, routed in ipairs({ languages.EXT_TO_LANG, languages.FILENAME_TO_LANG }) do
    for key in pairs(routed) do
      assert(covered[key], "no ROUTES row for " .. key)
    end
  end
end)
