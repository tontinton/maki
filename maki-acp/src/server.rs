//! ACP v1 on stdio, as a client of the process's own [`LocalHost`]. Sessions
//! of the launch folder run here, those of other folders in a worker per
//! folder through the [`Router`]. What the client sees of a session is its
//! pump's translation of the host's events.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Cursor;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use agent_client_protocol_schema::v1::{
    AGENT_METHOD_NAMES, CancelNotification, ClientCapabilities, CloseSessionRequest,
    CloseSessionResponse, CurrentModeUpdate, Error as AcpError, InitializeRequest,
    ListSessionsRequest, LoadSessionRequest, NewSessionRequest, PromptRequest,
    SessionConfigOptionValue, SessionId, SessionModeId, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse,
};
use color_eyre::eyre::eyre;
use futures::future::{BoxFuture, join_all};
use futures::{StreamExt, stream};
use maki_agent::CancelToken;
use maki_otel::emit::{START_FRESH, START_RESUME, session_started};
use maki_protocol::{
    ApiError, CancelTarget, Command, ConfigChange, EventStream, ListFilter, OpenSession, Policy,
    QueueItemId, RejectCode, SessionApi, SessionEvent, SessionId as HostSessionId, SessionInfo,
    SessionView, StartConfig, SubscribeRequest, Subscriber, Subscription, SubscriptionId,
    TokenUsage,
};
use maki_providers::Message;
use maki_server::services::models::Models;
use maki_server::{HostParams, LocalHost};
use maki_storage::{paths, stdin};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, stdout};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinHandle;
use tokio_util::io::StreamReader;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use crate::connection::{Connection, INVALID_PARAMS, Request, Responder, RpcError, lock};
use crate::fresh_host::FreshHost;
use crate::front::{self, Front, Incoming, Leftover, api_error, invalid_params, not_found, parse};
use crate::pump::{
    self, Offer, PendingPrompt, PumpParams, SharedOffer, SharedPrompt, command_key, encode,
    rpc_error,
};
use crate::router::{Owner, Router};
use crate::{AcpParams, AttachParams, methods, translate};

const CLIENT_PEER: &str = "the ACP client";
const PROMPT_RUNNING: &str = "a prompt is already running";
const UNKNOWN_MODE: &str = "unknown mode";
const UNKNOWN_CONFIG: &str = "unknown config option";
const MODEL_NOT_VALUE_ID: &str = "model must be a value id";
const SHUTTING_DOWN: &str = "the agent is shutting down";
/// Read by the user, whose editor shows nothing else of it.
const SESSION_LOST: &str = "Maki lost its connection to this session before the answer was complete. \
    Open the thread again to see how far it got and to go on. If that fails, restart the agent.";
const NO_ROUTER: &str = "the client connection built no router";
const SESSION_NEW: &str = AGENT_METHOD_NAMES.session_new;
const SESSION_LOAD: &str = AGENT_METHOD_NAMES.session_load;
const SESSION_PROMPT: &str = AGENT_METHOD_NAMES.session_prompt;
const SESSION_SET_MODE: &str = AGENT_METHOD_NAMES.session_set_mode;
const SESSION_SET_CONFIG_OPTION: &str = AGENT_METHOD_NAMES.session_set_config_option;
const SESSION_CLOSE: &str = AGENT_METHOD_NAMES.session_close;
/// The methods that open a session, which may run in another folder's worker.
pub(crate) const OPENS: [&str; 2] = [SESSION_NEW, SESSION_LOAD];
/// The methods the dispatch loop answers. The router and the owner answer the
/// rest.
pub(crate) const SERVED: [&str; 6] = [
    SESSION_NEW,
    SESSION_LOAD,
    SESSION_PROMPT,
    SESSION_SET_MODE,
    SESSION_SET_CONFIG_OPTION,
    SESSION_CLOSE,
];

/// Keyed by the id the client names the session with, the host's own.
pub(crate) type Sessions = Arc<Mutex<HashMap<SessionId, Session>>>;

pub(crate) struct Session {
    subscription: SubscriptionId,
    /// The live pump last. Before it, any that a reload left draining what
    /// its stream still held.
    pumps: Vec<AbortOnDropHandle<()>>,
    prompt: SharedPrompt,
    offer: SharedOffer,
}

impl Session {
    /// Stops all the client can see of the session. The pumps are awaited,
    /// since an aborted task may still be inside a poll that sends.
    async fn stop(self) {
        for pump in &self.pumps {
            pump.abort();
        }
        join_all(self.pumps).await;
        if let Some(prompt) = lock(&self.prompt).take() {
            prompt.responder.respond(pump::cancelled());
        }
    }

    /// For a pump whose stream ended. The next request for its session gets
    /// `session not found`, on which an editor loads it again. A load makes
    /// each pump an offer of its own, so one it replaced takes nothing away.
    pub(crate) fn leave(sessions: &Sessions, sid: &SessionId, offer: &SharedOffer) {
        let held = {
            let mut sessions = lock(sessions);
            let is_own = sessions
                .get(sid)
                .is_some_and(|session| Arc::ptr_eq(&session.offer, offer));
            is_own.then(|| sessions.remove(sid)).flatten()
        };
        if let Some(session) = held {
            session.lost();
        }
    }

    /// Answers the prompt whose end no stream will tell any more, as when
    /// the host restarted or this client fell behind. `SessionEnded` left
    /// none to answer.
    fn lost(self) {
        if let Some(prompt) = lock(&self.prompt).take() {
            prompt
                .responder
                .respond(Err(RpcError::internal(SESSION_LOST)));
        }
    }
}

/// A session the host opened, whose pump starts once the open is answered:
/// a client drops updates for a session id it does not know yet.
struct Opened {
    params: PumpParams,
    events: EventStream,
    /// The pumps a reload replaced, still telling what their stream held.
    draining: Vec<AbortOnDropHandle<()>>,
}

/// What the router asks of this process: the `initialize` answer and the
/// sessions the host knows.
struct Local {
    /// Weak, so the client connection never keeps the host up at shutdown.
    host: Weak<dyn SessionApi>,
    subscriber: Arc<Mutex<Subscriber>>,
}

impl Owner for Local {
    fn initialize(&self, params: &Value) -> Result<Value, RpcError> {
        if let Ok(request) = serde_json::from_value::<InitializeRequest>(params.clone()) {
            *lock(&self.subscriber) =
                translate::subscriber(&request.client_capabilities, request.client_info.as_ref());
        }
        encode(methods::initialize_response())
    }

    fn stored_sessions(&self, params: &Value) -> BoxFuture<'static, Result<Vec<Value>, RpcError>> {
        let request = parse::<ListSessionsRequest>(params.clone());
        let host = self.host.upgrade();
        Box::pin(async move {
            let host = host.ok_or_else(|| RpcError::internal(SHUTTING_DOWN))?;
            let filter = ListFilter {
                cwd: request?.cwd,
                ..ListFilter::default()
            };
            let summaries = host
                .list(filter)
                .await
                .map_err(|e| api_error(&e, &host.info()))?;
            summaries
                .into_iter()
                .map(translate::listed)
                .map(encode)
                .collect()
        })
    }
}

/// What the client connection is served with, whatever it runs over.
pub(crate) struct Service {
    pub(crate) host: Arc<dyn SessionApi>,
    /// `host` again if it goes with this process, which then saves its
    /// sessions before serving returns. `None` for one that lives on.
    pub(crate) own: Option<Arc<LocalHost>>,
    pub(crate) launch_dir: PathBuf,
    pub(crate) child_env: Vec<(OsString, OsString)>,
    pub(crate) relay: bool,
    /// `false` keeps every tool call blocking.
    pub(crate) background: bool,
    pub(crate) home: Option<PathBuf>,
}

/// Owned by the dispatch loop, which takes one request at a time like the
/// client sent them.
struct Server {
    conn: Connection,
    host: Arc<dyn SessionApi>,
    home: Option<PathBuf>,
    background: bool,
    subscriber: Arc<Mutex<Subscriber>>,
    sessions: Sessions,
    /// Closes still winding down, so a reload of one waits for it, and
    /// shutdown for all of them.
    closing: HashMap<SessionId, JoinHandle<()>>,
}

pub async fn serve(params: AcpParams) -> color_eyre::Result<()> {
    let AcpParams {
        host,
        launch_dir,
        child_env,
        relay,
        background,
        stop,
    } = params;
    let host = HostParams {
        models: Models::discover(host.factory.model_policy()),
        ..host
    };
    let host = Arc::new(LocalHost::new(host));
    let service = Service {
        host: host.clone(),
        own: Some(host),
        launch_dir,
        child_env,
        relay,
        background,
        home: paths::home(),
    };
    serve_on(service, client_input(stop), stdout()).await
}

/// `maki acp --attach`: the client served from the host of its folder, in
/// another process that outlives this one.
pub async fn attach(params: AttachParams) -> color_eyre::Result<()> {
    let AttachParams {
        dialer,
        launch_dir,
        child_env,
        relay,
        background,
        stop,
    } = params;
    let host = Arc::new(FreshHost::connect(dialer).await?);
    let service = Service {
        child_env,
        relay,
        ..attached(host, launch_dir, background, paths::home())
    };
    serve_on(service, client_input(stop), stdout()).await
}

/// The models each session offers come from its host.
pub(crate) fn attached(
    host: Arc<dyn SessionApi>,
    launch_dir: PathBuf,
    background: bool,
    home: Option<PathBuf>,
) -> Service {
    Service {
        host,
        own: None,
        launch_dir,
        child_env: Vec::new(),
        relay: false,
        background,
        home,
    }
}

/// Returns once the client's input ended, every session wound down, and
/// everything owed to the client is written.
pub(crate) async fn serve_on(
    service: Service,
    reader: impl AsyncRead + Send + Unpin + 'static,
    writer: impl AsyncWrite + Send + Unpin + 'static,
) -> color_eyre::Result<()> {
    let Service {
        host,
        own,
        launch_dir,
        child_env,
        relay,
        background,
        home,
    } = service;
    let subscriber = Arc::new(Mutex::new(translate::subscriber(
        &ClientCapabilities::default(),
        None,
    )));
    let sessions = Sessions::default();
    let (inbox, incoming) = unbounded_channel();
    let mut built = None;
    let conn = Connection::new(CLIENT_PEER, reader, writer, |conn| {
        let router = Router::new(conn.clone(), child_env);
        built = Some(router.clone());
        let local = Local {
            host: Arc::downgrade(&host),
            subscriber: Arc::clone(&subscriber),
        };
        Front {
            relay: router.handler(local),
            router,
            inbox,
            sessions: Arc::clone(&sessions),
            launch_dir,
            relay_enabled: relay,
        }
    });
    let router = built.ok_or_else(|| eyre!(NO_ROUTER))?;
    let weak_host = Arc::downgrade(&host);
    let server = Server {
        conn: conn.clone(),
        host,
        home,
        background,
        subscriber,
        sessions,
        closing: HashMap::new(),
    };
    let left = server.run(incoming).await;
    front::wind_down(weak_host, own, left).await;
    router.shutdown().await;
    conn.close_and_flush().await;
    Ok(())
}

/// Stdin's lines through the process's one reader, ending early once `stop`
/// fires, as a stop leaves stdin open.
fn client_input(stop: CancelToken) -> impl AsyncRead + Send + Unpin + 'static {
    let lines = stream::unfold((), |()| async {
        let line = match stdin::read_line().await {
            Ok(Some(mut line)) => {
                line.push('\n');
                Ok(Cursor::new(line.into_bytes()))
            }
            Ok(None) => return None,
            Err(e) => Err(e),
        };
        Some((line, ()))
    });
    StreamReader::new(Box::pin(
        lines.take_until(async move { stop.cancelled().await }),
    ))
}

impl Server {
    /// Serves the client until its input ends. Every close it started is
    /// done by the time this returns, and the host is let go.
    async fn run(mut self, mut incoming: UnboundedReceiver<Incoming>) -> Leftover {
        while let Some(next) = incoming.recv().await {
            match next {
                Incoming::Request(request) => self.handle(request).await,
                Incoming::Cancel(params) => self.cancel(params).await,
            }
        }
        let Self {
            sessions, closing, ..
        } = self;
        join_all(closing.into_values()).await;
        mem::take(&mut *lock(&sessions)).into_values().fold(
            Leftover::default(),
            |mut leftover, session| {
                leftover.subscriptions.push(session.subscription);
                leftover.pumps.extend(session.pumps);
                leftover
            },
        )
    }

    async fn handle(&mut self, request: Request) {
        let Request {
            method,
            params,
            responder,
        } = request;
        match method.as_str() {
            SESSION_NEW | SESSION_LOAD => self.open(&method, params, responder).await,
            SESSION_PROMPT => self.prompt(params, responder).await,
            _ => {
                let answer = match method.as_str() {
                    SESSION_SET_MODE => self.set_mode(params).await,
                    SESSION_SET_CONFIG_OPTION => self.set_config(params).await,
                    SESSION_CLOSE => self.close(params).await,
                    _ => Err(rpc_error(AcpError::method_not_found())),
                };
                responder.respond(answer);
            }
        }
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<SessionId, Session>> {
        lock(&self.sessions)
    }

    fn subscription(&self, sid: &SessionId) -> Option<SubscriptionId> {
        self.sessions()
            .get(sid)
            .map(|session| session.subscription.clone())
    }

    /// A load's replay goes out before its answer, and the pump's updates,
    /// the command list first, after it.
    async fn open(&mut self, method: &str, params: Value, responder: Responder) {
        let opened = match method {
            SESSION_NEW => self.new_session(params).await,
            _ => self.load_session(params).await,
        };
        match opened {
            Ok((answer, opened)) => {
                responder.respond(Ok(answer));
                self.install(opened);
            }
            Err(e) => responder.respond(Err(e)),
        }
    }

    async fn new_session(&mut self, params: Value) -> Result<(Value, Opened), RpcError> {
        let request: NewSessionRequest = parse(translate::lenient_mcp_servers(params))?;
        let open = OpenSession::New {
            id: None,
            cwd: request.cwd,
            policy: self.policy(),
            config: StartConfig::default(),
            mcp_servers: translate::mcp_servers(&request.mcp_servers),
        };
        let info = self
            .host
            .open(open)
            .await
            .map_err(|e| api_error(&e, &self.host.info()))?;
        session_started(START_FRESH, Some(info.id.0.as_str()));
        let opened = self.attach(&info, None).await?;
        let answer = methods::new_session_response(&info.id.0, current_mode(&opened.params.view))
            .config_options(lock(&opened.params.offer).options());
        Ok((encode(answer)?, opened))
    }

    /// Loading a session that runs here takes its subscription over, so the
    /// run goes on and the client gets the history again. Any other session
    /// is opened anew, after a close still winding down for it.
    async fn load_session(&mut self, params: Value) -> Result<(Value, Opened), RpcError> {
        let request: LoadSessionRequest = parse(translate::lenient_mcp_servers(params))?;
        let named = request.session_id;
        if let Some(teardown) = self.closing.remove(&named) {
            let _ = teardown.await;
        }
        let open = OpenSession::Resume {
            id: HostSessionId(named.0.to_string()),
            cwd: Some(request.cwd),
            policy: self.policy(),
            config: StartConfig::default(),
            mcp_servers: translate::mcp_servers(&request.mcp_servers),
        };
        let info = self
            .host
            .open(open)
            .await
            .map_err(|e| api_error(&e, &self.host.info()))?;
        session_started(START_RESUME, Some(info.id.0.as_str()));
        // Out of the table first, since the rebind ends the stream of the
        // pump it replaces. That one still tells what it holds, a run's end
        // too, and then stops. The prompt it waits on carries over, unless
        // the host no longer knew the subscription the prompt was sent on.
        let held = self.sessions().remove(&named);
        let rebind = held.as_ref().map(|held| held.subscription.clone());
        let mut attached = self.attach(&info, rebind).await;
        match (held, &mut attached) {
            (Some(held), Ok(opened)) if held.subscription == opened.params.subscription => {
                opened.params.prompt = held.prompt;
                opened.draining = held
                    .pumps
                    .into_iter()
                    .filter(|pump| !pump.is_finished())
                    .collect();
            }
            (Some(held), _) => held.lost(),
            (None, _) => {}
        }
        let opened = attached?;
        let view = &opened.params.view;
        let history: Vec<_> = view
            .root
            .transcript
            .iter()
            .map(|committed| Message::clone(&committed.message))
            .collect();
        let history_cwd = info.history_cwd.as_deref().unwrap_or(&info.cwd);
        let home = self.home.as_deref();
        let replay = translate::replay_history(&history, history_cwd, home)
            .into_iter()
            .chain(translate::moved_ends(&view.root, history_cwd, home))
            .chain(carried_spend(view));
        for update in replay {
            pump::session_update(&self.conn, &opened.params.session, update);
        }
        let answer = methods::load_session_response(current_mode(view))
            .config_options(lock(&opened.params.offer).options());
        Ok((encode(answer)?, opened))
    }

    /// Subscribes and folds the catch-up into the view the pump starts from.
    async fn attach(
        &self,
        info: &SessionInfo,
        rebind: Option<SubscriptionId>,
    ) -> Result<Opened, RpcError> {
        let request = SubscribeRequest {
            session: info.id.clone(),
            subscriber: lock(&self.subscriber).clone(),
            resume: None,
            rebind,
        };
        let Subscription { id, mut events, .. } = self
            .host
            .subscribe(request)
            .await
            .map_err(|e| api_error(&e, &self.host.info()))?;
        let mut view = SessionView::default();
        while let Some(event) = events.next().await {
            view.apply(&event);
            if matches!(event.event, SessionEvent::ReplayComplete) {
                break;
            }
        }
        let params = PumpParams {
            session: SessionId::from(info.id.0.clone()),
            subscription: id,
            conn: self.conn.clone(),
            host: Arc::downgrade(&self.host),
            cwd: info.cwd.clone(),
            home: self.home.clone(),
            offer: Arc::new(Mutex::new(Offer::new(&view))),
            view,
            prompt: SharedPrompt::default(),
            sessions: Arc::clone(&self.sessions),
        };
        Ok(Opened {
            params,
            events,
            draining: Vec::new(),
        })
    }

    fn install(&mut self, opened: Opened) {
        let Opened {
            params,
            events,
            draining: mut pumps,
        } = opened;
        let sid = params.session.clone();
        let subscription = params.subscription.clone();
        let prompt = Arc::clone(&params.prompt);
        let offer = Arc::clone(&params.offer);
        // Held over the spawn, or a stream that is over already would end
        // before its session is in the table, and leave it there for good.
        let mut sessions = self.sessions();
        pumps.push(pump::spawn(params, events));
        let session = Session {
            subscription,
            pumps,
            prompt,
            offer,
        };
        sessions.insert(sid, session);
    }

    /// Sent as typed, a leading slash command included, which the host
    /// expands. Answered by the item's terminal fact, see [`pump`].
    async fn prompt(&mut self, params: Value, responder: Responder) {
        let request: PromptRequest = match parse(params) {
            Ok(request) => request,
            Err(e) => return responder.respond(Err(e)),
        };
        let sid = request.session_id;
        let key = command_key();
        let (subscription, prompt) = {
            let sessions = self.sessions();
            let Some(session) = sessions.get(&sid) else {
                return responder.respond(Err(not_found(&sid.0)));
            };
            // ACP v1 has one prompt in flight per session.
            if lock(&session.prompt).is_some() {
                return responder.respond(Err(RpcError::internal(PROMPT_RUNNING)));
            }
            // Set before the send, so the item's end can never come first, and
            // while the session is held, so a pump that ends now answers it.
            *lock(&session.prompt) = Some(PendingPrompt {
                item: QueueItemId(key.0.clone()),
                responder,
            });
            (session.subscription.clone(), Arc::clone(&session.prompt))
        };
        let input = translate::prompt_input(&request.prompt);
        let Err(e) = self
            .host
            .send(&subscription, key, Command::Prompt { input })
            .await
        else {
            return;
        };
        let Some(pending) = lock(&prompt).take() else {
            return;
        };
        match e {
            ApiError::Rejected {
                code: RejectCode::CommandUsage,
                message,
            } => pump::refuse(&self.conn, &sid, pending, &message),
            e => pending
                .responder
                .respond(Err(api_error(&e, &self.host.info()))),
        }
    }

    /// Stops whatever the session runs, a background wake too, as v1 means,
    /// and drops what is queued.
    async fn cancel(&self, params: Value) {
        let request = match serde_json::from_value::<CancelNotification>(params) {
            Ok(request) => request,
            Err(e) => {
                warn!(error = %e, "unreadable session/cancel");
                return;
            }
        };
        let Some(subscription) = self.subscription(&request.session_id) else {
            warn!(session_id = %request.session_id, "cancel for an unknown session");
            return;
        };
        let cancel = Command::Cancel {
            target: CancelTarget::All,
        };
        if let Err(e) = self.host.send(&subscription, command_key(), cancel).await {
            warn!(session_id = %request.session_id, error = %e, "cancel not taken");
        }
    }

    async fn set_mode(&self, params: Value) -> Result<Value, RpcError> {
        let request: SetSessionModeRequest = parse(params)?;
        let mode_id = request.mode_id.0.to_string();
        let mode = methods::mode(&mode_id)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("{UNKNOWN_MODE}: {mode_id}")))?;
        self.configure(&request.session_id, ConfigChange::Mode { mode })
            .await?;
        let update = CurrentModeUpdate::new(SessionModeId::from(mode_id));
        pump::session_update(
            &self.conn,
            &request.session_id,
            SessionUpdate::CurrentModeUpdate(update),
        );
        encode(SetSessionModeResponse::new())
    }

    /// The host checks the model against its policy.
    async fn set_config(&self, params: Value) -> Result<Value, RpcError> {
        let request: SetSessionConfigOptionRequest = parse(params)?;
        if request.config_id.0.as_ref() != methods::MODEL_CONFIG_ID {
            return Err(invalid_params(&format!(
                "{UNKNOWN_CONFIG}: {}",
                request.config_id
            )));
        }
        let SessionConfigOptionValue::ValueId { value } = request.value else {
            return Err(invalid_params(&MODEL_NOT_VALUE_ID));
        };
        let model = value.0.to_string();
        let change = ConfigChange::Model {
            model: model.clone(),
        };
        self.configure(&request.session_id, change).await?;
        let offer = self
            .sessions()
            .get(&request.session_id)
            .map(|session| Arc::clone(&session.offer))
            .ok_or_else(|| not_found(&request.session_id.0))?;
        let mut offer = lock(&offer);
        offer.current = Some(model);
        encode(SetSessionConfigOptionResponse::new(offer.options()))
    }

    async fn configure(&self, sid: &SessionId, change: ConfigChange) -> Result<(), RpcError> {
        let subscription = self.subscription(sid).ok_or_else(|| not_found(&sid.0))?;
        self.host
            .send(&subscription, command_key(), Command::Config { change })
            .await
            .map(drop)
            .map_err(|e| api_error(&e, &self.host.info()))
    }

    /// The client is done with the session for good. An id we do not run is
    /// already closed, so it succeeds too. All the client sees stops before
    /// the answer, and the host winds the run down in [`Server::closing`],
    /// so every other session keeps being served.
    async fn close(&mut self, params: Value) -> Result<Value, RpcError> {
        let request: CloseSessionRequest = parse(params)?;
        let sid = request.session_id;
        let held = self.sessions().remove(&sid);
        if let Some(session) = held {
            info!(session_id = %sid, "closing session");
            session.stop().await;
            let host = Arc::clone(&self.host);
            let id = HostSessionId(sid.0.to_string());
            let teardown = tokio::spawn(async move {
                if let Err(e) = host.close(id).await {
                    debug!(error = %e, "closed a session that had already ended");
                }
            });
            self.closing.retain(|_, teardown| !teardown.is_finished());
            self.closing.insert(sid, teardown);
        }
        encode(CloseSessionResponse::new())
    }

    fn policy(&self) -> Policy {
        front::policy(self.background, lock(&self.subscriber).asks.question)
    }
}

fn current_mode(view: &SessionView) -> &'static str {
    methods::mode_id(view.config.as_ref().map(|config| &config.mode))
}

/// What a stored session spent before this open, which the catch-up folded
/// and the client has not heard yet.
fn carried_spend(view: &SessionView) -> Option<SessionUpdate> {
    view.root.last_usage.as_ref()?;
    let context = view.context.as_ref()?;
    Some(translate::usage_update(
        &TokenUsage::default(),
        context.size,
        context.window,
        view.root.totals.cost,
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{self, ErrorKind};

    use async_trait::async_trait;
    use maki_protocol::testing::FakeHost;
    use maki_protocol::{
        AskAnswer, HostInfo, Mode, ModelInfo, ModelList, PermissionAnswer, PromptInput, Seq,
        Sequenced, SessionConfig,
    };
    use maki_server::HostSettings;
    use maki_server::testing::{
        self, EXCLUDED_MODEL, ScriptedProvider, ScriptedStack, Turn, Watch, guarded_call,
    };
    use maki_storage::StateDir;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::io::{duplex, split};
    use tokio::sync::watch;
    use tokio::time::sleep;

    use super::*;
    use crate::connection::{CANCEL_REQUEST, ID, METHOD};
    use crate::front::{INITIALIZE, SESSION_CANCEL};
    use crate::remote_host::{DialedReader, DialedWriter, Dialer, RemoteHost};
    use crate::testing::{
        NO_LATENCY, PIPE_CAPACITY, Pipes, RawPeer, cancel_request, notification, pipe, request,
    };

    const INITIALIZE_ID: u64 = 0;
    const NEW_ID: u64 = 1;
    const PROMPT_ID: u64 = 2;
    const CONFIG_ID: u64 = 3;
    const CLOSE_ID: u64 = 4;
    const LOAD_ID: u64 = 5;
    const SECOND_PROMPT_ID: u64 = 6;
    /// The first request the agent makes of this client.
    const FIRST_AGENT_REQUEST: u64 = 0;
    const PROTOCOL_VERSION: u64 = 1;
    const NEWER_PROTOCOL_VERSION: u64 = 2;
    const USER_TEXT: &str = "Tidy up the notes";
    const OTHER_TEXT: &str = "Another client's prompt";
    const REPLY: &str = "Tidied.";
    const SECOND_REPLY: &str = "Tidied again.";
    const STALLED: &str = "Thinking it over";
    const GUARDED_CALL: &str = "toolu_guarded";
    const REQUEST_PERMISSION: &str = "session/request_permission";
    const ALLOW_ONCE: &str = "allow_once";
    const END_TURN: &str = "end_turn";
    const CANCELLED: &str = "cancelled";
    const COMPLETED: &str = "completed";
    const USER_CHUNK: &str = "user_message_chunk";
    const AGENT_CHUNK: &str = "agent_message_chunk";
    const COMMANDS_UPDATE: &str = "available_commands_update";
    const USAGE_UPDATE: &str = "usage_update";
    const CONFIG_UPDATE: &str = "config_option_update";
    const OFFERED: &str = "scripted/offered";
    const FOUND_LATER: &str = "scripted/found-later";
    const SWITCHED_TO: &str = "anthropic/claude-sonnet-4-5";
    const OPTION_VALUES: &str = "/configOptions/0/options";
    const UPDATE_MODEL: &str = "/params/update/configOptions/0/currentValue";
    const FAKE_SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const ERROR_MESSAGE: &str = "/error/message";
    const RESULT_VERSION: &str = "/result/protocolVersion";
    const RESULT_SESSION: &str = "/result/sessionId";
    const RESULT_MODE: &str = "/result/modes/currentModeId";
    const STOP_REASON: &str = "/result/stopReason";
    const ERROR_CODE: &str = "/error/code";
    const UPDATE_KIND: &str = "/params/update/sessionUpdate";
    const UPDATE_TEXT: &str = "/params/update/content/text";
    const UPDATE_STATUS: &str = "/params/update/status";
    const UPDATE_USED: &str = "/params/update/used";
    const ASKED_CALL: &str = "/params/toolCall/toolCallId";
    const SERVE_FAILED: &str = "serving ends cleanly at the end of input";
    const NO_ANSWER: &str = "the transcript ends with the answer";
    const HOST_GONE: &str = "the test holds the agent's host up";
    const NOT_ATTACHED: &str = "the attached agent reaches its host";
    const GATED_FILE: &str = ".maki/init.lua";
    const HOW_TO_TRUST: &str = "maki trust add";
    const NO_ASK: &str = "the other client sees the ask the session waits on";
    const NOT_ANSWERED: &str = "the other client's answer is taken";
    const WHAT_IT_REACHED: &str = "plain `maki acp`, which only serves editors";
    const SERVED_ANYWAY: &str = "a maki client was served by an agent for editors";

    struct PlainAcp(Arc<LocalHost>);

    #[async_trait]
    impl Dialer for PlainAcp {
        async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
            let (client, served) = duplex(PIPE_CAPACITY);
            let (reader, writer) = split(served);
            let service = attached(self.0.clone(), PathBuf::new(), false, None);
            tokio::spawn(serve_on(service, reader, writer));
            let (reader, writer) = split(client);
            Ok((Box::new(reader), Box::new(writer)))
        }
    }

    /// `maki acp` over a pipe, on a host whose model follows a script, and
    /// a client that initialized it.
    struct Agent {
        peer: RawPeer,
        host: Weak<LocalHost>,
        served: JoinHandle<color_eyre::Result<()>>,
        cwd: TempDir,
        _state: TempDir,
    }

    impl Agent {
        async fn start(script: Vec<Turn>) -> Self {
            let mut agent = Self::spawn(script);
            agent.initialize().await;
            agent
        }

        /// As `maki acp --attach` serves an editor: every session runs on
        /// a host in another process, reached over the native wire.
        async fn start_attached(script: Vec<Turn>) -> Self {
            Self::attached_to(scripted(script)).await
        }

        async fn attached_to(hosting: Hosting) -> Self {
            let pipes = Pipes::new(hosting.0.clone(), NO_LATENCY);
            Self::attached_over(pipes, hosting).await
        }

        async fn attached_over(pipes: Arc<dyn Dialer>, (host, cwd, state): Hosting) -> Self {
            let remote = FreshHost::connect(pipes).await.expect(NOT_ATTACHED);
            let service = attached(Arc::new(remote), cwd.path().to_path_buf(), false, None);
            let mut agent = Self::serve(service, Arc::downgrade(&host), cwd, state);
            agent.initialize().await;
            agent
        }

        /// Serving, with no `initialize` sent yet.
        fn spawn(script: Vec<Turn>) -> Self {
            Self::spawn_on(scripted(script))
        }

        fn spawn_on((host, cwd, state): Hosting) -> Self {
            let service = Service {
                host: host.clone(),
                own: None,
                launch_dir: cwd.path().to_path_buf(),
                child_env: Vec::new(),
                relay: false,
                background: false,
                home: None,
            };
            Self::serve(service, Arc::downgrade(&host), cwd, state)
        }

        fn serve(service: Service, host: Weak<LocalHost>, cwd: TempDir, state: TempDir) -> Self {
            let (reader, writer, peer) = pipe();
            Self {
                peer,
                host,
                served: tokio::spawn(serve_on(service, reader, writer)),
                cwd,
                _state: state,
            }
        }

        async fn initialize(&mut self) {
            let initialize = json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {}});
            let seen = self.call(INITIALIZE_ID, INITIALIZE, initialize).await;
            assert_eq!(
                answer(&seen).pointer(RESULT_VERSION),
                Some(&json!(PROTOCOL_VERSION))
            );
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

        async fn call(&mut self, id: u64, method: &str, params: Value) -> Vec<Value> {
            self.peer.send(&request(json!(id), method, params)).await;
            self.through_answer(id).await
        }

        /// A new session's id, once its command list followed the answer.
        async fn open(&mut self) -> Value {
            let params = json!({"cwd": self.cwd.path(), "mcpServers": []});
            let seen = self.call(NEW_ID, SESSION_NEW, params).await;
            let session = answer(&seen).pointer(RESULT_SESSION).unwrap().clone();
            self.expect_commands().await;
            session
        }

        async fn load(&mut self, session: &Value) -> Vec<Value> {
            let params = json!({"sessionId": session, "cwd": self.cwd.path(), "mcpServers": []});
            let seen = self.call(LOAD_ID, SESSION_LOAD, params).await;
            self.expect_commands().await;
            seen
        }

        /// The prompt that went with its host is answered in words, the next
        /// one with what has the editor load the session again. Returns what
        /// came after the first answer.
        async fn expect_lost(&mut self, session: &Value) -> Vec<Value> {
            let seen = self.through_answer(PROMPT_ID).await;
            assert_eq!(
                answer(&seen).pointer(ERROR_MESSAGE),
                Some(&json!(SESSION_LOST))
            );
            self.send_prompt(SECOND_PROMPT_ID, session).await;
            let seen = self.through_answer(SECOND_PROMPT_ID).await;
            let unknown = not_found(session.as_str().unwrap()).code;
            assert_eq!(answer(&seen).pointer(ERROR_CODE), Some(&json!(unknown)));
            seen
        }

        async fn expect_commands(&mut self) {
            let update = self.peer.recv().await;
            assert_eq!(update.pointer(UPDATE_KIND), Some(&json!(COMMANDS_UPDATE)));
        }

        async fn send_prompt(&mut self, id: u64, session: &Value) {
            let params = json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": USER_TEXT}],
            });
            self.peer
                .send(&request(json!(id), SESSION_PROMPT, params))
                .await;
        }

        /// Skips the updates before the agent's next request of the client.
        async fn next_request(&mut self) -> Value {
            loop {
                let message = self.peer.recv().await;
                if message.get(METHOD).is_some() && message.get(ID).is_some() {
                    return message;
                }
            }
        }

        /// Another client of the same host answers the ask the session
        /// waits on before this one does.
        async fn answer_elsewhere(&self, session: &Value) {
            let host = self.host.upgrade().expect(HOST_GONE);
            let session = HostSessionId(session.as_str().unwrap().into());
            let mut subscriber = translate::subscriber(&ClientCapabilities::default(), None);
            subscriber.asks.permission = true;
            let other = Watch::attach(&*host, &session, subscriber).await;
            let ask = other.view.asks.first().expect(NO_ASK).id.clone();
            let answer = AskAnswer::Permission {
                answer: PermissionAnswer::AllowOnce,
            };
            host.send(&other.id, command_key(), Command::Answer { ask, answer })
                .await
                .expect(NOT_ANSWERED);
        }

        /// What reached the client up to `method`, which comes last.
        async fn through_method(&mut self, method: &str) -> Value {
            loop {
                let message = self.peer.recv().await;
                if message[METHOD] == method {
                    return message;
                }
            }
        }

        async fn through_text(&mut self, text: &str) {
            while self.peer.recv().await.pointer(UPDATE_TEXT) != Some(&json!(text)) {}
        }

        /// Another client of the same host starts a run that only a cancel
        /// ends. Its subscription stays attached while the test holds it.
        async fn run_for_another_client(&self, session: &Value) -> Subscription {
            let host = self.host.upgrade().expect(HOST_GONE);
            let request = SubscribeRequest {
                session: HostSessionId(session.as_str().unwrap().into()),
                subscriber: translate::subscriber(&ClientCapabilities::default(), None),
                resume: None,
                rebind: None,
            };
            let other = host.subscribe(request).await.unwrap();
            let input = PromptInput {
                text: OTHER_TEXT.into(),
                images: Vec::new(),
            };
            host.send(&other.id, command_key(), Command::Prompt { input })
                .await
                .unwrap();
            other
        }

        /// Ends the client's input. The agent winds down, writes all it owes
        /// and shuts its output before serving returns.
        async fn finish(mut self) {
            self.peer.close_output().await;
            while !self.peer.ended().await {}
            self.served.await.unwrap().expect(SERVE_FAILED);
        }
    }

    /// A host, the folder its sessions work in, and the one it keeps them in.
    type Hosting = (Arc<LocalHost>, TempDir, TempDir);

    /// It runs nothing and offers `models`.
    fn offering(models: Models) -> Hosting {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let stack = ScriptedStack::new(ScriptedProvider::new(Vec::new()));
        let host = LocalHost::new(HostParams {
            models,
            ..HostParams::new(Arc::new(stack), storage)
        });
        (Arc::new(host), TempDir::new().unwrap(), state)
    }

    fn model(spec: &str) -> ModelInfo {
        ModelInfo {
            spec: spec.into(),
            ..ModelInfo::default()
        }
    }

    fn offered(options: &Value) -> Vec<&str> {
        let options = options.pointer(OPTION_VALUES).and_then(Value::as_array);
        options
            .unwrap()
            .iter()
            .filter_map(|option| option["value"].as_str())
            .collect()
    }

    /// Its model follows `script`.
    fn scripted(script: Vec<Turn>) -> Hosting {
        let state = TempDir::new().unwrap();
        let cwd = TempDir::new().unwrap();
        // Custom commands come off the user's own disk.
        let settings = HostSettings {
            custom_commands: false,
            ..HostSettings::default()
        };
        let storage = StateDir::from_path(state.path().to_path_buf());
        let provider = ScriptedProvider::new(script);
        let host = Arc::new(testing::local_host(provider, storage, settings));
        (host, cwd, state)
    }

    /// An editor has no way to show the trust question, so nothing asks it and no prompt
    /// waits for an answer.
    #[test_case(false ; "in_this_process")]
    #[test_case(true ; "in_another_process")]
    #[tokio::test]
    async fn an_open_trust_question_is_told_in_the_chat_and_holds_nothing(attached: bool) {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        for dir in [".git", ".maki"] {
            fs::create_dir(cwd.path().join(dir)).unwrap();
        }
        fs::write(cwd.path().join(GATED_FILE), "").unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let provider = ScriptedProvider::new(vec![Turn::Text(REPLY), Turn::Text(SECOND_REPLY)]);
        let settings = HostSettings::default();
        let host = testing::consulting_host(provider, storage, settings);
        let hosting = (Arc::new(host), cwd, state);
        let mut agent = match attached {
            true => Agent::attached_to(hosting).await,
            false => {
                let mut agent = Agent::spawn_on(hosting);
                agent.initialize().await;
                agent
            }
        };

        let session = agent.open().await;
        let mut seen = Vec::new();
        for prompt in [PROMPT_ID, SECOND_PROMPT_ID] {
            agent.send_prompt(prompt, &session).await;
            seen.extend(agent.through_answer(prompt).await);
            assert_eq!(answer(&seen).pointer(STOP_REASON), Some(&json!(END_TURN)));
        }

        let seen: Vec<_> = seen.iter().map(Value::to_string).collect();
        let told = seen.iter().filter(|said| said.contains(GATED_FILE));
        let [told] = told.collect::<Vec<_>>()[..] else {
            panic!("{seen:?}");
        };
        assert!(told.contains(HOW_TO_TRUST), "{told}");
    }

    fn answer(seen: &[Value]) -> &Value {
        seen.last().expect(NO_ANSWER)
    }

    fn stop_reason(seen: &[Value]) -> Option<&Value> {
        answer(seen).pointer(STOP_REASON)
    }

    /// The text of each message chunk, with its kind.
    fn chunks(seen: &[Value]) -> Vec<(&Value, &Value)> {
        seen.iter()
            .filter_map(|message| {
                let kind = message.pointer(UPDATE_KIND)?;
                let chunk = [USER_CHUNK, AGENT_CHUNK]
                    .iter()
                    .any(|wanted| kind == wanted);
                chunk.then_some((kind, message.pointer(UPDATE_TEXT)?))
            })
            .collect()
    }

    /// What the last usage update said the context holds.
    fn context_used(seen: &[Value]) -> Option<&Value> {
        seen.iter()
            .rev()
            .find(|message| message.pointer(UPDATE_KIND) == Some(&json!(USAGE_UPDATE)))?
            .pointer(UPDATE_USED)
    }

    #[tokio::test]
    async fn a_client_asking_for_a_newer_acp_is_answered_in_v1() {
        let mut agent = Agent::spawn(Vec::new());
        let initialize = json!({ "protocolVersion": NEWER_PROTOCOL_VERSION });

        let seen = agent.call(INITIALIZE_ID, INITIALIZE, initialize).await;

        assert_eq!(
            answer(&seen).pointer(RESULT_VERSION),
            Some(&json!(PROTOCOL_VERSION))
        );
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_prompt_is_answered_when_its_run_ends() {
        let mut agent = Agent::start(vec![Turn::Text(REPLY)]).await;
        let session = agent.open().await;

        agent.send_prompt(PROMPT_ID, &session).await;
        let seen = agent.through_answer(PROMPT_ID).await;

        assert_eq!(chunks(&seen), [(&json!(AGENT_CHUNK), &json!(REPLY))]);
        assert_eq!(stop_reason(&seen), Some(&json!(END_TURN)));
        agent.finish().await;
    }

    /// A run of another client holds the session, so the prompt waits in
    /// the queue, and the cancel drops it from there.
    #[tokio::test]
    async fn a_cancelled_queued_prompt_answers_cancelled() {
        let mut agent = Agent::start(vec![Turn::Stall(STALLED)]).await;
        let session = agent.open().await;
        let _other = agent.run_for_another_client(&session).await;

        agent.send_prompt(PROMPT_ID, &session).await;
        let cancel = notification(SESSION_CANCEL, json!({"sessionId": session}));
        agent.peer.send(&cancel).await;
        let seen = agent.through_answer(PROMPT_ID).await;

        assert_eq!(stop_reason(&seen), Some(&json!(CANCELLED)));
        agent.finish().await;
    }

    #[test_case(json!(FIRST_AGENT_REQUEST) ; "numeric_id")]
    #[test_case(json!(FIRST_AGENT_REQUEST.to_string()) ; "string_echo_of_the_id")]
    #[tokio::test]
    async fn an_allowed_call_runs_and_its_prompt_ends(echoed_id: Value) {
        let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
        let mut agent = Agent::start(script).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;

        let ask = agent.next_request().await;
        assert_eq!(ask[METHOD], REQUEST_PERMISSION);
        assert_eq!(ask[ID], FIRST_AGENT_REQUEST);
        assert_eq!(ask.pointer(ASKED_CALL), Some(&json!(GUARDED_CALL)));
        let allowed = json!({"outcome": {"outcome": "selected", "optionId": ALLOW_ONCE}});
        agent.peer.answer(&json!({ID: echoed_id}), allowed).await;
        let seen = agent.through_answer(PROMPT_ID).await;

        let completed = seen
            .iter()
            .any(|message| message.pointer(UPDATE_STATUS) == Some(&json!(COMPLETED)));
        assert!(completed);
        assert_eq!(stop_reason(&seen), Some(&json!(END_TURN)));
        agent.finish().await;
    }

    /// `maki acp --attach`: a v1 editor on a host in another process.
    /// Another client answers first, and v1 has
    /// no other way to hear that than the request being withdrawn.
    #[tokio::test]
    async fn an_attached_v1_client_has_an_ask_answered_elsewhere_withdrawn() {
        let script = vec![guarded_call(GUARDED_CALL), Turn::Text(REPLY)];
        let mut agent = Agent::start_attached(script).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        let asked = agent.next_request().await;
        assert_eq!(asked[METHOD], REQUEST_PERMISSION);

        agent.answer_elsewhere(&session).await;

        let withdrawn = agent.through_method(CANCEL_REQUEST).await;
        assert_eq!(withdrawn, cancel_request(asked[ID].clone()));
        let seen = agent.through_answer(PROMPT_ID).await;
        assert_eq!(chunks(&seen), [(&json!(AGENT_CHUNK), &json!(REPLY))]);
        assert_eq!(stop_reason(&seen), Some(&json!(END_TURN)));
        agent.finish().await;
    }

    /// The host stays away until it has let the subscriptions go. The ask it
    /// waited on is withdrawn too.
    #[tokio::test(start_paused = true)]
    async fn a_prompt_is_answered_when_its_host_goes() {
        let hosting = scripted(vec![guarded_call(GUARDED_CALL)]);
        let pipes = Pipes::new(hosting.0.clone(), NO_LATENCY);
        let mut agent = Agent::attached_over(pipes.clone(), hosting).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        let asked = agent.next_request().await;

        pipes.unplug(ErrorKind::ConnectionRefused);

        let seen = agent.expect_lost(&session).await;
        assert!(seen.contains(&cancel_request(asked[ID].clone())));
        agent.finish().await;
    }

    /// As `maki serve stop` ends it under an open editor. The dial starts the next one.
    #[tokio::test(start_paused = true)]
    async fn a_host_that_went_is_dialed_ahead_of_the_next_open() {
        let hosting = scripted(Vec::new());
        let pipes = Pipes::new(hosting.0.clone(), NO_LATENCY);
        let agent = Agent::attached_over(pipes.clone(), hosting).await;

        pipes.cut();
        sleep(HostSettings::default().rebind_grace).await;

        assert_eq!(pipes.dials(), 2);
        agent.finish().await;
    }

    /// The laptop slept, or somebody stopped the host. The agent of the editor goes on, also
    /// when a host that did not come up was given up on.
    #[test_case(ErrorKind::ConnectionRefused ; "away")]
    #[test_case(ErrorKind::PermissionDenied ; "given_up_on")]
    #[tokio::test(start_paused = true)]
    async fn a_load_reaches_a_host_that_was_away_for_long(why: ErrorKind) {
        let hosting = scripted(vec![Turn::Text(REPLY), Turn::Text(REPLY)]);
        let pipes = Pipes::new(hosting.0.clone(), NO_LATENCY);
        let mut agent = Agent::attached_over(pipes.clone(), hosting).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        agent.through_answer(PROMPT_ID).await;

        pipes.unplug(why);
        sleep(HostSettings::default().rebind_grace * 2).await;
        pipes.plug_in();

        let seen = agent.load(&session).await;
        assert_eq!(
            chunks(&seen).last(),
            Some(&(&json!(AGENT_CHUNK), &json!(REPLY)))
        );
        agent.send_prompt(SECOND_PROMPT_ID, &session).await;
        let seen = agent.through_answer(SECOND_PROMPT_ID).await;
        assert_eq!(answer(&seen).pointer(ERROR_MESSAGE), None);
        agent.finish().await;
    }

    /// Reached by mistake, like by an ssh that runs another command. It names what answered.
    #[tokio::test]
    async fn a_maki_client_is_refused_and_told_what_it_reached() {
        let (host, _cwd, _state) = scripted(Vec::new());
        let dialer = Arc::new(PlainAcp(host));

        let refused = RemoteHost::connect_to_stay(dialer).await;

        let Some(ApiError::Incompatible { message }) = refused.err() else {
            panic!("{SERVED_ANYWAY}");
        };
        assert!(message.contains(WHAT_IT_REACHED), "{message}");
    }

    #[tokio::test]
    async fn a_model_the_policy_refuses_is_invalid_params() {
        let mut agent = Agent::start(Vec::new()).await;
        let session = agent.open().await;

        let params = json!({
            "sessionId": session,
            "configId": methods::MODEL_CONFIG_ID,
            "value": EXCLUDED_MODEL,
        });
        let seen = agent
            .call(CONFIG_ID, SESSION_SET_CONFIG_OPTION, params)
            .await;

        assert_eq!(
            answer(&seen).pointer(ERROR_CODE),
            Some(&json!(INVALID_PARAMS))
        );
        agent.finish().await;
    }

    /// At open, as the host finds more, which is told once, and in the answer to
    /// a switch.
    #[test_case(false ; "in_this_process")]
    #[test_case(true ; "in_another_process")]
    #[tokio::test]
    async fn a_client_is_offered_the_models_of_the_host(attached: bool) {
        let (models, known) = watch::channel(ModelList {
            models: vec![model(OFFERED)],
            ..ModelList::default()
        });
        let known = Models::new(known);
        let mut agent = if attached {
            Agent::attached_to(offering(known)).await
        } else {
            let mut agent = Agent::spawn_on(offering(known));
            agent.initialize().await;
            agent
        };
        let params = json!({"cwd": agent.cwd.path(), "mcpServers": []});
        let seen = agent.call(NEW_ID, SESSION_NEW, params).await;
        agent.expect_commands().await;
        let opened = answer(&seen);
        assert!(offered(&opened["result"]).contains(&OFFERED), "{opened}");

        models.send_modify(|list| list.models.push(model(FOUND_LATER)));
        let grown = agent.peer.recv().await;
        assert_eq!(grown.pointer(UPDATE_KIND), Some(&json!(CONFIG_UPDATE)));
        let found = offered(&grown["params"]["update"]).contains(&FOUND_LATER);
        assert!(found, "{grown}");

        // How the look for them goes is nothing to offer.
        models.send_modify(|list| list.is_loading = true);
        let params = json!({
            "sessionId": opened.pointer(RESULT_SESSION),
            "configId": methods::MODEL_CONFIG_ID,
            "value": SWITCHED_TO,
        });
        let seen = agent
            .call(CONFIG_ID, SESSION_SET_CONFIG_OPTION, params)
            .await;
        let [switched] = seen.as_slice() else {
            panic!("the models are told once: {seen:?}");
        };
        for spec in [OFFERED, FOUND_LATER, SWITCHED_TO] {
            assert!(offered(&switched["result"]).contains(&spec), "{switched}");
        }
        agent.finish().await;
    }

    /// Editors pick their default model right after the open, while the list
    /// still grows. This host acks the switch and has not told it yet, as when
    /// the pump is behind.
    #[tokio::test]
    async fn a_growing_list_names_the_model_just_picked() {
        let cwd = TempDir::new().unwrap();
        let info = SessionInfo {
            id: HostSessionId(FAKE_SESSION.into()),
            cwd: cwd.path().to_path_buf(),
            history_cwd: None,
            host: HostInfo::default(),
        };
        let told = |seq, event| Sequenced {
            seq: Seq(seq),
            origin: None,
            by: None,
            event,
        };
        let config = SessionConfig {
            model: OFFERED.into(),
            mode: Mode::Build,
            thinking: None,
            thinking_picked: false,
            fast: false,
            yolo: false,
            workflow: false,
            context_window: None,
        };
        let opened = told(1, SessionEvent::Config { config });
        let host = Arc::new(FakeHost::new(info, vec![opened]));
        let service = attached(host.clone(), cwd.path().to_path_buf(), false, None);
        let mut agent = Agent::serve(service, Weak::new(), cwd, TempDir::new().unwrap());
        agent.initialize().await;
        let session = agent.open().await;
        let params = json!({
            "sessionId": session,
            "configId": methods::MODEL_CONFIG_ID,
            "value": SWITCHED_TO,
        });
        agent
            .call(CONFIG_ID, SESSION_SET_CONFIG_OPTION, params)
            .await;

        let models = ModelList {
            models: [OFFERED, SWITCHED_TO].map(model).into(),
            ..ModelList::default()
        };
        host.push(told(2, SessionEvent::Models(models)));

        let grown = agent.peer.recv().await;
        assert_eq!(grown.pointer(UPDATE_KIND), Some(&json!(CONFIG_UPDATE)));
        assert_eq!(grown.pointer(UPDATE_MODEL), Some(&json!(SWITCHED_TO)));
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_closed_session_answers_its_prompt_first_and_takes_no_more() {
        let mut agent = Agent::start(vec![Turn::Stall(STALLED)]).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;

        let close = json!({"sessionId": session});
        let seen = agent.call(CLOSE_ID, SESSION_CLOSE, close).await;
        let answers: Vec<&Value> = seen
            .iter()
            .filter(|message| message.get(METHOD).is_none())
            .collect();
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0][ID], PROMPT_ID);
        assert_eq!(answers[0].pointer(STOP_REASON), Some(&json!(CANCELLED)));

        agent.send_prompt(SECOND_PROMPT_ID, &session).await;
        let seen = agent.through_answer(SECOND_PROMPT_ID).await;
        assert!(answer(&seen).pointer(ERROR_CODE).is_some());
        agent.finish().await;
    }

    /// Only `session/close` ends a session, and a host that lives on keeps the
    /// ones a client leaves.
    #[tokio::test]
    async fn closing_ends_the_session_and_leaving_only_detaches() {
        let mut agent = Agent::start(Vec::new()).await;
        let closed = agent.open().await;
        let left = agent.open().await;
        let host = agent.host.upgrade().expect(HOST_GONE);
        agent
            .call(CLOSE_ID, SESSION_CLOSE, json!({"sessionId": closed}))
            .await;

        agent.finish().await;

        let live = ListFilter {
            live_only: true,
            ..ListFilter::default()
        };
        let live = host.list(live).await.unwrap();
        let ids: Vec<&str> = live.iter().map(|summary| summary.id.0.as_str()).collect();
        assert_eq!(ids, [left.as_str().unwrap()]);
    }

    /// So the ask waits on, for another client or `unattended_asks` (decision 4).
    #[tokio::test]
    async fn a_client_that_leaves_never_answers_its_asks() {
        let mut agent = Agent::start(vec![guarded_call(GUARDED_CALL)]).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        assert_eq!(agent.next_request().await[METHOD], REQUEST_PERMISSION);
        let host = agent.host.upgrade().expect(HOST_GONE);

        agent.finish().await;

        let session = HostSessionId(session.as_str().unwrap().into());
        let subscriber = translate::subscriber(&ClientCapabilities::default(), None);
        let other = Watch::attach(&*host, &session, subscriber).await;
        assert_eq!(other.view.asks.len(), 1);
    }

    #[tokio::test]
    async fn a_loaded_session_replays_its_history_then_runs_on() {
        let script = vec![Turn::Text(REPLY), Turn::Text(SECOND_REPLY)];
        let mut agent = Agent::start(script).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        let live = agent.through_answer(PROMPT_ID).await;
        agent
            .call(CLOSE_ID, SESSION_CLOSE, json!({"sessionId": session}))
            .await;

        let seen = agent.load(&session).await;
        assert_eq!(
            chunks(&seen),
            [
                (&json!(USER_CHUNK), &json!(USER_TEXT)),
                (&json!(AGENT_CHUNK), &json!(REPLY)),
            ]
        );
        assert!(context_used(&live).is_some_and(|used| used != 0));
        assert_eq!(context_used(&seen), context_used(&live));
        assert_eq!(
            answer(&seen).pointer(RESULT_MODE),
            Some(&json!(methods::MODE_BUILD))
        );

        agent.send_prompt(SECOND_PROMPT_ID, &session).await;
        let seen = agent.through_answer(SECOND_PROMPT_ID).await;
        assert_eq!(chunks(&seen), [(&json!(AGENT_CHUNK), &json!(SECOND_REPLY))]);
        assert_eq!(stop_reason(&seen), Some(&json!(END_TURN)));
        agent.finish().await;
    }

    /// It comes back without the session, like one that crashed, and the
    /// load opens it from its file.
    #[tokio::test(start_paused = true)]
    async fn a_session_loads_again_once_its_host_restarted() {
        let script = vec![
            Turn::Text(REPLY),
            Turn::Stall(STALLED),
            Turn::Text(SECOND_REPLY),
        ];
        let hosting = scripted(script);
        let pipes = Pipes::new(hosting.0.clone(), NO_LATENCY);
        let mut agent = Agent::attached_over(pipes.clone(), hosting).await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        agent.through_answer(PROMPT_ID).await;
        agent.send_prompt(PROMPT_ID, &session).await;
        agent.through_text(STALLED).await;

        pipes.unplug(ErrorKind::ConnectionRefused);
        let host = agent.host.upgrade().expect(HOST_GONE);
        let id = HostSessionId(session.as_str().unwrap().into());
        host.close(id).await.unwrap();
        drop(host);
        pipes.plug_in();

        agent.expect_lost(&session).await;
        let seen = agent.load(&session).await;
        let replayed = chunks(&seen);
        assert!(replayed.contains(&(&json!(AGENT_CHUNK), &json!(REPLY))));
        agent.send_prompt(SECOND_PROMPT_ID, &session).await;
        let seen = agent.through_answer(SECOND_PROMPT_ID).await;
        assert_eq!(chunks(&seen), [(&json!(AGENT_CHUNK), &json!(SECOND_REPLY))]);
        agent.finish().await;
    }

    /// The fake ends the stream and keeps the session, as a host does for a
    /// client that fell behind.
    #[tokio::test]
    async fn a_client_that_fell_behind_has_its_prompt_answered() {
        let cwd = TempDir::new().unwrap();
        let info = SessionInfo {
            id: HostSessionId(FAKE_SESSION.into()),
            cwd: cwd.path().to_path_buf(),
            history_cwd: None,
            host: HostInfo::default(),
        };
        let host = Arc::new(FakeHost::new(info, Vec::new()));
        let service = attached(host.clone(), cwd.path().to_path_buf(), false, None);
        let mut agent = Agent::serve(service, Weak::new(), cwd, TempDir::new().unwrap());
        agent.initialize().await;
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        // Answered after the prompt before it reached the host.
        let mode = json!({"sessionId": session, "modeId": methods::MODE_PLAN});
        agent.call(CONFIG_ID, SESSION_SET_MODE, mode).await;

        let (subscription, _) = host.commands().remove(0);
        host.detach(&subscription).await.unwrap();

        agent.expect_lost(&session).await;
        agent.load(&session).await;
        agent.finish().await;
    }

    /// The load ends the stream the prompt was told on, which is no loss.
    #[test_case(false ; "in_this_process")]
    #[test_case(true ; "in_another_process")]
    #[tokio::test]
    async fn a_prompt_outlives_a_reload_of_its_session(is_attached: bool) {
        let script = vec![Turn::Stall(STALLED)];
        let mut agent = match is_attached {
            true => Agent::start_attached(script).await,
            false => Agent::start(script).await,
        };
        let session = agent.open().await;
        agent.send_prompt(PROMPT_ID, &session).await;
        agent.through_text(STALLED).await;

        agent.load(&session).await;
        let cancel = notification(SESSION_CANCEL, json!({"sessionId": session}));
        agent.peer.send(&cancel).await;

        let seen = agent.through_answer(PROMPT_ID).await;
        assert_eq!(stop_reason(&seen), Some(&json!(CANCELLED)));
        agent.finish().await;
    }

    #[test_case(methods::MODE_BUILD ; "build")]
    #[test_case(methods::MODE_PLAN ; "plan")]
    #[tokio::test]
    async fn reloading_a_live_session_answers_its_mode(mode: &str) {
        let mut agent = Agent::start(Vec::new()).await;
        let session = agent.open().await;
        let params = json!({"sessionId": session, "modeId": mode});
        agent.call(CONFIG_ID, SESSION_SET_MODE, params).await;

        let seen = agent.load(&session).await;

        assert_eq!(answer(&seen).pointer(RESULT_MODE), Some(&json!(mode)));
        agent.finish().await;
    }
}
