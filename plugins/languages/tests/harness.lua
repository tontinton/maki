-- Runs index's per-language tests on this plugin's specs.

local helpers = require("tests.helpers")
local indexer = require("indexer")
local languages = require("languages")

helpers.use_specs(function(lang)
  return languages.spec(lang, indexer.U)
end)
