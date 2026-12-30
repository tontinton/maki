//! Random orders of what a tab, another client, the model and the link do to one session
//! of another host. The app, the tab's end of the session, the wire and the host are the
//! real ones.
//!
//! The files and the agents are the host's, so nothing here looks at either.
//!
//! What must hold after each step, whatever the order:
//! - The tab is on its session, however long the host was away.
//! - The tab reads as streaming in an open run and as working while something it sent is
//!   not over, unless the user let go of that.
//! - No prompt, word of a reply or call shows twice.
//! - A run the user cut shows nothing more, unless the chat is drawn anew.
//! - The tab never reads as idle between the end of a task and the run of its result, unless
//!   the user is at a form. A task that goes with its host has no such run.
//!
//! What must hold once the link is back and all is settled:
//! - The host has nothing queued or open, and the tab folded what a client that just came
//!   is told.
//! - The tab is idle and lists nothing. It shows what the transcript has, in its order, but
//!   for what the user cut.
//! - Each prompt is in the transcript once at most and in the order typed. It ran, waits
//!   in the input again or was dropped by who sent it or by a plugin, or the user was
//!   told. That is only for one another client dropped, as a link that is gone and a host
//!   that restarts are waited for.
//! - What the tab sent and nobody stopped or dropped is in the transcript, however often the host
//!   restarted, also before it stored anything.
//! - No host runs a prompt that a model answered on one before, also if a summary took it.
//! - A cancel cut only what somebody meant to stop.
//! - What the user stopped is over, before the model or the work of a call ends it.
//! - The host has the settings of the tab, among them what the user picked, and its draft
//!   unless the phone set one. Behind that can be what waited as a host went and nobody
//!   sent again.
//! - No prompt that ran stands in the draft too.
//! - The session the app reads is the one the host has, and the tab left nothing on its own
//!   machine.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::KeyCode;
use maki_acp::testing::{NO_LATENCY, Pipes, REMOTE_LATENCY};
use maki_acp::{Dialer, RemoteHost};
use maki_agent::channel::try_recv;
use maki_agent::tools::{ToolRegistry, ToolSource};
use maki_agent::{CompactTrigger, SessionMailbox};
use maki_config::UiConfig;
use maki_protocol::{
    CancelTarget, Command, ConfigChange, Cursor, CursorSide, DoneReason, ListFilter, Mode,
    OpenSession, Policy, PromptInput, QuestionMode, QueueItemId, RunCause, RunId, RunOutcome,
    RunRecord, SessionApi, SessionEvent, SessionId, SessionView, StartConfig,
};
use maki_providers::{AgentError, Role, TaskEnd};
use maki_server::testing::sessions::Kind::{Batch, Held, Moved, MovedTask, Quick};
use maki_server::testing::sessions::{
    Censor, Checked, Hunt, Kind, WORK, Work, end_work, ensure, pick, queue_fault, restart,
    state_dir, stop_work, trace, traced, work_as_plugins_do, work_ignores_stops,
};
use maki_server::testing::{ScriptedStack, Watch};
use maki_server::{HostParams, LocalHost};
use maki_storage::StateDir;
use proptest::collection::vec;
use proptest::prelude::{Just, Strategy, any, prop_oneof};
use tempfile::TempDir;
use test_case::test_case;
use tokio::runtime::Builder;
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::yield_now;
use tokio::time::{Instant, sleep, sleep_until};

use self::Step::{
    Away, Call, Cancel, Censors, Cut, Draft, EndWork, Fail, Finish, Form, Hear, HearAll, Overload,
    Pass, PhoneCancelAll, PhoneCancelRun, PhoneDraft, PhonePlan, PhonePrompt, PhoneRemove,
    PhoneReopens, PhoneRewind, PhoneSteer, PhoneThinking, PickThinking, PlugIn, Remove, Rest,
    Restart, Rewind, Run, RunAll, Say, Tick, TogglePlan, Type, TypeCompact, Unplug, Wait,
};
use super::script::Script;
use super::world::{
    A_TICK, A_WHILE, DRAFT_KEY, Fate, IDLE_AHEAD_OF_A_WAKE, MAX_ROUNDS, NEVER_WOKEN, Phone, Prompt,
    WOKEN_UNDER_A_HOLD, Words, chat_words, is_prompt, message_words, open_run, rewind_entry,
    transcript_words, words_of,
};
use super::{
    CASES_VAR, Feed, MAX_SHRINKS, MAX_STEPS, PICKS, SEED_VAR, TRACE_VAR, TURNS, any_feed, outline,
};
use crate::AppSession;
use crate::agent::host::{DROPPED, DROPPED_ON};
use crate::agent::remote::{Left, REOPEN_PAUSE, REOPENS_MAX, RemoteTab};
use crate::agent::shared_queue::{QueueItem, QueuedInput};
use crate::agent::{HostUpdate, tui_subscriber};
use crate::app::tests::{enter_runtime, open_pack_review};
use crate::app::{App, Client, Msg, QueuedMessage, SubmitOutcome, elsewhere};
use crate::components::{Action, Status, key};
use crate::event_loop::{RunNotificationState, SessionStatus, follow_host};
use crate::storage_writer::StorageWriter;

const CASES: u32 = 100;
const SEED: u64 = 17;
const COMPACT_COMMAND: &str = "/compact";
const SHELL_LINE: &str = "! true";
const LEVELS: [&str; 2] = ["off", "high"];
const PHONE_DRAFT: &str = "typed on the phone";
const REFUSED: &str = "the model refused";
const OVERLOADED: u16 = 529;
/// A part of a round trip.
const A_MOMENT: Duration = Duration::from_millis(70);
/// Longer than a round trip and any wait before a redial or another subscribe.
const A_REST: Duration = Duration::from_secs(6);
/// Past the grace, so the host lets the subscription go.
const LONG: Duration = Duration::from_secs(6 * 60);

/// How the client says that it refused a command itself.
const OFFLINE: &str = "offline";
/// And that the host may have acted on one all the same.
const MAY_HAVE_RUN: &str = "may have run";
const COMMAND_FILE: &str = ".maki/commands/greet.md";
const GREET_COMMAND: &str = "/project:greet";
const GREETING: &str = "say hello to";
const GREETED: &str = "world";

const HOST: &str = "box";
/// A host opens a session only on one it can look up.
pub(super) const KNOWN_MODEL: &str = "anthropic/claude-sonnet-4-20250514";
const NO_COMMAND: &str = "the test writes a custom command";
const NOT_CONNECTED: &str = "the tab reaches its host";
const NOT_OPENED: &str = "the host opens a session";
const NEVER_REOPENED: &str = "the tab left a session closed that its host has stored";
const HOST_TASK_ENDED: &str = "the tab let go of its session";
const IDLE_IN_A_RUN: &str = "the user knows of an open run, and the tab reads";
const NEVER_RESTS: &str = "it never comes to rest";
const HOST_STILL_QUEUES: &str = "the host still has prompts queued";
const HOST_STILL_RUNS: &str = "the host still has a run open";
const OTHER_FOLD: &str = "the tab folded another session than a client that just came";
const NEVER_IDLE: &str = "the tab works for good";
const PANEL_NOT_EMPTY: &str = "the panel still lists prompts";
const NEVER_NOTIFIED: &str = "the end of a turn is never notified";
const STILL_TRACKED: &str = "the tab still tracks";
const OUT_OF_ORDER: &str = "the rows are out of order";
const OUT_OF_TURN: &str = "the prompts ran in another order than they were typed";
const OTHER_CONFIG: &str = "the host has other settings than the tab";
const OTHER_DRAFT: &str = "the host has another draft than the tab";
const LEFT_IN_THE_DRAFT: &str = "it ran, and the draft still has";
const REFUSED_FOR_THE_LINK: &str = "a prompt that could wait for the link was refused";
const OTHER_DOCUMENT: &str = "the app reads another session than the host has";
const LEFT_BEHIND: &str = "a session of another host left files here";
const DRAINED_IN_A_RUN: &str = "the tab heard the queue drained in a run";
const WOKEN_BY_A_LOST_RESULT: &str = "a result that went with its host started a run";
const HOST_OUTLIVED: &str = "the work of a host that is gone goes on";
/// More turns than a call takes from its receipt to the end of its run.
const RACES: u8 = 40;

/// What the user, another client, the model, the link or the clock does next. A number
/// picks from what is there.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Type,
    TypeCompact,
    Remove(u8),
    /// Esc twice.
    Cancel,
    Rewind(u8),
    Draft,
    PickThinking(u8),
    TogglePlan,
    /// Opens a form only the tab knows of, or closes it.
    Form,
    PhonePrompt,
    PhoneSteer,
    PhoneDraft,
    PhoneCancelRun,
    PhoneCancelAll,
    PhoneRemove(u8),
    PhoneRewind(u8),
    PhoneThinking(u8),
    PhonePlan,
    Say,
    Finish,
    Call(Kind),
    Fail,
    Overload,
    EndWork(u8),
    /// A plugin of the host drops the next prompt a run takes.
    Censors,
    /// The link breaks with all that is on its way, and the next dial gets through.
    Cut,
    /// The same, and no dial does until [`PlugIn`].
    Unplug,
    PlugIn,
    /// The host is out of reach until it let go of the subscription.
    Away,
    /// The host dies with its queue, its acks and the run in flight, and before the first
    /// answer with the session. The tab has the next one open it again.
    Restart,
    /// The same, and another client has the session open before the tab is back.
    PhoneReopens,
    /// Shorter than the way to a far host.
    Tick,
    Wait,
    /// So many tasks behind the tab get a turn.
    Run(u8),
    RunAll,
    /// The tab hears one update.
    Hear,
    HearAll,
    /// What the event loop does between events.
    Pass,
    /// All of it until nothing moves.
    Rest,
}

fn any_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        10 => Just(Type),
        1 => Just(TypeCompact),
        2 => PICKS.prop_map(Remove),
        5 => Just(Cancel),
        2 => PICKS.prop_map(Rewind),
        2 => Just(Draft),
        1 => PICKS.prop_map(PickThinking),
        2 => Just(TogglePlan),
        2 => Just(Form),
        3 => Just(PhonePrompt),
        1 => Just(PhoneSteer),
        1 => Just(PhoneDraft),
        1 => Just(PhoneCancelRun),
        1 => Just(PhoneCancelAll),
        1 => PICKS.prop_map(PhoneRemove),
        1 => PICKS.prop_map(PhoneRewind),
        1 => PICKS.prop_map(PhoneThinking),
        1 => Just(PhonePlan),
        5 => Just(Say),
        8 => Just(Finish),
        4 => Kind::any().prop_map(Call),
        1 => Just(Fail),
        1 => Just(Overload),
        3 => PICKS.prop_map(EndWork),
        1 => Just(Censors),
        6 => Just(Cut),
        3 => Just(Unplug),
        4 => Just(PlugIn),
        1 => Just(Away),
        3 => Just(Restart),
        1 => Just(PhoneReopens),
        8 => Just(Tick),
        2 => Just(Wait),
        6 => TURNS.prop_map(Run),
        4 => Just(RunAll),
        6 => Just(Hear),
        8 => Just(HearAll),
        3 => Just(Pass),
        5 => Just(Rest),
    ]
}

struct Wire {
    pipes: Arc<Pipes>,
    host: Arc<LocalHost>,
    session: SessionId,
    script: Script,
    censor: Censor,
    phone: Phone<LocalHost>,
    app: App,
    tab: RemoteTab,
    notifications: RunNotificationState,
    prompts: Vec<Prompt>,
    typed: usize,
    /// What the tab sent whose end it has not heard.
    waiting: HashSet<QueueItemId>,
    /// Every item the tab sent.
    known: HashSet<QueueItemId>,
    /// Items and runs some client meant to stop, and those of them the user let go of.
    stopped_items: HashSet<QueueItemId>,
    stopped_runs: HashSet<RunId>,
    left_items: HashSet<QueueItemId>,
    left_runs: HashSet<RunId>,
    /// The run that said each word, as the tab heard it.
    said_in: HashMap<String, RunId>,
    /// The tab read as idle since it last knew of a run or a task.
    has_rested: bool,
    /// The user stopped the run a result was about to start, and no other result waits
    /// since. The host may have started it by then, or never hear of that.
    left_wake: bool,
    /// The tab took a fold, which tells no single end.
    resynced: bool,
    compacted: bool,
    rewound: bool,
    /// The thinking level the user picked last, unless the phone set one since.
    picked: Option<&'static str>,
    phone_drafts: bool,
    /// The host lost all but the transcript of what had run.
    restarted: bool,
    /// The host that has the session now found a file of it.
    was_stored: bool,
    /// Another client opened the session after that, which knows no settings of the tab.
    forgot_settings: bool,
    /// When the tab had the host open the session again, which it does only so often.
    reopened_at: Vec<Instant>,
    ran_before: HashSet<QueueItemId>,
    /// Those of them whose run ended, and those a model answered.
    ended_before: HashSet<QueueItemId>,
    answered_before: HashSet<QueueItemId>,
    failed: Option<String>,
    dir: TempDir,
    laptop: Laptop,
}

impl Wire {
    async fn new(feed: Feed, latency: Duration) -> Self {
        restart(TRACE_VAR);
        work_as_plugins_do();
        let dir = state_dir();
        let command = dir.path().join(COMMAND_FILE);
        let written = fs::create_dir_all(command.parent().expect(NO_COMMAND));
        let written = written.and_then(|()| fs::write(command, format!("{GREETING} $ARGUMENTS")));
        written.expect(NO_COMMAND);
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let script = Script::default();
        let censor = Censor::default();
        let host = Arc::new(host_on(feed, &script, &censor, storage));
        let open = new_session(None, dir.path());
        let session = host.open(open).await.expect(NOT_OPENED).id;
        let phone = Phone::attach(&host, session.clone()).await;
        let pipes = Pipes::new(host.clone(), latency);
        let laptop = Laptop::new();
        let (app, tab, _) = open_tab(pipes.clone(), &session, dir.path(), &laptop).await;
        Self {
            pipes,
            host,
            session,
            script,
            censor,
            phone,
            app,
            tab,
            notifications: RunNotificationState::default(),
            prompts: Vec::new(),
            typed: 0,
            waiting: HashSet::new(),
            known: HashSet::new(),
            stopped_items: HashSet::new(),
            stopped_runs: HashSet::new(),
            left_items: HashSet::new(),
            left_runs: HashSet::new(),
            said_in: HashMap::new(),
            has_rested: false,
            left_wake: false,
            resynced: false,
            compacted: false,
            rewound: false,
            picked: None,
            phone_drafts: false,
            restarted: false,
            was_stored: false,
            forgot_settings: false,
            reopened_at: Vec::new(),
            ran_before: HashSet::new(),
            ended_before: HashSet::new(),
            answered_before: HashSet::new(),
            failed: None,
            dir,
            laptop,
        }
    }

    fn unplug(&self) {
        self.pipes.unplug(io::ErrorKind::ConnectionRefused);
    }

    fn next_prompt(&mut self, by_tab: bool) -> String {
        self.typed += 1;
        let who = if by_tab { 'p' } else { 'q' };
        let text = format!("{who}{}", self.typed);
        self.prompts.push(Prompt::sent(text.clone(), by_tab));
        text
    }

    fn type_prompt(&mut self) {
        let text = self.next_prompt(true);
        self.submit(text);
    }

    fn submit(&mut self, text: String) {
        let images = Vec::new();
        let typed = QueuedMessage { text, images };
        if let SubmitOutcome::Started(actions) = self.app.submit_prompt(typed) {
            self.dispatch(actions);
        }
    }

    fn press(&mut self, code: KeyCode) {
        let actions = self.app.update(Msg::Key(key(code)));
        self.dispatch(actions);
    }

    fn type_command(&mut self, command: &str) {
        self.app.input_box.set_input("");
        for typed in command.chars() {
            self.press(KeyCode::Char(typed));
        }
        self.press(KeyCode::Enter);
    }

    /// What the event loop does about them.
    fn dispatch(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::SendMessage(input) => {
                    self.notifications = RunNotificationState::default();
                    self.app.send_prompt(QueuedInput {
                        text: input.message.clone(),
                        input: *input,
                        run_id: self.app.run_id,
                        displayed: true,
                    });
                }
                Action::CancelAgent { run_id } => {
                    self.note_cancel();
                    self.notifications = RunNotificationState::default();
                    self.tab.queue.cancel_through(run_id);
                }
                Action::CancelSubagent { tool_use_id } => {
                    self.tab.queue.cancel_subagent(tool_use_id);
                }
                Action::StopTask(call) => self.tab.queue.stop_task(call),
                Action::ShellCommand {
                    id,
                    line,
                    command,
                    visible,
                } => self.tab.queue.run_shell(id, line, command, visible),
                Action::Rewind(cursor) => self.app.send_rewind(cursor),
                Action::Compact(extra) => {
                    self.notifications = RunNotificationState::default();
                    self.app.queue_compact(CompactTrigger::Manual(extra));
                }
                _ => {}
            }
        }
    }

    /// Esc lets go of the run on screen and of all the user sent.
    fn note_cancel(&mut self) {
        let view = self.app.told();
        let ended = view.root.runs.iter().filter(|it| it.ended.is_some());
        let ended: HashSet<&QueueItemId> = ended.flat_map(|it| it.cause.items()).collect();
        let sent = self.known.iter();
        self.left_items
            .extend(sent.filter(|item| !ended.contains(item)).cloned());
        if let Some(open) = open_run(view) {
            self.left_runs.insert(open.run.clone());
            self.left_items.extend(open.cause.items().iter().cloned());
        }
        self.waiting.clear();
        self.stopped_runs.extend(self.left_runs.iter().cloned());
        self.stopped_items.extend(self.left_items.iter().cloned());
        for prompt in &mut self.prompts {
            let is_left = prompt.items.iter().any(|it| self.left_items.contains(it));
            if prompt.awaits_cut || is_left {
                prompt.doom(Fate::Cut);
            }
        }
    }

    /// All that is there as a client cancels all or cuts the session.
    fn note_stop(&mut self) {
        self.stopped_items.extend(self.known.iter().cloned());
        let items = self.prompts.iter().flat_map(|prompt| &prompt.items);
        self.stopped_items.extend(items.cloned());
        let open = open_run(self.app.told()).map(|open| open.run.clone());
        self.stopped_runs.extend(open);
    }

    fn doom(&mut self, item: &QueueItemId, fate: Fate) {
        let mut prompts = self.prompts.iter_mut();
        if let Some(prompt) = prompts.find(|prompt| prompt.items.contains(item)) {
            prompt.doom(fate);
        }
    }

    async fn take(&mut self, step: Step) -> Checked {
        match step {
            Type => self.type_prompt(),
            // A form has the keys, and takes the Enter for a yes.
            TypeCompact if self.app.any_overlay_open() => {}
            TypeCompact => self.type_command(COMPACT_COMMAND),
            Remove(nth) => {
                let own = self.tab.queue.own_panel();
                if let Some(at) = pick(nth, own.len()) {
                    let item = &own[at];
                    self.app.queue.remove(item);
                    self.waiting.remove(item);
                    self.doom(item, Fate::Removed);
                }
            }
            Cancel => {
                let was_due = self.app.told().wakes;
                self.press(KeyCode::Esc);
                self.press(KeyCode::Esc);
                if was_due && !self.app.told().wakes {
                    // Nobody can name that run, so all goes that the host has by then.
                    self.left_wake = true;
                    self.note_stop();
                    for prompt in &mut self.prompts {
                        prompt.doom(Fate::Dropped);
                    }
                }
                if self.app.any_overlay_open() {
                    self.press(KeyCode::Esc);
                }
            }
            Rewind(nth) => self.rewind(nth),
            Draft => self.press(KeyCode::Char(DRAFT_KEY)),
            PickThinking(nth) => {
                let level = LEVELS[usize::from(nth) % LEVELS.len()];
                self.app.set_thinking(level)?;
                self.picked = Some(level);
            }
            TogglePlan => self.press(KeyCode::Tab),
            Form if self.app.any_overlay_open() => self.app.close_all_overlays(),
            Form => open_pack_review(&mut self.app),
            PhoneThinking(nth) => {
                // `None` takes the choice back, and no app shows a level like that.
                let thinking = pick(nth, LEVELS.len()).filter(|_| nth % 2 == 0);
                let thinking = thinking.map(|at| LEVELS[at].to_owned());
                let change = ConfigChange::Thinking { thinking };
                self.phone.send(Command::Config { change });
                self.picked = None;
            }
            PhonePlan => {
                let mode = Mode::Plan { path: None };
                let change = ConfigChange::Mode { mode };
                self.phone.send(Command::Config { change });
            }
            PhonePrompt | PhoneSteer => {
                let text = self.next_prompt(false);
                let images = Vec::new();
                let input = PromptInput { text, images };
                let item = self.phone.send(match step {
                    PhoneSteer => Command::Steer { input },
                    _ => Command::Prompt { input },
                });
                if let Some(sent) = self.prompts.last_mut() {
                    sent.items.push(item);
                }
            }
            PhoneDraft => {
                self.phone_drafts = true;
                self.phone.send(Command::SetDraft {
                    text: PHONE_DRAFT.into(),
                    writers: None,
                });
            }
            PhoneCancelRun => {
                let open = open_run(self.phone.look().await).map(|open| open.run.clone());
                if let Some(run) = open {
                    self.stopped_runs.insert(run.clone());
                    self.phone.cancel(CancelTarget::Run { run });
                }
            }
            PhoneCancelAll => {
                let open = open_run(self.phone.look().await).map(|open| open.run.clone());
                self.stopped_runs.extend(open);
                let target = CancelTarget::All;
                self.phone.stop(Command::Cancel { target }, Fate::Dropped);
            }
            PhoneRemove(nth) => {
                let queue = &self.phone.look().await.queue;
                let item = pick(nth, queue.len()).map(|at| queue[at].id.clone());
                if let Some(item) = item {
                    self.doom(&item, Fate::Dropped);
                    self.phone.send(Command::QueueRemove { item });
                }
            }
            PhoneRewind(nth) => {
                let transcript = &self.phone.look().await.root.transcript;
                let prompts = transcript.iter().filter(|told| is_prompt(&told.message));
                let prompts: Vec<_> = prompts.map(|told| told.id.clone()).collect();
                if let Some(at) = pick(nth, prompts.len()) {
                    self.rewound = true;
                    let to = Cursor {
                        message: prompts[at].clone(),
                        side: CursorSide::Before,
                    };
                    self.phone.stop(Command::Rewind { to }, Fate::Rewound);
                }
            }
            Say => {
                self.script.say();
            }
            Finish => {
                self.script.end(None);
            }
            Call(kind) => {
                self.script.end(Some(kind));
            }
            Fail => {
                self.script.fail(AgentError::Tool {
                    tool: WORK.into(),
                    message: REFUSED.into(),
                });
            }
            Overload => {
                self.script.fail(AgentError::Api {
                    status: OVERLOADED,
                    message: REFUSED.into(),
                    retry_after: None,
                    retry_refused: false,
                    uncapped: false,
                });
            }
            EndWork(nth) => {
                end_work(nth);
            }
            Censors => self.censor.arm(),
            Cut => self.pipes.cut(),
            Unplug => self.unplug(),
            PlugIn => self.pipes.plug_in(),
            Away => {
                self.unplug();
                sleep(LONG).await;
                self.pipes.plug_in();
            }
            Restart => {
                let mut newest_first = self.reopened_at.iter().rev();
                if let Some(at) = newest_first.nth(REOPENS_MAX - 1) {
                    // The tab counts from the answer, which was still on its way then.
                    sleep_until(*at + REOPEN_PAUSE + A_REST).await;
                }
                self.unplug();
                self.end_host().await?;
                self.lose_unanswered().await?;
                if self.is_stored() || !self.rewound {
                    self.was_stored = self.is_stored();
                    self.pipes.plug_in();
                    self.reopens().await?;
                    self.reopened_at.push(Instant::now());
                } else {
                    // A rewind took the file, and a tab that did not hear of it takes the
                    // session for deleted.
                    self.phone_reopens().await?;
                    self.pipes.plug_in();
                }
                self.follow_reopened().await;
            }
            PhoneReopens => {
                self.unplug();
                self.end_host().await?;
                self.phone_reopens().await?;
                self.follow_reopened().await;
                self.pipes.plug_in();
            }
            Tick => sleep(A_MOMENT).await,
            Wait => sleep(A_WHILE).await,
            Run(turns) => {
                for _ in 0..turns {
                    yield_now().await;
                }
            }
            RunAll => sleep(A_TICK).await,
            Hear => {
                self.hear();
            }
            HearAll => {
                while self.hear() {}
                self.pass();
            }
            Pass => self.pass(),
            Rest => while self.catch_up(A_REST).await? {},
        }
        // A client binds its dropped stream again within the grace.
        self.phone.look().await;
        Ok(())
    }

    /// While the link is cut, so the tab hears of no end. A host that dies tells none.
    async fn end_host(&mut self) -> Checked {
        let runs = self.phone.look().await.root.runs.iter();
        let runs = runs.cloned().collect::<Vec<_>>();
        self.check_rerun(&runs)?;
        let mut transcript = self.phone.view.root.transcript.iter();
        self.compacted |= transcript.any(|told| told.message.compaction.is_some());
        for record in &runs {
            let items = record.cause.items();
            self.ran_before.extend(items.iter().cloned());
            if let Some(end) = &record.ended {
                self.ended_before.extend(items.iter().cloned());
                let is_answer = matches!(&end.outcome, RunOutcome::Done { reason, .. } if *reason == DoneReason::EndTurn);
                if is_answer {
                    self.answered_before.extend(items.iter().cloned());
                }
            }
        }
        let closed = self.host.close(self.session.clone()).await;
        closed.map(drop).map_err(|error| error.to_string())?;
        self.end_process().await
    }

    /// The work in the background goes with its process, and so does the mailbox it reports
    /// to. The next host is in the same one here, and would take that over.
    async fn end_process(&self) -> Checked {
        stop_work();
        let id = self.session.0.parse().expect(NOT_OPENED);
        for _ in 0..MAX_ROUNDS {
            if SessionMailbox::open(id).is_err() {
                return Ok(());
            }
            sleep(A_TICK).await;
        }
        Err(HOST_OUTLIVED.into())
    }

    /// A cut takes a prompt whose message then says no more that it ran, and one that a plugin
    /// dropped has none.
    fn check_rerun(&self, runs: &[RunRecord]) -> Checked {
        let denied = self.censor.denied();
        let is_denied = |item: &QueueItemId| {
            let mut prompts = self.prompts.iter();
            prompts.any(|prompt| prompt.items.contains(item) && denied.contains(&prompt.text))
        };
        let mut items = runs.iter().flat_map(|record| record.cause.items());
        let again = items.find(|item| self.answered_before.contains(item) && !is_denied(item));
        ensure(self.rewound || again.is_none(), || {
            format!("{again:?} ran again, though it was answered")
        })
    }

    /// This host has no folder, so it stores no session before a model answered. One that is
    /// killed stores nothing as it goes.
    async fn lose_unanswered(&mut self) -> Checked {
        let transcript = &self.phone.view.root.transcript;
        let mut roles = transcript.iter().map(|told| &told.message.role);
        let is_answered = roles.any(|role| *role == Role::Assistant);
        // Each of these can leave a file without an answer.
        let has_file = self.was_stored || self.rewound || self.compacted;
        if is_answered || has_file || !self.is_stored() {
            return Ok(());
        }
        let deleted = self.host.delete(self.session.clone()).await;
        deleted.map_err(|error| error.to_string())
    }

    fn is_stored(&self) -> bool {
        let id = self.session.0.parse().expect(NOT_OPENED);
        AppSession::exists(id, &StateDir::from_path(self.dir.path().to_path_buf()))
    }

    /// Resolves once the tab had the host open the session.
    async fn reopens(&self) -> Checked {
        for _ in 0..MAX_ROUNDS {
            let live = ListFilter {
                live_only: true,
                ..ListFilter::default()
            };
            let live = self.host.list(live).await;
            if !live.map_err(|error| error.to_string())?.is_empty() {
                return Ok(());
            }
            sleep(A_MOMENT).await;
        }
        Err(NEVER_REOPENED.into())
    }

    async fn phone_reopens(&mut self) -> Checked {
        self.forgot_settings = true;
        self.was_stored = self.is_stored();
        let resume = if self.was_stored {
            OpenSession::Resume {
                id: self.session.clone(),
                cwd: None,
                policy: policy(),
                config: known_model(),
                mcp_servers: Vec::new(),
            }
        } else {
            new_session(Some(self.session.clone()), self.dir.path())
        };
        let opened = self.host.open(resume).await;
        opened.map(drop).map_err(|error| error.to_string())
    }

    async fn follow_reopened(&mut self) {
        self.phone = Phone::attach(&self.host, self.session.clone()).await;
        // One may have begun as the host went, and a summary landed.
        for told in &self.phone.look().await.root.transcript {
            self.ran_before.insert(QueueItemId(told.id.0.clone()));
            self.compacted |= told.message.compaction.is_some();
        }
        self.restarted = true;
        for prompt in self.prompts.iter_mut().filter(|prompt| !prompt.by_tab) {
            prompt.doom(Fate::Dropped);
        }
    }

    fn rewind(&mut self, nth: u8) {
        self.app.refresh();
        let Some(entry) = rewind_entry(self.app.state.session.messages(), nth) else {
            return;
        };
        let actions = self.app.rewind_to(entry);
        if actions.is_empty() {
            return;
        }
        self.rewound = true;
        self.note_stop();
        self.dispatch(actions);
        let shown = chat_words(&mut self.app);
        for prompt in &mut self.prompts {
            if !prompt.by_tab || shown.contains(&prompt.text) {
                prompt.doom(Fate::Rewound);
            } else {
                prompt.awaits_cut = true;
            }
        }
    }

    /// Lets all behind the tab run for `time`, and the tab hear what comes of it.
    /// `false` if that was nothing.
    async fn catch_up(&mut self, time: Duration) -> Result<bool, String> {
        sleep(time).await;
        self.phone.look().await;
        let mut moved = false;
        while self.hear() {
            moved = true;
            self.note_sent();
            self.check()?;
        }
        self.pass();
        self.note_sent();
        self.check()?;
        Ok(moved)
    }

    /// `false` once the host has nothing more to tell the tab.
    fn hear(&mut self) -> bool {
        let Ok(update) = try_recv(&mut self.tab.host_rx) else {
            return false;
        };
        trace(format!("  told {}", outline(&update)));
        let before = chat_words(&mut self.app);
        if let HostUpdate::Session(told) = &update
            && let Some(why) = queue_fault(self.app.told(), &told.event)
        {
            self.fail(why.into());
        }
        let flashed = self.app.flash_text().map(str::to_owned);
        let mut redraws = false;
        let mut said = Words::new();
        let mut gone = None;
        match &update {
            HostUpdate::Session(told) if told.event.origin.is_none() => match &told.event.event {
                SessionEvent::MessageChunk { delta, .. } => said.extend(words_of(delta)),
                SessionEvent::MessageCommitted(told) => said = message_words(&told.message),
                SessionEvent::ToolCall { call } => said.push(call.id.0.clone()),
                SessionEvent::ItemDropped { item, .. } => gone = Some(item.clone()),
                SessionEvent::Compaction { .. } => self.compacted = true,
                SessionEvent::RunStarted {
                    cause: RunCause::Wake,
                    ..
                } if !mem::take(&mut self.left_wake) && self.has_rested => {
                    self.fail(IDLE_AHEAD_OF_A_WAKE.into());
                }
                SessionEvent::Background { wakes: true, .. } => self.left_wake = false,
                _ => {}
            },
            HostUpdate::Resync(resync) => {
                redraws = true;
                self.resynced |= !resync.attached;
                let view = &resync.view;
                let open = open_run(view).map(|open| open.cause.items());
                self.waiting.retain(|item| {
                    view.queue.iter().any(|queued| queued.id == *item)
                        || open.is_some_and(|items| items.contains(item))
                });
            }
            HostUpdate::ItemGone { item, note } => {
                gone = Some(item.clone());
                let mut prompts = self.prompts.iter();
                let is_wanted =
                    prompts.any(|prompt| prompt.items.contains(item) && prompt.fate.is_none());
                let refused = note.as_ref().filter(|it| it.starts_with(DROPPED));
                // Nobody can tell whether one ran that a summary may have taken.
                let is_unknown = |it: &str| self.compacted && it.contains(MAY_HAVE_RUN);
                let is_known = |it: &str| !it.contains(DROPPED_ON) && !is_unknown(it);
                if refused.is_some_and(|it| is_wanted && is_known(it)) {
                    self.fail(REFUSED_FOR_THE_LINK.into());
                }
            }
            HostUpdate::CutElsewhere => redraws = true,
            HostUpdate::Rewound { .. }
            | HostUpdate::RewindSkipped { .. }
            | HostUpdate::RewindLost { .. } => {
                redraws = true;
                for prompt in &mut self.prompts {
                    prompt.awaits_cut = false;
                }
            }
            HostUpdate::Drained { .. } if open_run(self.app.told()).is_some() => {
                self.fail(DRAINED_IN_A_RUN.into());
            }
            _ => {}
        }
        let queue = &self.tab.queue;
        let actions = follow_host(&mut self.app, queue, &mut self.notifications, update);
        self.dispatch(actions);
        self.note_rest();

        let view = self.app.told();
        for record in view.root.runs.iter().filter(|it| it.ended.is_some()) {
            for item in record.cause.items() {
                self.waiting.remove(item);
            }
        }
        if let Some(item) = gone {
            self.waiting.remove(&item);
            let flash = self.app.flash_text().map(str::to_owned);
            let mut prompts = self.prompts.iter_mut();
            if let Some(prompt) = prompts.find(|prompt| prompt.items.contains(&item)) {
                let is_news = flash != flashed;
                prompt.told |= is_news && flash.is_some_and(|it| it.contains(&prompt.text));
            }
        }
        self.note_words(&before, said, redraws);
        true
    }

    /// Under a form the tab may read as idle with a result due, as that waits for the user.
    fn note_rest(&mut self) {
        let view = self.app.told();
        let is_at_work = open_run(view).is_some() || !view.background.is_empty();
        let is_idle = !self.app.is_working() && !self.app.any_overlay_open();
        self.has_rested = !is_at_work && (self.has_rested || is_idle);
    }

    /// What is new on screen is of no run the user cut.
    fn note_words(&mut self, before: &Words, said: Words, redraws: bool) {
        let Some(open) = self.app.told().root.runs.last().cloned() else {
            return;
        };
        // The host started it before it heard of the Esc, maybe with a steer of the phone.
        let items = open.cause.items().iter();
        let mut own = items.filter(|item| self.known.contains(item)).peekable();
        if own.peek().is_some() && own.all(|item| self.left_items.contains(item)) {
            self.left_runs.insert(open.run.clone());
        }
        for word in said {
            let run = self.said_in.entry(word);
            run.or_insert_with(|| open.run.clone());
        }
        if redraws || !self.left_runs.contains(&open.run) {
            return;
        }
        let now = chat_words(&mut self.app);
        let mut new = now.iter().filter(|word| !before.contains(word));
        if let Some(word) = new.find(|word| word.starts_with(['r', 'c'])) {
            self.fail(format!("{word} shows, though the user cut its run"));
        }
    }

    fn fail(&mut self, why: String) {
        self.failed.get_or_insert(why);
    }

    /// What the event loop does after it drained its channels.
    fn pass(&mut self) {
        let due = mem::take(&mut self.app.pending_actions);
        self.dispatch(due);
        self.app.refresh();
        let status = SessionStatus::of(&self.app);
        let _ = self.notifications.reconcile(&status);
        self.app.sync_host();
    }

    /// The items the tab sent since the last look, by prompt, and the stops of the phone
    /// that may have landed.
    fn note_sent(&mut self) {
        let denied = self.censor.denied();
        for prompt in &mut self.prompts {
            if prompt.fate.is_none() && denied.contains(&prompt.text) {
                prompt.fate = Some(Fate::Censored);
            }
        }
        for (item, text, is_own) in self.app.queue.in_flight() {
            if !is_own || !self.known.insert(item.clone()) {
                continue;
            }
            self.waiting.insert(item.clone());
            let mut prompts = self.prompts.iter_mut();
            if let Some(prompt) = prompts.find(|it| it.by_tab && Some(it.text.as_str()) == text) {
                prompt.items.push(item.clone());
                prompt.awaits_cut = false;
            }
        }
        for (fate, sent) in mem::take(&mut self.phone.stopping) {
            self.note_stop();
            // One the host woke meanwhile, which the tab may have yet to hear of.
            let found = self.phone.view.root.runs.last();
            self.stopped_runs.extend(found.map(|it| it.run.clone()));
            for prompt in &mut self.prompts {
                prompt.doom(fate);
            }
            if !sent.is_finished() {
                self.phone.stopping.push((fate, sent));
            }
        }
    }

    fn check(&mut self) -> Checked {
        if let Some(why) = self.failed.take() {
            return Err(why);
        }
        ensure(!self.tab.is_finished(), || HOST_TASK_ENDED.into())?;
        let app = &self.app;
        let open = open_run(app.told()).filter(|open| !self.left_runs.contains(&open.run));
        ensure(open.is_none() || app.status == Status::Streaming, || {
            format!("{IDLE_IN_A_RUN} {:?}", app.status)
        })?;
        ensure(self.waiting.is_empty() || app.is_working(), || {
            format!("the tab reads idle, though {:?} is not over", self.waiting)
        })?;
        let words = chat_words(&mut self.app);
        for (at, word) in words.iter().enumerate() {
            ensure(!words[..at].contains(word), || {
                format!("{word} shows twice: {words:?}")
            })?;
        }
        Ok(())
    }

    /// The link is back, the model answers, no form is open, and all work is done.
    async fn settle(&mut self) -> Checked {
        self.app.close_all_overlays();
        self.pipes.plug_in();
        while self.catch_up(A_WHILE).await? {}
        self.check_stopped().await?;
        let mut rested = 0;
        let mut wound_up = false;
        for _ in 0..MAX_ROUNDS {
            let mut moved = self.catch_up(A_WHILE).await?;
            moved |= self.script.end(None) || end_work(0);
            rested = if moved { 0 } else { rested + 1 };
            if rested > 1 && !mem::replace(&mut wound_up, true) {
                self.check_let_go()?;
                // It still takes a prompt, whatever it went through.
                self.type_prompt();
                self.note_sent();
                rested = 0;
            }
            if rested > 1 {
                return self.check_settled().await;
            }
        }
        Err(NEVER_RESTS.into())
    }

    /// What the user stopped hears of it however late, and nothing but that ends it.
    async fn check_stopped(&mut self) -> Checked {
        let Some(open) = open_run(self.phone.look().await) else {
            return Ok(());
        };
        let items = open.cause.items();
        let is_left = self.left_runs.contains(&open.run)
            || !items.is_empty() && items.iter().all(|item| self.left_items.contains(item));
        ensure(!is_left, || {
            format!("{open:?} goes on, though the user stopped it")
        })
    }

    /// Whatever the tab missed, no prompt it sent is left once nothing moves.
    fn check_let_go(&self) -> Checked {
        let in_flight = self.app.queue.in_flight().map(|_| "in_flight");
        let left = self.tab.queue.tracked().into_iter().chain(in_flight);
        let left: Vec<_> = left.collect();
        ensure(left.is_empty(), || format!("{STILL_TRACKED} {left:?}"))
    }

    async fn check_settled(&mut self) -> Checked {
        let mut fresh = Watch::attach(&*self.host, &self.session, tui_subscriber()).await;
        self.catch_up(A_WHILE).await?;
        fresh.ready();
        let view = &fresh.view;
        // The one that just came may be dropped before it hears who is there.
        let without_clients = |view: &SessionView| SessionView {
            clients: Vec::new(),
            ..view.clone()
        };
        ensure(view.queue.is_empty(), || HOST_STILL_QUEUES.into())?;
        ensure(open_run(view).is_none(), || HOST_STILL_RUNS.into())?;
        let app = &self.app;
        let is_same = without_clients(app.told()) == without_clients(view);
        ensure(is_same, || {
            format!("{OTHER_FOLD}: {:?}, not {view:?}", app.told())
        })?;
        let is_idle = matches!(app.status, Status::Idle | Status::Error { .. });
        ensure(is_idle && !app.is_working(), || {
            format!("{NEVER_IDLE} as {:?}", app.status)
        })?;
        ensure(app.queue.panel_len(app.told()) == 0, || {
            PANEL_NOT_EMPTY.into()
        })?;
        ensure(!self.notifications.waiting_for_drain(), || {
            NEVER_NOTIFIED.into()
        })?;
        self.check_let_go()?;
        let shown = self.tab.queue.shown_config();
        ensure(shown == view.config, || {
            format!("{OTHER_CONFIG}: {:?}, not {shown:?}", view.config)
        })?;
        let thinking = view.config.as_ref().and_then(|it| it.thinking.as_deref());
        // A host stores a level only once a run had it.
        let is_kept = self.picked.is_none() || self.picked == thinking || self.forgot_settings;
        ensure(is_kept, || {
            format!("the user picked {:?}, not {thinking:?}", self.picked)
        })?;
        let draft = app.kept().draft.text;
        let is_the_phones = self.phone_drafts && view.draft == PHONE_DRAFT;
        // A host that restarted may have an older one, which an empty box leaves alone.
        let is_older = self.restarted && draft.is_empty();
        let is_followed = self.restarted
            && view.draft.strip_prefix(&draft).is_some_and(|held| {
                let mut held = held.split_whitespace();
                held.all(|word| self.prompts.iter().any(|prompt| prompt.text == word))
            });
        let is_known = view.draft == draft || is_the_phones || is_older || is_followed;
        ensure(is_known, || {
            format!("{OTHER_DRAFT}: {:?}, not {draft:?}", view.draft)
        })?;
        let read = app.state.session.messages().iter();
        let read: Vec<_> = read.map(|message| message.message_id.as_ref()).collect();
        let told = view.root.transcript.iter();
        let told: Vec<_> = told.map(|told| Some(&told.id.0)).collect();
        ensure(read == told, || {
            format!("{OTHER_DOCUMENT}: {read:?}, not {told:?}")
        })?;
        let config = Some(app.session_config());
        ensure(config == view.config, || {
            format!("{OTHER_CONFIG}: {:?}, not {config:?}", view.config)
        })?;
        self.laptop.check().await?;
        let mut causes = view.root.runs.iter().map(|record| &record.cause);
        self.compacted |= causes.any(|cause| matches!(cause, RunCause::Compact { .. }));
        self.check_runs(view)?;
        self.check_words(view)?;
        self.check_prompts(view)
    }

    /// A cancel hits only what the user saw, or another client named.
    fn check_runs(&self, view: &SessionView) -> Checked {
        self.check_rerun(&view.root.runs)?;
        for record in &view.root.runs {
            let is_cancelled = record.ended.as_ref().is_some_and(|end| {
                let outcome = &end.outcome;
                matches!(outcome, RunOutcome::Done { reason, .. } if *reason == DoneReason::Cancelled)
            });
            let items = record.cause.items();
            let is_own = items.iter().any(|item| self.known.contains(item));
            // A cut hits what it finds there, which nobody knew as they asked for it.
            // A stop of what else was there hits the run of a result that nobody saw yet.
            let is_woken = record.cause == RunCause::Wake && !self.stopped_items.is_empty();
            let is_meant = self.rewound && !is_own
                || is_woken
                || self.stopped_runs.contains(&record.run)
                || items.iter().any(|item| self.stopped_items.contains(item));
            ensure(!is_cancelled || is_meant, || {
                format!("the run {record:?} was cut, though nobody meant it")
            })?;
            let is_new =
                |item: &&QueueItemId| self.known.contains(item) && !self.left_items.contains(item);
            let is_left = is_cancelled && self.left_runs.contains(&record.run);
            ensure(!is_left || !items.iter().any(|it| is_new(&it)), || {
                format!("a prompt typed after Esc went with {record:?}")
            })?;
        }
        Ok(())
    }

    /// Whether the user cut the run `word` is of.
    fn is_left(&self, word: &str) -> bool {
        let run = self.said_in.get(word);
        let mut prompts = self.prompts.iter().filter(|prompt| prompt.text == word);
        run.is_some_and(|run| self.left_runs.contains(run))
            || prompts.any(|it| it.items.iter().any(|item| self.left_items.contains(item)))
    }

    /// The rows agree with the transcript.
    fn check_words(&mut self, view: &SessionView) -> Checked {
        let told = transcript_words(view);
        let shown = chat_words(&mut self.app);
        let seen = format!("shown {shown:?}, told {told:?}");
        for word in &told {
            ensure(
                shown.contains(word) || self.is_left(word) || self.compacted,
                || format!("{word} does not show: {seen}"),
            )?;
        }
        let common = |words: &Words, others: &Words| -> Words {
            let is_placed = |word: &&String| others.contains(word) && !self.is_left(word);
            words.iter().filter(is_placed).cloned().collect()
        };
        ensure(common(&told, &shown) == common(&shown, &told), || {
            format!("{OUT_OF_ORDER}: {seen}")
        })
    }

    /// No prompt is lost or ran twice, and each that ran has its bubble.
    fn check_prompts(&mut self, view: &SessionView) -> Checked {
        let told = transcript_words(view);
        let shown = chat_words(&mut self.app);
        let draft = self.app.input_box.buffer.value();
        for prompt in &self.prompts {
            let Prompt { text, fate, .. } = prompt;
            let times = told.iter().filter(|word| *word == text).count();
            ensure(times < 2, || format!("{text} ran {times} times: {told:?}"))?;
            let is_drafted = words_of(&view.draft).any(|word| word == *text);
            // The box of the tab is the user's, and a rewind puts a prompt there.
            let is_his = self.rewound || draft.contains(text);
            ensure(is_his || times == 0 || !is_drafted, || {
                format!("{LEFT_IN_THE_DRAFT} {text}: {:?}", view.draft)
            })?;
            ensure(times == 0 || !prompt.told, || {
                format!("{text} ran, though the user was told that it did not")
            })?;
            let mut runs = view.root.runs.iter().map(|record| record.cause.items());
            let ran = runs.any(|items| items.iter().any(|item| prompt.items.contains(item)));
            let ran_before = prompt.items.iter().any(|it| self.ran_before.contains(it));
            let ran = ran || ran_before;
            let is_dropped = self.resynced && *fate == Some(Fate::Dropped);
            let is_accounted_for = prompt.told || draft.contains(text) || prompt.is_known();
            ensure(ran || is_accounted_for || is_dropped, || {
                format!("{text} is lost ({fate:?})")
            })?;
            let has_ended = prompt.items.iter().any(|it| self.ended_before.contains(it));
            let is_owed = prompt.by_tab
                && fate.is_none()
                && !(has_ended || self.rewound || self.compacted || draft.contains(text));
            ensure(!is_owed || times == 1, || {
                format!("{text} is lost with a host: {told:?}")
            })?;
            // A cut on its way takes what the phone sends until it lands.
            let is_cut = self.rewound && !prompt.by_tab && times == 0;
            // A host stores no session before the first answer of a model.
            let is_unstored = ran_before && times == 0;
            let is_shown = shown.contains(text) || self.is_left(text) || is_cut || is_unstored;
            ensure(!ran || fate.is_some() || self.compacted || is_shown, || {
                format!("{text} ran and has no bubble: shown {shown:?}, told {told:?}")
            })?;
        }
        let own = told.iter().filter_map(|word| word.strip_prefix('p'));
        let own: Vec<u32> = own.filter_map(|nth| nth.parse().ok()).collect();
        ensure(self.rewound || own.is_sorted(), || {
            format!("{OUT_OF_TURN}: {told:?}")
        })
    }
}

/// The tab's own, but for the questions, which no step answers.
fn policy() -> Policy {
    Policy {
        questions: QuestionMode::Excluded,
        ..elsewhere::policy()
    }
}

fn new_session(id: Option<SessionId>, cwd: &Path) -> OpenSession {
    OpenSession::New {
        id,
        cwd: cwd.to_path_buf(),
        policy: policy(),
        config: known_model(),
        mcp_servers: Vec::new(),
    }
}

/// The tab names it as it has the session opened again.
fn known_model() -> StartConfig {
    StartConfig {
        model: Some(KNOWN_MODEL.into()),
        ..StartConfig::default()
    }
}

fn host_on(feed: Feed, script: &Script, censor: &Censor, storage: StateDir) -> LocalHost {
    let registry = ToolRegistry::new();
    registry.set_agent_hook(censor.clone());
    let source = ToolSource {
        plugin: Arc::from(WORK),
    };
    let _ = registry.register(Arc::new(Work), source);
    let stack = ScriptedStack::with_registry(script.clone(), Arc::new(registry));
    let settings = feed.params(storage.clone()).settings;
    LocalHost::new(HostParams {
        settings,
        ..HostParams::new(Arc::new(stack), storage)
    })
}

/// The machine of the user, which runs no session.
pub(super) struct Laptop {
    storage: StateDir,
    writer: Arc<StorageWriter>,
    dir: TempDir,
}

impl Laptop {
    pub(super) fn new() -> Self {
        let dir = state_dir();
        let _elsewhere = enter_runtime();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        Self {
            writer: Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0)),
            storage,
            dir,
        }
    }

    pub(super) fn client(&self, remote: &RemoteHost) -> Client {
        Client {
            host: HOST.into(),
            link: remote.link(),
            storage: self.storage.clone(),
            storage_writer: Arc::clone(&self.writer),
            ui_config: UiConfig::default(),
        }
    }

    pub(super) async fn check(&self) -> Checked {
        let _ = self.writer.flush().await;
        let left = fs::read_dir(self.dir.path()).map_err(|error| error.to_string())?;
        let left: Vec<_> = left.flatten().map(|entry| entry.file_name()).collect();
        ensure(left.is_empty(), || format!("{LEFT_BEHIND}: {left:?}"))
    }
}

/// An app on `session` of the host `dialer` leads to, which runs it in `cwd`.
pub(super) async fn open_tab(
    dialer: Arc<dyn Dialer>,
    session: &SessionId,
    cwd: &Path,
    laptop: &Laptop,
) -> (App, RemoteTab, Arc<RemoteHost>) {
    let remote = RemoteHost::connect_to_stay(dialer).await;
    let remote = Arc::new(remote.expect(NOT_CONNECTED));
    let opened = RemoteTab::open(Arc::clone(&remote), session.clone(), cwd.to_path_buf()).await;
    let (tab, view) = opened.expect(NOT_CONNECTED);
    let app = tab.app(cwd, view, laptop.client(&remote));
    (app, tab, remote)
}

/// Plays `steps` and checks the world after each, then looks at the end of it.
fn play_until(
    feed: Feed,
    latency: Duration,
    steps: &[Step],
    end: impl AsyncFnOnce(Wire) -> Checked,
) -> Checked {
    // Retries wait a random while.
    fastrand::seed(SEED);
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .event_interval(1)
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let mut wire = Wire::new(feed, latency).await;
        for (at, step) in steps.iter().enumerate() {
            trace(format!("{step:?}"));
            let taken = wire.take(*step).await.and_then(|()| {
                wire.note_sent();
                wire.check()
            });
            taken.map_err(|why| format!("after step {at}, {step:?}: {why}"))?;
        }
        end(wire).await
    })
}

fn play(feed: Feed, latency: Duration, steps: &[Step]) -> Checked {
    play_until(feed, latency, steps, async |mut wire| wire.settle().await)
}

fn latency(is_far: bool) -> Duration {
    if is_far { REMOTE_LATENCY } else { NO_LATENCY }
}

#[test]
fn a_remote_tab_stays_in_step_in_any_order() {
    let hunt = Hunt {
        cases_var: CASES_VAR,
        seed_var: SEED_VAR,
        cases: CASES,
        seed: SEED,
        max_shrinks: MAX_SHRINKS,
    };
    hunt.run(
        &(any_feed(), any::<bool>(), vec(any_step(), 1..=MAX_STEPS)),
        |(feed, is_far, steps)| play(*feed, latency(*is_far), steps),
        |(feed, is_far, steps)| format!("far {is_far}\nFeed::{feed:?}, &{steps:?}"),
    );
}

/// What the test above found, shrunk, and what a user of a bad link does.
#[test_case(Feed::Kept, &[Type, Rest, Say, Finish, Rest] ; "a_prompt_and_its_reply")]
#[test_case(Feed::Kept, &[Type, Cut, Type, Tick, Cut, Rest, Finish] ; "prompts_on_their_way_as_the_link_breaks")]
#[test_case(Feed::Kept, &[Type, Rest, Unplug, Say, Cancel, Tick, Type, PlugIn, Rest] ; "esc_offline")]
#[test_case(Feed::Kept, &[Type, Rest, Say, Away, Type, Rest, Finish] ; "a_run_after_the_grace")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, Unplug, Type, Rewind(0), HearAll, PlugIn] ; "a_rewind_offline")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), Rest, Finish, Rest, Away, EndWork(0), Rest] ; "a_result_that_comes_while_the_tab_is_away")]
#[test_case(Feed::Forgets, &[Type, Type, RunAll, Cancel, Type, HearAll, Rewind(0), Type, Tick, Say, Cancel] ; "an_esc_behind_a_rewind_whose_cut_went_unheard")]
#[test_case(Feed::Kept, &[Type, Type, Rest, Rewind(0), Finish, Tick, Tick, Tick, Cut] ; "a_rewind_whose_answer_the_link_took")]
#[test_case(Feed::Forgets, &[Type, Type, Rest, Rewind(0), Finish, Tick, Tick, Tick, Away] ; "a_rewind_whose_cut_the_tab_never_saw")]
#[test_case(Feed::Kept, &[Type, PhonePrompt, Run(8), Cancel, Away, Finish] ; "an_esc_whose_prompt_the_host_had")]
#[test_case(Feed::Kept, &[Type, Tick, Tick, PhonePrompt, Tick, Finish, Cut, Cancel] ; "an_esc_as_the_prompt_goes_out_again")]
#[test_case(Feed::Kept, &[Type, Run(6), Cut, Type, Run(5), Cancel] ; "an_esc_on_a_cut_link_whose_prompt_the_host_runs")]
#[test_case(Feed::Kept, &[Type, Run(1), PhonePrompt, PhoneCancelAll, Cancel] ; "an_esc_ahead_of_the_first_catch_up")]
#[test_case(Feed::Drops, &[Type, Type, Cancel, Type, Cancel, Tick] ; "an_esc_whose_prompt_waits_its_turn_as_the_stream_drops")]
#[test_case(Feed::Drops, &[Type, Type, Cancel, PhonePrompt, Type, Cancel, Tick] ; "an_esc_behind_the_phone_as_the_stream_drops")]
#[test_case(Feed::Drops, &[Type, Type, Type, Remove(1), Remove(0), Tick] ; "prompts_removed_as_they_wait_their_turn_and_the_stream_drops")]
#[test_case(Feed::Drops, &[Type, Rest, Finish, Rest, Type, Rewind(0), Tick] ; "a_rewind_whose_prompt_waits_its_turn_as_the_stream_drops")]
#[test_case(Feed::Kept, &[Type, Type, Rest, PhoneReopens, Type] ; "a_host_that_restarts_in_a_run")]
#[test_case(Feed::Kept, &[Type, Rest, Cancel, Tick, Type, Run(4), Run(5), Rewind(0), PhoneReopens] ; "a_prompt_that_ran_unheard_as_the_host_restarts")]
#[test_case(Feed::Kept, &[PhonePrompt, RunAll, Call(Batch), Rest, PhoneReopens] ; "a_host_that_restarts_with_work_in_the_background")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, PickThinking(1), Type, Type, Rest, Restart, Type] ; "a_session_the_tab_has_opened_again_in_a_run")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Batch), Rest, Restart, Draft, Restart] ; "a_session_the_tab_has_opened_again_twice")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, Unplug, Type, Type, Restart] ; "prompts_that_waited_for_a_host_that_restarted")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, Type, Rest, Draft, Type, PhonePrompt, Type, Rest, Restart] ; "the_prompts_of_two_clients_as_one_comes_back")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, Type, Rest, Type, Type, Rest, PhoneReopens, Rest, Unplug, Type, Restart, Draft] ; "prompts_that_waited_over_two_restarts")]
#[test_case(Feed::Kept, &[Type, RunAll, Call(MovedTask), Rest, PhoneCancelRun, Tick, EndWork(0), Run(1), PhoneCancelAll] ; "a_cancel_of_all_that_finds_a_woken_run")]
#[test_case(Feed::Blind, &[Type, Rest, Call(Held), Cut, Cancel, Rest, Type, Call(Quick)] ; "every_event_drops_the_stream")]
#[test_case(Feed::Kept, &[Type, Rest, Say, Type, TypeCompact, Rest, Unplug, Finish, RunAll, Finish, RunAll, Finish, RunAll, Restart] ; "a_restart_behind_a_summary_the_tab_did_not_hear_of")]
#[test_case(Feed::Kept, &[Type, Rest, Say, TypeCompact, Rest, Finish, Rest, Finish, Rest, Restart] ; "a_restart_behind_a_summary")]
#[test_case(Feed::Forgets, &[Type, Tick, TypeCompact, Finish, Type, Tick, Finish, Restart] ; "a_summary_that_lands_as_the_host_goes")]
#[test_case(Feed::Kept, &[PickThinking(1), HearAll, PickThinking(2), PickThinking(1)] ; "a_level_picked_back_at_once")]
#[test_case(Feed::Kept, &[PickThinking(2), Rest, PhoneThinking(1), Tick, PickThinking(2)] ; "a_level_picked_again_as_the_phone_takes_it_back")]
#[test_case(Feed::Kept, &[PickThinking(1), Rest, PhoneThinking(2), Tick, PickThinking(1)] ; "a_level_picked_again_as_the_phone_picks_another")]
#[test_case(Feed::Kept, &[Type, Type, Type, RunAll, PhoneRemove(0), Finish, PhoneReopens] ; "a_restart_behind_a_prompt_the_phone_dropped")]
#[test_case(Feed::Kept, &[Type, Type, Type, Tick, Tick, Tick, PhoneRemove(0), Finish, PhoneReopens] ; "a_restart_behind_a_dropped_prompt_whose_answer_the_link_took")]
#[test_case(Feed::Forgets, &[Type, Type, Type, Rest, Unplug, PhoneRemove(0), Finish, RunAll, PlugIn, Rest, Call(Quick), Rest, PhoneReopens] ; "a_restart_long_after_a_prompt_the_phone_dropped")]
#[test_case(Feed::Kept, &[Type, Rest, Censors, Type, Rewind(0), Type, Rest] ; "a_prompt_a_plugin_dropped_ahead_of_one_that_runs")]
#[test_case(Feed::Kept, &[Type, Rest, Censors, PhoneSteer, Call(MovedTask), Rest] ; "a_steer_a_plugin_dropped")]
#[test_case(Feed::Kept, &[Type, Rest, Censors, Type, Call(Quick), Rest, Restart] ; "a_restart_behind_a_prompt_a_plugin_dropped")]
fn a_remote_tab_stays_in_step(feed: Feed, steps: &[Step]) {
    for latency in [NO_LATENCY, REMOTE_LATENCY] {
        if let Err(why) = play(feed, latency, steps) {
            panic!("at {latency:?}: {why}\n{}", traced());
        }
    }
}

/// Steps, and then what the user of the tab goes through.
fn wired(latency: Duration, steps: &[Step], end: impl AsyncFnOnce(Wire) -> Checked) {
    let checked = play_until(Feed::Kept, latency, steps, end);
    assert_eq!(checked, Ok(()), "{}", traced());
}

impl Wire {
    /// The tab hears all there is by then, also of a session that is over.
    async fn hear_for(&mut self, time: Duration) {
        sleep(time).await;
        while self.hear() {}
        self.note_sent();
    }

    fn flash(&self) -> &str {
        self.app.flash_text().unwrap_or_default()
    }

    async fn said(&self) -> Vec<String> {
        let view = self.phone.fold().await;
        let transcript = view.root.transcript.iter();
        transcript
            .filter_map(|told| told.message.user_text().map(str::to_owned))
            .collect()
    }

    async fn runs(&self) -> usize {
        self.phone.fold().await.root.runs.len()
    }

    async fn is_woken(&self) -> bool {
        let root = self.phone.fold().await.root;
        root.runs.iter().any(|run| run.cause == RunCause::Wake)
    }
}

/// The user hears of it at once, and not once the host is back.
#[test_case(false, A_TICK ; "a_rewind")]
#[test_case(false, LONG ; "a_rewind_after_the_grace")]
#[test_case(true, A_TICK ; "a_cancel_of_all")]
#[test_case(true, LONG ; "a_cancel_of_all_after_the_grace")]
fn what_must_not_act_late_is_refused_on_screen(cancels: bool, away: Duration) {
    let steps = [Type, Rest, Finish, Rest];
    wired(NO_LATENCY, &steps, async |mut wire| {
        wire.unplug();
        sleep(away).await;
        if cancels {
            let target = CancelTarget::All;
            wire.tab.queue.stop(Command::Cancel { target });
        } else {
            wire.take(Rewind(0)).await?;
        }
        wire.hear_for(A_TICK).await;
        ensure(wire.flash().contains(OFFLINE), || {
            format!("the user is told {:?}", wire.flash())
        })?;
        wire.settle().await
    });
}

/// Esc names what it stops, so the host hears of it however late.
#[test_case(A_TICK ; "for_a_moment")]
#[test_case(LONG ; "after_the_grace")]
fn an_esc_offline_stops_the_run_once_the_host_is_back(away: Duration) {
    wired(
        REMOTE_LATENCY,
        &[Type, Rest, Say, Rest],
        async |mut wire| {
            wire.unplug();
            sleep(away).await;
            wire.take(Cancel).await?;
            wire.pipes.plug_in();
            wire.take(Rest).await?;
            let view = wire.phone.fold().await;
            ensure(open_run(&view).is_none(), || HOST_STILL_RUNS.into())?;
            wire.settle().await
        },
    );
}

/// The prompt got to the host or not, and the user took it back before he could know. The
/// host has to hear that, and must not get the prompt again.
#[test_case(&[Unplug, Type], Remove(0) ; "removed_before_it_went_out")]
#[test_case(&[Unplug, Type], Cancel ; "cut_before_it_went_out")]
#[test_case(&[Type, Tick, Unplug], Remove(0) ; "removed_on_its_way")]
#[test_case(&[Type, Tick, Unplug], Cancel ; "cut_on_its_way")]
#[test_case(&[Finish, Rest, Type, Tick, Unplug], Cancel ; "cut_on_its_way_to_an_idle_host")]
#[test_case(&[Type, Tick, Tick, Tick, Unplug], Remove(0) ; "removed_as_the_host_has_it")]
#[test_case(&[Type, Tick, Tick, Tick, Unplug], Cancel ; "cut_as_the_host_has_it")]
fn a_prompt_taken_back_offline_never_runs(sent: &[Step], takes_back: Step) {
    let steps = [&[Type, Rest, Say], sent, &[takes_back]].concat();
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        let taken = wire.prompts[1].text.clone();
        sleep(A_REST).await;
        // Only once the run ahead of it is over could it start.
        wire.settle().await?;
        let words: Words = wire
            .said()
            .await
            .iter()
            .flat_map(|it| words_of(it))
            .collect();
        ensure(!words.contains(&taken), || {
            format!("{taken} ran, though it was taken back: {words:?}")
        })
    });
}

/// A hold goes with its subscription, so a tab that comes back as another says it again.
#[test]
fn a_hold_of_wakes_outlives_its_subscription() {
    let steps = [Type, Rest, Call(Moved), Rest, Finish, Rest];
    wired(NO_LATENCY, &steps, async |mut wire| {
        let hold = |wire: &Wire, on| wire.tab.queue.stop(Command::HoldWakes { on });
        hold(&wire, true);
        wire.take(Rest).await?;
        let before = wire.runs().await;
        wire.take(Away).await?;
        wire.take(Rest).await?;
        wire.take(EndWork(0)).await?;
        wire.take(Rest).await?;
        let held = wire.runs().await;
        ensure(held == before, || WOKEN_UNDER_A_HOLD.into())?;
        hold(&wire, false);
        wire.take(Rest).await?;
        let woken = wire.runs().await;
        ensure(woken == before + 1, || NEVER_WOKEN.into())?;
        wire.settle().await
    });
}

/// As in a TUI somebody left open in `tmux`. The host stays for the run, and may go behind it.
#[test]
fn a_result_wakes_a_session_nobody_watches() {
    let steps = [Type, Rest, Call(Moved), Rest, Finish, Rest];
    wired(REMOTE_LATENCY, &steps, async |wire| {
        wire.tab.leave().await;
        drop(wire.phone);
        sleep(LONG).await;
        end_work(0);
        sleep(A_WHILE).await;
        ensure(wire.host.is_busy().await, || {
            "the host would end ahead of the run".into()
        })?;
        ensure(wire.script.end(None), || NEVER_WOKEN.into())?;
        sleep(A_WHILE).await;
        ensure(!wire.host.is_busy().await, || {
            "the host stays up for nothing".into()
        })?;
        let phone = Phone::attach(&wire.host, wire.session.clone()).await;
        let view = phone.fold().await;
        let last = view.root.runs.last().map(|run| &run.cause);
        ensure(last == Some(&RunCause::Wake), || {
            format!("{NEVER_WOKEN}: {last:?}")
        })
    });
}

/// [`Wire::note_rest`] looks at the tab after each event of it.
#[test_case(&[EndWork(0), Rest, Finish] ; "in_its_run")]
#[test_case(&[Finish, Rest, EndWork(0)] ; "behind_its_run")]
fn the_end_of_a_task_says_that_a_run_follows(ends: &[Step]) {
    for latency in [NO_LATENCY, REMOTE_LATENCY] {
        let steps = [&[Type, Rest, Call(Moved), Rest], ends, &[Rest]].concat();
        wired(latency, &steps, async |mut wire| {
            ensure(wire.runs().await == 2, || NEVER_WOKEN.into())?;
            wire.settle().await
        });
    }
}

/// The work ends ahead of its receipt or behind it, and as its run does.
#[test_case(&[] ; "its_receipt")]
#[test_case(&[Rest, Finish] ; "the_end_of_its_run")]
fn a_task_that_races_leaves_no_idle_gap(ahead: &[Step]) {
    for turns in 0..RACES {
        let race = &[Run(turns), EndWork(0), Rest, Finish];
        let steps = [&[Type, Rest, Call(Moved)], ahead, race].concat();
        wired(NO_LATENCY, &steps, async |mut wire| wire.settle().await);
    }
}

/// The model hears of it with the next prompt. No run follows, so the tab may rest.
#[test_case(Restart ; "that_the_tab_has_open_it_again")]
#[test_case(PhoneReopens ; "that_the_phone_has_open_it_again")]
fn a_result_is_lost_with_its_host(goes: Step) {
    let ran = [Type, Rest, Call(Moved), Rest, Finish, Rest];
    let steps = [&ran[..], &[goes, Rest, EndWork(0), Rest]].concat();
    for latency in [NO_LATENCY, REMOTE_LATENCY] {
        wired(latency, &steps, async |mut wire| {
            wire.settle().await?;
            ensure(!wire.is_woken().await, || WOKEN_BY_A_LOST_RESULT.into())?;
            let root = wire.phone.fold().await.root;
            let told = root.transcript.iter();
            let ends = told.filter_map(|told| Some(told.message.settles()?.end));
            let ends: Vec<_> = ends.collect();
            ensure(ends == [TaskEnd::Lost], || {
                format!("the model was told {ends:?}")
            })
        });
    }
}

/// The tab says so on the pass behind the form, and the host has to hear it before the
/// result comes.
#[test]
fn a_form_holds_the_wake() {
    let ran = [Type, Rest, Call(Moved), Rest, Finish, Rest];
    let steps = [&ran[..], &[Form, Pass, Rest, EndWork(0), Rest]].concat();
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        ensure(wire.runs().await == 1, || WOKEN_UNDER_A_HOLD.into())?;
        wire.take(Form).await?;
        wire.take(Pass).await?;
        wire.take(Rest).await?;
        ensure(wire.runs().await == 2, || NEVER_WOKEN.into())?;
        wire.settle().await
    });
}

/// The rewind keeps the call whose result comes, so only the form is in its way.
#[test]
fn a_form_holds_the_wake_over_a_rewind() {
    let ran = [Type, Rest, Type, Rest, Call(MovedTask), Rest];
    let cut = [Form, Pass, Rest, Rewind(0), EndWork(0), Rest];
    let steps = [&ran[..], &cut].concat();
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        ensure(!wire.is_woken().await, || WOKEN_UNDER_A_HOLD.into())?;
        for step in [Form, Pass, Rest] {
            wire.take(step).await?;
        }
        ensure(wire.is_woken().await, || NEVER_WOKEN.into())?;
        wire.settle().await
    });
}

/// The app builds an input for the agent of its own process. Another host gets what was
/// typed, and knows its commands itself.
#[test]
fn a_command_goes_out_as_it_was_typed() {
    wired(NO_LATENCY, &[], async |mut wire| {
        let typed = format!("{GREET_COMMAND} {GREETED}");
        let input = wire.app.build_agent_input(&QueuedMessage {
            text: PHONE_DRAFT.into(),
            images: Vec::new(),
        });
        wire.tab.queue.push(QueueItem::Message(QueuedInput {
            text: typed,
            input,
            run_id: 1,
            displayed: false,
        }));
        wire.take(Rest).await?;
        let said = wire.said().await;
        ensure(said == [format!("{GREETING} {GREETED}")], || {
            format!("the model was asked {said:?}")
        })
    });
}

/// Nothing the user typed is lost without a word as he quits.
#[test]
fn a_tab_that_leaves_waits_for_what_it_sent() {
    wired(
        REMOTE_LATENCY,
        &[Type, Rest, Finish, Rest, Type],
        async |wire| {
            let sent = wire.prompts[1].text.clone();
            ensure(wire.tab.queue.close() == 0, || {
                "the tab numbers runs it never made".into()
            })?;
            let Left { notes, is_told } = wire.tab.leave().await;
            ensure(notes.is_empty() && is_told, || {
                format!("the user is told {notes:?}")
            })?;
            sleep(A_REST).await;
            let view = wire.phone.fold().await;
            let words = transcript_words(&view);
            ensure(words.contains(&sent), || {
                format!("{sent} never ran: {words:?}")
            })?;
            let clients = view.clients.len();
            ensure(clients == 1, || {
                format!("{clients} clients are there beside the one that asks")
            })
        },
    );
}

#[test_case(A_TICK ; "for_a_moment")]
#[test_case(LONG ; "after_the_grace")]
fn a_tab_that_leaves_offline_says_what_never_went_out(away: Duration) {
    let steps = [Type, Rest, Finish, Rest];
    wired(NO_LATENCY, &steps, async |mut wire| {
        wire.unplug();
        sleep(away).await;
        wire.take(Type).await?;
        let lost = wire.prompts[1].text.clone();
        let Left { notes, is_told } = wire.tab.leave().await;
        ensure(!is_told, || "nothing got there".into())?;
        ensure(notes.iter().any(|note| note.contains(&lost)), || {
            format!("{lost} is lost, and the user is told {notes:?}")
        })
    });
}

/// The host took the rewind and waits for the end of the run it cuts, but the link broke
/// before it could say so. The prompt comes back for the user to change all the same.
#[test]
fn a_rewind_whose_answer_got_lost_ahead_of_its_cut_goes_on() {
    wired(
        REMOTE_LATENCY,
        &[Type, Rest, Call(Held), Rest],
        async |mut wire| {
            work_ignores_stops(true);
            wire.take(Rewind(0)).await?;
            sleep(REMOTE_LATENCY + A_MOMENT).await;
            wire.take(Cut).await?;
            wire.take(Rest).await?;
            end_work(0);
            wire.take(Rest).await?;
            let draft = wire.app.input_box.buffer.value();
            ensure(draft == wire.prompts[0].text, || {
                format!(
                    "the input has {draft:?}, and the user is told {:?}",
                    wire.flash()
                )
            })?;
            wire.settle().await
        },
    );
}

/// The link broke with a rewind on its way there, and the user typed on. He asked for the cut,
/// so it comes once the host is back, and takes nothing of what he typed since.
#[test]
fn a_rewind_the_link_swallowed_cuts_once_the_host_is_back() {
    wired(
        REMOTE_LATENCY,
        &[Type, Rest, Finish, Rest, Type, Rest, Finish, Rest],
        async |mut wire| {
            for step in [Rewind(1), Tick, Unplug, Type, Rest] {
                wire.take(step).await?;
                wire.note_sent();
            }
            let cut = wire.prompts[1].text.clone();
            let typed = wire.prompts[2].text.clone();
            let said = wire.said().await;
            ensure(said.contains(&cut), || "the host heard of it".into())?;
            wire.settle().await?;
            let said = wire.said().await;
            ensure(said.contains(&typed), || {
                format!("{typed} is lost: {said:?}")
            })?;
            ensure(!said.contains(&cut), || format!("{cut} is still there"))
        },
    );
}

/// The link broke with a command on its way there. One that comes late is worse than none, so
/// it never runs, and the user hears that nobody knew.
#[test]
fn a_shell_line_on_a_lost_link_is_told() {
    wired(
        REMOTE_LATENCY,
        &[Type, Rest, Finish, Rest],
        async |mut wire| {
            wire.type_command(SHELL_LINE);
            for step in [Tick, Unplug, Rest, PlugIn, Rest] {
                wire.take(step).await?;
            }
            let ran = wire.phone.fold().await.shells;
            ensure(ran.is_empty(), || format!("it ran late: {ran:?}"))?;
            let told = wire.app.main_chat().last_message_text().to_owned();
            let is_told = told.starts_with(SHELL_LINE) && told.contains(MAY_HAVE_RUN);
            ensure(is_told, || format!("the user is told {told:?}"))
        },
    );
}

/// One prompt runs and one waits as the host restarts. The next host has the session with
/// the first, or nothing at all before the first answer, and gets what it lacks.
#[test_case(&[Type, Rest, Finish, Rest, Type, Rest, Say, Type, Rest], &[Restart] ; "once")]
#[test_case(&[Type, Rest, Finish, Rest, Type, Rest, Say, Type, Rest], &[Restart, Restart, Restart] ; "within_a_minute")]
#[test_case(&[Type, Rest, Say, Type, Rest], &[Restart] ; "before_the_first_answer")]
#[test_case(&[Type, Rest, Say, Type, Rest], &[Restart, Tick, Restart, Rest, Restart] ; "before_the_first_answer_within_a_minute")]
#[test_case(&[Type, Tick, Tick, Tick, Unplug, Type], &[Restart] ; "typed_as_the_host_was_away")]
#[test_case(&[Type, Rest, Finish, Rest, TypeCompact, Type, Rest], &[Restart] ; "behind_a_compaction")]
fn a_prompt_that_waits_runs_once_after_a_restart(sent: &[Step], restarts: &[Step]) {
    for latency in [NO_LATENCY, REMOTE_LATENCY] {
        wired(latency, sent, async |mut wire| {
            let start = Instant::now();
            for step in restarts {
                wire.take(*step).await?;
                wire.note_sent();
                wire.check()?;
            }
            ensure(start.elapsed() < REOPEN_PAUSE, || "that took long".into())?;
            wire.settle().await?;
            let view = wire.phone.fold().await;
            let ran = transcript_words(&view).into_iter();
            let ran: Words = ran.filter(|word| word.starts_with('p')).collect();
            let typed: Words = wire.prompts.iter().map(|it| it.text.clone()).collect();
            ensure(ran == typed, || format!("{ran:?} ran, typed {typed:?}"))
        });
    }
}

/// What a session on another host had queued as another client closed it is in its file, and
/// the user hears that it did not run. A tab that was away has the session opened again
/// instead, see [`a_prompt_that_waits_runs_once_after_a_restart`].
#[test]
fn a_prompt_of_a_session_that_is_closed_is_told() {
    let steps = [Type, Rest, Say, Type, Rest];
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        let closed = wire.host.close(wire.session.clone()).await;
        closed.map_err(|error| error.to_string())?;
        wire.hear_for(A_WHILE).await;
        let [ran, queued] = &wire.prompts[..] else {
            return Err("two were typed".into());
        };
        ensure(!ran.told && queued.told, || {
            format!("the user is told {:?}", wire.flash())
        })?;
        let left = wire.app.queue.panel_len(wire.app.told());
        ensure(left == 0, || PANEL_NOT_EMPTY.into())
    });
}

/// He quits while the tab still tries to have the session opened again.
#[test]
fn a_tab_that_leaves_a_host_that_restarted_says_what_went_with_it() {
    let steps = [Type, Rest, Finish, Rest, Type, Rest, Say, Type, Rest];
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        wire.unplug();
        let gone = wire.host.delete(wire.session.clone()).await;
        gone.map_err(|error| error.to_string())?;
        wire.pipes.plug_in();
        wire.hear_for(A_REST).await;
        ensure(!wire.tab.is_finished(), || HOST_TASK_ENDED.into())?;
        let queued = &wire.prompts[2].text;
        let Left { notes, is_told } = wire.tab.leave().await;
        ensure(!is_told, || "the host has none of it any more".into())?;
        let told = notes.iter().filter(|note| note.contains(queued)).count();
        ensure(told == 1, || format!("the user is told {notes:?}"))
    });
}

/// As he quits, so nothing on screen says it.
#[test]
fn a_tab_that_leaves_offline_says_what_was_not_set() {
    wired(NO_LATENCY, &[], async |mut wire| {
        wire.unplug();
        sleep(A_TICK).await;
        wire.take(PickThinking(1)).await?;
        wire.take(Pass).await?;
        let Left { notes, .. } = wire.tab.leave().await;
        ensure(notes.len() == 1, || format!("the user is told {notes:?}"))
    });
}

/// How a session or its host goes for good.
#[derive(Clone, Copy, PartialEq)]
enum Over {
    Closed,
    /// One that was only closed meanwhile has its file, so the host opens it again.
    DeletedOffline,
    HostRefuses,
}

/// Only then does the tab's stream end, and the user hears of what he typed since.
#[test_case(Over::Closed ; "closed_by_another_client")]
#[test_case(Over::DeletedOffline ; "deleted_while_the_tab_was_away")]
#[test_case(Over::HostRefuses ; "a_host_that_lets_nobody_in")]
fn a_session_that_is_over_ends_the_tab(over: Over) {
    let steps = [Type, Rest, Finish, Rest];
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        if over != Over::Closed {
            wire.unplug();
            wire.hear_for(A_TICK).await;
        }
        let session = wire.session.clone();
        let ended = match over {
            Over::Closed => wire.host.close(session).await.map(drop),
            Over::DeletedOffline => wire.host.delete(session).await,
            Over::HostRefuses => Ok(()),
        };
        ended.map_err(|error| error.to_string())?;
        wire.type_prompt();
        wire.note_sent();
        match over {
            Over::HostRefuses => wire.pipes.unplug(io::ErrorKind::PermissionDenied),
            Over::Closed | Over::DeletedOffline => wire.pipes.plug_in(),
        }
        wire.hear_for(A_WHILE).await;
        ensure(wire.tab.is_finished(), || "the tab goes on".into())?;
        let lost = &wire.prompts[1];
        ensure(lost.told, || {
            format!(
                "{} is lost, and the user is told {:?}",
                lost.text,
                wire.flash()
            )
        })
    });
}
