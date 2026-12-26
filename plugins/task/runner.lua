-- What the task tool runs, from input checks to the prompt loop. A background
-- task is the same call moved off its turn, so it shares all of it.
--
-- Structured-output story: the subagent gets a session-local structured_output
-- tool whose handler validates the result and keeps it in `capture`. Invalid
-- input is an inline tool error the model can fix in the same run. This plugin
-- owns structured output and subagent concurrency. Rust exposes primitives only
-- (`maki.agent.session`, `maki.json.schema_validator`, `maki.async.semaphore`).

local ToolView = require("@maki/tool_view")

local STRUCTURED_OUTPUT_NAME = "structured_output"
local STRUCTURED_OUTPUT_DESCRIPTION = "Report your final result. Call it exactly once when your task is complete."
local STRUCTURED_OUTPUT_ACK = "Output recorded."
local STRUCTURED_OUTPUT_PROMPT_SUFFIX = "\n\nWhen finished, call the structured_output tool with your final result."
local MAX_NUDGES = 2
local MAX_SCHEMA_ERRORS = 3
local SCHEMA_COMPILE_ERROR = "invalid output_schema"
local SCHEMA_ROOT_ERROR = "output_schema must have type object"
local STRUCTURED_MISSING_ERROR = "subagent finished without calling structured_output"
local STRUCTURED_INVALID_ERROR = "subagent result does not match output_schema"
local SUMMARY_MISSING_ERROR = "subagent finished without providing a summary"
local NUDGE_MISSING =
  "You did not call the structured_output tool. Call it now with your final result matching its input schema."
local NUDGE_SUMMARY =
  "You finished your work but did not provide a summary. Reply with a concise summary of what you did and found."
local ASSIGNED_MODEL_CONTEXT = "model `%s`, assigned to the %s tier: "
-- How `:prompt()` words a stop: "stopped by user" or "stopped by parent agent".
local HOST_STOP = "stopped by "
local INTERRUPTED_FMT = "sub-agent interrupted: %s"
local ERROR_FMT = "sub-agent error: %s"
-- The reason keeps a line of its own, so the failure body can lift it out
-- and show it last, where a batch board looks.
local PARTIAL_LABEL = "\nPartial output:\n"
local INVALID_INPUT_PREFIX =
  "Input does not match the required schema. Fix the errors and call structured_output again:\n"

local TIERS = { strong = true, medium = true, weak = true }
local INVALID_DEFAULT_TIER = 'plugins.task.default_tier: invalid model tier "%s" (expected: strong, medium, weak)'

local Runner = {}

local opts = maki.api.register_options({
  max_concurrent = { default = 8, min = 1, desc = "Max concurrently running subagents." },
  keep_days = {
    default = 7,
    min = -1,
    desc = "Days to keep the saved conversation of a failed or interrupted subagent, so it can be resumed. -1 keeps it forever.",
  },
  live = { default = true, desc = "Show what the subagent is doing on the task row while it runs." },
  live_lines = {
    default = 3,
    min = 1,
    desc = "Rows of the newest steps (tool calls, thoughts and the text the model wrote) the card shows while the subagent runs, in a batch too, plus a stats row once they fill it. Click a row to expand it. At most 12.",
  },
  allow_background = {
    default = true,
    desc = "Expose a `background` input that pushes subagent results to the chat when they finish.",
  },
  allow_model = {
    default = false,
    desc = "Expose a `model` input that overrides the subagent model. Only enable if you trust callers to pick an exact model themselves.",
  },
  allow_model_tier = {
    default = true,
    desc = "Let the model pick the subagent's model tier. Off, the subagent runs on the session model, or the tier `default_tier` names.",
  },
  default_tier = {
    type = "string",
    desc = "Model tier (`strong`, `medium` or `weak`) of a subagent whose task names none, capped at the session model's tier. Unset, it runs on the session model.",
  },
})

if opts.default_tier and not TIERS[opts.default_tier] then
  error(string.format(INVALID_DEFAULT_TIER, opts.default_tier), 0)
end

local tier_when_omitted = opts.default_tier and string.format('the "%s" tier', opts.default_tier) or "current model"

local schema = {
  type = "object",
  required = { "description", "prompt" },
  additionalProperties = false,
  properties = {
    description = {
      type = "string",
      description = "Short description (3-5 words). Ignored on resume.",
    },
    prompt = {
      type = "string",
      description = "Detailed task prompt for the agent, or new instructions on resume.",
    },
    resume = {
      type = "string",
      description = "Failed, interrupted or lost task id. Reuses the original input and tool results.",
    },
    subagent_type = {
      type = "string",
      description = 'Subagent type: "research" (read-only, default) or "general" (can modify files)',
    },
    thinking = {
      description = "Thinking: off|adaptive|minimal|low|medium|high|xhigh|max|int budget. Omit to inherit parent; capped at parent.",
    },
    output_schema = {
      type = "object",
      description = "JSON Schema (object) the subagent's final result must match. When set, the result is returned as a validated JSON string.",
    },
  },
}

if opts.allow_model_tier then
  schema.properties.model_tier = {
    type = "string",
    description = "Model tier (optional, omit to use "
      .. tier_when_omitted
      .. ', capped at current tier):\n- "strong" (e.g. Opus): Deep reasoning, complex architecture, subtle bugs, most critical sections. ~5x cost of medium.\n- "medium" (e.g. Sonnet): Balanced. Refactors, features, multi-file changes.\n- "weak" (e.g. Haiku): Fast/cheap. Search, summarize, boilerplate, simple edits.',
  }
end

-- Only advertise `model` when the plugin opts in: it costs tokens in every
-- task schema, and an off-by-default flag keeps the common path lean.
if opts.allow_model then
  local tier_note = opts.allow_model_tier and " Overrides model_tier." or ""
  schema.properties.model = {
    type = "string",
    description = 'Exact model spec, e.g. "ollama/glm-5.2". You tell maki the model; maki will not guess.' .. tier_note,
  }
end

if opts.allow_background then
  schema.properties.background = {
    type = "boolean",
    description = "Run the subagent in the background: returns at once, the result arrives as a message in a later turn. Without it, the call waits for the subagent and returns its result in this turn. Set to true unless your next step needs the result. Launch all in one batch. Never sleep or poll, end your turn when idle.",
    needs_background = true,
  }
end

Runner.allow_background = opts.allow_background
Runner.allow_model_tier = opts.allow_model_tier
Runner.keep_days = opts.keep_days
Runner.live = opts.live
Runner.live_lines = opts.live_lines
Runner.schema = schema

local slots = maki.async.semaphore(opts.max_concurrent)

-- {on_wait} runs only when every slot is taken, right before the call parks
-- for one. A cancel there raises a bare traceback, so it becomes nil: the prompt
-- that follows fails at once and says who cancelled.
function Runner.acquire_slot(on_wait)
  local permit = slots:try_acquire()
  if permit then
    return permit
  end
  on_wait()
  local ok, queued = pcall(slots.acquire, slots)
  return ok and queued or nil
end

local function bounded_errors(errors)
  local out = {}
  for i = 1, math.min(#errors, MAX_SCHEMA_ERRORS) do
    out[i] = errors[i]
  end
  return table.concat(out, "\n")
end

function Runner.prepare(input, ctx)
  local subagent_type = input.subagent_type or "research"
  if subagent_type ~= "research" and subagent_type ~= "general" then
    return nil, "unknown subagent type: " .. subagent_type
  end

  -- Compile early: a bad schema costs zero tokens. Models often leave out
  -- the root type, and tool inputs are always objects, so fill it in
  -- instead of bouncing the call.
  local validator
  local output_schema = input.output_schema
  if output_schema then
    if (output_schema.type or "object") ~= "object" then
      return nil, SCHEMA_ROOT_ERROR
    end
    output_schema.type = "object"
    local compile_err
    validator, compile_err = maki.json.schema_validator(output_schema)
    if compile_err then
      return nil, SCHEMA_COMPILE_ERROR .. ": " .. compile_err
    end
  end

  local model, model_err = maki.agent.resolve_model(ctx, {
    tier = opts.allow_model_tier and input.model_tier or opts.default_tier,
    spec = opts.allow_model and input.model or nil,
  })
  if model_err then
    return nil, model_err
  end

  local audience = subagent_type == "research" and "research_sub" or "general_sub"
  local prompt_id = subagent_type == "research" and "research" or "general"
  local tool_defs, tools_err = maki.agent.tools(ctx, {
    audience = audience,
    spec = model.spec,
    mcp = true,
  })
  if tools_err then
    return nil, tools_err
  end

  local system, system_err = maki.agent.system_prompt(ctx, {
    prompt_id = prompt_id,
    instructions = true,
    tools = tool_defs,
  })
  if system_err then
    return nil, system_err
  end

  local capture = validator and {} or nil
  local local_tools
  if validator then
    local_tools = {
      [STRUCTURED_OUTPUT_NAME] = {
        description = STRUCTURED_OUTPUT_DESCRIPTION,
        input_schema = output_schema,
        handler = function(value)
          local errs = validator:validate(value)
          if errs then
            capture.last_errors = bounded_errors(errs)
            return nil, INVALID_INPUT_PREFIX .. capture.last_errors
          end
          capture.value = value
          return STRUCTURED_OUTPUT_ACK
        end,
      },
    }
  end

  return {
    options = {
      model_spec = model.spec,
      system = system,
      tools = tool_defs,
      local_tools = local_tools,
      audience = audience,
      mcp = true,
      name = input.description,
      thinking = input.thinking,
    },
    message = input.prompt .. (validator and STRUCTURED_OUTPUT_PROMPT_SUFFIX or ""),
    capture = capture,
    -- The user may have made the assignment long ago and logged out of its
    -- provider since. Naming it turns a bare 401 into something they can fix.
    error_context = model.assigned_tier and string.format(ASSIGNED_MODEL_CONTEXT, model.spec, model.assigned_tier)
      or "",
  }
end

-- Nudges go on the same card, so its calls carry over from the first prompt.
function Runner.run(sess, prepared, card)
  local prompt_opts = Runner.live and { view = card, lines = Runner.live_lines } or nil
  local capture = prepared.capture
  local result, err = sess:prompt(prepared.message, prompt_opts)
  local retries = 0
  while not err and retries < MAX_NUDGES do
    if capture and not capture.value then
      retries = retries + 1
      result, err = sess:prompt(NUDGE_MISSING, prompt_opts)
    elseif not capture and result.text == "" then
      retries = retries + 1
      result, err = sess:prompt(NUDGE_SUMMARY, prompt_opts)
    else
      break
    end
  end

  if err then
    -- A stop is someone's choice, not the model's fault, so it names no model.
    local reason
    if err:sub(1, #HOST_STOP) == HOST_STOP then
      reason = ToolView.STOPPED_LEAD .. err:sub(#HOST_STOP + 1)
    else
      reason = (result and INTERRUPTED_FMT or ERROR_FMT):format(prepared.error_context .. err)
    end
    -- A result alongside the error means the run was cut short after
    -- streaming some text, and half a transcript beats a bare error.
    local reply = result and reason .. PARTIAL_LABEL .. result.text or reason
    return { llm_output = reply, reason = reason, is_error = true }
  end
  if capture and not capture.value then
    local msg = capture.last_errors and (STRUCTURED_INVALID_ERROR .. ":\n" .. capture.last_errors)
      or STRUCTURED_MISSING_ERROR
    return { llm_output = msg, is_error = true }
  end
  if not capture and result.text == "" then
    return { llm_output = SUMMARY_MISSING_ERROR, is_error = true }
  end
  return { llm_output = capture and maki.json.encode(capture.value) or result.text, format = "markdown" },
    Runner.live and result.stats or nil
end

return Runner
