-- Ctrl+R reverse-search over the input history, as a plugin.
-- The host only supplies `maki.ui.input_history()`; ranking, the query and
-- accepting are all here. Accepting is one `input_edit` replacing the whole
-- input, so it is a single undo step and Ctrl+Z brings the draft back.

local TextInput = require("maki.text_input")
local ListNav = require("maki.list_nav")
local ListPicker = require("maki.list_picker")

local M = {}

-- `fuzzy_list` ranks by score; the search walks newest first, so order by
-- the history position it reports, newest first.
function M.matches(query, history)
  local hits = maki.text.fuzzy_list(query, history, { highlights = true })
  table.sort(hits, function(a, b) return a.index > b.index end)
  return hits
end

function M.accept(snapshot, entry)
  return maki.ui.input_edit({
    start = 0, stop = #snapshot.text, text = entry,
    version = snapshot.version, session_id = snapshot.session_id,
  })
end

local function open()
  local history = maki.ui.input_history()
  if not history or #history == 0 then return end
  local snapshot = maki.ui.input()
  if not snapshot then return end

  local input = TextInput.new()
  local sel, hits = 1, M.matches("", history)
  local buf = maki.ui.buf()
  local win = maki.ui.open_win(buf, {
    title = " Reverse-search ", width = "70%", height = "50%",
    border = "rounded", focus = true,
    footer = { { "Enter", "accept" }, { "Ctrl+R", "older" }, { "Esc", "cancel" } },
  })

  local function render()
    local lines = {}
    local r = input:render("(reverse-search) ", 17, win.width - 4)
    for _, ln in ipairs(r.lines) do lines[#lines + 1] = ln end
    if #hits == 0 then
      lines[#lines + 1] = { { "  No match", "dim" } }
    else
      for i, hit in ipairs(hits) do
        local base = i == sel and "selected" or "item"
        local matched = i == sel and "match_selected" or "match"
        local spans = ListPicker.range_spans(hit.text, hit.highlights or {}, base, matched)
        local line = { { "  ", base } }
        for _, sp in ipairs(spans) do line[#line + 1] = sp end
        lines[#lines + 1] = line
      end
    end
    buf:set_lines(lines)
    win:set_cursor(math.min(sel + #r.lines, #lines))
  end

  local function refresh()
    hits = M.matches(input:value(), history)
    sel = 1
    render()
  end

  local function move(to)
    if #hits > 0 then sel = math.min(math.max(to, 1), #hits) end
    render()
  end

  render()
  while true do
    local ev = win:recv()
    if not ev or ev.type == "close" then return end
    if ev.type == "key" then
      if ev.key == "<Esc>" or ev.key == "<C-c>" then win:close(); return end
      if ev.key == "<CR>" then
        if hits[sel] then
          local entry = hits[sel].text
          win:close()
          M.accept(snapshot, entry)
        end
      elseif ev.key == "<C-r>" then
        if #hits > 0 then sel = sel % #hits + 1 end
        render()
      elseif not ListNav.handle_key(ev.key, sel, { count = #hits }, move) then
        if input:handle_key(ev.key) ~= TextInput.Result.IGNORED then refresh() end
      end
    elseif ev.type == "paste" then
      input:insert_text(ev.text); refresh()
    end
  end
end

maki.keymap.set({ "n", "i" }, "<C-r>", open, { desc = "Reverse-search input history" })
return M
