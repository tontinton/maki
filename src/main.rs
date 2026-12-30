#![cfg_attr(test, allow(clippy::disallowed_methods))]
// They panic once nobody reads. Use those of `maki_storage`.
#![warn(clippy::print_stdout, clippy::print_stderr)]

mod bootstrap;
mod claude_stream;
mod cli;
mod cmd;
mod interrupt;
mod print;
mod project_trust;
mod provider_scripts;
mod remote;
mod resume;
mod sdk_mode;
mod setup;
mod update;

use std::env;
use std::fmt::Display;
use std::io::{self, Write as _};
use std::time::Duration;

use clap::Parser;
use color_eyre::eyre::Context;
use maki_storage::output::{self, UNWRITTEN};
use maki_storage::usage;
use tokio::time::timeout;
use tracing::warn;

use cli::Cli;
use maki_acp::router::plain_text;

/// Every tool maki starts would inherit this secret, and could use it to leave
/// the terminal a command to run after a restart (OSC 7577).
const RESUME_TOKEN_VAR: &str = "OSC7577_TOKEN";
/// How long the last usage rounds may take to reach disk before maki stops
/// waiting.
const USAGE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a final telemetry export may take before maki stops waiting.
const TELEMETRY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// A command that returned an error, or a `--print` run that ended in one.
const FAILURE_EXIT_CODE: i32 = 1;
const RED: &str = "\x1b[31m";
const BOLD_RED: &str = "\x1b[1;31m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";
/// What Rust's own panic path exits with.
const PANIC_EXIT_CODE: i32 = 101;

/// A blocking task still parked on stdin would hold up the runtime's drop,
/// so every way out of `main` exits the process instead: the normal path
/// below, and a panic through this guard.
struct ExitOnPanic;

impl Drop for ExitOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            exit_at_once(PANIC_EXIT_CODE);
        }
    }
}

fn main() {
    if let Ok(token) = env::var(RESUME_TOKEN_VAR) {
        maki_ui::set_resume_token(token);
    }
    // SAFETY: the first threads come with the runtime in `run`.
    unsafe { env::remove_var(RESUME_TOKEN_VAR) };
    run();
}

#[tokio::main]
async fn run() {
    color_eyre::install().ok();
    let _exit = ExitOnPanic;
    let result = cmd::dispatch(Cli::parse())
        .await
        .and_then(|()| output::written().context(UNWRITTEN));
    let code = match result {
        Ok(()) => 0,
        Err(e) => {
            print_error(&e);
            FAILURE_EXIT_CODE
        }
    };
    exit(code).await
}

/// Pending usage rounds and detached export tasks die with the process, and
/// exiting skips every destructor, so they are drained first.
async fn exit(code: i32) -> ! {
    if timeout(USAGE_FLUSH_TIMEOUT, usage::flush()).await.is_err() {
        warn!("usage rounds did not reach disk within {USAGE_FLUSH_TIMEOUT:?}");
    }
    maki_otel::shutdown(TELEMETRY_SHUTDOWN_TIMEOUT);
    exit_at_once(code)
}

fn exit_at_once(code: i32) -> ! {
    #[cfg(unix)]
    cmd::stop_login();
    std::process::exit(code)
}

fn print_error(e: &color_eyre::Report) {
    let _ = io::stderr().write_all(error_text(e).as_bytes());
}

/// As plain text, since another host may word some of it, and its escapes would drive
/// this terminal.
fn error_text(e: &color_eyre::Report) -> String {
    let plain = |said: &dyn Display| plain_text(&said.to_string());
    let mut text = format!("\n{BOLD_RED}✖ {}{RESET}\n", plain(e));
    let causes: Vec<_> = e.chain().skip(1).collect();
    let last = causes.len().saturating_sub(1);
    for (i, cause) in causes.iter().enumerate() {
        let branch = if i == last { "└─" } else { "├─" };
        text += &format!("{DIM}{branch}{RESET} {RED}{}{RESET}\n", plain(cause));
    }
    text + "\n"
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre::eyre;

    use super::*;

    const HOSTILE: &str = "no \x1b]0;x\x07\x1b[2J\u{9b}2Jsession";

    #[test]
    fn an_error_of_another_host_does_not_drive_the_terminal() {
        let said = error_text(&eyre!(HOSTILE).wrap_err(HOSTILE));
        let own = [BOLD_RED, RED, DIM, RESET];
        let rest = own
            .iter()
            .fold(said.clone(), |text, own| text.replace(own, ""));
        assert_eq!(rest.matches("session").count(), 2, "{said:?}");
        assert!(
            rest.chars().all(|c| c == '\n' || !c.is_control()),
            "{said:?}"
        );
    }
}
