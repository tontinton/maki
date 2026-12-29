//! `maki acp` with a client on maki's own wire, as `maki --remote` reaches a
//! host: whichever way the process is told to go, the session is on disk
//! once it is gone.

use rustix::process::Signal;
use serde_json::{Value, json};
use test_case::test_case;

use crate::acp::{ACP_ARGS, answers, request};
use crate::harness::{Peer, Sandbox};
use crate::scripted_provider::{ScriptedProvider, Turn};

const NO_PLUGINS: &str = "--no-plugins";
const INITIALIZE_ID: u64 = 0;
const OPEN_ID: u64 = 1;
const SUBSCRIBE_ID: u64 = 2;
const PROMPT_ID: u64 = 3;
const STREAM: u64 = 1;
const PROTOCOL_VERSION: u64 = 2;
const SESSION_API_VERSION: u64 = 1;
const PROMPT: &str = "Think it over slowly";
const STALLED_TEXT: &str = "Thinking it over";
const EVENT: &str = "maki/event";
const EVENT_TYPE: &str = "/params/sequenced/event/type";
const MESSAGE_CHUNK: &str = "message_chunk";
const TERMINATED: i32 = 128 + 15;
const NOT_SAVED: &str = "the process left without its session on disk";

fn call(host: &mut Peer, id: u64, method: &str, params: Value) -> Value {
    host.send(request(id, method, params));
    host.expect(method, answers(id))["result"].take()
}

#[test_case(None, 0 ; "end_of_input")]
#[test_case(Some(Signal::TERM), TERMINATED ; "sigterm")]
fn a_native_client_leaves_its_session_on_disk(signal: Option<Signal>, exit_code: i32) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Stall(STALLED_TEXT)]);
    let mut command = sandbox.command(&provider);
    // The end of the plugins would leave the session time it must not need.
    command.arg(NO_PLUGINS).args(ACP_ARGS);
    let mut host = Peer::spawn(command);
    let initialize = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {"_meta": {"sh.maki/session_api": SESSION_API_VERSION}},
    });
    call(&mut host, INITIALIZE_ID, "initialize", initialize);
    let policy = json!({"background": {"type": "blocking"}, "questions": "excluded", "tools": []});
    let open = json!({"type": "new", "cwd": sandbox.cwd(), "policy": policy, "config": {}});
    let opened = call(&mut host, OPEN_ID, "maki/open", open);
    let subscriber = json!({
        "attendance": "interactive",
        "asks": {},
        "client": {"name": "golden", "version": "0", "kind": "tui"},
    });
    let subscribe = json!({
        "stream": STREAM,
        "request": {"session": opened["id"], "subscriber": subscriber},
    });
    let subscribed = call(&mut host, SUBSCRIBE_ID, "maki/subscribe", subscribe);
    let prompt = json!({
        "subscription": subscribed["id"],
        "key": "k-1",
        "command": {"type": "prompt", "input": {"text": PROMPT}},
    });
    host.send(request(PROMPT_ID, "maki/send", prompt));
    host.expect("the reply's first piece", |message| {
        message["method"] == EVENT && message.pointer(EVENT_TYPE) == Some(&json!(MESSAGE_CHUNK))
    });

    let run = match signal {
        Some(signal) => host.signalled(signal),
        None => host.finish(),
    };

    assert_eq!(run.exit_code(), Some(exit_code), "{}", run.stderr());
    let (_, records) = sandbox.session().expect(NOT_SAVED);
    let records = records.to_string();
    for said in [PROMPT, STALLED_TEXT] {
        assert!(records.contains(said), "{NOT_SAVED}: {records}");
    }
}
