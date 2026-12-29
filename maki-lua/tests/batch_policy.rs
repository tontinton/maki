//! Tests the batch plugin's policy end-to-end: real plugin source, real
//! `maki.async.gather`, with tool dispatch replaced by a scriptable Lua stub.

#![allow(clippy::disallowed_methods)]

mod common;

use maki_lua::test_support::wait_next;
use std::iter;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;

use common::{Chat, call_ctx, exec, next_task_done, poll_until, request_move};
use maki_agent::cancel::{CancelToken, CancelTrigger};
use maki_agent::tools::test_support::{stub_ctx, stub_ctx_with};
use maki_agent::tools::{ToolContext, ToolExecResult, ToolRegistry};
use maki_agent::{
    AgentEvent, AgentMode, AgentSeed, BufferSnapshot, Envelope, EventSender, LineLayout,
    PartStatus, SessionMailbox, SharedBuf, SnapshotLine, SpanStyle, TaskLabel, ToolDoneEvent,
    ToolOutput, result_notice,
};
use maki_config::ToolOutputLines;
use maki_lua::test_support::{BundledLoad, load_source_as_bundled, runtime};
use maki_lua::{
    Documents, Interaction, KILL_GRACE, MoveOutcome, PluginHost, PluginPermissions, UiAction,
};
use maki_providers::{TaskAnswer, TaskSettled};
use maki_storage::id::MakiId;
use serde_json::{Value, json};
use test_case::test_case;

const BATCH_PLUGIN: &str = "batch";
const BATCH_PLUGIN_SRC: &str = include_str!("../../plugins/batch/init.lua");

// Mirrors of the plugin's format contracts.
const MAX_BATCH_SIZE: usize = 25;
const ERROR_PREFIX: &str = "[ERROR] ";
const EMPTY_ERROR: &str = "provide at least one tool call";
const NESTED_ERROR: &str = "cannot nest batch inside batch";
const DISCARDED_ERROR: &str = "maximum of 25 tools per batch";
const CANCELLED_ERROR: &str = "cancelled";
const BODY_INDENT: &str = "  ";
const SUMMARY_ALL_OK_FMT: &str = "All {} tools executed successfully.";
const SUMMARY_MIXED_FMT: &str = "Executed {}/{} successfully. {} failed.";

const SCREEN_COLS: u16 = 80;
const BATCH_TOOL: &str = "batch";
const PROBE_TOOL: &str = "probe";
const OK_TOOL: &str = "ok";
const PARKJOB_TOOL: &str = "parkjob";
/// A second parked child, so one of the two can carry its own restore.
const PARKJOB_HL_TOOL: &str = "parkjob_hl";
const CMD_TOOL: &str = "cmd";
const BOOM_TOOL: &str = "boom";
const BOOM_ERR: &str = "stub tool exploded";
const BOOM_LINES_TOOL: &str = "boom_lines";
const BOOM_DETAIL: &str = "while reading the second line";
const PARTIAL_TOOL: &str = "partial";
const PARTIAL_ERR: &str = "half the output [cancelled by user after 3s, output above is partial]";
const STOPPED_TOOL: &str = "stopped";
/// Opens with `ToolView.STOPPED_LEAD`, the way the task plugin words a
/// subagent someone stopped on purpose.
const STOPPED_ERR: &str = "sub-agent stopped by user";
/// The notes a task reply opens with for the model alone, ahead of its reason.
const RESUME_NOTE: &str = "After the problem clears, call task with {\"resume\":\"s1\"}.\n";
const FOREGROUND_NOTE: &str =
    "[Could not start in the background (no runtime). Ran in the foreground.]\n\n";
/// Starts a subagent through `on_task`, like the task tool does.
const SUBAGENT_TOOL: &str = "subagent";
const SUBAGENT_TASK_ID: &str = "t1";
const SUBAGENT_ANSWER: &str = "s1\ns2\ns3";
const PLAIN_OUTPUT: &str = "a1\na2";
/// What fills the row between two children.
const RULE_CHAR: char = '─';
const LAID_OUT: &str = "the client draws the rule";
/// More than a folded failure shows on any terminal.
const HUGE_ERROR_COLS: usize = 10_000;
const ELLIPSIS: &str = "…";
const CHILD_USAGE: &str = "12.3k↑ 456↓ $0.123";
/// Wildly generous vs the expected kill (one poll plus one
/// [`KILL_GRACE`]); only a watchdog that never fires gets here.
const RUNAWAY_BUDGET_GRACES: u32 = 20;
/// How long a `parkjob` child sits in an await that ignores the token, like a
/// child tool mid-request. It only has to outlast the cancel that follows the
/// first paint, and stay well inside the host's 5s abandon window.
const PARK_SECS: f32 = 2.0;
const PAINT_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// Deliberately generous: no assertion here is a race against the clock,
/// so a slow machine costs time only when a test is already failing.
const PAINT_TIMEOUT: Duration = Duration::from_secs(5);
/// Only a batch that never settles waits this long.
const BATCH_RESULT_TIMEOUT: Duration = Duration::from_secs(10);
const EDIT_TOOL: &str = "edit";
const EDIT_TARGET: &str = "f.rs";
const STATUS_SUCCESS: &str = "success";
const STATUS_ERROR: &str = "error";
const MARKER_A: &str = "AAA";
const MARKER_B: &str = "BBB";
const EDITED_A: &str = "aaa";
const EDITED_B: &str = "bbb";
/// Whichever of the two edits lands first erases the other's `old_string`.
const OVERLAP_SOURCE: &str = "XYZ";
const OVERLAP_HEAD: &str = "XY";
const OVERLAP_HEAD_NEW: &str = "Q";
const OVERLAP_TAIL: &str = "YZ";
const OVERLAP_TAIL_NEW: &str = "R";

const HOOKED_TOOL: &str = "hooked";
const RELEASE_CHILD_TOOL: &str = "release_child";
const IS_PARKED_TOOL: &str = "is_parked";
const IS_PARKED_TEXT: &str = "true";
const MOVED_HEADER: &str = "Still running in the background, each reports back as it finishes:";
const MOVED_BY_USER: &str = "Moved to the background by the user";
const MOVED_AS_ASKED: &str = "Started in the background as asked";
const FOREGROUND_NOTE_HEAD: &str = "[Could not start in the background (";
const FOREGROUND_NOTE_TAIL: &str = "). Ran in the foreground.]\n\n";
const WAITING_ON_EDIT: &str = "batch is waiting on edit";
const MARKDOWN_FORMAT: &str = "markdown";

const STREAMER_TOOL: &str = "streamer";
const STREAM_OLD_LINE: &str = "older output";
const STREAM_NOW_LINE: &str = "newest output";
/// The streamer's now line is the third row of its own buf, but the batch
/// draws it second, right under the child's header.
const STREAM_NOW_ROW: usize = 3;
const BATCH_NOW_ROW: usize = 2;
/// Batch header, first child's header, the rule parting the children.
const SECOND_VIEWER_ROW: usize = 3;
const CLICKED_PREFIX: &str = "clicked row ";
const RUNNING_ICON: &str = "· ";
const FINISHED_ICON: &str = "● ";

const SPINNER_STYLE: &str = "spinner";
const ERROR_STYLE: &str = "tool_error";
const CANCELLED_STYLE: &str = "tool_cancelled";
const SUCCESS_STYLE: &str = "tool_success";

/// `maki.agent.call_tool` is stubbed; `maki.async.gather` and the semaphore
/// stay real, so the park/release pair proves children genuinely overlap.
const STUB_PRELUDE: &str = r#"
recorder = { calls = {} }
local sem = maki.async.semaphore(1)
local held = sem:acquire()

maki.agent.call_tool = function(ctx, name, input, opts)
  recorder.calls[#recorder.calls + 1] = { tool = name, params = input }
  if name == "ok" then
    return "ok:" .. tostring(input.tag or "?")
  elseif name == "annotated" then
    if opts and opts.on_annotation then
      opts.on_annotation("model-x")
      opts.on_annotation("5 lines")
    end
    return "annotated_done"
  elseif name == "used" then
    if opts and opts.on_annotation then
      opts.on_annotation("model-x")
    end
    if opts and opts.on_usage then
      opts.on_usage("@CHILD_USAGE@")
    end
    return "used_done"
  elseif name == "park" then
    -- Deadlocks unless a sibling runs concurrently and releases.
    local p = sem:acquire()
    p:release()
    return "parked_done"
  elseif name == "release" then
    held:release()
    return "released_done"
  elseif name == "boom" then
    return nil, "@BOOM_ERR@"
  elseif name == "boom_lines" then
    return nil, "@BOOM_ERR@\n@BOOM_DETAIL@"
  elseif name == "stopped" then
    return nil, (input.notes or "") .. "@STOPPED_ERR@"
  elseif name == "subagent" then
    opts.on_task("@SUBAGENT_TASK_ID@")
    return "@SUBAGENT_ANSWER@"
  elseif name:find("^parkjob") then
    -- Parks in an await that ignores the token, like a real child tool
    -- waiting on a request. Any `parkjob*` name parks, so a test can give
    -- one of them its own restore.
    maki.fn.jobwait(maki.fn.jobstart("sleep @PARK_SECS@"))
    return "parkjob_done"
  elseif name == "partial" then
    -- Parks past the sweep, then comes back with more than "cancelled".
    maki.fn.jobwait(maki.fn.jobstart("sleep @PARK_SECS@"))
    return nil, "@PARTIAL_ERR@"
  elseif name == "spin" then
    -- Never yields, so nothing but the watchdog can end it.
    while true do end
  end
  return nil, "unknown tool: " .. name
end

maki.api.register_tool({
  name = "probe",
  description = "recorder snapshot",
  schema = { type = "object", properties = {}, additionalProperties = false },
  audiences = { "main" },
  handler = function(input, ctx)
    return (maki.json.encode(recorder))
  end,
})

maki.api.register_tool({
  name = "hdrtool",
  description = "child with custom header",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  header = function(input)
    return "H:" .. tostring(input.x)
  end,
  handler = function() return "unused" end,
})

maki.api.register_tool({
  name = "badhdr",
  description = "child whose header throws",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  header = function(input)
    error("header kaboom")
  end,
  handler = function() return "unused" end,
})

maki.api.register_tool({
  name = "badrestore",
  description = "child whose restore throws",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  restore = function() error("restore kaboom") end,
  handler = function() return "unused" end,
})

local ToolView = require("maki.tool_view")
maki.api.register_tool({
  name = "viewer",
  description = "child with a truncating ToolView restore",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  restore = function(input, output, is_error, rctx)
    return ToolView.restore(output, { max_lines = 2, keep = "head" })
  end,
  handler = function() return "unused" end,
})
"#;

fn load_batch_host() -> (Arc<ToolRegistry>, PluginHost) {
    load_batch_host_with("")
}

/// `child_src` registers extra child tools next to the stub ones, so a
/// test can give a child its own header/restore behaviour.
fn load_batch_host_with(child_src: &str) -> (Arc<ToolRegistry>, PluginHost) {
    load_batch_host_as(child_src, PluginPermissions::trusted())
}

fn load_batch_host_as(
    child_src: &str,
    permissions: PluginPermissions,
) -> (Arc<ToolRegistry>, PluginHost) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let prelude = STUB_PRELUDE
        .replace("@BOOM_ERR@", BOOM_ERR)
        .replace("@BOOM_DETAIL@", BOOM_DETAIL)
        .replace("@CHILD_USAGE@", CHILD_USAGE)
        .replace("@PARTIAL_ERR@", PARTIAL_ERR)
        .replace("@STOPPED_ERR@", STOPPED_ERR)
        .replace("@SUBAGENT_TASK_ID@", SUBAGENT_TASK_ID)
        .replace("@SUBAGENT_ANSWER@", &SUBAGENT_ANSWER.replace('\n', "\\n"))
        .replace("@PARK_SECS@", &PARK_SECS.to_string());
    load_source_as_bundled(
        &host,
        BATCH_PLUGIN,
        &format!("{prelude}\n{child_src}\n{BATCH_PLUGIN_SRC}"),
        BundledLoad {
            permissions,
            ..BundledLoad::default()
        },
    )
    .unwrap();
    (reg, host)
}

fn output_text(out: ToolOutput) -> String {
    match out {
        ToolOutput::Plain(s) | ToolOutput::Markdown(s) => s.text,
        other => panic!("unexpected output: {other:?}"),
    }
}

fn exec_with_ctx(
    reg: &ToolRegistry,
    name: &str,
    input: Value,
    ctx: &ToolContext,
) -> Result<ToolOutput, String> {
    let entry = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    runtime().block_on(inv.execute(ctx)).output
}

fn exec_tool(reg: &ToolRegistry, name: &str, input: Value) -> Result<String, String> {
    exec_with_ctx(reg, name, input, &stub_ctx(&AgentMode::Build)).map(output_text)
}

fn batch_input(tool_calls: Value) -> Value {
    json!({ "tool_calls": tool_calls })
}

/// Same as [`run_batch`], but the run's token is tripped before a single
/// child starts, standing in for esc pressed while the batch is in flight.
fn run_cancelled_batch(reg: &ToolRegistry, tool_calls: Value) -> Result<String, String> {
    let mut ctx = stub_ctx(&AgentMode::Build);
    let (trigger, token) = CancelToken::new();
    trigger.cancel();
    ctx.cancel = token;
    exec_with_ctx(reg, BATCH_TOOL, batch_input(tool_calls), &ctx).map(output_text)
}

fn run_batch(reg: &ToolRegistry, tool_calls: Value) -> Result<String, String> {
    exec_tool(reg, BATCH_TOOL, batch_input(tool_calls))
}

fn run_batch_state(reg: &ToolRegistry, tool_calls: Value) -> Value {
    exec_with_ctx(
        reg,
        BATCH_TOOL,
        batch_input(tool_calls),
        &stub_ctx(&AgentMode::Build),
    )
    .expect("batch failed")
    .state()
    .cloned()
    .expect("no state on batch output")
}

fn recorded_calls(reg: &ToolRegistry) -> Vec<Value> {
    let out = exec_tool(reg, PROBE_TOOL, json!({})).expect("probe failed");
    let snap: Value = serde_json::from_str(&out).expect("probe returned invalid json");
    snap["calls"].as_array().cloned().unwrap_or_default()
}

fn section(tool: &str, body: &str) -> String {
    format!("## {tool}\n{body}\n\n")
}

fn summary_all_ok(total: usize) -> String {
    SUMMARY_ALL_OK_FMT.replacen("{}", &total.to_string(), 1)
}

fn summary_mixed(ok: usize, total: usize, failed: usize) -> String {
    SUMMARY_MIXED_FMT
        .replacen("{}", &ok.to_string(), 1)
        .replacen("{}", &total.to_string(), 1)
        .replacen("{}", &failed.to_string(), 1)
}

#[test]
fn all_success_exact_llm_output() {
    let (reg, _host) = load_batch_host();
    let out = run_batch(
        &reg,
        json!([
            { "tool": "ok", "parameters": { "tag": "a" } },
            { "tool": "ok", "parameters": { "tag": "b" } },
        ]),
    )
    .expect("batch failed");
    let expected = format!(
        "{}{}{}",
        section("ok", "ok:a"),
        section("ok", "ok:b"),
        summary_all_ok(2)
    );
    assert_eq!(out, expected);
}

/// The grace is a budget, not a licence to hang: a child that never yields
/// still gets shot, so esc hands the session back instead of wedging it
/// until the outer backstop timeout. The kill lands inside the child, so
/// the batch survives and reports it cancelled like any other child.
#[test]
fn runaway_child_under_cancel_still_terminates() {
    let batch = start_batch(json!([{ "tool": "spin", "parameters": {} }]));
    assert_indicators(&batch.body, SPINNER_STYLE, 1, PAINT_TIMEOUT);

    batch.trigger.cancel();

    let outcome = batch
        .result
        .recv_timeout(KILL_GRACE * RUNAWAY_BUDGET_GRACES)
        .expect("a never-yielding child must be killed, not run forever");
    let expected = format!(
        "{}{}",
        section("spin", &format!("{ERROR_PREFIX}{CANCELLED_ERROR}")),
        summary_mixed(0, 1, 1)
    );
    assert_eq!(outcome, Ok(expected));
}

/// A batch running on its own thread, with what a cancel test needs to press
/// esc at a chosen moment: the buf it paints into, the trigger, and where its
/// result lands.
struct RunningBatch {
    trigger: maki_agent::cancel::CancelTrigger,
    body: Arc<SharedBuf>,
    result: Receiver<Result<String, String>>,
    /// Kept alive so the handler's later events still have a receiver.
    _events: UnboundedReceiver<Envelope>,
}

fn start_batch(tool_calls: Value) -> RunningBatch {
    start_batch_with(String::new(), tool_calls)
}

fn start_batch_with(child_src: String, tool_calls: Value) -> RunningBatch {
    let (event_tx, mut events) = unbounded_channel();
    let event_tx = EventSender::new(event_tx, 0);
    let (trigger, token) = CancelToken::new();
    let (result_tx, result) = sync_channel(1);
    thread::spawn(move || {
        let (reg, _host) = load_batch_host_with(&child_src);
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(BATCH_ID));
        ctx.cancel = token;
        let input = batch_input(tool_calls);
        result_tx
            .send(exec_with_ctx(&reg, BATCH_TOOL, input, &ctx).map(output_text))
            .ok();
    });
    RunningBatch {
        trigger,
        body: recv_live_buf(&mut events),
        result,
        _events: events,
    }
}

fn recv_live_buf(rx: &mut UnboundedReceiver<Envelope>) -> Arc<SharedBuf> {
    let deadline = Instant::now() + PAINT_TIMEOUT;
    while let Some(env) = wait_next(rx, deadline.saturating_duration_since(Instant::now())) {
        if let AgentEvent::LiveToolBuf { id, body } = env.event
            && id == BATCH_ID
        {
            return body;
        }
    }
    panic!("batch must publish its live buf");
}

/// A child header opens with the indicator span the batch draws for its
/// status, so counting one style counts the children in that state.
fn wait_for_indicators(buf: &SharedBuf, style: &str, want: usize, budget: Duration) -> bool {
    let wanted = SpanStyle::Named(style.to_owned());
    let deadline = Instant::now() + budget;
    loop {
        let got = buf
            .take()
            .lines
            .iter()
            .filter(|l| l.spans.first().is_some_and(|s| s.style == wanted))
            .count();
        if got == want {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(PAINT_POLL_INTERVAL);
    }
}

fn assert_indicators(buf: &SharedBuf, style: &str, want: usize, budget: Duration) {
    assert!(
        wait_for_indicators(buf, style, want, budget),
        "expected {want} {style} children"
    );
}

/// The bug esc still had: the token reaches neither `call_tool` nor `gather`,
/// so a child parked in a request stayed drawn as running until the host
/// abandoned the handler seconds later. Only the cancel hook can repaint one,
/// so no budget here has to be tight: a sweep that waits for `gather` finds
/// both parked children back as plain successes, however long we wait.
///
/// That sweep runs outside the coroutine, where a child restore that awaits
/// raises, and one such body must not swallow the rest of the sweep. Children
/// that already finished keep their own status and output, and a child whose
/// own call lands after the sweep with more than "cancelled" trades the
/// placeholder for it.
#[test]
fn cancel_mid_flight_repaints_parked_children_and_spares_finished_ones() {
    let batch = start_batch_with(
        hl_child_src(PARKJOB_HL_TOOL),
        json!([
            { "tool": OK_TOOL, "parameters": { "tag": "a" } },
            { "tool": PARKJOB_TOOL, "parameters": {} },
            { "tool": PARKJOB_HL_TOOL, "parameters": {} },
            { "tool": PARTIAL_TOOL, "parameters": {} },
            { "tool": BOOM_TOOL, "parameters": {} },
        ]),
    );
    for (style, want) in [(SUCCESS_STYLE, 1), (ERROR_STYLE, 1), (SPINNER_STYLE, 3)] {
        assert_indicators(&batch.body, style, want, PAINT_TIMEOUT);
    }

    batch.trigger.cancel();

    assert_indicators(&batch.body, CANCELLED_STYLE, 3, PAINT_TIMEOUT);
    assert_indicators(&batch.body, ERROR_STYLE, 1, Duration::ZERO);
    assert_indicators(&batch.body, SPINNER_STYLE, 0, Duration::ZERO);
    assert_indicators(&batch.body, SUCCESS_STYLE, 1, Duration::ZERO);

    let cancelled = format!("{ERROR_PREFIX}{CANCELLED_ERROR}");
    let expected = format!(
        "{}{}{}{}{}{}",
        section(OK_TOOL, "ok:a"),
        section(PARKJOB_TOOL, &cancelled),
        section(PARKJOB_HL_TOOL, &cancelled),
        section(PARTIAL_TOOL, &format!("{ERROR_PREFIX}{PARTIAL_ERR}")),
        section(BOOM_TOOL, &format!("{ERROR_PREFIX}{BOOM_ERR}")),
        summary_mixed(1, 5, 4)
    );
    let settled = batch
        .result
        .recv_timeout(BATCH_RESULT_TIMEOUT)
        .expect("batch must settle instead of hanging on its cancelled children");
    assert_eq!(settled, Err(expected));
}

/// Esc pressed before the batch is even dispatched: the handler still runs
/// and `gather` runs every fun it was handed, so only the batch itself can
/// stop a swept child from running anyway. The handler is doomed from its
/// first line, so on a starved machine the watchdog may kill it before the
/// cancel hook paints anything. That is why we only check what holds either
/// way: an error comes back and nothing was dispatched.
#[test]
fn cancelled_batch_dispatches_nothing() {
    let (reg, _host) = load_batch_host();
    run_cancelled_batch(
        &reg,
        json!([{ "tool": OK_TOOL, "parameters": { "tag": "a" } }]),
    )
    .expect_err("a cancelled batch is an error reply");
    assert!(
        recorded_calls(&reg).is_empty(),
        "a batch cancelled before it starts must dispatch nothing"
    );
}

#[test]
fn flat_nested_and_merged_params_normalize_identically() {
    let (reg, _host) = load_batch_host();
    run_batch(
        &reg,
        json!([
            { "tool": "ok", "tag": "flat", "n": 1 },
            { "tool": "ok", "parameters": { "tag": "nested", "n": 1 } },
            { "tool": "ok", "parameters": { "tag": "merged" }, "n": 1 },
        ]),
    )
    .expect("batch failed");

    let mut calls = recorded_calls(&reg);
    assert_eq!(calls.len(), 3);
    calls.sort_by_key(|c| c["params"]["tag"].as_str().unwrap_or("").to_owned());
    assert_eq!(calls[0]["params"], json!({ "tag": "flat", "n": 1 }));
    assert_eq!(calls[1]["params"], json!({ "tag": "merged", "n": 1 }));
    assert_eq!(calls[2]["params"], json!({ "tag": "nested", "n": 1 }));
}

/// The batch plugin strips GPT's `functions.` prefix in Lua so child
/// lookups and the nested-batch guard key on the canonical name.
#[test]
fn functions_prefix_stripped_from_child_tool_names() {
    let (reg, _host) = load_batch_host();
    let out = run_batch(
        &reg,
        json!([
            { "tool": "functions.ok", "parameters": { "tag": "a" } },
            { "tool": "functions.batch", "parameters": { "tool_calls": [] } },
        ]),
    )
    .expect("batch failed");
    let expected = format!(
        "{}{}{}",
        section("ok", "ok:a"),
        section("batch", &format!("{ERROR_PREFIX}{NESTED_ERROR}")),
        summary_mixed(1, 2, 1)
    );
    assert_eq!(out, expected);
    let calls = recorded_calls(&reg);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["tool"], json!("ok"));
}

#[test_case::test_case(json!([]), EMPTY_ERROR ; "empty_list")]
#[test_case::test_case(json!([{ "tool": "ok", "parameters": { "tag": "x" }, "tag": "y" }]), "duplicate parameter 'tag'" ; "duplicate_key")]
fn invalid_input_errors_without_dispatch(tool_calls: Value, expected_err: &str) {
    let (reg, _host) = load_batch_host();
    let err = run_batch(&reg, tool_calls).unwrap_err();
    assert!(err.contains(expected_err), "got: {err}");
    assert!(
        recorded_calls(&reg).is_empty(),
        "nothing must be dispatched"
    );
}

#[test]
fn nested_batch_rejected_without_dispatch() {
    let (reg, _host) = load_batch_host();
    let out = run_batch(
        &reg,
        json!([
            { "tool": "batch", "parameters": { "tool_calls": [] } },
            { "tool": "ok", "parameters": { "tag": "a" } },
        ]),
    )
    .expect("batch failed");
    let expected = format!(
        "{}{}{}",
        section("batch", &format!("{ERROR_PREFIX}{NESTED_ERROR}")),
        section("ok", "ok:a"),
        summary_mixed(1, 2, 1)
    );
    assert_eq!(out, expected);
    let calls = recorded_calls(&reg);
    assert_eq!(calls.len(), 1, "nested batch must not be dispatched");
    assert_eq!(calls[0]["tool"], json!("ok"));
}

#[test]
fn overflow_entries_discarded_with_section() {
    let (reg, _host) = load_batch_host();
    let entries: Vec<Value> = (0..MAX_BATCH_SIZE + 1)
        .map(|i| json!({ "tool": "ok", "parameters": { "tag": i.to_string() } }))
        .collect();
    let out = run_batch(&reg, json!(entries)).expect("batch failed");
    assert!(
        out.contains(&format!("{ERROR_PREFIX}{DISCARDED_ERROR}")),
        "got: {out}"
    );
    assert!(
        out.ends_with(&summary_mixed(MAX_BATCH_SIZE, MAX_BATCH_SIZE + 1, 1)),
        "got: {out}"
    );
    assert_eq!(
        recorded_calls(&reg).len(),
        MAX_BATCH_SIZE,
        "only the first {MAX_BATCH_SIZE} entries may dispatch"
    );
}

/// One exact-string assertion pins the llm output contract: success
/// sections, error sections (child failure and unknown tool), input order,
/// and the mixed summary line.
#[test]
fn mixed_success_and_error_keeps_input_order() {
    let (reg, _host) = load_batch_host();
    let out = run_batch(
        &reg,
        json!([
            { "tool": "ok", "parameters": { "tag": "a" } },
            { "tool": "boom", "parameters": {} },
            { "tool": "nope", "parameters": {} },
            { "tool": "ok", "parameters": { "tag": "b" } },
        ]),
    )
    .expect("batch failed");
    let expected = format!(
        "{}{}{}{}{}",
        section("ok", "ok:a"),
        section("boom", &format!("{ERROR_PREFIX}{BOOM_ERR}")),
        section("nope", &format!("{ERROR_PREFIX}unknown tool: nope")),
        section("ok", "ok:b"),
        summary_mixed(2, 4, 2)
    );
    assert_eq!(out, expected);
}

/// `park` blocks until `release` runs: completion order is release-first,
/// yet sections must come out in input order. Also proves real overlap
/// (serial execution would deadlock this test).
#[test]
fn children_overlap_and_output_keeps_input_order() {
    let (reg, _host) = load_batch_host();
    let out = run_batch(
        &reg,
        json!([
            { "tool": "park", "parameters": {} },
            { "tool": "release", "parameters": {} },
        ]),
    )
    .expect("batch failed");
    let expected = format!(
        "{}{}{}",
        section("park", "parked_done"),
        section("release", "released_done"),
        summary_all_ok(2)
    );
    assert_eq!(out, expected);
}

fn restore_snapshot_lines(
    host: &PluginHost,
    input: Value,
    output: &str,
    state: Option<Value>,
) -> Vec<Vec<(String, SpanStyle)>> {
    restore_snapshot_lines_opts(host, input, output, state, Vec::new())
}

fn restore_snapshot_lines_opts(
    host: &PluginHost,
    input: Value,
    output: &str,
    state: Option<Value>,
    clicks: Vec<usize>,
) -> Vec<Vec<(String, SpanStyle)>> {
    snapshot_lines(&restore_snapshot(host, input, output, state, clicks))
}

fn restore_snapshot(
    host: &PluginHost,
    input: Value,
    output: &str,
    state: Option<Value>,
    clicks: Vec<usize>,
) -> BufferSnapshot {
    let handle = host.event_handle();
    let (tx, mut rx) = unbounded_channel();
    handle.request_restore(
        maki_lua::RestoreItem {
            tool: Arc::from(BATCH_TOOL),
            tool_use_id: BATCH_ID.to_owned(),
            output: output.to_owned(),
            input,
            is_error: false,
            tool_output_lines: ToolOutputLines::default(),
            theme_gen: None,
            clicks,
            state,
            task_id: None,
            session_id: None,
            reason: maki_lua::RestoreReason::default(),
        },
        EventSender::new(tx, 0),
    );
    handle.wait_restore_complete_for_test();
    barrier(host);
    drain_snapshots(&mut rx, BATCH_ID)
        .pop()
        .expect("no snapshot emitted")
}

/// The empty LoadSource drains the async gate, so spawned follow-ups
/// (highlight rewrites etc.) finish before we read snapshots.
fn barrier(host: &PluginHost) {
    host.load_source("barrier", "").unwrap();
}

fn drain_snapshots(rx: &mut UnboundedReceiver<Envelope>, tool_use_id: &str) -> Vec<BufferSnapshot> {
    iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|env| match env.event {
            AgentEvent::ToolSnapshot { id, snapshot, .. } => {
                assert_eq!(id, tool_use_id);
                Some(snapshot)
            }
            _ => None,
        })
        .collect()
}

/// The rows a client [`SCREEN_COLS`] wide draws.
fn snapshot_lines(snapshot: &BufferSnapshot) -> Vec<Vec<(String, SpanStyle)>> {
    let spans = |line: &SnapshotLine| {
        line.spans
            .iter()
            .map(|s| (s.text.clone(), s.style.clone()))
            .collect()
    };
    match Documents::default().lay_out(&snapshot.lines, SCREEN_COLS) {
        Some(drawn) => drawn.lines.iter().map(|line| spans(line)).collect(),
        None => snapshot.lines.iter().map(spans).collect(),
    }
}

/// A rule fills the screen, so it reads as one [`RULE_CHAR`] here.
fn line_texts(lines: &[Vec<(String, SpanStyle)>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            let text: String = l.iter().map(|(t, _)| t.as_str()).collect();
            if text.starts_with(RULE_CHAR) {
                child_rule()
            } else {
                text
            }
        })
        .collect()
}

fn line_cols(line: &[(String, SpanStyle)]) -> usize {
    line.iter().map(|(text, _)| text.chars().count()).sum()
}

fn lines_text(lines: &[Vec<(String, SpanStyle)>]) -> String {
    line_texts(lines).join("\n")
}

/// Pins the child header contract: indicator span, `{tool}> ` prefix in
/// `tool_prefix` style, the child's own header spans, then the persisted
/// annotation like standalone (`push_header` in tool_display.rs).
#[test]
fn restore_with_state_renders_child_header_contract() {
    let (_reg, host) = load_batch_host();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [{ "tool": "hdrtool", "parameters": { "x": "A" } }] }),
        "irrelevant",
        Some(json!({ "children": [
            { "tool": "hdrtool", "status": "success", "output": "line one\nline two", "annotation": "12 lines" }
        ] })),
    );
    let header = &lines[0];
    assert_eq!(
        header[0],
        ("● ".to_owned(), SpanStyle::Named("tool_success".to_owned()))
    );
    assert_eq!(
        header[1],
        (
            "hdrtool> ".to_owned(),
            SpanStyle::Named("tool_prefix".to_owned())
        )
    );
    assert_eq!(header[2].0, "H:A", "child's own header spans must follow");
    assert_eq!(
        header.last().unwrap(),
        &(
            " (12 lines)".to_owned(),
            SpanStyle::Named("tool_annotation".to_owned())
        ),
        "persisted annotation ends the header"
    );

    let text = lines_text(&lines);
    assert!(text.contains("line one"), "body from state: {text}");
    assert!(text.contains("line two"), "body from state: {text}");
}

/// `tool_search` and MCP tools have no plugin to ask, yet a child must
/// still look like the standalone call: its summary as the header (not
/// the tool name twice) and, for `tool_search`, a markdown body. The stub
/// host has no MCP at all; the view is a function of name and input alone.
#[test_case::test_case("tool_search", json!({ "query": "find prs" }), "find prs", "• srv__thing" ; "tool_search_markdown")]
#[test_case::test_case("srv__thing",  json!({}),                      "mcp: srv.thing", "- `srv__thing`" ; "mcp_plain")]
fn rust_routed_child_renders_like_standalone(tool: &str, params: Value, header: &str, body: &str) {
    let (_reg, host) = load_batch_host();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [{ "tool": tool, "parameters": params }] }),
        "irrelevant",
        Some(json!({ "children": [
            { "tool": tool, "status": "success", "output": "- `srv__thing`" }
        ] })),
    );
    assert_eq!(
        lines[0][1..],
        [
            (
                format!("{tool}> "),
                SpanStyle::Named("tool_prefix".to_owned())
            ),
            (header.to_owned(), SpanStyle::Named("tool".to_owned())),
        ]
    );
    let rendered: String = lines[1][1..].iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(rendered, body);
    assert_eq!(lines.len(), 2);
}

/// The client folds each Markdown child on its own, and a click on the note of
/// one opens that one alone.
#[test]
fn a_click_on_the_note_of_a_markdown_child_opens_that_child() {
    const NOTE: &str = "(click to expand)";
    let (_reg, host) = load_batch_host();
    let output = |name: &str| {
        (0..20)
            .map(|n| format!("- {name}{n}\n"))
            .collect::<String>()
    };
    let call = json!({ "tool": "tool_search", "parameters": { "query": "find prs" } });
    let restore = |clicks| {
        restore_snapshot(
            &host,
            json!({ "tool_calls": [call, call] }),
            "irrelevant",
            Some(json!({ "children": [
                { "tool": "tool_search", "status": "success", "output": output("a") },
                { "tool": "tool_search", "status": "success", "output": output("b") },
            ] })),
            clicks,
        )
    };
    let notes = |snapshot: &BufferSnapshot| -> Vec<usize> {
        let drawn = snapshot_lines(snapshot);
        (0..drawn.len())
            .filter(|&row| lines_text(&drawn[row..=row]).ends_with(NOTE))
            .collect()
    };

    let folded = restore(Vec::new());
    let [_, second] = notes(&folded)[..] else {
        panic!("each child folds: {}", lines_text(&snapshot_lines(&folded)));
    };
    let drawn = Documents::default().lay_out(&folded.lines, SCREEN_COLS);
    let source = drawn.unwrap().sources[second];

    let opened = restore(vec![source + 1]);
    let text = lines_text(&snapshot_lines(&opened));
    assert_eq!(notes(&opened).len(), 1, "{text}");
    assert!(text.contains("b19") && !text.contains("a19"), "{text}");
}

/// Errors render like standalone: red `●` indicator and the plain body,
/// without the llm-only `[ERROR]` prefix or a red body.
#[test]
fn restore_error_child_renders_error_style() {
    let (_reg, host) = load_batch_host();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [{ "tool": "ok", "parameters": {} }] }),
        "irrelevant",
        Some(json!({ "children": [
            { "tool": "ok", "status": "error", "output": "it broke" }
        ] })),
    );
    assert_eq!(
        lines[0][0],
        ("● ".to_owned(), SpanStyle::Named("tool_error".to_owned()))
    );
    let text = lines_text(&lines);
    assert!(text.contains("it broke"), "got: {text}");
    assert!(
        !text.contains(ERROR_PREFIX),
        "UI body must not carry the llm error prefix: {text}"
    );
    let body_spans: Vec<_> = lines[1..].iter().flatten().collect();
    assert!(
        body_spans
            .iter()
            .all(|(_, style)| *style != SpanStyle::Named("tool_error".to_owned())),
        "error body must render plain, not red: {body_spans:?}"
    );
}

/// A batch child's body is the child tool's own restore view, including
/// its ToolView truncation notice.
#[test]
fn restore_child_body_equals_child_restore_view() {
    let (_reg, host) = load_batch_host();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [{ "tool": "viewer", "parameters": {} }] }),
        "irrelevant",
        Some(json!({ "children": [
            { "tool": "viewer", "status": "success", "output": "l1\nl2\nl3\nl4\nl5" }
        ] })),
    );
    let text = lines_text(&lines);
    assert!(text.contains("l1"), "visible head line: {text}");
    assert!(text.contains("l2"), "visible head line: {text}");
    assert!(
        !text.contains("l3"),
        "lines beyond the child's own cap stay hidden: {text}"
    );
    assert!(
        text.contains("... (3 lines) (click to expand)"),
        "the child's own ToolView notice must render: {text}"
    );
}

/// A subagent stopped on its own was cut short, not broken: it wears the
/// cancelled mark like a child a whole-batch Esc cut, and keeps it after a
/// reload. The notes for the model ahead of the stop change nothing.
#[test_case("" ; "bare")]
#[test_case(RESUME_NOTE ; "behind_the_resume_hint")]
#[test_case(&format!("{FOREGROUND_NOTE}{RESUME_NOTE}") ; "behind_the_foreground_note")]
fn a_stopped_child_reads_cancelled_and_keeps_it_on_restore(notes: &str) {
    let (reg, host) = load_batch_host();
    let calls = json!([
        { "tool": STOPPED_TOOL, "parameters": { "notes": notes } },
        { "tool": BOOM_TOOL, "parameters": {} },
    ]);
    let state = run_batch_state(&reg, calls.clone());
    let lines = restore_snapshot_lines(&host, batch_input(calls), "irrelevant", Some(state));
    let marks: Vec<SpanStyle> = lines
        .iter()
        .filter_map(|line| line.first())
        .filter(|(text, _)| text == FINISHED_ICON)
        .map(|(_, style)| style.clone())
        .collect();
    assert_eq!(
        marks,
        [CANCELLED_STYLE, ERROR_STYLE].map(|style| SpanStyle::Named(style.to_owned()))
    );
}

/// A moved batch stays a board once settled, and after a reload: each result
/// already reached the model as a notice, so the full report would only
/// repeat them. A failure keeps its newest row, which may wrap but
/// never bury the board, and a stop or a success shows just its header.
#[test]
fn a_moved_batch_stays_a_board_once_settled() {
    let (_reg, host) = load_batch_host();
    let long = "x".repeat(HUGE_ERROR_COLS);
    let lines = restore_snapshot_lines(
        &host,
        batch_input(json!([
            { "tool": OK_TOOL, "parameters": {} },
            { "tool": BOOM_TOOL, "parameters": {} },
            { "tool": STOPPED_TOOL, "parameters": {} },
        ])),
        "irrelevant",
        Some(json!({ "moved": true, "children": [
            { "tool": OK_TOOL, "status": STATUS_SUCCESS, "output": PLAIN_OUTPUT },
            { "tool": BOOM_TOOL, "status": STATUS_ERROR, "output": format!("{BOOM_ERR}\n{long}") },
            { "tool": STOPPED_TOOL, "status": STATUS_ERROR, "output": STOPPED_ERR, "stopped": true },
        ] })),
    );
    let texts = line_texts(&lines);
    let reason = &texts[3];
    let screen_line = line_cols(&lines[1]);
    assert!(reason.ends_with(ELLIPSIS), "{reason}");
    assert!((screen_line + 1..HUGE_ERROR_COLS).contains(&line_cols(&lines[3])));
    assert_eq!(
        texts,
        [
            child_header(FINISHED_ICON, OK_TOOL),
            child_rule(),
            child_header(FINISHED_ICON, BOOM_TOOL),
            reason.clone(),
            child_rule(),
            child_header(FINISHED_ICON, STOPPED_TOOL),
        ]
    );
}

/// A click opens a folded child and a click on its header folds it again,
/// on a moved board and for a subagent in a settled report alike. The batch
/// header reaches only children drawn in full, so a folded one never toggles
/// out of sight and still opens collapsed. The rule before it stays
/// put, so the header stays where it was clicked.
#[test_case(true, &[SECOND_VIEWER_ROW], true ; "a_click_opens_a_folded_board_child")]
#[test_case(true, &[SECOND_VIEWER_ROW, SECOND_VIEWER_ROW], false ; "its_header_folds_the_board_child_again")]
#[test_case(true, &[0, SECOND_VIEWER_ROW], true ; "the_batch_header_leaves_folded_board_children_alone")]
#[test_case(false, &[SECOND_VIEWER_ROW], true ; "a_click_opens_a_folded_subagent")]
#[test_case(false, &[SECOND_VIEWER_ROW, SECOND_VIEWER_ROW], false ; "its_header_folds_the_subagent_again")]
#[test_case(false, &[0, SECOND_VIEWER_ROW], true ; "the_batch_header_leaves_folded_subagents_alone")]
fn clicks_open_and_fold_folded_children(moved: bool, clicks: &[usize], opened: bool) {
    let (_reg, host) = load_batch_host();
    let (input, mut state) = two_truncated_viewers();
    if moved {
        state["moved"] = json!(true);
    } else {
        for child in state["children"].as_array_mut().unwrap() {
            child["subagent"] = json!(true);
        }
    }
    let text = lines_text(&restore_snapshot_lines_opts(
        &host,
        input,
        "irrelevant",
        Some(state),
        clicks.to_vec(),
    ));
    assert_eq!(text.contains("b1"), opened, "{text}");
    assert!(!text.contains("a1") && !text.contains("b5"), "{text}");
}

/// A child opened while the batch ran restores open, so clicks recorded
/// after it replay on the layout they were measured against. A state saved
/// before `open` existed restores the child folded.
#[test_case(true ; "a_child_saved_open_restores_open")]
#[test_case(false ; "an_old_state_restores_folded")]
fn restore_keeps_children_opened_while_running(saved_open: bool) {
    let (_reg, host) = load_batch_host();
    let (input, mut state) = two_truncated_viewers();
    for child in state["children"].as_array_mut().unwrap() {
        child["subagent"] = json!(true);
    }
    if saved_open {
        state["children"][1]["open"] = json!(true);
    }
    let text = lines_text(&restore_snapshot_lines(
        &host,
        input,
        "irrelevant",
        Some(state),
    ));
    assert_eq!(text.contains("b1"), saved_open, "{text}");
    assert!(!text.contains("a1"), "{text}");
}

#[test]
fn usage_renders_inline_on_matching_child() {
    let (reg, host) = load_batch_host();
    let (state, snapshots) = exec_batch_live(
        &host,
        &reg,
        json!([
            { "tool": "used", "parameters": {} },
            { "tool": "ok", "parameters": { "tag": "b" } }
        ]),
    );
    assert_eq!(state["children"][0]["usage"], CHILD_USAGE);

    let lines = snapshot_lines(snapshots.last().expect("no snapshot emitted"));
    let header = &lines[0];
    assert_eq!(
        &header[header.len() - 2..],
        [
            (
                " (model-x)".to_owned(),
                SpanStyle::Named("tool_annotation".to_owned())
            ),
            (
                format!("  {CHILD_USAGE}"),
                SpanStyle::Named("dim".to_owned())
            ),
        ],
        "usage closes the child header, after the annotation"
    );
    let text = lines_text(&lines);
    assert_eq!(
        text.matches(CHILD_USAGE).count(),
        1,
        "usage belongs to one child only: {text}"
    );
}

/// A child can annotate more than once (a task child streams its model,
/// then its completion note arrives on the same channel); batch joins
/// them on the child header in order.
#[test]
fn annotations_append_on_child_in_order() {
    let (reg, _host) = load_batch_host();
    let state = run_batch_state(&reg, json!([{ "tool": "annotated", "parameters": {} }]));
    assert_eq!(
        state["children"][0]["annotation"],
        json!("model-x · 5 lines")
    );
}

/// Throwing child header/restore callbacks degrade that child to plain
/// rendering without failing the batch.
#[test]
fn throwing_child_callbacks_degrade_to_plain() {
    let (_reg, host) = load_batch_host();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [
            { "tool": "badhdr", "parameters": {} },
            { "tool": "badrestore", "parameters": {} },
        ] }),
        "irrelevant",
        Some(json!({ "children": [
            { "tool": "badhdr", "status": "success", "output": "hdr body" },
            { "tool": "badrestore", "status": "success", "output": "restore body" },
        ] })),
    );
    let text = lines_text(&lines);
    assert!(text.contains("badhdr> "), "plain-name header: {text}");
    assert!(text.contains("hdr body"), "body still renders: {text}");
    assert!(text.contains("restore body"), "plain body fallback: {text}");
}

/// No state: parse `## tool` sections from the LLM output.
#[test]
fn restore_without_state_parses_llm_sections() {
    let (_reg, host) = load_batch_host();
    let stored = format!(
        "{}{}{}",
        section("hdrtool", "line one\nline two"),
        section("ok", &format!("{ERROR_PREFIX}{BOOM_ERR}")),
        summary_mixed(1, 2, 1)
    );
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [
            { "tool": "hdrtool", "parameters": { "x": "A" } },
            { "tool": "ok", "parameters": {} },
        ] }),
        &stored,
        None,
    );
    assert_eq!(lines[0][2].0, "H:A", "child header fn still applies");
    let text = lines_text(&lines);
    assert!(
        lines.iter().any(|l| l
            .iter()
            .any(|(_, s)| *s == SpanStyle::Named("tool_error".into()))),
        "[ERROR] section maps to error status: {lines:?}"
    );
    assert!(text.contains("line one"), "body from section: {text}");
    assert!(text.contains(BOOM_ERR), "error body: {text}");
    assert!(
        !text.contains(ERROR_PREFIX),
        "llm error prefix must not render: {text}"
    );
    assert!(
        !text.contains("successfully"),
        "summary line must not render: {text}"
    );
}

/// A body line that looks like the next section header, but is not
/// preceded by the blank line `render_llm` always emits, must stay body
/// text instead of splitting the section early.
#[test]
fn restore_without_state_keeps_header_lookalike_in_body() {
    let (_reg, host) = load_batch_host();
    let stored = format!(
        "{}{}{}",
        section("ok", "body line\n## hdrtool\nbody tail"),
        section("hdrtool", "real body"),
        summary_all_ok(2)
    );
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [
            { "tool": "ok", "parameters": {} },
            { "tool": "hdrtool", "parameters": { "x": "A" } },
        ] }),
        &stored,
        None,
    );
    let text = lines_text(&lines);
    assert!(text.contains("## hdrtool"), "lookalike stays body: {text}");
    assert!(text.contains("body tail"), "section 1 intact: {text}");
    assert!(text.contains("real body"), "section 2 body: {text}");
    assert!(
        !text.contains("successfully"),
        "parsed path, not legacy fallback: {text}"
    );
}

/// Unparseable output: raw text as one plain body.
#[test]
fn restore_without_state_falls_back_to_raw_output() {
    let (_reg, host) = load_batch_host();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [{ "tool": "ok", "parameters": { "tag": "a" } }] }),
        "not the section format",
        None,
    );
    let text = lines_text(&lines);
    assert!(text.contains("ok> "), "header from input: {text}");
    assert!(text.contains("not the section format"), "raw body: {text}");
}

/// Two viewer children, five lines each, long enough that both start
/// truncated with a "(click to expand)" notice.
fn two_truncated_viewers() -> (Value, Value) {
    let input = json!({ "tool_calls": [
        { "tool": "viewer", "parameters": {} },
        { "tool": "viewer", "parameters": {} },
    ] });
    let state = json!({ "children": [
        { "tool": "viewer", "status": "success", "output": "a1\na2\na3\na4\na5" },
        { "tool": "viewer", "status": "success", "output": "b1\nb2\nb3\nb4\nb5" },
    ] });
    (input, state)
}

/// A replayed click row must reach exactly the child it lands on and run
/// its real toggle. Two regressions pinned here: the async `buf:click`
/// held the child userdata borrow across the handler, silently dropping
/// the click, and the `{row=0}` replay toggled every child instead of the
/// clicked one.
#[test]
fn replayed_click_expands_only_the_clicked_child() {
    let (_reg, host) = load_batch_host();
    let (input, state) = two_truncated_viewers();

    // Rows are 1-based (row 0 = header), so snapshot line i = row i+1.
    // Find child2's notice dynamically so layout changes can't break this.
    let collapsed = restore_snapshot_lines(&host, input.clone(), "irrelevant", Some(state.clone()));
    let notice_row = 1 + collapsed
        .iter()
        .enumerate()
        .filter(|(_, l)| l.iter().any(|(t, _)| t.contains("(click to expand)")))
        .nth(1)
        .map(|(i, _)| i)
        .expect("second child's truncation notice");

    let text = lines_text(&restore_snapshot_lines_opts(
        &host,
        input.clone(),
        "irrelevant",
        Some(state.clone()),
        vec![notice_row],
    ));
    assert!(text.contains("b5"), "clicked child expands: {text}");
    assert!(!text.contains("a3"), "other child stays truncated: {text}");
    assert!(
        text.contains("(click to expand)"),
        "other child keeps its notice: {text}"
    );

    // A second click inside the now-expanded child collapses it again.
    let text = lines_text(&restore_snapshot_lines_opts(
        &host,
        input,
        "irrelevant",
        Some(state),
        vec![notice_row, notice_row],
    ));
    assert!(!text.contains("b3"), "second click collapses: {text}");
}

/// Row 0 is the batch header: a click there fans out to every child.
/// The second click must collapse again, pinning the broadcast as a real
/// toggle rather than an expand-all.
#[test]
fn header_click_toggles_all_children() {
    let (_reg, host) = load_batch_host();
    let (input, state) = two_truncated_viewers();

    let text = lines_text(&restore_snapshot_lines_opts(
        &host,
        input.clone(),
        "irrelevant",
        Some(state.clone()),
        vec![0],
    ));
    assert!(
        text.contains("a5") && text.contains("b5"),
        "header click expands every child: {text}"
    );

    let text = lines_text(&restore_snapshot_lines_opts(
        &host,
        input,
        "irrelevant",
        Some(state),
        vec![0, 0],
    ));
    assert!(
        !text.contains("a3") && !text.contains("b3"),
        "second header click collapses every child: {text}"
    );
}

fn child_header(icon: &str, tool: &str) -> String {
    format!("{icon}{tool}> {tool}")
}

fn body_line(text: &str) -> String {
    format!("{BODY_INDENT}{text}")
}

/// The dim row between two children, as [`line_texts`] shows it.
fn child_rule() -> String {
    RULE_CHAR.to_string()
}

/// The host of a remote session has no terminal of its own, so it cannot know how wide
/// the rule has to be.
#[test_case(60 ; "narrow")]
#[test_case(140 ; "wide")]
fn a_rule_is_as_wide_as_the_screen_of_whoever_shows_it(cols: u16) {
    let (_reg, host) = load_batch_host();
    let call = json!({ "tool": OK_TOOL, "parameters": {} });
    let child = json!({ "tool": OK_TOOL, "status": STATUS_SUCCESS, "output": "a1" });
    let batch = restore_snapshot(
        &host,
        json!({ "tool_calls": [call, call] }),
        "irrelevant",
        Some(json!({ "children": [child, child] })),
        Vec::new(),
    );

    let mut documents = Documents::default();
    let drawn = documents.lay_out(&batch.lines, cols).expect(LAID_OUT);
    let mut spans = drawn.lines.iter().flat_map(|line| &line.spans);
    let rule = spans.find(|span| span.text.starts_with(RULE_CHAR));

    // The right edge keeps as much free as the gutter takes on the left.
    let width = rule.expect(LAID_OUT).text.chars().count();
    assert_eq!(width, usize::from(cols) - 2);
}

/// A row that a card laid out keeps its result at the right edge of the client's
/// own screen.
#[test_case(60 ; "narrow")]
#[test_case(140 ; "wide")]
fn a_card_row_is_cut_for_the_screen_of_whoever_shows_it(cols: u16) {
    const CARD_TOOL: &str = "card";
    const CARD_SRC: &str = r#"
maki.api.register_tool({
  name = "card",
  description = "child whose restore lays out a row",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  restore = function(_, output)
    local buf = maki.ui.buf()
    buf:line({ { output }, { "  " }, { "1 line" }, layout = { type = "row", tail = 2, flush = true } })
    return buf
  end,
  handler = function() return "unused" end,
})
"#;
    let (_reg, host) = load_batch_host_with(CARD_SRC);
    let long = "x".repeat(HUGE_ERROR_COLS);
    let batch = restore_snapshot(
        &host,
        batch_input(json!([{ "tool": CARD_TOOL, "parameters": {} }])),
        "irrelevant",
        Some(json!({ "moved": true, "children": [
            { "tool": CARD_TOOL, "status": STATUS_ERROR, "output": long },
        ] })),
        Vec::new(),
    );

    let mut documents = Documents::default();
    let drawn = documents.lay_out(&batch.lines, cols).expect(LAID_OUT);
    let spans = drawn.lines[1].spans.iter();
    let card: String = spans.map(|span| span.text.as_str()).collect();
    assert!(card.ends_with(&format!("x{ELLIPSIS}  1 line")), "{card}");
    assert_eq!(card.chars().count(), usize::from(cols) - 2);
}

/// A rule parts every pair of children, short ones included, on a
/// board as in a settled report, so the spacing never changes as the batch
/// settles or a child opens. Nothing ever trails the last child.
#[test_case(false ; "in_a_settled_report")]
#[test_case(true ; "on_a_board")]
fn a_rule_parts_every_pair_of_children(moved: bool) {
    let outputs = ["a1", "b1", "c1"];
    let (_reg, host) = load_batch_host();
    let calls: Vec<Value> = outputs
        .iter()
        .map(|_| json!({ "tool": OK_TOOL, "parameters": {} }))
        .collect();
    let children: Vec<Value> = outputs
        .iter()
        .map(|output| json!({ "tool": OK_TOOL, "status": STATUS_SUCCESS, "output": output }))
        .collect();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": calls }),
        "irrelevant",
        Some(json!({ "moved": moved, "children": children })),
    );
    let mut expected = Vec::new();
    for (i, output) in outputs.iter().enumerate() {
        if i > 0 {
            expected.push(child_rule());
        }
        expected.push(child_header(FINISHED_ICON, OK_TOOL));
        if !moved {
            expected.push(body_line(output));
        }
    }
    assert_eq!(line_texts(&lines), expected);
}

/// A subagent's answer is for the model to sum up, so its child stays folded
/// once the batch settles, the way the board showed it, and the state keeps
/// it that way after a reload. A plain tool beside it still shows its body.
#[test]
fn a_settled_subagent_stays_folded_and_restores_folded() {
    let (reg, host) = load_batch_host();
    let (event_tx, mut events) = unbounded_channel();
    let event_tx = EventSender::new(event_tx, 0);
    let calls = json!([
        { "tool": SUBAGENT_TOOL, "parameters": {} },
        { "tool": OK_TOOL, "parameters": { "tag": "a" } },
    ]);
    let input = batch_input(calls.clone());
    let call = thread::spawn(move || {
        let ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(BATCH_ID));
        exec_with_ctx(&reg, BATCH_TOOL, input, &ctx)
            .expect("batch failed")
            .state()
            .cloned()
            .expect("no state on batch output")
    });
    let body = recv_live_buf(&mut events);
    let state = call.join().expect("batch thread");
    let expected = [
        child_header(FINISHED_ICON, SUBAGENT_TOOL),
        child_rule(),
        child_header(FINISHED_ICON, OK_TOOL),
        body_line("ok:a"),
    ];
    let live = poll_lines(&body, "the settled batch never drew its report", |l| {
        l.first() == Some(&expected[0])
    });
    assert_eq!(live, expected);
    let restored = restore_snapshot_lines(&host, batch_input(calls), "irrelevant", Some(state));
    assert_eq!(line_texts(&restored), expected);
}

/// A folded subagent that failed on its own keeps why, one row like on the
/// board, while a plain tool beside it still shows its body.
#[test]
fn a_failed_subagent_keeps_its_reason_when_folded() {
    let (_reg, host) = load_batch_host();
    let lines = restore_snapshot_lines(
        &host,
        batch_input(json!([
            { "tool": SUBAGENT_TOOL, "parameters": {} },
            { "tool": OK_TOOL, "parameters": {} },
        ])),
        "irrelevant",
        Some(json!({ "children": [
            { "tool": SUBAGENT_TOOL, "status": STATUS_ERROR, "output": BOOM_ERR, "subagent": true },
            { "tool": OK_TOOL, "status": STATUS_SUCCESS, "output": PLAIN_OUTPUT },
        ] })),
    );
    let expected: Vec<String> = [
        child_header(FINISHED_ICON, SUBAGENT_TOOL),
        body_line(BOOM_ERR),
        child_rule(),
        child_header(FINISHED_ICON, OK_TOOL),
    ]
    .into_iter()
    .chain(PLAIN_OUTPUT.lines().map(body_line))
    .collect();
    assert_eq!(line_texts(&lines), expected);
}

/// A running child's buf with the lines @LINES@, after @ON_TASK@ ran. When
/// clicked it returns the row the click reached.
const STREAMER_CHILD_SRC: &str = r#"
do
  local stubbed = maki.agent.call_tool
  maki.agent.call_tool = function(ctx, name, input, opts)
    if name ~= "@STREAMER@" then
      return stubbed(ctx, name, input, opts)
    end
    local row = maki.async.await(1, function(cb)
      local buf = maki.ui.buf()
      buf:on("click", function(ev)
        cb(ev.row)
      end)
      buf:set_lines(@LINES@)
      @ON_TASK@
      opts.on_live_buf(buf)
    end)
    return "@CLICKED@" .. row
  end
end
"#;

fn streamer_src(lines: &str, on_task: &str) -> String {
    STREAMER_CHILD_SRC
        .replace("@LINES@", lines)
        .replace("@ON_TASK@", on_task)
        .replace("@STREAMER@", STREAMER_TOOL)
        .replace("@OLD@", STREAM_OLD_LINE)
        .replace("@NOW@", STREAM_NOW_LINE)
        .replace("@CLICKED@", CLICKED_PREFIX)
}

fn poll_lines(body: &SharedBuf, what: &str, ready: impl Fn(&[String]) -> bool) -> Vec<String> {
    poll_until(what, || {
        let lines = line_texts(&snapshot_lines(&body.take()));
        ready(&lines).then_some(lines)
    })
}

/// While a sibling runs the batch is a status board with one row per child at
/// most: the running child and a child that failed show
/// their newest non-blank line, a finished one just its header. A click on
/// the running child's line reaches the row it really is in the child's own
/// buf, a click on a folded child opens it, and a click on the batch header
/// reaches neither, since both are cut. Once every child settled, the full
/// report comes back.
#[test]
fn live_batch_folds_finished_children_until_every_child_settles() {
    let src = streamer_src(r#"{ "@OLD@", "", "@NOW@", "" }"#, "");
    let (reg, host) = load_batch_host_with(&src);
    let (event_tx, mut events) = unbounded_channel();
    let event_tx = EventSender::new(event_tx, 0);
    let chat = MakiId::generate();
    let call = thread::spawn(move || {
        let ctx = ToolContext {
            session_id: Some(chat.into()),
            ..stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(BATCH_ID))
        };
        let input = batch_input(json!([
            { "tool": STREAMER_TOOL, "parameters": {} },
            { "tool": OK_TOOL, "parameters": { "tag": "a" } },
            { "tool": BOOM_LINES_TOOL, "parameters": {} },
        ]));
        exec_with_ctx(&reg, BATCH_TOOL, input, &ctx).map(output_text)
    });
    let body = recv_live_buf(&mut events);
    let ok_header = child_header(FINISHED_ICON, OK_TOOL);
    let boom_header = child_header(FINISHED_ICON, BOOM_LINES_TOOL);
    let now_line = body_line(STREAM_NOW_LINE);
    let board = poll_lines(
        &body,
        "the siblings never settled beside the running child",
        |l| {
            [&ok_header, &boom_header, &now_line]
                .iter()
                .all(|want| l.contains(*want))
        },
    );
    assert_eq!(
        board,
        [
            child_header(RUNNING_ICON, STREAMER_TOOL),
            now_line.clone(),
            child_rule(),
            ok_header.clone(),
            child_rule(),
            boom_header.clone(),
            body_line(BOOM_DETAIL),
        ]
    );
    assert_eq!(board[BATCH_NOW_ROW - 1], now_line);

    let ok_row = 1 + board.iter().position(|l| *l == ok_header).unwrap();
    host.event_handle()
        .request_click(chat, BATCH_ID.to_owned(), ok_row);
    let ok_line = body_line("ok:a");
    let opened = poll_lines(&body, "a click never opened the folded child", |l| {
        l.contains(&ok_line)
    });
    assert_eq!(
        opened,
        [
            child_header(RUNNING_ICON, STREAMER_TOOL),
            now_line,
            child_rule(),
            ok_header.clone(),
            ok_line.clone(),
            child_rule(),
            boom_header.clone(),
            body_line(BOOM_DETAIL),
        ]
    );

    // Clicks run in order, so had this one reached the streamer it would
    // answer with row 0 below.
    host.event_handle()
        .request_click(chat, BATCH_ID.to_owned(), 0);
    host.event_handle()
        .request_click(chat, BATCH_ID.to_owned(), BATCH_NOW_ROW);
    let clicked = format!("{CLICKED_PREFIX}{STREAM_NOW_ROW}");
    let expected = format!(
        "{}{}{}{}",
        section(STREAMER_TOOL, &clicked),
        section(OK_TOOL, "ok:a"),
        section(
            BOOM_LINES_TOOL,
            &format!("{ERROR_PREFIX}{BOOM_ERR}\n{BOOM_DETAIL}")
        ),
        summary_mixed(2, 3, 1)
    );
    assert_eq!(call.join().expect("batch thread"), Ok(expected));

    let streamer_done = child_header(FINISHED_ICON, STREAMER_TOOL);
    let report = poll_lines(&body, "the settled batch never drew its report", |l| {
        l.contains(&streamer_done)
    });
    assert_eq!(
        report,
        [
            streamer_done,
            body_line(&clicked),
            child_rule(),
            ok_header,
            ok_line,
            child_rule(),
            boom_header,
            body_line(BOOM_ERR),
            body_line(BOOM_DETAIL),
        ]
    );
}
/// A running subagent's card already keeps only the rows
/// `plugins.task.live_lines` asks for, so the board shows all of them, and a
/// click on one reaches its own row in the card.
#[test]
fn a_running_subagent_shows_its_whole_card() {
    const CLICKED_BATCH_ROW: usize = 3;
    const CLICKED_CARD_ROW: usize = 2;
    let src = streamer_src(
        r#"{ "@OLD@", "@NOW@" }"#,
        r#"opts.on_task("streamer-task")"#,
    );
    let (reg, host) = load_batch_host_with(&src);
    let (event_tx, mut events) = unbounded_channel();
    let event_tx = EventSender::new(event_tx, 0);
    let chat = MakiId::generate();
    let call = thread::spawn(move || {
        let ctx = ToolContext {
            session_id: Some(chat.into()),
            ..stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(BATCH_ID))
        };
        let input = batch_input(json!([{ "tool": STREAMER_TOOL, "parameters": {} }]));
        exec_with_ctx(&reg, BATCH_TOOL, input, &ctx).map(output_text)
    });
    let body = recv_live_buf(&mut events);
    let now_line = body_line(STREAM_NOW_LINE);
    let board = poll_lines(&body, "the card never reached the board", |l| {
        l.contains(&now_line)
    });
    assert_eq!(
        board,
        [
            child_header(RUNNING_ICON, STREAMER_TOOL),
            body_line(STREAM_OLD_LINE),
            now_line,
        ]
    );

    host.event_handle()
        .request_click(chat, BATCH_ID.to_owned(), CLICKED_BATCH_ROW);
    let output = call.join().expect("batch thread").expect("batch ok");
    assert!(
        output.contains(&format!("{CLICKED_PREFIX}{CLICKED_CARD_ROW}")),
        "{output}"
    );
}

/// The board cuts the rows of a running child, and a layout left on one of them
/// would take the rows of the next child for a part of its document.
#[test_case("" ; "its_newest_row")]
#[test_case(r#"opts.on_task("streamer-task")"# ; "the_whole_card_of_a_subagent")]
fn a_cut_row_of_a_document_goes_without_its_layout(on_task: &str) {
    let src = streamer_src(
        r#"{
          { { "@NOW@" }, layout = { type = "markdown", lines = 2 } },
          { { "" } },
          { layout = { type = "fold", lines = 2, max_lines = 1 } },
        }"#,
        on_task,
    );
    let (reg, host) = load_batch_host_with(&src);
    let (event_tx, mut events) = unbounded_channel();
    let event_tx = EventSender::new(event_tx, 0);
    let chat = MakiId::generate();
    let call = thread::spawn(move || {
        let ctx = ToolContext {
            session_id: Some(chat.into()),
            ..stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(BATCH_ID))
        };
        let input = batch_input(json!([{ "tool": STREAMER_TOOL, "parameters": {} }]));
        exec_with_ctx(&reg, BATCH_TOOL, input, &ctx).map(output_text)
    });
    let body = recv_live_buf(&mut events);
    let now_line = body_line(STREAM_NOW_LINE);

    let board = poll_until("the document never reached the board", || {
        let board = body.take();
        line_texts(&snapshot_lines(&board))
            .contains(&now_line)
            .then_some(board)
    });

    assert!(
        board
            .lines
            .iter()
            .all(|line| matches!(line.layout, Some(LineLayout::Row { .. }))),
        "{board:?}"
    );
    host.event_handle()
        .request_click(chat, BATCH_ID.to_owned(), BATCH_NOW_ROW);
    call.join().expect("batch thread").expect("batch ok");
}

/// Regression: an edit child's body must show the code change (old lines
/// in `diff_old`, new lines in `diff_new`), not the llm summary. Runs the
/// real edit and batch plugins. The extensionless path outside any real
/// filesystem pins the plain diff render: no async highlight rewrite (which
/// replaces these spans; covered at text level in real_plugins_restore.rs)
/// and no line numbers read back from disk.
#[test]
fn edit_child_body_renders_diff_not_summary() {
    let (_reg, host) = real_builtins();
    let lines = restore_snapshot_lines(
        &host,
        json!({ "tool_calls": [{ "tool": "edit", "parameters": {
            "path": "/nonexistent/f",
            "old_string": "let a = 1;",
            "new_string": "let a = 2;",
        } }] }),
        "irrelevant",
        Some(json!({ "children": [
            { "tool": "edit", "status": "success", "output": "edited /nonexistent/f" }
        ] })),
    );
    let spans: Vec<(String, SpanStyle)> = lines.into_iter().flatten().collect();
    let expected_spans = [
        ("- ", "diff_old_sign"),
        ("let a = 1;", "diff_old"),
        ("+ ", "diff_new_sign"),
        ("let a = 2;", "diff_new"),
    ];
    for (text, style) in expected_spans {
        let span = (text.to_owned(), SpanStyle::Named(style.into()));
        assert!(spans.contains(&span), "{text:?} in {style}: {spans:?}");
    }
    assert!(
        !spans
            .iter()
            .any(|(t, _)| t.contains("edited /nonexistent/f")),
        "summary must not be the body: {spans:?}"
    );
}

// --- Live execution snapshots (real dispatch, no call_tool stub) ---

/// Regression: child restores used to snapshot the first-created buf
/// instead of the batch root buf, letting a tiny header overwrite the
/// full batch render.
#[test]
fn async_highlight_tasks_never_shrink_and_reach_final_snapshot() {
    let snapshots = run_live_batch(HL_CHILD_SRC, "hl");
    let header_counts: Vec<usize> = snapshots
        .iter()
        .map(|s| s.text().matches("hl> ").count())
        .collect();
    assert!(
        header_counts.windows(2).all(|w| w[0] <= w[1]),
        "a later snapshot must never lose children: {header_counts:?}"
    );
    assert_eq!(
        header_counts.last(),
        Some(&2),
        "final snapshot must carry all children"
    );
    let last = snapshots.last().expect("at least one batch snapshot");
    let has_inline = last
        .lines
        .iter()
        .flat_map(|l| &l.spans)
        .any(|s| matches!(s.style, SpanStyle::Inline(_)));
    assert!(
        has_inline,
        "final snapshot must contain highlighted spans, got:\n{}",
        last.text()
    );
}

const PRINTER_TOOL: &str = "printer";

/// Prints a thousand lines at once and returns how often the batch was drawn for
/// them. The batch makes the first buf of the chunk.
const PRINTER_SRC: &str = r#"
local make_buf, batch_buf = maki.ui.buf, nil
local redraws, on_redraw = 0, nil
maki.ui.buf = function(...)
  local buf = make_buf(...)
  if not batch_buf then
    batch_buf = buf
    buf:on("change", function()
      redraws = redraws + 1
      local resume = on_redraw
      on_redraw = nil
      if resume then
        resume()
      end
    end)
  end
  return buf
end
maki.api.register_tool({
  name = "printer",
  description = "prints a lot at once",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local buf = maki.ui.buf()
    -- The batch draws itself for the new buf, and watches it from then on.
    maki.async.await(1, function(cb)
      on_redraw = cb
      ctx:live_buf(buf)
    end)
    local before = redraws
    maki.async.await(1, function(cb)
      on_redraw = cb
      for i = 1, 1000 do
        buf:line("line " .. i)
      end
    end)
    return tostring(redraws - before)
  end,
})
"#;

/// A redraw hands over the bodies of every child, so the lines one of them
/// prints must share it. It waits for a timer, which a host without a UI fires
/// too.
#[test_case(Interaction::Tty ; "in_a_ui")]
#[test_case(Interaction::None ; "headless")]
fn a_batch_is_drawn_once_for_all_a_child_prints_in_a_frame(interaction: Interaction) {
    let (reg, mut host) = load_with_batch_on(interaction, PRINTER_SRC);
    // Timers wait for the UI to take this.
    let _ui = (interaction == Interaction::Tty).then(|| host.take_ui_action_rx());
    let call = json!({ "tool": PRINTER_TOOL, "parameters": {} });
    let (state, _) = exec_batch_live(&host, &reg, json!([call]));
    assert_eq!(state["children"][0]["output"], "1", "{state}");
}

/// Restores that await async APIs (like bash highlighting its header)
/// must not throw out of the `get_tool` wrapper.
#[test]
fn child_restore_awaiting_async_api_keeps_its_body() {
    let snapshots = run_live_batch(&hl_child_src(CMD_TOOL), CMD_TOOL);
    let last = snapshots.last().expect("at least one batch snapshot");
    let text = last.text();
    assert!(
        text.contains("echo header-marker"),
        "child restore header must survive, got:\n{text}"
    );
}

const BATCH_ID: &str = "batch_id";
const SOLO_ID: &str = "solo_id";
const PROBE_FILE_NAME: &str = "probe.rs";
const PROBE_SOURCE: &str = "/* a\n b */\nfn main() {\n    println!(\"hi\");\n}\n";

const HL_CHILD_SRC: &str = r#"
local ToolView = require("maki.tool_view")
maki.api.register_tool({
  name = "hl",
  description = "styled header + async-highlight restore",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  header = function(input)
    local b = maki.ui.buf()
    b:set_lines({ { { "hl-header", "tool" } } })
    return b
  end,
  restore = function(input, output, is_error, rctx)
    local buf = maki.ui.buf()
    local view = ToolView.new(buf, { max_lines = 10, keep = "head" })
    view:set_highlight(output, "lua")
    view:finish()
    return buf
  end,
  handler = function() return "local x = 1" end,
})
"#;

/// A child whose restore awaits an async api inline, the way bash highlights
/// its header. Registered under `@TOOL@` so the same source can stand in for
/// whichever child a test needs.
const SYNC_HL_CHILD_SRC: &str = r#"
local ToolView = require("maki.tool_view")
maki.api.register_tool({
  name = "@TOOL@",
  description = "restore awaits maki.ui.highlight inline",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  restore = function(input, output, is_error, rctx)
    local buf = maki.ui.buf()
    local view = ToolView.new(buf, { max_lines = 10, keep = "tail" })
    local header = maki.ui.highlight("echo header-marker", "bash") or { { { "echo header-marker" } } }
    view:set_header(header)
    view:append(output)
    view:finish()
    return buf
  end,
  handler = function() return "cmd-output" end,
})
"#;

/// Real dispatch with a live event channel, so the tool streams its
/// snapshots the way it does in a session; the barrier lets async
/// highlights land before the last snapshot is read.
fn exec_live(
    host: &PluginHost,
    reg: &Arc<ToolRegistry>,
    tool_use_id: &str,
    tool: &str,
    input: &Value,
) -> (ToolExecResult, Vec<BufferSnapshot>) {
    let (tx, mut rx) = unbounded_channel();
    let event_tx = EventSender::new(tx, 0);
    let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(tool_use_id));
    ctx.registry = Arc::clone(reg);
    let inv = reg
        .get(tool)
        .unwrap_or_else(|| panic!("tool {tool} not registered"))
        .tool
        .parse(input)
        .expect("parse failed");
    let result = runtime().block_on(inv.execute(&ctx));
    barrier(host);
    (result, drain_snapshots(&mut rx, tool_use_id))
}

fn exec_batch_live(
    host: &PluginHost,
    reg: &Arc<ToolRegistry>,
    tool_calls: Value,
) -> (Value, Vec<BufferSnapshot>) {
    let (result, snapshots) = exec_live(host, reg, BATCH_ID, BATCH_TOOL, &batch_input(tool_calls));
    let state = result
        .output
        .expect("batch failed")
        .state()
        .cloned()
        .expect("no state on batch output");
    (state, snapshots)
}

/// Regression: two `edit` children on one file used to interleave their
/// read-modify-write and silently lose one edit. The dispatcher now holds a
/// per-file lock across each child's whole execution.
#[test]
fn parallel_edits_to_one_file_all_apply() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(EDIT_TARGET);
    std::fs::write(&path, format!("{MARKER_A}\n{MARKER_B}\n")).unwrap();

    let (reg, host) = real_builtins();
    let (state, _) = exec_batch_live(
        &host,
        &reg,
        json!([
            edit_call(&path, MARKER_A, EDITED_A),
            edit_call(&path, MARKER_B, EDITED_B),
        ]),
    );

    assert_eq!(
        child_statuses(&state),
        vec![STATUS_SUCCESS, STATUS_SUCCESS],
        "both edits must apply: {state}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{EDITED_A}\n{EDITED_B}\n")
    );
}

/// Overlapping edits cannot both apply, so the contract is that the loser
/// says so. Which one loses is the lock's business, not ours.
#[test]
fn overlapping_parallel_edits_fail_loudly() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(EDIT_TARGET);
    std::fs::write(&path, OVERLAP_SOURCE).unwrap();

    let (reg, host) = real_builtins();
    let (state, _) = exec_batch_live(
        &host,
        &reg,
        json!([
            edit_call(&path, OVERLAP_HEAD, OVERLAP_HEAD_NEW),
            edit_call(&path, OVERLAP_TAIL, OVERLAP_TAIL_NEW),
        ]),
    );

    let mut statuses = child_statuses(&state);
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        vec![STATUS_ERROR, STATUS_SUCCESS],
        "exactly one edit may win, and the other must say so: {state}"
    );
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(
        content == OVERLAP_SOURCE.replace(OVERLAP_HEAD, OVERLAP_HEAD_NEW)
            || content == OVERLAP_SOURCE.replace(OVERLAP_TAIL, OVERLAP_TAIL_NEW),
        "one whole edit, never a mix: {content}"
    );
}

fn real_builtins() -> (Arc<ToolRegistry>, PluginHost) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    (reg, host)
}

fn edit_call(path: &std::path::Path, old_string: &str, new_string: &str) -> Value {
    json!({ "tool": EDIT_TOOL, "parameters": {
        "path": path.to_str().expect("utf-8 temp path"),
        "old_string": old_string,
        "new_string": new_string,
    } })
}

fn child_statuses(state: &Value) -> Vec<&str> {
    state["children"]
        .as_array()
        .expect("no children in batch state")
        .iter()
        .map(|child| child["status"].as_str().expect("child without status"))
        .collect()
}

fn hl_child_src(tool: &str) -> String {
    SYNC_HL_CHILD_SRC.replace("@TOOL@", tool)
}

fn load_with_batch(child_src: &str) -> (Arc<ToolRegistry>, PluginHost) {
    load_with_batch_on(Interaction::Tty, child_src)
}

fn load_with_batch_on(
    interaction: Interaction,
    child_src: &str,
) -> (Arc<ToolRegistry>, PluginHost) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::start(Arc::clone(&reg), interaction, true).unwrap();
    load_source_as_bundled(
        &host,
        BATCH_PLUGIN,
        &format!("{child_src}\n{BATCH_PLUGIN_SRC}"),
        BundledLoad::default(),
    )
    .unwrap();
    (reg, host)
}

fn run_live_batch(child_src: &str, tool: &str) -> Vec<BufferSnapshot> {
    let (reg, host) = load_with_batch(child_src);
    let (_state, snapshots) = exec_batch_live(
        &host,
        &reg,
        json!([
            { "tool": tool, "parameters": {} },
            { "tool": tool, "parameters": {} },
        ]),
    );
    snapshots
}

/// A batch child is drawn by its tool's restore, so the only thing a user
/// should notice is the indent: text and styles must match the standalone
/// call. `read` opens inside a block comment on purpose: a restore that
/// drops the lines above the window tokenizes `*/` as two operators.
#[test_case::test_case("read", |file, _| json!({ "path": file, "offset": 2, "limit": 0 }) ; "read_inside_block_comment")]
#[test_case::test_case("index", |file, _| json!({ "path": file }) ; "index_file")]
#[test_case::test_case("grep", |_, dir| json!({ "pattern": "main", "path": dir }) ; "grep_dir")]
#[test_case::test_case("list", |_, dir| json!({ "path": dir }) ; "list_dir")]
fn batch_child_body_matches_standalone(tool: &str, input: fn(&str, &str) -> Value) {
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join(PROBE_FILE_NAME);
    std::fs::write(&file, PROBE_SOURCE).unwrap();
    let input = input(file.to_str().unwrap(), dir.path().to_str().unwrap());

    let (reg, host) = real_builtins();
    let (_, solo) = exec_live(&host, &reg, SOLO_ID, tool, &input);
    let solo = snapshot_lines(solo.last().expect("no solo snapshot"));
    let (_state, snapshots) =
        exec_batch_live(&host, &reg, json!([{ "tool": tool, "parameters": input }]));
    let batch = snapshot_lines(snapshots.last().expect("no batch snapshot"));
    let child: Vec<Vec<(String, SpanStyle)>> =
        batch[1..].iter().map(|line| line[1..].to_vec()).collect();

    assert_eq!(
        child,
        solo,
        "batch child differs from standalone\nbatch:\n{}\nsolo:\n{}",
        lines_text(&child),
        lines_text(&solo)
    );
}

/// Children for the move tests. `hooked` reports itself movable (a bash-like
/// child that registered `ctx:on_background`), `edit` never does. Both park
/// until `release_child` frees them, so a test decides who is still running
/// when the press lands.
const MOVABLE_CHILD_SRC: &str = r#"
do
  local stubbed = maki.agent.call_tool
  local parked, released = {}, {}
  local function park(tag)
    if released[tag] then
      released[tag] = nil
      return
    end
    maki.async.await(1, function(cb)
      parked[tag] = cb
    end)
  end
  maki.agent.call_tool = function(ctx, name, input, opts)
    if name == "hooked" or name == "edit" then
      if name == "hooked" then
        opts.on_movable(true)
      end
      if input.subagent then
        opts.on_task("session-" .. input.tag)
      end
      park(input.tag)
      -- A batch hands a background ask over, so it never reaches the child.
      return name .. ":" .. input.tag .. (input.background and "+background" or ""), nil, input.format
    end
    return stubbed(ctx, name, input, opts)
  end

  local schema = {
    type = "object",
    properties = {
      tag = { type = "string" },
      format = { type = "string" },
      background = { type = "boolean", needs_background = true },
    },
  }
  local function tool(name, handler, header)
    maki.api.register_tool({
      name = name,
      description = name,
      schema = schema,
      audiences = { "main" },
      header = header,
      handler = handler,
    })
  end
  tool("hooked", function()
    return "unused"
  end, function(input)
    return input.tag
  end)
  tool("is_parked", function(input)
    return tostring(parked[input.tag] ~= nil)
  end)
  tool("release_child", function(input)
    local cb = parked[input.tag]
    parked[input.tag] = nil
    if cb then
      cb()
    else
      released[input.tag] = true
    end
    return "released"
  end)
end
"#;

/// A batch on its own thread as dispatch makes it (a call scope under the run
/// token, in a live chat), so `request_background_in` can really move it.
struct MovableBatch {
    reg: Arc<ToolRegistry>,
    host: PluginHost,
    ui: UnboundedReceiver<UiAction>,
    mailbox: SessionMailbox,
    body: Arc<SharedBuf>,
    _seed: Arc<AgentSeed>,
    run: Option<CancelTrigger>,
    events: UnboundedReceiver<Envelope>,
}

impl MovableBatch {
    fn start(tool_calls: Value) -> (Self, JoinHandle<ToolDoneEvent>) {
        Self::start_as(tool_calls, PluginPermissions::trusted())
    }

    fn start_as(
        tool_calls: Value,
        permissions: PluginPermissions,
    ) -> (Self, JoinHandle<ToolDoneEvent>) {
        let (reg, mut host) = load_batch_host_as(MOVABLE_CHILD_SRC, permissions);
        let ui = host.take_ui_action_rx().unwrap();
        let Chat { id, mailbox, seed } = Chat::live();
        let (run, run_token) = CancelToken::new();
        let (ctx, mut events) = call_ctx(&reg, id, &run_token, BATCH_ID);
        let call = thread::spawn({
            let reg = Arc::clone(&reg);
            move || exec(&reg, BATCH_TOOL, batch_input(tool_calls), &ctx)
        });
        let body = recv_live_buf(&mut events);
        let batch = Self {
            reg,
            host,
            ui,
            mailbox,
            body,
            _seed: seed,
            run: Some(run),
            events,
        };
        (batch, call)
    }

    fn child_tool(&self, name: &str, tag: &str) -> String {
        exec_tool(&self.reg, name, json!({ "tag": tag })).expect("child control tool failed")
    }

    fn wait_parked(&self, tag: &str) {
        poll_until(&format!("child {tag} never parked"), || {
            (self.child_tool(IS_PARKED_TOOL, tag) == IS_PARKED_TEXT).then_some(())
        });
    }

    fn release(&self, tag: &str) {
        self.child_tool(RELEASE_CHILD_TOOL, tag);
    }

    fn press(&self) -> MoveOutcome {
        request_move(
            &self.host.event_handle(),
            self.mailbox.session_id(),
            BATCH_ID,
        )
    }

    /// The user's Esc, before any move.
    fn cancel(&mut self) {
        self.run.take().expect("cancelled once").cancel();
    }

    /// Waits for the batch to say it is made of {want}, as `(id, name, status)`.
    fn wait_parts(&mut self, want: &[(&str, &str, PartStatus)]) {
        poll_until(&format!("parts never became {want:?}"), || {
            iter::from_fn(|| self.events.try_recv().ok())
                .any(|envelope| match &envelope.event {
                    AgentEvent::ToolParts { id, parts } if id == BATCH_ID => parts
                        .iter()
                        .map(|part| (part.id.as_str(), part.name.as_str(), part.status))
                        .eq(want.iter().copied()),
                    _ => false,
                })
                .then_some(())
        });
    }

    /// The final reply of a moved batch, as its task tab gets it.
    fn task_done(&mut self) -> ToolDoneEvent {
        next_task_done(&mut self.ui)
    }
}

/// The receipt carries what already finished, in the batch's own section
/// format, then lists the movable children still running. The late child's
/// result is the whole final reply.
#[test]
fn batch_moves_with_finished_results_inline_and_replies_with_the_late_children() {
    let (mut batch, call) = MovableBatch::start(json!([
        { "tool": OK_TOOL, "parameters": { "tag": "a" } },
        { "tool": HOOKED_TOOL, "parameters": { "tag": "early" } },
        { "tool": HOOKED_TOOL, "parameters": { "tag": "late" } },
    ]));
    batch.wait_parked("early");
    batch.wait_parked("late");
    batch.release("early");
    assert_indicators(&batch.body, SUCCESS_STYLE, 2, PAINT_TIMEOUT);

    assert_eq!(batch.press(), MoveOutcome::Moved);

    let result = call.join().expect("batch thread");
    assert!(result.backgrounded);
    let receipt = result.output.as_text();
    let inline = format!(
        "{}{}{MOVED_HEADER}\n- {HOOKED_TOOL}: late",
        section(OK_TOOL, "ok:a"),
        section(HOOKED_TOOL, "hooked:early"),
    );
    let suffix = receipt
        .strip_prefix(&inline)
        .unwrap_or_else(|| panic!("receipt must start with the inline results:\n{receipt}"));
    assert!(suffix.starts_with("\n\n"), "{suffix}");
    assert!(suffix.contains(MOVED_BY_USER), "{suffix}");

    batch.release("late");
    let done = batch.task_done();
    assert!(!done.is_error);
    assert_eq!(
        done.output.as_text(),
        format!(
            "{}{}",
            section(HOOKED_TOOL, "hooked:late"),
            summary_all_ok(1)
        )
    );
    assert_eq!(batch.mailbox.drain().len(), 1);
    assert_eq!(
        line_texts(&snapshot_lines(&batch.body.take())),
        [
            child_header(FINISHED_ICON, OK_TOOL),
            child_rule(),
            format!("{FINISHED_ICON}{HOOKED_TOOL}> early"),
            child_rule(),
            format!("{FINISHED_ICON}{HOOKED_TOOL}> late"),
        ],
        "a moved batch stays a board once settled"
    );
}

/// An early child reads just like a call that moved alone, so the model and
/// the transcript need nothing new to make sense of it. A markdown reply,
/// like a `task` child's, keeps its format for the transcript, and so does
/// the final reply when all of it is markdown.
#[test_case(Some(MARKDOWN_FORMAT), true ; "markdown_last_child")]
#[test_case(None, false ; "plain_last_child")]
fn a_moved_batch_reports_each_child_as_it_lands(last_format: Option<&str>, markdown_reply: bool) {
    let (mut batch, call) = MovableBatch::start(json!([
        { "tool": HOOKED_TOOL, "parameters": { "tag": "a", "format": MARKDOWN_FORMAT } },
        { "tool": HOOKED_TOOL, "parameters": { "tag": "b", "format": last_format } },
    ]));
    batch.wait_parked("a");
    batch.wait_parked("b");
    assert_eq!(batch.press(), MoveOutcome::Moved);
    assert!(call.join().expect("batch thread").backgrounded);

    batch.release("a");
    let notices = poll_until("the first child never woke the model", || {
        batch.mailbox.claim_wake().then(|| batch.mailbox.drain())
    });
    let (text, display, end) = result_notice(
        &TaskLabel::new(HOOKED_TOOL, Some("a")),
        BATCH_ID,
        false,
        false,
        "hooked:a",
    );
    let [notice] = notices.as_slice() else {
        panic!("one notice per child: {notices:?}");
    };
    assert_eq!(notice.first_text_content(), Some(text.as_str()));
    assert_eq!(notice.display_text.as_deref(), Some(display.as_str()));
    assert!(notice.markdown);
    assert_eq!(
        notice.answers,
        Some(TaskAnswer::Part(TaskSettled {
            task: BATCH_ID.into(),
            end
        }))
    );

    batch.release("b");
    assert_eq!(
        batch.task_done().output.as_text(),
        format!("{}{}", section(HOOKED_TOOL, "hooked:b"), summary_all_ok(1))
    );
    let rest = batch.mailbox.drain();
    assert!(
        matches!(rest.as_slice(), [last] if last.settles().is_some() && last.markdown == markdown_reply),
        "{rest:?}"
    );
}

/// A decline names the child that cannot move and leaves the batch untouched:
/// once that child finishes, the same press moves, and its result rides in
/// the receipt.
#[test]
fn batch_declines_while_a_child_without_a_hook_runs_and_moves_once_it_finished() {
    let (mut batch, call) = MovableBatch::start(json!([
        { "tool": HOOKED_TOOL, "parameters": { "tag": "a" } },
        { "tool": EDIT_TOOL, "parameters": { "tag": "b" } },
    ]));
    batch.wait_parked("a");
    batch.wait_parked("b");
    assert_eq!(
        batch.press(),
        MoveOutcome::NotMovable(WAITING_ON_EDIT.to_owned())
    );

    batch.release("b");
    assert_indicators(&batch.body, SUCCESS_STYLE, 1, PAINT_TIMEOUT);
    assert_eq!(batch.press(), MoveOutcome::Moved);

    let result = call.join().expect("batch thread");
    assert!(result.backgrounded);
    let receipt = result.output.as_text();
    let inline = format!(
        "{}{MOVED_HEADER}\n- {HOOKED_TOOL}: a",
        section(EDIT_TOOL, "edit:b")
    );
    assert!(receipt.starts_with(&inline), "{receipt}");

    batch.release("a");
    assert_eq!(
        batch.task_done().output.as_text(),
        format!("{}{}", section(HOOKED_TOOL, "hooked:a"), summary_all_ok(1))
    );
}

/// A child that asked for the background lets the batch answer as soon as
/// nothing else runs: the batch moves itself, carrying the rest of the
/// results, and the ask never reaches the child, which cannot move inside it.
#[test]
fn a_background_child_moves_the_batch_once_the_rest_finished() {
    let (mut batch, call) = MovableBatch::start(json!([
        { "tool": HOOKED_TOOL, "parameters": { "tag": "slow", "background": true } },
        { "tool": EDIT_TOOL, "parameters": { "tag": "quick" } },
    ]));
    batch.wait_parked("slow");
    batch.wait_parked("quick");

    batch.release("quick");

    let result = call.join().expect("batch thread");
    assert!(result.backgrounded);
    let receipt = result.output.as_text();
    let inline = format!(
        "{}{MOVED_HEADER}\n- {HOOKED_TOOL}: slow",
        section(EDIT_TOOL, "edit:quick")
    );
    assert!(receipt.starts_with(&inline), "{receipt}");
    assert!(receipt.contains(MOVED_AS_ASKED), "{receipt}");

    batch.release("slow");
    assert_eq!(
        batch.task_done().output.as_text(),
        format!(
            "{}{}",
            section(HOOKED_TOOL, "hooked:slow"),
            summary_all_ok(1)
        )
    );
}

/// A part keeps the id of its place in the batch, so a subagent child, which
/// is a task of its own and no part, leaves the other ids alone.
#[test]
fn batch_parts_keep_their_place_and_leave_subagents_out() {
    let (mut batch, call) = MovableBatch::start(json!([
        { "tool": HOOKED_TOOL, "parameters": { "tag": "agent", "subagent": true } },
        { "tool": EDIT_TOOL, "parameters": { "tag": "quick" } },
        { "tool": HOOKED_TOOL, "parameters": { "tag": "slow" } },
    ]));
    for tag in ["agent", "quick", "slow"] {
        batch.wait_parked(tag);
    }
    batch.release("quick");
    batch.wait_parts(&[
        ("2", EDIT_TOOL, PartStatus::Done),
        ("3", "slow", PartStatus::Working),
    ]);

    batch.release("agent");
    batch.release("slow");
    batch.wait_parts(&[
        ("2", EDIT_TOOL, PartStatus::Done),
        ("3", "slow", PartStatus::Done),
    ]);
    let reply = call.join().expect("batch thread").output.as_text();
    assert!(
        reply.starts_with(&section(HOOKED_TOOL, "hooked:agent")),
        "a reply that never moved keeps the plain header restore parses: {reply}"
    );
}

/// A stopped batch lists what it cut short as cancelled, and what had
/// finished as it ended.
#[test]
fn a_cancelled_batch_lists_its_cut_children_as_cancelled() {
    let (mut batch, call) = MovableBatch::start(json!([
        { "tool": EDIT_TOOL, "parameters": { "tag": "quick" } },
        { "tool": HOOKED_TOOL, "parameters": { "tag": "slow" } },
    ]));
    batch.wait_parked("quick");
    batch.wait_parked("slow");
    batch.release("quick");
    batch.wait_parts(&[
        ("1", EDIT_TOOL, PartStatus::Done),
        ("2", "slow", PartStatus::Working),
    ]);

    batch.cancel();

    batch.wait_parts(&[
        ("1", EDIT_TOOL, PartStatus::Done),
        ("2", "slow", PartStatus::Cancelled),
    ]);
    let _ = call.join();
}

/// Without the right to move itself the batch runs everything in the
/// foreground, and says so once, the way the child alone would have.
#[test]
fn a_batch_that_cannot_move_for_its_child_says_why() {
    let (batch, call) = MovableBatch::start_as(
        json!([
            { "tool": HOOKED_TOOL, "parameters": { "tag": "slow", "background": true } },
            { "tool": EDIT_TOOL, "parameters": { "tag": "quick" } },
        ]),
        PluginPermissions::denied(),
    );
    batch.wait_parked("slow");
    batch.wait_parked("quick");
    batch.release("quick");
    batch.release("slow");

    let result = call.join().expect("batch thread");
    assert!(!result.backgrounded);
    let output = result.output.as_text();
    let (note, results) = output
        .split_once(FOREGROUND_NOTE_TAIL)
        .unwrap_or_else(|| panic!("no foreground note:\n{output}"));
    assert!(note.starts_with(FOREGROUND_NOTE_HEAD), "{output}");
    assert_eq!(
        results,
        format!(
            "{}{}{}",
            section(HOOKED_TOOL, "hooked:slow"),
            section(EDIT_TOOL, "edit:quick"),
            summary_all_ok(2)
        )
    );
}
