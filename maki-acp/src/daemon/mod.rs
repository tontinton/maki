//! `maki serve`: one daemon per user that keeps sessions running with no
//! client attached. Clients connect on a unix socket only their user can
//! reach ([`socket`]) and speak the native wire (decision 26) to a
//! [`Supervisor`], which runs every session in a worker per project folder.
//! Each connection is one client with its own subscriptions, and its login
//! site is always remote: the daemon cannot know where the user sits.
//!
//! Workers start from the daemon alone: a fixed command line and the env
//! the daemon started with, the user's login env when maki started it
//! ([`launch_env`]). What a client asks for travels in its requests and
//! reaches only the session it opens.
//!
//! Besides the `SessionApi` methods a connection takes `maki/serve/status`
//! and `maki/serve/stop`, which `maki serve status|stop|restart` send.

mod socket;
mod supervisor;
#[cfg(test)]
mod tests;

pub use socket::{SocketError, connect, socket_path};
pub use supervisor::{Supervisor, WorkerStatus};

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use color_eyre::eyre::Context;
use maki_agent::{CancelToken, ChildGuard};
use maki_protocol::{ApiError, LoginSite, SessionApi};
use maki_storage::StateDir;
use rustix::process::setsid;
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader, copy_bidirectional};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::connection::{Connection, Handler, Notification, Request, RpcError};
use crate::front::{INITIALIZE, parse};
use crate::native;
use crate::pump::encode;
use crate::remote_host::{DialedReader, DialedWriter, Dialer, RemoteHost};
use crate::router::{LOGIN_SITE_FLAG, REMOTE_SITE, Spawner, child_command, spawn};
use socket::Bound;
use supervisor::rebind_grace;

/// The `maki acp` flag that has a worker's sessions ask their client
/// whether to trust the folder (decision 10).
const ASK_TRUST_FLAG: &str = "--ask-trust";
/// What every worker runs, whoever asked for it. Its clients are remote,
/// and its sessions ask for trust.
pub const WORKER_ARGS: [&str; 4] = ["acp", LOGIN_SITE_FLAG, REMOTE_SITE, ASK_TRUST_FLAG];
pub const STATUS: &str = "maki/serve/status";
pub const STOP: &str = "maki/serve/stop";
const CLIENT_PEER: &str = "a maki serve client";
const DAEMON_PEER: &str = "maki serve";
const STOPPING: &str = "maki serve is stopping";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const NOT_A_MAKI_CLIENT: &str = "maki serve only takes maki clients on its session api. For an ACP client, run `maki acp --attach`";
/// How often a draining daemon looks for runs still going.
const DRAIN_POLL: Duration = Duration::from_secs(1);
/// How often an idle daemon checks whether its idle timeout ran out.
const IDLE_POLL: Duration = Duration::from_secs(10);
/// How often the daemon checks that its socket is still the one it bound,
/// which costs a `stat`.
const SOCKET_POLL: Duration = Duration::from_secs(5);
/// How long accepting rests after it failed, like on running out of file
/// descriptors, so the loop does not spin while workers let theirs go.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(250);
/// How long a starting daemon waits for the lock of one that is stopping.
/// As long as a start waits for it to listen.
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(100);
/// A worker leads a group of its own: `setpgid(0, 0)`.
const OWN_PROCESS_GROUP: i32 = 0;
/// What the daemon takes of its starter's env. The login shell runs on it
/// alone, and the daemon gets what the login env lacks of it, or all of it
/// when no login shell answers. A name ending in `*` takes every variable it
/// starts. `SSH_CONNECTION` lets a login name the site it runs on.
pub const BASE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "LANG",
    "LC_*",
    "TZ",
    "TMPDIR",
    "XDG_*",
    "TERM",
    "SSH_CONNECTION",
];
const ENV_PREFIX_MARK: char = '*';
const SHELL_VAR: &str = "SHELL";
/// Brackets the env with entries that hold no `=`, as every variable's does,
/// so what the profile prints around it is told apart.
const LOGIN_ENV_ARGS: [&str; 3] = [
    "-l",
    "-c",
    r"printf '\0maki-env-start\0'; env -0; printf '\0maki-env-end\0'",
];
const ENV_START: &[u8] = b"maki-env-start";
const ENV_END: &[u8] = b"maki-env-end";
/// Where the daemon runs, so the login env's `PWD` is the daemon's.
const LOGIN_DIR: &str = "/";
/// A profile that hangs, like on a network mount, must not hold the start.
/// A heavy one on a loaded machine still gets through, since without it the
/// daemon misses the user's keys.
const LOGIN_ENV_TIMEOUT: Duration = Duration::from_secs(15);
const ENV_ENTRY_END: u8 = b'\0';
const ENV_NAME_END: u8 = b'=';
const BASE_ENV_ONLY: &str = "the daemon starts on the base env alone, without the login env";

#[derive(Debug, Error)]
enum LoginEnvError {
    #[error("SHELL is unset")]
    NoShell,
    #[error("the login shell did not run: {0}")]
    Io(#[from] io::Error),
    #[error("the login shell printed no env")]
    NoEnv,
    #[error("the login shell printed no env within {0:?}")]
    TimedOut(Duration),
}

pub struct DaemonParams {
    pub socket: PathBuf,
    pub storage: StateDir,
    /// What every worker runs. Resolved once at start, so a worker never
    /// runs a deleted file. An update on disk reaches the next worker, which
    /// is refused for its other version until `maki serve restart`.
    pub executable: PathBuf,
    /// Every worker's env: the env the daemon started with, taken before it
    /// read any config, and never what a client asks for.
    pub worker_env: Vec<(OsString, OsString)>,
    /// Stops once this long passed with no client connected and no session
    /// running. `None` runs until stopped.
    pub idle_timeout: Option<Duration>,
    pub feed_capacity: usize,
    /// Stops at once, like a signal.
    pub stop: CancelToken,
}

/// What `maki/serve/status` answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub version: String,
    pub socket: PathBuf,
    /// Epoch seconds.
    pub started_at: u64,
    pub clients: usize,
    pub draining: bool,
    pub workers: Vec<WorkerStatus>,
}

/// `maki/serve/stop`. A drain opens no session from now on and stops once
/// no run is in flight or waits on an ask, and no client may still come back
/// for the end of a session it was cut off from.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Stop {
    #[serde(default)]
    pub drain: bool,
}

struct Daemon {
    supervisor: Arc<Supervisor>,
    socket: PathBuf,
    started_at: u64,
    clients: AtomicUsize,
    stopping: CancellationToken,
}

/// Serves until stopped, idle for `idle_timeout`, or asked to stop. Every
/// worker closes its sessions before this returns, which saves them.
/// `SocketError::InUse` means another daemon serves the socket, and
/// `SocketError::LockHeld` one holds its lock but never served.
pub async fn serve(params: DaemonParams) -> color_eyre::Result<()> {
    let DaemonParams {
        socket,
        storage,
        executable,
        worker_env,
        idle_timeout,
        feed_capacity,
        stop,
    } = params;
    let bound = bind(&socket).await?;
    let supervisor = Supervisor::new(
        worker_spawner(executable, worker_env),
        storage,
        feed_capacity,
    );
    run(bound, supervisor, socket, idle_timeout, stop).await;
    Ok(())
}

/// Binds `socket` once no other daemon holds its lock. One that serves
/// there is `InUse` at once: two starts that race both spawn a daemon, and
/// the lock leaves one to serve while the other learns it does. One that
/// holds the lock and serves nothing is about to listen, or is stopping
/// like across `maki serve restart`, so this waits for it. It is
/// `LockHeld` if it never serves, since nothing serves for a start to use.
async fn bind(socket: &Path) -> Result<Bound, SocketError> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match socket::listen(socket).await {
            Err(SocketError::InUse(path)) => {
                if socket::connect(socket).await.is_ok() {
                    return Err(SocketError::InUse(path));
                }
                if Instant::now() >= deadline {
                    return Err(SocketError::LockHeld(path));
                }
                sleep(LOCK_POLL).await;
            }
            bound => return bound,
        }
    }
}

async fn run(
    bound: Bound,
    supervisor: Supervisor,
    socket: PathBuf,
    idle_timeout: Option<Duration>,
    stop: CancelToken,
) {
    let daemon = Arc::new(Daemon {
        supervisor: Arc::new(supervisor),
        socket: socket.clone(),
        started_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or_default(),
        clients: AtomicUsize::new(0),
        stopping: CancellationToken::new(),
    });
    info!(socket = %socket.display(), pid = process::id(), "maki serve listening");
    if let Some(limit) = idle_timeout {
        tokio::spawn(Arc::clone(&daemon).stop_when_idle(limit));
    }
    let own = socket::own_uid();
    let mut socket_checks = interval(SOCKET_POLL);
    let mut lost = false;
    loop {
        tokio::select! {
            () = daemon.stopping.cancelled() => break,
            () = stop.cancelled() => break,
            // No client reaches a daemon whose socket is gone, and a new one
            // may serve in its place, so it lets its runs finish and stops.
            // The new daemon resumes the saved sessions.
            _ = socket_checks.tick(), if !lost => match bound.in_place() {
                Ok(true) => {}
                Ok(false) => {
                    warn!(socket = %socket.display(), "maki serve socket was removed or replaced, draining");
                    lost = true;
                    daemon.supervisor.drain();
                    tokio::spawn(Arc::clone(&daemon).stop_when_drained(lost));
                }
                Err(error) => {
                    warn!(socket = %socket.display(), %error, retry = ?SOCKET_POLL, "maki serve could not check its socket");
                }
            },
            accepted = bound.listener.accept() => match accepted {
                Ok((stream, _)) => daemon.admit(stream, own),
                Err(e) => {
                    warn!(error = %e, backoff = ?ACCEPT_BACKOFF, "maki serve could not accept a connection");
                    sleep(ACCEPT_BACKOFF).await;
                }
            },
        }
    }
    daemon.stopping.cancel();
    // The lock goes last, so no new daemon resumes a session this one's
    // workers still save.
    daemon.supervisor.shutdown().await;
    drop(bound);
    info!("maki serve stopped");
}

impl Daemon {
    /// Every connection is checked by `SO_PEERCRED` before a byte of it is
    /// read: the socket's mode already keeps others out, and this holds
    /// even where a platform ignores that mode.
    fn admit(self: &Arc<Self>, stream: UnixStream, own: u32) {
        let checked = stream
            .peer_cred()
            .map_err(|e| e.to_string())
            .and_then(|cred| socket::check_peer(cred.uid(), own).map_err(|e| e.to_string()));
        if let Err(error) = checked {
            warn!(%error, "maki serve refused a connection");
            return;
        }
        tokio::spawn(Arc::clone(self).serve_client(stream));
    }

    /// Until the client's input ended and it got every answer it is owed.
    /// Its streams are only dropped then, never detached (decision 4).
    async fn serve_client(self: Arc<Self>, stream: UnixStream) {
        self.clients.fetch_add(1, Ordering::AcqRel);
        let (reader, writer) = stream.into_split();
        let host: Arc<dyn SessionApi> = self.supervisor.clone();
        let daemon = Arc::downgrade(&self);
        let mut native_writer = None;
        let conn = Connection::new(CLIENT_PEER, reader, writer, |conn| {
            let (native, writer) = native::frontend(host, LoginSite::Remote, conn.clone());
            native_writer = Some(writer);
            Front { native, daemon }
        });
        if let Some(writer) = native_writer {
            writer.run().await;
        }
        conn.close_and_flush().await;
        self.clients.fetch_sub(1, Ordering::AcqRel);
    }

    fn status(&self) -> Status {
        Status {
            pid: process::id(),
            version: VERSION.into(),
            socket: self.socket.clone(),
            started_at: self.started_at,
            clients: self.clients.load(Ordering::Acquire),
            draining: self.supervisor.draining(),
            workers: self.supervisor.workers(),
        }
    }

    /// Apart from accepting, so a slow worker's list never holds a client
    /// back.
    async fn stop_when_idle(self: Arc<Self>, limit: Duration) {
        let mut checks = interval(IDLE_POLL);
        let mut idle_since: Option<Instant> = None;
        loop {
            tokio::select! {
                () = self.stopping.cancelled() => return,
                _ = checks.tick() => {}
            }
            let idle = self.clients.load(Ordering::Acquire) == 0 && self.supervisor.idle().await;
            idle_since = idle.then(|| idle_since.unwrap_or_else(Instant::now));
            if idle_since.is_some_and(|since| since.elapsed() >= limit) {
                info!(timeout = ?limit, "maki serve idle, stopping");
                self.stopping.cancel();
                return;
            }
        }
    }

    /// Answered before the daemon stops, so the client hears it.
    fn stop(self: Arc<Self>, stop: Stop) {
        if !stop.drain {
            self.stopping.cancel();
            return;
        }
        self.supervisor.drain();
        tokio::spawn(self.stop_when_drained(false));
    }

    /// Once its socket is `lost` no new client can answer an ask, and past
    /// the rebind grace none that left can come back, so a daemon with no
    /// client left then waits for running work alone. Otherwise a run that
    /// waits on an ask would keep it for good.
    async fn stop_when_drained(self: Arc<Self>, lost: bool) {
        let mut alone_since: Option<Instant> = None;
        loop {
            let alone = lost && self.clients.load(Ordering::Acquire) == 0;
            alone_since = alone.then(|| alone_since.unwrap_or_else(Instant::now));
            let deserted = alone_since.is_some_and(|since| since.elapsed() >= rebind_grace());
            let waits = match deserted {
                true => self.supervisor.running().await,
                false => self.supervisor.busy().await,
            };
            if !waits {
                break;
            }
            sleep(DRAIN_POLL).await;
        }
        info!(lost_socket = lost, "maki serve drained");
        self.stopping.cancel();
    }
}

/// One client connection: the native wire, and the daemon's own methods.
struct Front {
    native: native::Native,
    daemon: Weak<Daemon>,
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
            STATUS | STOP => {
                match self.daemon.upgrade() {
                    None => request.respond(Err(RpcError::internal(STOPPING))),
                    Some(daemon) if request.method == STATUS => {
                        request.respond(encode(daemon.status()));
                    }
                    Some(daemon) => match parse::<Stop>(request.params.clone()) {
                        Ok(stop) => {
                            request.respond(Ok(json!({})));
                            daemon.stop(stop);
                        }
                        Err(e) => request.respond(Err(e)),
                    },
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

/// What of `vars` [`BASE_ENV`] lets through.
pub fn base_env(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter(|(name, _)| name.to_str().is_some_and(allowed))
        .collect()
}

/// What a daemon maki starts runs on: the env a fresh login of the user
/// has, so keys exported in a shell profile reach every worker, plus what
/// it lacks of `base`. `base` alone when no login shell answers.
pub async fn launch_env(base: &[(OsString, OsString)]) -> Vec<(OsString, OsString)> {
    match login_env(base, LOGIN_ENV_TIMEOUT).await {
        Ok(login) => {
            let mut env: BTreeMap<OsString, OsString> = base.iter().cloned().collect();
            env.extend(login);
            env.into_iter().collect()
        }
        // Said on stderr too, since `maki serve` and `attach --stdio` have
        // no log yet, and a missing key would otherwise go unexplained.
        Err(error) => {
            warn!(%error, "{BASE_ENV_ONLY}");
            eprintln!("maki: {BASE_ENV_ONLY}: {error}");
            base.to_vec()
        }
    }
}

/// The shell runs on `base` alone, so a client's own vars, like a project's
/// direnv exports, never show up in what it prints. A session of its own
/// leaves it no terminal to read from, and whatever its profile left running
/// is killed with its group once this returns or is dropped.
async fn login_env(
    base: &[(OsString, OsString)],
    limit: Duration,
) -> Result<Vec<(OsString, OsString)>, LoginEnvError> {
    let (_, shell) = base
        .iter()
        .find(|(name, _)| name == SHELL_VAR)
        .ok_or(LoginEnvError::NoShell)?;
    let mut command = Command::new(shell);
    command
        .args(LOGIN_ENV_ARGS)
        .current_dir(LOGIN_DIR)
        .env_clear()
        .envs(base.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe, so it is sound in pre_exec.
    unsafe {
        command.pre_exec(|| {
            setsid()?;
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let printed = child.stdout.take().ok_or(LoginEnvError::NoEnv)?;
    let _group = ChildGuard::new(child);
    timeout(limit, read_env(printed))
        .await
        .map_err(|_| LoginEnvError::TimedOut(limit))?
}

/// The `NAME=value` entries between the two markers. Reads no further than
/// the end marker, since a job the profile left running may hold the output
/// open for good.
async fn read_env(
    printed: impl AsyncRead + Unpin,
) -> Result<Vec<(OsString, OsString)>, LoginEnvError> {
    let mut printed = BufReader::new(printed);
    let mut env = Vec::new();
    let mut started = false;
    let mut entry = Vec::new();
    loop {
        entry.clear();
        if printed.read_until(ENV_ENTRY_END, &mut entry).await? == 0 {
            return Err(LoginEnvError::NoEnv);
        }
        let entry = entry.strip_suffix(&[ENV_ENTRY_END]).unwrap_or(&entry);
        if !started {
            started = entry == ENV_START;
        } else if entry != ENV_END {
            env.extend(env_var(entry));
        } else if env.is_empty() {
            return Err(LoginEnvError::NoEnv);
        } else {
            return Ok(env);
        }
    }
}

fn env_var(entry: &[u8]) -> Option<(OsString, OsString)> {
    let name_end = entry.iter().position(|&byte| byte == ENV_NAME_END)?;
    let name = OsStr::from_bytes(&entry[..name_end]).to_owned();
    let value = OsStr::from_bytes(&entry[name_end + 1..]).to_owned();
    Some((name, value))
}

fn allowed(name: &str) -> bool {
    BASE_ENV
        .iter()
        .any(|entry| match entry.strip_suffix(ENV_PREFIX_MARK) {
            Some(prefix) => name.starts_with(prefix),
            None => name == *entry,
        })
}

fn worker_spawner(executable: PathBuf, worker_env: Vec<(OsString, OsString)>) -> Spawner {
    Box::new(move |folder: &Path| spawn(worker_command(&executable, folder, &worker_env)))
}

/// In a process group of its own, which a shutdown that runs out of
/// patience kills once SIGTERM had the worker stop the children it put in
/// sessions of their own.
fn worker_command(
    executable: &Path,
    folder: &Path,
    worker_env: &[(OsString, OsString)],
) -> Command {
    let mut command = child_command(
        executable,
        &WORKER_ARGS.map(OsString::from),
        folder,
        worker_env,
    );
    command.process_group(OWN_PROCESS_GROUP);
    command
}

/// Dials the daemon behind `socket`, after the checks every client makes.
pub struct SocketDialer(pub PathBuf);

#[async_trait]
impl Dialer for SocketDialer {
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
        let stream = socket::connect(&self.0).await.map_err(io::Error::other)?;
        let (reader, writer) = stream.into_split();
        Ok((Box::new(reader), Box::new(writer)))
    }
}

/// `maki attach --stdio`: carries one client's bytes between `client` and
/// the daemon behind `socket`, after the checks every client makes. Ends
/// once both directions did, so the daemon reads the end of the client's
/// input and the client gets every answer it was owed. A side that went
/// away, like a dropped ssh link, is no failure: the daemon keeps the
/// client's runs and lets it rebind.
pub async fn bridge(
    socket: &Path,
    mut client: impl AsyncRead + AsyncWrite + Unpin,
) -> color_eyre::Result<()> {
    let mut daemon = socket::connect(socket).await?;
    if let Err(error) = copy_bidirectional(&mut client, &mut daemon).await {
        debug!(%error, "a side of the bridge went away");
    }
    Ok(())
}

/// The daemon as a `SessionApi`, or `None` when none runs there.
pub async fn remote(socket: &Path, feed_capacity: usize) -> color_eyre::Result<Option<RemoteHost>> {
    match socket::connect(socket).await {
        Ok(_) => {}
        Err(e) if e.is_absent() => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let dialer: Arc<dyn Dialer> = Arc::new(SocketDialer(socket.to_path_buf()));
    let host = RemoteHost::connect(dialer, feed_capacity).await?;
    Ok(Some(host))
}

/// What the daemon behind `socket` says of itself.
pub async fn status(socket: &Path) -> color_eyre::Result<Status> {
    let conn = control(socket).await?;
    let answer = conn.request(STATUS, json!({})).await.context(STATUS)?;
    conn.close();
    Ok(serde_json::from_value(answer)?)
}

/// Asks the daemon to stop, and waits until it has: its connections end
/// once it exits.
pub async fn stop(socket: &Path, drain: bool) -> color_eyre::Result<()> {
    let conn = control(socket).await?;
    let stop = serde_json::to_value(Stop { drain })?;
    conn.request(STOP, stop).await.context(STOP)?;
    conn.closed().await;
    Ok(())
}

async fn control(socket: &Path) -> color_eyre::Result<Connection> {
    let stream = socket::connect(socket).await?;
    let (reader, writer) = stream.into_split();
    let conn = Connection::new(DAEMON_PEER, reader, writer, |_| Quiet);
    let answer = conn
        .request(INITIALIZE, native::initialize())
        .await
        .context(INITIALIZE)?;
    native::check_initialized(&answer, DAEMON_PEER)?;
    Ok(conn)
}

/// A control connection takes nothing from the daemon but answers.
struct Quiet;

impl Handler for Quiet {}
