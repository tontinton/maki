use std::future::Future;
use std::iter;
use std::mem;
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use maki_config::{ModelPolicy, ProjectConfig, SessionDefaults};
use maki_providers::model::Model;
use maki_providers::provider::{self, BoxFuture, Provider};
use maki_providers::{Message, RequestOptions, Timeouts};
use maki_storage::blocking;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::SessionClaim;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::time::{sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;
use tracing::{error, warn};

use crate::agent::{self, AgentHooks, CompactTrigger, HostPrompt, RunContext, RunContextBuilder};
use crate::cancel::{CancelMap, CancelToken, CancelTrigger};
use crate::permissions::{PermissionManager, PluginRuleStore};
use crate::prompt::ResolvedPrompts;
use crate::session::{Resumed, SessionTrack};
use crate::template;
use crate::tools::{
    BackgroundFor, FileAccess, LocalTools, RequestTools, ToolAudience, ToolRegistry,
};
use crate::types::EventSender;
use crate::{
    Agent, AgentConfig, AgentError, AgentEvent, AgentInput, AgentMode, AgentParams, AgentSeed,
    CompactRequest, DoneReason, EventStreamGuard, InputId, McpHandle, McpSession, ModelSlot,
    PermissionsConfig, RunLedger, RunOrigin, RunTotals, SessionEvents, SessionMailbox,
    ToolDeferral, ToolOutputLines, event_stream,
};

const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const UNREPORTED_HEAD: &str = "background task result(s) never reached the model before";
const UNREPORTED_TAIL: &str = "Tasks still running are stopped, and resuming this session \
     tells the model their results are lost.";
const LAPSED_CAUSE: &str = "--background-timeout ran out";
const STOPPED_CAUSE: &str = "the session stopped";
const FAILED_CAUSE: &str = "the last run failed";
const SWITCH_FAILED: &str = "Could not switch to";

/// What a session does with tool calls that move off their turn.
#[derive(Clone, Debug)]
pub enum BackgroundMode {
    /// No seed is published, so nothing can move and every call blocks.
    Blocking,
    /// Results ride the next prompt. Closing the session stops the work.
    Detached,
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
        mailbox.restore_lost(&session.meta.pending_background, session.messages());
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
    fn new(mailbox: SessionMailbox, background: BackgroundMode) -> Self {
        let wait = match background {
            BackgroundMode::KeepAlive(wait) => Some(wait),
            BackgroundMode::Blocking | BackgroundMode::Detached => None,
        };
        Self {
            mailbox,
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
    fn switch_mode(&mut self, mode: AgentMode) {
        if let AfterInput::Wake(next) = &mut self.next {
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
    Woken(AgentInput),
    /// A host's `/compact`, with its guidance.
    Compact(InputId, Option<String>),
    /// A plugin's request, which answers no input.
    Requested(CompactRequest),
}

impl Next {
    fn origin(&self) -> RunOrigin {
        match self {
            Self::Prompt(input, agent_input) => RunOrigin::Prompt {
                input: *input,
                text: agent_input.message.clone(),
            },
            Self::Woken(agent_input) => RunOrigin::Woken {
                text: agent_input.message.clone(),
            },
            Self::Compact(input, _) => RunOrigin::Compact { input: *input },
            Self::Requested(_) => RunOrigin::Requested,
        }
    }

    /// Whether the turn still runs, on the model it had, once a switch
    /// failed. A prompt's or compaction's caller has its answer in the
    /// error. Woken notices are already out of the mailbox, so skipping the
    /// turn loses them.
    fn survives_failed_switch(&self) -> bool {
        matches!(self, Self::Woken(_))
    }

    fn into_work(self) -> Work {
        match self {
            Self::Compact(_, guidance) => Work::Compact(CompactTrigger::Manual(guidance)),
            Self::Requested(request) => Work::Compact(CompactTrigger::Requested(request)),
            Self::Prompt(_, input) | Self::Woken(input) => Work::Turn(input),
        }
    }
}

/// What a run does: a compaction, or a turn on its input.
enum Work {
    Compact(CompactTrigger),
    Turn(AgentInput),
}

/// Where an interactive session's turns come from.
struct Inputs {
    host: UnboundedReceiver<(InputId, SessionInput)>,
    modes: UnboundedReceiver<AgentMode>,
    keep_alive: KeepAlive,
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
    /// it is queued, after any input the host already sent. A request queued
    /// during a run is the run's to take. One still queued when the session
    /// would end runs before it does, and once the session ends a request
    /// is refused instead of queued.
    ///
    /// The stop wins over an input that is ready in the same poll, so a
    /// stopped session never takes notices it would not deliver.
    async fn next(&mut self) -> Option<Next> {
        let stop = self.stop.clone();
        let next = async {
            let asked = tokio::select! {
                biased;
                asked = self.host.recv() => asked.map(|(id, asked)| match asked {
                    SessionInput::Prompt(input) => Next::Prompt(id, input),
                    SessionInput::Compact(guidance) => Next::Compact(id, guidance),
                }),
                request = self.keep_alive.mailbox.next_compact() => Some(Next::Requested(request)),
            };
            if asked.is_some() {
                return asked;
            }
            if let Some(mode) = iter::from_fn(|| self.modes.try_recv().ok()).last() {
                self.keep_alive.switch_mode(mode);
            }
            match self.keep_alive.next_input().await {
                Some(woken) => Some(Next::Woken(woken)),
                None => self
                    .keep_alive
                    .mailbox
                    .take_compact_or_close()
                    .map(Next::Requested),
            }
        };
        let next = tokio::select! {
            biased;
            () = stop.cancelled() => None,
            next = next => next,
        };
        if next.is_none() {
            self.keep_alive.mailbox.close();
        }
        next
    }

    /// What never reached the model dies with the process once stopped.
    fn warn_if_stopped(&self) {
        if self.stop.is_cancelled() {
            warn_unreported(self.keep_alive.mailbox.unsettled().len(), STOPPED_CAUSE);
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
/// due, so the next turn lists it.
async fn await_listing(model: &Model, provider: &dyn Provider, cancel: &CancelToken) -> Listing {
    let Ok(answer) = cancel
        .race(provider::discover_provider(model, provider))
        .await
    else {
        return Listing::Due;
    };
    if let Err(e) = answer {
        warn!(provider = %model.provider, error = %e, "failed to list models, using static fallback");
        eprintln!("warning: {}: {e} (using static fallback)", model.provider);
    }
    Listing::Answered
}

/// What a session task ends with, before its MCP is torn down: the track
/// is out of the task whatever that teardown does, so it never drops on an
/// executor thread after the caller stopped looking.
#[derive(Default)]
pub struct SessionEnd {
    /// `None` when no provider connected. Drop it once the session's
    /// background work is stopped: that writes what the work spent after the
    /// last turn.
    pub track: Option<SessionTrack>,
    mcp: Option<McpHandle>,
}

pub type SessionTask = AbortOnDropHandle<SessionEnd>;

/// Read once at startup. A headless host has no `/cd` and its slots come from
/// the caller, so nothing here changes mid-session.
struct ContextSpec {
    vars: template::Vars,
    instructions: String,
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
    fn new(
        vars: template::Vars,
        instructions: &agent::Instructions,
        slots: Arc<ResolvedPrompts>,
        config: AgentConfig,
        registry: Arc<ToolRegistry>,
        excluded_tools: Vec<String>,
        mcp: Option<&McpHandle>,
    ) -> Self {
        Self {
            vars,
            instructions: instructions.text.clone(),
            slots,
            config,
            registry,
            excluded_tools,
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
        self.host_prompt
            .context(&self.vars, &self.instructions, &self.slots, model, tools)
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
    pub permissions_config: PermissionsConfig,
    pub timeouts: Timeouts,
    pub prompt_slots: Arc<ResolvedPrompts>,
    pub mcp_handle: Option<McpHandle>,
    pub initial_wd: PathBuf,
    pub resumed: Resumed,
    /// The right to write [`Self::resumed`]'s session, taken before its
    /// transcript was read, in the dir it was read from.
    pub claim: SessionClaim,
    pub yolo: bool,
    pub host_prompt: HostPrompt,
    /// The `always_*` knobs. `workflow` picks the tool catalog here; the rest
    /// are what a host without toggles puts on every [`AgentInput`] it sends.
    pub defaults: SessionDefaults,
    pub model_policy: Arc<ModelPolicy>,
    pub plugin_rules: Arc<PluginRuleStore>,
    pub project_config: ProjectConfig,
    /// Host-side overrides that shadow a registered tool's execution while
    /// keeping its advertised schema (e.g. ACP answers `question` via elicitation).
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
    /// Nobody answers permission prompts, so they are denied at once instead
    /// of waiting forever.
    pub unattended: bool,
    /// While input is open, results ride the next prompt. Only
    /// [`BackgroundMode::KeepAlive`] wakes the model on its own, and only once
    /// the input has ended.
    pub background: BackgroundMode,
    /// `None` builds providers from the process's registry.
    pub connector: Option<Arc<dyn Connector>>,
}

/// A host's way to end its session, for a host whose stop is not a signal
/// (an ACP close). Dropping it stops the session too.
pub struct SessionStop {
    trigger: CancelTrigger,
    session_id: MakiId,
}

impl SessionStop {
    /// The token goes in [`SessionSetup::stop`], and {parent} fires it too.
    pub fn under(parent: &CancelToken, session_id: MakiId) -> (Self, CancelToken) {
        let (trigger, token) = parent.child();
        (
            Self {
                trigger,
                session_id,
            },
            token,
        )
    }

    /// Closes the mailbox before the cancel. A `request_compact` made once
    /// this returns is refused, and the session checks its stop before its
    /// queue, so no requested compaction starts after a stop.
    pub fn stop(self) {
        if let Ok(mailbox) = SessionMailbox::open(self.session_id) {
            mailbox.close();
        }
        self.trigger.cancel();
    }
}

/// What a host asks of its session. One channel carries both, so they run
/// in the order sent, and what is queued when the input ends still runs
/// unless the session is stopped.
pub enum SessionInput {
    Prompt(AgentInput),
    /// A `/compact` with the user's guidance for the summary, cancelled by
    /// [`Canceller::cancel`]. It ends in `Done` with
    /// [`DoneReason::Compact`] (an empty transcript too, untouched), `Done`
    /// with [`DoneReason::Cancelled`], or `Error`.
    Compact(Option<String>),
}

impl From<AgentInput> for SessionInput {
    fn from(input: AgentInput) -> Self {
        Self::Prompt(input)
    }
}

#[derive(Debug, Error)]
#[error("the session no longer takes input")]
pub struct SessionClosed;

/// Numbers each input it sends, so a cancel can name what it covers.
pub struct InputSender {
    /// `None` once [`Self::end`] ended the input.
    tx: Option<UnboundedSender<(InputId, SessionInput)>>,
    issued: Arc<AtomicU64>,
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

#[derive(Clone)]
pub struct Canceller {
    issued: Arc<AtomicU64>,
    cancel: Arc<watch::Sender<InputId>>,
}

impl Canceller {
    /// Cancels every input sent so far, queued or running, and the run in
    /// flight that answers no input. An input sent after it runs.
    pub fn cancel(&self) {
        self.cancel.send_replace(self.issued.load(Ordering::SeqCst));
    }
}

/// The session's ends of an [`InputSender`] and its [`Canceller`].
pub struct InputReceiver {
    pub inputs: UnboundedReceiver<(InputId, SessionInput)>,
    /// The newest input a cancel covers.
    pub cancels: watch::Receiver<InputId>,
}

pub fn input_channel() -> (InputSender, Canceller, InputReceiver) {
    let (tx, inputs) = unbounded_channel();
    let (cancel, cancels) = watch::channel(0);
    let issued = Arc::new(AtomicU64::new(0));
    (
        InputSender {
            tx: Some(tx),
            issued: Arc::clone(&issued),
        },
        Canceller {
            issued,
            cancel: Arc::new(cancel),
        },
        InputReceiver { inputs, cancels },
    )
}

pub struct InteractiveHandle {
    pub tool_names: Vec<String>,
    pub input_tx: InputSender,
    pub answer_tx: UnboundedSender<String>,
    pub canceller: Canceller,
    pub model_tx: UnboundedSender<Model>,
    /// Send through [`Self::switch_mode`], which also tells background work.
    pub mode_tx: UnboundedSender<AgentMode>,
    pub session_id: SessionRef,
    pub permissions: Arc<PermissionManager>,
    pub task: SessionTask,
    /// What the session spends in this process, background work included.
    /// Final once that work is stopped.
    pub spend: Arc<RunLedger>,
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
    let InteractiveParams {
        setup: params,
        excluded_tools,
        unattended,
        background,
        connector,
    } = params;
    let vars = template::env_vars();
    let cwd = vars.apply("{cwd}").into_owned();
    let config = params.config.instructions.clone();
    let instructions = blocking(move || agent::load_instructions(&cwd, &config)).await;
    let spec = ContextSpec {
        host_prompt: params.host_prompt,
        background: background.seeded(),
        ..ContextSpec::new(
            vars,
            &instructions,
            Arc::clone(&params.prompt_slots),
            params.config.clone(),
            Arc::clone(&params.registry),
            excluded_tools,
            params.mcp_handle.as_ref(),
        )
    };
    let initial = spec.render(&params.model, params.defaults.workflow).await;
    let context = spec.builder();

    let mcp = params
        .mcp_handle
        .clone()
        .map(|h| McpSession::new(h, &params.resumed.history));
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
    let (model_tx, mut model_rx) = unbounded_channel::<Model>();
    let (mode_tx, mode_rx) = unbounded_channel::<AgentMode>();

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

    let answer_rx = Arc::new(Mutex::new(answer_rx));

    let session_ref_clone = session_ref.clone();
    let task_permissions = Arc::clone(&permissions);
    let spend = Arc::new(
        params
            .config
            .max_budget_usd
            .map_or_else(RunLedger::default, RunLedger::capped),
    );
    let track_spend = Arc::clone(&spend);
    let task = tokio::spawn(run_session(guard, params.mcp_handle.clone(), async move {
        let mut model = params.model;
        let mut provider = match connect(&mut model, params.timeouts, connector.as_deref()).await {
            Ok(provider) => provider,
            // Before any run opened: the session itself fails to start.
            Err(e) => {
                let _ = base_tx.send(AgentEvent::error(&e, RunTotals::default()));
                return None;
            }
        };
        let context_cap = params
            .resumed
            .session
            .as_ref()
            .and_then(|session| session.meta.context_window);
        let mut track = SessionTrack::open(
            params.resumed,
            params.claim,
            mailbox.clone(),
            track_spend,
            base_tx.clone(),
            &working_dir,
        );
        let seed = publish_seed(&mailbox, &background, || {
            AgentSeed::new(
                session_ref_clone.clone(),
                Arc::new(ArcSwap::from_pointee(ModelSlot {
                    model: model.clone(),
                    provider: Arc::clone(&provider),
                })),
                params.config.clone(),
                ToolOutputLines::default(),
                Arc::clone(&task_permissions),
                mcp.clone(),
                params.timeouts,
                Arc::clone(&params.model_policy),
            )
        });
        let file_access = seed
            .as_ref()
            .map_or_else(FileAccess::fresh, |seed| Arc::clone(&seed.file_access));
        let mut inputs = Inputs {
            host: input_rx,
            modes: mode_rx,
            keep_alive: KeepAlive::new(mailbox.clone(), background),
            stop: params.stop.clone(),
        };
        let mut run_id: u64 = 0;
        let mut listing = Listing::Due;

        while let Some(next) = inputs.next().await {
            let origin = next.origin();
            let event_tx = base_tx.with_run_id(run_id);
            run_id += 1;
            let run = RunScope::open(event_tx.clone(), origin.clone());
            let (trigger, cancel) = params.stop.child();
            let cancel_task = relay_cancel(&cancel_rx, trigger, origin.input());

            let ended = 'run: {
                // MCP connects in the background, so a prompt that beats it
                // waits here instead of shipping a turn without the MCP tools.
                // The wait is racing cancel: a slow server must not pin the
                // whole session.
                if let Some(mcp) = &mcp {
                    let _ = cancel.race(mcp.ready()).await;
                }

                // A failed switch is the answer to the run it was tried on,
                // unless that run carries on: then it is a notice. A plugin's
                // compaction answers nobody, so it leaves the switch to the
                // host's next input.
                if !matches!(origin, RunOrigin::Requested)
                    && let Some(mut new_model) = iter::from_fn(|| model_rx.try_recv().ok())
                        .last()
                        .filter(|candidate| params.model_policy.allows(&candidate.spec()))
                    && new_model.spec() != model.spec()
                {
                    match connect(&mut new_model, params.timeouts, connector.as_deref()).await {
                        Ok(switched) => {
                            provider = switched;
                            model = new_model;
                            listing = Listing::Due;
                        }
                        Err(e) if !next.survives_failed_switch() => {
                            break 'run (Err(e), RunTotals::default());
                        }
                        Err(e) => {
                            let _ = event_tx.send(AgentEvent::Notice {
                                text: switch_failed_notice(&new_model, &model, &e),
                            });
                        }
                    }
                }
                if matches!(listing, Listing::Due) {
                    listing = await_listing(&model, provider.as_ref(), &cancel).await;
                }
                // The host or another session can discover the provider long
                // after our own listing gave up, so every turn reads the
                // registry again.
                provider::refresh_model(&mut model, provider.as_ref());
                // The cap a TUI session stored holds wherever it is resumed.
                if let Some(capped) = model.capped_context(context_cap) {
                    model = capped;
                }
                // Plugin work started off the seed must run on this turn's model.
                if let Some(seed) = &seed {
                    seed.model_slot.store(Arc::new(ModelSlot {
                        model: model.clone(),
                        provider: Arc::clone(&provider),
                    }));
                }
                let mut input = match next.into_work() {
                    Work::Compact(trigger) => {
                        break 'run compact_session(
                            &mut track,
                            &provider,
                            &model,
                            event_tx,
                            &context,
                            mcp.as_ref(),
                            &cancel,
                            &session_ref_clone,
                            &params.config,
                            &params.registry,
                            params.timeouts,
                            &params.model_policy,
                            trigger,
                            &mailbox,
                        )
                        .await;
                    }
                    Work::Turn(input) => input,
                };
                // An ask holds this lock from before its request goes out
                // until its answer lands, so a free lock means nothing queued
                // has a taker. A call moved to the background can still be
                // parked on it after its run ended: then whatever is queued
                // may be its answer, and the new run must not wait for it to
                // arrive.
                if let Ok(mut answers) = answer_rx.try_lock() {
                    while answers.try_recv().is_ok() {}
                }

                adopt_chat_settings(seed.as_deref(), &input);
                inputs.keep_alive.follow(&input);

                // Outlives `agent` and drops with this block, so the turn is
                // on disk before the next input is read, without the loop body
                // remembering to write it.
                let mut turn = track.turn(model.spec(), &input);
                let mut agent = Agent::new(
                    AgentParams {
                        provider: Arc::clone(&provider),
                        model: model.clone(),
                        config: params.config.clone(),
                        tool_output_lines: ToolOutputLines::default(),
                        permissions: Arc::clone(&task_permissions),
                        session_id: Some(session_ref_clone.clone()),
                        background_for: BackgroundFor::None,
                        task_id: None,
                        mailbox: Some(mailbox.clone()),
                        timeouts: params.timeouts,
                        file_access: Arc::clone(&file_access),
                        prompt_slots: Arc::clone(&params.prompt_slots),
                        subagent_cancels: Arc::new(CancelMap::new()),
                        ledger: turn.ledger(),
                        audience: ToolAudience::MAIN,
                        model_policy: Arc::clone(&params.model_policy),
                    },
                    turn.run_params(event_tx, Arc::clone(&context)),
                )
                .with_loaded_instructions(instructions.loaded.clone(), instructions.files.clone())
                .with_cancel(cancel)
                .with_registry(Arc::clone(&params.registry))
                .with_local_tools(Arc::clone(&params.local_tools))
                .with_mcp(mcp.clone());
                if !unattended {
                    agent = agent.with_user_response_rx(Arc::clone(&answer_rx));
                }

                let preamble = match &input.prompt {
                    Some(prompt) => McpHandle::prompt_preamble(mcp.as_deref(), prompt).await,
                    None => Ok(Vec::new()),
                };
                let result = match preamble {
                    Ok(preamble) => {
                        input.preamble.extend(preamble);
                        agent.run(input).await
                    }
                    Err(e) => Err(e),
                };
                drop(agent);
                if result.is_err() {
                    inputs.keep_alive.fail();
                }
                (result, turn.ledger().totals())
            };
            cancel_task.abort();
            let _ = cancel_task.await;
            run.end(ended);
        }
        inputs.warn_if_stopped();
        Some(track)
    }));

    (
        InteractiveHandle {
            tool_names,
            input_tx,
            answer_tx,
            canceller,
            model_tx,
            mode_tx,
            session_id: session_ref,
            permissions,
            task: AbortOnDropHandle::new(task),
            spend,
        },
        events,
    )
}

/// One compaction on the session's own model and frame. [`agent::compact`]
/// sends the `Done` it ends with, a cancel's too, and then returns `Ok`, so
/// the caller only ends a run that failed.
#[allow(clippy::too_many_arguments)]
async fn compact_session(
    track: &mut SessionTrack,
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
    let mut turn = track.turn_as_before(model.spec());
    let ledger = turn.ledger();
    let workflow = turn.workflow();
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
    if input.is_some_and(|input| *cancel_rx.borrow() >= input) {
        trigger.handle().fire();
    }
    AbortOnDropHandle::new(tokio::spawn(async move {
        let fired = match input {
            Some(input) => cancel_rx
                .wait_for(|&covered| covered >= input)
                .await
                .is_ok(),
            None => cancel_rx.changed().await.is_ok(),
        };
        if fired {
            trigger.cancel();
        }
    }))
}

/// Waits for a session task, then tears its MCP down. The task itself is
/// never bounded: one with work left would drop prompts stdin already queued.
pub async fn await_shutdown(task: SessionTask) -> Option<SessionTrack> {
    task.await.expect("session task panicked").shut_down().await
}

/// [`await_shutdown`] for a stopped session. A stop ends the run in flight
/// cooperatively, but an await that does not race it (an MCP prompt preamble,
/// a provider connect on a model switch) can outlast it, so a task still
/// running after {grace} is aborted. Its run's ending and its track are lost
/// with it.
pub async fn await_stopped(mut task: SessionTask, grace: Duration) -> Option<SessionTrack> {
    let ended = match timeout(grace, &mut task).await {
        Ok(ended) => ended,
        Err(_) => {
            warn!(?grace, "stopped session still running, aborting it");
            task.abort();
            task.await
        }
    };
    match ended {
        Ok(end) => end.shut_down().await,
        Err(e) if e.is_panic() => panic::resume_unwind(e.into_panic()),
        Err(_) => None,
    }
}

impl SessionEnd {
    /// Gives up on a teardown that wedges. The track comes back either way.
    async fn shut_down(self) -> Option<SessionTrack> {
        if let Some(mcp) = self.mcp {
            let _ = timeout(SESSION_SHUTDOWN_TIMEOUT, mcp.shutdown()).await;
        }
        self.track
    }
}

/// Runs a session body and ends its event stream with it. Teardown is
/// [`await_shutdown`]'s: a wedged shutdown must neither keep a consumer
/// waiting for events that can no longer come nor hold on to the track.
async fn run_session(
    guard: EventStreamGuard,
    mcp: Option<McpHandle>,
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
    use maki_providers::{AgentError, ModelInfo, ProviderEvent, StreamResponse};
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::sync::{Notify, oneshot};
    use tokio::task::yield_now;

    use super::*;
    use crate::agent::hook::testing::script_compact;
    use crate::agent::{CompactAnswer, CompactReason, CompactResult};
    use crate::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use crate::mcp::McpCommand;
    use crate::prompt::{PromptId, Slot, SlotEntry};
    use crate::session::StoredSession;
    use crate::tools::test_support::stub_seed;
    use crate::{BackgroundNotice, Envelope, InputSource, RunTracker, TaskEnd};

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
    const TRACK_RETURNED: &str = "shutting down must hand back the track";
    const PROVIDER_ERROR: &str = "provider error";
    const BODY_EVENT: &str = "the body's event must be delivered before the close";
    const STILL_WORKING: &str = "await_shutdown must not return while the task still works";
    const TASK_DROPPED: &str = "await_shutdown dropped a task that had work left";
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
        let answer = await_listing(&model, &ListingProvider(listing), &CancelToken::none()).await;
        assert!(matches!(answer, Listing::Answered));
    }

    #[tokio::test]
    async fn a_cancel_leaves_a_hung_listing_due() {
        let (trigger, cancel) = CancelToken::new();
        let model = Model::from_spec(&format!("{NEVER_LISTED_PROVIDER}/{UNLISTED_MODEL}")).unwrap();
        let provider = ListingProvider(hangs);
        let mut waiting = pin!(await_listing(&model, &provider, &cancel));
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
            // History changes are facts about the session, sent on its own
            // sender, so they belong to no run and must never be filtered by one.
            if matches!(
                envelope.event,
                AgentEvent::HistoryAppended { .. } | AgentEvent::HistoryReplaced { .. }
            ) {
                return false;
            }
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
        let id = MakiId::generate();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let resumed = match context_cap {
            Some(cap) => {
                let mut session = StoredSession::new("", &tmp.path().to_string_lossy());
                session.id = id;
                session.meta.context_window = Some(cap);
                Resumed::stored(SessionRef::from(id), session)
            }
            None => Resumed::empty(SessionRef::from(id)),
        };
        spawn_interactive(InteractiveParams {
            setup: SessionSetup {
                model,
                registry,
                config: AgentConfig {
                    max_turns: Some(max_turns),
                    ..AgentConfig::default()
                },
                permissions_config: PermissionsConfig::default(),
                timeouts: Timeouts::default(),
                prompt_slots: Arc::default(),
                mcp_handle: None,
                initial_wd: tmp.path().to_path_buf(),
                resumed,
                claim: SessionClaim::acquire(id, &dir).expect("nothing else holds it"),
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
            unattended: true,
            background,
            connector: None,
        })
        .await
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
                (RunOrigin::Requested, vec![Some(DoneReason::Compact)]),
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
            (RunOrigin::Requested, vec![Some(DoneReason::Cancelled)]),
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
            (RunOrigin::Woken { text: String::new() }, vec![Some(DoneReason::MaxTurns)]),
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
        vec![(RunOrigin::Requested, vec![Some(DoneReason::Compact)])] ;
        "requested_compact"
    )]
    #[test_case(Opening::FailedSwitch, vec![(prompted(1), vec![None])] ; "failed_switch")]
    #[test_case(
        Opening::WokenFailedSwitch,
        vec![
            (prompted(1), vec![Some(DoneReason::MaxTurns)]),
            (RunOrigin::Woken { text: String::new() }, vec![Some(DoneReason::MaxTurns)]),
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
        let requested = |next: Option<Next>| matches!(next, Some(Next::Requested(_)));

        prompt_tx.send(prompt_in(AgentMode::Build)).unwrap();
        SessionMailbox::request_compact(id, None).unwrap();
        assert!(
            matches!(inputs.next().await, Some(Next::Prompt(..))),
            "{PROMPT_ARRIVES}"
        );
        assert!(requested(inputs.next().await), "{IDLE_REQUEST_COMPACTS}");

        SessionMailbox::request_compact(id, None).unwrap();
        drop(prompt_tx);
        assert!(requested(inputs.next().await), "{REQUEST_OUTLIVES_INPUT}");
        assert!(inputs.next().await.is_none(), "{ENDS_WHEN_IDLE}");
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
            ..ContextSpec::new(
                template::Vars::new(),
                &instructions,
                Arc::new(slots),
                AgentConfig::default(),
                Arc::new(ToolRegistry::new()),
                Vec::new(),
                None,
            )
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
            ..ContextSpec::new(
                template::Vars::new(),
                &agent::Instructions {
                    text: OMITTED_INSTRUCTIONS.into(),
                    ..Default::default()
                },
                Arc::new(prompts),
                AgentConfig::default(),
                Arc::new(ToolRegistry::new()),
                Vec::new(),
                None,
            )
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
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let claim = SessionClaim::acquire(id, &dir).expect("nothing else holds it");
        let mailbox = SessionMailbox::register(id);
        let (guard, mut events) = event_stream();
        let retained = guard.sender(RUN_ID);
        let track = SessionTrack::open(
            Resumed::empty(SessionRef::from(id)),
            claim,
            mailbox,
            Arc::default(),
            retained.clone(),
            CWD,
        );
        let event_tx = retained.clone();
        let (cmd_tx, mut cmd_rx) = unbounded_channel();

        let ended = run_session(guard, Some(McpHandle::for_test(cmd_tx)), async move {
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
            modes,
            keep_alive: KeepAlive::new(mailbox.clone(), background),
            stop,
        };
        (inputs, prompt_tx, mode_tx)
    }

    impl Next {
        fn into_input(self) -> AgentInput {
            match self {
                Self::Prompt(_, input) | Self::Woken(input) => input,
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
        let prompt = inputs.next().await.expect(PROMPT_ARRIVES);
        assert!(
            !prompt.survives_failed_switch(),
            "{PROMPT_ANSWERED_BY_ERROR}"
        );
        inputs.keep_alive.follow(&prompt.into_input());

        settle_waking(&mailbox);
        assert!(
            inputs.next().now_or_never().is_none(),
            "{NO_WAKE_WHILE_OPEN}"
        );

        drop(prompt_tx);
        let woken = inputs.next().await.expect(WAKES_AFTER_INPUT_END);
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
            let prompt = inputs.next().await.expect(PROMPT_ARRIVES).into_input();
            adopt_chat_settings(seed.as_deref(), &prompt);
            inputs.keep_alive.follow(&prompt);

            mode_tx.send(plan_mode()).unwrap();
            drop(prompt_tx);
            settle_waking(&mailbox);
            inputs
                .next()
                .await
                .expect(WAKES_AFTER_INPUT_END)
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
        let prompt = inputs.next().await.expect(PROMPT_ARRIVES).into_input();
        inputs.keep_alive.follow(&prompt);
        inputs.keep_alive.fail();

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
        let mut keep_alive = KeepAlive::new(mailbox.clone(), BackgroundMode::KeepAlive(LONG_WAIT));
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
        let mut keep_alive =
            KeepAlive::new(mailbox.clone(), BackgroundMode::KeepAlive(Duration::ZERO));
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
        inputs.keep_alive.follow(&prompt_input());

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
            inputs.keep_alive.follow(&prompt_input());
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
        let mut keep_alive = KeepAlive::new(mailbox, BackgroundMode::Detached);

        keep_alive.follow(&prompt_input());

        assert!(keep_alive.next_input().await.is_none());
    }

    /// `await_shutdown` bounds teardown, not the session: a task with work left
    /// runs to completion. Dropping it here would cancel prompts stdin already
    /// queued.
    #[tokio::test]
    async fn await_shutdown_waits_for_a_task_that_still_works() {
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

        let mut shutdown = pin!(await_shutdown(task));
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
