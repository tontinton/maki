//! A folder's sessions move to a new worker, as their folder's trust changed or
//! the last one died.

use maki_protocol::{ConfigChange, SessionConfig};
use maki_storage::id::MakiId;
use test_case::test_case;

use super::*;

const LET_GO: &str = "k-let-go";
const NOT_LET_GO: &str = "the worker was not let go as the folder's trust changed";
const OTHER_SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ew";
const STALLED: &str = "still thinking";
const QUEUED: &str = "then test it";
const PICKED_MODEL: &str = "scripted/picked";
const TITLE: &str = "renamed";
const NOT_REPLACED: &str = "not exactly one new worker took over";
const ENDED_FOR_GOOD: &str = "a client was told that its session ended";
const LOST_STATE: &str = "the session came back another one";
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
    state: TempDir,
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

fn prompt_of(text: &str) -> Command {
    Command::Prompt {
        input: PromptInput {
            text: text.into(),
            ..PromptInput::default()
        },
    }
}

/// The store trusts the folder from now on, and a prompt finds that out. It goes to
/// no worker: the one that took it is let go, and its client has to come back.
async fn let_go(
    supervisor: &Supervisor,
    client: &SubscriptionId,
    state: &TempDir,
    folder: &TempDir,
) {
    trust_folder(state, folder.path());
    move_out(supervisor, client).await;
}

async fn move_out(supervisor: &Supervisor, client: &SubscriptionId) {
    let key = CommandKey(LET_GO.into());
    let refused = supervisor.send(client, key, prompt()).await;
    assert!(is_restarting(&refused), "{NOT_LET_GO}: {refused:?}");
}

fn is_restarting(refused: &Result<CommandAck, ApiError>) -> bool {
    matches!(refused, Err(ApiError::Transport { .. }))
}

impl Rig {
    async fn new(script: fn() -> Vec<Turn>) -> Self {
        let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let workers = Workers::answering(storage(&state), true, script);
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
            state,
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

    async fn let_go(&self) {
        let_go(&self.supervisor, &self.first.id, &self.state, &self.folder).await;
    }

    /// How many requests each worker's model answered, oldest worker first.
    fn requests(&self) -> Vec<usize> {
        let models = lock(&self.workers.models);
        models.iter().map(ScriptedProvider::requests).collect()
    }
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

    rig.let_go().await;
    rig.first.cut_off().await;
    rig.second.cut_off().await;

    let (first, second) = join(rig.back(0), rig.back(1)).await;
    assert_eq!(kept(&first.view), kept(&rig.first.view), "{LOST_STATE}");
    assert_eq!(kept(&second.view), kept(&rig.second.view), "{LOST_STATE}");
    assert_eq!(rig.requests(), [2, 0], "{NOT_REPLACED}");
    let sent = rig.send(&first, ANSWER_KEY, prompt_of(REPLY)).await;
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

    rig.let_go().await;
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

/// Each of them finds that the trust changed.
#[tokio::test]
async fn two_prompts_at_once_restart_the_folder_once() {
    let rig = Rig::new(reply).await;
    trust_folder(&rig.state, rig.folder.path());
    let (first, second) = join(
        rig.send(&rig.first, KEY, prompt()),
        rig.send(&rig.second, KEY, prompt()),
    )
    .await;
    assert!(is_restarting(&first), "{NOT_LET_GO}: {first:?}");
    assert!(is_restarting(&second), "{NOT_LET_GO}: {second:?}");
    join(rig.back(0), rig.back(1)).await;
    assert_eq!(rig.requests(), [0, 0], "{NOT_REPLACED}");
}

/// One session on a worker the test speaks for, with a client.
struct Scripted {
    supervisor: Supervisor,
    workers: UnboundedReceiver<(PathBuf, RawPeer)>,
    worker: RawPeer,
    client: Subscription,
    folder: TempDir,
    state: TempDir,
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
            state,
        }
    }
}

/// The daemon itself sends a prompt it held to the new worker. A restart right then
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

    distrust_folder(&state, folder.path());
    let serving = async {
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
    };
    join(move_out(&supervisor, &client.id), serving).await;
    drop((worker, client));

    let (back, sent) = join(
        supervisor.subscribe(subscribe_request(&session)),
        serve_carry_and_client(&mut workers, &session, false),
    )
    .await;
    back.expect(SUBSCRIBE_FAILED);
    assert_eq!(sent, [(CommandKey(KEY.into()), prompt())], "{NOT_CARRIED}");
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
    let serving = async {
        // Both at once, so the second is asked for before the first is left.
        let first = serve_subscribe(&mut rig.worker, TAKER_SUB, Vec::new()).await;
        let second = serve_subscribe(&mut rig.worker, TAKER_SUB, Vec::new()).await;
        for stream in [first, second] {
            serve_detach(&mut rig.worker, stream).await;
        }
    };
    let going = let_go(&rig.supervisor, &rig.client.id, &rig.state, &rig.folder);
    join(going, serving).await;
    assert!(rig.worker.ended().await, "{NOT_HUNG_UP}");
    drop(rig.worker);

    let session = SessionId(SESSION.into());
    let reviving = async {
        let (_, mut worker, open) = serve_open_as(&mut rig.workers, &session, Some(true)).await;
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

/// It is killed, or its clients would read a stream that never ends. How long that
/// takes is no matter of how many sessions it ran.
#[tokio::test(start_paused = true)]
async fn a_worker_that_hangs_as_it_is_let_go_is_killed() {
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
    let client = rig.client.id;
    let going = let_go(&rig.supervisor, &client, &rig.state, &rig.folder);
    let left = join(going, rig.client.events.count());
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
        let going = let_go(&rig.supervisor, &rig.client.id, &rig.state, &rig.folder);
        join(going, serve_taking(&mut rig.worker, Vec::new(), true)).await;
        drop(rig.worker);
        let (_, mut worker, _) = serve_open_as(&mut rig.workers, &session, Some(true)).await;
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
    let going = let_go(&rig.supervisor, &rig.client.id, &rig.state, &rig.folder);
    let serving = serve_taking(&mut rig.worker, vec![queued_prompt()], true);
    join(going, serving).await;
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

/// The disk of the permissions files may never answer, and then no restart would
/// ever get its turn.
#[tokio::test(start_paused = true)]
async fn a_command_acked_late_holds_up_no_restart() {
    let mut rig = Scripted::new(new_session).await;
    let key = CommandKey(KEY.into());
    let read = Command::ReadPermissionRules;
    let mut reading = Box::pin(rig.supervisor.send(&rig.client.id, key, read));
    assert!(futures::poll!(&mut reading).is_pending());
    take_send(&mut rig.worker).await;
    let going = let_go(&rig.supervisor, &rig.client.id, &rig.state, &rig.folder);
    let both = join(going, serve_taking(&mut rig.worker, Vec::new(), true));
    timeout(QUIET, both).await.expect(NOT_LET_GO);
}

#[derive(Clone, Copy)]
enum ReplacedBy {
    TrustChange,
    Crash,
}

/// The first life of the session ran without asks and ended with nobody there to
/// tell the daemon. Whoever resumes it says anew what it runs with.
#[test_case(ReplacedBy::TrustChange ; "after_a_trust_change")]
#[test_case(ReplacedBy::Crash ; "after_a_crash")]
#[tokio::test]
async fn a_session_never_gets_the_yolo_of_its_earlier_life_back(by: ReplacedBy) {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::new(storage(&state), true);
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
        ReplacedBy::TrustChange => let_go(&supervisor, &client.id, &state, &folder).await,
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
    let serving = async {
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
    };
    let going = let_go(&rig.supervisor, &rig.client.id, &rig.state, &rig.folder);
    join(going, serving).await;
    assert!(rig.worker.ended().await, "{NOT_HUNG_UP}");
    drop(rig.worker);

    let session = SessionId(SESSION.into());
    let reviving = async {
        let (_, mut worker, open) = serve_open_as(&mut rig.workers, &session, Some(true)).await;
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
