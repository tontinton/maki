//! A command the user runs from the prompt with `!`. It runs where the
//! session runs, so a frontend only shows what it reports.

use std::future::Future;
use std::process::Stdio;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use maki_config::ShellPreference;
use maki_providers::{shell_command, strip_provider_keys};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::time::timeout_at;

use crate::{AgentConfig, CancelToken, ChildGuard};

const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const SHELL_TIMEOUT: Duration = Duration::from_secs(300);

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

/// `visible` rides along to `Done`, which says whether the model reads the
/// result with the next prompt.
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

        let result = run_command(
            &command,
            &id,
            &tx,
            &cancel,
            config.max_output_lines,
            config.max_output_bytes,
            &config.shell,
        )
        .await;

        let (output, is_error) = match result {
            Ok(out) => (out, false),
            Err(err) => (err, true),
        };

        let _ = tx.send(ShellEvent::Done {
            id,
            command,
            output,
            is_error,
            visible,
        });
    });
}

async fn run_command(
    command: &str,
    id: &str,
    tx: &UnboundedSender<ShellEvent>,
    cancel: &CancelToken,
    max_output_lines: usize,
    max_output_bytes: usize,
    shell: &ShellPreference,
) -> Result<String, String> {
    let mut std_cmd = shell_command(command, shell);
    strip_provider_keys(&mut std_cmd).env("GIT_TERMINAL_PROMPT", "0");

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

    let mut child = cmd.spawn().map_err(|e| format!("failed to spawn: {e}"))?;

    let (line_tx, mut line_rx) = unbounded_channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        spawn_line_reader(BufReader::new(stdout), line_tx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_line_reader(BufReader::new(stderr), line_tx.clone());
    }
    let mut guard = ChildGuard::new(child);
    drop(line_tx);

    let mut output = String::new();
    let mut line_count: usize = 0;
    let mut truncated = false;
    let mut last_flush = Instant::now();
    let deadline = Instant::now() + SHELL_TIMEOUT;

    loop {
        let line = bounded_by(deadline, cancel, async { Ok(line_rx.recv().await) }).await;
        match line {
            Ok(Some(line)) => {
                if !truncated {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(&line);
                    line_count += 1;
                    if output.len() > max_output_bytes || line_count >= max_output_lines {
                        truncated = true;
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                guard.kill_and_reap().await;
                return Err(e);
            }
        }

        if last_flush.elapsed() >= STREAM_FLUSH_INTERVAL && !output.is_empty() {
            flush_output(tx, id, &output);
            last_flush = Instant::now();
        }
    }

    let status = bounded_by(deadline, cancel, async {
        guard.status().await.map_err(|e| format!("wait error: {e}"))
    })
    .await;
    match status {
        Ok(status) => {
            flush_output(tx, id, &output);
            if truncated {
                output.push_str("\n[truncated]");
            }
            if !status.success() {
                if output.is_empty() {
                    return Err(format!("exited with code {}", status.code().unwrap_or(-1)));
                }
                return Err(output);
            }
            Ok(output)
        }
        Err(e) => {
            guard.kill_and_reap().await;
            Err(e)
        }
    }
}

async fn bounded_by<T>(
    deadline: Instant,
    cancel: &CancelToken,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        result = timeout_at(deadline.into(), work) => result.unwrap_or_else(|_| {
            Err(format!("timed out after {}s", SHELL_TIMEOUT.as_secs()))
        }),
        () = cancel.cancelled() => Err("cancelled".to_string()),
    }
}

fn flush_output(tx: &UnboundedSender<ShellEvent>, id: &str, output: &str) {
    let _ = tx.send(ShellEvent::Output {
        id: id.to_string(),
        content: output.to_string(),
    });
}

fn spawn_line_reader<R: AsyncRead + Unpin + Send + 'static>(
    reader: BufReader<R>,
    tx: UnboundedSender<String>,
) {
    tokio::spawn(async move {
        let mut lines = reader.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
}
