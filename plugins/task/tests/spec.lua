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
local AUDIT = { id = "toolu_05", name = "audit", status = "working", focused = false }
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
  local out = {}
  for i, row in ipairs(rows) do
    if row.section then
      out[#out + 1] = i .. ":" .. row.section
    end
  end
  return table.concat(out, ",")
end

case("main_is_pinned_first_and_running_beats_finished", function()
  local built = Rows.build({ MAIN, RESEARCH, BUILD, BENCH, DEPLOY }, {}, "")
  eq(ids(built.rows), "main,toolu_04,toolu_01,toolu_03,toolu_02", "newest first within a section")
  eq(sections(built.rows), "2:Running,4:Finished", "main has no header and each section opens once")
  eq(built.sections.running, 2)
  eq(built.sections.finished, 2)
end)

-- The worst case for a cursor kept as a position: the first running task
-- finishes, crosses into the section below, and everything in between shifts up
-- a row. The selection is an id, so it has to follow the task.
case("a_task_that_finishes_moves_sections_and_stays_addressable", function()
  local before = Rows.build({ MAIN, RESEARCH, DEPLOY, AUDIT, BUILD }, {}, "")
  eq(ids(before.rows), table.concat({ MAIN.id, AUDIT.id, DEPLOY.id, RESEARCH.id, BUILD.id }, ","))
  eq(sections(before.rows), "2:Running,5:Finished")
  eq(Rows.index_of(before.rows, RESEARCH.id), 4)

  local after = Rows.build({ MAIN, RESEARCH_DONE, DEPLOY, AUDIT, BUILD }, {}, "")
  eq(sections(after.rows), "2:Running,4:Finished")
  eq(Rows.index_of(after.rows, AUDIT.id), 2)
  eq(Rows.index_of(after.rows, DEPLOY.id), 3)
  eq(Rows.index_of(after.rows, BUILD.id), 4)
  eq(Rows.index_of(after.rows, RESEARCH.id), 5)
end)

-- `rebuild` resolves the cursor through `index_of(rows, board.sel_id)`, and
-- `sel_id` is nil when nothing is selected, so a nil id has to match no row
-- rather than the first one.
case("index_of_matches_no_row_for_a_nil_or_departed_id", function()
  local built = Rows.build({ MAIN, RESEARCH }, {}, "")
  eq(Rows.index_of(built.rows, nil), nil)
  eq(Rows.index_of(built.rows, BUILD.id), nil)
end)

case("the_filter_matches_any_name_including_the_main_chat", function()
  local all = { MAIN, RESEARCH, BUILD, BENCH }
  eq(ids(Rows.build(all, {}, "arch").rows), RESEARCH.id, "matches inside a name")
  eq(ids(Rows.build(all, {}, RESEARCH.name).rows), RESEARCH.id, "the main chat is filtered out like any other row")
  eq(ids(Rows.build(all, {}, "nope").rows), "")
end)

-- The counts feed the footer, which describes the rows on screen, so a filter
-- that empties a section has to zero its tally and drop its header.
case("a_filter_that_empties_a_section_zeroes_its_count_and_header", function()
  local all = { MAIN, RESEARCH, BUILD, BENCH, DEPLOY }

  local finished_only = Rows.build(all, {}, "b")
  eq(ids(finished_only.rows), BENCH.id .. "," .. BUILD.id)
  eq(sections(finished_only.rows), "1:Finished", "no running row means no Running header")
  eq(finished_only.sections.running, 0)
  eq(finished_only.sections.finished, 2)

  local running_only = Rows.build(all, {}, DEPLOY.name)
  eq(ids(running_only.rows), DEPLOY.id)
  eq(sections(running_only.rows), "1:Running", "no finished row means no Finished header")
  eq(running_only.sections.running, 1)
  eq(running_only.sections.finished, 0)

  -- With zero rows the picker draws its "No matches" hint, and the footer next
  -- to it has to agree that nothing is left.
  local nothing = Rows.build({}, {}, "")
  eq(#nothing.rows, 0)
  eq(nothing.sections.running, 0)
  eq(nothing.sections.finished, 0)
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
-- sits in the section its own status puts it in. No filter brings it back.
case("a_wrapper_is_shown_by_its_children", function()
  local all = { MAIN, BATCH, CHILD_DONE, CHILD_RUNNING, BUILD }
  local built = Rows.build(all, {}, "")
  eq(ids(built.rows), table.concat({ MAIN.id, CHILD_RUNNING.id, BUILD.id, CHILD_DONE.id }, ","))
  eq(sections(built.rows), "2:Running,3:Finished")
  eq(built.sections.running, 1)
  eq(built.sections.finished, 2)
  eq(ids(Rows.build(all, {}, BATCH.name).rows), "")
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
  local built = Rows.build({ MAIN, PARENT, SUB_DONE, SUB_RUNNING, BUILD }, {}, "")
  eq(ids(built.rows), table.concat({ MAIN.id, PARENT.id, SUB_DONE.id, SUB_RUNNING.id, BUILD.id }, ","))
  eq(depths(built.rows), "0,0,1,1,0")
  eq(sections(built.rows), "2:Running,5:Finished")
  eq(built.sections.running, 1, "a subagent is part of its parent's task")
  eq(built.sections.finished, 1)
end)

case("a_subagent_whose_parent_is_not_listed_is_a_task_of_its_own", function()
  local built = Rows.build({ MAIN, ORPHAN }, {}, "")
  eq(ids(built.rows), MAIN.id .. "," .. ORPHAN.id)
  eq(depths(built.rows), "0,0")
end)

case("a_matching_subagent_brings_its_parent_along", function()
  local all = { MAIN, PARENT, SUB_DONE, SUB_RUNNING }
  eq(ids(Rows.build(all, {}, SUB_RUNNING.name).rows), PARENT.id .. "," .. SUB_RUNNING.id)
  eq(ids(Rows.build(all, {}, PARENT.name).rows), PARENT.id, "a matching parent leaves unmatched subagents out")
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
  eq(sections(Rows.build({ MAIN, stopped }, {}, "").rows), "2:Finished")
end)

case("an_idle_plugin_task_sorts_with_the_running_ones", function()
  local built = Rows.build({ MAIN, BUILD, MONITOR }, {}, "")
  eq(ids(built.rows), "main,session-01,toolu_02")
  eq(sections(built.rows), "2:Running,3:Finished")
end)

local NOW = 1000
local WIDE = 80
local function secs(n)
  return n .. "s"
end

local function trailer(task, room, tasks)
  return Rows.trailer(task, NOW, room, secs, Rows.columns(tasks or { task }, NOW, secs))
end

case("a_running_task_shows_its_running_time_and_cost", function()
  local task = { id = "toolu_06", name = "lint", status = "working", started_at = NOW - 12, cost = 0.0421 }
  eq(trailer(task, WIDE), "12s  $0.042 ")
end)

case("a_finished_task_shows_its_total_time_not_a_growing_one", function()
  local task = { id = "toolu_07", name = "lint", status = "done", started_at = NOW - 30, ended_at = NOW - 10 }
  eq(trailer(task, WIDE), "20s ")
  task.ended_at = nil
  eq(trailer(task, WIDE), "", "no end time means no total to show")
end)

case("the_owner_closes_the_trailer_and_survives_a_narrow_row", function()
  local task = { id = "session-02", name = "ci", status = "idle", plugin = "ci", started_at = NOW - 5 }
  eq(trailer(task, WIDE), "5s  ci ")
  eq(trailer(task, 4), "ci ", "no room for the stats")
  eq(trailer(MAIN, WIDE), "", "the main chat has no clock")
end)

case("the_owner_is_the_tool_behind_the_call_before_the_plugin", function()
  eq(trailer({ id = "toolu_08", name = "x", status = "done", tool = "task" }, WIDE), "task ")
  eq(trailer({ id = "toolu_09", name = "x", status = "done", tool = "bash", plugin = "bash" }, WIDE), "bash ")
  eq(trailer(MONITOR, WIDE), "ci ")
end)

-- A value a row lacks leaves its column blank, so the eye can run down each
-- column whatever a row has to say.
case("trailers_line_up_in_columns_over_every_task", function()
  local moved =
    { id = "toolu_10", name = "pull", status = "done", started_at = NOW - 3601, ended_at = NOW, tool = "bash" }
  local loaded = { id = "toolu_11", name = "review", status = "done", cost = 12.5, tool = "task" }
  local tasks = { MAIN, moved, loaded }
  eq(trailer(moved, WIDE, tasks), "3601s           bash ")
  eq(trailer(loaded, WIDE, tasks), "       $12.500  task ")
  eq(trailer(MAIN, WIDE, tasks), "                     ", "the main chat keeps the columns blank")
  eq(trailer(loaded, 8, tasks), "task ", "a narrow row keeps only the owner")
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
  local built = Rows.build({ MAIN, RESEARCH, BUILD }, { TESTS, SERVER }, "")
  eq(ids(built.rows), "main,toolu_01,1,2,toolu_02")
  eq(sections(built.rows), "2:Running,3:Jobs,5:Finished")
  eq(built.sections.jobs, 2)
end)

-- A nested subagent is part of its parent's row, so it does not push the Jobs
-- section down or add to the task count.
case("jobs_follow_the_parent_and_its_children", function()
  local built = Rows.build({ MAIN, PARENT, SUB_RUNNING, BUILD }, { TESTS }, "")
  eq(ids(built.rows), table.concat({ MAIN.id, PARENT.id, SUB_RUNNING.id, TESTS.id, BUILD.id }, ","))
  eq(depths(built.rows), "0,0,1,0,0")
  eq(sections(built.rows), "2:Running,4:Jobs,5:Finished")
  eq(built.sections.running, 1)
  eq(built.sections.jobs, 1)
end)

-- Jobs stay listed after they exit, running ones first, so their outcome is
-- still in view. Ctrl+R passes running_only and lists just the running ones.
local EXITED = { id = 4, command = "make deploy", status = "exited", exit_code = 0 }

case("exited_jobs_stay_listed_after_the_running_ones", function()
  local built = Rows.build({ MAIN }, { EXITED, TESTS }, "")
  eq(ids(built.rows), "main,1,4", "running first, then exited, list order kept")
  eq(sections(built.rows), "2:Jobs")
  eq(built.sections.jobs, 2)
end)

case("running_only_lists_just_the_running_jobs", function()
  local built = Rows.build({ MAIN }, { EXITED, TESTS }, "", { running_only = true })
  eq(ids(built.rows), "main,1")
  eq(built.sections.jobs, 1)
  eq(ids(Rows.build({ MAIN }, { EXITED }, "make").rows), "4", "the query still matches exited jobs")
end)

-- A job with neither name nor command is skipped, not matched against nil.
case("a_job_with_no_name_and_no_command_is_skipped", function()
  local built = Rows.build({ MAIN, RESEARCH }, { {} }, "")
  eq(ids(built.rows), "main,toolu_01")
  eq(built.sections.jobs, 0)
end)

case("the_filter_matches_job_names_and_commands", function()
  local by_name = Rows.build({ MAIN }, { TESTS, SERVER }, "serve")
  eq(ids(by_name.rows), "2")
  eq(by_name.sections.jobs, 1)
  eq(ids(Rows.build({ MAIN }, { TESTS, SERVER }, "nope").rows), "")
end)

-- An unnamed job used to crash the whole keybind callback: matches indexed
-- nil, the picker float stayed open and unclosable.
case("an_unnamed_job_falls_back_to_its_command", function()
  local built = Rows.build({ MAIN }, { PLAIN }, "sleep")
  eq(ids(built.rows), "3", "the command stands in for the missing name")
  eq(built.sections.jobs, 1)
  eq(ids(Rows.build({ MAIN }, { PLAIN }, "just").rows), "")
end)

case("a_job_row_is_addressable_by_its_id", function()
  local built = Rows.build({ MAIN, RESEARCH }, { TESTS }, "")
  eq(Rows.index_of(built.rows, TESTS.id), 3)
  eq(Rows.index_of(built.rows, RESEARCH.id), 2)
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

local function key(name)
  return { type = "key", key = name }
end

-- Every wait is a yield, so a test holds several pickers open at once and
-- answers each wait by hand: an event for `recv`, a reply for a held request.
local function step(co, ...)
  local ok, err = coroutine.resume(co, ...)
  if not ok then
    error(err, 0)
  end
end

local function start(fn)
  local co = coroutine.create(fn)
  step(co)
  return co
end

local function parked_win()
  local win = { width = 80, height = 20, closed = false, set_config = function() end, set_cursor = function() end }
  function win:recv()
    if self.closed then
      return nil
    end
    return coroutine.yield()
  end
  function win:close()
    self.closed = true
  end
  return win
end

-- Runs {body} against a fake host. A request named in `host.held` waits for the
-- test, every other one is answered at once. `host.calls` counts them all.
local function with_host(body)
  local host = { wins = {}, calls = {}, hints = {}, tasks = { MAIN, RESEARCH, BUILD } }
  local function request(name, answer)
    return function()
      host.calls[name] = (host.calls[name] or 0) + 1
      if host.held == name then
        host.held = nil
        coroutine.yield()
      end
      return answer(host)
    end
  end
  local function done()
    return true
  end
  local stubs = {
    task = {
      list = request("list", function()
        return host.tasks
      end),
      focus = request("focus", done),
      remove = request("remove", done),
      stop = request("stop", done),
    },
    session = {
      current = request("current", function()
        return SESSION
      end),
    },
    fn = {
      joblist = function()
        return {}
      end,
    },
    async = {
      run = function(fn)
        fn()
      end,
    },
    ui = {
      buf = function()
        return { set_lines = function() end }
      end,
      open_win = function()
        host.wins[#host.wins + 1] = parked_win()
        return host.wins[#host.wins]
      end,
      display_width = function(s)
        return utf8.len(s) or #s
      end,
      flash = function(msg)
        error("unexpected flash: " .. msg)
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

-- Esc closes the picker of {co}, which only works while it is the one that is up.
local function dismiss(co, win)
  eq(win.closed, false)
  step(co, key("<Esc>"))
  eq(win.closed, true)
  eq(coroutine.status(co), "dead")
end

case("a_second_open_takes_the_picker_over", function()
  with_host(function(host)
    local older, newer = start(open_tasks), start(open_tasks)
    eq(#host.wins, 2)
    eq(host.wins[1].closed, true)

    step(older, CLOSE)
    eq(coroutine.status(older), "dead")
    eq(host.calls.focus, nil, "the older one leaves the transcript on screen alone")

    local listed = host.calls.list
    fire("JobStart")
    step(newer, TIMEOUT)
    eq(host.calls.list, listed + 1, "events still reach the newer one")
    dismiss(newer, host.wins[2])
  end)
end)

-- The older picker already asked "are you sure", and the second press comes in
-- after it was replaced.
case("a_key_on_its_way_to_a_replaced_picker_deletes_nothing", function()
  with_host(function(host)
    local older = start(open_tasks)
    for _, name in ipairs({ "<Down>", "<Down>", "<C-d>" }) do
      step(older, key(name))
    end
    local newer = start(open_tasks)
    step(older, key("<C-d>"))
    eq(coroutine.status(older), "dead")
    eq(host.calls.remove, nil)
    dismiss(newer, host.wins[2])
  end)
end)

-- {held} is the request the older picker waits for when it is replaced, and
-- {keys} is how it gets there. No keys means it is still opening.
for held, keys in pairs({
  list = {},
  current = {},
  focus = { "<CR>" },
  stop = { "<Down>", "<C-s>" },
  remove = { "<Down>", "<Down>", "<C-d>", "<C-d>" },
}) do
  case("a_picker_replaced_while_it_waits_for_" .. held .. "_leaves_the_newer_one_alone", function()
    with_host(function(host)
      host.held = #keys == 0 and held or nil
      local older = start(open_tasks)
      for i, name in ipairs(keys) do
        host.held = i == #keys and held or nil
        step(older, key(name))
      end
      eq(host.calls[held] ~= nil, true, "the older one is waiting")

      local newer = start(open_tasks)
      eq(host.wins[1].closed, true)
      step(older)
      eq(coroutine.status(older), "dead")
      dismiss(newer, host.wins[2])
    end)
  end)
end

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
