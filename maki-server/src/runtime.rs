//! One session, driven the same way under every frontend. The frontend hands
//! over plain policy data, and the runtime turns it into background, ask and
//! tool behaviour. The runtime also reads the session's events to their end,
//! tells the plugins about each one, and owns how the session ends.

use std::collections::VecDeque;
use std::future::Future;
use std::mem;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use maki_agent::headless::{
    self, AttachedParams, BackgroundMode as AgentBackground, BatchKey, Canceller, Connector,
    InteractiveHandle, InteractiveParams, SessionClosed, SessionInput, SessionSetup, SessionStop,
    no_prompt_slots,
};
use maki_agent::permissions::PermissionManager;
use maki_agent::session::{Persist, StoredSession};
use maki_agent::tools::QUESTION_TOOL_NAME;
use maki_agent::{
    AgentEvent, AgentInput, AgentMode, Envelope, EventStreamGuard, ExtractedCommand,
    HistorySnapshot, InputId, InterruptInput, InterruptSource, ModelSlot, RunOrigin, RunTracker,
    SessionEndReason, SessionEvents, SessionSpend,
};
use maki_protocol::{
    BackgroundMode, DropReason, Policy, QuestionMode, QueueItemId, SubscriptionId,
};
use maki_providers::model::Model;
use maki_providers::{RequestOptions, TokenUsage};
use maki_storage::id::SessionRef;
use maki_storage::sessions::{SAVE_FAILED, SessionClaim, SessionMeta};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::lua::{LuaHost, LuaSession};
use crate::persist::{SessionKeeper, StorageWriter};

/// How long a closed session's run may take to wind down before it is
/// aborted. Some awaits ignore the stop, see [`headless::await_stopped`].
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// How long the host's last session waits for the writer's last try.
const WRITER_DRAIN: Duration = Duration::from_secs(5);

pub(crate) struct RuntimeParams {
    pub(crate) setup: SessionSetup,
    pub(crate) policy: Policy,
    /// The mode the session opens in, which plugins read until a switch.
    pub(crate) mode: AgentMode,
    /// `None` runs the session without plugins hearing of it, and its runs
    /// without prompt slots.
    pub(crate) lua: Option<LuaHost>,
    /// What the session's models talk to, `None` for the providers the
    /// process registered.
    pub(crate) connector: Option<Arc<dyn Connector>>,
    /// The process's one writer, which every session's keeper shares.
    pub(crate) writer: Arc<StorageWriter>,
}

/// A hosted session's agent, as the host's driver runs it. Every
/// permission ask waits on [`Self::answer_tx`], which the driver's ask router
/// answers by the policy of whoever attends. It offers only what the driver
/// uses, so nothing goes around what the runtime owns.
pub(crate) struct SessionRuntime {
    handle: InteractiveHandle,
    /// Stops the session on close. The stop the frontend handed in
    /// [`SessionSetup::stop`] still stops it too.
    stop: SessionStop,
    /// The newest input whose run ended, published by the reader.
    answered: watch::Receiver<InputId>,
    /// The runtime reads the events itself, so plugins hear every one and
    /// no send from the agent fails, even once a frontend stopped reading.
    reader: JoinHandle<()>,
    lua: Option<LuaSession>,
    /// `None` for an attached session, whose frontend still saves it.
    writer: Option<Arc<StorageWriter>>,
    kept: Kept,
    steering: Arc<Steering>,
    /// The newest run id the frontend named, from [`AttachedParams::runs_from`]
    /// on, 0 for a session no frontend attached.
    named: InputId,
}

/// What prompts must agree on to share a run: the sender, whose attendance
/// its asks follow, and the agent's [`BatchKey`].
pub(crate) type JoinKey = (Option<SubscriptionId>, BatchKey);

/// What a command an in-process frontend posted did before the host heard
/// of it, see [`Steering::post`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Posted {
    /// Nothing: it queues nothing, or it came through [`SessionApi`].
    ///
    /// [`SessionApi`]: maki_protocol::SessionApi
    Aside,
    /// The run in flight may take it at its next turn boundary already.
    Offered,
    /// The run may not take it, nor anything posted after it, before the
    /// host heard of it.
    Blocking,
}

/// What the run in flight may take at a turn boundary: the prompts the host
/// offers it off the front of its queue, then those an in-process frontend
/// posted since that join the run, so a prompt typed mid-run makes the
/// run's next turn whether or not the host got to it first. The queue
/// stays the host's. A take only holds the items until the run says it
/// landed each one, with a `QueueItemConsumed` per item in the order taken.
///
/// A host withdraws the offer before it reads what was taken, so nothing
/// can be taken between the two, and replaces it in one step, so nothing
/// posted in between joins the run ahead of what the host offers.
#[derive(Default)]
pub(crate) struct Steering(Mutex<Offer>);

#[derive(Default)]
struct Offer {
    offered: Vec<(QueueItemId, AgentInput)>,
    /// What a posted prompt must share to join the run before the host heard
    /// of it. Set only while the offer holds all the run has not taken of
    /// the queue.
    joins: Option<JoinKey>,
    /// Posted prompts the host has not heard of yet, in the order posted,
    /// each under the key it joins under.
    posted: VecDeque<(QueueItemId, JoinKey, AgentInput)>,
    /// Posts the host has not heard of yet that the run may not take.
    blocking: usize,
    /// Taken and not landed yet, oldest first.
    taken: VecDeque<Taken>,
    /// The host takes nothing more off its queue.
    closed: bool,
    /// The newest run the host handed over.
    last_run: InputId,
}

struct Taken {
    item: QueueItemId,
    /// Who posted it, for one the host had not heard of when it was taken.
    by: Option<SubscriptionId>,
    /// Why it drops if the run ends before it lands. `None` stays queued.
    dropped: Option<DropReason>,
}

impl Offer {
    fn holds(&self, item: &QueueItemId) -> bool {
        self.taken.iter().any(|taken| taken.item == *item)
    }

    /// Whether a prompt posted under `key` joins the run before the host
    /// heard of it: nothing posted before it waits on the host, and the
    /// run takes all of the queue it has not taken already.
    fn takes_posted(&self, key: &JoinKey) -> bool {
        self.blocking == 0
            && self.joins.as_ref() == Some(key)
            && self.posted.iter().all(|(_, posted, _)| posted == key)
    }

    fn replace(&mut self, items: Vec<(QueueItemId, AgentInput)>, joins: Option<JoinKey>) {
        self.offered = items
            .into_iter()
            .filter(|(item, _)| !self.holds(item))
            .collect();
        self.joins = joins;
    }

    fn withdraw(&mut self) {
        self.offered.clear();
        self.joins = None;
    }

    fn take(
        &mut self,
        item: QueueItemId,
        by: Option<SubscriptionId>,
        input: AgentInput,
    ) -> InterruptInput {
        self.taken.push_back(Taken {
            item: item.clone(),
            by,
            dropped: None,
        });
        InterruptInput {
            input,
            key: Some(item.0),
        }
    }
}

impl Steering {
    fn offer_guard(&self) -> MutexGuard<'_, Offer> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the offer, leaving out what the run took since the host
    /// read the queue. `joins` is what a posted prompt joins under, `None`
    /// unless `items` is all of the queue the run has not taken.
    pub(crate) fn offer(&self, items: Vec<(QueueItemId, AgentInput)>, joins: Option<JoinKey>) {
        let mut offer = self.offer_guard();
        if !offer.closed {
            offer.replace(items, joins);
        }
    }

    /// Hands work to the idle agent with `send` and offers what may join its
    /// run, in one step, so the run finds the offer from its first turn
    /// on. `None` once closed, when nothing is sent.
    pub(crate) fn hand_over<E>(
        &self,
        items: Vec<(QueueItemId, AgentInput)>,
        joins: Option<JoinKey>,
        send: impl FnOnce() -> Result<InputId, E>,
    ) -> Option<Result<InputId, E>> {
        let mut offer = self.offer_guard();
        if offer.closed {
            return None;
        }
        let sent = send();
        if let Ok(run) = sent {
            offer.last_run = run;
            offer.replace(items, joins);
        }
        Some(sent)
    }

    /// Nothing more is taken until the next offer.
    pub(crate) fn withdraw(&self) {
        self.offer_guard().withdraw();
    }

    /// The frontend is stopping the session: the run takes nothing more and
    /// the host hands nothing over, so what is queued stays queued. Returns the
    /// newest run it ever handed over.
    pub(crate) fn close(&self) -> InputId {
        let mut offer = self.offer_guard();
        offer.closed = true;
        offer.withdraw();
        offer.last_run
    }

    pub(crate) fn closed(&self) -> bool {
        self.offer_guard().closed
    }

    /// An in-process frontend posts a command that queues `item`, or cuts a run,
    /// with `send`, under the lock, so the posts the host has yet to hear of
    /// keep the order they reach it in. A `prompt` that joins the run in
    /// flight is offered at once. Returns what `send` did.
    pub(crate) fn post(
        &self,
        item: QueueItemId,
        prompt: Option<(JoinKey, AgentInput)>,
        send: impl FnOnce(Posted) -> bool,
    ) -> bool {
        let mut offer = self.offer_guard();
        let joining = prompt.filter(|(key, _)| offer.takes_posted(key));
        let posted = match joining {
            Some(_) => Posted::Offered,
            None => Posted::Blocking,
        };
        if !send(posted) {
            return false;
        }
        match joining {
            Some((key, input)) => offer.posted.push_back((item, key, input)),
            None => offer.blocking += 1,
        }
        true
    }

    /// The host heard of `item`, posted as [`Posted::Offered`]. One the run
    /// has not taken stays offered, in its place behind the offer, unless
    /// the run moved on, and then nothing posted joins until the next offer.
    /// Returns whether the run holds it.
    pub(crate) fn heard(&self, item: &QueueItemId) -> bool {
        let mut offer = self.offer_guard();
        let offer = &mut *offer;
        let Some(at) = offer.posted.iter().position(|(posted, ..)| posted == item) else {
            return offer.holds(item);
        };
        if let Some((item, key, input)) = offer.posted.remove(at) {
            if at == 0 && offer.joins.as_ref() == Some(&key) {
                offer.offered.push((item, input));
            } else {
                offer.joins = None;
            }
        }
        false
    }

    /// The host heard of a post that was [`Posted::Blocking`]. Nothing
    /// posted joins until the host offers again, with that post queued.
    pub(crate) fn unblock(&self) {
        let mut offer = self.offer_guard();
        offer.blocking = offer.blocking.saturating_sub(1);
        offer.joins = None;
    }

    /// Whether the run took `item` and has not landed it yet.
    pub(crate) fn holds(&self, item: &QueueItemId) -> bool {
        self.offer_guard().holds(item)
    }

    /// Drops `item` for `reason` as the run ends, if the run holds it and
    /// does not land it first. The first reason wins, so it drops once.
    pub(crate) fn cancel(&self, item: &QueueItemId, reason: DropReason) -> bool {
        let mut offer = self.offer_guard();
        let Some(taken) = offer.taken.iter_mut().find(|taken| taken.item == *item) else {
            return false;
        };
        taken.dropped.get_or_insert(reason);
        true
    }

    /// The item a `QueueItemConsumed` of the root says the run landed, with
    /// who posted it when the host had not heard of it as it was taken.
    pub(crate) fn landed(&self) -> Option<(QueueItemId, Option<SubscriptionId>)> {
        self.offer_guard()
            .taken
            .pop_front()
            .map(|taken| (taken.item, taken.by))
    }

    /// Once the run ended: what it took and never landed, which never ran,
    /// and must drop since a cancel named it.
    pub(crate) fn release(&self) -> Vec<(QueueItemId, DropReason)> {
        let mut offer = self.offer_guard();
        offer.withdraw();
        offer
            .taken
            .drain(..)
            .filter_map(|taken| Some((taken.item, taken.dropped?)))
            .collect()
    }
}

impl InterruptSource for Steering {
    fn poll(&self) -> Option<ExtractedCommand> {
        let mut offer = self.offer_guard();
        let offer = &mut *offer;
        let mut inputs = Vec::new();
        for (item, input) in mem::take(&mut offer.offered) {
            inputs.push(offer.take(item, None, input));
        }
        while offer
            .posted
            .front()
            .is_some_and(|(_, key, _)| offer.joins.as_ref() == Some(key))
            && let Some((item, (by, _), input)) = offer.posted.pop_front()
        {
            inputs.push(offer.take(item, by, input));
        }
        (!inputs.is_empty()).then_some(ExtractedCommand::Interrupt(inputs))
    }
}

/// A stored session's keeper, shared by its track and the host. `None` for
/// an attached session, whose frontend still saves it.
type Kept = Arc<Mutex<Option<Keeping>>>;

struct Keeping {
    keeper: SessionKeeper,
    /// The session as the keeper last took it, which may be ahead of
    /// storage. Holding it costs the session one copy at its next edit, as
    /// a queued write does.
    last: Option<Arc<StoredSession>>,
    /// The claim of a session a rewind emptied, until it is kept again.
    emptied: Option<SessionClaim>,
}

impl Keeping {
    /// A keeper on `writer` that has kept nothing yet.
    fn on(writer: &Arc<StorageWriter>) -> Kept {
        Arc::new(Mutex::new(Some(Self {
            keeper: SessionKeeper::new(Arc::clone(writer)),
            last: None,
            emptied: None,
        })))
    }
}

/// The track's end of [`Kept`].
struct SharedKeeper(Kept);

impl Persist for SharedKeeper {
    fn keep(
        &mut self,
        session: &mut Arc<StoredSession>,
        claim: &SessionClaim,
        transcript: &HistorySnapshot,
        meta: SessionMeta,
        usage: TokenUsage,
    ) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(keeping) = kept.as_mut() {
            keeping.keeper.keep(session, claim, transcript, meta, usage);
            keeping.last = Some(Arc::clone(session));
            keeping.emptied = None;
        }
    }

    fn emptied(&mut self, claim: &SessionClaim) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(keeping) = kept.as_mut() {
            keeping.emptied = Some(claim.clone());
        }
    }
}

/// See [`SessionRuntime::delete_emptied`].
fn delete_emptied(kept: &Kept) {
    let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(keeping) = kept.as_mut()
        && let Some(claim) = keeping.emptied.take()
    {
        keeping.keeper.delete(claim, |_| {});
    }
}

/// The session's events, each passed on after the plugins heard of it.
/// Dropping this does not stop the session.
pub(crate) struct RuntimeEvents(UnboundedReceiver<Envelope>);

impl SessionRuntime {
    pub(crate) async fn spawn(params: RuntimeParams) -> (Self, RuntimeEvents) {
        let RuntimeParams {
            mut setup,
            policy,
            mode,
            lua,
            connector,
            writer,
        } = params;
        // Before the session starts, so the snapshot is installed ahead of
        // every event it folds.
        let lua = lua.map(|host| {
            host.open(
                setup.resumed.id.clone(),
                setup.initial_wd.to_string_lossy().into_owned(),
                setup.model.spec(),
                &mode,
            )
        });
        let (stop, token) = SessionStop::under(&setup.stop, setup.resumed.id.id());
        setup.stop = token;
        let kept = Keeping::on(&writer);
        let steering = Arc::<Steering>::default();
        let (handle, events) = headless::spawn_interactive(InteractiveParams {
            excluded_tools: excluded_tools(&policy),
            prompt_slots: lua
                .as_ref()
                .map_or_else(no_prompt_slots, LuaSession::prompt_slots),
            background: agent_background(&policy.background),
            setup,
            connector,
            persist: Box::new(SharedKeeper(Arc::clone(&kept))),
            interrupts: Some(Arc::clone(&steering) as Arc<dyn InterruptSource>),
        })
        .await;
        let (reader, answered, events) = Reader::spawn(events, lua.clone(), false);
        (
            Self {
                handle,
                stop,
                answered,
                reader,
                lua,
                writer: Some(writer),
                kept,
                steering,
                named: 0,
            },
            events,
        )
    }

    /// The session its frontend runs in process, see [`AttachedParams`].
    /// Plugins hear of it through the frontend, and it speaks on the
    /// frontend's stream: the frontend hands every event back through the
    /// returned guard, which is all the reader reads, see
    /// [`headless::spawn_attached`].
    pub(crate) fn attach(params: AttachedParams) -> (Self, RuntimeEvents, EventStreamGuard) {
        let named = params.runs_from;
        let (stop, token) = SessionStop::sharing_mailbox(&params.stop);
        let steering = Arc::<Steering>::default();
        let (handle, events, feed) = headless::spawn_attached(
            AttachedParams {
                stop: token,
                ..params
            },
            Arc::clone(&steering) as Arc<dyn InterruptSource>,
        );
        let (reader, answered, events) = Reader::spawn(events, None, true);
        (
            Self {
                handle,
                stop,
                answered,
                reader,
                lua: None,
                writer: None,
                kept: Kept::default(),
                steering,
                named,
            },
            events,
            feed,
        )
    }

    /// Where the host offers the run in flight what it may take.
    pub(crate) fn steering(&self) -> Arc<Steering> {
        Arc::clone(&self.steering)
    }

    /// The session with all it holds besides its transcript (tool outputs,
    /// meta), as of the last turn it kept. `None` before the first.
    pub(crate) fn kept(&self) -> Option<Arc<StoredSession>> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.as_ref()?.last.clone()
    }

    /// Deletes the file of a session a rewind emptied, for a host that told
    /// every client of the cut. The user asked for it, so it goes under the
    /// runtime's own claim whoever wrote it, as for a session loaded and
    /// rewound before any turn. One a later turn kept again stays. It stays
    /// the keeper's, so the next turn a model answers writes it again.
    pub(crate) fn delete_emptied(&self) {
        delete_emptied(&self.kept);
    }

    /// See [`headless::InputSender::rewind`].
    pub(crate) fn rewind(&self, through: Option<String>) -> Result<(), SessionClosed> {
        self.handle.input_tx.rewind(through)
    }

    pub(crate) fn tool_names(&self) -> &[String] {
        &self.handle.tool_names
    }

    /// What the session spends in this process. Final once it ended.
    pub(crate) fn spend(&self) -> &SessionSpend {
        &self.handle.spend
    }

    pub(crate) fn permissions(&self) -> &Arc<PermissionManager> {
        &self.handle.permissions
    }

    /// Where permission answers of the main agent go.
    pub(crate) fn answer_tx(&self) -> &UnboundedSender<String> {
        &self.handle.answer_tx
    }

    /// The id the run that answers the input names in its `RunOrigin`. It
    /// goes on from the frontend's own, or the frontend would take the run for
    /// one it left, or of a session before.
    pub(crate) fn send(&self, input: impl Into<SessionInput>) -> Result<InputId, SessionClosed> {
        let last = self.handle.input_tx.last_sent().max(self.named);
        self.send_as(last + 1, input)
    }

    /// The frontend named a run `id`, whether or not it ever starts.
    pub(crate) fn number_past(&mut self, id: InputId) {
        self.named = self.named.max(id);
    }

    pub(crate) fn newest_named(&self) -> InputId {
        self.named
    }

    /// [`Self::send`] under the frontend's own run {id}, see
    /// [`headless::InputSender::send_as`].
    pub(crate) fn send_as(
        &self,
        id: InputId,
        input: impl Into<SessionInput>,
    ) -> Result<InputId, SessionClosed> {
        self.handle.input_tx.send_as(id, input)
    }

    /// See [`headless::Canceller::cancel`]. Outlives the runtime, so a host
    /// still cancels runs after it handed the runtime to [`Self::finish`].
    pub(crate) fn canceller(&self) -> Canceller {
        self.handle.canceller.clone()
    }

    /// Stops one running call of the root session, a moved one too, and the
    /// run goes on with its cancelled result. `false` when none runs under
    /// `call`.
    pub(crate) fn cancel_call(&self, call: &str) -> bool {
        self.handle.mailbox.cancel_call(call)
    }

    /// Stops the subagent sessions the root call `call` opened. `false` when
    /// it finds none: a session a plugin opened by chat session id, and one
    /// nested in a moved call whose run ended, answer only to their control.
    pub(crate) fn cancel_subagent(&self, call: &str) -> bool {
        // The map forgets a call when its run ends, so the subagent a moved
        // call shares its id with is stopped through the call.
        self.handle.subagent_cancels.cancel(call.to_owned()) || self.cancel_call(call)
    }

    /// Whether the run of every input sent so far has ended.
    pub(crate) fn idle(&self) -> bool {
        *self.answered.borrow() >= self.handle.input_tx.last_sent()
    }

    /// Takes effect at the next run.
    pub(crate) fn switch_model(&self, model: Model) -> Result<(), SessionClosed> {
        self.handle.model_tx.send(model).map_err(|_| SessionClosed)
    }

    /// Plugins read the mode switched to as well.
    pub(crate) fn switch_mode(&self, mode: AgentMode) {
        if let Some(lua) = &self.lua {
            lua.switch_mode(&mode);
        }
        self.handle.switch_mode(mode);
    }

    /// Takes effect at the next run, `None` lifting the cap.
    pub(crate) fn cap_context(&self, cap: Option<u32>) {
        self.handle.context_cap.send_replace(cap);
    }

    /// What background work started off the seed thinks with. A run's own
    /// input says it again for that run.
    pub(crate) fn set_chat_opts(&self, opts: RequestOptions) {
        if let Some(seed) = self.handle.mailbox.seed() {
            seed.set_chat_opts(opts);
        }
    }

    /// The model and provider the session runs on now, `None` until its
    /// first connect.
    pub(crate) fn connection(&self) -> watch::Receiver<Option<Arc<ModelSlot>>> {
        self.handle.connection.clone()
    }

    /// Changes each time a switch failed, to the model the session stayed
    /// on.
    pub(crate) fn kept_model(&self) -> watch::Receiver<String> {
        self.handle.kept_model.clone()
    }

    pub(crate) fn session_ref(&self) -> &SessionRef {
        &self.handle.session_id
    }

    /// Ends the input once the run of the last input sent ended and the
    /// handlers of that ending ran, so a compaction a `TurnEnd` handler
    /// requests still runs. A session whose events ended answers nothing
    /// more, which ends the wait too.
    async fn end_input(&mut self) {
        let last_sent = self.handle.input_tx.last_sent();
        let answered = self
            .answered
            .wait_for(|answered| *answered >= last_sent)
            .await
            .is_ok();
        if answered && let Some(lua) = &self.lua {
            lua.dispatched().await;
        }
        self.handle.input_tx.end();
    }

    /// Ends the input once every run it was sent answered, then waits for
    /// the session to end, never bounded: one with work left would drop
    /// prompts already queued. Unless {stop} resolves first: then the
    /// session stops at once, waits at most [`CLOSE_GRACE`], and plugins hear
    /// the reason {stop} gave. A keep-alive session can wait long for its
    /// background work, and a host still has to be able to close it
    /// meanwhile.
    ///
    /// However it ended, the keeper then takes one last checkpoint, with the
    /// full bill and whatever a stopped run left (its cut-off note), and the
    /// writer is flushed, so the session is on disk when this returns. The
    /// host's last live session shuts the writer down too: its last try at
    /// every write still owed, whose failures it names on stderr, since a
    /// host draws no screen and its process may exit right after.
    pub(crate) async fn finish(mut self, stop: impl Future<Output = SessionEndReason>) {
        let mut stop = pin!(stop);
        let stopped = tokio::select! {
            biased;
            reason = &mut stop => Some(reason),
            () = self.end_input() => None,
        };
        let Self {
            handle: InteractiveHandle { mut task, .. },
            stop: session_stop,
            reader,
            lua,
            writer,
            kept,
            ..
        } = self;
        // `Ok` with what the session left once it ended on its own, `Err`
        // with the reason a stop gave.
        let ended = match stopped {
            Some(reason) => Err(reason),
            None => tokio::select! {
                biased;
                reason = &mut stop => Err(reason),
                ended = &mut task => Ok(ended),
            },
        };
        let (track, reason) = match ended {
            Ok(ended) => {
                drop(session_stop);
                (
                    headless::torn_down(ended).await,
                    SessionEndReason::Completed,
                )
            }
            Err(reason) => {
                session_stop.stop();
                // Returns once the task ended, an aborted one too, so the
                // track it went down with already handed the keeper what it
                // held when the flush below runs.
                (headless::await_stopped(task, CLOSE_GRACE).await, reason)
            }
        };
        hear_out(reader, lua, reason).await;
        // Only now: ending the session for plugins stopped the background
        // work that still spent.
        drop(track);
        // The keeper holds the writer too, which only the last owner shuts.
        drop(kept.lock().unwrap_or_else(PoisonError::into_inner).take());
        let Some(writer) = writer else {
            return;
        };
        writer.flush().await;
        if let Some(writer) = Arc::into_inner(writer) {
            for unsaved in writer.shutdown(WRITER_DRAIN).await {
                eprintln!("{SAVE_FAILED}{unsaved}");
            }
        }
    }
}

/// Lets the reader pass on the last events before the session ends for
/// plugins, so a run that a close cut short still fires `TurnEnd` before
/// `SessionEnd`. The reader ends on its own, since the ended session dropped
/// its stream. Ending the session for plugins reaps its jobs and stops its
/// background work.
async fn hear_out(reader: JoinHandle<()>, lua: Option<LuaSession>, reason: SessionEndReason) {
    let _ = reader.await;
    if let Some(lua) = lua {
        lua.end(reason).await;
    }
}

/// The single reader of a session's stream.
struct Reader {
    events: SessionEvents,
    runs: RunTracker,
    lua: Option<LuaSession>,
    answered: watch::Sender<InputId>,
    /// The session names every run by the input it answers, see
    /// [`headless::spawn_attached`].
    inputs_name_runs: bool,
    out: UnboundedSender<Envelope>,
}

impl Reader {
    fn spawn(
        events: SessionEvents,
        lua: Option<LuaSession>,
        inputs_name_runs: bool,
    ) -> (JoinHandle<()>, watch::Receiver<InputId>, RuntimeEvents) {
        let (answered, answered_rx) = watch::channel(0);
        let (out, out_rx) = unbounded_channel();
        let reader = Self {
            events,
            runs: RunTracker::default(),
            lua,
            answered,
            inputs_name_runs,
            out,
        };
        (
            tokio::spawn(reader.run()),
            answered_rx,
            RuntimeEvents(out_rx),
        )
    }

    async fn run(mut self) {
        while let Some(envelope) = self.events.next().await {
            self.observe(&envelope);
            // A frontend may stop reading. The session goes on all the same.
            let _ = self.out.send(envelope);
        }
    }

    fn observe(&mut self, envelope: &Envelope) {
        let origin = self.runs.observe(envelope);
        if let Some(lua) = &self.lua {
            lua.observe(envelope, origin);
        }
        if let Some(input) = answered(self.inputs_name_runs, envelope, origin) {
            self.answered
                .send_modify(|answered| *answered = (*answered).max(input));
        }
    }
}

/// A session that names its runs by their inputs answers one with every
/// root run's end, a plugin's request its host queued included, whose
/// origin names no input.
fn answered(
    inputs_name_runs: bool,
    envelope: &Envelope,
    origin: Option<&RunOrigin>,
) -> Option<InputId> {
    if !inputs_name_runs {
        return envelope.answered_input(origin);
    }
    let ends_run = envelope.subagent.is_none()
        && matches!(
            envelope.event,
            AgentEvent::Done { .. } | AgentEvent::Error { .. }
        );
    ends_run.then_some(envelope.run_id)
}

impl RuntimeEvents {
    /// `None` once the session ended. Cancel-safe.
    pub(crate) async fn next(&mut self) -> Option<Envelope> {
        self.0.recv().await
    }
}

/// `--background-timeout`: `None` (a zero timeout) blocks every call, and a
/// wait keeps the session up that long for results once the input ends.
pub fn background_after_input(wait: Option<Duration>) -> BackgroundMode {
    wait.map_or(BackgroundMode::Blocking, |wait| BackgroundMode::KeepAlive {
        wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
    })
}

fn agent_background(mode: &BackgroundMode) -> AgentBackground {
    match mode {
        BackgroundMode::Blocking => AgentBackground::Blocking,
        // The host refuses an open with `Wake` until it can start those runs.
        BackgroundMode::Detached | BackgroundMode::Wake => AgentBackground::Detached,
        BackgroundMode::KeepAlive { wait_ms } => {
            AgentBackground::KeepAlive(Duration::from_millis(*wait_ms))
        }
        BackgroundMode::Unknown(mode) => {
            warn!(%mode, "unknown background mode, every call blocks its turn");
            AgentBackground::Blocking
        }
    }
}

fn excluded_tools(policy: &Policy) -> Vec<String> {
    let question =
        (!matches!(policy.questions, QuestionMode::Ask)).then(|| QUESTION_TOOL_NAME.to_owned());
    policy.tools.0.iter().cloned().chain(question).collect()
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::iter;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Once};

    use maki_agent::session::{Resumed, StoredSession};
    use maki_agent::tools::test_support::stub_ctx;
    use maki_agent::tools::{LocalTools, ToolRegistry};
    use maki_agent::{
        AgentConfig, AgentEvent, AgentInput, BackgroundNotice, CancelToken, Cutter, DoneReason,
        HostPrompt, InputSource, PermissionsConfig, RunOrigin, SessionMailbox, TaskEnd, ToolOutput,
        event_stream,
    };
    use maki_config::SessionDefaults;
    use maki_config::project::{self, TrustMode};
    use maki_config::providers::Protocol;
    use maki_lua::session_snapshot::STATUS_IDLE;
    use maki_lua::test_support::runtime;
    use maki_lua::{EventHandle, PluginHost};
    use maki_protocol::ExcludedTools;
    use maki_providers::model::ModelTier;
    use maki_providers::plugin::{
        self, DeclAuthority, Hook, ProviderDecl, ProviderHooks, Registration,
    };
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        AgentError, Message, ModelInfo, ProviderEvent, RequestOptions, Role, StreamResponse,
        Timeouts, TokenUsage,
    };
    use maki_storage::StateDir;
    use maki_storage::id::{MakiId, SessionRef};
    use maki_storage::sessions::SessionClaim;
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::testing::{ScriptedProvider, Turn};

    const SLUG: &str = "scripted";
    const MODEL_ID: &str = "scripted-model";
    /// Lists its models never, so a session's first run stays in flight
    /// until a stop cancels its wait for the listing.
    const STALLED_SLUG: &str = "stalled";
    const STALLED_MODEL_ID: &str = "stalled-model";
    const PLUGIN_ORIGIN: &str = "https://example.com";
    const PLUGIN_HOST: &str = "example.com";
    /// Every run ends before it would reach the provider.
    const NO_TURNS: u32 = 0;
    /// What `TurnEnd` calls a run that hit [`NO_TURNS`], cancelled or not.
    const MAX_TURNS_REASON: &str = "max_turns";
    const PROMPT: &str = "start the build";
    const TASK_ID: &str = "toolu_bg";
    const NOTICE_BODY: &str = "build finished";
    const LONG_WAIT_MS: u64 = 3_600_000;
    const RUN_ID: u64 = 7;
    const ANSWERED_INPUT: InputId = 3;
    const LISTENER_PLUGIN: &str = "listener";
    const READ_LOG_TOOL: &str = "read_log";
    const READ_ASKED_TOOL: &str = "read_asked";
    const LISTENER: &str = r#"
local log = {}
maki.api.create_autocmd("TurnStart", { callback = function()
  log[#log + 1] = "TurnStart"
end })
maki.api.create_autocmd("TurnEnd", { callback = function(ev)
  local session = maki.session.read()
  log[#log + 1] = string.format("TurnEnd:%s:%s:%s", ev.data.reason, session.status,
    tostring(session.id == ev.data.session_id))
end })
maki.api.create_autocmd("SessionEnd", { callback = function(ev)
  log[#log + 1] = "SessionEnd:" .. ev.data.reason
end })
maki.api.register_tool({
  name = "read_log",
  description = "probe",
  schema = { type = "object", properties = {}, additionalProperties = false },
  audiences = { "main" },
  handler = function() return table.concat(log, ";") end,
})
local asked = {}
maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = function(ctx)
    asked[#asked + 1] = tostring(ctx and ctx.session_id)
    return "probe"
  end,
})
maki.api.register_tool({
  name = "read_asked",
  description = "probe",
  schema = { type = "object", properties = {}, additionalProperties = false },
  audiences = { "main" },
  handler = function() return table.concat(asked, ";") end,
})
"#;
    const WAKES_AFTER_INPUT_END: &str =
        "a keep-alive session must run a woken turn once its input ended";
    const AGENT_SENDS_ON: &str =
        "a frontend that stopped reading must not fail what the agent sends";
    const PARTIAL: &str = "half a reply";
    const CUT_NOTE_STORED: &str = "a run a stop cut short must leave its cut-off note on disk";
    const SESSION_KEPT: &str = "a failed run must not take back a session already on disk";
    const REPLY: &str = "the build is green";
    const FIRST_REQUEST_FAILS: &str = "the first request fails";
    const UNBORN_UNWRITTEN: &str = "a session no model answered must have no file";
    const BORN_KEEPS_PROMPTS: &str =
        "the first write must carry the prompt of the failed run before it";
    /// The failed run's and the answered one's.
    const PROMPTS_SENT: usize = 2;
    const FIRST_ITEM: &str = "k-1";
    const SECOND_ITEM: &str = "k-2";
    const TAKEN_TWICE: &str = "a take empties the offer";
    const WITHDRAWN_TAKEN: &str = "a withdrawn offer is never taken";
    const UNNAMED_DROPPED: &str = "a take no cancel named stays queued when its run ends";
    const NOT_DROPPED_ONCE: &str = "a cancelled take drops once, unless its run landed it";
    const NAMED_RELEASED: &str = "a remove leaves a take to the run that took it";
    const POSTER: &str = "sub-tui";
    const OTHER_POSTER: &str = "sub-acp";
    const POSTED_LATE: &str = "a prompt posted mid-run joins the run's next turn, in order, once";
    const POSTED_HELD: &str = "a post the run took is the run's when the host hears of it";
    const JUMPED_AHEAD: &str = "nothing posted joins ahead of a post the run may not take";
    const CLOSED_TAKEN: &str = "a closed host hands over and offers nothing";
    const MOVED_PAST: &str = "a post the run moved past waits for the host's next offer";
    const GONE_BEFORE_THE_RESET: &str =
        "the agent's cut must leave the file for the host to delete";
    const DELETED_WRONG: &str =
        "the host's delete takes an emptied file whoever wrote it, and keeps one stored since";

    /// Fails its first request at once, then answers from its script.
    #[derive(Clone)]
    struct FailsFirst {
        failed: Arc<AtomicBool>,
        script: ScriptedProvider,
    }

    impl Provider for FailsFirst {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a Value,
            event_tx: &'a UnboundedSender<ProviderEvent>,
            opts: RequestOptions,
            session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            if !self.failed.swap(true, Ordering::Relaxed) {
                return Box::pin(ready(Err(AgentError::Config {
                    message: FIRST_REQUEST_FAILS.into(),
                })));
            }
            self.script
                .stream_message(model, messages, system, tools, event_tx, opts, session_id)
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            self.script.list_models()
        }
    }

    impl Connector for FailsFirst {
        fn connect<'a>(
            &'a self,
            _model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            let provider: Arc<dyn Provider> = Arc::new(self.clone());
            Box::pin(ready(Ok(provider)))
        }
    }

    struct Listing;

    impl Hook<(), Vec<ModelInfo>> for Listing {
        fn call(&self, (): ()) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(ready(Ok(vec![ModelInfo::id_only(MODEL_ID.into())])))
        }
    }

    struct Stalled;

    impl Hook<(), Vec<ModelInfo>> for Stalled {
        fn call(&self, (): ()) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(pending())
        }
    }

    fn registration(
        slug: &str,
        model_id: &str,
        list_models: Arc<dyn Hook<(), Vec<ModelInfo>>>,
    ) -> Registration {
        Registration {
            decl: ProviderDecl {
                slug: slug.into(),
                display_name: slug.into(),
                codec: Some(Protocol::Openai),
                base_url: Some(PLUGIN_ORIGIN.into()),
                net_hosts: vec![PLUGIN_HOST.into()],
                models: vec![
                    serde_json::from_value(json!({
                        "prefixes": [model_id],
                        "tier": ModelTier::Strong,
                    }))
                    .unwrap(),
                ],
                ..ProviderDecl::default()
            },
            hooks: ProviderHooks {
                list_models: Some(list_models),
                ..ProviderHooks::default()
            },
        }
    }

    /// Spawns its writer, so it needs a runtime.
    fn writer(tmp: &TempDir) -> Arc<StorageWriter> {
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        Arc::new(StorageWriter::new(dir, unbounded_channel().0))
    }

    /// Registered once per process, since a load replaces every provider.
    fn model(slug: &str, model_id: &str) -> Model {
        static REGISTERED: Once = Once::new();
        REGISTERED.call_once(|| {
            plugin::begin_load();
            for registration in [
                registration(SLUG, MODEL_ID, Arc::new(Listing)),
                registration(STALLED_SLUG, STALLED_MODEL_ID, Arc::new(Stalled)),
            ] {
                plugin::register(registration, DeclAuthority::Config, &[]).unwrap();
            }
            plugin::commit_load();
        });
        Model::from_spec(&format!("{slug}/{model_id}")).unwrap()
    }

    fn policy(background: BackgroundMode, questions: QuestionMode) -> Policy {
        Policy {
            background,
            questions,
            tools: ExcludedTools::default(),
        }
    }

    fn params(tmp: &TempDir, model: Model, policy: Policy, lua: Option<LuaHost>) -> RuntimeParams {
        let id = MakiId::generate();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        RuntimeParams {
            setup: SessionSetup {
                model,
                registry: Arc::new(ToolRegistry::new()),
                config: AgentConfig {
                    max_turns: Some(NO_TURNS),
                    ..AgentConfig::default()
                },
                permissions_config: PermissionsConfig::default(),
                timeouts: Timeouts::default(),
                mcp_handle: None,
                initial_wd: tmp.path().to_path_buf(),
                resumed: Resumed::empty(SessionRef::from(id)),
                claim: SessionClaim::acquire(id, &dir).expect("nothing else holds it"),
                yolo: false,
                host_prompt: HostPrompt::default(),
                defaults: SessionDefaults::default(),
                model_policy: Arc::default(),
                plugin_rules: Arc::default(),
                project_config: project::resolve_noninteractive(tmp.path(), TrustMode::Session)
                    .project_config,
                local_tools: LocalTools::default(),
                stop: CancelToken::none(),
            },
            policy,
            mode: AgentMode::Build,
            lua,
            connector: None,
            writer: writer(tmp),
        }
    }

    fn scripted() -> Model {
        model(SLUG, MODEL_ID)
    }

    fn prompt() -> AgentInput {
        AgentInput::from_defaults(
            PROMPT.into(),
            AgentMode::Build,
            Vec::new(),
            SessionDefaults::default(),
            InputSource::Headless,
        )
    }

    fn keep_alive() -> Policy {
        policy(
            BackgroundMode::KeepAlive {
                wait_ms: LONG_WAIT_MS,
            },
            QuestionMode::Excluded,
        )
    }

    fn tracking_a_task(session: MakiId) -> SessionMailbox {
        let mailbox = SessionMailbox::open(session).unwrap();
        mailbox.track(TASK_ID);
        mailbox
    }

    /// Settles the tracked task with a result that wakes the model.
    fn wake(mailbox: &SessionMailbox) {
        mailbox.settle(
            TASK_ID,
            Some(BackgroundNotice {
                markdown: false,
                text: NOTICE_BODY.into(),
                display: None,
                wake: true,
                end: TaskEnd::Finished,
            }),
        );
    }

    /// What [`LISTENER`] logs for a run whose `TurnEnd` read its own session.
    fn own_turn_end() -> String {
        format!("TurnEnd:{MAX_TURNS_REASON}:{STATUS_IDLE}:true")
    }

    fn own_turn() -> String {
        format!("TurnStart;{}", own_turn_end())
    }

    async fn run_origins(mut events: RuntimeEvents) -> Vec<RunOrigin> {
        let mut origins = Vec::new();
        while let Some(envelope) = events.next().await {
            if let AgentEvent::RunStarted { origin } = envelope.event
                && envelope.subagent.is_none()
            {
                origins.push(origin);
            }
        }
        origins
    }

    async fn streaming(events: &mut RuntimeEvents) {
        while let Some(envelope) = events.next().await {
            if matches!(envelope.event, AgentEvent::TextDelta { .. }) {
                return;
            }
        }
        panic!("the session ended before its model streamed");
    }

    async fn run_failed(events: &mut RuntimeEvents) {
        while let Some(envelope) = events.next().await {
            if matches!(envelope.event, AgentEvent::Error { .. }) {
                return;
            }
        }
        panic!("the session ended before a run failed");
    }

    async fn run_started(events: &mut RuntimeEvents) {
        while let Some(envelope) = events.next().await {
            if matches!(envelope.event, AgentEvent::RunStarted { .. }) {
                return;
            }
        }
        panic!("the session ended before its run started");
    }

    /// Runs [`LISTENER`] with no UI to answer a read no session answers, so
    /// such a read fails rather than waits.
    struct Listening {
        /// The VM lives as long as this does.
        _plugins: PluginHost,
        registry: Arc<ToolRegistry>,
        lua: LuaHost,
    }

    fn listening(host: fn(EventHandle) -> LuaHost) -> Listening {
        let registry = Arc::new(ToolRegistry::new());
        let mut plugins = PluginHost::new(Arc::clone(&registry)).unwrap();
        drop(plugins.take_ui_action_rx());
        plugins.load_source(LISTENER_PLUGIN, LISTENER).unwrap();
        Listening {
            lua: host(plugins.event_handle()),
            _plugins: plugins,
            registry,
        }
    }

    async fn read_probe(registry: &ToolRegistry, tool: &str) -> String {
        let entry = registry.get(tool).expect("the listener registers it");
        let call = entry.tool.parse(&json!({})).expect("takes no input");
        let output = call
            .execute(&stub_ctx(&AgentMode::Build))
            .await
            .output
            .unwrap_or_else(|e| panic!("{tool} failed: {e}"));
        match output {
            ToolOutput::Plain(out) => out.text,
            other => panic!("unexpected output: {other:?}"),
        }
    }

    /// How a frontend ends its session.
    enum Ending {
        /// `-p` and the SDK: the input ends, then the session.
        EndInput,
        /// ACP's close: the run in flight is stopped, which only cancels it.
        Close,
    }

    /// `-p`, SDK and ACP sessions differ only in their policy and in how they
    /// end, so a plugin hears each of them alike. ACP shares its plugin host
    /// and focuses no session, so its `TurnEnd` handler reads its own session
    /// only because the handler runs on that session's behalf. ACP closes
    /// while the run waits on its provider, and the run's `TurnEnd` still
    /// comes before `SessionEnd`.
    #[test_case(BackgroundMode::Blocking, QuestionMode::Excluded, Ending::EndInput ; "print")]
    #[test_case(
        BackgroundMode::KeepAlive { wait_ms: LONG_WAIT_MS },
        QuestionMode::Excluded,
        Ending::EndInput ;
        "sdk"
    )]
    #[test_case(BackgroundMode::Detached, QuestionMode::Ask, Ending::Close ; "acp")]
    fn plugins_hear_a_session_alike_under_every_frontend(
        background: BackgroundMode,
        questions: QuestionMode,
        ending: Ending,
    ) {
        let (host, model, reason): (fn(EventHandle) -> LuaHost, _, _) = match ending {
            Ending::EndInput => (LuaHost::sole, scripted(), SessionEndReason::Completed),
            Ending::Close => (
                LuaHost::shared,
                model(STALLED_SLUG, STALLED_MODEL_ID),
                SessionEndReason::Delete,
            ),
        };
        let Listening {
            _plugins,
            registry,
            lua,
        } = listening(host);
        let tmp = TempDir::new().unwrap();

        let log = runtime().block_on(async {
            let policy = policy(background, questions);
            let (session, mut events) =
                SessionRuntime::spawn(params(&tmp, model, policy, Some(lua))).await;
            session.send(prompt()).unwrap();
            match ending {
                Ending::EndInput => {
                    // Nobody reads them. The runtime hears them out on its own.
                    drop(events);
                    session.finish(pending()).await;
                }
                Ending::Close => {
                    run_started(&mut events).await;
                    session.finish(ready(reason)).await;
                }
            }
            read_probe(&registry, READ_LOG_TOOL).await
        });

        assert_eq!(log, format!("{};SessionEnd:{reason}", own_turn()));
    }

    #[test]
    fn sessions_sharing_a_plugin_host_each_read_their_own() {
        let Listening {
            _plugins,
            registry,
            lua,
        } = listening(LuaHost::shared);
        let tmp = TempDir::new().unwrap();

        let log = runtime().block_on(async {
            let open = || {
                let policy = policy(BackgroundMode::Detached, QuestionMode::Ask);
                SessionRuntime::spawn(params(&tmp, scripted(), policy, Some(lua.clone())))
            };
            let ((first, _first_events), (second, _second_events)) = tokio::join!(open(), open());
            first.send(prompt()).unwrap();
            second.send(prompt()).unwrap();
            tokio::join!(first.finish(pending()), second.finish(pending()));
            read_probe(&registry, READ_LOG_TOOL).await
        });

        let turn_ends: Vec<_> = log
            .split(';')
            .filter(|entry| entry.starts_with("TurnEnd"))
            .collect();
        let own = own_turn_end();
        assert_eq!(turn_ends, [own.as_str(), own.as_str()], "{log}");
    }

    /// As in the TUI, each run asks plugins for its prompt slots anew, on
    /// behalf of its own session.
    #[test]
    fn every_run_asks_plugins_for_its_own_slots() {
        let Listening {
            _plugins,
            registry,
            lua,
        } = listening(LuaHost::shared);
        let tmp = TempDir::new().unwrap();
        let policy = policy(BackgroundMode::Blocking, QuestionMode::Excluded);

        let (id, asked) = runtime().block_on(async {
            let params = params(&tmp, scripted(), policy, Some(lua));
            let id = params.setup.resumed.id.as_str().to_owned();
            let (session, _events) = SessionRuntime::spawn(params).await;
            session.send(prompt()).unwrap();
            session.send(prompt()).unwrap();
            session.finish(pending()).await;
            (id, read_probe(&registry, READ_ASKED_TOOL).await)
        });

        assert_eq!(asked, [id.as_str(), id.as_str()].join(";"));
    }

    #[tokio::test]
    async fn a_keep_alive_policy_wakes_a_turn_once_the_input_ended() {
        let tmp = TempDir::new().unwrap();
        let params = params(&tmp, scripted(), keep_alive(), None);
        let id = params.setup.resumed.id.id();
        let (mut session, events) = SessionRuntime::spawn(params).await;
        let mailbox = tracking_a_task(id);
        session.send(prompt()).unwrap();

        let ending = async {
            session.end_input().await;
            wake(&mailbox);
        };
        let ((), origins) = tokio::join!(ending, run_origins(events));

        assert!(
            matches!(
                origins.as_slice(),
                [RunOrigin::Prompt { .. }, RunOrigin::Woken { .. }]
            ),
            "{WAKES_AFTER_INPUT_END}: {origins:?}"
        );
    }

    /// `-p` stops reading at the first error, a subagent's too. The session
    /// must go on rather than fail its next send: the turn a result wakes
    /// once the input ended still runs, and plugins hear all of it.
    #[test]
    fn a_frontend_that_stops_reading_leaves_the_session_running() {
        let Listening {
            _plugins,
            registry,
            lua,
        } = listening(LuaHost::sole);
        let tmp = TempDir::new().unwrap();

        let log = runtime().block_on(async {
            let params = params(&tmp, scripted(), keep_alive(), Some(lua));
            let id = params.setup.resumed.id.id();
            let (mut session, events) = SessionRuntime::spawn(params).await;
            let mailbox = tracking_a_task(id);
            session.send(prompt()).unwrap();
            drop(events);
            session.end_input().await;
            wake(&mailbox);
            session.finish(pending()).await;
            read_probe(&registry, READ_LOG_TOOL).await
        });

        let turn = own_turn();
        assert_eq!(
            log,
            format!("{turn};{turn};SessionEnd:{}", SessionEndReason::Completed),
            "{AGENT_SENDS_ON}"
        );
    }

    /// A cancel while the model streams, then a close: the run adds its
    /// cut-off note only as it hears the cancel, and the session's last
    /// checkpoint, flushed before `finish` returns, still puts it on disk.
    #[tokio::test]
    async fn a_run_cut_short_leaves_its_cut_off_note_on_disk() {
        let tmp = TempDir::new().unwrap();
        let policy = policy(BackgroundMode::Detached, QuestionMode::Excluded);
        let mut params = params(&tmp, ScriptedProvider::model(), policy, None);
        params.setup.config = AgentConfig::default();
        params.connector = Some(Arc::new(ScriptedProvider::new(vec![Turn::Stall(PARTIAL)])));
        let id = params.setup.resumed.id.id();
        let (session, mut events) = SessionRuntime::spawn(params).await;
        session.send(prompt()).unwrap();
        streaming(&mut events).await;

        session.canceller().cancel();
        session.finish(ready(SessionEndReason::Delete)).await;

        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let stored = StoredSession::load(id, &dir).expect(CUT_NOTE_STORED);
        // The cancel marker follows the cut reply, so the reply is not last.
        let reply = stored
            .messages()
            .iter()
            .rfind(|message| message.role == Role::Assistant)
            .expect(CUT_NOTE_STORED);
        let text = reply.first_text_content().expect(CUT_NOTE_STORED);
        assert_eq!(
            text,
            format!("{PARTIAL}\n\n{}", Cutter::User.cut_reply_note()),
            "{CUT_NOTE_STORED}"
        );
    }

    /// A cancel before the model's first token leaves the prompt and the
    /// cancel marker, no answer, and that reaches disk: only a failed run
    /// leaves a new session unborn. A run that fails after it keeps it.
    #[tokio::test]
    async fn a_failed_run_after_a_cancelled_one_keeps_the_session() {
        let tmp = TempDir::new().unwrap();
        let policy = policy(BackgroundMode::Detached, QuestionMode::Excluded);
        let mut params = params(&tmp, ScriptedProvider::model(), policy, None);
        params.setup.config = AgentConfig::default();
        // An empty delta: the request is out, and the cancel lands before
        // its first token. The script then runs out, which fails the next
        // run.
        params.connector = Some(Arc::new(ScriptedProvider::new(vec![Turn::Stall("")])));
        let id = params.setup.resumed.id.id();
        let (session, mut events) = SessionRuntime::spawn(params).await;
        session.send(prompt()).unwrap();
        streaming(&mut events).await;

        session.canceller().cancel();
        session.send(prompt()).unwrap();
        run_failed(&mut events).await;
        session.finish(ready(SessionEndReason::Shutdown)).await;

        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let stored = StoredSession::load(id, &dir).expect(SESSION_KEPT);
        assert!(
            stored
                .messages()
                .iter()
                .any(|message| message.user_text() == Some(PROMPT)),
            "{SESSION_KEPT}"
        );
    }

    /// A new session gets no file until a model answered. The failed run's
    /// prompt stays in the history meanwhile, so the model sees it again,
    /// and the first write carries it along with the answered one.
    #[tokio::test]
    async fn a_failed_first_run_writes_nothing_and_the_first_answer_stores_its_prompt() {
        let tmp = TempDir::new().unwrap();
        let policy = policy(BackgroundMode::Detached, QuestionMode::Excluded);
        let mut params = params(&tmp, ScriptedProvider::model(), policy, None);
        params.setup.config = AgentConfig::default();
        params.connector = Some(Arc::new(FailsFirst {
            failed: Arc::default(),
            script: ScriptedProvider::new(vec![Turn::Text(REPLY)]),
        }));
        let writer = Arc::clone(&params.writer);
        let id = params.setup.resumed.id.id();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let (session, mut events) = SessionRuntime::spawn(params).await;
        session.send(prompt()).unwrap();
        run_failed(&mut events).await;
        writer.flush().await;
        assert!(StoredSession::load(id, &dir).is_err(), "{UNBORN_UNWRITTEN}");

        session.send(prompt()).unwrap();
        session.finish(pending()).await;

        let stored = StoredSession::load(id, &dir).expect(BORN_KEEPS_PROMPTS);
        let prompts = stored
            .messages()
            .iter()
            .filter(|message| message.user_text() == Some(PROMPT))
            .count();
        assert_eq!(prompts, PROMPTS_SENT, "{BORN_KEEPS_PROMPTS}");
        let reply = stored
            .messages()
            .last()
            .and_then(Message::first_text_content);
        assert_eq!(reply, Some(REPLY), "{BORN_KEEPS_PROMPTS}");
    }

    /// The input ends on this, so only a run that answers host input
    /// publishes it, and only once it ended.
    #[test_case(RunOrigin::Prompt { input: ANSWERED_INPUT, text: String::new() }, ANSWERED_INPUT ; "prompt")]
    #[test_case(RunOrigin::Compact { input: ANSWERED_INPUT }, ANSWERED_INPUT ; "host_compact")]
    #[test_case(RunOrigin::Woken { text: String::new() }, 0 ; "woken")]
    #[test_case(RunOrigin::Requested, 0 ; "requested")]
    fn a_run_ending_publishes_the_input_it_answered(origin: RunOrigin, expected: InputId) {
        let (_guard, events) = event_stream();
        let (answered, answered_rx) = watch::channel(0);
        let mut reader = Reader {
            events,
            runs: RunTracker::default(),
            lua: None,
            answered,
            inputs_name_runs: false,
            out: unbounded_channel().0,
        };
        let run = |event| Envelope {
            event,
            subagent: None,
            run_id: RUN_ID,
        };

        reader.observe(&run(AgentEvent::RunStarted { origin }));
        assert_eq!(*answered_rx.borrow(), 0);

        reader.observe(&run(AgentEvent::Done {
            usage: TokenUsage::default(),
            cost: None,
            list_cost: None,
            context_size: 0,
            context_window: 0,
            num_turns: 0,
            reason: DoneReason::EndTurn,
        }));
        assert_eq!(*answered_rx.borrow(), expected);
    }

    fn offered(items: &[&str]) -> Vec<(QueueItemId, AgentInput)> {
        items
            .iter()
            .map(|&item| {
                let input = AgentInput::from_defaults(
                    item.into(),
                    AgentMode::Build,
                    Vec::new(),
                    SessionDefaults::default(),
                    InputSource::Tui,
                );
                (QueueItemId(item.into()), input)
            })
            .collect()
    }

    /// The keys the run took, each the id its message joins under.
    fn taken(steering: &Steering) -> Vec<String> {
        match steering.poll() {
            Some(ExtractedCommand::Interrupt(inputs)) => {
                inputs.into_iter().filter_map(|taken| taken.key).collect()
            }
            _ => Vec::new(),
        }
    }

    fn landed(steering: &Steering) -> Option<QueueItemId> {
        steering.landed().map(|(item, _)| item)
    }

    #[test]
    fn a_take_holds_its_items_until_each_lands_in_order() {
        let steering = Steering::default();
        steering.offer(offered(&[FIRST_ITEM, SECOND_ITEM]), None);

        assert_eq!(taken(&steering), [FIRST_ITEM, SECOND_ITEM]);
        assert!(taken(&steering).is_empty(), "{TAKEN_TWICE}");
        let second = QueueItemId(SECOND_ITEM.into());
        assert!(steering.holds(&second));
        assert_eq!(landed(&steering), Some(QueueItemId(FIRST_ITEM.into())));
        assert!(steering.release().is_empty(), "{UNNAMED_DROPPED}");
        assert!(!steering.holds(&second));
    }

    #[test]
    fn a_withdrawn_offer_is_never_taken() {
        let steering = Steering::default();
        steering.offer(offered(&[FIRST_ITEM]), None);
        steering.withdraw();
        assert!(taken(&steering).is_empty(), "{WITHDRAWN_TAKEN}");
        assert!(!steering.cancel(&QueueItemId(FIRST_ITEM.into()), DropReason::Cancelled));
    }

    /// Named twice, by a remove and then a cancel, it drops once for the
    /// first, unless the run landed it after all.
    #[test_case(false, Some(DropReason::Removed) ; "cut_before_it_lands")]
    #[test_case(true, None ; "landed_after_all")]
    fn a_cancelled_take_drops_once_unless_it_lands(lands: bool, dropped: Option<DropReason>) {
        let steering = Steering::default();
        steering.offer(offered(&[FIRST_ITEM, SECOND_ITEM]), None);
        taken(&steering);
        let second = QueueItemId(SECOND_ITEM.into());

        assert!(steering.cancel(&second, DropReason::Removed));
        assert!(steering.cancel(&second, DropReason::Cancelled));
        if lands {
            steering.landed();
            steering.landed();
        }
        let expected: Vec<_> = dropped.map(|reason| (second, reason)).into_iter().collect();
        assert_eq!(steering.release(), expected, "{NOT_DROPPED_ONCE}");
    }

    /// Naming a take never takes it from the run, which still lands it.
    #[test]
    fn a_removed_take_stays_the_runs() {
        let steering = Steering::default();
        steering.offer(offered(&[FIRST_ITEM]), None);
        taken(&steering);
        let first = QueueItemId(FIRST_ITEM.into());

        assert!(steering.cancel(&first, DropReason::Removed));
        assert!(steering.holds(&first), "{NAMED_RELEASED}");
        assert_eq!(landed(&steering), Some(first), "{NAMED_RELEASED}");
        assert!(steering.release().is_empty(), "{NAMED_RELEASED}");
    }

    fn join_key(by: &str) -> JoinKey {
        let (_, input) = offered(&[FIRST_ITEM]).remove(0);
        let key = headless::batch_key(&input).expect("a plain prompt joins runs");
        (Some(SubscriptionId(by.into())), key)
    }

    /// Posts {item} as a prompt of {by}, and returns what it did.
    fn post(steering: &Steering, item: &str, by: &str) -> Posted {
        let (item, input) = offered(&[item]).remove(0);
        let mut posted = Posted::Aside;
        steering.post(item, Some((join_key(by), input)), |sent| {
            posted = sent;
            true
        });
        posted
    }

    /// What the frontend posts while the run is in flight makes the run's
    /// next turn, whether or not the host heard of it first.
    #[test_case(false ; "before_the_host_heard")]
    #[test_case(true ; "after_the_host_heard")]
    fn a_prompt_posted_mid_run_joins_its_next_turn(heard: bool) {
        let steering = Steering::default();
        steering.offer(Vec::new(), Some(join_key(POSTER)));
        assert_eq!(post(&steering, FIRST_ITEM, POSTER), Posted::Offered);
        assert_eq!(post(&steering, SECOND_ITEM, POSTER), Posted::Offered);
        if heard {
            assert!(!steering.heard(&QueueItemId(FIRST_ITEM.into())));
            steering.offer(offered(&[FIRST_ITEM]), Some(join_key(POSTER)));
        }

        assert_eq!(taken(&steering), [FIRST_ITEM, SECOND_ITEM], "{POSTED_LATE}");
        assert!(taken(&steering).is_empty(), "{POSTED_LATE}");
        assert!(
            steering.heard(&QueueItemId(SECOND_ITEM.into())),
            "{POSTED_HELD}"
        );
        let poster = Some(SubscriptionId(POSTER.into()));
        let landed = iter::from_fn(|| steering.landed()).last();
        assert_eq!(landed, Some((QueueItemId(SECOND_ITEM.into()), poster)));
    }

    /// A post the run may not take, here another sender's, holds back the
    /// posts after it until the host heard of it.
    #[test]
    fn a_post_the_run_may_not_take_holds_back_the_rest() {
        let steering = Steering::default();
        steering.offer(Vec::new(), Some(join_key(POSTER)));

        assert_eq!(post(&steering, FIRST_ITEM, OTHER_POSTER), Posted::Blocking);
        assert_eq!(post(&steering, SECOND_ITEM, POSTER), Posted::Blocking);
        assert!(taken(&steering).is_empty(), "{JUMPED_AHEAD}");
    }

    #[test]
    fn a_closed_host_hands_over_and_offers_nothing() {
        let steering = Steering::default();
        steering.close();

        let handed = steering.hand_over(offered(&[FIRST_ITEM]), Some(join_key(POSTER)), || {
            Ok::<InputId, ()>(1)
        });
        assert!(handed.is_none(), "{CLOSED_TAKEN}");
        assert_eq!(post(&steering, SECOND_ITEM, POSTER), Posted::Blocking);
        assert!(taken(&steering).is_empty(), "{CLOSED_TAKEN}");
    }

    /// A cut withdraws the offer, so a post the host hears of after it is
    /// left for the host to queue and offer again, ahead of later posts.
    #[test]
    fn a_post_the_run_moved_past_waits_for_the_next_offer() {
        let steering = Steering::default();
        steering.offer(Vec::new(), Some(join_key(POSTER)));
        post(&steering, FIRST_ITEM, POSTER);
        post(&steering, SECOND_ITEM, POSTER);
        steering.withdraw();

        assert!(!steering.heard(&QueueItemId(FIRST_ITEM.into())));
        assert!(taken(&steering).is_empty(), "{MOVED_PAST}");
    }

    /// The agent's cut to nothing leaves the file, so no client finds it
    /// gone before the reset. The host's delete after it takes the file
    /// whoever wrote it, as for a session loaded and rewound before any
    /// turn, unless a prompt queued behind the rewind stored it again.
    #[test_case(true, false ; "written_here_goes_after_the_reset")]
    #[test_case(false, false ; "loaded_and_rewound_at_once_goes")]
    #[test_case(true, true ; "stored_again_by_a_queued_prompt_stays")]
    #[tokio::test]
    async fn a_rewind_to_nothing_deletes_only_after_the_reset(by_turn: bool, stored_again: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let writer = writer(&tmp);
        let kept = Keeping::on(&writer);
        let mut track = SharedKeeper(Arc::clone(&kept));
        let claim = SessionClaim::fresh(&dir);
        let mut session = StoredSession::new(MODEL_ID, &tmp.path().to_string_lossy());
        session.id = claim.id();
        let mut session = Arc::new(session);
        let held = |text: &str| HistorySnapshot::new(vec![Message::user(text.into())]);
        if by_turn {
            let meta = SessionMeta::default();
            track.keep(
                &mut session,
                &claim,
                &held(PROMPT),
                meta,
                TokenUsage::default(),
            );
        } else {
            Arc::make_mut(&mut session).push_message(Message::user(PROMPT.into()));
            claim.persist(&*session).unwrap();
        }

        track.emptied(&claim);
        writer.flush().await;
        assert!(
            StoredSession::load(claim.id(), &dir).is_ok(),
            "{GONE_BEFORE_THE_RESET}"
        );

        if stored_again {
            let meta = SessionMeta::default();
            track.keep(
                &mut session,
                &claim,
                &held(NOTICE_BODY),
                meta,
                TokenUsage::default(),
            );
        }
        delete_emptied(&kept);
        writer.flush().await;
        assert_eq!(
            StoredSession::load(claim.id(), &dir).is_ok(),
            stored_again,
            "{DELETED_WRONG}"
        );
    }
}
