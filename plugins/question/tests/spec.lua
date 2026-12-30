local QuestionHelpers = require("question_helpers")

local failures = {}

local function case(name, fn)
  local ok, err = pcall(fn)
  if not ok then
    table.insert(failures, name .. ": " .. tostring(err))
  end
end

local function eq(actual, expected, msg)
  if actual ~= expected then
    error((msg or "") .. "\nexpected: " .. tostring(expected) .. "\n  actual: " .. tostring(actual))
  end
end

-- What a client draws of {lines}, and the buf line behind each row. Every text
-- here is a single plain line, so a Markdown document draws as its source.
local function draw(lines)
  local rows, sources = {}, {}
  for i, line in ipairs(lines) do
    local layout = line.layout or {}
    if layout.type ~= "fold" then
      rows[#rows + 1], sources[#sources + 1] = line, i
    elseif #rows - layout.max_lines > 1 then
      local hidden = #rows - layout.max_lines
      for _ = 1, hidden do
        table.remove(rows)
        table.remove(sources)
      end
      rows[#rows + 1], sources[#sources + 1] = { { "... (" .. hidden .. " lines) (click to expand)", "dim" } }, i
    end
  end
  return rows, sources
end

-- Runs {fn} against a buf that shows the rows a client draws and replays clicks
-- on them.
local function with_mock_ui(fn)
  local original = { buf = maki.ui.buf, markdown = maki.ui.markdown }
  local lines, handlers = {}, {}
  local buf = {
    set_lines = function(_, new_lines)
      lines = new_lines
    end,
    get_lines = function()
      return (draw(lines))
    end,
    on = function(_, event, handler)
      handlers[event] = handler
    end,
    emit = function(_, event, ev)
      local _, sources = draw(lines)
      handlers[event]({ row = sources[ev.row] })
    end,
  }
  maki.ui.buf = function()
    return buf
  end
  maki.ui.markdown = function(text, _width)
    return { { { text, "" } } }
  end
  local ok, err = pcall(fn, buf)
  maki.ui.buf = original.buf
  maki.ui.markdown = original.markdown
  if not ok then
    error(err)
  end
end

case("parse_answers_reads_back_what_the_host_wrote", function()
  local questions = {
    {
      question = "Which toppings?",
      header = "Toppings",
      multiple = true,
      options = { { label = "Ham" }, { label = "Ham, smoked" }, { label = "Egg" } },
    },
    { question = "Which base?", header = "", multiple = false, options = { { label = "Thin" } } },
  }
  for _, c in ipairs({
    { output = "Toppings: Ham, Egg\nQ2: Thin", want = { { "Ham", "Egg" }, { "Thin" } } },
    {
      output = "Toppings: Ham, smoked, Ham\nQ2: no, thanks\nnone at all",
      want = { { "Ham, smoked", "Ham" }, { "no, thanks\nnone at all" } },
    },
    {
      output = "Toppings: Egg, figs, fresh, Ham\nQ2: (no answer)",
      want = { { "Egg", "figs, fresh", "Ham" }, {} },
    },
    { output = "Toppings: (no answer)\nQ2: Thin", want = { {}, { "Thin" } } },
  }) do
    local parsed = QuestionHelpers.parse_answers(questions, c.output)
    assert(parsed, c.output .. ": must be read back")
    for i, expected in ipairs(c.want) do
      eq(table.concat(parsed[i], "|"), table.concat(expected, "|"), c.output)
    end
  end
end)

case("truncate_text_returns_empty_head_when_narrower_than_glyph", function()
  local t = maki.ui.truncate_text("你好", 1)
  eq(t.head, "")
  eq(t.tail, "你好")
  local t2 = maki.ui.truncate_text("你a", 1)
  eq(t2.head, "")
  eq(t2.tail, "你a")
end)

case("truncate_text_zero_width_returns_empty", function()
  local t = maki.ui.truncate_text("abc", 0)
  eq(t.head, "")
  eq(t.tail, "abc")
  local empty = maki.ui.truncate_text("", 5)
  eq(empty.head, "")
  eq(empty.tail, "")
end)

local function find_span_containing(lines, text)
  for _, line in ipairs(lines) do
    for _, span in ipairs(line) do
      if span[1]:find(text, 1, true) then
        return span
      end
    end
  end
end

-- Line index of the first line holding {text}. It doubles as the click row,
-- since the card never leaves a raw newline inside a span.
local function find_row(lines, text)
  for i, line in ipairs(lines) do
    if find_span_containing({ line }, text) then
      return i
    end
  end
end

local MULTILINE_CUSTOM = "first custom line\nsecond custom line"
local EXPAND_DESC = "Expanded reasoning."
local PICKED_STYLE = "success"
local CARD_LINES = 100
local TIGHT_LINES = 2
local ONE_OVER_LINES = 3
local EXPAND_NOTICE = "click to expand"

local function card_opts(max_lines)
  return { width = 80, max_lines = max_lines or CARD_LINES, keep = "head" }
end

local function two_option_question()
  return { { question = "Pick one", options = { { label = "Yes" }, { label = "No" } } } }
end

-- Every row is permanent scrollback, so only what the user picked earns one.
case("render_card_shows_only_the_picked_answers", function()
  for _, c in ipairs({
    { name = "picked option", answers = { { "Yes" } }, shown = "Yes", hidden = "No", style = PICKED_STYLE },
    { name = "custom answer", answers = { { "typed by hand" } }, shown = "typed by hand", style = PICKED_STYLE },
    { name = "skipped question", answers = { {} }, shown = "(no answer)", hidden = "Yes" },
    { name = "dismissed form", answers = nil, shown = "Dismissed by user", hidden = "Yes" },
  }) do
    with_mock_ui(function(buf)
      QuestionHelpers.render_card(two_option_question(), c.answers, card_opts())
      local lines = buf.get_lines()
      local span = find_span_containing(lines, c.shown)
      assert(span, c.name .. ": " .. c.shown .. " must be present")
      if c.style then
        eq(span[2], c.style, c.name .. ": picked answers must stand out")
      end
      if c.hidden then
        assert(not find_span_containing(lines, c.hidden), c.name .. ": " .. c.hidden .. " must not take a row")
      end
    end)
  end
end)

-- A batch keeps the output of a child and drops its state.
case("restore_card_without_state_reads_the_output", function()
  for _, c in ipairs({
    { output = "Q1: Yes", shown = "Yes", style = PICKED_STYLE },
    { output = "(question dismissed by user)", shown = "Dismissed by user", style = "dim" },
  }) do
    with_mock_ui(function(buf)
      assert(QuestionHelpers.restore_card(two_option_question(), c.output, nil, card_opts()), c.output)
      local span = find_span_containing(buf.get_lines(), c.shown)
      assert(span, c.output .. ": " .. c.shown .. " must be present")
      eq(span[2], c.style, c.output)
    end)
  end
  local older = "**Q1.** Pick one\n**A1.**\n- Yes"
  eq(QuestionHelpers.restore_card(two_option_question(), older, nil, card_opts()), nil, "no card in the old list")
end)

case("render_card_click_toggles_the_option_description", function()
  with_mock_ui(function(buf)
    local questions = {
      { question = "Pick one", options = { { label = "Yes", description = EXPAND_DESC } } },
    }
    QuestionHelpers.render_card(questions, { { "Yes" } }, card_opts())
    assert(not find_span_containing(buf.get_lines(), EXPAND_DESC), "description must be hidden by default")
    local row = find_row(buf.get_lines(), "Yes")
    assert(row, "answer row must exist")
    buf:emit("click", { row = row })
    assert(find_span_containing(buf.get_lines(), EXPAND_DESC), "click must expand the description")
    buf:emit("click", { row = row })
    assert(not find_span_containing(buf.get_lines(), EXPAND_DESC), "second click must collapse it back")
  end)
end)

case("render_card_splits_a_multiline_answer_into_one_row_each", function()
  with_mock_ui(function(buf)
    local questions = {
      { question = "Question one", options = { { label = "Alpha" } } },
      { question = "Question two", options = { { label = "Gamma", description = EXPAND_DESC } } },
    }
    QuestionHelpers.render_card(questions, { { "Alpha", MULTILINE_CUSTOM }, { "Gamma" } }, card_opts())
    for _, line in ipairs(buf.get_lines()) do
      for _, span in ipairs(line) do
        assert(not span[1]:find("\n", 1, true), "a raw newline would shift every click row below it")
      end
    end
    assert(find_span_containing(buf.get_lines(), "second custom line"), "every line of the answer must show")
    local row = find_row(buf.get_lines(), "Gamma")
    assert(row, "the answer below the multiline one must exist")
    buf:emit("click", { row = row })
    assert(find_span_containing(buf.get_lines(), EXPAND_DESC), "rows below a multiline answer stay clickable")
  end)
end)

case("render_card_truncates_to_max_lines_and_the_notice_expands_it", function()
  with_mock_ui(function(buf)
    local questions = {
      { question = "Question one", options = { { label = "Alpha" } } },
      { question = "Question two", options = { { label = "Gamma" } } },
    }
    QuestionHelpers.render_card(questions, { { "Alpha" }, { "Gamma" } }, card_opts(TIGHT_LINES))
    local collapsed = buf.get_lines()
    eq(#collapsed, TIGHT_LINES + 1, "collapsed card keeps max_lines rows plus the notice")
    assert(not find_span_containing(collapsed, "Question two"), "rows past the cap must be hidden")
    buf:emit("click", { row = #collapsed })
    assert(find_span_containing(buf.get_lines(), "Question two"), "clicking the notice must reveal the rest")
  end)
end)

-- One row over the cap is drawn as itself rather than as a notice, so it stays
-- the answer's own click target instead of silently toggling nothing.
case("render_card_keeps_a_lone_hidden_row_clickable", function()
  with_mock_ui(function(buf)
    local questions = {
      { question = "Pick one", options = { { label = "Gamma", description = EXPAND_DESC } } },
    }
    QuestionHelpers.render_card(questions, { { "Alpha", "Beta", "Gamma" } }, card_opts(ONE_OVER_LINES))
    eq(#buf.get_lines(), ONE_OVER_LINES + 1, "the single hidden row takes the notice's place")
    buf:emit("click", { row = ONE_OVER_LINES + 1 })
    assert(find_span_containing(buf.get_lines(), EXPAND_NOTICE), "opening the description grew the card past the cap")
    buf:emit("click", { row = #buf.get_lines() })
    assert(find_span_containing(buf.get_lines(), EXPAND_DESC), "expanding the card shows the opened description")
  end)
end)

case("view_opts_honors_a_generous_line_limit_and_floors_a_tight_one", function()
  local function ctx(tool_output_lines)
    return {
      tool_output_lines = function()
        return tool_output_lines
      end,
    }
  end
  local floor = QuestionHelpers.view_opts(ctx(nil)).max_lines
  assert(type(floor) == "number" and floor > 1, "unset limit must fall back to a usable default")
  eq(QuestionHelpers.view_opts(ctx({ other = floor + 5 })).max_lines, floor + 5, "a generous limit is honored")
  eq(QuestionHelpers.view_opts(ctx({ other = 1 })).max_lines, floor, "a limit too tight for a card is floored")
end)

if #failures > 0 then
  error(#failures .. " case(s) failed:\n\n" .. table.concat(failures, "\n\n"))
end
