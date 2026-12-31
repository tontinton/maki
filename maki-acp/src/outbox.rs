//! What a client that stays sends to one session of a [`RemoteHost`]: one list of the
//! commands without an ack, oldest first. The caller posts and goes on, in or out of reach
//! of the host. A command goes out at once if there is a stream, and with all the others
//! again on each new one, in order and under its key, which the host acts on once
//! (decision 15). Only a command line of the user goes out once.

use std::collections::HashSet;
use std::future::ready;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use maki_protocol::{
    ApiError, CancelTarget, Command, CommandAck, CommandKey, QueueItemId, Subscription,
    SubscriptionId, UiInput,
};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio_util::task::AbortOnDropHandle;

use crate::connection::{Connection, RpcError, lock};
use crate::native::{API_ERROR, SEND, SendParams, StreamTag};
use crate::remote_host::{RemoteHost, Shared, read, request, transport};

pub(crate) const OFFLINE: &str = "offline, and this command is not kept until the host is back";
pub(crate) const UNANSWERED: &str =
    "the link dropped before the host answered, so the command may have run";
pub(crate) const RESTARTED: &str =
    "the host restarted before it answered, so the command may have run";
pub(crate) const TAKEN_BACK: &str = "taken back before it went out";
pub(crate) const CLOSED: &str = "the session was left before the host answered";

/// Whether `error` is about a prompt that was taken back or a command line, with its answer
/// lost. What the host tells says whether it ran, for a prompt what it told by then.
pub fn is_unanswered(error: &ApiError) -> bool {
    matches!(error, ApiError::Transport { message } if message == UNANSWERED)
}

/// Whether a plugin of the host answers `command`, once its handler is done. That can take
/// as long as it wants, so nobody who leaves waits for it.
pub fn is_for_a_plugin(command: &Command) -> bool {
    matches!(
        command,
        Command::Ui(UiInput::Keys { .. } | UiInput::Run { .. })
    )
}

type Acked = Result<CommandAck, ApiError>;
/// The live end of a subscription: its connection and its stream there.
type Live = (Connection, StreamTag);
type Answer = BoxFuture<'static, (CommandKey, Live, Result<Value, RpcError>)>;

/// Dropping it gives up on every command without an ack.
pub struct Outbox {
    inner: Arc<Inner>,
    _reader: AbortOnDropHandle<()>,
}

struct Inner {
    host: Arc<Shared>,
    queue: Mutex<Queue>,
    answers: UnboundedSender<Answer>,
}

struct Queue {
    subscription: SubscriptionId,
    /// In the order they go out. Not bounded: a person makes each of them, and a tab holds
    /// his prompts for as long all the same.
    entries: Vec<Entry>,
    /// How many [`Outbox::drained`] waits for.
    waiting: watch::Sender<usize>,
    /// Set once the host is out of reach for good, or the caller closed it.
    gone: Option<ApiError>,
}

struct Entry {
    /// Names the subscription it last went out under.
    params: SendParams,
    /// The stream it last went out beside. `None` for one that never did. With any but the
    /// live one the answer is lost, and the host may have acted on it.
    sent: Option<StreamTag>,
    reply: oneshot::Sender<Acked>,
    /// Those of the prompt this one takes back, see [`Queue::leave_to_removals`].
    taken_back: Vec<oneshot::Sender<Acked>>,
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
        let params = SendParams {
            subscription: self.subscription.clone(),
            key,
            command,
        };
        let entry = Entry {
            params,
            sent: None,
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
        let commands = self.entries.iter().map(|entry| &entry.params.command);
        let waiting = commands.filter(|command| !is_for_a_plugin(command));
        self.waiting.send_replace(waiting.count());
    }

    /// The user took a prompt back whose answer `is_lost`. Sent again it would run before the
    /// host reads that, so only the removal goes. If just the stream dropped, the prompt still
    /// waits its turn on the host, ahead of its removal. So nobody knows what became of it
    /// before that one is answered, and both are answered then.
    fn leave_to_removals(&mut self, is_lost: impl Fn(&Entry) -> bool) {
        let commands = self.entries.iter().map(|entry| &entry.params.command);
        let items = commands.filter_map(taken_back_by);
        let items: HashSet<String> = items.map(|item| item.0.clone()).collect();
        let is_left = |entry: &mut Entry| is_lost(entry) && items.contains(&entry.params.key.0);
        let prompts: Vec<Entry> = self.entries.extract_if(.., is_left).collect();
        for prompt in prompts {
            let mut entries = self.entries.iter_mut();
            let removal = entries.find(|entry| {
                let item = taken_back_by(&entry.params.command);
                item.is_some_and(|item| item.0 == prompt.params.key.0)
            });
            if let Some(removal) = removal {
                removal.taken_back.push(prompt.reply);
            }
        }
        self.tell_waiting();
    }
}

impl Outbox {
    /// Sends what is posted through `host`, as `subscription`. Spawns a task,
    /// so it needs a runtime.
    pub fn new(host: &RemoteHost, subscription: &Subscription) -> Self {
        let (answers, coming) = unbounded_channel();
        let inner = Arc::new(Inner {
            host: Arc::clone(&host.shared),
            queue: Mutex::new(Queue {
                subscription: subscription.id.clone(),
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
        let mut queue = lock(&self.inner.queue);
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
        let mut queue = lock(&self.inner.queue);
        queue.settle(&Err(transport(RESTARTED)), |entry| {
            entry.sent.is_some() && could_repeat(&entry.params.command)
        });
        let again = again.into_iter();
        let (again, acks): (Vec<_>, Vec<_>) = again
            .map(|(key, command)| queue.entry(key, command))
            .unzip();
        let (prompts, settings): (Vec<_>, Vec<_>) = again
            .into_iter()
            .partition(|entry| could_repeat(&entry.params.command));
        let last_sent = queue.entries.iter().rposition(|it| it.sent.is_some());
        let went_out = last_sent.map_or(0, |at| at + 1);
        queue.entries.splice(went_out..went_out, prompts);
        queue.entries.splice(0..0, settings);
        self.inner.goes_on(&mut queue, id);
        acks
    }

    /// What was posted and never went out, so no host acted on it.
    pub fn unsent(&self) -> HashSet<CommandKey> {
        let queue = lock(&self.inner.queue);
        let unsent = queue.entries.iter().filter(|entry| entry.sent.is_none());
        unsent.map(|entry| entry.params.key.clone()).collect()
    }

    /// Takes the command before it returns, so commands go out in the order
    /// posted. The future is only its ack or refusal, and dropping it takes
    /// nothing back.
    ///
    /// Out of reach of the host, a command that must not act late is refused
    /// at once. A draft that a newer one replaced counts as accepted. An item
    /// taken back before it went out never does.
    pub fn post(&self, key: CommandKey, command: Command) -> BoxFuture<'static, Acked> {
        let mut queue = lock(&self.inner.queue);
        if let Some(gone) = &queue.gone {
            return answered(Err(gone.clone()));
        }
        let live = self.inner.host.live(&queue.subscription);
        if live.is_none() && must_not_wait(&command) {
            return answered(Err(transport(OFFLINE)));
        }
        // The host never heard of the item, so there is nothing to tell it.
        if let Some(item) = taken_back_by(&command)
            && queue.settle(&Err(transport(TAKEN_BACK)), |entry| {
                entry.sent.is_none() && entry.params.key.0 == item.0
            })
        {
            return answered(Ok(CommandAck::Accepted));
        }
        // A draft says all the ones before it did. One that went out goes again first, or
        // the host could act on it after this one.
        if matches!(command, Command::SetDraft { .. }) {
            queue.settle(&Ok(CommandAck::Accepted), |entry| {
                entry.sent.is_none() && matches!(entry.params.command, Command::SetDraft { .. })
            });
        }
        let (entry, ack) = queue.entry(key, command);
        queue.entries.push(entry);
        self.inner.flush(&mut queue, live);
        ack
    }

    /// Resolves once nothing waits for an answer but what [`is_for_a_plugin`].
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

/// Until the host is gone or the [`Outbox`] is dropped.
async fn read_answers(inner: Arc<Inner>, mut coming: UnboundedReceiver<Answer>) {
    let mut answers = FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            Some(answer) = coming.recv() => answers.push(answer),
            Some((key, live, answer)) = answers.next() => inner.answered(&key, live, answer),
            gone = inner.host.given_up() => return inner.give_up(gone),
        }
    }
}

impl Inner {
    fn goes_on(&self, queue: &mut Queue, id: SubscriptionId) {
        queue.subscription = id;
        let live = self.host.live(&queue.subscription);
        self.flush(queue, live);
    }

    /// Writes all that did not go out beside the `live` stream yet, oldest first.
    fn flush(&self, queue: &mut Queue, live: Option<Live>) {
        let stream = live.as_ref().map(|(_, stream)| *stream);
        let is_on_its_way = |entry: &Entry| stream.is_some() && entry.sent == stream;
        queue.leave_to_removals(|entry| !is_on_its_way(entry));
        let Some(live) = live else {
            return;
        };
        // A `git push` that comes late is worse than one that is missing.
        queue.settle(&Err(transport(UNANSWERED)), |entry| {
            let is_lost = entry.sent.is_some() && !is_on_its_way(entry);
            is_lost && matches!(entry.params.command, Command::Shell { .. })
        });
        let waiting = queue.entries.iter_mut();
        for entry in waiting.filter(|entry| !is_on_its_way(entry)) {
            entry.params.subscription = queue.subscription.clone();
            entry.sent = stream;
            let (key, live) = (entry.params.key.clone(), live.clone());
            let answer = request(&live.0, SEND, &entry.params);
            let answer = async move {
                let answer = match answer {
                    Ok(answer) => answer.await,
                    Err(error) => Err(RpcError::internal(error.to_string())),
                };
                (key, live, answer)
            };
            let _ = self.answers.send(answer.boxed());
        }
    }

    /// A command the host did not answer, or whose subscription it knows no more, stays for
    /// the next one. Its stream ends for either.
    fn answered(&self, key: &CommandKey, live: Live, answer: Result<Value, RpcError>) {
        let (conn, stream) = live;
        let is_refusal = answer.as_ref().is_err_and(|error| error.code == API_ERROR);
        let acked: Acked = read(SEND, answer);
        let mut queue = lock(&self.queue);
        let stays = match &acked {
            // Any other failure on a link that is up would only come back.
            Err(ApiError::Transport { .. }) => is_refusal || conn.is_closed(),
            Err(ApiError::NotSubscribed { .. } | ApiError::Ended { .. }) => true,
            _ => false,
        };
        if stays {
            let live = self.host.live(&queue.subscription);
            return self.flush(&mut queue, live);
        }
        // One that went out again since waits for the answer to that. This one may be of the
        // host before a restart, as a restart of the session alone keeps the link up.
        queue.settle(&acked, |entry| {
            entry.params.key == *key && entry.sent == Some(stream)
        });
    }

    fn give_up(&self, gone: ApiError) {
        let mut queue = lock(&self.queue);
        queue.settle(&Err(gone.clone()), |_| true);
        queue.gone = Some(gone);
    }
}
