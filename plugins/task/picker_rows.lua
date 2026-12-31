-- Row building for the /tasks picker in picker.lua: ordering, sections and
-- columns, with no host calls and no globals. Every refresh throws the old
-- rows away and builds them again, so nothing here can drift from the host
-- list.

local RUNNING_SECTION = "Running"
local JOBS_SECTION = "Jobs"
local FINISHED_SECTION = "Finished"
local NO_TRANSCRIPT = "a job has no transcript to open"
local COST_FMT = "$%.3f"
local COL_GAP = "  "

local M = {}

-- An idle plugin task is waiting for its next prompt, not finished.
local function alive(status)
  return status == "working" or status == "idle"
end

local function index_by_id(tasks)
  local by_id = {}
  for _, task in ipairs(tasks) do
    by_id[task.id] = task
  end
  return by_id
end

-- A subagent started by a moved `batch` sits under the batch. When the batch
-- is not listed, because it never moved or was deleted, the subagent stands
-- on its own. A wrapper hides itself, so its children stand alone too.
local function listed_parent(task, by_id)
  local parent = task.parent and by_id[task.parent]
  return parent and not parent.wrapper and parent or nil
end

-- The main chat comes first and has no status. The other tasks follow, live
-- ones above finished ones so a long job never gets buried under the ones
-- that already returned. The session's jobs sit between the two, running ones
-- first: they are work in progress the picker can stop, whether or not this
-- plugin started them, and the exited ones keep their place, since their
-- outcome is worth seeing. `running_only` lists just the running ones.
--
-- Within a task section, newest first (`tasks` comes in chat order, which is
-- spawn order), so the latest task is the one at hand. Children follow their
-- parent one level in, in spawn order, whatever their status, so a finished
-- child of a running batch stays under it. Jobs keep list order within their
-- group.
--
-- Returns { rows, counts }. A row is an item of the list picker with its
-- `task` or its `job`. `counts` has the top-level rows of each section.
function M.build(tasks, jobs, running_only)
  local by_id = index_by_id(tasks)
  local children = {}
  local main, running, finished = nil, {}, {}
  for _, task in ipairs(tasks) do
    local parent = listed_parent(task, by_id)
    if task.wrapper then
      continue
    elseif parent then
      children[parent.id] = children[parent.id] or {}
      table.insert(children[parent.id], task)
    elseif not task.status then
      main = task
    else
      table.insert(alive(task.status) and running or finished, task)
    end
  end

  local live_jobs, exited_jobs = {}, {}
  for _, job in ipairs(jobs) do
    -- A job with neither name nor command has nothing to show.
    if job.name or job.command then
      table.insert(job.status == "running" and live_jobs or exited_jobs, job)
    end
  end
  if running_only then
    exited_jobs = {}
  end

  local rows = {}
  local function add(task, section)
    rows[#rows + 1] = { task = task, label = task.name, section = section }
    for _, child in ipairs(children[task.id] or {}) do
      rows[#rows + 1] = { task = child, label = child.name, section = section, depth = 1 }
    end
  end
  local function add_newest_first(section_tasks, section)
    for i = #section_tasks, 1, -1 do
      add(section_tasks[i], section)
    end
  end
  if main then
    add(main)
  end
  add_newest_first(running, RUNNING_SECTION)
  for _, group in ipairs({ live_jobs, exited_jobs }) do
    for _, job in ipairs(group) do
      rows[#rows + 1] = { job = job, label = job.name or job.command, section = JOBS_SECTION, locked = NO_TRANSCRIPT }
    end
  end
  add_newest_first(finished, FINISHED_SECTION)
  return {
    rows = rows,
    counts = { running = #running, jobs = #live_jobs + #exited_jobs, finished = #finished },
  }
end

function M.row_id(row)
  return row.task and row.task.id or row.job.id
end

-- Counts what runs the way the quit flash does. A child under a listed parent
-- is part of that parent's row, so it is not counted again.
function M.working(tasks)
  local by_id = index_by_id(tasks)
  local n = 0
  for _, task in ipairs(tasks) do
    if task.status == "working" and not task.wrapper and not listed_parent(task, by_id) then
      n = n + 1
    end
  end
  return n
end

-- Only a finished subagent may leave the list. The main chat is the session
-- itself, dropping a live task would orphan its transcript, and a job's
-- process is not ours to delete. The host has the final say. This check only
-- decides which rows ask "are you sure".
function M.deletable(task)
  return task.status ~= nil and not alive(task.status)
end

-- A part has no run of its own, so stopping it stops its whole call. Returns
-- that call while it runs, so the picker can ask first. A subagent child
-- stops alone and returns nil.
function M.stopped_parent(task, tasks)
  local parent = task.part and index_by_id(tasks)[task.parent]
  return parent and alive(parent.status) and parent or nil
end

local function dispw(s)
  return utf8.len(s) or #s
end

-- How long the task has run (its total once finished), what it cost, and who
-- runs it: the tool behind its call, or else the plugin that opened it.
-- {humantime} formats seconds, passed in so this file stays free of host
-- calls.
local function cells(task, now, humantime)
  local until_at = alive(task.status) and now or task.ended_at
  local time = task.started_at and until_at and humantime(math.max(until_at - task.started_at, 0)) or ""
  return {
    time = time,
    cost = task.cost and COST_FMT:format(task.cost) or "",
    owner = task.tool or task.plugin or "",
  }
end

-- The widest cell of each kind over {tasks}, so every detail lays out in the
-- same columns and the eye can run down each.
function M.columns(tasks, now, humantime)
  local widths = { time = 0, cost = 0, owner = 0 }
  for _, task in ipairs(tasks) do
    local cell = cells(task, now, humantime)
    for kind, width in pairs(widths) do
      widths[kind] = math.max(width, dispw(cell[kind]))
    end
  end
  return widths
end

local function pad_left(s, width)
  return string.rep(" ", width - dispw(s)) .. s
end

local function pad_right(s, width)
  return s .. string.rep(" ", width - dispw(s))
end

-- The dim text at a row's right edge, in {columns} from M.columns(). Numbers
-- right-aligned, the owner left-aligned, so a row missing a value leaves its
-- column blank instead of shifting the rest. A narrow row cuts the numbers and
-- keeps the owner. nil for a task with nothing to say.
function M.detail(task, now, humantime, columns)
  local cell = cells(task, now, humantime)
  if cell.time .. cell.cost .. cell.owner == "" then
    return nil
  end
  local numbers = {}
  for _, kind in ipairs({ "time", "cost" }) do
    if columns[kind] > 0 then
      numbers[#numbers + 1] = pad_left(cell[kind], columns[kind])
    end
  end
  local parts = {}
  if #numbers > 0 then
    parts[1] = { table.concat(numbers, COL_GAP), "dim", elastic = true }
  end
  if columns.owner > 0 then
    parts[#parts + 1] = { (#parts > 0 and COL_GAP or "") .. pad_right(cell.owner, columns.owner), "dim" }
  end
  return parts
end

-- Whether a row's running time still ticks.
function M.has_clock(tasks)
  for _, task in ipairs(tasks) do
    if task.started_at and alive(task.status) then
      return true
    end
  end
  return false
end

return M
