local RS = require("init")
local th = require("maki.test_helpers")
local case, eq = th.case, th.eq

local H = { "fix the bug", "show me the diff", "add the tests" }
local function texts(hits) local out = {} for _, h in ipairs(hits) do out[#out + 1] = h.text end return out end

case("empty_query_lists_newest_first", function()
  eq(texts(RS.matches("", H)), { "add the tests", "show me the diff", "fix the bug" })
end)
case("query_narrows_newest_first", function()
  eq(texts(RS.matches("the", H)), { "add the tests", "show me the diff", "fix the bug" })
end)
case("query_is_case_insensitive_substring", function()
  eq(texts(RS.matches("THE DIFF", H)), { "show me the diff" })
end)
case("no_match_is_empty", function() eq(RS.matches("zzz", H), {}) end)
