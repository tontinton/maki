//! The subcommands that print, once nobody can read what they say.

#[cfg(target_os = "linux")]
use std::fs::OpenOptions;

use test_case::test_case;

#[cfg(target_os = "linux")]
use crate::harness::UNWRITTEN;
use crate::harness::{Sandbox, unread};
use crate::scripted_provider::ScriptedProvider;

const LIST_ARGS: [&str; 2] = ["session", "list"];
const TOOL_NAMES_ARGS: [&str; 3] = ["prompt", "--tools", "--names"];
#[cfg(target_os = "linux")]
const FULL_DISK: &str = "/dev/full";
#[cfg(target_os = "linux")]
const FAILED: i32 = 1;

/// As behind `| head -1`, which had enough. A panic would exit with 101.
#[test_case(&LIST_ARGS, false ; "session_list")]
#[test_case(&LIST_ARGS, true ; "session_list_with_stderr")]
#[test_case(&TOOL_NAMES_ARGS, false ; "tool_names")]
fn a_reader_that_goes_away_is_no_error(args: &[&str], with_stderr: bool) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let mut command = sandbox.command(&provider);
    command.args(args);

    let run = unread(command, with_stderr);

    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert!(run.stderr.is_empty(), "{run:?}");
}

/// `maki session list > file` must not pass for a whole list.
#[cfg(target_os = "linux")]
#[test]
fn output_that_is_lost_fails_the_command() {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let mut command = sandbox.command(&provider);
    let full = OpenOptions::new().write(true).open(FULL_DISK).unwrap();

    let run = command.args(LIST_ARGS).stdout(full).output().unwrap();

    assert_eq!(run.status.code(), Some(FAILED), "{run:?}");
    let said = String::from_utf8_lossy(&run.stderr);
    assert!(said.contains(UNWRITTEN), "{said}");
}
