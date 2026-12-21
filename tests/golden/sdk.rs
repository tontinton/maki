//! SDK mode (`-p --input-format stream-json`), the Claude Agent SDK wire: a
//! `can_use_tool` round trip, then bypass and a model switch for the next turn,
//! and an interrupt mid-stream that the next turn carries on from.

use std::process::Command;

use serde_json::{Value, json};

use crate::harness::{BASH_TOOL, MODEL, Peer, Sandbox, Schemas};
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
const STREAM_EVENT: &str = "stream_event";
const TEXT_DELTA: &str = "text_delta";
const PARTIAL_MESSAGES_FLAG: &str = "--include-partial-messages";
const CONTROL_REQUEST: &str = "control_request";
const CONTROL_RESPONSE: &str = "control_response";
const CAN_USE_TOOL: &str = "can_use_tool";
const SUCCESS: &str = "success";
const ALLOW: &str = "allow";
const RESULT: &str = "result";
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

pub fn user(text: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": text}})
}

fn answers(request_id: &str) -> impl Fn(&Value) -> bool {
    move |message| {
        message["type"] == CONTROL_RESPONSE && message["response"]["request_id"] == request_id
    }
}

pub fn is_result(message: &Value) -> bool {
    message["type"] == RESULT
}

fn is_text_delta(message: &Value) -> bool {
    message["type"] == STREAM_EVENT && message["event"]["delta"]["type"] == TEXT_DELTA
}

fn spawn(sandbox: &Sandbox, provider: &ScriptedProvider, extra_args: &[&str]) -> Peer {
    let mut command = sandbox.command(provider);
    command.args(SDK_ARGS).args(extra_args);
    initialized(command)
}

/// `command` runs SDK mode, which is spawned and initialized.
pub fn initialized(command: Command) -> Peer {
    let mut sdk = Peer::spawn(command);
    sdk.send(control_request(
        INITIALIZE_ID,
        json!({"subtype": "initialize"}),
    ));
    sdk.expect("the initialize response", answers(INITIALIZE_ID));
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
