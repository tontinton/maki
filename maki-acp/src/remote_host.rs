//! [`SessionApi`] on a host in another process, through its native wire
//! (decision 26). Each call is its `maki/*` method, and each `maki/event`
//! goes to the stream it names. Nothing is mapped. A lost connection ends
//! every stream, and its caller subscribes again from where it left off.

use std::collections::HashMap;
use std::fmt::Display;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::Stream;
#[cfg(unix)]
use maki_protocol::Stays;
use maki_protocol::{
    ApiError, Bytes, Command, CommandAck, CommandKey, FileSearch, FoundFiles, HostInfo, HostLink,
    LinkState, ListFilter, OpenSession, OpenTerminal, RejectCode, Sequenced, SessionApi, SessionId,
    SessionInfo, SessionSummary, SessionTotals, StartConfig, SubscribeRequest, Subscription,
    SubscriptionId, Terminal, TrustGrant,
};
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

use crate::connection::{
    Connection, Handler, Notification, PARSE_ERROR, Request, ResponseFuture, RpcError, lock,
};
#[cfg(unix)]
use crate::daemon::{STATUS, Status, Wants};
use crate::front::INITIALIZE;
use crate::native::terminal::{Inlet, Opening, follow};
use crate::native::{
    self, API_ERROR, CLOSE, DELETE, DETACH, DROP, Detach, Done, END, EVENT, Event, FILES, INFO,
    LIST, Listed, OPEN, SEND, SUBSCRIBE, SendParams, Session, StreamTag, Subscribe, Subscribed,
    TERMINAL_OUTPUT, TRUST, Tagged, api_error,
};

pub(crate) const PEER: &str = "the maki host";
/// The first redial is at once, the next after this, doubling up to
/// [`RECONNECT_MAX`].
const RECONNECT_FIRST: Duration = Duration::from_millis(100);
/// Short enough that a laptop that woke up is back soon after its network.
const RECONNECT_MAX: Duration = Duration::from_secs(5);
/// For the dial, `initialize` and `maki/info` together, unless the
/// [`Dialer`] sets its own.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes a second that a link has to carry upwards at least. An upload over a
/// slower one is taken for dead and sent again. A lower floor would let a dead
/// link look alive for longer after an upload.
const UPLOAD_FLOOR: u64 = 10_000;
/// A host that just started can turn a few dials away. This many in a row are no bad luck, and a
/// machine may ban who goes on knocking.
pub const FAILED_MAX: u32 = 5;
/// The first redials are within a second or two, and an update or a full machine keeps a host from
/// its start for longer.
pub const FAILED_FOR: Duration = Duration::from_secs(30);
const UNREADABLE: &str = "unreadable answer";
pub(crate) const UNREADABLE_LINE: &str = "said something this maki cannot read";
pub(crate) const HOST_GONE: &str = "the connection to the host is gone";
pub(crate) const TIMED_OUT: &str = "did not answer in time";
const UPDATE_THE_OLDER: &str = "Update the older of the two";

pub type DialedReader = Box<dyn AsyncRead + Send + Unpin>;
pub type DialedWriter = Box<dyn AsyncWrite + Send + Unpin>;
pub type Dialed = (DialedReader, DialedWriter);

/// Why there is no connection to a host, and so what comes next.
#[derive(Debug, Clone, PartialEq)]
pub enum Unreached {
    /// The link is lost or the machine is away, which may pass. The host is dialed for as long
    /// as the client is there.
    Lost(ApiError),
    /// The machine is there and the host did not come up. [`FAILED_MAX`] in a row are the end,
    /// though not within [`FAILED_FOR`].
    Failed(ApiError),
    /// No later dial gets in either: a person has to do something first, or the peer is no maki
    /// host or one of another wire.
    Refused(ApiError),
}

/// Lost, until somebody knows better.
impl From<io::Error> for Unreached {
    fn from(error: io::Error) -> Self {
        Self::Lost(no_host(&error))
    }
}

impl From<Unreached> for ApiError {
    fn from(unreached: Unreached) -> Self {
        let (Unreached::Lost(e) | Unreached::Failed(e) | Unreached::Refused(e)) = unreached;
        e
    }
}

pub fn no_host(why: &impl Display) -> ApiError {
    transport(&format!("{PEER}: {why}"))
}

/// Opens a byte stream to a host that serves the native wire, like a socket
/// or the pipes of an ssh: once to connect, and again after each lost connection.
#[async_trait]
pub trait Dialer: Send + Sync + 'static {
    /// The first dial of a client may ask the user, and end an idle host of another wire. A
    /// redial does neither: a screen is drawn by then, and two clients of two makis would end
    /// each other's host in turn, for as long as both run.
    async fn dial(&self, is_redial: bool) -> Result<Dialed, Unreached>;

    /// How long the dial, `initialize` and `maki/info` may take together.
    /// A dial that waits on a person, like an ssh login, needs longer.
    fn handshake_timeout(&self, _is_redial: bool) -> Duration {
        HANDSHAKE_TIMEOUT
    }

    /// How often a link that may go quiet without ending, like ssh, is
    /// probed. A probe unanswered while no byte came for as long gives the
    /// link up and dials again, later if an upload is ahead of the probe.
    /// `None` trusts the transport to end a dead link.
    fn probe_interval(&self) -> Option<Duration> {
        None
    }

    /// What became of the last dial, if its link is lost and the dialer heard more of it than
    /// the connection did. A login that ssh fails at only reads as a lost link there.
    async fn autopsy(&self) -> Option<Unreached> {
        None
    }

    /// What a person can do about a host of another wire, with each command as he types it.
    /// It ends in a sentence without its period.
    fn ways_out(&self) -> String {
        UPDATE_THE_OLDER.to_owned()
    }
}

pub struct RemoteHost {
    pub(crate) shared: Arc<Shared>,
    _link: AbortOnDropHandle<()>,
}

pub(crate) struct Shared {
    link: watch::Sender<Link>,
    /// `link` as a caller sees it, changed with it.
    state: watch::Sender<LinkState>,
    info: Mutex<HostInfo>,
    feeds: Mutex<Feeds>,
    /// What the terminal prints that a caller opened. Without one nothing gets in here.
    printed: Arc<Inlet<Bytes>>,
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

impl Feeds {
    fn next_tag(&mut self) -> StreamTag {
        self.last_tag += 1;
        self.last_tag
    }
}

/// One stream. Its caller hands each event on at once, so it is not bounded.
struct Feed {
    events: UnboundedSender<Sequenced>,
    /// Set once the host answered the subscribe.
    subscription: Option<SubscriptionId>,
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
    fn new() -> Arc<Self> {
        let since = Instant::now();
        Arc::new(Self {
            link: watch::channel(Link::Down).0,
            state: watch::channel(LinkState::Down { since, why: None }).0,
            info: Mutex::default(),
            feeds: Mutex::default(),
            printed: Arc::default(),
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

    /// The one that is up now. Never one that closed already: the redial is about to replace it.
    fn up(&self) -> Result<Connection, ApiError> {
        match &*self.link.borrow() {
            Link::Up(conn) if !conn.is_closed() => Ok(conn.clone()),
            Link::Gone(error) => Err(error.clone()),
            Link::Up(_) | Link::Down => Err(transport(HOST_GONE)),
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

    async fn handshake(
        self: &Arc<Self>,
        dialer: &dyn Dialer,
        is_redial: bool,
    ) -> Result<Connection, Unreached> {
        let deadline = Instant::now() + dialer.handshake_timeout(is_redial);
        let (reader, writer) = timeout_at(deadline, dialer.dial(is_redial))
            .await
            .unwrap_or_else(|_| Err(Unreached::Lost(no_host(&TIMED_OUT))))?;
        let demux = Demux {
            shared: Arc::downgrade(self),
        };
        let conn = Connection::new(PEER, reader, writer, |_| demux);
        let mut untried = Untried(Some(conn.clone()));
        *lock(&self.info) = timeout_at(deadline, introduce(&conn, dialer))
            .await
            .unwrap_or_else(|_| Err(Unreached::Lost(timed_out())))?;
        untried.0 = None;
        Ok(conn)
    }

    fn open_feed(self: &Arc<Self>) -> (StreamTag, FeedStream) {
        let (events, received) = unbounded_channel();
        let mut feeds = lock(&self.feeds);
        let tag = feeds.next_tag();
        let feed = Feed {
            events,
            subscription: None,
        };
        feeds.open.insert(tag, feed);
        let stream = FeedStream {
            received,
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

    fn event(&self, Event { stream, sequenced }: Event<Sequenced>) {
        if let Some(feed) = lock(&self.feeds).open.get(&stream) {
            // A caller that let go of the stream releases it by itself.
            let _ = feed.events.send(sequenced);
        }
    }

    /// Gives the host up over a line this build cannot read, though both speak one wire.
    /// Skipping it would hide a gap, and a new stream or link would only bring it again.
    /// It is no `Incompatible`, as the host is no new process and goes on with its work.
    fn unreadable(&self, error: &impl Display) {
        warn!(%error, "unreadable line of the host");
        let why = format!("{PEER} {UNREADABLE_LINE}: {error}");
        self.set_link(Link::Gone(transport(&why)));
        self.end_streams();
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

/// Ends the streams once `conn` is lost, and dials again each time, until the host refuses the
/// native wire or says what nobody can read.
async fn keep_link(shared: Arc<Shared>, dialer: Arc<dyn Dialer>, mut conn: Connection) {
    let mut backoff = Backoff::default();
    loop {
        let connected = Instant::now();
        watch(&conn, dialer.probe_interval()).await;
        let was_up = shared.set_link(Link::Down);
        shared.end_streams();
        if !was_up {
            return;
        }
        // A host that lets each link go at once would else be dialed without
        // a pause, for as long as this client is there.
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
/// `probe`. `conn` is given up once one is unanswered and no byte came for
/// as long: a link that went quiet with no end of input, like a stalled ssh,
/// never closes.
///
/// The answer may wait behind the host's output, which shows as bytes that
/// come. The probe waits behind what was sent before it, which shows nowhere:
/// ssh takes 2 MiB that the network has yet to carry. So it gets the time that
/// takes at [`UPLOAD_FLOOR`], and a write is no sign of life.
async fn watch(conn: &Connection, probe: Option<Duration>) {
    let Some(every) = probe else {
        return conn.closed().await;
    };
    // What the host read for sure, as it answered a probe behind it.
    let mut arrived = 0;
    loop {
        tokio::select! {
            () = conn.closed() => return,
            () = sleep(every) => {}
        }
        let before = conn.queued();
        let mut answer = conn.request(INFO, Map::new().into());
        let upload = Duration::from_secs((conn.queued() - arrived) / UPLOAD_FLOOR);
        let mut deadline = Instant::now() + every + upload;
        while timeout_at(deadline, &mut answer).await.is_err() {
            let quiet_until = conn.last_heard() + every;
            if quiet_until <= deadline {
                warn!(probe = ?every, "the link went silent, dialing the host again");
                conn.give_up();
                break;
            }
            deadline = quiet_until;
        }
        arrived = before;
    }
}

/// Dials until a host answers, refuses, or failed too often.
async fn reconnect(
    shared: &Arc<Shared>,
    dialer: &dyn Dialer,
    backoff: &mut Backoff,
) -> Result<Connection, ApiError> {
    let mut attempt = 1;
    let mut failed = 0;
    let mut failed_since = Instant::now();
    loop {
        backoff.wait().await;
        let mut unreached = match shared.handshake(dialer, true).await {
            Ok(conn) => return Ok(conn),
            Err(unreached) => unreached,
        };
        if matches!(unreached, Unreached::Lost(_)) {
            unreached = dialer.autopsy().await.unwrap_or(unreached);
        }
        debug!(attempt, ?unreached, "could not reach the host again");
        let is_over = match unreached {
            Unreached::Lost(_) => {
                failed = 0;
                false
            }
            Unreached::Failed(_) => {
                if failed == 0 {
                    failed_since = Instant::now();
                }
                failed += 1;
                failed >= FAILED_MAX && failed_since.elapsed() >= FAILED_FOR
            }
            Unreached::Refused(_) => true,
        };
        match ApiError::from(unreached) {
            error if is_over => return Err(error),
            ApiError::Transport { message } => shared.dial_failed(message),
            error => shared.dial_failed(error.to_string()),
        }
        attempt += 1;
    }
}

/// Makes sure the peer speaks the wire of this build, and learns who it is.
async fn introduce(conn: &Connection, dialer: &dyn Dialer) -> Result<HostInfo, Unreached> {
    let unreached = |error| match error {
        ApiError::Transport { .. } => Unreached::Lost(error),
        // It answered, and says the same to every other dial.
        _ => Unreached::Refused(error),
    };
    let asked = conn.request(INITIALIZE, native::initialize()).await;
    let answer = asked.map_err(|e| unreached(api_error(INITIALIZE, e)))?;
    native::check_initialized(&answer, PEER, &dialer.ways_out()).map_err(Unreached::Refused)?;
    call(conn, INFO, Map::new()).await.map_err(unreached)
}

impl RemoteHost {
    /// For a client that goes on without its host: a lost one is dialed until
    /// this is dropped. Every stream ends with its connection, and a call,
    /// like the next subscribe, waits until the host is back. Only a `send`
    /// does not, as what it belongs to is lost by then. Only a host that
    /// refuses this client is given up on.
    pub async fn connect_to_stay(dialer: Arc<dyn Dialer>) -> Result<Self, ApiError> {
        let shared = Shared::new();
        let conn = shared.handshake(&*dialer, false).await?;
        shared.set_link(Link::Up(conn.clone()));
        let link = tokio::spawn(keep_link(Arc::clone(&shared), dialer, conn));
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

    /// The full path of the folder the host works in, which the client may only know from
    /// the home there.
    #[cfg(unix)]
    pub async fn folder(&self) -> Result<PathBuf, ApiError> {
        let status: Status = self.call(STATUS, Wants::Status).await?;
        Ok(status.folder)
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

impl HostLink for RemoteHost {
    fn state(&self) -> watch::Receiver<LinkState> {
        self.link()
    }

    fn stream(&self, subscription: &SubscriptionId) -> Option<StreamTag> {
        self.shared.up().ok()?;
        let feeds = lock(&self.shared.feeds);
        let read = feeds.open.iter();
        let read = read.filter(|(_, feed)| feed.subscription.as_ref() == Some(subscription));
        read.map(|(stream, _)| *stream).max()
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

    /// On its way before this waits for anything, or never: one that waited for the next link
    /// would act ahead of what its caller sends again there, or of what he said since.
    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        let conn = self.shared.up()?;
        let sent = SendParams {
            subscription: sub.clone(),
            key,
            command: cmd,
        };
        let answer = request(&conn, SEND, sent)?.await;
        let is_refusal = answer.as_ref().is_err_and(|error| error.code == API_ERROR);
        let is_lost = is_refusal || conn.is_closed();
        read(SEND, answer).map_err(|error| match error {
            // The link is up and would only bring it again, so it is no lost answer.
            ApiError::Transport { message } if !is_lost => ApiError::Internal { message },
            error => error,
        })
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

    async fn trust(&self, id: SessionId) -> Result<TrustGrant, ApiError> {
        call(&self.shared.up()?, TRUST, Session { session: id }).await
    }

    async fn terminal(
        &self,
        sub: &SubscriptionId,
        open: OpenTerminal,
    ) -> Result<Terminal, ApiError> {
        let conn = self.shared.up()?;
        let opening = Opening {
            terminal: lock(&self.shared.feeds).next_tag(),
            subscription: sub.clone(),
            open,
        };
        let (terminal, end) = Terminal::pair();
        let printed = Arc::clone(&self.shared.printed);
        tokio::spawn(follow(conn, printed, opening, end));
        Ok(terminal)
    }

    /// The word of `maki serve` and `maki trust add`.
    #[cfg(unix)]
    async fn end_if_idle(&self) -> Result<Option<Stays>, ApiError> {
        let status: Status = call(&self.shared.up()?, STATUS, Wants::EndIfIdle).await?;
        Ok(status.stays())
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
    serde_json::from_value(answer).map_err(|e| ApiError::Incompatible {
        message: format!("{UNREADABLE} to {method}: {e}"),
    })
}

pub(crate) fn transport(message: &str) -> ApiError {
    ApiError::Transport {
        message: message.to_owned(),
    }
}

fn timed_out() -> ApiError {
    transport(&format!("{PEER} {TIMED_OUT}"))
}

fn internal(error: &serde_json::Error) -> ApiError {
    ApiError::Internal {
        message: error.to_string(),
    }
}

/// One connection's handler: hands each event to its stream.
struct Demux {
    shared: Weak<Shared>,
}

impl Handler for Demux {
    fn request(&self, request: Request) -> Option<Request> {
        match self.shared.upgrade() {
            Some(shared) if request.method == TERMINAL_OUTPUT => {
                shared.printed.take(request);
                None
            }
            _ => Some(request),
        }
    }

    fn notification(&self, notification: Notification) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let Notification { method, params } = notification;
        match method.as_str() {
            EVENT => match serde_json::from_value(params) {
                Ok(event) => shared.event(event),
                Err(e) => shared.unreadable(&e),
            },
            END => match serde_json::from_value::<Tagged>(params) {
                Ok(Tagged { stream }) => shared.end(stream),
                Err(e) => shared.unreadable(&e),
            },
            _ => debug!(method = %method, "unknown notification"),
        }
    }

    fn closed(&self, error: &RpcError) {
        if error.code == PARSE_ERROR
            && let Some(shared) = self.shared.upgrade()
        {
            shared.unreadable(&error.message);
        }
    }
}

struct FeedStream {
    received: UnboundedReceiver<Sequenced>,
    _guard: FeedGuard,
}

impl Stream for FeedStream {
    type Item = Sequenced;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Sequenced>> {
        self.get_mut().received.poll_recv(cx)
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
    use std::future::pending;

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
    const SLOW_DROPPED: &str = "a slow link that still carried bytes was given up";
    const OUTLIVED: &str = "a connection outlived the client it was made for";
    const NOT_SLOW: &str = "the transfer must outlast several probes";
    const UPLOAD: &str = "test/upload";
    const TEXT: &str = "text";
    const PAD: &str = "x";
    /// What the slow link moves each [`SLOW_TICK`], just above
    /// [`UPLOAD_FLOOR`] and far less than the test sends over it.
    const SLOW_CHUNK: usize = 12 * 1024;
    const SLOW_TICK: Duration = Duration::from_secs(1);
    const SLOW_PAYLOAD: usize = 64 * SLOW_CHUNK;
    /// What ssh takes from us before the network carried any of it.
    const SSH_HOLDS: usize = 2 * 1024 * 1024;
    const PROBE: Duration = Duration::from_secs(10);
    /// A dead link shows after the wait for the next probe and the one for its
    /// answer. The second more is no part of the promise.
    const NOTICED: Duration = Duration::from_secs(21);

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
        let shared = Shared::new();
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
        let shared = Shared::new();
        let (reached, mut peer) = connect(idle);
        shared.set_link(Link::Up(reached));

        shared.set_link(Link::Gone(transport(HOST_GONE)));

        let ended = timeout(PROBE, peer.ended()).await;
        assert_eq!(ended, Ok(true), "{OUTLIVED}");
    }

    /// The next link would only bring the line again.
    #[test]
    fn a_host_that_sends_too_long_a_line_is_given_up_on() {
        let shared = Shared::new();
        let demux = Demux {
            shared: Arc::downgrade(&shared),
        };

        demux.closed(&RpcError::new(PARSE_ERROR, TEXT));

        assert!(matches!(*shared.state.borrow(), LinkState::Gone(_)));
    }

    /// The peer neither answers nor ends its output, as over a stalled ssh,
    /// which may also freeze halfway through an upload. That one is waited for as long as
    /// the slowest link needs for it.
    #[test_case(0 ; "idle")]
    #[test_case(2 * PIPE_CAPACITY ; "mid_upload")]
    #[tokio::test(start_paused = true)]
    async fn a_frozen_link_is_given_up(uploading: usize) {
        let (conn, _silent) = connect(idle);
        conn.notify(UPLOAD, padded(uploading));

        let upload = Duration::from_secs(uploading as u64 / UPLOAD_FLOOR);
        let watched = timeout(NOTICED + upload, watch(&conn, Some(PROBE))).await;

        assert!(watched.is_ok() && conn.is_closed(), "{QUIET_KEPT}");
    }

    /// The draft goes out as the user types, and ssh takes it on a dead link too.
    #[tokio::test(start_paused = true)]
    async fn typing_does_not_hide_a_frozen_link() {
        let (conn, _silent) = connect(idle);
        tokio::select! {
            watched = timeout(NOTICED, watch(&conn, Some(PROBE))) => {
                assert!(watched.is_ok(), "{QUIET_KEPT}");
            }
            () = type_on(&conn) => {}
        }
    }

    async fn type_on(conn: &Connection) {
        loop {
            conn.notify(UPLOAD, padded(1));
            sleep(SLOW_TICK).await;
        }
    }

    /// The host answered a probe behind the upload, so the next probe waits for none of it.
    #[tokio::test(start_paused = true)]
    async fn an_upload_that_arrived_delays_nothing() {
        let (conn, mut peer) = connect(idle);
        conn.notify(UPLOAD, padded(SLOW_PAYLOAD));
        let answers_once = async {
            peer.recv().await;
            let probe = peer.recv().await;
            peer.answer(&probe, Value::Null).await;
            pending::<()>().await;
        };
        tokio::select! {
            watched = timeout(PROBE + NOTICED, watch(&conn, Some(PROBE))) => {
                assert!(watched.is_ok(), "{QUIET_KEPT}");
            }
            () = answers_once => {}
        }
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
    /// answer waits behind it. The near end takes as much at once as ssh does,
    /// so nothing of the upload is seen to move.
    #[test_case(SLOW_PAYLOAD, 0 ; "upload")]
    #[test_case(SSH_HOLDS + SLOW_PAYLOAD, 0 ; "upload_of_more_than_ssh_holds")]
    #[test_case(0, SLOW_PAYLOAD ; "download")]
    #[tokio::test(start_paused = true)]
    async fn a_slow_link_is_kept(uploaded: usize, answered: usize) {
        let (ours, near) = duplex(SSH_HOLDS);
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
