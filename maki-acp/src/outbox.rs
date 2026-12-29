//! What a client that stays sends to one session of a [`RemoteHost`]. The
//! caller posts and goes on, in or out of reach of the host. Commands go out
//! in the order posted, without waiting for each other's ack, and the ones a
//! lost link left unanswered go out again under their keys, which the host
//! acts on once (decision 15).

use std::collections::HashSet;
use std::future::ready;
use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use maki_agent::command::{COMMAND_PREFIX, COMPACT_NAME};
use maki_protocol::{
    ApiError, CancelTarget, Command, CommandAck, CommandKey, LogEpoch, QueueItemId, Subscription,
    SubscriptionId,
};
use serde_json::Value;
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use crate::connection::{Connection, MAX_LINE_BYTES, RpcError, lock};
use crate::native::{API_ERROR, SEND, SendParams};
use crate::remote_host::{RemoteHost, Shared, internal, read, request, transport};

/// Commands on their way at once. Far fewer than the acks a host keeps, so it
/// still knows each one that is sent again.
pub(crate) const IN_FLIGHT_MAX: usize = 64;
/// What may wait for a host that stays away.
pub(crate) const QUEUED_MAX: usize = 1024;
pub(crate) const QUEUED_BYTES_MAX: usize = 64 * 1024 * 1024;
/// The longest command a line has room for, beside its key, its subscription and the call.
const COMMAND_BYTES_MAX: usize = MAX_LINE_BYTES - 512;
/// How long a command waits that a host on its way out did not take. The stream
/// ends with the host, so mostly the next subscription cuts it short.
const RETRY_AFTER: Duration = Duration::from_secs(1);
pub(crate) const OFFLINE: &str = "offline, and this command is not kept until the host is back";
pub(crate) const FULL: &str = "too many commands wait for the host already";
pub(crate) const TOO_LONG: &str = "more than the 32 MiB that go to the host at once";
pub(crate) const UNANSWERED: &str =
    "the link dropped before the host answered, so the command may have run";
pub(crate) const RESTARTED: &str =
    "the host restarted before it answered, so the command may have run";
pub(crate) const TAKEN_BACK: &str = "taken back before it went out";
pub(crate) const CLOSED: &str = "the session was left before the host answered";

/// Whether the host may have acted on a command that an [`Outbox`] refused with `error`.
pub fn may_have_acted(error: &ApiError) -> bool {
    matches!(error, ApiError::Transport { message } if message == UNANSWERED || message == RESTARTED)
}

type Acked = Result<CommandAck, ApiError>;
/// A command that went out again, and its ack to come.
pub type Resent = (CommandKey, BoxFuture<'static, Acked>);
type Answers = FuturesUnordered<BoxFuture<'static, (CommandKey, Result<Value, RpcError>)>>;

/// Dropping it gives up on every command without an ack.
pub struct Outbox {
    inner: Arc<Inner>,
    _sender: AbortOnDropHandle<()>,
}

struct Inner {
    host: Arc<Shared>,
    queue: Mutex<Queue>,
    changed: Notify,
}

struct Queue {
    subscription: SubscriptionId,
    epoch: LogEpoch,
    /// Oldest first.
    entries: Vec<Entry>,
    bytes: usize,
    /// How many there are.
    waiting: watch::Sender<usize>,
    /// Set once the host is out of reach for good, or the caller closed it.
    gone: Option<ApiError>,
}

struct Entry {
    /// Names the subscription it last went out under.
    params: SendParams,
    bytes: usize,
    in_flight: bool,
    /// The epoch it last went out in. The host may have acted on it there.
    sent: Option<LogEpoch>,
    reply: oneshot::Sender<Acked>,
}

/// What becomes of a command that finds no host.
#[derive(Clone, Copy, PartialEq)]
enum Offline {
    /// Goes out once the host is back.
    Keep,
    /// So does only the newest.
    KeepNewest,
    /// Refused, as the session may have moved on by then.
    Refuse,
}

impl Offline {
    /// What is kept names what it acts on, or is what the user wants whenever
    /// it arrives. No wildcard, so a new command has to pick.
    fn of(command: &Command) -> Self {
        match command {
            Command::SetDraft { .. } => Self::KeepNewest,
            Command::Rewind { .. }
            | Command::Shell { .. }
            | Command::RemovePermissionRule { .. }
            | Command::EndInput
            | Command::Cancel {
                target: CancelTarget::All | CancelTarget::Unknown(_),
            }
            | Command::Unknown(_) => Self::Refuse,
            Command::Prompt { .. }
            | Command::QueueRemove { .. }
            | Command::Steer { .. }
            | Command::Cancel {
                target:
                    CancelTarget::Run { .. }
                    | CancelTarget::Subagent { .. }
                    | CancelTarget::Tool { .. }
                    | CancelTarget::Item { .. }
                    | CancelTarget::Btw { .. }
                    | CancelTarget::Shell { .. },
            }
            | Command::Answer { .. }
            | Command::Config { .. }
            | Command::SetTitle { .. }
            | Command::SetCwd { .. }
            | Command::SetPlanFile { .. }
            | Command::Compact { .. }
            | Command::Background { .. }
            | Command::TaskStop { .. }
            | Command::TaskForget { .. }
            | Command::HoldWakes { .. }
            | Command::SubagentSend { .. }
            | Command::Btw { .. }
            | Command::McpToggle { .. }
            | Command::ReadQuota
            | Command::ReadPermissionRules
            | Command::Attend { .. } => Self::Keep,
        }
    }
}

impl Entry {
    /// The future is its ack to come. Fails for a command no line has room for.
    fn new(
        subscription: SubscriptionId,
        key: CommandKey,
        command: Command,
    ) -> Result<(Self, BoxFuture<'static, Acked>), ApiError> {
        let bytes = serde_json::to_vec(&command)
            .map_err(|e| internal(&e))?
            .len();
        if bytes > COMMAND_BYTES_MAX {
            return Err(transport(TOO_LONG));
        }
        let (reply, answer) = oneshot::channel();
        let entry = Self {
            params: SendParams {
                subscription,
                key,
                command,
            },
            bytes,
            in_flight: false,
            sent: None,
            reply,
        };
        let ack = async move { answer.await.unwrap_or_else(|_| Err(transport(CLOSED))) };
        Ok((entry, ack.boxed()))
    }

    fn offline(&self) -> Offline {
        Offline::of(&self.params.command)
    }

    fn is_prompt(&self) -> bool {
        matches!(
            self.params.command,
            Command::Prompt { .. } | Command::Steer { .. }
        )
    }

    /// Whether sending it again in `epoch` could do it twice: the acks of an
    /// earlier one are gone, a prompt is known by its message, and what only
    /// sets or names something does no harm.
    fn could_repeat(&self, epoch: &LogEpoch) -> bool {
        let adds_up = match &self.params.command {
            Command::Compact { .. } | Command::SubagentSend { .. } => true,
            Command::Prompt { input } | Command::Steer { input } => is_compaction(&input.text),
            _ => false,
        };
        adds_up && self.sent.as_ref().is_some_and(|sent| sent != epoch)
    }

    /// A caller that let go of the ack needs no answer.
    fn settle(self, acked: Acked) {
        let _ = self.reply.send(acked);
    }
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

/// Whether the host queues a prompt of `text` as a compaction, which leaves
/// no message it is known by.
fn is_compaction(text: &str) -> bool {
    text.trim()
        .strip_prefix(COMMAND_PREFIX)
        .and_then(|line| line.split(char::is_whitespace).next())
        .is_some_and(|name| name.eq_ignore_ascii_case(COMPACT_NAME))
}

impl Queue {
    fn take(&mut self, at: usize) -> Entry {
        let entry = self.entries.remove(at);
        self.bytes -= entry.bytes;
        self.count();
        entry
    }

    fn count(&self) {
        self.waiting.send_replace(self.entries.len());
    }

    /// Settles every command `which` picks out of those not in flight.
    fn settle(&mut self, acked: &Acked, which: impl Fn(&Entry) -> bool) {
        let settled = self
            .entries
            .extract_if(.., |entry| !entry.in_flight && which(entry));
        for entry in settled {
            self.bytes -= entry.bytes;
            entry.settle(acked.clone());
        }
        self.count();
    }

    /// A draft says all the ones before it did, so they count as accepted.
    /// One that went out may still wait on the host, so it goes again first,
    /// or it could act after the newest.
    fn keep_newest_draft(&mut self) {
        let is_draft = |entry: &Entry| entry.offline() == Offline::KeepNewest;
        let Some(newest) = self.entries.iter().rfind(|entry| is_draft(entry)) else {
            return;
        };
        let newest = newest.params.key.clone();
        self.settle(&Ok(CommandAck::Accepted), |entry| {
            is_draft(entry) && entry.sent.is_none() && entry.params.key != newest
        });
    }

    /// Drops the item `command` takes back, if it waits here: the host would
    /// start it before it reads the command. `true` if the host never heard of
    /// the item, so there is nothing to tell it.
    fn take_back(&mut self, command: &Command) -> bool {
        let Some(item) = taken_back_by(command) else {
            return false;
        };
        let waits = |entry: &Entry| !entry.in_flight && entry.params.key.0 == item.0;
        let Some(at) = self.entries.iter().position(waits) else {
            return false;
        };
        let taken = self.take(at);
        let is_unheard = taken.sent.is_none();
        let why = if is_unheard { TAKEN_BACK } else { UNANSWERED };
        taken.settle(Err(transport(why)));
        is_unheard
    }

    /// What is left waits for the host.
    fn wait(&mut self) {
        self.settle(&Err(transport(OFFLINE)), |entry| {
            entry.offline() == Offline::Refuse
        });
        // They were on their way as the caller took them back, and may never have got
        // there. Sent again they would run before the host reads that.
        let commands = self.entries.iter().map(|entry| &entry.params.command);
        let taken: HashSet<String> = commands
            .filter_map(taken_back_by)
            .map(|item| item.0.clone())
            .collect();
        self.settle(&Err(transport(UNANSWERED)), |entry| {
            taken.contains(&entry.params.key.0)
        });
        self.keep_newest_draft();
    }
}

impl Outbox {
    /// Sends what is posted through `host`, as `subscription`. Spawns a task,
    /// so it needs a runtime.
    pub fn new(host: &RemoteHost, subscription: &Subscription) -> Self {
        let inner = Arc::new(Inner {
            host: Arc::clone(&host.shared),
            queue: Mutex::new(Queue {
                subscription: subscription.id.clone(),
                epoch: subscription.epoch.clone(),
                entries: Vec::new(),
                bytes: 0,
                waiting: watch::channel(0).0,
                gone: None,
            }),
            changed: Notify::new(),
        });
        let sender = tokio::spawn(run(Arc::clone(&inner)));
        Self {
            inner,
            _sender: AbortOnDropHandle::new(sender),
        }
    }

    /// The caller's stream ended and it subscribed again. Nothing goes out
    /// between the two, since a command needs a stream its caller reads.
    pub fn subscribed(&self, subscription: &Subscription) {
        let (id, epoch) = (subscription.id.clone(), subscription.epoch.clone());
        self.restarted(id, epoch, Vec::new(), false);
    }

    /// [`Self::subscribed`] on a host that restarted. It lost `lost`, oldest first, which the
    /// last one had acked, so each goes out again under its key. One that still waits here
    /// keeps its place and its ack, and the others go before the next one that does. Returns
    /// the acks of those others.
    ///
    /// A prompt is known by its message, which a compaction takes. So if the host tells of
    /// one the caller did not know, each prompt that went out `may_have_run`, and is refused.
    pub fn restarted(
        &self,
        id: SubscriptionId,
        epoch: LogEpoch,
        lost: Vec<(CommandKey, Command)>,
        may_have_run: bool,
    ) -> Vec<Resent> {
        let mut resent = Vec::with_capacity(lost.len());
        {
            let mut queue = lock(&self.inner.queue);
            let queue = &mut *queue;
            queue.subscription = id;
            let last = mem::replace(&mut queue.epoch, epoch);
            let mut next = 0;
            for (key, command) in lost {
                let mut waiting = queue.entries.iter();
                if let Some(at) = waiting.position(|entry| entry.params.key == key) {
                    next = next.max(at + 1);
                    continue;
                }
                let made = Entry::new(queue.subscription.clone(), key.clone(), command);
                let ack = match made {
                    Ok((mut entry, ack)) => {
                        entry.sent = Some(last.clone());
                        queue.bytes += entry.bytes;
                        queue.entries.insert(next, entry);
                        next += 1;
                        ack
                    }
                    Err(error) => refused(error),
                };
                resent.push((key, ack));
            }
            queue.count();
            queue.settle(&Err(transport(RESTARTED)), |entry| {
                may_have_run && entry.sent.is_some() && entry.is_prompt()
            });
            queue.wait();
        }
        self.inner.changed.notify_one();
        resent
    }

    /// Takes the command before it returns, so commands go out in the order
    /// posted. The future is only its ack or refusal, and dropping it takes
    /// nothing back.
    ///
    /// Out of reach of the host, a command that must not act late is refused
    /// at once. So is one too long for a line, before it holds up the rest. A
    /// draft that a newer one replaced counts as accepted. An item taken back
    /// before it went out never does.
    pub fn post(&self, key: CommandKey, command: Command) -> BoxFuture<'static, Acked> {
        let mut queue = lock(&self.inner.queue);
        if let Some(gone) = &queue.gone {
            return refused(gone.clone());
        }
        let live = self.inner.host.live(&queue.subscription);
        let offline = Offline::of(&command);
        if live.is_none() && offline == Offline::Refuse {
            return refused(transport(OFFLINE));
        }
        if queue.take_back(&command) {
            return answered(Ok(CommandAck::Accepted));
        }
        let (entry, ack) = match Entry::new(queue.subscription.clone(), key, command) {
            Ok(made) => made,
            Err(error) => return refused(error),
        };
        // At most one draft waits, so it always fits.
        let is_full =
            queue.entries.len() >= QUEUED_MAX || queue.bytes + entry.bytes > QUEUED_BYTES_MAX;
        if is_full && offline != Offline::KeepNewest {
            return refused(transport(FULL));
        }
        queue.bytes += entry.bytes;
        queue.entries.push(entry);
        queue.count();
        queue.keep_newest_draft();
        drop(queue);
        self.inner.changed.notify_one();
        ack
    }

    /// Resolves once nothing waits for an answer.
    pub async fn drained(&self) {
        let mut waiting = lock(&self.inner.queue).waiting.subscribe();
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

fn refused(error: ApiError) -> BoxFuture<'static, Acked> {
    answered(Err(error))
}

/// Serves one connection after the other, until the host is gone or the
/// [`Outbox`] is dropped.
async fn run(inner: Arc<Inner>) {
    loop {
        match inner.host.connection().await {
            Ok(conn) => inner.serve(&conn).await,
            Err(gone) => return inner.give_up(gone),
        }
    }
}

impl Inner {
    /// Sends on `conn` until it closes. Then all it left unanswered waits. A
    /// host given up on may never close it.
    async fn serve(&self, conn: &Connection) {
        let mut answers = Answers::new();
        let mut lane = None;
        let mut held = false;
        loop {
            if held && answers.is_empty() {
                lock(&self.queue).wait();
                let _ = timeout(RETRY_AFTER, self.changed.notified()).await;
                held = false;
                lane = None;
            }
            if !held {
                self.fill(conn, &mut lane, &answers);
            }
            tokio::select! {
                Some((key, answer)) = answers.next() => held |= self.answered(&key, answer, conn),
                () = self.changed.notified() => {}
                () = conn.closed() => break,
                () = self.host.given_up() => return,
            }
        }
        while let Some((key, answer)) = answers.next().await {
            self.answered(&key, answer, conn);
        }
        lock(&self.queue).wait();
    }

    /// Writes what waits, oldest first. The host keeps the order within one
    /// subscription only, so a new one starts once the last is answered.
    fn fill(&self, conn: &Connection, lane: &mut Option<SubscriptionId>, answers: &Answers) {
        let mut queue = lock(&self.queue);
        let queue = &mut *queue;
        if conn.is_closed() || self.host.live(&queue.subscription).is_none() {
            return queue.wait();
        }
        if lane.as_ref() != Some(&queue.subscription) {
            if !answers.is_empty() {
                return;
            }
            *lane = Some(queue.subscription.clone());
        }
        let epoch = queue.epoch.clone();
        queue.settle(&Err(transport(RESTARTED)), |entry| {
            entry.could_repeat(&epoch)
        });
        let waiting = queue.entries.iter_mut().filter(|entry| !entry.in_flight);
        for entry in waiting.take(IN_FLIGHT_MAX - answers.len()) {
            entry.params.subscription = queue.subscription.clone();
            entry.in_flight = true;
            entry.sent = Some(epoch.clone());
            self.host.asked(&entry.params);
            let answer = request(conn, SEND, &entry.params);
            let key = entry.params.key.clone();
            let answer = async move {
                match answer {
                    Ok(answer) => (key, answer.await),
                    Err(e) => (key, Err(RpcError::internal(e.to_string()))),
                }
            };
            answers.push(answer.boxed());
        }
    }

    /// Whether the host cannot take a command of this subscription now, which
    /// its next one mends. A command that is kept goes out again then, and
    /// after a lost link.
    fn answered(
        &self,
        key: &CommandKey,
        answer: Result<Value, RpcError>,
        conn: &Connection,
    ) -> bool {
        let is_lost = conn.is_closed();
        // Any other failure on a link that is up, like a line too long, would
        // only come back.
        let is_refusal = answer.as_ref().is_err_and(|e| e.code == API_ERROR);
        let acked = read(SEND, answer);
        let mut queue = lock(&self.queue);
        let queue = &mut *queue;
        let sent = |entry: &Entry| entry.in_flight && entry.params.key == *key;
        let Some(at) = queue.entries.iter().position(sent) else {
            return false;
        };
        let entry = &mut queue.entries[at];
        entry.in_flight = false;
        self.host.answered(&entry.params, &acked);
        let again = match &acked {
            Err(ApiError::Transport { .. }) => is_lost || is_refusal,
            // A session that ended is over, which closes this, or its host is on its way
            // out, and then the next one takes the command.
            Err(ApiError::NotSubscribed { .. } | ApiError::Ended { .. }) => true,
            _ => false,
        };
        let held = again && !is_lost && entry.params.subscription == queue.subscription;
        if again && entry.offline() != Offline::Refuse {
            return held;
        }
        let acked = match again && !is_refusal {
            true => Err(transport(UNANSWERED)),
            false => acked,
        };
        queue.take(at).settle(acked);
        held
    }

    fn give_up(&self, gone: ApiError) {
        let mut queue = lock(&self.queue);
        for entry in queue.entries.drain(..) {
            entry.settle(Err(gone.clone()));
        }
        queue.bytes = 0;
        queue.count();
        queue.gone = Some(gone);
    }
}
