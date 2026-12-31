local ToolView = require("@maki/tool_view")

local TOOL = "todo_write"
local MAIN_TASK = "main"
-- The panel already shows the live list, so the chat keeps each call folded to
-- its header until clicked.
local BODY_VIEW = { max_lines = 0, keep = "head" }

-- `sessions[session_id]`, one per session that wrote todos or took focus:
--   lists[task_id]  the latest list of each task. A subagent shares its
--                   session id with the parent, only the task id tells them apart
--   task            the task whose chat the session's tab shows
--   hidden          Ctrl+T hid the panel, until toggled again
--   is_loaded       the transcript was asked for a list from before a restart
--   buf, win        the session's own panel, which lives in its tab
local sessions = {}

local STATUS_MARKERS = {
  completed = { "[✓]", "todo_completed" },
  in_progress = { "[•]", "todo_in_progress" },
  pending = { "[ ]", "todo_pending" },
  cancelled = { "[x]", "todo_cancelled" },
}

-- What the model may send in place of a status.
local STATUS_ALIASES = { done = "completed" }

-- The model only sees llm_output; the list itself stays in the chat body.
local SUMMARY_STATUSES = {
  { key = "completed", label = "completed" },
  { key = "in_progress", label = "in progress" },
  { key = "pending", label = "pending" },
  { key = "cancelled", label = "cancelled" },
}

local DESCRIPTION = [[Create or update a structured todo list to track tasks.

**Use after EACH completed step!**

- Send the complete list each time (replace-all semantics).
- Use ONLY for multi-step work (3+ steps).
- Skip for trivial tasks.]]

local function state_of(sid)
  sessions[sid] = sessions[sid] or { lists = {}, task = MAIN_TASK }
  return sessions[sid]
end

local function shown_items(s)
  return s.lists[s.task] or {}
end

local function count_done(items)
  local n = 0
  for _, item in ipairs(items) do
    if item.status == "completed" then
      n = n + 1
    end
  end
  return n
end

-- A list is finished when no item is pending or in progress, so completed and
-- cancelled items count as done. An empty list is not finished.
local function is_finished(items)
  if #items == 0 then
    return false
  end
  for _, item in ipairs(items) do
    if item.status == "pending" or item.status == "in_progress" then
      return false
    end
  end
  return true
end

-- `todos` as the handler gets them, nil when the schema refuses them. The
-- transcript has each call as the model wrote it, refused ones too.
local function accepted(todos)
  if type(todos) ~= "table" then
    return nil
  end
  local items = {}
  for i, todo in ipairs(todos) do
    local status = type(todo) == "table" and (STATUS_ALIASES[todo.status] or todo.status)
    if not STATUS_MARKERS[status] or type(todo.content) ~= "string" then
      return nil
    end
    items[i] = { content = todo.content, status = status }
  end
  return items
end

-- The list a call of `tool` wrote, or nil. In a batch the input of a call is
-- in a table of its own or beside the name, and GPT models prefix the name.
local function written_by(tool, input)
  if type(input) ~= "table" then
    return nil
  end
  if tool == TOOL then
    return accepted(input.todos)
  end
  if tool ~= "batch" or type(input.tool_calls) ~= "table" then
    return nil
  end
  for i = #input.tool_calls, 1, -1 do
    local call = input.tool_calls[i]
    if type(call) == "table" and tostring(call.tool):gsub("^functions%.", "") == TOOL then
      local nested = type(call.parameters) == "table" and call.parameters.todos
      local items = accepted(nested or call.todos)
      if items then
        return items
      end
    end
  end
  return nil
end

local function newest_list(messages)
  for m = #messages, 1, -1 do
    local content = messages[m].content
    for b = #content, 1, -1 do
      local block = content[b]
      local items = block.type == "tool_use" and written_by(block.name, block.input)
      if items then
        return items
      end
    end
  end
  return nil
end

-- A compaction replaces the calls with a summary but not the list on screen,
-- so the window it sealed counts too. Only the last one, or a session that
-- never wrote todos would read all of its archives. What a rewind cut is gone.
local function list_in_transcript(sid)
  for _, window in ipairs(maki.session.windows({ session = sid }) or {}) do
    if window.kind == "current" or window.kind == "compaction" then
      local messages = maki.session.messages({ session = sid, window = window.id })
      local items = newest_list(messages or {})
      if items or window.kind == "compaction" then
        return items
      end
    end
  end
  return nil
end

-- Reading takes a moment, and a list written meanwhile is the newer one. A
-- finished list stays away, since the turn it belonged to is over.
local function load_list(sid)
  local items = list_in_transcript(sid)
  local lists = state_of(sid).lists
  if items and not is_finished(items) and not lists[MAIN_TASK] then
    lists[MAIN_TASK] = items
  end
end

local function build_lines(items)
  local lines = {}
  for _, item in ipairs(items) do
    local marker = STATUS_MARKERS[item.status] or STATUS_MARKERS.pending
    lines[#lines + 1] = {
      { marker[1] .. " " .. item.content, marker[2] },
    }
  end
  return lines
end

local function summary(items)
  local counts = {}
  for _, item in ipairs(items) do
    counts[item.status] = (counts[item.status] or 0) + 1
  end
  local parts = {}
  for _, status in ipairs(SUMMARY_STATUSES) do
    local n = counts[status.key]
    if n then
      parts[#parts + 1] = string.format("%d %s", n, status.label)
    end
  end
  return "Todos updated: " .. table.concat(parts, ", ")
end

-- Shared by handler and restore, so a call looks the same live and reloaded,
-- and the UI's recorded clicks replay onto the same toggle.
local function list_body(items)
  return ToolView.restore_lines(build_lines(items), BODY_VIEW)
end

-- A plain buf made during a tool call becomes that call's chat body, and it
-- would mirror every later list from then on. A scratch buf stays ours.
local function open_panel(sid)
  local buf = maki.ui.buf({ scratch = true })
  local win = maki.ui.open_win(buf, {
    split = "panel",
    height = 4,
    order = 10,
    title = " Todos ",
    border = "rounded",
    focus = false,
    visible = false,
    session = sid,
    footer = {
      { "Ctrl+T", "to hide" },
    },
  })
  return buf, win
end

local function collapsed_hint(items)
  return {
    { string.format(" %d/%d ", count_done(items), #items), "foreground" },
    { "Ctrl+T", "keybind_key" },
    { " ", "" },
  }
end

-- The one place that draws a session. The panel shows the list, and while
-- Ctrl+T hides it the hint shows the count instead. Both live in the
-- session's tab, so a background session keeps them up to date and they are
-- right when you switch back. A hidden window still counts as open, so an
-- "open it unless it is" shortcut would keep the panel hidden for good.
local function sync(sid)
  local s = state_of(sid)
  local items = shown_items(s)
  local opts = { session = sid }
  if #items == 0 then
    if s.win then
      s.win:hide()
    end
    maki.ui.set_status_hint(nil, opts)
    return
  end
  if not (s.win and s.win:is_open()) then
    s.buf, s.win = open_panel(sid)
  end
  s.buf:set_lines(build_lines(items))
  s.win:set_config({ height = #items + 2 })
  if s.hidden then
    s.win:hide()
    maki.ui.set_status_hint(collapsed_hint(items), opts)
  else
    s.win:show()
    maki.ui.set_status_hint(nil, opts)
  end
end

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Use todo_write for multi-step tasks (3+ steps); update **after EACH step** (done + next in_progress), never batched at the end.",
})

maki.api.register_tool({
  name = TOOL,
  description = DESCRIPTION,
  schema = {
    type = "object",
    required = { "todos" },
    properties = {
      {
        name = "todos",
        type = "array",
        description = "The updated todo list",
        items = {
          type = "object",
          required = { "content", "status" },
          properties = {
            { name = "content", type = "string", description = "Task description" },
            {
              name = "status",
              type = "string",
              enum = { "pending", "in_progress", "completed", "cancelled" },
              value_alias = STATUS_ALIASES,
            },
            { name = "priority", type = "string", enum = { "high", "medium", "low" } },
          },
        },
      },
    },
  },
  audiences = { "main", "research_sub", "general_sub" },
  permission = {},

  header = function(input)
    return string.format("%d todos", #(input.todos or {}))
  end,

  -- A session that opens restores every call it ever made, so this only draws
  -- the call's list into the chat. Which of them goes into the panel is up to
  -- `load_list`. A failed call renders the same, since the input is intact.
  restore = function(input)
    local items = input.todos or {}
    if #items == 0 then
      return nil
    end
    return list_body(items)
  end,

  -- Without a session there is no tab to put a panel in.
  handler = function(input, ctx)
    local items = input.todos or {}
    local sid, task = ctx:session_id(), ctx:task_id()
    if sid then
      local s = state_of(sid)
      s.lists[task] = items
      if task == s.task then
        sync(sid)
      end
    end
    if #items == 0 then
      return "Todos cleared"
    end
    return { llm_output = summary(items), body = list_body(items) }
  end,
})

-- Answers whether there was a panel to toggle, so a key that tries several
-- actions can fall through to the next one. A key says which session it was
-- pressed in. An action gets no event, so it acts on the session on screen.
local function toggle(ev)
  local sid = ev and ev.session_id or maki.session.current()
  local s = sessions[sid]
  if not s or #shown_items(s) == 0 then
    return false
  end
  s.hidden = not s.hidden
  sync(sid)
  return true
end

maki.keymap.set({ "n", "i" }, "<C-t>", toggle, { desc = "Toggle todo panel" })

-- A user's init.lua cannot reach the local above, so this action is the only
-- way to bind the panel to another key.
maki.api.register_action("toggle", toggle, { capability = {} })

-- A turn ending does not mean the plan is done. The model may stop mid-plan to
-- report and wait for input, and cancelling, interrupting or moving to the
-- background ends the turn too. So every list is retired only on a normally
-- finished turn, and only once nothing is left to do on it.
maki.api.create_autocmd("TurnEnd", {
  callback = function(ev)
    if ev.data.reason ~= "finished" then
      return
    end
    local s = sessions[ev.data.session_id]
    if not s then
      return
    end
    for task, items in pairs(s.lists) do
      if is_finished(items) then
        s.lists[task] = nil
      end
    end
    sync(ev.data.session_id)
  end,
})

-- The host already closes the panel and drops the hint when a session leaves
-- its tab, so forgetting the state is all that is left to do.
maki.api.create_autocmd("SessionEnd", {
  callback = function(ev)
    sessions[ev.data.session_id] = nil
  end,
})

-- Each tab has its own panel, so all we track per tab is whose chat it shows.
maki.api.create_autocmd("TaskFocusChanged", {
  callback = function(ev)
    local sid = ev.data.session_id
    local s = state_of(sid)
    s.task = ev.data.id
    sync(sid)
    if not s.is_loaded then
      s.is_loaded = true
      load_list(sid)
      sync(sid)
    end
  end,
})

-- The rewind may have cut the call that wrote the list, and then the one
-- before it counts again.
maki.api.create_autocmd("SessionRewound", {
  callback = function(ev)
    local sid = ev.data.session_id
    local s = sessions[sid]
    if s then
      s.lists[MAIN_TASK] = nil
      load_list(sid)
      sync(sid)
    end
  end,
})
