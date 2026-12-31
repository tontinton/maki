local th = require("@maki/test_helpers")

local case = th.case
local eq = th.eq

local CURRENT = "current-session"
local STORED = "stored-session"
local CLOSE = { type = "close" }
local TIMEOUT = { type = "timeout" }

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

local function key(name)
  return { type = "key", key = name }
end

-- Every wait is a yield, so a test holds several pickers open at once and
-- answers each wait by hand: an event for `recv`, a reply for a held request.
local function step(co, ...)
  local ok, err = coroutine.resume(co, ...)
  if not ok then
    error(err, 0)
  end
end

local function start(fn)
  local co = coroutine.create(fn)
  step(co)
  return co
end

local function parked_win()
  local win = { width = 80, height = 20, closed = false, set_config = function() end, set_cursor = function() end }
  function win:recv()
    if self.closed then
      return nil
    end
    return coroutine.yield()
  end
  function win:close()
    self.closed = true
  end
  return win
end

-- Runs {body} against a fake host. A request named in `host.held` waits for the
-- test, every other one is answered at once. `host.calls` counts them all.
local function with_host(body)
  local host = { wins = {}, calls = {} }
  local function request(name, answer)
    return function()
      host.calls[name] = (host.calls[name] or 0) + 1
      if host.held == name then
        host.held = nil
        coroutine.yield()
      end
      return answer()
    end
  end
  local function done()
    return true
  end
  local stubs = {
    session = {
      live = request("live", function()
        return { { id = CURRENT, title = CURRENT, status = "idle", updated_at = 2, focused = true } }
      end),
      list = request("list", function()
        return { { id = STORED, title = STORED, updated_at = 1 } }
      end),
      focus = request("focus", done),
      new = request("new", done),
      delete = request("delete", done),
      set_title = request("set_title", done),
    },
    async = {
      run = function(fn)
        fn()
      end,
    },
    ui = {
      buf = function()
        return { set_lines = function() end }
      end,
      open_win = function()
        host.wins[#host.wins + 1] = parked_win()
        return host.wins[#host.wins]
      end,
      display_width = function(s)
        return utf8.len(s) or #s
      end,
      flash = function(msg)
        error("unexpected flash: " .. msg)
      end,
    },
  }
  local real = {}
  for name, stub in pairs(stubs) do
    real[name], maki[name] = maki[name], stub
  end
  local ok, err = pcall(body, host)
  for name, module in pairs(real) do
    maki[name] = module
  end
  if not ok then
    error(err, 0)
  end
end

-- Esc closes the picker of {co}, which only works while it is the one that is up.
local function dismiss(co, win)
  eq(win.closed, false)
  step(co, key("<Esc>"))
  eq(win.closed, true)
  eq(coroutine.status(co), "dead")
end

case("a_second_open_takes_the_picker_over", function()
  with_host(function(host)
    local older, newer = start(open_sessions), start(open_sessions)
    eq(#host.wins, 2)
    eq(host.wins[1].closed, true)

    step(older, CLOSE)
    eq(coroutine.status(older), "dead")

    local asked = host.calls.live
    callbacks.SessionStatusChanged({ data = { session_id = STORED, title = STORED, status = "working" } })
    step(newer, TIMEOUT)
    eq(host.calls.live, asked + 1, "events still reach the newer one")
    dismiss(newer, host.wins[2])
  end)
end)

-- The older picker is one key away from acting, and that key comes in after it
-- was replaced.
for request, keys in pairs({
  delete = { "<Down>", "<C-d>", "<C-d>" },
  set_title = { "<C-r>", "<CR>" },
}) do
  case("a_key_on_its_way_to_a_replaced_picker_asks_for_no_" .. request, function()
    with_host(function(host)
      local older = start(open_sessions)
      for i = 1, #keys - 1 do
        step(older, key(keys[i]))
      end
      local newer = start(open_sessions)
      step(older, key(keys[#keys]))
      eq(coroutine.status(older), "dead")
      eq(host.calls[request], nil)
      dismiss(newer, host.wins[2])
    end)
  end)
end

-- {held} is the request the older picker waits for when it is replaced, and
-- {keys} is how it gets there. No keys means it is still opening.
for held, keys in pairs({
  live = {},
  focus = { "<Down>", "<CR>" },
  new = { "<C-n>" },
  delete = { "<Down>", "<C-d>", "<C-d>" },
  set_title = { "<C-r>", "<CR>" },
}) do
  case("a_picker_replaced_while_it_waits_for_" .. held .. "_leaves_the_newer_one_alone", function()
    with_host(function(host)
      host.held = #keys == 0 and held or nil
      local older = start(open_sessions)
      for i, name in ipairs(keys) do
        host.held = i == #keys and held or nil
        step(older, key(name))
      end
      eq(host.calls[held] ~= nil, true, "the older one is waiting")

      local newer = start(open_sessions)
      eq(host.wins[1].closed, true)
      step(older)
      eq(coroutine.status(older), "dead")
      dismiss(newer, host.wins[2])
    end)
  end)
end

-- Deleting the current session closes the picker and opens it again. A picker
-- opened in between is newer, so that one stays.
for name, replaced in pairs({ comes_back = false, stays_away_from_a_newer_picker = true }) do
  case("after_deleting_the_current_session_the_picker_" .. name, function()
    with_host(function(host)
      local older = start(open_sessions)
      step(older, key("<C-d>"))
      host.held = "new"
      step(older, key("<C-d>"))
      eq(host.wins[1].closed, true)

      local newer = replaced and start(open_sessions) or older
      step(older)
      eq(host.calls.delete, 1)
      eq(#host.wins, 2)
      eq(coroutine.status(older), replaced and "dead" or "suspended")
      dismiss(newer, host.wins[2])
    end)
  end)
end

th.report()
