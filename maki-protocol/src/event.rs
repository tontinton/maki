use std::path::PathBuf;

use maki_providers::{Message, TaskEnd as ProviderTaskEnd};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

use crate::ask::{Ask, AskResolver};
use crate::command::{Mode, PromptInput};
use crate::ids::{
    AskId, BtwId, MessageId, QueueItemId, RunId, Seq, SessionId, SubscriptionId, ToolCallId,
};
use crate::open_enum::open_enum;
use crate::session::{SessionTotals, Subscriber};
use crate::ui::UiRequest;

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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SessionEvent {
    RunStarted {
        run: RunId,
        cause: RunCause,
    },
    /// Exactly one per `RunStarted`.
    RunEnded {
        run: RunId,
        outcome: RunOutcome,
        /// What the run spent.
        totals: SessionTotals,
    },
    /// Streamed text of the message the host will commit as `message`.
    MessageChunk {
        message: MessageId,
        kind: ChunkKind,
        delta: String,
    },
    /// A message as the transcript keeps it: a user prompt (merged or
    /// rewritten as the model saw it), an assistant turn, tool results, an
    /// observation or a compaction summary.
    MessageCommitted(CommittedMessage),
    /// The call's whole current state, replacing the last one.
    ToolCall {
        call: ToolCall,
    },
    ToolBody {
        call: ToolCallId,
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
    AskResolved {
        id: AskId,
        by: AskResolver,
    },
    /// Drops the chunks streamed since the last commit.
    Retry {
        attempt: u32,
        delay_ms: u64,
        message: String,
    },
    /// A plugin changed the run in a way the transcript alone would not show.
    Steered {
        kind: SteerKind,
        text: String,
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
    /// The whole queue, replacing the last one.
    Queue {
        items: Vec<QueueItem>,
    },
    /// What the assistant turn `message` spent, right after its
    /// `MessageCommitted`.
    Usage {
        message: MessageId,
        /// `provider/model`, the one that answered.
        model: String,
        turn: SessionTotals,
        /// The session's spend so far, this turn included, so the last
        /// `Usage` wins and nothing has to be summed.
        totals: SessionTotals,
        context_size: Option<u32>,
        context_window: u32,
    },
    /// Something the host did that the transcript won't show.
    Notice {
        text: String,
    },
    /// The whole todo list, replacing the last one.
    Plan {
        entries: Vec<PlanEntry>,
    },
    Config {
        config: SessionConfig,
    },
    /// The slash commands the session offers now.
    Commands {
        commands: Vec<CommandInfo>,
    },
    Title {
        title: String,
    },
    Draft {
        text: String,
    },
    Mcp {
        servers: Vec<McpServer>,
    },
    Btw {
        id: BtwId,
        update: BtwUpdate,
    },
    /// The subscriptions attached now, replacing the last list. It names the
    /// `by` of later events, and asks are routed by it (decision 5).
    Clients {
        clients: Vec<AttachedClient>,
    },
    /// The models the session can switch to, replacing the last list.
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
        /// Epoch milliseconds.
        started_at: u64,
        context_tokens: Option<u32>,
        ended: Option<SubagentEnd>,
    },
    Compaction {
        stage: CompactionStage,
    },
    /// The transcript becomes the committed messages up to and including
    /// `keep_through` (none when `None`), followed by `messages`. Chunks in
    /// flight are dropped. A rewind cuts and sends no messages. A compaction
    /// keeps none and sends the summary. A fork or replace sends what it
    /// needs. A `keep_through` the client never saw means its view drifted,
    /// so it subscribes again with no resume point.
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
        totals: SessionTotals,
    },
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
    /// attendance of the first item's sender (decision 5).
    Prompt { items: Vec<QueueItemId> },
    /// A queued compaction. A plugin's request is an item with no sender.
    Compact { item: QueueItemId },
    /// Background work finished and woke the session. Its asks follow the
    /// session default.
    Wake,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RunOutcome {
    Done {
        reason: DoneReason,
        num_turns: u32,
    },
    Error {
        message: String,
        /// The provider rejected the credentials, so a re-login fixes it.
        auth: bool,
    },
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
    pub id: MessageId,
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub tool: String,
    pub status: ToolStatus,
    pub summary: Option<String>,
    pub raw_input: Option<Value>,
    pub annotation: Option<String>,
    /// The plugin whose `permission.prompt` layer allowed the call unasked.
    pub allowed_by: Option<String>,
    pub written_path: Option<PathBuf>,
    pub backgrounded: bool,
    /// The pieces of a moved call, like the `bash` children of a `batch`.
    pub parts: Vec<ToolPart>,
    /// Set once the call ended.
    pub output: Option<ToolOutput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// What the model read, so a frontend that knows no `content` loses nothing.
    pub text: String,
    /// A richer form of `text`, when the tool has one.
    pub content: Option<ToolContent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ToolContent {
    Diff {
        path: PathBuf,
        /// `None` when the call created the file.
        old_text: Option<String>,
        new_text: String,
    },
    #[serde(skip)]
    Unknown(Value),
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

/// A change to a call's rendered body. WP9 adds the styled `Append`/`Replace` ops.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ToolBodyPatch {
    /// The whole output so far, unstyled.
    Plain { text: String },
    #[serde(skip)]
    Unknown(Value),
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
    /// Spelled as the `thinking` setting is.
    pub thinking: String,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub status: McpStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum McpStatus {
    Connecting,
    Connected {
        tools: u32,
    },
    Failed {
        error: String,
    },
    Disabled,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentEnd {
    pub status: SubagentStatus,
    pub summary: Option<String>,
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
    #[serde(skip)]
    Unknown(Value),
}

open_enum!(
    SessionEvent,
    RunCause,
    RunOutcome,
    DoneReason,
    ChunkKind,
    ToolStatus,
    ToolContent,
    ToolBodyPatch,
    SteerKind,
    QueuedWork,
    TaskEnd,
    McpStatus,
    BtwUpdate,
    PlanStatus,
    PlanPriority,
    SubagentStatus,
    CompactionStage,
    EndReason
);
