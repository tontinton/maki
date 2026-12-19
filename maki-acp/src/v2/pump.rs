//! One session's events told to a v2 client: each folded into the
//! session's view and encoded by the [`codec`](super::codec), the asks put
//! to the client, and the prompts it holds answered once inserted.

use std::collections::{HashMap, HashSet};
use std::mem;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use agent_client_protocol_schema::v2::{
    CLIENT_METHOD_NAMES, CompleteElicitationNotification, ElicitationSessionScope, PromptResponse,
    RequestPermissionRequest, RequestPermissionSubject, SessionUpdate, StateUpdate,
    ToolCallPermissionSubject, UnknownStateUpdate, UpdateSessionNotification,
};
use futures::{FutureExt, StreamExt};
use maki_protocol::{
    ApiError, Ask, AskId, Attendance, DropReason, EventStream, LogEpoch, MessageId, Origin,
    PermissionAsk, PromptInput, QueueItemId, ResumePoint, RunCause, RunOutcome, RunRecord, Seq,
    Sequenced, SessionApi, SessionEvent, SessionId, SessionView, SubscribeRequest, Subscriber,
    SubscriptionId,
};
use maki_providers::Role;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::unconstrained;
use tokio::time::sleep;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::connection::{Connection, Responder, RpcError, lock};
use crate::front::{api_error, invalid_params};
use crate::pump::{Reading, encode, prompt_error, put_ask, runs_item};
use crate::v2::codec::{Abilities, Encoder, Wire};
use crate::v2::translate;
use crate::{elicitation, permissions};

const SESSION_UPDATE: &str = CLIENT_METHOD_NAMES.session_update;
const REQUEST_PERMISSION: &str = CLIENT_METHOD_NAMES.session_request_permission;
const ELICITATION_CREATE: &str = CLIENT_METHOD_NAMES.elicitation_create;
const ELICITATION_COMPLETE: &str = CLIENT_METHOD_NAMES.elicitation_complete;
/// How often a lost stream is asked back, the first retry after
/// [`RESUBSCRIBE_DELAY`] and each later one after twice the wait before it.
const RESUBSCRIBE_ATTEMPTS: u32 = 4;
const RESUBSCRIBE_DELAY: Duration = Duration::from_millis(100);

pub(super) type Shared = Arc<Mutex<State>>;

/// A session as this connection serves it: the fold its pump keeps, and
/// the prompts the client is waiting on.
#[derive(Default)]
pub(super) struct State {
    pub(super) view: SessionView,
    /// The subscription the session is served through. `None` while a
    /// resume takes it over, and once the client is gone, so a pump whose
    /// stream ends then lets the session go.
    pub(super) live: Option<SubscriptionId>,
    pub(super) abilities: Abilities,
    /// Sent and not inserted yet, by item. Every request with the item's
    /// key waits on the insertion.
    held: HashMap<QueueItemId, HeldPrompt>,
    /// Held items the host acked as queued, for the pump to check once it
    /// read what its stream holds: the host sends what a command did
    /// before it acks it (decision 15), so the view then tells whether a
    /// resent key's prompt still waits, ran, or left the queue unheard of.
    acked: Vec<QueueItemId>,
    /// Wakes the pump to check [`State::acked`].
    pub(super) ack_check: Arc<Notify>,
    /// What `_sh.maki/attend` set, which every later subscribe sends, so a
    /// rebind never reverts it.
    pub(super) attendance: Option<Attendance>,
    /// Items this connection heard queued whose run has not started, nor
    /// were they dropped. One the agent was handed is in no queue and no
    /// run until its run starts, so only this tells it from one that left
    /// unheard.
    heard: HashSet<QueueItemId>,
    /// Asks a paste of this client is answering, until the host resolves
    /// them. An answer of the client's own otherwise turned its sign-in
    /// page down, which then needs no closing.
    pub(super) pasting: HashSet<AskId>,
}

struct HeldPrompt {
    input: PromptInput,
    waiting: Vec<Responder>,
    /// The host queued it, so it is the host's to withdraw.
    queued: bool,
    /// A request for it was cancelled before the host queued it.
    withdrawn: bool,
}

/// What a prompt request finds of its key.
pub(super) enum Prompted {
    /// Inserted already, and answered so.
    Answered,
    /// Held already, so the request waits with the others.
    Waiting,
    /// Held now, to be sent through this subscription.
    Send(SubscriptionId),
    /// The session is no longer served, so the request is the caller's to
    /// answer.
    Gone(Responder),
}

impl State {
    /// What the session subscribes as: the client's, with the attendance
    /// it set since.
    pub(super) fn subscriber(&self, client: &Subscriber) -> Subscriber {
        Subscriber {
            attendance: self
                .attendance
                .clone()
                .unwrap_or_else(|| client.attendance.clone()),
            ..client.clone()
        }
    }

    /// Holds the request for `item` until its prompt is inserted, unless
    /// that already happened.
    pub(super) fn prompt(
        &mut self,
        item: &QueueItemId,
        input: PromptInput,
        responder: Responder,
    ) -> Prompted {
        if let Some(message) = self.inserted(item) {
            responder.respond(answer(&message));
            return Prompted::Answered;
        }
        if let Some(held) = self.held.get_mut(item) {
            held.waiting.push(responder);
            return Prompted::Waiting;
        }
        let Some(subscription) = self.live.clone() else {
            return Prompted::Gone(responder);
        };
        let held = HeldPrompt {
            input,
            waiting: vec![responder],
            queued: false,
            withdrawn: false,
        };
        self.held.insert(item.clone(), held);
        Prompted::Send(subscription)
    }

    /// The prompt's user message, which a prompt sent under `item` is
    /// named by.
    fn inserted(&self, item: &QueueItemId) -> Option<MessageId> {
        self.view
            .root
            .transcript
            .iter()
            .find(|committed| committed.id.0 == item.0 && committed.message.role == Role::User)
            .map(|committed| committed.id.clone())
    }

    /// The latest run that took `item`.
    fn run_of(&self, item: &QueueItemId) -> Option<&RunRecord> {
        self.view
            .root
            .runs
            .iter()
            .rev()
            .find(|record| runs_item(&record.cause, item))
    }

    fn in_queue(&self, item: &QueueItemId) -> bool {
        self.view.queue.iter().any(|queued| queued.id == *item)
    }

    /// Answers every request of a prompt the history now holds as `message`.
    fn insert(&mut self, item: &QueueItemId, message: &MessageId) {
        let Some(held) = self.held.remove(item) else {
            return;
        };
        for responder in held.waiting {
            responder.respond(answer(message));
        }
    }

    /// A prompt inserted with no message in the history, like a compaction
    /// or a command the host ran, is named by its item, and the client is
    /// told it as a user message all the same.
    pub(super) fn insert_live(&mut self, item: &QueueItemId) -> Option<SessionUpdate> {
        let message = MessageId(item.0.clone());
        let update = translate::user_message(&message, &self.held.get(item)?.input);
        self.insert(item, &message);
        Some(update)
    }

    /// Fails every request of a prompt that never went in.
    pub(super) fn refuse(&mut self, item: &QueueItemId, error: &RpcError) {
        let Some(held) = self.held.remove(item) else {
            return;
        };
        for responder in held.waiting {
            responder.respond(Err(error.clone()));
        }
    }

    /// Fails every request still waiting: the session ended before
    /// inserting them (v2 "Prompts during active work"), or this client
    /// can no longer hear it.
    pub(super) fn fail_held(&mut self, error: &RpcError) {
        self.acked.clear();
        for (_, held) in self.held.drain() {
            for responder in held.waiting {
                responder.respond(Err(error.clone()));
            }
        }
    }

    /// The host queued `item`, for the pump to settle. `true` when a
    /// request for it was cancelled first, so it is to be withdrawn now.
    pub(super) fn queued(&mut self, item: &QueueItemId) -> bool {
        self.acked.push(item.clone());
        self.ack_check.notify_one();
        self.held.get_mut(item).is_some_and(|held| {
            held.queued = true;
            held.withdrawn
        })
    }

    /// A `$/cancel_request` for `item`. Until the host queued it, it is only
    /// marked, and withdrawn once queued. Returns the subscription to
    /// withdraw it through now. The host removes it only while it is still
    /// queued, so one the agent has goes in as usual.
    pub(super) fn withdraw(&mut self, item: &QueueItemId) -> Option<SubscriptionId> {
        let held = self.held.get_mut(item)?;
        if !held.queued {
            held.withdrawn = true;
            return None;
        }
        self.live.clone()
    }

    /// Settles each acked item its events never will: inserted or run
    /// before this client asked again, or dropped before it heard. One
    /// still queued, or whose run is still on, is settled by its events.
    fn settle_acked(&mut self) {
        for item in mem::take(&mut self.acked) {
            let waiting = self.heard.contains(&item) || self.in_queue(&item);
            if !self.held.contains_key(&item) || waiting {
                continue;
            }
            if let Some(message) = self.inserted(&item) {
                self.insert(&item, &message);
                continue;
            }
            let Some(record) = self.run_of(&item) else {
                self.refuse(&item, &RpcError::cancelled());
                continue;
            };
            let Some(end) = &record.ended else {
                continue;
            };
            match run_error(&end.outcome) {
                Some(error) => self.refuse(&item, &error),
                None => self.insert(&item, &MessageId(item.0.clone())),
            }
        }
    }

    /// What a root event does to the prompts held here. Returns the user
    /// messages of those inserted live.
    fn settle(&mut self, event: &SessionEvent) -> Vec<SessionUpdate> {
        match event {
            SessionEvent::Queue { items } => {
                self.heard
                    .extend(items.iter().map(|queued| queued.id.clone()));
                Vec::new()
            }
            SessionEvent::RunStarted {
                cause: RunCause::Prompt { items },
                ..
            } => {
                for item in items {
                    self.heard.remove(item);
                }
                Vec::new()
            }
            SessionEvent::RunStarted {
                cause: RunCause::Compact { item },
                ..
            } => {
                self.heard.remove(item);
                self.insert_live(item).into_iter().collect()
            }
            // It joined the run in flight, which names it from here on.
            SessionEvent::Steered {
                item: Some(item), ..
            } => {
                self.heard.remove(item);
                Vec::new()
            }
            SessionEvent::MessageCommitted(committed)
                if matches!(committed.message.role, Role::User)
                    && !committed.message.is_from_host() =>
            {
                self.insert(&QueueItemId(committed.id.0.clone()), &committed.id);
                Vec::new()
            }
            // The items a run took commit one message, so the others go in
            // as it ends.
            SessionEvent::RunEnded { run, outcome, .. } => {
                let record = self
                    .view
                    .root
                    .runs
                    .iter()
                    .rev()
                    .find(|record| record.run == *run);
                let items = match record.map(|record| &record.cause) {
                    Some(RunCause::Prompt { items }) => items.clone(),
                    _ => Vec::new(),
                };
                let failure = run_error(outcome);
                let mut inserted = Vec::new();
                for item in &items {
                    match &failure {
                        Some(error) => self.refuse(item, error),
                        None => inserted.extend(self.insert_live(item)),
                    }
                }
                inserted
            }
            SessionEvent::ItemDropped { item, reason } => {
                let error = match reason {
                    DropReason::Failed { message } => invalid_params(message),
                    _ => RpcError::cancelled(),
                };
                self.heard.remove(item);
                self.refuse(item, &error);
                Vec::new()
            }
            SessionEvent::SessionEnded { .. } => {
                self.heard.clear();
                self.fail_held(&RpcError::cancelled());
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

/// A prompt is answered with its user message's id, which is its key.
fn answer(message: &MessageId) -> Result<Value, RpcError> {
    encode(PromptResponse::new(message.0.clone()))
}

/// What the prompts of a run that ended this way fail with, if they do.
fn run_error(outcome: &RunOutcome) -> Option<RpcError> {
    match outcome {
        RunOutcome::Error(failure) => Some(prompt_error(failure)),
        _ => None,
    }
}

pub(super) struct PumpParams {
    /// The root session, by the id the client names it with.
    pub(super) session: SessionId,
    pub(super) subscription: SubscriptionId,
    pub(super) epoch: LogEpoch,
    /// The last event's, where a reconnect resumes.
    pub(super) seq: Seq,
    /// What a reconnect subscribes as.
    pub(super) subscriber: Subscriber,
    pub(super) conn: Connection,
    /// Weak, so a pump draining its session at shutdown never keeps the
    /// host, and with it the session, up.
    pub(super) host: Weak<dyn SessionApi>,
    pub(super) encoder: Encoder,
    pub(super) state: Shared,
}

struct Pump {
    params: PumpParams,
    /// Each ask put to the client, until the host says it is resolved.
    /// Dropping one withdraws its request.
    asks: HashMap<AskId, AbortOnDropHandle<()>>,
    /// The sign-in pages among them, each closed with `elicitation/complete`
    /// once its ask is resolved.
    pages: HashSet<AskId>,
}

pub(super) fn spawn(params: PumpParams, events: EventStream) -> AbortOnDropHandle<()> {
    let pump = Pump {
        params,
        asks: HashMap::new(),
        pages: HashSet::new(),
    };
    AbortOnDropHandle::new(tokio::spawn(pump.run(events)))
}

impl Pump {
    /// Starts with the asks waiting on the client, which no replay carries,
    /// and the prompts acked while no pump read the stream. Ends after
    /// `SessionEnded`, or once the stream ends for good.
    async fn run(mut self, mut events: EventStream) {
        let (pending, ack_check) = {
            let state = lock(&self.params.state);
            (state.view.asks.clone(), Arc::clone(&state.ack_check))
        };
        for pending in pending {
            self.forward(pending.id, &pending.ask, pending.origin.as_ref());
        }
        ack_check.notify_one();
        loop {
            let next = tokio::select! {
                biased;
                next = events.next() => next,
                () = ack_check.notified() => match self.read_ready(&mut events) {
                    ControlFlow::Break(()) => return,
                    ControlFlow::Continue(true) => {
                        lock(&self.params.state).settle_acked();
                        continue;
                    }
                    ControlFlow::Continue(false) => None,
                },
            };
            let Some(event) = next else {
                let Some(resumed) = self.reconnect().await else {
                    return;
                };
                events = resumed;
                ack_check.notify_one();
                continue;
            };
            if self.on_event(event).is_break() {
                return;
            }
        }
    }

    /// Folds every event the stream already holds, so an ack's events,
    /// which the host puts on it before the ack (decision 15), are folded
    /// before the ack is settled. `Continue(false)` once the stream ended.
    fn read_ready(&mut self, events: &mut EventStream) -> ControlFlow<(), bool> {
        // Unconstrained, since once the task spent tokio's coop budget a
        // stream holding events reads as pending, and the biased select
        // alone would then settle the ack before them.
        while let Some(next) = unconstrained(events.next()).now_or_never() {
            let Some(event) = next else {
                return ControlFlow::Continue(false);
            };
            self.on_event(event)?;
        }
        ControlFlow::Continue(true)
    }

    fn on_event(&mut self, sequenced: Sequenced) -> ControlFlow<()> {
        self.params.seq = sequenced.seq;
        let (wire, inserted, pasted) = {
            let mut state = lock(&self.params.state);
            state.view.apply(&sequenced);
            let wire = match sequenced.event {
                // Only a reconnect's catch-up ends so here. v2 replays only
                // for a resume, so the client hears the state as it is now.
                SessionEvent::ReplayComplete => self.params.encoder.current_state(&state.view),
                _ => self.params.encoder.encode(&state.view, &sequenced),
            };
            let inserted = match sequenced.origin {
                None => state.settle(&sequenced.event),
                Some(_) => Vec::new(),
            };
            let pasted = match &sequenced.event {
                SessionEvent::AskResolved { id, .. } => state.pasting.remove(id),
                _ => false,
            };
            (wire, inserted, pasted)
        };
        if let SessionEvent::AskResolved { id, .. } = &sequenced.event {
            self.asks.remove(id);
            let declined = sequenced.by.as_ref() == Some(&self.params.subscription) && !pasted;
            if self.pages.remove(id) && !declined {
                self.close_page(id);
            }
        }
        for wire in wire {
            match wire {
                Wire::Update(update) => send(&self.params.conn, &update),
                Wire::Ask { id, ask, origin } => self.forward(id, &ask, origin.as_ref()),
                // The resolved event already dropped its request, which
                // withdraws it.
                Wire::CancelAsk(_) => {}
            }
        }
        for update in inserted {
            notify(&self.params.conn, &self.params.session, update);
        }
        match sequenced.event {
            SessionEvent::SessionEnded { .. } => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    }

    /// The host ended the stream with the session still on: it dropped this
    /// subscriber for falling behind, or lost track of it. The client hears
    /// the state is unknown until the subscription is back where it left
    /// off, whose catch-up ends in the state as it is then. A host that
    /// will not take it back after a few tries loses the client the
    /// session.
    async fn reconnect(&mut self) -> Option<EventStream> {
        if !self.serves() {
            return None;
        }
        let host = self.params.host.upgrade()?;
        let unknown = SessionUpdate::StateUpdate(StateUpdate::Unknown(UnknownStateUpdate::new()));
        notify(&self.params.conn, &self.params.session, unknown);
        let mut delay = RESUBSCRIBE_DELAY;
        let mut attempt = 1;
        let subscription = loop {
            match host.subscribe(self.resume_request()).await {
                Ok(subscription) => break subscription,
                Err(e) if attempt < RESUBSCRIBE_ATTEMPTS && may_come_back(&e) && self.serves() => {
                    debug!(session_id = %self.params.session, attempt, error = %e, "resubscribing");
                    sleep(delay).await;
                    delay *= 2;
                    attempt += 1;
                }
                Err(e) => {
                    warn!(
                        session_id = %self.params.session,
                        attempts = attempt,
                        error = %e,
                        "lost the session's events"
                    );
                    self.lose(host.as_ref(), &e).await;
                    return None;
                }
            }
        };
        {
            let mut state = lock(&self.params.state);
            if state.live.as_ref() != Some(&self.params.subscription) {
                return None;
            }
            state.live = Some(subscription.id.clone());
            // Another epoch restates the session from scratch.
            if subscription.epoch != self.params.epoch {
                state.view = SessionView::default();
                state.heard.clear();
            }
        }
        self.params.subscription = subscription.id;
        self.params.epoch = subscription.epoch;
        Some(subscription.events)
    }

    fn resume_request(&self) -> SubscribeRequest {
        SubscribeRequest {
            session: self.params.session.clone(),
            subscriber: lock(&self.params.state).subscriber(&self.params.subscriber),
            resume: Some(ResumePoint {
                epoch: self.params.epoch.clone(),
                seq: self.params.seq,
            }),
            rebind: Some(self.params.subscription.clone()),
        }
    }

    /// The client can no longer hear the session: the prompts it waits on
    /// fail, and the subscription nobody reads is let go, so its asks go to
    /// another client or to `unattended_asks`.
    async fn lose(&self, host: &dyn SessionApi, error: &ApiError) {
        {
            let mut state = lock(&self.params.state);
            if state.live.as_ref() != Some(&self.params.subscription) {
                return;
            }
            state.live = None;
            state.fail_held(&api_error(error));
        }
        if let Err(e) = host.detach(&self.params.subscription).await {
            debug!(error = %e, "the lost subscription was gone already");
        }
    }

    fn serves(&self) -> bool {
        lock(&self.params.state).live.as_ref() == Some(&self.params.subscription)
    }

    /// Only the kinds this client advertised are routed here.
    fn forward(&mut self, id: AskId, ask: &Ask, origin: Option<&Origin>) {
        let session = &self.params.session;
        let (method, request, reading) = match ask {
            Ask::Permission(permission) => (
                REQUEST_PERMISSION,
                serde_json::to_value(self.permission_request(permission, origin)),
                Reading::Permission,
            ),
            // v2 reads the form v1 has, field for field.
            Ask::Question {
                questions,
                tool_call,
            } => (
                ELICITATION_CREATE,
                serde_json::to_value(elicitation::form_request(
                    &session.0,
                    tool_call.as_ref().map(|call| call.0.clone()),
                    questions,
                )),
                Reading::Question {
                    count: questions.len(),
                },
            ),
            Ask::Auth {
                provider,
                url,
                code,
            } => (
                ELICITATION_CREATE,
                serde_json::to_value(translate::sign_in(
                    ElicitationSessionScope::new(session.0.clone()),
                    &id.0,
                    provider,
                    url,
                    code.as_deref(),
                )),
                Reading::Login,
            ),
            other => {
                warn!(ask = %id, ?other, "an ask of a kind this client never advertised");
                return;
            }
        };
        let params = match request {
            Ok(params) => params,
            Err(e) => {
                warn!(ask = %id, error = %e, "an ask that cannot be encoded");
                return;
            }
        };
        let answering = put_ask(
            &self.params.conn,
            method,
            params,
            reading,
            Weak::clone(&self.params.host),
            self.params.subscription.clone(),
            id.clone(),
        );
        if let Ask::Auth { .. } = ask {
            self.pages.insert(id.clone());
        }
        self.asks.insert(id, answering);
    }

    /// Tells the client the sign-in page of `ask` is done, as the host
    /// resolved it: the provider signed the user in, a paste answered it, or
    /// another client did.
    fn close_page(&self, ask: &AskId) {
        match serde_json::to_value(CompleteElicitationNotification::new(ask.0.clone())) {
            Ok(params) => self.params.conn.notify(ELICITATION_COMPLETE, params),
            Err(e) => warn!(ask = %ask, error = %e, "a page's completion that cannot be encoded"),
        }
    }

    /// A child's permission goes to the child session, whose call it is.
    fn permission_request(
        &self,
        ask: &PermissionAsk,
        origin: Option<&Origin>,
    ) -> RequestPermissionRequest {
        let session = origin.map_or(&self.params.session, |origin| &origin.child);
        let call = self
            .params
            .encoder
            .permission_call(&lock(&self.params.state).view, ask, origin);
        RequestPermissionRequest::new(
            session.0.clone(),
            permissions::scope(ask),
            permissions::v2_permission_options(&ask.project_answers),
        )
        .subject(RequestPermissionSubject::from(
            ToolCallPermissionSubject::new(call),
        ))
    }
}

/// A session that ended, or that the host no longer has, never comes back.
fn may_come_back(error: &ApiError) -> bool {
    !matches!(error, ApiError::Ended { .. } | ApiError::NotFound { .. })
}

pub(super) fn send(conn: &Connection, update: &UpdateSessionNotification) {
    match serde_json::to_value(update) {
        Ok(params) => conn.notify(SESSION_UPDATE, params),
        Err(e) => warn!(error = %e, "a session update that cannot be encoded"),
    }
}

pub(super) fn notify(conn: &Connection, session: &SessionId, update: SessionUpdate) {
    send(
        conn,
        &UpdateSessionNotification::new(session.0.clone(), update),
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use maki_protocol::testing::FakeHost;
    use maki_protocol::{
        AskKinds, AskResolver, CommittedMessage, DoneReason, QueueItem, QueuedWork, RunId,
        SessionTotals, SteerKind,
    };
    use maki_providers::Message;
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::connection::test_support::{RawPeer, connect};
    use crate::connection::{Handler, METHOD};
    use crate::translate::acp_subscriber;
    use crate::v2::codec::Peer;

    const FIRST: &str = "q-first";
    const SECOND: &str = "q-second";
    const RUN: &str = "r-1";
    const TEXT: &str = "hello";
    const SUBSCRIPTION: &str = "sub-1";
    const OTHER_CLIENT: &str = "sub-2";
    const SESSION: &str = "s-1";
    const EPOCH: &str = "e-1";
    const ASK: &str = "a-auth";
    const PROVIDER: &str = "openai";
    const URL: &str = "https://auth.openai.com/device";
    const ACCEPT: &str = "accept";
    const DECLINE: &str = "decline";
    const CANCEL: &str = "cancel";
    const SENTINEL: &str = "test/sentinel";
    const ELICITATION_ID: &str = "/params/elicitationId";

    struct Silent;

    impl Handler for Silent {}

    fn item(id: &str) -> QueueItemId {
        QueueItemId(id.into())
    }

    fn root(event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event,
        }
    }

    fn serving() -> State {
        State {
            live: Some(SubscriptionId(SUBSCRIPTION.into())),
            ..State::default()
        }
    }

    /// Sent to the host, with no request left to answer, so only what
    /// stays held shows.
    fn hold(state: &mut State, id: &str) {
        let held = HeldPrompt {
            input: PromptInput::default(),
            waiting: Vec::new(),
            queued: false,
            withdrawn: false,
        };
        state.held.insert(item(id), held);
    }

    fn started(items: &[&str]) -> SessionEvent {
        SessionEvent::RunStarted {
            run: RunId(RUN.into()),
            cause: RunCause::Prompt {
                items: items.iter().map(|id| item(id)).collect(),
            },
        }
    }

    fn committed(id: &str) -> SessionEvent {
        SessionEvent::MessageCommitted(CommittedMessage {
            id: MessageId(id.into()),
            message: Message::user(TEXT.into()),
        })
    }

    fn ended() -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome: RunOutcome::Done {
                reason: DoneReason::EndTurn,
                num_turns: 1,
            },
            spent: SessionTotals::default(),
        }
    }

    fn queued(id: &str) -> SessionEvent {
        SessionEvent::Queue {
            items: vec![QueueItem {
                id: item(id),
                by: None,
                work: QueuedWork::Compact { instructions: None },
                steer: false,
            }],
        }
    }

    fn handed_over(id: &str) -> Vec<SessionEvent> {
        vec![queued(id), SessionEvent::Queue { items: Vec::new() }]
    }

    fn joined(id: &str) -> Vec<SessionEvent> {
        vec![
            queued(id),
            started(&[SECOND]),
            SessionEvent::Steered {
                kind: SteerKind::Interrupted,
                text: TEXT.into(),
                item: Some(item(id)),
            },
        ]
    }

    fn joined_and_ran(id: &str) -> Vec<SessionEvent> {
        let mut events = joined(id);
        events.extend([committed(id), ended()]);
        events
    }

    /// What the pump does with a root event.
    fn apply(state: &mut State, event: SessionEvent) -> Vec<SessionUpdate> {
        let sequenced = root(event);
        state.view.apply(&sequenced);
        state.settle(&sequenced.event)
    }

    /// The second item commits no message of its own, so it is told live.
    #[test]
    fn every_held_item_a_run_took_is_inserted() {
        let mut state = serving();
        hold(&mut state, FIRST);
        hold(&mut state, SECOND);
        apply(&mut state, started(&[FIRST, SECOND]));
        apply(&mut state, committed(FIRST));
        assert!(!state.held.contains_key(&item(FIRST)));

        let told = apply(&mut state, ended());

        assert!(state.held.is_empty());
        assert_eq!(told.len(), 1);
    }

    /// A key resent after its prompt's events went by: what this connection
    /// heard of them says what became of it.
    #[test_case(vec![queued(FIRST)], true ; "still_queued")]
    #[test_case(handed_over(FIRST), true ; "handed_to_the_agent")]
    #[test_case(vec![started(&[FIRST])], true ; "running")]
    #[test_case(vec![started(&[FIRST]), committed(FIRST), ended()], false ; "ran")]
    #[test_case(joined(FIRST), true ; "joined_a_running_run")]
    #[test_case(joined_and_ran(FIRST), false ; "joined_a_run_that_ended")]
    #[test_case(Vec::new(), false ; "left_unheard")]
    fn a_resent_key_is_settled_by_what_went_by(history: Vec<SessionEvent>, held: bool) {
        let mut state = serving();
        for event in history {
            apply(&mut state, event);
        }
        hold(&mut state, FIRST);

        state.queued(&item(FIRST));
        state.settle_acked();

        assert_eq!(state.held.contains_key(&item(FIRST)), held);
    }

    #[test]
    fn a_cancel_before_the_ack_withdraws_the_prompt_once_queued() {
        let mut state = serving();
        hold(&mut state, FIRST);

        assert_eq!(state.withdraw(&item(FIRST)), None);
        assert!(state.queued(&item(FIRST)));
        assert_eq!(state.withdraw(&item(FIRST)), state.live.clone());
    }

    /// A pump of a plain client at the far end of `RawPeer`.
    fn pumping() -> (Pump, RawPeer) {
        let (conn, peer) = connect(|_| Silent);
        let session = SessionId(SESSION.into());
        let subscription = SubscriptionId(SUBSCRIPTION.into());
        let encoder = Encoder::new(
            session.clone(),
            subscription.clone(),
            Peer::Plain,
            PathBuf::new(),
            None,
            Abilities::default(),
        );
        let params = PumpParams {
            session,
            subscription,
            epoch: LogEpoch(EPOCH.into()),
            seq: Seq(0),
            subscriber: acp_subscriber(AskKinds::default(), None),
            conn,
            host: Weak::<FakeHost>::new(),
            encoder,
            state: Arc::new(Mutex::new(serving())),
        };
        let pump = Pump {
            params,
            asks: HashMap::new(),
            pages: HashSet::new(),
        };
        (pump, peer)
    }

    /// The host resolved the ask after the client answered its page with
    /// `action`. Resolved twice, so a page is closed once at most.
    #[test_case(ACCEPT, None, AskResolver::Withdrawn, false, true ; "the_provider_signed_in")]
    #[test_case(ACCEPT, Some(OTHER_CLIENT), AskResolver::Answered, false, true ; "another_client_answered")]
    #[test_case(ACCEPT, Some(SUBSCRIPTION), AskResolver::Answered, true, true ; "a_paste_answered")]
    #[test_case(DECLINE, Some(SUBSCRIPTION), AskResolver::Answered, false, false ; "declined")]
    #[test_case(CANCEL, Some(SUBSCRIPTION), AskResolver::Answered, false, false ; "cancelled")]
    #[tokio::test]
    async fn a_resolved_sign_in_page_is_closed_unless_the_client_turned_it_down(
        action: &str,
        by: Option<&str>,
        resolver: AskResolver,
        pasted: bool,
        closed: bool,
    ) {
        let (mut pump, mut peer) = pumping();
        let ask = AskId(ASK.into());
        let auth = Ask::Auth {
            provider: PROVIDER.into(),
            url: URL.into(),
            code: None,
        };
        let asked = root(SessionEvent::Ask {
            id: ask.clone(),
            ask: auth,
        });
        assert!(pump.on_event(asked).is_continue());
        let page = loop {
            let message = peer.recv().await;
            if message[METHOD] == ELICITATION_CREATE {
                break message;
            }
        };
        peer.answer(&page, json!({ "action": action })).await;
        if pasted {
            lock(&pump.params.state).pasting.insert(ask.clone());
        }

        for _ in 0..2 {
            let resolved = Sequenced {
                by: by.map(|subscription| SubscriptionId(subscription.into())),
                ..root(SessionEvent::AskResolved {
                    id: ask.clone(),
                    resolver: resolver.clone(),
                })
            };
            assert!(pump.on_event(resolved).is_continue());
        }
        pump.params.conn.notify(SENTINEL, json!({}));

        let mut completed = Vec::new();
        loop {
            let message = peer.recv().await;
            if message[METHOD] == SENTINEL {
                break;
            }
            if message[METHOD] == ELICITATION_COMPLETE {
                completed.push(message.pointer(ELICITATION_ID).cloned());
            }
        }
        let expected: Vec<Option<Value>> = if closed {
            vec![page.pointer(ELICITATION_ID).cloned()]
        } else {
            Vec::new()
        };
        assert_eq!(page.pointer(ELICITATION_ID), Some(&json!(ASK)));
        assert_eq!(completed, expected);
        assert!(lock(&pump.params.state).pasting.is_empty());
    }
}
