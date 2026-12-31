-- The /sessions picker: one flat list of every session in this directory,
-- live or stored. Live ones get a colored icon, and row order is frozen
-- while the picker is open so rows never jump around under the cursor
-- while background agents keep working.

local ListPicker = require("@maki/list_picker")

local TITLE = " Sessions "
local RENAME_PREFIX = "Rename: "
local CONFIRM_HINT = "Ctrl+D again to delete"
local RENAME_USAGE = "Usage: /rename <title>"
local EMPTY_HINT = "No sessions yet. Press Ctrl+N to start one."
local LOADING_HINT = "Loading sessions…"
local CURRENT_LABEL = "current"
-- The argument maki passes for a bare `maki -r`.
local ON_LATEST = "latest"
-- Placeholder only: the UI swaps "spinner:*"-styled spans for the live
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
-- In ticks of the list, so a minute. No age has a smaller unit, and a long list takes a
-- while to draw.
local AGES_EVERY = 600
local FOOTER_KEYS = {
  { "Enter", "open" },
  { "Ctrl+N", "new" },
  { "Ctrl+R", "rename" },
  { "Ctrl+D", "delete" },
}

-- Counts what made an open list out of date. Autocmds cannot wait for the
-- host, so a list compares this with what it last saw on its next tick.
local changes = 0

local function icon_of(s)
  if s.status == "needs_input" then
    return "◆ ", "warning"
  end
  if s.status == "working" then
    return WORKING_ICON, "spinner:accent"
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

local function age(updated_at)
  local secs = math.max(os.time() - (updated_at or 0), 0)
  for _, u in ipairs(AGE_UNITS) do
    if secs >= u[1] then
      return math.floor(secs / u[1]) .. u[2] .. " ago"
    end
  end
  return "just now"
end

local function footer_of(counts)
  local footer = {}
  if counts.needs_input > 0 then
    footer[#footer + 1] = { "◆ " .. counts.needs_input, "needs input" }
  end
  if counts.working > 0 then
    footer[#footer + 1] = { "● " .. counts.working, "working" }
  end
  return table.move(FOOTER_KEYS, 1, #FOOTER_KEYS, #footer + 1, footer)
end

-- For `maki -r`: Enter on its blank session resumes nothing, so the list
-- starts on the latest one that has something to resume.
local function latest(all)
  local current = all[1]
  if not current or not current.focused or current.resumable then
    return nil
  end
  for i, s in ipairs(all) do
    if not s.focused and (not s.live or s.resumable) then
      return i
    end
  end
  return nil
end

-- Returns the current session if the user deletes it, which only works once the
-- list is closed.
local function open_list(on_latest)
  -- {stored} is nil until the scan lands. Until then only live sessions show.
  local live, stored = {}, nil
  local rank, top = {}, 0
  local deleted, renamed = {}, {}
  local seen, doomed
  local ticks = 0

  -- Live sessions are cheap, so they show up and take keys right away. The
  -- scan can be slow, so the next tick merges it in once it lands.
  maki.async.run(function()
    local listed, err = maki.session.list()
    if err then
      maki.ui.flash(err)
    end
    stored = listed or {}
    changes = changes + 1
  end)

  local function fetch()
    seen = changes
    local listed, err = maki.session.live()
    if err then
      maki.ui.flash(err)
      return
    end
    for _, s in ipairs(listed) do
      s.live = true
    end
    live = listed
  end

  -- Live runtimes win over their stored copies, and stored-only sessions are
  -- idle. The scan can be older than a delete or a rename made here.
  --
  -- Rows keep their rank for the picker's lifetime. New ones enter above
  -- existing ones, so nothing already on screen moves. Within one batch
  -- (notably the scan) recency decides.
  local function sorted()
    local all, is_live = {}, {}
    for _, s in ipairs(live) do
      is_live[s.id] = true
      all[#all + 1] = s
    end
    for _, s in ipairs(stored or {}) do
      if not is_live[s.id] and not deleted[s.id] then
        s.status, s.focused, s.title = "idle", false, renamed[s.id] or s.title
        all[#all + 1] = s
      end
    end
    table.sort(all, by_recency)
    if not stored then
      return all
    end
    for i = #all, 1, -1 do
      local id = all[i].id
      if not rank[id] then
        top = top - 1
        rank[id] = top
      end
    end
    table.sort(all, function(a, b)
      if a.focused ~= b.focused then
        return a.focused
      end
      return rank[a.id] < rank[b.id]
    end)
    return all
  end

  local function view()
    ticks = 0
    local all = sorted()
    local counts = { needs_input = 0, working = 0 }
    for _, s in ipairs(all) do
      if counts[s.status] then
        counts[s.status] = counts[s.status] + 1
      end
      s.label = s.title
      s.icon = { { icon_of(s) } }
      s.detail = s.focused and { { CURRENT_LABEL, "accent" } } or age(s.updated_at)
    end
    local cursor = nil
    if stored and on_latest then
      cursor, on_latest = latest(all), false
    end
    return {
      items = all,
      footer = footer_of(counts),
      notice = not stored and LOADING_HINT or (#all == 0 and EMPTY_HINT or ""),
      cursor = cursor,
    }
  end

  local function refresh(pick)
    fetch()
    pick:set(view())
  end

  local function rename(s, pick, text)
    local title = text:match("^%s*(.-)%s*$")
    if title == "" then
      return
    end
    local _, err = maki.session.set_title({ id = s.id, title = title })
    if err then
      maki.ui.flash(err)
    else
      renamed[s.id] = title
    end
    refresh(pick)
  end

  local function delete(s, pick)
    if s.focused then
      doomed = s
      pick:close()
      return
    end
    local _, err = maki.session.delete(s.id)
    if err then
      maki.ui.flash(err)
      return
    end
    deleted[s.id] = true
    refresh(pick)
  end

  fetch()
  local first = view()
  local picked = ListPicker.open(first.items, {
    title = TITLE,
    footer = first.footer,
    notice = first.notice,
    cursor = first.cursor,
    key = function(s)
      return s.id
    end,
    action_keys = { "<C-n>" },
    live_keys = {
      ["<C-r>"] = { prompt = RENAME_PREFIX, run = rename },
      ["<C-d>"] = { confirm = CONFIRM_HINT, run = delete },
    },
    tick = function(pick)
      ticks = ticks + 1
      if seen ~= changes then
        refresh(pick)
      elseif ticks >= AGES_EVERY then
        pick:set(view())
      end
    end,
  })

  local err = nil
  if picked.type == "key" then
    local _, new_err = maki.session.new({ focus = true })
    err = new_err
  elseif picked.type == "choice" and not picked.item.focused then
    local _, focus_err = maki.session.focus(picked.item.id)
    err = focus_err
  end
  if err then
    maki.ui.flash(err)
  end
  return doomed
end

-- The host refuses to delete the session on screen, so a fresh one takes its
-- place first.
local function replace(s)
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

local function open(opts)
  local doomed = open_list(opts ~= nil and opts.args == ON_LATEST)
  if doomed then
    replace(doomed)
  end
end

-- A background agent flipping state deserves a heads-up even with the picker
-- closed, so the flash names the session and where to find it.
local last_status = {}
maki.api.create_autocmd("SessionStatusChanged", {
  callback = function(ev)
    changes = changes + 1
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
