//! The [`Outbox`] of a client that stays, against a real host behind links
//! that break at any byte, and against hosts the test speaks for.

use std::collections::BTreeSet;
use std::future::poll_fn;
use std::io;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, join};
use futures::{FutureExt, StreamExt};
use maki_agent::pick::PickDid;
use maki_protocol::outbox::{Acked, OFFLINE, TAKEN_BACK, UNANSWERED};
use maki_protocol::{
    ApiError, CancelTarget, Command, CommandAck, CommandKey, ConfigChange, Cursor, CursorSide,
    LogEpoch, MessageId, Outbox, QueueItemId, RunId, Seq, Sequenced, SessionApi, SessionEvent,
    SessionId, SessionView, Subscription, SubscriptionId, UiInput, UiKey, WinId,
};
use maki_providers::Role;
use maki_server::testing::{Turn, Watch, body_runner, scripted_host};
use maki_server::{HostSettings, LocalHost};
use proptest::collection::vec;
use proptest::prelude::{Just, Strategy};
use proptest::{bool, prop_oneof};
use serde_json::Value;
use tempfile::TempDir;
use test_case::test_case;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::runtime::Builder;
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::sleep;
use tokio_util::task::AbortOnDropHandle;

use super::{
    CONNECT_FAILED, FIRST, OPEN_FAILED, PROMPT, REPLY, RESUME_DIVERGED, SECOND, SEND_FAILED,
    SESSION, SUBSCRIBE_FAILED, SUBSCRIPTION, acp, expect, greet, guarded, key, new_session,
    outbox_on, prompt, refuse, scripted, serve_subscribe, subscribe_request, subscribed_remote,
    subscriber, to_value,
};
use crate::connection::{
    ERROR, ID, INVALID_REQUEST, JSONRPC, JSONRPC_VERSION, PARAMS, RpcError, lock,
};
use crate::native::{END, SEND, SendParams, Tagged, rpc_error};
use crate::remote_host::{
    Dialed, DialedReader, DialedWriter, Dialer, RemoteHost, Unreached, transport,
};
use crate::testing::{NO_LATENCY, Pipes, REMOTE_LATENCY, RawPeer, notification};

const THIRD: &str = "k-3";
const OTHER_SUBSCRIPTION: &str = "scripted-subscription-2";
const OPENING: &str = "opening";
const RUN: &str = "run-1";
const KEY_PREFIX: &str = "k-";
const TITLE_PREFIX: &str = "title-";
const DRAFT_PREFIX: &str = "draft-";
/// Above the number of any command, and far above what a session uses.
const WINDOW_BASE: u32 = 100_000;
const UNLIMITED: usize = usize::MAX;
/// Long enough for the host to finish all that reached it, on the paused
/// clock.
const SETTLE: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(10);
const BLIP: Duration = Duration::from_secs(10);
/// Past the rebind grace, so the host lets the subscription go.
const LONG: Duration = Duration::from_secs(10 * 60);
const CASES: u32 = 60;
const MAX_ACTS: usize = 40;
/// More than two prompts and their answers take on the wire.
const CUT_SPAN: usize = 6000;
/// A prime, so the cuts fall anywhere in a line.
const CUT_STEP: usize = 127;
const NOT_REFUSED: &str = "a command that must not act late was kept";
const NOT_ACKED: &str = "a kept command was refused";
const ACTED_TWICE: &str = "a command acted twice or out of order";
const NOT_ONCE: &str = "the prompts did not each run once, in the order posted";
const NOT_LAST: &str = "the newest draft did not reach the host";
const NOT_LOST: &str = "the link did not take just the ack";
const NOT_RESENT: &str = "the client did not send the command again under its key";
const NOT_TAKEN_BACK: &str = "a prompt taken back was not dropped at once";
const EARLY: &str = "a kept command was settled while the host was away";
const OVER_TOO_EARLY: &str = "a prompt passed for over while it may wait on the host";
const CLOSED: &str = "the session was left before the host answered";
const NEVER_ANSWERED: &str = "the outbox let go of a command without an answer";
const FOLLOWED: &str = "the client follows the session until the test ends";

/// An [`Outbox`] whose owner is a task, for tests that post from outside and look at each answer
/// by itself.
pub(super) struct Poster {
    outbox: Arc<Mutex<Outbox<Reply>>>,
    /// The task has to look again.
    moved: Arc<Notify>,
    _reader: AbortOnDropHandle<()>,
}

type Reply = oneshot::Sender<Acked>;

impl Poster {
    pub(super) fn new(outbox: Outbox<Reply>) -> Self {
        let outbox = Arc::new(Mutex::new(outbox));
        let moved = Arc::new(Notify::new());
        let reads = read_answers(Arc::clone(&outbox), Arc::clone(&moved));
        Self {
            outbox,
            moved,
            _reader: AbortOnDropHandle::new(tokio::spawn(reads)),
        }
    }

    /// What is answered at once is so as this returns.
    fn then(&self, act: impl FnOnce(&mut Outbox<Reply>)) {
        let mut outbox = lock(&self.outbox);
        act(&mut outbox);
        while let Some((reply, acked)) = outbox.next_answer().now_or_never() {
            let _ = reply.send(acked);
        }
        self.moved.notify_one();
    }

    pub(super) fn post(&self, key: CommandKey, command: Command) -> BoxFuture<'static, Acked> {
        let (reply, answer) = oneshot::channel();
        self.then(|outbox| outbox.post(key, command, reply));
        async move { answer.await.expect(NEVER_ANSWERED) }.boxed()
    }

    pub(super) fn subscribed(&self, subscription: &Subscription) {
        self.then(|outbox| outbox.subscribed(subscription));
    }

    fn close(&self, why: ApiError) {
        self.then(|outbox| outbox.close(why));
    }

    /// Resolves once nothing waits for an answer that a tab that leaves waits for.
    async fn drained(&self) {
        while lock(&self.outbox).waiting() > 0 {
            sleep(TICK).await;
        }
    }
}

async fn read_answers(outbox: Arc<Mutex<Outbox<Reply>>>, moved: Arc<Notify>) {
    loop {
        // Nobody has the lock while this waits.
        let answer = poll_fn(|cx| {
            let mut outbox = lock(&outbox);
            let next = pin!(outbox.next_answer());
            next.poll(cx)
        });
        tokio::select! {
            (reply, acked) = answer => drop(reply.send(acked)),
            () = moved.notified() => {}
        }
    }
}

/// Dials through [`Pipes`], and loses the link after so many bytes went one
/// way. What came through before still reaches the host, so a loss on the way
/// back leaves a command that acted without its ack.
struct Leaky {
    pipes: Arc<Pipes>,
    up: Budget,
    down: Budget,
}

type Budget = Arc<AtomicUsize>;

impl Leaky {
    fn new(pipes: Arc<Pipes>) -> Arc<Self> {
        let unlimited = || Arc::new(AtomicUsize::new(UNLIMITED));
        Arc::new(Self {
            pipes,
            up: unlimited(),
            down: unlimited(),
        })
    }

    fn cut_after(&self, bytes: usize, is_up: bool) {
        let budget = if is_up { &self.up } else { &self.down };
        budget.store(bytes, Ordering::Release);
    }
}

#[async_trait]
impl Dialer for Leaky {
    async fn dial(&self, is_redial: bool) -> Result<Dialed, Unreached> {
        let (reader, writer) = self.pipes.dial(is_redial).await?;
        Ok((
            Box::new(Limited::new(reader, &self.down, &self.pipes)),
            Box::new(Limited::new(writer, &self.up, &self.pipes)),
        ))
    }
}

struct Limited<T> {
    half: T,
    budget: Budget,
    pipes: Arc<Pipes>,
    is_broken: bool,
}

impl<T> Limited<T> {
    fn new(half: T, budget: &Budget, pipes: &Arc<Pipes>) -> Self {
        Self {
            half,
            budget: Arc::clone(budget),
            pipes: Arc::clone(pipes),
            is_broken: false,
        }
    }

    /// `None` from the moment the budget ran out, which costs one link.
    fn left(&mut self) -> Option<usize> {
        if self.is_broken {
            return None;
        }
        let left = self.budget.load(Ordering::Acquire);
        if left > 0 {
            return Some(left);
        }
        self.is_broken = true;
        self.budget.store(UNLIMITED, Ordering::Release);
        let pipes = Arc::clone(&self.pipes);
        tokio::spawn(async move {
            sleep(TICK).await;
            pipes.cut();
        });
        None
    }

    fn spend(&self, bytes: usize) {
        if self.budget.load(Ordering::Acquire) != UNLIMITED {
            self.budget.fetch_sub(bytes, Ordering::AcqRel);
        }
    }
}

impl AsyncRead for Limited<DialedReader> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let Some(left) = self.left() else {
            return Poll::Ready(Ok(()));
        };
        let mut chunk = vec![0; left.min(buf.remaining())];
        let mut read = ReadBuf::new(&mut chunk);
        let polled = Pin::new(&mut self.half).poll_read(cx, &mut read);
        self.spend(read.filled().len());
        buf.put_slice(read.filled());
        polled
    }
}

impl AsyncWrite for Limited<DialedWriter> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let Some(left) = self.left() else {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        };
        let polled = Pin::new(&mut self.half).poll_write(cx, &buf[..left.min(buf.len())]);
        if let Poll::Ready(Ok(written)) = polled {
            self.spend(written);
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.half).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.half).poll_shutdown(cx)
    }
}

/// What the client folded of its current subscription.
#[derive(Clone)]
struct Followed {
    epoch: LogEpoch,
    /// `false` until the catch-up ended.
    is_live: bool,
    seq: Seq,
    view: SessionView,
}

impl Followed {
    fn new(epoch: LogEpoch) -> Self {
        Self {
            epoch,
            is_live: false,
            seq: Seq(0),
            view: SessionView::default(),
        }
    }
}

/// What the hunt posted, by number.
type Posts = Arc<Mutex<Vec<Post>>>;

struct Post {
    kind: Posted,
    /// `None` once it was read, or if the client refused the command.
    ack: Option<BoxFuture<'static, Acked>>,
}

/// Reads its stream, and subscribes again each time that ends, as a TUI
/// does.
async fn follow(
    remote: Arc<RemoteHost>,
    outbox: Arc<Poster>,
    session: SessionId,
    subscription: Subscription,
    followed: watch::Sender<Followed>,
) {
    let mut current = subscription;
    loop {
        while let Some(event) = current.events.next().await {
            followed.send_modify(|followed| {
                followed.view.apply(&event);
                followed.seq = event.seq;
                followed.is_live |= matches!(event.event, SessionEvent::ReplayComplete);
            });
        }
        current = loop {
            match remote.subscribe(subscribe_request(&session)).await {
                Ok(next) => break next,
                Err(_) => sleep(TICK).await,
            }
        };
        outbox.subscribed(&current);
        followed.send_replace(Followed::new(current.epoch.clone()));
    }
}

/// A client on a real host, and a [`Watch`] beside the host that no link
/// can cut off.
struct Rig {
    host: Arc<LocalHost>,
    pipes: Arc<Pipes>,
    leaky: Arc<Leaky>,
    session: SessionId,
    outbox: Arc<Poster>,
    posts: Posts,
    followed: watch::Receiver<Followed>,
    beside: Watch,
    /// The session as `beside` attached.
    before: SessionView,
    /// The reply to the opening.
    opened: MessageId,
    _follow: AbortOnDropHandle<()>,
    _dirs: [TempDir; 2],
}

impl Rig {
    async fn new(prompts: usize, latency: Duration) -> Self {
        let cwd = TempDir::new().unwrap();
        let script = (0..=prompts).map(|_| Turn::Text(REPLY)).collect();
        let (host, state) = scripted_host(script, HostSettings::default());
        let pipes = Pipes::new(host.clone(), latency);
        let leaky = Leaky::new(Arc::clone(&pipes));
        let remote = RemoteHost::connect_to_stay(leaky.clone()).await;
        let remote = Arc::new(remote.expect(CONNECT_FAILED));
        let session = remote
            .open(new_session(cwd.path()))
            .await
            .expect(OPEN_FAILED)
            .id;
        let subscription = remote
            .subscribe(subscribe_request(&session))
            .await
            .expect(SUBSCRIBE_FAILED);
        let outbox = Arc::new(outbox_on(&remote, &subscription));
        let posts = Posts::default();
        let (sender, followed) = watch::channel(Followed::new(subscription.epoch.clone()));
        let following = follow(
            remote,
            Arc::clone(&outbox),
            session.clone(),
            subscription,
            sender,
        );
        // A session nobody prompted is not stored, so no host could resume it.
        let mut beside = Watch::attach(&*host, &session, subscriber()).await;
        host.send(&beside.id, key(OPENING), prompt())
            .await
            .expect(SEND_FAILED);
        beside.run_ended().await;
        Self {
            opened: beside.view.root.transcript.last().unwrap().id.clone(),
            before: beside.view.clone(),
            host,
            pipes,
            leaky,
            session,
            outbox,
            posts,
            followed,
            beside,
            _follow: AbortOnDropHandle::new(tokio::spawn(following)),
            _dirs: [cwd, state],
        }
    }

    /// As the next number of the hunt.
    fn post(&self, kind: Posted) {
        let mut posts = lock(&self.posts);
        let nth = posts.len();
        let mut ack = self.outbox.post(nth_key(nth), kind.command(nth, self));
        let is_refused = kind == Posted::Rewind && ack.as_mut().now_or_never() == Some(offline());
        posts.push(match is_refused {
            true => Post {
                kind: Posted::Refused,
                ack: None,
            },
            false => Post {
                kind,
                ack: Some(ack),
            },
        });
    }

    /// The answer to command `nth`.
    async fn acked(&self, nth: usize) -> Acked {
        let ack = lock(&self.posts)[nth].ack.take();
        guarded(ack.expect(NOT_ACKED)).await
    }

    fn unplug(&self) {
        self.pipes.unplug(io::ErrorKind::ConnectionRefused);
    }

    /// Everything that reached the host is done.
    async fn idle(&mut self) {
        loop {
            sleep(SETTLE).await;
            self.beside.ready();
            let view = &self.beside.view;
            if view.queue.is_empty() && view.root.runs.iter().all(|run| run.ended.is_some()) {
                return;
            }
        }
    }

    /// The number of each command that acted since `beside` attached, in
    /// order, read off the events it caused. A setting made again as it is
    /// tells nothing.
    fn acted(&mut self) -> Vec<usize> {
        self.beside.ready();
        let mut title = self.before.title.clone();
        let mut window = window(&self.before);
        let mut items: BTreeSet<String> = BTreeSet::new();
        let mut acted = Vec::new();
        for event in &self.beside.seen {
            match &event.event {
                SessionEvent::Title { title: next } if title.as_ref() != Some(next) => {
                    title = Some(next.clone());
                    acted.extend(number(next, TITLE_PREFIX));
                }
                SessionEvent::Config { config } if config.context_window != window => {
                    window = config.context_window;
                    acted.extend(window.map(|tokens| (tokens - WINDOW_BASE) as usize));
                }
                SessionEvent::Draft { text, .. } => acted.extend(number(text, DRAFT_PREFIX)),
                SessionEvent::Queue { items: queued } => {
                    for item in queued {
                        if items.insert(item.id.0.clone()) {
                            acted.extend(number(&item.id.0, KEY_PREFIX));
                        }
                    }
                }
                _ => {}
            }
        }
        acted
    }

    /// Takes all but the opening and its reply.
    fn rewind(&self) -> Command {
        rewind_to(self.opened.clone())
    }

    /// How often a client cut the session since `beside` attached.
    fn cuts(&mut self) -> usize {
        self.beside.ready();
        let is_cut = |event: &&Sequenced| matches!(&event.event, SessionEvent::HistoryReset { messages, .. } if messages.is_empty());
        self.beside.seen.iter().filter(is_cut).count()
    }

    fn prompts(&self) -> Vec<usize> {
        let transcript = &self.beside.view.root.transcript;
        transcript
            .iter()
            .filter(|committed| committed.message.role == Role::User)
            .filter_map(|committed| number(&committed.id.0, KEY_PREFIX))
            .collect()
    }

    /// The client's fold is what a new subscriber folds.
    async fn assert_folds_alike(&mut self) {
        let mut stayed = Watch::attach(&*self.host, &self.session, subscriber()).await;
        // The host tells every client of a new one right after its catch-up.
        sleep(SETTLE).await;
        stayed.ready();
        let told = stayed
            .seen
            .last()
            .map_or(stayed.replayed_at(), |event| event.seq);
        let is_there = |followed: &Followed| {
            followed.epoch == stayed.epoch && followed.is_live && followed.seq >= told
        };
        let caught_up = self.followed.wait_for(is_there);
        drop(guarded(caught_up).await.expect(FOLLOWED));
        sleep(SETTLE).await;
        stayed.ready();
        assert_eq!(
            self.followed.borrow().view,
            stayed.view,
            "{RESUME_DIVERGED}"
        );
    }
}

fn window(view: &SessionView) -> Option<u32> {
    view.config
        .as_ref()
        .and_then(|config| config.context_window)
}

fn number(text: &str, prefix: &str) -> Option<usize> {
    text.strip_prefix(prefix)?.parse().ok()
}

fn nth_key(nth: usize) -> CommandKey {
    key(&format!("{KEY_PREFIX}{nth}"))
}

fn title(nth: usize) -> Command {
    Command::SetTitle {
        title: format!("{TITLE_PREFIX}{nth}"),
    }
}

fn draft(nth: usize) -> Command {
    Command::SetDraft {
        text: format!("{DRAFT_PREFIX}{nth}"),
        writers: None,
    }
}

fn capped(nth: usize) -> Command {
    Command::Config {
        change: ConfigChange::ContextWindow {
            tokens: Some(WINDOW_BASE + nth as u32),
        },
    }
}

fn rewind() -> Command {
    rewind_to(MessageId(FIRST.into()))
}

/// Keeps `message` and all before it.
fn rewind_to(message: MessageId) -> Command {
    Command::Rewind {
        to: Cursor {
            message,
            side: CursorSide::After,
        },
    }
}

fn cancel(target: CancelTarget) -> Command {
    Command::Cancel { target }
}

fn remove(item: QueueItemId) -> Command {
    Command::QueueRemove { item }
}

fn offline() -> Acked {
    Err(transport(OFFLINE))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Posted {
    Prompt,
    Title,
    Window,
    Draft,
    Rewind,
    /// A rewind the client refused offline.
    Refused,
}

impl Posted {
    fn command(self, nth: usize, rig: &Rig) -> Command {
        match self {
            Self::Prompt => prompt(),
            Self::Title => title(nth),
            Self::Window => capped(nth),
            Self::Draft => draft(nth),
            Self::Rewind | Self::Refused => rig.rewind(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Act {
    Post(Posted),
    Wait(Duration),
    Cut,
    CutAfter { bytes: usize, is_up: bool },
    Unplug,
    PlugIn,
}

fn act() -> impl Strategy<Value = Act> {
    let posted = prop_oneof![
        4 => Just(Posted::Prompt),
        2 => Just(Posted::Title),
        2 => Just(Posted::Window),
        2 => Just(Posted::Draft),
        1 => Just(Posted::Rewind),
    ];
    let wait = prop_oneof![
        4 => Just(Duration::ZERO),
        4 => Just(TICK),
        2 => Just(BLIP),
        1 => Just(LONG),
    ];
    let cut_after = (0..CUT_SPAN, bool::ANY);
    prop_oneof![
        12 => posted.prop_map(Act::Post),
        5 => wait.prop_map(Act::Wait),
        2 => Just(Act::Cut),
        4 => cut_after.prop_map(|(bytes, is_up)| Act::CutAfter { bytes, is_up }),
        1 => Just(Act::Unplug),
        2 => Just(Act::PlugIn),
    ]
}

/// Any commands, over a link that breaks at any byte in either direction and stays away past
/// the grace.
#[test]
fn each_command_acts_once_in_order_or_is_refused() {
    let run = (vec(act(), 1..MAX_ACTS), bool::ANY);
    body_runner(CASES)
        .run(&run, |(acts, is_far)| {
            let runtime = Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            let latency = if is_far { REMOTE_LATENCY } else { NO_LATENCY };
            runtime.block_on(play(&acts, latency));
            Ok(())
        })
        .unwrap();
}

async fn play(acts: &[Act], latency: Duration) {
    let mut rig = Rig::new(acts.len(), latency).await;
    for act in acts {
        match *act {
            Act::Post(kind) => rig.post(kind),
            Act::Wait(wait) => sleep(wait).await,
            Act::Cut => rig.pipes.cut(),
            Act::CutAfter { bytes, is_up } => rig.leaky.cut_after(bytes, is_up),
            Act::Unplug => rig.unplug(),
            Act::PlugIn => rig.pipes.plug_in(),
        }
    }
    rig.pipes.plug_in();
    for is_up in [true, false] {
        rig.leaky.cut_after(UNLIMITED, is_up);
    }

    let posted: Vec<Posted> = lock(&rig.posts).iter().map(|post| post.kind).collect();
    let rewinds = posted
        .iter()
        .filter(|kind| **kind == Posted::Rewind)
        .count();
    let is_behind_all_cuts = |nth: usize| !posted[nth..].contains(&Posted::Rewind);
    let mut kept = Vec::new();
    for (nth, kind) in posted.iter().enumerate() {
        if *kind == Posted::Refused {
            continue;
        }
        let acked = rig.acked(nth).await;
        assert!(acked.is_ok(), "{NOT_ACKED}: {acked:?}");
        kept.push((nth, *kind));
    }
    rig.idle().await;
    let cuts = rig.cuts();
    let acted = rig.acted();

    let in_order = acted.windows(2).all(|pair| pair[0] < pair[1]);
    assert!(in_order, "{ACTED_TWICE}: {acted:?}");
    let of = |kind: Posted| {
        let numbers = kept.iter().filter(move |(_, posted)| *posted == kind);
        numbers.map(|(nth, _)| *nth).collect::<Vec<usize>>()
    };
    for kind in [Posted::Prompt, Posted::Title, Posted::Window] {
        assert!(of(kind).iter().all(|nth| acted.contains(nth)), "{NOT_ONCE}");
    }
    assert_eq!(cuts, rewinds, "{ACTED_TWICE}");
    // What waited as a cut came runs behind it.
    let ran = rig.prompts();
    assert!(
        ran.windows(2).all(|pair| pair[0] < pair[1]),
        "{NOT_ONCE}: {ran:?}"
    );
    let ran = ran.into_iter().filter(|nth| is_behind_all_cuts(*nth));
    let owed = of(Posted::Prompt).into_iter();
    let owed = owed.filter(|nth| is_behind_all_cuts(*nth));
    assert_eq!(
        ran.collect::<Vec<_>>(),
        owed.collect::<Vec<_>>(),
        "{NOT_ONCE}"
    );
    let last_draft = of(Posted::Draft).last().copied();
    assert!(
        last_draft.is_none_or(|nth| acted.contains(&nth)),
        "{NOT_LAST}"
    );
    rig.assert_folds_alike().await;
}

/// The link breaks at every few bytes of two prompts on their way, and of
/// their answers on the way back.
#[test_case(true ; "on_the_way_there")]
#[test_case(false ; "on_the_way_back")]
#[tokio::test(start_paused = true)]
async fn a_cut_between_two_prompts_never_doubles_or_reorders_them(is_up: bool) {
    for bytes in (0..CUT_SPAN).step_by(CUT_STEP) {
        let mut rig = Rig::new(2, NO_LATENCY).await;
        rig.leaky.cut_after(bytes, is_up);
        let both = [0, 1].map(|nth| rig.outbox.post(nth_key(nth), prompt()));
        for (nth, ack) in both.into_iter().enumerate() {
            let queued = CommandAck::Queued {
                item: QueueItemId(nth_key(nth).0),
            };
            assert_eq!(guarded(ack).await, Ok(queued), "{NOT_ACKED}");
        }
        rig.idle().await;
        assert_eq!(rig.prompts(), [0, 1], "{NOT_ONCE}: {bytes}");
    }
}

/// The table of what waits and what does not. The answer comes at once, and
/// the host never hears of it.
#[test_case(rewind() ; "rewind")]
#[test_case(Command::Shell { command: PROMPT.into(), hide_from_model: false } ; "shell")]
#[test_case(Command::EndInput ; "end_input")]
#[test_case(cancel(CancelTarget::All) ; "cancel_all")]
#[tokio::test(start_paused = true)]
async fn what_must_not_act_late_is_refused_at_once(command: Command) {
    let rig = Rig::new(0, NO_LATENCY).await;
    rig.unplug();
    sleep(TICK).await;
    let refused = rig.outbox.post(key(FIRST), command).now_or_never();
    assert_eq!(refused, Some(offline()), "{NOT_REFUSED}");
}

/// Hours offline: the rest waits in order, and only the newest draft. The
/// subscription is a new one by then.
#[tokio::test(start_paused = true)]
async fn what_waits_goes_out_in_order_once_the_host_is_back() {
    let mut rig = Rig::new(2, NO_LATENCY).await;
    rig.unplug();
    sleep(TICK).await;
    let commands = [draft(0), prompt(), draft(2), title(3), draft(4), prompt()];
    let mut acks = Vec::new();
    for (nth, command) in commands.into_iter().enumerate() {
        acks.push(rig.outbox.post(nth_key(nth), command));
    }
    let run = cancel(CancelTarget::Run {
        run: RunId(RUN.into()),
    });
    acks.push(rig.outbox.post(nth_key(acks.len()), run));
    sleep(LONG).await;
    assert_eq!(
        acks.remove(0).now_or_never(),
        Some(Ok(CommandAck::Accepted)),
        "{NOT_LAST}"
    );
    assert_eq!(acks[0].as_mut().now_or_never(), None, "{EARLY}");

    rig.pipes.plug_in();
    for ack in acks {
        let acked = guarded(ack).await;
        assert!(acked.is_ok(), "{NOT_ACKED}: {acked:?}");
    }
    assert_eq!(rig.acted(), [1, 3, 4, 5], "{ACTED_TWICE}");
}

/// A prompt the user thought better of while offline never runs, though the
/// host would start it before it reads that it was taken back.
#[test_case(remove ; "removed")]
#[test_case(|item| cancel(CancelTarget::Item { item }) ; "cancelled")]
#[tokio::test(start_paused = true)]
async fn a_prompt_taken_back_offline_never_goes_out(take_back: fn(QueueItemId) -> Command) {
    let mut rig = Rig::new(2, NO_LATENCY).await;
    rig.unplug();
    sleep(TICK).await;
    let [dropped, kept] = [0, 1].map(|nth| rig.outbox.post(nth_key(nth), prompt()));
    let item = QueueItemId(nth_key(0).0);
    let taken = rig.outbox.post(key(FIRST), take_back(item)).now_or_never();
    assert_eq!(taken, Some(Ok(CommandAck::Accepted)), "{NOT_TAKEN_BACK}");
    assert_eq!(
        dropped.now_or_never(),
        Some(Err(transport(TAKEN_BACK))),
        "{NOT_TAKEN_BACK}"
    );

    rig.pipes.plug_in();
    assert!(guarded(kept).await.is_ok(), "{NOT_ACKED}");
    rig.idle().await;
    assert_eq!(rig.prompts(), [1], "{NOT_ONCE}");
}

/// An upgraded host refuses this client for good, and so is all that waits
/// for it, and all that is posted after.
#[tokio::test(start_paused = true)]
async fn a_host_that_is_gone_refuses_everything() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (remote, subscription) = subscribed_remote(&mut first, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    drop(first);
    let waiting = outbox.post(key(FIRST), prompt());
    let (refused, ()) = guarded(join(waiting, refuse(&mut second, acp(1)))).await;
    assert!(
        matches!(refused, Err(ApiError::Incompatible { .. })),
        "{refused:?}"
    );
    let after = outbox.post(key(SECOND), prompt()).now_or_never();
    assert_eq!(after, Some(refused));
}

async fn take_send(host: &mut RawPeer) -> (Value, SendParams) {
    let asked = expect(host, SEND).await;
    let sent = serde_json::from_value(asked[PARAMS].clone()).unwrap();
    (asked, sent)
}

async fn accept(host: &mut RawPeer, asked: &Value) {
    host.answer(asked, to_value(CommandAck::Accepted)).await;
}

async fn fail(host: &mut RawPeer, asked: &Value, error: RpcError) {
    let failed = serde_json::json!({ JSONRPC: JSONRPC_VERSION, ID: asked[ID], ERROR: error });
    host.send(&failed).await;
}

/// The user asked for the cut and heard nothing back. It goes out again under its key, ahead
/// of the prompt he typed behind it, so the host cuts once and keeps that prompt.
#[test_case(true ; "on_the_way_there")]
#[test_case(false ; "on_the_way_back")]
#[tokio::test(start_paused = true)]
async fn a_rewind_on_its_way_as_the_link_drops_cuts_once(is_up: bool) {
    let mut rig = Rig::new(2, REMOTE_LATENCY).await;
    let ran = rig.outbox.post(nth_key(0), prompt());
    assert!(guarded(ran).await.is_ok(), "{NOT_ACKED}");
    rig.idle().await;
    let rewound = rig.outbox.post(nth_key(1), rig.rewind());
    let prompted = rig.outbox.post(nth_key(2), prompt());
    if !is_up {
        sleep(REMOTE_LATENCY).await;
    }
    sleep(TICK).await;
    rig.pipes.cut();
    assert_eq!(rig.cuts(), usize::from(!is_up), "{NOT_LOST}");

    assert_eq!(guarded(rewound).await, Ok(CommandAck::Accepted));
    assert!(guarded(prompted).await.is_ok(), "{NOT_ACKED}");
    rig.idle().await;
    assert_eq!(rig.cuts(), 1, "{ACTED_TWICE}");
    assert_eq!(rig.prompts(), [2], "{NOT_ONCE}");
}

/// The host may have the prompt already, so it still hears that it was taken
/// back, and never gets the prompt again.
#[tokio::test(start_paused = true)]
async fn a_prompt_taken_back_after_a_lost_ack_is_not_sent_again() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (remote, subscription) = subscribed_remote(&mut first, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let mut prompted = outbox.post(key(FIRST), prompt());
    take_send(&mut first).await;
    drop(first);
    sleep(TICK).await;
    let removal = remove(QueueItemId(FIRST.into()));
    let _removed = outbox.post(key(SECOND), removal.clone());
    assert_eq!((&mut prompted).now_or_never(), None, "{OVER_TOO_EARLY}");

    let _next = come_back(&remote, &mut second, &outbox).await;
    let (asked, sent) = guarded(take_send(&mut second)).await;
    assert_eq!((sent.key, sent.command), (key(SECOND), removal));
    accept(&mut second, &asked).await;
    assert_eq!(guarded(prompted).await, Err(transport(UNANSWERED)));
}

/// Only the stream dropped, so the host still has both, and other commands may be ahead of
/// them. The prompt can run until the host answers what takes it back.
#[test_case(remove ; "removed")]
#[test_case(|item| cancel(CancelTarget::Item { item }) ; "cancelled")]
#[tokio::test(start_paused = true)]
async fn a_prompt_taken_back_is_not_over_ahead_of_its_removal(
    take_back: fn(QueueItemId) -> Command,
) {
    let (dialer, [mut host]) = scripted::<1>();
    let (remote, subscription) = subscribed_remote(&mut host, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let mut prompted = outbox.post(key(FIRST), prompt());
    let _removed = outbox.post(key(SECOND), take_back(QueueItemId(FIRST.into())));
    for _ in 0..2 {
        take_send(&mut host).await;
    }
    end_first_stream(&mut host, subscription).await;

    let next = subscribe_as(&remote, &mut host, SUBSCRIPTION).await;
    outbox.subscribed(&next);
    let (asked, sent) = guarded(take_send(&mut host)).await;
    assert_eq!(sent.key, key(SECOND));
    sleep(SETTLE).await;
    assert_eq!((&mut prompted).now_or_never(), None, "{OVER_TOO_EARLY}");

    accept(&mut host, &asked).await;
    assert_eq!(guarded(prompted).await, Err(transport(UNANSWERED)));
}

/// Both were on their way as the link broke, so the host may have neither. It would run
/// the prompt before it reads that nobody wants it.
#[test_case(remove ; "removed")]
#[test_case(|item| cancel(CancelTarget::Item { item }) ; "cancelled")]
#[tokio::test(start_paused = true)]
async fn a_prompt_taken_back_on_its_way_is_not_sent_again(take_back: fn(QueueItemId) -> Command) {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (remote, subscription) = subscribed_remote(&mut first, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let prompted = outbox.post(key(FIRST), prompt());
    take_send(&mut first).await;
    let removal = take_back(QueueItemId(FIRST.into()));
    let removed = outbox.post(key(SECOND), removal.clone());
    take_send(&mut first).await;
    drop(first);

    let _next = come_back(&remote, &mut second, &outbox).await;
    let (asked, sent) = guarded(take_send(&mut second)).await;
    assert_eq!((sent.key, sent.command), (key(SECOND), removal));
    accept(&mut second, &asked).await;
    assert_eq!(guarded(removed).await, Ok(CommandAck::Accepted));
    assert_eq!(guarded(prompted).await, Err(transport(UNANSWERED)));
}

/// The host may have run it. The user hears so once there is a stream that can tell, and what
/// he sent behind it goes on.
#[tokio::test(start_paused = true)]
async fn a_shell_line_on_its_way_as_the_link_drops_is_not_sent_again() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (remote, subscription) = subscribed_remote(&mut first, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let line = Command::Shell {
        command: PROMPT.into(),
        hide_from_model: false,
    };
    let mut ran = outbox.post(key(FIRST), line);
    take_send(&mut first).await;
    let _prompted = outbox.post(key(SECOND), prompt());
    take_send(&mut first).await;
    drop(first);
    sleep(TICK).await;
    assert_eq!((&mut ran).now_or_never(), None);

    let _next = come_back(&remote, &mut second, &outbox).await;
    assert_eq!(guarded(ran).await, Err(transport(UNANSWERED)));
    let (_, sent) = guarded(take_send(&mut second)).await;
    assert_eq!((sent.key, sent.command), (key(SECOND), prompt()));
}

/// A tab that leaves waits for the answers, and gives up on the rest.
#[tokio::test(start_paused = true)]
async fn a_closed_outbox_refuses_what_is_left() {
    let rig = Rig::new(1, REMOTE_LATENCY).await;
    let prompted = rig.outbox.post(key(FIRST), prompt());
    guarded(rig.outbox.drained()).await;
    assert!(prompted.now_or_never().is_some_and(|acked| acked.is_ok()));

    rig.unplug();
    sleep(TICK).await;
    let waits = rig.outbox.post(key(SECOND), title(1));
    assert!(rig.outbox.drained().now_or_never().is_none(), "{EARLY}");
    rig.outbox.close(transport(CLOSED));
    rig.outbox.drained().await;
    for late in [waits, rig.outbox.post(key(THIRD), prompt())] {
        assert_eq!(late.now_or_never(), Some(Err(transport(CLOSED))));
    }
}

fn picked() -> UiInput {
    UiInput::Pick {
        win: WinId(OPENING.into()),
        did: PickDid::Key {
            key: PROMPT.into(),
            row: None,
            query: String::new(),
            text: None,
        },
    }
}

/// The host has it, and whether its plugin is done with it is no reason to wait.
#[test_case(UiInput::Run { line: PROMPT.into() } ; "a_command")]
#[test_case(UiInput::Keys { win: WinId(OPENING.into()), keys: vec![UiKey::Paste(PROMPT.into())], normal: true } ; "keys")]
#[test_case(picked() ; "a_pick")]
#[tokio::test(start_paused = true)]
async fn nobody_who_leaves_waits_for_a_plugin(input: UiInput) {
    let (dialer, [mut host]) = scripted::<1>();
    let (remote, subscription) = subscribed_remote(&mut host, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let mut ran = outbox.post(key(FIRST), Command::Ui(input));
    let _prompted = outbox.post(key(SECOND), prompt());
    take_send(&mut host).await;
    let (asked, _) = take_send(&mut host).await;
    assert!(outbox.drained().now_or_never().is_none(), "{EARLY}");

    accept(&mut host, &asked).await;
    guarded(outbox.drained()).await;
    assert_eq!((&mut ran).now_or_never(), None);
}

/// The host may still have the older draft of the lost link waiting behind a
/// slow command. Sent again ahead of the newest, it cannot act after it.
#[tokio::test(start_paused = true)]
async fn a_draft_the_host_may_still_act_on_goes_out_before_the_newest() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (remote, subscription) = subscribed_remote(&mut first, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let _older = outbox.post(nth_key(0), draft(0));
    take_send(&mut first).await;
    drop(first);
    sleep(TICK).await;
    let _newest = outbox.post(nth_key(1), draft(1));

    let _next = come_back(&remote, &mut second, &outbox).await;
    for nth in 0..2 {
        let (_, sent) = guarded(take_send(&mut second)).await;
        assert_eq!(sent.key, nth_key(nth), "{NOT_RESENT}");
    }
}

async fn subscribe_as(remote: &RemoteHost, host: &mut RawPeer, id: &str) -> Subscription {
    let request = subscribe_request(&SessionId(SESSION.into()));
    let id = SubscriptionId(id.into());
    let (subscription, ()) = join(remote.subscribe(request), serve_subscribe(host, &id)).await;
    subscription.expect(SUBSCRIBE_FAILED)
}

/// The next link is up, and the caller subscribed again as it was.
async fn come_back(remote: &RemoteHost, host: &mut RawPeer, outbox: &Poster) -> Subscription {
    guarded(greet(host)).await;
    let next = subscribe_as(remote, host, SUBSCRIPTION).await;
    outbox.subscribed(&next);
    next
}

/// The host lets the client's first stream go, and the link stays up.
async fn end_first_stream(host: &mut RawPeer, subscription: Subscription) {
    let ended = to_value(Tagged { stream: 1 });
    host.send(&notification(END, ended)).await;
    guarded(subscription.events.for_each(|_| async {})).await;
}

/// A host on its way out refuses the commands and ends the stream, and the
/// client subscribes again. That is no
/// refusal to the caller, whether the failure comes before the end or not.
#[test_case(ApiError::Transport { message: PROMPT.into() } ; "restarting")]
#[test_case(ApiError::NotSubscribed { subscription: SubscriptionId(SUBSCRIPTION.into()) } ; "not_subscribed")]
#[test_case(ApiError::Ended { session: SessionId(SESSION.into()) } ; "on_its_way_out")]
#[tokio::test(start_paused = true)]
async fn a_command_a_leaving_host_did_not_take_goes_to_the_next(error: ApiError) {
    let (dialer, [mut host]) = scripted::<1>();
    let (remote, subscription) = subscribed_remote(&mut host, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let acks = [FIRST, SECOND].map(|name| outbox.post(key(name), prompt()));
    for _ in 0..2 {
        let (asked, _) = take_send(&mut host).await;
        fail(&mut host, &asked, rpc_error(&error)).await;
    }
    end_first_stream(&mut host, subscription).await;
    let late = outbox.post(key(THIRD), rewind()).now_or_never();
    assert_eq!(late, Some(offline()), "{NOT_REFUSED}");

    let next = subscribe_as(&remote, &mut host, OTHER_SUBSCRIPTION).await;
    outbox.subscribed(&next);
    for name in [FIRST, SECOND] {
        let (asked, sent) = guarded(take_send(&mut host)).await;
        assert_eq!((sent.subscription, sent.key), (next.id.clone(), key(name)));
        accept(&mut host, &asked).await;
    }
    for ack in acks {
        assert_eq!(guarded(ack).await, Ok(CommandAck::Accepted));
    }
}

/// How the host lets go of a subscription while the link stays up.
#[derive(Clone, Copy, PartialEq)]
enum LetsGo {
    Closes,
    Deletes,
    /// Another client may not name it, but this one may have asked for that itself.
    Detaches,
}

/// Nothing tries such a command again but the next subscription. So the stream has to end
/// each time a host says one of the two, or the command would wait for good.
#[test_case(LetsGo::Closes ; "closed")]
#[test_case(LetsGo::Deletes ; "deleted")]
#[test_case(LetsGo::Detaches ; "detached")]
#[tokio::test(start_paused = true)]
async fn a_host_that_knows_no_subscription_ends_its_stream(how: LetsGo) {
    for latency in [NO_LATENCY, REMOTE_LATENCY] {
        let rig = Rig::new(1, latency).await;
        let remote = RemoteHost::connect_to_stay(rig.leaky.clone()).await;
        let remote = Arc::new(remote.expect(CONNECT_FAILED));
        let request = subscribe_request(&rig.session);
        let subscription = remote.subscribe(request).await.expect(SUBSCRIBE_FAILED);
        let outbox = outbox_on(&remote, &subscription);
        match how {
            LetsGo::Closes => drop(rig.host.close(rig.session.clone()).await),
            LetsGo::Deletes => rig.host.delete(rig.session.clone()).await.unwrap(),
            LetsGo::Detaches => rig.host.detach(&subscription.id).await.unwrap(),
        }
        let refused = remote.send(&subscription.id, key(FIRST), title(1)).await;
        assert!(
            matches!(
                refused,
                Err(ApiError::NotSubscribed { .. } | ApiError::Ended { .. })
            ),
            "{refused:?}"
        );
        let mut ack = outbox.post(key(SECOND), title(2));
        guarded(subscription.events.for_each(|_| async {})).await;
        assert_eq!(ack.as_mut().now_or_never(), None, "{EARLY}");
    }
}

/// A failure that would only come back is the command's end and holds up none
/// behind it.
#[tokio::test(start_paused = true)]
async fn a_command_the_wire_cannot_carry_is_refused() {
    let (dialer, [mut host]) = scripted::<1>();
    let (remote, subscription) = subscribed_remote(&mut host, dialer).await;
    let outbox = outbox_on(&remote, &subscription);
    let ack = outbox.post(key(FIRST), prompt());
    let next = outbox.post(key(SECOND), prompt());
    let (asked, _) = take_send(&mut host).await;
    fail(&mut host, &asked, RpcError::new(INVALID_REQUEST, PROMPT)).await;
    let (asked, _) = take_send(&mut host).await;
    accept(&mut host, &asked).await;
    let message = PROMPT.into();
    assert_eq!(guarded(ack).await, Err(ApiError::Internal { message }));
    assert_eq!(guarded(next).await, Ok(CommandAck::Accepted));
}
