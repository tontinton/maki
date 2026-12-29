//! The daemon's supervisor at the `SessionApi` level, with workers in
//! memory: real hosts behind `maki acp`'s native wire, or ones the test
//! speaks for.

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::join;
use maki_agent::{CancelToken, CancelTrigger};
use maki_config::project::{self, TrustQuestion};
use maki_protocol::{
    ApiError, Ask, AskAnswer, AskId, AskKinds, Attendance, BackgroundMode, ClientInfo, ClientKind,
    Command, CommandAck, CommandKey, EventStream, ExcludedTools, HostInfo, ListFilter, LiveState,
    LogEpoch, McpServerConfig, Mode, NameValue, OpenSession, PermissionAnswer, Policy, PromptInput,
    QuestionMode, QueueItem, QueueItemId, QueuedWork, RejectCode, ResumePoint, Seq, Sequenced,
    SessionApi, SessionEvent, SessionId, SessionInfo, SessionSummary, SessionView, StartConfig,
    SubscribeRequest, Subscriber, Subscription, SubscriptionId, TrustAnswer, UiSupport,
};
use maki_providers::Role;
use maki_server::testing::{self, ScriptedProvider, Turn, guarded_call};
use maki_server::{ENDED_LOG_BYTES, HostSettings};
use maki_storage::StateDir;
use maki_storage::trusted_folders::{CanonicalFolder, TrustedFolders};
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;
use tokio::io::{copy_bidirectional, duplex, empty, split};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use super::{
    SHELL_VAR, Supervisor, VERSION, WORKER_ARGS, base_env, bridge, launch_env, rebind_grace, run,
    socket, worker_command,
};
use crate::connection::{ERROR, ID, JSONRPC, JSONRPC_VERSION, METHOD, PARAMS, lock};
use crate::front::INITIALIZE;
use crate::native::{
    self, DETACH, DROP, END, EVENT, Event, INFO, LIST, Listed, OPEN, SEND, SUBSCRIBE, SendParams,
    Subscribe, Subscribed, Tagged, rpc_error,
};
use crate::outbox::Outbox;
use crate::remote_host::{DialedReader, DialedWriter, Dialer, RemoteHost};
use crate::router::{ChildIo, RELAYED_ENV, RELAYED_VALUE, Spawner};
use crate::server::{Service, serve_on};
use crate::testing::{NO_LATENCY, PIPE_CAPACITY, Pipes, RawPeer, notification, pipe};

mod restart;

const FEED_CAPACITY: usize = 64;
const CLIENT: &str = "daemon-test";
const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
const KEY: &str = "k-1";
const ANSWER_KEY: &str = "k-2";
const PROMPT: &str = "fix the build";
const REPLY: &str = "fixed";
const EXECUTABLE: &str = "/opt/maki/bin/maki";
const DAEMON_VAR: &str = "MAKI_TEST_DAEMON_ENV";
const DAEMON_VALUE: &str = "the daemon's";
const CLIENT_MODEL: &str = "scripted/client-a-model";
const CLIENT_SECRET: &str = "client-a-secret";
const CLIENT_SERVER: &str = "client-a-server";
const CLIENT_SECRET_VAR: &str = "CLIENT_A_TOKEN";
const MCP_COMMAND: &str = "client-a-mcp";
const WRONG_METHOD: &str = "the supervisor sent another method";
const OPEN_FAILED: &str = "the session opens";
const SUBSCRIBE_FAILED: &str = "the subscription is made";
const DETACH_FAILED: &str = "the subscription detaches";
const NOT_CAUGHT_UP: &str = "the stream ended before its catch-up";
const NO_WORKER: &str = "no worker was started";
const NOT_REFUSED: &str = "a detached subscription still took a command";
const NOT_NAMED: &str = "the failure does not name the worker's folder";
const NOT_UNREACHABLE: &str = "the session of a dead worker is not listed unreachable";
const NOT_RESUMED: &str = "the new worker was not asked to resume the session";
const LEAKED: &str = "another client's request reached this worker";
const TYPE_FIELD: &str = "type";
const RESUME_TYPE: &str = "resume";
const ID_FIELD: &str = "id";
const OLDER_VERSION: &str = "0.0.1";
const RESTART_COMMAND: &str = "maki serve restart";
const SKEW_TAKEN: &str = "a worker of another version was taken";
const SUBSCRIPTION_KEPT: &str = "a stream its client dropped kept its subscription";
const NOT_RESTARTED: &str = "the worker that started under other trust was kept";
const GATED_INIT: &str = "return {}";
const NOT_ASKED: &str = "the session of an unanswered folder raised no trust ask";
const NOT_QUEUED: &str = "the prompt was not queued behind the trust ask";
const NOT_ANSWERED: &str = "the trust answer was refused";
const NO_RUN: &str = "the stream ended before a run did";
const NOT_RUN_ONCE: &str = "the held prompt did not run exactly once, in the trusted worker";
const NOT_TRUSTED: &str = "the worker serving the folder is not the trusted one";
const END_KEY: &str = "k-3";
const ASK: &str = "ask-trust";
const CLIENT_SUB: &str = "sub-client";
const TAKER_SUB: &str = "sub-taker";
const CARRIER_SUB: &str = "sub-carrier";
const EPOCH: &str = "epoch-1";
const CAUGHT_UP: u64 = 1;
/// Far shorter than any wait of the supervisor's, so on the paused clock
/// it runs out first, once nothing else can happen.
const QUIET: Duration = Duration::from_secs(1);
const NOT_TAKEN: &str = "the daemon did not ask the let go worker to give up the item";
const RESENT: &str = "an item the old worker kept was sent to the next one";
const RAN_FIRST: &str = "a run took the item first";
const NOT_WAITED: &str = "the restart read the queue before a send in flight was acked";
const NOT_CARRIED: &str = "the held prompt did not reach the next worker under its key";
const RAN_UNWATCHED: &str = "held work went to the next worker with no client watching";
const STILL_HELD: &str = "held work nobody watches kept the daemon busy";
const NOT_LOGIN_ENV: &str = "the daemon's env is not the login env over the base env";
const NOT_BASE_ENV: &str = "a daemon without a login env did not start on the base env alone";
const PROFILE_VAR: &str = "AWS_PROFILE";
const KEY_VAR: &str = "ANTHROPIC_API_KEY";
const HOME_VAR: &str = "HOME";
const RUNTIME_DIR_VAR: &str = "XDG_RUNTIME_DIR";
const PATH_VAR: &str = "PATH";
const LOGIN_KEY: &str = "login-key";
const LOGIN_HOME: &str = "/login-home";
const CLIENT_HOME: &str = "/client-home";
const CLIENT_RUNTIME_DIR: &str = "/run/user/client";
const SHELL_FILE: &str = "shell";
const SCRIPT_MODE: u32 = 0o755;
const FAILING_SHELL: &str = "#!/bin/sh\nprintf 'ANTHROPIC_API_KEY=login-key\\0'\nexit 1\n";
const HANGING_SHELL: &str = "#!/bin/sh\nwhile :; do :; done\n";
/// A profile that execs another shell, which reads its commands from the
/// null stdin and prints nothing.
const EXECD_SHELL: &str = "#!/bin/sh\nexec /bin/sh\n";
/// The markers come without an env between them.
const ENVLESS_SHELL: &str = "#!/bin/sh\nPATH=/nowhere\neval \"$3\"\n";
const NOISE: &str = "noise";
const NOISE_IN_ENV: &str = "what the profile printed reached the env";
const FIFO: &str = "fifo";
const MKFIFO: &str = "mkfifo";
const NO_FIFO: &str = "cannot make a fifo";
/// Longer than the login shell's limit, so waiting on the job shows.
const JOB_SECONDS: u64 = 60;
const JOB_WAITED_ON: &str = "the login env waited for a job the profile left running";
const JOB_LEFT: &str = "a job the profile left running outlived the login shell";
/// Real time, for a test on an unpaused clock.
const HANG_GUARD: Duration = Duration::from_secs(30);
/// Over the drain's poll, and under any grace.
const MARGIN: Duration = Duration::from_secs(5);
const STOPPED_EARLY: &str = "the daemon gave up on an ask while its client could come back";
const NOT_AS_EXPECTED: &str = "the daemon without a socket did not wait for running work alone";
const NOT_ENDED: &str = "the session ends";
const END_UNREAD: &str = "a client cut off from the end did not read it";
const NOT_AWAITED: &str = "the daemon did not wait for a client that may come back for the end";
const AWAITED: &str = "the daemon waited for a client that has nothing to come back for";
const STILL_LIVE: &str = "the session resumed under the ended one's id was forgotten";
const LET_GO_EARLY: &str = "the worker was let go while a client could come back for the end";
const NOT_LET_GO: &str = "the worker is not let go exactly when its session ended unheard";
const NOT_QUIET: &str = "the worker was asked for more than its live sessions";
const OLD_TRUST: &str = "a prompt reached a worker whose trust the store no longer agrees with";
const NOT_HUNG_UP: &str = "the let go worker's input did not end";
const REVIVED_TWICE: &str = "the session was opened again in the worker that revives it";
const GUARDED_CALL: &str = "toolu_guarded";
const SOCKET_DIR: &str = "maki";
const SOCKET_FILE: &str = "serve.sock";
const LISTENS: &str = "the daemon binds its socket";
const NOT_BRIDGED: &str = "the bridge reaches the daemon";
const NOT_ATTACHED: &str = "the client reaches the daemon through the bridge";
const NOT_SENT: &str = "the command is taken";
const NOT_LISTED: &str = "the daemon lists its sessions";
const NOT_LIVE: &str = "the session the first client left is not listed live";
const RUN_NOT_KEPT: &str = "the run did not stay in the worker that started it";
const NO_ASK: &str = "the stream ended before the run asked";
const LOST_OR_REPEATED: &str = "an event was lost or repeated across the dropped link";

/// Starts a real host behind `maki acp` for each folder, over pipes a test
/// can cut like a crash.
struct Workers {
    storage: StateDir,
    /// Each started worker's model, oldest first.
    models: Mutex<Vec<ScriptedProvider>>,
    /// What each worker's model answers.
    script: fn() -> Vec<Turn>,
    /// Whether a worker asks for its folder's trust, as under `maki serve`.
    ask_trust: bool,
    links: Mutex<HashMap<PathBuf, AbortOnDropHandle<()>>>,
}

impl Workers {
    fn new(storage: StateDir, ask_trust: bool) -> Arc<Self> {
        Self::answering(storage, ask_trust, reply)
    }

    fn answering(storage: StateDir, ask_trust: bool, script: fn() -> Vec<Turn>) -> Arc<Self> {
        Arc::new(Self {
            storage,
            models: Mutex::default(),
            script,
            ask_trust,
            links: Mutex::default(),
        })
    }

    fn spawner(self: &Arc<Self>) -> Spawner {
        let workers = Arc::clone(self);
        Box::new(move |folder: &Path| Ok(workers.spawn(folder)))
    }

    fn spawn(&self, folder: &Path) -> ChildIo {
        let model = ScriptedProvider::new((self.script)());
        lock(&self.models).push(model.clone());
        let storage = self.storage.clone();
        let host = Arc::new(match self.ask_trust {
            true => testing::asking_trust_host(model, storage, folder),
            false => {
                let settings = HostSettings {
                    ended_log_bytes: ENDED_LOG_BYTES,
                    ..HostSettings::default()
                };
                testing::local_host(model, storage, settings)
            }
        });
        let service = Service {
            host,
            launch_dir: folder.to_path_buf(),
            child_env: Vec::new(),
            relay: false,
            background: false,
            home: None,
        };
        let (supervisor_side, mut near) = duplex(PIPE_CAPACITY);
        let (mut far, served) = duplex(PIPE_CAPACITY);
        let (reader, writer) = split(served);
        tokio::spawn(serve_on(service, reader, writer));
        let link = tokio::spawn(async move {
            let _ = copy_bidirectional(&mut near, &mut far).await;
        });
        lock(&self.links).insert(folder.to_path_buf(), AbortOnDropHandle::new(link));
        let (stdout, stdin) = split(supervisor_side);
        ChildIo {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Box::new(empty()),
            process: None,
        }
    }
}

/// Workers the test speaks for, handed over as they start.
fn scripted_workers() -> (Spawner, UnboundedReceiver<(PathBuf, RawPeer)>) {
    let (started, workers) = unbounded_channel();
    let spawner: Spawner = Box::new(move |folder: &Path| {
        let (reader, writer, peer) = pipe();
        started
            .send((folder.to_path_buf(), peer))
            .map_err(|_| io::Error::other(NO_WORKER))?;
        Ok(ChildIo {
            stdin: Box::new(writer),
            stdout: Box::new(reader),
            stderr: Box::new(empty()),
            process: None,
        })
    });
    (spawner, workers)
}

fn reply() -> Vec<Turn> {
    vec![Turn::Text(REPLY)]
}

fn guarded_then_reply() -> Vec<Turn> {
    vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)]
}

/// `ssh host maki attach --stdio` with a pipe for ssh: each dial runs the
/// bridge to the daemon's socket, and [`Bridged::cut`] drops every link
/// as a lost network does.
struct Bridged {
    socket: PathBuf,
    links: Mutex<Vec<AbortOnDropHandle<()>>>,
}

impl Bridged {
    fn new(socket: &Path) -> Arc<Self> {
        Arc::new(Self {
            socket: socket.to_path_buf(),
            links: Mutex::default(),
        })
    }

    fn cut(&self) {
        lock(&self.links).clear();
    }
}

#[async_trait]
impl Dialer for Bridged {
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
        let (client, far) = duplex(PIPE_CAPACITY);
        let socket = self.socket.clone();
        let link = tokio::spawn(async move { bridge(&socket, far).await.expect(NOT_BRIDGED) });
        lock(&self.links).push(AbortOnDropHandle::new(link));
        let (reader, writer) = split(client);
        Ok((Box::new(reader), Box::new(writer)))
    }
}

/// The daemon on a socket under `dir`, its workers from `workers`, until
/// the trigger is dropped.
async fn daemon(dir: &Path, workers: &Arc<Workers>, state: &TempDir) -> (PathBuf, CancelTrigger) {
    let socket = dir.join(SOCKET_DIR).join(SOCKET_FILE);
    let bound = socket::listen(&socket).await.expect(LISTENS);
    let supervisor = Supervisor::new(workers.spawner(), storage(state), FEED_CAPACITY);
    let (trigger, stop) = CancelToken::new();
    tokio::spawn(run(bound, supervisor, socket.clone(), None, stop));
    (socket, trigger)
}

async fn attach(bridged: &Arc<Bridged>) -> RemoteHost {
    let dialer: Arc<dyn Dialer> = bridged.clone();
    RemoteHost::connect(dialer, FEED_CAPACITY)
        .await
        .expect(NOT_ATTACHED)
}

/// Asks for permission prompts, which the client answers.
fn answering_request(session: &SessionId) -> SubscribeRequest {
    let mut request = subscribe_request(session);
    request.subscriber.asks.permission = true;
    request
}

/// The catch-up, `ReplayComplete` last.
async fn catch_up(events: &mut EventStream) -> Vec<Sequenced> {
    let mut caught = Vec::new();
    while let Some(event) = events.next().await {
        let complete = matches!(event.event, SessionEvent::ReplayComplete);
        caught.push(event);
        if complete {
            return caught;
        }
    }
    panic!("{NOT_CAUGHT_UP}");
}

/// Every event up to the root run's end, which comes last.
async fn through_run_end(events: &mut EventStream) -> Vec<Sequenced> {
    let mut seen = Vec::new();
    while let Some(event) = events.next().await {
        let ended = event.origin.is_none() && matches!(event.event, SessionEvent::RunEnded { .. });
        seen.push(event);
        if ended {
            return seen;
        }
    }
    panic!("{NO_RUN}");
}

/// The permission ask the run waits on.
async fn asked(events: &mut EventStream) -> (AskId, Vec<Sequenced>) {
    let mut seen = Vec::new();
    while let Some(event) = events.next().await {
        if let SessionEvent::Ask { id, .. } = &event.event {
            let id = id.clone();
            seen.push(event);
            return (id, seen);
        }
        seen.push(event);
    }
    panic!("{NO_ASK}");
}

/// A lost link fails the calls on it, and the client sends again under the
/// same key, which the daemon acts on once. The next try waits for the
/// redial, so this never spins.
async fn resend(
    api: &dyn SessionApi,
    subscription: &SubscriptionId,
    key: CommandKey,
    command: Command,
) -> Result<CommandAck, ApiError> {
    loop {
        match api.send(subscription, key.clone(), command.clone()).await {
            Err(ApiError::Transport { .. }) => {}
            sent => return sent,
        }
    }
}

fn storage(state: &TempDir) -> StateDir {
    StateDir::from_path(state.path().to_path_buf())
}

fn policy() -> Policy {
    Policy {
        background: BackgroundMode::Blocking,
        questions: QuestionMode::Excluded,
        tools: ExcludedTools::default(),
    }
}

fn new_session(cwd: &Path) -> OpenSession {
    OpenSession::New {
        id: None,
        cwd: cwd.to_path_buf(),
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    }
}

fn resume_session(session: &SessionId) -> OpenSession {
    OpenSession::Resume {
        id: session.clone(),
        cwd: None,
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    }
}

fn subscribe_request(session: &SessionId) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber: Subscriber {
            attendance: Attendance::Interactive,
            asks: AskKinds::default(),
            ui: UiSupport::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: String::new(),
                kind: ClientKind::Tui,
            },
        },
        resume: None,
        rebind: None,
    }
}

/// A folder that ships a gated file nobody answered for.
fn gate(folder: &Path) {
    fs::create_dir(folder.join(".git")).unwrap();
    fs::create_dir(folder.join(".maki")).unwrap();
    fs::write(folder.join(".maki/init.lua"), GATED_INIT).unwrap();
}

async fn caught_up(events: &mut EventStream) {
    while let Some(event) = events.next().await {
        if matches!(event.event, SessionEvent::ReplayComplete) {
            return;
        }
    }
    panic!("{NOT_CAUGHT_UP}");
}

async fn expect(worker: &mut RawPeer, method: &str) -> Value {
    let message = worker.recv().await;
    assert_eq!(message[METHOD], method, "{WRONG_METHOD}");
    message
}

/// A worker of this build, which says the trust it started with.
fn this_build(trusted: Option<bool>) -> HostInfo {
    HostInfo {
        version: VERSION.into(),
        trusted,
        ..HostInfo::default()
    }
}

/// Answers the handshake as a native host of `info` does.
async fn greet_as(worker: &mut RawPeer, info: HostInfo) {
    let initialize = expect(worker, INITIALIZE).await;
    worker.answer(&initialize, native::initialize()).await;
    let asked = expect(worker, INFO).await;
    worker
        .answer(&asked, serde_json::to_value(info).unwrap())
        .await;
}

/// Takes the next worker's handshake and its open, answered as `session`,
/// and hands back the open's params.
async fn serve_open(
    workers: &mut UnboundedReceiver<(PathBuf, RawPeer)>,
    session: &SessionId,
) -> (PathBuf, RawPeer, Value) {
    serve_open_as(workers, session, None).await
}

/// [`serve_open`] by a worker that started under `trusted`.
async fn serve_open_as(
    workers: &mut UnboundedReceiver<(PathBuf, RawPeer)>,
    session: &SessionId,
    trusted: Option<bool>,
) -> (PathBuf, RawPeer, Value) {
    let (folder, mut worker) = workers.recv().await.expect(NO_WORKER);
    greet_as(&mut worker, this_build(trusted)).await;
    let open = expect(&mut worker, OPEN).await;
    answer_open(&mut worker, &open, session, &folder).await;
    (folder, worker, open[PARAMS].clone())
}

async fn answer_open(worker: &mut RawPeer, asked: &Value, session: &SessionId, folder: &Path) {
    let info = SessionInfo {
        id: session.clone(),
        cwd: folder.to_path_buf(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    worker.answer(asked, to_value(info)).await;
}

fn to_value(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

/// Takes a subscribe under `id`, whose catch-up folds to `queue`, and hands
/// back its stream.
async fn serve_subscribe(worker: &mut RawPeer, id: &str, queue: Vec<QueueItem>) -> u64 {
    let asked = expect(worker, SUBSCRIBE).await;
    answer_subscribe(worker, &asked, id, queue).await
}

async fn answer_subscribe(
    worker: &mut RawPeer,
    asked: &Value,
    id: &str,
    queue: Vec<QueueItem>,
) -> u64 {
    let told = SessionEvent::Queue { items: queue };
    answer_subscribe_with(worker, asked, id, told).await
}

/// Answers a subscribe under `id`, whose catch-up is `told` alone.
async fn answer_subscribe_with(
    worker: &mut RawPeer,
    asked: &Value,
    id: &str,
    told: SessionEvent,
) -> u64 {
    let subscribe: Subscribe = serde_json::from_value(asked[PARAMS].clone()).unwrap();
    for event in [told, SessionEvent::ReplayComplete] {
        let sequenced = Sequenced {
            seq: Seq(CAUGHT_UP),
            origin: None,
            by: None,
            event,
        };
        let event = Event {
            stream: subscribe.stream,
            sequenced,
        };
        worker.send(&notification(EVENT, to_value(event))).await;
    }
    let subscribed = Subscribed {
        id: SubscriptionId(id.into()),
        epoch: LogEpoch(EPOCH.into()),
    };
    worker.answer(asked, to_value(subscribed)).await;
    subscribe.stream
}

/// Ends the stream before the answer, as a host does, so the supervisor
/// has no stream left to drop.
async fn serve_detach(worker: &mut RawPeer, stream: u64) {
    let asked = expect(worker, DETACH).await;
    answer_detach(worker, &asked, stream).await;
}

async fn answer_detach(worker: &mut RawPeer, asked: &Value, stream: u64) {
    worker
        .send(&notification(END, to_value(Tagged { stream })))
        .await;
    worker.answer(asked, json!({})).await;
}

/// The next command the worker is sent, still to be answered.
async fn take_send(worker: &mut RawPeer) -> (Value, SendParams) {
    let asked = expect(worker, SEND).await;
    let params = serde_json::from_value(asked[PARAMS].clone()).unwrap();
    (asked, params)
}

async fn refuse(worker: &mut RawPeer, request: &Value, error: &ApiError) {
    let refused = json!({ JSONRPC: JSONRPC_VERSION, ID: request[ID], ERROR: rpc_error(error) });
    worker.send(&refused).await;
}

fn queued(item: &str) -> CommandAck {
    CommandAck::Queued {
        item: QueueItemId(item.into()),
    }
}

fn prompt() -> Command {
    Command::Prompt {
        input: PromptInput {
            text: PROMPT.into(),
            ..PromptInput::default()
        },
    }
}

fn yes(ask: AskId) -> Command {
    Command::Answer {
        ask,
        answer: AskAnswer::Trust {
            answer: TrustAnswer::Trust,
        },
    }
}

/// The prompt as a worker queues it under [`KEY`].
fn queued_prompt() -> QueueItem {
    QueueItem {
        id: QueueItemId(KEY.into()),
        by: None,
        work: QueuedWork::Prompt {
            input: PromptInput {
                text: PROMPT.into(),
                ..PromptInput::default()
            },
            mode: Mode::Build,
            workflow: false,
            command: None,
        },
        steer: false,
    }
}

/// A session of a gated folder nobody answered for, open on a worker that
/// started untrusted, with a client subscribed to it.
async fn opened_untrusted(
    supervisor: &Supervisor,
    workers: &mut UnboundedReceiver<(PathBuf, RawPeer)>,
    folder: &Path,
) -> (RawPeer, Subscription) {
    gate(folder);
    let session = SessionId(SESSION.into());
    let (opened, (_, mut worker, _)) = join(
        supervisor.open(new_session(folder)),
        serve_open_as(workers, &session, Some(false)),
    )
    .await;
    opened.expect(OPEN_FAILED);
    let (subscribed, _) = join(
        supervisor.subscribe(subscribe_request(&session)),
        serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()),
    )
    .await;
    (worker, subscribed.expect(SUBSCRIBE_FAILED))
}

/// The store trusts `folder` from now on, as a yes records, so the next
/// trust answer finds the worker's trust moved and lets it go.
fn trust_folder(state: &TempDir, folder: &Path) {
    let canonical = CanonicalFolder::resolve(folder).unwrap();
    project::grant(&storage(state), &TrustQuestion::for_folder(&canonical)).unwrap();
}

/// As `maki trust remove` does.
fn distrust_folder(state: &TempDir, folder: &Path) {
    TrustedFolders::new(&storage(state)).remove(folder).unwrap();
}

/// Answers the client's yes, then serves the restart it starts.
async fn serve_restart(worker: &mut RawPeer, queue: Vec<QueueItem>, give: bool) {
    let (answer, _) = take_send(worker).await;
    worker.answer(&answer, to_value(CommandAck::Accepted)).await;
    serve_taking(worker, queue, give).await;
}

/// The daemon reads the queue as `queue` and asks for each item, which
/// `give` says whether the worker gives up. The worker's input ends after.
async fn serve_taking(worker: &mut RawPeer, queue: Vec<QueueItem>, give: bool) {
    let stream = serve_subscribe(worker, TAKER_SUB, queue.clone()).await;
    for item in queue {
        let (asked, sent) = take_send(worker).await;
        assert_eq!(
            sent.command,
            Command::QueueRemove { item: item.id },
            "{NOT_TAKEN}"
        );
        match give {
            true => worker.answer(&asked, to_value(CommandAck::Accepted)).await,
            false => {
                let kept = ApiError::Rejected {
                    code: RejectCode::ItemNotQueued,
                    message: RAN_FIRST.into(),
                };
                refuse(worker, &asked, &kept).await;
            }
        }
    }
    serve_detach(worker, stream).await;
    assert!(worker.ended().await, "{NOT_HUNG_UP}");
}

/// [`opened_untrusted`] with [`PROMPT`] queued under [`KEY`], then a yes
/// whose restart takes it while the client watches, so the daemon holds it
/// for the next worker. The client leaves after.
async fn held_by_restart(
    supervisor: &Supervisor,
    workers: &mut UnboundedReceiver<(PathBuf, RawPeer)>,
    state: &TempDir,
    folder: &Path,
) {
    let (mut old, client) = opened_untrusted(supervisor, workers, folder).await;
    let queueing = async {
        let (asked, _) = take_send(&mut old).await;
        old.answer(&asked, to_value(queued(KEY))).await;
    };
    let sending = supervisor.send(&client.id, CommandKey(KEY.into()), prompt());
    let (prompted, ()) = join(sending, queueing).await;
    prompted.expect(NOT_QUEUED);
    trust_folder(state, folder);
    let answer = supervisor.send(
        &client.id,
        CommandKey(ANSWER_KEY.into()),
        yes(AskId(ASK.into())),
    );
    let (answered, ()) = join(answer, serve_restart(&mut old, vec![queued_prompt()], true)).await;
    answered.expect(NOT_ANSWERED);
}

/// Serves the next worker for the daemon's carry and a client back at
/// once, until nothing more comes, and hands back each command it was
/// sent. The open waits until the other caller is in too, so a second
/// open of the session shows.
async fn serve_carry_and_client(
    workers: &mut UnboundedReceiver<(PathBuf, RawPeer)>,
    session: &SessionId,
    trusted: bool,
) -> Vec<(CommandKey, Command)> {
    let (folder, mut worker) = workers.recv().await.expect(NO_WORKER);
    greet_as(&mut worker, this_build(Some(trusted))).await;
    let open = expect(&mut worker, OPEN).await;
    assert!(
        timeout(QUIET, worker.recv()).await.is_err(),
        "{REVIVED_TWICE}"
    );
    answer_open(&mut worker, &open, session, &folder).await;
    let (mut carrier, mut sent) = (None, Vec::new());
    while let Ok(asked) = timeout(QUIET, worker.recv()).await {
        match asked[METHOD].as_str() {
            Some(SUBSCRIBE) => {
                let subscribe: Subscribe = serde_json::from_value(asked[PARAMS].clone()).unwrap();
                let by_client = subscribe.request.subscriber.client.name == CLIENT;
                let id = if by_client { CLIENT_SUB } else { CARRIER_SUB };
                let stream = answer_subscribe(&mut worker, &asked, id, Vec::new()).await;
                if !by_client {
                    carrier = Some(stream);
                }
            }
            Some(SEND) => {
                let params: SendParams = serde_json::from_value(asked[PARAMS].clone()).unwrap();
                sent.push((params.key, params.command));
                worker.answer(&asked, to_value(queued(KEY))).await;
            }
            Some(DETACH) => {
                let stream = carrier.take().expect(NOT_CARRIED);
                answer_detach(&mut worker, &asked, stream).await;
            }
            _ => panic!("{REVIVED_TWICE}: {asked}"),
        }
    }
    sent
}

#[tokio::test]
async fn clients_attach_detach_and_reattach_to_a_session_of_one_worker() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::new(storage(&state), false);
    let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);

    let info = supervisor
        .open(new_session(folder.path()))
        .await
        .expect(OPEN_FAILED);
    let request = subscribe_request(&info.id);
    let mut first = supervisor
        .subscribe(request.clone())
        .await
        .expect(SUBSCRIBE_FAILED);
    let mut second = supervisor
        .subscribe(request.clone())
        .await
        .expect(SUBSCRIBE_FAILED);
    caught_up(&mut first.events).await;
    caught_up(&mut second.events).await;
    assert_ne!(first.id, second.id);

    supervisor.detach(&first.id).await.expect(DETACH_FAILED);
    let refused = supervisor
        .send(&first.id, CommandKey(KEY.into()), Command::EndInput)
        .await;
    assert!(
        matches!(refused, Err(ApiError::NotSubscribed { .. })),
        "{NOT_REFUSED}"
    );

    let mut again = supervisor.subscribe(request).await.expect(SUBSCRIBE_FAILED);
    caught_up(&mut again.events).await;
    assert_eq!(lock(&workers.models).len(), 1);
    assert_eq!(supervisor.workers()[0].sessions, 1);
}

/// `ssh host maki attach --stdio` end to end, ssh a pipe: a client runs a
/// prompt through the bridge and the socket, detaches and leaves, and the
/// next client finds the session live, with the run in its catch-up.
#[tokio::test]
async fn a_client_attaches_through_the_bridge_detaches_and_another_reattaches() {
    let state = TempDir::new().unwrap();
    let (folder, runtime) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::new(storage(&state), false);
    let (socket, _stop) = daemon(runtime.path(), &workers, &state).await;
    let bridged = Bridged::new(&socket);

    let first = attach(&bridged).await;
    let session = first
        .open(new_session(folder.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let mut watched = first
        .subscribe(subscribe_request(&session))
        .await
        .expect(SUBSCRIBE_FAILED);
    caught_up(&mut watched.events).await;
    first
        .send(&watched.id, CommandKey(KEY.into()), prompt())
        .await
        .expect(NOT_SENT);
    through_run_end(&mut watched.events).await;
    first.detach(&watched.id).await.expect(DETACH_FAILED);
    drop(watched);
    drop(first);

    let second = attach(&bridged).await;
    let live = ListFilter {
        live_only: true,
        ..ListFilter::default()
    };
    let listed = second.list(live).await.expect(NOT_LISTED);
    let ids: Vec<&SessionId> = listed.iter().map(|summary| &summary.id).collect();
    assert_eq!(ids, [&session], "{NOT_LIVE}");
    let mut again = second
        .subscribe(subscribe_request(&session))
        .await
        .expect(SUBSCRIBE_FAILED);
    let caught = catch_up(&mut again.events).await;
    let ran = caught
        .iter()
        .any(|event| matches!(event.event, SessionEvent::RunEnded { .. }));
    assert!(ran, "{RUN_NOT_KEPT}");
    assert_eq!(lock(&workers.models).len(), 1);
}

/// The ssh link drops while the run waits on its ask. The run stays in
/// its worker, the client dials through a new bridge, takes its stream
/// back from where it was and answers, and reads every later event once.
#[tokio::test]
async fn a_dropped_link_leaves_the_run_going_and_the_client_replays_it() {
    let state = TempDir::new().unwrap();
    let (folder, runtime) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::answering(storage(&state), false, guarded_then_reply);
    let (socket, _stop) = daemon(runtime.path(), &workers, &state).await;
    let bridged = Bridged::new(&socket);
    let client = attach(&bridged).await;
    let session = client
        .open(new_session(folder.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let mut watched = client
        .subscribe(answering_request(&session))
        .await
        .expect(SUBSCRIBE_FAILED);
    caught_up(&mut watched.events).await;
    client
        .send(&watched.id, CommandKey(KEY.into()), prompt())
        .await
        .expect(NOT_SENT);
    let (ask, mut seen) = asked(&mut watched.events).await;

    bridged.cut();
    let allow = Command::Answer {
        ask,
        answer: AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        },
    };
    resend(&client, &watched.id, CommandKey(ANSWER_KEY.into()), allow)
        .await
        .expect(NOT_SENT);
    seen.extend(through_run_end(&mut watched.events).await);

    // A `Ui` delivery is never logged and shares the seq before it.
    let seqs: Vec<u64> = seen
        .iter()
        .filter(|event| !matches!(event.event, SessionEvent::Ui { .. }))
        .map(|event| event.seq.0)
        .collect();
    assert!(
        seqs.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "{LOST_OR_REPEATED}: {seqs:?}"
    );
    assert_eq!(lock(&workers.models).len(), 1, "{RUN_NOT_KEPT}");
}

#[tokio::test]
async fn a_worker_crash_fails_requests_in_flight_naming_its_folder_and_the_session_comes_back() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let session = SessionId(SESSION.into());

    let (opened, (canonical, mut worker, _)) = join(
        supervisor.open(new_session(folder.path())),
        serve_open(&mut workers, &session),
    )
    .await;
    opened.expect(OPEN_FAILED);
    let crash = async {
        expect(&mut worker, SUBSCRIBE).await;
        drop(worker);
    };
    let (in_flight, ()) = join(supervisor.subscribe(subscribe_request(&session)), crash).await;

    let Err(ApiError::Transport { message }) = in_flight else {
        panic!("{NOT_NAMED}");
    };
    assert!(
        message.contains(&canonical.display().to_string()),
        "{NOT_NAMED}: {message}"
    );
    let live = ListFilter {
        live_only: true,
        ..ListFilter::default()
    };
    let listed = supervisor.list(live).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].state,
        Some(LiveState::Unreachable),
        "{NOT_UNREACHABLE}"
    );

    // The new worker dies too once it is asked to subscribe, which ends
    // the call: what it was asked to open is the point.
    let revive = async {
        let (_, mut worker, resumed) = serve_open(&mut workers, &session).await;
        expect(&mut worker, SUBSCRIBE).await;
        resumed
    };
    let (_, resumed) = join(supervisor.subscribe(subscribe_request(&session)), revive).await;
    assert_eq!(resumed[TYPE_FIELD], RESUME_TYPE, "{NOT_RESUMED}");
    assert_eq!(resumed[ID_FIELD], SESSION, "{NOT_RESUMED}");
}

#[tokio::test]
async fn a_client_request_reaches_only_its_own_folder_worker() {
    let state = TempDir::new().unwrap();
    let (folder_a, folder_b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let client_a = OpenSession::New {
        id: None,
        cwd: folder_a.path().to_path_buf(),
        policy: policy(),
        config: StartConfig {
            model: Some(CLIENT_MODEL.into()),
            ..StartConfig::default()
        },
        mcp_servers: vec![McpServerConfig::Stdio {
            name: CLIENT_SERVER.into(),
            command: MCP_COMMAND.into(),
            args: Vec::new(),
            env: vec![NameValue {
                name: CLIENT_SECRET_VAR.into(),
                value: CLIENT_SECRET.into(),
            }],
        }],
    };
    let session = SessionId(SESSION.into());

    let (opened, (_, _worker_a, _)) = join(
        supervisor.open(client_a),
        serve_open(&mut workers, &session),
    )
    .await;
    opened.expect(OPEN_FAILED);
    let (opened, (spawned_in, _worker_b, asked)) = join(
        supervisor.open(new_session(folder_b.path())),
        serve_open(&mut workers, &session),
    )
    .await;
    opened.expect(OPEN_FAILED);

    assert_eq!(spawned_in, folder_b.path().canonicalize().unwrap());
    let asked = asked.to_string();
    for leaked in [CLIENT_MODEL, CLIENT_SECRET, CLIENT_SERVER] {
        assert!(!asked.contains(leaked), "{LEAKED}: {asked}");
    }
}

/// Neither a client's env nor its flags can reach a worker's process: its
/// command line is fixed and its env is the daemon's own.
#[test]
fn a_worker_runs_a_fixed_command_with_the_daemon_env() {
    let env = vec![(OsString::from(DAEMON_VAR), OsString::from(DAEMON_VALUE))];
    let folder = Path::new(EXECUTABLE).parent().unwrap();
    let command = worker_command(Path::new(EXECUTABLE), folder, &env);
    let command = command.as_std();

    let args: Vec<&OsStr> = command.get_args().collect();
    assert_eq!(args, WORKER_ARGS.map(OsStr::new));
    let envs: HashMap<&OsStr, Option<&OsStr>> = command.get_envs().collect();
    let expected = HashMap::from([
        (OsStr::new(DAEMON_VAR), Some(OsStr::new(DAEMON_VALUE))),
        (OsStr::new(RELAYED_ENV), Some(OsStr::new(RELAYED_VALUE))),
    ]);
    assert_eq!(envs, expected);
    assert_eq!(command.get_current_dir(), Some(folder));
}

/// A client's env: a var of its own, and what the base env takes.
fn client_env(shell: Option<&Path>) -> Vec<(OsString, OsString)> {
    let mut vars: Vec<(OsString, OsString)> = [
        (PROFILE_VAR, CLIENT_SECRET),
        (HOME_VAR, CLIENT_HOME),
        (RUNTIME_DIR_VAR, CLIENT_RUNTIME_DIR),
    ]
    .into_iter()
    .map(|(name, value)| (name.into(), value.into()))
    .collect();
    vars.extend(env::var_os(PATH_VAR).map(|path| (PATH_VAR.into(), path)));
    vars.extend(shell.map(|shell| (SHELL_VAR.into(), shell.into())));
    vars
}

fn fake_shell(dir: &TempDir, script: &str) -> PathBuf {
    let shell = dir.path().join(SHELL_FILE);
    fs::write(&shell, script).unwrap();
    fs::set_permissions(&shell, Permissions::from_mode(SCRIPT_MODE)).unwrap();
    shell
}

/// A daemon maki starts runs on the user's login env, so a key exported in
/// a shell profile reaches every worker. The login shell runs on the base
/// env alone, so a client's own vars stay out, and the base env fills in
/// what the login env lacks.
#[test_case(PROFILE_VAR, None ; "client_profile_stays_out")]
#[test_case(KEY_VAR, Some(LOGIN_KEY) ; "profile_key_passes")]
#[test_case(HOME_VAR, Some(LOGIN_HOME) ; "login_value_wins")]
#[test_case(RUNTIME_DIR_VAR, Some(CLIENT_RUNTIME_DIR) ; "base_var_the_login_lacks_is_kept")]
#[tokio::test]
async fn a_daemon_runs_on_the_login_env_over_the_base_env(name: &str, expected: Option<&str>) {
    let dir = TempDir::new().unwrap();
    let script = format!(
        "#!/bin/sh\n\
         export {KEY_VAR}={LOGIN_KEY} {HOME_VAR}={LOGIN_HOME}\n\
         unset {RUNTIME_DIR_VAR}\n\
         eval \"$3\"\n"
    );
    let shell = fake_shell(&dir, &script);

    let started = launch_env(&base_env(client_env(Some(&shell)))).await;

    let value = started
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_os_str());
    assert_eq!(value, expected.map(OsStr::new), "{NOT_LOGIN_ENV}");
}

/// A profile that greets the user, or prints what looks like variables,
/// changes none.
#[tokio::test]
async fn a_noisy_profile_never_reaches_the_env() {
    let dir = TempDir::new().unwrap();
    let script = format!(
        "#!/bin/sh\n\
         export {KEY_VAR}={LOGIN_KEY}\n\
         printf '{NOISE}\\n{KEY_VAR}={NOISE}\\0{PROFILE_VAR}={NOISE}'\n\
         eval \"$3\"\n\
         printf '{PROFILE_VAR}={NOISE}\\0'\n"
    );
    let shell = fake_shell(&dir, &script);

    let started = launch_env(&base_env(client_env(Some(&shell)))).await;

    let key = (OsString::from(KEY_VAR), OsString::from(LOGIN_KEY));
    assert!(started.contains(&key), "{NOT_LOGIN_ENV}");
    let noisy = started.iter().any(|(name, value)| {
        [name, value]
            .iter()
            .any(|text| text.to_string_lossy().contains(NOISE))
    });
    assert!(!noisy, "{NOISE_IN_ENV}: {started:?}");
}

/// The job holds the shell's output, and a fifo that reads to its end only
/// once the job is gone.
#[tokio::test]
async fn a_job_the_profile_left_running_is_not_waited_on_and_is_killed() {
    let dir = TempDir::new().unwrap();
    let fifo = dir.path().join(FIFO);
    let made = process::Command::new(MKFIFO).arg(&fifo).status().unwrap();
    assert!(made.success(), "{NO_FIFO}");
    let script = format!(
        "#!/bin/sh\n\
         export {KEY_VAR}={LOGIN_KEY}\n\
         exec 3>'{}'\n\
         sleep {JOB_SECONDS} &\n\
         eval \"$3\"\n",
        fifo.display()
    );
    let shell = fake_shell(&dir, &script);
    let job_gone = spawn_blocking(move || fs::read(fifo));

    let base = base_env(client_env(Some(&shell)));
    let started = timeout(HANG_GUARD, launch_env(&base))
        .await
        .expect(JOB_WAITED_ON);

    let key = (OsString::from(KEY_VAR), OsString::from(LOGIN_KEY));
    assert!(started.contains(&key), "{JOB_WAITED_ON}");
    let gone = timeout(HANG_GUARD, job_gone).await.expect(JOB_LEFT);
    gone.unwrap().unwrap();
}

/// Nothing a failed shell printed reaches the daemon.
#[test_case(Some(FAILING_SHELL) ; "failing_shell")]
#[test_case(Some(EXECD_SHELL) ; "another_shell_execd")]
#[test_case(Some(ENVLESS_SHELL) ; "no_env_between_the_markers")]
#[test_case(None ; "shell_unset")]
#[tokio::test]
async fn without_a_login_env_a_daemon_runs_on_the_base_env(script: Option<&str>) {
    let dir = TempDir::new().unwrap();
    let shell = script.map(|script| fake_shell(&dir, script));
    let base = base_env(client_env(shell.as_deref()));

    assert_eq!(launch_env(&base).await, base, "{NOT_BASE_ENV}");
}

/// The paused clock runs the timeout out as soon as the shell keeps the
/// test waiting.
#[tokio::test(start_paused = true)]
async fn a_login_shell_that_hangs_leaves_the_base_env() {
    let dir = TempDir::new().unwrap();
    let base = base_env(client_env(Some(&fake_shell(&dir, HANGING_SHELL))));

    assert_eq!(launch_env(&base).await, base, "{NOT_BASE_ENV}");
}

/// A worker of an older build may read the wire otherwise, so it serves
/// nothing until the daemon is restarted on one version.
#[tokio::test]
async fn a_worker_of_another_version_is_refused_naming_both() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let older = HostInfo {
        version: OLDER_VERSION.into(),
        ..HostInfo::default()
    };
    let skewed = async {
        let (_, mut worker) = workers.recv().await.expect(NO_WORKER);
        greet_as(&mut worker, older).await;
        worker
    };

    let (opened, _worker) = join(supervisor.open(new_session(folder.path())), skewed).await;

    let Err(ApiError::Incompatible { message }) = opened else {
        panic!("{SKEW_TAKEN}");
    };
    for named in [OLDER_VERSION, VERSION, RESTART_COMMAND] {
        assert!(message.contains(named), "{message}");
    }
}

#[tokio::test]
async fn a_dropped_stream_takes_its_subscription_along() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::new(storage(&state), false);
    let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);
    let info = supervisor
        .open(new_session(folder.path()))
        .await
        .expect(OPEN_FAILED);
    let Subscription { id, mut events, .. } = supervisor
        .subscribe(subscribe_request(&info.id))
        .await
        .expect(SUBSCRIBE_FAILED);
    caught_up(&mut events).await;

    drop(events);

    let refused = supervisor
        .send(&id, CommandKey(KEY.into()), Command::EndInput)
        .await;
    assert!(
        matches!(refused, Err(ApiError::NotSubscribed { .. })),
        "{SUBSCRIPTION_KEPT}"
    );
}

/// A worker keeps the trust it chose at its start. One that chose other
/// than the store says now, like after an answer given while it started,
/// is let go before it runs anything.
#[tokio::test]
async fn a_worker_whose_trust_the_store_disagrees_with_is_replaced() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    gate(folder.path());
    let canonical = CanonicalFolder::resolve(folder.path()).unwrap();
    project::grant(&storage(&state), &TrustQuestion::for_folder(&canonical)).unwrap();
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let session = SessionId(SESSION.into());
    let replaced = async {
        let (_, mut untrusted) = workers.recv().await.expect(NO_WORKER);
        greet_as(&mut untrusted, this_build(Some(false))).await;
        assert!(untrusted.ended().await, "{NOT_RESTARTED}");
        serve_open(&mut workers, &session).await
    };

    let (opened, _) = join(supervisor.open(new_session(folder.path())), replaced).await;

    opened.expect(OPEN_FAILED);
}

async fn trust_ask(events: &mut EventStream) -> AskId {
    while let Some(event) = events.next().await {
        if let SessionEvent::Ask {
            id,
            ask: Ask::Trust { .. },
        } = event.event
        {
            return id;
        }
    }
    panic!("{NOT_ASKED}");
}

/// Folds the stream until the session replied and no run is open, which
/// holds whether its run ended before the subscribe, during its catch-up
/// or after it.
async fn replied(events: &mut EventStream) -> SessionView {
    let mut view = SessionView::default();
    while let Some(event) = events.next().await {
        view.apply(&event);
        let reply = view
            .root
            .transcript
            .iter()
            .any(|committed| committed.message.role == Role::Assistant);
        if reply && view.root.runs.iter().all(|run| run.ended.is_some()) {
            return view;
        }
    }
    panic!("{NO_RUN}");
}

/// The worker holds a prompt sent while the trust ask waits, even past a
/// yes that moves the folder's trust, and the daemon hands it to the
/// trusted worker that replaces it, which runs it once. Its client comes
/// back, so it runs there whichever of the daemon and the client sends it.
#[tokio::test]
async fn a_prompt_held_for_the_trust_ask_runs_once_in_the_trusted_worker() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    gate(folder.path());
    let workers = Workers::new(storage(&state), true);
    let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);
    let info = supervisor
        .open(new_session(folder.path()))
        .await
        .expect(OPEN_FAILED);
    let mut request = subscribe_request(&info.id);
    request.subscriber.asks.trust = true;
    let Subscription { id, mut events, .. } = supervisor
        .subscribe(request.clone())
        .await
        .expect(SUBSCRIBE_FAILED);
    let asked = trust_ask(&mut events).await;

    let held = supervisor.send(&id, CommandKey(KEY.into()), prompt()).await;
    assert!(
        matches!(held, Ok(CommandAck::Queued { .. })),
        "{NOT_QUEUED}"
    );
    supervisor
        .send(&id, CommandKey(ANSWER_KEY.into()), yes(asked))
        .await
        .expect(NOT_ANSWERED);
    drop(events);
    let Subscription { mut events, .. } =
        supervisor.subscribe(request).await.expect(SUBSCRIBE_FAILED);
    let view = replied(&mut events).await;

    let requests: Vec<usize> = lock(&workers.models)
        .iter()
        .map(ScriptedProvider::requests)
        .collect();
    assert_eq!(requests, [0, 1], "{NOT_RUN_ONCE}");
    assert!(view.queue.is_empty(), "{NOT_RUN_ONCE}");
    let serving: Vec<bool> = supervisor
        .workers()
        .into_iter()
        .filter(|worker| !worker.retiring)
        .map(|worker| worker.trusted)
        .collect();
    assert_eq!(serving, [true], "{NOT_TRUSTED}");
}

/// A restart carries only what the daemon took out of the old worker. An
/// item that worker kept, since a run took it first, ran there and is
/// never sent to the next one.
#[tokio::test]
async fn an_item_the_old_worker_kept_is_not_sent_again() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let (mut old, client) = opened_untrusted(&supervisor, &mut workers, folder.path()).await;
    trust_folder(&state, folder.path());
    let answer = supervisor.send(
        &client.id,
        CommandKey(ANSWER_KEY.into()),
        yes(AskId(ASK.into())),
    );

    let (answered, ()) = join(
        answer,
        serve_restart(&mut old, vec![queued_prompt()], false),
    )
    .await;
    answered.expect(NOT_ANSWERED);
    drop((old, client));

    let session = SessionId(SESSION.into());
    let back = async {
        let (_, mut new, _) = serve_open_as(&mut workers, &session, Some(true)).await;
        serve_subscribe(&mut new, CLIENT_SUB, Vec::new()).await;
        new
    };
    let (subscribed, mut new) = join(supervisor.subscribe(subscribe_request(&session)), back).await;
    let Subscription {
        id,
        events: _events,
        ..
    } = subscribed.expect(SUBSCRIBE_FAILED);
    let next = async {
        let (asked, sent) = take_send(&mut new).await;
        new.answer(&asked, to_value(CommandAck::Accepted)).await;
        sent.command
    };
    let ended = supervisor.send(&id, CommandKey(END_KEY.into()), Command::EndInput);
    let (_, next) = join(ended, next).await;
    assert_eq!(next, Command::EndInput, "{RESENT}");
}

/// A prompt on its way to the worker as a yes lets it go is acked before
/// the daemon reads the queue, so it moves to the next worker with the
/// rest instead of landing in a queue already taken.
#[tokio::test(start_paused = true)]
async fn a_prompt_in_flight_as_the_worker_is_let_go_moves_with_it() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let (mut old, client) = opened_untrusted(&supervisor, &mut workers, folder.path()).await;
    let restart = async {
        let (prompted, _) = take_send(&mut old).await;
        trust_folder(&state, folder.path());
        let answer = supervisor.send(
            &client.id,
            CommandKey(ANSWER_KEY.into()),
            yes(AskId(ASK.into())),
        );
        let serve = async {
            let (answered, _) = take_send(&mut old).await;
            old.answer(&answered, to_value(CommandAck::Accepted)).await;
            let read_early = timeout(QUIET, old.recv()).await;
            assert!(read_early.is_err(), "{NOT_WAITED}");
            old.answer(&prompted, to_value(queued(KEY))).await;
            serve_taking(&mut old, vec![queued_prompt()], true).await;
        };
        let (answered, ()) = join(answer, serve).await;
        answered.expect(NOT_ANSWERED);
    };

    let sending = supervisor.send(&client.id, CommandKey(KEY.into()), prompt());
    let (prompted, ()) = join(sending, restart).await;
    assert_eq!(prompted, Ok(queued(KEY)), "{NOT_QUEUED}");
    drop(old);
    let session = SessionId(SESSION.into());

    let (subscribed, sent) = join(
        supervisor.subscribe(subscribe_request(&session)),
        serve_carry_and_client(&mut workers, &session, true),
    )
    .await;

    subscribed.expect(SUBSCRIBE_FAILED);
    assert_eq!(sent, [(CommandKey(KEY.into()), prompt())], "{NOT_CARRIED}");
}

/// What a restart took goes to the next worker only while a client
/// watches its session. Once the client left it is dropped rather than run
/// with nobody watching, so it keeps the daemon neither busy nor awake.
#[tokio::test(start_paused = true)]
async fn held_work_is_dropped_once_its_client_left() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    held_by_restart(&supervisor, &mut workers, &state, folder.path()).await;

    let started = timeout(QUIET, workers.recv()).await;

    assert!(started.is_err(), "{RAN_UNWATCHED}");
    assert!(!supervisor.busy().await, "{STILL_HELD}");
    assert!(supervisor.idle().await, "{STILL_HELD}");
}

/// A prompt to a worker whose folder's trust changed since it started,
/// like after `maki trust remove`, never runs under the old trust: the
/// worker is let go before the prompt reaches it.
#[tokio::test]
async fn a_prompt_after_a_trust_change_lets_the_worker_go_first() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let (mut old, client) = opened_untrusted(&supervisor, &mut workers, folder.path()).await;
    trust_folder(&state, folder.path());

    let sending = supervisor.send(&client.id, CommandKey(KEY.into()), prompt());
    let (prompted, ()) = join(sending, serve_taking(&mut old, Vec::new(), true)).await;

    assert!(
        matches!(prompted, Err(ApiError::Transport { .. })),
        "{OLD_TRUST}"
    );
}

/// The same through a client's [`Outbox`]: the restart is no refusal to the
/// caller, which only subscribes again, and the prompt runs once.
#[tokio::test]
async fn a_prompt_posted_into_a_trust_restart_runs_once_in_the_next_worker() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    gate(folder.path());
    let workers = Workers::new(storage(&state), true);
    let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);
    let pipes = Pipes::new(Arc::new(supervisor), folder.path(), NO_LATENCY);
    let posting = async {
        let remote = RemoteHost::connect_to_stay(pipes, FEED_CAPACITY)
            .await
            .expect(NOT_ATTACHED);
        let session = remote
            .open(new_session(folder.path()))
            .await
            .expect(OPEN_FAILED)
            .id;
        let watched = remote
            .subscribe(subscribe_request(&session))
            .await
            .expect(SUBSCRIBE_FAILED);
        let outbox = Outbox::new(&remote, &watched);
        trust_folder(&state, folder.path());

        let ack = outbox.post(CommandKey(KEY.into()), prompt());
        watched.events.for_each(|_| async {}).await;
        let mut back = remote
            .subscribe(subscribe_request(&session))
            .await
            .expect(SUBSCRIBE_FAILED);
        outbox.subscribed(&back);

        assert_eq!(ack.await, Ok(queued(KEY)), "{NOT_SENT}");
        replied(&mut back.events).await;
    };
    timeout(HANG_GUARD, posting).await.expect(NO_RUN);
    let requests: Vec<usize> = lock(&workers.models)
        .iter()
        .map(ScriptedProvider::requests)
        .collect();
    assert_eq!(requests, [0, 1], "{NOT_RUN_ONCE}");
}

/// A client back while the daemon carries held work joins the daemon's
/// revive. Two opens of the session in the new worker would find the claim
/// the first took, and the held prompt still goes there exactly once.
#[tokio::test(start_paused = true)]
async fn a_client_back_during_the_carry_joins_its_revive() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    held_by_restart(&supervisor, &mut workers, &state, folder.path()).await;
    let session = SessionId(SESSION.into());

    let (subscribed, sent) = join(
        supervisor.subscribe(subscribe_request(&session)),
        serve_carry_and_client(&mut workers, &session, true),
    )
    .await;

    subscribed.expect(SUBSCRIBE_FAILED);
    assert_eq!(sent, [(CommandKey(KEY.into()), prompt())], "{NOT_CARRIED}");
}

fn live_as(session: &SessionId, state: LiveState) -> SessionSummary {
    SessionSummary {
        id: session.clone(),
        cwd: PathBuf::new(),
        title: None,
        updated_at: None,
        state: Some(state),
        needs_input: false,
    }
}

/// Lists `sessions` as live until the daemon ends the worker's input.
async fn serve_lists(mut worker: RawPeer, sessions: Vec<SessionSummary>) {
    while let Some(asked) = worker.next().await {
        assert_eq!(asked[METHOD], LIST, "{WRONG_METHOD}");
        let listed = Listed {
            sessions: sessions.clone(),
        };
        worker.answer(&asked, to_value(listed)).await;
    }
}

/// Nobody can answer an ask of a daemon no client reaches, so once a client
/// could no longer come back it waits for running work alone.
#[test_case(LiveState::RequiresAction, true ; "gives_up_on_an_ask")]
#[test_case(LiveState::Running, false ; "lets_a_run_finish")]
#[tokio::test(start_paused = true)]
async fn a_daemon_that_lost_its_socket_waits_past_the_grace_only_for_runs(
    run_state: LiveState,
    stops: bool,
) {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let runtime = TempDir::new().unwrap();
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let session = SessionId(SESSION.into());
    let (opened, (_, worker, _)) = join(
        supervisor.open(new_session(folder.path())),
        serve_open(&mut workers, &session),
    )
    .await;
    opened.expect(OPEN_FAILED);
    let socket = runtime.path().join(SOCKET_DIR).join(SOCKET_FILE);
    let bound = socket::listen(&socket).await.expect(LISTENS);
    fs::remove_file(&socket).unwrap();
    let (_trigger, stop) = CancelToken::new();
    let mut serving = Box::pin(join(
        run(bound, supervisor, socket, None, stop),
        serve_lists(worker, vec![live_as(&session, run_state)]),
    ));

    let within = timeout(rebind_grace() - MARGIN, &mut serving).await;
    assert!(within.is_err(), "{STOPPED_EARLY}");
    let past = timeout(MARGIN * 2, &mut serving).await;
    assert_eq!(past.is_ok(), stops, "{NOT_AS_EXPECTED}");
}

/// A session with two clients caught up on it, the second with the request
/// that rebinds it from there.
async fn two_clients(
    supervisor: &Supervisor,
    folder: &TempDir,
) -> (Subscription, Subscription, SubscribeRequest) {
    let session = supervisor
        .open(new_session(folder.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let request = subscribe_request(&session);
    let mut first = supervisor
        .subscribe(request.clone())
        .await
        .expect(SUBSCRIBE_FAILED);
    let mut second = supervisor
        .subscribe(request.clone())
        .await
        .expect(SUBSCRIBE_FAILED);
    caught_up(&mut first.events).await;
    let caught = catch_up(&mut second.events).await;
    let rebind = SubscribeRequest {
        resume: caught.last().map(|complete| ResumePoint {
            epoch: second.epoch.clone(),
            seq: complete.seq,
        }),
        rebind: Some(second.id.clone()),
        ..request
    };
    (first, second, rebind)
}

async fn read_end(subscription: Subscription) {
    let read: Vec<Sequenced> = subscription.events.collect().await;
    let ended = read
        .iter()
        .any(|event| matches!(event.event, SessionEvent::SessionEnded { .. }));
    assert!(ended, "{END_UNREAD}: {read:?}");
}

enum EndedBy {
    Close,
    Delete,
    /// Its input ended, and its last client left before the end.
    Itself,
}

/// Ends the session `watching` is on, which then has nothing left to read.
async fn end_session(
    supervisor: &Supervisor,
    session: &SessionId,
    watching: Subscription,
    by: EndedBy,
) {
    match by {
        EndedBy::Close => {
            supervisor.close(session.clone()).await.expect(NOT_ENDED);
            read_end(watching).await;
        }
        EndedBy::Delete => {
            supervisor.delete(session.clone()).await.expect(NOT_ENDED);
            read_end(watching).await;
        }
        EndedBy::Itself => {
            supervisor
                .send(&watching.id, CommandKey(END_KEY.into()), Command::EndInput)
                .await
                .expect(NOT_SENT);
            // Refused when the session ended first.
            let _ = supervisor.detach(&watching.id).await;
            drop(watching);
            timeout(HANG_GUARD, async { while lists_live(supervisor).await {} })
                .await
                .expect(NOT_ENDED);
        }
    }
}

async fn lists_live(supervisor: &Supervisor) -> bool {
    let live = ListFilter {
        live_only: true,
        ..ListFilter::default()
    };
    !supervisor.list(live).await.expect(NOT_LISTED).is_empty()
}

/// The daemon keeps the end of a session for a client that was cut off from
/// it, waits for that client while its grace lasts, and for nobody once the
/// client read it.
#[test_case(EndedBy::Close ; "closed_by_another_client")]
#[test_case(EndedBy::Delete ; "deleted_by_another_client")]
#[test_case(EndedBy::Itself ; "ended_unseen")]
#[tokio::test]
async fn a_client_cut_off_from_the_end_reads_it_and_a_drain_waits_for_it(by: EndedBy) {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::new(storage(&state), false);
    let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);
    let (mut first, cut_off, rebind) = two_clients(&supervisor, &folder).await;
    let session = rebind.session.clone();
    // Written to storage by its run, so there is something to delete.
    supervisor
        .send(&first.id, CommandKey(KEY.into()), prompt())
        .await
        .expect(NOT_SENT);
    through_run_end(&mut first.events).await;
    drop(cut_off);
    assert!(!supervisor.busy().await, "{AWAITED}");

    end_session(&supervisor, &session, first, by).await;
    assert!(supervisor.busy().await, "{NOT_AWAITED}");
    assert!(!supervisor.idle().await, "{NOT_AWAITED}");

    let rest = supervisor
        .subscribe(rebind.clone())
        .await
        .expect(END_UNREAD);
    assert_eq!(Some(&rest.id), rebind.rebind.as_ref(), "{END_UNREAD}");
    read_end(rest).await;
    assert!(!supervisor.busy().await, "{AWAITED}");
    assert!(supervisor.idle().await, "{AWAITED}");
}

/// Reading the end of the session as it was says nothing of the one resumed
/// under its id since, which stays reachable.
#[test_case(EndedBy::Close ; "closed_by_another_client")]
#[test_case(EndedBy::Itself ; "ended_unseen")]
#[tokio::test]
async fn a_client_reads_the_end_it_missed_after_the_session_was_resumed(by: EndedBy) {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let workers = Workers::new(storage(&state), false);
    let supervisor = Supervisor::new(workers.spawner(), storage(&state), FEED_CAPACITY);
    let (mut first, cut_off, rebind) = two_clients(&supervisor, &folder).await;
    let session = rebind.session.clone();
    // Written to storage by its run, so there is something to resume.
    supervisor
        .send(&first.id, CommandKey(KEY.into()), prompt())
        .await
        .expect(NOT_SENT);
    through_run_end(&mut first.events).await;
    drop(cut_off);
    end_session(&supervisor, &session, first, by).await;
    supervisor
        .open(resume_session(&session))
        .await
        .expect(OPEN_FAILED);

    let rest = supervisor.subscribe(rebind).await.expect(END_UNREAD);
    read_end(rest).await;

    let mut live = supervisor
        .subscribe(subscribe_request(&session))
        .await
        .expect(STILL_LIVE);
    caught_up(&mut live.events).await;
}

/// No stream tells the daemon of an end nobody was there for, so it asks the
/// worker. The worker keeps the log until the client that left could no
/// longer come back for it, and goes as idle after.
#[test_case(None, true ; "ended")]
#[test_case(Some(LiveState::Running), false ; "still_runs")]
#[tokio::test(start_paused = true)]
async fn a_worker_whose_session_ended_unheard_is_let_go_past_the_grace(
    run_state: Option<LiveState>,
    let_go: bool,
) {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let session = SessionId(SESSION.into());
    let (opened, (_, mut worker, _)) = join(
        supervisor.open(new_session(folder.path())),
        serve_open(&mut workers, &session),
    )
    .await;
    opened.expect(OPEN_FAILED);
    let (subscribed, _) = join(
        supervisor.subscribe(subscribe_request(&session)),
        serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()),
    )
    .await;
    drop(subscribed.expect(SUBSCRIBE_FAILED));
    expect(&mut worker, DROP).await;
    let listed = run_state.map(|run_state| live_as(&session, run_state));
    let mut serving = Box::pin(serve_lists(worker, listed.into_iter().collect()));

    let within = timeout(rebind_grace() - MARGIN, &mut serving).await;
    assert!(within.is_err(), "{LET_GO_EARLY}");
    let past = timeout(rebind_grace(), &mut serving).await;
    assert_eq!(past.is_ok(), let_go, "{NOT_LET_GO}");
}

async fn stays_quiet(worker: &mut RawPeer) {
    let more = timeout(QUIET, worker.recv()).await;
    assert!(more.is_err(), "{NOT_QUIET}");
}

/// A listing asked before a client resumed the session says nothing of the
/// one that runs since.
#[tokio::test(start_paused = true)]
async fn a_session_resumed_while_its_worker_lists_is_not_forgotten() {
    let (state, folder) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (spawner, mut workers) = scripted_workers();
    let supervisor = Supervisor::new(spawner, storage(&state), FEED_CAPACITY);
    let session = SessionId(SESSION.into());
    let (opened, (canonical, mut worker, _)) = join(
        supervisor.open(new_session(folder.path())),
        serve_open(&mut workers, &session),
    )
    .await;
    opened.expect(OPEN_FAILED);
    let listing = expect(&mut worker, LIST).await;
    // The paused clock moves on, so the resume is later than the listing.
    stays_quiet(&mut worker).await;
    let resuming = async {
        // Asked by the open, which would start one that ended anew.
        let still_live = expect(&mut worker, LIST).await;
        let listed = Listed {
            sessions: vec![live_as(&session, LiveState::Idle)],
        };
        worker.answer(&still_live, to_value(listed)).await;
        let open = expect(&mut worker, OPEN).await;
        answer_open(&mut worker, &open, &session, &canonical).await;
    };
    let (resumed, ()) = join(supervisor.open(resume_session(&session)), resuming).await;
    resumed.expect(OPEN_FAILED);

    let ended = Listed {
        sessions: Vec::new(),
    };
    worker.answer(&listing, to_value(ended)).await;
    // The daemon reads the listing before the subscribe watches the session.
    stays_quiet(&mut worker).await;

    let (subscribed, _) = timeout(
        QUIET,
        join(
            supervisor.subscribe(subscribe_request(&session)),
            serve_subscribe(&mut worker, CLIENT_SUB, Vec::new()),
        ),
    )
    .await
    .expect(STILL_LIVE);
    subscribed.expect(STILL_LIVE);
}
