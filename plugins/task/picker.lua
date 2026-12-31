-- The /tasks picker: the focused session's activity — its subagents and the
-- command jobs a plugin left in it, running ones first. Ctrl+R filters the
-- jobs down to the running ones.
-- The tool in init.lua spawns the subagents, this file only shows both.
--
-- The host keeps the transcripts, so there is no task state here. Every
-- refresh rebuilds the rows from maki.task.list() and maki.fn.joblist(), and
-- previewing is just maki.task.focus() with a restore on cancel.

local TextInput = require("@maki/text_input")
local ListPicker = require("@maki/list_picker")
local ListNav = require("@maki/list_nav")
local Rows = require("picker_rows")

local TITLE = " Tasks "
local FILTER_PREFIX = "❯ "
local TICK_MS = 100
-- A placeholder frame. The host swaps "spinner:*" spans for the live one, so
-- running rows spin without this plugin redrawing.
local RUNNING_ICON = "· "
local MAIN_ICON = "● "
-- The footer counts never animate, so they get a real bullet.
local RUNNING_COUNT_ICON = "● "
local JOB_COUNT_ICON = "▶ "
-- The same glyphs as a tool row, so a task reads the same here and on its card.
local FINISHED_ICON = "● "
local IDLE_ICON = "○ "
local RUNNING = { RUNNING_ICON, "spinner", true }
local DONE = { FINISHED_ICON, "tool_success" }
local FAILED = { FINISHED_ICON, "tool_error" }
local CANCELLED = { FINISHED_ICON, "tool_cancelled" }
local NO_MATCHES_HINT = "  No matches"
local CONFIRM_HINT = "  Ctrl+D again to delete"
local STOP_PARENT_HINT_FMT = "  Ctrl+S again to stop all of %s"
local MAIN_TASK_ID = "main"
local FOOTER_KEYS =
  { { "Enter", "open" }, { "Ctrl+S", "stop" }, { "Ctrl+D", "delete" }, { "Ctrl+R", "jobs" }, { "Esc", "cancel" } }
local HINT_KEY = "Ctrl+X"
-- One level in, for a subagent listed under the task that started it.
local NESTED_INDENT = "  "
-- The main chat has no status, so it falls through to MAIN.
local ICONS = {
  working = RUNNING,
  done = DONE,
  error = FAILED,
  cancelled = CANCELLED,
  idle = { IDLE_ICON, "dim" },
}
local MAIN = { MAIN_ICON, "accent" }

-- The newest open wins: it closes the picker before it and puts its own board
-- here. So whoever waited for the host checks that the board is still its own
-- before it goes on.
local board = nil

local function dispw(s)
  return utf8.len(s) or #s
end

-- The input area advertises the picker key while subagents are still working,
-- and drops the hint once the last one finishes. maki.task.list() suspends and
-- autocmd callbacks cannot, so the round-trip runs off to the side. The event
-- can be about a session in another tab, so the list says whose hint it is.
local function refresh_hint()
  maki.async.run(function()
    local tasks = maki.task.list()
    local main = tasks and tasks[1]
    if not main then
      return
    end
    local opts = { session = main.session }
    local n = Rows.working(tasks)
    if n == 0 then
      maki.ui.set_status_hint(nil, opts)
    else
      maki.ui.set_status_hint({
        { string.format(" %d %s ", n, n == 1 and "task" or "tasks"), "foreground" },
        { HINT_KEY, "keybind_key" },
        { " ", "" },
      }, opts)
    end
  end)
end

local function icon_of(row)
  if row.task then
    return ICONS[row.task.status] or MAIN
  end
  local job = row.job
  if job.status == "running" then
    return RUNNING
  elseif job.exit_code == 0 then
    return DONE
  elseif job.exit_code == -1 then
    return CANCELLED
  end
  return FAILED
end

-- The counts describe the rows on screen, so a filter that hides half the list
-- has to retally them.
local function update_footer(counts)
  local footer = {}
  if counts.running > 0 then
    footer[#footer + 1] = { RUNNING_COUNT_ICON .. counts.running, "running" }
  end
  if counts.jobs > 0 then
    footer[#footer + 1] = { JOB_COUNT_ICON .. counts.jobs, "dim" }
  end
  if counts.finished > 0 then
    footer[#footer + 1] = { tostring(counts.finished), "finished" }
  end
  for _, key in ipairs(FOOTER_KEYS) do
    local desc = key[2]
    if key[1] == "Ctrl+R" then
      desc = board.running_only and "all jobs" or "running only"
    end
    footer[#footer + 1] = { key[1], desc }
  end
  board.win:set_config({ footer = footer })
end

-- The cursor follows its task while the task is still listed, and otherwise
-- falls to whatever row took over the old position.
local function rebuild()
  local previous = Rows.index_of(board.rows, board.sel_id) or 1
  local built = Rows.build(board.tasks, board.jobs, board.input:value(), { running_only = board.running_only })
  board.rows = built.rows
  local idx = Rows.index_of(board.rows, board.sel_id) or math.min(previous, math.max(#board.rows, 1))
  board.sel_id = board.rows[idx] and Rows.row_id(board.rows[idx]) or nil
  update_footer(built.sections)
end

local function render()
  board.drawn_at = os.time()
  board.header = {}
  ListPicker.render_header(board.win, board.header, board.input, FILTER_PREFIX, board.width - 4)
  -- `table.unpack` has an argument limit, and a long pasted query can wrap
  -- into more lines than that.
  local lines = table.move(board.header, 1, #board.header, 1, {})
  local cursor_line = #lines
  local words = ListPicker.split_words(board.input:value())
  -- Over every task, not the filtered rows, so columns hold still while a
  -- query is typed.
  local columns = Rows.columns(board.tasks, board.drawn_at, maki.ui.humantime)
  for _, row in ipairs(board.rows) do
    if row.section then
      lines[#lines + 1] = { { "  " .. row.section, "keybind_section" } }
    end
    local selected = Rows.row_id(row) == board.sel_id
    local base = selected and "selected" or "item"
    local icon, icon_style, spinning = table.unpack(icon_of(row))
    if selected then
      icon_style = "selected"
    end
    -- Prefixed after the selection style so a running row keeps spinning on
    -- the selection background.
    if spinning then
      icon_style = "spinner:" .. icon_style
    end
    local indent = row.depth and NESTED_INDENT or ""
    local line = { { "  " .. indent, base }, { icon, icon_style } }
    local task = row.task
    local hint = selected and task and board.confirm and board.confirm.id == task.id and board.confirm.hint or ""
    -- A bash task is named after its command, which can run for hundreds of
    -- columns. The name gives way first, so the owner on the right stays in
    -- view.
    local name = Rows.row_name(row)
    local fixed = 2 + dispw(indent) + dispw(icon) + dispw(hint)
    local owner = task and Rows.trailer(task, board.drawn_at, 0, maki.ui.humantime, columns) or ""
    local match_style = selected and "match_selected" or "match"
    local spans = ListPicker.highlight_spans(name, words, base, match_style)
    local name_width = 0
    for _, span in ipairs(ListPicker.clamp_parts(spans, board.width - fixed - dispw(owner))) do
      line[#line + 1] = span
      name_width = name_width + dispw(span[1])
    end
    if hint ~= "" then
      line[#line + 1] = { hint, "match_selected" }
    end
    -- Rows with nothing on the right would otherwise end short of the border
    -- and read as padding on one side only, so the bar runs the full width.
    local room = board.width - fixed - name_width
    local trailer = task and Rows.trailer(task, board.drawn_at, room, maki.ui.humantime, columns) or ""
    local trail = room - dispw(trailer)
    if trail > 0 then
      line[#line + 1] = { string.rep(" ", trail), base }
    end
    if trailer ~= "" then
      line[#line + 1] = { trailer, selected and "selected" or "dim" }
    end
    lines[#lines + 1] = line
    if selected then
      cursor_line = #lines
    end
  end
  if #lines == #board.header then
    lines[#lines + 1] = { { NO_MATCHES_HINT, "dim" } }
  end
  board.buf:set_lines(lines)
  board.win:set_cursor(cursor_line)
end

-- The host round-trips. `list()` and `current()` suspend this coroutine and the
-- picker can close while it waits, so bail out unless this board is still the
-- current one.
local function refresh()
  local this_board = board
  local tasks, err = maki.task.list()
  if board ~= this_board then
    return
  end
  if err then
    maki.ui.flash(err)
    return
  end
  -- Session jobs belong to the plugin that started them, but a shared one is
  -- listed here too, so a monitor shows up and can be stopped from this list.
  local jobs
  local session, session_err = maki.session.current()
  if board ~= this_board then
    return
  end
  if session_err then
    maki.ui.flash(session_err)
  else
    board.session = session
    local listed, jobs_err = maki.fn.joblist(session)
    if jobs_err then
      maki.ui.flash(jobs_err)
    else
      jobs = listed
    end
  end
  board.tasks = tasks
  board.jobs = jobs or {}
  rebuild()
  render()
end

-- The only exit. Unless the user committed, it puts back whatever was on screen
-- before the picker opened, so a cancelled preview never sticks.
local function finish(commit)
  local closing = board
  if not closing then
    return
  end
  board = nil
  if not commit and closing.origin_id then
    local _ = maki.task.focus(closing.origin_id)
  end
  closing.win:close()
end

local function page_size()
  return math.max(board.height - #board.header - 1, 1)
end

-- Previewing is a real focus, so the transcript behind the float is the one the
-- host already draws. Render first for an instant cursor and let the host catch
-- up next frame.
local function preview(idx)
  board.confirm = nil
  local row = board.rows[idx]
  board.sel_id = Rows.row_id(row)
  render()
  -- A job is a process, not a transcript: there is nothing to preview.
  if not row.task then
    return
  end
  local _, err = maki.task.focus(board.sel_id)
  if err then
    maki.ui.flash(err)
  end
end

local function navigate(key)
  local cursor = Rows.index_of(board.rows, board.sel_id) or 1
  return ListNav.handle_key(key, cursor, { count = #board.rows, page = page_size() }, preview)
end

local function open_selected()
  if not board.sel_id then
    return
  end
  local idx = Rows.index_of(board.rows, board.sel_id)
  if not idx then
    return
  end
  local row = board.rows[idx]
  if not row.task then
    maki.ui.flash("a job has no transcript to open")
    return
  end
  local this_board = board
  local _, err = maki.task.focus(board.sel_id)
  if err then
    maki.ui.flash(err)
    return
  end
  if board == this_board then
    finish(true)
  end
end

-- A key that asks first goes ahead on its second press on the same row.
local function confirmed(task, hint)
  if board.confirm and board.confirm.id == task.id and board.confirm.hint == hint then
    board.confirm = nil
    return true
  end
  board.confirm = { id = task.id, hint = hint }
  render()
  return false
end

-- Ctrl+S asks first only when it would stop more than the row, which is
-- when the row is a part of a running call. A task stops through the host, a
-- job through its own handle. A shared job from another plugin is the case
-- this list exists for.
local function stop_selected()
  local idx = Rows.index_of(board.rows, board.sel_id)
  if not idx then
    return
  end
  local row = board.rows[idx]
  if row.task then
    local parent = Rows.stopped_parent(row.task, board.tasks)
    if parent and not confirmed(row.task, STOP_PARENT_HINT_FMT:format(parent.name)) then
      return
    end
  end
  board.confirm = nil
  if row.job then
    if row.job.status ~= "running" then
      maki.ui.flash("job " .. tostring(row.job.id) .. " already exited")
      return
    end
    -- jobstop raises instead of answering with an error slot. Naming the
    -- session keeps the stop to the jobs this list could see.
    local ok, stop_err = pcall(maki.fn.jobstop, row.job.id, board.session)
    if not ok then
      maki.ui.flash(tostring(stop_err))
      return
    end
    refresh()
    return
  end
  local task = row.task
  local this_board = board
  local _, err = maki.task.stop(task.id, { session = task.session })
  if board ~= this_board then
    return
  end
  if err then
    maki.ui.flash(err)
  end
  refresh()
end

-- Ctrl+D asks first and deletes on the second press. A row that can never go
-- (main, or a task still running) skips the question and goes straight to the
-- host, which owns the refusal and its wording, so we only flash what it says.
--
-- remove() and refresh() both suspend and the picker can close meanwhile, so
-- the board is checked after each. sel_id survives the refresh on purpose:
-- rebuild() then seats the cursor on the row that slid into the deleted one's
-- place, and we focus that row so the preview follows the cursor.
local function delete_selected()
  local idx = Rows.index_of(board.rows, board.sel_id)
  if not idx then
    return
  end
  local task = board.rows[idx].task
  if not task then
    return
  end
  if Rows.deletable(task) and not confirmed(task, CONFIRM_HINT) then
    return
  end
  board.confirm = nil
  local this_board = board
  local _, err = maki.task.remove(task.id)
  if board ~= this_board then
    return
  end
  if err then
    maki.ui.flash(err)
    render()
    return
  end
  if board.origin_id == task.id then
    board.origin_id = MAIN_TASK_ID
  end
  refresh()
  if board == this_board and board.sel_id then
    local landed = board.rows[Rows.index_of(board.rows, board.sel_id)]
    if not landed or not landed.task then
      return
    end
    local _, focus_err = maki.task.focus(board.sel_id)
    if focus_err then
      maki.ui.flash(focus_err)
    end
  end
end

local function handle_key(key)
  if key == "<C-c>" or key == "<C-x>" then
    finish(false)
  elseif key == "<Esc>" then
    if board.confirm then
      board.confirm = nil
      render()
    elseif board.input:is_empty() then
      finish(false)
    else
      board.input:clear()
      rebuild()
      render()
    end
  elseif key == "<CR>" then
    open_selected()
  elseif key == "<C-d>" then
    delete_selected()
  elseif key == "<C-s>" then
    stop_selected()
  elseif key == "<C-r>" then
    board.running_only = not board.running_only
    rebuild()
    render()
  elseif not navigate(key) and board.input:handle_key(key) ~= TextInput.Result.IGNORED then
    board.confirm = nil
    rebuild()
    render()
  end
end

local function browse()
  local this_board = board
  refresh()
  if board ~= this_board then
    return
  end
  for _, task in ipairs(board.tasks) do
    if task.focused then
      board.origin_id, board.sel_id = task.id, task.id
    end
  end
  render()

  while board == this_board do
    local ev = board.win:recv(TICK_MS)
    -- A key can still be on its way to a picker that was just replaced.
    if board ~= this_board then
      return
    end
    if not ev or ev.type == "close" then
      -- The window is already gone, so there is nothing to restore into.
      finish(true)
    elseif ev.type == "timeout" then
      if board.expired then
        -- The session changed under us and its ids mean nothing here now.
        finish(true)
      elseif board.dirty or (Rows.has_clock(board.tasks) and os.time() ~= board.drawn_at) then
        -- A running clock ticks once a second, and the refresh brings the
        -- cost a turn added since.
        board.dirty = false
        refresh()
      end
    elseif ev.type == "key" then
      handle_key(ev.key)
    elseif ev.type == "paste" then
      board.input:insert_text(ev.text)
      rebuild()
      render()
    elseif ev.type == "resize" then
      board.width = ev.width
      board.height = ev.height
      render()
    end
  end
end

local function open()
  -- No restore: the preview on screen may be in another tab by now.
  if board then
    finish(true)
  end
  local buf = maki.ui.buf()
  local win = maki.ui.open_win(buf, {
    title = TITLE,
    width = "70%",
    height = "70%",
    border = "rounded",
    focus = true,
    footer = FOOTER_KEYS,
  })
  board = {
    win = win,
    buf = buf,
    width = win.width,
    height = win.height,
    input = TextInput.new(),
    -- The jobs section lists every job by default; Ctrl+R filters to running.
    running_only = false,
    -- The query block as render() last drew it. Only render() knows how tall
    -- it ended up once it wrapped, and page_size() reads it back.
    header = {},
    tasks = {},
    jobs = {},
    rows = {},
  }
  -- Without this an error leaves a frozen float behind. By the time the error
  -- lands our board may be closed already, or replaced by a newer `/tasks`, so
  -- we only close our own.
  local this_board = board
  local ok, err = pcall(browse)
  if not ok then
    if board == this_board then
      finish(false)
    end
    error(err, 0)
  end
end

-- Autocmds run synchronously while a refresh needs an async round-trip, so both
-- handlers only raise a flag and let the recv tick do the work. `JobStart` and
-- `JobExit` reach every plugin, which is how a job another plugin started and
-- shared reaches this list.
maki.api.create_autocmd({ "TaskStatusChanged", "SessionStatusChanged", "JobStart", "JobExit" }, {
  callback = function()
    if board then
      board.dirty = true
    end
  end,
})

-- The picker only ever shows the focused session, so a session switch closes it
-- instead of leaving ids from elsewhere on screen.
maki.api.create_autocmd("SessionFocusChanged", {
  callback = function()
    if board then
      board.expired = true
    end
  end,
})

-- Every way the subagent count of the focused session can change.
maki.api.create_autocmd({ "TaskStatusChanged", "SessionFocusChanged", "SessionReset" }, {
  callback = refresh_hint,
})

maki.api.register_command({
  name = "/tasks",
  description = "Browse and search tasks",
  handler = open,
})

maki.keymap.set({ "n", "i" }, "<C-x>", open, { desc = "Open tasks" })
