use std::ops::Not;
use std::path::PathBuf;
use std::slice;
use std::sync::Arc;

use maki_agent::{SnapshotLine, ToolOutput};
use maki_providers::{Message, StopReason as ProviderStopReason, TaskEnd as ProviderTaskEnd};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ask::{Ask, AskResolver};
use crate::command::{DraftWriters, Mode, PromptInput};
use crate::ids::{
    AskId, BtwId, MessageId, QueueItemId, RunId, Seq, SessionId, ShellId, SubscriptionId,
    ToolCallId,
};
use crate::session::{SessionTotals, Subscriber};
use crate::ui::UiEvent;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sequenced {
    /// Within the subscription's `LogEpoch`. Events of a synthesized prefix
    /// carry the `seq` the prefix folds up to.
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
/// why a run stopped from its `RunOutcome`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
        /// (`SteerKind::Interrupted`). The open root run's cause names it from
        /// here on, so that run's `RunEnded` is its terminal fact. It leaves the
        /// queue with its message, see `Queue`. `None` for a message a subagent
        /// read, which was never in the queue.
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
        /// A result waits and will start a run by itself (`RunCause::Wake`). The
        /// event that takes a task off the list says so, and one ahead of the
        /// `RunEnded` of a run that left a result unread. So a client that goes by
        /// it never takes the session for idle in between. The next `RunStarted` of
        /// the root clears it, and a rewind that takes the result away says `false`.
        /// Also set for a compaction a plugin asked for. Never where results wait for a
        /// prompt.
        #[serde(default, skip_serializing_if = "Not::not")]
        wakes: bool,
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
    /// The whole queue, replacing the last one. An item stays in it until the
    /// `MessageCommitted` of its id, the `RunEnded` of the run that names it or
    /// its `ItemDropped`, and no `Queue` restates that.
    Queue {
        items: Vec<QueueItem>,
    },
    /// The item left the queue and will never run. Each queued item ends
    /// with exactly one terminal fact: this, or the `RunEnded` of the run
    /// that names it.
    ItemDropped {
        item: QueueItemId,
        reason: DropReason,
    },
    /// What waits for the subagent its origin names, oldest first, replacing the last list. One
    /// it reads comes as a `Steered` too. It never reads what is left as it ends.
    Inbox {
        messages: Vec<Unread>,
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
    /// What the session spent on each model since it began, subagents included, replacing
    /// the last list. Its rows add up to all of it, also right after a turn of a subagent,
    /// which the root's `Usage` counts only with its own next one. It follows each turn.
    Spend {
        models: Vec<SpentOn>,
    },
    /// Something the host did that the transcript won't show.
    Notice {
        text: String,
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
    },
    /// Whether the user is asked about the finished plan, replacing the last word of it.
    /// Another `PlanFile`, or none, takes the offer along.
    PlanOffer {
        offer: PlanOffer,
    },
    Config {
        config: SessionConfig,
    },
    /// The slash commands the session offers now, replacing the last list.
    Commands {
        commands: Vec<CommandInfo>,
    },
    Title {
        title: String,
    },
    /// The session's folder from here on, absolute. Until the first one that is
    /// `SessionInfo::cwd`. What moves with it is said at `Command::SetCwd`.
    Cwd {
        cwd: PathBuf,
    },
    /// Where the session works, for people, replacing the last one. The host tells it as
    /// the session opens, with a `Cwd`, and when git has something else checked out.
    Location(Location),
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
    /// The rules `Command::ReadPermissionRules` asked for, replacing the last answer. The
    /// host says it again when the rules change, once a client asked.
    PermissionRules(PermissionRules),
    /// The subscriptions attached now, replacing the last list. It names the
    /// `by` of later events, and which asks somebody can show (decision 5).
    Clients {
        clients: Vec<AttachedClient>,
    },
    /// The models the session can switch to, replacing the last list. It grows
    /// while the host still asks providers for theirs.
    Models(ModelList),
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
    /// What a plugin shows: its windows and its flashes. It is no work of the
    /// session, so it leaves the age and the state of the session as they are,
    /// and is in no session file.
    Ui(UiEvent),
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunCause {
    /// The queue items this run answers, oldest first. Empty for a run no
    /// queue item started, like a subagent's, which its parent prompted.
    Prompt { items: Vec<QueueItemId> },
    /// A queued compaction. A plugin's request is an item with no sender.
    Compact { item: QueueItemId },
    /// Background work finished and woke the session. The first item that joins
    /// it (`Steered`) makes it a `Prompt` of that item.
    Wake,
}

impl RunCause {
    pub fn items(&self) -> &[QueueItemId] {
        match self {
            Self::Prompt { items } => items,
            Self::Compact { item } => slice::from_ref(item),
            Self::Wake => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunOutcome {
    Done { reason: DoneReason, num_turns: u32 },
    Error(Failure),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoneReason {
    EndTurn,
    MaxTokens,
    MaxTurns,
    MaxBudget,
    Cancelled,
    Compact,
    /// Nothing new reached the model.
    Dropped,
}

/// See `SessionEvent::PlanOffer`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanOffer {
    /// Nobody is asked.
    #[default]
    Closed,
    /// A run in plan mode is over and left nothing to run, so the host reads the file. It
    /// says so ahead of the `RunEnded` and says what came of it within seconds. Until then
    /// the session is not done.
    Reading,
    /// Every client asks its user, and the first answer counts (`Command::Plan`).
    Open {
        /// What is in the file, whole.
        text: String,
    },
}

/// Why a model ended one turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    /// The provider declined to answer. What it streamed is void.
    Refusal,
}

impl From<ProviderStopReason> for StopReason {
    fn from(reason: ProviderStopReason) -> Self {
        match reason {
            ProviderStopReason::EndTurn => Self::EndTurn,
            ProviderStopReason::ToolUse => Self::ToolUse,
            ProviderStopReason::MaxTokens => Self::MaxTokens,
            ProviderStopReason::Refusal => Self::Refusal,
        }
    }
}

/// Why a queued item left the queue without running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DropReason {
    /// `CancelTarget::Item` or `CancelTarget::All`.
    Cancelled,
    /// `Command::QueueRemove`.
    Removed,
    /// The session ended before the item's turn came.
    SessionEnded,
    /// The host could not run it, like a slash command no longer offered.
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkKind {
    Text,
    Thinking,
    /// A note the model wrote to the user between tool calls.
    Progress,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommittedMessage {
    /// The authoritative id. `message.message_id` holds the same one, since
    /// history stores it there (decision 17), but `Message` serde is not
    /// ours to change, so read this.
    pub id: MessageId,
    /// Shared, since every fold of a process keeps it.
    pub message: Arc<Message>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub tool: String,
    pub status: ToolStatus,
    /// What the call is about, plain.
    pub summary: Option<String>,
    /// Shared like `output`, as a written file is in here whole.
    pub raw_input: Option<Arc<Value>>,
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
    /// Set once the call ended. One output can be megabytes, so the session, the
    /// log, the folds and the subscribers of a process share it. It lacks what a
    /// client has no use for, like the state of a plugin, and the images beside a
    /// text, which the message that commits the result has, each naming the call
    /// in its `tool_use_id`. No message has those of a moved call's final result,
    /// so they are here.
    pub output: Option<Arc<ToolOutput>>,
    /// `summary` as the tool styled it, for a tool that did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<SnapshotLine>,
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
pub struct ToolPart {
    /// Stable across reports.
    pub id: String,
    pub name: String,
    pub tool: String,
    pub status: ToolStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    Running,
    Done,
    Error,
    Cancelled,
    /// It moved to the background, and what ran it died before it had a result.
    Lost,
}

/// A change to a call's rendered body, the ops of the agent's live tool
/// buffer. Lines name theme styles, never resolved colors, and carry no
/// width: each client wraps them for its own screen, and lays out what
/// [`SnapshotLine::layout`] asks for (decision 34).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolBodyPatch {
    /// Lines after the body's last one.
    Append { lines: Vec<SnapshotLine> },
    /// The whole body. Its first `head` lines say what the call is about,
    /// like the command above a bash output, and are all a call moved to
    /// the background keeps in its row.
    Replace { head: u32, lines: Vec<SnapshotLine> },
    /// Lines `start..end` of the body as it was, 0-based, make way for
    /// `lines`. `head` is the one of the body this leaves, counted as in
    /// `Replace`, so an empty range with no lines changes the head alone.
    /// [`splice_lines`] says what a range that does not fit does.
    Splice {
        head: u32,
        start: u32,
        end: u32,
        lines: Vec<SnapshotLine>,
    },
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// A message that waits for a subagent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Unread {
    /// The key of its `Command::SubagentSend`, or one of the host for a plugin's.
    pub id: QueueItemId,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
}

/// How a background task ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskEnd {
    Finished,
    Failed,
    /// Stopped by the user or `task_stop`.
    Cancelled,
    Lost,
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
pub struct SessionConfig {
    /// `provider/model`.
    pub model: String,
    pub mode: Mode,
    /// Spelled as the `thinking` setting is, `None` while the session leaves
    /// it to the model's default.
    pub thinking: Option<String>,
    /// Somebody picked that level. Any other follows the config of the host as the model
    /// changes, so a client that opens another session on these settings leaves it out.
    pub thinking_picked: bool,
    pub fast: bool,
    pub yolo: bool,
    pub workflow: bool,
    /// The session's cap on the model's context window, `None` for none.
    pub context_window: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpentOn {
    /// `provider/model`.
    pub model: String,
    pub spent: SessionTotals,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachedClient {
    pub subscription: SubscriptionId,
    pub subscriber: Subscriber,
}

/// The models a host offers, and how asking its providers for them went.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelList {
    pub models: Vec<ModelInfo>,
    /// Those that answered, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ModelProvider>,
    /// Some have yet to answer. Until one does, what it said last stands.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub is_loading: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProvider {
    /// As in `provider/model`.
    pub provider: String,
    /// What the host calls it, if not `provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    pub state: ProviderState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderState {
    /// It named its models, so one that is not in the list is gone.
    Live,
    /// The host has no key for it.
    NoKey,
    /// It did not list its models. Those in the list are what the host knows by itself.
    Offline { reason: String },
}

/// What a host offers of a model, by its own catalog and settings. A fact it leaves out
/// it does not know yet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// `provider/model`.
    pub spec: String,
    /// What the host calls the provider, if not by the name in `spec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    /// In tokens, under no cap of a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// The thinking levels to pick from, cheapest first. Empty if it does not think,
    /// and without `off` if it always does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    /// Whether it reads images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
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
    /// What its arguments look like, if it takes any. A plugin does not say.
    pub hint: Option<String>,
    /// How many words it takes behind its name. A line with more is a prompt
    /// for the model that begins with the name. Absent is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_args: Option<u32>,
    /// A plugin of the host runs it, for the client that sends it as
    /// `UiInput::Run`. A client that shows no windows leaves it out.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub plugin: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub status: McpStatus,
    /// How maki reaches it, to show: `stdio` or `http`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BtwUpdate {
    Asked { question: String },
    Chunk { kind: ChunkKind, delta: String },
    Done,
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    /// What the host calls it, if not `provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    pub state: QuotaState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    /// Why a file cannot be read now. `rules` has what it said before, which still counts.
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleLayer {
    Session,
    /// The project's permissions file.
    Project,
    /// The user's.
    Global,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    Allow,
    Deny,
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
    /// Why it did not get done, if anybody said. `summary` can go on with a partial answer,
    /// which its transcript has already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Epoch milliseconds, never before its `started_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Done,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// `SessionApi::close`.
    Closed,
    /// Input ended and nothing was left to wait for.
    Completed,
    Deleted,
    /// The host is exiting.
    Shutdown,
    /// An error no run could carry, like a provider that never connected.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Location {
    /// The folder, with `~` for the home of the host's user. To show, not to open.
    pub folder: String,
    /// The branch, or the start of the commit id when none is checked out. `None` outside
    /// of a git repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Why a run or a session failed. `RunOutcome::Error` and
/// `SessionEnded::failure` share it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub message: String,
    pub kind: FailureKind,
}

/// What a client can do about a failure. Only what the agent tells apart
/// today.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// The provider rejected the credentials, so a re-login fixes it.
    Auth,
    /// Anything else. `Failure::message` says what.
    Other,
}
