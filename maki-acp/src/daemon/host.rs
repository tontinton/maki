//! The host of one folder: a [`LocalHost`] behind a socket. It runs every session of its
//! folder with that folder's plugins, `.env`, cwd and trust, so nothing is shared between
//! projects. Each connection is one client that speaks the native wire (decision 26), with
//! its own subscriptions.

use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Weak};
use std::time::Duration;

use maki_agent::CancelToken;
use maki_protocol::{ApiError, ListFilter, SessionApi};
use maki_server::LocalHost;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::task::JoinSet;
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::socket::{Bound, Place, SocketError, Taken, check_peer, connect, listen, own_uid};
use super::{STATUS, Status, VERSION, Wants};
use crate::connection::{Connection, Handler, Notification, Request, RpcError};
use crate::front::{INITIALIZE, parse};
use crate::native;
use crate::pump::encode;

const CLIENT_PEER: &str = "a maki client";
const NOT_A_MAKI_CLIENT: &str = "this socket only takes maki clients on its session api. For an ACP client, run `maki acp --attach`";
const STOPPING: &str = "the host is stopping";
/// The host ends this long after the last moment with a client or work.
pub const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
const IDLE_POLL: Duration = Duration::from_secs(10);
/// A session that does not say in time whether it works counts as busy, and keeps no
/// client waiting to connect.
const BUSY_WAIT: Duration = Duration::from_secs(1);
/// How long accepting rests after it failed, like on running out of file descriptors.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(250);
/// How long a host waits for one that is stopping, which saves its sessions in less.
const LOCK_WAIT: Duration = Duration::from_secs(60);
const LOCK_POLL: Duration = Duration::from_millis(100);
/// How long the last answers to the clients may take once the host stops.
const FLUSH_LIMIT: Duration = Duration::from_secs(2);
const GREETING: u8 = b'\n';

/// A folder that this process alone serves, before it loads anything of it. Clients that
/// connect wait until [`Listening::serve`].
pub struct Listening {
    folder: PathBuf,
    /// First, so the socket is gone before anybody else may take the lock.
    bound: Bound,
    taken: Taken,
}

impl Listening {
    /// `None` if another host answers for the folder by now. One that holds the lock and
    /// serves nothing is about to, or is saving its sessions as it stops.
    pub async fn at(place: &Place, folder: &Path) -> Result<Option<Self>, SocketError> {
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            if let Some(taken) = place.take(folder)? {
                let bound = listen(place, &taken)?;
                return Ok(Some(Self {
                    folder: folder.into(),
                    bound,
                    taken,
                }));
            }
            if connect(place.socket()).await.is_ok() {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Err(SocketError::Held(place.socket().into()));
            }
            sleep(LOCK_POLL).await;
        }
    }

    /// Serves until `stop`, a client's [`Wants::EndIfIdle`], or `idle_limit` without use.
    /// Every session is saved before another host can take the folder.
    pub async fn serve(self, host: Arc<LocalHost>, idle_limit: Duration, stop: CancelToken) {
        let Self {
            folder,
            bound,
            taken,
        } = self;
        let serving = Arc::new(Serving {
            host,
            folder,
            stopping: CancellationToken::new(),
        });
        info!(folder = %serving.folder.display(), "the host listens");
        let mut clients = JoinSet::new();
        serving
            .accept(&bound, &mut clients, idle_limit, &stop)
            .await;
        // A client that comes from now on starts the next host. The ones here lose their
        // link ahead of the end of their sessions, so they dial that one too.
        drop(bound);
        serving.stopping.cancel();
        let flushed = async { while clients.join_next().await.is_some() {} };
        if timeout(FLUSH_LIMIT, flushed).await.is_err() {
            warn!(limit = ?FLUSH_LIMIT, "leaving clients that do not read");
        }
        serving.host.shutdown().await;
        drop(taken);
        info!("the host stopped");
    }
}

struct Serving {
    host: Arc<LocalHost>,
    folder: PathBuf,
    stopping: CancellationToken,
}

impl Serving {
    async fn accept(
        self: &Arc<Self>,
        bound: &Bound,
        clients: &mut JoinSet<()>,
        idle_limit: Duration,
        stop: &CancelToken,
    ) {
        let own = own_uid();
        let mut checks = interval(IDLE_POLL);
        let mut last_used = Instant::now();
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = self.stopping.cancelled() => return,
                accepted = bound.listener.accept() => match accepted {
                    Ok((stream, _)) => if is_own(&stream, own) {
                        clients.spawn(Arc::clone(self).serve_client(stream));
                    },
                    Err(error) => {
                        warn!(%error, backoff = ?ACCEPT_BACKOFF, "could not accept a connection");
                        sleep(ACCEPT_BACKOFF).await;
                    }
                },
                Some(_) = clients.join_next() => last_used = Instant::now(),
                _ = checks.tick(), if clients.is_empty() => {
                    if self.is_busy().await {
                        last_used = Instant::now();
                    } else if last_used.elapsed() >= idle_limit {
                        info!(limit = ?idle_limit, "nobody needs the host any more");
                        return;
                    }
                }
            }
        }
    }

    async fn is_busy(&self) -> bool {
        let asked = timeout(BUSY_WAIT, self.host.is_busy());
        asked.await.unwrap_or(true)
    }

    /// Until the client's input ended and it got every answer it is owed. Its streams are
    /// only dropped then, never detached (decision 4).
    async fn serve_client(self: Arc<Self>, mut stream: UnixStream) {
        if stream.write_u8(GREETING).await.is_err() {
            return;
        }
        let (reader, writer) = stream.into_split();
        let host: Arc<dyn SessionApi> = self.host.clone();
        let serving = Arc::downgrade(&self);
        let mut native_writer = None;
        let conn = Connection::new(CLIENT_PEER, reader, writer, |conn| {
            let (native, writer) = native::frontend(host, conn.clone());
            native_writer = Some(writer);
            Front { native, serving }
        });
        if let Some(writer) = native_writer {
            tokio::select! {
                () = writer.run() => {}
                () = self.stopping.cancelled() => {}
            }
        }
        conn.close_and_flush().await;
        conn.give_up();
    }

    async fn status(&self) -> Result<Status, ApiError> {
        let live = ListFilter {
            cwd: None,
            live_only: true,
        };
        Ok(Status {
            pid: process::id(),
            version: VERSION.into(),
            folder: self.folder.clone(),
            sessions: self.host.list(live).await?.len(),
            is_busy: self.is_busy().await,
        })
    }

    async fn answer(self: Arc<Self>, request: Request) {
        let wants = match parse::<Wants>(request.params.clone()) {
            Ok(wants) => wants,
            Err(error) => return request.respond(Err(error)),
        };
        match self.status().await {
            Ok(status) => {
                let ends = wants == Wants::EndIfIdle && !status.is_busy;
                request.respond(encode(status));
                if ends {
                    self.stopping.cancel();
                }
            }
            Err(error) => request.respond(Err(native::rpc_error(&error))),
        }
    }
}

/// By `SO_PEERCRED`, before a byte of the connection is read: the socket's mode already
/// keeps others out, and this holds even where a platform ignores that mode.
fn is_own(stream: &UnixStream, own: u32) -> bool {
    let checked = stream
        .peer_cred()
        .map_err(|e| e.to_string())
        .and_then(|cred| check_peer(cred.uid(), own).map_err(|e| e.to_string()));
    if let Err(error) = &checked {
        warn!(%error, "refused a connection");
    }
    checked.is_ok()
}

/// One client's connection: the native wire, and what `maki serve` asks.
struct Front {
    native: native::Native,
    serving: Weak<Serving>,
}

impl Handler for Front {
    fn request(&self, request: Request) -> Option<Request> {
        match request.method.as_str() {
            INITIALIZE if !native::offered(&request.params) => {
                let refused = ApiError::Incompatible {
                    message: NOT_A_MAKI_CLIENT.into(),
                };
                request.respond(Err(native::rpc_error(&refused)));
                None
            }
            STATUS => {
                match self.serving.upgrade() {
                    Some(serving) => {
                        tokio::spawn(serving.answer(request));
                    }
                    None => request.respond(Err(RpcError::internal(STOPPING))),
                }
                None
            }
            _ => self.native.request(request),
        }
    }

    fn notification(&self, notification: Notification) {
        self.native.notification(notification);
    }

    fn output_ended(&self) {
        self.native.output_ended();
    }

    fn closed(&self, error: &RpcError) {
        self.native.closed(error);
    }
}
