use std::process::{Command, Stdio};

use maki_providers::test_support::{Canned, isolated_home, serve};

const TOKEN_VAR: &str = "OSC7577_TOKEN";
const TOKEN: &str = "dummy-token-replace-me";
const NO_TOKEN: &str = "token=[]";
const PRINT_TOKEN: Canned = Canned::sse(concat!(
    "event: message_start\n",
    r#"data: {"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":1}}}"#,
    "\n\nevent: content_block_start\n",
    r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"bash"}}"#,
    "\n\nevent: content_block_delta\n",
    r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"echo token=[$OSC7577_TOKEN]\",\"description\":\"Print it\"}"}}"#,
    "\n\nevent: content_block_stop\n",
    r#"data: {"type":"content_block_stop","index":0}"#,
    "\n\nevent: message_delta\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}"#,
    "\n\nevent: message_stop\n",
    r#"data: {"type":"message_stop"}"#,
    "\n\n",
));
const STOP: Canned = Canned::json(
    400,
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"the test has what it needs"}}"#,
);

#[test]
fn a_tool_does_not_inherit_the_resume_token() {
    let home = isolated_home();
    let (base_url, requests) = serve(&[PRINT_TOKEN, STOP]);

    let output = Command::new(env!("CARGO_BIN_EXE_maki"))
        .args(["-p", "--no-plugins", "--yolo"])
        .args(["-m", "anthropic/claude-haiku-5-5", "hi"])
        .current_dir(home.path())
        .env("ANTHROPIC_API_KEY", "test")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env(TOKEN_VAR, TOKEN)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let requests = requests.lock().unwrap();
    let messages = &requests.last().unwrap().json()["messages"];
    let tool_result = messages.as_array().unwrap().last().unwrap().to_string();

    assert!(tool_result.contains(NO_TOKEN), "{tool_result} {output:?}");
}
