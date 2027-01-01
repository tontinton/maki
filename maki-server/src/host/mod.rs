//! `SessionApi` in process. Each open session runs on its own [`Driver`]
//! task, and the API reaches it with [`Request`]s, so the view, the queue,
//! the asks and who is attached change in one place and in one order.
//!
//! A session takes any number of subscribers. Each resumes from its log
//! within the epoch, or gets the prefix the fold builds. A stream that
//! drops keeps its subscription for [`HostSettings::rebind_grace`].

mod acks;
mod asked;
mod busy;
#[cfg(test)]
mod crash;
mod driver;
mod earlier;
mod files;
mod folder;
mod inboxes;
mod lists;
mod log;
mod moves;
mod news;
mod paths;
mod place;
#[cfg(test)]
mod restored;
mod rows;
mod rules;
mod shell;
mod shutdown;
mod stored;
mod ui;

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::io::{self, Write as _};
use std::mem;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::future::join;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::session::{Resumed, StoredSession, tool_use_ids};
use maki_agent::tools::{LocalTool, LocalTools, QUESTION_TOOL_NAME};
use maki_agent::{
    AgentMode, History, SessionDefaults, SessionEndReason, cut_size, owe_cut_answers,
};
use maki_config::{ModelPolicy, UnattendedAsks};
use maki_lua::{UiAction, sanitize_message};
use maki_protocol::{
    ApiError, BackgroundMode, Command, CommandAck, CommandKey, ConfigChange, Cursor, CursorSide,
    EndReason, FileSearch, FoundFiles, HostInfo, ListFilter, LiveState, McpServerConfig, Mode,
    OpenSession, Policy, QuestionMode, RejectCode, ResumePoint, SessionApi, SessionId, SessionInfo,
    SessionSummary, SessionTotals, StartConfig, SubscribeRequest, Subscriber, Subscription,
    SubscriptionId, UiAnswer, UiAsk, UiCallId,
};
use maki_providers::model::Model;
use maki_providers::{Message, RequestOptions, ThinkingConfig};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::plans::new_plan_path;
use maki_storage::sessions::{
    SESSIONS_DIR, SessionClaim, SessionError, StoredMode, StoredThinking, StoredTokenUsage,
};
use maki_storage::usage::UsageLog;
use tokio::sync::mpsc::{UnboundedSender, WeakUnboundedSender, unbounded_channel};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, oneshot, watch};
use tokio::task;
use tokio::time::timeout;
use tracing::warn;

use self::asked::route;
use self::driver::{Carried, Driver, Opening, PendingCost};
pub use self::driver::{WRITER_DRAIN, stored_title};
#[cfg(any(test, feature = "testing"))]
pub use self::earlier::stored_view;
use self::lists::Lists;
use self::paths::{Found, Plans, named_plan};
use self::place::Place;
use self::rows::Rows;
use self::shell::Shells;
pub use self::shutdown::{SHUTDOWN_LIMIT, Shutdown};
pub use self::ui::PluginUi;
use self::ui::{Readers, Windows};
use crate::asks::question_tool;
use crate::lua::LuaHost;
use crate::persist::{
    Draft, Recorder, Recording, StorageWriter, Unpriced, WeakRecorder, remove_calls,
    rules_from_stored, unnamed_tasks,
};
use crate::runtime::{RuntimeParams, SessionRuntime};
use crate::services::commands::SessionCommands;
use crate::services::models::Models;
use crate::services::quota::Quotas;
use crate::services::rules::SavedRules;
use crate::services::{mcp, trust};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MS_PER_SECOND: u64 = 1000;
const UNKNOWN_MESSAGE: &str = "the cursor names no message this session committed";
const CUT_AT_A_CALL: &str = "the cursor cuts between a tool call and its result";
/// Joins a session id and a place in its history into the id of a message
/// stored before the host kept ids. Minted ids are base58, which has no
/// dash, so the two never meet.
const STORED_ID_SEPARATOR: &str = "-";
const SESSION_EXISTS: &str = "a session already has this id";
const BAD_SESSION_ID: &str = "not a session id";
const BAD_THINKING: &str = "not a thinking setting";
const UNRESOLVED_PATH: &str = "the host sent a path without looking it up";
const NO_PLAN_FILE: &str = "plan mode names no plan file";
/// A session tells its clients of a write that failed. Once it ended, stderr has to do.
const WRITE_WARNING_PREFIX: &str = "maki: ";
/// Long enough to ride out a reconnect or a laptop lid, short enough that
/// a client that never comes back hands its asks on.
const DEFAULT_REBIND_GRACE: Duration = Duration::from_secs(5 * 60);
/// Live events a subscriber may fall behind. A streaming turn sends a few
/// per token, so a reader that pauses for seconds stays well under it.
const DEFAULT_FEED_CAPACITY: usize = 4096;
/// Many times the feed, so a subscriber dropped for falling behind still
/// resumes from the log rather than the prefix.
const DEFAULT_RETAINED_EVENTS: usize = 64 * 1024;
/// What one session's log may hold on to, measured on the wire.
const DEFAULT_RETAINED_BYTES: usize = 31 * 1024 * 1024;
/// Hundreds of usual outputs, and little to send to a client that attaches over a slow
/// link.
const DEFAULT_EARLIER_BYTES: usize = 2 * 1024 * 1024;
const NOT_ALLOWED: &str = "the model policy does not allow it";
/// How many commands may be on their way to a session at once. Any more wait.
const COMMANDS_MAX: u32 = 1 << 16;

/// Builds what a session runs on: model, tools, config, MCP and the rest of
/// the process's stack. The host applies the client's `StartConfig` over
/// what it builds.
#[async_trait]
pub trait SessionFactory: Send + Sync {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError>;

    /// What models the sessions may run on. The host checks an open's model
    /// against it before `setup`, so a refused one sets nothing up, and its
    /// sessions run under it whatever their setup says.
    fn model_policy(&self) -> Arc<ModelPolicy>;

    /// What the sessions' models talk to, `None` for the providers the
    /// process registered.
    fn connector(&self) -> Option<Arc<dyn Connector>> {
        None
    }
}

/// One session to set up. The host owns ids, claims and transcripts, and
/// hands `resumed` through for the setup to carry.
pub struct SetupRequest {
    pub cwd: PathBuf,
    pub resumed: Resumed,
    /// The client's own servers for this session, to start beside the
    /// project's, see [`crate::services::mcp::SharedMcp`].
    pub mcp_servers: Vec<McpServerConfig>,
}

pub struct HostParams {
    pub factory: Arc<dyn SessionFactory>,
    pub storage: StateDir,
    /// `None` runs sessions no plugin hears of.
    pub lua: Option<LuaHost>,
    /// What those plugins show, for [`HostSettings::has_plugin_ui`].
    pub ui: Option<PluginUi>,
    pub settings: HostSettings,
    /// The own host of a TUI. The person in front of it opened each session here, so one
    /// brings back the permission rules and the yolo of its file, which no other host does.
    pub is_tui: bool,
    /// The one of a process whose hosts follow each other, which outlives them all. A session
    /// that no disk took yet opens from it again, and what it cannot write is the process's to
    /// say in the end. `None` gives the host one that ends with its last session.
    pub writer: Option<Arc<StorageWriter>>,
    /// What `SessionEvent::Models` tells, as it grows.
    pub models: Models,
}

impl HostParams {
    /// What every host needs. The rest defaults: no plugins and
    /// [`HostSettings::default`], so a caller names only what it changes.
    pub fn new(factory: Arc<dyn SessionFactory>, storage: StateDir) -> Self {
        Self {
            factory,
            storage,
            lua: None,
            ui: None,
            settings: HostSettings::default(),
            is_tui: false,
            writer: None,
            models: Models::default(),
        }
    }
}

/// How a host treats its subscribers. None of it is on the wire.
#[derive(Debug, Clone)]
pub struct HostSettings {
    /// The canonical folder of a host that serves clients over a wire. It opens a
    /// session nowhere else, whose project would run under the config, `.env` and
    /// trust of this one. `None` goes where the request says.
    pub folder: Option<PathBuf>,
    /// What an ask nobody attached answers does (decision 7). A process
    /// nobody can attach to (`maki -p`) denies at once with a zero
    /// `deny_after`.
    pub unattended_asks: UnattendedAsks,
    /// How long a subscription whose stream dropped stays in `Clients`,
    /// rebindable and attending its asks (decision 15).
    pub rebind_grace: Duration,
    /// Live events a subscriber may fall behind before the host drops it
    /// (decision 21).
    pub feed_capacity: usize,
    /// The log keeps its newest events within both of these. A resume from
    /// before them gets the prefix instead (decision 21).
    pub retained_events: usize,
    pub retained_bytes: usize,
    /// What a session told of the calls and subagents of its earlier turns may take as
    /// it opens, the newest first (decision 39). A host whose clients show none of them
    /// sets 0, and `None` is for one whose clients are in its process.
    pub earlier_bytes: Option<usize>,
    /// `false` (`--no-commands`) offers only `/compact` and MCP prompts, no
    /// custom commands from disk.
    pub custom_commands: bool,
    /// Whether a session tells its first user what of a permissions file does not
    /// count, and that nobody answered for its folder yet, so the project files stayed
    /// out. A process that says so before it opens a session leaves it off.
    pub tells_open_trust: bool,
    /// Whether a session whose model cannot be reached as it opens ends with the error.
    /// Otherwise it goes on with a notice, and a switch connects it. One to the model it is
    /// on does too, after a login.
    pub ends_without_model: bool,
    /// Whether the clients draw what plugins show, run their commands and press their keys.
    /// Any other host refuses `Command::Ui`.
    pub has_plugin_ui: bool,
    /// Whether a session ends once its last client left it, as soon as it has no work. A host
    /// whose clients come back to one leaves this off.
    pub ends_left: bool,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            folder: None,
            custom_commands: true,
            tells_open_trust: false,
            ends_without_model: false,
            has_plugin_ui: false,
            ends_left: false,
            unattended_asks: UnattendedAsks::default(),
            rebind_grace: DEFAULT_REBIND_GRACE,
            feed_capacity: DEFAULT_FEED_CAPACITY,
            retained_events: DEFAULT_RETAINED_EVENTS,
            retained_bytes: DEFAULT_RETAINED_BYTES,
            earlier_bytes: Some(DEFAULT_EARLIER_BYTES),
        }
    }
}

/// The host a process runs its own sessions on. Dropping it ends them, but for as long as
/// it takes to answer a plugin that just asked it something, see [`route`].
pub struct LocalHost(Arc<Hosting>);

impl Deref for LocalHost {
    type Target = Hosting;

    fn deref(&self) -> &Hosting {
        &self.0
    }
}

/// What a [`LocalHost`] is made of.
pub struct Hosting {
    params: HostParams,
    registry: Arc<Registry>,
    /// Each command on its way to its session holds a permit.
    /// [`LocalHost::leave_if_idle`] takes them all.
    commands: Semaphore,
    /// The writer every live session shares, so one writer holds every
    /// session's rules. Weak, so the last session to end shuts it down (its
    /// driver's `save_last`), and the next one to open spawns another.
    writer: Mutex<Weak<StorageWriter>>,
    warn_tx: UnboundedSender<String>,
    /// `None` for a host without [`HostSettings::has_plugin_ui`].
    plugins: Option<Readers>,
}

/// Which sessions and subscriptions a host serves. Each driver removes its
/// own entries, so `sessions` and `subscriptions` hold only what is live.
#[derive(Default)]
struct Registry {
    sessions: Mutex<HashMap<SessionId, Hosted>>,
    subscriptions: Mutex<HashMap<SubscriptionId, SessionId>>,
    rules: Arc<SavedRules>,
    /// The session a client looked at last. A plugin that names none means this one.
    looked_at: watch::Sender<Option<MakiId>>,
    /// Sessions without a message that a plugin made. The file is only there for whoever
    /// opens it, or the listings would offer a dead entry.
    blanks: Mutex<HashSet<MakiId>>,
}

impl Registry {
    fn sessions(&self) -> MutexGuard<'_, HashMap<SessionId, Hosted>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn subscriptions(&self) -> MutexGuard<'_, HashMap<SubscriptionId, SessionId>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn live(&self) -> Vec<MakiId> {
        let sessions = self.sessions();
        let ids = sessions.keys().filter_map(|session| session.0.parse().ok());
        ids.collect()
    }

    /// The live session of this id, under the name its clients know it by.
    fn find(&self, id: MakiId) -> Option<(SessionId, Hosted)> {
        let sessions = self.sessions();
        let is_it = |session: &SessionId| session_ref(session).is_ok_and(|it| it.id() == id);
        let (session, hosted) = sessions.iter().find(|(session, _)| is_it(session))?;
        Some((session.clone(), hosted.clone()))
    }

    fn name_of(&self, id: MakiId) -> SessionId {
        let live = self.find(id).map(|(session, _)| session);
        live.unwrap_or_else(|| SessionId(id.to_string()))
    }

    fn looked_at(&self) -> Option<MakiId> {
        *self.looked_at.borrow()
    }

    fn blanks(&self) -> MutexGuard<'_, HashSet<MakiId>> {
        self.blanks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A driver's hold on its own registry entries. Weak, so a dropped host
/// still drops every sender, which ends its sessions.
struct Registration {
    registry: Weak<Registry>,
    /// Tells this driver's session entry from one opened under the same id
    /// after it.
    requests: WeakUnboundedSender<Request>,
}

impl Registration {
    fn saved_rules(&self) -> Arc<SavedRules> {
        let registry = self.registry.upgrade();
        registry.map_or_else(Arc::default, |registry| Arc::clone(&registry.rules))
    }

    /// The sessions of the process.
    fn live(&self) -> Vec<MakiId> {
        let registry = self.registry.upgrade();
        registry.map_or_else(Vec::new, |registry| registry.live())
    }

    fn subscribed(&self, session: &SessionId, subscription: &SubscriptionId) {
        if let Some(registry) = self.registry.upgrade() {
            registry
                .subscriptions()
                .insert(subscription.clone(), session.clone());
        }
    }

    fn unsubscribed(&self, subscription: &SubscriptionId) {
        if let Some(registry) = self.registry.upgrade() {
            registry.subscriptions().remove(subscription);
        }
    }

    /// The session and its subscriptions leave before the log tells the end,
    /// so a client told it ended never finds it live.
    fn ended<'a>(
        &self,
        session: &SessionId,
        subscriptions: impl IntoIterator<Item = &'a SubscriptionId>,
    ) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        {
            let mut registered = registry.subscriptions();
            for subscription in subscriptions {
                registered.remove(subscription);
            }
        }
        if let Some(own) = self.requests.upgrade() {
            let mut sessions = registry.sessions();
            if sessions
                .get(session)
                .is_some_and(|hosted| hosted.requests.same_channel(&own))
            {
                sessions.remove(session);
            }
        }
    }
}

#[derive(Clone)]
struct Hosted {
    cwd: PathBuf,
    history_cwd: Option<PathBuf>,
    requests: UnboundedSender<Request>,
    /// Checks a `ConfigChange::Model` before the driver takes it, since
    /// warming the catalog can take a while.
    model_policy: Arc<ModelPolicy>,
    plans: Arc<Plans>,
    /// Held by one `send` from resolving its command until the driver has it,
    /// so the session applies commands in the order they were sent.
    sends: Arc<AsyncMutex<()>>,
    /// For a host that goes while the session hangs.
    recorder: WeakRecorder,
}

impl Hosted {
    fn live(&self) -> bool {
        !self.requests.is_closed()
    }

    /// Hands `command` to the session with what it names looked up, and answers where its
    /// ack comes, see [`LocalHost::send`].
    async fn take(
        &self,
        session: &SessionId,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
    ) -> Result<oneshot::Receiver<Result<CommandAck, ApiError>>, ApiError> {
        // Looked up while it waits its turn, so the paths of many clients hold
        // up a command behind them no longer than one does.
        let (_in_order, path) = join(self.sends.lock(), self.plans.look_up(&command)).await;
        let model = match &command {
            Command::Config {
                change: ConfigChange::Model { model },
            } => Some(resolve_model(model, &self.model_policy).await?),
            _ => None,
        };
        post(&self.requests, session, |reply| Request::Command {
            by,
            key,
            command,
            model: model.map(Box::new),
            path,
            reply,
        })
    }
}

enum Request {
    Subscribe {
        subscriber: Subscriber,
        resume: Option<ResumePoint>,
        rebind: Option<SubscriptionId>,
        reply: oneshot::Sender<Subscription>,
    },
    Command {
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        /// What a `ConfigChange::Model` names, resolved by the host.
        model: Option<Box<Model>>,
        /// The path `command` names, looked up by the host. The driver goes by
        /// this one and never by the client's spelling.
        path: Option<Found>,
        reply: oneshot::Sender<Result<CommandAck, ApiError>>,
    },
    /// What a plugin shows in the session, see [`route`].
    Shown(Box<UiAction>),
    /// What a plugin reads of the session.
    Look(Box<dyn FnOnce(&Driver) + Send>),
    /// What a plugin wants of a client. Without an answer nobody does it.
    Ask {
        to: Option<SubscriptionId>,
        ask: UiAsk,
        reply: oneshot::Sender<(UiCallId, UiAnswer)>,
    },
    /// The text a client edited is in its file, or why it is not.
    CallOver {
        call: UiCallId,
        failed: Option<String>,
    },
    Detach {
        subscription: SubscriptionId,
        reply: oneshot::Sender<Result<(), ApiError>>,
    },
    /// Somebody opens the live session and has yet to attach, so it does not end for being
    /// left. Answered with `false` by one that is on its way out.
    Stay {
        reply: oneshot::Sender<bool>,
    },
    /// Answered with the final totals once the session ended.
    Close {
        plugins: SessionEndReason,
        reason: EndReason,
        reply: oneshot::Sender<SessionTotals>,
    },
    Summary {
        reply: oneshot::Sender<LiveSummary>,
    },
    /// The history as clients were told it, for a fork.
    Transcript {
        reply: oneshot::Sender<Transcript>,
    },
}

/// A live session's history as its clients know it, each message under its
/// id, and the model it runs on.
#[derive(Clone)]
struct Transcript {
    messages: Vec<Message>,
    /// Where the session runs now.
    cwd: PathBuf,
    /// What the last request measured, the context the clients see.
    context_size: u32,
    model: String,
    /// The live session's own copy, see [`Recorder::session`].
    kept: Option<Arc<StoredSession>>,
}

struct LiveSummary {
    cwd: PathBuf,
    title: Option<String>,
    state: LiveState,
    needs_input: bool,
    /// See [`LocalHost::is_busy`].
    is_busy: bool,
    /// Epoch milliseconds of the last event.
    updated_at: u64,
}

/// A session to start, whatever opened it.
struct Launch {
    cwd: PathBuf,
    resumed: Resumed,
    claim: SessionClaim,
    /// Whether the file has the session of `resumed` as it is.
    is_on_disk: bool,
    policy: Policy,
    start: Start,
    mcp_servers: Vec<McpServerConfig>,
}

/// What a client asked a session to start with, once nothing of it is refused.
struct Start {
    model_policy: Arc<ModelPolicy>,
    model: Option<Model>,
    thinking: Option<StoredThinking>,
    mode: Option<Mode>,
    fast: Option<bool>,
    workflow: Option<bool>,
    yolo: Option<bool>,
    context_window: Option<u32>,
    plans: Arc<Plans>,
}

/// What `stored`, as its [`Recorder`] settled it, spent before this open. The
/// `unpriced` rows wait for the catalog, which the open does not.
fn carried(stored: &StoredSession, unpriced: Unpriced) -> Carried {
    let sum = |price: fn(&StoredTokenUsage) -> Option<f64>| {
        let rows = stored.usage_by_spec().values();
        rows.filter_map(price).reduce(|a, b| a + b)
    };
    let fast = stored.meta.fast;
    let pricing = (!unpriced.is_empty()).then(|| -> PendingCost {
        Box::pin(async move {
            let mut priced = Vec::new();
            for (spec, usage) in unpriced {
                let recorded = Model::from_spec_or_warm_catalog(&spec).await;
                let cost = recorded
                    .ok()
                    .and_then(|model| model.list_cost(&usage, fast));
                priced.extend(cost.map(|cost| (spec, cost)));
            }
            priced
        })
    });
    Carried {
        totals: SessionTotals {
            usage: stored.token_usage.into(),
            cost: sum(|row| row.cost),
            list_cost: sum(|row| row.subsidised_list_cost.or(row.cost)),
        },
        model: stored.model.clone(),
        // A session that never measured its context stores 0.
        context_size: Some(stored.meta.context_size).filter(|&size| size > 0),
        pricing,
    }
}

impl LocalHost {
    /// Spawns the reporter of failed writes, so it needs a runtime.
    pub fn new(mut params: HostParams) -> Self {
        let has_ui = params.settings.has_plugin_ui;
        let ui = params.ui.take().filter(|_| has_ui);
        let (warn_tx, mut warnings) = unbounded_channel();
        tokio::spawn(async move {
            while let Some(warning) = warnings.recv().await {
                let _ = writeln!(io::stderr(), "{WRITE_WARNING_PREFIX}{warning}");
            }
        });
        let host = Self(Arc::new(Hosting {
            commands: Semaphore::new(COMMANDS_MAX as usize),
            params,
            registry: Arc::default(),
            writer: Mutex::default(),
            warn_tx,
            plugins: ui.as_ref().map(|ui| ui.readers.clone()),
        }));
        if let Some(PluginUi { shown, direct, .. }) = ui {
            tokio::spawn(route(shown, Arc::downgrade(&host.0), direct));
        }
        host
    }

    /// The windows of the session `chat`, whose plugins `lua` runs.
    fn windows(&self, lua: LuaHost, chat: MakiId) -> Option<Windows> {
        let readers = self.plugins.clone()?;
        let looked_at = self.registry.looked_at.clone();
        Some(Windows::new(
            lua,
            readers,
            chat,
            looked_at,
            self.params.is_tui,
        ))
    }

    fn writer_slot(&self) -> MutexGuard<'_, Weak<StorageWriter>> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn writer(&self) -> Arc<StorageWriter> {
        if let Some(writer) = &self.params.writer {
            return Arc::clone(writer);
        }
        let mut writer = self.writer_slot();
        writer.upgrade().unwrap_or_else(|| {
            let spawned = Arc::new(StorageWriter::new(
                self.params.storage.clone(),
                self.warn_tx.clone(),
            ));
            *writer = Arc::downgrade(&spawned);
            spawned
        })
    }

    /// See [`StorageWriter::unsaved`]. Not for a session that is open, which goes on.
    fn unsaved(&self, id: MakiId) -> Option<(Arc<StoredSession>, SessionClaim)> {
        let own = self.params.writer.clone();
        own.or_else(|| self.writer_slot().upgrade())?.unsaved(id)
    }

    /// Whether the live session goes on, which it then does at least until its next client
    /// left. For one on its way out this waits, as its last write and its claim go with it.
    async fn stays(&self, id: &SessionId, hosted: &Hosted) -> bool {
        let stays = request(&hosted.requests, id, |reply| Request::Stay { reply }).await;
        if matches!(stays, Ok(true)) {
            return true;
        }
        let gone = timeout(SHUTDOWN_LIMIT, hosted.requests.closed()).await;
        if gone.is_err() {
            warn!(session = %id, "a session on its way out holds up its next open");
        }
        false
    }

    fn live(&self, id: &SessionId) -> Option<Hosted> {
        self.registry
            .sessions()
            .get(id)
            .filter(|hosted| hosted.live())
            .cloned()
    }

    /// [`Self::live`], or why not: a session in storage has ended, and any
    /// other id names nothing.
    async fn hosted(&self, id: &SessionId) -> Result<Hosted, ApiError> {
        if let Some(hosted) = self.live(id) {
            return Ok(hosted);
        }
        let stored = session_ref(id)?.id();
        let storage = self.params.storage.clone();
        if blocking(move || StoredSession::exists(stored, &storage)).await? {
            Err(ended(id))
        } else {
            Err(not_found(id))
        }
    }

    fn subscription(&self, sub: &SubscriptionId) -> Result<SessionId, ApiError> {
        self.registry
            .subscriptions()
            .get(sub)
            .cloned()
            .ok_or_else(|| not_subscribed(sub))
    }

    fn session_info(&self, id: SessionId, hosted: &Hosted) -> SessionInfo {
        SessionInfo {
            id,
            cwd: hosted.cwd.clone(),
            history_cwd: hosted.history_cwd.clone(),
            host: self.info(),
        }
    }

    /// See [`ListFilter::last_only`]. No other listing has one that cannot be read.
    async fn last_opened(&self, cwd: Option<PathBuf>) -> Result<Option<SessionSummary>, ApiError> {
        let Some(cwd) = cwd else {
            return Ok(None);
        };
        let storage = self.params.storage.clone();
        let folder = cwd.to_string_lossy().into_owned();
        let last = blocking(move || StoredSession::latest_id(&folder, &storage)).await?;
        let last = last.map_err(|e| internal(&e))?;
        Ok(last.map(|id| SessionSummary {
            id: self.registry.name_of(id),
            cwd,
            title: None,
            updated_at: None,
            state: None,
            needs_input: false,
        }))
    }

    /// A fork of `source` as this host knows it: the history its live
    /// session announced, or the stored one when none is open here. It
    /// takes the id `id` proposes as a new session would.
    async fn fork(
        &self,
        source: &SessionId,
        id: Option<SessionId>,
        cwd: Option<PathBuf>,
        at: Option<Cursor>,
    ) -> Result<(PathBuf, Resumed, SessionClaim), ApiError> {
        let (Resumed { id: reference, .. }, claim) = self.claim_new(id).await?;
        let live = match self.live(source) {
            Some(hosted) => Some(
                request(&hosted.requests, source, |reply| Request::Transcript {
                    reply,
                })
                .await?,
            ),
            None => None,
        };
        let storage = self.params.storage.clone();
        let source = source.clone();
        let (session, claim, cwd) =
            blocking(move || fork_stored(&source, live, cwd, at.as_ref(), claim, &storage))
                .await??;
        let resumed = Resumed::stored(reference, session);
        Ok((cwd, resumed, claim))
    }

    /// A fresh session, under the id the client proposed if it did. An id
    /// that is live here, claimed by another process or stored is taken.
    async fn claim_new(&self, id: Option<SessionId>) -> Result<(Resumed, SessionClaim), ApiError> {
        let storage = self.params.storage.clone();
        let Some(id) = id else {
            let claim = SessionClaim::fresh(&storage);
            return Ok((Resumed::empty(SessionRef::from(claim.id())), claim));
        };
        let taken = rejected(
            RejectCode::SessionExists,
            &format!("{SESSION_EXISTS}: {id}"),
        );
        let reference: SessionRef = id
            .0
            .parse()
            .map_err(|_| rejected(RejectCode::InvalidValue, &format!("{BAD_SESSION_ID}: {id}")))?;
        if self.live(&id).is_some() {
            return Err(taken);
        }
        let proposed = reference.id();
        let claim = blocking(move || {
            let claim = SessionClaim::acquire(proposed, &storage).ok()?;
            (!StoredSession::exists(proposed, &storage)).then_some(claim)
        })
        .await?
        .ok_or(taken)?;
        Ok((Resumed::empty(reference), claim))
    }

    /// Every refusal comes from here, before the factory starts MCP servers,
    /// before a plan file exists and before a fork is written. `planned` is the
    /// plan file the session was stored with.
    async fn admit(
        &self,
        config: StartConfig,
        mcp_servers: &[McpServerConfig],
        planned: Option<PathBuf>,
    ) -> Result<Start, ApiError> {
        mcp::check(mcp_servers)?;
        let thinking = config.thinking.as_deref().map(parse_thinking).transpose()?;
        let model_policy = self.params.factory.model_policy();
        let model = match &config.model {
            // The user of a TUI waits for his screen.
            Some(spec) if self.params.is_tui => Some(model_now(spec, &model_policy)?),
            Some(spec) => Some(resolve_model(spec, &model_policy).await?),
            None => None,
        };
        let plans = Plans::new(self.params.storage.clone(), planned);
        let path = match config.mode.as_ref().and_then(named_plan) {
            Some(plan) => Some(plans.check(plan).await),
            None => None,
        };
        let mode = config.mode.map(|mode| runnable_mode(mode, path));
        Ok(Start {
            model_policy,
            model,
            thinking,
            mode: mode.transpose()?,
            fast: config.fast,
            workflow: config.workflow,
            yolo: config.yolo,
            context_window: config.context_window,
            plans,
        })
    }

    async fn spawn(&self, launch: Launch) -> Result<SessionInfo, ApiError> {
        let Launch {
            cwd,
            mut resumed,
            claim,
            is_on_disk,
            policy,
            start,
            mcp_servers,
        } = launch;
        let Start {
            model_policy,
            model,
            thinking,
            mode,
            fast,
            workflow,
            yolo,
            context_window: asked_cap,
            plans,
        } = start;
        let session = SessionId(resumed.id.to_string());
        let chat = resumed.id.id();
        resumed.history = opened_history(mem::take(&mut resumed.history), chat);
        let mut history_cwd = None;
        let mut lost_plan = None;
        if let Some(stored) = resumed.session.as_mut().map(Arc::make_mut) {
            let ran_in = PathBuf::from(&stored.cwd);
            history_cwd = ran_in.is_absolute().then_some(ran_in);
            stored.set_cwd(cwd.to_string_lossy().into_owned());
            lost_plan = stored::drop_lost_plan(&mut stored.meta);
        }
        let stored = resumed.session.clone();
        let context_cap = asked_cap.or_else(|| stored.as_ref()?.meta.context_window);
        let picked = thinking.or_else(|| {
            let meta = &stored.as_ref()?.meta;
            meta.thinking.filter(|_| meta.thinking_explicit)
        });
        let cell = Arc::new(ArcSwap::from_pointee(cwd.to_string_lossy().into_owned()));
        let usage = usage_log(&self.params.storage, chat, Arc::clone(&cell));
        let history = resumed.history.clone();
        let mut setup = self
            .params
            .factory
            .setup(SetupRequest {
                cwd: cwd.clone(),
                resumed,
                mcp_servers,
            })
            .await?;
        setup.model_policy = Arc::clone(&model_policy);
        let mut notices = Vec::new();
        if self.params.settings.tells_open_trust {
            let faults = setup.permissions_config.faults.iter();
            notices.extend(faults.map(|fault| sanitize_message(fault)));
        }
        notices.extend(lost_plan);
        match (model, &stored) {
            (Some(model), _) => setup.model = model,
            (None, Some(stored)) => {
                let (model, can_wait) = (&mut setup.model, !self.params.is_tui);
                let kept = stored::keep_model(model, stored, &model_policy, can_wait);
                notices.extend(kept.await);
            }
            (None, None) => {}
        }
        let configured = setup.defaults;
        setup.defaults.thinking =
            picked.or_else(|| setup.defaults.thinking_for(&setup.model.spec()));
        let meta = stored.as_ref().map(|stored| &stored.meta);
        if let Some(fast) = fast.or_else(|| meta.map(|meta| meta.fast)) {
            setup.defaults.fast = fast;
        }
        if let Some(workflow) = workflow.or_else(|| meta.map(|meta| meta.workflow)) {
            setup.defaults.workflow = workflow;
        }
        let mode = mode.unwrap_or_else(|| meta.map_or(Mode::Build, stored::mode));
        let mode = with_plan_file(mode, &self.params.storage)?;
        let start_mode = agent_mode(&mode)?;
        let (trust, place) = {
            let project = setup.project_config.clone();
            let cwd = cwd.clone();
            let storage = self.params.storage.clone();
            let look = move || (trust::state(&project, &cwd, &storage), Place::at(&cwd));
            blocking(look).await?
        };
        let project_answers = trust::project_answers(&trust);
        if self.params.settings.tells_open_trust {
            notices.extend(trust.open_notice());
        }
        let (raise, raised) = unbounded_channel();
        // With the plugin off no session has the tool, whoever calls it.
        let has_question = setup.registry.has(QUESTION_TOOL_NAME);
        if has_question && matches!(policy.questions, QuestionMode::Ask) {
            let tool = question_tool(raise, self.params.lua.clone());
            setup.local_tools = with_tool(&setup.local_tools, QUESTION_TOOL_NAME, tool);
        }
        let commands = SessionCommands::discover(
            self.params.settings.custom_commands,
            cwd.clone(),
            setup.mcp_handle.as_deref(),
        )
        .await;
        let model = setup.model.clone();
        let (defaults, mcp) = (setup.defaults, setup.mcp_handle.as_deref().cloned());
        let models = self.params.models.clone();
        let lists = Lists::new(models, mcp.clone(), setup.mcp_error.take());
        let settings = self.params.settings.clone();
        let shells = Shells::new(setup.config.clone(), settings.retained_bytes);
        let quotas = Quotas::new(setup.timeouts);
        let window = setup.model.context_window;
        let context_window = context_cap.map_or(window, |cap| cap.min(window));
        let wakes = matches!(policy.background, BackgroundMode::Wake);
        let registry = Arc::clone(&setup.registry);
        let tool_output_lines = setup.tool_output_lines;
        let (runtime, events) = SessionRuntime::spawn(RuntimeParams {
            setup,
            policy,
            mode: start_mode.clone(),
            lua: self.params.lua.clone(),
            connector: self.params.factory.connector(),
            usage: Some(usage),
            ends_without_model: self.params.settings.ends_without_model,
        })
        .await;
        // The agent reads the cap of a stored session itself, and no other.
        runtime.cap_context(context_cap);
        let writer = self.writer();
        let is_stored = stored.is_some();
        let is_served = settings.folder.is_some();
        // Nobody over a wire gets the rights that somebody else gave the session.
        let restores_rights = self.params.is_tui && !is_served;
        if let Some(stored) = stored.as_ref().filter(|_| restores_rights) {
            let permissions = runtime.permissions();
            permissions.load_session_rules(rules_from_stored(&stored.meta.session_rules));
            permissions.set_session_yolo(stored.meta.yolo);
        }
        let (recorder, unpriced) = Recorder::open(Recording {
            is_lasting: self.params.is_tui || is_served,
            restores_rights,
            claim,
            stored,
            is_on_disk,
            cwd: cwd.clone(),
            model: model.clone(),
            transcript: Arc::clone(runtime.transcript()),
            mailbox: runtime.mailbox().clone(),
            permissions: Arc::clone(runtime.permissions()),
            spend: runtime.spend().clone(),
            writer: Arc::downgrade(&writer),
        });
        if self.registry.blanks().remove(&chat) {
            recorder.delete_emptied();
        }
        let settled = recorder.session().filter(|_| is_stored);
        let earlier = match &settled {
            Some(settled) => {
                let mailbox = runtime.mailbox().clone();
                let queued_end = move |call: &str| mailbox.queued_end(call);
                let budget = settings.earlier_bytes;
                earlier::told(settled, &history, &registry, queued_end, budget).await
            }
            None => Vec::new(),
        };
        let rows = Rows::new(self.params.lua.clone(), registry, tool_output_lines);
        let weak_recorder = recorder.downgrade();
        let carried = settled.map(|settled| carried(&settled, unpriced));
        let opening = Opening {
            session: session.clone(),
            cwd: cwd.clone(),
            place,
            model: model.spec(),
            mode,
            defaults,
            configured,
            notices,
            is_thinking_picked: picked.is_some(),
            commands,
            mcp,
            lists,
            shells,
            quotas,
            storage: self.params.storage.clone(),
            usage_cwd: self.params.is_tui.then_some(cell),
            history,
            earlier,
            rows,
            context_window,
            context_cap,
            carried,
            project_answers,
            settings,
            lua: self.params.lua.clone(),
            ui: self
                .params
                .lua
                .clone()
                .and_then(|lua| self.windows(lua, chat)),
            wakes,
            recorder,
            writer: self.params.writer.is_none().then_some(writer),
        };
        // The spawn mode only reaches plugins. A background wake runs in the
        // agent's own mode, which only a switch sets.
        if matches!(start_mode, AgentMode::Plan(_)) {
            runtime.switch_mode(start_mode);
        }
        if let Some(on) = yolo {
            runtime.permissions().set_session_yolo(Some(on));
        }
        let (requests, inbox) = unbounded_channel();
        let registration = Registration {
            registry: Arc::downgrade(&self.registry),
            requests: requests.downgrade(),
        };
        let hosted = Hosted {
            cwd,
            history_cwd,
            requests,
            model_policy,
            plans,
            sends: Arc::default(),
            recorder: weak_recorder,
        };
        let info = self.session_info(session.clone(), &hosted);
        // Before the driver runs, so even one that ends at once finds its
        // entry to remove.
        self.registry.sessions().insert(session, hosted);
        tokio::spawn(Driver::new(opening, runtime, events, raised, inbox, registration).run());
        Ok(info)
    }

    /// [`SessionApi::open`] for a tab whose session the last host of this process had. Nobody
    /// picked it just now, so `maki -c` goes on with the same one as before.
    pub async fn open_again(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        self.open_as(req, false).await
    }

    /// What waited as the last process let go of `session`, and stands in its box since it
    /// opened here: the draft alone, and the prompts behind it. For a run with nobody there
    /// to press Enter.
    pub fn waited(&self, session: &SessionId) -> Option<(Draft, Vec<String>)> {
        self.live(session)?.recorder.upgrade()?.waited()
    }

    async fn open_as(&self, req: OpenSession, is_pick: bool) -> Result<SessionInfo, ApiError> {
        let launch = match req {
            OpenSession::New {
                id,
                cwd,
                policy,
                config,
                mcp_servers,
            } => {
                let cwd = self.in_folder(cwd).await?;
                let (resumed, claim) = self.claim_new(id).await?;
                let start = self.admit(config, &mcp_servers, None).await?;
                Launch {
                    cwd,
                    resumed,
                    claim,
                    is_on_disk: false,
                    policy,
                    start,
                    mcp_servers,
                }
            }
            OpenSession::Resume {
                id,
                cwd,
                policy,
                config,
                mcp_servers,
            } => {
                let cwd = match cwd {
                    Some(cwd) => Some(self.in_folder(cwd).await?),
                    None => None,
                };
                // The frame it opened with holds (decision 6).
                if let Some(hosted) = self.live(&id)
                    && self.stays(&id, &hosted).await
                {
                    return Ok(self.session_info(id, &hosted));
                }
                let reference = session_ref(&id)?;
                let stored = reference.id();
                let still_open = self.registry.find(stored);
                if still_open.is_some_and(|(_, hosted)| hosted.live()) {
                    return Err(ApiError::AlreadyOpen { session: id });
                }
                let unsaved = self.unsaved(stored);
                let is_on_disk = unsaved.is_none();
                let (session, claim) = match unsaved {
                    Some((session, claim)) => (Arc::unwrap_or_clone(session), claim),
                    None => {
                        let storage = self.params.storage.clone();
                        blocking(move || StoredSession::claim_and_load(stored, &storage))
                            .await?
                            .map_err(|e| storage_error(&id, &e))?
                    }
                };
                let cwd = match cwd {
                    Some(cwd) => cwd,
                    None => self.in_folder(PathBuf::from(&session.cwd)).await?,
                };
                let planned = session.meta.plan_path.clone().map(PathBuf::from);
                let start = self.admit(config, &mcp_servers, planned).await?;
                // There is somebody to ask, so a person opened it.
                if is_pick && matches!(policy.questions, QuestionMode::Ask) {
                    let (claim, cwd) = (claim.clone(), cwd.clone());
                    blocking(move || stored::note_opened(&claim, &cwd)).await?;
                }
                Launch {
                    cwd,
                    resumed: Resumed::stored(reference, session),
                    claim,
                    is_on_disk,
                    policy,
                    start,
                    mcp_servers,
                }
            }
            OpenSession::Fork {
                source,
                id,
                cwd,
                at,
                policy,
                config,
                mcp_servers,
            } => {
                let cwd = match cwd {
                    Some(cwd) => Some(self.in_folder(cwd).await?),
                    None => self.params.settings.folder.clone(),
                };
                // The plan it copies from its source goes where plans are kept, so
                // it knows none elsewhere.
                let mut start = self.admit(config, &mcp_servers, None).await?;
                let (cwd, resumed, claim) = self.fork(&source, id, cwd, at).await?;
                // No client knows that copy, so one that asks for plan mode without a
                // file goes on with it.
                let copy = resumed.session.as_ref();
                let is_planning = copy.is_some_and(|copy| copy.meta.mode == Some(StoredMode::Plan));
                if is_planning && start.mode == Some(Mode::Plan { path: None }) {
                    start.mode = None;
                }
                Launch {
                    cwd,
                    resumed,
                    claim,
                    is_on_disk: true,
                    policy,
                    start,
                    mcp_servers,
                }
            }
        };
        self.spawn(launch).await
    }
}

#[async_trait]
impl SessionApi for LocalHost {
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        self.open_as(req, true).await
    }

    async fn list(&self, mut filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        if let Some(cwd) = filter.cwd.take() {
            filter.cwd = Some(self.listed_folder(cwd).await?);
        }
        if filter.last_only {
            let last = self.last_opened(filter.cwd).await?;
            return Ok(last.into_iter().collect());
        }
        let live: Vec<(SessionId, Hosted)> = self
            .registry
            .sessions()
            .iter()
            .filter(|(_, hosted)| hosted.live())
            .map(|(id, hosted)| (id.clone(), hosted.clone()))
            .collect();
        let mut summaries = Vec::new();
        for (id, hosted) in &live {
            let Ok(summary) =
                request(&hosted.requests, id, |reply| Request::Summary { reply }).await
            else {
                continue;
            };
            if filter.cwd.as_ref().is_some_and(|cwd| *cwd != summary.cwd) {
                continue;
            }
            summaries.push(SessionSummary {
                id: id.clone(),
                cwd: summary.cwd,
                title: summary.title,
                updated_at: Some(summary.updated_at),
                state: Some(summary.state),
                needs_input: summary.needs_input,
            });
        }
        if filter.live_only {
            return Ok(summaries);
        }
        let storage = self.params.storage.clone();
        let cwd = filter.cwd.map(|cwd| cwd.to_string_lossy().into_owned());
        let stored = blocking(move || match cwd {
            Some(cwd) => StoredSession::list(&cwd, &storage),
            None => StoredSession::list_all(&storage),
        })
        .await?
        .map_err(|e| internal(&e))?;
        summaries.extend(
            stored
                .into_iter()
                .map(|stored| SessionSummary {
                    id: SessionId(stored.id.to_string()),
                    cwd: PathBuf::from(stored.cwd),
                    title: Some(stored.title),
                    updated_at: Some(stored.updated_at.saturating_mul(MS_PER_SECOND)),
                    state: None,
                    needs_input: false,
                })
                .filter(|summary| live.iter().all(|(id, _)| *id != summary.id)),
        );
        Ok(summaries)
    }

    /// A model switch is checked here, against the session's model policy,
    /// so warming the catalog holds up no other session, and so is a path, whose
    /// disk may never answer. The session's later commands wait for it, since
    /// commands apply in the order they were sent.
    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        // Never closed. A host that leaves lets no command in, so one waits here
        // until the process ends, and its client sends it to the next host.
        let on_its_way = self.commands.acquire().await;
        let session = self.subscription(sub)?;
        let hosted = self.hosted(&session).await?;
        let acked = hosted.take(&session, sub.clone(), key, cmd).await?;
        // An ack can wait for a plugin or a disk, and a cancel sent after it must not.
        drop(on_its_way);
        answered(&hosted.requests, acked, &session).await?
    }

    /// The driver registers the subscription it hands out.
    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        let SubscribeRequest {
            session,
            subscriber,
            resume,
            rebind,
        } = req;
        let hosted = self.hosted(&session).await?;
        request(&hosted.requests, &session, |reply| Request::Subscribe {
            subscriber,
            resume,
            rebind,
            reply,
        })
        .await
    }

    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        let session = self.subscription(sub)?;
        let Some(hosted) = self.live(&session) else {
            return Ok(());
        };
        let detached = request(&hosted.requests, &session, |reply| Request::Detach {
            subscription: sub.clone(),
            reply,
        })
        .await;
        // A session that ended took its subscription with it.
        detached.unwrap_or(Ok(()))
    }

    /// The driver leaves the registry before it answers, so opening the
    /// session again right after opens it anew.
    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        let hosted = self.hosted(&id).await?;
        request(&hosted.requests, &id, |reply| Request::Close {
            plugins: SessionEndReason::Delete,
            reason: EndReason::Closed,
            reply,
        })
        .await
    }

    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        let live = self.live(&id);
        if let Some(hosted) = &live {
            request(&hosted.requests, &id, |reply| Request::Close {
                plugins: SessionEndReason::Delete,
                reason: EndReason::Deleted,
                reply,
            })
            .await?;
        }
        let stored = session_ref(&id)?.id();
        let storage = self.params.storage.clone();
        // Its first write may be the one that failed.
        let existed = self.writer().owes(stored)
            || blocking(move || StoredSession::exists(stored, &storage)).await?;
        // Through the writer, which may still try a write that failed, and
        // would bring the session back.
        let (done, deleted) = oneshot::channel();
        self.writer().delete(stored, None, move |result| {
            let _ = done.send(result);
        });
        let deleted = deleted.await.map_err(|e| internal(&e))?;
        deleted.map_err(|e| storage_error(&id, &e))?;
        // A session closed before its first turn was never written.
        match existed || live.is_some() {
            true => Ok(()),
            false => Err(not_found(&id)),
        }
    }

    async fn files(&self, search: FileSearch) -> Result<FoundFiles, ApiError> {
        self.find_files(search).await
    }

    fn info(&self) -> HostInfo {
        HostInfo {
            version: VERSION.into(),
        }
    }
}

async fn request<T>(
    requests: &UnboundedSender<Request>,
    session: &SessionId,
    make: impl FnOnce(oneshot::Sender<T>) -> Request,
) -> Result<T, ApiError> {
    let answer = post(requests, session, make)?;
    answered(requests, answer, session).await
}

/// What the session answers to a request. One that was on its way as the session's task
/// went is dropped by nobody while somebody may still send others, so its answer alone
/// would be waited for in vain.
async fn answered<T>(
    requests: &UnboundedSender<Request>,
    mut answer: oneshot::Receiver<T>,
    session: &SessionId,
) -> Result<T, ApiError> {
    tokio::select! {
        biased;
        told = &mut answer => told.ok(),
        () = requests.closed() => answer.try_recv().ok(),
    }
    .ok_or_else(|| ended(session))
}

/// [`request`] without the wait for its answer.
fn post<T>(
    requests: &UnboundedSender<Request>,
    session: &SessionId,
    make: impl FnOnce(oneshot::Sender<T>) -> Request,
) -> Result<oneshot::Receiver<T>, ApiError> {
    let (reply, answer) = oneshot::channel();
    requests.send(make(reply)).map_err(|_| ended(session))?;
    Ok(answer)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    task::spawn_blocking(work).await.map_err(|e| internal(&e))
}

/// Writes the fork of `source` cut at `at`, and says where it runs: `cwd`,
/// or where the source runs. A `live` source gives the history its clients
/// were told, which may be ahead of storage. It forks from the live
/// session's own copy, so tool outputs and meta that are not saved yet come
/// along too. A source that is only stored forks from storage, under the
/// ids a reopen gives it.
fn fork_stored(
    source: &SessionId,
    live: Option<Transcript>,
    cwd: Option<PathBuf>,
    at: Option<&Cursor>,
    claim: SessionClaim,
    storage: &StateDir,
) -> Result<(StoredSession, SessionClaim, PathBuf), ApiError> {
    let source_id = session_ref(source)?.id();
    let (mut base, mut messages, ran_in, measured) = match live {
        Some(transcript) => {
            let ran_in = transcript.cwd;
            let base = match transcript.kept {
                Some(kept) => Arc::unwrap_or_clone(kept),
                None => match StoredSession::read_only(source_id, storage) {
                    Ok(stored) => stored,
                    Err(e) if e.is_not_found() => {
                        StoredSession::new(&transcript.model, &ran_in.to_string_lossy())
                    }
                    Err(e) => return Err(storage_error(source, &e)),
                },
            };
            // The copy may be behind the history, so the live measure is
            // the one that covers it.
            (base, transcript.messages, ran_in, transcript.context_size)
        }
        None => {
            let mut stored = StoredSession::read_only(source_id, storage)
                .map_err(|e| storage_error(source, &e))?;
            let mut messages = stored.drain_messages();
            name_stored(&mut messages, source_id);
            let ran_in = PathBuf::from(&stored.cwd);
            let measured = stored.meta.context_size;
            (stored, messages, ran_in, measured)
        }
    };
    let keep = cut_at(&messages, at, |message| message)?;
    let context_size = cut_size(&messages, keep, measured);
    let kept: HashSet<String> = messages[..keep].iter().flat_map(tool_use_ids).collect();
    // A live copy can be ahead of what its clients were told, and holds nothing
    // of a stored one, whose messages are all here.
    let gone: HashSet<String> = messages[keep..]
        .iter()
        .chain(base.messages())
        .flat_map(tool_use_ids)
        .filter(|call| !kept.contains(call))
        .collect();
    // Nothing runs in the copy, so no running work is among the roots.
    let roots = unnamed_tasks(&base, &gone);
    let (kept, cut) = messages.split_at(keep);
    let told_or_not = Arc::clone(base.shared_messages());
    owe_cut_answers(&mut base.meta, kept, cut.iter().chain(&*told_or_not));
    messages.truncate(keep);
    // Ahead of the fork, which can take its title from the first prompt.
    base.replace_messages(messages);
    let cwd = cwd.unwrap_or(ran_in);
    let mut fork = base
        .fork(claim.id(), &cwd.to_string_lossy(), storage)
        .map_err(|e| internal(&e))?;
    // The copy seeds its gauge from this, and the source's full size on a
    // shorter copy would compact it on its first prompt.
    fork.meta.context_size = context_size;
    if !gone.is_empty() {
        remove_calls(&mut fork, &gone, roots);
    }
    fork.save(&claim, storage).map_err(|e| internal(&e))?;
    Ok((fork, claim, cwd))
}

/// How many of `messages` a fork that names no cursor keeps, each read as
/// `message` reads it: all of them, or those ahead of a call that still waits
/// for its result.
pub fn last_cut<T>(messages: &[T], message: impl Fn(&T) -> &Message) -> usize {
    let is_whole = |held: &T| !message(held).has_tool_calls();
    messages.iter().rposition(is_whole).map_or(0, |at| at + 1)
}

/// How many of `messages` a cut at `at` keeps, each read as `message`
/// reads it. A cut never splits a tool call from its result, and `None`
/// cuts at the [`last_cut`].
fn cut_at<T>(
    messages: &[T],
    at: Option<&Cursor>,
    message: impl Fn(&T) -> &Message,
) -> Result<usize, ApiError> {
    let Some(at) = at else {
        return Ok(last_cut(messages, message));
    };
    let index = messages
        .iter()
        .position(|held| message(held).message_id.as_ref() == Some(&at.message.0))
        .ok_or_else(|| rejected(RejectCode::InvalidCursor, UNKNOWN_MESSAGE))?;
    let keep = match &at.side {
        CursorSide::Before => index,
        CursorSide::After => index + 1,
    };
    if keep > 0 && message(&messages[keep - 1]).has_tool_calls() {
        return Err(rejected(RejectCode::CursorNotCuttable, CUT_AT_A_CALL));
    }
    Ok(keep)
}

/// The history a session opens with from `messages` as stored. They are
/// named by [`name_stored`] before the restore repairs them, so the names
/// follow the file and every holder of it reads them alike. What the repair
/// adds is named fresh, so the host and the agent know every message by
/// one id.
pub(super) fn opened_history(mut messages: Vec<Message>, session: MakiId) -> Vec<Message> {
    name_stored(&mut messages, session);
    let mut restored = History::restored(messages).into_vec();
    for message in restored.iter_mut().filter(|m| m.message_id.is_none()) {
        message.message_id = Some(mint());
    }
    restored
}

/// Names the messages a session stored before ids were kept, see
/// [`stored_message_id`], so every reopen gives the same ids and the next
/// save stores them.
fn name_stored(messages: &mut [Message], session: MakiId) {
    let names: Vec<Option<String>> = {
        let taken = taken_names(messages);
        messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                message
                    .message_id
                    .is_none()
                    .then(|| unused_name(&taken, session, index))
            })
            .collect()
    };
    for (message, name) in messages.iter_mut().zip(names) {
        if name.is_some() {
            message.message_id = name;
        }
    }
}

/// The id the message at `index` of `messages` goes by: its own, or for one
/// stored before ids were kept `<session>-<index>`, its place in the file.
/// A name another message holds is never given twice, so a file that mixes
/// both gets the first free `-<n>` after it instead. `session` is the
/// canonical id, not how the client wrote it: a UUID and its base58 form
/// name the same session and must give the same message ids.
pub fn stored_message_id(messages: &[Message], session: MakiId, index: usize) -> Option<String> {
    let message = messages.get(index)?;
    Some(match &message.message_id {
        Some(id) => id.clone(),
        None => unused_name(&taken_names(messages), session, index),
    })
}

fn taken_names(messages: &[Message]) -> HashSet<&str> {
    messages
        .iter()
        .filter_map(|message| message.message_id.as_deref())
        .collect()
}

fn unused_name(taken: &HashSet<&str>, session: MakiId, index: usize) -> String {
    let base = format!("{session}{STORED_ID_SEPARATOR}{index}");
    let mut name = base.clone();
    let mut suffix = 0;
    while taken.contains(name.as_str()) {
        suffix += 1;
        name = format!("{base}{STORED_ID_SEPARATOR}{suffix}");
    }
    name
}

/// Like `/model`: a spec the policy does not allow, or no provider serves
/// once the catalog is warm, is refused.
async fn resolve_model(spec: &str, policy: &ModelPolicy) -> Result<Model, ApiError> {
    Model::from_spec_with_policy(spec, policy)
        .await
        .map_err(|e| rejected(RejectCode::UnknownModel, &format!("{spec}: {e}")))
}

/// Like [`resolve_model`] without warming the catalog, for an open that must not wait
/// behind it.
fn model_now(spec: &str, policy: &ModelPolicy) -> Result<Model, ApiError> {
    let refused =
        |reason: &dyn Display| rejected(RejectCode::UnknownModel, &format!("{spec}: {reason}"));
    if !policy.allows(spec) {
        return Err(refused(&NOT_ALLOWED));
    }
    Model::from_spec(spec).map_err(|e| refused(&e))
}

/// The usage ledger of the session `id`, beside its file. It names each round's
/// project by what `cwd` holds then.
fn usage_log(storage: &StateDir, id: MakiId, cwd: Arc<ArcSwap<String>>) -> Arc<UsageLog> {
    Arc::new(UsageLog::new(storage.path().join(SESSIONS_DIR), id, cwd))
}

/// What background work thinks with, from the session's settings.
fn chat_options(defaults: &SessionDefaults) -> RequestOptions {
    RequestOptions {
        thinking: defaults
            .thinking
            .map(ThinkingConfig::from)
            .unwrap_or_default(),
        fast: defaults.fast,
        ..RequestOptions::default()
    }
}

fn parse_thinking(setting: &str) -> Result<StoredThinking, ApiError> {
    StoredThinking::parse_setting(setting)
        .map_err(|e| rejected(RejectCode::InvalidValue, &format!("{BAD_THINKING}: {e}")))
}

/// Starts a fresh plan file for a plan mode the client left unnamed, since a
/// remote client cannot name a file on the host.
fn with_plan_file(mode: Mode, storage: &StateDir) -> Result<Mode, ApiError> {
    match mode {
        Mode::Plan { path: None } => {
            let path = new_plan_path(storage).map_err(|e| internal(&e))?;
            Ok(Mode::Plan { path: Some(path) })
        }
        named => Ok(named),
    }
}

/// Refuses a mode this host cannot run or a client may not ask for, before
/// anything is set up for it. `path` is what the host found of the plan file the
/// client named.
fn runnable_mode(mode: Mode, path: Option<Found>) -> Result<Mode, ApiError> {
    match mode {
        Mode::Plan { path: Some(_) } => Ok(Mode::Plan {
            path: Some(looked_up(path)?),
        }),
        mode => Ok(mode),
    }
}

/// What the host found of a path a command names, which it looks up for each.
fn looked_up(path: Option<Found>) -> Found {
    path.unwrap_or_else(|| Err(internal(&UNRESOLVED_PATH)))
}

fn agent_mode(mode: &Mode) -> Result<AgentMode, ApiError> {
    match mode {
        Mode::Build => Ok(AgentMode::Build),
        Mode::Plan { path: Some(path) } => Ok(AgentMode::Plan(path.clone())),
        Mode::Plan { path: None } => Err(internal(&NO_PLAN_FILE)),
    }
}

fn with_tool(tools: &LocalTools, name: &str, tool: LocalTool) -> LocalTools {
    let mut tools = HashMap::clone(tools);
    tools.insert(name.to_owned(), tool);
    Arc::new(tools)
}

/// Host ids are `MakiId`s, never reused even across restarts.
fn mint() -> String {
    MakiId::generate().to_string()
}

fn session_ref(id: &SessionId) -> Result<SessionRef, ApiError> {
    id.0.parse().map_err(|_| not_found(id))
}

fn storage_error(session: &SessionId, error: &SessionError) -> ApiError {
    if error.is_not_found() {
        not_found(session)
    } else if error.is_busy() {
        ApiError::AlreadyOpen {
            session: session.clone(),
        }
    } else {
        internal(error)
    }
}

fn internal(error: &impl ToString) -> ApiError {
    ApiError::Internal {
        message: error.to_string(),
    }
}

fn not_found(session: &SessionId) -> ApiError {
    ApiError::NotFound {
        session: session.clone(),
    }
}

fn ended(session: &SessionId) -> ApiError {
    ApiError::Ended {
        session: session.clone(),
    }
}

fn not_subscribed(subscription: &SubscriptionId) -> ApiError {
    ApiError::NotSubscribed {
        subscription: subscription.clone(),
    }
}

fn rejected(code: RejectCode, message: &str) -> ApiError {
    ApiError::Rejected {
        code,
        message: message.into(),
    }
}

fn unsupported(feature: &str) -> ApiError {
    ApiError::Unsupported {
        feature: feature.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::BTreeMap;
    #[cfg(target_os = "linux")]
    use std::ffi::OsStr;
    use std::fs;
    use std::future::{pending, ready};
    use std::iter;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::slice;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::future::join_all;
    use futures::{FutureExt, StreamExt};
    use maki_agent::permissions::PermissionCheck;
    use maki_agent::tools::test_support::mock_tool;
    use maki_agent::tools::{
        DescriptionContext, ParseError, Tool, ToolAudience, ToolInvocation, ToolRegistry,
        ToolSource,
    };
    use maki_agent::{AgentSeed, Cutter, TaskEnd, ToolOutput};
    use maki_config::{ModelDefaults, ToolKey, install_model_settings};
    use maki_lua::test_support::{BundledLoad, load_source_as_bundled};
    use maki_lua::{Interaction, PluginHost};
    use maki_protocol::{
        AskAnswer, AskId, AskKinds, CancelTarget, ClientInfo, ClientKind, DraftWriters,
        ExcludedTools, MessageId, Origin, PermissionAnswer, PlanFile, PromptInput, QueueItemId,
        QueuedWork, Sequenced, SessionConfig, SessionEvent, SessionView, TokenUsage, ToolCall,
        ToolCallId, ToolStatus, Unread,
    };
    use maki_providers::provider::{BoxFuture as ProviderFuture, Provider};
    use maki_providers::{
        AgentError, ContentBlock, ModelInfo, ProviderEvent, RequestOptions, Role, StopReason,
        StreamResponse, TaskAnswer, TaskSettled, Timeouts,
    };
    use maki_storage::plans::plans_dir;
    use maki_storage::sessions::{DATA_DIR, Effort, StoredSubagent};
    use maki_storage::usage::{flush, usage_scan};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time;

    use super::acks::ACK_CACHE_CAP;
    use super::paths::{DISK_IS_SILENT, NOT_A_PLAN_FILE};
    use super::*;
    use crate::asks::DISK_LIMIT;
    use crate::asks::tests::{hang_the_disk, with_one_disk_thread};
    use crate::projection::spent_by_model;
    use crate::testing::{
        Case, EXCLUDED_MODEL, ScriptedProvider, ScriptedStack, Turn, guarded_call, local_host,
    };

    const SESSION_GONE: &str = "session-gone";
    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const THIRD: &str = "k-3";
    const PLAN: &str = "plan.md";
    const KNOWN: &str = "the plan the session was stored with";
    const WRITE: &str = "write";
    const NO_GRANT: &str = "a folder the session moved to must still ask for a write";
    const DRAFT: &str = "half a thought";
    const CLIENT: &str = "host-tests";
    const REPLY: &str = "done";
    const GUARDED_CALL: &str = "toolu_guarded";
    const PROMPTED: &str = "m-prompt";
    const CALLING: &str = "m-calling";
    const NOT_ASKED: &str = "the run asks before it ends";
    const GRACE_MARGIN: Duration = Duration::from_secs(1);
    const OTHER_MODEL: &str = "scripted/recorded-model";
    const RESTORED_INPUT: u64 = 1234;
    const RESTORED_COST: f64 = 0.5;
    /// One the price table knows, and this host does not run.
    const CURATED_MODEL: &str = "anthropic/claude-sonnet-4-5";
    const ONE_PRICE: &str = "a client and the file must agree on what the session cost";
    const PANIC_STORED: &str = "an agent that panics must leave all it did on disk";
    const OVERTAKEN: &str = "a later command applied before an earlier one resolved";
    const ACK_TAKEN: &str = "drafts pushed out the ack of another command";
    /// Real time, since the test that waits on it runs on an unpaused clock.
    const HANG_GUARD: Duration = Duration::from_secs(10);
    const ANSWERED: &str = "m-answered";
    const KEPT_CONTEXT: u32 = 4321;
    const FORK_MEASURED_ALL: &str = "a fork at a cursor kept the source's whole measure";
    const NOT_CUT: &str = "the stream ended before the rewind's cut and its measure";
    const FOURTH: &str = "k-4";
    const FIFTH: &str = "k-5";
    const RUN_NEVER_ENDED: &str = "the stream ended before the run did";
    const NOT_REPAIRED: &str = "the open must close the call the file left open";
    const NAMED_TWICE: &str = "every message must have a name of its own";
    const NAMES_MOVED: &str = "a stored message must get the same name at every open";
    const TAB_DISAGREES: &str = "the tab must name a stored message as the host does";
    const CUT_UNNAMED: &str = "a rewind's reset must name the client that asked";
    const EMPTY_NAMED: &str = "the measure of a cut to nothing must name no message";
    const CUT_MISMEASURED: &str = "a cut that keeps the prompt must measure less than before";
    const RUN_NOT_CUT: &str = "a rewind must cut the open run before the history";
    const EMPTIED_KEPT: &str = "a rewind to nothing must take the session off disk";
    const UNTOLD_CALL: &str = "toolu_untold";
    const SUMMARIZED_CALL: &str = "toolu_summarized";
    const NESTED_TASK: &str = "session-nested";
    const NESTED_CALL: &str = "toolu_nested";
    const DEEP_TASK: &str = "session-deep";
    const DEEP_CALL: &str = "toolu_deep";
    const MONITOR_TASK: &str = "session-monitor";
    const MONITOR_CALL: &str = "toolu_monitor";
    const ANSWERS_NO_CALL: &str = "a fork must be owed no answer to a call it never made";
    const STAYS_DELETED: &str = "a deleted session must not come back with a write still owed";
    const QUEUED_WRITE_DELETED: &str = "the delete took what a prompt queued behind it stored";
    const END_UNTOLD: &str = "a rebind after the end must hear that the session ended";
    const NOT_THE_LIVE_ONE: &str = "a rebind must go on in the session opened since";
    const NOT_CAUGHT_UP: &str = "the stream ended before its catch-up";
    const TEST_PLUGIN: &str = "host-tests";
    const TASK_PLUGIN: &str = "task";
    const CHAT_DIR: &str = "chat";
    const TASK_PLUGIN_SRC: &str = include_str!("../../../plugins/task/init.lua");
    const BATCH_PLUGIN: &str = "batch";
    const BATCH_PLUGIN_SRC: &str = include_str!("../../../plugins/batch/init.lua");
    const DELEGATED_CALL: &str = "toolu_delegated";
    const TASK_PROMPT: &str = "find the cookie";
    const HELPER_TOOL: &str = "helper";
    const IN_WORKFLOW: &str = "opens subagents by a script";
    const NO_WORKFLOW: &str = "opens one subagent";
    const STOPPED_BY_USER: &str = "stopped by user";
    /// Both of the task plugin's resume hints say it.
    const RESUME_CALL: &str = "call task with ";
    const SETTLE_POLL: Duration = Duration::from_millis(10);
    const PARK_TOOL: &str = "park";
    const PARKED_CALL: &str = "toolu_parked";
    /// What the plugin's own cancel hook answers, see [`PARK_SRC`].
    const PARK_STOPPED: &str = "parked until it was stopped";
    const PARK_SRC: &str = r#"
-- Held, or the GC takes the callback and fails the wait.
local parked
maki.api.register_tool({
  name = "park",
  description = "moves to the background and waits there to be stopped",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    ctx:on_background(function()
      return "parked in the background"
    end)
    maki.async.on_cancel(function()
      ctx:finish({ llm_output = "parked until it was stopped" })
    end)
    local moved, err = ctx:background()
    if not moved then
      return { llm_output = err, is_error = true }
    end
    maki.async.await(1, function(done)
      parked = done
    end)
  end,
})
"#;
    const REFUSED_AND_KEPT: &str = "a refused fork must not be on disk";
    const TITLE_TOOL: &str = "title";
    const TITLE_SRC: &str = r#"
maki.api.register_tool({
  name = "title",
  description = "says how the session is called",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local session = { session = ctx:session_id() }
    local read = assert(maki.session.read(session))
    local exported = assert(maki.session.export(session))
    return read.title .. "\n" .. exported.title
  end,
})
"#;
    const ASK_TOOL: &str = "ask";
    const ASKING_CALL: &str = "toolu_asking";
    /// The call, the plugin session's one prompt, and the reply.
    const ASKING_REQUESTS: usize = 3;
    const ASK_SRC: &str = r#"
maki.api.register_tool({
  name = "ask",
  description = "asks a session of the plugin's own",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local sess = assert(maki.agent.session({ session = ctx:session_id(), name = "own" }))
    local reply, err = sess:prompt("look around")
    sess:close()
    if err then
      return { llm_output = err, is_error = true }
    end
    return reply.text
  end,
})
"#;
    const DELEGATE_TOOL: &str = "delegate";
    const DELEGATE_CALL: &str = "toolu_delegate";
    /// The call, its subagent, the session beside the chat and the reply.
    const DELEGATE_ROUNDS: usize = 4;
    const DELEGATE_SRC: &str = r#"
maki.api.register_tool({
  name = "delegate",
  description = "asks a subagent, and a session of the plugin's own",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local sub = assert(maki.agent.session(ctx, { name = "sub" }))
    assert(sub:prompt("look around"))
    sub:close()
    local own = assert(maki.agent.session({ session = ctx:session_id(), name = "own" }))
    assert(own:prompt("look around"))
    own:close()
    return "asked"
  end,
})
"#;
    const LEVELED: &str = "anthropic/claude-sonnet-4-6";
    const UNLEVELED: &str = "anthropic/claude-opus-4-6";
    const UNREACHED: &str = "anthropic/claude-haiku-4-5";
    const LEVELED_PROVIDER: &str = "anthropic";
    const HIGH: StoredThinking = StoredThinking::Effort {
        level: Effort::High,
    };
    const MEDIUM: StoredThinking = StoredThinking::Effort {
        level: Effort::Medium,
    };
    const LOW: StoredThinking = StoredThinking::Effort { level: Effort::Low };
    const PINNED_WINDOW: u32 = 77_000;
    const NOT_ONCE: &str = "the ledger must have each round once";
    const SPEND_MOVED: &str = "a session costs the same live, closed and opened again";
    const NOT_SEEN: &str = "the stream ended before the event the test waits for";
    const HUNG: &str = "the event the test waits for never came";
    const NOT_ONE_END: &str = "a moved call ends exactly once";
    const PARTIAL: &str = "half a reply";
    const ANSWER: &str = "the build is green";
    const REFUSED: &str = "the model refused";
    const CUT_NOTE_STORED: &str = "a run a stop cut short must leave its cut-off note on disk";
    const SESSION_KEPT: &str = "a failed run must not take back a session already on disk";
    const UNBORN_UNWRITTEN: &str = "a session no model answered must have no file";
    const BORN_KEEPS_PROMPTS: &str =
        "the first write must carry the prompt of the failed run before it";
    /// The failed run's and the answered one's.
    const PROMPTS_SENT: usize = 2;
    const SAVED_AS_IT_GOES: &str = "a crash must not take a whole run";

    fn host(provider: ScriptedProvider, state: &TempDir, settings: HostSettings) -> LocalHost {
        local_host(
            provider,
            StateDir::from_path(state.path().to_path_buf()),
            settings,
        )
    }

    fn scripted_host(script: Vec<Turn>, state: &TempDir) -> LocalHost {
        host(
            ScriptedProvider::new(script),
            state,
            HostSettings::default(),
        )
    }

    crate::every_case! {
        #[tokio::test(start_paused = true)]
        async fn the_api_suite_passes_on_a_local_host(case: Case) {
            let state = TempDir::new().unwrap();
            let cwd = TempDir::new().unwrap();
            let host = host(
                ScriptedProvider::new(case.script()),
                &state,
                case.settings(),
            );
            case.run(&host, cwd.path()).await;
        }
    }

    /// One that keeps its sessions as it does a tab's.
    fn tabs_host(script: Vec<Turn>, settings: HostSettings, state: &TempDir) -> LocalHost {
        let stack = Arc::new(ScriptedStack::new(ScriptedProvider::new(script)));
        let storage = StateDir::from_path(state.path().to_path_buf());
        LocalHost::new(HostParams {
            is_tui: true,
            settings,
            ..HostParams::new(stack, storage)
        })
    }

    crate::every_case! {
        #[tokio::test(start_paused = true)]
        async fn the_api_suite_passes_on_a_tabs_host(case: Case) {
            let state = TempDir::new().unwrap();
            let cwd = TempDir::new().unwrap();
            let host = tabs_host(case.script(), case.settings(), &state);
            case.run(&host, cwd.path()).await;
        }
    }

    /// Also if the model calls it by its name all the same. A tool of the user's own under
    /// that name answers by itself.
    #[test_case(Some(QUESTION_TOOL_NAME), 1 ; "on")]
    #[test_case(Some(CLIENT), 0 ; "one_of_the_users_own")]
    #[test_case(None, 0 ; "off")]
    #[tokio::test]
    async fn a_question_is_asked_only_if_its_plugin_is_on(plugin: Option<&str>, asked: usize) {
        let registry = ToolRegistry::new();
        if let Some(plugin) = plugin {
            let plugin = plugin.into();
            let tool = mock_tool(QUESTION_TOOL_NAME, ToolAudience::MAIN);
            registry.register(tool, ToolSource { plugin }).unwrap();
        }
        let input = json!({ "questions": [{ "question": DRAFT }] });
        let call = Turn::tool(CALLING, QUESTION_TOOL_NAME, input);
        let provider = ScriptedProvider::new(vec![call, Turn::Text(REPLY)]);
        let stack = ScriptedStack::with_registry(provider, Arc::new(registry));
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = LocalHost::new(HostParams::new(Arc::new(stack), storage));
        let open = OpenSession::New {
            id: None,
            cwd: cwd.path().to_path_buf(),
            policy: Policy {
                questions: QuestionMode::Ask,
                ..policy()
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let shows = AskKinds {
            question: true,
            ..AskKinds::default()
        };
        let mut subscription = attach(&host, &session, subscriber(shows)).await;
        send(&host, &subscription, FIRST, prompt()).await;

        let mut asks = 0;
        loop {
            let told = subscription.events.next().await.expect(NOT_SEEN);
            match told.event {
                SessionEvent::Ask { id: ask, .. } => {
                    asks += 1;
                    let answer = AskAnswer::Dismissed;
                    let answer = Command::Answer { ask, answer };
                    send(&host, &subscription, SECOND, answer).await;
                }
                SessionEvent::RunEnded { .. } => break,
                _ => {}
            }
        }
        assert_eq!(asks, asked);
    }

    /// A tool that reads another way in a workflow, like the one that opens subagents.
    struct ByWorkflow;

    impl Tool for ByWorkflow {
        fn name(&self) -> &str {
            HELPER_TOOL
        }

        fn description(&self, ctx: &DescriptionContext) -> Cow<'_, str> {
            let described = if ctx.workflow {
                IN_WORKFLOW
            } else {
                NO_WORKFLOW
            };
            described.into()
        }

        fn schema(&self) -> Value {
            json!({ "type": "object" })
        }

        fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
            unreachable!("the script calls no tool")
        }
    }

    /// Or the next run finds other tools than its own and loses the prompt cache, which
    /// the user is told.
    #[tokio::test]
    async fn a_compaction_keeps_the_tools_of_the_workflow() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let registry = ToolRegistry::new();
        let plugin = HELPER_TOOL.into();
        let source = ToolSource { plugin };
        registry.register(Arc::new(ByWorkflow), source).unwrap();
        let turns = vec![Turn::Text(REPLY), Turn::Text(REPLY), Turn::Text(REPLY)];
        let provider = ScriptedProvider::new(turns);
        let stack = ScriptedStack::with_registry(provider.clone(), Arc::new(registry));
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = LocalHost::new(HostParams::new(Arc::new(stack), storage));
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        let change = ConfigChange::Workflow { on: true };
        send(&host, &subscription, DRAFT, Command::Config { change }).await;

        let compact = Command::Compact { instructions: None };
        let mut told = Vec::new();
        for (key, work) in [(FIRST, prompt()), (SECOND, compact), (THIRD, prompt())] {
            send(&host, &subscription, key, work).await;
            told.extend(events_until(&mut subscription, root_run_ended).await);
        }

        assert_eq!(provider.requests(), 3);
        let notices = told.iter().filter_map(|told| match &told.event {
            SessionEvent::Notice { text, .. } => Some(text),
            _ => None,
        });
        assert_eq!(notices.collect::<Vec<_>>(), Vec::<&String>::new());
        host.close(session).await.unwrap();
    }

    /// The host has all of them, in this order, before it gets to the first.
    async fn send_at_once<'a>(
        host: &LocalHost,
        subscription: &Subscription,
        commands: impl IntoIterator<Item = (&'a str, Command)>,
    ) {
        let commands = commands.into_iter();
        join_all(commands.map(|(key, command)| send(host, subscription, key, command))).await;
    }

    /// A tab says each change ahead of the prompt it is for. The last two wait behind the
    /// first, and neither may join a run of the other workflow.
    #[tokio::test]
    async fn a_prompt_runs_in_the_workflow_it_was_sent_under() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let turns = vec![Turn::Text(REPLY), Turn::Text(REPLY), Turn::Text(REPLY)];
        let host = scripted_host(turns, &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        let workflow = |on| Command::Config {
            change: ConfigChange::Workflow { on },
        };
        let commands = [
            (FIRST, prompt()),
            (FOURTH, workflow(true)),
            (SECOND, prompt()),
            (FIFTH, workflow(false)),
            (THIRD, prompt()),
        ];
        send_at_once(&host, &subscription, commands).await;

        let (mut view, mut sent_under) = (SessionView::default(), Vec::new());
        let ended = |view: &SessionView| {
            let runs = view.root.runs.iter();
            runs.filter(|run| run.ended.is_some()).count()
        };
        while ended(&view) < 3 {
            let told = subscription.events.next().await.expect(RUN_NEVER_ENDED);
            view.apply(&told);
            if let SessionEvent::Queue { items } = &told.event
                && let Some(item) = items.last()
                && let QueuedWork::Prompt { workflow, .. } = &item.work
            {
                sent_under.push(*workflow);
            }
        }

        assert_eq!(sent_under, [false, true, false]);
        let shared = view.root.runs.iter().map(|run| run.cause.items().len());
        assert_eq!(shared.collect::<Vec<_>>(), [1, 1, 1]);
        host.close(session).await.unwrap();
    }

    /// The agent has the first one by then, so a steer waits behind it.
    #[tokio::test]
    async fn a_steer_queues_behind_the_prompt_that_runs() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = scripted_host(vec![Turn::Text(REPLY), Turn::Text(REPLY)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        let commands = [(FIRST, prompt()), (SECOND, Command::Steer { input })];
        send_at_once(&host, &subscription, commands).await;

        let queue = loop {
            let told = subscription.events.next().await.expect(NOT_SEEN);
            if let SessionEvent::Queue { items } = told.event
                && items.len() > 1
            {
                break items;
            }
        };
        let queue: Vec<_> = queue.into_iter().map(|item| item.id.0).collect();
        assert_eq!(queue, [FIRST, SECOND]);
        host.close(session).await.unwrap();
    }

    /// The second prompt comes with a new offer while the queue still lists the first.
    #[tokio::test]
    async fn a_run_is_not_offered_the_prompt_it_has() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = scripted_host(vec![Turn::Text(REPLY), Turn::Text(REPLY)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        let commands = [(FIRST, prompt()), (SECOND, prompt())];
        send_at_once(&host, &subscription, commands).await;

        let mut view = SessionView::default();
        for told in events_until(&mut subscription, root_run_ended).await {
            view.apply(&told);
        }
        let items = [FIRST, SECOND].map(|key| QueueItemId(key.into()));
        assert_eq!(view.root.runs[0].cause.items(), items);
        assert_eq!(view.root.transcript.len(), 4);
        host.close(session).await.unwrap();
    }

    /// The client hears that and still has it, so nobody else may bring it back.
    #[tokio::test]
    async fn a_refused_prompt_is_its_clients_to_keep() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = tabs_host(vec![Turn::Stall(PARTIAL)], HostSettings::default(), &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        let is_streaming =
            |told: &Sequenced| matches!(told.event, SessionEvent::MessageChunk { .. });
        events_until(&mut subscription, is_streaming).await;
        send(&host, &subscription, SECOND, Command::EndInput).await;

        let late = CommandKey(THIRD.into());
        let refused = host.send(&subscription.id, late, prompt()).await;
        assert_eq!(refused, Err(ended(&session)));
        host.close(session.clone()).await.unwrap();

        let stored = load(&state, &session).unwrap();
        assert_eq!(prompts(&stored), 1);
        let queued = &stored.meta.queued_messages;
        assert!(queued.is_empty(), "{queued:?}");
    }

    /// The session's rounds are billed in the folder from then on. Its permissions stay with
    /// the one it opened in, or a client could give the agent a folder by moving there.
    #[tokio::test]
    async fn a_session_moves_its_bill_but_not_its_grants() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let host = tabs_host(vec![Turn::Text(REPLY)], HostSettings::default(), &state);
        let (session, mut subscription) = detached(&host, &cwd).await;
        let elsewhere = TempDir::new().unwrap();
        send(&host, &subscription, FIRST, move_to(elsewhere.path())).await;
        send(&host, &subscription, SECOND, prompt()).await;
        next_run_end(&mut subscription).await;

        let id = session_ref(&session).unwrap().id();
        let elsewhere = elsewhere.path().canonicalize().unwrap();
        let target = elsewhere.join(PLAN);
        let permissions = Arc::clone(&AgentSeed::live(id).unwrap().permissions);
        let write = ToolKey::native(WRITE);
        let asked = permissions.check(&write, &target.to_string_lossy(), None);
        assert!(
            matches!(asked, PermissionCheck::NeedsPrompt { .. }),
            "{NO_GRANT}: {asked:?}"
        );
        host.close(session).await.unwrap();
        flush().await;
        let mut rows = usage_scan(&state.path().join(SESSIONS_DIR)).unwrap();
        let rows = rows.remove(&id).unwrap();
        let billed: Vec<&str> = rows.iter().map(|row| &*row.cwd).collect();
        assert_eq!(billed, [elsewhere.to_string_lossy()], "{NOT_ONCE}");
    }

    /// Any subscriber may set them, and they are the session's from then on.
    #[tokio::test]
    async fn a_tabs_draft_and_plan_are_there_at_the_next_open() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let script = vec![Turn::Text(REPLY)];
        let host = tabs_host(script, HostSettings::default(), &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_run_end(&mut subscription).await;
        let plan = new_plan_path(&host.params.storage).unwrap();
        fs::write(&plan, REPLY).unwrap();
        let set_plan = Command::SetPlanFile {
            path: Some(plan.clone()),
            shown: true,
        };
        send(&host, &subscription, SECOND, set_plan).await;
        let written = Command::SetDraft {
            text: DRAFT.into(),
            writers: Some(DraftWriters::Agent),
        };
        send(&host, &subscription, THIRD, written).await;
        host.close(session.clone()).await.unwrap();

        resume_id(&host, session.clone()).await;
        let mut opened = attach(&host, &session, interactive()).await;
        let mut view = SessionView::default();
        while let Some(event) = opened.events.next().await {
            view.apply(&event);
            if matches!(event.event, SessionEvent::ReplayComplete) {
                break;
            }
        }
        assert_eq!(view.draft, DRAFT);
        assert_eq!(view.draft_writers, Some(DraftWriters::Agent));
        let expected = PlanFile {
            path: plan,
            shown: true,
        };
        assert_eq!(view.plan_file, Some(expected));
        host.close(session).await.unwrap();
    }

    /// The ack was lost, and another client typed since. What it typed stays.
    #[tokio::test]
    async fn a_resent_draft_sets_nothing_again() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (session, subscription) = subscribed(&host, &cwd).await;
        let mut other = attach(&host, &session, interactive()).await;
        send(&host, &subscription, FIRST, draft()).await;
        let typed = Command::SetDraft {
            text: DRAFT.into(),
            writers: None,
        };
        send(&host, &other, SECOND, typed).await;
        send(&host, &subscription, FIRST, draft()).await;
        host.close(session).await.unwrap();

        let told = other.events.by_ref();
        let drafts = told.filter_map(|told| match told.event {
            SessionEvent::Draft { text, .. } => ready(Some(text)),
            _ => ready(None),
        });
        assert_eq!(drafts.collect::<Vec<_>>().await, [REPLY, DRAFT]);
    }

    /// A draft comes with every keystroke. Its ack would push out the ones that
    /// keep a resent command from acting twice.
    #[tokio::test]
    async fn drafts_leave_the_acks_of_other_commands() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (session, subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, cancel_all()).await;
        for nth in 0..=ACK_CACHE_CAP {
            send(&host, &subscription, &format!("{DRAFT}-{nth}"), draft()).await;
        }
        // The key alone says what it is, so a prompt under it shows whose ack is there.
        let resent = host
            .send(&subscription.id, CommandKey(FIRST.into()), prompt())
            .await;
        assert_eq!(resent, Ok(CommandAck::Accepted), "{ACK_TAKEN}");
        host.close(session).await.unwrap();
    }

    fn known_plan(dir: &Path) -> PathBuf {
        dir.join(DATA_DIR).join(PLAN)
    }

    #[cfg(unix)]
    fn link(to: PathBuf, name: PathBuf) -> PathBuf {
        symlink(to, &name).unwrap();
        name
    }

    /// `None` for a path refused, else where it lands in the plans folder, or the
    /// known plan. The folder is not there before the first plan.
    #[test_case(|plans, _| plans.join(PLAN), Some(PLAN) ; "in_the_folder")]
    #[test_case(|plans, _| plans.join(CHAT_DIR).join(PLAN), Some("chat/plan.md") ; "deeper")]
    #[test_case(|plans, _| plans.join("..").join("plans").join(PLAN), Some(PLAN) ; "in_the_folder_on_a_detour")]
    #[test_case(|plans, _| plans.join("..").join(PLAN), None ; "out_of_the_folder")]
    #[test_case(|plans, _| plans.join(CHAT_DIR).join("../..").join(PLAN), None ; "out_of_a_folder_nobody_made")]
    #[test_case(|plans, _| plans.with_file_name("plans-of-mine").join(PLAN), None ; "a_folder_that_starts_alike")]
    #[test_case(|plans, _| plans.to_path_buf(), None ; "the_folder")]
    #[test_case(|_, _| PathBuf::new(), None ; "nothing")]
    #[test_case(|_, _| PLAN.into(), None ; "a_name")]
    #[test_case(|_, dir| dir.join(PLAN), None ; "elsewhere")]
    #[test_case(|_, dir| known_plan(dir), Some(KNOWN) ; "the_known_one")]
    #[test_case(|_, dir| dir.join(DATA_DIR).join("..").join(DATA_DIR).join(PLAN), Some(KNOWN) ; "the_known_one_on_a_detour")]
    #[test_case(|_, dir| known_plan(dir).with_file_name(FIRST), None ; "beside_the_known_one")]
    #[cfg_attr(unix, test_case(|plans, dir| link(plans.to_path_buf(), dir.join(CHAT_DIR)).join(PLAN), Some(PLAN) ; "a_link_to_the_folder"))]
    #[cfg_attr(unix, test_case(|plans, dir| { fs::create_dir(plans).unwrap(); link(dir.join(PLAN), plans.join(FIRST)) }, None ; "a_link_out_of_the_folder"))]
    #[cfg_attr(unix, test_case(|plans, dir| { fs::create_dir(plans).unwrap(); link(dir.to_path_buf(), plans.join(FIRST)).join(PLAN) }, None ; "through_a_link_out_of_the_folder"))]
    #[tokio::test]
    async fn a_client_names_only_the_plans_of_its_host(
        named: fn(&Path, &Path) -> PathBuf,
        expected: Option<&str>,
    ) {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let plans = plans_dir(&storage);
        let known = known_plan(state.path());

        let taken = Plans::new(storage, Some(known.clone()));
        let taken = taken.check(&named(&plans, state.path())).await;

        let expected = expected.map(|name| match name {
            KNOWN => known,
            name => plans.join(name),
        });
        let refused = || rejected(RejectCode::InvalidValue, NOT_A_PLAN_FILE);
        assert_eq!(taken, expected.ok_or_else(refused));
    }

    fn rename(title: &str) -> Command {
        Command::SetTitle {
            title: title.into(),
        }
    }

    fn move_to(cwd: &Path) -> Command {
        Command::SetCwd {
            cwd: cwd.to_path_buf(),
        }
    }

    fn plan_in(path: &Path) -> Command {
        Command::SetPlanFile {
            path: Some(path.to_path_buf()),
            shown: false,
        }
    }

    fn planning_in(path: &Path) -> Command {
        let path = Some(path.to_path_buf());
        Command::Config {
            change: ConfigChange::Mode {
                mode: Mode::Plan { path },
            },
        }
    }

    /// A mount that is gone. The host serves on, what the client sent after it
    /// waits its turn, for two such paths no longer than for one, and the paths
    /// are refused.
    #[test_case(move_to ; "a_folder")]
    #[test_case(plan_in ; "a_plan_file")]
    #[test_case(planning_in ; "a_plan_of_the_mode")]
    fn a_path_whose_disk_never_answers_holds_up_no_session(naming: fn(&Path) -> Command) {
        with_one_disk_thread(async move {
            let state = TempDir::new().unwrap();
            let cwd = TempDir::new().unwrap();
            let host = tabs_host(Vec::new(), HostSettings::default(), &state);
            let (session, subscription) = subscribed(&host, &cwd).await;
            let hung = hang_the_disk().await;
            let send = |key: &str, command| {
                let key = CommandKey(key.into());
                Box::pin(host.send(&subscription.id, key, command))
            };

            let mut named = [FIRST, THIRD].map(|key| send(key, naming(cwd.path())));
            for named in &mut named {
                assert!(futures::poll!(named).is_pending());
            }
            let mut later = send(SECOND, rename(REPLY));
            assert!(futures::poll!(&mut later).is_pending());
            let listed = host.list(live()).await.unwrap();
            assert_eq!(listed[0].title, None, "{OVERTAKEN}");

            time::advance(DISK_LIMIT * 2).await;
            for named in &mut named {
                assert!(futures::poll!(named).is_pending());
            }
            drop(hung);
            let refused = rejected(RejectCode::InvalidValue, DISK_IS_SILENT);
            for named in named {
                assert_eq!(named.await, Err(refused.clone()));
            }
            assert_eq!(later.await, Ok(CommandAck::Accepted));
            host.close(session).await.unwrap();
        });
    }

    /// Its ack was lost, and somebody deleted the folder since.
    #[tokio::test]
    async fn a_resent_move_gets_its_first_ack() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = tabs_host(Vec::new(), HostSettings::default(), &state);
        let (session, subscription) = subscribed(&host, &cwd).await;
        let folder = cwd.path().join(CHAT_DIR);
        fs::create_dir(&folder).unwrap();
        send(&host, &subscription, FIRST, move_to(&folder)).await;
        fs::remove_dir(&folder).unwrap();
        send(&host, &subscription, FIRST, move_to(&folder)).await;
        host.close(session).await.unwrap();
    }

    /// No event could name it to a client.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_folder_no_client_could_read_is_refused() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = tabs_host(Vec::new(), HostSettings::default(), &state);
        let (session, subscription) = subscribed(&host, &cwd).await;
        let unreadable = cwd.path().join(OsStr::from_bytes(b"\xff"));
        fs::create_dir(&unreadable).unwrap();
        let named = link(unreadable, cwd.path().join(CHAT_DIR));
        let key = CommandKey(FIRST.into());
        let refused = host.send(&subscription.id, key, move_to(&named)).await;
        assert!(
            matches!(
                refused,
                Err(ApiError::Rejected {
                    code: RejectCode::InvalidValue,
                    ..
                })
            ),
            "{refused:?}"
        );
        host.close(session).await.unwrap();
    }

    /// Nothing may take on a change that the file no longer gets.
    #[test]
    fn a_session_on_its_last_save_takes_no_change() {
        with_one_disk_thread(async {
            let state = TempDir::new().unwrap();
            let cwd = TempDir::new().unwrap();
            let host = tabs_host(vec![Turn::Text(REPLY)], HostSettings::default(), &state);
            let (session, mut subscription) = subscribed(&host, &cwd).await;
            send(&host, &subscription, FIRST, prompt()).await;
            next_run_end(&mut subscription).await;
            let hosted = host.live(&session).unwrap();
            let post = |key: String, command, path| {
                request(&hosted.requests, &session, |reply| Request::Command {
                    by: subscription.id.clone(),
                    key: CommandKey(key),
                    command,
                    model: None,
                    path,
                    reply,
                })
            };

            let hung = hang_the_disk().await;
            let mut closing = Box::pin(host.close(session.clone()));
            assert!(futures::poll!(&mut closing).is_pending());
            let mut nth = 0;
            while let Ok(CommandAck::Accepted) = post(nth.to_string(), draft(), None).await.unwrap()
            {
                nth += 1;
            }
            let elsewhere = state.path();
            let found = Some(Ok(elsewhere.to_path_buf()));
            let forget = Command::TaskForget {
                call: ToolCallId(GUARDED_CALL.into()),
                part: None,
            };
            for (key, command, path) in [
                (SECOND, move_to(elsewhere), found),
                (THIRD, forget, None),
                (FOURTH, rename(DRAFT), None),
            ] {
                let refused = post(key.into(), command, path).await.unwrap();
                assert_eq!(refused, Err(ended(&session)));
            }
            let summary = request(&hosted.requests, &session, |reply| Request::Summary {
                reply,
            });
            assert_eq!(summary.await.unwrap().cwd, cwd.path());

            drop(hung);
            closing.await.unwrap();
        });
    }

    #[test_case(StartConfig { mode: Some(Mode::Plan { path: Some(PLAN.into()) }), ..StartConfig::default() } ; "a_plan_elsewhere")]
    #[test_case(StartConfig { model: Some(EXCLUDED_MODEL.into()), ..StartConfig::default() } ; "a_model_it_may_not_run")]
    #[test_case(StartConfig { thinking: Some(DRAFT.into()), ..StartConfig::default() } ; "a_level_nobody_knows")]
    #[tokio::test]
    async fn a_refused_fork_leaves_nothing(config: StartConfig) {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let mut source = store(&storage, state.path(), mid_call());
        let plan = new_plan_path(&storage).unwrap();
        fs::write(&plan, DRAFT).unwrap();
        source.meta.plan_path = Some(plan.to_string_lossy().into_owned());
        let claim = SessionClaim::acquire(source.id, &storage).unwrap();
        source.save(&claim, &storage).unwrap();
        drop(claim);
        let host = scripted_host(Vec::new(), &state);
        let refused = host.open(OpenSession::Fork {
            source: SessionId(source.id.to_string()),
            id: None,
            cwd: None,
            at: None,
            policy: policy(),
            config,
            mcp_servers: Vec::new(),
        });
        assert!(refused.await.is_err());
        let stored = StoredSession::list_all(&storage).unwrap();
        let stored: Vec<MakiId> = stored.into_iter().map(|stored| stored.id).collect();
        assert_eq!(stored, [source.id], "{REFUSED_AND_KEPT}");
        let plans = fs::read_dir(plans_dir(&storage)).unwrap().count();
        assert_eq!(plans, 1, "{REFUSED_AND_KEPT}");
    }

    /// Whoever sends a title, it goes on one row of a terminal, and the cut turns
    /// no emoji into another one.
    #[test_case("" ; "between_two_emoji")]
    #[test_case("a title" ; "within_an_emoji")]
    #[tokio::test]
    async fn a_title_a_client_sets_is_cut_to_a_row(start: &str) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (session, subscription) = subscribed(&host, &cwd).await;
        let emoji = "👩\u{200d}💻";
        let long = start.to_owned() + &emoji.repeat(1_000);
        send(&host, &subscription, FIRST, rename(&long)).await;
        let title = host.list(live()).await.unwrap().remove(0).title.unwrap();
        assert!((200..=256).contains(&title.len()), "{}", title.len());
        let kept = title.strip_prefix(start).unwrap();
        assert_eq!(kept.replace(emoji, ""), "");
        host.close(session).await.unwrap();
    }

    /// The host tells the title it takes from the prompt, ahead of any answer, so a
    /// listing says the same of the session while it is live and after it.
    #[test_case(false ; "of_a_headless_session")]
    #[test_case(true ; "of_a_tab")]
    #[tokio::test]
    async fn the_first_prompt_names_a_session_for_all(is_tui: bool) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let script = vec![Turn::Text(ANSWER)];
        let host = match is_tui {
            true => tabs_host(script, HostSettings::default(), &state),
            false => scripted_host(script, &state),
        };
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        assert_eq!(host.list(live()).await.unwrap()[0].title, None);

        send(&host, &subscription, FIRST, prompt()).await;
        let told = events_until(&mut subscription, root_run_ended).await;
        let told = told.iter().filter_map(|told| match &told.event {
            SessionEvent::Title { title } => Some(title.as_str()),
            SessionEvent::Usage { .. } => Some(ANSWER),
            _ => None,
        });
        assert_eq!(told.collect::<Vec<_>>(), [REPLY, ANSWER]);
        let listed = host.list(live()).await.unwrap().remove(0);
        assert_eq!(listed.title.as_deref(), Some(REPLY));

        host.close(session.clone()).await.unwrap();
        let listed = host.list(ListFilter::default()).await.unwrap().remove(0);
        assert_eq!((&listed.id, listed.state), (&session, None));
        assert_eq!(listed.title.as_deref(), Some(REPLY));

        resume_id(&host, session.clone()).await;
        let listed = host.list(live()).await.unwrap().remove(0);
        assert_eq!(listed.title.as_deref(), Some(REPLY));
        host.close(session).await.unwrap();
    }

    /// A plugin reads the title from two places before anything is saved.
    #[tokio::test]
    async fn a_plugin_reads_the_title_a_client_set() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let script = vec![
            Turn::tool(GUARDED_CALL, TITLE_TOOL, json!({})),
            Turn::Text(REPLY),
        ];
        let (_plugins, host) = plugin_host(TITLE_SRC, ScriptedProvider::new(script), &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, rename(KNOWN)).await;
        send(&host, &subscription, SECOND, prompt()).await;
        let told = events_until(&mut subscription, root_run_ended).await;
        let mut outputs = told.iter().filter_map(|told| match &told.event {
            SessionEvent::ToolCall { call } => call.output.as_ref(),
            _ => None,
        });
        assert_eq!(
            outputs.next().unwrap().as_text(),
            format!("{KNOWN}\n{KNOWN}")
        );
        host.close(session).await.unwrap();
    }

    /// One that moved, or an older build put elsewhere. Only this session may go
    /// on in it.
    #[tokio::test]
    async fn a_stored_plan_is_its_sessions_wherever_it_is() {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let mut stored = store(&storage, state.path(), mid_call());
        let plan = known_plan(state.path());
        stored.meta.plan_path = Some(plan.to_string_lossy().into_owned());
        let claim = SessionClaim::acquire(stored.id, &storage).unwrap();
        stored.save(&claim, &storage).unwrap();
        drop(claim);
        let host = scripted_host(Vec::new(), &state);
        let planning = || Mode::Plan {
            path: Some(plan.clone()),
        };
        let planned = || StartConfig {
            mode: Some(planning()),
            ..StartConfig::default()
        };

        let resumed = host
            .open(OpenSession::Resume {
                id: SessionId(stored.id.to_string()),
                cwd: None,
                policy: policy(),
                config: planned(),
                mcp_servers: Vec::new(),
            })
            .await
            .unwrap();
        let subscription = attach(&host, &resumed.id, interactive()).await;
        let set_plan = Command::SetPlanFile {
            path: Some(plan.clone()),
            shown: true,
        };
        send(&host, &subscription, FIRST, set_plan).await;
        let change = ConfigChange::Mode { mode: planning() };
        send(&host, &subscription, SECOND, Command::Config { change }).await;

        let refused = host
            .open(OpenSession::New {
                id: None,
                cwd: state.path().to_path_buf(),
                policy: policy(),
                config: planned(),
                mcp_servers: Vec::new(),
            })
            .await;
        let expected = rejected(RejectCode::InvalidValue, NOT_A_PLAN_FILE);
        assert_eq!(refused, Err(expected));
        host.close(resumed.id).await.unwrap();
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    fn subscriber(asks: AskKinds) -> Subscriber {
        Subscriber {
            asks,
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        }
    }

    fn interactive() -> Subscriber {
        subscriber(AskKinds {
            permission: true,
            ..AskKinds::default()
        })
    }

    async fn attach(host: &LocalHost, session: &SessionId, subscriber: Subscriber) -> Subscription {
        host.subscribe(SubscribeRequest {
            session: session.clone(),
            subscriber,
            resume: None,
            rebind: None,
        })
        .await
        .unwrap()
    }

    async fn subscribed(host: &LocalHost, cwd: &TempDir) -> (SessionId, Subscription) {
        let info = host
            .open(OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: policy(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            })
            .await
            .unwrap();
        let subscription = attach(host, &info.id, interactive()).await;
        (info.id, subscription)
    }

    async fn send(host: &LocalHost, subscription: &Subscription, key: &str, command: Command) {
        host.send(&subscription.id, CommandKey(key.into()), command)
            .await
            .unwrap();
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            },
        }
    }

    fn draft() -> Command {
        Command::SetDraft {
            text: REPLY.into(),
            writers: None,
        }
    }

    fn guarded_then_reply() -> Vec<Turn> {
        vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)]
    }

    /// The id of the next ask, before the run ends.
    async fn next_ask(subscription: &mut Subscription) -> AskId {
        while let Some(event) = subscription.events.next().await {
            match event.event {
                SessionEvent::Ask { id, .. } => return id,
                SessionEvent::RunEnded { .. } if event.origin.is_none() => break,
                _ => {}
            }
        }
        panic!("{NOT_ASKED}");
    }

    async fn next_run_end(subscription: &mut Subscription) {
        while let Some(event) = subscription.events.next().await {
            if matches!(event.event, SessionEvent::RunEnded { .. }) && event.origin.is_none() {
                return;
            }
        }
    }

    /// What the stream says up to the first event `last` holds for.
    async fn events_until(
        subscription: &mut Subscription,
        mut last: impl FnMut(&Sequenced) -> bool,
    ) -> Vec<Sequenced> {
        let mut seen = Vec::new();
        let read = async {
            while let Some(event) = subscription.events.next().await {
                let found = last(&event);
                seen.push(event);
                if found {
                    return;
                }
            }
            panic!("{NOT_SEEN}");
        };
        time::timeout(HANG_GUARD, read).await.expect(HUNG);
        seen
    }

    fn root_run_ended(event: &Sequenced) -> bool {
        event.origin.is_none() && matches!(event.event, SessionEvent::RunEnded { .. })
    }

    /// What the root's last `Usage` says its turn and the session spent.
    fn last_usage(events: &[Sequenced]) -> (TokenUsage, TokenUsage) {
        events
            .iter()
            .rev()
            .filter(|event| event.origin.is_none())
            .find_map(|event| match &event.event {
                SessionEvent::Usage { turn, totals, .. } => {
                    Some((turn.usage.clone(), totals.usage.clone()))
                }
                _ => None,
            })
            .expect(NOT_SEEN)
    }

    /// A host whose sessions run the tools of the plugin `source`, which
    /// lives as long as the returned plugin host does.
    fn plugin_host(
        source: &str,
        provider: ScriptedProvider,
        state: &TempDir,
    ) -> (PluginHost, LocalHost) {
        let registry = Arc::new(ToolRegistry::new());
        let plugins = PluginHost::start(Arc::clone(&registry), Interaction::None, true).unwrap();
        plugins.load_source(TEST_PLUGIN, source).unwrap();
        let stack = ScriptedStack::with_registry(provider, registry);
        let host = LocalHost::new(HostParams {
            lua: Some(LuaHost::shared(plugins.event_handle())),
            ..HostParams::new(
                Arc::new(stack),
                StateDir::from_path(state.path().to_path_buf()),
            )
        });
        (plugins, host)
    }

    /// [`subscribed`] to a session whose calls can move.
    async fn detached(host: &LocalHost, cwd: &TempDir) -> (SessionId, Subscription) {
        let info = host
            .open(OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: Policy {
                    background: BackgroundMode::Detached,
                    ..policy()
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            })
            .await
            .unwrap();
        let subscription = attach(host, &info.id, interactive()).await;
        (info.id, subscription)
    }

    fn moved_a_call(event: &Sequenced) -> bool {
        matches!(&event.event, SessionEvent::Background { tasks, .. } if !tasks.is_empty())
    }

    /// The calls each background list names.
    fn background_lists(events: &[Sequenced]) -> Vec<Vec<&str>> {
        events
            .iter()
            .filter_map(|event| match &event.event {
                SessionEvent::Background { tasks, .. } => {
                    Some(tasks.iter().map(|task| task.call.0.as_str()).collect())
                }
                _ => None,
            })
            .collect()
    }

    /// The model of a chat and of the subagent it starts. The first request of
    /// the chat makes `call`, and the subagent never gets an answer. Neither does
    /// a chat that `hangs` once its call has one.
    #[derive(Clone)]
    struct Delegating {
        call: ContentBlock,
        hangs: bool,
    }

    impl Provider for Delegating {
        fn stream_message<'a>(
            &'a self,
            _model: &'a Model,
            messages: &'a [Message],
            _system: &'a str,
            _tools: &'a Value,
            _event_tx: &'a UnboundedSender<ProviderEvent>,
            _opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> ProviderFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                if messages[0].user_text() == Some(TASK_PROMPT) {
                    pending::<()>().await;
                }
                let is_first = messages.iter().all(|m| m.role == Role::User);
                if self.hangs && !is_first {
                    pending::<()>().await;
                }
                let (block, stop_reason) = match is_first {
                    true => (self.call.clone(), StopReason::ToolUse),
                    false => (
                        ContentBlock::Text { text: REPLY.into() },
                        StopReason::EndTurn,
                    ),
                };
                Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![block],
                        ..Message::default()
                    },
                    stop_reason: Some(stop_reason),
                    ..StreamResponse::default()
                })
            })
        }

        fn list_models(&self) -> ProviderFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(ready(Ok(Vec::new())))
        }
    }

    impl Connector for Delegating {
        fn connect<'a>(
            &'a self,
            _model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> ProviderFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            Box::pin(ready(Ok(Arc::new(self.clone()) as Arc<dyn Provider>)))
        }
    }

    /// The model of the subagent never answers, so nothing it is sent is read. A client that
    /// comes later sees it too, and any client can take it back.
    ///
    /// On the real clock, since Lua runs on its own thread.
    #[tokio::test]
    async fn what_waits_for_a_subagent_can_be_taken_back() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let plugins = PluginHost::start(Arc::clone(&registry), Interaction::None, true).unwrap();
        let source = format!(
            r#"
maki.api.register_tool({{
  name = "{HELPER_TOOL}",
  description = "Asks a subagent",
  schema = {{ type = "object", properties = {{}} }},
  audiences = {{ "main" }},
  handler = function(_, ctx)
    local helper = assert(maki.agent.session(ctx, {{ name = "Helper" }}))
    return assert(helper:prompt("{TASK_PROMPT}")).text
  end,
}})
"#
        );
        load_source_as_bundled(&plugins, HELPER_TOOL, &source, BundledLoad::default()).unwrap();
        let provider = Delegating {
            call: ContentBlock::tool_use(DELEGATED_CALL, HELPER_TOOL, json!({})),
            hangs: false,
        };
        let host = LocalHost::new(HostParams {
            lua: Some(LuaHost::shared(plugins.event_handle())),
            ..HostParams::new(
                Arc::new(ScriptedStack::with_registry(provider, registry)),
                StateDir::from_path(state.path().to_path_buf()),
            )
        });
        let (session, mut subscription) = detached(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        let is_asked = |event: &Sequenced| {
            event.origin.is_some() && matches!(event.event, SessionEvent::MessageCommitted(_))
        };
        let mut heard = events_until(&mut subscription, is_asked).await;
        let child = heard.pop().and_then(|event| event.origin).unwrap().child;

        let input = PromptInput {
            text: DRAFT.into(),
            images: Vec::new(),
        };
        let message = Command::SubagentSend { child, input };
        send(&host, &subscription, SECOND, message).await;

        let unread = Unread {
            id: QueueItemId(SECOND.into()),
            text: DRAFT.into(),
        };
        let has = |event: &Sequenced, waiting: &[Unread]| {
            let SessionEvent::Inbox { messages } = &event.event else {
                return false;
            };
            messages == waiting
        };
        let waits = slice::from_ref(&unread);
        events_until(&mut subscription, |event| has(event, waits)).await;
        let mut late = attach(&host, &session, interactive()).await;
        events_until(&mut late, |event| has(event, waits)).await;

        let take_back = || Command::QueueRemove {
            item: unread.id.clone(),
        };
        send(&host, &late, THIRD, take_back()).await;
        events_until(&mut subscription, |event| has(event, &[])).await;
        let again = host.send(&late.id, CommandKey(REPLY.into()), take_back());
        let refused = again.await.unwrap_err();
        let is_gone = matches!(
            &refused,
            ApiError::Rejected { code, .. } if *code == RejectCode::ItemNotQueued
        );
        assert!(is_gone, "{refused:?}");
        host.close(session).await.unwrap();
    }

    /// Whether the call of a task holds up its run.
    #[derive(Clone, Copy, PartialEq)]
    enum Called {
        Blocks,
        /// It moves, and the run ends.
        Moves,
        /// It moves, and the run goes on.
        MovesAhead,
    }

    /// What cuts a subagent short.
    #[derive(Clone, Copy)]
    enum CutBy {
        StopOfTheSubagent,
        StopOfTheCall,
        StopOfTheTask,
        Esc,
        Close,
    }

    /// The `task` plugin asks the session's own reason what to tell the model. A
    /// stop is the user's choice, so the model gets no way back and nothing stays
    /// on disk. What Esc or the end of the chat cut can be resumed.
    ///
    /// On the real clock, since Lua runs on its own thread.
    #[test_case(CutBy::StopOfTheSubagent, TASK_PLUGIN, Called::Blocks, true ; "a_stopped_task")]
    #[test_case(CutBy::StopOfTheSubagent, TASK_PLUGIN, Called::Moves, true ; "a_stopped_moved_task")]
    #[test_case(CutBy::StopOfTheSubagent, TASK_PLUGIN, Called::MovesAhead, true ; "a_stopped_moved_task_with_its_run_open")]
    #[test_case(CutBy::StopOfTheSubagent, BATCH_PLUGIN, Called::Moves, true ; "a_task_stopped_in_a_moved_batch")]
    #[test_case(CutBy::StopOfTheCall, TASK_PLUGIN, Called::Blocks, true ; "the_call_of_a_task")]
    #[test_case(CutBy::StopOfTheCall, TASK_PLUGIN, Called::Moves, true ; "the_moved_call_of_a_task")]
    #[test_case(CutBy::StopOfTheCall, BATCH_PLUGIN, Called::Moves, true ; "a_moved_batch_with_a_task")]
    #[test_case(CutBy::StopOfTheTask, TASK_PLUGIN, Called::Blocks, true ; "a_task_stopped_from_the_list")]
    #[test_case(CutBy::StopOfTheTask, TASK_PLUGIN, Called::Moves, true ; "a_moved_task_stopped_from_the_list")]
    #[test_case(CutBy::StopOfTheTask, TASK_PLUGIN, Called::MovesAhead, true ; "a_moved_task_stopped_from_the_list_with_its_run_open")]
    #[test_case(CutBy::StopOfTheTask, BATCH_PLUGIN, Called::Moves, true ; "a_task_in_a_moved_batch_stopped_from_the_list")]
    #[test_case(CutBy::Esc, TASK_PLUGIN, Called::Blocks, false ; "esc")]
    #[test_case(CutBy::Close, TASK_PLUGIN, Called::Moves, false ; "the_end_of_the_session")]
    #[test_case(CutBy::Close, BATCH_PLUGIN, Called::Moves, false ; "the_end_of_the_session_with_a_batch")]
    #[tokio::test]
    async fn only_a_task_nobody_stopped_can_be_resumed(
        cut: CutBy,
        tool: &'static str,
        called: Called,
        stopped: bool,
    ) {
        let background = called != Called::Blocks;
        let task = json!({
            "description": NESTED_TASK, "prompt": TASK_PROMPT, "background": background,
        });
        let input = match tool {
            BATCH_PLUGIN => {
                json!({"tool_calls": [{"tool": TASK_PLUGIN, "parameters": task}]})
            }
            _ => task,
        };
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let plugins = PluginHost::start(Arc::clone(&registry), Interaction::None, true).unwrap();
        // The subagent runs on the model of its chat, which no provider lists, and
        // its files stay out of the state dir of whoever runs the test.
        let saved = state.path().join(DATA_DIR).join(CHAT_DIR).join(TASK_PLUGIN);
        let task_source = format!(
            "maki.agent.resolve_model = function() return {{}} end\n\
             maki.session.data_dir = function() return {saved:?} end\n{TASK_PLUGIN_SRC}"
        );
        for (name, source) in [
            (TASK_PLUGIN, &*task_source),
            (BATCH_PLUGIN, BATCH_PLUGIN_SRC),
        ] {
            load_source_as_bundled(&plugins, name, source, BundledLoad::default()).unwrap();
        }
        let provider = Delegating {
            call: ContentBlock::tool_use(DELEGATED_CALL, tool, input),
            hangs: called == Called::MovesAhead,
        };
        let stack = ScriptedStack::with_registry(provider, registry);
        let host = LocalHost::new(HostParams {
            lua: Some(LuaHost::shared(plugins.event_handle())),
            ..HostParams::new(
                Arc::new(stack),
                StateDir::from_path(state.path().to_path_buf()),
            )
        });
        let (session, mut subscription) = detached(&host, &cwd).await;

        send(&host, &subscription, FIRST, prompt()).await;
        let mut child = None;
        // A task that moved can be announced after the run it left ended.
        let mut waits_for_run = called == Called::Moves;
        let mut waits_for_move = called == Called::MovesAhead;
        let mut heard = events_until(&mut subscription, |event| {
            if let SessionEvent::Subagent { origin, .. } = &event.event {
                child = Some(origin.clone());
            }
            waits_for_run &= !root_run_ended(event);
            waits_for_move &= !moved_a_call(event);
            child.is_some() && !waits_for_run && !waits_for_move
        })
        .await;
        let Origin {
            child,
            parent_tool_call: call,
            ..
        } = child.unwrap();
        let cancel = |target| Some(Command::Cancel { target });
        let stop = match cut {
            CutBy::StopOfTheSubagent => cancel(CancelTarget::Subagent {
                child: child.clone(),
            }),
            CutBy::StopOfTheCall => cancel(CancelTarget::Tool {
                call: ToolCallId(DELEGATED_CALL.into()),
            }),
            CutBy::StopOfTheTask => Some(Command::TaskStop { call }),
            CutBy::Esc => cancel(CancelTarget::All),
            CutBy::Close => None,
        };
        if let Some(stop) = stop {
            send(&host, &subscription, SECOND, stop).await;
            heard.extend(
                events_until(&mut subscription, |event| {
                    matches!(&event.event, SessionEvent::ToolCall { call }
                            if call.id.0 == DELEGATED_CALL && !call.backgrounded
                                && call.output.is_some())
                })
                .await,
            );
        }
        host.close(session).await.unwrap();
        let rest = time::timeout(HANG_GUARD, subscription.events.by_ref().collect::<Vec<_>>());
        heard.extend(rest.await.expect(HUNG));

        let summary = heard.iter().find_map(|event| match &event.event {
            SessionEvent::Subagent {
                origin,
                ended: Some(end),
                ..
            } if origin.child == child => end.summary.clone(),
            _ => None,
        });
        let is_a_stop = summary
            .as_ref()
            .is_some_and(|why| why.contains(STOPPED_BY_USER));
        assert_eq!(is_a_stop, stopped, "{summary:?}");
        let told: Vec<String> = heard
            .iter()
            .filter_map(|event| match &event.event {
                SessionEvent::ToolCall { call } => Some(call.output.as_ref()?.as_text()),
                _ => None,
            })
            .collect();
        let offers = told.iter().any(|text| text.contains(RESUME_CALL));
        if stopped && background && tool == TASK_PLUGIN {
            let mut ends = heard.iter().filter_map(|event| match &event.event {
                SessionEvent::ToolCall { call } if call.id.0 == DELEGATED_CALL => {
                    call.ended_at.map(|_| &call.status)
                }
                _ => None,
            });
            assert_eq!(ends.next_back(), Some(&ToolStatus::Cancelled));
        }
        // The end of a session comes too late for its model to hear of it.
        let is_told = !stopped && !matches!(cut, CutBy::Close);
        assert_eq!(offers, is_told, "{told:?}");
        // Both files, once the plugin is through with them.
        let left = if stopped { 0 } else { 2 };
        let files = || fs::read_dir(&saved).into_iter().flatten().flatten().count();
        time::timeout(HANG_GUARD, async {
            while files() != left {
                time::sleep(SETTLE_POLL).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} files of the subagent are left", files()));
    }

    /// The suite's detached tool stands in for the plugins' registry. Here a
    /// plugin moves its own call, and a cancel reaches the hook that ends it.
    /// On the real clock, since Lua runs on its own thread.
    #[tokio::test]
    async fn a_lua_call_that_moves_ends_on_the_log() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let provider = ScriptedProvider::new(vec![
            Turn::tool(PARKED_CALL, PARK_TOOL, json!({})),
            Turn::Text(REPLY),
        ]);
        let (_plugins, host) = plugin_host(PARK_SRC, provider, &state);
        let (session, mut subscription) = detached(&host, &cwd).await;

        send(&host, &subscription, FIRST, prompt()).await;
        let ran = events_until(&mut subscription, root_run_ended).await;
        assert_eq!(background_lists(&ran), [[PARKED_CALL]]);

        let stop = Command::Cancel {
            target: CancelTarget::Tool {
                call: ToolCallId(PARKED_CALL.into()),
            },
        };
        send(&host, &subscription, SECOND, stop).await;
        let stopped = events_until(
            &mut subscription,
            |event| matches!(&event.event, SessionEvent::Background { tasks, .. } if tasks.is_empty()),
        )
        .await;

        let ends: Vec<&ToolCall> = stopped
            .iter()
            .filter_map(|event| match &event.event {
                SessionEvent::ToolCall { call } if call.ended_at.is_some() => Some(call),
                _ => None,
            })
            .collect();
        let [end] = ends[..] else {
            panic!("{NOT_ONE_END}: {ends:?}");
        };
        assert_eq!(end.status, ToolStatus::Cancelled);
        let output = end.output.as_ref().map(|output| output.as_text());
        assert_eq!(output.as_deref(), Some(PARK_STOPPED));
        assert_eq!(background_lists(&stopped), [Vec::<&str>::new()]);
        host.close(session).await.unwrap();
    }

    /// A session a plugin opens by chat session id is on no run's bill. The
    /// live totals, the close and the next open still say the same, so it is
    /// stored, and counted once.
    #[tokio::test]
    async fn a_resume_starts_from_what_a_plugins_session_spent_too() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let provider = ScriptedProvider::new(vec![
            Turn::tool(ASKING_CALL, ASK_TOOL, json!({})),
            Turn::Text(REPLY),
            Turn::Text(REPLY),
        ]);
        let (_plugins, host) = plugin_host(ASK_SRC, provider.clone(), &state);
        let (session, mut subscription) = detached(&host, &cwd).await;

        send(&host, &subscription, FIRST, prompt()).await;
        let ran = events_until(&mut subscription, root_run_ended).await;
        let (turn, live) = last_usage(&ran);
        assert_eq!(provider.requests(), ASKING_REQUESTS);
        assert_eq!(live.input, turn.input * ASKING_REQUESTS as u64);

        let closed = host.close(session.clone()).await.unwrap();
        assert_eq!(closed.usage, live, "{SPEND_MOVED}");

        let resumed = resume_id(&host, session).await;
        let mut subscription = attach(&host, &resumed, interactive()).await;
        let caught_up = events_until(&mut subscription, |event| {
            matches!(event.event, SessionEvent::ReplayComplete)
        })
        .await;
        assert_eq!(last_usage(&caught_up).1, live, "{SPEND_MOVED}");
        host.close(resumed).await.unwrap();
    }

    /// The thinking level a request asked for, on a model of that window.
    type Asked = (StoredThinking, u32);

    /// Answers every request at once, and keeps what the last one asked for.
    #[derive(Clone, Default)]
    struct Attentive(Arc<Mutex<Option<Asked>>>);

    impl Attentive {
        fn last(&self) -> Asked {
            self.0.lock().unwrap().expect(NOT_SEEN)
        }
    }

    impl Provider for Attentive {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a Value,
            _event_tx: &'a UnboundedSender<ProviderEvent>,
            opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> ProviderFuture<'a, Result<StreamResponse, AgentError>> {
            let asked = (opts.thinking.into(), model.context_window);
            *self.0.lock().unwrap() = Some(asked);
            Box::pin(ready(Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text { text: REPLY.into() }],
                    ..Message::default()
                },
                stop_reason: Some(StopReason::EndTurn),
                ..StreamResponse::default()
            })))
        }

        fn list_models(&self) -> ProviderFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(ready(Ok(Vec::new())))
        }
    }

    impl Connector for Attentive {
        /// One model cannot be reached, so a switch to it fails.
        fn connect<'a>(
            &'a self,
            model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> ProviderFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            let connected: Result<Arc<dyn Provider>, AgentError> = match model.spec() == UNREACHED {
                true => Err(AgentError::Config {
                    message: REFUSED.into(),
                }),
                false => Ok(Arc::new(self.clone())),
            };
            Box::pin(ready(connected))
        }
    }

    /// `provider.models` as a config load leaves it, for as long as this lives.
    struct ModelSettings;

    impl ModelSettings {
        fn install(models: &[(&str, Option<StoredThinking>, Option<u32>)]) -> Self {
            let models = models.iter().map(|&(key, thinking, context_window)| {
                let entry = ModelDefaults {
                    thinking,
                    context_window,
                };
                (key.to_owned(), entry)
            });
            install_model_settings(None, models.collect());
            Self
        }
    }

    impl Drop for ModelSettings {
        fn drop(&mut self) {
            install_model_settings(None, BTreeMap::new());
        }
    }

    /// The settings of `provider.models` for each kind of hosted client: a
    /// session opens on its model's level and window, a switch takes those of
    /// the model it moves to, and one that fails gives them back.
    #[tokio::test]
    async fn a_session_follows_the_level_and_window_its_config_names() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let _settings = ModelSettings::install(&[
            (LEVELED, Some(HIGH), Some(PINNED_WINDOW)),
            (UNREACHED, Some(LOW), None),
            (LEVELED_PROVIDER, Some(MEDIUM), None),
        ]);
        let model = Attentive::default();
        let host = attentive_host(&model, &state);
        let (session, mut subscription) = opened_on(&host, &cwd, LEVELED, None).await;

        assert_eq!(run_on(&host, &mut subscription, &model, FIRST).await, HIGH);
        assert_eq!(model.last().1, PINNED_WINDOW);
        let config = switch(&host, &mut subscription, UNLEVELED).await;
        assert_eq!(config.thinking, Some(MEDIUM.to_string()));
        assert_eq!(
            run_on(&host, &mut subscription, &model, THIRD).await,
            MEDIUM
        );

        let config = switch(&host, &mut subscription, UNREACHED).await;
        assert_eq!(config.thinking, Some(LOW.to_string()));
        // The run that was to connect it fails, and the session stays on the model
        // it had.
        send(&host, &subscription, SECOND, prompt()).await;
        let config = announced(&mut subscription, UNLEVELED).await;
        assert_eq!(config.thinking, Some(MEDIUM.to_string()));
        events_until(&mut subscription, root_run_ended).await;
        assert_eq!(
            run_on(&host, &mut subscription, &model, FOURTH).await,
            MEDIUM
        );
        host.close(session.clone()).await.unwrap();

        let stored =
            StoredSession::read_only(session_ref(&session).unwrap().id(), &host.params.storage);
        assert!(!stored.unwrap().meta.thinking_explicit);
    }

    /// The stack of a config that asks for a level on any model.
    struct Thinks(ScriptedStack, Option<StoredThinking>);

    #[async_trait]
    impl SessionFactory for Thinks {
        async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
            let mut setup = self.0.setup(request).await?;
            setup.defaults.thinking = self.1;
            Ok(setup)
        }

        fn model_policy(&self) -> Arc<ModelPolicy> {
            self.0.model_policy()
        }

        fn connector(&self) -> Option<Arc<dyn Connector>> {
            self.0.connector()
        }
    }

    /// The config has a level of its own for the model the session leaves, and none for the
    /// next one.
    #[test_case(Some(MEDIUM), MEDIUM ; "back_to_the_default")]
    #[test_case(None, HIGH ; "with_nothing_to_go_back_to")]
    #[tokio::test]
    async fn a_switch_leaves_the_level_of_a_model_behind(
        default: Option<StoredThinking>,
        expected: StoredThinking,
    ) {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let _settings = ModelSettings::install(&[(LEVELED, Some(HIGH), None)]);
        let model = Attentive::default();
        let stack = ScriptedStack::with_registry(model.clone(), Arc::new(ToolRegistry::new()));
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = LocalHost::new(HostParams::new(Arc::new(Thinks(stack, default)), storage));
        let (session, mut subscription) = opened_on(&host, &cwd, LEVELED, None).await;
        assert_eq!(run_on(&host, &mut subscription, &model, FIRST).await, HIGH);

        let config = switch(&host, &mut subscription, UNLEVELED).await;
        assert_eq!(config.thinking, Some(expected.to_string()));
        let asked = run_on(&host, &mut subscription, &model, SECOND).await;
        assert_eq!(asked, expected);
        host.close(session).await.unwrap();
    }

    /// A level somebody picked beats the config, on a switch and once the
    /// session is opened again, whether they picked it as it opened or later.
    #[test_case(true ; "at_the_open")]
    #[test_case(false ; "in_the_session")]
    #[tokio::test]
    async fn a_picked_level_outlives_a_switch_and_a_reopen(at_the_open: bool) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let _settings =
            ModelSettings::install(&[(LEVELED, Some(HIGH), None), (UNLEVELED, Some(MEDIUM), None)]);
        let model = Attentive::default();
        let host = attentive_host(&model, &state);
        let picked = at_the_open.then_some(LOW);
        let (session, mut subscription) = opened_on(&host, &cwd, LEVELED, picked).await;
        if !at_the_open {
            let change = ConfigChange::Thinking {
                thinking: Some(LOW.to_string()),
            };
            send(&host, &subscription, THIRD, Command::Config { change }).await;
        }

        switch(&host, &mut subscription, UNLEVELED).await;
        assert_eq!(run_on(&host, &mut subscription, &model, FIRST).await, LOW);
        host.close(session.clone()).await.unwrap();

        let resumed = resume_id(&host, session).await;
        let mut subscription = attach(&host, &resumed, interactive()).await;
        switch(&host, &mut subscription, LEVELED).await;
        assert_eq!(run_on(&host, &mut subscription, &model, SECOND).await, LOW);
        host.close(resumed).await.unwrap();
    }

    /// `None` takes a pick back: the session follows the config again on its
    /// model, on the next one and once it is opened again.
    #[tokio::test]
    async fn a_level_taken_back_follows_the_config_again() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let _settings =
            ModelSettings::install(&[(LEVELED, Some(HIGH), None), (UNLEVELED, Some(MEDIUM), None)]);
        let model = Attentive::default();
        let host = attentive_host(&model, &state);
        let is_picked = |session: &SessionId| {
            let id = session_ref(session).unwrap().id();
            let stored = StoredSession::read_only(id, &host.params.storage);
            stored.unwrap().meta.thinking_explicit
        };
        let (session, mut subscription) = opened_on(&host, &cwd, UNLEVELED, Some(LOW)).await;
        assert_eq!(run_on(&host, &mut subscription, &model, FIRST).await, LOW);
        host.close(session.clone()).await.unwrap();
        assert!(is_picked(&session));

        let resumed = resume_id(&host, session).await;
        let mut subscription = attach(&host, &resumed, interactive()).await;
        let config = switch(&host, &mut subscription, LEVELED).await;
        assert_eq!(config.thinking, Some(LOW.to_string()));
        let change = ConfigChange::Thinking { thinking: None };
        send(&host, &subscription, SECOND, Command::Config { change }).await;
        let config = announced(&mut subscription, LEVELED).await;
        assert_eq!(config.thinking, Some(HIGH.to_string()));
        assert_eq!(run_on(&host, &mut subscription, &model, THIRD).await, HIGH);
        switch(&host, &mut subscription, UNLEVELED).await;
        assert_eq!(
            run_on(&host, &mut subscription, &model, FOURTH).await,
            MEDIUM
        );
        host.close(resumed.clone()).await.unwrap();
        assert!(!is_picked(&resumed));

        let resumed = resume_id(&host, resumed).await;
        let mut subscription = attach(&host, &resumed, interactive()).await;
        switch(&host, &mut subscription, LEVELED).await;
        assert_eq!(run_on(&host, &mut subscription, &model, FIFTH).await, HIGH);
        host.close(resumed).await.unwrap();
    }

    /// The session said so before the user came, to a client that has none.
    #[tokio::test]
    async fn the_first_user_hears_that_the_model_cannot_be_reached() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let model = Attentive::default();
        let host = attentive_host(&model, &state);
        let open = OpenSession::New {
            id: None,
            cwd: cwd.path().to_path_buf(),
            policy: policy(),
            config: StartConfig {
                model: Some(UNREACHED.into()),
                ..StartConfig::default()
            },
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let mut looks = attach(&host, &session, subscriber(AskKinds::default())).await;
        send(&host, &looks, FIRST, prompt()).await;
        events_until(&mut looks, root_run_ended).await;

        let mut user = attach(&host, &session, interactive()).await;
        events_until(
            &mut user,
            |event| matches!(&event.event, SessionEvent::Notice { text } if text == REFUSED),
        )
        .await;

        switch(&host, &mut user, LEVELED).await;
        run_on(&host, &mut user, &model, SECOND).await;
        host.close(session).await.unwrap();
    }

    #[tokio::test]
    async fn a_resume_tells_the_window_the_session_was_capped_to() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let model = Attentive::default();
        let host = attentive_host(&model, &state);
        let (session, mut subscription) = opened_on(&host, &cwd, LEVELED, None).await;
        let change = ConfigChange::ContextWindow {
            tokens: Some(PINNED_WINDOW),
        };
        send(&host, &subscription, FIRST, Command::Config { change }).await;
        run_on(&host, &mut subscription, &model, SECOND).await;
        assert_eq!(model.last().1, PINNED_WINDOW);
        host.close(session.clone()).await.unwrap();

        let resumed = resume_id(&host, session).await;
        let mut subscription = attach(&host, &resumed, interactive()).await;
        let told = events_until(&mut subscription, |event| {
            matches!(event.event, SessionEvent::Usage { .. })
        })
        .await;
        let window = told.last().map(|event| match &event.event {
            SessionEvent::Usage { context_window, .. } => *context_window,
            other => panic!("{NOT_SEEN}: {other:?}"),
        });
        assert_eq!(window, Some(PINNED_WINDOW));
        host.close(resumed).await.unwrap();
    }

    fn attentive_host(model: &Attentive, state: &TempDir) -> LocalHost {
        let stack = ScriptedStack::with_registry(model.clone(), Arc::new(ToolRegistry::new()));
        LocalHost::new(HostParams::new(
            Arc::new(stack),
            StateDir::from_path(state.path().to_path_buf()),
        ))
    }

    async fn opened_on(
        host: &LocalHost,
        cwd: &TempDir,
        model: &str,
        thinking: Option<StoredThinking>,
    ) -> (SessionId, Subscription) {
        let open = OpenSession::New {
            id: None,
            cwd: cwd.path().to_path_buf(),
            policy: policy(),
            config: StartConfig {
                model: Some(model.into()),
                thinking: thinking.map(|thinking| thinking.to_string()),
                ..StartConfig::default()
            },
            mcp_servers: Vec::new(),
        };
        let id = host.open(open).await.unwrap().id;
        let subscription = attach(host, &id, interactive()).await;
        (id, subscription)
    }

    /// Runs one prompt, and says what level its request asked for.
    async fn run_on(
        host: &LocalHost,
        subscription: &mut Subscription,
        model: &Attentive,
        key: &str,
    ) -> StoredThinking {
        send(host, subscription, key, prompt()).await;
        events_until(subscription, root_run_ended).await;
        model.last().0
    }

    /// Switches to `model`, and says what the host announced for it.
    async fn switch(
        host: &LocalHost,
        subscription: &mut Subscription,
        model: &str,
    ) -> SessionConfig {
        let change = ConfigChange::Model {
            model: model.into(),
        };
        let key = format!("k-{model}");
        send(host, subscription, &key, Command::Config { change }).await;
        announced(subscription, model).await
    }

    /// The settings the host announces next with `model`.
    async fn announced(subscription: &mut Subscription, model: &str) -> SessionConfig {
        let seen = events_until(subscription, |event| {
            matches!(&event.event, SessionEvent::Config { config } if config.model == model)
        })
        .await;
        match seen.last().map(|event| &event.event) {
            Some(SessionEvent::Config { config }) => config.clone(),
            other => panic!("{NOT_SEEN}: {other:?}"),
        }
    }

    /// Every round the session pays for has one row in its ledger, whoever ran
    /// it, and only the round that ran adds one. A fork bills to its own.
    #[tokio::test]
    async fn every_round_of_a_session_is_in_its_ledger_once() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let mut script = vec![Turn::tool(DELEGATE_CALL, DELEGATE_TOOL, json!({}))];
        script.extend((0..DELEGATE_ROUNDS + 3).map(|_| Turn::Text(REPLY)));
        let provider = ScriptedProvider::new(script);
        let (_plugins, host) = plugin_host(DELEGATE_SRC, provider.clone(), &state);
        let ledger = async |id: &SessionId| {
            flush().await;
            let id = session_ref(id).unwrap().id();
            let mut rows = usage_scan(&state.path().join(SESSIONS_DIR)).unwrap();
            rows.remove(&id).unwrap_or_default()
        };
        let (session, mut subscription) = detached(&host, &cwd).await;

        send(&host, &subscription, FIRST, prompt()).await;
        let ran = events_until(&mut subscription, root_run_ended).await;
        let rows = ledger(&session).await;
        assert_eq!(rows.len(), DELEGATE_ROUNDS, "{NOT_ONCE}");
        let input = rows.iter().map(|row| row.usage.input).sum::<u64>();
        assert_eq!(input, last_usage(&ran).1.input);
        let folder = cwd.path().to_string_lossy();
        assert!(rows.iter().all(|row| row.cwd == folder));
        let spec = ScriptedProvider::model().spec();
        assert!(rows.iter().all(|row| row.model == spec));

        let compact = Command::Compact { instructions: None };
        send(&host, &subscription, SECOND, compact).await;
        events_until(&mut subscription, root_run_ended).await;
        assert_eq!(
            ledger(&session).await.len(),
            DELEGATE_ROUNDS + 1,
            "{NOT_ONCE}"
        );

        host.close(session.clone()).await.unwrap();
        let resumed = resume_id(&host, session.clone()).await;
        assert_eq!(
            ledger(&session).await.len(),
            DELEGATE_ROUNDS + 1,
            "{NOT_ONCE}"
        );
        let mut subscription = attach(&host, &resumed, interactive()).await;
        send(&host, &subscription, THIRD, prompt()).await;
        events_until(&mut subscription, root_run_ended).await;
        let to = at(THIRD, CursorSide::Before).unwrap();
        send(&host, &subscription, FOURTH, Command::Rewind { to }).await;
        next_cut(&mut subscription).await;

        let fork = OpenSession::Fork {
            source: session.clone(),
            id: None,
            cwd: None,
            at: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let fork = host.open(fork).await.unwrap().id;
        assert!(ledger(&fork).await.is_empty(), "{NOT_ONCE}");
        let mut subscription = attach(&host, &fork, interactive()).await;
        send(&host, &subscription, FIRST, prompt()).await;
        events_until(&mut subscription, root_run_ended).await;
        assert_eq!(ledger(&fork).await.len(), 1, "{NOT_ONCE}");
        assert_eq!(
            ledger(&session).await.len(),
            DELEGATE_ROUNDS + 2,
            "{NOT_ONCE}"
        );
        assert_eq!(provider.requests(), DELEGATE_ROUNDS + 3);
        host.close(fork).await.unwrap();
        host.close(session).await.unwrap();
    }

    fn live() -> ListFilter {
        ListFilter {
            live_only: true,
            ..ListFilter::default()
        }
    }

    /// Runs a prompt to the end of the session, and hands back the request
    /// that rebinds its subscription from before the prompt.
    async fn ended_unread(host: &LocalHost, cwd: &TempDir) -> SubscribeRequest {
        let (session, mut subscription) = subscribed(host, cwd).await;
        let seq = loop {
            let event = subscription.events.next().await.expect(NOT_CAUGHT_UP);
            if matches!(event.event, SessionEvent::ReplayComplete) {
                break event.seq;
            }
        };
        send(host, &subscription, FIRST, prompt()).await;
        send(host, &subscription, SECOND, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}
        SubscribeRequest {
            session,
            subscriber: interactive(),
            resume: Some(ResumePoint {
                epoch: subscription.epoch,
                seq,
            }),
            rebind: Some(subscription.id),
        }
    }

    /// A link can fail with neither end noticing just as the session ends.
    /// The client is answered at once: the session ended, or it goes on in the
    /// one opened under the id since, which it reads from the start.
    #[test_case(false ; "ended")]
    #[test_case(true ; "resumed_since")]
    #[tokio::test]
    async fn a_rebind_after_the_session_ended_is_answered(resumed: bool) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(vec![Turn::Text(REPLY)], &state);
        let rebind = ended_unread(&host, &cwd).await;
        if resumed {
            resume_id(&host, rebind.session.clone()).await;
        }

        let answered = host.subscribe(rebind.clone()).await;

        match answered {
            Ok(live) => {
                assert!(resumed && !live.resumed, "{NOT_THE_LIVE_ONE}");
                assert_ne!(Some(live.id), rebind.rebind, "{NOT_THE_LIVE_ONE}");
            }
            Err(told) => {
                assert!(!resumed, "{NOT_THE_LIVE_ONE}: {told}");
                assert_eq!(told, ended(&rebind.session), "{END_UNTOLD}");
            }
        }
    }

    #[tokio::test]
    async fn a_session_that_ended_on_its_own_leaves_the_host() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (_, mut subscription) = subscribed(&host, &cwd).await;

        send(&host, &subscription, FIRST, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}

        assert!(host.registry.sessions().is_empty());
        assert!(host.registry.subscriptions().is_empty());
    }

    /// A dropped stream keeps its subscription, and the ask it attends,
    /// for the grace period. Then the subscription leaves, the session
    /// stays, and the ask waits for someone else.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_stream_hands_its_ask_on_after_its_grace() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(guarded_then_reply(), &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_ask(&mut subscription).await;
        let dropped = subscription.id.clone();
        drop(subscription);

        assert!(!host.list(live()).await.unwrap()[0].needs_input);
        assert!(host.registry.subscriptions().contains_key(&dropped));

        time::sleep(DEFAULT_REBIND_GRACE + GRACE_MARGIN).await;

        assert!(host.list(live()).await.unwrap()[0].needs_input);
        assert!(host.registry.subscriptions().is_empty());
        assert_eq!(host.detach(&dropped).await, Err(not_subscribed(&dropped)));
        host.close(session).await.unwrap();
    }

    /// The task of the session goes while a request is on its way. Whoever waits hears that
    /// the session ended, or the answer if that was sent just before.
    #[test_case(false ; "unread")]
    #[test_case(true ; "answered_last")]
    #[tokio::test]
    async fn a_request_to_a_session_that_is_gone_is_answered(is_told: bool) {
        let session = SessionId(SESSION_GONE.into());
        let (requests, inbox) = unbounded_channel();
        let (reply, answer) = oneshot::channel();
        drop(inbox);
        // The queue has it still.
        let mut unread = Some(reply);
        if is_told {
            let _ = unread.take().unwrap().send(());
        }

        let told = answered(&requests, answer, &session).now_or_never();

        let expected = if is_told {
            Ok(())
        } else {
            Err(ended(&session))
        };
        assert_eq!(told, Some(expected));
    }

    /// A caller that gave up before the reply leaves no client behind to
    /// attend asks for a grace period.
    #[tokio::test(start_paused = true)]
    async fn a_subscribe_nobody_waits_for_leaves_no_client() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (session, watching) = subscribed(&host, &cwd).await;
        let hosted = host.live(&session).unwrap();
        let (reply, abandoned) = oneshot::channel();
        drop(abandoned);

        let subscribe = Request::Subscribe {
            subscriber: interactive(),
            resume: None,
            rebind: None,
            reply,
        };
        hosted.requests.send(subscribe).unwrap();
        request(&hosted.requests, &session, |reply| Request::Summary {
            reply,
        })
        .await
        .unwrap();

        let registered: Vec<SubscriptionId> =
            host.registry.subscriptions().keys().cloned().collect();
        assert_eq!(registered, slice::from_ref(&watching.id));
        host.close(session).await.unwrap();
    }

    /// A client that renders more attaches mid-run. The tool set and every
    /// earlier message stay as they were, so the prompt cache holds (decision 6).
    #[tokio::test(start_paused = true)]
    async fn attaching_another_client_keeps_requests_append_only() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let mut script = guarded_then_reply();
        script.push(Turn::Text(REPLY));
        let provider = ScriptedProvider::new(script);
        let host = host(provider.clone(), &state, HostSettings::default());
        let (session, mut first) = subscribed(&host, &cwd).await;
        send(&host, &first, FIRST, prompt()).await;
        let ask = next_ask(&mut first).await;

        let richer = Subscriber {
            asks: AskKinds {
                permission: true,
                question: true,
                auth: true,
            },
            ..interactive()
        };
        let second = attach(&host, &session, richer).await;
        let allow = Command::Answer {
            ask,
            answer: AskAnswer::Permission {
                answer: PermissionAnswer::AllowOnce,
            },
        };
        send(&host, &first, SECOND, allow).await;
        next_run_end(&mut first).await;
        send(&host, &second, THIRD, prompt()).await;
        next_run_end(&mut first).await;

        assert_eq!(provider.requests(), 3);
        provider.assert_append_only();
        host.close(session).await.unwrap();
    }

    /// A command sent while an earlier one of its session still resolves,
    /// like a model switch warming the catalog, waits for it: commands apply
    /// in the order they were sent.
    #[tokio::test]
    async fn a_send_waits_for_the_one_before_it() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        let hosted = host.live(&session).unwrap();
        let resolving = hosted.sends.lock().await;

        let mut later = Box::pin(host.send(&subscription.id, CommandKey(FIRST.into()), draft()));
        assert!(futures::poll!(&mut later).is_pending());
        request(&hosted.requests, &session, |reply| Request::Summary {
            reply,
        })
        .await
        .unwrap();
        let drafted = iter::from_fn(|| subscription.events.next().now_or_never().flatten())
            .any(|event| matches!(event.event, SessionEvent::Draft { .. }));
        assert!(!drafted, "{OVERTAKEN}");

        drop(resolving);
        assert_eq!(later.await, Ok(CommandAck::Accepted));
        host.close(session).await.unwrap();
    }

    /// The open never waits on the catalog. What it could not price opens
    /// unpriced, and its price follows if a provider still serves the model.
    #[test_case(true ; "priced")]
    #[test_case(false ; "unknown_until_the_catalog_is_warm")]
    fn carried_spend_is_priced_at_once_only_where_it_can_be(is_priced: bool) {
        let mut stored = StoredSession::new(OTHER_MODEL, REPLY);
        stored.token_usage.input = RESTORED_INPUT;
        let cost = is_priced.then_some(RESTORED_COST);
        let row = stored.token_usage.billed(cost);
        stored.usage_by_spec_mut().insert(OTHER_MODEL.into(), row);
        let unpriced = match is_priced {
            true => Vec::new(),
            false => vec![(OTHER_MODEL.into(), stored.token_usage)],
        };

        let carried = carried(&stored, unpriced);

        assert_eq!(carried.pricing.is_none(), is_priced);
        assert_eq!(carried.totals.usage.input, RESTORED_INPUT);
        assert_eq!(carried.totals.cost, cost);
    }

    /// A flat subscription bills nothing, and a client shows what it saved.
    #[test]
    fn carried_spend_keeps_the_list_price_of_a_subscription() {
        let mut stored = StoredSession::new(OTHER_MODEL, REPLY);
        for (model, cost, list) in [
            (OTHER_MODEL, 0.0, Some(RESTORED_COST)),
            (CURATED_MODEL, RESTORED_COST, None),
        ] {
            let row = StoredTokenUsage {
                cost: Some(cost),
                subsidised_list_cost: list,
                ..StoredTokenUsage::default()
            };
            stored.usage_by_spec_mut().insert(model.into(), row);
        }

        let totals = carried(&stored, Vec::new()).totals;

        assert_eq!(totals.cost, Some(RESTORED_COST));
        assert_eq!(totals.list_cost, Some(2.0 * RESTORED_COST));
    }

    /// Counts its setups, so a test sees an open that set nothing up.
    struct CountingFactory {
        stack: ScriptedStack,
        setups: AtomicUsize,
    }

    #[async_trait]
    impl SessionFactory for CountingFactory {
        async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
            self.setups.fetch_add(1, Ordering::Relaxed);
            self.stack.setup(request).await
        }

        fn model_policy(&self) -> Arc<ModelPolicy> {
            self.stack.model_policy()
        }

        fn connector(&self) -> Option<Arc<dyn Connector>> {
            self.stack.connector()
        }
    }

    fn refused_model() -> StartConfig {
        StartConfig {
            model: Some(EXCLUDED_MODEL.into()),
            mode: Some(Mode::Plan { path: None }),
            ..StartConfig::default()
        }
    }

    /// An open the host refuses fails before the factory runs, so no MCP
    /// server starts and no plan file is made for it.
    #[test_case(refused_model() ; "refused_model")]
    #[tokio::test]
    async fn a_refused_open_sets_nothing_up(config: StartConfig) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let factory = Arc::new(CountingFactory {
            stack: ScriptedStack::new(ScriptedProvider::new(Vec::new())),
            setups: AtomicUsize::new(0),
        });
        let host = LocalHost::new(HostParams::new(
            factory.clone(),
            StateDir::from_path(state.path().to_path_buf()),
        ));

        let opened = host
            .open(OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: policy(),
                config,
                mcp_servers: Vec::new(),
            })
            .await;

        assert!(opened.is_err(), "{opened:?}");
        assert_eq!(factory.setups.load(Ordering::Relaxed), 0);
    }

    fn named(id: &str, message: Message) -> Message {
        Message {
            message_id: Some(id.into()),
            ..message
        }
    }

    /// A prompt, then a reply that called a tool whose result has not come.
    fn mid_call() -> Vec<Message> {
        let calling = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: GUARDED_CALL.into(),
                name: GUARDED_CALL.into(),
                input: json!({ REPLY: REPLY }),
                thought_signature: None,
                input_error: None,
            }],
            ..Message::default()
        };
        vec![
            named(PROMPTED, Message::user(REPLY.into())),
            named(CALLING, calling),
        ]
    }

    fn at(message: &str, side: CursorSide) -> Option<Cursor> {
        Some(Cursor {
            message: MessageId(message.into()),
            side,
        })
    }

    #[test_case(None, Ok(1) ; "latest_stops_before_an_open_call")]
    #[test_case(at(PROMPTED, CursorSide::Before), Ok(0) ; "before_the_first")]
    #[test_case(at(PROMPTED, CursorSide::After), Ok(1) ; "after_a_prompt")]
    #[test_case(at(CALLING, CursorSide::After), Err(RejectCode::CursorNotCuttable) ; "between_a_call_and_its_result")]
    #[test_case(at(GUARDED_CALL, CursorSide::After), Err(RejectCode::InvalidCursor) ; "a_message_never_announced")]
    fn a_cut_keeps_whole_tool_calls(at: Option<Cursor>, kept: Result<usize, RejectCode>) {
        let cut = cut_at(&mid_call(), at.as_ref(), |message| message);
        let cut = cut.map_err(|refused| match refused {
            ApiError::Rejected { code, .. } => code,
            other => panic!("{other:?}"),
        });
        assert_eq!(cut, kept);
    }

    /// Ids a stored history lacked come from the session and the place, so
    /// every reopen gives the same, and ids it kept stay.
    #[test]
    fn stored_messages_are_named_the_same_on_every_reopen() {
        let session = MakiId::generate();
        let stored = || {
            vec![
                Message::user(REPLY.into()),
                named(PROMPTED, Message::user(REPLY.into())),
            ]
        };
        let (mut once, mut again) = (stored(), stored());
        name_stored(&mut once, session);
        name_stored(&mut again, session);

        assert_eq!(once, again);
        assert_eq!(once[1].message_id.as_deref(), Some(PROMPTED));
        assert_ne!(once[0].message_id, None);
    }

    /// Attach and reopen both open a stored history through
    /// [`opened_history`], and the tab names a message of its copy of the
    /// file by [`stored_message_id`], so all of them agree on every stored
    /// name. A name a message holds is never given again, and what the
    /// repair adds is named too.
    #[test]
    fn every_open_path_names_a_stored_history_alike() {
        let session = MakiId::generate();
        let taken = format!("{session}{STORED_ID_SEPARATOR}1");
        let calling = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(
                GUARDED_CALL,
                GUARDED_CALL,
                Value::Null,
            )],
            ..Message::default()
        };
        let stored = vec![
            Message::user(REPLY.into()),
            Message::user(REPLY.into()),
            named(&taken, Message::user(REPLY.into())),
            calling,
        ];

        let opened = opened_history(stored.clone(), session);
        let reopened = opened_history(stored.clone(), session);

        let ids: HashSet<&str> = opened
            .iter()
            .filter_map(|message| message.message_id.as_deref())
            .collect();
        assert_eq!(opened.len(), stored.len() + 1, "{NOT_REPAIRED}");
        assert_eq!(ids.len(), opened.len(), "{NAMED_TWICE}");
        for (index, (once, again)) in opened.iter().zip(&reopened).take(stored.len()).enumerate() {
            assert_eq!(once.message_id, again.message_id, "{NAMES_MOVED}");
            assert_eq!(
                once.message_id,
                stored_message_id(&stored, session, index),
                "{TAB_DISAGREES}"
            );
        }
    }

    /// A session stored in `cwd` with `messages`, as written before the host
    /// kept message ids.
    fn store(storage: &StateDir, cwd: &Path, messages: Vec<Message>) -> StoredSession {
        let mut stored = StoredSession::new(OTHER_MODEL, &cwd.to_string_lossy());
        for message in messages {
            stored.push_message(message);
        }
        let claim = SessionClaim::acquire(stored.id, storage).unwrap();
        stored.save(&claim, storage).unwrap();
        stored
    }

    /// The ids of the history a fork of `source` starts with.
    async fn forked_ids(host: &LocalHost, source: &SessionId) -> Vec<Option<String>> {
        let (_, resumed, _) = host.fork(source, None, None, None).await.unwrap();
        resumed
            .history
            .into_iter()
            .map(|message| message.message_id)
            .collect()
    }

    /// A stored history is named from the session id itself, so a client
    /// that spells it as a UUID is told, and forks, the ids a base58 one is.
    #[tokio::test]
    async fn stored_names_ignore_how_the_client_spelled_the_session() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let stored = store(&storage, cwd.path(), vec![Message::user(REPLY.into())]);
        let as_uuid = SessionId(
            stored
                .id
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        );
        let canonical = vec![Some(format!("{}{STORED_ID_SEPARATOR}0", stored.id))];
        let host = scripted_host(Vec::new(), &state);

        assert_eq!(forked_ids(&host, &as_uuid).await, canonical);
        let resumed = host
            .open(OpenSession::Resume {
                id: as_uuid,
                cwd: None,
                policy: policy(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(forked_ids(&host, &resumed.id).await, canonical);
    }

    /// A live source forks from its own copy, so what it holds that storage
    /// has not yet (a tool's output, the context it measured) comes along.
    #[test]
    fn a_live_fork_keeps_what_storage_has_not_yet() {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let stored = store(
            &storage,
            state.path(),
            vec![named(PROMPTED, Message::user(REPLY.into()))],
        );
        let mut kept = stored.clone();
        kept.insert_tool_output(
            GUARDED_CALL.into(),
            Arc::new(ToolOutput::Plain(REPLY.into())),
        );
        let answer = Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(GUARDED_CALL, REPLY, false)],
            ..Message::default()
        };
        let mut messages = mid_call();
        messages.push(named(ANSWERED, answer));
        let live = Transcript {
            cwd: state.path().to_path_buf(),
            messages: messages.clone(),
            context_size: KEPT_CONTEXT,
            model: OTHER_MODEL.into(),
            kept: Some(Arc::new(kept)),
        };

        let source = SessionId(stored.id.to_string());
        let claim = SessionClaim::fresh(&storage);
        let (fork, ..) = fork_stored(&source, Some(live), None, None, claim, &storage).unwrap();

        assert_eq!(fork.messages(), messages.as_slice());
        assert!(fork.tool_outputs().contains_key(GUARDED_CALL));
        assert_eq!(fork.meta.context_size, KEPT_CONTEXT);
    }

    /// The copy takes a task with the `batch` two levels above it, on either side
    /// of the cut. What a plugin ran beside the chat goes along, and so does a
    /// task an older build stored without its owner.
    #[test_case(false, true ; "stored_behind_the_batch")]
    #[test_case(false, false ; "stored_over_the_batch")]
    #[test_case(true, true ; "live_behind_the_batch")]
    #[test_case(true, false ; "live_over_the_batch")]
    fn a_fork_takes_a_nested_task_only_with_its_batch(is_live: bool, kept: bool) {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let mut messages = mid_call();
        let result = ContentBlock::tool_result(GUARDED_CALL, REPLY, false);
        messages.push(named(
            ANSWERED,
            Message {
                content: vec![result],
                ..Message::default()
            },
        ));
        messages.push(named(SECOND, Message::user(REPLY.into())));
        let calling = |call: &str| Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(call, GUARDED_CALL, Value::Null)],
            ..Message::default()
        };
        // The id of each, the call it ran under and the one it made.
        let tasks = [
            (DEEP_TASK, Some(NESTED_CALL), DEEP_CALL),
            (NESTED_TASK, Some(GUARDED_CALL), NESTED_CALL),
            (MONITOR_TASK, None, MONITOR_CALL),
        ];
        let mut stored = store(&storage, state.path(), messages.clone());
        for (id, _, call) in tasks {
            stored.set_subagent_messages(id.into(), vec![calling(call)], tool_use_ids);
            let output = ToolOutput::Plain(REPLY.into());
            stored.insert_tool_output(call.into(), Arc::new(output));
        }
        let subagents = tasks.map(|(id, under, _)| StoredSubagent {
            tool_use_id: id.into(),
            name: id.into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: Some(Arc::from(TEST_PLUGIN)),
            parent_call: under.map(str::to_owned),
            cost: None,
            started_at: None,
            ended_at: None,
            error: None,
        });
        stored.set_subagents(subagents.to_vec());
        let source_claim = SessionClaim::acquire(stored.id, &storage).unwrap();
        stored.save(&source_claim, &storage).unwrap();
        let live = is_live.then(|| Transcript {
            cwd: state.path().to_path_buf(),
            messages,
            context_size: KEPT_CONTEXT,
            model: OTHER_MODEL.into(),
            kept: Some(Arc::new(stored.clone())),
        });

        let source = SessionId(stored.id.to_string());
        let at = at(if kept { ANSWERED } else { PROMPTED }, CursorSide::After);
        let claim = SessionClaim::fresh(&storage);
        let (fork, ..) = fork_stored(&source, live, None, at.as_ref(), claim, &storage).unwrap();

        for (id, under, call) in tasks {
            let found = [
                fork.subagents().iter().any(|task| task.tool_use_id == id),
                fork.subagent_messages().contains_key(id),
                fork.tool_outputs().contains_key(call),
            ];
            assert_eq!(found, [kept || under.is_none(); 3], "{id}");
        }
    }

    /// A shorter copy measures only what it kept, or its first prompt
    /// would compact it.
    #[test]
    fn a_fork_at_a_cursor_measures_what_it_kept() {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let mut stored = store(&storage, state.path(), mid_call());
        stored.meta.context_size = KEPT_CONTEXT;
        stored
            .save(
                &SessionClaim::acquire(stored.id, &storage).unwrap(),
                &storage,
            )
            .unwrap();

        let source = SessionId(stored.id.to_string());
        let at = at(PROMPTED, CursorSide::After);
        let claim = SessionClaim::fresh(&storage);
        let (fork, ..) = fork_stored(&source, None, None, at.as_ref(), claim, &storage).unwrap();

        assert_eq!(fork.messages().len(), 1);
        assert!(fork.meta.context_size < KEPT_CONTEXT, "{FORK_MEASURED_ALL}");
    }

    /// The copy's model holds no receipt for a call the cut left out, so nothing
    /// may tell it that the result was lost. A live source can have moved a call
    /// its clients were not told of yet. One from before a compaction is no
    /// message's any more, and its model still waits.
    #[test_case(false ; "stored")]
    #[test_case(true ; "live")]
    fn a_fork_is_owed_nothing_for_the_calls_it_left_out(is_live: bool) {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let result = Message {
            content: vec![ContentBlock::tool_result(GUARDED_CALL, REPLY, false)],
            ..Message::default()
        };
        let untold = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(
                UNTOLD_CALL,
                GUARDED_CALL,
                Value::Null,
            )],
            ..Message::default()
        };
        let mut messages = mid_call();
        messages.push(named(ANSWERED, result));
        let mut source = messages.clone();
        source.push(named(UNTOLD_CALL, untold));
        let mut stored = store(&storage, state.path(), source.clone());
        stored.meta.pending_background = [GUARDED_CALL, UNTOLD_CALL, SUMMARIZED_CALL]
            .map(str::to_owned)
            .to_vec();
        let live = is_live.then(|| Transcript {
            cwd: state.path().to_path_buf(),
            messages,
            context_size: KEPT_CONTEXT,
            model: OTHER_MODEL.into(),
            kept: Some(Arc::new(stored.clone())),
        });
        let source_claim = SessionClaim::acquire(stored.id, &storage).unwrap();
        stored.save(&source_claim, &storage).unwrap();
        let source = SessionId(stored.id.to_string());

        for (at, owed) in [
            (None, &[GUARDED_CALL, SUMMARIZED_CALL][..]),
            (at(PROMPTED, CursorSide::After), &[SUMMARIZED_CALL]),
        ] {
            let claim = SessionClaim::fresh(&storage);
            let live = live.clone();
            let (fork, ..) =
                fork_stored(&source, live, None, at.as_ref(), claim, &storage).unwrap();
            assert_eq!(fork.meta.pending_background, owed, "{ANSWERS_NO_CALL}");
        }
    }

    /// The copy keeps the receipt of a moved call and not its answer, which only
    /// the source's model read. A live source can have it before its clients do.
    #[test_case(false, false ; "stored")]
    #[test_case(true, false ; "live")]
    #[test_case(true, true ; "live_and_untold")]
    fn a_fork_is_owed_the_answers_it_cut(is_live: bool, is_untold: bool) {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let receipt = Message {
            receipts: vec![GUARDED_CALL.into()],
            content: vec![ContentBlock::tool_result(GUARDED_CALL, REPLY, false)],
            ..Message::default()
        };
        let answer = Message {
            answers: Some(TaskAnswer::Settles(TaskSettled {
                task: GUARDED_CALL.into(),
                end: TaskEnd::Finished,
            })),
            ..Message::observation(REPLY.into())
        };
        let mut messages = mid_call();
        messages.push(named(ANSWERED, receipt));
        let told_untold = messages.clone();
        messages.push(named(SECOND, answer));
        let stored = store(&storage, state.path(), messages.clone());
        let live = is_live.then(|| Transcript {
            cwd: state.path().to_path_buf(),
            messages: if is_untold { told_untold } else { messages },
            context_size: KEPT_CONTEXT,
            model: OTHER_MODEL.into(),
            kept: Some(Arc::new(stored.clone())),
        });
        let source = SessionId(stored.id.to_string());

        for (at, owed) in [
            (at(ANSWERED, CursorSide::After), &[GUARDED_CALL][..]),
            (at(PROMPTED, CursorSide::After), &[]),
        ] {
            let claim = SessionClaim::fresh(&storage);
            let live = live.clone();
            let (fork, ..) =
                fork_stored(&source, live, None, at.as_ref(), claim, &storage).unwrap();
            assert_eq!(fork.meta.pending_background, owed, "{ANSWERS_NO_CALL}");
        }
    }

    /// The panic goes on, but only once the last state is on disk. No end is
    /// told, since the session did not end well.
    #[test_case(false ; "left_alone")]
    #[test_case(true ; "closed_meanwhile")]
    #[tokio::test]
    async fn an_agent_that_panics_loses_nothing_it_did(is_closed: bool) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let script = vec![Turn::Text(REPLY), Turn::Panic(REFUSED)];
        let host = scripted_host(script, &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_run_end(&mut subscription).await;
        send(&host, &subscription, SECOND, prompt()).await;
        if is_closed {
            assert_eq!(host.close(session.clone()).await, Err(ended(&session)));
        }
        let mut has_ended = false;
        while let Some(told) = subscription.events.next().await {
            has_ended |= matches!(told.event, SessionEvent::SessionEnded { .. });
        }

        assert!(!has_ended, "{PANIC_STORED}");
        let stored = load(&state, &session).expect(PANIC_STORED);
        let last = stored.messages().last().unwrap().message_id.as_deref();
        assert_eq!(last, Some(SECOND), "{PANIC_STORED}");
    }

    /// Takes the agent down as it connects for the last time. The host hands over what it
    /// can meanwhile.
    struct Dies {
        model: ScriptedProvider,
        connects_left: AtomicUsize,
    }

    impl Connector for Dies {
        fn connect<'a>(
            &'a self,
            model: &'a mut Model,
            timeouts: Timeouts,
        ) -> ProviderFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            Box::pin(async move {
                time::sleep(GRACE_MARGIN).await;
                let left = self.connects_left.fetch_sub(1, Ordering::Relaxed);
                assert!(left > 0, "{REFUSED}");
                self.model.connect(model, timeouts).await
            })
        }
    }

    /// The run of a prompt has no message yet, or never started. Nothing tells the recorder
    /// that it ended.
    #[test_case(0 ; "ahead_of_the_run")]
    #[test_case(1 ; "as_the_run_starts")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_of_an_agent_that_panics_stays_queued(connects_left: usize) {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let model = ScriptedProvider::model().spec();
        let mut stored = StoredSession::new(&model, &state.path().to_string_lossy());
        stored.push_message(named(PROMPTED, Message::user(ANSWER.into())));
        let claim = SessionClaim::acquire(stored.id, &storage).unwrap();
        stored.save(&claim, &storage).unwrap();
        drop(claim);
        let dies = Dies {
            model: ScriptedProvider::new(Vec::new()),
            connects_left: connects_left.into(),
        };
        let stack = ScriptedStack::with_registry(dies, Arc::new(ToolRegistry::new()));
        let host = LocalHost::new(HostParams::new(Arc::new(stack), storage));
        let session = resume_id(&host, SessionId(stored.id.to_string())).await;
        let mut subscription = attach(&host, &session, interactive()).await;
        // A run connects the model it finds changed.
        let change = ConfigChange::Model {
            model: UNLEVELED.into(),
        };
        send(&host, &subscription, FIRST, Command::Config { change }).await;
        send(&host, &subscription, SECOND, prompt()).await;

        let mut started = 0;
        while let Some(told) = subscription.events.next().await {
            started += usize::from(matches!(told.event, SessionEvent::RunStarted { .. }));
        }

        assert_eq!(started, 1);
        let queued = load(&state, &session).unwrap().meta.queued_messages;
        assert_eq!(queued, [REPLY], "{PANIC_STORED}");
    }

    /// What a client is told a session cost is what its file will say, on
    /// whichever model it goes on.
    #[test_case(false ; "with_no_row")]
    #[test_case(true ; "with_a_row_for_a_part")]
    #[tokio::test]
    async fn a_resume_on_another_model_tells_what_the_file_says(has_row: bool) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let mut stored = StoredSession::new(CURATED_MODEL, &cwd.path().to_string_lossy());
        stored.push_message(Message::user(REPLY.into()));
        stored.meta.fast = true;
        stored.token_usage.input = RESTORED_INPUT;
        if has_row {
            let (provider, model) = CURATED_MODEL.split_once('/').unwrap();
            let part = StoredTokenUsage {
                input: RESTORED_INPUT / 2,
                cost: Some(RESTORED_COST),
                ..StoredTokenUsage::default()
            };
            stored.add_model_usage(model, provider, part);
        }
        let claim = SessionClaim::acquire(stored.id, &storage).unwrap();
        stored.save(&claim, &storage).unwrap();
        drop(claim);
        let provider = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let stack = ScriptedStack::new(provider).refusing(CURATED_MODEL);
        let host = LocalHost::new(HostParams::new(Arc::new(stack), storage));

        let session = resume(&host, &stored).await;
        let mut subscription = attach(&host, &session, interactive()).await;
        send(&host, &subscription, FIRST, prompt()).await;
        send(&host, &subscription, SECOND, Command::EndInput).await;
        let mut told = None;
        while let Some(event) = subscription.events.next().await {
            if let SessionEvent::Usage { totals, .. } = event.event {
                told = totals.cost;
            }
        }

        let stored = load(&state, &session).unwrap();
        let row = stored.usage_by_spec()[CURATED_MODEL];
        assert_eq!(row.input, RESTORED_INPUT, "{ONE_PRICE}");
        assert!(row.cost.is_some_and(|cost| cost > 0.0), "{ONE_PRICE}");
        assert_eq!(told, row.cost, "{ONE_PRICE}");
    }

    /// A model that ran in an earlier process has its row from the first event on, with the
    /// list price of what a subscription paid.
    #[tokio::test]
    async fn a_client_hears_what_each_model_cost() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let mut stored = StoredSession::new(OTHER_MODEL, &cwd.path().to_string_lossy());
        stored.push_message(Message::user(REPLY.into()));
        stored.token_usage.input = RESTORED_INPUT;
        let row = StoredTokenUsage {
            input: RESTORED_INPUT,
            cost: Some(0.0),
            subsidised_list_cost: Some(RESTORED_COST),
            ..StoredTokenUsage::default()
        };
        stored.usage_by_spec_mut().insert(OTHER_MODEL.into(), row);
        let claim = SessionClaim::acquire(stored.id, &storage).unwrap();
        stored.save(&claim, &storage).unwrap();
        drop(claim);
        let provider = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
        let stack = ScriptedStack::new(provider).refusing(OTHER_MODEL);
        let host = LocalHost::new(HostParams::new(Arc::new(stack), storage));

        let session = resume(&host, &stored).await;
        let mut subscription = attach(&host, &session, interactive()).await;
        send(&host, &subscription, FIRST, prompt()).await;
        send(&host, &subscription, SECOND, Command::EndInput).await;
        let mut told = Vec::new();
        while let Some(event) = subscription.events.next().await {
            if let SessionEvent::Spend { models } = event.event {
                told.push(models);
            }
        }

        assert_eq!(told[0], spent_by_model(&stored), "{ONE_PRICE}");
        let list_cost = told[0][0].spent.list_cost;
        assert_eq!(list_cost, Some(RESTORED_COST), "{ONE_PRICE}");
        let last = told.pop().unwrap();
        assert_eq!(last.len(), 2, "{ONE_PRICE}");
        let stored = load(&state, &session).unwrap();
        assert_eq!(last, spent_by_model(&stored), "{ONE_PRICE}");
    }

    /// Nothing of it is on disk yet, but the user saw it.
    #[tokio::test]
    async fn a_delete_finds_a_session_whose_first_write_is_owed() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(vec![Turn::Text(REPLY)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        let _open = subscribed(&host, &cwd).await;
        let blocker = state.path().join(SESSIONS_DIR);
        fs::create_dir_all(blocker.join(format!("{session}.jsonl.tmp"))).unwrap();
        send(&host, &subscription, FIRST, prompt()).await;
        next_run_end(&mut subscription).await;
        host.close(session.clone()).await.unwrap();

        assert_eq!(host.delete(session.clone()).await, Ok(()));
        assert_eq!(host.delete(session.clone()).await, Err(not_found(&session)));
    }

    /// A write that failed is still tried again after its session closed, which
    /// would bring back what the user deleted. It also holds the claim the
    /// delete needs.
    #[tokio::test]
    async fn a_delete_takes_a_write_still_owed() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(vec![Turn::Text(REPLY), Turn::Text(REPLY)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        // Keeps the writer up once the other one ended.
        let _open = subscribed(&host, &cwd).await;
        let blocker = state.path().join(SESSIONS_DIR);
        let blocker = blocker.join(format!("{session}.jsonl.tmp"));
        fs::create_dir_all(&blocker).unwrap();
        send(&host, &subscription, FIRST, prompt()).await;
        next_run_end(&mut subscription).await;

        assert_eq!(
            host.delete(session.clone()).await,
            Ok(()),
            "{STAYS_DELETED}"
        );
        fs::remove_dir(&blocker).unwrap();
        assert!(host.writer().flush().await.is_empty(), "{STAYS_DELETED}");
        assert!(load(&state, &session).is_err(), "{STAYS_DELETED}");
        let never = SessionId(mint());
        assert_eq!(host.delete(never.clone()).await, Err(not_found(&never)));
    }

    /// The cut the client sees ends a rewind, names the client that asked,
    /// and the context it left follows it. One that keeps the prompt takes
    /// off what it dropped, and one that empties the session measures, and
    /// names, nothing.
    #[test_case(CursorSide::Before, None ; "before_the_prompt_empties_it")]
    #[test_case(CursorSide::After, Some(FIRST) ; "after_it_keeps_the_prompt")]
    #[tokio::test]
    async fn a_rewind_cuts_what_every_client_was_told(side: CursorSide, kept: Option<&str>) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(vec![Turn::Text(REPLY)], &state);
        let (_, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        let measured = measured_run_end(&mut subscription).await;

        let to = Cursor {
            message: MessageId(FIRST.into()),
            side,
        };
        send(&host, &subscription, SECOND, Command::Rewind { to }).await;

        let cut = next_cut(&mut subscription).await;
        assert_eq!(cut.keep_through, kept.map(|id| MessageId(id.into())));
        assert_eq!(cut.by.as_ref(), Some(&subscription.id), "{CUT_UNNAMED}");
        match kept {
            None => {
                assert_eq!(cut.context_size, Some(0));
                assert_eq!(cut.usage_names, MessageId(String::new()), "{EMPTY_NAMED}");
            }
            Some(_) => {
                let size = cut.context_size.unwrap_or_default();
                assert!(
                    size > 0 && size < measured,
                    "{CUT_MISMEASURED}: {size} of {measured}"
                );
            }
        }
    }

    /// The host cuts a run still open, whose ask then goes, and the agent
    /// cuts once it ended.
    #[tokio::test]
    async fn a_rewind_cuts_an_open_run_first() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(guarded_then_reply(), &state);
        let (_, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_ask(&mut subscription).await;

        let to = Cursor {
            message: MessageId(FIRST.into()),
            side: CursorSide::Before,
        };
        send(&host, &subscription, SECOND, Command::Rewind { to }).await;

        let cut = next_cut(&mut subscription).await;
        assert!(cut.after_run_end, "{RUN_NOT_CUT}");
        assert_eq!(cut.keep_through, None);
    }

    /// A summary took the call, and a rewind the summary. The job runs on, as that
    /// of any call a rewind cut, so clients still list it and can stop it. How it
    /// ended is nothing to the next prompt.
    #[tokio::test]
    async fn a_rewind_to_nothing_leaves_a_summarized_job_to_the_clients_alone() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let provider = ScriptedProvider::new(vec![
            Turn::tool(PARKED_CALL, PARK_TOOL, json!({})),
            Turn::Text(REPLY),
            Turn::Text(REPLY),
            Turn::Text(REPLY),
        ]);
        let (_plugins, host) = plugin_host(PARK_SRC, provider, &state);
        let (_, mut subscription) = detached(&host, &cwd).await;
        let mut view = SessionView::default();
        let mut hear = |events: Vec<Sequenced>| {
            events.iter().for_each(|event| view.apply(event));
            view.clone()
        };
        send(&host, &subscription, FIRST, prompt()).await;
        hear(events_until(&mut subscription, root_run_ended).await);
        let compact = Command::Compact { instructions: None };
        send(&host, &subscription, SECOND, compact).await;
        let summarized = hear(events_until(&mut subscription, root_run_ended).await);

        let to = Cursor {
            message: summarized.root.transcript[0].id.clone(),
            side: CursorSide::Before,
        };
        send(&host, &subscription, THIRD, Command::Rewind { to }).await;
        let is_cut = |event: &Sequenced| matches!(event.event, SessionEvent::HistoryReset { .. });
        let emptied = hear(events_until(&mut subscription, is_cut).await);
        let parked = ToolCallId(PARKED_CALL.into());
        assert!(emptied.root.transcript.is_empty());
        assert!(emptied.root.calls[&parked].call.backgrounded);
        assert_eq!(emptied.background.len(), 1);

        let stop = Command::Cancel {
            target: CancelTarget::Tool {
                call: parked.clone(),
            },
        };
        send(&host, &subscription, FOURTH, stop).await;
        let is_over = |event: &Sequenced| matches!(&event.event, SessionEvent::Background { tasks, .. } if tasks.is_empty());
        let stopped = hear(events_until(&mut subscription, is_over).await);
        assert_eq!(
            stopped.root.calls[&parked].call.status,
            ToolStatus::Cancelled
        );

        send(&host, &subscription, FIFTH, prompt()).await;
        let answered = hear(events_until(&mut subscription, root_run_ended).await);
        let said = answered.root.transcript.iter();
        let said: Vec<&str> = said
            .filter_map(|told| told.message.first_text_content())
            .collect();
        assert_eq!(said, [REPLY, REPLY]);
    }

    /// A rewind to nothing takes a stored session off disk once every
    /// client was told of the cut, whoever wrote the file: this host after
    /// a turn, or storage for a session loaded and rewound before any.
    #[test_case(true ; "written_by_a_turn")]
    #[test_case(false ; "loaded_and_rewound_at_once")]
    #[tokio::test]
    async fn a_rewind_to_nothing_takes_the_session_off_disk(by_turn: bool) {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = scripted_host(vec![Turn::Text(REPLY)], &state);
        let (session, mut subscription, first) = if by_turn {
            let (session, mut subscription) = subscribed(&host, &cwd).await;
            send(&host, &subscription, FIRST, prompt()).await;
            next_run_end(&mut subscription).await;
            (session, subscription, FIRST.to_owned())
        } else {
            let messages = vec![Message::user(REPLY.into())];
            let stored = store(&storage, cwd.path(), messages.clone());
            let session = resume(&host, &stored).await;
            let subscription = attach(&host, &session, interactive()).await;
            let first = stored_message_id(&messages, stored.id, 0).unwrap();
            (session, subscription, first)
        };

        let to = Cursor {
            message: MessageId(first),
            side: CursorSide::Before,
        };
        send(&host, &subscription, SECOND, Command::Rewind { to }).await;
        next_cut(&mut subscription).await;
        send(&host, &subscription, THIRD, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}

        let id = session_ref(&session).unwrap().id();
        assert!(
            StoredSession::read_only(id, &storage).is_err(),
            "{EMPTIED_KEPT}"
        );
    }

    /// A prompt queued behind a rewind to nothing may store the session
    /// again before the host deletes it, and then the file stays.
    #[tokio::test]
    async fn a_prompt_queued_behind_a_rewind_keeps_the_file() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = scripted_host(vec![Turn::Text(REPLY), Turn::Text(REPLY)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_run_end(&mut subscription).await;

        let to = Cursor {
            message: MessageId(FIRST.into()),
            side: CursorSide::Before,
        };
        send(&host, &subscription, SECOND, Command::Rewind { to }).await;
        send(&host, &subscription, THIRD, prompt()).await;
        send(&host, &subscription, FOURTH, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}

        let id = session_ref(&session).unwrap().id();
        let stored = StoredSession::read_only(id, &storage).expect(QUEUED_WRITE_DELETED);
        assert_eq!(
            stored
                .messages()
                .first()
                .and_then(|m| m.message_id.as_deref()),
            Some(THIRD),
            "{QUEUED_WRITE_DELETED}"
        );
    }

    #[tokio::test]
    async fn a_rewind_to_a_message_never_told_is_refused() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(Vec::new(), &state);
        let (_, subscription) = subscribed(&host, &cwd).await;

        let to = Cursor {
            message: MessageId(GUARDED_CALL.into()),
            side: CursorSide::Before,
        };
        let refused = host
            .send(
                &subscription.id,
                CommandKey(FIRST.into()),
                Command::Rewind { to },
            )
            .await;

        assert_eq!(
            refused,
            Err(rejected(RejectCode::InvalidCursor, UNKNOWN_MESSAGE))
        );
    }

    async fn resume(host: &LocalHost, stored: &StoredSession) -> SessionId {
        resume_id(host, SessionId(stored.id.to_string())).await
    }

    async fn resume_id(host: &LocalHost, id: SessionId) -> SessionId {
        host.open(OpenSession::Resume {
            id,
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        })
        .await
        .unwrap()
        .id
    }

    /// The context the last root `Usage` of the run measured, at its end.
    async fn measured_run_end(subscription: &mut Subscription) -> u32 {
        let mut measured = 0;
        while let Some(event) = subscription.events.next().await {
            match event.event {
                SessionEvent::Usage { context_size, .. } if event.origin.is_none() => {
                    measured = context_size.unwrap_or_default();
                }
                SessionEvent::RunEnded { .. } if event.origin.is_none() => return measured,
                _ => {}
            }
        }
        panic!("{RUN_NEVER_ENDED}");
    }

    /// What a client sees of a rewind: the reset and the `Usage` after it.
    struct Cut {
        keep_through: Option<MessageId>,
        /// Who the reset names as its cause.
        by: Option<SubscriptionId>,
        usage_names: MessageId,
        context_size: Option<u32>,
        /// A root run ended before the reset.
        after_run_end: bool,
    }

    async fn next_cut(subscription: &mut Subscription) -> Cut {
        let mut after_run_end = false;
        let mut reset = None;
        while let Some(event) = subscription.events.next().await {
            match event.event {
                SessionEvent::RunEnded { .. } if event.origin.is_none() => after_run_end = true,
                SessionEvent::HistoryReset {
                    keep_through,
                    messages,
                } if messages.is_empty() => reset = Some((keep_through, event.by)),
                SessionEvent::Usage {
                    message,
                    context_size,
                    ..
                } => {
                    if let Some((keep_through, by)) = reset.take() {
                        return Cut {
                            keep_through,
                            by,
                            usage_names: message,
                            context_size,
                            after_run_end,
                        };
                    }
                }
                _ => {}
            }
        }
        panic!("{NOT_CUT}");
    }

    async fn streaming(subscription: &mut Subscription) {
        events_until(subscription, |event| {
            matches!(event.event, SessionEvent::MessageChunk { .. })
        })
        .await;
    }

    fn cancel_all() -> Command {
        Command::Cancel {
            target: CancelTarget::All,
        }
    }

    fn load(state: &TempDir, session: &SessionId) -> Result<StoredSession, SessionError> {
        let storage = StateDir::from_path(state.path().to_path_buf());
        StoredSession::load(session_ref(session).unwrap().id(), &storage)
    }

    fn prompts(stored: &StoredSession) -> usize {
        let prompts = stored.messages().iter();
        prompts
            .filter(|message| message.user_text() == Some(REPLY))
            .count()
    }

    /// A cancel while the model streams, then a close: the run adds its
    /// cut-off note only as it hears the cancel, and the session's last
    /// checkpoint, flushed before the close is answered, still puts it on disk.
    #[tokio::test]
    async fn a_run_cut_short_leaves_its_cut_off_note_on_disk() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(vec![Turn::Stall(PARTIAL)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        streaming(&mut subscription).await;

        send(&host, &subscription, SECOND, cancel_all()).await;
        host.close(session.clone()).await.unwrap();

        let stored = load(&state, &session).expect(CUT_NOTE_STORED);
        // The cancel marker follows the cut reply, so the reply is not last.
        let reply = stored
            .messages()
            .iter()
            .rfind(|message| message.role == Role::Assistant)
            .expect(CUT_NOTE_STORED);
        let text = reply.first_text_content().expect(CUT_NOTE_STORED);
        assert_eq!(
            text,
            format!("{PARTIAL}\n\n{}", Cutter::User.cut_reply_note()),
            "{CUT_NOTE_STORED}"
        );
    }

    /// A cancel before the model's first token leaves the prompt and the
    /// cancel marker, no answer, and that reaches disk: only a failed run
    /// leaves a new session unborn. A run that fails after it keeps it.
    #[tokio::test]
    async fn a_failed_run_after_a_cancelled_one_keeps_the_session() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        // An empty delta: the request is out, and the cancel lands before its
        // first token.
        let script = vec![Turn::Stall(""), Turn::Refuse(REFUSED)];
        let host = scripted_host(script, &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        streaming(&mut subscription).await;

        send(&host, &subscription, SECOND, cancel_all()).await;
        next_run_end(&mut subscription).await;
        send(&host, &subscription, THIRD, prompt()).await;
        next_run_end(&mut subscription).await;
        host.close(session.clone()).await.unwrap();

        let stored = load(&state, &session).expect(SESSION_KEPT);
        assert!(prompts(&stored) > 0, "{SESSION_KEPT}");
    }

    /// A new session gets no file until a model answered. The failed run's
    /// prompt stays in the history meanwhile, so the model sees it again,
    /// and the first write carries it along with the answered one.
    #[tokio::test]
    async fn a_failed_first_run_writes_nothing_and_the_first_answer_stores_its_prompt() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let script = vec![Turn::Refuse(REFUSED), Turn::Text(ANSWER)];
        let host = scripted_host(script, &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_run_end(&mut subscription).await;
        host.writer().flush().await;
        assert!(load(&state, &session).is_err(), "{UNBORN_UNWRITTEN}");

        send(&host, &subscription, SECOND, prompt()).await;
        send(&host, &subscription, THIRD, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}

        let stored = load(&state, &session).expect(BORN_KEEPS_PROMPTS);
        assert_eq!(prompts(&stored), PROMPTS_SENT, "{BORN_KEEPS_PROMPTS}");
        let reply = stored
            .messages()
            .last()
            .and_then(Message::first_text_content);
        assert_eq!(reply, Some(ANSWER), "{BORN_KEEPS_PROMPTS}");
    }

    /// The run waits on a question for as long as it likes, and all it did
    /// until then is on disk without another event.
    #[tokio::test(start_paused = true)]
    async fn an_open_run_is_on_disk_as_it_goes() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(guarded_then_reply(), &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        next_ask(&mut subscription).await;

        time::sleep(GRACE_MARGIN * 2).await;
        host.writer().flush().await;

        let stored = load(&state, &session).expect(SAVED_AS_IT_GOES);
        let calls = stored.messages().iter().flat_map(tool_use_ids);
        assert_eq!(calls.collect::<Vec<_>>(), [GUARDED_CALL]);
        assert!(!stored.usage_by_spec().is_empty(), "{SAVED_AS_IT_GOES}");
        host.close(session).await.unwrap();
    }

    /// The prompt makes the session write itself to storage.
    #[tokio::test]
    async fn close_tells_a_session_that_ended_from_one_that_never_was() {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        let host = scripted_host(vec![Turn::Text(REPLY)], &state);
        let (session, mut subscription) = subscribed(&host, &cwd).await;
        send(&host, &subscription, FIRST, prompt()).await;
        send(&host, &subscription, SECOND, Command::EndInput).await;
        while subscription.events.next().await.is_some() {}

        assert_eq!(host.close(session.clone()).await, Err(ended(&session)));
        let never = SessionId(mint());
        assert_eq!(host.close(never.clone()).await, Err(not_found(&never)));
    }
}
