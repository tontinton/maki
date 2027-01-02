#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod cli;
mod cmd;
mod interrupt;
mod print;
mod project_trust;
mod provider_scripts;
mod resume;
mod sdk_mode;
mod setup;
mod subagent_tasks;
mod update;

use std::env;
use std::time::Duration;

use clap::Parser;
use color_eyre::eyre::Context;
use maki_storage::output::{self, UNWRITTEN};
use maki_storage::{eprintln, usage};
use tokio::time::timeout;
use tracing::warn;

use cli::Cli;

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
/// What Rust's own panic path exits with.
const PANIC_EXIT_CODE: i32 = 101;

/// A blocking task still parked on stdin would hold up the runtime's drop,
/// so every way out of `main` exits the process instead: the normal path
/// below, and a panic through this guard.
struct ExitOnPanic;

impl Drop for ExitOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::exit(PANIC_EXIT_CODE);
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
    std::process::exit(code)
}

fn print_error(e: &color_eyre::Report) {
    const RED: &str = "\x1b[31m";
    const BOLD_RED: &str = "\x1b[1;31m";
    const DIM: &str = "\x1b[2m";
    const RESET: &str = "\x1b[0m";

    eprintln!();
    eprintln!("{BOLD_RED}✖ {e}{RESET}");
    let causes: Vec<_> = e.chain().skip(1).collect();
    let last = causes.len().saturating_sub(1);
    for (i, cause) in causes.iter().enumerate() {
        let branch = if i == last { "└─" } else { "├─" };
        eprintln!("{DIM}{branch}{RESET} {RED}{cause}{RESET}");
    }
    eprintln!();
}
