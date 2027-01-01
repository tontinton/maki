//! Random orders of what a tab, another client, the model and the link do to one session
//! of another host. The app, the tab's end of the session, the wire and the host are the
//! real ones.
//!
//! The files and the agents are the host's, so nothing here looks at either.
//!
//! What must hold after each step, and once the link is back and all is settled, is what holds
//! for a tab of this process, see [`Desk`], and:
//! - The tab is on its session, however long the host was away.
//! - Each prompt is in the transcript once at most and in the order typed. It ran, waits
//!   in the input again or was dropped by who sent it or by a plugin, or the user was
//!   told. That is only for one another client dropped, as a link that is gone is waited for.
//! - What the tab sent and nobody stopped or dropped is in the transcript, or in the input if its
//!   host ended first, and never in both or twice.
//! - No host runs a prompt that was sent to one before.
//! - What the user stopped is over, before the model or the work of a call ends it.
//! - The host has the settings of the tab, among them what the user picked, and its draft
//!   unless the phone set one.
//! - No prompt that ran stands in the draft too.
//! - The tab left nothing on its own machine.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::KeyCode;
use maki_acp::testing::{NO_LATENCY, Pipes, REMOTE_LATENCY};
use maki_acp::{Dialer, RemoteHost};
use maki_agent::SessionMailbox;
use maki_config::{DEFAULT_INPUT_HISTORY_SIZE, UiConfig};
use maki_protocol::{
    CancelTarget, Command, ConfigChange, LinkState, Mode, OpenSession, Policy, QuestionMode,
    QueueItemId, RunCause, RunRecord, SessionApi, SessionId, SessionView, StartConfig,
};
use maki_providers::TaskEnd;
use maki_server::testing::Watch;
use maki_server::testing::sessions::Kind::{Batch, Held, Moved, MovedTask, Quick};
use maki_server::testing::sessions::{
    Censor, Checked, Hunt, Kind, end_work, ensure, pick, restart, state_dir, stop_work, trace,
    traced, work_as_plugins_do, work_ignores_stops,
};
use maki_server::{HostParams, HostSettings, LocalHost};
use maki_storage::StateDir;
use maki_storage::state_writer::StateWriter;
use proptest::collection::vec;
use proptest::prelude::{Just, Strategy, any, prop_oneof};
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::watch;
use tokio::time::sleep;

use super::Step::{
    self, Away, Call, Cancel, Censors, Cut, Draft, DraftAside, EndWork, Erase, Fail, Finish, Form,
    Hear, HearAll, Overload, Pass, PhoneCancelAll, PhoneCancelRun, PhoneDraft, PhonePlan,
    PhonePrompt, PhoneRemove, PhoneReopens, PhoneRewind, PhoneThinking, PickThinking, PlugIn,
    Remove, Rest, Restart, Rewind, Run, RunAll, Say, Tick, TogglePlan, Type, TypeCompact, Unplug,
    Wait,
};
use super::desk::{
    A_TICK, A_WHILE, DRAFT_KEY, Desk, Fate, HOST_STILL_RUNS, MAX_ROUNDS, MAY_HAVE_RUN, NEVER_WOKEN,
    OWN_PROMPT, PANEL_NOT_EMPTY, Phone, Prompt, WOKEN_UNDER_A_HOLD, Words, open_run,
    transcript_words, words_of,
};
use super::process::KNOWN_MODEL;
use super::script::{Script, stack};
use super::{
    CASES_VAR, Feed, MAX_SHRINKS, MAX_STEPS, PICKS, SEED_VAR, TRACE_VAR, TURNS, any_feed,
    on_one_thread,
};
use crate::agent::notes::HOST_RESTARTED;
use crate::agent::remote::{Left, RemoteTab};
use crate::agent::shared_queue::{QueuedInput, Work as Queued};
use crate::agent::tui_subscriber;
use crate::app::tests::enter_runtime;
use crate::app::{App, Client, QueuedMessage, session};
use crate::event_loop::open_again;
use crate::reopen::Lives;
use crate::{AppSession, TabLeft};

const CASES: u32 = 100;
const SEED: u64 = 17;
const SHELL_LINE: &str = "! true";
const LEVELS: [&str; 2] = ["off", "high"];
/// A part of a round trip.
const A_MOMENT: Duration = Duration::from_millis(70);
/// Longer than a round trip and any wait before a redial or another subscribe.
const A_REST: Duration = Duration::from_secs(6);
/// Past the grace, so the host lets the subscription go.
const LONG: Duration = Duration::from_secs(6 * 60);

/// How the client says that it refused a command itself.
const OFFLINE: &str = "offline";
const COMMAND_FILE: &str = ".maki/commands/greet.md";
const GREET_COMMAND: &str = "/project:greet";
const GREETING: &str = "say hello to";
const GREETED: &str = "world";

const HOST: &str = "box";
const NO_COMMAND: &str = "the test writes a custom command";
const NOT_CONNECTED: &str = "the tab reaches its host";
const NOT_OPENED: &str = "the host opens a session";
const NEVER_NOTICED: &str = "the tab takes the next host for the last one";
const NOT_IN_ONE_PLACE: &str = "times in the chat and the input";
const ERASED_IS_BACK: &str = "stands in the input, though the user has no such draft";
const LOST_UNTOLD: &str = "was picked, went with the host, and nobody said so";
const RUNS_BY_ITSELF: &str = "the next host runs by itself what waited";
const NEVER_RESTS: &str = "it never comes to rest";
const OUT_OF_TURN: &str = "the prompts ran in another order than they were typed";
const OTHER_CONFIG: &str = "the host has other settings than the tab";
const OTHER_DRAFT: &str = "the host has another draft than the tab";
const LEFT_IN_THE_DRAFT: &str = "it ran, and the draft still has";
const LEFT_BEHIND: &str = "a session of another host left files here";
const WOKEN_BY_A_LOST_RESULT: &str = "a result that went with its host started a run";
const HOST_OUTLIVED: &str = "the work of a host that is gone goes on";
/// More turns than a call takes from its receipt to the end of its run.
const RACES: u8 = 40;

fn any_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        10 => Just(Type),
        1 => Just(TypeCompact),
        2 => PICKS.prop_map(Remove),
        5 => Just(Cancel),
        2 => PICKS.prop_map(Rewind),
        2 => Just(Draft),
        1 => Just(Erase),
        1 => Just(DraftAside),
        1 => PICKS.prop_map(PickThinking),
        2 => Just(TogglePlan),
        2 => Just(Form),
        4 => Just(PhonePrompt),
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
    tab: Desk,
    /// The way of the tab to its host.
    remote: Arc<RemoteHost>,
    /// The thinking level the user picked last, unless the phone set one since or it went with
    /// its host.
    picked: Option<&'static str>,
    ran_before: HashSet<QueueItemId>,
    /// Those of them whose run ended.
    ended_before: HashSet<QueueItemId>,
    script: Script,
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
        let (script, censor) = (Script::default(), Censor::default());
        let folder = dir.path().canonicalize().expect(NO_COMMAND);
        let host = Arc::new(LocalHost::new(HostParams {
            settings: HostSettings {
                folder: Some(folder),
                ..feed.settings()
            },
            ..HostParams::new(Arc::new(stack(&script, &censor)), storage)
        }));
        let open = new_session(None, dir.path());
        let session = host.open(open).await.expect(NOT_OPENED).id;
        let phone = Phone::attach(&host, session.clone()).await;
        let pipes = Pipes::new(host.clone(), latency);
        let laptop = Laptop::new();
        let (app, tab, remote) = open_tab(pipes.clone(), &session, dir.path(), &laptop).await;
        Self {
            pipes,
            host,
            session,
            tab: Desk::new((Box::new(app), tab), phone, (&script, &censor), true),
            remote,
            picked: None,
            ran_before: HashSet::new(),
            ended_before: HashSet::new(),
            script,
            dir,
            laptop,
        }
    }

    fn unplug(&self) {
        self.pipes.unplug(io::ErrorKind::ConnectionRefused);
    }

    async fn take(&mut self, step: Step) -> Checked {
        let tab = &mut self.tab;
        match step {
            // A form has the keys, and takes the Enter for a yes. What waits in the input
            // would make way for the command.
            TypeCompact if tab.app.any_overlay_open() || boxed(&tab.app).next().is_some() => {}
            PickThinking(nth) => {
                let level = LEVELS[usize::from(nth) % LEVELS.len()];
                tab.app.pick_thinking(level)?;
                self.picked = Some(level);
            }
            TogglePlan => tab.press(KeyCode::Tab),
            PhoneThinking(nth) => {
                // `None` takes the choice back, and no app shows a level like that.
                let thinking = pick(nth, LEVELS.len()).filter(|_| nth % 2 == 0);
                let thinking = thinking.map(|at| LEVELS[at].to_owned());
                let change = ConfigChange::Thinking { thinking };
                tab.phone.send(Command::Config { change });
                self.picked = None;
            }
            PhonePlan => {
                let mode = Mode::Plan { path: None };
                let change = ConfigChange::Mode { mode };
                tab.phone.send(Command::Config { change });
            }
            Cut => self.pipes.cut(),
            Unplug => self.unplug(),
            PlugIn => self.pipes.plug_in(),
            Away => {
                self.unplug();
                sleep(LONG).await;
                self.pipes.plug_in();
            }
            Restart => {
                self.unplug();
                self.end_host().await?;
                if !self.is_stored() && self.tab.rewound {
                    // A rewind took the file, and a tab that did not hear of it takes the
                    // session for deleted.
                    self.phone_reopens().await?;
                }
                self.pipes.plug_in();
                self.start_over().await?;
            }
            PhoneReopens => {
                self.unplug();
                self.end_host().await?;
                self.phone_reopens().await?;
                self.pipes.plug_in();
                self.start_over().await?;
            }
            Tick => sleep(A_MOMENT).await,
            Wait => sleep(A_WHILE).await,
            Hear => {
                tab.hear();
            }
            HearAll => {
                while tab.hear() {}
                tab.pass();
            }
            Pass => tab.pass(),
            Rest => while self.catch_up(A_REST).await? {},
            _ => tab.take(step).await?,
        }
        // A client binds its dropped stream again within the grace.
        self.tab.phone.look().await;
        Ok(())
    }

    /// While the link is cut, so the tab hears of no end. A host that dies tells none.
    async fn end_host(&mut self) -> Checked {
        let view = self.tab.phone.look().await;
        let config = view.config.as_ref();
        let thinking = config.and_then(|config| config.thinking.clone());
        self.picked = self
            .picked
            .filter(|picked| thinking.as_deref() == Some(*picked));
        let runs = view.root.runs.clone();
        self.check_rerun(&runs)?;
        let mut transcript = self.tab.phone.view.root.transcript.iter();
        self.tab.compacted |= transcript.any(|told| told.message.compaction.is_some());
        for record in &runs {
            let items = record.cause.items();
            self.ran_before.extend(items.iter().cloned());
            if record.ended.is_some() {
                self.ended_before.extend(items.iter().cloned());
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

    fn check_rerun(&self, runs: &[RunRecord]) -> Checked {
        let mut items = runs.iter().flat_map(|record| record.cause.items());
        let again = items.find(|item| self.ran_before.contains(item));
        ensure(again.is_none(), || {
            format!("{again:?} ran on the host before already")
        })
    }

    fn is_stored(&self) -> bool {
        let id = self.session.0.parse().expect(NOT_OPENED);
        AppSession::exists(id, &StateDir::from_path(self.dir.path().to_path_buf()))
    }

    async fn phone_reopens(&mut self) -> Checked {
        let is_stored = self.is_stored();
        // The phone knows no settings of the tab.
        self.picked = self.picked.filter(|_| is_stored);
        let resume = if is_stored {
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

    /// What the event loop does as the tab notices that its host ended.
    async fn start_over(&mut self) -> Checked {
        let mut rounds = 0..MAX_ROUNDS;
        while !self.tab.is_finished() && rounds.next().is_some() {
            sleep(A_MOMENT).await;
            while self.tab.hear() {}
        }
        while self.tab.hear() {}
        let before = self.tab.take_tab();
        ensure(before.is_finished() && before.starts_over(), || {
            NEVER_NOTICED.into()
        })?;
        let aside = self.tab.aside();
        let is_stored = self.is_stored();
        let app = &mut self.tab.app;
        if !is_stored {
            // No file has the settings of a blank session, so the next host gets what its tab
            // heard of.
            let shown = app.state.config.thinking.as_deref();
            let is_shown = |picked: &&str| shown == Some(*picked);
            let is_kept = self.picked.as_ref().is_none_or(is_shown);
            let is_told = app
                .flash_text()
                .is_some_and(|it| it.contains(HOST_RESTARTED));
            ensure(is_kept || is_told, || {
                format!("{:?} {LOST_UNTOLD}", self.picked)
            })?;
            self.picked = self.picked.filter(is_shown);
        }
        app.awaits_reopen();
        let had: Words = boxed(app).collect();
        let left = TabLeft {
            draft: Default::default(),
            ..app.tab_left()
        };
        let remote = &self.remote;
        let opened = open_again(
            Arc::clone(remote) as _,
            Arc::clone(remote) as _,
            left,
            Lives::default(),
        );
        let opened = opened.await;
        let (first, _) = opened.map_err(|error| error.to_string())?;
        let client = self.laptop.client(self.remote.link());
        let (app, tab) = first.take_over(client, app);
        self.tab.go_on_in(app, tab);
        self.check_box(&had, &aside)?;
        self.follow_reopened().await;
        Ok(())
    }

    /// Nobody pressed Enter yet. The input `had` some of it before, and has what was typed
    /// `aside` too.
    fn check_box(&self, had: &Words, aside: &Words) -> Checked {
        let app = &self.tab.app;
        let view = app.told();
        let mut causes = view.root.runs.iter().map(|record| &record.cause);
        let is_quiet = causes.all(|cause| *cause == RunCause::Wake) && view.queue.is_empty();
        ensure(is_quiet, || RUNS_BY_ITSELF.into())?;
        let told = transcript_words(view);
        for Prompt { text, .. } in &self.tab.prompts {
            let there = told.iter().cloned().chain(boxed(app));
            let times = there.filter(|word| word == text).count();
            // A rewind puts a prompt into the input that the host may have all the same. And the
            // user can go on with one that stands there, while the host still has it as it was.
            let is_fine = times < 2 || self.tab.rewound || had.contains(text);
            ensure(is_fine, || format!("{text} is {times} {NOT_IN_ONE_PLACE}"))?;
        }
        let there: Words = boxed(app).collect();
        for word in aside {
            let times = there.iter().filter(|it| *it == word).count();
            ensure(times == 1, || {
                format!("{word} is {times} {NOT_IN_ONE_PLACE}")
            })?;
        }
        let mut new = there.iter().filter(|word| !had.contains(word));
        // Behind a draft that he never heard of himself the host can have put what waited.
        let has_waited = new.clone().any(|word| word.starts_with(OWN_PROMPT));
        let back = new.find(|word| word.chars().all(|key| key == DRAFT_KEY));
        ensure(has_waited || back.is_none(), || {
            format!("{back:?} {ERASED_IS_BACK}: {there:?}")
        })
    }

    async fn follow_reopened(&mut self) {
        let tab = &mut self.tab;
        tab.phone = Phone::attach(&self.host, self.session.clone()).await;
        // One may have begun as the host went, and a summary landed.
        for told in &tab.phone.look().await.root.transcript {
            self.ran_before.insert(QueueItemId(told.id.0.clone()));
            tab.compacted |= told.message.compaction.is_some();
        }
        for prompt in tab.prompts.iter_mut().filter(|prompt| !prompt.by_tab) {
            prompt.doom(Fate::Dropped);
        }
    }

    /// Lets all behind the tab run for `time`, and the tab hear what comes of it.
    /// `false` if that was nothing.
    async fn catch_up(&mut self, time: Duration) -> Result<bool, String> {
        sleep(time).await;
        let tab = &mut self.tab;
        tab.phone.look().await;
        let mut moved = false;
        while tab.hear() {
            moved = true;
            tab.note_sent();
            tab.check()?;
        }
        tab.pass();
        tab.note_sent();
        tab.check()?;
        Ok(moved)
    }

    /// The link is back, the model answers, no form is open, and all work is done.
    async fn settle(&mut self) -> Checked {
        self.tab.app.close_all_overlays();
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
                self.tab.check_let_go()?;
                // It still takes a prompt, whatever it went through.
                self.tab.type_prompt();
                self.tab.note_sent();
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
        let tab = &mut self.tab;
        let Some(open) = open_run(tab.phone.look().await) else {
            return Ok(());
        };
        let items = open.cause.items();
        let is_left = tab.left_runs.contains(&open.run)
            || !items.is_empty() && items.iter().all(|item| tab.left_items.contains(item));
        ensure(!is_left, || {
            format!("{open:?} goes on, though the user stopped it")
        })
    }

    async fn check_settled(&mut self) -> Checked {
        let mut fresh = Watch::attach(&*self.host, &self.session, tui_subscriber()).await;
        self.catch_up(A_WHILE).await?;
        fresh.ready();
        let view = &fresh.view;
        let mut causes = view.root.runs.iter().map(|record| &record.cause);
        self.tab.compacted |= causes.any(|cause| matches!(cause, RunCause::Compact { .. }));
        self.tab.check_settled(view, &self.ran_before)?;
        self.check_rerun(&view.root.runs)?;
        let app = &self.tab.app;
        let shown = Some(self.tab.queue.shown_config());
        ensure(shown == view.config, || {
            format!("{OTHER_CONFIG}: {:?}, not {shown:?}", view.config)
        })?;
        let thinking = view.config.as_ref().and_then(|it| it.thinking.as_deref());
        let is_kept = self.picked.is_none() || self.picked == thinking;
        ensure(is_kept, || {
            format!("the user picked {:?}, not {thinking:?}", self.picked)
        })?;
        let draft = app.draft().text;
        ensure(self.tab.is_known_draft(&view.draft), || {
            format!("{OTHER_DRAFT}: {:?}, not {draft:?}", view.draft)
        })?;
        let config = Some(app.state.config.clone());
        ensure(config == view.config, || {
            format!("{OTHER_CONFIG}: {:?}, not {config:?}", view.config)
        })?;
        self.laptop.check().await?;
        self.check_prompts(view)
    }

    /// No prompt ran twice or went with a host.
    fn check_prompts(&self, view: &SessionView) -> Checked {
        let tab = &self.tab;
        let told = transcript_words(view);
        let draft = tab.app.input_box.buffer.value();
        for prompt in &tab.prompts {
            let text = &prompt.text;
            let times = told.iter().filter(|word| *word == text).count();
            ensure(times < 2, || format!("{text} ran {times} times: {told:?}"))?;
            let is_drafted = words_of(&view.draft).any(|word| word == *text);
            // The box of the tab is the user's, and a rewind puts a prompt there.
            let is_his = tab.rewound || draft.contains(text);
            ensure(is_his || times == 0 || !is_drafted, || {
                format!("{LEFT_IN_THE_DRAFT} {text}: {:?}", view.draft)
            })?;
            ensure(times == 0 || !prompt.told, || {
                format!("{text} ran, though the user was told that it did not")
            })?;
            let has_ended = prompt.items.iter().any(|it| self.ended_before.contains(it));
            let is_owed =
                prompt.by_tab && prompt.fate.is_none() && !(has_ended || is_his || tab.compacted);
            ensure(!is_owed || times == 1, || {
                format!("{text} is lost with a host: {told:?}")
            })?;
        }
        let own = told.iter().filter_map(|word| word.strip_prefix(OWN_PROMPT));
        let own: Vec<u64> = own.filter_map(|nth| nth.parse().ok()).collect();
        ensure(tab.rewound || own.is_sorted(), || {
            format!("{OUT_OF_TURN}: {told:?}")
        })
    }
}

/// The prompts that stand in the input of `app`.
fn boxed(app: &App) -> impl Iterator<Item = String> {
    words_of(app.input_box.buffer.value())
}

/// The tab's own, but for the questions, which no step answers.
fn policy() -> Policy {
    Policy {
        questions: QuestionMode::Excluded,
        ..session::policy()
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

fn known_model() -> StartConfig {
    StartConfig {
        model: Some(KNOWN_MODEL.into()),
        ..StartConfig::default()
    }
}

/// The machine of the user, which runs no session.
pub(super) struct Laptop {
    storage: StateDir,
    writer: StateWriter,
    dir: TempDir,
}

impl Laptop {
    pub(super) fn new() -> Self {
        let dir = state_dir();
        let _elsewhere = enter_runtime();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        Self {
            writer: StateWriter::new(storage.clone()),
            storage,
            dir,
        }
    }

    pub(super) fn client(&self, link: watch::Receiver<LinkState>) -> Client {
        Client {
            host: Some(HOST.into()),
            own_host: None,
            link,
            storage: self.storage.clone(),
            state_writer: self.writer.clone(),
            ui_config: UiConfig::default(),
            input_history_size: DEFAULT_INPUT_HISTORY_SIZE,
            picker_memory: Arc::default(),
        }
    }

    pub(super) async fn check(&self) -> Checked {
        self.writer.flush().await;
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
    let opened = RemoteTab::open(
        Arc::clone(&remote) as _,
        Arc::clone(&remote) as _,
        session.clone(),
    );
    let (tab, view) = opened.await.expect(NOT_CONNECTED);
    let app = tab.app(cwd, view, laptop.client(remote.link()));
    (app, tab, remote)
}

/// Plays `steps` and checks the world after each, then looks at the end of it.
fn play_until(
    feed: Feed,
    latency: Duration,
    steps: &[Step],
    end: impl AsyncFnOnce(Wire) -> Checked,
) -> Checked {
    on_one_thread(async {
        let mut wire = Wire::new(feed, latency).await;
        for (at, step) in steps.iter().enumerate() {
            trace(format!("{step:?}"));
            let taken = wire.take(*step).await.and_then(|()| {
                wire.tab.note_sent();
                wire.tab.check()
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
#[test_case(Feed::Kept, &[PhonePrompt, Rest, Cancel, Wait, PhonePrompt, Draft, Type, Cut, Rewind(0)] ; "a_rewind_ahead_of_a_prompt_the_link_took")]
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
#[test_case(Feed::Kept, &[Type, Rest, Censors, Type, Call(MovedTask), Rest] ; "a_prompt_a_plugin_dropped_whose_run_goes_on")]
#[test_case(Feed::Kept, &[Type, Rest, Censors, Type, Call(Quick), Rest, Restart] ; "a_restart_behind_a_prompt_a_plugin_dropped")]
#[test_case(Feed::Kept, &[Type, Restart, PhonePrompt, Rest, Rewind(0)] ; "a_rewind_over_a_prompt_a_restart_left_in_the_box")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, Draft, Draft, Rest, Unplug, Erase, Restart] ; "a_draft_edited_as_the_host_restarts")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, Draft, Rest, Unplug, Erase, Restart] ; "a_draft_taken_out_as_the_host_restarts")]
#[test_case(Feed::Kept, &[Type, Rest, Call(MovedTask), Rest, DraftAside, Draft, Restart] ; "a_word_to_a_subagent_as_the_host_restarts")]
#[test_case(Feed::Kept, &[PickThinking(0), Run(7), Restart] ; "a_level_picked_in_a_blank_tab_as_the_host_restarts")]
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
        while self.tab.hear() {}
        self.tab.note_sent();
    }

    fn flash(&self) -> &str {
        self.tab.app.flash_text().unwrap_or_default()
    }

    async fn said(&self) -> Vec<String> {
        let view = self.tab.phone.fold().await;
        let transcript = view.root.transcript.iter();
        transcript
            .filter_map(|told| told.message.user_text().map(str::to_owned))
            .collect()
    }

    async fn runs(&self) -> usize {
        self.tab.phone.fold().await.root.runs.len()
    }

    async fn is_woken(&self) -> bool {
        let root = self.tab.phone.fold().await.root;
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
            let view = wire.tab.phone.fold().await;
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
        let taken = wire.tab.prompts[1].text.clone();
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
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        wire.tab.leave().await;
        drop(wire.tab.phone);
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

/// [`Desk`] looks at the tab after each event of it.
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
            let root = wire.tab.phone.fold().await.root;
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

/// The host gets what was typed, and knows its commands itself.
#[test]
fn a_command_goes_out_as_it_was_typed() {
    wired(NO_LATENCY, &[], async |mut wire| {
        let typed = format!("{GREET_COMMAND} {GREETED}");
        wire.tab.queue.push(QueuedInput {
            work: Queued::Prompt(QueuedMessage {
                text: typed,
                images: Vec::new(),
            }),
            drawn: false,
        });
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
        async |mut wire| {
            let sent = wire.tab.prompts[1].text.clone();
            wire.tab.queue.close();
            let Left { notes, is_told, .. } = wire.tab.leave().await;
            ensure(notes.is_empty() && is_told, || {
                format!("the user is told {notes:?}")
            })?;
            sleep(A_REST).await;
            let view = wire.tab.phone.fold().await;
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
        let lost = wire.tab.prompts[1].text.clone();
        let Left { notes, is_told, .. } = wire.tab.leave().await;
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
            let draft = wire.tab.app.input_box.buffer.value();
            ensure(draft == wire.tab.prompts[0].text, || {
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
                wire.tab.note_sent();
            }
            let cut = wire.tab.prompts[1].text.clone();
            let typed = wire.tab.prompts[2].text.clone();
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
            wire.tab.type_command(SHELL_LINE);
            for step in [Tick, Unplug, Rest, PlugIn, Rest] {
                wire.take(step).await?;
            }
            let ran = wire.tab.phone.fold().await.shells;
            ensure(ran.is_empty(), || format!("it ran late: {ran:?}"))?;
            let told = wire.tab.app.main_chat().last_message_text().to_owned();
            let is_told = told.starts_with(SHELL_LINE) && told.contains(MAY_HAVE_RUN);
            ensure(is_told, || format!("the user is told {told:?}"))
        },
    );
}

/// One prompt runs and one waits as the host restarts. The next host has the session with
/// the first, and the input has the second. Nothing of it runs by itself.
#[test_case(&[Type, Rest, Finish, Rest, Type, Rest, Say, Type, Rest], &[Restart] ; "once")]
#[test_case(&[Type, Rest, Finish, Rest, Type, Rest, Say, Type, Rest], &[Restart, Restart, Restart] ; "three_times")]
#[test_case(&[Type, Rest, Say, Type, Rest], &[Restart] ; "before_the_first_answer")]
#[test_case(&[Type, Rest, Say, Type, Rest], &[PhoneReopens, Rest] ; "that_another_client_has_opened_already")]
#[test_case(&[Type, Tick, Tick, Tick, Unplug, Type], &[Restart] ; "typed_as_the_host_was_away")]
#[test_case(&[Type, Rest, Finish, Rest, TypeCompact, Type, Rest], &[Restart] ; "behind_a_compaction")]
fn a_prompt_that_waits_is_in_the_input_after_a_restart(sent: &[Step], restarts: &[Step]) {
    for latency in [NO_LATENCY, REMOTE_LATENCY] {
        wired(latency, sent, async |mut wire| {
            for step in restarts {
                wire.take(*step).await?;
                wire.tab.note_sent();
                wire.tab.check()?;
            }
            let view = wire.tab.phone.fold().await;
            let there = transcript_words(&view).into_iter();
            let there: Words = there
                .chain(boxed(&wire.tab.app))
                .filter(|word| word.starts_with(OWN_PROMPT))
                .collect();
            let typed: Words = wire.tab.prompts.iter().map(|it| it.text.clone()).collect();
            ensure(there == typed, || {
                format!("{there:?} are there, typed {typed:?}")
            })?;
            wire.settle().await
        });
    }
}

/// What a session on another host had queued as another client closed it is in its file, and
/// the user hears that it did not run. A tab that was away has the session opened again
/// instead, see [`a_prompt_that_waits_is_in_the_input_after_a_restart`].
#[test]
fn a_prompt_of_a_session_that_is_closed_is_told() {
    let steps = [Type, Rest, Say, Type, Rest];
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        let closed = wire.host.close(wire.session.clone()).await;
        closed.map_err(|error| error.to_string())?;
        wire.hear_for(A_WHILE).await;
        let [ran, queued] = &wire.tab.prompts[..] else {
            return Err("two were typed".into());
        };
        ensure(!ran.told && queued.told, || {
            format!("the user is told {:?}", wire.flash())
        })?;
        let left = wire.tab.app.queue.tab.panel_len(wire.tab.app.told());
        ensure(left == 0, || PANEL_NOT_EMPTY.into())
    });
}

/// He quits before the next host gave the session back.
#[test]
fn a_tab_that_leaves_a_host_that_restarted_says_what_went_with_it() {
    let steps = [Type, Rest, Finish, Rest, Type, Rest, Say, Type, Rest];
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        wire.unplug();
        let gone = wire.host.delete(wire.session.clone()).await;
        gone.map_err(|error| error.to_string())?;
        wire.pipes.plug_in();
        wire.hear_for(A_REST).await;
        ensure(wire.tab.is_finished(), || NEVER_NOTICED.into())?;
        let queued = wire.tab.prompts[2].text.clone();
        let Left { notes, is_told, .. } = wire.tab.leave().await;
        ensure(!is_told, || "the host has none of it any more".into())?;
        let told = notes.iter().filter(|note| note.contains(&queued)).count();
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
    HostRefuses,
}

/// Only then does the tab's stream end, and the user hears of what he typed since.
#[test_case(Over::Closed ; "closed_by_another_client")]
#[test_case(Over::HostRefuses ; "a_host_that_lets_nobody_in")]
fn a_session_that_is_over_ends_the_tab(over: Over) {
    let steps = [Type, Rest, Finish, Rest];
    wired(REMOTE_LATENCY, &steps, async |mut wire| {
        if over == Over::HostRefuses {
            wire.unplug();
            wire.hear_for(A_TICK).await;
        }
        let session = wire.session.clone();
        let ended = match over {
            Over::Closed => wire.host.close(session).await.map(drop),
            Over::HostRefuses => Ok(()),
        };
        ended.map_err(|error| error.to_string())?;
        wire.tab.type_prompt();
        wire.tab.note_sent();
        match over {
            Over::HostRefuses => wire.pipes.unplug(io::ErrorKind::PermissionDenied),
            Over::Closed => wire.pipes.plug_in(),
        }
        wire.hear_for(A_WHILE).await;
        ensure(wire.tab.is_finished(), || "the tab goes on".into())?;
        let lost = &wire.tab.prompts[1];
        ensure(lost.told, || {
            format!(
                "{} is lost, and the user is told {:?}",
                lost.text,
                wire.flash()
            )
        })
    });
}
