#![allow(clippy::disallowed_methods)]

use maki_lua::test_support::wait_next;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::iter;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::time::{Duration, Instant};

use crate::common::{end_session, next_event, poll_until};
use futures::FutureExt;
use maki_agent::agent::tool_dispatch;
use maki_agent::live_session::BACKGROUND_PLAN_WRITE_DENIED;
use maki_agent::prompt::PromptId;
use maki_agent::template::Vars;
use maki_agent::tools::test_support::{stub_ctx, stub_seed};
use maki_agent::tools::{
    CallOrigin, DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, ParseError, Tool,
    ToolAudience, ToolContext, ToolExecResult, ToolFilter, ToolInvocation, ToolLive,
    ToolOutputMode, ToolReach, ToolRegistry, ToolSource, timeout_annotation,
};
use maki_agent::{
    AgentEvent, AgentMode, AgentSeed, CallScope, CancelToken, Envelope, EventSender, ModelSlot,
    SessionMailbox, ToolOutput, TurnCompleteEvent,
};
use maki_config::{
    AlwaysThinking, EDIT_SUB_TOOLS, Effect, FILE_WRITE_TOOLS, Permission, PluginsConfig,
    ThinkingDisplay, ThinkingLines, ToolKey, ToolOutputLines,
};
use maki_lua::test_support::{BundledLoad, fire_autocmd, load_source_as_bundled, runtime};
use maki_lua::{
    INERT_WITH_MUTABLE_PATH_ERR, INERT_WITH_SCOPES_ERR, InitFiles, Interaction, KEY_WARNING,
    MAX_INFLIGHT_TOOLS, MCP_HINT, NO_UI_ERR, PERMISSION_NAME_WARNING, PERMISSION_SHAPE_ERR,
    PluginError, PluginHost, PluginPermissions, SKIPPED_PLUGIN_WARNING, SessionEndReason,
    UNDECLARED_REACH, UNPAID_REACH_ERR, UiAction, WARM_TOOL_CAP, WinCommand,
    set_allowed_private_hosts,
};
use maki_providers::Timeouts;
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, Role,
    StopReason, StreamResponse, ThinkingConfig, TokenUsage,
};
use maki_storage::id::{MakiId, SessionRef};
#[cfg(unix)]
use rustix::process::{Pid, test_kill_process_group};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;

const BUILTIN_COMMANDS: &[&str] = &["/sessions", "/rename", "/tasks"];
const SNAPSHOT_ENVIRONMENT: &str =
    "Environment:\n- Working directory: /example\n- Platform: example\n- Date: 2000-01-01";
const SNAPSHOT_INSTRUCTIONS: &str = "\n\nEXAMPLE_INSTRUCTIONS";
const BASH_HIGHLIGHT_TIMEOUT_SECS: u64 = 10;
const BASH_HIGHLIGHT_COMMAND: &str = "printf ready";
const BASH_HIGHLIGHT_OUTPUT: &str = "ready";
const BASH_PARKED_HIGHLIGHT_SRC: &str = r#"
local gate = maki.async.semaphore(1)
maki.ui.highlight = function()
    local held = gate:acquire()
    gate:acquire()
    held:release()
end
"#;
const NARGS_ERR: &str = r#"'nargs' must be 0, 1, "?", "*", or "+""#;
const GLOBAL_PACK_ONLY_ERR: &str = "only available in the global init.lua";
const USAGE_TOOL_NAME: &str = "usage_child";
const USAGE_VALUE: &str = "12.3k↑ 456↓ $0.123";
const USAGE_OUTPUT: &str = "usage_done";
const INSTRUCTION_CONTENT: &str = "sub rules";
const FLOORED_PACKAGE: &str = "future_pack";
const SIBLING_PACKAGE: &str = "sibling_pack";
const MALFORMED_FLOOR: &str = "min_maki_version = 12\n";
const SHADOWED_TOOL: &str = "skill";
const REPLACEMENT_PLUGIN: &str = "my_skill";
const REPLACEMENT_DESC: &str = "took the builtin name over";
const PERMISSION_KEYED_TOOL: &str = "task";
const OTHER_PERMISSION_KEYED_TOOL: &str = "write";
const PLAIN_TOOL: &str = "plain_helper";
const FILE_WRITE_TOOLS_DRIFT: &str = "fs_write tool declarations drifted from FILE_WRITE_TOOLS, update the const or the \
     register_tool declaration";
const KAGI_KEY_ENV: &str = "KAGI_API_KEY";
const MEMORY_RULES_DROPPED: &str = "memory pre-approved tools nobody had registered yet, so it must load after the plugins owning them";
const MODULE_NOT_FOUND: &str = "module not found";
const INDEX_PLUGIN: &str = "index";
const INDEXER_MODULE: &str = "indexer";
const LANGUAGES_MODULE: &str = "languages";
const LIB_MODULE: &str = "maki.truncate";
const LIB_MODULE_FILE: &str = "lua/maki/truncate.lua";
const OWN_MODULE_MARK: &str = "the pack's own module";

/// Lua tools cannot publish `ToolLive::Usage` (only the subagent relay does), so
/// a native stub stands in for one.
struct UsageTool;

impl ToolInvocation for UsageTool {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(USAGE_TOOL_NAME.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        Box::pin(async move {
            if let Some(sink) = &ctx.live_sink {
                let _ = sink.send(ToolLive::Usage(USAGE_VALUE.into()));
            }
            ToolExecResult::from(Ok::<_, String>(ToolOutput::Plain(USAGE_OUTPUT.into())))
        })
    }
}

impl Tool for UsageTool {
    fn name(&self) -> &str {
        USAGE_TOOL_NAME
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        "emits usage".into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        Ok(Box::new(UsageTool))
    }
}

fn fresh_registry() -> Arc<ToolRegistry> {
    Arc::new(ToolRegistry::new())
}

/// The shell creates the redirect target before `printf` writes to it, so this
/// waits for a parseable pid, not for the file.
#[cfg(unix)]
fn read_pid(path: &Path) -> Pid {
    poll_until("the job did not publish its process id", || {
        let pid = std::fs::read_to_string(path).ok()?.parse().ok()?;
        Pid::from_raw(pid)
    })
}

/// The job has to outlive `WAIT`, or it ends on its own and passes for killed.
#[cfg(unix)]
fn wait_group_gone(pid: Pid, what: &str) {
    poll_until(what, || test_kill_process_group(pid).is_err().then_some(()));
}

fn builtins_host() -> (Arc<ToolRegistry>, PluginHost) {
    builtins_host_with(&PluginsConfig::from_plugins(HashMap::new()))
}

fn builtins_host_with(config: &PluginsConfig) -> (Arc<ToolRegistry>, PluginHost) {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_builtins(config).unwrap();
    (reg, host)
}

/// To load them all takes longer than most tests of one.
fn builtin_host(name: &str) -> (Arc<ToolRegistry>, PluginHost) {
    builtins_host_with(&PluginsConfig {
        enabled: true,
        names: vec![name.to_owned()],
        packages: Vec::new(),
        opts: HashMap::new(),
    })
}

/// What the model reads with every built-in plugin's hints filled in. The
/// bare templates are pinned in `maki-agent/src/prompts/tests`, which also
/// covers the plan prompt, since no plugin hints into it.
#[test_case::test_case(PromptId::System, "system" ; "system")]
#[test_case::test_case(PromptId::Research, "research" ; "research")]
#[test_case::test_case(PromptId::General, "general" ; "general")]
fn builtin_plugins_prompt(id: PromptId, name: &str) {
    let (_reg, host) = builtins_host();
    let slots = runtime().block_on(host.event_handle().collect_prompt_slots(None));
    let vars = Vars::new().set("{environment}", SNAPSHOT_ENVIRONMENT);
    insta::assert_snapshot!(
        format!("builtin_plugins_prompt_{name}"),
        slots.render(id, &vars, SNAPSHOT_INSTRUCTIONS)
    );
}

/// A tool can be registered and still stay invisible to the model, so this
/// reads the array under a request's filter. No describe fn is asked here.
fn tool_description(reg: &ToolRegistry, agent: &maki_config::AgentConfig, name: &str) -> String {
    let model = Model::from_spec("anthropic/claude-opus-4-8").unwrap();
    let filter = ToolFilter::from_config(agent, &model, &[]);
    let ctx = DescriptionContext {
        filter: &filter,
        audience: ToolAudience::MAIN,
        workflow: false,
        mcp: false,
    };
    let defs = reg.definitions(&Vars::new(), &ctx, false);
    let def = defs
        .as_array()
        .expect("definitions returns an array")
        .iter()
        .find(|def| def["name"] == name)
        .unwrap_or_else(|| panic!("{name} must reach the model"));
    def["description"]
        .as_str()
        .expect("description is a string")
        .to_owned()
}

fn exec_tool(reg: &ToolRegistry, name: &str, input: serde_json::Value) -> Result<String, String> {
    exec_tool_in(reg, name, input, None)
}

/// Runs {handler}, the Lua source of a function, as the handler of a tool
/// that takes no input.
fn run_handler(handler: &str) -> Result<String, String> {
    const TOOL: &str = "handler_under_test";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "{TOOL}",
            description = "runs one handler",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = {handler}
        }})"#,
    );
    host.load_source("handler_plugin", &src).unwrap();
    exec_tool(&reg, TOOL, serde_json::json!({}))
}

fn exec_tool_in(
    reg: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
    registry_override: Option<Arc<ToolRegistry>>,
) -> Result<String, String> {
    exec_output_in(reg, name, input, registry_override).map(|out| match out {
        maki_agent::ToolOutput::Plain(s) => s.text,
        other => panic!("unexpected output: {other:?}"),
    })
}

fn exec_tool_output(
    reg: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
) -> Result<maki_agent::ToolOutput, String> {
    exec_output_in(reg, name, input, None)
}

fn exec_output_in(
    reg: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
    registry_override: Option<Arc<ToolRegistry>>,
) -> Result<maki_agent::ToolOutput, String> {
    let entry = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    if let Some(r) = registry_override {
        ctx.registry = r;
    }
    runtime().block_on(inv.execute(&ctx)).output
}

const ECHO_PLUGIN: &str = r#"
maki.api.register_tool({
    name = "echo_",
    description = "echo",
    schema = {
        type = "object",
        properties = { msg = { type = "string" } },
        required = { "msg" }
    },
    audiences = { "main" },
    handler = function(input, ctx)
        return input.msg
    end
})
"#;

const MINIMAL_SCHEMA: &str =
    r#"{ type = "object", properties = {}, additionalProperties = false }"#;

const SHORTHAND_VALUE: &str = "Red";

const STRING_FIELD_SCHEMA: &str = r#"{
    type = "object",
    properties = { url = { type = "string" } },
    required = { "url" },
}"#;

const INVALID_PERMISSION_SCOPE_ERR: &str = "not in schema properties or not type 'string'";
const BAD_NAME_SRC: &str = r#"name = "bad name!", description = "test""#;
const EMPTY_DESC_SRC: &str = r#"name = "valid_name", description = """#;
const EMPTY_AUD_SRC: &str = r#"name = "no_aud", description = "test", audiences = {}"#;
const UNKNOWN_AUD_SRC: &str =
    r#"name = "bad_aud", description = "test", audiences = { "wurkflow" }"#;
const STRING_EXAMPLES_SRC: &str = r#"name = "ex_bad", description = "test", examples = "[]""#;
const TIMEOUT_FIELD_NOT_IN_SCHEMA_SRC: &str = r#"name = "to_bad", description = "test", start_annotation = { field = "timeout", kind = "timeout" }"#;
const SCOPE_MISSING_FIELD_SRC: &str = r#"name = "bad_scope", description = "test", permission = "fs_write", permission_scopes = "nonexistent""#;
const SCOPE_NON_STRING_FIELD_SRC: &str = r#"name = "bad_scope", description = "test", permission = "fs_write", permission_scopes = "count""#;
const OLD_SCOPE_KEY_SRC: &str =
    r#"name = "old_key", description = "test", permission_scope = "url""#;
const WRONG_TYPE_SCOPES_SRC: &str =
    r#"name = "num_scope", description = "test", permission = "fs_write", permission_scopes = 42"#;
const SCOPES_WITHOUT_PERMISSION_SRC: &str =
    r#"name = "no_perm", description = "test", permission_scopes = "url""#;
const UNKNOWN_PERMISSION_SRC: &str = r#"name = "bad_perm", description = "test", permission = "filesystem", permission_scopes = "url""#;
const FS_WRITE_WITHOUT_MUTABLE_PATH_SRC: &str = r#"name = "no_mpath", description = "test", permission = "fs_write", permission_scopes = "url""#;
const INERT_WITH_SCOPES_SRC: &str =
    r#"name = "inert_scoped", description = "test", permission = {}, permission_scopes = "url""#;
const INERT_WITH_MUTABLE_PATH_SRC: &str =
    r#"name = "inert_writer", description = "test", permission = {}, mutable_path = "url""#;
const PERMISSION_LIST_SRC: &str =
    r#"name = "perm_list", description = "test", permission = { "fs_read" }"#;
const PERMISSION_MAP_SRC: &str =
    r#"name = "perm_map", description = "test", permission = { fs_read = true }"#;
const INERT_TOOL: &str = "inert_";
const SECOND_UNDECLARED_TOOL: &str = "echo2_";
const INERT_TOOL_SRC: &str = r#"maki.api.register_tool({
    name = "inert_",
    description = "reaches nothing",
    schema = { type = "object", properties = {} },
    permission = {},
    handler = function() return "" end,
})"#;
const SECOND_UNDECLARED_SRC: &str = r#"maki.api.register_tool({
    name = "echo2_",
    description = "declares nothing either",
    schema = { type = "object", properties = {} },
    handler = function() return "" end,
})"#;
const NON_STRING_FIELD_SCHEMA: &str = r#"{
    type = "object",
    properties = { count = { type = "integer" } },
    required = { "count" },
}"#;

const CODE_SCHEMA: &str = r#"{
    type = "object",
    properties = { code = { type = "string" } },
    required = { "code" },
}"#;

const TIMEOUT_SCHEMA: &str = r#"{
    type = "object",
    properties = { timeout = { type = "integer" } },
    required = { "timeout" },
}"#;

const ARRAY_SCHEMA: &str = r#"{
    type = "object",
    properties = { edits = { type = "array", items = { type = "integer" } } },
    required = { "edits" },
}"#;

const START_ANNOTATION_COUNT_NON_ARRAY_SRC: &str =
    r#"name = "sa_bad", description = "test", start_annotation = "name""#;
const STRING_NAME_SCHEMA: &str = r#"{
    type = "object",
    properties = { name = { type = "string" } },
    required = { "name" },
}"#;
const JOB_BAD_CWD: &str = "~/definitely/not/a/dir";
const JOB_BAD_CWD_ERR_PREFIX: &str = "cwd is not a directory: ";
const JOB_UNKNOWN_ID: u32 = 999_999;
const JOBWAIT_UNKNOWN_ERR: &str = "jobwait: unknown job id or already waited";
const NO_STDIN_ERR: &str = "job: stdin is not an open pipe";
const JOB_NOT_FOUND_ERR: &str = "job: not found";
const CHANCLOSE_STREAM_ERR: &str = "chanclose: you can close only \"stdin\"";
const STDIN_MODE_ERR: &str = "jobstart: stdin must be \"pipe\" or \"null\"";
const NIL_WITHOUT_JOBS_ERR: &str =
    "handler returned nil without calling ctx:finish() or starting jobs";
const FINISH_CALLED_TWICE_ERR: &str = "ctx:finish() already called";
const DEADLINE_ALREADY_SET_ERR: &str = "ctx:set_deadline() already called";
const TIMED_OUT_SUBSTR: &str = "timed out";
const PARKED_PAST_DEADLINE_TOOL: &str = "parked_past_deadline";
const PARKED_PAST_DEADLINE_ERR: &str = "tool parked_past_deadline timed out after 0s";
const ALREADY_CALLED_ERR: &str = "already called";
const UNKNOWN_FIELD_ERR: &str = "unknown field";
const PERMISSION_DENIED_MSG: &str = "permission denied";
const NOT_GRANTED: &str = "not granted for this plugin";

#[test]
fn stdlib_globals_accessible() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    for global in &["os", "debug", "string", "table", "math"] {
        let source =
            format!(r#"if {global} == nil then error("stdlib missing: {global} is nil") end"#);
        host.load_source(&format!("stdlib_check_{global}"), &source)
            .unwrap_or_else(|e| panic!("stdlib check for {global} failed: {e}"));
    }
}

#[test]
fn dangerous_globals_blocked() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    for global in &["io", "package"] {
        let source =
            format!(r#"if {global} ~= nil then error("sandbox leak: {global} is not nil") end"#);
        host.load_source(&format!("sandbox_check_{global}"), &source)
            .unwrap_or_else(|e| panic!("sandbox check for {global} failed: {e}"));
    }
}

#[test]
fn register_echo_tool() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("echo_plugin", ECHO_PLUGIN).unwrap();

    let entry = reg.get("echo_").expect("echo_ tool not registered");
    assert_eq!(entry.tool.name(), "echo_");
    assert_eq!(entry.source.plugin.as_ref(), "echo_plugin");
    assert_eq!(entry.tool.tool_kind(), None);

    let out = exec_tool(&reg, "echo_", serde_json::json!({"msg": "hello"})).unwrap();
    assert_eq!(out, "hello");
}

const NULL_PROBE_PLUGIN: &str = r#"
maki.api.register_tool({
    name = "null_probe",
    description = "reports how null arrives",
    schema = {
        type = "object",
        properties = { opts = { type = "object", additionalProperties = true } },
    },
    audiences = { "main" },
    handler = function(input)
        return table.concat({
            tostring(input.opts.depth == nil),
            tostring(input.opts.tags[2] == nil),
            tostring(#input.opts.tags),
        }, ",")
    end,
})
"#;

/// A truthy sentinel in `if opts.limit then` would silently break every tool
/// handler, so JSON the host hands a handler stays nil for null.
#[test]
fn tool_handler_receives_nil_for_json_null() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("null_probe", NULL_PROBE_PLUGIN).unwrap();

    let out = exec_tool(
        &reg,
        "null_probe",
        json!({"opts": {"depth": null, "tags": ["a", null]}}),
    )
    .unwrap();

    assert_eq!(out, "true,true,1");
}

const SESSION_PLUGIN: &str = r#"
maki.api.register_tool({
    name = "whoami",
    description = "reports the calling session",
    schema = { type = "object", properties = {}, additionalProperties = false },
    handler = function(_, ctx)
        return "id:" .. tostring(ctx:session_id())
    end,
})
"#;

fn exec_with_ctx(
    reg: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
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
            maki_agent::ToolOutput::Plain(s) => s.text,
            other => panic!("unexpected output: {other:?}"),
        })
}

/// The point of the whole thing: a handler learns who called it without
/// asking `maki.session.current()`, which answers with whoever is focused.
#[test]
fn handler_reads_the_calling_session() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("session_plugin", SESSION_PLUGIN).unwrap();

    let session: SessionRef = "01965087-4c71-7f00-8000-000000000000"
        .parse()
        .expect("valid session id");
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    ctx.session_id = Some(session.clone());

    let out = exec_with_ctx(&reg, "whoami", json!({}), &ctx).unwrap();
    assert_eq!(
        out,
        format!("id:{}", session.id()),
        "lua sees the canonical form, so it compares equal to maki.session.current()"
    );
    assert_ne!(
        out,
        format!("id:{}", session.as_str()),
        "the verbatim form would not match ids from maki.session.live()"
    );
}

const TASK_PLUGIN: &str = r#"
maki.api.register_tool({
    name = "which_task",
    description = "reports the calling task",
    schema = { type = "object", properties = {}, additionalProperties = false },
    handler = function(_, ctx)
        return "task:" .. ctx:task_id()
    end,
})
"#;

const SUBAGENT_TASK_ID: &str = "toolu_sub";

/// A subagent shares the parent's session id, so the task id is what a
/// plugin keys per-chat state on.
#[test_case::test_case(None, "task:main" ; "session_owner")]
#[test_case::test_case(Some(SUBAGENT_TASK_ID), "task:toolu_sub" ; "subagent")]
fn ctx_task_id_names_the_calling_chat(task_id: Option<&str>, expected: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("task_plugin", TASK_PLUGIN).unwrap();
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    ctx.task_id = task_id.map(Arc::from);
    assert_eq!(
        exec_with_ctx(&reg, "which_task", json!({}), &ctx).unwrap(),
        expected
    );
}

#[test]
fn handler_without_a_session_gets_nil_and_no_error() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("session_plugin", SESSION_PLUGIN).unwrap();

    let ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    assert_eq!(
        exec_with_ctx(&reg, "whoami", json!({}), &ctx).unwrap(),
        "id:nil"
    );
}

#[test]
fn unload_round_trip() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    host.load_source("unload_test", ECHO_PLUGIN).unwrap();
    assert!(reg.has("echo_"));

    host.unload("unload_test").unwrap();
    assert!(!reg.has("echo_"));
}

const PERMISSION_RULE_SRC: &str =
    r#"maki.api.register_permission_rule({ tool = "edit", scope = "/tmp/x/**" })"#;
const NO_RULE_SRC: &str = "local _ = 1";
/// A rule can only name a registered tool, and it reads the permission it needs
/// off that tool, so the rule tests have to provide one.
const EDIT_TOOL_SRC: &str = r#"maki.api.register_tool({
    name = "edit",
    description = "test edit tool",
    schema = { type = "object", properties = { path = { type = "string" } }, required = { "path" } },
    permission = "fs_write",
    permission_scopes = "path",
    mutable_path = "path",
    handler = function() return "" end,
})"#;

#[test]
fn permission_rule_lands_in_store_and_unload_clears() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    host.load_source("tool_owner", EDIT_TOOL_SRC).unwrap();
    host.load_source("perm_plugin", PERMISSION_RULE_SRC)
        .unwrap();
    let rules = host.plugin_rules().snapshot();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].tool, ToolKey::native("edit"));
    assert_eq!(rules[0].scope.as_deref(), Some("/tmp/x/**"));
    assert_eq!(rules[0].effect, Effect::Allow);

    host.unload("perm_plugin").unwrap();
    assert!(host.plugin_rules().snapshot().is_empty());
}

#[test]
fn permission_rule_failed_load_leaves_store_empty() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    host.load_source("tool_owner", EDIT_TOOL_SRC).unwrap();
    let src = format!("{PERMISSION_RULE_SRC}\nerror('boom after rule')");
    let err = host
        .load_source("perm_broken", &src)
        .expect_err("expected lua error");
    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(host.plugin_rules().snapshot().is_empty());
}

#[test]
fn reload_clears_stale_rules_of_that_plugin_only() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    host.load_source("tool_owner", EDIT_TOOL_SRC).unwrap();
    host.load_source("perm_a", PERMISSION_RULE_SRC).unwrap();
    host.load_source(
        "perm_b",
        r#"maki.api.register_permission_rule({ tool = "write", scope = "/tmp/y/**", effect = "deny" })"#,
    )
    .unwrap();
    assert_eq!(host.plugin_rules().snapshot().len(), 2);

    host.load_source("perm_a", NO_RULE_SRC).unwrap();
    let rules = host.plugin_rules().snapshot();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].tool, ToolKey::native("write"));
    assert_eq!(rules[0].scope.as_deref(), Some("/tmp/y/**"));
    assert_eq!(rules[0].effect, Effect::Deny);
}

const TOOL_PERMISSION_NOT_GRANTED: &str = "which this plugin was not granted";
/// No `permission_scopes`, so the permission manager never consults it and a
/// rule naming it could only ever do nothing.
const UNCHECKED_EDIT_TOOL_SRC: &str = r#"maki.api.register_tool({
    name = "edit",
    description = "unchecked",
    schema = { type = "object", properties = {} },
    handler = function() return "" end,
})"#;
/// Declares what it reaches, still nothing to prompt.
const READ_ONLY_EDIT_TOOL_SRC: &str = r#"maki.api.register_tool({
    name = "edit",
    description = "read-only",
    schema = { type = "object", properties = {} },
    permission = "fs_read",
    handler = function() return "" end,
})"#;

/// A package is the only entry point that runs lua under a permission set the
/// plugin did not pick for itself.
fn load_package_with(
    host: &PluginHost,
    src: &str,
    permissions: maki_lua::PluginPermissions,
) -> Result<(), PluginError> {
    let pkg = package_dir(&[("plugin.lua", src)]);
    host.load_package("pack", pkg.path(), permissions, Default::default())
}

/// An allow is delegation, so it survives only when the plugin holds the
/// permission the named tool exposes and that tool is one the permission
/// manager would ever consult. When it does not survive it costs the rule and
/// not the plugin: the call simply prompts as it would have without it.
#[test_case::test_case(EDIT_TOOL_SRC, true => 1 ; "granted_plugin_pre_approves_a_checked_tool")]
#[test_case::test_case(EDIT_TOOL_SRC, false => 0 ; "plugin_granted_nothing_pre_approves_nothing")]
#[test_case::test_case(NO_RULE_SRC, true => 0 ; "no_such_tool_is_registered")]
#[test_case::test_case(UNCHECKED_EDIT_TOOL_SRC, true => 0 ; "tool_is_never_permission_checked")]
#[test_case::test_case(READ_ONLY_EDIT_TOOL_SRC, true => 0 ; "tool_declares_reach_but_never_prompts")]
fn allow_rule_survives_only_when_delegated(owner_src: &str, granted: bool) -> usize {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("tool_owner", owner_src).unwrap();

    let permissions = if granted {
        maki_lua::PluginPermissions::trusted()
    } else {
        maki_lua::PluginPermissions::denied()
    };
    load_package_with(&host, PERMISSION_RULE_SRC, permissions)
        .expect("a rule that does not hold up must not fail the load");
    host.plugin_rules().snapshot().len()
}

/// A deny only ever takes authority away, so nothing about it is checked: not
/// the permission, not the blanket scope, not even whether the tool exists.
#[test]
fn deny_rule_is_never_filtered() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    load_package_with(
        &host,
        r#"maki.api.register_permission_rule({ tool = "edit", scope = "*", effect = "deny" })"#,
        maki_lua::PluginPermissions::denied(),
    )
    .unwrap();

    let rules = host.plugin_rules().snapshot();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].effect, Effect::Deny);
}

/// The delegation rule from the other side: shipping a tool is itself a use of
/// the permission that tool exposes.
#[test]
fn register_tool_cannot_expose_a_permission_it_lacks() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let err = load_package_with(&host, EDIT_TOOL_SRC, maki_lua::PluginPermissions::denied())
        .expect_err("a package granted nothing must not ship an fs_write tool");
    assert!(
        err.to_string().contains(TOOL_PERMISSION_NOT_GRANTED),
        "got: {err}"
    );
}

/// Rules resolve when the load commits, not while the chunks run, so a plugin
/// can pre-approve a tool it ships itself whichever line comes first.
#[test]
fn permission_rule_can_name_a_tool_the_same_plugin_registers() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    host.load_source(
        "self_owner",
        &format!("{PERMISSION_RULE_SRC}\n{EDIT_TOOL_SRC}"),
    )
    .unwrap();

    assert_eq!(host.plugin_rules().snapshot().len(), 1);
}

#[test_case::test_case(r#"{ tool = "srv.tool", scope = "/x/**" }"#, "only native tools are allowed" ; "mcp_tool")]
#[test_case::test_case(r#"{ tool = "mcp:srv", scope = "/x/**" }"#, "invalid tool name" ; "invalid_tool_chars")]
#[test_case::test_case(r#"{ tool = "*", scope = "/x/**" }"#, "only native tools are allowed" ; "wildcard_tool")]
#[test_case::test_case(r#"{ scope = "/x/**" }"#, "'tool' must be a native tool name string" ; "missing_tool")]
#[test_case::test_case(r#"{ tool = "edit" }"#, "'scope' must be a string" ; "missing_scope")]
#[test_case::test_case(r#"{ tool = "edit", scope = "" }"#, "'scope' must be non-empty" ; "empty_scope")]
#[test_case::test_case(r#"{ tool = "edit", scope = "/x/**", effect = "maybe" }"#, "invalid effect 'maybe'" ; "bad_effect")]
#[test_case::test_case(r#"{ tool = "edit", scope = "/x/**", bogus = 1 }"#, "unknown key 'bogus'" ; "unknown_key")]
#[test_case::test_case(r#"{ tool = "edit", scope = "*" }"#, "matches every scope" ; "star_scope")]
#[test_case::test_case(r#"{ tool = "edit", scope = "**" }"#, "matches every scope" ; "double_star_scope")]
#[test_case::test_case(r#"{ tool = "edit", scope = "/*" }"#, "matches every scope" ; "root_star_scope")]
#[test_case::test_case(r#"{ tool = "edit", scope = "/**" }"#, "matches every scope" ; "root_double_star_scope")]
fn permission_rule_validation_rejects(spec: &str, expected_err: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_source(
            "perm_invalid",
            &format!("maki.api.register_permission_rule({spec})"),
        )
        .expect_err("expected validation error");
    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(err.to_string().contains(expected_err), "got: {err}");
}

#[test_case::test_case(BAD_NAME_SRC, MINIMAL_SCHEMA, "invalid name" ; "invalid_tool_name")]
#[test_case::test_case(EMPTY_DESC_SRC, MINIMAL_SCHEMA, "description must be non-empty" ; "empty_description")]
#[test_case::test_case(EMPTY_AUD_SRC, MINIMAL_SCHEMA, "audiences" ; "empty_audiences")]
#[test_case::test_case(UNKNOWN_AUD_SRC, MINIMAL_SCHEMA, "unknown audience" ; "unknown_audience")]
#[test_case::test_case(STRING_EXAMPLES_SRC, MINIMAL_SCHEMA, "'examples' must be a table" ; "string_examples")]
#[test_case::test_case(TIMEOUT_FIELD_NOT_IN_SCHEMA_SRC, MINIMAL_SCHEMA, "not type 'integer'" ; "timeout_field_not_in_schema")]
#[test_case::test_case(SCOPE_MISSING_FIELD_SRC, STRING_FIELD_SCHEMA, INVALID_PERMISSION_SCOPE_ERR ; "permission_scopes_missing_field")]
#[test_case::test_case(SCOPE_NON_STRING_FIELD_SRC, NON_STRING_FIELD_SCHEMA, INVALID_PERMISSION_SCOPE_ERR ; "permission_scopes_non_string_field")]
#[test_case::test_case(OLD_SCOPE_KEY_SRC, MINIMAL_SCHEMA, "'permission_scope' was removed" ; "old_permission_scope_key")]
#[test_case::test_case(WRONG_TYPE_SCOPES_SRC, MINIMAL_SCHEMA, "'permission_scopes' must be a string field name or a function" ; "permission_scopes_wrong_type")]
#[test_case::test_case(SCOPES_WITHOUT_PERMISSION_SRC, STRING_FIELD_SCHEMA, "must declare 'permission'" ; "scopes_without_permission")]
#[test_case::test_case(UNKNOWN_PERMISSION_SRC, STRING_FIELD_SCHEMA, "unknown permission 'filesystem'" ; "unknown_permission")]
#[test_case::test_case(FS_WRITE_WITHOUT_MUTABLE_PATH_SRC, STRING_FIELD_SCHEMA, "no 'mutable_path'" ; "fs_write_without_mutable_path")]
#[test_case::test_case(INERT_WITH_SCOPES_SRC, STRING_FIELD_SCHEMA, INERT_WITH_SCOPES_ERR ; "inert_with_scopes")]
#[test_case::test_case(INERT_WITH_MUTABLE_PATH_SRC, STRING_FIELD_SCHEMA, INERT_WITH_MUTABLE_PATH_ERR ; "inert_with_mutable_path")]
#[test_case::test_case(PERMISSION_LIST_SRC, MINIMAL_SCHEMA, PERMISSION_SHAPE_ERR ; "permission_list")]
#[test_case::test_case(PERMISSION_MAP_SRC, MINIMAL_SCHEMA, PERMISSION_SHAPE_ERR ; "permission_map")]
fn registration_validation_rejects(fields: &str, schema: &str, expected_err: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            {fields},
            schema = {schema},
            handler = function(input, ctx) return "" end
        }})"#,
    );
    let err = host
        .load_source("validation_test", &src)
        .expect_err("expected validation error");
    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(err.to_string().contains(expected_err), "got: {err}");
}

/// `permission` alone is the read-only shape: it names what the tool reaches
/// for hooks and sessions handed it, and no call ever stops at the prompt.
#[test]
fn permission_without_scopes_declares_reach_and_never_prompts() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("tool_owner", READ_ONLY_EDIT_TOOL_SRC)
        .unwrap();

    let tool = &reg.get("edit").unwrap().tool;
    let inv = tool.parse(&json!({})).unwrap();

    assert_eq!(
        tool.reach(),
        Some(ToolReach::Capability {
            permission: Permission::FsRead,
            prompted: false,
        })
    );
    assert!(runtime().block_on(inv.permission_scopes()).is_none());
}

/// `{}` needs no grant, so a plugin holding nothing can declare it.
/// `maki.NIL` reads as absent, which keeps the undeclared price.
#[test_case::test_case("{}", Some(ToolReach::Inert) ; "empty_permission_table_declares_inert_reach")]
#[test_case::test_case("maki.NIL", None ; "nil_permission_stays_undeclared")]
fn a_permission_declaration_sets_the_tool_reach(permission: &str, expected: Option<ToolReach>) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "{INERT_TOOL}",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            permission = {permission},
            handler = function() return "" end,
        }})"#,
    );
    host.load_source_with_permissions("tool_owner", &src, PluginPermissions::denied())
        .unwrap();

    let tool = &reg.get(INERT_TOOL).unwrap().tool;
    let inv = tool.parse(&json!({})).unwrap();

    assert_eq!(tool.reach(), expected);
    assert!(runtime().block_on(inv.permission_scopes()).is_none());
}

#[test]
fn permission_scopes_valid_string_field_accepted() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"maki.api.register_tool({{
            name = "ok_scope",
            description = "test",
            schema = {STRING_FIELD_SCHEMA},
            permission = "net",
            permission_scopes = "url",
            handler = function() return "" end
        }})"#,
    );
    host.load_source("ok_scope_plugin", &src).unwrap();
    assert!(reg.has("ok_scope"));
}

#[test]
fn tool_kind_flows_to_trait() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"maki.api.register_tool({{
            name = "my_fetcher",
            description = "fetches things",
            schema = {MINIMAL_SCHEMA},
            kind = "fetch",
            handler = function() return "" end
        }})"#,
    );
    host.load_source("kind_plugin", &src).unwrap();
    let entry = reg.get("my_fetcher").expect("tool not registered");
    assert_eq!(entry.tool.tool_kind(), Some("fetch"));
}

/// `get_tool` handles are the boundary between plugins: they never throw
/// (errors become nil) and their returns are normalized, so a composing
/// caller like batch needs no pcall of its own.
#[test]
fn get_tool_returns_normalized_header_and_restore_handles() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"
        maki.api.register_tool({{
            name = "styled_tool",
            description = "t",
            schema = {STRING_FIELD_SCHEMA},
            handler = function() return "ok" end,
            header = function(input) return "H:" .. input.url, "ignored" end,
            restore = function(input)
                if input.with_body then
                    local b = maki.ui.buf()
                    b:line("body")
                    return {{ body = b }}
                end
                return {{}}
            end,
        }})
        maki.api.register_tool({{
            name = "throwing_tool",
            description = "t",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "ok" end,
            header = function() error("kaboom") end,
            restore = function() error("kaboom") end,
        }})
        maki.api.register_tool({{
            name = "handle_probe",
            description = "p",
            schema = {MINIMAL_SCHEMA},
            handler = function()
                local t = maki.api.get_tool("styled_tool")
                if not t then return nil, "not found" end
                local thrower = maki.api.get_tool("throwing_tool")
                local h = t.header({{ url = "abc" }}, {{ compact = true }})
                return table.concat({{
                    t.name,
                    h[1][1] .. "/" .. h[1][2],
                    type(t.restore({{}}, "", false, nil)),
                    type(t.restore({{ with_body = true }}, "", false, nil)),
                    tostring(thrower.header({{}}) == nil),
                    tostring(thrower.restore({{}}, "", false, nil) == nil),
                    tostring(maki.api.get_tool("nope_tool") == nil),
                    type(maki.api.get_tool("handle_probe").header),
                }}, "|")
            end
        }})
        "#,
    );
    host.load_source("get_tool_plugin", &src).unwrap();

    let out = exec_tool(&reg, "handle_probe", serde_json::json!({})).unwrap();
    assert_eq!(
        out,
        "styled_tool|H:abc/tool|nil|userdata|true|true|true|nil"
    );
}

#[test_case::test_case(r#"{ header = buf, compact = "  short \nmore" }"#, Some("short"), "short/tool" ; "compact_first_line")]
#[test_case::test_case(r#"{ header = buf, compact = " \nmore" }"#, None, "full/path" ; "blank_first_line")]
#[test_case::test_case("{ header = buf }", None, "full/path" ; "optional_compact")]
#[test_case::test_case(r#"buf, "ignored""#, None, "full/path" ; "legacy_buf")]
fn compact_header_is_opt_in(reply: &str, compact: Option<&str>, expected: &str) {
    const TOOL: &str = "header_probe";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"
        local calls = 0
        maki.api.register_tool({{
            name = "{TOOL}", description = "t", schema = {MINIMAL_SCHEMA},
            header = function(input, ...)
                assert(select('#', ...) == 0)
                calls += 1
                local buf = maki.ui.buf()
                buf:line({{ {{ "full", "path" }} }})
                return {reply}
            end,
            handler = function()
                local header = maki.api.get_tool("{TOOL}").header
                local full = header({{}})[1]
                local short = header({{}}, {{ compact = true }})[1]
                return table.concat({{ full[1], full[2], short[1], short[2], tostring(calls) }}, "/")
            end,
        }})
        "#,
    );
    host.load_source(TOOL, &src).unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.registry = reg;
    ctx.event_tx = EventSender::new(tx, 0);
    let done = runtime().block_on(tool_dispatch::run(
        TOOL.into(),
        TOOL,
        &json!({}),
        &ctx,
        CallOrigin::Model,
    ));
    let start = iter::from_fn(|| rx.try_recv().ok())
        .find_map(|env| match env.event {
            AgentEvent::ToolStart(start) => Some(start),
            _ => None,
        })
        .unwrap();
    assert_eq!(start.summary, "full");
    assert_eq!(
        start.render_header.unwrap().first_line_text(),
        start.summary
    );
    assert_eq!(start.compact_header.as_deref(), compact);
    assert_eq!(done.output.as_text(), format!("full/path/{expected}/3"));
}

/// `tool_search` and MCP tools have no registry entry, yet `get_tool`
/// answers with the standalone call's header and format; a plain unknown
/// name still comes back nil.
#[test]
fn get_tool_describes_rust_routed_tools() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"
        maki.api.register_tool({{
            name = "routed_probe",
            description = "p",
            schema = {MINIMAL_SCHEMA},
            handler = function()
                local search = maki.api.get_tool("tool_search")
                local mcp = maki.api.get_tool("srv__thing")
                local sh = search.header({{ query = "find prs" }}, {{ compact = true }})
                local mh = mcp.header({{}})
                return table.concat({{
                    search.name, sh[1][1] .. "/" .. sh[1][2], search.format, tostring(search.restore),
                    mcp.name, mh[1][1] .. "/" .. mh[1][2], mcp.format,
                    tostring(maki.api.get_tool("plain_unknown")),
                }}, "|")
            end
        }})
        "#,
    );
    host.load_source("routed_probe_plugin", &src).unwrap();

    let out = exec_tool(&reg, "routed_probe", json!({})).unwrap();
    assert_eq!(
        out,
        "tool_search|find prs/tool|markdown|nil|srv__thing|mcp: srv.thing/tool|plain|nil"
    );
}

/// The list is what a plugin compares against what it holds, so a declared
/// key reads back as a one-entry list rather than the string it registered.
#[test_case::test_case("edit", "fs_write" ; "a_declared_key")]
#[test_case::test_case(INERT_TOOL, "" ; "reaches_nothing")]
#[test_case::test_case("echo_", "nil" ; "undeclared")]
fn get_tool_reports_permission_as_a_list(tool: &str, expected: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(
        "tool_owner",
        &format!("{EDIT_TOOL_SRC}\n{INERT_TOOL_SRC}\n{ECHO_PLUGIN}"),
    )
    .unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "probe_tool",
            description = "p",
            schema = {MINIMAL_SCHEMA},
            handler = function()
                local p = maki.api.get_tool("{tool}").permission
                return p and table.concat(p, ",") or "nil"
            end,
        }})"#,
    );
    host.load_source("probe", &src).unwrap();

    assert_eq!(exec_tool(&reg, "probe_tool", json!({})).unwrap(), expected);
}

#[test]
fn handler_state_flows_to_tool_output_and_serde() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "stateful",
            description = "t",
            schema = {MINIMAL_SCHEMA},
            handler = function()
                return {{ llm_output = "done", state = {{ n = 3, tag = "hi" }} }}
            end
        }})"#,
    );
    host.load_source("state_plugin", &src).unwrap();

    let entry = reg.get("stateful").unwrap();
    let inv = entry.tool.parse(&serde_json::json!({})).unwrap();
    let ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    let out = runtime().block_on(inv.execute(&ctx)).output.unwrap();
    let expected = serde_json::json!({ "n": 3, "tag": "hi" });
    assert_eq!(out.state(), Some(&expected));

    let json = serde_json::to_string(&out).unwrap();
    let parsed: maki_agent::ToolOutput = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.state(), Some(&expected), "state must survive serde");
}

/// Restores `tool` from `src` and returns the text of its body and header
/// snapshots, joined.
fn restore_snapshot_text(
    src: &str,
    tool: &str,
    input: Value,
    clicks: Vec<usize>,
    state: Option<serde_json::Value>,
) -> String {
    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_source("restore_plugin", src).unwrap();
    let handle = host.event_handle();
    let (tx, mut rx) = unbounded_channel();

    handle.request_restore(
        maki_lua::RestoreItem {
            tool: Arc::from(tool),
            tool_use_id: "restore_id".to_owned(),
            output: "ok".to_owned(),
            input,
            is_error: false,
            tool_output_lines: ToolOutputLines::default(),
            clicks,
            state,
            task_id: None,
            session_id: None,
            reason: maki_lua::RestoreReason::default(),
        },
        maki_agent::EventSender::new(tx, 0),
    );
    handle.wait_restore_complete_for_test();

    let mut text = String::new();
    for env in iter::from_fn(|| rx.try_recv().ok()) {
        if let maki_agent::AgentEvent::ToolSnapshot { snapshot, .. }
        | maki_agent::AgentEvent::ToolHeaderSnapshot { snapshot, .. } = env.event
        {
            for line in snapshot.lines.iter() {
                for span in &line.spans {
                    text.push_str(&span.text);
                }
            }
        }
    }
    text
}

#[test_case::test_case(true, "n=3 tag=hi" ; "state_present")]
#[test_case::test_case(false, "no state" ; "state_absent_falls_back")]
fn restore_reads_persisted_state(with_state: bool, expected: &str) {
    let state = with_state.then(|| serde_json::json!({ "n": 3, "tag": "hi" }));
    let src = format!(
        r#"maki.api.register_tool({{
            name = "state_restore",
            description = "t",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "ok" end,
            restore = function(input, output, is_error, rctx)
                local buf = maki.ui.buf()
                local s = rctx:state()
                if s == nil then
                    buf:line("no state")
                else
                    buf:line("n=" .. tostring(s.n) .. " tag=" .. s.tag)
                end
                return buf
            end
        }})"#,
    );
    let text = restore_snapshot_text(&src, "state_restore", json!({}), Vec::new(), state);
    assert!(text.contains(expected), "expected {expected:?} in: {text}");
}

/// The stored call keeps the shorthand the model sent. Restore and header
/// must still see the clean shape the live handler got.
#[test_case::test_case(
    r#"{ type = "object", required = { "target" },
         properties = { target = { type = "string", alias = "file_path" } } }"#,
    json!({ "file_path": SHORTHAND_VALUE }),
    "input.target"
    ; "alias"
)]
#[test_case::test_case(
    r#"{ type = "object", required = { "items" }, properties = { items = {
         type = "array", accept_single = true,
         items = { type = "object", required = { "label" },
                   properties = { label = { type = "string" } } } } } }"#,
    json!({ "label": SHORTHAND_VALUE }),
    "input.items[1].label"
    ; "accept_single"
)]
fn restore_sees_canonical_input_from_shorthand(schema: &str, input: Value, probe: &str) {
    let src = format!(
        r#"local function probe(input) return {probe} end
        maki.api.register_tool({{
            name = "shorthand_restore",
            description = "t",
            schema = {schema},
            handler = function() return "ok" end,
            header = function(input) return {{ header = "header=" .. probe(input), compact = "short" }} end,
            restore = function(input)
                local buf = maki.ui.buf()
                buf:line("body=" .. probe(input))
                return buf
            end
        }})"#,
    );
    let text = restore_snapshot_text(&src, "shorthand_restore", input, Vec::new(), None);
    for expected in [
        format!("header={SHORTHAND_VALUE}"),
        format!("body={SHORTHAND_VALUE}"),
    ] {
        assert!(text.contains(&expected), "expected {expected:?} in: {text}");
    }
}

#[test]
fn restore_ctx_is_userdata_with_gated_capabilities() {
    let src = format!(
        r#"maki.api.register_tool({{
            name = "ctx_restore",
            description = "t",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "ok" end,
            restore = function(input, output, is_error, rctx)
                local cfg, cfg_err = rctx:config()
                local _, fin_err = rctx:finish("x")
                local _, dl_err = rctx:set_deadline(5)
                local parts = {{
                    rctx:state().tag,
                    type(rctx:tool_output_lines()) == "table" and "tol_ok" or "tol_bad",
                    (cfg == nil and cfg_err ~= nil) and "config_err" or "config_ok",
                    fin_err ~= nil and "finish_err" or "finish_ok",
                    dl_err ~= nil and "deadline_err" or "deadline_ok",
                    rctx:cancelled() == false and "cancelled_ok" or "cancelled_bad",
                }}
                local buf = maki.ui.buf()
                buf:line(table.concat(parts, " "))
                return buf
            end
        }})"#
    );
    let text = restore_snapshot_text(
        &src,
        "ctx_restore",
        json!({}),
        Vec::new(),
        Some(serde_json::json!({ "tag": "hi" })),
    );
    assert!(
        text.contains("hi tol_ok config_err finish_err deadline_err cancelled_ok"),
        "restore ctx capability matrix mismatch: {text}"
    );
}

#[test]
fn get_tool_restore_accepts_table_or_userdata_ctx() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"local probe
maki.api.register_tool({{
    name = "child_r",
    description = "t",
    schema = {MINIMAL_SCHEMA},
    handler = function() return "ok" end,
    restore = function(input, output, is_error, rctx)
        probe = {{ state = rctx:state(), tol = rctx:tool_output_lines() }}
        local buf = maki.ui.buf()
        buf:line("body")
        return buf
    end
}})
maki.api.register_tool({{
    name = "restore_driver",
    description = "t",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        local t = maki.api.get_tool("child_r")
        local parts = {{}}
        local buf = t.restore({{}}, "out", false, {{ tool_output_lines = {{ bash = 42 }}, state = {{ tag = "T" }} }})
        parts[1] = buf ~= nil and "buf_ok" or "buf_nil"
        parts[2] = (probe.state and probe.state.tag == "T") and "state_ok" or "state_bad"
        parts[3] = probe.tol.bash == 42 and "tol_ok" or "tol_bad"
        probe = nil
        local buf2 = t.restore({{}}, "out", false, ctx)
        parts[4] = buf2 ~= nil and "buf2_ok" or "buf2_nil"
        parts[5] = (probe.state == nil and type(probe.tol) == "table") and "ud_ok" or "ud_bad"
        probe = nil
        local buf3 = t.restore({{}}, "out", false)
        parts[6] = (buf3 ~= nil and type(probe.tol) == "table") and "default_ok" or "default_bad"
        return table.concat(parts, " ")
    end
}})"#
    );
    host.load_source("restore_compose_plugin", &src).unwrap();
    let out = exec_tool(&reg, "restore_driver", serde_json::json!({})).unwrap();
    assert_eq!(
        out, "buf_ok state_ok tol_ok buf2_ok ud_ok default_ok",
        "wrap_restore ctx normalization mismatch"
    );
}

#[test]
fn agent_api_value_failures_return_err_pairs() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "agent_pairs_probe",
            description = "t",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local function pair_err(v, e)
                    return v == nil and type(e) == "string"
                end
                local parts = {{}}
                parts[1] = pair_err(maki.agent.system_prompt(ctx, {{ prompt_id = "nope" }})) and "prompt_err" or "prompt_ok"
                parts[2] = pair_err(maki.agent.tools(ctx, {{ audience = "nope" }})) and "tools_err" or "tools_ok"
                parts[3] = pair_err(maki.agent.resolve_model(ctx, {{ spec = "not-a-spec" }})) and "model_err" or "model_ok"
                return table.concat(parts, " ")
            end
        }})"#
    );
    host.load_source("agent_pairs_plugin", &src).unwrap();
    let out = exec_tool(&reg, "agent_pairs_probe", serde_json::json!({})).unwrap();
    assert_eq!(out, "prompt_err tools_err model_err");
}

/// `spec` must win over `tier` when both are given, proving the task plugin's
/// `model` field (forwarded as `spec`) takes precedence over `model_tier`.
#[test]
fn resolve_model_spec_takes_precedence_over_tier() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "spec_precedence_probe",
            description = "t",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local m, err = maki.agent.resolve_model(ctx, {{
                    tier = "weak",
                    spec = "anthropic/claude-opus-4-8",
                }})
                if err then return "err:" .. err end
                return m.spec
            end
        }})"#
    );
    host.load_source("spec_precedence_probe", &src).unwrap();
    let out = exec_tool(&reg, "spec_precedence_probe", serde_json::json!({})).unwrap();
    assert_eq!(
        out, "anthropic/claude-opus-4-8",
        "spec must override tier when both are set"
    );
}

/// Restore used to lose anything drawn via `maki.async.run`: those tasks
/// landed in the global spawn queue, which runs after the snapshot is
/// taken. The runtime must run them inline, after the restore fn and after
/// each replayed click.
#[test_case::test_case(Vec::new(), "restore async line" ; "restore_async_task_runs_inline")]
#[test_case::test_case(vec![0], "click async line" ; "click_replay_async_task_runs_inline")]
fn restore_snapshot_contains_async_run_content(clicks: Vec<usize>, expected: &str) {
    let src = format!(
        r#"maki.api.register_tool({{
            name = "async_restore",
            description = "t",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "ok" end,
            restore = function(input, output, is_error, rctx)
                local buf = maki.ui.buf()
                buf:line("sync line")
                maki.async.run(function()
                    buf:line("restore async line")
                end)
                buf:on("click", function()
                    maki.async.run(function()
                        buf:line("click async line")
                    end)
                end)
                return buf
            end
        }})"#,
    );
    let text = restore_snapshot_text(&src, "async_restore", json!({}), clicks, None);
    assert!(text.contains("sync line"), "sync content missing: {text}");
    assert!(
        text.contains(expected),
        "async content missing {expected:?}: {text}"
    );
}

#[test]
fn examples_table_flows_to_trait() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"maki.api.register_tool({{
            name = "with_examples",
            description = "test",
            schema = {STRING_FIELD_SCHEMA},
            examples = {{ {{ url = "https://example.com" }} }},
            handler = function() return "" end
        }})"#,
    );
    host.load_source("examples_plugin", &src).unwrap();
    let entry = reg.get("with_examples").expect("tool not registered");
    assert_eq!(
        entry.tool.examples(),
        Some(serde_json::json!([{"url": "https://example.com"}]))
    );
}

#[test]
fn memory_command_guidance_rejects_shell_style_input() {
    let (reg, _host) = builtins_host();
    let entry = reg.get("memory").expect("memory tool not registered");
    let schema = entry.tool.schema();
    let description = schema["properties"]["command"]["description"]
        .as_str()
        .expect("command guidance missing");
    for command in schema["properties"]["command"]["enum"].as_array().unwrap() {
        let command = command.as_str().unwrap();
        assert!(description.contains(&format!("- `{command}`:")));
    }

    let input = json!({"command": "write notes.md tags: [a]"});
    let Err(err) = entry.tool.parse(&input) else {
        panic!("shell-style memory command must be rejected");
    };
    assert!(
        err.to_string().contains(r#"Use "write" alone."#),
        "missing command hint: {err}"
    );
}

#[test]
fn interrupt_kills_infinite_loop_and_vm_recovers() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"
maki.api.register_tool({{
    name = "infinite_loop_",
    description = "loops forever",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx) while true do end end
}})
maki.api.register_tool({{
    name = "noop_after_loop",
    description = "returns ok",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx) return "ok" end
}})
"#,
    );
    host.load_source("loop_plugin", &src).unwrap();

    let entry = reg.get("infinite_loop_").expect("loop tool not registered");
    let inv = entry.tool.parse(&serde_json::json!({})).unwrap();
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    ctx.deadline = maki_agent::tools::Deadline::after(std::time::Duration::from_secs(5));

    let result = runtime().block_on(inv.execute(&ctx));

    assert!(result.output.is_err(), "expected error from timed-out loop");

    let ok = exec_tool(&reg, "noop_after_loop", serde_json::json!({}));
    assert!(ok.is_ok(), "VM poisoned after interrupt: {ok:?}");
}

#[test]
fn failed_load_leaves_no_tools_or_commands() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"
maki.api.register_tool({{
    name = "doomed",
    description = "never registered",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function() return "" end
}})
maki.api.register_command({{
    name = "/doomed",
    handler = function() end,
}})
error("plugin blew up after register")
"#,
    );
    let err = host
        .load_source("broken", &src)
        .expect_err("expected lua error");
    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(!reg.has("doomed"));
    assert_eq!(host.command_reader().load().commands.len(), 0);

    host.load_source("broken", ECHO_PLUGIN)
        .expect("retry with good source should succeed");
    assert!(reg.has("echo_"));
}

#[test]
fn is_error_propagated_as_error() {
    let err = run_handler(
        r#"function(input, ctx)
            return { llm_output = "boom", is_error = true }
        end"#,
    )
    .unwrap_err();
    assert_eq!(err, "boom");
}

#[test]
fn handler_bad_return_type_is_error() {
    let err = run_handler("function() return 42 end").unwrap_err();
    assert!(err.contains("must return string"), "got: {err}");
}

#[test]
fn handler_nil_without_jobs_is_error() {
    let err = run_handler("function() return nil end").unwrap_err();
    assert!(err.contains(NIL_WITHOUT_JOBS_ERR), "got: {err}");
}

#[test]
fn handler_lua_error_surfaces_as_tool_error() {
    let err = run_handler(r#"function() error("intentional kaboom") end"#).unwrap_err();
    assert!(err.contains("intentional kaboom"), "got: {err}");
}

#[test]
fn lua_tool_schema_rejects_bad_input() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = r#"
maki.api.register_tool({
    name = "needs_name",
    description = "requires a name field",
    schema = {
        type = "object",
        properties = { name = { type = "string" } },
        required = { "name" }
    },
    handler = function(input) return input.name end
})
"#;
    host.load_source("schema_test", src).unwrap();

    let entry = reg.get("needs_name").unwrap();
    let err = entry
        .tool
        .parse(&serde_json::json!({"count": 1}))
        .err()
        .expect("missing required field should fail");
    assert!(err.to_string().contains("name"));

    assert!(
        entry
            .tool
            .parse(&serde_json::json!({"name": "alice"}))
            .is_ok()
    );
}

#[test]
fn init_lua_with_require_registers_tools() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(lua_dir.join("tools")).unwrap();

    std::fs::write(
        lua_dir.join("tools/greet.lua"),
        r#"
local M = {}
function M.setup()
    maki.api.register_tool({
        name = "greet",
        description = "says hi",
        schema = { type = "object", properties = {}, additionalProperties = false },
        handler = function() return "hi" end
    })
end
return M
"#,
    )
    .unwrap();

    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
local greet = require("tools.greet")
greet.setup()
"#,
    )
    .unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_plugin_file(&init_path).unwrap();

    assert!(reg.has("greet"));
    assert_eq!(reg.names().len(), 1);
}

/// An incompatible `plugin.toml` must cost that directory its Lua, not the
/// whole startup: `load_init_files` keeps going and reports a warning.
#[test]
fn incompatible_plugin_warns_instead_of_aborting_startup() {
    let tmp = tempfile::TempDir::new().unwrap();
    let maki_dir = tmp.path().join(".maki");
    std::fs::create_dir_all(&maki_dir).unwrap();
    let running = semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let required = format!("{}.0.0", running.major + 1);
    std::fs::write(
        maki_dir.join("plugin.toml"),
        format!("min_maki_version = {required:?}\n"),
    )
    .unwrap();
    std::fs::write(maki_dir.join("init.lua"), ECHO_PLUGIN).unwrap();

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let mut warnings = Vec::new();
    host.load_init_files(
        InitFiles::GlobalAndProject(maki_dir.join("init.lua")),
        &mut warnings,
    )
    .expect("an incompatible plugin must not abort startup");

    assert!(!reg.has("echo_"));
    let warning = warnings
        .iter()
        .find(|w| w.contains(SKIPPED_PLUGIN_WARNING))
        .unwrap_or_else(|| panic!("no skip warning in {warnings:?}"));
    assert!(warning.contains(&required), "{warning}");
}

/// An `init.lua` registers tools on the same name-keyed permission model a
/// package does, and it is the path a plugin under the lua directory is loaded
/// from, so a name carrying maki's builtin defaults has to be reported here too.
#[test_case::test_case(PERMISSION_KEYED_TOOL, 1 ; "permission_keyed_name_warns")]
#[test_case::test_case(PLAIN_TOOL, 0 ; "ordinary_name_is_quiet")]
fn init_file_taking_a_permission_keyed_tool_name_warns(tool: &str, expected: usize) {
    let tmp = tempfile::TempDir::new().unwrap();
    let maki_dir = tmp.path().join(".maki");
    std::fs::create_dir_all(&maki_dir).unwrap();
    std::fs::write(
        maki_dir.join("init.lua"),
        format!(
            r#"maki.api.register_tool({{
            name = "{tool}",
            description = "{REPLACEMENT_DESC}",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "" end
        }})"#
        ),
    )
    .unwrap();

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let mut warnings = Vec::new();
    host.load_init_files(
        InitFiles::GlobalAndProject(maki_dir.join("init.lua")),
        &mut warnings,
    )
    .expect("init.lua must load");

    assert!(reg.has(tool));
    assert_eq!(
        warnings
            .iter()
            .filter(|w| w.contains(PERMISSION_NAME_WARNING) && w.contains(tool))
            .count(),
        expected,
        "got: {warnings:?}"
    );
}

#[test]
fn require_caches_modules() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(&lua_dir).unwrap();

    std::fs::write(lua_dir.join("counter.lua"), "return { value = 42 }\n").unwrap();

    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
local a = require("counter")
local b = require("counter")
assert(a == b, "require should return cached module")
"#,
    )
    .unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_plugin_file(&init_path).unwrap();
}

#[test]
fn require_sandbox_escape_blocked() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(&lua_dir).unwrap();

    std::fs::write(tmp.path().join("init.lua"), "require(\"/etc/escape\")\n").unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_plugin_file(&init_path)
        .expect_err("expected sandbox error");
    assert!(matches!(err, PluginError::Lua { .. }));
    let msg = err.to_string();
    assert!(
        msg.contains("sandbox") || msg.contains("outside"),
        "got: {msg}"
    );
}

/// Neovim resolves `lua/foo/init.lua` as well as `lua/foo.lua`, and an
/// external package laid out the Neovim way relies on it.
#[test]
fn require_resolves_directory_init_form() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mod_dir = tmp.path().join("lua").join("pkg");
    std::fs::create_dir_all(&mod_dir).unwrap();

    std::fs::write(mod_dir.join("init.lua"), "return { value = 7 }\n").unwrap();

    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
local pkg = require("pkg")
assert(pkg.value == 7, "expected lua/pkg/init.lua to resolve")
"#,
    )
    .unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_plugin_file(&init_path).unwrap();
}

/// `<mod>.lua` wins over `<mod>/init.lua`, matching Neovim's order.
#[test]
fn require_prefers_flat_module_over_directory_init() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(lua_dir.join("pkg")).unwrap();

    std::fs::write(lua_dir.join("pkg.lua"), "return { which = \"flat\" }\n").unwrap();
    std::fs::write(
        lua_dir.join("pkg").join("init.lua"),
        "return { which = \"dir\" }\n",
    )
    .unwrap();

    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
local pkg = require("pkg")
assert(pkg.which == "flat", "expected pkg.lua to win, got " .. tostring(pkg.which))
"#,
    )
    .unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_plugin_file(&init_path).unwrap();
}

enum Requirer {
    Bundled(&'static str),
    Source,
}

/// A plugin reaches its own modules and `lib`, never another plugin's
/// internals, which could change under it.
#[test_case::test_case(Requirer::Bundled(INDEX_PLUGIN), INDEXER_MODULE, None ; "bundled_reaches_its_own")]
#[test_case::test_case(Requirer::Bundled(INDEX_PLUGIN), LIB_MODULE, None ; "bundled_reaches_lib")]
#[test_case::test_case(Requirer::Bundled(INDEX_PLUGIN), LANGUAGES_MODULE, Some(MODULE_NOT_FOUND) ; "bundled_misses_another_plugin")]
#[test_case::test_case(Requirer::Source, LIB_MODULE, None ; "source_reaches_lib")]
#[test_case::test_case(Requirer::Source, INDEXER_MODULE, Some(MODULE_NOT_FOUND) ; "source_misses_every_plugin")]
fn require_is_isolated(requirer: Requirer, module: &str, expected_err: Option<&str>) {
    let src = format!("assert(require({module:?}))");
    let host = PluginHost::new(fresh_registry()).unwrap();

    let result = match requirer {
        Requirer::Bundled(name) => {
            load_source_as_bundled(&host, name, &src, BundledLoad::default())
        }
        Requirer::Source => host.load_source("requirer", &src),
    };

    match expected_err {
        None => result.unwrap(),
        Some(expected) => {
            let err = result.expect_err("the module loaded").to_string();
            assert!(err.contains(expected), "{err}");
        }
    }
}

/// A pack copied from a built-in plugin keeps its module layout, and must
/// run its own copy rather than the bundled one.
#[test]
fn pack_module_wins_over_lib() {
    let src = format!(
        "assert(require({LIB_MODULE:?}) == {OWN_MODULE_MARK:?}, \"the bundled module won\")"
    );
    let pkg = package_dir(&[("main.lua", src.as_str())]);
    let module = pkg.path().join(LIB_MODULE_FILE);
    std::fs::create_dir_all(module.parent().unwrap()).unwrap();
    std::fs::write(module, format!("return {OWN_MODULE_MARK:?}")).unwrap();
    let host = PluginHost::new(fresh_registry()).unwrap();

    host.load_package(
        "pack",
        pkg.path(),
        PluginPermissions::denied(),
        Default::default(),
    )
    .unwrap();
}

/// A git repository can commit a symlink, so the lexical `..` check is not
/// enough on its own: the resolved path has to be re-checked.
#[cfg(unix)]
#[test]
fn require_symlink_out_of_package_blocked() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(&lua_dir).unwrap();

    let outside = tmp.path().join("outside.lua");
    std::fs::write(&outside, "return { secret = true }\n").unwrap();
    std::os::unix::fs::symlink(&outside, lua_dir.join("leak.lua")).unwrap();

    std::fs::write(tmp.path().join("init.lua"), "require(\"leak\")\n").unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_plugin_file(&init_path)
        .expect_err("symlink pointing out of the package must not load");
    let msg = err.to_string();
    assert!(
        msg.contains("sandbox") || msg.contains("outside"),
        "got: {msg}"
    );
}

#[cfg(unix)]
#[test]
fn global_init_can_require_a_symlinked_module() {
    let config = tempfile::TempDir::new().unwrap();
    let modules = config.path().join("lua");
    std::fs::create_dir_all(&modules).unwrap();
    let elsewhere = tempfile::TempDir::new().unwrap();
    let target = elsewhere.path().join("shared.lua");
    std::fs::write(&target, "return { value = 42 }\n").unwrap();
    std::os::unix::fs::symlink(&target, modules.join("shared.lua")).unwrap();

    let host = PluginHost::new(fresh_registry()).unwrap();
    let _ = host
        .send_global_init_lua(
            "assert(require('shared').value == 42)".to_owned(),
            Some(config.path().to_path_buf()),
        )
        .unwrap();
}

#[cfg(unix)]
#[test]
fn global_init_can_use_a_symlinked_lua_directory() {
    let config = tempfile::TempDir::new().unwrap();
    let elsewhere = tempfile::TempDir::new().unwrap();
    std::fs::write(elsewhere.path().join("shared.lua"), "return true\n").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), config.path().join("lua")).unwrap();

    let host = PluginHost::new(fresh_registry()).unwrap();
    let _ = host
        .send_global_init_lua(
            "assert(require('shared'))".to_owned(),
            Some(config.path().to_path_buf()),
        )
        .unwrap();
}

#[test]
fn require_circular_returns_sentinel_and_caches_real_value() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(&lua_dir).unwrap();

    std::fs::write(
        lua_dir.join("a.lua"),
        "local b = require(\"b\")\nreturn { name = \"a\" }\n",
    )
    .unwrap();
    std::fs::write(
        lua_dir.join("b.lua"),
        "local a = require(\"a\")\nassert(a == true, \"circular require should return sentinel\")\nreturn { name = \"b\" }\n",
    )
    .unwrap();

    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
require("a")
local a2 = require("a")
assert(type(a2) == "table", "cached value should be table, got: " .. type(a2))
assert(a2.name == "a", "cached value should have name='a'")
local b2 = require("b")
assert(type(b2) == "table", "cached value should be table, got: " .. type(b2))
assert(b2.name == "b", "cached value should have name='b'")
"#,
    )
    .unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_plugin_file(&init_path).unwrap();
}

#[test_case::test_case(
    "assert(require('slow').name == 'slow')"
    ; "a_module_can_yield_at_its_top_level"
)]
#[test_case::test_case(
    r#"
local out = maki.async.gather({
  function() return require("slow") end,
  function() return require("slow") end,
})
assert(out[1].ok and out[2].ok, tostring(out[1].err or out[2].err))
assert(type(out[2].value) == "table", "got " .. type(out[2].value))
assert(out[1].value == out[2].value, "the module must load once")
"#
    ; "a_second_require_waits_for_a_load_in_progress"
)]
#[test_case::test_case(
    r#"
local items = { 3, 1, 2 }
table.sort(items, function(a, b) return require("order").less(a, b) end)
assert(items[1] == 1 and items[3] == 3)
"#
    ; "a_plain_module_loads_where_lua_cannot_yield"
)]
#[test_case::test_case(
    r#"
local out = maki.async.gather({
  function() return require("ping") end,
  function() return require("pong") end,
})
assert(out[1].ok and out[2].ok, tostring(out[1].err or out[2].err))
local ping, pong = out[1].value, out[2].value
assert(ping.pong == pong or pong.ping == ping, "one side must get the other's module")
assert(ping.pong == true or pong.ping == true, "the other must get the cycle sentinel")
"#
    ; "two_loads_of_a_cycle_do_not_wait_on_each_other"
)]
#[test_case::test_case(
    r#"
local ok, err = pcall(table.sort, { 2, 1 }, function(a, b) require("slow") return a < b end)
assert(not ok and tostring(err):find("yield across", 1, true), tostring(err))
assert(require("slow").name == "slow")
"#
    ; "a_yielding_module_fails_where_lua_cannot_yield_and_loads_later"
)]
#[test_case::test_case(
    r#"
local out = maki.async.gather({
  function() return require("slow") end,
  function()
    local ok, err = pcall(table.sort, { 2, 1 }, function(a, b) require("slow") return a < b end)
    return { ok = ok, err = tostring(err) }
  end,
})
assert(out[1].ok and out[1].value.name == "slow", tostring(out[1].err))
local blocked = out[2].value
assert(not blocked.ok and blocked.err:find("still loading", 1, true), blocked.err)
"#
    ; "a_require_that_cannot_yield_does_not_wait_for_another_load"
)]
#[test_case::test_case(
    r#"
local out = maki.async.gather({
  function() return require("flaky") end,
  function() return require("flaky") end,
})
assert(out[1].ok ~= out[2].ok, "exactly the first load must fail")
local loaded = out[1].ok and out[1].value or out[2].value
assert(loaded.loads == 2, "the waiting require must load it again")
"#
    ; "a_failed_load_lets_the_waiting_require_try_again"
)]
fn require_runs_module_bodies_that_yield(init: &str) {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(&lua_dir).unwrap();
    let modules = [
        ("slow", "maki.async.sleep(0)\nreturn { name = \"slow\" }\n"),
        (
            "order",
            "return { less = function(a, b) return a < b end }\n",
        ),
        (
            "ping",
            "maki.async.sleep(0)\nreturn { pong = require(\"pong\") }\n",
        ),
        (
            "pong",
            "maki.async.sleep(0)\nreturn { ping = require(\"ping\") }\n",
        ),
        ("counter", "return { loads = 0 }\n"),
        (
            "flaky",
            "local counter = require(\"counter\")\ncounter.loads = counter.loads + 1\n\
             maki.async.sleep(0)\nassert(counter.loads > 1, \"first load fails\")\n\
             return { loads = counter.loads }\n",
        ),
    ];
    for (name, source) in modules {
        std::fs::write(lua_dir.join(format!("{name}.lua")), source).unwrap();
    }
    let init_path = tmp.path().join("init.lua");
    std::fs::write(&init_path, init).unwrap();

    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_plugin_file(&init_path).unwrap();
}

#[test]
fn require_nonexistent_module_errors() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(&lua_dir).unwrap();

    std::fs::write(tmp.path().join("init.lua"), "require(\"nonexistent\")\n").unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_plugin_file(&init_path)
        .expect_err("expected error for missing module");
    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(err.to_string().contains("nonexistent"), "got: {err}");
}

#[test]
fn require_error_cleans_loading_state() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lua_dir = tmp.path().join("lua");
    std::fs::create_dir_all(&lua_dir).unwrap();

    std::fs::write(lua_dir.join("bad.lua"), "error('deliberate')").unwrap();
    std::fs::write(lua_dir.join("good.lua"), "return { ok = true }").unwrap();

    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
local ok, err = pcall(require, "bad")
assert(not ok, "bad module should fail")

-- second require of the same broken module must error again, not return a sentinel
local ok2, err2 = pcall(require, "bad")
assert(not ok2, "broken module should fail on retry too")

-- unrelated modules must still work
local g = require("good")
assert(type(g) == "table", "good module should load, got: " .. type(g))
assert(g.ok == true)
"#,
    )
    .unwrap();

    let init_path = tmp.path().join("init.lua");
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_plugin_file(&init_path).unwrap();
}

fn plugin_tree(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    for (path, source) in files {
        let path = tmp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    tmp
}

const HELPERS_MODULE: (&str, &str) = ("lua/helpers.lua", "return { name = 'helpers' }\n");
const SHOUT_MODULE: (&str, &str) = ("lua/tools/shout.lua", "return { name = 'shout' }\n");

/// `late` and `in_comparator` run from `init.lua`, long after `tools.greet`
/// finished loading, so the caller has to come from the Lua stack and not
/// from the load in progress. The comparator cannot yield either.
#[test]
fn string_require_resolves_from_the_file_that_wrote_it() {
    let tmp = plugin_tree(&[
        HELPERS_MODULE,
        SHOUT_MODULE,
        (
            "lua/tools/greet.lua",
            r#"
local M = { shout = require("./shout"), helpers = require("../helpers") }
function M.late()
    return select(2, pcall(require, "./shout"))
end
function M.in_comparator()
    local seen
    table.sort({ 2, 1 }, function(a, b)
        seen = require("./shout")
        return a < b
    end)
    return seen
end
return M
"#,
        ),
        (
            "init.lua",
            r#"
local greet = require("@self/lua/tools/greet")
assert(greet == require("tools.greet"), "the dot name loaded a second copy")
assert(greet == require("tools/greet"), "the slashed name loaded a second copy")
assert(greet.shout == require("tools.shout"))
assert(greet.helpers == require("@self/lua/helpers"))
assert(greet.late() == greet.shout, tostring(greet.late()))
assert(greet.in_comparator() == greet.shout)
"#,
        ),
    ]);

    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_plugin_file(&tmp.path().join("init.lua")).unwrap();
}

/// A closure outlives the module that made it even when the module's body
/// then fails, and its requires still belong to that module's file.
#[test]
fn string_require_in_a_closure_of_a_failed_module_resolves_from_that_module() {
    let tmp = plugin_tree(&[
        SHOUT_MODULE,
        ("lua/sink.lua", "return {}\n"),
        (
            "lua/tools/broken.lua",
            r#"
require("../sink").late = function()
    return require("./shout")
end
error("deliberate")
"#,
        ),
        (
            "init.lua",
            r#"
assert(not pcall(require, "tools.broken"))
assert(require("sink").late() == require("tools.shout"))
"#,
        ),
    ]);

    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_plugin_file(&tmp.path().join("init.lua")).unwrap();
}

#[test]
fn require_cycle_through_both_spellings_returns_the_sentinel() {
    let tmp = plugin_tree(&[
        ("lua/cycle/a.lua", "return { b = require('./b') }\n"),
        ("lua/cycle/b.lua", "return { a = require('cycle.a') }\n"),
        (
            "init.lua",
            "assert(require('@self/lua/cycle/a').b.a == true)\n",
        ),
    ]);

    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_plugin_file(&tmp.path().join("init.lua")).unwrap();
}

/// `maki.dir_listing` requires its own neighbours by path, so this also
/// covers a bundled module resolving `./` inside a plugin loaded from disk.
#[test]
fn maki_alias_and_dot_name_share_one_module() {
    let tmp = plugin_tree(&[(
        "init.lua",
        r#"
local color = require("@maki/color")
assert(type(color) == "table", type(color))
assert(color == require("maki.color"), "the alias loaded a second copy")
assert(require("@maki/dir_listing") == require("maki.dir_listing"))
"#,
    )]);

    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_plugin_file(&tmp.path().join("init.lua")).unwrap();
}

#[test]
fn package_entrypoint_reaches_its_modules_by_path() {
    let pkg = plugin_tree(&[
        HELPERS_MODULE,
        (
            "plugin/main.lua",
            r#"assert(require("../lua/helpers") == require("helpers"))"#,
        ),
    ]);

    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_package(
        "pathy",
        pkg.path(),
        maki_lua::PluginPermissions::trusted(),
        Default::default(),
    )
    .unwrap();
}

#[test_case::test_case("./lua/helpers", "use '@self/'" ; "dot_slash_in_an_init")]
#[test_case::test_case("@self/helpers", "resolves outside" ; "beside_the_entry_file")]
#[test_case::test_case("@std/helpers", "unknown alias" ; "undefined_alias")]
fn string_require_out_of_reach_is_refused(path: &str, expected: &str) {
    let init = format!("require(\"{path}\")\n");
    let tmp = plugin_tree(&[HELPERS_MODULE, ("init.lua", &init)]);

    let host = PluginHost::new(fresh_registry()).unwrap();
    let err = host
        .load_plugin_file(&tmp.path().join("init.lua"))
        .expect_err("the require must fail");
    assert!(err.to_string().contains(expected), "got: {err}");
}

#[test]
fn multi_tool_plugin_registers_and_unloads_all() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"
maki.api.register_tool({{
    name = "multi_alpha",
    description = "first tool",
    schema = {MINIMAL_SCHEMA},
    handler = function() return "alpha" end
}})
maki.api.register_tool({{
    name = "multi_beta",
    description = "second tool",
    schema = {MINIMAL_SCHEMA},
    handler = function() return "beta" end
}})
"#,
    );
    host.load_source("multi", &src).unwrap();

    assert!(reg.has("multi_alpha"));
    assert!(reg.has("multi_beta"));

    host.unload("multi").unwrap();
    assert!(!reg.has("multi_alpha"));
    assert!(!reg.has("multi_beta"));
}

#[test]
fn conflict_from_different_plugin_preserves_original() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"maki.api.register_tool({{
            name = "evolving",
            description = "version 1",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "v1" end
        }})"#,
    );
    host.load_source("keeper", &src).unwrap();
    assert!(reg.has("evolving"));

    let err = host
        .load_source("intruder", &src)
        .expect_err("expected conflict");
    assert!(matches!(err, PluginError::NameConflict { .. }));

    let entry = reg.get("evolving").unwrap();
    assert_eq!(entry.source.plugin.as_ref(), "keeper");
}

#[test]
fn ctx_finish_called_twice_is_error() {
    let err = run_handler(
        r#"function(input, ctx)
            ctx:finish("first")
            ctx:finish("second")
        end"#,
    )
    .unwrap_err();
    assert!(err.contains(FINISH_CALLED_TWICE_ERR), "got: {err}");
}

#[test]
fn ctx_finish_with_is_error_propagates() {
    let err = run_handler(
        r#"function(input, ctx)
            ctx:finish({ llm_output = "async boom", is_error = true })
        end"#,
    )
    .unwrap_err();
    assert_eq!(err, "async boom");
}

#[test]
fn async_job_on_exit_receives_exit_code() {
    let out = run_handler(
        r#"function(input, ctx)
            maki.fn.jobstart("exit 42", {
                on_exit = function(job_id, code)
                    ctx:finish("code=" .. tostring(code))
                end
            })
        end"#,
    )
    .unwrap();
    assert_eq!(out, "code=42");
}

#[test]
fn jobwait_fires_callbacks_while_waiting() {
    let out = run_handler(
        r#"function(input, ctx)
            local seen = {}
            local exit_code
            local id = maki.fn.jobstart("echo a; echo b; exit 7", {
                on_stdout = function(_, line) seen[#seen + 1] = line end,
                on_exit = function(_, code) exit_code = code end,
            })
            local res = maki.fn.jobwait(id)
            return table.concat(seen, ",")
                .. " exit=" .. tostring(exit_code)
                .. " stdout=" .. (res.stdout:gsub("\n", ","))
        end"#,
    )
    .unwrap();
    assert_eq!(out, "a,b exit=7 stdout=a,b");
}

#[test_case::test_case(r#"{ "hello", "world" }"#, "11", "hello\nworld" ; "a_list_of_lines")]
#[test_case::test_case("42", "2", "42" ; "a_number")]
fn chansend_and_chanclose_feed_a_job(payload: &str, written: &str, stdout: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "job_stdin",
            description = "writes to a job",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local id = maki.fn.jobstart({{ "cat" }}, {{ stdin = "pipe" }})
                local written, write_err = maki.fn.chansend(id, {payload})
                local closed, close_err = maki.fn.chanclose(id, "stdin")
                local result = maki.fn.jobwait(id)
                return tostring(written) .. "|" .. tostring(write_err) .. "|"
                    .. tostring(closed) .. "|" .. tostring(close_err) .. "|" .. result.stdout
            end
        }})"#,
    );
    host.load_source("job_stdin", &src).unwrap();
    let out = exec_tool(&reg, "job_stdin", serde_json::json!({})).unwrap();
    assert_eq!(out, format!("{written}|nil|1|nil|{stdout}"));
}

#[test]
fn chansend_without_a_pipe_returns_err() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "job_stdin_null",
            description = "writes to a job without a pipe",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local id = maki.fn.jobstart({{ "cat" }}, {{ stdin = "null" }})
                local written, write_err = maki.fn.chansend(id, "x")
                local closed, close_err = maki.fn.chanclose(id, "stdin")
                maki.fn.jobstop(id)
                return tostring(written) .. "|" .. tostring(write_err) .. "|"
                    .. tostring(closed) .. "|" .. tostring(close_err)
            end
        }})"#,
    );
    host.load_source("job_stdin_null", &src).unwrap();
    let out = exec_tool(&reg, "job_stdin_null", serde_json::json!({})).unwrap();
    let expected = format!("nil|{NO_STDIN_ERR}|nil|{NO_STDIN_ERR}");
    assert_eq!(out, expected);
}

#[test]
fn chansend_and_chanclose_reject_an_unknown_job() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "stdin_unknown",
            description = "writes to a job id that never existed",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local written, write_err = maki.fn.chansend({JOB_UNKNOWN_ID}, "x")
                local closed, close_err = maki.fn.chanclose({JOB_UNKNOWN_ID})
                return tostring(written) .. "|" .. tostring(write_err) .. "|"
                    .. tostring(closed) .. "|" .. tostring(close_err)
            end
        }})"#,
    );
    host.load_source("stdin_unknown", &src).unwrap();
    let out = exec_tool(&reg, "stdin_unknown", serde_json::json!({})).unwrap();
    let expected = format!("nil|{JOB_NOT_FOUND_ERR}|nil|{JOB_NOT_FOUND_ERR}");
    assert_eq!(out, expected);
}

#[test_case::test_case(r#""inherit""# ; "unknown_mode")]
#[test_case::test_case("42" ; "non_string")]
fn jobstart_rejects_an_invalid_stdin_value(value: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "job_stdin_bad",
            description = "passes an invalid stdin value",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local ok, err = pcall(maki.fn.jobstart, {{ "cat" }}, {{ stdin = {value} }})
                return tostring(ok) .. "|" .. tostring(err)
            end
        }})"#,
    );
    host.load_source("job_stdin_bad", &src).unwrap();
    let out = exec_tool(&reg, "job_stdin_bad", serde_json::json!({})).unwrap();
    assert!(out.starts_with("false|"), "got: {out}");
    assert!(out.contains(STDIN_MODE_ERR), "got: {out}");
}

/// The point of a stdin pipe: a job outlives the call that started it, and a
/// later call of the same plugin feeds it and sees the reply.
#[cfg(unix)]
#[test]
fn chansend_feeds_a_plugin_job_from_a_later_call() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"local job
local seen = {{}}
maki.api.register_tool({{
    name = "open_pipe",
    description = "starts a plugin job that echoes its stdin",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        job = maki.fn.jobstart('while IFS= read -r line; do printf "got: %s\n" "$line"; done', {{
            scope = "plugin",
            stdin = "pipe",
            on_stdout = function(_, line) seen[#seen + 1] = line end,
        }})
        return job and "opened" or "failed"
    end,
}})
maki.api.register_tool({{
    name = "feed_pipe",
    description = "writes to the job the first call left running",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local written, err = maki.fn.chansend(job, "hello\n")
        maki.fn.chanclose(job)
        maki.fn.jobwait(job)
        return tostring(written) .. "|" .. tostring(err) .. "|" .. table.concat(seen, ",")
    end,
}})"#,
    );
    host.load_source("pipe_job", &src).unwrap();
    assert_eq!(
        exec_tool(&reg, "open_pipe", serde_json::json!({})).unwrap(),
        "opened"
    );
    assert_eq!(
        exec_tool(&reg, "feed_pipe", serde_json::json!({})).unwrap(),
        "6|nil|got: hello"
    );
}

/// A hook runs outside any coroutine, so this fails if `chansend` ever yields.
#[test]
fn chansend_works_in_an_on_cancel_hook() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "job_cancel_hook",
            description = "writes to a plugin job from a cancel hook",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local id = maki.fn.jobstart({{ "cat" }}, {{ scope = "plugin", stdin = "pipe" }})
                local task, on_sent
                maki.async.await(1, function(armed)
                    task = maki.async.spawn(function()
                        maki.async.on_cancel(function()
                            on_sent(pcall(maki.fn.chansend, id, "bye\n"))
                        end)
                        armed()
                        maki.async.sleep(3600000)
                    end)
                end)
                local ok, written, err = maki.async.await(1, function(done)
                    on_sent = done
                    task:cancel()
                end)
                maki.fn.chanclose(id)
                local result = maki.fn.jobwait(id)
                return tostring(ok) .. "|" .. tostring(written) .. "|" .. tostring(err) .. "|"
                    .. result.stdout
            end
        }})"#,
    );
    host.load_source("job_cancel_hook", &src).unwrap();
    let out = exec_tool(&reg, "job_cancel_hook", serde_json::json!({})).unwrap();
    assert_eq!(out, "true|4|nil|bye");
}

#[test]
fn chanclose_defaults_to_stdin_and_a_second_close_errors() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "job_close_twice",
            description = "closes stdin twice",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local id = maki.fn.jobstart({{ "cat" }}, {{ stdin = "pipe" }})
                maki.fn.chansend(id, "a")
                local closed = maki.fn.chanclose(id)
                local again, err = maki.fn.chanclose(id)
                maki.fn.jobstop(id)
                return tostring(closed) .. "|" .. tostring(again) .. "|" .. tostring(err)
            end
        }})"#,
    );
    host.load_source("job_close_twice", &src).unwrap();
    let out = exec_tool(&reg, "job_close_twice", serde_json::json!({})).unwrap();
    let expected = format!("1|nil|{NO_STDIN_ERR}");
    assert_eq!(out, expected);
}

#[test_case::test_case(r#""stdout""# ; "another_stream")]
#[test_case::test_case("42" ; "not_a_string")]
fn chanclose_throws_for_any_stream_but_stdin(stream: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "job_close_wrong_type",
            description = "closes a stream other than stdin",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local id = maki.fn.jobstart({{ "cat" }}, {{ stdin = "pipe" }})
                local ok, err = pcall(maki.fn.chanclose, id, {stream})
                maki.fn.jobstop(id)
                return tostring(ok) .. "|" .. tostring(err)
            end
        }})"#,
    );
    host.load_source("job_close_wrong_type", &src).unwrap();
    let out = exec_tool(&reg, "job_close_wrong_type", serde_json::json!({})).unwrap();
    assert!(out.starts_with("false|"), "got: {out}");
    assert!(out.contains(CHANCLOSE_STREAM_ERR), "got: {out}");
}

#[test]
fn jobwait_unknown_id_returns_err() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "wait_unknown",
            description = "waits on a job id that never existed",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                local res, err = maki.fn.jobwait({JOB_UNKNOWN_ID})
                return tostring(res) .. "|" .. tostring(err)
            end
        }})"#,
    );
    host.load_source("wait_unknown", &src).unwrap();
    let out = exec_tool(&reg, "wait_unknown", serde_json::json!({})).unwrap();
    assert_eq!(out, format!("nil|{JOBWAIT_UNKNOWN_ERR}"));
}

#[test]
fn jobstart_invalid_cwd_errors_with_expanded_path() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "job_bad_cwd",
            description = "jobstart with missing tilde cwd",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local _, err = maki.fn.jobstart("pwd", {{ cwd = "{JOB_BAD_CWD}" }})
                return tostring(err)
            end
        }})"#,
    );
    host.load_source("job_bad_cwd", &src).unwrap();
    let out = exec_tool(&reg, "job_bad_cwd", serde_json::json!({})).unwrap();
    let expanded = maki_storage::paths::home()
        .expect("home dir")
        .join(JOB_BAD_CWD.strip_prefix("~/").unwrap());
    let expected = format!("{JOB_BAD_CWD_ERR_PREFIX}{}", expanded.display());
    assert!(out.contains(&expected), "got: {out}");
}

/// `0` means no cap of the caller's own, as in `maki.fs` reads, so the line
/// comes through whole.
#[test]
fn jobstart_treats_zero_max_line_bytes_as_the_default() {
    let out = run_handler(
        r#"function(input, ctx)
            local id = maki.fn.jobstart("echo abcdef", { max_line_bytes = 0 })
            return maki.fn.jobwait(id).stdout
        end"#,
    )
    .unwrap();
    assert_eq!(out, "abcdef");
}

/// The stream name sits third, where Neovim's job callbacks pass it, and the
/// uncut length after it: `abcdef` is cut to 3 bytes plus the marker.
#[test]
fn job_line_callbacks_get_the_stream_and_the_uncut_length() {
    let out = run_handler(
        r#"function(input, ctx)
            local seen = {}
            local function record(_, line, stream, bytes)
                seen[#seen + 1] = line .. " " .. stream .. " " .. bytes
            end
            local id = maki.fn.jobstart("echo abcdef; echo xy >&2", {
                max_line_bytes = 3,
                on_stdout = record,
                on_stderr = record,
            })
            maki.fn.jobwait(id)
            table.sort(seen)
            return table.concat(seen, ",")
        end"#,
    )
    .unwrap();
    assert_eq!(out, "abc... stdout 6,xy stderr 2");
}

#[test]
fn async_job_exits_without_finish_is_error() {
    let err = run_handler(
        r#"function(input, ctx)
            maki.fn.jobstart("echo oops", {
                on_exit = function(job_id, code) end
            })
        end"#,
    )
    .unwrap_err();
    assert!(err.contains(NIL_WITHOUT_JOBS_ERR), "got: {err}");
}

#[test]
fn async_job_callback_error_surfaces() {
    let err = run_handler(
        r#"function(input, ctx)
            maki.fn.jobstart("echo trigger", {
                on_exit = function(job_id, code)
                    error("callback exploded")
                end
            })
        end"#,
    )
    .unwrap_err();
    assert!(err.contains("callback exploded"), "got: {err}");
}

/// Runs `tool`, whose handler parks on `jobstart("sleep 30")` until a
/// click lands, while this thread keeps re-sending clicks until it
/// finishes. Clicks are fire-and-forget, so the loop self-corrects: only a
/// click delivered while the handler is registered can finish the tool.
fn click_until_finished(
    host: &PluginHost,
    reg: &ToolRegistry,
    tool: &str,
    click_id: &'static str,
) -> String {
    let chat = MakiId::generate();
    let eh = host.event_handle();
    let entry = reg.get(tool).expect("tool registered");
    let inv = entry.tool.parse(&serde_json::json!({})).expect("parse");
    let worker = std::thread::spawn(move || {
        let mut ctx = maki_agent::tools::test_support::stub_ctx_with(
            &maki_agent::AgentMode::Build,
            None,
            Some(click_id),
        );
        ctx.session_id = Some(chat.into());
        runtime().block_on(inv.execute(&ctx)).output
    });
    for _ in 0..500 {
        if worker.is_finished() {
            break;
        }
        eh.request_click(chat, click_id.to_owned(), 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = worker.join().expect("worker thread").expect("tool output");
    match out {
        maki_agent::ToolOutput::Plain(s) => s.text,
        other => panic!("unexpected output: {other:?}"),
    }
}

#[test]
fn live_click_reaches_running_tool() {
    const LIVE_CLICK_ID: &str = "live-click-1";
    const CLICKED_MSG: &str = "clicked";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "live_click",
            description = "finishes when clicked while running",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local buf = maki.ui.buf()
                buf:on("click", function()
                    ctx:finish("{CLICKED_MSG}")
                end)
                maki.fn.jobstart("sleep 30", {{}})
            end
        }})"#,
    );
    host.load_source("live_click", &src).unwrap();
    assert_eq!(
        click_until_finished(&host, &reg, "live_click", LIVE_CLICK_ID),
        CLICKED_MSG
    );
}

/// With several bufs holding click handlers, `request_click` must reach
/// the buf passed to `ctx:live_buf` (the root), not the first-created
/// fallback.
#[test]
fn live_click_routes_to_root_buf_among_many() {
    const ROOT_CLICK_ID: &str = "root-click-1";
    const ROOT_MSG: &str = "root_clicked";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "root_click",
            description = "decoy buf registers a click first",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local decoy = maki.ui.buf()
                decoy:on("click", function() ctx:finish("decoy_clicked") end)
                local root = maki.ui.buf()
                root:on("click", function() ctx:finish("{ROOT_MSG}") end)
                ctx:live_buf(root)
                maki.fn.jobstart("sleep 30", {{}})
            end
        }})"#,
    );
    host.load_source("root_click", &src).unwrap();
    assert_eq!(
        click_until_finished(&host, &reg, "root_click", ROOT_CLICK_ID),
        ROOT_MSG
    );
}

const WARM_TOOL_NAME: &str = "warm_probe";
const WARM_INITIAL_LINE: &str = "initial";
const WARM_CLICK_LINE: &str = "warm_clicked";
const WARM_ERROR_OUTPUT: &str = "boom";
const WARM_RESTORED_LINE: &str = "restored";
const WARM_RESTORE_CLICK_LINE: &str = "restore_clicked";

/// `live_click` wires the handler-side click; restore always wires its own.
fn warm_host(is_error: bool, live_click: bool) -> (Arc<ToolRegistry>, PluginHost) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let ret = if is_error {
        format!(r#"{{ llm_output = "{WARM_ERROR_OUTPUT}", is_error = true }}"#)
    } else {
        r#""done""#.to_owned()
    };
    let on_click = if live_click {
        format!(
            r#"buf:on("click", function()
                    buf:set_lines({{ "{WARM_CLICK_LINE}" }})
                end)"#
        )
    } else {
        String::new()
    };
    let src = format!(
        r#"maki.api.register_tool({{
            name = "{WARM_TOOL_NAME}",
            description = "warm click probe",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local buf = maki.ui.buf()
                buf:set_lines({{ "{WARM_INITIAL_LINE}" }})
                {on_click}
                ctx:live_buf(buf)
                return {ret}
            end,
            restore = function(input, output, is_error, rctx)
                local buf = maki.ui.buf()
                buf:set_lines({{ "{WARM_RESTORED_LINE}" }})
                buf:on("click", function()
                    buf:set_lines({{ "{WARM_RESTORE_CLICK_LINE}" }})
                end)
                return {{ body = buf }}
            end
        }})"#,
    );
    host.load_source("warm_probe_plugin", &src).unwrap();
    (reg, host)
}

/// `load_source` waits for the request channel and the inflight gate, so
/// once it returns every click sent before it has fully run, async jobs
/// included. No sleeps needed. It also clears the warm map, so click
/// before the barrier, never after.
fn barrier(host: &PluginHost) {
    host.load_source("barrier", "").unwrap();
}

fn warm_restore_item(chat: MakiId, id: &str, clicks: Vec<usize>) -> maki_lua::RestoreItem {
    maki_lua::RestoreItem {
        tool: Arc::from(WARM_TOOL_NAME),
        tool_use_id: id.to_owned(),
        output: "done".to_owned(),
        input: serde_json::json!({}),
        is_error: false,
        tool_output_lines: ToolOutputLines::default(),
        clicks,
        state: None,
        task_id: None,
        session_id: Some(chat.into()),
        reason: maki_lua::RestoreReason::default(),
    }
}

fn snapshot_texts(rx: &mut UnboundedReceiver<maki_agent::Envelope>, id: &str) -> Vec<String> {
    iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|env| match env.event {
            maki_agent::AgentEvent::ToolSnapshot {
                id: got, snapshot, ..
            } if got == id => Some(
                snapshot
                    .lines
                    .iter()
                    .flat_map(|l| l.spans.iter().map(|s| s.text.clone()))
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

fn warm_ctx(
    chat: MakiId,
    id: &str,
) -> (
    maki_agent::tools::ToolContext,
    UnboundedReceiver<maki_agent::Envelope>,
) {
    let (tx, rx) = unbounded_channel::<maki_agent::Envelope>();
    let event_tx = maki_agent::EventSender::new(tx, 0);
    let mut ctx = maki_agent::tools::test_support::stub_ctx_with(
        &maki_agent::AgentMode::Build,
        Some(&event_tx),
        Some(id),
    );
    ctx.session_id = Some(chat.into());
    (ctx, rx)
}

fn exec_warm_tool(
    reg: &ToolRegistry,
    tool: &str,
    ctx: &maki_agent::tools::ToolContext,
) -> Result<maki_agent::ToolOutput, String> {
    let inv = reg
        .get(tool)
        .expect("tool registered")
        .tool
        .parse(&serde_json::json!({}))
        .expect("parse failed");
    runtime().block_on(inv.execute(ctx)).output
}

fn next_view(rx: &mut UnboundedReceiver<Envelope>, id: &str) -> String {
    next_event(rx, |event| match event {
        AgentEvent::ToolSnapshot {
            id: got, snapshot, ..
        } if got == id => Some(snapshot.text()),
        _ => None,
    })
}

/// A click on a finished tool takes the warm path: it changes the live root
/// buf, the UI gets the new view, and the fallback restore stays unused.
/// Failed tools stay warm too, since people click them to see what went
/// wrong. A click on a call that was still running for the UI brings no
/// fallback, and finds the tool finished all the same.
#[test_case::test_case(false, true ; "success")]
#[test_case::test_case(true, true ; "error_finish")]
#[test_case::test_case(false, false ; "without_a_fallback")]
fn a_warm_click_sends_the_new_view(is_error: bool, has_fallback: bool) {
    const WARM_ID: &str = "warm-click-1";
    let chat = MakiId::generate();
    let (reg, host) = warm_host(is_error, true);
    let (ctx, mut rx) = warm_ctx(chat, WARM_ID);
    let res = exec_warm_tool(&reg, WARM_TOOL_NAME, &ctx);
    assert_eq!(res.err(), is_error.then(|| WARM_ERROR_OUTPUT.to_owned()));
    let body = recv_live_buf(&mut rx, WARM_ID).expect("live buf published");

    let (fb_tx, mut fb_rx) = unbounded_channel();
    let eh = host.event_handle();
    eh.request_answered_click(
        chat,
        WARM_ID.to_owned(),
        0,
        EventSender::new(fb_tx, 0),
        has_fallback.then(|| warm_restore_item(chat, WARM_ID, vec![0])),
    );

    assert_eq!(next_view(&mut fb_rx, WARM_ID), WARM_CLICK_LINE);
    barrier(&host);
    assert_eq!(body.read()[0].spans[0].text, WARM_CLICK_LINE);
    assert!(
        snapshot_texts(&mut fb_rx, WARM_ID).is_empty(),
        "one click sends one view and no fallback restore"
    );
}

const PARKED_CLICK_TOOL: &str = "parked_click";
const PARKED_RELEASE_TOOL: &str = "parked_click_release";
const PARKED_LATE_LINE: &str = "late";

/// The first click parks until [`PARKED_RELEASE_TOOL`] runs, and writes once
/// more after that.
fn parked_click_host() -> (Arc<ToolRegistry>, PluginHost) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"local release, released
        local clicks = 0
        maki.api.register_tool({{
            name = "{PARKED_CLICK_TOOL}",
            description = "parks its first click",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local buf = maki.ui.buf()
                buf:set_lines({{ "{WARM_INITIAL_LINE}" }})
                buf:on("click", function()
                    clicks = clicks + 1
                    buf:set_lines({{ "click " .. clicks }})
                    if clicks > 1 then
                        return
                    end
                    if not released then
                        maki.async.await(1, function(cb) release = cb end)
                    end
                    buf:line("{PARKED_LATE_LINE}")
                end)
                ctx:live_buf(buf)
                return "done"
            end,
            restore = function()
                local buf = maki.ui.buf()
                buf:set_lines({{ "{WARM_RESTORED_LINE}" }})
                return {{ body = buf }}
            end
        }})
        maki.api.register_tool({{
            name = "{PARKED_RELEASE_TOOL}",
            description = "lets the first click go on",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                if release then release() else released = true end
                return "released"
            end
        }})"#,
    );
    host.load_source("parked_click_plugin", &src).unwrap();
    (reg, host)
}

/// The first click is still at work as the second one is done. What the row
/// shows last has both.
#[test]
fn overlapping_clicks_end_with_the_newest_view() {
    const WARM_ID: &str = "warm-overlap-1";
    let chat = MakiId::generate();
    let (reg, host) = parked_click_host();
    let (ctx, _rx) = warm_ctx(chat, WARM_ID);
    exec_warm_tool(&reg, PARKED_CLICK_TOOL, &ctx).expect("tool output");

    let (tx, mut views) = unbounded_channel();
    let eh = host.event_handle();
    for expected in ["click 1", "click 2"] {
        let tx = EventSender::new(tx.clone(), 0);
        eh.request_answered_click(chat, WARM_ID.to_owned(), 0, tx, None);
        assert_eq!(next_view(&mut views, WARM_ID), expected);
    }
    exec_tool(&reg, PARKED_RELEASE_TOOL, json!({})).expect("release");

    assert_eq!(
        next_view(&mut views, WARM_ID),
        format!("click 2\n{PARKED_LATE_LINE}")
    );
    barrier(&host);
    assert!(snapshot_texts(&mut views, WARM_ID).is_empty());
}

/// A restore, as after a theme change, takes the place of the warm view. A
/// click still at work on the old one must not put it back.
#[test]
fn a_click_overtaken_by_a_restore_sends_no_more() {
    const WARM_ID: &str = "warm-overtaken-1";
    let chat = MakiId::generate();
    let (reg, host) = parked_click_host();
    let (ctx, mut rx) = warm_ctx(chat, WARM_ID);
    exec_warm_tool(&reg, PARKED_CLICK_TOOL, &ctx).expect("tool output");
    let body = recv_live_buf(&mut rx, WARM_ID).expect("live buf published");

    let (tx, mut views) = unbounded_channel();
    let tx = EventSender::new(tx, 0);
    let eh = host.event_handle();
    eh.request_answered_click(chat, WARM_ID.to_owned(), 0, tx.clone(), None);
    assert_eq!(next_view(&mut views, WARM_ID), "click 1");
    let item = maki_lua::RestoreItem {
        tool: Arc::from(PARKED_CLICK_TOOL),
        ..warm_restore_item(chat, WARM_ID, vec![0])
    };
    eh.request_restore(item, tx);
    assert_eq!(next_view(&mut views, WARM_ID), WARM_RESTORED_LINE);
    exec_tool(&reg, PARKED_RELEASE_TOOL, json!({})).expect("release");
    barrier(&host);

    assert!(body.take().text().contains(PARKED_LATE_LINE));
    assert!(snapshot_texts(&mut views, WARM_ID).is_empty());
}

/// The reply waits for its dispatcher while the task a handler left behind
/// repaints the body, like the highlight of a quick bash command. The row keeps
/// what it is told last, so that has to be the repaint.
#[test]
fn a_late_repaint_stands_over_the_body_of_the_reply() {
    const REPAINT_ID: &str = "repaint-1";
    const REPAINT_TOOL: &str = "repaint_probe";
    const PLAIN_LINE: &str = "plain";
    const COLORED_LINE: &str = "colored";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "{REPAINT_TOOL}",
            description = "repaints after its reply",
            schema = {MINIMAL_SCHEMA},
            handler = function(input, ctx)
                local buf = maki.ui.buf()
                buf:set_lines({{ "{PLAIN_LINE}" }})
                maki.async.run(function()
                    buf:set_lines({{ "{COLORED_LINE}" }})
                end)
                return {{ llm_output = "done", body = buf }}
            end
        }})"#,
    );
    host.load_source("repaint_probe_plugin", &src).unwrap();
    let (ctx, mut rx) = warm_ctx(MakiId::generate(), REPAINT_ID);
    let tool = &reg.get(REPAINT_TOOL).expect("tool registered").tool;
    let inv = tool.parse(&json!({})).expect("parse failed");

    let mut call = inv.execute(&ctx);
    let early = runtime().block_on(async { (&mut call).now_or_never() });
    barrier(&host);
    if early.is_none() {
        runtime().block_on(call).output.expect("the call succeeds");
    }

    let shown = snapshot_texts(&mut rx, REPAINT_ID);
    assert_eq!(
        shown.last().map(String::as_str),
        Some(COLORED_LINE),
        "{shown:?}"
    );
}

/// The row reads a live buf when it gets to it, and a click can have repainted it
/// by then. A copy of the body sent after the buf would undo that.
#[test]
fn a_click_right_after_the_reply_stands_over_its_body() {
    const BODY_ID: &str = "body-click-1";
    const BODY_TOOL: &str = "body_probe";
    let chat = MakiId::generate();
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "{BODY_TOOL}",
            description = "replies with a clickable body",
            schema = {MINIMAL_SCHEMA},
            handler = function(input, ctx)
                local buf = maki.ui.buf()
                buf:set_lines({{ "{WARM_INITIAL_LINE}" }})
                buf:on("click", function()
                    buf:set_lines({{ "{WARM_CLICK_LINE}" }})
                end)
                return {{ llm_output = "done", body = buf }}
            end
        }})"#,
    );
    host.load_source("body_probe_plugin", &src).unwrap();
    let (ctx, mut rx) = warm_ctx(chat, BODY_ID);
    exec_warm_tool(&reg, BODY_TOOL, &ctx).expect("tool output");

    host.event_handle()
        .request_click(chat, BODY_ID.to_owned(), 0);
    barrier(&host);

    let shown = iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|env| match env.event {
            maki_agent::AgentEvent::ToolSnapshot { snapshot, .. } => Some(snapshot.text()),
            maki_agent::AgentEvent::LiveToolBuf { body, .. } => Some(body.take().text()),
            _ => None,
        })
        .last();
    assert_eq!(shown.as_deref(), Some(WARM_CLICK_LINE));
}

/// A click that misses both the live and warm maps restores from the
/// fallback item (replaying its recorded clicks), so an evicted or
/// desynced warm cache costs latency, never a dropped click.
#[test]
fn click_fallback_restores_when_warm_missing() {
    const GONE_ID: &str = "warm-gone-1";
    let chat = MakiId::generate();
    let (_reg, host) = warm_host(false, true);
    let (tx, mut rx) = unbounded_channel();

    let eh = host.event_handle();
    eh.request_answered_click(
        chat,
        GONE_ID.to_owned(),
        0,
        EventSender::new(tx, 0),
        Some(warm_restore_item(chat, GONE_ID, vec![0])),
    );
    barrier(&host);

    assert_eq!(
        snapshot_texts(&mut rx, GONE_ID),
        vec![WARM_RESTORE_CLICK_LINE.to_owned()],
        "fallback restore must replay the recorded clicks"
    );
}

const PARKED_RESTORE_TOOL: &str = "parked_restore";
const PARKED_ID: &str = "parked-restore-1";

/// The first restore parks until [`PARKED_RELEASE_TOOL`] runs. A view says why
/// it was restored and how many clicks it took.
fn parked_restore_host() -> (Arc<ToolRegistry>, PluginHost) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"local release, released
        local parked = false
        maki.api.register_tool({{
            name = "{PARKED_RESTORE_TOOL}",
            description = "parks its first restore",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function() return "done" end,
            restore = function(input, output, is_error, rctx)
                local clicks = 0
                local buf = maki.ui.buf()
                local function draw()
                    buf:set_lines({{ rctx:restore_reason() .. " " .. clicks }})
                end
                draw()
                buf:on("click", function()
                    clicks = clicks + 1
                    draw()
                end)
                if not parked then
                    parked = true
                    if not released then
                        maki.async.await(1, function(cb) release = cb end)
                    end
                end
                return {{ body = buf }}
            end
        }})
        maki.api.register_tool({{
            name = "{PARKED_RELEASE_TOOL}",
            description = "lets the first restore go on",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                if release then release() else released = true end
                return "released"
            end
        }})"#,
    );
    host.load_source("parked_restore_plugin", &src).unwrap();
    (reg, host)
}

fn parked_restore_item(chat: MakiId, clicks: usize) -> maki_lua::RestoreItem {
    maki_lua::RestoreItem {
        tool: Arc::from(PARKED_RESTORE_TOOL),
        ..warm_restore_item(chat, PARKED_ID, vec![0; clicks])
    }
}

/// The restore of the first click ends long after the last one was asked for,
/// and still the row ends with all of them.
#[test_case::test_case(2 ; "two_clicks")]
#[test_case::test_case(9 ; "nine_clicks")]
fn quick_clicks_on_a_cold_row_count_in_order(clicks: usize) {
    let chat = MakiId::generate();
    let (reg, host) = parked_restore_host();
    let (tx, mut views) = unbounded_channel();
    let eh = host.event_handle();
    for so_far in 1..=clicks {
        eh.request_answered_click(
            chat,
            PARKED_ID.to_owned(),
            0,
            EventSender::new(tx.clone(), 0),
            Some(parked_restore_item(chat, so_far)),
        );
    }
    exec_tool(&reg, PARKED_RELEASE_TOOL, json!({})).expect("release");
    barrier(&host);

    assert_eq!(
        snapshot_texts(&mut views, PARKED_ID),
        ["rerender 1".to_owned(), format!("rerender {clicks}")]
    );
}

/// A tool acts on a load alone, so a click that takes the place of one loads.
#[test]
fn a_click_that_replaces_a_waiting_load_loads() {
    let chat = MakiId::generate();
    let (reg, host) = parked_restore_host();
    let (tx, mut views) = unbounded_channel();
    let tx = EventSender::new(tx, 0);
    let eh = host.event_handle();
    eh.request_restore(parked_restore_item(chat, 0), tx.clone());
    let load = maki_lua::RestoreItem {
        reason: maki_lua::RestoreReason::Load,
        ..parked_restore_item(chat, 0)
    };
    eh.request_restore(load, tx.clone());
    let click = Some(parked_restore_item(chat, 1));
    eh.request_answered_click(chat, PARKED_ID.to_owned(), 0, tx, click);
    exec_tool(&reg, PARKED_RELEASE_TOOL, json!({})).expect("release");
    barrier(&host);

    assert_eq!(
        snapshot_texts(&mut views, PARKED_ID),
        ["rerender 0", "load 1"]
    );
}

/// A subagent shares the session of its parent and can have a call of the same
/// id. Its row is another one.
#[test]
fn a_restore_waits_for_none_of_another_task() {
    const TASK: &str = "task-1";
    let chat = MakiId::generate();
    let (reg, host) = parked_restore_host();
    let eh = host.event_handle();
    let (tx, mut parked) = unbounded_channel();
    eh.request_restore(parked_restore_item(chat, 0), EventSender::new(tx, 0));
    let (tx, mut views) = unbounded_channel();
    let of_task = maki_lua::RestoreItem {
        task_id: Some(Arc::from(TASK)),
        ..parked_restore_item(chat, 1)
    };
    eh.request_restore(of_task, EventSender::new(tx, 0));

    assert_eq!(next_view(&mut views, PARKED_ID), "rerender 1");
    exec_tool(&reg, PARKED_RELEASE_TOOL, json!({})).expect("release");
    assert_eq!(next_view(&mut parked, PARKED_ID), "rerender 0");
}

/// A warm hit whose root buf has no click handler must still consume
/// the fallback: some plugins wire clicks only in `restore`.
#[test]
fn click_fallback_restores_when_warm_buf_has_no_handler() {
    const WARM_ID: &str = "warm-nohandler-1";
    let chat = MakiId::generate();
    let (reg, host) = warm_host(false, false);
    let (ctx, mut rx) = warm_ctx(chat, WARM_ID);
    exec_warm_tool(&reg, WARM_TOOL_NAME, &ctx).expect("tool output");
    recv_live_buf(&mut rx, WARM_ID).expect("live buf published");

    let (fb_tx, mut fb_rx) = unbounded_channel();
    let eh = host.event_handle();
    eh.request_answered_click(
        chat,
        WARM_ID.to_owned(),
        0,
        EventSender::new(fb_tx, 0),
        Some(warm_restore_item(chat, WARM_ID, vec![0])),
    );
    barrier(&host);

    assert_eq!(
        snapshot_texts(&mut fb_rx, WARM_ID),
        vec![WARM_RESTORE_CLICK_LINE.to_owned()],
        "warm hit without a click handler must fall back to restore"
    );
}

/// Any restore of a tool supersedes its warm handle: the entry is
/// evicted so the stale view can never serve later clicks (e.g. with
/// old-theme content after a rebake).
#[test]
fn restore_evicts_warm_handle() {
    const WARM_ID: &str = "warm-rebaked-1";
    let chat = MakiId::generate();
    let (reg, host) = warm_host(false, true);
    let (ctx, mut rx) = warm_ctx(chat, WARM_ID);
    exec_warm_tool(&reg, WARM_TOOL_NAME, &ctx).expect("tool output");
    let body = recv_live_buf(&mut rx, WARM_ID).expect("live buf published");

    let (tx, _rx) = unbounded_channel();
    let eh = host.event_handle();
    eh.request_restore(
        warm_restore_item(chat, WARM_ID, Vec::new()),
        maki_agent::EventSender::new(tx, 0),
    );
    eh.request_click(chat, WARM_ID.to_owned(), 0);
    barrier(&host);

    assert_eq!(
        body.read()[0].spans[0].text,
        WARM_INITIAL_LINE,
        "bare click after restore must be a no-op on the evicted warm buf"
    );
}

/// Another chat can have a finished call of the same id.
#[test]
fn restore_evicts_the_warm_handle_of_its_own_chat_alone() {
    const WARM_ID: &str = "call_0";
    let (reg, host) = warm_host(false, true);
    let chats = [MakiId::generate(), MakiId::generate()];
    let bodies = chats.map(|chat| {
        let (ctx, mut rx) = warm_ctx(chat, WARM_ID);
        exec_warm_tool(&reg, WARM_TOOL_NAME, &ctx).expect("tool output");
        recv_live_buf(&mut rx, WARM_ID).expect("live buf published")
    });

    let (tx, _rx) = unbounded_channel();
    let eh = host.event_handle();
    eh.request_restore(
        warm_restore_item(chats[0], WARM_ID, Vec::new()),
        maki_agent::EventSender::new(tx, 0),
    );
    for chat in chats {
        eh.request_click(chat, WARM_ID.to_owned(), 0);
    }
    barrier(&host);

    assert_eq!(
        bodies.map(|body| body.read()[0].spans[0].text.clone()),
        [WARM_INITIAL_LINE, WARM_CLICK_LINE]
    );
}

/// Overfilling the cache evicts the oldest entry. Bare clicks (no
/// fallback) make eviction observable: the evicted tool's click is
/// dropped while a still-warm one lands.
#[test]
fn warm_fifo_evicts_oldest_runtime_side() {
    let chat = MakiId::generate();
    let (reg, host) = warm_host(false, true);
    let mut bufs = Vec::with_capacity(WARM_TOOL_CAP + 1);
    for i in 0..=WARM_TOOL_CAP {
        let id = format!("t{i}");
        let (ctx, mut rx) = warm_ctx(chat, &id);
        exec_warm_tool(&reg, WARM_TOOL_NAME, &ctx).expect("tool output");
        bufs.push(recv_live_buf(&mut rx, &id).expect("live buf published"));
    }

    let eh = host.event_handle();
    eh.request_click(chat, "t1".to_owned(), 0);
    eh.request_click(chat, "t0".to_owned(), 0);
    barrier(&host);

    assert_eq!(
        bufs[1].read()[0].spans[0].text,
        WARM_CLICK_LINE,
        "still-warm tool must take the warm click path"
    );
    assert_eq!(
        bufs[0].read()[0].spans[0].text,
        WARM_INITIAL_LINE,
        "evicted tool's click must be ignored"
    );
}

/// After a plugin (re)load the old handlers are gone, so stale warm
/// clicks must be dropped, never run.
#[test]
fn warm_map_cleared_by_load_source() {
    const WARM_ID: &str = "warm-cleared-1";
    let chat = MakiId::generate();
    let (reg, host) = warm_host(false, true);
    let (ctx, mut rx) = warm_ctx(chat, WARM_ID);
    exec_warm_tool(&reg, WARM_TOOL_NAME, &ctx).expect("tool output");
    let body = recv_live_buf(&mut rx, WARM_ID).expect("live buf published");

    barrier(&host);
    let eh = host.event_handle();
    eh.request_click(chat, WARM_ID.to_owned(), 0);
    barrier(&host);

    assert_eq!(body.read()[0].spans[0].text, WARM_INITIAL_LINE);
}

/// What a warm click leaves to an async job shows too. The plugin has no
/// `restore`, so only the warm view can answer.
#[test]
fn a_warm_click_shows_what_its_async_jobs_write() {
    const WARM_ID: &str = "warm-async-1";
    const ASYNC_LINE: &str = "async_appended";
    let chat = MakiId::generate();
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "warm_async",
            description = "appends a line from an async job on click",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local buf = maki.ui.buf()
                buf:set_lines({{ "{WARM_INITIAL_LINE}" }})
                buf:on("click", function()
                    maki.async.run(function()
                        buf:line("{ASYNC_LINE}")
                    end)
                end)
                ctx:live_buf(buf)
                return "done"
            end
        }})"#,
    );
    host.load_source("warm_async_plugin", &src).unwrap();

    let (ctx, _rx) = warm_ctx(chat, WARM_ID);
    exec_warm_tool(&reg, "warm_async", &ctx).expect("tool output");

    let (tx, mut views) = unbounded_channel();
    let item = maki_lua::RestoreItem {
        tool: Arc::from("warm_async"),
        ..warm_restore_item(chat, WARM_ID, vec![0])
    };
    let tx = EventSender::new(tx, 0);
    let eh = host.event_handle();
    eh.request_answered_click(chat, WARM_ID.to_owned(), 0, tx, Some(item));

    assert_eq!(
        next_view(&mut views, WARM_ID),
        format!("{WARM_INITIAL_LINE}\n{ASYNC_LINE}")
    );
}

/// The call token fires with the reply, but a highlight queued by the
/// handler still has to land: it lives as long as the turn. The job waits
/// for a release sent after the call ended, so it cannot slip in before.
#[test]
fn async_run_from_a_handler_outlives_the_call() {
    const CALL_ID: &str = "outlives-1";
    const LATE_LINE: &str = "after_the_reply";
    let chat = MakiId::generate();
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"local release, released
        maki.api.register_tool({{
            name = "late_async",
            description = "appends a line after its reply",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local buf = maki.ui.buf()
                ctx:live_buf(buf)
                maki.async.run(function()
                    if not released then
                        maki.async.await(1, function(cb) release = cb end)
                    end
                    buf:line("{LATE_LINE}")
                end)
                return "done"
            end
        }})
        maki.api.register_tool({{
            name = "late_async_release",
            description = "lets the late line land",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function()
                if release then release() else released = true end
                return "released"
            end
        }})"#,
    );
    host.load_source("late_async_plugin", &src).unwrap();

    let (mut ctx, mut rx) = warm_ctx(chat, CALL_ID);
    let (_run_trigger, run) = CancelToken::new();
    let call = Arc::new(CallScope::new(CALL_ID.to_owned(), &run));
    ctx.cancel = call.cancel().clone();
    ctx.call = Some(Arc::clone(&call));
    exec_warm_tool(&reg, "late_async", &ctx).expect("tool output");
    let body = recv_live_buf(&mut rx, CALL_ID).expect("live buf published");
    call.end();
    exec_tool(&reg, "late_async_release", json!({})).expect("release");

    poll_until("the late line never landed", || {
        body.take().text().contains(LATE_LINE).then_some(())
    });
}

/// The warm cell gets a fresh `CancelToken::none()`: cancelling the
/// original run after it finished must not kill warm clicks.
#[test]
fn warm_click_survives_post_completion_cancel() {
    const WARM_ID: &str = "warm-cancel-1";
    let chat = MakiId::generate();
    let (reg, host) = warm_host(false, true);
    let (mut ctx, mut rx) = warm_ctx(chat, WARM_ID);
    let (trigger, token) = maki_agent::CancelToken::new();
    ctx.cancel = token;
    exec_warm_tool(&reg, WARM_TOOL_NAME, &ctx).expect("tool output");
    let body = recv_live_buf(&mut rx, WARM_ID).expect("live buf published");
    trigger.cancel();

    let eh = host.event_handle();
    eh.request_click(chat, WARM_ID.to_owned(), 0);
    barrier(&host);

    assert_eq!(body.read()[0].spans[0].text, WARM_CLICK_LINE);
}

/// `maki.agent.call_tool` returns `(text, err, format)` and delivers live bufs,
/// annotations (live and completion alike) and usage through the callbacks.
#[test]
fn call_tool_streams_live_buf_and_annotations() {
    let reg = fresh_registry();
    reg.register(
        Arc::new(UsageTool),
        ToolSource {
            plugin: Arc::from("usage_fixture"),
        },
    )
    .unwrap();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "annotated_child",
    description = "returns an annotation",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        return {{ llm_output = "child_done", annotation = "5 items", format = "markdown" }}
    end
}})
maki.api.register_tool({{
    name = "streaming_child",
    description = "publishes a live buf then finishes",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        local buf = maki.ui.buf()
        buf:line("streamed line")
        ctx:live_buf(buf)
        return "stream_done"
    end
}})
maki.api.register_tool({{
    name = "failing_child",
    description = "always errors",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        return {{ llm_output = "boom", is_error = true }}
    end
}})
maki.api.register_tool({{
    name = "driver",
    description = "dispatches children via maki.agent.call_tool",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        local ann = "nil"
        local text, err, format = maki.agent.call_tool(ctx, "annotated_child", {{}}, {{
            on_annotation = function(a) ann = a end,
        }})
        local live_text = "none"
        local ann2 = "nil"
        local text2, _, format2 = maki.agent.call_tool(ctx, "streaming_child", {{}}, {{
            on_live_buf = function(b)
                local lines = b:get_lines()
                live_text = lines[1] and lines[1][1] and lines[1][1][1] or "empty"
            end,
            on_annotation = function(a) ann2 = a end,
        }})
        local usage = "nil"
        local text3 = maki.agent.call_tool(ctx, "{USAGE_TOOL_NAME}", {{}}, {{
            on_usage = function(value) usage = value end,
        }})
        local ann3 = "nil"
        local _, err3, format3 = maki.agent.call_tool(ctx, "failing_child", {{}}, {{
            on_annotation = function(a) ann3 = a end,
        }})
        return tostring(text) .. "/" .. ann .. "/" .. format
            .. " " .. tostring(text2) .. "/" .. live_text .. "/" .. ann2 .. "/" .. format2
            .. " " .. tostring(text3) .. "/" .. usage
            .. " " .. tostring(err3) .. "/" .. ann3 .. "/" .. tostring(format3)
    end
}})
"#,
    );
    host.load_source("call_tool_live", &src).unwrap();
    let out = exec_tool_in(
        &reg,
        "driver",
        serde_json::json!({}),
        Some(Arc::clone(&reg)),
    )
    .expect("driver ok");
    assert_eq!(
        out,
        format!(
            "child_done/5 items/markdown stream_done/streamed line/1 line/plain \
             {USAGE_OUTPUT}/{USAGE_VALUE} boom/nil/nil"
        )
    );
}

#[test]
fn nested_load_instructions_surface_once_on_model_call() {
    // `find_subdirectory_instructions` only walks directories under cwd.
    let sub = tempfile::Builder::new()
        .prefix(".load-instructions-")
        .tempdir_in(std::env::current_dir().unwrap())
        .unwrap();
    std::fs::write(sub.path().join("AGENTS.md"), INSTRUCTION_CONTENT).unwrap();

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "instructed_child",
    description = "loads a subdirectory's instructions",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        assert(ctx:load_instructions([[{dir}]]))
        return "child_done"
    end
}})
maki.api.register_tool({{
    name = "driver",
    description = "forwards the child's text verbatim",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        return (maki.agent.call_tool(ctx, "instructed_child", {{}}))
    end
}})
"#,
        dir = sub.path().display(),
    );
    host.load_source("load_instructions", &src).unwrap();
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    ctx.registry = Arc::clone(&reg);
    let dispatch = || {
        runtime().block_on(maki_agent::agent::tool_dispatch::run(
            String::new(),
            "driver",
            &json!({}),
            &ctx,
            maki_agent::tools::CallOrigin::Model,
        ))
    };

    let first = dispatch();
    let text = first.output.as_text();
    assert!(!first.is_error, "{text}");
    assert_eq!(first.output.instructions().map(<[_]>::len), Some(1));
    assert_eq!(
        text.matches(INSTRUCTION_CONTENT).count(),
        1,
        "a block in the child's text would show twice"
    );

    let second = dispatch();
    assert!(!second.is_error);
    assert!(
        second.output.instructions().is_none(),
        "seen this session already"
    );
}

#[test]
fn jobstop_kills_running_job() {
    let out = run_handler(
        r#"function(input, ctx)
            local id = maki.fn.jobstart("sleep 60", {
                on_exit = function(job_id, code)
                    ctx:finish("killed=" .. tostring(code ~= 0))
                end
            })
            maki.fn.jobstop(id)
        end"#,
    )
    .unwrap();
    assert_eq!(out, "killed=true");
}

/// The job exits only once the test opens its gate. A `sleep` raced the
/// 1ms `jobwait` against the clock: a Lua thread stalled past the job's exit
/// let `jobwait` collect the result and the handler report "did not time out".
#[test]
fn plugin_owned_job_outlives_its_starting_tool() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let src = format!(
        r#"
local output = "pending"
local exit_code = "pending"
maki.api.register_tool({{
    name = "start_plugin_job",
    description = "starts a plugin-owned job",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local id = maki.fn.jobstart("while [ ! -e '{gate}' ]; do sleep 0.01; done; printf plugin-output; exit 7", {{
            scope = "plugin",
            on_stdout = function(_, line) output = line end,
            on_exit = function(_, code) exit_code = tostring(code) end,
        }})
        return maki.fn.jobwait(id, 1) == nil and "started" or "did not time out"
    end,
}})
maki.api.register_tool({{
    name = "plugin_job_state",
    description = "reports plugin-owned job callbacks",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        return output .. "/" .. exit_code
    end,
}})
"#,
        gate = gate.display(),
    );
    host.load_source("plugin_job", &src).unwrap();
    assert_eq!(
        exec_tool(&reg, "start_plugin_job", json!({})).unwrap(),
        "started"
    );
    std::fs::write(&gate, "").unwrap();

    poll_until("plugin-owned callbacks did not run", || {
        let state = exec_tool(&reg, "plugin_job_state", json!({})).unwrap();
        (state == "plugin-output/7").then_some(())
    });
}

#[cfg(unix)]
#[test]
fn unloading_plugin_kills_its_jobs() {
    let host = PluginHost::new(fresh_registry()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("job.pid");
    let src = format!(
        r#"maki.fn.jobstart("printf %s $$ > '{}'; exec sleep 600", {{
            scope = "plugin",
        }})"#,
        pid_path.display()
    );
    host.load_source("plugin_job", &src).unwrap();

    let pid = read_pid(&pid_path);
    assert!(test_kill_process_group(pid).is_ok());

    host.unload("plugin_job").unwrap();

    wait_group_gone(pid, "plugin process group survived unload");
}

/// The shell exits at once and leaves `sleep` holding the pipe, so the direct
/// child dies long before the job does. Reaping it there gives the pid back to
/// the kernel and turns every later kill into a no-op.
#[cfg(unix)]
#[test]
fn unloading_plugin_kills_a_job_whose_shell_already_exited() {
    let host = PluginHost::new(fresh_registry()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("group.pid");
    let src = format!(
        r#"maki.fn.jobstart("sleep 600 & printf %s $$ > '{}'", {{
            scope = "plugin",
        }})"#,
        pid_path.display()
    );
    host.load_source("plugin_job", &src).unwrap();

    let pid = read_pid(&pid_path);

    host.unload("plugin_job").unwrap();

    wait_group_gone(pid, "backgrounded process survived unload");
}

#[test]
fn jobinfo_and_joblist_see_live_plugin_jobs() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"
local job_id
maki.api.register_tool({{
    name = "start_listed_job",
    description = "starts a plugin job for inspect",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        job_id = maki.fn.jobstart("printf 'hello-tail\n'; exec sleep 30", {{
            scope = "plugin",
            tail = 8,
        }})
        return tostring(job_id)
    end,
}})
maki.api.register_tool({{
    name = "inspect_listed_job",
    description = "jobinfo and joblist for the live job",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local info = maki.fn.jobinfo(job_id)
        if not info then return "missing" end
        local listed = false
        for _, row in ipairs(maki.fn.joblist()) do
            if row.id == job_id then listed = true end
        end
        return table.concat({{
            info.status,
            info.command,
            tostring(listed),
            table.concat(info.stdout_lines, ","),
        }}, "|")
    end,
}})
maki.api.register_tool({{
    name = "stop_listed_job",
    description = "stop the inspect job",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        maki.fn.jobstop(job_id)
        return "stopped"
    end,
}})
"#
    );
    host.load_source("job_inspect", &src).unwrap();
    let _id = exec_tool(&reg, "start_listed_job", json!({})).unwrap();

    let state = poll_until("jobinfo never saw the live job", || {
        let state = exec_tool(&reg, "inspect_listed_job", json!({})).unwrap();
        (state.starts_with("running|") && state.contains("hello-tail")).then_some(state)
    });
    assert!(
        state.contains("|true|"),
        "joblist should include the live job, got {state}"
    );

    exec_tool(&reg, "stop_listed_job", json!({})).unwrap();
}

#[cfg(unix)]
#[test]
fn session_owned_job_survives_plugin_reload() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = maki_storage::id::MakiId::generate();
    let _mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("job.pid");
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "start_session_job",
    description = "starts a session-owned job",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local id = maki.fn.jobstart("printf %s $$ > '{pid}'; exec sleep 600", {{
            scope = {{ session = "{sid}" }},
        }})
        return tostring(id)
    end,
}})
"#,
        pid = pid_path.display(),
        sid = sid,
    );
    host.load_source("session_job", &src).unwrap();
    let id = exec_tool(&reg, "start_session_job", json!({})).unwrap();
    let pid = read_pid(&pid_path);
    assert!(test_kill_process_group(pid).is_ok());

    host.unload("session_job").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        test_kill_process_group(pid).is_ok(),
        "session-owned job must survive plugin unload"
    );

    let inspect = format!(
        r#"
maki.api.register_tool({{
    name = "inspect_session_job",
    description = "lists session jobs after reload",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local info = maki.fn.jobinfo({id})
        if not info then return "missing" end
        return info.status .. ":" .. tostring(info.pid)
    end,
}})
"#
    );
    host.load_source("session_job", &inspect).unwrap();
    let state = exec_tool(&reg, "inspect_session_job", json!({})).unwrap();
    assert!(
        state.starts_with("running:"),
        "reloaded plugin should see the live session job, got {state}"
    );

    end_session(&host, session, SessionEndReason::Shutdown);
    wait_group_gone(pid, "end_session must kill the session job");
}

#[cfg(unix)]
#[test]
fn a_shared_session_job_is_listed_and_stopped_by_another_plugin() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = maki_storage::id::MakiId::generate();
    let _mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let other_sid = maki_storage::id::MakiId::generate().to_string();
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("job.pid");
    let owner = format!(
        r#"
local shared, private
maki.api.register_tool({{
    name = "start_session_jobs",
    description = "starts a shared and a private session job",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        shared = maki.fn.jobstart("printf %s $$ > '{pid}'; exec sleep 600", {{
            scope = {{ session = "{sid}" }},
            shared = true,
        }})
        private = maki.fn.jobstart("exec sleep 30", {{
            scope = {{ session = "{sid}" }},
        }})
        return shared .. " " .. private
    end,
}})
"#,
        pid = pid_path.display(),
        sid = sid,
    );
    host.load_source("job_owner", &owner).unwrap();
    let ids = exec_tool(&reg, "start_session_jobs", json!({})).unwrap();
    let (shared, _private) = ids.split_once(' ').expect("two job ids");

    let watcher = format!(
        r#"
maki.api.register_tool({{
    name = "try_stop_shared_with_wrong_session",
    description = "tries to stop a shared job from another session or with none",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        maki.fn.jobstop({shared}, "{other_sid}")
        maki.fn.jobstop({shared})
        return "tried"
    end,
}})
maki.api.register_tool({{
    name = "list_shared_jobs",
    description = "lists and stops the session's shared jobs",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local listed = {{}}
        for _, row in ipairs(maki.fn.joblist("{sid}")) do
            listed[#listed + 1] = tostring(row.id)
            maki.fn.jobstop(row.id, "{sid}")
        end
        return table.concat(listed, ",")
    end,
}})
"#,
        shared = shared,
        sid = sid,
        other_sid = other_sid,
    );
    host.load_source("job_watcher", &watcher).unwrap();

    let pid = read_pid(&pid_path);
    assert!(test_kill_process_group(pid).is_ok());
    exec_tool(&reg, "try_stop_shared_with_wrong_session", json!({})).unwrap();
    assert!(
        test_kill_process_group(pid).is_ok(),
        "a shared job must survive a stop that names no session or the wrong one"
    );

    let listed = exec_tool(&reg, "list_shared_jobs", json!({})).unwrap();
    assert_eq!(
        listed, shared,
        "only the shared job crosses the plugin boundary"
    );
    wait_group_gone(pid, "a shared job must stop for the plugin that listed it");

    end_session(&host, session, SessionEndReason::Shutdown);
}

#[cfg(unix)]
#[test]
fn jobattach_re_arms_session_jobs_a_reload_dropped() {
    const EXIT_CODE: i32 = 3;
    const ATTACHED: &str = "attached";
    // Status of the doomed job, whether ticks arrived, and the codes seen.
    const BEFORE_ATTACH: &str = "exited|false|";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = maki_storage::id::MakiId::generate();
    let _mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let starter = format!(
        r#"
maki.api.register_tool({{
    name = "start_jobs",
    description = "starts a chatty session job and one that dies at once",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local ticker = maki.fn.jobstart("while true; do echo tick; sleep 0.05; done", {{
            scope = {{ session = "{sid}" }},
        }})
        local doomed = maki.fn.jobstart("exit {EXIT_CODE}", {{
            scope = {{ session = "{sid}" }},
        }})
        return ticker .. " " .. doomed
    end,
}})
"#
    );
    host.load_source("ticker", &starter).unwrap();
    let ids = exec_tool(&reg, "start_jobs", json!({})).unwrap();
    let (ticker, doomed) = ids.split_once(' ').expect("two job ids");

    let reattach = format!(
        r#"
local ticks, exits = 0, {{}}
maki.api.register_tool({{
    name = "attach_jobs",
    description = "re-arms the jobs the reload detached",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local ok, err = maki.fn.jobattach({ticker}, {{
            on_stdout = function() ticks = ticks + 1 end,
        }})
        if not ok then return err end
        ok, err = maki.fn.jobattach({doomed}, {{
            on_exit = function(_, code) exits[#exits + 1] = code end,
        }})
        return ok and "{ATTACHED}" or err
    end,
}})
maki.api.register_tool({{
    name = "report",
    description = "what the re-armed callbacks have seen",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local info = maki.fn.jobinfo({doomed})
        return (info and info.status or "missing")
            .. "|" .. tostring(ticks > 0)
            .. "|" .. table.concat(exits, ",")
    end,
}})
"#
    );
    host.load_source("ticker", &reattach).unwrap();
    poll_until("the doomed job never reported its exit", || {
        (exec_tool(&reg, "report", json!({})).unwrap() == BEFORE_ATTACH).then_some(())
    });
    assert_eq!(exec_tool(&reg, "attach_jobs", json!({})).unwrap(), ATTACHED);

    let expected = format!("exited|true|{EXIT_CODE}");
    poll_until("the re-armed callbacks never fired", || {
        (exec_tool(&reg, "report", json!({})).unwrap() == expected).then_some(())
    });

    let spy = format!(
        r#"
maki.api.register_tool({{
    name = "spy_attach",
    description = "attaches to another plugin's job",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local ok, err = maki.fn.jobattach({ticker}, {{ on_stdout = function() end }})
        return ok and "{ATTACHED}" or err
    end,
}})
"#
    );
    host.load_source("spy", &spy).unwrap();
    assert_eq!(
        exec_tool(&reg, "spy_attach", json!({})).unwrap(),
        JOB_NOT_FOUND_ERR
    );

    end_session(&host, session, SessionEndReason::Shutdown);
}

#[cfg(unix)]
#[test]
fn argv_jobs_and_stream_redirects() {
    const LITERAL_ARG: &str = "a; echo pwned $(id)";
    const REDIRECT_ERR: &str = "mutually exclusive";
    const FIELDS_ERR: &str = "handler must return the streams and the error, separated by |";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "argv_and_redirect",
    description = "argv spawning plus stdout redirect",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local seen = {{}}
        maki.fn.jobwait(maki.fn.jobstart({{ "echo", "{LITERAL_ARG}" }}, {{
            scope = "plugin",
            on_stdout = function(_, line) seen[#seen + 1] = line end,
        }}))

        local redirected = maki.fn.jobwait(maki.fn.jobstart({{ "echo", "to-file" }}, {{
            scope = "plugin",
            stdout = "{log}",
        }}))
        local quiet = maki.fn.jobwait(
            maki.fn.jobstart("echo dropped", {{ scope = "plugin", stdout = false }})
        )

        local _, err = pcall(maki.fn.jobstart, "echo both", {{
            scope = "plugin",
            stdout = "{log}",
            on_stdout = function() end,
        }})

        return table.concat({{
            table.concat(seen, ","),
            redirected.stdout,
            quiet.stdout,
            tostring(err),
        }}, "|")
    end,
}})
"#,
        log = log.display(),
    );
    host.load_source("argv_jobs", &src).unwrap();

    let out = exec_tool(&reg, "argv_and_redirect", json!({})).unwrap();
    let (streams, conflict) = out
        .rsplit_once('|')
        .unwrap_or_else(|| panic!("{FIELDS_ERR}"));
    assert_eq!(
        streams,
        format!("{LITERAL_ARG}||"),
        "argv must reach the program with no shell in between, and a stream sent to a file or dropped must not be captured too"
    );
    assert!(
        conflict.contains(REDIRECT_ERR),
        "redirect plus on_stdout must be refused, got {conflict}"
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "to-file\n");
}

#[cfg(unix)]
#[test]
fn jobwait_on_an_exited_job_reports_whether_its_tail_is_complete() {
    const WHOLE: &str = "one\ntwo:false";
    const CLIPPED: &str = "two:true";
    const DISCARDED: &str = ":true";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = maki_storage::id::MakiId::generate();
    let _mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "wait_twice",
    description = "the tail three exited session jobs read back",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        -- The first wait parks until the exit and fills the tail, the second
        -- one answers from that tail, which is the path under test.
        local function tail_of(opts)
            opts.scope = {{ session = "{sid}" }}
            local id = maki.fn.jobstart("echo one; echo two", opts)
            maki.fn.jobwait(id)
            local got = maki.fn.jobwait(id)
            return got.stdout .. ":" .. tostring(got.truncated)
        end
        return table.concat({{
            tail_of({{ tail = 8 }}),
            tail_of({{ tail = 1 }}),
            tail_of({{ stdout = false }}),
        }}, "|")
    end,
}})
"#
    );
    host.load_source("chatty", &src).unwrap();

    assert_eq!(
        exec_tool(&reg, "wait_twice", json!({})).unwrap(),
        format!("{WHOLE}|{CLIPPED}|{DISCARDED}"),
        "a tail that held everything is not truncated, an empty one we never filled is"
    );

    end_session(&host, session, SessionEndReason::Shutdown);
}

/// The gate holds `three` back until the second wait owns the receiver, and
/// the first wait only ends once the pump delivered `two`.
#[cfg(unix)]
#[test_case::test_case(8, "one\ntwo\nthree:false" ; "tail_held_everything")]
#[test_case::test_case(1, "two\nthree:true" ; "tail_lost_a_line")]
#[test_case::test_case(0, "three:true" ; "no_tail")]
fn jobwait_starts_from_the_lines_a_pump_already_delivered(tail: usize, expected: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let gate = gate.display();
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "wait_in_turn",
    description = "waits on two jobs one after the other",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local first = maki.fn.jobstart("sleep 600", {{ scope = "plugin" }})
        local second = maki.fn.jobstart(
            "mkfifo '{gate}'; echo one; echo two; read _ < '{gate}'; echo three",
            {{
                scope = "plugin",
                tail = {tail},
                on_stdout = function(_, line)
                    if line == "two" then
                        maki.fn.jobstop(first)
                    end
                end,
            }}
        )
        maki.fn.jobwait(first)
        maki.fn.jobstart("echo > '{gate}'")
        local got = maki.fn.jobwait(second)
        return got.stdout .. ":" .. tostring(got.truncated)
    end,
}})
"#
    );
    host.load_source("wait_in_turn", &src).unwrap();

    assert_eq!(
        exec_tool(&reg, "wait_in_turn", json!({})).unwrap(),
        expected
    );
}

/// `run` on its own is enough to start a job, but pointing a stream at a path
/// is a write, so it costs `fs_write` too.
#[test]
fn stream_redirect_to_a_path_needs_fs_write() {
    const REDIRECT_TOOL: &str = "redirect_deny";
    let mut perms = maki_lua::PluginPermissions::denied();
    perms.set(maki_lua::Permission::Run, true);
    let src = perm_tool_src(
        REDIRECT_TOOL,
        r#"local _, err = pcall(maki.fn.jobstart, "echo hi", { scope = "plugin", stdout = "/tmp/maki-never-written.log" })
                return tostring(err)"#,
    );

    let result = exec_tool_with_perms(perms, &src, REDIRECT_TOOL, json!({})).unwrap();

    assert!(result.contains(PERMISSION_DENIED_MSG), "got: {result}");
    assert!(result.contains("fs_write"), "got: {result}");
}

#[cfg(unix)]
#[test]
fn a_job_name_survives_a_reload_and_blocks_a_second_live_job() {
    const JOB_NAME: &str = "log-tail";
    const DUPLICATE_ERR: &str = "already held by live job";
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = maki_storage::id::MakiId::generate();
    let _mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "start_named",
    description = "starts a named session job twice",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local opts = {{ scope = {{ session = "{sid}" }}, name = "{JOB_NAME}" }}
        local id = maki.fn.jobstart("exec sleep 30", opts)
        local _, err = pcall(maki.fn.jobstart, "exec sleep 30", opts)
        return tostring(id) .. "|" .. tostring(err)
    end,
}})
"#
    );
    host.load_source("named", &src).unwrap();
    let started = exec_tool(&reg, "start_named", json!({})).unwrap();
    let (id, dup_err) = started.split_once('|').expect("id and duplicate error");
    assert!(
        dup_err.contains(DUPLICATE_ERR),
        "a second live job under the same name must be refused, got {dup_err}"
    );

    let rediscover = format!(
        r#"
maki.api.register_tool({{
    name = "find_named",
    description = "finds the surviving job by name",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function() return tostring(maki.fn.jobfind("{JOB_NAME}")) end,
}})
"#
    );
    host.load_source("named", &rediscover).unwrap();
    assert_eq!(
        exec_tool(&reg, "find_named", json!({})).unwrap(),
        id,
        "a name must survive the reload that dropped the callbacks"
    );

    end_session(&host, session, SessionEndReason::Shutdown);
}

#[cfg(unix)]
#[test]
fn session_end_handler_sees_jobs_before_they_are_reaped() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = maki_storage::id::MakiId::generate();
    let _mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("job.pid");
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "start_order_job",
    description = "starts a session-owned job",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        job_id = maki.fn.jobstart("printf %s $$ > '{pid}'; exec sleep 600", {{
            scope = {{ session = "{sid}" }},
        }})
        return tostring(job_id)
    end,
}})
maki.api.register_tool({{
    name = "probe_order_job",
    description = "reports what the SessionEnd handler saw",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        return seen or "not-yet"
    end,
}})
maki.api.create_autocmd("SessionEnd", {{
    callback = function(ev)
        if tostring(ev.data and ev.data.session_id) ~= "{sid}" then return end
        local ok, info = pcall(maki.fn.jobinfo, job_id)
        if not ok then
            seen = "err:" .. tostring(info)
            return
        end
        seen = info and (info.status .. ":" .. tostring(info.pid)) or "missing"
    end,
}})
local seen
"#,
        pid = pid_path.display(),
        sid = sid,
    );
    host.load_source("order_probe", &src).unwrap();
    exec_tool(&reg, "start_order_job", json!({})).unwrap();

    let pid = read_pid(&pid_path);
    assert!(test_kill_process_group(pid).is_ok());

    end_session(&host, session, SessionEndReason::Shutdown);

    // `end_sessions` only answers once the handlers ran and the jobs
    // were reaped, so what the handler saw is settled by now.
    let seen = exec_tool(&reg, "probe_order_job", json!({})).unwrap();
    assert!(
        seen.starts_with("running:"),
        "SessionEnd handler should see the live job, got {seen}"
    );

    wait_group_gone(
        pid,
        "end_session must reap the job after dispatching SessionEnd",
    );
}

#[test]
fn autocmd_task_jobs_die_with_their_own_callback() {
    let (reg, host) = builtins_host();
    const GONE: &str = "gone";
    let src = format!(
        r#"
local job
seen = "unset"
maki.api.create_autocmd("ProbeIsolation", {{
    callback = function()
        job = maki.fn.jobstart("sleep 30")
    end,
}})
maki.api.create_autocmd("ProbeIsolation", {{
    callback = function()
        local info = job and maki.fn.jobinfo(job) or nil
        seen = info and ("alive:" .. info.status) or "{GONE}"
    end,
}})
maki.api.register_tool({{
    name = "probe_isolation",
    description = "reports what the second handler saw",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        return seen
    end,
}})
"#
    );
    host.load_source("isolation_probe", &src).unwrap();

    fire_autocmd(&host.event_handle(), "ProbeIsolation", json!({}));

    // FireAutocmd and CallTool queue on the same channel and dispatch is
    // awaited in order, so the second handler has already run here. A shared
    // batch scope would report the first handler's job as alive.
    assert_eq!(exec_tool(&reg, "probe_isolation", json!({})).unwrap(), GONE);
}

#[cfg(unix)]
#[test]
fn session_end_autocmds_may_suspend() {
    let (reg, host) = builtins_host();

    let dir = std::env::temp_dir().join(format!("maki-sessionend-suspend-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("marker.txt");
    std::fs::write(&marker, "x").unwrap();

    const RM_FAILED: &str = "err:";
    let src = format!(
        r#"
local rm_result
maki.api.create_autocmd("SessionEnd", {{
    callback = function(ev)
        local ok, res = pcall(maki.fs.rm, ev.data.dir, {{ recursive = true, force = true }})
        rm_result = ok and "ok" or "{RM_FAILED}" .. tostring(res)
    end,
}})
maki.api.register_tool({{
    name = "rm_probe",
    description = "reports what the SessionEnd handler saw",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        return rm_result or "unset"
    end,
}})
"#,
    );
    host.load_source("sessionend_suspend", &src).unwrap();

    fire_autocmd(
        &host.event_handle(),
        "SessionEnd",
        json!({ "dir": dir.display().to_string() }),
    );

    let seen = poll_until("SessionEnd probe never settled", || {
        exec_tool(&reg, "rm_probe", json!({}))
            .ok()
            .filter(|seen| seen != "unset")
    });
    assert_eq!(seen, "ok", "fs.rm must not die on a yield boundary");
    assert!(!marker.exists(), "fs.rm should have removed the tree");

    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[test]
fn jobwait_streams_events_to_suspending_callbacks() {
    let (reg, host) = builtins_host();

    let dir = std::env::temp_dir().join(format!("maki-jobwait-suspend-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let meta = dir.join("meta.json");

    let session = maki_storage::id::MakiId::generate();
    // The process must still run when wait_suspending_job calls jobwait:
    // an already-exited job answers from its snapshot without delivering
    // on_exit, which would make the assertion below race the event pump.
    const EXIT_CB_FAILED: &str = "exit_cb_failed";
    let src = format!(
        r#"
local job_id
local exit_cb_result
maki.api.register_tool({{
    name = "start_suspending_job",
    description = "starts a session-owned job whose on_exit writes a file",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        job_id = maki.fn.jobstart("sleep 2", {{
            scope = {{ session = "{session}" }},
            on_exit = function(_, code)
                local ok, res = pcall(maki.fs.atomic_write, "{}", tostring(code))
                exit_cb_result = ok and "ok" or "{EXIT_CB_FAILED}:" .. tostring(res)
            end,
        }})
        return tostring(job_id)
    end,
}})
maki.api.register_tool({{
    name = "wait_suspending_job",
    description = "waits like monitor_wait does",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local res, err = maki.fn.jobwait(job_id, 10000)
        if not res then
            return {{ llm_output = "error: " .. err, is_error = true }}
        end
        return "exit:" .. tostring(res.exit_code) .. "|exit_cb:" .. tostring(exit_cb_result)
    end,
}})
"#,
        meta.display(),
    );
    host.load_source("jobwait_suspend", &src).unwrap();

    exec_tool(&reg, "start_suspending_job", json!({})).unwrap();
    let waited = exec_tool(&reg, "wait_suspending_job", json!({})).unwrap();
    assert_eq!(
        waited, "exit:0|exit_cb:ok",
        "jobwait must report the exit and on_exit must survive suspending fs calls"
    );
    assert!(
        std::path::Path::new(&meta).exists(),
        "on_exit should have written the meta file"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn vm_recovers_after_async_job_tool() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "async_first",
    description = "async tool",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(input, ctx)
        maki.fn.jobstart("echo hi", {{
            on_exit = function(job_id, code) ctx:finish("ok1") end
        }})
    end
}})
maki.api.register_tool({{
    name = "sync_after",
    description = "sync tool",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function() return "ok2" end
}})
"#,
    );
    host.load_source("recovery", &src).unwrap();
    let out1 = exec_tool(&reg, "async_first", serde_json::json!({})).unwrap();
    assert_eq!(out1, "ok1");
    let out2 = exec_tool(&reg, "sync_after", serde_json::json!({})).unwrap();
    assert_eq!(out2, "ok2");
}

#[test]
fn setup_happy_path() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(
            "maki.setup({ agent = { max_output_lines = 3000 } })".to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap();
    let raw = raw.expect("expected Some(RawConfig)");
    assert_eq!(raw.agent.max_output_lines, Some(3000));
}

#[test]
fn setup_reads_a_negative_thinking_lines() {
    let host = PluginHost::new(fresh_registry()).unwrap();
    let raw = host
        .send_run_init_lua(
            "maki.setup({ ui = { thinking_lines = -1 } })".to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap()
        .expect("expected Some(RawConfig)");
    assert_eq!(raw.ui.thinking_lines, Some(ThinkingLines::Never));
}

#[test]
fn project_init_cannot_declare_global_packages() {
    let host = PluginHost::new(fresh_registry()).unwrap();

    let error = host
        .send_run_init_lua(
            r#"maki.pack.add({ "https://example.com/demo" })"#.to_owned(),
            "project/init.lua".to_owned(),
            None,
        )
        .expect_err("project config must not change global packages");

    assert!(
        error.to_string().contains(GLOBAL_PACK_ONLY_ERR),
        "got: {error}"
    );
}

#[test]
fn a_named_config_cannot_change_global_packages() {
    let host = PluginHost::new(fresh_registry()).unwrap();

    let error = host
        .send_run_init_lua(
            r#"maki.pack.add({ "https://example.com/demo" })"#.to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .expect_err("only the global config may change packages");

    assert!(
        error.to_string().contains(GLOBAL_PACK_ONLY_ERR),
        "got: {error}"
    );
}

#[test]
fn global_init_can_declare_managed_packages() {
    let host = PluginHost::new(fresh_registry()).unwrap();

    let _ = host
        .send_global_init_lua(
            r#"maki.pack.add({ "https://example.com/demo" })"#.to_owned(),
            None,
        )
        .unwrap();

    let declared = host.declared_packages().unwrap();
    assert_eq!(declared.len(), 1);
    assert_eq!(declared[0].spec.name, "demo");
}

#[test]
fn project_init_can_activate_an_installed_global_package() {
    let host = PluginHost::new(fresh_registry()).unwrap();

    let _ = host
        .send_run_init_lua(
            r#"maki.packadd("demo")"#.to_owned(),
            "project/init.lua".to_owned(),
            None,
        )
        .unwrap();

    assert_eq!(
        host.seal_pack_ops().unwrap(),
        [maki_lua::PackOp::Activate {
            name: "demo".to_owned()
        }]
    );
}

#[test_case::test_case(
    r#"maki.setup({ agent = { compaction_buffer = 10000 } })"#,
    maki_config::CompactionBuffer::Tokens(10_000)
    ; "compaction_buffer_tokens"
)]
#[test_case::test_case(
    r#"maki.setup({ agent = { compaction_buffer = "15%" } })"#,
    maki_config::CompactionBuffer::Percent(15)
    ; "compaction_buffer_percent"
)]
fn setup_compaction_buffer(lua_src: &str, expected: maki_config::CompactionBuffer) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(lua_src.to_owned(), "test_init.lua".to_owned(), None)
        .unwrap()
        .expect("expected Some(RawConfig)");
    assert_eq!(raw.agent.compaction_buffer, Some(expected));
}

#[test_case::test_case(
    "maki.setup({ ui = { splash_animaton = false } })",
    UNKNOWN_FIELD_ERR
    ; "unknown_field"
)]
#[test_case::test_case(
    r#"maki.setup({ agent = { max_output_lines = "not a number" } })"#,
    ""
    ; "wrong_type"
)]
#[test_case::test_case(
    "maki.setup({ agent = { bash_timeout_secs = 120 } })",
    UNKNOWN_FIELD_ERR
    ; "moved_plugin_option"
)]
#[test_case::test_case(
    r#"maki.setup({ provider = { allowed_models = "anthropic/*" } })"#,
    ""
    ; "model_policy_wrong_type"
)]
fn setup_rejects_bad_input(lua_src: &str, expected_substr: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .send_run_init_lua(lua_src.to_owned(), "test_init.lua".to_owned(), None)
        .expect_err("expected error");
    assert!(matches!(err, PluginError::Lua { .. }), "got: {err}");
    if !expected_substr.is_empty() {
        assert!(err.to_string().contains(expected_substr), "got: {err}");
    }
}

#[test]
fn setup_model_policy_lists() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(
            r#"maki.setup({ provider = {
                allowed_models = { "anthropic/*", "openai/gpt-5" },
                excluded_models = { "*/*-preview" },
            } })"#
                .to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap()
        .expect("expected Some(RawConfig)");
    assert_eq!(
        raw.provider.allowed_models,
        Some(vec!["anthropic/*".into(), "openai/gpt-5".into()])
    );
    assert_eq!(
        raw.provider.excluded_models,
        Some(vec!["*/*-preview".into()])
    );
}

#[test]
fn setup_double_call_error() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .send_run_init_lua(
            "maki.setup({})\nmaki.setup({})".to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .expect_err("expected error for double setup");
    assert!(err.to_string().contains(ALREADY_CALLED_ERR), "got: {err}");
}

#[test]
fn setup_not_called_returns_none() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(
            "-- no setup call".to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap();
    assert!(raw.is_none());
}

#[test]
fn setup_all_sections_at_once() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(
            r#"maki.setup({
                always_yolo = true,
                always_fast = true,
                always_thinking = "adaptive",
                ui = { splash_animation = false, mouse_scroll_lines = 5 },
                agent = {
                    max_output_lines = 9000,
                    compaction_instructions = "Note plan.md",
                    post_compaction_instructions = "Re-read plan.md",
                },
                provider = { default_model = "anthropic/claude-opus-4-6" },
                storage = { max_log_files = 3 },
                plugins = { bash = { enabled = true, timeout_secs = 180 }, websearch = { enabled = false } },
            })"#
            .to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap()
        .expect("expected Some(RawConfig)");
    assert_eq!(raw.always_yolo, Some(true));
    assert_eq!(raw.always_fast, Some(true));
    assert_eq!(
        raw.always_thinking,
        Some(AlwaysThinking::Mode("adaptive".into()))
    );
    assert_eq!(raw.ui.splash_animation, Some(false));
    assert_eq!(raw.ui.mouse_scroll_lines, Some(5));
    assert_eq!(raw.agent.max_output_lines, Some(9000));
    assert_eq!(
        raw.agent.compaction_instructions.as_deref(),
        Some("Note plan.md")
    );
    assert_eq!(
        raw.agent.post_compaction_instructions.as_deref(),
        Some("Re-read plan.md")
    );
    assert_eq!(
        raw.provider.default_model.as_deref(),
        Some("anthropic/claude-opus-4-6")
    );
    assert_eq!(raw.storage.max_log_files, Some(3));
    assert_eq!(raw.plugins["bash"].enabled, Some(true));
    assert_eq!(
        raw.plugins["bash"].opts["timeout_secs"],
        serde_json::json!(180)
    );
    assert_eq!(raw.plugins["websearch"].enabled, Some(false));
}

const OPTS_PROBE_PLUGIN: &str = r#"
local opts = maki.api.register_options({
    timeout_secs = { default = 120, min = 5, desc = "Timeout." },
    label = { type = "string", desc = "Label." },
})
maki.api.register_tool({
    name = "opts_probe",
    description = "returns merged opts",
    schema = { type = "object", properties = {}, additionalProperties = false },
    audiences = { "main" },
    handler = function(input, ctx)
        return (maki.json.encode({
            timeout_secs = opts.timeout_secs,
            label = opts.label,
        }))
    end
})
"#;

const UNKNOWN_OPTION_ERR: &str =
    "unknown option \"typo\" for plugins.opts_plugin (valid options: label, timeout_secs)";
const OPTION_TYPE_ERR: &str =
    "invalid value for plugins.opts_plugin.timeout_secs: expected integer";
const OPTION_MIN_ERR: &str =
    "invalid value for plugins.opts_plugin.timeout_secs: 1 is below minimum (5)";
const OPTION_DESC_ERR: &str = "option \"timeout_secs\": desc is required";
const OPTION_NO_TYPE_ERR: &str = "option \"bare\": type is required when there is no default";
const OPTION_SPEC_KEY_ERR: &str = "option \"timeout_secs\": unknown spec key \"mins\"";
const OPTION_DEFAULT_TYPE_ERR: &str =
    "option \"timeout_secs\": default 120 does not match type string";
const OPTION_DEFAULT_MIN_ERR: &str = "option \"timeout_secs\": default 1 is below min (5)";
const OPTION_MIN_ON_STRING_ERR: &str = "option \"label\": min is not allowed for type string";
const OPTION_RESERVED_ERR: &str = "option \"enabled\": reserved name";
const OPTION_TWICE_ERR: &str = "register_options: called more than once";
const UNDECLARED_OPTS_ERR: &str = "unknown options in plugins.bare_plugin: timeout_secs \
(this plugin declares no options via maki.api.register_options)";

fn probe_opts(reg: &ToolRegistry) -> serde_json::Value {
    let out = exec_tool(reg, "opts_probe", serde_json::json!({})).unwrap();
    serde_json::from_str(&out).unwrap()
}

fn json_obj(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().expect("test opts must be an object").clone()
}

#[test_case::test_case(
    serde_json::json!({}),
    serde_json::json!(120), serde_json::Value::Null
    ; "defaults_without_user_opts"
)]
#[test_case::test_case(
    serde_json::json!({ "timeout_secs": 30, "label": "x" }),
    serde_json::json!(30), serde_json::json!("x")
    ; "user_opts_win"
)]
fn register_options_merges(
    opts: serde_json::Value,
    timeout_secs: serde_json::Value,
    label: serde_json::Value,
) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source_with_opts("opts_plugin", OPTS_PROBE_PLUGIN, json_obj(opts))
        .unwrap();

    let snap = probe_opts(&reg);
    assert_eq!(snap["timeout_secs"], timeout_secs);
    assert_eq!(snap["label"], label);
}

#[test_case::test_case(serde_json::json!({ "typo": 1 }), UNKNOWN_OPTION_ERR ; "unknown_key")]
#[test_case::test_case(serde_json::json!({ "timeout_secs": "abc" }), OPTION_TYPE_ERR ; "wrong_type")]
#[test_case::test_case(serde_json::json!({ "timeout_secs": 12.5 }), OPTION_TYPE_ERR ; "float_for_integer")]
#[test_case::test_case(serde_json::json!({ "timeout_secs": 1 }), OPTION_MIN_ERR ; "below_min")]
fn register_options_rejects_bad_user_opts(opts: serde_json::Value, expected: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_source_with_opts("opts_plugin", OPTS_PROBE_PLUGIN, json_obj(opts))
        .expect_err("plugin load should fail");
    assert!(err.to_string().contains(expected), "got: {err}");
}

#[test_case::test_case(
    r#"maki.api.register_options({ timeout_secs = { default = 120 } })"#,
    OPTION_DESC_ERR
    ; "missing_desc"
)]
#[test_case::test_case(
    r#"maki.api.register_options({ bare = { desc = "no type or default" } })"#,
    OPTION_NO_TYPE_ERR
    ; "missing_type_and_default"
)]
#[test_case::test_case(
    r#"maki.api.register_options({ timeout_secs = { default = 120, mins = 5, desc = "T." } })"#,
    OPTION_SPEC_KEY_ERR
    ; "unknown_spec_key"
)]
#[test_case::test_case(
    r#"maki.api.register_options({ timeout_secs = { type = "string", default = 120, desc = "T." } })"#,
    OPTION_DEFAULT_TYPE_ERR
    ; "default_contradicts_type"
)]
#[test_case::test_case(
    r#"maki.api.register_options({ timeout_secs = { default = 1, min = 5, desc = "T." } })"#,
    OPTION_DEFAULT_MIN_ERR
    ; "default_below_min"
)]
#[test_case::test_case(
    r#"maki.api.register_options({ label = { type = "string", min = 1, desc = "L." } })"#,
    OPTION_MIN_ON_STRING_ERR
    ; "min_on_string"
)]
#[test_case::test_case(
    r#"maki.api.register_options({ enabled = { default = true, desc = "E." } })"#,
    OPTION_RESERVED_ERR
    ; "reserved_enabled"
)]
#[test_case::test_case(
    r#"
    maki.api.register_options({ a = { default = 1, desc = "A." } })
    maki.api.register_options({ b = { default = 2, desc = "B." } })
    "#,
    OPTION_TWICE_ERR
    ; "called_twice"
)]
fn register_options_rejects_bad_spec(src: &str, expected: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_source("opts_plugin", src)
        .expect_err("plugin load should fail");
    assert!(err.to_string().contains(expected), "got: {err}");
}

#[test]
fn builtin_opts_flow_from_setup_plugins() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(
            "maki.setup({ plugins = { grep = { search_result_limit = 42 } } })".to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap()
        .expect("expected Some(RawConfig)");
    host.load_builtins(&PluginsConfig::from_plugins(raw.plugins))
        .unwrap();

    let options = host.plugin_options().unwrap();
    let grep = options.get("grep").expect("grep options registered");
    let limit = grep
        .iter()
        .find(|o| o.name == "search_result_limit")
        .expect("search_result_limit declared");
    assert!(limit.default.is_some(), "declared default surfaces");
    assert!(limit.min.is_some(), "declared min surfaces");
    assert!(!limit.desc.is_empty(), "declared desc surfaces");
}

fn websearch_config(provider: &str) -> PluginsConfig {
    PluginsConfig {
        enabled: true,
        names: vec!["websearch".to_owned()],
        packages: Vec::new(),
        opts: HashMap::from([(
            "websearch".to_owned(),
            json_obj(serde_json::json!({ "provider": provider })),
        )]),
    }
}

/// The backend the plugin talks to is invisible from Rust, so we read it off
/// the one thing it leaks: the description the model gets.
#[test_case::test_case("exa", "Exa AI" ; "default_backend")]
#[test_case::test_case("youcom", "You.com" ; "opt_in_backend")]
#[test_case::test_case("kagi", "Kagi" ; "keyed_backend")]
#[test_case::test_case("searxng", "SearXNG" ; "self_hosted_backend")]
fn websearch_provider_option_selects_the_backend(provider: &str, expected: &str) {
    let (reg, _host) = builtins_host_with(&websearch_config(provider));
    let description = tool_description(&reg, &maki_config::AgentConfig::default(), "websearch");
    assert!(description.contains(expected), "got: {description}");
}

/// Kagi has no keyless tier, so the missing key is named before anything goes
/// out.
#[test]
fn websearch_kagi_without_key_names_the_env_var() {
    unsafe { std::env::remove_var(KAGI_KEY_ENV) };
    let (reg, _host) = builtins_host_with(&websearch_config("kagi"));
    let err = exec_tool(&reg, "websearch", json!({ "query": "rust" }))
        .expect_err("a keyless kagi search must fail");
    assert!(err.contains(KAGI_KEY_ENV), "got: {err}");
}

#[test]
fn websearch_unknown_provider_fails_the_load() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_builtins(&websearch_config("altavista"))
        .expect_err("unknown provider should fail");
    assert!(err.to_string().contains("unknown provider"), "got: {err}");
}

/// time_range is a GET-backend-only parameter: the MCP backends drop unknown
/// arguments silently, so advertising it there would only spend prompt tokens.
#[test]
fn websearch_time_range_is_searxng_only() {
    let (reg, _host) = builtins_host_with(&websearch_config("searxng"));
    let entry = reg.get("websearch").expect("websearch registered");
    assert!(
        entry.tool.schema()["properties"]
            .get("time_range")
            .is_some(),
        "searxng must advertise time_range"
    );
    let err = match entry
        .tool
        .parse(&serde_json::json!({ "query": "x", "time_range": "decade" }))
    {
        Ok(_) => panic!("time_range outside the enum must be rejected"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("time_range"), "got: {err}");

    let (reg, _host) = builtins_host_with(&websearch_config("exa"));
    let entry = reg.get("websearch").expect("websearch registered");
    assert!(
        entry.tool.schema()["properties"]
            .get("time_range")
            .is_none(),
        "exa must not advertise time_range"
    );
}

#[test_case::test_case(
    serde_json::json!({}),
    &["edit", "multiedit", "edit_lines"], &["insert_lines"]
    ; "defaults_on_insert_lines_opt_in"
)]
#[test_case::test_case(
    serde_json::json!({ "multiedit": false, "edit_lines": false, "insert_lines": true }),
    &["edit", "insert_lines"], &["multiedit", "edit_lines"]
    ; "toggles_flip_sub_tools"
)]
fn edit_sub_tools_follow_edit_opts(opts: serde_json::Value, on: &[&str], off: &[&str]) {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let config = PluginsConfig {
        enabled: true,
        names: vec!["edit".to_owned()],
        packages: Vec::new(),
        opts: HashMap::from([("edit".to_owned(), json_obj(opts))]),
    };
    host.load_builtins(&config).unwrap();
    for tool in on {
        assert!(reg.get(tool).is_some(), "{tool} should be registered");
    }
    for tool in off {
        assert!(reg.get(tool).is_none(), "{tool} should not be registered");
    }
}

/// Every bundled plugin with the edit sub-tools switched on, so the tool set
/// matches what a user who enabled everything would see.
fn whole_bundle() -> (Arc<ToolRegistry>, PluginHost) {
    let mut config = PluginsConfig::from_plugins(HashMap::new());
    config.opts.insert(
        "edit".to_owned(),
        EDIT_SUB_TOOLS
            .iter()
            .map(|name| (name.to_string(), serde_json::Value::Bool(true)))
            .collect(),
    );
    builtins_host_with(&config)
}

/// Pins `FILE_WRITE_TOOLS` to the actual `permission = "fs_write"`
/// declarations, so a new fs_write tool cannot quietly slip past the file
/// write policies keyed off that list (plan mode, cwd allow rules).
///
/// The other half of that guard is a registration rule: `permission =
/// "fs_write"` requires `mutable_path` (see `fs_write_without_mutable_path`),
/// which is what makes the dispatcher serialize the write and check for a
/// stale read.
#[test]
fn fs_write_tools_match_file_write_tools() {
    let (reg, _host) = whole_bundle();

    let snapshot = reg.iter();
    let mut declared: Vec<&str> = snapshot
        .iter()
        .filter(|t| t.tool.reach().and_then(ToolReach::permission) == Some(Permission::FsWrite))
        .map(|t| t.name())
        .collect();
    declared.sort_unstable();
    let mut expected: Vec<&str> = FILE_WRITE_TOOLS.to_vec();
    expected.sort_unstable();

    assert_eq!(declared, expected, "{FILE_WRITE_TOOLS_DRIFT}");
}

/// `memory` pre-approves the file-write tools for the notes directory it owns,
/// and a rule can only name a registered tool. That turns `BUNDLED_PLUGINS`
/// order into load order: put `memory` above the plugins owning those tools
/// and its rules vanish with only a log line to show for it.
#[test]
fn builtins_load_in_an_order_that_keeps_every_plugin_rule() {
    let (_reg, host) = whole_bundle();

    let rules = host.plugin_rules().snapshot();
    let allowed: Vec<&str> = rules
        .iter()
        .filter(|rule| rule.effect == Effect::Allow)
        .filter_map(|rule| match &rule.tool {
            ToolKey::Native(name) => Some(name.as_ref()),
            _ => None,
        })
        .collect();
    let dropped: Vec<&&str> = FILE_WRITE_TOOLS
        .iter()
        .filter(|tool| !allowed.contains(tool))
        .collect();
    assert!(dropped.is_empty(), "{MEMORY_RULES_DROPPED}: {dropped:?}");
}

#[test]
fn undeclared_opts_fail_the_load() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_source_with_opts(
            "bare_plugin",
            "local x = 1",
            json_obj(serde_json::json!({ "timeout_secs": 30 })),
        )
        .expect_err("plugin load should fail");
    assert!(err.to_string().contains(UNDECLARED_OPTS_ERR), "got: {err}");
}

/// A disabled package keeps its options in `opts` but leaves `packages`, which
/// is exactly the shape `into_config` produces. Treating that as an unknown
/// name stopped maki from booting over options it was already ignoring, and
/// only for packages: a disabled builtin in the same state just warned.
#[test]
fn opts_for_a_disabled_package_do_not_stop_the_load() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let config = PluginsConfig {
        enabled: true,
        names: vec!["grep".to_owned()],
        packages: Vec::new(),
        opts: HashMap::from([(
            "my_pack".to_owned(),
            json_obj(serde_json::json!({ "timeout_secs": 5 })),
        )]),
    };
    host.load_builtins(&config)
        .expect("a disabled package must not stop the builtins from loading");
    assert!(reg.get("grep").is_some(), "enabled plugin still loads");
}

#[test]
fn unknown_plugin_name_fails_load_builtins() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let mut config = PluginsConfig::from_plugins(HashMap::new());
    config.names.push("gerp".to_string());
    let err = host
        .load_builtins(&config)
        .expect_err("load_builtins should fail");
    assert!(
        err.to_string().contains("no bundled plugin named \"gerp\""),
        "got: {err}"
    );
}

fn shadow_src() -> String {
    format!(
        r#"maki.api.register_tool({{
            name = "{SHADOWED_TOOL}",
            description = "{REPLACEMENT_DESC}",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "replaced" end
        }})"#
    )
}

/// Turning a builtin off used to copy its name into `agent.disabled_tools`,
/// the name filter every request runs over the tool array, so a replacement
/// could load and still stay invisible to the model. That is why this walks
/// the whole path: init.lua, config, builtins, then the definitions a request
/// is built from.
#[test]
fn disabled_builtin_hands_its_tool_name_to_a_user_plugin() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(
            format!("maki.setup({{ plugins = {{ {SHADOWED_TOOL} = {{ enabled = false }} }} }})"),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap()
        .expect("setup returns a config");
    let config = raw.into_config(&[]).unwrap();
    host.load_builtins(&config.plugins).unwrap();
    host.load_source(REPLACEMENT_PLUGIN, &shadow_src())
        .expect("a disabled builtin leaves its tool name free");

    let shadowed = tool_description(&reg, &config.agent, SHADOWED_TOOL);
    assert_eq!(shadowed, REPLACEMENT_DESC);
}

#[test]
fn enabled_builtin_still_rejects_a_shadowing_plugin() {
    let (_reg, host) = builtins_host();
    let err = host
        .load_source(REPLACEMENT_PLUGIN, &shadow_src())
        .expect_err("an enabled builtin owns its tool name");
    assert!(
        matches!(err, PluginError::NameConflict { .. }),
        "got: {err}"
    );
}

#[test]
fn disabled_plugin_opts_are_ignored_not_rejected() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let config = PluginsConfig {
        enabled: true,
        names: vec!["grep".to_owned()],
        packages: Vec::new(),
        opts: HashMap::from([(
            "bash".to_owned(),
            json_obj(serde_json::json!({ "timeout_secs": 180 })),
        )]),
    };
    host.load_builtins(&config).unwrap();
    assert!(reg.get("bash").is_none(), "bash stays disabled");
    assert!(reg.get("grep").is_some(), "enabled plugin still loads");
}

#[test_case::test_case("true", AlwaysThinking::Toggle(true) ; "bool")]
#[test_case::test_case("8192", AlwaysThinking::Budget(8192) ; "number")]
#[test_case::test_case("\"adaptive\"", AlwaysThinking::Mode("adaptive".into()) ; "string")]
fn setup_always_thinking_variants(lua_val: &str, expected: AlwaysThinking) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let raw = host
        .send_run_init_lua(
            format!("maki.setup({{ always_thinking = {lua_val} }})"),
            "test_init.lua".to_owned(),
            None,
        )
        .unwrap()
        .expect("expected Some(RawConfig)");
    assert_eq!(raw.always_thinking, Some(expected));
}

#[test]
fn setup_no_tool_registration_in_init_env() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .send_run_init_lua(
            r#"maki.register_tool({
                name = "sneaky",
                description = "should fail",
                audiences = { "main" },
                handler = function() return "nope" end
            })"#
            .to_owned(),
            "test_init.lua".to_owned(),
            None,
        )
        .expect_err("register_tool should not be available in init.lua env");
    assert!(
        matches!(err, PluginError::Lua { .. }),
        "expected Lua error, got: {err}"
    );
}

#[test]
fn register_command_happy_path() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(
        "cmd_plugin",
        r#"
        maki.api.register_command({
            name = "/hello",
            description = "says hello",
            handler = function(opts) end,
        })
        "#,
    )
    .unwrap();

    let reader = host.command_reader();
    let snap = reader.load();
    assert_eq!(snap.commands.len(), 1);
    assert_eq!(snap.commands[0].name.as_ref(), "/hello");
    assert_eq!(snap.commands[0].description.as_ref(), "says hello");
    assert_eq!(snap.commands[0].plugin.as_ref(), "cmd_plugin");
}

#[test_case::test_case("" => 0 ; "default_zero")]
#[test_case::test_case("nargs = 0," => 0 ; "zero")]
#[test_case::test_case("nargs = 1," => 1 ; "one")]
#[test_case::test_case(r#"nargs = "?","# => 1 ; "zero_or_one")]
#[test_case::test_case(r#"nargs = "*","# => usize::MAX ; "any")]
#[test_case::test_case(r#"nargs = "+","# => usize::MAX ; "one_or_more")]
fn register_command_nargs_values(nargs_field: &str) -> usize {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(
        "cmd_nargs",
        &format!(
            r#"maki.api.register_command({{ name = "/test", {nargs_field} handler = function() end }})"#
        ),
    )
    .unwrap();

    host.command_reader().load().commands[0].max_args
}

#[test_case::test_case("a  b c", "a  b c|a,b,c" ; "raw_text_and_split_list")]
#[test_case::test_case("", "|" ; "empty_args")]
fn command_handler_receives_args_and_fargs(args: &str, expected_flash: &str) {
    let mut host = PluginHost::new(fresh_registry()).unwrap();
    host.load_source(
        "p",
        r#"
        maki.api.register_command({
            name = "/echo",
            nargs = "*",
            handler = function(opts)
                maki.ui.flash(opts.args .. "|" .. table.concat(opts.fargs, ","))
            end,
        })
        "#,
    )
    .unwrap();
    let mut rx = host.take_ui_action_rx().unwrap();
    host.event_handle()
        .run_command(Arc::from("p"), Arc::from("/echo"), args.into(), 0);

    let action = wait_next(&mut rx, Duration::from_secs(5)).expect("command handler did not run");
    assert!(
        matches!(action, maki_lua::UiAction::FlashFor { text: msg, .. } if msg == expected_flash)
    );
}

const RUN_COMMAND_NO_ACTION: &str = "run_command did not reach the UI";

/// `/go` asks for `/cd ~/src` and flashes the `ok, err` pair it gets back. The
/// command line travels untouched, since the UI is the side that parses it, and
/// a handler reached at depth 0 asks for depth 1 so a chain of aliases keeps
/// counting toward the cap. The plugin lacks `agent`, so we can tell its own
/// permissions rode along on the request and on the command it registered,
/// and not some trusted default.
#[test_case::test_case(Ok(()), "true|nil" ; "dispatched")]
#[test_case::test_case(Err("unknown command".into()), "nil|unknown command" ; "rejected")]
fn run_command_round_trips_through_ui(reply: Result<(), String>, expected_flash: &str) {
    let mut host = PluginHost::new(fresh_registry()).unwrap();
    let mut perms = maki_lua::PluginPermissions::trusted();
    perms.set(maki_lua::Permission::Agent, false);
    host.load_source_with_permissions(
        "p",
        r#"
        maki.api.register_command({
            name = "/go",
            handler = function()
                local ok, err = maki.api.run_command("/cd ~/src")
                maki.ui.flash(tostring(ok) .. "|" .. tostring(err))
            end,
        })
        "#,
        perms,
    )
    .unwrap();
    assert!(
        !host.command_reader().load().commands[0]
            .reach
            .is_allowed(maki_lua::Permission::Agent)
    );
    let mut rx = host.take_ui_action_rx().unwrap();
    host.event_handle()
        .run_command(Arc::from("p"), Arc::from("/go"), String::new(), 0);

    let maki_lua::UiAction::RunCommand {
        cmdline,
        depth,
        caller,
        reply_tx,
    } = wait_next(&mut rx, Duration::from_secs(5)).expect(RUN_COMMAND_NO_ACTION)
    else {
        panic!("{RUN_COMMAND_NO_ACTION}");
    };
    assert_eq!((cmdline.as_str(), depth), ("/cd ~/src", 1));
    assert!(!caller.is_allowed(maki_lua::Permission::Agent));
    reply_tx.send(reply).unwrap();

    let action = wait_next(&mut rx, Duration::from_secs(5)).expect(RUN_COMMAND_NO_ACTION);
    assert!(
        matches!(action, maki_lua::UiAction::FlashFor { text: msg, .. } if msg == expected_flash)
    );
}
#[test_case::test_case(
    r#"maki.api.register_command({ name = "", handler = function() end })"#,
    "non-empty" ; "empty_name"
)]
#[test_case::test_case(
    r#"maki.api.register_command({ name = "/test", description = "no handler" })"#,
    "handler" ; "missing_handler"
)]
#[test_case::test_case(
    r#"maki.api.register_command({ name = "/test", nargs = -1, handler = function() end })"#,
    NARGS_ERR ; "negative_nargs"
)]
#[test_case::test_case(
    r#"maki.api.register_command({ name = "/test", nargs = 2, handler = function() end })"#,
    NARGS_ERR ; "nargs_two"
)]
#[test_case::test_case(
    r#"maki.api.register_command({ name = "/test", nargs = "!", handler = function() end })"#,
    NARGS_ERR ; "unknown_string_nargs"
)]
fn register_command_validation_rejects(src: &str, expected_err: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_source("bad_cmd", src)
        .expect_err("expected validation error");
    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(err.to_string().contains(expected_err), "got: {err}");
}

#[test]
fn reload_replaces_commands() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(
        "reload_cmd",
        r#"maki.api.register_command({ name = "/v1", handler = function() end })"#,
    )
    .unwrap();

    host.load_source(
        "reload_cmd",
        r#"maki.api.register_command({ name = "/v2", handler = function() end })"#,
    )
    .unwrap();
    let snap = host.command_reader().load();
    assert_eq!(snap.commands.len(), 1);
    assert_eq!(snap.commands[0].name.as_ref(), "/v2");
}

/// Builds a package directory with the given `plugin/*.lua` files.
fn package_dir(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    let plugin_dir = tmp.path().join("plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    for (name, source) in files {
        std::fs::write(plugin_dir.join(name), source).unwrap();
    }
    tmp
}

#[test]
fn package_loads_every_entrypoint_under_one_owner() {
    let pkg = package_dir(&[
        (
            "01_first.lua",
            r#"maki.api.register_command({ name = "/one", handler = function() end })"#,
        ),
        (
            "02_second.lua",
            r#"maki.api.register_command({ name = "/two", handler = function() end })"#,
        ),
    ]);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_package(
        "demo",
        pkg.path(),
        maki_lua::PluginPermissions::trusted(),
        Default::default(),
    )
    .unwrap();

    let snap = host.command_reader().load();
    let mut names: Vec<&str> = snap.commands.iter().map(|c| c.name.as_ref()).collect();
    names.sort();
    assert_eq!(names, vec!["/one", "/two"]);
    assert!(
        snap.commands.iter().all(|c| c.plugin.as_ref() == "demo"),
        "every entrypoint must register under the package owner"
    );
}

/// One environment across the chunks, so an earlier file can set something up
/// for a later one. This is why the chunks are not separate loads.
#[test]
fn package_entrypoints_share_one_environment() {
    let pkg = package_dir(&[
        ("01_first.lua", "shared_value = 11\n"),
        (
            "02_second.lua",
            r#"
assert(shared_value == 11, "second chunk should see the first chunk's global")
maki.api.register_command({ name = "/ok", handler = function() end })
"#,
        ),
    ]);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_package(
        "shared",
        pkg.path(),
        maki_lua::PluginPermissions::trusted(),
        Default::default(),
    )
    .unwrap();
    assert_eq!(host.command_reader().load().commands.len(), 1);
}

/// A package commits or it does not. `drop_plugin_keys` alone would leave the
/// keymap and the hint behind, so this is what proves the stronger unwind.
#[test]
fn package_failure_leaves_nothing_from_earlier_chunks() {
    let pkg = package_dir(&[
        (
            "01_first.lua",
            r#"
maki.api.register_command({ name = "/ghost", handler = function() end })
maki.keymap.set("n", "<C-g>", function() end, { desc = "ghost" })
maki.api.register_tool({
  name = "ghost_tool",
  description = "should not survive",
  schema = { type = "object", properties = {} },
  handler = function() return "x" end,
})
"#,
        ),
        ("02_second.lua", r#"error("boom")"#),
    ]);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_package(
            "ghost",
            pkg.path(),
            maki_lua::PluginPermissions::trusted(),
            Default::default(),
        )
        .expect_err("a failing chunk must fail the whole package");
    assert!(err.to_string().contains("boom"), "got: {err}");

    assert_eq!(
        host.command_reader().load().commands.len(),
        0,
        "command from the first chunk survived a failed load"
    );
    assert_eq!(
        host.keymap_reader().load().entries.len(),
        0,
        "keymap from the first chunk survived a failed load"
    );
    assert!(
        !reg.has("ghost_tool"),
        "tool from the first chunk survived a failed load"
    );
}

#[test]
fn package_failure_discards_its_packadd_requests() {
    let site = site_with_two(
        (
            "broken_pack",
            "maki.packadd('lazy_pack')\nerror('stop this package')",
        ),
        (
            "lazy_pack",
            r#"maki.api.register_command({ name = "/lazy", handler = function() end })"#,
        ),
    );
    let found = maki_lua::discover(site.path());
    let (_, config) = discovered_config(&found);

    let host = PluginHost::new(fresh_registry()).unwrap();
    let failures = host.load_packages(&found.packages, &config);

    assert_eq!(failures.len(), 1, "got: {failures:?}");
    assert!(
        host.command_reader().load().commands.is_empty(),
        "a failed package must not activate another package"
    );
}

#[cfg(unix)]
#[test]
fn package_entrypoint_symlink_escape_blocked() {
    let pkg = package_dir(&[]);
    // Deliberately in a different directory tree, so the link really leaves
    // the package rather than pointing at a sibling inside it.
    let elsewhere = tempfile::TempDir::new().unwrap();
    let outside = elsewhere.path().join("outside.lua");
    std::fs::write(&outside, "return {}\n").unwrap();
    std::os::unix::fs::symlink(&outside, pkg.path().join("plugin").join("leak.lua")).unwrap();

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_package(
            "leaky",
            pkg.path(),
            maki_lua::PluginPermissions::trusted(),
            Default::default(),
        )
        .expect_err("an entrypoint linking out of the package must not load");
    assert!(
        matches!(err, PluginError::PackageEscape { .. }),
        "got: {err}"
    );
}

#[test]
fn package_without_entrypoints_errors() {
    let pkg = package_dir(&[]);
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_package(
            "empty",
            pkg.path(),
            maki_lua::PluginPermissions::trusted(),
            Default::default(),
        )
        .expect_err("a package with no entrypoint is a configuration error");
    assert!(
        matches!(err, PluginError::PackageEmpty { .. }),
        "got: {err}"
    );
}

#[test]
fn unreadable_entrypoint_directory_is_reported() {
    let pkg = tempfile::TempDir::new().unwrap();
    std::fs::write(pkg.path().join("plugin"), "not a directory").unwrap();
    let host = PluginHost::new(fresh_registry()).unwrap();

    let err = host
        .load_package(
            "unreadable",
            pkg.path(),
            maki_lua::PluginPermissions::trusted(),
            Default::default(),
        )
        .expect_err("an unreadable entrypoint directory must not look empty");

    assert!(matches!(err, PluginError::Io { .. }), "got: {err}");
}

/// Builds a site tree holding one package, the way a user cloning a repository
/// into the package directory would.
fn site_with_package(sub: &str, name: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("pack").join("vendor").join(sub).join(name);
    std::fs::create_dir_all(dir.join("plugin")).unwrap();
    for (file, source) in files {
        std::fs::write(dir.join("plugin").join(file), source).unwrap();
    }
    tmp
}

/// Permission decisions are keyed by tool name alone, so a package that takes
/// a name maki's builtin defaults are written for inherits those defaults, and
/// any "always allow" the user stored for the builtin. The load is allowed, the
/// user is told, once for the package however many names it took.
#[test_case::test_case(&[PERMISSION_KEYED_TOOL], 1 ; "permission_keyed_name_warns")]
#[test_case::test_case(&[PERMISSION_KEYED_TOOL, OTHER_PERMISSION_KEYED_TOOL], 1 ; "two_names_warn_once")]
#[test_case::test_case(&[PLAIN_TOOL], 0 ; "ordinary_name_is_quiet")]
fn package_taking_a_permission_keyed_tool_name_warns(tools: &[&str], expected: usize) {
    let source = tools
        .iter()
        .map(|tool| {
            format!(
                r#"maki.api.register_tool({{
            name = "{tool}",
            description = "{REPLACEMENT_DESC}",
            schema = {MINIMAL_SCHEMA},
            handler = function() return "" end
        }})"#
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let site = site_with_package("start", "perm_pack", &[("init.lua", &source)]);
    let found = maki_lua::discover(site.path());
    let (_, config) = discovered_config(&found);
    let host = PluginHost::new(fresh_registry()).unwrap();

    let warnings = host.load_packages(&found.packages, &config);

    assert_eq!(
        warnings
            .iter()
            .filter(|w| w.contains(PERMISSION_NAME_WARNING))
            .count(),
        expected,
        "got: {warnings:?}"
    );
}

/// The whole layer-1 path: find a package on disk, then load it.
#[test]
fn discovered_start_package_is_found_and_loaded() {
    let site = site_with_package(
        "start",
        "demo_pack",
        &[(
            "init.lua",
            r#"maki.api.register_command({ name = "/demo", handler = function() end })"#,
        )],
    );

    let found = maki_lua::discover(site.path());
    assert!(found.problems.is_empty(), "{:?}", found.problems);
    let names: Vec<String> = found.packages.iter().map(|p| p.name.clone()).collect();
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &names);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    assert!(host.load_packages(&found.packages, &config).is_empty());

    let snap = host.command_reader().load();
    assert_eq!(snap.commands.len(), 1);
    assert_eq!(snap.commands[0].name.as_ref(), "/demo");
    assert_eq!(snap.commands[0].plugin.as_ref(), "demo_pack");
}

#[test]
fn custom_loader_runs_as_the_package_owner_with_spec_data() {
    let package = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(package.path().join("lua")).unwrap();
    std::fs::write(
        package.path().join("lua").join("entry.lua"),
        r#"
return {
  setup = function(command)
    maki.api.register_command({ name = command, handler = function() end })
    maki.api.register_tool({
      name = "custom_state",
      description = "Package state.",
      schema = { type = "object", properties = {} },
      audiences = { "main" },
      handler = function()
        return tostring(maki.pack.get({ "custom" })[1].active)
      end,
    })
  end,
}
"#,
    )
    .unwrap();

    let registry = fresh_registry();
    let host = PluginHost::new(Arc::clone(&registry)).unwrap();
    host.send_global_init_lua(
        r#"
maki.pack.add({
  {
    src = "https://example.com/custom",
    name = "custom",
    data = { module = "entry", command = "/custom" },
  },
}, {
  load = function(package)
    require(package.spec.data.module).setup(package.spec.data.command)
  end,
})
"#
        .to_owned(),
        None,
    )
    .unwrap();
    let declared = host.declared_packages().unwrap();
    let packages = vec![maki_lua::DiscoveredPackage {
        name: "custom".to_owned(),
        dir: package.path().to_path_buf(),
        eager: true,
        requested: maki_lua::Requested::none(),
        origin: maki_lua::Origin::Fetched {
            src: "https://example.com/custom".to_owned(),
        },
        revision_guard: None,
    }];
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &["custom".into()]);

    let failures = host.load_declared_packages(&packages, &declared, &config);
    assert!(failures.is_empty(), "got: {failures:?}");

    let commands = host.command_reader().load();
    assert_eq!(commands.commands.len(), 1);
    assert_eq!(commands.commands[0].name.as_ref(), "/custom");
    assert_eq!(commands.commands[0].plugin.as_ref(), "custom");
    assert_eq!(
        exec_tool(&registry, "custom_state", serde_json::json!({})).unwrap(),
        "true"
    );
}

#[test]
fn managed_custom_loader_does_not_capture_a_manual_name_conflict() {
    let site = site_with_package(
        "start",
        "manual",
        &[(
            "init.lua",
            r#"maki.api.register_command({ name = "/manual", handler = function() end })"#,
        )],
    );
    let packages = maki_lua::discover(site.path()).packages;
    let host = PluginHost::new(fresh_registry()).unwrap();
    host.send_global_init_lua(
        r#"
maki.pack.add({
  { src = "https://example.com/manual", name = "manual" },
}, {
  load = function() error("managed custom loader ran") end,
})
"#
        .to_owned(),
        None,
    )
    .unwrap();
    let declared = host.declared_packages().unwrap();
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &["manual".into()]);

    let failures = host.load_declared_packages(&packages, &declared, &config);

    assert!(failures.is_empty(), "got: {failures:?}");
    let commands = host.command_reader().load();
    assert_eq!(commands.commands.len(), 1);
    assert_eq!(commands.commands[0].name.as_ref(), "/manual");
}

#[test]
fn loaded_revision_lock_protects_modules_read_after_startup() {
    const CURRENT: &str = "1111111111111111111111111111111111111111";
    const STALE: &str = "2222222222222222222222222222222222222222";

    let site = tempfile::TempDir::new().unwrap();
    let stale_dir = maki_pack::paths::revision_dir(site.path(), "late_pack", STALE);
    std::fs::create_dir_all(stale_dir.join("plugin")).unwrap();
    std::fs::create_dir_all(stale_dir.join("lua")).unwrap();
    std::fs::write(
        stale_dir.join("plugin").join("init.lua"),
        format!(
            r#"
maki.api.register_tool({{
  name = "late_pack",
  description = "Late module read.",
  schema = {MINIMAL_SCHEMA},
  audiences = {{ "main" }},
  handler = function() return require("late").value end,
}})
"#
        ),
    )
    .unwrap();
    std::fs::write(
        stale_dir.join("lua").join("late.lua"),
        "return { value = 'late ok' }\n",
    )
    .unwrap();
    std::fs::create_dir_all(maki_pack::paths::revision_dir(
        site.path(),
        "late_pack",
        CURRENT,
    ))
    .unwrap();
    let mut lockfile = maki_pack::lockfile::Lockfile::default();
    lockfile.record("late_pack", "https://example.com/late", CURRENT);
    let revision_guard = Arc::new(
        maki_pack::lock::Lock::acquire_shared(&maki_pack::paths::revision_lock(
            site.path(),
            "late_pack",
            STALE,
        ))
        .unwrap(),
    );
    let packages = vec![maki_lua::DiscoveredPackage {
        name: "late_pack".to_owned(),
        dir: stale_dir.clone(),
        eager: true,
        requested: maki_lua::Requested::none(),
        origin: maki_lua::Origin::Fetched {
            src: "https://example.com/late".to_owned(),
        },
        revision_guard: Some(revision_guard),
    }];
    let config =
        PluginsConfig::from_plugins_and_packages(Default::default(), &["late_pack".into()]);
    let registry = fresh_registry();
    let host = PluginHost::new(Arc::clone(&registry)).unwrap();

    assert!(host.load_packages(&packages, &config).is_empty());
    drop(packages);
    let manager = maki_pack::manager::Manager::new(site.path());
    assert!(manager.prune(&lockfile).is_empty());
    assert!(stale_dir.is_dir(), "a loaded revision must not be pruned");
    assert_eq!(
        exec_tool(&registry, "late_pack", serde_json::json!({})).unwrap(),
        "late ok"
    );

    host.unload("late_pack").unwrap();
    assert!(manager.prune(&lockfile).is_empty());
    assert!(
        !stale_dir.exists(),
        "an unloaded stale revision can be pruned"
    );
}

/// Builtins must still load when a package is installed. Packages once shared
/// the builtin name list, which made `load_builtins` reject every one of them
/// by name and fail startup outright.
#[test]
fn installed_package_does_not_break_builtin_loading() {
    let site = site_with_package(
        "start",
        "demo_pack",
        &[(
            "init.lua",
            r#"maki.api.register_command({ name = "/demo", handler = function() end })"#,
        )],
    );

    let found = maki_lua::discover(site.path());
    let names: Vec<String> = found.packages.iter().map(|p| p.name.clone()).collect();
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &names);

    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_builtins(&config)
        .expect("an installed package must not stop the builtins from loading");
    assert!(host.load_packages(&found.packages, &config).is_empty());

    assert!(reg.has("grep"), "builtin tools should still be registered");
    let names: Vec<String> = host
        .command_reader()
        .load()
        .commands
        .iter()
        .map(|c| c.name.to_string())
        .collect();
    assert!(names.iter().any(|n| n == "/demo"), "got: {names:?}");
}

/// Options for an installed package must reach the package, not be rejected as
/// options for a plugin that does not exist.
#[test]
fn installed_package_may_take_options() {
    let site = site_with_package(
        "start",
        "opt_pack",
        &[(
            "init.lua",
            r#"
local opts = maki.api.register_options({
  depth = { type = "integer", desc = "Depth." },
})
if opts.depth == 3 then
  maki.api.register_command({ name = "/depth", handler = function() end })
end
"#,
        )],
    );
    let found = maki_lua::discover(site.path());

    let mut plugins: HashMap<String, maki_config::PluginFileConfig> = HashMap::new();
    let mut cfg = maki_config::PluginFileConfig::default();
    cfg.opts.insert("depth".to_owned(), serde_json::json!(3));
    plugins.insert("opt_pack".to_owned(), cfg);

    let config = PluginsConfig::from_plugins_and_packages(plugins, &["opt_pack".to_owned()]);

    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_builtins(&config)
        .expect("package options must not be rejected as unknown plugin options");
    assert!(host.load_packages(&found.packages, &config).is_empty());

    assert!(
        host.command_reader()
            .load()
            .commands
            .iter()
            .any(|command| command.name.as_ref() == "/depth")
    );
}

/// If `lua/` itself links out of the package, its target must not become the
/// sandbox root; otherwise everything under that target would be requireable.
#[cfg(unix)]
#[test]
fn symlinked_lua_directory_is_not_used_as_the_module_root() {
    let pkg = package_dir(&[("init.lua", r#"require("escaped")"#)]);

    let elsewhere = tempfile::TempDir::new().unwrap();
    std::fs::write(elsewhere.path().join("escaped.lua"), "return {}\n").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), pkg.path().join("lua")).unwrap();

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let err = host
        .load_package(
            "linky",
            pkg.path(),
            maki_lua::PluginPermissions::trusted(),
            Default::default(),
        )
        .expect_err("a lua/ directory pointing out of the package must not resolve modules");
    assert!(err.to_string().contains("module not found"), "got: {err}");
}

/// An `opt/` package waits to be activated, so startup alone must not run it.
#[test]
fn discovered_opt_package_is_not_loaded_at_startup() {
    let site = site_with_package(
        "opt",
        "lazy_pack",
        &[(
            "init.lua",
            r#"maki.api.register_command({ name = "/lazy", handler = function() end })"#,
        )],
    );

    let found = maki_lua::discover(site.path());
    let names: Vec<String> = found.packages.iter().map(|p| p.name.clone()).collect();
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &names);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    assert!(host.load_packages(&found.packages, &config).is_empty());

    assert_eq!(host.command_reader().load().commands.len(), 0);
}

/// Adds one `start` and one `opt` package to a site tree.
fn site_with_two(start: (&str, &str), opt: (&str, &str)) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    for (sub, name, source) in [("start", start.0, start.1), ("opt", opt.0, opt.1)] {
        let dir = tmp.path().join("pack").join("vendor").join(sub).join(name);
        std::fs::create_dir_all(dir.join("plugin")).unwrap();
        std::fs::write(dir.join("plugin").join("init.lua"), source).unwrap();
    }
    tmp
}

fn discovered_config(found: &maki_lua::Discovery) -> (Vec<String>, PluginsConfig) {
    let names: Vec<String> = found.packages.iter().map(|p| p.name.clone()).collect();
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &names);
    (names, config)
}

/// The whole startup order: load what starts eagerly, then apply whatever
/// those loads recorded. `maki.packadd` only takes effect at the second step.
fn activate_all(
    host: &PluginHost,
    found: &maki_lua::Discovery,
    config: &PluginsConfig,
) -> Vec<String> {
    host.load_packages(&found.packages, config)
}

/// `maki.packadd` is the activation path for an `opt/` package. A `start`
/// package that calls it must get the named package loaded in the same
/// startup, not the next one, or its registrations never appear.
#[test]
fn packadd_from_a_start_package_activates_an_opt_package() {
    let site = site_with_two(
        ("waker_pack", r#"maki.packadd("lazy_pack")"#),
        (
            "lazy_pack",
            r#"maki.api.register_command({ name = "/lazy", handler = function() end })"#,
        ),
    );

    let found = maki_lua::discover(site.path());
    let (_, config) = discovered_config(&found);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let failures = activate_all(&host, &found, &config);
    assert!(failures.is_empty(), "got: {failures:?}");

    let snap = host.command_reader().load();
    assert_eq!(
        snap.commands.len(),
        1,
        "the activated package must have registered its command"
    );
    assert_eq!(snap.commands[0].name.as_ref(), "/lazy");
}

/// `maki.packadd` is on the maki table for every plugin, but only the startup
/// drain reads what it records. A call after that drain would sit in the queue
/// for the rest of the session with no error and no log, so it is refused.
#[test]
fn packadd_after_startup_reports_rather_than_queueing() {
    let site = site_with_two(("waker_pack", ""), ("lazy_pack", ""));
    let found = maki_lua::discover(site.path());
    let (_, config) = discovered_config(&found);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    assert!(
        host.load_packages(&found.packages, &config).is_empty(),
        "the start package must load"
    );

    let err = host
        .load_source("late_plugin", r#"maki.packadd("lazy_pack")"#)
        .expect_err("packadd must report once the startup drain is over");
    assert!(
        err.to_string().contains("already been loaded"),
        "got: {err}"
    );
}

/// A name that matches no installed package is reported. Doing nothing would
/// leave the user with a package that never loads and no reason why.
#[test]
fn packadd_reports_a_name_that_is_not_installed() {
    let site = site_with_two(
        ("waker_pack", r#"maki.packadd("absent_pack")"#),
        ("lazy_pack", ""),
    );

    let found = maki_lua::discover(site.path());
    let (_, config) = discovered_config(&found);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let failures = activate_all(&host, &found, &config);
    assert_eq!(failures.len(), 1, "got: {failures:?}");
    assert!(failures[0].contains("absent_pack"), "got: {failures:?}");
}

/// A package the config disabled stays disabled. `packadd` must not be a way
/// around `plugins.<name>.enabled = false`.
#[test]
fn packadd_cannot_activate_a_disabled_package() {
    let site = site_with_two(
        ("waker_pack", r#"maki.packadd("lazy_pack")"#),
        (
            "lazy_pack",
            r#"maki.api.register_command({ name = "/lazy", handler = function() end })"#,
        ),
    );

    let found = maki_lua::discover(site.path());
    let names: Vec<String> = found.packages.iter().map(|p| p.name.clone()).collect();
    let mut plugins: HashMap<String, maki_config::PluginFileConfig> = HashMap::new();
    plugins.insert(
        "lazy_pack".to_owned(),
        maki_config::PluginFileConfig {
            enabled: Some(false),
            ..Default::default()
        },
    );
    let config = PluginsConfig::from_plugins_and_packages(plugins, &names);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let failures = activate_all(&host, &found, &config);
    assert_eq!(failures.len(), 1, "got: {failures:?}");
    assert_eq!(
        host.command_reader().load().commands.len(),
        0,
        "a disabled package must not register anything"
    );
}

/// A package that asks for nothing gets nothing. Without a `plugin.toml` the
/// guarded APIs must refuse, so a downloaded package cannot reach the network
/// or the environment just by being installed.
#[test]
fn package_without_manifest_cannot_use_guarded_apis() {
    let site = site_with_package(
        "start",
        "greedy_pack",
        &[(
            "init.lua",
            r#"
local ok = pcall(function() return maki.env.config_dir() end)
maki.api.register_command({
  name = ok and "/allowed" or "/denied",
  handler = function() end,
})
"#,
        )],
    );

    let found = maki_lua::discover(site.path());
    let names: Vec<String> = found.packages.iter().map(|p| p.name.clone()).collect();
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &names);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    assert!(host.load_packages(&found.packages, &config).is_empty());

    let snap = host.command_reader().load();
    assert_eq!(snap.commands.len(), 1);
    assert_eq!(
        snap.commands[0].name.as_ref(),
        "/denied",
        "a package requesting nothing must not reach maki.env"
    );
}

/// The manifest is what a manual install is granted, so a package that asks
/// for `fs_read` gets it without any further approval.
#[test]
fn manual_package_is_granted_what_its_manifest_requests() {
    let site = site_with_package(
        "start",
        "asking_pack",
        &[(
            "init.lua",
            r#"
local ok = pcall(function() return maki.env.config_dir() end)
maki.api.register_command({
  name = ok and "/allowed" or "/denied",
  handler = function() end,
})
"#,
        )],
    );
    let pkg_dir = site
        .path()
        .join("pack")
        .join("vendor")
        .join("start")
        .join("asking_pack");
    std::fs::write(
        pkg_dir.join("plugin.toml"),
        "[permissions]\nfs_read = true\n",
    )
    .unwrap();

    let found = maki_lua::discover(site.path());
    let names: Vec<String> = found.packages.iter().map(|p| p.name.clone()).collect();
    let config = PluginsConfig::from_plugins_and_packages(Default::default(), &names);

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    assert!(host.load_packages(&found.packages, &config).is_empty());

    let snap = host.command_reader().load();
    assert_eq!(snap.commands[0].name.as_ref(), "/allowed");
}

/// The manifest body and the fragment the warning has to name.
fn floor_above_running_version() -> (String, String) {
    let running = semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let required = format!("{}.0.0", running.major + 1);
    (format!("min_maki_version = {required:?}\n"), required)
}

fn malformed_floor() -> (String, String) {
    (MALFORMED_FLOOR.to_owned(), FLOORED_PACKAGE.to_owned())
}

/// The version floor covers installed packages, not just `init.lua`: a package
/// asking for a newer Maki is skipped with a warning, registers nothing, and
/// leaves the packages loading beside it alone.
#[test_case::test_case(floor_above_running_version ; "required version is newer")]
#[test_case::test_case(malformed_floor ; "required version is not a string")]
fn incompatible_package_is_skipped_and_its_sibling_still_loads(floor: fn() -> (String, String)) {
    let (manifest, expected) = floor();
    let site = site_with_package(
        "start",
        FLOORED_PACKAGE,
        &[(
            "init.lua",
            r#"
maki.api.register_command({ name = "/future", handler = function() end })
maki.api.register_tool({
  name = "future_tool",
  description = "must never register",
  schema = { type = "object", properties = {} },
  handler = function() return "x" end,
})
"#,
        )],
    );
    let start = site.path().join("pack").join("vendor").join("start");
    std::fs::write(start.join(FLOORED_PACKAGE).join("plugin.toml"), manifest).unwrap();
    let sibling = start.join(SIBLING_PACKAGE).join("plugin");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(
        sibling.join("init.lua"),
        r#"maki.api.register_command({ name = "/sibling", handler = function() end })"#,
    )
    .unwrap();

    let found = maki_lua::discover(site.path());
    let (_, config) = discovered_config(&found);
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let failures = host.load_packages(&found.packages, &config);

    let warning = failures
        .iter()
        .find(|w| w.contains(SKIPPED_PLUGIN_WARNING))
        .unwrap_or_else(|| panic!("no skip warning in {failures:?}"));
    assert!(warning.contains(&expected), "{warning}");
    assert_eq!(failures.len(), 1, "got: {failures:?}");
    assert!(!reg.has("future_tool"));

    let snap = host.command_reader().load();
    let names: Vec<&str> = snap.commands.iter().map(|c| c.name.as_ref()).collect();
    assert_eq!(names, vec!["/sibling"]);
}

#[test]
fn unload_clears_commands() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(
        "cmd_only",
        r#"maki.api.register_command({ name = "/bye", handler = function() end })"#,
    )
    .unwrap();
    assert_eq!(host.command_reader().load().commands.len(), 1);

    host.unload("cmd_only").unwrap();
    assert_eq!(host.command_reader().load().commands.len(), 0);
}

/// `/tasks` and `/sessions` used to be Rust commands. The plugins that took
/// them over have to keep the names, or the palette quietly loses a row.
#[test]
fn builtin_plugins_register_their_commands() {
    let (_reg, host) = builtins_host();
    let snap = host.command_reader().load();
    let names: Vec<&str> = snap.commands.iter().map(|c| c.name.as_ref()).collect();
    for command in BUILTIN_COMMANDS {
        assert!(names.contains(command), "missing {command} in {names:?}");
    }
}

#[test]
fn job_callback_finishes_after_handler_returns_nil() {
    let out = run_handler(
        r#"function(input, ctx)
            maki.fn.jobstart("true", {
                on_exit = function(_, code)
                    ctx:finish("exit=" .. tostring(code))
                end,
            })
            return nil
        end"#,
    )
    .unwrap();
    assert_eq!(out, "exit=0");
}

#[test]
fn ctx_set_deadline_times_out() {
    let err = run_handler(
        r#"function(input, ctx)
            ctx:set_deadline(2)
            maki.fn.jobstart("sleep 30", {
                on_exit = function(_, _) ctx:finish("should-not-reach") end,
            })
            return nil
        end"#,
    )
    .unwrap_err();
    assert!(err.contains(TIMED_OUT_SUBSTR), "got: {err}");
}

/// No cancel hook is set up yet to word the reply, so it reads the way the
/// dispatch loop words a timeout.
#[test]
fn a_handler_parked_past_its_deadline_times_out() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"local parked
        maki.api.register_tool({{
            name = "{PARKED_PAST_DEADLINE_TOOL}",
            description = "parks past its deadline",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                ctx:set_deadline(0)
                maki.async.await(1, function(resume) parked = resume end)
                return "should-not-reach"
            end
        }})"#,
    );
    host.load_source(PARKED_PAST_DEADLINE_TOOL, &src).unwrap();

    let err = exec_tool(&reg, PARKED_PAST_DEADLINE_TOOL, json!({})).unwrap_err();

    assert_eq!(err, PARKED_PAST_DEADLINE_ERR);
}

#[test]
fn ctx_set_deadline_twice_errors() {
    let err = run_handler(
        r#"function(input, ctx)
            ctx:set_deadline(5)
            ctx:set_deadline(5)
        end"#,
    )
    .unwrap_err();
    assert!(err.contains(DEADLINE_ALREADY_SET_ERR), "got: {err}");
}

/// Generous: every wait below ends on an event, never on the clock, so only
/// an already failing test pays this.
const CANCEL_TEST_TIMEOUT: Duration = Duration::from_secs(30);

const PARKED_DEADLINE_REPLY: &str = "partial: timeout";
const PARKED_DEADLINE_PLUGIN: &str = r#"
maki.api.register_tool({
    name = "parked_deadline",
    description = "parks past its deadline, finishing from its cancel hook",
    schema = { type = "object", properties = {}, additionalProperties = false },
    audiences = { "main" },
    handler = function(input, ctx)
        ctx:set_deadline(1)
        maki.async.on_cancel(function(reason)
            ctx:finish({ llm_output = "partial: " .. reason, is_error = true })
        end)
        maki.fn.jobwait(maki.fn.jobstart("sleep 30"))
        return "unreachable"
    end,
})
"#;

/// A handler parked in an await runs no Lua when its deadline lapses, so the
/// host is what ends it, by raising inside the await. Its cancel hooks still
/// get that last slice, and the reply they finish with beats the generic
/// timeout error. The handler that already returned nil takes a different
/// road out, unit tested in `runtime.rs`.
#[test]
fn parked_handler_reports_its_hook_finish_reply_on_deadline() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("parked_deadline_plugin", PARKED_DEADLINE_PLUGIN)
        .unwrap();

    let result = exec_tool(&reg, "parked_deadline", json!({}));

    assert_eq!(result, Err(PARKED_DEADLINE_REPLY.to_owned()));
    drop(host);
}

const BASH_CANCEL_ID: &str = "bash-cancel-1";
/// Mirrors the cancelled marker in `plugins/lib/maki/partial.lua`, split
/// around the elapsed time.
const BASH_PARTIAL_MARKER_HEAD: &str = "[cancelled by user after ";
const BASH_PARTIAL_MARKER_TAIL: &str = ", output above is partial]";
/// Assembled by printf so the probe never appears in the command header.
const BASH_PARTIAL_PROBE: &str = "XY";
const BASH_PARTIAL_CMD: &str = "printf '%s%s\\n' X Y && sleep 30";

#[test_case::test_case(BASH_HIGHLIGHT_COMMAND ; "parked_highlighter")]
fn bash_finishes_without_waiting_for_highlighting(command: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(
        &host,
        "bash",
        &format!(
            "{BASH_PARKED_HIGHLIGHT_SRC}\n{}",
            include_str!("../../plugins/bash/init.lua")
        ),
        BundledLoad::default(),
    )
    .unwrap();
    let (trigger, token) = CancelToken::new();
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&AgentMode::Build);
    ctx.config.rtk = false;
    ctx.cancel = token;

    let result = exec_with_ctx(
        &reg,
        "bash",
        json!({ "command": command, "timeout": BASH_HIGHLIGHT_TIMEOUT_SECS }),
        &ctx,
    );
    trigger.cancel();

    assert_eq!(result.as_deref(), Ok(BASH_HIGHLIGHT_OUTPUT));
}

/// Esc mid-stream on a real bash run: the lines printed so far come back as
/// an error reply ending in the marker, not a bare "cancelled".
#[test]
fn cancelled_bash_keeps_streamed_output_as_partial() {
    let (tx, mut events) = unbounded_channel();
    let event_tx = maki_agent::EventSender::new(tx, 0);
    let (trigger, token) = maki_agent::CancelToken::new();
    let (result_tx, result_rx) = sync_channel(1);
    std::thread::spawn(move || {
        let (reg, host) = builtins_host();
        let mut ctx = maki_agent::tools::test_support::stub_ctx_with(
            &maki_agent::AgentMode::Build,
            Some(&event_tx),
            Some(BASH_CANCEL_ID),
        );
        ctx.cancel = token;
        // The rtk probe costs up to two 2s job waits before the command even
        // starts: pointless here, and a flake risk under load.
        ctx.config.rtk = false;
        let input = json!({ "command": BASH_PARTIAL_CMD });
        result_tx
            .send(exec_with_ctx(&reg, "bash", input, &ctx))
            .ok();
        drop(host);
    });

    let buf = poll_until("bash must publish its live buf", || {
        recv_live_buf(&mut events, BASH_CANCEL_ID)
    });
    poll_until("bash output never reached the live buf", || {
        buf.take().text().contains(BASH_PARTIAL_PROBE).then_some(())
    });

    trigger.cancel();

    let err = result_rx
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("cancelled bash must settle")
        .expect_err("a partial reply is an error reply");
    let marker = err
        .strip_prefix(&format!("{BASH_PARTIAL_PROBE}\n"))
        .expect("streamed output precedes the marker");
    assert!(
        marker.starts_with(BASH_PARTIAL_MARKER_HEAD) && marker.ends_with(BASH_PARTIAL_MARKER_TAIL),
        "unexpected marker: {marker}"
    );
}

#[test]
fn restore_tool_async_ordering_and_delivery() {
    let (_reg, host) = builtins_host();

    let input = serde_json::json!({"command": "echo ok", "timeout": 1});

    let handle = host.event_handle();
    let (tx, mut rx) = unbounded_channel();
    let event_tx = maki_agent::EventSender::new(tx, 0);

    let bash_item = |id: &str| maki_lua::RestoreItem {
        tool: Arc::from("bash"),
        tool_use_id: id.to_owned(),
        output: "tool bash timed out after 1s".to_owned(),
        input: input.clone(),
        is_error: true,
        tool_output_lines: ToolOutputLines::default(),
        clicks: Vec::new(),
        state: None,
        task_id: None,
        session_id: None,
        reason: maki_lua::RestoreReason::default(),
    };
    let unknown_item = maki_lua::RestoreItem {
        tool: Arc::from("definitely_not_a_tool"),
        tool_use_id: "unknown_id".to_owned(),
        output: "ignored".to_owned(),
        input: serde_json::json!({}),
        is_error: false,
        tool_output_lines: ToolOutputLines::default(),
        clicks: Vec::new(),
        state: None,
        task_id: None,
        session_id: None,
        reason: maki_lua::RestoreReason::default(),
    };

    handle.request_restore(unknown_item, event_tx.clone());
    handle.request_restore(bash_item("a"), event_tx.clone());
    handle.request_restore(bash_item("b"), event_tx.clone());

    handle.wait_restore_complete_for_test();

    let snapshots: Vec<maki_agent::Envelope> = iter::from_fn(|| rx.try_recv().ok()).collect();

    let tool_ids: Vec<&str> = snapshots
        .iter()
        .filter_map(|env| match &env.event {
            maki_agent::AgentEvent::ToolSnapshot { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();

    assert!(
        !tool_ids.contains(&"unknown_id"),
        "unknown tool should emit no snapshots"
    );
    assert!(
        tool_ids.contains(&"a"),
        "known tool 'a' should emit snapshot"
    );
    assert!(
        tool_ids.contains(&"b"),
        "known tool 'b' should emit snapshot"
    );
}

#[test]
fn write_tool_append_reports_appended_bytes_and_file_size() {
    const EXISTING: &str = "alpha\n";
    const APPENDED: &str = "beta\n";

    let (reg, _host) = builtin_host("write");
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("notes.txt");
    std::fs::write(&path, EXISTING).unwrap();

    let output = exec_tool(
        &reg,
        "write",
        serde_json::json!({"path": path, "content": APPENDED, "append": true}),
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{EXISTING}{APPENDED}")
    );
    let appended = format!("appended {} bytes to ", APPENDED.len());
    let total = format!("(file now {} bytes)", EXISTING.len() + APPENDED.len());
    assert!(
        output.starts_with(&appended) && output.ends_with(&total),
        "got: {output}"
    );
}

/// `read` never shows the trailing newline, so an overwrite whose `content`
/// omits one must not drop it from a file that ended with it. An append is
/// the file's tail verbatim, so it adds nothing. Full mode is code making the
/// call, and code means the bytes it passes.
#[test_case::test_case("alpha\n", "beta", "beta\n", false, ToolOutputMode::Compact ; "overwrite_keeps_a_trailing_newline")]
#[test_case::test_case("alpha", "beta", "beta", false, ToolOutputMode::Compact ; "overwrite_adds_no_newline_without_one")]
#[test_case::test_case("alpha\n", "beta", "alpha\nbeta", true, ToolOutputMode::Compact ; "append_stays_verbatim")]
#[test_case::test_case("", "beta", "beta", false, ToolOutputMode::Compact ; "a_new_file_stays_verbatim")]
#[test_case::test_case("alpha\n", "beta", "beta", false, ToolOutputMode::Full ; "a_call_from_code_stays_verbatim")]
fn write_tool_preserves_a_trailing_newline(
    existing: &str,
    content: &str,
    expected: &str,
    append: bool,
    output_mode: ToolOutputMode,
) {
    let (reg, _host) = builtin_host("write");
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("notes.txt");
    if !existing.is_empty() {
        std::fs::write(&path, existing).unwrap();
    }

    let input = json!({"path": path, "content": content, "append": append});
    let inv = reg.get("write").unwrap().tool.parse(&input).unwrap();
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.output_mode = output_mode;
    runtime().block_on(inv.execute(&ctx)).output.unwrap();

    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
}

/// The paths are not `.md`: compiling the markdown syntax costs seconds of
/// CPU in a debug build, which a loaded CI runner stretches past the 30s
/// restore barrier, and the assertions only read plain text.
#[test_case::test_case(
    "write",
    serde_json::json!({"path": "/tmp/x.txt", "content": "alpha\nbeta"}),
    "wrote 10 bytes to /tmp/x.txt",
    &["alpha", "beta"]
    ; "write_tool_restores_file_content"
)]
#[test_case::test_case(
    "memory",
    serde_json::json!({"command": "write", "path": "n.txt", "content": "gamma"}),
    "wrote n.txt (1 lines)",
    &["gamma"]
    ; "memory_write_restores_saved_content"
)]
fn restore_rebuilds_body_from_input_content(
    tool: &str,
    input: serde_json::Value,
    summary: &str,
    expected: &[&str],
) {
    let (_reg, host) = builtins_host();
    let handle = host.event_handle();
    let (tx, mut rx) = unbounded_channel();

    handle.request_restore(
        maki_lua::RestoreItem {
            tool: Arc::from(tool),
            tool_use_id: "restore_id".to_owned(),
            output: summary.to_owned(),
            input,
            is_error: false,
            tool_output_lines: ToolOutputLines::default(),
            clicks: vec![0],
            state: None,
            task_id: None,
            session_id: None,
            reason: maki_lua::RestoreReason::default(),
        },
        maki_agent::EventSender::new(tx, 0),
    );
    handle.wait_restore_complete_for_test();

    let mut text = String::new();
    for env in iter::from_fn(|| rx.try_recv().ok()) {
        if let maki_agent::AgentEvent::ToolSnapshot { snapshot, .. } = env.event {
            for line in snapshot.lines.iter() {
                for span in &line.spans {
                    text.push_str(&span.text);
                }
            }
        }
    }

    for needle in expected {
        assert!(
            text.contains(needle),
            "restored body missing '{needle}', got: {text}"
        );
    }
    assert!(
        !text.contains(summary),
        "restored body should show content, not the summary: {text}"
    );
}

/// Guards the stale-cancelled-handle bug: `permission_scopes` must call
/// the plugin callback and return parsed scopes, not fall back to raw JSON.
/// A leaked `{"command":...}` scope would break allow rules.
#[test_case::test_case("git status" ; "parseable command")]
#[test_case::test_case("echo 'unterminated" ; "unparseable command")]
fn bash_permission_scopes_never_falls_back_to_json(command: &str) {
    let (reg, _host) = builtin_host("bash");

    let input = serde_json::json!({ "command": command });
    let entry = reg.get("bash").expect("bash registered");
    let inv = entry.tool.parse(&input).expect("parse failed");
    let scopes = runtime()
        .block_on(inv.permission_scopes())
        .expect("permission_scopes returned None (would fall back to raw JSON)");

    assert!(
        !scopes.scopes.iter().any(|s| s.contains("\"command\"")),
        "fell back to raw JSON scope: {:?}",
        scopes.scopes
    );
}

/// Every command in a chain needs its own scope, otherwise one allow rule
/// covers commands nobody approved. The redirect case is the one that used to
/// slip: tree-sitter hangs a trailing `2>&1` off the whole chain, so the chain
/// arrived as a single scope starting with `cd `, and a `cd *` rule took it.
#[test_case::test_case(
    "cd /tmp && cargo check 2>&1 | tail -3",
    &["cd /tmp", "cargo check 2>&1", "tail -3"]
    ; "chain_with_redirect_and_pipe"
)]
#[test_case::test_case(
    "ls\n# a note\npwd",
    &["ls", "pwd"]
    ; "comments_are_not_scopes"
)]
#[test_case::test_case(
    "if [ -f x ]; then rm x; fi",
    &["if [ -f x ]; then rm x; fi"]
    ; "block_stays_one_scope"
)]
#[test_case::test_case(
    "cd /tmp && > log",
    &["cd /tmp", "> log"]
    ; "bodiless_redirect_is_its_own_scope"
)]
#[test_case::test_case(
    "git () { rm x; }",
    &["function git () { rm x; }"]
    ; "function_is_not_the_command_it_is_named_after"
)]
fn bash_permission_scopes_split_per_command(command: &str, expected: &[&str]) {
    let (reg, _host) = builtin_host("bash");

    let input = serde_json::json!({ "command": command });
    let entry = reg.get("bash").expect("bash registered");
    let inv = entry.tool.parse(&input).expect("parse failed");
    let scopes = runtime()
        .block_on(inv.permission_scopes())
        .expect("permission_scopes returned None");

    assert!(!scopes.force_prompt, "command: {command}");
    assert_eq!(scopes.scopes, expected, "command: {command}");
}

/// A deny rule like `rm *` has to find its command in a line that is prompted
/// for as a whole. A plain command is already its own scope, so it adds none.
#[test_case::test_case("rm -rf y", false, &[] ; "plain_command")]
#[test_case::test_case("echo \"a; rm -rf y\"", false, &[] ; "quoted_text")]
#[test_case::test_case(
    "for d in a b; do rm -rf \"$d\" 2>&1; done",
    false,
    &["rm -rf \"$d\" 2>&1"]
    ; "for_loop"
)]
#[test_case::test_case(
    "(cd x && rm -rf y)",
    true,
    &["cd x", "rm -rf y", "(cd x && rm -rf y)"]
    ; "subshell"
)]
#[test_case::test_case(
    "echo $(rm -rf y)",
    true,
    &["rm -rf y", "echo $(rm -rf y)"]
    ; "substitution"
)]
#[test_case::test_case(
    "cd x && rm -rf y && echo \"${A:-'z'}\"",
    true,
    &["cd x", "rm -rf y", "echo \"${A:-'z'}\""]
    ; "quotes_read_differently"
)]
#[test_case::test_case(
    "if x; then rm -rf y",
    true,
    &["x", "rm -rf y", "if x; then rm -rf y"]
    ; "broken_tree"
)]
#[test_case::test_case(
    "git status\n\\\nrm -rf y > f\n\\\nrm z",
    true,
    &["rm -rf y", "rm z", "git status\n\\\nrm -rf y > f\n\\\nrm z"]
    ; "lines_glued_by_a_backslash"
)]
#[test_case::test_case(
    "rm -rf y\ngit status 2>&1 >",
    true,
    &["rm -rf y", "git status 2>&1 >"]
    ; "redirect_without_a_target"
)]
fn bash_permission_scopes_whole_line_keeps_deny_scopes(
    command: &str,
    force_prompt: bool,
    deny_scopes: &[&str],
) {
    let (reg, _host) = builtin_host("bash");

    let input = serde_json::json!({ "command": command });
    let entry = reg.get("bash").expect("bash registered");
    let inv = entry.tool.parse(&input).expect("parse failed");
    let scopes = runtime()
        .block_on(inv.permission_scopes())
        .expect("permission_scopes returned None");

    assert_eq!(scopes.force_prompt, force_prompt);
    assert_eq!(scopes.scopes, [command]);
    assert_eq!(scopes.deny_scopes, deny_scopes);
}

/// A command the tree hides must still force a prompt, or an allow rule like
/// `cat *` runs it. Bash runs `touch m` in every one of these, while the tree
/// has it as plain text, or inside a string, comment or heredoc that bash ends
/// earlier.
#[test_case::test_case("cat <<E\n $(touch m)\nE" ; "heredoc_indented_dollar_paren")]
#[test_case::test_case("cat <<E\n\t$(touch m)\nE" ; "heredoc_tab_dollar_paren")]
#[test_case::test_case("cat <<E\n `touch m`\nE" ; "heredoc_indented_backtick")]
#[test_case::test_case("cat <<-E\n $(touch m)\nE" ; "heredoc_dash_indented")]
#[test_case::test_case("echo ${x:-`touch m`}" ; "expansion_default_backtick")]
#[test_case::test_case("echo ${x-`touch m`}" ; "expansion_unset_backtick")]
#[test_case::test_case("echo ${x:=`touch m`}" ; "expansion_assign_backtick")]
#[test_case::test_case("echo ${x:-<(touch m)}" ; "expansion_process_substitution")]
#[test_case::test_case("echo ${x:-${y:-`touch m`}}" ; "nested_expansion_backtick")]
#[test_case::test_case("echo \"${x:-`touch m`}\"" ; "quoted_expansion_backtick")]
#[test_case::test_case("[[ x =~ `touch m` ]]" ; "test_regex_backtick")]
#[test_case::test_case("[[ x =~ (`touch m`) ]]" ; "test_regex_group_backtick")]
#[test_case::test_case("[[ x = @(`touch m`) ]]" ; "test_pattern_extglob_backtick")]
#[test_case::test_case("cat <<E\n`touch m` $HOME\nE" ; "heredoc_backtick_before_variable")]
#[test_case::test_case("cat <<E\n $(touch m) $HOME\nE" ; "heredoc_dollar_paren_before_variable")]
#[test_case::test_case("cat <<E\n\\\\`touch m`\nE" ; "heredoc_backtick_after_escaped_backslash")]
#[test_case::test_case("cat <<E\n${x:-'$(touch m)'}\nE" ; "heredoc_expansion_single_quoted")]
#[test_case::test_case("cat <<E>'f'\nE\ntouch m\nE>'f'" ; "heredoc_delimiter_glued_to_redirect")]
#[test_case::test_case("cat <<'E'x\nE\ncat <<'F'\nEx\ntouch m\nF" ; "heredoc_delimiter_glued_to_word")]
#[test_case::test_case("cat <<'E'\nE; cat '\nE\ntouch m\n#'" ; "heredoc_line_starts_with_delimiter")]
#[test_case::test_case("cat <<E\n\\\\x '$(touch m)' $HOME\nE" ; "heredoc_leading_backslash_single_quoted")]
#[test_case::test_case("cat <<E\n\\\\x #$(touch m) $HOME\nE" ; "heredoc_leading_backslash_hash")]
#[test_case::test_case("cat <<A | cat <<'B'\n $(touch m)\nB\nA\nB" ; "heredoc_bodies_swapped")]
#[test_case::test_case("cat <<E | sh\ntouch m\nE" ; "heredoc_piped_to_shell")]
#[test_case::test_case("cat <<E && touch m\nE" ; "heredoc_chained_command")]
#[test_case::test_case("echo \"$\\\n(touch m)\"" ; "string_dollar_paren_split_by_line_break")]
#[test_case::test_case("echo \"$\\\n{x:-\"'\"}\"; touch m #'" ; "string_expansion_split_by_line_break")]
#[test_case::test_case("echo \"\\\\`touch m`\"" ; "string_backtick_after_escaped_backslash")]
#[test_case::test_case("echo \\\\`touch m`" ; "word_backtick_after_escaped_backslash")]
#[test_case::test_case("cat <<E <(touch m)\nhi\nE" ; "process_substitution_after_heredoc_start")]
#[test_case::test_case("echo hi \\\r\ntouch m" ; "escaped_crlf")]
#[test_case::test_case("echo \"${x:-'`touch m`'}\"" ; "quoted_expansion_single_quoted_backtick")]
#[test_case::test_case("echo \"${x:-'$(touch m)'}\"" ; "quoted_expansion_single_quoted_dollar_paren")]
#[test_case::test_case("echo ${x#{}; touch m; echo }" ; "expansion_unbalanced_brace")]
#[test_case::test_case("echo ${x#a\"}\"}; touch m #\"" ; "expansion_pattern_with_quote")]
#[test_case::test_case("echo $'\\\\' $(touch m) #'" ; "ansi_c_string_escaped_backslash_substitution")]
#[test_case::test_case("echo $'\\\\'; touch m #'" ; "ansi_c_string_escaped_backslash_command")]
#[test_case::test_case("echo \\ #$(touch m)" ; "hash_after_escaped_space")]
#[test_case::test_case("echo a\\\n#$(touch m)" ; "hash_after_joined_line")]
#[test_case::test_case("[[ x =~ a'\\'[[ ]]; touch m #' ]]" ; "test_regex_with_quote")]
#[test_case::test_case("[[ x == ab' ]] && echo ' ]]; echo $(touch m) #'" ; "test_pattern_with_quote")]
#[test_case::test_case("echo == a; touch m #}" ; "regex_outside_test")]
#[test_case::test_case("git status\n\\touch m" ; "line_starts_with_backslash")]
#[test_case::test_case("export x > f\n\\touch m" ; "line_glued_to_redirect")]
#[test_case::test_case("git status\n\\\n> m" ; "redirect_glued_to_command")]
#[test_case::test_case("git status > $\ntouch m" ; "line_glued_to_dollar")]
fn bash_permission_scopes_prompt_on_hidden_command(command: &str) {
    let (reg, _host) = builtin_host("bash");

    let input = serde_json::json!({ "command": command });
    let entry = reg.get("bash").expect("bash registered");
    let inv = entry.tool.parse(&input).expect("parse failed");
    let scopes = runtime()
        .block_on(inv.permission_scopes())
        .expect("permission_scopes returned None");

    assert!(scopes.force_prompt, "command: {command:?}");
}

/// Bash never expands single-quoted strings, `$'...'`, comments, a heredoc with
/// a quoted delimiter or anything after a backslash, so `$(` or a backtick there
/// is just text and an allowed command stays allowed. The same goes for `<(` and
/// `>(` in double quotes and in any heredoc.
#[test_case::test_case("cat <<'E'\n $(touch m) `x`\nE" ; "single_quoted_delimiter")]
#[test_case::test_case("cat <<\"E\"\n $(touch m)\nE" ; "double_quoted_delimiter")]
#[test_case::test_case("cat <<\\E\n `touch m`\nE" ; "escaped_delimiter")]
#[test_case::test_case("echo ${x:-default}" ; "plain_expansion")]
#[test_case::test_case("echo '$(touch m) `x`'" ; "single_quoted_string")]
#[test_case::test_case("echo $'`touch m` <(x)'" ; "ansi_c_string")]
#[test_case::test_case("echo hi # $(touch m)" ; "comment")]
#[test_case::test_case("[[ x =~ ^a.*b$ ]]" ; "plain_test_regex")]
#[test_case::test_case("git commit -m \"fix \\`foo\\` and \\$(bar)\"" ; "escaped_in_string")]
#[test_case::test_case("cat <<E\nhi \\`touch m\\` \\$(touch m) $HOME\nE" ; "escaped_in_heredoc")]
#[test_case::test_case("echo \\`touch m\\`" ; "escaped_in_word")]
#[test_case::test_case("cat <<'E' > out\n `x`\nE\necho hi" ; "quoted_heredoc_into_file")]
#[test_case::test_case("cat <<-E\n\thi\n\tE" ; "heredoc_dash_tab_indented_end")]
#[test_case::test_case("echo ${x%.*}" ; "expansion_pattern")]
#[test_case::test_case("git log \\\n  --oneline \\\n  \\a" ; "joined_lines")]
#[test_case::test_case("cat <<E > out\n\\`\\`\\`sh\nE" ; "heredoc_into_file_starts_with_backslash")]
#[test_case::test_case("rg \"^a$\nb\"" ; "dollar_before_line_break_in_string")]
#[test_case::test_case("rg \"Vec<(String, u32)>\" src" ; "input_process_substitution_in_string")]
#[test_case::test_case("node -e \"xs.map(x=>(x*2))\"" ; "output_process_substitution_in_string")]
#[test_case::test_case("cat <<E\nx=>({a:x}) $HOME\nE" ; "process_substitution_in_heredoc")]
fn bash_permission_scopes_literal_text_stays_allowed(command: &str) {
    let (reg, _host) = builtin_host("bash");

    let input = serde_json::json!({ "command": command });
    let entry = reg.get("bash").expect("bash registered");
    let inv = entry.tool.parse(&input).expect("parse failed");
    let scopes = runtime()
        .block_on(inv.permission_scopes())
        .expect("permission_scopes returned None");

    assert!(!scopes.force_prompt, "command: {command:?}");
}

fn exec_tool_with_perms(
    perms: maki_lua::PluginPermissions,
    src: &str,
    tool: &str,
    input: serde_json::Value,
) -> Result<String, String> {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source_with_permissions("perm_test", src, perms)
        .unwrap();
    exec_tool(&reg, tool, input)
}

fn perm_tool_src(name: &str, handler_body: &str) -> String {
    format!(
        r#"maki.api.register_tool({{
            name = "{name}",
            description = "d",
            schema = {{ type = "object", properties = {{}}, additionalProperties = false }},
            handler = function(input, ctx)
                {handler_body}
            end,
        }})"#
    )
}

#[test_case::test_case(
    "read_deny",
    r#"local ok, err = pcall(function() maki.fs.read("/etc/hostname") end)
                return tostring(err)"#,
    "fs_read"
    ; "fs_read_denied"
)]
#[test_case::test_case(
    "write_deny",
    r#"local ok, err = pcall(function() maki.fs.write("/tmp/test", "x") end)
                return tostring(err)"#,
    "fs_write"
    ; "fs_write_denied"
)]
#[test_case::test_case(
    "run_deny",
    r#"local ok, err = pcall(function() maki.fn.jobstart("echo hi") end)
                return tostring(err)"#,
    "run"
    ; "run_denied"
)]
#[test_case::test_case(
    "chansend_deny",
    r#"local ok, err = pcall(function() maki.fn.chansend(1, "x") end)
                return tostring(err)"#,
    "run"
    ; "chansend_denied"
)]
#[test_case::test_case(
    "chanclose_deny",
    r#"local ok, err = pcall(function() maki.fn.chanclose(1, "stdin") end)
                return tostring(err)"#,
    "run"
    ; "chanclose_denied"
)]
#[test_case::test_case(
    "agent_deny",
    r#"local ok, err = pcall(function() maki.agent.session({ session = "x" }) end)
                return tostring(err)"#,
    "agent"
    ; "agent_denied"
)]
#[test_case::test_case(
    "prompt_deny",
    r#"local ok, err = pcall(function() maki.session.prompt("go") end)
                return tostring(err)"#,
    "agent"
    ; "agent_denied_for_session_prompt"
)]
fn denied_permission_blocks_api(tool_name: &str, handler_body: &str, expected_perm: &str) {
    let src = perm_tool_src(tool_name, handler_body);
    let result = exec_tool_with_perms(
        maki_lua::PluginPermissions::denied(),
        &src,
        tool_name,
        serde_json::json!({}),
    )
    .unwrap();
    assert!(result.contains(PERMISSION_DENIED_MSG), "got: {result}");
    assert!(result.contains(expected_perm), "got: {result}");
}

const SESSION_GATE_TOOL: &str = "session_gate";

/// Headless, so a call the guard wrongly lets through answers the no-UI error
/// instead of waiting on a UI loop that is not there.
fn run_call_with(held: &[Permission], call: &str) -> String {
    let src = perm_tool_src(
        SESSION_GATE_TOOL,
        &format!(
            r#"local ok, err = pcall(function() return {call} end)
                return tostring(ok) .. ":" .. tostring(err)"#
        ),
    );
    let reg = fresh_registry();
    let host = PluginHost::start(Arc::clone(&reg), Interaction::None, true).unwrap();
    let perms = PluginPermissions::from_approved(held.iter().map(|p| p.manifest_key()));
    host.load_source_with_permissions(SESSION_GATE_TOOL, &src, perms)
        .unwrap();
    exec_tool(&reg, SESSION_GATE_TOOL, json!({})).unwrap()
}

/// One permission per kind of session call: reading content, changing it,
/// changing how the session runs. Holding a neighbouring one opens nothing.
/// A write that also starts a turn takes `agent` on top, even when the turn is
/// only an option of the call.
#[test_case::test_case("maki.session.messages()", &[Permission::SessionWrite, Permission::SessionSettings], Permission::SessionRead ; "messages_with_write_and_settings")]
#[test_case::test_case("maki.session.export()", &[Permission::SessionWrite, Permission::SessionSettings], Permission::SessionRead ; "export_with_write_and_settings")]
#[test_case::test_case("maki.ui.input()", &[Permission::SessionWrite, Permission::SessionSettings], Permission::SessionRead ; "input_with_write_and_settings")]
#[test_case::test_case("maki.session.new()", &[Permission::SessionRead, Permission::SessionSettings], Permission::SessionWrite ; "new_with_read_and_settings")]
#[test_case::test_case(r#"maki.session.delete("x")"#, &[Permission::SessionSettings], Permission::SessionWrite ; "delete_with_only_settings")]
#[test_case::test_case(r#"maki.session.notify("ci red", { session = "x" })"#, &[Permission::SessionSettings], Permission::SessionWrite ; "notify_with_only_settings")]
#[test_case::test_case(r#"maki.task.remove("x")"#, &[Permission::SessionSettings], Permission::SessionWrite ; "task_remove_with_only_settings")]
#[test_case::test_case(r#"maki.session.prompt("go")"#, &[Permission::Agent], Permission::SessionWrite ; "prompt_with_only_agent")]
#[test_case::test_case(r#"maki.session.prompt("go")"#, &[Permission::SessionWrite], Permission::Agent ; "prompt_with_only_session_write")]
#[test_case::test_case(r#"maki.session.set_mode("plan")"#, &[Permission::SessionWrite], Permission::SessionSettings ; "set_mode_with_only_write")]
#[test_case::test_case(r#"maki.session.set_title({ id = "x", title = "t" })"#, &[Permission::SessionWrite], Permission::SessionSettings ; "set_title_with_only_write")]
#[test_case::test_case(r#"maki.model.set("x")"#, &[Permission::SessionWrite], Permission::SessionSettings ; "model_set_with_only_write")]
#[test_case::test_case(r#"maki.session.notify("ci red", { session = "x", wake = true })"#, &[Permission::SessionWrite], Permission::Agent ; "waking_notify_with_only_write")]
#[test_case::test_case(r#"maki.session.new({ prompt = "go" })"#, &[Permission::SessionWrite], Permission::Agent ; "new_with_a_prompt_with_only_write")]
fn session_calls_need_their_own_permission(call: &str, held: &[Permission], missing: Permission) {
    let result = run_call_with(held, call);
    let refusal = format!("'{missing}' {NOT_GRANTED}");
    assert!(result.contains(&refusal), "got: {result}");
}

/// Metadata: no transcript content in or out, so nothing is asked of the
/// plugin. Without a UI they answer an error pair, never a refusal.
#[test_case::test_case("maki.session.list()" ; "session_list")]
#[test_case::test_case("maki.session.live()" ; "session_live")]
#[test_case::test_case("maki.session.read()" ; "session_read")]
#[test_case::test_case("maki.session.current()" ; "session_current")]
#[test_case::test_case(r#"maki.session.focus("x")"# ; "session_focus")]
#[test_case::test_case("maki.task.list()" ; "task_list")]
#[test_case::test_case(r#"maki.task.focus("main")"# ; "task_focus")]
#[test_case::test_case("maki.model.get()" ; "model_get")]
fn session_metadata_needs_no_permission(call: &str) {
    let result = run_call_with(&[], call);
    assert!(result.starts_with("true:"), "got: {result}");
}

#[test]
fn user_plugin_with_fs_read_can_read_but_not_write() {
    let src = perm_tool_src(
        "rw_test",
        r#"local read_ok = pcall(function() maki.fs.read("/dev/null") end)
                local write_ok = pcall(function() maki.fs.write("/tmp/test", "x") end)
                return "read=" .. tostring(read_ok) .. ",write=" .. tostring(write_ok)"#,
    );
    let mut perms = maki_lua::PluginPermissions::denied();
    perms.set(maki_lua::Permission::FsRead, true);
    let result = exec_tool_with_perms(perms, &src, "rw_test", serde_json::json!({})).unwrap();
    assert!(result.contains("read=true"), "got: {result}");
    assert!(result.contains("write=false"), "got: {result}");
}

/// Locating maki's own directories, or a program on `$PATH`, answers where a
/// file lives and never what the environment holds. `fs_read` is what these
/// cost, and it is also what they need, so `env` stays the key to the process
/// environment alone.
#[test_case::test_case("maki.env.state_dir()" ; "state_dir")]
#[test_case::test_case(r#"maki.fn.executable("ls")"# ; "executable")]
fn location_queries_cost_fs_read(call: &str) {
    const TOOL: &str = "location_test";
    let src = perm_tool_src(
        TOOL,
        &format!(
            r#"local ok, err = pcall(function() {call} end)
                return tostring(ok) .. ":" .. tostring(err)"#
        ),
    );

    let mut fs_read = maki_lua::PluginPermissions::denied();
    fs_read.set(maki_lua::Permission::FsRead, true);
    let granted = exec_tool_with_perms(fs_read, &src, TOOL, serde_json::json!({})).unwrap();
    assert!(granted.starts_with("true"), "got: {granted}");

    let refused = exec_tool_with_perms(
        maki_lua::PluginPermissions::denied(),
        &src,
        TOOL,
        serde_json::json!({}),
    )
    .unwrap();
    assert!(refused.contains(PERMISSION_DENIED_MSG), "got: {refused}");
    assert!(refused.contains("fs_read"), "got: {refused}");
}

const PATH_FIELD_SCHEMA: &str = r#"{
    type = "object",
    properties = { path = { type = "string" } },
    required = { "path" },
}"#;

#[test_case::test_case(STRING_FIELD_SCHEMA, "nonexistent" ; "missing_field")]
#[test_case::test_case(NON_STRING_FIELD_SCHEMA, "count" ; "non_string_field")]
fn mutable_path_invalid_rejected(schema: &str, scope_field: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"maki.api.register_tool({{
            name = "bad_mpath",
            description = "test",
            schema = {schema},
            mutable_path = "{scope_field}",
            handler = function() return "" end
        }})"#,
    );
    let err = host
        .load_source("bad_mpath_plugin", &src)
        .expect_err("expected error for invalid mutable_path");

    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(
        err.to_string().contains("mutable_path")
            && err.to_string().contains(INVALID_PERMISSION_SCOPE_ERR),
        "got: {err}"
    );
}

#[test]
fn mutable_path_returns_path_from_input() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let src = format!(
        r#"maki.api.register_tool({{
            name = "mp_read",
            description = "test",
            schema = {PATH_FIELD_SCHEMA},
            mutable_path = "path",
            handler = function() return "" end
        }})"#,
    );
    host.load_source("mp_read_plugin", &src).unwrap();

    let entry = reg.get("mp_read").expect("tool not registered");
    let inv = entry
        .tool
        .parse(&serde_json::json!({ "path": "/tmp/foo.txt" }))
        .expect("parse failed");
    assert_eq!(inv.mutable_path(), Some(Path::new("/tmp/foo.txt")));
}

#[test]
fn pure_functions_not_guarded() {
    let src = perm_tool_src(
        "pure_test",
        r#"local dirname_ok = pcall(function() maki.fs.dirname("/foo/bar") end)
                local basename_ok = pcall(function() maki.fs.basename("/foo/bar") end)
                local json_ok = pcall(function() maki.json.encode({a=1}) end)
                return "dirname=" .. tostring(dirname_ok) .. ",basename=" .. tostring(basename_ok) .. ",json=" .. tostring(json_ok)"#,
    );
    let result = exec_tool_with_perms(
        maki_lua::PluginPermissions::denied(),
        &src,
        "pure_test",
        serde_json::json!({}),
    )
    .unwrap();
    assert!(result.contains("dirname=true"), "got: {result}");
    assert!(result.contains("basename=true"), "got: {result}");
    assert!(result.contains("json=true"), "got: {result}");
}

/// All plugins share one VM, so a tool that runs it out of memory must fail
/// alone and leave enough room for the tools that come after it. The hog
/// yields as it grows, so a slow machine hits the memory limit, not the
/// watchdog for a blocked Lua thread.
#[test]
fn out_of_memory_tool_fails_alone() {
    const AFTER_BYTES: usize = 1024 * 1024;
    let src = format!(
        r#"
        maki.api.register_tool({{
            name = "hog",
            description = "d",
            schema = {MINIMAL_SCHEMA},
            handler = function()
                local t = {{}}
                local chunk = string.rep("x", 1024 * 1024)
                while true do
                    t[#t + 1] = chunk .. tostring(#t)
                    maki.async.sleep(0)
                end
            end,
        }})
        maki.api.register_tool({{
            name = "after",
            description = "d",
            schema = {MINIMAL_SCHEMA},
            handler = function()
                return tostring(#string.rep("y", {AFTER_BYTES}))
            end,
        }})
    "#
    );
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("oom", &src).unwrap();

    let hog = exec_tool(&reg, "hog", serde_json::json!({})).unwrap_err();
    assert!(hog.contains("memory"), "got: {hog}");
    let after = exec_tool(&reg, "after", serde_json::json!({}));
    assert_eq!(after, Ok(AFTER_BYTES.to_string()));
}

#[test]
fn start_hook_publishes_live_buf_for_tool_use_id() {
    let (reg, _host) = start_hook_fixture();
    let mut rx = run_start(&reg, "st_tool", serde_json::json!({"code": "line1\nline2"}));
    let body = recv_live_buf(&mut rx, START_TOOL_USE_ID).expect("start must publish a LiveToolBuf");
    let text = body.take().text();
    assert!(text.contains("line1"), "preview must render input: {text}");
}

#[test]
fn start_hook_error_does_not_fail_tool() {
    let (reg, _host) = start_hook_fixture();
    let _rx = run_start(&reg, "st_boom", serde_json::json!({"code": "x"}));
    let out = exec_tool(&reg, "st_boom", serde_json::json!({"code": "x"})).expect("handler ok");
    assert_eq!(out, "handled");
}

#[test]
fn start_skipped_for_tool_without_start_fn() {
    let (reg, _host) = start_hook_fixture();
    let mut rx = run_start(&reg, "st_plain", serde_json::json!({"code": "x"}));
    assert!(
        recv_live_buf(&mut rx, START_TOOL_USE_ID).is_none(),
        "no start fn must mean no preview"
    );
}

/// `start` runs before permission checks, so its ctx can read and preview
/// but dispatch/finish/deadline must come back as `(nil, err)`.
#[test]
fn start_ctx_capabilities() {
    let (reg, _host) = start_hook_fixture();
    let mut rx = run_start(&reg, "st_probe", serde_json::json!({"code": "x"}));
    let body = recv_live_buf(&mut rx, START_TOOL_USE_ID).expect("probe publishes a buf");
    let text = body.take().text();
    assert_eq!(
        text,
        "call_tool_err finish_err deadline_err config_ok cancelled_ok workflow_ok audience_ok tol_ok",
        "start ctx capability matrix mismatch"
    );
}

const START_TOOL_USE_ID: &str = "start-tu-1";

fn start_hook_fixture() -> (Arc<ToolRegistry>, PluginHost) {
    let src = format!(
        r#"
local function preview(input, ctx)
    local buf = maki.ui.buf()
    buf:set_lines({{ input.code }})
    ctx:live_buf(buf)
end
maki.api.register_tool({{
    name = "st_tool",
    description = "test",
    schema = {CODE_SCHEMA},
    start = preview,
    handler = function(input, ctx) return "handled" end,
}})
maki.api.register_tool({{
    name = "st_boom",
    description = "test",
    schema = {CODE_SCHEMA},
    start = function(input, ctx) error("boom") end,
    handler = function(input, ctx) return "handled" end,
}})
maki.api.register_tool({{
    name = "st_plain",
    description = "test",
    schema = {CODE_SCHEMA},
    handler = function(input, ctx) return "handled" end,
}})
maki.api.register_tool({{
    name = "st_probe",
    description = "test",
    schema = {CODE_SCHEMA},
    start = function(input, ctx)
        local parts = {{}}
        local function pair_err(v, e)
            return v == nil and type(e) == "string"
        end
        parts[1] = pair_err(maki.agent.call_tool(ctx, "st_plain", {{ code = "x" }})) and "call_tool_err"
            or "call_tool_ok"
        parts[2] = pair_err(ctx:finish("x")) and "finish_err" or "finish_ok"
        parts[3] = pair_err(ctx:set_deadline(5)) and "deadline_err" or "deadline_ok"
        parts[4] = type(ctx:config()) == "table" and "config_ok" or "config_bad"
        parts[5] = ctx:cancelled() == false and "cancelled_ok" or "cancelled_bad"
        parts[6] = type(ctx:workflow()) == "boolean" and "workflow_ok" or "workflow_bad"
        parts[7] = type(ctx:audience()) == "string" and "audience_ok" or "audience_bad"
        parts[8] = type(ctx:tool_output_lines()) == "table" and "tol_ok" or "tol_bad"
        local buf = maki.ui.buf()
        buf:set_lines({{ table.concat(parts, " ") }})
        ctx:live_buf(buf)
    end,
    handler = function(input, ctx) return "handled" end,
}})
"#
    );
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("start_hooks", &src).unwrap();
    (reg, host)
}

/// `start` is awaited to completion, so the returned receiver already holds
/// everything the hook emitted.
fn run_start(
    reg: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
) -> UnboundedReceiver<maki_agent::Envelope> {
    let (tx, rx) = unbounded_channel::<maki_agent::Envelope>();
    let event_tx = maki_agent::EventSender::new(tx, 0);
    let ctx = maki_agent::tools::test_support::stub_ctx_with(
        &maki_agent::AgentMode::Build,
        Some(&event_tx),
        Some(START_TOOL_USE_ID),
    );
    let inv = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"))
        .tool
        .parse(&input)
        .expect("parse failed");
    runtime().block_on(inv.start(&ctx));
    rx
}

fn recv_live_buf(
    rx: &mut UnboundedReceiver<maki_agent::Envelope>,
    id: &str,
) -> Option<Arc<maki_agent::SharedBuf>> {
    iter::from_fn(|| rx.try_recv().ok()).find_map(|env| match env.event {
        maki_agent::AgentEvent::LiveToolBuf { id: got, body } if got == id => Some(body),
        _ => None,
    })
}

#[test]
fn start_annotation_timeout_happy_path() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "sa_to",
            description = "test",
            schema = {TIMEOUT_SCHEMA},
            start_annotation = {{ field = "timeout", kind = "timeout" }},
            handler = function(input, ctx) return "" end
        }})"#,
    );
    host.load_source("sa_to_plugin", &src).unwrap();
    let entry = reg.get("sa_to").expect("tool not registered");
    let inv = entry
        .tool
        .parse(&serde_json::json!({"timeout": 90}))
        .expect("parse failed");
    assert_eq!(inv.start_annotation(), Some(timeout_annotation(90)));
}

#[test]
fn start_annotation_count_happy_path() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "sa_ct",
            description = "test",
            schema = {ARRAY_SCHEMA},
            start_annotation = "edits",
            handler = function(input, ctx) return "" end
        }})"#,
    );
    host.load_source("sa_ct_plugin", &src).unwrap();
    let entry = reg.get("sa_ct").expect("tool not registered");
    let inv = entry
        .tool
        .parse(&serde_json::json!({"edits": [1, 2, 3]}))
        .expect("parse failed");
    assert_eq!(inv.start_annotation(), Some("3 edits".to_owned()));
}

#[test_case::test_case(START_ANNOTATION_COUNT_NON_ARRAY_SRC, STRING_NAME_SCHEMA, "not in schema properties or not type 'array'" ; "start_annotation_count_non_array")]
fn registration_with_schema_rejects(fields: &str, schema: &str, expected_err: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            {fields},
            schema = {schema},
            handler = function(input, ctx) return "" end
        }})"#,
    );
    let err = host
        .load_source("schema_val_test", &src)
        .expect_err("expected validation error");
    assert!(matches!(err, PluginError::Lua { .. }));
    assert!(err.to_string().contains(expected_err), "got: {err}");
}

#[test]
fn interpreter_on_output_streams_lines() {
    let out = run_handler(
        r#"function(input, ctx)
            local lines = {}
            local result, err = maki.interpreter.run("print('a')\nprint('b')", {
                timeout = 10,
                max_memory_mb = 50,
                on_output = function(line)
                    table.insert(lines, line)
                end,
            })
            if err then return "err: " .. err end
            return table.concat(lines, "|") .. ";stdout=" .. (result.stdout or "")
        end"#,
    )
    .unwrap();
    assert_eq!(out, "a|b;stdout=a\nb");
}

const SESSION_CLOSED_ERR: &str = "session closed";

fn interp_tool_plugin(name: &str, python: &str, tools_lua: &str) -> String {
    format!(
        r#"maki.api.register_tool({{
            name = "{name}",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local lines = {{}}
                local result, err = maki.interpreter.run("{python}", {{
                    timeout = 10,
                    max_memory_mb = 50,
                    on_output = function(line) table.insert(lines, line) end,
                    tools = {tools_lua},
                }})
                if err then return "err: " .. err end
                return table.concat(lines, "|")
            end
        }})"#
    )
}

#[test]
fn interpreter_tools_fn_map_kwargs_reach_lua_tool() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = interp_tool_plugin(
        "interp_tools",
        r"r = await greet(name='bob')\nprint(r)",
        "{ greet = function(input) return 'hi:' .. input.name end }",
    );
    host.load_source("interp_tools_plugin", &src).unwrap();
    let out = exec_tool(&reg, "interp_tools", serde_json::json!({})).unwrap();
    assert_eq!(out, "hi:bob");
}

#[test]
fn interpreter_tools_nil_err_pair_fails_call() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = interp_tool_plugin(
        "interp_err",
        r"await bad()",
        "{ bad = function(input) return nil, 'boom' end }",
    );
    host.load_source("interp_err_plugin", &src).unwrap();
    let out = exec_tool(&reg, "interp_err", serde_json::json!({})).unwrap();
    assert!(out.starts_with("err: "), "got: {out}");
    assert!(out.contains("boom"), "got: {out}");
}

#[test]
fn interpreter_tools_gather_resolves_parallel_batch() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = interp_tool_plugin(
        "interp_gather",
        r"import asyncio\nasync def main():\n    a, b = await asyncio.gather(t_a(), t_b())\n    print(a + '|' + b)\nawait main()",
        "{ t_a = function(input) return 'A' end, t_b = function(input) return 'B' end }",
    );
    host.load_source("interp_gather_plugin", &src).unwrap();
    let out = exec_tool(&reg, "interp_gather", serde_json::json!({})).unwrap();
    assert_eq!(out, "A|B");
}

const MKDIR_REFUSED: &str = "mkdir refused";
const READ_NOT_CONTENT: &str = "expected string";

fn interp_files_plugin(name: &str, python: &str) -> String {
    format!(
        r#"maki.api.register_tool({{
            name = "{name}",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local lines = {{}}
                local result, err = maki.interpreter.run("{python}", {{
                    timeout = 10,
                    max_memory_mb = 50,
                    on_output = function(line) table.insert(lines, line) end,
                    files = {{
                        read = function(path) return true end,
                        inspect = function(path) return true end,
                        mkdir = function(path, parents)
                            return nil, "{MKDIR_REFUSED} " .. path .. " " .. tostring(parents)
                        end,
                    }},
                }})
                if err then return "err: " .. err end
                return table.concat(lines, "|")
            end
        }})"#
    )
}

#[test]
fn interpreter_files_inspect_and_mkdir_reach_lua() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = interp_files_plugin(
        "interp_files",
        r"import os\nprint(os.path.isdir('.'))\ntry:\n    os.makedirs('maki-never-created/x')\nexcept OSError as e:\n    print(e)",
    );
    host.load_source("interp_files_plugin", &src).unwrap();
    let out = exec_tool(&reg, "interp_files", serde_json::json!({})).unwrap();
    let made = out
        .strip_prefix(&format!("True|{MKDIR_REFUSED} "))
        .and_then(|rest| rest.strip_suffix(" true"));
    let expected = std::env::current_dir()
        .unwrap()
        .join("maki-never-created/x");
    assert!(
        made.is_some_and(|made| Path::new(made) == expected),
        "got: {out}"
    );
}

/// From `read`, a `(true)` ack would pass for an empty file.
#[test]
fn interpreter_files_read_must_return_content() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = interp_files_plugin(
        "interp_read_ack",
        r"try:\n    open('x').read()\nexcept OSError as e:\n    print(e)",
    );
    host.load_source("interp_read_ack_plugin", &src).unwrap();
    let out = exec_tool(&reg, "interp_read_ack", serde_json::json!({})).unwrap();
    assert!(out.contains(READ_NOT_CONTENT), "got: {out}");
}

/// `inspect` lets the sandbox read the disk, so it takes `fs_read`.
#[test]
fn interpreter_inspect_needs_fs_read() {
    let src = interp_files_plugin("interp_no_read", "1");
    let perms = PluginPermissions::from_approved([Permission::Run.manifest_key()]);
    let err =
        exec_tool_with_perms(perms, &src, "interp_no_read", serde_json::json!({})).unwrap_err();
    assert!(
        err.contains(Permission::FsRead.manifest_key()),
        "got: {err}"
    );
}

const NESTED_DEPTH_TOOL: &str = "nested_depth";
const NESTED_DEPTH_BOTTOM: &str = "bottom";
const NESTED_DEPTH_WEDGED: &str =
    "nested call chain never replied: the in-flight gate charged a slot per level";
const NESTED_DEPTH_PLUGIN: &str = r#"
maki.api.register_tool({
    name = "nested_depth",
    description = "dispatches itself one level deeper",
    schema = {
        type = "object",
        properties = { depth = { type = "integer" } },
        required = { "depth" },
    },
    audiences = { "main" },
    handler = function(input, ctx)
        if input.depth == 0 then return "bottom" end
        local out, err = maki.agent.call_tool(ctx, "nested_depth", { depth = input.depth - 1 })
        if err then return { llm_output = err, is_error = true } end
        return out
    end,
})
"#;

/// Every level stays parked on its child, so a slot per level wedges the gate
/// for good once the chain is longer than the cap. A nested call rides its
/// caller's slot instead, which leaves the depth up to the callers.
#[test]
fn nested_calls_run_deeper_than_the_inflight_cap() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("nested_depth_plugin", NESTED_DEPTH_PLUGIN)
        .unwrap();

    let (done_tx, done_rx) = sync_channel(1);
    let worker_reg = Arc::clone(&reg);
    std::thread::spawn(move || {
        let out = exec_tool_in(
            &worker_reg,
            NESTED_DEPTH_TOOL,
            json!({ "depth": MAX_INFLIGHT_TOOLS + 1 }),
            Some(Arc::clone(&worker_reg)),
        );
        let _ = done_tx.send(out);
    });

    let out = poll_until(NESTED_DEPTH_WEDGED, || done_rx.try_recv().ok());

    assert_eq!(out, Ok(NESTED_DEPTH_BOTTOM.to_owned()));
    drop(host);
}

#[test]
fn call_tool_resolves_lua_tool_and_reports_unknown() {
    let reg = Arc::clone(ToolRegistry::global_arc());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("echo_plugin", ECHO_PLUGIN).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "call_tool_probe",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local out, err = maki.agent.call_tool(ctx, "echo_", {{ msg = "hello" }})
                if err ~= nil then return "unexpected err: " .. err end
                local out2, err2 = maki.agent.call_tool(ctx, "no_such_tool_xyz", {{}})
                if out2 ~= nil then return "unexpected output: " .. out2 end
                if err2 == nil then return "expected err for unknown tool" end
                return out
            end
        }})"#
    );
    host.load_source("call_tool_plugin", &src).unwrap();
    let out = exec_tool_in(
        &reg,
        "call_tool_probe",
        serde_json::json!({}),
        Some(Arc::clone(&reg)),
    )
    .unwrap();
    assert_eq!(out, "hello");
    host.unload("call_tool_plugin").unwrap();
    host.unload("echo_plugin").unwrap();
}

#[test]
fn session_close_idempotent_and_prompt_after_close_errors() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "session_probe",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local sess = maki.agent.session(ctx, {{}})
                sess:close()
                sess:close()
                local result, err = sess:prompt("x")
                if result ~= nil then return "unexpected result" end
                return err or "no error"
            end
        }})"#
    );
    host.load_source("session_plugin", &src).unwrap();
    let out = exec_tool(&reg, "session_probe", serde_json::json!({})).unwrap();
    assert_eq!(out, SESSION_CLOSED_ERR);
}

#[test_case::test_case("{ audience = 'wurkflow' }", "unknown audience: wurkflow" ; "unknown_audience")]
#[test_case::test_case("{ local_tools = { foo = { handler = function() return '' end } } }", "local_tools.foo: 'description' is required" ; "local_tool_missing_description")]
#[test_case::test_case("{ local_tools = { foo = { description = 'd' } } }", "local_tools.foo: 'handler' is required" ; "local_tool_missing_handler")]
fn session_opts_validation_rejects(opts: &str, expected: &str) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let src = format!(
        r#"maki.api.register_tool({{
            name = "session_opts_probe",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local sess, err = maki.agent.session(ctx, {opts})
                if sess ~= nil then return "unexpected session" end
                return err or "no error"
            end
        }})"#
    );
    host.load_source("session_opts_plugin", &src).unwrap();
    let out = exec_tool(&reg, "session_opts_probe", serde_json::json!({})).unwrap();
    assert!(out.contains(expected), "got: {out}");
}

fn load_img_tool(host: &PluginHost) {
    let src = format!(
        r#"maki.api.register_tool({{
            name = "img_probe",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                return {{
                    llm_output = "[image: test 1x1]",
                    image = {{ media_type = "image/png", data = "aGVsbG8=" }},
                }}
            end
        }})"#
    );
    host.load_source("img_plugin", &src).unwrap();
}

#[test]
fn lua_tool_image_reply_maps_to_image_output() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_img_tool(&host);
    let out = exec_tool_output(&reg, "img_probe", serde_json::json!({})).unwrap();
    let maki_agent::ToolOutput::Image { source, text } = out else {
        panic!("expected Image output, got {out:?}");
    };
    assert_eq!(source.media_type, maki_agent::ImageMediaType::Png);
    assert_eq!(&*source.data, "aGVsbG8=");
    assert_eq!(text, "[image: test 1x1]");
}

#[test]
fn call_tool_flattens_image_output_with_not_visible_note() {
    use maki_agent::tools::interpreter_bridge::IMAGE_NOT_VISIBLE_NOTE;

    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_img_tool(&host);
    let src = format!(
        r#"maki.api.register_tool({{
            name = "img_caller",
            description = "test",
            schema = {MINIMAL_SCHEMA},
            audiences = {{ "main" }},
            handler = function(input, ctx)
                local out, err = maki.agent.call_tool(ctx, "img_probe", {{}})
                return err or out
            end
        }})"#
    );
    host.load_source("img_caller_plugin", &src).unwrap();
    let out = exec_tool_in(
        &reg,
        "img_caller",
        serde_json::json!({}),
        Some(Arc::clone(&reg)),
    )
    .unwrap();
    assert_eq!(out, format!("[image: test 1x1] ({IMAGE_NOT_VISIBLE_NOTE})"));
}

#[test]
fn view_image_tool_returns_image_output() {
    use base64::Engine as _;

    let (reg, _host) = builtin_host("view_image");

    // The code_execution bridge flattens output to text, so view_image is
    // pointless from the interpreter.
    let audience = reg.get("view_image").unwrap().tool.audience();
    assert!(audience.contains(maki_agent::tools::ToolAudience::MAIN));
    assert!(!audience.contains(maki_agent::tools::ToolAudience::INTERPRETER));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tiny.png");
    let img = image::DynamicImage::new_rgb8(4, 2);
    img.save_with_format(&path, image::ImageFormat::Png)
        .unwrap();

    let out = exec_tool_output(
        &reg,
        "view_image",
        serde_json::json!({"path": path.to_str().unwrap()}),
    )
    .unwrap();
    let maki_agent::ToolOutput::Image { source, text } = out else {
        panic!("expected Image output, got {out:?}");
    };
    assert_eq!(source.media_type, maki_agent::ImageMediaType::Png);
    assert!(text.contains("tiny.png"), "caption: {text}");
    assert!(text.contains("4x2"), "caption: {text}");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&*source.data)
        .unwrap();
    assert_eq!(decoded, std::fs::read(&path).unwrap());
}

#[test]
fn view_image_tool_rejects_non_image() {
    let (reg, _host) = builtin_host("view_image");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "plain text").unwrap();
    let err = exec_tool_output(
        &reg,
        "view_image",
        serde_json::json!({"path": path.to_str().unwrap()}),
    )
    .unwrap_err();
    assert!(err.contains("not an image"), "got: {err}");
}

fn probe_output(data: &str) -> (image::ImageFormat, u32, u32) {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .unwrap();
    let format = reader.format().unwrap();
    let (w, h) = reader.into_dimensions().unwrap();
    (format, w, h)
}

#[test]
fn view_image_downscales_oversized_png_with_honest_caption() {
    let (reg, _host) = builtin_host("view_image");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide.png");
    image::DynamicImage::new_rgb8(2000, 100)
        .save_with_format(&path, image::ImageFormat::Png)
        .unwrap();

    let out = exec_tool_output(
        &reg,
        "view_image",
        serde_json::json!({"path": path.to_str().unwrap()}),
    )
    .unwrap();
    let maki_agent::ToolOutput::Image { source, text } = out else {
        panic!("expected Image output, got {out:?}");
    };
    assert_eq!(source.media_type, maki_agent::ImageMediaType::Png);
    assert!(text.contains("downscaled from 2000x100"), "caption: {text}");

    let (format, w, h) = probe_output(&source.data);
    assert_eq!(format, image::ImageFormat::Png);
    assert_eq!(w, 1568, "long edge must land exactly on the API limit");
    assert!(h <= 79, "aspect ratio broken: {w}x{h}");
    // Caption must report the dimensions actually shipped, not the original.
    assert!(text.contains(&format!("{w}x{h}")), "caption: {text}");
}

#[test]
fn view_image_oversized_gif_reencodes_to_png_first_frame() {
    let (reg, _host) = builtin_host("view_image");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("banner.gif");
    image::DynamicImage::new_rgb8(2000, 8)
        .save_with_format(&path, image::ImageFormat::Gif)
        .unwrap();

    let out = exec_tool_output(
        &reg,
        "view_image",
        serde_json::json!({"path": path.to_str().unwrap()}),
    )
    .unwrap();
    let maki_agent::ToolOutput::Image { source, text } = out else {
        panic!("expected Image output, got {out:?}");
    };
    // gif encoding is unsupported, so downscaling forces png; the caption
    // must confess the downscale and the lost animation.
    assert_eq!(source.media_type, maki_agent::ImageMediaType::Png);
    assert!(text.contains("downscaled from 2000x8"), "caption: {text}");
    assert!(text.contains("first frame only"), "caption: {text}");
    assert_eq!(probe_output(&source.data).0, image::ImageFormat::Png);
}

#[test]
fn view_image_small_gif_passes_through_unchanged() {
    use base64::Engine as _;

    let (reg, _host) = builtin_host("view_image");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tiny.gif");
    image::DynamicImage::new_rgb8(4, 2)
        .save_with_format(&path, image::ImageFormat::Gif)
        .unwrap();

    let out = exec_tool_output(
        &reg,
        "view_image",
        serde_json::json!({"path": path.to_str().unwrap()}),
    )
    .unwrap();
    let maki_agent::ToolOutput::Image { source, text } = out else {
        panic!("expected Image output, got {out:?}");
    };
    assert_eq!(source.media_type, maki_agent::ImageMediaType::Gif);
    assert!(
        !text.contains("first frame only"),
        "pass-through keeps animation, caption must not claim otherwise: {text}"
    );
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&*source.data)
        .unwrap();
    assert_eq!(
        decoded,
        std::fs::read(&path).unwrap(),
        "under-limit gif must ship byte-identical, not re-encoded"
    );
}

#[test]
fn interpreter_bridge_flattens_image_with_visibility_note() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_img_tool(&host);

    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    ctx.registry = Arc::clone(&reg);
    let out = runtime()
        .block_on(maki_agent::tools::interpreter_bridge::dispatch(
            &ctx,
            "img_probe",
            &serde_json::json!({}),
        ))
        .unwrap();
    assert!(out.starts_with("[image: test 1x1]"), "got: {out}");
    assert!(
        out.contains(maki_agent::tools::interpreter_bridge::IMAGE_NOT_VISIBLE_NOTE),
        "got: {out}"
    );
}

/// The sessions picker parks its command handler in a `win:recv` loop while a
/// `maki.async.run` task fetches the stored-session list. Queued async tasks
/// must run while the spawning handler is still parked, not wait for the next
/// unrelated lua-thread event.
#[test]
fn async_run_from_parked_command_handler_runs_promptly() {
    let mut host = PluginHost::new(fresh_registry()).unwrap();
    host.load_source(
        "p",
        r#"
        local parked
        maki.api.register_command({
            name = "/park",
            description = "parks forever",
            handler = function()
                maki.async.run(function()
                    maki.ui.flash("task-ran")
                end)
                maki.async.await(1, function(resume) parked = resume end)
            end,
        })
        "#,
    )
    .unwrap();
    let mut rx = host.take_ui_action_rx().unwrap();
    let handle = host.event_handle();
    handle.run_command(Arc::from("p"), Arc::from("/park"), String::new(), 0);

    let action = wait_next(&mut rx, Duration::from_secs(5))
        .expect("async.run task starved while its command handler was parked");
    assert!(matches!(action, maki_lua::UiAction::FlashFor { text: msg, .. } if msg == "task-ran"));
}

/// Job callbacks must fire while a detached command handler is parked
/// (the homepage `/standup` example: jobstart, then a `win:recv` loop).
#[test]
fn job_callbacks_fire_while_command_handler_parked() {
    let mut host = PluginHost::new(fresh_registry()).unwrap();
    host.load_source(
        "p",
        r#"
        local parked
        maki.api.register_command({
            name = "/stream",
            description = "streams job output while parked",
            handler = function()
                maki.fn.jobstart("echo hi", {
                    on_stdout = function(_, line) maki.ui.flash("job:" .. line) end,
                })
                maki.async.await(1, function(resume) parked = resume end)
            end,
        })
        "#,
    )
    .unwrap();
    let mut rx = host.take_ui_action_rx().unwrap();
    let handle = host.event_handle();
    handle.run_command(Arc::from("p"), Arc::from("/stream"), String::new(), 0);

    let action = wait_next(&mut rx, Duration::from_secs(5))
        .expect("job callbacks starved while command handler was parked");
    assert!(matches!(action, maki_lua::UiAction::FlashFor { text: msg, .. } if msg == "job:hi"));
}

/// The read tool requires offset and limit, so that the model states where
/// to start: with offset optional, it read from line 1 again and again.
mod read_tool_params {
    use super::*;

    const MISSING_LIMIT_ERR: &str = "invalid parameter 'limit': required";
    const OFFSET_HINT: &str = "Use offset=1 for the top of the file";
    const MAX_OUTPUT_LINES: i32 = 2000;

    #[test_case::test_case(serde_json::json!({ "path": "/tmp/foo.txt", "limit": 2 }) ; "left_out")]
    #[test_case::test_case(serde_json::json!({ "path": "/tmp/foo.txt", "offset": null, "limit": 2 }) ; "null")]
    fn missing_offset_says_how_to_read_from_the_top(input: Value) {
        let (reg, _host) = builtin_host("read");
        let entry = reg.get("read").expect("read registered");
        let err = entry
            .tool
            .parse(&input)
            .err()
            .expect("missing offset should fail");
        assert!(err.to_string().contains(OFFSET_HINT), "got: {err}");
    }

    #[test]
    fn offset_one_reads_from_the_first_line() {
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.txt");
        std::fs::write(&path, "line 1\nline 2\n").unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({ "path": path.to_str().unwrap(), "offset": 1, "limit": 2 }),
        );
        assert_eq!(out.as_deref(), Ok("1: line 1\n2: line 2"));
    }

    #[test]
    fn missing_limit_fails_parse() {
        let (reg, _host) = builtin_host("read");
        let entry = reg.get("read").expect("read registered");
        let err = entry
            .tool
            .parse(&serde_json::json!({ "path": "/tmp/foo.txt", "offset": 1 }))
            .err()
            .expect("missing limit should fail");
        assert!(err.to_string().contains(MISSING_LIMIT_ERR), "got: {err}");
        assert!(
            err.to_string()
                .contains("Use limit=0 to read the whole file"),
            "the hint must say how to read it all: {err}"
        );
    }

    #[test]
    fn both_offset_and_limit_present_parses() {
        let (reg, _host) = builtin_host("read");
        let entry = reg.get("read").expect("read registered");
        let result = entry.tool.parse(&serde_json::json!({
            "path": "/tmp/foo.txt",
            "offset": 1,
            "limit": 10
        }));
        assert!(result.is_ok(), "valid input should parse");
    }

    #[test]
    fn limit_zero_reads_to_end_with_right_aligned_line_numbers() {
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        let content = (1..=100i32)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &content).unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({
                "path": path.to_str().unwrap(),
                "offset": 1,
                "limit": 0
            }),
        );
        let out = out.expect("read should succeed");
        assert!(
            out.starts_with("  1: line 1\n"),
            "line 1 must be padded to the width of line 100, got: {out}"
        );
        assert!(
            out.ends_with("\n100: line 100"),
            "limit=0 should read to the end, got: {out}"
        );
    }

    #[test_case::test_case(-3, 0, "3: line 3\n4: line 4\n5: line 5" ; "last_lines")]
    #[test_case::test_case(-3, 2, "3: line 3\n4: line 4\n\n...\n\nTruncated lines: 5-5. Use offset=5 to read further." ; "limited_from_the_end")]
    #[test_case::test_case(-9, 0, "1: line 1\n2: line 2\n3: line 3\n4: line 4\n5: line 5" ; "more_than_the_file_has")]
    fn negative_offset_counts_from_the_end(offset: i32, limit: i32, expected: &str) {
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.txt");
        std::fs::write(&path, "line 1\nline 2\nline 3\nline 4\nline 5\n").unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({ "path": path.to_str().unwrap(), "offset": offset, "limit": limit }),
        );
        assert_eq!(out.as_deref(), Ok(expected));
    }

    #[test]
    fn limit_zero_respects_2000_cap() {
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.txt");
        // Write 2500 lines
        let content = (1..=2500i32)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &content).unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({
                "path": path.to_str().unwrap(),
                "offset": 1,
                "limit": 0
            }),
        );
        let out = out.expect("read should succeed");
        // limit=0 capped at 2000, so should have lines 1-2000
        assert!(out.contains("1: line 1"), "should start at line 1");
        assert!(
            out.contains("2000: line 2000"),
            "should include line 2000, got last lines: {}",
            out.split('\n').rev().take(5).collect::<Vec<_>>().join("\n")
        );
        assert!(
            !out.contains("2001: line 2001"),
            "should not include line 2001"
        );
        // Should have truncation hint
        assert!(
            out.contains("Truncated"),
            "should mention truncation, got: {out}"
        );
    }

    #[test]
    fn explicit_limit_above_cap_is_clamped() {
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.txt");
        let content = (1..=MAX_OUTPUT_LINES + 500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &content).unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({
                "path": path.to_str().unwrap(),
                "offset": 1,
                "limit": MAX_OUTPUT_LINES + 500
            }),
        );
        let out = out.expect("read should succeed");
        assert!(
            out.contains(&format!("{MAX_OUTPUT_LINES}: line {MAX_OUTPUT_LINES}")),
            "should include the last line within the cap, got: {out}"
        );
        assert!(
            !out.contains(&format!(
                "{}: line {}",
                MAX_OUTPUT_LINES + 1,
                MAX_OUTPUT_LINES + 1
            )),
            "explicit limit must be clamped to the cap, got: {out}"
        );
    }

    /// Reading the whole file used to fill the 512 MiB Lua heap that every
    /// plugin shares. The file is sparse, so the test stays cheap.
    #[cfg(unix)]
    #[test]
    fn file_bigger_than_lua_heap_with_one_huge_line() {
        const HEAD: &str = "first\nsecond\n";
        const OVER_LUA_HEAP: u64 = 600 * 1024 * 1024;
        const DEFAULT_MAX_LINE_BYTES: usize = 500;
        const DEFAULT_MAX_SINGLE_LINE_BYTES: usize = 8192;
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.log");
        std::fs::write(&path, HEAD).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(OVER_LUA_HEAP)
            .unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({ "path": path.to_str().unwrap(), "offset": 2, "limit": 2 }),
        );
        let huge_line_cut = "\0".repeat(DEFAULT_MAX_LINE_BYTES);
        let huge_line_bytes = OVER_LUA_HEAP - HEAD.len() as u64;
        assert_eq!(
            out,
            Ok(format!(
                "2: second\n3: {huge_line_cut}...\n\nLines cut at {DEFAULT_MAX_LINE_BYTES} bytes, the `...` at their end is not in the file: 3 ({huge_line_bytes} bytes). Read one alone (limit=1) for up to {DEFAULT_MAX_SINGLE_LINE_BYTES} bytes of it."
            ))
        );
    }

    #[test_case::test_case(2000, 2000, "" ; "comes_whole")]
    #[test_case::test_case(9000, 8192, "...\n\nLines cut at 8192 bytes, the `...` at their end is not in the file: 2 (9000 bytes)." ; "is_cut_at_its_own_limit")]
    fn a_line_read_alone(line_bytes: usize, kept_bytes: usize, tail: &str) {
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.txt");
        std::fs::write(&path, format!("short\n{}\n", "x".repeat(line_bytes))).unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({ "path": path.to_str().unwrap(), "offset": 2, "limit": 1 }),
        );
        assert_eq!(out, Ok(format!("2: {}{tail}", "x".repeat(kept_bytes))));
    }

    #[test]
    fn offset_beyond_file_says_past_end_instead_of_empty() {
        const NOTE: &str = "offset 100 is past the end of the file (10 lines)";
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.txt");
        let content = (1..=10i32)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &content).unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({
                "path": path.to_str().unwrap(),
                "offset": 100,
                "limit": 10
            }),
        );
        let out = out.expect("read should succeed");
        assert!(out.contains(NOTE), "got: {out}");
    }

    #[test]
    fn empty_file_says_so_instead_of_empty() {
        const NOTE: &str = "(empty file)";
        let (reg, _host) = builtin_host("read");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.txt");
        std::fs::write(&path, "").unwrap();

        let out = exec_tool(
            &reg,
            "read",
            serde_json::json!({
                "path": path.to_str().unwrap(),
                "offset": 1,
                "limit": 0
            }),
        )
        .expect("read should succeed");
        assert_eq!(out, NOTE);
    }
}

#[test]
fn jobwait_reentrant_self_wait_in_on_exit() {
    let (reg, host) = builtins_host();
    let session = maki_storage::id::MakiId::generate();
    let src = format!(
        r#"
local job_id
maki.api.register_tool({{
    name = "start_self_wait_job",
    description = "session job whose on_exit reenters jobwait on itself",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        job_id = maki.fn.jobstart("sleep 1", {{
            scope = {{ session = "{session}" }},
            on_exit = function(id, code)
                local res, err = maki.fn.jobwait(id, 2000)
                if not res then
                    error("self-wait failed: " .. err)
                end
                if res.exit_code ~= code then
                    error("self-wait code mismatch")
                end
            end,
        }})
        return tostring(job_id)
    end,
}})
maki.api.register_tool({{
    name = "wait_self_wait_job",
    description = "outer wait like monitor_wait",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local res, err = maki.fn.jobwait(job_id, 10000)
        if not res then
            return {{ llm_output = "error: " .. err, is_error = true }}
        end
        return "exit:" .. tostring(res.exit_code)
    end,
}})
"#
    );
    host.load_source("selfwait", &src).unwrap();

    exec_tool(&reg, "start_self_wait_job", json!({})).unwrap();
    let out = exec_tool(&reg, "wait_self_wait_job", json!({})).unwrap();
    assert_eq!(
        out, "exit:0",
        "reentrant self-wait must not poison the outer wait"
    );
    let after = exec_tool(&reg, "wait_self_wait_job", json!({})).unwrap();
    assert!(
        after.starts_with("exit:"),
        "VM must stay usable, got: {after}"
    );
}

#[test]
fn jobwait_returns_after_session_end_kill() {
    let (reg, host) = builtins_host();
    let session = maki_storage::id::MakiId::generate();
    let dir = tempfile::tempdir().unwrap();
    let parked_path = dir.path().join("parked");
    let src = format!(
        r#"
maki.api.register_tool({{
    name = "wait_long_job",
    description = "parks in jobwait until the session ends",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        -- jobwait checks the job's output channel out of the store, so only
        -- a parked jobwait can run this callback. The marker is proof the
        -- wait is really parked, where a sleep would just be a guess.
        local id = maki.fn.jobstart("echo parked; exec sleep 30", {{
            scope = {{ session = "{session}" }},
            on_stdout = function() maki.fs.write("{parked}", "parked") end,
        }})
        local res, err = maki.fn.jobwait(id, 25000)
        if not res then
            return {{ llm_output = "error: " .. err, is_error = true }}
        end
        return "exit:" .. tostring(res.exit_code)
    end,
}})
"#,
        parked = parked_path.display(),
    );
    host.load_source("endkill", &src).unwrap();

    let reg2 = Arc::clone(&reg);
    let wait_handle =
        std::thread::spawn(move || exec_tool(&reg2, "wait_long_job", json!({})).unwrap());
    poll_until("jobwait never parked", || {
        parked_path.exists().then_some(())
    });
    end_session(&host, session, SessionEndReason::Shutdown);
    let out = wait_handle.join().expect("wait thread must not panic");
    assert!(
        out.starts_with("exit:"),
        "parked jobwait must collect the exit of the killed job, got: {out}"
    );
}

#[test]
fn jobwait_callback_error_still_delivers_exit() {
    let (reg, host) = builtins_host();
    let session = maki_storage::id::MakiId::generate();
    let src = format!(
        r#"
local job_id
maki.api.register_tool({{
    name = "start_boom_job",
    description = "job whose on_stdout raises",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        job_id = maki.fn.jobstart("echo one; echo two; echo three", {{
            scope = {{ session = "{session}" }},
            on_stdout = function(_, line)
                if line == "two" then
                    error("boom on stdout")
                end
            end,
        }})
        return tostring(job_id)
    end,
}})
maki.api.register_tool({{
    name = "wait_boom_job",
    description = "waits past the failing callback",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local res, err = maki.fn.jobwait(job_id, 10000)
        if not res then
            return {{ llm_output = "error: " .. err, is_error = true }}
        end
        return "exit:" .. tostring(res.exit_code) .. "|stdout:" .. tostring(res.stdout)
    end,
}})
"#
    );
    host.load_source("boomjob", &src).unwrap();
    exec_tool(&reg, "start_boom_job", json!({})).unwrap();
    let out = exec_tool(&reg, "wait_boom_job", json!({})).unwrap();
    assert!(
        out.starts_with("exit:0"),
        "a failing on_stdout must not swallow the exit, got: {out}"
    );
    let again = exec_tool(&reg, "wait_boom_job", json!({})).unwrap();
    assert!(
        again.starts_with("exit:"),
        "VM must stay usable, got: {again}"
    );
}

/// A key compared inside Lua is one the host never parses, so the source lint
/// is the only thing that can catch it, and it has to work through a real load.
#[test]
fn a_wrong_key_spelling_in_plugin_source_is_reported() {
    const SOURCE: &str = r#"local function on_key(ev) return ev.key == "<Escc>" end
return on_key"#;
    const SUGGESTION: &str = "<Esc>";
    let host = PluginHost::new(fresh_registry()).unwrap();
    host.load_source("keys_plugin", SOURCE).unwrap();

    let warning = host.take_key_warning().expect("a key warning");

    assert!(warning.starts_with(KEY_WARNING), "{warning}");
    assert!(warning.contains(SUGGESTION), "{warning}");
    assert_eq!(
        host.take_key_warning(),
        None,
        "taking has to empty, or a later reload reports this load's findings again"
    );
}

/// A key comparison lives wherever a plugin handles its keys, and past a page
/// of Lua that is a module. The hand-written config and what it `require`s
/// load through different paths than a package, and both have to be read.
#[test]
fn a_config_init_lua_and_the_modules_it_requires_are_linted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let maki_dir = tmp.path().join(".maki");
    std::fs::create_dir_all(maki_dir.join("lua")).unwrap();
    std::fs::write(
        maki_dir.join("lua").join("keys.lua"),
        "return function(ev) return ev.key == \"<Escc>\" end\n",
    )
    .unwrap();
    std::fs::write(
        maki_dir.join("init.lua"),
        "local on_key = require(\"keys\")\nlocal submit = \"<Tabb>\"\n",
    )
    .unwrap();

    let host = PluginHost::new(fresh_registry()).unwrap();
    let mut warnings = Vec::new();
    host.load_init_files(
        InitFiles::GlobalAndProject(maki_dir.join("init.lua")),
        &mut warnings,
    )
    .unwrap();

    let warning = host.take_key_warning().expect("a key warning");
    assert!(warning.contains("more in the log"), "both files: {warning}");
}

const SPAWN_TICKER_PLUGIN: &str = "spawn_ticker";
const SPAWN_OBSERVER_PLUGIN: &str = "spawn_observer";
const SPAWN_SETTLE_TICKS: u64 = 20;

/// Fires `SpawnTick` from a spawned loop, so the observer plugin can tell
/// whether the loop is still alive.
const SPAWN_TICKER: &str = r#"
maki.async.spawn(function()
    while true do
        maki.api.exec_autocmds("SpawnTick")
        maki.async.sleep(1)
    end
end)
"#;

const SPAWN_OBSERVER: &str = r#"
local state = { own = 0, ticks = 0, armed = 0, hooks = 0 }
maki.api.create_autocmd("SpawnTick", { callback = function() state.ticks = state.ticks + 1 end })
maki.api.create_autocmd("SpawnArmed", { callback = function() state.armed = state.armed + 1 end })
maki.api.create_autocmd("SpawnCancelHook", { callback = function() state.hooks = state.hooks + 1 end })
maki.async.spawn(function()
    while true do
        state.own = state.own + 1
        maki.async.sleep(1)
    end
end)
local own_during_load = state.own
maki.api.register_tool({
    name = "spawn_probe",
    description = "reports the spawned counters",
    schema = { type = "object", properties = {}, additionalProperties = false },
    audiences = { "main" },
    handler = function()
        return string.format("%d %d %d %d %d", own_during_load, state.own, state.ticks, state.armed, state.hooks)
    end,
})
"#;

struct SpawnProbe {
    own_during_load: u64,
    own: u64,
    ticks: u64,
    armed: u64,
    cancel_hooks: u64,
}

fn spawn_probe(reg: &ToolRegistry) -> SpawnProbe {
    let out = exec_tool(reg, "spawn_probe", json!({})).unwrap();
    let mut counts = out.split_whitespace().map(|n| n.parse().unwrap());
    let mut next = || counts.next().unwrap();
    SpawnProbe {
        own_during_load: next(),
        own: next(),
        ticks: next(),
        armed: next(),
        cancel_hooks: next(),
    }
}

fn spawn_host() -> (Arc<ToolRegistry>, PluginHost) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(SPAWN_OBSERVER_PLUGIN, SPAWN_OBSERVER)
        .unwrap();
    (reg, host)
}

/// You can't wait for "never", so the observer's own loop is the clock. It
/// sleeps as long as the ticker's, so after {SPAWN_SETTLE_TICKS} more rounds
/// a live ticker would surely have fired.
fn assert_no_ticks_after(reg: &ToolRegistry, from: &SpawnProbe) {
    let later = poll_until("the observer's loop keeps going", || {
        let probe = spawn_probe(reg);
        (probe.own > from.own + SPAWN_SETTLE_TICKS).then_some(probe)
    });
    assert_eq!(later.ticks, from.ticks);
}

fn poll_ticking(reg: &ToolRegistry, what: &str) -> SpawnProbe {
    poll_until(what, || {
        let probe = spawn_probe(reg);
        (probe.ticks > 0).then_some(probe)
    })
}

const SPAWN_LOAD_ERROR: &str = "spawn load boom";

/// The top level registers its spawns before a load raises, so the rollback
/// has to stop them, and the cancel mark it leaves must not stop the next
/// clean load from spawning.
#[test]
fn a_spawned_task_lives_from_a_clean_load_to_its_unload() {
    let (reg, host) = spawn_host();
    let failing = format!("{SPAWN_TICKER}\nerror({SPAWN_LOAD_ERROR:?})");
    let err = host
        .load_source(SPAWN_TICKER_PLUGIN, &failing)
        .expect_err("the load raises")
        .to_string();
    assert!(err.contains(SPAWN_LOAD_ERROR), "got: {err}");
    let failed = spawn_probe(&reg);
    assert_eq!(failed.ticks, 0);
    assert_no_ticks_after(&reg, &failed);

    host.load_source(SPAWN_TICKER_PLUGIN, SPAWN_TICKER).unwrap();
    let running = poll_ticking(&reg, "a clean load spawns");
    assert_eq!(running.own_during_load, 0, "a spawn waits for its load");

    host.unload(SPAWN_TICKER_PLUGIN).unwrap();
    assert_no_ticks_after(&reg, &spawn_probe(&reg));
}

const SPAWN_SUBJECT_PLUGIN: &str = "spawn_subject";

/// The parked runs outlive [`CANCEL_TEST_TIMEOUT`] but not their 60s
/// deadline, so a drain that waited for them would fail the test.
const SPAWN_QUEUER: &str = r#"
maki.async.spawn(function()
    for _ = 1, 4 do
        maki.async.run(function() maki.async.sleep(50000) end)
    end
    while true do
        maki.async.run(function() maki.api.exec_autocmds("SpawnTick") end)
        maki.async.sleep(1)
    end
end)
"#;

const SPAWN_SPINNER: &str = r#"
maki.async.spawn(function()
    while true do
        maki.api.exec_autocmds("SpawnTick")
        maki.async.sleep(0)
    end
end)
"#;

const SPAWN_HOOK_RESPAWNER: &str = r#"
maki.async.spawn(function()
    maki.async.on_cancel(function()
        maki.async.spawn(function()
            while true do
                maki.api.exec_autocmds("SpawnTick")
                maki.async.sleep(1)
            end
        end)
        maki.api.exec_autocmds("SpawnCancelHook")
    end)
    maki.api.exec_autocmds("SpawnArmed")
    maki.async.sleep(3600000)
end)
"#;

/// A spawn holds no drain slot and has no deadline. Next to an endless loop,
/// maki stays responsive only because the runs it queues are detached and
/// the loop yields. The work runs off the test thread, so a host that stops
/// answering fails the test instead of hanging it.
#[test_case::test_case(SPAWN_QUEUER ; "queueing_parked_runs")]
#[test_case::test_case(SPAWN_SPINNER ; "spinning_on_sleep_zero")]
fn a_spawned_loop_never_blocks_calls_loads_or_unloads(subject: &'static str) {
    let (reg, host) = spawn_host();
    host.load_source(SPAWN_SUBJECT_PLUGIN, subject).unwrap();

    let (tx, rx) = sync_channel(1);
    std::thread::spawn(move || {
        poll_ticking(&reg, "the loop ticks");
        host.load_source(SPAWN_TICKER_PLUGIN, SPAWN_TICKER).unwrap();
        host.unload(SPAWN_SUBJECT_PLUGIN).unwrap();
        tx.send(()).ok();
    });
    rx.recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the host must keep answering beside the loop");
}

/// An unloaded plugin's `on_cancel` hook still runs, and a task it spawned
/// would never end. A reload right after the unload lifts the cancel mark,
/// so it must not beat the old instance's hook.
#[test_case::test_case(false ; "unload")]
#[test_case::test_case(true ; "unload_then_reload")]
fn an_on_cancel_hook_of_an_unloaded_spawn_cannot_spawn_again(reload: bool) {
    let (reg, host) = spawn_host();
    host.load_source(SPAWN_SUBJECT_PLUGIN, SPAWN_HOOK_RESPAWNER)
        .unwrap();
    poll_until("the spawn arms its hook", || {
        (spawn_probe(&reg).armed > 0).then_some(())
    });

    host.unload(SPAWN_SUBJECT_PLUGIN).unwrap();
    if reload {
        host.load_source(SPAWN_SUBJECT_PLUGIN, SPAWN_HOOK_RESPAWNER)
            .unwrap();
    }
    let hooked = poll_until("the unloaded spawn's hook runs", || {
        let probe = spawn_probe(&reg);
        (probe.cancel_hooks > 0).then_some(probe)
    });
    assert_eq!(hooked.ticks, 0);
    assert_no_ticks_after(&reg, &hooked);
}

const NET_PLUGIN: &str = "net_conn";
const NET_LOOPBACK: &str = "127.0.0.1";
const NET_PING: &str = "ping";
/// Big enough to fill the send and receive buffers on loopback, so the
/// write has to park until the peer reads.
const NET_PARKING_WRITE_BYTES: usize = 16 * 1024 * 1024;

/// The private host allowlist is global to the process. Every test sets the
/// same entry, so tests running side by side never undo each other.
fn net_listener() -> (TcpListener, u16, PluginPermissions) {
    set_allowed_private_hosts(&[NET_LOOPBACK.to_owned()]);
    let listener = TcpListener::bind((NET_LOOPBACK, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut perms = PluginPermissions::trusted();
    perms.set_net_hosts(Some(Arc::from(vec![format!("{NET_LOOPBACK}:{port}")])));
    (listener, port, perms)
}

/// The peer waits for `go` before it reads, so a big write from the plugin
/// stays stuck until the test says so. Sends back how many bytes arrived.
fn bytes_until_eof(listener: TcpListener, go: Receiver<()>) -> Receiver<usize> {
    let (tx, rx) = sync_channel(1);
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        go.recv().ok();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).unwrap();
        tx.send(got.len()).ok();
    });
    rx
}

fn net_plugin_src(port: u16, body: &str) -> String {
    format!(
        r#"
local state = {{ reply = "" }}
local function tool(name, handler)
    maki.api.register_tool({{
        name = name,
        description = name,
        schema = {{ type = "object", properties = {{}}, additionalProperties = false }},
        audiences = {{ "main" }},
        handler = handler,
    }})
end
tool("net_reply", function() return state.reply end)
local PORT = {port}
{body}
"#
    )
}

fn net_host(perms: PluginPermissions, src: &str) -> (Arc<ToolRegistry>, PluginHost) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source_with_permissions(NET_PLUGIN, src, perms)
        .unwrap();
    (reg, host)
}

fn poll_reply(reg: &ToolRegistry, what: &str) -> String {
    poll_until(what, || {
        let reply = exec_tool(reg, "net_reply", json!({})).unwrap();
        (!reply.is_empty()).then_some(reply)
    })
}

#[test]
fn a_spawned_task_echoes_over_maki_net_connect() {
    let (listener, port, perms) = net_listener();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; NET_PING.len()];
        stream.read_exact(&mut buf).unwrap();
        stream.write_all(&buf).unwrap();
    });
    let body = format!(
        r#"
maki.async.spawn(function()
    local conn, err = maki.net.connect("{NET_LOOPBACK}", PORT)
    if not conn then state.reply = err return end
    conn:write("{NET_PING}")
    local chunk, read_err = conn:read()
    state.reply = chunk or read_err
    conn:close()
end)
"#
    );
    let (reg, _host) = net_host(perms, &net_plugin_src(port, &body));
    assert_eq!(poll_reply(&reg, "the echo comes back"), NET_PING);
}

#[test]
fn cancelling_a_task_mid_write_closes_the_conn() {
    let (listener, port, perms) = net_listener();
    let (go, wait) = sync_channel(1);
    let received = bytes_until_eof(listener, wait);
    let body = format!(
        r#"
local task = maki.async.spawn(function()
    local conn = assert(maki.net.connect("{NET_LOOPBACK}", PORT))
    state.reply = "writing"
    conn:write(string.rep("a", {NET_PARKING_WRITE_BYTES}))
end)
tool("net_cancel", function()
    task:cancel()
    return "cancelled"
end)
"#
    );
    let (reg, _host) = net_host(perms, &net_plugin_src(port, &body));
    poll_reply(&reg, "the write starts");
    exec_tool(&reg, "net_cancel", json!({})).unwrap();
    go.send(()).unwrap();

    let got = received
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the cut write must close the conn");
    assert!(
        got < NET_PARKING_WRITE_BYTES,
        "the write was not cut: {got}"
    );
}

#[test]
fn a_handler_abandoned_mid_write_closes_the_conn() {
    let (listener, port, perms) = net_listener();
    let (go, wait) = sync_channel(1);
    let received = bytes_until_eof(listener, wait);
    let body = format!(
        r#"
tool("net_parked_write", function(_, ctx)
    ctx:set_deadline(1)
    local conn = assert(maki.net.connect("{NET_LOOPBACK}", PORT))
    conn:write(string.rep("a", {NET_PARKING_WRITE_BYTES}))
end)
"#
    );
    let (reg, _host) = net_host(perms, &net_plugin_src(port, &body));
    exec_tool(&reg, "net_parked_write", json!({})).unwrap_err();
    go.send(()).unwrap();

    let got = received
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the abandoned write must close the conn");
    assert!(
        got < NET_PARKING_WRITE_BYTES,
        "the write was not cut: {got}"
    );
}

#[test]
fn unloading_a_plugin_closes_the_conns_it_holds() {
    let (listener, port, perms) = net_listener();
    let (go, wait) = sync_channel(1);
    go.send(()).unwrap();
    let received = bytes_until_eof(listener, wait);
    let body = format!(
        r#"
local conn
tool("net_hold", function()
    conn = assert(maki.net.connect("{NET_LOOPBACK}", PORT))
    return "held"
end)
"#
    );
    let (reg, host) = net_host(perms, &net_plugin_src(port, &body));
    exec_tool(&reg, "net_hold", json!({})).unwrap();
    host.unload(NET_PLUGIN).unwrap();

    assert_eq!(
        received
            .recv_timeout(CANCEL_TEST_TIMEOUT)
            .expect("the unload must close the conn"),
        0
    );
}

const HEADLESS_UI_SRC: &str = r#"
maki.ui.flash("maki.ui is here headless too")
maki.api.register_tool({
    name = "ask_ui",
    description = "asks the UI something",
    schema = { type = "object", properties = {}, additionalProperties = false },
    audiences = { "main" },
    handler = function()
        local live, err = maki.session.live()
        return tostring(live) .. " " .. tostring(err)
    end,
})
"#;

/// `maki -p` and ACP run no UI loop. Before, a UI call there waited forever
/// for a reply nobody would send, so a regression hangs this test.
#[test]
fn a_ui_roundtrip_on_a_headless_host_fails_fast() {
    let reg = fresh_registry();
    let host = PluginHost::start(Arc::clone(&reg), Interaction::None, true).unwrap();
    host.load_source("headless_ui", HEADLESS_UI_SRC).unwrap();

    let reply = exec_tool(&reg, "ask_ui", json!({})).unwrap();
    assert_eq!(reply, format!("nil {NO_UI_ERR}"));
}

const BACKGROUND_NAME: &str = "ci-monitor";
const BACKGROUND_PLUGIN: &str = "background_monitor";
const OPTS_RECORDER: &str = "recorded the request options";
const CANCELLED_MSG: &str = "cancelled";
const STOPPED_BY_USER_ERR: &str = "stopped by user";
const PAID_TOOL_USE_ID: &str = "toolu_paid";
const PAID_TOOL_NAME: &str = "not_a_tool";
const PAID_TURN_INPUT: u64 = 1234;
const COST_DECIMALS: usize = 12;

/// The spawned task outlives the tool call that started it, so only the chat
/// session ending can take its session off the list.
fn background_monitor_src(sid: &str) -> String {
    format!(
        r#"
local sess
maki.api.register_tool({{
    name = "open_background",
    description = "opens a background session from a spawned task",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local gate = maki.async.semaphore(1)
        local opened = gate:acquire()
        local err
        maki.async.spawn(function()
            sess, err = maki.agent.session({{ session = "{sid}", name = "{BACKGROUND_NAME}" }})
            opened:release()
            if sess then maki.async.sleep(1000000000) end
        end)
        gate:acquire():release()
        return tostring(err)
    end,
}})
maki.api.register_tool({{
    name = "list_background",
    description = "lists the chat session's background sessions",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local parts = {{}}
        for _, s in ipairs(maki.agent.list({{ session = "{sid}" }})) do
            parts[#parts + 1] = table.concat({{ s.plugin, s.name, s.status, tostring(s.started_at > 0) }}, ":")
        end
        return table.concat(parts, ",")
    end,
}})
maki.api.register_tool({{
    name = "prompt_background",
    description = "prompts the open background session once",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local _, err = sess:prompt("check")
        return tostring(err)
    end,
}})
maki.api.register_tool({{
    name = "background_cost",
    description = "reports what the open background session has cost so far",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local cost = maki.agent.list({{ session = "{sid}" }})[1].cost
        return cost and string.format("%.{COST_DECIMALS}f", cost) or "nil"
    end,
}})
local prompting, prompt_err, prompt_settled
maki.api.register_tool({{
    name = "prompt_in_task",
    description = "prompts the open background session from a second spawned task",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        prompt_settled = maki.async.semaphore(1)
        local running = prompt_settled:acquire()
        prompting = maki.async.spawn(function()
            prompt_err = select(2, sess:prompt("check"))
            running:release()
        end)
        return ""
    end,
}})
maki.api.register_tool({{
    name = "close_background",
    description = "closes the open background session and reports how its prompt ended",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        sess:close()
        prompt_settled:acquire():release()
        return tostring(prompt_err)
    end,
}})
maki.api.register_tool({{
    name = "background_id",
    description = "the task id of the open background session",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        return maki.agent.list({{ session = "{sid}" }})[1].id
    end,
}})
maki.api.register_tool({{
    name = "await_prompt",
    description = "waits for the prompting task and reports how its prompt ended",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        prompt_settled:acquire():release()
        return tostring(prompt_err)
    end,
}})
maki.api.register_tool({{
    name = "cancel_prompt",
    description = "cancels the prompting task and lets it unwind",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        prompting:cancel()
        -- The cancel only wakes the task. One yield lets it unwind before we
        -- answer, so the test's next call already sees the prompt settled.
        maki.async.sleep(0)
        return ""
    end,
}})
"#
    )
}

/// A prompt that never ends would park the calling thread for good, so the
/// call runs on its own thread and a broken test fails after a timeout
/// instead of hanging the whole run.
fn call_on_thread(
    reg: &Arc<ToolRegistry>,
    name: &'static str,
    cancel: CancelToken,
) -> Receiver<Result<String, String>> {
    let (reply_tx, reply) = sync_channel(1);
    let reg = Arc::clone(reg);
    std::thread::spawn(move || {
        let mut ctx = maki_agent::tools::test_support::stub_ctx(&AgentMode::Build);
        ctx.cancel = cancel;
        reply_tx
            .send(exec_with_ctx(&reg, name, json!({}), &ctx))
            .ok();
    });
    reply
}

/// Pays for one turn that calls a tool, then parks the next request forever
/// and tells the test. So the prompt is cut mid-run with a paid turn behind it.
struct TurnThenPark {
    billed: AtomicBool,
    parked: Sender<()>,
}

impl TurnThenPark {
    fn install(seed: &AgentSeed) -> Receiver<()> {
        let (parked, parked_rx) = channel();
        seed.model_slot.store(Arc::new(ModelSlot {
            model: seed.model_slot.load().model.clone(),
            provider: Arc::new(Self {
                billed: AtomicBool::new(false),
                parked,
            }),
        }));
        parked_rx
    }
}

impl Provider for TurnThenPark {
    fn stream_message<'a>(
        &'a self,
        _: &'a Model,
        _: &'a [Message],
        _: &'a str,
        _: &'a Value,
        _: &'a UnboundedSender<ProviderEvent>,
        _: RequestOptions,
        _: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        if self.billed.swap(true, Ordering::SeqCst) {
            let _ = self.parked.send(());
            return Box::pin(std::future::pending());
        }
        Box::pin(async {
            Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_use(
                        PAID_TOOL_USE_ID,
                        PAID_TOOL_NAME,
                        json!({}),
                    )]
                    .into(),
                    ..Default::default()
                },
                usage: TokenUsage {
                    input: PAID_TURN_INPUT,
                    ..Default::default()
                },
                stop_reason: Some(StopReason::ToolUse),
                input_transformations: Vec::new(),
            })
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// A live chat session and the stream its host reads, where the sessions
/// plugins open on it report.
fn hosted_chat() -> (
    MakiId,
    SessionMailbox,
    Arc<AgentSeed>,
    UnboundedReceiver<Envelope>,
) {
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let (tx, events) = unbounded_channel();
    let mut seed = stub_seed(session);
    seed.events = EventSender::new(tx, 0);
    let seed = mailbox.publish_seed(seed);
    (session, mailbox, seed, events)
}

/// The paid turns the chat's stream was told about since the last look.
fn billed_turns(events: &mut UnboundedReceiver<Envelope>) -> Vec<TurnCompleteEvent> {
    iter::from_fn(|| events.try_recv().ok())
        .filter_map(|envelope| match envelope.event {
            AgentEvent::TurnComplete(turn) => Some(*turn),
            _ => None,
        })
        .collect()
}

/// Waits for the relay to hand on a paid turn. The relay is its own task, so
/// the provider being asked for the next turn says nothing about whether
/// anyone heard of the last one yet.
fn await_billed_turn(events: &mut UnboundedReceiver<Envelope>) -> TurnCompleteEvent {
    let deadline = Instant::now() + CANCEL_TEST_TIMEOUT;
    loop {
        let envelope = wait_next(events, deadline.saturating_duration_since(Instant::now()))
            .expect("the paid turn must reach the chat while the prompt still runs");
        if let AgentEvent::TurnComplete(turn) = envelope.event {
            return *turn;
        }
    }
}

/// The transcript the chat was last handed for task `id`.
fn handed_over_history(events: &mut UnboundedReceiver<Envelope>, id: &str) -> Option<Vec<Message>> {
    iter::from_fn(|| events.try_recv().ok())
        .filter_map(|envelope| match envelope.event {
            AgentEvent::SubagentHistory {
                tool_use_id,
                messages,
            } if tool_use_id == id => Some(messages),
            _ => None,
        })
        .last()
}

/// One task opens the session and stays alive, another prompts it and gets
/// cancelled. The cancel drops the prompt future mid-run, so nothing after its
/// `await` runs, yet the entry must still go back to idle. The paid turn has to
/// reach the chat before the cancel, because on quit the UI stops listening
/// before anything gets cancelled. Sending it again on the cancel would count
/// it twice.
#[test]
fn cancelled_background_prompt_goes_idle_and_bills_its_paid_turn() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let (session, _mailbox, seed, mut events) = hosted_chat();
    let parked = TurnThenPark::install(&seed);
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );

    exec_tool(&reg, "prompt_in_task", json!({})).unwrap();
    parked
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the prompt must reach its second turn");
    let turn = await_billed_turn(&mut events);
    assert!(
        billed_turns(&mut events).is_empty(),
        "one paid turn must reach the tab once"
    );
    assert_eq!(turn.usage.input, PAID_TURN_INPUT);
    let billed_cost = turn.cost.expect("the paid turn must have a price");
    let listed_cost = format!("{billed_cost:.COST_DECIMALS$}");
    assert_eq!(
        exec_tool(&reg, "background_cost", json!({})).unwrap(),
        listed_cost,
        "`/tasks` must show the paid turn while the prompt still runs"
    );

    exec_tool(&reg, "cancel_prompt", json!({})).unwrap();

    assert_eq!(
        exec_tool(&reg, "list_background", json!({})).unwrap(),
        format!("{BACKGROUND_PLUGIN}:{BACKGROUND_NAME}:idle:true")
    );
    assert_eq!(
        exec_tool(&reg, "background_cost", json!({})).unwrap(),
        listed_cost
    );
    assert!(
        billed_turns(&mut events).is_empty(),
        "the cancel must not bill the turn again"
    );
}

/// Esc in the task's tab reaches the session through the handle the event
/// loop holds, with no Lua-thread hop. The prompt it cuts short says so, not
/// "cancelled", so a monitor loop knows not to reopen. What it streamed
/// before the stop still reaches the tab's transcript: the plugin may never
/// close a stopped session, and nothing else would write it.
#[test]
fn stopping_a_plugin_task_from_the_tab_ends_its_prompt_as_stopped_by_user() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let (session, _mailbox, seed, mut events) = hosted_chat();
    let parked = TurnThenPark::install(&seed);
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );
    let id = exec_tool(&reg, "background_id", json!({})).unwrap();
    exec_tool(&reg, "prompt_in_task", json!({})).unwrap();
    parked
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the prompt must reach its second turn");

    host.event_handle().stop_task(session, &id);

    let ended = call_on_thread(&reg, "await_prompt", CancelToken::none())
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the stopped prompt must settle");
    assert_eq!(ended, Ok(STOPPED_BY_USER_ERR.to_owned()));
    let history = handed_over_history(&mut events, &id)
        .expect("the stopped prompt must hand its transcript to the tab");
    assert!(
        history.iter().any(|m| matches!(m.role, Role::Assistant)),
        "the paid turn must be in the transcript"
    );
    assert_eq!(exec_tool(&reg, "list_background", json!({})).unwrap(), "");
    assert_eq!(
        exec_tool(&reg, "prompt_background", json!({})).unwrap(),
        STOPPED_BY_USER_ERR
    );
}

/// The tab opens with the session, so the user can find and stop a monitor
/// that has not prompted yet.
#[test]
fn opening_a_background_session_shows_its_task_before_any_prompt() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let (session, _mailbox, _seed, mut events) = hosted_chat();
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );
    let id = exec_tool(&reg, "background_id", json!({})).unwrap();
    let opened: Vec<_> = iter::from_fn(|| events.try_recv().ok()).collect();
    let [
        Envelope {
            event: AgentEvent::SubagentOpened,
            subagent: Some(info),
            ..
        },
    ] = opened.as_slice()
    else {
        panic!("opening must announce exactly one task: {opened:?}");
    };
    assert_eq!(info.plugin.as_deref(), Some(BACKGROUND_PLUGIN));
    assert_eq!(info.parent_tool_use_id, id);
    assert_eq!(info.prompt, None);
}

/// Ending the chat session retires the monitor, but the plugin still holds
/// its handle. A prompt on it must stop before the model or the tab hears of
/// it, or a task queued behind it would run for a chat that is gone.
#[test]
fn a_retired_background_session_refuses_later_prompts() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let (session, _mailbox, seed, mut events) = hosted_chat();
    let parked = TurnThenPark::install(&seed);
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );
    end_session(&host, session, maki_lua::SessionEndReason::Delete);
    let reply = call_on_thread(&reg, "prompt_background", CancelToken::none())
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("a retired session must reject its next prompt");
    assert_eq!(reply, Ok(CANCELLED_MSG.to_owned()));
    assert!(parked.try_recv().is_err());
    let heard: Vec<AgentEvent> = iter::from_fn(|| events.try_recv().ok())
        .map(|envelope| envelope.event)
        .collect();
    assert!(
        matches!(heard.as_slice(), [AgentEvent::SubagentOpened]),
        "{heard:?}"
    );
    assert_eq!(exec_tool(&reg, "list_background", json!({})).unwrap(), "");
}

/// The provider parks the second turn forever, so only the close can end
/// this prompt, which then says the session closed. If `close` waited for it
/// instead, a `SessionEnd` callback that closes its own session would hang.
#[test]
fn closing_a_background_session_cancels_its_running_prompt() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let seed = mailbox.publish_seed(stub_seed(session));
    let parked = TurnThenPark::install(&seed);
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );
    exec_tool(&reg, "prompt_in_task", json!({})).unwrap();
    parked
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the prompt must reach its second turn");

    let closed = call_on_thread(&reg, "close_background", CancelToken::none())
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("close must not wait for the parked prompt");
    assert_eq!(closed, Ok(SESSION_CLOSED_ERR.to_owned()));
    assert_eq!(exec_tool(&reg, "list_background", json!({})).unwrap(), "");
}

/// A spawned task opens the session and lives on, so Esc on the handler that
/// prompts it only reaches the prompt because `prompt` watches the caller's
/// token. Otherwise the handler sits in the prompt until the host gives up on
/// it.
#[test]
fn cancelling_the_prompting_handler_cuts_its_background_prompt() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let seed = mailbox.publish_seed(stub_seed(session));
    let parked = TurnThenPark::install(&seed);
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );
    let (trigger, token) = CancelToken::new();
    let reply = call_on_thread(&reg, "prompt_background", token);

    parked
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the prompt must reach its second turn");
    trigger.cancel();

    let reply = reply
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the cancelled handler must settle");
    assert_eq!(reply, Ok(CANCELLED_MSG.to_owned()));
}

/// A spawned task holds the session in a parked prompt, so the handler queues
/// for the session lock. Esc must reach it there too, not only once its own
/// run starts.
#[test]
fn cancelling_a_handler_queued_behind_another_prompt_cuts_it() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let seed = mailbox.publish_seed(stub_seed(session));
    let parked = TurnThenPark::install(&seed);
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );
    exec_tool(&reg, "prompt_in_task", json!({})).unwrap();
    parked
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the first prompt must park holding the session");

    let (trigger, token) = CancelToken::new();
    let reply = call_on_thread(&reg, "prompt_background", token);
    trigger.cancel();

    let reply = reply
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the queued handler must settle");
    assert_eq!(reply, Ok(CANCELLED_MSG.to_owned()));
}

/// Hands the test the options of each request, then ends the prompt there.
struct OptsRecorder(Sender<RequestOptions>);

impl Provider for OptsRecorder {
    fn stream_message<'a>(
        &'a self,
        _: &'a Model,
        _: &'a [Message],
        _: &'a str,
        _: &'a Value,
        _: &'a UnboundedSender<ProviderEvent>,
        opts: RequestOptions,
        _: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        let _ = self.0.send(opts);
        Box::pin(async {
            Err(AgentError::Tool {
                tool: OPTS_RECORDER.into(),
                message: OPTS_RECORDER.into(),
            })
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// The user can lower the effort while a monitor sits idle, and its next
/// prompt has to obey without being reopened.
#[test]
fn background_prompt_is_capped_by_the_chat_settings_of_that_moment() {
    const OPENED_UNDER: RequestOptions = RequestOptions {
        thinking: ThinkingConfig::Adaptive,
        fast: false,
        display: ThinkingDisplay::Summarized,
    };
    const LOWERED_TO: RequestOptions = RequestOptions {
        thinking: ThinkingConfig::Off,
        fast: false,
        display: ThinkingDisplay::Summarized,
    };
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let seed = mailbox.publish_seed(stub_seed(session));
    let (opts_tx, opts_rx) = channel();
    seed.model_slot.store(Arc::new(ModelSlot {
        model: seed.model_slot.load().model.clone(),
        provider: Arc::new(OptsRecorder(opts_tx)),
    }));
    seed.chat.set(OPENED_UNDER, &AgentMode::Build);
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();
    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );

    seed.chat.set(LOWERED_TO, &AgentMode::Build);
    exec_tool(&reg, "prompt_background", json!({})).unwrap();

    assert_eq!(opts_rx.try_recv(), Ok(LOWERED_TO));
}

const SCRIBBLE_PLUGIN: &str = "background_scribbler";
const SCRIBBLE_TOOL: &str = "background_scribble";
const SCRIBBLE_ENTRY: &str = "scribble_in_background";
const CALL_ONCE_TOOL_USE_ID: &str = "toolu_call_once";
const SCRIBBLED: &str = "scribbled";
const CALL_ONCE_DONE: &str = "done";
const PLAN_FILE: &str = "plan.md";

/// A background session dispatches through the global registry, so the write
/// tool has to live there. No other test uses these names, so even `cargo test`,
/// which runs tests side by side in one process, can't load or unload them
/// under our feet.
fn scribbler_src(sid: &str) -> String {
    format!(
        r#"
maki.api.register_tool({{
    name = "{SCRIBBLE_TOOL}",
    description = "writes a file",
    schema = {{ type = "object", properties = {{ path = {{ type = "string" }} }}, required = {{ "path" }} }},
    permission = "fs_write",
    permission_scopes = "path",
    mutable_path = "path",
    audiences = {{ "general_sub" }},
    handler = function(input)
        assert(maki.fs.write(input.path, "{SCRIBBLED}"))
        return "{SCRIBBLED}"
    end,
}})
maki.api.register_tool({{
    name = "{SCRIBBLE_ENTRY}",
    description = "prompts a background session that has the write tool",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local tools = assert(maki.agent.tools({{ session = "{sid}", audience = "general_sub", only = {{ "{SCRIBBLE_TOOL}" }} }}))
        local sess = assert(maki.agent.session({{ session = "{sid}", tools = tools }}))
        local _, err = sess:prompt("scribble")
        sess:close()
        return tostring(err)
    end,
}})
"#
    )
}

/// Asks for one tool call, then answers every later request with plain text.
/// The test gets a copy of each request.
struct CallOnce {
    tool: &'static str,
    input: Value,
    asked: AtomicBool,
    requests: Sender<Vec<Message>>,
}

impl CallOnce {
    fn install(seed: &AgentSeed, tool: &'static str, input: Value) -> Receiver<Vec<Message>> {
        let (requests, requests_rx) = channel();
        seed.model_slot.store(Arc::new(ModelSlot {
            model: seed.model_slot.load().model.clone(),
            provider: Arc::new(Self {
                tool,
                input,
                asked: AtomicBool::new(false),
                requests,
            }),
        }));
        requests_rx
    }
}

impl Provider for CallOnce {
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
        let _ = self.requests.send(messages.to_vec());
        let (block, stop) = if self.asked.swap(true, Ordering::SeqCst) {
            (
                ContentBlock::Text {
                    text: CALL_ONCE_DONE.into(),
                },
                StopReason::EndTurn,
            )
        } else {
            (
                ContentBlock::tool_use(CALL_ONCE_TOOL_USE_ID, self.tool, self.input.clone()),
                StopReason::ToolUse,
            )
        };
        Box::pin(async move {
            Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![block].into(),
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

fn tool_result_text(request: &[Message]) -> &str {
    request
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .expect("the second request must carry the write's result")
}

/// Plan mode used to reach background sessions as is. The plan prompt landed in
/// a monitor's history, and the plan file was the one file it could write
/// without asking. We aim at the plan file because that was the hole.
#[test]
fn background_session_never_plans_and_cannot_write_while_the_chat_does() {
    let dir = tempfile::TempDir::new().unwrap();
    let plan = dir.path().join(PLAN_FILE);
    let reg = Arc::clone(ToolRegistry::global_arc());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let seed = mailbox.publish_seed(stub_seed(session));
    let requests = CallOnce::install(
        &seed,
        SCRIBBLE_TOOL,
        json!({ "path": plan.display().to_string() }),
    );
    seed.chat
        .set(RequestOptions::default(), &AgentMode::Plan(plan.clone()));
    host.load_source(SCRIBBLE_PLUGIN, &scribbler_src(&session.to_string()))
        .unwrap();

    let reply = exec_tool(&reg, SCRIBBLE_ENTRY, json!({}));
    host.unload(SCRIBBLE_PLUGIN).unwrap();

    assert_eq!(reply, Ok("nil".to_owned()));
    let first = requests.try_recv().unwrap();
    assert!(
        !format!("{first:?}").contains(&plan.display().to_string()),
        "the plan prompt reached a background session: {first:?}"
    );
    assert_eq!(
        tool_result_text(&requests.try_recv().unwrap()),
        BACKGROUND_PLAN_WRITE_DENIED
    );
    assert!(!plan.exists());
}

const PARK_PLUGIN: &str = "background_parker";
const PARK_TOOL: &str = "background_park";
const PARK_ENTRY: &str = "cut_background_prompt_mid_tool";

/// Global registry for the same reason as [`scribbler_src`]. The first prompt
/// is cut by cancelling its task once the tool runs, so the run future drops
/// with the tool call recorded and no result behind it.
fn parker_src(sid: &str) -> String {
    format!(
        r#"
local in_tool, parked
maki.api.register_tool({{
    name = "{PARK_TOOL}",
    description = "parks until the test is done",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "general_sub" }},
    handler = function()
        in_tool:release()
        parked:acquire():release()
    end,
}})
maki.api.register_tool({{
    name = "{PARK_ENTRY}",
    description = "cuts a background prompt while its tool runs, then prompts again",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local tools = assert(maki.agent.tools({{ session = "{sid}", audience = "general_sub", only = {{ "{PARK_TOOL}" }} }}))
        local sess = assert(maki.agent.session({{ session = "{sid}", tools = tools }}))
        local gate = maki.async.semaphore(1)
        in_tool = gate:acquire()
        parked = maki.async.semaphore(1)
        local unpark = parked:acquire()
        local first = maki.async.spawn(function() sess:prompt("first") end)
        gate:acquire():release()
        first:cancel()
        local r, err = sess:prompt("second")
        unpark:release()
        sess:close()
        return tostring(err) .. ":" .. tostring(r and r.text)
    end,
}})
"#
    )
}

fn unanswered_tool_uses(request: &[Message]) -> Vec<&str> {
    request
        .iter()
        .enumerate()
        .flat_map(|(i, m)| {
            let next = request.get(i + 1).map_or(&[][..], |n| &n.content[..]);
            m.tool_uses().map(|(id, _, _)| id).filter(move |id| {
                !next.iter().any(
                    |b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id),
                )
            })
        })
        .collect()
}

/// A cancelled task drops its prompt future mid-run, so the agent never gets
/// to close the tool call it already recorded. The session stays usable, and
/// a provider rejects a request with a tool call nobody answered.
#[test]
fn prompt_after_a_prompt_dropped_mid_tool_sends_no_dangling_tool_calls() {
    let reg = Arc::clone(ToolRegistry::global_arc());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let seed = mailbox.publish_seed(stub_seed(session));
    let requests = CallOnce::install(&seed, PARK_TOOL, json!({}));
    host.load_source(PARK_PLUGIN, &parker_src(&session.to_string()))
        .unwrap();

    let reply = call_on_thread(&reg, PARK_ENTRY, CancelToken::none())
        .recv_timeout(CANCEL_TEST_TIMEOUT)
        .expect("the second prompt must settle");
    host.unload(PARK_PLUGIN).unwrap();

    assert_eq!(reply, Ok(format!("nil:{CALL_ONCE_DONE}")));
    let second = requests
        .try_iter()
        .last()
        .expect("the second prompt must reach the provider");
    assert_eq!(unanswered_tool_uses(&second), Vec::<&str>::new());
}

#[test]
fn background_session_is_listed_until_its_chat_session_ends() {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let _seed = mailbox.publish_seed(stub_seed(session));
    host.load_source(
        BACKGROUND_PLUGIN,
        &background_monitor_src(&session.to_string()),
    )
    .unwrap();

    assert_eq!(
        exec_tool(&reg, "open_background", json!({})).unwrap(),
        "nil"
    );
    assert_eq!(
        exec_tool(&reg, "list_background", json!({})).unwrap(),
        format!("{BACKGROUND_PLUGIN}:{BACKGROUND_NAME}:idle:true")
    );

    end_session(&host, session, SessionEndReason::Shutdown);

    assert_eq!(exec_tool(&reg, "list_background", json!({})).unwrap(), "");
}

/// Opened straight from a tool handler, so the opening task is the tool
/// call. The monitor source is loaded a second time under another name, so
/// its list tool survives the opener's unload.
#[test_case::test_case("task", false ; "task_scope_ends_with_the_handler")]
#[test_case::test_case("session", true ; "session_scope_outlives_the_handler")]
fn background_session_scope_decides_what_ends_it(scope: &str, outlives_handler: bool) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let _seed = mailbox.publish_seed(stub_seed(session));
    let src = format!(
        r#"maki.api.register_tool({{
    name = "open_scoped",
    description = "opens a background session with the given scope",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function()
        local _, err = maki.agent.session({{ session = "{session}", name = "{BACKGROUND_NAME}", scope = "{scope}" }})
        return tostring(err)
    end,
}})"#
    );
    host.load_source(BACKGROUND_PLUGIN, &src).unwrap();
    host.load_source("lister", &background_monitor_src(&session.to_string()))
        .unwrap();
    let listed = if outlives_handler {
        format!("{BACKGROUND_PLUGIN}:{BACKGROUND_NAME}:idle:true")
    } else {
        String::new()
    };

    assert_eq!(exec_tool(&reg, "open_scoped", json!({})).unwrap(), "nil");
    assert_eq!(
        exec_tool(&reg, "list_background", json!({})).unwrap(),
        listed
    );

    host.unload(BACKGROUND_PLUGIN).unwrap();

    assert_eq!(exec_tool(&reg, "list_background", json!({})).unwrap(), "");
}

/// A host where `edit` (declares `fs_write`), the inert tool (declares `{}`),
/// `echo_` and a second tool declaring nothing are registered, plus a plugin
/// holding only `agent` whose `open_reaching` tool calls
/// `maki.agent.session({session_args})` and returns the error, or "nil" when
/// the session opened.
fn reach_probe_host(session_args: &str) -> (Arc<ToolRegistry>, PluginHost) {
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(
        "tool_owner",
        &format!("{EDIT_TOOL_SRC}\n{ECHO_PLUGIN}\n{INERT_TOOL_SRC}\n{SECOND_UNDECLARED_SRC}"),
    )
    .unwrap();
    let mut perms = maki_lua::PluginPermissions::denied();
    perms.set(maki_lua::Permission::Agent, true);
    let src = format!(
        r#"maki.api.register_tool({{
    name = "open_reaching",
    description = "opens a session with the given reach",
    schema = {MINIMAL_SCHEMA},
    audiences = {{ "main" }},
    handler = function(_, ctx)
        local _, err = maki.agent.session({session_args})
        return tostring(err)
    end,
}})"#
    );
    host.load_source_with_permissions(BACKGROUND_PLUGIN, &src, perms)
        .unwrap();
    (reg, host)
}

/// Nobody answers a prompt in a session of the plugin's own, so what it can
/// reach is priced like a hook on the same tool. MCP reaches whatever its
/// servers do, which is nothing on a chat without any.
#[test_case::test_case(r#"{ { name = "edit" } }"#, false, false, "edit (fs_write)" ; "a_declared_capability_costs_itself")]
#[test_case::test_case(r#"{ { name = "echo_" } }"#, false, false, UNDECLARED_REACH ; "undeclared_reach_costs_everything")]
#[test_case::test_case("nil", true, true, MCP_HINT ; "mcp_costs_everything")]
#[test_case::test_case("nil", true, false, "nil" ; "mcp_without_servers_costs_nothing")]
#[test_case::test_case(r#"{ { name = "nobody_registered_this" } }"#, false, false, "nil" ; "an_unknown_name_never_dispatches")]
#[test_case::test_case(r#"{ { name = "inert_" } }"#, false, false, "nil" ; "an_inert_tool_costs_nothing")]
fn a_plugin_session_can_only_reach_what_its_plugin_holds(
    tools: &str,
    mcp: bool,
    servers: bool,
    expected: &str,
) {
    let result = open_reaching(tools, mcp, servers);

    assert!(result.contains(expected), "got: {result}");
}

/// Opens a session with {tools} from the `agent`-only plugin of
/// [`reach_probe_host`], and returns its error or "nil".
fn open_reaching(tools: &str, mcp: bool, servers: bool) -> String {
    let session = MakiId::generate();
    let mailbox = SessionMailbox::register(session);
    let mut seed = stub_seed(session);
    if servers {
        seed.mcp = Some(maki_agent::mcp::test_support::stub_session(&[]));
    }
    let _seed = mailbox.publish_seed(seed);
    let (reg, _host) = reach_probe_host(&format!(
        r#"{{ session = "{session}", tools = {tools}, mcp = {mcp} }}"#
    ));
    exec_tool(&reg, "open_reaching", json!({})).unwrap()
}

/// One error names every tool the plugin cannot pay for, with undeclared
/// tools sharing one clause, so the author fixes them in one edit. MCP was
/// not asked for, so its hint stays out.
#[test]
fn every_unpaid_tool_is_named_at_once() {
    let tools = format!(
        r#"{{ {{ name = "edit" }}, {{ name = "echo_" }}, {{ name = "{INERT_TOOL}" }}, {{ name = "{SECOND_UNDECLARED_TOOL}" }} }}"#
    );

    let result = open_reaching(&tools, false, false);

    assert!(result.contains(UNPAID_REACH_ERR), "got: {result}");
    assert!(!result.contains(MCP_HINT), "got: {result}");
    assert!(result.contains("edit (fs_write)"), "got: {result}");
    assert!(
        result.contains(&format!(
            "echo_, {SECOND_UNDECLARED_TOOL} {UNDECLARED_REACH}"
        )),
        "got: {result}"
    );
    assert!(
        result.contains(&format!(
            r#"except = {{ "edit", "echo_", "{SECOND_UNDECLARED_TOOL}" }}"#
        )),
        "got: {result}"
    );
}

/// The ctx form pays the same price whether or not a user could answer: a
/// prompt is no gate under YOLO or an allow rule, and a handler inside a
/// background session or under `maki -p` has nobody to ask anyway.
#[test_case::test_case(false ; "unanswerable_ctx")]
#[test_case::test_case(true ; "answerable_ctx")]
fn a_ctx_session_pays_for_reach_whoever_could_answer(answerable: bool) {
    let (reg, _host) = reach_probe_host(r#"ctx, { tools = { { name = "edit" } }, mcp = false }"#);
    let inv = reg
        .get("open_reaching")
        .unwrap()
        .tool
        .parse(&json!({}))
        .unwrap();
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    let (_answer_tx, answer_rx) = unbounded_channel::<String>();
    ctx.user_response_rx = answerable.then(|| Arc::new(tokio::sync::Mutex::new(answer_rx)));

    let result = runtime().block_on(inv.execute(&ctx)).output;

    let Ok(maki_agent::ToolOutput::Plain(text)) = result else {
        panic!("unexpected output: {result:?}");
    };
    assert!(text.text.contains("fs_write"), "got: {}", text.text);
}

/// One plugin process serves every tab, so each window and hint has to say
/// which tab it is for. A background agent's window should never pop up on
/// the tab the user is looking at.
mod session_owned_ui {
    use super::*;
    use maki_lua::test_support::wait_next;

    const PLUGIN: &str = "owned_ui";
    const OPEN_TOOL: &str = "open_owned";
    const HINT_TOOL: &str = "hint_owned";
    const COMMAND: &str = "/open_owned";
    const NO_OPEN_WIN: &str = "open_win never reached the UI";
    const OPEN_WIN_TIMEOUT: Duration = Duration::from_secs(30);
    const BAD_SESSION_ERR: &str = "open_win: bad session";
    const UNKNOWN_HINT_OPT_ERR: &str = "\"sesion\"";

    const SRC: &str = r#"
    local wins = {}
    local function open(opts)
        opts = opts or {}
        opts.focus = false
        table.insert(wins, maki.ui.open_win(maki.ui.buf({ scratch = true }), opts))
    end

    maki.api.register_tool({
        name = "open_owned",
        description = "opens a window",
        schema = {
            type = "object",
            properties = { opts = { type = "object" }, deferred = { type = "boolean" } },
        },
        handler = function(input)
            if input.deferred then
                maki.async.run(function() open(input.opts) end)
            else
                open(input.opts)
            end
            return ""
        end,
    })

    maki.api.register_tool({
        name = "hint_owned",
        description = "sets a hint",
        schema = { type = "object", properties = { opts = { type = "object" } } },
        handler = function(input)
            maki.ui.set_status_hint({ { "hint", "" } }, input.opts)
            return ""
        end,
    })

    maki.api.register_command({
        name = "/open_owned",
        description = "opens a window",
        handler = function() open(nil) end,
    })
    "#;

    fn host() -> (Arc<ToolRegistry>, PluginHost) {
        let reg = fresh_registry();
        let host = PluginHost::new(Arc::clone(&reg)).unwrap();
        host.load_source(PLUGIN, SRC).unwrap();
        (reg, host)
    }

    fn ctx_in(session: MakiId) -> ToolContext {
        let mut ctx = maki_agent::tools::test_support::stub_ctx(&AgentMode::Build);
        ctx.session_id = Some(SessionRef::from_id(session));
        ctx
    }

    fn for_session(session: impl ToString) -> Value {
        json!({ "opts": { "session": session.to_string() } })
    }

    /// Waits, since a `maki.async.run` window opens after the call returns.
    fn opened_window(
        ui: &mut UnboundedReceiver<maki_lua::UiAction>,
    ) -> (Option<MakiId>, UnboundedReceiver<WinCommand>) {
        loop {
            if let maki_lua::UiAction::OpenWin {
                session, cmd_rx, ..
            } = wait_next(ui, OPEN_WIN_TIMEOUT).expect(NO_OPEN_WIN)
            {
                return (session, cmd_rx);
            }
        }
    }

    fn opened_in(host: &mut PluginHost) -> Option<MakiId> {
        opened_window(&mut host.take_ui_action_rx().unwrap()).0
    }

    fn hint_owners(host: &PluginHost) -> Vec<Option<MakiId>> {
        host.hint_reader()
            .load_full()
            .entries
            .iter()
            .map(|e| e.session)
            .collect()
    }

    #[test_case::test_case(false ; "handler")]
    #[test_case::test_case(true ; "async_run_under_handler")]
    fn window_goes_to_the_calling_session(deferred: bool) {
        let (reg, mut host) = host();
        let caller = MakiId::generate();

        let input = json!({ "deferred": deferred });
        exec_with_ctx(&reg, OPEN_TOOL, input, &ctx_in(caller)).unwrap();

        assert_eq!(opened_in(&mut host), Some(caller));
    }

    #[test]
    fn explicit_session_wins_over_the_caller() {
        let (reg, mut host) = host();
        let named = MakiId::generate();

        exec_with_ctx(
            &reg,
            OPEN_TOOL,
            for_session(named),
            &ctx_in(MakiId::generate()),
        )
        .unwrap();

        assert_eq!(opened_in(&mut host), Some(named));
    }

    /// Nothing ties a command to a session, so the UI puts it on the
    /// focused tab.
    #[test]
    fn window_outside_a_tool_call_has_no_owner() {
        let (_reg, mut host) = host();

        host.event_handle()
            .run_command(Arc::from(PLUGIN), Arc::from(COMMAND), String::new(), 0);

        assert_eq!(opened_in(&mut host), None);
    }

    /// A typo here would quietly put the window or hint in the wrong tab.
    #[test_case::test_case(OPEN_TOOL, for_session("not-a-session"), BAD_SESSION_ERR ; "open_win_bad_session")]
    #[test_case::test_case(HINT_TOOL, json!({ "opts": { "sesion": "x" } }), UNKNOWN_HINT_OPT_ERR ; "hint_unknown_option")]
    fn bad_session_options_throw(tool: &str, input: Value, expected: &str) {
        let (reg, _host) = host();

        let err = exec_with_ctx(&reg, tool, input, &ctx_in(MakiId::generate())).unwrap_err();

        assert!(err.contains(expected), "got: {err}");
    }

    /// Unlike a window, a hint takes no session from the call. One plugin
    /// would fill one slot from its tool and another from its keymap
    /// otherwise, and the tab of that call would show both.
    #[test]
    fn hint_without_session_shows_in_every_tab_even_from_a_tool_call() {
        let (reg, host) = host();

        exec_with_ctx(&reg, HINT_TOOL, json!({}), &ctx_in(MakiId::generate())).unwrap();

        assert_eq!(hint_owners(&host), [None]);
    }

    #[test]
    fn ending_a_session_takes_only_its_hints() {
        let (reg, host) = host();
        let (ended, kept) = (MakiId::generate(), MakiId::generate());
        for input in [json!({}), for_session(ended), for_session(kept)] {
            exec_with_ctx(&reg, HINT_TOOL, input, &ctx_in(MakiId::generate())).unwrap();
        }

        end_session(&host, ended, SessionEndReason::Delete);

        assert_eq!(hint_owners(&host), [None, Some(kept)]);
    }

    /// The tab lives on after `/new`, and the plugin may hold its handle for
    /// good, so the window goes with the session.
    #[test]
    fn ending_a_session_closes_its_windows_alone() {
        let (reg, mut host) = host();
        let [ended, kept] = [(); 2].map(|()| MakiId::generate());
        let mut ui = host.take_ui_action_rx().unwrap();
        let mut open = |session| {
            exec_with_ctx(&reg, OPEN_TOOL, for_session(session), &ctx_in(session)).unwrap();
            opened_window(&mut ui).1
        };
        let [mut ended_window, mut kept_window] = [ended, kept].map(&mut open);
        assert!(ended_window.try_recv().is_err(), "the window is up");

        end_session(&host, ended, SessionEndReason::Delete);

        assert!(matches!(ended_window.try_recv(), Ok(WinCommand::Close)));
        assert!(kept_window.try_recv().is_err());
    }
}

const PARK_MS: u64 = 600_000;
const DELIVERY_POLLS: usize = 3000;
const DELIVERY_POLL_MS: u64 = 10;
const SECOND_JOB_EXIT: i32 = 3;

/// The first job's callback parks far longer than the test runs, and the
/// second job starts only once it has, so that job reaches its `on_exit`
/// only if the two are delivered apart.
#[test]
fn a_parked_callback_holds_back_only_its_own_job() {
    let src = format!(
        r#"local parked, exit_code
local function wait_until(done)
    for _ = 1, {DELIVERY_POLLS} do
        if done() then return end
        maki.async.sleep({DELIVERY_POLL_MS})
    end
end
maki.api.register_tool({{
    name = "start_jobs",
    description = "t",
    schema = {MINIMAL_SCHEMA},
    handler = function()
        maki.fn.jobstart("echo park", {{
            scope = "plugin",
            on_stdout = function()
                parked = true
                maki.async.sleep({PARK_MS})
            end,
        }})
        wait_until(function() return parked end)
        assert(parked, "the first callback never parked")
        maki.fn.jobstart("exit {SECOND_JOB_EXIT}", {{
            scope = "plugin",
            on_exit = function(_, code) exit_code = code end,
        }})
        return "started"
    end,
}})
maki.api.register_tool({{
    name = "second_exit",
    description = "t",
    schema = {MINIMAL_SCHEMA},
    handler = function()
        wait_until(function() return exit_code end)
        return "exit=" .. tostring(exit_code)
    end,
}})"#
    );
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("parked_plugin", &src).unwrap();
    exec_tool(&reg, "start_jobs", json!({})).unwrap();
    let out = exec_tool(&reg, "second_exit", json!({})).unwrap();
    assert_eq!(out, format!("exit={SECOND_JOB_EXIT}"));
}

/// Twice the 16 MiB a job may queue, so `jobwait` only sees the end if the
/// lines it takes free the job's readers again.
#[cfg(unix)]
const PAST_BOUND_LINES: usize = 2 * 16 * 1024 * 1024 / PADDED_LINE_BYTES;
#[cfg(unix)]
const PADDED_LINE_BYTES: usize = 4096;
/// Never reached: 32 MiB through a pipe is ~13k thread handoffs, each
/// waiting for a CPU when CI runs 64 tests on 4 cores, so any real deadline
/// fails a correct queue under load. A queue that never frees its readers
/// hangs instead, for nextest's slow-timeout to report. The largest integer
/// a Luau number holds exactly.
#[cfg(unix)]
const PAST_BOUND_WAIT_MS: u64 = 1 << 53;

#[cfg(unix)]
#[test]
fn jobwait_drains_a_job_past_its_queue_bound() {
    let src = format!(
        r#"maki.api.register_tool({{
    name = "wait_past_bound",
    description = "t",
    schema = {MINIMAL_SCHEMA},
    handler = function()
        local id = maki.fn.jobstart("seq -f %0{PADDED_LINE_BYTES}g 1 {PAST_BOUND_LINES}")
        local result, err = maki.fn.jobwait(id, {PAST_BOUND_WAIT_MS})
        if not result then return "error: " .. err end
        return tostring(#result.stdout)
    end,
}})"#
    );
    let reg = fresh_registry();
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("past_bound_plugin", &src).unwrap();
    let out = exec_tool(&reg, "wait_past_bound", json!({})).unwrap();
    let expected = PAST_BOUND_LINES * (PADDED_LINE_BYTES + 1) - 1;
    assert_eq!(out, expected.to_string());
}

/// Answer the usage roundtrip the way the UI does: from the provider instance
/// registered for the slug. The host has no event loop, so a plugin calling
/// `maki.provider.usage` would otherwise wait for a reply nobody sends.
fn answer_provider_usage(host: &mut PluginHost, slug: &str) {
    let mut ui = host.take_ui_action_rx().unwrap();
    let slug = slug.to_owned();
    std::thread::spawn(move || {
        let Some(UiAction::ProviderUsage { reply_tx, .. }) = ui.blocking_recv() else {
            return;
        };
        let provider =
            maki_providers::provider::provider_for_slug(&slug, Timeouts::default()).unwrap();
        let reply = runtime().block_on(maki_lua::fetch_provider_usage(provider.as_ref(), &slug));
        let _ = reply_tx.send(reply);
    });
}

#[test]
fn a_plugin_can_read_a_providers_usage() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let mut perms = PluginPermissions::trusted();
    perms.set_net_hosts(Some(vec!["api.acme.test".to_owned()].into()));
    host.load_source_with_permissions(
        "usage_provider",
        r#"
maki.provider.register({
  slug = "acme-usage",
  display_name = "Acme",
  codec = "openai",
  base_url = "https://api.acme.test/v1",
  fetch_usage = function(ctx)
    return {
      plan = "lite",
      limits = { { label = "5-hour", percentage = 42, reset_at = 1800000000000 } },
    }
  end,
})
maki.api.register_tool({
  name = "read_usage",
  description = "reads provider usage",
  schema = { type = "object", properties = {}, additionalProperties = false },
  handler = function()
    local usage, err = maki.provider.usage("acme-usage")
    if not usage then return { llm_output = "err: " .. tostring(err), is_error = true } end
    return { llm_output = usage.plan .. " " .. usage.limits[1].label .. " " .. tostring(usage.limits[1].percentage) }
  end,
})
"#,
        perms,
    )
    .unwrap();

    maki_providers::plugin::commit_load();
    assert!(
        maki_providers::plugin::is_registered("acme-usage"),
        "provider not registered"
    );
    answer_provider_usage(&mut host, "acme-usage");
    let out = exec_tool(&reg, "read_usage", json!({})).unwrap();
    assert_eq!(out, "lite 5-hour 42");
}

/// A provider with no usage hook must answer from its own declaration, not
/// resolve an unknown slug through the network catalog. The registered plugin
/// provider keeps this test local and covers the "does not report usage" branch.
#[test]
fn a_provider_without_a_usage_hook_reports_that_it_has_none() {
    let reg = fresh_registry();
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let mut perms = PluginPermissions::trusted();
    perms.set_net_hosts(Some(vec!["api.acme.test".to_owned()].into()));
    host.load_source_with_permissions(
        "no_usage_provider",
        r#"
maki.provider.register({
  slug = "acme-no-usage",
  display_name = "Acme",
  codec = "openai",
  base_url = "https://api.acme.test/v1",
})
maki.api.register_tool({
  name = "read_missing_usage",
  description = "reads usage from a provider with no usage hook",
  schema = { type = "object", properties = {}, additionalProperties = false },
  handler = function()
    local usage, err = maki.provider.usage("acme-no-usage")
    if usage then return { llm_output = "unexpected usage" } end
    return { llm_output = err }
  end,
})
"#,
        perms,
    )
    .unwrap();

    maki_providers::plugin::commit_load();
    answer_provider_usage(&mut host, "acme-no-usage");
    assert_eq!(
        exec_tool(&reg, "read_missing_usage", json!({})).unwrap(),
        "acme-no-usage does not report usage"
    );
}

/// Without a UI the call builds the provider from the slug and uses the same
/// fetch helper as the UI path, so the two modes cannot drift apart.
#[test]
fn headless_usage_answers_for_any_slug() {
    let reg = fresh_registry();
    let host = PluginHost::start(Arc::clone(&reg), Interaction::None, true).unwrap();
    let mut perms = PluginPermissions::trusted();
    perms.set_net_hosts(Some(vec!["api.acme.test".to_owned()].into()));
    host.load_source_with_permissions(
        "headless_usage_provider",
        r#"
maki.provider.register({
  slug = "acme-headless",
  display_name = "Acme",
  codec = "openai",
  base_url = "https://api.acme.test/v1",
  fetch_usage = function(ctx)
    return { plan = "lite", limits = { { label = "5-hour", percentage = 42 } } }
  end,
})
maki.api.register_tool({
  name = "read_headless_usage",
  description = "reads usage with no UI",
  schema = { type = "object", properties = {}, additionalProperties = false },
  handler = function()
    local usage, err = maki.provider.usage("acme-headless")
    if not usage then return { llm_output = "err: " .. tostring(err) } end
    return { llm_output = usage.plan .. " " .. usage.limits[1].label .. " " .. tostring(usage.limits[1].percentage) }
  end,
})
"#,
        perms,
    )
    .unwrap();

    maki_providers::plugin::commit_load();
    assert_eq!(
        exec_tool(&reg, "read_headless_usage", json!({})).unwrap(),
        "lite 5-hour 42"
    );
}

const FILE_TOOL_NOTE_HEAD: &str = "[Use dedicated tools for files, not bash: ";
const FILE_TOOL_NOTE_TAIL: &str = ". The command still ran.]";
const FILE_TOOL_NOTE_OPTION: &str = "file_tool_note";

fn bash_reply(command: &str, config: impl FnOnce(&mut maki_config::AgentConfig)) -> String {
    let mut bash = maki_config::PluginFileConfig::default();
    bash.opts
        .insert(FILE_TOOL_NOTE_OPTION.into(), Value::Bool(true));
    let (reg, _host) = builtins_host_with(&PluginsConfig::from_plugins(HashMap::from([(
        "bash".to_owned(),
        bash,
    )])));
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&AgentMode::Build);
    ctx.config.rtk = false;
    config(&mut ctx.config);
    ctx.tool_filter = Arc::new(ToolFilter::from_config(&ctx.config, &ctx.model, &[]));
    ctx.registry = Arc::clone(&reg);
    exec_with_ctx(&reg, "bash", json!({ "command": command }), &ctx).unwrap_or_else(|error| error)
}

fn file_tool_note(reply: &str) -> Option<&str> {
    reply
        .strip_prefix(FILE_TOOL_NOTE_HEAD)
        .and_then(|rest| rest.split_once(FILE_TOOL_NOTE_TAIL))
        .map(|(items, _)| items)
}

#[test_case::test_case("cat /dev/null", Some("the read tool instead of cat") ; "cat_file")]
#[test_case::test_case("head -n 1 /dev/null && ls /dev", Some("the read tool instead of head, the list tool instead of ls") ; "chained_commands")]
#[test_case::test_case("head -20 /dev/null", Some("the read tool instead of head") ; "line_count_as_a_flag")]
#[test_case::test_case("sed -n 1p /dev/null; sed -n 2p /dev/null", Some("the read tool instead of sed") ; "same_command_named_once")]
#[test_case::test_case("sed -n '2,4p' /dev/null", Some("the read tool instead of sed") ; "sed_line_range")]
#[test_case::test_case("sed -n '/a/,/b/p' /dev/null", None ; "sed_pattern_range")]
#[test_case::test_case("cat /dev/null | wc -l", None ; "pipe_source")]
#[test_case::test_case("grep -rn a /dev/null | head -n 20", Some("the grep tool instead of grep") ; "search_cut_by_head")]
#[test_case::test_case("cd /dev && cat null | head -5", Some("the read tool instead of cat") ; "read_cut_by_head")]
#[test_case::test_case("ls /dev | head -3", None ; "listing_cut_by_head")]
#[test_case::test_case("grep -n a /dev/null | head -c 5", None ; "head_counting_bytes")]
#[test_case::test_case("grep -n a /dev/null | head -n 1 | wc -l", None ; "head_in_a_longer_pipe")]
#[test_case::test_case("printf 'a\\n' | head -n 1", None ; "head_cutting_other_output")]
#[test_case::test_case("grep -rn a /dev/null 2>&1", Some("the grep tool instead of grep") ; "stderr_merged_into_stdout")]
#[test_case::test_case("cat /dev/null/missing 2>/dev/null", Some("the read tool instead of cat") ; "stderr_discarded")]
#[test_case::test_case("find /dev/null -type f -name x", Some("the glob tool instead of find") ; "find_files_by_name")]
#[test_case::test_case("find /dev/null -name x -delete", None ; "find_with_an_action")]
#[test_case::test_case("find /dev/null -type d", None ; "find_directories")]
#[test_case::test_case("grep -c a /dev/null", Some("the grep tool instead of grep") ; "counting_grep")]
#[test_case::test_case("grep -rl a /dev/null", Some("the grep tool instead of grep") ; "grep_listing_the_matching_files")]
#[test_case::test_case("grep -rvn a /dev/null", None ; "inverted_grep_among_short_flags")]
#[test_case::test_case("rg -n zzz-no-match --type rust /dev/null", Some("the grep tool instead of rg") ; "rg_file_type")]
#[test_case::test_case("rg zzz-no-match -t rust /dev/null", Some("the grep tool instead of rg") ; "rg_short_file_type")]
#[test_case::test_case("rg zzz-no-match --type-not rust /dev/null", None ; "rg_excluded_file_type")]
#[test_case::test_case("ls -l /dev/null", None ; "long_listing")]
#[test_case::test_case("tail -n 1 /dev/null", Some("the read tool instead of tail") ; "lines_from_the_end")]
#[test_case::test_case("tail -f /dev/null/missing", None ; "following_a_file")]
#[test_case::test_case("sed s/a/b/ /dev/null", None ; "sed_substitution")]
#[test_case::test_case("sed -i.bak s/a/b/ /dev/null/missing", None ; "sed_in_place")]
#[test_case::test_case("cat /dev/null >> /dev/stdout", None ; "output_written_to_a_file")]
#[test_case::test_case("printf 'a\\nb\\n' | tail -n 1", None ; "filtering_piped_output")]
#[test_case::test_case("cat <<EOF\nhi\nEOF", None ; "here_document")]
#[test_case::test_case("grep -c a <<< a", None ; "here_string")]
#[test_case::test_case("echo \"$(cat /dev/null)\"", None ; "command_substitution")]
#[test_case::test_case("for f in /dev/null; do cat \"$f\"; done", None ; "loop_body")]
#[test_case::test_case("git grep -c zzz-no-match -- /dev/null", None ; "subcommand_named_grep")]
#[test_case::test_case("V=/dev\ncd \"$V\"; cat null; echo ---; cat null", Some("the read tool instead of cat") ; "reads_held_together_by_glue")]
#[test_case::test_case("ls /dev/null; stat /dev/null", None ; "beside_a_command_no_tool_covers")]
#[test_case::test_case("ls /dev/null; for d in /dev/null; do rg zzz-no-match \"$d\"; done", None ; "beside_a_loop")]
#[test_case::test_case("cat /dev/null && cat /dev/null | wc -l", None ; "beside_a_pipe")]
fn bash_names_the_file_tool_a_command_stands_in_for(command: &str, expected: Option<&str>) {
    let reply = bash_reply(command, |_| {});
    assert_eq!(file_tool_note(&reply), expected, "got: {reply}");
}

/// A redirect, glob, or other shell syntax glued to a leading `cd` is not
/// part of the directory. The hint steps aside and bash runs the command,
/// instead of the job starting in a directory named e.g. `/tmp/x 2>/dev/null`.
#[test_case::test_case("cd {} 2>/dev/null && pwd" ; "trailing_redirect")]
#[test_case::test_case("cd {}* && pwd" ; "glob")]
#[test_case::test_case(r#"cd "{}" && pwd"# ; "quoted")]
#[test_case::test_case("cd {} && pwd" ; "plain_hint_still_applies")]
fn bash_cd_hint_steps_aside_for_arguments_that_are_not_plain_paths(template: &str) {
    let dir = tempfile::tempdir().unwrap();
    // `pwd` prints the real path, and macOS keeps its tempdirs behind the `/var` symlink.
    let real_dir = dir.path().canonicalize().unwrap();
    let path = real_dir.to_str().unwrap();
    let reply = bash_reply(&template.replace("{}", path), |_| {});
    assert_eq!(
        reply.lines().next().unwrap_or_default(),
        path,
        "got: {reply}"
    );
}

#[test]
fn bash_adds_no_file_tool_note_unless_the_option_is_on() {
    let (reg, _host) = builtins_host();
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&AgentMode::Build);
    ctx.config.rtk = false;
    ctx.tool_filter = Arc::new(ToolFilter::from_config(&ctx.config, &ctx.model, &[]));
    ctx.registry = Arc::clone(&reg);
    let reply = exec_with_ctx(&reg, "bash", json!({ "command": "cat /dev/null" }), &ctx)
        .unwrap_or_else(|error| error);
    assert_eq!(file_tool_note(&reply), None, "got: {reply}");
}

#[test_case::test_case(&["read"], &[], Some("the grep tool instead of grep") ; "one_disabled")]
#[test_case::test_case(&["read", "grep"], &[], None ; "both_disabled")]
#[test_case::test_case(&[], &["bash", "read"], Some("the read tool instead of cat") ; "one_allowed")]
#[test_case::test_case(&[], &["bash"], None ; "none_allowed")]
fn bash_note_names_only_tools_the_model_can_call(
    disabled: &[&str],
    allowed: &[&str],
    expected: Option<&str>,
) {
    let owned = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
    let reply = bash_reply("cat /dev/null; grep -n a /dev/null", |config| {
        config.disabled_tools = owned(disabled);
        config.allowed_tools = owned(allowed);
    });
    assert_eq!(file_tool_note(&reply), expected, "got: {reply}");
}

#[test]
fn a_timer_fires_on_a_headless_host() {
    let dir = tempfile::tempdir().unwrap();
    let fired = dir.path().join("fired");
    let host = PluginHost::start(fresh_registry(), Interaction::None, true).unwrap();
    host.load_source(
        "headless_timer",
        &format!(r#"maki.defer_fn(function() maki.fs.write({fired:?}, "") end, 0)"#),
    )
    .unwrap();

    poll_until("the timer never fired", || fired.exists().then_some(()));
}
