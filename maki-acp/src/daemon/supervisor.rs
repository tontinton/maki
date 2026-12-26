//! The daemon's [`SessionApi`]. Every session runs in a worker, one `maki
//! acp` per project folder that speaks the native wire on its stdio, so
//! plugins, `init.lua`, `.env`, the process cwd and trust stay per folder.
//! Clients never reach a worker: each call goes to the worker that runs its
//! session or subscription, `list` marks the stored sessions with what each
//! worker runs, and a session whose worker died comes back in a new one the
//! next time a client opens or subscribes to it.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::ready;
use std::mem;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt, Shared, join_all};
use maki_agent::session::StoredSession;
use maki_config::project::{self, TrustMode};
use maki_protocol::{
    ApiError, AskAnswer, AskKinds, Attendance, ClientInfo, ClientKind, Command, CommandAck,
    CommandKey, DropReason, EventStream, HostInfo, ListFilter, LiveState, LoginFlow, LoginProvider,
    LoginRequest, LoginSite, McpServerConfig, OpenSession, Policy, QueueItem, QueuedWork,
    RejectCode, Sequenced, SessionApi, SessionEvent, SessionId, SessionInfo, SessionSummary,
    SessionTotals, SessionView, StartConfig, SubscribeRequest, Subscriber, Subscription,
    SubscriptionId, UiSupport, feature,
};
use maki_server::services::login::{HostLogins, OAuthLogins};
use maki_server::{HostSettings, host_info};
use maki_storage::StateDir;
use maki_storage::id::SessionRef;
use maki_storage::sessions::{SessionClaim, SessionError};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, interval, timeout};
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use self::reload::{served, with_reload};
use super::VERSION;
use crate::connection::lock;
use crate::native::acks_late;
use crate::remote_host::RemoteHost;
use crate::router::{SHUTDOWN_GRACE, Spawner, Supervised, agent_name, supervise};

mod reload;
mod settings;

/// A first start may install plugins before the worker answers.
const WORKER_START: Duration = Duration::from_secs(120);
/// A worker that does not list in time is left out, not waited on.
const LIST_WAIT: Duration = Duration::from_secs(10);
/// How long a worker sent SIGTERM has to stop the children it started
/// before its process group is killed.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// How long a restart waits for the commands already on their way to the
/// worker, whose items it must take along.
const SENDS_WAIT: Duration = Duration::from_secs(10);
/// How long a revive waits for the session's claim to be let go, which a
/// worker may hold a while after its connection is gone. Past it the open
/// goes ahead and names whoever still holds it.
const CLAIM_WAIT: Duration = Duration::from_secs(5);
/// A claim lock tells no one when it is let go, so it is asked again.
const CLAIM_POLL: Duration = Duration::from_millis(20);
/// Names the daemon's removals of what a let go worker still queued.
const TAKE_KEY: &str = "maki-serve-take-";
/// How long a worker runs no session before it is let go, which gives
/// back its process and the descriptors that reach it.
const IDLE_WORKER_GRACE: Duration = Duration::from_secs(30);
const IDLE_WORKER_POLL: Duration = Duration::from_secs(10);
const MS_PER_SECOND: u64 = 1000;
const SPAWN_FAILED: &str = "could not start";
const DRAINING: &str = "maki serve is stopping, so it opens no session";
const BAD_CWD: &str = "cwd is not a usable folder";
const BAD_SESSION_ID: &str = "not a session id";
const NO_LOGIN: &str = "no login for this provider";
const AMBIGUOUS_LOGIN: &str =
    "more than one project offers this provider, name the folder to sign in from";
const SHUT_DOWN: &str = "maki serve shut down";
const WENT_AWAY: &str = "the worker went away as it started";
const RESTARTING: &str = "the folder's worker is restarting, subscribe again and resend";
const TRUST_CHANGED: &str = "the folder's trust changed";
const NOT_CAUGHT_UP: &str = "the worker went away before the session caught up";
const QUEUE_KEPT: &str = "the worker did not give up the session's queue in time";
const UNWATCHED: &str = "no client watches the session, dropping what its last worker queued";
/// How the daemon names itself to a worker when it reads a session.
const DAEMON_CLIENT: &str = "maki serve";
const RESTART_HINT: &str = "run `maki serve restart` to serve both from one version";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WorkerId(u64);

/// A folder's worker from its first call on, shared by every call that
/// waits for it to start.
type Starting = Shared<BoxFuture<'static, Result<Arc<Worker>, ApiError>>>;

/// A session's revive, shared by every call that brings it back at once:
/// two opens of it in one worker would collide on its claim.
type Reviving = Starting;

struct Worker {
    id: WorkerId,
    folder: PathBuf,
    host: RemoteHost,
    /// Leads the worker's process group.
    pid: Option<u32>,
    /// The folder's trust as the worker chose it at its start, which it
    /// keeps for good (decision 10).
    trusted: bool,
    /// Let go for a new worker of the folder. Its sessions move there, so
    /// their streams end without the `SessionEnded` its wind down sends.
    retiring: Arc<AtomicBool>,
    /// Calls that may leave a session or a login on it, which keep it
    /// from being let go as idle.
    in_use: AtomicUsize,
    /// Read by each command on its way to the worker, so a restart waits
    /// those out before it takes the queues.
    sends: RwLock<()>,
    process: AbortOnDropHandle<()>,
}

impl Worker {
    fn is_retiring(&self) -> bool {
        self.retiring.load(Ordering::Acquire)
    }

    fn offers(&self, provider: &str) -> bool {
        self.host
            .info()
            .logins
            .iter()
            .any(|offered| offered.id == provider)
    }

    /// The sessions it runs now, `None` when it did not say in time.
    async fn live_sessions(&self) -> Option<HashSet<SessionId>> {
        let listing = self.host.list(live_only());
        let live = timeout(LIST_WAIT, listing).await.ok()?.ok()?;
        Some(live.into_iter().map(|summary| summary.id).collect())
    }

    /// SIGTERM to the worker alone first. The MCP servers, jobs and shells
    /// it started each called `setsid`, so no signal to its group reaches
    /// them, but its handling of SIGTERM has each child's guard kill that
    /// child's group. Its own group is killed after [`KILL_GRACE`], for
    /// what is left in it.
    async fn kill(&self) {
        let pid = self
            .pid
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(Pid::from_raw);
        if let Some(pid) = pid {
            if let Err(error) = kill_process(pid, Signal::TERM) {
                warn!(worker = self.id.0, %error, "could not stop the worker");
            }
            if timeout(KILL_GRACE, self.host.gone()).await.is_err() {
                warn!(worker = self.id.0, grace = ?KILL_GRACE, "the worker outlived SIGTERM");
            }
            // Nothing left in the group is what a clean stop leaves.
            if let Err(error) = kill_process_group(pid, Signal::KILL)
                && error != Errno::SRCH
            {
                warn!(worker = self.id.0, %error, "could not kill the worker's process group");
            }
        }
        self.process.abort();
        // A child in a session of its own may still hold the worker's output.
        self.host.give_up();
    }

    /// Waits until a let go worker is gone, killing it once it outlives
    /// [`SHUTDOWN_GRACE`].
    async fn wound_down(&self) {
        if timeout(SHUTDOWN_GRACE, self.host.gone()).await.is_err() {
            warn!(
                worker = self.id.0,
                grace = ?SHUTDOWN_GRACE,
                "a let go worker outlived its grace, killing it"
            );
            self.kill().await;
            self.host.gone().await;
        }
    }
}

/// A worker a call is about to use. While any is held the worker is never
/// let go as idle.
struct InUse(Arc<Worker>);

impl InUse {
    /// Taken under the state lock, which the idle check holds too.
    fn new(worker: Arc<Worker>) -> Self {
        worker.in_use.fetch_add(1, Ordering::AcqRel);
        Self(worker)
    }
}

impl Deref for InUse {
    type Target = Arc<Worker>;

    fn deref(&self) -> &Arc<Worker> {
        &self.0
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.0.in_use.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
enum Fate {
    Live(Arc<Worker>),
    /// Its worker died. It is listed as unreachable until a client opens or
    /// subscribes to it again.
    Lost,
    /// Its worker was let go for a new one, which takes it on next use.
    Moving,
}

impl Fate {
    /// As of now: a worker whose connection is gone has lost its sessions
    /// already, before its watch forgets it.
    fn now(&self) -> Self {
        match self {
            Self::Live(worker) if worker.host.is_gone() => match worker.is_retiring() {
                true => Self::Moving,
                false => Self::Lost,
            },
            fate => fate.clone(),
        }
    }
}

struct Placed {
    folder: PathBuf,
    fate: Fate,
    /// When an open last answered with it. An end learned from what was
    /// asked before then may be of an earlier life of the session.
    opened: Instant,
    /// What a new worker resumes it with: the frame it opened with
    /// (decision 6), and the settings it has by now. A worker reads those back
    /// from no file.
    policy: Policy,
    mcp_servers: Vec<McpServerConfig>,
    config: StartConfig,
    /// What a client set, `None` for what the config says.
    workflow: Option<bool>,
    /// The key of each acked reload, and whether it was forced. The worker that
    /// took the command is gone when a client sends it again.
    reloads: HashMap<CommandKey, bool>,
    /// What the daemon took out of its last worker's queue when it was let
    /// go. A worker keeps no queue across a restart, so these are sent
    /// again in the next one.
    held: Vec<QueueItem>,
}

impl Placed {
    fn lives_on(&self, worker: WorkerId) -> bool {
        matches!(&self.fate, Fate::Live(live) if live.id == worker)
    }
}

#[derive(Default)]
struct State {
    /// The worker each folder's new sessions go to.
    folders: HashMap<PathBuf, (WorkerId, Starting)>,
    /// Every worker that answered, until its process is gone.
    workers: HashMap<WorkerId, Arc<Worker>>,
    sessions: HashMap<SessionId, Placed>,
    reviving: HashMap<SessionId, Reviving>,
    /// Clients' subscriptions, never the daemon's own.
    subscriptions: HashMap<SubscriptionId, Subscribed>,
    /// How many client subscribes of each session are under way.
    arriving: HashMap<SessionId, usize>,
    /// Subscriptions a client may still take back: its stream was dropped
    /// with no detach, or the session ended.
    left: HashMap<SubscriptionId, Left>,
    last_worker: u64,
    last_stream: u64,
    draining: bool,
    /// Set by a shutdown, after which not even held work starts a worker.
    stopped: bool,
    /// Every folder that offered each plugin provider while the daemon
    /// ran. A login that names no folder is refused once there were two,
    /// even if one is gone since, so it never lands on whichever folder
    /// happens to run.
    offered: HashMap<String, HashSet<PathBuf>>,
    /// Folders whose worker ran another version, refused until a restart
    /// rather than started and refused again on each call.
    skewed: HashMap<PathBuf, ApiError>,
}

impl State {
    fn lists(&self, folder: &Path, worker: WorkerId) -> bool {
        self.folders
            .get(folder)
            .is_some_and(|(listed, _)| *listed == worker)
    }

    fn unlist(&mut self, folder: &Path, worker: WorkerId) {
        if self.lists(folder, worker) {
            self.folders.remove(folder);
        }
    }

    /// Marks `worker` as on its way out and takes it off its folder, so nothing
    /// new reaches it. Whoever gets `true` has to [`Inner::wind_down`] it.
    fn let_go(&mut self, worker: &Worker, why: &str) -> bool {
        if worker.retiring.swap(true, Ordering::AcqRel) {
            return false;
        }
        info!(
            worker = worker.id.0,
            folder = %worker.folder.display(),
            why,
            "restarting the folder's worker"
        );
        self.unlist(&worker.folder, worker.id);
        true
    }

    /// Whether a client subscribes to the session, or is subscribing.
    fn watched(&self, session: &SessionId) -> bool {
        self.arriving.contains_key(session)
            || self
                .subscriptions
                .values()
                .any(|subscribed| subscribed.session == *session)
    }

    fn unplace(&mut self, id: &SessionId) {
        self.sessions.remove(id);
        self.subscriptions
            .retain(|_, subscribed| subscribed.session != *id);
    }

    /// The session ended on `worker`, which keeps its log for the rebind
    /// grace, so a client cut off before the end rebinds there to read it.
    /// `asked` is when whatever told of the end was asked. A session opened
    /// under the id since stays, and so does one in another worker.
    fn end(&mut self, id: &SessionId, worker: &Arc<Worker>, asked: Instant) {
        let opened = self
            .sessions
            .get(id)
            .filter(|placed| placed.lives_on(worker.id))
            .map(|placed| placed.opened);
        if opened.is_some_and(|opened| opened > asked) {
            return;
        }
        for left in self.left.values_mut() {
            if left.ending == Ending::Unknown && left.of(id, worker) {
                left.ending = Ending::Untold;
            }
        }
        if opened.is_none() {
            return;
        }
        self.sessions.remove(id);
        let ended = self
            .subscriptions
            .extract_if(|_, subscribed| subscribed.session == *id)
            .map(|(sub, subscribed)| (sub, Left::new(subscribed, worker, Ending::Untold)));
        self.left.extend(ended);
    }

    /// The sessions on `worker` that no stream tells the end of.
    fn unwatched_on(&self, worker: WorkerId) -> Vec<SessionId> {
        self.sessions
            .iter()
            .filter(|(id, placed)| placed.lives_on(worker) && !self.watched(id))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// `None` once `stream` is no longer the subscription's current one.
    fn current(&self, sub: &SubscriptionId, stream: u64) -> Option<&Subscribed> {
        self.subscriptions
            .get(sub)
            .filter(|subscribed| subscribed.stream == stream)
    }

    fn leave(&mut self, sub: &SubscriptionId, worker: &Arc<Worker>, ending: Ending) {
        if let Some(subscribed) = self.subscriptions.remove(sub) {
            self.left
                .insert(sub.clone(), Left::new(subscribed, worker, ending));
        }
    }

    fn next_stream(&mut self) -> u64 {
        self.last_stream += 1;
        self.last_stream
    }
}

/// Who needs a folder's worker. A drain opens nothing for clients, but
/// work a restart held still goes to the new worker.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    Client,
    Daemon,
}

/// A subscription's session, and which stream of it is current: a rebind
/// keeps the id, so the stream it replaced must not forget it.
struct Subscribed {
    session: SessionId,
    stream: u64,
    /// When its worker was asked for the stream.
    asked: Instant,
}

/// A subscription its client may take back from `worker` until its grace
/// ends, as the host there lets it.
struct Left {
    session: SessionId,
    stream: u64,
    worker: Arc<Worker>,
    until: Instant,
    ending: Ending,
}

/// What the daemon knows of the end of a left subscription's session.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Its stream was dropped first, so only the worker can tell whether
    /// the session ended since.
    Unknown,
    /// It ended, and the client has yet to read that.
    Untold,
    /// The client was sent the end. A silent link may still have lost it, so
    /// it may rebind, but the daemon waits for no such client.
    Told,
}

impl Left {
    fn new(subscribed: Subscribed, worker: &Arc<Worker>, ending: Ending) -> Self {
        let Subscribed {
            session, stream, ..
        } = subscribed;
        Self {
            session,
            stream,
            worker: Arc::clone(worker),
            until: Instant::now() + rebind_grace(),
            ending,
        }
    }

    fn of(&self, session: &SessionId, worker: &Worker) -> bool {
        self.session == *session && self.worker.id == worker.id
    }

    fn rebindable(&self) -> bool {
        self.until > Instant::now() && !self.worker.host.is_gone()
    }
}

struct Inner {
    spawn: Spawner,
    storage: StateDir,
    feed_capacity: usize,
    /// The built-in providers, signed in to here. The daemon loads no
    /// plugin, so a plugin's provider is signed in to by the worker of a
    /// folder that loaded it.
    logins: HostLogins,
    state: Mutex<State>,
    /// Resends of held work under way, which keep the daemon busy until
    /// the new worker queued it.
    in_transit: AtomicUsize,
}

/// Counts held work on its way to a new worker while alive.
struct InTransit<'a>(&'a AtomicUsize);

impl<'a> InTransit<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count)
    }
}

impl Drop for InTransit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What `maki serve status` shows of a worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerStatus {
    pub folder: PathBuf,
    pub pid: Option<u32>,
    pub sessions: usize,
    pub trusted: bool,
    pub retiring: bool,
}

pub struct Supervisor {
    inner: Arc<Inner>,
    _reaper: AbortOnDropHandle<()>,
}

impl Supervisor {
    /// `spawn` starts the worker of a folder. `feed_capacity` is how far a
    /// client may fall behind on a stream, as on any host.
    pub fn new(spawn: Spawner, storage: StateDir, feed_capacity: usize) -> Self {
        let logins = HostLogins::new(Arc::new(OAuthLogins::builtin(storage.clone())));
        let inner = Arc::new(Inner {
            spawn,
            storage,
            feed_capacity,
            logins,
            state: Mutex::default(),
            in_transit: AtomicUsize::new(0),
        });
        let reaper = tokio::spawn(reap(Arc::downgrade(&inner)));
        Self {
            inner,
            _reaper: AbortOnDropHandle::new(reaper),
        }
    }

    /// Opens no session from now on. Live ones go on and take commands.
    pub fn drain(&self) {
        lock(&self.inner.state).draining = true;
    }

    pub fn draining(&self) -> bool {
        lock(&self.inner.state).draining
    }

    pub fn workers(&self) -> Vec<WorkerStatus> {
        let state = lock(&self.inner.state);
        state
            .workers
            .values()
            .map(|worker| WorkerStatus {
                folder: worker.folder.clone(),
                pid: worker.pid,
                sessions: state
                    .sessions
                    .values()
                    .filter(|placed| placed.lives_on(worker.id))
                    .count(),
                trusted: worker.trusted,
                retiring: worker.is_retiring(),
            })
            .collect()
    }

    /// Whether a run is in flight, or waits on an ask, in any worker, work a
    /// restart held has yet to reach the new worker, or a client may still
    /// come back for the end of a session. A trust ask comes before any run,
    /// so it leaves its session idle and a drain never waits for someone to
    /// answer it.
    pub async fn busy(&self) -> bool {
        if self.inner.has_held_work() {
            return true;
        }
        let live = self.live().await;
        let runs = live.iter().any(|summary| {
            matches!(
                summary.state,
                Some(LiveState::Running | LiveState::RequiresAction)
            )
        });
        runs || self.inner.owes_an_end(&live)
    }

    /// [`Self::busy`] without what only a client could move on: a run that
    /// waits on an ask, and the end of a session.
    pub async fn running(&self) -> bool {
        self.inner.has_held_work()
            || self
                .live()
                .await
                .iter()
                .any(|summary| summary.state == Some(LiveState::Running))
    }

    /// Whether no worker runs a session, no held work waits for one and no
    /// client may come back for the end of one.
    pub async fn idle(&self) -> bool {
        if self.inner.has_held_work() {
            return false;
        }
        let live = self.live().await;
        live.iter()
            .all(|summary| summary.state == Some(LiveState::Unreachable))
            && !self.inner.owes_an_end(&live)
    }

    /// Ends every worker. Each closes its sessions, which saves them, and
    /// one still running after the grace period is killed.
    pub async fn shutdown(&self) {
        let workers: Vec<Arc<Worker>> = {
            let mut state = lock(&self.inner.state);
            state.draining = true;
            state.stopped = true;
            state.folders.clear();
            state.workers.values().cloned().collect()
        };
        for worker in &workers {
            worker.host.hang_up();
        }
        let exited = join_all(workers.iter().map(|worker| worker.host.gone()));
        if timeout(SHUTDOWN_GRACE, exited).await.is_err() {
            warn!(grace = ?SHUTDOWN_GRACE, "maki serve workers outlived shutdown, killing them");
            let killed = workers
                .iter()
                .filter(|worker| !worker.host.is_gone())
                .map(|worker| worker.kill());
            join_all(killed).await;
        }
    }

    async fn live(&self) -> Vec<SessionSummary> {
        self.list(live_only()).await.unwrap_or_default()
    }
}

impl Inner {
    /// The folder's worker, started on first use. A start that failed is
    /// forgotten, so the next call tries again, and so is a worker that died
    /// or was let go before the call could hold it, once.
    async fn worker(self: &Arc<Self>, folder: &Path, caller: Caller) -> Result<InUse, ApiError> {
        let first = self.listed_worker(folder, caller).await?;
        if let Some(held) = self.hold(folder, &first) {
            return Ok(held);
        }
        self.unlist(folder, first.id);
        let second = self.listed_worker(folder, caller).await?;
        self.hold(folder, &second)
            .ok_or_else(|| naming(folder, transport(WENT_AWAY)))
    }

    async fn listed_worker(
        self: &Arc<Self>,
        folder: &Path,
        caller: Caller,
    ) -> Result<Arc<Worker>, ApiError> {
        let (id, starting) = {
            let mut state = lock(&self.state);
            if state.stopped || (state.draining && caller == Caller::Client) {
                return Err(transport(DRAINING));
            }
            if let Some(refused) = state.skewed.get(folder) {
                return Err(refused.clone());
            }
            match state.folders.get(folder) {
                Some(entry) => entry.clone(),
                None => {
                    state.last_worker += 1;
                    let id = WorkerId(state.last_worker);
                    let starting = start(Arc::downgrade(self), id, folder.to_path_buf())
                        .boxed()
                        .shared();
                    state
                        .folders
                        .insert(folder.to_path_buf(), (id, starting.clone()));
                    (id, starting)
                }
            }
        };
        let started = starting.await;
        if started.is_err() {
            self.unlist(folder, id);
        }
        started
    }

    /// Under the state lock, so the idle check never lets go of a worker a
    /// call holds: it must still serve the folder and be up.
    fn hold(&self, folder: &Path, worker: &Arc<Worker>) -> Option<InUse> {
        let state = lock(&self.state);
        (state.lists(folder, worker.id) && !worker.host.is_gone())
            .then(|| InUse::new(Arc::clone(worker)))
    }

    /// [`Self::worker`], or a new one if the folder's trust changed since
    /// it started: trust never changes inside a process (decision 10).
    async fn current_worker(
        self: &Arc<Self>,
        folder: &Path,
        caller: Caller,
    ) -> Result<InUse, ApiError> {
        let worker = self.worker(folder, caller).await?;
        if !self.retire_if_trust_moved(&worker).await {
            return Ok(worker);
        }
        self.worker(folder, caller).await
    }

    /// Lets `worker` go if the store's trust differs from the one it chose,
    /// which a `maki trust` change or an answer to a trust ask may cause.
    /// Returns whether it did.
    async fn retire_if_trust_moved(self: &Arc<Self>, worker: &Arc<Worker>) -> bool {
        let moved = trusted(&self.storage, &worker.folder).await != worker.trusted;
        if moved {
            self.retire(worker).await;
        }
        moved
    }

    /// Forgets the sessions that ended with no client there to be told,
    /// which would hold their worker for good. Only the worker knows of
    /// them, so it is asked.
    async fn forget_ended(&self, worker: &Arc<Worker>) {
        let asked = Instant::now();
        let unwatched = lock(&self.state).unwatched_on(worker.id);
        if unwatched.is_empty() {
            return;
        }
        let Some(live) = worker.live_sessions().await else {
            return;
        };
        let mut state = lock(&self.state);
        // Its sessions leave it to move to the next worker, and none ended.
        if worker.is_retiring() {
            return;
        }
        for id in &unwatched {
            if !live.contains(id) && !state.watched(id) {
                state.end(id, worker, asked);
            }
        }
    }

    /// The workers that ran no session, kept no ended one's log for a
    /// rebind and served no call for [`IDLE_WORKER_GRACE`], taken off their
    /// folder so nothing new reaches them. `idle_since` carries what earlier
    /// checks saw.
    fn idle_workers(&self, idle_since: &mut HashMap<WorkerId, Instant>) -> Vec<Arc<Worker>> {
        let mut state = lock(&self.state);
        state.left.retain(|_, left| left.rebindable());
        let busy: HashSet<WorkerId> = state
            .sessions
            .values()
            .filter_map(|placed| match &placed.fate {
                Fate::Live(worker) => Some(worker.id),
                _ => None,
            })
            .chain(state.left.values().map(|left| left.worker.id))
            .collect();
        let idle: Vec<Arc<Worker>> = state
            .workers
            .values()
            .filter(|worker| !busy.contains(&worker.id))
            .filter(|worker| worker.in_use.load(Ordering::Acquire) == 0)
            .filter(|worker| !worker.host.is_gone())
            .cloned()
            .collect();
        idle_since.retain(|id, _| idle.iter().any(|worker| worker.id == *id));
        let now = Instant::now();
        let expired: Vec<Arc<Worker>> = idle
            .into_iter()
            .filter(|worker| {
                let since = *idle_since.entry(worker.id).or_insert(now);
                now.duration_since(since) >= IDLE_WORKER_GRACE
            })
            .collect();
        for worker in &expired {
            idle_since.remove(&worker.id);
            state.unlist(&worker.folder, worker.id);
        }
        expired
    }

    /// For a trust that changed, unless the worker is on its way out already.
    async fn retire(self: &Arc<Self>, worker: &Arc<Worker>) {
        let is_first = lock(&self.state).let_go(worker, TRUST_CHANGED);
        if is_first {
            Arc::clone(self).wind_down(Arc::clone(worker)).await;
        }
    }

    /// New sessions of the folder go to a new worker. This one winds down,
    /// saving its sessions, which the new one resumes. Their queues are
    /// taken first, since the worker saves none. What a client watches is
    /// sent to the new one at once, and the rest is dropped.
    async fn wind_down(self: Arc<Self>, worker: Arc<Worker>) {
        let _in_transit = InTransit::new(&self.in_transit);
        // A send that passed its check before the swap may still be queueing
        // an item, which must be in the queue taken below.
        if timeout(SENDS_WAIT, worker.sends.write()).await.is_err() {
            warn!(
                worker = worker.id.0,
                wait = ?SENDS_WAIT,
                "commands to the let go worker still in flight"
            );
        }
        // Read before the takes, which end the clients' streams.
        let sessions: Vec<(SessionId, bool)> = {
            let state = lock(&self.state);
            state
                .sessions
                .iter()
                .filter(|(_, placed)| placed.lives_on(worker.id))
                .map(|(id, _)| (id.clone(), state.watched(id)))
                .collect()
        };
        // At once, so a worker that hangs costs one wait and not one per session.
        let takes = sessions.into_iter().map(async |(id, watched)| {
            let Taken { queue, view } = take_queue(&worker, &id).await;
            let mut state = lock(&self.state);
            let Some(placed) = state.sessions.get_mut(&id) else {
                return;
            };
            placed.settle(&view);
            if watched {
                placed.held.extend(queue);
            } else if !queue.is_empty() {
                info!(session = %id, dropped = queue.len(), "{UNWATCHED}");
            }
        });
        join_all(takes).await;
        worker.host.hang_up();
        tokio::spawn(Arc::clone(&self).carry_held(worker));
    }

    /// Makes sure that `retired` goes, or its clients would read streams that
    /// never end. Then sends what it still queued to the worker that replaces it,
    /// under a subscription of the daemon's own, for each session a client still
    /// watches. A drain or idle stop waits while anything is held. Boxed, since
    /// bringing a session back may let a worker go again, which spawns this.
    fn carry_held(self: Arc<Self>, retired: Arc<Worker>) -> BoxFuture<'static, ()> {
        async move {
            retired.wound_down().await;
            let sessions: Vec<SessionId> = lock(&self.state)
                .sessions
                .iter()
                .filter(|(_, placed)| placed.folder == retired.folder && !placed.held.is_empty())
                .map(|(id, _)| id.clone())
                .collect();
            for session in sessions {
                if !self.keep_held_if_watched(&session) {
                    continue;
                }
                if let Err(error) = self.carry(&session).await {
                    warn!(%session, %error, "held items wait for the session's next subscriber");
                    // Whoever watched as this began may have left since.
                    self.keep_held_if_watched(&session);
                }
            }
        }
        .boxed()
    }

    async fn carry(self: &Arc<Self>, session: &SessionId) -> Result<(), ApiError> {
        let worker = self.routed(session, Caller::Daemon).await?;
        // The stream is held until the detach, so the worker never takes
        // its drop for the end of the subscription.
        let Subscription { id, events, .. } = worker.host.subscribe(reader(session)).await?;
        self.resend_held(&worker, session, &id).await;
        let detached = worker.host.detach(&id).await;
        drop(events);
        detached
    }

    /// Drops what the session's last worker held unless a client
    /// subscribes to it or is subscribing, so a prompt never runs once its
    /// client left with nobody watching. Returns whether one does.
    fn keep_held_if_watched(&self, session: &SessionId) -> bool {
        let mut state = lock(&self.state);
        if state.watched(session) {
            return true;
        }
        if let Some(placed) = state.sessions.get_mut(session)
            && !placed.held.is_empty()
        {
            let dropped = mem::take(&mut placed.held);
            info!(%session, dropped = dropped.len(), "{UNWATCHED}");
        }
        false
    }

    /// Whether a restart took work that no worker queued again yet.
    fn has_held_work(&self) -> bool {
        self.in_transit.load(Ordering::Acquire) > 0
            || lock(&self.state)
                .sessions
                .values()
                .any(|placed| !placed.held.is_empty())
    }

    fn unlist(&self, folder: &Path, worker: WorkerId) {
        lock(&self.state).unlist(folder, worker);
    }

    /// Its sessions stay known, so a client sees them unreachable, or
    /// moving if it was let go, and the next use brings them back.
    fn forget(&self, worker: &Worker) {
        let retiring = worker.is_retiring();
        let mut state = lock(&self.state);
        state.unlist(&worker.folder, worker.id);
        state.workers.remove(&worker.id);
        state.left.retain(|_, left| left.worker.id != worker.id);
        let mut displaced = HashSet::new();
        for (id, placed) in &mut state.sessions {
            if placed.lives_on(worker.id) {
                placed.fate = if retiring { Fate::Moving } else { Fate::Lost };
                displaced.insert(id.clone());
            }
        }
        state
            .subscriptions
            .retain(|_, subscribed| !displaced.contains(&subscribed.session));
        drop(state);
        if retiring {
            info!(
                worker = worker.id.0,
                sessions = displaced.len(),
                "maki serve worker let go"
            );
        } else {
            warn!(
                worker = worker.id.0,
                folder = %worker.folder.display(),
                sessions = displaced.len(),
                "maki serve worker died"
            );
        }
    }

    /// A `Resume` of a session live on `worker` returns it as it runs, so
    /// only its first open sets what a new worker resumes it with. What an
    /// earlier worker held stays until it is sent again.
    fn place(
        &self,
        id: &SessionId,
        worker: &Arc<Worker>,
        policy: Policy,
        mcp_servers: Vec<McpServerConfig>,
        config: StartConfig,
    ) {
        let mut state = lock(&self.state);
        let opened = Instant::now();
        if let Some(placed) = state.sessions.get_mut(id)
            && placed.lives_on(worker.id)
        {
            placed.opened = opened;
            return;
        }
        let (held, reloads) = state
            .sessions
            .remove(id)
            .map(|placed| (placed.held, placed.reloads))
            .unwrap_or_default();
        let placed = Placed {
            folder: worker.folder.clone(),
            fate: Fate::Live(Arc::clone(worker)),
            opened,
            policy,
            mcp_servers,
            config,
            workflow: None,
            reloads,
            held,
        };
        state.sessions.insert(id.clone(), placed);
    }

    /// Sends what the session's last worker held again, as `sub`'s and
    /// under the keys it was first sent with, while a client watches the
    /// session. That worker's subscriptions went with it, so whoever comes
    /// first, the daemon or a client, takes them.
    async fn resend_held(&self, worker: &Worker, session: &SessionId, sub: &SubscriptionId) {
        // A worker on its way out leaves them for the next one, and a reload that
        // finds nothing at work waits for what is sent here.
        let _sending = worker.sends.read().await;
        if worker.is_retiring() || !self.keep_held_if_watched(session) {
            return;
        }
        let _in_transit = InTransit::new(&self.in_transit);
        let held = match lock(&self.state).sessions.get_mut(session) {
            Some(placed) => mem::take(&mut placed.held),
            None => return,
        };
        for QueueItem {
            id, work, steer, ..
        } in held
        {
            let Some(command) = requeued(work, steer) else {
                continue;
            };
            if let Err(error) = worker.host.send(sub, CommandKey(id.0), command).await {
                warn!(%session, %error, "an item the last worker held was not queued again");
            }
        }
    }

    fn unplace(&self, id: &SessionId) {
        lock(&self.state).unplace(id);
    }

    fn end(&self, id: &SessionId, worker: &Arc<Worker>, asked: Instant) {
        lock(&self.state).end(id, worker, asked);
    }

    /// Whether a client may still come back for the end of a session it was
    /// cut off from. `live` is what the workers run now, which tells for a
    /// session no stream here watched to its end.
    fn owes_an_end(&self, live: &[SessionSummary]) -> bool {
        lock(&self.state)
            .left
            .values()
            .filter(|left| left.rebindable() && !left.worker.is_retiring())
            .any(|left| match left.ending {
                Ending::Unknown => live.iter().all(|summary| summary.id != left.session),
                Ending::Untold => true,
                Ending::Told => false,
            })
    }

    /// The worker that keeps the log of the session `sub` was cut off from,
    /// if it ended there, wherever its id runs since.
    async fn log_keeper(&self, session: &SessionId, sub: &SubscriptionId) -> Option<Arc<Worker>> {
        let (worker, ending) = {
            let state = lock(&self.state);
            let left = state
                .left
                .get(sub)
                .filter(|left| left.session == *session && left.rebindable())?;
            (Arc::clone(&left.worker), left.ending)
        };
        if ending == Ending::Unknown {
            let asked = Instant::now();
            if worker.live_sessions().await?.contains(session) {
                return None;
            }
            self.end(session, &worker, asked);
        }
        Some(worker)
    }

    /// The rest of an ended session's log, for a client cut off from it.
    /// `None` sends the request on to wherever the session runs. The client
    /// lost an end it was sent, so it is owed one again.
    async fn rebind_ended(self: &Arc<Self>, req: &SubscribeRequest) -> Option<Subscription> {
        let rebind = req.rebind.as_ref()?;
        let worker = self.log_keeper(&req.session, rebind).await?;
        let rest = match worker.host.subscribe(req.clone()).await {
            Ok(rest) if rest.id == *rebind => rest,
            answered => {
                // The log is gone, so no end is left to wait for. A session
                // resumed there since may have answered instead.
                lock(&self.state).left.remove(rebind);
                if let Ok(resumed) = answered {
                    let _ = worker.host.detach(&resumed.id).await;
                }
                return None;
            }
        };
        let stream = {
            let mut state = lock(&self.state);
            let stream = state.next_stream();
            if let Some(left) = state.left.get_mut(rebind) {
                left.stream = stream;
                left.ending = Ending::Untold;
            }
            stream
        };
        Some(self.follow(rest, &worker, req.session.clone(), stream))
    }

    fn follow(
        self: &Arc<Self>,
        subscription: Subscription,
        worker: &Arc<Worker>,
        session: SessionId,
        stream: u64,
    ) -> Subscription {
        let watch = StreamWatch {
            inner: Arc::downgrade(self),
            worker: Arc::downgrade(worker),
            session,
            sub: subscription.id.clone(),
            stream,
        };
        Subscription {
            events: watched(subscription.events, worker, watch),
            ..subscription
        }
    }

    fn fate(&self, id: &SessionId) -> Option<Fate> {
        lock(&self.state)
            .sessions
            .get(id)
            .map(|placed| placed.fate.now())
    }

    /// A subscription's session and its worker. `None` once that worker went
    /// away, which took the subscription with it.
    fn subscribed(
        &self,
        sub: &SubscriptionId,
    ) -> Result<(SessionId, Option<Arc<Worker>>), ApiError> {
        let state = lock(&self.state);
        let Subscribed { session, .. } = state
            .subscriptions
            .get(sub)
            .ok_or_else(|| not_subscribed(sub))?;
        let worker = match state.sessions.get(session).map(|placed| placed.fate.now()) {
            Some(Fate::Live(worker)) => Some(worker),
            _ => None,
        };
        Ok((session.clone(), worker))
    }

    /// The worker that runs `id`, bringing it back in a new one if its own
    /// went away, is on its way out or no longer runs under the trust the store
    /// holds.
    async fn routed(
        self: &Arc<Self>,
        id: &SessionId,
        caller: Caller,
    ) -> Result<Arc<Worker>, ApiError> {
        match self.fate(id) {
            Some(Fate::Live(worker))
                if !worker.is_retiring() && !self.retire_if_trust_moved(&worker).await =>
            {
                Ok(worker)
            }
            Some(_) => self.revive(id, caller).await,
            None => Err(self.unknown(id).await),
        }
    }

    /// Joins the session's revive under way, or starts one. The daemon's
    /// carry and a client back at once must not both open it. A drain
    /// refuses a client here, and the revive itself serves both callers.
    async fn revive(
        self: &Arc<Self>,
        id: &SessionId,
        caller: Caller,
    ) -> Result<Arc<Worker>, ApiError> {
        let reviving = {
            let mut state = lock(&self.state);
            if state.draining && caller == Caller::Client {
                return Err(transport(DRAINING));
            }
            let inner = Arc::clone(self);
            let session = id.clone();
            state
                .reviving
                .entry(id.clone())
                .or_insert_with(|| {
                    async move {
                        let revived = inner.bring_back(&session).await;
                        lock(&inner.state).reviving.remove(&session);
                        revived
                    }
                    .boxed()
                    .shared()
                })
                .clone()
        };
        reviving.await
    }

    /// Opens the session in its folder's current worker, once the worker
    /// it last ran on is gone and let go of its claim.
    async fn bring_back(self: &Arc<Self>, id: &SessionId) -> Result<Arc<Worker>, ApiError> {
        let (folder, policy, mcp_servers, config, workflow, last) = {
            let state = lock(&self.state);
            let placed = state.sessions.get(id).ok_or_else(|| ended(id))?;
            // A caller that read its fate before the last revive ended.
            if let Fate::Live(worker) = placed.fate.now()
                && !worker.is_retiring()
            {
                return Ok(worker);
            }
            let last = match &placed.fate {
                Fate::Live(worker) => Some(Arc::clone(worker)),
                Fate::Lost | Fate::Moving => None,
            };
            (
                placed.folder.clone(),
                placed.policy.clone(),
                placed.mcp_servers.clone(),
                placed.config.clone(),
                placed.workflow,
                last,
            )
        };
        if let Some(last) = last {
            last.wound_down().await;
        }
        self.claim_released(id).await;
        let worker = self.current_worker(&folder, Caller::Daemon).await?;
        let resume = |config| OpenSession::Resume {
            id: id.clone(),
            cwd: Some(folder.clone()),
            policy: policy.clone(),
            config,
            mcp_servers: mcp_servers.clone(),
        };
        match settings::open(&worker, &config, resume).await {
            // It ran nothing, so it was never stored, like one that waited
            // on its trust ask: it starts again under its id.
            Err(ApiError::NotFound { .. }) => {
                let again = |config| OpenSession::New {
                    id: Some(id.clone()),
                    cwd: folder.clone(),
                    policy: policy.clone(),
                    config,
                    mcp_servers: mcp_servers.clone(),
                };
                match settings::open(&worker, &config, again).await {
                    // A client's open of its id was first.
                    Ok(_)
                    | Err(ApiError::Rejected {
                        code: RejectCode::SessionExists,
                        ..
                    }) => {}
                    Err(error) => return Err(error),
                }
            }
            opened => {
                opened?;
            }
        }
        if let Some(on) = workflow
            && let Err(error) = settings::set_workflow(&worker, id, on).await
        {
            warn!(session = %id, %error, "the session lost its workflow setting");
        }
        if let Some(placed) = lock(&self.state).sessions.get_mut(id) {
            placed.fate = Fate::Live(Arc::clone(&*worker));
            placed.opened = Instant::now();
        }
        info!(session = %id, folder = %worker.folder.display(), "session resumed in a new worker");
        Ok(Arc::clone(&*worker))
    }

    /// A worker's connection may be gone before its process exits, or
    /// before its sessions save and let go of their claims, and the next
    /// worker would find the session open elsewhere.
    async fn claim_released(&self, id: &SessionId) {
        let Ok(reference) = session_ref(id) else {
            return;
        };
        let session = reference.id();
        let mut checks = interval(CLAIM_POLL);
        let released = async {
            loop {
                checks.tick().await;
                let storage = self.storage.clone();
                let held = spawn_blocking(move || SessionClaim::is_held(session, &storage))
                    .await
                    .unwrap_or_default();
                if !held {
                    return;
                }
            }
        };
        if timeout(CLAIM_WAIT, released).await.is_err() {
            warn!(
                session = %id,
                wait = ?CLAIM_WAIT,
                "the session's claim is still held, opening it anyway"
            );
        }
    }

    /// Where a session runs that names no folder: where it runs now, or ran
    /// last.
    async fn folder_of_session(&self, id: &SessionId) -> Result<PathBuf, ApiError> {
        let placed = lock(&self.state)
            .sessions
            .get(id)
            .map(|placed| placed.folder.clone());
        if let Some(folder) = placed {
            return Ok(folder);
        }
        let reference = session_ref(id)?;
        let storage = self.storage.clone();
        let stored = spawn_blocking(move || StoredSession::read_only(reference.id(), &storage))
            .await
            .map_err(|e| internal(&e))?
            .map_err(|e| storage_error(id, &e))?;
        folder_of(Path::new(&stored.cwd))
    }

    /// What a session no worker runs is: ended if stored, else nothing.
    async fn unknown(&self, id: &SessionId) -> ApiError {
        let Ok(reference) = session_ref(id) else {
            return not_found(id);
        };
        let storage = self.storage.clone();
        let stored = spawn_blocking(move || StoredSession::exists(reference.id(), &storage))
            .await
            .unwrap_or_default();
        match stored {
            true => ended(id),
            false => not_found(id),
        }
    }

    fn running(&self) -> Vec<Arc<Worker>> {
        lock(&self.state)
            .workers
            .values()
            .filter(|worker| !worker.host.is_gone())
            .cloned()
            .collect()
    }

    fn providers(&self) -> Vec<LoginProvider> {
        let mut providers = self.logins.providers();
        for worker in self.running() {
            for provider in worker.host.info().logins {
                if providers.iter().all(|known| known.id != provider.id) {
                    providers.push(provider);
                }
            }
        }
        providers
    }

    /// `None` signs in here. A plugin's provider signs in on the worker of
    /// the folder `cwd` names, started if need be. Without one it goes to
    /// the one folder that ever offered it, if that runs now. Folders load
    /// plugins of their own, so one folder's provider never answers a
    /// login meant for another's.
    async fn login_host(
        self: &Arc<Self>,
        provider: &str,
        cwd: Option<&Path>,
    ) -> Result<Option<InUse>, ApiError> {
        if self.logins.providers().iter().any(|own| own.id == provider) {
            return Ok(None);
        }
        if let Some(cwd) = cwd {
            let worker = self
                .current_worker(&folder_of(cwd)?, Caller::Client)
                .await?;
            return match worker.offers(provider) {
                true => Ok(Some(worker)),
                false => Err(no_login(provider)),
            };
        }
        let state = lock(&self.state);
        if let Some(folders) = state.offered.get(provider)
            && folders.len() > 1
        {
            return Err(ambiguous_login(provider, folders));
        }
        // The listed workers only: one taken off its folder is being let go.
        let offering: Vec<&Arc<Worker>> = state
            .folders
            .values()
            .filter_map(|(id, _)| state.workers.get(id))
            .filter(|worker| !worker.host.is_gone() && !worker.is_retiring())
            .filter(|worker| worker.offers(provider))
            .collect();
        match offering.as_slice() {
            [] => Err(no_login(provider)),
            [worker] => Ok(Some(InUse::new(Arc::clone(worker)))),
            several => Err(ambiguous_login(
                provider,
                several.iter().map(|worker| &worker.folder),
            )),
        }
    }

    async fn stored(&self, cwd: Option<PathBuf>) -> Result<Vec<SessionSummary>, ApiError> {
        let storage = self.storage.clone();
        let cwd = cwd.map(|cwd| cwd.to_string_lossy().into_owned());
        let stored = spawn_blocking(move || match cwd {
            Some(cwd) => StoredSession::list(&cwd, &storage),
            None => StoredSession::list_all(&storage),
        })
        .await
        .map_err(|e| internal(&e))?
        .map_err(|e| internal(&e))?;
        Ok(stored
            .into_iter()
            .map(|stored| SessionSummary {
                id: SessionId(stored.id.to_string()),
                cwd: PathBuf::from(stored.cwd),
                title: Some(stored.title),
                updated_at: Some(stored.updated_at.saturating_mul(MS_PER_SECOND)),
                state: None,
                needs_input: false,
            })
            .collect())
    }
}

/// Spawns the worker and waits until it answers, then watches it until it
/// is gone.
async fn start(inner: Weak<Inner>, id: WorkerId, folder: PathBuf) -> Result<Arc<Worker>, ApiError> {
    let inner = inner.upgrade().ok_or_else(|| ApiError::Internal {
        message: SHUT_DOWN.into(),
    })?;
    let child = (inner.spawn)(&folder).map_err(|e| ApiError::Internal {
        message: format!("{} {SPAWN_FAILED}: {e}", agent_name(&folder)),
    })?;
    let Supervised {
        stdin,
        stdout,
        exit,
        pid,
        process,
    } = supervise(child);
    let host = RemoteHost::single(
        agent_name(&folder),
        stdout,
        stdin,
        exit,
        WORKER_START,
        inner.feed_capacity,
    )
    .await
    .map_err(|e| naming(&folder, e))?;
    let info = host.info();
    if info.version != VERSION {
        let refused = skewed(&folder, &info.version);
        lock(&inner.state).skewed.insert(folder, refused.clone());
        return Err(refused);
    }
    let own = inner.logins.providers();
    // What the worker chose, not what the store says now: an answer given
    // while it started must still restart it.
    let trusted = info.trusted.unwrap_or_default();
    let worker = Arc::new(Worker {
        id,
        folder,
        host,
        pid,
        trusted,
        retiring: Arc::default(),
        in_use: AtomicUsize::new(0),
        sends: RwLock::new(()),
        process,
    });
    {
        let mut state = lock(&inner.state);
        let plugins = info
            .logins
            .iter()
            .filter(|provider| own.iter().all(|built_in| built_in.id != provider.id));
        for provider in plugins {
            let folders = state.offered.entry(provider.id.clone()).or_default();
            folders.insert(worker.folder.clone());
        }
        state.workers.insert(id, Arc::clone(&worker));
    }
    tokio::spawn(watch(Arc::downgrade(&inner), Arc::clone(&worker)));
    info!(
        worker = id.0,
        folder = %worker.folder.display(),
        ?pid,
        trusted,
        "started maki serve worker"
    );
    Ok(worker)
}

/// Lets each worker that stayed idle past its grace go, once the sessions
/// that ended unheard no longer count as run by it.
async fn reap(inner: Weak<Inner>) {
    let mut checks = interval(IDLE_WORKER_POLL);
    let mut idle_since = HashMap::new();
    loop {
        checks.tick().await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let running = inner.running();
        join_all(running.iter().map(|worker| inner.forget_ended(worker))).await;
        for worker in inner.idle_workers(&mut idle_since) {
            info!(
                worker = worker.id.0,
                folder = %worker.folder.display(),
                grace = ?IDLE_WORKER_GRACE,
                "maki serve worker ran no session, letting it go"
            );
            worker.host.hang_up();
        }
    }
}

async fn watch(inner: Weak<Inner>, worker: Arc<Worker>) {
    worker.host.gone().await;
    if let Some(inner) = inner.upgrade() {
        inner.forget(&worker);
    }
}

async fn trusted(storage: &StateDir, folder: &Path) -> bool {
    let (storage, folder) = (storage.clone(), folder.to_path_buf());
    spawn_blocking(move || {
        project::resolve(&storage, &folder, TrustMode::Consult)
            .project_config
            .is_trusted()
    })
    .await
    .unwrap_or_default()
}

/// What a session leaves in a worker being let go.
#[derive(Default)]
struct Taken {
    queue: Vec<QueueItem>,
    view: SessionView,
}

/// Takes `session`'s queue out of a worker being let go. Only the items
/// whose removal it accepted come back: one it refuses already went to a
/// run, and must not run again in the next worker.
async fn take_queue(worker: &Worker, session: &SessionId) -> Taken {
    let mut taken = Taken::default();
    // `taken` lives outside the wait, so what was removed before it ran
    // out is never lost.
    let taking = timeout(LIST_WAIT, take_into(worker, session, &mut taken)).await;
    let failed = match taking {
        Ok(Ok(())) => return taken,
        Ok(Err(error)) => error,
        Err(_) => transport(QUEUE_KEPT),
    };
    warn!(
        %session,
        folder = %worker.folder.display(),
        error = %failed,
        taken = taken.queue.len(),
        "could not take the whole queue of the session"
    );
    taken
}

/// Reads the queue by a subscription that attends nothing, removes each
/// item from it, and leaves.
async fn take_into(
    worker: &Worker,
    session: &SessionId,
    taken: &mut Taken,
) -> Result<(), ApiError> {
    let (id, events, view) = read(worker, session).await?;
    taken.view = view;
    for item in taken.view.queue.clone() {
        let key = CommandKey(format!("{TAKE_KEY}{}", item.id.0));
        let remove = Command::QueueRemove {
            item: item.id.clone(),
        };
        match worker.host.send(&id, key, remove).await {
            Ok(_) => taken.queue.push(item),
            Err(error) => {
                info!(
                    %session,
                    item = %item.id.0,
                    %error,
                    "the let go worker kept the item, not carrying it"
                );
            }
        }
    }
    let detached = worker.host.detach(&id).await;
    drop(events);
    detached
}

/// The session as it is now, by a subscription that is the caller's to detach. Its
/// stream has to be held until then, or the worker takes the drop for its end.
async fn read(
    worker: &Worker,
    session: &SessionId,
) -> Result<(SubscriptionId, EventStream, SessionView), ApiError> {
    let Subscription { id, mut events, .. } = worker.host.subscribe(reader(session)).await?;
    let mut view = SessionView::default();
    loop {
        match events.next().await {
            Some(event) if matches!(event.event, SessionEvent::ReplayComplete) => break,
            Some(event) => view.apply(&event),
            None => return Err(transport(NOT_CAUGHT_UP)),
        }
    }
    Ok((id, events, view))
}

/// Answers no ask, so reading a session never takes one from its clients.
fn reader(session: &SessionId) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber: Subscriber {
            attendance: Attendance::Unattended,
            asks: AskKinds::default(),
            ui: UiSupport::default(),
            client: ClientInfo {
                name: DAEMON_CLIENT.into(),
                version: VERSION.into(),
                kind: ClientKind::Acp,
            },
        },
        resume: None,
        rebind: None,
    }
}

/// The command that queues `work` again as it was first sent.
fn requeued(work: QueuedWork, steer: bool) -> Option<Command> {
    match work {
        QueuedWork::Prompt { input, .. } if steer => Some(Command::Steer { input }),
        QueuedWork::Prompt { input, .. } => Some(Command::Prompt { input }),
        QueuedWork::Compact { instructions } => Some(Command::Compact { instructions }),
        QueuedWork::Unknown(_) => None,
    }
}

/// A stream of a retiring worker ends before its `SessionEnded`, as after a
/// lost connection, so its client subscribes again and the session moves.
/// It ends before the daemon's taking of the queue too, which a client
/// must not read as its prompts dropped: they go on in the next worker.
/// A session that ended for real is forgotten but for the worker that keeps
/// its log.
fn watched(events: EventStream, worker: &Worker, watch: StreamWatch) -> EventStream {
    let retiring = Arc::clone(&worker.retiring);
    let mut caught_up = false;
    let events = events
        .take_while(move |event| ready(!(retiring.load(Ordering::Acquire) && left_behind(event))))
        .inspect(move |event| {
            caught_up |= matches!(event.event, SessionEvent::ReplayComplete);
            if ended_session(event) {
                watch.told_the_end(caught_up);
            }
        });
    Box::pin(events)
}

/// Follows one stream of a client's subscription. Once the stream is
/// dropped the subscription takes no command, and unless it was detached
/// its client may take it back. A rebind that made another stream current
/// leaves this one nothing to say.
struct StreamWatch {
    inner: Weak<Inner>,
    /// Weak, so a stream its client never drops holds no worker.
    worker: Weak<Worker>,
    session: SessionId,
    sub: SubscriptionId,
    stream: u64,
}

impl StreamWatch {
    /// An end within the catch-up is of a log that ended before the
    /// subscribe, so it says nothing of what runs under the session's id now.
    fn told_the_end(&self, caught_up: bool) {
        let (Some(inner), Some(worker)) = (self.inner.upgrade(), self.worker.upgrade()) else {
            return;
        };
        let mut state = lock(&inner.state);
        let asked = state
            .current(&self.sub, self.stream)
            .map(|subscribed| subscribed.asked);
        if let Some(asked) = asked {
            if caught_up {
                state.end(&self.session, &worker, asked);
            }
            state.leave(&self.sub, &worker, Ending::Told);
        }
        if let Some(left) = state.left.get_mut(&self.sub)
            && left.stream == self.stream
        {
            left.ending = Ending::Told;
        }
    }
}

impl Drop for StreamWatch {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut state = lock(&inner.state);
        if state.current(&self.sub, self.stream).is_none() {
            return;
        }
        let worker = self
            .worker
            .upgrade()
            .filter(|worker| !worker.is_retiring() && !worker.host.is_gone());
        match worker {
            Some(worker) => state.leave(&self.sub, &worker, Ending::Unknown),
            None => {
                state.subscriptions.remove(&self.sub);
            }
        }
    }
}

/// A client's subscribe under way, which watches its session until it is
/// subscribed or gave up. One that gave up leaves nobody to carry what the
/// last worker held to.
struct Arriving<'a> {
    inner: &'a Inner,
    session: SessionId,
}

impl<'a> Arriving<'a> {
    fn new(inner: &'a Inner, session: &SessionId) -> Self {
        *lock(&inner.state)
            .arriving
            .entry(session.clone())
            .or_default() += 1;
        Self {
            inner,
            session: session.clone(),
        }
    }
}

impl Drop for Arriving<'_> {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.inner.state);
            if let Some(count) = state.arriving.get_mut(&self.session) {
                *count -= 1;
                if *count == 0 {
                    state.arriving.remove(&self.session);
                }
            }
        }
        self.inner.keep_held_if_watched(&self.session);
    }
}

fn ended_session(event: &Sequenced) -> bool {
    event.origin.is_none() && matches!(event.event, SessionEvent::SessionEnded { .. })
}

/// What a let go worker's client must not fold.
fn left_behind(event: &Sequenced) -> bool {
    let taken = matches!(
        event.event,
        SessionEvent::ItemDropped {
            reason: DropReason::Removed,
            ..
        }
    );
    taken || ended_session(event)
}

#[async_trait]
impl SessionApi for Supervisor {
    /// A session runs in the worker of its canonical folder, which is the
    /// `cwd` the worker gets.
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        let inner = &self.inner;
        match req {
            OpenSession::New {
                id,
                cwd,
                policy,
                config,
                mcp_servers,
            } => {
                let folder = folder_of(&cwd)?;
                let worker = inner.current_worker(&folder, Caller::Client).await?;
                let request = OpenSession::New {
                    id,
                    cwd: folder,
                    policy: policy.clone(),
                    config: config.clone(),
                    mcp_servers: mcp_servers.clone(),
                };
                let info = worker.host.open(request).await?;
                inner.place(&info.id, &worker, policy, mcp_servers, config);
                Ok(served(info))
            }
            OpenSession::Resume {
                id,
                cwd,
                policy,
                config,
                mcp_servers,
            } => {
                // One that ended unheard starts anew, with what this open says.
                if let Some(Fate::Live(worker)) = inner.fate(&id) {
                    inner.forget_ended(&worker).await;
                }
                // One placed here comes back by the revive its other callers
                // share, with the frame it first opened with (decision 6).
                if inner.fate(&id).is_some() {
                    let worker = inner.routed(&id, Caller::Client).await?;
                    // One that ended unheard may be forgotten meanwhile, and
                    // the worker must not go as idle before it is back.
                    let _in_use = inner.hold(&worker.folder, &worker);
                    let request = OpenSession::Resume {
                        id,
                        cwd,
                        policy: policy.clone(),
                        config: config.clone(),
                        mcp_servers: mcp_servers.clone(),
                    };
                    let info = worker.host.open(request).await?;
                    inner.place(&info.id, &worker, policy, mcp_servers, config);
                    return Ok(served(info));
                }
                let folder = match &cwd {
                    Some(cwd) => folder_of(cwd)?,
                    None => inner.folder_of_session(&id).await?,
                };
                let worker = inner.current_worker(&folder, Caller::Client).await?;
                let request = OpenSession::Resume {
                    id,
                    cwd: Some(folder),
                    policy: policy.clone(),
                    config: config.clone(),
                    mcp_servers: mcp_servers.clone(),
                };
                let info = worker.host.open(request).await?;
                inner.place(&info.id, &worker, policy, mcp_servers, config);
                Ok(served(info))
            }
            // A source live in another folder's worker forks from storage
            // here: the fork must run on its own folder's stack.
            OpenSession::Fork {
                source,
                id,
                cwd,
                at,
                policy,
                config,
                mcp_servers,
            } => {
                let folder = match &cwd {
                    Some(cwd) => folder_of(cwd)?,
                    None => inner.folder_of_session(&source).await?,
                };
                let worker = inner.current_worker(&folder, Caller::Client).await?;
                let request = OpenSession::Fork {
                    source,
                    id,
                    cwd: Some(folder),
                    at,
                    policy: policy.clone(),
                    config: config.clone(),
                    mcp_servers: mcp_servers.clone(),
                };
                let info = worker.host.open(request).await?;
                inner.place(&info.id, &worker, policy, mcp_servers, config);
                Ok(served(info))
            }
            OpenSession::Unknown(raw) => Err(ApiError::Unsupported {
                feature: feature::unknown(None, &raw),
            }),
        }
    }

    /// The stored sessions, each marked with what its worker says of it. A
    /// session whose worker died is `Unreachable` (decision 20), and every
    /// worker's sessions come first.
    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        let inner = &self.inner;
        let cwd = filter.cwd.map(|cwd| fs::canonicalize(&cwd).unwrap_or(cwd));
        let live = ListFilter {
            cwd: cwd.clone(),
            live_only: true,
        };
        let lists = inner
            .running()
            .into_iter()
            .map(|worker| list_worker(worker, live.clone()));
        let mut summaries: Vec<SessionSummary> =
            join_all(lists).await.into_iter().flatten().collect();
        let stored = match filter.live_only {
            true => Vec::new(),
            false => inner.stored(cwd.clone()).await?,
        };
        let lost: Vec<(SessionId, PathBuf)> = lock(&inner.state)
            .sessions
            .iter()
            .filter(|(_, placed)| matches!(placed.fate.now(), Fate::Lost))
            .filter(|(_, placed)| cwd.as_ref().is_none_or(|cwd| *cwd == placed.folder))
            .map(|(id, placed)| (id.clone(), placed.folder.clone()))
            .collect();
        for (id, folder) in lost {
            if summaries.iter().any(|listed| listed.id == id) {
                continue;
            }
            let known = stored.iter().find(|stored| stored.id == id);
            summaries.push(SessionSummary {
                title: known.and_then(|stored| stored.title.clone()),
                updated_at: known.and_then(|stored| stored.updated_at),
                id,
                cwd: folder,
                state: Some(LiveState::Unreachable),
                needs_input: false,
            });
        }
        let unlisted: Vec<SessionSummary> = stored
            .into_iter()
            .filter(|stored| summaries.iter().all(|listed| listed.id != stored.id))
            .collect();
        summaries.extend(unlisted);
        Ok(summaries)
    }

    /// A trust answer that changed the folder's trust restarts the worker
    /// once acked (decision 10). A worker being let go takes no command, as
    /// its queue is taken for the next one, and the restart waits for the
    /// commands already on their way. [`Command::Reload`] is the daemon's own.
    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        let (session, worker) = self.inner.subscribed(sub)?;
        let worker = worker.ok_or_else(|| not_subscribed(sub))?;
        if let Command::Reload { force } = cmd {
            return self.inner.reload(&worker, &session, key, force).await;
        }
        // A `maki trust` change since the worker started reaches it at its
        // next prompt at the latest, which must not run under the old trust.
        let starts_work = matches!(&cmd, Command::Prompt { .. } | Command::Steer { .. });
        if starts_work && self.inner.retire_if_trust_moved(&worker).await {
            return Err(restarting(&worker));
        }
        let answers_trust = matches!(
            &cmd,
            Command::Answer {
                answer: AskAnswer::Trust { .. },
                ..
            }
        );
        let change = match &cmd {
            Command::Config { change } => Some(change.clone()),
            _ => None,
        };
        // Let go before the restart it may start, which waits for it.
        let acked = {
            let sending = worker.sends.read().await;
            if worker.is_retiring() {
                return Err(restarting(&worker));
            }
            // An ack that may never come would hold up every restart. It queues
            // nothing and sets nothing a restart has to take along.
            let _sending = (!acks_late(&cmd)).then_some(sending);
            let acked = worker.host.send(sub, key, cmd).await;
            // Before a restart can read it.
            if let Some(change) = change.filter(|_| acked.is_ok()) {
                self.inner.note(&session, change);
            }
            acked
        };
        if answers_trust && acked.is_ok() {
            self.inner.retire_if_trust_moved(&worker).await;
        }
        acked
    }

    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        let session = req.session.clone();
        let _arriving = Arriving::new(&self.inner, &session);
        if let Some(rest) = self.inner.rebind_ended(&req).await {
            return Ok(rest);
        }
        let (worker, asked, subscription) = loop {
            let worker = self.inner.routed(&session, Caller::Client).await?;
            let asked = Instant::now();
            match worker.host.subscribe(req.clone()).await {
                Ok(subscription) => break (worker, asked, subscription),
                // It was let go meanwhile, and the session did not end with it.
                Err(_) if worker.is_retiring() => {}
                Err(e @ (ApiError::Ended { .. } | ApiError::NotFound { .. })) => {
                    self.inner.end(&session, &worker, asked);
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        };
        let stream = {
            let mut state = lock(&self.inner.state);
            let stream = state.next_stream();
            let subscribed = Subscribed {
                session: session.clone(),
                stream,
                asked,
            };
            state.left.remove(&subscription.id);
            state
                .subscriptions
                .insert(subscription.id.clone(), subscribed);
            stream
        };
        let subscription = self
            .inner
            .follow(subscription, &worker, session.clone(), stream);
        self.inner
            .resend_held(&worker, &session, &subscription.id)
            .await;
        Ok(subscription)
    }

    /// A subscription whose worker went away went with it. One whose stream
    /// was dropped first is detached too, so its client is waited for no more.
    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        let left = lock(&self.inner.state).left.remove(sub);
        if let Some(left) = left {
            return left.worker.host.detach(sub).await;
        }
        let detached = match self.inner.subscribed(sub)?.1 {
            Some(worker) => worker.host.detach(sub).await,
            None => Ok(()),
        };
        // Refused when the session ended first, and its client leaves as well.
        // The stream may have been dropped before the answer.
        if !matches!(detached, Err(ApiError::Transport { .. })) {
            let mut state = lock(&self.inner.state);
            state.subscriptions.remove(sub);
            state.left.remove(sub);
        }
        detached
    }

    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        match self.inner.fate(&id) {
            Some(Fate::Live(worker)) => {
                let asked = Instant::now();
                let closed = worker.host.close(id.clone()).await;
                if !matches!(closed, Err(ApiError::Transport { .. })) {
                    self.inner.end(&id, &worker, asked);
                }
                closed
            }
            Some(Fate::Lost | Fate::Moving) => {
                self.inner.unplace(&id);
                Err(ended(&id))
            }
            None => Err(self.inner.unknown(&id).await),
        }
    }

    /// One no worker runs is deleted here, as a host would.
    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        if let Some(Fate::Live(worker)) = self.inner.fate(&id) {
            let asked = Instant::now();
            let deleted = worker.host.delete(id.clone()).await;
            if deleted.is_ok() {
                self.inner.end(&id, &worker, asked);
            }
            return deleted;
        }
        self.inner.unplace(&id);
        let reference = session_ref(&id)?;
        let storage = self.inner.storage.clone();
        spawn_blocking(move || {
            let claim = SessionClaim::acquire(reference.id(), &storage)?;
            StoredSession::delete(&claim, &storage)
        })
        .await
        .map_err(|e| internal(&e))?
        .map_err(|e| storage_error(&id, &e))
    }

    /// The same as a worker says, since every worker is this build's `maki
    /// acp`, with the plugin providers of the workers running now, and what the
    /// daemon does itself.
    fn info(&self) -> HostInfo {
        with_reload(host_info(true, false, self.inner.providers()))
    }

    /// `site` is the daemon's transport's. A worker serves its own clients
    /// as remote too, so one that signs in does it the same way. The worker
    /// is held until the login ends, however long the user takes.
    async fn login(&self, req: LoginRequest, site: LoginSite) -> Result<LoginFlow, ApiError> {
        let cwd = req.cwd.clone();
        match self.inner.login_host(&req.provider, cwd.as_deref()).await? {
            None => self.inner.logins.start(req, site).await,
            Some(worker) => {
                let flow = worker.host.login(req, site).await?;
                let done = flow.done;
                Ok(LoginFlow {
                    done: Box::pin(async move {
                        let _held = worker;
                        done.await
                    }),
                    ..flow
                })
            }
        }
    }

    /// A logout names no folder, so a provider several folders offer is
    /// refused.
    async fn logout(&self, provider: &str) -> Result<(), ApiError> {
        match self.inner.login_host(provider, None).await? {
            None => self.inner.logins.logout(provider).await,
            Some(worker) => worker.host.logout(provider).await,
        }
    }
}

async fn list_worker(worker: Arc<Worker>, filter: ListFilter) -> Vec<SessionSummary> {
    match timeout(LIST_WAIT, worker.host.list(filter)).await {
        Ok(Ok(sessions)) => sessions,
        Ok(Err(error)) => {
            warn!(
                folder = %worker.folder.display(),
                %error,
                "worker could not list sessions, left out"
            );
            Vec::new()
        }
        Err(_) => {
            warn!(
                folder = %worker.folder.display(),
                wait = ?LIST_WAIT,
                "worker did not list sessions in time, left out"
            );
            Vec::new()
        }
    }
}

/// Canonical, so every spelling of a folder reaches its one worker.
fn folder_of(cwd: &Path) -> Result<PathBuf, ApiError> {
    fs::canonicalize(cwd)
        .ok()
        .filter(|folder| folder.is_dir())
        .ok_or_else(|| ApiError::Rejected {
            code: RejectCode::InvalidValue,
            message: format!("{BAD_CWD}: {}", cwd.display()),
        })
}

/// A worker's own errors name it already. Those of the wire around it may
/// not.
fn naming(folder: &Path, error: ApiError) -> ApiError {
    let name = agent_name(folder);
    match error {
        ApiError::Transport { message } if !message.contains(&name) => ApiError::Transport {
            message: format!("{name}: {message}"),
        },
        ApiError::Incompatible { message } if !message.contains(&name) => ApiError::Incompatible {
            message: format!("{name}: {message}"),
        },
        error => error,
    }
}

fn session_ref(id: &SessionId) -> Result<SessionRef, ApiError> {
    id.0.parse().map_err(|_| ApiError::Rejected {
        code: RejectCode::InvalidValue,
        message: format!("{BAD_SESSION_ID}: {id}"),
    })
}

fn storage_error(id: &SessionId, error: &SessionError) -> ApiError {
    if error.is_not_found() {
        not_found(id)
    } else if error.is_busy() {
        ApiError::AlreadyOpen {
            session: id.clone(),
        }
    } else {
        internal(error)
    }
}

fn live_only() -> ListFilter {
    ListFilter {
        live_only: true,
        ..ListFilter::default()
    }
}

/// How long a worker's host keeps a dropped subscription rebindable, and an
/// ended session's log for it.
pub(super) fn rebind_grace() -> Duration {
    HostSettings::default().rebind_grace
}

fn restarting(worker: &Worker) -> ApiError {
    naming(&worker.folder, transport(RESTARTING))
}

fn transport(message: &str) -> ApiError {
    ApiError::Transport {
        message: message.into(),
    }
}

fn ambiguous_login<'a>(provider: &str, folders: impl IntoIterator<Item = &'a PathBuf>) -> ApiError {
    let mut folders: Vec<String> = folders
        .into_iter()
        .map(|folder| folder.display().to_string())
        .collect();
    folders.sort();
    ApiError::Rejected {
        code: RejectCode::InvalidValue,
        message: format!("{AMBIGUOUS_LOGIN}: {provider} ({})", folders.join(", ")),
    }
}

/// A worker of another build may read the wire differently.
fn skewed(folder: &Path, version: &str) -> ApiError {
    ApiError::Incompatible {
        message: format!(
            "{} runs maki {version}, but maki serve runs {VERSION}: {RESTART_HINT}",
            agent_name(folder)
        ),
    }
}

fn no_login(provider: &str) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::InvalidValue,
        message: format!("{NO_LOGIN}: {provider}"),
    }
}

fn internal(error: &impl ToString) -> ApiError {
    ApiError::Internal {
        message: error.to_string(),
    }
}

fn not_found(id: &SessionId) -> ApiError {
    ApiError::NotFound {
        session: id.clone(),
    }
}

fn ended(id: &SessionId) -> ApiError {
    ApiError::Ended {
        session: id.clone(),
    }
}

fn not_subscribed(sub: &SubscriptionId) -> ApiError {
    ApiError::NotSubscribed {
        subscription: sub.clone(),
    }
}
