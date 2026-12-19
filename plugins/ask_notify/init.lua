-- Sends "AskPending" to ntfy or a webhook, so you hear when a session waits
-- for an answer and no attached client can give it. Sends nothing until
-- `ntfy_url` or `webhook_url` is set under `plugins.ask_notify`.

local REQUEST_TIMEOUT_SECS = 15
local NTFY_TITLE = "maki needs input"
local NTFY_TAGS = "bell"
local JSON = "application/json"

local opts = maki.api.register_options({
  ntfy_url = {
    default = "",
    type = "string",
    desc = "ntfy topic URL to notify when a session waits on a permission prompt or question that no attached client can answer, like `https://ntfy.sh/my-secret-topic`. Anyone who knows the topic can read it, so pick a name that is hard to guess. A server on your LAN also needs its host in `net.allowed_private_hosts`. Nothing is sent until this or `webhook_url` is set.",
  },
  webhook_url = {
    default = "",
    type = "string",
    desc = "URL to POST JSON to in the same case. The body is the data of the [`AskPending`](/docs/lua-api/#maki-api-create_autocmd) event: `session_id`, `id`, `kind`, and `tool` and `title` when known.",
  },
})

local function describe(data)
  local what = data.kind
  if data.tool then
    what = data.kind .. " for " .. data.tool
  end
  return what .. " in " .. (data.title or data.session_id)
end

-- The URL is a secret (an ntfy topic, a webhook token), so logs name only
-- `kind`. No retries, so one ask never sends two notifications.
local function post(kind, url, body, headers)
  maki.async.spawn(function()
    local res = maki.net.request(url, {
      method = "POST",
      body = body,
      headers = headers,
      timeout = REQUEST_TIMEOUT_SECS,
      retry = 0,
    })
    if not res then
      maki.log.warn("ask_notify: " .. kind .. " request failed")
    elseif res.status >= 400 then
      maki.log.warn("ask_notify: " .. kind .. " answered " .. res.status)
    end
  end)
end

if opts.ntfy_url ~= "" or opts.webhook_url ~= "" then
  maki.api.create_autocmd("AskPending", {
    callback = function(ev)
      if opts.ntfy_url ~= "" then
        post("ntfy", opts.ntfy_url, describe(ev.data), { Title = NTFY_TITLE, Tags = NTFY_TAGS })
      end
      if opts.webhook_url ~= "" then
        post("webhook", opts.webhook_url, maki.json.encode(ev.data), { ["Content-Type"] = JSON })
      end
    end,
  })
end
