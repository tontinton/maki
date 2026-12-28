local synthetic_search = require("synthetic_search")
local th = require("maki.test_helpers")

local case, eq, has = th.case, th.eq, th.has

case("request_body_sends_the_query", function()
  local body = maki.json.decode(synthetic_search.request_body("rust async"))
  eq(body.query, "rust async")
end)

case("error_text_prefers_the_servers_message", function()
  eq(synthetic_search.error_text('{"error":"bad key"}'), "bad key")
  eq(synthetic_search.error_text('{"error":{"message":"slow down"}}'), "slow down")
  eq(synthetic_search.error_text('{"message":"quota spent"}'), "quota spent")
  has(synthetic_search.error_text("<html>gateway</html>"), "<html>gateway</html>")
end)

case("format_results_maps_synthetic_fields", function()
  local body = maki.json.encode({
    results = {
      {
        url = "https://curl.se/docs/projdocs.html",
        title = "curl - Project Documentation",
        text = "curl docs",
        published = "2025-11-05T00:00:00.000Z",
      },
      { url = "https://anon.example", text = "no title" },
      { title = "no url" },
    },
  })
  eq(
    synthetic_search.format_results(body),
    table.concat({
      "1. curl - Project Documentation (2025-11-05)",
      "   https://curl.se/docs/projdocs.html",
      "   curl docs",
      "2. https://anon.example",
      "   https://anon.example",
      "   no title",
    }, "\n")
  )
end)

case("format_results_empty_is_no_results", function()
  eq(synthetic_search.format_results('{"results":[]}'), synthetic_search.NO_RESULTS_MSG)
end)

case("format_results_bad_payload_is_error", function()
  local text, err = synthetic_search.format_results("<html>gateway</html>")
  eq(text, nil)
  has(err, "invalid JSON")
  local no_results, no_err = synthetic_search.format_results('{"error":"rate limited"}')
  eq(no_results, nil)
  has(no_err, "rate limited")
end)

th.report()
