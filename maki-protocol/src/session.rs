use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use futures::channel::mpsc::UnboundedSender;
use futures::future::BoxFuture;
use maki_providers::{LOG_FORMAT_VERSION, TokenUsage as ProviderTokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;
use thiserror::Error;

use crate::ask::AskKinds;
use crate::command::{Command, Cursor, Mode};
use crate::event::Sequenced;
use crate::ids::{CommandKey, LogEpoch, QueueItemId, Seq, SessionId, SubscriptionId};
use crate::open_enum::open_enum;
use crate::ui::UiSupport;

pub const NOT_SUPPORTED_BY_HOST: &str = "is not supported by host";

/// The logged events, with the plugin UI meant for this subscriber
/// (`SessionEvent::Ui`) between them in the order the host made it. Ends
/// after `SessionEnded`, on `detach`, or when a rebind takes the
/// subscription over. Ending otherwise means the connection or the host went
/// away, and the client subscribes again from its last resume point,
/// rebinding its subscription. The host drops a subscriber that falls too
/// far behind instead of buffering without bound, and it rebinds the same way.
pub type EventStream = Pin<Box<dyn Stream<Item = Sequenced> + Send>>;

/// What every frontend drives a session through, in-process or remote.
#[async_trait]
pub trait SessionApi: Send + Sync {
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError>;
    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError>;
    /// Commands go through a subscription, which names the session and the
    /// sender, so the host knows whose policy a run follows. The host keeps
    /// the ack of each recent `key` and answers a resend with it, without
    /// acting again. The same key with a different command is rejected with
    /// `RejectCode::KeyReused`. Keys do not outlive the `LogEpoch`, and a host
    /// keeps a bounded number of them, oldest out first: a resend of a key it
    /// no longer keeps acts as a new command.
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
    /// view. There is no separate snapshot type. Neither holds a
    /// `SessionEvent::Ui`: plugin UI reaches only the streams attached when
    /// it is made.
    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError>;
    /// Ends one subscription for good and leaves the session running. It
    /// leaves `Clients` at once and cannot be rebound. Its pending asks
    /// reroute at once per `unattended_asks`, and its queued items follow the
    /// session default. Only `close` stops the work, so a dropped connection
    /// never kills a run.
    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError>;
    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError>;
    async fn delete(&self, id: SessionId) -> Result<(), ApiError>;
    /// What the host does before any session opens, as every
    /// `SessionInfo::host` says it again.
    fn info(&self) -> HostInfo;
    /// Signs the user in to one of `HostInfo::logins` on the host, which
    /// keeps the credentials (decision 9). Answers once the user has a page
    /// to go to, or once the login ended when it needed nobody. A host with
    /// no logins answers `ApiError::Unsupported` with [`feature::LOGIN`].
    /// One login per provider runs at a time, a second is
    /// `RejectCode::LoginInProgress`. `site` comes from the transport the
    /// host serves the client on, never from the client.
    async fn login(&self, req: LoginRequest, site: LoginSite) -> Result<LoginFlow, ApiError>;
    /// Forgets what logging in to `provider` saved on the host.
    async fn logout(&self, provider: &str) -> Result<(), ApiError>;
}

/// A provider the user can sign in to through the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginProvider {
    pub id: String,
    /// For people, like `OpenAI`.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginRequest {
    /// A `LoginProvider::id`. Any other is `RejectCode::InvalidValue`.
    pub provider: String,
    /// The folder whose plugins sign in to `provider`, for a host that runs
    /// several folders' plugins apart, like `maki serve`. `None` leaves it
    /// to the host, which refuses when more than one folder offers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Where the user signing in sits, which decides how the provider reaches
/// them. Not serde, so no client can claim one over the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginSite {
    /// On the host's machine, whose browser may reach the host's loopback.
    Local,
    /// On another machine. A login never waits there for a loopback
    /// callback, which the user's browser cannot reach: it shows a device
    /// code or reads a paste instead.
    Remote,
}

/// What the user does to sign in, as `Ask::Auth` asks it within a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginPage {
    pub url: String,
    /// The code a device flow has the user enter on the page.
    pub code: Option<String>,
    /// The login also reads what the user pastes, like a redirect URL that
    /// could not reach the host.
    pub paste: bool,
}

/// A login the host runs. Like a `Subscription`, it is a handle, not data.
pub struct LoginFlow {
    /// `None` when the login needed nobody, and `done` is ready.
    pub page: Option<LoginPage>,
    /// Takes each paste, for a page that reads them. Never a secret of the
    /// client's: what the provider showed the user, typed back.
    pub paste: UnboundedSender<String>,
    /// Ends with the login, the credentials saved on the host. A login the
    /// provider refused, or that ran out of time, is
    /// `RejectCode::LoginFailed`. Dropping it gives the login up.
    pub done: BoxFuture<'static, Result<(), ApiError>>,
}

/// The policy holds for the whole frame this open starts, so a client that
/// attaches later never changes the tool set (decision 6). The same goes for
/// `config` and `mcp_servers`: a `Resume` of a session live in this host
/// returns it as it runs and ignores the rest of the request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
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
    #[serde(skip)]
    Unknown(Value),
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
    /// Spelled as `ConfigChange::Thinking` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    /// The session toggle, never a saved rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
}

/// An MCP server the client brings to one session, as ACP `session/new`
/// carries it. It runs beside the project's own servers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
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
    Sse {
        name: String,
        url: String,
        headers: Vec<NameValue>,
    },
    #[serde(skip)]
    Unknown(Value),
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
    /// and items follow the session default. A rebind applies `subscriber`
    /// as `Command::Attend` does, so a client sends its current attendance,
    /// not the one it first subscribed with.
    pub rebind: Option<SubscriptionId>,
}

/// Where a subscriber left off. Taken only from `ReplayComplete` or a later
/// event, since a prefix's events all share the `seq` it folds up to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumePoint {
    pub epoch: LogEpoch,
    pub seq: Seq,
}

pub struct Subscription {
    pub id: SubscriptionId,
    /// The epoch every `seq` of `events` belongs to.
    pub epoch: LogEpoch,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub version: String,
    /// [`feature`] key to version, as ACP capability `_meta` carries
    /// `"sh.maki/<feature>": version`. A command whose feature is missing
    /// gets `ApiError::Unsupported` with its key.
    pub features: BTreeMap<String, u32>,
    /// What `SessionApi::login` signs in to, as ACP `authMethods` offers it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logins: Vec<LoginProvider>,
    /// The `LOG_FORMAT_VERSION` of the `Message`s the host sends. `Role` and
    /// `MessageKind` have no `Unknown`, and a new variant of either bumps it,
    /// so a client refuses a host newer than itself instead of dropping
    /// whole messages.
    #[serde(default = "message_format")]
    pub message_format: u32,
    /// Whether the host loaded the project config of the folder it started
    /// in, which it keeps for good (decision 10). Said by a host that runs
    /// one folder, like a `maki serve` worker. `None` from any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
}

impl Default for HostInfo {
    fn default() -> Self {
        Self {
            version: String::new(),
            features: BTreeMap::new(),
            logins: Vec::new(),
            message_format: message_format(),
            trusted: None,
        }
    }
}

fn message_format() -> u32 {
    LOG_FORMAT_VERSION
}

/// The keys of `HostInfo::features` and `ApiError::Unsupported` (decision
/// 22). Prompting, the queue, `EndInput`, cancelling a run, an item or all,
/// and answering asks are what every host does, so they have no key. A
/// command's key is its wire `type`. A variant of one of its fields joins
/// the command's key with its own: `cancel_tool`, `config_thinking`.
pub mod feature {
    use serde_json::Value;

    const TYPE_TAG: &str = "type";
    const JOINER: &str = "_";

    pub const FORK: &str = "fork";
    pub const COMPACT: &str = "compact";
    pub const SET_DRAFT: &str = "set_draft";
    /// The host keeps `Command::SetDraft::writers`.
    pub const SET_DRAFT_WRITERS: &str = "set_draft_writers";
    pub const SET_TITLE: &str = "set_title";
    pub const SET_CWD: &str = "set_cwd";
    pub const SET_PLAN_FILE: &str = "set_plan_file";
    pub const STEER: &str = "steer";
    pub const REWIND: &str = "rewind";
    pub const BACKGROUND: &str = "background";
    /// `BackgroundMode::Wake`, by the field of `Policy` it goes in.
    pub const BACKGROUND_WAKE: &str = "background_wake";
    pub const TASK_STOP: &str = "task_stop";
    pub const TASK_FORGET: &str = "task_forget";
    pub const HOLD_WAKES: &str = "hold_wakes";
    pub const SUBAGENT_SEND: &str = "subagent_send";
    pub const BTW: &str = "btw";
    pub const SHELL: &str = "shell";
    pub const RELOAD: &str = "reload";
    pub const READ_QUOTA: &str = "read_quota";
    pub const READ_PERMISSION_RULES: &str = "read_permission_rules";
    pub const REMOVE_PERMISSION_RULE: &str = "remove_permission_rule";
    pub const MCP_TOGGLE: &str = "mcp_toggle";
    /// `Command::Ui`: the host serves plugin UI.
    pub const UI: &str = "ui";
    pub const ATTEND: &str = "attend";
    /// `SessionApi::login`: the host signs users in to providers.
    pub const LOGIN: &str = "login";
    pub const CANCEL: &str = "cancel";
    pub const CANCEL_SUBAGENT: &str = "cancel_subagent";
    pub const CANCEL_TOOL: &str = "cancel_tool";
    pub const CANCEL_BTW: &str = "cancel_btw";
    pub const CANCEL_SHELL: &str = "cancel_shell";
    pub const CONFIG: &str = "config";
    pub const CONFIG_MODEL: &str = "config_model";
    pub const CONFIG_MODE: &str = "config_mode";
    pub const CONFIG_YOLO: &str = "config_yolo";
    pub const CONFIG_THINKING: &str = "config_thinking";
    pub const CONFIG_FAST: &str = "config_fast";
    pub const CONFIG_WORKFLOW: &str = "config_workflow";
    pub const CONFIG_CONTEXT_WINDOW: &str = "config_context_window";
    pub const ANSWER: &str = "answer";
    /// More than one subscription attached to a session at once.
    pub const SEVERAL_SUBSCRIBERS: &str = "several_subscribers";

    /// The key of a variant this build cannot name, from its wire form: its
    /// `type` tag, or the string of a unit enum. `parent` is the key of the
    /// command it is a field of.
    pub fn unknown(parent: Option<&str>, raw: &Value) -> String {
        let name = raw
            .get(TYPE_TAG)
            .and_then(Value::as_str)
            .or_else(|| raw.as_str())
            .unwrap_or_default();
        match parent {
            Some(parent) => [parent, name].join(JOINER),
            None => name.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListFilter {
    pub cwd: Option<PathBuf>,
    pub live_only: bool,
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

/// A summary of what the stream says, for a session nobody is subscribed to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum LiveState {
    Idle,
    /// A run is open or on its way, or a command line of the user runs.
    Running,
    /// A run waits on an ask.
    RequiresAction,
    /// The host that owns the session stopped answering, like a crashed
    /// worker. ACP v2 calls this `unknown`, but it is not our `Unknown`,
    /// which is a state this build cannot name. The relay (WP13) says it
    /// for a session whose worker died, never the owning host.
    Unreachable,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum CommandAck {
    Accepted,
    /// `item` is the command's key.
    Queued {
        item: QueueItemId,
    },
    #[serde(skip)]
    Unknown(Value),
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

#[derive(Debug, Clone, PartialEq, Error, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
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
    /// The peer is no host this build can work with, like one of a newer
    /// wire or message format. Unlike `Transport`, no resend changes it.
    #[error("incompatible host: {message}")]
    Incompatible { message: String },
    #[error("host error: {message}")]
    Internal { message: String },
    #[error("host error: {0}")]
    #[serde(skip)]
    Unknown(Value),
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RejectCode {
    /// The ask was resolved first, like by another subscriber's answer.
    AlreadyResolved,
    /// The cursor names a message of the session, but the host cannot cut
    /// there, like between a tool call and its result.
    CursorNotCuttable,
    /// The cursor names no message the session committed, so the host never
    /// announced it.
    InvalidCursor,
    /// The `CommandKey` was sent before with a different command.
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
    /// finished, or a `Command::Reload` without `force` would cut work.
    StillRunning,
    /// The provider refused a login, or it ran out of time.
    LoginFailed,
    /// A login to the provider is already running on the host.
    LoginInProgress,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Subscriber {
    /// This and `asks` change by `Command::Attend`, or by a rebind.
    pub attendance: Attendance,
    pub asks: AskKinds,
    pub ui: UiSupport,
    pub client: ClientInfo,
}

/// How a subscriber takes the asks of runs its own prompts started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Attendance {
    Interactive,
    /// Nobody answers. Asks wait per `unattended_asks`.
    Unattended,
    /// Allows each permission once. It never saves a rule or turns on yolo.
    AutoAllow,
    #[serde(skip)]
    Unknown(Value),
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ClientKind {
    Tui,
    Acp,
    /// `maki -p`.
    Print,
    /// The Claude Agent SDK's stream-json.
    Sdk,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub background: BackgroundMode,
    pub questions: QuestionMode,
    pub tools: ExcludedTools,
}

/// What a session does with tool calls that move off their turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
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
    /// `Command::HoldWakes` puts that off. A client looks for
    /// [`feature::BACKGROUND_WAKE`] in `SessionApi::info` before it opens with
    /// this. A host that knows the mode but lacks the key refuses the open,
    /// while an older one reads it as `Unknown` and runs the session as
    /// `Blocking`.
    Wake,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum QuestionMode {
    /// The `question` tool is not offered.
    Excluded,
    /// The `question` tool raises `Ask::Question`.
    Ask,
    #[serde(skip)]
    Unknown(Value),
}

/// Tool keys, spelled as in config, left out of the frame's tool set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExcludedTools(pub Vec<String>);

open_enum!(
    OpenSession,
    McpServerConfig,
    ClientKind,
    LiveState,
    CommandAck,
    ApiError,
    RejectCode,
    Attendance,
    BackgroundMode,
    QuestionMode
);
