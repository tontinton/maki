-- This plugin owns the /tasks picker over the subagents spawned here:
-- picker.lua registers the command and the keymap when this file is loaded, so
-- the two cannot be enabled apart and left pointing at each other's absence.

local ToolView = require("maki.tool_view")
local output_limits = require("maki.output_limits")
require("jobs")
require("picker")
require("stop")

local Runner = require("runner")
-- Steering is for parents that chose background delegation, the rest should
-- not pay for the tool's definition.
if Runner.allow_background then
  require("message")
end

local DEFAULT_OUTPUT_LINES = 3
-- A task waiting for a slot has no subagent yet, so this is the one frame the
-- plugin draws on the card itself.
local WAIT_FRAME = { { { "waiting for a free subagent slot", "dim" } } }
local MOVED_RECEIPT = "Subagent %s"
-- The runtime tail names task_stop beside the id tag; the plugin's own line
-- anchors task_message there, where the model first learns the id.
local STEER_NOTE = ". Message it with task_message while it runs"
local FOREGROUND_NOTE = "[Could not start in the background (%s). Ran in the foreground.]"

local failed = {}
local CONTINUE = "Continue the original task from where you stopped."
local RESUME_HINT = "\n\nAfter the problem clears, continue with task_resume using id %s."
local NO_CHECKPOINT = "No failed task to resume with id %s in this chat."

maki.api.create_autocmd("SessionEnd", {
  callback = function(ev)
    failed[ev.data.session_id] = nil
  end,
})

local description = [[Launch an autonomous subagent to perform tasks independently. Best combined with batch.

Subagent types (set via `subagent_type`):
- `research` (default): Read-only tools. For codebase exploration or gathering context.
- `general`: Full tool access. For delegating implementation work.

Notes:
1. Launch multiple tasks concurrently when possible.
2. The agent's result is not visible to the user. Summarize it in your response.
3. Each task starts fresh. To continue a failed task, use task_resume with the id in its error.
4. Tell it to return concise summaries with file:line refs, not full file contents.
]]

local examples = {
  {
    description = "Find auth middleware",
    prompt = "Search the codebase for authentication middleware. Return file paths and a summary of how auth is implemented.",
    model_tier = "weak",
  },
}

-- Standalone runs render markdown on the Rust side (format = "markdown").
-- This mirrors it for restore, batch children and a row that drew a card.
local function result_body(output, is_error, ctx)
  local tol = ctx:tool_output_lines()
  return ToolView.restore_markdown(output, is_error, {
    max_lines = (tol and tol.task) or DEFAULT_OUTPUT_LINES,
    keep = "head",
    max_line_bytes = output_limits.DEFAULT_MAX_LINE_BYTES,
  })
end

local function run(input, ctx, background, previous, message)
  local prepared, prepare_err = Runner.prepare(input, ctx)
  if prepare_err then
    return { llm_output = prepare_err, is_error = true }
  end

  -- Scratch, so the host never picks this empty card as the row's body when it
  -- looks for one on its own.
  local card = maki.ui.buf({ scratch = true })

  -- Opened before the slot wait, so a moved task waiting for a slot can
  -- already take messages: they ride with its first prompt.
  if previous then
    prepared.options.checkpoint = previous.checkpoint
    prepared.message = message or CONTINUE
    if prepared.capture then
      prepared.capture.value = previous.value
    end
  end
  local sess, sess_err = maki.agent.session(ctx, prepared.options)
  if sess_err then
    return { llm_output = prepared.error_context .. sess_err, is_error = true }
  end
  local sid = ctx:session_id()
  if previous then
    if not failed[sid] or failed[sid][previous.id] ~= previous then
      sess:close()
      return { llm_output = NO_CHECKPOINT:format(previous.id), is_error = true }
    end
    failed[sid][previous.id] = nil
  end
  local function receipt()
    local note = Runner.allow_background and STEER_NOTE or ""
    return string.format(MOVED_RECEIPT, prepared.options.name) .. note
  end

  -- pcall so a raised error cannot leak the permit or the session: left to
  -- the garbage collector it keeps the subagent's event relay alive on an
  -- idle VM.
  local foreground_note, permit
  local run_in_background = Runner.allow_background and background == true
  local ok, out = pcall(function()
    -- A background task moves before it waits for a slot, so a full house
    -- never holds the model's turn. Once moved it still queues for a slot
    -- like any other task. A blocking task only gets its hook once it holds a
    -- slot. Moving fails where background work is off (a zero
    -- --background-timeout), and then the task simply runs blocking.
    if run_in_background then
      ctx:on_background(receipt)
      local moved, move_err = ctx:background()
      if not moved then
        foreground_note = string.format(FOREGROUND_NOTE, tostring(move_err))
      end
    end

    -- Shown only while every slot is taken, moved subagents included.
    permit = Runner.acquire_slot(function()
      card:set_lines(WAIT_FRAME, { head = #WAIT_FRAME })
      ctx:live_buf(card)
    end)
    card:set_lines({})

    if not run_in_background then
      ctx:on_background(receipt)
    end
    if Runner.live then
      ctx:live_buf(card)
    end
    return Runner.run(sess, prepared, card)
  end)

  if ok and out.is_error and sid and not ctx:cancelled() then
    local checkpoint = sess:checkpoint()
    if checkpoint then
      local id = sess:id()
      failed[sid] = failed[sid] or {}
      failed[sid][id] = {
        id = id,
        owner = ctx:task_id(),
        checkpoint = checkpoint,
        input = input,
        value = prepared.capture and prepared.capture.value,
      }
      out.llm_output = out.llm_output .. RESUME_HINT:format(id)
    end
  end
  sess:close(ok and out or { llm_output = tostring(out), is_error = true })
  if permit then
    permit:release()
  end
  if not ok then
    error(out, 0)
  end
  -- A good run hands the row back empty, so it needs a body. A failed one
  -- keeps its card, and the host writes the error under it, so a body would
  -- show that error twice.
  if not out.is_error then
    out.body = result_body(out.llm_output, out.is_error, ctx)
  end
  if foreground_note then
    out.llm_output = foreground_note .. "\n\n" .. out.llm_output
  end
  return out
end

local function header(input)
  return input.description
end

local function restore(_input, output, is_error, ctx)
  return result_body(output, is_error, ctx)
end

maki.api.register_tool({
  name = "task",
  description = description,
  kind = "execute",
  audiences = { "main", "workflow" },
  examples = examples,
  schema = Runner.schema,
  handler = function(input, ctx)
    return run(input, ctx, input.background)
  end,
  header = header,
  restore = restore,
})

maki.api.register_tool({
  name = "task_resume",
  description = "Continue a failed subagent with its original assignment, transcript and tool results. Use the id in its error after the problem clears.",
  kind = "execute",
  audiences = { "main", "workflow" },
  schema = {
    type = "object",
    required = { "id" },
    additionalProperties = false,
    properties = {
      id = { type = "string", description = "Task id from the failure message" },
      message = { type = "string", description = "Optional new instructions" },
      background = Runner.schema.properties.background,
    },
  },
  handler = function(input, ctx)
    local tasks = failed[ctx:session_id()]
    local previous = tasks and tasks[input.id]
    if not previous or previous.owner ~= ctx:task_id() then
      return { llm_output = NO_CHECKPOINT:format(input.id), is_error = true }
    end
    return run(previous.input, ctx, input.background, previous, input.message)
  end,
  header = function(input)
    return input.id
  end,
  restore = restore,
})
