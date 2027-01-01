//! What a client that stays sends to one session, over nothing but [`SessionApi::send`] and
//! the state of its [`HostLink`]: one list of the commands without an answer, oldest first. The
//! caller posts and goes on, in or out of reach of the host. A command goes out at once if
//! there is a stream, and with all the others again on each new one, in order and under its
//! key, which the host acts on once (decision 15). Only a command line of the user goes out
//! once.
//!
//! A host answers each command, if only with a refusal. [`ApiError::Transport`] says that
//! nobody did, which a host of this process never says, so there the list is empty but for
//! what is on its way.

use std::collections::HashSet;
use std::future::{pending, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::coop::unconstrained;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

use crate::{
    ApiError, CancelTarget, Command, CommandAck, CommandKey, QueueItemId, SessionApi, Subscription,
    SubscriptionId,
};

pub const OFFLINE: &str = "offline, and this command is not kept until the host is back";
pub const UNANSWERED: &str =
    "the link dropped before the host answered, so the command may have run";
pub const RESTARTED: &str = "the host restarted before it answered, so the command may have run";
pub const TAKEN_BACK: &str = "taken back before it went out";
pub const CLOSED: &str = "the session was left before the host answered";

/// Whether `error` is about a prompt that was taken back or a command line, with its answer
/// lost. What the host tells says whether it ran, for a prompt what it told by then.
pub fn is_unanswered(error: &ApiError) -> bool {
    matches!(error, ApiError::Transport { message } if message == UNANSWERED)
}

/// Whether a plugin of the host answers `command`, once its handler is done. That can take
/// as long as it wants, so nobody who leaves waits for it.
pub fn is_for_a_plugin(command: &Command) -> bool {
    matches!(command, Command::Ui(input) if input.is_for_a_plugin())
}

/// Whether calls reach the host now.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkState {
    Up,
    /// Dialing again. Calls wait.
    Down {
        /// When it was noticed. A link that went quiet shows only by a probe.
        since: Instant,
        /// What the last dial failed with. `None` until one did.
        why: Option<String>,
    },
    /// Out of reach for good. Every call fails with this.
    Gone(ApiError),
}

/// The way of a client to its host.
pub trait HostLink: Send + Sync {
    /// Changes as the host is lost and reached again. `Gone` comes last.
    fn state(&self) -> watch::Receiver<LinkState>;

    /// The stream that the client reads `subscription` on, by a number no other stream has.
    /// `None` while a command would not get there, and once that stream ended, which the
    /// client answers with a new subscription.
    fn stream(&self, subscription: &SubscriptionId) -> Option<u64>;
}

/// The way to a host of this process, which is there for as long as anybody asks.
pub struct SameProcess;

impl HostLink for SameProcess {
    fn state(&self) -> watch::Receiver<LinkState> {
        watch::channel(LinkState::Up).1
    }

    fn stream(&self, _subscription: &SubscriptionId) -> Option<u64> {
        Some(0)
    }
}

type Acked = Result<CommandAck, ApiError>;
type Answer = BoxFuture<'static, (CommandKey, Trip, Acked)>;

/// Dropping it gives up on every command without an ack.
pub struct Outbox {
    inner: Arc<Inner>,
    _reader: AbortOnDropHandle<()>,
}

struct Inner {
    host: Arc<dyn SessionApi>,
    link: Arc<dyn HostLink>,
    queue: Mutex<Queue>,
    answers: UnboundedSender<Answer>,
}

struct Queue {
    subscription: SubscriptionId,
    /// Counts the subscriptions, since those of a host of this process are all on one stream.
    round: u64,
    /// In the order they go out. Not bounded: a person makes each of them, and a tab holds
    /// his prompts for as long all the same.
    entries: Vec<Entry>,
    /// How many [`Outbox::drained`] waits for.
    waiting: watch::Sender<usize>,
    /// Set once the host is out of reach for good, or the caller closed it.
    gone: Option<ApiError>,
}

struct Entry {
    key: CommandKey,
    command: Command,
    sent: Sent,
    reply: oneshot::Sender<Acked>,
    /// Those of the prompt this one takes back, see [`Queue::leave_to_removals`].
    taken_back: Vec<oneshot::Sender<Acked>>,
}

/// Beside which stream a command went out, and in which round.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Trip {
    stream: u64,
    round: u64,
}

/// How a command last went out. Beside any stream but the live one its answer is lost, and the
/// host may have acted on it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Sent {
    Never,
    /// The answer is still to come.
    On(Trip),
    /// The host did not take it, or nobody knows.
    Lost(Trip),
}

impl Sent {
    /// Whether it need not go out on the trip `next`. A lost one waits for the next
    /// subscription, or a host on its way out would get it over and over.
    fn rests(self, next: Trip) -> bool {
        match self {
            Self::Never => false,
            Self::On(trip) => trip.stream == next.stream,
            Self::Lost(trip) => trip == next,
        }
    }
}

/// Whether nobody carried the command out, so it stays for the next subscription. The stream
/// ends for each of these.
fn is_untaken(acked: &Acked) -> bool {
    matches!(
        acked,
        Err(ApiError::Transport { .. } | ApiError::NotSubscribed { .. } | ApiError::Ended { .. })
    )
}

/// Whether `command` is refused out of reach of the host, as the session may have moved on
/// by the time it got there. All else names what it acts on, or is what the user wants
/// whenever it arrives.
fn must_not_wait(command: &Command) -> bool {
    is_for_a_plugin(command)
        || matches!(
            command,
            Command::Rewind { .. }
                | Command::Shell { .. }
                | Command::RemovePermissionRule { .. }
                | Command::EndInput
                | Command::Cancel {
                    target: CancelTarget::All,
                }
        )
}

/// Whether `command` could act twice if it went out again to a host that restarted, which
/// knows no key any more. The caller finds a prompt in the transcript. All else only sets or
/// names something.
fn could_repeat(command: &Command) -> bool {
    must_not_wait(command)
        || matches!(
            command,
            Command::Prompt { .. }
                | Command::Steer { .. }
                | Command::Compact { .. }
                | Command::SubagentSend { .. }
                | Command::DrawCall { click: Some(_), .. }
        )
}

/// The item `command` takes back, if it does.
fn taken_back_by(command: &Command) -> Option<&QueueItemId> {
    match command {
        Command::QueueRemove { item }
        | Command::Cancel {
            target: CancelTarget::Item { item },
        } => Some(item),
        _ => None,
    }
}

impl Queue {
    /// Returns the entry, and its ack to come.
    fn entry(&self, key: CommandKey, command: Command) -> (Entry, BoxFuture<'static, Acked>) {
        let (reply, answer) = oneshot::channel();
        let entry = Entry {
            key,
            command,
            sent: Sent::Never,
            reply,
            taken_back: Vec::new(),
        };
        let ack = async move { answer.await.unwrap_or_else(|_| Err(transport(CLOSED))) };
        (entry, ack.boxed())
    }

    /// Answers every command `which` picks out, and says whether there was one. A caller
    /// that let go of the ack needs no answer. Each change of the list ends here or in
    /// [`Self::leave_to_removals`], so both also tell how many are left.
    fn settle(&mut self, acked: &Acked, which: impl Fn(&Entry) -> bool) -> bool {
        let before = self.entries.len();
        for entry in self.entries.extract_if(.., |entry| which(entry)) {
            let _ = entry.reply.send(acked.clone());
            for prompt in entry.taken_back {
                let _ = prompt.send(Err(transport(UNANSWERED)));
            }
        }
        self.tell_waiting();
        self.entries.len() < before
    }

    fn tell_waiting(&self) {
        let commands = self.entries.iter().map(|entry| &entry.command);
        let waiting = commands.filter(|command| !is_for_a_plugin(command));
        self.waiting.send_replace(waiting.count());
    }

    /// The user took a prompt back whose answer `is_lost`. Sent again it would run before the
    /// host reads that, so only the removal goes. If just the stream dropped, the prompt still
    /// waits its turn on the host, ahead of its removal. So nobody knows what became of it
    /// before that one is answered, and both are answered then.
    fn leave_to_removals(&mut self, is_lost: impl Fn(&Entry) -> bool) {
        let commands = self.entries.iter().map(|entry| &entry.command);
        let items = commands.filter_map(taken_back_by);
        let items: HashSet<String> = items.map(|item| item.0.clone()).collect();
        let is_left = |entry: &mut Entry| is_lost(entry) && items.contains(&entry.key.0);
        let prompts: Vec<Entry> = self.entries.extract_if(.., is_left).collect();
        for prompt in prompts {
            let mut entries = self.entries.iter_mut();
            let removal = entries.find(|entry| {
                let item = taken_back_by(&entry.command);
                item.is_some_and(|item| item.0 == prompt.key.0)
            });
            if let Some(removal) = removal {
                removal.taken_back.push(prompt.reply);
            }
        }
        self.tell_waiting();
    }
}

impl Outbox {
    /// Sends what is posted to `host`, as `subscription`. Spawns a task, so it needs a
    /// runtime.
    pub fn new(
        host: Arc<dyn SessionApi>,
        link: Arc<dyn HostLink>,
        subscription: &Subscription,
    ) -> Self {
        let (answers, coming) = unbounded_channel();
        let inner = Arc::new(Inner {
            host,
            link,
            queue: Mutex::new(Queue {
                subscription: subscription.id.clone(),
                round: 0,
                entries: Vec::new(),
                waiting: watch::channel(0).0,
                gone: None,
            }),
            answers,
        });
        let reader = tokio::spawn(read_answers(Arc::clone(&inner), coming));
        Self {
            inner,
            _reader: AbortOnDropHandle::new(reader),
        }
    }

    /// The caller's stream ended and it subscribed to the same log again. Nothing goes out
    /// between the two, since a command needs a stream its caller reads.
    pub fn subscribed(&self, subscription: &Subscription) {
        let mut queue = self.inner.queue();
        self.inner.goes_on(&mut queue, subscription.id.clone());
    }

    /// [`Self::subscribed`] on a host that restarted, which knows no key of before. All that
    /// went out and could act twice is refused, and `again` is what the caller wants done all
    /// the same, oldest first. Its prompts go ahead of what never went out. Its settings are
    /// those the last host had, so they go ahead of all that was asked for since. Returns the
    /// acks of `again`, in its order.
    pub fn restarted(
        &self,
        id: SubscriptionId,
        again: Vec<(CommandKey, Command)>,
    ) -> Vec<BoxFuture<'static, Acked>> {
        let mut queue = self.inner.queue();
        queue.settle(&Err(transport(RESTARTED)), |entry| {
            entry.sent != Sent::Never && could_repeat(&entry.command)
        });
        let again = again.into_iter();
        let (again, acks): (Vec<_>, Vec<_>) = again
            .map(|(key, command)| queue.entry(key, command))
            .unzip();
        let (prompts, settings): (Vec<_>, Vec<_>) = again
            .into_iter()
            .partition(|entry| could_repeat(&entry.command));
        let last_sent = queue.entries.iter().rposition(|it| it.sent != Sent::Never);
        let went_out = last_sent.map_or(0, |at| at + 1);
        queue.entries.splice(went_out..went_out, prompts);
        queue.entries.splice(0..0, settings);
        self.inner.goes_on(&mut queue, id);
        acks
    }

    /// What was posted and never went out, so no host acted on it.
    pub fn unsent(&self) -> HashSet<CommandKey> {
        let queue = self.inner.queue();
        let unsent = queue
            .entries
            .iter()
            .filter(|entry| entry.sent == Sent::Never);
        unsent.map(|entry| entry.key.clone()).collect()
    }

    /// Takes the command before it returns, so commands go out in the order
    /// posted. The future is only its ack or refusal, and dropping it takes
    /// nothing back.
    ///
    /// Out of reach of the host, a command that must not act late is refused
    /// at once. A draft that a newer one replaced counts as accepted. An item
    /// taken back before it went out never does.
    pub fn post(&self, key: CommandKey, command: Command) -> BoxFuture<'static, Acked> {
        let mut queue = self.inner.queue();
        if let Some(gone) = &queue.gone {
            return answered(Err(gone.clone()));
        }
        let live = self.inner.link.stream(&queue.subscription);
        if live.is_none() && must_not_wait(&command) {
            return answered(Err(transport(OFFLINE)));
        }
        // The host never heard of the item, so there is nothing to tell it.
        if let Some(item) = taken_back_by(&command)
            && queue.settle(&Err(transport(TAKEN_BACK)), |entry| {
                entry.sent == Sent::Never && entry.key.0 == item.0
            })
        {
            return answered(Ok(CommandAck::Accepted));
        }
        // A draft says all the ones before it did. One that went out goes again first, or
        // the host could act on it after this one.
        if matches!(command, Command::SetDraft { .. }) {
            queue.settle(&Ok(CommandAck::Accepted), |entry| {
                entry.sent == Sent::Never && matches!(entry.command, Command::SetDraft { .. })
            });
        }
        let (entry, ack) = queue.entry(key, command);
        queue.entries.push(entry);
        self.inner.flush(&mut queue, live);
        ack
    }

    /// Resolves once nothing waits for an answer but what [`is_for_a_plugin`].
    pub async fn drained(&self) {
        let mut waiting = self.inner.queue().waiting.subscribe();
        let _ = waiting.wait_for(|waiting| *waiting == 0).await;
    }

    /// The caller needs the session no more, or it is over. All that waits and all that
    /// comes is refused with `why`, though the host may have what went out.
    pub fn close(&self, why: ApiError) {
        self.inner.give_up(why);
    }
}

fn answered(acked: Acked) -> BoxFuture<'static, Acked> {
    ready(acked).boxed()
}

/// Resolves once the host is out of reach for good, with why.
async fn given_up(mut state: watch::Receiver<LinkState>) -> ApiError {
    let why = match state.wait_for(|it| matches!(it, LinkState::Gone(_))).await {
        Ok(it) => match &*it {
            LinkState::Gone(error) => Some(error.clone()),
            _ => None,
        },
        // Nobody is left to say so, as for a host of this process.
        Err(_) => None,
    };
    match why {
        Some(why) => why,
        None => pending().await,
    }
}

/// Until the host is gone or the [`Outbox`] is dropped.
async fn read_answers(inner: Arc<Inner>, mut coming: UnboundedReceiver<Answer>) {
    let mut answers = FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            Some(answer) = coming.recv() => answers.push(answer),
            Some((key, trip, acked)) = answers.next() => inner.answered(&key, trip, &acked),
            gone = given_up(inner.link.state()) => return inner.give_up(gone),
        }
    }
}

impl Inner {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn goes_on(&self, queue: &mut Queue, id: SubscriptionId) {
        queue.subscription = id;
        queue.round += 1;
        let live = self.link.stream(&queue.subscription);
        self.flush(queue, live);
    }

    /// Sends all that has yet to go out beside the `live` stream, oldest first.
    fn flush(&self, queue: &mut Queue, live: Option<u64>) {
        let round = queue.round;
        let next = live.map(|stream| Trip { stream, round });
        let rests = |entry: &Entry| next.is_some_and(|next| entry.sent.rests(next));
        queue.leave_to_removals(|entry| !rests(entry));
        let Some(next) = next else {
            return;
        };
        // A `git push` that comes late is worse than one that is missing.
        queue.settle(&Err(transport(UNANSWERED)), |entry| {
            let is_lost = entry.sent != Sent::Never && !rests(entry);
            is_lost && matches!(entry.command, Command::Shell { .. })
        });
        let waiting = queue.entries.iter_mut();
        for entry in waiting.filter(|entry| !rests(entry)) {
            entry.sent = Sent::On(next);
            let (key, command) = (entry.key.clone(), entry.command.clone());
            let answer = self.send(queue.subscription.clone(), key, command, next);
            let _ = self.answers.send(answer);
        }
    }

    /// Polled once before this returns. Then the host has the command, or its place in line,
    /// ahead of the next one, whichever of them the reader polls first.
    fn send(
        &self,
        subscription: SubscriptionId,
        key: CommandKey,
        command: Command,
        trip: Trip,
    ) -> Answer {
        let host = Arc::clone(&self.host);
        let named = key.clone();
        let mut answer = async move { host.send(&subscription, named, command).await }.boxed();
        // A task that did a lot already would else find every lock of the host taken.
        let at_once = unconstrained(&mut answer).now_or_never();
        async move {
            let acked = match at_once {
                Some(acked) => acked,
                None => answer.await,
            };
            (key, trip, acked)
        }
        .boxed()
    }

    fn answered(&self, key: &CommandKey, trip: Trip, acked: &Acked) {
        let mut queue = self.queue();
        // One that went out again since waits for the answer to that. This one may be of the
        // host before a restart, as a restart of the session alone keeps the link up.
        let is_it = |entry: &Entry| entry.key == *key && entry.sent == Sent::On(trip);
        if !is_untaken(acked) {
            queue.settle(acked, is_it);
            return;
        }
        if let Some(entry) = queue.entries.iter_mut().find(|entry| is_it(entry)) {
            entry.sent = Sent::Lost(trip);
        }
        let live = self.link.stream(&queue.subscription);
        self.flush(&mut queue, live);
    }

    fn give_up(&self, gone: ApiError) {
        let mut queue = self.queue();
        queue.settle(&Err(gone.clone()), |_| true);
        queue.gone = Some(gone);
    }
}

fn transport(message: &str) -> ApiError {
    ApiError::Transport {
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use futures::stream;
    use test_case::test_case;
    use tokio::sync::Semaphore;
    use tokio::task::yield_now;

    use super::*;
    use crate::{
        HostInfo, ListFilter, LogEpoch, OpenSession, SessionId, SessionInfo, SessionSummary,
        SessionTotals, SubscribeRequest,
    };

    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const SUBSCRIPTION: &str = "sub";
    const NOT_IN_LINE: &str = "a command had no place on the host as its post returned";

    /// A host of this process, whose commands wait for their turn.
    struct Host {
        turn: Semaphore,
        /// Its subscription ended.
        refuses: AtomicBool,
        taken: Mutex<Vec<CommandKey>>,
    }

    impl Host {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                turn: Semaphore::new(1),
                refuses: AtomicBool::new(false),
                taken: Mutex::default(),
            })
        }

        fn taken(&self) -> Vec<CommandKey> {
            self.taken.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SessionApi for Host {
        async fn send(
            &self,
            sub: &SubscriptionId,
            key: CommandKey,
            _cmd: Command,
        ) -> Result<CommandAck, ApiError> {
            let _turn = self.turn.acquire().await.unwrap();
            if self.refuses.load(Ordering::Relaxed) {
                let subscription = sub.clone();
                return Err(ApiError::NotSubscribed { subscription });
            }
            self.taken.lock().unwrap().push(key);
            Ok(CommandAck::Accepted)
        }

        async fn open(&self, _req: OpenSession) -> Result<SessionInfo, ApiError> {
            unreachable!()
        }

        async fn list(&self, _filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
            unreachable!()
        }

        async fn subscribe(&self, _req: SubscribeRequest) -> Result<Subscription, ApiError> {
            unreachable!()
        }

        async fn detach(&self, _sub: &SubscriptionId) -> Result<(), ApiError> {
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

    fn subscription() -> Subscription {
        Subscription {
            id: SubscriptionId(SUBSCRIPTION.into()),
            epoch: LogEpoch(SUBSCRIPTION.into()),
            resumed: false,
            events: stream::empty().boxed(),
        }
    }

    fn outbox(host: &Arc<Host>) -> Outbox {
        let link = Arc::new(SameProcess);
        Outbox::new(Arc::clone(host) as _, link, &subscription())
    }

    fn key(name: &str) -> CommandKey {
        CommandKey(name.into())
    }

    fn end_input() -> Command {
        Command::EndInput
    }

    /// Two prompts would change places if one of them came late to the line. The task of a tab
    /// that did a lot since its last pause finds every lock taken.
    #[test_case(false ; "a_fresh_task")]
    #[test_case(true ; "a_task_that_used_up_its_turn")]
    #[tokio::test]
    async fn a_command_has_its_place_as_the_post_returns(is_spent: bool) {
        let host = Host::new();
        let outbox = outbox(&host);
        while is_spent && host.turn.acquire().now_or_never().is_some() {}

        let first = outbox.post(key(FIRST), end_input());
        assert_eq!(host.taken(), [key(FIRST)], "{NOT_IN_LINE}");
        let second = outbox.post(key(SECOND), end_input());
        assert_eq!(host.taken(), [key(FIRST), key(SECOND)], "{NOT_IN_LINE}");

        assert_eq!(first.await, Ok(CommandAck::Accepted));
        assert_eq!(second.await, Ok(CommandAck::Accepted));
        outbox.drained().await;
        assert!(outbox.inner.queue().entries.is_empty());
    }

    /// The refusal can come in on either side of the next subscription.
    #[test_case(true ; "ahead_of_the_next_subscription")]
    #[test_case(false ; "behind_it")]
    #[tokio::test]
    async fn what_a_host_did_not_take_goes_out_once_more(is_heard: bool) {
        let host = Host::new();
        let outbox = outbox(&host);
        host.refuses.store(true, Ordering::Relaxed);
        let ack = outbox.post(key(FIRST), end_input());
        if is_heard {
            while !matches!(outbox.inner.queue().entries[0].sent, Sent::Lost(_)) {
                yield_now().await;
            }
        }
        host.refuses.store(false, Ordering::Relaxed);

        outbox.subscribed(&subscription());
        assert_eq!(ack.await, Ok(CommandAck::Accepted));
        assert_eq!(host.taken(), [key(FIRST)]);
    }
}
