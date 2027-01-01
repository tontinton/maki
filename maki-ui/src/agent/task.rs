//! The one task of a tab. It has the list of all that was sent and not answered yet, reads the
//! session's stream and finds the way back to a host that was lost. The app only posts a [`Word`]
//! and goes on, and hears what comes of it as [`HostUpdate`](super::HostUpdate)s. The order of
//! all that is in [`TabTask::listen`], from top to bottom.

use std::future::{pending, ready};
use std::mem;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::future::{BoxFuture, Fuse, FusedFuture};
use futures::{FutureExt, StreamExt};
use maki_protocol::outbox::Acked;
use maki_protocol::{
    ApiError, Command, EndReason, EventStream, HostLink, LinkState, Outbox, ResumePoint, Seq,
    Sequenced, SessionApi, SessionEvent, SessionId, SubscribeRequest, Subscription, SubscriptionId,
    UiInput, is_unanswered,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use tracing::{debug, warn};

use super::host::{End, TabHost};
use super::notes::{HOST_RESTARTED, is_of_the_link};
use super::shared_queue::{Asked, Word, lock, mint_key};
use super::tui_subscriber;

/// The wait after a subscribe a host in reach refused.
const RETRY_AFTER: Duration = Duration::from_secs(1);
/// How long a tab that goes waits for the answers to what it posted. Many round trips to
/// a far host, and short enough for a user who quits.
const LEAVE_WAIT: Duration = Duration::from_secs(3);
/// How much the app may have to work off as it reads on. A moment's work, and what a model says
/// in some minutes.
const HELD_MAX: usize = 4096;
const LEFT: &str = "the tab left before the host confirmed it";
const CLOSED: &str = "another client closed it";
pub(super) const DELETED: &str = "another client deleted it";
const FAILED: &str = "it failed";
const COMPLETED: &str = "it was done";

/// Since when the host owes the tab an answer and gave none.
#[derive(Default)]
pub(crate) struct Unanswered(Mutex<Option<Instant>>);

impl Unanswered {
    pub(super) fn note(&self, since: Option<Instant>) {
        *lock(&self.0) = since;
    }

    pub(crate) fn for_how_long(&self) -> Option<Duration> {
        Some((*lock(&self.0))?.elapsed())
    }
}

/// Why the tab hears no more of its session, if the user did not leave it.
pub(super) enum Over {
    /// See [`RemoteTab::starts_over`](super::RemoteTab::starts_over).
    Host,
    /// The session ended, or its host lets this client in no more.
    Session(String),
}

/// What goes with its subscription, so each new one needs it said again.
#[derive(Default)]
struct SaidLast {
    hold: Option<Command>,
    /// The size of the terminal.
    screen: Option<Command>,
    /// What of the session is on it.
    focus: Option<Command>,
}

impl SaidLast {
    fn note(&mut self, command: &Command) {
        match command {
            Command::HoldWakes { on } => self.hold = on.then(|| command.clone()),
            Command::Ui(UiInput::Screen { .. }) => self.screen = Some(command.clone()),
            Command::Ui(UiInput::Focus { .. }) => self.focus = Some(command.clone()),
            _ => {}
        }
    }
}

pub(super) struct TabTask {
    tab: TabHost,
    words: UnboundedReceiver<Word>,
    outbox: Outbox<Asked>,
    /// The answers ahead of the events that tell what they mean.
    early: Vec<(Asked, Acked)>,
    said_last: SaidLast,
    host: Arc<dyn SessionApi>,
    link: Arc<dyn HostLink>,
    session: SessionId,
    subscription: SubscriptionId,
    /// Behind the last event the tab took in, so a stream that breaks off goes on from there.
    resume: ResumePoint,
    /// Why the session ended, if the host told that last.
    ended: Option<EndReason>,
    /// The tab leaves, and waits for no answer any longer than that.
    gives_up: Option<Instant>,
    /// The host ends next, so the tab goes without a word to it.
    host_ends: bool,
    /// The app reads nothing for now, and was told so much since.
    held: Option<usize>,
    /// That is more than it can work off, so a fold comes in place of the rest.
    is_behind: bool,
    pub(super) over: Arc<OnceLock<Over>>,
    pub(super) unanswered: Arc<Unanswered>,
    when_heard: Option<oneshot::Sender<()>>,
}

impl TabTask {
    /// Of `tab`, which attached to `session` and read its `subscription` up to `seq`. `link` leads
    /// to `host`, and `words` is what the app says.
    pub(super) fn new(
        (host, link): (Arc<dyn SessionApi>, Arc<dyn HostLink>),
        session: SessionId,
        (subscription, seq): (&Subscription, Seq),
        (tab, words): (TabHost, UnboundedReceiver<Word>),
    ) -> Self {
        Self {
            tab,
            words,
            outbox: Outbox::new(Arc::clone(&host), Arc::clone(&link), subscription),
            early: Vec::new(),
            said_last: SaidLast::default(),
            host,
            link,
            session,
            subscription: subscription.id.clone(),
            resume: ResumePoint {
                epoch: subscription.epoch.clone(),
                seq,
            },
            ended: None,
            gives_up: None,
            host_ends: false,
            held: None,
            is_behind: false,
            over: Arc::default(),
            unanswered: Arc::default(),
            when_heard: None,
        }
    }

    /// `true` once all the tab posted got there.
    pub(super) async fn run(mut self, events: EventStream) -> bool {
        let is_told = self.listen(events).await;
        self.finish(is_told).await
    }

    /// Until the tab left or hears no more of its session. `true` if it left and the host answered
    /// all by then.
    async fn listen(&mut self, mut events: EventStream) -> bool {
        // Takes for as long as a host is away, while the user goes on.
        let mut again = Fuse::terminated();
        let mut waits_since = None;
        loop {
            if self.is_behind && self.held.is_none() && again.is_terminated() {
                again = self.subscribe_again().fuse();
            }
            let is_reading = again.is_terminated();
            // The host tells what a command caused before it answers. So an answer counts only
            // once nothing is left to read, and a catch-up is still on its way for a while.
            let is_current = is_reading && !self.tab.is_catching_up() && !self.is_behind;
            let is_heard = self.outbox.waiting() == 0;
            let waits = !is_heard || !is_reading;
            waits_since = waits.then(|| waits_since.unwrap_or_else(Instant::now));
            self.unanswered.note(waits_since);
            if is_heard && let Some(told) = self.when_heard.take() {
                let _ = told.send(());
            }
            tokio::select! {
                biased;
                Some(word) = self.words.recv() => self.take(word),
                () = until(self.gives_up) => return is_heard,
                told = events.next(), if is_reading => match told {
                    Some(told) => self.hear(told),
                    None => match self.why_ended().filter(|_| !self.tab.holds_back()) {
                        Some(why) => {
                            let _ = self.over.set(Over::Session(why.to_owned()));
                            return false;
                        }
                        None => again = self.subscribe_again().fuse(),
                    },
                },
                subscribed = &mut again, if !is_reading => match self.came_back(subscribed) {
                    Some(next) => {
                        events = next;
                        waits_since = None;
                    }
                    None => return false,
                },
                () = ready(()), if is_current && !self.early.is_empty() => {
                    for (asked, acked) in mem::take(&mut self.early) {
                        self.tab.answered(asked, acked);
                    }
                }
                () = ready(()), if is_heard && self.gives_up.is_some() => return true,
                () = self.tab.bodies_due() => self.tab.tell_bodies(),
                // Ready behind the events, which can have come between the two looks. So it waits
                // for the next one.
                (asked, acked) = self.outbox.next_answer() => {
                    waits_since = None;
                    self.answered(asked, acked);
                }
            }
        }
    }

    fn take(&mut self, word: Word) {
        match word {
            Word::Send {
                key,
                command,
                asked,
            } => {
                self.said_last.note(&command);
                self.outbox.post(key, command, asked);
            }
            Word::HostEnds => self.host_ends = true,
            Word::Leave => {
                let gives_up = || Instant::now() + LEAVE_WAIT;
                self.gives_up.get_or_insert_with(gives_up);
            }
            Word::WhenHeard(told) => self.when_heard = Some(told),
            Word::Reads(on) => self.held = (!on).then_some(0),
        }
    }

    fn hear(&mut self, told: Sequenced) {
        if told.origin.is_none()
            && let SessionEvent::SessionEnded { reason, .. } = &told.event
        {
            self.ended = Some(reason.clone());
            // That ends no session: the host has it stored, and opens it again once it is back.
            // So the stream only breaks off, as it does when the host crashes.
            if *reason == EndReason::Shutdown {
                return;
            }
        }
        if let Some(held) = &mut self.held {
            *held += 1;
            self.is_behind |= *held > HELD_MAX;
        }
        if self.is_behind {
            return self.tab.skip(told);
        }
        let seq = told.seq;
        self.tab.hear(told);
        if !self.tab.holds_back() {
            self.resume.seq = seq;
        }
    }

    fn answered(&mut self, asked: Asked, acked: Acked) {
        // No event tells of what the link refused, but for what may have got there.
        let is_refusal = |error| is_of_the_link(error) && !is_unanswered(error);
        match acked.as_ref().is_err_and(is_refusal) {
            true => self.tab.answered(asked, acked),
            false => self.early.push((asked, acked)),
        }
    }

    /// Why the session ended. `None` for one that only lost its host.
    fn why_ended(&self) -> Option<&'static str> {
        match self.ended.as_ref()? {
            EndReason::Closed => Some(CLOSED),
            EndReason::Deleted => Some(DELETED),
            EndReason::Failed => Some(FAILED),
            EndReason::Completed => Some(COMPLETED),
            EndReason::Shutdown => None,
        }
    }

    /// Takes for as long as the host is out of reach, and fails only if the tab never hears of
    /// the session again. So it does for one whose host ended, as the next one has a log of its
    /// own. An app that is behind gets a fold, and not all that it missed.
    fn subscribe_again(&self) -> BoxFuture<'static, Result<Subscription, ApiError>> {
        let (host, link) = (Arc::clone(&self.host), Arc::clone(&self.link));
        let (resume, rebind) = (self.resume.clone(), self.subscription.clone());
        let resume = (!self.is_behind).then_some(resume);
        let request = request(&self.session, resume, Some(rebind));
        async move {
            loop {
                let error = match host.subscribe(request.clone()).await {
                    Ok(subscription) => return Ok(subscription),
                    Err(error) => error,
                };
                if is_unknown(&error) || is_refused(&*link, &error) {
                    return Err(error);
                }
                warn!(%error, "could not subscribe again");
                sleep(RETRY_AFTER).await;
            }
        }
        .boxed()
    }

    /// The stream goes on, and all without an answer goes out again. `None` if the tab hears no
    /// more of the session.
    fn came_back(&mut self, subscribed: Result<Subscription, ApiError>) -> Option<EventStream> {
        let over = match subscribed {
            Ok(subscription) if subscription.epoch == self.resume.epoch => {
                self.ended = None;
                self.is_behind = false;
                self.subscription = subscription.id.clone();
                self.tab.rebound(&subscription);
                self.outbox.subscribed(&subscription);
                let SaidLast {
                    hold,
                    screen,
                    focus,
                } = &self.said_last;
                for command in [screen, focus, hold].into_iter().flatten() {
                    self.outbox
                        .post(mint_key(), command.clone(), Asked::Nothing);
                }
                return Some(subscription.events);
            }
            // Another client had the next host open the session already.
            Ok(subscription) => {
                self.subscription = subscription.id;
                Over::Host
            }
            // The process that ran it is gone.
            Err(error) if is_unknown(&error) && self.why_ended().is_none() => Over::Host,
            Err(error) => {
                let why = match self.why_ended() {
                    Some(why) => why.to_owned(),
                    None => error.describe(&self.host.info()),
                };
                self.outbox.close(refused(error.to_string()));
                Over::Session(why)
            }
        };
        let _ = self.over.set(over);
        None
    }

    /// The tab hears no more, and the user of all that never got there. Returns what
    /// [`Self::run`] does.
    async fn finish(&mut self, is_told: bool) -> bool {
        let starts_over = matches!(self.over.get(), Some(Over::Host));
        let why = if starts_over { HOST_RESTARTED } else { LEFT };
        self.outbox.close(refused(why));
        self.words.close();
        while let Some(word) = self.words.recv().await {
            self.take(word);
        }
        while let Some(answer) = self.outbox.next_answer().now_or_never() {
            self.early.push(answer);
        }
        // Nothing on the host runs what it had queued, and the draft is gone too. A host that only
        // lets this client in no more goes on with it, and one of another version is a new process.
        let is_lost = self.ended.is_some()
            || matches!(
                *self.link.state().borrow(),
                LinkState::Gone(ApiError::Incompatible { .. })
            );
        let end = match is_lost {
            _ if starts_over => End::Host,
            true => End::Session,
            false => End::Tab,
        };
        self.tab.settle(end, mem::take(&mut self.early));
        if !self.host_ends {
            // The host waits for this client no more, and asks somebody else.
            let left = self.host.detach(&self.subscription);
            let gives_up = self.gives_up.unwrap_or_else(|| Instant::now() + LEAVE_WAIT);
            match timeout_at(gives_up, left).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => debug!(%error, "could not detach from a session"),
                Err(_) => debug!("the host was out of reach as the tab left"),
            }
        }
        is_told && !is_lost
    }
}

async fn until(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

pub(super) fn request(
    session: &SessionId,
    resume: Option<ResumePoint>,
    rebind: Option<SubscriptionId>,
) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber: tui_subscriber(),
        resume,
        rebind,
    }
}

/// The host does not know the session.
fn is_unknown(error: &ApiError) -> bool {
    matches!(error, ApiError::Ended { .. } | ApiError::NotFound { .. })
}

/// Whether the host at the end of `link` takes no call of this client any more.
pub(crate) fn is_refused(link: &dyn HostLink, error: &ApiError) -> bool {
    matches!(error, ApiError::Incompatible { .. })
        || matches!(*link.state().borrow(), LinkState::Gone(_))
}

pub(super) fn refused(message: impl Into<String>) -> ApiError {
    ApiError::Transport {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::iter;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Poll;

    use async_trait::async_trait;
    use futures::stream;
    use maki_protocol::{
        CommandAck, CommandKey, Cursor, CursorSide, Draft, DropReason, HostInfo, ListFilter,
        LogEpoch, MessageId, OpenSession, SameProcess, SessionInfo, SessionSummary, SessionTotals,
        SessionView,
    };
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::task::yield_now;

    use super::*;
    use crate::agent::HostUpdate;
    use crate::agent::shared_queue::{QueuedInput, QueuedMessage, Start, TabQueue, Work, queue};
    use crate::app::session_state::blank_config;

    const MODEL: &str = "test-model";
    const SESSION: &str = "session-1";
    const EPOCH: &str = "e-1";
    const OWN: &str = "sub-own";
    const OTHER: &str = "sub-other";
    const KEPT: &str = "m-kept";
    const SAID: &str = "a notice";
    const TITLE: &str = "fix the build";
    const PROMPT: &str = "run the tests";
    const WHY: &str = "a plugin said no";
    /// What the tab read as it attached.
    const ATTACHED_AT: u64 = 7;
    /// Where the host's log stands when the tab resubscribes.
    const HEAD: u64 = 20;
    const TOLD_TWICE: &str = "the tab hears each event once";
    const GOES_ON: &str = "the tab is still on its session";
    const NOT_A_FOLD: &str = "updates are not the fold, the lost prompt and the notice";

    /// Tells the tab one stream after the other, then that it does not know the session.
    #[derive(Default)]
    struct Scripted {
        streams: Mutex<VecDeque<Subscription>>,
        resumed: Mutex<Vec<u64>>,
        sent: Mutex<Vec<Command>>,
        /// It told what the last command did. It does so right before it answers.
        has_told: Arc<AtomicBool>,
    }

    #[async_trait]
    impl SessionApi for Scripted {
        async fn send(
            &self,
            _sub: &SubscriptionId,
            _key: CommandKey,
            command: Command,
        ) -> Result<CommandAck, ApiError> {
            self.sent.lock().unwrap().push(command);
            yield_now().await;
            self.has_told.store(true, Ordering::Relaxed);
            Ok(CommandAck::Accepted)
        }

        async fn subscribe(&self, request: SubscribeRequest) -> Result<Subscription, ApiError> {
            let from = request.resume.map(|resume| resume.seq.0);
            self.resumed.lock().unwrap().extend(from);
            let next = self.streams.lock().unwrap().pop_front();
            next.ok_or(ApiError::Ended {
                session: request.session,
            })
        }

        async fn detach(&self, _sub: &SubscriptionId) -> Result<(), ApiError> {
            Ok(())
        }

        async fn open(&self, _req: OpenSession) -> Result<SessionInfo, ApiError> {
            unreachable!()
        }

        async fn list(&self, _filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
            unreachable!()
        }

        async fn close(&self, _id: SessionId) -> Result<SessionTotals, ApiError> {
            unreachable!()
        }

        async fn delete(&self, _id: SessionId) -> Result<(), ApiError> {
            unreachable!()
        }

        fn info(&self) -> HostInfo {
            HostInfo::default()
        }
    }

    fn streamed(id: &str, resumed: bool, told: Vec<Sequenced>) -> Subscription {
        Subscription {
            id: SubscriptionId(id.into()),
            epoch: LogEpoch(EPOCH.into()),
            resumed,
            events: stream::iter(told).boxed(),
        }
    }

    fn at(seq: u64, event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(seq),
            origin: None,
            by: None,
            event,
        }
    }

    fn notice(seq: u64) -> Sequenced {
        at(seq, SessionEvent::Notice { text: SAID.into() })
    }

    fn caught_up(seq: u64) -> Sequenced {
        at(seq, SessionEvent::ReplayComplete)
    }

    /// The task of a tab that just attached, and what the app has of it.
    struct Tab {
        host: Arc<Scripted>,
        task: TabTask,
        queue: TabQueue,
        updates: UnboundedReceiver<HostUpdate>,
    }

    impl Tab {
        /// On a host that goes on with `streams`.
        fn new(streams: impl IntoIterator<Item = Subscription>) -> Self {
            let host = Arc::new(Scripted {
                streams: Mutex::new(streams.into_iter().collect()),
                ..Scripted::default()
            });
            let (queue, words) = queue(Start {
                config: blank_config(MODEL.into()),
                draft: Draft::default(),
            });
            let (tell, updates) = unbounded_channel();
            let attached = streamed(OWN, false, Vec::new());
            queue.subscribed(attached.id.clone());
            let tab = TabHost::new(tell);
            let task = TabTask::new(
                (Arc::clone(&host) as _, Arc::new(SameProcess)),
                SessionId(SESSION.into()),
                (&attached, Seq(ATTACHED_AT)),
                (tab, words),
            );
            Self {
                host,
                task,
                queue,
                updates,
            }
        }

        /// The first stream tells `events`. Ends with the last one of the host.
        async fn listen(&mut self, events: Vec<Sequenced>) {
            let events = stream::iter(events).boxed();
            assert!(!self.task.listen(events).await);
        }

        fn resumed(&self) -> Vec<u64> {
            self.host.resumed.lock().unwrap().clone()
        }

        fn sent(&self) -> Vec<Command> {
            self.host.sent.lock().unwrap().clone()
        }

        /// The events that the app heard of.
        fn heard(&mut self) -> Vec<Sequenced> {
            let updates = iter::from_fn(|| self.updates.try_recv().ok());
            let heard = updates.filter_map(|update| match update {
                HostUpdate::Session(told) => Some(*told),
                _ => None,
            });
            heard.collect()
        }
    }

    fn prompt() -> QueuedInput {
        QueuedInput {
            work: Work::Prompt(QueuedMessage {
                text: PROMPT.into(),
                images: Vec::new(),
            }),
            drawn: false,
        }
    }

    fn back_to_a_prompt() -> Cursor {
        Cursor {
            message: MessageId(KEPT.into()),
            side: CursorSide::Before,
        }
    }

    /// A far host tells its catch-up over time, so the link can break in the middle. What
    /// came so far of one it rebuilt tells the tab nothing, and says not where to go on.
    #[tokio::test]
    async fn a_catch_up_that_breaks_off_starts_over() {
        let mut tab = Tab::new([
            streamed(OWN, false, vec![notice(HEAD)]),
            streamed(OWN, false, vec![caught_up(HEAD)]),
        ]);

        tab.listen(vec![notice(ATTACHED_AT + 1)]).await;

        assert_eq!(tab.resumed(), [ATTACHED_AT + 1, ATTACHED_AT + 1, HEAD]);
        assert!(matches!(tab.task.over.get(), Some(Over::Host)));
    }

    /// On a link that drops all the time a long replay still gets through, a part each time.
    #[tokio::test]
    async fn a_replay_that_breaks_off_goes_on_where_it_stopped() {
        let [first, second, third] = [1, 2, 3].map(|nth| ATTACHED_AT + nth);
        let mut tab = Tab::new([
            streamed(OWN, true, vec![notice(first), notice(second)]),
            streamed(OWN, true, vec![notice(third), caught_up(third)]),
        ]);

        tab.listen(Vec::new()).await;

        assert_eq!(tab.resumed(), [ATTACHED_AT, second, third]);
        let heard = tab.heard().into_iter().map(|told| told.seq.0);
        let heard: Vec<_> = heard.collect();
        assert_eq!(heard, [first, second, third], "{TOLD_TWICE}");
    }

    /// The session ended while the tab was away, and the link breaks again right behind the
    /// word of it.
    #[tokio::test]
    async fn an_end_in_a_replay_that_breaks_off_is_told_once() {
        let ended = SessionEvent::SessionEnded {
            reason: EndReason::Closed,
            failure: None,
            totals: SessionTotals::default(),
        };
        let ended = at(ATTACHED_AT + 1, ended);
        let mut tab = Tab::new([streamed(OWN, true, vec![ended.clone()])]);

        tab.listen(Vec::new()).await;

        assert_eq!(tab.heard(), [ended], "{TOLD_TWICE}");
        let over = tab.task.over.get();
        assert!(matches!(over, Some(Over::Session(why)) if why == CLOSED));
    }

    /// Both come between two looks of the task, which finds no event and then the answer.
    #[tokio::test]
    async fn an_answer_waits_for_what_the_host_told_before_it() {
        let Tab {
            host,
            mut task,
            queue,
            mut updates,
        } = Tab::new([]);
        let mut told = Some(notice(ATTACHED_AT + 1));
        let has_told = Arc::clone(&host.has_told);
        let events = stream::poll_fn(move |_| {
            let told = told.take_if(|_| has_told.load(Ordering::Relaxed));
            told.map_or(Poll::Pending, |told| Poll::Ready(Some(told)))
        });
        queue.rewind(back_to_a_prompt());

        let hears = async { [updates.recv().await, updates.recv().await] };
        let heard = tokio::select! {
            _ = task.listen(events.boxed()) => panic!("{GOES_ON}"),
            heard = hears => heard,
        };

        let is_in_order = matches!(
            heard,
            [
                Some(HostUpdate::Session(_)),
                Some(HostUpdate::Answered(Asked::Rewind(_), Ok(_)))
            ]
        );
        assert!(is_in_order);
    }

    /// The cut is between the two prompts, and leaves the one behind it.
    #[tokio::test]
    async fn what_the_user_does_at_once_goes_out_in_order() {
        let mut tab = Tab::new([]);
        tab.queue.push(prompt());
        tab.queue.rewind(back_to_a_prompt());
        tab.queue.push(prompt());

        tab.listen(Vec::new()).await;

        assert!(matches!(
            tab.sent()[..],
            [
                Command::Prompt { .. },
                Command::Rewind { .. },
                Command::Prompt { .. }
            ]
        ));
    }

    /// The user is in his editor for an hour. He comes back to where the session is by now, and
    /// still hears that a prompt of his never ran.
    #[tokio::test]
    async fn an_app_far_behind_gets_a_fold_and_what_that_does_not_say() {
        let titled = at(
            HEAD,
            SessionEvent::Title {
                title: TITLE.into(),
            },
        );
        let mut tab = Tab::new([streamed(OWN, false, vec![titled, caught_up(HEAD)])]);
        let item = tab.queue.push(prompt()).unwrap();
        let reason = DropReason::Failed {
            message: WHY.into(),
        };
        let dropped = at(ATTACHED_AT, SessionEvent::ItemDropped { item, reason });
        let drop_told = dropped.clone();
        let stale = SessionEvent::Title { title: SAID.into() };
        let missed = iter::repeat_n(at(ATTACHED_AT, stale), 2 * HELD_MAX);
        let missed = missed.chain([dropped, notice(ATTACHED_AT)]);
        tab.queue.reads(false);
        let back = tab.queue.clone();
        let comes_back = stream::poll_fn(move |_| {
            back.reads(true);
            Poll::<Option<Sequenced>>::Pending
        });
        let events = stream::iter(missed).chain(comes_back);

        assert!(!tab.task.listen(events.boxed()).await);

        let told = iter::from_fn(|| tab.updates.try_recv().ok()).skip(HELD_MAX);
        let told: Vec<_> = told.collect();
        let [
            HostUpdate::Session(drops),
            HostUpdate::Subscribed(_),
            HostUpdate::Resync(fold),
            HostUpdate::Session(last),
        ] = &told[..]
        else {
            panic!("{} {NOT_A_FOLD}", told.len());
        };
        assert_eq!(**drops, drop_told);
        let note = tab.queue.note_of(drops, &SessionView::default()).unwrap();
        assert!(note.contains(PROMPT) && note.contains(WHY), "{note}");
        assert_eq!(fold.title.as_deref(), Some(TITLE));
        assert_eq!(**last, notice(ATTACHED_AT));
    }

    /// Another client closes the session while the user is in a shell there. No fold comes any more.
    #[tokio::test]
    async fn an_app_far_behind_hears_that_its_session_ended() {
        let mut tab = Tab::new([]);
        let stale = SessionEvent::Title { title: SAID.into() };
        let missed = iter::repeat_n(at(ATTACHED_AT, stale), 2 * HELD_MAX);
        let ended = SessionEvent::SessionEnded {
            reason: EndReason::Closed,
            failure: None,
            totals: SessionTotals::default(),
        };
        let ended = at(ATTACHED_AT, ended);
        tab.queue.reads(false);

        let events = stream::iter(missed.chain([ended.clone()])).boxed();
        assert!(!tab.task.listen(events).await);
        tab.task.finish(false).await;

        let over = tab.task.over.get();
        assert!(matches!(over, Some(Over::Session(why)) if why == CLOSED));
        let told: Vec<_> = iter::from_fn(|| tab.updates.try_recv().ok()).collect();
        assert!(matches!(
            &told[..],
            [.., HostUpdate::Session(last), HostUpdate::Over(End::Session)] if **last == ended
        ));
    }

    /// Another client closed the session, and the tab is about to hear of that.
    #[tokio::test]
    async fn a_prompt_behind_the_last_word_of_a_tab_is_kept() {
        let Tab { task, queue, .. } = Tab::new([]);
        let ended = SessionEvent::SessionEnded {
            reason: EndReason::Closed,
            failure: None,
            totals: SessionTotals::default(),
        };
        let events = stream::iter([at(ATTACHED_AT + 1, ended)]).boxed();
        assert!(!task.run(events).await);

        let item = queue.push(prompt()).unwrap();

        let kept = queue.take_undelivered().into_iter();
        let kept: Vec<_> = kept.map(|(item, message)| (item, message.text)).collect();
        assert_eq!(kept, [(item, PROMPT.to_owned())]);
        assert!(queue.take_unrun(&SessionView::default(), false).is_empty());
    }

    /// The host let go of a tab that was gone for too long, and of its hold with it.
    #[test_case(&[true], 2 ; "that_is_open")]
    #[test_case(&[true, false], 2 ; "that_was_closed")]
    #[test_case(&[], 0 ; "that_never_was")]
    #[tokio::test]
    async fn a_new_subscription_is_told_once_of_a_form(said: &[bool], sent: usize) {
        let mut tab = Tab::new([streamed(OTHER, true, vec![caught_up(ATTACHED_AT)])]);
        for on in said {
            tab.queue.sync_hold(*on);
        }

        tab.listen(Vec::new()).await;

        assert_eq!(tab.sent().len(), sent);
        let holds = said.last().is_some_and(|on| *on);
        let hold = Command::HoldWakes { on: true };
        assert_eq!(tab.sent().last() == Some(&hold), holds);
    }
}
