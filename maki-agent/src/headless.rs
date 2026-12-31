#![expect(
    clippy::disallowed_methods,
    reason = "runs on a tokio worker, which has a parker of its own"
)]
use std::future::{self, Future};
use std::iter;
use std::mem;
use std::panic;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use maki_config::{ModelPolicy, ProjectConfig, SessionDefaults};
use maki_providers::model::Model;
use maki_providers::provider::{self, BoxFuture, Provider};
use maki_providers::{ContextGauge, Message, RequestOptions, Timeouts};
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::usage::UsageLog;
use maki_storage::{blocking, eprintln};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinError;
use tokio::time::{sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;
use tracing::{error, warn};

use crate::agent::{self, AgentHooks, CompactTrigger, HostPrompt, RunContext, RunContextBuilder};
use crate::cancel::{CancelMap, CancelToken, CancelTrigger};
use crate::permissions::{PermissionManager, PluginRuleStore};
use crate::prompt::ResolvedPrompts;
use crate::session::{Resumed, SessionTrack, SessionTurn};
use crate::template;
use crate::tools::{
    BackgroundFor, FileAccess, LocalTools, RequestTools, ToolAudience, ToolRegistry,
};
use crate::types::EventSender;
use crate::{
    Agent, AgentConfig, AgentError, AgentEvent, AgentInput, AgentMode, AgentParams, AgentRunParams,
    AgentSeed, CompactRequest, DoneReason, EarlierInput, EventStreamGuard, History, ImageSource,
    InputId, InputSource, InterruptSource, McpHandle, McpSession, ModelSlot, PermissionsConfig,
    RunLedger, RunOrigin, RunTotals, SessionEvents, SessionMailbox, SessionSpend, SharedMessages,
    ToolDeferral, ToolOutputLines, event_stream,
};

const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const UNREPORTED_HEAD: &str = "background task result(s) never reached the model before";
const UNREPORTED_TAIL: &str = "Tasks still running are stopped, and resuming this session \
     tells the model their results are lost.";
const LAPSED_CAUSE: &str = "--background-timeout ran out";
const STOPPED_CAUSE: &str = "the session stopped";
const FAILED_CAUSE: &str = "the last run failed";
/// How the notice of a switch that left the session on its model starts.
pub const SWITCH_FAILED: &str = "Could not switch to";
const CONNECTING: &str = "the session is still connecting to its model";

/// What a session does with tool calls that move off their turn.
#[derive(Clone, Debug)]
pub enum BackgroundMode {
    /// No seed is published, so nothing can move and every call blocks.
    Blocking,
    /// Results ride the next prompt. Closing the session stops the work.
    Detached,
    /// Like [`Self::Detached`], for a host that starts the runs its results wake
    /// and those of the compactions plugins ask for. The session runs one only
    /// if it is still queued as the input ends.
    Hosted,
    /// Like [`Self::Detached`], and once the input ends the session stays up
    /// to this long, running a turn for each result that wakes it.
    KeepAlive(Duration),
}

impl BackgroundMode {
    fn seeded(&self) -> bool {
        !matches!(self, Self::Blocking)
    }
}

/// Registered before the first run, so the receipts a stored session left
/// unsettled come back as lost notices that run reads.
fn open_mailbox(resumed: &Resumed) -> SessionMailbox {
    let mailbox = SessionMailbox::register(resumed.id.id());
    if let Some(session) = &resumed.session {
        mailbox.restore_lost(&session.meta.pending_background, &resumed.history);
    }
    mailbox
}

/// The registry holds the seed weakly, so the caller keeps it for the
/// session's life. Without one no call can move.
fn publish_seed(
    mailbox: &SessionMailbox,
    background: &BackgroundMode,
    seed: impl FnOnce() -> AgentSeed,
) -> Option<Arc<AgentSeed>> {
    background.seeded().then(|| mailbox.publish_seed(seed()))
}

/// Background work reads the chat's thinking and mode from the seed, and a
/// run's input is the chat's latest word on both.
fn adopt_chat_settings(seed: Option<&AgentSeed>, input: &AgentInput) {
    if let Some(seed) = seed {
        let opts = RequestOptions {
            thinking: input.thinking,
            fast: input.fast,
            ..Default::default()
        };
        seed.set_chat_settings(opts, &input.mode);
    }
}

fn warn_unreported(unreported: usize, cause: &str) {
    warn!(unreported, cause, "background results unreported");
    if unreported > 0 {
        eprintln!("warning: {unreported} {UNREPORTED_HEAD} {cause}. {UNREPORTED_TAIL}");
    }
}

/// Holds a session open once its input ends while background work is out,
/// so each result can still wake the model. One deadline covers the whole
/// wait, so a chain of wakes cannot keep the process up for good.
struct KeepAlive {
    mailbox: SessionMailbox,
    modes: UnboundedReceiver<AgentMode>,
    /// `false` leaves them to the host while input may still come.
    takes_compactions: bool,
    /// `None` when the session ends with its input.
    wait: Option<Duration>,
    deadline: Option<Instant>,
    next: AfterInput,
}

/// What the session does once its input ends.
enum AfterInput {
    End,
    /// Wakes turns under the last run's settings.
    Wake(AgentInput),
    /// Ends, warning about what never reached the model.
    Fail,
}

impl KeepAlive {
    fn new(
        mailbox: SessionMailbox,
        background: BackgroundMode,
        modes: UnboundedReceiver<AgentMode>,
    ) -> Self {
        let wait = match background {
            BackgroundMode::KeepAlive(wait) => Some(wait),
            BackgroundMode::Blocking | BackgroundMode::Detached | BackgroundMode::Hosted => None,
        };
        Self {
            mailbox,
            modes,
            takes_compactions: !matches!(background, BackgroundMode::Hosted),
            wait,
            deadline: None,
            next: AfterInput::End,
        }
    }

    fn follow(&mut self, input: &AgentInput) {
        if self.wait.is_some() {
            self.next = AfterInput::Wake(woken_input(input));
        }
    }

    /// Nobody is left to retry a run that failed once the input ends, and a
    /// woken turn would most likely fail the same way. A later prompt arms
    /// the keep-alive again.
    fn fail(&mut self) {
        if matches!(self.next, AfterInput::Wake(_)) {
            self.next = AfterInput::Fail;
        }
    }

    /// The host switched after the last run, so a woken turn runs in the
    /// mode it switched to.
    fn follow_mode_switches(&mut self) {
        if let Some(mode) = iter::from_fn(|| self.modes.try_recv().ok()).last()
            && let AfterInput::Wake(next) = &mut self.next
        {
            next.mode = mode;
        }
    }

    /// The notices of the next wake, or `None` once nothing is out and
    /// nothing woke, or the deadline passed.
    async fn wake(&mut self) -> Option<Vec<Message>> {
        let wait = self.wait?;
        let deadline = *self.deadline.get_or_insert_with(|| Instant::now() + wait);
        let mailbox = &self.mailbox;
        // This also counts results that came in but would wake a turn
        // past the deadline: they die with the process all the same.
        let lapsed = || {
            warn_unreported(mailbox.unsettled().len(), LAPSED_CAUSE);
            None
        };
        // Lapsed first: a wake queued during the last turn is ready at once.
        // A deadline already behind us is checked against the clock, since
        // the timer only reports it after a trip through the driver.
        if Instant::now() >= deadline {
            return lapsed();
        }
        tokio::select! {
            biased;
            () = sleep_until(deadline.into()) => lapsed(),
            wake = mailbox.next_wake() => wake,
        }
    }

    /// The next woken turn, or `None` once the session may end. What still
    /// runs at a lapse dies with the process, and the session meta keeps its
    /// receipts.
    async fn next_input(&mut self) -> Option<AgentInput> {
        let mut input = match mem::replace(&mut self.next, AfterInput::End) {
            AfterInput::End => return None,
            AfterInput::Fail => {
                warn_unreported(self.mailbox.unsettled().len(), FAILED_CAUSE);
                return None;
            }
            AfterInput::Wake(input) => input,
        };
        input.preamble = self.wake().await?;
        Some(input)
    }
}

enum Next {
    Prompt(InputId, AgentInput),
    /// Prompts a host queued, answered by one run, each message under the
    /// key the host gave it.
    Batch(InputId, Batch),
    /// Started by the host, or by the session itself with `None`.
    Woken(Option<InputId>, AgentInput),
    /// A host's compaction: a `/compact` with its guidance, or a plugin's
    /// request the host queued itself. When the host names a workflow, the
    /// frame left behind carries that one instead of the last turn's.
    Compact(InputId, CompactTrigger, Option<bool>),
    /// A plugin's request, which answers no input.
    Requested(CompactRequest),
}

/// What the session does next: a run, or a rewind between two runs.
enum Step {
    Run(Box<Next>),
    Rewind(Option<String>),
}

impl Step {
    fn asked(id: InputId, input: SessionInput) -> Self {
        Self::Run(Box::new(match input {
            SessionInput::Prompt(input) => Next::Prompt(id, input),
            SessionInput::Batch(batch) => Next::Batch(id, batch),
            SessionInput::Woken(input) => Next::Woken(Some(id), input),
            SessionInput::Compact(guidance) => {
                Next::Compact(id, CompactTrigger::Manual(guidance), None)
            }
            SessionInput::Compaction { trigger, workflow } => {
                Next::Compact(id, trigger, Some(workflow))
            }
            SessionInput::Rewind { through } => return Self::Rewind(through),
        }))
    }
}

impl Next {
    /// The host input whose cancel ends this run.
    fn input(&self) -> Option<InputId> {
        match self {
            Self::Prompt(input, ..) | Self::Batch(input, _) | Self::Compact(input, ..) => {
                Some(*input)
            }
            Self::Woken(input, _) => *input,
            Self::Requested(_) => None,
        }
    }

    fn origin(&self) -> RunOrigin {
        match self {
            Self::Prompt(input, agent_input) => RunOrigin::Prompt {
                input: *input,
                text: agent_input.message.clone(),
            },
            Self::Batch(input, batch) => RunOrigin::Prompt {
                input: *input,
                text: batch.text.clone(),
            },
            Self::Woken(input, agent_input) => RunOrigin::Woken {
                input: *input,
                text: agent_input.message.clone(),
            },
            Self::Compact(_, CompactTrigger::Requested(_), _) | Self::Requested(_) => {
                RunOrigin::Requested {
                    input: self.input(),
                }
            }
            Self::Compact(input, ..) => RunOrigin::Compact { input: *input },
        }
    }

    /// Draws the prompts of a batch its host has not shown yet, as the run
    /// that takes them opens.
    fn announce(&mut self, event_tx: &EventSender) {
        if let Self::Batch(_, batch) = self {
            for (text, images) in batch.unshown.drain(..) {
                let _ = event_tx.send(AgentEvent::QueueItemConsumed { text, images });
            }
        }
    }

    /// Whether the turn still runs, on the model it had, once a switch
    /// failed. A prompt's or compaction's caller has its answer in the
    /// error. A wake has no caller and comes only once, so skipping the turn
    /// leaves its results unread.
    fn survives_failed_switch(&self) -> bool {
        matches!(self, Self::Woken(..))
    }

    fn into_work(self) -> Work {
        match self {
            Self::Compact(_, trigger, workflow) => Work::Compact(trigger, workflow),
            Self::Requested(request) => Work::Compact(CompactTrigger::Requested(request), None),
            Self::Prompt(_, input) => Work::Turn(input, None),
            Self::Woken(_, input) => Work::Turn(input, None),
            Self::Batch(_, batch) => Work::Turn(batch.input, batch.key),
        }
    }
}

/// What a run does: a compaction, under the workflow a host named if it
/// did, or a turn on its input, with the key its prompt joins under.
enum Work {
    Compact(CompactTrigger, Option<bool>),
    Turn(AgentInput, Option<String>),
}

/// Where an interactive session's turns come from.
struct Inputs {
    host: UnboundedReceiver<(InputId, SessionInput)>,
    /// `None` for a session of a frontend in this process. Its host starts every
    /// run, and leaves the mailbox open for the host that takes it over.
    keep_alive: Option<KeepAlive>,
    /// Ends the session at once, whatever is still out.
    stop: CancelToken,
}

impl Inputs {
    /// While prompts can come, results ride them and nothing wakes a turn.
    /// Once they end, the keep-alive wakes turns, in the mode the host last
    /// switched to. Every prompt carries the mode current when it was sent,
    /// so the last switch is never older than the last prompt.
    ///
    /// While prompts can come, a plugin's compaction request runs as soon as
    /// it is queued, after any input the host already sent, unless the host
    /// starts those itself ([`BackgroundMode::Hosted`]). A request queued
    /// during a run is the run's to take. One still queued when the session
    /// would end runs before it does, and once the session ends a request
    /// is refused instead of queued.
    ///
    /// The stop wins over an input that is ready in the same poll, so a
    /// stopped session never takes notices it would not deliver.
    async fn next(&mut self) -> Option<Step> {
        let stop = self.stop.clone();
        let next = async {
            let Some(keep_alive) = self.keep_alive.as_mut() else {
                return self
                    .host
                    .recv()
                    .await
                    .map(|(id, asked)| Step::asked(id, asked));
            };
            let asked = tokio::select! {
                biased;
                asked = self.host.recv() => asked.map(|(id, asked)| Step::asked(id, asked)),
                request = keep_alive.mailbox.next_compact(), if keep_alive.takes_compactions => {
                    Some(Step::Run(Box::new(Next::Requested(request))))
                }
            };
            if asked.is_some() {
                return asked;
            }
            keep_alive.follow_mode_switches();
            let next = match keep_alive.next_input().await {
                Some(woken) => Some(Next::Woken(None, woken)),
                None => keep_alive
                    .mailbox
                    .take_compact_or_close()
                    .map(Next::Requested),
            };
            next.map(|next| Step::Run(Box::new(next)))
        };
        let next = tokio::select! {
            biased;
            () = stop.cancelled() => None,
            next = next => next,
        };
        if next.is_none()
            && let Some(keep_alive) = &self.keep_alive
        {
            keep_alive.mailbox.close();
        }
        next
    }

    fn follow(&mut self, input: &AgentInput) {
        if let Some(keep_alive) = &mut self.keep_alive {
            keep_alive.follow(input);
        }
    }

    fn fail(&mut self) {
        if let Some(keep_alive) = &mut self.keep_alive {
            keep_alive.fail();
        }
    }

    /// What never reached the model dies with the process once stopped.
    fn warn_if_stopped(&self) {
        if let Some(keep_alive) = &self.keep_alive
            && self.stop.is_cancelled()
        {
            warn_unreported(keep_alive.mailbox.unsettled().len(), STOPPED_CAUSE);
        }
    }
}

/// Nobody prompted this turn: the notices it is woken with are all it says.
fn woken_input(like: &AgentInput) -> AgentInput {
    AgentInput {
        message: String::new(),
        mode: like.mode.clone(),
        images: Vec::new(),
        preamble: Vec::new(),
        earlier: Vec::new(),
        thinking: like.thinking,
        fast: like.fast,
        workflow: like.workflow,
        prompt: None,
        source: like.source,
    }
}

/// What a session's models talk to, for a host that brings its own
/// providers, like a test's scripted one. Without one, each model's provider
/// is built by its slug from the process's registry.
pub trait Connector: Send + Sync {
    fn connect<'a>(
        &'a self,
        model: &'a mut Model,
        timeouts: Timeouts,
    ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>>;
}

/// Every site that reaches a provider comes through here, so each failed
/// connect is logged alike. Reporting it is the caller's: it ends the
/// session, ends the run, or becomes a notice of a run that carries on.
async fn connect(
    model: &mut Model,
    timeouts: Timeouts,
    connector: Option<&dyn Connector>,
) -> Result<Arc<dyn Provider>, AgentError> {
    let connected = match connector {
        Some(connector) => connector.connect(model, timeouts).await,
        None => provider::from_model_async(model, timeouts)
            .await
            .map(Arc::from),
    };
    connected.inspect_err(|e| error!(error = %e, model = %model.spec(), "provider error"))
}

/// What a session runs on that stays up although its model cannot be reached: a notice and
/// each run say why, until a switch connects.
fn without_model(error: &AgentError, event_tx: &EventSender) -> Arc<dyn Provider> {
    let reason = error.user_message();
    let _ = event_tx.send(AgentEvent::Notice {
        text: reason.clone(),
    });
    Arc::from(provider::unconfigured(reason))
}

fn switch_failed_notice(wanted: &Model, kept: &Model, error: &AgentError) -> String {
    format!(
        "{SWITCH_FAILED} {}, this turn stays on {}: {}",
        wanted.spec(),
        kept.spec(),
        error.user_message()
    )
}

/// One run on the event stream: it opens with `RunStarted` and ends with
/// exactly one `Done` or `Error`. The agent sends `Done` for every run that
/// returns `Ok`, and [`Self::end`] sends the `Error`, so no other code ends
/// a run.
struct RunScope {
    event_tx: EventSender,
}

impl RunScope {
    fn open(event_tx: EventSender, origin: RunOrigin) -> Self {
        let _ = event_tx.send(AgentEvent::RunStarted { origin });
        Self { event_tx }
    }

    fn end(self, (result, totals): (Result<DoneReason, AgentError>, RunTotals)) {
        if let Err(e) = result {
            error!(error = %e, "agent error");
            let _ = self.event_tx.send(AgentEvent::error(&e, totals));
        }
    }
}

/// Whether the current model has heard back from its provider's listing.
enum Listing {
    Due,
    Answered,
}

/// Runs under a turn's cancel, so a host's cancel ends this wait and that turn
/// instead of being dropped as meant for the turn before. A cancelled wait stays
/// due, so the next turn lists it. A failed listing is a warning for the user,
/// which `warn_user` delivers.
async fn await_listing(
    model: &Model,
    provider: &dyn Provider,
    cancel: &CancelToken,
    warn_user: impl FnOnce(String),
) -> Listing {
    let Ok(answer) = cancel
        .race(provider::discover_provider(model, provider))
        .await
    else {
        return Listing::Due;
    };
    if let Err(e) = answer {
        warn!(provider = %model.provider, error = %e, "failed to list models, using static fallback");
        warn_user(format!("{}: {e} (using static fallback)", model.provider));
    }
    Listing::Answered
}

/// What a session task ends with, before its MCP is torn down: the track
/// is out of the task whatever that teardown does, so it never drops on an
/// executor thread after the caller stopped looking.
#[derive(Default)]
pub struct SessionEnd {
    /// `None` when no provider connected. Drop it once the plugins heard the
    /// session end, since they read the session through it until then.
    pub track: Option<SessionTrack>,
    mcp: Option<Arc<McpHandle>>,
}

pub type SessionTask = AbortOnDropHandle<SessionEnd>;

/// What a run's system prompt and tools are rendered from.
#[derive(Clone)]
struct ContextSpec {
    vars: template::Vars,
    instructions: agent::Instructions,
    slots: Arc<ResolvedPrompts>,
    config: AgentConfig,
    registry: Arc<ToolRegistry>,
    excluded_tools: Vec<String>,
    mcp: bool,
    background: bool,
    host_prompt: HostPrompt,
}

impl ContextSpec {
    /// Takes the handle rather than a `bool`. Two flags side by side are one
    /// silent swap away from a session that describes tools it cannot call.
    fn new(config: AgentConfig, registry: Arc<ToolRegistry>, mcp: Option<&McpHandle>) -> Self {
        Self {
            vars: template::Vars::new(),
            instructions: agent::Instructions::default(),
            slots: Arc::default(),
            config,
            registry,
            excluded_tools: Vec::new(),
            mcp: mcp.is_some(),
            background: true,
            host_prompt: HostPrompt::default(),
        }
    }

    async fn render(&self, model: &Model, workflow: bool) -> RunContext {
        let excluded: Vec<&str> = self.excluded_tools.iter().map(String::as_str).collect();
        let tools = RequestTools::build_with_background(
            &self.registry,
            &self.vars,
            model,
            &self.config,
            &excluded,
            workflow,
            self.mcp,
            self.background,
        )
        .await;
        self.host_prompt.context(
            &self.vars,
            &self.instructions.text,
            &self.slots,
            model,
            tools,
        )
    }

    fn builder(self) -> RunContextBuilder {
        let spec = Arc::new(self);
        Arc::new(move |model, workflow| {
            let (spec, model) = (Arc::clone(&spec), model.clone());
            Box::pin(async move { spec.render(&model, workflow).await })
        })
    }
}

/// Names advertised to SDK clients: base tools plus what the first request
/// would put in the model's context from MCP (always-load definitions and
/// `tool_search`). Probed as [`ToolDeferral::Client`] because the native
/// array lists every deferred definition too.
fn advertised_tool_names(tools: &Value, mcp: Option<&McpSession>) -> Vec<String> {
    let mut probe = tools.clone();
    if let Some(mcp) = mcp {
        mcp.extend_tools(&mut probe, ToolDeferral::Client);
    }
    extract_tool_names(&probe)
}

/// What a session runs on, whichever host drives it.
pub struct SessionSetup {
    pub model: Model,
    /// The plugin tools and hooks the session's runs see.
    pub registry: Arc<ToolRegistry>,
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
    pub permissions_config: PermissionsConfig,
    pub timeouts: Timeouts,
    /// Sessions on the same servers share this, and the last one to end shuts them down.
    /// So whoever only talks to the servers clones the handle and not the `Arc`.
    pub mcp_handle: Option<Arc<McpHandle>>,
    /// Which MCP config files could not be read, for people.
    pub mcp_error: Option<String>,
    pub initial_wd: PathBuf,
    pub resumed: Resumed,
    pub yolo: bool,
    pub host_prompt: HostPrompt,
    /// The `always_*` knobs. `workflow` picks the tool catalog here; the rest
    /// are what a host without toggles puts on every [`AgentInput`] it sends.
    pub defaults: SessionDefaults,
    pub model_policy: Arc<ModelPolicy>,
    pub plugin_rules: Arc<PluginRuleStore>,
    pub project_config: ProjectConfig,
    /// Host-side overrides that shadow a registered tool's execution while
    /// keeping its advertised schema (e.g. the host asks a `question` itself).
    pub local_tools: LocalTools,
    /// Firing it cancels the run in flight and ends the session without
    /// waiting for background work. Inputs still queued never run.
    pub stop: CancelToken,
}

/// The low-level session `maki_server::SessionRuntime` drives: the runtime
/// turns its policy into the fields beside [`Self::setup`].
pub struct InteractiveParams {
    pub setup: SessionSetup,
    /// Tool keys, spelled as in config, left out of the session's tool set.
    pub excluded_tools: Vec<String>,
    /// Asked before every run, so plugins answer for the session as it is
    /// then.
    pub prompt_slots: PromptSlots,
    /// While input is open, results ride the next prompt, or a run the host
    /// starts with [`SessionInput::Woken`]. Only [`BackgroundMode::KeepAlive`]
    /// wakes the model on its own, and only once the input has ended.
    pub background: BackgroundMode,
    /// `None` builds providers from the process's registry.
    pub connector: Option<Arc<dyn Connector>>,
    /// What a run in flight may take at a turn boundary, out of the host's
    /// queue. `None` for a host that queues nothing behind a run.
    pub interrupts: Option<Arc<dyn InterruptSource>>,
    /// Where every round the session pays for is recorded, its subagents' and
    /// compactions' too. `None` records nothing.
    pub usage: Option<Arc<UsageLog>>,
    /// Whether a model it cannot reach as it opens ends the session with an error, for a
    /// host whose user cannot switch to another. Any other session goes on like an
    /// attached one, see [`spawn_attached`].
    pub ends_without_model: bool,
}

/// A host's way to end its session, for a host whose stop is not a signal
/// (an ACP close). Dropping it stops the session too.
pub struct SessionStop {
    trigger: CancelTrigger,
    /// The mailbox the stop closes, `None` for one the session shares.
    mailbox: Option<MakiId>,
}

impl SessionStop {
    /// The token goes in [`SessionSetup::stop`], and {parent} fires it too.
    pub fn under(parent: &CancelToken, session_id: MakiId) -> (Self, CancelToken) {
        let (trigger, token) = parent.child();
        (
            Self {
                trigger,
                mailbox: Some(session_id),
            },
            token,
        )
    }

    /// [`Self::under`] for a session whose mailbox outlives it: the next
    /// session a frontend attaches under the same id takes it on.
    pub fn sharing_mailbox(parent: &CancelToken) -> (Self, CancelToken) {
        let (trigger, token) = parent.child();
        (
            Self {
                trigger,
                mailbox: None,
            },
            token,
        )
    }

    /// Closes the mailbox before the cancel. A `request_compact` made once
    /// this returns is refused, and the session checks its stop before its
    /// queue, so no requested compaction starts after a stop.
    pub fn stop(self) {
        if let Some(mailbox) = self.mailbox.and_then(|id| SessionMailbox::open(id).ok()) {
            mailbox.close();
        }
        self.trigger.cancel();
    }
}

/// What a host asks of its session. One channel carries all of it, so it
/// runs in the order sent, and what is queued when the input ends still runs
/// unless the session is stopped.
pub enum SessionInput {
    Prompt(AgentInput),
    /// A `/compact` with the user's guidance for the summary, cancelled by
    /// [`Canceller::cancel`]. It ends in `Done` with
    /// [`DoneReason::Compact`] (an empty transcript too, untouched), `Done`
    /// with [`DoneReason::Cancelled`], or `Error`.
    Compact(Option<String>),
    /// Prompts a host took off its own queue together, so one run and one
    /// request answer them all, or one prompt a host queued under a key.
    Batch(Batch),
    /// A run nobody prompted, for the results of background work in the mailbox.
    Woken(AgentInput),
    /// A compaction a host queued, a plugin's request included, with the
    /// workflow the session was in when it was asked for: the frame it
    /// leaves behind carries the tools the next run sends.
    Compaction {
        trigger: CompactTrigger,
        workflow: bool,
    },
    /// Cuts the history back through the message whose id is `through`, to
    /// none when `None`, once every input sent before it ran. It opens no
    /// run. Send it with [`InputSender::rewind`].
    Rewind {
        through: Option<String>,
    },
}

impl From<AgentInput> for SessionInput {
    fn from(input: AgentInput) -> Self {
        Self::Prompt(input)
    }
}

/// One prompt of a [`Batch`], as its host queued it.
pub struct Queued {
    /// What the user typed, which the transcript shows.
    pub text: String,
    pub input: AgentInput,
    /// Whether the host drew it already. The run draws the rest as it takes
    /// them, with `QueueItemConsumed`.
    pub shown: bool,
    /// The id its message joins the history under, the key a host queued it
    /// under, so a client finds its prompt by the key it sent, after a
    /// reopen too.
    pub key: Option<String>,
}

/// Prompts that share one run. The last one drives it and the earlier ones
/// ride in front of it as their own user messages, so each keeps its images
/// and `agent.user_message` judges every one. They share one mode, workflow
/// and source by construction (see [`batch_key`]), so only the preferences
/// (thinking, fast) come from the last, the user's most recent intent.
pub struct Batch {
    input: AgentInput,
    /// The last prompt's text, which names the run.
    text: String,
    unshown: Vec<(String, Vec<ImageSource>)>,
    /// The last prompt's. The earlier ones carry theirs in `input.earlier`.
    key: Option<String>,
}

impl Batch {
    /// `None` when there is nothing to run.
    pub fn of(queued: Vec<Queued>) -> Option<Self> {
        let text = queued.last()?.text.clone();
        let mut unshown = Vec::new();
        let mut inputs: Vec<_> = queued
            .into_iter()
            .map(
                |Queued {
                     text,
                     input,
                     shown,
                     key,
                 }| {
                    if !shown {
                        unshown.push((text, input.images.clone()));
                    }
                    (input, key)
                },
            )
            .collect();
        let (mut input, key) = inputs.pop()?;
        input.earlier = inputs
            .into_iter()
            .map(|(input, key)| EarlierInput {
                key,
                ..EarlierInput::from(input)
            })
            .collect();
        Some(Self {
            input,
            text,
            unshown,
            key,
        })
    }
}

/// What prompts must agree on to share a run: mode, workflow and source.
pub type BatchKey = (AgentMode, bool, InputSource);

/// The prompts {input} may share a run with, or `None` when it runs alone:
/// the agent resolves one MCP prompt per run. `mode` is a permission
/// boundary and `workflow` picks the tool catalog, so a prompt queued under
/// either may not run under another one. Plugins read the run's `source`.
///
/// Destructured on purpose: a new `AgentInput` field then has to be
/// classified here instead of silently merging across.
pub fn batch_key(input: &AgentInput) -> Option<BatchKey> {
    let AgentInput {
        mode,
        workflow,
        prompt,
        message: _,
        images: _,
        preamble: _,
        earlier: _,
        thinking: _,
        fast: _,
        source,
    } = input;
    prompt.is_none().then(|| (mode.clone(), *workflow, *source))
}

#[derive(Debug, Error)]
#[error("the session no longer takes input")]
pub struct SessionClosed;

/// Numbers each input it sends, so a cancel can name what it covers.
pub struct InputSender {
    /// `None` once [`Self::end`] ended the input.
    tx: Option<UnboundedSender<(InputId, SessionInput)>>,
    issued: Arc<AtomicU64>,
    /// The [`Canceller`]'s line.
    cancel: Arc<watch::Sender<InputId>>,
}

impl InputSender {
    /// The id the run that answers the input names in its `RunOrigin`. Ids
    /// start at 1. Dropping the sender ends the input.
    pub fn send(&self, input: impl Into<SessionInput>) -> Result<InputId, SessionClosed> {
        let tx = self.tx.as_ref().ok_or(SessionClosed)?;
        let id = self.issued.fetch_add(1, Ordering::SeqCst) + 1;
        tx.send((id, input.into()))
            .map(|()| id)
            .map_err(|_| SessionClosed)
    }

    /// [`Self::send`] under an id the host picked, for a host whose ids name
    /// its own runs. Several inputs may share one, but they never go down, so an
    /// older id gives way to the last one sent. A cancel covers only what was
    /// sent before it, so one it covered gives way to the first live one. Returns
    /// the id the input went out under.
    pub fn send_as(
        &self,
        id: InputId,
        input: impl Into<SessionInput>,
    ) -> Result<InputId, SessionClosed> {
        let tx = self.tx.as_ref().ok_or(SessionClosed)?;
        let id = id.max(self.last_sent()).max(*self.cancel.borrow());
        self.issued.fetch_max(id, Ordering::SeqCst);
        tx.send((id, input.into()))
            .map(|()| id)
            .map_err(|_| SessionClosed)
    }

    /// See [`SessionInput::Rewind`]. It answers no run, so it takes no id
    /// of its own, and a host waiting on its runs never waits on it.
    pub fn rewind(&self, through: Option<String>) -> Result<(), SessionClosed> {
        let tx = self.tx.as_ref().ok_or(SessionClosed)?;
        tx.send((self.last_sent(), SessionInput::Rewind { through }))
            .map_err(|_| SessionClosed)
    }

    /// Ends the input as dropping the sender does, for a holder that keeps
    /// it for [`Self::last_sent`]. Every later send fails.
    pub fn end(&mut self) {
        self.tx = None;
    }

    /// The id of the newest input sent, 0 before the first.
    pub fn last_sent(&self) -> InputId {
        self.issued.load(Ordering::SeqCst)
    }
}

/// Cancels are a watermark: input ids only grow, so one number says what
/// every cancel so far covers, and a late cancel never lets anything back in.
#[derive(Clone)]
pub struct Canceller {
    issued: Arc<AtomicU64>,
    cancel: Arc<watch::Sender<InputId>>,
}

impl Canceller {
    /// Cancels every input sent so far, queued or running, and the run in
    /// flight that answers no input. An input sent after it runs.
    pub fn cancel(&self) {
        self.raise(self.issued.load(Ordering::SeqCst).saturating_add(1));
    }

    /// Cancels {id} and every input named before it, queued or running, for
    /// a host that names its inputs. The session lives on and takes the
    /// next input.
    pub fn cancel_through(&self, id: InputId) {
        self.raise(id.saturating_add(1));
    }

    /// Notifies even when the line stays put, so a run that answers no input
    /// still hears a cancel made while it runs.
    fn raise(&self, first_live: InputId) {
        self.cancel
            .send_modify(|current| *current = (*current).max(first_live));
    }
}

/// The session's ends of an [`InputSender`] and its [`Canceller`].
pub struct InputReceiver {
    pub inputs: UnboundedReceiver<(InputId, SessionInput)>,
    /// The oldest input no cancel covers. It starts at 0, so a host that
    /// names its inputs from 0 has none covered before its first cancel.
    pub cancels: watch::Receiver<InputId>,
}

pub fn input_channel() -> (InputSender, Canceller, InputReceiver) {
    let (tx, inputs) = unbounded_channel();
    let (cancel, cancels) = watch::channel(0);
    let issued = Arc::new(AtomicU64::new(0));
    let cancel = Arc::new(cancel);
    (
        InputSender {
            tx: Some(tx),
            issued: Arc::clone(&issued),
            cancel: Arc::clone(&cancel),
        },
        Canceller { issued, cancel },
        InputReceiver { inputs, cancels },
    )
}

pub struct InteractiveHandle {
    pub tool_names: Vec<String>,
    pub input_tx: InputSender,
    pub answer_tx: UnboundedSender<String>,
    pub canceller: Canceller,
    pub model_tx: UnboundedSender<Model>,
    /// The session's cap on its model's context window, read as each run
    /// starts. `None` lifts it.
    pub context_cap: watch::Sender<Option<u32>>,
    /// Send through [`Self::switch_mode`], which also tells background work.
    pub mode_tx: UnboundedSender<AgentMode>,
    pub session_id: SessionRef,
    pub permissions: Arc<PermissionManager>,
    pub task: SessionTask,
    /// What the session spends in this process, background work included.
    /// Final once that work is stopped.
    pub spend: SessionSpend,
    /// Stops one subagent by the call id that opened it. Each run's end
    /// stops what is left.
    pub subagent_cancels: Arc<CancelMap<String>>,
    /// Stops one running call by its id, see [`SessionMailbox::cancel_call`].
    pub mailbox: SessionMailbox,
    /// The model and provider the session runs on as capped now, `None`
    /// until its first connect.
    pub connection: watch::Receiver<Option<Arc<ModelSlot>>>,
    /// The model the session stayed on after a switch to another failed.
    pub kept_model: watch::Receiver<String>,
    /// The session's transcript as it stands, which its host writes from.
    pub transcript: SharedMessages,
}

impl InteractiveHandle {
    /// A switch between prompts reaches background work at once, so a switch
    /// to plan mode blocks its next write, and a turn that work wakes once
    /// the input ended runs in the new mode.
    pub fn switch_mode(&self, mode: AgentMode) {
        if let Some(seed) = AgentSeed::live(self.session_id.id()) {
            seed.set_chat_settings(seed.chat_opts(), &mode);
        }
        let _ = self.mode_tx.send(mode);
    }
}

pub async fn spawn_interactive(params: InteractiveParams) -> (InteractiveHandle, SessionEvents) {
    spawn_with_vars(params, Arc::new(template::env_vars)).await
}

/// [`spawn_interactive`] on a clock and a folder a test controls.
async fn spawn_with_vars(
    params: InteractiveParams,
    read_vars: ReadVars,
) -> (InteractiveHandle, SessionEvents) {
    let InteractiveParams {
        setup: params,
        excluded_tools,
        prompt_slots,
        background,
        connector,
        interrupts,
        usage,
        ends_without_model,
    } = params;
    let spec = ContextSpec {
        host_prompt: params.host_prompt,
        background: background.seeded(),
        excluded_tools,
        ..ContextSpec::new(
            params.config.clone(),
            Arc::clone(&params.registry),
            params.mcp_handle.as_deref(),
        )
    };
    let context = LiveContext::open(spec, read_vars, prompt_slots).await;
    // Only its tools are read, and no slot names one.
    let workflow = params.defaults.workflow;
    let initial = context.spec.render(&params.model, workflow).await;

    let mcp = params
        .mcp_handle
        .as_deref()
        .map(|h| McpSession::new(h.clone(), &params.resumed.history));
    let tool_names = advertised_tool_names(initial.tools.definitions(), mcp.as_ref());

    let (guard, events) = event_stream();
    let base_tx = guard.sender(0);
    let (
        input_tx,
        canceller,
        InputReceiver {
            inputs: input_rx,
            cancels: cancel_rx,
        },
    ) = input_channel();
    let (answer_tx, answer_rx) = unbounded_channel::<String>();
    let (model_tx, model_rx) = unbounded_channel::<Model>();
    let (live, connection) = watch::channel(None);
    let (kept, kept_model) = watch::channel(params.model.spec());
    let (mode_tx, mode_rx) = unbounded_channel::<AgentMode>();
    let (context_cap_tx, context_cap) = watch::channel(
        params
            .resumed
            .session
            .as_ref()
            .and_then(|session| session.meta.context_window),
    );

    let session_ref = params.resumed.id.clone();
    let mailbox = open_mailbox(&params.resumed);

    let working_dir = params.initial_wd.to_string_lossy().into_owned();
    let mut permissions_config = params.permissions_config;
    permissions_config.yolo |= params.yolo;
    let permissions = Arc::new(PermissionManager::new(
        permissions_config,
        params.initial_wd,
        params.project_config,
        Arc::clone(&params.plugin_rules),
    ));

    let session_ref_clone = session_ref.clone();
    let task_permissions = Arc::clone(&permissions);
    let subagent_cancels = Arc::new(CancelMap::new());
    let session_subagents = Arc::clone(&subagent_cancels);
    let handle_mailbox = mailbox.clone();
    let spend = SessionSpend::recorded(params.config.max_budget_usd, usage);
    let apart = Arc::clone(&spend.apart);
    let track = SessionTrack::open(params.resumed, spend.clone(), base_tx.clone(), &working_dir);
    let transcript = Arc::clone(track.transcript());
    let task = tokio::spawn(run_session(guard, params.mcp_handle, async move {
        let mut model = params.model;
        let provider = match connect(&mut model, params.timeouts, connector.as_deref()).await {
            Ok(provider) => provider,
            // Before any run opened: the session itself fails to start.
            Err(e) if ends_without_model => {
                let _ = base_tx.send(AgentEvent::error(&e, RunTotals::default()));
                return None;
            }
            Err(e) => without_model(&e, &base_tx),
        };
        let slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
            model: model.clone(),
            provider: Arc::clone(&provider),
        }));
        let seed = publish_seed(&mailbox, &background, || {
            AgentSeed::new(
                session_ref_clone.clone(),
                Arc::clone(&slot),
                params.config.clone(),
                params.tool_output_lines,
                Arc::clone(&task_permissions),
                mcp.clone(),
                params.timeouts,
                Arc::clone(&params.model_policy),
                base_tx.clone(),
                apart,
                track.call_ids().clone(),
            )
        });
        let file_access = seed
            .as_ref()
            .map_or_else(FileAccess::fresh, |seed| Arc::clone(&seed.file_access));
        context.share_instruction_files(seed.as_deref());
        let models = Connection {
            model,
            provider,
            connector,
            switches: model_rx,
            listing: Listing::Due,
            context_cap,
            timeouts: params.timeouts,
            policy: Arc::clone(&params.model_policy),
            slot,
            live,
            kept,
            wanted: None,
        };
        models.publish();
        Driver {
            session_id: session_ref_clone,
            base_tx,
            inputs: Inputs {
                host: input_rx,
                keep_alive: Some(KeepAlive::new(mailbox.clone(), background, mode_rx)),
                stop: params.stop,
            },
            cancels: cancel_rx,
            run_ids: RunIds::Sequence(0),
            models: Box::new(models),
            keeper: Keeper::Tracked(Box::new(track)),
            context,
            seed,
            mailbox,
            mcp,
            answers: Arc::new(Mutex::new(answer_rx)),
            interrupts,
            subagent_cancels: Some(session_subagents),
            config: params.config,
            tool_output_lines: params.tool_output_lines,
            permissions: task_permissions,
            timeouts: params.timeouts,
            file_access,
            model_policy: params.model_policy,
            registry: params.registry,
            local_tools: params.local_tools,
        }
        .run()
        .await
    }));

    (
        InteractiveHandle {
            tool_names,
            input_tx,
            answer_tx,
            canceller,
            model_tx,
            context_cap: context_cap_tx,
            mode_tx,
            session_id: session_ref,
            permissions,
            task: AbortOnDropHandle::new(task),
            spend,
            subagent_cancels,
            mailbox: handle_mailbox,
            connection,
            kept_model,
            transcript,
        },
        events,
    )
}

/// Plugins' prompt slots, asked anew before every run.
pub type PromptSlots = Arc<dyn Fn() -> BoxFuture<'static, ResolvedPrompts> + Send + Sync>;

/// For a session no plugin hears of.
pub fn no_prompt_slots() -> PromptSlots {
    Arc::new(|| -> BoxFuture<'static, ResolvedPrompts> {
        Box::pin(future::ready(ResolvedPrompts::default()))
    })
}

/// A session a host runs for a frontend in its process, the TUI: the frontend
/// reads the transcript and the mailbox, while the host stores the session,
/// connects its models, queues, dispatches and cancels its runs.
pub struct AttachedParams {
    pub session_id: SessionRef,
    /// What the session starts on. It connects the model itself, and takes
    /// a switch at the next run like every hosted session.
    pub model: Model,
    /// `None` for the providers the process registered.
    pub connector: Option<Arc<dyn Connector>>,
    pub context_cap: Option<u32>,
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
    pub permissions: Arc<PermissionManager>,
    pub mcp: Option<McpHandle>,
    pub timeouts: Timeouts,
    pub model_policy: Arc<ModelPolicy>,
    /// What background work reads as the chat's thinking, fast and mode
    /// until a run or a switch says otherwise.
    pub chat: (RequestOptions, AgentMode),
    pub mailbox: SessionMailbox,
    /// Mirrored into `transcript` already, so the frontend reads it before any
    /// run.
    pub history: History,
    pub transcript: SharedMessages,
    pub gauge: ContextGauge,
    pub host_prompt: HostPrompt,
    /// See [`SessionSetup::local_tools`].
    pub local_tools: LocalTools,
    pub prompt_slots: PromptSlots,
    /// Ends the session, never a mere cancel. The session never closes the
    /// mailbox: a session attached under the same id shares it.
    pub stop: CancelToken,
    /// See [`InteractiveParams::usage`].
    pub usage: Option<Arc<UsageLog>>,
}

/// The session runs on the frontend's mailbox, and every run is named by its
/// input's id, which the host takes from the frontend. Its seed is published
/// before this returns. It connects its own model before it takes any input,
/// so a session the frontend attaches after a login runs on the new credentials. A model it cannot reach still brings it up, so
/// the frontend keeps its tab: a notice and each run then say why.
pub fn spawn_attached(
    params: AttachedParams,
    interrupts: Arc<dyn InterruptSource>,
) -> (InteractiveHandle, SessionEvents) {
    let AttachedParams {
        session_id,
        model,
        connector,
        context_cap,
        config,
        tool_output_lines,
        permissions,
        mcp,
        timeouts,
        model_policy,
        chat,
        mailbox,
        history,
        transcript,
        gauge,
        host_prompt,
        local_tools,
        prompt_slots,
        stop,
        usage,
    } = params;
    let (guard, events) = event_stream();
    let base_tx = guard.sender(0);
    let history = history.reporting_to(base_tx.clone());
    let (
        input_tx,
        canceller,
        InputReceiver {
            inputs: input_rx,
            cancels: cancel_rx,
        },
    ) = input_channel();
    let (answer_tx, answers) = unbounded_channel::<String>();
    let (model_tx, switches) = unbounded_channel::<Model>();
    let (context_cap_tx, context_caps) = watch::channel(context_cap);
    let (live, connection) = watch::channel(None);
    let (kept, kept_model) = watch::channel(model.spec());
    let subagent_cancels = Arc::new(CancelMap::new());
    let handle_cancels = Arc::clone(&subagent_cancels);
    let handle_session = session_id.clone();
    let handle_permissions = Arc::clone(&permissions);
    let handle_mailbox = mailbox.clone();
    let mcp = mcp.map(|handle| McpSession::new(handle, history.as_slice()));
    // Out here and before the connect, so a mode, thinking or fast switch
    // the host makes meanwhile reaches background work, and plan mode
    // blocks writes from the start.
    let slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
        model: model
            .capped_context(context_cap)
            .unwrap_or_else(|| model.clone()),
        provider: Arc::from(provider::unconfigured(CONNECTING.into())),
    }));
    let spend = SessionSpend::recorded(None, usage);
    let seed = AgentSeed::new(
        session_id.clone(),
        Arc::clone(&slot),
        config.clone(),
        tool_output_lines,
        Arc::clone(&permissions),
        mcp.clone(),
        timeouts,
        Arc::clone(&model_policy),
        base_tx.clone(),
        Arc::clone(&spend.apart),
        history.call_ids().clone(),
    );
    let (opts, mode) = chat;
    seed.set_chat_settings(opts, &mode);
    let seed = mailbox.publish_seed(seed);
    let runs = Arc::clone(&spend.runs);
    // The MCP servers are the host's, and outlive every session it attaches.
    let task = tokio::spawn(run_session(guard, None, async move {
        let mut model = model;
        let provider = match connect(&mut model, timeouts, connector.as_deref()).await {
            Ok(provider) => provider,
            Err(e) => without_model(&e, &base_tx),
        };
        let models = Connection {
            model,
            provider,
            connector,
            switches,
            listing: Listing::Due,
            context_cap: context_caps,
            timeouts,
            policy: Arc::clone(&model_policy),
            slot,
            live,
            kept,
            wanted: None,
        };
        models.publish();
        let registry = Arc::clone(ToolRegistry::global_arc());
        let spec = ContextSpec {
            host_prompt,
            ..ContextSpec::new(config.clone(), registry, mcp.as_deref())
        };
        let context = LiveContext::open(spec, Arc::new(template::env_vars), prompt_slots).await;
        context.share_instruction_files(Some(&seed));
        Driver {
            session_id,
            base_tx,
            inputs: Inputs {
                host: input_rx,
                keep_alive: None,
                stop,
            },
            cancels: cancel_rx,
            run_ids: RunIds::Inputs,
            models: Box::new(models),
            keeper: Keeper::Mirrored(Box::new(MirroredTranscript {
                history,
                gauge,
                workflow: false,
                runs,
            })),
            context,
            mailbox,
            mcp,
            answers: Arc::new(Mutex::new(answers)),
            interrupts: Some(interrupts),
            subagent_cancels: Some(subagent_cancels),
            config,
            tool_output_lines,
            permissions,
            timeouts,
            file_access: Arc::clone(&seed.file_access),
            model_policy,
            registry: Arc::clone(ToolRegistry::global_arc()),
            local_tools,
            seed: Some(seed),
        }
        .run()
        .await
    }));
    (
        InteractiveHandle {
            tool_names: Vec::new(),
            input_tx,
            answer_tx,
            canceller,
            model_tx,
            context_cap: context_cap_tx,
            // Nobody reads it: background work reads the mode off the seed,
            // which `InteractiveHandle::switch_mode` sets.
            mode_tx: unbounded_channel().0,
            session_id: handle_session,
            permissions: handle_permissions,
            task: AbortOnDropHandle::new(task),
            spend,
            subagent_cancels: handle_cancels,
            mailbox: handle_mailbox,
            connection,
            kept_model,
            transcript,
        },
        events,
    )
}

/// How a session names its runs on the event stream.
enum RunIds {
    /// In the order they start, from 0.
    Sequence(u64),
    /// By the input each answers, as the host named it after the frontend's
    /// own runs, so the frontend tells a run it follows from one it left.
    Inputs,
}

impl RunIds {
    fn next(&mut self, next: &Next) -> u64 {
        match self {
            Self::Sequence(count) => {
                let run_id = *count;
                *count += 1;
                run_id
            }
            Self::Inputs => next.input().unwrap_or_default(),
        }
    }
}

/// Where each run gets its model and provider: the session connects the
/// models a host switches to itself.
struct Connection {
    model: Model,
    provider: Arc<dyn Provider>,
    connector: Option<Arc<dyn Connector>>,
    switches: UnboundedReceiver<Model>,
    listing: Listing,
    /// The cap a TUI session stored holds wherever it is resumed, and a
    /// host changes it with the session's config.
    context_cap: watch::Receiver<Option<u32>>,
    timeouts: Timeouts,
    policy: Arc<ModelPolicy>,
    /// The model as capped now. Plugin work started off the seed runs on
    /// it, and a run follows it between its turns.
    slot: Arc<ArcSwap<ModelSlot>>,
    /// The same, for a host that waits for the first connect.
    live: watch::Sender<Option<Arc<ModelSlot>>>,
    /// Set again after each failed switch, so the host takes back the model
    /// it announced.
    kept: watch::Sender<String>,
    /// What a run's host switched to meanwhile, until it connected. A run that
    /// ends first leaves it to the next one.
    wanted: Option<Model>,
}

impl Connection {
    async fn for_run(
        &mut self,
        next: &Next,
        cancel: &CancelToken,
        event_tx: &EventSender,
    ) -> Result<(Arc<dyn Provider>, Model), AgentError> {
        // A failed switch is the answer to the run it was tried on, unless
        // that run carries on: then it is a notice. A plugin's compaction
        // answers nobody, so it leaves the switch to the host's next input.
        // A switch to the model already running connects it again, which is
        // how a login reaches a session that could not sign in before.
        if !matches!(next.origin(), RunOrigin::Requested { .. })
            && let Some(mut new_model) = iter::from_fn(|| self.switches.try_recv().ok())
                .filter(|candidate| self.policy.allows(&candidate.spec()))
                .last()
                .or(self.wanted.take())
        {
            match connect(&mut new_model, self.timeouts, self.connector.as_deref()).await {
                Ok(switched) => self.switch(new_model, switched),
                Err(e) if !next.survives_failed_switch() => {
                    self.take_back();
                    return Err(e);
                }
                Err(e) => self.keep(&new_model, &e, event_tx),
            }
        }
        if matches!(self.listing, Listing::Due) {
            let warn_user = |text| drop(event_tx.send(AgentEvent::Notice { text }));
            self.listing =
                await_listing(&self.model, self.provider.as_ref(), cancel, warn_user).await;
        }
        // The host or another session can discover the provider long after
        // our own listing gave up, so every turn reads the registry again.
        provider::refresh_model(&mut self.model, self.provider.as_ref());
        Ok((Arc::clone(&self.provider), self.publish()))
    }

    fn switch(&mut self, model: Model, provider: Arc<dyn Provider>) {
        self.provider = provider;
        self.model = model;
        self.listing = Listing::Due;
    }

    /// The session stays on its model, and says why.
    fn keep(&self, wanted: &Model, error: &AgentError, event_tx: &EventSender) {
        let _ = event_tx.send(AgentEvent::Notice {
            text: switch_failed_notice(wanted, &self.model, error),
        });
        self.take_back();
    }

    /// Nothing while a newer switch waits: the host announced that one, and
    /// would go on naming the old model once it connects.
    fn take_back(&self) {
        if self.switches.is_empty() {
            self.kept.send_replace(self.model.spec());
        }
    }

    /// Capped on a copy, so lifting the cap brings the model's own window
    /// back.
    fn publish(&self) -> Model {
        let model = self
            .model
            .capped_context(*self.context_cap.borrow())
            .unwrap_or_else(|| self.model.clone());
        let slot = Arc::new(ModelSlot {
            model: model.clone(),
            provider: Arc::clone(&self.provider),
        });
        self.slot.store(Arc::clone(&slot));
        self.live.send_replace(Some(slot));
        model
    }

    /// Drives `run`, connecting each model the host switches to meanwhile.
    /// The run takes it at its next turn when it can, see
    /// [`Agent::with_model_sync`], and the next run takes it in any case.
    async fn during<T>(&mut self, run: impl Future<Output = T>, event_tx: &EventSender) -> T {
        let mut run = pin!(run);
        let mut connecting = None;
        loop {
            tokio::select! {
                biased;
                done = &mut run => return done,
                (model, connected) = until_connected(&mut connecting) => {
                    connecting = None;
                    self.wanted = None;
                    match connected {
                        Ok(provider) => {
                            self.switch(model, provider);
                            provider::refresh_model(&mut self.model, self.provider.as_ref());
                            self.publish();
                        }
                        Err(e) => self.keep(&model, &e, event_tx),
                    }
                }
                Some(model) = self.switches.recv(), if connecting.is_none() => {
                    if self.policy.allows(&model.spec()) {
                        self.wanted = Some(model.clone());
                        connecting = Some(self.connecting(model));
                    }
                }
            }
        }
    }

    fn connecting(&self, mut model: Model) -> BoxFuture<'static, Connected> {
        let connector = self.connector.clone();
        let timeouts = self.timeouts;
        Box::pin(async move {
            let connected = connect(&mut model, timeouts, connector.as_deref()).await;
            (model, connected)
        })
    }
}

/// A model and whether its provider connected.
type Connected = (Model, Result<Arc<dyn Provider>, AgentError>);

async fn until_connected(connecting: &mut Option<BoxFuture<'static, Connected>>) -> Connected {
    match connecting {
        Some(connecting) => connecting.await,
        None => future::pending().await,
    }
}

/// Who keeps the transcript between runs.
enum Keeper {
    /// The session, which bills each turn and tells readers of it.
    Tracked(Box<SessionTrack>),
    Mirrored(Box<MirroredTranscript>),
}

/// A transcript whose frontend tells readers of its turns.
struct MirroredTranscript {
    history: History,
    gauge: ContextGauge,
    /// The last turn's, which a compaction's frame keeps.
    workflow: bool,
    /// What every turn's ledger passes its spend up to, so the host knows of a
    /// turn that was cut before it could say so.
    runs: Arc<RunLedger>,
}

/// One run against a [`Keeper`]'s transcript.
enum KeptTurn<'a> {
    Tracked(SessionTurn<'a>),
    Mirrored {
        history: &'a mut History,
        gauge: &'a mut ContextGauge,
        ledger: Arc<RunLedger>,
        workflow: bool,
    },
}

impl Keeper {
    fn turn(&mut self, model_spec: String, input: &AgentInput) -> KeptTurn<'_> {
        match self {
            Self::Tracked(track) => KeptTurn::Tracked(track.turn(model_spec, input)),
            Self::Mirrored(transcript) => {
                transcript.workflow = input.workflow;
                transcript.turn()
            }
        }
    }

    /// See [`History::report_under`].
    fn report_under(&mut self, run_id: u64) {
        match self {
            Self::Tracked(track) => track.report_under(run_id),
            Self::Mirrored(transcript) => transcript.history.report_under(run_id),
        }
    }

    fn turn_as_before(&mut self, model_spec: String) -> KeptTurn<'_> {
        match self {
            Self::Tracked(track) => KeptTurn::Tracked(track.turn_as_before(model_spec)),
            Self::Mirrored(transcript) => transcript.turn(),
        }
    }

    fn into_track(self) -> Option<SessionTrack> {
        match self {
            Self::Tracked(track) => Some(*track),
            Self::Mirrored(_) => None,
        }
    }

    /// See [`History::rewind`]. The model waits again for each answer the cut
    /// took from a receipt that stays, so `mailbox` gets those back. Nothing in
    /// it may answer a call that went, or the next run would take that.
    fn rewind(&mut self, through: Option<&str>, mailbox: &SessionMailbox) -> bool {
        let history = match self {
            Self::Tracked(track) => track.history(),
            Self::Mirrored(transcript) => &transcript.history,
        };
        let Some(keep) = history.kept_through(through) else {
            return false;
        };
        let before = Arc::clone(&history.snapshot().messages);
        let (kept, cut) = before.split_at(keep);
        if kept.is_empty() {
            mailbox.forget_every_call();
        } else {
            mailbox.forget_calls(cut);
        }
        mailbox.put_back(kept, cut);
        match self {
            Self::Tracked(track) => track.rewind(through),
            Self::Mirrored(transcript) => transcript.history.rewind(through, &mut transcript.gauge),
        }
    }
}

impl MirroredTranscript {
    fn turn(&mut self) -> KeptTurn<'_> {
        KeptTurn::Mirrored {
            history: &mut self.history,
            gauge: &mut self.gauge,
            ledger: RunLedger::child(&self.runs),
            workflow: self.workflow,
        }
    }
}

impl KeptTurn<'_> {
    fn ledger(&self) -> Arc<RunLedger> {
        match self {
            Self::Tracked(turn) => turn.ledger(),
            Self::Mirrored { ledger, .. } => Arc::clone(ledger),
        }
    }

    fn workflow(&self) -> bool {
        match self {
            Self::Tracked(turn) => turn.workflow(),
            Self::Mirrored { workflow, .. } => *workflow,
        }
    }

    fn run_params(
        &mut self,
        event_tx: EventSender,
        context: RunContextBuilder,
    ) -> AgentRunParams<'_> {
        match self {
            Self::Tracked(turn) => turn.run_params(event_tx, context),
            Self::Mirrored { history, gauge, .. } => AgentRunParams {
                history,
                gauge,
                event_tx,
                context,
            },
        }
    }
}

/// Reads what a prompt states of the machine, like its date.
type ReadVars = Arc<dyn Fn() -> template::Vars + Send + Sync>;

/// What each run's system prompt and tools are built from. A run and a
/// compaction both take it from [`Self::current`], so the frame a compaction
/// leaves behind is the one the next run keeps, not a near copy that costs it
/// the cache.
struct LiveContext {
    spec: ContextSpec,
    read_vars: ReadVars,
    slots: PromptSlots,
}

impl LiveContext {
    async fn open(spec: ContextSpec, read_vars: ReadVars, slots: PromptSlots) -> Self {
        let spec = ContextSpec {
            vars: read_vars(),
            ..spec
        };
        let mut context = Self {
            spec,
            read_vars,
            slots,
        };
        context.load_instructions().await;
        context
    }

    /// What a run would start with now: the date and the working directory as
    /// they are, with the instructions of that directory, and the prompt slots
    /// plugins answer for.
    async fn current(
        &mut self,
        seed: Option<&AgentSeed>,
    ) -> (RunContextBuilder, Arc<ResolvedPrompts>) {
        let old_cwd = self.cwd();
        self.spec.vars = (self.read_vars)();
        if self.cwd() != old_cwd {
            self.load_instructions().await;
            self.share_instruction_files(seed);
        }
        self.spec.slots = Arc::new((self.slots)().await);
        (self.spec.clone().builder(), Arc::clone(&self.spec.slots))
    }

    fn cwd(&self) -> String {
        self.spec.vars.apply("{cwd}").into_owned()
    }

    async fn load_instructions(&mut self) {
        let cwd = self.cwd();
        let config = self.spec.config.instructions.clone();
        self.spec.instructions = blocking(move || agent::load_instructions(&cwd, &config)).await;
    }

    /// Background sessions started off the seed read its list.
    fn share_instruction_files(&self, seed: Option<&AgentSeed>) {
        if let Some(seed) = seed {
            seed.instruction_files
                .store(Arc::clone(&self.spec.instructions.files));
        }
    }
}

/// The one loop every session runs on, whichever frontend drives it: it
/// takes the next input, opens a run for it, and ends that run exactly once.
struct Driver {
    session_id: SessionRef,
    base_tx: EventSender,
    inputs: Inputs,
    cancels: watch::Receiver<InputId>,
    run_ids: RunIds,
    models: Box<Connection>,
    keeper: Keeper,
    context: LiveContext,
    /// Held for the session's life, see [`publish_seed`].
    seed: Option<Arc<AgentSeed>>,
    mailbox: SessionMailbox,
    mcp: Option<McpSession>,
    answers: Arc<Mutex<UnboundedReceiver<String>>>,
    interrupts: Option<Arc<dyn InterruptSource>>,
    /// One map for the session when the frontend stops subagents by call
    /// id, emptied as each run ends. `None` gives every run its own.
    subagent_cancels: Option<Arc<CancelMap<String>>>,
    config: AgentConfig,
    tool_output_lines: ToolOutputLines,
    permissions: Arc<PermissionManager>,
    timeouts: Timeouts,
    file_access: Arc<FileAccess>,
    model_policy: Arc<ModelPolicy>,
    registry: Arc<ToolRegistry>,
    local_tools: LocalTools,
}

impl Driver {
    async fn run(mut self) -> Option<SessionTrack> {
        while let Some(step) = self.inputs.next().await {
            let mut next = match step {
                Step::Run(next) => *next,
                Step::Rewind(through) => {
                    if !self.keeper.rewind(through.as_deref(), &self.mailbox) {
                        let _ = self.base_tx.send(AgentEvent::RewindMissed);
                    }
                    continue;
                }
            };
            let run_id = self.run_ids.next(&next);
            let event_tx = self.base_tx.with_run_id(run_id);
            self.keeper.report_under(run_id);
            let run = RunScope::open(event_tx.clone(), next.origin());
            next.announce(&event_tx);
            let (trigger, cancel) = self.inputs.stop.child();
            let cancel_task = relay_cancel(&self.cancels, trigger, next.input());
            let ended = self.serve(next, event_tx, &cancel).await;
            cancel_task.abort();
            let _ = cancel_task.await;
            // A call id only names work inside the run that made the call,
            // so the run ending is what stops whatever still hangs off one.
            if let Some(subagents) = &self.subagent_cancels {
                subagents.cancel_all();
            }
            run.end(ended);
        }
        self.inputs.warn_if_stopped();
        self.keeper.into_track()
    }

    async fn serve(
        &mut self,
        next: Next,
        event_tx: EventSender,
        cancel: &CancelToken,
    ) -> (Result<DoneReason, AgentError>, RunTotals) {
        // MCP connects in the background, so a prompt that beats it waits
        // here instead of shipping a turn without the MCP tools. The wait
        // races the cancel: a slow server must not pin the whole session.
        if let Some(mcp) = &self.mcp {
            let _ = cancel.race(mcp.ready()).await;
        }
        let (context, slots) = self.context.current(self.seed.as_deref()).await;
        // After the awaits above: a pick can land while the run starts up,
        // and the frame and the request both name the model current now.
        let picked = self.models.for_run(&next, cancel, &event_tx).await;
        let (provider, model) = match picked {
            Ok(picked) => picked,
            Err(e) => return (Err(e), RunTotals::default()),
        };
        let (mut input, key) = match next.into_work() {
            Work::Compact(trigger, workflow) => {
                return compact_session(
                    &mut self.keeper,
                    &provider,
                    &model,
                    event_tx,
                    &context,
                    self.mcp.as_ref(),
                    cancel,
                    &self.session_id,
                    &self.config,
                    &self.registry,
                    self.timeouts,
                    &self.model_policy,
                    trigger,
                    workflow,
                    &self.mailbox,
                )
                .await;
            }
            Work::Turn(input, key) => (input, key),
        };
        // An ask holds this lock from before its request goes out until its
        // answer lands, so a free lock means nothing queued has a taker. A
        // call moved to the background can still be parked on it after its
        // run ended: then whatever is queued may be its answer, and the new
        // run must not wait for it to arrive.
        if let Ok(mut answers) = self.answers.try_lock() {
            while answers.try_recv().is_ok() {}
        }

        adopt_chat_settings(self.seed.as_deref(), &input);
        self.inputs.follow(&input);

        let subagent_cancels = self.subagent_cancels.clone().unwrap_or_default();
        // Outlives `agent` and drops at the end, so readers hear of the whole
        // turn before the next input is read.
        let mut turn = self.keeper.turn(model.spec(), &input);
        let ledger = turn.ledger();
        let instructions = &self.context.spec.instructions;
        let notices = event_tx.clone();
        let mut agent = Agent::new(
            AgentParams {
                provider: Arc::clone(&provider),
                model: model.clone(),
                config: self.config.clone(),
                tool_output_lines: self.tool_output_lines,
                permissions: Arc::clone(&self.permissions),
                session_id: Some(self.session_id.clone()),
                background_for: BackgroundFor::None,
                task_id: None,
                mailbox: Some(self.mailbox.clone()),
                timeouts: self.timeouts,
                file_access: Arc::clone(&self.file_access),
                prompt_slots: slots,
                subagent_cancels,
                ledger: Arc::clone(&ledger),
                audience: ToolAudience::MAIN,
                model_policy: Arc::clone(&self.model_policy),
            },
            turn.run_params(event_tx, context),
        )
        .with_loaded_instructions(instructions.loaded.clone(), instructions.files.clone())
        .with_cancel(cancel.clone())
        .with_registry(Arc::clone(&self.registry))
        .with_local_tools(Arc::clone(&self.local_tools))
        .with_mcp(self.mcp.clone())
        .with_user_response_rx(Arc::clone(&self.answers))
        .with_model_sync(Arc::clone(&self.models.slot))
        .with_prompt_key(key);
        if let Some(interrupts) = &self.interrupts {
            agent = agent.with_interrupt_source(Arc::clone(interrupts));
        }

        let preamble = match &input.prompt {
            Some(prompt) => McpHandle::prompt_preamble(self.mcp.as_deref(), prompt).await,
            None => Ok(Vec::new()),
        };
        let result = match preamble {
            Ok(preamble) => {
                input.preamble.extend(preamble);
                self.models.during(agent.run(input), &notices).await
            }
            Err(e) => Err(e),
        };
        drop(agent);
        if result.is_err() {
            self.inputs.fail();
        }
        (result, ledger.totals())
    }
}

/// One compaction on the session's own model and frame. [`agent::compact`]
/// sends the `Done` it ends with, a cancel's too, and then returns `Ok`, so
/// the caller only ends a run that failed. Without a {workflow} of its own
/// the frame keeps the one the last turn ran under.
#[allow(clippy::too_many_arguments)]
async fn compact_session(
    keeper: &mut Keeper,
    provider: &Arc<dyn Provider>,
    model: &Model,
    event_tx: EventSender,
    context: &RunContextBuilder,
    mcp: Option<&McpSession>,
    cancel: &CancelToken,
    session_id: &SessionRef,
    config: &AgentConfig,
    registry: &ToolRegistry,
    timeouts: Timeouts,
    model_policy: &ModelPolicy,
    trigger: CompactTrigger,
    workflow: Option<bool>,
    mailbox: &SessionMailbox,
) -> (Result<DoneReason, AgentError>, RunTotals) {
    // A cancelled lookup falls back to the session model, which `compact`
    // never asks once it sees the cancel.
    let (summarizer, summary_model) = cancel
        .race(agent::resolve_compaction_model(
            provider,
            model,
            timeouts,
            model_policy,
        ))
        .await
        .unwrap_or_else(|_| (Arc::clone(provider), model.clone()));
    let mut turn = keeper.turn_as_before(model.spec());
    let ledger = turn.ledger();
    let workflow = workflow.unwrap_or_else(|| turn.workflow());
    let run = turn.run_params(event_tx, Arc::clone(context));
    let hooks = AgentHooks {
        registry,
        session_id: Some(session_id),
        task_id: None,
        model,
        cancel,
        context_size: run.gauge.size(),
    };
    let result = agent::compact(
        &*summarizer,
        &summary_model,
        &**provider,
        run.history,
        run.gauge,
        context,
        workflow,
        mcp,
        &run.event_tx,
        &hooks,
        config,
        trigger,
        Some(mailbox),
        timeouts.retry,
        &ledger,
    )
    .await;
    (result, ledger.totals())
}

/// Fires the run's token on a cancel that covers `input`, at once for one
/// sent before the run started: the host cancelled what it had sent, queued
/// or not. A run that answers no input ends on any cancel made while it runs,
/// as esc ends it in the TUI, and never on one made before.
fn relay_cancel(
    cancel_rx: &watch::Receiver<InputId>,
    trigger: CancelTrigger,
    input: Option<InputId>,
) -> AbortOnDropHandle<()> {
    let mut cancel_rx = cancel_rx.clone();
    cancel_rx.mark_unchanged();
    // Before the run's first step, not whenever the relay task gets polled.
    if input.is_some_and(|input| *cancel_rx.borrow() > input) {
        trigger.handle().fire();
    }
    AbortOnDropHandle::new(tokio::spawn(async move {
        let fired = match input {
            Some(input) => cancel_rx
                .wait_for(|&first_live| first_live > input)
                .await
                .is_ok(),
            None => cancel_rx.changed().await.is_ok(),
        };
        if fired {
            trigger.cancel();
        }
    }))
}

/// Waits for the task of a stopped session, then tears its MCP down. A stop
/// ends the run in flight cooperatively, but an await that does not race it (an
/// MCP prompt preamble, a provider connect on a model switch) can outlast it, so
/// a task still running after {grace} is aborted. Its run's ending is lost with
/// it. What its transcript held is still in [`InteractiveHandle::transcript`].
pub async fn await_stopped(mut task: SessionTask, grace: Duration) -> Option<SessionTrack> {
    let ended = match timeout(grace, &mut task).await {
        Ok(ended) => ended,
        Err(_) => {
            warn!(?grace, "stopped session still running, aborting it");
            task.abort();
            task.await
        }
    };
    torn_down(ended).await
}

/// Tears down what a session task left once it ended. A panic in it goes on
/// unwinding.
pub async fn torn_down(ended: Result<SessionEnd, JoinError>) -> Option<SessionTrack> {
    match ended {
        Ok(end) => end.shut_down().await,
        Err(e) if e.is_panic() => panic::resume_unwind(e.into_panic()),
        Err(_) => None,
    }
}

impl SessionEnd {
    /// Gives up on a teardown that wedges. The track comes back either way.
    async fn shut_down(self) -> Option<SessionTrack> {
        if let Some(mcp) = self.mcp.and_then(Arc::into_inner) {
            let _ = timeout(SESSION_SHUTDOWN_TIMEOUT, mcp.shutdown()).await;
        }
        self.track
    }
}

/// Runs a session body and ends its event stream with it. Teardown is
/// [`await_stopped`]'s: a wedged shutdown must neither keep a consumer
/// waiting for events that can no longer come nor hold on to the track.
async fn run_session(
    guard: EventStreamGuard,
    mcp: Option<Arc<McpHandle>>,
    body: impl Future<Output = Option<SessionTrack>>,
) -> SessionEnd {
    let track = body.await;
    drop(guard);
    SessionEnd { track, mcp }
}

fn extract_tool_names(tools: &Value) -> Vec<String> {
    tools
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures::FutureExt;
    use maki_config::project::{self, TrustMode};
    use maki_config::providers::Protocol;
    use maki_providers::model::ModelTier;
    use maki_providers::model_registry;
    use maki_providers::plugin::{
        self, AuthPurpose, DeclAuthority, Hook, PluginAuth, ProviderDecl, ProviderHooks,
        Registration,
    };
    use maki_providers::provider::BoxFuture;
    use maki_providers::{
        AgentError, ContentBlock, ModelInfo, ProviderEvent, Role, StopReason, StreamResponse,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::sync::{Notify, Semaphore, oneshot};
    use tokio::task::yield_now;

    use super::*;
    use crate::agent::hook::testing::script_compact;
    use crate::agent::{CompactAnswer, CompactReason, CompactResult};
    use crate::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use crate::mcp::McpCommand;
    use crate::prompt::{PromptId, Slot, SlotEntry};
    use crate::session::StoredSession;
    use crate::tools::test_support::stub_seed;
    use crate::{BackgroundNotice, Envelope, ImageMediaType, InputSource, RunTracker, TaskEnd};

    const RUN_ID: u64 = 7;
    const TASK_ID: &str = "toolu_bg";
    const NOTICE_BODY: &str = "build finished";
    const PROMPT: &str = "start the build";
    const PLAN_PATH: &str = "/project/plan.md";
    const CWD: &str = "/project";
    const LONG_WAIT: Duration = Duration::from_secs(3600);
    const WAITS_FOR_WORK: &str = "the keep-alive must wait while a receipt is outstanding";
    const ENDS_WHEN_IDLE: &str = "nothing out and nothing woke: the session may end";
    const KEPT_FOR_META: &str = "a lapsed task stays unsettled, so the session meta keeps it";
    const STREAM_ENDED: &str = "the stream must end with the run, not with teardown";
    const SHUTDOWN_WEDGED: &str = "shutting down must send the MCP shutdown and wait for its ack";
    const TEARDOWN_AFTER_TRACK: &str =
        "MCP teardown must not start before the task hands back its track";
    const SERVERS_IN_USE: &str = "a session must not stop servers another one still runs on";
    const TRACK_RETURNED: &str = "shutting down must hand back the track";
    const PROVIDER_ERROR: &str = "provider error";
    const BODY_EVENT: &str = "the body's event must be delivered before the close";
    const STILL_WORKING: &str = "await_stopped must not return while the task still works";
    const TASK_DROPPED: &str = "await_stopped dropped a task that had work left";
    const PROMPT_ARRIVES: &str = "a sent prompt is the next input";
    const PROMPT_ANSWERED_BY_ERROR: &str = "a failed switch answers a prompt with its error";
    const NO_WAKE_WHILE_OPEN: &str = "a result must ride the next prompt while input is open";
    const WAKES_AFTER_INPUT_END: &str = "a waking result runs a turn once the input ended";
    const WOKEN_NOTICES_KEPT: &str = "a woken turn's notices must survive a failed switch";
    const RUNS_IN_CURRENT_MODE: &str = "a woken turn must run in the mode the host switched to";
    const STOP_ENDS_SESSION: &str = "a stop must end the session without another turn";
    const FAILED_RUN_ENDS_SESSION: &str = "a failed run must not be woken once the input ended";
    const STALE_CANCEL_IGNORED: &str =
        "a cancel made before a run that answers no input must not end it";
    const LIVE_CANCEL_ENDS_TURN: &str = "a cancel sent during the turn must end it";
    const SENT_INPUT_CANCELLED: &str = "a cancel must end an input sent before it, queued or not";
    const DROPPED_RELAY_FREES_CHANNEL: &str =
        "a dropped relay must not take the next turn's cancel";
    const RELAY_WAIT: Duration = Duration::from_secs(5);
    const LISTED_PROVIDER: &str = "copilot";
    const LISTED_MODEL: &str = "listed-model";
    const UNLISTED_MODEL: &str = "unlisted-model";
    const NEVER_LISTED_PROVIDER: &str = "ollama";
    const LISTED_WINDOW: u32 = 123_456;
    const LISTING_FAILED: &str = "no listing";
    const ONLY_LISTS_MODELS: &str = "only asked for its models";
    const LISTING_WAITS: &str = "a hung listing holds the turn until it is cancelled";
    const ANSWERING_SLUG: &str = "answering";
    const HANGING_SLUG: &str = "hanging";
    const FAILING_SLUG: &str = "failing";
    const CAPPED_SLUG: &str = "capped";
    const CONTEXT_CAP: u32 = 50_000;
    const PLUGIN_ORIGIN: &str = "https://example.com";
    const PLUGIN_HOST: &str = "example.com";
    const LISTED_ONCE: &str = "an answered listing must not be asked again for the same model";
    const LISTING_DUE: &str = "a switch and a cancelled wait must each list before the turn";
    const TURN_ENDS: &str = "a turn must end by itself or on a cancel";
    const SEED_PUBLISHED: &str = "a detached session publishes its seed";
    const DISCOVERY_HEALS: &str =
        "discovery that lands after a failed listing reaches the next turn";
    const COMPACTING_SLUG: &str = "compacting";
    const GUIDANCE: &str = "keep the API decisions";
    const EMPTY_COMPACT_ENDS: &str = "an empty transcript must end its compaction with no request";
    const PROMPT_AFTER_COMPACT: &str = "the prompt after a compaction must run as its own turn";
    const COMPACT_HAS_NO_INPUT: &str = "a compaction carries no agent input";
    const REWIND_OPENS_NO_RUN: &str = "a rewind is no run";
    const REWIND_THROUGH: &str = "m-kept";
    const REWIND_OUT_OF_ORDER: &str = "a rewind must take its place among the inputs sent";
    const REWIND_NOT_MISSED: &str = "a rewind to a message the history lacks must report the miss";
    const BATCH_FIRST: &str = "also run clippy";
    const BATCH_SECOND: &str = "skip the docs";
    const BATCH_THIRD: &str = "then report back";
    const BATCH_NOT_EMPTY: &str = "a batch of queued prompts runs";
    const REFUSING_SLUG: &str = "refusing";
    const AUTH_REFUSED: &str = "no credentials";
    const STREAM_CLOSES: &str = "a session whose input ended must close its stream";
    const RUN_IN_SEND_ORDER: &str =
        "prompts and compactions must end in the order sent, those queued at input end too";
    const CANCEL_ENDS_COMPACTION: &str =
        "a cancel during the listing must end the compaction once, as cancelled";
    const FAILED_COMPACT_KEEPS_WAKE: &str =
        "a failed compaction must leave the keep-alive waking the result";
    const IDLE_REQUEST_COMPACTS: &str =
        "an idle session must compact a plugin's request without a prompt";
    const EACH_RUN_ENDS_ONCE: &str = "every run must end once, under the origin it opened with";
    const OPENS_WITH_ORIGIN: &str = "every event must belong to a run that opened with its origin";
    const CANCEL_REACHES_SENT_INPUTS: &str =
        "a cancel must end every input sent before it and the run in flight, and nothing after";
    const REQUEST_OUTLIVES_INPUT: &str = "a request queued when the input ends must still run";
    const LAYER_SUMMARY: &str = "the layer's summary";
    const LAYER_PLUGIN: &str = "layer";
    const KEYLESS_SLUG: &str = "keyless";
    const UNSET_KEY_ENV: &str = "MAKI_HEADLESS_TEST_UNSET_KEY";
    const NO_TURNS: u32 = 0;
    const ONE_TURN: u32 = 1;
    const OPENED_ON: &str = "anthropic/claude-sonnet-4-20250514";
    const SWITCHED_TO: &str = "anthropic/claude-opus-4-20250514";
    const UNREACHABLE: &str = "anthropic/claude-haiku-4-5";
    const NEWER_SWITCH_STANDS: &str = "a failed switch takes back no newer one";
    const OPENED_DAY: &str = "2025-03-01";
    const NEXT_DAY: &str = "2025-03-02";
    const ANSWER: &str = "done";
    const ONLY_APPENDS: &str = "a request keeps all that went out before it";
    const LEFT_TO_THE_HOST: &str = "a hosted session starts no run by itself while input may come";
    const REQUESTED: RunOrigin = RunOrigin::Requested { input: None };
    const WOKEN: RunOrigin = RunOrigin::Woken {
        input: None,
        text: String::new(),
    };

    type Listed = BoxFuture<'static, Result<Vec<ModelInfo>, AgentError>>;

    struct ListingProvider(fn() -> Listed);

    impl Provider for ListingProvider {
        fn stream_message<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a Value,
            _event_tx: &'a UnboundedSender<ProviderEvent>,
            _opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            unreachable!("{ONLY_LISTS_MODELS}")
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            (self.0)()
        }
    }

    fn lists_window() -> Listed {
        Box::pin(ready(Ok(vec![ModelInfo {
            context_window: Some(LISTED_WINDOW),
            ..ModelInfo::id_only(LISTED_MODEL.into())
        }])))
    }

    fn fails() -> Listed {
        Box::pin(ready(Err(AgentError::Config {
            message: LISTING_FAILED.into(),
        })))
    }

    fn hangs() -> Listed {
        Box::pin(pending())
    }

    #[test_case(lists_window ; "a_listing_answers")]
    #[test_case(fails ; "a_failed_listing_is_an_answer_too")]
    #[tokio::test]
    async fn an_answered_listing_is_no_longer_due(listing: fn() -> Listed) {
        let model = Model::from_spec(&format!("{LISTED_PROVIDER}/{LISTED_MODEL}")).unwrap();
        let answer = await_listing(
            &model,
            &ListingProvider(listing),
            &CancelToken::none(),
            drop,
        )
        .await;
        assert!(matches!(answer, Listing::Answered));
    }

    #[tokio::test]
    async fn a_cancel_leaves_a_hung_listing_due() {
        let (trigger, cancel) = CancelToken::new();
        let model = Model::from_spec(&format!("{NEVER_LISTED_PROVIDER}/{UNLISTED_MODEL}")).unwrap();
        let provider = ListingProvider(hangs);
        let mut waiting = pin!(await_listing(&model, &provider, &cancel, drop));
        assert!(waiting.as_mut().now_or_never().is_none(), "{LISTING_WAITS}");
        trigger.cancel();
        assert!(matches!(waiting.await, Listing::Due));
    }

    struct CalledListing {
        called: UnboundedSender<()>,
        listing: fn() -> Listed,
    }

    impl Hook<(), Vec<ModelInfo>> for CalledListing {
        fn call(&self, (): ()) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            self.called.send(()).unwrap();
            (self.listing)()
        }
    }

    struct RefusedAuth;

    impl Hook<AuthPurpose, PluginAuth> for RefusedAuth {
        fn call(&self, _purpose: AuthPurpose) -> BoxFuture<'_, Result<PluginAuth, AgentError>> {
            Box::pin(ready(Err(AgentError::Config {
                message: AUTH_REFUSED.into(),
            })))
        }
    }

    fn register_listed(slug: &str, listing: fn() -> Listed) -> UnboundedReceiver<()> {
        register_provider(slug, listing, None, None)
    }

    /// Every request fails at its auth, before anything leaves the process.
    fn register_refusing(slug: &str) -> UnboundedReceiver<()> {
        register_provider(slug, lists_window, Some(Arc::new(RefusedAuth)), None)
    }

    /// Declares a key nobody set, so switching to it fails to connect.
    fn register_keyless(slug: &str) -> UnboundedReceiver<()> {
        register_provider(slug, lists_window, None, Some(UNSET_KEY_ENV.into()))
    }

    fn register_provider(
        slug: &str,
        listing: fn() -> Listed,
        auth: Option<Arc<dyn Hook<AuthPurpose, PluginAuth>>>,
        api_key_env: Option<String>,
    ) -> UnboundedReceiver<()> {
        let (called, calls) = unbounded_channel();
        plugin::register(
            Registration {
                decl: ProviderDecl {
                    slug: slug.into(),
                    display_name: slug.into(),
                    codec: Some(Protocol::Openai),
                    base_url: Some(PLUGIN_ORIGIN.into()),
                    net_hosts: vec![PLUGIN_HOST.into()],
                    api_key_env,
                    models: vec![
                        serde_json::from_value(serde_json::json!({
                            "prefixes": [LISTED_MODEL],
                            "tier": ModelTier::Strong,
                        }))
                        .unwrap(),
                    ],
                    ..ProviderDecl::default()
                },
                hooks: ProviderHooks {
                    auth,
                    list_models: Some(Arc::new(CalledListing { called, listing })),
                    ..ProviderHooks::default()
                },
            },
            DeclAuthority::Config,
            &[],
        )
        .unwrap();
        calls
    }

    fn plugin_model(slug: &str) -> Model {
        Model::from_spec(&format!("{slug}/{LISTED_MODEL}")).unwrap()
    }

    async fn next_done(events: &mut SessionEvents) -> DoneReason {
        loop {
            let envelope = timeout(RELAY_WAIT, events.next())
                .await
                .expect(TURN_ENDS)
                .expect(TURN_ENDS);
            if let AgentEvent::Done { reason, .. } = envelope.event {
                return reason;
            }
        }
    }

    /// A run's terminal event: `Some` with its `Done` reason, or `None` for
    /// an `Error`.
    fn ending(event: &AgentEvent) -> Option<Option<DoneReason>> {
        match event {
            AgentEvent::Done { reason, .. } => Some(Some(*reason)),
            AgentEvent::Error { .. } => Some(None),
            _ => None,
        }
    }

    async fn next_ending(events: &mut SessionEvents) -> Option<DoneReason> {
        loop {
            let envelope = timeout(RELAY_WAIT, events.next())
                .await
                .expect(TURN_ENDS)
                .expect(TURN_ENDS);
            if let Some(ended) = ending(&envelope.event) {
                return ended;
            }
        }
    }

    async fn endings_until_closed(events: &mut SessionEvents) -> Vec<Option<DoneReason>> {
        let mut endings = Vec::new();
        while let Some(envelope) = timeout(RELAY_WAIT, events.next())
            .await
            .expect(STREAM_CLOSES)
        {
            endings.extend(ending(&envelope.event));
        }
        endings
    }

    type RunEndings = Vec<(RunOrigin, Vec<Option<DoneReason>>)>;

    /// Each run in the order it opened: its origin, then every ending it sent.
    #[derive(Default)]
    struct Runs {
        tracker: RunTracker,
        runs: RunEndings,
    }

    impl Runs {
        /// Whether `envelope` ended its run.
        fn record(&mut self, envelope: &Envelope) -> bool {
            let origin = self.tracker.observe(envelope).expect(OPENS_WITH_ORIGIN);
            if matches!(envelope.event, AgentEvent::RunStarted { .. }) {
                self.runs.push((origin.clone(), Vec::new()));
            }
            let ended = ending(&envelope.event);
            let (_, endings) = self.runs.last_mut().expect(OPENS_WITH_ORIGIN);
            endings.extend(ended);
            ended.is_some()
        }

        async fn until_ending(&mut self, events: &mut SessionEvents) {
            loop {
                let envelope = timeout(RELAY_WAIT, events.next())
                    .await
                    .expect(TURN_ENDS)
                    .expect(TURN_ENDS);
                if self.record(&envelope) {
                    return;
                }
            }
        }

        async fn until_closed(mut self, events: &mut SessionEvents) -> RunEndings {
            while let Some(envelope) = timeout(RELAY_WAIT, events.next())
                .await
                .expect(STREAM_CLOSES)
            {
                self.record(&envelope);
            }
            self.runs
        }
    }

    fn prompted(input: InputId) -> RunOrigin {
        RunOrigin::Prompt {
            input,
            text: PROMPT.into(),
        }
    }

    async fn spawn_listing_session(
        tmp: &TempDir,
        model: Model,
        background: BackgroundMode,
    ) -> (InteractiveHandle, SessionEvents) {
        spawn_resumed_listing_session(tmp, model, background, None).await
    }

    /// With a cap, the session resumes from a stored one that set it.
    async fn spawn_resumed_listing_session(
        tmp: &TempDir,
        model: Model,
        background: BackgroundMode,
        context_cap: Option<u32>,
    ) -> (InteractiveHandle, SessionEvents) {
        spawn_session_on(
            tmp,
            model,
            background,
            Arc::new(ToolRegistry::new()),
            NO_TURNS,
            context_cap,
        )
        .await
    }

    /// With [`NO_TURNS`] every run ends before it would reach the provider.
    async fn spawn_session_on(
        tmp: &TempDir,
        model: Model,
        background: BackgroundMode,
        registry: Arc<ToolRegistry>,
        max_turns: u32,
        context_cap: Option<u32>,
    ) -> (InteractiveHandle, SessionEvents) {
        spawn_interactive(params_on(
            tmp,
            model,
            background,
            registry,
            max_turns,
            context_cap,
        ))
        .await
    }

    fn params_on(
        tmp: &TempDir,
        model: Model,
        background: BackgroundMode,
        registry: Arc<ToolRegistry>,
        max_turns: u32,
        context_cap: Option<u32>,
    ) -> InteractiveParams {
        let id = MakiId::generate();
        let resumed = match context_cap {
            Some(cap) => {
                let mut session = StoredSession::new("", &tmp.path().to_string_lossy());
                session.id = id;
                session.meta.context_window = Some(cap);
                Resumed::stored(SessionRef::from(id), session)
            }
            None => Resumed::empty(SessionRef::from(id)),
        };
        InteractiveParams {
            setup: SessionSetup {
                model,
                registry,
                config: AgentConfig {
                    max_turns: Some(max_turns),
                    ..AgentConfig::default()
                },
                tool_output_lines: ToolOutputLines::default(),
                permissions_config: PermissionsConfig::default(),
                timeouts: Timeouts::default(),
                mcp_handle: None,
                mcp_error: None,
                initial_wd: tmp.path().to_path_buf(),
                resumed,
                yolo: false,
                host_prompt: HostPrompt::default(),
                defaults: SessionDefaults::default(),
                model_policy: Arc::default(),
                plugin_rules: Arc::default(),
                project_config: project::resolve_noninteractive(tmp.path(), TrustMode::Session)
                    .project_config,
                local_tools: LocalTools::default(),
                stop: CancelToken::none(),
            },
            excluded_tools: Vec::new(),
            prompt_slots: no_prompt_slots(),
            background,
            connector: None,
            interrupts: None,
            usage: None,
            ends_without_model: true,
        }
    }

    struct Sent {
        model: String,
        system: String,
        messages: Vec<Message>,
    }

    /// Answers every request alike once [`Self::answers`] lets it, and connects
    /// the models a session switches to once [`Self::connects`] does, all but
    /// [`UNREACHABLE`].
    #[derive(Clone)]
    struct GatedModel {
        sent: UnboundedSender<Sent>,
        answers: Arc<Semaphore>,
        connecting: UnboundedSender<String>,
        connects: Arc<Semaphore>,
    }

    impl GatedModel {
        fn new() -> (Self, UnboundedReceiver<Sent>, UnboundedReceiver<String>) {
            let (sent, requests) = unbounded_channel();
            let (connecting, connects) = unbounded_channel();
            let model = Self {
                sent,
                answers: Arc::new(Semaphore::new(0)),
                connecting,
                connects: Arc::new(Semaphore::new(0)),
            };
            (model, requests, connects)
        }
    }

    impl Provider for GatedModel {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            _tools: &'a Value,
            _event_tx: &'a UnboundedSender<ProviderEvent>,
            _opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let sent = Sent {
                    model: model.spec(),
                    system: system.into(),
                    messages: messages.to_vec(),
                };
                self.sent.send(sent).unwrap();
                self.answers.acquire().await.unwrap().forget();
                Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: ANSWER.into(),
                        }],
                        ..Default::default()
                    },
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(ready(Ok(Vec::new())))
        }
    }

    impl Connector for GatedModel {
        fn connect<'a>(
            &'a self,
            model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            let provider: Arc<dyn Provider> = Arc::new(self.clone());
            Box::pin(async move {
                if model.spec() != OPENED_ON {
                    self.connecting.send(model.spec()).unwrap();
                    self.connects.acquire().await.unwrap().forget();
                }
                if model.spec() == UNREACHABLE {
                    return Err(AgentError::Config {
                        message: UNREACHABLE.into(),
                    });
                }
                Ok(provider)
            })
        }
    }

    fn gated_params(tmp: &TempDir, model: &GatedModel) -> InteractiveParams {
        InteractiveParams {
            connector: Some(Arc::new(model.clone())),
            ..params_on(
                tmp,
                Model::from_spec(OPENED_ON).unwrap(),
                BackgroundMode::Blocking,
                Arc::new(ToolRegistry::new()),
                ONE_TURN,
                None,
            )
        }
    }

    async fn next_of<T>(heard: &mut UnboundedReceiver<T>) -> T {
        timeout(RELAY_WAIT, heard.recv())
            .await
            .expect(TURN_ENDS)
            .expect(TURN_ENDS)
    }

    /// A host's session can live for days. The date it opened with stays in its
    /// prompt, or every cached request before it would go.
    #[tokio::test]
    async fn a_session_that_lives_past_midnight_tells_the_new_date() {
        let tmp = TempDir::new().unwrap();
        let (model, mut requests, _) = GatedModel::new();
        model.answers.add_permits(2);
        let day = Arc::new(ArcSwap::from_pointee(OPENED_DAY));
        let clock = Arc::clone(&day);
        let read_vars: ReadVars = Arc::new(move || {
            template::Vars::new()
                .set("{cwd}", CWD)
                .set("{date}", **clock.load())
        });
        let (handle, mut events) = spawn_with_vars(gated_params(&tmp, &model), read_vars).await;

        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        next_done(&mut events).await;
        day.store(Arc::new(NEXT_DAY));
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        next_done(&mut events).await;

        let (first, second) = (next_of(&mut requests).await, next_of(&mut requests).await);
        assert_eq!(first.system, second.system, "{ONLY_APPENDS}");
        assert!(
            second.messages.starts_with(&first.messages),
            "{ONLY_APPENDS}"
        );
        let told: Vec<_> = second
            .messages
            .iter()
            .filter(|message| message.is_context_update())
            .filter_map(Message::first_text_content)
            .collect();
        assert!(
            matches!(told[..], [update] if update.contains(NEXT_DAY)),
            "{told:?}"
        );
    }

    /// Its model is not reached as it opens.
    async fn spawn_unreachable(
        tmp: &TempDir,
        model: &GatedModel,
        ends_without_model: bool,
    ) -> (InteractiveHandle, SessionEvents) {
        let mut params = gated_params(tmp, model);
        params.setup.model = Model::from_spec(UNREACHABLE).unwrap();
        params.ends_without_model = ends_without_model;
        model.connects.add_permits(1);
        spawn_interactive(params).await
    }

    #[tokio::test]
    async fn a_session_goes_on_without_its_model_until_a_switch_connects() {
        let tmp = TempDir::new().unwrap();
        let (model, mut requests, _connecting) = GatedModel::new();
        let (handle, mut events) = spawn_unreachable(&tmp, &model, false).await;

        let notice = loop {
            let told = timeout(RELAY_WAIT, events.next()).await.expect(TURN_ENDS);
            if let AgentEvent::Notice { text } = told.expect(TURN_ENDS).event {
                break text;
            }
        };
        assert!(notice.contains(UNREACHABLE), "{notice}");
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        assert_eq!(next_ending(&mut events).await, None);

        model.connects.add_permits(1);
        model.answers.add_permits(1);
        let switch = Model::from_spec(SWITCHED_TO).unwrap();
        handle.model_tx.send(switch).unwrap();
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        next_done(&mut events).await;
        assert_eq!(next_of(&mut requests).await.model, SWITCHED_TO);
    }

    /// Nobody could switch in `-p`, and a script waits for the exit.
    #[tokio::test]
    async fn a_session_told_to_ends_without_its_model() {
        let tmp = TempDir::new().unwrap();
        let (model, _requests, _connecting) = GatedModel::new();
        let (_handle, mut events) = spawn_unreachable(&tmp, &model, true).await;
        assert_eq!(endings_until_closed(&mut events).await, [None]);
    }

    /// The host announced the switch already, so it must not get lost with the
    /// run that ended first.
    #[tokio::test]
    async fn a_switch_that_connects_after_its_run_counts_for_the_next() {
        let tmp = TempDir::new().unwrap();
        let (model, mut requests, mut connecting) = GatedModel::new();
        let (handle, mut events) = spawn_interactive(gated_params(&tmp, &model)).await;

        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        assert_eq!(next_of(&mut requests).await.model, OPENED_ON);
        handle
            .model_tx
            .send(Model::from_spec(SWITCHED_TO).unwrap())
            .unwrap();
        assert_eq!(next_of(&mut connecting).await, SWITCHED_TO);
        model.answers.add_permits(2);
        next_done(&mut events).await;
        model.connects.add_permits(1);

        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        next_done(&mut events).await;
        assert_eq!(next_of(&mut requests).await.model, SWITCHED_TO);
    }

    /// The host names the last model it was asked for. Taken back for an older
    /// one, it would name the wrong model from then on.
    #[tokio::test]
    async fn a_failed_switch_takes_back_no_newer_one() {
        let tmp = TempDir::new().unwrap();
        let (model, mut requests, mut connecting) = GatedModel::new();
        let (handle, _events) = spawn_interactive(gated_params(&tmp, &model)).await;
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        next_of(&mut requests).await;

        for spec in [UNREACHABLE, SWITCHED_TO] {
            let switch = Model::from_spec(spec).unwrap();
            handle.model_tx.send(switch).unwrap();
        }
        assert_eq!(next_of(&mut connecting).await, UNREACHABLE);
        model.connects.add_permits(1);
        assert_eq!(next_of(&mut connecting).await, SWITCHED_TO);

        assert!(
            !handle.kept_model.has_changed().unwrap(),
            "{NEWER_SWITCH_STANDS}"
        );
    }

    #[tokio::test]
    async fn a_session_lists_per_model_and_a_cancel_ends_the_wait() {
        plugin::begin_load();
        let answered = register_listed(ANSWERING_SLUG, lists_window);
        let mut hung = register_listed(HANGING_SLUG, hangs);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) =
            spawn_listing_session(&tmp, plugin_model(ANSWERING_SLUG), BackgroundMode::Blocking)
                .await;

        for _ in 0..2 {
            handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
            next_done(&mut events).await;
        }
        assert_eq!(answered.len(), 1, "{LISTED_ONCE}");

        handle.model_tx.send(plugin_model(HANGING_SLUG)).unwrap();
        for _ in 0..2 {
            handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
            timeout(RELAY_WAIT, hung.recv())
                .await
                .expect(LISTING_DUE)
                .unwrap();
            handle.canceller.cancel();
            next_done(&mut events).await;
        }
    }

    /// #1264: ACP's own discovery often lands seconds after the session's
    /// listing gave up. The next turn must pick it up instead of keeping the
    /// fallback window for good.
    #[tokio::test]
    async fn a_failed_listing_heals_when_discovery_lands() {
        plugin::begin_load();
        let listed = register_listed(FAILING_SLUG, fails);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) =
            spawn_listing_session(&tmp, plugin_model(FAILING_SLUG), BackgroundMode::Detached).await;
        let slot_window = || {
            AgentSeed::live(handle.session_id.id())
                .expect(SEED_PUBLISHED)
                .model_slot
                .load()
                .model
                .context_window
        };

        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        next_done(&mut events).await;
        assert_ne!(slot_window(), LISTED_WINDOW);

        model_registry::set_known_models(
            FAILING_SLUG,
            vec![ModelInfo {
                context_window: Some(LISTED_WINDOW),
                ..ModelInfo::id_only(LISTED_MODEL.into())
            }],
        );
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        next_done(&mut events).await;
        assert_eq!(slot_window(), LISTED_WINDOW, "{DISCOVERY_HEALS}");
        assert_eq!(listed.len(), 1, "{LISTED_ONCE}");
    }

    /// The cap rides on the stored session, and every turn's refresh from
    /// the registry would drop it if the loop did not put it back.
    #[tokio::test]
    async fn a_resumed_session_keeps_its_context_window_cap() {
        plugin::begin_load();
        let _listed = register_listed(CAPPED_SLUG, lists_window);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) = spawn_resumed_listing_session(
            &tmp,
            plugin_model(CAPPED_SLUG),
            BackgroundMode::Detached,
            Some(CONTEXT_CAP),
        )
        .await;
        for _ in 0..2 {
            handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
            next_done(&mut events).await;
            let slot = AgentSeed::live(handle.session_id.id())
                .expect(SEED_PUBLISHED)
                .model_slot
                .load_full();
            assert_eq!(slot.model.context_window, CONTEXT_CAP);
        }
    }

    /// A summary request would go to the plugin's host and end in an `Error`,
    /// so a `Done` here means none went out.
    #[tokio::test]
    async fn compacting_an_empty_session_ends_at_once_and_the_next_prompt_runs() {
        plugin::begin_load();
        let _listed = register_listed(COMPACTING_SLUG, lists_window);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) = spawn_listing_session(
            &tmp,
            plugin_model(COMPACTING_SLUG),
            BackgroundMode::Blocking,
        )
        .await;

        handle
            .input_tx
            .send(SessionInput::Compact(Some(GUIDANCE.into())))
            .unwrap();
        assert_eq!(
            next_done(&mut events).await,
            DoneReason::Compact,
            "{EMPTY_COMPACT_ENDS}"
        );
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        assert_eq!(
            next_done(&mut events).await,
            DoneReason::MaxTurns,
            "{PROMPT_AFTER_COMPACT}"
        );
    }

    /// A plugin asks an idle session to compact while the host can still
    /// send. The layer writes the summary itself, so no provider is needed,
    /// and it holds on until a prompt is queued behind the compaction.
    #[tokio::test]
    async fn an_idle_session_compacts_a_request_that_answers_no_prompt() {
        plugin::begin_load();
        let _listed = register_listed(COMPACTING_SLUG, lists_window);
        plugin::commit_load();
        let registry = Arc::new(ToolRegistry::new());
        let (job_tx, mut job_rx) = unbounded_channel();
        let release = Arc::new(Notify::new());
        let layer_release = Arc::clone(&release);
        script_compact(&registry, move |job| {
            job_tx.send((job.reason, job.instructions)).unwrap();
            let release = Arc::clone(&layer_release);
            Box::pin(async move {
                release.notified().await;
                Some(CompactAnswer {
                    result: CompactResult {
                        messages: vec![Message::user(LAYER_SUMMARY.into())],
                        summary: LAYER_SUMMARY.into(),
                        resume: None,
                    },
                    plugin: Some(LAYER_PLUGIN.into()),
                    author: Some(LAYER_PLUGIN.into()),
                })
            })
        });

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) = spawn_session_on(
            &tmp,
            plugin_model(COMPACTING_SLUG),
            BackgroundMode::Blocking,
            registry,
            NO_TURNS,
            None,
        )
        .await;
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        let mut runs = Runs::default();
        runs.until_ending(&mut events).await;

        SessionMailbox::request_compact(handle.session_id.id(), Some(GUIDANCE.into())).unwrap();
        let (reason, instructions) = timeout(RELAY_WAIT, job_rx.recv())
            .await
            .expect(IDLE_REQUEST_COMPACTS)
            .unwrap();
        assert_eq!(reason, CompactReason::Requested);
        assert!(instructions.is_some_and(|text| text.contains(GUIDANCE)));
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        release.notify_one();
        drop(handle.input_tx);

        let mut compaction = Vec::new();
        while let Some(envelope) = timeout(RELAY_WAIT, events.next())
            .await
            .expect(STREAM_CLOSES)
        {
            runs.record(&envelope);
            if let event @ (AgentEvent::CompactionStarted | AgentEvent::CompactionDone { .. }) =
                envelope.event
            {
                compaction.push(event);
            }
        }
        assert!(
            matches!(
                compaction.as_slice(),
                [
                    AgentEvent::CompactionStarted,
                    AgentEvent::CompactionDone { .. }
                ]
            ),
            "{IDLE_REQUEST_COMPACTS}"
        );
        assert_eq!(
            runs.runs,
            [
                (prompted(1), vec![Some(DoneReason::MaxTurns)]),
                (REQUESTED, vec![Some(DoneReason::Compact)]),
                (prompted(2), vec![Some(DoneReason::MaxTurns)]),
            ],
            "{EACH_RUN_ENDS_ONCE}"
        );
    }

    enum CancelAt {
        /// A plugin's compaction is in flight, the prompt queued behind it.
        QueuedBehindRequestedCompaction,
        /// The session is idle and has not picked the prompt up yet.
        BeforePickup,
        /// Nothing runs, and the prompt comes after the cancel.
        BeforeTheNextPrompt,
    }

    /// The first prompt fills the transcript. A prompt that reaches its turn
    /// fails at the refused auth, so only a cancelled one ends `Cancelled`,
    /// and the parked layer only ends on a cancel.
    #[test_case(
        CancelAt::QueuedBehindRequestedCompaction,
        vec![
            (REQUESTED, vec![Some(DoneReason::Cancelled)]),
            (prompted(2), vec![Some(DoneReason::Cancelled)]),
        ] ;
        "queued_behind_requested_compaction"
    )]
    #[test_case(
        CancelAt::BeforePickup,
        vec![(prompted(2), vec![Some(DoneReason::Cancelled)])] ;
        "before_pickup"
    )]
    #[test_case(
        CancelAt::BeforeTheNextPrompt,
        vec![(prompted(2), vec![None])] ;
        "after_done_then_new_prompt"
    )]
    #[tokio::test]
    async fn a_cancel_reaches_exactly_the_inputs_sent_before_it(
        cancel_at: CancelAt,
        after_first: RunEndings,
    ) {
        plugin::begin_load();
        let _listed = register_refusing(REFUSING_SLUG);
        plugin::commit_load();
        let registry = Arc::new(ToolRegistry::new());
        let (job_tx, mut job_rx) = unbounded_channel();
        script_compact(&registry, move |_| {
            job_tx.send(()).unwrap();
            Box::pin(pending::<Option<CompactAnswer>>())
        });

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) = spawn_session_on(
            &tmp,
            plugin_model(REFUSING_SLUG),
            BackgroundMode::Blocking,
            registry,
            ONE_TURN,
            None,
        )
        .await;
        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        let mut runs = Runs::default();
        runs.until_ending(&mut events).await;

        match cancel_at {
            CancelAt::QueuedBehindRequestedCompaction => {
                SessionMailbox::request_compact(handle.session_id.id(), None).unwrap();
                timeout(RELAY_WAIT, job_rx.recv())
                    .await
                    .expect(IDLE_REQUEST_COMPACTS)
                    .unwrap();
                handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
                handle.canceller.cancel();
            }
            CancelAt::BeforePickup => {
                handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
                handle.canceller.cancel();
            }
            CancelAt::BeforeTheNextPrompt => {
                handle.canceller.cancel();
                handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
            }
        }
        drop(handle.input_tx);

        let mut expected = vec![(prompted(1), vec![None])];
        expected.extend(after_first);
        assert_eq!(
            runs.until_closed(&mut events).await,
            expected,
            "{CANCEL_REACHES_SENT_INPUTS}"
        );
    }

    enum Opening {
        Prompt,
        Woken,
        ManualCompact,
        RequestedCompact,
        FailedSwitch,
        /// The switch fails on a woken turn, which carries on with a notice.
        WokenFailedSwitch,
    }

    #[test_case(
        Opening::Prompt,
        vec![(prompted(1), vec![Some(DoneReason::MaxTurns)])] ;
        "prompt"
    )]
    #[test_case(
        Opening::Woken,
        vec![
            (prompted(1), vec![Some(DoneReason::MaxTurns)]),
            (WOKEN, vec![Some(DoneReason::MaxTurns)]),
        ] ;
        "woken"
    )]
    #[test_case(
        Opening::ManualCompact,
        vec![(RunOrigin::Compact { input: 1 }, vec![Some(DoneReason::Compact)])] ;
        "manual_compact"
    )]
    #[test_case(
        Opening::RequestedCompact,
        vec![(REQUESTED, vec![Some(DoneReason::Compact)])] ;
        "requested_compact"
    )]
    #[test_case(Opening::FailedSwitch, vec![(prompted(1), vec![None])] ; "failed_switch")]
    #[test_case(
        Opening::WokenFailedSwitch,
        vec![
            (prompted(1), vec![Some(DoneReason::MaxTurns)]),
            (WOKEN, vec![Some(DoneReason::MaxTurns)]),
        ] ;
        "woken_failed_switch"
    )]
    #[tokio::test]
    async fn every_run_opens_with_run_started_and_ends_once(
        opening: Opening,
        expected: RunEndings,
    ) {
        plugin::begin_load();
        let _listed = register_listed(COMPACTING_SLUG, lists_window);
        let _keyless = register_keyless(KEYLESS_SLUG);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) = spawn_listing_session(
            &tmp,
            plugin_model(COMPACTING_SLUG),
            BackgroundMode::KeepAlive(LONG_WAIT),
        )
        .await;
        let mut runs = Runs::default();
        match opening {
            Opening::Prompt => {
                handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
            }
            Opening::Woken | Opening::WokenFailedSwitch => {
                let mailbox = SessionMailbox::open(handle.session_id.id()).unwrap();
                mailbox.track(TASK_ID);
                handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
                runs.until_ending(&mut events).await;
                if matches!(opening, Opening::WokenFailedSwitch) {
                    handle.model_tx.send(plugin_model(KEYLESS_SLUG)).unwrap();
                }
                settle_waking(&mailbox);
            }
            Opening::ManualCompact => {
                handle.input_tx.send(SessionInput::Compact(None)).unwrap();
            }
            Opening::RequestedCompact => {
                SessionMailbox::request_compact(handle.session_id.id(), None).unwrap();
            }
            Opening::FailedSwitch => {
                handle.model_tx.send(plugin_model(KEYLESS_SLUG)).unwrap();
                handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
            }
        }
        drop(handle.input_tx);

        assert_eq!(
            runs.until_closed(&mut events).await,
            expected,
            "{EACH_RUN_ENDS_ONCE}"
        );
    }

    /// A prompt the host already sent runs before a plugin's request, and a
    /// request still queued when the input ends runs before the session does.
    #[tokio::test]
    async fn a_request_waits_for_sent_prompts_and_outlives_the_input() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let (mut inputs, prompt_tx, _mode_tx) =
            inputs_for(&mailbox, BackgroundMode::Blocking, CancelToken::none());
        let requested =
            |next: Option<Step>| matches!(next.map(Step::into_run), Some(Next::Requested(_)));

        prompt_tx.send(prompt_in(AgentMode::Build)).unwrap();
        SessionMailbox::request_compact(id, None).unwrap();
        assert!(
            matches!(
                inputs.next().await.map(Step::into_run),
                Some(Next::Prompt(..))
            ),
            "{PROMPT_ARRIVES}"
        );
        assert!(requested(inputs.next().await), "{IDLE_REQUEST_COMPACTS}");

        SessionMailbox::request_compact(id, None).unwrap();
        drop(prompt_tx);
        assert!(requested(inputs.next().await), "{REQUEST_OUTLIVES_INPUT}");
        assert!(inputs.next().await.is_none(), "{ENDS_WHEN_IDLE}");
    }

    /// Its host starts the compactions plugins ask for. One the host never got to
    /// still runs, and what comes later is refused.
    #[tokio::test]
    async fn a_hosted_session_compacts_by_itself_only_as_its_input_ends() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let (mut inputs, prompt_tx, _mode_tx) =
            inputs_for(&mailbox, BackgroundMode::Hosted, CancelToken::none());

        SessionMailbox::request_compact(id, None).unwrap();
        settle_waking(&mailbox);
        assert!(inputs.next().now_or_never().is_none(), "{LEFT_TO_THE_HOST}");

        drop(prompt_tx);
        let last = inputs.next().await.map(Step::into_run);
        assert!(
            matches!(last, Some(Next::Requested(_))),
            "{REQUEST_OUTLIVES_INPUT}"
        );
        assert!(inputs.next().await.is_none(), "{ENDS_WHEN_IDLE}");
        assert!(SessionMailbox::request_compact(id, None).is_err());
    }

    /// The host took them out of the mailbox, so nothing else would tell them.
    #[tokio::test]
    async fn a_woken_run_cancelled_before_it_starts_keeps_its_notices() {
        plugin::begin_load();
        let _listed = register_listed(COMPACTING_SLUG, lists_window);
        plugin::commit_load();
        let tmp = TempDir::new().unwrap();
        let (handle, mut events) = spawn_session_on(
            &tmp,
            plugin_model(COMPACTING_SLUG),
            BackgroundMode::Hosted,
            Arc::new(ToolRegistry::new()),
            ONE_TURN,
            None,
        )
        .await;
        let woken = AgentInput {
            message: String::new(),
            preamble: vec![Message::observation(NOTICE_BODY.into())],
            ..prompt_in(AgentMode::Build)
        };

        handle.input_tx.send(SessionInput::Woken(woken)).unwrap();
        handle.canceller.cancel();
        drop(handle.input_tx);

        let hosted = RunOrigin::Woken {
            input: Some(1),
            text: String::new(),
        };
        assert_eq!(
            Runs::default().until_closed(&mut events).await,
            [(hosted, vec![Some(DoneReason::Cancelled)])]
        );
        let kept = &handle.transcript.load().messages[0];
        assert_eq!(kept.first_text_content(), Some(NOTICE_BODY));
    }

    /// A rewind comes after every input sent before it and ahead of any
    /// sent after, and opens no run of its own.
    #[tokio::test]
    async fn a_rewind_takes_its_place_among_the_inputs() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let (mut inputs, prompt_tx, _mode_tx) =
            inputs_for(&mailbox, BackgroundMode::Blocking, CancelToken::none());
        let prompted =
            |step: Option<Step>| matches!(step.map(Step::into_run), Some(Next::Prompt(..)));

        prompt_tx.send(prompt_in(AgentMode::Build)).unwrap();
        prompt_tx.rewind(Some(REWIND_THROUGH.into())).unwrap();
        prompt_tx.send(prompt_in(AgentMode::Build)).unwrap();
        drop(prompt_tx);

        assert!(prompted(inputs.next().await), "{PROMPT_ARRIVES}");
        let rewound = inputs.next().await;
        assert!(
            matches!(&rewound, Some(Step::Rewind(Some(through))) if through == REWIND_THROUGH),
            "{REWIND_OUT_OF_ORDER}"
        );
        assert!(prompted(inputs.next().await), "{REWIND_OUT_OF_ORDER}");
        assert!(inputs.next().await.is_none(), "{ENDS_WHEN_IDLE}");
    }

    /// The host tells the client that asked, since no `HistoryReset` will.
    #[tokio::test]
    async fn a_rewind_to_a_message_the_history_lacks_reports_the_miss() {
        plugin::begin_load();
        let _listed = register_refusing(REFUSING_SLUG);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) =
            spawn_listing_session(&tmp, plugin_model(REFUSING_SLUG), BackgroundMode::Blocking)
                .await;

        handle.input_tx.rewind(Some(REWIND_THROUGH.into())).unwrap();
        drop(handle.input_tx);

        let mut missed = false;
        while let Some(envelope) = timeout(RELAY_WAIT, events.next())
            .await
            .expect(STREAM_CLOSES)
        {
            missed |= matches!(envelope.event, AgentEvent::RewindMissed);
        }
        assert!(missed, "{REWIND_NOT_MISSED}");
    }

    /// The model knows of a call from its summary for as long as that stays, and
    /// an empty chat waits for nothing.
    #[test_case(false, Some(REWIND_THROUGH), &[TASK_ID] ; "to_the_summary")]
    #[test_case(false, None, &[] ; "to_nothing")]
    #[test_case(true, Some(REWIND_THROUGH), &[TASK_ID] ; "to_the_summary_of_an_attached_session")]
    #[test_case(true, None, &[] ; "to_nothing_in_an_attached_session")]
    #[tokio::test]
    async fn a_rewind_forgets_a_summarized_call_only_with_its_summary(
        is_attached: bool,
        through: Option<&str>,
        owed: &[&str],
    ) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let (events, _heard) = unbounded_channel();
        let events = EventSender::new(events, RUN_ID);
        let summary = Message {
            message_id: Some(REWIND_THROUGH.into()),
            ..Message::user(LAYER_SUMMARY.into())
        };
        let messages = vec![summary, Message::user(PROMPT.into())];
        let spend = SessionSpend::default();
        let mut keeper = if is_attached {
            Keeper::Mirrored(Box::new(MirroredTranscript {
                history: History::new(messages),
                gauge: ContextGauge::restored(0),
                workflow: false,
                runs: Arc::clone(&spend.runs),
            }))
        } else {
            let resumed = Resumed {
                history: messages,
                ..Resumed::fresh()
            };
            Keeper::Tracked(Box::new(SessionTrack::open(resumed, spend, events, CWD)))
        };
        mailbox.track(TASK_ID);

        assert!(keeper.rewind(through, &mailbox));

        assert_eq!(mailbox.unsettled(), owed);
        settle_waking(&mailbox);
        assert_eq!(mailbox.drain().len(), owed.len());
    }

    /// Each prompt leaves its message in the transcript, so each compaction
    /// asks for a summary, which the refused auth fails with nothing sent.
    #[tokio::test]
    async fn prompts_and_compactions_end_in_send_order_after_the_input_ends_too() {
        plugin::begin_load();
        let _listed = register_refusing(REFUSING_SLUG);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) =
            spawn_listing_session(&tmp, plugin_model(REFUSING_SLUG), BackgroundMode::Blocking)
                .await;

        for _ in 0..2 {
            handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
            handle.input_tx.send(SessionInput::Compact(None)).unwrap();
        }
        drop(handle.input_tx);

        assert_eq!(
            endings_until_closed(&mut events).await,
            [
                Some(DoneReason::MaxTurns),
                None,
                Some(DoneReason::MaxTurns),
                None
            ],
            "{RUN_IN_SEND_ORDER}"
        );
    }

    /// Without the cancel the empty transcript would end it as `Compact`.
    #[tokio::test]
    async fn a_cancel_during_the_listing_ends_a_compaction_once_as_cancelled() {
        plugin::begin_load();
        let mut hung = register_listed(HANGING_SLUG, hangs);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) =
            spawn_listing_session(&tmp, plugin_model(HANGING_SLUG), BackgroundMode::Blocking).await;

        handle.input_tx.send(SessionInput::Compact(None)).unwrap();
        timeout(RELAY_WAIT, hung.recv())
            .await
            .expect(LISTING_DUE)
            .unwrap();
        handle.canceller.cancel();
        drop(handle.input_tx);

        assert_eq!(
            endings_until_closed(&mut events).await,
            [Some(DoneReason::Cancelled)],
            "{CANCEL_ENDS_COMPACTION}"
        );
    }

    /// The result settles after both runs, so only a wake can deliver it, and
    /// a disarmed keep-alive would end the session after the `Error`.
    #[tokio::test]
    async fn a_failed_compaction_leaves_the_keep_alive_armed() {
        plugin::begin_load();
        let _listed = register_refusing(REFUSING_SLUG);
        plugin::commit_load();

        let tmp = TempDir::new().unwrap();
        let (handle, mut events) = spawn_listing_session(
            &tmp,
            plugin_model(REFUSING_SLUG),
            BackgroundMode::KeepAlive(LONG_WAIT),
        )
        .await;
        let mailbox = SessionMailbox::open(handle.session_id.id()).unwrap();
        mailbox.track(TASK_ID);

        handle.input_tx.send(prompt_in(AgentMode::Build)).unwrap();
        assert_eq!(next_ending(&mut events).await, Some(DoneReason::MaxTurns));
        handle.input_tx.send(SessionInput::Compact(None)).unwrap();
        assert_eq!(next_ending(&mut events).await, None);
        settle_waking(&mailbox);
        drop(handle.input_tx);

        let woken = endings_until_closed(&mut events).await;
        assert!(
            matches!(woken.as_slice(), [Some(_)]),
            "{FAILED_COMPACT_KEEPS_WAKE}"
        );
    }

    /// A host-written prompt never had maki's facts in it. If the frame
    /// claimed it did, a later edit would be announced to a model that never
    /// saw the original.
    #[test_case(None, true ; "rendered_prompt_states_them")]
    #[test_case(Some("custom"), false ; "override_leaves_them_out")]
    #[tokio::test]
    async fn override_states_no_facts(system_override: Option<&str>, tracked: bool) {
        let mut slots = ResolvedPrompts::default();
        slots.insert(
            PromptId::System,
            Slot::AfterInstructions,
            SlotEntry {
                plugin: Arc::from("memory"),
                content: "tags: a".into(),
            },
        );
        let instructions = agent::Instructions {
            text: "\n\nProject instructions:\nbe nice".into(),
            ..Default::default()
        };
        let spec = ContextSpec {
            host_prompt: HostPrompt::new(system_override, None),
            instructions,
            slots: Arc::new(slots),
            ..ContextSpec::new(AgentConfig::default(), Arc::new(ToolRegistry::new()), None)
        };
        let model = Model::from_spec("anthropic/claude-sonnet-4-20250514").unwrap();
        let facts = spec.render(&model, false).await.facts;
        assert_eq!(
            facts.is_some_and(|f| !f.instructions.is_empty() && !f.hints.is_empty()),
            tracked
        );
    }

    #[test_case(None, "You analyse information." ; "plugin_template")]
    #[test_case(Some("Explicit SDK policy."), "Explicit SDK policy." ; "sdk_precedence")]
    #[tokio::test]
    async fn headless_prompt_replacement_keeps_explicit_sdk_precedence(
        explicit: Option<&str>,
        expected: &str,
    ) {
        const PLUGIN_SYSTEM: &str = "You analyse information.";
        const OMITTED_INSTRUCTIONS: &str = "Project instructions must not be appended.";
        let mut prompts = ResolvedPrompts::default();
        prompts.set_template(PromptId::System, PLUGIN_SYSTEM.into());
        let spec = ContextSpec {
            host_prompt: HostPrompt::new(explicit, None),
            instructions: agent::Instructions {
                text: OMITTED_INSTRUCTIONS.into(),
                ..Default::default()
            },
            slots: Arc::new(prompts),
            ..ContextSpec::new(AgentConfig::default(), Arc::new(ToolRegistry::new()), None)
        };
        let model = Model::from_spec("anthropic/claude-sonnet-4-20250514").unwrap();
        let context = spec.render(&model, false).await;
        assert_eq!(context.system, expected);
        assert_eq!(context.facts.is_none(), explicit.is_some());
        assert!(!context.system.contains(OMITTED_INSTRUCTIONS));
    }

    #[test]
    fn extract_tool_names_filters_valid_entries() {
        let tools = serde_json::json!([{"name": "read"}, {"type": "function"}, {"name": "bash"}]);
        assert_eq!(extract_tool_names(&tools), vec!["read", "bash"]);
    }

    #[test]
    fn advertised_names_show_tool_search_not_deferred_tools() {
        let base = serde_json::json!([{"name": "read"}]);
        let mcp =
            crate::mcp::test_support::stub_session(&[("srv.fetch_issue", "Fetch a GitHub issue")]);
        let names = advertised_tool_names(&base, Some(&mcp));
        assert_eq!(
            names,
            vec!["read", crate::mcp::TOOL_SEARCH_TOOL_NAME],
            "clients must see the search tool, not deferred definitions"
        );
        assert_eq!(
            base,
            serde_json::json!([{"name": "read"}]),
            "probing must not bake MCP entries into the base tools"
        );
        assert_eq!(advertised_tool_names(&base, None), vec!["read"]);
    }

    /// The ordering the SDK and `-p` exits rest on: the stream ends and the
    /// track is out of the task when the run ends, before MCP teardown
    /// starts, so a wedged teardown can neither hold the consumer nor drop
    /// the track on an executor thread. The retained sender is the Lua tool
    /// context an idle VM never collects.
    #[tokio::test]
    async fn the_run_ends_the_stream_and_hands_back_its_track_before_mcp_teardown() {
        let id = MakiId::generate();
        let (guard, mut events) = event_stream();
        let retained = guard.sender(RUN_ID);
        let track = SessionTrack::open(
            Resumed::empty(SessionRef::from(id)),
            SessionSpend::default(),
            retained.clone(),
            CWD,
        );
        let event_tx = retained.clone();
        let (cmd_tx, mut cmd_rx) = unbounded_channel();

        let mcp = Some(Arc::new(McpHandle::for_test(cmd_tx)));

        let ended = run_session(guard, mcp, async move {
            let _ = event_tx.send(AgentEvent::Error {
                message: PROVIDER_ERROR.into(),
                auth: false,
                totals: RunTotals::default(),
            });
            Some(track)
        })
        .await;
        assert!(cmd_rx.is_empty(), "{TEARDOWN_AFTER_TRACK}");

        let envelope = events.next().await.expect(BODY_EVENT);
        assert!(matches!(
            envelope.event,
            AgentEvent::Error { message, .. } if message == PROVIDER_ERROR
        ));
        assert!(
            matches!(events.next().now_or_never(), Some(None)),
            "{STREAM_ENDED}"
        );

        let mut shutdown = pin!(ended.shut_down());
        assert!(
            shutdown.as_mut().now_or_never().is_none(),
            "{SHUTDOWN_WEDGED}"
        );
        let Ok(McpCommand::Shutdown { ack }) = cmd_rx.try_recv() else {
            panic!("{SHUTDOWN_WEDGED}");
        };
        ack.send(()).unwrap();
        assert!(shutdown.await.is_some(), "{TRACK_RETURNED}");
        assert!(retained.send(AgentEvent::Nudge).is_ok());
    }

    #[tokio::test]
    async fn shared_servers_go_with_the_last_session_on_them() {
        let (cmd_tx, mut cmd_rx) = unbounded_channel();
        let servers = Arc::new(McpHandle::for_test(cmd_tx));
        let on_them = |mcp| SessionEnd {
            track: None,
            mcp: Some(mcp),
        };
        let (first, last) = (on_them(Arc::clone(&servers)), on_them(servers));

        first.shut_down().await;
        assert!(cmd_rx.is_empty(), "{SERVERS_IN_USE}");

        let mut shutdown = pin!(last.shut_down());
        assert!(shutdown.as_mut().now_or_never().is_none());
        let asked = cmd_rx.try_recv();
        assert!(matches!(asked, Ok(McpCommand::Shutdown { .. })));
    }

    /// A run that answers no input must not take a cancel made before it
    /// started. One that answers an input takes a cancel that covers it,
    /// whenever that was made.
    #[test_case(None, false ; "answering_no_input")]
    #[test_case(Some(1), true ; "answering_a_covered_input")]
    #[test_case(Some(2), false ; "answering_a_later_input")]
    #[tokio::test]
    async fn a_cancel_made_before_the_run_ends_only_a_covered_input(
        input: Option<InputId>,
        cancelled: bool,
    ) {
        let (sender, canceller, receiver) = input_channel();
        sender.send(prompt_input()).unwrap();
        canceller.cancel();
        let (trigger, cancel) = CancelToken::none().child();
        let _relay = relay_cancel(&receiver.cancels, trigger, input);
        yield_now().await;
        let message = if cancelled {
            SENT_INPUT_CANCELLED
        } else {
            STALE_CANCEL_IGNORED
        };
        assert_eq!(cancel.is_cancelled(), cancelled, "{message}");
    }

    #[test_case(None ; "answering_no_input")]
    #[test_case(Some(2) ; "answering_a_later_input")]
    #[tokio::test]
    async fn a_cancel_during_the_run_ends_it(input: Option<InputId>) {
        let (sender, canceller, receiver) = input_channel();
        sender.send(prompt_input()).unwrap();
        canceller.cancel();
        let (trigger, cancel) = CancelToken::none().child();
        let relay = relay_cancel(&receiver.cancels, trigger, input);

        sender.send(prompt_input()).unwrap();
        canceller.cancel();
        relay.await.unwrap();
        assert!(cancel.is_cancelled(), "{LIVE_CANCEL_ENDS_TURN}");
    }

    /// A turn skipped by a failed model switch drops its relay unawaited.
    #[tokio::test]
    async fn a_dropped_relay_does_not_take_the_next_turns_cancel() {
        let (_sender, canceller, receiver) = input_channel();
        let (stale_trigger, _stale) = CancelToken::none().child();
        drop(relay_cancel(&receiver.cancels, stale_trigger, None));
        let (trigger, cancel) = CancelToken::none().child();
        let relay = relay_cancel(&receiver.cancels, trigger, None);

        canceller.cancel();
        assert!(
            timeout(RELAY_WAIT, relay).await.is_ok(),
            "{DROPPED_RELAY_FREES_CHANNEL}"
        );
        assert!(cancel.is_cancelled(), "{LIVE_CANCEL_ENDS_TURN}");
    }

    /// A host naming its inputs starts from 0, which no cancel covers yet,
    /// and a late cancel for an older input lets nothing back in.
    #[test_case(&[], 0, false ; "nothing_cancelled_yet")]
    #[test_case(&[1], 1, true ; "cancel_on_its_input")]
    #[test_case(&[2, 1], 2, true ; "a_late_cancel_moves_nothing_back")]
    #[test_case(&[1], 2, false ; "a_newer_input_runs")]
    #[tokio::test]
    async fn a_named_cancel_covers_its_input_and_everything_before_it(
        cancels: &[InputId],
        input: InputId,
        cancelled: bool,
    ) {
        let (_sender, canceller, receiver) = input_channel();
        for &id in cancels {
            canceller.cancel_through(id);
        }
        let (trigger, cancel) = CancelToken::none().child();
        let _relay = relay_cancel(&receiver.cancels, trigger, Some(input));
        let message = if cancelled {
            SENT_INPUT_CANCELLED
        } else {
            STALE_CANCEL_IGNORED
        };
        assert_eq!(cancel.is_cancelled(), cancelled, "{message}");
    }

    fn queued(text: &str, shown: bool) -> Queued {
        Queued {
            text: text.into(),
            input: AgentInput {
                message: text.into(),
                images: vec![ImageSource::new(ImageMediaType::Png, Arc::from(text))],
                ..prompt_in(AgentMode::Build)
            },
            shown,
            key: Some(text.into()),
        }
    }

    #[test_case(&[(BATCH_FIRST, true)], 0 ; "a_shown_prompt_is_not_drawn_again")]
    #[test_case(&[(BATCH_FIRST, false), (BATCH_SECOND, true), (BATCH_THIRD, false)], 2 ; "only_unshown_prompts_are_drawn")]
    fn a_batch_runs_on_its_last_prompt_and_keeps_each_earlier_one_whole(
        prompts: &[(&str, bool)],
        drawn: usize,
    ) {
        let batch = Batch::of(
            prompts
                .iter()
                .map(|&(text, shown)| queued(text, shown))
                .collect(),
        )
        .expect(BATCH_NOT_EMPTY);

        let ((last, _), earlier) = prompts.split_last().expect(BATCH_NOT_EMPTY);
        assert_eq!(batch.text, *last);
        assert_eq!(batch.key.as_deref(), Some(*last));
        assert_eq!(batch.input.message, *last);
        assert_eq!(batch.input.images.len(), 1);
        let kept: Vec<_> = batch
            .input
            .earlier
            .iter()
            .map(|earlier| {
                let key = earlier.key.as_deref();
                (earlier.message.as_str(), earlier.images.len(), key)
            })
            .collect();
        let expected: Vec<_> = earlier
            .iter()
            .map(|&(text, _)| (text, 1, Some(text)))
            .collect();
        assert_eq!(kept, expected);
        assert_eq!(batch.unshown.len(), drawn);
    }

    #[test]
    fn nothing_queued_is_no_batch() {
        assert!(Batch::of(Vec::new()).is_none());
    }

    fn prompt_input() -> AgentInput {
        prompt_in(plan_mode())
    }

    fn plan_mode() -> AgentMode {
        AgentMode::Plan(PLAN_PATH.into())
    }

    fn prompt_in(mode: AgentMode) -> AgentInput {
        AgentInput::from_defaults(
            PROMPT.into(),
            mode,
            Vec::new(),
            SessionDefaults::default(),
            InputSource::Headless,
        )
    }

    fn settle_waking(mailbox: &SessionMailbox) {
        mailbox.settle(
            TASK_ID,
            Some(BackgroundNotice {
                markdown: false,
                text: NOTICE_BODY.into(),
                display: None,
                wake: true,
                end: TaskEnd::Finished,
            }),
        );
    }

    fn inputs_for(
        mailbox: &SessionMailbox,
        background: BackgroundMode,
        stop: CancelToken,
    ) -> (Inputs, InputSender, UnboundedSender<AgentMode>) {
        let (prompt_tx, _canceller, receiver) = input_channel();
        let (mode_tx, modes) = unbounded_channel();
        let inputs = Inputs {
            host: receiver.inputs,
            keep_alive: Some(KeepAlive::new(mailbox.clone(), background, modes)),
            stop,
        };
        (inputs, prompt_tx, mode_tx)
    }

    impl Step {
        fn into_run(self) -> Next {
            match self {
                Self::Run(next) => *next,
                Self::Rewind(_) => panic!("{REWIND_OPENS_NO_RUN}"),
            }
        }
    }

    impl Next {
        fn into_input(self) -> AgentInput {
            match self {
                Self::Prompt(_, input) | Self::Woken(_, input) => input,
                Self::Batch(_, batch) => batch.input,
                Self::Compact(..) | Self::Requested(_) => panic!("{COMPACT_HAS_NO_INPUT}"),
            }
        }
    }

    /// While the host can still prompt, a result rides its next prompt. Once
    /// the input ends, the result wakes a turn of its own, and that turn's
    /// notices are already out of the mailbox, so a failed model switch must
    /// not skip it the way it skips a prompt.
    #[tokio::test]
    async fn only_input_end_wakes_a_turn_and_a_failed_switch_keeps_it() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let (mut inputs, prompt_tx, _mode_tx) = inputs_for(
            &mailbox,
            BackgroundMode::KeepAlive(LONG_WAIT),
            CancelToken::none(),
        );
        mailbox.track(TASK_ID);

        prompt_tx.send(prompt_in(AgentMode::Build)).unwrap();
        let prompt = inputs.next().await.expect(PROMPT_ARRIVES).into_run();
        assert!(
            !prompt.survives_failed_switch(),
            "{PROMPT_ANSWERED_BY_ERROR}"
        );
        inputs.follow(&prompt.into_input());

        settle_waking(&mailbox);
        assert!(
            inputs.next().now_or_never().is_none(),
            "{NO_WAKE_WHILE_OPEN}"
        );

        drop(prompt_tx);
        let woken = inputs.next().await.expect(WAKES_AFTER_INPUT_END).into_run();
        assert!(woken.survives_failed_switch(), "{WOKEN_NOTICES_KEPT}");
        let woken = woken.into_input();
        assert_eq!(woken.preamble.len(), 1);
        assert_eq!(woken.preamble[0].first_text_content(), Some(NOTICE_BODY));
    }

    /// The host switched to plan mode after its last prompt, then ended its
    /// input. The woken turn must run in plan mode, and adopting its settings
    /// must leave background work blocked from writing.
    #[tokio::test]
    async fn a_woken_turn_runs_in_the_mode_switched_to_after_the_last_prompt() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let background = BackgroundMode::KeepAlive(LONG_WAIT);
        let seed = publish_seed(&mailbox, &background, || stub_seed(id));
        let (mut inputs, prompt_tx, mode_tx) =
            inputs_for(&mailbox, background, CancelToken::none());
        mailbox.track(TASK_ID);

        let woken = async {
            prompt_tx.send(prompt_in(AgentMode::Build)).unwrap();
            let prompt = inputs
                .next()
                .await
                .expect(PROMPT_ARRIVES)
                .into_run()
                .into_input();
            adopt_chat_settings(seed.as_deref(), &prompt);
            inputs.follow(&prompt);

            mode_tx.send(plan_mode()).unwrap();
            drop(prompt_tx);
            settle_waking(&mailbox);
            inputs
                .next()
                .await
                .expect(WAKES_AFTER_INPUT_END)
                .into_run()
                .into_input()
        }
        .await;
        adopt_chat_settings(seed.as_deref(), &woken);

        assert_eq!(woken.mode, plan_mode(), "{RUNS_IN_CURRENT_MODE}");
        assert_eq!(
            AgentSeed::background_write_block(id).as_deref(),
            Some(BACKGROUND_PLAN_WRITE_DENIED),
            "{RUNS_IN_CURRENT_MODE}"
        );
    }

    /// `-p` is this with one prompt. A failed run is never woken again, so
    /// the session ends at once, and the result it would have woken with
    /// stays unsettled for the warning and the session meta.
    #[tokio::test]
    async fn a_failed_run_ends_the_session_once_the_input_ends() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let (mut inputs, prompt_tx, _mode_tx) = inputs_for(
            &mailbox,
            BackgroundMode::KeepAlive(LONG_WAIT),
            CancelToken::none(),
        );
        mailbox.track(TASK_ID);

        prompt_tx.send(prompt_in(AgentMode::Build)).unwrap();
        drop(prompt_tx);
        let prompt = inputs
            .next()
            .await
            .expect(PROMPT_ARRIVES)
            .into_run()
            .into_input();
        inputs.follow(&prompt);
        inputs.fail();

        settle_waking(&mailbox);
        assert!(inputs.next().await.is_none(), "{FAILED_RUN_ENDS_SESSION}");
        assert_eq!(mailbox.unsettled(), [TASK_ID], "{KEPT_FOR_META}");
    }

    #[test]
    fn open_mailbox_restores_the_receipts_a_stored_session_left() {
        let mut stored = StoredSession::new("", CWD);
        stored.meta.pending_background = vec![TASK_ID.into()];
        let resumed = Resumed::stored(SessionRef::from(MakiId::generate()), stored);

        let mailbox = open_mailbox(&resumed);

        assert_eq!(mailbox.unsettled(), [TASK_ID]);
    }

    #[test_case(BackgroundMode::Blocking, false ; "blocking")]
    #[test_case(BackgroundMode::Detached, true ; "detached")]
    #[test_case(BackgroundMode::Hosted, true ; "hosted")]
    #[test_case(BackgroundMode::KeepAlive(LONG_WAIT), true ; "keep_alive")]
    fn only_blocking_publishes_no_seed(background: BackgroundMode, seeded: bool) {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);

        let seed = publish_seed(&mailbox, &background, || stub_seed(id));

        assert_eq!(seed.is_some(), seeded);
        assert_eq!(AgentSeed::live(id).is_some(), seeded);
    }

    #[tokio::test]
    async fn keep_alive_runs_a_woken_turn_after_a_settled_receipt_then_ends() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let mut keep_alive = KeepAlive::new(
            mailbox.clone(),
            BackgroundMode::KeepAlive(LONG_WAIT),
            unbounded_channel().1,
        );
        mailbox.track(TASK_ID);
        keep_alive.follow(&prompt_input());

        let woken = {
            let mut next = pin!(keep_alive.next_input());
            assert!(next.as_mut().now_or_never().is_none(), "{WAITS_FOR_WORK}");
            settle_waking(&mailbox);
            next.await.expect(WAKES_AFTER_INPUT_END)
        };

        assert!(woken.message.is_empty());
        assert_eq!(woken.mode, plan_mode());
        assert_eq!(woken.preamble.len(), 1);
        assert_eq!(woken.preamble[0].first_text_content(), Some(NOTICE_BODY));

        keep_alive.follow(&woken);
        assert!(keep_alive.next_input().await.is_none(), "{ENDS_WHEN_IDLE}");
    }

    /// With a zero wait the deadline has passed by the first wake. A wake
    /// queued while the last turn ran is ready at once too, and it must not
    /// outrun the deadline, or a chain of them would keep the process up.
    #[test_case(false ; "while_work_is_still_out")]
    #[test_case(true ; "over_a_queued_wake")]
    #[tokio::test]
    async fn keep_alive_lapses(wake_queued: bool) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        if wake_queued {
            settle_waking(&mailbox);
        }
        let mut keep_alive = KeepAlive::new(
            mailbox.clone(),
            BackgroundMode::KeepAlive(Duration::ZERO),
            unbounded_channel().1,
        );
        keep_alive.follow(&prompt_input());

        assert!(keep_alive.next_input().await.is_none());
        assert_eq!(mailbox.unsettled(), [TASK_ID], "{KEPT_FOR_META}");
    }

    #[tokio::test]
    async fn a_stop_ends_the_keep_alive_wait_while_work_is_out() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let (trigger, stop) = CancelToken::new();
        let (mut inputs, prompt_tx, _mode_tx) =
            inputs_for(&mailbox, BackgroundMode::KeepAlive(LONG_WAIT), stop);
        drop(prompt_tx);
        inputs.follow(&prompt_input());

        let mut next = pin!(inputs.next());
        assert!(next.as_mut().now_or_never().is_none(), "{WAITS_FOR_WORK}");
        trigger.cancel();
        assert!(next.await.is_none(), "{STOP_ENDS_SESSION}");
        assert_eq!(mailbox.unsettled(), [TASK_ID], "{KEPT_FOR_META}");
    }

    /// A stopped session takes nothing it would not deliver: no prompt still
    /// queued, and no woken notices, which then stay unsettled for the meta.
    #[test_case(true ; "a_queued_prompt")]
    #[test_case(false ; "a_queued_wake")]
    #[tokio::test]
    async fn a_stop_wins_over_a_ready_input(prompt_queued: bool) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let (trigger, stop) = CancelToken::new();
        let (mut inputs, prompt_tx, _mode_tx) =
            inputs_for(&mailbox, BackgroundMode::KeepAlive(LONG_WAIT), stop);
        if prompt_queued {
            prompt_tx.send(prompt_input()).unwrap();
        } else {
            drop(prompt_tx);
            inputs.follow(&prompt_input());
        }
        settle_waking(&mailbox);
        trigger.cancel();

        assert!(inputs.next().await.is_none(), "{STOP_ENDS_SESSION}");
        assert_eq!(mailbox.unsettled(), [TASK_ID], "{KEPT_FOR_META}");
    }

    /// ACP's mode: results ride the next prompt, and nothing holds the
    /// session open once its input ends.
    #[tokio::test]
    async fn detached_never_keeps_the_session_alive() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let mut keep_alive =
            KeepAlive::new(mailbox, BackgroundMode::Detached, unbounded_channel().1);

        keep_alive.follow(&prompt_input());

        assert!(keep_alive.next_input().await.is_none());
    }

    /// Within its grace a task with work left runs to completion.
    #[tokio::test]
    async fn await_stopped_waits_for_a_task_that_still_works() {
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let task = AbortOnDropHandle::new(tokio::spawn({
            let finished = Arc::clone(&finished);
            async move {
                let _ = release_rx.await;
                finished.store(true, Ordering::SeqCst);
                SessionEnd::default()
            }
        }));

        let mut shutdown = pin!(await_stopped(task, LONG_WAIT));
        assert!(
            shutdown.as_mut().now_or_never().is_none(),
            "{STILL_WORKING}"
        );
        release_tx.send(()).unwrap();
        shutdown.await;
        assert!(finished.load(Ordering::SeqCst), "{TASK_DROPPED}");
    }

    /// A stopped session that never ends must not hold its closer forever.
    #[tokio::test(start_paused = true)]
    async fn await_stopped_aborts_a_task_that_outlasts_its_grace() {
        let task = AbortOnDropHandle::new(tokio::spawn(pending::<SessionEnd>()));

        assert!(await_stopped(task, LONG_WAIT).await.is_none());
    }
}
