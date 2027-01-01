//! One session's events, folded through [`SessionView`] and told to the
//! client as ACP v1: `session/update`s, the asks put to it, and the answer
//! to its `session/prompt`.

use std::collections::HashMap;
use std::future::ready;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use agent_client_protocol_schema::v1::{
    AgentRequest, ConfigOptionUpdate, Error as AcpError, PromptResponse, RequestPermissionRequest,
    SessionConfigOption, SessionId, SessionNotification, SessionUpdate, StopReason, ToolCallId,
    ToolCallUpdate, ToolCallUpdateFields,
};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, poll};
use maki_protocol::{
    Ask, AskAnswer, AskId, ChunkKind, Command, CommandKey, DropReason, EventStream, Failure,
    FailureKind, ModelInfo, Origin, PermissionAsk, QueueItemId, RunCause, RunId, RunOutcome,
    Sequenced, SessionApi, SessionEvent, SessionView, SubscriptionId, ToolCall,
};
use maki_storage::id::MakiId;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::unconstrained;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::connection::{Connection, Responder, RpcError, lock};
use crate::server::{Session, Sessions};
use crate::{commands, elicitation, methods, permissions, translate};

const SESSION_UPDATE: &str = "session/update";

pub(crate) type SharedPrompt = Arc<Mutex<Option<PendingPrompt>>>;
/// The answer to a switch goes out before the pump hears of the switch, so both
/// tell the client from this one.
pub(crate) type SharedOffer = Arc<Mutex<Offer>>;

/// The model in use and those the client may switch to.
pub(crate) struct Offer {
    /// `None` only for a session that never opened, as the host publishes the
    /// config at open.
    pub(crate) current: Option<String>,
    models: Vec<ModelInfo>,
}

impl Offer {
    pub(crate) fn new(view: &SessionView) -> Self {
        Self {
            current: view.config.as_ref().map(|config| config.model.clone()),
            models: view.models.models.clone(),
        }
    }

    pub(crate) fn options(&self) -> Vec<SessionConfigOption> {
        self.current
            .iter()
            .map(|current| methods::model_config_option(current, &self.models))
            .collect()
    }
}

/// The client's outstanding `session/prompt`, answered by its item's one
/// terminal fact: the end of the run that took it, so a background wake
/// never answers it, or its drop from the queue.
pub(crate) struct PendingPrompt {
    pub(crate) item: QueueItemId,
    pub(crate) responder: Responder,
}

pub(crate) struct PumpParams {
    pub(crate) session: SessionId,
    pub(crate) subscription: SubscriptionId,
    pub(crate) conn: Connection,
    /// Weak, so a pump draining its session at shutdown never keeps the
    /// host, and with it the session, up.
    pub(crate) host: Weak<dyn SessionApi>,
    pub(crate) cwd: PathBuf,
    pub(crate) home: Option<PathBuf>,
    /// Folded through the catch-up, which the pump does not tell again.
    pub(crate) view: SessionView,
    pub(crate) prompt: SharedPrompt,
    pub(crate) offer: SharedOffer,
    /// Where the session is served from until its stream ends.
    pub(crate) sessions: Sessions,
}

struct Pump {
    params: PumpParams,
    /// Each ask put to the client, until the host says it is resolved.
    /// Dropping one cancels its request.
    asks: HashMap<AskId, AbortOnDropHandle<()>>,
    /// Held while an ask is made ready, so they reach the client in the order
    /// they were made.
    asking: Arc<AsyncMutex<()>>,
}

/// How the client's answer to an ask reads.
enum Reading {
    Permission,
    Question { count: usize },
}

impl Reading {
    fn answer(self, result: Result<Value, RpcError>) -> AskAnswer {
        match self {
            Self::Permission => permissions::answer(result.ok()),
            Self::Question { count } => elicitation::answer(result.ok(), count),
        }
    }
}

pub(crate) fn spawn(params: PumpParams, events: EventStream) -> AbortOnDropHandle<()> {
    let pump = Pump {
        params,
        asks: HashMap::new(),
        asking: Arc::default(),
    };
    AbortOnDropHandle::new(tokio::spawn(pump.run(events)))
}

impl Pump {
    /// Ends after `SessionEnded`, or when the host ends the stream. Nobody
    /// tells of the session from then on, so it leaves the table. Starts
    /// with what the catch-up folded that the client still needs: the
    /// commands, which it drops for a session it does not know yet, and the
    /// asks waiting on it.
    async fn run(mut self, mut events: EventStream) {
        self.notify(commands::available_commands(
            self.params.view.commands.clone(),
        ));
        for pending in self.params.view.asks.clone() {
            self.forward(pending.id, pending.ask, pending.origin.as_ref());
        }
        while let Some(event) = events.next().await {
            if self.on_event(event).is_break() {
                break;
            }
        }
        let PumpParams {
            sessions,
            session,
            offer,
            ..
        } = &self.params;
        Session::leave(sessions, session, offer);
    }

    /// A subagent's content stays out of the client's transcript. Only its
    /// asks reach it, on the `task` call the client can see.
    fn on_event(&mut self, sequenced: Sequenced) -> ControlFlow<()> {
        let before = self.root_call(&sequenced);
        self.params.view.apply(&sequenced);
        let Sequenced { origin, event, .. } = sequenced;
        match event {
            SessionEvent::Ask { id, ask } => self.forward(id, ask, origin.as_ref()),
            SessionEvent::AskResolved { id, .. } => {
                self.asks.remove(&id);
            }
            SessionEvent::Commands { commands } => {
                self.notify(commands::available_commands(commands));
            }
            SessionEvent::SessionEnded { failure, .. } => {
                self.session_ended(failure.as_ref());
                return ControlFlow::Break(());
            }
            _ if origin.is_some() => {}
            SessionEvent::Notice { text } => self.notify(notice(&text)),
            SessionEvent::Models(list) => self.announce_models(list.models),
            SessionEvent::Config { config } => {
                lock(&self.params.offer).current = Some(config.model);
            }
            SessionEvent::RunEnded { run, outcome, .. } => self.run_ended(&run, &outcome),
            SessionEvent::ItemDropped { item, reason } => self.item_dropped(&item, &reason),
            // A moved call can end during one, and its end is told only once.
            _ if self.in_unasked_compaction()
                && !matches!(event, SessionEvent::ToolCall { .. }) => {}
            SessionEvent::MessageCommitted(committed) => {
                let root = &self.params.view.root;
                for update in translate::committed_images(&committed.message, root) {
                    self.notify(update);
                }
            }
            event => {
                if let Some(update) = self.update(event, before.as_ref()) {
                    self.notify(update);
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// The root call `sequenced` upserts as the client last heard of it,
    /// before the view takes the new state.
    fn root_call(&self, sequenced: &Sequenced) -> Option<ToolCall> {
        let SessionEvent::ToolCall { call } = &sequenced.event else {
            return None;
        };
        if sequenced.origin.is_some() {
            return None;
        }
        let state = self.params.view.root.calls.get(&call.id)?;
        Some(state.call.clone())
    }

    /// A compaction no prompt of this client's asked for, like a plugin's.
    /// Of its own, only its bill and its failure show.
    fn in_unasked_compaction(&self) -> bool {
        self.params.view.root.runs.last().is_some_and(|record| {
            record.ended.is_none()
                && record.by.is_none()
                && matches!(record.cause, RunCause::Compact { .. })
        })
    }

    fn update(&self, event: SessionEvent, before: Option<&ToolCall>) -> Option<SessionUpdate> {
        let PumpParams { cwd, home, .. } = &self.params;
        match event {
            SessionEvent::MessageChunk { kind, delta, .. } => match kind {
                ChunkKind::Text | ChunkKind::Progress => Some(translate::text_delta(&delta)),
                ChunkKind::Thinking => Some(translate::thinking_delta(&delta)),
            },
            SessionEvent::ToolCall { call } => {
                translate::tool_call(&call, before, cwd, home.as_deref())
            }
            SessionEvent::Usage {
                turn,
                totals,
                context_size,
                context_window,
                ..
            } => Some(translate::usage_update(
                &turn.usage,
                context_size,
                context_window,
                totals.cost,
            )),
            SessionEvent::Observation { text, .. } => Some(notice(&text)),
            // A `ToolBody` is a plugin's rendering of its call for the TUI,
            // which v1 never showed.
            _ => None,
        }
    }

    /// A failure that answers no prompt shows as a card, the only place it
    /// can.
    fn run_ended(&self, run: &RunId, outcome: &RunOutcome) {
        let answered = self
            .params
            .view
            .root
            .runs
            .iter()
            .rev()
            .find(|record| record.run == *run)
            .and_then(|record| {
                lock(&self.params.prompt).take_if(|prompt| runs_item(&record.cause, &prompt.item))
            });
        match (answered, outcome) {
            (Some(prompt), outcome) => prompt.responder.respond(prompt_answer(outcome)),
            (None, RunOutcome::Error(failure)) => self.notify(notice(&failure.message)),
            (None, _) => {}
        }
    }

    /// An item that never ran, like one a cancel dropped from the queue.
    fn item_dropped(&self, item: &QueueItemId, reason: &DropReason) {
        let Some(prompt) = lock(&self.params.prompt).take_if(|prompt| prompt.item == *item) else {
            return;
        };
        match reason {
            DropReason::Failed { message } => {
                refuse(&self.params.conn, &self.params.session, prompt, message);
            }
            _ => prompt.responder.respond(cancelled()),
        }
    }

    /// The end answers the prompt still waiting. A failure no prompt takes
    /// shows as a card.
    fn session_ended(&self, failure: Option<&Failure>) {
        let prompt = lock(&self.params.prompt).take();
        match (prompt, failure) {
            (Some(prompt), Some(failure)) => {
                let error = prompt_error(failure);
                prompt.responder.respond(Err(error));
            }
            (Some(prompt), None) => prompt.responder.respond(cancelled()),
            (None, Some(failure)) => self.notify(notice(&failure.message)),
            (None, None) => {}
        }
    }

    /// Only the kinds this client advertised are routed here.
    fn forward(&mut self, id: AskId, ask: Ask, origin: Option<&Origin>) {
        let (request, reading) = match ask {
            Ask::Permission(permission) => (
                self.permission_request(permission, origin),
                Reading::Permission,
            ),
            Ask::Question {
                questions,
                tool_call,
            } => {
                let form = elicitation::form_request(
                    &self.params.session.0,
                    tool_call.map(|call| call.0),
                    &questions,
                );
                let count = questions.len();
                (
                    ready(AgentRequest::CreateElicitationRequest(form)).boxed(),
                    Reading::Question { count },
                )
            }
            other => {
                warn!(ask = %id, ?other, "an ask of a kind this client never advertised");
                return;
            }
        };
        let asking = put_ask(
            Arc::clone(&self.asking),
            request,
            self.params.conn.clone(),
            reading,
            Weak::clone(&self.params.host),
            self.params.subscription.clone(),
            id.clone(),
        );
        // Polled here once, so it has its turn before the next ask comes.
        let mut asking = Box::pin(unconstrained(asking));
        if asking.as_mut().now_or_never().is_none() {
            let asking = AbortOnDropHandle::new(tokio::spawn(asking));
            self.asks.insert(id, asking);
        }
    }

    /// A child's own tool call never reached the client, so its permission
    /// rides on the `task` call the client can see, titled with the
    /// subagent's name, and carries nothing of the child's call.
    fn permission_request(
        &self,
        ask: Box<PermissionAsk>,
        origin: Option<&Origin>,
    ) -> BoxFuture<'static, AgentRequest> {
        let PumpParams {
            session,
            cwd,
            home,
            view,
            ..
        } = &self.params;
        let (session, cwd, home) = (session.clone(), cwd.clone(), home.clone());
        let scope = permissions::scope(&ask);
        let of_child = origin.map(|origin| {
            let name = view
                .subagents
                .get(&origin.child)
                .map_or("", |subagent| subagent.name.as_str());
            ToolCallUpdate::new(
                ToolCallId::from(origin.parent_tool_call.0.clone()),
                ToolCallUpdateFields::new().title(format!("{name}: {scope}")),
            )
        });
        Box::pin(async move {
            let update = match of_child {
                Some(update) => update,
                None => translate::permission_update(&ask, scope, &cwd, home.as_deref()).await,
            };
            let options = permissions::permission_options(&ask.project_answers);
            let request = RequestPermissionRequest::new(session, update, options);
            AgentRequest::RequestPermissionRequest(request)
        })
    }

    /// Holds the offer until the client is told, so the answer to a switch
    /// meanwhile comes after.
    fn announce_models(&self, models: Vec<ModelInfo>) {
        let mut offer = lock(&self.params.offer);
        // Only how the look for them goes is new.
        if models == offer.models {
            return;
        }
        offer.models = models;
        let options = offer.options();
        if !options.is_empty() {
            self.notify(SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
                options,
            )));
        }
    }

    fn notify(&self, update: SessionUpdate) {
        session_update(&self.params.conn, &self.params.session, update);
    }
}

/// Puts an ask to the client in its `turn`, and its answer, however it reads,
/// to the host as `subscription`'s. Dropping this withdraws the request with
/// `$/cancel_request`. A client that went away answered nothing: leaving
/// only detaches (decision 4), so the ask waits for another client or for
/// `unattended_asks` (decision 7), never denied for it.
async fn put_ask(
    turn: Arc<AsyncMutex<()>>,
    request: BoxFuture<'static, AgentRequest>,
    conn: Connection,
    reading: Reading,
    host: Weak<dyn SessionApi>,
    subscription: SubscriptionId,
    ask: AskId,
) {
    let turn = turn.lock_owned().await;
    let request = request.await;
    let Ok(params) = serde_json::to_value(&request) else {
        return;
    };
    let response = conn.request(request.method(), params);
    drop(turn);
    let response = response.await;
    if response.is_err() && conn.is_closed() {
        return;
    }
    let Some(host) = host.upgrade() else {
        return;
    };
    let command = Command::Answer {
        ask,
        answer: reading.answer(response),
    };
    if let Err(e) = host.send(&subscription, command_key(), command).await {
        debug!(error = %e, "the host took no answer");
    }
}

pub(crate) fn session_update(conn: &Connection, session: &SessionId, update: SessionUpdate) {
    if let Ok(params) = serde_json::to_value(SessionNotification::new(session.clone(), update)) {
        conn.notify(SESSION_UPDATE, params);
    }
}

/// A prompt the host could not run as typed, like a slash command missing
/// an argument: the client reads why, and the prompt ends like a turn that
/// added nothing.
pub(crate) fn refuse(conn: &Connection, session: &SessionId, prompt: PendingPrompt, why: &str) {
    session_update(conn, session, translate::text_delta(why));
    prompt
        .responder
        .respond(encode(PromptResponse::new(StopReason::EndTurn)));
}

pub(crate) fn cancelled() -> Result<Value, RpcError> {
    encode(PromptResponse::new(StopReason::Cancelled))
}

/// Keys are never reused, so a resend can only be a retry of this command.
pub(crate) fn command_key() -> CommandKey {
    CommandKey(MakiId::generate().to_string())
}

/// Runs `send` up to its first wait, where its command has its place among the
/// others, and lets it end apart. For a command whose ack waits for a plugin or a
/// disk, like a move to the background: a cancel sent after it must not.
pub(crate) async fn send_apart(send: impl Future<Output = ()> + Send + 'static) {
    // Or a busy task could have it wait before it took its place.
    let mut send = Box::pin(unconstrained(send));
    if poll!(&mut send).is_pending() {
        tokio::spawn(send);
    }
}

pub(crate) fn encode(value: impl Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| RpcError::internal(e.to_string()))
}

pub(crate) fn rpc_error(error: AcpError) -> RpcError {
    RpcError {
        code: error.code.into(),
        message: error.message,
        data: error.data,
    }
}

/// Clients show `message`, not `data`, so a failure other than auth puts
/// its own message there.
fn prompt_error(failure: &Failure) -> RpcError {
    let error = match failure.kind {
        FailureKind::Auth => AcpError::auth_required(),
        FailureKind::Other => {
            let mut error = AcpError::internal_error();
            error.message.clone_from(&failure.message);
            error
        }
    };
    rpc_error(error.data(Value::String(failure.message.clone())))
}

fn prompt_answer(outcome: &RunOutcome) -> Result<Value, RpcError> {
    let reason = match outcome {
        RunOutcome::Done { reason, .. } => translate::stop_reason(reason),
        RunOutcome::Error(failure) => return Err(prompt_error(failure)),
    };
    encode(PromptResponse::new(reason))
}

/// Whether a run of `cause` took `item`.
fn runs_item(cause: &RunCause, item: &QueueItemId) -> bool {
    match cause {
        RunCause::Prompt { items } => items.contains(item),
        RunCause::Compact { item: compacted } => compacted == item,
        RunCause::Wake => false,
    }
}

fn notice(line: &str) -> SessionUpdate {
    translate::notice(&MakiId::generate().to_string(), line)
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use maki_protocol::{
        AskResolver, CommittedMessage, DoneReason, EndReason, MessageId, ProjectAnswers, Seq,
        SessionTotals, ToolCallId as HostToolCallId, ToolStatus, UiEvent,
    };
    use maki_providers::{ContentBlock, ImageMediaType, ImageSource, Message};
    use maki_server::LocalHost;
    use serde_json::json;
    use test_case::test_case;
    use tokio::io::{duplex, split};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio::task::consume_budget;

    use super::*;
    use crate::connection::{Handler, Notification, Request, ResponseFuture};
    use crate::testing::PIPE_CAPACITY;

    const PEER: &str = "peer";
    const PROMPT_METHOD: &str = "session/prompt";
    const SESSION: &str = "s-1";
    const SUBSCRIPTION: &str = "sub-1";
    const OURS: &str = "q-ours";
    const PLUGIN_ITEM: &str = "q-plugin";
    const WAKE_RUN: &str = "r-wake";
    const OUR_RUN: &str = "r-ours";
    const FAILURE: &str = "provider down";
    const STOP_REASON: &str = "/stopReason";
    const STILL_WAITING: &str = "a run that did not take the item leaves its prompt waiting";
    const OTHER_DROPPED: &str = "another item's drop leaves the prompt waiting";
    const END_TURN: &str = "end_turn";
    const CANCELLED: &str = "cancelled";
    const CALL: &str = "toolu_moved";
    const TOOL: &str = "bash";
    const COMPACT_RUN: &str = "r-compact";
    const COMPACT_SUMMARY: &str = "the summary so far";
    const CALL_POINTER: &str = "/update/toolCallId";
    const STATUS_POINTER: &str = "/update/status";
    const IMAGE_POINTER: &str = "/update/content/0/content/data";
    const IMAGE_DATA: &str = "aGVsbG8=";
    const RESULT_MESSAGE: &str = "m-result";
    const WRITE_TOOL: &str = "write";
    const WRITE_CALL: &str = "toolu_write";
    const ASKED_POINTER: &str = "/toolCall/toolCallId";

    struct Capture(UnboundedSender<Request>);

    impl Handler for Capture {
        fn request(&self, request: Request) -> Option<Request> {
            let _ = self.0.send(request);
            None
        }
    }

    struct Hearing {
        heard: UnboundedSender<Notification>,
        asked: UnboundedSender<Request>,
    }

    impl Handler for Hearing {
        fn request(&self, request: Request) -> Option<Request> {
            let _ = self.asked.send(request);
            None
        }

        fn notification(&self, notification: Notification) {
            let _ = self.heard.send(notification);
        }
    }

    /// A pump holding a real `session/prompt` of a client on the other end of
    /// a pipe, and that client's wait for the answer.
    async fn prompted() -> (Pump, ResponseWait) {
        let (agent_io, client_io) = duplex(PIPE_CAPACITY);
        let (agent_read, agent_write) = split(agent_io);
        let (client_read, client_write) = split(client_io);
        let (requests_tx, mut requests) = unbounded_channel();
        let agent = Connection::new(PEER, agent_read, agent_write, |_| Capture(requests_tx));
        let (heard_tx, heard) = unbounded_channel();
        let (asked_tx, asked) = unbounded_channel();
        let client = Connection::new(PEER, client_read, client_write, |_| Hearing {
            heard: heard_tx,
            asked: asked_tx,
        });
        let answer = client.request(PROMPT_METHOD, Value::Null);
        let request = requests.recv().await.unwrap();
        let host: Weak<dyn SessionApi> = Weak::<LocalHost>::new();
        let prompt = PendingPrompt {
            item: QueueItemId(OURS.into()),
            responder: request.responder,
        };
        let pump = Pump {
            params: PumpParams {
                session: SessionId::from(SESSION),
                subscription: SubscriptionId(SUBSCRIPTION.into()),
                conn: agent,
                host,
                cwd: PathBuf::new(),
                home: None,
                view: SessionView::default(),
                prompt: Arc::new(Mutex::new(Some(prompt))),
                offer: Arc::new(Mutex::new(Offer::new(&SessionView::default()))),
                sessions: Sessions::default(),
            },
            asks: HashMap::new(),
            asking: Arc::default(),
        };
        (
            pump,
            ResponseWait {
                answer,
                heard,
                asked,
                _client: client,
            },
        )
    }

    struct ResponseWait {
        answer: ResponseFuture,
        /// What the client was notified of.
        heard: UnboundedReceiver<Notification>,
        /// What the client was asked for.
        asked: UnboundedReceiver<Request>,
        _client: Connection,
    }

    fn at(event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(0),
            origin: None,
            by: None,
            event,
        }
    }

    fn run(pump: &mut Pump, id: &str, cause: RunCause, outcome: RunOutcome) {
        let run = RunId(id.into());
        let started = SessionEvent::RunStarted {
            run: run.clone(),
            cause,
        };
        let ended = SessionEvent::RunEnded {
            run,
            outcome,
            spent: SessionTotals::default(),
        };
        for event in [started, ended] {
            assert!(pump.on_event(at(event)).is_continue());
        }
    }

    fn done() -> RunOutcome {
        RunOutcome::Done {
            reason: DoneReason::EndTurn,
            num_turns: 1,
        }
    }

    fn ours() -> RunCause {
        RunCause::Prompt {
            items: vec![QueueItemId(OURS.into())],
        }
    }

    fn waiting(pump: &Pump) -> bool {
        lock(&pump.params.prompt).is_some()
    }

    #[test_case(RunCause::Wake ; "background_wake")]
    #[test_case(RunCause::Compact { item: QueueItemId(PLUGIN_ITEM.into()) } ; "plugin_compaction")]
    #[test_case(RunCause::Prompt { items: Vec::new() } ; "run_of_no_item")]
    #[tokio::test]
    async fn only_the_run_that_took_the_item_answers_the_prompt(other: RunCause) {
        let (mut pump, wait) = prompted().await;

        run(&mut pump, WAKE_RUN, other, done());
        assert!(waiting(&pump), "{STILL_WAITING}");
        run(&mut pump, OUR_RUN, ours(), done());

        assert!(!waiting(&pump));
        let answer = wait.answer.await.unwrap();
        assert_eq!(answer.pointer(STOP_REASON), Some(&json!(END_TURN)));
    }

    fn moved_call(status: ToolStatus, backgrounded: bool) -> SessionEvent {
        SessionEvent::ToolCall {
            call: ToolCall {
                id: HostToolCallId(CALL.into()),
                tool: TOOL.into(),
                status,
                summary: None,
                raw_input: None,
                annotation: None,
                allowed_by: None,
                written_path: None,
                backgrounded,
                parts: Vec::new(),
                output: None,
                header: None,
                duration_ms: None,
                moved_at: None,
                ended_at: None,
            },
        }
    }

    /// A call's end is told once, so a client that missed it would show the
    /// receipt for good. What the compaction streams stays hidden.
    #[tokio::test]
    async fn a_moved_call_ends_through_a_plugins_compaction() {
        let (mut pump, mut wait) = prompted().await;
        let compacting = SessionEvent::RunStarted {
            run: RunId(COMPACT_RUN.into()),
            cause: RunCause::Compact {
                item: QueueItemId(PLUGIN_ITEM.into()),
            },
        };
        let summary = SessionEvent::MessageChunk {
            message: MessageId(COMPACT_RUN.into()),
            kind: ChunkKind::Text,
            delta: COMPACT_SUMMARY.into(),
        };
        for event in [
            moved_call(ToolStatus::Done, true),
            compacting,
            summary,
            moved_call(ToolStatus::Error, false),
        ] {
            assert!(pump.on_event(at(event)).is_continue());
        }

        for status in ["completed", "failed"] {
            let Notification { params, .. } = wait.heard.recv().await.unwrap();
            assert_eq!(params.pointer(CALL_POINTER), Some(&json!(CALL)));
            assert_eq!(params.pointer(STATUS_POINTER), Some(&json!(status)));
        }
    }

    /// An editor draws no window, and its own notes are no place for a plugin's.
    #[tokio::test]
    async fn what_plugins_show_never_reaches_the_client() {
        let (mut pump, mut wait) = prompted().await;
        let flash = SessionEvent::Ui(UiEvent::Flash {
            to: None,
            text: COMPACT_SUMMARY.into(),
        });
        for event in [flash, moved_call(ToolStatus::Done, false)] {
            assert!(pump.on_event(at(event)).is_continue());
        }

        let Notification { params, .. } = wait.heard.recv().await.unwrap();
        assert_eq!(params.pointer(CALL_POINTER), Some(&json!(CALL)));
    }

    #[tokio::test]
    async fn a_tools_image_reaches_its_call_live() {
        let (mut pump, mut wait) = prompted().await;
        let committed = CommittedMessage {
            id: MessageId(RESULT_MESSAGE.into()),
            message: Message {
                content: vec![
                    ContentBlock::tool_result(CALL, "", false),
                    ContentBlock::Image {
                        source: ImageSource::new(ImageMediaType::Png, IMAGE_DATA.into()),
                        tool_use_id: Some(CALL.into()),
                    },
                ]
                .into(),
                ..Message::default()
            }
            .into(),
        };
        for event in [
            moved_call(ToolStatus::Done, false),
            SessionEvent::MessageCommitted(committed),
        ] {
            assert!(pump.on_event(at(event)).is_continue());
        }

        for image in [None, Some(&json!(IMAGE_DATA))] {
            let Notification { params, .. } = wait.heard.recv().await.unwrap();
            assert_eq!(params.pointer(CALL_POINTER), Some(&json!(CALL)));
            assert_eq!(params.pointer(IMAGE_POINTER), image);
        }
    }

    fn asks(call: &str, tool: &str) -> SessionEvent {
        SessionEvent::Ask {
            id: AskId(call.into()),
            ask: Ask::Permission(Box::new(PermissionAsk {
                tool_call: HostToolCallId(call.into()),
                tool: tool.into(),
                raw_input: json!({ "path": call, "content": COMPACT_SUMMARY }),
                scopes: Vec::new(),
                reason: None,
                project_answers: ProjectAnswers::Saved,
            })),
        }
    }

    /// The first one is about a file, which is read before the client is asked. The
    /// second needs none and waits for it, unless the first was settled meanwhile.
    #[test_case(false, &[WRITE_CALL, CALL] ; "as_they_were_made")]
    #[test_case(true, &[CALL] ; "without_one_that_was_settled")]
    #[tokio::test]
    async fn asks_reach_the_client_in_order(is_settled: bool, expected: &[&str]) {
        let (mut pump, mut wait) = prompted().await;
        let settled = SessionEvent::AskResolved {
            id: AskId(WRITE_CALL.into()),
            resolver: AskResolver::Withdrawn,
        };
        let asked = [asks(WRITE_CALL, WRITE_TOOL), asks(CALL, TOOL)];
        for event in asked.into_iter().chain(is_settled.then_some(settled)) {
            assert!(pump.on_event(at(event)).is_continue());
        }

        for call in expected {
            let Request { params, .. } = wait.asked.recv().await.unwrap();
            assert_eq!(params.pointer(ASKED_POINTER), Some(&json!(call)));
        }
    }

    #[tokio::test]
    async fn a_failed_run_answers_its_prompt_with_the_failure() {
        let (mut pump, wait) = prompted().await;
        let failed = RunOutcome::Error(Failure {
            message: FAILURE.into(),
            kind: FailureKind::Other,
        });

        run(&mut pump, OUR_RUN, ours(), failed);

        let error = wait.answer.await.unwrap_err();
        assert_eq!(error.message, FAILURE);
    }

    #[tokio::test]
    async fn a_session_that_ends_cancels_its_prompt() {
        let (mut pump, wait) = prompted().await;
        let ended = SessionEvent::SessionEnded {
            reason: EndReason::Closed,
            failure: None,
            totals: SessionTotals::default(),
        };

        assert!(pump.on_event(at(ended)).is_break());

        let answer = wait.answer.await.unwrap();
        assert_eq!(answer.pointer(STOP_REASON), Some(&json!(CANCELLED)));
    }

    /// Tokio lets a task that did a lot at once wait, which is no turn.
    #[tokio::test]
    async fn a_send_set_apart_takes_its_place_at_once() {
        while poll!(pin!(consume_budget())).is_ready() {}
        let line = Arc::new(AsyncMutex::new(()));
        let (sent, mut sends) = unbounded_channel();
        send_apart(async move {
            let _in_order = line.lock().await;
            let _ = sent.send(());
        })
        .await;
        assert_eq!(sends.try_recv(), Ok(()));
    }

    #[test_case(DropReason::Cancelled, CANCELLED ; "cancelled")]
    #[test_case(DropReason::SessionEnded, CANCELLED ; "session_ended")]
    #[test_case(DropReason::Failed { message: FAILURE.into() }, END_TURN ; "failed")]
    #[tokio::test]
    async fn a_dropped_item_answers_its_prompt(reason: DropReason, stop_reason: &str) {
        let (mut pump, wait) = prompted().await;
        let dropped = |item: &str| SessionEvent::ItemDropped {
            item: QueueItemId(item.into()),
            reason: reason.clone(),
        };

        assert!(pump.on_event(at(dropped(PLUGIN_ITEM))).is_continue());
        assert!(waiting(&pump), "{OTHER_DROPPED}");
        assert!(pump.on_event(at(dropped(OURS))).is_continue());

        let answer = wait.answer.await.unwrap();
        assert_eq!(answer.pointer(STOP_REASON), Some(&json!(stop_reason)));
    }
}
