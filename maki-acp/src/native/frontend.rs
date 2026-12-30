//! The native wire on a host. [`Native`] starts each `maki/*` call of one
//! connection on the host, and the connection's one [`Writer`] writes
//! everything the client is owed, in order.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::poll_fn;
use std::mem;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::{FutureExt, StreamExt};
use maki_protocol::{
    ApiError, Command, EventStream, Sequenced, SessionApi, SessionEvent, SessionId,
    SubscribeRequest, Subscription, SubscriptionId,
};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::unconstrained;
use tracing::{debug, warn};

use super::{
    CLOSE, DELETE, DETACH, DROP, Detach, Done, END, EVENT, Event, FILES, INFO, LIST, Listed, OPEN,
    SEND, SUBSCRIBE, SendParams, Session, StreamTag, Subscribe, Subscribed, Tagged, initialize,
    rpc_error, too_long,
};
use crate::connection::{
    Connection, Handler, METHOD_NOT_FOUND, Notification, Request, Responder, RpcError, lock,
};
use crate::front::{INITIALIZE, parse};
use crate::pump::{encode, send_apart};
use crate::remote_host::transport;

/// Bytes the connection may hold unwritten before the writer stops reading
/// the host's streams.
pub(super) const OUTPUT_BUDGET: usize = 1024 * 1024;
const HUNG_UP: &str = "the connection closed before the turn of this command, so it did not run";

/// The handler of a connection whose `initialize` picked the native wire,
/// and the writer that serves it. The writer runs until the client's input
/// ended and every call it started was answered.
pub(crate) fn frontend(
    host: Arc<dyn SessionApi>,
    seats: Seats,
    conn: Connection,
) -> (Native, Writer) {
    let (writes, queued) = unbounded_channel();
    let writer = Writer {
        conn,
        writes: queued,
        streams: Streams::default(),
    };
    let native = Native {
        host,
        writes,
        link: Link {
            lanes: Arc::default(),
            seats,
        },
        subscribing: Arc::default(),
    };
    (native, writer)
}

/// Runs on the connection's reader, so it only starts each call. Its
/// answer goes through the [`Writer`].
pub(crate) struct Native {
    host: Arc<dyn SessionApi>,
    writes: UnboundedSender<Write>,
    link: Link,
    /// The streams whose subscribe the host has not answered yet. Giving
    /// one up takes it out, so it never attaches.
    subscribing: Arc<Mutex<HashSet<StreamTag>>>,
}

/// The commands that wait behind the one the host is applying, per subscription.
/// One is here only while it has work, so idle ones cost nothing. What waits as the
/// connection closes never starts: the client may be back on another one already, and
/// there it says again what it still wants. What the host is applying it finishes.
type Lanes = Arc<Mutex<HashMap<SubscriptionId, VecDeque<Queued>>>>;

/// A subscription's commands reach the host one at a time, in the order
/// the client sent them, so the client may send the next before the last
/// is acked. One whose ack waits for a plugin or for the permissions files holds
/// up none, see [`send_apart`].
type Queued = (SendParams, Responder);

/// The lanes of the connection that has each subscription, for all the connections of one
/// host. A link that died unnoticed stays open here, and its client may be back on another.
pub(crate) type Seats = Arc<Mutex<HashMap<SubscriptionId, Lanes>>>;

/// What one connection has of the [`Seats`]. No lane is locked under those.
#[derive(Clone)]
struct Link {
    lanes: Lanes,
    seats: Seats,
}

impl Link {
    /// The client has `subscription` here from now on. What still waits where it had it
    /// before is refused, as if that connection had closed.
    fn take_over(&self, subscription: &SubscriptionId) {
        let last = lock(&self.seats).insert(subscription.clone(), Arc::clone(&self.lanes));
        let Some(last) = last.filter(|last| !Arc::ptr_eq(last, &self.lanes)) else {
            return;
        };
        let waiting = lock(&last).get_mut(subscription).map(mem::take);
        waiting.into_iter().flatten().for_each(refuse);
    }

    /// Whether the client is on another connection with `subscription`. What still comes
    /// in here is older than what it says there.
    fn is_left(&self, subscription: &SubscriptionId) -> bool {
        let seats = lock(&self.seats);
        let seat = seats.get(subscription);
        seat.is_some_and(|lanes| !Arc::ptr_eq(lanes, &self.lanes))
    }

    fn leave(&self) {
        lock(&self.seats).retain(|_, lanes| !Arc::ptr_eq(lanes, &self.lanes));
    }
}

/// In a way that has the client send it again if it still wants it.
fn refuse((_, responder): Queued) {
    responder.respond(Err(rpc_error(&transport(HUNG_UP))));
}

enum Write {
    /// Goes out after the events already on the streams `drain` names.
    Answer {
        responder: Responder,
        answer: Result<Value, RpcError>,
        drain: Drain,
    },
    /// A subscribe's answer, then its stream's events.
    Attach {
        open: Open,
        answer: Result<Value, RpcError>,
        responder: Responder,
    },
    /// The client let the stream go. Dropping it leaves its subscription
    /// rebindable on the host for the grace period, as a lost connection
    /// does.
    Release(StreamTag),
    /// The client's input ended. Every stream is dropped, never detached
    /// (decision 4).
    Hangup,
}

/// The streams whose events a call may have caused.
enum Drain {
    Nothing,
    Subscription(SubscriptionId),
    Session(SessionId),
}

impl Drain {
    fn covers(&self, open: &Open) -> bool {
        match self {
            Self::Nothing => false,
            Self::Subscription(subscription) => open.subscription == *subscription,
            Self::Session(session) => open.session == *session,
        }
    }
}

struct Open {
    tag: StreamTag,
    subscription: SubscriptionId,
    session: SessionId,
    events: EventStream,
    is_caught_up: bool,
}

impl Handler for Native {
    fn request(&self, request: Request) -> Option<Request> {
        match request.method.as_str() {
            INITIALIZE => request.respond(Ok(initialize())),
            INFO => request.respond(encode(self.host.info())),
            SEND => self.send(request),
            SUBSCRIBE => self.subscribe(request),
            OPEN | LIST | DETACH | CLOSE | DELETE | FILES => self.call(request),
            _ => return Some(request),
        }
        None
    }

    fn notification(&self, notification: Notification) {
        let Notification { method, params } = notification;
        match method.as_str() {
            DROP => match parse::<Tagged>(params) {
                Ok(Tagged { stream }) => self.release(stream),
                Err(e) => debug!(error = %e, "unreadable stream drop"),
            },
            _ => debug!(method = %method, "unknown notification"),
        }
    }

    /// Every command still waiting is refused, as one that a client which comes back
    /// sends again. Every subscribe still waiting is given up. The lock keeps a stream
    /// from attaching after the hangup cleared them all.
    fn output_ended(&self) {
        let waiting = mem::take(&mut *lock(&self.link.lanes));
        waiting.into_values().flatten().for_each(refuse);
        let mut subscribing = lock(&self.subscribing);
        subscribing.clear();
        self.link.leave();
        let _ = self.writes.send(Write::Hangup);
    }
}

impl Native {
    fn send(&self, request: Request) {
        let Request {
            params, responder, ..
        } = request;
        let sent: SendParams = match parse(params) {
            Ok(sent) => sent,
            Err(e) => return responder.respond(Err(e)),
        };
        let lane = sent.subscription.clone();
        let mut lanes = lock(&self.link.lanes);
        // Under the lock, so whoever takes over finds all that came in before.
        if self.link.is_left(&lane) {
            drop(lanes);
            return refuse((sent, responder));
        }
        match lanes.entry(lane) {
            Entry::Occupied(mut waiting) => waiting.get_mut().push_back((sent, responder)),
            Entry::Vacant(idle) => {
                let lane = idle.key().clone();
                idle.insert(VecDeque::new());
                tokio::spawn(run_lane(
                    Arc::clone(&self.host),
                    self.writes.clone(),
                    Arc::clone(&self.link.lanes),
                    lane,
                    (sent, responder),
                ));
            }
        }
    }

    fn subscribe(&self, request: Request) {
        let Request {
            params, responder, ..
        } = request;
        let Subscribe { stream, request } = match parse(params) {
            Ok(subscribe) => subscribe,
            Err(e) => return responder.respond(Err(e)),
        };
        lock(&self.subscribing).insert(stream);
        let subscribing = Arc::clone(&self.subscribing);
        responder.on_cancel(move || {
            lock(&subscribing).remove(&stream);
        });
        tokio::spawn(attach(
            Arc::clone(&self.host),
            self.writes.clone(),
            self.link.clone(),
            Arc::clone(&self.subscribing),
            stream,
            request,
            responder,
        ));
    }

    /// A stream still subscribing is given up, so it never attaches. The
    /// lock orders this against its attach.
    fn release(&self, stream: StreamTag) {
        let mut subscribing = lock(&self.subscribing);
        if !subscribing.remove(&stream) {
            let _ = self.writes.send(Write::Release(stream));
        }
    }

    fn call(&self, request: Request) {
        let Request {
            method,
            params,
            responder,
        } = request;
        let host = Arc::clone(&self.host);
        let writes = self.writes.clone();
        tokio::spawn(async move {
            let (answer, drain) = match serve(&*host, &method, params).await {
                Ok((answer, drain)) => (Ok(answer), drain),
                Err(e) => (Err(e), Drain::Nothing),
            };
            let _ = writes.send(Write::Answer {
                responder,
                answer,
                drain,
            });
        });
    }
}

/// Whether the ack of `command` waits for a plugin or a disk, which may never
/// answer.
fn acks_late(command: &Command) -> bool {
    matches!(
        command,
        Command::Background { .. }
            | Command::ReadPermissionRules
            | Command::RemovePermissionRule { .. }
    )
}

/// Applies a lane's commands in turn, and ends once none is left.
async fn run_lane(
    host: Arc<dyn SessionApi>,
    writes: UnboundedSender<Write>,
    lanes: Lanes,
    lane: SubscriptionId,
    mut next: Queued,
) {
    loop {
        let is_acked_late = acks_late(&next.0.command);
        let applied = apply(Arc::clone(&host), writes.clone(), next);
        match is_acked_late {
            true => send_apart(applied).await,
            false => applied.await,
        }
        let mut waiting = lock(&lanes);
        next = match waiting.get_mut(&lane).and_then(VecDeque::pop_front) {
            Some(queued) => queued,
            None => {
                waiting.remove(&lane);
                return;
            }
        };
    }
}

async fn apply(
    host: Arc<dyn SessionApi>,
    writes: UnboundedSender<Write>,
    (sent, responder): Queued,
) {
    let SendParams {
        subscription,
        key,
        command,
    } = sent;
    let answer = answer(host.send(&subscription, key, command).await);
    let _ = writes.send(Write::Answer {
        responder,
        answer,
        drain: Drain::Subscription(subscription),
    });
}

/// Attaches the stream once the host answered, unless the client gave the
/// subscribe up meanwhile. A given-up rebind is only dropped, so it stays
/// rebindable. A given-up fresh subscription is detached: the client never
/// learned its id, so it would only hold asks for the grace period.
async fn attach(
    host: Arc<dyn SessionApi>,
    writes: UnboundedSender<Write>,
    link: Link,
    subscribing: Arc<Mutex<HashSet<StreamTag>>>,
    stream: StreamTag,
    request: SubscribeRequest,
    responder: Responder,
) {
    let session = request.session.clone();
    let rebind = request.rebind.clone();
    let Subscription {
        id,
        epoch,
        resumed,
        events,
    } = match host.subscribe(request).await {
        Ok(subscription) => subscription,
        Err(e) => {
            lock(&subscribing).remove(&stream);
            let _ = writes.send(Write::Answer {
                responder,
                answer: Err(rpc_error(&e)),
                drain: Drain::Nothing,
            });
            return;
        }
    };
    let answer = encode(Subscribed {
        id: id.clone(),
        epoch,
        resumed,
    });
    {
        let mut waiting = lock(&subscribing);
        if waiting.remove(&stream) {
            link.take_over(&id);
            let open = Open {
                tag: stream,
                subscription: id,
                session,
                events,
                is_caught_up: false,
            };
            let _ = writes.send(Write::Attach {
                open,
                answer,
                responder,
            });
            return;
        }
    }
    if rebind.as_ref() != Some(&id)
        && let Err(e) = host.detach(&id).await
    {
        debug!(stream, error = %e, "could not detach an unclaimed subscription");
    }
    let _ = writes.send(Write::Answer {
        responder,
        answer,
        drain: Drain::Nothing,
    });
}

/// A call that keeps nothing on the connection, and the streams whose
/// events it may have caused.
async fn serve(
    host: &dyn SessionApi,
    method: &str,
    params: Value,
) -> Result<(Value, Drain), RpcError> {
    match method {
        OPEN => Ok((answer(host.open(parse(params)?).await)?, Drain::Nothing)),
        LIST => {
            let listed = host.list(parse(params)?).await;
            let listed = listed.map(|sessions| Listed { sessions });
            Ok((answer(listed)?, Drain::Nothing))
        }
        DETACH => {
            let Detach { subscription } = parse(params)?;
            let detached = answer(host.detach(&subscription).await.map(|()| Done {}))?;
            Ok((detached, Drain::Subscription(subscription)))
        }
        CLOSE => {
            let Session { session } = parse(params)?;
            let totals = answer(host.close(session.clone()).await)?;
            Ok((totals, Drain::Session(session)))
        }
        DELETE => {
            let Session { session } = parse(params)?;
            let deleted = answer(host.delete(session.clone()).await.map(|()| Done {}))?;
            Ok((deleted, Drain::Session(session)))
        }
        FILES => Ok((answer(host.files(parse(params)?).await)?, Drain::Nothing)),
        _ => Err(RpcError::new(METHOD_NOT_FOUND, method)),
    }
}

fn answer<T: Serialize>(result: Result<T, ApiError>) -> Result<Value, RpcError> {
    encode(result.map_err(|e| rpc_error(&e))?)
}

/// Writes what one connection is owed, in order.
pub(crate) struct Writer {
    conn: Connection,
    writes: UnboundedReceiver<Write>,
    streams: Streams,
}

impl Writer {
    pub(crate) async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                write = self.writes.recv() => match write {
                    Some(write) => self.write(write).await,
                    None => return,
                },
                (tag, event) = next_event(&self.conn, &mut self.streams) => self.event(tag, event),
            }
        }
    }

    async fn write(&mut self, write: Write) {
        match write {
            Write::Answer {
                responder,
                answer,
                drain,
            } => {
                self.drain(&drain).await;
                responder.respond(answer);
            }
            Write::Attach {
                open,
                answer,
                responder,
            } => {
                responder.respond(answer);
                self.streams.open.push(open);
            }
            Write::Release(tag) => self.streams.release(tag),
            Write::Hangup => self.streams.open.clear(),
        }
    }

    /// Writes what the covered streams already hold, so a command's events
    /// reach the client before its ack (decision 15). It keeps to the output
    /// budget, or a command sent in the middle of a catch-up would put a whole
    /// transcript of text in memory. The ack could not get there any sooner. And it
    /// reads unconstrained: once the task spent tokio's coop budget, a stream that
    /// holds events reads as empty, and the answer would overtake them.
    async fn drain(&mut self, drain: &Drain) {
        let mut index = 0;
        while let Some(open) = self.streams.open.get_mut(index) {
            if !drain.covers(open) {
                index += 1;
                continue;
            }
            self.conn.below_or_gone(OUTPUT_BUDGET).await;
            let tag = open.tag;
            let next = unconstrained(open.events.next()).now_or_never();
            match next {
                Some(Some(event)) => self.event(tag, Some(event)),
                Some(None) => {
                    self.streams.open.remove(index);
                    self.event(tag, None);
                }
                None => index += 1,
            }
        }
    }

    /// `None` tells the client the host ended the stream.
    fn event(&mut self, tag: StreamTag, event: Option<Sequenced>) {
        let Some(told) = event else {
            return self.end(tag);
        };
        let is_caught_up = matches!(told.event, SessionEvent::ReplayComplete);
        let Err(bytes) = self.tell(tag, &told) else {
            if is_caught_up && let Some(open) = self.streams.get_mut(tag) {
                open.is_caught_up = true;
            }
            return;
        };
        warn!(
            stream = tag,
            seq = told.seq.0,
            bytes,
            "an event fits no line"
        );
        self.fits_no_line(tag, told, bytes);
    }

    /// A live event ends the stream, as for a client that fell behind. The log keeps no
    /// event this long, so the client comes back to a catch-up, which has the
    /// transcript in pieces. What fits no line there gets a stand-in.
    fn fits_no_line(&mut self, tag: StreamTag, mut told: Sequenced, bytes: usize) {
        if self
            .streams
            .get_mut(tag)
            .is_some_and(|open| open.is_caught_up)
        {
            self.streams.release(tag);
            return self.end(tag);
        }
        told.event = too_long::shortened(told.event, bytes);
        if self.tell(tag, &told).is_err() {
            told.event = too_long::left_out(bytes);
            let _ = self.tell(tag, &told);
        }
    }

    /// Fails with the length of a line the client would not read.
    fn tell(&self, tag: StreamTag, sequenced: &Sequenced) -> Result<(), usize> {
        let event = Event {
            stream: tag,
            sequenced,
        };
        match encode(event) {
            Ok(params) => self.conn.notify_in_a_line(EVENT, params),
            Err(e) => {
                warn!(stream = tag, error = %e, "could not encode an event");
                Ok(())
            }
        }
    }

    fn end(&self, tag: StreamTag) {
        match encode(Tagged { stream: tag }) {
            Ok(params) => self.conn.notify(END, params),
            Err(e) => warn!(stream = tag, error = %e, "could not encode the end of a stream"),
        }
    }
}

/// Reads the host's streams only while the client keeps up with what it was
/// sent. A slow client then falls behind on the host, which drops it
/// (decision 21), and this process never buffers its events.
async fn next_event(conn: &Connection, streams: &mut Streams) -> (StreamTag, Option<Sequenced>) {
    conn.below(OUTPUT_BUDGET).await;
    poll_fn(|cx| streams.poll_next(cx)).await
}

/// The connection's open streams, polled in turn so a chatty one never
/// holds up the rest.
#[derive(Default)]
struct Streams {
    open: Vec<Open>,
    next: usize,
}

impl Streams {
    fn get_mut(&mut self, tag: StreamTag) -> Option<&mut Open> {
        self.open.iter_mut().find(|open| open.tag == tag)
    }

    fn release(&mut self, tag: StreamTag) {
        self.open.retain(|open| open.tag != tag);
    }

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<(StreamTag, Option<Sequenced>)> {
        let count = self.open.len();
        for offset in 0..count {
            let index = (self.next + offset) % count;
            let Poll::Ready(event) = self.open[index].events.poll_next_unpin(cx) else {
                continue;
            };
            let tag = self.open[index].tag;
            match event {
                Some(_) => self.next = index + 1,
                None => {
                    self.open.remove(index);
                    self.next = index;
                }
            }
            return Poll::Ready((tag, event));
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use futures::{StreamExt, stream};
    use maki_protocol::testing::FakeHost;
    use maki_protocol::{
        AskKinds, ClientInfo, ClientKind, HostInfo, Seq, Sequenced, SessionApi, SessionEvent,
        SessionId, SessionInfo, SubscribeRequest, Subscriber,
    };
    use serde_json::json;
    use test_case::test_case;
    use tokio::time::{sleep, timeout};

    use super::{DETACH, Detach, EVENT, OUTPUT_BUDGET, Open, Seats, encode, frontend};
    use crate::connection::{ID, METHOD};
    use crate::testing::{connect, request};

    const NAME: &str = "frontend-tests";
    const LETTER: &str = "x";
    const PIECES: usize = 8;
    /// What fills the budget, and one that was read as there was still room.
    const PIECES_HELD: usize = 2;
    const TAG: u64 = 1;
    const CALL: i64 = 7;
    const IDLE: Duration = Duration::from_secs(1);
    const HANG_GUARD: Duration = Duration::from_secs(60);
    const HUNG: &str = "the writer still waits for a client that left";
    const BUFFERED: &str = "the writer holds more text than its budget";
    const OVERTOOK: &str = "the answer overtook the events ahead of it";

    /// A client that sends a command while its catch-up is on the way does not have the
    /// writer put all the rest of that in memory. The answer still comes last.
    #[test_case(true ; "and_reads_on")]
    #[test_case(false ; "and_leaves")]
    #[tokio::test(start_paused = true)]
    async fn a_command_in_a_catch_up_keeps_the_writer_to_its_budget(reads_on: bool) {
        let session = SessionId(NAME.into());
        let fake = Arc::new(FakeHost::new(
            SessionInfo {
                id: session.clone(),
                cwd: NAME.into(),
                history_cwd: None,
                host: HostInfo::default(),
            },
            Vec::new(),
        ));
        let subscribe = SubscribeRequest {
            session: session.clone(),
            subscriber: Subscriber {
                asks: AskKinds::default(),
                client: ClientInfo {
                    name: NAME.into(),
                    version: NAME.into(),
                    kind: ClientKind::Tui,
                },
            },
            resume: None,
            rebind: None,
        };
        let subscription = fake.subscribe(subscribe).await.unwrap().id;
        let mut writer = None;
        let (conn, mut peer) = connect(|conn| {
            let (native, built) = frontend(fake, Seats::default(), conn.clone());
            writer = Some(built);
            native
        });
        let mut writer = writer.unwrap();
        let read = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&read);
        let piece = |_| Sequenced {
            seq: Seq(0),
            origin: None,
            by: None,
            event: SessionEvent::Title {
                title: LETTER.repeat(OUTPUT_BUDGET),
            },
        };
        let pieces = stream::iter((0..PIECES).map(piece)).chain(stream::pending());
        writer.streams.open.push(Open {
            tag: TAG,
            subscription: subscription.clone(),
            session,
            events: Box::pin(pieces.inspect(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
            })),
            is_caught_up: false,
        });
        let running = tokio::spawn(writer.run());

        let detach = encode(Detach { subscription }).unwrap();
        peer.send(&request(json!(CALL), DETACH, detach)).await;
        sleep(IDLE).await;
        let held = read.load(Ordering::Relaxed);
        assert!(held <= PIECES_HELD, "{BUFFERED}: {held}");

        if reads_on {
            for _ in 0..PIECES {
                assert_eq!(peer.recv().await[METHOD], EVENT, "{OVERTOOK}");
            }
            assert_eq!(peer.recv().await[ID], CALL);
        }
        drop(peer);
        timeout(HANG_GUARD, running).await.expect(HUNG).unwrap();
        drop(conn);
    }
}
