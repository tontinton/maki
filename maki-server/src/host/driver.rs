//! One session's driver: it owns the runtime, projects the agent's events,
//! folds them into the log and answers the host's requests. It is the only
//! writer of the session's view, queue and asks.

use std::collections::{HashMap, VecDeque};
use std::future::{Future, pending};
use std::io::{self, Write as _};
use std::iter;
use std::mem;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures::FutureExt;
use maki_agent::agent::{live_snapshot, retitle_live};
use maki_agent::headless::{self, Batch, Canceller, SessionInput, batch_key};
use maki_agent::mcp::McpHandle;
use maki_agent::{
    AgentEvent, AgentInput, AgentMode, CompactTrigger, Cutter, Delivery, EndReason as ControlEnd,
    Envelope, InputId, InputSource, McpCommand, RunTotals, SessionDefaults, SessionEndReason,
    SessionSpend, SubagentInfo,
};
use maki_config::model_thinking_default;
use maki_protocol::{
    ApiError, Ask, AskId, AskKinds, AskResolver, BackgroundTask, BtwId, BtwUpdate, CancelTarget,
    ClientKind, Command, CommandAck, CommandInfo, CommandKey, ConfigChange, Cursor, DraftWriters,
    DropReason, EndReason, MessageId, Mode, Origin, PermissionAsk, ProjectAnswers, PromptInput,
    QueueItem, QueueItemId, QueuedWork, RejectCode, ResumePoint, RunCause, RunRecord,
    SessionConfig, SessionEvent, SessionId, SessionTotals, SessionView, ShellId, SteerKind,
    Subscriber, Subscription, SubscriptionId, ToolCall, ToolCallId, ToolInfo, ToolStatus, UiEvent,
    feature,
};
use maki_providers::model::Model;
use maki_providers::{ImageSource, Message, Role};
use maki_storage::StateDir;
use maki_storage::sessions::{SAVE_FAILED, StoredThinking, normalize_title};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::{self, AbortHandle};
use tokio::time;
use unicode_segmentation::UnicodeSegmentation;

use self::plan::{Plan, went_well};
use self::wake::due;
use super::acks::Acks;
use super::earlier::committed;
use super::inboxes::Inboxes;
use super::lists::Lists;
use super::log::{Client, EventLog, Gone};
use super::moves::Moves;
use super::news::News;
use super::paths::Found;
use super::place::Place;
use super::rows::{self, Rows};
use super::rules::{Rules, Work};
use super::shell::Shells;
use super::ui::Windows;
use super::{
    HostSettings, LiveSummary, Registration, Request, Transcript, agent_mode, chat_options, cut_at,
    ended, internal, looked_up, mint, not_subscribed, parse_thinking, rejected, runnable_mode,
    session_ref, unsupported, with_plan_file,
};
use crate::asks::{AskRouter, RaisedQuestion, Waiter};
use crate::clock::{epoch_ms, now_ms, until};
use crate::lua::LuaHost;
use crate::persist::{Draft, Recorder, StorageWriter};
use crate::projection::{self, Child, Input, Projected, Projection, changed_inboxes};
use crate::runtime::{JoinKey, RuntimeEvents, SessionRuntime, Steering};
use crate::services::btw::BtwRequest;
use crate::services::commands::{Attached, Queued, SessionCommands};
use crate::services::quota::{Asked, Quotas};
#[cfg(any(test, feature = "testing"))]
use crate::testing::sessions::Gate;

mod live;
mod plan;
mod plugins;
mod wake;

const ITEM_NOT_QUEUED: &str = "the item already left the queue";
const ITEM_TAKEN: &str = "the run in flight already took the item";
const CALL_NOT_RUNNING: &str = "no call of the session runs under this id";
const SUBAGENT_NOT_RUNNING: &str = "no subagent of the session runs under this id";
const TASK_RUNNING: &str = "the task still runs";
const TASK_NOT_RUNNING: &str = "no task of the session runs under this id";
/// A title is drawn on one row, wherever it goes.
const MAX_TITLE_BYTES: usize = 256;
const BLANK_TITLE: &str = "a title needs something to show";
const PLAN_MODE_LEADS: &str = "in plan mode the plan file is the one the mode names";
const NO_CONFIG: &str = "the session announced no config";
const NEVER_STARTED: &str = "the session ended before this work started";
const UNRESOLVED_MODEL: &str = "the host did not resolve the model";
const BTW_NOT_RUNNING: &str = "no side question of the session runs under this id";
const BTW_CANCELLED: &str = "the side question was cancelled";
const BTW_RUNNING: &str = "a side question of the session already runs under this id";
const NEVER_CONNECTED: &str = "the session ended before it connected to its model";
/// How long a session that ends waits for its last write. A network disk or a
/// busy one can take many seconds and still work. A process that ends hosts has
/// to give them at least this.
pub const WRITER_DRAIN: Duration = Duration::from_secs(30);

/// What a driver starts from, besides its runtime.
pub(super) struct Opening {
    pub(super) session: SessionId,
    pub(super) cwd: PathBuf,
    /// Of `cwd`.
    pub(super) place: Place,
    pub(super) model: String,
    /// With its plan file named.
    pub(super) mode: Mode,
    pub(super) defaults: SessionDefaults,
    /// What the config asks for, which gives each model its thinking level
    /// until somebody picks one.
    pub(super) configured: SessionDefaults,
    /// What the user has to hear about how the session opened.
    pub(super) notices: Vec<String>,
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
    pub(super) rows: Rows,
    /// The window it runs with.
    pub(super) context_window: u32,
    /// The session's own cap on that window.
    pub(super) context_cap: Option<u32>,
    /// What a stored session spent before this host opened it.
    pub(super) carried: Option<Carried>,
    /// Trust is fixed for the frame (decision 10), so this is too.
    pub(super) project_answers: ProjectAnswers,
    pub(super) settings: HostSettings,
    /// Hears of asks nobody attends, and stops and moves the calls of plugins.
    pub(super) lua: Option<LuaHost>,
    /// `None` when no client draws what plugins show.
    pub(super) ui: Option<Windows>,
    /// See [`BackgroundMode::Wake`].
    ///
    /// [`BackgroundMode::Wake`]: maki_protocol::BackgroundMode::Wake
    pub(super) wakes: bool,
    pub(super) recorder: Recorder,
    /// The host's one writer, which lives as long as a session of it stores through it.
    /// `None` when that is the one of the process, see [`HostParams::writer`] and
    /// [`AttachingHost::save_through`].
    ///
    /// [`HostParams::writer`]: super::HostParams::writer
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
}

/// What the root run, handed over or open, takes of the queue at a turn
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
    place: Place,
    log: EventLog,
    /// Streams their readers dropped, which start a rebind grace.
    gone: UnboundedReceiver<Gone>,
    lua: Option<LuaHost>,
    /// See [`Opening::ui`].
    ui: Option<Windows>,
    news: News,
    projection: Projection<fn() -> String>,
    rows: Rows,
    lifecycle: Lifecycle,
    events: RuntimeEvents,
    events_ended: bool,
    /// The runtime's, so a run that wakes while it finishes still cancels.
    canceller: Canceller,
    spend: SessionSpend,
    settled: SessionTotals,
    pricing: Option<Pricing>,
    defaults: SessionDefaults,
    /// See [`Opening::notices`], and what the session itself said since, like that its model
    /// cannot be reached. The first client with a user gets them, since no catch-up tells
    /// of one. `None` once it did.
    notices: Option<Vec<String>>,
    /// See [`Opening::configured`].
    configured: SessionDefaults,
    is_thinking_picked: bool,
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
    plan: Plan,
    /// The runtime's, so the host takes back a model it could not connect.
    kept_model: watch::Receiver<String>,
    storage: StateDir,
    /// See [`Opening::usage_cwd`].
    usage_cwd: Option<Arc<ArcSwap<String>>>,
    project_answers: ProjectAnswers,
    router: AskRouter,
    recorder: Recorder,
    /// What the user has to hear of the writes of the session.
    saves: UnboundedReceiver<String>,
    writer: Option<Arc<StorageWriter>>,
    raised: UnboundedReceiver<RaisedQuestion>,
    requests: UnboundedReceiver<Request>,
    requests_ended: bool,
    registration: Registration,
    acks: Acks,
    /// The acks of drafts, of rows to draw and of what is typed for a plugin, which come with
    /// every keystroke and would push out those of prompts. Kept, as a draft that acts twice
    /// undoes what was typed since on another client.
    draft_acks: Acks,
    dispatched: Option<Dispatch>,
    /// Who asked for each rewind the agent has yet to take, oldest first,
    /// so its cut or its miss names the client that asked.
    rewinds: VecDeque<SubscriptionId>,
    /// `SubagentSend` finds one through the fold's `Origin`.
    inboxes: Inboxes,
    /// See [`Opening::wakes`].
    wakes: bool,
    /// Where the run in flight takes queued prompts from. The queue stays
    /// the fold's: this only holds what the run took until it lands.
    steering: Arc<Steering>,
    joining: Joining,
    input_ended: bool,
    /// See [`HostSettings::ends_left`].
    ends_left: bool,
    /// The last client left for good, and nobody opened the session since.
    is_left: bool,
    end_reason: Option<EndReason>,
    closers: Vec<oneshot::Sender<SessionTotals>>,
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
    attended: bool,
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
            mut place,
            model,
            mode,
            defaults,
            configured,
            notices,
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
            mut rows,
            context_window,
            context_cap,
            carried,
            project_answers,
            settings,
            lua,
            ui,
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
            thinking_picked: is_thinking_picked,
            fast: defaults.fast,
            yolo: runtime.permissions().is_yolo(),
            workflow: defaults.workflow,
            context_window: context_cap,
        };
        log.publish(None, None, SessionEvent::Config { config });
        let offered = offered(&commands, ui.as_ref());
        log.publish(None, None, SessionEvent::Commands { commands: offered });
        lists.tell(&mut log);
        place.tell(&mut log);
        let messages = committed(history);
        let last_message = messages.last().map(|committed| committed.id.clone());
        if !messages.is_empty() {
            let reset = SessionEvent::HistoryReset {
                keep_through: None,
                messages,
            };
            log.publish(None, None, reset);
        }
        rows.ask_moved(&earlier);
        for Projected { origin, event } in earlier {
            log.publish(origin, None, event);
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
            place,
            log,
            gone,
            lua,
            ui,
            news: News::default(),
            projection: Projection::new(mint as fn() -> String, settled.clone()),
            rows,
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
            configured,
            notices: Some(notices),
            is_thinking_picked,
            commands,
            mcp_pending: mcp.clone(),
            mcp,
            lists,
            btws: Btws::default(),
            moves: Moves::default(),
            rules: Rules::new(permissions, registration.saved_rules()),
            shells,
            quotas,
            plan: Plan::new(settings.folder.is_none()),
            storage,
            usage_cwd,
            project_answers,
            saves: recorder.hear_writer(),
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
            inboxes: Inboxes::default(),
            wakes,
            joining: Joining::Closed,
            input_ended: false,
            ends_left: settings.ends_left,
            is_left: false,
            end_reason: None,
            closers: Vec::new(),
        };
        // A result can wait from before, as over a reload. The first catch-up says so, or
        // a client would take the session for idle until the next event.
        driver.tell_wakes();
        tell_spend(&driver.recorder, &mut driver.log);
        if let Some(ui) = &driver.ui {
            ui.tell_lists(&mut driver.log);
            // As it opens the session is no news for plugins.
            let mut news = News::default();
            news.tell(&driver, true, |_| {});
            driver.news = news;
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
    /// can't starve them, and the rows of finished calls after that. The end comes last,
    /// once the session said everything.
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
            let untold = self.untold_mailbox();
            tokio::select! {
                biased;
                envelope = self.events.next(), if !self.events_ended => match envelope {
                    Some(envelope) => {
                        let streams = is_piece(&envelope.event);
                        self.on_envelope(envelope);
                        if streams {
                            continue;
                        }
                    }
                    None => {
                        self.events_ended = true;
                        self.recorder.ending();
                        self.give_back_wake();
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
                read = self.plan.read() => self.on_plan_read(read),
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
                    // The prompts of a server come and go with it.
                    self.publish_commands();
                }
                () = self.place.changed() => self.place.tell(&mut self.log),
                Some(text) = self.saves.recv() => self.notice(text),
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
                // Told below, like every change of it.
                () = due(untold.as_ref()), if untold.is_some() => {}
                () = until(deadline) => self.on_deadline(),
                () = self.projection.changed() => {
                    let projected = self.projection.sample();
                    self.publish_projected(projected, None);
                }
                () = plugins_heard(self.ui.as_mut()), if self.ui.is_some() => {
                    if let Some(ui) = &mut self.ui {
                        ui.take_in(&mut self.log, &mut self.draft_acks);
                    }
                    if matches!(self.lifecycle, Lifecycle::Running(_)) {
                        self.publish_commands();
                    }
                    // A window can need the user.
                    self.tell_plugins();
                    continue;
                }
                // The file has none of it, so there is nothing to checkpoint.
                Some(drawing) = self.rows.drawn(),
                    if matches!(self.lifecycle, Lifecycle::Running(_)) =>
                {
                    let news = self.rows.news(drawing, &self.log.view, &self.recorder);
                    if let Some(Projected { origin, event }) = news {
                        self.log.publish(origin, None, event);
                    }
                    continue;
                }
                finished = finished(&mut self.lifecycle) => {
                    panicked = panicked.or(finished.err());
                    self.lifecycle.finish();
                }
            }
            if !self.root_running() {
                self.tell_wakes();
            }
            self.tell_inboxes();
            self.offer_due_plan();
            self.moves.settle(&self.log.view, &mut self.acks);
            self.shells.settle(&self.log.view);
            let is_cutting = !self.rewinds.is_empty();
            self.recorder.checkpoint(&self.log.view, is_cutting);
            if let Some(title) = self.recorder.untold_title(&self.log.view) {
                self.log.publish(None, None, SessionEvent::Title { title });
            }
            self.tell_plugins();
            self.end_if_left();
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
        tell_spend(&recorder, &mut self.log);
        let id = recorder.session().map(|session| session.id);
        let writer = self.writer.take();
        let flushed = writer.is_none().then(|| recorder.flush()).flatten();
        Box::pin(async move {
            if let Some(writer) = writer {
                for unsaved in writer.part(id, WRITER_DRAIN).await {
                    // `eprintln!` would panic if whoever read it is gone too.
                    let _ = writeln!(io::stderr(), "{SAVE_FAILED}{unsaved}");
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
        if let Some(ui) = &mut self.ui {
            ui.end(&mut self.log, &mut self.draft_acks);
        }
        let mut totals = self.settled;
        projection::add(&mut totals, &projection::spent(self.spend.totals()));
        // Nobody ended it, so it was stopped from outside.
        let reason = self.end_reason.unwrap_or(EndReason::Shutdown);
        let subscriptions = self.log.clients().iter().map(|client| &client.id);
        self.registration.ended(&self.session, subscriptions);
        self.log.end(reason, totals.clone());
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

    /// Not async, like every handler: the session stands still for as long as
    /// one takes.
    fn on_envelope(&mut self, envelope: Envelope) {
        let Envelope {
            event, subagent, ..
        } = envelope;
        let running = self.root_running();
        self.recorder
            .record(&event, subagent.as_ref(), &self.log.view);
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
            }),
            _ => None,
        };
        let has_lapsed = matches!(event, AgentEvent::AuthRequired);
        let has_spent = matches!(event, AgentEvent::TurnComplete(_));
        if let (AgentEvent::Notice { text }, None, Some(held)) =
            (&event, &subagent, &mut self.notices)
        {
            held.push(text.clone());
        }
        if subagent.is_none() {
            if let Some(dispatch) = self
                .dispatched
                .take_if(|dispatch| dispatch.opened_by(&event, running))
            {
                self.start(dispatch);
                if matches!(event, AgentEvent::RunStarted { .. }) {
                    return;
                }
            }
            if let AgentEvent::QueueItemConsumed { text, .. } = &event {
                self.steered(text);
            }
        }
        if let Some(info) = &subagent {
            self.inboxes.note(info);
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
        if has_spent {
            tell_spend(&self.recorder, &mut self.log);
        }
        if let Some((emptied, context_size)) = cut {
            self.rewound(emptied, context_size);
        }
        if ends_rewind {
            self.dispatch();
        }
        if let Some(permission) = permission {
            self.ask_permission(permission, subagent.as_ref());
        }
        if has_lapsed {
            self.ask_login(subagent.as_ref());
        }
    }

    /// Hands `input` to the inbox of the running subagent `child`, read at
    /// its next turn boundary under the subagent's own settings, the way a
    /// message typed in its tab always went. A subagent that ended, or was
    /// never announced, is not running.
    fn send_to_subagent(
        &mut self,
        key: &CommandKey,
        child: &SessionId,
        input: PromptInput,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let not_running = || rejected(RejectCode::NotRunning, SUBAGENT_NOT_RUNNING);
        let (control, opts) = self
            .log
            .view
            .subagents
            .get(child)
            .filter(|subagent| subagent.ended.is_none())
            .and_then(|subagent| self.inboxes.get(&subagent.origin.parent_tool_call.0))
            .ok_or_else(not_running)?;
        let PromptInput { text, images } = input;
        let images = images.into_iter().map(ImageSource::from).collect();
        let defaults = SessionDefaults {
            workflow: false,
            ..self.defaults
        };
        let mut message = AgentInput::from_defaults(
            text,
            AgentMode::Build,
            images,
            defaults,
            source(&self.log, Some(by)),
        );
        if let Some(opts) = opts {
            message.thinking = opts.thinking;
            message.fast = opts.fast;
        }
        control
            .send_as(key.0.clone(), message, Delivery::NextTurn)
            .map_err(|reason| rejected(RejectCode::NotRunning, &reason.to_string()))?;
        self.tell_inboxes();
        Ok(CommandAck::Accepted)
    }

    /// Asked after each step, since nothing says that a plugin put a message in.
    fn tell_inboxes(&mut self) {
        let inbox_of = |call: &str| self.inboxes.get(call).map(|(control, _)| control);
        for Projected { origin, event } in changed_inboxes(&self.log.view, inbox_of) {
            self.log.publish(origin, None, event);
        }
    }

    /// Ends the subagent `call` opened, as stopped by the user. The runtime's
    /// own stops only cancel, which reads as a turn cut from above, and the
    /// parent would be told how to resume what the user just stopped. `false`
    /// when it had ended.
    fn end_subagent(&self, call: &str) -> bool {
        self.inboxes
            .get(call)
            .is_some_and(|(control, _)| control.end(ControlEnd::Stopped(Cutter::User)))
    }

    /// Opens the run of dispatched work, as its sender's.
    fn start(&mut self, dispatch: Dispatch) {
        let projected = self.projection.project(Input::Started {
            cause: dispatch.cause,
        });
        self.publish_projected(projected, dispatch.by.as_ref());
    }

    /// The run landed the oldest item it took, so the item joins it.
    fn steered(&mut self, text: &str) {
        let Some(item) = self.steering.landed() else {
            return;
        };
        let queued = self.log.view.queue.iter().find(|queued| queued.id == item);
        let by = queued.and_then(|queued| queued.by.clone());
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
        if self.shells.has_untold() {
            self.steering.withdraw();
        }
        let mut offer = self.steering_offer(&self.log.view.queue);
        if let Some(first) = offer.first_mut() {
            self.give_results(first);
        }
        self.steering.offer(offer);
    }

    fn give_results(&mut self, prompt: &mut (QueueItemId, AgentInput)) {
        let given_to = self.shells.given_to();
        let held = given_to.filter(|item| self.holds(item)).cloned().collect();
        self.shells.go_with(prompt, &held);
    }

    /// What the run takes of `queue`, which also lists what the agent holds until its
    /// message is told.
    fn steering_offer(&self, queue: &[QueueItem]) -> Vec<(QueueItemId, AgentInput)> {
        let free = queue.iter().filter(|queued| !self.holds(&queued.id));
        self.prompts_while(free, |queued, key| self.joining.takes(queued, key))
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
                    self.session_input(queued.work.clone(), queued.by.as_ref())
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
    }

    /// Cancels the run in flight, or the work handed over for one. A cut
    /// run takes nothing more off the queue.
    fn cut_run(&mut self) {
        self.end_wake();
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
    /// queued, see [`Steering::close`]. Then it drops with the rest of the queue.
    fn fail_unstarted(&mut self) {
        let Some(dispatch) = self.dispatched.take() else {
            return;
        };
        if self.steering.closed() {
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
                SessionEvent::RunEnded { ref outcome, .. } => {
                    let went_well = went_well(outcome);
                    let withdrawn = self.router.withdraw_thread(origin.as_ref());
                    let root = origin.is_none();
                    // Work already handed over keeps what may join its run.
                    if root && self.dispatched.is_none() {
                        self.end_wake();
                        self.joining = Joining::Closed;
                    }
                    if root {
                        self.tell_wakes();
                        self.announce_plan(went_well);
                    }
                    self.log.publish(origin, by.cloned(), event);
                    self.publish_resolved(withdrawn, AskResolver::Withdrawn);
                    if root {
                        self.settle_unlanded();
                        self.dispatch();
                        self.offer_steering();
                        self.read_plan_after_run(went_well);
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
                    self.publish_resolved(withdrawn, AskResolver::Withdrawn);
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
        let wakes = self.has_wake();
        self.log
            .publish(None, None, SessionEvent::Background { tasks, wakes });
    }

    fn publish_resolved(&mut self, asks: Vec<(AskId, Option<Origin>)>, resolver: AskResolver) {
        for (id, origin) in asks {
            let resolver = resolver.clone();
            let resolved = SessionEvent::AskResolved { id, resolver };
            self.log.publish(origin, None, resolved);
        }
    }

    /// Each change replaces the whole list, so an unchanged one says nothing.
    fn publish_commands(&mut self) {
        let commands = offered(&self.commands, self.ui.as_ref());
        if commands != self.log.view.commands {
            self.log
                .publish(None, None, SessionEvent::Commands { commands });
        }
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
        tell_spend(&self.recorder, &mut self.log);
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
        self.withdraw_plan();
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
        let keep = cut_at(transcript, Some(to), |committed| &*committed.message)?;
        let through = keep
            .checked_sub(1)
            .map(|last| transcript[last].id.0.clone());
        runtime.rewind(through).map_err(|_| ended(&self.session))?;
        self.rewinds.push_back(by.clone());
        if self.root_running() || self.dispatched.is_some() {
            self.cut_run();
        }
        Ok(CommandAck::Accepted)
    }

    /// The item's one terminal fact when it never runs.
    fn drop_item(&mut self, item: QueueItemId, reason: DropReason, by: Option<&SubscriptionId>) {
        if reason != DropReason::SessionEnded {
            self.recorder.drop_waiting(&item);
        }
        self.log.publish(
            None,
            by.cloned(),
            SessionEvent::ItemDropped { item, reason },
        );
    }

    /// An item the agent [holds](Self::holds) is left to the end of its run. That
    /// drops one the run took and did not land.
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
            if !self.steering.cancel(&item, reason.clone()) && !self.holds(&item) {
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

    /// Whether the agent may be handed work: it answered all it was handed, and
    /// every rewind, since only the cut tells which results of the user's commands
    /// a prompt behind it has to bring.
    fn is_idle(&self) -> bool {
        self.runtime().is_some_and(SessionRuntime::idle)
            && self.rewinds.is_empty()
            && self.dispatched.is_none()
            && !self.root_running()
    }

    /// Hands the oldest queued item to the agent once it answered every
    /// input before, so a run's cause names exactly the items it runs. The
    /// prompts behind it that would share its run go with it, so a burst
    /// that queued up behind a run costs one run and one request. An item
    /// that cannot run any more leaves the queue, and the next one goes. The
    /// others stay in it until the fold has their messages.
    fn dispatch(&mut self) {
        while self.is_idle() && !self.log.view.queue.is_empty() {
            let mut items = self.log.view.queue.clone();
            let QueueItem { id, by, work, .. } = items.remove(0);
            let input = match self.session_input(work, by.as_ref()) {
                Ok(input) => input,
                Err(message) => {
                    self.drop_item(id, DropReason::Failed { message }, None);
                    continue;
                }
            };
            // `session_input` reads an item as a prompt or a compaction.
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
                    let Some(batch) = Batch::of(prompts.into_iter().map(batched).collect()) else {
                        return;
                    };
                    (SessionInput::Batch(batch), cause, Joining::Open(key))
                }
                compaction => (compaction, RunCause::Compact { item: id }, Joining::Closed),
            };
            self.joining = joining;
            let offer = self.steering_offer(&items);
            let sent = self
                .runtime()
                .and_then(|runtime| self.steering.hand_over(offer, || runtime.send(input)));
            let Some(Ok(sent)) = sent else {
                self.joining = Joining::Closed;
                return;
            };
            self.dispatched = Some(Dispatch {
                input: sent,
                cause,
                by,
            });
        }
    }

    /// What the agent runs for a queued item. A prompt's leading slash
    /// command expands now, against the commands the session offers now,
    /// and the run is its sender's: plugins read where it came from.
    fn session_input(
        &self,
        work: QueuedWork,
        by: Option<&SubscriptionId>,
    ) -> Result<SessionInput, String> {
        let (PromptInput { text, images }, mode, workflow, command) = match work {
            QueuedWork::Prompt {
                input,
                mode,
                workflow,
                command,
            } => (input, mode, workflow, command),
            // The frame it leaves behind carries the tools the next run sends.
            QueuedWork::Compact { instructions } => {
                return Ok(SessionInput::Compaction {
                    trigger: CompactTrigger::Manual(instructions),
                    workflow: self.defaults.workflow,
                });
            }
        };
        let images: Vec<ImageSource> = images.into_iter().map(ImageSource::from).collect();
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
            source(&self.log, by),
        )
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

    /// Nobody needs a session any more that all left and that has no work.
    fn end_if_left(&mut self) {
        if self.is_left && self.runtime().is_some() && !self.is_busy() {
            self.stop(SessionEndReason::Reset, EndReason::Closed);
        }
    }

    /// Hands the runtime to `finish`, which ends its input and waits for its
    /// background work per its `BackgroundMode`, unless a stop comes first. The
    /// user's commands end with it.
    fn begin_finishing(&mut self) {
        self.give_back_wake();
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

    /// An explicit end names the reason, even over an input that ended. The run it cuts
    /// may have taken a prompt and said nothing of it yet, which then waits on.
    fn stop(&mut self, plugins: SessionEndReason, reason: EndReason) {
        self.recorder.ending();
        self.end_reason = Some(reason);
        self.begin_finishing();
        if let Lifecycle::Finishing { stop, .. } = &mut self.lifecycle
            && let Some(stop) = stop.take()
        {
            let _ = stop.send(plugins);
        }
    }

    /// Whether nothing stops the end of the session any more. One whose input ended still
    /// takes clients until its background work is done.
    fn is_leaving(&self) -> bool {
        match &self.lifecycle {
            Lifecycle::Running(_) => false,
            Lifecycle::Finishing { stop, .. } => stop.is_none(),
            Lifecycle::Finished | Lifecycle::Saving(_) | Lifecycle::Saved => true,
        }
    }

    /// Also for the first client with a user, if none was here yet.
    fn notice(&mut self, text: String) {
        if let Some(held) = &mut self.notices {
            held.push(text.clone());
        }
        self.log.publish(None, None, SessionEvent::Notice { text });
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
                is_frontends,
                reply,
            } => {
                let sent_as = key.clone();
                let acked = if self.log.client(&by).is_none() && !by.is_plugins() {
                    Err(not_subscribed(&by))
                } else {
                    let model = model.map(|model| *model);
                    let found = Resolved { model, path };
                    self.command(by, key, command, found, is_frontends)
                };
                match acked.transpose() {
                    Some(acked) => {
                        let _ = reply.send(acked);
                    }
                    None => {
                        if let Some(reply) = self.acks.wait(&sent_as, reply) {
                            self.draft_acks.wait(&sent_as, reply);
                        }
                    }
                }
            }
            Request::Together(requests) => {
                for request in requests {
                    self.on_request(request);
                }
            }
            Request::Shown(action) => {
                if let Some(ui) = &mut self.ui {
                    ui.show(*action, &mut self.log, &mut self.draft_acks);
                }
            }
            Request::Look(look) => look(self),
            Request::Ask { to, ask, reply } => {
                if let Some(ui) = &mut self.ui {
                    ui.ask(to, ask, reply, &mut self.log, &mut self.draft_acks);
                }
            }
            Request::CallOver { call, failed } => {
                let over = SessionEvent::Ui(UiEvent::CallOver { call, failed });
                self.log.publish(None, None, over);
            }
            Request::Detach {
                subscription,
                reply,
            } => {
                let _ = reply.send(self.detach(&subscription));
            }
            Request::Stay { reply } => {
                let stays = !self.is_leaving();
                self.is_left &= !stays;
                let _ = reply.send(stays);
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
                    is_busy: self.is_busy(),
                    updated_at: self.log.updated_at(),
                });
            }
            Request::Transcript { reply } => {
                let _ = reply.send(self.transcript());
            }
        }
    }

    /// The first subscriber of a session whose frontend is in this process. It holds
    /// wakes until it says otherwise, as it has yet to queue what waited in the file.
    pub(super) fn subscribe_frontend(&mut self, subscriber: Subscriber) -> Subscription {
        let subscription = self.subscribe(subscriber, None, None);
        self.log.hold_wakes(&subscription.id, true);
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
        self.is_left = false;
        self.registration
            .subscribed(&self.session, &subscription.id);
        self.reattend();
        if has_user {
            for text in self.notices.take().into_iter().flatten() {
                self.log.publish(None, None, SessionEvent::Notice { text });
            }
        }
        subscription
    }

    /// Final: its asks reroute at once per `unattended_asks`, and its items
    /// still run.
    fn detach(&mut self, subscription: &SubscriptionId) -> Result<(), ApiError> {
        if !self.log.detach(subscription) {
            return Err(not_subscribed(subscription));
        }
        self.unsubscribed(subscription);
        self.reattend();
        Ok(())
    }

    fn unsubscribed(&mut self, subscription: &SubscriptionId) {
        self.is_left = self.ends_left && self.log.clients().is_empty();
        self.registration.unsubscribed(subscription);
        if let Some(ui) = &mut self.ui {
            ui.left(subscription, &mut self.log, &mut self.draft_acks);
        }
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
            self.unsubscribed(subscription);
        }
        if !expired.is_empty() {
            self.reattend();
        }
        let denied = self.router.expire();
        self.publish_resolved(denied, AskResolver::Timeout);
        self.dispatch();
    }

    /// Follows a change of `Clients`. An ask nobody attends any more starts
    /// its wait, and plugins hear of it.
    fn reattend(&mut self) {
        let log = &self.log;
        let deserted = self.router.reattend(|waiter| attended(log, waiter));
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
    /// `None` leaves the ack to [`Acks::done`].
    fn command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        found: Resolved,
        is_frontends: bool,
    ) -> Result<Option<CommandAck>, ApiError> {
        // A hold ends with its subscription, so one sent again under a new one
        // has to hold again.
        if matches!(command, Command::HoldWakes { .. }) {
            return self.act(&by, &key, command, found, is_frontends).map(Some);
        }
        for acks in [&self.acks, &self.draft_acks] {
            if let Some(resent) = acks.resend(&key) {
                return Ok(Some(resent));
            }
            if acks.is_pending(&key) {
                return Ok(None);
            }
        }
        let is_frequent = matches!(
            command,
            Command::SetDraft { .. } | Command::DrawCall { .. } | Command::Ui(_)
        );
        let ack = self.take(by, &key, command, found, is_frontends)?;
        let acks = match is_frequent {
            true => &mut self.draft_acks,
            false => &mut self.acks,
        };
        match &ack {
            Some(ack) => acks.keep(key, ack.clone()),
            None => acks.begin(key),
        }
        Ok(ack)
    }

    /// `None` when [`Moves`], [`Rules`], [`Plan`] or [`Windows`] say later how it went.
    fn take(
        &mut self,
        by: SubscriptionId,
        key: &CommandKey,
        command: Command,
        found: Resolved,
        is_frontends: bool,
    ) -> Result<Option<CommandAck>, ApiError> {
        if let Some(work) = Work::of(&command) {
            self.rules.start(work, key.clone(), by);
            return Ok(None);
        }
        if let Command::Background { call } = &command
            && let Some(lua) = &self.lua
        {
            let chat = session_ref(&self.session)?.id();
            let ask = |call: &ToolCallId| lua.move_call(chat, call);
            let view = &self.log.view;
            self.moves.start(view, key.clone(), by, call.clone(), ask)?;
            return Ok(None);
        }
        if let Command::Plan { act } = &command
            && self.reads_plan_for(act, key, &by)
        {
            return Ok(None);
        }
        let command = match (command, &mut self.ui) {
            (Command::Ui(input), Some(ui)) => {
                return ui.command(&by, key, input, &mut self.log, &mut self.draft_acks);
            }
            (command, _) => command,
        };
        self.act(&by, key, command, found, is_frontends).map(Some)
    }

    fn act(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        command: Command,
        Resolved { model, path }: Resolved,
        is_frontends: bool,
    ) -> Result<CommandAck, ApiError> {
        match command {
            Command::Prompt { input } => {
                let work = self.prompt_work(input)?;
                self.enqueue(by, key, work, false, is_frontends)
            }
            Command::Steer { input } => {
                let work = self.prompt_work(input)?;
                self.enqueue(by, key, work, true, is_frontends)
            }
            Command::Compact { instructions } => {
                let work = QueuedWork::Compact { instructions };
                self.enqueue(by, key, work, false, is_frontends)
            }
            Command::QueueRemove { item } => {
                match self.inboxes.take_back(&item.0) {
                    true => self.tell_inboxes(),
                    false => self.unqueue(item, DropReason::Removed, by)?,
                }
                Ok(CommandAck::Accepted)
            }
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
            Command::SetDraft { text, writers } => self.set_draft(text, writers, by),
            Command::SetTitle { title } => self.set_title(&title, by),
            Command::SetCwd { .. } => self.set_cwd(path, by),
            Command::SetPlanFile { path: named, shown } => {
                let path = named.map(|_| looked_up(path)).transpose()?;
                self.set_plan_file(path, shown, by)
            }
            Command::Plan { act } => self.act_on_plan(&act, by),
            Command::Rewind { to } => self.rewind(&to, by),
            Command::DrawCall { call, child, click } => {
                let asked = rows::Asked { call, child, click };
                let session = session_ref(&self.session)?;
                self.rows
                    .ask(asked, session, &self.log.view, &self.recorder);
                Ok(CommandAck::Accepted)
            }
            Command::Background { .. } => Err(unsupported(feature::BACKGROUND)),
            Command::TaskStop { call } => self.stop_task(&call),
            Command::TaskForget { call, part } => self.forget_task(call, part, by),
            Command::HoldWakes { on } => {
                self.log.hold_wakes(by, on);
                Ok(CommandAck::Accepted)
            }
            Command::SubagentSend { child, input } => self.send_to_subagent(key, &child, input, by),
            Command::Btw { id, question } => self.ask_btw(id, question, by),
            Command::Shell {
                command,
                hide_from_model,
            } => self.run_shell(key, command, hide_from_model, by),
            Command::ReadQuota => self.read_quota(by),
            Command::ReadModels => {
                self.lists.look_for_models();
                Ok(CommandAck::Accepted)
            }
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
            Command::Ui(_) => Err(unsupported(feature::UI)),
        }
    }

    /// What a prompt queues as: a leading `/compact` is a compaction, and
    /// any other prompt keeps the session's mode and workflow of now.
    fn prompt_work(&self, input: PromptInput) -> Result<QueuedWork, ApiError> {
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
    /// queues behind what the agent holds and the steers before it, ahead of the
    /// rest, and the run in flight takes it whatever its mode. It never cuts a run.
    fn enqueue(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        work: QueuedWork,
        steer: bool,
        is_frontends: bool,
    ) -> Result<CommandAck, ApiError> {
        let id = QueueItemId(key.0.clone());
        if self.knows_item(&id) {
            return Ok(CommandAck::Queued { item: id });
        }
        let item = QueueItem {
            id: id.clone(),
            by: Some(by.clone()),
            work,
            steer,
        };
        if self.input_ended || self.runtime().is_none() {
            if is_frontends {
                self.recorder.refuse(&item);
            }
            return Err(ended(&self.session));
        }
        if let QueuedWork::Prompt { input, .. } = &item.work
            && self.log.has_returned(by)
            && let Some(draft) = self.recorder.sent_again(&input.text)
        {
            self.log.publish(None, None, draft.told());
        }
        let mut items = self.log.view.queue.clone();
        let at = if steer {
            let is_ahead = |queued: &&QueueItem| queued.steer || self.holds(&queued.id);
            items.iter().take_while(is_ahead).count()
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

    /// Drops `item` if the agent does not hold it yet. It never cuts a run: one
    /// the run in flight has is refused, since the run reads it unless it is cut
    /// first. One it took and did not land then drops for `reason` instead of
    /// queueing again.
    fn unqueue(
        &mut self,
        item: QueueItemId,
        reason: DropReason,
        by: &SubscriptionId,
    ) -> Result<(), ApiError> {
        self.steering.withdraw();
        let is_taken = self.steering.cancel(&item, reason.clone()) || self.holds(&item);
        let unqueued = if is_taken {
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

    /// `All` stops the work in flight and drops every queued item. With no run open it
    /// stops the one a result is about to start as well, which has no name yet. No run
    /// holds a side question or a command of the user, so those go on.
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
                if !self.root_running() {
                    self.drop_due();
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

    /// A client that came back after a restart was not told what others had waiting, so that
    /// stays behind its draft. Any other says what is left of all it saw in the box.
    fn set_draft(
        &mut self,
        text: String,
        writers: Option<DraftWriters>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        let is_all = !self.log.has_returned(by) || text == self.log.view.draft;
        let whole = if is_all {
            self.recorder.let_go_of_held();
            None
        } else {
            let draft = Draft::said(text.clone(), writers.as_ref());
            self.recorder.hold_behind(draft)
        };
        let draft = whole.map_or(SessionEvent::Draft { text, writers }, Draft::told);
        self.set(draft, by)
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
        self.place = Place::at(&cwd);
        let set = self.set(SessionEvent::Cwd { cwd }, by);
        self.place.tell(&mut self.log);
        set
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
        self.takes_changes()?;
        self.recorder.client_set();
        let shown = shown && path.is_some();
        self.set(SessionEvent::PlanFile { path, shown }, by)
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
        if part.is_none() {
            self.recorder.mark_forgotten(&call.0);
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
        match change {
            ConfigChange::Model { model: spec } => {
                let switched = model.ok_or_else(|| internal(&UNRESOLVED_MODEL))?;
                // Or it would come back by itself on a later switch, at its price.
                defaults.fast &= switched.may_have_fast() || spec == config.model;
                runtime
                    .switch_model(switched)
                    .map_err(|_| ended(&self.session))?;
                defaults.thinking = self.level_on(&config.model, &spec);
                config.thinking = defaults.thinking.map(|thinking| thinking.to_string());
                config.fast = defaults.fast;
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
                defaults.thinking = picked.or_else(|| self.configured.thinking_for(&config.model));
                config.thinking = defaults.thinking.map(|thinking| thinking.to_string());
                config.thinking_picked = is_picked;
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
        }
        runtime.set_chat_opts(chat_options(&defaults));
        self.defaults = defaults;
        self.is_thinking_picked = is_picked;
        self.recorder.client_set();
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
        let cwd = self.cwd.clone();
        self.shells
            .start(id, command, hide_from_model, cwd, by, &mut self.log)
    }

    /// The ack comes before any provider answered.
    fn read_quota(&mut self, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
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
        if let Some(providers) = self.quotas.read(asked, by) {
            self.log
                .publish(None, Some(by.clone()), SessionEvent::Quota { providers });
        }
        Ok(CommandAck::Accepted)
    }

    /// The thinking level of the session once it goes from the model `from` to `to`: what
    /// the config asks for there, unless somebody picked one. A config that names no level
    /// for either of the two moves none, or a session stored before anybody could pick one
    /// would lose its own.
    fn level_on(&self, from: &str, to: &str) -> Option<StoredThinking> {
        let is_named = |spec| model_thinking_default(spec).is_some();
        let follows = from != to && !self.is_thinking_picked && (is_named(from) || is_named(to));
        let configured = follows.then(|| self.configured.thinking_for(to)).flatten();
        configured.or(self.defaults.thinking)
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
        self.defaults.thinking = self.level_on(&config.model, &kept);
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
            .map(|committed| Message::clone(&committed.message))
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

    /// The waiter, unless the router settled it.
    fn admit(&self, waiter: Waiter) -> Option<Admitted> {
        let attended = attended(&self.log, &waiter);
        let waiter = self.router.admit(attended, waiter)?;
        Some(Admitted { waiter, attended })
    }

    /// Tells the clients of an ask, and plugins too if none of them shows it.
    fn raise(
        &mut self,
        origin: Option<Origin>,
        call: Option<ToolCallId>,
        admitted: Admitted,
        ask: Ask,
    ) {
        let Admitted { waiter, attended } = admitted;
        let id = AskId(mint());
        self.router
            .park(id.clone(), origin.clone(), call, waiter, attended);
        let raised = SessionEvent::Ask {
            id: id.clone(),
            ask,
        };
        self.log.publish(origin, None, raised);
        if !attended {
            self.announce_pending(&id);
        }
    }

    fn ask_permission(&mut self, request: PermissionRequest, subagent: Option<&SubagentInfo>) {
        let origin = self.asker(subagent);
        let Some(admitted) = self
            .router
            .permission_waiter(&request.id, subagent)
            .and_then(|waiter| self.admit(waiter))
        else {
            return;
        };
        let call = ToolCallId(request.id);
        let raw_input = self
            .log
            .view
            .thread(origin.as_ref())
            .and_then(|thread| thread.calls.get(&call))
            .and_then(|state| state.call.raw_input.as_deref().cloned())
            .unwrap_or_default();
        let ask = Ask::Permission(Box::new(PermissionAsk {
            tool_call: call.clone(),
            tool: request.tool,
            raw_input,
            scopes: request.scopes,
            reason: request.reason,
            project_answers: self.project_answers.clone(),
        }));
        self.raise(origin, Some(call), admitted, ask);
    }

    /// The run of `subagent`, or the one of the session, waits for its user to sign
    /// in again. With no client attached that shows a login it fails instead.
    fn ask_login(&mut self, subagent: Option<&SubagentInfo>) {
        let origin = self.asker(subagent);
        let waiter = self.router.login_waiter(subagent);
        let admitted = waiter.and_then(|waiter| self.admit(waiter));
        if let Some(admitted) = admitted {
            let provider = self.provider_of(origin.as_ref());
            self.raise(origin, None, admitted, Ask::Auth { provider });
        }
    }

    /// The provider that `origin` runs on, or the session. Every model is named
    /// `provider/model`.
    fn provider_of(&self, origin: Option<&Origin>) -> String {
        let view = &self.log.view;
        let of_subagent =
            origin.and_then(|origin| view.subagents.get(&origin.child)?.model.as_ref());
        let of_session = view.config.as_ref().map(|config| &config.model);
        let model = of_subagent.or(of_session).map_or("", String::as_str);
        let (provider, _) = model.split_once('/').unwrap_or((model, ""));
        provider.to_owned()
    }

    /// The subagent that asks, `None` for the session itself.
    fn asker(&self, subagent: Option<&SubagentInfo>) -> Option<Origin> {
        let call = &subagent?.parent_tool_use_id;
        self.projection.origin(call).cloned()
    }

    fn on_question(&mut self, raised: RaisedQuestion) {
        let RaisedQuestion {
            questions,
            call,
            scope,
            reply,
        } = raised;
        // Its call was cancelled before the question got here.
        if reply.is_closed() {
            return;
        }
        let waiter = Waiter::Question { reply, scope };
        if let Some(admitted) = self.admit(waiter) {
            let ask = Ask::Question {
                questions,
                tool_call: call.clone(),
            };
            self.raise(None, call, admitted, ask);
        }
    }
}

/// Whether a client that shows the ask is attached (decision 5).
fn attended(log: &EventLog, waiter: &Waiter) -> bool {
    let mut clients = log.clients().iter();
    clients.any(|client| waiter.is_shown_by(&client.subscriber.asks))
}

/// What a client can type.
fn offered(commands: &SessionCommands, ui: Option<&Windows>) -> Vec<CommandInfo> {
    let hosted = commands.list().0;
    match ui {
        Some(ui) => ui.beside(hosted),
        None => hosted,
    }
}

async fn plugins_heard(ui: Option<&mut Windows>) {
    match ui {
        Some(ui) => ui.heard().await,
        None => pending().await,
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

/// Where plugins read a prompt came from: the frontend that sent it. An
/// item whose sender left reads as headless, since nobody is there. One of a plugin
/// comes from a TUI if the session has one, as that is where the user sees it.
fn source(log: &EventLog, by: Option<&SubscriptionId>) -> InputSource {
    let is_tui = |client: &&Client| client.subscriber.client.kind == ClientKind::Tui;
    let client = by.and_then(|by| match by.is_plugins() {
        true => log.clients().iter().find(is_tui),
        false => log.client(by),
    });
    match client.map(|client| &client.subscriber.client.kind) {
        Some(ClientKind::Tui) => InputSource::Tui,
        Some(ClientKind::Acp) => InputSource::Acp,
        Some(ClientKind::Print | ClientKind::Sdk) | None => InputSource::Headless,
    }
}

/// By the rows of the session file, which have a turn by the time the log tells of it.
fn tell_spend(recorder: &Recorder, log: &mut EventLog) {
    let Some(stored) = recorder.session() else {
        return;
    };
    let models = projection::spent_by_model(&stored);
    if models != log.view.spend {
        log.publish(None, None, SessionEvent::Spend { models });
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

/// A prompt as its run takes it: its message joins the history under its item, so clients
/// find it by the key they sent, after a reopen too.
fn batched((item, input): (QueueItemId, AgentInput)) -> headless::Queued {
    headless::Queued {
        text: input.message.clone(),
        input,
        key: Some(item.0),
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
    use maki_protocol::{AskKinds, ClientInfo, Seq, Sequenced, Subscriber, ToolPart};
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
        };
        assert_eq!(dispatch.opened_by(&event, root_running), opens);
    }

    /// A handler that goes by it must not take the TUI for `-p`.
    #[test_case(Some(ClientKind::Tui), InputSource::Tui ; "in_front_of_a_tui")]
    #[test_case(Some(ClientKind::Sdk), InputSource::Headless ; "in_front_of_an_sdk")]
    #[test_case(None, InputSource::Headless ; "in_front_of_nobody")]
    fn a_prompt_of_a_plugin_comes_from_the_tui(kind: Option<ClientKind>, expected: InputSource) {
        let mut log = EventLog::new(&HostSettings::default(), unbounded_channel().0);
        let _streams: Vec<_> = kind
            .into_iter()
            .map(|kind| {
                let client = ClientInfo {
                    name: SENDER.into(),
                    version: SENDER.into(),
                    kind,
                };
                let asks = AskKinds::default();
                log.attach(Subscriber { asks, client }, None, None)
            })
            .collect();
        let by = SubscriptionId::plugins();
        assert_eq!(source(&log, Some(&by)), expected);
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
