//! Relays sessions of other project folders to one child `maki acp` per folder,
//! so plugins, `init.lua`, `.env`, the process cwd and `AGENTS.md` stay per
//! project.
//!
//! [`Router`] runs on [`Connection`]s: one to the client, owned by whoever
//! answers it, and one per worker. Ids are per connection, so two workers
//! never collide, and the connections rewrite `$/cancel_request` themselves.
//! [`Router::handler`] serves the client connection when every session runs in
//! a worker. An owner that runs some sessions itself hands the router only
//! what it does not serve:
//! - opening a session in another folder: [`Router::open`]
//! - anything naming a session a worker runs: [`Router::route`] and
//!   [`Router::route_notification`], which hand back the rest
//! - `session/list`: [`Router::list`], to merge with the stored sessions
//!
//! The router takes one client: a worker's requests and notifications all go
//! to it, and every worker gets its `initialize`.
//!
//! A child runs with [`RELAYED_ENV`] set and never relays further.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use futures::future::{AbortHandle, Abortable, BoxFuture, join, join_all};
use maki_protocol::LoginSite;
use maki_server::WRITER_DRAIN;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child as Process, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use crate::connection::{
    CLOSED_OUTPUT, Connection, Handler, INVALID_PARAMS, Notification, Request, ResponseFuture,
    RpcError, lock,
};

/// Set in every child's env. A process that sees it runs every session itself.
pub const RELAYED_ENV: &str = "MAKI_ACP_RELAYED";
pub(crate) const RELAYED_VALUE: &str = "1";
/// Tells a child where its clients sit, which only the process that spawned
/// it knows (decision 9). Hidden from users, and named by the parent last,
/// so it wins over any copy among the arguments the child inherits.
pub const LOGIN_SITE_FLAG: &str = "--login-site";
pub const LOCAL_SITE: &str = "local";
pub const REMOTE_SITE: &str = "remote";
const INITIALIZE: &str = "initialize";
const SESSION_NEW: &str = "session/new";
const SESSION_LOAD: &str = "session/load";
const SESSION_RESUME: &str = "session/resume";
const SESSION_FORK: &str = "session/fork";
const SESSION_CLOSE: &str = "session/close";
const SESSION_DELETE: &str = "session/delete";
const SESSION_LIST: &str = "session/list";
const SESSION_UPDATE: &str = "session/update";
const SUBAGENT_UPDATE: &str = "subagent_update";
const SESSION_ID: &str = "sessionId";
const CWD: &str = "cwd";
const UPDATE: &str = "update";
const UPDATE_KIND: &str = "sessionUpdate";
const SESSIONS: &str = "sessions";
const UPDATED_AT: &str = "updatedAt";
const CURSOR: &str = "cursor";
const NEXT_CURSOR: &str = "nextCursor";
const V1_METHODS: &[(&str, Effect)] = &[
    (SESSION_NEW, Effect::BindAnswer),
    (SESSION_LOAD, Effect::BindNamed),
    (SESSION_CLOSE, Effect::Unbind),
];
const V2_METHODS: &[(&str, Effect)] = &[
    (SESSION_NEW, Effect::BindAnswer),
    (SESSION_RESUME, Effect::BindNamed),
    (SESSION_FORK, Effect::BindAnswer),
    (SESSION_CLOSE, Effect::Unbind),
    (SESSION_DELETE, Effect::Unbind),
];
/// How long a child that closed its output gets to report its exit status.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// A child that died at startup closes its stderr with it. Anything it
/// spawned may hold the pipe longer, and the exit should not wait for that.
const STDERR_GRACE: Duration = Duration::from_secs(1);
/// Enough for an eyre report's headline and its first causes.
const STDERR_TAIL_LINES: usize = 8;
const ESC: char = '\x1b';
const CSI_START: char = '[';
const KEPT_CONTROLS: [char; 2] = ['\n', '\t'];
/// A child closes its sessions on end of input, `SessionEnd` hooks included, and
/// then waits for their last writes.
pub(crate) const SHUTDOWN_GRACE: Duration = WRITER_DRAIN.saturating_add(Duration::from_secs(10));
/// How long `session/list` waits for each worker's pages. A worker scans the
/// store, which reads every session file with a cold cache.
const LIST_WAIT: Duration = Duration::from_secs(10);
const AGENT_FOR: &str = "the maki agent for";
const SPAWN_FAILED: &str = "could not start";
const INIT_FAILED: &str = "failed to initialize";
const PIPES_MISSING: &str = "child stdio was not piped";
const WORKER_GONE: &str = "the maki agent for this session is gone";
const BAD_CWD: &str = "cwd is not a usable folder";

/// Which methods open or end a session, per ACP version. Every other request
/// or notification naming a `sessionId` goes to the worker that runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    V1,
    V2,
}

impl Protocol {
    fn effect(self, method: &str) -> Option<Effect> {
        let table = match self {
            Self::V1 => V1_METHODS,
            Self::V2 => V2_METHODS,
        };
        table
            .iter()
            .find(|(name, _)| *name == method)
            .map(|&(_, effect)| effect)
    }

    fn opens(self, method: &str) -> bool {
        matches!(
            self.effect(method),
            Some(Effect::BindAnswer | Effect::BindNamed)
        )
    }
}

/// What a successful answer does to the session table.
#[derive(Debug, Clone, Copy)]
enum Effect {
    /// Binds the `sessionId` the worker answers with.
    BindAnswer,
    /// Binds the `sessionId` the request names.
    BindNamed,
    /// Forgets the named session and every subagent under it.
    Unbind,
}

/// What the process answering the client serves without a worker.
pub trait Owner: Send + 'static {
    /// The answer to the client's `initialize`. Every worker gets the
    /// client's params once it starts.
    fn initialize(&self, params: &Value) -> Result<Value, RpcError>;

    /// The stored sessions a `session/list` with `params` matches, as ACP
    /// `SessionInfo`s.
    fn stored_sessions(&self, params: &Value) -> BoxFuture<'static, Result<Vec<Value>, RpcError>>;

    /// The canonical folder a session asked for in `cwd` runs in, or why it
    /// may not run. Called on the client's reader, so it must not block long.
    fn folder(&self, cwd: &Path) -> Result<PathBuf, RpcError> {
        fs::canonicalize(cwd).map_err(|e| {
            RpcError::new(INVALID_PARAMS, format!("{BAD_CWD}: {}: {e}", cwd.display()))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WorkerId(u64);

/// Runs once the worker answered `initialize`, or failed to.
type Deferred = Box<dyn FnOnce(Result<&Connection, &RpcError>) + Send>;

struct Worker {
    folder: PathBuf,
    conn: Connection,
    /// Work held until the worker answers `initialize`, `None` after that.
    queued: Option<Vec<Deferred>>,
    /// Its output ended. It takes no new session, and is forgotten once its
    /// exit is known.
    dead: bool,
    /// Owns the process, which is killed when this drops.
    _supervisor: AbortOnDropHandle<()>,
}

impl Worker {
    fn ready(&self) -> bool {
        self.queued.is_none() && !self.dead
    }
}

#[derive(Clone)]
enum Route {
    Live(WorkerId),
    /// Its worker died with this error, which names the folder.
    Lost(Arc<RpcError>),
}

struct Binding {
    route: Route,
    /// The session that announced this subagent, `None` for a top-level one.
    parent: Option<Box<str>>,
}

#[derive(Default)]
struct State {
    initialize: Value,
    workers: HashMap<WorkerId, Worker>,
    /// A session stays here as [`Route::Lost`] after its worker dies, until
    /// it is opened again, ended, or the router shuts down.
    sessions: HashMap<Box<str>, Binding>,
    last_worker: u64,
}

impl State {
    fn route(&self, params: &Value) -> Option<Route> {
        let sid = named_session(params)?;
        self.sessions.get(sid).map(|binding| binding.route.clone())
    }

    fn bind(&mut self, sid: Box<str>, worker: WorkerId, parent: Option<Box<str>>) {
        let route = Route::Live(worker);
        self.sessions.insert(sid, Binding { route, parent });
    }

    /// Forgets `sid` and every subagent under it, however deep.
    fn unbind(&mut self, sid: &str) {
        let mut doomed: Vec<Box<str>> = vec![sid.into()];
        while let Some(sid) = doomed.pop() {
            if self.sessions.remove(&sid).is_none() {
                continue;
            }
            doomed.extend(
                self.sessions
                    .iter()
                    .filter(|(_, binding)| binding.parent.as_ref() == Some(&sid))
                    .map(|(child, _)| child.clone()),
            );
        }
    }
}

struct Shared {
    protocol: Protocol,
    spawner: Spawner,
    client: Connection,
    state: Mutex<State>,
}

/// Relays sessions to one worker per project folder. A cheap handle.
#[derive(Clone)]
pub struct Router {
    shared: Arc<Shared>,
}

impl Router {
    /// Workers run the current executable with this process's arguments and
    /// exactly `child_env`, and serve their clients from `login_site` as
    /// this process does.
    pub fn new(
        protocol: Protocol,
        client: Connection,
        child_env: Vec<(OsString, OsString)>,
        login_site: LoginSite,
    ) -> Self {
        let spawner = Box::new(move |folder: &Path| {
            let args: Vec<OsString> = env::args_os()
                .skip(1)
                .chain([LOGIN_SITE_FLAG.into(), site_arg(login_site).into()])
                .collect();
            spawn(child_command(
                &env::current_exe()?,
                &args,
                folder,
                &child_env,
            ))
        });
        Self::with_spawner(protocol, client, spawner)
    }

    pub fn with_spawner(protocol: Protocol, client: Connection, spawner: Spawner) -> Self {
        Self {
            shared: Arc::new(Shared {
                protocol,
                spawner,
                client,
                state: Mutex::default(),
            }),
        }
    }

    /// Serves the client connection with every session in a worker. The
    /// owner awaits [`Connection::closed`] and decides whether to
    /// [`Router::shutdown`].
    pub fn handler<O: Owner>(&self, owner: O) -> ClientHandler<O> {
        ClientHandler {
            router: self.clone(),
            owner,
        }
    }

    /// Replayed as every worker's `initialize`.
    pub fn remember_initialize(&self, params: Value) {
        lock(&self.shared.state).initialize = params;
    }

    /// The folder of the worker that runs session `sid`, if one does.
    #[cfg(test)]
    fn session_folder(&self, sid: &str) -> Option<PathBuf> {
        let state = lock(&self.shared.state);
        let Route::Live(worker) = state.sessions.get(sid)?.route else {
            return None;
        };
        state
            .workers
            .get(&worker)
            .map(|worker| worker.folder.clone())
    }

    /// Sends a request that opens a session to the worker of `folder`,
    /// starting one if none runs. `folder` must be canonical.
    pub fn open(&self, folder: &Path, request: Request) {
        let mut state = lock(&self.shared.state);
        match self.shared.worker_for(&mut state, folder) {
            Ok(worker) => {
                let forward = self.shared.forwarding(worker, request);
                dispatch(state, worker, forward);
            }
            Err(e) => {
                drop(state);
                warn!(folder = %folder.display(), error = %e, "could not start acp worker");
                let reason = format!("{SPAWN_FAILED}: {e}");
                request.respond(Err(RpcError::internal(failure_message(folder, &reason))));
            }
        }
    }

    /// Hands back a request whose `sessionId` no worker runs, and an opening
    /// one whose worker died, so it can be opened anew. Ending a session whose
    /// worker died forgets it, so a long-lived router does not keep every
    /// dead session.
    pub fn route(&self, request: Request) -> Option<Request> {
        let mut state = lock(&self.shared.state);
        let route = state.route(&request.params);
        match route {
            None => Some(request),
            Some(Route::Lost(_)) if self.shared.protocol.opens(&request.method) => Some(request),
            Some(Route::Lost(error)) => {
                if let Some(Effect::Unbind) = self.shared.protocol.effect(&request.method)
                    && let Some(sid) = named_session(&request.params)
                {
                    state.unbind(sid);
                }
                drop(state);
                request.respond(Err(RpcError::clone(&error)));
                None
            }
            Some(Route::Live(worker)) => {
                let forward = self.shared.forwarding(worker, request);
                dispatch(state, worker, forward);
                None
            }
        }
    }

    /// Hands back a notification whose `sessionId` no worker runs.
    pub fn route_notification(&self, notification: Notification) -> Option<Notification> {
        let state = lock(&self.shared.state);
        let route = state.route(&notification.params);
        match route {
            None => Some(notification),
            Some(Route::Lost(error)) => {
                debug!(
                    method = %notification.method,
                    error = %error.message,
                    "notification for a session whose worker died"
                );
                None
            }
            Some(Route::Live(worker)) => {
                dispatch(
                    state,
                    worker,
                    Box::new(move |conn: Result<&Connection, &RpcError>| {
                        if let Ok(conn) = conn {
                            conn.notify(&notification.method, notification.params);
                        }
                    }),
                );
                None
            }
        }
    }

    /// Every running worker's sessions for a `session/list` with `params`,
    /// newest first and each once. A worker still starting runs none yet.
    /// Each worker's pages are followed, the client's cursor is not passed
    /// on, and a worker that fails or outlasts a bounded wait is left out
    /// and logged. Dropping the future cancels the workers' requests.
    pub fn list(&self, params: &Value) -> impl Future<Output = Vec<Value>> + Send + use<> {
        let mut params = match params {
            Value::Object(params) => params.clone(),
            _ => Map::new(),
        };
        params.remove(CURSOR);
        let workers: Vec<(PathBuf, Connection)> = lock(&self.shared.state)
            .workers
            .values()
            .filter(|worker| worker.ready())
            .map(|worker| (worker.folder.clone(), worker.conn.clone()))
            .collect();
        let lists = join_all(
            workers
                .into_iter()
                .map(move |(folder, conn)| list_worker(folder, conn, params.clone())),
        );
        async move {
            let mut sessions: Vec<Value> = lists.await.into_iter().flatten().collect();
            sort_newest_first(&mut sessions);
            dedupe(&mut sessions);
            sessions
        }
    }

    /// Closes every worker's stdin, which ends `maki acp`, and kills the ones
    /// still running after the grace period.
    pub async fn shutdown(&self) {
        // Held to the end, as dropping a worker kills its process.
        let workers: Vec<Worker> = {
            let mut state = lock(&self.shared.state);
            state.sessions.clear();
            mem::take(&mut state.workers).into_values().collect()
        };
        for worker in &workers {
            worker.conn.close();
        }
        let exited = join_all(workers.iter().map(|worker| worker.conn.closed()));
        if timeout(SHUTDOWN_GRACE, exited).await.is_err() {
            warn!(grace = ?SHUTDOWN_GRACE, "acp workers outlived shutdown, killing them");
        }
    }
}

/// Answers `initialize` through the [`Owner`], routes what names a session a
/// worker runs, opens the rest by `cwd`, and lists the workers' sessions with
/// the stored ones, a live entry winning over its stored copy.
pub struct ClientHandler<O> {
    router: Router,
    owner: O,
}

impl<O: Owner> ClientHandler<O> {
    fn list(&self, request: Request) {
        let live = self.router.list(&request.params);
        let stored = self.owner.stored_sessions(&request.params);
        let (abort, registration) = AbortHandle::new_pair();
        request.responder.on_cancel(move || abort.abort());
        let responder = request.responder;
        let listing = async move {
            let (mut sessions, stored) = join(live, stored).await;
            let answer = stored.map(|stored| {
                sessions.extend(stored);
                dedupe(&mut sessions);
                sort_newest_first(&mut sessions);
                json!({ SESSIONS: sessions })
            });
            responder.respond(answer);
        };
        tokio::spawn(Abortable::new(listing, registration));
    }

    fn open_by_cwd(&self, request: Request) -> Option<Request> {
        let Some(cwd) = request.params.get(CWD).and_then(Value::as_str) else {
            return Some(request);
        };
        match self.owner.folder(Path::new(cwd)) {
            Ok(folder) => self.router.open(&folder, request),
            Err(error) => request.respond(Err(error)),
        }
        None
    }
}

impl<O: Owner> Handler for ClientHandler<O> {
    fn request(&self, request: Request) -> Option<Request> {
        match request.method.as_str() {
            INITIALIZE => {
                let answer = self.owner.initialize(&request.params);
                if answer.is_ok() {
                    self.router.remember_initialize(request.params.clone());
                }
                request.respond(answer);
                None
            }
            SESSION_LIST => {
                self.list(request);
                None
            }
            _ => self.open_by_cwd(self.router.route(request)?),
        }
    }

    fn notification(&self, notification: Notification) {
        self.router.route_notification(notification);
    }
}

impl Shared {
    /// A dead worker's folder gets a new one.
    fn worker_for(self: &Arc<Self>, state: &mut State, folder: &Path) -> io::Result<WorkerId> {
        if let Some((&id, _)) = state
            .workers
            .iter()
            .find(|(_, worker)| worker.folder == folder && !worker.dead)
        {
            return Ok(id);
        }
        let Supervised {
            stdin,
            stdout,
            exit,
            process,
            ..
        } = supervise((self.spawner)(folder)?);
        state.last_worker += 1;
        let id = WorkerId(state.last_worker);
        let shared = Arc::downgrade(self);
        let conn = Connection::with_exit(agent_name(folder), stdout, stdin, exit, |_| {
            WorkerHandler { shared, worker: id }
        });
        let init = conn.request(INITIALIZE, state.initialize.clone());
        tokio::spawn(await_initialize(
            Arc::downgrade(self),
            id,
            folder.to_path_buf(),
            init,
        ));
        state.workers.insert(
            id,
            Worker {
                folder: folder.to_path_buf(),
                conn,
                queued: Some(Vec::new()),
                dead: false,
                _supervisor: process,
            },
        );
        info!(worker = id.0, folder = %folder.display(), "started acp worker");
        Ok(id)
    }

    fn forwarding(self: &Arc<Self>, worker: WorkerId, request: Request) -> Deferred {
        let effect = self.protocol.effect(&request.method);
        let named: Option<Box<str>> = named_session(&request.params).map(Into::into);
        let shared = Arc::downgrade(self);
        let on_response = move |answer: &Result<Value, RpcError>| {
            if let (Some(effect), Ok(answer), Some(shared)) = (effect, answer, shared.upgrade()) {
                shared.apply(worker, effect, named, answer);
            }
        };
        Box::new(move |conn: Result<&Connection, &RpcError>| match conn {
            Ok(conn) => conn.forward(request, on_response),
            Err(error) => request.respond(Err(error.clone())),
        })
    }

    /// Drains the queue in rounds, so work queued meanwhile keeps its order.
    fn start(&self, worker: WorkerId) {
        loop {
            let (queued, conn) = {
                let mut state = lock(&self.state);
                let Some(worker) = state.workers.get_mut(&worker) else {
                    return;
                };
                let queued = worker.queued.as_mut().map(mem::take).unwrap_or_default();
                if queued.is_empty() {
                    worker.queued = None;
                    return;
                }
                (queued, worker.conn.clone())
            };
            for deferred in queued {
                deferred(Ok(&conn));
            }
        }
    }

    /// A late answer of a forgotten worker binds nothing.
    fn apply(&self, worker: WorkerId, effect: Effect, named: Option<Box<str>>, answer: &Value) {
        let mut state = lock(&self.state);
        if !state.workers.contains_key(&worker) {
            return;
        }
        match (effect, named) {
            (Effect::BindAnswer, _) => {
                if let Some(sid) = named_session(answer) {
                    state.bind(sid.into(), worker, None);
                }
            }
            (Effect::BindNamed, Some(sid)) => state.bind(sid, worker, None),
            (Effect::Unbind, Some(sid)) => state.unbind(&sid),
            (_, None) => {}
        }
    }

    /// A `subagent_update` announces a child session before anything names
    /// it, so the child routes to its parent's worker from then on. Only a
    /// live worker's announcement under a parent it runs binds.
    fn bind_subagent(&self, worker: WorkerId, notification: &Notification) {
        if notification.method != SESSION_UPDATE {
            return;
        }
        let update = &notification.params[UPDATE];
        if update[UPDATE_KIND] != SUBAGENT_UPDATE {
            return;
        }
        let (Some(parent), Some(child)) =
            (named_session(&notification.params), named_session(update))
        else {
            return;
        };
        let mut state = lock(&self.state);
        let live = state.workers.get(&worker).is_some_and(|w| !w.dead);
        let parent_here = state
            .sessions
            .get(parent)
            .is_some_and(|binding| matches!(binding.route, Route::Live(id) if id == worker));
        if !(live && parent_here) {
            debug!(
                worker = worker.0,
                parent_session = parent,
                subagent = child,
                "subagent of an unknown parent, not bound"
            );
            return;
        }
        if !state.sessions.contains_key(child) {
            state.bind(child.into(), worker, Some(parent.into()));
        }
    }

    /// The worker's output ended, so its input is closed and the next session
    /// of its folder starts a new worker.
    fn retire(&self, worker: WorkerId) {
        let conn = match lock(&self.state).workers.get_mut(&worker) {
            Some(worker) => {
                worker.dead = true;
                worker.conn.clone()
            }
            None => return,
        };
        conn.close();
    }

    /// Fails what the worker still holds and keeps its sessions as lost.
    /// Dropping it kills the process if it still runs.
    fn forget(&self, worker: WorkerId, error: &RpcError) {
        let removed = {
            let mut state = lock(&self.state);
            let lost = Arc::new(error.clone());
            for binding in state.sessions.values_mut() {
                if matches!(binding.route, Route::Live(id) if id == worker) {
                    binding.route = Route::Lost(Arc::clone(&lost));
                }
            }
            state.workers.remove(&worker)
        };
        let Some(Worker {
            folder,
            conn,
            queued,
            ..
        }) = removed
        else {
            return;
        };
        warn!(
            worker = worker.0,
            folder = %folder.display(),
            error = %error.message,
            queued = queued.as_ref().map_or(0, Vec::len),
            "acp worker gone"
        );
        conn.close();
        for deferred in queued.into_iter().flatten() {
            deferred(Err(error));
        }
    }
}

/// Weak, so running workers cannot keep the router alive.
struct WorkerHandler {
    shared: Weak<Shared>,
    worker: WorkerId,
}

impl Handler for WorkerHandler {
    /// Without a router the request drops, which answers it.
    fn request(&self, request: Request) -> Option<Request> {
        if let Some(shared) = self.shared.upgrade() {
            shared.client.forward(request, |_| {});
        }
        None
    }

    fn notification(&self, notification: Notification) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        shared.bind_subagent(self.worker, &notification);
        shared
            .client
            .notify(&notification.method, notification.params);
    }

    fn output_ended(&self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.retire(self.worker);
        }
    }

    fn closed(&self, error: &RpcError) {
        if let Some(shared) = self.shared.upgrade() {
            shared.forget(self.worker, error);
        }
    }
}

/// Runs `deferred` once `state` is released: at once if the worker started,
/// else once it does. Callers find `worker` under this same lock, so it is
/// there unless that invariant broke.
fn dispatch(mut state: MutexGuard<'_, State>, worker: WorkerId, deferred: Deferred) {
    let conn = match state.workers.get_mut(&worker) {
        Some(Worker {
            queued: Some(queued),
            ..
        }) => {
            queued.push(deferred);
            return;
        }
        Some(worker) => Some(worker.conn.clone()),
        None => None,
    };
    drop(state);
    match conn {
        Some(conn) => deferred(Ok(&conn)),
        None => deferred(Err(&RpcError::internal(WORKER_GONE))),
    }
}

/// A worker that went away first was already forgotten with its own reason.
async fn await_initialize(
    shared: Weak<Shared>,
    worker: WorkerId,
    folder: PathBuf,
    init: ResponseFuture,
) {
    let answer = init.await;
    let Some(shared) = shared.upgrade() else {
        return;
    };
    match answer {
        Ok(_) => shared.start(worker),
        Err(error) => {
            let reason = format!("{INIT_FAILED}: {}", error.message);
            shared.forget(
                worker,
                &RpcError::internal(failure_message(&folder, &reason)),
            );
        }
    }
}

/// A child's pipes, with what its exit says and what owns it.
pub(crate) struct Supervised {
    pub(crate) stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub(crate) stdout: Box<dyn AsyncRead + Send + Unpin>,
    /// Why it went away: its exit status and its last lines of stderr.
    pub(crate) exit: BoxFuture<'static, String>,
    #[cfg(unix)]
    pub(crate) pid: Option<u32>,
    /// Dropping it kills the process.
    pub(crate) process: AbortOnDropHandle<()>,
}

/// Copies the child's stderr to ours and waits on its exit, so a child that
/// dies says why.
pub(crate) fn supervise(child: ChildIo) -> Supervised {
    let ChildIo {
        stdin,
        stdout,
        stderr,
        process,
    } = child;
    #[cfg(unix)]
    let pid = process.as_ref().and_then(Process::id);
    let stderr_tail = tokio::spawn(copy_stderr(stderr));
    let (status_tx, status_rx) = oneshot::channel();
    let supervisor = tokio::spawn(report_exit(process, status_tx));
    let exit = async move {
        let status = timeout(EXIT_GRACE, status_rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| CLOSED_OUTPUT.to_owned());
        with_stderr_tail(status, stderr_tail).await
    };
    Supervised {
        stdin,
        stdout,
        exit: Box::pin(exit),
        #[cfg(unix)]
        pid,
        process: AbortOnDropHandle::new(supervisor),
    }
}

/// Owns the process, so aborting it kills the worker.
async fn report_exit(process: Option<Process>, status_tx: oneshot::Sender<String>) {
    let Some(mut process) = process else {
        return;
    };
    let status = match process.wait().await {
        Ok(status) => format!("exited ({status})"),
        Err(e) => format!("{CLOSED_OUTPUT}: {e}"),
    };
    let _ = status_tx.send(status);
}

async fn list_worker(
    folder: PathBuf,
    conn: Connection,
    mut params: Map<String, Value>,
) -> Vec<Value> {
    let pages = async {
        let mut sessions = Vec::new();
        loop {
            let mut page = conn
                .request(SESSION_LIST, Value::Object(params.clone()))
                .await?;
            if let Some(Value::Array(listed)) = page.get_mut(SESSIONS).map(Value::take) {
                sessions.extend(listed);
            }
            match page.get_mut(NEXT_CURSOR).map(Value::take) {
                Some(cursor @ Value::String(_)) => {
                    params.insert(CURSOR.into(), cursor);
                }
                _ => return Ok::<_, RpcError>(sessions),
            }
        }
    };
    match timeout(LIST_WAIT, pages).await {
        Ok(Ok(sessions)) => sessions,
        Ok(Err(error)) => {
            warn!(
                folder = %folder.display(),
                error = %error,
                "acp worker could not list sessions, left out"
            );
            Vec::new()
        }
        Err(_) => {
            warn!(
                folder = %folder.display(),
                wait = ?LIST_WAIT,
                "acp worker did not list sessions in time, left out"
            );
            Vec::new()
        }
    }
}

fn sort_newest_first(sessions: &mut [Value]) {
    sessions.sort_by(|a, b| b[UPDATED_AT].as_str().cmp(&a[UPDATED_AT].as_str()));
}

/// Keeps the first entry of each session.
fn dedupe(sessions: &mut Vec<Value>) {
    let mut seen = HashSet::new();
    sessions.retain(|session| seen.insert(session[SESSION_ID].to_string()));
}

fn named_session(params: &Value) -> Option<&str> {
    params.get(SESSION_ID).and_then(Value::as_str)
}

/// Starts the agent for a folder. A field so tests run children in memory.
pub type Spawner = Box<dyn Fn(&Path) -> io::Result<ChildIo> + Send + Sync>;

pub struct ChildIo {
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    /// Copied to ours. Its last lines say why a child that never answered died.
    pub stderr: Box<dyn AsyncRead + Send + Unpin>,
    /// Waited on for the exit status, killed when dropped.
    pub process: Option<Process>,
}

fn site_arg(site: LoginSite) -> &'static str {
    match site {
        LoginSite::Local => LOCAL_SITE,
        LoginSite::Remote => REMOTE_SITE,
    }
}

pub(crate) fn spawn(mut command: Command) -> io::Result<ChildIo> {
    let mut process = command.spawn()?;
    let (Some(stdin), Some(stdout), Some(stderr)) = (
        process.stdin.take(),
        process.stdout.take(),
        process.stderr.take(),
    ) else {
        return Err(io::Error::other(PIPES_MISSING));
    };
    Ok(ChildIo {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        stderr: Box::new(stderr),
        process: Some(process),
    })
}

/// Runs `program` in `folder` with exactly `args` and `child_env`, never
/// anything of this process's own env, and marked relayed so it never
/// relays further.
pub(crate) fn child_command(
    program: &Path,
    args: &[OsString],
    folder: &Path,
    child_env: &[(OsString, OsString)],
) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(folder)
        .env_clear()
        .envs(child_env.iter().map(|(key, value)| (key, value)))
        .env(RELAYED_ENV, RELAYED_VALUE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn with_stderr_tail(reason: String, stderr_tail: JoinHandle<Vec<String>>) -> String {
    let tail = timeout(STDERR_GRACE, stderr_tail)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    match tail.is_empty() {
        true => reason,
        false => format!("{reason}:\n{}", tail.join("\n")),
    }
}

/// The child's logs stay on our stderr, as they were before the relay. The
/// tail keeps them without color, since it ends up in an editor's message.
async fn copy_stderr(stderr: Box<dyn AsyncRead + Send + Unpin>) -> Vec<String> {
    let mut lines = BufReader::new(stderr).lines();
    let mut ours = tokio::io::stderr();
    let mut tail = VecDeque::with_capacity(STDERR_TAIL_LINES);
    while let Ok(Some(line)) = lines.next_line().await {
        let _ = ours.write_all(line.as_bytes()).await;
        let _ = ours.write_all(b"\n").await;
        let plain = plain_text(&line);
        if plain.trim().is_empty() {
            continue;
        }
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(plain);
    }
    tail.into()
}

/// Drops CSI escape sequences, the only kind an eyre report or a log uses,
/// and every other control character but a newline and a tab. A child's or
/// a host's output reaches a terminal or an editor through it, so it can
/// never drive them.
pub fn plain_text(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != ESC {
            if !c.is_control() || KEPT_CONTROLS.contains(&c) {
                plain.push(c);
            }
            continue;
        }
        if chars.next() == Some(CSI_START) {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    plain
}

pub(crate) fn agent_name(folder: &Path) -> String {
    format!("{AGENT_FOR} {}", folder.display())
}

fn failure_message(folder: &Path, reason: &str) -> String {
    format!("{} {reason}", agent_name(folder))
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};

    use agent_client_protocol_schema::v1::{Error as AcpError, ErrorCode};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, duplex};
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::{ChildIo, Spawner};
    use crate::connection::JSONRPC_VERSION;
    use crate::testing::PIPE_CAPACITY;

    const CHILD_GONE: &str = "the relay closed the fake child's input";

    /// The other end of a child's stdio, kept in memory.
    pub struct FakeChild {
        pub folder: PathBuf,
        pub input: Lines<BufReader<DuplexStream>>,
        pub output: DuplexStream,
        pub errors: DuplexStream,
    }

    impl FakeChild {
        pub async fn recv(&mut self) -> Value {
            let line = self.input.next_line().await.unwrap().expect(CHILD_GONE);
            serde_json::from_str(&line).unwrap()
        }

        pub async fn send(&mut self, msg: &Value) {
            self.output
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .unwrap();
        }

        pub async fn answer(&mut self, request: &Value, result: Value) {
            self.send(&json!({"jsonrpc": JSONRPC_VERSION, "id": request["id"], "result": result}))
                .await;
        }

        pub async fn reject(&mut self, request: &Value, message: &str) {
            let error = AcpError::new(ErrorCode::InvalidParams.into(), message);
            self.send(&json!({"jsonrpc": JSONRPC_VERSION, "id": request["id"], "error": error}))
                .await;
        }
    }

    /// Every child it starts arrives on the receiver.
    pub fn fake_spawner() -> (Spawner, UnboundedReceiver<FakeChild>) {
        let (spawned_tx, spawned_rx) = unbounded_channel();
        let spawner: Spawner = Box::new(move |folder: &Path| {
            let (stdin, child_stdin) = duplex(PIPE_CAPACITY);
            let (child_stdout, stdout) = duplex(PIPE_CAPACITY);
            let (child_stderr, stderr) = duplex(PIPE_CAPACITY);
            let _ = spawned_tx.send(FakeChild {
                folder: folder.to_path_buf(),
                input: BufReader::new(child_stdin).lines(),
                output: child_stdout,
                errors: child_stderr,
            });
            Ok(ChildIo {
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                stderr: Box::new(stderr),
                process: None,
            })
        });
        (spawner, spawned_rx)
    }
}

#[cfg(test)]
mod router_tests {
    use std::future::ready;
    use std::path::{Path, PathBuf};

    use futures::future::BoxFuture;
    use serde_json::{Value, json};
    use test_case::test_case;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::test_support::{FakeChild, fake_spawner};
    use super::{
        INITIALIZE, Owner, Protocol, Router, SESSION_CLOSE, SESSION_DELETE, SESSION_FORK,
        SESSION_LIST, SESSION_LOAD, SESSION_NEW, SESSION_RESUME, SESSION_UPDATE, SUBAGENT_UPDATE,
    };
    use crate::connection::JSONRPC_VERSION;
    use crate::connection::{CLOSED_OUTPUT, METHOD_NOT_FOUND, REQUEST_CANCELLED, RpcError};
    use crate::testing::{RawPeer, cancel_request, connect, notification, request};

    const FOLDER_A: &str = "/router-test/alpha";
    const FOLDER_B: &str = "/router-test/beta";
    const SESSION: &str = "sess-relayed";
    const OTHER_SESSION: &str = "sess-other";
    const SOURCE_SESSION: &str = "sess-source";
    const SUBAGENT: &str = "sess-subagent";
    const GRANDCHILD: &str = "sess-grandchild";
    const UNKNOWN_PARENT: &str = "sess-unknown";
    const SHARED_SESSION: &str = "sess-shared";
    const STORED_SESSION: &str = "sess-stored";
    const SESSION_PROMPT: &str = "session/prompt";
    const SESSION_CANCEL: &str = "session/cancel";
    const REQUEST_PERMISSION: &str = "session/request_permission";
    const CLIENT_NAME: &str = "router-test-client";
    const INIT_REJECTED: &str = "unsupported protocol version";
    const CRASH_REASON: &str = "invalid config: unknown key `modle`";
    const CRASH_COLOR: &str = "\x1b[31m";
    const CRASH_RESET: &str = "\x1b[0m";
    const OLDEST: &str = "2026-12-01T00:00:00Z";
    const OLDER: &str = "2026-12-02T00:00:00Z";
    const NEWEST: &str = "2026-12-03T00:00:00Z";
    const LIVE_TITLE: &str = "live";
    const STORED_TITLE: &str = "stored";
    const NEXT_CURSOR: &str = "page-2";
    const CLIENT_CURSOR: &str = "client-page";
    const INIT_ID: i64 = 0;
    const CLIENT_ID: i64 = 7;
    const CLIENT_STRING_ID: &str = "client-request";
    const PROMPT_ID: i64 = 8;
    const CLOSE_ID: i64 = 9;
    const LIST_ID: i64 = 10;
    const CHILD_ASK_ID: i64 = 1000;
    const NO_SPAWN: &str = "no worker was spawned";
    const NO_ROUTER: &str = "the client connection built no router";
    const NOT_BOUND_YET: &str = "a session is bound only once its open is answered";
    const STILL_BOUND: &str = "a session is unbound only once its end is answered";
    const INPUT_OPEN: &str = "a worker whose output ended gets its input closed";

    enum Startup {
        Rejected,
        Exited,
        Crashed,
    }

    enum Announcer {
        ParentsWorker,
        OtherWorker,
    }

    /// Answers `initialize` with `{}`, lists `stored` and takes every cwd as
    /// canonical.
    struct TestOwner {
        stored: Vec<Value>,
    }

    impl Owner for TestOwner {
        fn initialize(&self, _params: &Value) -> Result<Value, RpcError> {
            Ok(json!({}))
        }

        fn stored_sessions(
            &self,
            _params: &Value,
        ) -> BoxFuture<'static, Result<Vec<Value>, RpcError>> {
            Box::pin(ready(Ok(self.stored.clone())))
        }

        fn folder(&self, cwd: &Path) -> Result<PathBuf, RpcError> {
            Ok(cwd.to_path_buf())
        }
    }

    struct Harness {
        client: RawPeer,
        router: Router,
        spawned_rx: UnboundedReceiver<FakeChild>,
    }

    impl Harness {
        async fn new(protocol: Protocol) -> Self {
            Self::with_stored(protocol, Vec::new()).await
        }

        async fn with_stored(protocol: Protocol, stored: Vec<Value>) -> Self {
            let (spawner, spawned_rx) = fake_spawner();
            let mut router = None;
            let (_, mut client) = connect(|conn| {
                let relay = Router::with_spawner(protocol, conn.clone(), spawner);
                router = Some(relay.clone());
                relay.handler(TestOwner { stored })
            });
            client
                .send(&request(json!(INIT_ID), INITIALIZE, initialize_params()))
                .await;
            assert_eq!(client.recv().await["id"], INIT_ID);
            Self {
                client,
                router: router.expect(NO_ROUTER),
                spawned_rx,
            }
        }

        async fn spawned(&mut self) -> FakeChild {
            self.spawned_rx.recv().await.expect(NO_SPAWN)
        }

        /// The worker answered `initialize` and has `open` still to read.
        async fn ready_worker(&mut self, open: &Value) -> FakeChild {
            self.client.send(open).await;
            let mut child = self.spawned().await;
            let initialize = child.recv().await;
            child.answer(&initialize, json!({})).await;
            child
        }

        async fn open_session(&mut self, folder: &str, sid: &str) -> FakeChild {
            let mut child = self
                .ready_worker(&new_session(json!(CLIENT_ID), folder))
                .await;
            let relayed = child.recv().await;
            child.answer(&relayed, json!({"sessionId": sid})).await;
            assert_eq!(self.client.recv().await["id"], CLIENT_ID);
            child
        }

        async fn prompt(&mut self, sid: &str) -> Value {
            self.client
                .send(&session_request(PROMPT_ID, SESSION_PROMPT, sid))
                .await;
            let answer = self.client.recv().await;
            assert_eq!(answer["id"], PROMPT_ID);
            answer
        }

        async fn assert_routed(&mut self, child: &mut FakeChild, sid: &str) {
            self.client
                .send(&session_request(PROMPT_ID, SESSION_PROMPT, sid))
                .await;
            let relayed = child.recv().await;
            assert_eq!(relayed["params"]["sessionId"], sid);
            child
                .answer(&relayed, json!({"stopReason": "end_turn"}))
                .await;
            assert_eq!(self.client.recv().await["id"], PROMPT_ID);
        }

        async fn assert_unrouted(&mut self, sid: &str) {
            let answer = self.prompt(sid).await;
            assert_eq!(answer["error"]["code"], METHOD_NOT_FOUND);
        }

        async fn announce(&mut self, child: &mut FakeChild, parent: &str, sid: &str) {
            let announced = notification(
                SESSION_UPDATE,
                json!({"sessionId": parent, "update": {"sessionUpdate": SUBAGENT_UPDATE, "sessionId": sid}}),
            );
            child.send(&announced).await;
            assert_eq!(self.client.recv().await, announced);
        }

        async fn list(&mut self) {
            self.client
                .send(&request(
                    json!(LIST_ID),
                    SESSION_LIST,
                    json!({"cursor": CLIENT_CURSOR}),
                ))
                .await;
        }
    }

    fn initialize_params() -> Value {
        json!({"protocolVersion": 1, "clientInfo": {"name": CLIENT_NAME}})
    }

    fn new_session(id: Value, folder: &str) -> Value {
        request(id, SESSION_NEW, json!({"cwd": folder, "mcpServers": []}))
    }

    fn session_request(id: i64, method: &str, sid: &str) -> Value {
        request(json!(id), method, json!({"sessionId": sid}))
    }

    fn ask(sid: &str) -> Value {
        request(
            json!(CHILD_ASK_ID),
            REQUEST_PERMISSION,
            json!({"sessionId": sid}),
        )
    }

    fn listed(sid: &str, updated_at: &str) -> Value {
        json!({"sessionId": sid, "cwd": FOLDER_A, "updatedAt": updated_at})
    }

    fn titled(sid: &str, updated_at: &str, title: &str) -> Value {
        let mut session = listed(sid, updated_at);
        session["title"] = json!(title);
        session
    }

    fn page(sessions: Vec<Value>, next_cursor: Option<&str>) -> Value {
        let mut page = json!({ "sessions": sessions });
        if let Some(cursor) = next_cursor {
            page["nextCursor"] = json!(cursor);
        }
        page
    }

    fn error_message(answer: &Value) -> &str {
        answer["error"]["message"].as_str().unwrap()
    }

    fn assert_names(answer: &Value, folder: &str, reason: &str) {
        let message = error_message(answer);
        assert!(
            message.contains(folder) && message.contains(reason),
            "{message}"
        );
    }

    #[test_case(Startup::Rejected, INIT_REJECTED ; "rejected_initialize")]
    #[test_case(Startup::Exited, CLOSED_OUTPUT ; "exit_before_ready")]
    #[test_case(Startup::Crashed, CRASH_REASON ; "crash_names_its_error")]
    #[tokio::test]
    async fn failed_startup_fails_queued_requests(startup: Startup, reason: &str) {
        let mut h = Harness::new(Protocol::V2).await;
        h.client
            .send(&new_session(json!(CLIENT_ID), FOLDER_A))
            .await;
        let mut child = h.spawned().await;
        let initialize = child.recv().await;
        match startup {
            Startup::Rejected => child.reject(&initialize, INIT_REJECTED).await,
            Startup::Exited => {
                drop(child.output);
                drop(child.errors);
            }
            Startup::Crashed => {
                let report = format!("{CRASH_COLOR}{CRASH_REASON}{CRASH_RESET}\n");
                child.errors.write_all(report.as_bytes()).await.unwrap();
                drop(child.output);
                drop(child.errors);
            }
        }

        let answer = h.client.recv().await;
        assert_eq!(answer["id"], CLIENT_ID);
        assert_names(&answer, FOLDER_A, reason);
        assert_eq!(
            child.input.next_line().await.unwrap(),
            None,
            "a queued request never reaches a worker that failed to start"
        );
    }

    #[test_case(json!(CLIENT_ID) ; "numeric_id")]
    #[test_case(json!(CLIENT_STRING_ID) ; "string_id")]
    #[tokio::test]
    async fn answers_return_under_the_client_id(client_id: Value) {
        let mut h = Harness::new(Protocol::V2).await;
        let mut child = h
            .ready_worker(&new_session(client_id.clone(), FOLDER_A))
            .await;
        let relayed = child.recv().await;
        assert_ne!(relayed["id"], client_id);

        child.answer(&relayed, json!({"sessionId": SESSION})).await;

        let answer = h.client.recv().await;
        assert_eq!(answer["id"], client_id);
        assert_eq!(answer["result"]["sessionId"], SESSION);
    }

    #[test_case(Protocol::V1, SESSION_NEW, None, json!({"sessionId": SESSION}), true ; "v1_new_binds_the_answered_id")]
    #[test_case(Protocol::V1, SESSION_LOAD, Some(SESSION), json!({}), true ; "v1_load_binds_the_named_id")]
    #[test_case(Protocol::V1, SESSION_RESUME, Some(SESSION), json!({}), false ; "v1_has_no_resume")]
    #[test_case(Protocol::V2, SESSION_NEW, None, json!({"sessionId": SESSION}), true ; "v2_new_binds_the_answered_id")]
    #[test_case(Protocol::V2, SESSION_RESUME, Some(SESSION), json!({}), true ; "v2_resume_binds_the_named_id")]
    #[test_case(Protocol::V2, SESSION_FORK, Some(SOURCE_SESSION), json!({"sessionId": SESSION}), true ; "v2_fork_binds_the_answered_id")]
    #[test_case(Protocol::V2, SESSION_LOAD, Some(SESSION), json!({}), false ; "v2_has_no_load")]
    #[tokio::test]
    async fn opening_methods_bind_per_protocol(
        protocol: Protocol,
        method: &str,
        named: Option<&str>,
        answer: Value,
        binds: bool,
    ) {
        let mut h = Harness::new(protocol).await;
        let mut params = json!({"cwd": FOLDER_A});
        if let Some(sid) = named {
            params["sessionId"] = json!(sid);
        }
        let mut child = h
            .ready_worker(&request(json!(CLIENT_ID), method, params))
            .await;
        let relayed = child.recv().await;
        assert_eq!(relayed["method"], method);
        assert!(
            h.router.session_folder(SESSION).is_none(),
            "{NOT_BOUND_YET}"
        );

        child.answer(&relayed, answer).await;
        assert_eq!(h.client.recv().await["id"], CLIENT_ID);

        if binds {
            assert_eq!(
                h.router.session_folder(SESSION),
                Some(PathBuf::from(FOLDER_A))
            );
            h.assert_routed(&mut child, SESSION).await;
        } else {
            assert!(h.router.session_folder(SESSION).is_none());
            h.assert_unrouted(SESSION).await;
        }
    }

    #[test_case(Protocol::V1, SESSION_CLOSE, true ; "v1_close_unbinds")]
    #[test_case(Protocol::V1, SESSION_DELETE, false ; "v1_has_no_delete")]
    #[test_case(Protocol::V2, SESSION_CLOSE, true ; "v2_close_unbinds")]
    #[test_case(Protocol::V2, SESSION_DELETE, true ; "v2_delete_unbinds")]
    #[tokio::test]
    async fn ending_methods_unbind_once_answered(protocol: Protocol, method: &str, unbinds: bool) {
        let mut h = Harness::new(protocol).await;
        let mut child = h.open_session(FOLDER_A, SESSION).await;
        let cancel = notification(SESSION_CANCEL, json!({"sessionId": SESSION}));
        h.client.send(&cancel).await;
        assert_eq!(child.recv().await, cancel);

        h.client
            .send(&session_request(CLOSE_ID, method, SESSION))
            .await;
        let relayed = child.recv().await;
        assert!(h.router.session_folder(SESSION).is_some(), "{STILL_BOUND}");
        child.answer(&relayed, json!({})).await;
        assert_eq!(h.client.recv().await["id"], CLOSE_ID);

        assert_eq!(h.router.session_folder(SESSION).is_none(), unbinds);
    }

    #[test_case(Protocol::V1 ; "v1")]
    #[test_case(Protocol::V2 ; "v2")]
    #[tokio::test]
    async fn cancel_request_ids_are_rewritten_both_ways(protocol: Protocol) {
        let mut h = Harness::new(protocol).await;
        let mut child = h.open_session(FOLDER_A, SESSION).await;

        h.client
            .send(&session_request(PROMPT_ID, SESSION_PROMPT, SESSION))
            .await;
        let prompt = child.recv().await;
        h.client.send(&cancel_request(json!(PROMPT_ID))).await;
        assert_eq!(child.recv().await, cancel_request(prompt["id"].clone()));
        child
            .answer(&prompt, json!({"stopReason": "cancelled"}))
            .await;
        assert_eq!(h.client.recv().await["id"], PROMPT_ID);

        child.send(&ask(SESSION)).await;
        let relayed_ask = h.client.recv().await;
        child.send(&cancel_request(json!(CHILD_ASK_ID))).await;
        assert_eq!(
            h.client.recv().await,
            cancel_request(relayed_ask["id"].clone())
        );
        let outcome = json!({"outcome": {"outcome": "cancelled"}});
        h.client.answer(&relayed_ask, outcome.clone()).await;
        assert_eq!(
            child.recv().await,
            json!({"jsonrpc": JSONRPC_VERSION, "id": CHILD_ASK_ID, "result": outcome})
        );
    }

    #[tokio::test]
    async fn asks_of_different_workers_never_collide() {
        let mut h = Harness::new(Protocol::V2).await;
        let mut alpha = h.open_session(FOLDER_A, SESSION).await;
        let mut beta = h.open_session(FOLDER_B, OTHER_SESSION).await;

        alpha.send(&ask(SESSION)).await;
        let alpha_ask = h.client.recv().await;
        beta.send(&ask(OTHER_SESSION)).await;
        let beta_ask = h.client.recv().await;
        assert_ne!(alpha_ask["id"], beta_ask["id"]);

        h.client
            .answer(&beta_ask, json!({"for": OTHER_SESSION}))
            .await;
        h.client.answer(&alpha_ask, json!({"for": SESSION})).await;
        assert_eq!(beta.recv().await["result"]["for"], OTHER_SESSION);
        assert_eq!(alpha.recv().await["result"]["for"], SESSION);
    }

    #[test_case(Protocol::V1 ; "v1")]
    #[test_case(Protocol::V2 ; "v2")]
    #[tokio::test]
    async fn subagents_route_to_their_parents_worker_until_an_ancestor_ends(protocol: Protocol) {
        let mut h = Harness::new(protocol).await;
        let mut child = h.open_session(FOLDER_A, SESSION).await;
        h.announce(&mut child, SESSION, SUBAGENT).await;
        h.announce(&mut child, SUBAGENT, GRANDCHILD).await;
        h.assert_routed(&mut child, SUBAGENT).await;
        h.assert_routed(&mut child, GRANDCHILD).await;

        h.client
            .send(&session_request(CLOSE_ID, SESSION_CLOSE, SESSION))
            .await;
        let close = child.recv().await;
        child.answer(&close, json!({})).await;
        assert_eq!(h.client.recv().await["id"], CLOSE_ID);
        h.assert_unrouted(SUBAGENT).await;
        h.assert_unrouted(GRANDCHILD).await;
    }

    #[test_case(Announcer::ParentsWorker, UNKNOWN_PARENT ; "unknown_parent")]
    #[test_case(Announcer::OtherWorker, SESSION ; "parent_of_another_worker")]
    #[tokio::test]
    async fn subagent_binds_only_under_a_parent_its_worker_runs(
        announcer: Announcer,
        parent: &str,
    ) {
        let mut h = Harness::new(Protocol::V2).await;
        let mut alpha = h.open_session(FOLDER_A, SESSION).await;
        let mut beta = h.open_session(FOLDER_B, OTHER_SESSION).await;
        let child = match announcer {
            Announcer::ParentsWorker => &mut alpha,
            Announcer::OtherWorker => &mut beta,
        };
        h.announce(child, parent, SUBAGENT).await;

        h.assert_unrouted(SUBAGENT).await;
    }

    #[tokio::test]
    async fn crash_fails_requests_naming_the_folder_until_the_session_ends() {
        let mut h = Harness::new(Protocol::V2).await;
        let mut child = h.open_session(FOLDER_A, SESSION).await;
        h.announce(&mut child, SESSION, SUBAGENT).await;
        h.client
            .send(&session_request(PROMPT_ID, SESSION_PROMPT, SESSION))
            .await;
        child.recv().await;
        child.send(&ask(SESSION)).await;
        let relayed_ask = h.client.recv().await;

        drop(child);

        let failed = h.client.recv().await;
        assert_eq!(failed["id"], PROMPT_ID);
        assert_names(&failed, FOLDER_A, CLOSED_OUTPUT);
        assert_eq!(
            h.client.recv().await,
            cancel_request(relayed_ask["id"].clone()),
            "the dead worker's ask is withdrawn"
        );
        assert!(h.router.session_folder(SESSION).is_none());
        for sid in [SESSION, SUBAGENT] {
            let later = h.prompt(sid).await;
            assert_names(&later, FOLDER_A, CLOSED_OUTPUT);
        }

        h.client
            .send(&session_request(CLOSE_ID, SESSION_CLOSE, SESSION))
            .await;
        let closed = h.client.recv().await;
        assert_eq!(closed["id"], CLOSE_ID);
        assert_names(&closed, FOLDER_A, CLOSED_OUTPUT);
        h.assert_unrouted(SESSION).await;
        h.assert_unrouted(SUBAGENT).await;
    }

    #[test_case(Protocol::V1, SESSION_LOAD ; "v1_load")]
    #[test_case(Protocol::V2, SESSION_RESUME ; "v2_resume")]
    #[tokio::test]
    async fn session_of_a_dead_worker_reopens_in_a_new_one(protocol: Protocol, method: &str) {
        let mut h = Harness::new(protocol).await;
        drop(h.open_session(FOLDER_A, SESSION).await);
        let gone = h.prompt(SESSION).await;
        assert_names(&gone, FOLDER_A, CLOSED_OUTPUT);

        let reopen = request(
            json!(CLIENT_ID),
            method,
            json!({"sessionId": SESSION, "cwd": FOLDER_A}),
        );
        let mut child = h.ready_worker(&reopen).await;
        let relayed = child.recv().await;
        child.answer(&relayed, json!({})).await;
        assert_eq!(h.client.recv().await["id"], CLIENT_ID);

        h.assert_routed(&mut child, SESSION).await;
    }

    #[tokio::test]
    async fn worker_whose_output_ended_takes_no_new_session() {
        let mut h = Harness::new(Protocol::V2).await;
        let FakeChild {
            mut input,
            output,
            errors: _held_until_the_end,
            ..
        } = h.open_session(FOLDER_A, SESSION).await;

        drop(output);
        assert_eq!(input.next_line().await.unwrap(), None, "{INPUT_OPEN}");

        h.client
            .send(&new_session(json!(CLIENT_ID), FOLDER_A))
            .await;
        assert_eq!(h.spawned().await.folder, Path::new(FOLDER_A));
    }

    #[tokio::test]
    async fn list_follows_pages_and_merges_stored_sessions_live_first() {
        let stored = vec![
            titled(SHARED_SESSION, NEWEST, STORED_TITLE),
            listed(STORED_SESSION, OLDEST),
        ];
        let mut h = Harness::with_stored(Protocol::V2, stored).await;
        let mut alpha = h.open_session(FOLDER_A, SESSION).await;
        let mut beta = h.open_session(FOLDER_B, OTHER_SESSION).await;

        h.list().await;
        let first = alpha.recv().await;
        assert_eq!(first["method"], SESSION_LIST);
        assert_eq!(first["params"], json!({}), "the client's cursor stays");
        alpha
            .answer(
                &first,
                page(vec![listed(SESSION, OLDER)], Some(NEXT_CURSOR)),
            )
            .await;
        let second = alpha.recv().await;
        assert_eq!(second["params"]["cursor"], NEXT_CURSOR);
        alpha
            .answer(
                &second,
                page(vec![titled(SHARED_SESSION, OLDER, LIVE_TITLE)], None),
            )
            .await;
        let beta_list = beta.recv().await;
        beta.answer(&beta_list, page(vec![listed(OTHER_SESSION, NEWEST)], None))
            .await;

        let answer = h.client.recv().await;
        assert_eq!(answer["id"], LIST_ID);
        assert_eq!(
            answer["result"],
            page(
                vec![
                    listed(OTHER_SESSION, NEWEST),
                    listed(SESSION, OLDER),
                    titled(SHARED_SESSION, OLDER, LIVE_TITLE),
                    listed(STORED_SESSION, OLDEST),
                ],
                None
            )
        );
    }

    #[tokio::test]
    async fn list_with_no_worker_answers_the_store() {
        let stored = vec![listed(STORED_SESSION, OLDEST)];
        let mut h = Harness::with_stored(Protocol::V1, stored.clone()).await;

        h.list().await;

        assert_eq!(h.client.recv().await["result"], page(stored, None));
    }

    #[tokio::test(start_paused = true)]
    async fn list_leaves_out_a_worker_that_does_not_answer() {
        let mut h = Harness::new(Protocol::V2).await;
        let mut alpha = h.open_session(FOLDER_A, SESSION).await;
        let mut silent = h.open_session(FOLDER_B, OTHER_SESSION).await;

        h.list().await;
        let alpha_list = alpha.recv().await;
        assert_eq!(silent.recv().await["method"], SESSION_LIST);
        alpha
            .answer(&alpha_list, page(vec![listed(SESSION, OLDER)], None))
            .await;

        assert_eq!(
            h.client.recv().await["result"],
            page(vec![listed(SESSION, OLDER)], None)
        );
    }

    #[tokio::test]
    async fn list_cancel_reaches_every_worker() {
        let mut h = Harness::new(Protocol::V2).await;
        let mut alpha = h.open_session(FOLDER_A, SESSION).await;
        let mut beta = h.open_session(FOLDER_B, OTHER_SESSION).await;
        h.list().await;
        let alpha_list = alpha.recv().await;
        let beta_list = beta.recv().await;

        h.client.send(&cancel_request(json!(LIST_ID))).await;

        assert_eq!(alpha.recv().await, cancel_request(alpha_list["id"].clone()));
        assert_eq!(beta.recv().await, cancel_request(beta_list["id"].clone()));
        let answer = h.client.recv().await;
        assert_eq!(answer["id"], LIST_ID);
        assert_eq!(answer["error"]["code"], REQUEST_CANCELLED);
    }

    #[tokio::test]
    async fn one_worker_per_folder_gets_initialize_before_queued_requests() {
        let mut h = Harness::new(Protocol::V2).await;
        for (n, folder) in [FOLDER_A, FOLDER_B, FOLDER_A].into_iter().enumerate() {
            h.client.send(&new_session(json!(n), folder)).await;
        }
        let mut alpha = h.spawned().await;
        let beta = h.spawned().await;
        assert_eq!(alpha.folder, Path::new(FOLDER_A));
        assert_eq!(beta.folder, Path::new(FOLDER_B));

        let initialize = alpha.recv().await;
        assert_eq!(initialize["method"], INITIALIZE);
        assert_eq!(initialize["params"], initialize_params());
        alpha.answer(&initialize, json!({})).await;
        for _ in 0..2 {
            let relayed = alpha.recv().await;
            assert_eq!(relayed["method"], SESSION_NEW);
            assert_eq!(relayed["params"]["cwd"], FOLDER_A);
        }
        assert!(h.spawned_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn shutdown_closes_worker_input() {
        let mut h = Harness::new(Protocol::V2).await;
        let FakeChild {
            mut input, output, ..
        } = h.open_session(FOLDER_A, SESSION).await;
        let worker_exits = async move {
            while input.next_line().await.unwrap().is_some() {}
            drop(output);
        };

        tokio::join!(h.router.shutdown(), worker_exits);
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::plain_text;

    #[test_case("plain", "plain" ; "no_escapes")]
    #[test_case("\x1b[1;31merror\x1b[0m: bad", "error: bad" ; "colors")]
    #[test_case("\x1b[2Kcleared", "cleared" ; "erase_line")]
    #[test_case("\x1b]0;owned\x07title", "0;ownedtitle" ; "osc_loses_its_escape_and_bell")]
    #[test_case("over\rwrite\x08", "overwrite" ; "carriage_return_and_backspace")]
    #[test_case("\u{9b}31mred", "31mred" ; "c1_csi")]
    #[test_case("a\tb\n", "a\tb\n" ; "tab_and_newline_kept")]
    fn plain_text_keeps_only_text(line: &str, expected: &str) {
        assert_eq!(plain_text(line), expected);
    }
}
