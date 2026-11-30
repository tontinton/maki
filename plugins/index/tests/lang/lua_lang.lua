local th = require("@maki/test_helpers")
local helpers = require("tests.helpers")
local case = th.case
local idx = helpers.idx
local has = helpers.has

case("lua_all_sections", function()
  local src = [==[
local json = require("cjson")
local x, y = require("foo"), require("bar")
require("init")

local MAX_SIZE = 100
local min_val = 10

function process(data, opts)
  return data
end

function M.helper(x)
end

function M:method(self, val)
end
]==]
  local out = idx(src, "lua_lang")
  has(out, {
    "imports:",
    "cjson",
    "foo",
    "bar",
    "init",
    "consts:",
    "MAX_SIZE = 100",
    "fns:",
    "process(data, opts)",
    "M.helper(x)",
    "M:method(self, val)",
  })
end)

case("lua_required_constant_is_an_import_unless_indexed", function()
  local src = [==[
local LPEG = require("lpeg")
local NOT_FOUND = require("constants").NOT_FOUND
local LOADER = require(loader_name)
]==]
  local out = idx(src, "lua_lang")
  has(
    out,
    { "imports: [1]", "lpeg", 'NOT_FOUND = require("constants").NOT_FOUND [2]', "LOADER = require(loader_name) [3]" }
  )
  helpers.lacks(out, { "LPEG" })
end)
