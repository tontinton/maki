//! The v2 session methods, as a client of the process's host, which the
//! dispatch loop answers in the order the client sent them. What the client
//! hears of a session after the answer is its [`pump`]'s.
//!
//! A prompt is answered once inserted, with its user message's id, which is
//! its `idempotencyKey`, the command's key. One a busy session holds waits
//! in the queue. A retry with the key gets the same answer, and a
//! `$/cancel_request` takes the prompt off the queue while it waits there.
//!
//! A child session is the host's: the client can cancel it where it was
//! offered to, and a maki client can prompt it with `_sh.maki/subagent/send`
//! where that was offered, and nothing else.

use std::collections::HashMap;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use agent_client_protocol_schema::v2::{
    AGENT_METHOD_NAMES, AvailableCommand, CancelSessionNotification, CancelTerminalRequest,
    CancelTerminalResponse, CancelToolCallRequest, CancelToolCallResponse, CloseSessionRequest,
    CloseSessionResponse, DeleteSessionRequest, DeleteSessionResponse, ForkSessionRequest,
    ForkSessionResponse, Meta, NewSessionRequest, NewSessionResponse, PromptRequest, ReplayFrom,
    ResumeSessionRequest, ResumeSessionResponse, SessionConfigOption, SessionConfigOptionValue,
    SessionId as AcpSessionId, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse,
};
use futures::StreamExt;
use maki_otel::emit::{START_FRESH, START_RESUME, session_started};
use maki_protocol::{
    ApiError, CancelTarget, Command, CommandAck, CommandKey, ConfigChange, EventStream, LoginSite,
    OpenSession, Policy, PromptInput, QueueItemId, ResumePoint, SessionApi, SessionEvent,
    SessionId as HostSessionId, SessionInfo, SessionView, StartConfig, SubscribeRequest,
    Subscription, SubscriptionId, ToolCallId,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use crate::connection::{Connection, METHOD_NOT_FOUND, Request, Responder, RpcError, lock};
use crate::front::{
    self, Front, Held, Incoming, Leftover, Methods, api_error, invalid_params, not_found, parse,
};
use crate::methods::{self, MODEL_CONFIG_ID};
use crate::pump::{command_key, encode, send_apart};
use crate::router::Router;
use crate::v2::codec::{
    self, Abilities, EPOCH_KEY, Encoder, MODE_CONFIG, Peer, SEQ_REPLAY, Wire, YOLO_CONFIG,
};
use crate::v2::extensions::{self, Call, Paste};
use crate::v2::login::{AUTH_LOGIN, AUTH_LOGOUT, LoginFolder, Logins};
use crate::v2::pump::{self, Prompted, PumpParams, Shared};
use crate::v2::{Client, Local, translate};

const SESSION_NEW: &str = AGENT_METHOD_NAMES.session_new;
const SESSION_RESUME: &str = AGENT_METHOD_NAMES.session_resume;
const SESSION_FORK: &str = AGENT_METHOD_NAMES.session_fork;
const SESSION_PROMPT: &str = AGENT_METHOD_NAMES.session_prompt;
const SESSION_SET_CONFIG_OPTION: &str = AGENT_METHOD_NAMES.session_set_config_option;
const SESSION_CLOSE: &str = AGENT_METHOD_NAMES.session_close;
const SESSION_DELETE: &str = AGENT_METHOD_NAMES.session_delete;
const TOOL_CALL_CANCEL: &str = AGENT_METHOD_NAMES.tool_call_cancel;
const TERMINAL_CANCEL: &str = AGENT_METHOD_NAMES.terminal_cancel;
const METHODS: Methods = Methods {
    opens: &[SESSION_NEW, SESSION_RESUME, SESSION_FORK],
    served: &[
        SESSION_NEW,
        SESSION_RESUME,
        SESSION_FORK,
        SESSION_PROMPT,
        SESSION_SET_CONFIG_OPTION,
        SESSION_CLOSE,
        SESSION_DELETE,
        TOOL_CALL_CANCEL,
        TERMINAL_CANCEL,
        AUTH_LOGIN,
        AUTH_LOGOUT,
        extensions::STEER,
        extensions::QUEUE_MOVE,
        extensions::SUBAGENT_SEND,
        extensions::TOOL_BACKGROUND,
        extensions::BTW,
        extensions::SHELL,
        extensions::RELOAD,
        extensions::ATTEND,
        extensions::AUTH_CODE,
    ],
};
const EMPTY_PROMPT: &str = "a prompt needs at least one content block";
const UNKNOWN_CONFIG: &str = "unknown config option";
const UNKNOWN_MODE: &str = "unknown mode";
const WRONG_VALUE_TYPE: &str = "the value is not of the option's type";
const UNKNOWN_REPLAY: &str = "a replay position this agent does not take";
const UNKNOWN_CURSOR: &str = "no cursor of this session";
const NOT_CANCELLABLE: &str = "not a call that can be cancelled now";
const CHILD_SESSION: &str = "a subagent's session, which only takes a cancel";
const NOT_A_CHILD: &str = "not a subagent's session this connection serves";

/// Keyed by the id the client names the session with, the host's own.
pub(crate) type Sessions = Arc<Mutex<HashMap<HostSessionId, Session>>>;

pub(crate) struct Session {
    pump: AbortOnDropHandle<()>,
    state: Shared,
    /// Where the host runs it, which a login of this connection is for.
    cwd: PathBuf,
}

impl Session {
    /// Once the host ended the session, the pump tells the end, its final
    /// state included. If the host did not end it, `abort` stops the pump
    /// at once instead. Either way the pump is awaited, since an aborted
    /// task may still be inside a poll that sends.
    async fn end(self, abort: bool) {
        if abort {
            self.pump.abort();
        }
        let _ = self.pump.await;
        let mut state = lock(&self.state);
        state.live = None;
        state.fail_held(&RpcError::cancelled());
    }
}

impl Held for Sessions {
    fn holds(&self, sid: &str) -> bool {
        lock(self).contains_key(&HostSessionId(sid.to_owned()))
    }
}

/// A session the host opened, whose pump starts once the open is answered:
/// a client drops updates for a session id it does not know yet.
struct Opened {
    params: PumpParams,
    events: EventStream,
    cwd: PathBuf,
}

/// What a client opening a session is told of what came before.
enum Replay {
    /// `session/new` and `session/fork`: nothing. The answer carries the
    /// config and the commands.
    Nothing,
    /// `session/resume` with no `replayFrom`: the state as it is now.
    State,
    /// `replayFrom: start`: the whole history, then the state.
    Start,
    /// A maki peer's `_sh.maki/seq`: what it has not read, then the state.
    Since(ResumePoint),
}

impl Replay {
    fn point(&self) -> Option<ResumePoint> {
        match self {
            Self::Since(point) => Some(point.clone()),
            _ => None,
        }
    }

    fn history(&self) -> bool {
        matches!(self, Self::Start | Self::Since(_))
    }
}

/// The v2 half of a client connection, which serves it once its
/// `initialize` asks for v2.
pub(crate) struct Frontend {
    host: Arc<dyn SessionApi>,
    /// The folder this process started in, which an editor's login before
    /// any session signs in with.
    launch_dir: PathBuf,
    home: Option<PathBuf>,
    /// `false` keeps every tool call blocking.
    background: bool,
    /// Where the client sits, which decides how a login reaches it.
    site: LoginSite,
    client: Arc<Mutex<Client>>,
    sessions: Sessions,
}

impl Frontend {
    pub(crate) fn new(
        host: Arc<dyn SessionApi>,
        launch_dir: PathBuf,
        home: Option<PathBuf>,
        background: bool,
        site: LoginSite,
    ) -> Self {
        Self {
            host,
            launch_dir,
            home,
            background,
            site,
            client: Arc::default(),
            sessions: Sessions::default(),
        }
    }

    pub(crate) fn front(
        &self,
        router: Router,
        inbox: UnboundedSender<Incoming>,
        relay_enabled: bool,
    ) -> Front<Local, Sessions> {
        let local = Local {
            host: Arc::downgrade(&self.host),
            client: Arc::clone(&self.client),
        };
        Front {
            relay: router.handler(local),
            router,
            inbox,
            held: Arc::clone(&self.sessions),
            launch_dir: self.launch_dir.clone(),
            relay_enabled,
            methods: &METHODS,
        }
    }

    /// Serves the client until its input ends, and hands back what the
    /// connection still holds, let go of: no pump reconnects after this.
    pub(crate) async fn run(
        self,
        conn: Connection,
        mut incoming: UnboundedReceiver<Incoming>,
    ) -> Leftover {
        let mut server = Server {
            logins: Logins::new(Arc::clone(&self.host), conn.clone(), self.site),
            signing_in: Vec::new(),
            conn,
            frontend: self,
            closing: HashMap::new(),
        };
        while let Some(next) = incoming.recv().await {
            match next {
                Incoming::Request(request) => server.handle(request).await,
                Incoming::Cancel(params) => server.cancel(params).await,
            }
        }
        let Server {
            frontend, closing, ..
        } = server;
        for teardown in closing.into_values() {
            let _ = teardown.await;
        }
        mem::take(&mut *lock(&frontend.sessions))
            .into_values()
            .fold(Leftover::default(), |mut leftover, session| {
                if let Some(subscription) = lock(&session.state).live.take() {
                    leftover.subscriptions.push(subscription);
                }
                leftover.pumps.push(session.pump);
                leftover
            })
    }
}

/// Owned by the dispatch loop, which takes one request at a time like the
/// client sent them.
struct Server {
    conn: Connection,
    frontend: Frontend,
    /// Closes and deletes still winding down, which answer once done, so a
    /// resume of one waits for it, and the end of the connection for all
    /// of them.
    closing: HashMap<HostSessionId, JoinHandle<()>>,
    logins: Logins,
    /// The `auth/login`s still running, given up when the connection ends.
    signing_in: Vec<AbortOnDropHandle<()>>,
}

impl Server {
    async fn handle(&mut self, request: Request) {
        let Request {
            method,
            params,
            responder,
        } = request;
        let opened = match method.as_str() {
            SESSION_NEW => self.new_session(params).await,
            SESSION_RESUME => self.resume(params).await,
            SESSION_FORK => self.fork(params).await,
            SESSION_PROMPT => {
                return self
                    .prompt(params, responder, |input| Command::Prompt { input })
                    .await;
            }
            SESSION_CLOSE => return self.close(params, responder),
            SESSION_DELETE => return self.delete(params, responder),
            AUTH_LOGIN => return self.login(params, responder),
            method if extensions::METHODS.contains(&method) => {
                return self.extension(method, params, responder).await;
            }
            _ => {
                let answer = match method.as_str() {
                    SESSION_SET_CONFIG_OPTION => self.set_config(params).await,
                    TOOL_CALL_CANCEL => self.cancel_call(params).await,
                    TERMINAL_CANCEL => self.cancel_terminal(params).await,
                    AUTH_LOGOUT => self.logout(&params).await,
                    _ => Err(RpcError::new(METHOD_NOT_FOUND, method.clone())),
                };
                return responder.respond(answer);
            }
        };
        match opened {
            Ok((answer, opened)) => {
                responder.respond(Ok(answer));
                self.install(opened);
            }
            Err(e) => responder.respond(Err(e)),
        }
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<HostSessionId, Session>> {
        lock(&self.frontend.sessions)
    }

    /// The session this connection serves that `sid` names, itself or as
    /// one of its children.
    fn owner(&self, sid: &HostSessionId) -> Option<Shared> {
        self.sessions()
            .iter()
            .find(|(root, session)| {
                *root == sid || lock(&session.state).view.subagents.contains_key(sid)
            })
            .map(|(_, session)| Arc::clone(&session.state))
    }

    /// A child session runs no prompt or config of its own, and its end is
    /// its parent's to decide.
    fn refuse_child(&self, sid: &HostSessionId) -> Result<(), RpcError> {
        let child = self
            .owner(sid)
            .is_some_and(|shared| lock(&shared).view.subagents.contains_key(sid));
        if child {
            return Err(invalid_params(&format!("{CHILD_SESSION}: {sid}")));
        }
        Ok(())
    }

    /// A root session this connection serves.
    fn root(&self, sid: &HostSessionId) -> Result<Shared, RpcError> {
        self.refuse_child(sid)?;
        self.sessions()
            .get(sid)
            .map(|session| Arc::clone(&session.state))
            .ok_or_else(|| not_found(&sid.0))
    }

    fn policy(&self) -> Policy {
        let questions = lock(&self.frontend.client).subscriber.asks.question;
        front::policy(self.frontend.background, questions)
    }

    /// Winds `sid` down off the dispatch loop, after a close or delete
    /// still winding it down.
    fn spawn_teardown(
        &mut self,
        sid: HostSessionId,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        let earlier = self.closing.remove(&sid);
        let teardown = tokio::spawn(async move {
            if let Some(earlier) = earlier {
                let _ = earlier.await;
            }
            work.await;
        });
        self.closing.retain(|_, teardown| !teardown.is_finished());
        self.closing.insert(sid, teardown);
    }

    async fn open(&self, open: OpenSession) -> Result<SessionInfo, RpcError> {
        let start = match open {
            OpenSession::Resume { .. } => START_RESUME,
            _ => START_FRESH,
        };
        let info = self
            .frontend
            .host
            .open(open)
            .await
            .map_err(|e| api_error(&e, &self.frontend.host.info()))?;
        session_started(start, Some(info.id.0.as_str()));
        Ok(info)
    }

    async fn new_session(&mut self, params: Value) -> Result<(Value, Opened), RpcError> {
        let request: NewSessionRequest = parse(params)?;
        let info = self
            .open(OpenSession::New {
                id: None,
                cwd: request.cwd.0,
                policy: self.policy(),
                config: StartConfig::default(),
                mcp_servers: translate::mcp_servers(&request.mcp_servers),
            })
            .await?;
        let opened = self
            .attach(&info, Shared::default(), None, &Replay::Nothing, None)
            .await?;
        let (config, commands, meta) = setup(&opened);
        let answer = NewSessionResponse::new(info.id.0.clone())
            .config_options(config)
            .available_commands(commands)
            .meta(meta);
        Ok((encode(answer)?, opened))
    }

    /// Resuming a session this connection serves takes its subscription
    /// over, after its pump told what its stream still held, and the prompts
    /// it holds carry over. Any other session is opened, after a close still
    /// winding down for it.
    async fn resume(&mut self, params: Value) -> Result<(Value, Opened), RpcError> {
        let request: ResumeSessionRequest = parse(params)?;
        let maki_peer = lock(&self.frontend.client).peer == Peer::Maki;
        let replay = match &request.replay_from {
            None => Replay::State,
            Some(ReplayFrom::Start(_)) => Replay::Start,
            Some(ReplayFrom::Other(other)) if maki_peer && other.type_ == SEQ_REPLAY => {
                Replay::Since(translate::resume_point(other)?)
            }
            Some(_) => return Err(invalid_params(&UNKNOWN_REPLAY)),
        };
        let sid = host_id(&request.session_id);
        if let Some(teardown) = self.closing.remove(&sid) {
            let _ = teardown.await;
        }
        let info = self
            .open(OpenSession::Resume {
                id: sid.clone(),
                cwd: Some(request.cwd.0),
                policy: self.policy(),
                config: StartConfig::default(),
                mcp_servers: translate::mcp_servers(&request.mcp_servers),
            })
            .await?;
        let replaced = self.sessions().remove(&sid);
        let (state, rebind, draining) = match replaced {
            Some(Session { pump, state, .. }) => {
                let rebind = lock(&state).live.take();
                (state, rebind, Some(pump))
            }
            None => (Shared::default(), None, None),
        };
        let opened = self.attach(&info, state, rebind, &replay, draining).await?;
        let (config, commands, meta) = setup(&opened);
        let answer = ResumeSessionResponse::new()
            .config_options(config)
            .available_commands(commands)
            .meta(meta);
        Ok((encode(answer)?, opened))
    }

    /// At the cursor the client names, or where the host can cut last. The
    /// host checks the cursor against its own history, so one of another
    /// session is refused as never announced.
    async fn fork(&mut self, params: Value) -> Result<(Value, Opened), RpcError> {
        let request: ForkSessionRequest = parse(params)?;
        let at = request
            .cursor_id
            .as_ref()
            .map(|id| {
                codec::cursor(&id.0)
                    .ok_or_else(|| invalid_params(&format!("{UNKNOWN_CURSOR}: {}", id.0)))
            })
            .transpose()?;
        let info = self
            .open(OpenSession::Fork {
                source: host_id(&request.session_id),
                id: None,
                cwd: Some(request.cwd.0),
                at,
                policy: self.policy(),
                config: StartConfig::default(),
                mcp_servers: translate::mcp_servers(&request.mcp_servers),
            })
            .await?;
        let opened = self
            .attach(&info, Shared::default(), None, &Replay::Nothing, None)
            .await?;
        let (config, commands, meta) = setup(&opened);
        let answer = ForkSessionResponse::new(info.id.0.clone())
            .config_options(config)
            .available_commands(commands)
            .meta(meta);
        Ok((encode(answer)?, opened))
    }

    /// Subscribes, and folds the catch-up into the view and the encoder the
    /// pump starts from, telling the client what `replay` asks for of it.
    /// The encoder learns the history either way, so a later reset tells a
    /// client what to drop of what it holds. A plain client hears only
    /// history between the request and `replay_complete`, so the rest of a
    /// replay waits until after it (v2 "Replay complete"). A maki client
    /// reads every event, so it gets them in order. Its asks wait for the
    /// pump. A stream that ends before its catch-up does fails the open,
    /// and the prompts `state` holds with it.
    async fn attach(
        &self,
        info: &SessionInfo,
        state: Shared,
        rebind: Option<SubscriptionId>,
        replay: &Replay,
        draining: Option<AbortOnDropHandle<()>>,
    ) -> Result<Opened, RpcError> {
        let client = lock(&self.frontend.client).clone();
        let request = SubscribeRequest {
            session: info.id.clone(),
            subscriber: lock(&state).subscriber(&client.subscriber),
            resume: replay.point(),
            rebind: rebind.clone(),
        };
        let subscribed = self.frontend.host.subscribe(request).await;
        let Subscription {
            id,
            epoch,
            mut events,
        } = match subscribed {
            Ok(subscription) => subscription,
            Err(e) => {
                if let Some(pump) = draining {
                    pump.abort();
                    let _ = pump.await;
                }
                self.abandon(rebind.as_ref(), &state).await;
                return Err(api_error(&e, &self.frontend.host.info()));
            }
        };
        // The subscription it served by is taken over, so its stream ended.
        if let Some(pump) = draining {
            let _ = pump.await;
        }
        let mut abilities = Abilities::of(&info.host);
        abilities.subagent_send &= client.extensions.serves(extensions::SUBAGENT_SEND);
        let mut encoder = Encoder::new(
            info.id.clone(),
            id.clone(),
            client.peer,
            info.cwd.clone(),
            self.frontend.home.clone(),
            abilities.clone(),
        );
        let in_order = client.peer == Peer::Maki;
        let mut view = SessionView::default();
        let mut held_back = Vec::new();
        let mut caught_up_at = None;
        while let Some(event) = events.next().await {
            view.apply(&event);
            let caught_up = matches!(event.event, SessionEvent::ReplayComplete);
            for wire in encoder.encode(&view, &event) {
                let Wire::Update(update) = wire else {
                    continue;
                };
                if !replay.history() {
                    continue;
                }
                if caught_up || in_order || in_history(&update.update) {
                    pump::send(&self.conn, &update);
                } else {
                    held_back.push(update);
                }
            }
            if caught_up {
                caught_up_at = Some(event.seq);
                break;
            }
        }
        let Some(seq) = caught_up_at else {
            self.abandon(Some(&id), &state).await;
            let ended = ApiError::Ended {
                session: info.id.clone(),
            };
            return Err(api_error(&ended, &self.frontend.host.info()));
        };
        for update in &held_back {
            pump::send(&self.conn, update);
        }
        if !matches!(replay, Replay::Nothing) {
            for wire in encoder.current_state(&view) {
                if let Wire::Update(update) = wire {
                    pump::send(&self.conn, &update);
                }
            }
        }
        {
            let mut state = lock(&state);
            state.view = view;
            state.live = Some(id.clone());
            state.abilities = abilities;
        }
        let params = PumpParams {
            session: info.id.clone(),
            subscription: id,
            epoch,
            seq,
            subscriber: client.subscriber,
            conn: self.conn.clone(),
            host: Arc::downgrade(&self.frontend.host),
            encoder,
            state,
        };
        Ok(Opened {
            params,
            events,
            cwd: info.cwd.clone(),
        })
    }

    /// An open that failed past its subscribe lets the subscription go, so
    /// the host routes its asks elsewhere, and fails what the client waits on.
    async fn abandon(&self, subscription: Option<&SubscriptionId>, state: &Shared) {
        lock(state).fail_held(&RpcError::cancelled());
        let Some(subscription) = subscription else {
            return;
        };
        if let Err(e) = self.frontend.host.detach(subscription).await {
            debug!(error = %e, "the subscription was gone already");
        }
    }

    fn install(&mut self, opened: Opened) {
        let Opened {
            params,
            events,
            cwd,
        } = opened;
        let sid = params.session.clone();
        let state = Arc::clone(&params.state);
        let session = Session {
            pump: pump::spawn(params, events),
            state,
            cwd,
        };
        self.sessions().insert(sid, session);
    }

    /// Sent as typed, a leading slash command included, which the host
    /// expands, as the command `make` wraps it in: a prompt, or a steer.
    /// Answered once inserted, see [`pump`].
    async fn prompt(
        &mut self,
        params: Value,
        responder: Responder,
        make: fn(PromptInput) -> Command,
    ) {
        let request: PromptRequest = match parse(params) {
            Ok(request) => request,
            Err(e) => return responder.respond(Err(e)),
        };
        if request.prompt.is_empty() {
            return responder.respond(Err(invalid_params(&EMPTY_PROMPT)));
        }
        let input = match translate::prompt_input(&request.prompt) {
            Ok(input) => input,
            Err(e) => return responder.respond(Err(e)),
        };
        let sid = host_id(&request.session_id);
        let shared = match self.root(&sid) {
            Ok(shared) => shared,
            Err(e) => return responder.respond(Err(e)),
        };
        let key = request
            .idempotency_key
            .map_or_else(command_key, |key| CommandKey(key.as_str().to_owned()));
        let item = QueueItemId(key.0.clone());
        // Under the lock, so a cancel that came already finds the prompt
        // held.
        let prompted = {
            let mut state = lock(&shared);
            self.withdraw_on_cancel(&responder, &shared, item.clone());
            state.prompt(&item, input.clone(), responder)
        };
        let subscription = match prompted {
            Prompted::Send(subscription) => subscription,
            Prompted::Answered | Prompted::Waiting => return,
            Prompted::Gone(responder) => return responder.respond(Err(not_found(&sid.0))),
        };
        let sent = self
            .frontend
            .host
            .send(&subscription, key, make(input))
            .await;
        let (withdraw, inserted) = {
            let mut state = lock(&shared);
            match sent {
                Ok(CommandAck::Queued { .. }) => (state.queued(&item), None),
                // Nothing was queued, like for a plugin's command, which ran
                // already.
                Ok(_) => (false, state.insert_live(&item)),
                Err(e) => {
                    state.refuse(&item, &api_error(&e, &self.frontend.host.info()));
                    (false, None)
                }
            }
        };
        if let Some(update) = inserted {
            pump::notify(&self.conn, &sid, update);
        }
        if withdraw {
            withdraw_item(self.frontend.host.as_ref(), &subscription, item).await;
        }
    }

    /// A `$/cancel_request` withdraws a prompt still waiting in the queue,
    /// and once it runs it goes in as usual (v2 "Prompts during active
    /// work"). A client that went away cancels nothing: detaching never
    /// stops the work. Decided off the reader, so the callback takes no
    /// lock, and may be set while the session's is held.
    fn withdraw_on_cancel(&self, responder: &Responder, shared: &Shared, item: QueueItemId) {
        let conn = self.conn.clone();
        let host = Arc::downgrade(&self.frontend.host);
        let shared = Arc::clone(shared);
        responder.on_cancel(move || {
            if conn.is_closed() {
                return;
            }
            tokio::spawn(async move {
                let Some(subscription) = lock(&shared).withdraw(&item) else {
                    return;
                };
                if let Some(host) = host.upgrade() {
                    withdraw_item(host.as_ref(), &subscription, item).await;
                }
            });
        });
    }

    /// Cancels the session's foreground work and the prompts it holds, as
    /// v2 means. On a child it cancels that child's work, where its
    /// `subagent_update` offered to.
    async fn cancel(&self, params: Value) {
        let request = match serde_json::from_value::<CancelSessionNotification>(params) {
            Ok(request) => request,
            Err(e) => {
                warn!(error = %e, "unreadable session/cancel");
                return;
            }
        };
        let sid = host_id(&request.session_id);
        let Some(shared) = self.owner(&sid) else {
            warn!(session_id = %sid, "cancel for an unknown session");
            return;
        };
        let (subscription, target) = {
            let state = lock(&shared);
            let target = match state.view.subagents.get(&sid) {
                None => CancelTarget::All,
                Some(child) if state.abilities.cancel_subagent && child.ended.is_none() => {
                    CancelTarget::Subagent { child: sid.clone() }
                }
                Some(_) => {
                    warn!(session_id = %sid, "cancel for a child that cannot be cancelled");
                    return;
                }
            };
            (state.live.clone(), target)
        };
        let Some(subscription) = subscription else {
            return;
        };
        let cancel = Command::Cancel { target };
        if let Err(e) = self
            .frontend
            .host
            .send(&subscription, command_key(), cancel)
            .await
        {
            warn!(session_id = %sid, error = %e, "cancel not taken");
        }
    }

    async fn cancel_call(&self, params: Value) -> Result<Value, RpcError> {
        let request: CancelToolCallRequest = parse(params)?;
        let call = ToolCallId(request.tool_call_id.0.to_string());
        self.cancel_tool(&request.session_id.0, call, false).await?;
        encode(CancelToolCallResponse::new())
    }

    /// A terminal is a `bash` call's, under the call's id.
    async fn cancel_terminal(&self, params: Value) -> Result<Value, RpcError> {
        let request: CancelTerminalRequest = parse(params)?;
        let call = ToolCallId(request.terminal_id.0.to_string());
        self.cancel_tool(&request.session_id.0, call, true).await?;
        encode(CancelTerminalResponse::new())
    }

    /// Only a root call the client was offered to cancel, which v2 confirms
    /// with its final status. The host refuses one that ended since.
    async fn cancel_tool(
        &self,
        session: &str,
        call: ToolCallId,
        terminal: bool,
    ) -> Result<(), RpcError> {
        let sid = HostSessionId(session.to_owned());
        let shared = self.owner(&sid).ok_or_else(|| not_found(session))?;
        let subscription = {
            let state = lock(&shared);
            let offered = state.abilities.cancel_tool
                && !state.view.subagents.contains_key(&sid)
                && state
                    .view
                    .root
                    .calls
                    .get(&call)
                    .is_some_and(|called| codec::cancellable(&called.call, terminal));
            if !offered {
                return Err(invalid_params(&format!("{NOT_CANCELLABLE}: {call}")));
            }
            state.live.clone().ok_or_else(|| not_found(session))?
        };
        let cancel = Command::Cancel {
            target: CancelTarget::Tool { call },
        };
        self.frontend
            .host
            .send(&subscription, command_key(), cancel)
            .await
            .map(drop)
            .map_err(|e| api_error(&e, &self.frontend.host.info()))
    }

    /// The host checks the value itself, like a model against its policy.
    async fn set_config(&self, params: Value) -> Result<Value, RpcError> {
        let request: SetSessionConfigOptionRequest = parse(params)?;
        let sid = host_id(&request.session_id);
        let shared = self.root(&sid)?;
        let change = config_change(&request.config_id.0, &request.value)?;
        let subscription = lock(&shared)
            .live
            .clone()
            .ok_or_else(|| not_found(&sid.0))?;
        let command = Command::Config {
            change: change.clone(),
        };
        self.frontend
            .host
            .send(&subscription, command_key(), command)
            .await
            .map_err(|e| api_error(&e, &self.frontend.host.info()))?;
        let state = lock(&shared);
        let mut config = state.view.config.clone().ok_or_else(|| not_found(&sid.0))?;
        match change {
            ConfigChange::Model { model } => config.model = model,
            ConfigChange::Mode { mode } => config.mode = mode,
            ConfigChange::Yolo { on } => config.yolo = on,
            _ => {}
        }
        let options = codec::config_options(&config, &state.view.models);
        encode(SetSessionConfigOptionResponse::new(options))
    }

    fn opens_pages(&self) -> bool {
        lock(&self.frontend.client).opens_pages()
    }

    async fn logout(&self, params: &Value) -> Result<Value, RpcError> {
        let (opens_pages, peer) = {
            let client = lock(&self.frontend.client);
            (client.opens_pages(), client.peer)
        };
        self.logins.logout(params, opens_pages, peer).await
    }

    fn login(&mut self, params: Value, responder: Responder) {
        let opens_pages = self.opens_pages();
        let folder = self.login_folder();
        self.signing_in.retain(|login| !login.is_finished());
        if let Some(login) = self.logins.login(params, opens_pages, folder, responder) {
            self.signing_in.push(login);
        }
    }

    /// ACP's `auth/login` names no session, so a login is for the folder
    /// every session of this connection runs in, when they share one. An
    /// editor signs in before it opens any, so with none it may be the
    /// folder this process started in. A host that loads each folder's
    /// plugins apart, like `maki serve` under `maki acp --attach`, then
    /// signs in with that folder's.
    fn login_folder(&self) -> LoginFolder {
        let sessions = self.sessions();
        let mut folders = sessions.values().map(|session| &session.cwd);
        let Some(first) = folders.next() else {
            return LoginFolder::Launch(self.frontend.launch_dir.clone());
        };
        LoginFolder::Shared(folders.all(|cwd| cwd == first).then(|| first.clone()))
    }

    /// Only the extensions this client was offered, see [`extensions`].
    async fn extension(&mut self, method: &str, params: Value, responder: Responder) {
        if !lock(&self.frontend.client).extensions.serves(method) {
            return responder.respond(Err(RpcError::new(METHOD_NOT_FOUND, method)));
        }
        let answer = match method {
            extensions::STEER => {
                return self
                    .prompt(params, responder, |input| Command::Steer { input })
                    .await;
            }
            extensions::TOOL_BACKGROUND => return self.move_call(params, responder).await,
            extensions::ATTEND => self.attend(params).await,
            extensions::AUTH_CODE => self.paste(params).await,
            _ => self.session_call(method, params).await,
        };
        responder.respond(answer);
    }

    /// A child's command goes through its root's subscription.
    async fn session_call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let Call {
            session,
            command,
            answer,
        } = extensions::call(method, params)?;
        let shared = match command {
            Command::SubagentSend { .. } => self.child(&session)?,
            _ => self.root(&session)?,
        };
        self.send(&shared, &session, command).await?;
        Ok(answer)
    }

    async fn move_call(&self, params: Value, responder: Responder) {
        let asked = extensions::call(extensions::TOOL_BACKGROUND, params).and_then(|call| {
            let shared = self.root(&call.session)?;
            let live = lock(&shared).live.clone();
            let subscription = live.ok_or_else(|| not_found(&call.session.0))?;
            Ok((call, subscription))
        });
        let (
            Call {
                command, answer, ..
            },
            subscription,
        ) = match asked {
            Ok(asked) => asked,
            Err(e) => return responder.respond(Err(e)),
        };
        let host = Arc::clone(&self.frontend.host);
        send_apart(async move {
            let acked = host.send(&subscription, command_key(), command).await;
            let answer = acked.map(|_| answer);
            responder.respond(answer.map_err(|e| api_error(&e, &host.info())));
        })
        .await;
    }

    /// Every later subscribe of the session sends the attendance too, so a
    /// reconnect keeps it. It is set before the host hears it, so a rebind
    /// that races the command subscribes with it too.
    async fn attend(&self, params: Value) -> Result<Value, RpcError> {
        let (session, attendance) = extensions::attend(params)?;
        let shared = self.root(&session)?;
        let asks = lock(&self.frontend.client).subscriber.asks.clone();
        let previous = lock(&shared).attendance.replace(attendance.clone());
        let command = Command::Attend { attendance, asks };
        if let Err(e) = self.send(&shared, &session, command).await {
            lock(&shared).attendance = previous;
            return Err(e);
        }
        Ok(json!({}))
    }

    async fn paste(&self, params: Value) -> Result<Value, RpcError> {
        match extensions::paste(params)? {
            Paste::Ask {
                session,
                ask,
                answer,
            } => {
                let shared = self.owner(&session).ok_or_else(|| not_found(&session.0))?;
                lock(&shared).pasting.insert(ask.clone());
                let command = Command::Answer {
                    ask: ask.clone(),
                    answer,
                };
                if let Err(e) = self.send(&shared, &session, command).await {
                    lock(&shared).pasting.remove(&ask);
                    return Err(e);
                }
            }
            Paste::Login { elicitation, code } => self.logins.pages.paste(&elicitation, code)?,
        }
        Ok(json!({}))
    }

    /// A child of a session this connection serves.
    fn child(&self, sid: &HostSessionId) -> Result<Shared, RpcError> {
        self.owner(sid)
            .filter(|shared| lock(shared).view.subagents.contains_key(sid))
            .ok_or_else(|| invalid_params(&format!("{NOT_A_CHILD}: {sid}")))
    }

    async fn send(
        &self,
        shared: &Shared,
        session: &HostSessionId,
        command: Command,
    ) -> Result<CommandAck, RpcError> {
        let subscription = lock(shared)
            .live
            .clone()
            .ok_or_else(|| not_found(&session.0))?;
        self.frontend
            .host
            .send(&subscription, command_key(), command)
            .await
            .map_err(|e| api_error(&e, &self.frontend.host.info()))
    }

    /// The client is done with the session for good, which ends its work.
    /// An id this connection does not serve is already closed, so it
    /// succeeds too. The answer comes once the client heard the session
    /// end, its last state included, and every other session keeps being
    /// served meanwhile.
    fn close(&mut self, params: Value, responder: Responder) {
        let released = parse::<CloseSessionRequest>(params)
            .and_then(|request| self.release(&request.session_id));
        let (sid, served) = match released {
            Ok(released) => released,
            Err(e) => return responder.respond(Err(e)),
        };
        let host = Arc::clone(&self.frontend.host);
        let id = sid.clone();
        self.spawn_teardown(sid, async move {
            if let Some(session) = served {
                info!(session_id = %id, "closing session");
                let closed = host.close(id).await;
                if let Err(e) = &closed {
                    debug!(error = %e, "closed a session that had already ended");
                }
                session.end(closed.is_err()).await;
            }
            responder.respond(encode(CloseSessionResponse::new()));
        });
    }

    /// Closes the session if it runs, and forgets it, answered like
    /// [`Server::close`].
    fn delete(&mut self, params: Value, responder: Responder) {
        let released = parse::<DeleteSessionRequest>(params)
            .and_then(|request| self.release(&request.session_id));
        let (sid, served) = match released {
            Ok(released) => released,
            Err(e) => return responder.respond(Err(e)),
        };
        let host = Arc::clone(&self.frontend.host);
        let id = sid.clone();
        self.spawn_teardown(sid, async move {
            let deleted = host.delete(id).await;
            if let Some(session) = served {
                session.end(deleted.is_err()).await;
            }
            let answer = deleted
                .map_err(|e| api_error(&e, &host.info()))
                .and_then(|()| encode(DeleteSessionResponse::new()));
            responder.respond(answer);
        });
    }

    /// Takes the session off this connection for a close or a delete. A
    /// session it does not serve is no error, but a child is.
    fn release(
        &mut self,
        session_id: &AcpSessionId,
    ) -> Result<(HostSessionId, Option<Session>), RpcError> {
        let sid = host_id(session_id);
        self.refuse_child(&sid)?;
        let served = self.sessions().remove(&sid);
        Ok((sid, served))
    }
}

fn host_id(id: &AcpSessionId) -> HostSessionId {
    HostSessionId(id.0.to_string())
}

/// Takes a prompt off the queue, and only off it: the host rejects the
/// removal of one that left it, which then goes in as usual. Never a cancel
/// of the item, which would stop the run of one the agent already has.
async fn withdraw_item(host: &dyn SessionApi, subscription: &SubscriptionId, item: QueueItemId) {
    let remove = Command::QueueRemove { item };
    if let Err(e) = host.send(subscription, command_key(), remove).await {
        debug!(error = %e, "the prompt left the queue first");
    }
}

/// Each option takes the type of value it is offered with.
fn config_change(id: &str, value: &SessionConfigOptionValue) -> Result<ConfigChange, RpcError> {
    match (id, value) {
        (MODEL_CONFIG_ID, SessionConfigOptionValue::Id { value, .. }) => Ok(ConfigChange::Model {
            model: value.0.to_string(),
        }),
        (MODE_CONFIG, SessionConfigOptionValue::Id { value, .. }) => methods::mode(&value.0)
            .map(|mode| ConfigChange::Mode { mode })
            .ok_or_else(|| invalid_params(&format!("{UNKNOWN_MODE}: {}", value.0))),
        (YOLO_CONFIG, SessionConfigOptionValue::Boolean { value, .. }) => {
            Ok(ConfigChange::Yolo { on: *value })
        }
        (MODEL_CONFIG_ID | MODE_CONFIG | YOLO_CONFIG, _) => Err(invalid_params(&WRONG_VALUE_TYPE)),
        _ => Err(invalid_params(&format!("{UNKNOWN_CONFIG}: {id}"))),
    }
}

/// What the answer to an open carries: the config options and commands
/// from the fold of its catch-up, and in `_meta` the epoch a maki peer's
/// resume points name.
fn setup(opened: &Opened) -> (Vec<SessionConfigOption>, Vec<AvailableCommand>, Meta) {
    let state = lock(&opened.params.state);
    let view = &state.view;
    let config = view
        .config
        .as_ref()
        .map(|config| codec::config_options(config, &view.models))
        .unwrap_or_default();
    let epoch = Value::String(opened.params.epoch.0.clone());
    let meta = Meta::from_iter([(EPOCH_KEY.to_owned(), epoch)]);
    (config, codec::commands_offered(&view.commands), meta)
}

/// An update of an entity in the timeline, which a replay is made of.
fn in_history(update: &SessionUpdate) -> bool {
    matches!(
        update,
        SessionUpdate::UserMessage(_)
            | SessionUpdate::UserMessageChunk(_)
            | SessionUpdate::AgentMessage(_)
            | SessionUpdate::AgentMessageChunk(_)
            | SessionUpdate::AgentThought(_)
            | SessionUpdate::AgentThoughtChunk(_)
            | SessionUpdate::ToolCallUpdate(_)
            | SessionUpdate::ToolCallContentChunk(_)
            | SessionUpdate::TerminalUpdate(_)
            | SessionUpdate::TerminalOutputChunk(_)
            | SessionUpdate::PlanUpdate(_)
            | SessionUpdate::PlanRemoved(_)
            | SessionUpdate::CompactionUpdate(_)
            | SessionUpdate::CompactionSummaryChunk(_)
            | SessionUpdate::SessionMessage(_)
            | SessionUpdate::SessionMessageChunk(_)
            | SessionUpdate::SubagentUpdate(_)
            | SessionUpdate::CursorUpdate(_)
    )
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::Weak;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use maki_protocol::{
        EndReason, HostInfo, ListFilter, LoginFlow, LoginRequest, Sequenced, SessionSummary,
        SessionTotals,
    };
    use maki_server::testing::{
        self, EXCLUDED_MODEL, LOGIN_CODE, LOGIN_PASTE, LOGIN_PROVIDER, LOGIN_URL,
        SIGNED_IN_PROVIDER, ScriptedProvider, Turn, WRONG_PASTE, guarded_call,
    };
    use maki_server::{HostSettings, LocalHost};
    use maki_storage::StateDir;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::watch;

    use super::*;
    use crate::connection::{ID, INTERNAL_ERROR, METHOD, REQUEST_CANCELLED};
    use crate::front::{INITIALIZE, SESSION_CANCEL};
    use crate::server::{Service, serve_on};
    use crate::testing::{RawPeer, cancel_request, notification, pipe, request};
    use crate::v2::codec::{EVENTS_CAPABILITY, EVENTS_VERSION};

    const V2: u64 = 2;
    const CLIENT_NAME: &str = "test-client";
    const CLIENT_VERSION: &str = "0.1.0";
    const USER_TEXT: &str = "Tidy up the notes";
    const OTHER_TEXT: &str = "Now the other notes";
    const REPLY: &str = "Tidied.";
    const SECOND_REPLY: &str = "Tidied again.";
    const STALLED: &str = "Thinking it over";
    const KEY: &str = "0b6f3c1e-8d2a-4c57-9a41-5e2f7d90c3ab";
    const SOME_EPOCH: &str = "e-1";
    const SOME_SEQ: u64 = 1;
    const FOREIGN_CURSOR: &str = "after:m-never-sent";
    const GUARDED_CALL: &str = "toolu_guarded";
    const UNKNOWN_CALL: &str = "toolu_unknown";
    const ALLOW_ONCE: &str = "allow_once";
    const PLAN_MODE: &str = "plan";
    const UNKNOWN_OPTION: &str = "brave_mode";
    const REQUEST_PERMISSION: &str = "session/request_permission";
    const USER_MESSAGE: &str = "user_message";
    const AGENT_MESSAGE: &str = "agent_message";
    const STATE_UPDATE: &str = "state_update";
    const REPLAY_COMPLETE: &str = "replay_complete";
    const CURSOR_UPDATE: &str = "cursor_update";
    const QUEUE_UPDATE: &str = "_sh.maki/queue";
    const HISTORY_RESET_UPDATE: &str = "_sh.maki/history_reset";
    const IDLE: &str = "idle";
    const RUNNING: &str = "running";
    const REQUIRES_ACTION: &str = "requires_action";
    const END_TURN: &str = "end_turn";
    const START: &str = "start";
    const AGENT_ANCHOR: &str = "agent_message";
    const UPDATE_KIND: &str = "/params/update/sessionUpdate";
    const UPDATE_STATE: &str = "/params/update/state";
    const UPDATE_STOP_REASON: &str = "/params/update/stopReason";
    const UPDATE_MESSAGE: &str = "/params/update/messageId";
    const UPDATE_TEXT: &str = "/params/update/content/0/text";
    const UPDATE_CURSOR: &str = "/params/update/cursorId";
    const UPDATE_ANCHOR: &str = "/params/update/anchor/type";
    const QUEUED_ITEM: &str = "/params/update/items/0";
    const NOTIFICATION_SEQ: &str = "/params/_meta/sh.maki~1seq";
    const RESULT_SESSION: &str = "/result/sessionId";
    const RESULT_MESSAGE: &str = "/result/messageId";
    const RESULT_EPOCH: &str = "/result/_meta/sh.maki~1epoch";
    const RESULT_VERSION: &str = "/result/protocolVersion";
    const RESULT_OPTIONS: &str = "/result/configOptions";
    const ERROR_CODE: &str = "/error/code";
    const ASKED_CALL: &str = "/params/subject/toolCall/toolCallId";
    const INVALID_PARAMS_CODE: i32 = -32602;
    const SERVE_FAILED: &str = "serving ends cleanly at the end of input";
    const NO_ANSWER: &str = "the transcript ends with the answer";
    const HOST_GONE: &str = "the test holds the agent's host up";
    const NOT_OPENED_ELSEWHERE: &str = "another client opens a session in the launch folder";
    const NO_CURSOR: &str = "a reply is announced with a cursor after it";
    const REFUSED: &str = "the test host takes no subscriber back";
    /// The suite's tool that works until it is stopped, and with
    /// `subagent` does so as a stand-in subagent.
    const HOLD_TOOL: &str = "hold";
    const SUBAGENT_FIELD: &str = "subagent";
    const HELD_CALL: &str = "toolu_held";
    const UNKNOWN: &str = "unknown";
    const CANCELLED: &str = "cancelled";
    const IN_PROGRESS: &str = "in_progress";
    const TOOL_CALL_UPDATE: &str = "tool_call_update";
    const SUBAGENT_UPDATE: &str = "subagent_update";
    const UPDATE_CALL: &str = "/params/update/toolCallId";
    const UPDATE_STATUS: &str = "/params/update/status";
    const UPDATE_CANCEL: &str = "/params/update/capabilities/cancel";
    const UPDATE_SESSION: &str = "/params/update/sessionId";
    const NOTIFIED_SESSION: &str = "/params/sessionId";
    const AUTH_METHODS: &str = "/result/authMethods";
    const AUTH_METHOD: &str = "/result/authMethods/0/methodId";
    const ELICITATION_CREATE: &str = "elicitation/create";
    const ELICITATION_COMPLETE: &str = "elicitation/complete";
    const AUTH_CODE_CAPABILITY: &str = "sh.maki/auth_code";
    const SUBAGENT_SEND_CAPABILITY: &str = "sh.maki/subagent_send";
    const ACCEPT: &str = "accept";
    const DECLINE: &str = "decline";
    const URL_MODE: &str = "url";
    const SOME_PAGE: &str = "a page nobody opened";
    const WRONG_CODE: &str = "not-the-code";
    const AUTH_REQUIRED: i32 = -32000;
    const PROVIDER_META_KEY: &str = "sh.maki/provider";

    #[derive(Clone, Copy)]
    enum Peer {
        Plain,
        Maki,
    }

    /// The agent's host, whose streams a test can cut as a host that
    /// dropped its subscriber does, and which can refuse to take one back.
    struct Links {
        host: LocalHost,
        cuts: watch::Sender<u64>,
        refusing: AtomicBool,
        /// Each provider the client signed out of.
        logouts: Mutex<Vec<String>>,
        /// Each login the client started.
        logins: Mutex<Vec<LoginRequest>>,
    }

    impl Links {
        /// Ends every stream handed out so far.
        fn cut(&self) {
            self.cuts.send_modify(|cuts| *cuts += 1);
        }

        fn refuse(&self) {
            self.refusing.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl SessionApi for Links {
        async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
            self.host.open(req).await
        }

        async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
            self.host.list(filter).await
        }

        async fn send(
            &self,
            sub: &SubscriptionId,
            key: CommandKey,
            cmd: Command,
        ) -> Result<CommandAck, ApiError> {
            self.host.send(sub, key, cmd).await
        }

        async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
            if self.refusing.load(Ordering::SeqCst) {
                return Err(ApiError::Transport {
                    message: REFUSED.into(),
                });
            }
            let mut subscription = self.host.subscribe(req).await?;
            let made_at = *self.cuts.borrow();
            let mut cuts = self.cuts.subscribe();
            // A host that goes away ends its streams itself.
            let cut = async move {
                if cuts.wait_for(|cuts| *cuts > made_at).await.is_err() {
                    pending::<()>().await;
                }
            };
            subscription.events = Box::pin(subscription.events.take_until(cut));
            Ok(subscription)
        }

        async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
            self.host.detach(sub).await
        }

        async fn close(&self, id: HostSessionId) -> Result<SessionTotals, ApiError> {
            self.host.close(id).await
        }

        async fn delete(&self, id: HostSessionId) -> Result<(), ApiError> {
            self.host.delete(id).await
        }

        fn info(&self) -> HostInfo {
            self.host.info()
        }

        async fn login(&self, req: LoginRequest, site: LoginSite) -> Result<LoginFlow, ApiError> {
            lock(&self.logins).push(req.clone());
            self.host.login(req, site).await
        }

        async fn logout(&self, provider: &str) -> Result<(), ApiError> {
            lock(&self.logouts).push(provider.to_owned());
            self.host.logout(provider).await
        }
    }

    /// `maki acp` over a pipe, on a host whose model follows a script, and
    /// a client that initialized it for v2.
    struct Agent {
        peer: RawPeer,
        /// Weak, so the host goes down with serving unless a test holds it.
        links: Weak<Links>,
        provider: ScriptedProvider,
        served: JoinHandle<color_eyre::Result<()>>,
        cwd: TempDir,
        _state: TempDir,
        next_id: u64,
    }

    impl Agent {
        async fn start(script: Vec<Turn>, peer: Peer) -> Self {
            let mut capabilities = json!({"elicitation": {"form": {}}});
            if let Peer::Maki = peer {
                capabilities["_meta"] = json!({ EVENTS_CAPABILITY: EVENTS_VERSION });
            }
            Self::start_with(script, capabilities, LoginSite::Remote)
                .await
                .0
        }

        /// Initialized with the client's `capabilities`, served as a
        /// transport at `site` serves it, and the answer.
        async fn start_with(
            script: Vec<Turn>,
            capabilities: Value,
            site: LoginSite,
        ) -> (Self, Value) {
            let state = TempDir::new().unwrap();
            let cwd = TempDir::new().unwrap();
            let settings = HostSettings {
                custom_commands: false,
                ..HostSettings::default()
            };
            let provider = ScriptedProvider::new(script);
            let storage = StateDir::from_path(state.path().to_path_buf());
            let links = Arc::new(Links {
                host: testing::local_host(provider.clone(), storage, settings),
                cuts: watch::channel(0).0,
                refusing: AtomicBool::new(false),
                logouts: Mutex::default(),
                logins: Mutex::default(),
            });
            let weak = Arc::downgrade(&links);
            let service = Service {
                host: links,
                launch_dir: cwd.path().to_path_buf(),
                child_env: Vec::new(),
                relay: false,
                background: false,
                home: None,
                login_site: site,
            };
            let (reader, writer, raw) = pipe();
            let mut agent = Self {
                peer: raw,
                links: weak,
                provider,
                served: tokio::spawn(serve_on(service, reader, writer)),
                cwd,
                _state: state,
                next_id: 0,
            };
            let initialize = json!({
                "protocolVersion": V2,
                "info": {"name": CLIENT_NAME, "version": CLIENT_VERSION},
                "capabilities": capabilities,
            });
            let seen = agent.call(INITIALIZE, initialize).await;
            let initialized = answer(&seen).clone();
            assert_eq!(initialized.pointer(RESULT_VERSION), Some(&json!(V2)));
            (agent, initialized)
        }

        /// Sends a request and returns its id, without waiting.
        async fn send(&mut self, method: &str, params: Value) -> u64 {
            self.next_id += 1;
            let id = self.next_id;
            self.peer.send(&request(json!(id), method, params)).await;
            id
        }

        /// What the agent sent up to its answer to `id`, which comes last.
        async fn through_answer(&mut self, id: u64) -> Vec<Value> {
            let mut seen = Vec::new();
            loop {
                let message = self.peer.recv().await;
                let answered = message.get(METHOD).is_none() && message[ID] == id;
                seen.push(message);
                if answered {
                    return seen;
                }
            }
        }

        async fn call(&mut self, method: &str, params: Value) -> Vec<Value> {
            let id = self.send(method, params).await;
            self.through_answer(id).await
        }

        /// What the agent sent up to the first message `done` holds for,
        /// which comes last.
        async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
            let mut seen = Vec::new();
            loop {
                let message = self.peer.recv().await;
                let last = done(&message);
                seen.push(message);
                if last {
                    return seen;
                }
            }
        }

        async fn new_session(&mut self) -> Vec<Value> {
            let params = json!({"cwd": self.cwd.path()});
            self.call(SESSION_NEW, params).await
        }

        async fn open(&mut self) -> Value {
            let seen = self.new_session().await;
            answer(&seen).pointer(RESULT_SESSION).unwrap().clone()
        }

        async fn resume(&mut self, session: &Value, replay_from: Value) -> Vec<Value> {
            let params = json!({
                "sessionId": session,
                "cwd": self.cwd.path(),
                "replayFrom": replay_from,
            });
            self.call(SESSION_RESUME, params).await
        }

        /// Forks `session` at `cursor`, and resumes the fork from the start.
        async fn fork(&mut self, session: &Value, cursor: Option<Value>) -> Vec<Value> {
            let mut params = json!({"sessionId": session, "cwd": self.cwd.path()});
            if let Some(cursor) = cursor {
                params["cursorId"] = cursor;
            }
            let forked = self.call(SESSION_FORK, params).await;
            let fork = answer(&forked).pointer(RESULT_SESSION).unwrap().clone();
            assert_ne!(&fork, session);
            self.resume(&fork, json!({"type": START})).await
        }

        /// Prompts and waits for the run it started to end.
        async fn run(&mut self, session: &Value, text: &str) -> Vec<Value> {
            let mut seen = self.call(SESSION_PROMPT, prompt(session, text, None)).await;
            seen.extend(self.until(idle).await);
            seen
        }

        async fn set(&mut self, session: &Value, id: &str, kind: &str, value: Value) -> Vec<Value> {
            let params = json!({
                "sessionId": session,
                "configId": id,
                "type": kind,
                "value": value,
            });
            self.call(SESSION_SET_CONFIG_OPTION, params).await
        }

        /// Ends the client's input. The agent winds down, writes all it owes
        /// and shuts its output before serving returns.
        async fn finish(mut self) {
            self.peer.close_output().await;
            while !self.peer.ended().await {}
            self.served.await.unwrap().expect(SERVE_FAILED);
        }
    }

    fn prompt(session: &Value, text: &str, key: Option<&str>) -> Value {
        let mut params = json!({
            "sessionId": session,
            "prompt": [{"type": "text", "text": text}],
        });
        if let Some(key) = key {
            params["idempotencyKey"] = json!(key);
        }
        params
    }

    fn answer(seen: &[Value]) -> &Value {
        seen.last().expect(NO_ANSWER)
    }

    fn kind(message: &Value) -> Option<&str> {
        message.pointer(UPDATE_KIND)?.as_str()
    }

    fn idle(message: &Value) -> bool {
        kind(message) == Some(STATE_UPDATE) && message.pointer(UPDATE_STATE) == Some(&json!(IDLE))
    }

    fn kinds(seen: &[Value]) -> Vec<&str> {
        seen.iter().filter_map(kind).collect()
    }

    /// The text of each message update of `of`.
    fn texts<'a>(seen: &'a [Value], of: &str) -> Vec<&'a Value> {
        seen.iter()
            .filter(|message| kind(message) == Some(of))
            .filter_map(|message| message.pointer(UPDATE_TEXT))
            .collect()
    }

    /// Each state the session went through, once per change.
    fn states(seen: &[Value]) -> Vec<&Value> {
        let mut states: Vec<&Value> = seen
            .iter()
            .filter(|message| kind(message) == Some(STATE_UPDATE))
            .filter_map(|message| message.pointer(UPDATE_STATE))
            .collect();
        states.dedup();
        states
    }

    fn option<'a>(seen: &'a [Value], id: &str) -> Option<&'a Value> {
        answer(seen)
            .pointer(RESULT_OPTIONS)?
            .as_array()?
            .iter()
            .find(|option| option["configId"] == id)
    }

    fn error_code(seen: &[Value]) -> Option<&Value> {
        answer(seen).pointer(ERROR_CODE)
    }

    #[tokio::test]
    async fn a_prompt_is_answered_once_inserted_and_its_key_gets_the_same_message_again() {
        let mut agent = Agent::start(vec![Turn::Text(REPLY)], Peer::Plain).await;
        let session = agent.open().await;

        let mut seen = agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, Some(KEY)))
            .await;
        let message = answer(&seen).pointer(RESULT_MESSAGE).unwrap().clone();
        seen.extend(agent.until(idle).await);
        let retry = agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, Some(KEY)))
            .await;

        let inserted = seen
            .iter()
            .find(|update| kind(update) == Some(USER_MESSAGE));
        assert_eq!(
            inserted.and_then(|update| update.pointer(UPDATE_MESSAGE)),
            Some(&message)
        );
        assert_eq!(message, json!(KEY));
        assert_eq!(texts(&seen, AGENT_MESSAGE), [&json!(REPLY)]);
        assert_eq!(answer(&retry).pointer(RESULT_MESSAGE), Some(&message));
        assert_eq!(agent.provider.requests(), 1);
        agent.finish().await;
    }

    /// The first prompt runs and stalls, so the second waits in the queue
    /// until its request is cancelled.
    #[tokio::test]
    async fn a_held_prompt_whose_request_is_cancelled_leaves_the_queue() {
        let mut agent = Agent::start(vec![Turn::Stall(STALLED)], Peer::Maki).await;
        let session = agent.open().await;
        let first = agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        assert!(answer(&first).pointer(RESULT_MESSAGE).is_some());

        let held = agent
            .send(SESSION_PROMPT, prompt(&session, OTHER_TEXT, None))
            .await;
        agent
            .until(|message| {
                kind(message) == Some(QUEUE_UPDATE) && message.pointer(QUEUED_ITEM).is_some()
            })
            .await;
        agent.peer.send(&cancel_request(json!(held))).await;
        let seen = agent.through_answer(held).await;

        assert_eq!(error_code(&seen), Some(&json!(REQUEST_CANCELLED)));
        let cancel = notification(SESSION_CANCEL, json!({"sessionId": session}));
        agent.peer.send(&cancel).await;
        agent.until(idle).await;
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_resume_from_the_start_replays_the_history_then_the_state() {
        let mut agent = Agent::start(vec![Turn::Text(REPLY)], Peer::Plain).await;
        let session = agent.open().await;
        agent.run(&session, USER_TEXT).await;

        let seen = agent.resume(&session, json!({"type": START})).await;

        assert_eq!(texts(&seen, USER_MESSAGE), [&json!(USER_TEXT)]);
        assert_eq!(texts(&seen, AGENT_MESSAGE), [&json!(REPLY)]);
        let order = kinds(&seen);
        let replayed = order.iter().position(|kind| *kind == REPLAY_COMPLETE);
        let state = order.iter().rposition(|kind| *kind == STATE_UPDATE);
        assert!(replayed.is_some() && replayed < state, "{order:?}");
        assert!(
            order[..replayed.unwrap()]
                .iter()
                .all(|kind| *kind != STATE_UPDATE)
        );
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_resume_after_a_seq_replays_only_what_came_after_it() {
        let mut agent = Agent::start(vec![Turn::Text(REPLY)], Peer::Maki).await;
        let opened = agent.new_session().await;
        let session = answer(&opened).pointer(RESULT_SESSION).unwrap().clone();
        let epoch = answer(&opened).pointer(RESULT_EPOCH).unwrap().clone();
        let ran = agent.run(&session, USER_TEXT).await;
        let seq = ran
            .last()
            .and_then(|idle| idle.pointer(NOTIFICATION_SEQ))
            .unwrap()
            .clone();

        let replay = json!({"type": SEQ_REPLAY, "epoch": epoch, "seq": seq});
        let seen = agent.resume(&session, replay).await;

        let order = kinds(&seen);
        assert!(order.contains(&REPLAY_COMPLETE), "{order:?}");
        assert!(!order.contains(&HISTORY_RESET_UPDATE), "{order:?}");
        assert!(texts(&seen, USER_MESSAGE).is_empty(), "{order:?}");
        assert_eq!(error_code(&seen), None);
        agent.finish().await;
    }

    /// A resume point needs a maki peer, and a cursor the host never
    /// announced names nothing to fork at.
    #[tokio::test]
    async fn what_was_never_announced_is_invalid_params() {
        let mut agent = Agent::start(Vec::new(), Peer::Plain).await;
        let session = agent.open().await;

        let replay = json!({"type": SEQ_REPLAY, "epoch": SOME_EPOCH, "seq": SOME_SEQ});
        let resumed = agent.resume(&session, replay).await;
        let fork = json!({
            "sessionId": session,
            "cwd": agent.cwd.path(),
            "cursorId": FOREIGN_CURSOR,
        });
        let forked = agent.call(SESSION_FORK, fork).await;

        for seen in [&resumed, &forked] {
            assert_eq!(error_code(seen), Some(&json!(INVALID_PARAMS_CODE)));
        }
        agent.finish().await;
    }

    /// The second run makes sure the cursor cuts the history after it.
    #[tokio::test]
    async fn a_fork_cuts_at_its_cursor_or_after_the_last_reply() {
        let script = vec![Turn::Text(REPLY), Turn::Text(SECOND_REPLY)];
        let mut agent = Agent::start(script, Peer::Plain).await;
        let session = agent.open().await;
        let first = agent.run(&session, USER_TEXT).await;
        let cursor = first
            .iter()
            .filter(|update| kind(update) == Some(CURSOR_UPDATE))
            .find(|update| update.pointer(UPDATE_ANCHOR) == Some(&json!(AGENT_ANCHOR)))
            .and_then(|update| update.pointer(UPDATE_CURSOR))
            .expect(NO_CURSOR)
            .clone();
        agent.run(&session, OTHER_TEXT).await;

        let at_cursor = agent.fork(&session, Some(cursor)).await;
        let at_end = agent.fork(&session, None).await;

        assert_eq!(texts(&at_cursor, USER_MESSAGE), [&json!(USER_TEXT)]);
        assert_eq!(texts(&at_cursor, AGENT_MESSAGE), [&json!(REPLY)]);
        assert_eq!(
            texts(&at_end, USER_MESSAGE),
            [&json!(USER_TEXT), &json!(OTHER_TEXT)]
        );
        assert_eq!(
            texts(&at_end, AGENT_MESSAGE),
            [&json!(REPLY), &json!(SECOND_REPLY)]
        );
        agent.finish().await;
    }

    /// A close ends the session for every client. A client that leaves
    /// only detaches, and a host that lives on keeps the session.
    #[tokio::test]
    async fn closing_ends_the_session_and_leaving_only_detaches() {
        let mut agent = Agent::start(Vec::new(), Peer::Plain).await;
        let closed = agent.open().await;
        let left = agent.open().await;
        let host = agent.links.upgrade().expect(HOST_GONE);
        let mut watching = host
            .subscribe(SubscribeRequest {
                session: HostSessionId(closed.as_str().unwrap().into()),
                subscriber: translate::subscriber(None, None),
                resume: None,
                rebind: None,
            })
            .await
            .unwrap()
            .events;

        agent
            .call(SESSION_CLOSE, json!({"sessionId": closed}))
            .await;
        let mut ended = None;
        while let Some(Sequenced { event, .. }) = watching.next().await {
            if let SessionEvent::SessionEnded { reason, .. } = event {
                ended = Some(reason);
            }
        }
        assert_eq!(ended, Some(EndReason::Closed));

        agent.finish().await;
        let live = host
            .list(ListFilter {
                cwd: None,
                live_only: true,
            })
            .await
            .unwrap();
        let ids: Vec<&str> = live.iter().map(|summary| summary.id.0.as_str()).collect();
        assert_eq!(ids, [left.as_str().unwrap()]);
    }

    #[tokio::test]
    async fn config_options_take_the_type_of_value_they_offer() {
        let mut agent = Agent::start(Vec::new(), Peer::Plain).await;
        let opened = agent.new_session().await;
        let session = answer(&opened).pointer(RESULT_SESSION).unwrap().clone();
        assert_eq!(
            option(&opened, YOLO_CONFIG).map(|yolo| &yolo["currentValue"]),
            Some(&json!(false))
        );

        let yolo = agent
            .set(&session, YOLO_CONFIG, "boolean", json!(true))
            .await;
        let mode = agent
            .set(&session, MODE_CONFIG, "id", json!(PLAN_MODE))
            .await;
        let mistyped = agent
            .set(&session, YOLO_CONFIG, "id", json!(PLAN_MODE))
            .await;
        let unknown = agent
            .set(&session, UNKNOWN_OPTION, "boolean", json!(true))
            .await;
        let refused = agent
            .set(&session, MODEL_CONFIG_ID, "id", json!(EXCLUDED_MODEL))
            .await;

        assert_eq!(
            option(&yolo, YOLO_CONFIG).map(|yolo| &yolo["currentValue"]),
            Some(&json!(true))
        );
        assert_eq!(
            option(&mode, MODE_CONFIG).map(|mode| &mode["currentValue"]),
            Some(&json!(PLAN_MODE))
        );
        for seen in [&mistyped, &unknown, &refused] {
            assert_eq!(error_code(seen), Some(&json!(INVALID_PARAMS_CODE)));
        }
        agent.finish().await;
    }

    /// The run waits on the permission. A call it never made is no call
    /// to cancel.
    #[tokio::test]
    async fn a_permission_holds_the_run_until_answered() {
        let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
        let mut agent = Agent::start(script, Peer::Plain).await;
        let session = agent.open().await;
        let mut seen = agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        seen.extend(
            agent
                .until(|message| message[METHOD] == REQUEST_PERMISSION)
                .await,
        );
        let ask = seen.last().unwrap().clone();
        assert_eq!(ask.pointer(ASKED_CALL), Some(&json!(GUARDED_CALL)));

        let cancel = json!({"sessionId": session, "toolCallId": UNKNOWN_CALL});
        let refused = agent.call(TOOL_CALL_CANCEL, cancel).await;
        seen.extend(refused.iter().cloned());
        let allowed = json!({"outcome": {"outcome": "selected", "optionId": ALLOW_ONCE}});
        agent.peer.answer(&ask, allowed).await;
        seen.extend(agent.until(idle).await);

        assert_eq!(error_code(&refused), Some(&json!(INVALID_PARAMS_CODE)));
        assert_eq!(
            states(&seen),
            [
                &json!(RUNNING),
                &json!(REQUIRES_ACTION),
                &json!(RUNNING),
                &json!(IDLE)
            ]
        );
        assert_eq!(
            seen.last()
                .and_then(|idle| idle.pointer(UPDATE_STOP_REASON)),
            Some(&json!(END_TURN))
        );
        agent.finish().await;
    }

    /// The call is offered to cancel while it runs. Cancelled, it ends
    /// alone and the run goes on, and once ended it is not offered again.
    #[tokio::test]
    async fn a_cancelled_call_ends_alone_and_its_run_goes_on() {
        let held = Turn::tool(HELD_CALL, HOLD_TOOL, json!({ SUBAGENT_FIELD: false }));
        let mut agent = Agent::start(vec![held, Turn::Text(REPLY)], Peer::Plain).await;
        let session = agent.open().await;
        agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        let running = agent
            .until(|message| {
                kind(message) == Some(TOOL_CALL_UPDATE)
                    && message.pointer(UPDATE_CALL) == Some(&json!(HELD_CALL))
                    && message.pointer(UPDATE_STATUS) == Some(&json!(IN_PROGRESS))
            })
            .await;
        assert_eq!(
            running.last().and_then(|call| call.pointer(UPDATE_CANCEL)),
            Some(&json!({}))
        );

        let cancel = json!({"sessionId": session, "toolCallId": HELD_CALL});
        let mut seen = agent.call(TOOL_CALL_CANCEL, cancel.clone()).await;
        assert_eq!(error_code(&seen), None);
        seen.extend(agent.until(idle).await);
        let again = agent.call(TOOL_CALL_CANCEL, cancel).await;

        assert_eq!(texts(&seen, AGENT_MESSAGE), [&json!(REPLY)]);
        assert_eq!(
            seen.last()
                .and_then(|idle| idle.pointer(UPDATE_STOP_REASON)),
            Some(&json!(END_TURN))
        );
        assert_eq!(error_code(&again), Some(&json!(INVALID_PARAMS_CODE)));
        agent.finish().await;
    }

    /// A child session runs no prompt or config of its own, and is not the
    /// client's to close. Where it is offered, it is cancelled alone, and
    /// its parent's run goes on.
    #[tokio::test]
    async fn a_subagent_session_takes_only_a_cancel() {
        let held = Turn::tool(HELD_CALL, HOLD_TOOL, json!({ SUBAGENT_FIELD: true }));
        let mut agent = Agent::start(vec![held, Turn::Text(REPLY)], Peer::Plain).await;
        let session = agent.open().await;
        agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        let announced = agent
            .until(|message| kind(message) == Some(SUBAGENT_UPDATE))
            .await;
        let announced = announced.last().unwrap();
        assert_eq!(announced.pointer(UPDATE_CANCEL), Some(&json!({})));
        let child = announced.pointer(UPDATE_SESSION).unwrap().clone();

        let refused = [
            agent
                .call(SESSION_PROMPT, prompt(&child, OTHER_TEXT, None))
                .await,
            agent.set(&child, YOLO_CONFIG, "boolean", json!(true)).await,
            agent.call(SESSION_CLOSE, json!({"sessionId": child})).await,
            agent
                .call(SESSION_DELETE, json!({"sessionId": child}))
                .await,
        ];
        agent
            .peer
            .send(&notification(SESSION_CANCEL, json!({"sessionId": child})))
            .await;
        let seen = agent
            .until(|message| idle(message) && message.pointer(NOTIFIED_SESSION) == Some(&session))
            .await;

        for answered in &refused {
            assert_eq!(error_code(answered), Some(&json!(INVALID_PARAMS_CODE)));
        }
        assert_eq!(texts(&seen, AGENT_MESSAGE), [&json!(REPLY)]);
        agent.finish().await;
    }

    /// A maki client's `_sh.maki/subagent/send` reaches the running child on
    /// the host, which takes it: only then does its held call end and its
    /// parent's run go on to the reply.
    #[tokio::test]
    async fn a_message_sent_to_a_running_child_reaches_it() {
        let held = Turn::tool(HELD_CALL, HOLD_TOOL, json!({ SUBAGENT_FIELD: true }));
        let capabilities = json!({
            "elicitation": {"form": {}},
            "_meta": { EVENTS_CAPABILITY: EVENTS_VERSION, SUBAGENT_SEND_CAPABILITY: 1 },
        });
        let script = vec![held, Turn::Text(REPLY)];
        let (mut agent, _) = Agent::start_with(script, capabilities, LoginSite::Remote).await;
        let session = agent.open().await;
        agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        let announced = agent
            .until(|message| kind(message) == Some(SUBAGENT_UPDATE))
            .await;
        let child = announced
            .last()
            .and_then(|update| update.pointer(UPDATE_SESSION))
            .unwrap()
            .clone();

        let mut seen = agent
            .call(extensions::SUBAGENT_SEND, prompt(&child, OTHER_TEXT, None))
            .await;
        assert_eq!(error_code(&seen), None);
        // The run may end before the answer comes.
        let root_idle =
            |message: &Value| idle(message) && message.pointer(NOTIFIED_SESSION) == Some(&session);
        if !seen.iter().any(root_idle) {
            seen.extend(agent.until(root_idle).await);
        }

        assert!(texts(&seen, AGENT_MESSAGE).contains(&&json!(REPLY)));
        agent.finish().await;
    }

    /// The host acks the key again, and its events went by long ago, so
    /// the view tells the retry the prompt left the queue.
    #[tokio::test]
    async fn a_resent_key_whose_prompt_left_the_queue_is_cancelled_again() {
        let mut agent = Agent::start(vec![Turn::Stall(STALLED)], Peer::Maki).await;
        let session = agent.open().await;
        agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        let held = agent
            .send(SESSION_PROMPT, prompt(&session, OTHER_TEXT, Some(KEY)))
            .await;
        agent
            .until(|message| {
                kind(message) == Some(QUEUE_UPDATE) && message.pointer(QUEUED_ITEM).is_some()
            })
            .await;
        let cancel = notification(SESSION_CANCEL, json!({"sessionId": session}));
        agent.peer.send(&cancel).await;
        let dropped = agent.through_answer(held).await;
        if !dropped.iter().any(idle) {
            agent.until(idle).await;
        }

        let resent = agent
            .call(SESSION_PROMPT, prompt(&session, OTHER_TEXT, Some(KEY)))
            .await;

        assert_eq!(error_code(&dropped), Some(&json!(REQUEST_CANCELLED)));
        assert_eq!(error_code(&resent), Some(&json!(REQUEST_CANCELLED)));
        assert_eq!(agent.provider.requests(), 1);
        agent.finish().await;
    }

    /// Everything the run's end says reaches the client before the answer.
    #[tokio::test]
    async fn a_close_answers_once_the_client_heard_the_run_end() {
        let mut agent = Agent::start(vec![Turn::Stall(STALLED)], Peer::Plain).await;
        let session = agent.open().await;
        agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;

        let seen = agent
            .call(SESSION_CLOSE, json!({"sessionId": session}))
            .await;

        assert_eq!(error_code(&seen), None);
        let ended = seen.iter().rev().find(|message| idle(message));
        assert_eq!(
            ended.and_then(|idle| idle.pointer(UPDATE_STOP_REASON)),
            Some(&json!(CANCELLED))
        );
        agent.finish().await;
    }

    /// The host dropped the subscriber, as for falling behind. The client
    /// hears the state is unknown until the stream is back, and the session
    /// runs on as before.
    #[tokio::test]
    async fn a_lost_stream_is_unknown_until_it_is_back() {
        let mut agent = Agent::start(vec![Turn::Text(REPLY)], Peer::Plain).await;
        let session = agent.open().await;

        agent.links.upgrade().expect(HOST_GONE).cut();
        agent
            .until(|message| {
                kind(message) == Some(STATE_UPDATE)
                    && message.pointer(UPDATE_STATE) == Some(&json!(UNKNOWN))
            })
            .await;
        let back = agent
            .until(|message| kind(message) == Some(STATE_UPDATE))
            .await;
        let ran = agent.run(&session, USER_TEXT).await;

        assert_eq!(states(&back), [&json!(IDLE)]);
        assert_eq!(texts(&ran, AGENT_MESSAGE), [&json!(REPLY)]);
        agent.finish().await;
    }

    /// The host takes the subscriber back on no try, so the prompt held
    /// for the client fails rather than waiting on events that never come.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_never_comes_back_fails_the_held_prompts() {
        let mut agent = Agent::start(vec![Turn::Stall(STALLED)], Peer::Maki).await;
        let session = agent.open().await;
        agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        let held = agent
            .send(SESSION_PROMPT, prompt(&session, OTHER_TEXT, None))
            .await;
        agent
            .until(|message| {
                kind(message) == Some(QUEUE_UPDATE) && message.pointer(QUEUED_ITEM).is_some()
            })
            .await;

        let links = agent.links.upgrade().expect(HOST_GONE);
        links.refuse();
        links.cut();
        drop(links);
        let seen = agent.through_answer(held).await;

        assert!(states(&seen).contains(&&json!(UNKNOWN)), "{seen:?}");
        assert_eq!(error_code(&seen), Some(&json!(INTERNAL_ERROR)));
        agent.finish().await;
    }

    /// Leaving only detaches (decision 4), so the ask waits on, for
    /// another client or `unattended_asks`.
    #[tokio::test]
    async fn a_client_that_leaves_never_answers_its_asks() {
        let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
        let mut agent = Agent::start(script, Peer::Plain).await;
        let session = agent.open().await;
        agent
            .call(SESSION_PROMPT, prompt(&session, USER_TEXT, None))
            .await;
        agent
            .until(|message| message[METHOD] == REQUEST_PERMISSION)
            .await;
        let host = agent.links.upgrade().expect(HOST_GONE);

        agent.finish().await;

        let mut watching = host
            .subscribe(SubscribeRequest {
                session: HostSessionId(session.as_str().unwrap().into()),
                subscriber: translate::subscriber(None, None),
                resume: None,
                rebind: None,
            })
            .await
            .unwrap()
            .events;
        let mut view = SessionView::default();
        while let Some(event) = watching.next().await {
            view.apply(&event);
            if matches!(event.event, SessionEvent::ReplayComplete) {
                break;
            }
        }
        assert_eq!(view.asks.len(), 1);
    }

    /// Opens sign-in pages, and as a maki peer pastes too.
    fn opens_pages(maki: bool) -> Value {
        let mut capabilities = json!({"elicitation": {"url": {}}});
        if maki {
            capabilities["_meta"] = json!({
                EVENTS_CAPABILITY: EVENTS_VERSION,
                AUTH_CODE_CAPABILITY: 1,
            });
        }
        capabilities
    }

    fn answered(seen: &[Value], id: u64) -> Option<&Value> {
        seen.iter()
            .find(|message| message.get(METHOD).is_none() && message[ID] == id)
    }

    /// Starts a login and answers the page it is sent with `action`.
    async fn sign_in(agent: &mut Agent, action: &str) -> (u64, Value) {
        let login = agent
            .send(AUTH_LOGIN, json!({"methodId": LOGIN_PROVIDER}))
            .await;
        let page = agent
            .until(|message| message[METHOD] == ELICITATION_CREATE)
            .await
            .pop()
            .unwrap();
        agent.peer.answer(&page, json!({"action": action})).await;
        (login, page)
    }

    #[test_case(LoginSite::Remote, LOGIN_PASTE, None ; "remote_gets_a_device_code")]
    #[test_case(LoginSite::Remote, WRONG_CODE, Some(AUTH_REQUIRED) ; "a_paste_the_provider_refuses")]
    #[test_case(LoginSite::Local, LOGIN_PASTE, None ; "local_as_over_stdio_gets_no_device_code")]
    #[tokio::test]
    async fn a_login_sends_its_page_scoped_to_the_request_and_ends_on_the_paste(
        site: LoginSite,
        pasted: &str,
        failure: Option<i32>,
    ) {
        let (mut agent, initialized) = Agent::start_with(Vec::new(), opens_pages(true), site).await;
        assert_eq!(
            initialized.pointer(AUTH_METHOD),
            Some(&json!(LOGIN_PROVIDER))
        );

        let (login, page) = sign_in(&mut agent, ACCEPT).await;
        let elicitation = page["params"]["elicitationId"].clone();
        let paste = json!({"elicitationId": elicitation, "code": pasted});
        let paste = agent.send(extensions::AUTH_CODE, paste).await;
        let mut seen = Vec::new();
        while answered(&seen, paste).is_none() || answered(&seen, login).is_none() {
            seen.push(agent.peer.recv().await);
        }

        let params = &page["params"];
        assert_eq!(params["mode"], URL_MODE);
        assert_eq!(params["requestId"], login);
        assert_eq!(params["url"], LOGIN_URL);
        assert_eq!(
            params["message"].as_str().unwrap().contains(LOGIN_CODE),
            site == LoginSite::Remote
        );
        assert!(answered(&seen, paste).unwrap().get("result").is_some());
        let completed = seen
            .iter()
            .find(|message| message[METHOD] == ELICITATION_COMPLETE);
        assert_eq!(
            completed.map(|message| &message["params"]["elicitationId"]),
            Some(&elicitation)
        );
        let ended = answered(&seen, login).unwrap();
        assert_eq!(
            ended.pointer(ERROR_CODE),
            failure.map(|code| json!(code)).as_ref()
        );
        if failure.is_some() {
            assert_eq!(ended["error"]["data"], WRONG_PASTE);
        }
        agent.finish().await;
    }

    /// An editor signs in before it opens a session. The login names the
    /// folder this process started in only while a session runs there, so
    /// `maki serve` never starts a worker in a folder nobody works in.
    #[test_case(true ; "a_session_there_names_it")]
    #[test_case(false ; "an_idle_launch_folder_is_left_to_the_host")]
    #[tokio::test]
    async fn a_login_before_any_session_names_a_busy_launch_folder(busy: bool) {
        let (mut agent, _) =
            Agent::start_with(Vec::new(), opens_pages(true), LoginSite::Remote).await;
        let links = agent.links.upgrade().expect(HOST_GONE);
        if busy {
            let elsewhere = OpenSession::New {
                id: None,
                cwd: agent.cwd.path().to_path_buf(),
                policy: front::policy(false, false),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            links.open(elsewhere).await.expect(NOT_OPENED_ELSEWHERE);
        }

        let (login, _) = sign_in(&mut agent, DECLINE).await;
        agent.through_answer(login).await;

        let folders: Vec<Option<PathBuf>> = lock(&links.logins)
            .iter()
            .map(|request| request.cwd.clone())
            .collect();
        let named = busy.then(|| agent.cwd.path().to_path_buf());
        assert_eq!(folders, [named]);
        drop(links);
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_declined_page_gives_the_login_up_and_a_plain_client_cannot_paste() {
        let (mut agent, _) =
            Agent::start_with(Vec::new(), opens_pages(false), LoginSite::Remote).await;

        let (login, _) = sign_in(&mut agent, DECLINE).await;
        let declined = agent.through_answer(login).await;
        let paste = json!({"elicitationId": SOME_PAGE, "code": LOGIN_PASTE});
        let pasted = agent.call(extensions::AUTH_CODE, paste).await;

        assert_eq!(error_code(&declined), Some(&json!(AUTH_REQUIRED)));
        assert_eq!(error_code(&pasted), Some(&json!(METHOD_NOT_FOUND)));
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_client_that_opens_no_pages_is_offered_no_login() {
        let (mut agent, initialized) = Agent::start_with(
            Vec::new(),
            json!({"elicitation": {"form": {}}}),
            LoginSite::Remote,
        )
        .await;

        let login = agent
            .call(AUTH_LOGIN, json!({"methodId": LOGIN_PROVIDER}))
            .await;

        assert_eq!(initialized.pointer(AUTH_METHODS), None);
        assert_eq!(error_code(&login), Some(&json!(METHOD_NOT_FOUND)));
        agent.finish().await;
    }

    #[test_case(false, true, None, &[SIGNED_IN_PROVIDER] ; "a_plain_client_signs_out_of_what_it_signed_in_to")]
    #[test_case(false, true, Some(LOGIN_PROVIDER), &[SIGNED_IN_PROVIDER] ; "a_plain_client_names_no_provider")]
    #[test_case(false, false, None, &[] ; "a_client_that_signed_in_to_nothing_signs_out_of_nothing")]
    #[test_case(true, true, Some(LOGIN_PROVIDER), &[LOGIN_PROVIDER] ; "a_maki_client_names_the_provider")]
    #[tokio::test]
    async fn a_logout_signs_out_of_one_provider_alone(
        maki: bool,
        signs_in: bool,
        named: Option<&str>,
        expected: &[&str],
    ) {
        let (mut agent, _) =
            Agent::start_with(Vec::new(), opens_pages(maki), LoginSite::Remote).await;
        if signs_in {
            let signed_in = agent
                .call(AUTH_LOGIN, json!({"methodId": SIGNED_IN_PROVIDER}))
                .await;
            assert_eq!(error_code(&signed_in), None);
        }

        let params = match named {
            Some(provider) => json!({"_meta": { PROVIDER_META_KEY: provider }}),
            None => json!({}),
        };
        let signed_out = agent.call(AUTH_LOGOUT, params).await;

        assert_eq!(error_code(&signed_out), None);
        let links = agent.links.upgrade().unwrap();
        assert_eq!(*lock(&links.logouts), expected);
        agent.finish().await;
    }
}
