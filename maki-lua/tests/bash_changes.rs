#![cfg(unix)]
//! The bundled bash plugin reports the files a command changed, for the user
//! only, through every path a model can run it by.

use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;

use maki_agent::agent::tool_dispatch;
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::{CallOrigin, ToolRegistry};
use maki_agent::{AgentMode, ChangeBody, ChangeKind, ToolDoneEvent, ToolOutput};
use maki_config::{PluginFileConfig, PluginsConfig};
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;

const CALL_ID: &str = "bash-changes";
const FILE: &str = "notes.txt";
const OLD: &str = "alpha\nbeta\n";
const ADDED_LINE: &str = "gamma-line";
const COMMAND: &str = "echo gamma-line >> notes.txt";
const FAILING_COMMAND: &str = "echo gamma-line >> notes.txt; exit 3";

fn repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join(FILE), OLD).unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "x",
        ],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    dir
}

fn run(tool: &str, input: Value, bash_opts: Value) -> ToolDoneEvent {
    let registry = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&registry)).unwrap();
    let mut bash = PluginFileConfig::default();
    bash.opts.extend(bash_opts.as_object().unwrap().clone());
    host.load_builtins(&PluginsConfig::from_plugins(HashMap::from([(
        "bash".to_owned(),
        bash,
    )])))
    .unwrap();
    let mut ctx = stub_ctx(&AgentMode::Build);
    ctx.registry = registry;
    ctx.config.rtk = false;
    runtime().block_on(tool_dispatch::run(
        CALL_ID.into(),
        tool,
        &input,
        &ctx,
        CallOrigin::Model,
    ))
}

fn bash_input(dir: &TempDir, command: &str) -> Value {
    json!({ "command": command, "workdir": dir.path() })
}

fn assert_reports_the_append(done: &ToolDoneEvent) {
    let text = done.output.as_text();
    let changes = done
        .output
        .file_changes()
        .unwrap_or_else(|| panic!("no changes reported beside: {text}"));
    let [file] = &changes.files[..] else {
        panic!("one file changed, got {:?}", changes.files);
    };
    assert!(file.path.ends_with(FILE));
    assert_eq!(file.kind, ChangeKind::Updated);
    assert!(matches!(
        file.body,
        ChangeBody::Text {
            added: 1,
            removed: 0,
            ..
        }
    ));
    assert!(
        !text.contains("beta"),
        "the model must not get the diff: {text}"
    );
}

#[test_case(COMMAND, false ; "success")]
#[test_case(FAILING_COMMAND, true ; "failure")]
fn a_command_reports_what_it_changed(command: &str, is_error: bool) {
    let dir = repo();
    let done = run("bash", bash_input(&dir, command), json!({}));
    assert_eq!(done.is_error, is_error);
    assert_reports_the_append(&done);
}

#[test]
fn a_batch_reports_what_its_commands_changed() {
    let dir = repo();
    let input = json!({ "tool_calls": [
        { "tool": "bash", "parameters": bash_input(&dir, COMMAND) }
    ] });
    assert_reports_the_append(&run("batch", input, json!({})));
}

#[test]
fn a_script_reports_what_its_commands_changed() {
    let dir = repo();
    let code = format!("await bash(command={COMMAND:?}, workdir={:?})", dir.path());
    assert_reports_the_append(&run("code_execution", json!({ "code": code }), json!({})));
}

#[test_case(COMMAND, json!({ "show_changes": false }) ; "option_off")]
#[test_case("cat notes.txt", json!({}) ; "read_only_command")]
fn nothing_is_reported(command: &str, opts: Value) {
    let dir = repo();
    let done = run("bash", bash_input(&dir, command), opts);
    assert!(!done.is_error, "{}", done.output.as_text());
    assert!(done.output.file_changes().is_none());
}

#[test]
fn changes_are_saved_with_the_session() {
    let dir = repo();
    let done = run("bash", bash_input(&dir, COMMAND), json!({}));
    let saved = serde_json::to_string(&*done.output).unwrap();
    assert!(saved.contains(ADDED_LINE));
    let loaded: ToolOutput = serde_json::from_str(&saved).unwrap();
    assert_eq!(loaded.file_changes(), done.output.file_changes());
}
