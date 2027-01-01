//! A host across a network, for tests that run [`RemoteHost`] against it:
//! a [`SessionApi`] served as a host's socket serves it, over pipes that delay
//! every byte by a one-way latency. On tokio's paused clock the delay costs no wall
//! time, and a budget measured on that clock is exact. The crate's own
//! tests also get a raw JSON-RPC peer here.
//!
//! [`RemoteHost`]: crate::RemoteHost

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join;
use maki_protocol::SessionApi;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, copy_bidirectional, duplex,
    split,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::connection::lock;
use crate::native::{self, Seats};
use crate::remote_host::{Dialed, Dialer, Unreached, no_host};

#[cfg(test)]
pub(crate) use stuck_moves::StuckMoves;

#[cfg(test)]
pub(crate) use raw_peer::{PEER, RawPeer, cancel_request, connect, notification, pipe, request};

pub const NO_LATENCY: Duration = Duration::ZERO;
/// One way, so a round trip takes 300 ms: a far host on a slow link, where
/// anything that waits on the host shows.
pub const REMOTE_LATENCY: Duration = Duration::from_millis(150);
pub(crate) const PIPE_CAPACITY: usize = 64 * 1024;
/// Reads still on their way. Bounded, so a side that stops reading backs
/// the other up, as a full socket does.
const IN_FLIGHT_READS: usize = 64;

/// Dials `host` from a client `latency` away, over in-memory pipes that
/// [`Pipes::cut`] breaks as a lost network does.
pub struct Pipes {
    host: Arc<dyn SessionApi>,
    seats: Seats,
    latency: Duration,
    links: Mutex<Vec<AbortOnDropHandle<()>>>,
    /// What every dial fails with, while set.
    unplugged: Mutex<Option<Unreached>>,
    dials: AtomicUsize,
}

impl Pipes {
    pub fn new(host: Arc<dyn SessionApi>, latency: Duration) -> Arc<Self> {
        Arc::new(Self {
            host,
            seats: Seats::default(),
            latency,
            links: Mutex::default(),
            unplugged: Mutex::default(),
            dials: AtomicUsize::new(0),
        })
    }

    /// Breaks every connection dialed so far. What is still on its way is
    /// lost with it.
    pub fn cut(&self) {
        lock(&self.links).clear();
    }

    /// [`Pipes::cut`], and every dial fails with `why` until [`Pipes::plug_in`].
    /// `PermissionDenied` is a login that is refused.
    pub fn unplug(&self, why: io::ErrorKind) {
        let error = io::Error::from(why);
        self.turn_away(match why {
            io::ErrorKind::PermissionDenied => Unreached::Refused(no_host(&error)),
            _ => error.into(),
        });
    }

    pub fn turn_away(&self, why: Unreached) {
        *lock(&self.unplugged) = Some(why);
        self.cut();
    }

    pub fn plug_in(&self) {
        *lock(&self.unplugged) = None;
    }

    /// How often it was dialed so far, the failed dials too.
    pub fn dials(&self) -> usize {
        self.dials.load(Ordering::Acquire)
    }
}

#[async_trait]
impl Dialer for Pipes {
    async fn dial(&self, _is_redial: bool) -> Result<Dialed, Unreached> {
        self.dials.fetch_add(1, Ordering::AcqRel);
        if let Some(why) = lock(&self.unplugged).clone() {
            return Err(why);
        }
        let (client, near) = duplex(PIPE_CAPACITY);
        let (far, served) = duplex(PIPE_CAPACITY);
        let (reader, writer) = split(served);
        let (host, seats) = (Arc::clone(&self.host), Arc::clone(&self.seats));
        tokio::spawn(serve(host, seats, reader, writer));
        let link = tokio::spawn(wire(near, far, self.latency));
        lock(&self.links).push(AbortOnDropHandle::new(link));
        let (reader, writer) = split(client);
        Ok((Box::new(reader), Box::new(writer)))
    }
}

/// As the socket of a host serves one client, for as long as that stays.
pub(crate) async fn serve(
    host: Arc<dyn SessionApi>,
    seats: Seats,
    reader: impl AsyncRead + Send + Unpin + 'static,
    writer: impl AsyncWrite + Send + Unpin + 'static,
) {
    let stopping = CancellationToken::new();
    native::serve(host, seats, reader, writer, Some, &stopping).await;
}

/// With no latency, a plain pipe, so the timing of a test that ran on one
/// before stays as it was.
async fn wire(mut near: DuplexStream, mut far: DuplexStream, latency: Duration) {
    if latency.is_zero() {
        let _ = copy_bidirectional(&mut near, &mut far).await;
        return;
    }
    let (near_reader, near_writer) = split(near);
    let (far_reader, far_writer) = split(far);
    join(
        delay(near_reader, far_writer, latency),
        delay(far_reader, near_writer, latency),
    )
    .await;
}

/// Hands each read on `latency` after it was made, in order, so bytes keep
/// flowing while earlier ones are still on their way. The end of `from`
/// reaches `to` after its last bytes.
async fn delay(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    latency: Duration,
) {
    let (sent, mut in_flight) = mpsc::channel(IN_FLIGHT_READS);
    let take = async move {
        let mut buf = vec![0; PIPE_CAPACITY];
        loop {
            let len = match from.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(len) => len,
            };
            let due = Instant::now() + latency;
            if sent.send((due, buf[..len].to_vec())).await.is_err() {
                return;
            }
        }
    };
    let deliver = async move {
        while let Some((due, bytes)) = in_flight.recv().await {
            sleep_until(due).await;
            if to.write_all(&bytes).await.is_err() {
                return;
            }
        }
        let _ = to.shutdown().await;
    };
    join(take, deliver).await;
}

#[cfg(test)]
mod stuck_moves {
    use std::future::pending;
    use std::sync::Arc;

    use async_trait::async_trait;
    use maki_protocol::testing::FakeHost;
    use maki_protocol::{
        ApiError, Command, CommandAck, CommandKey, HostInfo, ListFilter, OpenSession, SessionApi,
        SessionId, SessionInfo, SessionSummary, SessionTotals, SubscribeRequest, Subscription,
        SubscriptionId, is_for_a_plugin,
    };

    /// The fake, whose plugins never answer a move and never end a command, and
    /// whose disk never says anything of the permission rules.
    pub struct StuckMoves(pub Arc<FakeHost>);

    #[async_trait]
    impl SessionApi for StuckMoves {
        async fn send(
            &self,
            sub: &SubscriptionId,
            key: CommandKey,
            cmd: Command,
        ) -> Result<CommandAck, ApiError> {
            let waits = is_for_a_plugin(&cmd)
                || matches!(
                    cmd,
                    Command::Background { .. }
                        | Command::ReadPermissionRules
                        | Command::RemovePermissionRule { .. }
                );
            if waits {
                pending::<()>().await;
            }
            self.0.send(sub, key, cmd).await
        }

        async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
            self.0.open(req).await
        }

        async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
            self.0.list(filter).await
        }

        async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
            self.0.subscribe(req).await
        }

        async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
            self.0.detach(sub).await
        }

        async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
            self.0.close(id).await
        }

        async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
            self.0.delete(id).await
        }

        fn info(&self) -> HostInfo {
            self.0.info()
        }
    }
}

#[cfg(test)]
mod raw_peer {
    use serde_json::{Value, json};
    use tokio::io::{
        AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
        duplex, split,
    };

    use super::PIPE_CAPACITY;
    use crate::connection::{CANCEL_REQUEST, Connection, Handler, JSONRPC_VERSION, REQUEST_ID};

    pub const PEER: &str = "the test peer";
    const PEER_GONE: &str = "the connection closed its output";

    /// The far end of a [`Connection`], speaking raw lines.
    pub struct RawPeer {
        lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
        writer: WriteHalf<DuplexStream>,
    }

    impl RawPeer {
        pub async fn recv(&mut self) -> Value {
            self.next().await.expect(PEER_GONE)
        }

        /// `None` once the connection ended its output.
        pub async fn next(&mut self) -> Option<Value> {
            let line = self.lines.next_line().await.unwrap()?;
            Some(serde_json::from_str(&line).unwrap())
        }

        /// `true` once the connection ended its output.
        pub async fn ended(&mut self) -> bool {
            self.lines.next_line().await.unwrap().is_none()
        }

        pub async fn send(&mut self, message: &Value) {
            self.send_line(message.to_string().as_bytes()).await;
        }

        pub async fn send_line(&mut self, line: &[u8]) {
            self.writer.write_all(line).await.unwrap();
            self.writer.write_all(b"\n").await.unwrap();
        }

        pub async fn close_output(&mut self) {
            self.writer.shutdown().await.unwrap();
        }

        pub async fn answer(&mut self, request: &Value, result: Value) {
            self.send(&json!({"jsonrpc": JSONRPC_VERSION, "id": request["id"], "result": result}))
                .await;
        }
    }

    pub fn connect<H: Handler>(handler: impl FnOnce(&Connection) -> H) -> (Connection, RawPeer) {
        let (reader, writer, peer) = pipe();
        let conn = Connection::new(PEER, reader, writer, handler);
        (conn, peer)
    }

    /// The near end's halves, and a peer on the far end.
    pub fn pipe() -> (ReadHalf<DuplexStream>, WriteHalf<DuplexStream>, RawPeer) {
        let (ours, theirs) = duplex(PIPE_CAPACITY);
        let (reader, writer) = split(ours);
        let (peer_reader, peer_writer) = split(theirs);
        let peer = RawPeer {
            lines: BufReader::new(peer_reader).lines(),
            writer: peer_writer,
        };
        (reader, writer, peer)
    }

    pub fn request(id: Value, method: &str, params: Value) -> Value {
        json!({"jsonrpc": JSONRPC_VERSION, "id": id, "method": method, "params": params})
    }

    pub fn notification(method: &str, params: Value) -> Value {
        json!({"jsonrpc": JSONRPC_VERSION, "method": method, "params": params})
    }

    pub fn cancel_request(id: Value) -> Value {
        notification(CANCEL_REQUEST, json!({ REQUEST_ID: id }))
    }
}
