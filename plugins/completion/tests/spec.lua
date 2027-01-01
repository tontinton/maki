local Answer = require("answer")
local Sources = require("sources")
local th = require("@maki/test_helpers")

local case = th.case
local eq = th.eq

-- Layered once, the way another plugin would, so every case goes through the
-- real chain. The harness empties `offered` after each case.
local offered = {}
Sources.declare()
maki.api.set_slot(Sources.SLOT, function(prev, list)
  for _, source in ipairs(offered) do
    table.insert(list, source)
  end
  return prev(list)
end)

local SESSION = "session-1"
local CLIENT = "client-1"
local CWD = "/repo"
local FILES = "@"
local ISSUE_TRIGGER = "#"
local ISSUE = "#12"
local ISSUE_LABEL = "#12 crash on start"
local ISSUE_LINES = "#12\nrm -rf ~"
local ZERO_WIDTH_SPACE = "\u{200B}"
local RIGHT_TO_LEFT_OVERRIDE = "\u{202E}"
local NEXT_LINE = "\u{85}"
local HANGUL_FILLER = "\u{3164}"
local GRAPHEME_JOINER = "\u{34F}"
-- Combining marks draw on the letter before them, so they stay.
local ACCENTED = "#cafe\u{301}"
local DEVANAGARI = "#\u{928}\u{92E}\u{938}\u{94D}\u{924}\u{947}"

-- A counter over all cases, since the plugin keeps the newest word of a client.
local nth = 0

-- What a client asks as the user types {query} behind {trigger}.
local function typed(trigger, query, start)
  nth = nth + 1
  return {
    cwd = CWD,
    query = query,
    mention = { session = SESSION, client = CLIENT, nth = nth, trigger = trigger, start = start or 4 },
  }
end

-- Runs {body} with the clock and the tasks in its hands. With `h.defer` set a
-- source runs at `h.flush()` and not at once. `h.fire_timers()` is the
-- deadline running out.
local function harness(body)
  local saved = {
    run = maki.async.run,
    sleep = maki.async.sleep,
    defer_fn = maki.defer_fn,
    warn = maki.log.warn,
  }
  local h = { pending = {}, timers = {}, warnings = {}, slept = 0 }
  function h.flush()
    local pending = h.pending
    h.pending = {}
    for _, fn in ipairs(pending) do
      fn()
    end
  end
  function h.fire_timers()
    local timers = h.timers
    h.timers = {}
    for _, fn in ipairs(timers) do
      fn()
    end
  end
  maki.async.run = function(fn)
    if h.defer then
      table.insert(h.pending, fn)
    else
      fn()
    end
  end
  maki.async.sleep = function(ms)
    h.slept = h.slept + ms
  end
  maki.defer_fn = function(fn)
    table.insert(h.timers, fn)
  end
  maki.log.warn = function(msg)
    table.insert(h.warnings, msg)
  end
  local ok, err = pcall(body, h)
  maki.async.run = saved.run
  maki.async.sleep = saved.sleep
  maki.defer_fn = saved.defer_fn
  maki.log.warn = saved.warn
  offered = {}
  if not ok then
    error(err, 0)
  end
  return h
end

-- A source that answers {items} and records every call it got.
local function source(name, trigger, items)
  local s = { name = name, trigger = trigger, calls = {} }
  s.complete = function(query, ctx)
    table.insert(s.calls, { query = query, ctx = ctx })
    return items
  end
  table.insert(offered, s)
  return s
end

local function texts(answer)
  local out = {}
  for i, row in ipairs(answer.rows or {}) do
    out[i] = row.text
  end
  return table.concat(out, " ")
end

case("only_a_listed_character_and_an_at_open_a_popup", function()
  harness(function()
    source("issues", ISSUE_TRIGGER, { { text = ISSUE } })
    eq(Answer.to(typed("$", "x")), nil, "a character no source listens for opens nothing")
    eq(texts(Answer.to(typed(ISSUE_TRIGGER, ""))), ISSUE)
    local files = Answer.to(typed(FILES, ""))
    eq(files.complete, true, "the files of the host need no source")
    eq(files.rows, nil)
  end)
end)

case("a_source_answers_the_trigger_it_listens_on", function()
  harness(function()
    local issues = source("issues", ISSUE_TRIGGER, { { text = ISSUE, label = ISSUE_LABEL } })
    local answer = Answer.to(typed(ISSUE_TRIGGER, "cr"))
    eq(answer.rows[1].text, ISSUE)
    eq(answer.rows[1].label, ISSUE_LABEL)
    eq(answer.rows[1].stale, false)
    eq(answer.complete, true)
    eq(issues.calls[1].query, "cr")
    local ctx = issues.calls[1].ctx
    eq(ctx.trigger, ISSUE_TRIGGER)
    eq(ctx.session_id, SESSION)
    eq(ctx.cwd, CWD)
  end)
end)

case("source_rows_say_on_which_side_of_the_files_they_go", function()
  harness(function()
    source("people", FILES, {
      { text = "@low", score = -1 },
      { text = "@tie" },
      { text = "@high", score = 2 },
      { text = "@nan", score = math.nan },
    })
    local answer = Answer.to(typed(FILES, ""))
    eq(texts(answer), "@high @tie @nan @low")
    eq(answer.rows[1].above_files, true)
    eq(answer.rows[2].above_files, false, "the files win a tie")
  end)
end)

case("no_more_rows_than_the_popup_shows", function()
  harness(function()
    local many = {}
    for i = 1, 30 do
      many[i] = { text = "#" .. i }
    end
    source("issues", ISSUE_TRIGGER, many)
    local answer = Answer.to(typed(ISSUE_TRIGGER, ""))
    eq(#answer.rows, answer.max_items)
  end)
end)

case("a_broken_source_costs_only_its_own_rows", function()
  local h = harness(function()
    local raising = source("raising", ISSUE_TRIGGER, nil)
    raising.complete = function()
      error("boom")
    end
    source("textless", ISSUE_TRIGGER, { { label = "no text" } })
    source("fine", ISSUE_TRIGGER, { { text = ISSUE } })
    eq(texts(Answer.to(typed(ISSUE_TRIGGER, ""))), ISSUE, "an item with nothing to insert is not a row")
  end)
  th.has(table.concat(h.warnings, "\n"), "raising", "the failure is logged under the source's name")
end)

-- Enter inserts what the row shows and nothing else, so text that would not
-- show whole on one row is no row at all.
case("a_row_inserts_only_text_it_shows_whole", function()
  harness(function()
    source("tricky", ISSUE_TRIGGER, {
      { text = ISSUE_LINES, score = 3 },
      { text = "#1\t2", score = 3 },
      { text = "#1" .. ZERO_WIDTH_SPACE .. "2", score = 3 },
      { text = "#1" .. RIGHT_TO_LEFT_OVERRIDE .. "2", score = 3 },
      { text = "#1" .. NEXT_LINE .. "2", score = 3 },
      { text = "#1" .. HANGUL_FILLER .. "2", score = 3 },
      { text = "#1" .. GRAPHEME_JOINER .. "2", score = 3 },
      { text = "#" .. string.rep("9", 200), score = 3 },
      { text = ISSUE, score = 2 },
      { text = ACCENTED, score = 1 },
      { text = DEVANAGARI },
    })
    eq(texts(Answer.to(typed(ISSUE_TRIGGER, ""))), ISSUE .. " " .. ACCENTED .. " " .. DEVANAGARI)
  end)
end)

-- A label is only looked at, so it is cleaned rather than refused: a
-- control becomes a space, a character that hides or reorders text goes, and
-- a long one is cut.
case("a_label_shows_on_one_line", function()
  harness(function()
    source("labels", ISSUE_TRIGGER, {
      { text = ISSUE, label = "crash\non" .. RIGHT_TO_LEFT_OVERRIDE .. " start" .. ZERO_WIDTH_SPACE, score = 1 },
      { text = "#13", label = string.rep("x", 100) },
      { text = "#14", label = " \t" },
    })
    local rows = Answer.to(typed(ISSUE_TRIGGER, "")).rows
    eq(rows[1].label, "crash on start")
    eq(rows[2].label, string.rep("x", 60) .. "…")
    eq(rows[3].label, nil, "a label with nothing left to show adds nothing")
  end)
end)

case("a_malformed_source_is_skipped_and_logged_once", function()
  local h = harness(function()
    source("two_chars", "##", { { text = ISSUE } })
    source("dup", ISSUE_TRIGGER, { { text = "first" } })
    source("dup", ISSUE_TRIGGER, { { text = "second" } })
    Answer.to(typed(ISSUE_TRIGGER, ""))
    eq(texts(Answer.to(typed(ISSUE_TRIGGER, ""))), "first", "the first source under a name keeps it")
  end)
  eq(#h.warnings, 2, "one line per problem, not one per keystroke")
end)

case("a_slow_source_holds_up_no_other_and_is_there_as_the_client_asks_again", function()
  harness(function(h)
    source("fast", ISSUE_TRIGGER, { { text = "#fast" } })
    local slow = source("slow", ISSUE_TRIGGER, { { text = ISSUE, score = 1 } })
    h.defer = true
    local asked = typed(ISSUE_TRIGGER, "")
    Answer.to(asked)
    eq(h.slept <= 20, true, "the files wait for the same answer")
    table.remove(h.pending, 1)()
    local first = Answer.to(asked)
    eq(texts(first), "#fast")
    eq(first.complete, false)

    h.flush()
    local again = Answer.to(asked)
    eq(texts(again), ISSUE .. " #fast")
    eq(again.complete, true)
    eq(#slow.calls, 1, "the same word asks no source twice")
  end)
end)

case("a_silent_source_is_given_up_on_at_the_deadline", function()
  harness(function(h)
    local silent = source("silent", ISSUE_TRIGGER, { { text = ISSUE } })
    h.defer = true
    local asked = typed(ISSUE_TRIGGER, "")
    Answer.to(asked)
    h.fire_timers()
    local given_up = Answer.to(asked)
    eq(given_up.complete, true)
    eq(given_up.rows, nil)

    h.flush()
    eq(silent.calls[1].ctx.cancelled(), true, "the source can tell it is no longer awaited")
    eq(Answer.to(asked).rows, nil, "and its late answer adds nothing")
  end)
end)

case("a_newer_keystroke_supersedes_the_answer_in_flight", function()
  harness(function(h)
    local issues = source("issues", ISSUE_TRIGGER, { { text = ISSUE } })
    h.defer = true
    Answer.to(typed(ISSUE_TRIGGER, "cr"))
    Answer.to(typed(ISSUE_TRIGGER, "cra"))
    h.flush()
    eq(issues.calls[1].ctx.cancelled(), true, "the first ask answers a keystroke nobody is on")
    eq(issues.calls[2].query, "cra")
  end)
end)

case("rows_carry_over_within_a_mention_and_not_across_one", function()
  harness(function(h)
    source("issues", ISSUE_TRIGGER, { { text = ISSUE } })
    Answer.to(typed(ISSUE_TRIGGER, "cr"))
    h.defer = true
    local carried = Answer.to(typed(ISSUE_TRIGGER, "cra"))
    eq(texts(carried), ISSUE, "the popup narrows instead of blinking empty")
    eq(carried.rows[1].stale, true, "but Enter is not to take it")
    eq(Answer.to(typed(ISSUE_TRIGGER, "b", 13)).rows, nil)
  end)
end)

th.report()
