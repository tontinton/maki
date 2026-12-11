local IDLE_MS = 4 * 60 * 1000
local IDLE_MIN_TOKENS = 100000
local KEEP_RECENT = 6
local LOG_DAYS = 3
local DAY = 24 * 60 * 60
local idle, background = {}, {}

maki.api.create_autocmd({ "TurnStart", "TurnEnd" }, {
  callback = function(ev)
    local sid = ev.data.session_id
    if idle[sid] then idle[sid]:stop() end
    if ev.event ~= "TurnEnd" or ev.data.context_size < IDLE_MIN_TOKENS then return end
    idle[sid] = maki.defer_fn(function()
      background[sid] = maki.session.request_compact({ session = sid }) or nil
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

local function read(dir, name)
  return maki.fs.read(maki.fs.joinpath(dir, name)) or ""
end

-- profile.md and notes.md are kept by the agent with the write tools.
-- The plugin owns the log: one file per day.
maki.api.set_slot("agent.compact", function(prev, req, ctx)
  local sid = ctx.session_id
  if ctx.task_id or req.reason ~= "requested" or not background[sid] then return prev(req, ctx) end
  background[sid] = nil
  local dir = assert(maki.session.data_dir({ session = sid }))
  local older, recent = split_recent(req:messages())
  req.input = older
  local res = prev(req, ctx)

  maki.fs.mkdir(maki.fs.joinpath(dir, "log"), { parents = true })
  local today = os.date("!%Y-%m-%d")
  maki.fs.append(maki.fs.joinpath(dir, "log", today .. ".md"),
    "## " .. os.date("!%H:%M") .. "\n" .. res.summary .. "\n\n")
  local log = {}
  for k = LOG_DAYS - 1, 0, -1 do
    table.insert(log, read(dir, "log/" .. os.date("!%Y-%m-%d", os.time() - k * DAY) .. ".md"))
  end

  res.messages = {
    hidden("About the user:\n" .. read(dir, "profile.md")),
    hidden("Log:\n" .. table.concat(log)),
    hidden("Notes on work in progress:\n" .. read(dir, "notes.md")),
  }
  table.move(recent, 1, #recent, #res.messages + 1, res.messages)
  return res
end)
