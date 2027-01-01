//! A session's numbered events, the view they fold to, and the
//! subscribers they go to.
//!
//! The log keeps the newest events of its epoch, within the host's
//! retention budget, so a resume inside that tail replays a slice of it.
//! An older resume, and history from before the epoch, reach a subscriber
//! through the prefix the fold builds (decision 21).

use std::collections::{HashSet, VecDeque};
use std::io::{self, Write};
use std::iter;
use std::mem;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use std::vec;

use futures::Stream;
use maki_protocol::{
    AttachedClient, CallBody, CommittedMessage, ContextFill, EndReason, LogEpoch, ModelList,
    Origin, PlanFile, PlanOffer, ResumePoint, Seq, Sequenced, SessionEvent, SessionTotals,
    SessionView, ShellRun, ShellUpdate, Subscriber, Subscription, SubscriptionId, ThreadView,
    ToolBodyPatch, UiEvent, UiLists, moves_tasks,
};
use serde::Serialize;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedSender, channel};
use tokio::time::Instant;

use super::{HostSettings, mint};
use crate::clock::now_ms;

/// Each feed keeps one slot free for `SessionEnded`, so the end reaches
/// even a subscriber whose feed is otherwise full.
const END_SLOT: usize = 1;
/// How much of a transcript one event of a prefix carries, so a wire that takes each
/// event as a line of text never holds the whole as one.
const PIECE_BYTES: usize = 1024 * 1024;

pub(super) struct EventLog {
    epoch: LogEpoch,
    head: Seq,
    /// The newest events, oldest first, within the retention budget.
    /// Subscribers share them, so a catch-up copies no event.
    tail: VecDeque<Logged>,
    tail_bytes: usize,
    retained_events: usize,
    retained_bytes: usize,
    /// See [`Self::opening`].
    is_opening: bool,
    pub(super) view: SessionView,
    clients: Vec<Client>,
    /// Numbers each stream handed out, so the drop of a stream a rebind
    /// replaced never touches its successor.
    streams: u64,
    feed_capacity: usize,
    rebind_grace: Duration,
    gone: UnboundedSender<Gone>,
    /// Epoch milliseconds of the last event that is of the session's own doing, by the
    /// host's clock.
    updated_at: u64,
    /// Something was told since the last look that can change `SessionView::tasks`.
    pub(super) have_tasks_moved: bool,
}

struct Logged {
    event: Arc<Sequenced>,
    /// Its size on the wire, which is what a resume would send again.
    bytes: usize,
}

/// A subscription in `Clients`, attached or within its rebind grace.
pub(super) struct Client {
    pub(super) id: SubscriptionId,
    pub(super) subscriber: Subscriber,
    stream: u64,
    link: Link,
    /// See [`Command::HoldWakes`]. A rebind keeps it with the client.
    ///
    /// [`Command::HoldWakes`]: maki_protocol::Command::HoldWakes
    holds_wakes: bool,
}

enum Link {
    Live(Sender<Arc<Sequenced>>),
    /// Its stream ended without a detach. It leaves `Clients` at `until`
    /// unless a rebind takes it over first. `None` when the grace is too
    /// long for the clock, and then it stays.
    Dropped {
        until: Option<Instant>,
    },
}

/// A stream handed out for `subscription` was dropped by its reader.
pub(super) struct Gone {
    subscription: SubscriptionId,
    stream: u64,
}

impl EventLog {
    pub(super) fn new(settings: &HostSettings, gone: UnboundedSender<Gone>) -> Self {
        Self {
            epoch: LogEpoch(mint()),
            head: Seq(0),
            tail: VecDeque::new(),
            tail_bytes: 0,
            retained_events: settings.retained_events,
            retained_bytes: settings.retained_bytes,
            is_opening: false,
            view: SessionView::default(),
            clients: Vec::new(),
            streams: 0,
            feed_capacity: settings.feed_capacity,
            rebind_grace: settings.rebind_grace,
            gone,
            updated_at: now_ms(),
            have_tasks_moved: false,
        }
    }

    /// A log that only folds what it is told until [`Self::opened`]. No client can
    /// resume from before that, so none ever reads those events again: each gets the
    /// prefix. A long history would only push out the live events behind it.
    pub(super) fn opening(settings: &HostSettings, gone: UnboundedSender<Gone>) -> Self {
        Self {
            is_opening: true,
            ..Self::new(settings, gone)
        }
    }

    pub(super) fn opened(&mut self) {
        self.is_opening = false;
    }

    pub(super) fn updated_at(&self) -> u64 {
        self.updated_at
    }

    /// A subscriber that fell `feed_capacity` events behind is dropped
    /// rather than buffered without bound (decision 21). It resumes and
    /// rebinds like after any lost connection.
    pub(super) fn publish(
        &mut self,
        origin: Option<Origin>,
        by: Option<SubscriptionId>,
        event: SessionEvent,
    ) {
        self.append(origin, by, event, END_SLOT);
    }

    /// The last event: it takes the slot every feed kept for it.
    pub(super) fn end(&mut self, reason: EndReason, totals: SessionTotals) {
        let end = SessionEvent::SessionEnded {
            reason,
            failure: None,
            totals,
        };
        self.append(None, None, end, 0);
    }

    /// `reserve` is how many free slots a feed must keep after this event.
    fn append(
        &mut self,
        origin: Option<Origin>,
        by: Option<SubscriptionId>,
        event: SessionEvent,
        reserve: usize,
    ) {
        self.head = Seq(self.head.0 + 1);
        if !matches!(event, SessionEvent::Ui(_) | SessionEvent::Location(_)) {
            self.updated_at = now_ms();
        }
        let sequenced = Arc::new(Sequenced {
            seq: self.head,
            origin,
            by,
            event,
        });
        self.view.apply(&sequenced);
        self.have_tasks_moved |= moves_tasks(&sequenced.event);
        self.feed(&sequenced, reserve);
        self.retain(sequenced);
    }

    /// Hands `event` to the live streams. One that would keep fewer than
    /// `reserve` free slots is dropped instead.
    fn feed(&mut self, event: &Arc<Sequenced>, reserve: usize) {
        let until = grace_end(self.rebind_grace);
        for client in &mut self.clients {
            let Link::Live(feed) = &client.link else {
                continue;
            };
            if feed.capacity() <= reserve || feed.try_send(Arc::clone(event)).is_err() {
                client.link = Link::Dropped { until };
            }
        }
    }

    /// Drops the oldest events past either budget.
    fn retain(&mut self, event: Arc<Sequenced>) {
        // To measure an event is to serialize all of it.
        if self.is_opening || self.retained_events == 0 {
            return;
        }
        let bytes = wire_bytes(&*event);
        self.tail.push_back(Logged { event, bytes });
        self.tail_bytes += bytes;
        while self.tail.len() > self.retained_events || self.tail_bytes > self.retained_bytes {
            let Some(evicted) = self.tail.pop_front() else {
                break;
            };
            self.tail_bytes -= evicted.bytes;
        }
    }

    /// The logged events after `seq`, `None` once the tail no longer holds them
    /// all, or for a `seq` past the head.
    fn after(&self, seq: Seq) -> Option<Vec<Arc<Sequenced>>> {
        let evicted = self.head.0 - self.tail.len() as u64;
        let skip = usize::try_from(seq.0.checked_sub(evicted)?)
            .ok()
            .filter(|&skip| skip <= self.tail.len())?;
        Some(
            self.tail
                .range(skip..)
                .map(|logged| Arc::clone(&logged.event))
                .collect(),
        )
    }

    pub(super) fn clients(&self) -> &[Client] {
        &self.clients
    }

    pub(super) fn client(&self, subscription: &SubscriptionId) -> Option<&Client> {
        self.clients
            .iter()
            .find(|client| client.id == *subscription)
    }

    /// Catch-up first: the logged events after a resume point of this
    /// epoch, or else the prefix the fold builds (decision 21), then
    /// `ReplayComplete`. A rebind of a subscription in `Clients` takes it
    /// over, ends the stream it had and applies its `subscriber`. Any other
    /// subscribe gets a fresh id.
    pub(super) fn attach(
        &mut self,
        subscriber: Subscriber,
        resume: Option<ResumePoint>,
        rebind: Option<SubscriptionId>,
    ) -> Subscription {
        let head = self.head;
        let replay = resume
            .filter(|point| point.epoch == self.epoch)
            .and_then(|point| self.after(point.seq));
        let resumed = replay.is_some();
        let mut catchup =
            replay.unwrap_or_else(|| prefix(&self.view, head).into_iter().map(Arc::new).collect());
        catchup.push(replay_complete(head));
        let (feed, live) = channel(self.feed_capacity + END_SLOT);
        self.streams += 1;
        let stream = self.streams;
        let rebound = rebind.and_then(|id| self.clients.iter().position(|client| client.id == id));
        let id = match rebound {
            Some(index) => {
                let client = &mut self.clients[index];
                client.stream = stream;
                client.link = Link::Live(feed);
                let id = client.id.clone();
                self.resubscribe(&id, subscriber);
                id
            }
            None => {
                let id = SubscriptionId(mint());
                self.clients.push(Client {
                    id: id.clone(),
                    subscriber,
                    stream,
                    link: Link::Live(feed),
                    holds_wakes: false,
                });
                self.publish_clients(&id);
                id
            }
        };
        Subscription {
            id: id.clone(),
            epoch: self.epoch.clone(),
            resumed,
            events: Box::pin(Feed {
                catchup: catchup.into_iter(),
                live,
                _gone: GoneGuard {
                    gone: self.gone.clone(),
                    subscription: id,
                    stream,
                },
            }),
        }
    }

    /// `false` when `subscription` is not in `Clients`. Final: it leaves at
    /// once and its stream ends.
    pub(super) fn detach(&mut self, subscription: &SubscriptionId) -> bool {
        let before = self.clients.len();
        self.clients.retain(|client| client.id != *subscription);
        if self.clients.len() == before {
            return false;
        }
        self.publish_clients(subscription);
        true
    }

    /// The one way a subscription's `Subscriber` changes, by a rebind. `Clients`
    /// announces a change, caused by the subscription itself.
    fn resubscribe(&mut self, subscription: &SubscriptionId, subscriber: Subscriber) {
        let Some(client) = self
            .clients
            .iter_mut()
            .find(|client| client.id == *subscription)
        else {
            return;
        };
        if client.subscriber == subscriber {
            return;
        }
        client.subscriber = subscriber;
        self.publish_clients(subscription);
    }

    pub(super) fn hold_wakes(&mut self, subscription: &SubscriptionId, on: bool) {
        let mut clients = self.clients.iter_mut();
        if let Some(client) = clients.find(|client| client.id == *subscription) {
            client.holds_wakes = on;
        }
    }

    pub(super) fn wakes_are_held(&self) -> bool {
        self.clients.iter().any(|client| client.holds_wakes)
    }

    /// Starts the grace of a subscription whose current stream was dropped.
    pub(super) fn gone(&mut self, gone: &Gone) {
        let until = grace_end(self.rebind_grace);
        if let Some(client) = self.clients.iter_mut().find(|client| {
            client.id == gone.subscription
                && client.stream == gone.stream
                && matches!(client.link, Link::Live(_))
        }) {
            client.link = Link::Dropped { until };
        }
    }

    pub(super) fn next_expiry(&self) -> Option<Instant> {
        self.clients
            .iter()
            .filter_map(|client| match client.link {
                Link::Dropped { until } => until,
                Link::Live(_) => None,
            })
            .min()
    }

    /// The dropped subscriptions whose grace ran out, which leave `Clients`.
    pub(super) fn expire(&mut self) -> Vec<SubscriptionId> {
        let now = Instant::now();
        let (expired, kept): (Vec<Client>, Vec<Client>) = mem::take(&mut self.clients)
            .into_iter()
            .partition(|client| {
                matches!(client.link, Link::Dropped { until: Some(until) } if until <= now)
            });
        self.clients = kept;
        if !expired.is_empty() {
            let clients = self.attached();
            self.publish(None, None, SessionEvent::Clients { clients });
        }
        expired.into_iter().map(|client| client.id).collect()
    }

    fn attached(&self) -> Vec<AttachedClient> {
        self.clients
            .iter()
            .map(|client| AttachedClient {
                subscription: client.id.clone(),
                subscriber: client.subscriber.clone(),
            })
            .collect()
    }

    fn publish_clients(&mut self, by: &SubscriptionId) {
        let clients = self.attached();
        self.publish(None, Some(by.clone()), SessionEvent::Clients { clients });
    }
}

fn replay_complete(head: Seq) -> Arc<Sequenced> {
    Arc::new(Sequenced {
        seq: head,
        origin: None,
        by: None,
        event: SessionEvent::ReplayComplete,
    })
}

fn grace_end(grace: Duration) -> Option<Instant> {
    Instant::now().checked_add(grace)
}

/// Serialized length, counted without building the bytes.
pub(super) fn wire_bytes(told: &impl Serialize) -> usize {
    let mut counter = ByteCounter(0);
    // Writing to a counter cannot fail, and all that is told serializes.
    let _ = serde_json::to_writer(&mut counter, told);
    counter.0
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One subscription's events: its catch-up, then the live feed. Events are
/// copied out of the shared log only as the reader takes them.
struct Feed {
    catchup: vec::IntoIter<Arc<Sequenced>>,
    live: Receiver<Arc<Sequenced>>,
    _gone: GoneGuard,
}

impl Stream for Feed {
    type Item = Sequenced;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Sequenced>> {
        if let Some(event) = self.catchup.next() {
            return Poll::Ready(Some(Arc::unwrap_or_clone(event)));
        }
        self.live
            .poll_recv(cx)
            .map(|event| event.map(Arc::unwrap_or_clone))
    }
}

/// Tells the driver when its stream is dropped. Its drop only sends, so a
/// reader may drop the stream anywhere, a Lua collector sweep included.
struct GoneGuard {
    gone: UnboundedSender<Gone>,
    subscription: SubscriptionId,
    stream: u64,
}

impl Drop for GoneGuard {
    fn drop(&mut self) {
        let _ = self.gone.send(Gone {
            subscription: self.subscription.clone(),
            stream: self.stream,
        });
    }
}

/// [`prefix_in`] the pieces every client gets.
fn prefix(view: &SessionView, seq: Seq) -> Vec<Sequenced> {
    prefix_in(PIECE_BYTES, view, seq)
}

/// Ordinary events, all at `seq`, that fold to `view` from an empty one
/// (decision 11): the full-replace state, then each thread's history, runs,
/// calls, spend and what is still streaming, then the asks and what plugins show
/// and wait for, each once and as it is by now. The background
/// list follows the root's calls, as it does live, so it names only calls the
/// client heard of. Forgotten tasks come ahead of the calls, so no client
/// lists one for a moment. Shell commands follow the root's history, whose reset
/// would cut them. Each transcript comes in pieces of about `piece_bytes`.
fn prefix_in(piece_bytes: usize, view: &SessionView, seq: Seq) -> Vec<Sequenced> {
    let mut prefix = Prefix {
        seq,
        piece_bytes,
        events: Vec::new(),
    };
    if let Some(config) = &view.config {
        prefix.push(
            None,
            SessionEvent::Config {
                config: config.clone(),
            },
        );
    }
    if let Some(title) = &view.title {
        prefix.push(
            None,
            SessionEvent::Title {
                title: title.clone(),
            },
        );
    }
    if let Some(cwd) = &view.cwd {
        prefix.push(None, SessionEvent::Cwd { cwd: cwd.clone() });
    }
    if let Some(location) = &view.location {
        prefix.push(None, SessionEvent::Location(location.clone()));
    }
    if let Some(PlanFile { path, shown }) = &view.plan_file {
        prefix.push(
            None,
            SessionEvent::PlanFile {
                path: Some(path.clone()),
                shown: *shown,
            },
        );
    }
    if view.plan_offer != PlanOffer::Closed {
        let offer = view.plan_offer.clone();
        prefix.push(None, SessionEvent::PlanOffer { offer });
    }
    for (call, part) in &view.forgotten {
        prefix.push(
            None,
            SessionEvent::TaskForgotten {
                call: call.clone(),
                part: part.clone(),
            },
        );
    }
    if !view.draft.is_empty() {
        prefix.push(
            None,
            SessionEvent::Draft {
                text: view.draft.clone(),
                writers: view.draft_writers.clone(),
            },
        );
    }
    if view.models != ModelList::default() {
        prefix.push(None, SessionEvent::Models(view.models.clone()));
    }
    prefix.replace(&view.tools, |tools| SessionEvent::Tools { tools });
    prefix.replace(&view.commands, |commands| SessionEvent::Commands {
        commands,
    });
    if !view.mcp.is_empty() || view.mcp_error.is_some() {
        prefix.push(
            None,
            SessionEvent::Mcp {
                servers: view.mcp.clone(),
                error: view.mcp_error.clone(),
            },
        );
    }
    prefix.replace(&view.spend, |models| SessionEvent::Spend { models });
    prefix.replace(&view.quota, |providers| SessionEvent::Quota { providers });
    if let Some(rules) = &view.permission_rules {
        prefix.push(None, SessionEvent::PermissionRules(rules.clone()));
    }
    prefix.replace(&view.queue, |items| SessionEvent::Queue { items });
    prefix.replace(&view.clients, |clients| SessionEvent::Clients { clients });
    let model = view
        .config
        .as_ref()
        .map_or("", |config| config.model.as_str());
    prefix.thread(None, &view.root, view.context.as_ref(), model);
    for shell in &view.shells {
        prefix.shell(shell);
    }
    if !view.background.is_empty() || view.wakes {
        prefix.push(
            None,
            SessionEvent::Background {
                tasks: view.background.clone(),
                wakes: view.wakes,
            },
        );
    }
    for subagent in view.subagents.values() {
        prefix.push(
            None,
            SessionEvent::Subagent {
                origin: subagent.origin.clone(),
                name: subagent.name.clone(),
                prompt: subagent.prompt.clone(),
                model: subagent.model.clone(),
                parent_call: subagent.parent_call.clone(),
                options: subagent.options.clone(),
                started_at: subagent.started_at,
                context_tokens: subagent.context_tokens,
                ended: subagent.ended.clone(),
                plugin: subagent.plugin.clone(),
            },
        );
    }
    for (child, thread) in &view.children {
        if let Some(subagent) = view.subagents.get(child) {
            prefix.thread(Some(&subagent.origin), thread, None, model);
        }
    }
    for pending in &view.asks {
        prefix.push(
            pending.origin.as_ref(),
            SessionEvent::Ask {
                id: pending.id.clone(),
                ask: pending.ask.clone(),
            },
        );
    }
    if view.ui_lists != UiLists::default() {
        prefix.ui(UiEvent::Lists(view.ui_lists.clone()));
    }
    for window in &view.ui {
        prefix.ui(UiEvent::Open {
            win: window.win.clone(),
            to: window.to.clone(),
            focus: window.focus,
            keys: window.keys.clone(),
            bound: window.bound.clone(),
            config: window.config.clone(),
            lines: window.lines.clone(),
            cursor: window.cursor,
        });
    }
    for pick in &view.picks {
        prefix.ui(UiEvent::Pick {
            win: pick.win.clone(),
            to: pick.to.clone(),
            list: pick.list.clone(),
        });
    }
    for asked in &view.ui_calls {
        prefix.ui(UiEvent::Call {
            call: asked.call.clone(),
            to: asked.to.clone(),
            ask: asked.ask.clone(),
        });
    }
    prefix.events
}

fn whole(body: &CallBody) -> ToolBodyPatch {
    ToolBodyPatch::Replace {
        head: body.head,
        lines: body.lines.clone(),
    }
}

struct Prefix {
    seq: Seq,
    piece_bytes: usize,
    events: Vec<Sequenced>,
}

impl Prefix {
    fn push(&mut self, origin: Option<&Origin>, event: SessionEvent) {
        self.push_by(origin, None, event);
    }

    fn ui(&mut self, event: UiEvent) {
        self.push(None, SessionEvent::Ui(event));
    }

    fn push_by(
        &mut self,
        origin: Option<&Origin>,
        by: Option<&SubscriptionId>,
        event: SessionEvent,
    ) {
        self.events.push(Sequenced {
            seq: self.seq,
            origin: origin.cloned(),
            by: by.cloned(),
            event,
        });
    }

    fn replace<T: Clone>(&mut self, list: &[T], event: impl FnOnce(Vec<T>) -> SessionEvent) {
        if !list.is_empty() {
            self.push(None, event(list.to_vec()));
        }
    }

    fn shell(&mut self, shell: &ShellRun) {
        let started = ShellUpdate::Started {
            command: shell.command.clone(),
            hide_from_model: shell.hide_from_model,
            after: shell.after.clone(),
        };
        let printed = (!shell.output.is_empty()).then(|| ShellUpdate::Output {
            delta: shell.output.clone(),
        });
        let ended = shell.ended.clone().map(ShellUpdate::Ended);
        for update in iter::once(started).chain(printed).chain(ended) {
            let id = shell.id.clone();
            self.push(None, SessionEvent::Shell { id, update });
        }
    }

    /// Each reset goes on behind the last message of the one before. So one ends only at
    /// a message whose id no earlier one has, which a stored file does not promise.
    fn transcript(&mut self, origin: Option<&Origin>, transcript: &[CommittedMessage]) {
        let mut ids = HashSet::new();
        let (mut start, mut bytes, mut may_end) = (0, 0, false);
        for (at, told) in transcript.iter().enumerate() {
            let more = wire_bytes(told);
            if may_end && bytes + more > self.piece_bytes {
                self.piece(origin, transcript, start..at);
                (start, bytes) = (at, 0);
            }
            bytes += more;
            may_end = ids.insert(&told.id);
        }
        self.piece(origin, transcript, start..transcript.len());
    }

    fn piece(
        &mut self,
        origin: Option<&Origin>,
        transcript: &[CommittedMessage],
        piece: Range<usize>,
    ) {
        let before = transcript[..piece.start].last();
        self.push(
            origin,
            SessionEvent::HistoryReset {
                keep_through: before.map(|told| told.id.clone()),
                messages: transcript[piece].to_vec(),
            },
        );
    }

    /// Runs come before calls, since a run's end fails the calls still open.
    /// The spend rides a `Usage` that spent nothing itself, under the
    /// message the last one named.
    fn thread(
        &mut self,
        origin: Option<&Origin>,
        thread: &ThreadView,
        context: Option<&ContextFill>,
        model: &str,
    ) {
        self.transcript(origin, &thread.transcript);
        for record in &thread.runs {
            self.push_by(
                origin,
                record.by.as_ref(),
                SessionEvent::RunStarted {
                    run: record.run.clone(),
                    cause: record.cause.clone(),
                },
            );
            if let Some(end) = &record.ended {
                self.push(
                    origin,
                    SessionEvent::RunEnded {
                        run: record.run.clone(),
                        outcome: end.outcome.clone(),
                        spent: end.spent.clone(),
                    },
                );
            }
        }
        for state in thread.calls.values() {
            self.push(
                origin,
                SessionEvent::ToolCall {
                    call: state.call.clone(),
                },
            );
            if let Some(body) = &state.body {
                self.push(
                    origin,
                    SessionEvent::ToolBody {
                        call: state.call.id.clone(),
                        body: whole(body),
                    },
                );
            }
            for (part, body) in &state.part_bodies {
                self.push(
                    origin,
                    SessionEvent::PartBody {
                        call: state.call.id.clone(),
                        part: part.clone(),
                        body: whole(body),
                    },
                );
            }
            if state.movable {
                self.push(
                    origin,
                    SessionEvent::ToolMovable {
                        call: state.call.id.clone(),
                        movable: true,
                    },
                );
            }
        }
        if let Some(message) = &thread.last_usage {
            self.push(
                origin,
                SessionEvent::Usage {
                    message: message.clone(),
                    model: model.to_owned(),
                    turn: SessionTotals::default(),
                    totals: thread.totals.clone(),
                    context_size: context.and_then(|context| context.size),
                    context_window: context.map_or(0, |context| context.window),
                    stop_reason: None,
                },
            );
        }
        if !thread.inbox.is_empty() {
            let messages = thread.inbox.clone();
            self.push(origin, SessionEvent::Inbox { messages });
        }
        for streaming in &thread.streaming {
            for chunk in &streaming.chunks {
                self.push(
                    origin,
                    SessionEvent::MessageChunk {
                        message: streaming.id.clone(),
                        kind: chunk.kind.clone(),
                        delta: chunk.text.clone(),
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::iter::once;
    use std::pin::pin;

    use futures::StreamExt;
    use maki_agent::float::FloatConfig;
    use maki_agent::pick::{PickList, PickPatch};
    use maki_agent::{SnapshotLine, ToolOutput};
    use maki_protocol::testing::fixtures::{Fixture, load};
    use maki_protocol::{
        AskKinds, ClientInfo, ClientKind, CommittedMessage, DraftWriters, Location, McpServer,
        McpStatus, MessageId, PermissionRules, ProviderQuota, QueueItemId, QuotaState, RunCause,
        RunId, SessionId, ShellEnd, ShellId, SpentOn, SteerKind, ToolCall, ToolCallId, ToolPart,
        ToolStatus, UiAsk, UiCallId, Unread, WinId,
    };
    use maki_providers::{ContentBlock, Message, Role};
    use proptest::collection::vec;
    use proptest::prelude::any;
    use proptest::sample::Index;
    use proptest::{prop_assert, prop_assert_eq};
    use serde_json::Value;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;
    use crate::testing::{LiveBody, body_edit, body_runner};

    const CLIENT: &str = "log-tests";
    const TITLE: &str = "a title";
    const CALL: &str = "toolu_01";
    const SETTLED_CALL: &str = "toolu_02";
    const CHILD: &str = "child";
    const TOOL: &str = "batch";
    const PART: &str = "1";
    const OTHER_PART: &str = "2";
    const DURATION_MS: u64 = 1_500;
    const MOVED_AT: u64 = 1_765_000_000_000;
    const CAPACITY: usize = 4;
    const GRACE: Duration = Duration::from_secs(60);
    const TITLES: u64 = 6;
    /// Fewer than `TITLES`, so the oldest titles leave the tail.
    const RETAINED: usize = 4;
    const EVICTED: u64 = TITLES - RETAINED as u64;
    const OTHER_EPOCH: &str = "an epoch of another host";
    /// The fold, the log and the three that read it.
    const HOLDERS: usize = 5;
    const CASES: u32 = 256;
    const MAX_EDITS: usize = 40;
    const MAX_MESSAGES: usize = 24;
    /// Enough that most transcripts name no two messages alike.
    const MESSAGE_IDS: usize = 200;
    const MAX_TEXT: usize = 400;
    /// Room for some of the longest messages.
    const MAX_PIECE: usize = 2_000;
    /// What naming a range takes, at most.
    const RANGE_BYTES: usize = 24;

    fn settings() -> HostSettings {
        HostSettings {
            feed_capacity: CAPACITY,
            rebind_grace: GRACE,
            retained_events: RETAINED,
            ..HostSettings::default()
        }
    }

    fn log() -> EventLog {
        EventLog::new(&settings(), unbounded_channel().0)
    }

    fn subscriber() -> Subscriber {
        Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        }
    }

    fn titled(log: &mut EventLog, count: u64) {
        for _ in 0..count {
            let title = SessionEvent::Title {
                title: TITLE.into(),
            };
            log.publish(None, None, title);
        }
    }

    /// The catch-up, `ReplayComplete` left out.
    async fn catch_up(subscription: &mut Subscription) -> Vec<Seq> {
        let mut seqs = Vec::new();
        while let Some(event) = subscription.events.next().await {
            if matches!(event.event, SessionEvent::ReplayComplete) {
                break;
            }
            seqs.push(event.seq);
        }
        seqs
    }

    #[test_case(EVICTED ; "from_the_oldest_kept")]
    #[test_case(EVICTED + 1 ; "from_the_middle")]
    #[test_case(TITLES ; "from_the_head")]
    #[tokio::test]
    async fn a_resume_in_the_epoch_replays_what_followed_it(after: u64) {
        let mut log = log();
        titled(&mut log, TITLES);
        let resume = ResumePoint {
            epoch: log.epoch.clone(),
            seq: Seq(after),
        };

        let mut subscription = log.attach(subscriber(), Some(resume), None);

        let expected: Vec<Seq> = (after + 1..=TITLES).map(Seq).collect();
        assert!(subscription.resumed);
        assert_eq!(catch_up(&mut subscription).await, expected);
    }

    /// To read them walks every call of the session.
    #[test]
    fn only_what_can_change_a_task_has_the_tasks_read_again() {
        let mut log = log();
        titled(&mut log, 1);
        assert!(!log.have_tasks_moved);
        let call = moved_call();
        log.publish(None, None, SessionEvent::ToolCall { call });
        assert!(log.have_tasks_moved);
    }

    /// What a session opens with is in the prefix alone, and the log starts behind it.
    #[tokio::test]
    async fn an_opening_takes_no_room_from_the_events_behind_it() {
        let mut log = EventLog::opening(&settings(), unbounded_channel().0);
        titled(&mut log, EVICTED);
        log.opened();
        titled(&mut log, RETAINED as u64);
        let resume = |seq| ResumePoint {
            epoch: log.epoch.clone(),
            seq: Seq(seq),
        };
        let (from_the_opening, before) = (resume(EVICTED), resume(EVICTED - 1));

        let mut kept = log.attach(subscriber(), Some(from_the_opening), None);
        let mut whole = log.attach(subscriber(), Some(before), None);

        let live: Vec<Seq> = (EVICTED + 1..=TITLES).map(Seq).collect();
        assert_eq!(catch_up(&mut kept).await, live);
        let prefix = catch_up(&mut whole).await;
        assert!(prefix.iter().all(|seq| *seq > Seq(TITLES)), "{prefix:?}");
    }

    /// An output can be megabytes, so nobody gets a copy of their own: not the
    /// log, its fold, a live reader, one that resumes or one that attaches.
    #[tokio::test]
    async fn an_output_is_shared_by_the_log_its_fold_and_every_subscriber() {
        let mut log = log();
        let mut live = log.attach(subscriber(), None, None);
        let resume = ResumePoint {
            epoch: log.epoch.clone(),
            seq: log.head,
        };
        let output = Arc::new(ToolOutput::Plain(TITLE.into()));
        let call = ToolCall {
            output: Some(Arc::clone(&output)),
            ..moved_call()
        };
        log.publish(None, None, SessionEvent::ToolCall { call });
        let mut resumed = log.attach(subscriber(), Some(resume), None);
        let mut attached = log.attach(subscriber(), None, None);

        let folded = &log.view.root.calls[&ToolCallId(CALL.into())].call;
        let mut held: Vec<_> = folded.output.clone().into_iter().collect();
        held.extend(log.tail.iter().filter_map(|it| output_of(&it.event.event)));
        for reader in [&mut live, &mut resumed, &mut attached] {
            let events = reader.events.by_ref();
            let outputs = events.filter_map(|told| ready(output_of(&told.event)));
            held.push(pin!(outputs).next().await.unwrap());
        }

        assert_eq!(held.len(), HOLDERS);
        for held in held {
            assert!(Arc::ptr_eq(&held, &output));
        }
    }

    /// A message can hold a whole file, and each fold keeps every one of them.
    #[test_case(SessionEvent::MessageCommitted ; "committed")]
    #[test_case(|told| SessionEvent::HistoryReset { keep_through: None, messages: vec![told] } ; "in_a_reset")]
    #[tokio::test]
    async fn the_folds_of_a_process_share_a_message(telling: fn(CommittedMessage) -> SessionEvent) {
        let mut log = log();
        let mut live = log.attach(subscriber(), None, None);
        let message = Arc::new(Message::user(TITLE.into()));
        let told = CommittedMessage {
            id: MessageId(PART.into()),
            message: Arc::clone(&message),
        };
        log.publish(None, None, telling(told));
        let mut attached = log.attach(subscriber(), None, None);

        let mut folds = vec![log.view.clone()];
        for reader in [&mut live, &mut attached] {
            let mut view = SessionView::default();
            while view.root.transcript.is_empty() {
                view.apply(&reader.events.next().await.unwrap());
            }
            folds.push(view);
        }

        for fold in folds {
            assert!(Arc::ptr_eq(&fold.root.transcript[0].message, &message));
        }
    }

    #[test_case(Some(false), 1 ; "another_epoch")]
    #[test_case(None, 1 ; "no_resume_point")]
    #[test_case(Some(true), TITLES + 1 ; "past_the_head")]
    #[test_case(Some(true), EVICTED - 1 ; "older_than_the_tail")]
    #[tokio::test]
    async fn an_unservable_resume_gets_the_prefix(own_epoch: Option<bool>, seq: u64) {
        let mut log = log();
        titled(&mut log, TITLES);
        let resume = own_epoch.map(|own| ResumePoint {
            epoch: if own {
                log.epoch.clone()
            } else {
                LogEpoch(OTHER_EPOCH.into())
            },
            seq: Seq(seq),
        });

        let mut subscription = log.attach(subscriber(), resume, None);

        assert!(!subscription.resumed);
        let seqs = catch_up(&mut subscription).await;
        assert!(!seqs.is_empty());
        assert!(seqs.iter().all(|seq| *seq == Seq(TITLES)), "{seqs:?}");
    }

    /// As on the own host of a TUI.
    #[test_case(TITLES, true ; "one_that_missed_nothing_goes_on")]
    #[test_case(TITLES - 1, false ; "one_that_fell_behind_gets_the_prefix")]
    fn a_log_that_keeps_nothing_takes_a_client_back(after: u64, goes_on: bool) {
        let settings = HostSettings {
            retained_events: 0,
            ..settings()
        };
        let mut log = EventLog::new(&settings, unbounded_channel().0);
        titled(&mut log, TITLES);
        let resume = ResumePoint {
            epoch: log.epoch.clone(),
            seq: Seq(after),
        };

        let subscription = log.attach(subscriber(), Some(resume), None);

        assert_eq!(subscription.resumed, goes_on);
    }

    /// A rebind takes the subscription over, and the drop of the stream it
    /// replaced starts no grace.
    #[tokio::test]
    async fn a_rebind_outlives_the_stream_it_replaced() {
        let (gone_tx, mut gone) = unbounded_channel();
        let mut log = EventLog::new(&settings(), gone_tx);
        let first = log.attach(subscriber(), None, None);
        let id = first.id.clone();

        let again = log.attach(subscriber(), None, Some(id.clone()));
        drop(first);
        log.gone(&gone.recv().await.unwrap());

        assert_eq!(again.id, id);
        assert_eq!(log.clients().len(), 1);
        assert_eq!(log.next_expiry(), None);
    }

    /// The feed is full with the `Clients` it joined with and the titles,
    /// yet the end still gets through.
    #[tokio::test]
    async fn the_end_reaches_a_subscriber_whose_feed_is_full() {
        let mut log = log();
        let mut full = log.attach(subscriber(), None, None);
        titled(&mut log, CAPACITY as u64 - 1);

        log.end(EndReason::Completed, SessionTotals::default());
        drop(log);

        catch_up(&mut full).await;
        let read: Vec<Sequenced> = full.events.collect().await;
        assert_eq!(read.len(), CAPACITY + END_SLOT);
        assert!(
            matches!(
                read.last().map(|event| &event.event),
                Some(SessionEvent::SessionEnded { .. })
            ),
            "{read:?}"
        );
    }

    #[test_case(false ; "by_count")]
    #[test_case(true ; "by_bytes")]
    fn the_log_keeps_only_a_tail_within_its_budget(by_bytes: bool) {
        let mut one = log();
        titled(&mut one, 1);
        let settings = if by_bytes {
            HostSettings {
                retained_events: usize::MAX,
                retained_bytes: one.tail_bytes * RETAINED,
                ..settings()
            }
        } else {
            settings()
        };
        let mut log = EventLog::new(&settings, unbounded_channel().0);

        titled(&mut log, TITLES);

        let replayed = |seq| {
            log.after(Seq(seq))
                .map(|events| events.iter().map(|event| event.seq).collect::<Vec<_>>())
        };
        let kept: Vec<Seq> = (EVICTED + 1..=TITLES).map(Seq).collect();
        assert_eq!(replayed(EVICTED), Some(kept));
        assert_eq!(replayed(EVICTED - 1), None);
    }

    fn fold(events: impl IntoIterator<Item = Sequenced>) -> SessionView {
        let mut view = SessionView::default();
        for event in events {
            view.apply(&event);
        }
        view
    }

    #[test_case(Fixture::BackgroundWake ; "background_wake")]
    #[test_case(Fixture::Subagent ; "subagent")]
    #[test_case(Fixture::RetryMidStream ; "retry_mid_stream")]
    #[test_case(Fixture::Cancel ; "cancel")]
    fn the_prefix_folds_to_the_view_it_was_built_from(fixture: Fixture) {
        let view = fold(load(fixture));
        for piece_bytes in [0, PIECE_BYTES] {
            assert_eq!(fold(prefix_in(piece_bytes, &view, Seq(0))), view);
        }
    }

    /// Whatever the size of the pieces, the root and a subagent keep their messages and
    /// the calls these name. Some stored transcripts name two messages alike.
    #[test]
    fn a_prefix_in_pieces_folds_to_the_view_it_was_built_from() {
        let message = (0..MESSAGE_IDS, 0..MAX_TEXT, any::<bool>(), any::<bool>());
        let steps = (vec(message, 0..MAX_MESSAGES), 0..MAX_PIECE);
        let outcome = body_runner(CASES).run(&steps, |(messages, piece_bytes)| {
            let mut events = vec![at_root(announced())];
            let mut has_twins = false;
            let mut ids = HashSet::new();
            for (nth, (id, length, calls, of_child)) in messages.into_iter().enumerate() {
                let origin = of_child.then(child);
                has_twins |= !ids.insert((id, of_child));
                let call = format!("{CALL}-{nth}");
                let mut content = vec![ContentBlock::Text {
                    text: PART.repeat(length),
                }];
                if calls {
                    content.push(ContentBlock::tool_use(&call, TOOL, Value::Null));
                }
                let told = CommittedMessage {
                    id: MessageId(id.to_string()),
                    message: Message {
                        role: Role::Assistant,
                        content,
                        ..Message::default()
                    }
                    .into(),
                };
                events.push(at(origin.as_ref(), SessionEvent::MessageCommitted(told)));
                if calls {
                    let call = ToolCall {
                        id: ToolCallId(call),
                        ..settled_call()
                    };
                    events.push(at(origin.as_ref(), SessionEvent::ToolCall { call }));
                }
            }
            let view = fold(events);

            let prefix = prefix_in(piece_bytes, &view, Seq(0));

            for told in &prefix {
                let SessionEvent::HistoryReset { messages, .. } = &told.event else {
                    continue;
                };
                let bytes: usize = messages.iter().map(wire_bytes).sum();
                prop_assert!(messages.len() <= 1 || bytes <= piece_bytes || has_twins);
            }
            prop_assert_eq!(fold(prefix), view);
            Ok(())
        });
        outcome.unwrap();
    }

    fn plain(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn at(origin: Option<&Origin>, event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(0),
            origin: origin.cloned(),
            by: None,
            event,
        }
    }

    fn at_root(event: SessionEvent) -> Sequenced {
        at(None, event)
    }

    fn at_child(event: SessionEvent) -> Sequenced {
        at(Some(&child()), event)
    }

    fn task_forgotten(part: Option<&str>) -> SessionEvent {
        SessionEvent::TaskForgotten {
            call: ToolCallId(CALL.into()),
            part: part.map(str::to_owned),
        }
    }

    /// No recorded trajectory has any of these.
    #[test_case(SessionEvent::Cwd { cwd: TITLE.into() } ; "folder")]
    #[test_case(checked_out() ; "location")]
    #[test_case(SessionEvent::Draft { text: TITLE.into(), writers: Some(DraftWriters::Agent) } ; "draft")]
    #[test_case(SessionEvent::PlanFile { path: Some(TITLE.into()), shown: true } ; "plan_file")]
    #[test_case(SessionEvent::PlanOffer { offer: PlanOffer::Open { text: TITLE.into() } } ; "plan_offer")]
    #[test_case(SessionEvent::Mcp { servers: vec![mcp_server()], error: None } ; "mcp_servers")]
    #[test_case(SessionEvent::Mcp { servers: Vec::new(), error: Some(TITLE.into()) } ; "mcp_error_alone")]
    #[test_case(SessionEvent::Spend { models: vec![SpentOn { model: TITLE.into(), spent: SessionTotals::default() }] } ; "spend")]
    #[test_case(SessionEvent::Models(ModelList { is_loading: true, ..ModelList::default() }) ; "models_to_come")]
    #[test_case(SessionEvent::Inbox { messages: vec![Unread { id: QueueItemId(CALL.into()), text: TITLE.into() }] } ; "inbox")]
    #[test_case(SessionEvent::Quota { providers: vec![ProviderQuota { provider: TITLE.into(), provider_name: None, state: QuotaState::Loading }] } ; "quota")]
    #[test_case(SessionEvent::PermissionRules(PermissionRules { rules: Vec::new(), project_read_only: false, error: None }) ; "no_permission_rules")]
    #[test_case(task_forgotten(None) ; "forgotten_task")]
    #[test_case(task_forgotten(Some(PART)) ; "forgotten_part")]
    fn the_prefix_keeps_what_a_client_set(set: SessionEvent) {
        let view = fold([at_root(set)]);
        assert_ne!(view, SessionView::default());
        assert_eq!(fold(prefix(&view, Seq(0))), view);
    }

    fn checked_out() -> SessionEvent {
        SessionEvent::Location(Location {
            folder: TITLE.into(),
            branch: Some(PART.into()),
        })
    }

    fn mcp_server() -> McpServer {
        McpServer {
            name: TITLE.into(),
            status: McpStatus::NeedsAuth,
            transport: Some(TOOL.into()),
        }
    }

    fn shell(update: ShellUpdate) -> Sequenced {
        at_root(SessionEvent::Shell {
            id: ShellId(CALL.into()),
            update,
        })
    }

    fn said(id: &str) -> Sequenced {
        at_root(SessionEvent::MessageCommitted(CommittedMessage {
            id: MessageId(id.into()),
            message: Message::user(TITLE.into()).into(),
        }))
    }

    fn cut_through(id: &str) -> Sequenced {
        at_root(SessionEvent::HistoryReset {
            keep_through: Some(MessageId(id.into())),
            messages: Vec::new(),
        })
    }

    /// Wherever a client joins, it has the commands of one that was there all
    /// along, also after the resets that let go of some. A cut leaves one that
    /// still runs.
    #[test_case(None, PART, 1 ; "ahead_of_a_message_that_stays")]
    #[test_case(Some(PART), PART, 1 ; "behind_the_last_that_stays")]
    #[test_case(Some(OTHER_PART), PART, 0 ; "behind_one_that_went")]
    fn a_late_client_has_the_shell_commands_of_the_live_one(
        after: Option<&str>,
        cut: &str,
        left_once_ended: usize,
    ) {
        let started = ShellUpdate::Started {
            command: TOOL.into(),
            hide_from_model: true,
            after: after.map(|id| MessageId(id.into())),
        };
        let printed = || ShellUpdate::Output {
            delta: TITLE.into(),
        };
        let ended = ShellUpdate::Ended(ShellEnd {
            status: ToolStatus::Error,
            message: Some(TITLE.into()),
        });
        let ran = [started, printed(), printed(), ended].map(shell);
        for told_ahead in 1..=ran.len() {
            let mut events = vec![said(PART), said(OTHER_PART)];
            events.extend_from_slice(&ran[..told_ahead]);
            events.push(cut_through(cut));
            events.extend_from_slice(&ran[told_ahead..]);
            let live = fold(events.clone());
            let left = if told_ahead < ran.len() {
                1
            } else {
                left_once_ended
            };
            assert_eq!(live.shells.len(), left);

            for joined in 0..=events.len() {
                let (before, after) = events.split_at(joined);
                let caught_up = prefix(&fold(before.to_vec()), Seq(0));
                let attached = fold(caught_up.into_iter().chain(after.to_vec()));
                assert_eq!(
                    attached, live,
                    "cut after {told_ahead}, joined after {joined}"
                );
            }
        }
    }

    fn window_opened(win: &str) -> SessionEvent {
        SessionEvent::Ui(UiEvent::Open {
            win: WinId(win.into()),
            to: Some(SubscriptionId(CLIENT.into())),
            focus: true,
            keys: Vec::new(),
            bound: Vec::new(),
            config: FloatConfig::default(),
            lines: vec![plain(TITLE), plain(TOOL)],
            cursor: None,
        })
    }

    /// Wherever a client joins, it has the windows of one that was there all along,
    /// and hears of each once.
    #[test]
    fn a_late_client_has_the_windows_of_the_live_one() {
        let changed = |body, cursor| {
            SessionEvent::Ui(UiEvent::Change {
                win: WinId(PART.into()),
                bound: None,
                config: Some(FloatConfig {
                    title: TITLE.into(),
                    ..FloatConfig::default()
                }),
                body,
                cursor,
            })
        };
        let spliced = ToolBodyPatch::Splice {
            head: 0,
            start: 1,
            end: 2,
            lines: vec![plain(TITLE), plain(TITLE)],
        };
        let events = [
            window_opened(PART),
            window_opened(OTHER_PART),
            changed(Some(spliced), Some(2)),
            SessionEvent::Ui(UiEvent::Close {
                win: WinId(OTHER_PART.into()),
            }),
            changed(None, None),
        ]
        .map(at_root);
        let live = fold(events.clone());
        assert_eq!(live.ui.len(), 1);

        for joined in 0..=events.len() {
            let (before, after) = events.split_at(joined);
            let had = fold(before.to_vec());
            let caught_up = prefix(&had, Seq(0));
            let is_window = |told: &&Sequenced| matches!(told.event, SessionEvent::Ui(_));
            assert_eq!(caught_up.iter().filter(is_window).count(), had.ui.len());
            let attached = fold(caught_up.into_iter().chain(after.to_vec()));
            assert_eq!(attached, live, "joined after {joined} events");
        }
    }

    /// The same for the lists to pick from, what a plugin waits for, and its hints.
    #[test]
    fn a_late_client_has_what_else_plugins_show_and_ask() {
        let list = PickList {
            title: TITLE.into(),
            ..PickList::default()
        };
        let changed = PickPatch {
            notice: Some(TOOL.into()),
            ..PickPatch::default()
        };
        let asked = |call: &str| UiEvent::Call {
            call: UiCallId(call.into()),
            to: SubscriptionId(CLIENT.into()),
            ask: UiAsk::ShowTask { task: CALL.into() },
        };
        let hinted = |hint: &str| {
            UiEvent::Lists(UiLists {
                hints: vec![(hint.into(), TITLE.into())],
                ..UiLists::default()
            })
        };
        let events = [
            hinted(TITLE),
            UiEvent::Pick {
                win: WinId(PART.into()),
                to: None,
                list,
            },
            asked(PART),
            asked(OTHER_PART),
            UiEvent::PickChange {
                win: WinId(PART.into()),
                patch: changed,
            },
            UiEvent::CallOver {
                call: UiCallId(PART.into()),
                failed: None,
            },
            hinted(TOOL),
        ]
        .map(|event| at_root(SessionEvent::Ui(event)));
        let live = fold(events.clone());
        assert_eq!((live.picks.len(), live.ui_calls.len()), (1, 1));

        for joined in 0..=events.len() {
            let (before, after) = events.split_at(joined);
            let caught_up = prefix(&fold(before.to_vec()), Seq(0));
            let attached = fold(caught_up.into_iter().chain(after.to_vec()));
            assert_eq!(attached, live, "joined after {joined} events");
        }
    }

    /// A host that starts anew has a log of its own, and no plugin of it knows the
    /// windows of the last one.
    #[tokio::test]
    async fn no_window_outlives_the_epoch_of_its_log() {
        let mut before = log();
        before.publish(None, None, window_opened(PART));
        let resume = ResumePoint {
            epoch: before.epoch.clone(),
            seq: before.head,
        };

        let subscription = log().attach(subscriber(), Some(resume), None);

        assert!(!subscription.resumed);
        let told: Vec<_> = subscription.events.collect().await;
        assert!(fold(told).ui.is_empty());
    }

    /// The list of sessions sorts by it. A clock in a window ticks each second, and a
    /// checkout is news to every session of the folder at once.
    #[test_case(window_opened(PART) ; "a_window")]
    #[test_case(checked_out() ; "a_checkout")]
    fn what_is_no_work_makes_no_session_younger(event: SessionEvent) {
        let mut log = log();
        log.updated_at = 0;
        log.publish(None, None, event);
        assert_eq!(log.updated_at(), 0);
        titled(&mut log, 1);
        assert_ne!(log.updated_at(), 0);
    }

    /// A client that attaches meanwhile hears the prompt's end by the run too.
    #[test]
    fn the_prefix_keeps_the_prompt_that_joined_a_woken_run() {
        let item = QueueItemId(TITLE.into());
        let view = fold([
            at_root(SessionEvent::RunStarted {
                run: RunId(CALL.into()),
                cause: RunCause::Wake,
            }),
            at_root(SessionEvent::Steered {
                kind: SteerKind::Interrupted,
                text: TITLE.into(),
                item: Some(item.clone()),
            }),
        ]);
        assert_eq!(view.root.runs[0].cause.items(), [item]);
        assert_eq!(fold(prefix(&view, Seq(0))), view);
    }

    /// Whoever attaches ahead of the woken run knows that it is to come.
    #[test]
    fn the_prefix_tells_of_a_wake_that_is_due() {
        let view = fold([
            at_root(SessionEvent::RunStarted {
                run: RunId(CALL.into()),
                cause: RunCause::Wake,
            }),
            at_root(SessionEvent::Background {
                tasks: Vec::new(),
                wakes: true,
            }),
        ]);
        assert!(view.wakes);
        assert_eq!(fold(prefix(&view, Seq(0))), view);
    }

    fn child_said() -> Sequenced {
        at_child(SessionEvent::ToolCall {
            call: settled_call(),
        })
    }

    fn reported() -> Sequenced {
        at_root(SessionEvent::ToolCall { call: ended_call() })
    }

    /// Whatever comes late, no client lists the task again: neither one that
    /// was there all along nor one that attached at any point.
    #[test_case(vec![reported(), at_root(announced()), child_said(), at_root(task_forgotten(None))] ; "in_order")]
    #[test_case(vec![at_root(announced()), at_root(task_forgotten(None)), child_said(), reported()] ; "ahead_of_the_child_and_the_report")]
    #[test_case(vec![reported(), at_root(task_forgotten(None)), at_root(announced()), child_said()] ; "ahead_of_the_subagent")]
    #[test_case(vec![at_root(task_forgotten(None)), at_root(announced()), child_said(), reported()] ; "ahead_of_everything")]
    #[test_case(
        vec![reported(), at_root(task_forgotten(None)), at_root(reset()), at_root(announced()), child_said(), reported()]
        ; "with_the_call_cut_by_a_reset"
    )]
    fn a_forgotten_task_is_never_listed_again(events: Vec<Sequenced>) {
        let live = fold(events.clone());
        assert!(live.is_forgotten(&ToolCallId(CALL.into()), None));
        assert!(live.subagents.is_empty(), "{:?}", live.subagents);
        assert!(live.children.is_empty(), "{:?}", live.children);

        for joined in 0..=events.len() {
            let (before, after) = events.split_at(joined);
            let caught_up = prefix(&fold(before.to_vec()), Seq(0));
            let attached = fold(caught_up.into_iter().chain(after.to_vec()));
            assert_eq!(attached, live, "joined after {joined} events");
        }
    }

    fn output_of(event: &SessionEvent) -> Option<Arc<ToolOutput>> {
        match event {
            SessionEvent::ToolCall { call } => call.output.clone(),
            _ => None,
        }
    }

    fn moved_call() -> ToolCall {
        ToolCall {
            id: ToolCallId(CALL.into()),
            tool: TOOL.into(),
            status: ToolStatus::Done,
            summary: Some(TITLE.into()),
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: true,
            parts: [PART, OTHER_PART]
                .map(|id| ToolPart {
                    id: id.into(),
                    name: TITLE.into(),
                    tool: TOOL.into(),
                    status: ToolStatus::Running,
                })
                .into(),
            output: None,
            header: Some(plain(TITLE)),
            duration_ms: Some(DURATION_MS),
            moved_at: Some(MOVED_AT),
            ended_at: None,
        }
    }

    fn settled_call() -> ToolCall {
        ToolCall {
            id: ToolCallId(SETTLED_CALL.into()),
            backgrounded: false,
            ..moved_call()
        }
    }

    fn ended_call() -> ToolCall {
        ToolCall {
            backgrounded: false,
            ended_at: Some(MOVED_AT),
            ..moved_call()
        }
    }

    fn reset() -> SessionEvent {
        SessionEvent::HistoryReset {
            keep_through: None,
            messages: Vec::new(),
        }
    }

    fn announced() -> SessionEvent {
        SessionEvent::Subagent {
            origin: child(),
            name: TITLE.into(),
            prompt: None,
            model: None,
            parent_call: None,
            options: None,
            started_at: 0,
            context_tokens: None,
            ended: None,
            plugin: Some(TOOL.into()),
        }
    }

    fn part_body(part: &str, body: ToolBodyPatch) -> SessionEvent {
        SessionEvent::PartBody {
            call: ToolCallId(CALL.into()),
            part: part.into(),
            body,
        }
    }

    /// No recorded trajectory moves a call with parts, nor names a plugin.
    #[test_case(None ; "of_the_root")]
    #[test_case(Some(child()) ; "of_a_subagent")]
    fn the_prefix_keeps_part_bodies_and_owners(origin: Option<Origin>) {
        let started = |part| {
            part_body(
                part,
                ToolBodyPatch::Replace {
                    head: 1,
                    lines: vec![plain(TITLE)],
                },
            )
        };
        let grown = ToolBodyPatch::Append {
            lines: vec![plain(TOOL)],
        };
        let of_call = [
            SessionEvent::ToolCall { call: moved_call() },
            started(PART),
            started(OTHER_PART),
            part_body(PART, grown),
        ];
        let events = once((None, announced()))
            .chain(of_call.map(|event| (origin.as_ref(), event)))
            .map(|(origin, event)| at(origin, event));

        let view = fold(events);

        let calls = &view.thread(origin.as_ref()).unwrap().calls;
        assert_eq!(calls[&ToolCallId(CALL.into())].part_bodies.len(), 2);
        assert_eq!(fold(prefix(&view, Seq(0))), view);
    }

    /// Whatever a tool does to a body, its clients have what the host last told:
    /// one that was there from the start, and one that joins in the middle. No
    /// patch is much longer than the body.
    #[test]
    fn patches_fold_to_the_body_the_host_has() {
        let steps = (vec(body_edit(), 1..MAX_EDITS), any::<Index>());
        let outcome = body_runner(CASES).run(&steps, |(edits, joins)| {
            let body = |view: &SessionView| {
                let calls = &view.root.calls;
                calls[&ToolCallId(CALL.into())].body.clone()
            };
            let (mut live, started) = LiveBody::start(CALL);
            let mut views = vec![fold(started.into_iter().map(at_root))];
            let joins = joins.index(edits.len());
            for (step, edit) in edits.into_iter().enumerate() {
                if step == joins {
                    views.push(fold(prefix(&views[0], Seq(0))));
                }
                let told: Vec<_> = live.edit(edit).into_iter().map(at_root).collect();
                for event in &told {
                    views.iter_mut().for_each(|view| view.apply(event));
                    if let SessionEvent::ToolBody { call, .. } = &event.event {
                        let whole = at_root(SessionEvent::ToolBody {
                            call: call.clone(),
                            body: whole(&body(&views[0]).unwrap()),
                        });
                        prop_assert!(wire_bytes(event) <= wire_bytes(&whole) + RANGE_BYTES);
                    }
                }
                for view in &views {
                    prop_assert_eq!(body(view), live.told().cloned());
                }
            }
            Ok(())
        });
        outcome.unwrap();
    }

    /// A client that attached before a reset and one that attached after it
    /// hold the same calls, then and after the next one.
    #[test]
    fn a_view_from_the_prefix_prunes_calls_as_the_live_one() {
        let moved = SessionEvent::ToolCall { call: moved_call() };
        let settled = SessionEvent::ToolCall {
            call: settled_call(),
        };

        let mut live = fold([moved, settled, reset()].map(at_root));
        let mut attached = fold(prefix(&live, Seq(0)));
        assert_eq!(attached, live);
        let left: Vec<&str> = live.root.calls.keys().map(|id| id.0.as_str()).collect();
        assert_eq!(left, [CALL]);

        for event in [reported(), at_root(reset())] {
            live.apply(&event);
            attached.apply(&event);
        }
        assert_eq!(attached, live);
        assert!(live.root.calls.is_empty());
    }

    fn child() -> Origin {
        Origin {
            parent_tool_call: ToolCallId(CALL.into()),
            child: SessionId(CHILD.into()),
            depth: 1,
        }
    }
}
