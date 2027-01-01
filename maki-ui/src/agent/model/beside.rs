//! Tabs of another machine, over the real wire. Some sit beside a local tab on the same
//! session, which moves as [`World`] has it. What the two draw must be the same, but for
//! what only one of them saw or can say. The others go through what a user far away does.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::mem;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::KeyCode;
use maki_acp::testing::{Pipes, REMOTE_LATENCY};
use maki_agent::channel::try_recv;
use maki_agent::tools::MAIN_TASK_ID;
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, ConfigChange, HostInfo, HostLink, LinkState,
    ListFilter, OpenSession, SameProcess, SessionApi, SessionId, SessionInfo, SessionSummary,
    SessionTotals, StartConfig, SubscribeRequest, Subscription, SubscriptionId,
};
use maki_providers::Message;
use maki_server::testing::sessions::Kind::{Batch, Held, Moved, MovedTask, Quick, Session, Task};
use maki_server::testing::sessions::{Checked, Hunt, ensure, traced};
use maki_server::testing::{
    ScriptedProvider, Turn, Watch, guarded_call, local_host, scripted_host,
};
use maki_server::{AttachingHost, HostSettings, LocalHost};
use maki_storage::StateDir;
use maki_storage::sessions::StoredMode;
use proptest::collection::vec;
use proptest::strategy::Strategy;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::{Instant, sleep};

use super::Feed;
use super::Step::{
    self, Call, EndWork, Fail, Finish, ForgetTask, Form, Overload, PhonePrompt, Reload, Rest,
    Rewind, Say, Type, TypeCompact,
};
use super::wire::{KNOWN_MODEL, Laptop, open_tab};
use super::world::{A_WHILE, CWD, World};
use super::{CASES_VAR, MAX_SHRINKS, MAX_STEPS, SEED_VAR, play_until, quiet_step};
use crate::agent::host::DROPPED_ON;
use crate::agent::remote::{DELETED, NOT_REOPENED, RemoteTab};
use crate::agent::{CLIENT_NAME, tui_subscriber};
use crate::app::elsewhere::policy;
use crate::app::tests::drawn_chats;
use crate::app::{App, Attention, Mode, Msg};
use crate::components::keybindings::key::{FORK, POP_QUEUE};
use crate::components::{Action, Status, key};
use crate::event_loop::{RunNotificationState, follow_host};

const CASES: u32 = 30;
const SEED: u64 = 19;
/// Room for all a case says, so nothing is scrolled away.
const SCREEN: (u16, u16) = (100, 120);
/// Past a few round trips and the pace of what live bodies tell.
const A_MOMENT: Duration = Duration::from_secs(2);
/// Past the wait ahead of a redial.
const A_REST: Duration = Duration::from_secs(10);
const A_FRAME: Duration = Duration::from_millis(16);
/// So long that the chat of it scrolls on [`SMALL_SCREEN`].
const LONG_PROMPT: usize = 200;
const SMALL_SCREEN: (u16, u16) = (100, 30);
/// Over the chat, a few rows up.
const SCROLL: (u16, u16, i32) = (1, 1, 3);
const SCROLLED: &str = "auto-scroll paused";
const SPINS: &str = "*";
/// What starts the line over the input box, or in place of it, and the panel of the
/// prompts that wait.
const BELOW: [&str; 2] = ["\u{2500}\u{2500}", "\u{256d} Queue"];
const HALVES: [&str; 2] = ["AM", "PM"];
const IS_BILL: [char; 3] = ['\u{2191}', '\u{2193}', '$'];
const UNANNOUNCED: &str = "you> for ";
/// The live row of a subagent's call has no summary, a stored one that of its tool.
const NAMED_BY_THE_CALL: &str = "work> work";
const NAMELESS: &str = "work>";
const OF_ONE_SCREEN: &str = "it changes one screen alone";
const NO_SCREEN: &str = "a screen in memory takes every frame";
const NO_TASK: &str = "the app lists its own tasks";
const ACTS_HERE: &str = "a tab on another host asks its own machine for something";
const NOTHING_ASKED: &str = "the command asks the host for a session";
const NOT_OPENED: &str = "the host opens a session";
const CALL: &str = "toolu_1";
const FIRST: &str = "do the thing";
const SECOND: &str = "and the docs too";
const REPLY: &str = "done and dusted";
const NEXT_REPLY: &str = "the docs say so";
const LAST_REPLY: &str = "nothing else to do";
const GUARDED_RAN: &str = "ran";
const HOLD_TOOL: &str = "hold";
const QUESTION_TOOL: &str = "question";
const PICKED: &str = "Blue";
const TYPED: &str = "a sunset";
const NEWER: &str = "speaks a newer wire than this maki";
const STILL_ON: &str = "the tab goes on with a session its host does not tell";
const NEVER_BACK: &str = "the tab let go of a session its host has stored";
const OTHER_SCREEN: &str = "draws another screen than the local tab";
const PLAN: &str = "# Plan\n\nFix the parser\n";
const PLAN_STEP: &str = "Fix the parser";
const PLAN_FORM: &str = "Plan complete";
const PLAN_PROMPT: &str = "Implement the plan at";
const NO_PLAN: &str = "plan mode has a file to plan in";

/// What runs the sessions.
trait Runs: Send + Sync {
    fn api(&self) -> &LocalHost;
}

impl Runs for AttachingHost {
    fn api(&self) -> &LocalHost {
        self.api()
    }
}

impl Runs for LocalHost {
    fn api(&self) -> &LocalHost {
        self
    }
}

/// A host as `maki serve` offers it, which can restart.
struct Served {
    runs: Mutex<Arc<dyn Runs>>,
    /// The answer to whoever subscribes.
    refuses: Mutex<Option<ApiError>>,
}

impl Served {
    fn new(runs: Arc<dyn Runs>) -> Self {
        Self {
            runs: Mutex::new(runs),
            refuses: Mutex::default(),
        }
    }

    fn now(&self) -> Arc<dyn Runs> {
        Arc::clone(&self.runs.lock().unwrap())
    }

    /// The process on `storage` exits, and the next one answers from `script`.
    fn restart(&self, storage: &Path, script: Vec<Turn>) {
        let storage = StateDir::from_path(storage.to_path_buf());
        let provider = ScriptedProvider::new(script);
        let next = Arc::new(local_host(provider, storage, HostSettings::default()));
        *self.runs.lock().unwrap() = next;
    }
}

#[async_trait]
impl SessionApi for Served {
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        self.now().api().open(req).await
    }

    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        self.now().api().list(filter).await
    }

    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        self.now().api().send(sub, key, cmd).await
    }

    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        if let Some(error) = self.refuses.lock().unwrap().clone() {
            return Err(error);
        }
        self.now().api().subscribe(req).await
    }

    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        self.now().api().detach(sub).await
    }

    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        self.now().api().close(id).await
    }

    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        self.now().api().delete(id).await
    }

    fn info(&self) -> HostInfo {
        self.now().api().info()
    }
}

/// A user on another machine, on one session of a host.
struct Seat {
    app: App,
    tab: RemoteTab,
    api: Arc<dyn SessionApi>,
    link: Arc<dyn HostLink>,
    notifications: RunNotificationState,
    laptop: Laptop,
    /// What the event loop would open, see [`Action::OpenElsewhere`].
    opens: Vec<(OpenSession, Option<String>)>,
}

impl Seat {
    async fn beside(world: &World) -> Self {
        let host = Arc::new(Served::new(Arc::clone(&world.phone.host) as _));
        let session = SessionId(world.tab.app.state.session.id.to_string());
        let pipes = Pipes::new(host, REMOTE_LATENCY);
        Self::at(pipes, &session, CWD.as_ref()).await
    }

    async fn at(pipes: Arc<Pipes>, session: &SessionId, cwd: &Path) -> Self {
        let laptop = Laptop::new();
        let (app, tab, remote) = open_tab(pipes, session, cwd, &laptop).await;
        Self {
            app,
            tab,
            api: Arc::clone(&remote) as _,
            link: remote,
            notifications: RunNotificationState::default(),
            laptop,
            opens: Vec::new(),
        }
    }

    /// On `session` of `host` in this process, without a wire.
    async fn here(host: Arc<LocalHost>, session: &SessionId, cwd: &Path) -> Self {
        Self::on(host, Arc::new(SameProcess), session.clone(), cwd).await
    }

    async fn on(
        api: Arc<dyn SessionApi>,
        link: Arc<dyn HostLink>,
        session: SessionId,
        cwd: &Path,
    ) -> Self {
        let (host, way) = (Arc::clone(&api), Arc::clone(&link));
        let opened = RemoteTab::open(host, way, session, cwd.to_path_buf()).await;
        let (tab, view) = opened.expect(NOT_OPENED);
        let laptop = Laptop::new();
        let app = tab.app(cwd, view, laptop.client(link.state()));
        Self {
            app,
            tab,
            api,
            link,
            notifications: RunNotificationState::default(),
            laptop,
            opens: Vec::new(),
        }
    }

    /// What the event loop does about them.
    fn dispatch(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::SendMessage(message) => self.app.send_started(message),
                Action::CancelAgent { run_id } => self.tab.queue.cancel_through(run_id),
                Action::CancelSubagent { tool_use_id } => {
                    self.tab.queue.cancel_subagent(tool_use_id);
                }
                Action::AnswerAsk { ask, answer } => self.tab.queue.answer(ask, answer),
                Action::AnswerForm { ask, answer } => self.tab.queue.answer_form(ask, answer),
                Action::Rewind(cursor) => self.app.send_rewind(cursor),
                Action::Compact(extra) => self.app.queue_compact(extra),
                Action::Btw(question) => {
                    let id = self.tab.queue.btw(question.clone());
                    self.app.open_btw(id, &question);
                }
                Action::OpenElsewhere { request, draft } => self.opens.push((*request, draft)),
                _ => panic!("{ACTS_HERE}"),
            }
        }
    }

    async fn catch_up(&mut self) {
        self.catch_up_for(A_MOMENT).await;
    }

    async fn catch_up_for(&mut self, time: Duration) {
        sleep(time).await;
        while let Ok(update) = try_recv(&mut self.tab.host_rx) {
            let queue = &self.tab.queue;
            let actions = follow_host(&mut self.app, queue, &mut self.notifications, update);
            self.dispatch(actions);
        }
        let due = mem::take(&mut self.app.pending_actions);
        self.dispatch(due);
        let _ = self.app.tick();
        self.app.refresh();
        self.app.sync_host();
    }

    fn press(&mut self, code: KeyCode) {
        let actions = self.app.update(Msg::Key(key(code)));
        self.dispatch(actions);
    }

    async fn type_line(&mut self, line: &str) {
        for typed in line.chars() {
            self.press(KeyCode::Char(typed));
        }
        self.press(KeyCode::Enter);
        self.catch_up().await;
    }

    /// What the panel says waits, and whether another client sent it.
    fn waiting(&self) -> Vec<(String, bool)> {
        let rows = self.app.queue.panel_entries(self.app.told()).into_iter();
        rows.map(|row| (row.text.into_owned(), row.client.is_some()))
            .collect()
    }

    /// The rows of the main chat, as one text.
    fn chat(&mut self) -> String {
        screens(&mut self.app)[MAIN_TASK_ID].join("\n")
    }

    /// What the event loop does about the last request.
    async fn follow_request(&mut self) -> (Self, Option<String>) {
        let (request, draft) = self.opens.pop().expect(NOTHING_ASKED);
        let info = self.api.open(request).await.expect(NOT_OPENED);
        let (api, link) = (Arc::clone(&self.api), Arc::clone(&self.link));
        let mut there = Self::on(api, link, info.id, &info.cwd).await;
        there.catch_up().await;
        (there, draft)
    }

    /// The tab has all a client that comes now is told, reads the same session of it, and
    /// left nothing on its machine.
    async fn check(&self, host: &LocalHost) {
        let session = SessionId(self.app.state.session.id.to_string());
        let mut fresh = Watch::attach(host, &session, tui_subscriber()).await;
        fresh.ready();
        let mut told = fresh.view;
        told.clients.clone_from(&self.app.told().clients);
        assert_eq!(*self.app.told(), told);
        assert_eq!(Some(self.app.session_config()), told.config);
        let texts = |messages: &[Message]| -> Vec<_> {
            let texts = messages
                .iter()
                .map(|it| (it.message_id.clone(), it.first_text_content()));
            texts
                .map(|(id, text)| (id, text.map(str::to_owned)))
                .collect()
        };
        let transcript = told.root.transcript.iter();
        let transcript = transcript.map(|told| Message::clone(&told.message));
        let transcript: Vec<Message> = transcript.collect();
        assert_eq!(texts(self.app.state.session.messages()), texts(&transcript));
        assert!(!self.notifications.waiting_for_drain());
        assert_eq!(self.laptop.check().await, Ok(()));
    }
}

/// The rows of a terminal of `size` with the app on it.
fn drawn(app: &mut App, size: (u16, u16)) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).expect(NO_SCREEN);
    let _ = app.tick();
    let drawn = terminal.draw(|frame| {
        app.view(frame);
    });
    let drawn = drawn.expect(NO_SCREEN).buffer;
    let rows = drawn.content().chunks(usize::from(size.0));
    rows.map(|row| row.iter().map(|cell| cell.symbol()).collect())
        .collect()
}

/// The rows of each tab of the app, and nothing below them.
fn screens(app: &mut App) -> BTreeMap<String, Vec<String>> {
    let _ = drawn_chats(app);
    let tasks = app.task_states().map(|task| task.id.to_string());
    let tabs: Vec<String> = [MAIN_TASK_ID.to_owned()].into_iter().chain(tasks).collect();
    let mut screens = BTreeMap::new();
    for tab in tabs {
        app.focus_task(&tab).expect(NO_TASK);
        let rows = drawn(app, SCREEN).into_iter();
        let rows = rows.take_while(|row| !BELOW.iter().any(|below| row.starts_with(below)));
        let rows = rows.map(|row| timeless(&row));
        screens.insert(tab, rows.filter(|row| !row.is_empty()).collect());
    }
    app.focus_task(MAIN_TASK_ID).expect(NO_TASK);
    let chat = app.main_chat();
    if chat.message_count() == 0 && chat.streaming_text().is_empty() {
        // Any of its tips, over a globe that turns.
        screens.insert(MAIN_TASK_ID.to_owned(), Vec::new());
    }
    screens
}

/// The words of a row but for what the wall clock moves: the frame of its spinner, the
/// second it says and how long a call runs.
fn timeless(row: &str) -> String {
    let is_spinner = |symbol: char| ('\u{2800}'..='\u{28ff}').contains(&symbol);
    let is_age = |word: &str| {
        word.strip_suffix('s')
            .is_some_and(|age| age.parse::<u64>().is_ok())
    };
    let is_time =
        |word: &&str| word.matches(':').count() == 2 || HALVES.contains(word) || is_age(word);
    let words = row.split_whitespace().filter(|word| !is_time(word));
    let words: Vec<_> = words.map(|word| word.replace(is_spinner, SPINS)).collect();
    words.join(" ")
}

/// What a tab that comes late has no way to draw. No event it gets says what an earlier
/// turn billed, and the subagents of the tests commit a prompt they never announce.
fn forget_the_unsaid(screens: &mut BTreeMap<String, Vec<String>>) {
    for row in screens.values_mut().flatten() {
        let words = row.split_whitespace();
        let words: Vec<_> = words.filter(|word| !word.contains(IS_BILL)).collect();
        *row = words.join(" ").replace(NAMED_BY_THE_CALL, NAMELESS);
    }
    for rows in screens.values_mut() {
        rows.retain(|row| !row.starts_with(UNANNOUNCED));
    }
}

fn ensure_alike(
    who: &str,
    local: BTreeMap<String, Vec<String>>,
    remote: BTreeMap<String, Vec<String>>,
) -> Checked {
    for tab in local.keys().chain(remote.keys()) {
        let (local, remote) = (local.get(tab), remote.get(tab));
        ensure(local == remote, || {
            format!("{who} {OTHER_SCREEN} in {tab}: {remote:#?}, not {local:#?}")
        })?;
    }
    Ok(())
}

/// One that was there from the start hears each event, as the local tab does. One that
/// comes later gets only where all of it led. If that is less than what is on screen, it
/// draws what a local tab does that opens the session again.
#[test_case(false, &[Type, Rest, Say] ; "a_reply_that_streams")]
#[test_case(false, &[Type, Rest, Say, Finish, Rest] ; "a_prompt_and_its_reply")]
#[test_case(false, &[Type, Rest, Call(Quick), Rest, Finish, Rest] ; "a_call")]
#[test_case(false, &[Type, Rest, Call(Held), Rest] ; "a_call_that_runs")]
#[test_case(false, &[Type, Rest, Call(Task), Rest] ; "a_subagent_at_work")]
#[test_case(false, &[Type, Rest, Call(Task), Rest, EndWork(0), Rest, Finish, Rest] ; "a_subagent")]
#[test_case(false, &[Type, Rest, Call(Moved), Rest, Finish, Rest] ; "a_background_call_at_work")]
#[test_case(false, &[Type, Rest, Call(Moved), Rest, Finish, Rest, EndWork(0), Rest, Finish, Rest] ; "a_background_call")]
#[test_case(false, &[Type, Rest, Call(MovedTask), Rest, Finish, Rest, EndWork(0), Rest, Finish, Rest] ; "a_background_subagent")]
#[test_case(true, &[Type, Rest, Call(Moved), Rest, Finish, Rest, EndWork(0), Rest, Finish, Rest, ForgetTask(0), Rest] ; "a_background_call_whose_task_was_deleted")]
#[test_case(false, &[Type, Rest, Call(Batch), Rest, Finish, Rest] ; "a_batch")]
#[test_case(false, &[Type, Rest, Call(Session), Rest, Finish, Rest] ; "a_session_of_a_plugin")]
#[test_case(true, &[Type, Rest, Finish, Rest, TypeCompact, Rest, Finish, Rest, Type, Rest, Finish, Rest] ; "a_compaction")]
#[test_case(false, &[Type, Rest, Finish, Rest, Type, Rest, Finish, Rest, Rewind(0), Rest] ; "a_rewind")]
#[test_case(false, &[Type, Rest, PhonePrompt, Rest, Finish, Rest, Finish, Rest] ; "a_prompt_of_another_client")]
#[test_case(false, &[Type, Rest, Say, Overload, Rest, Say] ; "a_retry")]
#[test_case(true, &[Type, Rest, Say, Fail, Rest] ; "a_run_that_fails")]
fn a_remote_tab_draws_what_a_local_one_does(leaves_rows: bool, steps: &[Step]) {
    let checked = play_until(Feed::Kept, 0, &[], async |mut world| {
        let mut there = Seat::beside(&world).await;
        for step in steps {
            world.take(*step).await?;
            world.note_sent();
            there.catch_up().await;
        }
        world.catch_up(A_MOMENT).await?;
        there.catch_up().await;
        let (local, remote) = (screens(&mut world.tab.app), screens(&mut there.app));
        ensure_alike("one from the start", local, remote)?;
        there.laptop.check().await?;

        let mut late = Seat::beside(&world).await;
        late.catch_up().await;
        if leaves_rows {
            world.take(Reload).await?;
        }
        let (mut local, mut remote) = (screens(&mut world.tab.app), screens(&mut late.app));
        forget_the_unsaid(&mut local);
        forget_the_unsaid(&mut remote);
        ensure_alike("one that came late", local, remote)
    });
    if let Err(why) = checked {
        panic!("{why}\n{}", traced());
    }
}

/// Both are on one session. Either can answer, and only one of them has it carried out.
#[test_case(false ; "answered_in_the_process_of_the_host")]
#[test_case(true ; "answered_far_away")]
fn a_plan_of_the_host_opens_the_form(is_far: bool) {
    let checked = play_until(Feed::Kept, 0, &[], async |mut world| {
        let mut there = Seat::beside(&world).await;
        world.tab.app.set_mode(Mode::Plan);
        world.wanted.mode = Some(StoredMode::Plan);
        let path = world.tab.app.state.plan.path().expect(NO_PLAN);
        fs::write(path, PLAN).expect(NO_PLAN);
        for step in [Type, Rest, Finish, Rest] {
            world.take(step).await?;
            world.note_sent();
        }
        there.catch_up().await;
        for app in [&mut world.tab.app, &mut there.app] {
            assert_eq!(app.attention(), Some(Attention::PlanReady));
            let screen = drawn(app, SCREEN).join("\n");
            for shown in [PLAN_FORM, PLAN_STEP] {
                assert!(screen.contains(shown), "{shown}: {screen}");
            }
        }

        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter] {
            if is_far {
                there.press(code);
            } else {
                assert!(world.tab.app.update(Msg::Key(key(code))).is_empty());
            }
        }
        // The host hands the plan over, then the run asks the plugins for their part of the
        // prompt, which the world answers as it catches up, and then the prompt is there.
        for _ in 0..3 {
            there.catch_up().await;
            world.catch_up(A_MOMENT).await?;
        }
        for app in [&mut world.tab.app, &mut there.app] {
            assert_eq!(app.attention(), None);
            assert_eq!(app.state.mode, Mode::Build);
            assert!(!drawn(app, SCREEN).join("\n").contains(PLAN_FORM));
            let transcript = app.told().root.transcript.iter();
            let said = transcript.filter_map(|told| told.message.user_text());
            assert_eq!(said.filter(|text| text.starts_with(PLAN_PROMPT)).count(), 1);
        }
        there.laptop.check().await
    });
    if let Err(why) = checked {
        panic!("{why}\n{}", traced());
    }
}

/// Plays `steps` on the local tab, with one far away from the start.
fn play(steps: &[Step]) -> Checked {
    play_until(Feed::Kept, 0, &[], async |mut world| {
        let mut there = Seat::beside(&world).await;
        for (at, step) in steps.iter().enumerate() {
            world.take(*step).await?;
            world.note_sent();
            world.catch_up(A_WHILE).await?;
            there.catch_up().await;
            world.catch_up(Duration::ZERO).await?;
            let (local, remote) = (screens(&mut world.tab.app), screens(&mut there.app));
            let alike = ensure_alike("one from the start", local, remote);
            alike.map_err(|why| format!("after step {at}, {step:?}: {why}"))?;
        }
        there.laptop.check().await
    })
}

/// Whoever cuts a call or deletes its task loses the tab of it. On any other screen it
/// stays, and says that it ended. A form belongs to one terminal, and a `/reload` ends the
/// host that the other one is on.
fn is_of_one_screen(step: &Step) -> bool {
    matches!(step, Rewind(_) | ForgetTask(_) | Form | Reload)
}

#[test]
fn a_remote_tab_draws_what_a_local_one_does_in_any_order() {
    let hunt = Hunt {
        cases_var: CASES_VAR,
        seed_var: SEED_VAR,
        cases: CASES,
        seed: SEED,
        max_shrinks: MAX_SHRINKS,
    };
    hunt.run(
        &vec(
            quiet_step().prop_filter(OF_ONE_SCREEN, |step| !is_of_one_screen(step)),
            1..=MAX_STEPS,
        ),
        |steps| play(steps),
        |steps| format!("&{steps:?}"),
    );
}

fn new_session(cwd: &Path, model: Option<&str>) -> OpenSession {
    OpenSession::New {
        id: None,
        cwd: cwd.to_path_buf(),
        policy: policy(),
        config: StartConfig {
            model: model.map(str::to_owned),
            ..StartConfig::default()
        },
        mcp_servers: Vec::new(),
    }
}

/// A host that answers from `script`, and a user far away on a new session of it. Only the
/// host knows its model, unless one is named.
async fn seated(
    script: Vec<Turn>,
    model: Option<&str>,
) -> (Arc<LocalHost>, Arc<Pipes>, Seat, TempDir) {
    let (host, state) = scripted_host(script, HostSettings::default());
    let session = host
        .open(new_session(state.path(), model))
        .await
        .expect(NOT_OPENED);
    let pipes = Pipes::new(host.clone(), REMOTE_LATENCY);
    let seat = Seat::at(Arc::clone(&pipes), &session.id, state.path()).await;
    (host, pipes, seat, state)
}

#[test_case('y', true ; "allowed")]
#[test_case('n', false ; "denied")]
#[tokio::test(start_paused = true)]
async fn a_permission_is_asked_and_answered_far_away(answer: char, runs: bool) {
    let script = vec![guarded_call(CALL), Turn::Text(REPLY)];
    let (host, _pipes, mut there, _state) = seated(script, None).await;
    there.type_line(FIRST).await;
    assert!(there.app.awaiting_input());
    // One that comes now is asked as well.
    let session = SessionId(there.app.state.session.id.to_string());
    let pipes = Pipes::new(host.clone(), REMOTE_LATENCY);
    let mut late = Seat::at(pipes, &session, CWD.as_ref()).await;
    late.catch_up().await;
    assert!(late.app.awaiting_input());

    there.press(KeyCode::Char(answer));
    if !runs {
        there.press(KeyCode::Enter);
    }
    there.catch_up().await;
    late.catch_up().await;
    for seat in [&mut there, &mut late] {
        assert!(!seat.app.awaiting_input());
        assert_eq!(seat.chat().contains(GUARDED_RAN), runs, "{}", seat.chat());
        assert!(seat.chat().contains(REPLY), "{}", seat.chat());
        seat.check(&host).await;
    }
}

/// [`seated`], in the process of the host.
async fn seated_here(script: Vec<Turn>, model: Option<&str>) -> (Arc<LocalHost>, Seat, TempDir) {
    let (host, state) = scripted_host(script, HostSettings::default());
    let session = host
        .open(new_session(state.path(), model))
        .await
        .expect(NOT_OPENED);
    let seat = Seat::here(host.clone(), &session.id, state.path()).await;
    (host, seat, state)
}

/// Said in one go, so neither has an answer as the next one goes out. The list of what was
/// sent is empty again with the answers, as such a host leaves none out.
#[tokio::test(start_paused = true)]
async fn a_tab_of_this_process_opens_by_a_request() {
    let replies = [REPLY, NEXT_REPLY, LAST_REPLY].map(Turn::Text);
    let (host, mut here, _state) = seated_here(replies.into(), None).await;
    for line in [FIRST, SECOND] {
        for typed in line.chars() {
            here.press(KeyCode::Char(typed));
        }
        here.press(KeyCode::Enter);
    }
    here.catch_up().await;
    here.catch_up().await;

    let chat = here.chat();
    let (first, second) = (chat.find(FIRST), chat.find(SECOND));
    assert!(first.is_some() && first < second, "{chat}");
    assert!(chat.contains(REPLY), "{chat}");
    assert!(here.waiting().is_empty());
    here.check(&host).await;
    let left = here.tab.leave().await;
    assert!(left.is_told && left.notes.is_empty());
}

/// Each asks its host for the other session and goes on where it is.
#[test_case(false ; "on_another_host")]
#[test_case(true ; "in_this_process")]
#[tokio::test(start_paused = true)]
async fn a_new_session_and_a_fork_run_on_the_same_host(is_here: bool) {
    let replies = [REPLY, NEXT_REPLY, LAST_REPLY, LAST_REPLY];
    let script = replies.map(Turn::Text).into();
    let (host, mut there, _kept) = if is_here {
        let (host, seat, state) = seated_here(script, Some(KNOWN_MODEL)).await;
        (host, seat, (state, None))
    } else {
        let (host, pipes, seat, state) = seated(script, Some(KNOWN_MODEL)).await;
        (host, seat, (state, Some(pipes)))
    };
    there.type_line(FIRST).await;
    there.type_line(SECOND).await;
    there.type_line("/yolo").await;
    let config = there.app.session_config();

    there.type_line("/new").await;
    let (mut new, _) = there.follow_request().await;
    assert_eq!(new.app.session_config(), config);
    assert!(new.app.state.session.messages().is_empty());
    new.type_line(FIRST).await;
    assert!(new.chat().contains(LAST_REPLY), "{}", new.chat());
    new.check(&host).await;

    there.type_line("/fork").await;
    let (mut fork, _) = there.follow_request().await;
    assert_eq!(fork.chat(), there.chat());
    assert_eq!(fork.app.session_config(), config);

    // The second prompt, in the picker two times Esc opens.
    there.press(KeyCode::Esc);
    there.press(KeyCode::Esc);
    let actions = there.app.update(Msg::Key(FORK.to_key_event()));
    there.dispatch(actions);
    let (mut cut, draft) = there.follow_request().await;
    assert_eq!(draft.as_deref(), Some(SECOND));
    assert!(cut.chat().contains(REPLY), "{}", cut.chat());
    assert!(!cut.chat().contains(SECOND), "{}", cut.chat());

    fork.type_line(SECOND).await;
    assert!(!there.chat().contains(LAST_REPLY), "{}", there.chat());
    for seat in [&there, &fork, &cut] {
        seat.check(&host).await;
    }
}

/// A session of an earlier host, with calls of its own, on a link that breaks in the
/// middle of the next run.
#[tokio::test(start_paused = true)]
async fn an_old_session_goes_on_over_a_link_that_breaks() {
    let script = vec![guarded_call(CALL), Turn::Text(REPLY)];
    let (host, _pipes, mut there, state) = seated(script, None).await;
    there.type_line("/yolo").await;
    there.type_line(FIRST).await;
    let id = SessionId(there.app.state.session.id.to_string());
    host.close(id.clone()).await.expect(NOT_OPENED);
    drop((there, host));

    let storage = StateDir::from_path(state.path().to_path_buf());
    let script = vec![Turn::Text(NEXT_REPLY), Turn::Text(LAST_REPLY)];
    let host = local_host(
        ScriptedProvider::new(script),
        storage,
        HostSettings::default(),
    );
    let host = Arc::new(host);
    let resume = OpenSession::Resume {
        id: id.clone(),
        cwd: None,
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    };
    host.open(resume).await.expect(NOT_OPENED);
    let pipes = Pipes::new(host.clone(), REMOTE_LATENCY);
    let mut there = Seat::at(Arc::clone(&pipes), &id, state.path()).await;
    let opened = there.chat();
    for said in [FIRST, GUARDED_RAN, REPLY] {
        assert!(opened.contains(said), "{opened}");
    }
    there.catch_up().await;
    assert_eq!(there.chat(), opened);

    there.press(KeyCode::Char('x'));
    pipes.cut();
    there.type_line(SECOND).await;
    sleep(A_REST).await;
    there.catch_up().await;
    assert!(there.chat().starts_with(&opened), "{}", there.chat());
    assert!(there.chat().contains(NEXT_REPLY), "{}", there.chat());
    assert!(!there.app.is_working());
    there.check(&host).await;
}

/// The host has the inbox, as it has the subagent. Its tab takes what is typed there, and
/// Esc stops it alone.
#[test_case(false ; "a_message")]
#[test_case(true ; "esc")]
#[tokio::test(start_paused = true)]
async fn a_subagent_is_reached_through_its_host(stops: bool) {
    let hold = Turn::tool(CALL, HOLD_TOOL, json!({ "subagent": true }));
    let (host, _pipes, mut there, _state) = seated(vec![hold, Turn::Text(REPLY)], None).await;
    there.type_line(FIRST).await;
    assert_eq!(there.app.status, Status::Streaming);
    there.app.focus_task(CALL).expect(NO_TASK);
    if stops {
        there.press(KeyCode::Esc);
        there.press(KeyCode::Esc);
        there.catch_up().await;
    } else {
        there.type_line(SECOND).await;
    }
    there.app.focus_task(MAIN_TASK_ID).expect(NO_TASK);
    let chat = there.chat();
    assert_eq!(chat.contains(SECOND), !stops, "{chat}");
    assert!(chat.contains(REPLY), "{chat}");
    assert!(!there.app.is_working());
    there.check(&host).await;
}

/// Two questions, one with a list to pick from and one the user answers in his own words.
fn questions() -> Turn {
    let option = |label: &str| json!({ "label": label, "description": "" });
    let ask = |question: &str| {
        json!({
            "question": question,
            "header": "",
            "options": [option("Red"), option(PICKED)],
        })
    };
    let questions = [ask("Which color?"), ask("And behind it?")];
    Turn::tool(CALL, QUESTION_TOOL, json!({ "questions": questions }))
}

/// Both terminals ask, one answers and the form of the other goes.
#[test_case(false ; "answered")]
#[test_case(true ; "dismissed")]
#[tokio::test(start_paused = true)]
async fn a_question_is_answered_in_one_of_two_terminals(dismisses: bool) {
    let script = vec![questions(), Turn::Text(REPLY)];
    let (host, pipes, mut there, state) = seated(script, None).await;
    let session = SessionId(there.app.state.session.id.to_string());
    let mut other = Seat::at(pipes, &session, state.path()).await;
    there.type_line(FIRST).await;
    other.catch_up().await;
    for seat in [&there, &other] {
        assert!(seat.app.awaiting_input());
    }

    if dismisses {
        there.press(KeyCode::Esc);
    } else {
        there.press(KeyCode::Down);
        there.press(KeyCode::Enter);
        for _ in 0..2 {
            there.press(KeyCode::Down);
        }
        there.press(KeyCode::Enter);
        there.type_line(TYPED).await;
        there.press(KeyCode::Enter);
    }
    assert!(!there.app.awaiting_input());
    there.catch_up().await;
    other.catch_up().await;
    for seat in [&mut there, &mut other] {
        assert!(!seat.app.awaiting_input());
        assert!(!seat.app.is_working());
        assert!(seat.chat().contains(REPLY), "{}", seat.chat());
        seat.check(&host).await;
    }
    let answer = there.app.told().root.transcript[2].message.clone();
    let answer = format!("{:?}", answer.content);
    for given in [PICKED, TYPED] {
        assert_eq!(answer.contains(given), !dismisses, "{answer}");
    }
}

/// What one of them typed behind a run waits in both, until either of them takes it back.
#[tokio::test(start_paused = true)]
async fn a_prompt_that_waits_shows_in_both_terminals() {
    let script = vec![Turn::tool(CALL, HOLD_TOOL, json!({}))];
    let (_host, pipes, mut there, state) = seated(script, None).await;
    let session = SessionId(there.app.state.session.id.to_string());
    let mut other = Seat::at(pipes, &session, state.path()).await;
    there.type_line(FIRST).await;
    there.type_line(SECOND).await;
    other.catch_up().await;
    other.type_line(TYPED).await;
    there.catch_up().await;
    let rows = |of_other: [bool; 2]| {
        let texts = [SECOND, TYPED].map(str::to_owned);
        texts.into_iter().zip(of_other).collect::<Vec<_>>()
    };
    assert_eq!(there.waiting(), rows([false, true]));
    assert_eq!(other.waiting(), rows([true, false]));

    let _ = other.app.update(Msg::Key(POP_QUEUE.to_key_event()));
    other.catch_up().await;
    there.catch_up().await;

    assert_eq!(there.waiting(), rows([false, true])[1..]);
    assert_eq!(other.waiting(), rows([true, false])[1..]);
    let flash = there.app.flash_text().unwrap_or_default();
    let dropped = format!("{DROPPED_ON} {CLIENT_NAME}");
    assert!(flash.contains(&dropped), "{flash}");
    assert!(flash.contains(SECOND), "{flash}");
}

/// What he typed, the form he fills in and what he scrolled to stay as they are, from the
/// break of the link until the tab is back. Only the status bar speaks of it.
#[test_case(vec![questions()] ; "over_an_open_form")]
#[test_case(vec![Turn::tool(CALL, HOLD_TOOL, json!({}))] ; "in_a_run")]
#[test_case(vec![Turn::Text(REPLY)] ; "between_runs")]
#[tokio::test(start_paused = true)]
async fn a_link_that_breaks_for_a_moment_moves_nothing_on_screen(script: Vec<Turn>) {
    let (_host, pipes, mut there, _state) = seated(script, None).await;
    there.type_line(&FIRST.repeat(LONG_PROMPT)).await;
    there.press(KeyCode::Down);
    for typed in SECOND.chars() {
        there.press(KeyCode::Char(typed));
    }
    let _ = drawn(&mut there.app, SMALL_SCREEN);
    let (column, row, delta) = SCROLL;
    let _ = there.app.update(Msg::Scroll { column, row, delta });
    there.catch_up().await;
    let look = |app: &mut App| -> (Vec<String>, String) {
        let mut rows = drawn(app, SMALL_SCREEN);
        let status = rows.pop().unwrap_or_default();
        (rows.iter().map(|row| timeless(row)).collect(), status)
    };
    let (before, status) = look(&mut there.app);
    assert!(status.contains(SCROLLED), "{status}");

    pipes.cut();
    let mut link = there.link.state();
    let is_back = Instant::now() + A_REST;
    while Instant::now() < is_back {
        there.catch_up_for(A_FRAME).await;
        assert_eq!(look(&mut there.app).0, before);
    }
    assert!(link.has_changed().unwrap());
    assert_eq!(*link.borrow_and_update(), LinkState::Up);
}

/// The way to the host is long, and the user sees none of it as he types.
#[tokio::test(start_paused = true)]
async fn nothing_the_user_does_waits_for_the_host() {
    let hold = || Turn::tool(CALL, HOLD_TOOL, json!({}));
    let (_host, _pipes, mut there, _state) = seated(vec![hold(), hold()], None).await;
    there.type_line(FIRST).await;
    let before = Instant::now();
    for typed in SECOND.chars() {
        there.press(KeyCode::Char(typed));
    }
    assert_eq!(there.app.input_box.buffer.value(), SECOND);
    there.press(KeyCode::Enter);
    assert_eq!(there.app.queue.panel_len(there.app.told()), 1);
    there.press(KeyCode::Esc);
    there.press(KeyCode::Esc);
    assert_eq!(there.app.status, Status::Idle);
    assert_eq!(before.elapsed(), Duration::ZERO);
    there.catch_up().await;
    assert!(!there.app.is_working());
}

/// The run goes on without the user, and he finds it where it is by then.
#[tokio::test(start_paused = true)]
async fn a_run_goes_on_as_the_user_quits() {
    let script = vec![guarded_call(CALL), Turn::Text(REPLY)];
    let (host, pipes, mut there, state) = seated(script, None).await;
    there.type_line(FIRST).await;
    assert!(there.app.awaiting_input());
    let session = SessionId(there.app.state.session.id.to_string());
    let Seat {
        mut app,
        tab,
        api,
        link,
        ..
    } = there;
    app.input_box.set_input(SECOND);
    app.leave();
    let left = tab.leave().await;
    assert!(left.is_told && left.notes.is_empty());
    drop((api, link));
    let mut watch = Watch::attach(&*host, &session, tui_subscriber()).await;
    watch.ready();
    assert_eq!(watch.view.clients.len(), 1);
    drop(watch);

    let mut back = Seat::at(pipes, &session, state.path()).await;
    back.catch_up().await;
    assert!(back.app.awaiting_input());
    assert_eq!(back.app.input_box.buffer.value(), SECOND);
    back.press(KeyCode::Char('y'));
    back.catch_up().await;
    assert!(back.chat().contains(REPLY), "{}", back.chat());
}

/// What `served` has, and a tab on a new session of it that said something already.
async fn restartable(state: &TempDir) -> (Arc<Served>, Arc<Pipes>, Seat) {
    let storage = StateDir::from_path(state.path().to_path_buf());
    let provider = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
    let host = local_host(provider, storage, HostSettings::default());
    let served = Arc::new(Served::new(Arc::new(host)));
    let opened = served.open(new_session(state.path(), None)).await;
    let session = opened.expect(NOT_OPENED).id;
    let pipes = Pipes::new(served.clone(), REMOTE_LATENCY);
    let mut there = Seat::at(Arc::clone(&pipes), &session, state.path()).await;
    there.type_line(FIRST).await;
    assert!(there.chat().contains(REPLY), "{}", there.chat());
    (served, pipes, there)
}

/// It has the session file and nothing of what it knew before. The tab opens the session
/// again and says its draft again.
#[test_case(false ; "as_the_tab_listens")]
#[test_case(true ; "while_the_tab_is_away")]
#[tokio::test(start_paused = true)]
async fn a_tab_goes_on_after_its_host_restarted(is_away: bool) {
    let state = TempDir::new().unwrap();
    let (served, pipes, mut there) = restartable(&state).await;
    there.type_line("/yolo").await;
    for typed in SECOND.chars() {
        there.press(KeyCode::Char(typed));
    }
    there.catch_up().await;
    there.catch_up().await;
    let before = there.app.session_config();
    assert!(before.yolo);

    if is_away {
        pipes.unplug(io::ErrorKind::ConnectionRefused);
    }
    served.restart(state.path(), vec![Turn::Text(NEXT_REPLY)]);
    there.catch_up().await;
    pipes.plug_in();
    for _ in 0..10 {
        there.catch_up().await;
    }

    assert!(
        !there.tab.is_finished(),
        "{NEVER_BACK}: {:?}",
        there.tab.why_over()
    );
    assert_eq!(there.app.input_box.buffer.value(), SECOND);
    assert_eq!(there.app.session_config(), before);
    let session = SessionId(there.app.state.session.id.to_string());
    let mut watch = Watch::attach(served.now().api(), &session, tui_subscriber()).await;
    watch.ready();
    assert_eq!(watch.view.draft, SECOND);
    drop(watch);
    there.press(KeyCode::Enter);
    there.catch_up().await;
    assert!(there.chat().contains(NEXT_REPLY), "{}", there.chat());
}

/// The host dies in the first run, so it stored nothing. The next one opens the session
/// anew in its folder and on its settings, and gets the prompts again.
#[tokio::test(start_paused = true)]
async fn a_session_without_an_answer_outlives_its_host() {
    let state = TempDir::new().unwrap();
    let storage = StateDir::from_path(state.path().to_path_buf());
    let provider = ScriptedProvider::new(vec![Turn::Stall(NEXT_REPLY)]);
    let host = local_host(provider, storage, HostSettings::default());
    let served = Arc::new(Served::new(Arc::new(host)));
    let opened = served.open(new_session(state.path(), None)).await;
    let session = opened.expect(NOT_OPENED).id;
    let pipes = Pipes::new(served.clone(), REMOTE_LATENCY);
    let mut there = Seat::at(Arc::clone(&pipes), &session, state.path()).await;
    let watch = Watch::attach(served.now().api(), &session, tui_subscriber()).await;
    let workflow = Command::Config {
        change: ConfigChange::Workflow { on: true },
    };
    let sent = served.send(&watch.id, CommandKey(CALL.into()), workflow);
    sent.await.unwrap();
    drop(watch);
    for line in [FIRST, SECOND] {
        there.type_line(line).await;
    }

    let next = TempDir::new().unwrap();
    for replies in [
        vec![Turn::Stall(NEXT_REPLY)],
        vec![Turn::Text(REPLY), Turn::Text(REPLY)],
    ] {
        pipes.unplug(io::ErrorKind::ConnectionRefused);
        served.restart(next.path(), replies);
        pipes.plug_in();
        for _ in 0..10 {
            there.catch_up().await;
        }
    }

    assert!(!there.tab.is_finished(), "{:?}", there.tab.why_over());
    assert!(there.chat().contains(REPLY), "{}", there.chat());
    let mut watch = Watch::attach(served.now().api(), &session, tui_subscriber()).await;
    watch.ready();
    let transcript = watch.view.root.transcript.iter();
    let said = transcript.filter_map(|told| told.message.user_text());
    let said: Vec<&str> = said.filter(|text| [FIRST, SECOND].contains(text)).collect();
    assert_eq!(said, [FIRST, SECOND]);
    assert!(watch.view.config.is_some_and(|config| config.workflow));
}

/// No later try changes any of it.
#[test_case(Some(ApiError::Incompatible { message: NEWER.into() }), NEWER ; "another_maki_runs_there")]
#[test_case(None, NOT_REOPENED ; "without_its_file")]
#[tokio::test(start_paused = true)]
async fn a_session_the_host_does_not_give_back_is_over(refuses: Option<ApiError>, why: &str) {
    let state = TempDir::new().unwrap();
    let (served, pipes, mut there) = restartable(&state).await;
    pipes.unplug(io::ErrorKind::ConnectionRefused);
    let next = TempDir::new().unwrap();
    served.restart(next.path(), Vec::new());
    *served.refuses.lock().unwrap() = refuses;
    pipes.plug_in();
    for _ in 0..10 {
        there.catch_up().await;
    }

    assert!(there.tab.is_finished(), "{STILL_ON}");
    let told = there.tab.why_over().unwrap_or_default();
    assert!(told.contains(why), "{told}");
}

#[tokio::test(start_paused = true)]
async fn a_session_another_client_deleted_says_so() {
    let state = TempDir::new().unwrap();
    let (served, _pipes, mut there) = restartable(&state).await;
    let session = SessionId(there.app.state.session.id.to_string());
    served.delete(session).await.unwrap();
    there.catch_up().await;
    there.catch_up().await;
    assert!(there.tab.is_finished(), "{STILL_ON}");
    assert_eq!(there.tab.why_over(), Some(DELETED));
}
