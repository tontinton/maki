//! Multi-session supervisor: every session owns an `App` + `TabSession` and
//! keeps draining agent events while backgrounded; only the focused session
//! renders and receives input. `SpawnCtx` carries the shared resources needed
//! to spawn session runtimes at any point.
//!
//! The loop is async and selects over every event source at once (terminal
//! input through [`InputReader`], plugin actions, agent events, timers), so
//! it wakes the moment any of them has something and never blocks a worker:
//! it runs under `block_on` on the main thread.

use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, pending, ready};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};

use crossterm::event::{
    Event, KeyEvent, KeyEventKind, MouseButton, MouseEvent as CtMouseEvent, MouseEventKind,
};
use futures::future::{LocalBoxFuture, join_all, select_all};
use futures::stream::{FuturesUnordered, StreamExt};
use maki_acp::{LinkState, RemoteHost};
use maki_agent::agent::SessionExport;
use maki_agent::command::CustomCommand;
use maki_agent::permissions::PermissionManager;
use maki_agent::user_shell::ShellEvent;
use maki_agent::{
    AgentInput, CancelToken, CompactTrigger, Envelope, McpConfigErrors, SessionMailbox, Transcript,
    UiWaker,
};
use maki_config::project::TrustState;
use maki_config::{ModelPolicy, PermissionRule, SessionDefaults, UiConfig};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::session_snapshot::{
    MODE_BUILD, MODE_PLAN, STATUS_IDLE, STATUS_NEEDS_INPUT, STATUS_WORKING, SessionQueueSnapshot,
    SessionSnapshot,
};
use maki_lua::{
    EventHandle, HintReader, InputMode, InputRequest, InputRulesReader, Key, KeymapReader,
    LuaCommandReader, ModelRequest, PackCommand, PackPreparation, PlanRequest, SessionEndReason,
    SessionRequest, TaskRequest, UiAction, UiReply, WinEvent, fetch_provider_usage,
};
use maki_protocol::{
    ApiError, CompactionStage, ListFilter, OpenSession as HostedSession, RunCause, RunOutcome,
    SessionApi, SessionEvent, SessionInfo, SessionView,
};
use maki_providers::model_registry;
use maki_providers::models_cache::ModelList;
use maki_providers::{Message, Model, ModelTier, Role};
use maki_server::{AttachingHost, stored_title};
use maki_storage::id::{MakiId, MakiIdParseError};
use maki_storage::model::{persist_model, push_recent, read_expanded_providers, read_recents};
use maki_storage::sessions::SessionError;
use maki_storage::{StateDir, blocking};
use ratatui::layout::Rect;
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::coop::unconstrained;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
use tracing::{debug, info, warn};

use crate::agent::{
    AgentDeps, HostUpdate, Left, RemoteTab, TabQueue, TabSession, TabStart,
    shared_queue::QueuedInput,
};
use crate::app::elsewhere::unknown_model;
use crate::app::mode::Mode;
use crate::app::tasks::TaskWatch;
use crate::app::{
    App, Attention, Client, Msg, NOT_HERE_MSG, Notification, QueuedMessage, SubmitOutcome,
    normalize_preview, session_has_content, turn_response,
};
use crate::appearance::{self, Background};
use crate::backend::Tui;
use crate::color_compat;
use crate::components::command::ParsedCommand;
use crate::components::input::Submission;
use crate::components::keybindings::key;
use crate::components::model_picker::PickerMemory;
use crate::components::usage_modal::{ProviderQuota, UsageFetchState};
use crate::components::{Action, ExitRequest, Reach, Reply};
use crate::decor_worker;
use crate::input::InputReader;
use crate::present::{Caret, present};
use crate::repaint::{Dirty, FRAME_BUDGET, IDLE_POLL};
use crate::{AppSession, Claimed, LeftRemote, OpenSession, RemoteParams};

use crate::storage_writer::{self, Pen, StorageWriter};
use crate::terminal::{
    self, BlockedKind, ProgramResumeReporter, ProgramState, ProgramStatusReporter, cursor_style,
};
use crate::terminal_image;

/// Max events handled per frame so a flood cannot starve rendering.
const DRAIN_BUDGET: usize = 256;
const AGENT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const DELETE_FOCUSED_ERR: &str = "cannot delete the focused session";
const NOT_LIVE_ERR: &str = "session not live";
const SESSIONS_COMMAND: &str = "/sessions";
/// Read by `plugins/sessions`.
const SESSIONS_ON_LATEST: &str = "latest";
const PACK_PREPARING: &str = "Checking packages...";
const PACK_BUSY_ERR: &str = "a package command is already running";
const UNKNOWN_MODE_ERR: &str = "unknown mode; expected \"build\" or \"plan\"";
const PACK_PANIC_ERR: &str = "the package command stopped unexpectedly";
/// How long what plugins ask for waits for a tab that is behind what they heard. That
/// takes a moment, but a host that hangs must not hold up the plugins of every tab.
const PLUGINS_WAIT: Duration = Duration::from_secs(1);
const LEAVING_MSG: &str = "That session is still ending, waiting for it...";
/// Short enough that the flash stays up until the wait is over.
const LEAVING_MSG_EVERY: Duration = Duration::from_secs(1);
const FORKED_MSG: &str = "Forked, {key} to switch back";
const OPENING_MSG: &str = "Opening a session...";
const BACK_ON: &str = "Back on";
const NO_NEXT: &str = "no other session";
const GOES_ON: &str = "The session goes on there. Quit, and maki says how to come back to it";
const IS_OVER_ON: &str = "The session is over on";
const STARTS_ANOTHER: &str = "/new starts another";
const LEAVING_OFFLINE: &str = "Leaving, waiting up to 3s for";
const UNSENT_DRAFT: &str = "Not sent, still in the input";
const MODEL_POLICY_ERR: &str = "Model is not allowed by policy";
const INVALID_MODEL_ERR: &str = "Invalid model";
const SUSPEND_UNAVAILABLE_MSG: &str = "Ctrl+Z needs a job control shell";
const CWD_GONE_FLASH: &str = "current directory no longer exists. /cd to move elsewhere";
/// A `/reload` cannot ask the terminal: its input reader owns the tty.
const RESTART_FOR_BACKGROUND: &str =
    "ui.theme: restart Maki to detect the terminal background, using dark until then";

/// Tabs carry their in-memory sessions so `/reload` reopens them without a
/// disk round-trip; `session_has_content` tells which ones were saved.
pub(crate) struct ShutdownReport {
    pub exit: ExitRequest,
    pub tabs: Vec<OpenSession>,
    pub focused: usize,
    /// Sessions whose transcript never reached disk. The caller prints them
    /// after dropping the terminal guard, so the line is not lost with the
    /// alternate screen.
    pub unsaved: Vec<MakiId>,
    /// A result that settled but no run drained yet lives only in its
    /// session's mailbox. `/reload` carries these over so the next generation
    /// finds it there instead of reporting the work lost.
    pub mailboxes: Vec<SessionMailbox>,
}

pub struct EventLoopParams {
    pub model: Model,
    pub needs_login: bool,
    pub commands: Vec<CustomCommand>,
    pub sessions: Vec<OpenSession>,
    pub focused: usize,
    pub startup_warnings: Vec<String>,
    pub startup_notice: Option<String>,
    /// Shown in a popup that stays up until dismissed, not a flash.
    pub startup_alert: Option<String>,
    /// Open the session picker, unless a login has to come first.
    pub pick_session: bool,
    pub storage: StateDir,
    /// The same for every generation of the process.
    pub pen: Pen,
    pub ui_config: UiConfig,
    /// What the config asks a new session to run with.
    pub session_defaults: SessionDefaults,
    pub input_history_size: usize,
    /// Caps stderr.log, where the TUI sends fd 2.
    pub max_log_bytes: u64,
    /// Every tab's session runs on it, and it runs the models, the MCP
    /// servers and the commands the user types with `!`.
    pub host: Arc<AttachingHost>,
    pub mcp_config_errors: McpConfigErrors,
    pub exit_on_done: bool,
    /// How long `exit_on_done` waits for background work, `None` for not at all.
    pub background_wait: Option<Duration>,
    pub lua_command_reader: LuaCommandReader,
    pub keymap_reader: KeymapReader,
    pub hint_reader: HintReader,
    pub input_rules_reader: InputRulesReader,
    pub ui_action_rx: UnboundedReceiver<UiAction>,
    pub ui_waker: UiWaker,
    pub lua_event_handle: EventHandle,
    /// What `/trust` would grant and what the `[restricted]` indicator reports.
    pub trust: TrustState,
    /// The mailboxes the generation before handed over, held until this one
    /// registered its own.
    pub handed_over: Vec<SessionMailbox>,
}

/// A waiting session carries what it waits on, so the two cannot disagree,
/// and a status diff also sees one prompt follow another with no gap between
/// them.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum SessionStatus {
    Working,
    NeedsInput(Attention),
    Idle,
}

enum PendingCompletion {
    WaitingForQueueDrain(Notification),
    Due(Notification),
}

#[derive(Default)]
pub(crate) struct RunNotificationState {
    response_candidate: Option<String>,
    pending_completion: Option<PendingCompletion>,
    last_attention: Option<Attention>,
    outcome: Option<ProgramState>,
}

impl RunNotificationState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// New work cancels an `exit_on_done` exit still waiting on its drain.
    fn restart(&mut self, app: &mut App) {
        if self.waiting_for_drain() {
            app.clear_exit_request();
        }
        self.reset();
    }

    /// `event` is of the run the tab follows.
    fn follow(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Steered { item: Some(_), .. } => self.on_prompt_read(),
            SessionEvent::RunStarted {
                cause: RunCause::Prompt { items },
                ..
            } if !items.is_empty() => self.on_prompt_read(),
            SessionEvent::MessageCommitted(committed)
                if committed.message.role == Role::Assistant =>
            {
                self.response_candidate = turn_response(&committed.message);
            }
            // The summary is a reply no message commits.
            SessionEvent::Compaction {
                stage: CompactionStage::Done { summary, .. },
            } => self.response_candidate = normalize_preview(summary),
            SessionEvent::RunEnded { outcome, .. } => {
                self.on_run_ended(matches!(outcome, RunOutcome::Error(_)));
            }
            // A failure no run was open to carry.
            SessionEvent::SessionEnded {
                failure: Some(_), ..
            } => self.on_run_ended(true),
            _ => {}
        }
    }

    /// The tab never heard the events behind `view`, only where they led.
    fn resync(&mut self, view: &SessionView) {
        let last = view.root.transcript.last();
        let reply = last.filter(|told| told.message.role == Role::Assistant);
        self.response_candidate = reply.and_then(|reply| turn_response(&reply.message));
    }

    /// A run starts with a prompt, or takes one at a turn boundary.
    fn on_prompt_read(&mut self) {
        self.response_candidate = None;
        self.pending_completion = None;
        self.outcome = None;
    }

    fn on_run_ended(&mut self, failed: bool) {
        let response = self.response_candidate.take();
        let (outcome, notification) = if failed {
            (ProgramState::Error, Notification::error_completion())
        } else {
            (ProgramState::Done, Notification::TurnComplete { response })
        };
        self.outcome = Some(outcome);
        self.pending_completion = Some(PendingCompletion::WaitingForQueueDrain(notification));
    }

    fn on_drain(&mut self) {
        self.pending_completion = match self.pending_completion.take() {
            Some(PendingCompletion::WaitingForQueueDrain(notification)) => {
                Some(PendingCompletion::Due(notification))
            }
            pending => pending,
        };
    }

    fn on_manual_exit(&mut self) {
        self.pending_completion = None;
    }

    /// True between a run's end and its `Drained`. An exit must
    /// not fire in that window: a queued follow-up may still start a new run.
    pub(crate) fn waiting_for_drain(&self) -> bool {
        matches!(
            self.pending_completion,
            Some(PendingCompletion::WaitingForQueueDrain(_))
        )
    }

    pub(crate) fn reconcile(&mut self, status: &SessionStatus) -> Option<Notification> {
        let settled = *status == SessionStatus::Idle;
        let attention = status.attention();
        let prompt = if attention == self.last_attention.as_ref() {
            None
        } else {
            self.last_attention = attention.cloned();
            attention.cloned().map(Notification::Attention)
        };

        // A turn can end while work goes on, and queued input or a background
        // task may wake the agent again. So the completion waits until the
        // session waits on the user (see `App::is_working`), and new work
        // drops it.
        let completion = match self.pending_completion.take() {
            Some(PendingCompletion::Due(notification)) if settled => Some(notification),
            pending => {
                self.pending_completion = pending;
                None
            }
        };
        prompt.or(completion)
    }
}

impl SessionStatus {
    /// Background work keeps the session working, like the status bar, so a
    /// picker never flashes finished while a result is still to come.
    pub(crate) fn of(app: &App) -> Self {
        match app.attention() {
            Some(attention) => Self::NeedsInput(attention),
            None if app.is_working() => Self::Working,
            None => Self::Idle,
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Working => STATUS_WORKING,
            Self::NeedsInput(_) => STATUS_NEEDS_INPUT,
            Self::Idle => STATUS_IDLE,
        }
    }

    fn attention(&self) -> Option<&Attention> {
        match self {
            Self::NeedsInput(attention) => Some(attention),
            Self::Working | Self::Idle => None,
        }
    }
}

/// One entry of `maki.session.live()`.
fn live_entry(app: &App, focused: bool) -> serde_json::Value {
    let session = &app.state.session;
    let status = SessionStatus::of(app);
    json!({
        "id": session.id,
        "title": session.title,
        "status": status.as_str(),
        "attention": status.attention().map(Attention::message),
        "resumable": session_has_content(session),
        "updated_at": session.updated_at,
        "focused": focused,
    })
}

fn prepend_preamble(preamble: &mut Vec<Message>, mut leading: Vec<Message>) {
    leading.append(preamble);
    *preamble = leading;
}

fn select_notification(
    selected: Option<Notification>,
    candidate: Option<Notification>,
) -> Option<Notification> {
    match (selected, candidate) {
        (Some(current), Some(candidate)) if candidate.is_urgent() && !current.is_urgent() => {
            Some(candidate)
        }
        (selected @ Some(_), _) => selected,
        (None, candidate) => candidate,
    }
}

/// The OSC 7501 kinds stop at permission, question and auth, so the plan
/// menu passes as a question and the package review as a permission.
fn blocked_kind(attention: &Attention) -> BlockedKind {
    match attention {
        Attention::Permission { .. } | Attention::PackReview => BlockedKind::Permission,
        Attention::Question | Attention::PlanReady => BlockedKind::Question,
        Attention::Authentication => BlockedKind::Auth,
    }
}

/// The terminal brings back a single session, and opening an empty tab should
/// not make it forget the one next to it.
fn select_program_resume<'a>(
    mut tabs: impl Iterator<Item = &'a AppSession> + Clone,
    focused: usize,
) -> Option<&'a AppSession> {
    let has_content = |session: &&AppSession| session_has_content(session);
    tabs.clone()
        .nth(focused)
        .filter(has_content)
        .or_else(|| tabs.find(has_content))
}

fn program_state_rank(state: ProgramState) -> u8 {
    match state {
        ProgramState::Idle => 0,
        ProgramState::Done => 1,
        ProgramState::Error => 2,
        ProgramState::Working => 3,
        ProgramState::Blocked(_) => 4,
    }
}

fn select_program_status<T>(
    candidates: impl Iterator<Item = (ProgramState, bool, T)>,
) -> Option<(ProgramState, T)> {
    candidates
        .max_by_key(|&(state, focused, _)| (program_state_rank(state), focused))
        .map(|(state, _, payload)| (state, payload))
}

/// Maki never turns focus reporting on under Windows, so anything that looks
/// like a focus record there is a guess rather than a report.
const TRUSTS_FOCUS_EVENTS: bool = !cfg!(windows);

/// How long input keeps an unproven terminal counting as watched. Short on
/// purpose: suppressing wrongly hides a finished turn, notifying wrongly only
/// costs a bell.
const INPUT_IMPLIES_WATCHING: Duration = Duration::from_secs(30);

/// Whether the user is watching this terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Focus {
    /// No focus report has arrived yet. Terminals that never send one (GNU
    /// screen, tmux without `focus-events on`) stay here for good, and one
    /// never arrives while the user simply keeps the window focused, so
    /// recent input is the only evidence available.
    Unproven {
        last_input: Option<Instant>,
    },
    Focused,
    Unfocused,
}

impl Default for Focus {
    fn default() -> Self {
        Self::Unproven { last_input: None }
    }
}

impl Focus {
    /// A prompt parks the agent on the user, so it rings even while they
    /// watch. A finished turn they can already see is just noise.
    fn allows(self, notification: &Notification) -> bool {
        notification.is_urgent() || !self.is_watched()
    }

    fn is_watched(self) -> bool {
        match self {
            Self::Focused => true,
            Self::Unfocused => false,
            Self::Unproven { last_input } => {
                last_input.is_some_and(|at| at.elapsed() < INPUT_IMPLIES_WATCHING)
            }
        }
    }

    fn report(&mut self, reported: Self) {
        if TRUSTS_FOCUS_EVENTS {
            *self = reported;
        }
    }

    /// Typing proves the user was here just now. It never latches: without a
    /// report to clear it, a terminal that cannot send `FocusLost` would go
    /// quiet for good, so the evidence expires on its own.
    fn note_input(&mut self) {
        match self {
            Self::Unfocused => *self = Self::Focused,
            Self::Unproven { last_input } => *last_input = Some(Instant::now()),
            Self::Focused => {}
        }
    }

    /// An editor, a shell or a suspend eats the focus reports we would have
    /// seen, so assume the user may have walked away.
    fn on_resume(&mut self) {
        match self {
            Self::Focused => *self = Self::Unfocused,
            Self::Unproven { last_input } => *last_input = None,
            Self::Unfocused => {}
        }
    }
}

fn parse_session_id(id: &str) -> Result<MakiId, String> {
    id.parse().map_err(|e: MakiIdParseError| e.to_string())
}

fn parse_mode(mode: &str) -> Result<Mode, String> {
    match mode {
        MODE_BUILD => Ok(Mode::Build),
        MODE_PLAN => Ok(Mode::Plan),
        other => Err(format!("{UNKNOWN_MODE_ERR}, got {other:?}")),
    }
}

/// A tab's end of its session, by where that runs.
pub(crate) enum TabEnd {
    Here(TabSession),
    There(RemoteTab),
}

impl TabEnd {
    fn queue(&self) -> &TabQueue {
        match self {
            Self::Here(session) => &session.queue,
            Self::There(tab) => &tab.queue,
        }
    }

    /// The tab hears no more of the session, and read all it heard.
    fn is_over(&self) -> bool {
        match self {
            Self::Here(session) => {
                session.is_finished() && session.agent_rx.is_empty() && session.host_rx.is_empty()
            }
            Self::There(tab) => tab.is_finished() && tab.host_rx.is_empty(),
        }
    }

    fn why_over(&self) -> Option<&str> {
        match self {
            Self::Here(_) => None,
            Self::There(tab) => tab.why_over(),
        }
    }

    pub(crate) fn here(&self) -> Option<&TabSession> {
        match self {
            Self::Here(session) => Some(session),
            Self::There(_) => None,
        }
    }

    pub(crate) fn here_mut(&mut self) -> Option<&mut TabSession> {
        match self {
            Self::Here(session) => Some(session),
            Self::There(_) => None,
        }
    }
}

/// One tab: a session's UI state and the agent that runs it.
pub(crate) struct SessionTab {
    pub(crate) app: App,
    pub(crate) end: TabEnd,
    /// The prompts another host never got. The user sees them in the chat, and once the
    /// session is over also as maki exits.
    unsent: Vec<String>,
    shell_tx: UnboundedSender<ShellEvent>,
    shell_rx: UnboundedReceiver<ShellEvent>,
    last_status: SessionStatus,
    last_title: String,
    last_tasks: TaskWatch,
    pub(crate) notifications: RunNotificationState,
    /// Since when it is behind what plugins heard, see [`Self::holds_plugins_up`].
    behind_since: Option<Instant>,
}

impl SessionTab {
    pub(crate) fn new(app: App, session: TabSession) -> Self {
        Self::on(app, TabEnd::Here(session))
    }

    fn on(app: App, end: TabEnd) -> Self {
        let (shell_tx, shell_rx) = unbounded_channel::<ShellEvent>();
        let last_title = app.state.session.title.clone();
        Self {
            app,
            end,
            unsent: Vec::new(),
            shell_tx,
            shell_rx,
            last_status: SessionStatus::Idle,
            last_title,
            last_tasks: TaskWatch::default(),
            notifications: RunNotificationState::default(),
            behind_since: None,
        }
    }

    /// Plugins hear of a run end before the tab does. Whatever their handlers ask for waits
    /// until then, so a `TurnEnd` handler that submits a prompt meets an idle tab, and one
    /// that reads the session finds the turn in it.
    pub(crate) fn holds_plugins_up(&mut self, now: Instant) -> bool {
        if self.end.is_over() || self.app.knows_what_plugins_heard() {
            self.behind_since = None;
            return false;
        }
        let behind_since = *self.behind_since.get_or_insert(now);
        now.duration_since(behind_since) < PLUGINS_WAIT
    }

    fn id(&self) -> MakiId {
        self.app.state.session.id
    }

    /// The session and its folder, if the user has a reason to open it again. A run may
    /// have started with no message told yet.
    fn worth_a_return(&self) -> Option<(MakiId, PathBuf)> {
        let session = &self.app.state.session;
        let is_worth = session_has_content(session) || self.app.is_working();
        is_worth.then(|| (session.id, session.cwd.clone().into()))
    }

    #[cfg(test)]
    pub(crate) fn session(&self) -> &TabSession {
        self.end.here().expect(NOT_LIVE_ERR)
    }

    #[cfg(test)]
    pub(crate) fn session_mut(&mut self) -> &mut TabSession {
        self.end.here_mut().expect(NOT_LIVE_ERR)
    }

    fn program_state(&self) -> (ProgramState, Option<String>) {
        match &self.last_status {
            SessionStatus::NeedsInput(attention) => (
                ProgramState::Blocked(blocked_kind(attention)),
                Some(attention.message()),
            ),
            SessionStatus::Working => (ProgramState::Working, None),
            SessionStatus::Idle => (
                self.notifications.outcome.unwrap_or(ProgramState::Idle),
                None,
            ),
        }
    }

    fn reset_run_notifications(&mut self) {
        self.notifications.restart(&mut self.app);
    }

    pub(crate) fn follow(&mut self, update: HostUpdate) -> Vec<Action> {
        if let (TabEnd::There(_), HostUpdate::ItemGone { note, .. }) = (&self.end, &update) {
            let lost = note.iter().cloned();
            self.unsent
                .extend(lost.inspect(|lost| self.app.show_lost(lost)));
        }
        let queue = self.end.queue();
        follow_host(&mut self.app, queue, &mut self.notifications, update)
    }

    /// Sends the run the app just started.
    pub(crate) fn send(&mut self, mut input: AgentInput) {
        self.reset_run_notifications();
        prepend_preamble(&mut input.preamble, self.app.shell.drain_results());
        self.app.send_prompt(QueuedInput {
            text: input.message.clone(),
            input,
            run_id: self.app.run_id,
            displayed: true,
        });
    }

    /// Esc: stops {run_id} and everything queued under it or before it. The
    /// session lives on and takes the next run.
    pub(crate) fn cancel(&mut self, run_id: u64) {
        self.notifications.reset();
        self.end.queue().cancel_through(run_id);
    }

    /// Pushes a compaction to the queue, so a mid-run request lands at the
    /// run's next boundary instead of racing its history.
    pub(crate) fn queue_compact(&mut self, trigger: CompactTrigger) {
        self.reset_run_notifications();
        self.app.queue_compact(trigger);
    }

    /// The tab swapped another session in, which the host runs from here.
    pub(crate) fn attach(&mut self, claimed: Claimed) {
        self.reset_run_notifications();
        if let TabEnd::Here(session) = &mut self.end {
            session.attach(claimed, &mut self.app);
        }
    }

    /// The compaction a plugin asked for, then the run of a pending wake.
    /// `None` when neither is due.
    pub(crate) fn wake(&mut self) -> Option<Vec<Action>> {
        self.app.sync_host();
        let request = self.app.take_requested_compact();
        let compacts = request.is_some();
        if let Some(request) = request {
            self.app.mark_compacting();
            self.queue_compact(CompactTrigger::Requested(request));
        }
        let actions = self.app.start_woken_run();
        (compacts || !actions.is_empty()).then_some(actions)
    }
}

/// What a tab does about an update of its host, short of the actions it
/// returns.
pub(crate) fn follow_host(
    app: &mut App,
    queue: &TabQueue,
    notifications: &mut RunNotificationState,
    update: HostUpdate,
) -> Vec<Action> {
    match update {
        HostUpdate::Session(told) => app.follow(*told, |event| notifications.follow(event)),
        HostUpdate::Resync(resync) => {
            if !resync.attached {
                notifications.resync(&resync.view);
            }
            app.resync(resync);
        }
        HostUpdate::Drained { run_id } => {
            // Also after a run Esc cut: an end the user saw may wait for this.
            notifications.on_drain();
            if app.follows_drain(run_id) {
                app.on_queue_drained();
            }
        }
        HostUpdate::CutElsewhere => app.redraw(),
        HostUpdate::ItemGone { item, note } => {
            app.queue.lose(&item);
            app.settle_status();
            if let Some(note) = note {
                app.flash(note);
            }
        }
        HostUpdate::Config { note } => {
            queue.follow_config(app);
            if let Some(note) = note {
                app.flash(note);
            }
        }
        HostUpdate::Refused { message } => app.flash(message),
        HostUpdate::Btw { id, update } => {
            if !app.btw_update(&id, update) {
                queue.cancel_btw(id);
            }
        }
        HostUpdate::Rewound { context_size } => {
            notifications.restart(app);
            return app.rewound(context_size.unwrap_or(app.state.context_size));
        }
        HostUpdate::RewindTaken(key) => app.settle_rewind(Some(&key)),
        HostUpdate::RewindSkipped { message } => app.rewind_skipped(message),
        HostUpdate::RewindLost { key, message } => app.rewind_lost(&key, message),
        HostUpdate::Ask {
            id,
            subagent,
            permission,
        } => app.host_permission(id, subagent, *permission),
        HostUpdate::Form { id, ask } => app.host_form(id, ask),
        HostUpdate::AskResolved { id, note } => app.ask_resolved(&id, note),
        HostUpdate::SubagentRefused { reason } => app.subagent_refused(&reason),
        HostUpdate::AnswerLost { id } => app.answer_lost(&id),
        HostUpdate::AsksStanding { asks } => app.asks_standing(&asks),
    }
    Vec::new()
}

/// Where the sessions of all tabs run.
enum Backend {
    /// In this process. It runs the models, the MCP servers and the commands typed with
    /// `!` as well.
    Here(Arc<AttachingHost>),
    There(There),
}

/// Another host, over the one connection all tabs share.
struct There {
    host: Arc<RemoteHost>,
    name: Arc<str>,
    link: watch::Receiver<LinkState>,
    /// The user was told that it is out of reach.
    is_away: bool,
}

impl There {
    /// Why a tab hears no more of its session, which `told` says if anything does.
    fn why_over(&self, told: Option<&str>) -> String {
        match &*self.link.borrow() {
            LinkState::Gone(ApiError::Transport { message }) => {
                format!("{}. {GOES_ON}", message.trim_end_matches('.'))
            }
            LinkState::Gone(error) => format!("{error}. {GOES_ON}"),
            LinkState::Up | LinkState::Down { .. } => {
                let why = told.map(|why| format!(": {why}")).unwrap_or_default();
                format!("{IS_OVER_ON} {}{why}. {STARTS_ANOTHER}", self.name)
            }
        }
    }
}

/// Everything needed to bring up a new session runtime after startup.
struct SpawnCtx {
    storage: StateDir,
    ui_config: UiConfig,
    session_defaults: SessionDefaults,
    input_history_size: usize,
    custom_commands: Arc<[CustomCommand]>,
    lua_command_reader: LuaCommandReader,
    keymap_reader: KeymapReader,
    hint_reader: HintReader,
    input_rules_reader: InputRulesReader,
    lua_event_handle: EventHandle,
    mcp_config_errors: McpConfigErrors,
    available_models: Arc<ArcSwapOption<ModelList>>,
    picker_memory: Arc<PickerMemory>,
    storage_writer: Arc<StorageWriter>,
    trust: TrustState,
    backend: Backend,
    model_policy: Arc<ModelPolicy>,
    /// What a session comes up on when its own model will not resolve.
    startup_model: Model,
}

impl SpawnCtx {
    /// `None` if the sessions run on another host. A tab of one never asks for what needs
    /// this, see [`Action::reach`].
    fn here(&self) -> Option<&Arc<AttachingHost>> {
        match &self.backend {
            Backend::Here(host) => Some(host),
            Backend::There(_) => None,
        }
    }

    fn spawn_runtime(
        &self,
        host: &Arc<AttachingHost>,
        open: OpenSession,
        model: &Model,
    ) -> SessionTab {
        let (session, claimed) = open.split();
        let mut app = App::new(
            model,
            session,
            self.storage.clone(),
            Arc::clone(&self.available_models),
            Arc::clone(&self.picker_memory),
            host.mcp_reader(),
            self.mcp_config_errors.clone(),
            self.lua_command_reader.clone(),
            self.keymap_reader.clone(),
            self.hint_reader.clone(),
            self.input_rules_reader.clone(),
            Arc::clone(&self.storage_writer),
            self.ui_config.clone(),
            self.session_defaults,
            self.input_history_size,
            host.permissions(),
            Arc::clone(&self.custom_commands),
            self.lua_event_handle.clone(),
        );
        app.trust = self.trust.clone();
        let session = TabSession::open(
            TabStart::of(&app, claimed),
            self.lua_event_handle.clone(),
            AgentDeps {
                #[cfg(test)]
                mcp_config_errors: self.mcp_config_errors.clone(),
                host: Arc::clone(host),
                connector: None,
            },
        );
        session.apply_to_app(&mut app);
        if app.has_something_to_restore() {
            app.restore_resumed_session();
        }
        SessionTab::new(app, session)
    }

    /// A tab on a session of the other host, which runs it in `cwd`.
    fn tab_there(&self, tab: RemoteTab, view: SessionView, cwd: &Path) -> Result<SessionTab> {
        let Backend::There(there) = &self.backend else {
            return Err(eyre!(NOT_LIVE_ERR));
        };
        let client = Client {
            storage: self.storage.clone(),
            storage_writer: Arc::clone(&self.storage_writer),
            ui_config: self.ui_config.clone(),
            host: Arc::clone(&there.name),
            link: there.link.clone(),
        };
        let app = tab.app(cwd, view, client);
        Ok(SessionTab::on(app, TabEnd::There(tab)))
    }

    /// A session always comes up: on its own model, or on the one the
    /// process started on when its own will not resolve, and then why.
    fn session_model(&self, spec: &str) -> (Model, Option<String>) {
        match resolve_model(&self.model_policy, spec) {
            Ok(model) => (model, None),
            Err(reason) => {
                let chosen = self.startup_model.spec();
                warn!(requested = spec, %chosen, %reason, "session opened on a fallback model");
                (self.startup_model.clone(), Some(reason))
            }
        }
    }
}

/// What a tab shows and the host is asked to run. Only the host connects
/// it, so a provider it cannot reach shows on the session's next run.
fn resolve_model(policy: &ModelPolicy, spec: &str) -> Result<Model, String> {
    if !policy.allows(spec) {
        return Err(format!("{MODEL_POLICY_ERR}: {spec}"));
    }
    Model::from_spec(spec).map_err(|e| format!("{INVALID_MODEL_ERR}: {e}"))
}

/// A plugin polling a slug needs the instance a session is signed in with,
/// whatever tab it is in, so the host answers.
async fn provider_usage_reply(host: Arc<AttachingHost>, slug: String) -> UiReply {
    let provider = host.provider(&slug).await?;
    fetch_provider_usage(provider.as_ref(), &slug).await
}

/// One provider's quota for the `/usage` modal.
async fn provider_quota_for_slug(host: &AttachingHost, slug: &str) -> UsageFetchState {
    match host.usage(slug).await {
        Ok(Some(usage)) => UsageFetchState::Ready(usage),
        Ok(None) => UsageFetchState::Unsupported,
        Err(message) => UsageFetchState::Error(message),
    }
}

pub(crate) struct EventLoop<'t> {
    terminal: &'t mut Tui,
    sessions: Vec<SessionTab>,
    focused: usize,
    /// The `(session, task)` pair whose transcript was on screen last frame.
    last_focus: Option<(MakiId, Arc<str>)>,
    /// The mode `ModeChanged` last announced, one for all tabs.
    last_mode: InputMode,
    focus: Focus,
    notifier: Option<terminal::TerminalNotifier>,
    program_status: Option<ProgramStatusReporter>,
    program_resume: Option<ProgramResumeReporter>,
    ctx: SpawnCtx,
    input: InputReader,
    warn_rx: UnboundedReceiver<String>,
    warn_tx: UnboundedSender<String>,
    models_fetched: Arc<Notify>,
    ui_action_rx: UnboundedReceiver<UiAction>,
    ui_waker: UiWaker,
    /// One package command at a time. The work runs as its own task, so a
    /// second `/packupdate` would otherwise race the first over the same clones
    /// and locks.
    pack: Option<JoinHandle<PackPreparation>>,
    /// The stored session a focus is reading. One at a time, with later
    /// requests in `queued_focus`, so they land in the order they were made,
    /// as they did when each one read inline.
    opening: Option<AbortOnDropHandle<Box<OpenedSession>>>,
    queued_focus: VecDeque<(MakiId, oneshot::Sender<UiReply>)>,
    /// Writes to sessions no tab has open, which shutdown waits for like it
    /// waits for the storage writer.
    stored_writes: TaskTracker,
    /// Whether the cwd was gone last frame, so the flash shows once per loss.
    cwd_lost: bool,
    /// The session another host opens for the tab of `/new` or `/fork`.
    opening_there: Option<OpeningThere>,
    /// The sessions of another host the tabs left, each until its host heard of that.
    /// They end with what the user has to hear.
    left: Vec<JoinHandle<Vec<String>>>,
    /// Quits as the user does.
    stop: CancelToken,
    _model_fetch_task: Option<AbortOnDropHandle<()>>,
}

type OpenedThere = Result<(RemoteTab, SessionView, SessionInfo), ApiError>;

struct OpeningThere {
    from: MakiId,
    /// The session of a fork runs beside the one it came from. A new one takes its place.
    is_fork: bool,
    draft: Option<String>,
    task: Option<AbortOnDropHandle<OpenedThere>>,
}

/// A focus that reads a stored session.
struct PendingFocus {
    reply_tx: oneshot::Sender<UiReply>,
    /// The tab focused when it was asked, the only one it may take over.
    from: MakiId,
}

/// A stored session a focus read off the loop, for the loop to bring up.
struct OpenedSession(PendingFocus, Result<OpenSession, String>);

/// Who hears how a model pick went.
enum PickOrigin {
    /// The model picker or a login, which flash a failure.
    Picker,
    /// `maki.model.set`, whose thinking, fast and context window go on top of
    /// the new model before it answers.
    Lua {
        thinking: Option<String>,
        fast: Option<bool>,
        context_window: Option<Option<u32>>,
        reply_tx: oneshot::Sender<UiReply>,
    },
}

/// A session `maki.session.new` opens in a tab, which answers with its id.
struct CreatedSession {
    open: OpenSession,
    prompt: Option<String>,
    focus: bool,
    reply_tx: oneshot::Sender<UiReply>,
}

/// One item from any of the event loop's sources; `None` from `next_wake`
/// means the wait timed out (animation/idle tick).
enum Wake {
    Input(Event),
    InputGone,
    Ui(UiAction),
    /// Nothing to handle. The tick after every wake is what reads plugin
    /// windows.
    PluginWindow,
    /// Nothing to handle either. The tick takes in what the worker finished
    /// for the chat input.
    Decor,
    Agent(usize, Box<Envelope>),
    Host(usize, HostUpdate),
    Shell(usize, ShellEvent),
    Warn(String),
    Pack(Box<PackPreparation>),
    /// `None` when the read panicked, which dropped its reply.
    SessionOpened(Option<Box<OpenedSession>>),
    ModelsDiscovered,
    /// The way to the other host changed.
    Link,
    /// `None` when the task panicked.
    OpenedThere(Box<Option<OpenedThere>>),
    Stop,
}

/// A value from the channel, or never, once it is closed: a closed channel
/// is not an event.
/// Outside tokio's coop budget: it would report an empty queue after 128
/// envelopes in one poll and end the drain at half of [`DRAIN_BUDGET`].
async fn next_or_pending<T>(rx: &mut UnboundedReceiver<T>) -> T {
    match unconstrained(rx.recv()).await {
        Some(value) => value,
        None => pending().await,
    }
}

/// The running package command's answer, or never, when none is running.
///
/// The handle is only cleared once it has answered, so a `select!` that drops
/// this future for another wake leaves the task in place. A panic still
/// answers, or every later package command would report "already running"
/// until the next `/reload`.
async fn pack_done(pack: &mut Option<JoinHandle<PackPreparation>>) -> PackPreparation {
    let Some(task) = pack else {
        return pending().await;
    };
    let preparation = task
        .await
        .unwrap_or_else(|_| PackPreparation::failed(PACK_PANIC_ERR.to_owned()));
    *pack = None;
    preparation
}

/// What a task answered, `None` when it panicked, or never, when none is
/// running. Cleared only once it answered, like [`pack_done`].
async fn answered<T>(task: &mut Option<AbortOnDropHandle<T>>) -> Option<T> {
    let Some(handle) = task else {
        return pending().await;
    };
    let answer = handle.await.ok();
    *task = None;
    answer
}

/// The session another host opened, or never, while none is asked for.
async fn opened_there(opening: &mut Option<OpeningThere>) -> Option<OpenedThere> {
    match opening {
        Some(opening) => answered(&mut opening.task).await,
        None => pending().await,
    }
}

/// Resolves as the link of another host changes.
async fn link_changed(backend: &mut Backend) {
    if let Backend::There(there) = backend
        && there.link.changed().await.is_ok()
    {
        return;
    }
    pending().await
}

/// Opens what `request` says on `host`, and a tab on it.
async fn open_there(host: Arc<RemoteHost>, request: HostedSession) -> OpenedThere {
    let info = host.open(request).await?;
    let (tab, view) = RemoteTab::open(host, info.id.clone(), info.cwd.clone()).await?;
    Ok((tab, view, info))
}

/// The tab lets go of the session, which goes on. Returns what the user has to hear.
fn leave_there(
    mut app: App,
    tab: RemoteTab,
    unsent: Vec<String>,
) -> impl Future<Output = Vec<String>> {
    let is_over = app.is_over();
    app.stay();
    app.leave();
    let draft = app.kept().draft.text;
    async move {
        let Left { notes, is_told } = tab.leave().await;
        let shown = unsent.into_iter().filter(|_| is_over);
        let draft = Some(draft).filter(|draft| !is_told && !draft.is_empty());
        let draft = draft.map(|draft| format!("{UNSENT_DRAFT}: {draft}"));
        shown.chain(notes).chain(draft).collect()
    }
}

/// The host of a session a tab left holds it until its end is on disk, for
/// seconds when a call ignores the stop. Resolves once it let go, and tells the
/// user what the wait is for.
async fn until_let_go(left: Option<CancelToken>, tell: UnboundedSender<String>) {
    let Some(left) = left else {
        return;
    };
    while timeout(LEAVING_MSG_EVERY, left.cancelled()).await.is_err() {
        let _ = tell.send(LEAVING_MSG.into());
    }
}

/// A session another maki owns is refused here, where it costs a flash, rather
/// than at the first write, after a whole conversation.
async fn open_stored(
    id: MakiId,
    storage: StateDir,
    let_go: impl Future<Output = ()>,
) -> Result<OpenSession, String> {
    let_go.await;
    OpenSession::load_async(id, storage)
        .await
        .map_err(|e| format!("Failed to load session: {e}"))
}

/// A session another process owns is refused as busy. The writer is only
/// borrowed for the moment it takes to queue this, or a shutdown meanwhile
/// could not drain it.
async fn delete_stored(
    id: MakiId,
    writer: Weak<StorageWriter>,
    let_go: impl Future<Output = ()>,
    done: impl FnOnce(Result<(), SessionError>) + Send + 'static,
) {
    let_go.await;
    if let Some(writer) = writer.upgrade() {
        writer.delete(id, None, done);
    }
}

/// The first agent envelope, host update or shell event from any session.
async fn session_wake(sessions: &mut [SessionTab]) -> Wake {
    let waits: Vec<LocalBoxFuture<'_, Wake>> = sessions
        .iter_mut()
        .enumerate()
        .flat_map(|(i, rt)| {
            let shell_rx = &mut rt.shell_rx;
            let (agent_rx, host_rx) = match &mut rt.end {
                TabEnd::Here(session) => (Some(&mut session.agent_rx), &mut session.host_rx),
                TabEnd::There(tab) => (None, &mut tab.host_rx),
            };
            [
                Box::pin(async move {
                    match agent_rx {
                        Some(agent_rx) => Wake::Agent(i, Box::new(next_or_pending(agent_rx).await)),
                        None => pending().await,
                    }
                }) as LocalBoxFuture<'_, Wake>,
                Box::pin(async move { Wake::Host(i, next_or_pending(host_rx).await) }),
                Box::pin(async move {
                    match shell_rx.recv().await {
                        Some(event) => Wake::Shell(i, event),
                        None => pending().await,
                    }
                }),
            ]
        })
        .collect();
    if waits.is_empty() {
        return pending().await;
    }
    select_all(waits).await.0
}

struct BackgroundModels {
    available: Arc<ArcSwapOption<ModelList>>,
    warn_rx: UnboundedReceiver<String>,
    warn_tx: UnboundedSender<String>,
    models_fetched: Arc<Notify>,
    task: AbortOnDropHandle<()>,
}

/// The one way discovery starts, so startup and `/models refresh` cannot drift
/// apart. It only reports that it finished and leaves rebuilding to the UI
/// thread, over a `Notify` so the loop wakes on it instead of noticing at the
/// next tick. It keeps one permit, which collapses overlapping fetches into a
/// single rebuild.
fn fetch_models(
    available: Arc<ArcSwapOption<ModelList>>,
    host: Arc<AttachingHost>,
    warn_tx: UnboundedSender<String>,
    models_fetched: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        host.fetch_models(|list, warning| {
            if let Some(warning) = warning {
                let _ = warn_tx.send(warning);
            }
            available.store(Some(Arc::new(list)));
        })
        .await;
        models_fetched.notify_one();
    })
}

fn spawn_model_fetch(host: Arc<AttachingHost>) -> BackgroundModels {
    let available: Arc<ArcSwapOption<ModelList>> = Arc::new(ArcSwapOption::empty());
    let (warn_tx, warn_rx) = unbounded_channel::<String>();
    let models_fetched = Arc::new(Notify::new());
    let task = AbortOnDropHandle::new(fetch_models(
        Arc::clone(&available),
        host,
        warn_tx.clone(),
        Arc::clone(&models_fetched),
    ));
    BackgroundModels {
        available,
        warn_rx,
        warn_tx,
        models_fetched,
        task,
    }
}

/// Applies the config theme before the warmup thread spawns, or warmup could bake the syntax
/// palette from the old theme. It is not persisted, so the user's saved pick survives.
fn apply_theme(ui_config: &UiConfig, warnings: &mut Vec<String>) {
    let Some(pair) = &ui_config.theme else {
        return;
    };
    let background = appearance::background();
    if pair.follows_background() && background.is_none() {
        warnings.push(RESTART_FOR_BACKGROUND.to_owned());
    }
    let name = pair.name(background == Some(Background::Light));
    match crate::theme::load_by_name(name) {
        Ok(theme) => crate::theme::set(theme),
        Err(e) => warnings.push(format!("config ui.theme: {e}")),
    }
}

fn warm_up() {
    static PROCESS_WARMUP: std::sync::Once = std::sync::Once::new();
    PROCESS_WARMUP.call_once(|| {
        maki_highlight::pool::spawn(crate::highlight::warmup);
        crate::update::spawn_check();
    });
}

/// What wakes an event loop beside its terminal and its tabs.
struct Sources {
    warn_rx: UnboundedReceiver<String>,
    warn_tx: UnboundedSender<String>,
    models_fetched: Arc<Notify>,
    ui_action_rx: UnboundedReceiver<UiAction>,
    ui_waker: UiWaker,
    stop: CancelToken,
    model_fetch_task: Option<AbortOnDropHandle<()>>,
}

impl<'t> EventLoop<'t> {
    pub(crate) async fn new(terminal: &'t mut Tui, params: EventLoopParams) -> Result<Self> {
        let EventLoopParams {
            model,
            needs_login,
            commands,
            sessions,
            focused,
            mut startup_warnings,
            startup_notice,
            startup_alert,
            pick_session,
            storage,
            pen,
            ui_config,
            session_defaults,
            input_history_size,
            max_log_bytes: _,
            host,
            mcp_config_errors,
            exit_on_done,
            background_wait,
            lua_command_reader,
            keymap_reader,
            hint_reader,
            input_rules_reader,
            ui_action_rx,
            ui_waker,
            lua_event_handle,
            trust,
            handed_over,
        } = params;
        apply_theme(&ui_config, &mut startup_warnings);
        warm_up();

        let model_policy = Arc::clone(host.model_policy());
        let bg = spawn_model_fetch(Arc::clone(&host));
        let writer = StorageWriter::with_pen(pen, storage.clone(), bg.warn_tx.clone());
        let storage_writer = Arc::new(writer);
        host.save_through(&storage_writer);

        let recent_models = read_recents(&storage)
            .into_iter()
            .filter(|spec| model_policy.allows(spec))
            .collect();
        let picker_memory = PickerMemory::new(recent_models, read_expanded_providers(&storage));
        let ctx = SpawnCtx {
            backend: Backend::Here(Arc::clone(&host)),
            model_policy,
            storage,
            ui_config,
            session_defaults,
            input_history_size,
            custom_commands: Arc::from(commands),
            lua_command_reader,
            keymap_reader,
            hint_reader,
            input_rules_reader,
            lua_event_handle,
            mcp_config_errors,
            available_models: bg.available,
            picker_memory: Arc::new(picker_memory),
            storage_writer,
            trust,
            startup_model: model,
        };

        let mut runtimes: Vec<SessionTab> = sessions
            .into_iter()
            .map(|open| {
                let (model, reason) = ctx.session_model(&open.session.model);
                let mut rt = ctx.spawn_runtime(&host, open, &model);
                if let Some(reason) = reason {
                    rt.app.flash(reason);
                }
                rt
            })
            .collect();
        drop(handed_over);
        if runtimes.is_empty() {
            return Err(eyre!("event loop needs at least one session"));
        }
        let focused = focused.min(runtimes.len() - 1);
        let app = &mut runtimes[focused].app;
        if exit_on_done {
            app.exit_when_done(background_wait);
        }
        if needs_login {
            app.login_picker.open(app.storage.clone());
        } else if pick_session {
            let command = ParsedCommand {
                name: SESSIONS_COMMAND.into(),
                args: SESSIONS_ON_LATEST.into(),
                bang: false,
            };
            app.execute_command(command, 0);
        }
        if !ctx.mcp_config_errors.is_empty() {
            let msg = format!("MCP config error: {}", ctx.mcp_config_errors);
            app.queue_flash(msg);
        }
        if let Some(notice) = startup_notice {
            app.queue_flash(notice);
        }
        for warning in startup_warnings {
            app.queue_flash(warning);
        }
        if let Some(alert) = startup_alert {
            app.open_alert(alert);
        }

        let sources = Sources {
            warn_rx: bg.warn_rx,
            warn_tx: bg.warn_tx,
            models_fetched: bg.models_fetched,
            ui_action_rx,
            ui_waker,
            stop: CancelToken::none(),
            model_fetch_task: Some(bg.task),
        };
        Self::on(terminal, ctx, runtimes, focused, sources).await
    }

    /// On a session another host runs, with `tab` and `view` as [`RemoteTab::open`]
    /// returned them. Nothing of this machine's stack is there: no plugin, no provider and
    /// no session file.
    pub(crate) async fn there(
        terminal: &'t mut Tui,
        params: RemoteParams,
        (tab, view): (RemoteTab, SessionView),
    ) -> Result<Self> {
        let RemoteParams {
            host,
            name,
            session,
            asked_yolo,
            storage,
            ui_config,
            max_log_bytes: _,
            stop,
        } = params;
        let mut warnings = Vec::new();
        apply_theme(&ui_config, &mut warnings);
        warm_up();
        let (warn_tx, warn_rx) = unbounded_channel();
        let writer = StorageWriter::with_pen(Pen::default(), storage.clone(), warn_tx.clone());
        let there = There {
            link: host.link(),
            host,
            name: name.into(),
            is_away: false,
        };
        let ctx = SpawnCtx {
            backend: Backend::There(there),
            model_policy: Arc::default(),
            storage,
            ui_config,
            session_defaults: SessionDefaults::default(),
            input_history_size: 0,
            custom_commands: Arc::from([]),
            lua_command_reader: LuaCommandReader::empty(),
            keymap_reader: KeymapReader::empty(),
            hint_reader: HintReader::empty(),
            input_rules_reader: InputRulesReader::empty(),
            lua_event_handle: EventHandle::detached(),
            mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
            available_models: Arc::default(),
            picker_memory: Arc::default(),
            storage_writer: Arc::new(writer),
            trust: TrustState::Inert,
            startup_model: unknown_model(""),
        };
        let mut rt = ctx.tab_there(tab, view, &session.cwd)?;
        if asked_yolo {
            rt.app.check_yolo_taken();
        }
        for warning in warnings {
            rt.app.queue_flash(warning);
        }
        let sources = Sources {
            warn_rx,
            warn_tx,
            models_fetched: Arc::default(),
            ui_action_rx: unbounded_channel().1,
            ui_waker: UiWaker::default(),
            stop,
            model_fetch_task: None,
        };
        Self::on(terminal, ctx, vec![rt], 0, sources).await
    }

    async fn on(
        terminal: &'t mut Tui,
        ctx: SpawnCtx,
        sessions: Vec<SessionTab>,
        focused: usize,
        sources: Sources,
    ) -> Result<Self> {
        let Sources {
            warn_rx,
            warn_tx,
            models_fetched,
            ui_action_rx,
            ui_waker,
            stop,
            model_fetch_task,
        } = sources;
        let ui_config = &ctx.ui_config;
        let notifier = terminal::TerminalNotifier::new(ui_config.notifications).await;
        let program_status = ui_config.program_status.then(ProgramStatusReporter::new);
        // The command a terminal would run again is one for this machine.
        let program_resume = match &ctx.backend {
            Backend::Here(host) => ProgramResumeReporter::new(host.config()),
            Backend::There(_) => None,
        };
        Ok(Self {
            terminal,
            sessions,
            focused,
            last_focus: None,
            last_mode: InputMode::Insert,
            focus: Focus::default(),
            notifier,
            program_status,
            program_resume,
            ctx,
            input: InputReader::new().context("watch terminal input")?,
            warn_rx,
            warn_tx,
            models_fetched,
            ui_action_rx,
            ui_waker,
            pack: None,
            opening: None,
            queued_focus: VecDeque::new(),
            stored_writes: TaskTracker::new(),
            cwd_lost: false,
            opening_there: None,
            left: Vec::new(),
            stop,
            _model_fetch_task: model_fetch_task,
        })
    }

    fn focused_app(&mut self) -> &mut App {
        &mut self.sessions[self.focused].app
    }

    fn paint(&mut self) -> Result<()> {
        let app = &mut self.sessions[self.focused].app;
        present(self.terminal, |frame| {
            let position = app.view(frame);
            if app.ui_config.transparent_background {
                crate::theme::clear_background(frame.buffer_mut());
            }
            color_compat::downgrade_if_needed(frame.buffer_mut());
            position.map(|position| Caret {
                position,
                shown: app.shows_terminal_cursor(),
                style: app.cursor_style().map(cursor_style),
            })
        })?;
        Ok(())
    }

    pub(crate) async fn run(mut self, initial_prompt: Option<String>) -> Result<ShutdownReport> {
        let result = self.serve(initial_prompt).await;
        // Fatal errors still save every session and drain the storage
        // writer before the process exits. The binary stops MCP after.
        let report = self.shutdown().await;
        result.map(|()| report)
    }

    /// [`Self::run`] on the sessions of another host, which the tabs leave as they are.
    pub(crate) async fn run_there(mut self, initial_prompt: Option<String>) -> LeftRemote {
        let result = self.serve(initial_prompt).await;
        self.leave(result).await
    }

    async fn serve(&mut self, initial_prompt: Option<String>) -> Result<()> {
        if let Some(prompt) = initial_prompt {
            let sub = Submission {
                text: prompt,
                images: Vec::new(),
            };
            let actions = self.focused_app().handle_submit(sub);
            self.dispatch(self.focused, actions);
        }
        // The first frame always paints. After that only a poller, an event or
        // an animation tick owes another.
        let mut dirty = Dirty::YES;
        // Every streamed token of every subagent is an event, so painting per
        // event would scale with how many of them stream. A frame owed sooner
        // than `FRAME_BUDGET` after the last one waits out the rest, and the
        // events meanwhile land in it. A keypress never waits.
        let mut last_paint: Option<Instant> = None;
        let mut input_owed = false;
        loop {
            dirty |= self.tick();
            match self.drain_channels().await {
                Ok((d, input)) => {
                    dirty |= d;
                    input_owed |= input;
                }
                Err(e) => break Err(e),
            }
            for rt in &self.sessions {
                rt.app.sync_host();
            }
            let paint_in = last_paint.map_or(Duration::ZERO, |at| {
                FRAME_BUDGET.saturating_sub(at.elapsed())
            });
            if (input_owed || paint_in.is_zero()) && dirty.take() {
                if let Err(e) = self.paint() {
                    break Err(e);
                }
                last_paint = Some(Instant::now());
                input_owed = false;
            }

            if let Some(i) = self.sessions.iter().position(|rt| {
                rt.app.exit_request != ExitRequest::None
                    && !rt.notifications.waiting_for_drain()
                    && !rt.app.awaits_background(Instant::now())
            }) {
                // A result settling since the drain above both clears its
                // receipt and wakes the session, so the wake is claimed after
                // the read: its run goes first, and that run's drain exits.
                if self.sessions[i].app.exits_on_done() {
                    dirty |= self.start_woken_runs();
                }
                if self.sessions[i].app.exit_request != ExitRequest::None {
                    // A backgrounded session can finish an `exit_on_done` turn.
                    // Focus it so shutdown reports its exit code and id.
                    self.set_focused(i);
                    self.emit_notifications();
                    break Ok(());
                }
            }

            // Sleeping a whole frame instead of a fraction of one is what
            // makes a spinner cost 12 paints a second instead of 62.
            // A frame owed but held back sleeps until it may paint. Waking for
            // the cadence first only spins: a stale clock asks for zero until
            // a paint redraws it.
            let cadence = self.sessions[self.focused].app.cadence();
            let wait = if dirty == Dirty::NO {
                cadence.frame().unwrap_or(IDLE_POLL)
            } else {
                paint_in
            };
            match self.next_wake(wait).await {
                // Any event can change the screen, so paint after handling it
                // rather than asking every handler to prove it did.
                Some(wake) => {
                    dirty = Dirty::YES;
                    input_owed |= matches!(wake, Wake::Input(_));
                    if let Err(e) = self.handle_wake(wake) {
                        break Err(e);
                    }
                }
                // Only the clock moved, so motion alone owes the frame. The
                // cadence is the one from before the sleep, so motion that
                // just stopped still gets a last paint to clear itself off
                // the screen.
                None => dirty |= Dirty::from(cadence.moves()),
            }
        }
    }

    /// Wait for the next event from any source, or time out so animations
    /// and periodic polls keep running.
    async fn next_wake(&mut self, wait: Duration) -> Option<Wake> {
        timeout(wait, self.wake()).await.ok()
    }

    /// An event that is already pending, checked once. A zero timeout would
    /// still arm a timer and wait for its next tick. A `select!` rather than
    /// `now_or_never`, so the poll carries the loop's own waker: crossterm's
    /// reader thread keeps whatever waker it is first polled with.
    async fn pending_wake(&mut self) -> Option<Wake> {
        tokio::select! {
            biased;
            wake = self.wake() => Some(wake),
            () = ready(()) => None,
        }
    }

    /// Terminal input first, then plugin UI actions, then the rest, so a
    /// keypress is never queued behind a burst of agent events.
    async fn wake(&mut self) -> Wake {
        let now = Instant::now();
        let tabs = self.sessions.iter_mut();
        let behind = tabs.map(|tab| tab.holds_plugins_up(now));
        let hears_plugins = behind.filter(|&holds_up| holds_up).count() == 0;
        tokio::select! {
            biased;
            event = self.input.next() => event.map_or(Wake::InputGone, Wake::Input),
            action = next_or_pending(&mut self.ui_action_rx), if hears_plugins => Wake::Ui(action),
            () = self.ui_waker.woken() => Wake::PluginWindow,
            () = decor_worker::wakes().woken() => Wake::Decor,
            Some(warning) = self.warn_rx.recv() => Wake::Warn(warning),
            preparation = pack_done(&mut self.pack) => Wake::Pack(Box::new(preparation)),
            answer = answered(&mut self.opening) => Wake::SessionOpened(answer),
            () = self.models_fetched.notified() => Wake::ModelsDiscovered,
            () = link_changed(&mut self.ctx.backend) => Wake::Link,
            opened = opened_there(&mut self.opening_there) => Wake::OpenedThere(Box::new(opened)),
            () = self.stop.cancelled() => Wake::Stop,
            wake = session_wake(&mut self.sessions) => wake,
        }
    }

    fn handle_wake(&mut self, wake: Wake) -> Result<()> {
        match wake {
            Wake::Input(ev) => self.handle_input(ev),
            Wake::InputGone => return Err(eyre!("terminal input reader stopped")),
            Wake::Ui(action) => self.handle_ui_action(action),
            Wake::PluginWindow | Wake::Decor => {}
            Wake::Agent(i, envelope) => self.sessions[i].app.record(*envelope),
            Wake::Host(i, update) => self.handle_host(i, update),
            Wake::Shell(i, event) => self.sessions[i].app.handle_shell_event(event),
            Wake::Warn(warning) => self.focused_app().flash(warning),
            Wake::Pack(preparation) => self.finish_pack(*preparation),
            Wake::SessionOpened(answer) => self.finish_open(answer),
            Wake::ModelsDiscovered => self.rebuild_models(),
            Wake::Link => self.note_link(),
            Wake::OpenedThere(opened) => self.finish_open_there(*opened),
            Wake::Stop => {
                self.stop = CancelToken::none();
                let rt = &mut self.sessions[self.focused];
                rt.app.exit_request = ExitRequest::Success;
                rt.notifications.on_manual_exit();
            }
        }
        Ok(())
    }

    /// One `getcwd` a frame, so a deleted directory is reported before it
    /// surfaces as an unrelated "no such file". The frame that flashes owes a
    /// paint, or an idle loop lets it expire unseen.
    fn watch_cwd(&mut self) -> Dirty {
        // The sessions of another host do not run in the folder of this process.
        if self.ctx.here().is_none() {
            return Dirty::NO;
        }
        let lost = std::env::current_dir().is_err();
        if lost == self.cwd_lost {
            return Dirty::NO;
        }
        self.cwd_lost = lost;
        if !lost {
            return Dirty::NO;
        }
        self.focused_app().flash(CWD_GONE_FLASH.into());
        Dirty::YES
    }

    /// Only the focused session is drawn, so only it can owe a frame; focusing
    /// another is an event, and events always repaint. The rest get
    /// [`App::tick_background`].
    fn tick(&mut self) -> Dirty {
        let mut dirty = self.watch_cwd();
        // A quit ends the whole process, so each session's double press
        // counts the background tasks of all of them.
        let running: usize = self
            .sessions
            .iter()
            .map(|rt| rt.app.background_here())
            .sum();
        for rt in &mut self.sessions {
            rt.app.background_elsewhere = running - rt.app.background_here();
        }
        for (i, rt) in self.sessions.iter_mut().enumerate() {
            if i == self.focused {
                dirty |= rt.app.tick();
            } else {
                rt.app.tick_background();
            }
        }
        // A plan form row outlives the key press that picked it: its handler
        // runs on the Lua thread, and the built-in outcome the row kept
        // follows only once that answers.
        for i in 0..self.sessions.len() {
            let actions = std::mem::take(&mut self.sessions[i].app.pending_actions);
            self.dispatch(i, actions);
        }
        self.replay_typeahead();
        self.end_lost_sessions();
        self.drop_unwanted_opening();
        dirty
    }

    fn handle_host(&mut self, idx: usize, update: HostUpdate) {
        let actions = self.sessions[idx].follow(update);
        self.dispatch(idx, actions);
    }

    /// Also reports whether a keypress was handled, so its frame skips the
    /// `FRAME_BUDGET` wait like one the loop woke for.
    async fn drain_channels(&mut self) -> Result<(Dirty, bool)> {
        let mut dirty = Dirty::NO;
        let mut input = false;
        // Leftovers beyond the budget are picked up right after the next draw.
        for _ in 0..DRAIN_BUDGET {
            match self.pending_wake().await {
                Some(wake) => {
                    input |= matches!(wake, Wake::Input(_));
                    self.handle_wake(wake)?;
                    dirty = Dirty::YES;
                }
                None => break,
            }
        }

        // Only an announcer for Lua, not a second authority. Diffing is the
        // sturdiest way to fire the autocmd however the model got changed.
        for rt in &mut self.sessions {
            rt.app.refresh();
            rt.app.emit_model_change();
        }

        // These only fire Lua autocmds. Anything a handler does comes back
        // as a `UiAction` on the next wake, which repaints then.
        self.emit_focus_changes();
        self.sessions[self.focused]
            .app
            .announce_mode(&mut self.last_mode);
        dirty |= self.start_woken_runs();
        self.emit_status_changes();
        self.emit_title_changes();
        for rt in &mut self.sessions {
            rt.app.settle_stranded_parts();
        }
        self.emit_task_changes();
        self.emit_notifications();
        self.emit_program_status();
        self.emit_program_resume();
        // An `exit_on_done` exit waits on `Drained`. A dead host task can
        // never send it, so fail instead of hanging forever.
        if let Some(runtime) = self.sessions.iter().find(|rt| {
            rt.app.exit_request != ExitRequest::None
                && rt.notifications.waiting_for_drain()
                && rt.end.is_over()
        }) {
            return Err(eyre!(
                "agent for session {} stopped before queue drain",
                runtime.id()
            ));
        }
        Ok((dirty, input))
    }

    fn handle_ui_action(&mut self, action: UiAction) {
        match action {
            UiAction::Flash(msg) => {
                self.focused_app().flash(msg);
            }
            UiAction::SetWindowTitle(title) => {
                if let Err(error) = terminal::set_window_title(&title) {
                    warn!(%error, "failed to set window title");
                }
            }
            UiAction::OpenEditor { path, reply_tx } => {
                let code = self.open_editor(self.focused, &path);
                let _ = reply_tx.send(code);
            }
            UiAction::OpenWin {
                session,
                buf,
                config,
                focus,
                event_tx,
                cmd_rx,
            } => {
                let Some(idx) = self.tab_of(session) else {
                    debug!(session = ?session, "open_win for a session open in no tab, closed");
                    let _ = event_tx.send(WinEvent::Close);
                    return;
                };
                self.sessions[idx]
                    .app
                    .float_mgr
                    .open(buf, config, focus, event_tx, cmd_rx);
            }
            UiAction::Session { req, reply_tx } => {
                self.handle_session_request(req, reply_tx);
            }
            UiAction::ExportSession { id, reply_tx } => match self.position(id) {
                Some(idx) => {
                    let _ = reply_tx.send(Ok(self.sessions[idx].app.export()));
                }
                None => self
                    .answer_from_disk(id, reply_tx, |session| Ok(SessionExport::stored(session))),
            },
            UiAction::Model { req, reply_tx } => self.handle_model_request(req, reply_tx),
            UiAction::ProviderUsage { slug, reply_tx } => {
                let Some(host) = self.ctx.here().cloned() else {
                    return;
                };
                tokio::spawn(async move {
                    let _ = reply_tx.send(provider_usage_reply(host, slug).await);
                });
            }
            UiAction::Input { req, reply_tx } => {
                let (reply, actions) = self.handle_input_request(req);
                let _ = reply_tx.send(reply);
                self.dispatch(self.focused, actions);
            }
            UiAction::Task { req, reply_tx } => {
                let _ = reply_tx.send(self.handle_task_request(req));
            }
            UiAction::Plan { req, reply_tx } => {
                let _ = reply_tx.send(self.handle_plan_request(req));
            }
            UiAction::WinSaveView { reply_tx } => {
                let _ = reply_tx.send(self.focused_app().win_view());
            }
            UiAction::WinRestView { scroll_top } => {
                self.focused_app().scroll_to_row(scroll_top);
            }
            // Answered before dispatching, which can hold the loop for as long
            // as `$EDITOR` is open.
            UiAction::Builtin {
                action,
                caller,
                reply_tx,
            } => {
                let (handled, actions) = self.focused_app().run_action(action, Some(&caller));
                let _ = reply_tx.send(handled);
                self.dispatch(self.focused, actions);
            }
            // Only the focused tab can be holding keys. A tab that loses focus
            // hands them over in `set_focused`.
            UiAction::KeybindDone(ticket) => {
                let actions = self.focused_app().keybind_done(ticket);
                self.dispatch(self.focused, actions);
                self.replay_typeahead();
            }
            UiAction::KeybindFallback(ticket) => {
                let actions = self.focused_app().keybind_fallback(ticket);
                self.dispatch(self.focused, actions);
            }
            UiAction::PluginUnloaded(plugin) => {
                for rt in &mut self.sessions {
                    rt.app.clear_plugin_marks(&plugin);
                }
            }
            UiAction::ChatItem { session, item } => {
                // A straggler after `/new` finds no tab and is dropped.
                if let Some(rt) = self.sessions.iter_mut().find(|rt| rt.id() == session) {
                    rt.app.handle_chat_item(&item);
                }
            }
            UiAction::RunCommand {
                cmdline,
                depth,
                caller,
                reply_tx,
            } => {
                // Answer before dispatching: the caller only waits on the name
                // resolving, and dispatch may take a while (or exit the app).
                match self.focused_app().run_cmdline(&cmdline, depth, &caller) {
                    Ok(actions) => {
                        let _ = reply_tx.send(Ok(()));
                        self.dispatch(self.focused, actions);
                    }
                    Err(e) => {
                        warn!(cmdline, depth, error = %e, "run_command refused");
                        let _ = reply_tx.send(Err(e));
                    }
                }
            }
            // The end of the call comes on the session's stream.
            UiAction::PluginTaskEvent { .. } => {}
        }
    }

    /// Exits with the editor's status code; `-1` (flashed on the session's
    /// app) when the editor could not be launched.
    fn open_editor(&mut self, idx: usize, path: &std::path::Path) -> i32 {
        let result = {
            let _pause = self.input.pause();
            terminal::open_in_editor(path, self.terminal)
        };
        self.focus.on_resume();
        match result {
            Ok(code) => code,
            Err(e) => {
                self.sessions[idx].app.flash(e);
                -1
            }
        }
    }

    fn emit_status_changes(&mut self) {
        let handle = &self.ctx.lua_event_handle;
        for (i, rt) in self.sessions.iter_mut().enumerate() {
            let status = SessionStatus::of(&rt.app);
            if status == rt.last_status {
                continue;
            }
            rt.last_status = status;
            handle.fire(
                Some(&rt.id()),
                HostEvent::SessionStatusChanged {
                    title: &rt.app.state.session.title,
                    status: rt.last_status.as_str(),
                    attention: rt.last_status.attention().map(Attention::message),
                    focused: i == self.focused,
                },
            );
        }
    }

    /// `/rename` and title auto-generation change the title without touching
    /// the status diff above, so the title gets its own diff per frame.
    fn emit_title_changes(&mut self) {
        let handle = &self.ctx.lua_event_handle;
        for (i, rt) in self.sessions.iter_mut().enumerate() {
            if rt.app.state.session.title == rt.last_title {
                continue;
            }
            rt.last_title = rt.app.state.session.title.clone();
            handle.fire(
                Some(&rt.id()),
                HostEvent::SessionTitleChanged {
                    title: &rt.last_title,
                    focused: i == self.focused,
                },
            );
        }
    }

    /// One diff per frame covers every path that finishes, cancels or errors a
    /// chat, so none of them has to remember to fire an event.
    fn emit_task_changes(&mut self) {
        let handle = &self.ctx.lua_event_handle;
        for rt in &mut self.sessions {
            let session_id = rt.app.state.session.id;
            rt.last_tasks
                .diff(session_id, rt.app.task_states(), |task| {
                    handle.fire(
                        Some(&session_id),
                        HostEvent::TaskStatusChanged {
                            id: task.id,
                            name: task.name,
                            status: task.status.into(),
                            plugin: task.plugin.map(|plugin| &**plugin),
                        },
                    );
                });
        }
    }

    /// Called only after the cancel went out, so a handler that checks
    /// `maki.agent.list()` already finds a stopped plugin task gone.
    fn emit_task_stopped(&self, idx: usize, id: &str, plugin: Option<&str>) {
        self.ctx.lua_event_handle.fire(
            Some(&self.sessions[idx].app.state.session.id),
            HostEvent::TaskStopped { id, plugin },
        );
    }

    fn emit_notifications(&mut self) {
        let Some(notifier) = &self.notifier else {
            return;
        };
        let mut selected = None;
        for rt in &mut self.sessions {
            let candidate = rt.notifications.reconcile(&SessionStatus::of(&rt.app));
            selected = select_notification(selected, candidate);
        }
        if let Some(notification) = selected.filter(|n| self.focus.allows(n))
            && let Err(error) = notifier.notify(&notification.message(), notification.reason())
        {
            warn!(notifier = ?notifier.notifier(), %error, "terminal notifications disabled after write failure");
            self.notifier = None;
        }
    }

    fn clear_program_status(&mut self) {
        if let Some(reporter) = &mut self.program_status
            && let Err(error) = reporter.clear()
        {
            warn!(%error, "failed to clear program status");
        }
    }

    fn emit_program_status(&mut self) {
        let Some(reporter) = &mut self.program_status else {
            return;
        };
        let focused = self.focused;
        let candidates = self.sessions.iter().enumerate().map(|(i, rt)| {
            let (state, msg) = rt.program_state();
            (
                state,
                i == focused,
                (rt.app.state.session.title.as_str(), msg),
            )
        });
        let Some((state, (title, msg))) = select_program_status(candidates) else {
            return;
        };
        if let Err(error) = reporter.report(state, title, msg.as_deref()) {
            warn!(%error, "program status reporting disabled after write failure");
            self.program_status = None;
        }
    }

    fn emit_program_resume(&mut self) {
        if let Some(reporter) = &mut self.program_resume {
            let tabs = self.sessions.iter().map(|rt| &*rt.app.state.session);
            let session = select_program_resume(tabs, self.focused);
            // `/cd` moves the whole process, but `session.cwd` only of its tab.
            let cwd = std::env::current_dir().ok();
            let cwd = cwd.as_ref().map(|cwd| cwd.to_string_lossy());
            reporter.report(
                session.map(|session| (session.id, cwd.as_deref().unwrap_or(&session.cwd))),
            );
        }
    }

    /// One diff per frame covers the session picker, the chat cycling keys
    /// and `maki.task.focus`, so none of them has to remember to fire an
    /// event. A session switch is a task switch too, so `TaskFocusChanged`
    /// always follows `SessionFocusChanged`.
    ///
    /// A switch also republishes the input the newly focused tab holds. Only
    /// the focused session ticks, so a background tab never diffs its own
    /// input, and without the announcement a handler keeps acting on the text
    /// of the tab it came from.
    fn emit_focus_changes(&mut self) {
        let rt = &self.sessions[self.focused];
        let current = (rt.id(), rt.app.active_task_id());
        if self.last_focus.as_ref() == Some(&current) {
            return;
        }
        let previous_session = self.last_focus.replace(current.clone()).map(|(id, _)| id);
        let (session_id, task_id) = current;
        let switched = previous_session.is_some() && previous_session != Some(session_id);
        let eh = &self.ctx.lua_event_handle;
        if previous_session != Some(session_id) {
            eh.fire(
                Some(&session_id),
                HostEvent::SessionFocusChanged {
                    previous_session_id: previous_session.map(|id| id.to_string()),
                },
            );
        }
        eh.fire(
            Some(&session_id),
            HostEvent::TaskFocusChanged { id: &task_id },
        );
        if switched {
            self.focused_app().announce_input();
        }
    }

    fn start_woken_runs(&mut self) -> Dirty {
        let mut dirty = Dirty::NO;
        for index in 0..self.sessions.len() {
            if let Some(actions) = self.sessions[index].wake() {
                self.dispatch(index, actions);
                dirty = Dirty::YES;
            }
        }
        dirty
    }

    /// `List` replies from a background task (the scan can be slow); every
    /// other request is answered synchronously by the event loop, which owns
    /// the live runtimes.
    fn handle_session_request(&mut self, req: SessionRequest, reply_tx: oneshot::Sender<UiReply>) {
        match req {
            SessionRequest::List => {
                let storage = self.ctx.storage.clone();
                spawn_blocking(move || {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    let reply = AppSession::list(&cwd.to_string_lossy(), &storage)
                        .map_err(|e| e.to_string())
                        .and_then(|list| serde_json::to_value(list).map_err(|e| e.to_string()));
                    let _ = reply_tx.send(reply);
                });
            }
            // Deletes run on the storage writer thread after any queued
            // flushes, so the loop never blocks on disk and a queued save
            // cannot resurrect the files.
            SessionRequest::Delete { id } => {
                let id = match parse_session_id(&id) {
                    Ok(id) => id,
                    Err(e) => {
                        let _ = reply_tx.send(Err(e));
                        return;
                    }
                };
                let open = self.position(id);
                if open == Some(self.focused) {
                    let _ = reply_tx.send(Err(DELETE_FOCUSED_ERR.into()));
                    return;
                }
                let done = move |res: Result<(), SessionError>| {
                    let reply = match res {
                        Ok(()) => Ok(json!(true)),
                        Err(e) if e.is_not_found() => Ok(json!(true)),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = reply_tx.send(reply);
                };
                match open {
                    // Sealed first, so nothing its agent still says brings it back.
                    Some(i) => {
                        let mut rt = self.remove_runtime(i);
                        rt.app.end_for_plugins(SessionEndReason::Delete);
                        let TabEnd::Here(session) = rt.end else {
                            return;
                        };
                        session.cancel_all();
                        rt.app.saved.delete(done);
                        if let Some(focused) = self.sessions[self.focused].end.here_mut() {
                            focused.take_leaving(session);
                        }
                    }
                    None => {
                        let writer = Arc::downgrade(&self.ctx.storage_writer);
                        let let_go = self.until_let_go(id);
                        self.stored_writes
                            .spawn(delete_stored(id, writer, let_go, done));
                    }
                }
            }
            SessionRequest::Live => {
                let list: Vec<_> = self
                    .sessions
                    .iter()
                    .enumerate()
                    .map(|(i, rt)| live_entry(&rt.app, i == self.focused))
                    .collect();
                let _ = reply_tx.send(Ok(json!(list)));
            }
            SessionRequest::Current => {
                let _ = reply_tx.send(Ok(json!(self.sessions[self.focused].id())));
            }
            // A stored session is read from disk, off the loop like `List`.
            SessionRequest::Read { id } => {
                let id = match id.as_deref().map(parse_session_id).transpose() {
                    Ok(id) => id,
                    Err(e) => {
                        let _ = reply_tx.send(Err(e));
                        return;
                    }
                };
                let live = match id {
                    None => Ok(self.focused),
                    Some(id) => self.position(id).ok_or(id),
                };
                match live {
                    Ok(idx) => {
                        let _ = reply_tx.send(Ok(self.session_snapshot_json(idx)));
                    }
                    Err(id) => self.answer_from_disk(id, reply_tx, |session| {
                        serde_json::to_value(SessionSnapshot::stored(&session))
                            .map_err(|e| e.to_string())
                    }),
                }
            }
            SessionRequest::New {
                transcript,
                prompt,
                focus,
            } => self.create_session(*transcript, prompt, focus, reply_tx),
            SessionRequest::Prompt { id, text } => {
                let idx = match id {
                    None => Ok(self.focused),
                    Some(id) => parse_session_id(&id).and_then(|id| {
                        self.position(id)
                            .ok_or_else(|| format!("{NOT_LIVE_ERR}: {id}"))
                    }),
                };
                let _ = reply_tx.send(idx.and_then(|idx| self.submit_text(idx, text)));
            }
            SessionRequest::Focus { id } => match parse_session_id(&id) {
                Ok(id) => self.focus_session(id, reply_tx),
                Err(e) => {
                    let _ = reply_tx.send(Err(e));
                }
            },
            // Resolved by id like the rest: a plan form row asking for build
            // mode fires for the session whose plan landed, which may be in
            // the background.
            SessionRequest::SetMode { id, mode } => {
                let reply = parse_mode(&mode).and_then(|mode| {
                    let idx = self.resolve_session_index(id.as_deref())?;
                    self.sessions[idx].app.set_mode(mode);
                    Ok(json!(true))
                });
                let _ = reply_tx.send(reply);
            }
            SessionRequest::SetTitle { id, title } => {
                let title = stored_title(&title).map_err(str::to_owned);
                let (id, title) = match parse_session_id(&id).and_then(|id| Ok((id, title?))) {
                    Ok(named) => named,
                    Err(e) => {
                        let _ = reply_tx.send(Err(e));
                        return;
                    }
                };
                if let Some(i) = self.position(id) {
                    self.sessions[i].app.set_title(title);
                    let _ = reply_tx.send(Ok(json!(true)));
                    return;
                }
                // No tab has it, so the claim the host takes is the only writer.
                let storage = self.ctx.storage.clone();
                let let_go = self.until_let_go(id);
                self.stored_writes.spawn(async move {
                    let_go.await;
                    let reply =
                        blocking(move || storage_writer::retitle_unopened(id, title, &storage))
                            .await
                            .map(|()| json!(true))
                            .map_err(|e| e.to_string());
                    let _ = reply_tx.send(reply);
                });
            }
        }
    }

    /// The input a plugin reads and writes is the focused session's.
    ///
    /// An edit or a submit is answered against the terminal as it is now, not
    /// as the last frame found it: a batch of wakes runs between two paints,
    /// so the size the box would be drawn at has to be asked for here.
    fn handle_input_request(&mut self, req: InputRequest) -> (UiReply, Vec<Action>) {
        let reply = match req {
            InputRequest::Read => Ok(self.focused_app().input_snapshot()),
            InputRequest::Edit(edit) => {
                let area = self.terminal_area();
                self.focused_app().apply_input_edit(edit, area)
            }
            InputRequest::Decorate(req) => self.focused_app().decorate_input(req),
            InputRequest::Submit(req) => {
                let area = self.terminal_area();
                let version = req.version;
                return match self.focused_app().submit_input(req, area) {
                    Ok(actions) => (Ok(json!(true)), actions),
                    Err(err) => {
                        info!(version, error = %err, "input_submit refused");
                        (Err(err), Vec::new())
                    }
                };
            }
        };
        (reply, Vec::new())
    }

    fn terminal_area(&self) -> Rect {
        self.terminal.size().map(Rect::from).unwrap_or_default()
    }

    /// Lua acts on the focused session, the same target the model picker
    /// writes to.
    fn handle_model_request(&mut self, req: ModelRequest, reply_tx: oneshot::Sender<UiReply>) {
        let reply = match req {
            ModelRequest::Get => Ok(self.focused_app().model_state()),
            ModelRequest::Available => {
                let available = self.ctx.available_models.load();
                Ok(json!(
                    available
                        .as_deref()
                        .map(|list| list.specs.as_slice())
                        .unwrap_or(&[])
                ))
            }
            ModelRequest::Set {
                spec: Some(spec),
                thinking,
                fast,
                context_window,
            } => {
                let origin = PickOrigin::Lua {
                    thinking,
                    fast,
                    context_window,
                    reply_tx,
                };
                return self.change_model(self.focused, spec, origin);
            }
            ModelRequest::Set {
                spec: None,
                thinking,
                fast,
                context_window,
            } => self.apply_settings(self.focused, thinking, fast, context_window),
        };
        let _ = reply_tx.send(reply);
    }

    /// Route a plan-surface request to the session it names, or the focused
    /// one when it names none. Plan state is per session, so a plugin woken
    /// by a background tab's `PlanReady` would otherwise read the wrong plan.
    fn handle_plan_request(&mut self, req: PlanRequest) -> UiReply {
        let idx = self.resolve_session_index(req.session())?;
        match req {
            PlanRequest::Read { .. } => Ok(self.sessions[idx].app.plan_snapshot()),
        }
    }

    fn handle_task_request(&mut self, req: TaskRequest) -> UiReply {
        match req {
            TaskRequest::List => Ok(json!(self.focused_app().tasks())),
            TaskRequest::Focus { id } => self.focused_app().focus_task(&id).map(|()| json!(true)),
            TaskRequest::Remove { id } => self.focused_app().remove_task(&id).map(|()| json!(true)),
            TaskRequest::Stop { id, session } => {
                let action = self.focused_app().stop_task_in_session(&id, &session)?;
                self.dispatch(self.focused, vec![action]);
                Ok(json!(true))
            }
        }
    }

    fn submit_text(&mut self, idx: usize, text: String) -> UiReply {
        let msg = QueuedMessage {
            text,
            images: Vec::new(),
        };
        match self.sessions[idx].app.submit_prompt(msg) {
            SubmitOutcome::Started(actions) => {
                self.dispatch(idx, actions);
                Ok(json!("started"))
            }
            SubmitOutcome::Queued => Ok(json!("queued")),
            SubmitOutcome::Rejected(e) => Err(e.into()),
        }
    }

    /// Without `prompt` or `focus` the session is only stored, and the reply
    /// waits for the write. Otherwise it opens in a tab, whose host stores it.
    fn create_session(
        &mut self,
        transcript: Transcript,
        prompt: Option<String>,
        focus: bool,
        reply_tx: oneshot::Sender<UiReply>,
    ) {
        let inherits_model = transcript.model.is_none();
        let open = match self.sessions[self.focused].app.session_from(transcript) {
            Ok(open) => open,
            Err(e) => {
                let _ = reply_tx.send(Err(e));
                return;
            }
        };
        if prompt.is_none() && !focus {
            let storage = self.ctx.storage.clone();
            self.stored_writes.spawn_blocking(move || {
                let reply = open.store(&storage).map(|id| json!(id));
                let _ = reply_tx.send(reply.map_err(|e| e.to_string()));
            });
            return;
        }
        let (model, fallback) = if inherits_model {
            let focused = &self.sessions[self.focused].app.state;
            (focused.catalog_model().clone(), None)
        } else {
            self.ctx.session_model(&open.session.model)
        };
        let created = CreatedSession {
            open,
            prompt,
            focus,
            reply_tx,
        };
        self.show_created(created, &model, fallback);
    }

    fn show_created(&mut self, created: CreatedSession, model: &Model, fallback: Option<String>) {
        let CreatedSession {
            open,
            prompt,
            focus,
            reply_tx,
        } = created;
        let Some(host) = self.ctx.here() else {
            return;
        };
        let idx = self.push_runtime(self.ctx.spawn_runtime(host, open, model));
        let id = self.sessions[idx].id();
        maki_otel::emit::session_started(maki_otel::emit::START_FRESH, Some(&id.to_string()));
        if let Some(reason) = fallback {
            self.sessions[idx].app.flash(reason);
        }
        if let Some(prompt) = prompt {
            let _ = self.submit_text(idx, prompt);
        }
        if focus {
            self.set_focused(idx);
        }
        let _ = reply_tx.send(Ok(json!(id)));
    }

    /// Reads a session no tab has open off the loop, without claiming it, so
    /// one another maki holds still answers.
    fn answer_from_disk<T: Send + 'static>(
        &self,
        id: MakiId,
        reply_tx: oneshot::Sender<Result<T, String>>,
        answer: impl FnOnce(AppSession) -> Result<T, String> + Send + 'static,
    ) {
        let storage = self.ctx.storage.clone();
        spawn_blocking(move || {
            let reply = AppSession::read_only(id, &storage)
                .map_err(|e| e.to_string())
                .and_then(answer);
            let _ = reply_tx.send(reply);
        });
    }

    fn until_let_go(&self, id: MakiId) -> impl Future<Output = ()> + Send + use<> {
        let mut here = self.sessions.iter().filter_map(|rt| rt.end.here());
        let left = here.find_map(|session| session.leaving(id));
        until_let_go(left, self.warn_tx.clone())
    }

    fn position(&self, id: MakiId) -> Option<usize> {
        self.sessions.iter().position(|rt| rt.id() == id)
    }

    /// No session means the focused tab. A session that is open in no tab
    /// has none, and the request should not land on some other tab instead.
    fn tab_of(&self, session: Option<MakiId>) -> Option<usize> {
        match session {
            None => Some(self.focused),
            Some(id) => self.position(id),
        }
    }

    /// A plugin holding the id of a tab that has since closed gets
    /// `session not live` back, so it knows to stop.
    fn resolve_session_index(&self, id: Option<&str>) -> Result<usize, String> {
        let session = id.map(parse_session_id).transpose()?;
        self.tab_of(session).ok_or_else(|| NOT_LIVE_ERR.into())
    }

    /// The totals live on the session, so a plugin that reloads mid run keeps
    /// the accounting it would lose by summing `TurnEnd` payloads itself.
    fn session_snapshot_json(&self, idx: usize) -> serde_json::Value {
        let rt = &self.sessions[idx];
        let app = &rt.app;
        let snapshot = SessionSnapshot {
            id: rt.id().to_string(),
            cwd: app.state.session.cwd.clone(),
            title: Some(app.state.session.title.clone()),
            model: app.state.model.spec(),
            mode: if app.state.mode == Mode::Plan {
                MODE_PLAN
            } else {
                MODE_BUILD
            },
            thinking: Some(app.state.thinking.to_string()),
            fast: Some(app.state.fast),
            status: SessionStatus::of(app).as_str(),
            focused: idx == self.focused,
            updated_at: app.state.session.updated_at,
            queue: Some(SessionQueueSnapshot {
                count: app.queue.text_messages().len(),
            }),
            usage: app.state.token_usage,
            context_size: app.state.context_size,
            context_window: Some(app.state.model.context_window),
            cost: app.state.cost,
        };
        json!(snapshot)
    }

    /// The single place that removes a runtime: keeps `focused` pointing at
    /// the same session afterwards. The focused runtime itself is never
    /// removable, so `sessions` stays non-empty.
    fn remove_runtime(&mut self, idx: usize) -> SessionTab {
        debug_assert_ne!(idx, self.focused);
        let rt = self.sessions.remove(idx);
        if idx < self.focused {
            self.focused -= 1;
        }
        rt
    }

    /// The single place the focused tab changes. Keys held behind a key
    /// handler were typed at the keyboard, so they follow it to the new tab
    /// rather than replay into the one left behind. They keep waiting there:
    /// the handler that switched is usually not done, and its `KeybindDone`
    /// goes to the focused tab.
    fn set_focused(&mut self, idx: usize) {
        if idx == self.focused {
            return;
        }
        let left = mem::replace(&mut self.focused, idx);
        if let Ok([from, to]) = self.sessions.get_disjoint_mut([left, idx]) {
            from.app.hand_typeahead_to(&mut to.app);
        }
    }

    fn push_runtime(&mut self, rt: SessionTab) -> usize {
        self.sessions.push(rt);
        self.sessions.len() - 1
    }

    /// Focus a live session, or read a stored one off the loop and bring it up
    /// once [`Wake::SessionOpened`] lands, see [`Self::show_opened`].
    fn focus_session(&mut self, id: MakiId, reply_tx: oneshot::Sender<UiReply>) {
        if self.opening.is_some() {
            self.queued_focus.push_back((id, reply_tx));
            return;
        }
        if let Some(i) = self.position(id) {
            self.set_focused(i);
            let _ = reply_tx.send(Ok(json!(true)));
            return;
        }
        let focus = PendingFocus {
            reply_tx,
            from: self.sessions[self.focused].id(),
        };
        let opened = open_stored(id, self.ctx.storage.clone(), self.until_let_go(id));
        self.opening = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            Box::new(OpenedSession(focus, opened.await))
        })));
    }

    fn finish_open(&mut self, answer: Option<Box<OpenedSession>>) {
        match answer.map(|answer| *answer) {
            Some(OpenedSession(focus, Ok(open))) => {
                let (model, fallback) = self.ctx.session_model(&open.session.model);
                self.show_opened(open, focus, &model, fallback);
            }
            Some(OpenedSession(focus, Err(e))) => {
                let _ = focus.reply_tx.send(Err(e));
            }
            None => {}
        }
        self.next_focus();
    }

    /// The focus requests that queued behind a read go next, up to the next
    /// one that has to wait for one too.
    fn next_focus(&mut self) {
        while self.opening.is_none()
            && let Some((id, reply_tx)) = self.queued_focus.pop_front()
        {
            self.focus_session(id, reply_tx);
        }
    }

    /// In place of the tab the focus was asked from, while it is still focused
    /// and a blank idle one (nothing worth keeping), otherwise as a new runtime
    /// so the session you came from stays live. Decided now rather than at the
    /// request, since the read and the build may have taken a while.
    fn show_opened(
        &mut self,
        open: OpenSession,
        focus: PendingFocus,
        model: &Model,
        fallback: Option<String>,
    ) {
        let focused = &self.sessions[self.focused];
        if focused.id() == focus.from
            && SessionStatus::of(&focused.app) == SessionStatus::Idle
            && focused.app.is_blank()
        {
            let idx = self.focused;
            let app = &mut self.sessions[idx].app;
            let claimed = app.apply_loaded_session(open, model);
            app.usage_slot.store(None);
            self.sessions[idx].attach(claimed);
        } else if let Some(host) = self.ctx.here() {
            let idx = self.push_runtime(self.ctx.spawn_runtime(host, open, model));
            self.set_focused(idx);
        }
        if let Some(reason) = fallback {
            self.focused_app().flash(reason);
        }
        let _ = focus.reply_tx.send(Ok(json!(true)));
    }

    /// Handles one input event plus any leftover produced while coalescing
    /// bursts of scroll/drag events.
    fn handle_input(&mut self, raw: Event) {
        let mut pending = Some(raw);
        while let Some(ev) = pending.take() {
            let (msg, leftover) = self.translate(ev);
            if let Some(msg) = msg {
                let actions = self.sessions[self.focused].app.update(msg);
                self.dispatch(self.focused, actions);
            }
            pending = leftover;
        }
    }

    fn translate(&mut self, raw: Event) -> (Option<Msg>, Option<Event>) {
        match raw {
            Event::FocusGained => {
                self.focus.report(Focus::Focused);
                (None, None)
            }
            Event::FocusLost => {
                self.focus.report(Focus::Unfocused);
                (None, None)
            }
            // The one place the host's view of a keypress is normalized, so
            // it can never disagree with the identity a plugin is handed. A
            // key no notation names passes through untouched: nothing to
            // normalize, and `text_buffer` still reads its SUPER bit. Whether
            // Ctrl+H means Backspace depends on the bindings active at the
            // key's turn, so the app settles that before anyone sees the key.
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.focus.note_input();
                (
                    Some(Msg::Key(Key::from_event(key).map_or(key, KeyEvent::from))),
                    None,
                )
            }
            Event::Key(_) => (None, None),
            Event::Paste(text) => {
                self.focus.note_input();
                (Some(Msg::Paste(text)), None)
            }
            Event::Mouse(mouse) => {
                self.focus.note_input();
                self.translate_mouse(mouse)
            }
            Event::Resize(..) => {
                terminal_image::invalidate_if_font_changed();
                (None, None)
            }
        }
    }

    fn translate_mouse(&mut self, mouse: CtMouseEvent) -> (Option<Msg>, Option<Event>) {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let scroll_lines = self.focused_app().ui_config.mouse_scroll_lines;
                let (msg, leftover) = self.aggregate_scroll(mouse, scroll_lines);
                (Some(msg), leftover)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let (drag, leftover) = self.coalesce_drag(mouse);
                (Some(Msg::Mouse(drag)), leftover)
            }
            _ => (Some(Msg::Mouse(mouse)), None),
        }
    }

    /// Sums queued scroll events into one delta; the first non-scroll event
    /// drained along the way is returned so it isn't lost.
    fn aggregate_scroll(&self, first: CtMouseEvent, scroll_lines: u32) -> (Msg, Option<Event>) {
        let mut delta = scroll_delta(first.kind, scroll_lines);
        let mut leftover = None;
        while let Some(next) = self.input.try_next() {
            match next {
                Event::Mouse(m)
                    if matches!(
                        m.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    ) =>
                {
                    delta += scroll_delta(m.kind, scroll_lines);
                }
                other => {
                    leftover = Some(other);
                    break;
                }
            }
        }
        (
            Msg::Scroll {
                column: first.column,
                row: first.row,
                delta,
            },
            leftover,
        )
    }

    /// Keeps only the newest queued drag position; the first non-drag event
    /// drained along the way is returned so it isn't lost.
    fn coalesce_drag(&self, mut latest: CtMouseEvent) -> (CtMouseEvent, Option<Event>) {
        let mut leftover = None;
        while let Some(next) = self.input.try_next() {
            match next {
                Event::Mouse(m) if matches!(m.kind, MouseEventKind::Drag(MouseButton::Left)) => {
                    latest = m;
                }
                other => {
                    leftover = Some(other);
                    break;
                }
            }
        }
        (latest, leftover)
    }

    /// Held keys replay up to the next one with actions, and those run before
    /// the keys after it replay, in whichever tab has the keyboard by then.
    /// So the keys typed after `/fork` land in the fork. Every round replays
    /// at least one key, so this ends.
    fn replay_typeahead(&mut self) {
        loop {
            let actions = self.focused_app().replay_typeahead();
            if actions.is_empty() {
                return;
            }
            self.dispatch(self.focused, actions);
        }
    }

    fn dispatch(&mut self, idx: usize, actions: Vec<Action>) {
        for action in actions {
            self.handle_action(idx, action);
        }
    }

    /// The only writer of a tab's model, so the app that draws
    /// it, the host the next pass tells and the per provider usage panel all
    /// move together. Spread over callers, one of them always forgets a piece.
    fn apply_model(&mut self, idx: usize, model: &Model) {
        let app = &mut self.sessions[idx].app;
        app.state.update_model(model);
        app.usage_slot.store(None);
    }

    /// `maki.model.set`'s answer, with whatever model the session is on by now.
    fn apply_settings(
        &mut self,
        idx: usize,
        thinking: Option<String>,
        fast: Option<bool>,
        context_window: Option<Option<u32>>,
    ) -> UiReply {
        let app = &mut self.sessions[idx].app;
        if let Some(thinking) = thinking {
            app.set_thinking(&thinking)?;
        }
        if let Some(fast) = fast {
            app.set_fast(fast)?;
        }
        if let Some(window) = context_window {
            app.state.set_context_window(window);
            let model = app.state.catalog_model().clone();
            self.apply_model(idx, &model);
        }
        Ok(self.sessions[idx].app.model_state())
    }

    /// Discovery landed, so each tab reads its model off the catalog again:
    /// its window and prices may only be known now. The host reads them
    /// again itself as each run starts.
    fn rebuild_models(&mut self) {
        for idx in 0..self.sessions.len() {
            self.reread_model(idx);
        }
    }

    fn reread_model(&mut self, idx: usize) {
        let spec = self.sessions[idx].app.state.model.spec();
        if let Ok(model) = resolve_model(&self.ctx.model_policy, &spec) {
            self.apply_model(idx, &model);
        }
    }

    /// New provider settings or a login: every tab on the model reads it
    /// again, and its session connects again at its next run.
    fn reconnect_models(&mut self, on_provider: Option<&str>) {
        for idx in 0..self.sessions.len() {
            let rt = &self.sessions[idx];
            if on_provider.is_some_and(|slug| *rt.app.state.model.provider != *slug) {
                continue;
            }
            if let TabEnd::Here(session) = &rt.end {
                session.reconnect(&rt.app);
            }
            self.reread_model(idx);
        }
    }

    /// The fork runs on the model of the session it came from.
    fn open_fork(&mut self, idx: usize, open: OpenSession) {
        let Some(host) = self.ctx.here() else {
            return;
        };
        let model = self.sessions[idx].app.state.catalog_model().clone();
        let fork = self.push_runtime(self.ctx.spawn_runtime(host, open, &model));
        self.set_focused(fork);
        let id = self.sessions[self.focused].id();
        maki_otel::emit::session_started(maki_otel::emit::START_FRESH, Some(&id.to_string()));
        self.focused_app()
            .flash(FORKED_MSG.replace("{key}", key::SESSIONS.label));
    }

    /// Whether a tab on another host leaves `action` be, and the user heard why.
    fn is_refused_there(&mut self, idx: usize, action: &Action) -> bool {
        if self.ctx.here().is_some() {
            return false;
        }
        let app = &mut self.sessions[idx].app;
        let needs_no_session = matches!(
            action,
            Action::OpenElsewhere { .. } | Action::ListSessions { .. } | Action::ListFiles { .. }
        );
        match action.reach() {
            Reach::NotYet => app.flash(NOT_HERE_MSG.into()),
            Reach::Host if app.is_over() && !needs_no_session => app.refuse_as_over(),
            Reach::Same | Reach::Host => return false,
        }
        true
    }

    fn handle_action(&mut self, idx: usize, action: Action) {
        if self.is_refused_there(idx, &action) {
            return;
        }
        match action {
            Action::SendMessage(input) => self.sessions[idx].send(*input),
            Action::CancelAgent { run_id } => self.sessions[idx].cancel(run_id),
            Action::CancelSubagent { tool_use_id } => {
                let queue = self.sessions[idx].end.queue();
                queue.cancel_subagent(tool_use_id.clone());
                self.emit_task_stopped(idx, &tool_use_id, None);
            }
            Action::CancelPluginTask { id, plugin } => {
                let chat = self.sessions[idx].app.state.session.id;
                self.ctx.lua_event_handle.stop_task(chat, &id);
                self.emit_task_stopped(idx, &id, Some(&plugin));
            }
            Action::Rewind(cursor) => self.sessions[idx].app.send_rewind(cursor),
            Action::AnswerAsk { ask, answer } => {
                self.sessions[idx].end.queue().answer(ask, answer);
            }
            Action::AnswerForm { ask, answer } => {
                self.sessions[idx].end.queue().answer_form(ask, answer);
            }
            Action::NewSession(claimed) => self.sessions[idx].attach(claimed),
            Action::StopTask(call) => self.sessions[idx].end.queue().stop_task(call),
            Action::OpenFork(open) => self.open_fork(idx, *open),
            Action::OpenElsewhere { request, draft } => self.open_there(idx, *request, draft),
            Action::ListSessions { cwd, reply } => self.ask_there(reply, |host| async move {
                let filter = ListFilter {
                    cwd: Some(cwd),
                    live_only: false,
                };
                host.list(filter).await
            }),
            Action::ListFiles { search, reply } => {
                self.ask_there(reply, |host| async move { host.files(search).await });
            }
            Action::ChangeModel(spec) => self.change_model(self.focused, spec, PickOrigin::Picker),
            Action::ReapplyModel => {
                let model = self.sessions[idx].app.state.catalog_model().clone();
                self.apply_model(idx, &model);
            }
            Action::RebuildModel => self.reconnect_models(None),
            Action::RefreshProvider { slug } => self.refresh_provider(slug),
            Action::AssignTier(spec, tier) => {
                self.persist_tiers(model_registry::set(spec, tier));
            }
            Action::UnassignTier(spec, tier) => {
                self.persist_tiers(model_registry::unset(&spec, tier));
            }
            Action::Compact(instructions) => {
                self.sessions[idx].queue_compact(CompactTrigger::Manual(instructions));
            }
            Action::ToggleMcp(server, enabled) => {
                self.sessions[idx].end.queue().toggle_mcp(server, enabled);
            }
            Action::ShellCommand {
                id,
                command,
                visible,
            } => {
                let Some(host) = self.ctx.here() else {
                    return;
                };
                let rt = &mut self.sessions[idx];
                let (trigger, cancel) = CancelToken::new();
                rt.app.shell.add_trigger(trigger);
                host.shell(command, id, visible, rt.shell_tx.clone(), cancel);
            }
            Action::OpenEditor(path) => {
                self.open_editor(idx, &path);
            }
            Action::OpenUrl(url) => {
                if maki_providers::browser::browser_env_uses_tty() {
                    let result = {
                        let _pause = self.input.pause();
                        terminal::teardown();
                        let result = maki_providers::open_url(&url);
                        terminal::resume(self.terminal);
                        result
                    };
                    self.focus.on_resume();
                    if let Err(e) = result {
                        warn!(error = %e, url, "failed to open browser");
                    }
                } else {
                    // A GUI launcher may wait on xdg-settings; keep it off the UI thread.
                    drop(spawn_blocking(move || {
                        if let Err(e) = maki_providers::open_url(&url) {
                            warn!(error = %e, url, "failed to open browser");
                        }
                    }));
                }
            }
            Action::EditInputInEditor => {
                let current_text = self.sessions[idx].app.input_box.buffer.value();
                let result = {
                    let _pause = self.input.pause();
                    terminal::edit_temp_content(current_text, self.terminal)
                };
                self.focus.on_resume();
                match result {
                    Ok(edited) if edited == current_text => {}
                    Ok(edited) => self.sessions[idx].app.input_box.rewrite_input(&edited),
                    Err(e) => self.sessions[idx].app.flash(e),
                }
            }
            Action::Btw(question) => {
                let rt = &mut self.sessions[idx];
                let id = rt.end.queue().btw(question.clone());
                rt.app.open_btw(id, &question);
            }
            Action::PreparePack(command) => self.start_pack(idx, command),
            Action::Suspend if !terminal::can_suspend() => {
                self.sessions[idx].app.flash(SUSPEND_UNAVAILABLE_MSG.into())
            }
            Action::Suspend => {
                self.clear_program_status();
                let _pause = self.input.pause();
                terminal::suspend(self.terminal);
                self.focus.on_resume();
                if let Some(reporter) = &mut self.program_resume {
                    reporter.repeat();
                }
            }
            Action::RefreshModels => self.refresh_models(),
            Action::RefreshUsage => self.refresh_usage(),
            Action::ManualExit => self.sessions[idx].notifications.on_manual_exit(),
        }
    }

    /// The host connects the model at the session's next run. One it
    /// cannot reach fails that run, and the tab takes back the model the
    /// session kept.
    fn change_model(&mut self, idx: usize, spec: String, origin: PickOrigin) {
        match resolve_model(&self.ctx.model_policy, &spec) {
            Ok(model) => self.apply_pick(idx, spec, &model, origin),
            Err(error) => self.refuse_pick(origin, error),
        }
    }

    /// The one explicit pick, which is why it alone writes the last-used file.
    /// Opening an old session must not change what the next `maki` starts on.
    fn apply_pick(&mut self, idx: usize, spec: String, model: &Model, origin: PickOrigin) {
        let picked = model.spec();
        self.apply_model(idx, model);
        self.ctx
            .picker_memory
            .record_recent(&spec, &self.ctx.model_policy);
        self.ctx.storage_writer.persist(move |dir| {
            persist_model(dir, &picked);
            push_recent(dir, &spec);
        });
        if let PickOrigin::Lua {
            thinking,
            fast,
            context_window,
            reply_tx,
        } = origin
        {
            let reply = self.apply_settings(idx, thinking, fast, context_window);
            let _ = reply_tx.send(reply);
        }
    }

    fn refuse_pick(&mut self, origin: PickOrigin, error: String) {
        match origin {
            PickOrigin::Picker => self.focused_app().flash(error),
            PickOrigin::Lua { reply_tx, .. } => {
                let _ = reply_tx.send(Err(error));
            }
        }
    }

    /// Prepares a package command as a task.
    ///
    /// Preparation fetches over the network, and inline it would freeze drawing
    /// and input for as long as the slowest remote takes, so the answer comes
    /// back as a wake instead.
    fn start_pack(&mut self, idx: usize, command: PackCommand) {
        if self.pack.is_some() {
            self.sessions[idx].app.flash(PACK_BUSY_ERR.to_owned());
            return;
        }
        self.sessions[idx].app.flash(PACK_PREPARING.to_owned());
        let handle = self.ctx.lua_event_handle.clone();
        self.pack = Some(tokio::spawn(async move {
            match handle.package_context().await {
                Ok(context) => maki_lua::prepare_pack_command(&command, &context).await,
                Err(error) => PackPreparation::failed(error),
            }
        }));
    }

    /// The answer lands on the focused session, not on the one that asked: a
    /// package command reloads the whole Lua host, and only the focused session
    /// is read for an exit request or seen by whoever answers the review.
    fn finish_pack(&mut self, preparation: PackPreparation) {
        let actions = self.focused_app().handle_pack_preparation(preparation);
        self.dispatch(self.focused, actions);
    }

    fn refresh_models(&self) {
        let Some(host) = self.ctx.here() else {
            return;
        };
        fetch_models(
            Arc::clone(&self.ctx.available_models),
            Arc::clone(host),
            self.warn_tx.clone(),
            Arc::clone(&self.models_fetched),
        );
    }

    fn refresh_usage(&mut self) {
        let Some(host) = self.ctx.here().cloned() else {
            return;
        };
        let rt = &self.sessions[self.focused];
        let current = Arc::clone(&rt.app.state.model.provider);
        let mut slugs: Vec<Arc<str>> = vec![Arc::clone(&current)];
        // Providers named by the session's rows, keyed `provider/id`. Dedup: a
        // provider with several models must yield one quota entry, or the merge
        // loop fills the first copy twice and the rest sit on `Loading` forever.
        for key in rt.app.state.session.usage_by_spec().keys() {
            if let Some((provider, _)) = key.split_once('/')
                && !slugs.iter().any(|s| &**s == provider)
            {
                slugs.push(Arc::from(provider));
            }
        }
        let slot = Arc::clone(&rt.app.usage_slot);
        slot.store(Some(Arc::new(
            slugs
                .iter()
                .map(|slug| ProviderQuota {
                    slug: Arc::clone(slug),
                    state: UsageFetchState::Loading,
                })
                .collect::<Vec<_>>(),
        )));
        tokio::spawn(async move {
            let mut pending = FuturesUnordered::new();
            for slug in slugs {
                let host = Arc::clone(&host);
                pending.push(async move {
                    let state = provider_quota_for_slug(&host, &slug).await;
                    (slug, state)
                });
            }
            let mut merged = slot.load_full().map(|v| (*v).clone()).unwrap_or_default();
            while let Some((slug, state)) = pending.next().await {
                if let Some(q) = merged.iter_mut().find(|q| q.slug == slug) {
                    q.state = state;
                }
                slot.store(Some(Arc::new(merged.clone())));
            }
        });
    }

    /// Re-login reconnects every tab on the provider, not just the focused
    /// one. A tab the user has not looked at would otherwise keep using the
    /// credentials that just failed.
    fn refresh_provider(&mut self, slug: String) {
        if self
            .sessions
            .iter()
            .any(|rt| *rt.app.state.model.provider == *slug)
        {
            self.reconnect_models(Some(&slug));
        } else if let Some(default_model) =
            maki_config::providers::builtin_provider(&slug).and_then(|b| b.default_model)
        {
            self.change_model(self.focused, default_model.to_owned(), PickOrigin::Picker);
        }
    }

    fn persist_tiers(&self, overrides: BTreeMap<ModelTier, String>) {
        self.ctx
            .storage_writer
            .persist(move |dir| model_registry::persist_overrides(dir, &overrides));
    }

    /// An "always" answer saved a session copy into every tab, while a
    /// removal from the permissions file happens in one tab. The reload hands
    /// the other tabs over with their copies unless they go now.
    fn drop_reloaded_rules(
        managers: impl IntoIterator<Item = impl AsRef<PermissionManager>>,
        rules: &[PermissionRule],
    ) {
        for manager in managers {
            for rule in rules {
                manager.as_ref().remove_session_rule(rule);
            }
        }
    }

    async fn shutdown(mut self) -> ShutdownReport {
        let started = Instant::now();
        let mut phase_start = started;
        let mut lap = || {
            let elapsed = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();
            elapsed
        };
        let exit = self.sessions[self.focused].app.exit_request.clone();
        if matches!(exit, ExitRequest::Reload) {
            let removals = std::mem::take(&mut self.sessions[self.focused].app.saved_rule_removals);
            Self::drop_reloaded_rules(
                self.sessions.iter().map(|rt| &rt.app.permissions),
                &removals,
            );
        }
        if !self.sessions[self.focused].app.exits_on_done() {
            self.clear_program_status();
        }
        // No exit request means something broke, often the terminal itself, and
        // then the report is what brings the session back. A reload keeps it
        // too, since the terminal can go away during the rebuild.
        if matches!(exit, ExitRequest::Success | ExitRequest::Error)
            && let Some(reporter) = &mut self.program_resume
        {
            reporter.report(None);
        }
        // The loop already stopped draining `UiAction`, so close the channel
        // before the handlers run. The receiver lives until this returns, and
        // a handler touching the UI would otherwise park until the shared
        // deadline, taking every later tab's `SessionEnd` down with it.
        self.ui_action_rx.close();
        // `/reload` hands these same sessions to the next generation, so
        // their handlers must not hear that the process is quitting.
        let reason = match exit {
            ExitRequest::Reload => SessionEndReason::Reload,
            _ => SessionEndReason::Shutdown,
        };
        let tabs = self.sessions.iter_mut();
        self.ctx
            .lua_event_handle
            .end_sessions(tabs.map(|rt| rt.app.silence_plugins()), reason)
            .await;
        let session_end_ms = lap();
        for rt in &mut self.sessions {
            rt.app.leave();
            if let TabEnd::Here(session) = &rt.end {
                session.cancel_all();
            }
        }
        let mut stopping = Vec::with_capacity(self.sessions.len());
        let mut mailboxes = Vec::with_capacity(self.sessions.len());
        let mut agent_tasks = Vec::with_capacity(self.sessions.len());
        for rt in self.sessions.drain(..) {
            let SessionTab {
                app,
                end: TabEnd::Here(session),
                ..
            } = rt
            else {
                continue;
            };
            // `app` drops at the end of this iteration, closing the
            // channels the agent loop waits on, so `join_all` can finish.
            stopping.push(app.saved.clone());
            let mailbox = session.mailbox();
            info!(
                session = %mailbox.session_id(),
                backlog = ?mailbox.backlog(),
                "mailbox left behind"
            );
            mailboxes.push(mailbox.clone());
            agent_tasks.push(session.into_task());
        }
        let save_sessions_ms = lap();
        crate::agent::join_all(agent_tasks, AGENT_SHUTDOWN_TIMEOUT).await;
        let join_agents_ms = lap();
        // A session whose agent still runs is taken as it is. Whatever that says from
        // here on has nowhere to go.
        let tabs: Vec<OpenSession> = stopping
            .into_iter()
            .filter_map(|saved| saved.take())
            .map(OpenSession::from)
            .collect();
        if let Some(host) = self.ctx.here() {
            host.seal_sessions();
        }
        // Ahead of the writer, which a delete that waited for a host just now
        // still goes to.
        self.stored_writes.close();
        if timeout(AGENT_SHUTDOWN_TIMEOUT, self.stored_writes.wait())
            .await
            .is_err()
        {
            warn!("stored session writes did not finish within {AGENT_SHUTDOWN_TIMEOUT:?}");
        }
        let writer = &self.ctx.storage_writer;
        let unsaved = writer.shutdown(AGENT_SHUTDOWN_TIMEOUT).await;
        let storage_drain_ms = lap();
        info!(
            session_end_ms,
            save_sessions_ms,
            join_agents_ms,
            storage_drain_ms,
            total_ms = started.elapsed().as_millis() as u64,
            "ui shutdown phases"
        );
        ShutdownReport {
            exit,
            tabs,
            focused: self.focused,
            unsaved,
            mailboxes,
        }
    }
}

/// On the sessions of another host.
impl EventLoop<'_> {
    /// A tab next to this one shares the connection.
    fn open_there(&mut self, idx: usize, request: HostedSession, draft: Option<String>) {
        if let HostedSession::Resume { id, .. } = &request
            && let Ok(id) = id.0.parse::<MakiId>()
            && let Some(at) = self.position(id)
        {
            return self.set_focused(at);
        }
        let Backend::There(there) = &self.ctx.backend else {
            return;
        };
        let is_fork = matches!(request, HostedSession::Fork { .. });
        let opening = tokio::spawn(open_there(Arc::clone(&there.host), request));
        let app = &mut self.sessions[idx].app;
        app.awaits_next();
        app.flash(OPENING_MSG.into());
        self.opening_there = Some(OpeningThere {
            from: app.state.session.id,
            is_fork,
            draft,
            task: Some(AbortOnDropHandle::new(opening)),
        });
    }

    fn finish_open_there(&mut self, opened: Option<OpenedThere>) {
        let Some(opening) = self.opening_there.take() else {
            return;
        };
        let Some(from) = self.position(opening.from) else {
            return;
        };
        let opened = match opened {
            Some(Ok((tab, view, info))) => self
                .ctx
                .tab_there(tab, view, &info.cwd)
                .map_err(|error| error.to_string()),
            Some(Err(error)) => Err(self.describe(&error)),
            None => Err(NO_NEXT.to_owned()),
        };
        let mut next = match opened {
            Ok(next) if self.sessions[from].app.is_awaiting_next() => next,
            // The user took it back as it came.
            Ok(next) => return self.leave_tab(next),
            Err(why) => return self.sessions[from].app.no_next(why),
        };
        let typed = self.sessions[from].app.take_typed();
        let actions = next.app.go_on_with(opening.draft, typed);
        let at = if opening.is_fork {
            let forked = FORKED_MSG.replace("{key}", key::SESSIONS.label);
            next.app.flash(forked);
            self.push_runtime(next)
        } else {
            let left = mem::replace(&mut self.sessions[from], next);
            self.leave_tab(left);
            from
        };
        self.set_focused(at);
        self.dispatch(at, actions);
    }

    fn describe(&self, error: &ApiError) -> String {
        match &self.ctx.backend {
            Backend::There(there) => error.describe(&there.host.info()),
            Backend::Here(_) => error.to_string(),
        }
    }

    /// The user goes on, and hears once the host does what never got there.
    fn leave_tab(&mut self, rt: SessionTab) {
        let SessionTab {
            app,
            end: TabEnd::There(tab),
            unsent,
            ..
        } = rt
        else {
            return;
        };
        let leaving = leave_there(app, tab, unsent);
        let tell = self.warn_tx.clone();
        self.left.push(tokio::spawn(async move {
            let notes = leaving.await;
            for note in &notes {
                let _ = tell.send(note.clone());
            }
            notes
        }));
    }

    /// Until the picker that waits for the answer drops the question.
    fn ask_there<T, F>(&self, mut reply: Reply<T>, ask: impl FnOnce(Arc<RemoteHost>) -> F)
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        let Backend::There(there) = &self.ctx.backend else {
            return;
        };
        let host = Arc::clone(&there.host);
        let asked = ask(Arc::clone(&host));
        let waker = self.ui_waker.clone();
        tokio::spawn(async move {
            let answer = tokio::select! {
                answer = asked => answer,
                () = reply.closed() => return,
            };
            let _ = reply.send(answer.map_err(|error| error.describe(&host.info())));
            waker.wake();
        });
    }

    fn note_link(&mut self) {
        let Backend::There(there) = &mut self.ctx.backend else {
            return;
        };
        let is_up = *there.link.borrow_and_update() == LinkState::Up;
        if is_up && mem::take(&mut there.is_away) {
            let back = format!("{BACK_ON} {}", there.name);
            self.focused_app().flash(back);
        } else {
            there.is_away = !is_up;
        }
    }

    /// The tabs whose sessions ended, or whose host is gone for good.
    fn end_lost_sessions(&mut self) {
        let Backend::There(there) = &self.ctx.backend else {
            return;
        };
        let is_lost = |rt: &&mut SessionTab| rt.end.is_over() && !rt.app.is_over();
        for rt in self.sessions.iter_mut().filter(is_lost) {
            rt.notifications.reset();
            rt.app.lose_session(there.why_over(rt.end.why_over()));
        }
    }

    /// The user took the `/new` back.
    fn drop_unwanted_opening(&mut self) {
        let Some(opening) = &self.opening_there else {
            return;
        };
        let from = self.sessions.iter().find(|rt| rt.id() == opening.from);
        if !from.is_some_and(|rt| rt.app.is_awaiting_next()) {
            self.opening_there = None;
        }
    }

    /// Nothing ends on the host. Waits a moment for what the tabs still had to say.
    async fn leave(mut self, result: Result<()>) -> LeftRemote {
        let is_slow = self.focused_app().link_trouble().is_some();
        if let Backend::There(there) = &self.ctx.backend
            && is_slow
            && !matches!(*there.link.borrow(), LinkState::Gone(_))
        {
            let leaving = format!("{LEAVING_OFFLINE} {}", there.name);
            self.focused_app().flash(leaving);
            let _ = self.paint();
        }
        self.clear_program_status();
        self.opening_there = None;
        self.sessions[..=self.focused].rotate_right(1);
        let sessions = self.sessions.iter().filter_map(SessionTab::worth_a_return);
        let sessions = sessions.collect();
        for rt in mem::take(&mut self.sessions) {
            self.leave_tab(rt);
        }
        let notes = join_all(mem::take(&mut self.left)).await;
        let notes = notes.into_iter().filter_map(|notes| notes.ok());
        let writer = &self.ctx.storage_writer;
        // Of no session, which it would return.
        let _ = writer.shutdown(AGENT_SHUTDOWN_TIMEOUT).await;
        LeftRemote {
            sessions,
            unsent: notes.flatten().collect(),
            result,
        }
    }
}

fn scroll_delta(kind: MouseEventKind, lines: u32) -> i32 {
    if kind == MouseEventKind::ScrollUp {
        lines as i32
    } else {
        -(lines as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{
        MOVED_ID, answer_permission, app_with_moved_call, ask_tool_permission, end_moved_call,
        end_turn, open_question_float, streaming_app, test_app, test_permissions,
    };
    use maki_config::{Effect, ToolKey};

    use crate::components::test_model;
    use maki_agent::TaskEnd;
    use maki_protocol::{
        CommittedMessage, DoneReason, EndReason, Failure, FailureKind, MessageId, RunId,
        SessionTotals,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::oneshot;

    const RUN: &str = "run-1";
    const MESSAGE: &str = "message-1";
    const SUMMARY: &str = "The build is green, the docs are left.";
    const OBSERVATION: &str = "failed";
    const ASKED_TOOL: &str = "bash";
    const OTHER_TOOL: &str = "write";
    const USER_TEXT: &str = "hello";
    const SHELL_RESULT: &str = "command finished";

    fn run_ended() -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome: RunOutcome::Done {
                reason: DoneReason::EndTurn,
                num_turns: 1,
            },
            spent: SessionTotals::default(),
        }
    }

    fn due_completion() -> RunNotificationState {
        let mut state = RunNotificationState::default();
        state.follow(&run_ended());
        state.on_drain();
        state
    }

    const FOCUSED_TITLE: &str = "focused";
    const BACKGROUND_TITLE: &str = "background";

    #[test_case(ProgramState::Idle, ProgramState::Working, BACKGROUND_TITLE ; "background_working_beats_focused_idle")]
    #[test_case(ProgramState::Blocked(BlockedKind::Question), ProgramState::Working, FOCUSED_TITLE ; "blocked_beats_working")]
    #[test_case(ProgramState::Done, ProgramState::Error, BACKGROUND_TITLE ; "error_beats_done")]
    #[test_case(ProgramState::Done, ProgramState::Done, FOCUSED_TITLE ; "tie_goes_to_focused")]
    fn select_program_status_cases(
        focused: ProgramState,
        background: ProgramState,
        expected_title: &str,
    ) {
        let candidates = [
            (background, false, BACKGROUND_TITLE),
            (focused, true, FOCUSED_TITLE),
            (background, false, BACKGROUND_TITLE),
        ];
        let (_, title) = select_program_status(candidates.into_iter()).unwrap();
        assert_eq!(title, expected_title);
    }

    #[test_case(&[true, true], 1, Some(1) ; "the_tab_on_screen")]
    #[test_case(&[false, true, false], 2, Some(1) ; "another_one_while_it_is_empty")]
    #[test_case(&[false, false], 0, None ; "nothing_to_come_back_to")]
    fn select_program_resume_cases(content: &[bool], focused: usize, expected: Option<usize>) {
        let tabs: Vec<_> = content
            .iter()
            .map(|&has_content| {
                let mut session = AppSession::new("test-model", "/tmp");
                if has_content {
                    session.push_message(Message::user("hi".into()));
                }
                session
            })
            .collect();
        let selected = select_program_resume(tabs.iter(), focused).map(|session| session.id);
        assert_eq!(selected, expected.map(|i| tabs[i].id));
    }

    /// A background tab that never saw the `/permissions` removal must not
    /// carry its session copy through the reload.
    #[test]
    fn drop_reloaded_rules_clears_the_copy_in_every_tab() {
        let managers = [test_permissions(false), test_permissions(false)];
        let tool = ToolKey::parse("deepwiki.search").unwrap();
        let copy = PermissionRule {
            tool: tool.clone(),
            scope: Some("*".into()),
            effect: Effect::Deny,
        };
        for manager in &managers {
            manager.load_session_rules(vec![copy.clone()]);
        }

        EventLoop::drop_reloaded_rules(
            managers.iter(),
            &[PermissionRule {
                tool,
                scope: None,
                effect: Effect::Deny,
            }],
        );

        for manager in &managers {
            assert!(manager.session_rules_snapshot().is_empty());
        }
    }

    #[test]
    fn outcome_survives_drain_and_clears_on_next_run() {
        let mut state = due_completion();
        assert_eq!(state.outcome, Some(ProgramState::Done));
        state.on_prompt_read();
        assert_eq!(state.outcome, None);
    }

    fn reply(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            ..Message::user(text.into())
        }
    }

    /// The notification quotes the reply the turn ended with, unless that one
    /// said nothing.
    #[test_case(reply(SHELL_RESULT), Some(SHELL_RESULT) ; "a_reply")]
    #[test_case(Message::empty_marker(), None ; "an_empty_reply")]
    fn the_last_reply_is_what_a_completion_says(last: Message, quoted: Option<&str>) {
        let mut state = RunNotificationState::default();
        for message in [reply(OBSERVATION), last] {
            state.follow(&SessionEvent::MessageCommitted(CommittedMessage {
                id: MessageId(MESSAGE.into()),
                message,
            }));
        }
        state.follow(&run_ended());
        state.on_drain();

        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete {
                response: quoted.map(str::to_owned)
            })
        );
    }

    /// No message commits the summary, and it is all a `/compact` has to say.
    #[test]
    fn the_summary_is_what_a_compaction_says() {
        let mut state = RunNotificationState::default();
        state.follow(&SessionEvent::Compaction {
            stage: CompactionStage::Done {
                context_size_before: 0,
                context_size_after: 0,
                context_window: 0,
                summary: SUMMARY.into(),
                duration_ms: 0,
                plugin: None,
            },
        });
        state.follow(&run_ended());
        state.on_drain();

        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete {
                response: Some(SUMMARY.into())
            })
        );
    }

    fn failure() -> Failure {
        Failure {
            kind: FailureKind::Other,
            message: OBSERVATION.into(),
        }
    }

    /// A failure no run was open to carry ends the session, and the user hears
    /// of it like of a failed run.
    #[test_case(SessionEvent::RunEnded { run: RunId(RUN.into()), outcome: RunOutcome::Error(failure()), spent: SessionTotals::default() } ; "in_a_run")]
    #[test_case(SessionEvent::SessionEnded { reason: EndReason::Failed, failure: Some(failure()), totals: SessionTotals::default() } ; "outside_any_run")]
    fn a_failure_is_what_a_completion_says(failed: SessionEvent) {
        let mut state = RunNotificationState {
            response_candidate: Some(SUMMARY.into()),
            ..RunNotificationState::default()
        };
        state.follow(&failed);
        assert_eq!(state.outcome, Some(ProgramState::Error));
        assert!(state.waiting_for_drain());
        state.on_drain();

        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::error_completion())
        );
    }

    #[test]
    fn completion_waits_for_queue_drain() {
        let mut state = RunNotificationState {
            response_candidate: Some("done".into()),
            ..RunNotificationState::default()
        };

        state.follow(&run_ended());
        assert!(state.waiting_for_drain());
        assert_eq!(state.reconcile(&SessionStatus::Idle), None);

        state.on_drain();
        assert!(!state.waiting_for_drain());
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete {
                response: Some("done".into())
            })
        );
    }

    #[test_case(false, true ; "fires_once_the_session_settles")]
    #[test_case(true, false ; "new_work_drops_it")]
    fn due_completion_waits_while_the_session_works(new_work: bool, fires: bool) {
        let mut state = due_completion();
        assert_eq!(state.reconcile(&SessionStatus::Working), None);

        if new_work {
            state.on_prompt_read();
        }

        assert_eq!(state.reconcile(&SessionStatus::Idle).is_some(), fires);
        assert_eq!(state.reconcile(&SessionStatus::Idle), None);
    }

    /// A background task can ask something after the turn ended. The turn
    /// still notifies once the user answers and the work is done.
    #[test]
    fn prompt_wins_over_completion_and_is_not_repeated_unchanged() {
        let waiting = SessionStatus::NeedsInput(Attention::Question);
        let mut state = due_completion();

        assert_eq!(
            state.reconcile(&waiting),
            Some(Notification::Attention(Attention::Question))
        );
        assert_eq!(state.reconcile(&waiting), None);
        assert_eq!(
            state.reconcile(&SessionStatus::Idle),
            Some(Notification::TurnComplete { response: None })
        );
    }

    #[test_case(Focus::Focused, false ; "watching_user_already_saw_the_turn_end")]
    #[test_case(Focus::Unfocused, true ; "away_from_the_terminal")]
    #[test_case(Focus::default(), true ; "unproven_terminal_without_input_notifies")]
    #[test_case(stale_input(), true ; "unproven_terminal_left_alone_notifies")]
    #[test_case(fresh_input(), false ; "unproven_terminal_typed_into_just_now")]
    fn focus_suppresses_only_turn_completions(focus: Focus, completion_fires: bool) {
        let completion = Notification::TurnComplete { response: None };

        assert_eq!(focus.allows(&completion), completion_fires);
        assert!(focus.allows(&Notification::Attention(Attention::Question)));
    }

    fn stale_input() -> Focus {
        Focus::Unproven {
            last_input: Instant::now().checked_sub(INPUT_IMPLIES_WATCHING),
        }
    }

    fn fresh_input() -> Focus {
        let mut focus = Focus::default();
        focus.note_input();
        focus
    }

    #[test]
    fn input_never_latches_on_an_unproven_terminal() {
        let mut focus = fresh_input();

        focus.on_resume();

        assert_eq!(focus, Focus::default());
    }

    #[cfg(not(windows))]
    #[test]
    fn a_focus_report_makes_input_and_resume_meaningful() {
        let mut focus = Focus::default();

        focus.report(Focus::Focused);
        assert_eq!(focus, Focus::Focused);

        focus.on_resume();
        assert_eq!(focus, Focus::Unfocused);

        focus.note_input();
        assert_eq!(focus, Focus::Focused);

        focus.report(Focus::Unfocused);
        assert_eq!(focus, Focus::Unfocused);
    }

    #[test]
    fn notification_selection_prefers_priority_then_session_order() {
        let completion = Notification::TurnComplete { response: None };
        let first_prompt = Notification::Attention(Attention::Question);
        let second_prompt = Notification::Attention(Attention::Authentication);

        let selected = select_notification(None, Some(completion));
        let selected = select_notification(selected, Some(first_prompt.clone()));
        let selected = select_notification(selected, Some(second_prompt));

        assert_eq!(selected, Some(first_prompt));
    }

    #[test]
    fn shell_results_do_not_replace_existing_preamble() {
        let mut preamble = vec![Message::observation(OBSERVATION.into())];

        prepend_preamble(
            &mut preamble,
            vec![Message::observation(SHELL_RESULT.into())],
        );

        let text = preamble.iter().map(Message::user_text).collect::<Vec<_>>();
        assert_eq!(text, [Some(SHELL_RESULT), Some(OBSERVATION)]);
    }

    /// A turn that moved a call out is not over for the user: the session
    /// picker keeps its spinner until the task ends, with no "finished"
    /// flash in between.
    #[test]
    fn a_session_stays_working_while_its_background_task_runs() {
        let (mut app, _buf) = app_with_moved_call();
        end_turn(&mut app);
        assert_eq!(SessionStatus::of(&app), SessionStatus::Working);

        end_moved_call(&mut app, MOVED_ID, TaskEnd::Finished, Some(SHELL_RESULT));
        assert_eq!(SessionStatus::of(&app), SessionStatus::Idle);
    }

    /// The next permission prompt opens the moment one is answered, so the
    /// session never leaves `needs_input` in between. Only a status that
    /// names the prompt tells a plugin the session waits on something new.
    #[test_case(OTHER_TOOL, true ; "another_tool_is_a_new_status")]
    #[test_case(ASKED_TOOL, false ; "the_same_tool_reads_the_same")]
    fn a_prompt_right_behind_an_answered_one(next_tool: &str, changed: bool) {
        let mut app = test_app();
        ask_tool_permission(&mut app, ASKED_TOOL);
        let before = SessionStatus::of(&app);

        answer_permission(&mut app);
        ask_tool_permission(&mut app, next_tool);
        assert_eq!(SessionStatus::of(&app) != before, changed);
    }

    /// The question tool asks mid-turn. The user has to hear about it, not
    /// just see a spinner.
    #[test]
    fn a_question_outranks_the_turn_that_asks_it() {
        let mut app = streaming_app();
        assert_eq!(SessionStatus::of(&app), SessionStatus::Working);
        open_question_float(&mut app);
        assert_eq!(
            SessionStatus::of(&app),
            SessionStatus::NeedsInput(Attention::Question)
        );
    }

    #[test]
    fn a_live_entry_names_the_prompt_and_whether_the_session_resumes() {
        let mut app = test_app();
        let blank = live_entry(&app, true);
        assert_eq!(blank["status"], STATUS_IDLE);
        assert!(blank["attention"].is_null());
        assert_eq!(blank["resumable"], false);

        app.state
            .session_mut()
            .push_message(Message::user(USER_TEXT.into()));
        ask_tool_permission(&mut app, ASKED_TOOL);
        let waiting = live_entry(&app, true);
        let asked = Attention::Permission {
            tool: Some(ASKED_TOOL.into()),
        };
        assert_eq!(waiting["status"], STATUS_NEEDS_INPUT);
        assert_eq!(waiting["attention"], asked.message());
        assert_eq!(waiting["resumable"], true);
    }

    const PACK_ANSWER: &str = "prepared";

    #[tokio::test]
    async fn a_panicked_pack_task_still_answers_and_frees_the_slot() {
        let mut pack: Option<JoinHandle<PackPreparation>> =
            Some(tokio::spawn(async { panic!("the preparation broke") }));
        let answer = pack_done(&mut pack).await;
        assert_eq!(answer, PackPreparation::failed(PACK_PANIC_ERR.to_owned()));
        assert!(pack.is_none());
    }

    #[tokio::test]
    async fn a_dropped_pack_wait_keeps_the_task() {
        let (answer_tx, answer_rx) = oneshot::channel();
        let mut pack = Some(tokio::spawn(async move { answer_rx.await.unwrap() }));
        tokio::select! {
            biased;
            _ = pack_done(&mut pack) => panic!("the task has not answered yet"),
            () = ready(()) => {}
        }
        assert!(pack.is_some());

        let expected = PackPreparation::failed(PACK_ANSWER.to_owned());
        answer_tx.send(expected.clone()).unwrap();
        assert_eq!(pack_done(&mut pack).await, expected);
        assert!(pack.is_none());
    }

    const NOT_WAITED_FOR: &str = "nothing may touch a session its host still holds";
    const NOT_LET_GO: &str = "the session is free once its host let go of it";
    const CWD: &str = "/tmp";
    /// Longer than any retry of a claim. The clock is paused.
    const HOLDS_ON: Duration = Duration::from_secs(5);

    /// What the event loop does with a session of the list.
    #[derive(Clone, Copy, PartialEq)]
    enum Picked {
        Open,
        Delete,
    }

    /// The host of a session a tab left writes its end for longer than a claim
    /// is tried for, and the user hears what holds it up.
    #[test_case(Picked::Open ; "to_open")]
    #[test_case(Picked::Delete ; "to_delete")]
    #[tokio::test(start_paused = true)]
    async fn a_session_a_tab_left_is_waited_for(picked: Picked) {
        let dir = TempDir::new().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let writer = Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0));
        let mut session = AppSession::new(&test_model().spec(), CWD);
        session.push_message(Message::user(USER_TEXT.into()));
        let id = session.id;
        let held = OpenSession::claimed(session, &storage);
        held.claim.persist(&held.session).unwrap();

        let (host, left) = CancelToken::new();
        let (tell, mut told) = unbounded_channel();
        let let_go = until_let_go(Some(left), tell);
        let (weak, dir) = (Arc::downgrade(&writer), storage.clone());
        let mut answer = tokio::spawn(async move {
            if picked == Picked::Open {
                return open_stored(id, dir, let_go).await.map(drop);
            }
            let (done, deleted) = oneshot::channel();
            let done = |result| drop(done.send(result));
            delete_stored(id, weak, let_go, done).await;
            deleted.await.unwrap().map_err(|error| error.to_string())
        });
        let waited = timeout(HOLDS_ON, &mut answer).await;
        assert!(waited.is_err(), "{NOT_WAITED_FOR}");
        assert_eq!(told.recv().await.as_deref(), Some(LEAVING_MSG));

        drop(held);
        host.cancel();
        assert_eq!(answer.await.unwrap(), Ok(()), "{NOT_LET_GO}");
        let is_stored = AppSession::read_only(id, &storage).is_ok();
        assert_eq!(is_stored, picked == Picked::Open);
    }

    const OPEN_ERROR: &str = "no such session";

    #[tokio::test]
    async fn a_panicked_open_answers_nothing_and_frees_the_slot() {
        let mut opening = Some(AbortOnDropHandle::new(tokio::spawn(async {
            panic!("the read broke")
        })));
        assert!(answered(&mut opening).await.is_none());
        assert!(opening.is_none());
    }

    #[tokio::test]
    async fn a_dropped_open_wait_keeps_the_read() {
        let (go_tx, go_rx) = oneshot::channel::<()>();
        let (reply_tx, _reply_rx) = oneshot::channel();
        let mut opening = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            go_rx.await.unwrap();
            Box::new(OpenedSession(
                PendingFocus {
                    reply_tx,
                    from: MakiId::generate(),
                },
                Err(OPEN_ERROR.to_owned()),
            ))
        })));
        tokio::select! {
            biased;
            _ = answered(&mut opening) => panic!("the read has not answered yet"),
            () = ready(()) => {}
        }
        assert!(opening.is_some());

        go_tx.send(()).unwrap();
        let answer = answered(&mut opening).await.unwrap();
        assert!(matches!(&*answer, OpenedSession(_, Err(e)) if e == OPEN_ERROR));
        assert!(opening.is_none());
    }
}
