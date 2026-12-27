//! Non-interactive (headless) mode: `maki "prompt" --print`.
//!
//! Wire format intentionally matches Claude Code so existing scripts work
//! unchanged. Keep the result's fields a strict subset of theirs. `StreamJson`
//! is JSONL with the same shape, `Text` prints the raw response only.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};
use maki_agent::CancelToken;
use maki_config::UnattendedAsks;
use maki_protocol::{
    Ask, AskAnswer, AskId, Attendance, ClientKind, Command, DoneReason, Encoder, Image, Mode,
    PermissionAnswer, PromptInput, SessionEvent, SessionId, SessionTotals, SessionView,
    StartConfig,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, stdin};
use tracing::warn;

use crate::claude_stream::{
    ClaudeStream, Frontend, Headless, HeadlessSession, Host, INIT_SUBTYPE, Output,
    RESULT_ERROR_DURING_EXECUTION, RESULT_SUCCESS, RunResult, WireUsage, current_model,
    maki_tool_name, system,
};

const CLIENT: &str = "maki-print";
const SESSION_LINE_PREFIX: &str = "session: ";

// Fails fast: silently dropping an image the caller explicitly attached
// would be worse than erroring.
fn load_images(paths: &[PathBuf]) -> Result<Vec<Image>> {
    paths
        .iter()
        .map(|path| {
            let media_type = maki_ui::image::media_type_for(path)
                .ok_or_else(|| eyre!("unsupported image type: {}", path.display()))?;
            maki_ui::image::load_file_image(path, media_type)
                .map(|source| Image::from(&source))
                .map_err(|e| eyre!("failed to load image: {e}"))
        })
        .collect()
}

#[derive(Clone, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

/// What the result reports besides the spend. A turn woken by a background
/// result belongs to the same invocation, so turns add up over every run,
/// and the answer is the last one a run gave. A woken run that says nothing
/// keeps the answer before it. An error ends the invocation.
#[derive(Default)]
struct Summary {
    result: String,
    /// The last failing run's, else the first run's. `None` when nothing
    /// ran, like after a stop before the session read the prompt.
    subtype: Option<&'static str>,
    num_turns: u32,
    stop_reason: Option<DoneReason>,
    failed: bool,
}

impl Summary {
    fn fold(&mut self, run: RunResult) {
        if self.failed {
            return;
        }
        self.num_turns += run.num_turns;
        if run.is_error() || self.subtype.is_none() {
            self.subtype = Some(run.subtype);
        }
        match run.stop_reason {
            Some(reason) => {
                self.stop_reason = Some(reason);
                if !run.result.is_empty() {
                    self.result = run.result;
                }
            }
            None => {
                self.failed = true;
                self.result = run.result;
            }
        }
    }
}

enum Verbose {
    StreamJson,
    Json(Vec<Value>),
}

impl Verbose {
    fn emit(&mut self, line: Value) {
        match self {
            Self::StreamJson => println!("{line}"),
            Self::Json(lines) => lines.push(line),
        }
    }
}

/// `false` when the result is an error, which the process exits with, as
/// Claude Code does.
pub async fn run(run: &Headless<'_>) -> Result<bool> {
    let cli = run.cli;
    let Some(prompt) = read_prompt(cli.initial_prompt.clone(), &run.stop).await? else {
        return Ok(true);
    };
    let images = load_images(&cli.images)?;
    // A remote host follows its own `unattended_asks`, which may wait for a
    // client that never comes, so this one takes each ask and denies it.
    let denies_asks = matches!(run.host, Host::Remote(_)) && !cli.yolo;
    let frontend = Frontend {
        name: CLIENT,
        kind: ClientKind::Print,
        attendance: match denies_asks {
            true => Attendance::Interactive,
            false => Attendance::Unattended,
        },
        // It sends its one prompt in build mode, whatever mode the session was in.
        config: StartConfig {
            mode: Some(Mode::Build),
            ..StartConfig::default()
        },
        // Nothing can attach to this process to answer one later.
        unattended_asks: Some(UnattendedAsks::DenyAfter(Duration::ZERO)),
    };
    let mut session = HeadlessSession::start(run, frontend).await?;
    let id = session.id().clone();
    let mut verbose = match cli.output_format {
        OutputFormat::StreamJson => Some(Verbose::StreamJson),
        _ if cli.verbose => Some(Verbose::Json(Vec::new())),
        _ => None,
    };
    match (&mut verbose, &cli.output_format) {
        (Some(verbose), _) => verbose.emit(init(session.view(), run.cwd, &id)),
        // Text mode never says which session it wrote, and a later `-r`
        // needs it. On stderr so a pipe reading the answer is unaffected.
        (None, OutputFormat::Text) => eprintln!("{SESSION_LINE_PREFIX}{id}"),
        (None, _) => {}
    }

    let start = Instant::now();
    let mut stream = ClaudeStream::new(false, maki_tool_name);
    let input = PromptInput {
        text: prompt,
        images,
    };
    let mut prompted = stream.prompted(session.send(Command::Prompt { input }).await);
    // A session that cannot take it has already said why on its stream.
    let _ = session.send(Command::EndInput).await;

    let mut summary = Summary::default();
    let mut spent = SessionTotals::default();
    loop {
        // Ends now rather than wait forever, and takes the prompt back, which
        // would otherwise run unwatched once someone trusts the folder.
        if let Some(message) = session.untrusted() {
            session.abandon(prompted.take().into_iter().collect()).await;
            summary.fold(RunResult::unrun(Vec::new(), message, None));
            break;
        }
        let Some(event) = session.next().await else {
            break;
        };
        if denies_asks
            && let SessionEvent::Ask {
                id,
                ask: Ask::Permission(_),
            } = &event.event
        {
            deny(&mut session, id.clone()).await;
        }
        stream.on_event(session.view(), &event);
        for output in stream.drain() {
            match output {
                Output::Result(run) => summary.fold(run),
                output => {
                    if let Some(verbose) = &mut verbose
                        && let Some(line) = line(output, &id)
                    {
                        verbose.emit(line);
                    }
                }
            }
        }
        // Covers what no turn reported, like background work stopped at the end.
        if let SessionEvent::SessionEnded { totals, .. } = &event.event {
            spent = session.spent(totals);
        }
    }
    if let Some(message) = session.cut_off(cli) {
        summary.fold(RunResult::unrun(Vec::new(), message, None));
    }

    let subtype = summary.subtype.unwrap_or(RESULT_ERROR_DURING_EXECUTION);
    let is_error = subtype != RESULT_SUCCESS;
    match cli.output_format {
        OutputFormat::Text => print!("{}", summary.result),
        OutputFormat::Json | OutputFormat::StreamJson => {
            let result = json!({
                "type": "result",
                "subtype": subtype,
                "is_error": is_error,
                "duration_ms": start.elapsed().as_millis(),
                "num_turns": summary.num_turns,
                "result": summary.result,
                "stop_reason": summary.stop_reason,
                "session_id": id,
                // Zero on an unpriced model, which is what its turns reported too.
                "total_cost_usd": spent.cost.unwrap_or_default(),
                "usage": WireUsage::from(&spent.usage),
            });
            match verbose {
                Some(Verbose::Json(mut lines)) => {
                    lines.push(result);
                    println!("{}", Value::Array(lines));
                }
                _ => println!("{result}"),
            }
        }
    }
    Ok(!is_error)
}

async fn deny(session: &mut HeadlessSession, ask: AskId) {
    let answer = AskAnswer::Permission {
        answer: PermissionAnswer::Deny,
    };
    if let Err(error) = session.send(Command::Answer { ask, answer }).await {
        warn!(%error, "the session took no permission answer");
    }
}

/// Raced with the stop, so a signal still ends a stdin read. `None` once
/// stopped.
async fn read_prompt(prompt: Option<String>, stop: &CancelToken) -> Result<Option<String>> {
    if prompt.is_some() {
        return Ok(prompt);
    }
    let read = async {
        let mut buf = String::new();
        stdin().read_to_string(&mut buf).await.map(|_| buf)
    };
    match stop.race(read).await {
        Ok(read) => read.context("read stdin").map(Some),
        Err(_) => Ok(None),
    }
}

fn init(view: &SessionView, cwd: &Path, id: &SessionId) -> Value {
    let tools: Vec<&str> = view.tools.iter().map(|tool| tool.name.as_str()).collect();
    system(
        INIT_SUBTYPE,
        json!({
            "cwd": cwd.to_string_lossy(),
            "session_id": id,
            "tools": tools,
            "model": current_model(view),
        }),
    )
}

/// The session id comes before the subagent's call, as Claude Code has it.
fn line(output: Output, id: &SessionId) -> Option<Value> {
    let (mut line, parent) = match output {
        Output::Assistant {
            content,
            model,
            usage,
            parent,
        } => (
            json!({
                "type": "assistant",
                "message": {
                    "model": model,
                    "role": "assistant",
                    "content": content,
                    "usage": WireUsage::from(&usage),
                },
            }),
            parent,
        ),
        Output::User { content, parent } => (
            json!({"type": "user", "message": {"role": "user", "content": content}}),
            parent,
        ),
        Output::System { subtype, fields } => (system(subtype, fields), None),
        Output::Partial { .. } | Output::Result(_) => return None,
    };
    line["session_id"] = json!(id);
    if let Some(parent) = parent {
        line["parent_tool_use_id"] = parent.into();
    }
    Some(line)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clap::Parser;
    use maki_acp::RemoteHost;
    use maki_acp::testing::{NO_LATENCY, Pipes};
    use maki_protocol::ListFilter;
    use maki_server::HostSettings;
    use maki_server::testing::{Turn, guarded_call, scripted_host};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::timeout;

    use super::*;
    use crate::claude_stream::testing::untrusted_host;
    use crate::cli::Cli;

    const FIRST_ANSWER: &str = "started the build";
    const WOKEN_ANSWER: &str = "the build passed";
    const ERROR_MESSAGE: &str = "provider error";
    const RUN_TURNS: u32 = 2;
    const PROMPT: &str = "fix the build";
    const REPLY: &str = "fixed";
    const GUARDED_CALL: &str = "toolu_guarded";
    const FEED_CAPACITY: usize = 64;
    /// Far longer than the run takes, so only an ask left waiting reaches it.
    const RUN_LIMIT: Duration = Duration::from_secs(60 * 60);
    const NOT_CONNECTED: &str = "the remote host connects";
    const ASK_LEFT_WAITING: &str = "the run waited on its permission ask";
    const RUN_FAILED: &str = "the run ends";
    const TRUST_ASK_WAITED: &str = "the run waited on the trust ask";
    const NOT_REFUSED: &str = "a run on an untrusted folder ended without an error";
    const NOT_LISTED: &str = "the host lists its sessions";
    const LEFT_BEHIND: &str = "the run left a session or a prompt on the host";

    fn run(subtype: &'static str, result: &str, stop_reason: Option<DoneReason>) -> RunResult {
        RunResult {
            subtype,
            result: result.into(),
            num_turns: RUN_TURNS,
            stop_reason,
            totals: SessionTotals::default(),
            items: Vec::new(),
        }
    }

    fn answered(result: &str) -> RunResult {
        run(RESULT_SUCCESS, result, Some(DoneReason::EndTurn))
    }

    /// A woken turn is part of the same invocation: its turns add up, and its
    /// answer, if it gave one, is the one the caller gets.
    #[test_case(WOKEN_ANSWER, WOKEN_ANSWER ; "woken_answer_replaces_the_first")]
    #[test_case("", FIRST_ANSWER ; "silent_woken_run_keeps_the_first")]
    fn every_run_adds_up_and_the_last_text_answers(woken: &str, expected: &str) {
        let mut summary = Summary::default();
        summary.fold(answered(FIRST_ANSWER));
        summary.fold(answered(woken));

        assert_eq!(summary.result, expected);
        assert_eq!(summary.num_turns, RUN_TURNS * 2);
        assert_eq!(summary.subtype, Some(RESULT_SUCCESS));
    }

    #[test]
    fn an_error_ends_the_invocation_with_its_message() {
        let mut summary = Summary::default();
        summary.fold(run(RESULT_ERROR_DURING_EXECUTION, ERROR_MESSAGE, None));
        summary.fold(answered(FIRST_ANSWER));

        assert_eq!(summary.result, ERROR_MESSAGE);
        assert_eq!(summary.subtype, Some(RESULT_ERROR_DURING_EXECUTION));
        assert_eq!(summary.stop_reason, None);
    }

    /// A host waits on an ask no attached client answers by default, so a
    /// `-p --remote` run that left its ask to the host would never end.
    #[tokio::test(start_paused = true)]
    async fn a_remote_run_denies_its_permission_asks_itself() {
        let cwd = TempDir::new().unwrap();
        let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
        let (host, _state) = scripted_host(script, HostSettings::default());
        let pipes = Pipes::new(host, cwd.path(), NO_LATENCY);
        let remote = RemoteHost::connect(pipes, FEED_CAPACITY)
            .await
            .expect(NOT_CONNECTED);
        let cli = Cli::parse_from(["maki", "-p", PROMPT]);
        let headless = Headless {
            cli: &cli,
            cwd: cwd.path(),
            stop: CancelToken::none(),
            host: Host::Remote(Arc::new(remote)),
        };

        timeout(RUN_LIMIT, super::run(&headless))
            .await
            .expect(ASK_LEFT_WAITING)
            .expect(RUN_FAILED);
    }

    /// A `-p` run cannot answer the host's trust ask, so it ends with an
    /// error. It leaves neither its session nor its prompt behind, which
    /// would otherwise run unwatched once someone trusts the folder.
    #[tokio::test(start_paused = true)]
    async fn a_run_on_an_untrusted_folder_ends_and_leaves_nothing_behind() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = untrusted_host(state.path(), cwd.path());
        let cli = Cli::parse_from(["maki", "-p", PROMPT]);
        let headless = Headless {
            cli: &cli,
            cwd: cwd.path(),
            stop: CancelToken::none(),
            host: Host::Remote(Arc::clone(&host)),
        };

        let answered = timeout(RUN_LIMIT, super::run(&headless))
            .await
            .expect(TRUST_ASK_WAITED)
            .expect(RUN_FAILED);

        assert!(!answered, "{NOT_REFUSED}");
        let left = host.list(ListFilter::default()).await.expect(NOT_LISTED);
        assert!(left.is_empty(), "{LEFT_BEHIND}: {left:?}");
    }
}
