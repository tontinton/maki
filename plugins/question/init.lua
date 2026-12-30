local QuestionHelpers = require("question_helpers")
local ToolView = require("@maki/tool_view")

local DESCRIPTION = [[Use this tool when you need to ask the user questions during execution. This allows you to:
- Gather user preferences or requirements
- Clarify ambiguous instructions
- Get decisions on implementation choices as you work
- Offer choices to the user about what direction to take

Rules:
- `custom` enabled by default adds "Type your own answer" - don't include catch-all options.
- Answers returned as arrays of labels. Set `multiSelect: true` for multi-select.
- Put recommended option first with "(Recommended)" suffix.]]

local NOBODY_ANSWERS = "error: this session has no user to ask"

local function normalize(questions)
  questions = questions or {}
  for _, q in ipairs(questions) do
    q.options = q.options or {}
    q.header = q.header or ""
    -- Under a batch the input is as the model wrote it, aliases included.
    q.multiple = q.multiSelect or q.multiple or false
  end
  return questions
end

maki.api.register_tool({
  name = "question",
  description = DESCRIPTION,
  schema = {
    type = "object",
    required = { "questions" },
    properties = {
      {
        name = "questions",
        type = "array",
        description = "List of questions to ask the user",
        accept_single = true,
        items = {
          type = "object",
          required = { "question" },
          properties = {
            { name = "question", type = "string", description = "The question text" },
            { name = "header", type = "string", description = "Short tab header for the question" },
            {
              name = "options",
              type = "array",
              description = "List of predefined options",
              items = {
                type = "object",
                required = { "label" },
                properties = {
                  { name = "label", type = "string", description = "Option label" },
                  { name = "description", type = "string", description = "Option description" },
                },
              },
            },
            {
              name = "multiSelect",
              type = "boolean",
              description = "Whether multiple options can be selected",
              alias = "multiple",
            },
          },
        },
      },
    },
  },
  audiences = { "main" },
  permission = {},
  timeout = false,
  header = function(input)
    local n = #input.questions
    return n .. " question" .. (n == 1 and "" or "s")
  end,
  -- The host of a session asks its user in place of this, so only a session
  -- without one gets here. The host then has `restore` draw the card.
  handler = function()
    return { llm_output = NOBODY_ANSWERS, is_error = true }
  end,
  -- With no card to draw, the call failed or its session is older than the card:
  -- the output is then the markdown list the tool used to return.
  restore = function(input, output, is_error, ctx)
    local opts = QuestionHelpers.view_opts(ctx)
    local card
    if not is_error then
      card = QuestionHelpers.restore_card(normalize(input.questions), output, ctx:state(), opts)
    end
    return card or ToolView.restore_markdown(output, is_error, opts)
  end,
})
