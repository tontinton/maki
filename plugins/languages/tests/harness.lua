-- Runs index's per-language tests on this plugin's specs.

local helpers = require("tests.helpers")
local languages = require("languages")

helpers.use_specs(languages.entry)
