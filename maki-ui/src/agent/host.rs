//! The tab's end of its session on the host. The host queues, batches,
//! steers, dispatches and cancels the tab's runs, see [`TabQueue`], and
//! this follows what it says of the queue and the runs. Until the tab reads
//! `SessionEvent`s (WP15) it still renders the runtime's own events, which
//! come on the tab's stream, and the host folds a copy of each.
//!
//! [`TabQueue`]: super::shared_queue::TabQueue

use std::collections::HashMap;
use std::future::pending;
use std::pin::pin;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use maki_agent::mcp::config::McpServerStatus;
use maki_agent::mcp::oauth::{self, Interaction};
use maki_agent::permissions::{PermissionAnswer as AgentAnswer, TaggedAnswer};
use maki_agent::{
    AgentEvent, CancelToken, Envelope, EventStreamGuard, McpCommand, McpHandle, SharedMessages,
};
use maki_protocol::{
    Ask, AskAnswer, AskId, Command, Origin, PermissionAnswer, ResumePoint, Seq, SessionEvent,
    Subscription,
};
use maki_server::persist::HostFacts;
use maki_server::{LocalSession, duplicate};
use maki_storage::StateDir;
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::{info, warn};

use super::shared_queue::{Posted, QueueFeed, mint_key};

/// What every runtime of the tab says, kept by the tab rather than by any
/// runtime: a call moved to the background and a subagent a plugin adopted
/// outlive the runtime that started them, so they keep reporting here after
/// a respawn. One host reads it at a time, and hands each event's copy to
/// the session of the runtime that said it.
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

    /// The session serving the runs from `runs_from` on. Each respawn names
    /// a later first run, so the routes stay in order.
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
    /// alone, and ends its events.
    fn pass_on(&self, envelope: Envelope, tab: &UnboundedSender<Envelope>) {
        if envelope.closes_stream() {
            self.unroute(envelope.run_id);
            return;
        }
        let copy = self
            .routes()
            .iter()
            .rev()
            .find(|route| route.runs_from <= envelope.run_id)
            .map(|route| {
                route.facts.observe(&envelope);
                (route.feed.sender(envelope.run_id), duplicate(&envelope))
            });
        let _ = tab.send(envelope);
        if let Some((feed, copy)) = copy {
            let _ = feed.send_envelope(copy);
        }
    }
}

pub(super) struct TabHost {
    stream: TabStream,
    agent_tx: UnboundedSender<Envelope>,
    session: Arc<LocalSession>,
    /// What the tab answers on its main chat.
    answers: UnboundedReceiver<String>,
    /// Where an answer the host does not route goes: a question's, or an
    /// auth retry.
    agent_answers: UnboundedSender<String>,
    /// The main chat's pending permission asks, by the call they ask about.
    asks: HashMap<String, AskId>,
    /// What this host knows about the session better than the tab, kept
    /// current from everything it passes on.
    facts: Arc<HostFacts>,
    /// The runtime's transcript, as the host finishes the session with it.
    history: SharedMessages,
    queue: QueueFeed,
    posted: UnboundedReceiver<Posted>,
    runs_from: u64,
}

impl TabHost {
    pub(super) fn new(
        (stream, agent_tx): (TabStream, UnboundedSender<Envelope>),
        session: Arc<LocalSession>,
        (answers, agent_answers): (UnboundedReceiver<String>, UnboundedSender<String>),
        (facts, history): (Arc<HostFacts>, SharedMessages),
        (queue, posted): (QueueFeed, UnboundedReceiver<Posted>),
        runs_from: u64,
    ) -> Self {
        Self {
            stream,
            agent_tx,
            session,
            answers,
            agent_answers,
            asks: HashMap::new(),
            facts,
            history,
            queue,
            posted,
            runs_from,
        }
    }

    /// Serves until the session ended, which only teardown does: Esc ends a
    /// run, never the session. After a respawn the old host holds the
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
            epoch, mut events, ..
        } = subscription;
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
                        resume.seq = sequenced.seq;
                        ended |= sequenced.origin.is_none()
                            && matches!(sequenced.event, SessionEvent::SessionEnded { .. });
                        self.follow(sequenced.origin.as_ref(), sequenced.event);
                    }
                    None if ended => break,
                    None => match self.session.resubscribe(resume.clone()).await {
                        Ok(again) => {
                            resume.epoch = again.epoch;
                            events = again.events;
                        }
                        Err(_) => break,
                    },
                },
                Some(answer) = self.answers.recv() => self.answer(answer),
                Some(Posted { item, ack }) = self.posted.recv() => {
                    acks.push(async move { (item, ack.await) });
                }
                Some((item, acked)) = acks.next(), if !acks.is_empty() => {
                    if let Err(error) = acked {
                        let drained = self.queue.refused(&item, &error);
                        self.drain(drained);
                    }
                }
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

    fn follow(&mut self, origin: Option<&Origin>, event: SessionEvent) {
        if let SessionEvent::Subagent { origin, ended, .. } = event {
            let child = ended.is_none().then_some(origin.child);
            self.queue.subagent(origin.parent_tool_call.0, child);
            return;
        }
        if origin.is_some() {
            return;
        }
        match event {
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(permission),
            } => {
                self.asks.insert(permission.tool_call.0, id);
            }
            SessionEvent::AskResolved { id, .. } => self.asks.retain(|_, ask| *ask != id),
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
            _ => {}
        }
    }

    /// A permission the main chat answered goes to the host, which settles
    /// the ask for every client. Anything else goes to the agent as before.
    fn answer(&mut self, raw: String) {
        let ask = TaggedAnswer::decode(&raw)
            .and_then(|tagged| Some((self.asks.remove(&tagged.request_id)?, tagged.answer)));
        let Some((ask, answer)) = ask else {
            let _ = self.agent_answers.send(raw);
            return;
        };
        let answer = AskAnswer::Permission {
            answer: permission(answer),
        };
        drop(
            self.session
                .post(mint_key(), Command::Answer { ask, answer }, None),
        );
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

fn permission(answer: AgentAnswer) -> PermissionAnswer {
    match answer {
        AgentAnswer::AllowOnce => PermissionAnswer::AllowOnce,
        AgentAnswer::AllowSession => PermissionAnswer::AllowSession,
        AgentAnswer::AllowAlwaysProject => PermissionAnswer::AllowAlwaysProject,
        AgentAnswer::AllowAlwaysGlobal => PermissionAnswer::AllowAlwaysGlobal,
        AgentAnswer::Deny | AgentAnswer::Unattended => PermissionAnswer::Deny,
        AgentAnswer::DenyWithGuidance(guidance) => PermissionAnswer::DenyWithGuidance { guidance },
        AgentAnswer::DenyAlwaysProject => PermissionAnswer::DenyAlwaysProject,
        AgentAnswer::DenyAlwaysGlobal => PermissionAnswer::DenyAlwaysGlobal,
    }
}

async fn next(stream: Option<&mut UnboundedReceiver<Envelope>>) -> Option<Envelope> {
    match stream {
        Some(stream) => stream.recv().await,
        None => pending().await,
    }
}

/// Logs in to the servers that need it once MCP is up, in the background.
pub(super) async fn authenticate_mcp(mcp: McpHandle, teardown: CancelToken) {
    if teardown.race(mcp.ready()).await.is_ok() {
        spawn_oauth_for_needs_auth(&mcp);
    }
}

fn spawn_oauth_for_needs_auth(handle: &McpHandle) {
    let snapshot = handle.reader().load().clone();
    for info in snapshot.infos.iter() {
        let McpServerStatus::NeedsAuth { ref url } = info.status else {
            continue;
        };
        let Some(ref server_url) = info.url else {
            continue;
        };
        let handle = handle.clone();
        let server_name = info.name.clone();
        let server_url = server_url.clone();
        let www_auth = url.clone();
        let oauth_config = info.oauth.clone();
        let ca_file = info.ca_file.clone();
        tokio::spawn(async move {
            let storage = match StateDir::resolve() {
                Ok(s) => s,
                Err(e) => {
                    warn!(server = %server_name, error = %e, "cannot resolve storage for OAuth");
                    return;
                }
            };
            if let Err(e) = oauth::authenticate(
                &server_name,
                &server_url,
                www_auth.as_deref(),
                &storage,
                Interaction::Background,
                oauth_config,
                ca_file.as_deref(),
            )
            .await
            {
                warn!(server = %server_name, error = %e, "background OAuth failed");
                return;
            }
            handle.send(McpCommand::Reconnect {
                server: server_name.clone(),
            });
            info!(server = %server_name, "MCP server authenticated via OAuth");
        });
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use maki_agent::{SessionEvents, SessionMailbox, event_stream};
    use maki_storage::id::MakiId;

    use super::*;
    use crate::agent::shared_queue;

    const OLD_RUNS_FROM: u64 = 1;
    const NEW_RUNS_FROM: u64 = 3;
    const TAIL: &str = "the tapped tail";
    const CLOSE_OVERTOOK: &str = "a session's events ended ahead of a copy tapped before its close";
    const CLOSE_LEAKED: &str = "a session's last word reached the tab or a later session";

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

    /// After a respawn the old session's last word follows its tail on the
    /// shared stream, so its events end only after every copy of that tail.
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
}
