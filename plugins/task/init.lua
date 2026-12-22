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
local STAT_SEP = " · "
-- A task waiting for a slot has no subagent yet, so this is the one frame the
-- plugin draws on the card itself.
local WAIT_MARK = "○ "
local WAIT_TEXT = "waiting for a free subagent slot"
local WAIT_FRAME = { { { WAIT_MARK, "dim" }, { WAIT_TEXT, "dim" } } }
local MOVED_RECEIPT = "Subagent %s"
-- The runtime tail names task_stop beside the id tag; the plugin's own line
-- anchors task_message there, where the model first learns the id.
local STEER_NOTE = ". Message it with task_message while it runs"
local FOREGROUND_NOTE = ToolView.FOREGROUND_LEAD .. "%s). Ran in the foreground.]"

local CONTINUE = "Continue the original task from where you stopped."
local RESUME_HINT = ToolView.RESUME_LEAD
  .. '{"resume":%q,"description":"resume","prompt":"'
  .. CONTINUE
  .. '"}. `prompt` can carry new instructions instead.'
local NO_CHECKPOINT = "No failed task to resume with id %s in this chat."
local SAVED_TRANSCRIPT = "%s.json"
local SAVED_TASK = "%s.task.json"
local UNSAFE_ID_CHARS = "[^%w_%-]"

local description = [[Launch an autonomous subagent to perform tasks independently. Best combined with batch.

Subagent types (set via `subagent_type`):
- `research` (default): Read-only tools. For codebase exploration or gathering context.
- `general`: Full tool access. For delegating implementation work.

Notes:
1. Launch multiple tasks concurrently when possible.
2. The agent's result is not visible to the user. Summarize it in your response.
3. New tasks start fresh. Include any context they need in the prompt.
4. Tell it to return concise summaries with file:line refs, not full file contents.
]]

local examples = {
  {
    description = "Find auth middleware",
    prompt = "Search the codebase for authentication middleware. Return file paths and a summary of how auth is implemented.",
    model_tier = "weak",
  },
}

local function output_lines(ctx)
  local tol = ctx:tool_output_lines()
  return (tol and tol.task) or DEFAULT_OUTPUT_LINES
end

local function counted(count, word)
  return count .. " " .. word .. (count == 1 and "" or "s")
end

local function stats_line(stats)
  local line = { { counted(stats.turns, "turn") .. STAT_SEP .. counted(stats.tool_calls, "call"), "dim" } }
  if stats.failed_tool_calls > 0 then
    line[2] = { STAT_SEP, "dim" }
    line[3] = { stats.failed_tool_calls .. " failed", "tool_error_dim" }
  end
  return line
end

-- Standalone runs render markdown on the Rust side (format = "markdown").
-- This mirrors it for restore, batch children and a row that drew a card.
local function result_body(output, ctx, stats)
  return ToolView.restore_markdown(output, false, {
    max_lines = output_lines(ctx),
    keep = "head",
    max_line_bytes = output_limits.DEFAULT_MAX_LINE_BYTES,
    footer = stats and { stats_line(stats) },
  })
end

-- What the user sees of a failed or stopped run: the card's last {frame}, if
-- it drew one, then the reply without the notes that talk to the model. The
-- user already watched the card run where it ran. The reason goes last, where
-- a batch board looks for a child's newest row. The host writes the whole
-- reply once more under a body that lacks the reply's last line, so the view
-- keeps the tail and never cuts a line short.
local function failure_body(output, ctx, frame)
  local reason, lines = ToolView.task_reply(output)
  while #lines > 0 and not lines[#lines]:find("%S") do
    lines[#lines] = nil
  end
  local buf = maki.ui.buf()
  local view = ToolView.new(buf, {
    max_lines = output_lines(ctx),
    keep = "tail",
  })
  if frame and #frame > 0 then
    view:set_header(frame)
  end
  for _, line in ipairs(lines) do
    view:append(line)
  end
  view:append(reason)
  view:finish()
  buf:on("click", function()
    view:toggle()
  end)
  return buf
end

-- A deploy or a crash can end the process in the middle of a task. So every
-- subagent keeps its conversation and the call that started it in the chat's
-- data dir, and a resume reads only from there, whichever process it runs in.
-- The model picks the id of a resume, so an id must not reach outside the dir.
local function saved_paths(sid, id)
  local dir = sid and maki.session.data_dir({ session = sid })
  if not dir then
    return nil
  end
  local name = id:gsub(UNSAFE_ID_CHARS, "_")
  return {
    dir = dir,
    transcript = maki.fs.joinpath(dir, SAVED_TRANSCRIPT:format(name)),
    task = maki.fs.joinpath(dir, SAVED_TASK:format(name)),
  }
end

local function write_record(saved, record)
  local text, err = maki.json.encode(record)
  if text then
    _, err = maki.fs.mkdir(saved.dir, { parents = true })
  end
  if not err then
    _, err = maki.fs.atomic_write(saved.task, text)
  end
  if err then
    maki.log.warn("task: could not save " .. saved.task .. ": " .. err)
  end
  return not err
end

local function forget_saved(saved)
  for _, path in ipairs({ saved.task, saved.transcript }) do
    local _, err = maki.fs.rm(path, { force = true })
    if err then
      maki.log.warn("task: could not remove " .. path .. ": " .. err)
    end
  end
end

local function load_saved(sid, id)
  local saved = saved_paths(sid, id)
  local text = saved and maki.fs.read(saved.task)
  local record = text and maki.json.decode(text)
  local checkpoint = record and maki.agent.load_checkpoint(saved.transcript)
  if not checkpoint then
    return nil
  end
  return { record = record, checkpoint = checkpoint, saved = saved }
end

local function handler(input, ctx)
  local sid = ctx:session_id()
  local previous
  if input.resume then
    previous = load_saved(sid, input.resume)
    if not previous or previous.record.owner ~= ctx:task_id() then
      return { llm_output = NO_CHECKPOINT:format(input.resume), is_error = true }
    end
    for key in pairs(input) do
      if key ~= "resume" and key ~= "prompt" and key ~= "background" and key ~= "description" then
        return {
          llm_output = "A resumed task only accepts resume, prompt, background and description.",
          is_error = true,
        }
      end
    end
  elseif not input.description or not input.prompt then
    return { llm_output = "A new task requires description and prompt.", is_error = true }
  end
  local task_input = previous and previous.record.input or input
  local prepared, prepare_err = Runner.prepare(task_input, ctx)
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
    prepared.message = (input.prompt and input.prompt ~= "") and input.prompt or CONTINUE
    if prepared.capture then
      prepared.capture.value = previous.record.value
    end
  end
  local sess, sess_err = maki.agent.session(ctx, prepared.options)
  if sess_err then
    return { llm_output = prepared.error_context .. sess_err, is_error = true }
  end
  local id = sess:id()
  local saved = saved_paths(sid, id)
  local record = { owner = ctx:task_id(), input = task_input, value = previous and previous.record.value }
  -- Saved under the new id before the old files go, so a process killed in
  -- between still leaves a copy to resume.
  if saved then
    local _, save_err = sess:save_to(saved.transcript)
    if save_err then
      maki.log.warn("task: could not save " .. saved.transcript .. ": " .. save_err)
    end
    write_record(saved, record)
  end
  if previous then
    -- Two calls can race for one checkpoint. The first whose remove lands
    -- takes it.
    local _, taken_err = maki.fs.rm(previous.saved.task)
    if taken_err then
      sess:close()
      if saved then
        forget_saved(saved)
      end
      return { llm_output = NO_CHECKPOINT:format(input.resume), is_error = true }
    end
    forget_saved(previous.saved)
  end
  local function receipt()
    local note = Runner.allow_background and STEER_NOTE or ""
    return string.format(MOVED_RECEIPT, prepared.options.name) .. note
  end

  -- pcall so a raised error cannot leak the permit or the session: left to
  -- the garbage collector it keeps the subagent's event relay alive on an
  -- idle VM.
  local foreground_note, permit
  local run_in_background = Runner.allow_background and input.background == true
  local ok, out, counts = pcall(function()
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

  local reply = ok and out or { llm_output = tostring(out), is_error = true }
  -- Closing finishes the transcript file, so only now is it known to exist.
  sess:close(reply)
  if permit then
    permit:release()
  end
  if saved then
    -- A cancelled run counts as failed: the host keeps this reply in the
    -- parent's history, so after a restart the model still finds the id here.
    -- A stop was someone's choice, and the model should not undo it.
    local resumable = reply.is_error
      and not ToolView.is_stopped(reply.llm_output)
      and maki.fs.metadata(saved.transcript)
    record.value = prepared.capture and prepared.capture.value
    if resumable and write_record(saved, record) then
      -- First, so the reply's last line is one the failure body shows.
      reply.llm_output = RESUME_HINT:format(id) .. "\n" .. reply.llm_output
    else
      forget_saved(saved)
    end
  end
  if not ok then
    error(reply.llm_output, 0)
  end
  -- The card stays on the row until the reply's body replaces it: a good run
  -- shows its result, a failed one the card's last frame above why it failed.
  if out.is_error then
    out.body = failure_body(out.llm_output, ctx, card:get_lines())
  else
    out.body = result_body(out.llm_output, ctx, counts)
  end
  if foreground_note then
    out.llm_output = foreground_note .. "\n\n" .. out.llm_output
  end
  return out
end

local function header(input)
  return input.description or input.resume
end

local function restore(_input, output, is_error, ctx)
  if is_error then
    -- Older builds put the hint last. The failure body leaves it out, so the
    -- host would print the whole reply again below it. With no body, the
    -- host prints it just once. A split, because an unanchored match for the
    -- last line is quadratic in its length and can stall the shared VM.
    local lines = maki.split(output, "\n")
    for i = #lines, 1, -1 do
      if lines[i]:find("%S") then
        if lines[i]:sub(1, #ToolView.RESUME_LEAD) == ToolView.RESUME_LEAD then
          return nil
        end
        break
      end
    end
    return failure_body(output, ctx)
  end
  return result_body(output, ctx)
end

maki.api.register_tool({
  name = "task",
  description = description,
  kind = "execute",
  audiences = { "main", "workflow" },
  examples = examples,
  schema = Runner.schema,
  handler = handler,
  header = header,
  restore = restore,
})
