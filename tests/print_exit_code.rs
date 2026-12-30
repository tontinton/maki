use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use maki_agent::tools::{BASH_TOOL_NAME, TODO_WRITE_TOOL_NAME};
use maki_providers::test_support::{Canned, isolated_home, serve};
use maki_storage::paths;

/// A 400, which no provider retries.
const REFUSED: Canned = Canned::json(
    400,
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"refused by the test"}}"#,
);
const FAILED_RUN: i32 = 1;
const TASK_CALL: Canned = Canned::sse(concat!(
    "event: message_start\n",
    r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}"#,
    "\n\nevent: content_block_start\n",
    r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"task","input":{}}}"#,
    "\n\nevent: content_block_delta\n",
    r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"description\":\"look around\",\"prompt\":\"look around\",\"subagent_type\":\"general\"}"}}"#,
    "\n\nevent: content_block_stop\n",
    r#"data: {"type":"content_block_stop","index":0}"#,
    "\n\nevent: message_delta\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
    "\n\nevent: message_stop\n",
    r#"data: {"type":"message_stop"}"#,
    "\n\n",
));

fn run(home: &Path, base_url: &str, flag: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_maki"))
        .args(["-p", flag, "--output-format", "json"])
        .args(["-m", "anthropic/claude-haiku-5-5", "hi"])
        .current_dir(home)
        .env("ANTHROPIC_API_KEY", "test")
        .env("ANTHROPIC_BASE_URL", base_url)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn refused_run(home: &Path) -> Output {
    let (base_url, _requests) = serve(&[REFUSED]);
    run(home, &base_url, "--no-plugins")
}

#[test]
fn a_failed_print_run_exits_non_zero() {
    let home = isolated_home();

    let output = refused_run(home.path());
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains(r#""is_error":true"#), "{output:?}");
    assert_eq!(output.status.code(), Some(FAILED_RUN), "{output:?}");
}

/// None of its denies count, and stderr is all that says so.
#[test]
fn a_print_run_names_a_permissions_file_it_cannot_read() {
    let home = isolated_home();
    let file = paths::config_dir().unwrap().join("permissions.toml");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "[bash\ndeny = [\"rm *\"]\n").unwrap();

    let output = refused_run(home.path());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(file.to_str().unwrap()), "{output:?}");
}

#[test]
fn a_print_run_never_offers_todo_write() {
    let home = isolated_home();
    let (base_url, requests) = serve(&[TASK_CALL, REFUSED, REFUSED]);

    let output = run(home.path(), &base_url, "--yolo");

    let requests = requests.lock().unwrap();
    let bodies: Vec<_> = requests
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body))
        .collect();
    assert_eq!(bodies.len(), 3, "{output:?}");
    for body in bodies {
        assert!(body.contains(BASH_TOOL_NAME), "{body}");
        assert!(!body.contains(TODO_WRITE_TOOL_NAME), "{body}");
    }
}
