//! The tab's end of its session on the host. The host queues, batches,
//! steers, dispatches and cancels the tab's runs, see [`TabQueue`], and
//! this follows what it says of the queue and the runs, the session's
//! settings, its asks and the side questions it answers. Until the tab
//! renders the rest from `SessionEvent`s it still renders the runtime's own
//! events, which come on the tab's stream, and the host folds a copy of each.
//!
//! [`TabQueue`]: super::shared_queue::TabQueue

use std::collections::HashMap;
use std::future::pending;
use std::pin::pin;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use maki_agent::{AgentEvent, Envelope, EventStreamGuard, SharedMessages};
use maki_protocol::{
    ApiError, Ask, AskId, AskResolver, BtwId, BtwUpdate, LogEpoch, Mode, Origin, PermissionAsk,
    RejectCode, ResumePoint, Seq, SessionConfig, SessionEvent, Subscription, SubscriptionId,
};
use maki_server::LocalSession;
use maki_server::persist::HostFacts;
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::shared_queue::{Asked, Posted, QueueFeed};

const CHANGED_ON: &str = "changed on";
const ANSWERED_ON: &str = "answered on";
const ANOTHER_CLIENT: &str = "another client";
const ON: &str = "on";
const OFF: &str = "off";
const DEFAULT: &str = "default";
const PLAN: &str = "plan";
const BUILD: &str = "build";
const THINKING: &str = "thinking";
const FAST: &str = "fast";
const YOLO: &str = "yolo";
const WORKFLOW: &str = "workflow";
const CONTEXT: &str = "context";
const SETTINGS_SEPARATOR: &str = ", ";

/// What the host says that the tab did not ask to hear on its stream.
pub(crate) enum HostUpdate {
    /// The settings the tab shows may have moved: the host announced new
    /// ones, or answered a change the tab made. `note` says why when the
    /// user should hear it: another client changed them, or the host
    /// refused the tab's change.
    Config { note: Option<String> },
    /// The host refused a command whose effect the tab only reads back.
    Refused { message: String },
    /// A side question of this tab, see [`super::TabQueue::btw`].
    Btw { id: BtwId, update: BtwUpdate },
    /// The host cut the session for the tab's rewind and every client
    /// heard of it: what the rest measures, and whether nothing is left, so
    /// its file may go.
    Rewound { context_size: u32, emptied: bool },
    /// The host refused the tab's rewind, or the agent skipped it, so
    /// nothing was cut.
    RewindSkipped { message: String },
    /// The host asks the user about a call of the session, or of the
    /// subagent the call `subagent` opened, and waits on its answer.
    Ask {
        id: AskId,
        subagent: Option<String>,
        permission: Box<PermissionAsk>,
    },
    /// The ask is settled, by any client or by the host. `note` says where
    /// when another client answered it.
    AskResolved { id: AskId, note: Option<String> },
    /// Why the host refused a message typed for a subagent, which then
    /// never reaches it.
    SubagentRefused { reason: String },
    /// The host refused the tab's answer to the ask, which another answer
    /// settled first.
    AnswerLost { id: AskId },
    /// A catch-up the host rebuilt from its fold announced these asks, the
    /// only ones still pending.
    AsksStanding { asks: Vec<AskId> },
}

/// What every runtime of the tab says, kept by the tab rather than by any
/// runtime: a call moved to the background and a subagent a plugin adopted
/// outlive the runtime that started them, so they keep reporting here after
/// the tab took another session. One host reads it at a time, and hands
/// each event's copy to the session of the runtime that said it.
#[derive(Clone)]
pub(super) struct TabStream {
    tx: UnboundedSender<Envelope>,
    rx: Arc<Mutex<UnboundedReceiver<Envelope>>>,
    routes: Arc<StdMutex<Vec<Route>>>,
}

/// Where the events of the runs from `runs_from` on go besides the tab.
struct Route {
    runs_from: u64,
    /// Dropped once the session's last word came through, which ends its
    /// events after every copy before.
    feed: EventStreamGuard,
    facts: Arc<HostFacts>,
}

impl Default for TabStream {
    fn default() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            routes: Arc::default(),
        }
    }
}

impl TabStream {
    /// Where a runtime of the tab speaks.
    pub(super) fn sender(&self) -> UnboundedSender<Envelope> {
        self.tx.clone()
    }

    fn routes(&self) -> MutexGuard<'_, Vec<Route>> {
        self.routes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session serving the runs from `runs_from` on. Each session the
    /// tab takes names a later first run, so the routes stay in order.
    pub(super) fn route(&self, runs_from: u64, feed: EventStreamGuard, facts: Arc<HostFacts>) {
        self.routes().push(Route {
            runs_from,
            feed,
            facts,
        });
    }

    fn unroute(&self, runs_from: u64) {
        self.routes().retain(|route| route.runs_from != runs_from);
    }

    /// The tab hears every event, after the host's facts measured it, so no
    /// checkpoint it prompts reads an older measure. The session's copy
    /// follows the tab's, so whatever the host says of a run comes after the
    /// run's own last word. A session's own last word goes to the session
    /// alone, and ends its events. So does what the tab draws from the
    /// `UiAction`s of its background tasks, or it would draw it twice.
    fn pass_on(&self, envelope: Envelope, tab: &UnboundedSender<Envelope>) {
        let run_id = envelope.run_id;
        if envelope.closes_stream() {
            self.unroute(run_id);
            return;
        }
        if matches!(envelope.event, AgentEvent::MovedCallEnded { .. }) {
            self.tell_session(run_id, envelope);
            return;
        }
        if let AgentEvent::HostOnly(told) = envelope.event {
            self.tell_session(run_id, *told);
            return;
        }
        let copy = route_of(&self.routes(), run_id).map(|route| {
            route.facts.observe(&envelope);
            (route.feed.sender(run_id), envelope.duplicate())
        });
        let _ = tab.send(envelope);
        if let Some((feed, copy)) = copy {
            let _ = feed.send_envelope(copy);
        }
    }

    /// Hands {envelope} to the session of run `run_id`, unless that session
    /// ended: then its host already ended whatever it had in the background.
    fn tell_session(&self, run_id: u64, envelope: Envelope) {
        let routes = self.routes();
        if let Some(route) = route_of(&routes, run_id) {
            let _ = route.feed.sender(run_id).send_envelope(envelope);
        }
    }
}

/// The session run `run_id` belongs to: the last one whose runs start no
/// later.
fn route_of(routes: &[Route], run_id: u64) -> Option<&Route> {
    routes.iter().rev().find(|route| route.runs_from <= run_id)
}

pub(super) struct TabHost {
    stream: TabStream,
    agent_tx: UnboundedSender<Envelope>,
    session: Arc<LocalSession>,
    /// What this host knows about the session better than the tab, kept
    /// current from everything it passes on.
    facts: Arc<HostFacts>,
    /// The runtime's transcript, as the host finishes the session with it.
    history: SharedMessages,
    queue: QueueFeed,
    posted: UnboundedReceiver<Posted>,
    runs_from: u64,
    updates: UnboundedSender<HostUpdate>,
    /// This tab's subscription, which names what it caused.
    own: Option<SubscriptionId>,
    /// The settings the host announced last.
    config: Option<SessionConfig>,
    /// Who is attached, by subscription, to say who changed or answered what.
    clients: HashMap<SubscriptionId, String>,
    /// The stream is still catching up, so what it says happened before.
    replaying: bool,
    /// The catch-up after a resubscribe, until it completes.
    catch_up: Option<CatchUp>,
}

impl TabHost {
    pub(super) fn new(
        (stream, agent_tx): (TabStream, UnboundedSender<Envelope>),
        session: Arc<LocalSession>,
        (facts, history): (Arc<HostFacts>, SharedMessages),
        (queue, posted): (QueueFeed, UnboundedReceiver<Posted>),
        runs_from: u64,
        updates: UnboundedSender<HostUpdate>,
    ) -> Self {
        Self {
            stream,
            agent_tx,
            session,
            facts,
            history,
            queue,
            posted,
            runs_from,
            updates,
            own: None,
            config: None,
            clients: HashMap::new(),
            replaying: true,
            catch_up: None,
        }
    }

    /// Serves until the session ended, which only teardown does: Esc ends a
    /// run, never the session. After a session swap the old host holds the
    /// stream until its own session ended, so this one waits for it, and
    /// whichever reads it hands each event to the session it belongs to.
    /// The host drops a subscriber that falls behind, which ends no session:
    /// this one subscribes again from where it was.
    ///
    /// Once the session ended, the host finishes it: what the runtime said
    /// as it stopped is measured, and the tab's last checkpoint, which came
    /// before, is written again with the transcript the runtime left, a
    /// cancelled run's cut-off note in it, and the queue the host left.
    pub(super) async fn serve(mut self, subscription: Subscription) {
        let Subscription {
            id,
            epoch,
            mut events,
            ..
        } = subscription;
        self.own = Some(id);
        let mut resume = ResumePoint { epoch, seq: Seq(0) };
        let mut ended = false;
        // Pipelined, so the stream is read while the host answers.
        let mut acks = FuturesUnordered::new();
        let mut lock = pin!(Arc::clone(&self.stream.rx).lock_owned());
        let mut stream = None;
        loop {
            tokio::select! {
                biased;
                held = &mut lock, if stream.is_none() => stream = Some(held),
                Some(envelope) = next(stream.as_deref_mut()) => {
                    self.stream.pass_on(envelope, &self.agent_tx);
                }
                event = events.next() => match event {
                    Some(sequenced) => {
                        if let Some(catch_up) = &mut self.catch_up {
                            catch_up.heard(sequenced.seq, &sequenced.event);
                        }
                        resume.seq = sequenced.seq;
                        ended |= sequenced.origin.is_none()
                            && matches!(sequenced.event, SessionEvent::SessionEnded { .. });
                        self.follow(sequenced.origin.as_ref(), sequenced.by, sequenced.event);
                    }
                    None if ended => break,
                    None => match self.session.resubscribe(resume.clone()).await {
                        Ok(again) => {
                            self.catch_up = Some(CatchUp::after(&resume, &again.epoch));
                            resume.epoch = again.epoch;
                            self.own = Some(again.id);
                            self.replaying = true;
                            events = again.events;
                        }
                        Err(_) => break,
                    },
                },
                Some(Posted { asked, ack }) = self.posted.recv() => {
                    acks.push(async move { (asked, ack.await) });
                }
                Some((asked, acked)) = acks.next(), if !acks.is_empty() => match acked {
                    Ok(_) => self.accepted(asked),
                    Err(error) => self.refused(asked, &error),
                },
            }
        }
        // Released before the write below, so the next host reads on.
        if let Some(mut stream) = stream {
            while let Ok(envelope) = stream.try_recv() {
                self.stream.pass_on(envelope, &self.agent_tx);
            }
        }
        self.stream.unroute(self.runs_from);
        self.facts.retake_queue();
        self.facts.settle(&self.history.load_full()).await;
    }

    fn follow(&mut self, origin: Option<&Origin>, by: Option<SubscriptionId>, event: SessionEvent) {
        let event = match event {
            SessionEvent::Subagent { origin, ended, .. } => {
                let child = ended.is_none().then_some(origin.child);
                self.queue.subagent(origin.parent_tool_call.0, child);
                return;
            }
            // A subagent's asks are the tab's to answer too, in its tab.
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(permission),
            } => {
                let _ = self.updates.send(host_ask(origin, id, permission));
                return;
            }
            SessionEvent::AskResolved { id, resolver } => {
                let note = matches!(resolver, AskResolver::Answered)
                    .then(|| self.elsewhere(by.as_ref()))
                    .flatten()
                    .map(|client| format!("{ANSWERED_ON} {client}"));
                let _ = self.updates.send(HostUpdate::AskResolved { id, note });
                return;
            }
            event => event,
        };
        if origin.is_some() {
            return;
        }
        match event {
            SessionEvent::Queue { items } => {
                let queued: Vec<_> = items.into_iter().map(|queued| queued.id).collect();
                self.queue.queued(&queued);
            }
            SessionEvent::ItemDropped { item, reason } => {
                let drained = self.queue.dropped(&item, &reason);
                self.drain(drained);
            }
            SessionEvent::Steered {
                item: Some(item), ..
            } => self.queue.steered(item),
            SessionEvent::RunStarted { run, cause } => self.queue.run_started(run, cause),
            SessionEvent::RunEnded { run, .. } => {
                let drained = self.queue.run_ended(&run);
                self.drain(drained);
            }
            SessionEvent::Clients { clients } => {
                self.clients = clients
                    .into_iter()
                    .map(|attached| (attached.subscription, attached.subscriber.client.name))
                    .collect();
            }
            SessionEvent::Config { config } => {
                let note = self.changed_elsewhere(by.as_ref(), &config);
                self.queue.announced(config.clone());
                self.config = Some(config);
                let _ = self.updates.send(HostUpdate::Config { note });
            }
            SessionEvent::HistoryReset { .. } | SessionEvent::Notice { .. } => {
                let own = (self.own.as_ref(), self.replaying);
                // The facts measured the cut as it passed on to the host.
                let measured = || self.facts.context_size();
                if let Some(update) = rewind_outcome(own, by.as_ref(), &event, measured) {
                    let _ = self.updates.send(update);
                }
            }
            SessionEvent::ReplayComplete => {
                self.replaying = false;
                if let Some(asks) = self.catch_up.take().and_then(CatchUp::standing) {
                    let _ = self.updates.send(HostUpdate::AsksStanding { asks });
                }
            }
            SessionEvent::Btw { id, update } if by.is_some() && by == self.own => {
                let _ = self.updates.send(HostUpdate::Btw { id, update });
            }
            _ => {}
        }
    }

    /// Who else changed the settings to `config`, and what. One that
    /// touched nothing, like a reconnect, says nothing.
    fn changed_elsewhere(
        &self,
        by: Option<&SubscriptionId>,
        config: &SessionConfig,
    ) -> Option<String> {
        let client = self.elsewhere(by)?;
        let changed = changed_settings(self.config.as_ref(), config);
        if changed.is_empty() {
            return None;
        }
        Some(format!("{changed} {CHANGED_ON} {client}"))
    }

    /// The client `by` names when it is another one, as it is attached.
    fn elsewhere(&self, by: Option<&SubscriptionId>) -> Option<&str> {
        other_client((self.own.as_ref(), self.replaying), &self.clients, by)
    }

    /// A setting change the host announced before it answered, so only one
    /// it did not show still moves what the tab shows.
    fn accepted(&self, asked: Asked) {
        if let Asked::Change(key) = asked
            && self.queue.settled(&key)
        {
            let _ = self.updates.send(HostUpdate::Config { note: None });
        }
    }

    /// The tab shows what it asked as done already, so a refusal undoes
    /// it: a queued item never runs, a side question ends unanswered, and a
    /// change gives way to the host's setting, with why.
    fn refused(&mut self, asked: Asked, error: &ApiError) {
        let message = error.to_string();
        match asked {
            Asked::Item(item) => {
                let drained = self.queue.refused(&item, error);
                self.drain(drained);
            }
            Asked::Btw(id) => {
                let update = BtwUpdate::Failed { message };
                let _ = self.updates.send(HostUpdate::Btw { id, update });
            }
            Asked::Change(key) => {
                self.queue.settled(&key);
                let note = Some(message);
                let _ = self.updates.send(HostUpdate::Config { note });
            }
            Asked::McpToggle => {
                let _ = self.updates.send(HostUpdate::Refused { message });
            }
            Asked::Rewind => {
                let _ = self.updates.send(HostUpdate::RewindSkipped { message });
            }
            Asked::SubagentSend => {
                let reason = subagent_refusal(error);
                let _ = self.updates.send(HostUpdate::SubagentRefused { reason });
            }
            Asked::Answer(id) => {
                if let ApiError::Rejected {
                    code: RejectCode::AlreadyResolved,
                    ..
                } = error
                {
                    let _ = self.updates.send(HostUpdate::AnswerLost { id });
                }
            }
        }
    }

    fn drain(&self, drained: Option<u64>) {
        if let Some(run_id) = drained {
            let _ = self.agent_tx.send(Envelope {
                event: AgentEvent::QueueDrained,
                subagent: None,
                run_id,
            });
        }
    }
}

/// The catch-up after a resubscribe. A replay of the log names every ask
/// that settled since, but one the host rebuilt from its fold announces
/// only the asks still pending (decision 11).
struct CatchUp {
    /// The seq a replay of the log goes on with.
    next: Seq,
    rebuilt: bool,
    announced: Vec<AskId>,
}

impl CatchUp {
    /// From `resume`, on the log of `epoch`. A log of another epoch has
    /// nothing to replay from it.
    fn after(resume: &ResumePoint, epoch: &LogEpoch) -> Self {
        Self {
            next: Seq(resume.seq.0 + 1),
            rebuilt: resume.epoch != *epoch,
            announced: Vec::new(),
        }
    }

    /// A replay goes on from the resume point a seq at a time, and every
    /// event of a rebuilt catch-up carries the seq it folds up to
    /// (decision 21), so a seq out of that step tells them apart.
    fn heard(&mut self, seq: Seq, event: &SessionEvent) {
        match event {
            SessionEvent::ReplayComplete => return,
            SessionEvent::Ask { id, .. } => self.announced.push(id.clone()),
            _ => {}
        }
        self.rebuilt |= seq != self.next;
        self.next = Seq(seq.0 + 1);
    }

    /// The asks still pending after a rebuilt catch-up. `None` after a
    /// replay, which settled the rest itself.
    fn standing(self) -> Option<Vec<AskId>> {
        self.rebuilt.then_some(self.announced)
    }
}

/// A permission ask of the session, or of the subagent whose call
/// `origin` names, for the tab to show in that subagent's tab.
fn host_ask(origin: Option<&Origin>, id: AskId, permission: Box<PermissionAsk>) -> HostUpdate {
    HostUpdate::Ask {
        id,
        subagent: origin.map(|origin| origin.parent_tool_call.0.clone()),
        permission,
    }
}

/// Why the host refused a message typed for a subagent: a rejection's own
/// message, without the prefix the error adds.
fn subagent_refusal(error: &ApiError) -> String {
    match error {
        ApiError::Rejected { message, .. } => message.clone(),
        _ => error.to_string(),
    }
}

/// The name of the client `by` names, as `clients` lists it, when it is not
/// the tab's own subscription. `own` is that and whether the stream still
/// replays: what a replay says happened before the tab looked.
fn other_client<'a>(
    (own, replaying): (Option<&SubscriptionId>, bool),
    clients: &'a HashMap<SubscriptionId, String>,
    by: Option<&SubscriptionId>,
) -> Option<&'a str> {
    if replaying {
        return None;
    }
    let other = by.filter(|by| own != Some(*by))?;
    Some(clients.get(other).map_or(ANOTHER_CLIENT, String::as_str))
}

/// How the tab's own live rewind ended, from what the host said of it to
/// `by`: cut, measuring `context_size`, or skipped. `own` is the tab's
/// subscription and whether its stream still replays: a replayed rewind
/// happened before the tab looked, and another client's is that client's.
fn rewind_outcome(
    (own, replaying): (Option<&SubscriptionId>, bool),
    by: Option<&SubscriptionId>,
    event: &SessionEvent,
    context_size: impl FnOnce() -> u32,
) -> Option<HostUpdate> {
    if replaying || by.is_none() || by != own {
        return None;
    }
    match event {
        // Only a cut sends no messages.
        SessionEvent::HistoryReset {
            keep_through,
            messages,
        } if messages.is_empty() => Some(HostUpdate::Rewound {
            context_size: context_size(),
            emptied: keep_through.is_none(),
        }),
        // The one notice a command of the tab causes: a rewind the agent
        // skipped, which no reset follows.
        SessionEvent::Notice { text } => Some(HostUpdate::RewindSkipped {
            message: text.clone(),
        }),
        _ => None,
    }
}

async fn next(stream: Option<&mut UnboundedReceiver<Envelope>>) -> Option<Envelope> {
    match stream {
        Some(stream) => stream.recv().await,
        None => pending().await,
    }
}

/// What a change from `old` to `new` touched, so a change made elsewhere
/// reads at a glance.
fn changed_settings(old: Option<&SessionConfig>, new: &SessionConfig) -> String {
    let before = old.map(described);
    described(new)
        .into_iter()
        .enumerate()
        .filter(|(at, now)| before.as_ref().is_none_or(|before| before[*at] != *now))
        .map(|(_, now)| now)
        .collect::<Vec<_>>()
        .join(SETTINGS_SEPARATOR)
}

/// Each setting the way the status bar names it.
fn described(config: &SessionConfig) -> [String; 7] {
    let toggle = |on: bool| if on { ON } else { OFF };
    let mode = match config.mode {
        Mode::Plan { .. } => PLAN,
        Mode::Build | Mode::Unknown(_) => BUILD,
    };
    let window = config
        .context_window
        .map_or_else(|| DEFAULT.to_owned(), |tokens| tokens.to_string());
    [
        config.model.clone(),
        mode.to_owned(),
        format!(
            "{THINKING} {}",
            config.thinking.as_deref().unwrap_or(DEFAULT)
        ),
        format!("{FAST} {}", toggle(config.fast)),
        format!("{YOLO} {}", toggle(config.yolo)),
        format!("{WORKFLOW} {}", toggle(config.workflow)),
        format!("{CONTEXT} {window}"),
    ]
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use maki_agent::{SessionEvents, SessionMailbox, TaskEnd, event_stream};
    use maki_protocol::{CommittedMessage, MessageId, ProjectAnswers, SessionId, ToolCallId};
    use maki_providers::Message;
    use maki_storage::id::MakiId;
    use serde_json::Value;

    use test_case::test_case;

    use super::*;
    use crate::agent::shared_queue;

    const OLD_RUNS_FROM: u64 = 1;
    const NEW_RUNS_FROM: u64 = 3;
    const TAIL: &str = "the tapped tail";
    const CLOSE_OVERTOOK: &str = "a session's events ended ahead of a copy tapped before its close";
    const CLOSE_LEAKED: &str = "a session's last word reached the tab or a later session";
    const CALL: &str = "toolu_moved";
    const NOT_TOLD: &str = "the session whose run started the work hears of it, and no other";
    const DRAWN_TWICE: &str = "the tab already draws it from a `UiAction`";
    const OWN: &str = "sub-own";
    const OTHER: &str = "sub-other";
    const KEPT: &str = "m-kept";
    const MEASURED: u32 = 4321;
    const SKIPPED: &str = "the rewind was skipped";
    const GONE: &str = "sub-gone";
    const PHONE: &str = "phone";
    const ASK: &str = "ask-1";
    const STANDING: &str = "ask-standing";
    const ASKED_CALL: &str = "toolu_asked";
    const SUBAGENT_CALL: &str = "toolu_subagent";
    const CHILD: &str = "child-1";
    const ASKED_TOOL: &str = "bash";
    const NOT_RUNNING: &str = "subagent not running";
    const EPOCH: &str = "e-1";
    const NEW_EPOCH: &str = "e-2";
    const RESUMED_AT: u64 = 7;
    /// Where the host's log stands when the tab resubscribes.
    const HEAD: u64 = 20;

    fn envelope(event: AgentEvent, run_id: u64) -> Envelope {
        Envelope {
            event,
            subagent: None,
            run_id,
        }
    }

    fn routed(stream: &TabStream, runs_from: u64) -> SessionEvents {
        let (feed, events) = event_stream();
        let (_, queue, _) = shared_queue::queue(None);
        let mailbox = SessionMailbox::register(MakiId::generate());
        let facts = HostFacts::new(mailbox, queue.steering(), 0, runs_from);
        stream.route(runs_from, feed, facts);
        events
    }

    /// Once the tab took another session, the old one's last word follows
    /// its tail on the shared stream, so its events end only after every
    /// copy of that tail.
    #[test]
    fn a_sessions_last_word_ends_its_events_behind_the_tapped_tail() {
        let stream = TabStream::default();
        let mut old = routed(&stream, OLD_RUNS_FROM);
        let mut new = routed(&stream, NEW_RUNS_FROM);
        let (tab, mut tab_rx) = unbounded_channel();

        let tail = AgentEvent::TextDelta { text: TAIL.into() };
        stream.pass_on(envelope(tail, OLD_RUNS_FROM), &tab);
        stream.pass_on(envelope(AgentEvent::StreamClosed, OLD_RUNS_FROM), &tab);

        let copied = old.next().now_or_never().flatten().map(|copy| copy.event);
        assert!(
            matches!(copied, Some(AgentEvent::TextDelta { text }) if text == TAIL),
            "{CLOSE_OVERTOOK}"
        );
        assert!(
            matches!(old.next().now_or_never(), Some(None)),
            "{CLOSE_OVERTOOK}"
        );
        assert!(new.next().now_or_never().is_none(), "{CLOSE_LEAKED}");
        assert!(
            !tab_rx.try_recv().unwrap().closes_stream(),
            "{CLOSE_LEAKED}"
        );
        assert!(tab_rx.try_recv().is_err(), "{CLOSE_LEAKED}");
    }

    fn moved_call_ended() -> AgentEvent {
        AgentEvent::MovedCallEnded {
            id: CALL.into(),
            end: TaskEnd::Lost,
            done: None,
        }
    }

    fn from_a_task() -> AgentEvent {
        let tail = AgentEvent::TextDelta { text: TAIL.into() };
        AgentEvent::HostOnly(Box::new(envelope(tail, OLD_RUNS_FROM)))
    }

    /// The tab hears both as `UiAction`s, and the session of the run that
    /// started the work hears them even after the tab took another.
    #[test_case(moved_call_ended ; "a_moved_calls_end")]
    #[test_case(from_a_task ; "what_a_task_said")]
    fn background_work_reaches_the_session_alone(event: fn() -> AgentEvent) {
        let stream = TabStream::default();
        let mut old = routed(&stream, OLD_RUNS_FROM);
        let mut new = routed(&stream, NEW_RUNS_FROM);
        let (tab, mut tab_rx) = unbounded_channel();

        stream.pass_on(envelope(event(), OLD_RUNS_FROM), &tab);

        let told = old.next().now_or_never().flatten().map(|told| told.event);
        assert!(
            matches!(
                told,
                Some(AgentEvent::MovedCallEnded { .. } | AgentEvent::TextDelta { .. })
            ),
            "{NOT_TOLD}: {told:?}"
        );
        assert!(new.next().now_or_never().is_none(), "{NOT_TOLD}");
        assert!(tab_rx.try_recv().is_err(), "{DRAWN_TWICE}");
    }

    const MODEL: &str = "anthropic/claude-opus-4-6";
    const OTHER_MODEL: &str = "openai/gpt-5";
    const CAP: u32 = 50_000;

    fn settings() -> SessionConfig {
        SessionConfig {
            model: MODEL.into(),
            mode: Mode::Build,
            thinking: None,
            fast: false,
            yolo: false,
            workflow: false,
            context_window: None,
        }
    }

    /// A notice names only what the other client changed.
    #[test_case(SessionConfig { model: OTHER_MODEL.into(), ..settings() }, OTHER_MODEL ; "a_model_switch")]
    #[test_case(SessionConfig { fast: true, context_window: Some(CAP), ..settings() }, "fast on, context 50000" ; "two_settings")]
    #[test_case(settings(), "" ; "nothing")]
    fn a_change_names_what_it_touched(new: SessionConfig, expected: &str) {
        assert_eq!(changed_settings(Some(&settings()), &new), expected);
    }

    /// An ask settled elsewhere names the client that answered it, as it was
    /// attached. The tab's own answer, the host's and a replayed one name
    /// nobody.
    #[test_case(Some(OTHER), false, Some(PHONE) ; "another_attached_client")]
    #[test_case(Some(GONE), false, Some(ANOTHER_CLIENT) ; "a_client_that_left")]
    #[test_case(Some(OWN), false, None ; "the_tab_itself")]
    #[test_case(Some(OTHER), true, None ; "a_replayed_answer")]
    #[test_case(None, false, None ; "the_host")]
    fn an_answer_elsewhere_names_its_client(
        by: Option<&str>,
        replaying: bool,
        expected: Option<&str>,
    ) {
        let own = SubscriptionId(OWN.into());
        let clients = HashMap::from([(SubscriptionId(OTHER.into()), PHONE.to_owned())]);
        let by = by.map(|by| SubscriptionId(by.into()));

        let named = other_client((Some(&own), replaying), &clients, by.as_ref());

        assert_eq!(named, expected);
    }

    #[derive(Debug, PartialEq)]
    enum Heard {
        Cut { emptied: bool },
        Skipped,
        Nothing,
    }

    fn cut(keep_through: Option<&str>) -> SessionEvent {
        SessionEvent::HistoryReset {
            keep_through: keep_through.map(|id| MessageId(id.into())),
            messages: Vec::new(),
        }
    }

    fn rewritten() -> SessionEvent {
        SessionEvent::HistoryReset {
            keep_through: None,
            messages: vec![CommittedMessage {
                id: MessageId(KEPT.into()),
                message: Message::default(),
            }],
        }
    }

    fn skipped() -> SessionEvent {
        SessionEvent::Notice {
            text: SKIPPED.into(),
        }
    }

    /// The tab hears only of its own rewind as it happens: the cut and what
    /// the rest measures, or why it was skipped, which no reset follows.
    #[test_case(Some(OWN), false, cut(Some(KEPT)), Heard::Cut { emptied: false } ; "its_cut")]
    #[test_case(Some(OWN), false, cut(None), Heard::Cut { emptied: true } ; "its_cut_to_nothing")]
    #[test_case(Some(OWN), false, skipped(), Heard::Skipped ; "its_skip")]
    #[test_case(Some(OTHER), false, cut(Some(KEPT)), Heard::Nothing ; "another_clients_cut")]
    #[test_case(Some(OWN), true, cut(Some(KEPT)), Heard::Nothing ; "a_replayed_cut")]
    #[test_case(None, false, skipped(), Heard::Nothing ; "the_agents_own_notice")]
    #[test_case(Some(OWN), false, rewritten(), Heard::Nothing ; "a_rewrite")]
    fn only_the_tabs_own_live_rewind_reaches_it(
        by: Option<&str>,
        replaying: bool,
        event: SessionEvent,
        expected: Heard,
    ) {
        let own = SubscriptionId(OWN.into());
        let by = by.map(|by| SubscriptionId(by.into()));

        let heard = rewind_outcome((Some(&own), replaying), by.as_ref(), &event, || MEASURED);

        let heard = match heard {
            Some(HostUpdate::Rewound {
                context_size,
                emptied,
            }) => {
                assert_eq!(context_size, MEASURED);
                Heard::Cut { emptied }
            }
            Some(HostUpdate::RewindSkipped { message }) => {
                assert_eq!(message, SKIPPED);
                Heard::Skipped
            }
            Some(_) | None => Heard::Nothing,
        };
        assert_eq!(heard, expected);
    }

    fn asked() -> Box<PermissionAsk> {
        Box::new(PermissionAsk {
            tool_call: ToolCallId(ASKED_CALL.into()),
            tool: ASKED_TOOL.into(),
            raw_input: Value::Null,
            scopes: Vec::new(),
            reason: None,
            file_context: None,
            project_answers: ProjectAnswers::Saved,
        })
    }

    fn subagents_origin() -> Origin {
        Origin {
            parent_tool_call: ToolCallId(SUBAGENT_CALL.into()),
            child: SessionId(CHILD.into()),
            depth: 1,
        }
    }

    /// A subagent's ask shows in the tab of the call that opened it, and the
    /// session's own in the main one.
    #[test_case(None, None ; "the_sessions_own")]
    #[test_case(Some(subagents_origin()), Some(SUBAGENT_CALL) ; "a_subagents")]
    fn an_ask_goes_to_the_tab_it_is_from(origin: Option<Origin>, expected: Option<&str>) {
        let update = host_ask(origin.as_ref(), AskId(ASK.into()), asked());

        assert!(matches!(
            update,
            HostUpdate::Ask { id, subagent, .. } if id.0 == ASK && subagent.as_deref() == expected
        ));
    }

    /// A refused message says why in the host's own words, without the
    /// prefix every rejection carries. Any other refusal says what failed.
    #[test]
    fn a_refused_message_says_why() {
        let rejected = ApiError::Rejected {
            code: RejectCode::NotRunning,
            message: NOT_RUNNING.into(),
        };
        let ended = ApiError::Ended {
            session: SessionId(CHILD.into()),
        };

        assert_eq!(subagent_refusal(&rejected), NOT_RUNNING);
        assert!(subagent_refusal(&ended).contains(CHILD));
    }

    /// Only a catch-up the host rebuilt from its fold says which asks still
    /// stand: it announces no other. A replay of the log settles the rest
    /// itself.
    #[test_case(EPOCH, [RESUMED_AT + 1, RESUMED_AT + 2], None ; "a_replay_of_the_log")]
    #[test_case(EPOCH, [HEAD, HEAD], Some(STANDING) ; "a_prefix_of_the_fold")]
    #[test_case(EPOCH, [RESUMED_AT + 1, RESUMED_AT + 1], Some(STANDING) ; "a_prefix_one_event_on")]
    #[test_case(NEW_EPOCH, [RESUMED_AT + 1, RESUMED_AT + 2], Some(STANDING) ; "a_log_of_another_epoch")]
    fn only_a_rebuilt_catch_up_says_which_asks_stand(
        epoch: &str,
        seqs: [u64; 2],
        standing: Option<&str>,
    ) {
        let [first, second] = seqs;
        let resumed = ResumePoint {
            epoch: LogEpoch(EPOCH.into()),
            seq: Seq(RESUMED_AT),
        };
        let mut catch_up = CatchUp::after(&resumed, &LogEpoch(epoch.into()));
        let ask = SessionEvent::Ask {
            id: AskId(STANDING.into()),
            ask: Ask::Permission(asked()),
        };

        catch_up.heard(Seq(first), &skipped());
        catch_up.heard(Seq(second), &ask);
        catch_up.heard(Seq(second), &SessionEvent::ReplayComplete);

        let expected = standing.map(|id| vec![AskId(id.into())]);
        assert_eq!(catch_up.standing(), expected);
    }
}
