local ToolView = require("maki.tool_view")

local MIN_CARD_LINES = 10
local CARD_WIDTH = 80
local INDENT = "    "
local ANSWER_PREFIX: string = "    ✓ "
local ANSWER_INDENT = string.rep(" ", maki.ui.display_width(ANSWER_PREFIX))
local DESC_INDENT = "        "
local NO_ANSWER = "(no answer)"
local ANSWER_SEP = ", "
local LABEL_SEP = ": "
local DISMISSED = "Dismissed by user"
local EXPAND_HINT = " (+)"
local COLLAPSE_HINT = " (−)"

local QuestionHelpers = {}

QuestionHelpers.DISMISSED_OUTPUT = "(question dismissed by user)"

local function answer_lead(q, i)
  return ((q.header and q.header ~= "") and q.header or ("Q" .. i)) .. LABEL_SEP
end

-- The questions sit in the tool input right above this result, and inputs
-- outlive outputs through compaction, so only the picked labels are sent.
function QuestionHelpers.format_answers(questions, answers)
  local lines = {}
  for i, q in ipairs(questions) do
    local ans = answers[i] or {}
    lines[#lines + 1] = answer_lead(q, i) .. (#ans > 0 and table.concat(ans, ANSWER_SEP) or NO_ANSWER)
  end
  return table.concat(lines, "\n")
end

-- The longest label wins, since one can start with another. What is no label is
-- the one custom answer, which can hold the separator itself.
local function split_answers(text, options)
  local answers, in_custom = {}, false
  while text ~= "" do
    local label
    for _, opt in ipairs(options) do
      local fits = (text .. ANSWER_SEP):sub(1, #opt.label + #ANSWER_SEP) == opt.label .. ANSWER_SEP
      if fits and (not label or #opt.label > #label) then
        label = opt.label
      end
    end
    local at = text:find(ANSWER_SEP, 1, true)
    local answer = label or (at and text:sub(1, at - 1)) or text
    if in_custom and not label then
      answers[#answers] = answers[#answers] .. ANSWER_SEP .. answer
    else
      answers[#answers + 1] = answer
    end
    in_custom = not label
    text = text:sub(#answer + #ANSWER_SEP + 1)
  end
  return answers
end

-- What format_answers was given, read back from its {output}. A batch keeps no
-- more than that of a child. nil if some other text is in there.
function QuestionHelpers.parse_answers(questions, output)
  local answers, rest = {}, "\n" .. output
  for i, q in ipairs(questions) do
    local lead = "\n" .. answer_lead(q, i)
    if rest:sub(1, #lead) ~= lead then
      return nil
    end
    rest = rest:sub(#lead + 1)
    local text, following = rest, questions[i + 1]
    if following then
      local at = rest:find("\n" .. answer_lead(following, i + 1), 1, true)
      if not at then
        return nil
      end
      text, rest = rest:sub(1, at - 1), rest:sub(at)
    end
    if text == NO_ANSWER then
      answers[i] = {}
    else
      answers[i] = q.multiple and split_answers(text, q.options) or { text }
    end
  end
  return #questions > 0 and answers or nil
end

-- The card gets no wider than CARD_WIDTH, since long lines are hard to read. The
-- cap on its lines gets a floor, because a card that hides the very picks it
-- exists to show helps nobody.
function QuestionHelpers.view_opts(ctx)
  local tol = ctx:tool_output_lines()
  return {
    width = CARD_WIDTH,
    max_lines = math.max((tol and tol.other) or 0, MIN_CARD_LINES),
    keep = "head",
  }
end

local function option_desc(options, label)
  for _, opt in ipairs(options) do
    if opt.label == label and opt.description and opt.description ~= "" then
      return opt.description
    end
  end
end

-- Only the picked answers get a row: every row here is permanent scrollback,
-- and the options passed over are spent information. A nil {answers} means the
-- form was dismissed. Fills {view} and returns a buf line -> option key map
-- covering the lines that toggle a description.
local function draw_card(view, questions, answers, width, expanded)
  local keys = {}

  if not answers then
    view:append({ { DISMISSED, "dim" } })
    view:append({})
  end

  for i, q in ipairs(questions) do
    view:append_markdown(q.question, { max_width = width, prefix = { "Q" .. i .. ". ", "bold" } })

    local ans = answers and answers[i] or {}
    if #ans == 0 then
      view:append({ { INDENT .. NO_ANSWER, "dim" } })
    end
    for _, text in ipairs(ans) do
      local desc = option_desc(q.options, text)
      local key = i .. "\0" .. text
      for j, piece in ipairs(maki.split(text, "\r?\n")) do
        local line = { { j == 1 and ANSWER_PREFIX or ANSWER_INDENT, "success" }, { piece, "success" } }
        if desc and j == 1 then
          line[#line + 1] = { expanded[key] and COLLAPSE_HINT or EXPAND_HINT, "dim" }
        end
        view:append(line)
        if desc and j == 1 then
          keys[view:visible_count()] = key
        end
      end
      if desc and expanded[key] then
        view:append_markdown(desc, { max_width = width - #DESC_INDENT, prefix = { DESC_INDENT, "" } })
      end
    end

    if i < #questions then
      view:append({})
    end
  end

  return keys
end

function QuestionHelpers.render_card(questions, answers, opts)
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, opts)
  local expanded = {}
  local keys

  local function render()
    view:clear()
    keys = draw_card(view, questions, answers, opts.width, expanded)
  end

  render()

  -- Clicks outside the card's own rows fall through to the shared expand
  -- toggle, so this tool collapses like every other one.
  buf:on("click", function(ev)
    local key = ev.row <= view:visible_count() and keys[ev.row]
    if key then
      expanded[key] = not expanded[key]
      render()
    else
      view:toggle()
    end
  end)

  return buf
end

-- The card of a call that is over. nil if neither its {state} nor its {output}
-- has the answers.
function QuestionHelpers.restore_card(questions, output, state, opts)
  local answers
  if state then
    answers = state.answers
  elseif output ~= QuestionHelpers.DISMISSED_OUTPUT then
    answers = QuestionHelpers.parse_answers(questions, output)
    if not answers then
      return nil
    end
  end
  return QuestionHelpers.render_card(questions, answers, opts)
end

return QuestionHelpers
