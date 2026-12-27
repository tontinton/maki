//! One session's driver: it owns the runtime, projects the agent's events,
//! folds them into the log and answers the host's requests. It is the only
//! writer of the session's view, queue and asks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::future::{Future, pending};
use std::iter;
use std::mem;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures::FutureExt;
use maki_agent::agent::{live_snapshot, retitle_live};
use maki_agent::headless::{self, Batch, Canceller, SessionInput, batch_key};
use maki_agent::mcp::McpHandle;
use maki_agent::{
    AgentEvent, AgentInput, AgentMode, CompactTrigger, Cutter, Delivery, EndReason as ControlEnd,
    Envelope, InputId, InputSource, McpCommand, RunTotals, SessionControl, SessionDefaults,
    SessionEndReason, SessionSpend, SubagentInfo,
};
use maki_protocol::{
    ApiError, Ask, AskId, AskKinds, AskResolver, Attendance, BackgroundTask, BtwId, BtwUpdate,
    CancelTarget, ClientKind, Command, CommandAck, CommandInfo, CommandKey, CommittedMessage,
    ConfigChange, Cursor, DropReason, EndReason, ImageMediaType, MessageId, Mode, Origin,
    PermissionAsk, ProjectAnswers, PromptInput, QueueItem, QueueItemId, QueuedWork, RejectCode,
    ResumePoint, RunCause, RunId, RunRecord, SessionConfig, SessionEvent, SessionId, SessionTotals,
    SessionView, ShellId, SteerKind, Subscriber, Subscription, SubscriptionId, ToolCall,
    ToolCallId, ToolInfo, ToolStatus, feature,
};
use maki_providers::model::Model;
use maki_providers::{ImageSource, Message, RequestOptions, Role};
use maki_storage::sessions::{SAVE_FAILED, StoredThinking, normalize_title};
use maki_storage::{StateDir, paths};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::{self, AbortHandle};
use tokio::time;
use unicode_segmentation::UnicodeSegmentation;

use self::plan::PlanText;
use self::wake::due;
use super::acks::{Acks, digest};
use super::lists::Lists;
use super::log::{EventLog, Gone};
use super::moves::Moves;
use super::paths::Found;
use super::rules::{Rules, Work};
use super::shell::Shells;
use super::ui::{PluginLists, PluginUi};
use super::{
    HostSettings, LiveSummary, LocalInput, LocalWork, Registration, Request, Transcript, TrustAsk,
    TrustGate, agent_mode, chat_options, cut_at, ended, internal, looked_up, mint, not_subscribed,
    parse_thinking, rejected, runnable_mode, session_ref, unknown, unsupported, with_plan_file,
};
use crate::asks::{
    AskKind, AskRouter, Audience, RaisedQuestion, Waiter, allowed_once, answers, file_context,
};
use crate::clock::{epoch_ms, now_ms, until};
use crate::lua::LuaHost;
use crate::persist::{Recorder, StorageWriter};
use crate::projection::{self, Child, Input, Projected, Projection};
use crate::runtime::{JoinKey, Posted, RuntimeEvents, SessionRuntime, Steering};
use crate::services::btw::BtwRequest;
use crate::services::commands::{Attached, Queued, SessionCommands};
use crate::services::quota::{Asked, Quotas};
use crate::services::trust::FolderAnswer;
#[cfg(any(test, feature = "testing"))]
use crate::testing::sessions::Gate;

mod live;
mod plan;
mod wake;

const ITEM_NOT_QUEUED: &str = "the item already left the queue";
const ITEM_TAKEN: &str = "the run in flight already took the item";
const BEFORE_NOT_QUEUED: &str = "the item to move before is not queued";
const CALL_NOT_RUNNING: &str = "no call of the session runs under this id";
const SUBAGENT_NOT_RUNNING: &str = "no subagent of the session runs under this id";
const TASK_RUNNING: &str = "the task still runs";
const TASK_NOT_RUNNING: &str = "no task of the session runs under this id";
/// A title is drawn on one row, wherever it goes.
const MAX_TITLE_BYTES: usize = 256;
const BLANK_TITLE: &str = "a title needs something to show";
const PLAN_MODE_LEADS: &str = "in plan mode the plan file is the one the mode names";
const REASON_SEPARATOR: &str = "; ";
const NO_CONFIG: &str = "the session announced no config";
const NEVER_STARTED: &str = "the session ended before this work started";
const UNRUNNABLE_WORK: &str = "this host cannot run the queued work";
const UNRESOLVED_MODEL: &str = "the host did not resolve the model";
const BTW_NOT_RUNNING: &str = "no side question of the session runs under this id";
const BTW_CANCELLED: &str = "the side question was cancelled";
const BTW_RUNNING: &str = "a side question of the session already runs under this id";
const NEVER_CONNECTED: &str = "the session ended before it connected to its model";
const BTW_HELD_FOR_TRUST: &str =
    "the session calls no model until its folder's trust is settled in this process";
const SHELL_HELD_FOR_TRUST: &str =
    "the session runs no command until its folder's trust is settled in this process";
/// How long a session that ends waits for its last write. A network disk or a
/// busy one can take many seconds and still work. A process that ends hosts has
/// to give them at least this.
pub const WRITER_DRAIN: Duration = Duration::from_secs(30);

/// What a driver starts from, besides its runtime.
pub(super) struct Opening {
    pub(super) session: SessionId,
    pub(super) cwd: PathBuf,
    pub(super) model: String,
    /// With its plan file named.
    pub(super) mode: Mode,
    pub(super) defaults: SessionDefaults,
    /// What the config asks for, which gives each model its thinking level
    /// until somebody picks one. `None` for an attached session, whose frontend
    /// settles it.
    pub(super) configured: Option<SessionDefaults>,
    /// What the user has to hear about how the session opened.
    pub(super) notice: Option<String>,
    pub(super) is_thinking_picked: bool,
    /// Read once at open, like the TUI does at launch.
    pub(super) commands: SessionCommands,
    /// Whose prompts join the commands once its servers are up, and whose
    /// servers a client turns on and off.
    pub(super) mcp: Option<McpHandle>,
    pub(super) lists: Lists,
    pub(super) shells: Shells,
    pub(super) quotas: Quotas,
    /// Where plan files start.
    pub(super) storage: StateDir,
    /// The project the session's rounds are billed in, which moves with its
    /// folder. `None` for a session that stays in the folder it opened in.
    pub(super) usage_cwd: Option<Arc<ArcSwap<String>>>,
    pub(super) history: Vec<Message>,
    /// What the turns in `history` did, see [`earlier::told`].
    ///
    /// [`earlier::told`]: super::earlier::told
    pub(super) earlier: Vec<Projected>,
    pub(super) title: Option<String>,
    /// The window it runs with.
    pub(super) context_window: u32,
    /// The session's own cap on that window.
    pub(super) context_cap: Option<u32>,
    /// What a stored session spent before this host opened it.
    pub(super) carried: Option<Carried>,
    /// Trust is fixed for the frame (decision 10), so this is too.
    pub(super) project_answers: ProjectAnswers,
    /// Raised before the session takes any input.
    pub(super) trust: Option<TrustGate>,
    pub(super) settings: HostSettings,
    /// Hears of asks nobody attends.
    pub(super) lua: Option<LuaHost>,
    pub(super) plugin_ui: Option<PluginUi>,
    /// See [`BackgroundMode::Wake`].
    ///
    /// [`BackgroundMode::Wake`]: maki_protocol::BackgroundMode::Wake
    pub(super) wakes: bool,
    pub(super) recorder: Recorder,
    /// The process's one writer, which lives as long as a session of the host
    /// stores through it. `None` when that is the one of its frontend, see
    /// [`AttachingHost::save_through`].
    ///
    /// [`AttachingHost::save_through`]: super::AttachingHost::save_through
    pub(super) writer: Option<Arc<StorageWriter>>,
}

/// What a stored session spent before this open, as it recorded it.
pub(super) struct Carried {
    /// Without what `pricing` is still at.
    pub(super) totals: SessionTotals,
    /// `provider/model` it recorded.
    pub(super) model: String,
    /// The context it last filled, so a client shows it before the next turn.
    pub(super) context_size: Option<u32>,
    pub(super) pricing: Option<PendingCost>,
}

/// Costs by model that the open did not wait for. One no provider serves any
/// more is left out: its cost stays unknown rather than priced at another
/// model's rates.
pub(super) type PendingCost = Pin<Box<dyn Future<Output = Vec<(String, f64)>> + Send>>;

/// The carried spend, still being priced.
struct Pricing {
    model: String,
    cost: PendingCost,
}

/// Ends with the panic of whatever it waited for.
type Finish = Pin<Box<dyn Future<Output = thread::Result<()>> + Send>>;

/// `Running`, `Finishing`, `Finished`, `Saving` and `Saved`, in that order. The
/// host serves requests all the way, so a close that comes late still gets its
/// answer.
enum Lifecycle {
    Running(Box<SessionRuntime>),
    /// The runtime went to `finish`. `stop` cuts its wait for background
    /// work short, and is spent once sent.
    Finishing {
        finish: Finish,
        stop: Option<oneshot::Sender<SessionEndReason>>,
    },
    /// The agent is gone. What it said last may still have to be heard.
    Finished,
    /// All of it was heard, and the last of it is on its way to the disk.
    Saving(Finish),
    Saved,
}

impl Lifecycle {
    /// What [`finished`] waited for is over.
    fn finish(&mut self) {
        *self = match self {
            Self::Saving(_) => Self::Saved,
            _ => Self::Finished,
        };
    }
}

/// Work the host handed the idle agent, whose run has not started yet.
/// There is one at most, since the host hands work only to an idle agent.
///
/// Its run opens on the agent's own `RunStarted`, not at the hand-over: the
/// agent may run something else first (a compaction a plugin asked for, unless
/// the host starts those), and that run must keep its own cause. What may join
/// it is offered at the hand-over, so its first turn boundary finds it.
struct Dispatch {
    /// What the run that answers it names in its `RunOrigin`.
    input: InputId,
    cause: RunCause,
    /// The sender of its item.
    by: Option<SubscriptionId>,
    /// How many of its prompts the run itself draws, see [`Driver::batched`].
    unshown: usize,
}

/// What the root run, handed over or open, takes off the queue at a turn
/// boundary.
enum Joining {
    /// Nothing: no run is open, it compacts, or a cut ends it.
    Closed,
    /// Steers, and the prompts that share its key. A run that resolves an
    /// MCP prompt has no key, so only steers join it.
    Open(Option<JoinKey>),
}

impl Joining {
    fn takes(&self, queued: &QueueItem, key: &JoinKey) -> bool {
        match self {
            Self::Closed => false,
            Self::Open(run_key) => queued.steer || run_key.as_ref() == Some(key),
        }
    }
}

impl Dispatch {
    /// Whether the root agent's `event` starts this work's run, or ends the
    /// work before its run could start: an error while no root run is open.
    fn opened_by(&self, event: &AgentEvent, root_running: bool) -> bool {
        match event {
            AgentEvent::RunStarted { origin } => origin.input() == Some(self.input),
            AgentEvent::Error { .. } => !root_running,
            _ => false,
        }
    }
}

pub(super) struct Driver {
    session: SessionId,
    cwd: PathBuf,
    home: Option<PathBuf>,
    log: EventLog,
    /// Streams their readers dropped, which start a rebind grace.
    gone: UnboundedReceiver<Gone>,
    lua: Option<LuaHost>,
    plugin_ui: Option<PluginUi>,
    projection: Projection<fn() -> String>,
    lifecycle: Lifecycle,
    events: RuntimeEvents,
    events_ended: bool,
    /// The runtime's, so a run that wakes while it finishes still cancels.
    canceller: Canceller,
    spend: SessionSpend,
    settled: SessionTotals,
    pricing: Option<Pricing>,
    defaults: SessionDefaults,
    /// See [`Opening::configured`].
    /// See [`Opening::notice`]. The first client with a user gets it, since no catch-up
    /// tells of one.
    notice: Option<String>,
    configured: Option<SessionDefaults>,
    is_thinking_picked: bool,
    /// The subscriptions of the frontend in this process, whose user
    /// [asks](Request::Asked) for a level. It gets another when it was gone for long.
    frontend: Vec<SubscriptionId>,
    commands: SessionCommands,
    /// Taken once its servers are up, when their prompts join `commands`.
    mcp_pending: Option<McpHandle>,
    mcp: Option<McpHandle>,
    lists: Lists,
    btws: Btws,
    moves: Moves,
    rules: Rules,
    shells: Shells,
    quotas: Quotas,
    plan: PlanText,
    /// The runtime's, so the host takes back a model it could not connect.
    kept_model: watch::Receiver<String>,
    storage: StateDir,
    /// See [`Opening::usage_cwd`].
    usage_cwd: Option<Arc<ArcSwap<String>>>,
    project_answers: ProjectAnswers,
    router: AskRouter,
    /// How the folder's trust ask ended, in this session or another.
    trust_settled: Option<watch::Receiver<FolderAnswer>>,
    recorder: Recorder,
    writer: Option<Arc<StorageWriter>>,
    raised: UnboundedReceiver<RaisedQuestion>,
    requests: UnboundedReceiver<Request>,
    requests_ended: bool,
    registration: Registration,
    acks: Acks,
    /// The acks of drafts, which come with every keystroke and would push out
    /// those of prompts.
    draft_acks: Acks,
    dispatched: Option<Dispatch>,
    /// Who asked for each rewind the agent has yet to take, oldest first,
    /// so its cut or its miss names the client that asked.
    rewinds: VecDeque<SubscriptionId>,
    /// Each subagent's inbox, by the call that opened it, as its stamped
    /// events name it. `SubagentSend` finds it through the fold's `Origin`.
    inboxes: HashMap<String, Inbox>,
    /// Who sent each subagent a message. Kept past its inbox, which several
    /// sessions of one call can take turns in.
    messaged_by: HashMap<SessionId, HashSet<SubscriptionId>>,
    /// The fold's name of each root run, by the agent's, which everything a
    /// run started carries for good. So an ask of work that outlived its run
    /// still finds whose work it is.
    root_runs: HashMap<u64, RunId>,
    /// The prompts the open run has yet to draw. It draws its own before it takes any
    /// other, and by then it may have taken one the host has yet to hear of.
    unshown: usize,
    /// Whose prompts each root run read on its way, `None` for one that came
    /// from no client.
    steered_by: HashMap<RunId, HashSet<Option<SubscriptionId>>>,
    /// See [`Opening::wakes`].
    wakes: bool,
    /// What an in-process frontend built for the items it queued, kept
    /// while each can still run.
    local: HashMap<QueueItemId, LocalWork>,
    /// Where the run in flight takes queued prompts from. The queue stays
    /// the fold's: this only holds what the run took until it lands.
    steering: Arc<Steering>,
    joining: Joining,
    input_ended: bool,
    end_reason: Option<EndReason>,
    closers: Vec<oneshot::Sender<SessionTotals>>,
}

/// Where a subagent takes messages typed for it, and the settings they run
/// under. Weak, so a subagent that ended is not kept alive for its inbox.
struct Inbox {
    control: Weak<SessionControl>,
    opts: Option<RequestOptions>,
}

/// The side questions in flight. Each runs as its own task and hands its
/// updates to the driver, which logs them, so they keep the log's order.
struct Btws {
    updates: UnboundedSender<(BtwId, BtwUpdate)>,
    updated: UnboundedReceiver<(BtwId, BtwUpdate)>,
    running: HashMap<BtwId, Btw>,
}

struct Btw {
    task: AbortHandle,
    /// Who asked, so every update names the command that caused it.
    by: SubscriptionId,
}

impl Default for Btws {
    fn default() -> Self {
        let (updates, updated) = unbounded_channel();
        Self {
            updates,
            updated,
            running: HashMap::new(),
        }
    }
}

/// An ask the router left for someone to answer.
struct Admitted {
    waiter: Waiter,
    audience: Audience,
    attended: bool,
}

/// What an in-process frontend's post brings beside its command.
struct Queuing {
    local: Option<Box<LocalWork>>,
    /// The run in flight took the item before the host heard of it.
    held: bool,
}

/// What a command names, resolved by the host before the command got here.
struct Resolved {
    /// Of a `ConfigChange::Model`.
    model: Option<Model>,
    path: Option<Found>,
}

struct PermissionRequest {
    id: String,
    tool: String,
    scopes: Vec<String>,
    reason: Option<String>,
    /// The agent's name of the root run the asking work started in.
    run_id: u64,
}

impl Driver {
    pub(super) fn new(
        opening: Opening,
        runtime: SessionRuntime,
        events: RuntimeEvents,
        raised: UnboundedReceiver<RaisedQuestion>,
        requests: UnboundedReceiver<Request>,
        registration: Registration,
    ) -> Self {
        let Opening {
            session,
            cwd,
            model,
            mode,
            defaults,
            configured,
            notice,
            is_thinking_picked,
            commands,
            mcp,
            mut lists,
            shells,
            quotas,
            storage,
            usage_cwd,
            history,
            earlier,
            title,
            context_window,
            context_cap,
            carried,
            project_answers,
            trust,
            settings,
            lua,
            plugin_ui,
            wakes,
            recorder,
            writer,
        } = opening;
        let (gone_tx, gone) = unbounded_channel();
        let mut log = EventLog::opening(&settings, gone_tx);
        let tools = runtime
            .tool_names()
            .iter()
            .map(|name| ToolInfo { name: name.clone() })
            .collect();
        log.publish(None, None, SessionEvent::Tools { tools });
        let told_at_open = recorder.told_at_open(&mode);
        let config = SessionConfig {
            model,
            mode,
            thinking: defaults.thinking.map(|thinking| thinking.to_string()),
            fast: defaults.fast,
            yolo: runtime.permissions().is_yolo(),
            workflow: defaults.workflow,
            context_window: context_cap,
        };
        log.publish(None, None, SessionEvent::Config { config });
        let plugin_commands = lists_of(plugin_ui.as_ref()).commands;
        let offered = catalog(commands.list().0, &plugin_commands);
        log.publish(None, None, SessionEvent::Commands { commands: offered });
        lists.tell(&mut log);
        let messages: Vec<CommittedMessage> = history
            .into_iter()
            .map(|mut message| CommittedMessage {
                id: projection::named(&mut message, || MessageId(mint())),
                message,
            })
            .collect();
        let last_message = messages.last().map(|committed| committed.id.clone());
        if !messages.is_empty() {
            let reset = SessionEvent::HistoryReset {
                keep_through: None,
                messages,
            };
            log.publish(None, None, reset);
        }
        for Projected { origin, event } in earlier {
            log.publish(origin, None, event);
        }
        if let Some(title) = title {
            log.publish(None, None, SessionEvent::Title { title });
        }
        for event in told_at_open {
            log.publish(None, None, event);
        }
        let (settled, pricing) = match carried {
            Some(Carried {
                totals,
                model,
                context_size,
                pricing,
            }) => {
                // Spent before, so it rides a `Usage` whose turn spent
                // nothing, and the view shows it from the first event.
                log.publish(
                    None,
                    None,
                    SessionEvent::Usage {
                        message: last_message.unwrap_or_else(|| MessageId(mint())),
                        model: model.clone(),
                        turn: SessionTotals::default(),
                        totals: totals.clone(),
                        context_size,
                        context_window,
                        stop_reason: None,
                    },
                );
                let pricing = pricing.map(|cost| Pricing { model, cost });
                (totals, pricing)
            }
            None => (SessionTotals::default(), None),
        };
        let permissions = Arc::clone(runtime.permissions());
        let mut driver = Self {
            session,
            cwd,
            home: paths::home(),
            log,
            gone,
            lua,
            plugin_ui,
            projection: Projection::new(mint as fn() -> String, settled.clone()),
            router: AskRouter::new(runtime.answer_tx().clone(), settings.unattended_asks),
            canceller: runtime.canceller(),
            steering: runtime.steering(),
            kept_model: runtime.kept_model(),
            spend: runtime.spend().clone(),
            lifecycle: Lifecycle::Running(Box::new(runtime)),
            events,
            events_ended: false,
            settled,
            pricing,
            defaults,
            plan: PlanText::new(configured.is_some()),
            configured,
            notice,
            is_thinking_picked,
            frontend: Vec::new(),
            commands,
            mcp_pending: mcp.clone(),
            mcp,
            lists,
            btws: Btws::default(),
            moves: Moves::default(),
            rules: Rules::new(permissions, registration.saved_rules()),
            shells,
            quotas,
            storage,
            usage_cwd,
            project_answers,
            trust_settled: trust.as_ref().map(|gate| gate.settled.clone()),
            recorder,
            writer,
            raised,
            requests,
            requests_ended: false,
            registration,
            acks: Acks::default(),
            draft_acks: Acks::default(),
            dispatched: None,
            rewinds: VecDeque::new(),
            inboxes: HashMap::new(),
            messaged_by: HashMap::new(),
            root_runs: HashMap::new(),
            unshown: 0,
            steered_by: HashMap::new(),
            wakes,
            local: HashMap::new(),
            joining: Joining::Closed,
            input_ended: false,
            end_reason: None,
            closers: Vec::new(),
        };
        driver.publish_plugin_lists();
        if let Some(TrustAsk { ask, apply }) = trust.and_then(|gate| gate.ask)
            && let Some(admitted) = driver.admit(AskKind::Trust, Vec::new(), Waiter::Trust(apply))
        {
            driver.raise(ask, None, None, admitted);
        }
        driver.recorder.opened(&driver.log.view);
        driver.log.opened();
        driver
    }

    /// The select is biased, and its order is the point. The agent's events
    /// come first, so a question or a command meets the state they led to,
    /// and a question whose call already ended is seen as ended. A dropped
    /// stream starts its grace before any request is taken. Deadlines come
    /// after requests, so an answer that arrives with its `deny_after` still
    /// wins. A wake comes after requests too, so a prompt or a hold sent before
    /// it goes first. A live tool body comes after them all, so a chatty call
    /// can't starve them. The end comes last, once the session said everything.
    ///
    /// Each step ends in a checkpoint, but one that only streamed a piece of
    /// something, which stores nothing and comes by the thousand.
    ///
    /// A session whose agent panicked is stored like any other. Then its panic
    /// goes on, and nobody is told that the session ended well.
    pub(super) async fn run(mut self) {
        let mut panicked = None;
        #[cfg(any(test, feature = "testing"))]
        let mut gate = Gate::new();
        while !matches!(self.lifecycle, Lifecycle::Saved) {
            #[cfg(any(test, feature = "testing"))]
            gate.pass().await;
            let deadline = self.next_deadline();
            let mailbox = self.waking_mailbox();
            tokio::select! {
                biased;
                envelope = self.events.next(), if !self.events_ended => match envelope {
                    Some(envelope) => {
                        let streams = is_piece(&envelope.event);
                        self.on_envelope(envelope).await;
                        if streams {
                            continue;
                        }
                    }
                    None => {
                        self.events_ended = true;
                        let cut = self.projection.finish(now_ms());
                        self.publish_projected(cut, None);
                        self.fail_unstarted();
                        self.begin_finishing();
                    }
                },
                Some(raised) = self.raised.recv() => self.on_question(raised),
                Some((id, update)) = self.btws.updated.recv() => self.on_btw(id, update),
                said = self.shells.heard() => {
                    let is_end = said.is_end();
                    self.shells.hear(said, &mut self.log);
                    if !is_end {
                        continue;
                    }
                    self.offer_steering();
                    self.end_if_drained();
                }
                (providers, by) = self.quotas.heard() => {
                    self.log.publish(None, by, SessionEvent::Quota { providers });
                }
                (path, text) = self.plan.read() => self.on_plan_text(path, text),
                () = self.moves.answered() => {}
                Ok(()) = self.kept_model.changed() => self.on_model_kept(),
                Some(gone) = self.gone.recv() => self.log.gone(&gone),
                () = mcp_ready(self.mcp_pending.as_ref()), if self.mcp_pending.is_some() => {
                    self.mcp_pending = None;
                    self.publish_commands();
                }
                // A session on its way out shuts its servers down, which is no
                // news of theirs.
                () = self.lists.changed(), if matches!(self.lifecycle, Lifecycle::Running(_)) => {
                    self.lists.tell(&mut self.log);
                }
                heard = self.rules.heard() => self.rules.hear(heard, &mut self.log, &mut self.acks),
                cost = priced(self.pricing.as_mut()), if self.pricing.is_some() => self.on_priced(&cost),
                request = self.requests.recv(), if !self.requests_ended => match request {
                    Some(request) => self.on_request(request),
                    None => {
                        self.requests_ended = true;
                        self.stop(SessionEndReason::Shutdown, EndReason::Shutdown);
                    }
                },
                () = due(mailbox.as_ref()), if mailbox.is_some() => self.start_wake(),
                () = answered_elsewhere(self.trust_settled.as_mut()), if self.router.awaits_trust() => {
                    let withdrawn = self.router.withdraw_trust();
                    self.publish_withdrawn(withdrawn);
                    self.dispatch();
                }
                () = until(deadline) => self.on_deadline(),
                () = self.projection.changed() => {
                    let projected = self.projection.sample();
                    self.publish_projected(projected, None);
                }
                finished = finished(&mut self.lifecycle) => {
                    panicked = panicked.or(finished.err());
                    self.lifecycle.finish();
                }
            }
            self.moves.settle(&self.log.view, &mut self.acks);
            self.shells.settle(&self.log.view);
            let is_cutting = !self.rewinds.is_empty();
            self.recorder.checkpoint(&self.log.view, is_cutting);
            // Every command ends before the session does.
            let is_over = self.events_ended && self.shells.is_idle();
            if is_over && matches!(self.lifecycle, Lifecycle::Finished) {
                self.lifecycle = Lifecycle::Saving(self.save_last());
            }
        }
        if let Some(panic) = panicked {
            resume_unwind(panic);
        }
        // The session is on disk by now, so a client told it ended finds it
        // there.
        self.finalize();
    }

    /// Stores what is left and lets go of the recorder, and so of the claim if
    /// nobody else has a clone. Then the session can open again as soon as it
    /// ended. The host's last live session shuts the writer down too, with its
    /// last try at every write still owed. A session that ends without its last
    /// write is named on stderr, since a host draws no screen and its process may
    /// exit right after. The writer of a frontend is not the host's to shut down,
    /// and what it could not write is told in the frontend.
    fn save_last(&mut self) -> Finish {
        let recorder = mem::take(&mut self.recorder);
        recorder.finish(&self.log.view, self.root_running());
        let id = recorder.session().map(|session| session.id);
        let writer = self.writer.take();
        let flushed = writer.is_none().then(|| recorder.flush()).flatten();
        Box::pin(async move {
            if let Some(writer) = writer {
                for unsaved in writer.part(id, WRITER_DRAIN).await {
                    eprintln!("{SAVE_FAILED}{unsaved}");
                }
            }
            if let Some(flushed) = flushed {
                let _ = time::timeout(WRITER_DRAIN, flushed).await;
            }
            Ok(())
        })
    }

    fn finalize(mut self) {
        self.steering.release();
        self.drop_queue(DropReason::SessionEnded, None);
        let mut totals = self.settled;
        projection::add(&mut totals, &projection::spent(self.spend.totals()));
        // Nobody ended it, so it was stopped from outside.
        let reason = self.end_reason.unwrap_or(EndReason::Shutdown);
        let subscriptions: Vec<SubscriptionId> = self
            .log
            .clients()
            .iter()
            .map(|client| client.id.clone())
            .collect();
        self.registration.ended(&self.session, &subscriptions, || {
            self.log.end(reason, totals.clone());
            self.log.close()
        });
        for closer in self.closers {
            let _ = closer.send(totals.clone());
        }
    }

    fn runtime(&self) -> Option<&SessionRuntime> {
        match &self.lifecycle {
            Lifecycle::Running(runtime) => Some(runtime.as_ref()),
            _ => None,
        }
    }

    async fn on_envelope(&mut self, envelope: Envelope) {
        let Envelope {
            event,
            subagent,
            run_id,
        } = envelope;
        let running = self.root_running();
        let waiting = self.dispatched.as_ref();
        let waiting = waiting.filter(|dispatch| !dispatch.opened_by(&event, running));
        let waiting = waiting.map_or(&[][..], |dispatch| dispatch.cause.items());
        self.recorder
            .record(&event, subagent.as_ref(), &self.log.view, waiting);
        let permission = match &event {
            AgentEvent::PermissionRequest {
                id,
                tool,
                scopes,
                reason,
            } => Some(PermissionRequest {
                id: id.clone(),
                tool: tool.to_string(),
                scopes: scopes.clone(),
                reason: reason.clone(),
                run_id,
            }),
            _ => None,
        };
        let opens_root_run = subagent.is_none() && matches!(event, AgentEvent::RunStarted { .. });
        if subagent.is_none() {
            if let Some(dispatch) = self
                .dispatched
                .take_if(|dispatch| dispatch.opened_by(&event, running))
            {
                self.start(dispatch);
                if opens_root_run {
                    self.name_root_run(run_id);
                    return;
                }
            }
            if let AgentEvent::QueueItemConsumed { text, .. } = &event {
                match self.unshown.checked_sub(1) {
                    Some(left) => self.unshown = left,
                    None => self.steered(text),
                }
            }
        }
        if let Some(info) = &subagent {
            self.note_inbox(info);
        }
        let ends_rewind = subagent.is_none()
            && matches!(
                event,
                AgentEvent::HistoryCut { .. } | AgentEvent::RewindMissed
            );
        let (by, cut) = match (&event, &subagent) {
            (
                AgentEvent::HistoryCut {
                    keep_through,
                    context_size,
                },
                None,
            ) => (
                self.rewinds.pop_front(),
                Some((keep_through.is_none(), *context_size)),
            ),
            (AgentEvent::RewindMissed, None) => (self.rewinds.pop_front(), None),
            (AgentEvent::ToolDone(done), _) if done.backgrounded => {
                (self.moves.sender(&done.id), None)
            }
            _ => (None, None),
        };
        let child = subagent.as_ref().map(|info| Child {
            info,
            started_at: epoch_ms(info.control.opened()),
        });
        let projected = self.projection.project(Input::Agent {
            event,
            subagent: child,
            at: now_ms(),
        });
        self.publish_projected(projected, by.as_ref());
        if opens_root_run {
            self.name_root_run(run_id);
        }
        if let Some((emptied, context_size)) = cut {
            self.rewound(emptied, context_size);
        }
        if ends_rewind {
            self.dispatch();
        }
        if let Some(permission) = permission {
            self.ask_permission(permission, subagent.as_ref()).await;
        }
    }

    /// Every event of a subagent names its control, so the first one keeps
    /// it and a later stamp fills in the settings the first lacked. Runs per
    /// event, so a known inbox costs no allocation.
    fn note_inbox(&mut self, info: &SubagentInfo) {
        if let Some(inbox) = self.inboxes.get_mut(&info.parent_tool_use_id)
            && Weak::as_ptr(&inbox.control) == Arc::as_ptr(&info.control)
        {
            inbox.opts = info.opts.or(inbox.opts);
            return;
        }
        self.inboxes
            .retain(|_, inbox| inbox.control.strong_count() > 0);
        self.inboxes.insert(
            info.parent_tool_use_id.clone(),
            Inbox {
                control: Arc::downgrade(&info.control),
                opts: info.opts,
            },
        );
    }

    /// Hands `input` to the inbox of the running subagent `child`, read at
    /// its next turn boundary under the subagent's own settings, the way a
    /// message typed in its tab always went. A subagent that ended, or was
    /// never announced, is not running. Its asks follow `by` too from then on.
    fn send_to_subagent(
        &mut self,
        child: &SessionId,
        input: PromptInput,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let not_running = || rejected(RejectCode::NotRunning, SUBAGENT_NOT_RUNNING);
        let inbox = self
            .log
            .view
            .subagents
            .get(child)
            .filter(|subagent| subagent.ended.is_none())
            .and_then(|subagent| self.inboxes.get(&subagent.origin.parent_tool_call.0))
            .ok_or_else(not_running)?;
        let control = inbox.control.upgrade().ok_or_else(not_running)?;
        let PromptInput { text, images } = input;
        let images = images
            .into_iter()
            .filter_map(|image| ImageSource::try_from(image).ok())
            .collect();
        let defaults = SessionDefaults {
            workflow: false,
            ..self.defaults
        };
        let mut message = AgentInput::from_defaults(
            text,
            AgentMode::Build,
            images,
            defaults,
            self.source(Some(by)),
        );
        if let Some(opts) = inbox.opts {
            message.thinking = opts.thinking;
            message.fast = opts.fast;
        }
        control
            .send(message, Delivery::NextTurn)
            .map_err(|reason| rejected(RejectCode::NotRunning, &reason.to_string()))?;
        self.messaged_by
            .entry(child.clone())
            .or_default()
            .insert(by.clone());
        Ok(CommandAck::Accepted)
    }

    /// Ends the subagent `call` opened, as stopped by the user. The runtime's
    /// own stops only cancel, which reads as a turn cut from above, and the
    /// parent would be told how to resume what the user just stopped. `false`
    /// when it had ended.
    fn end_subagent(&self, call: &str) -> bool {
        self.inboxes
            .get(call)
            .and_then(|inbox| inbox.control.upgrade())
            .is_some_and(|control| control.end(ControlEnd::Stopped(Cutter::User)))
    }

    /// Opens the run of dispatched work, as its sender's.
    fn start(&mut self, dispatch: Dispatch) {
        self.unshown = dispatch.unshown;
        let projected = self.projection.project(Input::Started {
            cause: dispatch.cause,
        });
        self.publish_projected(projected, dispatch.by.as_ref());
    }

    fn name_root_run(&mut self, run_id: u64) {
        if let Some(record) = self.open_root_run() {
            let run = record.run.clone();
            self.root_runs.insert(run_id, run);
        }
    }

    /// The run landed the oldest item it took, so the item joins it.
    fn steered(&mut self, text: &str) {
        let Some((item, posted_by)) = self.steering.landed() else {
            return;
        };
        let queued = self.log.view.queue.iter().find(|queued| queued.id == item);
        let by = queued.and_then(|queued| queued.by.clone()).or(posted_by);
        match queued {
            Some(queued) => self.recorder.hand_over([queued]),
            None => self.recorder.hand_over_unheard(item.clone(), text),
        }
        if let Some(run) = self.open_root_run().map(|record| record.run.clone()) {
            self.steered_by.entry(run).or_default().insert(by.clone());
        }
        let steered = SessionEvent::Steered {
            kind: SteerKind::Interrupted,
            text: text.to_owned(),
            item: Some(item),
        };
        self.log.publish(None, by, steered);
    }

    /// Offers the run in flight the prompts at the front of the queue it
    /// takes, to take at its next turn boundary, in place of the last offer. The
    /// first of them brings what the model has yet to hear of the user's
    /// commands. The run takes nothing while that is worked out, or it could read
    /// a result twice.
    fn offer_steering(&mut self) {
        let has_results = self.shells.has_untold();
        if has_results {
            self.steering.withdraw();
        }
        let (mut offer, joins) = self.steering_offer(&self.log.view.queue);
        if let Some(first) = offer.first_mut() {
            self.give_results(first);
        }
        self.steering.offer(offer, joins.filter(|_| !has_results));
    }

    fn give_results(&mut self, prompt: &mut (QueueItemId, AgentInput)) {
        let given_to = self.shells.given_to();
        let held = given_to.filter(|item| self.holds(item)).cloned().collect();
        self.shells.go_with(prompt, &held);
    }

    /// What the run takes of `queue` it has not taken already, and the key
    /// a prompt posted after joins under: the run's, once it takes all.
    fn steering_offer(
        &self,
        queue: &[QueueItem],
    ) -> (Vec<(QueueItemId, AgentInput)>, Option<JoinKey>) {
        let Joining::Open(run_key) = &self.joining else {
            return (Vec::new(), None);
        };
        let free: Vec<&QueueItem> = queue
            .iter()
            .filter(|queued| !self.steering.holds(&queued.id))
            .collect();
        let offer = self.prompts_while(free.iter().copied(), |queued, key| {
            self.joining.takes(queued, key)
        });
        let joins = run_key.clone().filter(|_| offer.len() == free.len());
        (offer, joins)
    }

    /// The prompts at the front of `queued` that may share a run and that
    /// `joins` takes, each as the agent runs it, up to the first that cannot.
    fn prompts_while<'a>(
        &self,
        queued: impl IntoIterator<Item = &'a QueueItem>,
        joins: impl Fn(&QueueItem, &JoinKey) -> bool,
    ) -> Vec<(QueueItemId, AgentInput)> {
        queued
            .into_iter()
            .map_while(|queued| {
                let Ok(SessionInput::Prompt(input)) =
                    self.session_input(&queued.id, queued.work.clone(), queued.by.as_ref())
                else {
                    return None;
                };
                let key = (queued.by.clone(), batch_key(&input)?);
                joins(queued, &key).then(|| (queued.id.clone(), input))
            })
            .collect()
    }

    /// What the ended run took and never landed never ran, so it stays
    /// queued, unless a cancel or remove named it.
    fn settle_unlanded(&mut self) {
        for (item, reason) in self.steering.release() {
            self.drop_item(item, reason, None);
        }
        let queue = &self.log.view.queue;
        self.local
            .retain(|item, _| queue.iter().any(|queued| queued.id == *item));
    }

    /// Cancels the run in flight, or the work handed over for one. A cut
    /// run takes nothing more off the queue.
    fn cut_run(&mut self) {
        self.joining = Joining::Closed;
        self.steering.withdraw();
        self.canceller.cancel();
    }

    /// Cuts the run if it took `item` and has not landed it, since the run
    /// is about to read it. The item drops for `reason` as the run ends,
    /// unless it landed first and the run's end is its end.
    fn cut_if_taken(&mut self, item: &QueueItemId, reason: DropReason) -> bool {
        self.steering.withdraw();
        let taken = self.steering.cancel(item, reason);
        if taken {
            self.cut_run();
        }
        taken
    }

    /// Work the agent stopped before starting still gets its one run,
    /// unless its frontend closed the session to keep what never ran
    /// queued, see [`Steering::close`].
    fn fail_unstarted(&mut self) {
        let Some(dispatch) = self.dispatched.take() else {
            return;
        };
        if self.steering.closed() {
            for item in dispatch.cause.items() {
                self.drop_item(item.clone(), DropReason::SessionEnded, None);
            }
            return;
        }
        self.start(dispatch);
        let projected = self.projection.project(Input::Agent {
            event: AgentEvent::Error {
                message: NEVER_STARTED.into(),
                auth: false,
                totals: RunTotals::default(),
            },
            subagent: None,
            at: now_ms(),
        });
        self.publish_projected(projected, None);
    }

    fn publish_projected(&mut self, projected: Vec<Projected>, by: Option<&SubscriptionId>) {
        for Projected { origin, event } in projected {
            match event {
                SessionEvent::RunEnded { .. } => {
                    let withdrawn = self.router.withdraw_thread(origin.as_ref());
                    let root = origin.is_none();
                    // Work already handed over keeps what may join its run.
                    if root && self.dispatched.is_none() {
                        self.joining = Joining::Closed;
                    }
                    self.log.publish(origin, by.cloned(), event);
                    self.publish_withdrawn(withdrawn);
                    if root {
                        self.settle_unlanded();
                        self.dispatch();
                        self.offer_steering();
                        self.read_plan();
                        self.end_if_drained();
                    }
                }
                SessionEvent::ToolCall { ref call } => {
                    let root_call = origin.is_none().then(|| call.id.clone());
                    self.log.publish(origin, by.cloned(), event);
                    if let Some(call) = root_call {
                        self.list_background(&call);
                    }
                    let withdrawn = self.router.withdraw_settled(&self.log.view);
                    self.publish_withdrawn(withdrawn);
                }
                SessionEvent::Subagent { origin: ref of, .. } => {
                    let child = of.child.clone();
                    self.log.publish(origin, by.cloned(), event);
                    let view = &self.log.view;
                    if let Some(subagent) = view.subagents.get(&child) {
                        self.recorder.keep_subagent(subagent, view);
                    }
                }
                _ => self.log.publish(origin, by.cloned(), event),
            }
        }
    }

    /// Keeps the background list in step with the root call `id`, read off the
    /// fold like the rest of the host's state (decision 11). It follows the
    /// call's own event, so a list never names a call nobody announced.
    fn list_background(&mut self, id: &ToolCallId) {
        let view = &self.log.view;
        let running = view
            .root
            .calls
            .get(id)
            .and_then(|state| background_task(&state.call));
        let listed = view.background.iter().position(|task| task.call == *id);
        if listed.map(|at| &view.background[at]) == running.as_ref() {
            return;
        }
        let mut tasks = view.background.clone();
        match (listed, running) {
            (Some(at), Some(task)) => tasks[at] = task,
            (Some(at), None) => {
                tasks.remove(at);
            }
            (None, Some(task)) => {
                // They answer to their plugin from now on, and are stored so.
                let moved_along = view.subagents.values().filter(|subagent| {
                    subagent.origin.parent_tool_call == *id
                        || subagent.parent_call.as_ref() == Some(id)
                });
                for subagent in moved_along {
                    self.recorder.keep_subagent(subagent, view);
                }
                tasks.push(task);
            }
            (None, None) => {}
        }
        self.log
            .publish(None, None, SessionEvent::Background { tasks });
    }

    fn publish_withdrawn(&mut self, asks: Vec<(AskId, Option<Origin>)>) {
        for (id, origin) in asks {
            let resolved = SessionEvent::AskResolved {
                id,
                resolver: AskResolver::Withdrawn,
            };
            self.log.publish(origin, None, resolved);
        }
    }

    /// Each change replaces the whole list, so an unchanged one says nothing.
    fn publish_commands(&mut self) {
        let plugin_commands = lists_of(self.plugin_ui.as_ref()).commands;
        self.publish_catalog(&plugin_commands);
    }

    fn publish_catalog(&mut self, plugin_commands: &[CommandInfo]) {
        let commands = catalog(self.commands.list().0, plugin_commands);
        if commands != self.log.view.commands {
            self.log
                .publish(None, None, SessionEvent::Commands { commands });
        }
    }

    /// The plugins' lists as this session shows them, each published only
    /// when it changed. Hints another session owns stay out.
    fn publish_plugin_lists(&mut self) {
        let PluginLists {
            keymaps,
            hints,
            segments,
            commands,
        } = lists_of(self.plugin_ui.as_ref());
        if keymaps != self.log.view.keymaps {
            self.log
                .publish(None, None, SessionEvent::Keymaps { keymaps });
        }
        let session = &self.session;
        let shown = |owner: &Option<SessionId>| owner.as_ref().is_none_or(|owner| owner == session);
        let hints: Vec<_> = hints
            .into_iter()
            .filter(|hint| shown(&hint.session))
            .collect();
        let segments: Vec<_> = segments
            .into_iter()
            .filter(|segment| shown(&segment.session))
            .collect();
        if hints != self.log.view.hints || segments != self.log.view.segments {
            self.log
                .publish(None, None, SessionEvent::Hints { hints, segments });
        }
        self.publish_catalog(&commands);
    }

    /// The carried spend's cost came in, so the root's totals grow by it, on
    /// a `Usage` that spent nothing under the message the last one named.
    /// The file gets the same. A cost nobody can price stays unknown.
    fn on_priced(&mut self, priced: &[(String, f64)]) {
        let cost = priced.iter().map(|(_, cost)| *cost).reduce(|a, b| a + b);
        let (Some(Pricing { model, .. }), Some(cost)) = (self.pricing.take(), cost) else {
            return;
        };
        self.recorder.price(priced);
        let priced = SessionTotals {
            cost: Some(cost),
            list_cost: Some(cost),
            ..SessionTotals::default()
        };
        projection::add(&mut self.settled, &priced);
        let totals = self.projection.settle(&priced).clone();
        let view = &self.log.view;
        let usage = SessionEvent::Usage {
            message: view
                .root
                .last_usage
                .clone()
                .unwrap_or_else(|| MessageId(mint())),
            model,
            turn: SessionTotals::default(),
            totals,
            context_size: view.context.as_ref().and_then(|context| context.size),
            context_window: view.context.as_ref().map_or(0, |context| context.window),
            stop_reason: None,
        };
        self.log.publish(None, None, usage);
    }

    /// Every client heard of the cut by now. The context it left rides a
    /// `Usage` that spent nothing, as at open, and a session it emptied
    /// leaves disk only now, so no client finds it gone first.
    fn rewound(&mut self, emptied: bool, context_size: u32) {
        let view = &self.log.view;
        self.shells.rewound(view);
        let usage = SessionEvent::Usage {
            // A cut to nothing leaves no message to name, and a minted id
            // would name one nobody holds.
            message: view
                .root
                .transcript
                .last()
                .map_or_else(|| MessageId(String::new()), |kept| kept.id.clone()),
            model: view
                .config
                .as_ref()
                .map(|config| config.model.clone())
                .unwrap_or_default(),
            turn: SessionTotals::default(),
            totals: self.projection.totals().clone(),
            context_size: Some(context_size),
            context_window: view.context.as_ref().map_or(0, |context| context.window),
            stop_reason: None,
        };
        self.log.publish(None, None, usage);
        if emptied {
            self.recorder.delete_emptied();
        }
    }

    /// Cuts the transcript at `to`, as the clients were told it. A run still
    /// open is cut too, and the agent takes the rewind once it ended, ahead
    /// of any work sent after it. The `HistoryReset` comes as the agent cut,
    /// so the ack says only that the cut is on its way. A rewind the agent
    /// misses gets no reset, only a notice to `by`.
    fn rewind(&mut self, to: &Cursor, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let transcript = &self.log.view.root.transcript;
        let keep = cut_at(transcript, Some(to), |committed| &committed.message)?;
        let through = keep
            .checked_sub(1)
            .map(|last| transcript[last].id.0.clone());
        let newest_named = runtime.newest_named();
        runtime.rewind(through).map_err(|_| ended(&self.session))?;
        self.rewinds.push_back(by.clone());
        if self.root_running() || self.dispatched.is_some() {
            self.cut_run();
            // A frontend takes the cut to cover every run it named so far, so
            // what is still queued runs under a newer one.
            self.canceller.cancel_through(newest_named);
        }
        Ok(CommandAck::Accepted)
    }

    /// The item's one terminal fact when it never runs.
    fn drop_item(&mut self, item: QueueItemId, reason: DropReason, by: Option<&SubscriptionId>) {
        self.local.remove(&item);
        if reason != DropReason::SessionEnded {
            self.recorder.drop_waiting(&item);
        }
        self.log.publish(
            None,
            by.cloned(),
            SessionEvent::ItemDropped { item, reason },
        );
    }

    /// An item the run holds unlanded is left to the run's end, which drops
    /// it unless the run landed it first.
    fn drop_queue(&mut self, reason: DropReason, by: Option<&SubscriptionId>) {
        self.steering.withdraw();
        let queued: Vec<QueueItemId> = self
            .log
            .view
            .queue
            .iter()
            .map(|item| item.id.clone())
            .collect();
        for item in queued {
            if !self.steering.cancel(&item, reason.clone()) {
                self.drop_item(item, reason.clone(), by);
            }
        }
    }

    fn root_running(&self) -> bool {
        self.open_root_run().is_some()
    }

    fn open_root_run(&self) -> Option<&RunRecord> {
        self.log
            .view
            .root
            .runs
            .last()
            .filter(|record| record.ended.is_none())
    }

    /// While the folder's trust ask waits, and for good once its answer
    /// moved the folder off the trust this process keeps (decision 10).
    fn held_for_trust(&self) -> bool {
        self.router.awaits_trust()
            || self
                .trust_settled
                .as_ref()
                .is_some_and(|settled| *settled.borrow() == FolderAnswer::Moved)
    }

    /// Whether the agent may be handed work: it answered all it was handed, and
    /// every rewind, since only the cut tells which results of the user's commands
    /// a prompt behind it has to bring.
    fn is_idle(&self) -> bool {
        self.runtime().is_some_and(SessionRuntime::idle)
            && self.rewinds.is_empty()
            && !self.held_for_trust()
            && self.dispatched.is_none()
            && !self.root_running()
    }

    /// Hands the oldest queued item to the agent once it answered every
    /// input before, so a run's cause names exactly the items it runs. The
    /// prompts behind it that would share its run go with it, so a burst
    /// that queued up behind a run costs one run and one request. An item
    /// that cannot run any more leaves the queue, and the next one goes.
    fn dispatch(&mut self) {
        while self.is_idle() && !self.log.view.queue.is_empty() {
            let mut items = self.log.view.queue.clone();
            let QueueItem { id, by, work, .. } = items.remove(0);
            let input = match self.session_input(&id, work, by.as_ref()) {
                Ok(input) => input,
                Err(message) => {
                    self.drop_item(id, DropReason::Failed { message }, None);
                    continue;
                }
            };
            // `session_input` reads an item as a prompt or a compaction.
            let mut unshown = 0;
            let (input, cause, joining) = match input {
                SessionInput::Prompt(first) => {
                    let key = batch_key(&first).map(|key| (by.clone(), key));
                    let joined = match &key {
                        Some(first_key) => self.prompts_while(&items, |_, key| key == first_key),
                        None => Vec::new(),
                    };
                    items.drain(..joined.len());
                    let mut first = (id, first);
                    self.give_results(&mut first);
                    let prompts: Vec<_> = iter::once(first).chain(joined).collect();
                    let cause = RunCause::Prompt {
                        items: prompts.iter().map(|(item, _)| item.clone()).collect(),
                    };
                    // Never empty: it holds the front item.
                    let queued = prompts.into_iter().map(|prompt| self.batched(prompt));
                    let queued: Vec<_> = queued.collect();
                    unshown = queued.iter().filter(|prompt| !prompt.shown).count();
                    let Some(batch) = Batch::of(queued) else {
                        return;
                    };
                    (SessionInput::Batch(batch), cause, Joining::Open(key))
                }
                compaction => (compaction, RunCause::Compact { item: id }, Joining::Closed),
            };
            let run = self.local_run(&cause);
            self.joining = joining;
            let (offer, joins) = self.steering_offer(&items);
            let sent = self.runtime().and_then(|runtime| {
                self.steering.hand_over(offer, joins, || match run {
                    Some(run) => runtime.send_as(run, input),
                    None => runtime.send(input),
                })
            });
            let Some(Ok(sent)) = sent else {
                self.joining = Joining::Closed;
                return;
            };
            let queue = &self.log.view.queue;
            let handed = queue.len() - items.len();
            self.recorder.hand_over(&queue[..handed]);
            self.log.publish(None, None, SessionEvent::Queue { items });
            self.dispatched = Some(Dispatch {
                input: sent,
                cause,
                by,
                unshown,
            });
        }
    }

    /// What the agent runs for a queued item. A prompt's leading slash
    /// command expands now, against the commands the session offers now,
    /// and the run is its sender's: plugins read where it came from.
    fn session_input(
        &self,
        item: &QueueItemId,
        work: QueuedWork,
        by: Option<&SubscriptionId>,
    ) -> Result<SessionInput, String> {
        if let Some(local) = self.local.get(item) {
            return Ok(local.input.session_input());
        }
        let (PromptInput { text, images }, mode, workflow, command) = match work {
            QueuedWork::Prompt {
                input,
                mode,
                workflow,
                command,
            } => (input, mode, workflow, command),
            QueuedWork::Compact { instructions } => return Ok(SessionInput::Compact(instructions)),
            QueuedWork::Unknown(raw) => return Err(format!("{UNRUNNABLE_WORK}: {raw}")),
        };
        let images: Vec<ImageSource> = images
            .into_iter()
            .filter_map(|image| ImageSource::try_from(image).ok())
            .collect();
        // A command's expansion already used the whole line, so only the
        // images follow it.
        let content = |attached| match attached {
            Attached::All => (text.clone(), images),
            Attached::AfterCommand => (String::new(), images),
        };
        let defaults = SessionDefaults {
            workflow,
            ..self.defaults
        };
        let mode = agent_mode(&mode).map_err(|e| e.to_string())?;
        self.commands.input(
            &text,
            command.as_deref(),
            content,
            &mode,
            defaults,
            self.source(by),
        )
    }

    /// A prompt as its run takes it: its message joins the history under its
    /// item, so clients find it by the key they sent, after a reopen too.
    /// The host draws no prompt, so the run announces it unless the
    /// frontend that queued it drew it already.
    fn batched(&self, (item, input): (QueueItemId, AgentInput)) -> headless::Queued {
        let shown = match self.local.get(&item).map(|local| &local.input) {
            Some(LocalInput::Prompt { shown, .. }) => *shown,
            _ => true,
        };
        headless::Queued {
            text: input.message.clone(),
            input,
            shown,
            key: Some(item.0),
        }
    }

    /// The frontend's run id for work of `cause`: its newest item's, the
    /// only run the frontend still follows. `None` for work no in-process
    /// frontend queued.
    fn local_run(&self, cause: &RunCause) -> Option<InputId> {
        cause
            .items()
            .iter()
            .filter_map(|item| self.local.get(item))
            .map(|local| local.run)
            .max()
    }

    /// Where plugins read a prompt came from: the frontend that sent it. An
    /// item whose sender left reads as headless, since nobody is there.
    fn source(&self, by: Option<&SubscriptionId>) -> InputSource {
        let client = by.and_then(|by| self.log.client(by));
        match client.map(|client| &client.subscriber.client.kind) {
            Some(ClientKind::Tui) => InputSource::Tui,
            Some(ClientKind::Acp) => InputSource::Acp,
            Some(ClientKind::Print | ClientKind::Sdk | ClientKind::Unknown(_)) | None => {
                InputSource::Headless
            }
        }
    }

    fn end_if_drained(&mut self) {
        if self.input_ended
            && self.dispatched.is_none()
            && self.log.view.queue.is_empty()
            && !self.root_running()
            && self.shells.is_idle()
        {
            self.end_reason.get_or_insert(EndReason::Completed);
            self.begin_finishing();
        }
    }

    /// Hands the runtime to `finish`, which ends its input and waits for its
    /// background work per its `BackgroundMode`, unless a stop comes first. The
    /// user's commands end with it.
    fn begin_finishing(&mut self) {
        self.shells.cancel_all();
        self.lifecycle = match mem::replace(&mut self.lifecycle, Lifecycle::Finished) {
            Lifecycle::Running(runtime) => {
                let (stop, stopped) = oneshot::channel();
                let finish = runtime.finish(async move {
                    match stopped.await {
                        Ok(reason) => reason,
                        Err(_) => pending().await,
                    }
                });
                Lifecycle::Finishing {
                    finish: Box::pin(AssertUnwindSafe(finish).catch_unwind()),
                    stop: Some(stop),
                }
            }
            other => other,
        };
    }

    /// An explicit end names the reason, even over an input that ended.
    fn stop(&mut self, plugins: SessionEndReason, reason: EndReason) {
        self.end_reason = Some(reason);
        self.begin_finishing();
        if let Lifecycle::Finishing { stop, .. } = &mut self.lifecycle
            && let Some(stop) = stop.take()
        {
            let _ = stop.send(plugins);
        }
    }

    fn on_request(&mut self, request: Request) {
        match request {
            Request::Subscribe {
                subscriber,
                resume,
                rebind,
                reply,
            } => {
                let rebinding = rebind.clone();
                let subscription = self.subscribe(subscriber, resume, rebind);
                let is_frontend = |id| self.frontend.contains(id);
                if rebinding.as_ref().is_some_and(is_frontend) && !is_frontend(&subscription.id) {
                    self.frontend.push(subscription.id.clone());
                }
                if let Err(unclaimed) = reply.send(subscription)
                    && rebinding.as_ref() != Some(&unclaimed.id)
                {
                    // Nobody got this new subscription, so it must not
                    // attend asks for a whole grace. A rebind whose reply
                    // was lost keeps its grace, like any lost stream.
                    let _ = self.detach(&unclaimed.id);
                }
            }
            Request::Command {
                by,
                key,
                command,
                model,
                path,
                local,
                posted,
                reply,
            } => {
                let held = match posted {
                    Posted::Aside => false,
                    Posted::Offered => self.steering.heard(&QueueItemId(key.0.clone())),
                    Posted::Blocking => {
                        self.steering.unblock();
                        false
                    }
                };
                // The run may have taken an offered post already, so it is
                // never refused for a subscription the host let go.
                let sent_as = key.clone();
                let acked = if posted != Posted::Offered && self.log.client(&by).is_none() {
                    Err(not_subscribed(&by))
                } else {
                    let found = Resolved { model, path };
                    self.command(by, key, command, found, Queuing { local, held })
                };
                match acked.transpose() {
                    Some(acked) => {
                        let _ = reply.send(acked);
                    }
                    None => {
                        if let Some(reply) = self.rules.wait(&sent_as, reply) {
                            self.moves.wait(&sent_as, reply);
                        }
                    }
                }
                if posted != Posted::Aside {
                    self.offer_steering();
                }
            }
            Request::Together(requests) => {
                for request in requests {
                    self.on_request(request);
                }
            }
            Request::Asked(asked) => self.recorder.ask_for(asked),
            Request::Detach {
                subscription,
                reply,
            } => {
                let _ = reply.send(self.detach(&subscription));
            }
            Request::Close {
                plugins,
                reason,
                reply,
            } => {
                self.closers.push(reply);
                self.stop(plugins, reason);
            }
            Request::Summary { reply } => {
                let _ = reply.send(LiveSummary {
                    cwd: self.cwd.clone(),
                    title: self.log.view.title.clone(),
                    state: self.live_state(),
                    needs_input: self.router.needs_input(),
                    updated_at: self.log.updated_at(),
                });
            }
            Request::Transcript { reply } => {
                let _ = reply.send(self.transcript());
            }
            Request::Ui { to, request, call } => {
                if self.log.deliver(to.as_ref(), *request)
                    && let Some(call) = call
                {
                    call.delivered();
                }
            }
            Request::PluginLists => self.publish_plugin_lists(),
        }
    }

    /// The first subscriber of a session whose frontend is in this process.
    pub(super) fn subscribe_frontend(&mut self, subscriber: Subscriber) -> Subscription {
        let subscription = self.subscribe(subscriber, None, None);
        self.frontend.push(subscription.id.clone());
        subscription
    }

    /// Streams dropped since the select last looked start their grace
    /// first, so a rebind finds them dropped.
    pub(super) fn subscribe(
        &mut self,
        subscriber: Subscriber,
        resume: Option<ResumePoint>,
        rebind: Option<SubscriptionId>,
    ) -> Subscription {
        #[expect(
            clippy::disallowed_methods,
            reason = "runs on a tokio worker, which has a parker of its own"
        )]
        while let Ok(gone) = self.gone.try_recv() {
            self.log.gone(&gone);
        }
        // One that answers none, like the daemon as it looks at a session, has no user.
        let has_user = subscriber.asks != AskKinds::default();
        let subscription = self.log.attach(subscriber, resume, rebind);
        self.registration
            .subscribed(&self.session, &subscription.id);
        self.follow_attendance(&subscription.id);
        if let Some(text) = self.notice.take_if(|_| has_user) {
            self.log.publish(None, None, SessionEvent::Notice { text });
        }
        subscription
    }

    /// Final: its asks reroute at once per `unattended_asks`, and its items
    /// follow the session default.
    fn detach(&mut self, subscription: &SubscriptionId) -> Result<(), ApiError> {
        if !self.log.detach(subscription) {
            return Err(not_subscribed(subscription));
        }
        self.registration.unsubscribed(subscription);
        self.reattend();
        Ok(())
    }

    fn next_deadline(&self) -> Option<time::Instant> {
        self.log
            .next_expiry()
            .into_iter()
            .chain(self.router.next_deadline())
            .chain(self.recorder.deadline())
            .min()
    }

    /// Subscriptions whose grace ran out leave first, so the asks they
    /// attended start their own wait.
    fn on_deadline(&mut self) {
        let expired = self.log.expire();
        for subscription in &expired {
            self.registration.unsubscribed(subscription);
        }
        if !expired.is_empty() {
            self.reattend();
        }
        for (id, origin) in self.router.expire() {
            let resolved = SessionEvent::AskResolved {
                id,
                resolver: AskResolver::Timeout,
            };
            self.log.publish(origin, None, resolved);
        }
        self.dispatch();
    }

    /// The sender's own subscription attends as `attendance` and `asks` say
    /// from now on (decision 5), on the path a rebind takes too.
    fn attend(
        &mut self,
        by: &SubscriptionId,
        attendance: Attendance,
        asks: AskKinds,
    ) -> Result<CommandAck, ApiError> {
        if let Attendance::Unknown(raw) = &attendance {
            return Err(unknown(Some(feature::ATTEND), raw));
        }
        let Some(client) = self.log.client(by) else {
            return Err(not_subscribed(by));
        };
        let subscriber = Subscriber {
            attendance,
            asks,
            ..client.subscriber.clone()
        };
        self.log.resubscribe(by, subscriber);
        self.follow_attendance(by);
        Ok(CommandAck::Accepted)
    }

    /// Follows what `by` attends now, after a subscribe, a rebind or an
    /// `Attend`, so each way in ends the same. One that is now `AutoAllow`
    /// allows once the pending permissions of the work it gave, in its name,
    /// as if it had attended so from the start. A reconnect can then never
    /// leave its own run waiting on it.
    fn follow_attendance(&mut self, by: &SubscriptionId) {
        let log = &self.log;
        let settled = self.router.allow_once(|audience| allowed(log, audience));
        for (id, origin) in settled {
            let resolved = SessionEvent::AskResolved {
                id,
                resolver: AskResolver::Answered,
            };
            self.log.publish(origin, Some(by.clone()), resolved);
        }
        self.reattend();
    }

    /// Follows a change of `Clients`. An ask nobody attends any more starts
    /// its wait, and plugins hear of it.
    fn reattend(&mut self) {
        let log = &self.log;
        let deserted = self.router.reattend(|audience| attended(log, audience));
        for id in deserted {
            self.announce_pending(&id);
        }
    }

    /// Fires `AskPending` for an ask nobody attends.
    fn announce_pending(&self, id: &AskId) {
        let Some(lua) = &self.lua else {
            return;
        };
        if let Some(pending) = self.log.view.asks.iter().find(|pending| pending.id == *id) {
            lua.ask_pending(
                &self.session,
                id,
                &pending.ask,
                self.log.view.title.as_deref(),
            );
        }
    }

    /// A resend gets its first ack, whatever the disk says of its path by now.
    /// `None` leaves the ack to [`Moves`] or [`Rules`], see [`Moves::wait`].
    fn command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        found: Resolved,
        queued: Queuing,
    ) -> Result<Option<CommandAck>, ApiError> {
        // Plugin UI input is no retried intent, so keystrokes never take the
        // slots a prompt's ack needs. A hold ends with its subscription, so one
        // sent again under a new one has to hold again.
        if matches!(command, Command::Ui { .. } | Command::HoldWakes { .. }) {
            return self.act(&by, &key, command, found, queued).map(Some);
        }
        let sent = digest(&command);
        let is_draft = matches!(command, Command::SetDraft { .. });
        for acks in [&self.acks, &self.draft_acks] {
            if let Some(resent) = acks.resend(&key, sent) {
                return resent.map(Some);
            }
        }
        let waiting = self.moves.resend(&key, sent);
        if let Some(waits) = waiting.or_else(|| self.rules.resend(&key, sent)) {
            return waits.map(|()| None);
        }
        if let Some(work) = Work::of(&command)? {
            self.rules.start(work, (key, sent), by);
            return Ok(None);
        }
        if let Command::Background { call } = &command
            && let Some(lua) = &self.lua
        {
            let chat = session_ref(&self.session)?.id();
            let ask = |call: &ToolCallId| lua.move_call(chat, call);
            let view = &self.log.view;
            self.moves.start(view, (key, sent), by, call.clone(), ask)?;
            return Ok(None);
        }
        let ack = self.act(&by, &key, command, found, queued)?;
        let acks = match is_draft {
            true => &mut self.draft_acks,
            false => &mut self.acks,
        };
        acks.keep(key, sent, ack.clone());
        Ok(Some(ack))
    }

    fn act(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        command: Command,
        Resolved { model, path }: Resolved,
        queued: Queuing,
    ) -> Result<CommandAck, ApiError> {
        match command {
            Command::Prompt { input } => {
                let work = self.queued_work(input, queued.local.as_deref())?;
                self.enqueue(by, key, work, false, queued)
            }
            Command::Steer { input } => {
                let work = self.queued_work(input, queued.local.as_deref())?;
                self.enqueue(by, key, work, true, queued)
            }
            Command::Compact { instructions } => {
                self.enqueue(by, key, QueuedWork::Compact { instructions }, false, queued)
            }
            Command::QueueRemove { item } => {
                self.unqueue(item, DropReason::Removed, by)?;
                Ok(CommandAck::Accepted)
            }
            Command::QueueMove { item, before } => self.requeue(&item, before.as_ref(), by),
            Command::EndInput => {
                self.input_ended = true;
                self.end_if_drained();
                Ok(CommandAck::Accepted)
            }
            Command::Cancel { target } => self.cancel(target, by),
            Command::Answer { ask, answer } => {
                let origin = self.router.answer(&ask, answer)?;
                let resolved = SessionEvent::AskResolved {
                    id: ask,
                    resolver: AskResolver::Answered,
                };
                self.log.publish(origin, Some(by.clone()), resolved);
                self.dispatch();
                Ok(CommandAck::Accepted)
            }
            Command::Config { change } => self.configure(change, model, path, by),
            Command::SetDraft { text, writers } => {
                self.set(SessionEvent::Draft { text, writers }, by)
            }
            Command::SetTitle { title } => self.set_title(&title, by),
            Command::SetCwd { .. } => self.set_cwd(path, by),
            Command::SetPlanFile { path: named, shown } => {
                let path = named.map(|_| looked_up(path)).transpose()?;
                self.set_plan_file(path, shown, by)
            }
            Command::Rewind { to } => self.rewind(&to, by),
            Command::Background { .. } => Err(unsupported(feature::BACKGROUND)),
            Command::TaskStop { call } => self.stop_task(&call),
            Command::TaskForget { call, part } => self.forget_task(call, part, by),
            Command::HoldWakes { on } => {
                self.log.hold_wakes(by, on);
                Ok(CommandAck::Accepted)
            }
            Command::SubagentSend { child, input } => self.send_to_subagent(&child, input, by),
            Command::Btw { id, question } => self.ask_btw(id, question, by),
            Command::Shell {
                command,
                hide_from_model,
            } => self.run_shell(key, command, hide_from_model, by),
            Command::Reload { .. } => Err(unsupported(feature::RELOAD)),
            Command::ReadQuota => self.read_quota(by),
            Command::ReadPermissionRules => Err(unsupported(feature::READ_PERMISSION_RULES)),
            Command::RemovePermissionRule { rule } => {
                self.rules.remove_own(&rule, by, &mut self.log)
            }
            Command::McpToggle { server, enabled } => {
                let mcp = self
                    .mcp
                    .as_ref()
                    .ok_or_else(|| unsupported(feature::MCP_TOGGLE))?;
                mcp.send(McpCommand::Toggle { server, enabled });
                Ok(CommandAck::Accepted)
            }
            Command::Ui { event } => {
                let ui = self
                    .plugin_ui
                    .as_ref()
                    .ok_or_else(|| unsupported(feature::UI))?;
                ui.events.event(Some(by), event);
                Ok(CommandAck::Accepted)
            }
            Command::Attend { attendance, asks } => self.attend(by, attendance, asks),
            Command::Unknown(raw) => Err(unknown(None, &raw)),
        }
    }

    /// What a prompt queues as. One an in-process frontend built runs as
    /// built, under the mode and workflow it was built in.
    fn queued_work(
        &self,
        input: PromptInput,
        local: Option<&LocalWork>,
    ) -> Result<QueuedWork, ApiError> {
        match local.map(|local| &local.input) {
            Some(LocalInput::Prompt { input: built, .. }) => Ok(QueuedWork::Prompt {
                input,
                mode: protocol_mode(&built.mode),
                workflow: built.workflow,
                command: None,
            }),
            Some(LocalInput::Compaction { trigger, .. }) => Ok(QueuedWork::Compact {
                instructions: instructions(trigger),
            }),
            None => self.prompt_work(input),
        }
    }

    /// What a prompt queues as: a leading `/compact` is a compaction, and
    /// any other prompt keeps the session's mode and workflow of now.
    fn prompt_work(&self, input: PromptInput) -> Result<QueuedWork, ApiError> {
        if let Some(raw) = input
            .images
            .iter()
            .find_map(|image| match &image.media_type {
                ImageMediaType::Unknown(raw) => Some(raw),
                _ => None,
            })
        {
            return Err(unknown(None, raw));
        }
        let queued = self
            .commands
            .queued(&input.text)
            .map_err(|usage| rejected(RejectCode::CommandUsage, &usage))?;
        let command = match queued {
            Queued::Compact(instructions) => return Ok(QueuedWork::Compact { instructions }),
            Queued::Command(name) => Some(name),
            Queued::Prompt => None,
        };
        Ok(QueuedWork::Prompt {
            input,
            mode: self.mode(),
            workflow: self.defaults.workflow,
            command,
        })
    }

    /// The session's, for work that starts now.
    fn mode(&self) -> Mode {
        let config = self.log.view.config.as_ref();
        config.map_or(Mode::Build, |config| config.mode.clone())
    }

    /// The item is the command's key (decision 15). A key the session
    /// already queued, runs or committed a prompt under is a resend, even
    /// one the ack cache lost, like after a reopen, so it acts once. A steer
    /// queues behind the steers before it and ahead of the rest, and the run
    /// in flight takes it whatever its mode. It never cuts a run.
    ///
    /// A prompt the run took before the host heard of it queues all the
    /// same, so it stays queued unless the run lands it.
    fn enqueue(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        work: QueuedWork,
        steer: bool,
        Queuing { local, held }: Queuing,
    ) -> Result<CommandAck, ApiError> {
        let id = QueueItemId(key.0.clone());
        if !held && self.knows_item(&id) {
            return Ok(CommandAck::Queued { item: id });
        }
        let item = QueueItem {
            id: id.clone(),
            by: Some(by.clone()),
            work,
            steer,
        };
        if !held && (self.input_ended || self.runtime().is_none()) {
            if local.is_some() {
                self.recorder.refuse(&item);
            }
            return Err(ended(&self.session));
        }
        if let Some(local) = local {
            if let Lifecycle::Running(runtime) = &mut self.lifecycle {
                runtime.number_past(local.run);
            }
            self.local.insert(id.clone(), *local);
        }
        let mut items = self.log.view.queue.clone();
        let at = if steer {
            items.iter().take_while(|queued| queued.steer).count()
        } else {
            items.len()
        };
        items.insert(at, item);
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Queue { items });
        self.dispatch();
        self.offer_steering();
        Ok(CommandAck::Queued { item: id })
    }

    /// Drops `item` if it is still queued. It never cuts a run: one the run
    /// in flight took is refused, since the run reads it unless it is cut
    /// first, and then it drops for `reason` instead of queueing again.
    fn unqueue(
        &mut self,
        item: QueueItemId,
        reason: DropReason,
        by: &SubscriptionId,
    ) -> Result<(), ApiError> {
        self.steering.withdraw();
        let unqueued = if self.steering.cancel(&item, reason.clone()) {
            Err(rejected(RejectCode::ItemNotQueued, ITEM_TAKEN))
        } else if self.log.view.queue.iter().any(|queued| queued.id == item) {
            self.drop_item(item, reason, Some(by));
            self.end_if_drained();
            Ok(())
        } else {
            Err(rejected(RejectCode::ItemNotQueued, ITEM_NOT_QUEUED))
        };
        self.offer_steering();
        unqueued
    }

    /// An item the run in flight took cannot move any more. It is refused,
    /// and the run keeps it. One the run took may still be `before`, since
    /// it stays in the queue until it lands.
    fn requeue(
        &mut self,
        item: &QueueItemId,
        before: Option<&QueueItemId>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.steering.withdraw();
        let mut items = self.log.view.queue.clone();
        let at = |id: &QueueItemId| items.iter().position(|queued| queued.id == *id);
        let from = at(item);
        let to = before.map_or(Some(items.len()), at);
        let moved = match (from, to) {
            _ if self.steering.holds(item) => Err(rejected(RejectCode::ItemNotQueued, ITEM_TAKEN)),
            (Some(from), Some(to)) => {
                let moved = items.remove(from);
                items.insert(if to > from { to - 1 } else { to }, moved);
                self.log
                    .publish(None, Some(by.clone()), SessionEvent::Queue { items });
                Ok(CommandAck::Accepted)
            }
            (None, _) => Err(rejected(RejectCode::ItemNotQueued, ITEM_NOT_QUEUED)),
            (Some(_), None) => Err(rejected(RejectCode::ItemNotQueued, BEFORE_NOT_QUEUED)),
        };
        self.offer_steering();
        moved
    }

    /// `All` stops the work in flight and drops every queued item. No run holds a
    /// side question or a command of the user, so those go on.
    fn cancel(
        &mut self,
        target: CancelTarget,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        match target {
            CancelTarget::Run { run } => {
                if self.open_root_run().is_some_and(|record| record.run == run) {
                    self.cut_run();
                }
            }
            CancelTarget::Item { item } => {
                if !self.cut_if_taken(&item, DropReason::Cancelled)
                    && self
                        .unqueue(item.clone(), DropReason::Cancelled, by)
                        .is_err()
                    && self.holds(&item)
                {
                    self.cut_run();
                }
            }
            CancelTarget::All => {
                if self.root_running() || self.dispatched.is_some() {
                    self.cut_run();
                }
                self.drop_queue(DropReason::Cancelled, Some(by));
                self.end_if_drained();
            }
            CancelTarget::Subagent { child } => {
                let not_running = || rejected(RejectCode::NotRunning, SUBAGENT_NOT_RUNNING);
                let call = self
                    .log
                    .view
                    .subagents
                    .get(&child)
                    .filter(|subagent| subagent.ended.is_none())
                    .map(|subagent| subagent.origin.parent_tool_call.0.clone())
                    .ok_or_else(not_running)?;
                let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
                let ended = self.end_subagent(&call);
                if !runtime.cancel_subagent(&call) && !ended {
                    return Err(not_running());
                }
            }
            CancelTarget::Tool { call } => {
                let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
                if !runtime.cancel_call(&call.0) {
                    return Err(rejected(RejectCode::NotRunning, CALL_NOT_RUNNING));
                }
            }
            CancelTarget::Btw { id } => {
                let btw = self
                    .btws
                    .running
                    .remove(&id)
                    .ok_or_else(|| rejected(RejectCode::NotRunning, BTW_NOT_RUNNING))?;
                btw.task.abort();
                let update = BtwUpdate::Failed {
                    message: BTW_CANCELLED.into(),
                };
                self.log
                    .publish(None, Some(by.clone()), SessionEvent::Btw { id, update });
            }
            CancelTarget::Shell { id } => return self.shells.cancel(&id, by),
            CancelTarget::Unknown(raw) => return Err(unknown(Some(feature::CANCEL), &raw)),
        }
        Ok(CommandAck::Accepted)
    }

    /// What `/tasks` does to the task of `call`. The plugins' registry has all
    /// that runs in the background, a moved call of a subagent too, also while
    /// the session only waits for that work. Any other task is a subagent of the
    /// open run.
    fn stop_task(&self, call: &ToolCallId) -> Result<CommandAck, ApiError> {
        let lua = self
            .lua
            .as_ref()
            .ok_or_else(|| unsupported(feature::TASK_STOP))?;
        let plugin = lua.stop_task(session_ref(&self.session)?.id(), call);
        if plugin.is_none() {
            if !self.end_subagent(&call.0) {
                return Err(rejected(RejectCode::NotRunning, TASK_NOT_RUNNING));
            }
            if let Some(runtime) = self.runtime() {
                runtime.cancel_subagent(&call.0);
            }
        }
        lua.task_stopped(&self.session, call, plugin.as_deref());
        Ok(CommandAck::Accepted)
    }

    /// Whether `item` is queued, held by the agent, named by a run this
    /// epoch, or a prompt the history committed under it.
    fn knows_item(&self, item: &QueueItemId) -> bool {
        self.log.view.queue.iter().any(|queued| queued.id == *item)
            || self.holds(item)
            || self
                .log
                .view
                .root
                .runs
                .iter()
                .any(|record| runs(&record.cause, item))
            || self.log.view.root.transcript.iter().any(|committed| {
                committed.message.role == Role::User
                    && committed.message.message_id.as_ref() == Some(&item.0)
            })
    }

    /// Whether the agent holds `item`: handed over, taken by the run in
    /// flight, or named by it, and that run not ended.
    fn holds(&self, item: &QueueItemId) -> bool {
        self.steering.holds(item)
            || self
                .dispatched
                .as_ref()
                .map(|dispatch| &dispatch.cause)
                .into_iter()
                .chain(self.open_root_run().map(|record| &record.cause))
                .any(|cause| runs(cause, item))
    }

    /// A session on its way to the disk for the last time takes nothing any more,
    /// so no client is told of what is not stored.
    fn takes_changes(&self) -> Result<(), ApiError> {
        match self.lifecycle {
            Lifecycle::Saving(_) | Lifecycle::Saved => Err(ended(&self.session)),
            _ => Ok(()),
        }
    }

    /// Tells every client what `by` set.
    fn set(&mut self, event: SessionEvent, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        self.log.publish(None, Some(by.clone()), event);
        Ok(CommandAck::Accepted)
    }

    fn set_title(&mut self, title: &str, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        let title = stored_title(title).map_err(|why| rejected(RejectCode::InvalidValue, why))?;
        self.recorder.set_title(title.clone());
        if let Ok(session) = session_ref(&self.session) {
            retitle_live(session.id(), title.clone());
        }
        self.set(SessionEvent::Title { title }, by)
    }

    /// The process stays where it is, and so does the root of the session's
    /// permissions, or a client could give the agent a folder by moving there.
    fn set_cwd(&mut self, cwd: Option<Found>, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let usage_cwd = self
            .usage_cwd
            .as_ref()
            .ok_or_else(|| unsupported(feature::SET_CWD))?;
        self.takes_changes()?;
        let cwd = looked_up(cwd)?;
        let stored = cwd.to_string_lossy().into_owned();
        usage_cwd.store(Arc::new(stored.clone()));
        self.recorder.set_cwd(stored);
        self.cwd.clone_from(&cwd);
        self.set(SessionEvent::Cwd { cwd }, by)
    }

    fn set_plan_file(
        &mut self,
        path: Option<PathBuf>,
        shown: bool,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let config = self.log.view.config.as_ref();
        if let Some(Mode::Plan { path: leads }) = config.map(|config| &config.mode)
            && *leads != path
        {
            return Err(rejected(RejectCode::InvalidValue, PLAN_MODE_LEADS));
        }
        let shown = shown && path.is_some();
        let content = path.as_deref().and_then(|path| self.told_plan(path));
        let told = SessionEvent::PlanFile {
            path,
            shown,
            content,
        };
        self.set(told, by)
    }

    /// A task of an earlier process is only in the recorder. One nobody knows, or
    /// that is forgotten already, is as gone as the sender wants it.
    fn forget_task(
        &mut self,
        call: ToolCallId,
        part: Option<String>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        let view = &self.log.view;
        if view.runs_task(&call, part.as_deref()) {
            return Err(rejected(RejectCode::StillRunning, TASK_RUNNING));
        }
        let is_told = view.is_forgotten(&call, part.as_deref());
        let mut is_known = has_task(view, &call, part.as_deref());
        if part.is_none() {
            is_known |= self.recorder.forget(&call.0);
            self.projection.forget(&call.0);
        }
        if is_told || !is_known {
            return Ok(CommandAck::Accepted);
        }
        self.set(SessionEvent::TaskForgotten { call, part }, by)
    }

    /// Every change reaches the runtime before the host announces it, and
    /// background work reads the chat's thinking and fast from the seed, so
    /// a change made while idle holds for the next wake too.
    fn configure(
        &mut self,
        change: ConfigChange,
        model: Option<Model>,
        path: Option<Found>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let mut config = self
            .log
            .view
            .config
            .clone()
            .ok_or_else(|| ApiError::Internal {
                message: NO_CONFIG.into(),
            })?;
        let mut defaults = self.defaults;
        let mut is_picked = self.is_thinking_picked;
        let is_wish = matches!(
            change,
            ConfigChange::Thinking { .. } | ConfigChange::Fast { .. }
        );
        match change {
            ConfigChange::Model { model: spec } => {
                let switched = model.ok_or_else(|| internal(&UNRESOLVED_MODEL))?;
                runtime
                    .switch_model(switched)
                    .map_err(|_| ended(&self.session))?;
                defaults.thinking = self.level_on(&spec);
                config.thinking = defaults.thinking.map(|thinking| thinking.to_string());
                config.model = spec;
            }
            ConfigChange::Mode { mode } => {
                let mode = runnable_mode(mode, path)?;
                let mode = with_plan_file(mode, &self.storage)?;
                runtime.switch_mode(agent_mode(&mode)?);
                config.mode = mode;
            }
            // A session toggle, like `/yolo`, never `--yolo` or a saved rule.
            ConfigChange::Yolo { on } => {
                runtime.permissions().set_session_yolo(Some(on));
                config.yolo = on;
            }
            ConfigChange::Thinking { thinking } => {
                let picked = thinking.as_deref().map(parse_thinking).transpose()?;
                is_picked = picked.is_some();
                self.recorder.pick_thinking(is_picked);
                defaults.thinking = picked.or_else(|| self.configured?.thinking_for(&config.model));
                config.thinking = defaults.thinking.map(|thinking| thinking.to_string());
            }
            ConfigChange::Fast { on } => {
                defaults.fast = on;
                config.fast = on;
            }
            ConfigChange::Workflow { on } => {
                defaults.workflow = on;
                config.workflow = on;
            }
            ConfigChange::ContextWindow { tokens } => {
                runtime.cap_context(tokens);
                config.context_window = tokens;
            }
            ConfigChange::Unknown(raw) => return Err(unknown(Some(feature::CONFIG), &raw)),
        }
        runtime.set_chat_opts(chat_options(&defaults));
        self.defaults = defaults;
        self.is_thinking_picked = is_picked;
        if is_wish && !self.frontend.contains(by) {
            self.recorder.outdate_wish();
        }
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Config { config });
        Ok(CommandAck::Accepted)
    }

    /// Answered on the model the session runs on now, from the transcript
    /// its clients see, outside that transcript.
    fn ask_btw(
        &mut self,
        id: BtwId,
        question: String,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        // It calls the model on the folder's stack, as a run would.
        if self.held_for_trust() {
            return Err(rejected(RejectCode::InvalidValue, BTW_HELD_FOR_TRUST));
        }
        // Taking the id over would leave the running one unstoppable.
        if self.btws.running.contains_key(&id) {
            return Err(rejected(RejectCode::InvalidValue, BTW_RUNNING));
        }
        let mut connection = runtime.connection();
        let opts = chat_options(&self.defaults);
        let session = runtime.session_ref().clone();
        let updates = self.btws.updates.clone();
        let asked = question.clone();
        let reported = id.clone();
        let task = tokio::spawn(async move {
            // A session still connecting answers once it is connected.
            let connected = connection
                .wait_for(Option::is_some)
                .await
                .map(|slot| slot.clone());
            let Ok(Some(slot)) = connected else {
                let failed = BtwUpdate::Failed {
                    message: NEVER_CONNECTED.into(),
                };
                let _ = updates.send((reported, failed));
                return;
            };
            let snapshot = live_snapshot(session.id());
            let built = task::spawn_blocking(move || {
                BtwRequest::new(
                    snapshot.as_deref(),
                    &asked,
                    Arc::clone(&slot.provider),
                    slot.model.clone(),
                    opts,
                    session,
                )
            })
            .await;
            match built {
                Ok(request) => {
                    request
                        .run(|update| updates.send((reported.clone(), update)).is_ok())
                        .await;
                }
                Err(e) => {
                    let failed = BtwUpdate::Failed {
                        message: e.to_string(),
                    };
                    let _ = updates.send((reported, failed));
                }
            }
        });
        self.btws.running.insert(
            id.clone(),
            Btw {
                task: task.abort_handle(),
                by: by.clone(),
            },
        );
        self.log.publish(
            None,
            Some(by.clone()),
            SessionEvent::Btw {
                id,
                update: BtwUpdate::Asked { question },
            },
        );
        Ok(CommandAck::Accepted)
    }

    /// Runs `command` as the user who runs the host, and asks nobody. It is input
    /// like a prompt, and only a client's `Command::Shell` gets here: no text of a
    /// prompt, a plugin or the model is read as one. A key the session knows is a
    /// resend, so it runs once.
    fn run_shell(
        &mut self,
        key: &CommandKey,
        command: String,
        hide_from_model: bool,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let id = ShellId(key.0.clone());
        if self.shells.knows(&self.log.view, &id) {
            return Ok(CommandAck::Accepted);
        }
        if self.input_ended || self.runtime().is_none() {
            return Err(ended(&self.session));
        }
        if self.held_for_trust() {
            return Err(rejected(RejectCode::InvalidValue, SHELL_HELD_FOR_TRUST));
        }
        let cwd = self.cwd.clone();
        self.shells
            .start(id, command, hide_from_model, cwd, by, &mut self.log)
    }

    /// The ack comes before any provider answered. A read that runs answers this
    /// one too.
    fn read_quota(&mut self, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        if self.quotas.is_reading() {
            return Ok(CommandAck::Accepted);
        }
        let slot = runtime.connection().borrow().clone();
        let stored = self.recorder.session();
        let billed = stored
            .iter()
            .flat_map(|stored| stored.usage_by_spec().keys());
        let config = self.log.view.config.as_ref();
        let asked = Asked {
            model: config.map(|config| config.model.as_str()),
            slot,
            billed: billed.map(String::as_str).collect(),
            live: self.registration.live(),
        };
        let providers = self.quotas.read(asked, by);
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Quota { providers });
        Ok(CommandAck::Accepted)
    }

    /// The thinking level of the session on the model `spec`: what the config
    /// asks for there, unless somebody picked one.
    fn level_on(&self, spec: &str) -> Option<StoredThinking> {
        self.configured
            .filter(|_| !self.is_thinking_picked)
            .map_or(self.defaults.thinking, |asked| asked.thinking_for(spec))
    }

    /// A switch the session could not connect leaves it on the model it
    /// had, so the host takes back what it announced. Nobody asked for
    /// this, so it names no sender, and the session's notice says why.
    fn on_model_kept(&mut self) {
        let kept = self.kept_model.borrow_and_update().clone();
        let Some(config) = self.log.view.config.as_ref() else {
            return;
        };
        if config.model == kept {
            return;
        }
        self.defaults.thinking = self.level_on(&kept);
        let config = SessionConfig {
            model: kept,
            thinking: self.defaults.thinking.map(|thinking| thinking.to_string()),
            ..config.clone()
        };
        if let Some(runtime) = self.runtime() {
            runtime.set_chat_opts(chat_options(&self.defaults));
        }
        self.log
            .publish(None, None, SessionEvent::Config { config });
    }

    /// An update of a side question cancelled meanwhile is dropped, so the
    /// cancel stays its last word.
    fn on_btw(&mut self, id: BtwId, update: BtwUpdate) {
        let Some(btw) = self.btws.running.get(&id) else {
            return;
        };
        let by = btw.by.clone();
        if matches!(update, BtwUpdate::Done | BtwUpdate::Failed { .. }) {
            self.btws.running.remove(&id);
        }
        self.log
            .publish(None, Some(by), SessionEvent::Btw { id, update });
    }

    /// The root history as clients were told it, and the model the session
    /// runs on. A committed message carries its id, see [`projection::named`].
    fn transcript(&self) -> Transcript {
        let messages = self
            .log
            .view
            .root
            .transcript
            .iter()
            .map(|committed| committed.message.clone())
            .collect();
        let model = self
            .log
            .view
            .config
            .as_ref()
            .map(|config| config.model.clone())
            .unwrap_or_default();
        Transcript {
            messages,
            cwd: self.cwd.clone(),
            context_size: self
                .log
                .view
                .context
                .as_ref()
                .and_then(|context| context.size)
                .unwrap_or_default(),
            model,
            kept: self.recorder.session(),
        }
    }

    /// Every client that gave a subagent work (decision 5): those of the root run
    /// it started in, which it may outlive, whoever messaged it, and those of the
    /// runs whose model did. Never those of the run open now. Empty, which
    /// follows the session default, when some of it came from no client.
    fn gave_subagent_work(
        &self,
        run_id: u64,
        info: &SubagentInfo,
        origin: &Origin,
    ) -> Vec<SubscriptionId> {
        // Defensive: such a session has no answer channel, so its asks are
        // denied before they get here. It runs under no run, though its
        // stream can carry the id of the first.
        if self.log.view.is_plugin_session(&origin.child) {
            return Vec::new();
        }
        let messaged_by = self.messaged_by.get(&origin.child).into_iter().flatten();
        iter::once(run_id)
            .chain(info.control.sender_runs())
            .flat_map(|run_id| self.run_givers(run_id))
            .chain(messaged_by.map(|by| Some(by.clone())))
            .collect::<Option<_>>()
            .unwrap_or_default()
    }

    /// Every client that gave the root run the agent names `run_id` work, as it
    /// is now. Empty when some of it came from no client.
    fn gave_run_work(&self, run_id: u64) -> Vec<SubscriptionId> {
        let givers = self.run_givers(run_id).into_iter();
        givers.collect::<Option<_>>().unwrap_or_default()
    }

    /// Who sent the root run, open or not, and whose prompts it read since. A run
    /// nobody knows came from no client.
    fn run_givers(&self, run_id: u64) -> Vec<Option<SubscriptionId>> {
        let Some(run) = self.root_runs.get(&run_id) else {
            return vec![None];
        };
        let mut newest_first = self.log.view.root.runs.iter().rev();
        let sender = newest_first
            .find(|record| record.run == *run)
            .and_then(|record| record.by.clone());
        let steered_by = self.steered_by.get(run).into_iter().flatten().cloned();
        iter::once(sender).chain(steered_by).collect()
    }

    /// The waiter the router did not settle, with who may answer it.
    fn admit(
        &self,
        kind: AskKind,
        given_by: Vec<SubscriptionId>,
        waiter: Waiter,
    ) -> Option<Admitted> {
        let audience = Audience { kind, given_by };
        let attended = attended(&self.log, &audience);
        let allowed = allowed(&self.log, &audience);
        let waiter = self.router.admit(allowed, attended, waiter)?;
        Some(Admitted {
            waiter,
            audience,
            attended,
        })
    }

    fn raise(
        &mut self,
        ask: Ask,
        origin: Option<Origin>,
        call: Option<ToolCallId>,
        admitted: Admitted,
    ) {
        let Admitted {
            waiter,
            audience,
            attended,
        } = admitted;
        let id = AskId(mint());
        self.router
            .park(id.clone(), origin.clone(), call, audience, waiter, attended);
        self.log.publish(
            origin,
            None,
            SessionEvent::Ask {
                id: id.clone(),
                ask,
            },
        );
        if !attended {
            self.announce_pending(&id);
        }
    }

    async fn ask_permission(
        &mut self,
        request: PermissionRequest,
        subagent: Option<&SubagentInfo>,
    ) {
        let origin = subagent
            .and_then(|info| self.projection.origin(&info.parent_tool_use_id))
            .cloned();
        let given_by = match subagent {
            Some(info) => origin
                .as_ref()
                .map(|origin| self.gave_subagent_work(request.run_id, info, origin))
                .unwrap_or_default(),
            None => self.gave_run_work(request.run_id),
        };
        let Some(admitted) = self
            .router
            .permission_waiter(&request.id, subagent)
            .and_then(|waiter| self.admit(AskKind::Permission, given_by, waiter))
        else {
            return;
        };
        let call = ToolCallId(request.id);
        let raw_input = self
            .log
            .view
            .thread(origin.as_ref())
            .and_then(|thread| thread.calls.get(&call))
            .and_then(|state| state.call.raw_input.clone())
            .unwrap_or_default();
        // Tools go by the folder of the process, whatever the session's is.
        let cwd = env::current_dir().unwrap_or_else(|_| self.cwd.clone());
        let home = self.home.as_deref();
        let read = file_context(&request.tool, &raw_input, &cwd, home).await;
        let (file_context, unread) = match read {
            Ok(context) => (context, None),
            Err(why) => (None, Some(why.to_owned())),
        };
        let reason: Vec<String> = unread.into_iter().chain(request.reason).collect();
        let ask = Ask::Permission(Box::new(PermissionAsk {
            tool_call: call.clone(),
            tool: request.tool,
            raw_input,
            scopes: request.scopes,
            reason: (!reason.is_empty()).then(|| reason.join(REASON_SEPARATOR)),
            file_context,
            project_answers: self.project_answers.clone(),
        }));
        self.raise(ask, origin, Some(call), admitted);
    }

    fn on_question(&mut self, raised: RaisedQuestion) {
        let RaisedQuestion {
            questions,
            call,
            run_id,
            scope,
            reply,
        } = raised;
        // Its call was cancelled before the question got here.
        if reply.is_closed() {
            return;
        }
        let given_by = self.gave_run_work(run_id);
        let waiter = Waiter::Question { reply, scope };
        if let Some(admitted) = self.admit(AskKind::Question, given_by, waiter) {
            let ask = Ask::Question {
                questions,
                tool_call: call.clone(),
            };
            self.raise(ask, None, call, admitted);
        }
    }
}

/// Empty on a host that serves no plugin UI. Plugin commands could not run
/// there, so the catalog offers none of them until plugin UI is wired in.
fn lists_of(plugin_ui: Option<&PluginUi>) -> PluginLists {
    plugin_ui.map(|ui| ui.hub.lists()).unwrap_or_default()
}

/// The host's commands, then each plugin command whose name none before it
/// took, case-blind, as the host's own lookup matches (decision 16).
fn catalog(mut commands: Vec<CommandInfo>, plugin_commands: &[CommandInfo]) -> Vec<CommandInfo> {
    for command in plugin_commands {
        if !commands
            .iter()
            .any(|known| known.name.eq_ignore_ascii_case(&command.name))
        {
            commands.push(command.clone());
        }
    }
    commands
}

fn allowed(log: &EventLog, audience: &Audience) -> bool {
    allowed_once(audience, |by| {
        log.client(by).map(|client| &client.subscriber.attendance)
    })
}

fn attended(log: &EventLog, audience: &Audience) -> bool {
    log.clients()
        .iter()
        .any(|client| answers(&client.id, &client.subscriber, audience))
}

/// Resolves once a session of the folder got its answer. A closed channel
/// never fires: the process that would answer is gone.
async fn answered_elsewhere(settled: Option<&mut watch::Receiver<FolderAnswer>>) {
    let Some(settled) = settled else {
        return pending().await;
    };
    if settled
        .wait_for(|answer| *answer != FolderAnswer::Awaited)
        .await
        .is_err()
    {
        pending::<()>().await;
    }
}

/// Resolves once the servers' first connect pass published, never without
/// servers to wait on.
async fn mcp_ready(mcp: Option<&McpHandle>) {
    match mcp {
        Some(mcp) => mcp.ready().await,
        None => pending().await,
    }
}

async fn priced(pricing: Option<&mut Pricing>) -> Vec<(String, f64)> {
    match pricing {
        Some(pricing) => (&mut pricing.cost).await,
        None => pending().await,
    }
}

async fn finished(lifecycle: &mut Lifecycle) -> thread::Result<()> {
    match lifecycle {
        Lifecycle::Finishing { finish, .. } | Lifecycle::Saving(finish) => finish.await,
        _ => pending().await,
    }
}

/// `title` up to [`MAX_TITLE_BYTES`], cut between two characters as a reader
/// sees them, since half of a joined emoji is another one.
fn cut_to_row(title: &str) -> String {
    let ends = title.grapheme_indices(true).map(|(at, _)| at);
    let ends = ends.chain([title.len()]);
    let end = ends.take_while(|end| *end <= MAX_TITLE_BYTES).last();
    normalize_title(&title[..end.unwrap_or_default()])
}

/// A title somebody gives a session, as every session stores and shows it.
pub fn stored_title(title: &str) -> Result<String, &'static str> {
    let title = cut_to_row(&normalize_title(title));
    match title.is_empty() {
        true => Err(BLANK_TITLE),
        false => Ok(title),
    }
}

/// Whether the fold has the task, or the `part` of it.
fn has_task(view: &SessionView, call: &ToolCallId, part: Option<&str>) -> bool {
    let state = view.root.calls.get(call);
    match part {
        Some(part) => {
            state.is_some_and(|state| state.call.parts.iter().any(|listed| listed.id == part))
        }
        None => state.is_some() || view.tasks_of(call).next().is_some(),
    }
}

/// Whether `event` only streams a piece of what a later one says whole.
fn is_piece(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TextDelta { .. }
            | AgentEvent::ThinkingDelta { .. }
            | AgentEvent::ProgressUpdate { .. }
            | AgentEvent::PromptProgress { .. }
            | AgentEvent::ToolOutput { .. }
    )
}

fn instructions(trigger: &CompactTrigger) -> Option<String> {
    match trigger {
        CompactTrigger::Manual(instructions) => instructions.clone(),
        CompactTrigger::Requested(request) => request.instructions.clone(),
        CompactTrigger::Auto | CompactTrigger::Overflow => None,
    }
}

fn protocol_mode(mode: &AgentMode) -> Mode {
    match mode {
        AgentMode::Build => Mode::Build,
        AgentMode::Plan(path) => Mode::Plan {
            path: Some(path.clone()),
        },
    }
}

impl LocalInput {
    fn session_input(&self) -> SessionInput {
        match self {
            Self::Prompt { input, .. } => SessionInput::Prompt(input.clone()),
            Self::Compaction { trigger, workflow } => SessionInput::Compaction {
                trigger: trigger.clone(),
                workflow: *workflow,
            },
        }
    }
}

/// Whether a run of `cause` runs `item`.
fn runs(cause: &RunCause, item: &QueueItemId) -> bool {
    cause.items().contains(item)
}

/// What the background list says of a root call, `None` unless it runs there.
/// Its status is the work's, where the call's own is its receipt's.
fn background_task(call: &ToolCall) -> Option<BackgroundTask> {
    let started_at = call.moved_at.filter(|_| call.backgrounded)?;
    Some(BackgroundTask {
        call: call.id.clone(),
        tool: call.tool.clone(),
        name: call.summary.clone().unwrap_or_else(|| call.tool.clone()),
        status: ToolStatus::Running,
        started_at,
    })
}

#[cfg(test)]
mod tests {
    use maki_agent::{AgentMode, RunOrigin};
    use maki_protocol::{Seq, Sequenced, ToolPart};
    use test_case::test_case;

    use super::*;

    const INPUT: InputId = 3;
    const ITEM: &str = "k-1";
    const SENDER: &str = "s-1";
    const OTHER_SENDER: &str = "s-2";
    const PLAN: &str = "plan.md";
    const CALL: &str = "toolu_batch";
    const PART: &str = "1";
    const DONE_PART: &str = "2";

    fn started(origin: RunOrigin) -> AgentEvent {
        AgentEvent::RunStarted { origin }
    }

    fn prompted(input: InputId) -> AgentEvent {
        started(RunOrigin::Prompt {
            input,
            text: String::new(),
        })
    }

    fn failed() -> AgentEvent {
        AgentEvent::Error {
            message: NEVER_STARTED.into(),
            auth: false,
            totals: RunTotals::default(),
        }
    }

    #[test_case(prompted(INPUT), false, true ; "its_own_run_starts_it")]
    #[test_case(started(RunOrigin::Compact { input: INPUT }), false, true ; "its_compaction_starts_it")]
    #[test_case(prompted(INPUT + 1), false, false ; "another_inputs_run_does_not")]
    #[test_case(started(RunOrigin::Requested { input: None }), false, false ; "a_plugin_compaction_does_not")]
    #[test_case(failed(), false, true ; "an_error_before_any_run_ends_it")]
    #[test_case(failed(), true, false ; "an_error_in_another_run_does_not")]
    fn dispatched_work_opens_only_its_own_run(event: AgentEvent, root_running: bool, opens: bool) {
        let dispatch = Dispatch {
            input: INPUT,
            cause: RunCause::Prompt { items: Vec::new() },
            by: None,
            unshown: 0,
        };
        assert_eq!(dispatch.opened_by(&event, root_running), opens);
    }

    /// A moved call with a part that is done and one that `ends` with it.
    fn batch(ends: bool) -> SessionView {
        let part = |id: &str, status: ToolStatus| ToolPart {
            id: id.into(),
            name: id.into(),
            tool: id.into(),
            status,
        };
        let status = match ends {
            true => ToolStatus::Done,
            false => ToolStatus::Running,
        };
        let call = ToolCall {
            id: ToolCallId(CALL.into()),
            tool: CALL.into(),
            status: ToolStatus::Done,
            summary: None,
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: !ends,
            parts: vec![part(DONE_PART, ToolStatus::Done), part(PART, status)],
            output: None,
            header: None,
            duration_ms: None,
            moved_at: Some(0),
            ended_at: None,
        };
        let mut view = SessionView::default();
        view.apply(&Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event: SessionEvent::ToolCall { call },
        });
        view
    }

    #[test_case(false, None, (true, true) ; "a_call_with_a_part_at_work")]
    #[test_case(false, Some(PART), (true, true) ; "the_part_at_work")]
    #[test_case(false, Some(DONE_PART), (false, true) ; "a_part_that_is_done_meanwhile")]
    #[test_case(false, Some(ITEM), (false, false) ; "a_part_it_never_had")]
    #[test_case(true, None, (false, true) ; "a_call_that_ended")]
    #[test_case(true, Some(PART), (false, true) ; "the_last_part_of_one_that_ended")]
    fn a_part_of_a_call_is_forgotten_by_itself(
        ends: bool,
        part: Option<&str>,
        expected: (bool, bool),
    ) {
        let (view, call) = (batch(ends), ToolCallId(CALL.into()));
        let asked = (view.runs_task(&call, part), has_task(&view, &call, part));
        assert_eq!(asked, expected);
    }

    fn join_key(by: &str, mode: AgentMode, source: InputSource) -> JoinKey {
        (Some(SubscriptionId(by.into())), (mode, false, source))
    }

    fn built_by(by: &str) -> JoinKey {
        join_key(by, AgentMode::Build, InputSource::Tui)
    }

    fn planned() -> JoinKey {
        join_key(SENDER, AgentMode::Plan(PLAN.into()), InputSource::Tui)
    }

    #[test_case(Joining::Open(None), true, built_by(SENDER), true ; "an_mcp_prompt_run_takes_a_steer")]
    #[test_case(Joining::Open(None), false, built_by(SENDER), false ; "an_mcp_prompt_run_takes_no_other_prompt")]
    #[test_case(Joining::Open(Some(built_by(SENDER))), false, built_by(SENDER), true ; "a_prompt_like_the_run_joins_it")]
    #[test_case(Joining::Open(Some(built_by(SENDER))), false, built_by(OTHER_SENDER), false ; "another_senders_prompt_waits")]
    #[test_case(Joining::Open(Some(built_by(SENDER))), false, join_key(SENDER, AgentMode::Build, InputSource::Acp), false ; "another_sources_prompt_waits")]
    #[test_case(Joining::Open(Some(built_by(SENDER))), false, planned(), false ; "another_modes_prompt_waits")]
    #[test_case(Joining::Open(Some(built_by(SENDER))), true, planned(), true ; "a_steer_joins_under_another_mode")]
    #[test_case(Joining::Closed, true, built_by(SENDER), false ; "a_closed_run_takes_no_steer")]
    fn the_open_run_takes_steers_and_prompts_like_its_own(
        joining: Joining,
        steer: bool,
        key: JoinKey,
        takes: bool,
    ) {
        let queued = QueueItem {
            id: QueueItemId(ITEM.into()),
            by: key.0.clone(),
            work: QueuedWork::Compact { instructions: None },
            steer,
        };
        assert_eq!(joining.takes(&queued, &key), takes);
    }
}
