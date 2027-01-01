//! Multi-session supervisor: every session owns an `App` + `RemoteTab` and
//! keeps draining agent events while backgrounded; only the focused session
//! renders and receives input. `SpawnCtx` carries the shared resources needed
//! to put a tab on a session at any point.
//!
//! The loop is async and selects over every event source at once (terminal
//! input through [`InputReader`], plugin actions, agent events, timers), so
//! it wakes the moment any of them has something and never blocks a worker:
//! it runs under `block_on` on the main thread.

mod input;
mod lend;
mod models;
mod notify;
mod open;
mod tab;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::future::{Future, pending, ready};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, mem};

use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};
use crossterm::event::Event;
use futures::future::{LocalBoxFuture, join, join_all, select_all};
use maki_agent::{CancelToken, UiWaker};
use maki_config::UiConfig;
use maki_lua::{InputMode, InputRequest, PackCommand, PackPreparation, UiAction, UiReply};
use maki_protocol::{ApiError, HostLink, LinkState, SessionApi, SubscriptionId, TerminalProgram};
use maki_providers::{ModelError, model_registry};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::model::{read_expanded_providers, read_recents};
use maki_storage::state_writer::StateWriter;
use ratatui::layout::Rect;
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::coop::unconstrained;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use self::notify::Focus;
pub(crate) use self::open::FirstTab;
#[cfg(test)]
pub(crate) use self::open::open_again;
use self::open::{OpenedThere, Opening, Place, Renewal, Reopened, SpawnCtx, opened_there};
use self::tab::{Behind, Tab};
use crate::agent::HostUpdate;
use crate::app::{App, ByUser, Client, OwnHost, SessionStatus};
use crate::appearance::Background;
use crate::backend::Tui;
use crate::components::command::ParsedCommand;
use crate::components::input::Submission;
use crate::components::model_picker::PickerMemory;
use crate::components::{Action, ExitRequest, Reply};
use crate::input::InputReader;
use crate::present::{Caret, present};
use crate::repaint::{Dirty, FRAME_BUDGET, IDLE_POLL};
use crate::terminal::{ProgramResumeReporter, ProgramStatusReporter, cursor_style};
use crate::{Exit, LeftUi, OpenedTab, appearance, color_compat, decor_worker, terminal};

/// Max events handled per frame so a flood cannot starve rendering.
const DRAIN_BUDGET: usize = 256;
const AGENT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const SESSIONS_COMMAND: &str = "/sessions";
/// Read by `plugins/sessions`.
const SESSIONS_ON_LATEST: &str = "latest";
const PACK_PREPARING: &str = "Checking packages...";
const PACK_BUSY_ERR: &str = "a package command is already running";
const PACK_PANIC_ERR: &str = "the package command stopped unexpectedly";
const LEAVING_OFFLINE: &str = "Leaving, waiting up to 3s for";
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

/// Resolves as the way to the host changes, which that to one of this process never does.
async fn link_changed(link: &mut watch::Receiver<LinkState>) {
    if link.changed().await.is_err() {
        pending().await
    }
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
                    && !rt.app.notifications.waiting_for_drain()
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
                self.focused_app().quit_with(ExitRequest::Success);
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
            let actions = self.sessions[i].app.take_actions();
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
        // An `exit_on_done` exit waits for the queue to drain, or for the run of a result. A dead
        // host task can never send either, so fail instead of hanging forever.
        let now = Instant::now();
        if let Some(runtime) = self.sessions.iter().find(|rt| {
            rt.app.exit_request != ExitRequest::None
                && (rt.app.notifications.waiting_for_drain() || rt.app.awaits_background(now))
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

    /// One the user deletes in `/sessions` while a tab in the background has it. The one in
    /// front stays, as something has to.
    fn close_deleted_sessions(&mut self) {
        for idx in (0..self.sessions.len()).rev() {
            if idx != self.focused && self.sessions[idx].app.is_deleted() {
                drop(self.remove_runtime(idx));
            }
        }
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

    fn handle_action(&mut self, idx: usize, action: Action) {
        if !self.sessions[idx].app.meets(action.needs()) {
            return;
        }
        match action {
            Action::Flash(text) => self.focused_app().flash(text),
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
                let is_stopped = || stop.is_cancelled();
                match self.lend_terminal(|tui| {
                    terminal::edit_temp_content(&current_text, tui, is_stopped)
                }) {
                    Ok(edited) if edited == current_text => {}
                    Ok(edited) => self.sessions[idx].app.input_box.rewrite_input(&edited),
                    Err(e) => self.sessions[idx].app.flash(e),
                }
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
        self.focused_app().handle_pack_preparation(preparation);
    }
}

/// On the sessions that a request opens.
impl EventLoop<'_> {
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
}

fn size_of(terminal: &Tui) -> Rect {
    terminal.size().map(Rect::from).unwrap_or_default()
}
