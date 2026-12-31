//! A subcommand that loads the plugins, once nobody can read what it says. The others are in
//! `tests/unread_output.rs`.

use crate::harness::{Sandbox, unread};
use crate::scripted_provider::ScriptedProvider;

const TOOL_NAMES_ARGS: [&str; 3] = ["prompt", "--tools", "--names"];

/// As behind `| head -1`, which had enough. A panic would exit with 101.
#[test]
fn tool_names_nobody_reads_are_no_error() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let mut command = sandbox.command(&provider);
    command.args(TOOL_NAMES_ARGS);

    let run = unread(command, false);

    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert!(run.stderr.is_empty(), "{run:?}");
}
