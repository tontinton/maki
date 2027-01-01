//! SDK mode (`-p --input-format stream-json`), the Claude Agent SDK wire: a
//! `can_use_tool` round trip, then bypass and a model switch for the next turn,
//! and an interrupt mid-stream that the next turn carries on from.

use std::fs;

use serde_json::{Value, json};

use crate::harness::{BASH_TOOL, MODEL, Peer, Sandbox, Schemas, UNWRITTEN};
use crate::scripted_provider::{ScriptedProvider, Turn};

const ASKED_COMMAND: &str = "echo asked";
const BYPASSED_COMMAND: &str = "echo bypassed";
const ASKED_ANSWER: &str = "Ran it after asking.";
const BYPASSED_ANSWER: &str = "Ran it without asking.";
const ASKED_PROMPT: &str = "Run echo asked";
const BYPASSED_PROMPT: &str = "Run echo bypassed";
const SWITCHED_MODEL: &str = "claude-haiku-4-5";
const BYPASS_MODE: &str = "bypassPermissions";
const INITIALIZE_ID: &str = "req_initialize";
const BYPASS_ID: &str = "req_bypass";
const SET_MODEL_ID: &str = "req_set_model";
const INTERRUPT_ID: &str = "req_interrupt";
const STALL_PROMPT: &str = "Think it over slowly";
const STALLED_TEXT: &str = "Thinking it over";
const RESUMED_PROMPT: &str = "Go on";
const RESUMED_ANSWER: &str = "Picked up where I stopped.";
const BACKGROUND_PROMPT: &str = "Build it in the background";
const GO_FILE: &str = "go";
const WAITING_COMMAND: &str = "until [ -e go ]; do sleep 0.05; done; echo built";
const STARTED_ANSWER: &str = "The build runs.";
const FINISHED_ANSWER: &str = "The build is done.";
const BACKGROUND_TIMEOUT_FLAG: &str = "--background-timeout";
const STREAM_EVENT: &str = "stream_event";
const TEXT_DELTA: &str = "text_delta";
const PARTIAL_MESSAGES_FLAG: &str = "--include-partial-messages";
const CONTROL_REQUEST: &str = "control_request";
const CONTROL_RESPONSE: &str = "control_response";
const CAN_USE_TOOL: &str = "can_use_tool";
const SUCCESS: &str = "success";
const ALLOW: &str = "allow";
const RESULT: &str = "result";
const FAILED_RUN: i32 = 1;
const NOT_UTF8: &[u8] = b"\xff\n";
pub const SDK_ARGS: [&str; 8] = [
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "-m",
    MODEL,
];

fn control_request(request_id: &str, request: Value) -> Value {
    json!({"type": CONTROL_REQUEST, "request_id": request_id, "request": request})
}

fn user(text: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": text}})
}

fn answers(request_id: &str) -> impl Fn(&Value) -> bool {
    move |message| {
        message["type"] == CONTROL_RESPONSE && message["response"]["request_id"] == request_id
    }
}

fn is_result(message: &Value) -> bool {
    message["type"] == RESULT
}

fn is_text_delta(message: &Value) -> bool {
    message["type"] == STREAM_EVENT && message["event"]["delta"]["type"] == TEXT_DELTA
}

fn spawn(sandbox: &Sandbox, provider: &ScriptedProvider, extra_args: &[&str]) -> Peer {
    let mut command = sandbox.command(provider);
    command.args(SDK_ARGS).args(extra_args);
    let mut sdk = Peer::spawn(command);
    sdk.send(control_request(
        INITIALIZE_ID,
        json!({"subtype": "initialize"}),
    ));
    sdk.expect("the initialize response", answers(INITIALIZE_ID));
    sdk
}

/// A run in the middle of an answer. Its reader leaves after the line `last`
/// accepts.
fn stalled(sandbox: &Sandbox, last: fn(&str) -> bool) -> Peer {
    let provider = ScriptedProvider::start(vec![Turn::Stall(STALLED_TEXT)]);
    let mut command = sandbox.command(&provider);
    command.args(SDK_ARGS).arg(PARTIAL_MESSAGES_FLAG);
    let mut sdk = Peer::spawn_until(command, last);
    sdk.send(user(STALL_PROMPT));
    sdk.expect("the text streamed so far", is_text_delta);
    sdk
}

#[test]
fn sdk_stream_json() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![
        Turn::tool("toolu_asked", BASH_TOOL, json!({"command": ASKED_COMMAND})),
        Turn::Text(ASKED_ANSWER),
        Turn::tool(
            "toolu_bypassed",
            BASH_TOOL,
            json!({"command": BYPASSED_COMMAND}),
        ),
        Turn::Text(BYPASSED_ANSWER),
    ]);
    let mut sdk = spawn(&sandbox, &provider, &[]);

    sdk.send(user(ASKED_PROMPT));
    let ask = sdk.expect(CAN_USE_TOOL, |message| {
        message["type"] == CONTROL_REQUEST && message["request"]["subtype"] == CAN_USE_TOOL
    });
    sdk.send(json!({
        "type": CONTROL_RESPONSE,
        "response": {
            "subtype": SUCCESS,
            "request_id": ask["request_id"],
            "response": {"behavior": ALLOW},
        },
    }));
    sdk.expect("the asked turn's result", is_result);

    sdk.send(control_request(
        BYPASS_ID,
        json!({"subtype": "set_permission_mode", "mode": BYPASS_MODE}),
    ));
    sdk.expect("the bypass response", answers(BYPASS_ID));
    sdk.send(control_request(
        SET_MODEL_ID,
        json!({"subtype": "set_model", "model": SWITCHED_MODEL}),
    ));
    sdk.expect("the set_model response", answers(SET_MODEL_ID));

    sdk.send(user(BYPASSED_PROMPT));
    sdk.expect("the bypassed turn's result", is_result);

    let run = sdk.finish();
    insta::assert_snapshot!(
        "sdk_stream_json",
        sandbox.golden(&provider, run, Schemas::Digest)
    );
}

/// Partial messages are on, so the interrupt can wait for streamed text and
/// is sure to land mid-stream.
#[test]
fn sdk_interrupt() {
    let sandbox = Sandbox::new();
    let provider =
        ScriptedProvider::start(vec![Turn::Stall(STALLED_TEXT), Turn::Text(RESUMED_ANSWER)]);
    let mut sdk = spawn(&sandbox, &provider, &[PARTIAL_MESSAGES_FLAG]);

    sdk.send(user(STALL_PROMPT));
    sdk.expect("the text streamed before the interrupt", is_text_delta);
    sdk.send(control_request(
        INTERRUPT_ID,
        json!({"subtype": "interrupt"}),
    ));
    sdk.expect_unordered(
        "the interrupt response and the interrupted turn's result",
        &[&answers(INTERRUPT_ID), &is_result],
    );

    sdk.send(user(RESUMED_PROMPT));
    sdk.expect("the resumed turn's result", is_result);

    let run = sdk.finish();
    insta::assert_snapshot!(
        "sdk_interrupt",
        sandbox.golden(&provider, run, Schemas::Digest)
    );
}

/// The input is over by the time the result comes, and the session stays up for it.
#[test]
fn sdk_background_result() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![
        Turn::tool(
            "toolu_background",
            BASH_TOOL,
            json!({"command": WAITING_COMMAND, "background": true}),
        ),
        Turn::Text(STARTED_ANSWER),
        Turn::Text(FINISHED_ANSWER),
    ]);
    let mut sdk = spawn(
        &sandbox,
        &provider,
        &["--yolo", BACKGROUND_TIMEOUT_FLAG, "60"],
    );

    sdk.send(user(BACKGROUND_PROMPT));
    sdk.expect("the result of the turn that started it", is_result);
    fs::write(sandbox.cwd().join(GO_FILE), "").unwrap();

    let run = sdk.finish();
    insta::assert_snapshot!(
        "sdk_background_result",
        sandbox.golden(&provider, run, Schemas::Digest)
    );
}

/// The model says nothing more, so only the answer to a request finds out that
/// nobody reads.
#[test]
fn a_reader_that_goes_away_leaves_the_session_whole() {
    let sandbox = Sandbox::new();
    let mut sdk = stalled(&sandbox, |line| line.contains(TEXT_DELTA));

    sdk.send(control_request(
        INITIALIZE_ID,
        json!({"subtype": "initialize"}),
    ));
    let run = sdk.ended();

    assert_eq!(run.exit_code(), Some(FAILED_RUN), "{}", run.stderr());
    assert!(run.stderr().contains(UNWRITTEN), "{}", run.stderr());
    sandbox.assert_saved(&[STALL_PROMPT, STALLED_TEXT]);
}

#[test]
fn a_line_that_is_not_utf8_leaves_the_session_whole() {
    let sandbox = Sandbox::new();
    let mut sdk = stalled(&sandbox, |_| false);

    sdk.send_raw(NOT_UTF8);
    let run = sdk.ended();

    assert_eq!(run.exit_code(), Some(FAILED_RUN), "{}", run.stderr());
    sandbox.assert_saved(&[STALL_PROMPT, STALLED_TEXT]);
}
