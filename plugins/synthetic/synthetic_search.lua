local M = {}

local NO_RESULTS_MSG = "No search results found"
local NOT_AN_OBJECT_MSG = "not a JSON object"
local BODY_PREVIEW_BYTES = 200
local DECODE_OPTS = { luanil = { object = true, array = true } }

M.ENDPOINT = "https://api.synthetic.new/v2/search"
M.NO_RESULTS_MSG = NO_RESULTS_MSG

function M.request_body(query)
  return maki.json.encode({ query = query })
end

-- An error string from either the documented envelope or a plain message.
-- Otherwise a body preview, so a proxy or HTML error still says something.
function M.error_text(body)
  local parsed = maki.json.decode(body, DECODE_OPTS)
  if type(parsed) == "table" then
    local err = parsed.error or parsed.message
    if type(err) == "table" then
      err = err.message or err.error
    end
    if type(err) == "string" and err ~= "" then
      return err
    end
  end
  return body:sub(1, BODY_PREVIEW_BYTES)
end

-- Search response body -> model-facing text. Entries without a URL are skipped,
-- matching the other search backends. Synthetic calls the snippet `text`.
function M.format_results(body)
  local parsed, decode_err = maki.json.decode(body, DECODE_OPTS)
  if type(parsed) ~= "table" then
    return nil,
      "Synthetic returned invalid JSON: "
        .. (decode_err or NOT_AN_OBJECT_MSG)
        .. " (body: "
        .. body:sub(1, BODY_PREVIEW_BYTES)
        .. ")"
  end
  local results = parsed.results
  if type(results) ~= "table" then
    return nil, "Synthetic returned no results array: " .. M.error_text(body)
  end

  local lines, n = {}, 0
  for _, item in ipairs(results) do
    if type(item) == "table" and type(item.url) == "string" and item.url ~= "" then
      n = n + 1
      local title = type(item.title) == "string" and item.title ~= "" and item.title or item.url
      if type(item.published) == "string" then
        local date = item.published:match("^[^T]+")
        if date and date ~= "" then
          title = title .. " (" .. date .. ")"
        end
      end
      local snippet = type(item.text) == "string" and item.text or ""
      lines[n] = string.format("%d. %s\n   %s\n   %s", n, title, item.url, snippet)
    end
  end
  if n == 0 then
    return NO_RESULTS_MSG
  end
  return table.concat(lines, "\n")
end

return M
