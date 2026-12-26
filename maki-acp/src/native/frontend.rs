//! The native wire on a host. [`Native`] starts each `maki/*` call of one
//! connection on the host, and the connection's one [`Writer`] writes
//! everything the client is owed, in order.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::channel::mpsc::UnboundedSender as PasteSender;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use maki_protocol::{
    ApiError, Command, EventStream, LoginFlow, LoginRequest, LoginSite, Sequenced, SessionApi,
    SessionId, SubscribeRequest, Subscription, SubscriptionId,
};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::unconstrained;
use tracing::{debug, warn};

use super::{
    CLOSE, DELETE, DETACH, DROP, Detach, Done, END, EVENT, Event, INFO, LIST, LOGIN, LOGIN_DONE,
    LOGIN_PASTE, LOGOUT, Listed, Login, LoginId, Logout, OPEN, Paste, SEND, SUBSCRIBE, SendParams,
    Session, StreamTag, Subscribe, Subscribed, Tagged, initialized, rpc_error,
};
use crate::connection::{
    Connection, Handler, METHOD_NOT_FOUND, Notification, Request, Responder, RpcError, lock,
};
use crate::front::{INITIALIZE, invalid_params, parse};
use crate::pump::{encode, send_apart};

const NO_LOGIN: &str = "no login of this connection waits under this id";
/// Bytes the connection may hold unwritten before the writer stops reading
/// the host's streams.
pub(super) const OUTPUT_BUDGET: usize = 1024 * 1024;

/// The handler of a connection whose `initialize` picked the native wire,
/// and the writer that serves it. The writer runs until the client's input
/// ended and every call it started was answered.
pub(crate) fn frontend(
    host: Arc<dyn SessionApi>,
    site: LoginSite,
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
        site,
        writes,
        lanes: Arc::default(),
        subscribing: Arc::default(),
        logins: Arc::default(),
    };
    (native, writer)
}

/// Runs on the connection's reader, so it only starts each call. Its
/// answer goes through the [`Writer`].
pub(crate) struct Native {
    host: Arc<dyn SessionApi>,
    /// Where the client sits, as only the transport knows (decision 9).
    site: LoginSite,
    writes: UnboundedSender<Write>,
    lanes: Lanes,
    /// The streams whose subscribe the host has not answered yet. Giving
    /// one up takes it out, so it never attaches.
    subscribing: Arc<Mutex<HashSet<StreamTag>>>,
    logins: Arc<Mutex<Logins>>,
}

/// The commands that wait behind the one the host is applying, per lane.
/// A lane is here only while it has work, so idle ones cost nothing.
type Lanes = Arc<Mutex<HashMap<Lane, VecDeque<Queued>>>>;

/// A subscription's commands reach the host one at a time, in the order
/// the client sent them, so the client may send the next before the last
/// is acked. One whose ack waits for a plugin or for the permissions files holds
/// up none, see [`send_apart`]. Keystrokes keep their own order and never wait
/// behind a command.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Lane {
    subscription: SubscriptionId,
    keystrokes: bool,
}

type Queued = (SendParams, Responder);

/// The logins this connection started, until each ends.
#[derive(Default)]
struct Logins {
    started: u64,
    flows: HashMap<u64, Flow>,
}

struct Flow {
    paste: PasteSender<String>,
    /// Taken by the `maki/login/done` that waits on it.
    done: Option<LoginDone>,
}

type LoginDone = BoxFuture<'static, Result<(), ApiError>>;

impl Logins {
    fn start(&mut self, paste: PasteSender<String>, done: LoginDone) -> u64 {
        self.started += 1;
        let flow = Flow {
            paste,
            done: Some(done),
        };
        self.flows.insert(self.started, flow);
        self.started
    }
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
}

impl Handler for Native {
    fn request(&self, request: Request) -> Option<Request> {
        match request.method.as_str() {
            INITIALIZE => {
                let answer = initialized(&request.params);
                request.respond(Ok(answer));
            }
            INFO => request.respond(encode(self.host.info())),
            SEND => self.send(request),
            SUBSCRIBE => self.subscribe(request),
            LOGIN => self.login(request),
            LOGIN_DONE => self.login_done(request),
            OPEN | LIST | DETACH | CLOSE | DELETE | LOGOUT => self.call(request),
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
            LOGIN_PASTE => self.paste(params),
            _ => debug!(method = %method, "unknown notification"),
        }
    }

    /// Every subscribe still waiting is given up. The lock keeps a stream
    /// from attaching after the hangup cleared them all.
    fn output_ended(&self) {
        let mut subscribing = lock(&self.subscribing);
        subscribing.clear();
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
        let lane = Lane {
            subscription: sent.subscription.clone(),
            keystrokes: matches!(sent.command, Command::Ui { .. }),
        };
        let mut lanes = lock(&self.lanes);
        match lanes.entry(lane) {
            Entry::Occupied(mut waiting) => waiting.get_mut().push_back((sent, responder)),
            Entry::Vacant(idle) => {
                let lane = idle.key().clone();
                idle.insert(VecDeque::new());
                tokio::spawn(run_lane(
                    Arc::clone(&self.host),
                    self.writes.clone(),
                    Arc::clone(&self.lanes),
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

    /// The site is the transport's, never the client's (decision 9).
    fn login(&self, request: Request) {
        let Request {
            params, responder, ..
        } = request;
        let login: LoginRequest = match parse(params) {
            Ok(login) => login,
            Err(e) => return responder.respond(Err(e)),
        };
        let host = Arc::clone(&self.host);
        let site = self.site;
        let logins = Arc::clone(&self.logins);
        let writes = self.writes.clone();
        tokio::spawn(async move {
            let answer = match host.login(login, site).await {
                Ok(LoginFlow { page, paste, done }) => {
                    let login = lock(&logins).start(paste, done);
                    encode(Login { login, page })
                }
                Err(e) => Err(rpc_error(&e)),
            };
            let _ = writes.send(Write::Answer {
                responder,
                answer,
                drain: Drain::Nothing,
            });
        });
    }

    /// Answers once the login ended. A `$/cancel_request`, or the end of
    /// the connection, gives it up, as dropping `LoginFlow::done` does.
    fn login_done(&self, request: Request) {
        let Request {
            params, responder, ..
        } = request;
        let taken = parse::<LoginId>(params).and_then(|LoginId { login }| {
            let done = lock(&self.logins)
                .flows
                .get_mut(&login)
                .and_then(|flow| flow.done.take());
            done.map(|done| (login, done))
                .ok_or_else(|| invalid_params(&format!("{NO_LOGIN}: {login}")))
        });
        let (login, done) = match taken {
            Ok(taken) => taken,
            Err(e) => return responder.respond(Err(e)),
        };
        let (give_up, given_up) = oneshot::channel();
        responder.on_cancel(move || {
            let _ = give_up.send(());
        });
        let logins = Arc::clone(&self.logins);
        let writes = self.writes.clone();
        tokio::spawn(async move {
            let ended = tokio::select! {
                Ok(()) = given_up => None,
                ended = done => Some(ended),
            };
            lock(&logins).flows.remove(&login);
            if let Some(ended) = ended {
                let _ = writes.send(Write::Answer {
                    responder,
                    answer: answer(ended.map(|()| Done {})),
                    drain: Drain::Nothing,
                });
            }
        });
    }

    fn paste(&self, params: Value) {
        match parse::<Paste>(params) {
            Ok(Paste { login, text }) => {
                if let Some(flow) = lock(&self.logins).flows.get(&login) {
                    let _ = flow.paste.unbounded_send(text);
                }
            }
            Err(e) => debug!(error = %e, "unreadable paste"),
        }
    }
}

/// Whether the ack of `command` waits for a plugin or a disk, which may never
/// answer.
pub(crate) fn acks_late(command: &Command) -> bool {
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
    lane: Lane,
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
    subscribing: Arc<Mutex<HashSet<StreamTag>>>,
    stream: StreamTag,
    request: SubscribeRequest,
    responder: Responder,
) {
    let session = request.session.clone();
    let rebind = request.rebind.clone();
    let Subscription { id, epoch, events } = match host.subscribe(request).await {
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
    });
    {
        let mut waiting = lock(&subscribing);
        if waiting.remove(&stream) {
            let open = Open {
                tag: stream,
                subscription: id,
                session,
                events,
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
        LOGOUT => {
            let Logout { provider } = parse(params)?;
            let logged_out = host.logout(&provider).await.map(|()| Done {});
            Ok((answer(logged_out)?, Drain::Nothing))
        }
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
                    Some(write) => self.write(write),
                    None => return,
                },
                (tag, event) = next_event(&self.conn, &mut self.streams) => self.event(tag, event),
            }
        }
    }

    fn write(&mut self, write: Write) {
        match write {
            Write::Answer {
                responder,
                answer,
                drain,
            } => {
                self.drain(&drain);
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
            Write::Release(tag) => self.streams.open.retain(|open| open.tag != tag),
            Write::Hangup => self.streams.open.clear(),
        }
    }

    /// Writes what the covered streams already hold, so a command's events
    /// reach the client before its ack (decision 15). It skips the output
    /// budget, since the host already holds these events. And it reads
    /// unconstrained: once the task spent tokio's coop budget, a stream that
    /// holds events reads as empty, and the answer would overtake them.
    fn drain(&mut self, drain: &Drain) {
        let mut index = 0;
        while let Some(open) = self.streams.open.get_mut(index) {
            if !drain.covers(open) {
                index += 1;
                continue;
            }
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
    fn event(&self, tag: StreamTag, event: Option<Sequenced>) {
        let sent = match event {
            Some(sequenced) => encode(Event {
                stream: tag,
                sequenced,
            })
            .map(|params| (EVENT, params)),
            None => encode(Tagged { stream: tag }).map(|params| (END, params)),
        };
        match sent {
            Ok((method, params)) => self.conn.notify(method, params),
            Err(e) => warn!(stream = tag, error = %e, "could not encode an event"),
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
