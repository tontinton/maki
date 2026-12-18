//! `maki -p`: one prompt, one answer, in every output format.

use serde_json::json;
use test_case::test_case;

use crate::harness::{BASH_TOOL, MODEL, Peer, Sandbox, Schemas, WRITE_TOOL};
use crate::scripted_provider::{ScriptedProvider, Turn};

const PROMPT: &str = "Create hello.txt, then run echo hi";
const FILE_NAME: &str = "hello.txt";
const FILE_CONTENT: &str = "hello\n";
const COMMAND: &str = "echo hi";
const ANSWER: &str = "Created hello.txt. Running echo was denied.";
const PROVIDER_FAILURE: &str = "golden: the provider refused the request";
const PRINT_FLAG: &str = "-p";
const MODEL_FLAG: &str = "-m";

/// A write inside the project, allowed by default, then a command, which an
/// unattended run denies, then the answer.
fn tool_run(sandbox: &Sandbox) -> Vec<Turn> {
    vec![
        Turn::tool(
            "toolu_write",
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
