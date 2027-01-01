//! What a client that stays sends to one session, over nothing but [`SessionApi::send`] and
//! the state of its [`HostLink`]: one list of the commands without an answer, oldest first. One
//! task owns it, which posts to it and reads the answers as it reads its events. A command goes
//! out at once if there is a stream, and with all the others again on each new one, in order and
//! under its key, which the host acts on once (decision 15). Only a command line of the user goes
//! out once. The next host knows no key of the last one, so nothing here goes on with it: its
//! caller starts over with a list of its own.
//!
//! A host answers each command, if only with a refusal. [`ApiError::Transport`] says that
//! nobody did, which a host of this process never says, so there the list is empty but for
//! what is on its way.

use std::collections::{HashSet, VecDeque};
use std::future::pending;
use std::sync::Arc;

use futures::future::{BoxFuture, Fuse};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use tokio::sync::watch;
use tokio::task::coop::unconstrained;
use tokio::time::Instant;

use crate::{
    ApiError, CancelTarget, Command, CommandAck, CommandKey, QueueItemId, SessionApi, Subscription,
    SubscriptionId,
};

pub const OFFLINE: &str = "offline, and this command is not kept until the host is back";
pub const UNANSWERED: &str =
    "the link dropped before the host answered, so the command may have run";
pub const TAKEN_BACK: &str = "taken back before it went out";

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

pub type Acked = Result<CommandAck, ApiError>;
type Answer = BoxFuture<'static, (CommandKey, Trip, Acked)>;

/// `T` is what a command was sent for, and its answer comes back with it. Dropping the outbox
/// gives up on every command without an ack.
pub struct Outbox<T> {
    host: Arc<dyn SessionApi>,
    link: Arc<dyn HostLink>,
    subscription: SubscriptionId,
    /// Counts the subscriptions, since those of a host of this process are all on one stream.
    round: u64,
    /// In the order they go out. Not bounded: a person makes each of them, and a tab holds
    /// his prompts for as long all the same.
    entries: Vec<Entry<T>>,
    /// Of the entries that went out.
    answers: FuturesUnordered<Answer>,
    /// No entries any more, and [`Self::next_answer`] has yet to say so.
    settled: VecDeque<(T, Acked)>,
    /// Resolves once the host is out of reach for good.
    given_up: Fuse<BoxFuture<'static, ApiError>>,
    /// Set by then, or once the caller closed it.
    gone: Option<ApiError>,
}

struct Entry<T> {
    key: CommandKey,
    command: Command,
    sent: Sent,
    asked: T,
    /// Those of the prompt this one takes back, see [`Outbox::leave_to_removals`].
    taken_back: Vec<T>,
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

impl<T> Outbox<T> {
    /// Sends what is posted to `host`, as `subscription`.
    pub fn new(
        host: Arc<dyn SessionApi>,
        link: Arc<dyn HostLink>,
        subscription: &Subscription,
    ) -> Self {
        Self {
            given_up: given_up(link.state()).boxed().fuse(),
            host,
            link,
            subscription: subscription.id.clone(),
            round: 0,
            entries: Vec::new(),
            answers: FuturesUnordered::new(),
            settled: VecDeque::new(),
            gone: None,
        }
    }

    /// The caller's stream ended and it subscribed to the same log again. Nothing goes out
    /// between the two, since a command needs a stream its caller reads.
    pub fn subscribed(&mut self, subscription: &Subscription) {
        self.subscription = subscription.id.clone();
        self.round += 1;
        let live = self.link.stream(&self.subscription);
        self.flush(live);
    }

    /// The command has its place on the host before this returns, so commands go out in the
    /// order posted. Its ack or refusal comes from [`Self::next_answer`].
    ///
    /// Out of reach of the host, a command that must not act late is refused
    /// at once. A draft that a newer one replaced counts as accepted. An item
    /// taken back before it went out never does.
    pub fn post(&mut self, key: CommandKey, command: Command, asked: T) {
        if let Some(gone) = &self.gone {
            return self.settled.push_back((asked, Err(gone.clone())));
        }
        let live = self.link.stream(&self.subscription);
        if live.is_none() && must_not_wait(&command) {
            return self.settled.push_back((asked, Err(transport(OFFLINE))));
        }
        // The host never heard of the item, so there is nothing to tell it.
        if let Some(item) = taken_back_by(&command)
            && self.settle(&Err(transport(TAKEN_BACK)), |entry| {
                entry.sent == Sent::Never && entry.key.0 == item.0
            })
        {
            return self.settled.push_back((asked, Ok(CommandAck::Accepted)));
        }
        // A draft says all the ones before it did. One that went out goes again first, or
        // the host could act on it after this one.
        if matches!(command, Command::SetDraft { .. }) {
            self.settle(&Ok(CommandAck::Accepted), |entry| {
                entry.sent == Sent::Never && matches!(entry.command, Command::SetDraft { .. })
            });
        }
        self.entries.push(Entry {
            key,
            command,
            sent: Sent::Never,
            asked,
            taken_back: Vec::new(),
        });
        self.flush(live);
    }

    /// The next ack or refusal, with what its command was sent for. Dropping the future loses
    /// none.
    pub async fn next_answer(&mut self) -> (T, Acked) {
        loop {
            if let Some(settled) = self.settled.pop_front() {
                return settled;
            }
            tokio::select! {
                biased;
                Some((key, trip, acked)) = self.answers.next() => self.answered(&key, trip, &acked),
                gone = &mut self.given_up => self.close(gone),
            }
        }
    }

    /// How many wait for an answer, but for those that [`is_for_a_plugin`].
    pub fn waiting(&self) -> usize {
        let commands = self.entries.iter().map(|entry| &entry.command);
        commands.filter(|command| !is_for_a_plugin(command)).count()
    }

    /// The caller needs the session no more, or it is over. All that waits and all that
    /// comes is refused with `why`, though the host may have what went out.
    pub fn close(&mut self, why: ApiError) {
        self.settle(&Err(why.clone()), |_| true);
        self.gone = Some(why);
    }

    /// Answers every command `which` picks out, and says whether there was one.
    fn settle(&mut self, acked: &Acked, which: impl Fn(&Entry<T>) -> bool) -> bool {
        let before = self.entries.len();
        for entry in self.entries.extract_if(.., |entry| which(entry)) {
            self.settled.push_back((entry.asked, acked.clone()));
            let prompts = entry.taken_back.into_iter();
            let prompts = prompts.map(|asked| (asked, Err(transport(UNANSWERED))));
            self.settled.extend(prompts);
        }
        self.entries.len() < before
    }

    /// The user took a prompt back whose answer `is_lost`. Sent again it would run before the
    /// host reads that, so only the removal goes. If just the stream dropped, the prompt still
    /// waits its turn on the host, ahead of its removal. So nobody knows what became of it
    /// before that one is answered, and both are answered then.
    fn leave_to_removals(&mut self, is_lost: impl Fn(&Entry<T>) -> bool) {
        let commands = self.entries.iter().map(|entry| &entry.command);
        let items = commands.filter_map(taken_back_by);
        let items: HashSet<String> = items.map(|item| item.0.clone()).collect();
        let is_left = |entry: &mut Entry<T>| is_lost(entry) && items.contains(&entry.key.0);
        let prompts: Vec<Entry<T>> = self.entries.extract_if(.., is_left).collect();
        for prompt in prompts {
            let mut entries = self.entries.iter_mut();
            let removal = entries.find(|entry| {
                let item = taken_back_by(&entry.command);
                item.is_some_and(|item| item.0 == prompt.key.0)
            });
            if let Some(removal) = removal {
                removal.taken_back.push(prompt.asked);
            }
        }
    }

    /// Sends all that has yet to go out beside the `live` stream, oldest first.
    fn flush(&mut self, live: Option<u64>) {
        let round = self.round;
        let next = live.map(|stream| Trip { stream, round });
        let rests = |entry: &Entry<T>| next.is_some_and(|next| entry.sent.rests(next));
        self.leave_to_removals(|entry| !rests(entry));
        let Some(next) = next else {
            return;
        };
        // A `git push` that comes late is worse than one that is missing.
        self.settle(&Err(transport(UNANSWERED)), |entry| {
            let is_lost = entry.sent != Sent::Never && !rests(entry);
            is_lost && matches!(entry.command, Command::Shell { .. })
        });
        let waiting = self.entries.iter_mut();
        for entry in waiting.filter(|entry| !rests(entry)) {
            entry.sent = Sent::On(next);
            let (host, subscription) = (Arc::clone(&self.host), self.subscription.clone());
            let (key, command) = (entry.key.clone(), entry.command.clone());
            let answer = send(host, subscription, key, command, next);
            self.answers.push(answer);
        }
    }

    fn answered(&mut self, key: &CommandKey, trip: Trip, acked: &Acked) {
        // One that went out again since waits for the answer to that.
        let is_it = |entry: &Entry<T>| entry.key == *key && entry.sent == Sent::On(trip);
        if !is_untaken(acked) {
            self.settle(acked, is_it);
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|entry| is_it(entry)) {
            entry.sent = Sent::Lost(trip);
        }
        let live = self.link.stream(&self.subscription);
        self.flush(live);
    }
}

/// Polled once before this returns. Then the host has the command, or its place in line,
/// ahead of the next one, whichever of them is polled first from there on.
fn send(
    host: Arc<dyn SessionApi>,
    subscription: SubscriptionId,
    key: CommandKey,
    command: Command,
    trip: Trip,
) -> Answer {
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

fn transport(message: &str) -> ApiError {
    ApiError::Transport {
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use futures::stream;
    use test_case::test_case;
    use tokio::sync::Semaphore;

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

    /// Each command goes by its key.
    fn outbox(host: &Arc<Host>) -> Outbox<&'static str> {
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
        let mut outbox = outbox(&host);
        while is_spent && host.turn.acquire().now_or_never().is_some() {}

        outbox.post(key(FIRST), end_input(), FIRST);
        assert_eq!(host.taken(), [key(FIRST)], "{NOT_IN_LINE}");
        outbox.post(key(SECOND), end_input(), SECOND);
        assert_eq!(host.taken(), [key(FIRST), key(SECOND)], "{NOT_IN_LINE}");

        assert_eq!(outbox.waiting(), 2);
        let mut answered = [outbox.next_answer().await, outbox.next_answer().await];
        answered.sort_by_key(|(name, _)| *name);
        let accepted = [FIRST, SECOND].map(|name| (name, Ok(CommandAck::Accepted)));
        assert_eq!(answered, accepted);
        assert_eq!(outbox.waiting(), 0);
    }

    /// The refusal can come in on either side of the next subscription.
    #[test_case(true ; "ahead_of_the_next_subscription")]
    #[test_case(false ; "behind_it")]
    #[tokio::test]
    async fn what_a_host_did_not_take_goes_out_once_more(is_heard: bool) {
        let host = Host::new();
        let mut outbox = outbox(&host);
        host.refuses.store(true, Ordering::Relaxed);
        outbox.post(key(FIRST), end_input(), FIRST);
        if is_heard {
            assert_eq!(outbox.next_answer().now_or_never(), None);
            assert!(matches!(outbox.entries[0].sent, Sent::Lost(_)));
        }
        host.refuses.store(false, Ordering::Relaxed);

        outbox.subscribed(&subscription());
        let accepted = (FIRST, Ok(CommandAck::Accepted));
        assert_eq!(outbox.next_answer().await, accepted);
        assert_eq!(host.taken(), [key(FIRST)]);
    }
}
