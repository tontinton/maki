//! [`SessionApi`] on a host in another process, through its native wire
//! (decision 26). Each call is its `maki/*` method, and each `maki/event`
//! goes to the stream it names. Nothing is mapped. A lost connection ends
//! every stream, and its caller subscribes again from where it left off.

use std::collections::HashMap;
use std::io;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::Stream;
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, FileSearch, FoundFiles, HostInfo, ListFilter,
    OpenSession, RejectCode, Sequenced, SessionApi, SessionEvent, SessionId, SessionInfo,
    SessionSummary, SessionTotals, StartConfig, SubscribeRequest, Subscription, SubscriptionId,
};
use maki_providers::LOG_FORMAT_VERSION;
use maki_storage::id::MakiId;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout_at};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::connection::{Connection, Handler, Notification, ResponseFuture, RpcError, lock};
use crate::front::INITIALIZE;
use crate::native::{
    self, CLOSE, DELETE, DETACH, DROP, Detach, Done, END, EVENT, Event, FILES, INFO, LIST, Listed,
    OPEN, SEND, SUBSCRIBE, SendParams, Session, StreamTag, Subscribe, Subscribed, Tagged, UPGRADE,
    api_error,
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
const UNREADABLE: &str = "unreadable answer";
pub(crate) const HOST_GONE: &str = "the connection to the host is gone";
pub(crate) const TIMED_OUT: &str = "did not answer in time";
pub(crate) const NEWER_MESSAGES: &str = "writes messages in a newer format";

pub type DialedReader = Box<dyn AsyncRead + Send + Unpin>;
pub type DialedWriter = Box<dyn AsyncWrite + Send + Unpin>;

/// Opens a byte stream to a host that serves the native wire, like a socket
/// or the pipes of an ssh: once to connect, and for a client that stays again
/// after each lost connection.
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
    _link: AbortOnDropHandle<()>,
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
    Down,
    Gone(ApiError),
}

#[derive(Default)]
struct Feeds {
    last_tag: StreamTag,
    open: HashMap<StreamTag, Feed>,
}

/// One stream, as its caller reads it.
struct Feed {
    items: UnboundedSender<Item>,
    /// How many live events the caller has yet to read, so one that never reads is let go
    /// before it buffers without bound.
    unread: Arc<AtomicUsize>,
    /// Set once the host answered the subscribe.
    subscription: Option<SubscriptionId>,
    /// The catch-up came through.
    is_live: bool,
}

struct Item {
    event: Sequenced,
    is_live: bool,
}

impl Feed {
    /// `false` lets the stream go. A catch-up counts against no capacity, as
    /// the host's does not: it came in one burst, so the caller could not have
    /// read it yet. `SessionEnded` always gets through, so a caller still
    /// attached at the end reads it (decision 21).
    fn take(&mut self, event: Sequenced, capacity: usize) -> bool {
        let is_live = self.is_live;
        if is_live {
            let is_last = matches!(event.event, SessionEvent::SessionEnded { .. });
            if !is_last && self.unread.load(Ordering::Acquire) >= capacity {
                return false;
            }
            self.unread.fetch_add(1, Ordering::AcqRel);
        }
        self.is_live |= matches!(event.event, SessionEvent::ReplayComplete);
        self.items.send(Item { event, is_live }).is_ok()
    }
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
                    (Link::Down, LinkState::Down { .. }) => return false,
                    (Link::Down, _) => LinkState::Down {
                        since: Instant::now(),
                        why: None,
                    },
                };
                *state = shown;
                true
            });
            if let (Link::Gone(_), Link::Up(conn)) = (&next, &*link) {
                conn.close();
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

    /// Resolves once the host is out of reach for good, with why.
    pub(crate) async fn given_up(&self) -> ApiError {
        let mut link = self.link.subscribe();
        let gone = link.wait_for(|link| matches!(link, Link::Gone(_))).await;
        match gone.as_deref() {
            Ok(Link::Gone(error)) => error.clone(),
            _ => transport(HOST_GONE),
        }
    }

    /// Never one that closed already: the redial is about to replace it.
    pub(crate) async fn connection(&self) -> Result<Connection, ApiError> {
        let mut link = self.link.subscribe();
        loop {
            match &*link.borrow_and_update() {
                Link::Up(conn) if !conn.is_closed() => return Ok(conn.clone()),
                Link::Gone(error) => return Err(error.clone()),
                Link::Up(_) | Link::Down => {}
            }
            if link.changed().await.is_err() {
                return Err(transport(HOST_GONE));
            }
        }
    }

    async fn handshake(self: &Arc<Self>, dialer: &dyn Dialer) -> Result<Connection, Unreached> {
        let deadline = Instant::now() + dialer.handshake_timeout();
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
        };
        let conn = Connection::new(PEER, reader, writer, |_| demux);
        let mut untried = Untried(Some(conn.clone()));
        *lock(&self.info) = timeout_at(deadline, introduce(&conn))
            .await
            .unwrap_or_else(|_| Err(Unreached::Lost(timed_out())))?;
        untried.0 = None;
        Ok(conn)
    }

    fn open_feed(self: &Arc<Self>) -> (StreamTag, FeedStream) {
        let (items, received) = unbounded_channel();
        let unread = Arc::<AtomicUsize>::default();
        let mut feeds = lock(&self.feeds);
        feeds.last_tag += 1;
        let tag = feeds.last_tag;
        let feed = Feed {
            items,
            unread: Arc::clone(&unread),
            subscription: None,
            is_live: false,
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

    fn joined(&self, tag: StreamTag, subscription: &SubscriptionId) {
        if let Some(feed) = lock(&self.feeds).open.get_mut(&tag) {
            feed.subscription = Some(subscription.clone());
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
        let is_taken = match serde_json::from_value::<Sequenced>(sequenced) {
            Ok(sequenced) => {
                let mut feeds = lock(&self.feeds);
                let Some(feed) = feeds.open.get_mut(&stream) else {
                    return;
                };
                feed.take(sequenced, self.feed_capacity)
            }
            Err(e) => {
                warn!(stream, error = %e, "unreadable event");
                false
            }
        };
        if !is_taken {
            self.release(stream);
        }
    }

    /// The host ended the stream.
    fn end(&self, tag: StreamTag) {
        lock(&self.feeds).open.remove(&tag);
    }

    fn end_streams(&self) {
        lock(&self.feeds).open.clear();
    }

    /// This side lets the stream go, and tells the host.
    fn release(&self, tag: StreamTag) {
        if lock(&self.feeds).open.remove(&tag).is_some() {
            self.tell(DROP, Tagged { stream: tag });
        }
    }

    /// Where a command of `subscription` goes out now, and the stream its
    /// events come on. `None` while calls would wait, and once that stream
    /// ended, which the caller answers with a new subscription.
    pub(crate) fn live(&self, subscription: &SubscriptionId) -> Option<(Connection, StreamTag)> {
        let conn = match &*self.link.borrow() {
            Link::Up(conn) if !conn.is_closed() => conn.clone(),
            _ => return None,
        };
        let feeds = lock(&self.feeds);
        let read = feeds.open.iter();
        let read = read.filter(|(_, feed)| feed.subscription.as_ref() == Some(subscription));
        let stream = read.map(|(stream, _)| *stream).max()?;
        Some((conn, stream))
    }

    /// Nothing to tell while dialing again: the lost connection dropped
    /// every stream.
    fn tell(&self, method: &str, params: impl Serialize) {
        let link = self.link.borrow();
        let Link::Up(conn) = &*link else {
            return;
        };
        match serde_json::to_value(params) {
            Ok(params) => conn.notify(method, params),
            Err(e) => warn!(method, error = %e, "could not encode a notification"),
        }
    }
}

/// Ends the streams once `conn` is lost. A client that `stays` then dials again each time, until
/// the host refuses the native wire. For any other the host is gone.
async fn keep_link(
    shared: Arc<Shared>,
    dialer: Arc<dyn Dialer>,
    stays: bool,
    mut conn: Connection,
) {
    let mut backoff = Backoff::default();
    loop {
        let connected = Instant::now();
        watch(&conn, dialer.probe_interval()).await;
        shared.set_link(match stays {
            true => Link::Down,
            false => Link::Gone(transport(HOST_GONE)),
        });
        shared.end_streams();
        if !stays {
            return;
        }
        // A host that lets each link go at once would else be dialed without
        // a pause, for as long as this one stays.
        if connected.elapsed() >= RECONNECT_MAX {
            backoff = Backoff::default();
        }
        conn = match reconnect(&shared, &*dialer, &mut backoff).await {
            Ok(conn) => conn,
            Err(e) => {
                warn!(error = %e, "gave up on the host");
                shared.set_link(Link::Gone(e));
                return;
            }
        };
        // Dropped meanwhile, and nobody is left to close this one.
        if !shared.set_link(Link::Up(conn.clone())) {
            conn.give_up();
            return;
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

/// Dials until a host answers or refuses.
async fn reconnect(
    shared: &Arc<Shared>,
    dialer: &dyn Dialer,
    backoff: &mut Backoff,
) -> Result<Connection, ApiError> {
    let mut attempt = 1;
    loop {
        backoff.wait().await;
        match shared.handshake(dialer).await {
            Ok(conn) => return Ok(conn),
            Err(Unreached::Refused(e)) => return Err(e),
            Err(Unreached::Lost(e)) => {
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
    /// This is one connection. Once it is lost every stream ends and every
    /// call fails.
    pub async fn connect(dialer: Arc<dyn Dialer>, feed_capacity: usize) -> Result<Self, ApiError> {
        Self::dial(dialer, feed_capacity, false).await
    }

    /// Like [`RemoteHost::connect`], for a client that goes on without its
    /// host: a lost one is dialed until this is dropped. The streams end all
    /// the same, and a call, like the next subscribe, waits until the host is
    /// back. Only one that refuses this client is given up on.
    pub async fn connect_to_stay(
        dialer: Arc<dyn Dialer>,
        feed_capacity: usize,
    ) -> Result<Self, ApiError> {
        Self::dial(dialer, feed_capacity, true).await
    }

    async fn dial(
        dialer: Arc<dyn Dialer>,
        feed_capacity: usize,
        stays: bool,
    ) -> Result<Self, ApiError> {
        let shared = Shared::new(feed_capacity);
        let conn = shared.handshake(&*dialer).await?;
        shared.set_link(Link::Up(conn.clone()));
        let link = tokio::spawn(keep_link(Arc::clone(&shared), dialer, stays, conn));
        Ok(Self {
            shared,
            _link: AbortOnDropHandle::new(link),
        })
    }

    /// Changes as the host is lost and reached again. `Gone` comes last, also
    /// once this is dropped.
    pub fn link(&self) -> watch::Receiver<LinkState> {
        self.shared.state.subscribe()
    }

    /// Whether it is out of reach for good, so every call fails.
    pub(crate) fn is_gone(&self) -> bool {
        matches!(*self.shared.link.borrow(), Link::Gone(_))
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
        self.shared.set_link(Link::Gone(transport(HOST_GONE)));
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
        self.call(SEND, sent).await
    }

    /// The stream is registered before the request goes out, so the events
    /// that beat the answer already have a home.
    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        let conn = self.shared.connection().await?;
        let (tag, events) = self.shared.open_feed();
        let subscribe = Subscribe {
            stream: tag,
            request: req,
        };
        let Subscribed { id, epoch, resumed } = call(&conn, SUBSCRIBE, subscribe).await?;
        self.shared.joined(tag, &id);
        Ok(Subscription {
            id,
            epoch,
            resumed,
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

    async fn files(&self, search: FileSearch) -> Result<FoundFiles, ApiError> {
        self.call(FILES, search).await
    }

    fn info(&self) -> HostInfo {
        lock(&self.shared.info).clone()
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
                Ok(Tagged { stream }) => shared.end(stream),
                Err(e) => warn!(error = %e, "unreadable stream end"),
            },
            _ => debug!(method = %method, "unknown notification"),
        }
    }
}

struct FeedStream {
    received: UnboundedReceiver<Item>,
    unread: Arc<AtomicUsize>,
    _guard: FeedGuard,
}

impl Stream for FeedStream {
    type Item = Sequenced;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Sequenced>> {
        let this = self.get_mut();
        this.received.poll_recv(cx).map(|item| {
            item.map(|Item { event, is_live }| {
                if is_live {
                    this.unread.fetch_sub(1, Ordering::AcqRel);
                }
                event
            })
        })
    }
}

/// Dropping a stream lets it go on the host too, which keeps its
/// subscription rebindable.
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
    use serde_json::json;
    use test_case::test_case;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex, split};
    use tokio::time::timeout;

    use super::*;
    use crate::connection::METHOD;
    use crate::testing::{PIPE_CAPACITY, RawPeer, connect, pipe};

    const HANDED_OUT: &str = "a call got a connection that closed";
    const NOT_HANDED: &str = "a call never got the new connection";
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
    const PROBE: Duration = Duration::from_secs(10);

    fn idle(_: &Connection) -> Demux {
        Demux {
            shared: Weak::new(),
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
        shared.set_link(Link::Up(reached));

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
}
