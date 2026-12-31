local Jobs = require("jobs")
local Rows = require("picker_rows")
local Runner = require("runner")
local th = require("@maki/test_helpers")

local case = th.case
local eq = th.eq

local MAIN = { id = "main", name = "Main", focused = true }
local RESEARCH = { id = "toolu_01", name = "research", status = "working", focused = false }
local BUILD = { id = "toolu_02", name = "build", status = "done", focused = false }
local BENCH = { id = "toolu_03", name = "benchmark", status = "error", focused = false }
local DEPLOY = { id = "toolu_04", name = "deploy", status = "working", focused = false }
local MONITOR = { id = "session-01", name = "ci-monitor", status = "idle", plugin = "ci", focused = false }
local RESEARCH_DONE = { id = RESEARCH.id, name = RESEARCH.name, status = "done", focused = false }

case("maki_agent_has_expected_functions", function()
  assert(type(maki.agent) == "table", "maki.agent must be a table")
  local expected = { "resolve_model", "system_prompt", "tools", "call_tool", "session" }
  for _, fn_name in ipairs(expected) do
    eq(type(maki.agent[fn_name]), "function", "maki.agent." .. fn_name .. " must be a function")
  end
end)

case("schema_validator_compiles_and_validates", function()
  local validator, err = maki.json.schema_validator({
    type = "object",
    properties = { answer = { type = "string" } },
    required = { "answer" },
  })
  eq(err, nil, "valid schema must compile")
  eq(validator:validate({ answer = "42" }), nil, "matching value must produce no errors")
  local errors = validator:validate({ answer = 42 })
  assert(type(errors) == "table" and #errors > 0, "mismatch must produce error list")
end)

case("schema_validator_rejects_bad_schema", function()
  local validator, err = maki.json.schema_validator({ type = 42 })
  eq(validator, nil, "bad schema must not compile")
  assert(err ~= nil, "bad schema must return an error")
end)

local function ids(rows)
  local out = {}
  for _, row in ipairs(rows) do
    out[#out + 1] = tostring(Rows.row_id(row))
  end
  return table.concat(out, ",")
end

-- "3:Finished" reads as: row 3 opens the Finished section. Rows left out of the
-- string draw no header, so it also pins down where sections do not appear.
local function sections(rows)
  local out, last = {}, nil
  for i, row in ipairs(rows) do
    if row.section ~= last then
      last = row.section
      out[#out + 1] = i .. ":" .. row.section
    end
  end
  return table.concat(out, ",")
end

case("main_is_pinned_first_and_running_beats_finished", function()
  local built = Rows.build({ MAIN, RESEARCH, BUILD, BENCH, DEPLOY }, {})
  eq(ids(built.rows), "main,toolu_04,toolu_01,toolu_03,toolu_02", "newest first within a section")
  eq(sections(built.rows), "2:Running,4:Finished", "main has no header and each section opens once")
  eq(built.counts.running, 2)
  eq(built.counts.finished, 2)
end)

case("only_finished_subagents_are_deletable", function()
  eq(Rows.deletable(MAIN), false, "the main chat has no status and stays")
  eq(Rows.deletable(RESEARCH), false, "a running task stays")
  eq(Rows.deletable(BUILD), true, "a done task goes")
  eq(Rows.deletable(BENCH), true, "an errored task still counts as finished")
  eq(Rows.deletable(MONITOR), false, "an idle plugin task is still alive")
end)

local BATCH =
  { id = "toolu_08", name = "3 tools", status = "working", plugin = "batch", wrapper = true, focused = false }
local CHILD_DONE = { id = "session-02", name = "lint", status = "done", parent = BATCH.id, focused = false }
local CHILD_RUNNING = { id = "session-03", name = "tests", status = "working", parent = BATCH.id, focused = false }

-- A wrapper is listed through its children: it hides itself, and each child
-- sits in the section its own status puts it in.
case("a_wrapper_is_shown_by_its_children", function()
  local all = { MAIN, BATCH, CHILD_DONE, CHILD_RUNNING, BUILD }
  local built = Rows.build(all, {})
  eq(ids(built.rows), table.concat({ MAIN.id, CHILD_RUNNING.id, BUILD.id, CHILD_DONE.id }, ","))
  eq(sections(built.rows), "2:Running,3:Finished")
  eq(built.counts.running, 1)
  eq(built.counts.finished, 2)
  eq(Rows.working(all), 1)
end)

local PARENT = { id = "toolu_08b", name = "batch", status = "working", plugin = "batch", focused = false }
local SUB_DONE = { id = "session-05", name = "lint", status = "done", parent = PARENT.id, focused = false }
local SUB_RUNNING = { id = "session-06", name = "tests", status = "working", parent = PARENT.id, focused = false }
local ORPHAN = { id = "session-07", name = "docs", status = "working", parent = "toolu_gone", focused = false }

local function depths(rows)
  local out = {}
  for _, row in ipairs(rows) do
    out[#out + 1] = row.depth or 0
  end
  return table.concat(out, ",")
end

-- A finished subagent stays under its running batch instead of dropping into
-- the Finished section on its own.
case("subagents_sit_under_the_task_that_started_them", function()
  local built = Rows.build({ MAIN, PARENT, SUB_DONE, SUB_RUNNING, BUILD }, {})
  eq(ids(built.rows), table.concat({ MAIN.id, PARENT.id, SUB_DONE.id, SUB_RUNNING.id, BUILD.id }, ","))
  eq(depths(built.rows), "0,0,1,1,0")
  eq(sections(built.rows), "2:Running,5:Finished")
  eq(built.counts.running, 1, "a subagent is part of its parent's task")
  eq(built.counts.finished, 1)
end)

case("a_subagent_whose_parent_is_not_listed_is_a_task_of_its_own", function()
  local built = Rows.build({ MAIN, ORPHAN }, {})
  eq(ids(built.rows), MAIN.id .. "," .. ORPHAN.id)
  eq(depths(built.rows), "0,0")
end)

case("the_working_count_leaves_out_subagents_of_a_listed_task", function()
  eq(Rows.working({ MAIN, PARENT, SUB_RUNNING, ORPHAN, BUILD }), 2)
end)

-- A part stops with its whole call, so its stop names the call. A subagent
-- the call started stops alone.
case("only_a_part_of_a_running_call_stops_its_parent", function()
  local part = { id = BATCH.id .. "/1", name = "serve", status = "done", parent = BATCH.id, part = true }
  local finished_batch = { id = BATCH.id, name = BATCH.name, status = "done" }
  eq(Rows.stopped_parent(part, { MAIN, BATCH, part }), BATCH)
  eq(Rows.stopped_parent(CHILD_RUNNING, { MAIN, BATCH, CHILD_RUNNING }), nil, "a subagent stops alone")
  eq(Rows.stopped_parent(part, { MAIN, finished_batch, part }), nil, "a finished call stops nothing")
end)

case("a_cancelled_task_is_finished", function()
  local stopped = { id = "toolu_09", name = "serve", status = "cancelled", focused = false }
  eq(Rows.deletable(stopped), true)
  eq(sections(Rows.build({ MAIN, stopped }, {}).rows), "2:Finished")
end)

case("an_idle_plugin_task_sorts_with_the_running_ones", function()
  local built = Rows.build({ MAIN, BUILD, MONITOR }, {})
  eq(ids(built.rows), "main,session-01,toolu_02")
  eq(sections(built.rows), "2:Running,3:Finished")
end)

local NOW = 1000
local function secs(n)
  return n .. "s"
end

-- The text of a detail, with the part a narrow row cuts in brackets.
local function detail(task, tasks)
  local parts = Rows.detail(task, NOW, secs, Rows.columns(tasks or { task }, NOW, secs))
  if not parts then
    return nil
  end
  local out = {}
  for i, part in ipairs(parts) do
    out[i] = part.elastic and "[" .. part[1] .. "]" or part[1]
  end
  return table.concat(out)
end

case("a_running_task_shows_its_running_time_and_cost", function()
  local task = { id = "toolu_06", name = "lint", status = "working", started_at = NOW - 12, cost = 0.0421 }
  eq(detail(task), "[12s  $0.042]")
end)

case("a_finished_task_shows_its_total_time_not_a_growing_one", function()
  local task = { id = "toolu_07", name = "lint", status = "done", started_at = NOW - 30, ended_at = NOW - 10 }
  eq(detail(task), "[20s]")
  task.ended_at = nil
  eq(detail(task), nil, "no end time means no total to show")
end)

case("a_narrow_row_cuts_the_numbers_and_keeps_the_owner", function()
  local task = { id = "session-02", name = "ci", status = "idle", plugin = "ci", started_at = NOW - 5 }
  eq(detail(task), "[5s]  ci")
  eq(detail(MAIN), nil, "the main chat has no clock")
end)

case("the_owner_is_the_tool_behind_the_call_before_the_plugin", function()
  eq(detail({ id = "toolu_08", name = "x", status = "done", tool = "task" }), "task")
  eq(detail({ id = "toolu_09", name = "x", status = "done", tool = "bash", plugin = "bash" }), "bash")
  eq(detail(MONITOR), "ci")
end)

-- A value a row lacks leaves its column blank, so the eye can run down each
-- column whatever a row has to say.
case("details_line_up_in_columns_over_every_task", function()
  local moved =
    { id = "toolu_10", name = "pull", status = "done", started_at = NOW - 3601, ended_at = NOW, tool = "bash" }
  local loaded = { id = "toolu_11", name = "review", status = "done", cost = 12.5, tool = "task" }
  local tasks = { MAIN, moved, loaded }
  eq(detail(moved, tasks), "[3601s         ]  bash")
  eq(detail(loaded, tasks), "[       $12.500]  task")
end)

case("only_a_live_task_with_a_start_keeps_the_clock_ticking", function()
  eq(Rows.has_clock({ MAIN, RESEARCH, BUILD }), false, "no start times")
  eq(Rows.has_clock({ MAIN, { id = "x", name = "x", status = "done", started_at = NOW } }), false)
  eq(Rows.has_clock({ MAIN, { id = "y", name = "y", status = "working", started_at = NOW } }), true)
end)

local TESTS = { id = 1, name = "just test", command = "just test", status = "running" }
local SERVER = { id = 2, name = "serve site", command = "cargo run", status = "running" }
local PLAIN = { id = 3, command = "sleep 30", status = "running" }

case("running_jobs_sit_between_running_and_finished_tasks", function()
  local built = Rows.build({ MAIN, RESEARCH, BUILD }, { TESTS, SERVER })
  eq(ids(built.rows), "main,toolu_01,1,2,toolu_02")
  eq(sections(built.rows), "2:Running,3:Jobs,5:Finished")
  eq(built.counts.jobs, 2)
end)

-- A nested subagent is part of its parent's row, so it does not push the Jobs
-- section down or add to the task count.
case("jobs_follow_the_parent_and_its_children", function()
  local built = Rows.build({ MAIN, PARENT, SUB_RUNNING, BUILD }, { TESTS })
  eq(ids(built.rows), table.concat({ MAIN.id, PARENT.id, SUB_RUNNING.id, TESTS.id, BUILD.id }, ","))
  eq(depths(built.rows), "0,0,1,0,0")
  eq(sections(built.rows), "2:Running,4:Jobs,5:Finished")
  eq(built.counts.running, 1)
  eq(built.counts.jobs, 1)
end)

-- Jobs stay listed after they exit, running ones first, so their outcome is
-- still in view. Ctrl+R passes running_only and lists just the running ones.
local EXITED = { id = 4, command = "make deploy", status = "exited", exit_code = 0 }

case("exited_jobs_stay_listed_after_the_running_ones", function()
  local built = Rows.build({ MAIN }, { EXITED, TESTS })
  eq(ids(built.rows), "main,1,4", "running first, then exited, list order kept")
  eq(sections(built.rows), "2:Jobs")
  eq(built.counts.jobs, 2)
end)

case("running_only_lists_just_the_running_jobs", function()
  local built = Rows.build({ MAIN }, { EXITED, TESTS }, true)
  eq(ids(built.rows), "main,1")
  eq(built.counts.jobs, 1)
end)

case("a_job_with_no_name_and_no_command_is_skipped", function()
  local built = Rows.build({ MAIN, RESEARCH }, { {} })
  eq(ids(built.rows), "main,toolu_01")
  eq(built.counts.jobs, 0)
end)

case("an_unnamed_job_falls_back_to_its_command", function()
  local rows = Rows.build({}, { PLAIN, SERVER }).rows
  eq(rows[1].label, PLAIN.command)
  eq(rows[2].label, SERVER.name)
end)

case("only_a_job_cannot_be_picked", function()
  local rows = Rows.build({ MAIN, RESEARCH }, { TESTS }).rows
  eq(rows[1].locked, nil)
  eq(rows[2].locked, nil)
  th.has(rows[3].locked, "transcript")
end)

-- The count comes from joblist on every publish, so a reload starts with the
-- right number. Stub the list and capture the segment to prove it.
case("the job count is taken from the job list on every event", function()
  local segments = {}
  local real_segment = maki.ui.status_segment
  local real_joblist = maki.fn.joblist
  maki.ui.status_segment = function(opts)
    segments[#segments + 1] = opts
  end

  maki.fn.joblist = function(_)
    return { { id = 1, status = "running" }, { id = 2, status = "exited" } }
  end
  Jobs.publish("8C2kCzsB2fJy9MiZos1mS")
  eq(#segments, 1, "one publish, one segment")
  eq(segments[1].id, "jobs")
  eq(segments[1].text, "1 job running", "only running jobs count")

  maki.fn.joblist = function(_)
    return {}
  end
  Jobs.publish("8C2kCzsB2fJy9MiZos1mS")
  eq(#segments, 2, "the empty list publishes too")
  eq(segments[2].id, "jobs")
  eq(segments[2].remove, true, "no jobs left means the segment is removed")

  maki.ui.status_segment = real_segment
  maki.fn.joblist = real_joblist
end)

--- The card the host paints --------------------------------------------------

local function prompts_of(capture, live)
  local sess = { prompts = {} }
  function sess:prompt(_, opts)
    self.prompts[#self.prompts + 1] = opts or false
    return { text = "done" }
  end
  local was = Runner.live
  Runner.live = live
  local ok, err = pcall(Runner.run, sess, { message = "go", capture = capture, error_context = "" }, "card")
  Runner.live = was
  assert(ok, err)
  return sess.prompts
end

case("every_prompt_of_a_live_task_paints_the_same_card", function()
  local prompts = prompts_of({}, true)
  eq(#prompts, 3, "a run that never reported gets nudged twice")
  for _, opts in ipairs(prompts) do
    eq(opts.view, "card")
    eq(opts.lines, Runner.live_lines)
  end
end)

case("a_task_without_live_paints_nothing", function()
  local prompts = prompts_of(nil, false)
  eq(#prompts, 1)
  eq(prompts[1], false, "no options, so the host draws no card")
end)

--- The picker window --------------------------------------------------------

local SESSION = "8C2kCzsB2fJy9MiZos1mS"
local OTHER_SESSION = "9D3mDatC3gKz1NjApt2nT"
local CLOSE = { type = "close" }
local TIMEOUT = { type = "timeout" }
local ENTER = "<CR>"
local STOP = "<C-s>"
local DELETE = "<C-d>"
local TOGGLE_JOBS = "<C-r>"

local callbacks = {}
local open_tasks

-- picker.lua registers itself when it loads, so the stubs catch its handlers.
do
  local real_api, real_keymap = maki.api, maki.keymap
  maki.api = {
    create_autocmd = function(events, opts)
      for _, event in ipairs(type(events) == "table" and events or { events }) do
        callbacks[event] = callbacks[event] or {}
        table.insert(callbacks[event], opts.callback)
      end
    end,
    register_command = function(opts)
      open_tasks = opts.handler
    end,
  }
  maki.keymap = { set = function() end }
  require("picker")
  maki.api, maki.keymap = real_api, real_keymap
end

local function fire(event)
  for _, callback in ipairs(callbacks[event]) do
    callback({ data = { session_id = OTHER_SESSION } })
  end
end

-- Runs {body} against a fake host. `host.calls` has every request that acts,
-- and `host.lists` the lists that opened.
local function with_host(body)
  local host = {
    lists = {},
    calls = {},
    flashes = {},
    hints = {},
    listed = 0,
    session = SESSION,
    tasks = { MAIN, RESEARCH, BUILD },
    jobs = { TESTS, EXITED },
  }
  local function acts(name)
    return function(id, opts)
      local session = type(opts) == "table" and opts.session or opts
      table.insert(host.calls, name .. " " .. id .. (session and " in " .. session or ""))
      if host.refusal then
        return nil, host.refusal
      end
      return true
    end
  end
  local stubs = {
    task = {
      list = function()
        host.listed = host.listed + 1
        return host.tasks
      end,
      focus = acts("focus"),
      remove = acts("remove"),
      stop = acts("stop"),
    },
    session = {
      current = function()
        return host.session
      end,
    },
    fn = {
      joblist = function()
        return host.jobs
      end,
      jobstop = acts("jobstop"),
    },
    async = {
      run = function(fn)
        fn()
      end,
    },
    ui = {
      pick = th.fake_pick(host.lists),
      humantime = secs,
      flash = function(msg)
        table.insert(host.flashes, msg)
      end,
      set_status_hint = function(spans, opts)
        host.hints[#host.hints + 1] = { spans = spans, session = opts and opts.session }
      end,
    },
  }
  local real = {}
  for name, stub in pairs(stubs) do
    real[name], maki[name] = maki[name], stub
  end
  local ok, err = pcall(body, host)
  for name, module in pairs(real) do
    maki[name] = module
  end
  if not ok then
    error(err, 0)
  end
end

-- Opens the picker over that host and runs {body} with it.
local function with_picker(body)
  with_host(function(host)
    local co = coroutine.create(open_tasks)
    function host.send(event)
      local ok, err = coroutine.resume(co, event)
      if not ok then
        error(err, 0)
      end
    end
    function host.is_over()
      return coroutine.status(co) == "dead"
    end
    host.send()
    body(host, host.lists[1])
  end)
end

local function labels(list)
  local out = {}
  for i, row in ipairs(list.opts.rows) do
    out[i] = row.label
  end
  return table.concat(out, ",")
end

local function footer_text(list)
  local out = {}
  for i, entry in ipairs(list.opts.footer) do
    out[i] = entry[1] .. " " .. entry[2]
  end
  return table.concat(out, ",")
end

local function calls_of(host)
  return table.concat(host.calls, ",")
end

case("the_list_opens_on_the_task_on_screen", function()
  with_host(function(host)
    local shown = table.clone(BUILD)
    shown.focused = true
    host.tasks = { { id = MAIN.id, name = MAIN.name, focused = false }, RESEARCH, shown }
    coroutine.resume(coroutine.create(open_tasks))
    local list = host.lists[1]
    eq(labels(list), table.concat({ MAIN.name, RESEARCH.name, TESTS.name, EXITED.command, BUILD.name }, ","))
    eq(list.opts.cursor.label, BUILD.name)
    eq(list:row(RESEARCH.name).icon[1][2], "spinner:spinner")
    eq(list:row(BUILD.name).icon[1][2], "tool_success")
    eq(#host.calls, 0)
  end)
end)

case("the_transcript_follows_the_cursor_and_enter_keeps_it", function()
  with_picker(function(host, list)
    host.send({ type = "moved", row = list:row(RESEARCH.name) })
    host.send({ type = "moved", row = list:row(TESTS.name) })
    eq(calls_of(host), "focus " .. RESEARCH.id, "a job has no transcript to show")

    host.send(list:press(ENTER, BUILD.name))
    eq(calls_of(host), "focus " .. RESEARCH.id .. ",focus " .. BUILD.id)
    eq(host.is_over(), true)
  end)
end)

for name, event in pairs({ esc = CLOSE, ctrl_x = { type = "pick", key = "<C-x>", query = "" } }) do
  case("cancel_puts_the_transcript_back_that_was_on_screen_by_" .. name, function()
    with_picker(function(host, list)
      host.send({ type = "moved", row = list:row(BUILD.name) })
      host.send(event)
      eq(calls_of(host), "focus " .. BUILD.id .. ",focus " .. MAIN.id)
      eq(host.is_over(), true)
    end)
  end)
end

case("cancel_without_a_preview_asks_for_nothing", function()
  with_picker(function(host)
    host.send(CLOSE)
    eq(#host.calls, 0)
  end)
end)

-- A refusal means the rows on screen are stale, so the list refreshes either
-- way.
for _, refusal in ipairs({ "", "unknown task" }) do
  case("a_task_stops_in_its_session_" .. (refusal == "" and "at_once" or "or_says_why"), function()
    with_picker(function(host, list)
      host.refusal = refusal ~= "" and refusal or nil
      local task = list:row(RESEARCH.name).task
      task.session = SESSION
      host.send(list:press(STOP, RESEARCH.name))
      task.session = nil
      eq(calls_of(host), "stop " .. RESEARCH.id .. " in " .. SESSION)
      eq(host.flashes[1], host.refusal)
      eq(host.listed, 2)
      eq(#list:row(RESEARCH.name).confirm, 0, "it stops alone, so nothing asks")
    end)
  end)
end

case("stopping_a_part_of_a_call_asks_with_the_name_of_the_call", function()
  with_picker(function(host, list)
    local part = { id = PARENT.id .. "/1", name = "serve", status = "working", parent = PARENT.id, part = true }
    host.tasks = { MAIN, PARENT, part }
    fire("TaskStatusChanged")
    host.send(TIMEOUT)
    local asks = list:row("serve").confirm
    eq(#asks, 1)
    eq(asks[1][1], STOP)
    th.has(asks[1][2], PARENT.name)
  end)
end)

case("a_listed_job_stops_by_its_own_handle", function()
  with_picker(function(host, list)
    host.send(list:press(STOP, TESTS.name))
    eq(calls_of(host), "jobstop " .. TESTS.id .. " in " .. SESSION)
    host.send(list:press(STOP, EXITED.command))
    eq(#host.calls, 1)
    th.has(host.flashes[1], "already exited")
  end)
end)

case("ctrl_r_leaves_only_the_running_jobs_and_brings_them_back", function()
  with_picker(function(host, list)
    th.has(footer_text(list), "▶ 2 jobs,1 finished,")
    th.has(footer_text(list), "Ctrl+R running only")
    host.send(list:press(TOGGLE_JOBS))
    eq(list:row(EXITED.command), nil)
    th.has(footer_text(list), "Ctrl+R all jobs")
    host.send(list:press(TOGGLE_JOBS))
    assert(list:row(EXITED.command))
  end)
end)

-- The host refuses the rest and says why, so no question comes first.
case("only_a_task_that_can_go_asks_before_its_delete", function()
  with_picker(function(host, list)
    eq(list:row(BUILD.name).confirm[1][1], DELETE)
    for _, name in ipairs({ MAIN.name, RESEARCH.name, TESTS.name }) do
      eq(#list:row(name).confirm, 0, name)
    end
    host.refusal = "still running"
    host.send(list:press(DELETE, RESEARCH.name))
    eq(calls_of(host), "remove " .. RESEARCH.id)
    eq(host.flashes[1], host.refusal)
    host.send(list:press(DELETE, TESTS.name))
    eq(#host.calls, 1, "a job is not ours to delete")
  end)
end)

-- The one to go back to is gone, and the main chat takes its place.
case("cancel_after_deleting_the_task_on_screen_goes_to_the_main_chat", function()
  with_host(function(host)
    local shown = table.clone(BUILD)
    shown.focused = true
    host.tasks = { { id = MAIN.id, name = MAIN.name, focused = false }, shown }
    local co = coroutine.create(open_tasks)
    coroutine.resume(co)
    local list = host.lists[1]
    local press = list:press(DELETE, BUILD.name)
    host.tasks = { MAIN }
    coroutine.resume(co, press)
    eq(list:row(BUILD.name), nil)
    coroutine.resume(co, CLOSE)
    eq(calls_of(host), "remove " .. BUILD.id .. ",focus " .. MAIN.id)
  end)
end)

case("a_tick_lists_again_only_when_something_changed_or_a_clock_runs", function()
  with_picker(function(host, list)
    host.send(TIMEOUT)
    eq(host.listed, 1)

    host.tasks = { MAIN, RESEARCH_DONE, BUILD }
    fire("JobStart")
    host.send(TIMEOUT)
    eq(host.listed, 2)
    eq(list:row(RESEARCH.name).icon[1][2], "tool_success")
  end)
end)

-- Its ids mean nothing in the session that is there now, "main" least of all.
case("a_change_of_session_closes_the_list_and_restores_nothing", function()
  with_picker(function(host, list)
    host.send({ type = "moved", row = list:row(BUILD.name) })
    host.session = OTHER_SESSION
    fire("SessionFocusChanged")
    host.send(TIMEOUT)
    eq(list.closed, true)
    eq(host.is_over(), true)
    eq(calls_of(host), "focus " .. BUILD.id)
  end)
end)

-- The event is about a task in another tab, but the list is always the one of
-- the tab on screen.
case("the_hint_goes_to_the_session_the_list_is_of", function()
  with_host(function(host)
    host.tasks = { { id = MAIN.id, name = MAIN.name, session = SESSION, focused = true }, RESEARCH }
    fire("TaskStatusChanged")
    eq(host.hints[1].session, SESSION)
    th.has(host.hints[1].spans[1][1], "1 task")

    host.tasks[2] = RESEARCH_DONE
    fire("TaskStatusChanged")
    eq(host.hints[2].session, SESSION, "it is cleared where it was set")
    eq(host.hints[2].spans, nil)
  end)
end)

th.report()
