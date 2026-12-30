//! Non-interactive (headless) mode: `maki "prompt" --print`.
//!
//! Wire format intentionally matches Claude Code so existing scripts work
//! unchanged. Keep `PrintResult` fields a strict subset of theirs. `StreamJson`
//! is JSONL with the same shape, `Text` prints the raw response only.
//!
//! We adopt new fields when Claude Code adds them but never invent our own.
//! Check their docs before changing anything here.

use std::io::{self, Read};
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::ValueEnum;
use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};
use maki_agent::headless::{self, BackgroundMode, InteractiveHandle, InteractiveParams};
use maki_agent::permissions::PluginRuleStore;
use maki_agent::session::Resumed;
use maki_agent::tools::{QUESTION_TOOL_NAME, ToolRegistry};
use maki_agent::{
    AgentConfig, AgentEvent, AgentInput, AgentMode, DoneReason, Envelope, HostPrompt, ImageSource,
    InputSource, PermissionsConfig, RunOrigin, RunTracker, SteerKind,
};
use maki_config::{ModelPolicy, ProjectConfig, SessionDefaults};
use maki_lua::session_snapshot::{HeadlessMeta, HeadlessSnapshot, MODE_BUILD};
use maki_lua::{EventHandle, SessionEndReason};
use maki_providers::TokenUsage;
use maki_providers::model::Model;
use maki_storage::id::SessionRef;
use maki_storage::output::{self, UNWRITTEN};
use maki_storage::sessions::SessionClaim;
use maki_storage::{StateDir, eprintln, print, println};
use serde::Serialize;
use serde_json::Value;

use crate::FAILURE_EXIT_CODE;
use crate::interrupt::Interrupt;
use crate::sdk_mode::NOTICE_SUBTYPE;
use crate::subagent_tasks::{SubagentTasks, TaskMessage};

const SESSION_LINE_PREFIX: &str = "session: ";

// Fails fast: silently dropping an image the caller explicitly attached
// would be worse than erroring.
fn load_images(paths: &[PathBuf]) -> Result<Vec<ImageSource>> {
    paths
        .iter()
        .map(|path| {
            let media_type = maki_ui::image::media_type_for(path)
                .ok_or_else(|| eyre!("unsupported image type: {}", path.display()))?;
            maki_ui::image::load_file_image(path, media_type)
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

#[derive(Serialize)]
struct PrintResult {
    #[serde(rename = "type")]
    result_type: &'static str,
    subtype: &'static str,
    is_error: bool,
    duration_ms: u128,
    num_turns: u32,
    result: String,
    stop_reason: Option<DoneReason>,
    session_id: SessionRef,
    total_cost_usd: f64,
    usage: TokenUsage,
}

#[derive(Serialize)]
struct InitEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    subtype: &'static str,
    cwd: &'a str,
    session_id: &'a SessionRef,
    tools: &'a [String],
    model: &'a str,
}

#[derive(Serialize)]
struct AssistantEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    message: AssistantMessage<'a>,
    session_id: &'a SessionRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_tool_use_id: Option<&'a str>,
}

#[derive(Serialize)]
struct AssistantMessage<'a> {
    model: &'a str,
    role: &'static str,
    content: &'a Value,
    usage: &'a TokenUsage,
}

#[derive(Serialize)]
struct UserEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    message: UserMessage<'a>,
    session_id: &'a SessionRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_tool_use_id: Option<&'a str>,
}

#[derive(Serialize)]
struct UserMessage<'a> {
    role: &'static str,
    content: &'a Value,
}

/// Claude Code has no event for this, so it takes the SDK's shape. Without it
/// a woken turn's assistant messages follow the last turn's with nothing
/// between them that says what woke it.
#[derive(Serialize)]
struct NoticeEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    subtype: &'static str,
    text: &'a str,
    session_id: &'a SessionRef,
}

#[derive(Serialize)]
struct TaskEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    subtype: &'static str,
    #[serde(flatten)]
    task: TaskMessage,
    session_id: &'a SessionRef,
}

impl<'a> TaskEvent<'a> {
    fn new(task: TaskMessage, session_id: &'a SessionRef) -> Self {
        Self {
            event_type: "system",
            subtype: task.subtype(),
            task,
            session_id,
        }
    }
}

#[derive(Serialize)]
struct RetryEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    subtype: &'static str,
    attempt: u32,
    retry_delay_ms: u64,
    error: &'a str,
    session_id: &'a SessionRef,
}

/// What the result reports besides the spend. A turn woken by a background
/// result belongs to the same invocation, so turns add up over every run,
/// and the answer is the last one a run gave. A woken run that says nothing
/// keeps the answer before it.
#[derive(Default)]
struct Totals {
    result_text: String,
    /// The answer of the run still streaming.
    run_text: String,
    is_error: bool,
    num_turns: u32,
    stop_reason: Option<DoneReason>,
}

impl Totals {
    /// `false` once the invocation failed, which ends it.
    fn fold(&mut self, event: &AgentEvent, parent_tool_use_id: Option<&str>) -> bool {
        match event {
            AgentEvent::TextDelta { text } if parent_tool_use_id.is_none() => {
                self.run_text.push_str(text);
            }
            AgentEvent::Steered { .. } => {
                if let Some(reason) = dropped_prompt(event, parent_tool_use_id) {
                    self.is_error = true;
                    self.run_text = reason.to_owned();
                }
            }
            AgentEvent::Done {
                num_turns, reason, ..
            } => {
                self.num_turns += *num_turns;
                self.stop_reason = Some(*reason);
                // A stop or a spent budget cuts the answer short.
                self.is_error |= matches!(reason, DoneReason::Cancelled | DoneReason::MaxBudget);
                let run_text = mem::take(&mut self.run_text);
                if !run_text.is_empty() {
                    self.result_text = run_text;
                }
            }
            AgentEvent::Error { message, .. } => {
                self.is_error = true;
                self.result_text = message.clone();
                return false;
            }
            _ => {}
        }
        true
    }
}

enum VerboseOutput {
    StreamJson,
    Json(Vec<Value>),
}

impl VerboseOutput {
    fn emit(&mut self, value: &impl Serialize) -> Result<()> {
        match self {
            Self::StreamJson => println!("{}", serde_json::to_string(value)?),
            Self::Json(events) => events.push(serde_json::to_value(value)?),
        }
        Ok(())
    }

    fn emit_tasks(&mut self, tasks: Vec<TaskMessage>, session_id: &SessionRef) -> Result<()> {
        tasks
            .into_iter()
            .try_for_each(|task| self.emit(&TaskEvent::new(task, session_id)))
    }

    fn emit_notice(&mut self, text: &str, session_id: &SessionRef) -> Result<()> {
        self.emit(&NoticeEvent {
            event_type: "system",
            subtype: NOTICE_SUBTYPE,
            text,
            session_id,
        })
    }
}

/// Folds the session's stream into the result, and into the verbose output
/// when there is one.
struct Printer<'a> {
    totals: Totals,
    tasks: SubagentTasks,
    out: Option<VerboseOutput>,
    session_id: &'a SessionRef,
}

impl Printer<'_> {
    /// `false` once the invocation failed, which ends it. A plugin's
    /// compaction answers no prompt, so it reaches neither the result nor
    /// the stream, and its failure is only a notice.
    fn print(&mut self, envelope: &Envelope, origin: Option<&RunOrigin>) -> Result<bool> {
        let Envelope {
            event, subagent, ..
        } = envelope;
        if matches!(origin, Some(RunOrigin::Requested)) {
            if let (AgentEvent::Error { message, .. }, Some(out)) = (event, &mut self.out) {
                out.emit_notice(message, self.session_id)?;
            }
            return Ok(true);
        }
        let parent_tool_use_id = subagent.as_ref().map(|s| s.parent_tool_use_id.as_str());
        if !self.totals.fold(event, parent_tool_use_id) {
            return Ok(false);
        }
        let task_messages = self.tasks.observe(envelope);
        let Some(out) = &mut self.out else {
            return Ok(true);
        };
        let session_id = self.session_id;
        out.emit_tasks(task_messages.before, session_id)?;
        match event {
            AgentEvent::RunStarted { .. }
            | AgentEvent::TextDelta { .. }
            | AgentEvent::ThinkingDelta { .. }
            | AgentEvent::ProgressUpdate { .. }
            | AgentEvent::ToolPending { .. }
            | AgentEvent::ToolStart(_)
            | AgentEvent::ToolOutput { .. }
            | AgentEvent::ToolDone(_)
            | AgentEvent::ToolMovable { .. }
            | AgentEvent::ToolParts { .. }
            | AgentEvent::QueueItemConsumed { .. }
            | AgentEvent::QueueDrained
            | AgentEvent::AutoCompacting { .. }
            | AgentEvent::CompactionStarted
            | AgentEvent::CompactionDone { .. }
            | AgentEvent::AuthRequired
            | AgentEvent::AllowedByPlugin { .. }
            | AgentEvent::PermissionRequest { .. }
            | AgentEvent::SubagentHistory { .. }
            | AgentEvent::ToolSnapshot { .. }
            | AgentEvent::ToolHeaderSnapshot { .. }
            | AgentEvent::LiveToolBuf { .. }
            | AgentEvent::Nudge
            | AgentEvent::Notice { .. }
            | AgentEvent::PromptProgress { .. }
            | AgentEvent::StreamClosed
            | AgentEvent::Steered { .. }
            | AgentEvent::Done { .. }
            | AgentEvent::Error { .. } => {}
            AgentEvent::ObservationLine { text, .. } => {
                if parent_tool_use_id.is_none() {
                    out.emit_notice(text, session_id)?;
                }
            }
            AgentEvent::Retry {
                attempt,
                message,
                delay_ms,
            } => {
                out.emit(&RetryEvent {
                    event_type: "system",
                    subtype: "api_retry",
                    attempt: *attempt,
                    retry_delay_ms: *delay_ms,
                    error: message,
                    session_id,
                })?;
            }
            AgentEvent::TurnComplete(tc) => {
                let content_value = serde_json::to_value(&tc.message.content)?;
                out.emit(&AssistantEvent {
                    event_type: "assistant",
                    message: AssistantMessage {
                        model: &tc.model,
                        role: "assistant",
                        content: &content_value,
                        usage: &tc.usage,
                    },
                    session_id,
                    parent_tool_use_id,
                })?;
            }
            AgentEvent::ToolResultsSubmitted { message } => {
                let content_value = serde_json::to_value(&message.content)?;
                out.emit(&UserEvent {
                    event_type: "user",
                    message: UserMessage {
                        role: "user",
                        content: &content_value,
                    },
                    session_id,
                    parent_tool_use_id,
                })?;
            }
        }
        out.emit_tasks(task_messages.after, session_id)?;
        Ok(true)
    }
}

pub struct PrintParams {
    pub model: Model,
    pub prompt: Option<String>,
    pub image_paths: Vec<PathBuf>,
    pub format: OutputFormat,
    pub verbose: bool,
    pub config: AgentConfig,
    pub permissions_config: PermissionsConfig,
    pub timeouts: maki_providers::Timeouts,
    pub state_dir: StateDir,
    pub lua_handle: EventHandle,
    pub defaults: SessionDefaults,
    pub model_policy: Arc<ModelPolicy>,
    pub plugin_rules: Arc<PluginRuleStore>,
    pub project_config: ProjectConfig,
    pub host_prompt: HostPrompt,
    /// Which session this run continues and writes under, and where. Resolved
    /// by the caller from the same flags every other entry point reads.
    pub resumed: Resumed,
    /// The right to write [`Self::resumed`]'s session, taken when it was
    /// resolved and held for the whole run.
    pub claim: SessionClaim,
    /// How long to wait for background work once the prompt's run ends.
    /// `None` runs every call blocking instead.
    pub background_wait: Option<Duration>,
}

/// How the run ended, for the caller to exit with once the plugin host is
/// down.
pub struct Finished {
    interrupt: Interrupt,
    is_error: bool,
}

impl Finished {
    /// A caught signal picks the exit code before a failed run does, and a
    /// run that did neither returns.
    pub async fn exit_if_failed(&self) {
        self.interrupt.exit_if_caught().await;
        if self.is_error {
            crate::exit(FAILURE_EXIT_CODE).await;
        }
    }
}

pub async fn run(params: PrintParams) -> Result<Finished> {
    let PrintParams {
        model,
        prompt,
        image_paths,
        format,
        verbose,
        config,
        permissions_config,
        timeouts,
        state_dir,
        lua_handle,
        defaults,
        model_policy,
        plugin_rules,
        project_config,
        host_prompt,
        resumed,
        claim,
        background_wait,
    } = params;

    let prompt = match prompt {
        Some(p) => p,
        None => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf).context("read stdin")?;
            buf
        }
    };

    let images = load_images(&image_paths)?;
    // After the prompt is read, so a signal still ends a stdin read at once.
    let interrupt = Interrupt::install();
    let (unread, stop) = interrupt.stop().child();
    let mut unread = Some(unread);

    let prompt_slots = lua_handle
        .collect_prompt_slots(Some(resumed.id.as_str()))
        .await;

    let initial_wd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let cwd = initial_wd.to_string_lossy().into_owned();
    let (mcp_handle, mcp_config_errors) =
        maki_agent::mcp::start_connected(&initial_wd, project_config.clone()).await;
    if !mcp_config_errors.is_empty() {
        eprintln!("MCP config error: {mcp_config_errors}");
    }

    let (handle, mut events) = headless::spawn_interactive(InteractiveParams {
        model: model.clone(),
        registry: Arc::clone(ToolRegistry::global_arc()),
        config,
        permissions_config,
        timeouts,
        prompt_slots: Arc::new(prompt_slots),
        excluded_tools: vec![QUESTION_TOOL_NAME],
        mcp_handle,
        initial_wd,
        state_dir,
        resumed,
        claim,
        yolo: false,
        unattended: true,
        host_prompt,
        defaults,
        model_policy,
        plugin_rules,
        project_config,
        local_tools: Default::default(),
        background: BackgroundMode::from_wait(background_wait),
        stop,
    })
    .await;

    let InteractiveHandle {
        tool_names,
        input_tx,
        session_id,
        task,
        spend,
        ..
    } = handle;
    // One prompt, and the input ends once its run did and the handlers of
    // that ending ran, so a compaction a `TurnEnd` handler requests still
    // runs. A session that never connected has already said why on the
    // event stream.
    let _ = input_tx.send(AgentInput::from_defaults(
        prompt,
        AgentMode::Build,
        images,
        defaults,
        &model.spec(),
        InputSource::Headless,
    ));
    let mut input_tx = Some(input_tx);
    let start = Instant::now();

    let mut out = match format {
        OutputFormat::StreamJson => Some(VerboseOutput::StreamJson),
        _ if verbose => Some(VerboseOutput::Json(Vec::new())),
        _ => None,
    };

    match &mut out {
        Some(out) => out.emit(&InitEvent {
            event_type: "system",
            subtype: "init",
            cwd: &cwd,
            session_id: &session_id,
            tools: &tool_names,
            model: &model.id,
        })?,
        // Text mode never says which session it wrote, and a later `-r`
        // needs it. On stderr so a pipe reading the answer is unaffected.
        None => eprintln!("{SESSION_LINE_PREFIX}{session_id}"),
    }

    let snapshot = HeadlessSnapshot::default();
    snapshot.install(
        &lua_handle,
        HeadlessMeta {
            id: session_id.to_string(),
            cwd: cwd.clone(),
            model: model.spec(),
        },
        // `maki -p` sends its one prompt in build mode and never switches.
        || MODE_BUILD,
    );

    let mut printer = Printer {
        totals: Totals::default(),
        // The stream shows Maki's own tool names, so a task message does too.
        tasks: SubagentTasks::new(|name| name),
        out,
        session_id: &session_id,
    };
    let mut runs = RunTracker::default();
    while let Some(envelope) = events.next().await {
        // Folded in first, so a plugin handling `TurnEnd` finds the finished
        // totals when it calls `maki.session.read()`.
        snapshot.observe(&envelope);
        let origin = runs.observe(&envelope);
        maki_lua::agent_autocmd::dispatch(&lua_handle, &session_id, &envelope, origin);
        if envelope.answered_input(origin).is_some() {
            lua_handle.dispatched().await;
            input_tx = None;
        }
        if !printer.print(&envelope, origin)? {
            break;
        }
        // Nobody reads the rest of the stream, so the run stops as on a signal.
        if output::is_lost() {
            drop(unread.take());
        }
    }
    drop(input_tx);
    let track = headless::await_shutdown(task).await;
    lua_handle
        .end_sessions([session_id.id()], SessionEndReason::Completed)
        .await;
    let Printer {
        totals,
        mut tasks,
        mut out,
        ..
    } = printer;
    if let Some(out) = &mut out {
        out.emit_tasks(tasks.finish(), &session_id)?;
    }
    // Background work and plugin jobs are stopped by now, so nothing spends
    // any more. Dropping the track saves the full bill, also what no turn
    // was left to report.
    drop(track);
    let spent = spend.totals();

    let duration_ms = start.elapsed().as_millis();
    let Totals {
        result_text,
        is_error,
        num_turns,
        stop_reason,
        ..
    } = totals;
    // A stop before the session read the prompt runs nothing at all.
    let is_error = is_error || stop_reason.is_none();
    // Zero on an unpriced model, which is what its turns reported too.
    let total_cost_usd = spent.cost.unwrap_or_default();

    match format {
        OutputFormat::Text => {
            print!("{result_text}");
        }
        OutputFormat::Json | OutputFormat::StreamJson => {
            let result = PrintResult {
                result_type: "result",
                subtype: if is_error { "error" } else { "success" },
                is_error,
                duration_ms,
                num_turns,
                result: result_text,
                stop_reason,
                session_id,
                total_cost_usd,
                usage: spent.usage,
            };
            match out {
                Some(VerboseOutput::Json(mut events)) => {
                    events.push(serde_json::to_value(&result)?);
                    println!("{}", serde_json::to_string(&events)?);
                }
                _ => println!("{}", serde_json::to_string(&result)?),
            }
        }
    }

    output::written().context(UNWRITTEN)?;
    Ok(Finished {
        interrupt,
        is_error,
    })
}

/// Nothing reached the model, so the reason is the only answer there is. A
/// script checking the exit status should see that the prompt never ran.
fn dropped_prompt<'a>(event: &'a AgentEvent, parent_tool_use_id: Option<&str>) -> Option<&'a str> {
    match event {
        AgentEvent::Steered {
            kind: SteerKind::MessageDropped,
            text,
        } if parent_tool_use_id.is_none() => Some(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maki_agent::{RunTotals, TurnCompleteEvent};
    use maki_providers::{Message, TokenUsage};
    use test_case::test_case;

    const DROP_REASON: &str = "blocked by a plugin";
    const PARENT_TOOL_USE_ID: &str = "toolu_parent";

    #[test_case(SteerKind::MessageDropped, None, Some(DROP_REASON) ; "top_level_drop_is_the_result")]
    #[test_case(SteerKind::MessageDropped, Some(PARENT_TOOL_USE_ID), None ; "subagent_drop_is_ignored")]
    #[test_case(SteerKind::MessageRewritten, None, None ; "other_steers_are_ignored")]
    fn dropped_prompt_only_counts_a_top_level_drop(
        kind: SteerKind,
        parent: Option<&str>,
        expected: Option<&str>,
    ) {
        let event = AgentEvent::Steered {
            kind,
            text: DROP_REASON.into(),
        };
        assert_eq!(dropped_prompt(&event, parent), expected);
    }

    const FIRST_ANSWER: &str = "started the build";
    const WOKEN_ANSWER: &str = "the build passed";
    const SUBAGENT_TEXT: &str = "child chatter";
    const ERROR_MESSAGE: &str = "provider error";
    const RUN_TURNS: u32 = 2;
    const RUNS: u32 = 2;
    const COMPACTION_SUMMARY: &str = "the compaction's summary";
    const COMPACTION_FAILED: &str = "the summary request failed";
    const COMPACTION_RUN: u64 = 0;
    const PROMPT_RUN: u64 = 1;
    const PROMPT_INPUT: u64 = 1;
    const ONLY_THE_NOTICE: &str = "a plugin's compaction may only show its failure, as a notice";
    const PROMPT_ANSWERED: &str = "the prompt's run alone answers the invocation";
    const NOTHING_ENDS: &str = "a plugin's compaction failing must not end the invocation";

    fn text_delta(text: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: text.into() }
    }

    fn run_done(reason: DoneReason) -> AgentEvent {
        AgentEvent::Done {
            usage: TokenUsage::default(),
            cost: None,
            list_cost: None,
            context_size: 0,
            context_window: 0,
            num_turns: RUN_TURNS,
            reason,
        }
    }

    fn print_run(
        printer: &mut Printer<'_>,
        runs: &mut RunTracker,
        run_id: u64,
        events: Vec<AgentEvent>,
    ) {
        for event in events {
            let envelope = Envelope {
                event,
                subagent: None,
                run_id,
            };
            let origin = runs.observe(&envelope);
            assert!(printer.print(&envelope, origin).unwrap(), "{NOTHING_ENDS}");
        }
    }

    /// A plugin's compaction answers no prompt: its summary is no assistant
    /// message and no answer, and its failure ends nothing. `-p` bills from
    /// the session's ledger, which the compaction spent on too.
    #[test]
    fn a_requested_compaction_answers_no_prompt() {
        let session_id = SessionRef::generate();
        let mut printer = Printer {
            totals: Totals::default(),
            tasks: SubagentTasks::new(|name| name),
            out: Some(VerboseOutput::Json(Vec::new())),
            session_id: &session_id,
        };
        let mut runs = RunTracker::default();
        let summary = TurnCompleteEvent {
            message: Message::user(COMPACTION_SUMMARY.into()),
            usage: TokenUsage::default(),
            model: String::new(),
            provider: Default::default(),
            cost: None,
            subsidised_list_cost: None,
            context_size: None,
            context_window: 0,
            duration_ms: 0,
            ttft_ms: None,
        };
        print_run(
            &mut printer,
            &mut runs,
            COMPACTION_RUN,
            vec![
                AgentEvent::RunStarted {
                    origin: RunOrigin::Requested,
                },
                text_delta(COMPACTION_SUMMARY),
                AgentEvent::TurnComplete(Box::new(summary)),
                AgentEvent::Error {
                    message: COMPACTION_FAILED.into(),
                    auth: false,
                    totals: RunTotals::default(),
                },
            ],
        );
        print_run(
            &mut printer,
            &mut runs,
            PROMPT_RUN,
            vec![
                AgentEvent::RunStarted {
                    origin: RunOrigin::Prompt {
                        input: PROMPT_INPUT,
                        text: String::new(),
                    },
                },
                text_delta(FIRST_ANSWER),
                run_done(DoneReason::EndTurn),
            ],
        );

        let Some(VerboseOutput::Json(events)) = printer.out else {
            panic!("{ONLY_THE_NOTICE}");
        };
        let shown: Vec<(&str, &str)> = events
            .iter()
            .map(|event| {
                (
                    event["subtype"].as_str().unwrap_or_default(),
                    event["text"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [(NOTICE_SUBTYPE, COMPACTION_FAILED)],
            "{ONLY_THE_NOTICE}"
        );
        let totals = printer.totals;
        assert_eq!(totals.result_text, FIRST_ANSWER, "{PROMPT_ANSWERED}");
        assert_eq!(totals.num_turns, RUN_TURNS, "{PROMPT_ANSWERED}");
        assert!(!totals.is_error, "{PROMPT_ANSWERED}");
    }

    #[test_case(DoneReason::Cancelled ; "stopped")]
    #[test_case(DoneReason::MaxBudget ; "budget_spent")]
    fn a_run_cut_short_is_an_error(reason: DoneReason) {
        let mut totals = Totals::default();
        assert!(totals.fold(&text_delta(FIRST_ANSWER), None));
        assert!(totals.fold(&run_done(reason), None));

        assert!(totals.is_error);
        assert_eq!(totals.result_text, FIRST_ANSWER);
    }

    /// A woken turn is part of the same invocation: its turns add up, and its
    /// answer, if it gave one, is the one the caller gets.
    #[test_case(WOKEN_ANSWER, WOKEN_ANSWER ; "woken_answer_replaces_the_first")]
    #[test_case("", FIRST_ANSWER ; "silent_woken_run_keeps_the_first")]
    fn totals_add_up_every_run_and_answer_with_the_last_text(woken: &str, expected: &str) {
        let mut totals = Totals::default();
        for answer in [FIRST_ANSWER, woken] {
            assert!(totals.fold(&text_delta(answer), None));
            assert!(totals.fold(&text_delta(SUBAGENT_TEXT), Some(PARENT_TOOL_USE_ID)));
            assert!(totals.fold(&run_done(DoneReason::EndTurn), None));
        }

        assert_eq!(totals.result_text, expected);
        assert_eq!(totals.num_turns, RUN_TURNS * RUNS);
        assert_eq!(totals.stop_reason, Some(DoneReason::EndTurn));
        assert!(!totals.is_error);
    }

    #[test]
    fn an_error_ends_the_invocation_with_its_message() {
        let mut totals = Totals::default();
        assert!(totals.fold(&text_delta(FIRST_ANSWER), None));

        let error = AgentEvent::Error {
            message: ERROR_MESSAGE.into(),
            auth: false,
            totals: RunTotals::default(),
        };
        assert!(!totals.fold(&error, None));

        assert!(totals.is_error);
        assert_eq!(totals.result_text, ERROR_MESSAGE);
    }

    const PRINT_RESULT_FIELDS: &[&str] = &[
        "type",
        "subtype",
        "is_error",
        "num_turns",
        "result",
        "stop_reason",
        "session_id",
        "total_cost_usd",
        "usage",
        "duration_ms",
    ];
    const INIT_EVENT_FIELDS: &[&str] = &["type", "subtype", "cwd", "session_id", "tools", "model"];
    const NOTICE_EVENT_FIELDS: &[&str] = &["type", "subtype", "text", "session_id"];
    const NOTICE_TEXT: &str = "Background bash finished: cargo test";
    const RETRY_EVENT_FIELDS: &[&str] = &[
        "type",
        "subtype",
        "attempt",
        "retry_delay_ms",
        "error",
        "session_id",
    ];

    #[test]
    fn wire_format_required_fields() {
        let result = PrintResult {
            result_type: "result",
            subtype: "success",
            is_error: false,
            duration_ms: 1234,
            num_turns: 2,
            result: "done".into(),
            stop_reason: Some(DoneReason::EndTurn),
            session_id: SessionRef::generate(),
            total_cost_usd: 0.003,
            usage: TokenUsage::default(),
        };
        let json: Value = serde_json::to_value(&result).unwrap();
        for field in PRINT_RESULT_FIELDS {
            assert!(json.get(field).is_some(), "PrintResult missing: {field}");
        }

        let sid = SessionRef::generate();
        let init = InitEvent {
            event_type: "system",
            subtype: "init",
            cwd: "/tmp",
            session_id: &sid,
            tools: &["bash".into(), "read".into()],
            model: "test-model",
        };
        let json: Value = serde_json::to_value(&init).unwrap();
        for field in INIT_EVENT_FIELDS {
            assert!(json.get(field).is_some(), "InitEvent missing: {field}");
        }

        let retry = RetryEvent {
            event_type: "system",
            subtype: "api_retry",
            attempt: 2,
            retry_delay_ms: 3000,
            error: "rate_limit",
            session_id: &sid,
        };
        let json: Value = serde_json::to_value(&retry).unwrap();
        for field in RETRY_EVENT_FIELDS {
            assert!(json.get(field).is_some(), "RetryEvent missing: {field}");
        }

        let notice = NoticeEvent {
            event_type: "system",
            subtype: NOTICE_SUBTYPE,
            text: NOTICE_TEXT,
            session_id: &sid,
        };
        let json: Value = serde_json::to_value(&notice).unwrap();
        for field in NOTICE_EVENT_FIELDS {
            assert!(json.get(field).is_some(), "NoticeEvent missing: {field}");
        }
    }
}
