//! Commands that wait behind a slow one on the host as their link drops, or as their
//! client subscribes again. None may act after what the client said later.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join;
use futures::{StreamExt, poll};
use maki_protocol::testing::FakeHost;
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, HostInfo, ListFilter, OpenSession, QueueItemId,
    RejectCode, SessionApi, SessionEvent, SessionId, SessionInfo, SessionSummary, SessionTotals,
    SubscribeRequest, Subscription, SubscriptionId,
};
use maki_server::HostSettings;
use maki_server::testing::{Turn, Watch, scripted_host};
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::{
    DRAFT, FEED_CAPACITY, FIRST, KEPT_STREAM, OPEN_FAILED, REPLY, SECOND, SESSION,
    SUBSCRIBE_FAILED, guarded, key, native_client, native_client_beside, new_session, prompt,
    remote_host, subscribe_request, subscriber, to_value,
};
use crate::connection::{ERROR, ID, RESULT, RpcError};
use crate::native::{
    API_ERROR, SEND, SUBSCRIBE, Seats, SendParams, Subscribe, Subscribed, api_error,
};
use crate::outbox::{Outbox, UNANSWERED};
use crate::remote_host::{RemoteHost, transport};
use crate::testing::{NO_LATENCY, Pipes, RawPeer, request};

const THIRD: &str = "k-3";
const LATE: &str = "k-4";
const TITLE: &str = "slow";
const NEWER_DRAFT: &str = "a whole thought";
/// Long enough for all that was sent to get there and act, on the paused clock.
const SETTLE: Duration = Duration::from_secs(1);
const NOT_WAITING: &str = "the slow command and the one behind it wait on the host";
const NOT_REBOUND: &str = "the client did not get its subscription back";
const OUT_OF_TURN: &str = "the host acted on other commands, or in another order";
const RAN: &str = "a prompt that nobody wants any more ran";
const NOT_ONCE: &str = "the command that was being carried out did not act once";
const NOT_KEPT: &str = "the client would take the answer for a refusal and not send it again";

/// `host`, on which a title takes until `opened`.
struct Gated {
    host: Arc<dyn SessionApi>,
    opened: CancellationToken,
}

fn gated(host: Arc<dyn SessionApi>) -> (Arc<Gated>, CancellationToken) {
    let opened = CancellationToken::new();
    let gated = Gated {
        host,
        opened: opened.clone(),
    };
    (Arc::new(gated), opened)
}

#[async_trait]
impl SessionApi for Gated {
    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        if matches!(cmd, Command::SetTitle { .. }) {
            self.opened.cancelled().await;
        }
        self.host.send(sub, key, cmd).await
    }

    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        self.host.open(req).await
    }

    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        self.host.list(filter).await
    }

    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        self.host.subscribe(req).await
    }

    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        self.host.detach(sub).await
    }

    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        self.host.close(id).await
    }

    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        self.host.delete(id).await
    }

    fn info(&self) -> HostInfo {
        self.host.info()
    }
}

fn fake() -> Arc<FakeHost> {
    let info = SessionInfo {
        id: SessionId(SESSION.into()),
        cwd: SESSION.into(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    Arc::new(FakeHost::new(info, Vec::new()))
}

fn title() -> Command {
    Command::SetTitle {
        title: TITLE.into(),
    }
}

fn draft(text: &str) -> Command {
    Command::SetDraft {
        text: text.into(),
        writers: None,
    }
}

fn hold(on: bool) -> Command {
    Command::HoldWakes { on }
}

fn take_back(item: &str) -> Command {
    Command::QueueRemove {
        item: QueueItemId(item.into()),
    }
}

/// What `host` acted on, in order.
fn acted(host: &FakeHost) -> Vec<Command> {
    let commands = host.commands().into_iter();
    commands.map(|(_, command)| command).collect()
}

async fn subscribe(remote: &RemoteHost, session: &SessionId) -> Subscription {
    let subscribed = remote.subscribe(subscribe_request(session)).await;
    subscribed.expect(SUBSCRIBE_FAILED)
}

/// As a tab comes back, which takes its subscription over.
async fn rebind(remote: &RemoteHost, session: &SessionId, id: &SubscriptionId) -> Subscription {
    let request = SubscribeRequest {
        rebind: Some(id.clone()),
        ..subscribe_request(session)
    };
    let subscribed = guarded(remote.subscribe(request)).await;
    let subscription = subscribed.expect(SUBSCRIBE_FAILED);
    assert_eq!(subscription.id, *id, "{NOT_REBOUND}");
    subscription
}

/// The title was being carried out and acts, late as it is. Nothing else of the old link does.
#[test_case(hold(true), hold(false) ; "a_hold")]
#[test_case(draft(DRAFT), draft(NEWER_DRAFT) ; "a_draft")]
#[test_case(prompt(), take_back(SECOND) ; "a_prompt")]
#[tokio::test(start_paused = true)]
async fn what_waits_as_its_link_drops_never_acts(older: Command, newer: Command) {
    let session = SessionId(SESSION.into());
    let fake = fake();
    let (host, opened) = gated(fake.clone());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = remote_host(&pipes, FEED_CAPACITY).await;
    let Subscription { id, events, .. } = subscribe(&remote, &session).await;
    let mut sent = Box::pin(join(
        remote.send(&id, key(FIRST), title()),
        remote.send(&id, key(SECOND), older),
    ));
    assert!(poll!(&mut sent).is_pending(), "{NOT_WAITING}");
    sleep(SETTLE).await;

    pipes.cut();
    guarded(events.for_each(|_| async {})).await;
    let _back = rebind(&remote, &session, &id).await;
    let acked = guarded(remote.send(&id, key(THIRD), newer.clone())).await;
    assert_eq!(acked, Ok(CommandAck::Accepted));
    opened.cancel();
    sleep(SETTLE).await;

    assert_eq!(acted(&fake), [newer, title()], "{OUT_OF_TURN}");
}

/// The same with all that a tab sends again, on a host that runs prompts.
#[tokio::test(start_paused = true)]
async fn a_prompt_taken_back_on_the_next_link_never_runs() {
    let cwd = TempDir::new().unwrap();
    let (local, _state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
    let (host, opened) = gated(local.clone());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = remote_host(&pipes, FEED_CAPACITY).await;
    let info = remote.open(new_session(cwd.path())).await;
    let session = info.expect(OPEN_FAILED).id;
    let mut beside = Watch::attach(&*local, &session, subscriber()).await;
    let subscription = subscribe(&remote, &session).await;
    let outbox = Outbox::new(&remote, &subscription);
    let titled = outbox.post(key(FIRST), title());
    let prompted = outbox.post(key(SECOND), prompt());
    sleep(SETTLE).await;

    pipes.cut();
    let Subscription { id, events, .. } = subscription;
    guarded(events.for_each(|_| async {})).await;
    let removed = outbox.post(key(THIRD), take_back(SECOND));
    let back = rebind(&remote, &session, &id).await;
    outbox.subscribed(&back);
    opened.cancel();

    assert_eq!(guarded(titled).await, Ok(CommandAck::Accepted));
    assert_eq!(guarded(prompted).await, Err(transport(UNANSWERED)));
    let removed = guarded(removed).await;
    let is_unknown = matches!(
        removed,
        Err(ApiError::Rejected {
            code: RejectCode::ItemNotQueued,
            ..
        })
    );
    assert!(is_unknown, "{RAN}: {removed:?}");
    sleep(SETTLE).await;
    beside.ready();
    assert!(beside.view.queue.is_empty(), "{RAN}");
    assert!(beside.view.root.runs.is_empty(), "{RAN}");
    let told = beside.seen.iter();
    let titles = told.filter(|told| matches!(told.event, SessionEvent::Title { .. }));
    assert_eq!(titles.count(), 1, "{NOT_ONCE}");
}

async fn answer_to(client: &mut RawPeer, call: u64) -> Value {
    loop {
        let message = guarded(client.recv()).await;
        if message[ID] == json!(call) {
            return message;
        }
    }
}

/// Takes the subscription `rebind` over if there is one.
async fn subscribed_as(client: &mut RawPeer, rebind: Option<&SubscriptionId>) -> SubscriptionId {
    let subscribe = Subscribe {
        stream: KEPT_STREAM,
        request: SubscribeRequest {
            rebind: rebind.cloned(),
            ..subscribe_request(&SessionId(SESSION.into()))
        },
    };
    let subscribe = request(json!(1), SUBSCRIBE, to_value(subscribe));
    client.send(&subscribe).await;
    let mut answer = answer_to(client, 1).await;
    let subscribed: Subscribed = serde_json::from_value(answer[RESULT].take()).unwrap();
    subscribed.id
}

fn sending(call: u64, id: &SubscriptionId, name: &str, command: Command) -> Value {
    let params = SendParams {
        subscription: id.clone(),
        key: key(name),
        command,
    };
    request(json!(call), SEND, to_value(params))
}

/// The client gave its link up, and the host still reads it. What waits there and what only
/// arrives now is older than all that the client says on its next one.
#[test_case(hold(true), hold(false) ; "a_hold")]
#[test_case(draft(DRAFT), draft(NEWER_DRAFT) ; "a_draft")]
#[test_case(prompt(), take_back(SECOND) ; "a_prompt")]
#[tokio::test(start_paused = true)]
async fn a_link_that_died_unnoticed_acts_no_more(older: Command, newer: Command) {
    let fake = fake();
    let (host, opened) = gated(fake.clone());
    let seats = Seats::default();
    let mut old = native_client_beside(host.clone(), seats.clone()).await;
    let id = subscribed_as(&mut old, None).await;
    old.send(&sending(2, &id, FIRST, title())).await;
    old.send(&sending(3, &id, SECOND, older.clone())).await;
    sleep(SETTLE).await;

    let mut next = native_client_beside(host, seats).await;
    let back = subscribed_as(&mut next, Some(&id)).await;
    assert_eq!(back, id, "{NOT_REBOUND}");
    next.send(&sending(2, &id, THIRD, newer.clone())).await;
    let answer = answer_to(&mut next, 2).await;
    assert_eq!(answer[RESULT], to_value(CommandAck::Accepted));
    old.send(&sending(4, &id, LATE, older)).await;
    opened.cancel();
    sleep(SETTLE).await;

    assert_eq!(acted(&fake), [newer, title()], "{OUT_OF_TURN}");
}

/// Only its input ended, so it can still read. It gets the answer to what was being carried
/// out, and hears of the rest that it did not run, in a way that has an [`Outbox`] keep it.
#[tokio::test(start_paused = true)]
async fn a_client_that_hung_up_hears_what_did_not_run() {
    let fake = fake();
    let (host, opened) = gated(fake.clone());
    let mut client = native_client(host).await;
    let id = subscribed_as(&mut client, None).await;
    client.send(&sending(2, &id, FIRST, title())).await;
    client.send(&sending(3, &id, SECOND, draft(DRAFT))).await;
    client.close_output().await;

    let mut answer = answer_to(&mut client, 3).await;
    let refusal: RpcError = serde_json::from_value(answer[ERROR].take()).unwrap();
    assert_eq!(refusal.code, API_ERROR, "{NOT_KEPT}");
    let refusal = api_error(SEND, refusal);
    let is_kept = matches!(refusal, ApiError::Transport { .. });
    assert!(is_kept, "{NOT_KEPT}: {refusal:?}");
    opened.cancel();
    let answer = answer_to(&mut client, 2).await;
    assert_eq!(answer[RESULT], to_value(CommandAck::Accepted));
    assert_eq!(acted(&fake), [title()], "{OUT_OF_TURN}");
}

/// The link stays up and the client only subscribes again, as after it fell behind. Its
/// commands go on in the same lane, so the older one is through before the newer.
#[test_case(hold(true), hold(false) ; "a_hold")]
#[test_case(draft(DRAFT), draft(NEWER_DRAFT) ; "a_draft")]
#[test_case(prompt(), take_back(SECOND) ; "a_prompt")]
#[tokio::test(start_paused = true)]
async fn a_rebind_on_the_same_link_keeps_the_order(older: Command, newer: Command) {
    let session = SessionId(SESSION.into());
    let fake = fake();
    let (host, opened) = gated(fake.clone());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = remote_host(&pipes, FEED_CAPACITY).await;
    let id = subscribe(&remote, &session).await.id;
    let mut sent = Box::pin(join(
        remote.send(&id, key(FIRST), title()),
        remote.send(&id, key(SECOND), older.clone()),
    ));
    assert!(poll!(&mut sent).is_pending(), "{NOT_WAITING}");
    let _back = rebind(&remote, &session, &id).await;
    let mut latest = remote.send(&id, key(THIRD), newer.clone());
    assert!(poll!(&mut latest).is_pending(), "{NOT_WAITING}");
    sleep(SETTLE).await;
    opened.cancel();

    assert_eq!(guarded(latest).await, Ok(CommandAck::Accepted));
    assert_eq!(acted(&fake), [title(), older, newer], "{OUT_OF_TURN}");
}

/// A client that comes back under another id on the same link has a lane of its own. The host
/// let go of the old id by then, so what still waits under it is refused.
#[tokio::test(start_paused = true)]
async fn what_waits_under_an_id_that_was_let_go_never_acts() {
    let cwd = TempDir::new().unwrap();
    let (local, _state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
    let (host, opened) = gated(local.clone());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = remote_host(&pipes, FEED_CAPACITY).await;
    let info = remote.open(new_session(cwd.path())).await;
    let session = info.expect(OPEN_FAILED).id;
    let mut beside = Watch::attach(&*local, &session, subscriber()).await;
    let old = subscribe(&remote, &session).await.id;
    let mut sent = Box::pin(join(
        remote.send(&old, key(FIRST), title()),
        remote.send(&old, key(SECOND), prompt()),
    ));
    assert!(poll!(&mut sent).is_pending(), "{NOT_WAITING}");
    sleep(SETTLE).await;
    guarded(remote.detach(&old)).await.unwrap();
    let _next = subscribe(&remote, &session).await;
    opened.cancel();

    let (titled, prompted) = guarded(sent).await;
    let refused = ApiError::NotSubscribed { subscription: old };
    assert_eq!([titled, prompted], [Err(refused.clone()), Err(refused)]);
    sleep(SETTLE).await;
    beside.ready();
    assert!(beside.view.root.runs.is_empty(), "{RAN}");
}
