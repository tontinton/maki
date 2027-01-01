//! What the randomized session tests share, the crash test of the host and the tab
//! model of the TUI: the calls a scripted model makes, a plugin that drops prompts, the
//! disk a crash leaves, what a stored session holds, and the runner that hunts and shrinks.
//!
//! A test is one thread, and so is all that is noted here. [`restart`] forgets it.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::future::ready;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::iter;
use std::mem;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use futures::FutureExt;
use maki_agent::agent::{AgentCall, AgentHook, AgentSlot};
use maki_agent::session::{StoredSession, tool_use_ids};
use maki_agent::tools::{
    BoxFuture, DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, MovedCall, ParseError,
    Tool, ToolContext, ToolExecResult, ToolInvocation, Verdict,
};
use maki_agent::{
    AgentEvent, BackgroundNotice, CancelToken, Envelope, EventSender, MovedTrigger, RunLedger,
    SessionControl, SessionMailbox, SubagentInfo, TaskEnd, TaskHome, TextOutput, ToolDoneEvent,
    ToolOutput, TurnCompleteEvent,
};
use maki_protocol::{QueueItemId, RunCause, Sequenced, SessionEvent, SessionView};
use maki_providers::{ContentBlock, Message, Role, TokenUsage};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::sessions::SESSIONS_DIR;
use proptest::prelude::{Just, Strategy, prop_oneof};
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestError, TestRunner};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot, watch};

const MAX_LINES: usize = 200;
const MAX_LINE: usize = 400;
const RAM_DISK: &str = "/dev/shm";

/// The tool of every call, and the plugin it is of.
pub const WORK: &str = "work";
/// How the name of each session a plugin opens starts.
pub const SESSION: &str = "s";
const KIND: &str = "kind";
const INNER: &str = "i";
const RECEIPT: &str = "moved to the background";
const STOPPED: &str = "stopped";
const HELPER_MODEL: &str = "helper-model";
const COST: f64 = 0.5;
/// The field of a prompt a layer reads.
const PROMPT_TEXT: &str = "text";
const CENSORED: &str = "a plugin says no to:";

const LEFT_UNSAID: &str = "a prompt left the queue, and nothing said why";
const RUNS_BEHIND: &str = "a prompt is queued ahead of the one that runs";
const STARTED_UNQUEUED: &str = "a run started with a prompt that is not in the queue";
const JOINED_UNQUEUED: &str = "a prompt joined a run without having been in the queue";
const JOINED_TWICE: &str = "a prompt joined the run that has it already";
const DROPPED_IN_A_RUN: &str = "a prompt dropped while its run goes on";

pub type Checked = Result<(), String>;

thread_local! {
    static TRACE: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
    static LIVE: Cell<bool> = const { Cell::new(false) };
    /// The work of the calls in flight, oldest first.
    static WORKING: RefCell<Vec<oneshot::Sender<()>>> = const { RefCell::new(Vec::new()) };
    /// What each subagent handed over last, by its call.
    static HANDED: RefCell<HashMap<String, Vec<Message>>> = RefCell::default();
    /// What each subagent at work bills to, by its call.
    static BILLED: RefCell<HashMap<String, Arc<RunLedger>>> = RefCell::default();
    static AS_PLUGINS: Cell<bool> = const { Cell::new(false) };
    static IS_DEAF: Cell<bool> = const { Cell::new(false) };
    /// Of the driver of each session, whether it may take its next step.
    static GATES: RefCell<Vec<watch::Sender<bool>>> = const { RefCell::new(Vec::new()) };
    /// Names every message, call and bill of a case, each once.
    static NAMES: Cell<u64> = const { Cell::new(0) };
}

/// A random test: how many cases it tries and from which seed, unless the
/// variables say so. A run that raises the count without a seed draws a new one.
pub struct Hunt {
    pub cases_var: &'static str,
    pub seed_var: &'static str,
    pub cases: u32,
    pub seed: u64,
    pub max_shrinks: u32,
}

impl Hunt {
    /// Panics with the shrunk failure, as `replay` writes it down for a named case.
    pub fn run<S: Strategy>(
        &self,
        cases: &S,
        play: impl Fn(&S::Value) -> Checked,
        replay: impl Fn(&S::Value) -> String,
    ) {
        let count = number_from(self.cases_var);
        let drawn = count.map_or(self.seed, |_: u32| {
            RandomState::new().build_hasher().finish()
        });
        let seed = number_from(self.seed_var).unwrap_or(drawn);
        let mut runner = TestRunner::new(Config {
            cases: count.unwrap_or(self.cases),
            max_shrink_iters: self.max_shrinks,
            failure_persistence: None,
            rng_seed: RngSeed::Fixed(seed),
            ..Config::default()
        });
        // A failure may not replay, so it brings its own trace.
        let failed = RefCell::default();
        let outcome = runner.run(cases, |case| {
            play(&case).map_err(|why| {
                failed.replace(traced());
                TestCaseError::fail(why)
            })
        });
        match outcome {
            Ok(()) => {}
            Err(TestError::Fail(why, case)) => {
                let (trace, case) = (failed.into_inner(), replay(&case));
                panic!("{why}\nseed {seed}, replays as\n{case}\n{trace}")
            }
            Err(TestError::Abort(why)) => panic!("{why}"),
        }
    }
}

fn number_from<T: FromStr>(var: &str) -> Option<T> {
    env::var(var).ok()?.parse().ok()
}

/// A case starts with nothing of the one before. With `trace_var` set it prints
/// each line as it comes. A failure prints the last of them anyway.
pub fn restart(trace_var: &str) {
    TRACE.take();
    LIVE.set(env::var_os(trace_var).is_some());
    stop_work();
    HANDED.take();
    BILLED.take();
    AS_PLUGINS.set(false);
    IS_DEAF.set(false);
    GATES.take();
    NAMES.set(0);
}

/// Until the next [`restart`] the work tells all that plugins tell: a subagent commits its
/// messages and says that it starts a call. The crash test does without, as its shrunk
/// cases count on fewer events.
pub fn work_as_plugins_do() {
    AS_PLUGINS.set(true);
}

/// Whether work that is told to stop goes on until a step ends it, as a tool does that
/// looks at no cancel.
pub fn work_ignores_stops(is_deaf: bool) {
    IS_DEAF.set(is_deaf);
}

/// The drivers of the sessions that are open now take no step until [`hosts_go_on`], as if
/// they waited for a disk. All else goes on.
pub fn hosts_fall_behind() {
    open_gates(false);
}

pub fn hosts_go_on() {
    open_gates(true);
}

fn open_gates(is_open: bool) {
    GATES.with_borrow(|gates| {
        for gate in gates {
            gate.send_replace(is_open);
        }
    });
}

/// What a driver waits for before each step.
pub(crate) struct Gate(watch::Receiver<bool>);

impl Gate {
    pub(crate) fn new() -> Self {
        let (gate, passes) = watch::channel(true);
        GATES.with_borrow_mut(|gates| {
            gates.retain(|gate| !gate.is_closed());
            gates.push(gate);
        });
        Self(passes)
    }

    pub(crate) async fn pass(&mut self) {
        let _ = self.0.wait_for(|is_open| *is_open).await;
    }
}

/// Nobody ends the work in flight any more.
pub fn stop_work() {
    WORKING.take();
}

pub fn is_working() -> bool {
    WORKING.with_borrow(|working| !working.is_empty())
}

/// The transcript the subagent `id` handed over last.
pub fn handed(id: &str) -> Option<Vec<Message>> {
    HANDED.with_borrow(|handed| handed.get(id).cloned())
}

/// The subagent `id` handed `transcript` over, in an earlier process.
pub fn hand(id: String, transcript: Vec<Message>) {
    HANDED.with_borrow_mut(|handed| handed.insert(id, transcript));
}

/// Each subagent still at work spends one more turn that no event tells of.
pub fn bill_untold() -> Vec<TokenUsage> {
    let ledgers = BILLED.take().into_values();
    let billed = ledgers.map(|ledger| {
        let usage = bill();
        ledger.add(usage, usage.cost, None);
        usage
    });
    billed.collect()
}

/// What a call does. All but `Quick` work until a step ends them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Quick,
    Held,
    Moved,
    Task,
    MovedTask,
    /// Moves with two tasks nested in it, one of them done at once.
    Batch,
    /// Done at once, but the session its plugin opened beside the chat works on.
    Session,
}

impl Kind {
    pub fn any() -> impl Strategy<Value = Self> {
        prop_oneof![
            4 => Just(Self::Quick),
            2 => Just(Self::Held),
            2 => Just(Self::Moved),
            2 => Just(Self::Task),
            2 => Just(Self::MovedTask),
            2 => Just(Self::Batch),
            1 => Just(Self::Session),
        ]
    }
}

/// What a model says to have `kind` done under the name `id`.
pub fn call(id: impl Into<String>, kind: Kind) -> ContentBlock {
    ContentBlock::tool_use(id, WORK, json!({ KIND: format!("{kind:?}") }))
}

pub fn next_name() -> u64 {
    NAMES.replace(NAMES.get() + 1)
}

pub fn trace(mut line: String) {
    line.truncate(line.floor_char_boundary(MAX_LINE));
    if LIVE.get() {
        eprintln!("{line}");
    }
    TRACE.with_borrow_mut(|lines| {
        if lines.len() == MAX_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    });
}

pub fn traced() -> String {
    TRACE.with_borrow_mut(|lines| lines.make_contiguous().join("\n"))
}

pub fn pick(nth: u8, len: usize) -> Option<usize> {
    usize::from(nth).checked_rem(len)
}

/// No two bills are alike, so a sum names what is in it.
pub fn bill() -> TokenUsage {
    TokenUsage {
        input: 1 + next_name(),
        output: 1,
        cost: Some(COST),
        ..TokenUsage::default()
    }
}

/// A plugin that drops the next prompt a run takes, or thinks it over, each time a step
/// tells it to.
#[derive(Clone, Default)]
pub struct Censor(Arc<Mutex<Censored>>, Arc<Notify>);

#[derive(Default)]
struct Censored {
    is_armed: bool,
    is_slow: bool,
    /// It has yet to answer, or its run was cut before it did.
    is_thinking: bool,
    /// The prompts it said no to, heeded or not.
    denied: HashSet<String>,
    dropped: HashSet<String>,
}

impl Censor {
    pub fn arm(&self) {
        self.state().is_armed = true;
    }

    pub fn slow_down(&self) {
        self.state().is_slow = true;
    }

    /// It lets pass what it thinks over.
    pub fn decide(&self) {
        let mut censored = self.state();
        censored.is_slow = false;
        censored.is_thinking = false;
        self.1.notify_waiters();
    }

    /// The agent dropped a prompt for that `reason`. A run that is cut meanwhile heeds
    /// nobody.
    pub fn is_heeded(&self, reason: &str) {
        let dropped = reason.strip_prefix(CENSORED).map(str::to_owned);
        self.state().dropped.extend(dropped);
    }

    /// Whoever sent `text` did so again.
    pub fn forgets(&self, text: &str) {
        self.state().dropped.remove(text);
    }

    pub fn dropped(&self) -> HashSet<String> {
        self.state().dropped.clone()
    }

    /// For a test that does not hear all the agent says.
    pub fn denied(&self) -> HashSet<String> {
        self.state().denied.clone()
    }

    fn state(&self) -> MutexGuard<'_, Censored> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AgentHook for Censor {
    fn wraps(&self, slot: AgentSlot) -> bool {
        let censored = self.state();
        let is_asked = censored.is_armed || censored.is_slow || censored.is_thinking;
        slot == AgentSlot::UserMessage && is_asked
    }

    fn answer_grace(&self) -> Duration {
        Duration::ZERO
    }

    fn run<'a>(
        &'a self,
        _slot: AgentSlot,
        value: Value,
        call: &'a AgentCall<'a>,
        _deadline: Instant,
    ) -> BoxFuture<'a, Verdict> {
        let mut censored = self.state();
        let is_slow = mem::take(&mut censored.is_slow);
        censored.is_thinking = is_slow && !call.cancel.is_cancelled();
        if censored.is_thinking {
            let decided = self.1.notified();
            return Box::pin(async move {
                decided.await;
                Verdict::Unchanged
            });
        }
        if !mem::take(&mut censored.is_armed) {
            return Box::pin(ready(Verdict::Unchanged));
        }
        let text = value[PROMPT_TEXT].as_str().unwrap_or_default();
        censored.denied.insert(text.to_owned());
        Box::pin(ready(Verdict::Denied(format!("{CENSORED}{text}"))))
    }
}

/// The tool behind every call. What it does its input says, see [`call`].
pub struct Work;

struct WorkCall(Kind);

impl Tool for Work {
    fn name(&self) -> &str {
        WORK
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        WORK.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {KIND: {"type": "string"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let named = input[KIND].as_str().unwrap_or_default();
        let kinds = [
            Kind::Held,
            Kind::Moved,
            Kind::Task,
            Kind::MovedTask,
            Kind::Batch,
            Kind::Session,
            Kind::Quick,
        ];
        let kind = kinds.into_iter().find(|kind| format!("{kind:?}") == named);
        Ok(Box::new(WorkCall(kind.unwrap_or(Kind::Quick))))
    }
}

impl ToolInvocation for WorkCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(WORK.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let id = ctx.tool_use_id.clone().unwrap_or_default();
        let kind = self.0;
        if kind == Kind::Quick {
            return Box::pin(ready(ToolExecResult::from(Ok(output_of(&id)))));
        }
        if kind == Kind::Session {
            let session = format!("{SESSION}{}", next_name());
            let helper = Helper::open(ctx, &session, None, &CancelToken::none());
            tokio::spawn(work(session, CancelToken::none(), Some(helper)));
            return Box::pin(ready(ToolExecResult::from(Ok(output_of(&id)))));
        }
        let moves = matches!(kind, Kind::Moved | Kind::MovedTask | Kind::Batch);
        let moving = moves.then(|| Moving::of(ctx)).flatten();
        let cancel = match &moving {
            Some(moving) => moving.cancel.clone(),
            None => ctx.cancel.clone(),
        };
        let nested = || {
            let task = format!("{SESSION}{}", next_name());
            Helper::open(ctx, &task, Some(&id), &cancel)
        };
        let subagent = match kind {
            Kind::Task | Kind::MovedTask => Some(Helper::open(ctx, &id, None, &cancel)),
            Kind::Batch => {
                nested().close();
                Some(nested())
            }
            _ => None,
        };
        let work = work(id, cancel, subagent);
        Box::pin(async move {
            match moving {
                Some(moving) => moving.land(work),
                None => work.await,
            }
        })
    }
}

pub fn output_of(id: &str) -> ToolOutput {
    ToolOutput::Plain(TextOutput {
        state: Some(state_of(id)),
        ..format!("out of {id}").into()
    })
}

pub fn state_of(id: &str) -> Value {
    json!({ "call": id })
}

fn work(
    id: String,
    cancel: CancelToken,
    helper: Option<Helper>,
) -> BoxFuture<'static, ToolExecResult> {
    let (done, mut ended) = oneshot::channel();
    WORKING.with_borrow_mut(|working| working.push(done));
    Box::pin(async move {
        let mut is_done = cancel.race(&mut ended).await.is_ok();
        is_done = is_done || IS_DEAF.get() && ended.await.is_ok();
        let result = match is_done {
            true => Ok(output_of(&id)),
            false => Err(STOPPED.to_owned()),
        };
        if let Some(helper) = helper {
            if !is_done && AS_PLUGINS.get() {
                // The turn a stop cuts is billed too.
                helper.bill_turn(Message::default());
            }
            helper.close();
        }
        ToolExecResult::from(result)
    })
}

/// A subagent as the plugin that opens one speaks for it: it commits a prompt,
/// makes a call, bills a turn, and hands its transcript over at its end.
struct Helper {
    info: SubagentInfo,
    events: EventSender,
    ledger: Arc<RunLedger>,
    transcript: Vec<Message>,
}

impl Helper {
    fn open(ctx: &ToolContext, id: &str, under: Option<&str>, cancel: &CancelToken) -> Self {
        let inner = format!("{INNER}{}", next_name());
        let calling = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(inner.as_str(), WORK, json!({}))].into(),
            ..Message::default()
        };
        let mut transcript = vec![Message::user(format!("for {id}")), calling.clone()];
        if AS_PLUGINS.get() {
            for message in &mut transcript {
                message.message_id = Some(format!("m{}", next_name()));
            }
        }
        let helper = Self {
            info: SubagentInfo {
                parent_tool_use_id: id.to_owned(),
                name: format!("t{id}"),
                prompt: None,
                model: Some(HELPER_MODEL.into()),
                opts: None,
                answer_tx: None,
                control: Arc::new(SessionControl::new(cancel)),
                parent_call: under.map(str::to_owned),
                plugin: Some(Arc::from(WORK)),
            },
            events: ctx.event_tx.clone(),
            ledger: RunLedger::child(&ctx.ledger),
            transcript,
        };
        helper.commit(0);
        let ledger = Arc::clone(&helper.ledger);
        BILLED.with_borrow_mut(|billed| billed.insert(id.to_owned(), ledger));
        helper.bill_turn(calling);
        helper.commit(1);
        if AS_PLUGINS.get() {
            helper.say(AgentEvent::ToolPending {
                id: inner.clone(),
                name: WORK.into(),
            });
        }
        helper.say(AgentEvent::ToolDone(Box::new(ToolDoneEvent {
            tool: Arc::from(WORK),
            output: Arc::new(output_of(&inner)),
            id: inner,
            is_error: false,
            annotation: None,
            written_path: None,
            call: None,
            backgrounded: false,
        })));
        helper
    }

    fn bill_turn(&self, message: Message) {
        let usage = bill();
        self.ledger.add(usage, Some(COST), None);
        self.say(AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message,
            usage,
            model: HELPER_MODEL.into(),
            provider: Arc::from(WORK),
            cost: Some(COST),
            subsidised_list_cost: None,
            context_size: None,
            context_window: 0,
            stop_reason: None,
            duration_ms: 0,
            ttft_ms: None,
        })));
    }

    /// The `nth` message is in its transcript.
    fn commit(&self, nth: usize) {
        if AS_PLUGINS.get() {
            let message = Box::new(self.transcript[nth].clone());
            self.say(AgentEvent::HistoryAppended { message });
        }
    }

    fn say(&self, event: AgentEvent) {
        let _ = self.events.send_envelope(Envelope {
            event,
            subagent: Some(self.info.clone()),
            run_id: self.events.run_id(),
        });
    }

    fn close(self) {
        let id = self.info.parent_tool_use_id.clone();
        BILLED.with_borrow_mut(|billed| billed.remove(&id));
        HANDED.with_borrow_mut(|handed| handed.insert(id.clone(), self.transcript.clone()));
        let _ = self.events.send(AgentEvent::SubagentHistory {
            tool_use_id: id,
            messages: self.transcript.clone(),
        });
        self.say(AgentEvent::StreamClosed);
    }
}

/// A call on its way to the background. No plugin host runs here, so it settles
/// its receipt as that would.
struct Moving {
    id: String,
    cancel: CancelToken,
    trigger: MovedTrigger,
    events: EventSender,
    mailbox: SessionMailbox,
}

impl Moving {
    fn of(ctx: &ToolContext) -> Option<Self> {
        let call = ctx.call.as_ref()?;
        let mailbox = ctx.mailbox.clone()?;
        let id = call.id().to_owned();
        let home = TaskHome {
            chat: ctx.session_id.as_ref()?.id(),
            id: id.clone(),
            plugin: Arc::from(WORK),
        };
        let trigger = call.move_to(home).ok()?;
        mailbox.track(&id);
        Some(Self {
            id,
            cancel: call.cancel().clone(),
            trigger,
            events: ctx.event_tx.clone(),
            mailbox,
        })
    }

    fn land(self, work: BoxFuture<'static, ToolExecResult>) -> ToolExecResult {
        let Self {
            id,
            cancel: _,
            trigger,
            events,
            mailbox,
        } = self;
        let land = move |done: Option<ToolDoneEvent>| {
            let end = match trigger.is_cancelled() {
                true => TaskEnd::Cancelled,
                false => TaskEnd::Finished,
            };
            let ended = AgentEvent::MovedCallEnded {
                id: id.clone(),
                end,
                done: done.map(Box::new),
            };
            let notice = BackgroundNotice {
                text: format!("done {id}"),
                display: None,
                // As for a plugin, a stop wakes nobody.
                wake: end != TaskEnd::Cancelled,
                end,
                markdown: false,
            };
            mailbox.settle_telling(&id, Some(notice), || events.try_send(ended));
        };
        ToolExecResult {
            moved: Some(MovedCall {
                result: Box::pin(work.map(Some)),
                land: Box::new(land),
            }),
            ..ToolExecResult::from(Ok(ToolOutput::Plain(RECEIPT.into())))
        }
    }
}

/// What the file of a session and its archive hold between them, by the names of
/// the messages, the calls and the subagents.
#[derive(Default)]
pub struct Held {
    pub messages: HashSet<String>,
    pub outputs: HashSet<String>,
    pub transcripts: HashSet<String>,
    pub subagents: HashSet<String>,
}

impl Held {
    pub fn of(loaded: &StoredSession, dir: &StateDir) -> Result<Self, String> {
        let mut held = Self::default();
        held.add(loaded);
        for window in StoredSession::archive_windows(loaded.id, dir) {
            let archived = StoredSession::archive(loaded.id, window.seq, dir);
            let archived = archived.map_err(|e| format!("an archive does not load: {e}"))?;
            held.add(&archived.ok_or("an archive is gone")?);
        }
        Ok(held)
    }

    pub fn add(&mut self, session: &StoredSession) {
        let messages = session.messages().iter();
        self.messages
            .extend(messages.filter_map(|m| m.message_id.clone()));
        self.outputs.extend(session.tool_outputs().keys().cloned());
        self.transcripts
            .extend(session.subagent_messages().keys().cloned());
        let subagents = session.subagents().iter();
        self.subagents
            .extend(subagents.map(|kept| kept.tool_use_id.clone()));
    }

    /// All but the messages.
    pub fn state(&mut self) -> [&mut HashSet<String>; 3] {
        [
            &mut self.outputs,
            &mut self.transcripts,
            &mut self.subagents,
        ]
    }

    /// Whether all of `flushed` is there.
    pub fn check(&self, flushed: &Self) -> Checked {
        let parts = [
            ("message", &self.messages, &flushed.messages),
            ("output", &self.outputs, &flushed.outputs),
            ("transcript", &self.transcripts, &flushed.transcripts),
            ("subagent", &self.subagents, &flushed.subagents),
        ];
        for (what, held, flushed) in parts {
            let gone = flushed.difference(held).next();
            ensure(gone.is_none(), || {
                format!("the {what} {gone:?} was flushed and is gone")
            })?;
        }
        Ok(())
    }
}

/// In memory where that works, since a case writes the disk through many times.
pub fn state_dir() -> TempDir {
    TempDir::new_in(RAM_DISK)
        .or_else(|_| TempDir::new())
        .unwrap()
}

pub fn ensure(holds: bool, why: impl FnOnce() -> String) -> Checked {
    if holds { Ok(()) } else { Err(why()) }
}

/// What `told` does to the queue of `view`, the fold so far, that no host may do. A
/// prompt is queued until its message is told, the run that names it ends or it drops,
/// and the agent never lets go of one it has.
pub fn queue_fault(view: &SessionView, told: &Sequenced) -> Option<&'static str> {
    if told.origin.is_some() {
        return None;
    }
    let open = view.root.runs.last().filter(|run| run.ended.is_none());
    let runs = |item: &QueueItemId| open.is_some_and(|open| open.cause.items().contains(item));
    let is_queued = |item: &QueueItemId| view.queue.iter().any(|queued| queued.id == *item);
    match &told.event {
        SessionEvent::Queue { items } => {
            let mut known = view.queue.iter();
            let mut waiting = items.iter().skip_while(|queued| runs(&queued.id));
            if known.any(|known| items.iter().all(|queued| queued.id != known.id)) {
                Some(LEFT_UNSAID)
            } else {
                waiting
                    .any(|queued| runs(&queued.id))
                    .then_some(RUNS_BEHIND)
            }
        }
        SessionEvent::RunStarted {
            cause: RunCause::Prompt { items },
            ..
        } => (!items.iter().all(is_queued)).then_some(STARTED_UNQUEUED),
        SessionEvent::Steered {
            item: Some(item), ..
        } => match runs(item) {
            true => Some(JOINED_TWICE),
            false => (!is_queued(item)).then_some(JOINED_UNQUEUED),
        },
        SessionEvent::ItemDropped { item, .. } => runs(item).then_some(DROPPED_IN_A_RUN),
        _ => None,
    }
}

pub fn settles(message: &Message) -> Option<&String> {
    Some(&message.settles()?.task)
}

pub fn outline(messages: &[Message]) -> Vec<String> {
    let said = messages.iter().map(|message| {
        let calls = tool_use_ids(message).join(" ");
        let text = message.first_text_content().unwrap_or_default();
        format!("{:?} {text}{calls}", message.role)
    });
    said.collect()
}

pub fn end_work(nth: u8) -> bool {
    WORKING.with_borrow_mut(|working| {
        working.retain(|done| !done.is_closed());
        let Some(at) = pick(nth, working.len()) else {
            return false;
        };
        working.remove(at).send(()).is_ok()
    })
}

pub fn log_in(state: &Path, id: MakiId) -> PathBuf {
    state.join(SESSIONS_DIR).join(format!("{id}.jsonl"))
}

/// What a disk holds as the power goes. A temp file or a folder in its place may
/// come and go meanwhile.
pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).into_iter().flatten().flatten() {
        let (path, copy) = (entry.path(), to.join(entry.file_name()));
        if path.is_dir() {
            if path.extension().is_none() {
                copy_dir(&path, &copy);
            }
        } else {
            let _ = fs::copy(&path, &copy);
        }
    }
}

/// Cuts the log inside its last append, unless that was `flushed`. Returns
/// whether the log ends in the middle of one, which it also does when the copy
/// came as it was written.
pub fn tear(log: &Path, flushed: &[u8], cut: Option<u16>) -> bool {
    let Ok(bytes) = fs::read(log) else {
        return false;
    };
    let ends_of_writes: Vec<usize> = lines(&bytes)
        .filter(|line| bytes[line.clone()].starts_with(br#"{"t":"meta""#))
        .map(|line| line.end)
        .collect();
    let was_torn = ends_of_writes.last() != Some(&bytes.len());
    let least = if bytes.starts_with(flushed) {
        flushed.len()
    } else {
        0
    };
    let before_last = ends_of_writes.iter().rev().nth(1).copied();
    match (cut, before_last) {
        (Some(cut), Some(start)) if !was_torn && start >= least => {
            let at = start + usize::from(cut) % (bytes.len() - start);
            fs::write(log, &bytes[..at]).unwrap();
            at != start
        }
        _ => was_torn,
    }
}

/// Each whole line with its end.
fn lines(bytes: &[u8]) -> impl Iterator<Item = Range<usize>> {
    let mut start = 0;
    iter::from_fn(move || {
        let end = start + bytes[start..].iter().position(|&byte| byte == b'\n')? + 1;
        Some(mem::replace(&mut start, end)..end)
    })
}

/// Every receipt is answered there, once, or still owed.
pub fn check_receipts(loaded: &StoredSession) -> Checked {
    let owed = &loaded.meta.pending_background;
    let mut answered = HashSet::new();
    for id in loaded.messages().iter().filter_map(settles) {
        ensure(answered.insert(id), || format!("{id} is answered twice"))?;
        ensure(!owed.contains(id), || {
            format!("{id} is answered and still owed")
        })?;
    }
    let mut receipts = loaded.messages().iter().flat_map(|m| &m.receipts);
    let forgotten = receipts.find(|id| !answered.contains(id) && !owed.contains(id));
    ensure(forgotten.is_none(), || {
        format!("nobody will answer {forgotten:?}")
    })
}

/// A folder where each rewrite of `log` puts its temp file, so they all fail.
/// `false` if something is there already.
pub fn block(log: &Path) -> bool {
    fs::create_dir(blocker(log)).is_ok()
}

pub fn unblock(log: &Path) {
    fs::remove_dir(blocker(log)).unwrap();
}

fn blocker(log: &Path) -> PathBuf {
    log.with_extension("jsonl.tmp")
}
