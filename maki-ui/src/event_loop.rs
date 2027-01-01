//! Multi-session supervisor: every session owns an `App` + `RemoteTab` and
//! keeps draining agent events while backgrounded; only the focused session
//! renders and receives input. `SpawnCtx` carries the shared resources needed
//! to put a tab on a session at any point.
//!
//! The loop is async and selects over every event source at once (terminal
//! input through [`InputReader`], plugin actions, agent events, timers), so
//! it wakes the moment any of them has something and never blocks a worker:
//! it runs under `block_on` on the main thread.

use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::future::{Future, pending, ready};
use std::mem;
use std::path::Path;
use std::slice;
use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};

use crossterm::event::{
    Event, KeyEvent, KeyEventKind, MouseButton, MouseEvent as CtMouseEvent, MouseEventKind,
};
use futures::future::{LocalBoxFuture, join, join_all, select_all};
use maki_agent::{CancelToken, UiWaker};
use maki_config::{ModelPolicy, UiConfig};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{InputMode, InputRequest, Key, PackCommand, PackPreparation, UiAction, UiReply};
use maki_protocol::{
    ApiError, CompactionStage, ConfigChange, Draft, HostLink, LinkState,
    OpenSession as HostedSession, RunCause, RunOutcome, SessionApi, SessionEvent, SessionId,
    SessionInfo, SessionView, StartConfig, SubscriptionId, TerminalProgram, UiAnswer, UiCallId,
};
use maki_providers::model_registry;
use maki_providers::provider::login_model;
use maki_providers::{Model, ModelError, ModelTier, Role};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, MakiIdParseError};
use maki_storage::model::{persist_model, push_recent, read_expanded_providers, read_recents};
use maki_storage::state_writer::StateWriter;
use ratatui::layout::Rect;
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::coop::unconstrained;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{sleep, timeout};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use crate::agent::{HostUpdate, Left, RemoteTab, TabQueue, is_refused};
use crate::app::next::{STAYED_MSG, UNSENT_DRAFT};
use crate::app::plugin_calls::EditedCopy;
use crate::app::session::policy;
use crate::app::{
    App, Attention, ByUser, Client, Msg, Notification, OwnHost, QueuedMessage, normalize_preview,
    turn_response,
};
use crate::appearance::{self, Background};
use crate::backend::Tui;
use crate::color_compat;
use crate::components::command::ParsedCommand;
use crate::components::input::Submission;
use crate::components::keybindings::key;
use crate::components::model_picker::PickerMemory;
use crate::components::{Action, ExitRequest, Reply};
use crate::decor_worker;
use crate::input::InputReader;
use crate::present::{Caret, present};
use crate::reopen::{Lives, renew};
use crate::repaint::{Dirty, FRAME_BUDGET, IDLE_POLL};
use crate::{Exit, InputLeft, LeftUi, OpenedTab, TabLeft, remote_terminal};

use crate::terminal::{
    self, BlockedKind, ProgramResumeReporter, ProgramState, ProgramStatusReporter, cursor_style,
};
use crate::terminal_image;

/// Max events handled per frame so a flood cannot starve rendering.
const DRAIN_BUDGET: usize = 256;
const AGENT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const SESSIONS_COMMAND: &str = "/sessions";
/// Read by `plugins/sessions`.
const SESSIONS_ON_LATEST: &str = "latest";
const PACK_PREPARING: &str = "Checking packages...";
const PACK_BUSY_ERR: &str = "a package command is already running";
const PACK_PANIC_ERR: &str = "the package command stopped unexpectedly";
const FORKED_MSG: &str = "Forked, {key} to switch back";
const OPENING_MSG: &str = "Opening a session...";
const BACK_ON: &str = "Back on";
const NO_NEXT: &str = "no other session";
const GOES_ON: &str = "The session goes on there. Press Enter to connect again";
const RENEWING: &str = "Asking the host to start anew...";
const ONE_TAB_MSG: &str = "all tabs share the host of this folder, so /cd works with one tab only";
const IS_OVER: &str = "The session is over";
const STARTS_ANOTHER: &str = "/new starts another";
/// How often the next host is asked for the session of one that ended. The process before may
/// still hold it, or have yet to store it, for some seconds.
const REOPEN_TRIES: u32 = 10;
const REOPEN_PAUSE: Duration = Duration::from_secs(1);
/// How long a `/new` or a `/fork` waits for a setting picked right before it.
const SETTINGS_WAIT: Duration = Duration::from_secs(3);
const NOT_REOPENED: &str = "the host could not open it again";
const SIGNED_IN: &str = "Signed in. /model lists the models";
const TERMINAL_OVER: &str = "The terminal is over";
const LEAVING_OFFLINE: &str = "Leaving, waiting up to 3s for";
const MODEL_POLICY_ERR: &str = "Model is not allowed by policy";
const INVALID_MODEL_ERR: &str = "Invalid model";
const SUSPEND_UNAVAILABLE_MSG: &str = "Ctrl+Z needs a job control shell";
const CWD_GONE_FLASH: &str = "current directory no longer exists. /cd to move elsewhere";
/// A `/reload` cannot ask the terminal: its input reader owns the tty.
const RESTART_FOR_BACKGROUND: &str =
    "ui.theme: restart Maki to detect the terminal background, using dark until then";

pub struct EventLoopParams {
    /// It runs the sessions of all tabs.
    pub host: Arc<dyn SessionApi>,
    /// The way to it.
    pub link: Arc<dyn HostLink>,
    /// As the screen names it, for a user who has to know which machine it is on. `None` for
    /// one in this process.
    pub host_name: Option<String>,
    /// Only for a host in this process. Without it nothing of this machine's stack is there:
    /// no plugin, no provider and no session file.
    pub own_host: Option<OwnHost>,
    /// What plugins of this process ask of the input box and the terminal. The host answers
    /// all else.
    pub asks: UnboundedReceiver<UiAction>,
    pub waker: UiWaker,
    /// At least one.
    pub tabs: Vec<OpenedTab>,
    pub focused: usize,
    pub needs_login: bool,
    /// Open the session picker, unless a login has to come first.
    pub pick_session: bool,
    pub exit_on_done: bool,
    /// How long `exit_on_done` waits for background work, `None` for not at all.
    pub background_wait: Option<Duration>,
    /// The user passed `--yolo`, which the host ignores for a session that was open.
    pub asked_yolo: bool,
    /// What the user passed as `--model`, which such a session ignores too.
    pub asked_model: Option<String>,
    pub startup_warnings: Vec<String>,
    pub startup_notice: Option<String>,
    /// Shown in a popup that stays up until dismissed, not a flash.
    pub startup_alert: Option<String>,
    /// Of this machine, for what is of no session, like the theme.
    pub storage: StateDir,
    /// The next UI of this process gets the same one, so what they write lands in order.
    pub state_writer: StateWriter,
    /// Hears the id of each session the user starts here.
    pub on_started: fn(&str),
    pub ui_config: UiConfig,
    pub input_history_size: usize,
    /// Caps stderr.log, where the TUI sends fd 2.
    pub max_log_bytes: u64,
    /// Quits as the user does.
    pub stop: CancelToken,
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

    fn attention(&self) -> Option<&Attention> {
        match self {
            Self::NeedsInput(attention) => Some(attention),
            Self::Working | Self::Idle => None,
        }
    }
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
/// not make it forget the one next to it. Each tab says whether it has content.
fn select_program_resume<T>(
    mut tabs: impl Iterator<Item = (bool, T)> + Clone,
    focused: usize,
) -> Option<T> {
    let has_content = |tab: &(bool, T)| tab.0;
    let tab = tabs.clone().nth(focused).filter(has_content);
    let (_, tab) = tab.or_else(|| tabs.find(has_content))?;
    Some(tab)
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

/// One tab: the UI state of a session and the way to it, whichever host runs it.
struct Tab {
    app: App,
    end: RemoteTab,
    /// The prompts its host never got, and if that ended all it took along. The user sees them
    /// in the chat, and once the session is over also as maki exits.
    unsent: Vec<String>,
    notifications: RunNotificationState,
    /// Looks up the model a login in this tab lands on. A pick made meanwhile
    /// in the same tab drops it.
    login: Option<AbortOnDropHandle<Result<String, ModelError>>>,
    /// The next host is asked for the session, as its own ended.
    reopening: Option<AbortOnDropHandle<Reopened>>,
    lives: Lives,
}

/// What comes behind a tab that goes.
#[derive(Clone, Copy, PartialEq)]
enum Behind {
    /// Nothing that would open its session again.
    Nobody,
    /// The end of this process.
    TheEnd,
    /// The next host and UI of this process.
    NextHost,
    /// The next UI, see [`Exit::Redial`].
    NextUi,
}

impl Behind {
    /// Results wait for the next one then, or the end of this one would cut the runs they start.
    fn ends_host(self) -> bool {
        matches!(self, Self::TheEnd | Self::NextHost)
    }

    fn has_next_tab(self) -> bool {
        matches!(self, Self::NextHost | Self::NextUi)
    }
}

impl Tab {
    fn new(app: App, end: RemoteTab) -> Self {
        Self {
            app,
            end,
            unsent: Vec::new(),
            notifications: RunNotificationState::default(),
            login: None,
            reopening: None,
            lives: Lives::default(),
        }
    }

    fn id(&self) -> MakiId {
        self.app.state.id
    }

    /// The tab hears no more of the session, and read all it heard.
    fn has_ended(&self) -> bool {
        self.end.is_finished() && self.end.host_rx.is_empty()
    }

    fn program_state(&self) -> (ProgramState, Option<String>) {
        match &SessionStatus::of(&self.app) {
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

    fn follow(&mut self, update: HostUpdate) -> Vec<Action> {
        let gone = match &update {
            HostUpdate::ItemGone { item, .. } => Some(item),
            _ => None,
        };
        // The chat of a tab whose host ended goes with it.
        if let Some(note) = update.note()
            && (gone.is_some() || self.end.starts_over())
        {
            if gone.is_some() {
                self.app.show_lost(note);
            }
            // One that the box gets is told with that.
            if !gone.is_some_and(|item| self.end.queue.is_undelivered(item)) {
                self.unsent.push(note.to_owned());
            }
        }
        let queue = &self.end.queue;
        follow_host(&mut self.app, queue, &mut self.notifications, update)
    }

    /// Sends the run the app just started.
    fn send(&mut self, message: QueuedMessage) {
        self.notifications.restart(&mut self.app);
        self.app.send_started(message);
    }

    /// Pushes a compaction to the queue, so a mid-run request lands at the
    /// run's next boundary instead of racing its history.
    fn queue_compact(&mut self, instructions: Option<String>) {
        self.notifications.restart(&mut self.app);
        self.app.queue_compact(instructions);
    }

    /// The host ended, and the next one is asked for the session, as the next UI does after a
    /// `/reload`. Until it has that the tab stays as it was, with its box and what it sent.
    fn reopen(&mut self, host: Arc<dyn SessionApi>, way: Arc<dyn HostLink>) {
        self.notifications.reset();
        self.app.awaits_reopen();
        let left = TabLeft {
            // The user may type on meanwhile.
            draft: Draft::default(),
            ..self.app.tab_left()
        };
        let reopening = tokio::spawn(open_again(host, way, left, self.lives));
        self.reopening = Some(AbortOnDropHandle::new(reopening));
    }

    /// The way to the host is gone, and the box gets the prompts that never went it.
    fn take_undelivered(&mut self) {
        let undelivered = self.end.queue.take_undelivered();
        if !undelivered.is_empty() {
            self.app.take_back(undelivered);
        }
    }

    /// What went with the host before, each thing once.
    fn tell_lost(&mut self, notes: impl Iterator<Item = String>) {
        self.unsent = notes.collect();
        self.unsent.dedup();
        for note in &self.unsent {
            self.app.show_lost(note);
        }
    }

    /// The tab goes, and its session goes on. Returns what opens it again, and once its host
    /// heard all the tab had to say, what the user has to hear. What is `behind` has to tell him
    /// of the rest.
    fn leave(mut self, behind: Behind) -> (TabLeft, impl Future<Output = Vec<String>>) {
        self.app.stay();
        self.take_undelivered();
        let Self {
            mut app,
            end,
            unsent,
            ..
        } = self;
        if behind.ends_host() {
            end.host_ends();
            end.queue.sync_hold(true);
        }
        let is_over = app.is_over() || end.starts_over();
        app.leave();
        let mut tab = app.tab_left();
        let draft = match behind.has_next_tab() {
            true => {
                let unrun = end.queue.take_unrun(!tab.has_messages);
                tab.input = Some(app.input_left(unrun));
                String::new()
            }
            false => tab.draft.text.clone(),
        };
        let heard = async move {
            let Left {
                notes,
                is_told,
                is_overwritten,
            } = end.leave().await;
            let shown = unsent.into_iter().filter(|_| is_over);
            let is_there = is_told && !is_overwritten;
            let draft = Some(draft).filter(|draft| !is_there && !draft.is_empty());
            let draft = draft.map(|draft| format!("{UNSENT_DRAFT}: {draft}"));
            shown.chain(notes).chain(draft).collect()
        };
        (tab, heard)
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
        HostUpdate::Session(told) => {
            app.follow(*told, |event| notifications.follow(event));
            // What a plugin asked for acts ahead of the next word of the host.
            return mem::take(&mut app.pending_actions);
        }
        HostUpdate::Resync(resync) => {
            notifications.resync(&resync.view);
            app.resync(resync);
        }
        // Also after a run Esc cut: an end the user saw may wait for this.
        HostUpdate::Drained => notifications.on_drain(),
        HostUpdate::CutElsewhere => app.redraw(),
        HostUpdate::ItemGone { item, note } => {
            app.queue.settled(slice::from_ref(&item), &app.view);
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
        HostUpdate::Refused { message } => {
            // The list shows a switch as done from the key on.
            app.mcp_picker.show(&app.view);
            app.flash(message);
        }
        HostUpdate::Btw { id, update } => {
            if !app.btw_update(&id, update) {
                queue.cancel_btw(id);
            }
        }
        HostUpdate::Rewound => {
            notifications.restart(app);
            return app.rewound(app.state.context_size);
        }
        HostUpdate::RewindTaken(key) => app.settle_rewind(Some(&key)),
        HostUpdate::RewindSkipped { message } => app.rewind_skipped(message),
        HostUpdate::RewindLost { key, message } => app.rewind_lost(&key, message),
        HostUpdate::SubagentAnswered {
            child,
            message,
            refusal,
        } => app.message_answered(&child, &message, refusal.as_deref()),
        HostUpdate::ShellRefused { id, note } => app.shell_refused(&id, &note),
        HostUpdate::PlanTaken => return app.plan_taken(),
        HostUpdate::PlanRefused { message } => app.plan_refused(message),
        HostUpdate::UiAnswered { command, took } => app.host_answered(&command, took),
    }
    Vec::new()
}

/// Why a tab on `host` hears no more of its session, which `told` says if anything does.
fn why_over(host: Option<&str>, link: &LinkState, told: Option<&str>) -> String {
    match link {
        LinkState::Gone(ApiError::Transport { message }) => {
            format!("{}. {GOES_ON}", message.trim_end_matches('.'))
        }
        LinkState::Gone(error) => format!("{error}. {GOES_ON}"),
        LinkState::Up | LinkState::Down { .. } => {
            let on = host.map(|host| format!(" on {host}")).unwrap_or_default();
            let why = told.map(|why| format!(": {why}")).unwrap_or_default();
            format!("{IS_OVER}{on}{why}. {STARTS_ANOTHER}")
        }
    }
}

/// Everything needed to put a tab on a session.
struct SpawnCtx {
    client: Client,
    /// The host of all tabs, for what is of no session and to open another one.
    api: Arc<dyn SessionApi>,
    /// The way to it.
    way: Arc<dyn HostLink>,
    /// The user was told that it is out of reach.
    is_away: bool,
}

impl SpawnCtx {
    /// A tab on a session that a request opened.
    fn tab_on(&self, on_host: OnHost) -> Tab {
        self.first_tab(FirstTab {
            on_host,
            draft: None,
            waiting: Vec::new(),
            input: None,
            lives: Lives::default(),
        })
    }

    fn first_tab(&self, first: FirstTab) -> Tab {
        let (app, end) = first.seat(self.client.clone());
        Tab::new(app, end)
    }

    /// Has the host open what `request` says for the tab on `queue`. A setting the user picked
    /// right before goes first. The request names none that he took back, and could overtake it.
    fn opens(
        &self,
        queue: &TabQueue,
        request: HostedSession,
    ) -> impl Future<Output = OpenedThere> + use<> {
        let (api, way) = (Arc::clone(&self.api), Arc::clone(&self.way));
        let heard = queue.when_settings_heard();
        async move {
            if let Some(heard) = heard {
                let _ = timeout(SETTINGS_WAIT, heard).await;
            }
            open_there(api, way, request).await
        }
    }

    /// The session of `tab` ended, or its host did.
    fn end_if_lost(&self, tab: &mut Tab) {
        if !tab.has_ended() || tab.app.is_over() {
            return;
        }
        if !tab.end.starts_over() {
            tab.notifications.reset();
            let Client { host, link, .. } = &self.client;
            let why = why_over(host.as_deref(), &link.borrow(), tab.end.why_over());
            tab.take_undelivered();
            tab.app.lose_session(why);
        } else if !tab.app.is_awaiting_next() {
            // The user may be on his way to another one, which takes the tab or leaves it.
            tab.reopen(Arc::clone(&self.api), Arc::clone(&self.way));
        }
    }

    /// The host of `tab` ended, and the next one answered for its session. The tab is on that
    /// again, or keeps its chat and its box and says why not.
    fn finish_reopening(&self, tab: &mut Tab, reopened: Option<Reopened>) {
        let why = match reopened {
            Some(Ok((first, notice))) => {
                // The next app recalls it.
                tab.app.save_input_history();
                let client = self.client.clone();
                let lives = first.lives;
                let (app, end) = first.take_over(client, &mut tab.app, &tab.end);
                let next = Tab {
                    lives,
                    ..Tab::new(app, end)
                };
                let before = mem::replace(tab, next);
                return tab.tell_lost(notice.into_iter().chain(before.unsent));
            }
            None | Some(Err(ApiError::Ended { .. } | ApiError::NotFound { .. })) => {
                NOT_REOPENED.to_owned()
            }
            Some(Err(error)) => error.describe(&self.api.info()),
        };
        let Client { host, link, .. } = &self.client;
        let why = why_over(host.as_deref(), &link.borrow(), Some(&why));
        let unrun = tab.end.queue.take_unrun(!tab.app.has_content());
        tab.app.take_back(unrun);
        tab.app.lose_session(why);
    }

    /// What the host is to switch to, as the user picked `spec`. Kept for the next `maki` only
    /// if the host is in this process, as no other one has the models of this machine.
    fn pick_model(&self, spec: String) -> Result<String, String> {
        let Some(own) = &self.client.own_host else {
            return Ok(spec);
        };
        let model = resolve_model(&own.model_policy, &spec)?.spec();
        let memory = &self.client.picker_memory;
        memory.record_recent(&spec, &own.model_policy);
        let picked = model.clone();
        self.client.state_writer.persist(move |dir| {
            persist_model(dir, &picked);
            push_recent(dir, &spec);
        });
        Ok(model)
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

pub(crate) struct EventLoop<'t> {
    terminal: &'t mut Tui,
    sessions: Vec<Tab>,
    focused: usize,
    /// The session that was on screen last frame.
    last_focus: Option<MakiId>,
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
    ui_action_rx: UnboundedReceiver<UiAction>,
    ui_waker: UiWaker,
    /// One package command at a time. The work runs as its own task, so a
    /// second `/packupdate` would otherwise race the first over the same clones
    /// and locks.
    pack: Option<JoinHandle<PackPreparation>>,
    /// The sessions the host opens for the tabs. They come up in the order they were asked
    /// for.
    openings: VecDeque<Opening>,
    /// The other host is asked to end, see [`renew`].
    renewal: Option<AbortOnDropHandle<Renewal>>,
    /// The terminal that takes the place of the screen before anything else happens.
    steps_aside: Option<(SubscriptionId, TerminalProgram, ByUser)>,
    /// Whether the cwd was gone last frame, so the flash shows once per loss.
    cwd_lost: bool,
    /// The sessions the tabs left, each until its host heard of that. They end with what the
    /// user has to hear.
    left: Vec<JoinHandle<Vec<String>>>,
    on_started: fn(&str),
    /// Quits as the user does.
    stop: CancelToken,
}

/// The way to a session, and the session as its host told it.
type OnHost = (RemoteTab, SessionView, SessionInfo);
type OpenedThere = Result<OnHost, ApiError>;
/// The tab on a session that the next host has, and what the user has to hear of that.
type Reopened = Result<(FirstTab, Option<String>), ApiError>;
/// What the user has to hear of a `/reload` or `/trust` on another host.
type Renewal = Result<Option<String>, ApiError>;

/// A tab the UI starts with, or that takes the place of one whose host ended.
pub(crate) struct FirstTab {
    on_host: OnHost,
    draft: Option<Draft>,
    waiting: Vec<String>,
    input: Option<InputLeft>,
    lives: Lives,
}

impl FirstTab {
    pub(crate) async fn open(
        host: Arc<dyn SessionApi>,
        way: Arc<dyn HostLink>,
        opened: OpenedTab,
    ) -> Result<Self, ApiError> {
        let OpenedTab {
            session,
            draft,
            waiting,
            input,
        } = opened;
        Ok(Self {
            on_host: subscribe(host, way, session).await?,
            draft,
            waiting,
            input,
            lives: Lives::default(),
        })
    }

    pub(crate) fn seat(self, client: Client) -> (App, RemoteTab) {
        let (tab, view, SessionInfo { cwd, .. }) = self.on_host;
        let mut app = tab.app(&cwd, view, client);
        // A yolo goes along to the next session only once the tab knows that none is a deny.
        tab.queue.read_permission_rules();
        if let Some(Draft { text, writers }) = self.draft {
            app.restore_input(&text, writers);
        }
        if let Some(input) = self.input {
            app.go_on_from(input.without(&self.waiting));
        }
        app.send_waiting(&self.waiting);
        (app, tab)
    }

    /// In the place of the tab that `before` and `end` are, whose host ended.
    pub(crate) fn take_over(
        self,
        client: Client,
        before: &mut App,
        end: &RemoteTab,
    ) -> (App, RemoteTab) {
        let (mut app, tab) = self.seat(client);
        let unrun = end.queue.take_unrun(!before.has_content());
        app.take_over(before, unrun);
        (app, tab)
    }

    /// There is no screen to show it on.
    pub(crate) async fn leave(self) {
        let (tab, ..) = self.on_host;
        tab.leave().await;
    }
}

struct Opening {
    /// The tab that asked.
    from: MakiId,
    place: Place,
    draft: Option<String>,
    /// A plugin wants the user there, and waits to hear how that went.
    call: Option<UiCallId>,
    task: Option<AbortOnDropHandle<OpenedThere>>,
}

/// Where a session comes up.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    /// In place of one that is done.
    New,
    /// Beside the one it came from.
    Fork,
    /// In place of a blank one, as the user picked it.
    Picked,
    /// In a tab behind the one on screen.
    Behind,
}

impl Place {
    fn of(request: &HostedSession, focus: bool) -> Self {
        match request {
            _ if !focus => Self::Behind,
            HostedSession::New { .. } => Self::New,
            HostedSession::Fork { .. } => Self::Fork,
            HostedSession::Resume { .. } => Self::Picked,
        }
    }

    /// Whether the tab of `app` goes for the session. One that works always stays, as nothing
    /// may run where nobody sees it.
    fn takes(self, app: &App) -> bool {
        let is_idle = SessionStatus::of(app) == SessionStatus::Idle;
        match self {
            Self::New => is_idle,
            Self::Picked => is_idle && app.is_blank(),
            Self::Fork | Self::Behind => false,
        }
    }
}

/// One item from any of the event loop's sources; `None` from `next_wake`
/// means the wait timed out (animation/idle tick).
enum Wake {
    Input(Event),
    InputGone,
    Ui(UiAction),
    /// Nothing to handle. The tick after every wake takes in what plugins changed.
    Plugins,
    /// Nothing to handle either. The tick takes in what the worker finished
    /// for the chat input.
    Decor,
    Host(usize, HostUpdate),
    Warn(String),
    Pack(Box<PackPreparation>),
    /// The model a login in this tab lands on.
    LoggedIn(usize, Result<String, ModelError>),
    /// The next host has the session of this tab, or does not give it back. `None` when the
    /// task panicked.
    Reopened(usize, Box<Option<Reopened>>),
    /// `None` when the task panicked.
    Renewed(Option<Renewal>),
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

/// The oldest session the host opens, or never, while none is asked for.
async fn opened_there(openings: &mut VecDeque<Opening>) -> Option<OpenedThere> {
    match openings.front_mut() {
        Some(opening) => answered(&mut opening.task).await,
        None => pending().await,
    }
}

/// Resolves as the way to the host changes, which that to one of this process never does.
async fn link_changed(link: &mut watch::Receiver<LinkState>) {
    if link.changed().await.is_err() {
        pending().await
    }
}

/// Opens what `request` says on `host`, and a tab on it.
async fn open_there(
    host: Arc<dyn SessionApi>,
    way: Arc<dyn HostLink>,
    request: HostedSession,
) -> OpenedThere {
    let info = host.open(request).await?;
    subscribe(host, way, info).await
}

async fn subscribe(
    host: Arc<dyn SessionApi>,
    way: Arc<dyn HostLink>,
    info: SessionInfo,
) -> OpenedThere {
    let (tab, view) = RemoteTab::open(host, way, info.id.clone()).await?;
    Ok((tab, view, info))
}

/// The session of `left` on the next host, as its own ended, the last of those with these
/// `lives`. Fails with what ends the tab.
pub(crate) async fn open_again(
    host: Arc<dyn SessionApi>,
    way: Arc<dyn HostLink>,
    left: TabLeft,
    mut lives: Lives,
) -> Reopened {
    lives.end()?;
    let mut tries = 0;
    loop {
        lives.begin();
        let error = match try_again(&host, &way, &left).await {
            Ok((first, notice)) => return Ok((FirstTab { lives, ..first }, notice)),
            Err(error) => error,
        };
        if is_refused(&*way, &error) {
            return Err(error);
        }
        match &error {
            // One of the link, and of a host on its way down, passes.
            ApiError::Transport { .. } => lives.end()?,
            _ => tries += 1,
        }
        if tries == REOPEN_TRIES {
            return Err(error);
        }
        debug!(%error, "the host did not open the session again yet");
        sleep(REOPEN_PAUSE).await;
    }
}

async fn try_again(
    host: &Arc<dyn SessionApi>,
    way: &Arc<dyn HostLink>,
    left: &TabLeft,
) -> Reopened {
    let resumed = host.open(left.resume()).await;
    let (opened, notice) = left.reopened(&**host, resumed).await?;
    let first = FirstTab::open(Arc::clone(host), Arc::clone(way), opened).await?;
    Ok((first, notice))
}

/// The first host update or end of a task from any session.
async fn session_wake(sessions: &mut [Tab]) -> Wake {
    let waits: Vec<LocalBoxFuture<'_, Wake>> = sessions
        .iter_mut()
        .enumerate()
        .flat_map(|(i, rt)| {
            let host_rx = &mut rt.end.host_rx;
            let login = &mut rt.login;
            let reopening = &mut rt.reopening;
            [
                Box::pin(async move { Wake::Host(i, next_or_pending(host_rx).await) })
                    as LocalBoxFuture<'_, Wake>,
                Box::pin(async move {
                    match answered(login).await {
                        Some(spec) => Wake::LoggedIn(i, spec),
                        None => pending().await,
                    }
                }),
                Box::pin(async move { Wake::Reopened(i, Box::new(answered(reopening).await)) }),
            ]
        })
        .collect();
    if waits.is_empty() {
        return pending().await;
    }
    select_all(waits).await.0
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

impl<'t> EventLoop<'t> {
    /// `opened` are the tabs of `params`.
    pub(crate) async fn new(
        terminal: &'t mut Tui,
        params: EventLoopParams,
        opened: Vec<FirstTab>,
    ) -> Result<Self> {
        let EventLoopParams {
            host,
            link,
            host_name,
            own_host,
            asks,
            waker,
            tabs: _,
            focused,
            needs_login,
            pick_session,
            exit_on_done,
            background_wait,
            asked_yolo,
            asked_model,
            mut startup_warnings,
            startup_notice,
            startup_alert,
            storage,
            state_writer,
            on_started,
            ui_config,
            input_history_size,
            max_log_bytes: _,
            stop,
        } = params;
        apply_theme(&ui_config, &mut startup_warnings);
        warm_up();

        let own_host = own_host.map(Arc::new);
        let picker_memory = own_host.as_ref().map(|own| {
            let recent = read_recents(&storage).into_iter();
            let recent = recent.filter(|spec| own.model_policy.allows(spec));
            PickerMemory::new(recent.collect(), read_expanded_providers(&storage))
        });
        // The command a terminal would run again is one for this machine.
        let program_resume = own_host
            .as_ref()
            .and_then(|own| ProgramResumeReporter::new(&own.config));
        let ctx = SpawnCtx {
            client: Client {
                storage,
                state_writer,
                ui_config,
                input_history_size,
                picker_memory: Arc::new(picker_memory.unwrap_or_default()),
                host: host_name.map(Arc::from),
                link: link.state(),
                own_host,
            },
            api: host,
            way: link,
            is_away: false,
        };

        let tabs = opened.into_iter().map(|first| ctx.first_tab(first));
        let mut tabs: Vec<Tab> = tabs.collect();
        let Some(last) = tabs.len().checked_sub(1) else {
            return Err(eyre!("event loop needs at least one session"));
        };
        let focused = focused.min(last);
        let app = &mut tabs[focused].app;
        if exit_on_done {
            app.exit_when_done(background_wait);
        }
        if asked_yolo {
            app.check_yolo_taken();
        }
        if let Some(asked) = asked_model {
            app.check_model_taken(&asked);
        }
        if needs_login {
            app.login_picker.open(app.storage.clone());
        } else if pick_session {
            let command = ParsedCommand {
                name: SESSIONS_COMMAND.into(),
                args: SESSIONS_ON_LATEST.into(),
                bang: false,
            };
            // The host opens nothing before it knows the size.
            let Rect { width, height, .. } = size_of(terminal);
            app.tell_sight(width, height, true);
            app.execute_command(command);
        }
        let mcp_error = app.view.mcp_error.as_ref();
        let mcp_error = mcp_error.map(|error| format!("MCP config error: {error}"));
        let flashes = startup_notice.into_iter().chain(startup_warnings);
        for flash in flashes.chain(mcp_error) {
            app.queue_flash(flash);
        }
        if let Some(alert) = startup_alert {
            app.open_alert(alert);
        }

        let ui_config = &ctx.client.ui_config;
        let notifier = terminal::TerminalNotifier::new(ui_config.notifications).await;
        let program_status = ui_config.program_status.then(ProgramStatusReporter::new);
        let (warn_tx, warn_rx) = unbounded_channel();
        Ok(Self {
            terminal,
            sessions: tabs,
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
            ui_action_rx: asks,
            ui_waker: waker,
            pack: None,
            openings: VecDeque::new(),
            renewal: None,
            steps_aside: None,
            cwd_lost: false,
            left: Vec::new(),
            on_started,
            stop,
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

    pub(crate) async fn run(mut self, initial_prompt: Option<String>) -> LeftUi {
        let result = self.serve(initial_prompt).await;
        self.leave(result).await
    }

    /// The tabs let go of their sessions, of which none ends here. Waits a moment for what
    /// the tabs still had to say.
    async fn leave(mut self, result: Result<()>) -> LeftUi {
        let started = Instant::now();
        let exit = self.focused_app().exit_request.clone();
        let is_slow = self.focused_app().link_trouble().is_some();
        if let Some(host) = &self.ctx.client.host
            && is_slow
            && !matches!(*self.ctx.client.link.borrow(), LinkState::Gone(_))
        {
            let leaving = format!("{LEAVING_OFFLINE} {host}");
            self.focused_app().flash(leaving);
            let _ = self.paint();
        }
        if !self.focused_app().exits_on_done() {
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
        // Nobody reads it any more, and a handler that asks for something would wait in vain.
        self.ui_action_rx.close();
        self.openings.clear();
        let goes_on = matches!(
            exit,
            ExitRequest::Reload | ExitRequest::Pack(_) | ExitRequest::Redial(_)
        );
        let is_here = self.ctx.client.own_host.is_some();
        let behind = match (is_here, goes_on && result.is_ok()) {
            (true, true) => Behind::NextHost,
            (true, false) => Behind::TheEnd,
            (false, true) => Behind::NextUi,
            (false, false) => Behind::Nobody,
        };
        let tabs = mem::take(&mut self.sessions).into_iter();
        let (tabs, leaving): (Vec<_>, Vec<_>) = tabs.map(|tab| tab.leave(behind)).unzip();
        let behind = join_all(mem::take(&mut self.left));
        let (notes, behind) = join(join_all(leaving), behind).await;
        info!(
            tabs = tabs.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "the tabs let go of their sessions"
        );
        let behind = behind.into_iter().filter_map(|notes| notes.ok());
        let exit = match exit {
            ExitRequest::Reload => Exit::Reload(None),
            ExitRequest::Pack(plan) => Exit::Reload(Some(plan)),
            ExitRequest::Redial(folder) => Exit::Redial(folder),
            exit => Exit::Quit(exit.code()),
        };
        LeftUi {
            tabs,
            focused: self.focused,
            unsent: notes.into_iter().chain(behind).flatten().collect(),
            exit: result.map(|()| exit),
        }
    }

    async fn serve(&mut self, initial_prompt: Option<String>) -> Result<()> {
        self.tell_sight();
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
            if let Some((client, program, by_user)) = self.steps_aside.take() {
                self.show_terminal(&client, program, by_user).await;
                dirty = Dirty::YES;
                input_owed = true;
            }
            dirty |= self.tick();
            match self.drain_channels().await {
                Ok((d, input)) => {
                    dirty |= d;
                    input_owed |= input;
                }
                Err(e) => break Err(e),
            }
            if self.steps_aside.is_some() {
                continue;
            }
            self.tell_sight();
            for rt in &mut self.sessions {
                rt.app.sync_host();
                let _ = rt.app.tell_plugins();
            }
            let paint_in = last_paint.map_or(Duration::ZERO, |at| {
                FRAME_BUDGET.saturating_sub(at.elapsed())
            });
            if (input_owed || paint_in.is_zero()) && dirty.take() {
                if let Err(e) = self.paint() {
                    break Err(e);
                }
                // A window hears its size from the frame that drew it.
                let _ = self.focused_app().tell_plugins();
                last_paint = Some(Instant::now());
                input_owed = false;
            }

            if let Some(i) = self.sessions.iter().position(|rt| {
                rt.app.exit_request != ExitRequest::None
                    && !rt.notifications.waiting_for_drain()
                    && !rt.app.awaits_background(Instant::now())
            }) {
                // A backgrounded session can finish an `exit_on_done` turn.
                // Focus it so shutdown reports its exit code and id.
                self.set_focused(i);
                self.emit_notifications();
                break Ok(());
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

    /// Ahead of all the user does there.
    fn tell_sight(&mut self) {
        let Rect { width, height, .. } = self.terminal_area();
        for (idx, rt) in self.sessions.iter_mut().enumerate() {
            rt.app.tell_sight(width, height, idx == self.focused);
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
        tokio::select! {
            biased;
            event = self.input.next() => event.map_or(Wake::InputGone, Wake::Input),
            action = next_or_pending(&mut self.ui_action_rx) => Wake::Ui(action),
            () = self.ui_waker.woken() => Wake::Plugins,
            () = decor_worker::wakes().woken() => Wake::Decor,
            Some(warning) = self.warn_rx.recv() => Wake::Warn(warning),
            preparation = pack_done(&mut self.pack) => Wake::Pack(Box::new(preparation)),
            () = link_changed(&mut self.ctx.client.link) => Wake::Link,
            opened = opened_there(&mut self.openings) => Wake::OpenedThere(Box::new(opened)),
            renewed = answered(&mut self.renewal) => Wake::Renewed(renewed),
            () = self.stop.cancelled() => Wake::Stop,
            wake = session_wake(&mut self.sessions) => wake,
        }
    }

    fn handle_wake(&mut self, wake: Wake) -> Result<()> {
        match wake {
            Wake::Input(ev) => self.handle_input(ev),
            Wake::InputGone => return Err(eyre!("terminal input reader stopped")),
            Wake::Ui(action) => self.handle_ui_action(action),
            Wake::Plugins | Wake::Decor => {}
            Wake::Host(i, update) => self.handle_host(i, update),
            Wake::Warn(warning) => self.focused_app().flash(warning),
            Wake::Pack(preparation) => self.finish_pack(*preparation),
            Wake::LoggedIn(i, Ok(spec)) => self.change_model(i, spec),
            Wake::LoggedIn(_, Err(error)) => self.focused_app().flash(error.to_string()),
            Wake::Reopened(i, reopened) => {
                self.ctx.finish_reopening(&mut self.sessions[i], *reopened);
            }
            Wake::Renewed(renewed) => self.finish_renewal(renewed),
            Wake::Link => self.note_link(),
            Wake::OpenedThere(opened) => self.finish_open_there(*opened),
            Wake::Stop => {
                self.stop = CancelToken::none();
                // A terminal that goes away brings the session back by the report.
                self.program_resume = None;
                let actions = self.focused_app().quit_with(ExitRequest::Success);
                self.dispatch(self.focused, actions);
            }
        }
        Ok(())
    }

    /// One `getcwd` a frame, so a deleted directory is reported before it
    /// surfaces as an unrelated "no such file". The frame that flashes owes a
    /// paint, or an idle loop lets it expire unseen.
    fn watch_cwd(&mut self) -> Dirty {
        // The sessions of another host do not run in the folder of this process.
        if self.ctx.client.own_host.is_none() {
            return Dirty::NO;
        }
        let lost = env::current_dir().is_err();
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
        self.close_deleted_sessions();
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
            // The next key is for the shell.
            if self.steps_aside.is_some() {
                break;
            }
            match self.pending_wake().await {
                Some(wake) => {
                    input |= matches!(wake, Wake::Input(_));
                    self.handle_wake(wake)?;
                    dirty = Dirty::YES;
                }
                None => break,
            }
        }

        // These only fire Lua autocmds. Anything a handler does comes back
        // as a `UiAction` on the next wake, which repaints then.
        self.announce_input_of_another_tab();
        self.sessions[self.focused]
            .app
            .announce_mode(&mut self.last_mode);
        for rt in &mut self.sessions {
            rt.app.settle_stranded_parts();
        }
        self.emit_notifications();
        self.emit_program_status();
        self.emit_program_resume();
        // An `exit_on_done` exit waits on `Drained`, or on the run of a result. A dead
        // host task can never send either, so fail instead of hanging forever.
        let now = Instant::now();
        if let Some(runtime) = self.sessions.iter().find(|rt| {
            rt.app.exit_request != ExitRequest::None
                && (rt.notifications.waiting_for_drain() || rt.app.awaits_background(now))
                && rt.has_ended()
        }) {
            return Err(eyre!(
                "agent for session {} stopped before queue drain",
                runtime.id()
            ));
        }
        Ok((dirty, input))
    }

    /// What acts on the box or the terminal at once. The host has all else.
    fn handle_ui_action(&mut self, action: UiAction) {
        match action {
            UiAction::SetWindowTitle(title) => {
                if let Err(error) = terminal::set_window_title(&title) {
                    warn!(%error, "failed to set window title");
                }
            }
            UiAction::Input { req, reply_tx } => {
                let (reply, actions) = self.handle_input_request(req);
                let _ = reply_tx.send(reply);
                self.dispatch(self.focused, actions);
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
            _ => debug!("a plugin asked the terminal for what its host answers"),
        }
    }

    /// Exits with the editor's status code; `-1` (flashed on the session's
    /// app) when the editor could not be launched.
    fn open_editor(&mut self, idx: usize, path: &Path) -> i32 {
        let stop = self.stop.clone();
        match self.lend_terminal(|tui| terminal::open_in_editor(path, tui, &stop)) {
            Ok(code) => code,
            Err(e) => {
                self.sessions[idx].app.flash(e);
                -1
            }
        }
    }

    /// The session goes on meanwhile, and its news are on the screen that comes back.
    async fn show_terminal(
        &mut self,
        client: &SubscriptionId,
        program: TerminalProgram,
        by_user: ByUser,
    ) {
        self.clear_program_status();
        self.read_hosts(false);
        let is_login = program == TerminalProgram::Login;
        let ended = {
            let _pause = self.input.pause();
            let (host, stop) = (&*self.ctx.api, &self.stop);
            remote_terminal::show(self.terminal, host, client, program, by_user, stop).await
        };
        self.read_hosts(true);
        self.focused_app().back_from_terminal();
        self.focus.on_resume();
        if let Some(reporter) = &mut self.program_resume {
            reporter.repeat();
        }
        match ended {
            Ok(0) if is_login => self.focused_app().flash(SIGNED_IN.into()),
            Ok(_) => {}
            Err(why) => self.focused_app().flash(format!("{TERMINAL_OVER}: {why}")),
        }
    }

    /// Nothing else happens here until `act` is done with the terminal.
    fn lend_terminal<T>(&mut self, act: impl FnOnce(&mut Tui) -> T) -> T {
        self.read_hosts(false);
        let done = {
            let _pause = self.input.pause();
            act(self.terminal)
        };
        self.focus.on_resume();
        self.read_hosts(true);
        done
    }

    fn read_hosts(&self, on: bool) {
        for rt in &self.sessions {
            rt.end.queue.reads(on);
        }
    }

    fn edit_for_plugin(&mut self, idx: usize, call: UiCallId, path: &Path, text: Option<String>) {
        let Some(text) = text else {
            let code = self.open_editor(idx, path);
            let answer = UiAnswer::Edited { code, text: None };
            return self.sessions[idx].app.answer_call(call, answer);
        };
        match EditedCopy::of(path, text) {
            Ok(copy) => {
                let code = self.open_editor(idx, copy.path());
                self.sessions[idx].app.edited_copy(call, code, copy);
            }
            Err(why) => {
                let answer = UiAnswer::Refused { why };
                self.sessions[idx].app.answer_call(call, answer);
            }
        }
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
            (state, i == focused, (rt.app.title(), msg))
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
            let tabs = self.sessions.iter().map(|rt| &rt.app);
            let tabs = tabs.map(|app| (app.has_content(), &app.state));
            let session = select_program_resume(tabs, self.focused);
            // `/cd` moves the whole process, but `state.cwd` only of its tab.
            let here = env::current_dir().ok();
            let session = session.map(|session| {
                let cwd = here.as_deref().unwrap_or(&session.cwd);
                (session.id, cwd.to_string_lossy())
            });
            reporter.report(session.as_ref().map(|(id, cwd)| (*id, &**cwd)));
        }
    }

    /// One diff per frame covers whatever brings another session to the front. Only the
    /// focused tab ticks, so one in the background never diffs its own input, and without
    /// this a handler keeps acting on the text of the tab it came from.
    fn announce_input_of_another_tab(&mut self) {
        let id = self.sessions[self.focused].id();
        let last = self.last_focus.replace(id);
        if last.is_some_and(|last| last != id) {
            self.focused_app().announce_input();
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
        size_of(self.terminal)
    }

    fn position(&self, id: MakiId) -> Option<usize> {
        self.sessions.iter().position(|rt| rt.id() == id)
    }

    /// The single place that removes a runtime: keeps `focused` pointing at
    /// the same session afterwards. The focused runtime itself is never
    /// removable, so `sessions` stays non-empty.
    fn remove_runtime(&mut self, idx: usize) -> Tab {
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

    fn push_runtime(&mut self, rt: Tab) -> usize {
        self.sessions.push(rt);
        self.sessions.len() - 1
    }

    /// Goes where a plugin wants the user, or has the session in a tab behind.
    fn open_for_plugin(&mut self, idx: usize, call: UiCallId, session: SessionId, focus: bool) {
        let app = &mut self.sessions[idx].app;
        let id = match parse_session_id(&session.0) {
            Ok(id) => id,
            Err(why) => return app.answer_call(call, UiAnswer::Refused { why }),
        };
        if let Some(at) = self.position(id) {
            self.answer_opened(idx, call, focus);
            if focus {
                self.set_focused(at);
            }
            return;
        }
        let app = &mut self.sessions[idx].app;
        if let Some(why) = app.cannot_open().filter(|_| focus) {
            let why = why.to_owned();
            return app.answer_call(call, UiAnswer::Refused { why });
        }
        let request = HostedSession::Resume {
            id: session,
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let place = Place::of(&request, focus);
        self.open_there(idx, request, place, None, Some(call));
    }

    /// The session is there. The user goes to it from the one that asked, so that one hears
    /// first that he looks away.
    fn answer_opened(&mut self, from: usize, call: UiCallId, focus: bool) {
        let app = &mut self.sessions[from].app;
        if focus {
            app.looks_at(None);
        }
        app.answer_call(call, UiAnswer::Done);
    }

    /// One the user deletes in `/sessions` while a tab in the background has it. The one in
    /// front stays, as something has to.
    fn close_deleted_sessions(&mut self) {
        for idx in (0..self.sessions.len()).rev() {
            if idx != self.focused && self.sessions[idx].app.is_deleted() {
                drop(self.remove_runtime(idx));
            }
        }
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
        while self.steps_aside.is_none() {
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

    fn reread_model(&mut self, idx: usize) {
        let spec = self.sessions[idx].app.state.model.spec();
        if let Some(own) = &self.ctx.client.own_host
            && let Ok(model) = resolve_model(&own.model_policy, &spec)
        {
            self.sessions[idx].app.state.update_model(&model);
        }
    }

    /// New provider settings or a login: every tab on the model reads it
    /// again, and its session connects again at its next run.
    fn reconnect_models(&mut self, on_provider: Option<&str>) {
        for idx in 0..self.sessions.len() {
            let rt = &self.sessions[idx];
            let model = &rt.app.state.model;
            if on_provider.is_some_and(|slug| *model.provider != *slug) {
                continue;
            }
            let model = model.spec();
            rt.end.queue.configure(ConfigChange::Model { model });
            self.reread_model(idx);
        }
    }

    fn handle_action(&mut self, idx: usize, action: Action) {
        if !self.sessions[idx].app.meets(action.needs()) {
            return;
        }
        match action {
            Action::SendMessage(message) => self.sessions[idx].send(message),
            Action::CancelAgent => self.sessions[idx].notifications.reset(),
            Action::CancelSubagent { tool_use_id } => {
                let queue = &self.sessions[idx].end.queue;
                queue.cancel_subagent(tool_use_id);
            }
            Action::Rewind(cursor) => self.sessions[idx].app.send_rewind(cursor),
            Action::AnswerAsk { ask, answer } => {
                self.sessions[idx].end.queue.answer(ask, answer);
            }
            Action::AnswerForm { ask, answer } => {
                self.sessions[idx].end.queue.answer_form(ask, answer);
            }
            Action::Flash(text) => self.focused_app().flash(text),
            Action::StopTask(call) => self.sessions[idx].end.queue.stop_task(call),
            Action::OpenElsewhere { request, draft } => {
                let place = Place::of(&request, true);
                self.open_there(idx, *request, place, draft, None);
            }
            Action::OpenSession {
                call,
                session,
                focus,
            } => self.open_for_plugin(idx, call, session, focus),
            Action::EditForPlugin { call, path, text } => {
                self.edit_for_plugin(idx, call, &path, text);
            }
            Action::ListFiles { search, reply } => {
                self.ask_host(reply, |host| async move { host.files(search).await });
            }
            Action::ChangeModel(spec) => self.change_model(self.focused, spec),
            Action::RebuildModel => {
                self.reconnect_models(None);
                // The list has the window of each.
                self.sessions[idx].app.look_for_models();
            }
            Action::RefreshProvider { slug } => self.refresh_provider(slug),
            Action::AssignTier(spec, tier) => {
                self.persist_tiers(model_registry::set(spec, tier));
            }
            Action::UnassignTier(spec, tier) => {
                self.persist_tiers(model_registry::unset(&spec, tier));
            }
            Action::Compact(instructions) => {
                self.sessions[idx].queue_compact(instructions);
            }
            Action::ShellCommand {
                id,
                line,
                command,
                visible,
            } => {
                let queue = &self.sessions[idx].end.queue;
                queue.run_shell(id, line, command, visible);
            }
            Action::OpenUrl(url) => {
                if maki_providers::browser::browser_env_uses_tty() {
                    let result = self.lend_terminal(|tui| {
                        terminal::teardown();
                        let result = maki_providers::open_url(&url);
                        terminal::resume(tui);
                        result
                    });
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
                let current_text = self.sessions[idx].app.input_box.buffer.value().to_owned();
                let stop = self.stop.clone();
                let edit = |tui: &mut Tui| terminal::edit_temp_content(&current_text, tui, &stop);
                match self.lend_terminal(edit) {
                    Ok(edited) if edited == current_text => {}
                    Ok(edited) => self.sessions[idx].app.input_box.rewrite_input(&edited),
                    Err(e) => self.sessions[idx].app.flash(e),
                }
            }
            Action::Btw(question) => {
                let rt = &mut self.sessions[idx];
                let id = rt.end.queue.btw(question.clone());
                rt.app.open_btw(id, &question);
            }
            Action::PreparePack(command) => self.start_pack(idx, command),
            Action::RenewHost { trusts } => self.renew_host(idx, trusts),
            Action::MoveThere(folder) => self.move_there(idx, folder),
            Action::OpenTerminal { program, by_user } => {
                let client = self.sessions[idx].end.queue.subscription();
                self.steps_aside = client.map(|client| (client, program, by_user));
            }
            Action::Suspend if !terminal::can_suspend() => {
                self.sessions[idx].app.flash(SUSPEND_UNAVAILABLE_MSG.into())
            }
            Action::Suspend => {
                self.clear_program_status();
                self.lend_terminal(terminal::suspend);
                if let Some(reporter) = &mut self.program_resume {
                    reporter.repeat();
                }
            }
            Action::ManualExit => self.sessions[idx].notifications.on_manual_exit(),
        }
    }

    /// The host connects the model at the session's next run. One it
    /// cannot reach fails that run, and the tab takes back the model the
    /// session kept.
    ///
    /// It is the one explicit pick here, which is why it alone writes the last-used file.
    /// Opening an old session must not change what the next `maki` starts on.
    fn change_model(&mut self, idx: usize, spec: String) {
        self.sessions[idx].login = None;
        match self.ctx.pick_model(spec) {
            Ok(model) => self.sessions[idx].app.change(ConfigChange::Model { model }),
            Err(error) => self.focused_app().flash(error),
        }
    }

    /// Prepares a package command as a task.
    ///
    /// Preparation fetches over the network, and inline it would freeze drawing
    /// and input for as long as the slowest remote takes, so the answer comes
    /// back as a wake instead.
    fn start_pack(&mut self, idx: usize, command: PackCommand) {
        let Some(own) = &self.ctx.client.own_host else {
            return;
        };
        if self.pack.is_some() {
            self.sessions[idx].app.flash(PACK_BUSY_ERR.to_owned());
            return;
        }
        self.sessions[idx].app.flash(PACK_PREPARING.to_owned());
        let handle = own.plugins.events.clone();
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

    /// Re-login reconnects every tab on the provider, not just the focused
    /// one. A tab the user has not looked at would otherwise keep using the
    /// credentials that just failed.
    fn refresh_provider(&mut self, slug: String) {
        let idx = self.focused;
        let focused_stays = *self.sessions[idx].app.state.model.provider == *slug;
        self.reconnect_models(Some(&slug));
        if focused_stays {
            return;
        }
        let Some(builtin) = maki_config::providers::builtin_provider(&slug) else {
            return;
        };
        match builtin.default_model {
            Some(spec) => self.change_model(idx, spec.to_owned()),
            None => {
                let Some(own) = &self.ctx.client.own_host else {
                    return;
                };
                let policy = Arc::clone(&own.model_policy);
                let lookup = tokio::spawn(async move { login_model(&slug, &policy).await });
                self.sessions[idx].login = Some(AbortOnDropHandle::new(lookup));
            }
        }
    }

    fn persist_tiers(&self, overrides: BTreeMap<ModelTier, String>) {
        self.ctx
            .client
            .state_writer
            .persist(move |dir| model_registry::persist_overrides(dir, &overrides));
    }
}

/// On the sessions that a request opens.
impl EventLoop<'_> {
    /// What becomes of it is in [`Self::finish_open_there`].
    fn open_there(
        &mut self,
        idx: usize,
        request: HostedSession,
        place: Place,
        draft: Option<String>,
        call: Option<UiCallId>,
    ) {
        let queue = &self.sessions[idx].end.queue;
        let opening = tokio::spawn(self.ctx.opens(queue, request));
        let app = &mut self.sessions[idx].app;
        if place != Place::Behind {
            app.awaits_next();
            app.flash(OPENING_MSG.into());
        }
        self.openings.push_back(Opening {
            from: app.state.id,
            place,
            draft,
            call,
            task: Some(AbortOnDropHandle::new(opening)),
        });
    }

    fn finish_open_there(&mut self, opened: Option<OpenedThere>) {
        let Some(opening) = self.openings.pop_front() else {
            return;
        };
        let from = self.position(opening.from);
        if let Some(from) = from {
            self.sessions[from].app.save_input_history();
        }
        let opened = match opened {
            Some(Ok(on_host)) => Ok(self.ctx.tab_on(on_host)),
            Some(Err(error)) => Err(error.describe(&self.ctx.api.info())),
            None => Err(NO_NEXT.to_owned()),
        };
        let is_behind = opening.place == Place::Behind;
        let waits = from.filter(|from| {
            let app = &self.sessions[*from].app;
            !is_behind && app.is_awaiting_next()
        });
        let is_wanted = is_behind || waits.is_some();
        if let (Some(from), Some(call)) = (from, opening.call) {
            let app = &self.sessions[from].app;
            match &opened {
                Ok(_) if is_wanted => self.answer_opened(from, call, !is_behind),
                Ok(_) => app.answer_call(call, refused_by_user()),
                Err(why) => app.answer_call(call, UiAnswer::Refused { why: why.clone() }),
            }
        }
        match (opened, waits) {
            (Ok(next), Some(from)) => self.go_to(from, next, opening.place, opening.draft),
            (Ok(next), None) if is_wanted && self.position(next.id()).is_none() => {
                self.push_runtime(next);
            }
            // The user took it back as it came, or has a tab on it by now.
            (Ok(next), None) => self.leave_tab(next),
            (Err(why), Some(from)) => self.sessions[from].app.no_next(why),
            (Err(_), None) => {}
        }
    }

    /// The user goes on from the tab `from` in `next`, with what he typed for it meanwhile.
    fn go_to(&mut self, from: usize, mut next: Tab, place: Place, draft: Option<String>) {
        let known = self.position(next.id());
        let app = &mut self.sessions[from].app;
        let mut typed = app.take_typed();
        let takes = known.is_none() && place.takes(app);
        if takes {
            app.hand_typeahead_to(&mut next.app);
        }
        if takes && place == Place::New {
            app.hand_on_draft(&mut typed);
        }
        let app = match known {
            Some(at) => &mut self.sessions[at].app,
            None => &mut next.app,
        };
        let actions = app.go_on_with(draft, typed);
        let at = match known {
            Some(at) => {
                self.leave_tab(next);
                at
            }
            None if takes => {
                let left = mem::replace(&mut self.sessions[from], next);
                if place == Place::New {
                    left.app.fire_session_event(HostEvent::SessionReset {});
                }
                self.leave_tab(left);
                from
            }
            None => self.push_runtime(next),
        };
        self.set_focused(at);
        let app = self.focused_app();
        if place == Place::Fork {
            app.flash(FORKED_MSG.replace("{key}", key::SESSIONS.label));
        }
        if place != Place::Picked {
            let id = app.state.id.to_string();
            (self.on_started)(&id);
        }
        self.dispatch(at, actions);
    }

    /// The user goes on, and hears once the host does what never got there.
    fn leave_tab(&mut self, rt: Tab) {
        let (_, leaving) = rt.leave(Behind::Nobody);
        let tell = self.warn_tx.clone();
        self.left.push(tokio::spawn(async move {
            let notes = leaving.await;
            for note in &notes {
                let _ = tell.send(note.clone());
            }
            notes
        }));
    }

    /// Each tab has its session opened again once the host is gone, as if that had crashed.
    fn renew_host(&mut self, idx: usize, trusts: bool) {
        for rt in &mut self.sessions {
            rt.lives = Lives::default();
        }
        let app = &mut self.sessions[idx].app;
        let session = trusts.then(|| SessionId(app.state.id.to_string()));
        app.flash(RENEWING.into());
        let renewal = tokio::spawn(renew(Arc::clone(&self.ctx.api), session));
        self.renewal = Some(AbortOnDropHandle::new(renewal));
    }

    /// In the chat, as it can be long and a flash is gone too soon.
    fn finish_renewal(&mut self, renewed: Option<Renewal>) {
        let said = match renewed {
            Some(Ok(said)) => said,
            Some(Err(error)) => Some(error.describe(&self.ctx.api.info())),
            None => None,
        };
        if let Some(said) = said {
            self.focused_app().show_notice(said);
        }
    }

    /// Any other tab would be left without a host, or keep one that the next dial lets go of.
    fn move_there(&mut self, idx: usize, folder: String) {
        let is_alone = self.sessions.len() == 1 && self.openings.is_empty();
        let app = &mut self.sessions[idx].app;
        if !is_alone {
            return app.flash(ONE_TAB_MSG.into());
        }
        let actions = app.quit_with(ExitRequest::Redial(Some(folder)));
        self.dispatch(idx, actions);
    }

    /// Until the picker that waits for the answer drops the question.
    fn ask_host<T, F>(&self, mut reply: Reply<T>, ask: impl FnOnce(Arc<dyn SessionApi>) -> F)
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        let host = Arc::clone(&self.ctx.api);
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
        let Some(host) = &self.ctx.client.host else {
            return;
        };
        let back = format!("{BACK_ON} {host}");
        let is_up = *self.ctx.client.link.borrow_and_update() == LinkState::Up;
        if is_up && mem::take(&mut self.ctx.is_away) {
            self.focused_app().flash(back);
        } else {
            self.ctx.is_away = !is_up;
        }
    }

    /// The tabs whose sessions ended, or whose host did.
    fn end_lost_sessions(&mut self) {
        for rt in &mut self.sessions {
            self.ctx.end_if_lost(rt);
        }
    }

    /// The user took the `/new` back, or its tab is gone.
    fn drop_unwanted_opening(&mut self) {
        let is_wanted = |opening: &Opening| {
            let from = self.sessions.iter().find(|rt| rt.id() == opening.from);
            opening.place == Place::Behind || from.is_some_and(|rt| rt.app.is_awaiting_next())
        };
        let unwanted = self.openings.iter().position(|it| !is_wanted(it));
        let unwanted = unwanted.and_then(|at| self.openings.remove(at));
        let Some(Opening {
            from, call, task, ..
        }) = unwanted
        else {
            return;
        };
        if let (Some(from), Some(call)) = (self.position(from), call) {
            let app = &self.sessions[from].app;
            app.answer_call(call, refused_by_user());
        }
        // The host may have opened it by now, and would keep it for nobody.
        self.left.push(tokio::spawn(async move {
            if let Some(task) = task
                && let Ok(Ok(Ok((tab, ..)))) = timeout(AGENT_SHUTDOWN_TIMEOUT, task).await
            {
                tab.leave().await;
            }
            Vec::new()
        }));
    }
}

fn refused_by_user() -> UiAnswer {
    let why = STAYED_MSG.to_owned();
    UiAnswer::Refused { why }
}

fn size_of(terminal: &Tui) -> Rect {
    terminal.size().map(Rect::from).unwrap_or_default()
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
    use crate::AppSession;
    use crate::app::next::HOST_ENDED_MSG;
    use crate::app::tests::{
        MOVED_ID, answer_permission, app_with_moved_call, ask_tool_permission, end_moved_call,
        end_turn, open_question_float, own_client, streaming_app, test_app,
    };

    use crate::components::{Status, input};
    use crate::reopen::SHORT_LIVES_MAX;
    use crossterm::event::KeyCode;
    use maki_agent::channel::try_recv;
    use maki_agent::{ImageSource, TaskEnd};
    use maki_lua::test_support::runtime;
    use maki_lua::{EventHandle, SessionEndReason};
    use maki_protocol::{
        CommittedMessage, DoneReason, EndReason, Failure, FailureKind, ListFilter, MessageId,
        RunId, SameProcess, Seq, Sequenced, SessionTotals, SubscriptionId, TEXT_GAP,
    };
    use maki_providers::{ImageMediaType, Message};
    use maki_server::persist::StorageWriter;
    use maki_server::testing::{EXCLUDED_MODEL, ScriptedProvider, ScriptedStack, Turn};
    use maki_server::{HostParams, HostSettings, LocalHost};
    use maki_storage::input_history::InputHistory;
    use maki_storage::model::read_model;
    use maki_storage::paths::project_root;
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
        let tabs = content.iter().copied().zip(0usize..);
        assert_eq!(select_program_resume(tabs, focused), expected);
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
                message: message.into(),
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

    const LOGIN_MODEL: &str = "copilot/listed-model";
    const LOGIN_GUARD: Duration = Duration::from_secs(30);
    const NEVER_LANDED: &str = "the model of a login lands";

    /// The user may look at another tab by the time the provider answers.
    #[test]
    fn a_login_lands_in_the_tab_it_was_made_in() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tabs = vec![rig.first().await, rig.first().await];
            let found = tokio::spawn(async { Ok(LOGIN_MODEL.to_owned()) });
            tabs[1].login = Some(AbortOnDropHandle::new(found));
            let landing = async {
                loop {
                    if let Wake::LoggedIn(idx, found) = session_wake(&mut tabs).await {
                        break (idx, found.unwrap());
                    }
                }
            };

            let landed = timeout(LOGIN_GUARD, landing).await.expect(NEVER_LANDED);

            assert_eq!(landed, (1, LOGIN_MODEL.to_owned()));
            assert!(tabs[1].login.is_none());
        });
    }

    fn opening(task: impl Future<Output = OpenedThere> + Send + 'static) -> Opening {
        Opening {
            from: MakiId::generate(),
            place: Place::New,
            draft: None,
            call: None,
            task: Some(AbortOnDropHandle::new(tokio::spawn(task))),
        }
    }

    fn not_found() -> ApiError {
        ApiError::NotFound {
            session: SessionId(PACK_ANSWER.into()),
        }
    }

    #[tokio::test]
    async fn a_panicked_open_answers_nothing() {
        let mut openings = VecDeque::from([opening(async { panic!("the open broke") })]);
        assert!(opened_there(&mut openings).await.is_none());
    }

    /// The second one is there first, and still waits for its turn.
    #[tokio::test]
    async fn sessions_come_up_in_the_order_they_were_asked_for() {
        let (go_tx, go_rx) = oneshot::channel::<()>();
        let slow = opening(async move {
            go_rx.await.unwrap();
            Err(not_found())
        });
        let mut openings = VecDeque::from([slow, opening(async { panic!("the open broke") })]);
        tokio::select! {
            biased;
            _ = opened_there(&mut openings) => panic!("the first one is not there yet"),
            () = tokio::task::yield_now() => {}
        }

        go_tx.send(()).unwrap();
        let first = opened_there(&mut openings).await;
        assert!(matches!(first, Some(Err(error)) if error == not_found()));
        openings.pop_front();
        assert!(opened_there(&mut openings).await.is_none());
    }

    const REPLY: &str = "done";
    const TYPED: &str = "half a thought";
    const RUNNING: &str = "run the build";
    const WAITING: &str = "and the docs";
    const LATE: &str = "typed as the host was gone";
    const NOT_ENDED: &str = "a session hangs as its host ends";
    const LOST: &str = "the user never hears of";
    const KNOWN_MODEL: &str = "anthropic/claude-sonnet-4-20250514";
    const OTHER_MODEL: &str = "anthropic/claude-opus-4-20250514";
    const LEVEL: &str = "high";
    const HOSTS_MODEL: &str = "hosts-plugin/secret-1";
    const HOST: &str = "box";
    /// A prompt and its answer.
    const A_TURN: usize = 2;
    const CAP: u32 = 50_000;
    const NOT_OPENED: &str = "the host opens a session";
    const NO_REQUEST: &str = "the tab asks its host for one session";
    const STILL_THERE: &str = "the host ends a session that nobody is on";
    const ENDED_BY_THE_UI: &str = "only the owner of the host may end its sessions";
    /// More steps of the host than a session takes that ends by itself.
    const ROUNDS: usize = 100;

    /// The tabs of this process, on a host that answers each prompt.
    struct Rig {
        ctx: SpawnCtx,
        host: Arc<LocalHost>,
        writer: Arc<StorageWriter>,
        provider: ScriptedProvider,
        dir: TempDir,
    }

    impl Rig {
        fn new() -> Self {
            Self::with([REPLY; 4].map(Turn::Text).into())
        }

        fn with(script: Vec<Turn>) -> Self {
            let dir = TempDir::new().unwrap();
            let storage = StateDir::from_path(dir.path().to_path_buf());
            let writer = Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0));
            let provider = ScriptedProvider::new(script);
            let stack = ScriptedStack::new(provider.clone());
            let host = Arc::new(LocalHost::new(HostParams {
                is_tui: true,
                writer: Some(Arc::clone(&writer)),
                settings: HostSettings {
                    ends_left: true,
                    ..HostSettings::default()
                },
                ..HostParams::new(Arc::new(stack), storage.clone())
            }));
            let ctx = SpawnCtx {
                client: own_client(storage, EventHandle::detached()),
                api: Arc::clone(&host) as _,
                way: Arc::new(SameProcess),
                is_away: false,
            };
            Self {
                ctx,
                host,
                writer,
                provider,
                dir,
            }
        }

        async fn ask(&self, request: HostedSession) -> OnHost {
            let (api, way) = (Arc::clone(&self.ctx.api), Arc::clone(&self.ctx.way));
            let opened = open_there(api, way, request).await;
            opened.map_err(|error| error.to_string()).expect(NOT_OPENED)
        }

        async fn blank(&self) -> OnHost {
            let config = StartConfig {
                model: Some(KNOWN_MODEL.to_owned()),
                ..StartConfig::default()
            };
            let request = HostedSession::New {
                id: None,
                cwd: self.dir.path().to_path_buf(),
                policy: policy(),
                config,
                mcp_servers: Vec::new(),
            };
            self.ask(request).await
        }

        /// A tab as maki starts with one, which knows its rules.
        async fn first(&self) -> Tab {
            let mut tab = self.ctx.tab_on(self.blank().await);
            self.hear_rules(&mut tab).await;
            tab
        }

        /// What the loop does about the one session that `actions` of the tab `from` ask for.
        async fn follow(&self, from: &Tab, actions: Vec<Action>) -> (Tab, Place, Option<String>) {
            let Ok([Action::OpenElsewhere { request, draft }]) = <[Action; 1]>::try_from(actions)
            else {
                panic!("{NO_REQUEST}");
            };
            let place = Place::of(&request, true);
            let opened = self.ctx.opens(&from.end.queue, *request).await;
            let on_host = opened.map_err(|error| error.to_string()).expect(NOT_OPENED);
            (self.ctx.tab_on(on_host), place, draft)
        }

        async fn hear(&self, tab: &mut Tab) {
            if let Wake::Host(_, update) = session_wake(slice::from_mut(tab)).await {
                tab.follow(update);
            }
        }

        async fn hear_rules(&self, tab: &mut Tab) {
            while tab.app.told().permission_rules.is_none() {
                self.hear(tab).await;
            }
        }

        /// Until the run of what the tab sent is over.
        async fn settle(&self, tab: &mut Tab) {
            let is_done = |app: &App| app.has_content() && !app.is_working();
            while !is_done(&tab.app) {
                self.hear(tab).await;
            }
        }

        async fn prompt(&self, tab: &mut Tab, text: &str) {
            submit(tab, text, Vec::new());
            self.settle(tab).await;
        }

        /// All sessions end with their host, which has them stored. The next one is the same
        /// here, as it has none of them left.
        async fn end_host(&self) {
            let ended = self.host.shutdown(SessionEndReason::Shutdown, LOGIN_GUARD);
            assert!(ended.await.all_ended, "{NOT_ENDED}");
            let _ = self.writer.flush().await;
        }

        /// Until the tab knows that its host ended.
        async fn lose_host(&self, tab: &mut Tab) {
            let hears = async {
                while !tab.has_ended() {
                    while let Ok(update) = try_recv(&mut tab.end.host_rx) {
                        tab.follow(update);
                    }
                    tokio::task::yield_now().await;
                }
            };
            timeout(LOGIN_GUARD, hears).await.expect(NOT_ENDED);
            assert!(tab.end.starts_over());
            tab.reopen(Arc::clone(&self.ctx.api), Arc::clone(&self.ctx.way));
        }

        /// What the loop does as the next host answers.
        async fn come_back(&self, tab: &mut Tab) {
            self.lose_host(tab).await;
            let reopening = answered(&mut tab.reopening);
            let reopened = timeout(LOGIN_GUARD, reopening).await.expect(NOT_OPENED);
            self.ctx.finish_reopening(tab, reopened);
        }

        async fn live(&self) -> usize {
            let filter = ListFilter {
                live_only: true,
                ..ListFilter::default()
            };
            self.ctx.api.list(filter).await.unwrap().len()
        }
    }

    /// What the loop does about a prompt, which waits if one runs.
    fn submit(tab: &mut Tab, text: &str, images: Vec<ImageSource>) {
        let text = text.to_owned();
        for action in tab.app.handle_submit(Submission { text, images }) {
            let Action::SendMessage(message) = action else {
                panic!("{NO_REQUEST}");
            };
            tab.send(message);
        }
    }

    fn rows(tab: &mut Tab) -> Vec<String> {
        let chat = tab.app.main_chat();
        let rows = (0..chat.message_count()).filter_map(|at| chat.message_at(at));
        rows.map(|row| row.text.clone()).collect()
    }

    /// The host ends in a run with a prompt behind it, and the user sends one more before the
    /// tab knows. The file has the one that waited, or the host was killed before it got
    /// there. Either way it is in the box once, and the one that ran is not.
    #[test_case(true ; "that_the_file_has")]
    #[test_case(false ; "that_only_the_tab_has")]
    fn after_a_new_host_the_box_has_what_waited_and_nothing_runs(is_stored: bool) {
        runtime().block_on(async {
            let rig = Rig::with(vec![Turn::Text(REPLY), Turn::Stall(REPLY)]);
            let mut tab = rig.first().await;
            rig.prompt(&mut tab, USER_TEXT).await;
            submit(&mut tab, RUNNING, Vec::new());
            while tab.app.told().root.transcript.len() <= A_TURN {
                rig.hear(&mut tab).await;
            }
            submit(&mut tab, WAITING, Vec::new());
            while tab.app.told().queue.is_empty() {
                rig.hear(&mut tab).await;
            }
            rig.end_host().await;
            if !is_stored {
                let storage = &rig.ctx.client.storage;
                let (mut stored, claim) = AppSession::claim_and_load(tab.id(), storage).unwrap();
                assert_eq!(stored.meta.queued_messages, [WAITING]);
                stored.meta.queued_messages.clear();
                stored.save(&claim, storage).unwrap();
            }
            let asked = rig.provider.requests();
            submit(&mut tab, LATE, vec![picture()]);
            tab.app.input_box.set_input(TYPED);

            rig.come_back(&mut tab).await;

            assert!(rows(&mut tab).iter().any(|row| row == HOST_ENDED_MSG));
            assert!(!tab.app.is_working() && !tab.app.is_over());
            assert!(tab.app.told().queue.is_empty());
            assert_eq!(rig.provider.requests(), asked);
            let boxed = tab.app.input_box.swap_draft(input::Draft::default());
            assert_eq!(boxed.text, [WAITING, LATE, TYPED].join(TEXT_GAP));
            assert_eq!(boxed.images.len(), 1);
        });
    }

    /// The chat stays, and the box has what nobody ran.
    #[test_case(not_found(), NOT_REOPENED ; "one_that_is_deleted")]
    #[test_case(ApiError::AlreadyOpen { session: SessionId(PACK_ANSWER.into()) }, PACK_ANSWER ; "one_that_another_process_has")]
    fn a_session_the_next_host_does_not_give_back_ends_the_tab_with_words(
        refused: ApiError,
        why: &str,
    ) {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            rig.prompt(&mut tab, USER_TEXT).await;
            rig.end_host().await;
            submit(&mut tab, WAITING, Vec::new());
            tab.app.input_box.set_input(TYPED);
            rig.lose_host(&mut tab).await;

            rig.ctx.finish_reopening(&mut tab, Some(Err(refused)));

            let rows = rows(&mut tab);
            let last = rows.last().unwrap();
            assert!(last.contains(why) && last.contains(IS_OVER), "{last}");
            assert!(rows.iter().any(|row| row == REPLY), "{rows:?}");
            let boxed = tab.app.input_box.buffer.value();
            assert_eq!(boxed, [WAITING, TYPED].join(TEXT_GAP));
            assert!(tab.app.is_over() && !tab.app.is_working());
            assert_eq!(tab.app.queue.tab.panel_len(tab.app.told()), 0);
        });
    }

    /// Nobody opens the session again then, so the terminal has to say it.
    #[test]
    fn a_quit_ahead_of_the_next_host_says_what_waited() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            rig.prompt(&mut tab, USER_TEXT).await;
            rig.end_host().await;
            submit(&mut tab, WAITING, Vec::new());
            tab.app.input_box.set_input(TYPED);
            rig.lose_host(&mut tab).await;

            let (_, heard) = tab.leave(Behind::Nobody);

            let notes = heard.await;
            for text in [WAITING, TYPED] {
                let told = notes.iter().filter(|note| note.contains(text));
                assert_eq!(told.count(), 1, "{LOST} {text}: {notes:?}");
            }
        });
    }

    fn picture() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(LATE))
    }

    /// The file has the texts, and no file has the pictures. Each is in the box once.
    #[test]
    fn a_reload_keeps_the_pictures() {
        runtime().block_on(async {
            let rig = Rig::with(vec![Turn::Text(REPLY), Turn::Stall(REPLY)]);
            let mut tab = rig.first().await;
            rig.prompt(&mut tab, USER_TEXT).await;
            submit(&mut tab, RUNNING, Vec::new());
            while tab.app.told().root.transcript.len() <= A_TURN {
                rig.hear(&mut tab).await;
            }
            submit(&mut tab, WAITING, vec![picture()]);
            tab.app.input_box.set_input(TYPED);
            tab.app.input_box.attach_image(picture());

            let (left, heard) = tab.leave(Behind::NextHost);

            assert!(heard.await.is_empty());
            rig.end_host().await;
            let asked = rig.provider.requests();
            let (api, way) = (Arc::clone(&rig.ctx.api), Arc::new(SameProcess));
            let resumed = api.open(left.resume()).await;
            let (opened, _) = left.reopened(&*api, resumed).await.unwrap();
            let first = FirstTab::open(Arc::clone(&api), way, opened).await.unwrap();
            let mut next = rig.ctx.first_tab(first);
            let boxed = next.app.input_box.swap_draft(input::Draft::default());
            assert_eq!(boxed.text.trim_end(), [TYPED, WAITING].join(TEXT_GAP));
            assert_eq!(boxed.images.len(), 2);
            assert_eq!(rig.provider.requests(), asked);
        });
    }

    /// The host has one draft for all its clients, and a phone typed last.
    #[test_case(true ; "that_of_a_phone_took_its_place")]
    #[test_case(false ; "that_the_host_still_has")]
    fn a_tab_that_goes_says_a_draft_nobody_keeps(is_overwritten: bool) {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            tab.app.input_box.set_input(TYPED);
            tab.app.sync_host_now();
            let request = HostedSession::Resume {
                id: SessionId(tab.id().to_string()),
                cwd: None,
                policy: policy(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let mut phone = rig.ctx.tab_on(rig.ask(request).await);
            while phone.app.told().draft != TYPED {
                rig.hear(&mut phone).await;
            }
            if is_overwritten {
                phone.app.input_box.set_input(LATE);
                phone.app.sync_host_now();
                while tab.app.told().draft != LATE {
                    rig.hear(&mut tab).await;
                }
            }

            let (_, heard) = tab.leave(Behind::Nobody);

            let notes = heard.await;
            let told = notes.iter().filter(|note| note.contains(TYPED));
            assert_eq!(told.count(), usize::from(is_overwritten), "{notes:?}");
        });
    }

    /// Or its tab takes prompts that nobody runs.
    #[test]
    fn a_local_session_that_is_closed_says_so() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            rig.ctx.end_if_lost(&mut tab);
            assert!(!tab.app.is_over());
            let session = SessionId(tab.id().to_string());
            rig.ctx.api.close(session).await.unwrap();
            let ends = async {
                while !tab.has_ended() {
                    while let Ok(update) = try_recv(&mut tab.end.host_rx) {
                        tab.follow(update);
                    }
                    tokio::task::yield_now().await;
                }
            };
            timeout(LOGIN_GUARD, ends).await.expect(NOT_ENDED);

            rig.ctx.end_if_lost(&mut tab);

            assert!(tab.app.is_over());
            let rows = rows(&mut tab);
            assert!(rows.iter().any(|row| row.contains(IS_OVER)), "{rows:?}");
        });
    }

    /// Each one gives the session back, and is gone before the user can go on.
    #[test]
    fn a_host_that_dies_behind_each_open_is_given_up_too() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            rig.prompt(&mut tab, USER_TEXT).await;
            for _ in 0..SHORT_LIVES_MAX {
                rig.end_host().await;
                rig.come_back(&mut tab).await;
                assert!(!tab.app.is_over());
            }
            tab.app.input_box.set_input(TYPED);

            rig.end_host().await;
            rig.come_back(&mut tab).await;

            assert!(tab.app.is_over());
            assert_eq!(tab.app.input_box.buffer.value(), TYPED);
        });
    }

    /// A way to a host that a test cuts.
    struct Way(watch::Sender<LinkState>);

    impl HostLink for Way {
        fn state(&self) -> watch::Receiver<LinkState> {
            self.0.subscribe()
        }

        fn stream(&self, _: &SubscriptionId) -> Option<u64> {
            (*self.0.borrow() == LinkState::Up).then_some(0)
        }
    }

    /// Nobody can tell the host of it, and the next UI has the session with all of it in the
    /// box. It is not told as lost then, and runs once he presses Enter.
    #[test]
    fn what_never_got_to_a_host_goes_along_to_the_next_ui() {
        runtime().block_on(async {
            let mut rig = Rig::new();
            let way = Arc::new(Way(watch::channel(LinkState::Up).0));
            rig.ctx.way = Arc::clone(&way) as _;
            let mut tab = rig.first().await;
            rig.prompt(&mut tab, USER_TEXT).await;
            way.0.send_replace(LinkState::Down {
                since: tokio::time::Instant::now(),
                why: None,
            });
            submit(&mut tab, WAITING, Vec::new());
            tab.app.input_box.set_input(TYPED);
            let message = LOST.to_owned();
            let gone = LinkState::Gone(ApiError::Transport { message });
            way.0.send_replace(gone);
            let is_told = |row: &String| row.contains(WAITING) && row.contains(LOST);
            while !rows(&mut tab).iter().any(is_told) {
                rig.hear(&mut tab).await;
            }
            let asked = rig.provider.requests();

            let (left, heard) = tab.leave(Behind::NextUi);

            let notes = heard.await;
            assert!(
                !notes.iter().any(|note| note.contains(WAITING)),
                "{notes:?}"
            );
            let waits = [WAITING, TYPED].join(TEXT_GAP);
            let told = left.input.as_ref().and_then(InputLeft::note);
            assert!(told.is_some_and(|told| told.ends_with(&waits)));
            let (api, way) = (Arc::clone(&rig.ctx.api), Arc::new(SameProcess));
            let resumed = api.open(left.resume()).await;
            let (opened, _) = left.reopened(&*api, resumed).await.unwrap();
            let first = FirstTab::open(Arc::clone(&api), way, opened).await.unwrap();
            let next = rig.ctx.first_tab(first);
            assert_eq!(next.app.input_box.buffer.value(), waits);
            assert_eq!(rig.provider.requests(), asked);
        });
    }

    fn command(tab: &mut Tab, line: &str) -> Vec<Action> {
        tab.app.execute_command(ParsedCommand {
            name: line.to_owned(),
            args: String::new(),
            bang: false,
        })
    }

    /// The UI gets no session to hand over, only the word that the host opened one. What is to
    /// go out at once does, and the box has the rest.
    #[test]
    fn the_first_tab_is_opened_by_a_request() {
        runtime().block_on(async {
            let rig = Rig::new();
            let request = HostedSession::New {
                id: None,
                cwd: rig.dir.path().to_path_buf(),
                policy: policy(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = rig.ctx.api.open(request).await.unwrap();
            let id = session.id.clone();
            let opened = OpenedTab {
                draft: Some(Draft {
                    text: TYPED.to_owned(),
                    writers: None,
                }),
                waiting: vec![USER_TEXT.to_owned()],
                ..session.into()
            };

            let (api, way) = (Arc::clone(&rig.ctx.api), Arc::clone(&rig.ctx.way));
            let first = FirstTab::open(api, way, opened).await.unwrap();
            let mut tab = rig.ctx.first_tab(first);

            assert_eq!(tab.id().to_string(), id.0);
            assert_eq!(tab.app.input_box.buffer.value(), TYPED);
            rig.settle(&mut tab).await;
            assert_eq!(tab.app.told().root.transcript.len(), A_TURN);
            assert_eq!(rig.live().await, 1);
        });
    }

    /// Plugins read why it ended, which only the owner of the host knows. That has the box by
    /// then.
    #[test]
    fn a_quit_ends_no_session_from_the_ui() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            let id = tab.id();
            tab.app.input_box.set_input(TYPED);

            let (left, heard) = tab.leave(Behind::TheEnd);

            assert!(heard.await.is_empty());
            assert_eq!((left.id, &*left.draft.text), (id, TYPED));
            for _ in 0..ROUNDS {
                assert_eq!(rig.live().await, 1, "{ENDED_BY_THE_UI}");
            }
            let ended = rig.host.shutdown(SessionEndReason::Reload, LOGIN_GUARD);
            assert_eq!(ended.await.drafts[&id].text, TYPED);
        });
    }

    /// Nothing of it is made in the tab, and it takes the settings along. The next prompt runs.
    #[test]
    fn a_new_local_session_is_opened_by_the_host() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut first = rig.first().await;
            for change in [
                ConfigChange::Yolo { on: true },
                ConfigChange::Workflow { on: true },
                ConfigChange::ContextWindow { tokens: Some(CAP) },
            ] {
                first.app.change(change);
            }

            let actions = command(&mut first, "/new");
            let (mut next, place, draft) = rig.follow(&first, actions).await;

            assert_eq!((place, draft), (Place::New, None));
            assert_ne!(next.id(), first.id());
            assert_eq!(next.app.state.config, first.app.state.config);
            assert_eq!(next.app.state.config.context_window, Some(CAP));
            rig.prompt(&mut next, USER_TEXT).await;
            assert_eq!(next.app.told().root.transcript.len(), A_TURN);
        });
    }

    /// Typed in the same moment. The change goes by the task of the tab and the request on its
    /// own, so the host can open the next session before it heard of the change.
    #[test_case(ConfigChange::Model { model: OTHER_MODEL.into() } ; "a_model")]
    #[test_case(ConfigChange::Thinking { thinking: Some(LEVEL.into()) } ; "a_level")]
    #[test_case(ConfigChange::Yolo { on: true } ; "yolo")]
    #[test_case(ConfigChange::Workflow { on: true } ; "workflow")]
    #[test_case(ConfigChange::ContextWindow { tokens: Some(CAP) } ; "a_cap")]
    fn a_change_goes_along_to_a_session_opened_right_behind_it(change: ConfigChange) {
        runtime().block_on(async {
            for line in ["/new", "/fork"] {
                let rig = Rig::new();
                let mut first = rig.first().await;
                rig.prompt(&mut first, USER_TEXT).await;
                let before = first.app.state.config.clone();

                first.app.change(change.clone());
                let actions = command(&mut first, line);
                let (next, ..) = rig.follow(&first, actions).await;

                let told = next.app.told().config.as_ref().unwrap();
                assert_ne!(*told, before, "{line}");
                assert_eq!(*told, first.app.state.config, "{line}");
            }
        });
    }

    /// The request cannot say that there is none any more, so the host has to hear of it first.
    #[test]
    fn a_cap_lifted_right_ahead_of_a_fork_stays_away() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut first = rig.first().await;
            let tokens = Some(CAP);
            first.app.change(ConfigChange::ContextWindow { tokens });
            rig.prompt(&mut first, USER_TEXT).await;

            let tokens = None;
            first.app.change(ConfigChange::ContextWindow { tokens });
            let actions = command(&mut first, "/fork");
            let (next, ..) = rig.follow(&first, actions).await;

            let told = next.app.told().config.as_ref().unwrap();
            assert_eq!(told.context_window, None);
        });
    }

    /// The copy has the transcript, the cap and the yolo, and the one it came from goes on.
    #[test]
    fn a_fork_has_what_the_screen_shows_and_the_settings() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut from = rig.first().await;
            from.app.change(ConfigChange::Yolo { on: true });
            let tokens = Some(CAP);
            from.app.change(ConfigChange::ContextWindow { tokens });
            rig.prompt(&mut from, USER_TEXT).await;

            let actions = command(&mut from, "/fork");
            let (mut fork, place, _) = rig.follow(&from, actions).await;

            assert!(!place.takes(&from.app));
            assert_eq!(fork.app.told().root.transcript.len(), A_TURN);
            assert_eq!(fork.app.state.config, from.app.state.config);
            rig.prompt(&mut fork, USER_TEXT).await;
            assert_eq!(fork.app.told().root.transcript.len(), 2 * A_TURN);
            assert_eq!(from.app.told().root.transcript.len(), A_TURN);
        });
    }

    /// As it is with one that another maki has open.
    #[test]
    fn a_refused_session_leaves_the_tab_and_its_draft() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            let actions = command(&mut tab, "/new");
            let id = tab.id();
            tab.app.input_box.set_input(TYPED);
            tab.app.awaits_next();
            let Ok([Action::OpenElsewhere { mut request, .. }]) = <[Action; 1]>::try_from(actions)
            else {
                panic!("{NO_REQUEST}");
            };
            if let HostedSession::New { config, .. } = &mut *request {
                config.model = Some(EXCLUDED_MODEL.to_owned());
            }
            let (api, way) = (Arc::clone(&rig.ctx.api), Arc::clone(&rig.ctx.way));
            let refused = open_there(api, way, *request).await.map(drop).unwrap_err();

            tab.app.no_next(refused.to_string());

            assert_eq!(tab.id(), id);
            assert_eq!(tab.app.input_box.buffer.value(), TYPED);
            assert_eq!(tab.app.flash_text(), Some(&*refused.to_string()));
        });
    }

    /// The tab only lets go of it, and the host knows that nobody is left.
    #[test]
    fn a_session_left_idle_ends() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut first = rig.first().await;
            let actions = command(&mut first, "/new");
            let (next, ..) = rig.follow(&first, actions).await;
            let before = rig.live().await;

            let (_, heard) = next.leave(Behind::Nobody);
            assert!(heard.await.is_empty());

            let ends = async {
                while rig.live().await == before {
                    tokio::task::yield_now().await;
                }
            };
            timeout(LOGIN_GUARD, ends).await.expect(STILL_THERE);
        });
    }

    /// The next tab there has it by the Up arrow, whichever folder maki started in.
    #[test]
    fn a_tab_keeps_what_was_typed_under_the_folder_of_its_session() {
        runtime().block_on(async {
            let rig = Rig::new();
            let mut tab = rig.first().await;
            tab.app.input_box.set_input(TYPED);
            drop(tab.app.update(Msg::Key(KeyCode::Enter.into())));

            tab.app.save_input_history();

            let Client {
                storage,
                input_history_size,
                ..
            } = &rig.ctx.client;
            let project = project_root(&tab.app.state.cwd);
            assert!(!InputHistory::load(storage, project, *input_history_size).is_empty());
        });
    }

    /// The next `maki` here could not run a model of another host.
    #[test_case(true, KNOWN_MODEL, Ok(KNOWN_MODEL), true ; "of_this_process")]
    #[test_case(true, HOSTS_MODEL, Err(()), false ; "nobody_here_knows")]
    #[test_case(false, KNOWN_MODEL, Ok(KNOWN_MODEL), false ; "of_another_host")]
    #[test_case(false, HOSTS_MODEL, Ok(HOSTS_MODEL), false ; "only_another_host_knows")]
    fn a_picked_model_is_kept_only_for_an_own_host(
        is_own: bool,
        spec: &str,
        picked: Result<&str, ()>,
        is_kept: bool,
    ) {
        runtime().block_on(async {
            let mut rig = Rig::new();
            rig.ctx.client.own_host = rig.ctx.client.own_host.filter(|_| is_own);

            let model = rig.ctx.pick_model(spec.to_owned());

            assert_eq!(model.as_deref().map_err(|_| ()), picked);
            let Client {
                storage,
                state_writer,
                ..
            } = &rig.ctx.client;
            state_writer.flush().await;
            let kept = is_kept.then(|| spec.to_owned());
            assert_eq!(read_model(storage), kept);
            assert_eq!(read_recents(storage), Vec::from_iter(kept));
        });
    }

    /// Only the user of another machine has to know which one it is.
    #[test_case(Some(HOST), "The session is over on box: it failed. /new starts another" ; "on_another_host")]
    #[test_case(None, "The session is over: it failed. /new starts another" ; "in_this_process")]
    fn the_chat_says_why_a_session_is_over(host: Option<&str>, said: &str) {
        assert_eq!(why_over(host, &LinkState::Up, Some("it failed")), said);
    }

    fn with_draft(app: &mut App) {
        app.input_box.set_input(TYPED);
    }

    fn with_message(app: &mut App) {
        let committed = CommittedMessage {
            id: MessageId(MESSAGE.into()),
            message: Message::user(USER_TEXT.into()).into(),
        };
        let event = Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event: SessionEvent::MessageCommitted(committed),
        };
        app.follow(event, |_| {});
    }

    #[test_case(|_| {}, [true, true] ; "a_blank_one_makes_way")]
    #[test_case(with_draft, [true, false] ; "a_draft_stays_ahead_of_a_pick")]
    #[test_case(with_message, [true, false] ; "one_with_a_message_stays_ahead_of_a_pick")]
    #[test_case(|app| app.status = Status::Streaming, [false, false] ; "one_that_works_always_stays")]
    #[test_case(|app| ask_tool_permission(app, ASKED_TOOL), [false, false] ; "one_that_asks_stays_too")]
    fn a_tab_makes_way(make: fn(&mut App), takes: [bool; 2]) {
        let mut app = test_app();
        make(&mut app);
        assert_eq!([Place::New, Place::Picked].map(|it| it.takes(&app)), takes);
        assert!(!Place::Fork.takes(&app) && !Place::Behind.takes(&app));
    }

    /// A plugin that wants no focus has its session in a tab behind, whatever is on screen.
    #[test_case(true, Place::Picked ; "on_screen")]
    #[test_case(false, Place::Behind ; "behind_it")]
    fn a_plugin_session_stays_behind(focus: bool, place: Place) {
        let request = HostedSession::Resume {
            id: SessionId(PACK_ANSWER.into()),
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        assert_eq!(Place::of(&request, focus), place);
    }
}
