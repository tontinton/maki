//! [`SessionApi`] on a host in another process, through its native wire
//! (decision 26). Each call is its `maki/*` method, and each `maki/event`
//! goes to the stream it names. Nothing is mapped. A lost connection is
//! dialed again, and each stream a caller still reads rebinds its
//! subscription from where it left off.

use std::collections::HashMap;
use std::io;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::mpsc::unbounded as paste_channel;
use futures::future::join_all;
use futures::{Stream, StreamExt};
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, HostInfo, ListFilter, LoginFlow, LoginRequest,
    LoginSite, OpenSession, RejectCode, ResumePoint, Seq, Sequenced, SessionApi, SessionEvent,
    SessionId, SessionInfo, SessionSummary, SessionTotals, StartConfig, SubscribeRequest,
    Subscriber, Subscription, SubscriptionId,
};
use maki_providers::LOG_FORMAT_VERSION;
use maki_server::{DEFAULT_RETAINED_EVENTS, HostSettings};
use maki_storage::id::MakiId;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::connection::{Connection, Handler, Notification, ResponseFuture, RpcError, lock};
use crate::front::INITIALIZE;
use crate::native::{
    self, CLOSE, DELETE, DETACH, DROP, Detach, Done, END, EVENT, Event, INFO, LIST, LOGIN,
    LOGIN_DONE, LOGIN_PASTE, LOGOUT, Listed, Login, LoginId, Logout, OPEN, Paste, SEND, SUBSCRIBE,
    SendParams, Session, StreamTag, Subscribe, Subscribed, Tagged, UPGRADE, api_error,
};

pub(crate) const PEER: &str = "the maki host";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The first redial is at once, the next after this, doubling up to
/// [`RECONNECT_MAX`].
const RECONNECT_FIRST: Duration = Duration::from_millis(100);
/// Short enough that a laptop that woke up is back soon after its network.
const RECONNECT_MAX: Duration = Duration::from_secs(5);
/// For the dial, `initialize` and `maki/info` together, unless the
/// [`Dialer`] sets its own.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const REBIND_TIMEOUT: Duration = Duration::from_secs(10);
const UNREADABLE: &str = "unreadable answer";
pub(crate) const HOST_GONE: &str = "the connection to the host is gone";
pub(crate) const TIMED_OUT: &str = "did not answer in time";
pub(crate) const NEWER_MESSAGES: &str = "writes messages in a newer format";
/// The longest catch-up a host of this build sends: the logged events its
/// log keeps, and its `ReplayComplete`.
const CATCH_UP_LIMIT: usize = DEFAULT_RETAINED_EVENTS + 1;

pub type DialedReader = Box<dyn AsyncRead + Send + Unpin>;
pub type DialedWriter = Box<dyn AsyncWrite + Send + Unpin>;

/// Opens a byte stream to a host that serves the native wire, like a
/// `maki acp` child's stdio or the daemon's socket: once to connect, and
/// again after each lost connection.
#[async_trait]
pub trait Dialer: Send + Sync + 'static {
    /// [`io::ErrorKind::PermissionDenied`] says that no later dial gets in
    /// either, so the host is given up on. A login that fails after the dial,
    /// as over ssh, only reads as a lost link, so the dialer has to keep it
    /// in mind and say so on the next dial.
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)>;

    /// How long the dial, `initialize` and `maki/info` may take together.
    /// A dial that waits on a person, like an ssh login, needs longer.
    fn handshake_timeout(&self) -> Duration {
        HANDSHAKE_TIMEOUT
    }

    /// How often a link that may go quiet without ending, like ssh, is
    /// probed. A probe unanswered while no byte moved either way for as long
    /// gives the link up and dials again. `None` trusts the transport to end
    /// a dead link.
    fn probe_interval(&self) -> Option<Duration> {
        None
    }

    /// What kept the last dial from the host, if the dialer heard more of it than the
    /// connection did, as ssh says it.
    async fn last_words(&self) -> Option<String> {
        None
    }
}

pub struct RemoteHost {
    pub(crate) shared: Arc<Shared>,
    /// `None` for a host on one connection, which is never dialed again.
    redial: Option<AbortOnDropHandle<()>>,
}

/// Whether calls reach the host now.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkState {
    Up,
    /// Dialing again. Calls wait.
    Down {
        /// When it was noticed. A link that went quiet shows only by a
        /// [`Dialer::probe_interval`].
        since: Instant,
        /// What the last dial failed with. `None` until one did.
        why: Option<String>,
    },
    /// Out of reach for good. Every call fails with this.
    Gone(ApiError),
}

/// How long a lost host is dialed.
#[derive(Clone, Copy, PartialEq)]
enum Patience {
    /// For as long as the host keeps the subscriptions of a lost link.
    RebindGrace,
    /// Until the [`RemoteHost`] is dropped.
    Forever,
}

pub(crate) struct Shared {
    link: watch::Sender<Link>,
    /// `link` as a caller sees it, changed with it.
    state: watch::Sender<LinkState>,
    info: Mutex<HostInfo>,
    feeds: Mutex<Feeds>,
    /// Live events a caller may leave unread on one stream before it is let
    /// go, as a host drops a subscriber that falls behind (decision 21).
    feed_capacity: usize,
}

enum Link {
    Up(Connection),
    /// Connected again and taking the subscriptions back. Calls wait, so a
    /// command's events still reach its stream before its ack.
    Rejoining(Connection),
    Down,
    Gone(ApiError),
}

impl Link {
    fn connected(&self) -> Option<&Connection> {
        match self {
            Self::Up(conn) | Self::Rejoining(conn) => Some(conn),
            Self::Down | Self::Gone(_) => None,
        }
    }

    fn hang_up(&self) {
        if let Some(conn) = self.connected() {
            conn.close();
        }
    }
}

#[derive(Default)]
struct Feeds {
    last_tag: StreamTag,
    open: HashMap<StreamTag, Feed>,
}

/// One stream, as its caller reads it.
struct Feed {
    items: UnboundedSender<Item>,
    unread: Arc<Unread>,
    /// Its `subscriber` is the attendance the host last took (decision 5).
    request: SubscribeRequest,
    /// The last `Attend` sent and not answered yet, under its key. A rebind
    /// sends it, since the host may have applied it and lost the ack.
    asked: Option<(CommandKey, Subscriber)>,
    /// Set once the host answered the subscribe.
    joined: Option<Subscribed>,
    /// The `seq` of the last event handed over, where a rebind resumes.
    /// `None` until the first catch-up ends.
    resume: Option<Seq>,
    /// Set while a rebind is checked. What the new stream sends waits here
    /// until it is clear that it goes on from `resume`.
    rejoining: Option<Rejoining>,
    /// How many events of the first catch-up came so far.
    caught: usize,
}

#[derive(Default)]
struct Rejoining {
    held: Vec<Sequenced>,
    answered: bool,
    ended: bool,
}

/// What a caller left on its stream, so a caller that never reads is let
/// go before it buffers without bound.
#[derive(Default)]
struct Unread {
    /// Live events, which count against the feed's capacity.
    live: AtomicUsize,
    /// What rebinds replayed. The next rebind lets the stream go if any of
    /// it is still unread.
    replayed: AtomicUsize,
}

struct Item {
    event: Sequenced,
    tally: Tally,
}

/// The count an item stays in until the caller reads it.
#[derive(Clone, Copy)]
enum Tally {
    /// The first catch-up, which came before the caller could read.
    Uncounted,
    Live,
    Replayed,
}

impl Tally {
    fn counter(self, unread: &Unread) -> Option<&AtomicUsize> {
        match self {
            Self::Uncounted => None,
            Self::Live => Some(&unread.live),
            Self::Replayed => Some(&unread.replayed),
        }
    }
}

/// What becomes of a feed.
enum Fate {
    Keep,
    /// The host ended the stream.
    End,
    /// This side lets the stream go and tells the host to drop it, which
    /// leaves its subscription rebindable.
    Release,
}

impl Feed {
    fn serves(&self, subscription: &SubscriptionId) -> bool {
        self.joined
            .as_ref()
            .is_some_and(|joined| joined.id == *subscription)
    }

    /// A catch-up past [`CATCH_UP_LIMIT`] lets the stream go, the first one
    /// or a rebind's, so a host that never ends its catch-up cannot fill
    /// this process. The caller subscribes again, as after a lost
    /// connection. The bound is the host's log rather than `capacity`,
    /// since a rebind after a long drop rightly replays more than a caller
    /// may leave unread live.
    fn take(&mut self, event: Sequenced, capacity: usize) -> Fate {
        if let Some(rejoining) = &mut self.rejoining {
            if rejoining.held.len() >= CATCH_UP_LIMIT {
                return Fate::Release;
            }
            rejoining.held.push(event);
            return self.settle(capacity);
        }
        if self.resume.is_some() {
            return self.live(event, capacity);
        }
        self.caught += 1;
        if self.caught > CATCH_UP_LIMIT {
            return Fate::Release;
        }
        if matches!(event.event, SessionEvent::ReplayComplete) {
            self.resume = Some(event.seq);
        }
        self.hand(event, Tally::Uncounted)
    }

    /// `SessionEnded` always gets through, so a caller still attached at
    /// the end reads it (decision 21).
    fn live(&mut self, event: Sequenced, capacity: usize) -> Fate {
        let last = matches!(event.event, SessionEvent::SessionEnded { .. });
        if !last && self.unread.live.load(Ordering::Acquire) >= capacity {
            return Fate::Release;
        }
        self.resume = Some(event.seq);
        self.hand(event, Tally::Live)
    }

    /// A rebind's catch-up counts against no capacity, as the host's does
    /// not: it came in one burst, so the caller could not have read it
    /// yet. Its length alone never costs the stream it rebinds.
    fn replayed(&mut self, event: Sequenced) -> Fate {
        self.resume = Some(event.seq);
        self.hand(event, Tally::Replayed)
    }

    fn hand(&self, event: Sequenced, tally: Tally) -> Fate {
        if let Some(counter) = tally.counter(&self.unread) {
            counter.fetch_add(1, Ordering::AcqRel);
        }
        match self.items.send(Item { event, tally }) {
            Ok(()) => Fate::Keep,
            Err(_) => Fate::Release,
        }
    }

    fn end(&mut self, capacity: usize) -> Fate {
        match &mut self.rejoining {
            Some(rejoining) => {
                rejoining.ended = true;
                self.settle(capacity)
            }
            None => Fate::End,
        }
    }

    fn answered(&mut self, capacity: usize) -> Fate {
        if let Some(rejoining) = &mut self.rejoining {
            rejoining.answered = true;
        }
        self.settle(capacity)
    }

    /// A rebound stream goes on only when its catch-up is exactly the
    /// logged events right after `resume`. Then its `ReplayComplete` tells
    /// the caller nothing new. Any other catch-up, like a log that lost
    /// those events, is a new view the caller must fold from scratch, so
    /// the stream ends and the caller subscribes again.
    ///
    /// A caller that left the last rebind's catch-up or a full feed unread
    /// loses the stream here. Each rebind would otherwise add a catch-up
    /// on a link that keeps dropping, so this bounds what waits for it to
    /// `capacity` live events and one catch-up.
    fn settle(&mut self, capacity: usize) -> Fate {
        let Some(Rejoining { held, ended, .. }) = self.rejoining.take_if(|rejoining| {
            rejoining.answered && (rejoining.ended || replay_complete(&rejoining.held).is_some())
        }) else {
            return Fate::Keep;
        };
        let complete = replay_complete(&held);
        let replayed = complete.unwrap_or(held.len());
        let after = self.resume.map_or(0, |seq| seq.0);
        let exact = held[..replayed]
            .iter()
            .zip(after + 1..)
            .all(|(event, seq)| event.seq.0 == seq)
            && complete.is_none_or(|at| held[at].seq.0 == after + at as u64);
        let behind = self.unread.replayed.load(Ordering::Acquire) > 0
            || self.unread.live.load(Ordering::Acquire) >= capacity;
        if !exact || behind {
            return Fate::Release;
        }
        for (index, event) in held.into_iter().enumerate() {
            let fate = if index < replayed {
                self.replayed(event)
            } else if index > replayed {
                self.live(event, capacity)
            } else {
                continue;
            };
            if matches!(fate, Fate::Release) {
                return Fate::Release;
            }
        }
        match ended {
            true => Fate::End,
            false => Fate::Keep,
        }
    }

    /// The subscribe that takes this stream's subscription back on a new
    /// connection. `None` before the first catch-up ended, since there is
    /// no point to resume from.
    fn rejoin(&mut self, tag: StreamTag) -> Option<Subscribe> {
        let (Some(joined), Some(seq)) = (&self.joined, self.resume) else {
            return None;
        };
        let mut request = self.request.clone();
        if let Some((_, asked)) = &self.asked {
            request.subscriber = asked.clone();
        }
        request.resume = Some(ResumePoint {
            epoch: joined.epoch.clone(),
            seq,
        });
        request.rebind = Some(joined.id.clone());
        self.rejoining = Some(Rejoining::default());
        Some(Subscribe {
            stream: tag,
            request,
        })
    }
}

fn replay_complete(events: &[Sequenced]) -> Option<usize> {
    events
        .iter()
        .position(|event| matches!(event.event, SessionEvent::ReplayComplete))
}

/// Why a dial gave no connection.
enum Unreached {
    Lost(ApiError),
    /// The [`Dialer`] may not reach the host, or the peer is no maki host, an
    /// older one, or one whose messages this build cannot read, so dialing
    /// again changes nothing.
    Refused(ApiError),
}

impl From<Unreached> for ApiError {
    fn from(unreached: Unreached) -> Self {
        match unreached {
            Unreached::Lost(e) | Unreached::Refused(e) => e,
        }
    }
}

/// A connection still in its handshake. Its reader holds a handle to it, so
/// it would live on when the handshake fails or its caller stops waiting.
struct Untried(Option<Connection>);

impl Drop for Untried {
    fn drop(&mut self) {
        if let Some(conn) = &self.0 {
            conn.give_up();
        }
    }
}

/// The wait before the next dial.
#[derive(Default)]
struct Backoff(Duration);

impl Backoff {
    async fn wait(&mut self) {
        if !self.0.is_zero() {
            sleep(self.0).await;
        }
        self.0 = (self.0 * 2).clamp(RECONNECT_FIRST, RECONNECT_MAX);
    }
}

impl Shared {
    fn new(feed_capacity: usize) -> Arc<Self> {
        let since = Instant::now();
        Arc::new(Self {
            link: watch::channel(Link::Down).0,
            state: watch::channel(LinkState::Down { since, why: None }).0,
            info: Mutex::default(),
            feeds: Mutex::default(),
            feed_capacity,
        })
    }

    /// `false` once the host is gone, which nothing undoes. The state changes
    /// under the link's lock, so nobody sees one without the other. Nobody
    /// replaces the connection of a host that is gone, so it is closed here.
    fn set_link(&self, next: Link) -> bool {
        self.link.send_if_modified(|link| {
            if matches!(link, Link::Gone(_)) {
                return false;
            }
            self.state.send_if_modified(|state| {
                let shown = match (&next, &*state) {
                    (Link::Up(_), _) => LinkState::Up,
                    (Link::Gone(error), _) => LinkState::Gone(error.clone()),
                    (Link::Rejoining(_) | Link::Down, LinkState::Down { .. }) => return false,
                    (Link::Rejoining(_) | Link::Down, _) => LinkState::Down {
                        since: Instant::now(),
                        why: None,
                    },
                };
                *state = shown;
                true
            });
            if matches!(next, Link::Gone(_)) {
                link.hang_up();
            }
            *link = next;
            true
        })
    }

    fn dial_failed(&self, error: String) {
        self.state.send_if_modified(|state| match state {
            LinkState::Down { why, .. } if why.as_ref() != Some(&error) => {
                *why = Some(error);
                true
            }
            _ => false,
        });
    }

    /// Resolves once the host is out of reach for good.
    pub(crate) async fn given_up(&self) {
        let mut link = self.link.subscribe();
        let _ = link.wait_for(|link| matches!(link, Link::Gone(_))).await;
    }

    /// Never one that closed already: the redial is about to replace it.
    pub(crate) async fn connection(&self) -> Result<Connection, ApiError> {
        let mut link = self.link.subscribe();
        loop {
            match &*link.borrow_and_update() {
                Link::Up(conn) if !conn.is_closed() => return Ok(conn.clone()),
                Link::Gone(error) => return Err(error.clone()),
                Link::Up(_) | Link::Rejoining(_) | Link::Down => {}
            }
            if link.changed().await.is_err() {
                return Err(transport(HOST_GONE));
            }
        }
    }

    /// No later than `give_up`, if one is set.
    async fn handshake(
        self: &Arc<Self>,
        dialer: &dyn Dialer,
        give_up: Option<Instant>,
    ) -> Result<Connection, Unreached> {
        let full = Instant::now() + dialer.handshake_timeout();
        let deadline = give_up.map_or(full, |give_up| full.min(give_up));
        let (reader, writer) = timeout_at(deadline, dialer.dial())
            .await
            .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, TIMED_OUT)))
            .map_err(|e| {
                let error = transport(&format!("{PEER}: {e}"));
                match e.kind() {
                    io::ErrorKind::PermissionDenied => Unreached::Refused(error),
                    _ => Unreached::Lost(error),
                }
            })?;
        let demux = Demux {
            shared: Arc::downgrade(self),
            single: false,
        };
        let conn = Connection::new(PEER, reader, writer, |_| demux);
        let mut untried = Untried(Some(conn.clone()));
        *lock(&self.info) = timeout_at(deadline, introduce(&conn))
            .await
            .unwrap_or_else(|_| Err(Unreached::Lost(timed_out())))?;
        untried.0 = None;
        Ok(conn)
    }

    fn open_feed(self: &Arc<Self>, request: &SubscribeRequest) -> (StreamTag, FeedStream) {
        let (items, received) = unbounded_channel();
        let unread = Arc::new(Unread::default());
        let mut feeds = lock(&self.feeds);
        feeds.last_tag += 1;
        let tag = feeds.last_tag;
        let feed = Feed {
            items,
            unread: Arc::clone(&unread),
            request: request.clone(),
            asked: None,
            joined: None,
            resume: None,
            rejoining: None,
            caught: 0,
        };
        feeds.open.insert(tag, feed);
        let stream = FeedStream {
            received,
            unread,
            _guard: FeedGuard {
                shared: Arc::downgrade(self),
                tag,
            },
        };
        (tag, stream)
    }

    fn joined(&self, tag: StreamTag, subscribed: &Subscribed) {
        if let Some(feed) = lock(&self.feeds).open.get_mut(&tag) {
            feed.joined = Some(subscribed.clone());
        }
    }

    /// From the moment an `Attend` goes out, a rebind sends it.
    pub(crate) fn asked(&self, sent: &SendParams) {
        let Command::Attend { attendance, asks } = &sent.command else {
            return;
        };
        let mut feeds = lock(&self.feeds);
        for feed in feeds
            .open
            .values_mut()
            .filter(|feed| feed.serves(&sent.subscription))
        {
            let mut subscriber = feed.request.subscriber.clone();
            subscriber.attendance = attendance.clone();
            subscriber.asks = asks.clone();
            feed.asked = Some((sent.key.clone(), subscriber));
        }
    }

    /// An ack makes an `Attend` the attendance, also one the host answered
    /// from its ack cache. A refusal drops it. A lost answer leaves it
    /// asked, since the host may still have applied it.
    pub(crate) fn answered(&self, sent: &SendParams, acked: &Result<CommandAck, ApiError>) {
        let Command::Attend { attendance, asks } = &sent.command else {
            return;
        };
        if matches!(acked, Err(ApiError::Transport { .. })) {
            return;
        }
        let mut feeds = lock(&self.feeds);
        for feed in feeds
            .open
            .values_mut()
            .filter(|feed| feed.serves(&sent.subscription))
        {
            if acked.is_ok() {
                feed.request.subscriber.attendance = attendance.clone();
                feed.request.subscriber.asks = asks.clone();
            }
            if feed.asked.as_ref().is_some_and(|(key, _)| *key == sent.key) {
                feed.asked = None;
            }
        }
    }

    /// An event this build cannot read, of a variant it knows, means a
    /// broken peer. Ending its stream shows that, where skipping it would
    /// hide a gap.
    fn event(&self, params: Value) {
        let Event { stream, sequenced } = match serde_json::from_value::<Event<Value>>(params) {
            Ok(event) => event,
            Err(e) => {
                warn!(error = %e, "unreadable event");
                return;
            }
        };
        match serde_json::from_value::<Sequenced>(sequenced) {
            Ok(sequenced) => {
                self.with_feed(stream, |feed, capacity| feed.take(sequenced, capacity))
            }
            Err(e) => {
                warn!(stream, error = %e, "unreadable event");
                self.with_feed(stream, |_, _| Fate::Release);
            }
        }
    }

    fn with_feed(&self, tag: StreamTag, act: impl FnOnce(&mut Feed, usize) -> Fate) {
        let fate = {
            let mut feeds = lock(&self.feeds);
            let Some(feed) = feeds.open.get_mut(&tag) else {
                return;
            };
            let fate = act(feed, self.feed_capacity);
            if !matches!(fate, Fate::Keep) {
                feeds.open.remove(&tag);
            }
            fate
        };
        if matches!(fate, Fate::Release) {
            self.tell(DROP, Tagged { stream: tag });
        }
    }

    /// The one connection of a host that is never dialed again went away:
    /// every stream ends, and every call from now on fails with why.
    fn gone(&self, error: &RpcError) {
        self.set_link(Link::Gone(transport(&error.message)));
        self.end_streams();
    }

    fn end_streams(&self) {
        lock(&self.feeds).open.clear();
    }

    /// The caller let its stream go.
    fn release(&self, tag: StreamTag) {
        if lock(&self.feeds).open.remove(&tag).is_some() {
            self.tell(DROP, Tagged { stream: tag });
        }
    }

    /// Where a command of `subscription` goes out now. `None` while calls
    /// would wait, and once its stream ended, which the caller answers with a
    /// new subscription.
    pub(crate) fn live(&self, subscription: &SubscriptionId) -> Option<Connection> {
        let conn = match &*self.link.borrow() {
            Link::Up(conn) if !conn.is_closed() => conn.clone(),
            _ => return None,
        };
        let feeds = lock(&self.feeds);
        let is_read = feeds.open.values().any(|feed| feed.serves(subscription));
        is_read.then_some(conn)
    }

    /// Nothing to tell while dialing again: the lost connection dropped
    /// every stream.
    fn tell(&self, method: &str, params: impl Serialize) {
        let link = self.link.borrow();
        let Some(conn) = link.connected() else {
            return;
        };
        match serde_json::to_value(params) {
            Ok(params) => conn.notify(method, params),
            Err(e) => warn!(method, error = %e, "could not encode a notification"),
        }
    }

    /// Takes back the subscription of every stream a caller still reads.
    async fn rejoin(&self, conn: &Connection) {
        let mut rebinds = Vec::new();
        lock(&self.feeds)
            .open
            .retain(|tag, feed| match feed.rejoin(*tag) {
                Some(subscribe) => {
                    rebinds.push((subscribe, feed.items.clone()));
                    true
                }
                None => false,
            });
        let rebinds = rebinds
            .into_iter()
            .map(|(subscribe, items)| self.rebind(conn, subscribe, items));
        join_all(rebinds).await;
    }

    /// The host took the subscription back when it answers with the same
    /// id in the same epoch. Otherwise the grace period ran out or the host
    /// restarted: the stream ends, and a fresh subscription nobody asked
    /// for is detached. A connection lost again leaves the stream to the
    /// next one. A caller that drops the stream meanwhile cancels the
    /// request, so the host attaches nothing nobody reads.
    async fn rebind(&self, conn: &Connection, subscribe: Subscribe, items: UnboundedSender<Item>) {
        let answer = tokio::select! {
            () = items.closed() => return,
            answer = timeout(REBIND_TIMEOUT, call::<Subscribed>(conn, SUBSCRIBE, &subscribe)) => {
                answer.unwrap_or_else(|_| Err(timed_out()))
            }
        };
        let Subscribe { stream, request } = subscribe;
        match answer {
            Ok(joined)
                if request.rebind.as_ref() == Some(&joined.id)
                    && request
                        .resume
                        .as_ref()
                        .is_some_and(|resume| resume.epoch == joined.epoch) =>
            {
                self.with_feed(stream, Feed::answered);
            }
            Err(ApiError::Transport { .. }) if conn.is_closed() => {
                debug!(stream, "lost the host again while rebinding");
            }
            answer => {
                debug!(stream, "the host did not take the subscription back");
                self.with_feed(stream, |_, _| Fate::End);
                if let Ok(stray) = answer {
                    let detach = Detach {
                        subscription: stray.id,
                    };
                    if let Err(e) = call::<Done>(conn, DETACH, &detach).await {
                        debug!(stream, error = %e, "could not detach a stray subscription");
                    }
                }
            }
        }
    }
}

/// Dials again each time the connection is lost, for as long as `patience`
/// says, or until the host refuses the native wire.
async fn redial(
    shared: Arc<Shared>,
    dialer: Arc<dyn Dialer>,
    patience: Patience,
    mut conn: Connection,
) {
    let mut backoff = Backoff::default();
    loop {
        let connected = Instant::now();
        watch(&conn, dialer.probe_interval()).await;
        shared.set_link(Link::Down);
        // A host that lets each link go at once would else be dialed without
        // a pause, for as long as this one stays.
        if patience == Patience::RebindGrace || connected.elapsed() >= RECONNECT_MAX {
            backoff = Backoff::default();
        }
        conn = match reconnect(&shared, &*dialer, patience, &mut backoff).await {
            Ok(conn) => conn,
            Err(e) => {
                warn!(error = %e, "gave up on the host");
                shared.set_link(Link::Gone(e));
                shared.end_streams();
                return;
            }
        };
        // Dropped meanwhile, and nobody is left to close this one.
        if !shared.set_link(Link::Rejoining(conn.clone())) {
            conn.give_up();
            return;
        }
        shared.rejoin(&conn).await;
        if !conn.is_closed() {
            shared.set_link(Link::Up(conn.clone()));
        }
    }
}

/// Resolves once `conn` closes. With `probe`, a `maki/info` goes out each
/// `probe`. `conn` is given up once one is unanswered and no byte moved for
/// as long: a link that went quiet with no end of input, like a stalled ssh,
/// never closes. On a slow link the probe waits behind a large upload, and
/// its answer behind the host's output, so a late answer alone proves
/// nothing.
async fn watch(conn: &Connection, probe: Option<Duration>) {
    let Some(every) = probe else {
        return conn.closed().await;
    };
    loop {
        tokio::select! {
            () = conn.closed() => return,
            () = sleep(every) => {}
        }
        let mut answer = pin!(call::<HostInfo>(conn, INFO, Map::new()));
        let mut deadline = Instant::now() + every;
        while timeout_at(deadline, answer.as_mut()).await.is_err() {
            let quiet_until = conn.last_moved() + every;
            if quiet_until <= deadline {
                warn!(probe = ?every, "the link went silent, dialing the host again");
                conn.give_up();
                break;
            }
            deadline = quiet_until;
        }
    }
}

/// Past the host's rebind grace its subscriptions are gone, so a later
/// connection could not take the streams back. A caller that stays hears of
/// it by the end of its streams, and subscribes again.
async fn reconnect(
    shared: &Arc<Shared>,
    dialer: &dyn Dialer,
    patience: Patience,
    backoff: &mut Backoff,
) -> Result<Connection, ApiError> {
    let grace_ends = Instant::now() + HostSettings::default().rebind_grace;
    if patience == Patience::RebindGrace {
        return dial_until(shared, dialer, Some(grace_ends), backoff).await;
    }
    let mut dialing = pin!(dial_until(shared, dialer, None, backoff));
    match timeout_at(grace_ends, dialing.as_mut()).await {
        Ok(reached) => reached,
        Err(_) => {
            shared.end_streams();
            dialing.await
        }
    }
}

/// Dials until a host answers or refuses, no later than `give_up` if one is
/// set. A dial past it could take nothing back, however long an ssh login
/// lets it wait.
async fn dial_until(
    shared: &Arc<Shared>,
    dialer: &dyn Dialer,
    give_up: Option<Instant>,
    backoff: &mut Backoff,
) -> Result<Connection, ApiError> {
    let mut attempt = 1;
    loop {
        backoff.wait().await;
        match shared.handshake(dialer, give_up).await {
            Ok(conn) => return Ok(conn),
            Err(Unreached::Refused(e)) => return Err(e),
            Err(Unreached::Lost(e)) => {
                if give_up.is_some_and(|give_up| Instant::now() >= give_up) {
                    return Err(e);
                }
                debug!(attempt, error = %e, "could not reach the host again");
                let error = match e {
                    ApiError::Transport { message } => message,
                    error => error.to_string(),
                };
                shared.dial_failed(dialer.last_words().await.unwrap_or(error));
            }
        }
        attempt += 1;
    }
}

/// Makes sure the peer serves the native wire, and learns what it does. A
/// host whose `Message`s are newer than this build's is refused: `Role` and
/// `MessageKind` have no `Unknown`, so whole messages would be dropped.
async fn introduce(conn: &Connection) -> Result<HostInfo, Unreached> {
    let answer = conn
        .request(INITIALIZE, native::initialize())
        .await
        .map_err(|e| Unreached::Lost(api_error(INITIALIZE, e)))?;
    native::check_initialized(&answer, PEER).map_err(Unreached::Refused)?;
    let info: HostInfo = call(conn, INFO, Map::new())
        .await
        .map_err(Unreached::Lost)?;
    if info.message_format > LOG_FORMAT_VERSION {
        let found = info.message_format;
        let theirs = match info.version.as_str() {
            "" => String::new(),
            version => format!(" (maki {version})"),
        };
        let message = format!(
            "{PEER}{theirs} {NEWER_MESSAGES} ({found}), this maki {VERSION} reads up to {LOG_FORMAT_VERSION}, {UPGRADE}"
        );
        return Err(Unreached::Refused(ApiError::Incompatible { message }));
    }
    Ok(info)
}

impl RemoteHost {
    /// `feed_capacity` is how many live events a caller may leave unread on
    /// one stream before the stream is let go, like
    /// `HostSettings::feed_capacity` on the host.
    ///
    /// A lost host is dialed for as long as it keeps the subscriptions, and
    /// then every call fails. One that refuses this client is given up on at
    /// once.
    pub async fn connect(dialer: Arc<dyn Dialer>, feed_capacity: usize) -> Result<Self, ApiError> {
        Self::dial(dialer, feed_capacity, Patience::RebindGrace).await
    }

    /// Like [`RemoteHost::connect`], for a client that goes on without its
    /// host: a lost one is dialed until this is dropped. Once the host no
    /// longer keeps the subscriptions every stream ends, and a call, like the
    /// next subscribe, waits until the host is back. Only one that refuses
    /// this client is given up on.
    pub async fn connect_to_stay(
        dialer: Arc<dyn Dialer>,
        feed_capacity: usize,
    ) -> Result<Self, ApiError> {
        Self::dial(dialer, feed_capacity, Patience::Forever).await
    }

    async fn dial(
        dialer: Arc<dyn Dialer>,
        feed_capacity: usize,
        patience: Patience,
    ) -> Result<Self, ApiError> {
        let shared = Shared::new(feed_capacity);
        let conn = shared.handshake(&*dialer, None).await?;
        shared.set_link(Link::Up(conn.clone()));
        let redial = tokio::spawn(redial(Arc::clone(&shared), dialer, patience, conn));
        Ok(Self {
            shared,
            redial: Some(AbortOnDropHandle::new(redial)),
        })
    }

    /// Changes as the host is lost and reached again. `Gone` comes last, also
    /// once this is dropped.
    pub fn link(&self) -> watch::Receiver<LinkState> {
        self.shared.state.subscribe()
    }

    /// A host on one connection that is never dialed again, like a worker
    /// the daemon spawned. `name` names it in every error, and `exit` says
    /// why it went away. From then on every call fails with that, and every
    /// stream ends without `SessionEnded`. A handshake that outlasts
    /// `handshake` fails.
    #[cfg(unix)]
    pub(crate) async fn single(
        name: String,
        reader: DialedReader,
        writer: DialedWriter,
        exit: impl Future<Output = String> + Send + 'static,
        handshake: Duration,
        feed_capacity: usize,
    ) -> Result<Self, ApiError> {
        let shared = Shared::new(feed_capacity);
        let demux = Demux {
            shared: Arc::downgrade(&shared),
            single: true,
        };
        let conn = Connection::with_exit(name, reader, writer, exit, |_| demux);
        let introduced = timeout(handshake, introduce(&conn))
            .await
            .unwrap_or_else(|_| Err(Unreached::Lost(timed_out())));
        match introduced {
            Ok(info) => *lock(&shared.info) = info,
            Err(e) => {
                conn.close();
                return Err(e.into());
            }
        }
        // A connection that closed meanwhile already left the link gone.
        shared.set_link(Link::Up(conn));
        Ok(Self {
            shared,
            redial: None,
        })
    }

    #[cfg(unix)]
    pub(crate) fn is_gone(&self) -> bool {
        matches!(*self.shared.link.borrow(), Link::Gone(_))
    }

    /// Resolves once the host is out of reach for good.
    #[cfg(any(unix, test))]
    pub(crate) async fn gone(&self) {
        self.shared.given_up().await;
    }

    /// Ends the connection's output, which a worker reads as the end of its
    /// input and winds down on.
    pub(crate) fn hang_up(&self) {
        self.shared.link.borrow().hang_up();
    }

    /// For a host that was killed: ends the connection without waiting for the end
    /// of its output, which a process it left behind may hold open.
    #[cfg(unix)]
    pub(crate) fn give_up(&self) {
        if let Some(conn) = self.shared.link.borrow().connected() {
            conn.give_up();
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<T, ApiError> {
        let conn = self.shared.connection().await?;
        call(&conn, method, params).await
    }
}

/// The connection's reader holds a handle to it, so it only ends once this
/// side closes it.
impl Drop for RemoteHost {
    fn drop(&mut self) {
        if self.redial.is_some() {
            self.shared.set_link(Link::Gone(transport(HOST_GONE)));
        } else {
            self.hang_up();
        }
    }
}

#[async_trait]
impl SessionApi for RemoteHost {
    /// A new session always goes under an id proposed here, so an open
    /// whose answer was lost with its connection can be sent again as is.
    /// If the first one made the session, the host answers `SessionExists`
    /// and a resume of that id returns it.
    async fn open(&self, mut req: OpenSession) -> Result<SessionInfo, ApiError> {
        let OpenSession::New { id, policy, .. } = &mut req else {
            return self.call(OPEN, req).await;
        };
        let made = OpenSession::Resume {
            id: id
                .get_or_insert_with(|| SessionId(MakiId::generate().to_string()))
                .clone(),
            cwd: None,
            policy: policy.clone(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let mut maybe_made = false;
        loop {
            let conn = self.shared.connection().await?;
            match call(&conn, OPEN, &req).await {
                Err(ApiError::Transport { .. }) if conn.is_closed() => maybe_made = true,
                Err(ApiError::Rejected {
                    code: RejectCode::SessionExists,
                    ..
                }) if maybe_made => return call(&conn, OPEN, made).await,
                opened => return opened,
            }
        }
    }

    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        let Listed { sessions } = self.call(LIST, filter).await?;
        Ok(sessions)
    }

    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        let sent = SendParams {
            subscription: sub.clone(),
            key,
            command: cmd,
        };
        self.shared.asked(&sent);
        let acked = self.call(SEND, &sent).await;
        self.shared.answered(&sent, &acked);
        acked
    }

    /// The stream is registered before the request goes out, so the events
    /// that beat the answer already have a home.
    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        let conn = self.shared.connection().await?;
        let (tag, events) = self.shared.open_feed(&req);
        let subscribe = Subscribe {
            stream: tag,
            request: req,
        };
        let subscribed: Subscribed = call(&conn, SUBSCRIBE, subscribe).await?;
        self.shared.joined(tag, &subscribed);
        let Subscribed { id, epoch } = subscribed;
        Ok(Subscription {
            id,
            epoch,
            events: Box::pin(events),
        })
    }

    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        let detach = Detach {
            subscription: sub.clone(),
        };
        self.call::<Done>(DETACH, detach).await.map(drop)
    }

    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        self.call(CLOSE, Session { session: id }).await
    }

    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        self.call::<Done>(DELETE, Session { session: id })
            .await
            .map(drop)
    }

    fn info(&self) -> HostInfo {
        lock(&self.shared.info).clone()
    }

    /// Where the user sits is for the host's transport to say (decision 9),
    /// so `site` goes no further.
    async fn login(&self, req: LoginRequest, _site: LoginSite) -> Result<LoginFlow, ApiError> {
        let conn = self.shared.connection().await?;
        let Login { login, page } = call::<Login>(&conn, LOGIN, req).await?;
        let waiting = serde_json::to_value(LoginId { login }).map_err(|e| internal(&e))?;
        let done = conn.request(LOGIN_DONE, waiting);
        let (paste, mut pastes) = paste_channel::<String>();
        tokio::spawn(async move {
            while let Some(text) = pastes.next().await {
                match serde_json::to_value(Paste { login, text }) {
                    Ok(params) => conn.notify(LOGIN_PASTE, params),
                    Err(e) => warn!(error = %e, "could not encode a paste"),
                }
            }
        });
        Ok(LoginFlow {
            page,
            paste,
            done: Box::pin(
                async move { done.await.map(drop).map_err(|e| api_error(LOGIN_DONE, e)) },
            ),
        })
    }

    async fn logout(&self, provider: &str) -> Result<(), ApiError> {
        let logout = Logout {
            provider: provider.to_owned(),
        };
        self.call::<Done>(LOGOUT, logout).await.map(drop)
    }
}

async fn call<T: DeserializeOwned>(
    conn: &Connection,
    method: &str,
    params: impl Serialize,
) -> Result<T, ApiError> {
    read(method, request(conn, method, params)?.await)
}

/// Sent before this returns. The future only waits for the answer.
pub(crate) fn request(
    conn: &Connection,
    method: &str,
    params: impl Serialize,
) -> Result<ResponseFuture, ApiError> {
    let params = serde_json::to_value(params).map_err(|e| internal(&e))?;
    Ok(conn.request(method, params))
}

pub(crate) fn read<T: DeserializeOwned>(
    method: &str,
    answer: Result<Value, RpcError>,
) -> Result<T, ApiError> {
    let answer = answer.map_err(|e| api_error(method, e))?;
    serde_json::from_value(answer).map_err(|e| transport(&format!("{UNREADABLE} to {method}: {e}")))
}

pub(crate) fn transport(message: &str) -> ApiError {
    ApiError::Transport {
        message: message.to_owned(),
    }
}

fn timed_out() -> ApiError {
    transport(&format!("{PEER} {TIMED_OUT}"))
}

pub(crate) fn internal(error: &serde_json::Error) -> ApiError {
    ApiError::Internal {
        message: error.to_string(),
    }
}

/// One connection's handler: hands each event to its stream.
struct Demux {
    shared: Weak<Shared>,
    /// The host's only connection, so losing it loses the host.
    single: bool,
}

impl Handler for Demux {
    fn notification(&self, notification: Notification) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let Notification { method, params } = notification;
        match method.as_str() {
            EVENT => shared.event(params),
            END => match serde_json::from_value::<Tagged>(params) {
                Ok(Tagged { stream }) => shared.with_feed(stream, Feed::end),
                Err(e) => warn!(error = %e, "unreadable stream end"),
            },
            _ => debug!(method = %method, "unknown notification"),
        }
    }

    fn closed(&self, error: &RpcError) {
        if self.single
            && let Some(shared) = self.shared.upgrade()
        {
            shared.gone(error);
        }
    }
}

struct FeedStream {
    received: UnboundedReceiver<Item>,
    unread: Arc<Unread>,
    _guard: FeedGuard,
}

impl Stream for FeedStream {
    type Item = Sequenced;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Sequenced>> {
        let this = self.get_mut();
        this.received.poll_recv(cx).map(|item| {
            item.map(|Item { event, tally }| {
                if let Some(counter) = tally.counter(&this.unread) {
                    counter.fetch_sub(1, Ordering::AcqRel);
                }
                event
            })
        })
    }
}

/// Dropping a stream lets it go on the host too, which keeps its
/// subscription rebindable. It also cancels a rebind in flight, which
/// waits on `received` closing.
struct FeedGuard {
    shared: Weak<Shared>,
    tag: StreamTag,
}

impl Drop for FeedGuard {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.release(self.tag);
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use futures::future::join;
    use maki_protocol::{AskKinds, Attendance, ClientInfo, ClientKind, UiSupport};
    use maki_server::testing::scripted_host;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex, split};

    use super::*;
    use crate::connection::METHOD;
    use crate::testing::{NO_LATENCY, PIPE_CAPACITY, Pipes, RawPeer, connect, pipe};

    const HANDED_OUT: &str = "a call got a connection that closed";
    const NOT_HANDED: &str = "a call never got the new connection";
    const NOT_CONNECTED: &str = "the host is reached";
    const GAVE_UP_EARLY: &str = "gave up while the host still kept the subscriptions";
    const NEVER_GAVE_UP: &str = "kept dialing once the host let the subscriptions go";
    const QUIET_KEPT: &str = "a link whose host stopped answering was kept";
    const SLOW_DROPPED: &str = "a slow link that still moved bytes was given up";
    const OUTLIVED: &str = "a connection outlived the client it was made for";
    const NOT_SLOW: &str = "the transfer must outlast several probes";
    const UPLOAD: &str = "test/upload";
    const TEXT: &str = "text";
    const PAD: &str = "x";
    /// What the slow link moves each [`SLOW_TICK`], far less than the test
    /// sends over it.
    const SLOW_CHUNK: usize = 1024;
    const SLOW_TICK: Duration = Duration::from_secs(1);
    const SLOW_PAYLOAD: usize = 64 * SLOW_CHUNK;
    const FEED_CAPACITY: usize = 64;
    const PROBE: Duration = Duration::from_secs(10);
    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CLIENT: &str = "remote-host-test";
    const DRAFT: &str = "typed";
    const KEPT_TOO_LONG: &str = "a catch-up past the limit kept its stream";
    const LET_GO_EARLY: &str = "a catch-up within the limit lost its stream";

    /// A feed whose catch-up is still under way, the first one or a
    /// rebind's.
    fn catching_up(rebinding: bool) -> (Feed, UnboundedReceiver<Item>) {
        let (items, received) = unbounded_channel();
        let request = SubscribeRequest {
            session: SessionId(SESSION.into()),
            subscriber: Subscriber {
                attendance: Attendance::Interactive,
                asks: AskKinds::default(),
                ui: UiSupport::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: VERSION.into(),
                    kind: ClientKind::Tui,
                },
            },
            resume: None,
            rebind: None,
        };
        let feed = Feed {
            items,
            unread: Arc::default(),
            request,
            asked: None,
            joined: None,
            resume: rebinding.then_some(Seq(0)),
            rejoining: rebinding.then(Rejoining::default),
            caught: 0,
        };
        (feed, received)
    }

    /// A host that never ends its catch-up would fill this process, so the
    /// stream goes once the catch-up outgrows what a host's log keeps.
    #[test_case(false ; "first_catch_up")]
    #[test_case(true ; "rebind_catch_up")]
    fn a_catch_up_past_the_host_log_lets_the_stream_go(rebinding: bool) {
        let (mut feed, _received) = catching_up(rebinding);
        let draft = |seq| Sequenced {
            seq: Seq(seq),
            origin: None,
            by: None,
            event: SessionEvent::Draft {
                text: DRAFT.into(),
                writers: None,
            },
        };

        for seq in 1..=CATCH_UP_LIMIT as u64 {
            let fate = feed.take(draft(seq), FEED_CAPACITY);
            assert!(matches!(fate, Fate::Keep), "{LET_GO_EARLY}");
        }
        let past = feed.take(draft(CATCH_UP_LIMIT as u64 + 1), FEED_CAPACITY);

        assert!(matches!(past, Fate::Release), "{KEPT_TOO_LONG}");
    }

    fn idle(_: &Connection) -> Demux {
        Demux {
            shared: Weak::new(),
            single: false,
        }
    }

    /// The redial has not seen the close yet, so the link still names the
    /// closed connection. A call waits for the next one instead.
    #[tokio::test]
    async fn a_closed_connection_is_never_handed_to_a_call() {
        let (closed, peer) = connect(idle);
        drop(peer);
        closed.closed().await;
        let shared = Shared::new(0);
        shared.set_link(Link::Up(closed));
        let mut waiting = Box::pin(shared.connection());
        assert!(waiting.as_mut().now_or_never().is_none(), "{HANDED_OUT}");

        let (next, _peer) = connect(idle);
        shared.set_link(Link::Up(next));
        let handed = waiting.await.expect(NOT_HANDED);
        assert!(!handed.is_closed(), "{HANDED_OUT}");
    }

    /// The redial may reach the host just as the client goes, and then nobody
    /// else is left to close what it reached.
    #[tokio::test(start_paused = true)]
    async fn a_host_reached_as_the_client_goes_is_hung_up_on() {
        let shared = Shared::new(0);
        let (reached, mut peer) = connect(idle);
        shared.set_link(Link::Rejoining(reached));

        shared.set_link(Link::Gone(transport(HOST_GONE)));

        let ended = timeout(PROBE, peer.ended()).await;
        assert_eq!(ended, Ok(true), "{OUTLIVED}");
    }

    /// The peer neither answers nor ends its output, as over a stalled ssh,
    /// which may also freeze halfway through an upload.
    #[test_case(0 ; "idle")]
    #[test_case(2 * PIPE_CAPACITY ; "mid_upload")]
    #[tokio::test(start_paused = true)]
    async fn a_frozen_link_is_given_up(uploading: usize) {
        let (conn, _silent) = connect(idle);
        conn.notify(UPLOAD, padded(uploading));

        let watched = timeout(PROBE * 3, watch(&conn, Some(PROBE))).await;

        assert!(watched.is_ok() && conn.is_closed(), "{QUIET_KEPT}");
    }

    fn padded(len: usize) -> Value {
        json!({ TEXT: PAD.repeat(len) })
    }

    async fn trickle(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin) {
        let mut chunk = vec![0; SLOW_CHUNK];
        while let Ok(len @ 1..) = from.read(&mut chunk).await {
            sleep(SLOW_TICK).await;
            if to.write_all(&chunk[..len]).await.is_err() {
                return;
            }
        }
    }

    /// Answers in order, so a probe waits behind the upload before it.
    async fn answer_in_order(mut peer: RawPeer, answered: usize) {
        loop {
            let asked = peer.recv().await;
            let result = match asked[METHOD] == INFO {
                true => serde_json::to_value(HostInfo::default()).unwrap(),
                false => padded(answered),
            };
            peer.answer(&asked, result).await;
        }
    }

    /// One line takes many probe intervals to cross, and the probe or its
    /// answer waits behind it.
    #[test_case(SLOW_PAYLOAD, 0 ; "upload")]
    #[test_case(0, SLOW_PAYLOAD ; "download")]
    #[tokio::test(start_paused = true)]
    async fn a_slow_link_is_kept(uploaded: usize, answered: usize) {
        let (ours, near) = duplex(SLOW_CHUNK);
        let (reader, writer) = split(ours);
        let (near_reader, near_writer) = split(near);
        let (far_reader, far_writer, peer) = pipe();
        let conn = Connection::new(PEER, reader, writer, idle);
        let link = join(
            trickle(near_reader, far_writer),
            trickle(far_reader, near_writer),
        );
        let started = Instant::now();

        let answer = tokio::select! {
            answer = conn.request(UPLOAD, padded(uploaded)) => answer,
            () = watch(&conn, Some(PROBE)) => panic!("{SLOW_DROPPED}"),
            _ = link => panic!("{SLOW_DROPPED}"),
            () = answer_in_order(peer, answered) => panic!("{SLOW_DROPPED}"),
        };

        assert_eq!(answer, Ok(padded(answered)), "{SLOW_DROPPED}");
        assert!(started.elapsed() > PROBE * 3, "{NOT_SLOW}");
    }

    /// A host keeps a dropped subscription for its rebind grace, so the
    /// redial lasts that long, and no longer.
    #[tokio::test(start_paused = true)]
    async fn a_lost_host_is_dialed_until_its_rebind_grace_runs_out() {
        let cwd = TempDir::new().unwrap();
        let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
        let pipes = Pipes::new(host, cwd.path(), NO_LATENCY);
        let remote = RemoteHost::connect(pipes.clone(), FEED_CAPACITY)
            .await
            .expect(NOT_CONNECTED);

        pipes.unplug(io::ErrorKind::ConnectionRefused);

        let grace = HostSettings::default().rebind_grace;
        let early = timeout(grace - RECONNECT_MAX, remote.gone()).await;
        assert!(early.is_err(), "{GAVE_UP_EARLY}");
        let late = timeout(RECONNECT_MAX * 3, remote.gone()).await;
        assert!(late.is_ok(), "{NEVER_GAVE_UP}");
    }
}
