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
    AskKinds, ClientKind, Command, DoneReason, Encoder, Image, Mode, PromptInput, SessionEvent,
    SessionId, SessionTotals, SessionView, StartConfig,
};
use maki_storage::{eprintln, output, print, println};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, stdin};

use crate::bootstrap::Bootstrap;
use crate::claude_stream::{
    ClaudeStream, Frontend, HeadlessSession, INIT_SUBTYPE, Output, RESULT_ERROR_DURING_EXECUTION,
    RESULT_SUCCESS, RunResult, WireUsage, current_model, maki_tool_name, system,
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
    /// `None` once stdout failed, since nobody gets the rest of the stream.
    fn emit(&mut self, line: Value) -> Option<()> {
        match self {
            Self::StreamJson => {
                println!("{line}");
                (!output::is_lost()).then_some(())
            }
            Self::Json(lines) => {
                lines.push(line);
                Some(())
            }
        }
    }
}

/// `false` when the result is an error, which the process exits with, as
/// Claude Code does. A run whose stream nobody can read any more is stopped
/// and saved, and is an error too. One that is over by then keeps its result.
pub async fn run(boot: &Bootstrap) -> Result<bool> {
    let cli = &boot.launch.cli;
    let Some(prompt) = read_prompt(cli.initial_prompt.clone(), &boot.stop()).await? else {
        return Ok(true);
    };
    let images = load_images(&cli.images)?;
    let frontend = Frontend {
        name: CLIENT,
        kind: ClientKind::Print,
        asks: AskKinds::default(),
        // It sends its one prompt in build mode, whatever mode the session was in.
        config: StartConfig {
            mode: Some(Mode::Build),
            ..StartConfig::default()
        },
        // Nothing can attach to this process to answer one later.
        unattended_asks: Some(UnattendedAsks::DenyAfter(Duration::ZERO)),
    };
    let mut session = HeadlessSession::start(boot, frontend).await?;
    let input = PromptInput {
        text: prompt,
        images,
    };
    let answered = answer(boot, &mut session, input).await;
    if answered.is_none() {
        session.end().await;
    }
    output::written().with_context(|| session.unwritten())?;
    answered.ok_or_else(|| eyre!(session.unwritten()))
}

/// `None` if the stream lost its reader before the run was over.
async fn answer(
    boot: &Bootstrap,
    session: &mut HeadlessSession,
    input: PromptInput,
) -> Option<bool> {
    let cli = &boot.launch.cli;
    let id = session.id().clone();
    let mut verbose = match cli.output_format {
        OutputFormat::StreamJson => Some(Verbose::StreamJson),
        _ if cli.verbose => Some(Verbose::Json(Vec::new())),
        _ => None,
    };
    match (&mut verbose, &cli.output_format) {
        (Some(verbose), _) => verbose.emit(init(session.view(), &boot.launch.cwd, &id))?,
        // Text mode never says which session it wrote, and a later `-r`
        // needs it. On stderr so a pipe reading the answer is unaffected.
        (None, OutputFormat::Text) => {
            eprintln!("{SESSION_LINE_PREFIX}{id}");
        }
        (None, _) => {}
    }

    let start = Instant::now();
    let mut stream = ClaudeStream::new(false, maki_tool_name);
    stream.prompted(session.send(Command::Prompt { input }).await);
    // A session that cannot take it has already said why on its stream.
    let _ = session.send(Command::EndInput).await;

    let mut summary = Summary::default();
    let mut spent = SessionTotals::default();
    while let Some(event) = session.next().await {
        stream.on_event(session.view(), &event);
        for output in stream.drain() {
            match output {
                Output::Result(run) => summary.fold(run),
                output => {
                    if let Some(verbose) = &mut verbose
                        && let Some(line) = line(output, &id)
                    {
                        verbose.emit(line)?;
                    }
                }
            }
        }
        // Covers what no turn reported, like background work stopped at the end.
        if let SessionEvent::SessionEnded { totals, .. } = &event.event {
            spent = session.spent(totals);
        }
    }
    if let Some(message) = session.cut_off() {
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
    Some(!is_error)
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
    use test_case::test_case;

    use super::*;

    const FIRST_ANSWER: &str = "started the build";
    const WOKEN_ANSWER: &str = "the build passed";
    const ERROR_MESSAGE: &str = "provider error";
    const RUN_TURNS: u32 = 2;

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
}
