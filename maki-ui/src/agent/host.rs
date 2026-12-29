//! The tab's end of its session on the host. The host queues, batches,
//! steers, dispatches and cancels the tab's runs, see [`TabQueue`], and
//! this hands the tab every event the host publishes, in order, as any other
//! client gets it. What no such event carries yet the tab reads off the
//! runtime's own events, which come on the tab's stream and of which the host
//! folds a copy.
//!
//! [`TabQueue`]: super::shared_queue::TabQueue

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::{pending, ready};
use std::mem;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};

use futures::future::{Fuse, FusedFuture};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use maki_acp::is_unanswered;
use maki_agent::command::{COMMAND_PREFIX, COMPACT_NAME};
use maki_agent::{AgentEvent, Envelope, EventStreamGuard};
use maki_lua::MoveOutcome;
use maki_protocol::{
    ApiError, Ask, AskId, AskResolver, BtwId, BtwUpdate, Command, CommandKey, ConfigChange,
    DropReason, Failure, FailureKind, LogEpoch, MessageId, Mode, Origin, PermissionAsk,
    QueueItemId, RejectCode, ResumePoint, RunEnd, RunOutcome, RunRecord, Seq, Sequenced,
    SessionConfig, SessionEvent, SessionTotals, SessionView, Subscription, SubscriptionId,
    ToolBodyPatch, splice_lines,
};
use maki_providers::Role;
use maki_providers::provider::BoxFuture;
use maki_server::persist::Recorder;
use maki_server::{LocalSession, WRITER_DRAIN};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::{Instant, sleep_until, timeout};

use super::port::{Acked, SessionPort};
use super::shared_queue::{Asked, Drain, Posted, QueueFeed, mint_key};
use crate::animation::SPINNER_FRAME;

pub(super) const DROPPED: &str = "Not sent";
const UNRUN: &str = "The session ended before this was seen to run";
const HOST_RESTARTED: &str = "the host restarted in the middle of the run";
const MAY_HAVE_RUN: &str = "the host restarted, and it may have run";
pub(super) const DROPPED_ON: &str = "dropped on";
const STOP: &str = "The stop";
const ANSWER: &str = "The answer";
const MAY_BE_LOST: &str = "may not have reached the host";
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

/// An event of the session, as the host published it.
pub(crate) struct Told {
    pub(crate) event: Sequenced,
    /// The tab's own id of the root run that starts here. `None` for one the
    /// host started, and on any other event.
    pub(crate) run: Option<u64>,
}

/// A session as its host's fold has it, in place of the events that led there.
pub(crate) struct Resync {
    pub(crate) view: Box<SessionView>,
    /// The tab's own id of the last root run, as in [`Told::run`].
    pub(crate) run: Option<u64>,
    /// The tab just attached, so it drew all this from the session file.
    pub(crate) attached: bool,
    /// Nothing runs any more, and the end of the last run comes right behind
    /// this, since the tab was in a run it never saw end.
    pub(crate) missed_end: bool,
    /// The last rewind the host took from the tab, by its command. This may have
    /// swallowed how it ended.
    pub(crate) rewind_taken: Option<CommandKey>,
}

/// What the host says, in the order it says it.
pub(crate) enum HostUpdate {
    /// One event of the session.
    Session(Box<Told>),
    /// A catch-up the host rebuilt from its fold.
    Resync(Resync),
    /// The run the tab knows as `run_id` ended and nothing is left to run.
    /// `None` for one another client or the host started.
    Drained { run_id: Option<u64> },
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
    /// heard of it. What the rest measures, `None` for a session whose file is on
    /// another host, which tells it right behind the cut.
    Rewound { context_size: Option<u32> },
    /// The host took the tab's rewind. Its word of the cut follows, unless a
    /// catch-up swallowed it.
    RewindTaken(CommandKey),
    /// Another client cut the session.
    CutElsewhere,
    /// The host refused the tab's rewind, or the agent skipped it, so
    /// nothing was cut.
    RewindSkipped { message: String },
    /// The tab's rewind never got to the host, or to one that restarted since. Then only
    /// what the tab was told since says whether that cut.
    RewindLost { key: CommandKey, message: String },
    /// The host asks the user about a call of the session, or of the
    /// subagent the call `subagent` opened, and waits on its answer.
    Ask {
        id: AskId,
        subagent: Option<String>,
        permission: Box<PermissionAsk>,
    },
    /// The host asks the user something else, which a plugin or the binary asks for a
    /// session of this process.
    Form { id: AskId, ask: Ask },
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
    /// No run will take the item: the host refused it, or it dropped while the
    /// tab was behind. `note` says so when the user still waited on it, unless
    /// a run may yet take it.
    ItemGone {
        item: QueueItemId,
        note: Option<String>,
    },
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
    /// Whether the tab gets a copy of the deltas too, for the tests that feed
    /// it nothing else. In production it only draws them from the host's stream.
    #[cfg(test)]
    copies_deltas: Arc<AtomicBool>,
}

/// Where the events of the runs from `runs_from` on go besides the tab.
struct Route {
    runs_from: u64,
    /// Dropped once the session's last word came through, which ends its
    /// events after every copy before.
    feed: Option<EventStreamGuard>,
}

impl Default for TabStream {
    fn default() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            routes: Arc::default(),
            #[cfg(test)]
            copies_deltas: Arc::new(AtomicBool::new(true)),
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
    pub(super) fn route(&self, runs_from: u64, feed: EventStreamGuard) {
        self.routes().push(Route {
            runs_from,
            feed: Some(feed),
        });
    }

    #[cfg(test)]
    fn copies_deltas(&self) -> bool {
        self.copies_deltas.load(Ordering::Relaxed)
    }

    #[cfg(not(test))]
    fn copies_deltas(&self) -> bool {
        false
    }

    /// As in production, from here on.
    #[cfg(test)]
    pub(super) fn keep_deltas_from_the_tab(&self) {
        self.copies_deltas.store(false, Ordering::Relaxed);
    }

    /// A call the session moved can still end. So its route goes on claiming its runs, or
    /// the session before would get them, until no older one is open.
    fn unroute(&self, runs_from: u64) {
        let mut routes = self.routes();
        let closed = routes.iter_mut().filter(|it| it.runs_from == runs_from);
        closed.for_each(|route| route.feed = None);
        let open = routes.iter().position(|route| route.feed.is_some());
        let over = open.unwrap_or(routes.len());
        routes.drain(..over);
    }

    /// The session's copy follows the tab's, so the tab has it by the time the
    /// host tells what it led to. Deltas come by the thousand and go to the
    /// session alone, uncopied. So does a session's own last word, which ends
    /// its events.
    fn pass_on(&self, envelope: Envelope, tab: &UnboundedSender<Envelope>) {
        let run_id = envelope.run_id;
        if envelope.closes_stream() {
            self.unroute(run_id);
            // The model of the tab has to know what came too late for the host.
            #[cfg(test)]
            if !self.copies_deltas() {
                let _ = tab.send(envelope);
            }
            return;
        }
        let feed = route_of(&self.routes(), run_id)
            .and_then(|route| Some(route.feed.as_ref()?.sender(run_id)));
        let Some(feed) = feed else {
            let _ = tab.send(envelope);
            return;
        };
        let for_session = if !self.copies_deltas() && is_delta(&envelope.event) {
            envelope
        } else {
            let copy = envelope.duplicate();
            let _ = tab.send(envelope);
            copy
        };
        let _ = feed.send_envelope(for_session);
    }
}

fn is_delta(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TextDelta { .. }
            | AgentEvent::ThinkingDelta { .. }
            | AgentEvent::ProgressUpdate { .. }
    )
}

/// What live bodies gained since the tab last heard of any. A chatty tool
/// writes far faster than its row paints, and each patch the tab gets costs it
/// a wake and a frame, so they reach it merged and once per frame.
#[derive(Default)]
struct LiveBodies {
    held: Vec<Sequenced>,
    /// When the tab may hear of one again.
    due: Option<Instant>,
}

impl LiveBodies {
    /// `true` once the tab may hear of them. A patch counts the lines of the
    /// body as the last one left it, so it joins that one or goes behind it.
    fn hold(&mut self, mut told: Sequenced) -> bool {
        let last = self
            .held
            .iter_mut()
            .rfind(|held| change_same_body(held, &told));
        if !last.is_some_and(|held| merge(held, &mut told)) {
            self.held.push(told);
        }
        self.due.is_none_or(|due| due <= Instant::now())
    }

    async fn due(&self) {
        match self.due {
            Some(due) if !self.held.is_empty() => sleep_until(due).await,
            _ => pending().await,
        }
    }

    fn take(&mut self) -> Vec<Sequenced> {
        if !self.held.is_empty() {
            self.due = Some(Instant::now() + SPINNER_FRAME);
        }
        mem::take(&mut self.held)
    }
}

fn is_live_body(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::ToolBody { .. } | SessionEvent::PartBody { .. }
    )
}

fn change_same_body(held: &Sequenced, next: &Sequenced) -> bool {
    held.origin == next.origin
        && match (&held.event, &next.event) {
            (
                SessionEvent::ToolBody { call, .. },
                SessionEvent::ToolBody {
                    call: next_call, ..
                },
            ) => call == next_call,
            (
                SessionEvent::PartBody { call, part, .. },
                SessionEvent::PartBody {
                    call: next_call,
                    part: next_part,
                    ..
                },
            ) => (call, part) == (next_call, next_part),
            _ => false,
        }
}

fn patch_of(told: &mut Sequenced) -> Option<&mut ToolBodyPatch> {
    match &mut told.event {
        SessionEvent::ToolBody { body, .. } | SessionEvent::PartBody { body, .. } => Some(body),
        _ => None,
    }
}

/// Takes `next` into `held`, a patch to the same body. `false`, with both left
/// as they were, when no one patch says the two.
fn merge(held: &mut Sequenced, next: &mut Sequenced) -> bool {
    let (Some(held), Some(next)) = (patch_of(held), patch_of(next)) else {
        return false;
    };
    match (held, next) {
        // No fold reads one.
        (_, ToolBodyPatch::Unknown(_)) => {}
        (
            ToolBodyPatch::Append { lines } | ToolBodyPatch::Replace { lines, .. },
            ToolBodyPatch::Append { lines: more },
        ) => lines.append(more),
        (
            ToolBodyPatch::Replace { head, lines },
            ToolBodyPatch::Splice {
                head: next_head,
                start,
                end,
                lines: more,
            },
        ) => {
            *head = *next_head;
            splice_lines(lines, *start, *end, mem::take(more));
        }
        (
            ToolBodyPatch::Splice {
                head,
                start,
                end,
                lines,
            },
            ToolBodyPatch::Splice {
                head: next_head,
                start: next_start,
                end: next_end,
                lines: more,
            },
        ) => {
            let added = u32::try_from(lines.len()).unwrap_or(u32::MAX);
            let lines_end = start.saturating_add(added);
            // The lines between two ranges apart are in neither patch.
            if *next_start > lines_end || *next_end < *start {
                return false;
            }
            splice_lines(
                lines,
                next_start.saturating_sub(*start),
                *next_end - *start,
                mem::take(more),
            );
            *head = *next_head;
            *end = end.saturating_add(next_end.saturating_sub(lines_end));
            *start = (*start).min(*next_start);
        }
        (held, next @ ToolBodyPatch::Replace { .. }) | (held @ ToolBodyPatch::Unknown(_), next) => {
            mem::swap(held, next)
        }
        // An append says nothing of how long the body was.
        _ => return false,
    }
    true
}

/// The session run `run_id` belongs to: the last one whose runs start no
/// later.
fn route_of(routes: &[Route], run_id: u64) -> Option<&Route> {
    routes.iter().rev().find(|route| route.runs_from <= run_id)
}

/// What the runtime of a session in this process says. The tab reads it first and hands
/// the session its copy.
struct Tap {
    stream: TabStream,
    tab: UnboundedSender<Envelope>,
    runs_from: u64,
    /// The stream, once the host before let go of it.
    held: Option<OwnedMutexGuard<UnboundedReceiver<Envelope>>>,
}

impl Tap {
    async fn pass_on(&mut self) -> Infallible {
        let held = match self.held.take() {
            Some(held) => held,
            None => Arc::clone(&self.stream.rx).lock_owned().await,
        };
        let held = self.held.insert(held);
        while let Some(envelope) = held.recv().await {
            self.stream.pass_on(envelope, &self.tab);
        }
        pending().await
    }

    /// The session is over, so the next host reads on.
    fn let_go(mut self) {
        if let Some(mut held) = self.held.take() {
            #[expect(
                clippy::disallowed_methods,
                reason = "runs on a tokio worker, which has a parker of its own"
            )]
            while let Ok(envelope) = held.try_recv() {
                self.stream.pass_on(envelope, &self.tab);
            }
        }
        self.stream.unroute(self.runs_from);
    }
}

pub(super) struct TabHost {
    /// `None` for a session on another host.
    tap: Option<Tap>,
    /// Where the WP2 harness waits for the drain of its own runs.
    #[cfg(test)]
    drains: UnboundedSender<Envelope>,
    /// The session as its host stores it. Sealed for one on another host.
    saved: Recorder,
    queue: QueueFeed,
    posted: UnboundedReceiver<Posted>,
    /// Pipelined, so the stream is read while the host answers.
    acks: FuturesUnordered<BoxFuture<'static, (Asked, Acked)>>,
    /// The answers ahead of the events that tell what they mean.
    early: Vec<(Asked, Acked)>,
    /// What the host took, of which all events are read once nothing else is left to read.
    taken: Vec<QueueItemId>,
    updates: UnboundedSender<HostUpdate>,
    /// This tab's subscriptions, which name what it caused. A stream lost for
    /// longer than the host's grace comes back under a new one, and what the
    /// tab asked for before still comes under the old.
    own: Vec<SubscriptionId>,
    /// The settings the host announced last.
    config: Option<SessionConfig>,
    /// The end of the last summary in the transcript, as the tab was told. What that took
    /// may have run, and no message says so any more.
    summary: Option<MessageId>,
    /// Who is attached, by subscription, to say who changed or answered what.
    clients: HashMap<SubscriptionId, String>,
    /// What is read now was rebuilt from the host's fold, so it happened
    /// before and names no news.
    replaying: bool,
    /// The catch-up after a subscribe, until it completes.
    catch_up: Option<CatchUp>,
    bodies: LiveBodies,
    /// The last rewind the host took from the tab.
    rewind_taken: Option<CommandKey>,
}

impl TabHost {
    pub(super) fn new(
        (stream, agent_tx): (TabStream, UnboundedSender<Envelope>),
        saved: Recorder,
        (queue, posted): (QueueFeed, UnboundedReceiver<Posted>),
        runs_from: u64,
        updates: UnboundedSender<HostUpdate>,
    ) -> Self {
        let mut host = Self::remote((queue, posted), updates);
        #[cfg(test)]
        {
            host.drains = agent_tx.clone();
        }
        host.saved = saved;
        host.tap = Some(Tap {
            stream,
            tab: agent_tx,
            runs_from,
            held: None,
        });
        host
    }

    /// For a session another process runs and stores.
    pub(super) fn remote(
        (queue, posted): (QueueFeed, UnboundedReceiver<Posted>),
        updates: UnboundedSender<HostUpdate>,
    ) -> Self {
        Self {
            tap: None,
            #[cfg(test)]
            drains: unbounded_channel().0,
            saved: Recorder::default(),
            queue,
            posted,
            acks: FuturesUnordered::new(),
            early: Vec::new(),
            taken: Vec::new(),
            updates,
            own: Vec::new(),
            config: None,
            summary: None,
            clients: HashMap::new(),
            replaying: false,
            catch_up: Some(CatchUp::attaching()),
            bodies: LiveBodies::default(),
            rewind_taken: None,
        }
    }

    /// Serves a session of this process until it ended, which only teardown does: Esc
    /// ends a run, never the session. After a session swap the old host holds the
    /// stream until its own session ended, so this one waits for it, and
    /// whichever reads it hands each event to the session it belongs to.
    ///
    /// The session is on disk once it ended. One whose host died without a word
    /// is stored here instead.
    pub(super) async fn serve(mut self, session: Arc<LocalSession>, subscription: Subscription) {
        let mut tap = self.tap.take();
        let ended = tokio::select! {
            biased;
            never = spoken(tap.as_mut()) => match never {},
            ended = self.listen(&*session, subscription) => ended,
        };
        // Ahead of the write below, so the next host reads on.
        if let Some(tap) = tap {
            tap.let_go();
        }
        self.saved.close();
        if let Some(flushed) = self.saved.flush().filter(|_| !ended) {
            let _ = timeout(WRITER_DRAIN, flushed).await;
        }
    }

    /// Follows the session until its stream is over for good. `true` if the session said
    /// that it ended. A stream that ends without that, as of a tab that fell behind, ends
    /// no session: the tab subscribes again from where it was.
    pub(super) async fn listen(
        &mut self,
        session: &dyn SessionPort,
        subscription: Subscription,
    ) -> bool {
        let Subscription {
            id,
            epoch,
            mut events,
            ..
        } = subscription;
        self.subscribed(id);
        // Behind the last event the tab took in, so one that breaks off goes on from there.
        let mut resume = ResumePoint { epoch, seq: Seq(0) };
        let mut new_epoch = None;
        let mut ended = false;
        // Takes for as long as a host is away, while the user goes on.
        let mut again = Fuse::terminated();
        loop {
            let is_attached = again.is_terminated();
            // The host tells what a command caused before it answers. So the answer counts
            // only once all it told is read, and a catch-up is still on its way for a while.
            let is_current = is_attached && self.catch_up.is_none();
            tokio::select! {
                biased;
                event = events.next(), if is_attached => match event {
                    Some(told) => {
                        let seq = told.seq;
                        let is_new = new_epoch.is_some();
                        let before = is_new.then(|| (self.has_workflow(), self.summary.clone()));
                        ended |= told.origin.is_none()
                            && matches!(told.event, SessionEvent::SessionEnded { .. });
                        self.hear(told);
                        if !self.holds_back() {
                            resume.seq = seq;
                            if let Some((epoch, before)) = new_epoch.take().zip(before)
                                && epoch != resume.epoch
                            {
                                self.send_again(session, before);
                                resume.epoch = epoch;
                            }
                        }
                    }
                    None if ended && !self.holds_back() => return true,
                    None => again = session.resubscribe(resume.clone()).fuse(),
                },
                subscribed = &mut again, if !is_attached => match subscribed {
                    Ok(subscription) => {
                        let catch_up = CatchUp::after(&resume.epoch, &subscription);
                        self.rebound(subscription.id, catch_up);
                        new_epoch = Some(subscription.epoch);
                        events = subscription.events;
                    }
                    Err(_) => return false,
                },
                () = ready(()), if is_current && !self.early.is_empty() => {
                    for (asked, acked) in mem::take(&mut self.early) {
                        self.answered(asked, acked);
                    }
                }
                () = ready(()), if is_current && !self.taken.is_empty() => {
                    let taken = mem::take(&mut self.taken);
                    self.check_taken(taken);
                }
                () = self.bodies.due() => self.tell_bodies(),
                Some(posted) = self.posted.recv() => self.await_ack(posted),
                Some((asked, acked)) = self.acks.next(), if !self.acks.is_empty() => {
                    // No event tells of what the link refused, but for what may have got
                    // there. What a restart took is refused once all the next host told is read.
                    let is_refusal = |error| is_of_the_link(error) && !is_unanswered(error);
                    if is_current || acked.as_ref().is_err_and(is_refusal) {
                        self.answered(asked, acked);
                    } else {
                        self.early.push((asked, acked));
                    }
                }
            }
        }
    }

    /// The tab hears no more of the session, and no file of this process keeps what it
    /// posted. So the user hears of all that was refused or never got an answer. Waits
    /// for the answers, which must not take long any more. If the session `is_over`, what it
    /// had queued never runs either.
    pub(super) async fn settle(&mut self, is_over: bool) {
        self.posted.close();
        while let Some(posted) = self.posted.recv().await {
            self.await_ack(posted);
        }
        while let Some(answer) = self.acks.next().await {
            self.early.push(answer);
        }
        for (asked, acked) in mem::take(&mut self.early) {
            self.answered(asked, acked);
        }
        if is_over {
            for (item, text) in self.queue.unrun() {
                let drain = drained(self.queue.dropped(&item, &DropReason::Removed));
                let note = Some(format!("{UNRUN}: {text}"));
                self.tell(HostUpdate::ItemGone { item, note });
                if let Some(drain) = drain {
                    self.tell(drain);
                }
            }
        }
    }

    fn has_workflow(&self) -> bool {
        self.config.as_ref().is_some_and(|it| it.workflow)
    }

    /// The host that restarted told all it has, so what it lacks of the tab goes
    /// out once more. A host knows a prompt by its key, so one it has after all does not run
    /// again. A session opens without its workflow mode, which each prompt runs under.
    ///
    /// A prompt is known by its message. A compaction leaves none, and takes those before it.
    /// So nothing says of a compaction that went out, or of any prompt that did if there is a
    /// summary the tab did not know `before`, that it has yet to run. Those the user is told.
    fn send_again(
        &mut self,
        session: &dyn SessionPort,
        (had_workflow, summary): (bool, Option<MessageId>),
    ) {
        let is_behind_a_summary = self.summary != summary;
        let sent = self.queue.unlisted().into_iter();
        let (lost, mut again): (Vec<_>, Vec<_>) =
            sent.partition(|(_, command)| is_behind_a_summary || is_compaction(command));
        let item = |(key, _): &(CommandKey, Command)| QueueItemId(key.0.clone());
        let mut asked: Vec<_> = again.iter().map(|sent| Asked::Item(item(sent))).collect();
        for sent in &again {
            self.queue.sent_again(&item(sent));
        }
        if had_workflow && !self.has_workflow() {
            let change = ConfigChange::Workflow { on: true };
            let key = mint_key();
            asked.insert(0, Asked::Change(key.clone()));
            again.insert(0, (key, Command::Config { change }));
        }
        for (asked, ack) in asked.into_iter().zip(session.restarted(again)) {
            self.await_ack(Posted { asked, ack });
        }
        let message = MAY_HAVE_RUN.to_owned();
        let error = ApiError::Transport { message };
        for sent in &lost {
            self.refused(Asked::Item(item(sent)), &error);
        }
    }

    fn await_ack(&self, Posted { asked, ack }: Posted) {
        self.acks.push(async move { (asked, ack.await) }.boxed());
    }

    fn answered(&mut self, asked: Asked, acked: Acked) {
        match (asked, acked) {
            (Asked::Item(item), Ok(_)) => self.taken.push(item),
            (Asked::Item(item), Err(error)) => {
                if self.queue.take_answer(&item) {
                    self.refused(Asked::Item(item), &error);
                }
            }
            (asked, Ok(_)) => self.accepted(asked),
            (asked, Err(error)) => self.refused(asked, &error),
        }
    }

    /// The stream goes on as subscription `id`, from `catch_up` on.
    fn rebound(&mut self, id: SubscriptionId, catch_up: CatchUp) {
        self.catch_up = Some(catch_up);
        if !self.own.contains(&id) {
            self.subscribed(id);
        }
    }

    fn subscribed(&mut self, id: SubscriptionId) {
        self.queue.subscribed(id.clone());
        self.own.push(id);
    }

    /// Whether what the tab hears now waits until the catch-up is whole.
    fn holds_back(&self) -> bool {
        self.catch_up.as_ref().is_some_and(|it| it.rebuilt)
    }

    /// A replay goes on from what the tab heard last, so it is followed as if it were live.
    fn hear(&mut self, told: Sequenced) {
        let is_whole = matches!(told.event, SessionEvent::ReplayComplete);
        match &mut self.catch_up {
            Some(catch_up) if catch_up.rebuilt && !is_whole => catch_up.told.push(told),
            Some(_) if is_whole => {
                if let Some(rebuilt) = self.catch_up.take().filter(|it| it.rebuilt) {
                    self.resync(rebuilt);
                }
            }
            _ => self.follow(told),
        }
    }

    /// What the tab does about an event comes right behind the event.
    fn follow(&mut self, told: Sequenced) {
        if let SessionEvent::Btw { id, update } = told.event {
            if told.by.is_some_and(|by| self.own.contains(&by)) {
                self.tell(HostUpdate::Btw { id, update });
            }
            return;
        }
        if is_live_body(&told.event) {
            if self.bodies.hold(told) {
                self.tell_bodies();
            }
            return;
        }
        self.tell_bodies();
        let gone = self.dropped_elsewhere(&told);
        let (run, update) = self.note(&told);
        self.tell_event(told, run);
        for update in gone.into_iter().chain(update) {
            self.tell(update);
        }
    }

    /// The host dropped a prompt the tab still waits on, which no command of
    /// the tab asked for.
    fn dropped_elsewhere(&self, told: &Sequenced) -> Option<HostUpdate> {
        let SessionEvent::ItemDropped { item, reason } = &told.event else {
            return None;
        };
        let why = match reason {
            DropReason::SessionEnded => return None,
            DropReason::Failed { message } => Some(message.clone()),
            _ => self
                .elsewhere(told.by.as_ref())
                .map(|client| format!("{DROPPED_ON} {client}")),
        };
        let note = Some(self.drop_note(item, why.as_deref())?);
        Some(HostUpdate::ItemGone {
            item: item.clone(),
            note,
        })
    }

    /// `None` unless the tab still waits on `item`.
    fn drop_note(&self, item: &QueueItemId, why: Option<&str>) -> Option<String> {
        let text = self.queue.waiting(item)?;
        Some(match why {
            Some(why) => format!("{DROPPED} ({why}): {text}"),
            None => format!("{DROPPED}: {text}"),
        })
    }

    fn tell_event(&self, event: Sequenced, run: Option<u64>) {
        self.tell(HostUpdate::Session(Box::new(Told { event, run })));
    }

    /// Whatever the tab hears next comes after what the bodies held before it.
    fn tell_bodies(&mut self) {
        for body in self.bodies.take() {
            self.tell_event(body, None);
        }
    }

    /// The host rebuilt the catch-up from its fold, so its events tell the
    /// tab's transcript again. The tab takes their fold instead, then the end
    /// of a run it knows and never saw end. A run it did hear the end of is
    /// no news to its queue either.
    fn resync(&mut self, catch_up: CatchUp) {
        // The fold has them.
        let _ = self.bodies.take();
        let mut view = Box::<SessionView>::default();
        for told in &catch_up.told {
            view.apply(told);
        }
        let transcript = &view.root.transcript;
        let is_told = |item: &QueueItemId| transcript.iter().any(|told| told.id.0 == item.0);
        let mut gone = self.queue.passed_over(is_told);
        if catch_up.restarted {
            self.queue.restarted(is_told);
        }
        let queued: Vec<_> = view.queue.iter().map(|queued| queued.id.clone()).collect();
        self.queue.queued(&queued);
        let summary = self.summary.clone();
        let is_answered = view.root.runs.last().is_some_and(|record| {
            let items = record.cause.items();
            let transcript = view.root.transcript.iter();
            let mut since =
                transcript.skip_while(|told| !items.iter().any(|item| item.0 == told.id.0));
            since.any(|told| told.message.role == Role::Assistant)
        });
        let runs = view.root.runs.clone();
        let is_news = |record: &RunRecord| record.ended.is_none() || self.queue.awaits_end(record);
        let known: Vec<_> = runs
            .iter()
            .filter(|record| !is_news(record))
            .map(|record| record.run.clone())
            .collect();
        let last = runs.last();
        let run = last.and_then(|record| self.queue.run_of(record));
        // The run the tab is in need not be the last, others may have come and
        // gone since.
        let missed_end = last
            .filter(|_| runs.iter().any(is_news))
            .and_then(|record| Some((record.run.clone(), record.ended.clone()?)));
        let is_missed = missed_end.is_some();
        // A host that restarted names no run of before, so nobody else ends the open one.
        let cut_off = self.queue.open_run().filter(|_| catch_up.restarted);
        // Only the last end can have left nothing to run.
        let mut drain = cut_off
            .as_ref()
            .and_then(|run| drained(self.queue.run_ended(run)));
        let is_quiet = last.is_none_or(|record| record.ended.is_some());
        let missed_end = missed_end.or_else(|| {
            let failure = Failure {
                message: HOST_RESTARTED.into(),
                kind: FailureKind::Other,
            };
            let end = RunEnd {
                outcome: RunOutcome::Error(failure),
                spent: SessionTotals::default(),
            };
            Some((cut_off.filter(|_| is_quiet)?, end))
        });
        let attached = catch_up.attaching;
        let standing = catch_up.standing();

        self.tell(HostUpdate::Resync(Resync {
            view,
            run,
            attached,
            missed_end: is_missed,
            rewind_taken: self.rewind_taken.clone(),
        }));
        if let Some((ended, end)) = missed_end {
            let event = SessionEvent::RunEnded {
                run: ended,
                outcome: end.outcome,
                spent: end.spent,
            };
            let event = Sequenced {
                seq: catch_up.told.last().map_or(Seq(0), |told| told.seq),
                origin: None,
                by: None,
                event,
            };
            self.tell_event(event, None);
        }
        self.replaying = true;
        for told in &catch_up.told {
            let is_known = match &told.event {
                SessionEvent::RunStarted { run, .. } | SessionEvent::RunEnded { run, .. } => {
                    known.contains(run)
                }
                _ => false,
            };
            if is_known {
                continue;
            }
            match self.note(told) {
                (_, Some(update @ HostUpdate::Drained { .. })) => drain = Some(update),
                (_, Some(update)) => self.tell(update),
                (_, None) if is_root_start(told) => drain = None,
                (_, None) => {}
            }
        }
        if let Some(drain) = drain {
            self.tell(drain);
        }
        self.replaying = false;
        if is_answered || self.summary != summary {
            self.queue.answered();
        }
        gone.extend(self.queue.drop_unnamed());
        self.tell_gone(gone);
        if let Some(asks) = standing {
            self.tell(HostUpdate::AsksStanding { asks });
        }
    }

    /// What the host took, and whose events are read by now.
    fn check_taken(&mut self, mut items: Vec<QueueItemId>) {
        items.retain(|item| self.queue.took_unheard(item));
        self.tell_gone(items);
    }

    fn tell_gone(&self, items: Vec<QueueItemId>) {
        for item in items {
            self.tell(HostUpdate::ItemGone { item, note: None });
        }
        if let Some(drain) = drained(self.queue.drained()) {
            self.tell(drain);
        }
    }

    fn tell(&self, update: HostUpdate) {
        // The WP2 harness waits for the drain of its own runs on the tab's
        // stream.
        #[cfg(test)]
        if let HostUpdate::Drained {
            run_id: Some(run_id),
        } = update
        {
            let _ = self.drains.send(Envelope {
                event: AgentEvent::QueueDrained,
                subagent: None,
                run_id,
            });
        }
        let _ = self.updates.send(update);
    }

    /// Keeps the tab's queue, settings and clients in step with an event.
    /// Returns the tab's id of the run it starts, see [`Told::run`], and what
    /// the tab has to do about it.
    fn note(&mut self, told: &Sequenced) -> (Option<u64>, Option<HostUpdate>) {
        if told.origin.is_none() {
            self.note_stored(&told.event);
        }
        let by = told.by.as_ref();
        let update = match &told.event {
            SessionEvent::Subagent { origin, ended, .. } => {
                let child = ended.is_none().then(|| origin.child.clone());
                self.queue
                    .subagent(origin.parent_tool_call.0.clone(), child);
                None
            }
            // A subagent's asks are the tab's to answer too, in its tab.
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(permission),
            } => Some(host_ask(
                told.origin.as_ref(),
                id.clone(),
                permission.clone(),
            )),
            SessionEvent::Ask {
                id,
                ask: ask @ Ask::Question { .. },
            } => Some(HostUpdate::Form {
                id: id.clone(),
                ask: ask.clone(),
            }),
            SessionEvent::AskResolved { id, resolver } => {
                let note = matches!(resolver, AskResolver::Answered)
                    .then(|| self.elsewhere(by))
                    .flatten()
                    .map(|client| format!("{ANSWERED_ON} {client}"));
                Some(HostUpdate::AskResolved {
                    id: id.clone(),
                    note,
                })
            }
            _ if told.origin.is_some() => None,
            SessionEvent::RunStarted { run, cause } => {
                return (self.queue.run_started(run.clone(), cause.clone()), None);
            }
            SessionEvent::RunEnded { run, .. } => drained(self.queue.run_ended(run)),
            SessionEvent::Queue { items } => {
                let queued: Vec<_> = items.iter().map(|queued| queued.id.clone()).collect();
                self.queue.queued(&queued);
                None
            }
            SessionEvent::ItemDropped { item, reason } => drained(self.queue.dropped(item, reason)),
            SessionEvent::Steered {
                item: Some(item), ..
            } => {
                self.queue.steered(item.clone());
                None
            }
            SessionEvent::Clients { clients } => {
                self.clients = clients
                    .iter()
                    .map(|attached| {
                        let name = attached.subscriber.client.name.clone();
                        (attached.subscription.clone(), name)
                    })
                    .collect();
                None
            }
            SessionEvent::Config { config } => {
                let note = self.changed_elsewhere(by, config);
                self.queue.announced(config.clone());
                self.config = Some(config.clone());
                Some(HostUpdate::Config { note })
            }
            SessionEvent::PlanFile { path, shown, .. } => {
                self.queue.heard_plan(path.as_deref(), *shown);
                None
            }
            event @ (SessionEvent::HistoryReset { .. } | SessionEvent::Notice { .. }) => {
                let own = (self.own.as_slice(), self.replaying);
                // The host measured the cut before it told of it.
                let left = || self.saved.context_size();
                rewind_outcome(own, by, event, left).or_else(|| {
                    let cut = matches!(event, SessionEvent::HistoryReset { messages, .. } if messages.is_empty());
                    (cut && !self.replaying).then_some(HostUpdate::CutElsewhere)
                })
            }
            _ => None,
        };
        (None, update)
    }

    /// What says that a prompt is in the file of the host, or was until a summary took it.
    fn note_stored(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::MessageCommitted(told) if told.message.role == Role::Assistant => {
                self.queue.answered();
            }
            SessionEvent::HistoryReset { messages, .. } => {
                let mut newest_first = messages.iter().rev();
                let summary = newest_first.find(|told| told.message.compaction.is_some());
                if let Some(summary) = summary {
                    self.summary = Some(summary.id.clone());
                }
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
        other_client((&self.own, self.replaying), &self.clients, by)
    }

    /// A setting change the host announced before it answered, so only one
    /// it did not show still moves what the tab shows.
    fn accepted(&mut self, asked: Asked) {
        match asked {
            Asked::Change(key) if self.queue.settled(&key) => {
                self.tell(HostUpdate::Config { note: None });
            }
            Asked::Rewind(key) => {
                self.rewind_taken = Some(key.clone());
                self.tell(HostUpdate::RewindTaken(key));
            }
            Asked::Move(told) => {
                let _ = told.send(MoveOutcome::Moved);
            }
            _ => {}
        }
    }

    /// Whether the user waits for `item` and nothing says that it got to the host.
    fn is_unsent(&self, item: &QueueItemId) -> bool {
        self.queue.is_unheard(item) && self.queue.waiting(item).is_some()
    }

    /// The tab shows what it asked as done already, so a refusal undoes
    /// it: a queued item never runs, a side question ends unanswered, and a
    /// change gives way to the host's setting, with why.
    fn refused(&mut self, asked: Asked, error: &ApiError) {
        let is_lost = is_of_the_link(error);
        let message = match error {
            ApiError::Transport { message } => message.clone(),
            _ => error.to_string(),
        };
        let update = match asked {
            // The host may have it all the same: it listed it, or the user took it back on
            // its way there. So a run of it that starts yet is the tab's.
            Asked::Item(item) if is_lost && !self.is_unsent(&item) => {
                self.taken.push(item.clone());
                let is_wanted = self.queue.waiting(&item).is_some();
                (!is_wanted).then_some(HostUpdate::ItemGone { item, note: None })
            }
            Asked::Item(item) => {
                let note = match error {
                    ApiError::Ended { .. } => None,
                    _ => self.drop_note(&item, Some(&message)),
                };
                let drain = drained(self.queue.refused(&item, error));
                self.tell(HostUpdate::ItemGone { item, note });
                drain
            }
            Asked::Btw(id) => Some(HostUpdate::Btw {
                id,
                update: BtwUpdate::Failed { message },
            }),
            Asked::Change(key) => {
                self.queue.settled(&key);
                let note = Some(message);
                Some(HostUpdate::Config { note })
            }
            Asked::McpToggle | Asked::Rules => Some(HostUpdate::Refused { message }),
            Asked::Rewind(key) if is_lost => Some(HostUpdate::RewindLost { key, message }),
            Asked::Rewind(_) => Some(HostUpdate::RewindSkipped { message }),
            Asked::SubagentSend => {
                let reason = refusal(error);
                Some(HostUpdate::SubagentRefused { reason })
            }
            Asked::Move(told) => {
                let _ = told.send(MoveOutcome::NotMovable(refusal(error)));
                None
            }
            Asked::Answer(id) => match error {
                ApiError::Rejected {
                    code: RejectCode::AlreadyResolved,
                    ..
                } => Some(HostUpdate::AnswerLost { id }),
                _ => is_lost.then(|| lost(ANSWER, &message)),
            },
            Asked::Stop => is_lost.then(|| lost(STOP, &message)),
            Asked::Cwd => {
                self.saved.folder_refused();
                match error {
                    ApiError::Ended { .. } => None,
                    _ => Some(HostUpdate::Refused { message }),
                }
            }
        };
        if let Some(update) = update {
            self.tell(update);
        }
    }
}

/// Whether the host compacts for `command`, also if it was typed as a prompt.
fn is_compaction(command: &Command) -> bool {
    let (Command::Prompt { input } | Command::Steer { input }) = command else {
        return matches!(command, Command::Compact { .. });
    };
    let line = input.text.trim().strip_prefix(COMMAND_PREFIX);
    let name = line.and_then(|line| line.split(char::is_whitespace).next());
    name.is_some_and(|name| name.eq_ignore_ascii_case(COMPACT_NAME))
}

/// Nobody can tell whether `what` got to the host.
fn lost(what: &str, why: &str) -> HostUpdate {
    let message = format!("{what} {MAY_BE_LOST}: {why}");
    HostUpdate::Refused { message }
}

fn is_root_start(told: &Sequenced) -> bool {
    told.origin.is_none() && matches!(told.event, SessionEvent::RunStarted { .. })
}

fn drained(drain: Option<Drain>) -> Option<HostUpdate> {
    drain.map(|Drain { run_id }| HostUpdate::Drained { run_id })
}

/// The catch-up after a subscribe. One the host rebuilt from its fold tells
/// the session from its start, and announces only the asks still pending
/// (decision 11), so it counts only once it is whole.
struct CatchUp {
    /// The tab's first, right after it attached.
    attaching: bool,
    /// The host lost all it had only in memory.
    restarted: bool,
    rebuilt: bool,
    /// What came so far of a rebuilt one.
    told: Vec<Sequenced>,
}

impl CatchUp {
    fn attaching() -> Self {
        Self {
            attaching: true,
            restarted: false,
            rebuilt: true,
            told: Vec::new(),
        }
    }

    /// Of a tab that knows the log of `last` so far.
    fn after(last: &LogEpoch, subscription: &Subscription) -> Self {
        Self {
            attaching: false,
            restarted: subscription.epoch != *last,
            rebuilt: !subscription.resumed,
            told: Vec::new(),
        }
    }

    /// The asks still pending. `None` for a tab that had none.
    fn standing(&self) -> Option<Vec<AskId>> {
        (!self.attaching).then(|| {
            self.told
                .iter()
                .filter_map(|told| match &told.event {
                    SessionEvent::Ask { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect()
        })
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

/// Why the host refused a message typed for a subagent, or to move a call: a
/// rejection's own message, without the prefix the error adds.
fn refusal(error: &ApiError) -> String {
    match error {
        ApiError::Rejected { message, .. } => message.clone(),
        _ => error.to_string(),
    }
}

/// The name of the client `by` names, as `clients` lists it, when it is none
/// of the tab's subscriptions. `own` is those and whether the stream still
/// replays: what a replay says happened before the tab looked.
fn other_client<'a>(
    (own, replaying): (&[SubscriptionId], bool),
    clients: &'a HashMap<SubscriptionId, String>,
    by: Option<&SubscriptionId>,
) -> Option<&'a str> {
    if replaying {
        return None;
    }
    let other = by.filter(|by| !own.contains(by))?;
    Some(clients.get(other).map_or(ANOTHER_CLIENT, String::as_str))
}

/// How the tab's own live rewind ended, from what the host said of it to
/// `by`: cut, measuring `context_size`, or skipped. `own` is the tab's
/// subscriptions and whether its stream still replays: a replayed rewind
/// happened before the tab looked, and another client's is that client's.
fn rewind_outcome(
    (own, replaying): (&[SubscriptionId], bool),
    by: Option<&SubscriptionId>,
    event: &SessionEvent,
    context_size: impl FnOnce() -> Option<u32>,
) -> Option<HostUpdate> {
    if replaying || !by.is_some_and(|by| own.contains(by)) {
        return None;
    }
    match event {
        // Only a cut sends no messages.
        SessionEvent::HistoryReset { messages, .. } if messages.is_empty() => {
            Some(HostUpdate::Rewound {
                context_size: context_size(),
            })
        }
        // The one notice a command of the tab causes: a rewind the agent
        // skipped, which no reset follows.
        SessionEvent::Notice { text } => Some(HostUpdate::RewindSkipped {
            message: text.clone(),
        }),
        _ => None,
    }
}

/// A session on another host speaks through its events alone.
async fn spoken(tap: Option<&mut Tap>) -> Infallible {
    match tap {
        Some(tap) => tap.pass_on().await,
        None => pending().await,
    }
}

/// Whether the way to the host refused it, and not the host. No session of this process
/// has such a way.
fn is_of_the_link(error: &ApiError) -> bool {
    matches!(error, ApiError::Transport { .. })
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
    use std::collections::VecDeque;
    use std::iter;
    use std::slice;
    use std::time::Duration;

    use futures::stream;
    use maki_agent::{
        AgentInput, AgentMode, InputId, InputSource, SessionDefaults, SessionEvents, TaskEnd,
        event_stream,
    };
    use maki_protocol::{
        Command, CommittedMessage, DoneReason, DropReason, EndReason, MessageId, ProjectAnswers,
        PromptInput, QueueItem, QueuedWork, RunCause, RunId, SessionId, SpanStyle, StyledLine,
        StyledSpan, ToolCallId,
    };
    use maki_providers::Message;
    use maki_server::LocalWork;
    use maki_server::testing::{LiveBody, body_edit, body_runner};
    use proptest::bool::weighted;
    use proptest::collection::vec;
    use proptest::prop_assert_eq;
    use serde_json::Value;

    use test_case::test_case;

    use super::*;
    use crate::agent::shared_queue::{self, QueuedInput, TabQueue};
    use crate::app::tests::{cancel_app, test_app};
    use crate::app::{App, QueuedMessage, SubmitOutcome};
    use crate::components::{Action, Status};
    use crate::event_loop::{RunNotificationState, follow_host};

    const OLD_RUNS_FROM: u64 = 1;
    const NEW_RUNS_FROM: u64 = 3;
    const TAIL: &str = "the tapped tail";
    const CLOSE_OVERTOOK: &str = "a session's events ended ahead of a copy tapped before its close";
    const CLOSE_LEAKED: &str = "a session's last word reached the tab or a later session";
    const CALL: &str = "toolu_moved";
    const NOT_TOLD: &str =
        "the tab and the session whose run started the work hear of it, and no other";
    const TOLD_TWICE: &str = "the tab hears each event once";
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
    const FOREIGN: &str = "a session hears what another one said";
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
        stream.route(runs_from, feed);
        events
    }

    fn thinking(text: &str) -> AgentEvent {
        AgentEvent::ThinkingDelta { text: text.into() }
    }

    fn progress(text: &str) -> AgentEvent {
        AgentEvent::ProgressUpdate { text: text.into() }
    }

    fn text(text: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: text.into() }
    }

    fn notice(text: &str) -> AgentEvent {
        AgentEvent::Notice { text: text.into() }
    }

    /// The host's stream brings the tab every delta, so its own copy would only
    /// cost it frames. All else reaches both.
    #[test_case(text, false ; "text")]
    #[test_case(thinking, false ; "thinking")]
    #[test_case(progress, false ; "progress")]
    #[test_case(notice, true ; "no_delta")]
    fn the_tab_gets_no_copy_of_a_delta(event: fn(&str) -> AgentEvent, copied: bool) {
        let stream = TabStream::default();
        stream.keep_deltas_from_the_tab();
        let mut session = routed(&stream, OLD_RUNS_FROM);
        let (tab, mut tab_rx) = unbounded_channel();

        stream.pass_on(envelope(event(TAIL), OLD_RUNS_FROM), &tab);

        assert!(session.next().now_or_never().flatten().is_some());
        assert_eq!(tab_rx.try_recv().is_ok(), copied);
    }

    /// The tab left two sessions, and the older one still runs. A call the other one moved
    /// ends after its session did, which is nothing the older one spent or stored.
    #[test]
    fn a_late_event_of_a_closed_session_is_not_of_the_one_before() {
        let stream = TabStream::default();
        let mut older = routed(&stream, OLD_RUNS_FROM);
        let _closed = routed(&stream, NEW_RUNS_FROM);
        let (tab, mut tab_rx) = unbounded_channel();
        stream.pass_on(envelope(AgentEvent::StreamClosed, NEW_RUNS_FROM), &tab);
        stream.pass_on(envelope(notice(TAIL), NEW_RUNS_FROM + 1), &tab);
        assert!(older.next().now_or_never().is_none(), "{FOREIGN}");
        assert!(tab_rx.try_recv().is_ok());

        stream.pass_on(envelope(notice(TAIL), OLD_RUNS_FROM), &tab);
        assert!(older.next().now_or_never().flatten().is_some());
        stream.pass_on(envelope(AgentEvent::StreamClosed, OLD_RUNS_FROM), &tab);
        assert!(stream.routes().is_empty());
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

    /// The tab draws a moved call's end from its stream, and the session of
    /// the run that started the work hears it even after the tab took another.
    #[test]
    fn a_moved_calls_end_reaches_the_tab_and_the_session_it_is_from() {
        let stream = TabStream::default();
        let mut old = routed(&stream, OLD_RUNS_FROM);
        let mut new = routed(&stream, NEW_RUNS_FROM);
        let (tab, mut tab_rx) = unbounded_channel();
        let ended = AgentEvent::MovedCallEnded {
            id: CALL.into(),
            end: TaskEnd::Lost,
            done: None,
        };

        stream.pass_on(envelope(ended, OLD_RUNS_FROM), &tab);

        for told in [old.next().now_or_never().flatten(), tab_rx.try_recv().ok()] {
            let told = told.map(|told| told.event);
            assert!(
                matches!(&told, Some(AgentEvent::MovedCallEnded { id, .. }) if id == CALL),
                "{NOT_TOLD}: {told:?}"
            );
        }
        assert!(new.next().now_or_never().is_none(), "{NOT_TOLD}");
        assert!(tab_rx.try_recv().is_err(), "{TOLD_TWICE}");
    }

    /// Longer than any machine takes to get through a test.
    const SLOW_FRAME: Duration = Duration::from_secs(3_600);
    const LINE: &str = "running 3 tests";
    const NEXT_LINE: &str = "test result: ok";
    const CASES: u32 = 256;
    const MAX_EDITS: usize = 40;
    /// How often a frame is over behind an edit.
    const FRAMES: f64 = 0.15;

    fn line(text: &str) -> StyledLine {
        StyledLine {
            spans: vec![StyledSpan {
                text: text.into(),
                style: SpanStyle::Default,
            }],
            layout: None,
        }
    }

    fn append(text: &str) -> ToolBodyPatch {
        let lines = vec![line(text)];
        ToolBodyPatch::Append { lines }
    }

    fn replace(texts: &[&str]) -> ToolBodyPatch {
        let lines = texts.iter().map(|text| line(text)).collect();
        ToolBodyPatch::Replace { head: 0, lines }
    }

    fn body(call: &str, body: ToolBodyPatch) -> Sequenced {
        let call = ToolCallId(call.into());
        at(RESUMED_AT, SessionEvent::ToolBody { call, body })
    }

    /// The tab hears of a body at once, then of all it gained since once per
    /// frame, and each body's changes stay in order.
    #[test_case(append(NEXT_LINE), replace(&[LINE, NEXT_LINE]) ; "more_lines")]
    #[test_case(replace(&[NEXT_LINE]), replace(&[NEXT_LINE]) ; "another_body")]
    #[test_case(splice(1, 1, &[NEXT_LINE]), replace(&[LINE, NEXT_LINE]) ; "a_line_put_in")]
    #[test_case(splice(9, 4, &[NEXT_LINE]), replace(&[LINE, NEXT_LINE]) ; "a_range_that_does_not_fit")]
    fn what_a_body_gains_in_a_frame_comes_as_one(next: ToolBodyPatch, merged: ToolBodyPatch) {
        let mut bodies = LiveBodies::default();
        assert!(bodies.hold(body(CALL, append(LINE))));
        assert_eq!(bodies.take(), [body(CALL, append(LINE))]);
        assert!(bodies.due.is_some());

        bodies.due = Some(Instant::now() + SLOW_FRAME);
        assert!(!bodies.hold(body(CALL, replace(&[LINE]))));
        assert!(!bodies.hold(body(ASKED_CALL, append(LINE))));
        assert!(!bodies.hold(body(CALL, next)));

        let expected = [body(CALL, merged), body(ASKED_CALL, append(LINE))];
        assert_eq!(bodies.take(), expected);
        assert!(bodies.take().is_empty());
    }

    fn splice(start: u32, end: u32, texts: &[&str]) -> ToolBodyPatch {
        ToolBodyPatch::Splice {
            head: 0,
            start,
            end,
            lines: texts.iter().map(|text| line(text)).collect(),
        }
    }

    /// Lines 2 and 3 made way for three, then the next patch comes.
    #[test_case(splice(3, 4, &["x"]), &[splice(2, 4, &["a", "x", "c"])] ; "within")]
    #[test_case(splice(3, 7, &["x"]), &[splice(2, 6, &["a", "x"])] ; "over_the_end")]
    #[test_case(splice(1, 3, &["x"]), &[splice(1, 4, &["x", "b", "c"])] ; "over_the_start")]
    #[test_case(splice(0, 9, &["x"]), &[splice(0, 8, &["x"])] ; "over_all_of_it")]
    #[test_case(splice(5, 5, &["x"]), &[splice(2, 4, &["a", "b", "c", "x"])] ; "right_behind")]
    #[test_case(splice(0, 2, &["x"]), &[splice(0, 4, &["x", "a", "b", "c"])] ; "right_ahead")]
    #[test_case(splice(7, 8, &["x"]), &[splice(2, 4, &["a", "b", "c"]), splice(7, 8, &["x"])] ; "apart_behind")]
    #[test_case(splice(0, 1, &["x"]), &[splice(2, 4, &["a", "b", "c"]), splice(0, 1, &["x"])] ; "apart_ahead")]
    #[test_case(append("x"), &[splice(2, 4, &["a", "b", "c"]), append("x")] ; "an_append")]
    #[test_case(splice(4, u32::MAX, &[]), &[splice(2, u32::MAX - 1, &["a", "b"])] ; "to_no_end")]
    #[test_case(replace(&["x"]), &[replace(&["x"])] ; "a_whole_body")]
    fn a_splice_joins_the_one_it_touches(next: ToolBodyPatch, expected: &[ToolBodyPatch]) {
        let mut bodies = LiveBodies::default();
        bodies.hold(body(CALL, splice(2, 4, &["a", "b", "c"])));
        bodies.hold(body(CALL, next));
        let expected: Vec<_> = expected
            .iter()
            .map(|patch| body(CALL, patch.clone()))
            .collect();
        assert_eq!(bodies.take(), expected);
    }

    /// Two calls write at random, and the tab hears of them at random times.
    /// Each time it has the bodies the host told last.
    #[test]
    fn a_paced_body_is_the_one_the_host_has() {
        const CALLS: [&str; 2] = [CALL, ASKED_CALL];
        let step = (0..CALLS.len(), body_edit(), weighted(FRAMES));
        let outcome = body_runner(CASES).run(&vec(step, 1..MAX_EDITS), |steps| {
            let mut tab = SessionView::default();
            let mut lives = CALLS.map(|call| {
                let (live, started) = LiveBody::start(call);
                for event in started {
                    tab.apply(&at(RESUMED_AT, event));
                }
                live
            });
            let mut bodies = LiveBodies::default();
            for (which, edit, is_due) in steps {
                for event in lives[which].edit(edit) {
                    bodies.hold(at(RESUMED_AT, event));
                }
                if !is_due {
                    continue;
                }
                bodies.take().iter().for_each(|told| tab.apply(told));
                for (call, live) in CALLS.iter().zip(&lives) {
                    let state = &tab.root.calls[&ToolCallId((*call).into())];
                    prop_assert_eq!(state.body.as_ref(), live.told());
                }
            }
            Ok(())
        });
        outcome.unwrap();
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

        let named = other_client((slice::from_ref(&own), replaying), &clients, by.as_ref());

        assert_eq!(named, expected);
    }

    #[derive(Debug, PartialEq)]
    enum Heard {
        Cut,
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
    #[test_case(Some(OWN), false, cut(Some(KEPT)), Heard::Cut ; "its_cut")]
    #[test_case(Some(OWN), false, cut(None), Heard::Cut ; "its_cut_to_nothing")]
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

        let heard = rewind_outcome(
            (slice::from_ref(&own), replaying),
            by.as_ref(),
            &event,
            || Some(MEASURED),
        );

        let heard = match heard {
            Some(HostUpdate::Rewound { context_size }) => {
                assert_eq!(context_size, Some(MEASURED));
                Heard::Cut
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

        assert_eq!(refusal(&rejected), NOT_RUNNING);
        assert!(refusal(&ended).contains(CHILD));
    }

    fn at(seq: u64, event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(seq),
            origin: None,
            by: None,
            event,
        }
    }

    /// Only a catch-up the host rebuilt from its fold says which asks still
    /// stand: it announces no other. A replay of the log settles the rest
    /// itself.
    #[test_case(true, None ; "a_replay_of_the_log")]
    #[test_case(false, Some(STANDING) ; "a_prefix_of_the_fold")]
    fn only_a_rebuilt_catch_up_says_which_asks_stand(resumed: bool, standing: Option<&str>) {
        let mut told = Hosted::new();
        told.back(OWN, resumed);
        let ask = SessionEvent::Ask {
            id: AskId(STANDING.into()),
            ask: Ask::Permission(asked()),
        };
        for event in [ask, SessionEvent::ReplayComplete] {
            told.host.hear(at(HEAD, event));
        }

        let updates = iter::from_fn(|| told.updates.try_recv().ok());
        let said = updates.filter_map(|update| match update {
            HostUpdate::AsksStanding { asks } => Some(asks),
            _ => None,
        });
        let expected = standing.map(|id| vec![AskId(id.into())]);
        assert_eq!(said.collect::<Vec<_>>(), Vec::from_iter(expected));
    }

    const PROMPT: &str = "run the tests";
    const RUN: &str = "run-1";
    const NEXT_RUN: &str = "run-2";
    const ELSEWHERE: &str = "item-of-a-phone";
    const DRAWN_ONCE: &str = "a prompt's bubble shows once, whatever the tab missed";

    /// The tab's end of a session the test tells, and a tab that sent one
    /// prompt there and queued another behind it.
    struct Hosted {
        host: TabHost,
        updates: UnboundedReceiver<HostUpdate>,
        app: App,
        queue: TabQueue,
        notifications: RunNotificationState,
        sent: Vec<QueueItemId>,
    }

    impl Hosted {
        fn new() -> Self {
            let (queue, feed, posted) = shared_queue::queue(None);
            let (tell, updates) = unbounded_channel();
            let mut host = TabHost::new(
                (TabStream::default(), unbounded_channel().0),
                Recorder::default(),
                (feed, posted),
                OLD_RUNS_FROM,
                tell,
            );
            host.own.push(SubscriptionId(OWN.into()));
            host.catch_up = None;
            let mut app = test_app();
            app.queue.set_shared(queue.clone());
            for _ in 0..2 {
                let typed = QueuedMessage {
                    text: PROMPT.into(),
                    images: Vec::new(),
                };
                let SubmitOutcome::Started(actions) = app.submit_prompt(typed) else {
                    continue;
                };
                for action in actions {
                    if let Action::SendMessage(input) = action {
                        app.queue.send(QueuedInput {
                            text: PROMPT.into(),
                            input: *input,
                            run_id: app.run_id,
                            displayed: true,
                        });
                    }
                }
            }
            Self {
                host,
                updates,
                app,
                sent: queue.items(),
                queue,
                notifications: RunNotificationState::default(),
            }
        }

        /// The host says it, and the tab hears what comes of it.
        fn hear(&mut self, seq: u64, event: SessionEvent) {
            self.host.hear(at(seq, event));
            self.take();
        }

        /// The tab subscribed again, as `id`, to the log it was on.
        fn back(&mut self, id: &str, resumed: bool) {
            let again = streamed(EPOCH, resumed, Vec::new());
            let catch_up = CatchUp::after(&again.epoch, &again);
            self.host.rebound(SubscriptionId(id.into()), catch_up);
        }

        /// The tab was behind, and the host tells `prefix` from its fold.
        fn rebuild(&mut self, prefix: Vec<SessionEvent>) {
            self.back(OWN, false);
            for event in prefix {
                self.hear(HEAD, event);
            }
            self.hear(HEAD, SessionEvent::ReplayComplete);
        }

        fn take(&mut self) {
            while let Ok(update) = self.updates.try_recv() {
                let notifications = &mut self.notifications;
                let _ = follow_host(&mut self.app, &self.queue, notifications, update);
            }
        }

        fn bubbles(&mut self) -> usize {
            self.app.main_chat().message_count()
        }
    }

    fn queue_of(items: &[QueueItemId]) -> SessionEvent {
        let items = items.iter().map(|id| QueueItem {
            id: id.clone(),
            by: None,
            work: QueuedWork::Prompt {
                input: PromptInput {
                    text: PROMPT.into(),
                    images: Vec::new(),
                },
                mode: Mode::Build,
                workflow: false,
                command: None,
            },
            steer: false,
        });
        SessionEvent::Queue {
            items: items.collect(),
        }
    }

    fn started(run: &str, item: &QueueItemId) -> SessionEvent {
        SessionEvent::RunStarted {
            run: RunId(run.into()),
            cause: RunCause::Prompt {
                items: vec![item.clone()],
            },
        }
    }

    fn ended(run: &str) -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(run.into()),
            outcome: RunOutcome::Done {
                reason: DoneReason::EndTurn,
                num_turns: 1,
            },
            spent: SessionTotals::default(),
        }
    }

    /// The run the tab was in ended while it was behind, and so did one of
    /// another client after it, which is no news by itself.
    #[test]
    fn a_run_whose_end_was_missed_leaves_the_tab_idle() {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        let dropped = SessionEvent::ItemDropped {
            item: second,
            reason: DropReason::Cancelled,
        };
        told.hear(RESUMED_AT, dropped);
        told.hear(RESUMED_AT, started(RUN, &first));
        assert_eq!(told.app.status, Status::Streaming);

        let elsewhere = QueueItemId(ELSEWHERE.into());
        told.rebuild(vec![
            started(RUN, &first),
            ended(RUN),
            started(NEXT_RUN, &elsewhere),
            ended(NEXT_RUN),
        ]);

        assert_eq!(told.app.status, Status::Idle);
        assert!(!told.app.is_working());
    }

    /// Another client emptied the queue before anything ran, so no end of a run
    /// tells the tab.
    #[test]
    fn a_prompt_dropped_before_its_run_leaves_the_tab_idle() {
        let mut told = Hosted::new();
        for item in told.sent.clone() {
            assert_eq!(told.app.status, Status::Streaming);
            let reason = DropReason::Cancelled;
            told.hear(RESUMED_AT, SessionEvent::ItemDropped { item, reason });
        }
        assert_eq!(told.app.status, Status::Idle);
    }

    /// The fold does not name the queued prompt. One the host had listed is
    /// gone, one it never listed may be on its way until the host took it. If
    /// it was about to start after all, it still shows, once.
    #[test_case(true ; "listed_before")]
    #[test_case(false ; "never_listed")]
    fn a_prompt_the_fold_does_not_name_is_waited_on_only_while_it_may_come(listed: bool) {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        told.hear(RESUMED_AT, queue_of(slice::from_ref(&first)));
        if listed {
            told.hear(RESUMED_AT, queue_of(&told.sent.clone()));
        }

        let transcript = SessionEvent::HistoryReset {
            keep_through: None,
            messages: vec![CommittedMessage {
                id: MessageId(first.0.clone()),
                message: Message::user(PROMPT.into()),
            }],
        };
        told.rebuild(vec![transcript, started(RUN, &first), ended(RUN)]);
        assert_eq!(told.app.is_working(), !listed);
        told.host.check_taken(vec![second.clone()]);
        told.take();
        assert!(!told.app.is_working());
        assert_eq!(told.app.status, Status::Idle);
        assert_eq!(told.bubbles(), 1);

        told.hear(HEAD + 1, started(NEXT_RUN, &second));
        assert_eq!(told.app.status, Status::Streaming);
        assert_eq!(told.bubbles(), 2, "{DRAWN_ONCE}");
    }

    /// What another client asked shows with the run, though its message is yet to come.
    #[test_case(false, 2 ; "as_the_run_starts")]
    #[test_case(true, 1 ; "in_a_catch_up_from_the_fold")]
    fn another_clients_prompt_shows_ahead_of_its_message(missed: bool, bubbles: usize) {
        let mut told = Hosted::new();
        for item in told.sent.clone() {
            let reason = DropReason::Cancelled;
            told.hear(RESUMED_AT, SessionEvent::ItemDropped { item, reason });
        }
        assert_eq!(told.bubbles(), 1);
        let item = QueueItemId(ELSEWHERE.into());
        let events = vec![queue_of(slice::from_ref(&item)), started(RUN, &item)];

        if missed {
            told.rebuild(events);
        } else {
            for event in events {
                told.hear(RESUMED_AT, event);
            }
        }

        assert_eq!(told.bubbles(), bubbles, "{DRAWN_ONCE}");
    }

    /// Esc let go of both prompts, but the host has yet to hear of it as it
    /// takes the second one off its queue. Once the tab missed what became of
    /// that one, nothing tells.
    #[test]
    fn a_prompt_cut_by_esc_is_not_waited_on_again() {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        told.hear(RESUMED_AT, queue_of(&told.sent.clone()));
        told.hear(RESUMED_AT, queue_of(slice::from_ref(&second)));
        told.hear(RESUMED_AT, started(RUN, &first));
        let run_id = told.app.run_id;
        cancel_app(&mut told.app);
        told.queue.cancel_through(run_id);

        told.hear(RESUMED_AT, queue_of(&[]));
        assert!(!told.app.is_working());
        told.rebuild(vec![started(RUN, &first), ended(RUN)]);

        assert!(!told.app.is_working());
        assert_eq!(told.app.status, Status::Idle);
    }

    /// The user took the prompt out as a run took it, so it runs after all, and
    /// shows what the run answers.
    #[test]
    fn a_prompt_removed_too_late_still_shows() {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        told.hear(RESUMED_AT, started(RUN, &first));
        told.hear(RESUMED_AT, ended(RUN));
        told.app.queue.remove(0);
        assert!(!told.app.is_working());

        told.hear(RESUMED_AT, started(NEXT_RUN, &second));
        assert_eq!(told.bubbles(), 2, "{DRAWN_ONCE}");
    }

    /// Tells the tab one stream after the other, then that the session is over.
    #[derive(Default)]
    struct Scripted {
        streams: StdMutex<VecDeque<Subscription>>,
        resumed: StdMutex<Vec<ResumePoint>>,
    }

    impl SessionPort for Scripted {
        fn post(
            &self,
            _key: CommandKey,
            _command: Command,
            _local: Option<LocalWork>,
        ) -> BoxFuture<'static, Acked> {
            pending().boxed()
        }

        fn leave(&self) -> Option<InputId> {
            None
        }

        fn resubscribe(
            &self,
            resume: ResumePoint,
        ) -> BoxFuture<'_, Result<Subscription, ApiError>> {
            self.resumed.lock().unwrap().push(resume);
            let next = self.streams.lock().unwrap().pop_front();
            let over = ApiError::Ended {
                session: SessionId(CHILD.into()),
            };
            ready(next.ok_or(over)).boxed()
        }
    }

    fn streamed(epoch: &str, resumed: bool, told: Vec<Sequenced>) -> Subscription {
        Subscription {
            id: SubscriptionId(OWN.into()),
            epoch: LogEpoch(epoch.into()),
            resumed,
            events: stream::iter(told).boxed(),
        }
    }

    /// A far host tells its catch-up over time, so the link can break in the middle. What
    /// came so far of one it rebuilt tells the tab nothing, and says not where to go on.
    #[tokio::test]
    async fn a_catch_up_that_breaks_off_starts_over() {
        let mut told = Hosted::new();
        told.host.catch_up = Some(CatchUp::attaching());
        let first = streamed(
            EPOCH,
            false,
            vec![
                at(RESUMED_AT, SessionEvent::ReplayComplete),
                at(RESUMED_AT + 1, skipped()),
            ],
        );
        let port = Scripted::default();
        port.streams.lock().unwrap().extend([
            streamed(NEW_EPOCH, false, vec![at(HEAD, skipped())]),
            streamed(
                NEW_EPOCH,
                false,
                vec![at(HEAD, SessionEvent::ReplayComplete)],
            ),
        ]);

        assert!(!told.host.listen(&port, first).await);

        let seen = ResumePoint {
            epoch: LogEpoch(EPOCH.into()),
            seq: Seq(RESUMED_AT + 1),
        };
        let caught_up = ResumePoint {
            epoch: LogEpoch(NEW_EPOCH.into()),
            seq: Seq(HEAD),
        };
        let resumed = port.resumed.lock().unwrap();
        assert_eq!(*resumed, [seen.clone(), seen, caught_up]);
    }

    /// On a link that drops all the time a long replay still gets through, a part each time.
    #[tokio::test]
    async fn a_replay_that_breaks_off_goes_on_where_it_stopped() {
        let mut told = Hosted::new();
        told.host.catch_up = Some(CatchUp::attaching());
        let caught_up = |seq| at(seq, SessionEvent::ReplayComplete);
        let first = streamed(EPOCH, false, vec![caught_up(RESUMED_AT)]);
        let mut missed: Vec<_> = (1..=3).map(|nth| at(RESUMED_AT + nth, skipped())).collect();
        let rest = vec![missed.remove(2), caught_up(RESUMED_AT + 3)];
        let port = Scripted::default();
        let replays = [missed, rest].map(|part| streamed(EPOCH, true, part));
        port.streams.lock().unwrap().extend(replays);

        assert!(!told.host.listen(&port, first).await);

        let resumed = port.resumed.lock().unwrap();
        let resumed: Vec<_> = resumed.iter().map(|point| point.seq.0).collect();
        assert_eq!(resumed, [0, 2, 3].map(|heard| RESUMED_AT + heard));
        let updates = iter::from_fn(|| told.updates.try_recv().ok());
        let heard = updates.filter_map(|update| match update {
            HostUpdate::Session(told) => Some(told.event.seq.0 - RESUMED_AT),
            _ => None,
        });
        assert_eq!(heard.collect::<Vec<_>>(), [1, 2, 3], "{TOLD_TWICE}");
    }

    /// The session ended while the tab was away, and the link breaks again right behind the
    /// word of it.
    #[tokio::test]
    async fn an_end_in_a_replay_that_breaks_off_is_told_once() {
        let mut told = Hosted::new();
        told.host.catch_up = Some(CatchUp::attaching());
        let first = streamed(
            EPOCH,
            false,
            vec![at(RESUMED_AT, SessionEvent::ReplayComplete)],
        );
        let ended = SessionEvent::SessionEnded {
            reason: EndReason::Closed,
            failure: None,
            totals: SessionTotals::default(),
        };
        let port = Scripted::default();
        let replay = streamed(EPOCH, true, vec![at(RESUMED_AT + 1, ended)]);
        port.streams.lock().unwrap().push_back(replay);

        assert!(told.host.listen(&port, first).await);

        let updates = iter::from_fn(|| told.updates.try_recv().ok());
        let ends = updates.filter(|update| {
            matches!(update, HostUpdate::Session(told)
                if matches!(told.event.event, SessionEvent::SessionEnded { .. }))
        });
        assert_eq!(ends.count(), 1);
    }

    /// A run woken by background work was asked nothing, so no redraw shows an
    /// empty prompt for it.
    #[test]
    fn a_woken_run_has_no_bubble() {
        let mut told = Hosted::new();
        let input = AgentInput::from_defaults(
            String::new(),
            AgentMode::Build,
            Vec::new(),
            SessionDefaults::default(),
            InputSource::Tui,
        );
        told.app.queue.send(QueuedInput {
            text: input.message.clone(),
            input,
            run_id: told.app.run_id,
            displayed: true,
        });

        told.app.redraw();
        assert_eq!(told.bubbles(), 1);
    }

    /// The link was gone for longer than the host keeps a subscription, so the
    /// cut comes under the one the tab had when it asked.
    #[test]
    fn a_rewind_is_the_tabs_own_after_it_got_a_new_subscription() {
        let mut told = Hosted::new();
        told.back(OTHER, true);
        told.host.hear(Sequenced {
            by: Some(SubscriptionId(OWN.into())),
            ..at(RESUMED_AT + 1, cut(None))
        });
        told.host
            .hear(at(RESUMED_AT + 1, SessionEvent::ReplayComplete));

        let updates = iter::from_fn(|| told.updates.try_recv().ok());
        let cuts: Vec<HostUpdate> = updates
            .filter(|update| !matches!(update, HostUpdate::Session(_)))
            .collect();
        assert!(matches!(cuts[..], [HostUpdate::Rewound { .. }]));
    }
}
