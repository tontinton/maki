//! Tests the task plugin's delegation policy end-to-end: real plugin
//! source, real `maki.json` / `maki.async`, with model I/O replaced by
//! scriptable Lua stubs.

#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::future::pending;
use std::iter;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use common::{
    Chat, Parked, WAIT, call_ctx, done_text, end_session, exec, next_event, next_task_done,
    poll_until, request_move, wait_live_buf, wait_movable,
};
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{ToolContext, ToolRegistry};
use maki_agent::{
    AgentEvent, AgentMode, BufferSnapshot, CancelToken, Cutter, Envelope, EventSender, SharedBuf,
    SpanStyle, ToolDoneEvent, ToolOutput,
};
use maki_config::ToolOutputLines;
use maki_lua::test_support::{BundledLoad, FINISHED_MARK, load_source_as_bundled, runtime};
use maki_lua::{
    MoveOutcome, PluginError, PluginHost, RestoreItem, RestoreReason, SessionEndReason, UiAction,
};
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, Role,
    StopReason, StreamResponse, TokenUsage,
};
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::paths::{session_data_dir, state_dir};
use serde_json::{Deserializer, Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const TASK_PLUGIN: &str = "task";
const TASK_PLUGIN_SRC: &str = include_str!("../../plugins/task/init.lua");
const BATCH_PLUGIN: &str = "batch";
const BATCH_PLUGIN_SRC: &str = include_str!("../../plugins/batch/init.lua");

// Mirrors of the plugin's error contracts and policy numbers.
const STRUCTURED_OUTPUT_TOOL: &str = "structured_output";
const MAX_STRUCTURED_RETRIES: usize = 2;
const MAX_SCHEMA_ERRORS: usize = 3;
const SCHEMA_COMPILE_ERROR: &str = "invalid output_schema";
const SCHEMA_ROOT_ERROR: &str = "output_schema must have type object";
const STRUCTURED_MISSING_ERROR: &str = "subagent finished without calling structured_output";
const STRUCTURED_INVALID_ERROR: &str = "subagent result does not match output_schema";
const SUMMARY_MISSING_ERROR: &str = "subagent finished without providing a summary";
const UNKNOWN_SUBAGENT_ERR: &str = "unknown subagent type: bogus";
const SUB_AGENT_ERROR_PREFIX: &str = "sub-agent error: ";
const SUB_AGENT_INTERRUPTED_PREFIX: &str = "sub-agent interrupted: ";
const PARTIAL_LABEL: &str = "\nPartial output:\n";
/// How `:prompt()` words the user's stop.
const STOPPED_BY_USER_ERR: &str = "stopped by user";
/// `ToolView.STOPPED_LEAD` and who stopped it.
const STOPPED_REPLY: &str = "sub-agent stopped by user";
/// Mirrors `ToolView.RESUME_LEAD`.
const RESUME_LEAD: &str = "After the problem clears, call task with ";
/// Mirrors `ToolView.CUT_RESUME_LEAD`.
const CUT_RESUME_LEAD: &str = "If the user asks to continue, call task with ";

const TASK_TOOL: &str = "task";
const BATCH_TOOL: &str = "batch";
const CONTINUE_PROMPT: &str = "Continue the original task from where you stopped.";
const RESUME_FIELDS: &str =
    "A resumed task only accepts resume, prompt, background and description.";
const RESUME_PROMPT: &str = "Report the result you already found.";
const PEEK_RESULT: &str = "peeked";
const NO_CHECKPOINT: &str = "No failed task to resume";
const STILL_RUNNING: &str = "is still running";
const TRACEBACK: &str = "stack traceback";
const SAVED_TRANSCRIPT_EXT: &str = "json";
const SAVED_TASK_EXT: &str = "task.json";
/// Past the task plugin's `keep_days` default of 7.
const EXPIRED: Duration = Duration::from_secs(8 * 24 * 60 * 60);
const PROBE_TOOL: &str = "probe";
const WAIT_TOOL: &str = "wait";
const RELEASE_TOOL: &str = "release";
const TASK_PROMPT: &str = "do the thing";
const PLAIN_TEXT: &str = "plain text result";
const RECOVERED_TEXT: &str = "summary after nudge";
/// Mirrors the task plugin's `NUDGE_SUMMARY` wording.
const SUMMARY_NUDGE_FRAGMENT: &str = "concise summary";
const PROMPT_ERR_MSG: &str = "model exploded";
const RAISE_MSG: &str = "stub prompt kaboom";
const PARTIAL_TEXT: &str = "half a transcript";
/// Past the plugin's `DEFAULT_MAX_LINE_BYTES` of 500.
const LONG_LINE_BYTES: usize = 600;
const CANCELLED_ERR: &str = "cancelled";
const SESSION_OPEN_ERR: &str = "session admission failed";
const SAVE_ERR: &str = "disk full";
const ASSIGNED_TIER: &str = "weak";
const DEFAULT_TIER: &str = "medium";
const UNKNOWN_TIER: &str = "mediums";
const INVALID_DEFAULT_TIER: &str =
    r#"plugins.task.default_tier: invalid model tier "mediums" (expected: strong, medium, weak)"#;
/// Mirrors the task plugin's `ASSIGNED_MODEL_CONTEXT` for the stub's model.
const ASSIGNED_MODEL_CONTEXT: &str = "model `test/model`, assigned to the weak tier: ";
/// Mirrors the task plugin's `max_concurrent` default.
const TASK_DEFAULT_MAX_CONCURRENT: u64 = 8;

const FIRST_CALL_ID: &str = "toolu_first";
const SECOND_CALL_ID: &str = "toolu_second";
const THIRD_CALL_ID: &str = "toolu_third";
const NEXT_SUB_CALL_ID: &str = "toolu_sub_call_next";
const MOVED_RECEIPT: &str = "Subagent parked";
const WAITING_FOR_SLOT: &str = "○ waiting for a free subagent slot";
/// Mirrors the task plugin's `FOREGROUND_NOTE` wording.
const FOREGROUND_NOTE_HEAD: &str = "[Could not start in the background (";
const FOREGROUND_NOTE_TAIL: &str = "Ran in the foreground.";

const SCENARIO_PLAIN: &str = "plain";
const SCENARIO_HAPPY: &str = "happy";
const SCENARIO_INVALID_THEN_VALID: &str = "invalid_then_valid";
const SCENARIO_CAPTURED_THEN_ERROR: &str = "captured_then_error";
const SCENARIO_NEVER_STRUCTURED: &str = "never_structured";
const SCENARIO_INVALID_ONLY: &str = "invalid_only";
const SCENARIO_PROMPT_ERROR: &str = "prompt_error";
const SCENARIO_PARTIAL_ERROR: &str = "partial_error";
const SCENARIO_STOPPED: &str = "stopped";
const SCENARIO_LONG_PARTIAL: &str = "long_partial";
const SCENARIO_RAISE: &str = "raise";
const SCENARIO_NO_SUMMARY: &str = "no_summary";
const SCENARIO_NO_SUMMARY_THEN_RECOVER: &str = "no_summary_then_recover";
const SCENARIO_PARKED: &str = "parked";
const SCENARIO_PARKED_SECOND: &str = "parked_second";
const SCENARIO_SESSION_ERROR: &str = "session_error";
const SCENARIO_OPEN_PARKED: &str = "open_parked";
const SCENARIO_ERROR_THEN_PARKED: &str = "error_then_parked";
/// The same, and its resume cannot save.
const SCENARIO_SAVE_ERROR: &str = "save_error";

/// Stubs keyed by `opts.name` (the task's `description`). `maki.json` and
/// `maki.async` stay real so schema validation and semaphore behavior are tested.
const STUB_PRELUDE: &str = r#"
recorder = {
  prompts = {}, closed = 0, summaries = {}, sessions = 0, acquired = 0, released = 0,
  notices = {}, acquire_attempts = 0,
}
local sessions = {}
local parked = {}
local waiters = {}

-- Every `wait` call rechecks its condition after any recorded step.
local function changed()
  local woken = waiters
  waiters = {}
  for _, done in ipairs(woken) do
    done()
  end
end

-- Parks the caller until the `release` tool resumes it by name.
local function park(name)
  return maki.async.await(1, function(done)
    parked[name] = done
    changed()
  end)
end

-- Spy wrapper: the real semaphore does the work, counters track that every
-- permit is explicitly released (gc would silently hide a leak).
local real_semaphore = maki.async.semaphore
maki.async.semaphore = function(n)
  recorder.sem_size = n
  local sem = real_semaphore(n)
  local function spied(permit)
    recorder.acquired = recorder.acquired + 1
    return {
      release = function(p)
        recorder.released = recorder.released + 1
        return permit:release()
      end,
    }
  end
  return {
    try_acquire = function(self)
      local permit = sem:try_acquire()
      if permit then
        recorder.acquire_attempts = recorder.acquire_attempts + 1
        changed()
        return spied(permit)
      end
    end,
    acquire = function(self)
      recorder.acquire_attempts = recorder.acquire_attempts + 1
      changed()
      return spied(sem:acquire())
    end,
  }
end

maki.agent.resolve_model = function(ctx, opts)
  recorder.resolve_opts = opts
  return { spec = "test/model", assigned_tier = opts.tier }
end

maki.agent.system_prompt = function(ctx, opts)
  return "sys"
end

maki.agent.tools = function(ctx, opts)
  return {}
end

local behaviors = {}

behaviors.plain = function(sess, msg)
  return { text = "@PLAIN_TEXT@" }
end
behaviors.open_parked = behaviors.plain

behaviors.happy = function(sess, msg)
  local h = sess.opts.local_tools.structured_output.handler
  recorder.first_ack, recorder.first_err = h({ answer = "42" })
  return { text = "raw text ignored" }
end

behaviors.invalid_then_valid = function(sess, msg)
  local h = sess.opts.local_tools.structured_output.handler
  recorder.first_ack, recorder.first_err = h({ answer = 42 })
  recorder.second_ack, recorder.second_err = h({ answer = "42" })
  return { text = "raw text ignored" }
end

behaviors.captured_then_error = function(sess, msg)
  if #recorder.prompts == 1 then
    behaviors.happy(sess, msg)
    return nil, "@PROMPT_ERR@"
  end
  return { text = "raw text ignored" }
end

behaviors.never_structured = function(sess, msg)
  return { text = "no structured call" }
end

behaviors.invalid_only = function(sess, msg)
  local h = sess.opts.local_tools.structured_output.handler
  recorder.first_ack, recorder.first_err = h({ a = 1, b = 2, c = 3, d = 4 })
  return { text = "still invalid" }
end

behaviors.prompt_error = function(sess, msg)
  return nil, "@PROMPT_ERR@"
end

behaviors.partial_error = function(sess, msg)
  return { text = "@PARTIAL_TEXT@" }, "@CANCELLED_ERR@"
end

behaviors.stopped = function(sess, msg)
  return { text = "@PARTIAL_TEXT@" }, "@STOPPED_ERR@"
end

behaviors.long_partial = function(sess, msg)
  return { text = string.rep("x", @LONG_LINE_BYTES@) }, "@CANCELLED_ERR@"
end

behaviors.no_summary = function(sess, msg)
  return { text = "" }
end

behaviors.no_summary_then_recover = function(sess, msg)
  if #recorder.prompts == 1 then
    return { text = "" }
  end
  return { text = "@RECOVERED_TEXT@" }
end

behaviors.raise = function(sess, msg)
  error("@RAISE_MSG@")
end

behaviors.parked = function(sess, msg)
  return park(sess.opts.name)
end
behaviors.parked_second = behaviors.parked

behaviors.error_then_parked = function(sess, msg)
  return (sess.opts.checkpoint and behaviors.parked or behaviors.prompt_error)(sess, msg)
end
behaviors.save_error = behaviors.error_then_parked

maki.agent.load_checkpoint = function(path)
  return maki.fs.read(path)
end

maki.agent.session = function(ctx, opts)
  local call_id
  if opts == nil then
    opts = ctx
    recorder.scope = opts.scope
    recorder.owner = opts.session
  else
    call_id = ctx:tool_use_id()
  end
  recorder.sessions = recorder.sessions + 1
  if opts.name == "@SESSION_ERROR_SCENARIO@" then
    return nil, "@SESSION_OPEN_ERR@"
  end
  recorder.has_local_tools = opts.local_tools ~= nil
  recorder.thinking = opts.thinking
  local sess = { opts = opts }
  sessions[opts.name] = sess
  function sess:id() return call_id or opts.name end
  function sess:save_to(path)
    if opts.checkpoint and opts.name == "@SAVE_ERROR_SCENARIO@" then
      return nil, "@SAVE_ERR@"
    end
    assert(maki.fs.mkdir(maki.fs.dirname(path), { parents = true }))
    if opts.checkpoint then
      assert(maki.fs.write(path, opts.checkpoint))
    end
    self.saved_to = path
    return true
  end
  function sess:prompt(msg)
    recorder.prompts[#recorder.prompts + 1] = msg
    return behaviors[opts.name](self, msg)
  end
  function sess:close(result)
    if self.closed then return end
    self.closed = true
    recorder.closed = recorder.closed + 1
    recorder.summaries[recorder.closed] = result and result.llm_output
    -- Like the real one, whatever ended the run: which files stay is the
    -- plugin's choice.
    if self.saved_to then
      assert(maki.fs.write(self.saved_to, "saved conversation"))
    end
  end
  if opts.name == "@OPEN_PARKED_SCENARIO@" then
    park(opts.name)
  end
  return sess
end

maki.agent.list = function(opts)
  local out = {}
  for name, session in pairs(sessions) do
    if session.opts.session == opts.session and not session.closed then
      out[#out + 1] = { id = name }
    end
  end
  return out
end

maki.session.notify = function(text, opts)
  recorder.notices[#recorder.notices + 1] = {
    text = text, session = opts.session, wake = opts.wake,
  }
  changed()
  return true
end

maki.api.register_tool({
  name = "wait",
  description = "wait until a step is parked and enough acquires and notices happened",
  schema = {
    type = "object",
    properties = {
      parked = { type = "string" },
      acquires = { type = "integer" },
      notices = { type = "integer" },
    },
  },
  audiences = { "main" },
  handler = function(input)
    local function ready()
      return (not input.parked or parked[input.parked] ~= nil)
        and recorder.acquire_attempts >= (input.acquires or 0)
        and #recorder.notices >= (input.notices or 0)
    end
    while not ready() do
      maki.async.await(1, function(done)
        waiters[#waiters + 1] = done
      end)
    end
    return "ready"
  end,
})

maki.api.register_tool({
  name = "release",
  description = "resume a parked prompt or session open",
  schema = { type = "object", properties = { name = { type = "string" } } },
  audiences = { "main" },
  handler = function(input)
    local done = assert(parked[input.name], "nothing parked")
    parked[input.name] = nil
    done({ text = "@PLAIN_TEXT@" })
    return "released"
  end,
})

maki.api.register_tool({
  name = "probe",
  description = "recorder snapshot",
  schema = { type = "object", properties = {}, additionalProperties = false },
  audiences = { "main" },
  handler = function(input, ctx)
    local snap = {
      sessions = recorder.sessions,
      closed = recorder.closed,
      summaries = recorder.summaries,
      prompt_count = #recorder.prompts,
      has_local_tools = recorder.has_local_tools,
      thinking = recorder.thinking,
      first_ack = recorder.first_ack,
      first_err = recorder.first_err,
      second_ack = recorder.second_ack,
      second_err = recorder.second_err,
      acquired = recorder.acquired,
      released = recorder.released,
      sem_size = recorder.sem_size,
      notices = recorder.notices,
      notice_count = #recorder.notices,
      scope = recorder.scope,
      owner = recorder.owner,
    }
    if recorder.resolve_opts then
      snap.resolve_opts = recorder.resolve_opts
    end
    if #recorder.prompts > 0 then
      snap.prompts = recorder.prompts
    end
    return (maki.json.encode(snap))
  end,
})
"#;

fn load_task_host() -> (Arc<ToolRegistry>, PluginHost) {
    load_task_host_with_opts(serde_json::Map::new())
}

fn load_background_host() -> (Arc<ToolRegistry>, PluginHost) {
    let mut opts = serde_json::Map::new();
    opts.insert("allow_background".into(), json!(true));
    load_task_host_with_opts(opts)
}

fn load_task_host_with_opts(
    opts: serde_json::Map<String, serde_json::Value>,
) -> (Arc<ToolRegistry>, PluginHost) {
    try_load_task_host_with_opts(opts).unwrap()
}

fn try_load_task_host_with_opts(
    opts: serde_json::Map<String, serde_json::Value>,
) -> Result<(Arc<ToolRegistry>, PluginHost), PluginError> {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let prelude = STUB_PRELUDE
        .replace("@PLAIN_TEXT@", PLAIN_TEXT)
        .replace("@RECOVERED_TEXT@", RECOVERED_TEXT)
        .replace("@PROMPT_ERR@", PROMPT_ERR_MSG)
        .replace("@RAISE_MSG@", RAISE_MSG)
        .replace("@PARTIAL_TEXT@", PARTIAL_TEXT)
        .replace("@CANCELLED_ERR@", CANCELLED_ERR)
        .replace("@STOPPED_ERR@", STOPPED_BY_USER_ERR)
        .replace("@LONG_LINE_BYTES@", &LONG_LINE_BYTES.to_string())
        .replace("@SESSION_ERROR_SCENARIO@", SCENARIO_SESSION_ERROR)
        .replace("@OPEN_PARKED_SCENARIO@", SCENARIO_OPEN_PARKED)
        .replace("@SESSION_OPEN_ERR@", SESSION_OPEN_ERR)
        .replace("@SAVE_ERROR_SCENARIO@", SCENARIO_SAVE_ERROR)
        .replace("@SAVE_ERR@", SAVE_ERR);
    load_source_as_bundled(
        &host,
        TASK_PLUGIN,
        &format!("{prelude}\n{TASK_PLUGIN_SRC}"),
        BundledLoad {
            opts,
            ..BundledLoad::default()
        },
    )?;
    Ok((reg, host))
}

fn exec_tool(reg: &ToolRegistry, name: &str, input: Value) -> Result<String, String> {
    exec_tool_with_ctx(reg, name, input, &stub_ctx(&AgentMode::Build))
}

fn exec_tool_with_ctx(
    reg: &ToolRegistry,
    name: &str,
    input: Value,
    ctx: &ToolContext,
) -> Result<String, String> {
    let entry = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    runtime()
        .block_on(inv.execute(ctx))
        .output
        .map(|out| match out {
            ToolOutput::Plain(s) | ToolOutput::Markdown(s) => s.text,
            other => panic!("unexpected output: {other:?}"),
        })
}

fn background_input(scenario: &str, output_schema: Option<Value>) -> Value {
    let mut input = task_input(scenario, output_schema);
    input["background"] = json!(true);
    input
}

/// Blocks until every condition holds: `parked` (a scenario name),
/// `acquires` and `notices` (minimum counts).
fn wait(reg: &ToolRegistry, conditions: Value) {
    exec_tool(reg, WAIT_TOOL, conditions).expect("wait failed");
}

fn release(reg: &ToolRegistry, scenario: &str) {
    exec_tool(reg, RELEASE_TOOL, json!({ "name": scenario })).expect("release failed");
}

fn probe(reg: &ToolRegistry) -> Value {
    let out = exec_tool(reg, PROBE_TOOL, json!({})).expect("probe failed");
    serde_json::from_str(&out).expect("probe returned invalid json")
}

fn task_input(scenario: &str, output_schema: Option<Value>) -> Value {
    let mut input = json!({ "description": scenario, "prompt": TASK_PROMPT });
    if let Some(schema) = output_schema {
        input["output_schema"] = schema;
    }
    input
}

const FULL_MODEL_SPEC: &str = "aperture/ollama/glm-5.2";

/// Advertised to the model, so the wording lives in the docs, not here: what
/// matters is that the property exists and that whatever the model writes
/// reaches the session verbatim, capping being the session's job.
#[test_case::test_case(Some(json!("high")) ; "effort")]
#[test_case::test_case(Some(json!(4096)) ; "token_budget")]
#[test_case::test_case(None ; "inherit_parent_when_omitted")]
fn thinking_forwards_to_session(thinking: Option<Value>) {
    let (reg, _host) = load_task_host();
    let entry = reg.get(TASK_TOOL).expect("task tool missing");
    assert!(entry.tool.schema()["properties"]["thinking"].is_object());
    let mut input = task_input(SCENARIO_PLAIN, None);
    if let Some(thinking) = &thinking {
        input["thinking"] = thinking.clone();
    }

    exec_tool(&reg, TASK_TOOL, input).expect("task failed");
    let snap = probe(&reg);
    assert_eq!(snap.get("thinking"), thinking.as_ref());
}

#[test]
fn model_spec_forwards_full_spec_to_resolve_model() {
    let mut opts = serde_json::Map::new();
    opts.insert("allow_model".into(), json!(true));
    let (reg, _host) = load_task_host_with_opts(opts);
    let mut input = task_input(SCENARIO_PLAIN, None);
    input["model"] = json!(FULL_MODEL_SPEC);
    let out = exec_tool(&reg, TASK_TOOL, input).expect("task with model spec failed");
    assert_eq!(out, PLAIN_TEXT);

    let snap = probe(&reg);
    let opts = snap["resolve_opts"]
        .as_object()
        .expect("resolve_opts missing");
    assert_eq!(opts["spec"], json!(FULL_MODEL_SPEC));
    assert!(
        opts.get("tier").is_none_or(Value::is_null),
        "tier should be unset when only model spec is given"
    );
}

#[test_case::test_case(None, DEFAULT_TIER ; "fills_in_for_an_omitted_tier")]
#[test_case::test_case(Some(ASSIGNED_TIER), ASSIGNED_TIER ; "yields_to_the_tier_the_task_names")]
fn default_tier_option(model_tier: Option<&str>, expected: &str) {
    let mut opts = serde_json::Map::new();
    opts.insert("default_tier".into(), json!(DEFAULT_TIER));
    let (reg, _host) = load_task_host_with_opts(opts);
    let entry = reg.get(TASK_TOOL).expect("task tool missing");
    let description = entry.tool.schema()["properties"]["model_tier"]["description"].clone();
    assert!(
        description
            .as_str()
            .is_some_and(|d| d.contains(&format!("omit to use the \"{DEFAULT_TIER}\" tier"))),
        "got: {description}"
    );
    let mut input = task_input(SCENARIO_PLAIN, None);
    if let Some(tier) = model_tier {
        input["model_tier"] = json!(tier);
    }

    exec_tool(&reg, TASK_TOOL, input).expect("task failed");
    assert_eq!(probe(&reg)["resolve_opts"]["tier"], json!(expected));
}

#[test]
fn unknown_default_tier_fails_the_plugin_load() {
    let mut opts = serde_json::Map::new();
    opts.insert("default_tier".into(), json!(UNKNOWN_TIER));
    let err = try_load_task_host_with_opts(opts)
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(err.contains(INVALID_DEFAULT_TIER), "got: {err}");
}

#[test]
fn model_spec_ignored_when_allow_model_off() {
    let (reg, _host) = load_task_host();
    let mut input = task_input(SCENARIO_PLAIN, None);
    input["model"] = json!(FULL_MODEL_SPEC);
    let out = exec_tool(&reg, TASK_TOOL, input).expect("task with model spec failed");
    assert_eq!(out, PLAIN_TEXT);

    let snap = probe(&reg);
    let opts = snap["resolve_opts"]
        .as_object()
        .expect("resolve_opts missing");
    assert!(
        opts.get("spec").is_none_or(Value::is_null),
        "spec should not be forwarded when allow_model is off"
    );
}

#[test]
fn model_tier_not_advertised_when_allow_model_tier_off() {
    let mut opts = serde_json::Map::new();
    opts.insert("allow_model_tier".into(), json!(false));
    let (reg, _host) = load_task_host_with_opts(opts);
    let entry = reg.get(TASK_TOOL).expect("task tool missing");
    assert!(
        entry.tool.schema()["properties"]
            .get("model_tier")
            .is_none(),
        "model_tier must not be advertised when the tier choice is off"
    );
    let examples = entry.tool.examples().expect("examples missing");
    for example in examples.as_array().expect("examples are an array") {
        assert!(
            example.get("model_tier").is_none(),
            "an example must not name a hidden parameter"
        );
    }

    let mut input = task_input(SCENARIO_PLAIN, None);
    input["model_tier"] = json!(ASSIGNED_TIER);
    exec_tool(&reg, TASK_TOOL, input).expect("task failed");

    let snap = probe(&reg);
    let resolve_opts = snap["resolve_opts"]
        .as_object()
        .expect("resolve_opts missing");
    assert!(
        resolve_opts.get("tier").is_none_or(Value::is_null),
        "tier should not be forwarded when the tier choice is off"
    );
}

#[test]
fn model_input_kept_when_allow_model_tier_off() {
    let mut opts = serde_json::Map::new();
    opts.insert("allow_model_tier".into(), json!(false));
    opts.insert("allow_model".into(), json!(true));
    let (reg, _host) = load_task_host_with_opts(opts);
    let entry = reg.get(TASK_TOOL).expect("task tool missing");
    assert!(
        entry.tool.schema()["properties"].get("model").is_some(),
        "allow_model must keep the model input when the tier choice is off"
    );
    let description = entry.tool.schema()["properties"]["model"]["description"]
        .as_str()
        .expect("model description missing")
        .to_owned();
    assert!(
        !description.contains("Overrides model_tier"),
        "the tier note must go with the tier input, got: {description}"
    );

    let mut input = task_input(SCENARIO_PLAIN, None);
    input["model"] = json!(FULL_MODEL_SPEC);
    exec_tool(&reg, TASK_TOOL, input).expect("task failed");

    let snap = probe(&reg);
    assert_eq!(
        snap["resolve_opts"]["spec"],
        json!(FULL_MODEL_SPEC),
        "the exact model must still reach resolve_model when the tier is hidden"
    );
}

#[test]
fn default_tier_still_applies_when_allow_model_tier_off() {
    let mut opts = serde_json::Map::new();
    opts.insert("allow_model_tier".into(), json!(false));
    opts.insert("default_tier".into(), json!(DEFAULT_TIER));
    let (reg, _host) = load_task_host_with_opts(opts);
    exec_tool(&reg, TASK_TOOL, task_input(SCENARIO_PLAIN, None)).expect("task failed");
    assert_eq!(
        probe(&reg)["resolve_opts"]["tier"],
        json!(DEFAULT_TIER),
        "default_tier should still pick the model when the tier choice is off"
    );
}

fn answer_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "answer": { "type": "string" } },
        "required": ["answer"],
        "additionalProperties": false,
    })
}

/// Four wrong-typed properties, one more than MAX_SCHEMA_ERRORS, so
/// truncation in `bounded_errors` is observable.
fn multi_error_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "a": { "type": "string" },
            "b": { "type": "string" },
            "c": { "type": "string" },
            "d": { "type": "string" },
        },
        "required": ["a", "b", "c", "d"],
    })
}

#[test_case::test_case(json!({"subagent_type": "bogus"}), UNKNOWN_SUBAGENT_ERR ; "unknown_subagent_type")]
#[test_case::test_case(json!({"output_schema": {"type": "object", "properties": {"x": {"type": 42}}}}), SCHEMA_COMPILE_ERROR ; "invalid_output_schema")]
#[test_case::test_case(json!({"output_schema": {"type": "array"}}), SCHEMA_ROOT_ERROR ; "non_object_output_schema")]
fn bad_input_errors_before_any_session(extra: Value, expected_prefix: &str) {
    let (reg, _host) = load_task_host();
    let mut input = task_input(SCENARIO_PLAIN, None);
    for (k, v) in extra.as_object().unwrap() {
        input[k.as_str()] = v.clone();
    }
    let err = exec_tool(&reg, TASK_TOOL, input).unwrap_err();
    assert!(err.starts_with(expected_prefix), "got: {err}");
    let snap = probe(&reg);
    assert_eq!(snap["sessions"], json!(0));
    assert_eq!(snap["prompt_count"], json!(0));
}

#[test_case::test_case(json!({"description": SCENARIO_PLAIN}) ; "missing_prompt")]
#[test_case::test_case(json!({"prompt": TASK_PROMPT}) ; "missing_description")]
fn new_task_requires_input(input: Value) {
    let (reg, _host) = load_task_host();
    let entry = reg.get(TASK_TOOL).expect("task tool not registered");
    assert!(entry.tool.parse(&input).is_err());
    assert_eq!(probe(&reg)["sessions"], json!(0));
}

fn typeless_answer_schema() -> Value {
    let mut schema = answer_schema();
    schema.as_object_mut().unwrap().remove("type");
    schema
}

#[test_case::test_case(answer_schema() ; "typed_root")]
#[test_case::test_case(typeless_answer_schema() ; "missing_root_type_defaults_to_object")]
fn structured_happy_path_returns_validated_json(schema: Value) {
    let (reg, _host) = load_task_host();
    let out = exec_tool(&reg, TASK_TOOL, task_input(SCENARIO_HAPPY, Some(schema)))
        .expect("structured task failed");
    let parsed: Value = serde_json::from_str(&out).expect("result is not json");
    assert_eq!(parsed, json!({ "answer": "42" }));

    let snap = probe(&reg);
    assert_eq!(snap["sessions"], json!(1));
    assert_eq!(snap["closed"], json!(1));
    assert_eq!(snap["prompt_count"], json!(1));
    assert_eq!(snap["has_local_tools"], json!(true));
    assert!(snap["first_ack"].is_string(), "valid input must be acked");
    assert!(snap.get("first_err").is_none_or(Value::is_null));
    let prompt = snap["prompts"][0].as_str().expect("prompt missing");
    assert!(prompt.starts_with(TASK_PROMPT), "got: {prompt}");
    assert!(
        prompt.contains(STRUCTURED_OUTPUT_TOOL),
        "prompt must point at the structured_output tool: {prompt}"
    );
}

#[test]
fn invalid_then_valid_recovers_within_one_prompt() {
    let (reg, _host) = load_task_host();
    let out = exec_tool(
        &reg,
        TASK_TOOL,
        task_input(SCENARIO_INVALID_THEN_VALID, Some(answer_schema())),
    )
    .expect("task should succeed after inline retry");
    let parsed: Value = serde_json::from_str(&out).expect("result is not json");
    assert_eq!(parsed, json!({ "answer": "42" }));

    let snap = probe(&reg);
    assert!(snap.get("first_ack").is_none_or(Value::is_null));
    let first_err = snap["first_err"].as_str().expect("first_err missing");
    assert!(
        first_err.contains("/answer"),
        "inline error should point at the failing path: {first_err}"
    );
    assert!(snap["second_ack"].is_string(), "valid retry must be acked");
    assert!(snap.get("second_err").is_none_or(Value::is_null));
    assert_eq!(snap["prompt_count"], json!(1));
    assert_eq!(snap["closed"], json!(1));
}

#[test]
fn missing_structured_output_nudges_then_errors() {
    let (reg, _host) = load_task_host();
    let err = exec_tool(
        &reg,
        TASK_TOOL,
        task_input(SCENARIO_NEVER_STRUCTURED, Some(answer_schema())),
    )
    .unwrap_err();
    assert_eq!(err, STRUCTURED_MISSING_ERROR);

    let snap = probe(&reg);
    assert_eq!(snap["prompt_count"], json!(1 + MAX_STRUCTURED_RETRIES));
    for i in 1..=MAX_STRUCTURED_RETRIES {
        let nudge = snap["prompts"][i].as_str().expect("nudge prompt missing");
        assert!(nudge.contains(STRUCTURED_OUTPUT_TOOL), "got: {nudge}");
    }
    assert_eq!(snap["closed"], json!(1));
}

#[test]
fn invalid_only_errors_with_bounded_schema_errors() {
    let (reg, _host) = load_task_host();
    let err = exec_tool(
        &reg,
        TASK_TOOL,
        task_input(SCENARIO_INVALID_ONLY, Some(multi_error_schema())),
    )
    .unwrap_err();
    assert!(err.starts_with(STRUCTURED_INVALID_ERROR), "got: {err}");
    assert_eq!(err.lines().count(), 1 + MAX_SCHEMA_ERRORS, "got: {err}");

    let snap = probe(&reg);
    assert_eq!(snap["prompt_count"], json!(1 + MAX_STRUCTURED_RETRIES));
    let first_err = snap["first_err"].as_str().expect("first_err missing");
    assert_eq!(
        first_err.lines().count(),
        1 + MAX_SCHEMA_ERRORS,
        "inline error must carry at most MAX_SCHEMA_ERRORS validation lines: {first_err}"
    );
}

/// The reason has the first line to itself, so a batch board can show it
/// alone. When the prompt also hands back what the subagent managed to say,
/// half a transcript is worth more to the model than a bare error.
#[test_case::test_case(SCENARIO_PROMPT_ERROR, format!("{SUB_AGENT_ERROR_PREFIX}{PROMPT_ERR_MSG}") ; "error")]
#[test_case::test_case(SCENARIO_PARTIAL_ERROR, format!("{SUB_AGENT_INTERRUPTED_PREFIX}{CANCELLED_ERR}{PARTIAL_LABEL}{PARTIAL_TEXT}") ; "interrupted")]
#[test_case::test_case(SCENARIO_STOPPED, format!("{STOPPED_REPLY}{PARTIAL_LABEL}{PARTIAL_TEXT}") ; "stopped")]
fn a_failed_prompt_leads_with_its_reason(scenario: &str, expected: String) {
    let (reg, _host) = load_task_host();
    let err = exec_tool(&reg, TASK_TOOL, task_input(scenario, None)).unwrap_err();
    assert_eq!(err, expected);
    let snap = probe(&reg);
    assert_eq!(snap["closed"], json!(1));
}

/// The stub reports every requested tier as assigned, so both the session
/// open and the prompt failure must name the assignment that picked the model.
/// A stop names none, since the model did nothing wrong.
#[test_case::test_case(SCENARIO_SESSION_ERROR, format!("{ASSIGNED_MODEL_CONTEXT}{SESSION_OPEN_ERR}") ; "session_open")]
#[test_case::test_case(SCENARIO_PROMPT_ERROR, format!("{SUB_AGENT_ERROR_PREFIX}{ASSIGNED_MODEL_CONTEXT}{PROMPT_ERR_MSG}") ; "prompt")]
#[test_case::test_case(SCENARIO_STOPPED, format!("{STOPPED_REPLY}{PARTIAL_LABEL}{PARTIAL_TEXT}") ; "a_stop_is_no_fault_of_the_model")]
fn assigned_tier_failure_names_the_assignment(scenario: &str, expected: String) {
    let (reg, _host) = load_task_host();
    let mut input = task_input(scenario, None);
    input["model_tier"] = json!(ASSIGNED_TIER);
    let err = exec_tool(&reg, TASK_TOOL, input).unwrap_err();
    assert_eq!(err, expected);
}

/// The bodies a call handed its row, as text.
fn bodies_of(events: &mut UnboundedReceiver<Envelope>, call_id: &str) -> Vec<String> {
    iter::from_fn(|| events.try_recv().ok())
        .filter_map(|envelope| match envelope.event {
            AgentEvent::ToolSnapshot { id, snapshot, .. } if id == call_id => Some(snapshot.text()),
            _ => None,
        })
        .collect()
}

fn saved_dir(chat: MakiId) -> PathBuf {
    session_data_dir(&state_dir().unwrap(), chat).join(TASK_PLUGIN)
}

fn checkpoint_files(chat: MakiId, id: &str) -> [PathBuf; 2] {
    [SAVED_TRANSCRIPT_EXT, SAVED_TASK_EXT].map(|ext| saved_dir(chat).join(format!("{id}.{ext}")))
}

/// Every checkpoint file of a chat, in order. Filtered, because an atomic write
/// in flight puts a temp file beside them.
fn saved_files(chat: MakiId) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(saved_dir(chat))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == SAVED_TRANSCRIPT_EXT)
        })
        .collect();
    files.sort();
    files
}

fn resume_input(id: &str) -> Value {
    json!({ "resume": id, "description": "resume", "prompt": CONTINUE_PROMPT })
}

/// The `task` call a reply tells the model to make, copied as is.
fn offered_resume(reply: &str) -> Option<Value> {
    let (_, hint) = [RESUME_LEAD, CUT_RESUME_LEAD]
        .into_iter()
        .find_map(|lead| reply.split_once(lead))?;
    let call = Deserializer::from_str(hint)
        .into_iter::<Value>()
        .next()
        .expect("the hint opens with a task call")
        .unwrap();
    Some(call)
}

fn shows_hint(text: &str) -> bool {
    text.contains(RESUME_LEAD) || text.contains(CUT_RESUME_LEAD)
}

/// A failure leaves a checkpoint and tells the model how to resume it ahead
/// of the reason, with a call that works when copied as is. A stop was on
/// purpose and leaves none. The row shows why, and never the hint. It must
/// show the reply's whole last line, or the host would write it all again
/// below.
#[test_case::test_case(SCENARIO_PROMPT_ERROR, format!("{SUB_AGENT_ERROR_PREFIX}{PROMPT_ERR_MSG}"), true ; "a_failure")]
#[test_case::test_case(SCENARIO_STOPPED, STOPPED_REPLY.to_owned(), false ; "a_stop")]
#[test_case::test_case(SCENARIO_LONG_PARTIAL, format!("{SUB_AGENT_INTERRUPTED_PREFIX}{CANCELLED_ERR}"), true ; "a_last_line_past_the_line_cap")]
fn only_a_failure_offers_the_model_a_resume(scenario: &str, reason: String, resumable: bool) {
    let (reg, _host) = load_task_host();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (ctx, mut events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    let (reply, failed) = done_text(&exec(&reg, TASK_TOOL, task_input(scenario, None), &ctx));
    assert!(failed, "{reply}");
    assert_eq!(reply.starts_with(RESUME_LEAD), resumable, "{reply}");
    assert_eq!(saved_files(chat.id).is_empty(), !resumable);
    let bodies = bodies_of(&mut events, FIRST_CALL_ID);
    let [body] = bodies.as_slice() else {
        panic!("one body per finished task: {bodies:?}");
    };
    assert!(body.ends_with(&reason), "{body}");
    assert!(
        body.contains(reply.lines().next_back().unwrap_or_default()),
        "{body}"
    );
    assert!(!shows_hint(body), "{body}");
    let probed = probe(&reg);
    let summary = probed["summaries"][0].as_str().unwrap();
    let unhinted = match resumable {
        true => reply.split_once('\n').unwrap().1,
        false => &reply,
    };
    assert_eq!(summary, unhinted);

    let resume = offered_resume(&reply).unwrap_or_else(|| resume_input(FIRST_CALL_ID));
    let (resumed, _events) = call_ctx(&reg, chat.id, &run, SECOND_CALL_ID);
    let (again, _) = done_text(&exec(&reg, TASK_TOOL, resume, &resumed));
    assert_eq!(again.contains(NO_CHECKPOINT), !resumable, "{again}");
    if resumable {
        assert_eq!(probe(&reg)["prompts"][1], json!(CONTINUE_PROMPT));
    }
}

/// The id comes from the model and names a file, so a path in it must not be
/// followed, not even one that leads back to a checkpoint the chat has.
#[test]
fn a_resume_id_is_never_followed_as_a_path() {
    let (reg, _host) = load_task_host();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (first, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    exec(
        &reg,
        TASK_TOOL,
        task_input(SCENARIO_PROMPT_ERROR, None),
        &first,
    );
    let kept = saved_files(chat.id);
    assert!(!kept.is_empty(), "a failure keeps its files");

    let (second, _events) = call_ctx(&reg, chat.id, &run, SECOND_CALL_ID);
    let path = format!("../{TASK_PLUGIN}/{FIRST_CALL_ID}");
    let (refused, failed) = done_text(&exec(&reg, TASK_TOOL, resume_input(&path), &second));
    assert!(failed && refused.contains(NO_CHECKPOINT), "{refused}");
    assert_eq!(saved_files(chat.id), kept);
}

/// The old copy may go only once a new one is on disk. Until then it is still
/// in use, so nobody else can resume it.
#[test_case::test_case(SCENARIO_SAVE_ERROR, SECOND_CALL_ID ; "the_save_fails")]
#[test_case::test_case(SCENARIO_ERROR_THEN_PARKED, FIRST_CALL_ID ; "the_provider_repeats_the_id")]
fn a_resume_without_a_copy_of_its_own_holds_the_old_one(scenario: &str, id: &str) {
    let (reg, _host) = load_task_host();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (first, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    exec(&reg, TASK_TOOL, task_input(scenario, None), &first);

    let resume = resume_input(FIRST_CALL_ID);
    let resumed = ModelCall::start(&reg, &chat, &run, id, resume.clone());
    wait(&reg, json!({ "parked": scenario }));
    let (other, _events) = call_ctx(&reg, chat.id, &run, THIRD_CALL_ID);
    let (refused, _) = done_text(&exec(&reg, TASK_TOOL, resume, &other));
    assert!(refused.contains(STILL_RUNNING), "{refused}");
    release(&reg, scenario);

    assert_eq!(reply_text(resumed.finish()), PLAIN_TEXT);
    assert_eq!(
        saved_files(chat.id),
        checkpoint_files(chat.id, FIRST_CALL_ID)
    );
}

/// Seen mid-run, since the end of a task writes or removes its files anyway.
#[test]
fn a_fresh_task_drops_the_transcript_left_under_its_id() {
    let (reg, _host) = load_task_host();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (first, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    let failing = task_input(SCENARIO_PROMPT_ERROR, None);
    exec(&reg, TASK_TOOL, failing, &first);
    let [transcript, record] = checkpoint_files(chat.id, FIRST_CALL_ID);
    assert!(transcript.exists());

    let fresh = task_input(SCENARIO_PARKED, None);
    let _running = ModelCall::start(&reg, &chat, &run, FIRST_CALL_ID, fresh);
    wait(&reg, json!({ "parked": SCENARIO_PARKED }));
    assert_eq!(saved_files(chat.id), [record]);
}

#[test]
fn a_task_drops_the_expired_checkpoints_of_every_chat() {
    let (reg, _host) = load_task_host();
    let [expired, recent] = [SystemTime::now() - EXPIRED, SystemTime::now()].map(|modified| {
        let [transcript, _] = checkpoint_files(MakiId::generate(), FIRST_CALL_ID);
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let file = fs::File::create(&transcript).unwrap();
        file.set_modified(modified).unwrap();
        transcript
    });
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (ctx, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);

    exec(&reg, TASK_TOOL, task_input(SCENARIO_PLAIN, None), &ctx);

    poll_until("the expired checkpoint is still there", || {
        (!expired.exists()).then_some(())
    });
    assert!(recent.exists());
}

/// The result was recorded before the run failed, so the resumed run neither
/// reports it again nor gets nudged for it.
#[test]
fn a_resume_keeps_the_structured_result_recorded_before_the_failure() {
    let (reg, _host) = load_task_host();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (first, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    let input = task_input(SCENARIO_CAPTURED_THEN_ERROR, Some(answer_schema()));
    let (failure, _) = done_text(&exec(&reg, TASK_TOOL, input, &first));
    let resume = offered_resume(&failure).expect("a failure offers a resume");

    let (second, _events) = call_ctx(&reg, chat.id, &run, SECOND_CALL_ID);
    let (reply, failed) = done_text(&exec(&reg, TASK_TOOL, resume, &second));
    assert!(!failed, "{reply}");
    let parsed: Value = serde_json::from_str(&reply).expect("result is not json");
    assert_eq!(parsed, json!({ "answer": "42" }));
    assert_eq!(probe(&reg)["prompt_count"], json!(2));
}

#[test]
fn plain_path_returns_text_without_local_tools() {
    let (reg, _host) = load_task_host();
    let out = exec_tool(&reg, TASK_TOOL, task_input(SCENARIO_PLAIN, None)).unwrap();
    assert_eq!(out, PLAIN_TEXT);

    let snap = probe(&reg);
    assert_eq!(snap["has_local_tools"], json!(false));
    assert_eq!(snap["prompt_count"], json!(1));
    assert_eq!(snap["prompts"][0], json!(TASK_PROMPT));
    assert_eq!(snap["closed"], json!(1));
}

#[test]
fn no_summary_nudges_then_recovers() {
    let (reg, _host) = load_task_host();
    let out = exec_tool(
        &reg,
        TASK_TOOL,
        task_input(SCENARIO_NO_SUMMARY_THEN_RECOVER, None),
    )
    .unwrap();
    assert_eq!(out, RECOVERED_TEXT);

    let snap = probe(&reg);
    assert_eq!(snap["prompt_count"], json!(2));
    let nudge = snap["prompts"][1].as_str().expect("nudge prompt missing");
    assert!(nudge.contains(SUMMARY_NUDGE_FRAGMENT), "got: {nudge}");
    assert_eq!(snap["closed"], json!(1));
}

#[test]
fn no_summary_errors_after_nudges() {
    let (reg, _host) = load_task_host();
    let err = exec_tool(&reg, TASK_TOOL, task_input(SCENARIO_NO_SUMMARY, None)).unwrap_err();
    assert_eq!(err, SUMMARY_MISSING_ERROR);

    let snap = probe(&reg);
    assert_eq!(snap["prompt_count"], json!(1 + MAX_STRUCTURED_RETRIES));
    assert_eq!(snap["closed"], json!(1));
}

/// Spy counters catch a leaked permit even when gc would silently reclaim it.
#[test]
fn raising_prompt_does_not_leak_semaphore_permit() {
    let (reg, _host) = load_task_host();
    let err = exec_tool(&reg, TASK_TOOL, task_input(SCENARIO_RAISE, None)).unwrap_err();
    assert!(err.contains(RAISE_MSG), "got: {err}");

    let snap = probe(&reg);
    assert_eq!(
        snap["sem_size"],
        json!(TASK_DEFAULT_MAX_CONCURRENT),
        "semaphore not sized from the default max_concurrent option"
    );
    assert_eq!(snap["acquired"], json!(1));
    assert_eq!(snap["released"], json!(1), "permit not explicitly released");

    // Pool is full again (released == acquired), so this cannot block.
    let out = exec_tool(&reg, TASK_TOOL, task_input(SCENARIO_PLAIN, None)).unwrap();
    assert_eq!(out, PLAIN_TEXT);
}

/// The session opens before the wait for a slot, so a refused open takes no
/// slot and leaves nothing to close.
#[test]
fn a_session_that_fails_to_open_takes_no_slot() {
    let (reg, _host) = load_task_host();
    let err = exec_tool(&reg, TASK_TOOL, task_input(SCENARIO_SESSION_ERROR, None)).unwrap_err();
    assert!(err.contains(SESSION_OPEN_ERR), "got: {err}");

    let snap = probe(&reg);
    assert_eq!(snap["acquired"], json!(0));
    assert_eq!(snap["closed"], json!(0));
}

#[test]
fn background_input_is_on_by_default_and_can_be_turned_off() {
    let advertised = |reg: &ToolRegistry| {
        reg.get(TASK_TOOL).unwrap().tool.schema()["properties"]["background"].is_object()
    };
    let mut off = serde_json::Map::new();
    off.insert("allow_background".into(), json!(false));
    assert!(advertised(&load_task_host().0));
    assert!(!advertised(&load_task_host_with_opts(off).0));
}

#[test]
fn background_without_a_chat_session_runs_blocking() {
    let (reg, _host) = load_background_host();
    let out = exec_tool(&reg, TASK_TOOL, background_input(SCENARIO_PLAIN, None)).unwrap();
    assert!(out.starts_with(FOREGROUND_NOTE_HEAD), "{out}");
    assert!(out.contains(FOREGROUND_NOTE_TAIL), "{out}");
    assert!(out.ends_with(PLAIN_TEXT), "{out}");
    let snap = probe(&reg);
    assert_eq!(snap["scope"], Value::Null);
    assert_eq!(snap["released"], json!(1));
    assert_eq!(snap["notice_count"], json!(0));
}

/// A blocking tool call as dispatch makes it: one scope under the run token
/// and its own event channel, executing on its own thread.
struct ModelCall {
    events: UnboundedReceiver<Envelope>,
    result: Receiver<ToolDoneEvent>,
}

impl ModelCall {
    fn start(
        reg: &Arc<ToolRegistry>,
        chat: &Chat,
        run: &CancelToken,
        id: &str,
        input: Value,
    ) -> Self {
        Self::start_shaped(reg, chat, run, TASK_TOOL, id, input, |_| {})
    }

    /// A call of {tool} on a ctx the test shaped: its own provider, its own
    /// scopes.
    fn start_shaped(
        reg: &Arc<ToolRegistry>,
        chat: &Chat,
        run: &CancelToken,
        tool: &'static str,
        id: &str,
        input: Value,
        shape: impl FnOnce(&mut ToolContext),
    ) -> Self {
        let (mut ctx, events) = call_ctx(reg, chat.id, run, id);
        shape(&mut ctx);
        let reg = Arc::clone(reg);
        let (result_tx, result) = sync_channel(1);
        thread::spawn(move || {
            let _ = result_tx.send(exec(&reg, tool, input, &ctx));
        });
        Self { events, result }
    }

    fn finish(&self) -> ToolDoneEvent {
        self.result
            .recv_timeout(WAIT)
            .expect("tool call never replied")
    }
}

fn buf_text(buf: &SharedBuf) -> String {
    BufferSnapshot::from_arc(buf.read()).text()
}

fn reply_text(done: ToolDoneEvent) -> String {
    let text = done.output.as_text();
    assert!(!done.is_error, "task call failed: {text}");
    text
}

#[test]
fn a_moved_task_keeps_its_slot_and_the_next_task_waits_visibly() {
    let mut opts = serde_json::Map::new();
    opts.insert("max_concurrent".into(), json!(1));
    let (reg, mut host) = load_task_host_with_opts(opts);
    let mut ui = host.take_ui_action_rx().unwrap();
    let chat = Chat::live();
    let (_run_trigger, run) = CancelToken::new();

    let mut first = ModelCall::start(
        &reg,
        &chat,
        &run,
        FIRST_CALL_ID,
        task_input(SCENARIO_PARKED, None),
    );
    let mut showed_waiting_row = false;
    next_event(&mut first.events, |event| {
        showed_waiting_row |= matches!(event, AgentEvent::LiveToolBuf { .. });
        matches!(&event, AgentEvent::ToolMovable { movable: true, .. }).then_some(())
    });
    assert!(!showed_waiting_row, "a free slot needs no waiting row");
    assert_eq!(
        request_move(&host.event_handle(), chat.id, FIRST_CALL_ID),
        MoveOutcome::Moved
    );
    let receipt = first.finish();
    assert!(receipt.backgrounded);
    let receipt = reply_text(receipt);
    assert!(receipt.starts_with(MOVED_RECEIPT), "{receipt}");

    let mut second = ModelCall::start(
        &reg,
        &chat,
        &run,
        SECOND_CALL_ID,
        task_input(SCENARIO_PARKED_SECOND, None),
    );
    let waiting = wait_live_buf(&mut second.events, SECOND_CALL_ID);
    assert_eq!(buf_text(&waiting), WAITING_FOR_SLOT);
    wait(&reg, json!({ "acquires": 2 }));
    assert_eq!(
        request_move(&host.event_handle(), chat.id, SECOND_CALL_ID),
        MoveOutcome::NoHook
    );
    assert!(second.result.try_recv().is_err());
    assert_eq!(probe(&reg)["acquired"], json!(1));

    wait(&reg, json!({ "parked": SCENARIO_PARKED }));
    release(&reg, SCENARIO_PARKED);
    assert_eq!(
        done_text(&next_task_done(&mut ui)),
        (PLAIN_TEXT.to_owned(), false)
    );
    assert_eq!(probe(&reg)["released"], json!(1));

    wait(&reg, json!({ "parked": SCENARIO_PARKED_SECOND }));
    assert_eq!(buf_text(&waiting), "");
    wait_movable(&mut second.events, SECOND_CALL_ID);
    release(&reg, SCENARIO_PARKED_SECOND);
    let result = second.finish();
    assert!(!result.backgrounded);
    assert_eq!(reply_text(result), PLAIN_TEXT);
    let final_body = next_event(&mut second.events, |event| match event {
        AgentEvent::ToolSnapshot { snapshot, .. } => Some(snapshot.text()),
        _ => None,
    });
    assert!(final_body.contains(PLAIN_TEXT), "{final_body}");
}

/// The card only paints on a real prompt, so these tests run the real session
/// API and stub only the model. A subagent dispatches through the process-wide
/// registry, so its tool has to live there.
const PEEK_PLUGIN: &str = "task_policy_peek";
const PEEK_TOOL: &str = "peek";
/// Mirrors the chat's tool row prefix, which a card row repeats before the header.
const PEEK_ROW_PREFIX: &str = "peek> ";
const PEEK_PREFIX: &str = "looked at ";
const PEEK_TARGET: &str = "the frame";
const DRAWN_HEAD: &str = "looked at the frame";
const DRAWN_SPAN_STYLE: &str = "dim";
const DRAWN_STYLE: &str = "string";
const LIVE_CALL_ID: &str = "toolu_live";
const SUB_CALL_ID: &str = "toolu_sub_call";
const LIVE_NAME: &str = "check the fixture";
const LIVE_ANSWER: &str = "nothing to report";
const FAULT_MSG: &str = "the model refused to answer";
const FAULT_TOOL: &str = "the scripted model";
/// What the slot of a finished `peek` row shows for its one-line output.
const PEEK_ANNOTATION: &str = "1 line";
/// Mirrors the card's `STATS_MARK`, which leads its stats row.
const STATS_MARK: &str = "⋯ ";
/// The stats row a run that ended badly leaves on top of its card.
const CUT_SHORT_STATS: &str = "⋯ 1 turn · 1 call";
/// The last row of a run with one call and an answer.
const TOOK: &str = "2 turns · 1 call";

/// A subagent tool that draws its own header, so a card showing it cannot be
/// showing a name the host made up.
const PEEK_SRC: &str = r#"
maki.api.register_tool({
  name = "peek",
  description = "look at one thing",
  schema = { type = "object", properties = { target = { type = "string" } } },
  audiences = { "research_sub" },
  header = function(input)
    local buf = maki.ui.buf()
    buf:line({ { "@PEEK_PREFIX@", "@DRAWN_SPAN_STYLE@" }, { input.target, "@DRAWN_STYLE@" } })
    return buf
  end,
  handler = function()
    return "@PEEK_RESULT@"
  end,
})
"#;

fn peek_src() -> String {
    PEEK_SRC
        .replace("@PEEK_RESULT@", PEEK_RESULT)
        .replace("@PEEK_PREFIX@", PEEK_PREFIX)
        .replace("@DRAWN_SPAN_STYLE@", DRAWN_SPAN_STYLE)
        .replace("@DRAWN_STYLE@", DRAWN_STYLE)
}

/// The task plugin as the host runs it, with only the model assignment
/// stubbed.
fn live_task_source() -> String {
    format!(
        r#"
maki.agent.resolve_model = function() return {{}} end
{TASK_PLUGIN_SRC}
"#
    )
}

fn load_live_host() -> (Arc<ToolRegistry>, PluginHost) {
    load_live_host_with_slots(TASK_DEFAULT_MAX_CONCURRENT)
}

fn load_live_host_with_slots(slots: u64) -> (Arc<ToolRegistry>, PluginHost) {
    load_live_source(&live_task_source(), slots)
}

fn load_live_source(source: &str, slots: u64) -> (Arc<ToolRegistry>, PluginHost) {
    let reg = Arc::clone(ToolRegistry::global_arc());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(
        &host,
        TASK_PLUGIN,
        source,
        BundledLoad {
            opts: serde_json::Map::from_iter([("max_concurrent".into(), json!(slots))]),
            ..BundledLoad::default()
        },
    )
    .unwrap();
    host.load_source(PEEK_PLUGIN, &peek_src()).unwrap();
    (reg, host)
}

fn start_live_task(
    reg: &Arc<ToolRegistry>,
    chat: &Chat,
    run: &CancelToken,
    provider: Arc<dyn Provider>,
) -> ModelCall {
    ModelCall::start_shaped(
        reg,
        chat,
        run,
        TASK_TOOL,
        LIVE_CALL_ID,
        task_input(LIVE_NAME, None),
        |ctx| ctx.provider = provider,
    )
}

/// Each line of a card, as its text and the style of each span.
fn card_lines(buf: &SharedBuf) -> Vec<(String, Vec<String>)> {
    buf.read()
        .iter()
        .map(|line| {
            let text = line.spans.iter().map(|span| span.text.as_str()).collect();
            let styles = line
                .spans
                .iter()
                .map(|span| match &span.style {
                    SpanStyle::Named(name) => name.clone(),
                    _ => String::new(),
                })
                .collect();
            (text, styles)
        })
        .collect()
}

/// A finished `peek` row: its drawn header first, its annotation last. How far
/// apart they are depends on the terminal the test runs in.
fn is_finished_peek_row(row: &str) -> bool {
    row.starts_with(&format!("{FINISHED_MARK}{PEEK_ROW_PREFIX}{DRAWN_HEAD}"))
        && row.ends_with(PEEK_ANNOTATION)
}

fn peek_call() -> ContentBlock {
    ContentBlock::tool_use(SUB_CALL_ID, PEEK_TOOL, json!({ "target": PEEK_TARGET }))
}

#[test]
fn the_card_of_a_running_task_shows_the_header_its_tool_drew() {
    let (reg, _host) = load_live_host();
    let chat = Chat::live();
    let (_run, run) = CancelToken::new();
    let parked = Parked::with_first_turn(LIVE_ANSWER, Some(peek_call()));
    let mut call = start_live_task(&reg, &chat, &run, Arc::clone(&parked.provider));

    let card = wait_live_buf(&mut call.events, LIVE_CALL_ID);
    parked.wait_started();
    parked.release.send(()).unwrap();

    let call_row = format!("{PEEK_ROW_PREFIX}{DRAWN_HEAD}");
    let (_, styles) = poll_until("the subagent's call never reached the card", || {
        card_lines(&card)
            .into_iter()
            .find(|(text, _)| text.contains(&call_row))
    });
    assert_eq!(&styles[2..4], [DRAWN_SPAN_STYLE, DRAWN_STYLE]);

    parked.wait_started();
    parked.release.send(()).unwrap();
    assert_eq!(reply_text(call.finish()), LIVE_ANSWER);
    let last_frame = card_lines(&card);
    assert!(
        last_frame
            .first()
            .is_some_and(|(text, _)| is_finished_peek_row(text)),
        "the card stays until the reply's body takes the row: {last_frame:?}"
    );
    assert_eq!(card.take().head, 0, "a finished card holds no head");
}

/// One turn of the scripted subagent model.
enum Turn {
    Call(ContentBlock),
    Answer(&'static str),
    Fault(&'static str),
    RateLimit,
    Resume(&'static str),
    /// Never answers, like a request that was in flight when the process died.
    Hang,
}

struct Scripted(Mutex<Vec<Turn>>);

fn scripted(turns: Vec<Turn>) -> Arc<dyn Provider> {
    Arc::new(Scripted(Mutex::new(turns)))
}

impl Provider for Scripted {
    fn stream_message<'a>(
        &'a self,
        _: &'a Model,
        messages: &'a [Message],
        _: &'a str,
        _: &'a Value,
        _: &'a UnboundedSender<ProviderEvent>,
        _: RequestOptions,
        _: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        let turn = self.0.lock().unwrap().remove(0);
        Box::pin(async move {
            let (content, stop) = match turn {
                Turn::Call(call) => (vec![call], StopReason::ToolUse),
                Turn::Answer(text) => (
                    vec![ContentBlock::Text { text: text.into() }],
                    StopReason::EndTurn,
                ),
                Turn::RateLimit => return Err(AgentError::api(429, FAULT_MSG)),
                Turn::Hang => return pending().await,
                Turn::Resume(prompt) => {
                    assert!(
                        messages
                            .iter()
                            .any(|m| m.first_text_content() == Some(TASK_PROMPT))
                    );
                    let result = ContentBlock::tool_result(SUB_CALL_ID, PEEK_RESULT, false);
                    assert!(messages.iter().any(|m| m.content.contains(&result)));
                    assert_eq!(
                        messages.last().and_then(Message::first_text_content),
                        Some(prompt)
                    );
                    (
                        vec![ContentBlock::Text {
                            text: LIVE_ANSWER.into(),
                        }],
                        StopReason::EndTurn,
                    )
                }
                Turn::Fault(why) => {
                    return Err(AgentError::Tool {
                        tool: FAULT_TOOL.into(),
                        message: why.into(),
                    });
                }
            };
            Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content,
                    ..Default::default()
                },
                usage: TokenUsage::default(),
                stop_reason: Some(stop),
                input_transformations: Vec::new(),
            })
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Skips the subagent's own calls, which report to the same tab.
fn task_done(ui: &mut UnboundedReceiver<UiAction>, id: &str) -> ToolDoneEvent {
    loop {
        let done = next_task_done(ui);
        if done.id == id {
            return done;
        }
    }
}

#[test_case::test_case(false, None ; "foreground_with_id_only")]
#[test_case::test_case(true, Some(RESUME_PROMPT) ; "background_with_new_instructions")]
fn rate_limited_task_resumes_after_its_completed_tool_call(
    background: bool,
    prompt: Option<&'static str>,
) {
    let (reg, mut host) = load_live_host();
    let mut ui = host.take_ui_action_rx().unwrap();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let script = scripted(vec![
        Turn::Call(peek_call()),
        Turn::RateLimit,
        Turn::Resume(prompt.unwrap_or(CONTINUE_PROMPT)),
    ]);
    let (mut first, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    first.timeouts.retry.max_retries = 0;
    first.provider = Arc::clone(&script);
    let mut input = task_input(LIVE_NAME, None);
    input["background"] = json!(background);
    let mut finish = |done: ToolDoneEvent| {
        if !background {
            return done;
        }
        assert!(done.backgrounded);
        task_done(&mut ui, &done.id)
    };
    let done = finish(exec(&reg, TASK_TOOL, input, &first));
    let (failure, failed) = done_text(&done);
    assert!(
        failed && failure.contains("429") && failure.contains(FIRST_CALL_ID),
        "{failure}"
    );

    let mut resume =
        json!({"resume": FIRST_CALL_ID, "description": "resume task", "prompt": CONTINUE_PROMPT});
    if let Some(prompt) = prompt {
        resume["prompt"] = json!(prompt);
    }
    if background {
        resume["background"] = json!(true);
    }
    let other = Chat::live();
    let (foreign, _events) = call_ctx(&reg, other.id, &run, SECOND_CALL_ID);
    let refused = exec(&reg, TASK_TOOL, resume.clone(), &foreign);
    assert!(refused.is_error && refused.output.as_text().contains(NO_CHECKPOINT));
    let (mut second, _events) = call_ctx(&reg, chat.id, &run, SECOND_CALL_ID);
    second.provider = script;
    let mut invalid = resume.clone();
    invalid["subagent_type"] = json!("general");
    let refused = exec(&reg, TASK_TOOL, invalid, &second);
    assert!(refused.is_error && refused.output.as_text().contains(RESUME_FIELDS));
    let done = finish(exec(&reg, TASK_TOOL, resume.clone(), &second));
    assert_eq!(reply_text(done), LIVE_ANSWER);
    let (third, _events) = call_ctx(&reg, chat.id, &run, THIRD_CALL_ID);
    let reused = exec(&reg, TASK_TOOL, resume, &third);
    assert!(reused.is_error && reused.output.as_text().contains(NO_CHECKPOINT));
}

fn batch_of_one(task: Value) -> Value {
    json!({ "tool_calls": [{ "tool": TASK_TOOL, "parameters": task }] })
}

fn holds_the_round(file: &Path) -> bool {
    fs::read_to_string(file).is_ok_and(|saved| saved.contains(PEEK_RESULT))
}

/// [`Turn::Resume`] checks that the model still sees the round of the first run.
fn assert_resumes(reg: &Arc<ToolRegistry>, chat: &Chat, resume: Value) {
    let (_trigger, run) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(reg, chat.id, &run, THIRD_CALL_ID);
    ctx.provider = scripted(vec![Turn::Resume(CONTINUE_PROMPT)]);
    assert_eq!(reply_text(exec(reg, TASK_TOOL, resume, &ctx)), LIVE_ANSWER);
}

/// What a deploy does to `maki -p`: the run is cut while a subagent waits on
/// the model. The rounds it finished are on disk before the cut, and the
/// reply names the id they are kept under, so a later `task` call resumes the
/// same conversation. A task inside a batch has no call id of its own, so
/// that hint, in the child's section, is the only place its id shows.
#[test_case::test_case(TASK_TOOL, task_input(LIVE_NAME, None) ; "on_its_own")]
#[test_case::test_case(BATCH_TOOL, batch_of_one(task_input(LIVE_NAME, None)) ; "inside_a_batch")]
fn a_task_cut_mid_run_resumes_from_the_rounds_it_saved(tool: &'static str, input: Value) {
    let (reg, host) = load_live_host();
    load_source_as_bundled(
        &host,
        BATCH_PLUGIN,
        BATCH_PLUGIN_SRC,
        BundledLoad::default(),
    )
    .unwrap();
    let chat = Chat::live();
    let (cut, run) = CancelToken::new();
    let script = hangs_after_a_saved_round();
    let mut first = ModelCall::start_shaped(&reg, &chat, &run, tool, FIRST_CALL_ID, input, |ctx| {
        ctx.provider = script
    });
    poll_until("the finished round never reached disk", || {
        saved_files(chat.id)
            .iter()
            .any(|file| holds_the_round(file))
            .then_some(())
    });
    cut.cancel();
    let (reply, _) = done_text(&first.finish());
    let alone = tool == TASK_TOOL;
    assert!(reply.contains(CUT_RESUME_LEAD), "{reply}");
    assert_eq!(reply.starts_with(CUT_RESUME_LEAD), alone, "{reply}");
    let bodies = bodies_of(&mut first.events, FIRST_CALL_ID);
    assert!(!bodies.iter().any(|body| shows_hint(body)), "{bodies:?}");
    let resume = offered_resume(&reply).expect("a cut offers a resume");
    let id = resume["resume"].as_str().expect("the hint names the task");
    assert_eq!(id == FIRST_CALL_ID, alone, "{reply}");
    assert_eq!(
        saved_files(chat.id),
        checkpoint_files(chat.id, id),
        "a cut keeps the files its reply names"
    );

    assert_resumes(&reg, &chat, resume.clone());
    let left = saved_files(chat.id);
    assert!(left.is_empty(), "a finished task leaves no files: {left:?}");
    let (_trigger, run) = CancelToken::new();
    let (second, _events) = call_ctx(&reg, chat.id, &run, SECOND_CALL_ID);
    let (again, _) = done_text(&exec(&reg, TASK_TOOL, resume, &second));
    assert!(again.contains(NO_CHECKPOINT), "{again}");
}

/// A round is sure to be on disk only once the model answered the request
/// after it, so the first one needs a second before the model goes quiet.
fn hangs_after_a_saved_round() -> Arc<dyn Provider> {
    let next_peek = ContentBlock::tool_use(
        NEXT_SUB_CALL_ID,
        PEEK_TOOL,
        json!({ "target": PEEK_TARGET }),
    );
    scripted(vec![
        Turn::Call(peek_call()),
        Turn::Call(next_peek),
        Turn::Hang,
    ])
}

/// Runs {LIVE_CALL_ID} until its first round is on disk. Hold on to the events,
/// or the task is cut short.
fn hang_in_background(
    reg: &Arc<ToolRegistry>,
    chat: &Chat,
    run: &CancelToken,
) -> UnboundedReceiver<Envelope> {
    let (mut ctx, events) = call_ctx(reg, chat.id, run, LIVE_CALL_ID);
    ctx.provider = hangs_after_a_saved_round();
    let receipt = exec(reg, TASK_TOOL, background_input(LIVE_NAME, None), &ctx);
    assert!(receipt.backgrounded, "{}", receipt.output.as_text());
    let [transcript, _] = checkpoint_files(chat.id, LIVE_CALL_ID);
    poll_until("the finished round never reached disk", || {
        holds_the_round(&transcript).then_some(())
    });
    events
}

#[test]
fn a_running_task_refuses_a_resume_and_keeps_its_files() {
    let (reg, _host) = load_live_host();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let _running = hang_in_background(&reg, &chat, &run);

    let (ctx, _events) = call_ctx(&reg, chat.id, &run, SECOND_CALL_ID);
    let resume = resume_input(LIVE_CALL_ID);
    let (refused, failed) = done_text(&exec(&reg, TASK_TOOL, resume, &ctx));
    assert!(failed && refused.contains(STILL_RUNNING), "{refused}");
    assert_eq!(
        saved_files(chat.id),
        checkpoint_files(chat.id, LIVE_CALL_ID)
    );
}

#[test]
fn a_stopped_task_leaves_no_files_and_no_hint() {
    let (reg, mut host) = load_live_host();
    let mut ui = host.take_ui_action_rx().unwrap();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let _running = hang_in_background(&reg, &chat, &run);

    host.event_handle().stop_task(chat.id, LIVE_CALL_ID);
    let (reply, _) = done_text(&task_done(&mut ui, LIVE_CALL_ID));
    assert_eq!(reply.lines().next(), Some(STOPPED_REPLY));
    let left = saved_files(chat.id);
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_task_cut_by_the_end_of_its_chat_resumes_afterwards() {
    let (reg, mut host) = load_live_host();
    let mut ui = host.take_ui_action_rx().unwrap();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let _running = hang_in_background(&reg, &chat, &run);

    end_session(&host, chat.id, SessionEndReason::Shutdown);
    task_done(&mut ui, LIVE_CALL_ID);
    assert_eq!(
        saved_files(chat.id),
        checkpoint_files(chat.id, LIVE_CALL_ID)
    );
    assert_resumes(&reg, &chat, resume_input(LIVE_CALL_ID));
}

/// A killed process never closes its sessions, so a copy taken mid-run is all
/// the next one gets.
#[test]
fn a_killed_task_resumes_from_its_mid_run_files() {
    let (reg, _host) = load_live_host();
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let _running = hang_in_background(&reg, &chat, &run);

    let mid_run = checkpoint_files(chat.id, LIVE_CALL_ID);
    for (file, copy) in mid_run.iter().zip(checkpoint_files(chat.id, FIRST_CALL_ID)) {
        fs::copy(file, copy).unwrap();
    }
    assert_resumes(&reg, &chat, resume_input(FIRST_CALL_ID));
}

/// Its session says nothing before it has a slot, so a host can only reach it
/// through its call. What the user stops leaves nothing to resume.
#[test_case::test_case(false ; "cancelled")]
#[test_case::test_case(true ; "stopped")]
fn a_resume_cut_while_queued_keeps_its_checkpoint_unless_it_was_stopped(is_stopped: bool) {
    let (reg, _host) = load_live_host_with_slots(1);
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (mut first, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    first.provider = scripted(vec![Turn::Call(peek_call()), Turn::Fault(FAULT_MSG)]);
    exec(&reg, TASK_TOOL, task_input(LIVE_NAME, None), &first);
    let _running = hang_in_background(&reg, &chat, &run);

    let (cut, run) = CancelToken::new();
    let resume = resume_input(FIRST_CALL_ID);
    let mut call = None;
    let shape = |ctx: &mut ToolContext| call = ctx.call.clone();
    let tool = TASK_TOOL;
    let mut queued =
        ModelCall::start_shaped(&reg, &chat, &run, tool, SECOND_CALL_ID, resume, shape);
    let card = wait_live_buf(&mut queued.events, SECOND_CALL_ID);
    assert_eq!(buf_text(&card), WAITING_FOR_SLOT);
    match is_stopped {
        true => call.expect("a model call").stop(Cutter::User),
        false => cut.cancel(),
    }

    let (reply, _) = done_text(&queued.finish());
    assert!(!reply.contains(TRACEBACK), "{reply}");
    let files = checkpoint_files(chat.id, SECOND_CALL_ID);
    if is_stopped {
        assert!(offered_resume(&reply).is_none(), "{reply}");
        assert!(!files.iter().any(|f| f.exists()));
        return;
    }
    let offered = offered_resume(&reply).expect("a cut offers a resume");
    assert_eq!(offered["resume"], json!(SECOND_CALL_ID));
    assert!(files.iter().all(|f| f.exists()));
}

/// A stop can come while the model of a task is looked up, before it has a
/// session to hear of it.
#[test_case::test_case(false ; "cancelled")]
#[test_case::test_case(true ; "stopped")]
fn a_resume_cut_before_it_opens_keeps_its_checkpoint_unless_it_was_stopped(is_stopped: bool) {
    let source = format!(
        r#"{}
maki.agent.resolve_model = function(ctx)
  if ctx:tool_use_id() == "{SECOND_CALL_ID}" then
    ctx:live_buf(maki.ui.buf({{ scratch = true }}))
    maki.async.await(1, function(cut)
      maki.async.on_cancel(cut)
    end)
  end
  return {{}}
end
"#,
        live_task_source()
    );
    let (reg, _host) = load_live_source(&source, TASK_DEFAULT_MAX_CONCURRENT);
    let chat = Chat::live();
    let (_trigger, run) = CancelToken::new();
    let (mut first, _events) = call_ctx(&reg, chat.id, &run, FIRST_CALL_ID);
    first.provider = scripted(vec![Turn::Call(peek_call()), Turn::Fault(FAULT_MSG)]);
    exec(&reg, TASK_TOOL, task_input(LIVE_NAME, None), &first);

    let (cut, run) = CancelToken::new();
    let resume = resume_input(FIRST_CALL_ID);
    let mut call = None;
    let shape = |ctx: &mut ToolContext| call = ctx.call.clone();
    let tool = TASK_TOOL;
    let mut opening =
        ModelCall::start_shaped(&reg, &chat, &run, tool, SECOND_CALL_ID, resume, shape);
    wait_live_buf(&mut opening.events, SECOND_CALL_ID);
    match is_stopped {
        true => call.expect("a model call").stop(Cutter::User),
        false => cut.cancel(),
    }

    let (reply, _) = done_text(&opening.finish());
    assert!(!reply.contains(TRACEBACK), "{reply}");
    assert!(offered_resume(&reply).is_none(), "{reply}");
    if is_stopped {
        assert_eq!(reply.lines().next(), Some(STOPPED_REPLY));
        let left = saved_files(chat.id);
        assert!(left.is_empty(), "{left:?}");
        return;
    }
    assert_resumes(&reg, &chat, resume_input(FIRST_CALL_ID));
}

/// A finished task hands its row one body, and the card keeps its last frame
/// until that body takes the row. An answer's body is the answer alone, and a
/// failure's keeps the card's last frame on top of why it failed, without the
/// resume hint that only the model reads. A fault before any call leaves no
/// call row, at most the stats row, had the card painted its thinking first.
#[test_case::test_case(vec![Turn::Call(peek_call()), Turn::Answer(LIVE_ANSWER)], true, LIVE_ANSWER ; "an_answer_takes_the_row")]
#[test_case::test_case(vec![Turn::Call(peek_call()), Turn::Fault(FAULT_MSG)], true, FAULT_MSG ; "a_fault_keeps_the_card")]
#[test_case::test_case(vec![Turn::Fault(FAULT_MSG)], false, FAULT_MSG ; "a_fault_before_any_call_leaves_no_call_row")]
fn a_finished_task_shows_its_verdict_once(turns: Vec<Turn>, card_kept: bool, verdict: &str) {
    let (reg, _host) = load_live_host();
    let chat = Chat::live();
    let (_run, run) = CancelToken::new();
    let mut call = start_live_task(&reg, &chat, &run, scripted(turns));

    let card = wait_live_buf(&mut call.events, LIVE_CALL_ID);
    let (reply, failed) = done_text(&call.finish());
    assert_eq!(failed, verdict == FAULT_MSG, "{reply}");
    assert!(reply.contains(verdict), "{reply}");

    let shown: Vec<String> = card_lines(&card)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    if card_kept {
        if failed {
            assert_eq!(shown.first().map(String::as_str), Some(CUT_SHORT_STATS));
        }
        let call_row = shown.get(usize::from(failed)).map_or("", String::as_str);
        assert!(is_finished_peek_row(call_row), "{shown:?}");
    } else {
        assert!(
            shown.iter().all(|row| row.starts_with(STATS_MARK)),
            "{shown:?}"
        );
    }

    let bodies = bodies_of(&mut call.events, LIVE_CALL_ID);
    let [body] = bodies.as_slice() else {
        panic!("one body per finished task: {bodies:?}");
    };
    assert!(body.contains(verdict) && !shows_hint(body), "{body}");
    if card_kept {
        assert_eq!(body.starts_with(&shown.join("\n")), failed, "{body}");
    }
}

/// A host draws the row again from the reply in the session file.
#[test]
fn a_row_drawn_again_says_what_the_task_took() {
    let (reg, host) = load_live_host();
    let chat = Chat::live();
    let (_run, run) = CancelToken::new();
    let turns = vec![Turn::Call(peek_call()), Turn::Answer(LIVE_ANSWER)];
    let mut call = start_live_task(&reg, &chat, &run, scripted(turns));
    let done = call.finish();
    let live = bodies_of(&mut call.events, LIVE_CALL_ID);
    assert!(live[0].ends_with(TOOK), "{live:?}");

    let (events, mut drawn) = unbounded_channel();
    let handle = host.event_handle();
    handle.request_restore(
        RestoreItem {
            tool: Arc::from(TASK_TOOL),
            tool_use_id: LIVE_CALL_ID.to_owned(),
            output: done.output.as_text(),
            input: task_input(LIVE_NAME, None),
            is_error: done.is_error,
            tool_output_lines: ToolOutputLines::default(),
            theme_gen: None,
            clicks: Vec::new(),
            state: done.output.state().cloned(),
            task_id: None,
            session_id: None,
            reason: RestoreReason::Load,
        },
        EventSender::new(events, 0),
    );
    handle.wait_restore_complete_for_test();

    let drawn = bodies_of(&mut drawn, LIVE_CALL_ID);
    assert_eq!(drawn.last(), live.last());
}
