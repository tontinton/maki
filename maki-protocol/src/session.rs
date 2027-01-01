use std::path::PathBuf;
use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use maki_providers::TokenUsage as ProviderTokenUsage;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ask::AskKinds;
use crate::command::{Command, Cursor, Mode};
use crate::event::Sequenced;
use crate::ids::{CommandKey, LogEpoch, QueueItemId, Seq, SessionId, SubscriptionId};
use crate::terminal::{OpenTerminal, Terminal};

pub const NOT_SUPPORTED_BY_HOST: &str = "is not supported by host";
const FILES: &str = "files";
const TRUST: &str = "trust";
const END_IF_IDLE: &str = "end_if_idle";

/// The logged events. Ends after `SessionEnded`, on `detach`, or when a rebind
/// takes the subscription over. Ending otherwise means the connection or the
/// host went away, and the client subscribes again from its last resume point,
/// rebinding its subscription. The host drops a subscriber that falls too
/// far behind instead of buffering without bound, and it rebinds the same way.
pub type EventStream = Pin<Box<dyn Stream<Item = Sequenced> + Send>>;

/// What every frontend drives a session through, in-process or remote.
#[async_trait]
pub trait SessionApi: Send + Sync {
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError>;
    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError>;
    /// Commands go through a subscription, which names the session and the
    /// sender, whom the events it causes name. The host keeps
    /// the ack of each recent `key` and answers a resend with it, without
    /// acting again, so a key names one command for good. Keys do not outlive
    /// the `LogEpoch`, and a host keeps a bounded number of them, oldest out
    /// first: a resend of a key it no longer keeps acts as a new command.
    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError>;
    /// Catch-up first, then `ReplayComplete`, then the live events.
    ///
    /// With a `resume` in the host's current epoch, catch-up is the logged
    /// events after its `seq`. Otherwise (none, another epoch, or a `seq` the
    /// log no longer holds) it is a prefix the host synthesizes from the
    /// fold: ordinary events like `HistoryReset`, the full-replace state
    /// events, open runs and pending asks, so folding it gives the current
    /// view. There is no separate snapshot type.
    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError>;
    /// Ends one subscription for good and leaves the session running. It
    /// leaves `Clients` at once and cannot be rebound. Its pending asks
    /// reroute at once per `unattended_asks`, and its queued items still run.
    /// Only `close` stops the work, so a dropped connection never kills a run.
    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError>;
    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError>;
    async fn delete(&self, id: SessionId) -> Result<(), ApiError>;
    /// The files of a folder that match, best first, as the file picker of a TUI on that
    /// machine ranks them. The host cuts the list to what a screen shows, so a client asks
    /// again as the user types on.
    async fn files(&self, _search: FileSearch) -> Result<FoundFiles, ApiError> {
        Err(ApiError::Unsupported {
            feature: FILES.into(),
        })
    }
    /// Trusts the folder of the live session `id` with the files the host left out of it, as
    /// it told its user. What the project added since is not in the yes. It counts from the
    /// next start of the host on. Only for a user who typed it.
    async fn trust(&self, _id: SessionId) -> Result<TrustGrant, ApiError> {
        Err(ApiError::Unsupported {
            feature: TRUST.into(),
        })
    }
    /// A terminal in the folder of the session of `sub`, which has one at most: the next one takes
    /// the place of the last. It ends with that subscription too. Only for a user who typed the
    /// command, as the bytes go to his own terminal as they are. Out of reach this fails at once,
    /// and a refusal can also come as the end of the output.
    async fn terminal(
        &self,
        _sub: &SubscriptionId,
        _open: OpenTerminal,
    ) -> Result<Terminal, ApiError> {
        Err(ApiError::Unsupported {
            feature: feature::TERMINAL.into(),
        })
    }
    /// Ends the process of the host, unless that ends somebody's work too, and says why it stays.
    /// Its clients dial the next one. Out of reach this fails at once, as it must not act late.
    async fn end_if_idle(&self) -> Result<Option<Stays>, ApiError> {
        Err(ApiError::Unsupported {
            feature: END_IF_IDLE.into(),
        })
    }
    /// What the host does before any session opens, as every
    /// `SessionInfo::host` says it again.
    fn info(&self) -> HostInfo;
}

/// The policy holds for the whole frame this open starts, so a client that
/// attaches later never changes the tool set (decision 6). The same goes for
/// `config` and `mcp_servers`: a `Resume` of a session live in this host
/// returns it as it runs and ignores the rest of the request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OpenSession {
    New {
        /// Proposed by the client, like `--session-id`. One a session
        /// already has is rejected with `RejectCode::SessionExists`. `None`
        /// lets the host mint one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<SessionId>,
        cwd: PathBuf,
        policy: Policy,
        #[serde(default)]
        config: StartConfig,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mcp_servers: Vec<McpServerConfig>,
    },
    Resume {
        id: SessionId,
        /// Where the session runs now, like `maki -r X` from another folder.
        /// `None` runs it where it ran last. Its earlier tool inputs still
        /// resolve against that folder, see `SessionInfo::history_cwd`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        policy: Policy,
        #[serde(default)]
        config: StartConfig,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mcp_servers: Vec<McpServerConfig>,
    },
    /// A new session that starts with the source's history up to `at`. The
    /// source may be live in this host or only stored.
    Fork {
        source: SessionId,
        /// Proposed for the fork, like `--session-id` with `--fork-session`,
        /// and refused as `New` refuses one. `None` lets the host mint one.
        /// An older host ignores it, so a client that proposes one checks
        /// the id the host answers with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<SessionId>,
        /// Where the fork runs. `None` runs it where the source runs, or
        /// ran last.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        /// Checked against the source's history as this host keeps it: one
        /// naming no message of it is `RejectCode::InvalidCursor`, one between
        /// a call and its result `RejectCode::CursorNotCuttable`. `None` cuts
        /// at the latest point the host can, so it never fails for want of a
        /// cursor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Cursor>,
        policy: Policy,
        #[serde(default)]
        config: StartConfig,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mcp_servers: Vec<McpServerConfig>,
    },
}

/// What a session starts with, as `ConfigChange` would set it. Each `None`
/// keeps what the host's setup picks. A value the host refuses fails the
/// open with the code the `ConfigChange` would get.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartConfig {
    /// `provider/model`, checked against the host's model policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// Spelled as `ConfigChange::Thinking` is. A level in here counts as picked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<bool>,
    /// The session toggle, never a saved rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
    /// The cap of `ConfigChange::ContextWindow`, in tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
}

/// An MCP server the client brings to one session, as ACP `session/new`
/// carries it. It runs beside the project's own servers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpServerConfig {
    Stdio {
        name: String,
        command: PathBuf,
        args: Vec<String>,
        env: Vec<NameValue>,
    },
    Http {
        name: String,
        url: String,
        headers: Vec<NameValue>,
    },
    /// Of a transport maki does not speak, like `sse`. The host refuses the
    /// open and names it.
    Unspoken { name: String, transport: String },
}

/// An environment variable or a header. A list of them keeps order and
/// repeats, as HTTP headers may.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NameValue {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscribeRequest {
    pub session: SessionId,
    pub subscriber: Subscriber,
    pub resume: Option<ResumePoint>,
    /// A subscription of this session to take over. One whose stream was
    /// dropped (connection lost, or the host dropped a slow subscriber)
    /// stays in `Clients` and rebindable for a grace period (a host setting,
    /// not on the wire), so the asks routed to it and the items it queued
    /// stay live across a reconnect. A still-attached one has its stream
    /// ended and is taken over. A detached, expired or unknown id gets a
    /// fresh one. Once the grace period ends, the dropped subscription's asks
    /// go like those of one that detached. A rebind applies `subscriber`, so
    /// a client that shows other asks by now says so.
    pub rebind: Option<SubscriptionId>,
}

/// Where a subscriber left off. Never taken from an event of a prefix, since
/// those all share the `seq` it folds up to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumePoint {
    pub epoch: LogEpoch,
    pub seq: Seq,
}

pub struct Subscription {
    pub id: SubscriptionId,
    /// The epoch every `seq` of `events` belongs to.
    pub epoch: LogEpoch,
    /// Whether the catch-up goes on right behind the resume point. If not, it tells the
    /// session from its start.
    pub resumed: bool,
    pub events: EventStream,
}

/// Only what `open` must answer. Everything else about the session arrives
/// as events, so the fold stays its one source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    /// Where the session runs.
    pub cwd: PathBuf,
    /// The folder a stored session recorded, when it is absolute. Tool
    /// inputs of its earlier turns resolve against it, not `cwd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_cwd: Option<PathBuf>,
    pub host: HostInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    /// The maki it is, for people. Both sides speak the same wire, whatever
    /// it says (decision 26).
    pub version: String,
}

/// What `ApiError::Unsupported` names (decision 22): the wire `type` of the
/// command.
pub mod feature {
    /// Only calls of plugins move, so a host without plugins has none.
    pub const BACKGROUND: &str = "background";
    /// Like [`BACKGROUND`].
    pub const TASK_STOP: &str = "task_stop";
    /// Only the sessions of a tab move to another folder.
    pub const SET_CWD: &str = "set_cwd";
    /// A session without MCP servers has none to switch.
    pub const MCP_TOGGLE: &str = "mcp_toggle";
    pub const READ_PERMISSION_RULES: &str = "read_permission_rules";
    /// Only `maki host` draws the windows of its plugins at a client.
    pub const UI: &str = "ui";
    /// Only for clients that have a real terminal: none of ACP, the SDK or `-p`.
    pub const TERMINAL: &str = "terminal";
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListFilter {
    pub cwd: Option<PathBuf>,
    pub live_only: bool,
    /// Only the one that `maki -c` goes on with in `cwd`, which a person had open last. Its
    /// file can be one the host cannot read, and then only its id is right.
    pub last_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub cwd: PathBuf,
    pub title: Option<String>,
    /// Epoch milliseconds: a live session's last event, a stored one's last
    /// save.
    pub updated_at: Option<u64>,
    /// `None` when no host has the session open.
    pub state: Option<LiveState>,
    /// An ask is waiting and no subscriber can answer it.
    pub needs_input: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileSearch {
    /// Refused as `OpenSession::New` refuses one.
    pub cwd: PathBuf,
    /// What the user typed. Empty lists any.
    pub query: String,
    /// Set for the popup at the caret of the input box, whose rows the plugins of the host add
    /// to. Only an `@` finds files then.
    pub mention: Option<Mention>,
}

/// The word at the caret that opens the popup. The same one again gets what its sources said
/// since, and a new `nth` asks them anew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mention {
    pub session: SessionId,
    /// The input box it is typed in.
    pub client: String,
    pub nth: u32,
    /// What opens it, like `@` or the `#` of a plugin.
    pub trigger: char,
    /// The byte of the trigger in the text. Typing on at the same one keeps the rows of a
    /// source until it answers again.
    pub start: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FoundFiles {
    /// Relative to the folder. A directory ends in a separator.
    pub paths: Vec<String>,
    /// `false` while the host still reads the folder, so the same search finds more later.
    pub complete: bool,
    /// For a [`Mention`]. `None` if nothing opens a popup there.
    pub offers: Option<Offers>,
}

/// What the plugins of the host add to the files of a popup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offers {
    /// How many rows the popup shows, files included.
    pub max_items: usize,
    /// Best first.
    #[serde(default)]
    pub rows: Vec<Offer>,
    /// `false` while a source has not answered.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    /// Shown, and what a pick inserts.
    pub text: String,
    pub label: Option<String>,
    /// The rest goes below the files.
    pub above_files: bool,
    /// From the query before, as its source has not answered this one.
    pub stale: bool,
}

/// Why a host does not end by [`SessionApi::end_if_idle`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stays {
    /// The titles of the sessions that its disk refused, and that would be lost. Without any it
    /// stays for what works there.
    pub unsaved: Vec<String>,
}

/// What [`SessionApi::trust`] did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TrustGrant {
    /// Of a folder that has no such file the answers for the project are saved from now on.
    Granted {
        files: Vec<String>,
    },
    AlreadyTrusted,
    /// The home directory is no project, and some folders cannot be read.
    NothingToTrust,
}

/// A summary of what the stream says, for a session nobody is subscribed to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    Idle,
    /// A run is open or on its way, or a command line of the user runs.
    Running,
    /// A run waits on an ask.
    RequiresAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommandAck {
    Accepted,
    /// `item` is the command's key.
    Queued {
        item: QueueItemId,
    },
    /// How many of `UiInput::Keys` the window took, from the first on, or whether
    /// a handler took the key of `UiInput::Press`.
    Took {
        count: u32,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionTotals {
    pub usage: TokenUsage,
    /// Billed cost, `None` while nothing was priced.
    pub cost: Option<f64>,
    /// The same tokens at the provider's list price, for when `cost` is
    /// subsidised.
    pub list_cost: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Not cached. The whole input is `input + cache_read + cache_creation`.
    pub input: u64,
    pub output: u64,
    pub cache_creation: u64,
    pub cache_read: u64,
}

impl From<ProviderTokenUsage> for TokenUsage {
    fn from(usage: ProviderTokenUsage) -> Self {
        Self {
            input: usage.input,
            output: usage.output,
            cache_creation: usage.cache_creation,
            cache_read: usage.cache_read,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Error, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiError {
    #[error("no session {session}")]
    NotFound { session: SessionId },
    #[error("session {session} is open in another host")]
    AlreadyOpen { session: SessionId },
    #[error("session {session} has ended")]
    Ended { session: SessionId },
    #[error("subscription {subscription} is not attached")]
    NotSubscribed { subscription: SubscriptionId },
    #[error("rejected: {message}")]
    Rejected { code: RejectCode, message: String },
    #[error("the host does not support {feature}")]
    Unsupported { feature: String },
    #[error("connection to the host failed: {message}")]
    Transport { message: String },
    /// The peer is no host this build can work with, like one of another
    /// wire, or one of the two said what the other cannot read. Unlike
    /// `Transport`, no resend changes it.
    #[error("incompatible host: {message}")]
    Incompatible { message: String },
    #[error("host error: {message}")]
    Internal { message: String },
}

impl ApiError {
    /// What a client of `host` shows a person. A feature the host lacks
    /// names the host's version, so it is clear which maki to upgrade.
    pub fn describe(&self, host: &HostInfo) -> String {
        match self {
            Self::Unsupported { feature } if !host.version.is_empty() => {
                format!("{feature} {NOT_SUPPORTED_BY_HOST} v{}", host.version)
            }
            error => error.to_string(),
        }
    }
}

/// Why the host refused a well-formed command. `message` says it for people.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectCode {
    /// The ask was resolved first, like by another subscriber's answer.
    AlreadyResolved,
    /// The cursor names a message of the session, but the host cannot cut
    /// there, like between a tool call and its result.
    CursorNotCuttable,
    /// The cursor names no message the session committed, so the host never
    /// announced it.
    InvalidCursor,
    /// The `CommandKey` was sent before with a different command. A host does not
    /// look, only the fake one of the tests does.
    KeyReused,
    /// The item already left the queue.
    ItemNotQueued,
    /// `Command::Background` on a call that cannot move now.
    NotMovable,
    /// `ConfigChange::Model` named a model the host cannot run, or one its
    /// model policy does not allow.
    UnknownModel,
    /// `OpenSession::New` proposed an id a session already has.
    SessionExists,
    /// A value the host cannot read, like a malformed session id or a
    /// `thinking` it cannot parse, or one it will not take, like an MCP
    /// server of a transport it cannot speak or a name another server has, a
    /// folder that does not exist, a blank title, a plan file outside the
    /// folder for plans or a permission rule that is gone. `message` names the
    /// value.
    InvalidValue,
    /// A prompt led by a slash command that cannot run as typed, like an MCP
    /// prompt missing a required argument. `message` is its usage line.
    CommandUsage,
    /// A cancel named a tool call, subagent or shell command that is not
    /// running: unknown, or already finished.
    NotRunning,
    /// `Command::TaskForget` named a task, or a part of one, that is not
    /// finished.
    StillRunning,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Subscriber {
    /// The asks it can show. One that no attached client shows waits or is
    /// denied, per `unattended_asks`. A rebind changes this.
    pub asks: AskKinds,
    pub client: ClientInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// The client's own, like an ACP client's `clientInfo`.
    pub name: String,
    pub version: String,
    pub kind: ClientKind,
}

/// The maki frontend a client speaks through. Plugins read where a prompt
/// came from by it, since `ClientInfo::name` names the client behind it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Tui,
    Acp,
    /// `maki -p`.
    Print,
    /// The Claude Agent SDK's stream-json.
    Sdk,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub background: BackgroundMode,
    pub questions: QuestionMode,
    pub tools: ExcludedTools,
}

/// What a session does with tool calls that move off their turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackgroundMode {
    /// Nothing can move, every call blocks its turn.
    Blocking,
    /// Results ride the next prompt. Closing the session stops the work.
    Detached,
    /// Like `Detached`, and once input ends the session stays up this long,
    /// running a turn for each result that wakes it.
    KeepAlive { wait_ms: u64 },
    /// Like `Detached`, and a result starts a run on its own as soon as the
    /// session is idle (`RunCause::Wake`), while input may still come.
    /// `Command::HoldWakes` puts that off.
    Wake,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionMode {
    /// The `question` tool is not offered.
    Excluded,
    /// The `question` tool raises `Ask::Question`.
    Ask,
}

/// Tool keys, spelled as in config, left out of the frame's tool set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExcludedTools(pub Vec<String>);
