//! `maki acp`, whichever way the process is told to go: the session is on disk
//! once it is gone.

use rustix::process::Signal;
use serde_json::json;
use test_case::test_case;

use crate::acp::{ACP_ARGS, answers, prompt, request};
use crate::harness::{Peer, Sandbox};
use crate::scripted_provider::{ScriptedProvider, Turn};

const NO_PLUGINS: &str = "--no-plugins";
const INITIALIZE_ID: u64 = 0;
const NEW_ID: u64 = 1;
const PROMPT_ID: u64 = 2;
const PROMPT: &str = "Think it over slowly";
const STALLED_TEXT: &str = "Thinking it over";
const UPDATE_TEXT: &str = "/params/update/content/text";
const TERMINATED: i32 = 128 + 15;
const NOT_SAVED: &str = "the process left without its session on disk";

#[test_case(None, 0 ; "end_of_input")]
#[test_case(Some(Signal::TERM), TERMINATED ; "sigterm")]
fn an_editor_leaves_its_session_on_disk(signal: Option<Signal>, exit_code: i32) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Stall(STALLED_TEXT)]);
    let mut command = sandbox.command(&provider);
    // The end of the plugins would leave the session time it must not need.
    command.arg(NO_PLUGINS).args(ACP_ARGS);
    let mut agent = Peer::spawn(command);
    let initialize = json!({"protocolVersion": 1, "clientCapabilities": {}});
    agent.send(request(INITIALIZE_ID, "initialize", initialize));
    let new = json!({"cwd": sandbox.cwd(), "mcpServers": []});
    agent.send(request(NEW_ID, "session/new", new));
    let opened = agent.expect("the session/new response", answers(NEW_ID));
    agent.send(prompt(PROMPT_ID, &opened["result"]["sessionId"], PROMPT));
    agent.expect("the reply's first piece", |message| {
        message.pointer(UPDATE_TEXT) == Some(&json!(STALLED_TEXT))
    });

    let run = match signal {
        Some(signal) => agent.signalled(signal),
        None => agent.finish(),
    };

    assert_eq!(run.exit_code(), Some(exit_code), "{}", run.stderr());
    let (_, records) = sandbox.session().expect(NOT_SAVED);
    let records = records.to_string();
    for said in [PROMPT, STALLED_TEXT] {
        assert!(records.contains(said), "{NOT_SAVED}: {records}");
    }
}
