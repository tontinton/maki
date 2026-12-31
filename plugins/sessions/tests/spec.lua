local th = require("@maki/test_helpers")

local case = th.case
local eq = th.eq

local CURRENT = "current-session"
local OPEN = "open-session"
local STORED = "stored-session"
local FRESH = "fresh-session"
local TIMEOUT = { type = "timeout" }
local ENTER = "<CR>"
local NEW = "<C-n>"
local RENAME = "<C-r>"
local DELETE = "<C-d>"

local callbacks = {}
local open_sessions

-- init.lua registers itself when it loads, so the stubs catch its handlers.
do
  local real_api, real_keymap = maki.api, maki.keymap
  maki.api = {
    create_autocmd = function(event, opts)
      callbacks[event] = opts.callback
    end,
    register_command = function(opts)
      if opts.name == "/sessions" then
        open_sessions = opts.handler
      end
    end,
  }
  maki.keymap = { set = function() end }
  require("init")
  maki.api, maki.keymap = real_api, real_keymap
end

-- Opens the picker over a fake host and runs {body} with it. `host.lists` are
-- the lists that opened, `host.calls` every request that acts, and
-- `host.scan()` lands the stored sessions, which wait for that.
local function with_sessions(args, body)
  local host = { lists = {}, calls = {}, flashes = {} }
  host.live = {
    { id = OPEN, title = OPEN, status = "idle", updated_at = 1, focused = false, resumable = false },
    { id = CURRENT, title = CURRENT, status = "idle", updated_at = 2, focused = true, resumable = false },
  }
  host.stored = {
    { id = STORED, title = STORED, updated_at = 3 },
    { id = CURRENT, title = "an older title", updated_at = 1 },
  }
  local function acts(name, answer)
    return function(arg)
      local target = type(arg) == "table" and (arg.id and arg.id .. "=" .. arg.title or "") or arg
      table.insert(host.calls, name .. " " .. target)
      if host.refusal then
        return nil, host.refusal
      end
      return answer
    end
  end
  local stubs = {
    session = {
      live = function()
        return host.live
      end,
      list = function()
        return host.stored
      end,
      focus = acts("focus", true),
      new = acts("new", FRESH),
      delete = acts("delete", true),
      set_title = acts("set_title", true),
    },
    async = {
      run = function(fn)
        host.scan = fn
      end,
    },
    ui = {
      pick = th.fake_pick(host.lists),
      flash = function(msg)
        table.insert(host.flashes, msg)
      end,
    },
  }
  local real = {}
  for name, stub in pairs(stubs) do
    real[name], maki[name] = maki[name], stub
  end
  local co = coroutine.create(open_sessions)
  function host.send(event)
    local ok, err = coroutine.resume(co, event)
    if not ok then
      error(err, 0)
    end
  end
  function host.is_over()
    return coroutine.status(co) == "dead"
  end
  local ok, err = pcall(function()
    host.send(args and { args = args })
    body(host, host.lists[1])
  end)
  for name, module in pairs(real) do
    maki[name] = module
  end
  if not ok then
    error(err, 0)
  end
end

local function labels(list)
  local out = {}
  for i, row in ipairs(list.opts.rows) do
    out[i] = row.label
  end
  return table.concat(out, ",")
end

-- The footer starts with a count for each status that some session has.
local function counts(list)
  local out = {}
  for _, entry in ipairs(list.opts.footer) do
    if entry[1] == "Enter" then
      break
    end
    out[#out + 1] = entry[1] .. " " .. entry[2]
  end
  return table.concat(out, ",")
end

case("live_sessions_show_first_and_the_stored_ones_join_on_a_tick", function()
  with_sessions(nil, function(host, list)
    eq(labels(list), CURRENT .. "," .. OPEN)
    th.has(list.opts.notice, "Loading")

    host.scan()
    host.send(TIMEOUT)
    eq(labels(list), table.concat({ CURRENT, STORED, OPEN }, ","), "one row for each, newest first")
    eq(list.opts.notice, "")
    eq(list.opts.cursor, nil, "the cursor stays with the user")
  end)
end)

case("a_status_shows_on_the_next_tick_and_moves_no_row", function()
  with_sessions(nil, function(host, list)
    host.scan()
    host.send(TIMEOUT)
    local before = labels(list)

    host.live[1].status, host.live[1].updated_at = "working", 9
    callbacks.SessionStatusChanged({ data = { session_id = OPEN, title = OPEN, status = "working", focused = false } })
    host.send(TIMEOUT)
    eq(labels(list), before)
    eq(list:row(OPEN).icon[1][2], "spinner:accent")
    eq(counts(list), "● 1 working")

    host.live[1].status = "needs_input"
    callbacks.SessionStatusChanged({ data = { session_id = OPEN, title = OPEN, status = "needs_input" } })
    host.send(TIMEOUT)
    eq(list:row(OPEN).icon[1][2], "warning")
    eq(counts(list), "◆ 1 needs input")
    eq(#host.flashes, 1)
    th.has(host.flashes[1], OPEN)
  end)
end)

-- The ages are all that changes by itself, and none of them within a minute.
case("an_open_list_is_drawn_again_once_a_minute", function()
  with_sessions(nil, function(host, list)
    host.scan()
    host.send(TIMEOUT)
    host.stored[1].title = "drawn again"
    for _ = 1, 599 do
      host.send(TIMEOUT)
    end
    th.has(labels(list), STORED)
    host.send(TIMEOUT)
    th.has(labels(list), "drawn again")
  end)
end)

case("without_any_session_the_list_says_how_to_start_one", function()
  with_sessions(nil, function(host, list)
    host.live, host.stored = {}, {}
    host.scan()
    host.send(TIMEOUT)
    eq(#list.opts.rows, 0)
    th.has(list.opts.notice, "Ctrl+N")
  end)
end)

for name, c in pairs({
  enter_opens_the_row = { key = ENTER, row = OPEN, call = "focus " .. OPEN },
  enter_on_the_current_session_just_closes = { key = ENTER, row = CURRENT },
  ctrl_n_starts_a_session = { key = NEW, call = "new " },
}) do
  case(name, function()
    with_sessions(nil, function(host, list)
      host.send(list:press(c.key, c.row))
      eq(host.calls[1], c.call)
      eq(list.closed, true)
      eq(host.is_over(), true)
    end)
  end)
end

case("a_session_that_does_not_open_says_why", function()
  with_sessions(nil, function(host, list)
    host.refusal = "gone"
    host.send(list:press(ENTER, OPEN))
    eq(host.flashes[1], "gone")
    eq(host.is_over(), true)
  end)
end)

-- The scan ran before the rename, so it brings the old title.
case("a_rename_survives_new_rows", function()
  with_sessions(nil, function(host, list)
    host.scan()
    host.send(TIMEOUT)
    host.send(list:press(RENAME, STORED, { text = "  new title " }))
    eq(host.calls[1], "set_title " .. STORED .. "=new title")
    eq(labels(list), table.concat({ CURRENT, "new title", OPEN }, ","))

    host.scan()
    host.stored[1].title = STORED
    host.send(TIMEOUT)
    eq(labels(list), table.concat({ CURRENT, "new title", OPEN }, ","))

    host.send(list:press(RENAME, OPEN, { text = "  " }))
    eq(#host.calls, 1, "a blank title renames nothing")
  end)
end)

-- The scan still has the session that was deleted while it ran.
case("a_deleted_session_stays_away", function()
  with_sessions(nil, function(host, list)
    host.scan()
    host.send(TIMEOUT)
    host.send(list:press(DELETE, STORED))
    eq(host.calls[1], "delete " .. STORED)
    eq(labels(list), CURRENT .. "," .. OPEN)

    host.scan()
    host.send(TIMEOUT)
    eq(labels(list), CURRENT .. "," .. OPEN)
    eq(list.closed, false)
  end)
end)

case("a_refused_delete_keeps_the_row", function()
  with_sessions(nil, function(host, list)
    host.refusal = "busy"
    host.send(list:press(DELETE, OPEN))
    eq(host.flashes[1], "busy")
    assert(list:row(OPEN))
  end)
end)

-- The list belongs to the session that goes, so it closes and comes back in the
-- one that took its place.
case("deleting_the_current_session_leaves_a_fresh_one", function()
  with_sessions(nil, function(host, list)
    host.send(list:press(DELETE, CURRENT))
    eq(list.closed, true)
    eq(table.concat(host.calls, ","), "new ,delete " .. CURRENT)
    eq(host.is_over(), true)
  end)
end)

case("the_current_session_stays_if_no_fresh_one_opens", function()
  with_sessions(nil, function(host, list)
    host.refusal = "full"
    host.send(list:press(DELETE, CURRENT))
    eq(host.flashes[1], "full")
    eq(#host.calls, 1, "nothing is deleted")
    eq(host.is_over(), true)
  end)
end)

for name, c in pairs({
  a_blank_session_gives_way_to_the_latest_stored_one = { args = "latest", cursor = STORED },
  a_resumable_session_stays_selected = { args = "latest", resumable = true },
  ctrl_p_stays_on_a_blank_session = {},
}) do
  case(name, function()
    with_sessions(c.args, function(host, list)
      host.live[2].resumable = c.resumable or false
      eq(list.opts.cursor, nil)
      host.scan()
      host.send(TIMEOUT)
      eq(list.opts.cursor and list.opts.cursor.label, c.cursor)
    end)
  end)
end

th.report()
