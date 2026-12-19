//! The `SessionApi` contract across the native wire: the API suite on a
//! [`RemoteHost`] that reaches a [`LocalHost`] through `maki acp` over a
//! pipe. Then what only a wire can break: order, a lost connection, values
//! one side cannot name, and where a login runs.

use std::array;
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join;
use futures::{FutureExt, StreamExt};
use maki_protocol::testing::FakeHost;
use maki_protocol::testing::fixtures::{Fixture, load};
use maki_protocol::{
    ApiError, AskAnswer, AskKinds, Attendance, ClientInfo, ClientKind, Command, CommandAck,
    CommandKey, EventStream, HostInfo, ListFilter, LogEpoch, LoginFlow, LoginPage, LoginRequest,
    LoginSite, OpenSession, PermissionAnswer, PromptInput, RejectCode, Seq, Sequenced, SessionApi,
    SessionEvent, SessionId, SessionInfo, SessionView, StartConfig, SubscribeRequest, Subscriber,
    Subscription, SubscriptionId, UiSupport,
};
use maki_providers::LOG_FORMAT_VERSION;
use maki_server::every_case;
use maki_server::services::models::ModelCatalog;
use maki_server::testing::{
    self, Case, LOGIN_CODE, LOGIN_PASTE, LOGIN_PROVIDER, LOGIN_URL, ScriptedProvider, Turn,
    guarded_call,
};
use maki_server::{HostSettings, LocalHost};
use maki_storage::StateDir;
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;
use tokio::io::{copy_bidirectional, duplex, split};
use tokio::sync::watch;
use tokio::task::unconstrained;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use super::frontend::OUTPUT_BUDGET;
use super::{
    DETACH, DROP, Detach, END, EVENT, Event, INFO, OPEN, PROTOCOL_VERSION, SEND,
    SESSION_API_VERSION, SUBSCRIBE, StreamTag, Subscribe, Subscribed, Tagged, api_error,
    check_initialized, initialize, initialize_at, rpc_error,
};
use crate::connection::test_support::{RawPeer, cancel_request, notification, pipe, request};
use crate::connection::{
    ERROR, ID, JSONRPC, JSONRPC_VERSION, METHOD, PARAMS, RESULT, RpcError, lock,
};
use crate::front::{self, INITIALIZE};
use crate::remote_host::{
    DialedReader, DialedWriter, Dialer, NEWER_MESSAGES, RemoteHost, TIMED_OUT,
};
use crate::server::{Service, serve_on};

const PIPE_CAPACITY: usize = 64 * 1024;
const FEED_CAPACITY: usize = 64;
const CLIENT: &str = "contract";
const SESSION: &str = "fixture-session";
const FIRST: &str = "k-1";
const SECOND: &str = "k-2";
const PROMPT: &str = "go";
const REPLY: &str = "done";
const DRAFT: &str = "half a thought";
const DRAFTS: usize = 3;
const GUARDED_CALL: &str = "toolu_guarded";
const TYPE_FIELD: &str = "type";
const FUTURE_EVENT: &str = "_sh.maki/from_a_newer_host";
const FUTURE_FIELD: &str = "detail";
const V1_OFFERED: &str = "offered ACP v1";
const V2_OFFERED: &str = "offered ACP v2";
const NEWER_SESSION_API: &str = "speaks session api";
const PEER: &str = "the host";
const CONNECT_FAILED: &str = "the remote host connects";
const OPEN_FAILED: &str = "the session opens";
const SUBSCRIBE_FAILED: &str = "the subscription is made";
const SEND_FAILED: &str = "the command is sent";
const CLOSE_FAILED: &str = "the session closes";
const LOGIN_FAILED: &str = "the login starts";
const STREAM_ENDED: &str = "the stream ends only when told to";
const NO_PIPE: &str = "dialed only once";
const ACK_OVERTOOK: &str = "the ack overtook the command's events";
const RESUME_DIVERGED: &str = "the rebound stream folds to another view";
const LOST_OR_REPEATED: &str = "an event was lost or repeated across the reconnect";
const NOT_PASSED_ON: &str = "an event crossed the wire changed";
const ACP_TAKEN: &str = "a host that only speaks ACP was taken for a maki host";
const ANSWERED: &str = "a host that never answered was taken as connected";
const NEWER_TAKEN: &str = "a host whose messages this build cannot read was taken";
const NOT_SETTLED: &str = "the host did not answer the session api both speak";
const SUBSCRIPTION: &str = "scripted-subscription";
const EPOCH: &str = "scripted-epoch";
const CAUGHT_UP: u64 = 7;
const SLOW_STREAM: StreamTag = 1;
const DROPPED_STREAM: StreamTag = 2;
const KEPT_STREAM: StreamTag = 3;
const SLOW_FEED_CAPACITY: usize = 4;
const DRAFT_BYTES: usize = 16 * 1024;
/// Twice what the connection may hold unwritten.
const FLOOD: usize = 2 * OUTPUT_BUDGET / DRAFT_BYTES;
const LIVE_EVENTS: u64 = 2;
const STREAM_FIELD: &str = "stream";
const ID_FIELD: &str = "id";
const WRONG_METHOD: &str = "the client sent another method";
const UNBOUNDED: &str = "a client that never reads got every event: nothing bounded it";
const ATTEND_REVERTED: &str = "the rebind reverted an attend the host may have applied";
const NOT_REBOUND: &str = "the stream was not taken back on the next connection";
const NOT_CANCELLED: &str = "the rebind of a stream let go was not cancelled";
const ATTACHED_ANYWAY: &str = "a stream dropped while subscribing was attached";
const NOT_DETACHED: &str = "the subscription minted for a given-up subscribe was not detached";
const NOT_RESENT: &str = "the retried open is not the one sent first";
const NOT_MADE: &str = "the retry did not read the session it made";
/// Longer than anything the client waits on by itself, like every redial
/// and handshake. Free on the paused clock, which jumps to it once every
/// task waits.
const HANG_GUARD: Duration = Duration::from_secs(60 * 60);
const HUNG: &str = "the test hung: what it waited for never came";

/// Dials `maki acp` serving `host` to a client on another machine, over
/// in-memory pipes that [`Pipes::cut`] breaks as a lost network does.
struct Pipes {
    host: Arc<dyn SessionApi>,
    cwd: PathBuf,
    links: Mutex<Vec<AbortOnDropHandle<()>>>,
}

impl Pipes {
    fn new(host: Arc<dyn SessionApi>, cwd: &Path) -> Arc<Self> {
        Arc::new(Self {
            host,
            cwd: cwd.to_path_buf(),
            links: Mutex::default(),
        })
    }

    /// Breaks every connection dialed so far.
    fn cut(&self) {
        lock(&self.links).clear();
    }

    fn service(&self) -> Service {
        Service {
            host: Arc::clone(&self.host),
            catalog: Arc::new(watch::channel(ModelCatalog::default()).0),
            launch_dir: self.cwd.clone(),
            child_env: Vec::new(),
            relay: false,
            background: false,
            home: None,
            login_site: LoginSite::Remote,
        }
    }
}

#[async_trait]
impl Dialer for Pipes {
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
        let (client, mut near) = duplex(PIPE_CAPACITY);
        let (mut far, served) = duplex(PIPE_CAPACITY);
        let (reader, writer) = split(served);
        tokio::spawn(serve_on(self.service(), reader, writer));
        let link = tokio::spawn(async move {
            let _ = copy_bidirectional(&mut near, &mut far).await;
        });
        lock(&self.links).push(AbortOnDropHandle::new(link));
        let (reader, writer) = split(client);
        Ok((Box::new(reader), Box::new(writer)))
    }
}

/// Hands out prepared pipes, one per dial.
struct Prepared(Mutex<VecDeque<(DialedReader, DialedWriter)>>);

#[async_trait]
impl Dialer for Prepared {
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
        lock(&self.0)
            .pop_front()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, NO_PIPE))
    }
}

/// `N` dials, each answered by a host the test speaks for.
fn scripted<const N: usize>() -> (Arc<dyn Dialer>, [RawPeer; N]) {
    let mut pipes = VecDeque::new();
    let peers = array::from_fn(|_| {
        let (reader, writer, peer) = pipe();
        let dialed: (DialedReader, DialedWriter) = (Box::new(reader), Box::new(writer));
        pipes.push_back(dialed);
        peer
    });
    (Arc::new(Prepared(Mutex::new(pipes))), peers)
}

/// Answers a dial as a native host does.
async fn greet(host: &mut RawPeer) {
    greet_as(host, HostInfo::default()).await;
}

async fn greet_as(host: &mut RawPeer, info: HostInfo) {
    let initialize = expect(host, INITIALIZE).await;
    host.answer(&initialize, super::initialize()).await;
    let asked = expect(host, INFO).await;
    host.answer(&asked, to_value(info)).await;
}

async fn expect(peer: &mut RawPeer, method: &str) -> Value {
    let message = peer.recv().await;
    assert_eq!(message[METHOD], method, "{WRONG_METHOD}");
    message
}

/// Takes a subscribe under `id`, with a catch-up that ends at
/// [`CAUGHT_UP`]: the resume point of a first one, and nothing to replay
/// for a rebind from there.
async fn serve_subscribe(host: &mut RawPeer, id: &SubscriptionId) -> Subscribe {
    let asked = expect(host, SUBSCRIBE).await;
    let subscribe: Subscribe = serde_json::from_value(asked[PARAMS].clone()).unwrap();
    let complete = Event {
        stream: subscribe.stream,
        sequenced: replay_complete(CAUGHT_UP),
    };
    host.send(&notification(EVENT, to_value(complete))).await;
    let subscribed = Subscribed {
        id: id.clone(),
        epoch: LogEpoch(EPOCH.into()),
    };
    host.answer(&asked, to_value(subscribed)).await;
    subscribe
}

/// A [`RemoteHost`] on scripted hosts, subscribed on the first.
async fn subscribed_remote(
    first: &mut RawPeer,
    dialer: Arc<dyn Dialer>,
) -> (RemoteHost, Subscription) {
    let (remote, ()) = join(RemoteHost::connect(dialer, FEED_CAPACITY), greet(first)).await;
    let remote = remote.expect(CONNECT_FAILED);
    let id = SubscriptionId(SUBSCRIPTION.into());
    let request = subscribe_request(&SessionId(SESSION.into()));
    let (subscription, _) = join(remote.subscribe(request), serve_subscribe(first, &id)).await;
    (remote, subscription.expect(SUBSCRIBE_FAILED))
}

fn replay_complete(seq: u64) -> Sequenced {
    Sequenced {
        seq: Seq(seq),
        origin: None,
        by: None,
        event: SessionEvent::ReplayComplete,
    }
}

fn to_value(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

/// The near end of `maki acp` serving `host`, where the test is the client.
async fn native_client(host: Arc<dyn SessionApi>, cwd: &Path) -> RawPeer {
    let (reader, writer, mut client) = pipe();
    let pipes = Pipes::new(host, cwd);
    tokio::spawn(serve_on(pipes.service(), reader, writer));
    client
        .send(&request(json!(0), INITIALIZE, initialize()))
        .await;
    client.recv().await;
    client
}

fn subscribe_params(stream: StreamTag, session: &SessionId) -> Value {
    to_value(Subscribe {
        stream,
        request: subscribe_request(session),
    })
}

/// The host a case runs on, and the folder it keeps its sessions in.
fn local_host(script: Vec<Turn>, settings: HostSettings) -> (Arc<LocalHost>, TempDir) {
    let state = TempDir::new().unwrap();
    let storage = StateDir::from_path(state.path().to_path_buf());
    let provider = ScriptedProvider::new(script);
    (
        Arc::new(testing::local_host(provider, storage, settings)),
        state,
    )
}

async fn remote_host(pipes: &Arc<Pipes>, feed_capacity: usize) -> RemoteHost {
    let dialer: Arc<dyn Dialer> = pipes.clone();
    RemoteHost::connect(dialer, feed_capacity)
        .await
        .expect(CONNECT_FAILED)
}

every_case! {
    #[tokio::test(start_paused = true)]
    async fn the_api_suite_passes_on_a_remote_host(case: Case) {
        let cwd = TempDir::new().unwrap();
        let (host, _state) = local_host(case.script(), case.settings());
        let pipes = Pipes::new(host, cwd.path());
        let remote = remote_host(&pipes, case.settings().feed_capacity).await;
        case.run(&remote, cwd.path()).await;
    }
}

/// Fails a test that would otherwise wait forever. What it runs must not
/// spin, or the paused clock never gets to the guard.
async fn guarded<T>(test: impl Future<Output = T>) -> T {
    timeout(HANG_GUARD, test).await.expect(HUNG)
}

/// Answers a dial's `initialize` as a peer the client cannot speak to.
async fn refuse(host: &mut RawPeer, answer: Value) {
    let initialize = expect(host, INITIALIZE).await;
    host.answer(&initialize, answer).await;
}

/// What a maki that only speaks ACP `version` answers.
fn acp(version: u64) -> Value {
    json!({ PROTOCOL_VERSION: version })
}

/// What a maki host of a later, breaking session api answers.
fn newer_session_api() -> Value {
    initialize_at(SESSION_API_VERSION + 1)
}

/// One subscription, read through and folded.
struct Reader {
    id: SubscriptionId,
    events: EventStream,
    view: SessionView,
    /// The `seq` its catch-up folded up to.
    caught_up: Seq,
    /// The `seq` of each live event read.
    seqs: Vec<Seq>,
}

impl Reader {
    async fn attach(api: &dyn SessionApi, session: &SessionId) -> Self {
        let Subscription { id, mut events, .. } = api
            .subscribe(subscribe_request(session))
            .await
            .expect(SUBSCRIBE_FAILED);
        let mut view = SessionView::default();
        let caught_up = loop {
            let event = events.next().await.expect(STREAM_ENDED);
            view.apply(&event);
            if matches!(event.event, SessionEvent::ReplayComplete) {
                break event.seq;
            }
        };
        Self {
            id,
            events,
            view,
            caught_up,
            seqs: Vec::new(),
        }
    }

    async fn find<T>(&mut self, pick: impl Fn(&Sequenced) -> Option<T>) -> T {
        loop {
            let event = self.events.next().await.expect(STREAM_ENDED);
            self.view.apply(&event);
            self.seqs.push(event.seq);
            if let Some(picked) = pick(&event) {
                return picked;
            }
        }
    }

    async fn read_to(&mut self, seq: Seq) {
        if self.seqs.last().copied().unwrap_or(self.caught_up) < seq {
            self.find(|event| (event.seq >= seq).then_some(())).await;
        }
    }

    /// What the stream already holds, read without waiting.
    fn ready(&mut self) -> Vec<Sequenced> {
        let mut ready = Vec::new();
        while let Some(Some(event)) = unconstrained(self.events.next()).now_or_never() {
            self.view.apply(&event);
            self.seqs.push(event.seq);
            ready.push(event);
        }
        ready
    }
}

fn subscriber() -> Subscriber {
    Subscriber {
        attendance: Attendance::Interactive,
        asks: AskKinds {
            permission: true,
            ..AskKinds::default()
        },
        ui: UiSupport::default(),
        client: ClientInfo {
            name: CLIENT.into(),
            version: CLIENT.into(),
            kind: ClientKind::Tui,
        },
    }
}

fn subscribe_request(session: &SessionId) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber: subscriber(),
        resume: None,
        rebind: None,
    }
}

fn new_session(cwd: &Path) -> OpenSession {
    OpenSession::New {
        id: None,
        cwd: cwd.to_path_buf(),
        policy: front::policy(false, false),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    }
}

fn key(key: &str) -> CommandKey {
    CommandKey(key.into())
}

fn prompt() -> Command {
    Command::Prompt {
        input: PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        },
    }
}

/// A lost connection fails the calls on it, and the client sends again
/// under the same key, which the host acts on once (decision 15). The next
/// try waits for the redial, so this never spins.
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

/// The host puts a command's events on the stream before it acks, and the
/// wire keeps that order, so the ack finds them read already (decision 15).
#[tokio::test(start_paused = true)]
async fn a_commands_events_reach_the_stream_before_its_ack() {
    let cwd = TempDir::new().unwrap();
    let (host, _state) = local_host(Vec::new(), HostSettings::default());
    let pipes = Pipes::new(host, cwd.path());
    let remote = remote_host(&pipes, FEED_CAPACITY).await;
    let session = remote
        .open(new_session(cwd.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let mut reader = Reader::attach(&remote, &session).await;

    for nth in 0..DRAFTS {
        let draft = Command::SetDraft {
            text: format!("{DRAFT} {nth}"),
        };
        remote
            .send(&reader.id, key(&format!("{FIRST}-{nth}")), draft)
            .await
            .expect(SEND_FAILED);
        let drafted = reader
            .ready()
            .into_iter()
            .any(|event| matches!(event.event, SessionEvent::Draft { .. }));
        assert!(drafted, "{ACK_OVERTOOK}");
    }

    remote.close(session).await.expect(CLOSE_FAILED);
}

/// A connection lost while a run waits on its ask: the client dials again,
/// takes its subscription back from where it left off, and answers. Its
/// stream reads every event once, in order, and folds to what a client
/// that never left sees.
#[tokio::test(start_paused = true)]
async fn a_dropped_connection_rebinds_with_nothing_lost_or_repeated() {
    let cwd = TempDir::new().unwrap();
    let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
    let (host, _state) = local_host(script, HostSettings::default());
    let pipes = Pipes::new(host.clone(), cwd.path());
    let remote = remote_host(&pipes, FEED_CAPACITY).await;
    let session = remote
        .open(new_session(cwd.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let mut reader = Reader::attach(&remote, &session).await;
    remote
        .send(&reader.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    let ask = reader
        .find(|event| match &event.event {
            SessionEvent::Ask { id, .. } => Some(id.clone()),
            _ => None,
        })
        .await;

    pipes.cut();
    let allow = Command::Answer {
        ask,
        answer: AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        },
    };
    resend(&remote, &reader.id, key(SECOND), allow)
        .await
        .expect(SEND_FAILED);
    reader
        .find(|event| {
            matches!(event.event, SessionEvent::RunEnded { .. } if event.origin.is_none())
                .then_some(())
        })
        .await;

    let stayed = Reader::attach(&*host, &session).await;
    reader.read_to(stayed.caught_up).await;
    assert_eq!(reader.view, stayed.view, "{RESUME_DIVERGED}");
    let every_seq: Vec<Seq> = (reader.caught_up.0 + 1..=stayed.caught_up.0)
        .map(Seq)
        .collect();
    assert_eq!(reader.seqs, every_seq, "{LOST_OR_REPEATED}");

    remote.close(session).await.expect(CLOSE_FAILED);
}

/// A host newer than the client sends values the client cannot name.
/// Every recorded event crosses unchanged, and a new variant reads as
/// `Unknown`, whole, in the catch-up and live.
#[test_case(Fixture::BackgroundWake ; "background_wake")]
#[test_case(Fixture::Subagent ; "subagent")]
#[test_case(Fixture::RetryMidStream ; "retry_mid_stream")]
#[test_case(Fixture::Cancel ; "cancel")]
#[tokio::test(start_paused = true)]
async fn an_old_fixture_reads_new_variants_as_unknown(fixture: Fixture) {
    let cwd = TempDir::new().unwrap();
    let mut log = load(fixture);
    let head = log.last().map_or(0, |last| last.seq.0) + 1;
    log.push(future_event(head));
    let info = SessionInfo {
        id: SessionId(SESSION.into()),
        cwd: cwd.path().to_path_buf(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    let fake = Arc::new(FakeHost::new(info.clone(), log.clone()));
    let pipes = Pipes::new(fake.clone(), cwd.path());
    let remote = remote_host(&pipes, FEED_CAPACITY).await;

    let mut reader = Reader::attach(&remote, &info.id).await;
    let complete = Sequenced {
        seq: Seq(head),
        origin: None,
        by: None,
        event: SessionEvent::ReplayComplete,
    };
    let mut local = SessionView::default();
    log.into_iter()
        .map(|event| Sequenced {
            seq: Seq(head),
            ..event
        })
        .chain([complete])
        .for_each(|event| local.apply(&event));
    assert_eq!(reader.view, local, "{NOT_PASSED_ON}");

    let live = future_event(head + 1);
    fake.push(live.clone());
    let read = reader.find(|event| Some(event.clone())).await;
    assert_eq!(read, live, "{NOT_PASSED_ON}");
}

fn future_event(seq: u64) -> Sequenced {
    Sequenced {
        seq: Seq(seq),
        origin: None,
        by: None,
        event: SessionEvent::Unknown(json!({ TYPE_FIELD: FUTURE_EVENT, FUTURE_FIELD: seq })),
    }
}

/// Where the user sits is the transport's to say, never the client's: a
/// client that claims to sit by the host still gets the device code a
/// remote one does (decision 9). Its paste signs it in on the host.
#[tokio::test(start_paused = true)]
async fn a_login_runs_where_the_transport_says() {
    let cwd = TempDir::new().unwrap();
    let (host, _state) = local_host(Vec::new(), HostSettings::default());
    let pipes = Pipes::new(host, cwd.path());
    let remote = remote_host(&pipes, FEED_CAPACITY).await;
    assert!(
        remote
            .info()
            .logins
            .iter()
            .any(|login| login.id == LOGIN_PROVIDER)
    );

    let request = LoginRequest {
        provider: LOGIN_PROVIDER.into(),
    };
    let LoginFlow { page, paste, done } = remote
        .login(request, LoginSite::Local)
        .await
        .expect(LOGIN_FAILED);
    let shown = LoginPage {
        url: LOGIN_URL.into(),
        code: Some(LOGIN_CODE.into()),
        paste: true,
    };
    assert_eq!(page, Some(shown));
    paste.unbounded_send(LOGIN_PASTE.into()).unwrap();
    assert_eq!(done.await, Ok(()));
}

/// A maki that only speaks ACP answers a maki peer's `initialize` with
/// the version it picked, and a maki host of a later session api with that
/// one. Either is refused under what it offered, and for good: met on a
/// redial, it stops the redialing. Had the client dialed on, it would have
/// found no host, and the call would fail with that instead.
#[test_case(acp(1), V1_OFFERED, false ; "v1_at_connect")]
#[test_case(acp(2), V2_OFFERED, false ; "v2_at_connect")]
#[test_case(acp(1), V1_OFFERED, true ; "v1_on_redial")]
#[test_case(acp(2), V2_OFFERED, true ; "v2_on_redial")]
#[test_case(newer_session_api(), NEWER_SESSION_API, false ; "newer_session_api_at_connect")]
#[test_case(newer_session_api(), NEWER_SESSION_API, true ; "newer_session_api_on_redial")]
#[tokio::test(start_paused = true)]
async fn a_host_of_another_wire_is_refused_for_good(answer: Value, offered: &str, on_redial: bool) {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let connect = RemoteHost::connect(dialer, FEED_CAPACITY);
    let refused = match on_redial {
        false => join(connect, refuse(&mut first, answer)).await.0.err(),
        true => {
            let (remote, ()) = join(connect, greet(&mut first)).await;
            let remote = remote.expect(CONNECT_FAILED);
            drop(first);
            guarded(refuse(&mut second, answer)).await;
            guarded(remote.list(ListFilter::default())).await.err()
        }
    };
    let Some(ApiError::Incompatible { message }) = refused else {
        panic!("{ACP_TAKEN}");
    };
    assert!(message.contains(offered), "{message}");
}

/// A host answers a client of a later session api with the version both
/// speak, the lower one. That client then refuses it, but by name.
#[tokio::test(start_paused = true)]
async fn a_host_answers_the_session_api_both_speak() {
    let cwd = TempDir::new().unwrap();
    let (host, _state) = local_host(Vec::new(), HostSettings::default());
    let (reader, writer, mut client) = pipe();
    tokio::spawn(serve_on(
        Pipes::new(host, cwd.path()).service(),
        reader,
        writer,
    ));
    client
        .send(&request(json!(0), INITIALIZE, newer_session_api()))
        .await;
    let answer = client.recv().await;
    assert!(
        check_initialized(&answer[RESULT], PEER).is_ok(),
        "{NOT_SETTLED}: {answer}"
    );
}

/// `Role` and `MessageKind` have no `Unknown`, so a host that writes
/// messages in a newer format is refused for good, naming both formats,
/// rather than have whole messages dropped.
#[tokio::test(start_paused = true)]
async fn a_host_with_newer_messages_is_refused_for_good() {
    let (dialer, [mut host]) = scripted::<1>();
    let newer = HostInfo {
        message_format: LOG_FORMAT_VERSION + 1,
        ..HostInfo::default()
    };
    let connect = RemoteHost::connect(dialer, FEED_CAPACITY);
    let (connected, ()) = guarded(join(connect, greet_as(&mut host, newer))).await;
    let Err(ApiError::Incompatible { message }) = connected else {
        panic!("{NEWER_TAKEN}");
    };
    assert!(message.contains(NEWER_MESSAGES), "{message}");
    for format in [LOG_FORMAT_VERSION + 1, LOG_FORMAT_VERSION] {
        assert!(message.contains(&format.to_string()), "{message}");
    }
}

/// A peer that takes the connection and never answers is given up on once
/// the handshake's deadline passed.
#[tokio::test(start_paused = true)]
async fn a_host_that_never_answers_times_out() {
    let (dialer, [mut silent]) = scripted::<1>();
    let connect = RemoteHost::connect(dialer, FEED_CAPACITY);
    let (connected, _) = guarded(join(connect, expect(&mut silent, INITIALIZE))).await;
    let Err(ApiError::Transport { message }) = connected else {
        panic!("{ANSWERED}");
    };
    assert!(message.contains(TIMED_OUT), "{message}");
}

/// A client that stops reading: once the connection holds
/// [`OUTPUT_BUDGET`] unwritten, the host side stops reading the stream, so
/// the host's feed fills and the host drops the subscriber (decision 21),
/// where this process would otherwise buffer every event.
#[tokio::test(start_paused = true)]
async fn a_client_that_never_reads_is_dropped_by_the_host() {
    let cwd = TempDir::new().unwrap();
    let settings = HostSettings {
        feed_capacity: SLOW_FEED_CAPACITY,
        ..HostSettings::default()
    };
    let (host, _state) = local_host(Vec::new(), settings);
    let session = host
        .open(new_session(cwd.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let mut drafter = Reader::attach(&*host, &session).await;
    let mut slow = native_client(host.clone(), cwd.path()).await;
    let subscribe = subscribe_params(SLOW_STREAM, &session);
    slow.send(&request(json!(1), SUBSCRIBE, subscribe)).await;

    let text = DRAFT.repeat(DRAFT_BYTES / DRAFT.len());
    for nth in 0..FLOOD {
        let draft = Command::SetDraft { text: text.clone() };
        host.send(&drafter.id, key(&format!("{FIRST}-{nth}")), draft)
            .await
            .expect(SEND_FAILED);
        drafter.ready();
    }

    let mut drafts = 0;
    while drafts < FLOOD {
        let message = slow.recv().await;
        if message[METHOD] == END {
            break;
        }
        if message[METHOD] != EVENT {
            continue;
        }
        let event: Event<Sequenced> = serde_json::from_value(message[PARAMS].clone()).unwrap();
        if matches!(event.sequenced.event, SessionEvent::Draft { .. }) {
            drafts += 1;
        }
    }
    assert!(drafts < FLOOD, "{UNBOUNDED}");
}

/// The host applied an `Attend` and the connection took its ack: the
/// rebind still asks for it, never for the attendance before it.
#[tokio::test(start_paused = true)]
async fn a_rebind_keeps_an_attend_whose_ack_was_lost() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    guarded(async {
        let (remote, subscription) = subscribed_remote(&mut first, dialer).await;
        let attend = Command::Attend {
            attendance: Attendance::AutoAllow,
            asks: subscriber().asks,
        };
        let (sent, ()) = join(
            remote.send(&subscription.id, key(FIRST), attend),
            async move {
                expect(&mut first, SEND).await;
                drop(first);
            },
        )
        .await;
        assert!(matches!(sent, Err(ApiError::Transport { .. })));

        greet(&mut second).await;
        let rebind = serve_subscribe(&mut second, &subscription.id).await;
        assert_eq!(rebind.request.rebind.as_ref(), Some(&subscription.id));
        assert_eq!(
            rebind.request.subscriber.attendance,
            Attendance::AutoAllow,
            "{ATTEND_REVERTED}"
        );
    })
    .await;
}

/// A connection lost again while a stream rebinds leaves the stream to the
/// next connection, which takes it back and goes on.
#[tokio::test(start_paused = true)]
async fn a_connection_lost_mid_rebind_leaves_the_stream_to_the_next() {
    let (dialer, [mut first, mut second, mut third]) = scripted::<3>();
    guarded(async {
        let (_remote, subscription) = subscribed_remote(&mut first, dialer).await;
        drop(first);
        greet(&mut second).await;
        expect(&mut second, SUBSCRIBE).await;
        drop(second);

        greet(&mut third).await;
        let rebind = serve_subscribe(&mut third, &subscription.id).await;
        assert_eq!(
            rebind.request.rebind.as_ref(),
            Some(&subscription.id),
            "{NOT_REBOUND}"
        );
        let live = Sequenced {
            seq: Seq(CAUGHT_UP + 1),
            origin: None,
            by: None,
            event: SessionEvent::Draft { text: DRAFT.into() },
        };
        let event = Event {
            stream: rebind.stream,
            sequenced: live.clone(),
        };
        third.send(&notification(EVENT, to_value(event))).await;
        let mut events = subscription.events;
        assert_eq!(events.next().await, Some(replay_complete(CAUGHT_UP)));
        assert_eq!(events.next().await, Some(live), "{NOT_REBOUND}");
    })
    .await;
}

/// A caller that lets its stream go while it rebinds tells the host, and
/// cancels the rebind, so the host attaches no stream nobody reads.
#[tokio::test(start_paused = true)]
async fn letting_a_stream_go_mid_rebind_cancels_the_rebind() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    guarded(async {
        let (_remote, subscription) = subscribed_remote(&mut first, dialer).await;
        drop(first);
        greet(&mut second).await;
        let rebind = expect(&mut second, SUBSCRIBE).await;
        let stream = rebind[PARAMS][STREAM_FIELD].clone();

        drop(subscription);
        let dropped = notification(DROP, json!({ STREAM_FIELD: stream }));
        assert_eq!(second.recv().await, dropped);
        assert_eq!(
            second.recv().await,
            cancel_request(rebind[ID].clone()),
            "{NOT_CANCELLED}"
        );
    })
    .await;
}

/// A `maki/drop` that beats the subscribe's answer gives the subscribe up:
/// its stream never attaches. The client never learned the id the host
/// minted for it, so the host side detaches it before it answers.
#[tokio::test(start_paused = true)]
async fn a_stream_dropped_while_subscribing_never_attaches() {
    let cwd = TempDir::new().unwrap();
    let session = SessionId(SESSION.into());
    let info = SessionInfo {
        id: session.clone(),
        cwd: cwd.path().to_path_buf(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    let fake = Arc::new(FakeHost::new(info, Vec::new()));
    let mut client = native_client(fake.clone(), cwd.path()).await;
    let dropped = subscribe_params(DROPPED_STREAM, &session);
    client.send(&request(json!(1), SUBSCRIBE, dropped)).await;
    let release = Tagged {
        stream: DROPPED_STREAM,
    };
    client.send(&notification(DROP, to_value(release))).await;
    let kept = subscribe_params(KEPT_STREAM, &session);
    client.send(&request(json!(2), SUBSCRIBE, kept)).await;
    for seq in 1..=LIVE_EVENTS {
        fake.push(future_event(seq));
    }

    let mut read = 0;
    let mut unclaimed = None;
    while read < LIVE_EVENTS || unclaimed.is_none() {
        let message = client.recv().await;
        if message[ID] == json!(1) {
            unclaimed = Some(message[RESULT][ID_FIELD].clone());
            continue;
        }
        if message[METHOD] != EVENT {
            continue;
        }
        let event: Event<Sequenced> = serde_json::from_value(message[PARAMS].clone()).unwrap();
        assert_eq!(event.stream, KEPT_STREAM, "{ATTACHED_ANYWAY}");
        if !matches!(event.sequenced.event, SessionEvent::ReplayComplete) {
            read += 1;
        }
    }

    let subscription = serde_json::from_value(unclaimed.unwrap()).unwrap();
    let detach = to_value(Detach { subscription });
    client.send(&request(json!(3), DETACH, detach)).await;
    let answer = loop {
        let message = client.recv().await;
        if message[ID] == json!(3) {
            break message;
        }
    };
    let refusal: RpcError = serde_json::from_value(answer[ERROR].clone()).expect(NOT_DETACHED);
    assert!(
        matches!(api_error(DETACH, refusal), ApiError::NotSubscribed { .. }),
        "{NOT_DETACHED}"
    );
}

/// An open whose answer a lost connection took is sent again as it was,
/// under the id proposed for it, so the host makes one session and the
/// retry reads it.
#[tokio::test(start_paused = true)]
async fn an_open_whose_answer_was_lost_makes_one_session() {
    let cwd = TempDir::new().unwrap();
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (opened, made) = guarded(async {
        let (remote, ()) = join(
            RemoteHost::connect(dialer, FEED_CAPACITY),
            greet(&mut first),
        )
        .await;
        let remote = remote.expect(CONNECT_FAILED);
        let host = async {
            let lost = expect(&mut first, OPEN).await;
            drop(first);
            greet(&mut second).await;
            let again = expect(&mut second, OPEN).await;
            assert_eq!(again[PARAMS], lost[PARAMS], "{NOT_RESENT}");
            let id: SessionId = serde_json::from_value(again[PARAMS][ID_FIELD].clone()).unwrap();
            let exists = ApiError::Rejected {
                code: RejectCode::SessionExists,
                message: SESSION.into(),
            };
            let refusal =
                json!({ JSONRPC: JSONRPC_VERSION, ID: again[ID], ERROR: rpc_error(&exists) });
            second.send(&refusal).await;
            let made = expect(&mut second, OPEN).await;
            let resumed: OpenSession = serde_json::from_value(made[PARAMS].clone()).unwrap();
            assert!(
                matches!(&resumed, OpenSession::Resume { id: reopened, .. } if *reopened == id),
                "{NOT_MADE}"
            );
            let info = SessionInfo {
                id,
                cwd: cwd.path().to_path_buf(),
                history_cwd: None,
                host: HostInfo::default(),
            };
            second.answer(&made, to_value(&info)).await;
            info
        };
        join(remote.open(new_session(cwd.path())), host).await
    })
    .await;
    assert_eq!(opened.expect(OPEN_FAILED), made);
}
