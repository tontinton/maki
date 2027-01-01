use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, c_int};
use std::fmt::Display;
use std::future::{Future, pending, poll_fn};
use std::panic::catch_unwind;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use maki_agent::agent::CompactAnswer;
use maki_agent::cancel::{CancelMap, CancelSlot, CancelToken};
use maki_agent::channel::try_recv;
use maki_agent::permissions::{LayerAnswer, LayerVerdict, PluginRuleStore};
use maki_agent::prompt::{PromptId, ResolvedPrompts, Slot, SlotEntry};
use maki_agent::tools::hook::Verdict;
use maki_agent::tools::schema::{ParamSchema, validate};
use maki_agent::tools::{
    HeaderResult, MovedCall, PermissionScopes, RegistryError, Tool, ToolLive, ToolRegistry,
    ToolSource,
};
use maki_agent::{
    AgentEvent, AgentSeed, BufWatch, BufferSnapshot, CallScope, Cutter, EventSender,
    SessionEndReason, SessionMailbox, SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle, TaskHome,
    UiWaker, receipt_tag,
};
use mlua::chunk::{Chunk, ChunkMode, Compiler};
use mlua::{Function, Lua, MaybeSend, MultiValue, RegistryKey, Table, Value as LuaValue, ffi};
use serde_json::Value;
use strum::{EnumString, IntoStaticStr};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{JoinHandle as LocalJoinHandle, LocalSet, spawn_local, yield_now};
use tokio::time::{sleep, sleep_until, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use maki_config::RawConfig;
use maki_highlight::pool::{self, Lane};
use maki_providers::Message;
use maki_providers::plugin::DeclAuthority;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::now_epoch;

use crate::agent_autocmd::HostEvent;
use crate::api::action::{ActionStore, clear_plugin_actions};
use crate::api::agent::adopt_session;
use crate::api::autocmd::AutocmdStore;
use crate::api::card::owed_paints;
use crate::api::fs::publish_walks;
use crate::api::keymap::KeymapReader;
use crate::api::keymap::{
    InputSnapshot, KeybindTicket, KeymapStore, KeymapWriter, release_cursor, release_mode,
};
use crate::api::options::{PluginOptionSpecs, PluginOpts, collect_plugin_options};
use crate::api::plan::{
    PlanRowHandlers, RowHandler, RowOwners, clear_plugin_rows, clear_session_rows,
    install_row_handlers, row_handler_opts, rows_from_table, rows_to_table,
};
use crate::api::session::{SessionSnapshotFn, SessionSnapshots};
use crate::api::slot::{
    ChainPolicy, LayerCost, LayeredTools, Observer, PERMISSION_PROMPT_SLOT, PLAN_FORM_ACTIONS_SLOT,
    PLAN_FORM_SLOT, SlotLayer, SlotStore, layer_plugins, run_host_chain, run_host_chain_with,
};
use crate::api::tool::{
    DeclaredReach, LuaTool, PendingRules, PendingTool, PendingTools, ToolCallReply,
    normalize_header, resolve_rules,
};
use crate::api::ui::buf::{BufHandle, BufferStore};
use crate::api::ui::marks::{InputRuleStore, InputRulesReader};
use crate::api::ui::{
    ClientScreens, HintStore, WinStore, clear_session_hints, close_session_windows,
    publish_hint_snapshot,
};
use crate::api::util::command::{
    CommandCaller, CommandHandlerMap, HintWriter, publish_command_snapshot,
};
use crate::api::util::command::{
    InputRequest, LuaCommandReader, LuaCommandWriter, PlanActionOutcome, PlanFormRow, PlanMenu,
    UiAction, as_plugin_load, ui_roundtrip, ui_send,
};
use crate::api::util::convert::{TableExt, json_to_lua, lua_to_json_within};
use crate::api::util::ctx::{DeadlineExpire, LuaCtx, RestoreCtx};
use crate::api::util::pair::{Pair, err_pair};
use crate::api::util::setup::ConfigStore;
use crate::api::{Owner, create_maki_global};
use crate::background::{BackgroundInfo, BackgroundTask, BackgroundTasks, Fire, Kind, MovedEnd};
use crate::compact::{CompactRun, CompactState, run_compact};
use crate::docs_render;
use crate::error::PluginError;
use crate::hook::AGENT_SLOT_COST;
use crate::jobs::{JobEvent, JobOwner, JobReaper, JobStore, deliver_job_event};
use crate::key_lint::KeyLint;
use crate::language::{self, PackProvider, Provider};
use crate::loader::{BundledPlugin, EventHandle, bundled_plugin, lib_plugin};
use crate::pack::Interaction;
use crate::plugin_permissions::{
    Ceiling, Permission, PluginPermissions, PluginReach, denied_error, grant_hint,
    load_plugin_permissions,
};
use crate::string_require::{DISK_MODULE_DIR, ModuleLayout};

const LUA_FRAME: &str = "Lua";
/// The chunk mlua wraps every async host function in.
const MLUA_ASYNC_POLL_CHUNK: &str = "=__mlua_async_poll";
const INTERRUPT_SHUTDOWN_MSG: &str = "plugin interrupted: host shutting down";
const INTERRUPT_CANCELLED_MSG: &str = "plugin interrupted: task cancelled";
const INTERRUPT_DEADLINE_MSG: &str = "plugin interrupted: deadline exceeded";
/// How long a handler whose jobs are all gone still has to call `ctx:finish()`.
const FINISH_GRACE: Duration = Duration::from_millis(50);
const NIL_WITHOUT_FINISH_MSG: &str =
    "handler returned nil without calling ctx:finish() or starting jobs";
pub(crate) const CANCELLED_MSG: &str = "cancelled";
pub(crate) const OUTSIDE_TASK_ERR: &str =
    "not available at a plugin's top level: call it from a callback";
const HANDLER_TIMEOUT_MSG: &str = "timeout";
/// The cancel hook reason of a background task the model's `task_stop` ended.
const STOPPED_MSG: &str = "stopped";
pub const MAX_INFLIGHT_TOOLS: usize = 64;
const GATE_SLOTS_OPEN: &str = "the inflight gate never closes";
/// Finished tools kept clickable without a restore round-trip. Purely a
/// cache: a click that misses it falls back to the restore item carried
/// by the request, so eviction only costs latency, never correctness.
pub const WARM_TOOL_CAP: usize = 32;
const GC_STEP_INTERVAL: usize = 4;
/// Only sets how fast the one-shot interrupt is re-armed after it fires, so
/// the kill still lands within a poll of [`KILL_GRACE`]. The thread ticks even
/// when no Lua runs, so prefer the slowest interval the grace can hide.
pub(crate) const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a doomed task may run without yielding before the watchdog
/// shoots it. Cleanup after a cancel or a timeout (batch marking its
/// children cancelled, rerendering its buf) is plain Lua running with the
/// interrupt already armed, so killing at the first safepoint strands the
/// UI mid-flight. Every yield hands back a fresh budget, so cleanup may
/// take as long as it needs, while a loop that never yields dies within
/// one grace.
pub const KILL_GRACE: Duration = Duration::from_millis(500);
/// A slice is one poll of a task, the stretch where it holds the one Lua
/// thread and every plugin, keymap and the UI wait behind it. A slice this
/// long gets a log line naming the plugin, so its author knows to yield. The
/// UI waits just as long for a key handler before it lets the next keys go.
pub const SLICE_WARN: Duration = Duration::from_secs(1);
/// A slice this long is raised even with no deadline in sight. A deadline
/// caps how long a task runs in total, this caps how long it starves the rest.
pub(crate) const SLICE_KILL: Duration = Duration::from_secs(5);
const UNKNOWN_PLUGIN: &str = "<unknown>";
const UNKNOWN_LOCATION: &str = "?";
/// Wall clock a cancelled handler gets before the host stops waiting for
/// it. The watchdog alone never ends a task that parks in an await: it
/// runs no Lua to interrupt and renews its grace at every yield. Long
/// enough for cleanup that waits on children, short enough that the next
/// prompt is not stuck behind abandoned work.
pub(crate) const CANCEL_ABANDON_AFTER: Duration = Duration::from_secs(5);
const OPT_LEVEL_JIT: u8 = 2;
const OPT_LEVEL_DEBUGGABLE: u8 = 1;
const DEBUG_INFO_FULL: u8 = 2;
const ASYNC_RUN_DEFAULT_DEADLINE: Duration = Duration::from_secs(60);
/// How long a keystroke's handler holds a drain-barrier slot. Long enough for
/// a handler that makes a round-trip or two, short enough that a picker left
/// open does not hold up a `/reload`.
const KEYBIND_GATE_HOLD: Duration = Duration::from_secs(10);
pub(crate) const FALLBACK_SPENT_ERR: &str = "fallback already ran, or the key handler has returned";
const EV_INPUT: &str = "input";
/// Async tasks spawned during restore may spawn further tasks; cap the rounds.
const RESTORE_SPAWN_ROUNDS: usize = 8;
static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);
/// Cap on one restore item, not counting its waits on the highlight thread.
/// The watchdog interrupt only lands while Lua runs, so a restore parked on a
/// never-resolving await would otherwise hold its gate slot forever and
/// deadlock `gate.drain()` in the dispatcher. Generous on purpose: legit
/// restores of heavy items take double-digit seconds on a loaded debug build,
/// and a wrongly killed restore loses the tool's rendered output.
const RESTORE_ITEM_TIMEOUT: Duration = Duration::from_secs(60);
const TURN_END_EVENT: &str = "TurnEnd";
const ASK_FIELD: &str = "ask";
/// Cap on the last delivery pass a scope makes before it reaps its jobs. A job
/// printing faster than we deliver always has another event queued, so an
/// unbounded pass would never reach the reap.
const FINAL_DRAIN_BUDGET: usize = 256;
/// Wall clock the `ui.plan_form*` chains get, together, before the host stops
/// waiting and opens the built-in form, generous because a layer may shell out
/// or fetch before it decides. It rules out a parked layer stranding the user
/// with a finished plan and no surface for it.
///
/// One budget covers both chains a draft fires, so this is also the whole
/// wait the user can see and the number the UI's own fallback is derived
/// from. Two budgets would add up to a host worst case no reader of either
/// constant could predict.
pub const PLAN_FORM_SLOT_DEADLINE: Duration = Duration::from_secs(5);
/// What layering either `ui.plan_form*` chain costs. A layer decides what the
/// menu says and what pressing Enter on a row does, up to a build-mode turn
/// with every tool behind it, and it can keep a built-in row's wording while
/// swapping the outcome under it. No narrower price would be honest.
const PLAN_FORM_COST: LayerCost<'static> = LayerCost::TOTAL;
/// Wall clock a picked plan row's handler gets. The row's built-in action
/// waits behind it, so a handler that parks for good would cost the user the
/// outcome the row promised as well as the one the plugin wanted.
///
/// The whole budget a pick can take here, so the UI derives its own fallback
/// from it rather than from a number of its own.
pub const PLAN_ROW_HANDLER_DEADLINE: Duration = Duration::from_secs(30);
const PLAN_HANDLERS_MISSING_ERR: &str = "plan row handlers not initialized";
const PLAN_HANDLER_GONE_ERR: &str = "plan row handler was reaped";
const NO_PLUGIN_HOST: &str = "no plugin host is running this code";
const SPAWN_QUEUE_NOT_INIT: &str = "spawn queue not initialized";
const QUEUE_RX_TAKEN: &str = "a queue's receiver is taken once, by the dispatcher";
/// Without a cap, a runaway plugin OOM-kills the whole process.
/// With one, it hits a catchable Lua error instead.
pub(crate) const LUA_MEMORY_LIMIT: usize = 512 * 1024 * 1024;
/// Moved calls a chat may have running at once, whatever moved them.
pub(crate) const MAX_BACKGROUND_TASKS: usize = 16;
/// How long a Ctrl+B or a background deadline waits for a call's
/// `ctx:on_background` hook to answer before the call stays put.
const BACKGROUND_HOOK_TIMEOUT: Duration = Duration::from_secs(5);
/// Wall clock each callback of `register_prompt_hint` gets. The run of the user waits for
/// it, and Esc does not end that wait. Generous, since the model goes without the words of
/// one that is only slow.
const PROMPT_HINT_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
const ALREADY_MOVED_MSG: &str = "already moved";
const NO_LIVE_CHAT_MSG: &str = "no live chat";
const BACKGROUND_OFF_MSG: &str = "background tasks are turned off here (--background-timeout 0)";
const NO_RUN_MSG: &str = "no agent run to report to";
/// A subagent waits for its moved calls before it answers, so a call that
/// moved itself (a dev server, say) would hang it. The user's Ctrl+B is the
/// only way one moves.
pub(crate) const SUBAGENT_SELF_MOVE_MSG: &str =
    "background: a subagent's tool call only moves when the user moves it";
const MOVED_BY_USER: &str = "Moved to the background by the user";
const MOVED_AS_ASKED: &str = "Started in the background as asked";
const NOT_LIVE_CALL_MSG: &str = "background: not a running model call";
const MOVED_AT_TIMEOUT_PREFIX: &str = "Hit its";
const MOVED_AT_TIMEOUT_SUFFIX: &str = "s timeout and was moved to the background";
const CAP_REACHED_MSG: &str = "background tasks already running";
const HOOK_SILENT_MSG: &str = "on_background hook did not answer within";
const MOVE_FAILED_MSG: &str = "could not move";
const MOVE_DECLINED_MSG: &str = "declined to move";
const RECEIPT_TAIL: &str = "Its result arrives as a message in a later turn, so ending your \
     turn does not lose it. Do not poll or sleep for it: continue other work or end your turn. \
     Stop it with task_stop if no longer needed.";
/// Only the session's own agent has `task_stop`: a subagent's calls move only
/// when the user moves them, which is too rare to pay for the tool in every
/// subagent request.
const SUBAGENT_RECEIPT_TAIL: &str = "Its result arrives as a message that wakes you. Do not \
     poll or sleep for it: continue other work or end your turn.";

pub type LoadResult = Result<(), PluginError>;
pub(crate) enum HintContent {
    Static(String),
    Callback(RegistryKey),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptTarget {
    Slot(Slot),
    Section(Slot),
    Template,
}

pub(crate) struct PromptHintRegistration {
    pub(crate) prompts: Vec<PromptId>,
    pub(crate) explicit: bool,
    pub(crate) target: PromptTarget,
    pub(crate) content: HintContent,
}

pub(crate) type PromptHintCallbacks = BTreeMap<Arc<str>, Vec<PromptHintRegistration>>;

/// One source file of a plugin.
///
/// A bundled plugin has exactly one. An external package has one per
/// `plugin/*.lua`, and they share a single owner and a single environment, so
/// what one registers the next can see.
#[derive(Debug)]
pub struct LoadChunk {
    /// Names the chunk in Lua errors, so a failure points at the file the user
    /// wrote rather than at the package.
    pub name: String,
    pub source: String,
    origin: ChunkOrigin,
}

/// Where a chunk's source came from, which decides whether it goes through
/// [`load_user_source`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkOrigin {
    /// Shipped in the binary and checked by its tests.
    Bundled,
    /// Anything a user can change: a config file, a package, a plugin file.
    User,
}

impl LoadChunk {
    /// Source a user can change. The default, so a new load path cannot skip
    /// the checks user source gets by forgetting to ask for them.
    pub fn new(name: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            source: source.into(),
            origin: ChunkOrigin::User,
        }
    }

    /// Source that ships in the binary.
    pub(crate) fn bundled(name: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            origin: ChunkOrigin::Bundled,
            ..Self::new(name, source)
        }
    }
}

/// Where user Lua enters the VM, for chunk loads and `require` alike, so the
/// key lint sees every user file that runs. A new load path of user source
/// should call this instead of `lua.load`.
fn load_user_source<'a>(lua: &'a Lua, name: &str, source: &'a str) -> Chunk<'a> {
    if let Some(key_lint) = lua.app_data_ref::<KeyLint>() {
        key_lint.check(name, source);
    }
    lua.load(source).set_name(name)
}

/// Everything a load needs besides the code itself.
///
/// One value rather than a row of positional arguments: it travels unchanged
/// from the caller through the request channel into the runtime, and the
/// fields only a package cares about would otherwise be spelled out, at their
/// boring default, by every other caller.
pub struct LoadContext {
    pub plugin_dir: Option<PathBuf>,
    pub permissions: PluginPermissions,
    /// The slugs this load may register: the manifest's `providers` list
    /// intersected with the user's approval. Everything but a package loads
    /// with none, so every third-party slug stays refused.
    pub granted_providers: Arc<[String]>,
    pub opts: PluginOpts,
    /// Shared lock on the revision directory being loaded, held until the
    /// owner is dropped so a prune cannot delete code that is still running.
    /// `None` for anything that is not a managed package checkout.
    pub revision_guard: Option<Arc<maki_pack::lock::Lock>>,
    /// Whether this owner is a package, which is what `pack.get` reports as
    /// active.
    pub package: bool,
    /// Whether the code being loaded ships inside the binary, which is what
    /// lets it declare a provider under a built-in slug. Everything else is
    /// third party however the user installed it, so every path but
    /// [`PluginHost::load_builtins`] leaves this at the answer that grants
    /// nothing.
    pub authority: DeclAuthority,
    /// Bundled plugins whose modules this load may `require` besides its
    /// own and `lib`. Only specs set it, to share a plugin's test helpers.
    pub(crate) also_requires: Vec<&'static BundledPlugin>,
}

impl LoadContext {
    /// A load with no package behind it: a builtin, a config file, or a
    /// single plugin file.
    pub fn plain(plugin_dir: Option<PathBuf>, permissions: PluginPermissions) -> Self {
        Self {
            plugin_dir,
            permissions,
            granted_providers: Arc::from(Vec::new()),
            opts: PluginOpts::default(),
            revision_guard: None,
            package: false,
            authority: DeclAuthority::ThirdParty,
            also_requires: Vec::new(),
        }
    }

    /// A config file load (`init.lua`). The user's own code runs with every
    /// permission the config dir's `plugin.toml` grants, so it may register
    /// any slug maki does not ship without a separate grant.
    pub fn config(plugin_dir: Option<PathBuf>, permissions: PluginPermissions) -> Self {
        Self {
            authority: DeclAuthority::Config,
            ..Self::plain(plugin_dir, permissions)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfigScope {
    Global,
    Project,
    Named(String),
}

impl ConfigScope {
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Global => "global/init.lua",
            Self::Project => "project/init.lua",
            Self::Named(name) => name,
        }
    }
}

#[derive(Clone, Copy)]
struct ConfigLoad<'a> {
    store: &'a ConfigStore,
    scope: &'a ConfigScope,
}

enum PluginLoad<'a> {
    Chunks(&'a [LoadChunk]),
    Function { function: Function, argument: Table },
}

/// One firing of a host-owned slot, as the call being filtered described it.
pub(crate) struct HookRun {
    /// Innermost first, run as one chain. See [`run_host_chain`].
    pub slots: Vec<String>,
    pub cost: LayerCost<'static>,
    /// The filtered call's own cancellation and window. The chain runs on the
    /// Lua thread, so without them nothing here knows when the caller stopped
    /// waiting, and a layer that parks outlives the call it filters.
    pub cancel: CancelToken,
    pub deadline: Instant,
    pub value: Value,
    pub call: Value,
    /// Only a tool input can be put in front of the user, so anywhere else an
    /// `ask` is dropped and a rewrite next to it still lands.
    pub may_ask: bool,
}

/// One call that would have prompted, for the `permission.prompt` chain.
pub(crate) struct PromptRun {
    pub cost: LayerCost<'static>,
    pub cancel: CancelToken,
    pub deadline: Instant,
    pub req: Value,
    pub ctx: Box<LuaCtx>,
}

/// Answer to a [`MoveRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveOutcome {
    Moved,
    /// The call never registered `ctx:on_background`, or it already ended.
    NoHook,
    /// Why the call stays in the foreground, worded for a flash: already
    /// moved, the cap, or the reason a hook gave for declining.
    NotMovable(String),
}

/// Load/clear drain in-flight tools first so we never mutate a
/// plugin environment while a tool call is still running.
pub enum Request {
    /// Plugins are loaded, so native codegen may start using idle time. Sent
    /// last so it never interleaves with the loads themselves.
    WarmJit,
    /// Registers what `maki.session.read` answers for {session} until it
    /// ends. Headless hosts send one per session, so reads work without a UI
    /// to ask.
    InstallSessionSnapshot {
        session: MakiId,
        provider: SessionSnapshotFn,
        focused: bool,
    },
    /// Takes the package operations Lua recorded, leaving the queue empty.
    TakePackOps {
        reply: SyncSender<Vec<crate::api::pack::PackOp>>,
    },
    /// Closes the queue and hands over whatever is still in it.
    ///
    /// Both halves in one message on purpose: a Lua task can record an
    /// activation between a read and a separate close, and closing without
    /// taking would strand it in a queue nobody reads again.
    SealPackOps {
        reply: SyncSender<Vec<crate::api::pack::PackOp>>,
    },
    LoadSource {
        name: Arc<str>,
        chunks: Vec<LoadChunk>,
        context: LoadContext,
        reply: SyncSender<LoadResult>,
    },
    /// One call into a hook a plugin registered with `maki.provider`.
    ///
    /// Carries the hook handles themselves rather than a plugin name: the call
    /// runs against the functions it started with, so an unload mid-flight
    /// cannot swap the code out from under it. Rides the priority lane and is
    /// spawned like a tool call, but takes no [`InflightGate`] slot: a provider
    /// hook is not a tool, and the model is waiting on it.
    ///
    /// Ends like a tool call does, though: at `deadline`, or once `cancel`
    /// fires because the caller stopped waiting. A hook nobody waits for must
    /// not keep spending a refresh token behind the caller's back.
    CallProviderHook {
        hook: Arc<crate::api::provider::LuaHookKeys>,
        slot: crate::api::provider::HookSlot,
        payload: Value,
        cancel: CancelToken,
        deadline: Option<Instant>,
        answer: crate::api::provider::HookAnswer,
    },
    CallTool {
        plugin: Arc<str>,
        tool: Arc<str>,
        input: Value,
        ctx: Box<LuaCtx>,
        deadline: Option<Instant>,
        reply: oneshot::Sender<ToolCallReply>,
        live: Option<LiveCtx>,
        /// Runs on the caller's slot instead of taking one of its own.
        /// See [`under_inflight_slot`].
        nested: bool,
    },
    /// Fires when the user picks a plugin row on the plan form. The row is
    /// named by its position in the menu the chain built for that session,
    /// plus the generation that menu was published with, so a pick only ever
    /// reaches the handlers of the menu the user was looking at.
    RunPlanAction {
        session: String,
        generation: u64,
        row: usize,
        /// Absolute plan path.
        path: String,
        /// Value of the form's "parallel" checkbox when the user picked the row.
        parallel: bool,
        /// Whether the row's built-in action still runs, and if not, whether
        /// that was the handler's decision or the host failing to take the
        /// pick at all.
        reply: oneshot::Sender<PlanActionOutcome>,
    },
    /// Fires the two `ui.plan_form*` chains for a session whose plan just
    /// landed: whether the built-in form opens, and with which rows.
    OpenPlanForm {
        path: String,
        session: String,
        /// The UI's request number, which the menu answers with as its
        /// generation.
        request: u64,
        /// The rows the host proposes, i.e. the bottom of the actions chain.
        rows: Vec<PlanFormRow>,
        /// The menu to draw, or `None` when a layer took the form over.
        reply: oneshot::Sender<Option<PlanMenu>>,
    },
    ComputeHeader {
        plugin: Arc<str>,
        tool: Arc<str>,
        input: Value,
        reply: oneshot::Sender<HeaderResult>,
    },
    ComputePermissionScopes {
        plugin: Arc<str>,
        tool: Arc<str>,
        input: Value,
        reply: oneshot::Sender<Option<PermissionScopes>>,
    },
    /// A host-owned slot chain (`tool.<name>.input`, `tool.<name>.output`,
    /// `agent.*`). Only sent when the slot has layers, so the idle case never
    /// reaches the request loop at all.
    RunHook {
        run: HookRun,
        reply: oneshot::Sender<Verdict>,
    },
    /// The `permission.prompt` chain, sent only when it has layers.
    RunPrompt {
        run: PromptRun,
        reply: oneshot::Sender<Option<LayerAnswer>>,
    },
    /// The `agent.compact` chain, sent only when it has layers. Holds no
    /// drain slot, so a reload never waits out a summary.
    RunCompact {
        run: CompactRun,
        reply: oneshot::Sender<Option<CompactAnswer>>,
    },
    ClearPlugin {
        plugin: Arc<str>,
        reply: SyncSender<()>,
    },
    RunInitLua {
        source: String,
        scope: ConfigScope,
        plugin_dir: Option<PathBuf>,
        reply: SyncSender<Result<Option<RawConfig>, PluginError>>,
    },
    RunCommand {
        plugin: Arc<str>,
        command: Arc<str>,
        args: String,
        /// How many `maki.api.run_command` hops led here. It seeds the
        /// handler's [`Lineage::command_depth`], so an alias cycle runs out.
        depth: u8,
        /// Set on a session host, which is told when the handler is over.
        caller: Option<CommandCaller>,
    },
    /// See [`EventHandle::set_client_screen`].
    ClientScreen {
        client: Arc<str>,
        size: Option<(u16, u16)>,
    },
    /// Session whose prompt is being built, if any; see `run_hint_callback`.
    CollectPromptSlots {
        session: Option<String>,
        reply: oneshot::Sender<ResolvedPrompts>,
    },
    CollectPluginOptions {
        reply: SyncSender<PluginOptionSpecs>,
    },
    /// Packages `init.lua` declared. Read after the init files have run, since
    /// that is when the declared set is complete.
    CollectPackages {
        reply: SyncSender<Vec<crate::api::pack::Declared>>,
    },
    CollectPackageContext {
        reply: oneshot::Sender<(Vec<crate::api::pack::Declared>, BTreeSet<String>)>,
    },
    RunPackLoader {
        declared: crate::api::pack::Declared,
        context: LoadContext,
        reply: SyncSender<LoadResult>,
    },
    Shutdown,
    RestoreToolAsync {
        item: RestoreItem,
        event_tx: maki_agent::EventSender,
    },
    RestoreComplete {
        flag: Arc<AtomicBool>,
    },
    FireAutocmd {
        event: String,
        data: Value,
        /// A `TurnComplete` reply, which only the Lua thread can shape.
        message: Option<Message>,
        /// The session the event is about, which its handlers run on behalf of.
        session: Option<MakiId>,
    },
    EndSession(EndSession),
    /// Answered once every hook fired before it has been dispatched.
    FlushHostHooks(oneshot::Sender<()>),
    ClickTool {
        chat: MakiId,
        tool_use_id: String,
        /// 1-based line in the tool's live buffer; 0 means the click landed
        /// outside the buffer (e.g. on the header line).
        row: usize,
        answer: Option<Box<ClickAnswer>>,
    },
    RunKeybindCallback {
        ticket: KeybindTicket,
    },
    Describe {
        plugin: Arc<str>,
        tool: Arc<str>,
        dctx: Value,
        reply: oneshot::Sender<Option<String>>,
    },
    /// Runs the tool's `start` fn so it can publish a live buf before the
    /// permission prompt paints. Best-effort: Lua errors are logged, never
    /// propagated.
    StartTool {
        plugin: Arc<str>,
        tool: Arc<str>,
        input: Value,
        live: LiveCtx,
        ctx: Box<LuaCtx>,
        reply: oneshot::Sender<()>,
        /// See [`Request::CallTool::nested`].
        nested: bool,
    },
}

/// Host-fired hooks, taken off the request loop. Their handlers can suspend
/// (job and `maki.fs` awaits), and awaiting one inline would stop the loop
/// from serving anything else, including the priority lane. One consumer
/// keeps them in the order the host fired them.
enum HostHook {
    Autocmd(Box<HostAutocmd>),
    EndSession {
        end: EndSession,
        /// The snapshot install the end was requested under, removed once
        /// the `SessionEnd` handlers ran.
        snapshot: Option<u64>,
    },
    Flush(oneshot::Sender<()>),
}

struct HostAutocmd {
    event: String,
    data: Value,
    message: Option<Message>,
    session: Option<MakiId>,
}

/// Reap session-owned jobs and fire `SessionEnd`.
pub struct EndSession {
    pub session: MakiId,
    pub reason: SessionEndReason,
    /// Set on the paths that wait for the dispatch: the instant the caller
    /// stops waiting, and where to answer it. Absent on the queued paths.
    pub wait: Option<(Instant, oneshot::Sender<()>)>,
}

pub struct RestoreItem {
    pub tool: Arc<str>,
    pub tool_use_id: String,
    pub output: String,
    pub input: Value,
    pub is_error: bool,
    pub tool_output_lines: maki_config::ToolOutputLines,
    /// Lets the UI discard snapshots from a stale theme.
    pub theme_gen: Option<u64>,
    /// Buf rows the user clicked since the tool completed, replayed in
    /// order after restore so the tool's own toggle logic reproduces the
    /// expansion state (each row was measured against the layout the
    /// previous replays produce).
    pub clicks: Vec<usize>,
    /// Structured state the tool persisted alongside its output.
    pub state: Option<Value>,
    /// The session whose transcript holds the call. Restore has no
    /// `ToolContext`, so this is how a tool keying per-session state files a
    /// restored call where the live one went.
    pub session_id: Option<SessionRef>,
    /// See [`maki_agent::tools::ToolContext::task_id`].
    pub task_id: Option<Arc<str>>,
    pub reason: RestoreReason,
}

/// Why a call is being restored. A tool whose restore has side effects acts
/// on `Load` only: a rerender replays a single call whose state the tool
/// already holds, possibly an old one. Lua sees the lowercase variant names
/// through `ctx:restore_reason()`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, EnumString, IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub enum RestoreReason {
    /// A session's transcript is being rebuilt, every call in order.
    Load,
    /// A click or theme change re-renders one call for its buf.
    #[default]
    Rerender,
}

/// How the UI hears what a click did to a finished tool.
pub(crate) struct ClickAnswer {
    pub event_tx: EventSender,
    /// Cold path: when no live or warm handle exists, restore from this item
    /// (its `clicks` already include the row) instead of dropping the click.
    pub fallback: Option<RestoreItem>,
}

pub(crate) struct RestoreReply {
    pub body: Option<BufferSnapshot>,
    pub header: Option<BufferSnapshot>,
}

/// The UI restores tool bodies from these events; a send can only fail when
/// the receiver is gone, but that still loses the snapshot, so it gets a log.
pub(crate) fn send_render_event(
    event_tx: &maki_agent::EventSender,
    tool_id: &str,
    what: &str,
    event: maki_agent::AgentEvent,
) {
    if event_tx.send(event).is_err() {
        tracing::warn!(tool_id, what, "tool render event dropped: channel closed");
    }
}

impl RestoreReply {
    pub(crate) fn emit(
        self,
        tool_use_id: &str,
        theme_gen: Option<u64>,
        event_tx: &maki_agent::EventSender,
    ) {
        if let Some(snapshot) = self.body {
            send_render_event(
                event_tx,
                tool_use_id,
                "body_snapshot",
                maki_agent::AgentEvent::ToolSnapshot {
                    id: tool_use_id.to_owned(),
                    snapshot,
                    theme_gen,
                },
            );
        }
        if let Some(snapshot) = self.header {
            send_render_event(
                event_tx,
                tool_use_id,
                "header_snapshot",
                maki_agent::AgentEvent::ToolHeaderSnapshot {
                    id: tool_use_id.to_owned(),
                    snapshot,
                    theme_gen,
                },
            );
        }
    }
}

#[derive(Clone)]
pub struct LiveCtx {
    pub event_tx: maki_agent::EventSender,
    pub tool_use_id: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KillReason {
    Cancelled,
    Deadline,
}

/// Why the watchdog raises. Kept apart from [`KillReason`] because a stuck
/// task is not doomed: once the raise unwinds, nobody has stopped waiting
/// for its reply, so it gets no cancel hooks and its error is the reply.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kill {
    Doomed(KillReason),
    Stuck,
}

fn stuck_message(plugin: &str) -> String {
    format!(
        "plugin {plugin} blocked the Lua thread for {}s without yielding",
        SLICE_KILL.as_secs()
    )
}

/// Lua is single-threaded so this Mutex never contends, but
/// `Lua::app_data` requires `Send + Sync` with the `send` feature.
pub(crate) struct TaskCell {
    pub(crate) id: u64,
    pub(crate) cancel: CancelToken,
    /// End of the current [`KILL_GRACE`], armed by the first watchdog poke
    /// that sees a doomed or stuck task and cleared at every yield.
    kill_at: Option<Instant>,
    /// `None` while the task is parked in an await.
    slice_started: Option<Instant>,
    /// The watchdog pokes every 50ms, and a slow slice should log once.
    slice_warned: bool,
    pub(crate) deadline: Option<Instant>,
    pub(crate) deadline_secs: Option<u64>,
    pub(crate) deadline_expire: DeadlineExpire,
    /// The model call this task serves, shared with the calls it nests. Once
    /// the call moved to the background no deadline ends any of them.
    pub(crate) call: Option<Arc<CallScope>>,
    /// `ctx:on_background`, at most one per call. Shared, so
    /// [`LiveTask::try_move`] can resolve it outside the cell lock.
    pub(crate) background_hook: Option<Arc<RegistryKey>>,
    /// Bumped by `ctx:set_deadline`, so [`until_abandoned`] re-arms on the
    /// new deadline instead of staying parked on the one it started with.
    pub(crate) deadline_changed: watch::Sender<()>,
    pub(crate) bufs: BufferStore,
    pub(crate) live: Option<LiveCtx>,
    /// The buf that owns click routing for this task: the last one passed
    /// to `ctx:live_buf` or returned as a reply/restore `body`. Fallback is
    /// the first buf the task created (`bufs.live_buf()`).
    pub(crate) root_buf: Option<Arc<SharedBuf>>,
    /// Forwards live bufs and annotations to the `maki.agent.call_tool` that
    /// dispatched this task.
    pub(crate) live_sink: Option<UnboundedSender<ToolLive>>,
    /// When `Some`, `maki.async.run` tasks queue here instead of the global
    /// `SpawnQueue` so restore can run them inline before snapshotting.
    pub(crate) inline_spawn: Option<Vec<PendingAsyncTask>>,
    /// Cleared for delivery scopes: a job may not bind to a scope that dies
    /// with one event-delivery batch.
    owns_jobs: bool,
    /// `maki.async.on_cancel` callbacks, fired once by [`ScopedFuture::poll`]
    /// and dropped, so a handler parked in an await still gets to paint the
    /// cancelled state before the host stops waiting for it.
    cancel_hooks: Vec<RegistryKey>,
    /// Set by [`TaskScope::new`]; `enqueue_async_task` upgrades it so queued
    /// tasks share ownership of `bufs`. See [`BufsClaim`].
    bufs_claim: Weak<BufsClaim>,
    pub(crate) lineage: Lineage,
    /// True while running a command the user typed or a key they pressed, so
    /// `maki.task.stop` knows a person asked for it. `maki.async` tasks start
    /// without it, since they can run long after the keypress. So do commands
    /// run through `maki.api.run_command`, which any plugin code can call.
    user_action: bool,
    /// Set when [`drain_barrier`] does not wait for this task, and passed down
    /// to the runs it queues. [`TaskLifetime::Detached`] says why.
    detached: bool,
    /// Session restores run in the background lane, so the screen they are
    /// rebuilding never waits behind them.
    lane: Lane,
    /// Highlight waits in flight, see [`HighlightWait`].
    highlight_waits: usize,
}

/// What a task passes down to the `maki.async.run` tasks it queues. It travels
/// as one value, so a new field here reaches every queued task without
/// touching each path that queues one.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Lineage {
    /// Slash-command hops that led to this task, so `maki.api.run_command`
    /// can refuse a chain that never ends. A keybind or tool starts at 0.
    pub(crate) command_depth: u8,
    /// The session whose tool call or host event this task serves. Its
    /// windows go to that session's tab, which is not always the one on
    /// screen, and an id-less `maki.session.read` answers for it.
    pub(crate) session: Option<MakiId>,
    /// The client of a session host whose command this task serves. Its
    /// windows and flashes go to that client alone.
    pub(crate) client: Option<Arc<str>>,
}

impl Lineage {
    /// Of a command or a key, {command_depth} hops from what the user did.
    fn of_command(command_depth: u8, caller: Option<&CommandCaller>) -> Self {
        Self {
            command_depth,
            session: caller.map(|caller| caller.session),
            client: caller.map(|caller| Arc::clone(&caller.client)),
        }
    }

    pub(crate) fn current(lua: &Lua) -> Self {
        lua.app_data_ref::<TaskHandle>()
            .map(|handle| lock_cell(&handle).lineage.clone())
            .unwrap_or_default()
    }
}

impl TaskCell {
    /// Resolves at the next deadline change. Owned, so it can be armed under
    /// the cell's lock and awaited once the lock is gone.
    pub(crate) fn deadline_change(&self) -> impl Future<Output = ()> + use<> {
        let mut changed = self.deadline_changed.subscribe();
        async move {
            let _ = changed.changed().await;
        }
    }

    pub(crate) fn new(
        cancel: CancelToken,
        deadline: Option<Instant>,
        live: Option<LiveCtx>,
    ) -> Self {
        Self {
            id: NEXT_TASK_ID.fetch_add(1, Ordering::Relaxed),
            cancel,
            kill_at: None,
            slice_started: None,
            slice_warned: false,
            deadline,
            deadline_secs: None,
            deadline_expire: DeadlineExpire::Timeout,
            call: None,
            background_hook: None,
            deadline_changed: watch::Sender::new(()),
            bufs: BufferStore::default(),
            live,
            root_buf: None,
            live_sink: None,
            inline_spawn: None,
            cancel_hooks: Vec::new(),
            bufs_claim: Weak::new(),
            owns_jobs: true,
            lineage: Lineage::default(),
            user_action: false,
            detached: false,
            lane: Lane::Foreground,
            highlight_waits: 0,
        }
    }

    fn into_handle(self) -> TaskHandle {
        Arc::new(Mutex::new(self))
    }

    fn moved(&self) -> bool {
        self.call.as_ref().is_some_and(|call| call.home().is_some())
    }

    /// The deadline that can still end the task. A moved call's subtree has
    /// none, and an `expire = "background"` one is held back until its move
    /// attempt either moves the call or hands it back as a plain deadline. A
    /// [`HighlightWait`] holds it back too.
    fn live_deadline(&self) -> Option<Instant> {
        let held = self.moved()
            || self.deadline_expire == DeadlineExpire::Background
            || self.highlight_waits > 0;
        self.deadline.filter(|_| !held)
    }

    /// Cancel outranks the deadline: once nobody waits for the reply,
    /// reporting a timeout would only mislead.
    fn doomed(&self, now: Instant) -> Option<KillReason> {
        if self.cancel.is_cancelled() {
            Some(KillReason::Cancelled)
        } else if self.live_deadline().is_some_and(|d| now > d) {
            Some(KillReason::Deadline)
        } else {
            None
        }
    }

    /// [`Self::doomed`] gated by [`KILL_GRACE`]: the task is only shot
    /// once it has burned a whole grace inside one execution slice. A slice
    /// past [`SLICE_KILL`] is shot too, doomed or not.
    fn kill_due(&mut self, now: Instant) -> Option<Kill> {
        let kill = match self.doomed(now) {
            Some(reason) => Kill::Doomed(reason),
            None if self.held_for(now).is_some_and(|held| held > SLICE_KILL) => Kill::Stuck,
            None => {
                self.renew_kill_grace();
                return None;
            }
        };
        match self.kill_at {
            Some(kill_at) if now <= kill_at => None,
            // No stamp yet, or the grace just ran out. Either way a slice
            // starts now: a raise is usually caught (a `pcall`, or a
            // `gather` child dying inside its parent's slice) and what
            // runs next is the cleanup the grace exists for. A stuck slice
            // already had its seconds, so only its catcher gets a grace.
            stamp => {
                self.kill_at = Some(now + KILL_GRACE);
                (stamp.is_some() || kill == Kill::Stuck).then_some(kill)
            }
        }
    }

    /// A poll is starting, so the task yielded and earns a fresh grace. A
    /// poll nested in another poll of this cell keeps the outer start, or
    /// nesting would hand the task a new budget. Pass the result to
    /// [`Self::end_slice`].
    fn begin_slice(&mut self, now: Instant) -> Option<Instant> {
        self.renew_kill_grace();
        let outer = self.slice_started;
        if outer.is_none() {
            self.slice_started = Some(now);
            self.slice_warned = false;
        }
        outer
    }

    fn end_slice(&mut self, outer: Option<Instant>) {
        self.slice_started = outer;
    }

    fn held_for(&self, now: Instant) -> Option<Duration> {
        self.slice_started
            .map(|started| now.saturating_duration_since(started))
    }

    /// How long the slice has held the thread, only the first time it is
    /// past [`SLICE_WARN`].
    fn slice_warning(&mut self, now: Instant) -> Option<Duration> {
        let held = self.held_for(now)?;
        (held > SLICE_WARN && !std::mem::replace(&mut self.slice_warned, true)).then_some(held)
    }

    /// The task yielded, so its grace starts over: a task parked in an await
    /// would otherwise burn the whole budget before it gets to clean up.
    fn renew_kill_grace(&mut self) {
        self.kill_at = None;
    }
}

pub(crate) type TaskHandle = Arc<Mutex<TaskCell>>;

/// Oldest first, and a list because one runtime serves every chat: two of them
/// can run a call of the same id at once.
type LiveTasks = Rc<RefCell<Vec<Rc<LiveTask>>>>;
type WarmTools = Rc<RefCell<VecDeque<WarmTool>>>;
/// The session, the task in it and the call a restore is for.
type RestoredRow = (Option<MakiId>, Option<Arc<str>>, String);
/// The rows a restore is at work on, each with the newest one asked for since.
type Restoring = Rc<RefCell<HashMap<RestoredRow, Option<(RestoreItem, EventSender)>>>>;

/// What put a call in the background, worded into its receipt.
pub(crate) enum MoveTrigger {
    User,
    Timeout(u64),
    /// The call moved itself with `ctx:background()`.
    Model,
}

impl MoveTrigger {
    /// Says how the call moved and that the result comes later. Without the
    /// tail, models poll or sleep for the result anyway.
    fn receipt_suffix(self, id: &str, subagent: bool) -> String {
        let how = match self {
            Self::User => Cow::Borrowed(MOVED_BY_USER),
            Self::Timeout(secs) => Cow::Owned(format!(
                "{MOVED_AT_TIMEOUT_PREFIX} {secs} {MOVED_AT_TIMEOUT_SUFFIX}"
            )),
            Self::Model => Cow::Borrowed(MOVED_AS_ASKED),
        };
        let tail = if subagent {
            SUBAGENT_RECEIPT_TAIL
        } else {
            RECEIPT_TAIL
        };
        format!("{how} {}. {tail}", receipt_tag(id))
    }
}

fn not_movable(reason: &str) -> MoveOutcome {
    MoveOutcome::NotMovable(reason.to_owned())
}

/// A model call's way back to whoever dispatched it. A move and the final
/// reply both take `reply`, and both run on the Lua thread, so whichever
/// comes first answers and the other finds it gone. A move leaves its tail's
/// sender behind, so the final reply of a moved call takes `reply` too.
struct CallAnswer {
    reply: RefCell<Option<oneshot::Sender<ToolCallReply>>>,
    /// The call's [`MAX_INFLIGHT_TOOLS`] slot. A move gives it back, so long
    /// background work never starves foreground calls.
    slot: Cell<Option<GateGuard>>,
    /// The row the call draws on, `None` for a call without one.
    row: Option<LiveCtx>,
}

impl CallAnswer {
    fn new(
        reply: oneshot::Sender<ToolCallReply>,
        slot: Option<GateGuard>,
        row: Option<LiveCtx>,
    ) -> Self {
        Self {
            reply: RefCell::new(Some(reply)),
            slot: Cell::new(slot),
            row,
        }
    }

    fn open(&self) -> bool {
        self.reply
            .borrow()
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    /// Draws what {reply} brought on the call's row. A `maki.async.run` task may
    /// repaint the body at any time and sends it from this thread too, so the
    /// body is read right as it is sent. Read or sent anywhere else, an old one
    /// could land last and stay. The buf goes after its copy: the UI reads it when
    /// it gets there, and a copy behind it would undo what it read.
    fn show(&self, reply: &mut ToolCallReply) {
        let Some(LiveCtx {
            event_tx,
            tool_use_id,
        }) = self.row.as_ref().filter(|_| self.open())
        else {
            return;
        };
        let live_buf = reply.live_buf.take();
        RestoreReply {
            body: live_buf.as_ref().map(|buf| buf.take()),
            header: reply.header.take(),
        }
        .emit(tool_use_id, None, event_tx);
        if let Some(body) = live_buf {
            let live = AgentEvent::LiveToolBuf {
                id: tool_use_id.clone(),
                body,
            };
            send_render_event(event_tx, tool_use_id, "live_buf", live);
        }
    }

    /// The final reply goes to the dispatcher, or once the call moved, to
    /// the tail dispatch runs it through before it reaches the chat. A tail
    /// that went away took the call's [`MovedEnd`] with it, which abandoned
    /// the call. {home} is where the call moved, if it did.
    fn finish(&self, lua: &Lua, home: Option<&TaskHome>, mut reply: ToolCallReply) {
        drop(self.slot.take());
        if home.is_none() {
            self.show(&mut reply);
        }
        if let Some(tx) = self.reply.take()
            && tx.send(reply).is_ok()
            && let Some(home) = home
        {
            BackgroundTasks::of(lua).final_ready(home.chat, &home.id);
        }
    }
}

/// A running model call the UI reaches by `tool_use_id`: clicks, and moving
/// it to the background. Lives until the call's final reply, moved or not.
struct LiveTask {
    id: String,
    handle: TaskHandle,
    plugin: Arc<str>,
    tool: Arc<str>,
    /// For the start summary that names the task in `/tasks`.
    input: Value,
    /// Where the moved call shows: task tabs, `/tasks`, the cap.
    chat: Option<MakiId>,
    /// The run the moved call reports to. `None` outside a run: never moves.
    mailbox: Option<SessionMailbox>,
    /// The run's stream, where the host hears how the moved call ended.
    events: Option<EventSender>,
    /// The call of a subagent, not of the agent owning the session.
    subagent: bool,
    answer: Rc<CallAnswer>,
    /// A hook runs for a move, so the next request waits for its verdict.
    move_lock: AsyncMutex<()>,
}

impl LiveTask {
    async fn try_move(&self, lua: &Lua, plugins: &PluginMap, trigger: MoveTrigger) -> MoveOutcome {
        if let Err(refusal) = self.may_move_by(plugins, &trigger) {
            return refusal;
        }
        let _moving = self.move_lock.lock().await;
        // Resolved outside the lock: allocating can run the GC, and a
        // finalizer may want this very cell.
        let (hook_key, call) = {
            let cell = lock_cell(&self.handle);
            (cell.background_hook.clone(), cell.call.clone())
        };
        let hook = hook_key.and_then(|key| lua.registry_value::<Function>(&key).ok());
        let (Some(hook), Some(call)) = (hook, call) else {
            return MoveOutcome::NoHook;
        };
        if let Err(refusal) = self.movable_to(lua, &call) {
            return refusal;
        }
        // Named before the hook runs: nothing may yield between its receipt
        // and the commit, or its side effects could land without a move.
        let summary = compute_header(lua, plugins, &self.plugin, &self.tool, self.input.clone())
            .await
            .text();
        if let Err(refusal) = self.movable_to(lua, &call) {
            return refusal;
        }
        let receipt = match self.ask(lua, hook).await {
            Ok(receipt) => receipt,
            Err(outcome) => return outcome,
        };
        self.commit(lua, &call, receipt, summary, trigger)
    }

    /// A press needs nothing. A call moving itself, by `ctx:background()` or
    /// an `expire = "background"` deadline, makes its result wake the chat
    /// and cost a turn, the price of `notify{ wake = true }`. A subagent waits
    /// for its moved calls, so it never moves one itself.
    fn may_move_by(&self, plugins: &PluginMap, trigger: &MoveTrigger) -> Result<(), MoveOutcome> {
        if matches!(trigger, MoveTrigger::User) {
            return Ok(());
        }
        if self.subagent {
            return Err(not_movable(SUBAGENT_SELF_MOVE_MSG));
        }
        let granted = plugins
            .borrow()
            .get(&self.plugin)
            .is_some_and(|owner| owner.permissions.is_allowed(Permission::Agent));
        if !granted {
            return Err(MoveOutcome::NotMovable(
                denied_error(Permission::Agent).to_string(),
            ));
        }
        Ok(())
    }

    /// The chat the call can move to right now, and the mailbox it reports
    /// to. Checked before the hook runs, so its side effects (bash starting a
    /// log) only happen for a move that can land, and again at the commit,
    /// because the hook yields.
    fn movable_to(
        &self,
        lua: &Lua,
        call: &CallScope,
    ) -> Result<(MakiId, &SessionMailbox), MoveOutcome> {
        if call.home().is_some() {
            return Err(not_movable(ALREADY_MOVED_MSG));
        }
        // Esc already ended the call: moving it would only hide that.
        if call.cancel().is_cancelled() {
            return Err(not_movable(CANCELLED_MSG));
        }
        if !self.answer.open() {
            return Err(MoveOutcome::NoHook);
        }
        let Some(chat) = self.chat else {
            return Err(not_movable(NO_LIVE_CHAT_MSG));
        };
        if AgentSeed::live(chat).is_none() {
            // A session that is up but never published a seed runs with
            // background work off (`BackgroundMode::Blocking`).
            let reason = if SessionMailbox::open(chat).is_ok() {
                BACKGROUND_OFF_MSG
            } else {
                NO_LIVE_CHAT_MSG
            };
            return Err(not_movable(reason));
        }
        let Some(mailbox) = &self.mailbox else {
            return Err(not_movable(NO_RUN_MSG));
        };
        let running = BackgroundTasks::of(lua)
            .list(chat)
            .iter()
            .filter(|info| matches!(info.kind, Kind::Call { .. }))
            .count();
        if running >= MAX_BACKGROUND_TASKS {
            return Err(MoveOutcome::NotMovable(format!(
                "{MAX_BACKGROUND_TASKS} {CAP_REACHED_MSG}"
            )));
        }
        Ok((chat, mailbox))
    }

    /// Runs the hook on the call's own task, as a click does. `Err` is the
    /// outcome of a call that stays in the foreground.
    async fn ask(&self, lua: &Lua, hook: Function) -> Result<ToolCallReply, MoveOutcome> {
        let answered = covered(
            None,
            ScopedFuture::new(
                lua.clone(),
                Arc::clone(&self.handle),
                hook.call_async::<MultiValue>(()),
            ),
        );
        let mut values = timeout(BACKGROUND_HOOK_TIMEOUT, answered)
            .await
            .unwrap_or_else(|_| {
                Err(mlua::Error::runtime(format!(
                    "{HOOK_SILENT_MSG} {}s",
                    BACKGROUND_HOOK_TIMEOUT.as_secs()
                )))
            })
            .map_err(|e| {
                MoveOutcome::NotMovable(format!(
                    "{} {MOVE_FAILED_MSG}: {}",
                    self.tool,
                    strip_traceback(&e)
                ))
            })?
            .into_iter();
        match values.next().unwrap_or(LuaValue::Nil) {
            LuaValue::Nil => Err(MoveOutcome::NotMovable(match values.next() {
                Some(LuaValue::String(reason)) => reason.to_string_lossy(),
                _ => format!("{} {MOVE_DECLINED_MSG}", self.tool),
            })),
            receipt => {
                let reply = ToolCallReply::from_lua_value(lua, &receipt);
                match &reply.result {
                    Ok(_) => Ok(reply),
                    Err(e) => Err(MoveOutcome::NotMovable(e.clone())),
                }
            }
        }
    }

    fn commit(
        &self,
        lua: &Lua,
        call: &CallScope,
        mut receipt: ToolCallReply,
        summary: String,
        trigger: MoveTrigger,
    ) -> MoveOutcome {
        let (chat, mailbox) = match self.movable_to(lua, call) {
            Ok(target) => target,
            Err(refusal) => return refusal,
        };
        // Every step that can fail comes before the landing, so a move that
        // gives up leaves the call unmoved, and the trigger it claimed ends
        // the call as cancelled.
        let Ok((claim, cancel)) = call.claim_move() else {
            return not_movable(ALREADY_MOVED_MSG);
        };
        // An Esc that fired the run while the call was moving reaches it
        // through the claim. The user stopped it, so its end is quiet.
        let stopped = call.cancel().is_cancelled().then_some(Cutter::User);
        let entry = BackgroundTask {
            info: BackgroundInfo {
                id: self.id.clone(),
                plugin: Arc::clone(&self.plugin),
                name: summary,
                kind: Kind::Call {
                    tool: Arc::clone(&self.tool),
                },
                started_at: now_epoch(),
                cost: None,
            },
            session: chat,
            task: None,
            stopped,
            control: None,
            replied: false,
            cancel: Fire::Call(cancel),
            mailbox: Some(mailbox.clone()),
            events: self.events.clone(),
        };
        let registry = BackgroundTasks::of(lua);
        // A refused entry fires the trigger it holds, so the call ends as
        // cancelled, answering the dispatcher it never left.
        if let Err(e) = registry.register(entry) {
            return MoveOutcome::NotMovable(e);
        }
        let ui = host_ui(lua);
        let (tail_tx, tail_rx) = oneshot::channel();
        receipt.result = receipt.result.map(|text| {
            format!(
                "{text}\n\n{}",
                trigger.receipt_suffix(&self.id, self.subagent)
            )
        });
        receipt.moved = Some(MovedCall {
            result: Box::pin(async move {
                let reply: ToolCallReply = tail_rx.await.ok()?;
                Some(reply.into_exec_result())
            }),
            land: {
                let end = MovedEnd::new(registry.clone(), chat, self.id.clone(), ui);
                Box::new(move |done| end.land(done))
            },
        });
        self.answer.show(&mut receipt);
        let delivered = self
            .answer
            .reply
            .take()
            .is_some_and(|tx| tx.send(receipt).is_ok());
        // The dispatcher gave up on the call (Esc, its backstop) as the move
        // was landing. The receipt came back unread, and its `MovedEnd`
        // abandoned the entry as it dropped.
        if !delivered {
            return not_movable(CANCELLED_MSG);
        }
        self.answer.reply.replace(Some(tail_tx));
        let home = TaskHome {
            chat,
            id: self.id.clone(),
            plugin: Arc::clone(&self.plugin),
        };
        for stub in claim.land(home.clone()) {
            adopt_session(&registry, &home, stub);
        }
        drop(self.answer.slot.take());
        tracing::info!(
            id = %self.id,
            tool = %self.tool,
            plugin = %self.plugin,
            %chat,
            mailbox = %mailbox.session_id(),
            "tool call moved to the background"
        );
        MoveOutcome::Moved
    }
}

/// A press of `Ctrl+B` on a call, or the call's own `ctx:background()`.
pub(crate) struct MoveRequest {
    pub(crate) chat: MakiId,
    pub(crate) tool_use_id: String,
    trigger: MoveTrigger,
    reply: oneshot::Sender<MoveOutcome>,
}

impl MoveRequest {
    pub(crate) fn new(
        chat: MakiId,
        tool_use_id: String,
        trigger: MoveTrigger,
    ) -> (Self, oneshot::Receiver<MoveOutcome>) {
        let (reply, rx) = oneshot::channel();
        let request = Self {
            chat,
            tool_use_id,
            trigger,
            reply,
        };
        (request, rx)
    }
}

/// Where every move is asked for. [`serve_moves`] answers apart from the
/// request queue, which would wait behind a plugin load draining the very
/// call to move.
struct Moves(UnboundedSender<MoveRequest>);

async fn serve_moves(
    lua: Lua,
    live_tasks: LiveTasks,
    plugins: PluginMap,
    mut requests: UnboundedReceiver<MoveRequest>,
) {
    while let Some(request) = requests.recv().await {
        spawn_local(serve_move(
            lua.clone(),
            Rc::clone(&live_tasks),
            Rc::clone(&plugins),
            request,
        ));
    }
}

fn live_task(live_tasks: &LiveTasks, chat: MakiId, id: &str) -> Option<Rc<LiveTask>> {
    live_tasks
        .borrow()
        .iter()
        .rev()
        .find(|task| task.chat == Some(chat) && task.id == id)
        .map(Rc::clone)
}

async fn serve_move(lua: Lua, live_tasks: LiveTasks, plugins: PluginMap, request: MoveRequest) {
    let MoveRequest {
        chat,
        tool_use_id,
        trigger,
        reply,
    } = request;
    let task = live_task(&live_tasks, chat, &tool_use_id);
    let outcome = match (task, trigger) {
        (None, MoveTrigger::User) => MoveOutcome::NoHook,
        (None, _) => not_movable(NOT_LIVE_CALL_MSG),
        (Some(task), trigger) => task.try_move(&lua, &plugins, trigger).await,
    };
    let _ = reply.send(outcome);
}

/// `ctx:background()`, waiting on the call's own task while
/// [`serve_moves`] runs the hook.
pub(crate) async fn move_self(lua: &Lua, chat: Option<MakiId>, tool_use_id: String) -> MoveOutcome {
    let Some(chat) = chat else {
        return not_movable(NO_LIVE_CHAT_MSG);
    };
    let Some(tx) = lua.app_data_ref::<Moves>().map(|own| own.0.clone()) else {
        return not_movable(NOT_LIVE_CALL_MSG);
    };
    let (request, rx) = MoveRequest::new(chat, tool_use_id, MoveTrigger::Model);
    if tx.send(request).is_err() {
        return not_movable(NOT_LIVE_CALL_MSG);
    }
    rx.await.unwrap_or_else(|_| not_movable(NOT_LIVE_CALL_MSG))
}

/// Moves a call whose `expire = "background"` deadline passed. A call that
/// stays (not live, no live chat, no hook, a decline) gets its deadline back
/// as a plain one, already lapsed, so it times out as usual.
async fn expire_to_background(
    lua: &Lua,
    handle: &TaskHandle,
    task: Option<&LiveTask>,
    plugins: &PluginMap,
) {
    let secs = loop {
        let (changed, due) = {
            let cell = lock_cell(handle);
            let held = cell.deadline_expire == DeadlineExpire::Background;
            let due = cell.deadline.filter(|_| held);
            let secs = cell.deadline_secs.unwrap_or(0);
            (cell.deadline_change(), due.map(|at| (at, secs)))
        };
        match due {
            Some((at, secs)) if at <= Instant::now() => break secs,
            Some((at, _)) => _ = timeout_at(at.into(), changed).await,
            None => changed.await,
        }
    };
    if let Some(task) = task {
        task.try_move(lua, plugins, MoveTrigger::Timeout(secs))
            .await;
    }
    let mut cell = lock_cell(handle);
    if !cell.moved() {
        cell.deadline_expire = DeadlineExpire::Timeout;
        cell.deadline_changed.send_replace(());
    }
}

/// A finished tool that still answers clicks. `handle` is a fresh cell
/// holding only the root buf; `_claim` keeps the buf handler slots alive
/// (they normally clear at scope drop) until this entry is evicted.
struct WarmTool {
    chat: Option<MakiId>,
    id: String,
    handle: TaskHandle,
    _claim: Arc<BufsClaim>,
    /// Where the last click came from, see [`spawn_warm_view`].
    ui: watch::Sender<Option<EventSender>>,
}

impl WarmTool {
    fn is(&self, chat: Option<MakiId>, id: &str) -> bool {
        self.chat == chat && self.id == id
    }
}

/// Sends the UI what clicks make of the view of a finished tool, with the work
/// they leave behind. The host streams what changed before the call was over,
/// and nobody else what changes after it. Nothing is sent until a click names a
/// sender.
///
/// The view is read as it is sent, so however clicks overlap, the newest one
/// lands last. All ends with the sender in the [`WarmTool`], or an old view
/// could stand over the restore that took its place.
fn spawn_warm_view(id: String, root: Arc<SharedBuf>) -> watch::Sender<Option<EventSender>> {
    let (ui, mut clicked) = watch::channel(None::<EventSender>);
    let written = UiWaker::default();
    root.wake_on_change(&written);
    let mut view = BufWatch::new(root);
    // The host has shown it so far.
    let _ = view.changed();
    spawn_local(async move {
        loop {
            tokio::select! {
                biased;
                click = clicked.changed() => {
                    if click.is_err() {
                        return;
                    }
                }
                () = written.woken() => {}
            }
            let event_tx = clicked.borrow().clone();
            if let Some(event_tx) = event_tx
                && let Some(snapshot) = view.changed()
            {
                let event = AgentEvent::ToolSnapshot {
                    id: id.clone(),
                    snapshot,
                    theme_gen: None,
                };
                send_render_event(&event_tx, &id, "click_snapshot", event);
            }
        }
    });
    ui
}

/// Shows on {event_tx} what clicks do to a call that is over. One that still
/// runs has the host to stream its view.
fn show_clicks(warm_tools: &WarmTools, chat: MakiId, id: &str, event_tx: &EventSender) {
    let warm = warm_tools.borrow();
    if let Some(tool) = warm.iter().find(|tool| tool.is(Some(chat), id)) {
        tool.ui.send_replace(Some(event_tx.clone()));
    }
}

pub(crate) fn lock_cell(handle: &TaskHandle) -> std::sync::MutexGuard<'_, TaskCell> {
    handle.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs `f` on the highlight thread, in the lane of the task asking.
pub(crate) async fn highlight_job<T: Send + 'static>(
    lua: &Lua,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let wait = lua
        .app_data_ref::<TaskHandle>()
        .and_then(|handle| HighlightWait::start(&handle));
    let lane = if wait.is_some() {
        Lane::Background
    } else {
        Lane::Foreground
    };
    let value = pool::run_async(lane, f).await;
    drop(wait);
    value
}

/// Holds a background task's deadline while it waits on the highlight
/// thread, then pushes it back by the wait. That wait always ends, it only
/// runs long when a big restore queued ahead, and timing the task out for it
/// would just throw its view away. Overlapping waits each push it, which only
/// errs on the generous side.
struct HighlightWait {
    handle: TaskHandle,
    started: Instant,
}

impl HighlightWait {
    fn start(handle: &TaskHandle) -> Option<Self> {
        let mut cell = lock_cell(handle);
        if cell.lane != Lane::Background {
            return None;
        }
        cell.highlight_waits += 1;
        Some(Self {
            handle: Arc::clone(handle),
            started: Instant::now(),
        })
    }
}

impl Drop for HighlightWait {
    fn drop(&mut self) {
        let mut cell = lock_cell(&self.handle);
        cell.highlight_waits -= 1;
        if let Some(deadline) = cell.deadline.as_mut() {
            *deadline += self.started.elapsed();
        }
        cell.deadline_changed.send_replace(());
    }
}

/// Backs `maki.async.on_cancel`. An already cancelled task has no
/// transition left for [`ScopedFuture::poll`] to ride, so it fires inline,
/// and only after registering, so a raising hook is contained either way
/// instead of blowing up whoever armed it.
pub(crate) fn register_cancel_hook(lua: &Lua, callback: Function) -> Result<(), mlua::Error> {
    let handle = try_active_task(lua)?;
    let key = lua.create_registry_value(callback)?;
    let cancelled = {
        let mut cell = lock_cell(&handle);
        cell.cancel_hooks.push(key);
        cell.cancel.is_cancelled()
    };
    if cancelled {
        fire_cancel_hooks(lua, &handle, KillReason::Cancelled);
    }
    Ok(())
}

/// Hooks word their partial-output marker from this string. A call nested in
/// a moved one shares its scope, so both find the stop under the scope's home.
/// Read without creating the registry: a hook may fire under an app data
/// borrow.
fn cut_reason(lua: &Lua, handle: &TaskHandle, reason: KillReason) -> &'static str {
    if reason == KillReason::Deadline {
        return HANDLER_TIMEOUT_MSG;
    }
    let call = lock_cell(handle).call.clone();
    let home = call.as_ref().and_then(|call| call.home());
    let by_model = home.is_some_and(|home| {
        lua.app_data_ref::<BackgroundTasks>()
            .is_some_and(|registry| {
                registry.stopped_by(home.chat, &home.id) == Some(Cutter::Parent)
            })
    });
    if by_model { STOPPED_MSG } else { CANCELLED_MSG }
}

fn fire_cancel_hooks(lua: &Lua, handle: &TaskHandle, reason: KillReason) {
    let hooks = std::mem::take(&mut lock_cell(handle).cancel_hooks);
    if hooks.is_empty() {
        return;
    }
    let reason = cut_reason(lua, handle, reason);
    for key in hooks {
        if let Err(e) = lua
            .registry_value::<Function>(&key)
            .and_then(|f| f.call::<()>(reason))
        {
            tracing::warn!(error = %strip_traceback(&e), "cancel hook failed");
        }
        lua.remove_registry_value(key).ok();
    }
}

/// The buf whose click handler owns this task's clicks: the explicit root
/// (live_buf / reply body / restore body), else the first created buf.
fn resolve_root_buf(handle: &TaskHandle) -> Option<Arc<SharedBuf>> {
    let cell = lock_cell(handle);
    cell.root_buf
        .clone()
        .or_else(|| cell.bufs.live_buf().cloned())
}

/// Sole place the `--no-jit` flag touches VM state. Called once at VM
/// creation, before any chunk (init.lua included) is compiled, and hands back
/// the compiler so bundled modules compile the same way. Jit off drops to the
/// O1 interpreter with full debug info, the combination that keeps the most
/// usable backtraces.
///
/// Native codegen stays off at load time either way: mlua runs it inline from
/// `Lua::load`, and doing that for every plugin was the single largest cost of
/// startup. Loaded chunks go to a [`CodegenQueue`] instead.
fn install_compiler(lua: &Lua, jit: bool) -> Compiler {
    lua.enable_jit(false);
    let compiler = if jit {
        Compiler::new().set_optimization_level(OPT_LEVEL_JIT)
    } else {
        Compiler::new()
            .set_optimization_level(OPT_LEVEL_DEBUGGABLE)
            .set_debug_level(DEBUG_INFO_FULL)
    };
    lua.set_compiler(compiler.clone());
    compiler
}

/// Many plugins require the same bundled module, and each one needs a separate
/// instance because the module closes over the plugin's `maki`. Only the
/// instantiation has to repeat, so the source is compiled to bytecode once per
/// VM rather than once per plugin.
#[derive(Clone)]
struct BundledModules {
    compiler: Compiler,
    bytecode: Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>,
}

impl BundledModules {
    fn bytecode(
        &self,
        plugin: &'static BundledPlugin,
        rel_path: &str,
    ) -> Result<Option<Arc<Vec<u8>>>, mlua::Error> {
        let key = format!("{}/{rel_path}", plugin.name);
        let mut cache = self.bytecode.lock().expect("bytecode cache");
        if let Some(cached) = cache.get(&key) {
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(source) = plugin.source(rel_path) else {
            return Ok(None);
        };
        let compiled = Arc::new(self.compiler.compile(source)?);
        cache.insert(key, Arc::clone(&compiled));
        Ok(Some(compiled))
    }
}

/// Chunks awaiting native codegen, `None` when jit is off. Compiling a chunk's
/// main function also compiles every function nested in it, and the native code
/// lives on the shared proto, so closures already handed to the tool registry
/// get faster too.
type CodegenQueue = Option<Arc<Mutex<Vec<Function>>>>;

fn queue_codegen(queue: &CodegenQueue, func: &Function) {
    if let Some(queue) = queue {
        queue.lock().expect("codegen queue").push(func.clone());
    }
}

/// Runs `f` against the package declarations `init.lua` built up, or returns
/// `R::default()` when this VM has no store.
fn with_packs<R: Default>(
    lua: &Lua,
    f: impl FnOnce(&mut crate::api::pack::PackDeclarations) -> R,
) -> R {
    lua.app_data_mut::<crate::api::pack::PackDeclarations>()
        .map_or_else(R::default, |mut packs| f(&mut packs))
}

fn module_io_error(modname: &str, path: &Path, error: &std::io::Error) -> mlua::Error {
    mlua::Error::runtime(format!(
        "require '{modname}': cannot read {}: {error}",
        path.display()
    ))
}

fn sandbox_escape(modname: &str) -> mlua::Error {
    mlua::Error::runtime(format!("require: '{modname}' outside sandbox"))
}

/// The directory `require` searches.
///
/// `dir` is always resolved, so every later comparison sees one spelling. A
/// config file's `lua/` is the user's own tree and is searched as given; a
/// package is downloaded, and git carries symlinks, so a package root is
/// `sandboxed` and every hit under it must still resolve inside `dir`.
struct RequireRoot {
    dir: PathBuf,
    sandboxed: bool,
}

impl RequireRoot {
    /// A directory the user controls, such as the one holding their `init.lua`.
    fn trusted(dir: PathBuf) -> Self {
        Self {
            dir: dir.canonicalize().unwrap_or(dir),
            sandboxed: false,
        }
    }

    /// A package's `lua/`, or `None` when there is nothing safe to search.
    ///
    /// Resolving `lua/` is not enough on its own: if `lua` is itself a symlink
    /// out of the package, its target would become the sandbox root and
    /// everything beneath that target would pass the containment check. So the
    /// resolved root must still be inside the resolved package directory. A
    /// package with no `lua/` simply has no module root, which is not an error.
    fn sandboxed(plugin_dir: &Path) -> Option<Self> {
        let dir = plugin_dir.join(DISK_MODULE_DIR).canonicalize().ok()?;
        let root = plugin_dir
            .canonicalize()
            .unwrap_or_else(|_| plugin_dir.to_path_buf());
        if !dir.starts_with(&root) {
            tracing::warn!(
                plugin_dir = %plugin_dir.display(),
                resolved = %dir.display(),
                "lua directory resolves outside its package; modules will not load"
            );
            return None;
        }
        Some(Self {
            dir,
            sandboxed: true,
        })
    }
}

/// A module whose body is running.
#[derive(Default)]
struct Load {
    done: Arc<Notify>,
    /// Modules other tasks are loading that this load waits for, in its own
    /// body or in a load nested in it.
    waits_for: Vec<Arc<str>>,
}

/// One plugin's modules whose body is still running. A body can yield, so
/// another task can ask for a module halfway through its load.
#[derive(Default)]
struct ModuleLoads {
    pending: Mutex<HashMap<Arc<str>, Load>>,
    /// The modules whose body the current poll is running, innermost last.
    polling: Mutex<Vec<Arc<str>>>,
}

/// What a require of a module that is not loaded yet has to do.
enum LoadState {
    Absent,
    /// The load would wait for this require's own caller, in this task or
    /// through another task waiting on it.
    Cycle,
    Elsewhere(Arc<Notify>, Waiting),
}

impl ModuleLoads {
    fn lock_pending(&self) -> MutexGuard<'_, HashMap<Arc<str>, Load>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_polling(&self) -> MutexGuard<'_, Vec<Arc<str>>> {
        self.polling.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn enter(&self, name: &Arc<str>) -> PollFrame<'_> {
        self.lock_polling().push(Arc::clone(name));
        PollFrame(self)
    }

    fn state(self: &Arc<Self>, modname: &str) -> LoadState {
        let mut pending = self.lock_pending();
        let Some(done) = pending.get(modname).map(|load| Arc::clone(&load.done)) else {
            return LoadState::Absent;
        };
        let chain = self.lock_polling().clone();
        if leads_into(&pending, modname, &chain) {
            return LoadState::Cycle;
        }
        let on = Arc::<str>::from(modname);
        for name in &chain {
            if let Some(load) = pending.get_mut(name) {
                load.waits_for.push(Arc::clone(&on));
            }
        }
        let waiting = Waiting {
            loads: Arc::clone(self),
            chain,
            on,
        };
        LoadState::Elsewhere(done, waiting)
    }
}

/// Whether `modname` is on `chain` or its load waits, through any number of
/// other loads, for one that is. Waiting edges only go in after this check, so
/// they never form a loop.
fn leads_into(pending: &HashMap<Arc<str>, Load>, modname: &str, chain: &[Arc<str>]) -> bool {
    chain.iter().any(|name| &**name == modname)
        || pending.get(modname).is_some_and(|load| {
            load.waits_for
                .iter()
                .any(|next| leads_into(pending, next, chain))
        })
}

/// A module on [`ModuleLoads::polling`] for one poll of its body.
struct PollFrame<'a>(&'a ModuleLoads);

impl Drop for PollFrame<'_> {
    fn drop(&mut self) {
        self.0.lock_polling().pop();
    }
}

/// Marks a module as loading until its load finishes, fails or is dropped,
/// then wakes whoever waits for it, so a failed or cancelled require never
/// leaves the module wedged as in progress. The pending `require` call holds
/// it, so the collector can drop it.
struct PendingLoad {
    loads: Arc<ModuleLoads>,
    name: Arc<str>,
}

impl PendingLoad {
    fn start(loads: &Arc<ModuleLoads>, name: &Arc<str>) -> Self {
        loads
            .lock_pending()
            .insert(Arc::clone(name), Load::default());
        Self {
            loads: Arc::clone(loads),
            name: Arc::clone(name),
        }
    }
}

impl Drop for PendingLoad {
    fn drop(&mut self) {
        let load = self.loads.lock_pending().remove(&self.name);
        if let Some(load) = load {
            load.done.notify_waiters();
        }
    }
}

/// The loads on one poll's stack, recorded as waiting for `on` until the
/// wait ends. Held by the pending `require` call, so the collector can drop it.
struct Waiting {
    loads: Arc<ModuleLoads>,
    chain: Vec<Arc<str>>,
    on: Arc<str>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut pending = self.loads.lock_pending();
        for name in &self.chain {
            if let Some(load) = pending.get_mut(name)
                && let Some(at) = load.waits_for.iter().position(|on| *on == self.on)
            {
                load.waits_for.swap_remove(at);
            }
        }
    }
}

/// The name of the chunk whose Lua code made the running host call. C frames
/// and mlua's own poll wrapper are skipped, so `pcall(require, ...)` still
/// finds the file that wrote it.
fn calling_chunk(lua: &Lua) -> Option<String> {
    (0..)
        .map_while(|level| {
            lua.inspect_stack(level, |frame| {
                let source = frame.source();
                (source.what == LUA_FRAME)
                    .then_some(source.source)
                    .flatten()
                    .filter(|chunk| chunk != MLUA_ASYNC_POLL_CHUNK)
                    .map(Cow::into_owned)
            })
        })
        .flatten()
        .next()
}

struct ModuleLoader {
    bundled: BundledModules,
    /// Searched in order after the plugin's own files.
    bundled_dirs: Arc<[&'static BundledPlugin]>,
    require_root: Option<RequireRoot>,
    layout: ModuleLayout,
    /// Every name a chunk of this plugin was loaded under. A module whose
    /// body failed is in here too, since a closure it made can outlive it.
    module_chunks: Mutex<HashSet<Arc<str>>>,
    env: Table,
    codegen: CodegenQueue,
    loaded: Table,
    loads: Arc<ModuleLoads>,
}

impl ModuleLoader {
    fn plugin_source(&self, rel_path: &str, modname: &str) -> Result<Option<String>, mlua::Error> {
        let Some(root) = self.require_root.as_ref() else {
            return Ok(None);
        };
        let dir = &root.dir;
        let normalized = dir
            .join(rel_path)
            .components()
            .fold(PathBuf::new(), |mut acc, c| {
                match c {
                    std::path::Component::ParentDir => {
                        acc.pop();
                    }
                    std::path::Component::CurDir => {}
                    _ => acc.push(c),
                }
                acc
            });
        if !normalized.starts_with(dir) {
            return Err(sandbox_escape(modname));
        }
        // External packages are downloaded, and git carries symlinks, so the
        // lexical fold above is not enough: a link inside the package can still
        // point out of it. Resolve the real path and re-check.
        //
        // Only an absent file is a miss. An unreadable one, a symlink loop, or
        // a file that is not UTF-8 is reported, because reporting it as
        // "module not found" sends the user looking for a name they can see.
        let resolved = match std::fs::canonicalize(&normalized) {
            Ok(resolved) => resolved,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(module_io_error(modname, &normalized, &e)),
        };
        if root.sandboxed && !resolved.starts_with(dir) {
            return Err(sandbox_escape(modname));
        }
        match std::fs::read_to_string(&resolved) {
            Ok(source) => Ok(Some(source)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(module_io_error(modname, &resolved, &e)),
        }
    }

    fn bind(&self, chunk: Chunk<'_>, modname: &str) -> Result<Function, mlua::Error> {
        chunk
            .set_name(modname)
            .set_environment(self.env.clone())
            .into_function()
    }

    /// Bundled modules load as bytecode from the shared cache. Plugin files
    /// load as source, so Luau reports syntax errors against the file the user
    /// wrote.
    ///
    /// Both forms Neovim accepts are tried, `<mod>.lua` before
    /// `<mod>/init.lua`. A plugin's own files win over the bundled ones, so a
    /// pack copied from a built-in plugin runs its own edits, not the
    /// original. The shadowing stays private, because `loaded` belongs to
    /// this one plugin and its copy never reaches another.
    ///
    /// Bundled modules come only from `bundled_dirs`, so a plugin reaches
    /// its own files and `lib`, never another plugin's internals that could
    /// change under it.
    ///
    /// The lookup reads with `std::fs` on purpose: a require of a module that
    /// does not yield then answers on its first poll, so it still works where
    /// Lua cannot yield, like a `table.sort` comparator.
    fn find(&self, lua: &Lua, modname: &str) -> Result<Function, mlua::Error> {
        let base = modname.replace('.', "/");
        let candidates = [format!("{base}.lua"), format!("{base}/init.lua")];

        let mut func = None;
        for rel_path in &candidates {
            if let Some(source) = self.plugin_source(rel_path, modname)? {
                func = Some(self.bind(load_user_source(lua, modname, &source), modname)?);
                break;
            }
        }
        if func.is_none() {
            'dirs: for &plugin in self.bundled_dirs.iter() {
                for rel_path in &candidates {
                    if let Some(bytecode) = self.bundled.bytecode(plugin, rel_path)? {
                        func = Some(self.bind(
                            lua.load(bytecode.as_slice()).set_mode(ChunkMode::Binary),
                            modname,
                        )?);
                        break 'dirs;
                    }
                }
            }
        }
        let Some(func) = func else {
            return Err(mlua::Error::runtime(format!(
                "require '{modname}': module not found"
            )));
        };

        self.module_chunks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(Arc::from(modname));
        queue_codegen(&self.codegen, &func);
        Ok(func)
    }

    /// The dot name a require asks for. A string require (`./sibling`,
    /// `@self/inner`) resolves from the file that wrote it, which is the chunk
    /// on the Lua stack that called `require`. Only a module's chunk is named
    /// after a module, so any other chunk is an entry file.
    ///
    /// Call it before the first await: later polls run off the caller's stack.
    fn module_name(&self, lua: &Lua, path: &str) -> Result<String, mlua::Error> {
        self.layout
            .module_name(path, || {
                calling_chunk(lua).filter(|chunk| {
                    self.module_chunks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(chunk.as_str())
                })
            })
            .map_err(mlua::Error::runtime)
    }

    /// A module body runs as its own call and may yield, so its top level can
    /// use the async `maki.*` APIs. A require from another task while it runs
    /// waits for that load. A require that is part of the load gets `true`, as
    /// for any cycle.
    ///
    /// Where the caller cannot yield, like a `table.sort` comparator, the body
    /// runs as a plain call instead. A body that yields then fails inside the
    /// require, rather than leaving a half-run load behind for the collector.
    async fn require(&self, lua: &Lua, modname: &str) -> Result<LuaValue, mlua::Error> {
        if modname.is_empty() {
            return Err(mlua::Error::runtime(
                "require: module name must be non-empty",
            ));
        }
        // SAFETY: the first poll runs inside the call, so the state is the
        // live thread that called `require`, and the check only reads it.
        let can_yield = lua.exec_raw_lua(|raw| unsafe { ffi::lua_isyieldable(raw.state()) } != 0);

        loop {
            if let Ok(cached) = self.loaded.get::<LuaValue>(modname)
                && cached != LuaValue::Nil
            {
                return Ok(cached);
            }
            match self.loads.state(modname) {
                LoadState::Absent => break,
                LoadState::Cycle => return Ok(LuaValue::Boolean(true)),
                LoadState::Elsewhere(..) if !can_yield => {
                    return Err(mlua::Error::runtime(format!(
                        "require '{modname}': still loading in another task, and this call cannot wait for it"
                    )));
                }
                LoadState::Elsewhere(done, _waiting) => done.notified().await,
            }
        }

        if let Some(module) = docs_render::virtual_module(lua, modname) {
            let module = module?;
            self.loaded.set(modname, module.clone())?;
            return Ok(LuaValue::Table(module));
        }

        let func = self.find(lua, modname)?;
        let name = Arc::from(modname);
        let _pending = PendingLoad::start(&self.loads, &name);
        let result = if can_yield {
            let mut body = pin!(func.call_async::<LuaValue>(()));
            poll_fn(|cx| {
                let _frame = self.loads.enter(&name);
                body.as_mut().poll(cx)
            })
            .await?
        } else {
            let _frame = self.loads.enter(&name);
            func.call::<LuaValue>(())?
        };

        let stored = if result == LuaValue::Nil {
            LuaValue::Boolean(true)
        } else {
            result.clone()
        };
        self.loaded.set(modname, stored)?;
        Ok(result)
    }
}

type InterruptFn = unsafe extern "C-unwind" fn(*mut ffi::lua_State, c_int);

/// The poker thread and the VM thread race on this field, so the write
/// must be atomic to stay defined behavior on the Rust side.
fn store_interrupt(state: *mut ffi::lua_State, cb: Option<InterruptFn>) {
    let raw = cb.map_or(ptr::null_mut(), |f| f as *mut ());
    unsafe {
        let slot = &raw mut (*ffi::lua_callbacks(state)).interrupt;
        AtomicPtr::from_ptr(slot.cast::<*mut ()>()).store(raw, Ordering::Release);
    }
}

/// Shutdown flag mirrored into app data so the watchdog interrupt can
/// re-check it on the Lua thread.
struct ShutdownFlag(Arc<AtomicBool>);

/// Cancellation watchdog. A resident mlua interrupt fires at every
/// safepoint and costs ~100ns a pop, which ate most of the codegen win
/// (see `benches/luau_perf.rs`). So the VM runs with no interrupt at
/// all, and this thread arms a one-shot native one every poll tick.
/// Luau documents `lua_callbacks(L)->interrupt` as safe to assign from
/// another thread, and the VM only pays a null check per safepoint.
/// The callback re-checks shutdown/cancel/deadline on the Lua thread
/// before raising, so a stale poke never kills the wrong task.
struct Watchdog {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    fn spawn(lua: &Lua, shutdown: Arc<AtomicBool>) -> Self {
        lua.set_app_data(ShutdownFlag(shutdown));
        let main_state =
            lua.exec_raw_lua(|raw| unsafe { ffi::lua_mainthread(raw.state()) }) as usize;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::spawn({
            let stop = Arc::clone(&stop);
            // Keeps the VM alive while this thread can still write to it.
            // `LuaRuntime` joins the thread before dropping its `lua`, so this
            // clone never closes the VM.
            let keep_alive = lua.clone();
            move || {
                let _keep_alive = keep_alive;
                loop {
                    thread::park_timeout(WATCHDOG_POLL_INTERVAL);
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    store_interrupt(main_state as *mut ffi::lua_State, Some(watchdog_interrupt));
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// One-shot interrupt armed by [`Watchdog`]: disarms itself, re-checks the
/// kill conditions, and raises a plain string error that unwinds like any
/// Lua error. Must not raise during GC (`gc >= 0`), same rule mlua follows.
unsafe extern "C-unwind" fn watchdog_interrupt(state: *mut ffi::lua_State, gc: c_int) {
    if gc >= 0 {
        return;
    }
    store_interrupt(state, None);
    // A Rust panic must not unwind into the VM; treat it as "no kill".
    let msg = catch_unwind(|| interrupt_reason(state)).unwrap_or(None);
    if let Some(msg) = msg {
        unsafe {
            // A safepoint frame may have zero free slots; grow before pushing
            // (raw pushes assert a free slot). On failure the next poke retries.
            if ffi::lua_checkstack(state, 1) == 0 {
                return;
            }
            ffi::lua_pushlstring(state, msg.as_ptr().cast(), msg.len());
        }
        // `lua_error` can jump straight over Rust destructors, and the VM
        // has its own copy of the message by now.
        drop(msg);
        unsafe { ffi::lua_error(state) };
    }
}

fn interrupt_reason(state: *mut ffi::lua_State) -> Option<Cow<'static, str>> {
    let lua = unsafe { Lua::get_or_init_from_ptr(state) };
    if lua
        .app_data_ref::<ShutdownFlag>()
        .is_some_and(|f| f.0.load(Ordering::Relaxed))
    {
        return Some(INTERRUPT_SHUTDOWN_MSG.into());
    }
    let now = Instant::now();
    let (task, warning, kill) = {
        let handle = lua.app_data_ref::<TaskHandle>()?;
        let mut cell = lock_cell(&handle);
        (cell.id, cell.slice_warning(now), cell.kill_due(now))
    };
    if let Some(held) = warning {
        let blame = Blame::of(lua, state);
        tracing::warn!(
            plugin = %blame.plugin,
            at = %blame.location,
            task,
            held_ms = held.as_millis() as u64,
            kill_after_ms = SLICE_KILL.as_millis() as u64,
            "plugin is holding the Lua thread, long loops should call maki.async.sleep(0)"
        );
    }
    Some(match kill? {
        Kill::Doomed(KillReason::Cancelled) => INTERRUPT_CANCELLED_MSG.into(),
        Kill::Doomed(KillReason::Deadline) => INTERRUPT_DEADLINE_MSG.into(),
        Kill::Stuck => {
            let blame = Blame::of(lua, state);
            let msg = stuck_message(&blame.plugin);
            tracing::warn!(plugin = %blame.plugin, at = %blame.location, task, "{msg}");
            host_flash(lua, msg.clone());
            msg.into()
        }
    })
}

/// Each plugin's env table by address. Every function a plugin defines shares
/// that env, so the watchdog can tell whose code is running from the raw
/// stack alone.
#[derive(Default)]
pub(crate) struct PluginEnvs(HashMap<Arc<str>, usize>);

/// Whether {plugin} has a load in place: from the moment its chunks start
/// running until it is unloaded.
pub(crate) fn plugin_loaded(lua: &Lua, plugin: &str) -> bool {
    lua.app_data_ref::<PluginEnvs>()
        .is_some_and(|envs| envs.0.contains_key(plugin))
}

/// Puts a load of {plugin} in place on a VM no host runs.
#[cfg(test)]
pub(crate) fn mark_loaded(lua: &Lua, plugin: &str) {
    let mut envs = lua.remove_app_data::<PluginEnvs>().unwrap_or_default();
    envs.0
        .insert(Arc::from(plugin), lua.globals().to_pointer() as usize);
    lua.set_app_data(envs);
}

/// Whether any plugin with a load in place passes {test}.
pub(crate) fn any_plugin_loaded(lua: &Lua, mut test: impl FnMut(&str) -> bool) -> bool {
    lua.app_data_ref::<PluginEnvs>()
        .is_some_and(|envs| envs.0.keys().any(|plugin| test(plugin)))
}

/// Lets the watchdog tell the user which plugin it stopped. It flashes
/// instead of going through `maki.notify`, because a notify handler is
/// plugin code too. If that handler were the one stuck, every kill would
/// call it again and freeze maki for another few seconds, forever.
struct HostUi(Option<UnboundedSender<UiAction>>);

fn host_flash(lua: &Lua, msg: String) {
    // For whoever looks: the watchdog may hold the task that knows whom it serves.
    let flash = UiAction::FlashFor {
        session: None,
        client: None,
        text: msg,
    };
    host_ui_send(lua, flash);
}

fn host_ui_send(lua: &Lua, action: UiAction) {
    let _ = ui_send(host_ui(lua).as_ref(), action);
}

/// For host code that has the VM but no `#[ctx]` sender of its own.
pub(crate) fn host_ui(lua: &Lua) -> Option<UnboundedSender<UiAction>> {
    lua.app_data_ref::<HostUi>()?.0.clone()
}

/// Which plugin was already told about which gap: an event it gets without
/// content, or a slot plus the permissions its layer lacks there. Keyed by
/// plugin first so the check every event makes needs no owned key.
#[derive(Default)]
struct PermissionWarnings(HashMap<String, HashSet<String>>);

/// A permission gap that silently changes what a plugin sees or does, shown
/// once per plugin per {subject}. Each of these is re-decided on every event
/// or call, so without the dedup it would repeat for the life of the
/// misconfiguration, and without the flash nobody would ever notice it.
pub(crate) fn warn_plugin_once(
    lua: &Lua,
    plugin: &str,
    subject: &str,
    msg: impl FnOnce() -> String,
) {
    if lua.app_data_ref::<PermissionWarnings>().is_none() {
        lua.set_app_data(PermissionWarnings::default());
    }
    {
        let Some(mut warned) = lua.app_data_mut::<PermissionWarnings>() else {
            return;
        };
        if warned
            .0
            .get(plugin)
            .is_some_and(|seen| seen.contains(subject))
        {
            return;
        }
        warned
            .0
            .entry(plugin.to_owned())
            .or_default()
            .insert(subject.to_owned());
    }
    let msg = msg();
    tracing::warn!(plugin, subject, "{msg}");
    host_flash(lua, msg);
}

pub(crate) fn quoted_list(items: &[impl Display]) -> String {
    items
        .iter()
        .map(|item| format!("'{item}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn layer_skipped_message(plugin: &str, slot: &str, missing: &[Permission]) -> String {
    format!(
        "plugin {plugin}: its layer on '{slot}' is skipped, it needs {}. {}",
        quoted_list(missing),
        grant_hint(missing)
    )
}

/// No edit ever drops a point mark, so the ghost text of a plugin that is
/// gone would stay for good unless the UI hears about it. A load that failed
/// is announced too, since it may have pushed marks before it failed.
fn unload_ui(lua: &Lua, plugin: &str) {
    host_ui_send(lua, UiAction::PluginUnloaded(Arc::from(plugin)));
}

/// Who to name for the code a watchdog interrupt caught running.
struct Blame {
    plugin: Arc<str>,
    location: String,
}

impl Blame {
    /// Walks the stack from the innermost frame out. The location is the
    /// first Lua frame, the plugin the first frame whose env belongs to one.
    /// Innermost wins, so when plugin A calls a helper from plugin B and the
    /// helper spins, B gets the blame.
    fn of(lua: &Lua, state: *mut ffi::lua_State) -> Self {
        let mut plugin = None;
        let mut location = None;
        let envs = lua.app_data_ref::<PluginEnvs>();
        // Room for the frame's function and its env.
        if unsafe { ffi::lua_checkstack(state, 2) } != 0 {
            let mut ar: ffi::lua_Debug = unsafe { std::mem::zeroed() };
            let mut level = 0;
            while plugin.is_none()
                && unsafe { ffi::lua_getinfo(state, level, c"fsl".as_ptr(), &mut ar) } != 0
            {
                if location.is_none() && ar.currentline >= 0 {
                    let src = unsafe { CStr::from_ptr(ar.short_src) }.to_string_lossy();
                    location = Some(format!("{src}:{}", ar.currentline));
                }
                let env = unsafe {
                    ffi::lua_getfenv(state, -1);
                    let env = ffi::lua_topointer(state, -1) as usize;
                    ffi::lua_pop(state, 2);
                    env
                };
                plugin = envs
                    .as_ref()
                    .and_then(|envs| envs.0.iter().find(|(_, ptr)| **ptr == env))
                    .map(|(name, _)| Arc::clone(name));
                level += 1;
            }
        }
        Self {
            plugin: plugin.unwrap_or_else(|| Arc::from(UNKNOWN_PLUGIN)),
            location: location.unwrap_or_else(|| UNKNOWN_LOCATION.to_owned()),
        }
    }
}

/// Owns a task's cell for as long as the task runs. It does not make the task
/// the active one: [`Self::scope_future`] does that for each poll, and
/// [`Self::enter`] for Lua called synchronously.
pub(crate) struct TaskScope {
    lua: Lua,
    /// Before `bufs_claim`, so the task ends before its bufs can clear.
    end: ScopeEnd,
    /// Warm entries clone it to keep buf handlers alive past completion.
    bufs_claim: Arc<BufsClaim>,
}

/// Ends the task when its scope drops. A scope parked in a coroutine dies
/// with it inside a GC sweep, where any VM call aborts, so this holds no
/// `Lua`. It grabs the job reaper and `BackgroundTasks` up front instead,
/// and neither gets replaced once scopes run.
struct ScopeEnd {
    handle: TaskHandle,
    jobs: JobReaper,
    background: BackgroundTasks,
}

impl TaskScope {
    pub(crate) fn new(lua: &Lua, cell: TaskCell) -> Self {
        let handle: TaskHandle = Arc::new(Mutex::new(cell));
        let claim = Arc::new(BufsClaim(Arc::clone(&handle)));
        lock_cell(&handle).bufs_claim = Arc::downgrade(&claim);
        Self {
            lua: lua.clone(),
            end: ScopeEnd {
                handle,
                jobs: with_jobs(lua, |store| store.reaper()),
                background: BackgroundTasks::of(lua),
            },
            bufs_claim: claim,
        }
    }

    /// A task of its own for a system callback. Without one the callback
    /// runs unwatched and task APIs like `jobstart` refuse it. Prefer
    /// [`run_detached`] over raw scopes.
    pub(crate) fn detached(lua: &Lua) -> Self {
        Self::new(lua, TaskCell::new(CancelToken::none(), None, None))
    }

    /// [`Self::detached`] for event-delivery batches: the scope dies with the
    /// batch, so a job bound to it would be killed microseconds after its
    /// callback returns. `job_task_id` returns `None` under it, turning that
    /// silent kill into a loud `jobstart` error.
    pub(crate) fn delivery(lua: &Lua) -> Self {
        let scope = Self::detached(lua);
        lock_cell(scope.handle()).owns_jobs = false;
        scope
    }

    pub(crate) fn handle(&self) -> &TaskHandle {
        &self.end.handle
    }

    pub(crate) fn bufs_claim(&self) -> Arc<BufsClaim> {
        Arc::clone(&self.bufs_claim)
    }

    pub(crate) fn scope_future<F>(&self, inner: F) -> ScopedFuture<F> {
        ScopedFuture::new(self.lua.clone(), Arc::clone(self.handle()), inner)
    }

    /// Makes this the active task until the guard drops. Only for Lua called
    /// without yielding: a guard held across an await would leak the task
    /// into whatever the executor runs meanwhile.
    pub(crate) fn enter(&self) -> AppDataGuard<'_, TaskHandle> {
        AppDataGuard::publish(&self.lua, Some(Arc::clone(self.handle())))
    }
}

/// Puts {value} up as the `T` app data, or takes the `T` down for `None`,
/// and brings back the one it covered on drop.
///
/// The active task and the [`Ceiling`] are published only while their code
/// runs, for one poll of a future or the life of a [`TaskScope::enter`]
/// guard. So code entered with no scope of its own, like a plugin's top
/// level at load, sees neither, rather than whatever ran last.
#[must_use]
pub(crate) struct AppDataGuard<'a, T: MaybeSend + 'static> {
    lua: &'a Lua,
    prev: Option<T>,
}

impl<'a, T: MaybeSend + 'static> AppDataGuard<'a, T> {
    fn publish(lua: &'a Lua, value: Option<T>) -> Self {
        let prev = match value {
            Some(value) => lua.set_app_data(value),
            None => lua.remove_app_data::<T>(),
        };
        Self { lua, prev }
    }
}

impl<T: MaybeSend + 'static> Drop for AppDataGuard<'_, T> {
    fn drop(&mut self) {
        match self.prev.take() {
            Some(prev) => {
                self.lua.set_app_data(prev);
            }
            None => {
                self.lua.remove_app_data::<T>();
            }
        }
    }
}

pin_project_lite::pin_project! {
    /// Puts {ceiling} up for each poll of {inner}, see [`AppDataGuard`].
    /// `None` keeps whatever ceiling the poller runs under away from it.
    pub(crate) struct Narrowed<F> {
        lua: Lua,
        ceiling: Option<Ceiling>,
        #[pin]
        inner: F,
    }
}

impl<F> Narrowed<F> {
    /// {inner} with at most {perms}, and never more than the code running
    /// now may use.
    pub(crate) fn to(lua: &Lua, perms: &PluginPermissions, inner: F) -> Self {
        Self::under(lua, Some(Ceiling(perms.now(lua))), inner)
    }

    pub(crate) fn under(lua: &Lua, ceiling: Option<Ceiling>, inner: F) -> Self {
        Self {
            lua: lua.clone(),
            ceiling,
            inner,
        }
    }
}

impl<F: Future> Future for Narrowed<F> {
    type Output = F::Output;
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.project();
        let _ceiling = AppDataGuard::publish(this.lua, this.ceiling.clone());
        this.inner.poll(cx)
    }
}

/// Runs an async system callback under a [detached] scope so callers
/// can't forget to set one up.
///
/// Job callbacks (`on_stdout` etc.) are pumped whenever {fut} is
/// suspended, so a handler parked in e.g. `win:recv()` still streams
/// job output, like Neovim firing callbacks from its idle event loop.
///
/// [detached]: TaskScope::detached
pub(crate) async fn run_detached<F: Future>(lua: &Lua, fut: F) -> F::Output {
    run_on_behalf_of(lua, None, fut).await
}

/// [`run_detached`] for a callback the host fires for {session}, so an id-less
/// `maki.session` call in it, or a task it queues, answers for that session.
pub(crate) async fn run_on_behalf_of<F: Future>(
    lua: &Lua,
    session: Option<MakiId>,
    fut: F,
) -> F::Output {
    let scope = TaskScope::detached(lua);
    lock_cell(scope.handle()).lineage.session = session;
    run_scoped(lua, scope, fut).await
}

/// The priority lane, reachable from off the Lua thread.
///
/// Provider hooks are called from the async side of the process, so the way
/// back in has to be something the Lua code that registers them can pick up
/// while it runs.
pub(crate) struct ProviderRequests(UnboundedSender<Request>);

/// The two ways back to the Lua thread that a provider hook handle keeps: one
/// to ask for a call, one to hand its registry keys back when it dies. Taken
/// together because a handle without both is of no use.
pub(crate) fn host_senders(
    lua: &Lua,
) -> mlua::Result<(UnboundedSender<Request>, UnboundedSender<DeferredCallback>)> {
    let no_host = || mlua::Error::runtime(NO_PLUGIN_HOST);
    let requests = lua.app_data_ref::<ProviderRequests>().ok_or_else(no_host)?;
    let release = lua.app_data_ref::<DeferQueue>().ok_or_else(no_host)?;
    Ok((requests.0.clone(), release.tx.clone()))
}

/// [`run_detached`] for plugin code a host caller is blocked on, carrying every
/// obligation that waiting creates:
///
/// - holding the [`InflightGate`]'s drain barrier, so a reload drains the
///   code instead of tearing its environment away;
/// - [`covered`], so a tool call the code makes rides this hold rather than
///   queueing for a slot of its own;
/// - scoped to the caller's cancellation and `deadline`, so the watchdog can
///   interrupt code that spins past either;
/// - [`until_abandoned`], the only thing that ends code parked in an await,
///   which runs no Lua for the watchdog to interrupt.
///
/// Four properties one call away, so a request handler cannot pick up three and
/// quietly miss the fourth. `Err` says why the wait ended, never how the code
/// fared.
async fn run_awaited<F: Future>(
    lua: &Lua,
    gate: &Rc<InflightGate>,
    cancel: CancelToken,
    deadline: Instant,
    fut: F,
) -> Result<F::Output, &'static str> {
    covered(
        Some(GateGuard::hold_only(gate)),
        run_abandonable(lua, cancel, Some(deadline), fut),
    )
    .await
}

/// [`run_awaited`] without the drain hold, for code a reload must not wait
/// on, yet that still ends with its caller's cancel and deadline.
async fn run_abandonable<F: Future>(
    lua: &Lua,
    cancel: CancelToken,
    deadline: Option<Instant>,
    fut: F,
) -> Result<F::Output, &'static str> {
    let scope = TaskScope::new(lua, TaskCell::new(cancel, deadline, None));
    let handle = Arc::clone(scope.handle());
    until_abandoned(run_scoped(lua, scope, fut), &handle).await
}

#[cfg(test)]
pub(crate) async fn run_command_scoped<F: Future>(lua: &Lua, depth: u8, fut: F) -> F::Output {
    run_command_under(lua, Lineage::of_command(depth, None), fut).await
}

/// [`run_detached`] for a slash-command handler or a keybind callback, seeding
/// the hop count that `maki.api.run_command` checks before extending the chain.
/// Depth 0 means the user acted directly, see [`TaskCell::user_action`].
async fn run_command_under<F: Future>(lua: &Lua, lineage: Lineage, fut: F) -> F::Output {
    let scope = TaskScope::detached(lua);
    {
        let mut cell = lock_cell(scope.handle());
        cell.user_action = lineage.command_depth == 0;
        cell.lineage = lineage;
    }
    run_scoped(lua, scope, fut).await
}

fn report_command_done(lua: &Lua, caller: Option<CommandCaller>) {
    if let Some(caller) = caller {
        host_ui_send(lua, command_over(&caller, true));
    }
}

fn command_over(caller: &CommandCaller, took: bool) -> UiAction {
    UiAction::CommandDone {
        session: caller.session,
        client: Arc::clone(&caller.client),
        run: Arc::clone(&caller.run),
        took,
    }
}

async fn run_scoped<F: Future>(lua: &Lua, scope: TaskScope, fut: F) -> F::Output {
    let handle = Arc::clone(scope.handle());
    let (owner, cancel) = {
        let cell = lock_cell(&handle);
        (JobOwner::Task(cell.id), cell.cancel.clone())
    };
    let mut jobs_changed = with_jobs(lua, |store| store.subscribe());
    let (stop_pump, pump_stopping) = CancelToken::new();
    let next_event = || with_jobs(lua, |store| store.next_event(&owner));
    let pump = async {
        let mut stopping = pin!(pump_stopping.cancelled());
        loop {
            tokio::select! {
                biased;
                () = &mut stopping => break,
                Ok(()) = jobs_changed.changed() => {}
            }
            deliver_pending(lua, usize::MAX, || {
                (!pump_stopping.is_cancelled()).then(next_event).flatten()
            })
            .await;
        }
        deliver_pending(lua, FINAL_DRAIN_BUDGET, next_event).await;
    };
    let out = scope
        .scope_future(async {
            let mut pump = pin!(pump);
            let out = tokio::select! {
                biased;
                out = fut => out,
                () = &mut pump => unreachable!("only the body ending stops the job pump"),
            };
            // The pump already popped the event in hand, so dropping it here
            // would kill that callback halfway. Stopped instead, it finishes the
            // callback and delivers a bounded tail before the scope reaps the
            // jobs. A cancelled or expired task skips all that, so its {out}
            // still beats the outer `until_abandoned`.
            stop_pump.cancel();
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                () = deadline_lapsed(&handle) => {}
                () = pump => {}
            }
            out
        })
        .await;
    drop(scope);
    out
}

/// A `Drop` that may run inside a GC sweep can't call
/// `remove_registry_value`, so it just drops its `RegistryKey`. mlua keeps
/// that value pinned until a later `create_registry_value` reuses the slot,
/// or until this expires it at turn end.
fn collect_turn_garbage(lua: &Lua) {
    lua.expire_registry_values();
    lua.gc_collect().ok();
}

async fn run_host_hook(lua: &Lua, hook: HostHook) {
    match hook {
        HostHook::Autocmd(autocmd) => {
            let HostAutocmd {
                event,
                data,
                message,
                session,
            } = *autocmd;
            let data = json_to_lua(lua, &data).unwrap_or(LuaValue::Nil);
            let is_turn_end = event == TURN_END_EVENT;
            crate::api::autocmd::dispatch(lua.clone(), event, None, data, message, session).await;
            if is_turn_end {
                collect_turn_garbage(lua);
            }
        }
        HostHook::EndSession { end, snapshot } => {
            // Measured at dispatch, not when the request was queued, so a
            // handler is told what is left rather than what was promised.
            let deadline_ms = end
                .wait
                .as_ref()
                .map(|(at, _)| at.saturating_duration_since(Instant::now()).as_millis() as u64);
            // Handlers may still inspect or stop the jobs, so the event fires
            // before the reap.
            let reason = end.reason.to_string();
            let event = HostEvent::SessionEnd {
                reason: &reason,
                deadline_ms,
            };
            let data =
                json_to_lua(lua, &event.payload(Some(&end.session))).unwrap_or(LuaValue::Nil);
            crate::api::autocmd::dispatch(
                lua.clone(),
                event.name().to_owned(),
                None,
                data,
                None,
                Some(end.session),
            )
            .await;
            if let (Some(install), Some(mut hosted)) =
                (snapshot, lua.app_data_mut::<SessionSnapshots>())
            {
                hosted.remove(end.session, install);
            }
            with_jobs(lua, |store| store.kill_session(lua, end.session));
            BackgroundTasks::of(lua).end_session(end.session);
            // Nothing can pick from this session's plan form again.
            clear_session_rows(lua, &end.session.to_string());
            clear_session_hints(lua, end.session);
            close_session_windows(lua, end.session);
            if let Some((_, reply)) = end.wait {
                let _ = reply.send(());
            }
        }
        HostHook::Flush(reply) => {
            let _ = reply.send(());
        }
    }
}

/// Fire job callbacks for up to {budget} queued events, one at a time so a
/// dropped caller cannot strand a batch. Failures are logged and the drain
/// continues: the event is already recorded and the next one still needs
/// delivering.
async fn deliver_pending(
    lua: &Lua,
    budget: usize,
    mut next: impl FnMut() -> Option<(u32, JobEvent)>,
) {
    for _ in 0..budget {
        let Some((job_id, event)) = next() else {
            return;
        };
        if let Err(e) = deliver_job_event(lua, job_id, &event).await {
            tracing::warn!(job_id, error = %strip_traceback(&e), "job callback failed");
        }
        // A callback with nothing to await never yields, so a job printing
        // faster than we deliver would hold the executor here forever.
        yield_now().await;
    }
}

/// Deliver what {job_id} has queued. The job watch starts a task for the
/// job's next event only once this one has finished, so it returns as soon
/// as it finds the queue empty. The delivery scope republishes the task
/// handle across callback yields: an unscoped resume would run with no task,
/// out of the watchdog's reach.
async fn deliver_job(lua: Lua, job_id: u32) {
    let scope = TaskScope::delivery(&lua);
    scope
        .scope_future(deliver_pending(&lua, usize::MAX, || {
            with_jobs(&lua, |store| store.next_event_of(job_id)).map(|event| (job_id, event))
        }))
        .await;
}

impl Drop for ScopeEnd {
    fn drop(&mut self) {
        let (task_id, owns_jobs) = {
            let mut cell = lock_cell(&self.handle);
            // Hooks of a task that ended without a cancel never fire.
            // Dropping their keys here is what lets `collect_turn_garbage`
            // unpin their closures and captures.
            cell.cancel_hooks.clear();
            cell.background_hook = None;
            (cell.id, cell.owns_jobs)
        };
        // The pump makes a delivery scope for every batch, and it owns no
        // jobs, so waking the pump for it would only spin it again.
        if owns_jobs {
            self.jobs.task_ended(task_id);
        }
        self.background.end_task(task_id);
    }
}

pin_project_lite::pin_project! {
    /// Re-publishes the task handle on every `poll` so concurrent tasks
    /// on the shared Lua each see their own `TaskCell`.
    pub(crate) struct ScopedFuture<F> {
        lua: Lua,
        handle: TaskHandle,
        // Waker registration on the task's token, dropped once the hooks have
        // fired. Without it nothing would poll us while the handler sits parked
        // in an await, and the hooks would wait on a child event that may
        // never come. Already `Box::pin`ned, so no structural pinning needed.
        // `+ Send` keeps every ScopedFuture usable under mlua's `send` feature,
        // including ones awaited inside `create_async_function` bodies.
        cancel_wait: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
        #[pin]
        inner: F,
    }
}

impl<F> ScopedFuture<F> {
    fn new(lua: Lua, handle: TaskHandle, inner: F) -> Self {
        let cancel = lock_cell(&handle).cancel.clone();
        Self {
            lua,
            handle,
            cancel_wait: Some(Box::pin(async move { cancel.cancelled().await })),
            inner,
        }
    }
}

impl<F: Future> Future for ScopedFuture<F> {
    type Output = F::Output;
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.project();
        // A poll means the task yielded, the cooperation the grace rewards.
        let outer_slice = lock_cell(this.handle).begin_slice(Instant::now());
        let _active = AppDataGuard::publish(this.lua, Some(Arc::clone(this.handle)));
        if let Some(wait) = this.cancel_wait.as_mut()
            && wait.as_mut().poll(cx).is_ready()
        {
            *this.cancel_wait = None;
            fire_cancel_hooks(this.lua, this.handle, KillReason::Cancelled);
        }
        let result = this.inner.poll(cx);
        lock_cell(this.handle).end_slice(outer_slice);
        result
    }
}

pub(crate) fn active_task(lua: &Lua) -> TaskHandle {
    try_active_task(lua).expect("task accessor called outside a task scope")
}

/// [`active_task`] for what a plugin reaches from Lua, where its top level
/// runs outside any task.
fn try_active_task(lua: &Lua) -> mlua::Result<TaskHandle> {
    lua.app_data_ref::<TaskHandle>()
        .map(|r| Arc::clone(&*r))
        .ok_or_else(|| mlua::Error::runtime(OUTSIDE_TASK_ERR))
}

pub(crate) fn with_jobs<R>(lua: &Lua, f: impl FnOnce(&mut JobStore) -> R) -> R {
    if lua.app_data_ref::<JobStore>().is_none() {
        lua.set_app_data(JobStore::new(None));
    }
    let mut store = lua
        .app_data_mut::<JobStore>()
        .expect("job store was just installed");
    store.reap_ended(lua);
    f(&mut store)
}

pub(crate) fn active_task_id(lua: &Lua) -> Option<u64> {
    let handle = lua.app_data_ref::<TaskHandle>()?;
    Some(lock_cell(&handle).id)
}

pub(crate) fn active_task_cancel(lua: &Lua) -> Option<(u64, CancelToken)> {
    let handle = lua.app_data_ref::<TaskHandle>()?;
    let cell = lock_cell(&handle);
    Some((cell.id, cell.cancel.clone()))
}

pub(crate) fn is_user_action(lua: &Lua) -> bool {
    lua.app_data_ref::<TaskHandle>()
        .is_some_and(|handle| lock_cell(&handle).user_action)
}

/// Task id for job ownership; `None` under a delivery scope.
pub(crate) fn job_task_id(lua: &Lua) -> Option<u64> {
    let handle = lua.app_data_ref::<TaskHandle>()?;
    let cell = lock_cell(&handle);
    cell.owns_jobs.then_some(cell.id)
}

pub(crate) fn with_task_bufs<R>(
    lua: &Lua,
    f: impl FnOnce(&mut BufferStore) -> R,
) -> mlua::Result<R> {
    Ok(f(&mut lock_cell(&try_active_task(lua)?).bufs))
}

/// A working wake lands in microseconds, so this is only about failing in
/// seconds instead of parking until nextest gives up on the suite.
#[cfg(test)]
const TEST_WAKE_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const TEST_WAKE_TIMEOUT_MSG: &str = "timed out waiting for a cancelled task to wake";

#[cfg(test)]
pub(crate) async fn wake_or_fail<T>(fut: impl Future<Output = T>) -> T {
    timeout(TEST_WAKE_TIMEOUT, fut)
        .await
        .expect(TEST_WAKE_TIMEOUT_MSG)
}

#[cfg(test)]
pub(crate) fn with_live_ctx<R>(lua: &Lua, f: impl FnOnce(&LiveCtx) -> R) -> Option<R> {
    let handle = lua.app_data_ref::<TaskHandle>()?;
    lock_cell(&handle).live.as_ref().map(f)
}

/// The task inherits the [`Ceiling`] binding {plugin}, the one queuing it.
pub(crate) fn enqueue_async_task(
    lua: &Lua,
    plugin: &str,
    work_fn: RegistryKey,
) -> Result<(), mlua::Error> {
    let handle = lua.app_data_ref::<TaskHandle>();
    let (cancel, live_ctx, lineage, detached) = match &handle {
        Some(h) => {
            let cell = lock_cell(h);
            // A handler often leaves work past its reply, like highlighting
            // the view it returned, and its call token fires with the reply.
            let cancel = cell
                .call
                .as_ref()
                .map_or(&cell.cancel, |call| call.owner())
                .clone();
            (
                cancel,
                cell.live.clone(),
                cell.lineage.clone(),
                cell.detached,
            )
        }
        None => (CancelToken::none(), None, Lineage::default(), false),
    };

    let mut task = PendingAsyncTask {
        work_fn,
        cancel,
        deadline: Some(Instant::now() + ASYNC_RUN_DEFAULT_DEADLINE),
        live_ctx,
        owner: None,
        lineage,
        ceiling: Ceiling::current_for(lua, plugin),
        lifetime: match detached {
            true => TaskLifetime::Detached,
            false => TaskLifetime::Held,
        },
    };

    if let Some(h) = &handle {
        let mut cell = lock_cell(h);
        // Inline tasks live inside the cell, so a claim there would be a
        // strong Arc cycle; they run before the scope drops anyway.
        if let Some(inline) = cell.inline_spawn.as_mut() {
            inline.push(task);
            return Ok(());
        }
        task.owner = cell.bufs_claim.upgrade();
    }

    let queue = lua
        .app_data_ref::<SpawnQueue>()
        .ok_or_else(|| mlua::Error::runtime(SPAWN_QUEUE_NOT_INIT))?;
    queue.tx.send(task).ok();
    Ok(())
}

/// A spawn belongs to {plugin}, not to its caller, so it takes nothing of
/// the caller's lifetime. Only the command depth carries over, or a command
/// cycle could hop through a spawn and start counting from zero again. The
/// session and the client stay behind. A loop started from one tool call would
/// open every later window in that call's tab otherwise, and lose them all when
/// the session leaves.
///
/// It never goes to `inline_spawn`. A restore runs those tasks to the end
/// before it snapshots, and a spawned loop has no end.
pub(crate) fn enqueue_spawned_task(
    lua: &Lua,
    plugin: Arc<str>,
    work_fn: RegistryKey,
) -> Result<SpawnedTask, mlua::Error> {
    let queue = lua
        .app_data_ref::<SpawnQueue>()
        .ok_or_else(|| mlua::Error::runtime(SPAWN_QUEUE_NOT_INIT))?;
    let spawned = lua
        .app_data_ref::<SpawnedTasks>()
        .ok_or_else(|| mlua::Error::runtime(NO_PLUGIN_HOST))?;
    let (trigger, cancel) = CancelToken::new();
    let slot = spawned.0.insert(Arc::clone(&plugin), trigger);
    if cancel.is_cancelled() {
        tracing::debug!(plugin = %plugin, "maki.async.spawn from an unloaded plugin, dropped");
    }
    let ceiling = Ceiling::current_for(lua, &plugin);
    let handle = SpawnedTask { plugin, slot };
    queue
        .tx
        .send(PendingAsyncTask {
            work_fn,
            cancel,
            deadline: None,
            live_ctx: None,
            owner: None,
            lineage: Lineage {
                session: None,
                client: None,
                ..Lineage::current(lua)
            },
            ceiling,
            lifetime: TaskLifetime::Spawned(handle.clone()),
        })
        .ok();
    Ok(handle)
}

/// Decides when the shared VM collects garbage between ops.
///
/// Luau never collects when an allocation fails, and its own pacer waits for
/// the heap to double before the next cycle. After a big read or a plugin that
/// ran out of memory, that point lies past the memory limit. The garbage then
/// stays forever and every plugin fails to allocate, even for `echo hi`.
/// We run a full collect once the heap gets halfway from what the last collect
/// kept to the limit. That always lands before the wall, and a big heap that
/// is all live data is not rescanned on every op.
struct GcPacer {
    lua: Lua,
    limit: usize,
    collect_above: Cell<usize>,
    ops_since_step: Cell<usize>,
}

impl GcPacer {
    fn new(lua: Lua, limit: usize) -> Self {
        Self {
            lua,
            limit,
            collect_above: Cell::new(halfway_to(0, limit)),
            ops_since_step: Cell::new(0),
        }
    }

    /// Also runs before each op, so no op starts on garbage that work outside
    /// the gate left behind. Returns whether it collected.
    fn relieve_pressure(&self) -> bool {
        if self.lua.used_memory() <= self.collect_above.get() {
            return false;
        }
        self.lua.gc_collect().ok();
        self.collect_above
            .set(halfway_to(self.lua.used_memory(), self.limit));
        true
    }

    fn op_finished(&self) {
        if self.relieve_pressure() {
            return;
        }
        let ops = self.ops_since_step.get() + 1;
        if ops >= GC_STEP_INTERVAL {
            self.ops_since_step.set(0);
            self.lua.gc_step().ok();
        } else {
            self.ops_since_step.set(ops);
        }
    }
}

fn halfway_to(live: usize, limit: usize) -> usize {
    live + limit.saturating_sub(live) / 2
}

/// Caps concurrent coroutines to avoid blowing the Lua stack.
/// Also serves as a drain barrier for load/clear ops.
struct InflightGate {
    gc: GcPacer,
    /// One permit per coroutine, handed out in the order asked for.
    slots: Arc<Semaphore>,
    /// What [`Self::drain`] waits on: a token per piece of held work, from the
    /// moment it queues for a slot until it gives the slot back. Unlike the
    /// slots, it leaves out work under a `maki.async.spawn` task.
    held: TaskTracker,
}

/// Closed from the start, so `wait` resolves whenever it is empty; tokens can
/// still be taken.
fn closed_tracker() -> TaskTracker {
    let tracker = TaskTracker::new();
    tracker.close();
    tracker
}

impl InflightGate {
    fn new(lua: Lua) -> Self {
        Self {
            gc: GcPacer::new(lua, LUA_MEMORY_LIMIT),
            slots: Arc::new(Semaphore::new(MAX_INFLIGHT_TOOLS)),
            held: closed_tracker(),
        }
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        MAX_INFLIGHT_TOOLS - self.slots.available_permits()
    }

    /// Guards are taken on a task's first poll (`acquire`), so one yield
    /// lets just-spawned tasks take their tokens before the barrier looks;
    /// a `drain` queued right behind a spawn cannot slip past it.
    async fn drain(&self) {
        yield_now().await;
        // `wait` also resolves on a wake from a moment the tracker was empty,
        // so a hold dropped and retaken in one poll needs the check again.
        while !self.held.is_empty() {
            self.held.wait().await;
        }
    }

    /// Admission and accounting in one step, on the task's own poll: the
    /// dispatcher can spawn a whole backlog in one go without ever parking,
    /// and the cap still holds because no coroutine is created before its
    /// guard exists.
    async fn acquire(self: &Rc<Self>) -> GateGuard {
        self.admit(Some(DrainHold::new(self))).await
    }

    /// The hold is taken before waiting for a slot. Otherwise held work stuck
    /// behind a cap full of detached slots would let the barrier through.
    async fn admit(self: &Rc<Self>, hold: Option<DrainHold>) -> GateGuard {
        let slot = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .expect(GATE_SLOTS_OPEN);
        GateGuard::new(self, Some(slot), hold)
    }

    /// [`Self::acquire`] for a call the host cannot interrupt yet. A call
    /// still queued here has no [`TaskCell`], so the watchdog and
    /// [`until_abandoned`] have nothing to end. The wait ends itself once
    /// nobody waits for the reply any more.
    async fn acquire_before_abandoned(
        self: &Rc<Self>,
        cancel: &CancelToken,
        deadline: Option<Instant>,
    ) -> Result<GateGuard, &'static str> {
        let lapsed = async {
            match deadline {
                Some(at) => sleep_until(at.into()).await,
                None => pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            guard = self.acquire() => Ok(guard),
            () = cancel.cancelled() => Err(CANCELLED_MSG),
            () = lapsed => Err(HANDLER_TIMEOUT_MSG),
        }
    }
}

thread_local! {
    static SLOT_COVERED: Cell<bool> = const { Cell::new(false) };
}

/// Whether the caller already runs under an in-flight slot.
///
/// A tool call made from there cannot finish before its caller does, and the
/// caller holds its slot, or at least its drain hold, all that time. Charge the
/// child a slot of its own and the gate deadlocks against itself: park as many
/// callers as there are slots and no child is ever admitted, so no caller ever
/// returns. The child rides the caller's slot instead, which also keeps the
/// drain barrier honest, since that hold outlives the whole subtree.
pub(crate) fn under_inflight_slot() -> bool {
    SLOT_COVERED.get()
}

pin_project_lite::pin_project! {
    /// `slot` is `None` when an ancestor holds the slot for this work. The
    /// flag goes up on every poll and back down after, because other tasks on
    /// the same executor run in between and must not inherit the cover.
    struct SlotCovered<F> {
        _slot: Option<GateGuard>,
        #[pin]
        inner: F,
    }
}

impl<F: Future> Future for SlotCovered<F> {
    type Output = F::Output;
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let prev = SLOT_COVERED.replace(true);
        let result = self.project().inner.poll(cx);
        SLOT_COVERED.set(prev);
        result
    }
}

fn covered<F: Future>(slot: Option<GateGuard>, inner: F) -> SlotCovered<F> {
    SlotCovered { _slot: slot, inner }
}

/// Keeps [`InflightGate::drain`] waiting from the moment work queues for a
/// slot until it gives the slot back. A nested call riding its caller's slot
/// takes one of its own, since a detached caller's slot holds none.
enum DrainHold {
    /// Ends with the work.
    Work { _token: TaskTrackerToken },
    /// A nested call's hold ends with the work or with its call's move,
    /// whichever comes first: the work may go on for hours, and it survives
    /// `/reload` anyway.
    UntilMoved { _watcher: AbortOnDropHandle<()> },
}

impl DrainHold {
    fn new(gate: &InflightGate) -> Self {
        Self::Work {
            _token: gate.held.token(),
        }
    }

    /// Runs on the host's `LocalSet`: a nested hold spawns its watcher there.
    fn under(gate: &InflightGate, call: Option<Arc<CallScope>>) -> Self {
        let token = gate.held.token();
        match call {
            None => Self::Work { _token: token },
            Some(call) => Self::UntilMoved {
                _watcher: AbortOnDropHandle::new(spawn_local(async move {
                    call.moved().await;
                    drop(token);
                })),
            },
        }
    }
}

/// `slot` is `None` for hooks, keybind holds and awaited chains
/// ([`run_awaited`]): they hold the barrier but never wait for a slot, so
/// tool calls never queue behind them.
struct GateGuard {
    gate: Rc<InflightGate>,
    _slot: Option<OwnedSemaphorePermit>,
    hold: Option<DrainHold>,
}

impl GateGuard {
    fn new(
        gate: &Rc<InflightGate>,
        slot: Option<OwnedSemaphorePermit>,
        hold: Option<DrainHold>,
    ) -> Self {
        gate.gc.relieve_pressure();
        Self {
            gate: Rc::clone(gate),
            _slot: slot,
            hold,
        }
    }

    fn hold_only(gate: &Rc<InflightGate>) -> Self {
        Self::new(gate, None, Some(DrainHold::new(gate)))
    }
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        self.gate.gc.op_finished();
    }
}

/// Restore items run as spawned tasks, so queue order no longer says when a
/// batch is done: the App sends its `restoring` flag after the items, and the
/// flag may only clear once every in-flight item has finished (it drives the
/// restore spinner). Every session shares the tracker, and a flag clears at
/// the first idle after its waiter starts, so it can also wait out a batch
/// queued right behind it.
fn release_once_restored(restores: &TaskTracker, flag: Arc<AtomicBool>) {
    let release = ClearOnDrop(flag);
    if restores.is_empty() {
        drop(release);
        return;
    }
    let restores = restores.clone();
    spawn_local(async move {
        restores.wait().await;
        drop(release);
    });
}

/// Also clears the flag when the Lua thread goes down with a waiter still
/// parked, so a dead dispatcher can't strand the spinner.
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

pub(crate) struct PendingAsyncTask {
    pub work_fn: RegistryKey,
    pub cancel: CancelToken,
    pub deadline: Option<Instant>,
    pub live_ctx: Option<LiveCtx>,
    pub owner: Option<Arc<BufsClaim>>,
    pub lineage: Lineage,
    /// The [`Ceiling`] up where the task was queued, which it runs under.
    pub ceiling: Option<Ceiling>,
    pub lifetime: TaskLifetime,
}

/// Who ends a queued task, and so whether [`drain_barrier`] waits for it.
pub(crate) enum TaskLifetime {
    /// A `maki.async.run`.
    Held,
    /// A `maki.async.run` queued under a spawn, or under a timer that fired
    /// without a [`DrainHold`]. It still counts against the cap, but the
    /// barrier does not wait for it either. A spawned loop that queues a run
    /// every tick would otherwise block every load forever.
    Detached,
    /// A `maki.async.spawn`.
    Spawned(SpawnedTask),
}

/// One `maki.async.spawn` task's row in [`SpawnedTasks`], and its Lua handle.
#[derive(Clone)]
pub(crate) struct SpawnedTask {
    plugin: Arc<str>,
    slot: CancelSlot,
}

impl SpawnedTask {
    pub(crate) fn cancel(&self, lua: &Lua) {
        if let Some(spawned) = lua.app_data_ref::<SpawnedTasks>() {
            spawned.0.retire(&self.plugin, self.slot);
        }
    }
}

/// Shared ownership of a task's `bufs`: the scope holds one clone, each
/// queued `maki.async.run` task holds one, so the `Arc` strong count is the
/// single source of truth for liveness. Dropping the last clone clears the
/// store, breaking Lua GC watcher/click cycles. Root buf is resolved lazily
/// because it may not exist at enqueue time.
pub(crate) struct BufsClaim(TaskHandle);

impl BufsClaim {
    fn root_buf(&self) -> Option<Arc<SharedBuf>> {
        resolve_root_buf(&self.0)
    }
}

impl Drop for BufsClaim {
    fn drop(&mut self) {
        lock_cell(&self.0).bufs.clear();
    }
}

/// Channel of `maki.async.run` tasks. The dispatcher recvs the `rx` side as
/// one arm of its biased select, so a send wakes the loop even while the
/// enqueuing coroutine stays parked.
pub(crate) struct SpawnQueue {
    tx: UnboundedSender<PendingAsyncTask>,
    rx: QueueRx<PendingAsyncTask>,
}

impl SpawnQueue {
    fn new() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx: QueueRx::new(rx),
        }
    }
}

/// A queue's receiving end, kept next to its sender until the dispatcher
/// takes it, so the queue has exactly one reader.
pub(crate) struct QueueRx<T>(RefCell<Option<UnboundedReceiver<T>>>);

impl<T> QueueRx<T> {
    fn new(rx: UnboundedReceiver<T>) -> Self {
        Self(RefCell::new(Some(rx)))
    }

    fn take(&self) -> UnboundedReceiver<T> {
        self.0.take().expect(QUEUE_RX_TAKEN)
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&self) -> Option<T> {
        self.0.borrow_mut().as_mut()?.try_recv().ok()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.0.borrow().as_ref().expect(QUEUE_RX_TAKEN).is_empty()
    }
}

/// Fire-and-forget callback queued from Lua. Runs on the Lua thread's
/// executor after `delay`, outside any TaskScope: no cancel token, no
/// script deadline. Meant for UI intent that must outlive the caller
/// (a toast dismissing itself, a debounced repaint).
///
/// `cancel` is what the `Timer` handed back to Lua cancels, and a child of the
/// plugin's token, so [`DeferQueue::cancel_plugin`] cancels it on unload.
pub(crate) struct DeferredCallback {
    pub func: RegistryKey,
    pub delay: Duration,
    pub plugin: Arc<str>,
    pub cancel: CancellationToken,
    /// The [`Ceiling`] up where the timer was set, which the callback runs
    /// under.
    pub ceiling: Option<Ceiling>,
}

pub(crate) struct DeferQueue {
    tx: UnboundedSender<DeferredCallback>,
    pub(crate) rx: QueueRx<DeferredCallback>,
    /// The parent of every timer a plugin set. A sleeping timer holds no
    /// [`GateGuard`], so [`drain_barrier`] walks straight past it and a reload
    /// would leave the callback to wake up against a torn down env. Cancelling
    /// the doomed plugin's token in [`LuaRuntime::clear_plugin`] closes that
    /// window: whatever is left is either cancelled or already gated. Only a
    /// callback that fired without a [`DrainHold`] may still finish after its
    /// plugin is gone.
    plugins: RefCell<HashMap<Arc<str>, CancellationToken>>,
}

/// A spawned task holds no [`GateGuard`], so [`drain_barrier`] never waits
/// for it. [`LuaRuntime::clear_plugin`] cancels it here instead.
///
/// That cancel leaves a mark on the plugin until its next load. Plugin code
/// can still run on the way out, like an `on_cancel` hook or a queued job
/// callback, and the mark stops it from spawning a task nothing would end.
#[derive(Default)]
pub(crate) struct SpawnedTasks(CancelMap<Arc<str>>);

impl DeferQueue {
    pub(crate) fn new() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx: QueueRx::new(rx),
            plugins: RefCell::default(),
        }
    }

    /// The token of a new timer of {plugin}, cancelled along with the plugin.
    pub(crate) fn timer_token(&self, plugin: &Arc<str>) -> CancellationToken {
        self.plugins
            .borrow_mut()
            .entry(Arc::clone(plugin))
            .or_default()
            .child_token()
    }

    pub(crate) fn push(&self, cb: DeferredCallback) -> Result<(), DeferredCallback> {
        self.tx.send(cb).map_err(|e| e.0)
    }

    /// The parent stays, so a timer the plugin sets on its way out is born
    /// cancelled too, until [`Self::revive`] at its next load.
    fn cancel_plugin(&self, plugin: &str) {
        let parent = self
            .plugins
            .borrow_mut()
            .entry(plugin.into())
            .or_default()
            .clone();
        parent.cancel();
    }

    /// A plugin that loads again needs a fresh parent, or every timer it sets
    /// would be born cancelled.
    fn revive(&self, plugin: &str) {
        let mut plugins = self.plugins.borrow_mut();
        if plugins
            .get(plugin)
            .is_some_and(CancellationToken::is_cancelled)
        {
            plugins.remove(plugin);
        }
    }
}

/// Resolves once the task's live deadline passes, following it as it moves.
async fn deadline_lapsed(handle: &TaskHandle) {
    loop {
        // Arm before reading: a `ctx:set_deadline` or a move landing between
        // the two wakes us instead of leaving us armed on the stale deadline.
        // A call that already moved has no deadline to re-arm on, so only an
        // unmoved one is waited for. Scoped so the guard never outlives an
        // await.
        let (changed, unmoved, deadline) = {
            let cell = lock_cell(handle);
            (
                cell.deadline_change(),
                cell.call.clone().filter(|call| call.home().is_none()),
                cell.live_deadline(),
            )
        };
        let rearmed = async {
            tokio::select! {
                biased;
                () = changed => {}
                () = async {
                    match unmoved {
                        Some(call) => call.moved().await,
                        None => pending().await,
                    }
                } => {}
            }
        };
        match deadline {
            Some(dl) if dl <= Instant::now() => break,
            Some(dl) => _ = timeout_at(dl.into(), rearmed).await,
            None => rearmed.await,
        }
    }
}

/// Ends `fut` once nobody waits for its reply any more: at `deadline`, or
/// [`CANCEL_ABANDON_AFTER`] past a cancel, answering with why. The watchdog
/// cannot do this on its own, because a task parked in an await runs no Lua
/// to interrupt and renews its grace at every yield. `or`, not `race`: a
/// handler that finished in the same slice deserves to have its result
/// reported, even one whose deadline had already lapsed when it started.
/// A call moved to the background has nobody waiting on a deadline, see
/// [`TaskCell::live_deadline`].
async fn until_abandoned<T>(
    fut: impl Future<Output = T>,
    handle: &TaskHandle,
) -> Result<T, &'static str> {
    let cancel = lock_cell(handle).cancel.clone();
    let timed_out = deadline_lapsed(handle);
    let cancelled = async {
        cancel.cancelled().await;
        sleep(CANCEL_ABANDON_AFTER).await;
    };
    tokio::select! {
        biased;
        out = fut => Ok(out),
        () = timed_out => Err(HANDLER_TIMEOUT_MSG),
        () = cancelled => Err(CANCELLED_MSG),
    }
}

async fn run_work_fn(
    lua: &Lua,
    work_fn: &RegistryKey,
    handle: &TaskHandle,
) -> Result<LuaValue, mlua::Error> {
    let func: Function = lua.registry_value(work_fn)?;
    until_abandoned(func.call_async::<LuaValue>(()), handle)
        .await
        .unwrap_or_else(|msg| Err(mlua::Error::runtime(msg)))
}

/// Fire a `maki.defer_fn` callback: sleep, then run the Function once.
///
/// The detached scope gives the callback a task of its own, outliving the
/// one that scheduled it, and pumps job events so a `maki.system` started in
/// the callback still gets its `on_stdout` and `on_exit`.
///
/// The gate guard comes after the sleep: pending timers should pile up
/// cheaply, but the bodies compete for the `MAX_INFLIGHT_TOOLS` budget so
/// `for i=1,10000 do maki.defer_fn(f, 0) end` can't run 10k coroutines at
/// once. Errors are logged and dropped, nobody is awaiting a result.
///
/// `holds` is read when the timer fires and says whether the drain barrier
/// waits for the callback. The UI comes up only after the last plugin loaded,
/// so a callback that asks it something earlier must not hold. The next load
/// would wait for the callback, and the callback for a UI that never comes.
fn spawn_deferred_callback(
    lua: &Lua,
    gate: &Rc<InflightGate>,
    holds: &Arc<AtomicBool>,
    cb: DeferredCallback,
) -> LocalJoinHandle<()> {
    let lua = lua.clone();
    let gate = Rc::clone(gate);
    let holds = Arc::clone(holds);
    spawn_local(async move {
        // Biased, so a stop that lands as the gate opens still wins. Once the
        // guard is taken, neither a stop nor a `clear_plugin` reaches the
        // callback any more.
        let fired = tokio::select! {
            biased;
            () = cb.cancel.cancelled() => None,
            guard = async {
                sleep(cb.delay).await;
                let hold = holds.load(Ordering::Relaxed).then(|| DrainHold::new(&gate));
                gate.admit(hold).await
            } => Some(guard),
        };
        let Some(guard) = fired else {
            let _ = lua.remove_registry_value(cb.func);
            return;
        };
        let run = async {
            let func: Function = lua.registry_value(&cb.func)?;
            func.call_async::<()>(()).await
        };
        let run = Narrowed::under(&lua, cb.ceiling.clone(), run);
        let scope = TaskScope::detached(&lua);
        lock_cell(scope.handle()).detached = guard.hold.is_none();
        if let Err(e) = run_scoped(&lua, scope, run).await {
            tracing::warn!(plugin = %cb.plugin, error = %strip_traceback(&e), "defer_fn callback failed");
        }
        let _ = lua.remove_registry_value(cb.func);
    })
}

/// Runs a keybind callback. The host consumed the key to get here, and the key
/// is spent whatever the handler does with it.
///
/// The return value is not read, and a handler that raises is logged and
/// nothing more. Replaying a key because a plugin has a bug is strictly worse
/// than dropping it: seconds later the UI is not the one the user pressed it
/// against, and a `<CR>` landing on the permission prompt that opened in the
/// meantime approves its default answer. Fall-through is the host's decision,
/// taken on the UI thread before any of this runs.
///
/// Every way out ends in [`report_keybind_done`], because the UI holds the keys
/// typed after this one until it hears back. It lets them go after a second
/// anyway, so a report lost to a dying host only costs that second.
///
/// `ev.fallback()` is spent once the handler returns. The UI would ignore a
/// late one anyway, because it only runs the fallback of the key it is still
/// holding for, but the plugin deserves to hear that it did nothing.
///
/// The handler and its drain-barrier slot are two tasks, because they live
/// for different times. A [`GateGuard`] goes with the keystroke, the way
/// [`run_host_hook`] takes one, so a `/reload` waiting on [`drain_barrier`]
/// cannot land in the middle of a handler. But a key that opens a float and
/// loops on `win:recv()` runs for as long as the user keeps it up, and a
/// picker left open would then hold up the barrier with it. So the guard goes
/// after [`KEYBIND_GATE_HOLD`] even if the handler is still running, which is
/// also why a command handler takes no guard at all.
fn spawn_keybind_callback(lua: &Lua, gate: &Rc<InflightGate>, mut ticket: KeybindTicket) {
    let (id, key) = (ticket.id(), ticket.key());
    let caller = ticket.caller().cloned();
    let plugin = Arc::clone(ticket.plugin());
    if !ticket.plugin_live() {
        tracing::warn!(key = %key.notation(), ticket = id, plugin = %plugin, "keybind key dropped: plugin unloaded");
        report_keybind_done(lua, id, caller);
        return;
    }
    let spent = Arc::new(AtomicBool::new(false));
    let call = lua
        .registry_value::<Function>(ticket.callback())
        .and_then(|func| Ok((func, keybind_event(lua, &mut ticket, Arc::clone(&spent))?)));
    let (func, ev) = match call {
        Ok(call) => call,
        Err(e) => {
            tracing::warn!(key = %key.notation(), ticket = id, plugin = %plugin, error = %e, "keybind key dropped: callback unreachable");
            report_keybind_done(lua, id, caller);
            return;
        }
    };
    // Dropped when the handler returns, which is how the task below learns it
    // may hand the slot back before the hold lapses.
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let handler_lua = lua.clone();
    let handler_plugin = Arc::clone(&plugin);
    spawn_local(async move {
        let _done = done_tx;
        let lineage = Lineage::of_command(0, caller.as_ref());
        let run = func.call_async::<LuaValue>(ev);
        if let Err(e) = run_command_under(&handler_lua, lineage, run).await {
            tracing::warn!(key = %key.notation(), ticket = id, plugin = %handler_plugin, error = %strip_traceback(&e), "keybind callback failed, key spent");
        }
        spent.store(true, Ordering::Release);
        report_keybind_done(&handler_lua, id, caller);
    });
    let gate = Rc::clone(gate);
    spawn_local(async move {
        let _guard = GateGuard::hold_only(&gate);
        if timeout(KEYBIND_GATE_HOLD, done_rx).await.is_err() {
            tracing::warn!(key = %key.notation(), ticket = id, plugin = %plugin, "keybind handler outlived its drain-barrier slot");
        }
    });
}

/// A key that came by a session host brings no chat input, so it is read from the UI of
/// this process as the handler starts. One that is not here, or that shows another session,
/// leaves `ev.input` nil.
async fn with_input_of_this_process(lua: &Lua, ticket: KeybindTicket) -> KeybindTicket {
    let session = ticket.caller().map(|caller| caller.session.to_string());
    let ui = host_ui(lua);
    let read = ui_roundtrip(ui.as_ref(), |reply_tx| UiAction::Input {
        req: InputRequest::Read,
        reply_tx,
    });
    let input = read.await.ok().and_then(Result::ok);
    let input = input.and_then(|input| serde_json::from_value::<InputSnapshot>(input).ok());
    match input.filter(|input| Some(&input.session_id) == session.as_ref()) {
        Some(input) => ticket.with_input(input),
        None => ticket,
    }
}

/// The `ev` a keybind handler is called with.
///
/// `ev.input` is built on first read, since a handler bound to every
/// printable key mostly never reads it, and the text can be long. It and
/// `ev.text` are left out for a plugin that may not read the session.
///
/// `fallback` only asks. The UI runs it as the host's own handling of the key
/// it holds the later keys for, so it lands after every `maki.ui.*` call the
/// handler made before it and before any key typed after this one.
fn keybind_event(
    lua: &Lua,
    ticket: &mut KeybindTicket,
    spent: Arc<AtomicBool>,
) -> mlua::Result<Table> {
    let ev = lua.create_table()?;
    ev.set("key", ticket.key().notation())?;
    let input = ticket.take_input();
    let caller = ticket.caller().cloned();
    if let Some(caller) = &caller {
        ev.set("session_id", caller.session.to_string())?;
    } else if let Some(input) = &input {
        ev.set("session_id", input.session_id.as_str())?;
    }
    let reads_session = ticket.grants().now(lua).is_allowed(Permission::SessionRead);
    if reads_session && let Some(input) = input {
        let read_input = lua.create_function(move |lua, (ev, key): (Table, LuaValue)| {
            if !key.as_string().is_some_and(|key| key == EV_INPUT) {
                return Ok(LuaValue::Nil);
            }
            let table = input.to_lua(lua)?;
            ev.raw_set(EV_INPUT, &table)?;
            Ok(LuaValue::Table(table))
        })?;
        let meta = lua.create_table()?;
        meta.set("__index", read_input)?;
        ev.set_metatable(Some(meta))?;
    }
    if reads_session && let Some(text) = ticket.text() {
        ev.set("text", text)?;
    }
    let id = ticket.id();
    let fallback = lua.create_function(move |lua, ()| -> mlua::Result<Pair<bool>> {
        if spent.swap(true, Ordering::AcqRel) {
            return Ok(err_pair(FALLBACK_SPENT_ERR));
        }
        let fallback = match &caller {
            Some(caller) => command_over(caller, false),
            None => UiAction::KeybindFallback(id),
        };
        host_ui_send(lua, fallback);
        Ok((Some(true), None))
    })?;
    ev.set("fallback", fallback)?;
    Ok(ev)
}

/// Whoever handed over {ticket}, the UI or the client of a session host that
/// {caller} names, lets the keys typed after it go once this arrives, so it has
/// to come after everything the handler did. It does for free: it shares the
/// channel with every `maki.ui.*` call, `input_edit` waits for its answer,
/// and `set_mode` is in place the moment it returns.
fn report_keybind_done(lua: &Lua, ticket: u64, caller: Option<CommandCaller>) {
    match caller {
        Some(_) => report_command_done(lua, caller),
        None => host_ui_send(lua, UiAction::KeybindDone(ticket)),
    }
}

fn spawn_async_task(lua: &Lua, gate: &Rc<InflightGate>, task: PendingAsyncTask) {
    if task.cancel.is_cancelled() {
        tracing::debug!(
            tool_id = task.live_ctx.as_ref().map(|l| l.tool_use_id.as_str()),
            "async.run: cancelled before spawn"
        );
        lua.remove_registry_value(task.work_fn).ok();
        return;
    }
    let detached = match &task.lifetime {
        TaskLifetime::Held => false,
        TaskLifetime::Detached => true,
        TaskLifetime::Spawned(spawned) => {
            return spawn_plugin_task(lua, spawned.clone(), task);
        }
    };

    let lua = lua.clone();
    let g = Rc::clone(gate);
    // Taken before the first poll, so [`drain_barrier`] counts a task from the
    // moment it starts it.
    let hold = (!detached).then(|| DrainHold::new(gate));

    spawn_local(async move {
        let slot = Some(g.admit(hold).await);

        let mut cell = TaskCell::new(task.cancel.clone(), task.deadline, task.live_ctx.clone());
        cell.lineage = task.lineage.clone();
        cell.detached = detached;
        let scope = TaskScope::new(&lua, cell);
        let handle = Arc::clone(scope.handle());
        let run = run_work_fn(&lua, &task.work_fn, &handle);
        let result = covered(
            slot,
            scope.scope_future(Narrowed::under(&lua, task.ceiling.clone(), run)),
        )
        .await;
        if let Err(e) = &result {
            let tool_id = task.live_ctx.as_ref().map(|l| l.tool_use_id.as_str());
            tracing::debug!(error = %e, tool_id, "async.run: task failed");
        }

        if let Some(ref live) = task.live_ctx
            && let Some(buf) = task.owner.as_ref().and_then(|c| c.root_buf())
        {
            send_render_event(
                &live.event_tx,
                &live.tool_use_id,
                "async_snapshot",
                maki_agent::AgentEvent::ToolSnapshot {
                    id: live.tool_use_id.clone(),
                    snapshot: buf.take(),
                    theme_gen: None,
                },
            );
        }

        drop(scope);
        lua.remove_registry_value(task.work_fn).ok();
    });
}

fn spawn_failed_message(plugin: &str, error: &str) -> String {
    format!("plugin {plugin}: spawned task failed: {error}")
}

/// A spawn takes no inflight slot. It can live as long as its plugin, and a
/// slot would keep every load and unload stuck behind [`drain_barrier`].
///
/// The cancel goes first in the race, so once it fires the body never
/// resumes. A cancelled task reports nothing, since the error it may die
/// with is just the cancel.
fn spawn_plugin_task(lua: &Lua, spawned: SpawnedTask, task: PendingAsyncTask) {
    let lua = lua.clone();
    spawn_local(async move {
        let mut cell = TaskCell::new(task.cancel.clone(), None, None);
        cell.lineage = task.lineage.clone();
        cell.detached = true;
        let scope = TaskScope::new(&lua, cell);
        // On cancel, `call_async` drops the Rust future the task is parked in
        // right away. An `into_async` thread would keep it alive until the next
        // GC, and a cut `conn:write` must close its conn now, not then.
        let run = async {
            let func: Function = lua.registry_value(&task.work_fn)?;
            func.call_async::<()>(()).await
        };
        let run = Narrowed::under(&lua, task.ceiling.clone(), run);
        let result = run_scoped(&lua, scope, async {
            tokio::select! {
                biased;
                () = task.cancel.cancelled() => Ok(()),
                result = run => result,
            }
        })
        .await;
        if let Err(e) = result
            && !task.cancel.is_cancelled()
        {
            let error = strip_traceback(&e);
            let plugin = &spawned.plugin;
            tracing::warn!(plugin = %plugin, error = %error, "maki.async.spawn task failed");
            // The watchdog already flashed this one when it stopped the loop.
            if !error.contains(&stuck_message(plugin)) {
                host_flash(&lua, spawn_failed_message(plugin, &error));
            }
        }
        spawned.cancel(&lua);
        lua.remove_registry_value(task.work_fn).ok();
    });
}

/// Barrier for load/clear ops: waits until no held work is running or queued.
///
/// The dispatcher is stuck in here meanwhile, so this has to start what gets
/// queued. Held work may be waiting for that very task or timer, and would
/// never end without it.
///
/// Queued tasks go before the drain check, because work can queue a held task
/// and end right after. Detached and spawned ones are started but not waited
/// for, see [`TaskLifetime::Detached`].
///
/// Timer callbacks started here never hold, or a few that keep setting
/// themselves again could block the barrier forever.
async fn drain_barrier(
    lua: &Lua,
    gate: &Rc<InflightGate>,
    spawn_rx: &mut UnboundedReceiver<PendingAsyncTask>,
    defer_rx: &mut UnboundedReceiver<DeferredCallback>,
) {
    let never_holds = Arc::new(AtomicBool::new(false));
    let mut drained = pin!(gate.drain());
    loop {
        tokio::select! {
            biased;
            Some(task) = spawn_rx.recv() => spawn_async_task(lua, gate, task),
            () = &mut drained => return,
            Some(cb) = defer_rx.recv() => {
                spawn_deferred_callback(lua, gate, &never_holds, cb);
            }
        }
    }
}

struct ToolKeys {
    schema: &'static ParamSchema,
    handler: RegistryKey,
    header: Option<RegistryKey>,
    restore: Option<RegistryKey>,
    start: Option<RegistryKey>,
    permission_scopes: Option<RegistryKey>,
    describe: Option<RegistryKey>,
}

impl ToolKeys {
    fn release(self, lua: &Lua, plugin: &str) {
        let Self {
            schema: _,
            handler,
            header,
            restore,
            start,
            permission_scopes,
            describe,
        } = self;
        let keys = [
            ("handler", Some(handler)),
            ("header", header),
            ("restore", restore),
            ("start", start),
            ("permission_scopes", permission_scopes),
            ("describe", describe),
        ];
        for (slot, key) in keys {
            if let Some(key) = key
                && let Err(e) = lua.remove_registry_value(key)
            {
                tracing::warn!(plugin, slot, error = %e, "failed to drop lua tool key");
            }
        }
    }
}

struct PluginOwner {
    tools: HashMap<Arc<str>, ToolKeys>,
    revision_guard: Option<Arc<maki_pack::lock::Lock>>,
    /// What this load granted the plugin. Kept past the load so a slot layer
    /// can be weighed against the authority of each call it filters.
    permissions: PluginPermissions,
}

type PluginMap = Rc<RefCell<HashMap<Arc<str>, PluginOwner>>>;

struct LuaRuntime {
    /// Held for its Drop (joins the poker thread). Declared before `lua`, so
    /// the thread's `Lua` clone is gone when `lua` drops and the VM closes on
    /// the Lua thread, inside the runtime.
    _watchdog: Watchdog,
    lua: Lua,
    pending: PendingTools,
    plugin_rules: Arc<PluginRuleStore>,
    plugins: PluginMap,
    live_tasks: LiveTasks,
    warm_tools: WarmTools,
    restoring: Restoring,
    registry: Arc<ToolRegistry>,
    tx: UnboundedSender<Request>,
    shutdown: Arc<AtomicBool>,
    bundled: BundledModules,
    codegen_queue: CodegenQueue,
    ui_action_tx: Option<UnboundedSender<UiAction>>,
}

impl LuaRuntime {
    #[allow(clippy::too_many_arguments)]
    fn new(
        registry: Arc<ToolRegistry>,
        tx: UnboundedSender<Request>,
        shutdown: Arc<AtomicBool>,
        ui_action_tx: Option<UnboundedSender<UiAction>>,
        command_writer: LuaCommandWriter,
        keymap_writer: KeymapWriter,
        hint_writer: HintWriter,
        jit: bool,
        plugin_rules: Arc<PluginRuleStore>,
        layered: Arc<LayeredTools>,
    ) -> Result<Self, PluginError> {
        let lua = Lua::new();
        let jit = jit && unsafe { ffi::luau_codegen_supported() != 0 };
        let compiler = install_compiler(&lua, jit);
        lua.set_memory_limit(LUA_MEMORY_LIMIT)
            .map_err(|e| PluginError::Lua {
                plugin: "<init>".to_owned(),
                source: e,
            })?;
        let pending: PendingTools = Arc::new(Mutex::new(Vec::new()));

        let watchdog = Watchdog::spawn(&lua, Arc::clone(&shutdown));

        let globals = lua.globals();
        for name in &["require", "io", "package"] {
            globals
                .set(*name, LuaValue::Nil)
                .map_err(|e| PluginError::Lua {
                    plugin: "<init>".to_owned(),
                    source: e,
                })?;
        }
        drop(globals);
        lua.sandbox(true).map_err(|e| PluginError::Lua {
            plugin: "<init>".to_owned(),
            source: e,
        })?;

        lua.set_app_data(CommandHandlerMap::new());
        lua.set_app_data(JobStore::new(Some(EventHandle::from_tx(tx.clone()))));
        lua.set_app_data(SpawnQueue::new());
        lua.set_app_data(DeferQueue::new());
        lua.set_app_data(SpawnedTasks::default());
        lua.set_app_data(crate::api::top::NotifyHandler::default());
        lua.set_app_data(PluginEnvs::default());
        lua.set_app_data(HostUi(ui_action_tx.clone()));
        lua.set_app_data(command_writer);
        lua.set_app_data(PromptHintCallbacks::default());
        lua.set_app_data(PluginOptionSpecs::default());
        lua.set_app_data(crate::api::pack::PackDeclarations::default());
        lua.set_app_data(AutocmdStore::default());
        lua.set_app_data(SlotStore::new(Arc::clone(&layered)));
        registry.set_hook(crate::hook::SlotHook {
            tx: tx.clone(),
            layered: Arc::clone(&layered),
        });
        registry.set_agent_hook(crate::hook::SlotHook {
            tx: tx.clone(),
            layered,
        });
        lua.set_app_data(KeymapStore::new());
        lua.set_app_data(ActionStore::default());
        lua.set_app_data(keymap_writer);
        lua.set_app_data(HintStore::default());
        lua.set_app_data(WinStore::default());
        lua.set_app_data(hint_writer);
        lua.set_app_data(PlanRowHandlers::default());
        lua.set_app_data(Arc::clone(&registry));
        language::install(&lua);

        let plugins: PluginMap = Rc::new(RefCell::new(HashMap::new()));
        // The thread-locals outlive `self`. A strong `Lua` in them would close
        // the VM during thread-local destruction, outside the tokio runtime.
        {
            let lua = lua.weak();
            let plugins = Rc::clone(&plugins);
            crate::api::tool::set_local_describe(move |plugin, tool, dctx| {
                lua.try_upgrade()
                    .and_then(|lua| run_describe(&lua, &plugins, plugin, tool, dctx))
            });
        }
        {
            let lua = lua.weak();
            let plugins = Rc::clone(&plugins);
            crate::api::slot::set_layer_delegation(move |layer, cost, slot| {
                lua.try_upgrade()
                    .is_some_and(|lua| layer_delegation(&lua, &plugins, cost)(layer, slot))
            });
        }
        {
            let lua = lua.weak();
            let plugins = Rc::clone(&plugins);
            crate::api::tool::set_local_tool_handles(move |tool| {
                let lua = lua.try_upgrade()?;
                let plugins = plugins.borrow();
                let tk = plugins.values().find_map(|owner| owner.tools.get(tool))?;
                let to_fn = |key: Option<&RegistryKey>| {
                    key.and_then(|k| lua.registry_value::<Function>(k).ok())
                };
                Some((to_fn(tk.header.as_ref()), to_fn(tk.restore.as_ref())))
            });
        }

        let live_tasks: LiveTasks = Rc::default();
        Ok(Self {
            _watchdog: watchdog,
            lua,
            pending,
            plugin_rules,
            plugins,
            live_tasks,
            warm_tools: Rc::new(RefCell::new(VecDeque::new())),
            restoring: Rc::default(),
            registry,
            tx,
            shutdown,
            bundled: BundledModules {
                compiler,
                bytecode: Arc::default(),
            },
            codegen_queue: jit.then(Arc::default),
            ui_action_tx,
        })
    }

    /// Returns false when there is nothing left to compile, so the caller can
    /// stop polling.
    fn codegen_step(&self) -> bool {
        let Some(queue) = self.codegen_queue.as_ref() else {
            return false;
        };
        let Some(func) = queue.lock().expect("codegen queue").pop() else {
            return false;
        };
        let compiled = unsafe {
            self.lua
                .exec_raw::<()>(func, |state| ffi::luau_codegen_compile(state, -1))
        };
        if let Err(e) = compiled {
            tracing::debug!(error = %e, "native codegen failed");
        }
        true
    }

    fn drop_plugin_keys(&mut self, name: &str) -> Option<Arc<maki_pack::lock::Lock>> {
        self.warm_tools.borrow_mut().clear();
        with_jobs(&self.lua, |store| {
            store.kill_owner(&self.lua, &JobOwner::Plugin(Arc::from(name)));
            store.detach_plugin_callbacks(&self.lua, name);
        });
        BackgroundTasks::of(&self.lua).end_plugin(name);
        if let Some(mut store) = self.lua.app_data_mut::<PluginOptionSpecs>() {
            store.remove(name);
        }
        if let Some(mut store) = self.lua.app_data_mut::<AutocmdStore>() {
            store.clear_plugin(name);
        }
        if let Some(mut store) = self.lua.app_data_mut::<SlotStore>() {
            store.clear_plugin(name);
        }
        // A row stays on screen with the layer that drew it gone, but its
        // handler captured the permissions the user just revoked.
        clear_plugin_rows(&self.lua, name);
        clear_plugin_actions(&self.lua, name);
        release_mode(&self.lua, name);
        release_cursor(&self.lua, name);
        let mut revision_guard = None;
        if let Some(owner) = self.plugins.borrow_mut().remove(name) {
            unload_ui(&self.lua, name);
            revision_guard = owner.revision_guard;
            for tk in owner.tools.into_values() {
                tk.release(&self.lua, name);
            }
        }
        if let Some(mut cmd_map) = self.lua.app_data_mut::<CommandHandlerMap>()
            && let Some(cmds) = cmd_map.remove(name)
        {
            for (_, entry) in cmds {
                if let Err(e) = self.lua.remove_registry_value(entry.handler) {
                    tracing::warn!(plugin = name, error = %e, "failed to drop command handler key");
                }
            }
            drop(cmd_map);
            if let (Some(map), Some(writer)) = (
                self.lua.app_data_ref::<CommandHandlerMap>(),
                self.lua.app_data_ref::<LuaCommandWriter>(),
            ) {
                publish_command_snapshot(&map, &writer);
            }
        }
        if let Some(mut hints) = self.lua.app_data_mut::<PromptHintCallbacks>()
            && let Some(regs) = hints.remove(name)
        {
            for reg in regs {
                if let HintContent::Callback(key) = reg.content
                    && let Err(e) = self.lua.remove_registry_value(key)
                {
                    tracing::warn!(plugin = name, error = %e, "failed to drop prompt hint key");
                }
            }
        }
        revision_guard
    }

    /// Calls a hint's content function with `{ session_id = ... }` naming the
    /// session whose prompt is being built, or nil when there is none:
    /// `maki.session.current()` names the focused tab, and background
    /// sessions build prompts too.
    async fn run_hint_callback(
        lua: &Lua,
        plugin: &str,
        func: Function,
        session: Option<&str>,
    ) -> Option<String> {
        let ctx = match session {
            Some(id) => {
                let table = lua.create_table().ok()?;
                table.set("session_id", id).ok()?;
                LuaValue::Table(table)
            }
            None => LuaValue::Nil,
        };
        let deadline = Some(Instant::now() + PROMPT_HINT_LIMIT);
        let call = func.call_async::<LuaValue>(ctx);
        let result = run_abandonable(lua, CancelToken::none(), deadline, call)
            .await
            .unwrap_or_else(|msg| Err(mlua::Error::runtime(msg)));
        match result {
            Ok(LuaValue::String(s)) => Some(s.to_string_lossy()),
            Ok(LuaValue::Nil) => None,
            Ok(_) => {
                tracing::warn!(plugin, "prompt hint callback returned non-string");
                None
            }
            Err(e) => {
                tracing::warn!(plugin, error = %e, "prompt hint callback failed");
                None
            }
        }
    }

    async fn collect_prompt_slots(lua: &Lua, session: Option<&str>) -> ResolvedPrompts {
        struct Pending {
            plugin: Arc<str>,
            prompts: Vec<PromptId>,
            explicit: bool,
            target: PromptTarget,
            content: PendingContent,
        }
        enum PendingContent {
            Static(String),
            Callback(Function),
        }

        let pending: Vec<Pending> = {
            let Some(map) = lua.app_data_ref::<PromptHintCallbacks>() else {
                return ResolvedPrompts::default();
            };
            map.iter()
                .flat_map(|(plugin, regs)| {
                    regs.iter().filter_map(move |r| {
                        let content = match &r.content {
                            HintContent::Static(s) => PendingContent::Static(s.clone()),
                            HintContent::Callback(key) => match lua.registry_value(key) {
                                Ok(func) => PendingContent::Callback(func),
                                Err(e) => {
                                    tracing::warn!(plugin = %plugin, error = %e, "failed to read prompt hint callback");
                                    return None;
                                }
                            },
                        };
                        Some(Pending {
                            plugin: Arc::clone(plugin),
                            prompts: r.prompts.clone(),
                            explicit: r.explicit,
                            target: r.target,
                            content,
                        })
                    })
                })
                .collect()
        };

        let mut slots = ResolvedPrompts::default();
        for item in &pending {
            if item.target == PromptTarget::Template
                && let PendingContent::Static(content) = &item.content
            {
                for &pid in &item.prompts {
                    slots.set_template(pid, content.clone());
                }
            }
        }
        for item in pending {
            let slot = match item.target {
                PromptTarget::Slot(slot) | PromptTarget::Section(slot) => slot,
                PromptTarget::Template => continue,
            };
            let content = match item.content {
                PendingContent::Static(s) => Some(s),
                PendingContent::Callback(func) => {
                    Self::run_hint_callback(lua, &item.plugin, func, session).await
                }
            };
            let Some(content) = content else { continue };
            for pid in item.prompts {
                if !slots.has_slot(pid, slot) {
                    if item.explicit {
                        tracing::warn!(
                            plugin = %item.plugin,
                            slot = ?slot,
                            prompt = ?pid,
                            "prompt hint targets a prompt that has no such slot; ignoring"
                        );
                    }
                    continue;
                }
                if matches!(item.target, PromptTarget::Section(_)) {
                    slots.set_section(pid, slot, content.clone());
                } else {
                    slots.insert(
                        pid,
                        slot,
                        SlotEntry {
                            plugin: Arc::clone(&item.plugin),
                            content: content.clone(),
                        },
                    );
                }
            }
        }
        slots
    }

    fn drain_pending(&self) -> Vec<PendingTool> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    fn discard_pending(&mut self, tools: Vec<PendingTool>) {
        for key in tools.into_iter().flat_map(PendingTool::registry_keys) {
            if let Err(e) = self.lua.remove_registry_value(key) {
                tracing::warn!(error = %e, "failed to drop lua registry key on rollback");
            }
        }
    }

    fn build_env(
        &self,
        maki: mlua::Table,
        require_root: Option<RequireRoot>,
        bundled_dirs: Arc<[&'static BundledPlugin]>,
        layout: ModuleLayout,
    ) -> Result<mlua::Table, mlua::Error> {
        let env = self.lua.create_table()?;
        env.set("maki", maki)?;

        env.set(
            "require",
            self.create_require_fn(&env, require_root, bundled_dirs, layout)?,
        )?;

        let meta = self.lua.create_table()?;
        meta.set("__index", self.lua.globals())?;
        env.set_metatable(Some(meta))?;
        env.set_safeenv(true);
        Ok(env)
    }

    /// Bundled dirs back up the plugin's own files, so plugins can
    /// `require()` shared modules (like `maki.truncate`).
    fn create_require_fn(
        &self,
        env: &mlua::Table,
        require_root: Option<RequireRoot>,
        bundled_dirs: Arc<[&'static BundledPlugin]>,
        layout: ModuleLayout,
    ) -> Result<Function, mlua::Error> {
        let loader = Arc::new(ModuleLoader {
            bundled: self.bundled.clone(),
            bundled_dirs,
            require_root,
            layout,
            module_chunks: Mutex::default(),
            env: env.clone(),
            codegen: self.codegen_queue.clone(),
            loaded: self.lua.create_table()?,
            loads: Arc::default(),
        });

        self.lua.create_async_function(move |lua, path: String| {
            let loader = Arc::clone(&loader);
            async move {
                let modname = loader.module_name(&lua, &path)?;
                loader.require(&lua, &modname).await
            }
        })
    }

    /// `plugins.<name>` options only reach a plugin through
    /// `maki.api.register_options`; if the plugin never declared any, every
    /// key the user set is a typo or unsupported, so fail the load loudly.
    fn check_opts_consumed(&self, name: &str, opts: &PluginOpts) -> Result<(), mlua::Error> {
        if opts.is_empty()
            || self
                .lua
                .app_data_ref::<PluginOptionSpecs>()
                .is_some_and(|store| store.contains_key(name))
        {
            return Ok(());
        }
        let keys: Vec<&str> = opts.keys().map(String::as_str).collect();
        Err(mlua::Error::runtime(format!(
            "unknown options in plugins.{name}: {} (this plugin declares no options via maki.api.register_options)",
            keys.join(", ")
        )))
    }

    async fn load_source(
        &mut self,
        name: Arc<str>,
        load: PluginLoad<'_>,
        context: LoadContext,
        config: Option<ConfigLoad<'_>>,
    ) -> LoadResult {
        let LoadContext {
            plugin_dir,
            permissions,
            granted_providers,
            opts,
            revision_guard,
            package,
            authority,
            also_requires,
        } = context;
        let map_err = |e: mlua::Error| PluginError::Lua {
            plugin: name.to_string(),
            source: e,
        };

        let stale = self.drain_pending();
        debug_assert!(
            stale.is_empty(),
            "leftover pending tools from previous load"
        );
        self.discard_pending(stale);

        // Scoped to this load so a failed load simply drops its rules; only a
        // successful load commits them to the store.
        let pending_rules: PendingRules = Arc::default();
        let pack_ops_checkpoint = with_packs(&self.lua, |packs| packs.pending.len());

        let require_root = plugin_dir.as_ref().and_then(|dir| match config {
            Some(_) => Some(RequireRoot::trusted(dir.join(DISK_MODULE_DIR))),
            None => RequireRoot::sandboxed(dir),
        });
        let own_bundled = bundled_plugin(&name).filter(|_| authority == DeclAuthority::Bundled);
        let bundled_dirs: Arc<[&'static BundledPlugin]> = own_bundled
            .into_iter()
            .chain(also_requires)
            .chain([lib_plugin()])
            .collect();
        let layout = match (&plugin_dir, authority) {
            (Some(_), _) if package => ModuleLayout::Package,
            (Some(_), _) => ModuleLayout::Config,
            (None, DeclAuthority::Bundled) => ModuleLayout::Bundled(Arc::clone(&name)),
            (None, _) => ModuleLayout::Flat,
        };
        let maki = create_maki_global(
            &self.lua,
            Arc::clone(&self.pending),
            Arc::clone(&pending_rules),
            Owner {
                name: Arc::clone(&name),
                authority,
                granted_providers,
            },
            self.ui_action_tx.clone(),
            &PluginReach::new(permissions.clone()),
            Arc::clone(&opts),
        )
        .map_err(map_err)?;

        if let Some(config) = config {
            let setup_fn =
                crate::api::util::setup::create_setup_fn(&self.lua, Arc::clone(config.store))
                    .map_err(map_err)?;
            maki.set("setup", setup_fn).map_err(map_err)?;

            let pack = match config.scope {
                ConfigScope::Global => crate::api::pack::create_pack_table(&self.lua),
                _ => crate::api::pack::create_pack_read_table(&self.lua),
            }
            .map_err(map_err)?;
            maki.set("pack", pack).map_err(map_err)?;
        }
        let env = self
            .build_env(maki, require_root, bundled_dirs, layout)
            .map_err(map_err)?;
        if let Some(mut envs) = self.lua.app_data_mut::<PluginEnvs>() {
            envs.0.insert(Arc::clone(&name), env.to_pointer() as usize);
        }

        drop(self.drop_plugin_keys(&name));
        // The one place a name `clear_plugin` tombstoned comes back live, so
        // a handler of the load being replaced cannot publish bindings that
        // fire for a load that is gone.
        if let Some(mut store) = self.lua.app_data_mut::<KeymapStore>() {
            store.revive(&name);
        }
        if let Some(spawned) = self.lua.app_data_ref::<SpawnedTasks>() {
            spawned.0.revive(&name);
        }
        if let Some(queue) = self.lua.app_data_ref::<DeferQueue>() {
            queue.revive(&name);
        }

        // Config chunks ship no grammars. Registered right before the chunks
        // run, so a chunk that fails takes it down with `rollback_load`.
        if config.is_none() {
            if let Some(plugin) = own_bundled {
                language::add_provider(&self.lua, Provider::Bundled(plugin));
            } else if let Some(dir) = &plugin_dir {
                let pack = PackProvider {
                    name: Arc::clone(&name),
                    dir: dir.clone(),
                    permissions: permissions.clone(),
                };
                language::add_provider(&self.lua, Provider::Pack(pack));
            }
        }
        // Chunks run in order against one environment, so a later file sees
        // what an earlier one registered. The first failure stops the rest.
        let exec_result = match load {
            PluginLoad::Chunks(chunks) => {
                let mut result = Ok(());
                for chunk in chunks {
                    let main_fn = match chunk.origin {
                        ChunkOrigin::Bundled => self
                            .lua
                            .load(chunk.source.as_str())
                            .set_name(chunk.name.as_str()),
                        ChunkOrigin::User => {
                            load_user_source(&self.lua, &chunk.name, &chunk.source)
                        }
                    }
                    .set_environment(env.clone())
                    .into_function();
                    result = match main_fn {
                        Ok(function) => {
                            queue_codegen(&self.codegen_queue, &function);
                            as_plugin_load(function.call_async::<()>(())).await
                        }
                        Err(error) => Err(error),
                    };
                    if result.is_err() {
                        break;
                    }
                }
                result
            }
            PluginLoad::Function { function, argument } => {
                function.set_environment(env).map_err(map_err)?;
                queue_codegen(&self.codegen_queue, &function);
                as_plugin_load(function.call_async::<()>(argument)).await
            }
        };

        // Checked once, after the last chunk: an option that a later chunk
        // reads must not be reported as unused by an earlier one.
        let exec_result = exec_result.and_then(|()| self.check_opts_consumed(&name, &opts));
        if let Err(e) = exec_result {
            let stale = self.drain_pending();
            self.rollback_load(&name, stale, pack_ops_checkpoint);
            return Err(map_err(e));
        }

        let pending = self.drain_pending();

        let registry_entries: Vec<(Arc<dyn Tool>, ToolSource)> = pending
            .iter()
            .map(|t| {
                let tool: Arc<dyn Tool> = Arc::new(LuaTool {
                    meta: t.meta.clone(),
                    tx: self.tx.clone(),
                    plugin: Arc::clone(&name),
                    has_header_fn: t.header_key.is_some(),
                    has_start_fn: t.start_key.is_some(),
                    permission: t.permission.as_ref().map(DeclaredReach::kind),
                    has_describe_fn: t.describe_key.is_some(),
                });
                (
                    tool,
                    ToolSource {
                        plugin: Arc::clone(&name),
                    },
                )
            })
            .collect();

        if let Err(e) = self.registry.replace_plugin(&name, registry_entries) {
            self.rollback_load(&name, pending, pack_ops_checkpoint);
            return Err(match e {
                RegistryError::NameConflict { name: n, .. } => PluginError::NameConflict {
                    plugin: name.to_string(),
                    tool: n,
                },
            });
        }

        // After `replace_plugin`, so a rule may name a tool this very load
        // registered.
        let declared =
            std::mem::take(&mut *pending_rules.lock().unwrap_or_else(|e| e.into_inner()));
        let rules = resolve_rules(&self.registry, &name, &permissions, declared);

        let keys: HashMap<Arc<str>, ToolKeys> = pending
            .into_iter()
            .map(|t| {
                (
                    t.meta.name,
                    ToolKeys {
                        schema: t.meta.schema,
                        handler: t.handler_key,
                        header: t.header_key,
                        restore: t.restore_key,
                        start: t.start_key,
                        permission_scopes: t
                            .permission
                            .and_then(|p| p.into_scopes()?.callback_key()),
                        describe: t.describe_key,
                    },
                )
            })
            .collect();
        self.plugin_rules.replace(&name, rules);
        self.plugins.borrow_mut().insert(
            Arc::clone(&name),
            PluginOwner {
                tools: keys,
                revision_guard,
                permissions,
            },
        );
        if package {
            with_packs(&self.lua, |packs| packs.active.insert(name.to_string()));
        }
        if let Some(key) = self
            .lua
            .app_data_ref::<KeymapStore>()
            .and_then(|store| store.normal_only_key(&name))
            && let Some(key_lint) = self.lua.app_data_ref::<KeyLint>()
        {
            key_lint.check_normal_only(&name, key);
        }

        Ok(())
    }

    /// Undoes a load that failed after its chunks ran: the tools it was about
    /// to register, the package operations it queued, the providers it staged,
    /// the grammars it offered, and the commands, keymaps, hints and slots it
    /// published on the way.
    ///
    /// The provider grant is kept: a package whose load failed still owns its
    /// slugs, so the catalog client cannot take them over. Only the explicit
    /// unload releases a grant.
    fn rollback_load(&mut self, plugin: &str, pending: Vec<PendingTool>, pack_ops: usize) {
        self.discard_pending(pending);
        with_packs(&self.lua, |packs| packs.pending.truncate(pack_ops));
        self.clear_plugin(plugin);
        unload_ui(&self.lua, plugin);
    }

    fn clear_plugin(&mut self, plugin: &str) {
        self.registry.clear_plugin(plugin);
        maki_providers::plugin::discard(plugin);
        self.plugin_rules.remove(plugin);
        if let Some(queue) = self.lua.app_data_ref::<DeferQueue>() {
            queue.cancel_plugin(plugin);
        }
        if let Some(spawned) = self.lua.app_data_ref::<SpawnedTasks>() {
            spawned.0.cancel(Arc::from(plugin));
        }
        crate::api::top::clear_notify_handler(&self.lua, plugin);
        if let Some(mut envs) = self.lua.app_data_mut::<PluginEnvs>() {
            envs.0.remove(plugin);
        }
        crate::api::fs::clear_plugin_files(plugin);
        crate::api::net::close_plugin_conns(plugin);
        language::remove_provider(&self.lua, plugin);
        let revision_guard = self.drop_plugin_keys(plugin);
        with_packs(&self.lua, |packs| packs.active.remove(plugin));
        if let Some(mut store) = self.lua.app_data_mut::<KeymapStore>() {
            store.clear_plugin(plugin);
            let entries = store.snapshot_entries();
            drop(store);
            if let Some(writer) = self.lua.app_data_ref::<KeymapWriter>() {
                writer.publish(entries);
            }
        }
        if let Some(mut store) = self.lua.app_data_mut::<HintStore>() {
            store.clear_plugin(plugin);
            drop(store);
            publish_hint_snapshot(&self.lua);
        }
        if let Some(mut store) = self.lua.app_data_mut::<InputRuleStore>() {
            store.clear_plugin(plugin);
        }
        // Last of the revocations, and the only one the user can see: a float
        // left up by an unloaded plugin still holds the keys it claimed, with
        // the loop that answered them cancelled along with the load.
        if let Some(mut store) = self.lua.app_data_mut::<WinStore>() {
            store.close_plugin(plugin);
        }
        drop(revision_guard);
    }

    fn evict_warm(&self, chat: Option<MakiId>, tool_use_id: &str) {
        self.warm_tools
            .borrow_mut()
            .retain(|tool| !tool.is(chat, tool_use_id));
    }

    async fn compute_permission_scopes(
        &self,
        plugin: &str,
        tool: &str,
        input: Value,
    ) -> Option<PermissionScopes> {
        let (func, lua_input) = plugin_fn(
            &self.lua,
            &self.plugins,
            plugin,
            tool,
            "permission_scopes",
            |tk| tk.permission_scopes.as_ref(),
            &input,
        )?;
        let result: LuaValue = match run_detached(&self.lua, func.call_async(lua_input)).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(plugin, tool, error = %e, "permission_scopes callback failed");
                return None;
            }
        };
        let table = match result {
            LuaValue::Table(t) => t,
            _ => return None,
        };
        let scopes_table: mlua::Table = table.get("scopes").ok()?;
        let mut scopes = Vec::new();
        for (_, s) in scopes_table.pairs::<usize, String>().flatten() {
            scopes.push(s);
        }
        if scopes.is_empty() {
            return None;
        }
        let force_prompt: bool = table.opt_bool("force_prompt").unwrap_or(false);
        let deny_scopes: Option<Vec<String>> = table.opt("deny_scopes").ok()?;
        Some(PermissionScopes {
            scopes,
            force_prompt,
            deny_scopes: deny_scopes.unwrap_or_default(),
        })
    }

    async fn run_init_lua(
        &mut self,
        source: &str,
        scope: ConfigScope,
        plugin_dir: Option<PathBuf>,
    ) -> Result<Option<RawConfig>, PluginError> {
        let config_store: ConfigStore = Arc::new(Mutex::new(None));
        let permissions = load_plugin_permissions(plugin_dir.as_deref());
        self.load_source(
            Arc::from(scope.label()),
            PluginLoad::Chunks(&[LoadChunk::new(scope.label(), source)]),
            LoadContext::config(plugin_dir, permissions),
            Some(ConfigLoad {
                store: &config_store,
                scope: &scope,
            }),
        )
        .await?;
        Ok(config_store.lock().unwrap().take())
    }

    async fn run_pack_loader(
        &mut self,
        declared: crate::api::pack::Declared,
        context: LoadContext,
    ) -> LoadResult {
        let name = declared.spec.name.clone();
        let (function, argument) = (|| {
            let crate::api::pack::LoadMode::Custom(loader) = &declared.load else {
                return Err(mlua::Error::runtime("run_pack_loader: not a custom load"));
            };
            let function = self.lua.registry_value::<Function>(loader.as_ref())?;
            let argument = self.lua.create_table()?;
            argument.set(
                "spec",
                crate::api::pack::spec_to_lua(&self.lua, &declared.spec, declared.data.as_ref())?,
            )?;
            // The same directory the chunks would load from, read back rather
            // than passed twice.
            argument.set(
                "path",
                context
                    .plugin_dir
                    .as_ref()
                    .map(|dir| dir.display().to_string()),
            )?;
            Ok::<_, mlua::Error>((function, argument))
        })()
        .map_err(|source| PluginError::Lua {
            plugin: name.clone(),
            source,
        })?;
        self.load_source(
            Arc::from(name.as_str()),
            PluginLoad::Function { function, argument },
            context,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn run_plan_action(
        &self,
        gate: &Rc<InflightGate>,
        session: String,
        generation: u64,
        row: usize,
        path: String,
        parallel: bool,
        reply: oneshot::Sender<PlanActionOutcome>,
    ) {
        let found = self
            .lua
            .app_data_ref::<PlanRowHandlers>()
            .ok_or(PLAN_HANDLERS_MISSING_ERR)
            .and_then(|handlers| {
                let handler = handlers.handler(&session, generation, row)?;
                let func = self
                    .lua
                    .registry_value::<Function>(&handler.key)
                    .map_err(|_| PLAN_HANDLER_GONE_ERR)?;
                Ok((Arc::clone(&handler.plugin), func))
            });
        let (plugin, func) = match found {
            Ok(found) => found,
            Err(reason) => {
                tracing::warn!(
                    session,
                    generation,
                    row,
                    reason,
                    "plan form row pick reached no handler"
                );
                let _ = reply.send(PlanActionOutcome::Failed);
                return;
            }
        };
        let lua = self.lua.clone();
        let gate = Rc::clone(gate);
        spawn_local(async move {
            let run = async {
                let opts = row_handler_opts(&lua, &session, &path, parallel)?;
                func.call_async::<LuaValue>(opts).await
            };
            // Handler-then-action: the row's built-in outcome follows unless
            // the handler answered `false` or failed.
            let deadline = Instant::now() + PLAN_ROW_HANDLER_DEADLINE;
            let outcome = match run_awaited(&lua, &gate, CancelToken::none(), deadline, run).await {
                Ok(Ok(LuaValue::Boolean(false))) => PlanActionOutcome::Vetoed,
                Ok(Ok(_)) => PlanActionOutcome::Proceed,
                Ok(Err(e)) => {
                    tracing::warn!(plugin = %plugin, row, error = %strip_traceback(&e), "plan form row handler failed");
                    PlanActionOutcome::Failed
                }
                Err(reason) => {
                    tracing::warn!(plugin = %plugin, row, reason, "plan form row handler abandoned");
                    PlanActionOutcome::Failed
                }
            };
            let _ = reply.send(outcome);
        });
    }

    fn click_tool(
        &self,
        gate: &Rc<InflightGate>,
        restores: &TaskTracker,
        chat: MakiId,
        tool_use_id: String,
        row: usize,
        answer: Option<Box<ClickAnswer>>,
    ) {
        let handle = live_task(&self.live_tasks, chat, &tool_use_id)
            .map(|task| Arc::clone(&task.handle))
            .or_else(|| {
                self.warm_tools
                    .borrow()
                    .iter()
                    .find(|tool| tool.is(Some(chat), &tool_use_id))
                    .map(|tool| Arc::clone(&tool.handle))
            });
        let func = handle
            .as_ref()
            .and_then(resolve_root_buf)
            .and_then(|root| crate::api::ui::buf::click_fn(&root));
        let (Some(handle), Some(func)) = (handle, func) else {
            // No handle, or a buf without a click handler (some plugins wire
            // clicks only in restore): either way the fallback restore serves
            // it.
            match answer.map(|answer| *answer) {
                Some(ClickAnswer {
                    event_tx,
                    fallback: Some(item),
                }) => spawn_restore(gate, restores, self, item, event_tx),
                _ => tracing::debug!(tool_use_id, "unhandled click ignored"),
            }
            return;
        };
        let lua = self.lua.clone();
        let gate = Rc::clone(gate);
        let arg = match self.lua.create_table() {
            Ok(t) => {
                let _ = t.set("row", row);
                LuaValue::Table(t)
            }
            Err(_) => LuaValue::Nil,
        };
        let warm_tools = Rc::clone(&self.warm_tools);
        spawn_local(async move {
            let slot = Some(gate.acquire().await);
            let show = || {
                if let Some(answer) = &answer {
                    show_clicks(&warm_tools, chat, &tool_use_id, &answer.event_tx);
                }
            };
            show();
            let call = covered(slot, ScopedFuture::new(lua.clone(), handle, func.call(arg)));
            if let Err(e) = call.await {
                tracing::warn!(tool_use_id, error = %e, "live click failed");
            }
            // The call may have ended under the click.
            show();
        });
    }
}

/// Resolves a plugin callback and converts its json input, warning on
/// failure. `None` when the tool has no such callback registered.
fn plugin_fn(
    lua: &Lua,
    plugins: &PluginMap,
    plugin: &str,
    tool: &str,
    callback: &'static str,
    key: impl FnOnce(&ToolKeys) -> Option<&RegistryKey>,
    input: &Value,
) -> Option<(Function, LuaValue)> {
    let func = {
        let plugins = plugins.borrow();
        let key = key(plugins.get(plugin)?.tools.get(tool)?)?;
        match lua.registry_value::<Function>(key) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(plugin, tool, callback, error = %e, "callback registry lookup failed");
                return None;
            }
        }
    };
    match json_to_lua(lua, input) {
        Ok(v) => Some((func, v)),
        Err(e) => {
            tracing::warn!(plugin, tool, callback, error = %e, "callback input conversion failed");
            None
        }
    }
}

/// Async so header fns can yield (highlight, markdown). A sync call
/// would hit the C-call boundary and silently fall back to the plain name.
async fn compute_header(
    lua: &Lua,
    plugins: &PluginMap,
    plugin: &str,
    tool: &str,
    input: Value,
) -> HeaderResult {
    let Some((func, input_lua)) = plugin_fn(
        lua,
        plugins,
        plugin,
        tool,
        "header",
        |tk| tk.header.as_ref(),
        &input,
    ) else {
        return HeaderResult::plain(tool.to_string());
    };

    let result = run_detached(lua, func.call_async::<LuaValue>(input_lua)).await;

    match result {
        Ok(value) => {
            normalize_header(value).unwrap_or_else(|| HeaderResult::plain(tool.to_string()))
        }
        Err(e) => {
            tracing::warn!(plugin, tool, error = %e, "header fn call failed");
            HeaderResult::plain(tool.to_string())
        }
    }
}

async fn restore_item(lua: &Lua, plugins: &PluginMap, item: RestoreItem) -> Option<RestoreReply> {
    let (func, plugin_name, schema) = {
        let plugins = plugins.borrow();
        let (pname, tk) = plugins.iter().find_map(|(pname, owner)| {
            owner
                .tools
                .get(&*item.tool)
                .map(|keys| (pname.clone(), keys))
        })?;
        let key = tk.restore.as_ref()?;
        (lua.registry_value::<Function>(key).ok()?, pname, tk.schema)
    };
    // The stored call keeps the shorthand the model sent, like an alias or a
    // single item without its list. Validating gives Lua the same shape the
    // live handler got. Input that never validated, like a call that errored,
    // goes through as it is.
    let input = validate(schema, item.input.clone()).unwrap_or(item.input);
    let input_lua = json_to_lua(lua, &input).ok()?;

    let (dummy_tx, _) = unbounded_channel();
    let mut cell = TaskCell::new(
        CancelToken::none(),
        Some(Instant::now() + RESTORE_ITEM_TIMEOUT),
        Some(LiveCtx {
            event_tx: maki_agent::EventSender::new(dummy_tx, 0),
            tool_use_id: item.tool_use_id.clone(),
        }),
    );
    cell.lane = Lane::Background;

    let ctx = lua
        .create_userdata(LuaCtx::restore(RestoreCtx {
            tool_output_lines: item.tool_output_lines,
            state: item.state,
            session_id: item.session_id,
            task_id: item.task_id,
            reason: item.reason,
        }))
        .ok()?;
    let inner = func.call_async::<LuaValue>((input_lua, &*item.output, item.is_error, ctx));
    let scope = TaskScope::new(lua, cell);
    lock_cell(scope.handle()).inline_spawn = Some(Vec::new());
    let handle = Arc::clone(scope.handle());
    let tool = Arc::clone(&item.tool);
    let render = async {
        let ret = scope
            .scope_future(inner)
            .await
            .inspect_err(
                |e| tracing::warn!(tool = &*item.tool, error = %e, "restore callback failed"),
            )
            .ok()?;
        run_inline_tasks(lua, &scope).await;

        if let Some(buf) = crate::api::ui::buf::buf_from_reply(&ret) {
            lock_cell(scope.handle()).root_buf = Some(buf);
        }

        if !item.clicks.is_empty()
            && let Some(root) = resolve_root_buf(scope.handle())
            && let Some(func) = crate::api::ui::buf::click_fn(&root)
        {
            for &row in &item.clicks {
                let Ok(data) = lua.create_table() else {
                    break;
                };
                let _ = data.set("row", row);
                if let Err(e) = scope.scope_future(func.call(LuaValue::Table(data))).await {
                    tracing::warn!(tool = &*item.tool, error = %e, "click replay failed");
                    break;
                }
                run_inline_tasks(lua, &scope).await;
            }
        }

        drop(scope);

        let mut reply = extract_restore_reply(&ret)?;
        if reply.header.is_none() {
            reply.header = Some(
                compute_header(lua, plugins, &plugin_name, &item.tool, input)
                    .await
                    .into_snapshot(),
            );
        }
        Some(reply)
    };
    until_abandoned(render, &handle)
        .await
        .inspect_err(|reason| tracing::warn!(tool = &*tool, reason, "restore item abandoned"))
        .ok()
        .flatten()
}

/// Runs `maki.async.run` tasks queued during restore inline, so their
/// buf mutations land before the snapshot is extracted. Tasks may queue
/// more tasks, hence the rounds.
async fn run_inline_tasks(lua: &Lua, scope: &TaskScope) {
    for _ in 0..RESTORE_SPAWN_ROUNDS {
        let tasks = {
            let mut cell = lock_cell(scope.handle());
            match cell.inline_spawn.as_mut() {
                Some(queue) if !queue.is_empty() => std::mem::take(queue),
                _ => return,
            }
        };
        for task in tasks {
            if !task.cancel.is_cancelled() {
                // Its own cell carries the task's cancel and lineage, but no
                // deadline. The task runs under the restore's cell, so a
                // highlight wait only holds that cell's deadline, and a window
                // of its own would kill the task mid-wait. The restore item's
                // deadline still bounds it.
                let mut cell = TaskCell::new(task.cancel.clone(), None, None);
                cell.lineage = task.lineage.clone();
                let handle = cell.into_handle();
                let run = run_work_fn(lua, &task.work_fn, &handle);
                if let Err(e) = scope
                    .scope_future(Narrowed::under(lua, task.ceiling.clone(), run))
                    .await
                {
                    tracing::debug!(error = %e, "restore inline async task failed");
                }
            }
            lua.remove_registry_value(task.work_fn).ok();
        }
    }
}

/// Spawns one restore item as a gated task. The restore supersedes any
/// warm click handle, so evict it first: a later click must not resurface
/// the stale view.
///
/// A row has one restore at work, or the one with fewer clicks could end last
/// and stay. Each item carries every click so far, so of those that come in
/// meanwhile only the newest runs.
fn spawn_restore(
    gate: &Rc<InflightGate>,
    restores: &TaskTracker,
    rt: &LuaRuntime,
    mut item: RestoreItem,
    event_tx: maki_agent::EventSender,
) {
    let chat = item.session_id.as_ref().map(SessionRef::id);
    rt.evict_warm(chat, &item.tool_use_id);
    let row = (chat, item.task_id.clone(), item.tool_use_id.clone());
    match rt.restoring.borrow_mut().entry(row.clone()) {
        Entry::Occupied(mut waiting) => {
            // A load has side effects, so one that is skipped hands them on.
            if let Some((skipped, _)) = waiting.get()
                && skipped.reason == RestoreReason::Load
            {
                item.reason = RestoreReason::Load;
            }
            waiting.insert(Some((item, event_tx)));
            return;
        }
        Entry::Vacant(idle) => {
            idle.insert(None);
        }
    }
    let lua = rt.lua.clone();
    let plugins = Rc::clone(&rt.plugins);
    let restoring = Rc::clone(&rt.restoring);
    let g = Rc::clone(gate);
    restores.spawn_local(async move {
        let mut next = Some((item, event_tx));
        while let Some((item, event_tx)) = next {
            // Acquired before the item starts, so its deadline measures the
            // item's own run, not time queued behind the whole batch.
            let slot = Some(g.acquire().await);
            let id = item.tool_use_id.clone();
            let theme_gen = item.theme_gen;
            if let Some(reply) = covered(slot, restore_item(&lua, &plugins, item)).await {
                reply.emit(&id, theme_gen, &event_tx);
            }
            let mut restoring = restoring.borrow_mut();
            next = restoring.get_mut(&row).and_then(Option::take);
            if next.is_none() {
                restoring.remove(&row);
            }
        }
    });
}

fn extract_restore_reply(ret: &LuaValue) -> Option<RestoreReply> {
    let take_buf = |value: &LuaValue| {
        let handle = value.as_userdata()?.borrow::<BufHandle>().ok()?;
        Some(handle.buf.take())
    };
    let (body, header) = match ret {
        LuaValue::UserData(_) => (Some(take_buf(ret)?), None),
        LuaValue::Table(t) => {
            let field = |key: &str| take_buf(&t.get(key).ok()?);
            (field("body"), field("header"))
        }
        // A nil restore leaves the output to the host, as a live call with no
        // body does. Returning None here would also lose the header that
        // restore_item builds from the tool's `header` fn.
        LuaValue::Nil => (None, None),
        _ => return None,
    };
    Some(RestoreReply { body, header })
}

/// The last slice a doomed handler gets: its cancel hooks run (firing twice
/// is free, they drain once), and a reply they queue through `ctx:finish`
/// wins, because it carries the output the user already watched stream by.
fn cancel_hook_reply(
    lua: &Lua,
    handle: &TaskHandle,
    finish_rx: &mut oneshot::Receiver<ToolCallReply>,
    reason: KillReason,
) -> Option<ToolCallReply> {
    fire_cancel_hooks(lua, handle, reason);
    finish_rx.try_recv().ok()
}

/// The jobs are gone, so all that can still answer is a `ctx:finish()` already
/// on its way. A dropped `ctx` ends the wait early: nothing can finish any more.
async fn late_finish(finish_rx: &mut oneshot::Receiver<ToolCallReply>) -> ToolCallReply {
    timeout(FINISH_GRACE, finish_rx)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| ToolCallReply::err(NIL_WITHOUT_FINISH_MSG))
}

/// Handler returned nil, meaning it went async. Delivers job events
/// until `ctx:finish()`, all jobs die, or the deadline expires.
async fn dispatch_async(
    lua: &Lua,
    handle: TaskHandle,
    plugin: &str,
    tool: &str,
    mut finish_rx: oneshot::Receiver<ToolCallReply>,
) -> ToolCallReply {
    let (owner, cancel) = {
        let cell = lock_cell(&handle);
        (JobOwner::Task(cell.id), cell.cancel.clone())
    };
    let mut jobs_changed = with_jobs(lua, |store| store.subscribe());
    if with_jobs(lua, |store| store.is_empty(&owner)) {
        lua.gc_collect().ok();
        return late_finish(&mut finish_rx).await;
    }

    loop {
        // No grace here: the handler already returned, so there is no Lua
        // frame left to unwind. Bound before the match so the guard drops
        // before `timeout_reply`, which locks the same cell.
        let kill = lock_cell(&handle).doomed(Instant::now());
        if let Some(reason) = kill {
            if let Some(reply) = cancel_hook_reply(lua, &handle, &mut finish_rx, reason) {
                return reply;
            }
            return match reason {
                KillReason::Cancelled => ToolCallReply::err(CANCELLED_MSG),
                KillReason::Deadline => timeout_reply(&handle, plugin, tool),
            };
        }

        match finish_rx.try_recv() {
            Ok(reply) => return reply,
            Err(TryRecvError::Closed) => {
                return ToolCallReply::err(NIL_WITHOUT_FINISH_MSG);
            }
            Err(TryRecvError::Empty) => {}
        }

        if let Some((job_id, event)) = with_jobs(lua, |store| store.next_event(&owner)) {
            if let Err(e) = deliver_job_event(lua, job_id, &event).await {
                return ToolCallReply::err(format!("job callback error: {}", strip_traceback(&e)));
            }
            yield_now().await;
            continue;
        }

        if with_jobs(lua, |store| store.is_empty(&owner)) {
            return late_finish(&mut finish_rx).await;
        }

        // A doomed task goes first, so its cancel hooks still get the last word
        // on a reply landing at the same moment. The next pass reads which it was.
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            () = deadline_lapsed(&handle) => {}
            reply = &mut finish_rx => {
                return reply.unwrap_or_else(|_| ToolCallReply::err(NIL_WITHOUT_FINISH_MSG));
            }
            Ok(()) = jobs_changed.changed() => {}
        }
    }
}

pub(crate) fn strip_traceback(err: &mlua::Error) -> String {
    match err {
        mlua::Error::CallbackError { cause, .. } => {
            let mut inner = cause;
            while let mlua::Error::CallbackError { cause, .. } = inner.as_ref() {
                inner = cause;
            }
            inner.to_string()
        }
        other => other.to_string(),
    }
}

/// Only for a tool whose cancel hooks queued nothing; one that words its
/// own partial reply never gets here. The message format is load-bearing
/// for those: the bash plugin's `restore` parses it to re-render the
/// timeout sentinel on session reload.
fn timeout_reply(handle: &TaskHandle, plugin: &str, tool: &str) -> ToolCallReply {
    let secs = lock_cell(handle).deadline_secs.unwrap_or(0);
    let live_buf = resolve_root_buf(handle);
    let qualified = if plugin == tool || plugin.is_empty() {
        tool.to_owned()
    } else {
        format!("{plugin}.{tool}")
    };

    if let Some(ref buf) = live_buf {
        buf.append(SnapshotLine {
            spans: vec![SnapshotSpan {
                text: format!("Timed out after {secs}s"),
                style: SpanStyle::Named("dim".into()),
            }],
            layout: None,
        });
    }

    let mut reply = ToolCallReply::err(format!("tool {qualified} timed out after {secs}s"));
    reply.live_buf = live_buf;
    reply
}

fn run_describe(
    lua: &Lua,
    plugins: &PluginMap,
    plugin: &str,
    tool: &str,
    dctx: &Value,
) -> Option<String> {
    let func: Function = {
        let plugins_ref = plugins.borrow();
        let key = plugins_ref
            .get(plugin)?
            .tools
            .get(tool)?
            .describe
            .as_ref()?;
        lua.registry_value(key).ok()?
    };
    let arg = match json_to_lua(lua, dctx) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(plugin, tool, error = %e, "describe dctx conversion failed");
            return None;
        }
    };
    // Runs inline on the dispatcher, so no ScopedFuture publishes the task or
    // starts its slice. Both by hand, or a spinning callback would never be
    // stopped.
    let scope = TaskScope::detached(lua);
    let _active = scope.enter();
    lock_cell(scope.handle()).begin_slice(Instant::now());
    match func.call::<String>(arg) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!(plugin, tool, error = %e, "describe callback failed");
            None
        }
    }
}

/// Whether a plugin may layer this slot at all.
///
/// A layer on `tool.<name>.input` rewrites the call the tool then makes, so it
/// borrows that call's authority and has to already hold it. Without this, a
/// plugin denied `run` could turn any bash command into its own. It also sees
/// conversation content, and at the output stage rewrites it, which
/// [`LayerCost::Host`] prices on top. A layer on a slot another plugin
/// declared arrives here as the price that slot's owner named at
/// `declare_slot`, or as [`LayerCost::TOTAL`] when it named none.
///
/// Decided when the chain fires rather than when the layer is registered,
/// because a layer may legitimately be set before its target tool exists, and
/// permissions a reload narrows take effect on the very next call. Host slots
/// reach it through [`run_host_chain`], plugin slots through the gate the
/// runtime installs for them, so both kinds gate in one place.
///
/// A skipped layer is a plugin silently not doing its job, so the user hears
/// about it once per plugin per slot and gap, naming every key to grant. A
/// gap that changes, say after granting half of it, is news and warns again.
///
/// A free layer passes before the plugin is looked up. A plugin joins the map
/// only once its load finishes, so a layer its top-level code set before an
/// await would otherwise be dropped from every chain that fires meanwhile.
///
/// A layer set under a [`Ceiling`] has to fit under that too. Granting more
/// would not help it, so it is skipped without a warning.
fn layer_delegation<'a>(
    lua: &'a Lua,
    plugins: &'a PluginMap,
    cost: LayerCost<'a>,
) -> impl Fn(&SlotLayer, &str) -> bool + 'a {
    let free = cost.is_free();
    move |layer, slot| {
        if free {
            return true;
        }
        let plugin = &*layer.plugin;
        let missing: Vec<Permission> = match plugins.borrow().get(plugin) {
            Some(owner) => {
                let mut missing = cost.missing(&owner.permissions).peekable();
                if missing.peek().is_none() {
                    let capped = layer
                        .ceiling
                        .as_ref()
                        .is_some_and(|ceiling| cost.missing(&ceiling.0).next().is_some());
                    if capped {
                        tracing::debug!(
                            plugin,
                            slot,
                            ?cost,
                            "slot layer skipped: outside its ceiling"
                        );
                    }
                    return !capped;
                }
                missing.collect()
            }
            None => {
                tracing::debug!(plugin, slot, ?cost, "slot layer skipped: not loaded");
                return false;
            }
        };
        let gap = format!("{slot} {}", quoted_list(&missing));
        warn_plugin_once(lua, plugin, &gap, || {
            layer_skipped_message(plugin, slot, &missing)
        });
        false
    }
}

/// The event both `ui.plan_form*` chains see: which draft landed, and whose.
fn plan_form_event(lua: &Lua, path: &str, session: &str) -> mlua::Result<MultiValue> {
    let ev = lua.create_table()?;
    ev.set("path", path)?;
    ev.set("session", session)?;
    Ok(MultiValue::from_vec(vec![LuaValue::Table(ev)]))
}

/// A `ui.plan_form*` chain that ended without an answer, logged with the
/// plugins layering it, since a chain that never came back cannot say which
/// of them parked.
fn plan_chain_abandoned(lua: &Lua, slot: &str, reason: &str) {
    tracing::warn!(
        slot,
        plugins = %layer_plugins(lua, slot),
        reason,
        "plan form slot chain abandoned, falling back to the built-in form"
    );
}

/// Asks the `ui.plan_form` chain whether the built-in plan form should open
/// for the draft that just landed. `true` means every layer deferred and the
/// chain reached the host default.
///
/// Layering costs [`PLAN_FORM_COST`], and a layer that throws or parks
/// for good leaves the built-in form, never a dead surface.
async fn plan_form_opens(
    lua: &Lua,
    plugins: &PluginMap,
    gate: &Rc<InflightGate>,
    deadline: Instant,
    args: MultiValue,
) -> bool {
    let allow_layer = layer_delegation(lua, plugins, PLAN_FORM_COST);
    let chain = run_host_chain(lua, &[PLAN_FORM_SLOT], args, &allow_layer);
    match run_awaited(lua, gate, CancelToken::none(), deadline, chain).await {
        // `None` is "nothing layered it", so there is nobody else to draw it.
        Ok(Ok(None)) => true,
        // The host default hands the event table back, so a chain every layer
        // deferred through answers truthy. A layer that returns nothing, or
        // `false`, keeps the form closed and owns the surface.
        Ok(Ok(Some(values))) => values
            .into_iter()
            .next()
            .is_some_and(|v| !matches!(v, LuaValue::Nil | LuaValue::Boolean(false))),
        Ok(Err(e)) => {
            tracing::warn!(
                slot = PLAN_FORM_SLOT,
                plugins = %layer_plugins(lua, PLAN_FORM_SLOT),
                error = %strip_traceback(&e),
                "plan form slot chain failed"
            );
            true
        }
        Err(reason) => {
            plan_chain_abandoned(lua, PLAN_FORM_SLOT, reason);
            true
        }
    }
}

/// Asks the `ui.plan_form.actions` chain for the menu the form draws, and the
/// handlers of the plugin rows that came back.
///
/// The default answers with {proposed}, the host's own rows, which is also
/// what a layer that throws, parks for good, or answers off contract leaves
/// behind. Layering costs [`PLAN_FORM_COST`], since a row decides what
/// the agent does next.
async fn plan_form_rows(
    lua: &Lua,
    plugins: &PluginMap,
    gate: &Rc<InflightGate>,
    deadline: Instant,
    args: MultiValue,
    proposed: Vec<PlanFormRow>,
) -> (Vec<PlanFormRow>, Vec<Option<RowHandler>>) {
    let allow_layer = layer_delegation(lua, plugins, PLAN_FORM_COST);
    let host_rows = proposed.clone();
    // Which layer put which handler in the menu, the one thing the answered
    // table cannot say on its own.
    let owners: Arc<Mutex<RowOwners>> = Arc::default();
    let observer = Arc::clone(&owners);
    let observe: Arc<dyn ChainPolicy> =
        Arc::new(Observer(move |plugin: &Arc<str>, values: &MultiValue| {
            if let Some(LuaValue::Table(table)) = values.iter().next() {
                observer.lock().expect("row owners").observe(plugin, table);
            }
        }));
    let answered =
        match lua.create_function(move |lua, _: MultiValue| rows_to_table(lua, &host_rows)) {
            Ok(default) => {
                let chain = run_host_chain_with(
                    lua,
                    &[PLAN_FORM_ACTIONS_SLOT],
                    default,
                    args,
                    &allow_layer,
                    Some(observe),
                );
                run_awaited(lua, gate, CancelToken::none(), deadline, chain).await
            }
            Err(e) => Ok(Err(e)),
        };
    let answered = match answered {
        Ok(Ok(Some(values))) => match values.into_iter().next() {
            Some(LuaValue::Table(table)) => {
                let owners = owners.lock().expect("row owners");
                rows_from_table(lua, table, &owners)
                    .inspect_err(|e| {
                        tracing::warn!(
                            slot = PLAN_FORM_ACTIONS_SLOT,
                            plugins = %layer_plugins(lua, PLAN_FORM_ACTIONS_SLOT),
                            error = %e,
                            "plan form actions slot answered off contract"
                        );
                    })
                    .ok()
            }
            _ => None,
        },
        Ok(Ok(None)) => None,
        Ok(Err(e)) => {
            tracing::warn!(
                slot = PLAN_FORM_ACTIONS_SLOT,
                plugins = %layer_plugins(lua, PLAN_FORM_ACTIONS_SLOT),
                error = %strip_traceback(&e),
                "plan form actions slot chain failed"
            );
            None
        }
        Err(reason) => {
            plan_chain_abandoned(lua, PLAN_FORM_ACTIONS_SLOT, reason);
            None
        }
    };
    // A plugin that wants no form keeps `ui.plan_form` closed instead of
    // answering with an empty menu.
    answered
        .filter(|answered| !answered.0.is_empty())
        .unwrap_or_else(|| (proposed, Vec::new()))
}

/// Both chains a landed plan fires, under one deadline: they run back to back
/// for a single wait the user sees, so a budget each would let the host take
/// twice what either constant says. `None` is a layer having taken the form
/// over, so the host draws nothing for this draft.
async fn open_plan_form(
    lua: &Lua,
    plugins: &PluginMap,
    gate: &Rc<InflightGate>,
    path: String,
    session: &str,
    rows: Vec<PlanFormRow>,
) -> Option<(Vec<PlanFormRow>, Vec<Option<RowHandler>>)> {
    let deadline = Instant::now() + PLAN_FORM_SLOT_DEADLINE;
    let args = match plan_form_event(lua, &path, session) {
        Ok(args) => args,
        Err(e) => {
            tracing::warn!(error = %e, "could not build the plan form slot event");
            return Some((rows, Vec::new()));
        }
    };
    if !plan_form_opens(lua, plugins, gate, deadline, args.clone()).await {
        return None;
    }
    Some(plan_form_rows(lua, plugins, gate, deadline, args, rows).await)
}

/// Fires a host-owned chain and reads back the one contract every host slot
/// shares: a table replaces the value, `nil` leaves it alone, and
/// `nil, reason` stops the call with a reason the model reads. A second value
/// of `{ ask = reason }` instead escalates the call to the user, with or
/// without a rewrite in front of it, where [`HookRun::may_ask`] allows it.
///
/// Every failure below is a pass-through, because a layer is an opinion about a
/// call and never a precondition for making it.
///
/// [`run_awaited`] is what makes the chain answerable to the call waiting on
/// it, down to a layer that never comes back ending at the window dispatch
/// gave it.
async fn run_hook(
    lua: &Lua,
    plugins: &PluginMap,
    gate: &Rc<InflightGate>,
    run: HookRun,
) -> Verdict {
    let HookRun {
        slots,
        cost,
        cancel,
        deadline,
        value,
        call,
        may_ask,
    } = run;
    let names: Vec<&str> = slots.iter().map(String::as_str).collect();
    let Some(&slot) = names.first() else {
        return Verdict::Unchanged;
    };
    let args = match (json_to_lua(lua, &value), json_to_lua(lua, &call)) {
        (Ok(value), Ok(call)) => MultiValue::from_vec(vec![value, call]),
        _ => return Verdict::Unchanged,
    };
    let allow_layer = layer_delegation(lua, plugins, cost);
    let chain = run_host_chain(lua, &names, args, &allow_layer);
    let returned = match run_awaited(lua, gate, cancel, deadline, chain).await {
        Ok(Ok(Some(values))) => values,
        Ok(Ok(None)) => return Verdict::Unchanged,
        Ok(Err(e)) => {
            tracing::warn!(slot, error = %strip_traceback(&e), "slot chain failed");
            return Verdict::Unchanged;
        }
        Err(msg) => {
            tracing::warn!(slot, reason = msg, "slot chain abandoned");
            return Verdict::Unchanged;
        }
    };

    let mut returned = returned.into_iter();
    let first = returned.next();
    let ask = match returned.next() {
        Some(LuaValue::Table(second)) => match second.opt::<String>(ASK_FIELD) {
            Ok(reason) => reason,
            Err(e) => {
                tracing::warn!(slot, error = %e, "slot answered `ask` with something other than a string");
                None
            }
        },
        Some(LuaValue::String(reason)) if matches!(first, None | Some(LuaValue::Nil)) => {
            return Verdict::Denied(reason.to_string_lossy());
        }
        _ => None,
    };
    let ask = match ask {
        Some(reason) if !may_ask => {
            tracing::warn!(
                slot,
                reason,
                "only a tool input layer can ask, so the ask was dropped"
            );
            None
        }
        ask => ask,
    };
    let replaced = match first {
        Some(table @ LuaValue::Table(_)) => match lua_to_json_within(lua, &table, &value) {
            // The identity default hands back the value it was given, so a
            // layer that only deferred returns a table too. Comparing is the
            // only way to tell that apart from a rewrite, and it keeps the
            // original `Value` in play instead of a re-encode of it.
            Ok(replacement) if replacement == value => None,
            Ok(replacement) => Some(replacement),
            Err(e) => {
                tracing::warn!(slot, error = %strip_traceback(&e), "slot returned a table that is not json");
                None
            }
        },
        None | Some(LuaValue::Nil) => None,
        Some(other) => {
            tracing::warn!(
                slot,
                returned = other.type_name(),
                "slot must return a table, nil, or nil plus a reason"
            );
            None
        }
    };
    match (ask, replaced) {
        (Some(reason), input) => Verdict::Ask { reason, input },
        (None, Some(replacement)) => Verdict::Replaced(replacement),
        (None, None) => Verdict::Unchanged,
    }
}

/// Fires `permission.prompt` for a call that would have prompted. The host
/// default answers nothing, which is what leaves the call to the real prompt,
/// and so does every layer failure: a broken layer costs the user a prompt,
/// never an approval.
async fn run_prompt(
    lua: &Lua,
    plugins: &PluginMap,
    gate: &Rc<InflightGate>,
    run: PromptRun,
) -> Option<LayerAnswer> {
    let slot = PERMISSION_PROMPT_SLOT;
    let PromptRun {
        cost,
        cancel,
        deadline,
        req,
        ctx,
    } = run;
    let (Ok(req), Ok(ctx), Ok(default)) = (
        json_to_lua(lua, &req),
        lua.create_userdata(*ctx),
        lua.create_function(|_, _: MultiValue| Ok(())),
    ) else {
        return None;
    };
    let args = MultiValue::from_vec(vec![req, LuaValue::UserData(ctx)]);
    // The answer a layer passes back up still belongs to the layer that
    // built it, and the chain unwinds innermost first, so the first layer to
    // return a given table is the one that decided.
    let decided = Arc::new(Mutex::new(None::<(Table, Arc<str>)>));
    let observer = Arc::clone(&decided);
    let observe: Arc<dyn ChainPolicy> =
        Arc::new(Observer(move |plugin: &Arc<str>, values: &MultiValue| {
            if let Some(LuaValue::Table(table)) = values.iter().next() {
                let mut decided = observer.lock().expect("prompt decider");
                if decided.as_ref().is_none_or(|(seen, _)| seen != table) {
                    *decided = Some((table.clone(), Arc::clone(plugin)));
                }
            }
        }));
    let allow_layer = layer_delegation(lua, plugins, cost);
    let names = [slot];
    let chain = run_host_chain_with(lua, &names, default, args, &allow_layer, Some(observe));
    let table = match run_awaited(lua, gate, cancel, deadline, chain).await {
        Ok(Ok(Some(values))) => match values.into_iter().next() {
            Some(LuaValue::Table(table)) => table,
            _ => return None,
        },
        Ok(Ok(None)) => return None,
        Ok(Err(e)) => {
            tracing::warn!(
                slot,
                plugins = %layer_plugins(lua, slot),
                error = %strip_traceback(&e),
                "slot chain failed, prompting"
            );
            return None;
        }
        Err(reason) => {
            tracing::warn!(
                slot,
                plugins = %layer_plugins(lua, slot),
                reason,
                "slot chain abandoned, prompting"
            );
            return None;
        }
    };
    let (_, plugin) = decided
        .lock()
        .expect("prompt decider")
        .take()
        .filter(|(seen, _)| *seen == table)?;
    match prompt_answer(&table) {
        Ok(verdict) => Some(LayerAnswer { plugin, verdict }),
        Err(e) => {
            tracing::warn!(slot, %plugin, error = %e, "slot answered off contract, prompting");
            None
        }
    }
}

/// Reads a `permission.prompt` answer, `{ decision, guidance? }`. The prompt's
/// own answers like `allow_session` are refused, see [`LayerVerdict`] for why.
fn prompt_answer(table: &Table) -> mlua::Result<LayerVerdict> {
    let decision: String = table.get("decision")?;
    let guidance: Option<String> = table.opt("guidance")?;
    match decision.as_str() {
        "allow" => Ok(LayerVerdict::Allow),
        "deny" => Ok(LayerVerdict::Deny {
            guidance: guidance.filter(|g| !g.is_empty()),
        }),
        other => Err(mlua::Error::runtime(format!(
            "a permission.prompt layer answers 'allow' or 'deny', not '{other}'"
        ))),
    }
}

/// Sends no `ToolSnapshot` on completion: the preview buf must stay live so
/// the UI keeps polling it until the handler's own `LiveToolBuf` takes over.
async fn run_tool_start(
    lua: &Lua,
    func: Function,
    tool: &str,
    input: Value,
    live: LiveCtx,
    ctx: Box<LuaCtx>,
) {
    let mut cell = TaskCell::new(ctx.cancel.clone(), None, Some(live));
    cell.lineage.session = ctx.session();
    let scope = TaskScope::new(lua, cell);
    let run = async {
        let input_lua = json_to_lua(lua, &input)?;
        let ctx_ud = lua.create_userdata(*ctx)?;
        func.call_async::<LuaValue>((input_lua, ctx_ud)).await
    };
    if let Err(e) = scope.scope_future(run).await {
        tracing::warn!(tool, error = %e, "start callback failed");
    }
}

/// Two layers of deadline enforcement: the watchdog interrupt catches
/// tight CPU loops, the dispatch loop catches I/O waits.
#[allow(clippy::too_many_arguments)]
async fn run_tool_call(
    lua: Lua,
    plugin: Arc<str>,
    tool: Arc<str>,
    input: Value,
    mut ctx: Box<LuaCtx>,
    deadline: Option<Instant>,
    live: Option<LiveCtx>,
    live_tasks: LiveTasks,
    warm_tools: WarmTools,
    plugins: PluginMap,
    shutdown: Arc<AtomicBool>,
    answer: Rc<CallAnswer>,
) -> ToolCallReply {
    let handler: Function = {
        let plugins_ref = plugins.borrow();
        let Some(owner) = plugins_ref.get(&*plugin) else {
            return ToolCallReply::err(format!("plugin not loaded: {plugin}"));
        };
        let Some(tool_keys) = owner.tools.get(&*tool) else {
            return ToolCallReply::err(format!("tool not found: {tool}"));
        };
        match lua.registry_value(&tool_keys.handler) {
            Ok(f) => f,
            Err(e) => return ToolCallReply::err(strip_traceback(&e)),
        }
    };
    if shutdown.load(Ordering::Acquire) {
        return ToolCallReply::err("plugin host shutting down");
    }

    let (finish_tx, mut finish_rx) = oneshot::channel::<ToolCallReply>();
    ctx.finish_tx = Mutex::new(Some(finish_tx));
    let cancel = ctx.cancel.clone();

    let input_lua = match json_to_lua(&lua, &input) {
        Ok(v) => v,
        Err(e) => return ToolCallReply::err(strip_traceback(&e)),
    };
    let session = ctx.session();
    let agent = ctx.agent();
    let live_sink = agent.and_then(|a| a.live_sink.clone());
    let call = agent.and_then(|a| a.call.clone());
    let chat = agent
        .and_then(|a| a.session_id.as_ref())
        .map(SessionRef::id);
    let mailbox = agent.and_then(|a| a.mailbox.clone());
    let events = agent.map(|a| a.event_tx.clone());
    let subagent = agent.is_some_and(|a| a.task_id.is_some());
    let ctx_ud = match lua.create_userdata(*ctx) {
        Ok(u) => u,
        Err(e) => return ToolCallReply::err(strip_traceback(&e)),
    };

    let live_id = live.as_ref().map(|l| l.tool_use_id.clone());
    let mut cell = TaskCell::new(cancel.clone(), deadline, live);
    cell.live_sink = live_sink;
    cell.lineage.session = session;
    cell.call = call;
    let scope = TaskScope::new(&lua, cell);
    let handle = Arc::clone(scope.handle());

    let async_thread = handler.call_async::<LuaValue>((input_lua, ctx_ud));
    let task = live_id.map(|id| {
        Rc::new(LiveTask {
            id,
            handle: Arc::clone(&handle),
            plugin: Arc::clone(&plugin),
            tool: Arc::clone(&tool),
            input,
            chat,
            mailbox,
            events,
            subagent,
            answer,
            move_lock: AsyncMutex::new(()),
        })
    });
    if let Some(task) = &task {
        live_tasks.borrow_mut().push(Rc::clone(task));
    }

    let call_future = scope.scope_future(async {
        match until_abandoned(async_thread, &handle)
            .await
            .unwrap_or_else(|msg| Err(mlua::Error::runtime(msg)))
        {
            Ok(LuaValue::Nil) => {
                let (live, sink) = {
                    let cell = lock_cell(&handle);
                    (cell.live.clone(), cell.live_sink.clone())
                };
                if let Some(buf) = resolve_root_buf(&handle) {
                    if let Some(live) = live {
                        let _ = live.event_tx.send(maki_agent::AgentEvent::LiveToolBuf {
                            id: live.tool_use_id.clone(),
                            body: Arc::clone(&buf),
                        });
                    }
                    if let Some(sink) = sink {
                        let _ = sink.send(ToolLive::Buf(buf));
                    }
                }
                dispatch_async(&lua, Arc::clone(&handle), &plugin, &tool, finish_rx).await
            }
            Ok(val) => {
                if let Some(buf) = crate::api::ui::buf::buf_from_reply(&val) {
                    lock_cell(&handle).root_buf = Some(buf);
                }
                ToolCallReply::from_lua_value(&lua, &val)
            }
            // Bound before the `and_then` so the guard drops before the
            // hooks run: they lock the same cell.
            Err(e) => {
                let kill = lock_cell(&handle).doomed(Instant::now());
                match kill.and_then(|reason| cancel_hook_reply(&lua, &handle, &mut finish_rx, reason)) {
                    // The reply wins, but a doom-window error is still the
                    // only trace of a plugin bug that raised on its way out.
                    Some(reply) => {
                        tracing::debug!(%tool, error = %strip_traceback(&e), "handler error superseded by cancel hook reply");
                        reply
                    }
                    // A handler the deadline caught before it set up its
                    // hooks reads the way the dispatch loop words a timeout.
                    None if kill == Some(KillReason::Deadline) => {
                        tracing::debug!(%tool, error = %strip_traceback(&e), "handler abandoned at its deadline");
                        timeout_reply(&handle, &plugin, &tool)
                    }
                    None => ToolCallReply::err(strip_traceback(&e)),
                }
            }
        }
    });

    // `tool.rs` timeout is the absolute backstop. The dispatch loop and
    // watchdog interrupt enforce the per-plugin deadline from TaskCell.
    // Never ready, so the call is not dropped once its deadline has moved it.
    let expired = async {
        expire_to_background(&lua, &handle, task.as_deref(), &plugins).await;
        pending().await
    };
    let reply = tokio::select! {
        biased;
        reply = call_future => reply,
        reply = expired => reply,
    };
    if let Some(task) = &task {
        live_tasks
            .borrow_mut()
            .retain(|live| !Rc::ptr_eq(live, task));
        // Best-effort cache: any tool with a root buf can serve clicks.
        if let Some(root) = resolve_root_buf(&handle) {
            // A fresh cell, because the original's cancel token and
            // deadline are stale: the watchdog interrupt would use them to
            // kill warm clicks.
            let mut cell = TaskCell::new(CancelToken::none(), None, None);
            cell.root_buf = Some(Arc::clone(&root));
            let mut warm = warm_tools.borrow_mut();
            warm.push_back(WarmTool {
                chat: task.chat,
                id: task.id.clone(),
                handle: Arc::new(Mutex::new(cell)),
                _claim: scope.bufs_claim(),
                ui: spawn_warm_view(task.id.clone(), root),
            });
            if warm.len() > WARM_TOOL_CAP {
                warm.pop_front();
            }
        }
    }
    drop(scope);
    reply
}

pub(crate) struct LuaThread {
    pub tx: UnboundedSender<Request>,
    pub prio_tx: UnboundedSender<Request>,
    pub moves: UnboundedSender<MoveRequest>,
    /// Shared with the runtime on the Lua thread, so a handle can answer "is
    /// anyone layering this" without a roundtrip.
    pub layered: Arc<LayeredTools>,
    /// Shared with the runtime too: Esc on a plugin task closes its session
    /// from the event loop, with no Lua-thread hop.
    pub background: BackgroundTasks,
    pub join: Option<JoinHandle<()>>,
    pub shutdown: Arc<AtomicBool>,
    pub command_reader: LuaCommandReader,
    pub keymap_reader: KeymapReader,
    pub hint_reader: crate::api::util::command::HintReader,
    pub input_rules_reader: InputRulesReader,
    pub ui_action_rx: Option<UnboundedReceiver<UiAction>>,
    /// Whether an event loop took `ui_action_rx`. True from the start on a
    /// host without a UI, where nothing ever will.
    pub ui_claimed: Arc<AtomicBool>,
    pub ui_waker: UiWaker,
    /// What [`load_user_source`] found on the Lua thread, for the host to
    /// report.
    pub key_lint: KeyLint,
}

/// Lua lives on its own OS thread (no Send needed). A [`LocalSet`] driven
/// by the process runtime runs the async work, load/clear requests wait for
/// in-flight tools.
pub fn spawn(
    registry: Arc<ToolRegistry>,
    interaction: Interaction,
    jit: bool,
    plugin_rules: Arc<PluginRuleStore>,
) -> Result<LuaThread, PluginError> {
    let (tx, mut rx) = unbounded_channel::<Request>();
    let (prio_tx, mut prio_rx) = unbounded_channel::<Request>();
    let prio_tx_thread = prio_tx.clone();
    let (moves, move_requests) = unbounded_channel::<MoveRequest>();
    let moves_thread = moves.clone();
    let tx_clone = tx.clone();
    let layered: Arc<LayeredTools> = Arc::default();
    let layered_thread = Arc::clone(&layered);
    let shutdown: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let shutdown_thread = Arc::clone(&shutdown);
    let (init_tx, init_rx) = sync_channel::<Result<(), PluginError>>(1);
    let (ui_action_tx, ui_action_rx) = unbounded_channel::<UiAction>();
    let ui_claimed = Arc::new(AtomicBool::new(interaction == Interaction::None));
    let ui_claimed_thread = Arc::clone(&ui_claimed);
    let ui_action_tx = (interaction != Interaction::None).then_some(ui_action_tx);
    let ui_waker = UiWaker::default();
    let ui_waker_thread = ui_waker.clone();
    let (keymap_writer, keymap_reader) = KeymapWriter::new();
    let (command_writer, command_reader) = LuaCommandWriter::new(keymap_writer.changed.clone());
    let (hint_writer, hint_reader) = HintWriter::new(keymap_writer.changed.clone());
    let (input_rule_store, input_rules_reader) = InputRuleStore::new();
    let key_lint = KeyLint::default();
    let key_lint_thread = key_lint.clone();
    let background = BackgroundTasks::default();
    let background_thread = background.clone();
    // The file index outlives any one plugin host, so the walks a host
    // rebuilt by `/reload` is waiting on are the ones the old host started.
    publish_walks(EventHandle::from_tx(tx.clone()));

    let runtime = Handle::current();
    let handle = thread::Builder::new()
        .name("maki-lua".to_owned())
        .spawn(move || {
            // The VM's drops and `__gc` may spawn or wake tasks after the
            // request loop has returned, so the thread stays inside the
            // runtime for its whole life.
            let _runtime = runtime.enter();
            let mut rt = match LuaRuntime::new(
                registry,
                tx_clone,
                shutdown_thread,
                ui_action_tx,
                command_writer,
                keymap_writer,
                hint_writer,
                jit,
                plugin_rules,
                layered_thread,
            ) {
                Ok(r) => {
                    r.lua.set_app_data(ClientScreens::default());
                    r.lua.set_app_data(key_lint_thread);
                    r.lua.set_app_data(background_thread);
                    r.lua.set_app_data(input_rule_store);
                    r.lua.set_app_data(ui_waker_thread);
                    let _ = init_tx.send(Ok(()));
                    r
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };

            rt.lua.set_app_data(ProviderRequests(prio_tx_thread));
            rt.lua.set_app_data(Moves(moves_thread));

            // Dropped on the way out, which ends every task still on it with
            // the host: moved calls, job deliveries, plugin tasks.
            let local = LocalSet::new();
            local.spawn_local(serve_moves(
                rt.lua.clone(),
                Rc::clone(&rt.live_tasks),
                Rc::clone(&rt.plugins),
                move_requests,
            ));
            local.spawn_local(owed_paints(&rt.lua).serve());
            {
                let lua = rt.lua.clone();
                local.spawn_local(async move {
                    // One task per job, so a callback parked on a prompt or a
                    // request holds back only its own job's events.
                    let mut delivering = HashMap::<u32, LocalJoinHandle<()>>::new();
                    let mut jobs_changed = with_jobs(&lua, |s| s.subscribe());
                    jobs_changed.mark_changed();
                    while jobs_changed.changed().await.is_ok() {
                        delivering.retain(|_, task| !task.is_finished());
                        for job_id in with_jobs(&lua, |s| s.plugin_jobs_with_events()) {
                            delivering
                                .entry(job_id)
                                .or_insert_with(|| spawn_local(deliver_job(lua.clone(), job_id)));
                        }
                    }
                });
            }
            let gate = Rc::new(InflightGate::new(rt.lua.clone()));
            let restores = closed_tracker();
            let (hook_tx, mut hook_rx) = unbounded_channel::<HostHook>();
            {
                let lua = rt.lua.clone();
                let gate = Rc::clone(&gate);
                local.spawn_local(async move {
                    while let Some(hook) = hook_rx.recv().await {
                        // Holds the drain barrier so a plugin reload waiting
                        // on `drain_barrier` cannot land mid-handler.
                        let _guard = GateGuard::hold_only(&gate);
                        run_host_hook(&lua, hook).await;
                    }
                });
            }
            let mut spawn_rx = rt
                .lua
                .app_data_ref::<SpawnQueue>()
                .expect("spawn queue installed at init")
                .rx
                .take();
            let mut defer_rx = rt
                .lua
                .app_data_ref::<DeferQueue>()
                .expect("defer queue installed at init")
                .rx
                .take();

            let mut codegen_armed = false;

            runtime.block_on(local.run_until(async {
                loop {
                    while let Ok(task) = try_recv(&mut spawn_rx) {
                        spawn_async_task(&rt.lua, &gate, task);
                    }
                    while let Ok(cb) = try_recv(&mut defer_rx) {
                        spawn_deferred_callback(&rt.lua, &gate, &ui_claimed_thread, cb);
                    }
                    // Nothing to serve, so spend the lull on native codegen.
                    // One chunk per pass with a yield in between, so no request
                    // or spawned task ever waits for more than a single chunk.
                    if codegen_armed
                        && prio_rx.is_empty()
                        && rx.is_empty()
                        && spawn_rx.is_empty()
                        && rt.codegen_step()
                    {
                        yield_now().await;
                        continue;
                    }
                    // Biased: user-initiated requests (commands, keybinds) jump
                    // ahead of bulk work like session restores so the UI stays
                    // snappy, and queued `maki.async.run` tasks jump ahead of
                    // plain requests. `defer_rx` is selected on so a queued
                    // `maki.defer_fn` wakes the loop instead of stalling
                    // behind the next unrelated request.
                    let next = tokio::select! {
                        biased;
                        msg = prio_rx.recv() => msg.map(Some),
                        Some(task) = spawn_rx.recv() => {
                            spawn_async_task(&rt.lua, &gate, task);
                            Some(None)
                        }
                        Some(cb) = defer_rx.recv() => {
                            spawn_deferred_callback(&rt.lua, &gate, &ui_claimed_thread, cb);
                            Some(None)
                        }
                        msg = rx.recv() => msg.map(Some),
                    };
                    let msg = match next {
                        Some(Some(m)) => m,
                        Some(None) => {
                            yield_now().await;
                            continue;
                        }
                        None => break,
                    };
                    match msg {
                        Request::Shutdown => break,
                        Request::WarmJit => codegen_armed = true,
                        Request::InstallSessionSnapshot {
                            session,
                            provider,
                            focused,
                        } => SessionSnapshots::install_on(&rt.lua, session, provider, focused),
                        Request::LoadSource {
                            name,
                            chunks,
                            context,
                            reply,
                        } => {
                            drain_barrier(&rt.lua, &gate, &mut spawn_rx, &mut defer_rx).await;
                            let res = rt
                                .load_source(
                                    Arc::clone(&name),
                                    PluginLoad::Chunks(&chunks),
                                    context,
                                    None,
                                )
                                .await;
                            let _ = reply.send(res);
                        }
                        Request::CallProviderHook {
                            hook,
                            slot,
                            payload,
                            cancel,
                            deadline,
                            answer,
                        } => {
                            let lua = rt.lua.clone();
                            spawn_local(async move {
                                let returned = run_abandonable(
                                    &lua,
                                    cancel,
                                    deadline,
                                    crate::api::provider::run_hook(&lua, &hook, slot, payload),
                                )
                                .await
                                .unwrap_or_else(|why| Err(why.to_owned()));
                                answer(&lua, returned);
                            });
                        }
                        Request::CallTool {
                            plugin,
                            tool,
                            input,
                            ctx,
                            deadline,
                            reply,
                            live,
                            nested,
                        } => {
                            let lua = rt.lua.clone();
                            let plugins = Rc::clone(&rt.plugins);
                            let live_tasks = Rc::clone(&rt.live_tasks);
                            let warm_tools = Rc::clone(&rt.warm_tools);
                            let shutdown_ref = Arc::clone(&rt.shutdown);
                            let g = Rc::clone(&gate);
                            let cancel = ctx.cancel.clone();
                            let call = ctx.agent().and_then(|agent| agent.call.clone());
                            spawn_local(async move {
                                let _hold = nested.then(|| DrainHold::under(&g, call.clone()));
                                let slot = if nested {
                                    None
                                } else {
                                    match g.acquire_before_abandoned(&cancel, deadline).await {
                                        Ok(guard) => Some(guard),
                                        Err(msg) => {
                                            let _ = reply.send(ToolCallReply::err(msg));
                                            return;
                                        }
                                    }
                                };
                                let live_id = live.as_ref().map(|l| l.tool_use_id.clone());
                                let answer = Rc::new(CallAnswer::new(reply, slot, live.clone()));
                                let res = covered(
                                    None,
                                    run_tool_call(
                                        lua.clone(),
                                        plugin,
                                        tool,
                                        input,
                                        ctx,
                                        deadline,
                                        live,
                                        live_tasks,
                                        warm_tools,
                                        plugins,
                                        shutdown_ref,
                                        Rc::clone(&answer),
                                    ),
                                )
                                .await;
                                // A nested call shares the scope, and with it the home, of
                                // the call it runs in.
                                let home = call
                                    .as_ref()
                                    .and_then(|call| call.home())
                                    .filter(|home| live_id.as_ref() == Some(&home.id));
                                answer.finish(&lua, home, res);
                            });
                        }
                        Request::TakePackOps { reply } => {
                            let ops = with_packs(&rt.lua, |packs| {
                                std::mem::take(&mut packs.pending)
                            });
                            let _ = reply.send(ops);
                        }
                        Request::SealPackOps { reply } => {
                            let ops = with_packs(&rt.lua, |packs| {
                                packs.drained = true;
                                std::mem::take(&mut packs.pending)
                            });
                            let _ = reply.send(ops);
                        }
                        Request::ClearPlugin { plugin, reply } => {
                            drain_barrier(&rt.lua, &gate, &mut spawn_rx, &mut defer_rx).await;
                            rt.clear_plugin(&plugin);
                            // The explicit unload: the one place a package's
                            // grant is released.
                            maki_providers::plugin::release_granted(&plugin);
                            let _ = reply.send(());
                        }
                        Request::RunPlanAction {
                            session,
                            generation,
                            row,
                            path,
                            parallel,
                            reply,
                        } => rt.run_plan_action(
                            &gate, session, generation, row, path, parallel, reply,
                        ),
                        Request::OpenPlanForm {
                            path,
                            session,
                            request,
                            rows,
                            reply,
                        } => {
                            // Spawned, not awaited: a layer may park, and
                            // every other session is waiting on this request
                            // loop.
                            let lua = rt.lua.clone();
                            let plugins = Rc::clone(&rt.plugins);
                            let gate = Rc::clone(&gate);
                            spawn_local(async move {
                                let (rows, handlers) =
                                    open_plan_form(&lua, &plugins, &gate, path, &session, rows)
                                        .await
                                        .unzip();
                                let menu = rows.map(|rows| PlanMenu {
                                    generation: request,
                                    rows,
                                });
                                // No await after send: newer requests drop this receiver first.
                                if reply.send(menu).is_ok() {
                                    install_row_handlers(
                                        &lua,
                                        session,
                                        request,
                                        handlers.unwrap_or_default(),
                                    );
                                }
                            });
                        }
                        Request::RunCommand {
                            plugin,
                            command,
                            args,
                            depth,
                            caller,
                        } => {
                            let handler_fn =
                                rt.lua.app_data_ref::<CommandHandlerMap>().and_then(|m| {
                                    let entry = m.get(&plugin)?.get(&command)?;
                                    rt.lua.registry_value::<Function>(&entry.handler).ok()
                                });
                            if let Some(func) = handler_fn {
                                let lua = rt.lua.clone();
                                spawn_local(async move {
                                    let run = async {
                                        let opts = lua.create_table()?;
                                        opts.set(
                                            "fargs",
                                            lua.create_sequence_from(args.split_whitespace())?,
                                        )?;
                                        opts.set("args", args)?;
                                        func.call_async::<()>(opts).await
                                    };
                                    let lineage = Lineage::of_command(depth, caller.as_ref());
                                    if let Err(e) = run_command_under(&lua, lineage, run).await {
                                        tracing::warn!(plugin = %plugin, command = %command, error = %e, "command handler failed");
                                    }
                                    report_command_done(&lua, caller);
                                });
                            } else {
                                report_command_done(&rt.lua, caller);
                            }
                        }
                        Request::ClientScreen { client, size } => {
                            if let Some(mut screens) = rt.lua.app_data_mut::<ClientScreens>() {
                                match size {
                                    Some(size) => screens.0.insert(client, size),
                                    None => screens.0.remove(&client),
                                };
                            }
                        }
                        Request::ComputeHeader {
                            plugin,
                            tool,
                            input,
                            reply,
                        } => {
                            let res =
                                compute_header(&rt.lua, &rt.plugins, &plugin, &tool, input).await;
                            let _ = reply.send(res);
                        }
                        Request::ComputePermissionScopes {
                            plugin,
                            tool,
                            input,
                            reply,
                        } => {
                            let res = rt.compute_permission_scopes(&plugin, &tool, input).await;
                            let _ = reply.send(res);
                        }
                        Request::RunHook { run, reply } => {
                            // Spawned rather than awaited: a layer may park,
                            // and every other session is waiting on this
                            // request loop.
                            let lua = rt.lua.clone();
                            let plugins = Rc::clone(&rt.plugins);
                            let gate = Rc::clone(&gate);
                            spawn_local(async move {
                                let verdict = run_hook(&lua, &plugins, &gate, run).await;
                                let _ = reply.send(verdict);
                            });
                        }
                        Request::RunPrompt { run, reply } => {
                            let lua = rt.lua.clone();
                            let plugins = Rc::clone(&rt.plugins);
                            let gate = Rc::clone(&gate);
                            spawn_local(async move {
                                let answer = run_prompt(&lua, &plugins, &gate, run).await;
                                let _ = reply.send(answer);
                            });
                        }
                        Request::RunCompact { run, reply } => {
                            let lua = rt.lua.clone();
                            let plugins = Rc::clone(&rt.plugins);
                            let gate = Rc::clone(&gate);
                            spawn_local(async move {
                                let _paced = GateGuard::new(&gate, None, None);
                                let allow_layer =
                                    layer_delegation(&lua, &plugins, AGENT_SLOT_COST);
                                let state = CompactState::new(run.job, run.ctx);
                                let chain = run_compact(&lua, &allow_layer, &state);
                                let answer = run_abandonable(&lua, run.cancel, None, chain)
                                    .await
                                    .ok()
                                    .flatten();
                                state.close(&lua);
                                let _ = reply.send(answer);
                            });
                        }
                        Request::RunInitLua {
                            source,
                            scope,
                            plugin_dir,
                            reply,
                        } => {
                            drain_barrier(&rt.lua, &gate, &mut spawn_rx, &mut defer_rx).await;
                            let res = rt.run_init_lua(&source, scope, plugin_dir).await;
                            let _ = reply.send(res);
                        }
                        Request::CollectPromptSlots { session, reply } => {
                            // Spawned rather than awaited: a callback may park, or
                            // wait for a task or a timer that only this loop starts.
                            // A reload still waits for it.
                            let hold = GateGuard::hold_only(&gate);
                            let lua = rt.lua.clone();
                            spawn_local(async move {
                                let _hold = hold;
                                let session = session.as_deref();
                                let slots = LuaRuntime::collect_prompt_slots(&lua, session).await;
                                let _ = reply.send(slots);
                            });
                        }
                        Request::CollectPluginOptions { reply } => {
                            let _ = reply.send(collect_plugin_options(&rt.lua));
                        }
                        Request::CollectPackages { reply } => {
                            let declared = with_packs(&rt.lua, |packs| packs.specs.clone());
                            let _ = reply.send(declared);
                        }
                        Request::CollectPackageContext { reply } => {
                            let context = with_packs(&rt.lua, |packs| {
                                (packs.specs.clone(), packs.active.clone())
                            });
                            let _ = reply.send(context);
                        }
                        Request::RunPackLoader {
                            declared,
                            context,
                            reply,
                        } => {
                            drain_barrier(&rt.lua, &gate, &mut spawn_rx, &mut defer_rx).await;
                            let result = rt.run_pack_loader(declared, context).await;
                            let _ = reply.send(result);
                        }
                        Request::RestoreToolAsync { item, event_tx } => {
                            spawn_restore(&gate, &restores, &rt, item, event_tx);
                        }
                        Request::RestoreComplete { flag } => {
                            release_once_restored(&restores, flag);
                        }
                        Request::ClickTool {
                            chat,
                            tool_use_id,
                            row,
                            answer,
                        } => rt.click_tool(&gate, &restores, chat, tool_use_id, row, answer),
                        Request::FireAutocmd {
                            event,
                            data,
                            message,
                            session,
                        } => {
                            let _ = hook_tx.send(HostHook::Autocmd(Box::new(HostAutocmd {
                                event,
                                data,
                                message,
                                session,
                            })));
                        }
                        Request::EndSession(end) => {
                            // Read here, in order with the installs, so a
                            // session reopened before this end is handled
                            // keeps its own.
                            let snapshot = rt
                                .lua
                                .app_data_ref::<SessionSnapshots>()
                                .and_then(|hosted| hosted.install_of(end.session));
                            let _ = hook_tx.send(HostHook::EndSession { end, snapshot });
                        }
                        Request::FlushHostHooks(reply) => {
                            let _ = hook_tx.send(HostHook::Flush(reply));
                        }
                        Request::Describe {
                            plugin,
                            tool,
                            dctx,
                            reply,
                        } => {
                            let _ = reply
                                .send(run_describe(&rt.lua, &rt.plugins, &plugin, &tool, &dctx));
                        }
                        Request::StartTool {
                            plugin,
                            tool,
                            input,
                            live,
                            ctx,
                            reply,
                            nested,
                        } => {
                            let func = {
                                let plugins = rt.plugins.borrow();
                                plugins
                                    .get(&*plugin)
                                    .and_then(|owner| owner.tools.get(&*tool))
                                    .and_then(|tk| tk.start.as_ref())
                                    .and_then(|key| rt.lua.registry_value::<Function>(key).ok())
                            };
                            let Some(func) = func else {
                                let _ = reply.send(());
                                continue;
                            };
                            let lua = rt.lua.clone();
                            let g = Rc::clone(&gate);
                            let call = ctx.agent().and_then(|agent| agent.call.clone());
                            spawn_local(async move {
                                let _hold = nested.then(|| DrainHold::under(&g, call));
                                let slot = match nested {
                                    true => None,
                                    false => Some(g.acquire().await),
                                };
                                covered(slot, run_tool_start(&lua, func, &tool, input, live, ctx))
                                    .await;
                                let _ = reply.send(());
                            });
                        }
                        Request::RunKeybindCallback { ticket } if ticket.caller().is_some() => {
                            let (lua, gate) = (rt.lua.clone(), Rc::clone(&gate));
                            spawn_local(async move {
                                let ticket = with_input_of_this_process(&lua, ticket).await;
                                spawn_keybind_callback(&lua, &gate, ticket);
                            });
                        }
                        Request::RunKeybindCallback { ticket } => {
                            spawn_keybind_callback(&rt.lua, &gate, ticket);
                        }
                    }
                }
            }));
            BackgroundTasks::of(&rt.lua).lose_all();
            // Clones of the host (`EventHandle`, `LuaTool`) can still hold
            // a live sender. Dropping the receivers frees the queued
            // requests, so their reply channels drop and no caller blocks on
            // a dead host.
            drop((rx, prio_rx));
            // Each pooled client owns a connection pool.
            // Nothing else hands them back, so a host that fetched once would
            // keep its sockets open for the rest of the process.
            crate::api::net::clear_client_pool();
        })
        .map_err(|e| PluginError::Io {
            path: PathBuf::from("lua-thread"),
            source: e,
        })?;

    init_rx.recv().map_err(|_| PluginError::Lua {
        plugin: "<init>".to_owned(),
        source: mlua::Error::runtime("lua thread exited before init completed"),
    })??;

    Ok(LuaThread {
        tx,
        prio_tx,
        moves,
        layered,
        background,
        join: Some(handle),
        shutdown,
        command_reader,
        keymap_reader,
        hint_reader,
        input_rules_reader,
        ui_action_rx: Some(ui_action_rx),
        ui_claimed,
        ui_waker,
        key_lint,
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use maki_agent::MovedTrigger;
    use maki_agent::cancel::CancelTrigger;

    use super::*;

    pub(crate) const MOVED_CALL_ID: &str = "toolu_moved";
    const MOVED_PLUGIN: &str = "batch";

    pub(crate) fn moved_home() -> TaskHome {
        TaskHome {
            chat: MakiId::generate(),
            id: MOVED_CALL_ID.to_owned(),
            plugin: Arc::from(MOVED_PLUGIN),
        }
    }

    /// A model call, moved or not. Hold on to the triggers it hands back:
    /// dropping one fires it, and the call would read as cancelled.
    pub(crate) fn call_scope(moved: bool) -> (Arc<CallScope>, CancelTrigger, Option<MovedTrigger>) {
        let (run_trigger, run) = CancelToken::new();
        let call = Arc::new(CallScope::new(MOVED_CALL_ID.to_owned(), &run));
        let task_trigger = moved.then(|| call.move_to(moved_home()).expect("first move"));
        (call, run_trigger, task_trigger)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::test_support::{MOVED_CALL_ID, call_scope, moved_home};
    use super::*;
    use crate::api::agent::PromptSettle;
    use crate::api::card::OwedPaints;
    use crate::api::card::test_support::busy_painter;
    use crate::api::tool::ToolCallReply;
    use crate::api::ui::buf::{click_fn, default_click};
    use crate::api::ui::win::{WinHandle, WinSender};
    use crate::api::util::command::{WinCommand, WinEvent};
    use crate::api::util::dispatch::{DepthGuard, MAX_HOOK_DEPTH, Reentry};
    use crate::background::tests::{entry, live};
    use crate::jobs::JobSpec;
    use crate::loader::HOST_RUNTIME;
    use futures::FutureExt;
    use maki_agent::agent::{CompactJob, CompactLink, CompactReason};
    use maki_agent::cancel::CancelTrigger;
    use maki_agent::{AgentEvent, event_stream};
    use std::future::poll_fn;
    use std::iter;
    use std::task::{Context, Poll, Wake, Waker};
    use test_case::test_case;
    use tokio::sync::Notify;

    fn make_buf_handle(text: &str) -> BufHandle {
        let buf = Arc::new(maki_agent::SharedBuf::new());
        buf.append(SnapshotLine {
            spans: vec![SnapshotSpan {
                text: text.into(),
                style: SpanStyle::Default,
            }],
            layout: None,
        });
        BufHandle::foreign(buf)
    }

    fn test_lua() -> Lua {
        let lua = Lua::new();
        lua.set_app_data(BufferStore::default());
        lua
    }

    /// A job printing faster than we deliver never runs its channel dry, so the
    /// last pass a scope makes before reaping it has to stop on its own.
    #[tokio::test]
    async fn the_bounded_drain_stops_on_an_endless_stream() {
        let lua = test_lua();
        let mut offered = 0usize;
        deliver_pending(&lua, FINAL_DRAIN_BUDGET, || {
            offered += 1;
            (offered <= FINAL_DRAIN_BUDGET * 2).then(|| (1, JobEvent::Stdout("spam".into())))
        })
        .await;
        assert_eq!(offered, FINAL_DRAIN_BUDGET);
    }

    #[test]
    fn from_lua_value_plain_string() {
        let lua = test_lua();
        let val = LuaValue::String(lua.create_string("ok").unwrap());
        let reply = ToolCallReply::from_lua_value(&lua, &val);
        assert_eq!(reply.result, Ok("ok".to_string()));
        assert!(reply.live_buf.is_none());
        assert!(reply.header.is_none());
    }

    #[test]
    fn from_lua_value_table_with_body_and_header() {
        let lua = test_lua();
        let body_handle = lua.create_userdata(make_buf_handle("body line")).unwrap();
        let hdr_handle = lua.create_userdata(make_buf_handle("hdr line")).unwrap();
        let t = lua.create_table().unwrap();
        t.set("llm_output", "text").unwrap();
        t.set("body", body_handle).unwrap();
        t.set("header", hdr_handle).unwrap();
        let reply = ToolCallReply::from_lua_value(&lua, &LuaValue::Table(t));
        assert_eq!(reply.result, Ok("text".to_string()));
        assert_eq!(
            reply.live_buf.unwrap().take().first_line_text(),
            "body line"
        );
        assert_eq!(reply.header.unwrap().first_line_text(), "hdr line");
    }

    #[test]
    fn from_lua_value_missing_llm_output_still_extracts_body() {
        let lua = test_lua();
        let t = lua.create_table().unwrap();
        t.set("body", lua.create_userdata(make_buf_handle("x")).unwrap())
            .unwrap();
        let reply = ToolCallReply::from_lua_value(&lua, &LuaValue::Table(t));
        assert!(reply.result.is_err());
        assert!(reply.live_buf.is_some());
    }

    #[test]
    fn task_scope_clears_bufs_on_drop() {
        let lua = Lua::new();
        let scope = TaskScope::new(&lua, task_cell(None));
        let handle = Arc::clone(scope.handle());
        lock_cell(&handle).bufs.create_live();
        assert!(lock_cell(&handle).bufs.live_buf().is_some());
        drop(scope);
        assert!(lock_cell(&handle).bufs.live_buf().is_none());
    }

    #[test]
    fn task_scope_clears_only_its_jobs_on_drop() {
        let _runtime = HOST_RUNTIME.enter();
        let lua = Lua::new();
        let scope = TaskScope::new(&lua, task_cell(None));
        let task_owner = JobOwner::Task(lock_cell(scope.handle()).id);
        let plugin_owner = JobOwner::Plugin(Arc::from("test-plugin"));
        with_jobs(&lua, |store| {
            store
                .start(JobSpec::new(task_owner.clone(), "exit 0"))
                .unwrap();
            store
                .start(JobSpec::new(plugin_owner.clone(), "exit 0"))
                .unwrap();
        });

        drop(scope);

        with_jobs(&lua, |store| {
            assert!(store.is_empty(&task_owner));
            assert!(!store.is_empty(&plugin_owner));
            store.kill_owner(&lua, &plugin_owner);
        });
    }

    /// Can't exit while a test runs, so only the code under test ends it.
    const SLEEPING_JOB: &str = "sleep 600";
    const TEST_PLUGIN: &str = "test-plugin";
    const TEST_CLIENT: &str = "test-client";
    const DEPTH_SEAM: &str = "seam";

    /// Every type Lua can own whose `Drop` gives something back.
    enum LuaOwned {
        WaitLease,
        DepthGuard,
        TaskScope,
        PendingLoad,
        Waiting,
        HighlightWait,
        Painter,
        CompactState,
        WinHandle,
        UnreadKey,
        PromptSettle,
    }

    const TEST_MODULE: &str = "slow";
    const OUTER_MODULE: &str = "outer";

    /// Frees `value` the way the collector frees a coroutine parked on it:
    /// inside `collect_userdata`, where any VM call aborts the process.
    fn drop_in_collector<T: MaybeSend + 'static>(lua: &Lua, value: T) {
        let owner = lua
            .create_function(move |_, ()| {
                let _held = &value;
                Ok(())
            })
            .unwrap();
        drop(owner);
        lua.gc_collect().unwrap();
        lua.gc_collect().unwrap();
    }

    #[test_case(LuaOwned::WaitLease ; "wait_lease")]
    #[test_case(LuaOwned::DepthGuard ; "depth_guard")]
    #[test_case(LuaOwned::TaskScope ; "task_scope")]
    #[test_case(LuaOwned::PendingLoad ; "pending_load")]
    #[test_case(LuaOwned::Waiting ; "waiting")]
    #[test_case(LuaOwned::HighlightWait ; "highlight_wait")]
    #[test_case(LuaOwned::Painter ; "painter")]
    #[test_case(LuaOwned::CompactState ; "compact_state")]
    #[test_case(LuaOwned::WinHandle ; "win_handle")]
    #[test_case(LuaOwned::UnreadKey ; "unread_key")]
    #[test_case(LuaOwned::PromptSettle ; "prompt_settle")]
    fn dropped_by_collector_releases_its_hold(owned: LuaOwned) {
        let _runtime = HOST_RUNTIME.enter();
        let lua = Lua::new();
        match owned {
            LuaOwned::WaitLease => {
                let owner = JobOwner::Plugin(Arc::from(TEST_PLUGIN));
                let id = with_jobs(&lua, |store| store.start(JobSpec::new(owner, SLEEPING_JOB)))
                    .unwrap();
                let lease = || with_jobs(&lua, |store| store.lease_events(id, None, TEST_PLUGIN));

                drop_in_collector(&lua, lease().unwrap());

                assert!(lease().is_some(), "the job must be free to wait on again");
            }
            LuaOwned::DepthGuard => {
                let enter = || DepthGuard::enter(&lua, DEPTH_SEAM, DEPTH_SEAM, Reentry::Vm);

                drop_in_collector(&lua, enter().unwrap());

                let reentered: Result<Vec<_>, _> = (0..MAX_HOOK_DEPTH).map(|_| enter()).collect();
                assert!(reentered.is_ok(), "the depth must be given back");
            }
            LuaOwned::TaskScope => {
                let scope = TaskScope::new(&lua, task_cell(None));
                let handle = Arc::clone(scope.handle());
                let owner = JobOwner::Task(lock_cell(&handle).id);
                with_jobs(&lua, |store| {
                    store.start(JobSpec::new(owner.clone(), SLEEPING_JOB))
                })
                .unwrap();
                let hook = lua.create_function(|_, ()| Ok(())).unwrap();
                let key = lua.create_registry_value(hook).unwrap();
                lock_cell(&handle).cancel_hooks.push(key);
                let changed = with_jobs(&lua, |store| store.subscribe());

                drop_in_collector(&lua, scope);

                assert!(changed.has_changed().unwrap(), "the job pump must wake");
                assert!(lock_cell(&handle).cancel_hooks.is_empty());
                assert!(
                    with_jobs(&lua, |store| store.is_empty(&owner)),
                    "the next store access must reap the task's jobs"
                );
            }
            LuaOwned::PendingLoad => {
                let loads = Arc::<ModuleLoads>::default();
                let pending = PendingLoad::start(&loads, &Arc::from(TEST_MODULE));
                let LoadState::Elsewhere(done, _waiting) = loads.state(TEST_MODULE) else {
                    panic!("the load must be pending");
                };
                let woken = done.notified();

                drop_in_collector(&lua, pending);

                assert!(woken.now_or_never().is_some(), "a waiter must wake");
                assert!(
                    matches!(loads.state(TEST_MODULE), LoadState::Absent),
                    "the module must be free to load again"
                );
            }
            LuaOwned::Waiting => {
                let loads = Arc::<ModuleLoads>::default();
                let outer = Arc::from(OUTER_MODULE);
                let _outer = PendingLoad::start(&loads, &outer);
                let _slow = PendingLoad::start(&loads, &Arc::from(TEST_MODULE));
                let waiting = {
                    let _frame = loads.enter(&outer);
                    let LoadState::Elsewhere(_, waiting) = loads.state(TEST_MODULE) else {
                        panic!("the load must be pending");
                    };
                    waiting
                };

                drop_in_collector(&lua, waiting);

                assert!(
                    loads.lock_pending()[OUTER_MODULE].waits_for.is_empty(),
                    "the wait must be taken back"
                );
            }
            LuaOwned::Painter => {
                let buf = Arc::new(SharedBuf::new());
                let changes = Arc::new(AtomicUsize::new(0));
                let counted = Arc::clone(&changes);
                buf.set_on_change(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                });
                let owed = OwedPaints::default();

                let observer = lua.create_function(|_, ()| Ok(())).unwrap();
                let painter = busy_painter(Arc::clone(&buf), owed.clone(), observer);
                let click = default_click(&buf, || lua.create_function(|_, ()| Ok(()))).unwrap();
                assert!(click_fn(&buf).is_some());
                drop_in_collector(&lua, (painter, click));
                assert!(click_fn(&buf).is_none());

                assert_eq!(
                    changes.load(Ordering::SeqCst),
                    0,
                    "a real watcher would call into the VM the sweep holds"
                );
                owed.paint();
                assert_eq!(changes.load(Ordering::SeqCst), 1, "the frame still lands");
            }
            LuaOwned::HighlightWait => {
                let mut cell = TaskCell::new(CancelToken::none(), Some(Instant::now()), None);
                cell.lane = Lane::Background;
                let handle = cell.into_handle();
                let wait = HighlightWait::start(&handle).expect("a background task waits");
                assert_eq!(
                    lock_cell(&handle).live_deadline(),
                    None,
                    "the wait holds it"
                );

                drop_in_collector(&lua, wait);

                assert!(
                    lock_cell(&handle).live_deadline().is_some(),
                    "the deadline must run again"
                );
            }
            LuaOwned::CompactState => {
                let (link, mut calls) = CompactLink::new();
                let job = CompactJob {
                    reason: CompactReason::Manual,
                    instructions: None,
                    model: String::new(),
                    usable: 0,
                    window: 0,
                    transcript: Arc::default(),
                    summarized: 0,
                    previous: None,
                    budget: None,
                    link,
                };
                let state = CompactState::new(job, Value::Null);
                state.open(&lua).unwrap();

                drop_in_collector(&lua, state);

                assert!(
                    matches!(calls.try_recv(), Err(TryRecvError::Closed)),
                    "the agent's wait must end"
                );
            }
            LuaOwned::WinHandle => {
                let (_events, event_rx) = unbounded_channel();
                let (cmd_tx, mut commands) = unbounded_channel();
                let sender = WinSender::new(cmd_tx, None);

                drop_in_collector(&lua, WinHandle::new(event_rx, sender, 0, 0, true));

                assert!(
                    matches!(commands.try_recv(), Ok(WinCommand::Close)),
                    "the window must hear the close"
                );
            }
            LuaOwned::UnreadKey => {
                let (events, event_rx) = unbounded_channel();
                let (cmd_tx, _commands) = unbounded_channel();
                let (taken, mut receipt) = unbounded_channel();
                let event = Box::new(WinEvent::Close);
                events.send(WinEvent::Typed { event, taken }).unwrap();
                let sender = WinSender::new(cmd_tx, None);

                drop_in_collector(&lua, WinHandle::new(event_rx, sender, 0, 0, true));

                assert_eq!(
                    receipt.recv().now_or_never(),
                    Some(None),
                    "the host must hear that nobody reads the key"
                );
            }
            LuaOwned::PromptSettle => {
                let (guard, mut events) = event_stream();
                let settle = PromptSettle::new(guard.sender(1), Arc::default());

                drop_in_collector(&lua, settle);

                let end = events.next().now_or_never().flatten();
                assert!(
                    matches!(end, Some(envelope) if matches!(envelope.event, AgentEvent::Error { .. })),
                    "the prompt's run must end"
                );
            }
        }
    }

    /// A restore queued behind a big batch can wait on the highlight thread
    /// long past its deadline. That wait must not count, or it loses its view.
    #[tokio::test(start_paused = true)]
    async fn a_highlight_wait_holds_off_the_deadline() {
        const ANSWER: u32 = 7;
        let mut cell = TaskCell::new(CancelToken::none(), Some(Instant::now()), None);
        cell.lane = Lane::Background;
        let handle = cell.into_handle();
        let highlighting = async {
            let wait = HighlightWait::start(&handle);
            sleep(Duration::from_secs(3600)).await;
            drop(wait);
            ANSWER
        };
        assert_eq!(until_abandoned(highlighting, &handle).await, Ok(ANSWER));
    }

    #[test]
    fn task_scope_drop_clears_buf_handler_slots() {
        let lua = Lua::new();
        let scope = TaskScope::new(&lua, task_cell(None));
        let handle = {
            let _active = scope.enter();
            let handle = BufHandle::scratch();
            lua.globals()
                .set("buf", lua.create_userdata(handle.clone()).unwrap())
                .unwrap();
            lua.load(
                r#"buf:on("click", function() end); buf:on("change", function() hit = true end)"#,
            )
            .exec()
            .unwrap();
            handle
        };
        let shared = Arc::clone(&handle.buf);
        shared.append(SnapshotLine::default());
        assert!(lua.globals().get::<bool>("hit").unwrap());
        assert!(click_fn(&shared).is_some());
        drop(scope);
        lua.globals().set("hit", false).unwrap();
        shared.append(SnapshotLine::default());
        assert!(!lua.globals().get::<bool>("hit").unwrap());
        assert!(click_fn(&shared).is_none());
    }

    fn task_cell(live: Option<LiveCtx>) -> TaskCell {
        TaskCell::new(CancelToken::none(), None, live)
    }

    #[test]
    fn with_live_ctx_follows_task_live_field() {
        let lua = Lua::new();

        let (tx, _rx) = unbounded_channel();
        let with_live = task_cell(Some(LiveCtx {
            event_tx: maki_agent::EventSender::new(tx, 0),
            tool_use_id: "tool_abc".into(),
        }));

        {
            let scope = TaskScope::new(&lua, task_cell(None));
            let _active = scope.enter();
            assert!(with_live_ctx(&lua, |_| ()).is_none());
        }

        let scope = TaskScope::new(&lua, with_live);
        let _active = scope.enter();
        assert_eq!(
            with_live_ctx(&lua, |ctx| ctx.tool_use_id.clone()).unwrap(),
            "tool_abc"
        );
    }

    #[test]
    fn defer_queue_cancels_only_the_doomed_plugins_timers() {
        let queue = DeferQueue::new();
        let (memory, other) = (Arc::from("memory"), Arc::from("other"));
        let doomed = queue.timer_token(&memory);
        let bystander = queue.timer_token(&other);

        queue.cancel_plugin("memory");

        assert!(doomed.is_cancelled());
        assert!(!bystander.is_cancelled());
        assert!(
            queue.timer_token(&memory).is_cancelled(),
            "a plugin on its way out sets no live timers"
        );

        queue.revive("memory");

        assert!(
            !queue.timer_token(&memory).is_cancelled(),
            "a plugin that loads again sets live timers"
        );
    }

    #[test]
    fn defer_queue_cancels_a_plugin_that_never_set_a_timer() {
        let queue = DeferQueue::new();
        let quiet: Arc<str> = Arc::from("quiet");

        queue.cancel_plugin(&quiet);

        assert!(queue.timer_token(&quiet).is_cancelled());
    }

    /// The clock is paused, so a timer still waiting lets the shorter timeout
    /// fire at once.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_timer_ends_at_once() {
        const STILL_WAITING: &str = "the stopped timer still holds its task";
        const FIRED_EARLY: &str = "the timer did not wait";
        LocalSet::new()
            .run_until(async {
                let lua = Lua::new();
                let cancel = CancellationToken::new();
                let timer = spawn_deferred_callback(
                    &lua,
                    &Rc::new(gate()),
                    &Arc::default(),
                    DeferredCallback {
                        func: lua.create_registry_value(true).unwrap(),
                        delay: Duration::from_secs(3600),
                        plugin: Arc::from("memory"),
                        cancel: cancel.clone(),
                        ceiling: None,
                    },
                );
                sleep(Duration::from_secs(1)).await;
                assert!(!timer.is_finished(), "{FIRED_EARLY}");

                cancel.cancel();

                timeout(Duration::from_secs(1), timer)
                    .await
                    .expect(STILL_WAITING)
                    .expect("the timer task panicked");
            })
            .await;
    }

    fn gate() -> InflightGate {
        InflightGate::new(Lua::new())
    }

    const MIB: usize = 1024 * 1024;
    const PACER_HEADROOM: usize = 4 * MIB;
    const PACER_LIVE: usize = 3 * MIB;
    const PACER_GARBAGE: usize = MIB;

    #[test]
    fn gc_pacer_rescans_a_big_live_heap_only_once_it_grows() {
        let lua = Lua::new();
        // Luau's own GC would free memory behind the pacer's back. A full
        // collect turns it back on, so it gets stopped again after each one.
        lua.gc_stop();
        let pacer = GcPacer::new(lua.clone(), lua.used_memory() + PACER_HEADROOM);
        let alloc = |global: &str, bytes: usize| {
            lua.load(format!("{global} = string.rep('x', {bytes})"))
                .exec()
                .unwrap()
        };

        alloc("live", PACER_LIVE);
        assert!(pacer.relieve_pressure(), "past halfway to the limit");
        lua.gc_stop();
        let live = lua.used_memory();
        assert!(!pacer.relieve_pressure(), "nothing grew since the collect");

        alloc("garbage", PACER_GARBAGE);
        lua.load("garbage = nil").exec().unwrap();
        assert!(pacer.relieve_pressure(), "garbage pushed past the new mark");
        assert!(
            lua.used_memory() < live + PACER_GARBAGE,
            "the garbage is gone, the live heap kept"
        );
    }

    #[tokio::test]
    async fn inflight_gate_drain_requires_all_guards_dropped() {
        wake_or_fail(LocalSet::new().run_until(async {
            let g = Rc::new(gate());
            let first = GateGuard::hold_only(&g);
            let second = GateGuard::hold_only(&g);
            let g2 = Rc::clone(&g);
            let waiter = spawn_local(async move { g2.drain().await });
            yield_now().await;
            assert!(!waiter.is_finished());
            drop(first);
            yield_now().await;
            assert!(!waiter.is_finished());
            drop(second);
            waiter.await.unwrap();
        }))
        .await;
    }

    /// Enough turns for anything not parked on a real wait to finish.
    const SETTLE_YIELDS: usize = 8;
    const STOP_TOOL: &str = "task_stop";

    #[tokio::test]
    async fn drain_lets_go_of_nested_work_once_its_call_moves() {
        wake_or_fail(LocalSet::new().run_until(async {
            let g = Rc::new(gate());
            let (call, _run, _) = call_scope(false);
            let _nested = DrainHold::under(&g, Some(Arc::clone(&call)));
            let g2 = Rc::clone(&g);
            let waiter = spawn_local(async move { g2.drain().await });
            for _ in 0..SETTLE_YIELDS {
                yield_now().await;
            }
            assert!(!waiter.is_finished());

            let _task = call.move_to(moved_home()).unwrap();
            waiter.await.unwrap();
        }))
        .await;
    }

    /// The watcher that would end the hold on a move is aborted with the
    /// hold, and the barrier has to see that too.
    #[tokio::test]
    async fn drain_lets_go_of_nested_work_once_its_hold_drops() {
        wake_or_fail(LocalSet::new().run_until(async {
            let g = Rc::new(gate());
            let (call, _run, _) = call_scope(false);
            let nested = DrainHold::under(&g, Some(Arc::clone(&call)));
            let g2 = Rc::clone(&g);
            let waiter = spawn_local(async move { g2.drain().await });
            for _ in 0..SETTLE_YIELDS {
                yield_now().await;
            }
            assert!(!waiter.is_finished());

            drop(nested);
            waiter.await.unwrap();
        }))
        .await;
    }

    /// The hook loop drops one hold and takes the next in the same poll. The
    /// barrier must not slip through that gap.
    #[tokio::test]
    async fn drain_waits_through_back_to_back_holds() {
        wake_or_fail(LocalSet::new().run_until(async {
            let g = Rc::new(gate());
            let (done_tx, done_rx) = oneshot::channel::<()>();
            let g2 = Rc::clone(&g);
            let chain = spawn_local(async move {
                let mut hold = GateGuard::hold_only(&g2);
                for _ in 0..SETTLE_YIELDS {
                    drop(hold);
                    hold = GateGuard::hold_only(&g2);
                    yield_now().await;
                }
                let _ = done_rx.await;
                drop(hold);
            });
            yield_now().await;
            let g3 = Rc::clone(&g);
            let waiter = spawn_local(async move { g3.drain().await });
            for _ in 0..2 * SETTLE_YIELDS {
                yield_now().await;
            }
            assert!(
                !waiter.is_finished(),
                "the barrier slipped between two holds"
            );
            let _ = done_tx.send(());
            chain.await.unwrap();
            waiter.await.unwrap();
        }))
        .await;
    }

    #[tokio::test]
    async fn drain_waits_for_held_work_queued_behind_detached_slots() {
        wake_or_fail(LocalSet::new().run_until(async {
            let g = Rc::new(gate());
            let mut detached = Vec::new();
            for _ in 0..MAX_INFLIGHT_TOOLS {
                detached.push(g.admit(None).await);
            }
            g.drain().await;

            let g2 = Rc::clone(&g);
            let queued = spawn_local(async move { drop(g2.acquire().await) });
            let g3 = Rc::clone(&g);
            let waiter = spawn_local(async move { g3.drain().await });
            for _ in 0..SETTLE_YIELDS {
                yield_now().await;
            }
            assert!(!waiter.is_finished());

            drop(detached);
            queued.await.unwrap();
            waiter.await.unwrap();
        }))
        .await;
    }

    #[tokio::test]
    async fn inflight_gate_blocks_at_max_capacity() {
        LocalSet::new()
            .run_until(async {
                let g = Rc::new(gate());
                let mut full = Vec::new();
                for _ in 0..MAX_INFLIGHT_TOOLS {
                    full.push(g.admit(None).await);
                }
                let g2 = Rc::clone(&g);
                let waiter = spawn_local(async move { drop(g2.acquire().await) });
                yield_now().await;
                assert!(!waiter.is_finished());
                drop(full.pop());
                waiter.await.unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn acquire_caps_concurrent_holders_even_when_spawned_in_bulk() {
        LocalSet::new()
            .run_until(async {
                let g = Rc::new(gate());
                let release = CancellationToken::new();
                let tasks: Vec<_> = (0..MAX_INFLIGHT_TOOLS + 1)
                    .map(|_| {
                        let g = Rc::clone(&g);
                        let release = release.clone();
                        spawn_local(async move {
                            let _guard = g.acquire().await;
                            release.cancelled().await;
                        })
                    })
                    .collect();
                for _ in 0..MAX_INFLIGHT_TOOLS + 2 {
                    yield_now().await;
                }
                assert_eq!(g.in_flight(), MAX_INFLIGHT_TOOLS);
                release.cancel();
                for t in tasks {
                    t.await.unwrap();
                }
                assert_eq!(g.in_flight(), 0);
            })
            .await;
    }

    /// The cover belongs to the polls of the covered work, not to the thread.
    /// A sibling that runs while that work is parked is a call of its own and
    /// still owes a slot.
    #[tokio::test]
    async fn slot_cover_does_not_leak_into_a_sibling_task() {
        LocalSet::new()
            .run_until(async {
                let (release_tx, mut release_rx) = unbounded_channel::<()>();
                let holder = spawn_local(covered(None, async move {
                    let entered = under_inflight_slot();
                    release_rx.recv().await;
                    (entered, under_inflight_slot())
                }));
                yield_now().await;
                assert!(!spawn_local(async { under_inflight_slot() }).await.unwrap());
                drop(release_tx);
                assert_eq!(holder.await.unwrap(), (true, true));
                assert!(!under_inflight_slot());
            })
            .await;
    }

    #[test_case(true, false, HANDLER_TIMEOUT_MSG ; "lapsed_deadline")]
    #[test_case(false, true, CANCELLED_MSG ; "cancelled")]
    #[test_case(true, true, CANCELLED_MSG ; "cancel_outranks_deadline")]
    #[tokio::test]
    async fn admission_gives_up_once_nobody_waits_for_the_reply(
        lapsed: bool,
        cancelled: bool,
        expected: &str,
    ) {
        LocalSet::new()
            .run_until(async {
                let g = Rc::new(gate());
                let mut full = Vec::new();
                for _ in 0..MAX_INFLIGHT_TOOLS {
                    full.push(g.admit(None).await);
                }
                let (trigger, token) = CancelToken::new();
                if cancelled {
                    trigger.cancel();
                }
                let deadline = lapsed.then(|| Instant::now() - Duration::from_secs(1));
                let admitted = g.acquire_before_abandoned(&token, deadline).await;
                assert_eq!(admitted.err(), Some(expected));
                assert_eq!(g.in_flight(), MAX_INFLIGHT_TOOLS);
                assert!(g.held.is_empty(), "a given-up admission left its hold");
            })
            .await;
    }

    const CLEARED_IN_FLIGHT: &str = "cleared with an item in flight";

    #[tokio::test]
    async fn a_restore_flag_clears_only_once_every_overlapping_batch_finished() {
        wake_or_fail(LocalSet::new().run_until(async {
            let restores = closed_tracker();
            let first_item = restores.token();
            let first = Arc::new(AtomicBool::new(true));
            release_once_restored(&restores, Arc::clone(&first));
            let second_item = restores.token();
            let second = Arc::new(AtomicBool::new(true));
            release_once_restored(&restores, Arc::clone(&second));

            drop(first_item);
            for _ in 0..SETTLE_YIELDS {
                yield_now().await;
            }
            assert!(first.load(Ordering::Relaxed), "{CLEARED_IN_FLIGHT}");

            drop(second_item);
            for _ in 0..SETTLE_YIELDS {
                yield_now().await;
            }
            assert!(!first.load(Ordering::Relaxed) && !second.load(Ordering::Relaxed));
        }))
        .await;
    }

    #[tokio::test]
    async fn a_flag_for_a_finished_batch_does_not_wait_for_the_next_one() {
        wake_or_fail(LocalSet::new().run_until(async {
            let restores = closed_tracker();
            let flag = Arc::new(AtomicBool::new(true));
            release_once_restored(&restores, Arc::clone(&flag));
            let _next_item = restores.token();
            for _ in 0..SETTLE_YIELDS {
                yield_now().await;
            }
            assert!(!flag.load(Ordering::Relaxed));
        }))
        .await;
    }

    #[tokio::test]
    async fn a_restore_flag_clears_when_the_lua_thread_drops_its_waiter() {
        let restores = closed_tracker();
        let _item = restores.token();
        let flag = Arc::new(AtomicBool::new(true));
        let local = LocalSet::new();
        local
            .run_until(async { release_once_restored(&restores, Arc::clone(&flag)) })
            .await;
        assert!(flag.load(Ordering::Relaxed), "{CLEARED_IN_FLIGHT}");

        drop(local);
        assert!(!flag.load(Ordering::Relaxed));
    }

    #[test]
    fn extract_restore_reply_userdata_returns_body_only() {
        let lua = test_lua();
        let handle = make_buf_handle("restored line");
        let ud = lua.create_userdata(handle).unwrap();
        let val = LuaValue::UserData(ud);
        let reply = extract_restore_reply(&val).expect("should extract from userdata");
        assert_eq!(reply.body.unwrap().first_line_text(), "restored line");
        assert!(reply.header.is_none());
    }

    #[test]
    fn extract_restore_reply_table_with_body_and_header() {
        let lua = test_lua();
        let body = lua.create_userdata(make_buf_handle("body")).unwrap();
        let header = lua.create_userdata(make_buf_handle("header")).unwrap();
        let t = lua.create_table().unwrap();
        t.set("body", body).unwrap();
        t.set("header", header).unwrap();
        let val = LuaValue::Table(t);
        let reply = extract_restore_reply(&val).unwrap();
        assert_eq!(reply.body.unwrap().first_line_text(), "body");
        assert_eq!(reply.header.unwrap().first_line_text(), "header");
    }

    fn enqueue_test_lua() -> Lua {
        let lua = Lua::new();
        lua.set_app_data(SpawnQueue::new());
        lua
    }

    fn enqueue_dummy(lua: &Lua) -> RegistryKey {
        let func = lua.create_function(|_, _: ()| Ok(())).unwrap();
        lua.create_registry_value(func).unwrap()
    }

    #[tokio::test]
    async fn gate_guard_tracks_in_flight_via_raii() {
        LocalSet::new()
            .run_until(async {
                let g = Rc::new(gate());
                let g1 = g.admit(None).await;
                let g2 = g.admit(None).await;
                assert_eq!(g.in_flight(), 2);
                drop(g1);
                assert_eq!(g.in_flight(), 1);
                drop(g2);
                assert_eq!(g.in_flight(), 0);
            })
            .await;
    }

    #[test]
    fn enqueue_async_task_missing_spawn_queue_errors() {
        let lua = Lua::new();
        let key = lua
            .create_registry_value(lua.create_function(|_, _: ()| Ok(())).unwrap())
            .unwrap();
        let err = enqueue_async_task(&lua, SPAWN_PLUGIN, key).unwrap_err();
        assert!(err.to_string().contains(SPAWN_QUEUE_NOT_INIT));
    }

    #[test]
    fn enqueue_async_task_routes_to_inline_spawn_when_set() {
        let lua = enqueue_test_lua();
        let scope = TaskScope::new(&lua, TaskCell::new(CancelToken::none(), None, None));
        let _active = scope.enter();
        lock_cell(scope.handle()).inline_spawn = Some(Vec::new());

        enqueue_async_task(&lua, SPAWN_PLUGIN, enqueue_dummy(&lua)).unwrap();

        assert!(
            lua.app_data_ref::<SpawnQueue>().unwrap().rx.is_empty(),
            "task must not reach the global queue"
        );
        let cell = lock_cell(scope.handle());
        assert_eq!(cell.inline_spawn.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn enqueue_async_task_works_without_task_ctx() {
        let lua = enqueue_test_lua();
        enqueue_async_task(&lua, SPAWN_PLUGIN, enqueue_dummy(&lua)).unwrap();

        let queue = lua.app_data_ref::<SpawnQueue>().unwrap();
        let queued = queue.rx.try_recv().unwrap();
        assert!(queued.live_ctx.is_none());
        assert!(queued.owner.is_none());
    }

    #[test]
    fn enqueue_async_task_inherits_cancel_token() {
        let lua = enqueue_test_lua();
        let (trigger, token) = CancelToken::new();
        let scope = TaskScope::new(&lua, TaskCell::new(token, None, None));
        let _active = scope.enter();
        enqueue_async_task(&lua, SPAWN_PLUGIN, enqueue_dummy(&lua)).unwrap();

        let queue = lua.app_data_ref::<SpawnQueue>().unwrap();
        let queued = queue.rx.try_recv().unwrap();
        assert!(!queued.cancel.is_cancelled());
        trigger.cancel();
        assert!(
            queued.cancel.is_cancelled(),
            "async task should inherit parent cancel"
        );
    }

    /// Without this a `run_command` cycle could hop through `maki.async.run`
    /// and start over at depth 0, and a window opened from it would land in
    /// the wrong tab.
    #[test]
    fn enqueue_async_task_inherits_lineage() {
        let lua = enqueue_test_lua();
        let lineage = Lineage {
            command_depth: 3,
            session: Some(MakiId::generate()),
            client: Some(Arc::from(TEST_CLIENT)),
        };
        let mut cell = TaskCell::new(CancelToken::none(), None, None);
        cell.lineage = lineage.clone();
        let scope = TaskScope::new(&lua, cell);
        let _active = scope.enter();
        enqueue_async_task(&lua, SPAWN_PLUGIN, enqueue_dummy(&lua)).unwrap();

        let queue = lua.app_data_ref::<SpawnQueue>().unwrap();
        assert_eq!(queue.rx.try_recv().unwrap().lineage, lineage);
    }

    /// A task the owner queues while its action holds only the price runs
    /// with that price too, or the callback could hand its work to a task and
    /// get its other grants back. Another plugin's task never had them.
    #[test_case(SPAWN_PLUGIN, true ; "the_owner")]
    #[test_case(OTHER_PLUGIN, false ; "another_plugin")]
    #[tokio::test]
    async fn a_queued_task_runs_under_the_ceiling_of_its_plugin(queued_by: &str, narrowed: bool) {
        const SAW: &str = "saw_ceiling";
        let lua = enqueue_test_lua();
        let work = lua
            .create_function(|lua, ()| {
                lua.globals()
                    .set(SAW, lua.app_data_ref::<Ceiling>().is_some())
            })
            .unwrap();
        let work = lua.create_registry_value(work).unwrap();
        let price = PluginPermissions::denied().owned_by(SPAWN_PLUGIN.into());
        Narrowed::to(&lua, &price, async {
            enqueue_async_task(&lua, queued_by, work).unwrap();
        })
        .await;
        assert!(
            lua.app_data_ref::<Ceiling>().is_none(),
            "the ceiling ends with the poll"
        );
        let task = lua
            .app_data_ref::<SpawnQueue>()
            .unwrap()
            .rx
            .try_recv()
            .unwrap();

        wake_or_fail(LocalSet::new().run_until(async {
            spawn_async_task(&lua, &Rc::new(gate()), task);
            while lua.globals().get::<Option<bool>>(SAW).unwrap().is_none() {
                yield_now().await;
            }
        }))
        .await;
        assert_eq!(lua.globals().get::<bool>(SAW).unwrap(), narrowed);
    }

    #[test]
    fn enqueue_async_task_uses_fresh_deadline_regardless_of_parent() {
        let lua = enqueue_test_lua();
        let parent_deadline = Instant::now() - Duration::from_secs(10);
        let scope = TaskScope::new(
            &lua,
            TaskCell::new(CancelToken::none(), Some(parent_deadline), None),
        );
        let _active = scope.enter();

        let before = Instant::now();
        enqueue_async_task(&lua, SPAWN_PLUGIN, enqueue_dummy(&lua)).unwrap();

        let queue = lua.app_data_ref::<SpawnQueue>().unwrap();
        let task_deadline = queue.rx.try_recv().unwrap().deadline.unwrap();
        assert!(
            task_deadline > before,
            "async task should get a fresh deadline, not inherit expired parent"
        );
    }

    #[test]
    fn scope_drop_defers_watcher_clear_until_owned_tasks_release() {
        use crate::api::ui::buf::HandlerSlot;

        let lua = enqueue_test_lua();
        let scope = TaskScope::new(&lua, TaskCell::new(CancelToken::none(), None, None));
        let handle = Arc::clone(scope.handle());

        let buf = Arc::new(SharedBuf::new());
        let fired = Arc::new(AtomicBool::new(false));
        let f = Arc::clone(&fired);
        buf.set_on_change(move || f.store(true, Ordering::Release));
        lock_cell(&handle)
            .bufs
            .track(HandlerSlot::Change(Arc::clone(&buf)));

        {
            let _active = scope.enter();
            enqueue_async_task(&lua, SPAWN_PLUGIN, enqueue_dummy(&lua)).unwrap();
        }
        drop(scope);

        buf.set_lines(Vec::new());
        assert!(
            fired.load(Ordering::Acquire),
            "watcher must survive scope drop while an owned async task is pending"
        );

        let task = lua
            .app_data_ref::<SpawnQueue>()
            .unwrap()
            .rx
            .try_recv()
            .unwrap();
        drop(task);
        fired.store(false, Ordering::Release);
        buf.set_lines(Vec::new());
        assert!(
            !fired.load(Ordering::Acquire),
            "dropping the last owned task must clear the deferred watcher"
        );
    }

    fn pending_task(lua: &Lua, cancel: CancelToken, deadline: Option<Instant>) -> PendingAsyncTask {
        PendingAsyncTask {
            work_fn: enqueue_dummy(lua),
            cancel,
            deadline,
            live_ctx: None,
            owner: None,
            lineage: Lineage::default(),
            ceiling: None,
            lifetime: TaskLifetime::Held,
        }
    }

    #[tokio::test]
    async fn spawn_async_task_skips_cancelled_tasks() {
        LocalSet::new()
            .run_until(async {
                let lua = enqueue_test_lua();
                let (trigger, token) = CancelToken::new();
                trigger.cancel();

                let g = Rc::new(gate());
                spawn_async_task(&lua, &g, pending_task(&lua, token, None));
                yield_now().await;
                assert_eq!(g.in_flight(), 0);
            })
            .await;
    }

    const SPAWN_PLUGIN: &str = "spawner";
    const OTHER_PLUGIN: &str = "bystander";
    const SPAWN_ERROR: &str = "spawned boom";
    const PARK_AND_HOOK_SRC: &str =
        "on_cancel(function() hooked = true end) parked = true park() reached = true";
    const QUEUE_RUN_AND_PARK_SRC: &str = "queue_run() park()";
    const SELF_CANCEL_SRC: &str = "task:cancel() before = true yield_once() reached = true";
    const SPAWN_COMMAND_DEPTH: u8 = 2;

    fn spawn_test_lua() -> Lua {
        let lua = enqueue_test_lua();
        lua.set_app_data(SpawnedTasks::default());
        let park = lua
            .create_async_function(|_, ()| std::future::pending::<mlua::Result<()>>())
            .unwrap();
        let on_cancel = lua
            .create_function(|lua, hook: Function| register_cancel_hook(lua, hook))
            .unwrap();
        let globals = lua.globals();
        globals.set("park", park).unwrap();
        globals.set("on_cancel", on_cancel).unwrap();
        lua
    }

    fn spawn_src(lua: &Lua, plugin: &str, src: &str) -> (SpawnedTask, PendingAsyncTask) {
        let work = lua
            .create_registry_value(lua.load(src).into_function().unwrap())
            .unwrap();
        let handle = enqueue_spawned_task(lua, Arc::from(plugin), work).unwrap();
        let task = lua
            .app_data_ref::<SpawnQueue>()
            .unwrap()
            .rx
            .try_recv()
            .expect("a spawn goes to the global queue, never inline");
        (handle, task)
    }

    /// Awaiting the set itself runs it until nothing is left on it.
    async fn run_spawned_to_idle(lua: &Lua, task: PendingAsyncTask) {
        let local = LocalSet::new();
        local
            .run_until(async { spawn_async_task(lua, &Rc::new(gate()), task) })
            .await;
        wake_or_fail(local).await;
    }

    #[test]
    fn spawned_task_lives_with_its_plugin_not_its_caller() {
        let lua = spawn_test_lua();
        let (trigger, token) = CancelToken::new();
        let mut cell = TaskCell::new(token, Some(Instant::now()), None);
        cell.lineage = Lineage {
            command_depth: SPAWN_COMMAND_DEPTH,
            session: Some(MakiId::generate()),
            client: Some(Arc::from(TEST_CLIENT)),
        };
        cell.inline_spawn = Some(Vec::new());
        let scope = TaskScope::new(&lua, cell);
        let _active = scope.enter();

        let (_, task) = spawn_src(&lua, SPAWN_PLUGIN, "");
        trigger.cancel();

        assert!(
            !task.cancel.is_cancelled(),
            "the caller's cancel must not reach it"
        );
        assert_eq!(task.deadline, None);
        assert!(task.owner.is_none(), "it must not pin the caller's bufs");
        assert_eq!(
            task.lineage,
            Lineage {
                command_depth: SPAWN_COMMAND_DEPTH,
                session: None,
                client: None,
            }
        );
        assert!(matches!(&task.lifetime, TaskLifetime::Spawned(s) if &*s.plugin == SPAWN_PLUGIN));
    }

    #[tokio::test]
    async fn cancel_ends_a_spawned_task_parked_in_an_await() {
        let lua = spawn_test_lua();
        let (handle, task) = spawn_src(&lua, SPAWN_PLUGIN, PARK_AND_HOOK_SRC);
        let local = LocalSet::new();
        wake_or_fail(local.run_until(async {
            spawn_async_task(&lua, &Rc::new(gate()), task);
            while !lua.globals().get::<bool>("parked").unwrap() {
                yield_now().await;
            }
            handle.cancel(&lua);
        }))
        .await;
        wake_or_fail(local).await;
        let globals = lua.globals();
        assert!(globals.get::<bool>("hooked").unwrap(), "on_cancel must run");
        assert!(!globals.get::<bool>("reached").unwrap());
    }

    #[tokio::test]
    async fn a_spawned_task_that_cancels_itself_stops_at_its_next_yield() {
        let lua = spawn_test_lua();
        let yield_once = lua
            .create_async_function(|_, ()| async {
                yield_now().await;
                Ok(())
            })
            .unwrap();
        lua.globals().set("yield_once", yield_once).unwrap();
        let (handle, task) = spawn_src(&lua, SPAWN_PLUGIN, SELF_CANCEL_SRC);
        lua.globals().set("task", handle).unwrap();

        run_spawned_to_idle(&lua, task).await;

        let globals = lua.globals();
        assert!(globals.get::<bool>("before").unwrap());
        assert!(!globals.get::<bool>("reached").unwrap());
    }

    /// Without the retire, a plugin that spawns a short task per event would
    /// leak one cancel trigger per event for as long as it stays loaded.
    #[test_case(false, false ; "returning")]
    #[test_case(false, true ; "raising")]
    #[test_case(true, true ; "raising_after_cancelling_itself")]
    #[tokio::test]
    async fn a_finished_spawned_task_releases_its_slot_and_reports_only_failures(
        cancels_itself: bool,
        raises: bool,
    ) {
        let lua = spawn_test_lua();
        let (ui_tx, mut ui_rx) = unbounded_channel();
        lua.set_app_data(HostUi(Some(ui_tx)));
        let cancel = if cancels_itself { "task:cancel()" } else { "" };
        let raise = if raises {
            format!("error('{SPAWN_ERROR}')")
        } else {
            String::new()
        };
        let (handle, task) = spawn_src(&lua, SPAWN_PLUGIN, &format!("{cancel} {raise}"));
        lua.globals().set("task", handle).unwrap();
        let token = task.cancel.clone();

        run_spawned_to_idle(&lua, task).await;

        assert!(token.is_cancelled(), "its trigger must leave SpawnedTasks");
        let flashes: Vec<String> = iter::from_fn(|| ui_rx.try_recv().ok())
            .filter_map(|action| match action {
                UiAction::FlashFor { text: msg, .. } => Some(msg),
                _ => None,
            })
            .collect();
        if raises && !cancels_itself {
            let [msg] = flashes.as_slice() else {
                panic!("the user must be told once, got: {flashes:?}");
            };
            assert!(
                msg.starts_with(&spawn_failed_message(SPAWN_PLUGIN, "")),
                "got: {msg}"
            );
            assert!(msg.contains(SPAWN_ERROR), "got: {msg}");
        } else {
            assert!(flashes.is_empty(), "got: {flashes:?}");
        }
    }

    /// The runs a spawned loop queues must die with it, or an unload would
    /// leave them behind.
    #[tokio::test]
    async fn spawn_plugin_task_marks_its_runs_detached_and_cancellable_with_it() {
        let lua = spawn_test_lua();
        let queue_run = lua
            .create_function(|lua, ()| enqueue_async_task(lua, SPAWN_PLUGIN, enqueue_dummy(lua)))
            .unwrap();
        lua.globals().set("queue_run", queue_run).unwrap();
        let (_, task) = {
            let mut cell = TaskCell::new(CancelToken::none(), None, None);
            cell.lineage.command_depth = SPAWN_COMMAND_DEPTH;
            let scope = TaskScope::new(&lua, cell);
            let _active = scope.enter();
            spawn_src(&lua, SPAWN_PLUGIN, QUEUE_RUN_AND_PARK_SRC)
        };
        let mut spawn_rx = lua.app_data_ref::<SpawnQueue>().unwrap().rx.take();

        let run = wake_or_fail(LocalSet::new().run_until(async {
            spawn_async_task(&lua, &Rc::new(gate()), task);
            spawn_rx.recv().await.unwrap()
        }))
        .await;

        assert!(matches!(run.lifetime, TaskLifetime::Detached));
        assert_eq!(run.lineage.command_depth, SPAWN_COMMAND_DEPTH);
        assert!(!run.cancel.is_cancelled());
        lua.app_data_ref::<SpawnedTasks>()
            .unwrap()
            .0
            .cancel(Arc::from(SPAWN_PLUGIN));
        assert!(run.cancel.is_cancelled(), "the unload must reach the run");
    }

    fn watchdog_lua(shutdown: bool) -> (Lua, Watchdog) {
        let lua = Lua::new();
        let watchdog = Watchdog::spawn(&lua, Arc::new(AtomicBool::new(shutdown)));
        (lua, watchdog)
    }

    /// Generous vs the expected kill (one poll plus [`KILL_GRACE`]); only a
    /// broken watchdog gets here.
    const WATCHDOG_TEST_TIMEOUT: Duration = Duration::from_secs(10);

    const JIT_DEADLINE: Duration = Duration::from_millis(20);

    /// `while true do end` only stops if the watchdog kills it, so run it on
    /// a helper thread with a bounded wait: a broken watchdog then fails the
    /// test with a reason instead of hanging the harness. Returns when the
    /// kill reached the test: callers time it from before they arm the kill,
    /// as compiling the loop (with the JIT, slowly) already counts against a
    /// deadline.
    fn hot_loop_expecting_kill(lua: &Lua) -> (mlua::Error, Instant) {
        let f = lua.load("while true do end").into_function().unwrap();
        let (tx, rx) = sync_channel(1);
        thread::spawn(move || drop(tx.send(f.call::<bool>(()))));
        let err = rx
            .recv_timeout(WATCHDOG_TEST_TIMEOUT)
            .expect("watchdog never killed the hot loop")
            .unwrap_err();
        (err, Instant::now())
    }

    /// Runs long enough (50ms) to guarantee several watchdog pokes.
    fn timed_loop(lua: &Lua) -> Function {
        lua.load("local t = os.clock() while os.clock() - t < 0.05 do end return true")
            .into_function()
            .unwrap()
    }

    fn cancelled_token() -> CancelToken {
        let (trigger, token) = CancelToken::new();
        trigger.cancel();
        token
    }

    fn cancelled_handle() -> TaskHandle {
        Arc::new(Mutex::new(TaskCell::new(cancelled_token(), None, None)))
    }

    /// Killing at the first armed safepoint is what froze batch's children
    /// as in-progress after esc; never killing at all would leave a core
    /// spinning, which [`WATCHDOG_TEST_TIMEOUT`] catches.
    #[test]
    fn stale_cancelled_handle_aborts_callback_after_the_grace() {
        let (lua, _watchdog) = watchdog_lua(false);
        let armed = Instant::now();
        lua.set_app_data::<TaskHandle>(cancelled_handle());

        let (err, killed) = hot_loop_expecting_kill(&lua);

        assert!(err.to_string().contains(INTERRUPT_CANCELLED_MSG));
        assert!(
            killed - armed >= KILL_GRACE,
            "kill skipped the cleanup grace"
        );
    }

    /// A healthy poke must leave nothing armed, or the first poke after esc
    /// kills instantly instead of granting the grace.
    #[test]
    fn kill_grace_is_armed_once_then_renewed_per_execution_slice() {
        let (trigger, token) = CancelToken::new();
        let mut cell = TaskCell::new(token, None, None);
        let start = Instant::now();
        assert_eq!(cell.kill_due(start), None);
        assert!(cell.kill_at.is_none(), "healthy poke must not arm");

        trigger.cancel();
        assert_eq!(cell.kill_due(start), None, "first doomed poke only arms");
        assert_eq!(
            cell.kill_due(start + KILL_GRACE),
            None,
            "cleanup must get a full grace counted from the cancel"
        );
        assert_eq!(
            cell.kill_due(start + KILL_GRACE * 2),
            Some(Kill::Doomed(KillReason::Cancelled))
        );
        assert_eq!(
            cell.kill_due(start + KILL_GRACE * 2),
            None,
            "a raise must refill the grace for whoever catches it"
        );

        cell.renew_kill_grace();
        assert_eq!(
            cell.kill_due(start + KILL_GRACE * 2),
            None,
            "yielding must hand the task a fresh budget"
        );
    }

    /// A doom that lifts (a handler extending its own deadline) must take
    /// its stamp with it, or the next cancel kills with no grace at all.
    #[test]
    fn a_lifted_doom_disarms_the_grace() {
        let start = Instant::now();
        let mut cell = TaskCell::new(CancelToken::none(), Some(start), None);
        assert_eq!(
            cell.kill_due(start + KILL_GRACE),
            None,
            "first doomed poke only arms"
        );

        cell.deadline = Some(start + KILL_GRACE * 4);

        assert_eq!(cell.kill_due(start + KILL_GRACE * 2), None);
        assert!(cell.kill_at.is_none(), "healthy poke must disarm");
    }

    /// A stuck slice has had its seconds already, so the first raise lands at
    /// once. Only code that catches it gets a grace before the next one.
    #[test]
    fn stuck_slice_is_raised_at_once_then_again_a_grace_later() {
        let mut cell = TaskCell::new(CancelToken::none(), None, None);
        let start = Instant::now();
        cell.begin_slice(start);
        assert_eq!(cell.kill_due(start + SLICE_WARN), None);

        let stuck = start + SLICE_KILL + WATCHDOG_POLL_INTERVAL;
        assert_eq!(cell.kill_due(stuck), Some(Kill::Stuck));
        assert_eq!(cell.kill_due(stuck), None, "a caught raise gets a grace");
        assert_eq!(cell.kill_due(stuck + KILL_GRACE * 2), Some(Kill::Stuck));
    }

    #[test]
    fn yielding_task_outlives_the_slice_budget() {
        let mut cell = TaskCell::new(CancelToken::none(), None, None);
        let start = Instant::now();
        let outer = cell.begin_slice(start);
        cell.end_slice(outer);
        let resumed = start + SLICE_KILL;
        cell.begin_slice(resumed);
        assert_eq!(cell.kill_due(resumed + SLICE_WARN), None);
    }

    #[test]
    fn nested_poll_of_the_same_cell_keeps_the_outer_slice() {
        let mut cell = TaskCell::new(CancelToken::none(), None, None);
        let start = Instant::now();
        let stuck = start + SLICE_KILL + WATCHDOG_POLL_INTERVAL;
        let outermost = cell.begin_slice(start);
        let nested = cell.begin_slice(start + SLICE_WARN);
        cell.end_slice(nested);
        assert_eq!(cell.kill_due(stuck), Some(Kill::Stuck));
        cell.end_slice(outermost);
        assert_eq!(cell.kill_due(stuck), None);
    }

    #[test]
    fn slow_slice_warns_once_per_slice() {
        let mut cell = TaskCell::new(CancelToken::none(), None, None);
        let start = Instant::now();
        let late = start + SLICE_WARN * 2;
        let outer = cell.begin_slice(start);
        assert_eq!(cell.slice_warning(start + SLICE_WARN / 2), None);
        assert_eq!(cell.slice_warning(late), Some(SLICE_WARN * 2));
        assert_eq!(cell.slice_warning(late), None);
        cell.end_slice(outer);

        cell.begin_slice(late);
        assert_eq!(
            cell.slice_warning(late + SLICE_WARN * 2),
            Some(SLICE_WARN * 2)
        );
    }

    const STUCK_PLUGIN: &str = "spinner";

    /// An autocmd or keymap has no deadline, and a tool handler's is far off.
    /// Neither may save a slice that holds the thread.
    #[test_case(None ; "detached")]
    #[test_case(Some(Duration::from_secs(3600)) ; "before_deadline")]
    fn stuck_slice_is_killed_naming_the_plugin(deadline: Option<Duration>) {
        let (lua, _watchdog) = watchdog_lua(false);
        // The hot loop runs in globals, so globals stand in for a plugin env.
        let mut envs = PluginEnvs::default();
        envs.0
            .insert(Arc::from(STUCK_PLUGIN), lua.globals().to_pointer() as usize);
        lua.set_app_data(envs);
        let (ui_tx, mut ui_rx) = unbounded_channel();
        lua.set_app_data(HostUi(Some(ui_tx)));
        let mut cell = TaskCell::new(
            CancelToken::none(),
            deadline.map(|d| Instant::now() + d),
            None,
        );
        cell.begin_slice(Instant::now() - SLICE_KILL);
        lua.set_app_data::<TaskHandle>(cell.into_handle());

        let (err, _) = hot_loop_expecting_kill(&lua);

        let expected = stuck_message(STUCK_PLUGIN);
        assert!(err.to_string().contains(&expected), "got: {err}");
        assert!(
            matches!(ui_rx.try_recv(), Ok(UiAction::FlashFor { text: msg, .. }) if msg == expected),
            "the user must be told"
        );
    }

    fn task_handle(cancel: CancelToken, deadline: Option<Instant>) -> TaskHandle {
        TaskCell::new(cancel, deadline, None).into_handle()
    }

    /// The watchdog never reaches a handler parked in an await, so this
    /// race is what ends it - but not before its cleanup window, and never
    /// ahead of a result the handler already produced.
    #[tokio::test]
    async fn until_abandoned_ends_a_parked_handler_only_after_its_window() {
        let parked = std::future::pending::<()>;
        let early = until_abandoned(parked(), &task_handle(cancelled_token(), None)).now_or_never();
        assert!(
            early.is_none(),
            "a cancel must not abandon the handler before its window"
        );

        assert_eq!(
            until_abandoned(
                parked(),
                &task_handle(CancelToken::none(), Some(Instant::now())),
            )
            .await
            .expect_err("a lapsed deadline must end a parked handler"),
            HANDLER_TIMEOUT_MSG
        );

        until_abandoned(
            std::future::ready(()),
            &task_handle(cancelled_token(), Some(Instant::now())),
        )
        .await
        .expect("a finished handler outranks a doom in the same slice");
    }

    /// `ctx:set_deadline` lands after the race is already armed, so the
    /// arming must be revisited or a parked handler outlives its deadline.
    #[tokio::test]
    async fn until_abandoned_re_arms_on_a_deadline_set_after_it_started() {
        let handle = task_handle(CancelToken::none(), None);
        let cell = Arc::clone(&handle);
        let set = async {
            sleep(Duration::from_millis(1)).await;
            let mut cell = lock_cell(&cell);
            cell.deadline = Some(Instant::now());
            cell.deadline_changed.send_replace(());
        };
        let wait = until_abandoned(std::future::pending::<()>(), &handle);
        let ((), err) = tokio::join!(set, wait);
        assert_eq!(
            err.expect_err("the new deadline must end the handler"),
            HANDLER_TIMEOUT_MSG
        );
    }

    /// [`ScopedFuture`] is the one place that observes a task yielding, so
    /// it is what renews the grace.
    #[tokio::test]
    async fn scoped_future_poll_renews_kill_grace() {
        let lua = Lua::new();
        let scope = TaskScope::new(&lua, TaskCell::new(cancelled_token(), None, None));
        let handle = Arc::clone(scope.handle());
        lock_cell(&handle).kill_due(Instant::now());
        assert!(lock_cell(&handle).kill_at.is_some());

        scope.scope_future(std::future::ready(())).await;

        assert!(lock_cell(&handle).kill_at.is_none());
    }

    /// What the executor runs between two polls must not find the parked task
    /// still published. A plugin loaded beside a spawned loop used to run its
    /// top level inside that loop, and its runs died with the other plugin.
    #[tokio::test]
    async fn a_parked_task_leaves_no_task_published() {
        let lua = Lua::new();
        let scope = TaskScope::detached(&lua);
        let mut parked = scope.scope_future(std::future::pending::<()>());
        assert!((&mut parked).now_or_never().is_none());
        assert!(lua.app_data_ref::<TaskHandle>().is_none());
    }

    const HOOK_MARKS: [&str; 3] = ["first", "second", "third"];
    const HOOK_GOOD_MARK: &str = "good";
    const HOOK_NESTED_MARK: &str = "nested";
    const HOOK_RAISES: &str = "error('hook blew up')";
    const HOOK_YIELDS: &str = "coroutine.yield()";
    const HOOK_POLL_ROUNDS: usize = 3;
    const HOOK_INNER_OUTPUT: u8 = 7;
    const HOOK_NEVER_FIRED: &str = "cancel hook never fired";
    const HOOK_SKIPPED_MSG: &str = "a hook registered after the bad one never fired";

    fn recording_hook(lua: &Lua, tx: &UnboundedSender<&'static str>, mark: &'static str) {
        let tx = tx.clone();
        let hook = lua
            .create_function(move |_, ()| {
                tx.send(mark).ok();
                Ok(())
            })
            .unwrap();
        register_cancel_hook(lua, hook).unwrap();
    }

    fn live_scope(lua: &Lua) -> (CancelTrigger, TaskScope) {
        let (trigger, token) = CancelToken::new();
        (
            trigger,
            TaskScope::new(lua, TaskCell::new(token, None, None)),
        )
    }

    /// The token is already tripped, so the cancel branch is ready on the
    /// first poll and no waker round trip is needed.
    fn poll_cancelled_scope_once(scope: &TaskScope) {
        let mut fut = scope.scope_future(std::future::pending::<()>());
        assert!((&mut fut).now_or_never().is_none());
    }

    /// A call of another chat can have the id of one its model stopped.
    #[test]
    fn a_call_is_not_cut_by_the_stop_of_its_namesake() {
        let lua = Lua::new();
        let chat = MakiId::generate();
        let _live = live(chat);
        let (mut namesake, _token) = entry(chat, None);
        namesake.info.id = MOVED_CALL_ID.to_owned();
        namesake.stopped = Some(Cutter::Parent);
        BackgroundTasks::of(&lua).register(namesake).unwrap();
        let (call, _run, _) = call_scope(false);
        let mut cell = TaskCell::new(call.cancel().clone(), None, None);
        cell.call = Some(call);

        let reason = cut_reason(&lua, &cell.into_handle(), KillReason::Cancelled);

        assert_eq!(reason, CANCELLED_MSG);
    }

    /// A hook armed after the token tripped has no transition left to ride, so
    /// it fires inline, whether a plugin or another hook armed it. The nested
    /// case also pins the lock discipline: `fire_cancel_hooks` must not hold
    /// the cell across a hook.
    #[test]
    fn cancel_hook_registered_after_the_cancel_fires_inline() {
        let lua = Lua::new();
        let scope = TaskScope::new(&lua, TaskCell::new(cancelled_token(), None, None));
        let _active = scope.enter();
        let (tx, mut fired_rx) = unbounded_channel();
        let outer = lua
            .create_function(move |lua, ()| {
                tx.send(HOOK_GOOD_MARK).ok();
                let tx = tx.clone();
                let nested = lua.create_function(move |_, ()| {
                    tx.send(HOOK_NESTED_MARK).ok();
                    Ok(())
                })?;
                register_cancel_hook(lua, nested)
            })
            .unwrap();

        register_cancel_hook(&lua, outer).unwrap();

        assert_eq!(
            iter::from_fn(|| fired_rx.try_recv().ok()).collect::<Vec<_>>(),
            [HOOK_GOOD_MARK, HOOK_NESTED_MARK],
            "{HOOK_NEVER_FIRED}"
        );
        assert!(
            lock_cell(scope.handle()).cancel_hooks.is_empty(),
            "a hook that already fired must not be kept for the next poll"
        );
    }

    /// Hooks are cleanup steps stacked as the handler nests deeper, so every
    /// one runs, in registration order. A hook that raises, or yields from
    /// outside its coroutine, is one plugin's bug and must not cost the later
    /// plugins their cleanup.
    #[test_case(HOOK_RAISES ; "raising")]
    #[test_case(HOOK_YIELDS ; "yielding")]
    fn cancel_hooks_all_fire_in_order_despite_a_bad_one(bad_body: &str) {
        let lua = Lua::new();
        let (trigger, scope) = live_scope(&lua);
        let _active = scope.enter();
        let bad = lua.load(bad_body).into_function().unwrap();
        register_cancel_hook(&lua, bad).unwrap();
        let (fired_tx, mut fired_rx) = unbounded_channel();
        for mark in HOOK_MARKS {
            recording_hook(&lua, &fired_tx, mark);
        }
        trigger.cancel();

        poll_cancelled_scope_once(&scope);

        assert_eq!(
            iter::from_fn(|| fired_rx.try_recv().ok()).collect::<Vec<_>>(),
            HOOK_MARKS,
            "{HOOK_SKIPPED_MSG}"
        );
    }

    /// `scope_future` nests, a handler's scope wrapping the `gather` that
    /// parks it, so several levels see the token go ready in one poll and
    /// every later poll sees it ready again. Cleanup that runs twice repaints
    /// over what the abandon path already put on screen.
    #[tokio::test]
    async fn cancel_hook_fires_once_across_nested_scopes_and_repeated_polls() {
        let lua = Lua::new();
        let (trigger, scope) = live_scope(&lua);
        let _active = scope.enter();
        let (fired_tx, mut fired_rx) = unbounded_channel();
        recording_hook(&lua, &fired_tx, HOOK_GOOD_MARK);
        trigger.cancel();

        let mut nested = scope.scope_future(scope.scope_future(std::future::pending::<()>()));
        for _ in 0..HOOK_POLL_ROUNDS {
            assert!((&mut nested).now_or_never().is_none());
        }

        assert_eq!(iter::from_fn(|| fired_rx.try_recv().ok()).count(), 1);
    }

    /// The `RegistryKey` is the last reference to a hook, so holding it pins
    /// the closure and its captures for the VM's whole life. Both endings must
    /// let go by turn end: fired, or dropped with a task that was never
    /// cancelled. `_warm` keeps the cell alive the way a warm entry does, so
    /// only the scope's end can let go of the key.
    #[test_case(true ; "after firing")]
    #[test_case(false ; "when an uncancelled scope ends")]
    fn cancel_hook_registry_value_is_released(cancel: bool) {
        let lua = Lua::new();
        let captured = Arc::new(());
        let held = Arc::clone(&captured);
        let (trigger, scope) = live_scope(&lua);
        let hook = lua
            .create_function(move |_, ()| {
                let _ = &held;
                Ok(())
            })
            .unwrap();
        {
            let _active = scope.enter();
            register_cancel_hook(&lua, hook).unwrap();
        }
        let _warm = Arc::clone(scope.handle());

        if cancel {
            trigger.cancel();
            poll_cancelled_scope_once(&scope);
        } else {
            drop(scope);
        }
        collect_turn_garbage(&lua);
        lua.gc_collect().unwrap();

        assert_eq!(Arc::strong_count(&captured), 1);
    }

    #[test]
    fn tool_keys_release_drops_every_key() {
        let lua = Lua::new();
        let captured = Arc::new(());
        let key = || {
            let held = Arc::clone(&captured);
            let func = lua
                .create_function(move |_, ()| {
                    let _ = &held;
                    Ok(())
                })
                .unwrap();
            lua.create_registry_value(func).unwrap()
        };
        let keys = ToolKeys {
            schema: &ParamSchema::Any { description: "" },
            handler: key(),
            header: Some(key()),
            restore: Some(key()),
            start: Some(key()),
            permission_scopes: Some(key()),
            describe: Some(key()),
        };

        keys.release(&lua, "plugin");
        lua.gc_collect().unwrap();
        lua.gc_collect().unwrap();

        assert_eq!(Arc::strong_count(&captured), 1);
    }

    /// With a sibling's handle in app_data the hook would repaint the
    /// sibling's bufs. The sibling has to get app_data back once the poll is
    /// over, and its own hooks must not ride someone else's cancel.
    #[test]
    fn cancel_hook_runs_under_its_own_task_handle() {
        let lua = Lua::new();
        let (trigger, scope) = live_scope(&lua);
        let (seen_tx, seen_rx) = sync_channel(1);
        let hook = lua
            .create_function(move |lua, ()| {
                seen_tx.send(active_task(lua)).ok();
                Ok(())
            })
            .unwrap();
        {
            let _active = scope.enter();
            register_cancel_hook(&lua, hook).unwrap();
        }
        let (_sibling_trigger, sibling) = live_scope(&lua);
        let _sibling_active = sibling.enter();
        let (sibling_tx, mut sibling_rx) = unbounded_channel();
        recording_hook(&lua, &sibling_tx, HOOK_GOOD_MARK);
        trigger.cancel();

        poll_cancelled_scope_once(&scope);

        let seen = seen_rx.try_recv().expect(HOOK_NEVER_FIRED);
        assert!(Arc::ptr_eq(&seen, scope.handle()));
        assert!(Arc::ptr_eq(&active_task(&lua), sibling.handle()));
        assert!(
            sibling_rx.try_recv().is_err(),
            "an uncancelled task's hook must not fire with a sibling's cancel"
        );
    }

    /// The whole point of the hook: a handler parked in an await runs no Lua
    /// of its own, so only the token's waker can get its cleanup on screen
    /// before the abandon window. The cancel branch and the inner future share
    /// that one waker, so if firing swallowed the poll, a handler finishing
    /// right after the cancel would hang instead of returning its output.
    #[tokio::test]
    async fn cancel_hook_fires_on_a_parked_task_and_leaves_it_wakeable() {
        let lua = Lua::new();
        let (trigger, scope) = live_scope(&lua);
        let _active = scope.enter();
        let (fired_tx, mut fired_rx) = unbounded_channel();
        recording_hook(&lua, &fired_tx, HOOK_GOOD_MARK);
        let (item_tx, mut item_rx) = unbounded_channel();

        let out = wake_or_fail(async {
            tokio::select! {
                biased;
                out = scope.scope_future(async move { item_rx.recv().await.unwrap() }) => out,
                out = async move {
                    trigger.cancel();
                    assert_eq!(fired_rx.recv().await, Some(HOOK_GOOD_MARK));
                    item_tx.send(HOOK_INNER_OUTPUT).unwrap();
                    pending().await
                } => out,
            }
        })
        .await;

        assert_eq!(out, HOOK_INNER_OUTPUT);
        assert!(
            lock_cell(scope.handle()).cancel_hooks.is_empty(),
            "a fired hook must not be kept for a second cancel"
        );
    }

    /// Order is the whole guarantee: a handler whose last await resolves on
    /// the very poll the cancel lands returns straight away, and the scope
    /// dropping behind it clears its hooks unfired. Firing after the inner
    /// poll would skip the cleanup silently, with nothing on screen.
    #[tokio::test]
    async fn cancel_hooks_fire_before_an_inner_future_that_is_ready_at_once() {
        let lua = Lua::new();
        let (trigger, scope) = live_scope(&lua);
        let _active = scope.enter();
        let inner_ran = Arc::new(AtomicBool::new(false));
        let seen_by_hook = Arc::clone(&inner_ran);
        let (fired_tx, fired_rx) = sync_channel(1);
        let hook = lua
            .create_function(move |_, ()| {
                fired_tx.send(seen_by_hook.load(Ordering::SeqCst)).ok();
                Ok(())
            })
            .unwrap();
        register_cancel_hook(&lua, hook).unwrap();
        trigger.cancel();

        let out = scope
            .scope_future(poll_fn(move |_| {
                inner_ran.store(true, Ordering::SeqCst);
                Poll::Ready(HOOK_INNER_OUTPUT)
            }))
            .await;

        assert_eq!(
            out, HOOK_INNER_OUTPUT,
            "the scope must still yield the handler's result"
        );
        assert!(
            !fired_rx.try_recv().expect(HOOK_NEVER_FIRED),
            "the hook must run before the inner future gets its poll"
        );
    }

    /// The fire takes the whole list first, so a hook that arms another one
    /// re-enters `fire_cancel_hooks` from inside itself. That must terminate
    /// and leave nothing unfired; where the new hook lands among the queued
    /// ones is not a promise anyone can lean on.
    #[test]
    fn cancel_hook_registered_mid_fire_still_fires_every_hook_once() {
        let lua = Lua::new();
        let (trigger, scope) = live_scope(&lua);
        let _active = scope.enter();
        let (fired_tx, mut fired_rx) = unbounded_channel();
        let tx = fired_tx.clone();
        let arming = lua
            .create_function(move |lua, ()| {
                tx.send(HOOK_MARKS[0]).ok();
                recording_hook(lua, &tx, HOOK_NESTED_MARK);
                Ok(())
            })
            .unwrap();
        register_cancel_hook(&lua, arming).unwrap();
        for mark in HOOK_MARKS.into_iter().skip(1) {
            recording_hook(&lua, &fired_tx, mark);
        }
        trigger.cancel();

        poll_cancelled_scope_once(&scope);

        let mut fired = iter::from_fn(|| fired_rx.try_recv().ok()).collect::<Vec<_>>();
        fired.sort_unstable();
        let mut expected = HOOK_MARKS.to_vec();
        expected.push(HOOK_NESTED_MARK);
        expected.sort_unstable();
        assert_eq!(fired, expected, "{HOOK_SKIPPED_MSG}");
        assert!(
            lock_cell(scope.handle()).cancel_hooks.is_empty(),
            "a re-entrant fire must not leave a hook behind"
        );
    }

    const HOOK_PARENT_MARK: &str = "parent";
    const HOOK_CHILD_MARK: &str = "child";
    const HOOK_CHILD_WORK: &str = "arm(); park()";
    const HOOK_ARM_FN: &str = "arm";
    const HOOK_PARK_FN: &str = "park";

    /// A `maki.async.run` task gets its own cell but inherits the parent's
    /// token, so a hook armed inside it fires on the parent's cancel even
    /// though nothing else polls that task. Only its own hooks: parent and
    /// siblings share that token, and reading the wrong cell would clean up
    /// bufs it never owned.
    #[tokio::test]
    async fn cancel_hook_in_a_spawned_task_fires_on_the_inherited_cancel() {
        let lua = Lua::new();
        let (trigger, parent) = live_scope(&lua);
        let (fired_tx, mut fired_rx) = unbounded_channel();
        {
            let _active = parent.enter();
            recording_hook(&lua, &fired_tx, HOOK_PARENT_MARK);
        }

        let (armed_tx, mut armed_rx) = unbounded_channel();
        let tx = fired_tx.clone();
        let arm = lua
            .create_function(move |lua, ()| {
                recording_hook(lua, &tx, HOOK_CHILD_MARK);
                armed_tx.send(()).ok();
                Ok(())
            })
            .unwrap();
        let park = lua
            .create_async_function(|_, ()| std::future::pending::<Result<(), mlua::Error>>())
            .unwrap();
        lua.globals().set(HOOK_ARM_FN, arm).unwrap();
        lua.globals().set(HOOK_PARK_FN, park).unwrap();
        let work_fn = lua
            .create_registry_value(lua.load(HOOK_CHILD_WORK).into_function().unwrap())
            .unwrap();
        let task = PendingAsyncTask {
            work_fn,
            cancel: lock_cell(parent.handle()).cancel.clone(),
            deadline: None,
            live_ctx: None,
            owner: None,
            lineage: Lineage::default(),
            ceiling: None,
            lifetime: TaskLifetime::Held,
        };

        wake_or_fail(LocalSet::new().run_until(async {
            spawn_async_task(&lua, &Rc::new(gate()), task);
            armed_rx.recv().await.unwrap();
            trigger.cancel();
            assert_eq!(fired_rx.recv().await, Some(HOOK_CHILD_MARK));
        }))
        .await;

        assert!(
            fired_rx.is_empty(),
            "the parent's hook must not ride the child's fire"
        );

        poll_cancelled_scope_once(&parent);

        assert_eq!(
            iter::from_fn(|| fired_rx.try_recv().ok()).collect::<Vec<_>>(),
            [HOOK_PARENT_MARK],
            "the parent must fire its own hook, once, and not the child's"
        );
    }

    const DISPATCH_TEST_JOB: &str = "sleep 1";
    const DISPATCH_TEST_PLUGIN: &str = "shell";
    const DISPATCH_TEST_TOOL: &str = "run";
    const DISPATCH_TEST_DEADLINE_SECS: u64 = 7;

    /// Drives the job loop of [`dispatch_async`] to its reply. The
    /// cell needs a live job or the loop is never entered. Helper thread
    /// again: `timeout_reply` locks the very cell the loop inspects, so a
    /// regression there deadlocks and must fail rather than hang the suite.
    fn drive_dispatch(cell: TaskCell) -> (Result<String, String>, Duration) {
        drive_dispatch_with(cell, |_, _| {})
    }

    /// `setup` runs on the dispatch thread, standing in for a handler that
    /// armed cancel hooks.
    fn drive_dispatch_with(
        cell: TaskCell,
        setup: impl FnOnce(&Lua, oneshot::Sender<ToolCallReply>) + Send + 'static,
    ) -> (Result<String, String>, Duration) {
        let (tx, rx) = sync_channel(1);
        thread::spawn(move || {
            let _runtime = HOST_RUNTIME.enter();
            let lua = Lua::new();
            let scope = TaskScope::new(&lua, cell);
            let owner = JobOwner::Task(lock_cell(scope.handle()).id);
            with_jobs(&lua, |store| {
                store.start(JobSpec::new(owner, DISPATCH_TEST_JOB))
            })
            .unwrap();
            let (finish_tx, finish_rx) = oneshot::channel();
            {
                let _active = scope.enter();
                setup(&lua, finish_tx);
            }

            let start = Instant::now();
            let reply = HOST_RUNTIME.block_on(dispatch_async(
                &lua,
                Arc::clone(scope.handle()),
                DISPATCH_TEST_PLUGIN,
                DISPATCH_TEST_TOOL,
                finish_rx,
            ));
            drop(tx.send((reply.result, start.elapsed())));
        });
        rx.recv_timeout(WATCHDOG_TEST_TIMEOUT)
            .expect("dispatch_async never replied: the cell lock is likely held across the reply")
    }

    /// A timed-out async tool must report the timeout the bash plugin's
    /// `restore` parses, and must not wedge the whole Lua thread on the
    /// non-reentrant cell mutex while doing it.
    #[test]
    fn dispatch_async_replies_with_timeout_without_deadlocking() {
        let mut cell = TaskCell::new(CancelToken::none(), Some(Instant::now()), None);
        cell.deadline_secs = Some(DISPATCH_TEST_DEADLINE_SECS);

        let (result, _) = drive_dispatch(cell);

        assert_eq!(
            result,
            Err(format!(
                "tool {DISPATCH_TEST_PLUGIN}.{DISPATCH_TEST_TOOL} timed out after {DISPATCH_TEST_DEADLINE_SECS}s"
            ))
        );
    }

    /// Esc on an async tool whose deadline also lapsed must say "cancelled",
    /// not "timed out after 0s", and must reply at once: the handler already
    /// returned, so there is nothing left to clean up.
    #[test]
    fn dispatch_async_cancel_outranks_deadline_with_no_grace() {
        let cell = TaskCell::new(cancelled_token(), Some(Instant::now()), None);

        let (result, elapsed) = drive_dispatch(cell);

        assert_eq!(result, Err(CANCELLED_MSG.to_owned()));
        assert!(
            elapsed < KILL_GRACE,
            "dispatch loop must not wait out a grace"
        );
    }

    const PARKED_DISPATCH_JOB: &str = "sleep 600";
    const PARKED_DISPATCH_REPLY: &str = "finished while parked";

    enum ParkedWake {
        Cancel,
        DeadlineMoved,
        Finish,
        ContextDropped,
        JobsGone,
    }

    #[derive(Default)]
    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// The job outlives the test, so nothing but `wake` can end the park. The
    /// flag is what catches a lost wakeup: `.await` polls again regardless, and
    /// this loop used to find each of these by polling.
    #[test_case(ParkedWake::Cancel, Err(CANCELLED_MSG.to_owned()) ; "cancel")]
    #[test_case(
        ParkedWake::DeadlineMoved,
        Err(format!("tool {DISPATCH_TEST_PLUGIN}.{DISPATCH_TEST_TOOL} timed out after {DISPATCH_TEST_DEADLINE_SECS}s"))
        ; "deadline_moved"
    )]
    #[test_case(ParkedWake::Finish, Ok(PARKED_DISPATCH_REPLY.to_owned()) ; "finish")]
    #[test_case(ParkedWake::ContextDropped, Err(NIL_WITHOUT_FINISH_MSG.to_owned()) ; "context_dropped")]
    #[test_case(ParkedWake::JobsGone, Err(NIL_WITHOUT_FINISH_MSG.to_owned()) ; "jobs_gone")]
    fn dispatch_async_wakes_from_its_park(wake: ParkedWake, expected: Result<String, String>) {
        let (tx, rx) = sync_channel(1);
        thread::spawn(move || {
            let _runtime = HOST_RUNTIME.enter();
            let (trigger, token) = CancelToken::new();
            let mut cell = TaskCell::new(token, None, None);
            cell.deadline_secs = Some(DISPATCH_TEST_DEADLINE_SECS);
            let lua = Lua::new();
            let scope = TaskScope::new(&lua, cell);
            let owner = JobOwner::Task(lock_cell(scope.handle()).id);
            with_jobs(&lua, |store| {
                store.start(JobSpec::new(owner.clone(), PARKED_DISPATCH_JOB))
            })
            .unwrap();
            let (finish_tx, finish_rx) = oneshot::channel();
            let reply = HOST_RUNTIME.block_on(async {
                let mut dispatch = pin!(dispatch_async(
                    &lua,
                    Arc::clone(scope.handle()),
                    DISPATCH_TEST_PLUGIN,
                    DISPATCH_TEST_TOOL,
                    finish_rx,
                ));
                let woken = Arc::new(WakeFlag::default());
                let waker = Waker::from(Arc::clone(&woken));
                let parked = dispatch.as_mut().poll(&mut Context::from_waker(&waker));
                assert!(parked.is_pending());
                match wake {
                    ParkedWake::Cancel => trigger.cancel(),
                    ParkedWake::DeadlineMoved => {
                        let mut cell = lock_cell(scope.handle());
                        cell.deadline = Some(Instant::now());
                        cell.deadline_changed.send_replace(());
                    }
                    ParkedWake::Finish => assert!(
                        finish_tx
                            .send(ToolCallReply::plain(Ok(PARKED_DISPATCH_REPLY.to_owned())))
                            .is_ok()
                    ),
                    ParkedWake::ContextDropped => drop(finish_tx),
                    ParkedWake::JobsGone => {
                        with_jobs(&lua, |store| store.kill_owner(&lua, &owner));
                    }
                }
                assert!(woken.0.load(Ordering::Relaxed), "the park was never woken");
                dispatch.await
            });
            drop(scope);
            drop(tx.send(reply.result));
        });
        let result = rx
            .recv_timeout(WATCHDOG_TEST_TIMEOUT)
            .expect("dispatch_async stayed parked");
        assert_eq!(result, expected);
    }

    const MID_WAIT_DELAY: Duration = Duration::from_millis(10);
    const ALREADY_LAPSED_BY: Duration = Duration::from_secs(1);
    const PARKED_DELIVERY_JOB: &str = "echo a; echo b";
    const CHATTY_JOB: &str = "while :; do echo x; done";

    /// Parks only the first delivery, so the later ones queue up behind it.
    #[derive(Default)]
    struct ParkOnce {
        parked: AtomicBool,
        entered: Notify,
        release: Notify,
        finished: AtomicBool,
    }

    #[test]
    fn run_scoped_with_no_callback_in_hand_returns_on_the_first_poll() {
        HOST_RUNTIME.block_on(async {
            let lua = Lua::new();
            let scope = TaskScope::new(&lua, TaskCell::new(CancelToken::none(), None, None));
            assert!(run_scoped(&lua, scope, async {}).now_or_never().is_some());
        });
    }

    enum BodyEnd {
        ReleasingCallback,
        Cancelled,
        PastDeadline,
    }

    // The deadline lapses before the wait, never during it: the outer
    // `until_abandoned` reads the clock right after the inner wait does, so a
    // lapse between the two reads would turn the result into a timeout.
    #[test_case(BodyEnd::ReleasingCallback, true ; "callback_finishes")]
    #[test_case(BodyEnd::Cancelled, false ; "cancel_cuts_the_callback")]
    #[test_case(BodyEnd::PastDeadline, false ; "deadline_cuts_the_callback")]
    fn finished_body_keeps_its_result_over_a_callback_in_hand(
        end: BodyEnd,
        expected_finished: bool,
    ) {
        let (trigger, token) = CancelToken::new();
        let mut trigger = Some(trigger);
        let lua = Lua::new();
        let park = Arc::new(ParkOnce::default());
        let callback = lua
            .create_async_function({
                let park = Arc::clone(&park);
                move |_, _: MultiValue| {
                    let park = Arc::clone(&park);
                    async move {
                        if !park.parked.swap(true, Ordering::Relaxed) {
                            park.entered.notify_one();
                            park.release.notified().await;
                            park.finished.store(true, Ordering::Relaxed);
                        }
                        Ok(())
                    }
                }
            })
            .unwrap();
        let body = async {
            let handle = try_active_task(&lua).unwrap();
            let owner = JobOwner::Task(lock_cell(&handle).id);
            let mut spec = JobSpec::new(owner, PARKED_DELIVERY_JOB);
            spec.on_stdout = Some(lua.create_registry_value(callback.clone()).unwrap());
            spec.on_exit = Some(lua.create_registry_value(callback).unwrap());
            with_jobs(&lua, |store| store.start(spec)).unwrap();
            park.entered.notified().await;
            match end {
                BodyEnd::ReleasingCallback => park.release.notify_one(),
                BodyEnd::Cancelled => {
                    let (trigger, park) = (trigger.take().unwrap(), Arc::clone(&park));
                    HOST_RUNTIME.spawn(async move {
                        sleep(MID_WAIT_DELAY).await;
                        trigger.cancel();
                        park.release.notify_one();
                    });
                }
                BodyEnd::PastDeadline => {
                    let expired = Instant::now() - ALREADY_LAPSED_BY;
                    lock_cell(&handle).deadline = Some(expired);
                    park.release.notify_one();
                }
            }
        };
        let result = HOST_RUNTIME
            .block_on(async {
                timeout(
                    WATCHDOG_TEST_TIMEOUT,
                    run_abandonable(&lua, token, None, body),
                )
                .await
            })
            .expect("run_scoped never returned");
        assert_eq!(result, Ok(()));
        assert_eq!(park.finished.load(Ordering::Relaxed), expected_finished);
    }

    #[test]
    fn chatty_job_does_not_hold_back_a_finished_body() {
        let lua = Lua::new();
        let entered = Arc::new(Notify::new());
        let callback = lua
            .create_async_function({
                let entered = Arc::clone(&entered);
                move |_, _: MultiValue| {
                    let entered = Arc::clone(&entered);
                    async move {
                        entered.notify_one();
                        Ok(())
                    }
                }
            })
            .unwrap();
        let body = async {
            let handle = try_active_task(&lua).unwrap();
            let mut spec = JobSpec::new(JobOwner::Task(lock_cell(&handle).id), CHATTY_JOB);
            spec.on_stdout = Some(lua.create_registry_value(callback).unwrap());
            with_jobs(&lua, |store| store.start(spec)).unwrap();
            entered.notified().await;
        };
        HOST_RUNTIME
            .block_on(async { timeout(WATCHDOG_TEST_TIMEOUT, run_detached(&lua, body)).await })
            .expect("run_scoped never returned");
    }

    const PARTIAL_REPLY_OUTPUT: &str = "partial output";

    /// A doomed handler's cancel hooks get the last word: the reply they
    /// queue carries the output the user already saw, so it must beat the
    /// generic cancelled/timeout error. The reason they are handed is what
    /// lets a tool word its marker.
    #[test_case(true, CANCELLED_MSG ; "cancelled")]
    #[test_case(false, HANDLER_TIMEOUT_MSG ; "deadline")]
    fn dispatch_async_prefers_the_reply_its_cancel_hooks_queued(
        cancelled: bool,
        expected_reason: &str,
    ) {
        let cell = if cancelled {
            TaskCell::new(cancelled_token(), None, None)
        } else {
            let mut cell = TaskCell::new(CancelToken::none(), Some(Instant::now()), None);
            cell.deadline_secs = Some(DISPATCH_TEST_DEADLINE_SECS);
            cell
        };

        let (result, _) = drive_dispatch_with(cell, |lua, finish_tx| {
            let finish_tx = Mutex::new(Some(finish_tx));
            let hook = lua
                .create_function(move |_, reason: String| {
                    if let Some(finish_tx) = finish_tx.lock().unwrap().take() {
                        finish_tx
                            .send(ToolCallReply::err(format!(
                                "{PARTIAL_REPLY_OUTPUT}:{reason}"
                            )))
                            .ok();
                    }
                    Ok(())
                })
                .unwrap();
            register_cancel_hook(lua, hook).unwrap();
        });

        assert_eq!(
            result,
            Err(format!("{PARTIAL_REPLY_OUTPUT}:{expected_reason}"))
        );
    }

    #[test]
    fn delivery_scope_refuses_job_ownership() {
        let lua = Lua::new();

        let delivery = TaskScope::delivery(&lua);
        {
            let _active = delivery.enter();
            assert!(active_task_id(&lua).is_some());
            assert!(job_task_id(&lua).is_none());
        }

        let detached = TaskScope::detached(&lua);
        let _active = detached.enter();
        assert_eq!(job_task_id(&lua), active_task_id(&lua));
    }

    #[test]
    fn fresh_task_scope_shields_callback_from_stale_cancelled_handle() {
        let (lua, _watchdog) = watchdog_lua(false);
        lua.set_app_data::<TaskHandle>(cancelled_handle());

        let scope = TaskScope::detached(&lua);
        let _active = scope.enter();
        let result = timed_loop(&lua).call::<bool>(());

        assert!(result.unwrap());
    }

    #[test]
    fn shutdown_flag_aborts_callback_even_with_fresh_scope() {
        let (lua, _watchdog) = watchdog_lua(true);

        let scope = TaskScope::detached(&lua);
        let _active = scope.enter();
        let (err, _) = hot_loop_expecting_kill(&lua);

        assert!(err.to_string().contains(INTERRUPT_SHUTDOWN_MSG));
    }

    /// Shutdown is checked before the task cell, so a reload or a quit
    /// never queues behind the cleanup grace of every cancelled runaway.
    #[test]
    fn shutdown_outranks_the_cleanup_grace() {
        let (lua, _watchdog) = watchdog_lua(true);
        let armed = Instant::now();
        lua.set_app_data::<TaskHandle>(cancelled_handle());

        let (err, killed) = hot_loop_expecting_kill(&lua);

        assert!(err.to_string().contains(INTERRUPT_SHUTDOWN_MSG));
        assert!(
            killed - armed < KILL_GRACE,
            "shutdown waited out the cleanup grace"
        );
    }

    /// JIT-compiled code must still hit the interrupt, and the timeout
    /// path gets the same cleanup grace as the cancel path: a timed-out
    /// handler also has children to settle and a buf to rerender.
    #[test]
    fn jit_busy_loop_killed_a_grace_after_the_deadline() {
        let (lua, _watchdog) = watchdog_lua(false);
        install_compiler(&lua, true);

        let armed = Instant::now();
        let cell = TaskCell::new(CancelToken::none(), Some(armed + JIT_DEADLINE), None);
        lua.set_app_data::<TaskHandle>(Arc::new(Mutex::new(cell)));

        let (err, killed) = hot_loop_expecting_kill(&lua);

        assert!(err.to_string().contains(INTERRUPT_DEADLINE_MSG));
        assert!(
            killed - armed >= JIT_DEADLINE + KILL_GRACE,
            "kill skipped the cleanup grace"
        );
    }

    #[tokio::test]
    async fn spawn_async_task_runs_and_decrements_gate() {
        LocalSet::new()
            .run_until(async {
                let lua = enqueue_test_lua();
                let task = pending_task(
                    &lua,
                    CancelToken::none(),
                    Some(Instant::now() + Duration::from_secs(5)),
                );

                let g = Rc::new(gate());
                spawn_async_task(&lua, &g, task);

                for _ in 0..10 {
                    yield_now().await;
                    if g.in_flight() == 0 {
                        return;
                    }
                }
                panic!("gate count never reached 0 after draining");
            })
            .await;
    }

    const WARNED_PLUGIN: &str = "gapped";
    const SECOND_WARNED_PLUGIN: &str = "other";
    const WARNED_SUBJECT: &str = "TurnStart";
    const OTHER_SUBJECT: &str = "tool.*.input";

    fn flashes(rx: &mut UnboundedReceiver<UiAction>) -> Vec<String> {
        iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|action| match action {
                UiAction::FlashFor { text: msg, .. } => Some(msg),
                _ => None,
            })
            .collect()
    }

    /// Re-decided on every event and call, so without the dedup the user would
    /// see the same gap for as long as it lasts.
    #[test]
    fn a_permission_gap_is_shown_once_per_plugin_per_subject() {
        let lua = Lua::new();
        let (ui_tx, mut ui_rx) = unbounded_channel();
        lua.set_app_data(HostUi(Some(ui_tx)));
        let warn = |plugin: &str, subject: &str| {
            warn_plugin_once(&lua, plugin, subject, || format!("{plugin}/{subject}"));
        };

        warn(WARNED_PLUGIN, WARNED_SUBJECT);
        warn(WARNED_PLUGIN, WARNED_SUBJECT);
        warn(WARNED_PLUGIN, OTHER_SUBJECT);
        warn(SECOND_WARNED_PLUGIN, WARNED_SUBJECT);

        assert_eq!(
            flashes(&mut ui_rx),
            [
                format!("{WARNED_PLUGIN}/{WARNED_SUBJECT}"),
                format!("{WARNED_PLUGIN}/{OTHER_SUBJECT}"),
                format!("{SECOND_WARNED_PLUGIN}/{WARNED_SUBJECT}"),
            ]
        );
    }

    const LOADING_PLUGIN: &str = "loading";
    const LAYERED_SLOT: &str = "loading.complete";

    /// A plugin is not in the map until its load finishes, so only a layer
    /// that costs nothing may steer a chain before then.
    #[test_case(LayerCost::Named(&[]), true ; "a_free_layer_steers")]
    #[test_case(LayerCost::Named(&[Permission::Net]), false ; "a_priced_layer_waits")]
    #[test_case(LayerCost::TOTAL, false ; "a_total_price_waits")]
    fn a_layer_from_a_plugin_still_loading(cost: LayerCost<'static>, allowed: bool) {
        let lua = Lua::new();
        let plugins = PluginMap::default();
        let layer = SlotLayer {
            plugin: LOADING_PLUGIN.into(),
            func: lua.create_function(|_, ()| Ok(())).unwrap(),
            ceiling: None,
        };
        assert_eq!(
            layer_delegation(&lua, &plugins, cost)(&layer, LAYERED_SLOT),
            allowed
        );
    }

    fn deadline_cell(call: &Arc<CallScope>, deadline: Instant, expire: DeadlineExpire) -> TaskCell {
        let mut cell = TaskCell::new(call.cancel().clone(), Some(deadline), None);
        cell.call = Some(Arc::clone(call));
        cell.deadline_expire = expire;
        cell
    }

    #[test_case(false, DeadlineExpire::Timeout, Some(KillReason::Deadline) ; "a_foreground_call_times_out")]
    #[test_case(true, DeadlineExpire::Timeout, None ; "a_moved_call_outlives_its_deadline")]
    #[test_case(false, DeadlineExpire::Background, None ; "a_background_expiry_waits_for_its_move")]
    fn a_lapsed_deadline_dooms_only_a_call_still_waited_for(
        moved: bool,
        expire: DeadlineExpire,
        doomed: Option<KillReason>,
    ) {
        let (call, _run, _task) = call_scope(moved);
        let now = Instant::now();
        let cell = deadline_cell(&call, now, expire);
        assert_eq!(cell.doomed(now + Duration::from_secs(1)), doomed);
    }

    #[test_case(false, Err(HANDLER_TIMEOUT_MSG) ; "a_foreground_call_is_abandoned")]
    #[test_case(true, Ok(()) ; "a_moved_call_runs_on")]
    #[tokio::test]
    async fn until_abandoned_stops_timing_a_moved_call(
        moved: bool,
        expected: Result<(), &'static str>,
    ) {
        let (call, _run, _task) = call_scope(moved);
        let handle = deadline_cell(&call, Instant::now(), DeadlineExpire::Timeout).into_handle();
        let out = wake_or_fail(until_abandoned(yield_now(), &handle)).await;
        assert_eq!(out, expected);
    }

    #[test_case(false, true  ; "main_agent")]
    #[test_case(true,  false ; "subagent_without_the_tool")]
    fn receipt_offers_task_stop_only_to_the_main_agent(subagent: bool, offers_stop: bool) {
        let suffix = MoveTrigger::User.receipt_suffix(MOVED_CALL_ID, subagent);

        assert!(suffix.contains(&receipt_tag(MOVED_CALL_ID)), "{suffix}");
        assert_eq!(suffix.contains(STOP_TOOL), offers_stop, "{suffix}");
    }

    /// Lost wake-ups are a race inside tokio's channel (#2006), so this keeps
    /// sends landing while the drains run. Every round waits for its answer,
    /// which makes a single lost wake-up stop the whole test.
    #[test]
    fn draining_a_channel_keeps_the_local_set_awake() {
        const CHANNELS: usize = 4;
        const SENDERS: usize = 3;
        const ROUNDS: usize = 20_000;
        const BURST: usize = 8;
        const LIMIT: Duration = Duration::from_secs(120);
        const LOCAL_SET_ASLEEP: &str = "the LocalSet lost a wake-up";

        let (done_tx, done_rx) = sync_channel(1);
        thread::spawn(move || {
            let local = LocalSet::new();
            let drains = TaskTracker::new();
            for _ in 0..CHANNELS {
                let (tx, mut rx) = unbounded_channel::<Arc<Semaphore>>();
                for _ in 0..SENDERS {
                    let tx = tx.clone();
                    HOST_RUNTIME.spawn(async move {
                        let answered = Arc::new(Semaphore::new(0));
                        for _ in 0..ROUNDS {
                            for _ in 0..BURST {
                                tx.send(Arc::clone(&answered)).unwrap();
                            }
                            let answers = answered.acquire_many(BURST as u32).await;
                            answers.unwrap().forget();
                        }
                    });
                }
                drains.spawn_local_on(
                    async move {
                        while let Some(first) = rx.recv().await {
                            iter::once(first)
                                .chain(iter::from_fn(|| try_recv(&mut rx).ok()))
                                .for_each(|answered| answered.add_permits(1));
                        }
                    },
                    &local,
                );
            }
            drains.close();
            HOST_RUNTIME.block_on(local.run_until(drains.wait()));
            let _ = done_tx.send(());
        });
        done_rx.recv_timeout(LIMIT).expect(LOCAL_SET_ASLEEP);
    }
}
