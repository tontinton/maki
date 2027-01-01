//! The Claude Code stream the headless frontends speak: `-p` with
//! `stream-json` or `--verbose`, and SDK mode. [`ClaudeStream`] turns the
//! session's events into its messages, and each frontend only frames them.
//!
//! We adopt new fields when Claude Code adds them but never invent our own.
//! Check their docs before changing anything here.

mod host;
mod synth;
mod tasks;

use std::collections::{HashMap, HashSet, VecDeque};
use std::mem;

use maki_agent::headless::SWITCH_FAILED;
use maki_agent::{Cutter, asks_to_go_on};
use maki_protocol::{
    ApiError, ChunkKind, CommandAck, CommittedMessage, DoneReason, DropReason, Encoder, Failure,
    MessageId, Origin, QueueItemId, RunCause, RunOutcome, Sequenced, SessionEvent, SessionId,
    SessionTotals, SessionView, SteerKind, StopReason, TokenUsage, ToolCall, ToolCallId,
    ToolStatus,
};
use maki_providers::{ContentBlock, EMPTY_RESPONSE_MARKER, Message, Role};
use serde::Serialize;
use serde_json::{Map, Value, json};

pub use self::host::{Frontend, HeadlessSession};
use self::synth::StreamSynth;
use self::tasks::{Announced, SubagentTasks, TaskMessage};

/// An accepted observation's line, such as a background result, or a failure
/// no result carries. It goes out live only, since the stream has no history
/// replay.
const NOTICE_SUBTYPE: &str = "notice";
const RETRY_SUBTYPE: &str = "api_retry";
pub const RESULT_SUCCESS: &str = "success";
pub const RESULT_ERROR_DURING_EXECUTION: &str = "error_during_execution";
const RESULT_ERROR_MAX_BUDGET_USD: &str = "error_max_budget_usd";
const RESULT_ERROR_MAX_TURNS: &str = "error_max_turns";
const SYSTEM_TYPE: &str = "system";
pub const INIT_SUBTYPE: &str = "init";
pub const MODEL_SPEC_SEPARATOR: char = '/';
const TEXT_BLOCK_SEPARATOR: &str = "\n";
/// Whoever cut a turn, history notes it for the model only.
const CUTTERS: [Cutter; 2] = [Cutter::User, Cutter::Parent];
const TOOL_NAME_MAP: &[(&str, &str)] = &[
    ("bash", "Bash"),
    ("read", "Read"),
    ("edit", "Edit"),
    ("write", "Write"),
    ("grep", "Grep"),
    ("glob", "Glob"),
    ("todo_write", "TodoWrite"),
    ("webfetch", "WebFetch"),
    ("websearch", "WebSearch"),
    ("task", "Task"),
    ("multiedit", "MultiEdit"),
    ("code_execution", "CodeExecution"),
    ("index", "Index"),
    ("memory", "Memory"),
    ("question", "Question"),
    ("skill", "Skill"),
];

/// A hyphenated-hex UUIDv7, the shape Claude Code SDK consumers expect of
/// wire ids, rather than maki's base58 `MakiId`.
#[allow(clippy::disallowed_methods)]
pub fn wire_uuid() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// The SDK names maki's tools as Claude Code names its own.
pub fn claude_tool_name(name: &str) -> &str {
    TOOL_NAME_MAP
        .iter()
        .find(|(maki, _)| *maki == name)
        .map_or(name, |(_, claude)| claude)
}

/// `-p` shows maki's own tool names.
pub fn maki_tool_name(name: &str) -> &str {
    name
}

/// The bare model id of a `provider/model` spec. Provider slugs hold no
/// separator, so the id keeps any of its own.
pub fn model_id(spec: &str) -> &str {
    spec.split_once(MODEL_SPEC_SEPARATOR)
        .map_or(spec, |(_, id)| id)
}

/// The bare id of the model the session runs on now.
pub fn current_model(view: &SessionView) -> &str {
    view.config
        .as_ref()
        .map_or("", |config| model_id(&config.model))
}

/// `usage` as Claude Code spells it.
#[derive(Serialize)]
pub struct WireUsage {
    input_tokens: u64,
    output_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
}

impl From<&TokenUsage> for WireUsage {
    fn from(usage: &TokenUsage) -> Self {
        Self {
            input_tokens: usage.input,
            output_tokens: usage.output,
            cache_creation_input_tokens: usage.cache_creation,
            cache_read_input_tokens: usage.cache_read,
        }
    }
}

/// A system message: its type and subtype, then `fields`.
pub fn system(subtype: &str, fields: Value) -> Value {
    let mut line = Map::new();
    line.insert("type".into(), SYSTEM_TYPE.into());
    line.insert("subtype".into(), subtype.into());
    if let Value::Object(fields) = fields {
        line.extend(fields);
    }
    Value::Object(line)
}

pub fn add(total: &mut SessionTotals, more: &SessionTotals) {
    total.usage.input += more.usage.input;
    total.usage.output += more.usage.output;
    total.usage.cache_creation += more.usage.cache_creation;
    total.usage.cache_read += more.usage.cache_read;
    total.cost = add_cost(total.cost, more.cost);
    total.list_cost = add_cost(total.list_cost, more.list_cost);
}

/// What `total` holds beyond `earlier`, a smaller total of the same spend.
pub fn since(total: &SessionTotals, earlier: &SessionTotals) -> SessionTotals {
    let (now, then) = (&total.usage, &earlier.usage);
    SessionTotals {
        usage: TokenUsage {
            input: now.input.saturating_sub(then.input),
            output: now.output.saturating_sub(then.output),
            cache_creation: now.cache_creation.saturating_sub(then.cache_creation),
            cache_read: now.cache_read.saturating_sub(then.cache_read),
        },
        cost: cost_since(total.cost, earlier.cost),
        list_cost: cost_since(total.list_cost, earlier.list_cost),
    }
}

fn add_cost(total: Option<f64>, more: Option<f64>) -> Option<f64> {
    match (total, more) {
        (Some(total), Some(more)) => Some(total + more),
        (total, more) => total.or(more),
    }
}

fn cost_since(total: Option<f64>, earlier: Option<f64>) -> Option<f64> {
    match (total, earlier) {
        (Some(total), Some(earlier)) => Some((total - earlier).max(0.0)),
        (total, _) => total,
    }
}

/// What a frontend frames, in the order it goes out.
pub enum Output {
    Assistant {
        content: Value,
        /// The bare model id.
        model: String,
        usage: TokenUsage,
        parent: Option<String>,
    },
    /// Tool results.
    User {
        content: Value,
        parent: Option<String>,
    },
    System {
        subtype: &'static str,
        fields: Value,
    },
    /// An Anthropic stream event, only with partial messages on.
    Partial {
        event: Value,
        parent: Option<String>,
    },
    Result(RunResult),
}

/// How a prompt, or a run nobody prompted, ended.
pub struct RunResult {
    pub subtype: &'static str,
    pub result: String,
    pub num_turns: u32,
    /// `None` when it failed with an error.
    pub stop_reason: Option<DoneReason>,
    /// What the run spent, plus what plugins' compactions spent since the
    /// last result: they answer no prompt, so the next result carries them.
    pub totals: SessionTotals,
    /// The prompts it answers, empty for a run nobody prompted.
    pub items: Vec<QueueItemId>,
}

impl RunResult {
    pub fn is_error(&self) -> bool {
        self.subtype != RESULT_SUCCESS
    }

    /// A prompt that never ran, or failed before it could, or a run whose
    /// end this process never heard of.
    pub fn unrun(
        items: Vec<QueueItemId>,
        message: String,
        stop_reason: Option<DoneReason>,
    ) -> Self {
        Self {
            subtype: RESULT_ERROR_DURING_EXECUTION,
            result: message,
            num_turns: 0,
            stop_reason,
            totals: SessionTotals::default(),
            items,
        }
    }
}

/// A prompt the frontend sent, holding its place in the order results go
/// out in.
struct Owed {
    /// `None` for a prompt the session refused outright.
    item: Option<QueueItemId>,
    settled: Settled,
}

enum Settled {
    Waiting,
    Answered(Box<RunResult>),
    /// An earlier prompt's run answered it too.
    Covered,
}

pub struct ClaudeStream {
    partial: bool,
    tool_name: fn(&str) -> &str,
    root: Thread,
    /// A subagent streams its own message, and a background one can do so
    /// while the chat streams another.
    children: HashMap<SessionId, Thread>,
    /// The sessions plugins opened by chat session id, which this stream
    /// leaves out: they are no tool call's, and Claude Code names every
    /// subagent by its call.
    apart: HashSet<SessionId>,
    tasks: SubagentTasks,
    /// Oldest first. A prompt's result waits for every earlier one's, so an
    /// interrupt never answers a queued prompt before the running one.
    owed: VecDeque<Owed>,
    /// The open root run.
    run: Run,
    /// What plugins' compactions spent since the last result.
    carried: SessionTotals,
    out: Vec<Output>,
}

#[derive(Default)]
struct Run {
    /// The prompts it answers.
    items: Vec<QueueItemId>,
    /// A plugin's compaction, which answers no prompt.
    plugin_compaction: bool,
    /// The text of its last reply, with all its parts when the output limit
    /// cut it, or why its prompt was dropped.
    answer: String,
    /// The model got something new to answer. The old text stays until the new
    /// reply is in, because the run may end before that.
    outdated: bool,
}

#[derive(Default)]
struct Thread {
    synth: StreamSynth,
    /// The last `Usage`, which comes right before the turn it names commits.
    turn: Option<Turn>,
    started: HashSet<ToolCallId>,
}

struct Turn {
    message: MessageId,
    model: String,
    usage: TokenUsage,
    stop_reason: Option<StopReason>,
}

impl ClaudeStream {
    /// `tool_name` is how the stream names maki's tools.
    pub fn new(partial: bool, tool_name: fn(&str) -> &str) -> Self {
        Self {
            partial,
            tool_name,
            root: Thread::default(),
            children: HashMap::new(),
            apart: HashSet::new(),
            tasks: SubagentTasks::new(tool_name),
            owed: VecDeque::new(),
            run: Run::default(),
            carried: SessionTotals::default(),
            out: Vec::new(),
        }
    }

    /// Takes how the session answered a prompt this frontend sent, before
    /// the events after it, which may already end it. Its result goes out
    /// after those of the prompts sent before it. A refusal, like a slash
    /// command missing an argument, answers with its message. Returns the
    /// item it queued as.
    pub fn prompted(&mut self, sent: Result<CommandAck, ApiError>) -> Option<QueueItemId> {
        match sent {
            Ok(CommandAck::Queued { item }) => {
                self.owed.push_back(Owed {
                    item: Some(item.clone()),
                    settled: Settled::Waiting,
                });
                Some(item)
            }
            Ok(_) => None,
            Err(ApiError::Rejected { message, .. }) => {
                self.refused(message);
                None
            }
            Err(e) => {
                self.refused(e.to_string());
                None
            }
        }
    }

    fn refused(&mut self, message: String) {
        self.owed.push_back(Owed {
            item: None,
            settled: Settled::Answered(Box::new(RunResult::unrun(Vec::new(), message, None))),
        });
        self.flush();
    }

    /// What the events so far produced.
    pub fn drain(&mut self) -> impl Iterator<Item = Output> + '_ {
        self.out.drain(..)
    }

    fn thread(&mut self, origin: Option<&Origin>) -> &mut Thread {
        match origin {
            None => &mut self.root,
            Some(origin) => self.children.entry(origin.child.clone()).or_default(),
        }
    }

    fn is_owed(&self, item: &QueueItemId) -> bool {
        self.owed
            .iter()
            .any(|owed| owed.item.as_ref() == Some(item))
    }

    /// The first prompt `result` answers takes it, and any other it answers
    /// is covered. One that answers no prompt goes out at once.
    fn settle(&mut self, result: RunResult) {
        let items = result.items.clone();
        let mut result = Some(result);
        let answered = self
            .owed
            .iter_mut()
            .filter(|owed| owed.item.as_ref().is_some_and(|item| items.contains(item)));
        for owed in answered {
            owed.settled = result.take().map_or(Settled::Covered, |result| {
                Settled::Answered(Box::new(result))
            });
        }
        if let Some(result) = result {
            self.out.push(Output::Result(result));
        }
        self.flush();
    }

    fn flush(&mut self) {
        while self
            .owed
            .front()
            .is_some_and(|owed| !matches!(owed.settled, Settled::Waiting))
        {
            if let Some(Owed {
                settled: Settled::Answered(result),
                ..
            }) = self.owed.pop_front()
            {
                self.out.push(Output::Result(*result));
            }
        }
    }

    fn waiting(&self) -> Vec<QueueItemId> {
        self.owed
            .iter()
            .filter(|owed| matches!(owed.settled, Settled::Waiting))
            .filter_map(|owed| owed.item.clone())
            .collect()
    }

    fn partial_events(&mut self, origin: Option<&Origin>, events: Vec<Value>) {
        let parent = parent_of(origin);
        self.out
            .extend(events.into_iter().map(|event| Output::Partial {
                event,
                parent: parent.clone(),
            }));
    }

    fn notice(&mut self, text: &str) {
        self.out.push(Output::System {
            subtype: NOTICE_SUBTYPE,
            fields: json!({ "text": text }),
        });
    }

    fn task(&mut self, task: TaskMessage) {
        self.out.push(Output::System {
            subtype: task.subtype(),
            fields: serde_json::to_value(task).unwrap_or_default(),
        });
    }

    /// Ends the message `origin` streams, as the turn its last `Usage`
    /// named if any. That turn never commits now, like a compaction's
    /// summary, so the next turn's deltas start a message of their own.
    fn close_message(&mut self, origin: Option<&Origin>) {
        let thread = match origin {
            None => &mut self.root,
            Some(origin) => match self.children.get_mut(&origin.child) {
                Some(thread) => thread,
                None => return,
            },
        };
        let turn = thread.turn.take();
        let events = thread.synth.finish_message(
            turn.as_ref().map_or(0, |turn| turn.usage.output),
            turn.as_ref().and_then(|turn| turn.stop_reason.as_ref()),
        );
        self.partial_events(origin, events);
    }

    /// A run answers the prompts it names that this frontend sent. A
    /// compaction that names none is a plugin's.
    fn run_started(&mut self, cause: &RunCause) {
        self.run = Run {
            items: match cause {
                RunCause::Prompt { items } => items.clone(),
                RunCause::Compact { item } => vec![item.clone()],
                RunCause::Wake => Vec::new(),
            },
            plugin_compaction: matches!(cause, RunCause::Compact { item } if !self.is_owed(item)),
            ..Run::default()
        };
    }

    /// A plugin's compaction sends no result. A failure is a notice, and
    /// what it spent rides the next result.
    fn run_ended(&mut self, outcome: &RunOutcome, spent: &SessionTotals) {
        self.close_message(None);
        self.root.started.clear();
        let Run {
            items,
            plugin_compaction,
            answer,
            outdated: _,
        } = mem::take(&mut self.run);
        if plugin_compaction {
            add(&mut self.carried, spent);
            if let RunOutcome::Error(failure) = outcome {
                self.notice(&failure.message);
            }
            return;
        }
        let mut totals = mem::take(&mut self.carried);
        add(&mut totals, spent);
        let (subtype, result, num_turns, stop_reason) = match outcome {
            RunOutcome::Done { reason, num_turns } => (
                done_subtype(reason),
                answer,
                *num_turns,
                Some(reason.clone()),
            ),
            RunOutcome::Error(failure) => (
                RESULT_ERROR_DURING_EXECUTION,
                failure.message.clone(),
                0,
                None,
            ),
        };
        self.settle(RunResult {
            subtype,
            result,
            num_turns,
            stop_reason,
            totals,
            items,
        });
    }

    /// A prompt that left the queue without running still gets its result.
    fn dropped(&mut self, item: &QueueItemId, reason: &DropReason) {
        if !self.is_owed(item) {
            return;
        }
        let (message, stop_reason) = match reason {
            DropReason::Failed { message } => (message.clone(), None),
            _ => (String::new(), Some(DoneReason::Cancelled)),
        };
        self.settle(RunResult::unrun(vec![item.clone()], message, stop_reason));
    }

    /// An error no run carried still answers, and no prompt or task is left
    /// open.
    fn session_ended(&mut self, failure: Option<&Failure>) {
        let waiting = self.waiting();
        match failure {
            Some(failure) => {
                let result = RunResult {
                    totals: mem::take(&mut self.carried),
                    ..RunResult::unrun(waiting, failure.message.clone(), None)
                };
                self.settle(result);
            }
            None => {
                for item in waiting {
                    self.dropped(&item, &DropReason::SessionEnded);
                }
            }
        }
        for task in self.tasks.finish() {
            self.task(task);
        }
    }

    /// A subagent that ended mid-message never commits it, so its open
    /// message closes here.
    fn subagent(&mut self, subagent: Announced<'_>) {
        if subagent.ended.is_some() {
            self.close_message(Some(subagent.origin));
            self.children.remove(&subagent.origin.child);
        }
        for task in self.tasks.announced(subagent) {
            self.task(task);
        }
    }

    fn chunk(&mut self, model: &str, origin: Option<&Origin>, kind: &ChunkKind, delta: &str) {
        if !self.partial {
            return;
        }
        let synth = &mut self.thread(origin).synth;
        let events = match kind {
            ChunkKind::Text => synth.text_delta(model, delta),
            ChunkKind::Thinking | ChunkKind::Progress => synth.thinking_delta(model, delta),
        };
        self.partial_events(origin, events);
    }

    fn tool_call(&mut self, model: &str, origin: Option<&Origin>, call: &ToolCall) {
        if !self.partial || call.status != ToolStatus::Running {
            return;
        }
        let tool_name = (self.tool_name)(&call.tool);
        let thread = self.thread(origin);
        if !thread.started.insert(call.id.clone()) {
            return;
        }
        let input = call
            .raw_input
            .as_deref()
            .unwrap_or(&Value::Null)
            .to_string();
        let events = thread.synth.tool_use(model, &call.id.0, tool_name, &input);
        self.partial_events(origin, events);
    }

    /// An assistant message is a turn when a `Usage` named it. Any other,
    /// like the history's note on an interrupt, is no message of the stream.
    fn committed(&mut self, origin: Option<&Origin>, committed: &CommittedMessage) {
        let message = &committed.message;
        let parent = parent_of(origin);
        if origin.is_none() && is_new_input(message) {
            self.run.outdated = true;
        }
        match message.role {
            Role::Assistant => {
                let thread = self.thread(origin);
                let Some(turn) = thread.turn.take_if(|turn| turn.message == committed.id) else {
                    return;
                };
                let events = thread
                    .synth
                    .finish_message(turn.usage.output, turn.stop_reason.as_ref());
                self.partial_events(origin, events);
                let content = said(message, self.tool_name);
                if origin.is_none() {
                    if mem::take(&mut self.run.outdated) {
                        self.run.answer.clear();
                    }
                    self.run.answer.push_str(&text_of(&content));
                }
                let progress = origin.and_then(|origin| {
                    self.tasks
                        .turn(&origin.child, context_tokens(&turn.usage), message)
                });
                self.out.push(Output::Assistant {
                    content: serde_json::to_value(&content).unwrap_or_default(),
                    model: turn.model,
                    usage: turn.usage,
                    parent,
                });
                if let Some(task) = progress {
                    self.task(task);
                }
            }
            Role::User if message.content.iter().any(is_tool_result) => {
                let content = returned(message);
                self.out.push(Output::User {
                    content: serde_json::to_value(&content).unwrap_or_default(),
                    parent,
                });
            }
            Role::User => {}
        }
    }

    /// Whether `event` is about a session in [`Self::apart`]. The view tells
    /// only while the session runs, so the answer is kept for its end.
    fn is_apart(&mut self, view: &SessionView, event: &Sequenced) -> bool {
        let child = match (&event.event, &event.origin) {
            (SessionEvent::Subagent { origin, .. }, _) | (_, Some(origin)) => &origin.child,
            _ => return false,
        };
        self.apart.contains(child)
            || (view.is_plugin_session(child) && self.apart.insert(child.clone()))
    }
}

impl Encoder for ClaudeStream {
    fn on_event(&mut self, view: &SessionView, event: &Sequenced) {
        if self.is_apart(view, event) {
            return;
        }
        let stamp = event.origin.as_ref();
        match &event.event {
            SessionEvent::RunStarted { cause, .. } if stamp.is_none() => self.run_started(cause),
            SessionEvent::RunEnded { outcome, spent, .. } if stamp.is_none() => {
                self.run_ended(outcome, spent)
            }
            SessionEvent::ItemDropped { item, reason } => self.dropped(item, reason),
            SessionEvent::Subagent {
                origin,
                name,
                prompt,
                started_at,
                ended,
                ..
            } => self.subagent(Announced {
                origin,
                name,
                prompt: prompt.as_deref(),
                started_at: *started_at,
                ended: ended.as_ref(),
            }),
            SessionEvent::SessionEnded { failure, .. } => self.session_ended(failure.as_ref()),
            // A plugin's compaction answers no prompt.
            _ if self.run.plugin_compaction && stamp.is_none() => {}
            SessionEvent::Compaction { .. } | SessionEvent::HistoryReset { .. } => {
                self.close_message(stamp);
            }
            SessionEvent::MessageChunk { kind, delta, .. } => {
                self.chunk(current_model(view), stamp, kind, delta);
            }
            SessionEvent::ToolCall { call } => self.tool_call(current_model(view), stamp, call),
            SessionEvent::Usage {
                message,
                model,
                turn,
                stop_reason,
                ..
            } => {
                self.thread(stamp).turn = Some(Turn {
                    message: message.clone(),
                    model: model_id(model).to_owned(),
                    usage: turn.usage.clone(),
                    stop_reason: stop_reason.clone(),
                });
            }
            SessionEvent::MessageCommitted(committed) => self.committed(stamp, committed),
            // The next reply's text replaces it, so it answers only when
            // every message was dropped.
            SessionEvent::Steered {
                kind: SteerKind::MessageDropped,
                text,
                ..
            } if stamp.is_none() => {
                self.run.answer.clone_from(text);
                self.run.outdated = true;
            }
            // A prompt that joined the open run is answered by it.
            SessionEvent::Steered {
                item: Some(item), ..
            } if stamp.is_none() => self.run.items.push(item.clone()),
            SessionEvent::Observation { text, .. } if stamp.is_none() => self.notice(text),
            // `set_model` was answered before its model connected, and the run
            // goes on without it, so nothing else tells the client.
            SessionEvent::Notice { text } if text.starts_with(SWITCH_FAILED) => self.notice(text),
            SessionEvent::Retry {
                attempt,
                delay_ms,
                message,
            } => self.out.push(Output::System {
                subtype: RETRY_SUBTYPE,
                fields: json!({
                    "attempt": attempt,
                    "retry_delay_ms": delay_ms,
                    "error": message,
                }),
            }),
            _ => {}
        }
    }
}

/// A run cut short, never answered or stopped at a limit is no success.
fn done_subtype(reason: &DoneReason) -> &'static str {
    match reason {
        DoneReason::Cancelled | DoneReason::Dropped => RESULT_ERROR_DURING_EXECUTION,
        DoneReason::MaxBudget => RESULT_ERROR_MAX_BUDGET_USD,
        DoneReason::MaxTurns => RESULT_ERROR_MAX_TURNS,
        DoneReason::EndTurn | DoneReason::MaxTokens | DoneReason::Compact => RESULT_SUCCESS,
    }
}

fn parent_of(origin: Option<&Origin>) -> Option<String> {
    origin.map(|origin| origin.parent_tool_call.0.clone())
}

/// What the model said, with its tool calls named as the stream names tools,
/// and without what history keeps for the model alone: the stand-in for a
/// turn with no text, and the note on a cut one.
fn said(message: &Message, tool_name: fn(&str) -> &str) -> Vec<ContentBlock> {
    if is_empty_marker(message) {
        return vec![ContentBlock::Text {
            text: String::new(),
        }];
    }
    message
        .content
        .iter()
        .map(|block| {
            let mut block = block.clone();
            match &mut block {
                ContentBlock::Text { text } => *text = without_cut_note(text).to_owned(),
                ContentBlock::ToolUse { name, .. } => *name = tool_name(name).to_owned(),
                _ => {}
            }
            block
        })
        .collect()
}

/// What the tools returned. Claude Code's image blocks do not name a call.
fn returned(message: &Message) -> Vec<ContentBlock> {
    message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Image { source, .. } => ContentBlock::image(source.clone()),
            _ => block.clone(),
        })
        .collect()
}

/// The shape history gives it, so a model that answers with the marker's
/// text in a turn of its own still says it.
fn is_empty_marker(message: &Message) -> bool {
    message.display_text.is_none()
        && matches!(&message.content[..], [ContentBlock::Text { text }] if text == EMPTY_RESPONSE_MARKER)
}

/// Whether the reply after `message` is a new one. A message that only asks
/// to go on, or tells what changed, is followed by the rest of the same reply.
fn is_new_input(message: &Message) -> bool {
    message.role == Role::User && !asks_to_go_on(message) && !message.is_context_update()
}

fn without_cut_note(text: &str) -> &str {
    CUTTERS
        .iter()
        .find_map(|cutter| text.strip_suffix(cutter.cut_reply_note()))
        .map_or(text, str::trim_end)
}

fn text_of(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(TEXT_BLOCK_SEPARATOR)
}

fn is_tool_result(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::ToolResult { .. })
}

/// The turn's whole context, which is how Claude Code counts a subagent's
/// tokens.
fn context_tokens(usage: &TokenUsage) -> u64 {
    usage.input + usage.cache_read + usage.cache_creation + usage.output
}

#[cfg(test)]
mod tests {
    use maki_protocol::{
        CompactionStage, EndReason, FailureKind, RejectCode, RunId, Seq, SubagentEnd,
        SubagentStatus, UiEvent,
    };
    use maki_providers::{ImageMediaType, ImageSource};
    use test_case::test_case;

    use super::*;

    const ANSWER: &str = "the build passed";
    const SUMMARY: &str = "the compaction's summary";
    const FAILED: &str = "the summary request failed";
    const DROPPED: &str = "blocked by a plugin";
    const USAGE_LINE: &str = "usage: /review <path>";
    const STREAMED: &str = "Thinking it over";
    const TOOL_CALL: &str = "toolu_1";
    const MONITOR: &str = "session-1";
    const PLUGIN: &str = "monitor";
    const STARTED_AT: u64 = 1_765_000_000_000;
    const MAKI_TOOL: &str = "read";
    const CLAUDE_TOOL: &str = "Read";
    const MODEL: &str = "anthropic/claude-sonnet-4-5";
    const RUN: &str = "r-1";
    const TURN: &str = "m-1";
    const NEXT_TURN: &str = "m-2";
    const RUNNING: &str = "q-1";
    const QUEUED: &str = "q-2";
    const TURNS: u32 = 2;
    const INPUT: u64 = 120;
    const COMPACTION_INPUT: u64 = 40;
    const IMAGE_DATA: &str = "aGVsbG8=";
    const LINK_ON_THE_WIRE: &str = "Claude Code's image blocks do not name a call";
    const MESSAGE_START: &str = "message_start";
    const MESSAGE_STOP: &str = "message_stop";
    const ONLY_THE_NOTICE: &str = "a plugin's compaction may only show its failure, as a notice";
    const IN_PROMPT_ORDER: &str = "results go out in the order their prompts were sent";

    fn root(event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event,
        }
    }

    fn item(id: &str) -> QueueItemId {
        QueueItemId(id.into())
    }

    fn spent(input: u64) -> SessionTotals {
        SessionTotals {
            usage: TokenUsage {
                input,
                ..TokenUsage::default()
            },
            ..SessionTotals::default()
        }
    }

    fn started(cause: RunCause) -> SessionEvent {
        SessionEvent::RunStarted {
            run: RunId(RUN.into()),
            cause,
        }
    }

    fn prompted(items: &[&str]) -> SessionEvent {
        started(RunCause::Prompt {
            items: items.iter().copied().map(item).collect(),
        })
    }

    fn ended(outcome: RunOutcome, input: u64) -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome,
            spent: spent(input),
        }
    }

    fn done(reason: DoneReason) -> RunOutcome {
        RunOutcome::Done {
            reason,
            num_turns: TURNS,
        }
    }

    fn usage(message: &str, stop_reason: Option<StopReason>) -> SessionEvent {
        SessionEvent::Usage {
            message: MessageId(message.into()),
            model: MODEL.into(),
            turn: spent(INPUT),
            totals: spent(INPUT),
            context_size: None,
            context_window: 0,
            stop_reason,
        }
    }

    fn commit(message: Message) -> SessionEvent {
        SessionEvent::MessageCommitted(CommittedMessage {
            id: MessageId(TURN.into()),
            message: message.into(),
        })
    }

    fn turn(text: &str) -> Vec<SessionEvent> {
        vec![
            usage(TURN, Some(StopReason::EndTurn)),
            commit(assistant(text)),
        ]
    }

    fn text_chunk(message: &str) -> SessionEvent {
        SessionEvent::MessageChunk {
            message: MessageId(message.into()),
            kind: ChunkKind::Text,
            delta: STREAMED.into(),
        }
    }

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
            ..Message::default()
        }
    }

    fn encode(events: impl IntoIterator<Item = SessionEvent>) -> Vec<Output> {
        encode_with(ClaudeStream::new(false, maki_tool_name), events)
    }

    fn sent(ids: &[&str]) -> ClaudeStream {
        let mut stream = ClaudeStream::new(false, maki_tool_name);
        for id in ids {
            stream.prompted(Ok(CommandAck::Queued { item: item(id) }));
        }
        stream
    }

    fn encode_with(
        mut stream: ClaudeStream,
        events: impl IntoIterator<Item = SessionEvent>,
    ) -> Vec<Output> {
        let view = SessionView::default();
        for event in events {
            stream.on_event(&view, &root(event));
        }
        stream.drain().collect()
    }

    #[test]
    fn what_plugins_show_is_no_output() {
        let flash = SessionEvent::Ui(UiEvent::Flash {
            to: None,
            text: STREAMED.into(),
        });
        assert!(encode([flash]).is_empty());
    }

    fn results(outputs: &[Output]) -> Vec<&RunResult> {
        outputs
            .iter()
            .filter_map(|output| match output {
                Output::Result(result) => Some(result),
                _ => None,
            })
            .collect()
    }

    fn only_result(outputs: &[Output]) -> &RunResult {
        let [result] = &results(outputs)[..] else {
            panic!("one run, one result");
        };
        result
    }

    fn assistant_texts(outputs: &[Output]) -> Vec<&Value> {
        outputs
            .iter()
            .filter_map(|output| match output {
                Output::Assistant { content, .. } => Some(&content[0]["text"]),
                _ => None,
            })
            .collect()
    }

    #[test_case(DoneReason::EndTurn, RESULT_SUCCESS ; "finished")]
    #[test_case(DoneReason::Cancelled, RESULT_ERROR_DURING_EXECUTION ; "cancelled")]
    #[test_case(DoneReason::Dropped, RESULT_ERROR_DURING_EXECUTION ; "dropped")]
    #[test_case(DoneReason::MaxBudget, RESULT_ERROR_MAX_BUDGET_USD ; "spent_budget")]
    #[test_case(DoneReason::MaxTurns, RESULT_ERROR_MAX_TURNS ; "out_of_turns")]
    fn a_run_result_names_why_it_ended(reason: DoneReason, subtype: &str) {
        let mut events = vec![prompted(&[])];
        events.extend(turn(ANSWER));
        events.push(ended(done(reason), INPUT));

        let outputs = encode(events);

        let result = only_result(&outputs);
        assert_eq!(result.subtype, subtype);
        assert_eq!(result.result, ANSWER);
        assert_eq!(result.num_turns, TURNS);
    }

    /// The compaction brings no text of its own, and what the model said
    /// before it still opens the answer. Text before a tool call does not.
    #[test]
    fn a_compaction_before_the_rest_keeps_the_start_of_the_answer() {
        let results = Message {
            content: vec![ContentBlock::tool_result(TOOL_CALL, "", false)],
            ..Message::default()
        };
        let compaction = |stage| SessionEvent::Compaction { stage };
        let mut events = vec![prompted(&[])];
        events.extend(turn(STREAMED));
        events.push(commit(results));
        events.extend(turn("the build "));
        events.push(compaction(CompactionStage::Started { auto: true }));
        events.push(SessionEvent::HistoryReset {
            keep_through: None,
            messages: Vec::new(),
        });
        events.push(compaction(CompactionStage::Done {
            context_size_before: 0,
            context_size_after: 0,
            context_window: 0,
            summary: SUMMARY.into(),
            duration_ms: 0,
            plugin: None,
        }));
        events.extend(turn("passed"));
        events.push(ended(done(DoneReason::EndTurn), INPUT));

        assert_eq!(only_result(&encode(events)).result, ANSWER);
    }

    /// History keeps a note for the model on the cut turn, which is no part
    /// of what it said.
    #[test_case(Cutter::User ; "by_the_user")]
    #[test_case(Cutter::Parent ; "by_a_plugin")]
    fn a_cut_turn_answers_with_what_streamed(cutter: Cutter) {
        let outputs = encode([
            prompted(&[]),
            text_chunk(TURN),
            usage(TURN, None),
            commit(assistant(&format!(
                "{STREAMED}\n\n{}",
                cutter.cut_reply_note()
            ))),
            ended(done(DoneReason::Cancelled), INPUT),
        ]);

        assert_eq!(assistant_texts(&outputs), [STREAMED]);
        let result = only_result(&outputs);
        assert_eq!(result.result, STREAMED);
        assert!(result.is_error());
    }

    #[test]
    fn the_empty_turn_marker_says_nothing() {
        let outputs = encode([
            prompted(&[]),
            usage(TURN, Some(StopReason::EndTurn)),
            commit(Message::empty_marker()),
            ended(done(DoneReason::EndTurn), INPUT),
        ]);

        assert_eq!(assistant_texts(&outputs), [""]);
        assert_eq!(only_result(&outputs).result, "");
    }

    #[test]
    fn a_dropped_message_answers_with_its_reason() {
        let outputs = encode([
            prompted(&[]),
            SessionEvent::Steered {
                kind: SteerKind::MessageDropped,
                text: DROPPED.into(),
                item: None,
            },
            ended(done(DoneReason::Dropped), 0),
        ]);

        let result = only_result(&outputs);
        assert!(result.is_error());
        assert_eq!(result.result, DROPPED);
    }

    /// Its summary is no assistant message and no answer, its failure ends
    /// nothing, and the next result carries its bill.
    #[test]
    fn a_plugin_compaction_answers_no_prompt() {
        let mut events = vec![started(RunCause::Compact { item: item(RUN) })];
        events.extend(turn(SUMMARY));
        events.push(ended(
            RunOutcome::Error(Failure {
                message: FAILED.into(),
                kind: FailureKind::Other,
            }),
            COMPACTION_INPUT,
        ));
        events.push(prompted(&[]));
        events.extend(turn(ANSWER));
        events.push(ended(done(DoneReason::EndTurn), INPUT));

        let outputs = encode(events);

        let shown: Vec<&str> = outputs
            .iter()
            .filter_map(|output| match output {
                Output::System { subtype, fields } => {
                    assert_eq!(fields["text"], FAILED, "{ONLY_THE_NOTICE}");
                    Some(*subtype)
                }
                Output::Assistant { content, .. } => {
                    assert_ne!(content[0]["text"], SUMMARY, "{ONLY_THE_NOTICE}");
                    None
                }
                _ => None,
            })
            .collect();
        assert_eq!(shown, [NOTICE_SUBTYPE], "{ONLY_THE_NOTICE}");
        let result = only_result(&outputs);
        assert_eq!(result.result, ANSWER);
        assert_eq!(result.totals.usage.input, INPUT + COMPACTION_INPUT);
    }

    #[test_case(SWITCH_FAILED, &[SWITCH_FAILED] ; "a_failed_switch")]
    #[test_case(DROPPED, &[] ; "any_other")]
    fn only_the_notice_of_a_failed_switch_goes_out(text: &str, expected: &[&str]) {
        let outputs = encode([SessionEvent::Notice { text: text.into() }]);

        let shown: Vec<&str> = outputs
            .iter()
            .filter_map(|output| match output {
                Output::System {
                    subtype: NOTICE_SUBTYPE,
                    fields,
                } => fields["text"].as_str(),
                _ => None,
            })
            .collect();
        assert_eq!(shown, expected);
    }

    #[test]
    fn a_compaction_the_frontend_sent_answers_it() {
        let outputs = encode_with(
            sent(&[RUNNING]),
            [
                started(RunCause::Compact {
                    item: item(RUNNING),
                }),
                ended(done(DoneReason::Compact), COMPACTION_INPUT),
            ],
        );

        let result = only_result(&outputs);
        assert_eq!(result.items, [item(RUNNING)]);
        assert_eq!(result.totals.usage.input, COMPACTION_INPUT);
    }

    /// A session a plugin opened by chat session id is no tool call's, so
    /// neither it, what it says nor its end shows. One under a call does.
    #[test_case(MONITOR, None, false ; "opened_by_chat_id")]
    #[test_case(MONITOR, Some(TOOL_CALL), true ; "opened_under_a_call")]
    fn only_a_calls_subagents_show(id: &str, parent_call: Option<&str>, shows: bool) {
        let origin = Origin {
            parent_tool_call: ToolCallId(id.into()),
            child: SessionId(id.into()),
            depth: 1,
        };
        let announced = |ended| SessionEvent::Subagent {
            origin: origin.clone(),
            name: PLUGIN.into(),
            prompt: None,
            model: None,
            parent_call: parent_call.map(|call| ToolCallId(call.into())),
            options: None,
            started_at: STARTED_AT,
            context_tokens: None,
            ended,
            plugin: Some(PLUGIN.into()),
        };
        let end = SubagentEnd {
            status: SubagentStatus::Done,
            summary: None,
            error: None,
            ended_at: None,
        };
        let said = turn(ANSWER).into_iter().map(|event| Sequenced {
            origin: Some(origin.clone()),
            ..root(event)
        });
        let mut stream = ClaudeStream::new(true, maki_tool_name);
        let mut view = SessionView::default();
        for event in [root(announced(None))]
            .into_iter()
            .chain(said)
            .chain([root(announced(Some(end)))])
        {
            view.apply(&event);
            stream.on_event(&view, &event);
        }
        assert_eq!(stream.drain().next().is_some(), shows);
    }

    /// An interrupt drops the queued prompt before the running one's run
    /// ends, and a refused prompt is settled at once, yet each answers after
    /// the prompts sent before it.
    #[test]
    fn results_keep_the_order_prompts_were_sent_in() {
        let mut stream = sent(&[RUNNING, QUEUED]);
        stream.prompted(Err(ApiError::Rejected {
            code: RejectCode::CommandUsage,
            message: USAGE_LINE.into(),
        }));
        let view = SessionView::default();
        for event in [
            prompted(&[RUNNING]),
            SessionEvent::ItemDropped {
                item: item(QUEUED),
                reason: DropReason::Cancelled,
            },
        ] {
            stream.on_event(&view, &root(event));
        }
        assert!(stream.drain().next().is_none(), "{IN_PROMPT_ORDER}");

        stream.on_event(&view, &root(ended(done(DoneReason::Cancelled), 0)));

        let outputs: Vec<Output> = stream.drain().collect();
        let answered: Vec<(&[QueueItemId], &str)> = results(&outputs)
            .into_iter()
            .map(|result| (&result.items[..], result.result.as_str()))
            .collect();
        assert_eq!(
            answered,
            [
                (&[item(RUNNING)][..], ""),
                (&[item(QUEUED)][..], ""),
                (&[][..], USAGE_LINE),
            ],
            "{IN_PROMPT_ORDER}"
        );
    }

    #[test]
    fn a_session_failure_answers_every_waiting_prompt() {
        let outputs = encode_with(
            sent(&[RUNNING]),
            [SessionEvent::SessionEnded {
                reason: EndReason::Failed,
                failure: Some(Failure {
                    message: FAILED.into(),
                    kind: FailureKind::Other,
                }),
                totals: SessionTotals::default(),
            }],
        );

        let result = only_result(&outputs);
        assert_eq!(result.items, [item(RUNNING)]);
        assert_eq!(result.result, FAILED);
    }

    /// Auto-compaction's summary streams inside the prompt's run and never
    /// commits, so the next turn must not run on in its message.
    #[test_case(SessionEvent::Compaction { stage: CompactionStage::Started { auto: true } } ; "compaction")]
    #[test_case(SessionEvent::HistoryReset { keep_through: None, messages: Vec::new() } ; "history_reset")]
    fn a_summary_closes_its_streamed_message(closer: SessionEvent) {
        let mut events = vec![
            prompted(&[]),
            text_chunk(TURN),
            usage(TURN, None),
            closer,
            text_chunk(NEXT_TURN),
        ];
        events.extend(turn(ANSWER));

        let outputs = encode_with(ClaudeStream::new(true, claude_tool_name), events);

        let bounds: Vec<&str> = outputs
            .iter()
            .filter_map(|output| match output {
                Output::Partial { event, .. } => event["type"].as_str(),
                _ => None,
            })
            .filter(|kind| [MESSAGE_START, MESSAGE_STOP].contains(kind))
            .collect();
        assert_eq!(
            bounds,
            [MESSAGE_START, MESSAGE_STOP, MESSAGE_START, MESSAGE_STOP]
        );
        assert_eq!(assistant_texts(&outputs), [ANSWER]);
    }

    #[test]
    fn a_tools_image_goes_out_without_its_call() {
        let committed = |tool_use_id: Option<&str>| {
            let image = ContentBlock::Image {
                source: ImageSource::new(ImageMediaType::Png, IMAGE_DATA.into()),
                tool_use_id: tool_use_id.map(str::to_owned),
            };
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(TOOL_CALL, ANSWER, false), image],
                ..Message::default()
            }
        };

        let outputs = encode([commit(committed(Some(TOOL_CALL)))]);

        let [Output::User { content, .. }] = &outputs[..] else {
            panic!("a tool result is one user message");
        };
        let unlinked = serde_json::to_value(committed(None).content).unwrap();
        assert_eq!(*content, unlinked, "{LINK_ON_THE_WIRE}");
    }

    /// The SDK names the turn's tool calls as Claude Code names its tools.
    #[test]
    fn a_turn_commits_as_one_assistant_message_with_its_usage() {
        let mut message = assistant(ANSWER);
        message.content.push(ContentBlock::ToolUse {
            id: TOOL_CALL.into(),
            name: MAKI_TOOL.into(),
            input: Value::Null,
            thought_signature: None,
            input_error: None,
        });

        let outputs = encode_with(
            ClaudeStream::new(false, claude_tool_name),
            [usage(TURN, Some(StopReason::ToolUse)), commit(message)],
        );

        let [
            Output::Assistant {
                content,
                model,
                usage,
                parent: None,
            },
        ] = &outputs[..]
        else {
            panic!("a turn is one assistant message");
        };
        assert_eq!(content[1]["name"], CLAUDE_TOOL);
        assert_eq!(model, model_id(MODEL));
        assert_eq!(usage.input, INPUT);
    }

    #[test_case("anthropic/claude-sonnet-4-5", "claude-sonnet-4-5" ; "provider_spec")]
    #[test_case("openrouter/anthropic/claude-3", "anthropic/claude-3" ; "id_with_a_separator")]
    #[test_case("bare", "bare" ; "bare_id")]
    fn model_id_drops_the_provider(spec: &str, expected: &str) {
        assert_eq!(model_id(spec), expected);
    }
}
