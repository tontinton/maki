//! `Command::Reload` in the daemon.

use futures::future::join3;
use maki_protocol::{ConfigChange, SessionConfig, feature};
use maki_storage::id::MakiId;
use test_case::test_case;
use tokio::time::advance;

use super::*;

const FIRST_RELOAD: &str = "reload-1";
const SECOND_RELOAD: &str = "reload-2";
const OTHER_SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ew";
const HOLDER_SUB: &str = "sub-holder";
const STALLED: &str = "still thinking";
const MOVED_CALL: &str = "toolu_moved";
const DETACHED_TOOL: &str = "detached";
const OUTLIVE_TOOL: &str = "outlive";
const QUEUED: &str = "then test it";
const SLEEPS: &str = "sleep 1000";
const NEW_COMMAND: &str = "project:added";
const COMMANDS_DIR: &str = ".maki/commands";
const COMMAND_FILE: &str = ".maki/commands/added.md";
const COMMAND_TEXT: &str = "Do what was added.";
const PICKED_MODEL: &str = "scripted/picked";
const TITLE: &str = "renamed";
const NOT_RELOADED: &str = "the reload was not taken";
const NOT_REPLACED: &str = "not exactly one new worker took over";
const ENDED_FOR_GOOD: &str = "a client was told that its session ended";
const LOST_STATE: &str = "the session came back another one";
const CUT_UNASKED: &str = "work was cut without force";
const STILL_HELD_BACK: &str = "a refused reload left something behind in the worker";
const SLIPPED_IN: &str = "a prompt reached a worker whose sessions were looked at";
const NOT_READ_ANEW: &str = "the file is not in force after the reload";
const KEPT_MODEL: &str = "scripted/kept";
const NOT_CUT_OFF: &str = "the clients of a hung worker were never told that it is gone";
const TURNED_ON: &str = "a session runs without asks though its user opened it with them";
const HUNG_SESSIONS: usize = 5;
/// Past every wait for a worker that hangs, on the paused clock.
const HUNG_LIMIT: Duration = Duration::from_secs(60);

/// A client and what it folded so far.
struct Client {
    id: SubscriptionId,
    events: EventStream,
    view: SessionView,
}

impl Client {
    async fn attach(supervisor: &Supervisor, session: &SessionId) -> Self {
        let mut request = answering_request(session);
        request.subscriber.asks.question = true;
        let subscribed = supervisor.subscribe(request).await;
        let Subscription { id, events, .. } = subscribed.expect(SUBSCRIBE_FAILED);
        let mut client = Self {
            id,
            events,
            view: SessionView::default(),
        };
        client
            .until(|event| matches!(event, SessionEvent::ReplayComplete))
            .await;
        client
    }

    async fn next(&mut self) -> Option<SessionEvent> {
        let told = self.events.next().await?;
        self.view.apply(&told);
        Some(told.event)
    }

    async fn until(&mut self, is_it: impl Fn(&SessionEvent) -> bool) {
        while !is_it(&self.next().await.expect(NOT_CAUGHT_UP)) {}
    }

    async fn run_ended(&mut self) {
        self.until(|event| matches!(event, SessionEvent::RunEnded { .. }))
            .await;
    }

    /// Reads what is left of a stream that ends as one of a lost connection does.
    async fn cut_off(&mut self) {
        while let Some(event) = self.next().await {
            let has_ended = matches!(event, SessionEvent::SessionEnded { .. });
            assert!(!has_ended, "{ENDED_FOR_GOOD}");
        }
    }
}

/// Two sessions of a folder on real hosts, each with a client.
struct Rig {
    supervisor: Supervisor,
    workers: Arc<Workers>,
    first: Client,
    second: Client,
    sessions: [SessionId; 2],
    folder: TempDir,
    _state: TempDir,
}

fn moving() -> Policy {
    Policy {
        background: BackgroundMode::Wake,
        ..policy()
    }
}

/// A server a client brings, with a key of its own in the env.
fn client_server() -> McpServerConfig {
    McpServerConfig::Stdio {
        name: CLIENT_SERVER.into(),
        command: MCP_COMMAND.into(),
        args: Vec::new(),
        env: vec![NameValue {
            name: CLIENT_SECRET_VAR.into(),
            value: CLIENT_SECRET.into(),
        }],
    }
}

fn reload(force: bool) -> Command {
    Command::Reload { force }
}

fn prompt_of(text: &str) -> Command {
    Command::Prompt {
        input: PromptInput {
            text: text.into(),
            ..PromptInput::default()
        },
    }
}

impl Rig {
    async fn new(script: fn() -> Vec<Turn>) -> Self {
        let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let workers = Workers::answering(storage(&state), false, script);
        let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);
        let open = || async {
            let open = OpenSession::New {
                id: None,
                cwd: folder.path().to_path_buf(),
                policy: moving(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            supervisor.open(open).await.expect(OPEN_FAILED).id
        };
        let sessions = [open().await, open().await];
        let first = Client::attach(&supervisor, &sessions[0]).await;
        let second = Client::attach(&supervisor, &sessions[1]).await;
        Self {
            supervisor,
            workers,
            first,
            second,
            sessions,
            folder,
            _state: state,
        }
    }

    async fn back(&self, nth: usize) -> Client {
        Client::attach(&self.supervisor, &self.sessions[nth]).await
    }

    async fn send(
        &self,
        watch: &Client,
        key: &str,
        command: Command,
    ) -> Result<CommandAck, ApiError> {
        let key = CommandKey(key.into());
        self.supervisor.send(&watch.id, key, command).await
    }

    async fn reload(&self, force: bool) -> Result<CommandAck, ApiError> {
        self.send(&self.first, FIRST_RELOAD, reload(force)).await
    }

    /// How many requests each worker's model answered, oldest worker first.
    fn requests(&self) -> Vec<usize> {
        let models = lock(&self.workers.models);
        models.iter().map(ScriptedProvider::requests).collect()
    }
}

fn still_running(refused: &Result<CommandAck, ApiError>, sessions: usize) -> bool {
    matches!(
        refused,
        Err(ApiError::Rejected { code: RejectCode::StillRunning, message })
            if message.ends_with(&format!(": {sessions}"))
    )
}

/// The fold without what belongs to one process: who is attached, and which runs
/// it had.
fn kept(view: &SessionView) -> SessionView {
    let mut view = view.clone();
    view.clients.clear();
    view.root.runs.clear();
    view.root.last_usage = None;
    view
}

#[tokio::test]
async fn every_session_of_the_folder_goes_on_in_a_new_worker() {
    let mut rig = Rig::new(|| vec![Turn::Text(REPLY), Turn::Text(REPLY)]).await;
    rig.send(&rig.first, KEY, prompt()).await.expect(NOT_SENT);
    rig.first.run_ended().await;
    rig.send(&rig.second, KEY, prompt()).await.expect(NOT_SENT);
    rig.second.run_ended().await;
    let settings = [
        ConfigChange::Mode {
            mode: Mode::Plan { path: None },
        },
        ConfigChange::Yolo { on: true },
        ConfigChange::Fast { on: true },
        ConfigChange::Workflow { on: true },
        ConfigChange::Thinking {
            thinking: Some("high".into()),
        },
    ];
    for (nth, change) in settings.into_iter().enumerate() {
        let set = Command::Config { change };
        let sent = rig.send(&rig.first, &format!("set-{nth}"), set).await;
        sent.expect(NOT_SENT);
    }
    let title = Command::SetTitle {
        title: TITLE.into(),
    };
    for watch in [&rig.first, &rig.second] {
        let named = rig.send(watch, TITLE, title.clone()).await;
        named.expect(NOT_SENT);
    }

    assert_eq!(rig.reload(false).await, Ok(CommandAck::Accepted));
    rig.first.cut_off().await;
    rig.second.cut_off().await;

    let (first, second) = join(rig.back(0), rig.back(1)).await;
    assert_eq!(kept(&first.view), kept(&rig.first.view), "{LOST_STATE}");
    assert_eq!(kept(&second.view), kept(&rig.second.view), "{LOST_STATE}");
    assert_eq!(rig.requests(), [2, 0], "{NOT_REPLACED}");
    let sent = rig.send(&first, SECOND_RELOAD, prompt_of(REPLY)).await;
    sent.expect(NOT_SENT);
}

fn streams(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::MessageChunk { .. })
}

/// The run it waited behind is cut, and the prompt goes to the next worker.
#[tokio::test]
async fn a_queued_prompt_runs_once_in_the_new_worker() {
    let mut rig = Rig::new(|| vec![Turn::Stall(STALLED)]).await;
    rig.send(&rig.first, KEY, prompt()).await.expect(NOT_SENT);
    rig.first.until(streams).await;
    let queued = prompt_of(QUEUED);
    rig.send(&rig.first, ANSWER_KEY, queued)
        .await
        .expect(NOT_SENT);

    assert_eq!(rig.reload(true).await, Ok(CommandAck::Accepted));
    rig.first.cut_off().await;
    let mut back = rig.back(0).await;
    if back.view.root.streaming.is_empty() {
        back.until(streams).await;
    }
    let transcript = back.view.root.transcript.iter();
    let read = transcript.filter(|told| told.message.user_text() == Some(QUEUED));
    assert_eq!(read.count(), 1, "{NOT_RUN_ONCE}");
    assert_eq!(back.view.root.runs.len(), 1, "{NOT_RUN_ONCE}");
    assert!(back.view.queue.is_empty(), "{NOT_RUN_ONCE}");
    assert_eq!(rig.requests(), [1, 1], "{NOT_RUN_ONCE}");
}

/// What `script` has the second session do.
#[derive(Clone, Copy)]
enum Work {
    Run,
    Ask,
    /// A call that moved off its turn.
    Moved,
    /// A session a plugin opened, which no call holds.
    PluginSession,
    Shell,
}

impl Work {
    fn script(self) -> fn() -> Vec<Turn> {
        match self {
            Self::Run => || vec![Turn::Stall(STALLED)],
            Self::Ask => || vec![guarded_call(GUARDED_CALL)],
            Self::Moved => || {
                let input = json!({ "end": "stopped" });
                vec![
                    Turn::tool(MOVED_CALL, DETACHED_TOOL, input),
                    Turn::Text(REPLY),
                ]
            },
            Self::PluginSession => || {
                let input = json!({ "under": "plugin_session" });
                vec![
                    Turn::tool(MOVED_CALL, OUTLIVE_TOOL, input),
                    Turn::Text(REPLY),
                ]
            },
            Self::Shell => Vec::new,
        }
    }

    async fn start(self, rig: &mut Rig) {
        let command = match self {
            Self::Shell => Command::Shell {
                command: SLEEPS.into(),
                hide_from_model: false,
            },
            _ => prompt(),
        };
        rig.send(&rig.second, KEY, command).await.expect(NOT_SENT);
        let second = &mut rig.second;
        match self {
            // The ack alone has to be enough.
            Self::Run => {}
            Self::Ask => {
                second
                    .until(|event| matches!(event, SessionEvent::Ask { .. }))
                    .await;
            }
            Self::Moved | Self::PluginSession => {
                second.run_ended().await;
                assert_eq!(second.view.state(), LiveState::Idle);
            }
            Self::Shell => {
                second
                    .until(|event| matches!(event, SessionEvent::Shell { .. }))
                    .await;
            }
        }
    }
}

/// The client that asks sees only its own session, which does nothing.
#[test_case(Work::Run ; "a_run")]
#[test_case(Work::Ask ; "a_run_that_waits_for_an_answer")]
#[test_case(Work::Moved ; "a_call_in_the_background")]
#[test_case(Work::PluginSession ; "a_session_of_a_plugin")]
#[test_case(Work::Shell ; "a_command_line")]
#[tokio::test]
async fn work_of_any_session_is_cut_only_by_force(work: Work) {
    let mut rig = Rig::new(work.script()).await;
    work.start(&mut rig).await;

    let refused = rig.reload(false).await;
    assert!(still_running(&refused, 1), "{CUT_UNASKED}: {refused:?}");
    assert_eq!(rig.requests().len(), 1, "{CUT_UNASKED}");
    let title = Command::SetTitle {
        title: TITLE.into(),
    };
    let still_served = rig.send(&rig.second, TITLE, title).await;
    assert_eq!(still_served, Ok(CommandAck::Accepted), "{CUT_UNASKED}");

    assert_eq!(rig.reload(true).await, Ok(CommandAck::Accepted));
    rig.second.cut_off().await;
    rig.back(1).await;
    assert_eq!(rig.requests().len(), 2, "{NOT_REPLACED}");
}

#[test_case(false ; "that_would_cut_nothing")]
#[test_case(true ; "by_force")]
#[tokio::test]
async fn two_clients_that_reload_at_once_restart_the_folder_once(force: bool) {
    let rig = Rig::new(reply).await;
    let (first, second) = join(
        rig.reload(force),
        rig.send(&rig.second, SECOND_RELOAD, reload(force)),
    )
    .await;
    assert_eq!(first, Ok(CommandAck::Accepted), "{NOT_RELOADED}");
    assert_eq!(second, Ok(CommandAck::Accepted), "{NOT_RELOADED}");
    join(rig.back(0), rig.back(1)).await;
    assert_eq!(rig.requests().len(), 2, "{NOT_REPLACED}");
}

/// The client lost the ack with its stream, and sends the command again once it is
/// back.
#[tokio::test]
async fn a_reload_sent_again_does_not_reload_again() {
    let rig = Rig::new(reply).await;
    rig.reload(false).await.expect(NOT_RELOADED);
    let back = rig.back(0).await;
    let again = rig.send(&back, FIRST_RELOAD, reload(false)).await;
    assert_eq!(again, Ok(CommandAck::Accepted));
    let other = rig.send(&back, FIRST_RELOAD, reload(true)).await;
    assert!(
        matches!(
            other,
            Err(ApiError::Rejected {
                code: RejectCode::KeyReused,
                ..
            })
        ),
        "{other:?}"
    );
    rig.back(0).await;
    assert_eq!(rig.requests().len(), 2, "{NOT_REPLACED}");
}

#[tokio::test]
async fn a_file_that_is_new_is_in_force_after_a_reload() {
    let rig = Rig::new(reply).await;
    fs::create_dir_all(rig.folder.path().join(COMMANDS_DIR)).unwrap();
    fs::write(rig.folder.path().join(COMMAND_FILE), COMMAND_TEXT).unwrap();
    let offers = |watch: &Client| {
        let commands = &watch.view.commands;
        commands.iter().any(|command| command.name == NEW_COMMAND)
    };
    assert!(!offers(&rig.back(0).await));
    rig.reload(false).await.expect(NOT_RELOADED);
    assert!(offers(&rig.back(0).await), "{NOT_READ_ANEW}");
}

/// Only the daemon itself can start a new worker.
#[tokio::test]
async fn the_daemon_offers_a_reload_and_its_worker_does_not() {
    let rig = Rig::new(reply).await;
    let info = rig.supervisor.info();
    assert!(info.features.contains_key(feature::RELOAD));
    let opened = rig.supervisor.open(resume_session(&rig.sessions[0])).await;
    let host = opened.expect(OPEN_FAILED).host;
    assert!(host.features.contains_key(feature::RELOAD));
    let (worker, _state) = testing::scripted_host(Vec::new(), HostSettings::default());
    assert!(!worker.info().features.contains_key(feature::RELOAD));
}

/// Its sessions would never come back, since no client may open one any more.
#[tokio::test]
async fn a_daemon_on_its_way_out_reloads_nothing() {
    let rig = Rig::new(reply).await;
    rig.supervisor.drain();
    let refused = rig.reload(true).await;
    assert!(
        matches!(refused, Err(ApiError::Transport { .. })),
        "{refused:?}"
    );
    assert_eq!(rig.requests().len(), 1);
}

/// One session on a worker the test speaks for, with a client.
struct Scripted {
    supervisor: Supervisor,
    workers: UnboundedReceiver<(PathBuf, RawPeer)>,
    worker: RawPeer,
    client: Subscription,
    folder: TempDir,
    _state: TempDir,
}

impl Scripted {
    async fn new(open: impl FnOnce(&Path) -> OpenSession) -> Self {
        let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let (spawner, mut workers) = scripted_workers();
        let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
        let session = SessionId(SESSION.into());
        let (opened, (_, mut worker, _)) = join(
            supervisor.open(open(folder.path())),
            serve_open(&mut workers, &session),
        )
        .await;
        opened.expect(OPEN_FAILED);
        let (subscribed, _) = join(
            supervisor.subscribe(subscribe_request(&session)),
            serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()),
        )
        .await;
        Self {
            supervisor,
            workers,
            worker,
            client: subscribed.expect(SUBSCRIBE_FAILED),
            folder,
            _state: state,
        }
    }

    fn send(
        &self,
        key: &str,
        command: Command,
    ) -> impl Future<Output = Result<CommandAck, ApiError>> {
        self.supervisor
            .send(&self.client.id, CommandKey(key.into()), command)
    }
}

/// Answers the next listing, with [`SESSION`] at `state`.
async fn serve_listed(worker: &mut RawPeer, state: LiveState) {
    let asked = expect(worker, LIST).await;
    let listed = Listed {
        sessions: vec![live_as(&SessionId(SESSION.into()), state)],
    };
    worker.answer(&asked, to_value(listed)).await;
}

/// One look at the sessions that finds nothing at work.
async fn serve_idle(worker: &mut RawPeer) {
    serve_listed(worker, LiveState::Idle).await;
    let stream = serve_subscribe(worker, TAKER_SUB, Vec::new()).await;
    serve_detach(worker, stream).await;
}

/// The daemon has the session hold its wakes.
async fn serve_hold(worker: &mut RawPeer) -> u64 {
    serve_listed(worker, LiveState::Idle).await;
    let stream = serve_subscribe(worker, HOLDER_SUB, Vec::new()).await;
    loop {
        // It lets go of the stream it never reads, before or after.
        let asked = worker.recv().await;
        if asked[METHOD] == DROP {
            continue;
        }
        let sent: SendParams = serde_json::from_value(asked[PARAMS].clone()).unwrap();
        assert_eq!(sent.command, Command::HoldWakes { on: true });
        worker.answer(&asked, to_value(CommandAck::Accepted)).await;
        return stream;
    }
}

/// The run started after the first look, by itself. The second look finds it, as
/// from then on nothing starts: a prompt waits until the daemon decided, and goes
/// on to the worker that stays.
#[tokio::test(start_paused = true)]
async fn a_run_that_starts_while_the_daemon_looks_is_not_cut() {
    let mut rig = Scripted::new(new_session).await;
    let mut worker = rig.worker;
    let send = |key: &str, command| {
        rig.supervisor
            .send(&rig.client.id, CommandKey(key.into()), command)
    };
    let serving = async {
        serve_idle(&mut worker).await;
        serve_hold(&mut worker).await;
        let mut prompting = Box::pin(send(KEY, prompt()));
        assert!(futures::poll!(&mut prompting).is_pending());
        let listing = expect(&mut worker, LIST).await;
        let early = timeout(QUIET, worker.recv()).await;
        assert!(early.is_err(), "{SLIPPED_IN}: {early:?}");
        let running = live_as(&SessionId(SESSION.into()), LiveState::Running);
        let listed = Listed {
            sessions: vec![running],
        };
        worker.answer(&listing, to_value(listed)).await;
        let (mut has_let_go, mut has_prompt) = (false, false);
        let served = async {
            while !(has_let_go && has_prompt) {
                let asked = worker.recv().await;
                match asked[METHOD].as_str() {
                    Some(DETACH) => {
                        has_let_go = asked[PARAMS].to_string().contains(HOLDER_SUB);
                        worker.answer(&asked, json!({})).await;
                    }
                    Some(SEND) => {
                        has_prompt = asked[PARAMS].to_string().contains(PROMPT);
                        worker.answer(&asked, to_value(queued(KEY))).await;
                    }
                    _ => {}
                }
            }
        };
        let (prompted, ()) = join(prompting, served).await;
        assert_eq!(prompted, Ok(queued(KEY)), "{NOT_SENT}");
    };
    let reloading = send(FIRST_RELOAD, reload(false));
    let both = timeout(HANG_GUARD, join(reloading, serving)).await;
    let (refused, ()) = both.expect(STILL_HELD_BACK);
    assert!(still_running(&refused, 1), "{CUT_UNASKED}: {refused:?}");
    assert!(rig.workers.try_recv().is_err(), "{CUT_UNASKED}");
}

/// The daemon itself sends a prompt it held to the new worker. A reload right then
/// waits for the ack, or the prompt would land in a queue already taken.
#[tokio::test(start_paused = true)]
async fn a_held_prompt_on_its_way_moves_once_more() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    held_by_restart(&supervisor, &mut workers, &state, folder.path()).await;
    let session = SessionId(SESSION.into());
    let carried = async {
        let (_, mut worker, _) = serve_open_as(&mut workers, &session, Some(true)).await;
        let mut subscribes = [worker.recv().await, worker.recv().await];
        // The daemon's first, whose name is not the client's.
        subscribes.sort_by_key(|asked| asked[PARAMS].to_string().contains(CLIENT));
        let [daemons, clients] = subscribes;
        let stream = answer_subscribe(&mut worker, &daemons, CARRIER_SUB, Vec::new()).await;
        let (prompted, _) = take_send(&mut worker).await;
        answer_subscribe(&mut worker, &clients, CLIENT_SUB, Vec::new()).await;
        (worker, stream, prompted)
    };
    let back = supervisor.subscribe(subscribe_request(&session));
    let (client, (mut worker, stream, prompted)) = join(back, carried).await;
    let client = client.expect(SUBSCRIBE_FAILED);

    let key = CommandKey(FIRST_RELOAD.into());
    let reloaded = supervisor.send(&client.id, key, reload(true)).await;
    reloaded.expect(NOT_RELOADED);
    let early = timeout(QUIET, worker.recv()).await;
    assert!(early.is_err(), "{NOT_WAITED}: {early:?}");
    worker.answer(&prompted, to_value(queued(KEY))).await;
    let mut taker = None;
    while let Some(asked) = worker.next().await {
        match asked[METHOD].as_str() {
            Some(SUBSCRIBE) => {
                let queue = vec![queued_prompt()];
                taker = Some(answer_subscribe(&mut worker, &asked, TAKER_SUB, queue).await);
            }
            Some(DETACH) => {
                let is_takers = asked[PARAMS].to_string().contains(TAKER_SUB);
                let left = taker.filter(|_| is_takers).unwrap_or(stream);
                answer_detach(&mut worker, &asked, left).await;
            }
            Some(SEND) => worker.answer(&asked, to_value(CommandAck::Accepted)).await,
            _ => {}
        }
    }
    drop((worker, client));

    let (back, sent) = join(
        supervisor.subscribe(subscribe_request(&session)),
        serve_carry_and_client(&mut workers, &session),
    )
    .await;
    back.expect(SUBSCRIBE_FAILED);
    assert_eq!(sent, [(CommandKey(KEY.into()), prompt())], "{NOT_CARRIED}");
}

/// Nobody knows what a worker that says nothing would lose.
#[tokio::test(start_paused = true)]
async fn a_worker_that_says_nothing_goes_only_by_force() {
    let mut rig = Scripted::new(new_session).await;
    let refused = rig.send(FIRST_RELOAD, reload(false)).await;
    assert!(
        matches!(
            refused,
            Err(ApiError::Rejected {
                code: RejectCode::StillRunning,
                ..
            })
        ),
        "{refused:?}"
    );
    let forced = rig.send(SECOND_RELOAD, reload(true)).await;
    assert_eq!(forced, Ok(CommandAck::Accepted));
    let hung_up = async { while rig.worker.next().await.is_some() {} };
    timeout(HANG_GUARD, hung_up).await.expect(NOT_HUNG_UP);
}

/// An open brings a session nobody looked at, also one that is done by the time the
/// daemon decides.
#[test_case(false ; "still_on_its_way")]
#[test_case(true ; "done_meanwhile")]
#[tokio::test(start_paused = true)]
async fn an_open_the_daemon_did_not_look_at_is_not_cut(is_done: bool) {
    let mut rig = Scripted::new(new_session).await;
    let mut opening = Box::pin(rig.supervisor.open(new_session(rig.folder.path())));
    let asked = tokio::select! {
        _ = &mut opening => panic!("{OPEN_FAILED}"),
        asked = expect(&mut rig.worker, OPEN) => asked,
    };
    let serving = async {
        serve_idle(&mut rig.worker).await;
        serve_hold(&mut rig.worker).await;
        let other = SessionId(OTHER_SESSION.into());
        if is_done {
            // So the open is later than the look.
            advance(QUIET).await;
            answer_open(&mut rig.worker, &asked, &other, rig.folder.path()).await;
        }
        serve_idle(&mut rig.worker).await;
        let detach = expect(&mut rig.worker, DETACH).await;
        rig.worker.answer(&detach, json!({})).await;
        if !is_done {
            answer_open(&mut rig.worker, &asked, &other, rig.folder.path()).await;
        }
    };
    let key = CommandKey(FIRST_RELOAD.into());
    let reloading = rig.supervisor.send(&rig.client.id, key, reload(false));
    let (refused, (), opened) = join3(reloading, serving, opening).await;
    assert!(
        matches!(
            refused,
            Err(ApiError::Rejected {
                code: RejectCode::StillRunning,
                ..
            })
        ),
        "{CUT_UNASKED}: {refused:?}"
    );
    opened.expect(OPEN_FAILED);
}

/// What a client brought to its session, env included, goes back to that session
/// alone, and nothing else of the client reaches the new worker (decision 28).
#[tokio::test]
async fn a_new_worker_gets_of_a_client_what_its_open_said() {
    let with_server = |cwd: &Path| OpenSession::New {
        id: None,
        cwd: cwd.to_path_buf(),
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: vec![client_server()],
    };
    let mut rig = Scripted::new(with_server).await;
    let other = SessionId(OTHER_SESSION.into());
    let opening = async {
        let asked = expect(&mut rig.worker, OPEN).await;
        answer_open(&mut rig.worker, &asked, &other, rig.folder.path()).await;
    };
    let opened = rig.supervisor.open(new_session(rig.folder.path()));
    let (opened, ()) = join(opened, opening).await;
    opened.expect(OPEN_FAILED);
    let reloaded = rig.send(FIRST_RELOAD, reload(true)).await;
    reloaded.expect(NOT_RELOADED);
    // Both at once, so the second is asked for before the first is left.
    let first = serve_subscribe(&mut rig.worker, TAKER_SUB, Vec::new()).await;
    let second = serve_subscribe(&mut rig.worker, TAKER_SUB, Vec::new()).await;
    for stream in [first, second] {
        serve_detach(&mut rig.worker, stream).await;
    }
    assert!(rig.worker.ended().await, "{NOT_HUNG_UP}");
    drop(rig.worker);

    let session = SessionId(SESSION.into());
    let reviving = async {
        let (_, mut worker, open) = serve_open(&mut rig.workers, &session).await;
        serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()).await;
        (worker, open)
    };
    let back = rig.supervisor.subscribe(subscribe_request(&session));
    let (subscribed, (mut worker, resumed)) = join(back, reviving).await;
    let _subscribed = subscribed.expect(SUBSCRIBE_FAILED);
    let sent: OpenSession = serde_json::from_value(resumed).unwrap();
    let expected = OpenSession::Resume {
        id: session,
        cwd: Some(rig.folder.path().canonicalize().unwrap()),
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: vec![client_server()],
    };
    assert_eq!(sent, expected);

    let reviving = async {
        let asked = expect(&mut worker, OPEN).await;
        answer_open(&mut worker, &asked, &other, rig.folder.path()).await;
        serve_subscribe(&mut worker, CARRIER_SUB, Vec::new()).await;
        asked[PARAMS].to_string()
    };
    let back = rig.supervisor.subscribe(subscribe_request(&other));
    let (_, resumed) = join(back, reviving).await;
    assert!(!resumed.contains(CLIENT_SECRET), "{LEAKED}: {resumed}");
}

/// One session's queue is read, which holds nothing.
async fn serve_taken(worker: &mut RawPeer) {
    let stream = serve_subscribe(worker, TAKER_SUB, Vec::new()).await;
    serve_detach(worker, stream).await;
}

/// The model a client picked goes along, unless the config the new worker read has
/// it no more. A worker that died told nobody the last word, so what the client set
/// has to do.
#[tokio::test]
async fn a_session_keeps_what_a_client_set_as_far_as_the_new_worker_has_it() {
    let mut rig = Scripted::new(new_session).await;
    let changes = [
        ConfigChange::Model {
            model: PICKED_MODEL.into(),
        },
        ConfigChange::Mode {
            mode: Mode::Plan { path: None },
        },
    ];
    for change in changes {
        let setting = rig.supervisor.send(
            &rig.client.id,
            CommandKey(PICKED_MODEL.into()),
            Command::Config { change },
        );
        let serving = async {
            let (asked, _) = take_send(&mut rig.worker).await;
            rig.worker
                .answer(&asked, to_value(CommandAck::Accepted))
                .await;
        };
        let (set, ()) = join(setting, serving).await;
        set.expect(NOT_SENT);
    }
    let session = SessionId(SESSION.into());
    let crash = async {
        expect(&mut rig.worker, SUBSCRIBE).await;
        drop(rig.worker);
    };
    let in_flight = rig.supervisor.subscribe(subscribe_request(&session));
    let (in_flight, ()) = join(in_flight, crash).await;
    assert!(in_flight.is_err());

    let reviving = async {
        let (folder, mut worker) = rig.workers.recv().await.expect(NO_WORKER);
        greet_as(&mut worker, this_build(None)).await;
        let picked = expect(&mut worker, OPEN).await;
        let gone = ApiError::Rejected {
            code: RejectCode::UnknownModel,
            message: PICKED_MODEL.into(),
        };
        refuse(&mut worker, &picked, &gone).await;
        let without = expect(&mut worker, OPEN).await;
        answer_open(&mut worker, &without, &session, &folder).await;
        serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()).await;
        [picked, without].map(|open| {
            let open = serde_json::from_value(open[PARAMS].clone()).unwrap();
            let OpenSession::Resume { config, .. } = open else {
                panic!("{NOT_RESUMED}: {open:?}");
            };
            config
        })
    };
    let back = rig.supervisor.subscribe(subscribe_request(&session));
    let (subscribed, [picked, without]) = join(back, reviving).await;
    subscribed.expect(SUBSCRIBE_FAILED);
    let planning = StartConfig {
        mode: Some(Mode::Plan { path: None }),
        ..StartConfig::default()
    };
    let expected = StartConfig {
        model: Some(PICKED_MODEL.into()),
        ..planning.clone()
    };
    assert_eq!((picked, without), (expected, planning));
}

/// By force also when the worker hangs: it is killed, or its clients would read a
/// stream that never ends. How long that takes is no matter of how many sessions it
/// ran.
#[tokio::test(start_paused = true)]
async fn a_worker_that_hangs_is_killed_by_force() {
    let mut rig = Scripted::new(new_session).await;
    for _ in 0..HUNG_SESSIONS {
        let other = SessionId(MakiId::generate().to_string());
        let opening = async {
            let asked = expect(&mut rig.worker, OPEN).await;
            answer_open(&mut rig.worker, &asked, &other, rig.folder.path()).await;
        };
        let opened = rig.supervisor.open(new_session(rig.folder.path()));
        join(opened, opening).await.0.expect(OPEN_FAILED);
    }
    let forced = rig.send(FIRST_RELOAD, reload(true)).await;
    assert_eq!(forced, Ok(CommandAck::Accepted));
    let left = rig.client.events.count();
    timeout(HUNG_LIMIT, left).await.expect(NOT_CUT_OFF);
}

/// The session did not end with the worker, so whoever was subscribing gets it from
/// the next one.
#[tokio::test(start_paused = true)]
async fn a_subscribe_on_its_way_ends_up_in_the_new_worker() {
    let mut rig = Scripted::new(new_session).await;
    let session = SessionId(SESSION.into());
    let subscribing = rig.supervisor.subscribe(subscribe_request(&session));
    let replacing = async {
        expect(&mut rig.worker, SUBSCRIBE).await;
        let key = CommandKey(FIRST_RELOAD.into());
        let forced = rig.supervisor.send(&rig.client.id, key, reload(true));
        forced.await.expect(NOT_RELOADED);
        serve_taking(&mut rig.worker, Vec::new(), true).await;
        drop(rig.worker);
        let (_, mut worker, _) = serve_open(&mut rig.workers, &session).await;
        serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()).await;
        worker
    };
    let both = timeout(HANG_GUARD, join(subscribing, replacing)).await;
    both.expect(NOT_REPLACED).0.expect(SUBSCRIBE_FAILED);
}

/// Its client hears why and goes away, so what was queued goes too, or the daemon
/// would wait for good to send it.
#[tokio::test(start_paused = true)]
async fn a_config_that_does_not_load_keeps_no_daemon_busy() {
    let mut rig = Scripted::new(new_session).await;
    let forced = rig.send(FIRST_RELOAD, reload(true)).await;
    forced.expect(NOT_RELOADED);
    serve_taking(&mut rig.worker, vec![queued_prompt()], true).await;
    drop(rig.worker);
    let session = SessionId(SESSION.into());
    let failing = async { while rig.workers.recv().await.is_some() {} };
    let refused = tokio::select! {
        refused = rig.supervisor.subscribe(subscribe_request(&session)) => refused,
        () = failing => panic!("{NO_WORKER}"),
    };
    assert!(refused.is_err(), "{NOT_REPLACED}");
    assert!(!rig.supervisor.busy().await, "{STILL_HELD}");
}

/// The disk of the permissions files may never answer, and then no reload would
/// ever get its turn.
#[test_case(false ; "that_would_cut_nothing")]
#[test_case(true ; "by_force")]
#[tokio::test(start_paused = true)]
async fn a_command_acked_late_holds_up_no_reload(force: bool) {
    let mut rig = Scripted::new(new_session).await;
    let mut worker = rig.worker;
    let send = |key: &str, command| {
        rig.supervisor
            .send(&rig.client.id, CommandKey(key.into()), command)
    };
    let mut reading = Box::pin(send(KEY, Command::ReadPermissionRules));
    assert!(futures::poll!(&mut reading).is_pending());
    take_send(&mut worker).await;
    let serving = async {
        if !force {
            serve_idle(&mut worker).await;
            serve_hold(&mut worker).await;
            serve_idle(&mut worker).await;
        }
        serve_taken(&mut worker).await;
    };
    let both = join(send(FIRST_RELOAD, reload(force)), serving);
    let (reloaded, ()) = timeout(QUIET, both).await.expect(NOT_RELOADED);
    assert_eq!(reloaded, Ok(CommandAck::Accepted), "{NOT_RELOADED}");
    assert!(rig.workers.try_recv().is_err());
}

/// One that ends by itself as the daemon asks it to hold has nothing to lose, and
/// its end is none of the session that reloads.
#[test_case(ApiError::Ended { session: SessionId(SESSION.into()) } ; "ended")]
#[test_case(ApiError::NotSubscribed { subscription: SubscriptionId(HOLDER_SUB.into()) } ; "forgotten")]
#[tokio::test(start_paused = true)]
async fn a_session_that_ends_as_the_daemon_looks_holds_up_no_reload(gone: ApiError) {
    let mut rig = Scripted::new(new_session).await;
    let mut worker = rig.worker;
    let serving = async {
        serve_idle(&mut worker).await;
        serve_listed(&mut worker, LiveState::Idle).await;
        serve_subscribe(&mut worker, HOLDER_SUB, Vec::new()).await;
        let mut asked = worker.recv().await;
        while asked[METHOD] == DROP {
            asked = worker.recv().await;
        }
        refuse(&mut worker, &asked, &gone).await;
        serve_idle(&mut worker).await;
    };
    let key = CommandKey(FIRST_RELOAD.into());
    let reloading = rig.supervisor.send(&rig.client.id, key, reload(false));
    let both = timeout(QUIET, join(reloading, serving)).await;
    let (reloaded, ()) = both.expect(NOT_RELOADED);
    assert_eq!(reloaded, Ok(CommandAck::Accepted), "{NOT_RELOADED}");
    assert!(rig.workers.try_recv().is_err());
}

/// Else its clients lose sessions that none of them may open again.
#[tokio::test(start_paused = true)]
async fn a_drain_that_starts_while_the_daemon_looks_keeps_the_worker() {
    let mut rig = Scripted::new(new_session).await;
    let supervisor = &rig.supervisor;
    let worker = &mut rig.worker;
    let serving = async {
        serve_idle(worker).await;
        serve_hold(worker).await;
        supervisor.drain();
        serve_idle(worker).await;
        let detach = expect(worker, DETACH).await;
        assert!(detach[PARAMS].to_string().contains(HOLDER_SUB));
    };
    let key = CommandKey(FIRST_RELOAD.into());
    let reloading = supervisor.send(&rig.client.id, key, reload(false));
    let both = timeout(HANG_GUARD, join(reloading, serving)).await;
    let (refused, ()) = both.expect(STILL_HELD_BACK);
    assert!(
        matches!(refused, Err(ApiError::Transport { .. })),
        "{refused:?}"
    );
}

#[derive(Clone, Copy)]
enum ReplacedBy {
    Reload,
    Crash,
}

/// The first life of the session ran without asks and ended with nobody there to
/// tell the daemon. Whoever resumes it says anew what it runs with.
#[test_case(ReplacedBy::Reload ; "after_a_reload")]
#[test_case(ReplacedBy::Crash ; "after_a_crash")]
#[tokio::test]
async fn a_session_never_gets_the_yolo_of_its_earlier_life_back(by: ReplacedBy) {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::new(storage(&state), false);
    let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);
    let unasked = OpenSession::New {
        id: None,
        cwd: folder.path().to_path_buf(),
        policy: policy(),
        config: StartConfig {
            yolo: Some(true),
            ..StartConfig::default()
        },
        mcp_servers: Vec::new(),
    };
    let session = supervisor.open(unasked).await.expect(OPEN_FAILED).id;
    let subscribed = supervisor.subscribe(subscribe_request(&session)).await;
    let mut watching = subscribed.expect(SUBSCRIBE_FAILED);
    let key = CommandKey(KEY.into());
    let sent = supervisor.send(&watching.id, key, prompt()).await;
    sent.expect(NOT_SENT);
    through_run_end(&mut watching.events).await;
    end_session(&supervisor, &session, watching, EndedBy::Itself).await;

    let resumed = supervisor.open(resume_session(&session)).await;
    resumed.expect(OPEN_FAILED);
    let mut client = Client::attach(&supervisor, &session).await;
    let runs_unasked = |client: &Client| client.view.config.as_ref().unwrap().yolo;
    assert!(!runs_unasked(&client), "{TURNED_ON}");
    match by {
        ReplacedBy::Reload => {
            let key = CommandKey(FIRST_RELOAD.into());
            let reloaded = supervisor.send(&client.id, key, reload(false)).await;
            reloaded.expect(NOT_RELOADED);
        }
        ReplacedBy::Crash => lock(&workers.links).clear(),
    }
    client.cut_off().await;
    let back = Client::attach(&supervisor, &session).await;
    assert!(!runs_unasked(&back), "{TURNED_ON}");
    assert_eq!(lock(&workers.models).len(), 2, "{NOT_REPLACED}");
}

/// The daemon may hear two answers in another order than the worker gave them, and
/// a worker takes a model back that it could not connect. So what the worker says
/// goes, for whatever a client set, and what none set follows the new config.
#[tokio::test]
async fn the_last_word_on_a_setting_is_the_workers() {
    let mut rig = Scripted::new(new_session).await;
    let changes = [
        ConfigChange::Model {
            model: PICKED_MODEL.into(),
        },
        ConfigChange::Yolo { on: true },
    ];
    for change in changes {
        let key = CommandKey(PICKED_MODEL.into());
        let command = Command::Config { change };
        let setting = rig.supervisor.send(&rig.client.id, key, command);
        let serving = async {
            let (asked, _) = take_send(&mut rig.worker).await;
            let acked = to_value(CommandAck::Accepted);
            rig.worker.answer(&asked, acked).await;
        };
        join(setting, serving).await.0.expect(NOT_SENT);
    }
    let reloaded = rig.send(FIRST_RELOAD, reload(true)).await;
    reloaded.expect(NOT_RELOADED);
    let asked = expect(&mut rig.worker, SUBSCRIBE).await;
    let config = SessionConfig {
        model: KEPT_MODEL.into(),
        mode: Mode::Build,
        thinking: None,
        fast: true,
        yolo: false,
        workflow: false,
        context_window: None,
    };
    let told = SessionEvent::Config { config };
    let stream = answer_subscribe_with(&mut rig.worker, &asked, TAKER_SUB, told).await;
    serve_detach(&mut rig.worker, stream).await;
    assert!(rig.worker.ended().await, "{NOT_HUNG_UP}");
    drop(rig.worker);

    let session = SessionId(SESSION.into());
    let reviving = async {
        let (_, mut worker, open) = serve_open(&mut rig.workers, &session).await;
        serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()).await;
        open
    };
    let back = rig.supervisor.subscribe(subscribe_request(&session));
    let (_, open) = join(back, reviving).await;
    let OpenSession::Resume { config, .. } = serde_json::from_value(open).unwrap() else {
        panic!("{NOT_RESUMED}");
    };
    let expected = StartConfig {
        model: Some(KEPT_MODEL.into()),
        mode: Some(Mode::Build),
        yolo: Some(false),
        ..StartConfig::default()
    };
    assert_eq!(config, expected);
}
