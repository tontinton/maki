//! What a command does once nobody reads its output, as behind `| head -1`. A panic would
//! exit with 101.

use std::fs;
#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
use std::io;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use maki_providers::test_support::isolated_home;
use maki_storage::auth::{ProviderCredentials, save_provider_credentials};
#[cfg(target_os = "linux")]
use maki_storage::output::UNWRITTEN;
use maki_storage::{StateDir, paths};
use test_case::test_case;

const LIST_ARGS: [&str; 2] = ["session", "list"];
const FAILED: i32 = 1;
const LEGACY_DIR: &str = ".maki";
const MOVED_FILE: &str = "AGENTS.md";
const MOVED_TEXT: &str = "be brief\n";
const PROVIDERS_FILE: &str = "providers.toml";
const SLUG: &str = "mine";
const PROVIDER: &str = "[mine]\nprotocol = \"openai\"\nbase_url = \"http://127.0.0.1:1/v1\"\n";
#[cfg(target_os = "linux")]
const FULL_DISK: &str = "/dev/full";

fn maki(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_maki"));
    command.args(args).current_dir(home).stdin(Stdio::null());
    command
}

/// Runs with a stdout that nobody reads, and with `2>&1` no stderr either.
fn unread(mut command: Command, with_stderr: bool) -> Output {
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    if with_stderr {
        command.stderr(writer.try_clone().unwrap());
    }
    command.stdout(writer).output().unwrap()
}

#[test_case(false ; "stdout")]
#[test_case(true ; "stdout_and_stderr")]
fn a_reader_that_goes_away_is_no_error(with_stderr: bool) {
    let home = isolated_home();

    let run = unread(maki(home.path(), &LIST_ARGS), with_stderr);

    assert!(run.status.success(), "{run:?}");
    assert!(run.stderr.is_empty(), "{run:?}");
}

#[test]
fn a_migration_moves_every_file_with_nobody_to_tell() {
    let home = isolated_home();
    let legacy = home.path().join(LEGACY_DIR);
    fs::create_dir(&legacy).unwrap();
    fs::write(legacy.join(MOVED_FILE), MOVED_TEXT).unwrap();

    let run = unread(maki(home.path(), &["migrate", "xdg"]), true);

    assert!(run.status.success(), "{run:?}");
    assert!(!legacy.exists());
    let moved = paths::config_dir().unwrap().join(MOVED_FILE);
    assert_eq!(fs::read_to_string(moved).unwrap(), MOVED_TEXT);
}

/// It says that the key is gone before it takes the provider out of the file.
#[test]
fn a_logout_forgets_the_provider_with_nobody_to_tell() {
    let home = isolated_home();
    let providers = paths::config_dir().unwrap().join(PROVIDERS_FILE);
    fs::write(&providers, PROVIDER).unwrap();
    let key = ProviderCredentials {
        api_key: "test".into(),
        host: None,
    };
    save_provider_credentials(&StateDir::resolve().unwrap(), SLUG, &key).unwrap();

    let run = unread(maki(home.path(), &["auth", "logout", SLUG]), false);

    assert!(run.status.success(), "{run:?}");
    let left = fs::read_to_string(&providers).unwrap();
    assert!(!left.contains(SLUG), "{left}");
}

/// The provider never answers, so only the stop can end this run.
#[test]
fn a_print_run_stops_once_nobody_reads_its_stream() {
    let home = isolated_home();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", silent.local_addr().unwrap());
    let mut command = maki(
        home.path(),
        &["-p", "--no-plugins", "--output-format", "stream-json"],
    );
    command
        .args(["-m", "anthropic/claude-haiku-5-5", "hi"])
        .env("ANTHROPIC_API_KEY", "test")
        .env("ANTHROPIC_BASE_URL", base_url);

    let run = unread(command, false);

    assert_eq!(run.status.code(), Some(FAILED), "{run:?}");
}

/// `maki session list > file` must not pass for a whole list.
#[cfg(target_os = "linux")]
#[test]
fn output_that_is_lost_fails_the_command() {
    let home = isolated_home();
    let full = OpenOptions::new().write(true).open(FULL_DISK).unwrap();

    let run = maki(home.path(), &LIST_ARGS).stdout(full).output().unwrap();

    assert_eq!(run.status.code(), Some(FAILED), "{run:?}");
    let said = String::from_utf8_lossy(&run.stderr);
    assert!(said.contains(UNWRITTEN), "{said}");
}
