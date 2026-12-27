//! On which model a session goes on that ran on another one, by who opens it again.

use std::fs;
use std::process::Command;

use serde_json::{Value, json};
use test_case::test_case;

use crate::acp;
use crate::harness::{MODEL, Peer, Sandbox};
#[cfg(target_os = "linux")]
use crate::remote::{HOST, REMOTE_FLAG, Remote};
use crate::scripted_provider::{ScriptedProvider, Turn};

const PRINT: &str = "-p";
const CONTINUE: &str = "-c";
const MODEL_FLAG: &str = "-m";
const LOAD: u64 = 7;
const AGAIN: u64 = 8;
const PROMPT: &str = "Say hi";
const ANSWER: &str = "Hi.";
const INIT_FILE: &str = ".config/maki/init.lua";
/// The default of the machine, by now or from the start.
const DEFAULT: &str = "anthropic/claude-haiku-4-5";
const NAMED: &str = "anthropic/claude-opus-4-5";

/// Its config refuses the models that `excluded` lists.
fn configure(sandbox: &Sandbox, excluded: &str) {
    let init = sandbox.home().join(INIT_FILE);
    fs::create_dir_all(init.parent().unwrap()).unwrap();
    let provider = format!("default_model = \"{DEFAULT}\", excluded_models = {{ {excluded} }}");
    let setup = format!("maki.setup({{ provider = {{ {provider} }} }})");
    fs::write(init, setup).unwrap();
}

fn machine() -> (Sandbox, ScriptedProvider) {
    let sandbox = Sandbox::new();
    configure(&sandbox, "");
    let provider = ScriptedProvider::start(vec![Turn::Text(ANSWER), Turn::Text(ANSWER)]);
    (sandbox, provider)
}

/// The models of two runs of one session. The first names [`MODEL`], the second has `flags`.
fn ran_on(
    provider: &ScriptedProvider,
    flags: &[&str],
    command: impl Fn() -> Command,
) -> [String; 2] {
    let first = [MODEL_FLAG, MODEL].to_vec();
    let second = [&[CONTINUE], flags].concat();
    for flags in [first, second] {
        let mut command = command();
        command.arg(PRINT).args(flags).arg(PROMPT);
        let run = Peer::spawn(command).finish();
        assert_eq!(run.exit_code(), Some(0), "{}", run.stderr());
    }
    models(provider)
}

fn models(provider: &ScriptedProvider) -> [String; 2] {
    let requests: [Value; 2] = provider.requests().try_into().unwrap();
    assert!(requests[1]["messages"].to_string().contains(ANSWER));
    requests.map(|request| format!("anthropic/{}", request["model"].as_str().unwrap()))
}

/// The editor was started for another one, which its new sessions get.
#[test]
fn a_thread_an_editor_loads_keeps_its_model() {
    let (sandbox, provider) = machine();
    let mut first = sandbox.command(&provider);
    first.args([PRINT, MODEL_FLAG, NAMED, "--output-format", "json", PROMPT]);
    let first = Peer::spawn(first).finish();
    let session = &first.received().next().unwrap()["session_id"];

    let mut editor = acp::spawn(&sandbox, &provider);
    let load = json!({"sessionId": session, "cwd": sandbox.cwd(), "mcpServers": []});
    editor.send(acp::request(LOAD, "session/load", load));
    let loaded = editor.expect("the loaded session", acp::answers(LOAD));
    let options = loaded["result"]["configOptions"].as_array().unwrap();
    let model = options
        .iter()
        .find(|option| option["id"] == "model")
        .unwrap();
    assert_eq!(model["currentValue"], NAMED);
    editor.send(acp::prompt(AGAIN, session, PROMPT));
    editor.expect("the end of the run", acp::answers(AGAIN));
    editor.finish();

    assert_eq!(models(&provider), [NAMED, NAMED]);
}

/// As it always was: a script gets the model it runs with today.
#[test_case(&[], DEFAULT ; "the_default")]
#[test_case(&[MODEL_FLAG, NAMED], NAMED ; "the_one_it_names")]
fn a_run_here_resumes_on_the_model_of_today(flags: &[&str], expected: &str) {
    let (sandbox, provider) = machine();
    let models = ran_on(&provider, flags, || sandbox.command(&provider));
    assert_eq!(models, [MODEL, expected]);
}

#[cfg(target_os = "linux")]
#[test_case(&[], MODEL ; "it_had")]
#[test_case(&[MODEL_FLAG, NAMED], NAMED ; "the_run_names")]
fn a_run_on_a_host_resumes_on_the_model(flags: &[&str], expected: &str) {
    let (sandbox, provider) = machine();
    let remote = Remote::new(&sandbox, &provider);
    let models = ran_on(&provider, flags, || {
        let mut command = remote.command(&sandbox, &provider);
        command.args([REMOTE_FLAG, HOST]);
        command
    });
    assert_eq!(models, [MODEL, expected]);
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_on_a_host_says_that_its_model_is_gone() {
    let (sandbox, provider) = machine();
    let remote = Remote::new(&sandbox, &provider);
    let run = |args: &[&str]| {
        let mut command = remote.command(&sandbox, &provider);
        command.args(args);
        let run = Peer::spawn(command).finish();
        assert_eq!(run.exit_code(), Some(0), "{}", run.stderr());
        run
    };
    run(&[REMOTE_FLAG, HOST, PRINT, MODEL_FLAG, MODEL, PROMPT]);
    run(&["serve", "stop"]);
    configure(&sandbox, &format!("\"{MODEL}\""));

    let resumed = run(&[REMOTE_FLAG, HOST, PRINT, CONTINUE, PROMPT]);
    let told = resumed.stderr();
    assert!(told.contains(MODEL) && told.contains(DEFAULT), "{told}");
    assert_eq!(models(&provider), [MODEL, DEFAULT]);
}
