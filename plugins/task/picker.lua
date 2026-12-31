-- The /tasks picker: the focused session's activity — its subagents and the
-- command jobs a plugin left in it, running ones first. Ctrl+R filters the
-- jobs down to the running ones.
-- The tool in init.lua spawns the subagents, this file only shows both.
--
-- The host keeps the transcripts, so there is no task state here. Every
-- refresh rebuilds the rows from maki.task.list() and maki.fn.joblist(), and
-- previewing is just maki.task.focus() with a restore on cancel.

local ListPicker = require("@maki/list_picker")
local Rows = require("picker_rows")

local TITLE = " Tasks "
-- The footer counts never animate, so they get a real bullet.
local RUNNING_COUNT_ICON = "● "
local JOB_COUNT_ICON = "▶ "
-- A placeholder frame. The UI swaps "spinner:*" spans for the live one, so
-- running rows spin without this plugin redrawing.
local RUNNING = { "· ", "spinner:spinner" }
-- The same glyphs as a tool row, so a task reads the same here and on its card.
local DONE = { "● ", "tool_success" }
local FAILED = { "● ", "tool_error" }
local CANCELLED = { "● ", "tool_cancelled" }
-- The main chat has no status, so it falls through to MAIN.
local MAIN = { "● ", "accent" }
local ICONS = {
  working = RUNNING,
  done = DONE,
  error = FAILED,
  cancelled = CANCELLED,
  idle = { "○ ", "dim" },
}
local CONFIRM_HINT = "Ctrl+D again to delete"
local STOP_PARENT_HINT_FMT = "Ctrl+S again to stop all of %s"
local MAIN_TASK_ID = "main"
local HINT_KEY = "Ctrl+X"

-- Counts what made an open list out of date. Autocmds cannot wait for the
-- host, so a list compares this with what it last saw on its next tick.
local changes = 0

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

local function footer_of(counts, running_only)
  local footer = {}
  if counts.running > 0 then
    footer[#footer + 1] = { RUNNING_COUNT_ICON .. counts.running, "running" }
  end
  if counts.jobs > 0 then
    footer[#footer + 1] = { JOB_COUNT_ICON .. counts.jobs, "jobs" }
  end
  if counts.finished > 0 then
    footer[#footer + 1] = { tostring(counts.finished), "finished" }
  end
  local keys = {
    { "Enter", "open" },
    { "Ctrl+S", "stop" },
    { "Ctrl+D", "delete" },
    { "Ctrl+R", running_only and "all jobs" or "running only" },
    { "Esc", "cancel" },
  }
  return table.move(keys, 1, #keys, #footer + 1, footer)
end

local function open()
  local tasks, jobs, session = {}, {}, nil
  local running_only, expired = false, false
  local seen, drawn_at
  -- The task on screen before the list opened, and the one there now.
  local origin, shown

  local function fetch()
    seen = changes
    local listed, err = maki.task.list()
    if err then
      maki.ui.flash(err)
      return
    end
    tasks, jobs = listed, {}
    local current, session_err = maki.session.current()
    if session_err then
      maki.ui.flash(session_err)
      return
    end
    -- The session changed under the list, whose ids mean nothing there.
    expired = session ~= nil and session ~= current
    session = current
    -- Session jobs belong to the plugin that started them, but a shared one is
    -- listed here too, so a monitor shows up and can be stopped from this list.
    local session_jobs, jobs_err = maki.fn.joblist(session)
    if jobs_err then
      maki.ui.flash(jobs_err)
    else
      jobs = session_jobs
    end
  end

  local function view()
    drawn_at = os.time()
    local built = Rows.build(tasks, jobs, running_only)
    local columns = Rows.columns(tasks, drawn_at, maki.ui.humantime)
    for _, row in ipairs(built.rows) do
      row.icon = { icon_of(row) }
      row.detail = row.task and Rows.detail(row.task, drawn_at, maki.ui.humantime, columns)
    end
    return { items = built.rows, footer = footer_of(built.counts, running_only) }
  end

  local function refresh(pick)
    fetch()
    if expired then
      pick:close()
    else
      pick:set(view())
    end
  end

  -- Previewing is a real focus, so the transcript behind the list is the one
  -- the UI already draws. A job is a process and has none.
  local function show(row)
    if not row.task then
      return
    end
    local _, err = maki.task.focus(row.task.id)
    if err then
      maki.ui.flash(err)
    else
      shown = row.task.id
    end
  end

  -- A task stops through the host, a job through its own handle. A shared job
  -- from another plugin is the case this list exists for.
  local function stop(row, pick)
    if not row then
      return
    end
    local job, task = row.job, row.task
    if job and job.status ~= "running" then
      maki.ui.flash("job " .. tostring(job.id) .. " already exited")
      return
    end
    local err = nil
    if job then
      -- jobstop raises instead of answering with an error slot. Naming the
      -- session keeps the stop to the jobs this list could see.
      local ok, job_err = pcall(maki.fn.jobstop, job.id, session)
      err = not ok and tostring(job_err) or nil
    else
      local _, task_err = maki.task.stop(task.id, { session = task.session })
      err = task_err
    end
    if err then
      maki.ui.flash(err)
    end
    refresh(pick)
  end

  -- The host owns the refusal of a row that can never go, like main or a
  -- running task, and its wording. The preview follows the cursor to the row
  -- that slides into the place of the deleted one.
  local function delete(row, pick)
    local task = row and row.task
    if not task then
      return
    end
    local _, err = maki.task.remove(task.id)
    if err then
      maki.ui.flash(err)
      return
    end
    if origin == task.id then
      origin = MAIN_TASK_ID
    end
    if shown == task.id then
      shown = nil
    end
    refresh(pick)
  end

  fetch()
  local first = view()
  local cursor = nil
  for i, row in ipairs(first.items) do
    if row.task and row.task.focused then
      cursor, origin, shown = i, row.task.id, row.task.id
    end
  end

  local picked = ListPicker.open(first.items, {
    title = TITLE,
    footer = first.footer,
    cursor = cursor,
    key = Rows.row_id,
    action_keys = { "<C-x>" },
    live_keys = {
      ["<C-r>"] = function(_, pick)
        running_only = not running_only
        pick:set(view())
      end,
      ["<C-s>"] = {
        -- Asks only when it would stop more than the row, which is when the
        -- row is a part of a running call.
        confirm = function(row)
          local parent = row.task and Rows.stopped_parent(row.task, tasks)
          return parent and STOP_PARENT_HINT_FMT:format(parent.name)
        end,
        run = stop,
      },
      ["<C-d>"] = {
        confirm = function(row)
          return row.task and Rows.deletable(row.task) and CONFIRM_HINT
        end,
        run = delete,
      },
    },
    on_move = show,
    tick = function(pick)
      -- A running clock ticks once a second, and the refresh brings the cost a
      -- turn added since.
      if seen ~= changes or (Rows.has_clock(tasks) and os.time() ~= drawn_at) then
        refresh(pick)
      end
    end,
  })

  if picked.type == "choice" then
    show(picked.item)
  elseif origin and origin ~= shown and not expired then
    local _ = maki.task.focus(origin)
  end
end

-- `JobStart` and `JobExit` reach every plugin, which is how a job another
-- plugin started and shared reaches this list.
maki.api.create_autocmd({ "TaskStatusChanged", "SessionStatusChanged", "SessionFocusChanged", "JobStart", "JobExit" }, {
  callback = function()
    changes = changes + 1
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
