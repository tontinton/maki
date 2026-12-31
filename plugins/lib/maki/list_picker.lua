local ListPicker = {}
ListPicker.__index = ListPicker

local ELLIPSIS = "…"
local TICK_MS = 100
local GONE = "That entry is gone"
-- What a key without a handler makes `open` return.
local CHOICE = { type = "choice" }
local KEY = { type = "key" }
local DELETE = { type = "delete", confirm = "Ctrl+D again to delete" }

-- A caller's spelling of a key as the host emits it, or nil with a warning
-- when maki cannot name it: a key that would never match is worth a line in
-- the log rather than a picker that quietly ignores one of its bindings.
local function canonical(lhs)
  local canon, err = maki.keymap.normalize(lhs)
  if not canon then
    maki.log.warn(("list_picker: dropping key %s: %s"):format(tostring(lhs), err))
  end
  return canon
end

local function split_words(query)
  local words = {}
  for w in (query or ""):lower():gmatch("%S+") do
    words[#words + 1] = w
  end
  return words
end

-- Words may come in any order: "441 review" still hits "review gh pr 441".
local function matches(label, words)
  local hay = label:lower()
  for _, w in ipairs(words) do
    if not hay:find(w, 1, true) then
      return false
    end
  end
  return true
end

-- Word hits can overlap ("alpha" and "phab" in "alphabet"), which would nest
-- highlights, so the ranges are merged before styling.
local function match_ranges(label, words)
  local hay = label:lower()
  local ranges = {}
  for _, w in ipairs(words) do
    local s, e = hay:find(w, 1, true)
    if s then
      ranges[#ranges + 1] = { s, e }
    end
  end
  table.sort(ranges, function(a, b)
    return a[1] < b[1]
  end)
  local merged = {}
  for _, r in ipairs(ranges) do
    local last = merged[#merged]
    if last and r[1] <= last[2] + 1 then
      last[2] = math.max(last[2], r[2])
    else
      merged[#merged + 1] = r
    end
  end
  return merged
end

-- {ranges} are ascending, disjoint, 1-based inclusive byte ranges of {label},
-- the shape `maki.text.fuzzy` and the file ranking report matches in.
local function range_spans(label, ranges, base, match_style)
  if #ranges == 0 then
    return { { label, base } }
  end
  local spans, pos = {}, 1
  for _, r in ipairs(ranges) do
    if r[1] > pos then
      spans[#spans + 1] = { label:sub(pos, r[1] - 1), base }
    end
    spans[#spans + 1] = { label:sub(r[1], r[2]), match_style }
    pos = r[2] + 1
  end
  if pos <= #label then
    spans[#spans + 1] = { label:sub(pos), base }
  end
  return spans
end

local function highlight_spans(label, words, base, match_style)
  return range_spans(label, match_ranges(label, words), base, match_style)
end

local function cut(text, cols)
  if cols <= 0 then
    return ""
  end
  if maki.ui.display_width(text) <= cols then
    return text
  end
  return maki.ui.truncate_text(text, cols - 1).head .. ELLIPSIS
end

-- Cuts inside the part the limit falls in, so the ellipsis wears the style of
-- the text it replaced.
local function clamp_parts(parts, cols)
  local out, used = {}, 0
  for _, p in ipairs(parts) do
    local w = maki.ui.display_width(p[1])
    if used + w <= cols then
      out[#out + 1] = p
      used = used + w
    else
      local head = cut(p[1], cols - used)
      if #head > 0 then
        out[#out + 1] = { head, p[2] }
      end
      break
    end
  end
  return out
end

-- For a picker that draws its own window. `ListPicker.open` does not need it.
--
-- Draws the filter query and its blank spacer into {lines}, pins that height on
-- {win} and returns it, which is also the first scrollable line. Drawing and
-- pinning belong together: a query that wraps, or one pasted with a newline,
-- makes the header taller than a picker would guess, and a reserved_top guessed
-- elsewhere then mis-scrolls the list.
function ListPicker.render_header(win, lines, input, prefix, inner)
  for _, ln in ipairs(input:render(prefix, utf8.len(prefix) or #prefix, inner).lines) do
    lines[#lines + 1] = ln
  end
  lines[#lines + 1] = {}
  win:set_config({ reserved_top = #lines })
  return #lines
end

-- {items} as rows of `maki.ui.pick`, and the indices of the items under each
-- key. A row without a key is named after its place in the {nth} list, so a
-- press on an older list finds nothing and never a wrong row.
local function to_rows(items, nth, key_of, questions)
  local rows, places = {}, {}
  for i, item in ipairs(items) do
    local key = tostring(key_of and key_of(item) or ("#%d:%d"):format(nth, i))
    local same = places[key] or {}
    places[key] = same
    same[#same + 1] = i

    local row = type(item) == "table" and table.clone(item) or { label = item }
    row.key, row.nth, row.confirm = key, #same - 1, {}
    for lhs, ask in pairs(questions) do
      local question = ask(item)
      if question then
        row.confirm[#row.confirm + 1] = { lhs, question }
      end
    end
    rows[i] = row
  end
  return rows, places
end

-- Open a picker and block until the user decides. The filter, the cursor and
-- the questions are up to the UI, so your handlers only run once a key acts.
-- They run in the coroutine that called `open`, with all it may do.
--
-- {items} is a list of strings or of tables:
--   label
--   detail: a string at the right end, or a list of { text, style } parts when
--     it needs more than one color. Mark one part `elastic = true` and that is
--     the part a narrow row cuts, leaving the parts after it whole
--   section, section_detail: the header the row stands under, and the detail
--     of that header. The filter searches the section too
--   icon: like detail, in front of the label. A style "spinner:x" spins
--   depth: above 0 the row belongs to the last one above it with a smaller
--     depth, and a match keeps that one
--   locked: why the row cannot be picked, which Enter flashes
--
-- {opts}:
--   title, footer, cursor (initial index)
--   query: what the filter starts with
--   notice: a line for what is no row, like "Loading"
--   session: id of the session the picker belongs to, as in `maki.ui.open_win`
--   submit_keys: extra submit keys besides <CR>
--   action_keys: keys that close the picker and report themselves, like { "R" }
--     for a refresh binding. Use uppercase keys, lowercase ones keep feeding
--     the filter
--   live_keys: { [key] = function(item|nil, pick) -> items|nil }, keys that
--     keep the picker open. Called with the selected item, or nil when nothing
--     matches. Returned items replace the list. Instead of a function a key can
--     have a table:
--       run: function(item, pick, text) -> items|nil
--       confirm: a question to answer with the same key first, or a
--         function(item) -> string|nil that is asked as the rows are built
--       prompt: label of a field in which the user edits the label of the row.
--         {text} is what they made of it
--   key: function(item) -> string|nil, a row's identity. Rows sharing the
--     selected row's key are tinted, and the cursor follows its key when the
--     items change. Without it new items are all new rows
--   on_move: function(item, pick), the cursor rests on another row
--   tick: function(pick), called after {tick_ms} (100) in which no key acted
--
-- {pick} is the open picker:
--   pick:set({ items?, title?, footer?, notice?, cursor? }): what is absent
--     stays, and nothing is sent if nothing changed. {cursor} is an index into
--     the items, and counts only while the user has neither moved nor typed
--   pick:close(): `open` returns { type = "close" }
--   pick.query: the filter, as of the last key that acted
--
-- A key you bind overrides the built-in keys, except <Esc> and <C-c>, which
-- always close. Keys you pass go through `maki.keymap.normalize`, so
-- `"<Enter>"` and `"<CR>"` are the same binding. An invalid key is dropped
-- with a warning.
--
-- Returns { type = "choice"|"delete", index, item },
-- { type = "key", key, index?, item? } or { type = "close" }. Prefer {item},
-- since {index} points into {items} that may have been replaced.
function ListPicker.open(items, opts)
  opts = opts or {}
  local keys, bound, questions = {}, {}, {}
  -- The first one to bind a key has it.
  local function bind(lhs, after, spec)
    local key = canonical(lhs)
    if not key or bound[key] then
      return
    end
    bound[key] = spec
    local question = spec.confirm
    if type(question) == "function" then
      questions[key], question = question, nil
    end
    keys[#keys + 1] = { key = key, after = after, confirm = question, prompt = spec.prompt }
  end
  bind("<CR>", "pick", CHOICE)
  for _, lhs in ipairs(opts.submit_keys or {}) do
    bind(lhs, "pick", CHOICE)
  end
  for lhs, spec in pairs(opts.live_keys or {}) do
    bind(lhs, "stay", type(spec) == "function" and { run = spec } or spec)
  end
  for _, lhs in ipairs(opts.action_keys or {}) do
    bind(lhs, "close", KEY)
  end
  bind("<C-d>", "close", DELETE)

  local lists = 1
  local rows, places = to_rows(items, lists, opts.key, questions)
  local win = maki.ui.pick({
    title = opts.title,
    footer = opts.footer,
    notice = opts.notice,
    query = opts.query,
    session = opts.session,
    cursor = opts.cursor and rows[math.clamp(opts.cursor, 1, math.max(#rows, 1))],
    says_moves = opts.on_move ~= nil,
    keys = keys,
    rows = rows,
  })

  local pick = { query = opts.query or "" }
  function pick:set(change)
    if change.items then
      items, lists = change.items, lists + 1
      rows, places = to_rows(items, lists, opts.key, questions)
    end
    win:set_pick({
      title = change.title,
      footer = change.footer,
      notice = change.notice,
      rows = change.items and rows,
      cursor = change.cursor and rows[change.cursor],
    })
  end
  function pick:close()
    win:close()
  end

  local function index_of(row)
    local same = row and places[row.key]
    return same and same[row.nth + 1]
  end

  -- What `open` returns, or nil to go on.
  local function press(ev)
    pick.query = ev.query
    local spec, index = bound[ev.key], index_of(ev.row)
    if ev.row and not index then
      maki.ui.flash(GONE)
      return not spec.run and { type = "close" } or nil
    end
    local item = index and items[index]
    if not spec.run then
      return { type = spec.type, key = spec == KEY and ev.key or nil, index = index, item = item }
    end
    local swapped = spec.run(item, pick, ev.text)
    if swapped then
      pick:set({ items = swapped })
    end
    return nil
  end

  local function serve()
    while true do
      local ev = win:recv(opts.tick and (opts.tick_ms or TICK_MS))
      if not ev or ev.type == "close" then
        return { type = "close" }
      elseif ev.type == "timeout" then
        opts.tick(pick)
      elseif ev.type == "moved" then
        local index = index_of(ev.row)
        if index then
          opts.on_move(items[index], pick)
        end
      elseif ev.type == "pick" then
        local result = press(ev)
        if result then
          return result
        end
      end
    end
  end

  -- An error in a handler would leave a picker on screen that nobody serves.
  local ok, result = pcall(serve)
  win:close()
  if not ok then
    error(result, 0)
  end
  return result
end

ListPicker.split_words = split_words
ListPicker.matches = matches
ListPicker.highlight_spans = highlight_spans
ListPicker.range_spans = range_spans
ListPicker.clamp_parts = clamp_parts

return ListPicker
