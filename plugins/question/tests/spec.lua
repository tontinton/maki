local QuestionForm = require("question_form")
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

local MODE = QuestionForm.MODE

local function single_question(overrides)
  local q = {
    question = "Pick one",
    header = "",
    multiple = false,
    options = {
      { label = "Yes", description = "the yes" },
      { label = "No" },
    },
  }
  for k, v in pairs(overrides or {}) do
    q[k] = v
  end
  return { q }
end

local function multi_questions()
  return {
    { question = "A?", header = "a", multiple = false, options = { { label = "a1" }, { label = "a2" } } },
    { question = "B?", header = "b", multiple = false, options = { { label = "b1" }, { label = "b2" } } },
  }
end

local function press(state, key)
  return QuestionForm._handle_key(state, key)
end

local function press_many(state, keys)
  for _, k in ipairs(keys) do
    press(state, k)
  end
end

local function type_text(state, text)
  for i = 1, #text do
    press(state, text:sub(i, i))
  end
end

local function selecting_single()
  return QuestionForm._initial_state(single_question())
end

local function editing_custom_single()
  local s = selecting_single()
  press_many(s, { "<Down>", "<Down>", "<CR>" })
  return s
end

local function confirming_multi()
  local s = QuestionForm._initial_state(multi_questions())
  press_many(s, { "<CR>", "<CR>" })
  return s
end

case("dismiss_keys_per_mode", function()
  local cases = {
    { build = selecting_single, key = "<Esc>" },
    { build = selecting_single, key = "<C-c>" },
    { build = editing_custom_single, key = "<C-c>" },
    { build = confirming_multi, key = "<Esc>" },
    { build = confirming_multi, key = "<C-c>" },
  }
  for i, c in ipairs(cases) do
    local s = c.build()
    press(s, c.key)
    eq(s.done and s.done.type, "dismiss", "case " .. i .. " key=" .. c.key)
  end
end)

case("multiple_choice_toggle_then_tab_to_review_and_submit", function()
  local s = QuestionForm._initial_state(single_question({ multiple = true }))
  press(s, "<CR>")
  eq(s.answers[1][1], "Yes", "first enter toggles on")
  eq(s.mode, MODE.SELECTING, "multi-toggle stays in selecting")
  press(s, "<CR>")
  eq(s.answers[1] == nil or #s.answers[1] == 0, true, "second enter toggles off")
  press(s, "<CR>")
  press(s, "<Tab>")
  eq(s.mode, MODE.CONFIRMING)
  press(s, "<CR>")
  eq(s.done.type, "submit")
  eq(s.done.answers[1][1], "Yes")
end)

case("arrow_keys_navigate_questions_and_clamp_at_ends", function()
  local s = QuestionForm._initial_state(multi_questions())
  press(s, "<Left>")
  eq(s.tab, 1, "shift+tab at first question is a no-op")
  press(s, "<Right>")
  eq(s.tab, 2)
  press(s, "<Right>")
  eq(s.mode, MODE.CONFIRMING, "past last question goes to review")
  press(s, "<Left>")
  eq(s.mode, MODE.SELECTING, "shift+tab from confirming returns to last question")
  eq(s.tab, #s.questions)
end)

case("vim_and_page_keys_move_the_cursor_and_clamp_at_ends", function()
  local s = selecting_single()
  local custom_row = #s.questions[1].options + 1
  press(s, "j")
  eq(s.cursor, 2)
  press(s, "k")
  eq(s.cursor, 1)
  press(s, "k")
  eq(s.cursor, 1, "k on the first row stays put")
  press(s, "<PageDown>")
  eq(s.cursor, custom_row, "page down lands on the custom row")
  press(s, "j")
  eq(s.cursor, custom_row, "j on the last row stays put")
  press(s, "<PageUp>")
  eq(s.cursor, 1)
end)

case("enter_advances_through_questions_then_confirming", function()
  local s = QuestionForm._initial_state(multi_questions())
  press(s, "<CR>")
  eq(s.tab, 2, "after selecting q1, auto-advance to q2")
  eq(s.answers[1][1], "a1")
  press(s, "<CR>")
  eq(s.mode, MODE.CONFIRMING, "last question lands on review")
  eq(s.answers[2][1], "b1")
end)

case("editing_custom_esc_returns_to_selecting", function()
  local s = editing_custom_single()
  eq(s.mode, MODE.EDITING_CUSTOM)
  press(s, "<Esc>")
  eq(s.mode, MODE.SELECTING)
  eq(s.done, nil, "esc in editing_custom must NOT dismiss the form")
end)

case("editing_custom_empty_or_whitespace_submit_returns_to_selecting", function()
  for _, prefix in ipairs({ {}, { "<Space>", "<Space>" } }) do
    local s = editing_custom_single()
    press_many(s, prefix)
    press(s, "<CR>")
    eq(s.mode, MODE.SELECTING, "empty/whitespace must not advance")
    eq(s.answers[1], nil, "no answer recorded")
  end
end)

case("editing_custom_submits_trimmed_text_and_finishes_single_question", function()
  local s = selecting_single()
  press_many(s, { "<Down>", "<Down>", "<CR>", "<Space>", "h", "i", "<Space>", "<CR>" })
  eq(s.answers[1][1], "hi", "leading/trailing whitespace trimmed")
  eq(s.done.type, "submit")
end)

case("editing_custom_newline_shortcuts_insert_not_submit", function()
  for _, key in ipairs({ "<M-CR>", "<S-CR>", "<C-CR>", "<C-j>" }) do
    local s = selecting_single()
    press_many(s, { "<Down>", "<Down>", "<CR>", "a", key, "b" })
    eq(s.mode, MODE.EDITING_CUSTOM, key .. ": stays in editing")
    eq(s.custom_input:value(), "a\nb", key .. ": inserted newline")
  end
  local s = selecting_single()
  press_many(s, { "<Down>", "<Down>", "<CR>", "a", "\\", "<CR>", "b" })
  eq(s.mode, MODE.EDITING_CUSTOM)
  eq(s.custom_input:value(), "a\nb", "backslash+enter inserts newline, consumes backslash")
end)

-- The questions sit in the tool input right above the result, so the output
-- labels the picks by header instead of echoing the question text back.
case("format_answers_labels_picks_by_header", function()
  for _, c in ipairs({
    {
      questions = {
        { question = "Which breakfast items?", header = "Breakfast" },
        { question = "Sweet or savory?", header = "Taste" },
        { question = "Anything else?", header = "" },
      },
      answers = { { "Eggs", "Coffee" }, { "Savory" } },
      want = "Breakfast: Eggs, Coffee\nTaste: Savory\nQ3: (no answer)",
    },
    {
      questions = { { question = "Q", header = "" } },
      answers = { { "a\nb" } },
      want = "Q1: a\nb",
    },
    { questions = {}, answers = {}, want = "" },
  }) do
    eq(QuestionHelpers.format_answers(c.questions, c.answers), c.want)
  end
end)

case("parse_answers_reads_back_what_format_answers_wrote", function()
  local toppings = { { label = "Ham" }, { label = "Ham, smoked" }, { label = "Egg" } }
  for _, answers in ipairs({
    { { "Ham", "Egg" }, { "Thin" } },
    { { "Ham, smoked", "Ham" }, { "no, thanks\nnone at all" } },
    { { "Egg", "figs, fresh", "Ham" }, {} },
    { {}, { "Thin" } },
  }) do
    local questions = {
      { question = "Which toppings?", header = "Toppings", multiple = true, options = toppings },
      { question = "Which base?", header = "", multiple = false, options = { { label = "Thin" } } },
    }
    local output = QuestionHelpers.format_answers(questions, answers)
    local parsed = QuestionHelpers.parse_answers(questions, output)
    assert(parsed, output .. ": must be read back")
    for i, expected in ipairs(answers) do
      eq(table.concat(parsed[i], "|"), table.concat(expected, "|"), output)
    end
  end
end)

case("render_reserves_tab_bar_only_when_confirm_present", function()
  eq(QuestionForm._render(selecting_single(), 80).reserved_top, 0)
  eq(QuestionForm._render(QuestionForm._initial_state(multi_questions()), 80).reserved_top, 2)
end)

local function line_width(line)
  local w = 0
  for _, span in ipairs(line) do
    w = w + maki.ui.display_width(span[1])
  end
  return w
end

local function assert_all_within(lines, max_width, label)
  for i, line in ipairs(lines) do
    assert(line_width(line) <= max_width, label .. " line " .. i .. " exceeds width " .. max_width)
  end
end

case("render_selecting_wraps_long_question_within_width", function()
  local long = string.rep("foo bar ", 20)
  local s = QuestionForm._initial_state(single_question({ question = long }))
  assert_all_within(QuestionForm._render(s, 40).lines, 40, "selecting")
end)

case("render_selecting_uses_radio_for_single_and_check_for_multiple", function()
  local function line_text(line)
    local parts = {}
    for _, span in ipairs(line) do
      parts[#parts + 1] = span[1]
    end
    return table.concat(parts)
  end

  local function contains(lines, text)
    for _, line in ipairs(lines) do
      if line_text(line):find(text, 1, true) then
        return true
      end
    end
    return false
  end

  local single = QuestionForm._initial_state(single_question())
  press(single, "<CR>")
  local single_lines = QuestionForm._render(single, 80).lines
  assert(contains(single_lines, "(single answer)"), "single answer hint missing")
  assert(contains(single_lines, "● Yes"), "single selected must use bullet")

  local multi = QuestionForm._initial_state(single_question({ multiple = true }))
  press(multi, "<CR>")
  local multi_lines = QuestionForm._render(multi, 80).lines
  assert(contains(multi_lines, "(multiple answers)"), "multiple answer hint missing")
  assert(contains(multi_lines, "✓ Yes"), "multiple selected must use check")
end)

case("render_confirming_wraps_long_question_and_answer_within_width", function()
  local long_ans = string.rep("answerword ", 15)
  local long_q = string.rep("promptword ", 15)
  local s = QuestionForm._initial_state({
    { question = "Q1", header = "q1", multiple = false, options = { { label = "x" } } },
    { question = long_q, header = "q2", multiple = false, options = { { label = "y" } } },
  })
  s.mode = MODE.CONFIRMING
  s.answers = { { long_ans }, { "y" } }
  assert_all_within(QuestionForm._render(s, 40).lines, 40, "confirming")
end)

case("wrap_spans_preserves_style_across_break", function()
  local lines = QuestionForm._wrap_spans({ { "alpha beta gamma delta", "bold" } }, 11)
  assert(#lines >= 2, "expected wrapping")
  eq(lines[2][1][2], "bold", "style must carry to wrapped continuation")
end)

case("wrap_spans_hard_splits_oversize_word_on_valid_utf8_boundaries", function()
  for _, c in ipairs({ { word = "abcdefghij", width = 4 }, { word = "ééééééé", width = 3 } }) do
    local lines = QuestionForm._wrap_spans({ { c.word, "" } }, c.width)
    local rebuilt = ""
    for _, line in ipairs(lines) do
      assert(line_width(line) <= c.width, c.word .. ": line exceeds width")
      for _, span in ipairs(line) do
        assert(utf8.len(span[1]), c.word .. ": span is not valid utf8")
        rebuilt = rebuilt .. span[1]
      end
    end
    eq(rebuilt, c.word, c.word .. ": reassembled output must equal input")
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

case("wrap_spans_splits_cjk_and_ascii_mix_without_hang", function()
  local cases = {
    { text = "a你b", width = 2 },
    { text = "你好世界", width = 4 },
  }
  for _, c in ipairs(cases) do
    local lines = QuestionForm._wrap_spans({ { c.text, "" } }, c.width)
    local rebuilt = ""
    for _, line in ipairs(lines) do
      assert(line_width(line) <= c.width, c.text .. ": line exceeds width")
      for _, span in ipairs(line) do
        assert(utf8.len(span[1]), c.text .. ": span is not valid utf8")
        rebuilt = rebuilt .. span[1]
      end
    end
    eq(rebuilt, c.text, c.text .. ": reassembled output must equal input")
  end
end)

case("wrap_spans_wraps_mixed_cjk_ascii_with_spaces", function()
  -- Spaces are consumed at line boundaries, so just verify no hang,
  -- valid UTF-8, and that the original text appears in order.
  local lines = QuestionForm._wrap_spans({ { "foo 你 bar", "" } }, 3)
  local found = ""
  for _, line in ipairs(lines) do
    for _, span in ipairs(line) do
      assert(utf8.len(span[1]), "span is not valid utf8")
      found = found .. span[1]
    end
  end
  -- Rebuild ignoring spaces; the space between words is the wrap point.
  eq(found:gsub("%s", ""), "foo你bar")
end)

case("wrap_spans_force_takes_wide_char_when_one_cell_left", function()
  -- A wide CJK glyph in a 1-cell column cannot fit, but the splitter must
  -- still make progress and emit it rather than hanging on an empty head.
  local lines = QuestionForm._wrap_spans({ { "你", "" } }, 1)
  assert(#lines >= 1, "expected at least one line")
  local rebuilt = ""
  for _, line in ipairs(lines) do
    for _, span in ipairs(line) do
      rebuilt = rebuilt .. span[1]
    end
  end
  eq(rebuilt, "你")
end)

local function find_span_with_text(lines, text)
  for _, line in ipairs(lines) do
    for _, span in ipairs(line) do
      if span[1] == text then
        return span
      end
    end
  end
  return nil
end

case("question_md_falls_back_to_plain_text_on_invalid_markdown_return", function()
  local original = maki.ui.markdown
  local mocks = {
    {
      name = "error",
      fn = function(_text, _width)
        error("boom")
      end,
    },
    {
      name = "non-table",
      fn = function(_text, _width)
        return "not a table"
      end,
    },
    {
      name = "empty-table",
      fn = function(_text, _width)
        return {}
      end,
    },
  }
  for _, m in ipairs(mocks) do
    maki.ui.markdown = m.fn
    local ok, r = pcall(QuestionForm._render, selecting_single(), 80)
    maki.ui.markdown = original
    assert(ok, m.name .. ": render must not propagate markdown errors")
    local span = find_span_with_text(r.lines, "Pick one")
    assert(span, m.name .. ": fallback must surface the question text")
    eq(span[2], "", m.name .. ": fallback span must be plain")
  end
end)

case("confirming_view_renders_all_question_lines_at_inline_width", function()
  local original = maki.ui.markdown
  maki.ui.markdown = function(_text, _width)
    return { { { "first", "" } }, { { "second", "" } } }
  end
  local s = confirming_multi()
  local r = QuestionForm._render(s, 80)
  maki.ui.markdown = original
  eq(s.mode, MODE.CONFIRMING)
  assert(find_span_with_text(r.lines, "first"), "confirming row must include first markdown line")
  assert(find_span_with_text(r.lines, "second"), "confirming row must also include subsequent markdown lines")
end)

case("question_md_cache_invalidates_on_width_change", function()
  local original = maki.ui.markdown
  local calls = 0
  maki.ui.markdown = function(_text, width)
    calls = calls + 1
    return { { { "w=" .. tostring(width), "" } } }
  end
  local s = selecting_single()
  QuestionForm._render(s, 80)
  local calls_after_80 = calls
  QuestionForm._render(s, 80)
  eq(calls, calls_after_80, "same width must reuse cache")
  QuestionForm._render(s, 60)
  maki.ui.markdown = original
  assert(calls > calls_after_80, "width change must invalidate cache and re-render")
end)

local function multi_with_custom()
  return single_question({ multiple = true, options = { { label = "a1" }, { label = "a2" } } })
end

case("multi_custom_appends_keeps_predefined_selections", function()
  local s = QuestionForm._initial_state(multi_with_custom())
  press(s, "<CR>")
  press_many(s, { "<Down>", "<CR>" })
  press_many(s, { "<Down>", "<Down>", "<CR>" })
  eq(s.mode, MODE.EDITING_CUSTOM)
  type_text(s, "foo")
  press(s, "<CR>")
  eq(s.mode, MODE.SELECTING)
  eq(s.done, nil, "multi custom submit must not finish")
  local ans = s.answers[1]
  eq(#ans, 3)
  eq(ans[1], "a1")
  eq(ans[2], "a2")
  eq(ans[3], "foo")
end)

case("multi_custom_resubmit_replaces_only_custom", function()
  local s = QuestionForm._initial_state(multi_with_custom())
  press_many(s, { "<CR>", "<Down>", "<CR>", "<Down>", "<Down>", "<CR>" })
  type_text(s, "foo")
  press(s, "<CR>")
  press(s, "<CR>")
  press_many(s, { "<BS>", "<BS>", "<BS>" })
  type_text(s, "bar")
  press(s, "<CR>")
  local ans = s.answers[1]
  eq(#ans, 3)
  eq(ans[1], "a1")
  eq(ans[2], "a2")
  eq(ans[3], "bar")
end)

case("multi_custom_reopen_prefills_editor", function()
  local s = QuestionForm._initial_state(multi_with_custom())
  press_many(s, { "<Down>", "<Down>", "<CR>" })
  type_text(s, "foo")
  press_many(s, { "<CR>", "<CR>" })
  eq(s.mode, MODE.EDITING_CUSTOM)
  eq(s.custom_input:value(), "foo")
end)

case("multi_custom_clearing_keeps_predefined", function()
  local s = QuestionForm._initial_state(single_question({ multiple = true }))
  press(s, "<CR>")
  eq(s.answers[1][1], "Yes", "predefined selected")
  press_many(s, { "<Down>", "<Down>", "<CR>", "h", "i", "<CR>" })
  eq(#s.answers[1], 2, "predefined + custom selected")
  press_many(s, { "<CR>", "<BS>", "<BS>", "<CR>" })
  eq(#s.answers[1], 1, "only predefined remains")
  eq(s.answers[1][1], "Yes")
end)

case("review_tab_label_present_and_styled_differently_between_modes", function()
  local s = QuestionForm._initial_state(multi_questions())
  local function find_review_span(lines)
    for _, line in ipairs(lines) do
      for _, span in ipairs(line) do
        if span[1]:find("Review", 1, true) then
          return span
        end
      end
    end
  end
  local review_inactive = find_review_span(QuestionForm._render(s, 80).lines)
  assert(review_inactive, "Review tab must appear in selecting mode")
  press_many(s, { "<CR>", "<CR>" })
  eq(s.mode, MODE.CONFIRMING)
  local review_active = find_review_span(QuestionForm._render(s, 80).lines)
  assert(review_active, "Review tab must appear in confirming mode")
  assert(review_active[2] ~= review_inactive[2], "Review tab style must change between modes")
end)

case("tab_label_prefers_header_over_q_index_fallback", function()
  local questions = {
    { question = "A?", header = "", multiple = false, options = { { label = "a1" } } },
    { question = "B?", header = "abc", multiple = false, options = { { label = "b1" } } },
  }
  local tab_bar = QuestionForm._render(QuestionForm._initial_state(questions), 80).lines[1]
  local has_q1, has_abc = false, false
  for _, span in ipairs(tab_bar) do
    if span[1]:find("Q1", 1, true) then
      has_q1 = true
    end
    if span[1]:find("abc", 1, true) then
      has_abc = true
    end
  end
  assert(has_q1, "empty header must fall back to Q<n> label")
  assert(has_abc, "non-empty header must be used as tab label")
end)

case("answered_non_current_tab_shows_check_glyph", function()
  local s = QuestionForm._initial_state(multi_questions())
  press(s, "<CR>")
  eq(s.tab, 2, "after answering Q1, cursor advances to Q2")
  local tab_bar = QuestionForm._render(s, 80).lines[1]
  local q1_has_check, q2_has_check = false, false
  for _, span in ipairs(tab_bar) do
    if span[1]:find("a", 1, true) and span[1]:find("✓", 1, true) then
      q1_has_check = true
    end
    if span[1]:find("b", 1, true) and span[1]:find("✓", 1, true) then
      q2_has_check = true
    end
  end
  assert(q1_has_check, "answered non-current tab must show ✓")
  assert(not q2_has_check, "current unanswered tab must NOT show ✓")
end)

case("render_confirming_shows_no_answer_placeholder_for_unanswered_question", function()
  local s = QuestionForm._initial_state(multi_questions())
  press(s, "<CR>")
  press(s, "<Right>")
  eq(s.mode, MODE.CONFIRMING, "from last question, right goes to confirming")
  local placeholder = find_span_with_text(QuestionForm._render(s, 80).lines, "(no answer)")
  assert(placeholder, "unanswered question row must contain '(no answer)' span")
end)

case("render_selecting_focus_row_tracks_cursor_down_movement", function()
  local s = QuestionForm._initial_state(single_question({
    options = { { label = "o1" }, { label = "o2" }, { label = "o3" } },
  }))
  local r1 = QuestionForm._render(s, 80)
  press_many(s, { "<Down>", "<Down>" })
  eq(s.cursor, 3, "two downs land on option 3")
  local r3 = QuestionForm._render(s, 80)
  assert(r3.focus_row > r1.focus_row, "focus_row must advance when cursor moves down")
  assert(r3.focus_row <= #r3.lines, "focus_row must stay within rendered line range")
end)

local DESC_LABEL_INDENT = 4
local DESC_WRAP_WIDTH = 30
local DESC_LONG = "alpha beta gamma delta epsilon zeta eta theta"

local function leading_space_count(line)
  local text = ""
  for _, span in ipairs(line) do
    text = text .. span[1]
  end
  return #(text:match("^( *)") or "")
end

local function continuation_after(lines, marker)
  for i, line in ipairs(lines) do
    for _, span in ipairs(line) do
      if span[1]:find(marker, 1, true) then
        return lines[i + 1]
      end
    end
  end
  return nil
end

case("render_selecting_description_continuation_indented_past_label", function()
  for _, c in ipairs({
    { label = "foo" },
    { label = "café" },
  }) do
    local q = {
      question = "Pick",
      header = "",
      multiple = false,
      options = { { label = c.label, description = DESC_LONG }, { label = "other" } },
    }
    local r = QuestionForm._render(QuestionForm._initial_state({ q }), DESC_WRAP_WIDTH)
    local cont = continuation_after(r.lines, "alpha")
    assert(cont, "label=" .. c.label .. ": expected a wrapped continuation line")
    local pad = leading_space_count(cont)
    assert(pad > DESC_LABEL_INDENT, "label=" .. c.label .. ": continuation must indent past label column")
  end
end)

case("render_selecting_long_label_and_desc_wrap_within_width", function()
  local cases = {
    { label = string.rep("longword ", 8), desc = "visible desc" },
    { label = string.rep("labelword ", 6), desc = string.rep("descword ", 10) },
  }
  for i, c in ipairs(cases) do
    local q = {
      question = "Pick",
      header = "",
      multiple = false,
      options = { { label = c.label, description = c.desc }, { label = "other" } },
    }
    local r = QuestionForm._render(QuestionForm._initial_state({ q }), 50)
    assert_all_within(r.lines, 50, "case_" .. i)
    local keyword = c.desc:match("^(%S+)")
    local found = false
    for _, line in ipairs(r.lines) do
      for _, span in ipairs(line) do
        if span[1]:find(keyword, 1, true) then
          found = true
        end
      end
    end
    assert(found, "case " .. i .. ": description must appear in output")
  end
end)

case("open_requests_bottom_split", function()
  local original_open = maki.ui.open_win
  local original_buf = maki.ui.buf
  local original_size = maki.ui.terminal_size
  local captured
  maki.ui.open_win = function(_buf, opts)
    captured = opts
    return {
      width = 80,
      set_config = function() end,
      set_cursor = function() end,
      recv = function()
        return { type = "close" }
      end,
    }
  end
  maki.ui.buf = function()
    return { set_lines = function() end }
  end
  maki.ui.terminal_size = function()
    return { rows = 40, cols = 100 }
  end
  local ok, err = pcall(QuestionForm.open, single_question())
  maki.ui.open_win = original_open
  maki.ui.buf = original_buf
  maki.ui.terminal_size = original_size
  assert(ok, "open must not error: " .. tostring(err))
  assert(captured, "open_win must be called")
  eq(captured.split, "below", "form must request a bottom split")
  eq(captured.needs_input, true, "form must mark the session as needing input")
end)

-- Runs QuestionForm.open against fake windows that are fed {events} in order.
-- A function among them is run in place, standing for whatever the host does
-- between two events.
local function run_form(questions, events)
  local original = {
    open_win = maki.ui.open_win,
    buf = maki.ui.buf,
    markdown = maki.ui.markdown,
    terminal_size = maki.ui.terminal_size,
    keymap_set = maki.keymap.set,
  }
  local wins, bindings = {}, {}
  maki.ui.buf = function()
    local buf = {}
    buf.set_lines = function(_, lines)
      buf.lines = lines
    end
    return buf
  end
  maki.ui.markdown = function(text)
    return { { { text, "" } } }
  end
  maki.ui.terminal_size = function()
    return { rows = 40, cols = 100 }
  end
  maki.keymap.set = function(_modes, lhs, rhs, opts)
    bindings[#bindings + 1] = { lhs = lhs, run = rhs, buffer = opts.buffer }
  end
  maki.ui.open_win = function(buf, opts)
    local win = { buf = buf, opts = opts, config = {}, visible = true, closed = false, width = 80 }
    win.set_config = function(_, config)
      win.config = config
    end
    win.set_cursor = function() end
    win.hide = function()
      win.visible = false
    end
    win.show = function()
      win.visible = true
    end
    win.close = function()
      win.closed = true
    end
    win.recv = function()
      local ev = table.remove(events, 1)
      while type(ev) == "function" do
        ev(wins, bindings)
        ev = table.remove(events, 1)
      end
      return ev
    end
    wins[#wins + 1] = win
    return win
  end
  local ok, result = pcall(QuestionForm.open, questions)
  maki.ui.open_win = original.open_win
  maki.ui.buf = original.buf
  maki.ui.markdown = original.markdown
  maki.ui.terminal_size = original.terminal_size
  maki.keymap.set = original.keymap_set
  assert(ok, tostring(result))
  return result, wins
end

local function key_event(key)
  return { type = "key", key = key }
end

local BORDER_ROWS = 2

case("form_is_sized_to_its_content_and_borders", function()
  local function fits(wins)
    local form = wins[1]
    eq(form.config.height, #form.buf.lines + BORDER_ROWS, "height")
    assert(#form.buf.lines[#form.buf.lines] > 0, "the last row must not be blank")
    eq(form.opts.reserved_bottom, nil, "pinned bottom rows")
  end
  run_form(single_question(), { fits })
  run_form(multi_questions(), { key_event("<CR>"), key_event("<CR>"), fits })
end)

case("toggle_key_hides_the_form_behind_a_notice_that_brings_it_back", function()
  local result = run_form(single_question(), {
    key_event("<M-q>"),
    function(wins, bindings)
      local form, notice = wins[1], wins[2]
      eq(form.visible, false, "form hidden")
      eq(notice.opts.split, "panel")
      eq(notice.opts.focus, false)
      eq(notice.opts.needs_input, true, "a hidden question still waits on the user")
      eq(bindings[1].lhs, "<M-q>")
      eq(bindings[1].buffer, notice.buf, "the key lives only while the notice is on screen")
      bindings[1].run()
      eq(form.visible, true, "form shown again")
      eq(notice.closed, true, "notice closed")
    end,
    key_event("<CR>"),
  })
  eq(result.answers[1][1], "Yes", "the form keeps working after a round trip")
end)

case("a_hidden_form_that_gets_closed_takes_its_notice_along", function()
  local result, wins = run_form(single_question(), { key_event("<M-q>"), { type = "close" } })
  eq(result.type, "dismiss")
  eq(wins[2].closed, true, "notice closed")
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
