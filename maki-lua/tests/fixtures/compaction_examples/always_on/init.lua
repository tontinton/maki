local IDLE_MS = 4 * 60 * 1000
local IDLE_MIN_TOKENS = 100000
local KEEP_RECENT = 6
local timers, requested = {}, {}

maki.api.create_autocmd({ "TurnStart", "TurnEnd" }, {
  callback = function(ev)
    local sid = ev.data.session_id
    if timers[sid] then timers[sid]:stop() end
    if ev.event ~= "TurnEnd" or ev.data.context_size < IDLE_MIN_TOKENS then return end
    timers[sid] = maki.defer_fn(function()
      requested[sid] = maki.session.request_compact({ session = sid }) or nil
    end, IDLE_MS)
  end,
})

local function hidden(text)
  return { role = "user", display_text = "", content = { { type = "text", text = text } } }
end

local function starts_turn(msg)
  if msg.role ~= "user" or msg.display_text == "" then return false end
  for _, block in ipairs(msg.content) do
    if block.type == "tool_result" then return false end
  end
  return true
end

-- Cut at a user turn, so no tool call is split from its result.
local function split_recent(msgs)
  local cut = #msgs + 1
  for i = #msgs, math.max(1, #msgs - KEEP_RECENT + 1), -1 do
    if starts_turn(msgs[i]) then cut = i end
  end
  return table.move(msgs, 1, cut - 1, 1, {}), table.move(msgs, cut, #msgs, 1, {})
end

maki.api.set_slot("agent.compact", function(prev, req, ctx)
  local sid = ctx.session_id
  if ctx.task_id or req.reason ~= "requested" or not requested[sid] then return prev(req, ctx) end
  requested[sid] = nil
  local older, recent = split_recent(req:messages())
  req.input = older
  local res = prev(req, ctx)

  local dir = assert(maki.session.data_dir({ session = sid }))
  local profile = maki.fs.read(maki.fs.joinpath(dir, "profile.md")) or ""
  res.messages = {
    hidden("About the user:\n" .. profile),
    hidden("Earlier in this session:\n" .. res.summary),
  }
  table.move(recent, 1, #recent, #res.messages + 1, res.messages)
  return res
end)
