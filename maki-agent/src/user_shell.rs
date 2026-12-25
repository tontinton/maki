//! A command the user runs from the prompt with `!`. It runs where the
//! session runs, so a frontend only shows what it reports.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use maki_config::ShellPreference;
use maki_providers::{shell_command, strip_provider_keys};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::mpsc::{Sender, UnboundedSender, channel};
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep, sleep_until};

use crate::{AgentConfig, CancelToken, ChildGuard};

const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const SHELL_TIMEOUT: Duration = Duration::from_secs(300);
/// Lines read ahead of the one that joins the output. A command that prints
/// without end waits for it, or it would fill the memory.
const LINES_AHEAD: usize = 16;
const CANCELLED: &str = "cancelled";
const TRUNCATED: &str = "[truncated]";

pub enum ShellEvent {
    Start {
        id: String,
        command: String,
    },
    Output {
        id: String,
        content: String,
    },
    Done {
        id: String,
        command: String,
        output: String,
        is_error: bool,
        visible: bool,
    },
}

/// How a command line went.
pub struct Finished {
    /// All that [`run`] reported.
    pub output: String,
    /// It printed more than the limits of a tool's output allow.
    pub is_cut: bool,
    pub end: ShellEnd,
}

pub enum ShellEnd {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
    /// It never started, or nobody can tell how it went.
    Failed(String),
}

impl ShellEnd {
    pub fn is_error(&self) -> bool {
        !matches!(self, Self::Exited(status) if status.success())
    }

    /// What the output does not say.
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Exited(status) if status.success() => None,
            Self::Exited(status) => {
                Some(format!("exited with code {}", status.code().unwrap_or(-1)))
            }
            Self::TimedOut => Some(format!("timed out after {}s", SHELL_TIMEOUT.as_secs())),
            Self::Cancelled => Some(CANCELLED.into()),
            Self::Failed(why) => Some(why.clone()),
        }
    }
}

/// How the model reads what the user ran.
pub fn told_as(command: &str, output: &str, is_error: bool) -> String {
    let label = if is_error { "Error" } else { "Output" };
    format!("I ran: $ {command}\n\n{label}:\n{output}")
}

/// `visible` rides along to `Done`, which says whether the model reads the
/// result with the next prompt. It runs in the folder of the process.
pub fn spawn(
    command: String,
    id: String,
    visible: bool,
    tx: UnboundedSender<ShellEvent>,
    cancel: CancelToken,
    config: AgentConfig,
) {
    tokio::spawn(async move {
        let _ = tx.send(ShellEvent::Start {
            id: id.clone(),
            command: command.clone(),
        });

        let report = |output: &str| {
            let _ = tx.send(ShellEvent::Output {
                id: id.clone(),
                content: output.to_owned(),
            });
        };
        let finished = run(&command, None, &cancel, &config, report).await;

        let is_error = finished.end.is_error();
        let _ = tx.send(ShellEvent::Done {
            output: finished.shown(),
            id,
            command,
            is_error,
            visible,
        });
    });
}

impl Finished {
    /// The one text a tab shows: what it printed, unless only its end says why
    /// it failed.
    fn shown(self) -> String {
        let has_run = matches!(self.end, ShellEnd::Exited(_));
        match self.end.message() {
            Some(message) if !has_run || self.output.is_empty() => message,
            _ if self.is_cut => format!("{}\n{TRUNCATED}", self.output),
            _ => self.output,
        }
    }
}

/// Runs `command` in `cwd`, `None` for the folder of the process. `report` gets
/// all it printed so far, now and then and once more at its end. A cancel, or
/// dropping this, kills its process group.
pub async fn run(
    command: &str,
    cwd: Option<&Path>,
    cancel: &CancelToken,
    config: &AgentConfig,
    mut report: impl FnMut(&str),
) -> Finished {
    let mut printed = Printed::new(config);
    let mut guard = None;
    let end = tokio::select! {
        biased;
        () = cancel.cancelled() => ShellEnd::Cancelled,
        () = sleep(SHELL_TIMEOUT) => ShellEnd::TimedOut,
        end = follow(command, cwd, &config.shell, &mut guard, &mut printed, &mut report) => {
            end.map_or_else(ShellEnd::Failed, ShellEnd::Exited)
        }
    };
    if let Some(guard) = &mut guard
        && !matches!(end, ShellEnd::Exited(_))
    {
        guard.kill_and_reap().await;
    }
    report(&printed.text);
    Finished {
        output: printed.text,
        is_cut: printed.is_cut,
        end,
    }
}

/// `guard` outlives this, so whoever stops waiting can still kill the command.
async fn follow(
    command: &str,
    cwd: Option<&Path>,
    shell: &ShellPreference,
    guard: &mut Option<ChildGuard>,
    printed: &mut Printed,
    report: &mut impl FnMut(&str),
) -> Result<ExitStatus, String> {
    let (command, cwd, shell) = (command.to_owned(), cwd.map(Path::to_owned), shell.clone());
    // The system changes the folder before this returns, and its disk may never
    // answer.
    let started = spawn_blocking(move || start(&command, cwd, &shell)).await;
    let Started {
        guard: child,
        stdout,
        stderr,
    } = started
        .map_err(|e| e.to_string())
        .and_then(|started| started.map_err(|e| e.to_string()))
        .map_err(|e| format!("failed to spawn: {e}"))?;
    let child = guard.insert(child);

    let (line_tx, mut lines) = channel(LINES_AHEAD);
    if let Some(stdout) = stdout {
        spawn_line_reader(stdout, printed.max_bytes, line_tx.clone());
    }
    if let Some(stderr) = stderr {
        spawn_line_reader(stderr, printed.max_bytes, line_tx.clone());
    }
    drop(line_tx);

    let mut reported_at = Instant::now();
    let mut is_reported = true;
    loop {
        tokio::select! {
            biased;
            () = sleep_until(reported_at + STREAM_FLUSH_INTERVAL), if !is_reported => {
                report(&printed.text);
                reported_at = Instant::now();
                is_reported = true;
            }
            line = lines.recv() => match line {
                Some(line) => is_reported &= !printed.push(&line),
                None => break,
            },
        }
    }
    // It may run on with its output closed.
    if !is_reported {
        report(&printed.text);
    }
    let status = child.status().await;
    status.map_err(|e| format!("wait error: {e}"))
}

struct Started {
    guard: ChildGuard,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

/// Nobody may be left to take what this returns, so the guard is in it.
fn start(command: &str, cwd: Option<PathBuf>, shell: &ShellPreference) -> io::Result<Started> {
    let mut std_cmd = shell_command(command, shell);
    strip_provider_keys(&mut std_cmd).env("GIT_TERMINAL_PROMPT", "0");
    if let Some(cwd) = cwd {
        std_cmd.current_dir(cwd);
    }

    // Off the terminal, so the command can never read the keys the UI is
    // waiting for.
    #[cfg(unix)]
    unsafe {
        std_cmd.pre_exec(|| {
            let _ = rustix::process::setsid();
            Ok(())
        });
    }

    let mut cmd = Command::from(std_cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    Ok(Started {
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
        guard: ChildGuard::new(child),
    })
}

/// What a command printed, within the limits of a tool's output.
struct Printed {
    text: String,
    lines: usize,
    is_cut: bool,
    max_bytes: usize,
    max_lines: usize,
}

impl Printed {
    fn new(config: &AgentConfig) -> Self {
        Self {
            text: String::new(),
            lines: 0,
            is_cut: false,
            max_bytes: config.max_output_bytes,
            max_lines: config.max_output_lines,
        }
    }

    /// Whether any of `line` still fit.
    fn push(&mut self, line: &str) -> bool {
        if self.is_cut || self.lines == self.max_lines {
            self.is_cut = true;
            return false;
        }
        let before = self.text.len();
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(line);
        self.lines += 1;
        if self.text.len() > self.max_bytes {
            self.is_cut = true;
            self.text
                .truncate(self.text.floor_char_boundary(self.max_bytes));
        }
        self.text.len() > before
    }
}

fn spawn_line_reader<R: AsyncRead + Unpin + Send + 'static>(
    output: R,
    max_bytes: usize,
    tx: Sender<String>,
) {
    tokio::spawn(async move {
        let mut output = BufReader::new(output);
        let read = async {
            while let Ok(Some(line)) = next_line(&mut output, max_bytes).await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        };
        // A process that left the group outlives a kill, and may print on without
        // a line break.
        tokio::select! {
            () = read => {}
            () = tx.closed() => {}
        }
    });
}

/// The next line, or only its start when it has more than `max_bytes`: one byte
/// more than that, which tells that some is missing.
async fn next_line(
    output: &mut (impl AsyncBufRead + Unpin),
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let max_bytes = max_bytes.saturating_add(1);
    let mut line = Vec::new();
    let mut has_any = false;
    let mut is_whole = true;
    loop {
        let read = output.fill_buf().await?;
        if read.is_empty() {
            break;
        }
        has_any = true;
        let end = read.iter().position(|&byte| byte == b'\n');
        let part = &read[..end.unwrap_or(read.len())];
        let room = max_bytes - line.len();
        is_whole &= part.len() <= room;
        line.extend_from_slice(&part[..part.len().min(room)]);
        let used = end.map_or(read.len(), |end| end + 1);
        output.consume(used);
        if end.is_some() {
            break;
        }
    }
    if is_whole && line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(has_any.then(|| String::from_utf8_lossy(&line).into_owned()))
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::File;
    use std::sync::Arc;

    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::Notify;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::time::{advance, pause, resume, timeout};

    use super::*;

    const ID: &str = "shell-1";
    const LIMIT: usize = 100;
    const LINE_LIMIT: usize = 3;
    /// A pipe that ends once nothing of the command is alive to hold it.
    const HELD: &str = "held";
    /// Only what never ends takes this long.
    const HANGS: Duration = Duration::from_secs(20);

    fn limits() -> AgentConfig {
        AgentConfig {
            max_output_bytes: LIMIT,
            max_output_lines: LINE_LIMIT,
            ..AgentConfig::default()
        }
    }

    async fn finished(command: &str) -> Finished {
        let mut last = String::new();
        let report = |output: &str| {
            assert!(output.starts_with(&last), "{output:?} after {last:?}");
            output.clone_into(&mut last);
        };
        let finished = run(command, None, &CancelToken::none(), &limits(), report).await;
        assert_eq!(finished.output, last);
        finished
    }

    /// What it printed, unless only its end says why it failed.
    #[test_case("echo out", "out", false ; "output")]
    #[test_case("true", "", false ; "nothing")]
    #[test_case("echo out; echo err >&2; exit 3", "out\nerr", true ; "output_of_a_failure")]
    #[test_case("exit 3", "exited with code 3", true ; "failure_without_output")]
    #[test_case("printf 'a\nb\nc\nd\n'", "a\nb\nc\n[truncated]", false ; "too_many_lines")]
    #[test_case("printf 'a\nb\nc\n'", "a\nb\nc", false ; "as_many_lines_as_fit")]
    #[tokio::test]
    async fn a_tab_shows_one_text(command: &str, expected: &str, fails: bool) {
        let (tx, mut events) = unbounded_channel();
        let cancel = CancelToken::none();
        spawn(command.into(), ID.into(), true, tx, cancel, limits());
        while let Some(event) = events.recv().await {
            if let ShellEvent::Done {
                output, is_error, ..
            } = event
            {
                // The two streams are read side by side.
                let mut lines: Vec<&str> = output.lines().collect();
                let mut expected: Vec<&str> = expected.lines().collect();
                if fails {
                    lines.sort_unstable();
                    expected.sort_unstable();
                }
                assert_eq!((lines, is_error), (expected, fails));
                return;
            }
        }
        panic!("the command ended without a word");
    }

    /// One line longer than the memory would take the whole process down.
    #[test_case("head -c 1000 /dev/zero | tr '\\0' x", 100 ; "one_long_line")]
    #[test_case("head -c 1000 /dev/zero | tr '\\0' x; echo y", 100 ; "a_long_line_and_another")]
    #[test_case("printf x; yes 'ä' | head -c 999 | tr -d '\\n'", 99 ; "between_two_characters")]
    #[test_case("printf 'x%.0s' {1..99}; echo; echo yy", 100 ; "on_a_line_break")]
    #[test_case("printf 'x%.0s' {1..100}; printf '\\rmore'", 100 ; "on_a_carriage_return")]
    #[tokio::test]
    async fn output_is_cut_at_its_limit(command: &str, length: usize) {
        let finished = finished(command).await;
        assert!(finished.is_cut);
        assert_eq!(finished.output.len(), length);
    }

    #[test_case("printf 'x%.0s' {1..100}" ; "that_just_fits")]
    #[test_case("printf 'x%.0s' {1..100}; echo" ; "that_just_fits_with_its_line_break")]
    #[tokio::test]
    async fn output_at_the_limit_is_whole(command: &str) {
        let finished = finished(command).await;
        assert!(!finished.is_cut);
        assert_eq!(finished.output.len(), LIMIT);
    }

    #[tokio::test]
    async fn output_that_is_no_text_goes_on() {
        let finished = finished("printf '\\377\\n'; echo next").await;
        assert_eq!(finished.output, "\u{fffd}\nnext");
    }

    /// It prints faster than anybody reads, so the limit must not wait for a
    /// pause.
    #[tokio::test]
    async fn a_command_that_never_stops_printing_is_cancelled() {
        let (trigger, cancel) = CancelToken::new();
        let mut trigger = Some(trigger);
        let report = |output: &str| {
            if !output.is_empty() {
                trigger.take();
            }
        };
        let finished = run("yes", None, &cancel, &limits(), report).await;
        assert!(matches!(finished.end, ShellEnd::Cancelled));
    }

    /// The paused clock moves on as soon as only the command is waited for.
    #[tokio::test(start_paused = true)]
    async fn the_time_limit_stays() {
        let finished = finished("sleep 1000").await;
        assert!(matches!(finished.end, ShellEnd::TimedOut));
        assert_eq!(finished.shown(), "timed out after 300s");
    }

    enum Stop {
        Cancel,
        TimeLimit,
        /// The runtime ends, as a process quits.
        Drop,
    }

    /// The last one is in a group of its own, so only the end of its pipe stops
    /// it, and it prints no line break the reader could wait for.
    #[test_case(Stop::Cancel, "(trap '' TERM; exec 3> held; sleep 1000) & echo up; wait" ; "that_ignores_sigterm")]
    #[test_case(Stop::TimeLimit, "(exec 3> held; sleep 1000) & echo up" ; "whose_shell_is_gone")]
    #[test_case(Stop::Drop, "echo up; exec > /dev/null 2>&1; exec 3> held; sleep 1000" ; "that_closed_its_output")]
    #[test_case(Stop::Cancel, "set -m; cat /dev/zero 3> held & echo up; wait" ; "that_left_the_group_and_prints")]
    #[tokio::test]
    async fn nothing_outlives_a_command(stop: Stop, command: &str) {
        let dir = TempDir::new().unwrap();
        let (trigger, cancel) = CancelToken::new();
        let up = Arc::new(Notify::new());
        let running = tokio::spawn({
            let command = format!("mkfifo {HELD}; {command}");
            let (cwd, up) = (dir.path().to_owned(), Arc::clone(&up));
            async move {
                let report = |output: &str| {
                    if !output.is_empty() {
                        up.notify_one();
                    }
                };
                run(&command, Some(&cwd), &cancel, &limits(), report).await
            }
        });
        up.notified().await;
        let held = dir.path().join(HELD);
        let held = spawn_blocking(move || File::open(held).unwrap());
        let held = held.await.unwrap();

        match stop {
            Stop::Cancel => trigger.cancel(),
            Stop::TimeLimit => {
                pause();
                advance(SHELL_TIMEOUT).await;
                resume();
            }
            Stop::Drop => running.abort(),
        }
        let gone = spawn_blocking(move || io::read_to_string(held));
        timeout(HANGS, gone).await.unwrap().unwrap().unwrap();
        assert_eq!(running.await.is_ok(), !matches!(stop, Stop::Drop));
    }

    #[tokio::test]
    async fn a_folder_that_is_gone_says_so() {
        let gone = Some(Path::new("/no/such/folder"));
        let cancel = CancelToken::none();
        let finished = run("true", gone, &cancel, &limits(), |_| {}).await;
        assert!(matches!(finished.end, ShellEnd::Failed(_)));
    }
}
