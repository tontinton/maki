//! The `SessionApi` contract across the native wire: the API suite on a
//! [`RemoteHost`] that reaches a [`LocalHost`](maki_server::LocalHost)
//! over a pipe, served as its socket serves it. Then what only a wire can
//! break: order, a lost connection, and lines one side cannot read.
//! [`rtt`] runs the same at a far host's latency, and checks the budgets
//! latency must not break.

mod files;
mod lanes;
mod long;
mod outbox;
mod rtt;
mod stay;
mod stop;
#[cfg(unix)]
mod terminal;
mod trust;

use std::array;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join;
use futures::{StreamExt, poll};
use maki_protocol::testing::FakeHost;
use maki_protocol::testing::fixtures::{Fixture, load};
use maki_protocol::{
    ApiError, AskAnswer, AskKinds, CancelTarget, ClientInfo, ClientKind, Command, CommandAck,
    CommandKey, HostInfo, ListFilter, LogEpoch, OpenSession, Outbox, PermissionAnswer,
    PermissionRule, PromptInput, RejectCode, RuleEffect, RuleLayer, Seq, Sequenced, SessionApi,
    SessionEvent, SessionId, SessionInfo, SessionView, StartConfig, SubscribeRequest, Subscriber,
    Subscription, SubscriptionId, ToolCallId, UiInput,
};
use maki_server::testing::{Case, Turn, Watch, guarded_call, scripted_host};
use maki_server::{HostSettings, every_case};
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;

use self::outbox::Poster;
use super::frontend::OUTPUT_BUDGET;
use super::{
    ANOTHER_WIRE, DETACH, DROP, Detach, END, EVENT, Event, INFO, LIST, OPEN, PROTOCOL_VERSION,
    SEND, SUBSCRIBE, Seats, SendParams, StreamTag, Subscribe, Subscribed, Tagged, WIRE, api_error,
    initialize, initialize_at, rpc_error, wire,
};
use crate::connection::{
    ERROR, ID, JSONRPC, JSONRPC_VERSION, METHOD, METHOD_NOT_FOUND, PARAMS, RESULT, RpcError, lock,
};
use crate::front::{self, INITIALIZE};
use crate::remote_host::{
    DialedReader, DialedWriter, Dialer, RemoteHost, TIMED_OUT, UNREADABLE_LINE,
};
use crate::testing::{
    NO_LATENCY, Pipes, RawPeer, StuckMoves, cancel_request, notification, pipe, request, serve,
};

const CLIENT: &str = "contract";
const SESSION: &str = "fixture-session";
const FIRST: &str = "k-1";
const SECOND: &str = "k-2";
const PROMPT: &str = "go";
const REPLY: &str = "done";
const DRAFT: &str = "half a thought";
const GUARDED_CALL: &str = "toolu_guarded";
const TYPE_FIELD: &str = "type";
const SEQUENCED_FIELD: &str = "sequenced";
const EVENT_FIELD: &str = "event";
const COMMAND_FIELD: &str = "command";
const FUTURE_TAG: &str = "_sh.maki/from_a_newer_peer";
const V1_OFFERED: &str = "offered ACP v1";
const V2_OFFERED: &str = "offered ACP v2";
/// What a build from before the hash of the wire names.
const BEFORE_THE_HASH: u64 = 1;
const CONNECT_FAILED: &str = "the remote host connects";
const OPEN_FAILED: &str = "the session opens";
const SUBSCRIBE_FAILED: &str = "the subscription is made";
const SEND_FAILED: &str = "the command is sent";
const CLOSE_FAILED: &str = "the session closes";
const STREAM_ENDED: &str = "the stream ends only when told to";
const NO_PIPE: &str = "dialed only once";
const RESUME_DIVERGED: &str = "the rebound stream folds to another view";
const LOST_OR_REPEATED: &str = "an event was lost or repeated across the reconnect";
const NOT_PASSED_ON: &str = "an event crossed the wire changed";
const ACP_TAKEN: &str = "a host that only speaks ACP was taken for a maki host";
const ANSWERED: &str = "a host that never answered was taken as connected";
const REFUSAL_LOST: &str = "a host that refuses the client is dialed again";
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
const NOT_CANCELLED: &str = "a subscribe nobody waits for was not cancelled";
const ATTACHED_ANYWAY: &str = "a stream dropped while subscribing was attached";
const NOT_DETACHED: &str = "the subscription minted for a given-up subscribe was not detached";
const NOT_RESENT: &str = "the retried open is not the one sent first";
const NOT_MADE: &str = "the retry did not read the session it made";
/// Longer than anything the client waits on by itself, like every redial
/// and handshake. Free on the paused clock, which jumps to it once every
/// task waits.
const HANG_GUARD: Duration = Duration::from_secs(60 * 60);
const HUNG: &str = "the test hung: what it waited for never came";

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
    let initialize = expect(host, INITIALIZE).await;
    host.answer(&initialize, super::initialize()).await;
    let asked = expect(host, INFO).await;
    host.answer(&asked, to_value(HostInfo::default())).await;
}

async fn expect(peer: &mut RawPeer, method: &str) -> Value {
    let message = peer.recv().await;
    assert_eq!(message[METHOD], method, "{WRONG_METHOD}");
    message
}

/// Takes a subscribe under `id`, with a catch-up of nothing.
async fn serve_subscribe(host: &mut RawPeer, id: &SubscriptionId) {
    let asked = expect(host, SUBSCRIBE).await;
    let subscribe: Subscribe = serde_json::from_value(asked[PARAMS].clone()).unwrap();
    let event = Event {
        stream: subscribe.stream,
        sequenced: replay_complete(CAUGHT_UP),
    };
    host.send(&notification(EVENT, to_value(event))).await;
    let subscribed = Subscribed {
        id: id.clone(),
        epoch: LogEpoch(EPOCH.into()),
        resumed: subscribe.request.resume.is_some(),
    };
    host.answer(&asked, to_value(subscribed)).await;
}

/// A [`RemoteHost`] on scripted hosts, subscribed on the first.
async fn subscribed_remote(
    first: &mut RawPeer,
    dialer: Arc<dyn Dialer>,
) -> (Arc<RemoteHost>, Subscription) {
    let connect = RemoteHost::connect_to_stay(dialer);
    let (remote, ()) = join(connect, greet(first)).await;
    let remote = Arc::new(remote.expect(CONNECT_FAILED));
    let id = SubscriptionId(SUBSCRIPTION.into());
    let request = subscribe_request(&SessionId(SESSION.into()));
    let (subscription, ()) = join(remote.subscribe(request), serve_subscribe(first, &id)).await;
    (remote, subscription.expect(SUBSCRIBE_FAILED))
}

fn outbox_on(remote: &Arc<RemoteHost>, subscription: &Subscription) -> Poster {
    Poster::new(Outbox::new(
        Arc::clone(remote) as _,
        Arc::clone(remote) as _,
        subscription,
    ))
}

fn replay_complete(seq: u64) -> Sequenced {
    Sequenced {
        seq: Seq(seq),
        origin: None,
        by: None,
        event: SessionEvent::ReplayComplete,
    }
}

fn drafted(seq: u64) -> Sequenced {
    Sequenced {
        seq: Seq(seq),
        origin: None,
        by: None,
        event: SessionEvent::Draft {
            text: DRAFT.into(),
            writers: None,
        },
    }
}

fn to_value(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

/// The near end of a connection to `host`, where the test is the client.
async fn native_client(host: Arc<dyn SessionApi>) -> RawPeer {
    native_client_beside(host, Seats::default()).await
}

/// One of many clients of `host`, which share its `seats`.
async fn native_client_beside(host: Arc<dyn SessionApi>, seats: Seats) -> RawPeer {
    let (reader, writer, mut client) = pipe();
    tokio::spawn(serve(host, seats, reader, writer));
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

async fn remote_host(pipes: &Arc<Pipes>) -> RemoteHost {
    let dialer: Arc<dyn Dialer> = pipes.clone();
    RemoteHost::connect_to_stay(dialer)
        .await
        .expect(CONNECT_FAILED)
}

every_case! {
    #[tokio::test(start_paused = true)]
    async fn the_api_suite_passes_on_a_remote_host(case: Case) {
        run_case(case, NO_LATENCY).await;
    }
}

async fn run_case(case: Case, latency: Duration) {
    // The client takes all that comes off the wire, so only one whose wire is stuck falls
    // behind. See `a_client_that_never_reads_is_dropped_by_the_host`.
    if matches!(case, Case::SlowSubscriberResumes) {
        return;
    }
    let cwd = TempDir::new().unwrap();
    let (host, _state) = scripted_host(case.script(), case.settings());
    let pipes = Pipes::new(host, latency);
    let remote = remote_host(&pipes).await;
    case.run(&remote, cwd.path()).await;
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

/// What a maki host from before the hash of the wire answers.
fn older_host() -> Value {
    initialize_at(BEFORE_THE_HASH)
}

fn subscriber() -> Subscriber {
    Subscriber {
        asks: AskKinds {
            permission: true,
            ..AskKinds::default()
        },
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

/// A connection lost while a run waits on its ask: the client dials again,
/// takes its subscription back from where it left off, and answers. It
/// reads every event once, in order, and folds to what a client
/// that never left sees.
#[tokio::test(start_paused = true)]
async fn a_dropped_connection_rebinds_with_nothing_lost_or_repeated() {
    let cwd = TempDir::new().unwrap();
    let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
    let (host, _state) = scripted_host(script, HostSettings::default());
    let pipes = Pipes::new(host.clone(), NO_LATENCY);
    let remote = remote_host(&pipes).await;
    let session = remote
        .open(new_session(cwd.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let mut reader = Watch::attach(&remote, &session, subscriber()).await;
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
    reader.rejoin(&remote, &session, subscriber()).await;
    let allow = Command::Answer {
        ask,
        answer: AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        },
    };
    remote
        .send(&reader.id, key(SECOND), allow)
        .await
        .expect(SEND_FAILED);
    reader.run_ended().await;

    let stayed = Watch::attach(&*host, &session, subscriber()).await;
    reader.read_to(stayed.replayed_at()).await;
    assert_eq!(reader.view, stayed.view, "{RESUME_DIVERGED}");
    let every_seq: Vec<Seq> = (reader.replayed_at().0 + 1..=stayed.replayed_at().0)
        .map(Seq)
        .collect();
    let seqs: Vec<Seq> = reader.seen.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, every_seq, "{LOST_OR_REPEATED}");

    remote.close(session).await.expect(CLOSE_FAILED);
}

/// In the catch-up and live.
#[test_case(Fixture::BackgroundWake ; "background_wake")]
#[test_case(Fixture::Subagent ; "subagent")]
#[test_case(Fixture::RetryMidStream ; "retry_mid_stream")]
#[test_case(Fixture::Cancel ; "cancel")]
#[tokio::test(start_paused = true)]
async fn a_recorded_session_crosses_unchanged(fixture: Fixture) {
    let cwd = TempDir::new().unwrap();
    let log = load(fixture);
    let head = log.last().map_or(0, |last| last.seq.0);
    let info = SessionInfo {
        id: SessionId(SESSION.into()),
        cwd: cwd.path().to_path_buf(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    let fake = Arc::new(FakeHost::new(info.clone(), log.clone()));
    let pipes = Pipes::new(fake.clone(), NO_LATENCY);
    let remote = remote_host(&pipes).await;

    let mut reader = Watch::attach(&remote, &info.id, subscriber()).await;
    let mut local = SessionView::default();
    log.into_iter()
        .map(|event| Sequenced {
            seq: Seq(head),
            ..event
        })
        .chain([replay_complete(head)])
        .for_each(|event| local.apply(&event));
    assert_eq!(reader.view, local, "{NOT_PASSED_ON}");

    let live = drafted(head + 1);
    fake.push(live.clone());
    let read = reader.find(|event| Some(event.clone())).await;
    assert_eq!(read, live, "{NOT_PASSED_ON}");
}

/// An event no build of this wire says.
fn future_event() -> Value {
    let mut event = to_value(Event {
        stream: SLOW_STREAM,
        sequenced: drafted(CAUGHT_UP + 1),
    });
    event[SEQUENCED_FIELD][EVENT_FIELD][TYPE_FIELD] = json!(FUTURE_TAG);
    event
}

/// Both sides said they speak one wire, so another dial would only bring the line again.
/// The host here keeps its side open, and the client waits for nothing more of it.
#[test_case(EVENT, future_event(), FUTURE_TAG ; "an_event")]
#[test_case(END, json!({}), STREAM_FIELD ; "an_end")]
#[tokio::test(start_paused = true)]
async fn a_line_the_client_cannot_read_ends_the_link_for_good(
    method: &str,
    params: Value,
    named: &str,
) {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (remote, subscription) = subscribed_remote(&mut first, dialer).await;

    first.send(&notification(method, params)).await;

    guarded(subscription.events.for_each(|_| async {})).await;
    let refused = guarded(remote.list(ListFilter::default())).await;
    let Err(ApiError::Transport { message }) = refused else {
        panic!("{REFUSAL_LOST}: {refused:?}");
    };
    assert!(message.contains(UNREADABLE_LINE), "{message}");
    assert!(message.contains(named), "{message}");
    drop(first);
    assert!(guarded(second.ended()).await, "{REFUSAL_LOST}");
}

/// A `Transport` failure would be asked again for ever.
#[tokio::test(start_paused = true)]
async fn an_answer_the_client_cannot_read_fails_its_call_for_good() {
    let (dialer, [mut host]) = scripted::<1>();
    let (remote, _subscription) = subscribed_remote(&mut host, dialer).await;
    let answer = async {
        let asked = expect(&mut host, LIST).await;
        host.answer(&asked, json!({})).await;
    };
    let (listed, ()) = guarded(join(remote.list(ListFilter::default()), answer)).await;
    assert!(
        matches!(listed, Err(ApiError::Incompatible { .. })),
        "{listed:?}"
    );
}

/// Only that command fails, and its sender hears why. The next one is served.
#[tokio::test(start_paused = true)]
async fn a_command_the_host_cannot_read_is_refused() {
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let mut client = native_client(host).await;
    let mut sent = to_value(SendParams {
        subscription: SubscriptionId(SUBSCRIPTION.into()),
        key: key(FIRST),
        command: Command::EndInput,
    });
    sent[COMMAND_FIELD][TYPE_FIELD] = json!(FUTURE_TAG);

    client.send(&request(json!(1), SEND, sent)).await;
    let mut answer = guarded(client.recv()).await;

    let refusal: RpcError = serde_json::from_value(answer[ERROR].take()).unwrap();
    let refused = api_error(SEND, refusal);
    assert!(
        matches!(&refused, ApiError::Incompatible { message } if message.contains(FUTURE_TAG)),
        "{refused:?}"
    );
    client.send(&request(json!(2), INFO, json!({}))).await;
    let answer = guarded(client.recv()).await;
    assert_eq!(answer[ID], json!(2));
}

/// A maki that only speaks ACP answers a maki peer's `initialize` with
/// the version it picked, and a maki host of another wire with that one.
/// Either is refused under what it offered, and for good: met on a
/// redial, it stops the redialing. Had the client dialed on, it would have
/// found no host, and the call would fail with that instead.
#[test_case(acp(1), V1_OFFERED, false ; "v1_at_connect")]
#[test_case(acp(2), V2_OFFERED, false ; "v2_at_connect")]
#[test_case(acp(1), V1_OFFERED, true ; "v1_on_redial")]
#[test_case(acp(2), V2_OFFERED, true ; "v2_on_redial")]
#[test_case(older_host(), ANOTHER_WIRE, false ; "another_wire_at_connect")]
#[test_case(older_host(), ANOTHER_WIRE, true ; "another_wire_on_redial")]
#[tokio::test(start_paused = true)]
async fn a_host_of_another_wire_is_refused_for_good(answer: Value, offered: &str, on_redial: bool) {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let connect = RemoteHost::connect_to_stay(dialer);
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

/// A peer that answers `initialize` with an error does so on every dial.
#[tokio::test(start_paused = true)]
async fn a_host_that_refuses_the_handshake_is_not_dialed_again() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let connect = RemoteHost::connect_to_stay(dialer);
    let (remote, ()) = join(connect, greet(&mut first)).await;
    let remote = remote.expect(CONNECT_FAILED);
    drop(first);
    let initialize = guarded(expect(&mut second, INITIALIZE)).await;
    let error = RpcError::new(METHOD_NOT_FOUND, INITIALIZE);
    let refusal = json!({ JSONRPC: JSONRPC_VERSION, ID: initialize[ID], ERROR: error });
    second.send(&refusal).await;

    let refused = guarded(remote.list(ListFilter::default())).await;

    let lacks = ApiError::Unsupported {
        feature: INITIALIZE.into(),
    };
    assert_eq!(refused, Err(lacks), "{REFUSAL_LOST}");
}

/// Any client of maki hears which wire it reached, so one of another says so
/// and leaves.
#[test_case(BEFORE_THE_HASH ; "from_before_the_hash")]
#[test_case(WIRE + 1 ; "of_another_hash")]
#[tokio::test(start_paused = true)]
async fn a_host_names_its_own_wire(asked: u64) {
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let (reader, writer, mut client) = pipe();
    tokio::spawn(serve(host, Seats::default(), reader, writer));
    client
        .send(&request(json!(0), INITIALIZE, initialize_at(asked)))
        .await;
    let answer = client.recv().await;
    assert_eq!(wire(&answer[RESULT]), Some(WIRE), "{answer}");
}

/// A peer that takes the connection and never answers is given up on once
/// the handshake's deadline passed.
#[tokio::test(start_paused = true)]
async fn a_host_that_never_answers_times_out() {
    let (dialer, [mut silent]) = scripted::<1>();
    let connect = RemoteHost::connect_to_stay(dialer);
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
    let (host, _state) = scripted_host(Vec::new(), settings);
    let session = host
        .open(new_session(cwd.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let mut drafter = Watch::attach(&*host, &session, subscriber()).await;
    let mut slow = native_client(host.clone()).await;
    let subscribe = subscribe_params(SLOW_STREAM, &session);
    slow.send(&request(json!(1), SUBSCRIBE, subscribe)).await;

    let text = DRAFT.repeat(DRAFT_BYTES / DRAFT.len());
    for nth in 0..FLOOD {
        let draft = Command::SetDraft {
            text: text.clone(),
            writers: None,
        };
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

fn move_away() -> Command {
    Command::Background {
        call: ToolCallId(GUARDED_CALL.into()),
    }
}

fn remove_rule() -> Command {
    let rule = PermissionRule {
        layer: RuleLayer::Global,
        tool: GUARDED_CALL.into(),
        scope: None,
        effect: RuleEffect::Deny,
    };
    Command::RemovePermissionRule {
        rule: Box::new(rule),
    }
}

/// A plugin takes its time over a move, as a disk may over the permission rules,
/// and an Esc right behind it has to land.
#[test_case(move_away() ; "of_a_move")]
#[test_case(Command::ReadPermissionRules ; "of_reading_the_rules")]
#[test_case(remove_rule() ; "of_removing_a_rule")]
#[test_case(Command::Ui(UiInput::Run { line: GUARDED_CALL.into() }) ; "of_a_command_of_a_plugin")]
#[tokio::test(start_paused = true)]
async fn an_ack_that_is_late_holds_up_no_command(late: Command) {
    let cwd = TempDir::new().unwrap();
    let session = SessionId(SESSION.into());
    let info = SessionInfo {
        id: session.clone(),
        cwd: cwd.path().to_path_buf(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    let fake = Arc::new(FakeHost::new(info, Vec::new()));
    let pipes = Pipes::new(Arc::new(StuckMoves(fake)), NO_LATENCY);
    let remote = remote_host(&pipes).await;
    let subscription = remote.subscribe(subscribe_request(&session)).await;
    let sub = subscription.expect(SUBSCRIBE_FAILED).id;
    let mut waiting = Box::pin(remote.send(&sub, key(FIRST), late));
    assert!(poll!(&mut waiting).is_pending());
    let target = CancelTarget::All;
    let cancel = remote.send(&sub, key(SECOND), Command::Cancel { target });
    assert_eq!(guarded(cancel).await, Ok(CommandAck::Accepted));
}

/// A caller that gives a subscribe up, as a user who quits while it is on its
/// way, tells the host, so that attaches no stream nobody reads.
#[tokio::test(start_paused = true)]
async fn a_subscribe_given_up_is_cancelled() {
    let (dialer, [mut host]) = scripted::<1>();
    guarded(async {
        let (remote, _subscription) = subscribed_remote(&mut host, dialer).await;
        let request = subscribe_request(&SessionId(SESSION.into()));
        let subscribing = tokio::spawn(async move { remote.subscribe(request).await.is_ok() });
        let asked = expect(&mut host, SUBSCRIBE).await;
        let stream = asked[PARAMS][STREAM_FIELD].clone();

        subscribing.abort();
        let dropped = notification(DROP, json!({ STREAM_FIELD: stream }));
        let cancelled = cancel_request(asked[ID].clone());
        let told = [host.recv().await, host.recv().await];
        for expected in [dropped, cancelled] {
            assert!(told.contains(&expected), "{NOT_CANCELLED}");
        }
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
    let mut client = native_client(fake.clone()).await;
    let dropped = subscribe_params(DROPPED_STREAM, &session);
    client.send(&request(json!(1), SUBSCRIBE, dropped)).await;
    let release = Tagged {
        stream: DROPPED_STREAM,
    };
    client.send(&notification(DROP, to_value(release))).await;
    let kept = subscribe_params(KEPT_STREAM, &session);
    client.send(&request(json!(2), SUBSCRIBE, kept)).await;
    for seq in 1..=LIVE_EVENTS {
        fake.push(drafted(seq));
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
        let (remote, ()) = join(RemoteHost::connect_to_stay(dialer), greet(&mut first)).await;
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
