use super::notify::{
    INPUT_IMPLIES_WATCHING, select_notification, select_program_resume, select_program_status,
};
use super::open::{NOT_REOPENED, OnHost, open_there};
use super::tab::{IS_OVER, why_over};
use super::*;
use crate::InputLeft;
use crate::app::Attention;
use crate::app::Msg;
use crate::app::Notification;
use crate::app::session::policy;
use crate::terminal::BlockedKind;
use crate::terminal::ProgramState;
use maki_protocol::SessionEvent;
use maki_protocol::{ConfigChange, Draft, OpenSession as HostedSession, SessionId, StartConfig};
use std::slice;

use crate::AppSession;
use crate::app::next::HOST_ENDED_MSG;
use crate::app::tests::{ask_tool_permission, own_client, test_app};

use crate::components::{Status, input};
use crate::reopen::SHORT_LIVES_MAX;
use crossterm::event::KeyCode;
use maki_agent::ImageSource;
use maki_agent::channel::try_recv;
use maki_lua::test_support::runtime;
use maki_lua::{EventHandle, SessionEndReason};
use maki_protocol::{
    CommittedMessage, ListFilter, MessageId, SameProcess, Seq, Sequenced, SubscriptionId, TEXT_GAP,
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

const MESSAGE: &str = "message-1";
const ASKED_TOOL: &str = "bash";
const USER_TEXT: &str = "hello";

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

/// It waits if one runs.
fn submit(tab: &mut Tab, text: &str, images: Vec<ImageSource>) {
    let text = text.to_owned();
    tab.app.handle_submit(Submission { text, images });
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
    app.follow(event);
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
