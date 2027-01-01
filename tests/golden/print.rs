//! `maki -p`: one prompt, one answer, in every output format.

use std::fs;
#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
#[cfg(target_os = "linux")]
use std::process::Stdio;

use serde_json::{Value, json};
use test_case::test_case;

use crate::harness::{BASH_TOOL, MODEL, Peer, Sandbox, Schemas, UNWRITTEN, WRITE_TOOL, unread};
use crate::scripted_provider::{INPUT_TOKENS, ScriptedProvider, Turn, gate};

const PROMPT: &str = "Create hello.txt, then run echo hi";
const FILE_NAME: &str = "hello.txt";
const FILE_CONTENT: &str = "hello\n";
const COMMAND: &str = "echo hi";
const ENDLESS_COMMAND: &str = "sleep 600";
const ANSWER: &str = "Created hello.txt. Running echo was denied.";
const PROVIDER_FAILURE: &str = "golden: the provider refused the request";
const PRINT_FLAG: &str = "-p";
const INIT_FILE: &str = ".config/maki/init.lua";
const SESSIONS_DIR: &str = ".local/state/maki/sessions";
const TASK_TOOL: &str = "task";
const TIER_INPUT: &str = "model_tier";
/// The call of the subagent, its answer and the run's own.
const DELEGATED_ROUNDS: usize = 3;
const MODEL_FLAG: &str = "-m";
/// Its provider lists models over the wire, where the script answers a 404.
const UNLISTED_MODEL: &str = "ollama/some-model";
const LISTING_FAILED: &str = "warning: ollama:";
const FORMAT_FLAG: &str = "--output-format";
const STREAM_JSON: &str = "stream-json";
const WRITE_CALL: &str = "toolu_write";
const FAILED_RUN: i32 = 1;
#[cfg(target_os = "linux")]
const FULL_DISK: &str = "/dev/full";

/// A write inside the project, allowed by default, then a command, which an
/// unattended run denies, then the answer.
fn tool_run(sandbox: &Sandbox) -> Vec<Turn> {
    vec![
        Turn::tool(
            WRITE_CALL,
            WRITE_TOOL,
            json!({"path": sandbox.cwd().join(FILE_NAME), "content": FILE_CONTENT}),
        ),
        Turn::tool("toolu_bash", BASH_TOOL, json!({"command": COMMAND})),
        Turn::Text(ANSWER),
    ]
}

fn provider_failure(_: &Sandbox) -> Vec<Turn> {
    vec![Turn::Fail(PROVIDER_FAILURE)]
}

fn background_call() -> Turn {
    let input = json!({"command": ENDLESS_COMMAND, "background": true});
    Turn::tool("toolu_background", BASH_TOOL, input)
}

/// Waits for a result that never comes.
fn endless_work(_: &Sandbox) -> Vec<Turn> {
    vec![background_call(), Turn::Text(ANSWER)]
}

/// Waits for none, as the turn failed.
fn failure_over_work(_: &Sandbox) -> Vec<Turn> {
    vec![background_call(), Turn::Fail(PROVIDER_FAILURE)]
}

#[test_case("background_lapsed", &["--yolo", "--background-timeout", "1"], endless_work, Schemas::Digest ; "background_lapsed")]
#[test_case("background_failed", &["--yolo", "--background-timeout", "60"], failure_over_work, Schemas::Digest ; "background_failed")]
#[test_case("text", &["--output-format", "text"], tool_run, Schemas::Full ; "text")]
#[test_case("json", &["--output-format", "json"], tool_run, Schemas::Digest ; "json")]
#[test_case("json_verbose", &["--output-format", "json", "--verbose"], tool_run, Schemas::Digest ; "json_verbose")]
#[test_case("stream_json", &["--output-format", "stream-json"], tool_run, Schemas::Digest ; "stream_json")]
#[test_case("json_provider_error", &["--output-format", "json"], provider_failure, Schemas::Digest ; "json_provider_error")]
fn print_mode(
    name: &str,
    output_args: &[&str],
    script: fn(&Sandbox) -> Vec<Turn>,
    schemas: Schemas,
) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(script(&sandbox));
    let mut command = sandbox.command(&provider);
    command
        .args([PRINT_FLAG, MODEL_FLAG, MODEL])
        .args(output_args)
        .arg(PROMPT);

    let run = Peer::spawn(command).finish();

    insta::assert_snapshot!(
        format!("print_{name}"),
        sandbox.golden(&provider, run, schemas)
    );
}

/// `maki -p --output-format stream-json ... | head -1`. The gate holds the
/// model back until `head` is gone.
#[test]
fn a_reader_that_goes_away_leaves_the_session_whole() {
    let sandbox = Sandbox::new();
    let mut turns = tool_run(&sandbox).into_iter();
    let (gate, keeper) = gate();
    let first = Turn::Gated {
        gate,
        then: Box::new(turns.next().unwrap()),
    };
    let provider = ScriptedProvider::start([first].into_iter().chain(turns).collect());
    let mut command = sandbox.command(&provider);
    command
        .args([PRINT_FLAG, MODEL_FLAG, MODEL, PROMPT])
        .args([FORMAT_FLAG, STREAM_JSON]);
    let mut print = Peer::spawn_until(command, |_| true);
    print.expect("the init line", |_| true);

    keeper.open();
    let run = print.ended();

    assert_eq!(run.exit_code(), Some(FAILED_RUN), "{}", run.stderr());
    assert!(run.stderr().contains(UNWRITTEN), "{}", run.stderr());
    sandbox.assert_saved(&[PROMPT, WRITE_CALL]);
}

/// These print once the run is over, so it is whole and a reader that goes away
/// is no failure. With `2>&1` the first word on stderr already finds nobody.
#[test_case("text", false ; "text")]
#[test_case("text", true ; "text_with_stderr")]
#[test_case("json", false ; "json")]
fn an_answer_nobody_reads_is_no_error_and_is_saved(format: &str, with_stderr: bool) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(ANSWER)]);
    let mut command = sandbox.command(&provider);
    command
        .args([PRINT_FLAG, MODEL_FLAG, MODEL, PROMPT])
        .args([FORMAT_FLAG, format]);

    let run = unread(command, with_stderr);

    assert_eq!(run.status.code(), Some(0), "{run:?}");
    sandbox.assert_saved(&[PROMPT, ANSWER]);
}

/// `maki -p ... > file` must not pass for an answer. The error names the
/// session, which has it.
#[cfg(target_os = "linux")]
#[test_case("text" ; "text")]
#[test_case("json" ; "json")]
fn an_answer_that_is_lost_fails_the_run_and_is_saved(format: &str) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(vec![Turn::Text(ANSWER)]);
    let mut command = sandbox.command(&provider);
    let full = OpenOptions::new().write(true).open(FULL_DISK).unwrap();
    command
        .args([PRINT_FLAG, MODEL_FLAG, MODEL, PROMPT])
        .args([FORMAT_FLAG, format])
        .stdin(Stdio::null())
        .stdout(full);

    let run = command.output().unwrap();

    assert_eq!(run.status.code(), Some(FAILED_RUN), "{run:?}");
    let said = String::from_utf8_lossy(&run.stderr);
    let (id, _) = sandbox.session().unwrap();
    assert!(
        said.contains(&format!("{UNWRITTEN} (session {id})")),
        "{said}"
    );
    sandbox.assert_saved(&[PROMPT, ANSWER]);
}

/// Stdout has the answer alone, so what kept the run from the list of its
/// models is told beside it.
#[test]
fn a_model_list_that_cannot_be_read_is_told_once_on_stderr() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let mut command = sandbox.command(&provider);
    command.args([PRINT_FLAG, MODEL_FLAG, UNLISTED_MODEL, PROMPT]);

    let run = Peer::spawn(command).finish();

    let told = run.stderr().matches(LISTING_FAILED).count();
    assert_eq!(told, 1, "{}", run.stderr());
}

/// What `init.lua` says of a model reaches the run and its subagent, and
/// `maki usage` counts each round of both once.
#[test]
fn a_configured_run_and_its_subagent_are_in_the_usage_report() {
    let sandbox = Sandbox::new();
    let init = sandbox.home().join(INIT_FILE);
    fs::create_dir_all(init.parent().unwrap()).unwrap();
    let setup = format!(
        "maki.setup({{ provider = {{ models = {{ [\"{MODEL}\"] = {{ thinking = \"high\" }} }} }}, \
         plugins = {{ task = {{ allow_model_tier = false }} }} }})"
    );
    fs::write(init, setup).unwrap();
    let task = json!({"description": FILE_NAME, "prompt": PROMPT});
    let provider = ScriptedProvider::start(vec![
        Turn::tool("toolu_task", TASK_TOOL, task),
        Turn::Text(ANSWER),
        Turn::Text(ANSWER),
    ]);
    let mut command = sandbox.command(&provider);
    command.args([PRINT_FLAG, MODEL_FLAG, MODEL, PROMPT]);

    let run = Peer::spawn(command).finish();

    assert_eq!(run.exit_code(), Some(0), "{}", run.stderr());
    let requests = provider.requests();
    assert_eq!(requests.len(), DELEGATED_ROUNDS);
    let thinks = |request: &Value| request["thinking"]["type"] == "enabled";
    assert!(requests.iter().all(thinks), "{:#}", requests[0]["thinking"]);
    let tools = requests[0]["tools"].as_array().unwrap();
    let task = tools.iter().find(|tool| tool["name"] == TASK_TOOL).unwrap();
    let inputs = task["input_schema"]["properties"].as_object().unwrap();
    assert!(!inputs.contains_key(TIER_INPUT));

    let input = || {
        let mut command = sandbox.command(&provider);
        command.args(["usage", "--json"]);
        let report = Peer::spawn(command).finish();
        let report = report.received().next().unwrap();
        report["subtotals"][0]["input"].as_u64()
    };
    let billed = DELEGATED_ROUNDS as u64 * INPUT_TOKENS;
    assert_eq!(input(), Some(billed));
    // A session that is gone leaves only its ledger.
    let sessions = sandbox.home().join(SESSIONS_DIR);
    for entry in fs::read_dir(sessions).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            fs::remove_file(path).unwrap();
        }
    }
    assert_eq!(input(), Some(billed));
}
