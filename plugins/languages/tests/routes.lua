local th = require("maki.test_helpers")
local indexer = require("indexer")
local languages = require("languages")
local case = th.case
local eq = th.eq

local SLOT = "languages.routes"
local ADD_ERR = "add failed"
-- The bottom layer answers files named lower.*, like one from the user's
-- init.lua would. The top layer drops U for paths under NO_U_DIR.
local LOWER_PREFIX = "lower."
local LOWER_SPEC = { parser = "lower" }
local NO_U_DIR = "no_u/"
-- Nothing here loads this grammar for real, so the stubbed add always runs.
local UNLOADED_EXT = "zig"

local routes = maki.api.declare_slot(SLOT, indexer.default_languages, { capability = { "fs_read" } })
maki.api.set_slot(SLOT, function(prev, file, U)
  if file.name:sub(1, #LOWER_PREFIX) == LOWER_PREFIX then
    return { LOWER_SPEC }
  end
  return prev(file, U)
end)
maki.api.set_slot(SLOT, languages.layer)
maki.api.set_slot(SLOT, function(prev, file, U)
  if file.path:sub(1, #NO_U_DIR) == NO_U_DIR then
    return prev(file)
  end
  return prev(file, U)
end)

-- The parsers that answer {path}, in order and comma separated, or the error.
local function answer(path)
  local specs, err = indexer.resolve(routes, path)
  if not specs then
    return err
  end
  local parsers = {}
  for i, spec in ipairs(specs) do
    parsers[i] = spec.parser
  end
  return table.concat(parsers, ",")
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

case("failed_add_loses_its_turn_unless_no_one_else_answered", function()
  local add = maki.treesitter.language.add
  maki.treesitter.language.add = function()
    return nil, ADD_ERR
  end
  local with_lower, alone = answer(LOWER_PREFIX .. UNLOADED_EXT), answer("a." .. UNLOADED_EXT)
  maki.treesitter.language.add = add
  eq(with_lower, LOWER_SPEC.parser)
  eq(alone, indexer.LANGUAGES_SLOT .. ": " .. ADD_ERR)
end)

case("dropped_u_keeps_the_lower_answer", function()
  eq(answer(NO_U_DIR .. LOWER_PREFIX .. "html"), LOWER_SPEC.parser)
end)

case("built_specs_are_frozen", function()
  local specs = assert(indexer.resolve(routes, "a.html"))
  assert(table.isfrozen(specs[1]), "html spec")
end)
