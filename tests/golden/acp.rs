//! `maki acp`, ACP v1 as ndjson JSON-RPC over stdio: initialize, session/new,
//! a permission request carrying a diff that the client answers, and a cancel
//! that lands mid-stream. Then a fresh process loads that session, replays it
//! and takes one more prompt.

use std::fs;

use serde_json::{Value, json};

use crate::harness::{MODEL, Peer, Sandbox, Schemas, WRITE_TOOL};
use crate::scripted_provider::{ScriptedProvider, Turn};

const JSONRPC: &str = "2.0";
const PROTOCOL_VERSION: u64 = 1;
pub const ACP_ARGS: [&str; 3] = ["acp", "-m", MODEL];
const INITIALIZE_ID: u64 = 0;
const NEW_SESSION_ID: u64 = 1;
const WRITE_PROMPT_ID: u64 = 2;
const STALL_PROMPT_ID: u64 = 3;
const LOAD_SESSION_ID: u64 = 1;
const RESUMED_PROMPT_ID: u64 = 2;
const RESUMED_PROMPT: &str = "Go on";
const RESUMED_ANSWER: &str = "Picked up where I stopped.";
const NOTES_FILE: &str = "notes.txt";
const OLD_NOTES: &str = "old line\n";
const NEW_NOTES: &str = "new line\n";
const WRITE_PROMPT: &str = "Rewrite notes.txt in my home";
const WRITE_ANSWER: &str = "Rewrote the notes.";
const STALL_PROMPT: &str = "Think it over slowly";
const STALLED_TEXT: &str = "Thinking it over";
const ALLOW_ONCE: &str = "allow_once";
const REQUEST_PERMISSION: &str = "session/request_permission";
const UPDATE_KIND: &str = "/params/update/sessionUpdate";
const MESSAGE_CHUNK: &str = "agent_message_chunk";
const CONFIG_OPTION_UPDATE: &str = "config_option_update";
const RESPONSE_CONFIG_OPTIONS: &str = "/result/configOptions";
const UPDATE_CONFIG_OPTIONS: &str = "/params/update/configOptions";
const OPTION_ID_FIELD: &str = "id";
const MODEL_OPTION_ID: &str = "model";
const OPTIONS_FIELD: &str = "options";
const MODEL_SPECS_PLACEHOLDER: &str = "[MODEL_SPECS]";
const NOTES_FAILED: &str = "cannot access notes.txt";

pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": JSONRPC, "id": id, "method": method, "params": params})
}

pub fn prompt(id: u64, session_id: &Value, text: &str) -> Value {
    request(
        id,
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
    )
}

/// A client that can neither read nor write files nor run a terminal, so
/// every tool runs inside maki.
pub fn spawn(sandbox: &Sandbox, provider: &ScriptedProvider) -> Peer {
    let mut command = sandbox.command(provider);
    command.args(ACP_ARGS);
    let mut acp = Peer::spawn_filtered(command, without_model_discovery);
    acp.send(request(
        INITIALIZE_ID,
        "initialize",
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
            },
        }),
    ));
    acp.expect("the initialize response", answers(INITIALIZE_ID));
    acp
}

/// A response to our request, not a request of the agent's own that happens
/// to carry the same id.
pub fn answers(id: u64) -> impl Fn(&Value) -> bool {
    move |message| message["id"] == id && message.get("method").is_none()
}

/// The model list grows as each provider listing returns in the background,
/// so which models the model option offers, and when an update announces
/// more, depends on timing. Its current value and every other option stay.
fn without_model_discovery(message: &mut Value) -> bool {
    let is_update = message.pointer(UPDATE_KIND) == Some(&json!(CONFIG_OPTION_UPDATE));
    let pointer = if is_update {
        UPDATE_CONFIG_OPTIONS
    } else {
        RESPONSE_CONFIG_OPTIONS
    };
    let Some(options) = message.pointer_mut(pointer).and_then(Value::as_array_mut) else {
        return true;
    };
    if is_update && !options.is_empty() && options.iter().all(is_model_option) {
        return false;
    }
    for option in options.iter_mut().filter(|option| is_model_option(option)) {
        option[OPTIONS_FIELD] = json!(MODEL_SPECS_PLACEHOLDER);
    }
    true
}

fn is_model_option(option: &Value) -> bool {
    option[OPTION_ID_FIELD] == MODEL_OPTION_ID
}

#[test]
fn acp_v1_transcript() {
    let sandbox = Sandbox::new();
    let notes = sandbox.home().join(NOTES_FILE);
    fs::write(&notes, OLD_NOTES).expect(NOTES_FAILED);
    let provider = ScriptedProvider::start(vec![
        Turn::tool(
            "toolu_write",
            WRITE_TOOL,
            json!({"path": notes, "content": NEW_NOTES}),
        ),
        Turn::Text(WRITE_ANSWER),
        Turn::Stall(STALLED_TEXT),
    ]);
    let mut acp = spawn(&sandbox, &provider);

    acp.send(request(
        NEW_SESSION_ID,
        "session/new",
        json!({"cwd": sandbox.cwd(), "mcpServers": []}),
    ));
    let opened = acp.expect("the session/new response", answers(NEW_SESSION_ID));
    let session_id = opened["result"]["sessionId"].clone();

    // `notes.txt` sits outside the project, so the write asks first.
    acp.send(prompt(WRITE_PROMPT_ID, &session_id, WRITE_PROMPT));
    let ask = acp.expect(REQUEST_PERMISSION, |message| {
        message["method"] == REQUEST_PERMISSION
    });
    acp.send(json!({
        "jsonrpc": JSONRPC,
        "id": ask["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": ALLOW_ONCE}},
    }));
    acp.expect("the write prompt's response", answers(WRITE_PROMPT_ID));

    acp.send(prompt(STALL_PROMPT_ID, &session_id, STALL_PROMPT));
    acp.expect("the text streamed before the cancel", |message| {
        message.pointer(UPDATE_KIND) == Some(&json!(MESSAGE_CHUNK))
    });
    acp.send(json!({
        "jsonrpc": JSONRPC,
        "method": "session/cancel",
        "params": {"sessionId": session_id},
    }));
    acp.expect("the cancelled prompt's response", answers(STALL_PROMPT_ID));

    let run = acp.finish();
    assert_eq!(fs::read_to_string(&notes).expect(NOTES_FAILED), NEW_NOTES);
    insta::assert_snapshot!(
        "acp_v1_transcript",
        sandbox.golden(&provider, run, Schemas::Digest)
    );

    // The replay goes out before the load's response, and the next prompt
    // sends the restored history to the model.
    let provider = ScriptedProvider::start(vec![Turn::Text(RESUMED_ANSWER)]);
    let mut acp = spawn(&sandbox, &provider);
    acp.send(request(
        LOAD_SESSION_ID,
        "session/load",
        json!({"sessionId": session_id, "cwd": sandbox.cwd(), "mcpServers": []}),
    ));
    acp.expect("the session/load response", answers(LOAD_SESSION_ID));
    acp.send(prompt(RESUMED_PROMPT_ID, &session_id, RESUMED_PROMPT));
    acp.expect("the resumed prompt's response", answers(RESUMED_PROMPT_ID));

    let run = acp.finish();
    insta::assert_snapshot!(
        "acp_v1_load",
        sandbox.golden(&provider, run, Schemas::Digest)
    );
}
