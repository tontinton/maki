-- The /sessions picker: one flat list of every session in this directory,
-- live or stored. Live ones get a colored icon, and row order is frozen
-- while the picker is open so rows never jump around under the cursor
-- while background agents keep working.

local TextInput = require("@maki/text_input")
local ListPicker = require("@maki/list_picker")
local ListNav = require("@maki/list_nav")

local FILTER_PREFIX = "❯ "
local RENAME_PREFIX = "Rename: "
local CONFIRM_HINT = "  Ctrl+D again to delete"
local RENAME_USAGE = "Usage: /rename <title>"
local EMPTY_HINT = "  No sessions yet. Press Ctrl+N to start one."
local NO_MATCHES_HINT = "  No matches"
local LOADING_HINT = "  Loading sessions…"
local CURRENT_LABEL = "current"
-- The argument maki passes for a bare `maki -r`.
local ON_LATEST = "latest"
local TICK_MS = 100
local AGE_TICKS = 10
-- Placeholder only: the host swaps "spinner:*"-styled spans for the live
-- animated frame, so working rows spin without this plugin redrawing.
local WORKING_ICON = "· "
local AGE_UNITS = {
  { 31536000, "y" },
  { 2592000, "mo" },
  { 604800, "w" },
  { 86400, "d" },
  { 3600, "h" },
  { 60, "m" },
}
local FILTER_KEYS = {
  { "Enter", "open" },
  { "Ctrl+N", "new" },
  { "Ctrl+R", "rename" },
  { "Ctrl+D", "delete" },
}
local RENAME_KEYS = {
  { "Enter", "save" },
  { "Esc", "cancel" },
}

-- The newest open wins: it closes the picker before it and puts its own board
-- here. So whoever waited for the host checks that the board is still its own
-- before it goes on.
local board = nil

local function icon_of(s)
  if s.status == "needs_input" then
    return "◆ ", "warning"
  end
  if s.status == "working" then
    return WORKING_ICON, "accent", true
  end
  if s.focused then
    return "● ", "accent"
  end
  if s.live then
    return "○ ", "accent"
  end
  return "  ", "dim"
end

-- Current session first, then most recently opened.
local function by_recency(a, b)
  if a.focused ~= b.focused then
    return a.focused
  end
  return (a.updated_at or 0) > (b.updated_at or 0)
end

-- Rows keep their rank for the picker's lifetime; new ones enter above
-- existing ones so nothing already on screen moves. Within one batch
-- (notably the first full refresh) recency decides.
local function assign_ranks(fresh)
  table.sort(fresh, by_recency)
  local base = board.min_rank - #fresh
  for i, s in ipairs(fresh) do
    board.rank[s.id] = base + i
  end
  board.min_rank = base
end

local function update_footer()
  if board.rename then
    board.win:set_config({ footer = RENAME_KEYS })
    return
  end
  local footer = {}
  if board.counts.needs_input > 0 then
    footer[#footer + 1] = { "◆ " .. board.counts.needs_input, "needs input" }
  end
  if board.counts.working > 0 then
    footer[#footer + 1] = { "● " .. board.counts.working, "working" }
  end
  for _, f in ipairs(FILTER_KEYS) do
    footer[#footer + 1] = f
  end
  board.win:set_config({ footer = footer })
end

local function filter_words()
  return ListPicker.split_words(board.input:value())
end

local function sel_index()
  for i, s in ipairs(board.items) do
    if s.id == board.sel_id then
      return i
    end
  end
  return nil
end

local function find_stored(id)
  for i, st in ipairs(board.stored or {}) do
    if st.id == id then
      return i
    end
  end
  return nil
end

local function apply_filter()
  local prev_pos = sel_index() or 1
  local words = filter_words()
  board.items = {}
  for _, s in ipairs(board.all) do
    if ListPicker.matches(s.title, words) then
      board.items[#board.items + 1] = s
    end
  end
  local idx = sel_index() or math.min(prev_pos, math.max(#board.items, 1))
  board.sel_id = board.items[idx] and board.items[idx].id or nil
end

-- Selection restarts from the top on every query change, so clearing the
-- filter never leaves the list scrolled to wherever a match happened to sit.
local function filter_changed()
  board.sel_id = nil
  board.confirm = nil
  apply_filter()
end

local function age(updated_at)
  local secs = math.max(os.time() - (updated_at or 0), 0)
  for _, u in ipairs(AGE_UNITS) do
    if secs >= u[1] then
      return math.floor(secs / u[1]) .. u[2] .. " ago"
    end
  end
  return "just now"
end

local function dispw(s)
  return utf8.len(s) or #s
end

local function render()
  local lines = {}
  local inner = board.width - 4
  local input = board.rename and board.rename.input or board.input
  local prefix = board.rename and RENAME_PREFIX or FILTER_PREFIX
  board.reserved = ListPicker.render_header(board.win, lines, input, prefix, inner)
  local cursor_line = board.reserved
  local words = filter_words()
  for _, s in ipairs(board.items) do
    local selected = s.id == board.sel_id
    local icon, icon_style, spinning = icon_of(s)
    local base = selected and "selected" or "item"
    local right = s.focused and CURRENT_LABEL or age(s.updated_at)
    local right_style = selected and "selected" or (s.focused and "accent" or "dim")
    if selected then
      icon_style = "selected"
    end
    -- Prefix after selection so a working row keeps animating host-side
    -- on the selection background.
    if spinning then
      icon_style = "spinner:" .. icon_style
    end
    local line = { { "  ", base }, { icon, icon_style } }
    for _, sp in ipairs(ListPicker.highlight_spans(s.title, words, base, selected and "match_selected" or "match")) do
      line[#line + 1] = sp
    end
    local used = 2 + dispw(icon) + dispw(s.title)
    if board.confirm == s.id then
      line[#line + 1] = { CONFIRM_HINT, selected and "match_selected" or "error" }
      used = used + dispw(CONFIRM_HINT)
    end
    local pad = math.max(inner - used - dispw(right), 1)
    line[#line + 1] = { string.rep(" ", pad), base }
    line[#line + 1] = { right, right_style }
    lines[#lines + 1] = line
    if selected then
      cursor_line = #lines
    end
  end
  if board.loading then
    lines[#lines + 1] = { { LOADING_HINT, "dim" } }
  elseif #board.items == 0 then
    lines[#lines + 1] = { { #board.all == 0 and EMPTY_HINT or NO_MATCHES_HINT, "dim" } }
  end
  board.buf:set_lines(lines)
  board.win:set_cursor(cursor_line)
end

-- Rebuilds the list from live runtimes and the stored snapshot, then
-- renders. Live runtimes win over their stored copies; stored-only sessions
-- are idle. Until the background scan lands (`board.stored`) only live
-- sessions are shown. `live()` suspends this coroutine, and the picker may
-- close or another refresh may finish meanwhile, so bail out unless this
-- board is still current.
local function refresh()
  local this_board = board
  local live, live_err = maki.session.live()
  if board ~= this_board then
    return
  end
  if live_err then
    maki.ui.flash(live_err)
    render()
    return
  end
  local seen, all = {}, {}
  for _, s in ipairs(live) do
    seen[s.id] = true
    s.live = true
    all[#all + 1] = s
  end
  for _, s in ipairs(board.stored or {}) do
    if not seen[s.id] then
      s.status = "idle"
      s.focused = false
      all[#all + 1] = s
    end
  end
  board.counts = { needs_input = 0, working = 0 }
  for _, s in ipairs(all) do
    if board.counts[s.status] then
      board.counts[s.status] = board.counts[s.status] + 1
    end
  end
  if board.loading then
    table.sort(all, by_recency)
  else
    local fresh = {}
    for _, s in ipairs(all) do
      if not board.rank[s.id] then
        fresh[#fresh + 1] = s
      end
    end
    if #fresh > 0 then
      assign_ranks(fresh)
    end
    table.sort(all, function(a, b)
      if a.focused ~= b.focused then
        return a.focused
      end
      return board.rank[a.id] < board.rank[b.id]
    end)
  end
  board.all = all
  apply_filter()
  update_footer()
  render()
end

-- Takes the board because the caller may have waited for the host, and `board`
-- can be a newer picker by then.
local function close(closing)
  closing.win:close()
  if board == closing then
    board = nil
  end
end

local function selected()
  local idx = sel_index()
  return idx and board.items[idx] or nil
end

local function set_sel(i)
  board.sel_id = board.items[i] and board.items[i].id or nil
  board.confirm = nil
  render()
end

-- For `maki -r`: Enter on its blank session resumes nothing, so start on the
-- latest stored one, unless the user already moved.
local function skip_blank()
  local current = selected()
  if not current or not current.focused or current.resumable then
    return
  end
  for i, s in ipairs(board.items) do
    if not s.focused and find_stored(s.id) then
      set_sel(i)
      return
    end
  end
end

local function page_size()
  return math.max(board.height - board.reserved - 1, 1)
end

local function open_selected()
  local s = selected()
  if not s then
    return
  end
  local this_board = board
  if not s.focused then
    local _, err = maki.session.focus(s.id)
    if err then
      maki.ui.flash(err)
      return
    end
  end
  close(this_board)
end

local function open_blank()
  local this_board = board
  local _, err = maki.session.new({ focus = true })
  if err then
    maki.ui.flash(err)
    return
  end
  close(this_board)
end

-- The picker window belongs to the focused session's App, so deleting the
-- current session destroys the live picker no matter the call order. Close
-- it deliberately, drop into a fresh session to step around the host's
-- refusal to delete the focused one, delete the old one, and let open()
-- relaunch the picker with the same filter.
local function delete_current(s)
  board.reopen_filter = board.input:value()
  close(board)
  local _, err = maki.session.new({ focus = true })
  if err then
    maki.ui.flash(err)
    return
  end
  local _, del_err = maki.session.delete(s.id)
  if del_err then
    maki.ui.flash(del_err)
  end
end

local function delete_selected()
  local s = selected()
  if not s then
    return
  end
  if board.confirm ~= s.id then
    board.confirm = s.id
    render()
    return
  end
  board.confirm = nil
  if s.focused then
    delete_current(s)
    return
  end
  local this_board = board
  local _, err = maki.session.delete(s.id)
  if err then
    maki.ui.flash(err)
    return
  end
  if board ~= this_board then
    return
  end
  board.deleted[s.id] = true
  local si = find_stored(s.id)
  if si then
    table.remove(board.stored, si)
  end
  refresh()
end

local function start_rename()
  local s = selected()
  if not s then
    return
  end
  local input = TextInput.new()
  input:insert_text(s.title)
  board.rename = { id = s.id, input = input }
  board.confirm = nil
  update_footer()
  render()
end

local function stop_rename()
  board.rename = nil
  update_footer()
  render()
end

local function commit_rename()
  local title = board.rename.input:value():match("^%s*(.-)%s*$")
  local id = board.rename.id
  stop_rename()
  if title == "" then
    return
  end
  local this_board = board
  local _, err = maki.session.set_title({ id = id, title = title })
  if err then
    maki.ui.flash(err)
  end
  if board ~= this_board then
    return
  end
  if not err then
    local si = find_stored(id)
    if si then
      board.stored[si].title = title
    end
  end
  refresh()
end

local function handle_rename_key(key)
  if key == "<Esc>" then
    stop_rename()
  elseif key == "<CR>" then
    commit_rename()
  elseif not ListNav.KEYS[key] then
    if board.rename.input:handle_key(key) ~= TextInput.Result.IGNORED then
      render()
    end
  end
end

local function handle_key(key)
  if key == "<C-c>" then
    close(board)
  elseif board.rename then
    handle_rename_key(key)
  elseif key == "<Esc>" then
    if board.confirm then
      board.confirm = nil
      render()
    elseif not board.input:is_empty() then
      board.input:clear()
      filter_changed()
      render()
    else
      close(board)
    end
  elseif key == "<CR>" then
    open_selected()
  elseif key == "<C-n>" then
    open_blank()
  elseif key == "<C-r>" then
    start_rename()
  elseif key == "<C-d>" then
    delete_selected()
  elseif not ListNav.handle_key(key, sel_index() or 1, { count = #board.items, page = page_size() }, set_sel) then
    local r = board.input:handle_key(key)
    if r ~= TextInput.Result.IGNORED then
      if r == TextInput.Result.CHANGED then
        filter_changed()
      else
        board.confirm = nil
      end
      render()
    end
  end
end

-- Returns the filter to relaunch with after a delete of the current session.
local function open_picker(filter, on_latest)
  if board then
    close(board)
  end
  local buf = maki.ui.buf()
  local win = maki.ui.open_win(buf, {
    title = " Sessions ",
    width = "70%",
    height = "70%",
    border = "rounded",
    focus = true,
    footer = FILTER_KEYS,
  })
  board = {
    win = win,
    buf = buf,
    width = win.width,
    height = win.height,
    reserved = 0,
    input = TextInput.new(),
    all = {},
    items = {},
    rank = {},
    deleted = {},
    min_rank = 0,
    counts = { needs_input = 0, working = 0 },
    sel_id = nil,
    frame = 0,
    loading = true,
  }
  local this_board = board
  if filter then
    board.input:insert_text(filter)
  end
  -- Two-phase load: live sessions are cheap, so they show up and take keys
  -- right away; the stored scan can be slow, so a background task merges it
  -- in once it lands.
  refresh()
  maki.async.run(function()
    local stored, err = maki.session.list()
    if board ~= this_board then
      return
    end
    if err then
      maki.ui.flash(err)
      stored = {}
    end
    -- A delete may have landed while the scan was in flight; never let the
    -- stale snapshot resurrect that session as a ghost row.
    local kept = {}
    for _, st in ipairs(stored) do
      if not board.deleted[st.id] then
        kept[#kept + 1] = st
      end
    end
    board.stored = kept
    board.loading = false
    refresh()
    if on_latest and board == this_board then
      skip_blank()
    end
  end)
  while board == this_board do
    local ev = board.win:recv(TICK_MS)
    -- A key can still be on its way to a picker that was just replaced.
    if board ~= this_board then
      break
    end
    if not ev or ev.type == "close" then
      board = nil
    elseif ev.type == "timeout" then
      board.frame = board.frame + 1
      if board.dirty then
        board.dirty = false
        refresh()
      elseif board.frame % AGE_TICKS == 0 then
        render()
      end
    elseif ev.type == "key" then
      handle_key(ev.key)
    elseif ev.type == "paste" then
      local input = board.rename and board.rename.input or board.input
      input:insert_text(ev.text)
      if not board.rename then
        filter_changed()
      else
        board.confirm = nil
      end
      render()
    elseif ev.type == "resize" then
      board.width = ev.width
      board.height = ev.height
      render()
    end
  end
  return this_board.reopen_filter
end

-- Deleting the current session destroys this window, so relaunch with the
-- staged filter instead of making the user reopen the picker by hand, unless a
-- newer picker is up by then.
local function open(opts)
  local filter = nil
  -- Only on the first round. After a delete, the next Ctrl+D must not land on
  -- a session the user never picked.
  local on_latest = opts and opts.args == ON_LATEST
  repeat
    filter, on_latest = open_picker(filter, on_latest), false
  until filter == nil or board
end

-- A background agent flipping state deserves a heads-up even with the picker
-- closed, so the flash names the session and where to find it. Autocmds run
-- synchronously while refresh needs an async roundtrip, so the dirty flag
-- defers it to the next tick of the recv loop.
local last_status = {}
maki.api.create_autocmd("SessionStatusChanged", {
  callback = function(ev)
    local d = ev.data or {}
    local prev = last_status[d.session_id]
    last_status[d.session_id] = d.status
    if not d.focused then
      if d.status == "needs_input" then
        maki.ui.flash("◆ " .. d.title .. " needs input · /sessions")
      elseif d.status == "idle" and prev == "working" then
        maki.ui.flash("✓ " .. d.title .. " finished · /sessions")
      end
    end
    if board then
      board.dirty = true
    end
  end,
})

maki.api.register_command({
  name = "/sessions",
  description = "Browse and switch sessions",
  handler = open,
})

maki.keymap.set({ "n", "i" }, "<C-p>", open, { desc = "Browse sessions" })

maki.api.register_command({
  name = "/rename",
  description = "Rename the current session",
  nargs = "+",
  handler = function(opts)
    local title = opts.args:match("^%s*(.-)%s*$")
    if title == "" then
      maki.ui.flash(RENAME_USAGE)
      return
    end
    local id, err = maki.session.current()
    if err then
      maki.ui.flash(err)
      return
    end
    local _, set_err = maki.session.set_title({ id = id, title = title })
    maki.ui.flash(set_err or ('Renamed to "' .. title .. '"'))
  end,
})
