#![allow(clippy::disallowed_methods)]

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::iter;
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use maki_agent::agent::tool_dispatch;
use maki_agent::permissions::PermissionManager;
use maki_agent::tools::interpreter_bridge;
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{CallOrigin, ToolContext, ToolRegistry};
use maki_agent::{AgentEvent, AgentMode, EventSender};
use maki_config::{
    DEFAULT_BUILTINS, Effect, PermissionRule, PermissionsConfig, PluginFileConfig, PluginsConfig,
    ProjectConfig, ToolKey,
};
use maki_lua::test_support::runtime;
use maki_lua::{PluginHost, set_allowed_private_hosts};
use maki_providers::test_support::isolated_home;
use maki_storage::id::SessionRef;
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;

const TOOLS: &[&str] = &[
    "bash",
    "code_execution",
    "read",
    "write",
    "grep",
    "glob",
    "batch",
    "webfetch",
];
const NO_OUTPUT: &str = "(no output)";
const GREP_NOTE_TWO_LEFT: &str = "[limit of 1 reached, 2 more match groups from 2 files not shown]";
const GREP_NOTE_ONE_LEFT: &str = "[limit of 1 reached, 1 more match group from 1 file not shown]";
const GREP_NOTE_ONE_CUT: &str = "[1 line cut at 500 bytes, the `...` at the end is not in the file. Use read with limit=1 on a line for more of it]";
const GREP_COUNT_TOTAL: &str = "2 matching lines in 1 file";
const GREP_COUNT_FILE: &str = "a.rs: 2";
const GREP_COUNT_EXCLUDED_TOTAL: &str = "1 matching line in 1 file";
const GREP_COUNT_CUT_TOTAL: &str = "3 matching lines in 3 files";
const GREP_COUNT_NOTE_TWO_LEFT: &str = "[limit of 1 reached, 2 more files not shown]";
const GREP_COUNT_IN_CWD: &str = "1 matching line in 1 file\nCargo.toml: 1";
const GREP_DEFAULT_LIMIT: usize = 100;
const GREP_COUNT_NOTE_DEFAULT_LIMIT: &str = "[limit of 100 reached, 1 more file not shown]";
const GREP_FILES: &[&str] = &["a.rs", "b.toml", "c.md"];
const MODEL_BYTES: usize = 1024;
const MODEL_LINES: usize = 8;
const COMPACT_GLOB_LIMIT: usize = 100;
const TEST_TIMEOUT_SECS: u64 = 60;
const LAST_ITEM: &str = "final-item";
const LATIN1_HTML: &[u8] = b"<h1>caf\xe9</h1>";
const LOSSY_TEXT: &str = "caf\u{fffd}";
const LOSSY_MARKDOWN: &str = "# caf\u{fffd}";
const LEGACY_HTML_TYPE: &str = "text/html; charset=ISO-8859-1";
const HTML_TYPE: &str = "text/html; charset=utf-8";
const PAGE_BODY: &str = "body";
const MARKDOWN_TYPE: &str = "text/markdown; charset=utf-8";
const MARKDOWN_PAGE: &str = "# Title\n\n<b>kept as sent</b>";
const ACCEPT_MARKDOWN_FIRST: &str = "accept: text/markdown,";
const SCRIPTED_PAGE: &[u8] = br#"<style>p{}</style><noscript>enable js</noscript><script type="application/json">{"menu":1}</script><p>body</p>"#;
const LANDMARK_PAGE: &[u8] =
    br#"<nav><a href="/">Home</a></nav><main><p>body</p></main><footer>legal</footer>"#;
const PLAIN_TYPE: &str = "text/plain; charset=utf-8";
const ONE_LINE_BYTES: usize = 4 * 1024 * 1024;
const SAVED_PREFIX: &str = "Page saved to ";
const LAST_HEADING: &str = "## End";
const READ_LINE_BYTES: usize = 500;
const COMPACT_READ_LIMIT: i32 = 10_000;
const OUTLINE_HEADINGS: usize = 100;
const HEADING_ENTRY: &str = ": #";
const TOP_HEADING_ENTRY: &str = ": # ";
const GREP_HINT: &str = "Search it with grep";
const LEFT_OUT_NOTE: &str = " more headings, grep for '^#' to list them]";
const LATIN1_E_ACUTE: u8 = 0xe9;
const BINARY_TYPE: &str = "application/pdf";
const BINARY_PAYLOAD: &[u8] = b"%PDF-1.7\n\0\x01\x02";
const BINARY_ERROR: &str = "error: binary content (application/pdf) cannot be displayed as text";
const HTML_WITH_NUL: &[u8] = b"<script>x=\"__root__\0\"</script><p>body</p>";
const TEXT_WITH_NUL: &[u8] = b"bo\0dy";
const PLAIN_BINARY_ERROR: &str =
    "error: binary content (text/plain; charset=utf-8) cannot be displayed as text";
const CALL_ID: &str = "output-test";
const PROMPT_PLUGIN: &str = "guard";
const ALLOW_EVERY_PROMPT: &str =
    r#"maki.api.set_slot("permission.prompt", function() return { decision = "allow" } end)"#;
#[cfg(unix)]
const RTK_FIXTURE_DIR: &str = "MAKI_TEST_RTK_DIR";
#[cfg(unix)]
const RTK_LOG: &str = "MAKI_TEST_RTK_LOG";
#[cfg(unix)]
const RTK_COMMAND: &str = "printf original";
const RELAY: &str = r#"
local COMPACT_READ_LIMIT = 10000
maki.api.register_tool({
    name = "relay_read",
    description = "nested read fixture",
    schema = {
        type = "object",
        properties = { path = { type = "string" }, mode = { type = "string" } },
    },
    handler = function(input, ctx)
        local limit = input.mode == "compact" and COMPACT_READ_LIMIT or 0
        local out, err = maki.agent.call_tool(ctx, "read", {
            path = input.path, offset = 1, limit = limit,
        }, input.mode and { output_mode = input.mode } or nil)
        return { llm_output = out or err, is_error = err ~= nil }
    end,
})
maki.api.register_tool({
    name = "relay_batch",
    description = "nested batch fixture",
    schema = { type = "object", properties = { path = { type = "string" } } },
    handler = function(input, ctx)
        return maki.agent.call_tool(ctx, "batch", { tool_calls = {
            { tool = "read", parameters = { path = input.path, offset = 1, limit = 0 } },
        } })
    end,
})
"#;

fn setup() -> (Arc<ToolRegistry>, PluginHost, ToolContext) {
    let registry = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&registry)).unwrap();
    let plugins = DEFAULT_BUILTINS
        .iter()
        .filter(|name| !TOOLS.contains(name))
        .map(|name| {
            (
                (*name).to_owned(),
                PluginFileConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
        })
        .collect();
    host.load_builtins(&PluginsConfig::from_plugins(plugins))
        .unwrap();
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.registry = Arc::clone(&registry);
    ctx.config.rtk = false;
    ctx.config.max_output_bytes = MODEL_BYTES;
    ctx.config.max_output_lines = MODEL_LINES;
    (registry, host, ctx)
}

fn run(ctx: &ToolContext, name: &str, input: Value) -> Result<String, String> {
    let done = runtime().block_on(tool_dispatch::run(
        CALL_ID.into(),
        name,
        &input,
        ctx,
        CallOrigin::Model,
    ));
    interpreter_bridge::flatten(&done)
}

fn python(ctx: &ToolContext, code: &str) -> Result<String, String> {
    run(
        ctx,
        "code_execution",
        json!({ "code": code, "timeout": TEST_TIMEOUT_SECS }),
    )
}

#[test]
#[cfg(unix)]
fn python_parses_complete_bash_json_with_bounded_final_output() {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("payload.json");
    let mut items = vec!["x".repeat(MODEL_BYTES); 128];
    items.push(LAST_ITEM.to_owned());
    let payload = serde_json::to_string(&items).unwrap();
    fs::write(&path, &payload).unwrap();
    let command = format!("cat '{}'", path.display());
    let code = format!(
        "text = await bash(command={command:?})\ndata = json.loads(text)\nprint(len(text), len(data), data[-1])"
    );
    let output = python(&ctx, &code).expect("Python must parse the complete command result");
    assert_eq!(
        output.trim(),
        format!("{} {} {LAST_ITEM}", payload.len(), items.len())
    );
    assert!(output.len() < MODEL_BYTES);
    let model_output = run(&ctx, "bash", json!({ "command": command })).unwrap();
    assert!(model_output.contains("[truncated"));
    assert!(!model_output.contains(LAST_ITEM));
    let returned = python(&ctx, &format!("await bash(command={command:?})")).unwrap();
    assert!(returned.starts_with("return: "));
    assert!(returned.contains("[truncated"));
    assert!(returned.len() < MODEL_BYTES * 2);
}

#[test_case::test_case("pass" ; "nothing")]
#[test_case::test_case("print()" ; "an_empty_line")]
fn python_without_output_says_so(code: &str) {
    let (_registry, _host, ctx) = setup();
    assert_eq!(python(&ctx, code).unwrap(), NO_OUTPUT);
}

#[test]
fn final_python_output_keeps_model_limits() {
    let (_registry, _host, ctx) = setup();
    let output = python(&ctx, &format!("print('x' * {})", MODEL_BYTES * 2)).unwrap();
    assert!(output.contains("[truncated"));
    assert!(output.len() < MODEL_BYTES * 2);
    let output = python(
        &ctx,
        &format!(
            "print('\\n'.join(str(i) for i in range({})))",
            MODEL_LINES * 3
        ),
    )
    .unwrap();
    let last = MODEL_LINES * 3 - 1;
    assert!(output.starts_with("0\n1\n"), "head kept: {output}");
    assert!(output.contains("[truncated "), "middle cut: {output}");
    assert!(output.contains(&format!("\n{last}")), "tail kept: {output}");
    assert!(
        !output.contains(&format!("\n{}\n", MODEL_LINES * 2)),
        "middle dropped: {output}"
    );
}

#[test_case::test_case(1, 0, MODEL_LINES * 3 ; "through_eof")]
#[test_case::test_case(3, MODEL_LINES + 2, MODEL_LINES + 2 ; "explicit_range")]
fn python_read_preserves_long_lines_and_requested_range(offset: usize, limit: usize, count: usize) {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long-lines.txt");
    let lines: Vec<String> = (0..MODEL_LINES * 3)
        .map(|i| format!("{}record-{i}", "x".repeat(MODEL_BYTES)))
        .collect();
    fs::write(&path, lines.join("\n")).unwrap();
    let expected_last = &lines[offset + count - 2];
    let code = format!(
        "text = await read(path={:?}, offset={offset}, limit={limit})\nlines = [line.split(': ', 1)[1] for line in text.splitlines() if re.match(r'^\\s*\\d+: ', line)]\nprint(len(lines), lines[-1] == {expected_last:?})",
        path.to_str().unwrap()
    );
    assert_eq!(python(&ctx, &code).unwrap().trim(), format!("{count} True"));
    let model_limit = if limit == 0 { count } else { limit };
    let model_output = run(
        &ctx,
        "read",
        json!({ "path": path, "offset": offset, "limit": model_limit }),
    )
    .unwrap();
    assert!(!model_output.contains(expected_last));
}

#[test]
fn python_grep_preserves_match_and_context_text() {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grep.txt");
    let context = "c".repeat(MODEL_BYTES) + "context-end";
    let matched = "m".repeat(MODEL_BYTES) + "needle-end";
    fs::write(&path, format!("{context}\n{matched}\n{context}")).unwrap();
    let code = format!(
        "text = await grep(pattern='needle', path={:?}, context_before=1, context_after=1, limit=1)\nprint(text.count({context:?}), {matched:?} in text)",
        path.to_str().unwrap()
    );
    assert_eq!(python(&ctx, &code).unwrap().trim(), "2 True");
    let model_output = run(
        &ctx,
        "grep",
        json!({ "pattern": "needle", "path": path,
        "context_before": 1, "context_after": 1, "limit": 1 }),
    )
    .unwrap();
    assert!(!model_output.contains("needle-end"));
}

#[test]
fn grep_tells_the_model_which_lines_it_cut() {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grep.txt");
    fs::write(
        &path,
        format!("needle\n{}needle\n", "m".repeat(MODEL_BYTES)),
    )
    .unwrap();
    let model_output = run(&ctx, "grep", json!({ "pattern": "needle", "path": path })).unwrap();
    assert!(model_output.ends_with(GREP_NOTE_ONE_CUT), "{model_output}");
}

#[test_case::test_case(3, 1, GREP_NOTE_TWO_LEFT ; "plural")]
#[test_case::test_case(2, 1, GREP_NOTE_ONE_LEFT ; "singular")]
#[test_case::test_case(3, 0, GREP_NOTE_TWO_LEFT ; "zero_limit_still_shows_one")]
fn grep_tells_the_model_what_the_limit_cut(files: usize, limit: i64, expected: &str) {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    for name in &GREP_FILES[..files] {
        fs::write(dir.path().join(name), "needle\n").unwrap();
    }
    let input = json!({ "pattern": "needle", "path": dir.path(),
        "include": "*.{rs,toml,md}", "limit": limit });
    let model_output = run(&ctx, "grep", input).unwrap();
    assert!(model_output.ends_with(expected), "{model_output}");
}

#[test_case::test_case(false, "needle one" ; "lines")]
#[test_case::test_case(true, GREP_COUNT_EXCLUDED_TOTAL ; "count")]
fn grep_exclude_drops_matching_lines(count: bool, expected: &str) {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "needle one\n// needle two\n").unwrap();
    let input = json!({ "pattern": "needle", "path": dir.path(),
        "exclude": r"^\s*//", "count": count });
    let model_output = run(&ctx, "grep", input).unwrap();
    assert!(model_output.contains(expected), "{model_output}");
    assert!(!model_output.contains("two"), "{model_output}");
}

#[test]
fn grep_count_returns_counts_without_the_matching_lines() {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "needle one\nhay\nneedle two\n").unwrap();
    fs::write(dir.path().join("b.rs"), "hay\n").unwrap();
    let input = json!({ "pattern": "needle", "path": dir.path(), "count": true });
    let model_output = run(&ctx, "grep", input).unwrap();
    let (total, files) = model_output.split_once('\n').unwrap();
    assert_eq!(total, GREP_COUNT_TOTAL);
    assert!(files.ends_with(GREP_COUNT_FILE), "{model_output}");
    assert!(!model_output.contains("needle"), "{model_output}");
}

#[test]
fn grep_count_shortens_paths_under_the_cwd() {
    let (_registry, _host, ctx) = setup();
    let path = env::current_dir().unwrap().join("Cargo.toml");
    let input = json!({ "pattern": r"^\[package\]", "path": path, "count": true });
    assert_eq!(run(&ctx, "grep", input).unwrap(), GREP_COUNT_IN_CWD);
}

/// A script that joins or opens a `~/` path gets a file that does not exist.
#[test]
fn glob_and_grep_count_spell_out_the_home_directory() {
    let home = isolated_home();
    let (_registry, _host, ctx) = setup();
    let file = home.path().join(GREP_FILES[0]).display().to_string();
    fs::write(&file, "needle\n").unwrap();

    let input = json!({ "pattern": GREP_FILES[0], "path": home.path() });
    assert_eq!(run(&ctx, "glob", input).unwrap(), file);

    let input = json!({ "pattern": "needle", "path": home.path(), "count": true });
    let counted = run(&ctx, "grep", input).unwrap();
    assert_eq!(counted.lines().last(), Some(&*format!("{file}: 1")));
}

#[test]
fn grep_count_limit_cuts_the_files_but_not_the_total() {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    for name in GREP_FILES {
        fs::write(dir.path().join(name), "needle\n").unwrap();
    }
    let input = json!({ "pattern": "needle", "path": dir.path(), "count": true, "limit": 1 });
    let model_output = run(&ctx, "grep", input).unwrap();
    let lines: Vec<_> = model_output.lines().collect();
    let [total, _file, "", note] = lines[..] else {
        panic!("{model_output}");
    };
    assert_eq!(total, GREP_COUNT_CUT_TOTAL);
    assert_eq!(note, GREP_COUNT_NOTE_TWO_LEFT);
}

#[test]
fn grep_count_default_limit_spares_scripts() {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    let files = GREP_DEFAULT_LIMIT + 1;
    for i in 0..files {
        fs::write(dir.path().join(format!("{i}.txt")), "needle\n").unwrap();
    }
    let input = json!({ "pattern": "needle", "path": dir.path(), "count": true });
    let model_output = run(&ctx, "grep", input).unwrap();
    assert!(
        model_output.ends_with(GREP_COUNT_NOTE_DEFAULT_LIMIT),
        "{model_output}"
    );
    let code = format!(
        "text = await grep(pattern='needle', path={:?}, count=True)\nprint(len(text.splitlines()) - 1)",
        dir.path().to_str().unwrap()
    );
    assert_eq!(python(&ctx, &code).unwrap().trim(), files.to_string());
}

#[test]
fn python_glob_preserves_all_results_beyond_compact_limit() {
    let (_registry, _host, mut ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    let count = COMPACT_GLOB_LIMIT + MODEL_LINES * 3;
    for i in 0..count {
        fs::write(dir.path().join(format!("record-{i}.txt")), "").unwrap();
    }
    let code = format!(
        "paths = (await glob(pattern='*.txt', path={:?})).splitlines()\nprint(len(paths))",
        dir.path().to_str().unwrap()
    );
    assert_eq!(python(&ctx, &code).unwrap().trim(), count.to_string());
    assert!(
        run(
            &ctx,
            "glob",
            json!({ "pattern": "*.txt", "path": dir.path() })
        )
        .unwrap()
        .contains("[truncated")
    );
    ctx.config.max_output_lines = count;
    ctx.config.max_output_bytes = count * MODEL_BYTES;
    let compact = run(
        &ctx,
        "glob",
        json!({ "pattern": "*.txt", "path": dir.path() }),
    )
    .unwrap();
    assert_eq!(compact.lines().count(), COMPACT_GLOB_LIMIT);
}

#[test]
#[cfg(unix)]
fn python_bash_returns_full_output_and_keeps_complete_error_output() {
    let (_registry, _host, ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lines.txt");
    let lines: Vec<String> = (0..MODEL_LINES * 3)
        .map(|i| format!("record-{i}"))
        .collect();
    fs::write(&path, lines.join("\n")).unwrap();
    let command = format!("cat '{}'", path.display());
    let code = format!("text = await bash(command={command:?})\nprint(len(text.splitlines()))");
    assert_eq!(python(&ctx, &code).unwrap().trim(), lines.len().to_string());
    let failing = command + "; exit 7";
    let code = format!(
        "try:\n    await bash(command={failing:?})\nexcept RuntimeError as error:\n    print({:?} in str(error), 'Exit code: 7' in str(error))",
        lines.last().unwrap()
    );
    assert_eq!(python(&ctx, &code).unwrap().trim(), "True True");
    let uncaught = python(&ctx, &format!("await bash(command={failing:?})")).unwrap_err();
    assert!(uncaught.contains("[truncated"));
    assert!(uncaught.len() < MODEL_BYTES);
    assert!(
        uncaught.contains("Exit code: 7"),
        "error tail kept: {uncaught}"
    );
}

#[test]
fn lua_calls_default_to_full_with_isolated_compact_overrides() {
    let (_registry, host, ctx) = setup();
    host.load_source("relay", RELAY).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("records.txt");
    let count = MODEL_LINES * 3;
    let content = (0..count)
        .map(|i| format!("record-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, &content).unwrap();
    let full = run(&ctx, "relay_read", json!({ "path": path })).unwrap();
    assert_eq!(
        full.lines()
            .filter(|line| line.contains(": record-"))
            .count(),
        count
    );
    let code = format!(
        "a, b = await gather(relay_read(path={0:?}), relay_read(path={0:?}, mode='compact'))\nprint(len([line for line in a.splitlines() if ': record-' in line]), len([line for line in b.splitlines() if ': record-' in line]))",
        path.to_str().unwrap()
    );
    assert_eq!(
        python(&ctx, &code).unwrap().trim(),
        format!("{count} {MODEL_LINES}")
    );
    let batch = run(
        &ctx,
        "batch",
        json!({ "tool_calls": [{ "tool": "read", "parameters": {
            "path": path, "offset": 1, "limit": COMPACT_READ_LIMIT
        }}] }),
    )
    .unwrap();
    assert!(batch.contains("Truncated lines"));
    assert!(!batch.contains(&format!("record-{}", count - 1)));
    let full_batch = run(&ctx, "relay_batch", json!({ "path": path })).unwrap();
    assert_eq!(
        full_batch
            .lines()
            .filter(|line| line.contains(": record-"))
            .count(),
        count
    );
    let error = python(
        &ctx,
        &format!(
            "await relay_read(path={:?}, mode='invalid')",
            path.to_str().unwrap()
        ),
    )
    .unwrap_err();
    assert!(error.contains("output_mode must be 'full' or 'compact'"));
}

#[test]
fn programmatic_output_passes_through_output_hooks_once() {
    let (_registry, host, ctx) = setup();
    host.load_source(
        "redact",
        &format!(
            r#"
local calls = 0
maki.api.set_slot("tool.read.output", function(_, output, ctx)
    calls = calls + 1
    output.text = ctx.output_mode == "full" and output.text:find("{LAST_ITEM}", 1, true)
        and "redacted:" .. calls or "incomplete"
    return output
end)
"#
        ),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.txt");
    fs::write(&path, "private\n".repeat(MODEL_LINES * 3) + LAST_ITEM).unwrap();
    let code = format!(
        "print(await read(path={:?}, offset=1, limit=0))",
        path.to_str().unwrap()
    );
    assert_eq!(python(&ctx, &code).unwrap().trim(), "redacted:1");
}

#[test]
fn programmatic_input_hooks_can_deny_the_call() {
    let (_registry, host, ctx) = setup();
    host.load_source(
        "deny",
        r#"
maki.api.set_slot("tool.read.input", function() return nil, "read blocked" end)
"#,
    )
    .unwrap();
    let error = python(&ctx, "await read(path='does-not-exist', offset=1, limit=0)").unwrap_err();
    assert!(error.contains("read blocked"));
    assert!(!error.contains("read error"));
}

#[test]
fn programmatic_mode_keeps_permission_denials() {
    let (_registry, _host, mut ctx) = setup();
    let dir = tempfile::tempdir().unwrap();
    ctx.permissions = Arc::new(PermissionManager::new(
        PermissionsConfig {
            rules: vec![PermissionRule {
                tool: ToolKey::native("write"),
                scope: None,
                effect: Effect::Deny,
            }],
            ..Default::default()
        },
        dir.path().to_owned(),
        ProjectConfig::discover(dir.path()),
        Arc::default(),
    ));
    let path = dir.path().join("secret.txt");
    fs::write(&path, LAST_ITEM).unwrap();
    let error = python(
        &ctx,
        &format!(
            "await write(path={:?}, content='changed')",
            path.to_str().unwrap()
        ),
    )
    .unwrap_err();
    assert!(!error.contains(LAST_ITEM));
    assert!(error.contains("denied"), "{error}");
    assert_eq!(fs::read_to_string(&path).unwrap(), LAST_ITEM);
}

/// Nobody saw a prompt for the write inside the script, so the code_execution
/// row is where the user learns a plugin let it through.
#[test]
fn a_write_a_plugin_allowed_inside_python_marks_the_code_execution_row() {
    let (_registry, host, mut ctx) = setup();
    host.load_source(PROMPT_PLUGIN, ALLOW_EVERY_PROMPT).unwrap();
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    // A write outside the project prompts, and nobody is here to answer it.
    ctx.permissions = Arc::new(PermissionManager::new(
        PermissionsConfig::default(),
        project.path().to_owned(),
        ProjectConfig::discover(project.path()),
        Arc::default(),
    ));
    let (event_tx, mut events) = unbounded_channel();
    ctx.event_tx = EventSender::new(event_tx, 0);
    ctx.tool_use_id = Some(CALL_ID.to_owned());
    let path = outside.path().join("allowed.txt");

    python(
        &ctx,
        &format!(
            "await write(path={:?}, content={LAST_ITEM:?})",
            path.to_str().unwrap()
        ),
    )
    .expect("the plugin allowed the write");

    assert_eq!(fs::read_to_string(&path).unwrap(), LAST_ITEM);
    let marked: Vec<(String, String)> = iter::from_fn(|| events.try_recv().ok())
        .filter_map(|envelope| match envelope.event {
            AgentEvent::AllowedByPlugin { id, plugin } => Some((id, plugin)),
            _ => None,
        })
        .collect();
    assert_eq!(marked, [(CALL_ID.to_owned(), PROMPT_PLUGIN.to_owned())]);
}

fn serve_once(content_type: &str, payload: &[u8]) -> (String, JoinHandle<String>) {
    set_allowed_private_hosts(&["127.0.0.1".to_owned()]);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    response.extend_from_slice(payload);
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        stream.write_all(&response).unwrap();
        String::from_utf8(request).unwrap().to_ascii_lowercase()
    });
    (url, server)
}

#[test]
fn python_webfetch_parses_complete_response_text() {
    let (_registry, _host, ctx) = setup();
    let payload = json!({ "padding": "x".repeat(MODEL_BYTES * 2), "last": LAST_ITEM }).to_string();
    let (url, server) = serve_once("application/json", payload.as_bytes());
    let code = format!(
        "data = json.loads(await webfetch(url={url:?}, format='text'))\nprint(data['last'])"
    );
    let output = python(&ctx, &code).unwrap();
    server.join().unwrap();
    assert_eq!(output.trim(), LAST_ITEM);
}

#[test_case::test_case("markdown", LEGACY_HTML_TYPE, LATIN1_HTML, Ok(LOSSY_MARKDOWN) ; "legacy_html_to_markdown")]
#[test_case::test_case("text", LEGACY_HTML_TYPE, LATIN1_HTML, Ok(LOSSY_TEXT) ; "legacy_html_to_text")]
#[test_case::test_case("text", BINARY_TYPE, BINARY_PAYLOAD, Err(BINARY_ERROR) ; "binary_rejected")]
#[test_case::test_case("markdown", HTML_TYPE, HTML_WITH_NUL, Ok(PAGE_BODY) ; "declared_html_with_nul_kept")]
#[test_case::test_case("html", PLAIN_TYPE, TEXT_WITH_NUL, Err(PLAIN_BINARY_ERROR) ; "plain_text_with_nul_rejected")]
fn webfetch_decodes_legacy_bytes_for_display(
    format: &str,
    content_type: &str,
    payload: &[u8],
    expected: Result<&str, &str>,
) {
    let (_registry, _host, ctx) = setup();
    let (url, server) = serve_once(content_type, payload);
    let output = run(&ctx, "webfetch", json!({ "url": url, "format": format }));
    server.join().unwrap();
    assert_eq!(
        output.as_deref().map(str::trim).map_err(String::as_str),
        expected
    );
}

#[test]
fn webfetch_markdown_drops_scripts_and_styles() {
    let (_registry, _host, ctx) = setup();
    let (url, server) = serve_once(HTML_TYPE, SCRIPTED_PAGE);
    let output = run(&ctx, "webfetch", json!({ "url": url })).unwrap();
    server.join().unwrap();
    assert_eq!(output.trim(), PAGE_BODY);
}

#[test_case::test_case("markdown" ; "markdown")]
#[test_case::test_case("text" ; "text")]
fn webfetch_keeps_only_the_main_element(format: &str) {
    let (_registry, _host, ctx) = setup();
    let (url, server) = serve_once(HTML_TYPE, LANDMARK_PAGE);
    let output = run(&ctx, "webfetch", json!({ "url": url, "format": format })).unwrap();
    server.join().unwrap();
    assert_eq!(output.trim(), PAGE_BODY);
}

#[test_case::test_case("word ", " " ; "wrapped_at_spaces")]
#[test_case::test_case("\u{8a9e}", "" ; "cut_between_characters_without_spaces")]
fn webfetch_saves_a_long_page_and_replies_with_its_outline(word: &str, joiner: &str) {
    let (_registry, _host, mut ctx) = setup();
    ctx.session_id = Some(SessionRef::generate());
    let paragraph = word.repeat(MODEL_BYTES);
    let page = format!("<h1>Title</h1><p>{paragraph}</p><h2>End</h2><p>{LAST_ITEM}</p>");
    let (url, server) = serve_once(HTML_TYPE, page.as_bytes());
    let output = run(&ctx, "webfetch", json!({ "url": url })).unwrap();
    server.join().unwrap();

    assert!(output.len() < MODEL_BYTES, "{output}");
    let (path, _) = output
        .strip_prefix(SAVED_PREFIX)
        .and_then(|rest| rest.split_once(" ("))
        .expect(&output);
    let saved = fs::read_to_string(path).unwrap();
    let lines: Vec<&str> = saved.lines().collect();
    assert!(lines.iter().all(|line| line.len() <= READ_LINE_BYTES));
    assert!(saved.replace('\n', joiner).contains(paragraph.trim()));
    assert_eq!(lines.last(), Some(&LAST_ITEM));
    let heading_line: usize = output
        .lines()
        .find_map(|line| line.strip_suffix(&format!(": {LAST_HEADING}")))
        .expect(&output)
        .parse()
        .unwrap();
    assert_eq!(lines[heading_line - 1], LAST_HEADING);
}

#[test_case::test_case(1, OUTLINE_HEADINGS - 1, 0, 0 => (OUTLINE_HEADINGS, 1, None) ; "every_heading_when_they_fit")]
#[test_case::test_case(1, OUTLINE_HEADINGS + 5, 0, 0 => (OUTLINE_HEADINGS, 1, Some(6)) ; "a_level_that_overflows_fills_the_rest")]
#[test_case::test_case(OUTLINE_HEADINGS, 0, 3, 0 => (OUTLINE_HEADINGS, OUTLINE_HEADINGS, Some(3)) ; "deeper_levels_dropped_once_full")]
#[test_case::test_case(2, 0, 3, 5 => (10, 2, None) ; "a_skipped_level_does_not_stop_the_search")]
#[test_case::test_case(OUTLINE_HEADINGS + 5, 0, 0, 0 => (OUTLINE_HEADINGS, OUTLINE_HEADINGS, Some(5)) ; "one_level_cut_at_the_cap")]
fn webfetch_outline_keeps_the_levels_that_fit(
    h1: usize,
    h2: usize,
    h3: usize,
    h4: usize,
) -> (usize, usize, Option<usize>) {
    let (_registry, _host, mut ctx) = setup();
    ctx.session_id = Some(SessionRef::generate());
    // Deepest level first, so a cut in page order would lose the top headings.
    let page: String = [(4, h4), (3, h3), (2, h2), (1, h1)]
        .iter()
        .flat_map(|&(level, count)| {
            (0..count).map(move |n| {
                format!(
                    "<h{level}>Part {n}</h{level}><p>{}</p>",
                    "word ".repeat(MODEL_BYTES)
                )
            })
        })
        .collect();
    ctx.config.max_output_bytes = page.len();
    ctx.config.max_output_lines = OUTLINE_HEADINGS * 2;
    let (url, server) = serve_once(HTML_TYPE, page.as_bytes());
    let output = run(&ctx, "webfetch", json!({ "url": url })).unwrap();
    server.join().unwrap();

    assert!(output.contains(GREP_HINT), "{output}");
    let shown = |marker: &str| output.lines().filter(|line| line.contains(marker)).count();
    let left_out = output
        .lines()
        .find_map(|line| line.strip_suffix(LEFT_OUT_NOTE))
        .map(|line| line.trim_start_matches('[').parse().unwrap());
    (shown(HEADING_ENTRY), shown(TOP_HEADING_ENTRY), left_out)
}

/// Copying the rest of the line after every cut took minutes at this size.
#[test]
fn webfetch_wraps_a_one_line_file_of_megabytes() {
    let (_registry, _host, mut ctx) = setup();
    ctx.session_id = Some(SessionRef::generate());
    let (url, server) = serve_once(PLAIN_TYPE, &vec![b'x'; ONE_LINE_BYTES]);
    let output = run(&ctx, "webfetch", json!({ "url": url })).unwrap();
    server.join().unwrap();
    assert!(output.starts_with(SAVED_PREFIX), "{output}");
}

#[test]
fn webfetch_markdown_asks_for_markdown_first_and_keeps_it() {
    let (_registry, _host, ctx) = setup();
    let (url, server) = serve_once(MARKDOWN_TYPE, MARKDOWN_PAGE.as_bytes());
    let output = run(&ctx, "webfetch", json!({ "url": url })).unwrap();
    let request = server.join().unwrap();
    assert!(request.contains(ACCEPT_MARKDOWN_FIRST), "{request}");
    assert_eq!(output.trim(), MARKDOWN_PAGE);
}

#[test_case::test_case("text" ; "stripped_html")]
#[test_case::test_case("html" ; "raw_html")]
fn webfetch_legacy_bytes_stay_within_the_output_budget(format: &str) {
    let (_registry, _host, ctx) = setup();
    let (url, server) = serve_once(LEGACY_HTML_TYPE, &[LATIN1_E_ACUTE; MODEL_BYTES * 2]);
    let output = run(&ctx, "webfetch", json!({ "url": url, "format": format })).unwrap();
    server.join().unwrap();
    assert!(output.contains("[truncated"));
    assert!(output.len() < MODEL_BYTES * 2);
}

#[test]
#[cfg(unix)]
fn programmatic_bash_skips_automatic_rtk_rewriting() {
    if let Some(dir) = env::var_os(RTK_FIXTURE_DIR) {
        let (_registry, _host, mut ctx) = setup();
        ctx.config.rtk = true;
        assert_eq!(
            run(&ctx, "bash", json!({ "command": RTK_COMMAND })).unwrap(),
            "rewritten"
        );
        let log_path = Path::new(&dir).join("calls.txt");
        let before = fs::read_to_string(&log_path).unwrap();
        assert!(before.contains("--version"));
        assert!(before.contains("rewrite"));
        assert_eq!(
            python(&ctx, &format!("print(await bash(command={RTK_COMMAND:?}))"))
                .unwrap()
                .trim(),
            "original"
        );
        assert_eq!(fs::read_to_string(&log_path).unwrap(), before);
        assert_eq!(
            python(&ctx, "print(await bash(command='rtk emit'))")
                .unwrap()
                .trim(),
            "explicit"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rtk = dir.path().join("rtk");
    fs::write(
        &rtk,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$MAKI_TEST_RTK_LOG"
case "$1" in
  --version) printf 'rtk fixture\n' ;;
  rewrite) printf 'printf rewritten\n' ;;
  emit) printf 'explicit\n' ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&rtk, fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![dir.path().to_owned()];
    paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    let output = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "programmatic_bash_skips_automatic_rtk_rewriting",
            "--nocapture",
        ])
        .env(RTK_FIXTURE_DIR, dir.path())
        .env(RTK_LOG, dir.path().join("calls.txt"))
        .env("PATH", env::join_paths(paths).unwrap())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
