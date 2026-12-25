use std::ops::Not;
use std::path::PathBuf;
use std::slice;
use std::sync::Arc;

use maki_providers::{Message, StopReason as ProviderStopReason, TaskEnd as ProviderTaskEnd};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

use crate::ask::{Ask, AskResolver};
use crate::command::{DraftWriters, Image, Mode, PromptInput};
use crate::ids::{
    AskId, BtwId, MessageId, QueueItemId, RunId, Seq, SessionId, ShellId, SubscriptionId,
    ToolCallId,
};
use crate::open_enum::open_enum;
use crate::session::{SessionTotals, Subscriber};
use crate::ui::{Hint, Keymap, Segment, StyledLine, UiRequest};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sequenced {
    /// Within the subscription's `LogEpoch`. Events of a synthesized prefix
    /// carry the `seq` the prefix folds up to. A `SessionEvent::Ui`, which
    /// is never logged, carries the `seq` of the last logged event before
    /// it, so it is still a resume point and live logged `seq`s still rise.
    pub seq: Seq,
    /// Set on events of a descendant session, which share the root's `seq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// The subscription whose command caused the event, like the `Queue` a
    /// prompt changed or the `AskResolved` of an answer. `None` when the host
    /// acted on its own. A run counts as the host's doing even when a prompt
    /// started it, but it names its queue items, and each item names who sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<SubscriptionId>,
    pub event: SessionEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Origin {
    pub parent_tool_call: ToolCallId,
    pub child: SessionId,
    /// 1 for a child of the root.
    pub depth: u8,
}

/// A fact about the session. Folding the events in `seq` order gives every
/// piece of session state a client can observe. Running or idle follows from
/// `RunStarted`/`RunEnded`, waiting on a person from `Ask`/`AskResolved`, and
/// why a run stopped from its `RunOutcome`. `Ui` is the one exception: a
/// delivery to one stream, not a fact, so it is never logged or folded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SessionEvent {
    /// Every session of the tree, root or child, runs between a `RunStarted`
    /// and its `RunEnded`, both carrying the session's origin.
    RunStarted {
        run: RunId,
        cause: RunCause,
    },
    /// Exactly one per `RunStarted`. Calls of the session still pending or
    /// running end with it, as failed.
    RunEnded {
        run: RunId,
        outcome: RunOutcome,
        /// What this run spent, itself and everything it spawned. The
        /// session's running totals are `Usage::totals`.
        spent: SessionTotals,
    },
    /// Streamed text of the message the host will commit as `message`.
    MessageChunk {
        message: MessageId,
        kind: ChunkKind,
        delta: String,
    },
    /// A message the session's history gained, as history keeps it: a user
    /// prompt (merged or rewritten as the model saw it), an assistant turn,
    /// tool results, a cancel's tail and marker, an observation or a context
    /// update. The transcript is exactly the history.
    MessageCommitted(CommittedMessage),
    /// The call's whole current state, replacing the last one.
    ToolCall {
        call: ToolCall,
    },
    ToolBody {
        call: ToolCallId,
        body: ToolBodyPatch,
    },
    /// A change to the body of one piece of a moved call, `part` being its
    /// `ToolPart::id`. The first one for a part is a `Replace`. A piece the
    /// call's `parts` no longer lists has no body.
    PartBody {
        call: ToolCallId,
        part: String,
        body: ToolBodyPatch,
    },
    /// Whether `Command::Background` would move the call now.
    ToolMovable {
        call: ToolCallId,
        movable: bool,
    },
    Ask {
        id: AskId,
        ask: Ask,
    },
    /// Who answered is the envelope's `by` when `resolver` is `Answered`.
    AskResolved {
        id: AskId,
        resolver: AskResolver,
    },
    /// Drops the chunks streamed since the last commit, and fails the calls
    /// still pending or running, as `RunEnded` does.
    Retry {
        attempt: u32,
        delay_ms: u64,
        message: String,
    },
    /// A plugin changed the run in a way the transcript alone would not show,
    /// a queued item joined the run in flight, or a subagent read a message.
    Steered {
        kind: SteerKind,
        text: String,
        /// The queued item that joined the run in flight at a turn boundary
        /// (`SteerKind::Interrupted`). It leaves the queue and the open root
        /// run's cause names it from here on, so that run's `RunEnded` is
        /// its terminal fact, and no `Queue` restates it. `None` for a
        /// message a subagent read, which was never in the queue.
        item: Option<QueueItemId>,
    },
    /// The transcript line of an observation the loop accepted, like a
    /// background result.
    Observation {
        text: String,
        detail: Option<String>,
        /// `detail` is markdown.
        markdown: bool,
        /// Set when the line answers a background task.
        end: Option<TaskEnd>,
    },
    PromptProgress {
        processed: u32,
        total: u32,
        cache: u32,
    },
    /// The whole background list, replacing the last one.
    Background {
        tasks: Vec<BackgroundTask>,
    },
    /// The task that `call` opened was dropped from the task list and from
    /// storage (`Command::TaskForget`). Its subagent goes, the call keeps its
    /// row. It holds for good, so whatever still comes of the task or its
    /// subagent lists neither again.
    TaskForgotten {
        call: ToolCallId,
        /// Set when only this piece of the call went, by its `ToolPart::id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<String>,
    },
    /// The whole queue, replacing the last one.
    Queue {
        items: Vec<QueueItem>,
    },
    /// The item left the queue and will never run. Each queued item ends
    /// with exactly one terminal fact: this, or the `RunEnded` of the run
    /// that names it. It removes the item from the queue, so no `Queue`
    /// restates it.
    ItemDropped {
        item: QueueItemId,
        reason: DropReason,
    },
    /// What the assistant turn `message` spent. It comes before the turn's
    /// `MessageCommitted`, which reuses the id. A turn history does not keep,
    /// like a compaction's summary, never commits under it.
    Usage {
        message: MessageId,
        /// `provider/model`, the one that answered.
        model: String,
        turn: SessionTotals,
        /// The spend so far of the session the origin names, this turn
        /// included. The root's counts every descendant's too. The last
        /// `Usage` of a session wins and nothing has to be summed.
        totals: SessionTotals,
        context_size: Option<u32>,
        context_window: u32,
        /// Why the model stopped, as its provider said. `None` for a turn
        /// cut short, whose spend is the host's estimate, or a provider that
        /// did not say.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<StopReason>,
    },
    /// Something the host did that the transcript won't show.
    Notice {
        text: String,
    },
    /// The whole todo list, replacing the last one.
    Plan {
        entries: Vec<PlanEntry>,
    },
    /// The plan file the session keeps, replacing the last one. It outlives a
    /// switch to build mode. A `Config` in plan mode names the file too and
    /// leads, so none of these follows it. If that is another file than the
    /// session had, it counts as not shown.
    PlanFile {
        /// `None` once there is no plan, like after it was implemented.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        /// The user was shown the finished plan. Means nothing without `path`.
        #[serde(default, skip_serializing_if = "Not::not")]
        shown: bool,
        /// The text of the file as the last run in plan mode left it, since no
        /// client reads the host's disk. `None` when the host has none to show:
        /// it did not read the file, could not, or finds it too large.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },
    Config {
        config: SessionConfig,
    },
    /// The slash commands the session offers now, the host's and the
    /// plugins' in one catalog, replacing the last list.
    Commands {
        commands: Vec<CommandInfo>,
    },
    /// Every plugin binding, newest first, replacing the last list. A key a
    /// client matches here goes back as `UiEvent::Keybind`.
    Keymaps {
        keymaps: Vec<Keymap>,
    },
    /// The plugins' status hints and segments for this session, every-tab
    /// ones included, replacing the last ones.
    Hints {
        hints: Vec<Hint>,
        segments: Vec<Segment>,
    },
    Title {
        title: String,
    },
    /// The session's folder from here on, absolute. Until the first one that is
    /// `SessionInfo::cwd`. What moves with it is said at `Command::SetCwd`.
    Cwd {
        cwd: PathBuf,
    },
    /// The unsent text the session keeps, replacing the last one.
    Draft {
        text: String,
        /// As `Command::SetDraft` said it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        writers: Option<DraftWriters>,
    },
    /// The MCP servers of the session, replacing the last list.
    Mcp {
        servers: Vec<McpServer>,
        /// Which config files could not be read, for people. Their servers are
        /// not in the list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Btw {
        id: BtwId,
        update: BtwUpdate,
    },
    /// A command line a client ran (`Command::Shell`). It is no tool call: the
    /// end of a run and a `Retry` leave it running.
    Shell {
        id: ShellId,
        update: ShellUpdate,
    },
    /// What `Command::ReadQuota` found, replacing the last answer. It is the
    /// user's account, not the session's, and only as new as the last read.
    Quota {
        providers: Vec<ProviderQuota>,
    },
    /// What `Command::ReadPermissionRules` found, replacing the last answer. The
    /// host says it again when the rules change, once a client asked.
    PermissionRules(PermissionRules),
    /// The subscriptions attached now, replacing the last list. It names the
    /// `by` of later events, and asks are routed by it (decision 5).
    Clients {
        clients: Vec<AttachedClient>,
    },
    /// The models the session can switch to, replacing the last list. It grows
    /// while the host still asks providers for theirs.
    Models {
        models: Vec<ModelInfo>,
    },
    /// The frame's tool set. Sent as a frame starts and fixed until the next
    /// one (decision 6).
    Tools {
        tools: Vec<ToolInfo>,
    },
    /// The subagent's whole current state, replacing the last one.
    Subagent {
        origin: Origin,
        name: String,
        prompt: Option<String>,
        model: Option<String>,
        /// The call it runs under when that is not its own `task` call, like
        /// the `batch` it is a part of. Once that call moves, `/tasks` lists
        /// the subagent under it.
        parent_call: Option<ToolCallId>,
        /// What it runs with. `None` reads as the parent's settings.
        options: Option<SubagentOptions>,
        /// Epoch milliseconds.
        started_at: u64,
        context_tokens: Option<u32>,
        ended: Option<SubagentEnd>,
        /// The plugin that opened it, its owner once the call it runs under
        /// has a `moved_at`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin: Option<String>,
    },
    Compaction {
        stage: CompactionStage,
    },
    /// The transcript becomes the committed messages up to and including
    /// `keep_through` (none when `None`), followed by `messages`. Chunks in
    /// flight are dropped. A rewind cuts and sends no messages. A compaction
    /// keeps none and sends the summary. A fork or replace sends what it
    /// needs. A `keep_through` the client never saw means its view drifted,
    /// so it subscribes again with no resume point. The settled calls the new
    /// transcript no longer names go with it, see `ThreadView::calls`.
    HistoryReset {
        keep_through: Option<MessageId>,
        messages: Vec<CommittedMessage>,
    },
    /// Everything before this was replay or prefix, everything after is live.
    /// Its `seq` is the last one the catch-up covered, so it is a resume point.
    ReplayComplete,
    /// Always the last event.
    SessionEnded {
        reason: EndReason,
        /// Set when `reason` is `Failed`.
        failure: Option<Failure>,
        totals: SessionTotals,
    },
    /// Plugin UI for this subscriber alone: the client whose command caused
    /// it, or every attached one for UI nobody caused, each only if its
    /// `UiSupport` renders it. Never logged, so no catch-up or resume
    /// repeats it, and `SessionView` ignores it. What a reconnecting client
    /// must get back is fold state instead (`Keymaps`, `Hints`,
    /// `Commands`). `by` is always `None`.
    Ui {
        request: UiRequest,
    },
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunCause {
    /// The queue items this run answers, oldest first. Its asks follow the
    /// attendance of the first item's sender (decision 5). Empty for a run
    /// no queue item started, like a subagent's, which its parent prompted.
    Prompt { items: Vec<QueueItemId> },
    /// A queued compaction. A plugin's request is an item with no sender.
    Compact { item: QueueItemId },
    /// Background work finished and woke the session. Its asks follow the
    /// session default. The first item that joins it (`Steered`) makes it a
    /// `Prompt` of that item, and its asks go on as they did.
    Wake,
    #[serde(skip)]
    Unknown(Value),
}

impl RunCause {
    pub fn items(&self) -> &[QueueItemId] {
        match self {
            Self::Prompt { items } => items,
            Self::Compact { item } => slice::from_ref(item),
            Self::Wake | Self::Unknown(_) => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunOutcome {
    Done {
        reason: DoneReason,
        num_turns: u32,
    },
    Error(Failure),
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum DoneReason {
    EndTurn,
    MaxTokens,
    MaxTurns,
    MaxBudget,
    Cancelled,
    Compact,
    /// Nothing new reached the model.
    Dropped,
    #[serde(skip)]
    Unknown(Value),
}

/// Why a model ended one turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    #[serde(skip)]
    Unknown(Value),
}

impl From<ProviderStopReason> for StopReason {
    fn from(reason: ProviderStopReason) -> Self {
        match reason {
            ProviderStopReason::EndTurn => Self::EndTurn,
            ProviderStopReason::ToolUse => Self::ToolUse,
            ProviderStopReason::MaxTokens => Self::MaxTokens,
            // No variant yet, so it goes by its name like any new tag.
            ProviderStopReason::Refusal => Self::Unknown(reason.to_string().into()),
        }
    }
}

/// Why a queued item left the queue without running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum DropReason {
    /// `CancelTarget::Item` or `CancelTarget::All`.
    Cancelled,
    /// `Command::QueueRemove`.
    Removed,
    /// The session ended before the item's turn came.
    SessionEnded,
    /// The host could not run it, like a slash command no longer offered.
    Failed { message: String },
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ChunkKind {
    Text,
    Thinking,
    /// A note the model wrote to the user between tool calls.
    Progress,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommittedMessage {
    /// The authoritative id. `message.message_id` holds the same one, since
    /// history stores it there (decision 17), but `Message` serde is not
    /// ours to change, so read this.
    pub id: MessageId,
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub tool: String,
    pub status: ToolStatus,
    /// What the call is about, plain.
    pub summary: Option<String>,
    pub raw_input: Option<Value>,
    /// The notes beside the header in one string: what the call started
    /// with, then what its result says, like `120s timeout · 12 lines`. A
    /// moved call has no deadline, so it loses its timeout.
    pub annotation: Option<String>,
    /// The plugin whose `permission.prompt` layer allowed the call unasked.
    /// A call that runs others can have several, each once, joined with
    /// ` · ` like `annotation`.
    pub allowed_by: Option<String>,
    pub written_path: Option<PathBuf>,
    /// It moved to the background and still runs there. `moved_at` tells a
    /// moved call that ended from one that never moved.
    pub backgrounded: bool,
    /// The pieces of a moved call, like the `bash` children of a `batch`.
    pub parts: Vec<ToolPart>,
    /// Set once the call ended. One output can be megabytes, so the log, the
    /// folds and the subscribers of a process share it.
    pub output: Option<Arc<ToolOutput>>,
    /// `summary` as the tool styled it, for a tool that did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<StyledLine>,
    /// How long the call ran until its result, or until it moved to the
    /// background. A moved call's final result leaves it as it was. The wait
    /// for a permission answer counts too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// When the call moved to the background, in epoch milliseconds. Stays
    /// once set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_at: Option<u64>,
    /// When a moved call ended, in epoch milliseconds. `None` for a call that
    /// never moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// What the model read, less `instructions`, so a frontend that knows no
    /// `content` still shows the result.
    pub text: String,
    /// A richer form of `text`, when the tool has one.
    pub content: Option<ToolContent>,
    /// Instruction files the call loaded beside a text output, which the
    /// model read after `text`. `ToolContent::ReadCode` carries its own, and
    /// there `text` holds them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instructions: Vec<InstructionFile>,
    /// The images beside the text of a moved call's final result, which no
    /// committed message carries. Any other call's are in the message that
    /// commits its result, each naming the call in its `tool_use_id`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
}

/// What a frontend renders and saves in place of `ToolOutput::text`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ToolContent {
    Diff {
        path: PathBuf,
        /// `None` when the call created the file.
        old_text: Option<String>,
        new_text: String,
        /// The tool's own line about the edit.
        summary: String,
    },
    ReadCode {
        path: PathBuf,
        /// 1-based, of `lines[0]`.
        start_line: u32,
        lines: Vec<String>,
        total_lines: u32,
        /// Instruction files the read loaded beside the file.
        instructions: Vec<InstructionFile>,
    },
    WriteCode {
        path: PathBuf,
        byte_count: u64,
        lines: Vec<String>,
    },
    TodoList {
        entries: Vec<PlanEntry>,
    },
    GrepResult {
        files: Vec<GrepFile>,
    },
    /// `ToolOutput::text` is its caption.
    Image {
        image: Image,
    },
    /// `ToolOutput::text` is markdown.
    Markdown,
    Instructions {
        files: Vec<InstructionFile>,
    },
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrepFile {
    pub path: PathBuf,
    /// Runs of adjacent lines, each with its context.
    pub groups: Vec<Vec<GrepLine>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrepLine {
    /// 1-based.
    pub line: u32,
    pub text: String,
    /// Context lines are not.
    pub is_match: bool,
    /// `text` lost its end to the line limit.
    pub cut: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolPart {
    /// Stable across reports.
    pub id: String,
    pub name: String,
    pub tool: String,
    pub status: ToolStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    Running,
    Done,
    Error,
    Cancelled,
    #[serde(skip)]
    Unknown(Value),
}

/// A change to a call's rendered body, the ops of the agent's live tool
/// buffer. Lines name theme styles, never resolved colors, and carry no
/// width: each client wraps them for its own screen, and lays out what
/// [`StyledLine::layout`] asks for (decision 34).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ToolBodyPatch {
    /// Lines after the body's last one.
    Append { lines: Vec<StyledLine> },
    /// The whole body. Its first `head` lines say what the call is about,
    /// like the command above a bash output, and are all a call moved to
    /// the background keeps in its row.
    Replace { head: u32, lines: Vec<StyledLine> },
    /// Lines `start..end` of the body as it was, 0-based, make way for
    /// `lines`. `head` is the one of the body this leaves, counted as in
    /// `Replace`, so an empty range with no lines changes the head alone.
    /// [`splice_lines`] says what a range that does not fit does.
    Splice {
        head: u32,
        start: u32,
        end: u32,
        lines: Vec<StyledLine>,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// Puts `lines` in place of `start..end` of `body`. What lies past the end of
/// `body` is left out of the range, and so is a `start` past `end`. A client
/// that missed a patch thus shows the new lines in a wrong place, until the next
/// `Replace` or the prefix of a resume brings the whole body.
pub fn splice_lines<L>(
    body: &mut Vec<L>,
    start: u32,
    end: u32,
    lines: impl IntoIterator<Item = L>,
) {
    let end = (end as usize).min(body.len());
    let start = (start as usize).min(end);
    body.splice(start..end, lines);
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SteerKind {
    MessageRewritten,
    MessageDropped,
    /// `agent.stop` kept the run going after the model ended its turn.
    Continued,
    /// `agent.compact.before` deferred an automatic compaction.
    CompactDeferred,
    CompactContinued,
    /// A prompt queued behind the run reached the model at a turn
    /// boundary, so the run answers it. Under a subagent's origin, a message
    /// that subagent read. `text` is the prompt.
    Interrupted,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub call: ToolCallId,
    pub tool: String,
    pub name: String,
    pub status: ToolStatus,
    /// Epoch milliseconds when the call moved.
    pub started_at: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: QueueItemId,
    /// The subscription that queued it, `None` when the host did.
    pub by: Option<SubscriptionId>,
    pub work: QueuedWork,
    /// Sent as `Command::Steer`: it queues ahead of every other prompt and
    /// joins the run in flight whatever its mode.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub steer: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum QueuedWork {
    /// Runs under the mode and workflow it was queued under, and only
    /// shares a run with items that agree on both.
    Prompt {
        input: PromptInput,
        mode: Mode,
        workflow: bool,
        /// The command the host read the text as when it queued it, by the
        /// name it was typed with. If the session no longer offers it at
        /// the item's turn, the item drops as failed instead of reaching
        /// the model as a bare command line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
    },
    Compact {
        instructions: Option<String>,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// How a background task ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TaskEnd {
    Finished,
    Failed,
    /// Stopped by the user or `task_stop`.
    Cancelled,
    Lost,
    #[serde(skip)]
    Unknown(Value),
}

impl From<ProviderTaskEnd> for TaskEnd {
    fn from(end: ProviderTaskEnd) -> Self {
        match end {
            ProviderTaskEnd::Finished => Self::Finished,
            ProviderTaskEnd::Failed => Self::Failed,
            ProviderTaskEnd::Cancelled => Self::Cancelled,
            ProviderTaskEnd::Lost => Self::Lost,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: PlanStatus,
    pub priority: PlanPriority,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PlanPriority {
    High,
    Medium,
    Low,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionConfig {
    /// `provider/model`.
    pub model: String,
    pub mode: Mode,
    /// Spelled as the `thinking` setting is, `None` while the session leaves
    /// it to the model's default.
    pub thinking: Option<String>,
    pub fast: bool,
    pub yolo: bool,
    pub workflow: bool,
    /// The session's cap on the model's context window, `None` for none.
    pub context_window: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachedClient {
    pub subscription: SubscriptionId,
    pub subscriber: Subscriber,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// `provider/model`.
    pub spec: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
}

/// One slash command, by the name it is typed with after the `/`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
    /// What its arguments look like, for a host command that takes any.
    pub hint: Option<String>,
    /// The plugin whose handler runs it for its sender, so the UI it makes
    /// goes to that client. `None` for the host's own commands, which
    /// expand into a prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// How many arguments a plugin command's handler takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_args: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub status: McpStatus,
    /// How maki reaches it, to show: `stdio` or `http`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum McpStatus {
    Connecting,
    Connected {
        tools: u32,
        #[serde(default)]
        prompts: u32,
    },
    Failed {
        error: String,
    },
    Disabled,
    /// It waits for a login on the host, like `maki mcp auth <name>`.
    NeedsAuth,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum BtwUpdate {
    Asked {
        question: String,
    },
    Chunk {
        kind: ChunkKind,
        delta: String,
    },
    Done,
    Failed {
        message: String,
    },
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ShellUpdate {
    Started {
        command: String,
        #[serde(default, skip_serializing_if = "Not::not")]
        hide_from_model: bool,
        /// The last message the session had committed, so a client that joins
        /// later draws the command where it ran. `None` before the first one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<MessageId>,
    },
    /// What it printed since the last one. The host keeps no more of it than of
    /// a tool's output.
    Output { delta: String },
    /// Its last update.
    Ended(ShellEnd),
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShellEnd {
    /// `Done`, `Error` or `Cancelled`.
    pub status: ToolStatus,
    /// What the output does not say, like an exit code or a time limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderQuota {
    /// As in `provider/model`.
    pub provider: String,
    pub state: QuotaState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum QuotaState {
    /// The host asked and has no answer yet.
    Loading,
    Ready {
        /// What the provider calls the user's subscription.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<String>,
        limits: Vec<QuotaLimit>,
        /// What each model cost in the current UTC day, over all of the
        /// account's use, from a provider that says so.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models_today: Vec<ModelSpend>,
    },
    /// The provider has no way to ask.
    Unsupported,
    Failed {
        message: String,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// One window of a quota, like five hours or a week.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaLimit {
    /// The provider's name for it.
    pub label: String,
    /// How much is used, 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percentage: Option<u32>,
    /// Epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<u64>,
    /// Whatever else the provider says, like `$2.33 spent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpend {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// As the provider counts, which may be more than the two together.
    pub total_tokens: u64,
    /// Millionths of a dollar.
    pub spend_microdollars: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRules {
    pub rules: Vec<PermissionRule>,
    /// The folder is not trusted, so the host does not write its file.
    pub project_read_only: bool,
    /// Why the files could not be read. Then `rules` has the session's alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub layer: RuleLayer,
    /// Spelled as in config, like `bash` or `github.*`.
    pub tool: String,
    /// `None` covers every use of the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub effect: RuleEffect,
}

/// Where a rule is kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RuleLayer {
    Session,
    /// The project's permissions file.
    Project,
    /// The user's.
    Global,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RuleEffect {
    Allow,
    Deny,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentOptions {
    /// Spelled as the `thinking` setting is.
    pub thinking: String,
    pub fast: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentEnd {
    pub status: SubagentStatus,
    pub summary: Option<String>,
    /// Epoch milliseconds, never before its `started_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SubagentStatus {
    Done,
    Error,
    Cancelled,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum CompactionStage {
    Started {
        auto: bool,
    },
    Done {
        context_size_before: u32,
        context_size_after: u32,
        context_window: u32,
        summary: String,
        duration_ms: u64,
        /// The plugin whose `agent.compact` layer wrote it, `None` for maki's own.
        plugin: Option<String>,
    },
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum EndReason {
    /// `SessionApi::close`.
    Closed,
    /// Input ended and nothing was left to wait for.
    Completed,
    Deleted,
    /// The host is exiting.
    Shutdown,
    /// Another host took the session over.
    Replaced,
    /// An error no run could carry, like a provider that never connected.
    Failed,
    #[serde(skip)]
    Unknown(Value),
}

/// Why a run or a session failed. `RunOutcome::Error` and
/// `SessionEnded::failure` share it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub message: String,
    pub kind: FailureKind,
}

/// What a client can do about a failure. Only what the agent tells apart
/// today, so a new kind is a variant an older client reads as `Unknown`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum FailureKind {
    /// The provider rejected the credentials, so a re-login fixes it.
    Auth,
    /// Anything else. `Failure::message` says what.
    Other,
    #[serde(skip)]
    Unknown(Value),
}

open_enum!(
    SessionEvent,
    RunCause,
    RunOutcome,
    DoneReason,
    StopReason,
    DropReason,
    ChunkKind,
    ToolStatus,
    ToolContent,
    ToolBodyPatch,
    SteerKind,
    QueuedWork,
    TaskEnd,
    McpStatus,
    BtwUpdate,
    ShellUpdate,
    QuotaState,
    RuleLayer,
    RuleEffect,
    PlanStatus,
    PlanPriority,
    SubagentStatus,
    CompactionStage,
    EndReason,
    FailureKind
);
