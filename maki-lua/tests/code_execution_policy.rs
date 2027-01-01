//! Tests the code_execution plugin's interpreter visibility: one predicate
//! gates both `describe` text and the handler's fn-map, so what the model
//! sees is exactly what the interpreter can call.

#![allow(clippy::disallowed_methods)]

use maki_lua::test_support::wait_next;
use std::collections::HashMap;
use std::iter;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::{sleep, timeout};

use maki_agent::cancel::CancelToken;
use maki_agent::mcp::test_support::stub_session;
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{
    DescriptionContext, ToolAudience, ToolContext, ToolFilter, ToolLive, ToolRegistry, local_tool,
};
use maki_agent::{AgentMode, SharedBuf};
use maki_config::{PluginFileConfig, PluginsConfig};
use maki_lua::PluginHost;
use maki_lua::test_support::{BundledLoad, load_source_as_bundled, runtime};

const CODE_EXECUTION_SRC: &str = include_str!("../../plugins/code_execution/init.lua");

const ECHO_PREFIX: &str = "echo:";
const FAIL_MSG: &str = "fixture blew up";
const ERROR_PREFIX: &str = "[ERROR] ";
const GATHER_HINT_SUBSTR: &str = "`gather(...)` keeps the other results";
const TOOLS_MODULE_HINT_SUBSTR: &str = "There is no `tools` module";
const ASYNCIO_HINT_SUBSTR: &str = "asyncio here has only";
const MISSING_MODULE_HINT_SUBSTR: &str = "only part of the stdlib";
const METHOD_VALUE_HINT_SUBSTR: &str = "not passed as a value";
const LIBS_LINE_START: &str = "- Available libs: ";
const PATHLIB_NAME: &str = "leaf.txt";
const TASK_PREFIX: &str = "task:";
const WORKFLOW_NOTE_SUBSTR: &str = "Workflow mode: orchestrate subagents";
const WF_TASK_GATED_LINE: &str = "Not callable: wf_task";
const INTERP_ECHO_SIG: &str = "- interp_echo(msg: str, count: int = None, flag: bool = None, items: list = None, raw: any = None) -> str";
const WF_TASK_SIG: &str = "- wf_task(prompt: str, model_tier: str = None) -> str";
const SUB_TOOL_SIG: &str = "- sub_tool() -> str";
const MCP_NOTE_SUBSTR: &str = "MCP tools are callable too";
const MCP_TOOL_QUALIFIED: &str = "srv.fetch_issue";
const MCP_TOOL_WIRE: &str = "srv__fetch_issue";
/// Servers publish names Python cannot spell; the sandbox binds the alias.
const HYPHEN_QUALIFIED: &str = "srv.get-docs";
const HYPHEN_ALIAS: &str = "srv__get_docs";
/// The stub transport fails every request with this, so seeing it proves the
/// call reached MCP instead of dying at name lookup.
const MCP_REACHED_ERR: &str = "unknown MCP tool";
const NAME_ERROR: &str = "NameError";
const LOST_GLOBALS_HINT_SUBSTR: &str = "started with an empty sandbox";
const MEMORY_HINT_SUBSTR: &str = "the sandbox was emptied";
const OVER_LIMIT_ALLOC: &str = "big = [0] * 10_000_000";
/// About 30 MB, past the share of the default 50 MB limit that warns.
const OVER_WARN_SHARE_ALLOC: &str = "big = [0] * 2_000_000";
const KEPT_NOTE_SUBSTR: &str = "MB of the 50 MB memory limit";
/// Split in the script, so only its output holds the whole marker.
const LOOP_MARKER: &str = "looping";
const BUSY_LOOP: &str = "kept = 41\nprint('loop' + 'ing')\nwhile True: pass";
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const SHOWN_TIMEOUT: Duration = Duration::from_secs(30);
const WAITING_FOR_SCRIPT: &str = "Waiting for another script to finish";
const KEEPS_GLOBALS_LINE: &str = "- Globals persist between runs";
const FRESH_SANDBOX_LINE: &str = "- Fresh sandbox each run";
const AGENT_SESSION: &str = "01965087-4c71-7f00-8000-000000000000";
const SUBAGENT_TASK: &str = "sub-1";
const CODE_EXECUTION: &str = "code_execution";
const TOOLS_MCP_PROBE: &str = "tools_mcp_probe";
/// Stands in for an ACP client tool: dispatched from the context, not the
/// registry.
const CLIENT_TOOL: &str = "client_probe";
const CLIENT_TOOL_OUT: &str = "client ran";
const EDIT_TARGET: &str = "f.rs";
const MARKER_A: &str = "AAA";
const MARKER_B: &str = "BBB";
const EDITED_A: &str = "aaa";
const EDITED_B: &str = "bbb";
const OPEN_TARGET: &str = "notes.txt";
const OPEN_ORIGINAL: &str = "hello\n";
const PLAN_FILE: &str = "plan.md";
const FILE_WRITE_FAILED: &str = "file write failed";
const OPEN_REFUSED: &str = "refused";
const BLOCKING_READ_HOOK: &str =
    r#"maki.api.set_slot("tool.read.input", function() return nil, "blocked" end)"#;
/// Points reads at a file that exists, so the read tool says yes.
const REWRITING_READ_HOOK: &str = concat!(
    r#"maki.api.set_slot("tool.read.input", function(prev, input) input.path = ""#,
    env!("CARGO_MANIFEST_DIR"),
    r#"/Cargo.toml" return input end)"#
);
const WILDCARD_INPUT_HOOK: &str =
    r#"maki.api.set_slot("tool.*.input", function(prev, input) return input end)"#;
const NO_POLICY: &str = "";
const LIST_HOOK: &str =
    r#"maki.api.set_slot("tool.list.input", function(prev, input) return input end)"#;
const RUNTIME_ERROR: &str = "RuntimeError";
const MADE_DIR: &str = "made/deep";
const OPEN_APPEND_REFUSED: &str = "write tool has no append option";
const WRITE_WITHOUT_APPEND: &str = r#"maki.api.register_tool({
    name = "write",
    description = "replacement write without append",
    audiences = { "main", "interpreter" },
    schema = { type = "object", properties = { path = { type = "string" }, content = { type = "string" } } },
    handler = function(input) maki.fs.write(input.path, input.content) return "ok" end,
})"#;

fn fixture_plugin() -> String {
    format!(
        r#"
maki.api.register_tool({{
    name = "wf_task",
    description = "workflow-only fixture",
    audiences = {{ "main", "workflow" }},
    schema = {{
        type = "object",
        required = {{ "prompt" }},
        properties = {{
            prompt = {{ type = "string" }},
            model_tier = {{ type = "string" }},
        }},
    }},
    handler = function(input) return "{TASK_PREFIX}" .. input.prompt end,
}})
maki.api.register_tool({{
    name = "interp_echo",
    description = "interpreter fixture",
    audiences = {{ "main", "interpreter" }},
    schema = {{
        type = "object",
        required = {{ "msg" }},
        properties = {{
            msg = {{ type = "string" }},
            count = {{ type = "integer" }},
            flag = {{ type = "boolean" }},
            items = {{ type = "array", items = {{ type = "string" }} }},
            raw = {{ description = "no type, maps to any" }},
        }},
    }},
    handler = function(input) return "{ECHO_PREFIX}" .. input.msg end,
}})
maki.api.register_tool({{
    name = "interp_fail",
    description = "failing interpreter fixture",
    audiences = {{ "main", "interpreter" }},
    schema = {{ type = "object", properties = {{}}, additionalProperties = false }},
    handler = function() return {{ llm_output = "{FAIL_MSG}", is_error = true }} end,
}})
maki.api.register_tool({{
    name = "{TOOLS_MCP_PROBE}",
    description = "returns the code_execution description agent.tools built",
    audiences = {{ "main" }},
    schema = {{
        type = "object",
        required = {{ "mcp" }},
        properties = {{ mcp = {{ type = "boolean" }} }},
        additionalProperties = false,
    }},
    handler = function(input, ctx)
        local defs, err = maki.agent.tools(ctx, {{ audience = "main", mcp = input.mcp }})
        if err then return {{ llm_output = err, is_error = true }} end
        for _, d in ipairs(defs) do
            if d.name == "{CODE_EXECUTION}" then return d.description end
        end
        return {{ llm_output = "{CODE_EXECUTION} missing", is_error = true }}
    end,
}})
maki.api.register_tool({{
    name = "sub_tool",
    description = "subagent fixture",
    audiences = {{ "general_sub", "interpreter" }},
    schema = {{ type = "object", properties = {{}}, additionalProperties = false }},
    handler = function() return "" end,
}})
"#
    )
}

fn setup_with(reg: Arc<ToolRegistry>) -> (Arc<ToolRegistry>, PluginHost) {
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(
        &host,
        CODE_EXECUTION,
        CODE_EXECUTION_SRC,
        BundledLoad::default(),
    )
    .expect("real plugin should load");
    host.load_source("policy_fixtures", &fixture_plugin())
        .expect("fixture plugin should load");
    (reg, host)
}

fn setup() -> (Arc<ToolRegistry>, PluginHost) {
    setup_with(Arc::new(ToolRegistry::new()))
}

/// `maki.agent.tools` describes the process-wide registry, so the fixtures have
/// to land there. Safe: nextest runs each test in its own process.
fn setup_global() -> (Arc<ToolRegistry>, PluginHost) {
    setup_with(Arc::clone(ToolRegistry::global_arc()))
}

fn describe(
    reg: &ToolRegistry,
    filter: &ToolFilter,
    audience: ToolAudience,
    workflow: bool,
) -> String {
    let asked = reg
        .get(CODE_EXECUTION)
        .expect("code_execution registered")
        .tool
        .describe(&DescriptionContext {
            filter,
            audience,
            workflow,
            mcp: false,
        })
        .expect("code_execution asks its plugin");
    runtime()
        .block_on(asked)
        .expect("the plugin describes code_execution")
}

fn run_tool(
    reg: &ToolRegistry,
    ctx: &ToolContext,
    name: &str,
    input: serde_json::Value,
) -> Result<String, String> {
    let entry = reg.get(name).unwrap_or_else(|| panic!("{name} registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    runtime()
        .block_on(inv.execute(ctx))
        .output
        .map(|out| match out {
            maki_agent::ToolOutput::Plain(s) => s.text,
            other => panic!("unexpected output: {other:?}"),
        })
}

fn exec_code(reg: &ToolRegistry, ctx: &ToolContext, code: &str) -> Result<String, String> {
    run_tool(
        reg,
        ctx,
        CODE_EXECUTION,
        serde_json::json!({ "code": code, "timeout": 10 }),
    )
}

/// One seam for every scenario: `shape` sets whatever the case is about
/// (audience, workflow, MCP, host tools) on an otherwise stock context.
fn shaped_ctx(reg: &Arc<ToolRegistry>, shape: impl FnOnce(&mut ToolContext)) -> ToolContext {
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.registry = Arc::clone(reg);
    shape(&mut ctx);
    ctx
}

fn run_code_with(code: &str, shape: impl FnOnce(&mut ToolContext)) -> Result<String, String> {
    let (reg, _host) = setup();
    exec_code(&reg, &shaped_ctx(&reg, shape), code)
}

fn run_code(code: &str) -> Result<String, String> {
    run_code_with(code, |_| {})
}

#[test]
fn describe_main_hides_workflow_and_sub_tools() {
    let (reg, _host) = setup();
    let desc = describe(&reg, &ToolFilter::All, ToolAudience::MAIN, false);
    assert!(
        desc.lines().any(|l| l == INTERP_ECHO_SIG),
        "expected exact line {INTERP_ECHO_SIG:?} in: {desc}"
    );
    assert!(!desc.contains(WF_TASK_SIG), "got: {desc}");
    assert!(desc.lines().any(|l| l == WF_TASK_GATED_LINE), "got: {desc}");
    assert!(!desc.contains("sub_tool"), "got: {desc}");
    assert!(!desc.contains(WORKFLOW_NOTE_SUBSTR), "got: {desc}");
}

#[test]
fn describe_workflow_adds_workflow_tools_and_note() {
    let (reg, _host) = setup();
    let desc = describe(&reg, &ToolFilter::All, ToolAudience::MAIN, true);
    assert!(desc.contains(WF_TASK_SIG), "got: {desc}");
    assert!(desc.contains(WORKFLOW_NOTE_SUBSTR), "got: {desc}");
    assert!(!desc.contains(WF_TASK_GATED_LINE), "got: {desc}");
    assert!(!desc.contains("sub_tool"), "got: {desc}");
}

#[test]
fn describe_general_sub_scopes_to_sub_audience() {
    let (reg, _host) = setup();
    let desc = describe(&reg, &ToolFilter::All, ToolAudience::GENERAL_SUB, false);
    assert!(desc.contains(SUB_TOOL_SIG), "got: {desc}");
    assert!(!desc.contains("interp_echo"), "got: {desc}");
    assert!(!desc.contains("wf_task"), "got: {desc}");
}

#[test_case::test_case("interp_echo" ; "callable")]
#[test_case::test_case("wf_task" ; "workflow_gated")]
fn except_filter_removes_tool_from_description(name: &str) {
    let (reg, _host) = setup();
    let filter = ToolFilter::AllExcept(vec![name.to_owned()]);
    let desc = describe(&reg, &filter, ToolAudience::MAIN, false);
    assert!(!desc.contains(name), "got: {desc}");
}

#[test]
fn interpreter_calls_advertised_tool_end_to_end() {
    let out = run_code("result = await interp_echo(msg='hi')\nprint(result)")
        .expect("advertised tool must be callable");
    assert!(out.contains(&format!("{ECHO_PREFIX}hi")), "got: {out}");
}

/// The list form covers a model that forgets the `*`. It must run rather than
/// cost a TypeError round-trip.
#[test]
fn advertised_libs_import() {
    let (reg, _host) = setup();
    let desc = describe(&reg, &ToolFilter::All, ToolAudience::MAIN, false);
    let (libs, _) = desc
        .lines()
        .find_map(|l| l.strip_prefix(LIBS_LINE_START))
        .and_then(|l| l.split_once('.'))
        .unwrap_or_else(|| panic!("no libs line in: {desc}"));
    let ctx = shaped_ctx(&reg, |_| {});
    exec_code(&reg, &ctx, &format!("import {libs}")).expect("advertised libs must import");
}

#[test_case::test_case("gather(interp_echo(msg='hi'), interp_fail())" ; "varargs")]
#[test_case::test_case("gather([interp_echo(msg='hi'), interp_fail()])" ; "single_list")]
fn gather_keeps_sibling_results_when_one_call_fails(call: &str) {
    let out = run_code(&format!("ok, bad = await {call}\nprint(ok)\nprint(bad)"))
        .expect("a failed call must not fail the script");
    assert!(out.contains(&format!("{ECHO_PREFIX}hi")), "got: {out}");
    assert!(
        out.contains(&format!("{ERROR_PREFIX}interp_fail: {FAIL_MSG}")),
        "failed call must name the tool and its error: {out}"
    );
}

/// Regression, and the sibling of `parallel_edits_to_one_file_all_apply` in
/// `batch_policy`: `asyncio.gather` is the other way two `edit` calls end up
/// interleaved, and a batch-only fix would miss it.
#[test]
fn parallel_edits_to_one_file_all_apply() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(EDIT_TARGET);
    std::fs::write(&path, format!("{MARKER_A}\n{MARKER_B}\n")).unwrap();
    let quoted = path.to_str().expect("utf-8 temp path");

    let reg = Arc::new(ToolRegistry::new());
    let _host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    let out = exec_code(
        &reg,
        &shaped_ctx(&reg, |_| {}),
        &format!(
            "await asyncio.gather(\n\
             \x20 edit(path='{quoted}', old_string='{MARKER_A}', new_string='{EDITED_A}'),\n\
             \x20 edit(path='{quoted}', old_string='{MARKER_B}', new_string='{EDITED_B}'),\n\
             )"
        ),
    )
    .expect("both edits must succeed");

    assert!(!out.contains(ERROR_PREFIX), "got: {out}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{EDITED_A}\n{EDITED_B}\n")
    );
}

/// Binds `path` to a file holding [`OPEN_ORIGINAL`] and returns the script's
/// result with what the file holds afterwards. `policy` is Lua loaded next to
/// the builtins, minus the `disabled` ones.
fn run_on_file(
    code: &str,
    policy: &str,
    shape: fn(&mut ToolContext),
    disabled: &[&str],
) -> (Result<String, String>, String) {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(OPEN_TARGET);
    std::fs::write(&path, OPEN_ORIGINAL).unwrap();
    let quoted = path.to_str().expect("utf-8 temp path");

    let reg = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_builtins(&PluginsConfig::from_plugins(
        disabled
            .iter()
            .map(|name| {
                let off = PluginFileConfig {
                    enabled: Some(false),
                    ..PluginFileConfig::default()
                };
                ((*name).to_owned(), off)
            })
            .collect(),
    ))
    .unwrap();
    host.load_source("policy", policy).unwrap();
    let out = exec_code(
        &reg,
        &shaped_ctx(&reg, shape),
        &format!("path = '{quoted}'\n{code}"),
    );
    (out, std::fs::read_to_string(&path).unwrap())
}

#[test_case::test_case("text = open(path).read()\nwith open(path, 'w') as f:\n    f.write(text.upper())", "HELLO\n" ; "read_then_write")]
#[test_case::test_case("with open(path, 'a') as f:\n    f.write('world\\n')\n    f.write('!')", "hello\nworld\n!" ; "append")]
#[test_case::test_case("with open(path, 'w') as f:\n    f.write('x')", "x" ; "write_is_exact")]
#[test_case::test_case("await write(path=path, content='x')", "x" ; "write_tool_call_is_exact")]
fn open_reads_and_writes_through_the_file_tools(code: &str, expected: &str) {
    let (out, content) = run_on_file(code, NO_POLICY, |_| {}, &[]);
    out.expect("open must be served");
    assert_eq!(content, expected);
}

/// Validation drops the `append` flag a replacement tool does not declare, so
/// going ahead would overwrite the file with only the new text.
#[test]
fn open_append_is_refused_when_the_write_tool_cannot_append() {
    let code = "with open(path, 'a') as f:\n    f.write('world')";
    let (out, content) = run_on_file(code, WRITE_WITHOUT_APPEND, |_| {}, &["write"]);
    let err = out.expect_err("the append must be refused");
    assert!(err.contains(OPEN_APPEND_REFUSED), "got: {err}");
    assert_eq!(content, OPEN_ORIGINAL);
}

/// `open()` reads the file itself, so it cannot follow a hook that points the
/// read somewhere else. Refusing is the only answer that never hands the
/// script a file the hook steered it away from.
#[test_case::test_case(BLOCKING_READ_HOOK ; "blocking_hook")]
#[test_case::test_case(REWRITING_READ_HOOK ; "rewriting_hook")]
#[test_case::test_case(WILDCARD_INPUT_HOOK ; "wildcard_hook")]
fn open_reads_are_refused_while_the_read_tool_is_hooked(policy: &str) {
    let code = format!(
        "try:\n    out = open(path).read()\nexcept OSError:\n    out = '{OPEN_REFUSED}'\nout"
    );
    let (out, _) = run_on_file(&code, policy, |_| {}, &[]);
    let out = out.expect("the refusal must reach the script as OSError");
    assert!(out.contains(OPEN_REFUSED), "got: {out}");
}

#[test_case::test_case(|ctx| ctx.audience = ToolAudience::RESEARCH_SUB ; "write_tool_not_callable")]
#[test_case::test_case(|ctx| ctx.mode = AgentMode::Plan(PLAN_FILE.into()) ; "plan_mode_blocks_the_write_tool")]
fn open_for_writing_is_refused_where_the_write_tool_is(shape: fn(&mut ToolContext)) {
    let (out, content) = run_on_file("open(path, 'w').write('x')", NO_POLICY, shape, &[]);
    let err = out.expect_err("the write must be refused");
    assert!(err.contains(FILE_WRITE_FAILED), "got: {err}");
    assert_eq!(content, OPEN_ORIGINAL);
}

/// Loud on purpose, since `os.path.exists` would turn an `OSError` into False.
/// mkdir looks before it creates, so it needs the list tool too.
#[test_case::test_case("os.path.exists(path)", LIST_HOOK, &[] ; "list_tool_hooked")]
#[test_case::test_case("os.path.exists(path)", NO_POLICY, &["list"] ; "list_tool_disabled")]
#[test_case::test_case("os.makedirs(path + '.d', exist_ok=True)", NO_POLICY, &["list"] ; "mkdir_with_list_tool_disabled")]
fn os_metadata_is_refused_where_the_list_tool_is(code: &str, policy: &str, disabled: &[&str]) {
    let (out, _) = run_on_file(code, policy, |_| {}, disabled);
    let err = out.expect_err("the query must be refused");
    assert!(err.contains(RUNTIME_ERROR), "got: {err}");
}

/// `build_mode` also proves metadata is served, as a refused `isdir` would raise.
#[test_case::test_case(|_| {}, true ; "build_mode")]
#[test_case::test_case(|ctx| ctx.mode = AgentMode::Plan(PLAN_FILE.into()), false ; "plan_mode_blocks_the_write_tool")]
#[test_case::test_case(|ctx| ctx.audience = ToolAudience::RESEARCH_SUB, false ; "write_tool_not_callable")]
fn os_makedirs_goes_where_the_write_tool_would(shape: fn(&mut ToolContext), made: bool) {
    let code = format!(
        "target = os.path.join(os.path.dirname(path), '{MADE_DIR}')\ntry:\n    os.makedirs(target)\nexcept OSError:\n    pass\nos.path.isdir(target)"
    );
    let (out, _) = run_on_file(&code, NO_POLICY, shape, &[]);
    let out = out.expect("a refused mkdir raises OSError, which the script catches");
    assert!(out.contains(&format!("return: {made}")), "got: {out}");
}

/// Only a failed tool call belongs in the results. The script's own mistake
/// must stop the run instead of hiding as an `[ERROR]` entry.
#[test]
fn gather_lets_script_errors_through() {
    let err = run_code("await gather(interp_echo(msg='hi'), 'not a call')")
        .expect_err("awaiting a non-call must raise");
    assert!(!err.contains(ERROR_PREFIX), "got: {err}");
}

/// `asyncio.gather` still cancels its siblings, so its error is the one place
/// worth pointing at the wrapper. A bare await is fail-fast on purpose and
/// must not nag.
#[test_case::test_case("await interp_fail()", false ; "plain_await_stays_fail_fast")]
#[test_case::test_case("await asyncio.gather(interp_echo(msg='hi'), interp_fail())", true ; "asyncio_gather_points_at_the_wrapper")]
fn failed_call_error_names_the_tool_and_hints_only_for_asyncio_gather(code: &str, hint: bool) {
    let err = run_code(code).expect_err("a failed call must raise");
    assert!(
        err.contains("interp_fail") && err.contains(FAIL_MSG),
        "got: {err}"
    );
    assert_eq!(err.contains(GATHER_HINT_SUBSTR), hint, "got: {err}");
}

#[test_case::test_case("import tools", TOOLS_MODULE_HINT_SUBSTR ; "import_tools")]
#[test_case::test_case("await tools.interp_echo(msg='hi')", TOOLS_MODULE_HINT_SUBSTR ; "tools_attribute")]
#[test_case::test_case("await asyncio.wait_for(interp_echo(msg='hi'), 1)", ASYNCIO_HINT_SUBSTR ; "missing_asyncio_api")]
#[test_case::test_case("from asyncio import wait_for", ASYNCIO_HINT_SUBSTR ; "from_asyncio_import")]
#[test_case::test_case("import html", MISSING_MODULE_HINT_SUBSTR ; "missing_stdlib_module")]
#[test_case::test_case("asyncio.wait_for(\"No module named 'tools'\")", ASYNCIO_HINT_SUBSTR ; "source_preview_does_not_match")]
#[test_case::test_case("d = {'a': 1}\nmax(d, key=d.get)", METHOD_VALUE_HINT_SUBSTR ; "bound_method_as_a_value")]
#[test_case::test_case("list(map(str.upper, ['a']))", METHOD_VALUE_HINT_SUBSTR ; "method_taken_from_a_type")]
fn a_known_sandbox_mistake_gets_its_hint(code: &str, hint: &str) {
    let err = run_code(code).expect_err("the mistake must raise");
    assert!(err.contains(hint), "got: {err}");
    for other in [
        TOOLS_MODULE_HINT_SUBSTR,
        ASYNCIO_HINT_SUBSTR,
        MISSING_MODULE_HINT_SUBSTR,
        METHOD_VALUE_HINT_SUBSTR,
    ] {
        assert_eq!(err.contains(other), other == hint, "got: {err}");
    }
}

#[test_case::test_case("raise ValueError(\"boom\\nNameError: name 'tools' is not defined\")" ; "tools_name_error")]
#[test_case::test_case("raise ValueError(\"boom\\nAttributeError: module 'asyncio' has no attribute 'timeout'\")" ; "asyncio_attribute_error")]
fn an_error_quoted_in_a_longer_message_gets_no_hint(code: &str) {
    let err = run_code(code).expect_err("the script raises");
    assert!(!err.contains(TOOLS_MODULE_HINT_SUBSTR), "got: {err}");
    assert!(!err.contains(ASYNCIO_HINT_SUBSTR), "got: {err}");
}

#[test_case::test_case("class Row:\n    pass\nRow().missing" ; "attribute_of_a_script_class")]
#[test_case::test_case("str.upper('a')" ; "method_that_is_called")]
#[test_case::test_case("str.upper ('a')" ; "called_with_a_space_before_the_paren")]
#[test_case::test_case("str.upper('a')\nstr.uppercase" ; "longer_name_with_the_same_start")]
#[test_case::test_case("'a'.stdout" ; "field_that_does_not_exist")]
#[test_case::test_case("d = {'name': 1}\nd.name" ; "json_key_read_as_a_field")]
fn a_missing_attribute_that_is_no_method_value_gets_no_method_hint(code: &str) {
    let err = run_code(code).expect_err("the script raises");
    assert!(!err.contains(METHOD_VALUE_HINT_SUBSTR), "got: {err}");
}

fn in_session(ctx: &mut ToolContext) {
    ctx.session_id = Some(AGENT_SESSION.parse().expect("a session id"));
}

fn as_subagent(ctx: &mut ToolContext) {
    in_session(ctx);
    ctx.task_id = Some(Arc::from(SUBAGENT_TASK));
}

/// Runs `first` as the main agent of a session, then `second` in a context
/// of the caller's shape.
fn run_after(
    first: &str,
    second: &str,
    shape: impl FnOnce(&mut ToolContext),
) -> Result<String, String> {
    let (reg, _host) = setup();
    let _ = exec_code(&reg, &shaped_ctx(&reg, in_session), first);
    exec_code(&reg, &shaped_ctx(&reg, shape), second)
}

#[test]
fn globals_persist_between_runs_of_one_agent() {
    let out = run_after("kept = 41", "print(kept + 1)", in_session).expect("kept must be there");
    assert_eq!(out, "42");
}

#[test_case::test_case(as_subagent ; "a_subagent")]
#[test_case::test_case(|_| {} ; "a_run_outside_a_session")]
fn only_the_main_agent_of_a_session_sees_its_globals(shape: fn(&mut ToolContext)) {
    let err = run_after("kept = 41", "print(kept)", shape).expect_err("kept must be unknown");
    assert!(err.contains(NAME_ERROR), "got: {err}");
}

#[test]
fn a_subagent_keeps_no_globals() {
    let (reg, _host) = setup();
    let ctx = shaped_ctx(&reg, as_subagent);
    exec_code(&reg, &ctx, "kept = 41").expect("the first run succeeds");
    let err = exec_code(&reg, &ctx, "print(kept)").expect_err("kept must be gone");
    assert!(err.contains(NAME_ERROR), "got: {err}");
}

#[test]
fn a_new_sandbox_explains_a_missing_name() {
    let (reg, _host) = setup();
    let err = exec_code(&reg, &shaped_ctx(&reg, in_session), "print(kept)")
        .expect_err("kept was never set");
    assert!(err.contains(LOST_GLOBALS_HINT_SUBSTR), "got: {err}");
}

#[test_case::test_case(ToolAudience::MAIN, KEEPS_GLOBALS_LINE ; "main_agent")]
#[test_case::test_case(ToolAudience::GENERAL_SUB, FRESH_SANDBOX_LINE ; "subagent")]
fn describe_says_whether_globals_persist(audience: ToolAudience, line: &str) {
    let (reg, _host) = setup();
    let desc = describe(&reg, &ToolFilter::All, audience, false);
    assert!(desc.contains(line), "got: {desc}");
    assert!(!desc.contains("%s"), "got: {desc}");
}

#[test]
fn a_typo_in_a_sandbox_with_globals_gets_no_lost_globals_hint() {
    let err = run_after("kept = 41", "print(kpet)", in_session).expect_err("typo must raise");
    assert!(err.contains(NAME_ERROR), "got: {err}");
    assert!(!err.contains(LOST_GLOBALS_HINT_SUBSTR), "got: {err}");
}

#[test_case::test_case(OVER_WARN_SHARE_ALLOC, true ; "past_the_share_a_copy_needs")]
#[test_case::test_case("small = [0] * 1000", false ; "with_room_to_spare")]
fn a_run_says_when_the_globals_fill_the_sandbox(code: &str, noted: bool) {
    let out = run_after("kept = 41", code, in_session).expect("the run fits");
    assert_eq!(out.contains(KEPT_NOTE_SUBSTR), noted, "got: {out}");
}

#[test]
fn parallel_runs_of_the_main_agent_all_keep_their_globals() {
    let (reg, _host) = setup();
    let ctx = shaped_ctx(&reg, in_session);
    exec_code(&reg, &ctx, "seen = []").expect("the first run succeeds");

    let code = "before = len(seen)\nawait interp_echo(msg='hi')\nseen.append(before)";
    let run = || parse_code(&reg, code).execute(&ctx);
    let (a, b) = runtime().block_on(async { tokio::join!(run(), run()) });
    a.output.expect("one run succeeds");
    b.output.expect("the other run succeeds");

    let out = exec_code(&reg, &ctx, "print(seen)").expect("seen must be there");
    assert_eq!(out, "[0, 1]");
}

/// The loop calls no tool, so the cancel cannot reach it and it holds the
/// sandbox until its timeout.
#[test]
fn a_run_after_a_cancelled_busy_loop_starts_in_a_new_sandbox() {
    let (reg, _host) = setup();
    let (trigger, cancel) = CancelToken::new();
    let (live_tx, live_rx) = unbounded_channel();
    let looping = shaped_ctx(&reg, |ctx| {
        in_session(ctx);
        ctx.cancel = cancel;
        ctx.live_sink = Some(live_tx);
    });
    let run = parse_code(&reg, BUSY_LOOP);
    let cancel_once_looping = async {
        wait_until_shown(live_rx, LOOP_MARKER).await;
        trigger.cancel();
    };
    runtime().block_on(async { tokio::join!(run.execute(&looping), cancel_once_looping) });

    let err = exec_code(&reg, &shaped_ctx(&reg, in_session), "print(kept)")
        .expect_err("the new sandbox has no globals");
    assert!(err.contains(LOST_GLOBALS_HINT_SUBSTR), "got: {err}");
}

/// The first script holds the sandbox in a tool call until the second one
/// shows that it waits.
#[test]
fn a_run_behind_another_script_shows_that_it_waits() {
    let (reg, _host) = setup();
    let (holding, shown) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let tool = local_tool(ToolAudience::MAIN | ToolAudience::INTERPRETER, {
        let (holding, shown) = (Arc::clone(&holding), Arc::clone(&shown));
        move |_, _| {
            let (holding, shown) = (Arc::clone(&holding), Arc::clone(&shown));
            Box::pin(async move {
                holding.notify_one();
                shown.notified().await;
                Ok(CLIENT_TOOL_OUT.to_owned())
            })
        }
    });
    let first = shaped_ctx(&reg, |ctx| {
        in_session(ctx);
        ctx.local_tools = Arc::new(HashMap::from([(CLIENT_TOOL.to_owned(), tool)]));
    });
    let (live_tx, live_rx) = unbounded_channel();
    let second = shaped_ctx(&reg, |ctx| {
        in_session(ctx);
        ctx.live_sink = Some(live_tx);
    });
    let code = format!("kept = 41\nawait {CLIENT_TOOL}()");
    let release_once_shown = async {
        wait_until_shown(live_rx, WAITING_FOR_SCRIPT).await;
        shown.notify_one();
    };
    let queued = async {
        holding.notified().await;
        tokio::join!(
            parse_code(&reg, "print(kept)").execute(&second),
            release_once_shown
        )
        .0
    };
    let (_, queued) =
        runtime().block_on(async { tokio::join!(parse_code(&reg, &code).execute(&first), queued) });
    let out = queued.output.expect("the queued run succeeds");
    assert_eq!(out.as_text(), "41");
}

async fn wait_until_shown(mut live: UnboundedReceiver<ToolLive>, text: &str) {
    let mut bufs: Vec<Arc<SharedBuf>> = Vec::new();
    timeout(SHOWN_TIMEOUT, async {
        while !bufs.iter().any(|buf| buf.take().text().contains(text)) {
            while let Ok(event) = live.try_recv() {
                if let ToolLive::Buf(buf) = event {
                    bufs.push(buf);
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never showed {text:?}"));
}

#[test]
fn running_out_of_memory_says_the_globals_are_gone() {
    let err = run_after("kept = 41", OVER_LIMIT_ALLOC, in_session).expect_err("must not fit");
    assert!(err.contains(MEMORY_HINT_SUBSTR), "got: {err}");
}

#[test]
fn pathlib_is_preloaded() {
    let out = run_code(&format!("print(pathlib.Path('dir/{PATHLIB_NAME}').name)"))
        .expect("pathlib must work without an import");
    assert!(out.contains(PATHLIB_NAME), "got: {out}");
}

/// The model counts lines in the code it wrote, so the preamble it never sees
/// must not shift them. Guards the plugin passing the preamble as its own
/// option instead of pasting it onto the code.
#[test]
fn traceback_lines_are_numbered_from_the_users_first_line() {
    let err = run_code("x = 1\nprint(boom_undefined)").expect_err("undefined name must error");
    assert!(err.contains("line 2, in <module>"), "got: {err}");
}

#[test]
fn workflow_tool_not_callable_when_workflow_false() {
    let err = run_code("await wf_task(prompt='x')")
        .expect_err("workflow tool must not be in the fn-map when workflow=false");
    assert!(err.contains("wf_task"), "got: {err}");
}

/// Regression guard: the old `ctx:agent_context()` take() used to reset
/// audience/workflow reads, leaving workflow tools uncallable.
#[test]
fn workflow_tool_callable_when_workflow_true() {
    let out = run_code_with("result = await wf_task(prompt='x')\nprint(result)", |ctx| {
        ctx.workflow = true
    })
    .expect("workflow tool must be callable when workflow=true");
    assert!(out.contains(&format!("{TASK_PREFIX}x")), "got: {out}");
}

// --- context tools (MCP, client tools) ---

fn with_mcp(qualified: &'static str) -> impl FnOnce(&mut ToolContext) {
    move |ctx| ctx.mcp = Some(stub_session(&[(qualified, "")]))
}

/// A caller that drops MCP for a subagent must not hand it a description
/// promising MCP tools that subagent cannot call.
#[test_case::test_case(true ; "session_keeps_mcp")]
#[test_case::test_case(false ; "session_drops_mcp")]
fn agent_tools_describes_mcp_only_when_the_session_keeps_it(enabled: bool) {
    let (reg, _host) = setup_global();
    let ctx = shaped_ctx(&reg, with_mcp(MCP_TOOL_QUALIFIED));
    let desc = run_tool(
        &reg,
        &ctx,
        TOOLS_MCP_PROBE,
        serde_json::json!({ "mcp": enabled }),
    )
    .expect("probe must describe code_execution");
    assert_eq!(desc.contains(MCP_NOTE_SUBSTR), enabled, "got: {desc}");
}

/// The stub leaves the tool deferred, so binding it means reading the MCP index
/// rather than the request's tool array.
#[test_case::test_case(MCP_TOOL_QUALIFIED, MCP_TOOL_WIRE ; "deferred_tool_binds_its_wire_name")]
#[test_case::test_case(HYPHEN_QUALIFIED, HYPHEN_ALIAS    ; "hyphenated_tool_binds_an_alias")]
fn mcp_tool_is_callable_from_the_sandbox(qualified: &'static str, bound: &str) {
    let err = run_code_with(&format!("await {bound}()"), with_mcp(qualified))
        .expect_err("the stub transport fails every call");
    assert!(err.contains(MCP_REACHED_ERR), "got: {err}");
}

fn with_client_tool(audience: ToolAudience) -> impl FnOnce(&mut ToolContext) {
    let tool = local_tool(audience, |_, _| {
        Box::pin(async { Ok(CLIENT_TOOL_OUT.to_owned()) })
    });
    move |ctx| ctx.local_tools = Arc::new(HashMap::from([(CLIENT_TOOL.to_owned(), tool)]))
}

#[test]
fn client_tool_is_callable_when_it_admits_the_interpreter() {
    let out = run_code_with(
        &format!("print(await {CLIENT_TOOL}())"),
        with_client_tool(ToolAudience::MAIN | ToolAudience::INTERPRETER),
    )
    .expect("a client tool the interpreter may call must be callable");
    assert!(out.contains(CLIENT_TOOL_OUT), "got: {out}");
}

/// `MODEL` is what a host tool gets when nobody opted it in, and a subagent's
/// `structured_output` rides on that default.
#[test]
fn model_only_client_tool_stays_out_of_the_sandbox() {
    let err = run_code_with(
        &format!("await {CLIENT_TOOL}()"),
        with_client_tool(ToolAudience::MODEL),
    )
    .expect_err("a model-only host tool must not be bound at all");
    assert!(err.contains(NAME_ERROR), "got: {err}");
}

// --- script rendering ---

const SCRIPT_TOOL_ID: &str = "ce-script-1";
const MAX_SCRIPT_LINES: usize = 2000;
const EXPAND_NOTICE: &str = "click to expand";
const DIVIDER_LINE: &str = "──────";

fn event_ctx(reg: &Arc<ToolRegistry>) -> (ToolContext, UnboundedReceiver<maki_agent::Envelope>) {
    let (tx, rx) = unbounded_channel::<maki_agent::Envelope>();
    let event_tx = maki_agent::EventSender::new(tx, 0);
    let mut ctx = maki_agent::tools::test_support::stub_ctx_with(
        &AgentMode::Build,
        Some(&event_tx),
        Some(SCRIPT_TOOL_ID),
    );
    ctx.registry = Arc::clone(reg);
    (ctx, rx)
}

fn parse_code(reg: &ToolRegistry, code: &str) -> Box<dyn maki_agent::tools::ToolInvocation> {
    reg.get("code_execution")
        .expect("code_execution registered")
        .tool
        .parse(&serde_json::json!({ "code": code, "timeout": 10 }))
        .expect("parse failed")
}

fn start_preview_text(code: &str) -> String {
    let (reg, _host) = setup();
    let inv = parse_code(&reg, code);
    let (ctx, mut rx) = event_ctx(&reg);
    runtime().block_on(inv.start(&ctx));
    let body = iter::from_fn(|| rx.try_recv().ok())
        .find_map(|env| match env.event {
            maki_agent::AgentEvent::LiveToolBuf { id, body } if id == SCRIPT_TOOL_ID => Some(body),
            _ => None,
        })
        .expect("start must publish a preview buf");
    body.take().text()
}

#[test]
fn start_preview_contains_numbered_script_lines() {
    let text = start_preview_text("print('a')\nprint('b')");
    assert!(text.contains("1 print('a')"), "got: {text}");
    assert!(text.contains("2 print('b')"), "got: {text}");
}

#[test_case::test_case(MAX_SCRIPT_LINES, false ; "at_cap_shows_all_lines_without_notice")]
#[test_case::test_case(MAX_SCRIPT_LINES + 1, true ; "over_cap_hides_excess_with_notice")]
fn start_preview_caps_script_at_max_lines(total: usize, truncated: bool) {
    let code: String = (1..=total)
        .map(|i| format!("print({i})"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = start_preview_text(&code);
    assert!(
        text.contains(&format!("print({MAX_SCRIPT_LINES})")),
        "line at the cap must be visible"
    );
    assert!(
        !text.contains(&format!("print({})", MAX_SCRIPT_LINES + 1)),
        "line beyond the cap must be hidden"
    );
    assert_eq!(
        text.contains(EXPAND_NOTICE),
        truncated,
        "expand notice must appear iff truncated, tail: {}",
        &text[text.len().saturating_sub(200)..]
    );
}

/// The async highlight task may snapshot mid-run, but the reply's
/// `LiveToolBuf` and final `ToolSnapshot` always come after it, so the last
/// body event holds the final content whatever the highlight timing.
fn final_body_text(rx: &mut UnboundedReceiver<maki_agent::Envelope>) -> String {
    iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|env| match env.event {
            maki_agent::AgentEvent::ToolSnapshot { id, snapshot, .. } if id == SCRIPT_TOOL_ID => {
                Some(snapshot.text())
            }
            maki_agent::AgentEvent::LiveToolBuf { id, body } if id == SCRIPT_TOOL_ID => {
                Some(body.take().text())
            }
            _ => None,
        })
        .last()
        .expect("handler must publish a body")
}

/// Some call paths skip `start`, so `handler` must render the script itself.
#[test]
fn handler_renders_script_when_start_never_ran() {
    let (reg, _host) = setup();
    let inv = parse_code(&reg, "print('hi')");
    let (ctx, mut rx) = event_ctx(&reg);
    runtime()
        .block_on(inv.execute(&ctx))
        .output
        .expect("execute ok");
    let text = final_body_text(&mut rx);
    assert!(text.contains("1 print('hi')"), "script section: {text}");
    assert!(text.contains("\nhi"), "interpreter output below: {text}");
}

/// A regression here shows phantom numbered lines, or crashes `start`, which
/// silently swallows the preview since start errors are only logged.
#[test_case::test_case("print('a')\n\n\n" ; "trailing_newlines")]
#[test_case::test_case("" ; "empty_code")]
fn start_preview_renders_single_line(code: &str) {
    let text = start_preview_text(code);
    assert_eq!(
        text.trim_end().lines().count(),
        2,
        "one script line + divider, no phantom lines: {text:?}"
    );
    assert_eq!(text.trim_end().lines().last(), Some(DIVIDER_LINE));
}

#[test]
fn handler_error_keeps_script_and_drops_waiting_notice() {
    let (reg, _host) = setup();
    let inv = parse_code(&reg, "print(boom_undefined)");
    let (ctx, mut rx) = event_ctx(&reg);
    let err = runtime()
        .block_on(inv.execute(&ctx))
        .output
        .expect_err("undefined name must error");
    let text = final_body_text(&mut rx);

    assert!(
        text.contains("1 print(boom_undefined)"),
        "script header must survive the error path: {text}"
    );
    let exception = err.trim_end().lines().last().unwrap();
    assert!(
        text.contains(exception),
        "exception line must render below the script, err: {err:?}, body: {text}"
    );
    assert!(
        !text.contains("Waiting for output"),
        "placeholder must be cleared on error: {text}"
    );
}

fn restore_lines_with(code: &str, output: &str, is_error: bool, clicks: Vec<usize>) -> Vec<String> {
    let (_reg, host) = setup();
    let eh = host.event_handle();
    let (tx, mut rx) = unbounded_channel::<maki_agent::Envelope>();
    eh.request_restore(
        maki_lua::RestoreItem {
            tool: Arc::from("code_execution"),
            tool_use_id: SCRIPT_TOOL_ID.into(),
            output: output.into(),
            input: serde_json::json!({ "code": code }),
            is_error,
            tool_output_lines: maki_config::ToolOutputLines::default(),
            theme_gen: None,
            clicks,
            state: None,
            task_id: None,
            session_id: None,
            reason: maki_lua::RestoreReason::default(),
        },
        maki_agent::EventSender::new(tx, 0),
    );
    let snapshot = loop {
        let env = wait_next(&mut rx, std::time::Duration::from_secs(60))
            .expect("restore must emit a snapshot");
        if let maki_agent::AgentEvent::ToolSnapshot { id, snapshot, .. } = env.event
            && id == SCRIPT_TOOL_ID
        {
            break snapshot;
        }
    };
    snapshot.text().lines().map(str::to_owned).collect()
}

fn restore_lines(output: &str, is_error: bool) -> Vec<String> {
    restore_lines_with("print('x')", output, is_error, Vec::new())
}

#[test_case::test_case("out1\nout2", false, &["out1", "out2"] ; "output_lines_below_divider")]
#[test_case::test_case("boom", true, &["boom"] ; "error_output_below_divider")]
#[test_case::test_case("(no output)", false, &["No output"] ; "no_output_marker_renders_label")]
fn restore_body_is_script_divider_output(output: &str, is_error: bool, tail: &[&str]) {
    let mut expected = vec!["1 print('x')".to_owned(), DIVIDER_LINE.to_owned()];
    expected.extend(tail.iter().map(|s| (*s).to_owned()));
    assert_eq!(restore_lines(output, is_error), expected);
}

/// Restoring a session saved with the script expanded replays the buf's
/// click handler, so the header must rebuild past `MAX_SCRIPT_LINES`.
#[test]
fn restore_expanded_shows_full_script_beyond_cap() {
    let over = MAX_SCRIPT_LINES + 1;
    let code: String = (1..=over)
        .map(|i| format!("print({i})"))
        .collect::<Vec<_>>()
        .join("\n");
    let lines = restore_lines_with(&code, "out1", false, vec![0]);
    let text = lines.join("\n");
    assert!(
        text.contains(&format!("print({over})")),
        "expanded restore must show lines beyond the cap"
    );
    assert!(
        !text.contains(EXPAND_NOTICE),
        "no truncation notice when expanded"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("out1"),
        "output must stay below the expanded script"
    );
}
