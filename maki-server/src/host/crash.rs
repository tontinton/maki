//! Random sessions on a real host, and a crash at a random moment. The host, the
//! agent and the writer are the real ones. Only the model's replies and the work
//! of its calls are scripted, and only [`Step`]s move them, on one thread under a
//! paused clock. The writer's own thread runs free, as a disk does.
//!
//! A crash copies the state directory as it is, sometimes cut inside the last
//! append, and goes on with a new host on the copy. Then this must hold:
//! - The file loads. It is there if it ever was, unless a rewind emptied it.
//! - The listing `--continue` and the picker use has it, by its title and its
//!   folder, at a time no older than the last flush.
//! - Its transcript is one the session really had, no older than the last
//!   flush. So every prompt is there once and in order.
//! - Its spend by model is one the session really had, no older than that, and
//!   adds up to its bill.
//! - Every output, subagent transcript and title is what the host told.
//! - The title, the folder, the plan file, the model and the mode a client set are
//!   ones the session had at one time, no older than the last flush, and so is the
//!   draft. None of them waits for a run.
//! - None of that is missing that was flushed, unless a compaction or a rewind
//!   since then left nothing that reaches it: no call of the transcript, no work
//!   still going on, and for a rewind no task beside the chat. A nested task is
//!   reached through the call it ran under. Then the archive has it, and each
//!   message that is gone too.
//! - What was told longer ago than the gap between two writes, all of a run that
//!   ended before now, and the chat up to a prompt that landed, counts as flushed,
//!   on a disk that works. The paused clock stands still while the writer is at a
//!   file, so a write takes no time and one that began before now is done.
//! - A compaction may keep the newest messages as they were. What hangs off the
//!   calls in them is reached like that of any other.
//! - Every receipt is answered there, once, or still owed. Nobody answers a call
//!   a rewind cut, and one to nothing cuts them all, also those of a summary.
//! - A prompt is in the transcript or in the queue, once. What waits as a session ends
//!   is in its draft at the next open, and does not run. One that a plugin dropped is
//!   in neither, also while its run goes on and the clients still see it queued.
//! - No prompt leaves the queue but by its message, the end of its run or a drop, see
//!   [`queue_fault`].
//! - Who opens it is told each call of the transcript with the output the file has,
//!   and each subagent with its chat, all of them over.
//!
//! Half the sessions wake. There a run nobody sent starts only for a result that
//! came in this process, that nothing cut and nobody stopped, and that no run told
//! yet. None starts while the client holds them. One that is held or on its way as
//! a session rests or closes is told or owed.
//!
//! What a session closed in peace leaves is all its host told and what it spent
//! untold, and nothing of what a rewind cut or left unreached, or of a deleted
//! task. One that is only opened and closed keeps its file, byte by byte. A
//! reload hands the session over in memory, or leaves it with the writer of the
//! process, and what its disk never got of it is in the file once somebody opened
//! and closed it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::future::ready;
use std::iter;
use std::mem;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::{FutureExt, StreamExt};
use maki_agent::SessionMailbox;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::session::{Resumed, StoredSession, tool_use_ids};
use maki_agent::tools::{ToolRegistry, ToolSource};
use maki_config::ModelPolicy;
use maki_protocol::{
    ApiError, AskKinds, BackgroundMode, CancelTarget, ClientInfo, ClientKind, Command, CommandAck,
    CommandKey, CommittedMessage, ConfigChange, Cursor, CursorSide, DraftWriters, ExcludedTools,
    Mode, OpenSession, Policy, PromptInput, QuestionMode, QueuedWork, RunCause, Sequenced,
    SessionApi, SessionEvent, SessionId, SessionView, StartConfig, SteerKind, Subagent,
    SubscribeRequest, Subscriber, Subscription, ThreadView, ToolCallId, ToolStatus,
};
use maki_providers::provider::{BoxFuture as ProviderFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ModelPricing, ProviderEvent,
    RequestOptions, Role, StopReason, StreamResponse, Timeouts, TokenUsage,
};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::plans::new_plan_path;
use maki_storage::sessions::{
    ARCHIVE_DIR, SESSIONS_DIR, StoredMode, StoredTokenUsage, StoredWriters,
};
use proptest::bool::weighted;
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::{Just, Strategy, any, prop_oneof};
use serde_json::Value;
use tempfile::TempDir;
use test_case::test_case;
use tokio::runtime::Builder;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::yield_now;
use tokio::time::{Instant, sleep};

use self::Step::{
    Answer, AskCompact, BlockDisk, Cancel, Cd, Censors, Compact, Crash, Draft, EndWork, Forget,
    HandOver, Hold, Look, Plan, PlanFile, Prompt, Reload, Remove, Restart, Rewind, Save, Steer,
    Stop, Switch, Title, Turns, UnblockDisk, Wait,
};
use super::{
    HostParams, Launch, LocalHost, Request, SessionFactory, SetupRequest, mint, request,
    session_ref,
};
use crate::persist::{GAP, Recorder, StorageWriter, Taken, hold_queued_prompts};
use crate::testing::sessions::{
    self, Censor, Checked, Held, Hunt, Kind, SESSION, WORK, Work, bill, bill_untold, call,
    check_receipts, copy_dir, end_work, ensure, is_working, log_in, next_name, outline, pick,
    queue_fault, settles, state_dir, state_of, stop_work, tear, trace, traced,
};
use crate::testing::{ScriptedProvider, ScriptedStack};

/// How many random sessions a run tries, and from which seed, see [`Hunt`].
const CASES_VAR: &str = "MAKI_CRASH_CASES";
const SEED_VAR: &str = "MAKI_CRASH_SEED";
/// Set to print each step and what the host tells. A failure prints the last of
/// it anyway.
const TRACE_VAR: &str = "MAKI_CRASH_TRACE";
const CASES: u32 = 150;
const SEED: u64 = 7;
const MAX_STEPS: usize = 40;
const MAX_SHRINKS: u32 = 3_000;

const PICKS: Range<u8> = 0..6;
const TASK_TURNS: Range<u8> = 1..40;
/// The tokens a compaction keeps as they are. A message has one or a few.
const TAILS: Range<u32> = 1..24;
const SOME_TAILS: [u32; 3] = [0, 3, 12];
/// Within a frame or two, and around the gap a host leaves between writes.
const SHORT_WAIT_MS: Range<u16> = 0..40;
const LONG_WAIT_MS: Range<u16> = 0..400;
/// What a timer can be late.
const A_TICK: Duration = Duration::from_millis(2);
/// Longer than any gap between two writes.
const A_WHILE: Duration = Duration::from_secs(5);
const MAX_ROUNDS: usize = 200;

const REFUSED: &str = "the model refused";
const TITLE: &str = "title-";
const PLANNED: &str = "1. split the parser";
/// USD per million tokens: a token costs 1/1024, so no sum of bills is rounded.
const PRICE: f64 = 976.5625;
const UNWRITTEN: &str = "a session with an answer has no file";

/// Whose host it is. The one of a TUI stores a session from its first message on, and through
/// the writer of its process. The one of a script does from the first answer on, and through its
/// own.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Whose {
    Tui,
    Script,
}

/// What the model says next.
#[derive(Clone, Debug, PartialEq)]
enum Reply {
    Text,
    /// A piece of text, and the model goes on.
    Piece,
    Calls(Vec<Kind>),
    Refuse,
}

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Prompt,
    Steer,
    Compact,
    Cancel,
    Remove(u8),
    Rewind(u8),
    Switch(u8),
    /// Plan mode on or off.
    Plan(bool),
    /// A keystroke, or the draft cleared.
    Draft(bool),
    Title,
    /// Only a session of a TUI moves to another folder.
    Cd(u8),
    /// Plans in a new file, was shown the plan, or implemented it.
    PlanFile(u8),
    /// Deletes a task, one of an earlier process too.
    Forget(u8),
    Answer(Reply),
    EndWork(u8),
    /// The user stops a call in the background.
    Stop(u8),
    /// The client holds wakes, or no longer does.
    Hold(bool),
    /// A plugin asks for a compaction.
    AskCompact,
    /// A plugin drops the next prompt a run takes.
    Censors,
    /// So many tasks get a turn.
    Turns(u8),
    Wait(u16),
    /// Every write lands, so a crash after it loses nothing from before it.
    Save,
    /// Every rewrite of the file fails.
    BlockDisk,
    UnblockDisk,
    /// The session closes and opens again.
    Restart,
    /// The session closes, and somebody opens it, only looks, and closes it.
    Look,
    /// A reload takes the session back, whatever the disk did, and opens it from
    /// memory. Somebody only looks at it then, and closes it.
    Reload,
    /// A reload of a process whose hosts share a writer. The next one opens the session by
    /// its id, whatever the disk did. A host with a writer of its own only restarts.
    HandOver,
    /// The process dies, with the last append cut there if it was not on disk.
    Crash(Option<u16>),
}

/// A model that answers a request once a step says what.
#[derive(Clone, Default)]
struct Script(Arc<Said>);

#[derive(Default)]
struct Said {
    replies: Mutex<VecDeque<Reply>>,
    more: Notify,
}

impl Script {
    fn say(&self, reply: Reply) {
        let mut replies = self
            .0
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        replies.push_back(reply);
        self.0.more.notify_one();
    }

    async fn next(&self) -> Reply {
        loop {
            let reply = {
                let mut replies = self
                    .0
                    .replies
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                replies.pop_front()
            };
            match reply {
                Some(reply) => return reply,
                None => self.0.more.notified().await,
            }
        }
    }
}

impl Provider for Script {
    fn stream_message<'a>(
        &'a self,
        _model: &'a Model,
        _messages: &'a [Message],
        _system: &'a str,
        _tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        _opts: RequestOptions,
        _session_id: Option<&'a SessionRef>,
    ) -> ProviderFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            loop {
                let (content, stop_reason) = match self.next().await {
                    Reply::Piece => {
                        let text = format!("w{} ", next_name());
                        let _ = event_tx.send(ProviderEvent::TextDelta { text });
                        continue;
                    }
                    Reply::Refuse => {
                        return Err(AgentError::Config {
                            message: REFUSED.into(),
                        });
                    }
                    Reply::Text => {
                        let text = format!("r{}", next_name());
                        (vec![ContentBlock::Text { text }], StopReason::EndTurn)
                    }
                    Reply::Calls(kinds) => {
                        let calls = kinds
                            .into_iter()
                            .map(|kind| call(format!("c{}", next_name()), kind));
                        (calls.collect(), StopReason::ToolUse)
                    }
                };
                return Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content,
                        ..Message::default()
                    },
                    usage: bill(),
                    stop_reason: Some(stop_reason),
                    ..StreamResponse::default()
                });
            }
        })
    }

    fn list_models(&self) -> ProviderFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(ready(Ok(Vec::new())))
    }
}

impl Connector for Script {
    fn connect<'a>(
        &'a self,
        _model: &'a mut Model,
        _timeouts: Timeouts,
    ) -> ProviderFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
        Box::pin(ready(Ok(Arc::new(self.clone()) as Arc<dyn Provider>)))
    }
}

type Spent = HashMap<String, StoredTokenUsage>;

/// A subagent as far as it was told.
#[derive(Default)]
struct Told {
    /// The call it ran under, if that is not its own.
    under: Option<String>,
    has_ended: bool,
    /// A file cut short can hold its transcript without the record that lists it,
    /// and then nobody can open it.
    is_stray: bool,
    /// The calls it made. Once it ended only its transcript names them.
    calls: HashSet<String>,
}

impl Told {
    fn owner<'a>(&'a self, id: &'a String) -> &'a String {
        self.under.as_ref().unwrap_or(id)
    }
}

/// What a client set.
#[derive(Clone, Debug, PartialEq)]
struct Settings {
    /// `None` for one the first prompt gave.
    title: Option<String>,
    cwd: String,
    draft: Option<String>,
    writers: Option<StoredWriters>,
    plan: Option<String>,
    shown: bool,
    model: String,
    is_planning: bool,
}

impl Settings {
    fn new(cwd: &Path) -> Self {
        Self {
            title: None,
            cwd: cwd.to_string_lossy().into_owned(),
            draft: None,
            writers: None,
            plan: None,
            shown: false,
            model: ScriptedProvider::model().spec(),
            is_planning: false,
        }
    }

    fn of(stored: &StoredSession) -> Self {
        let meta = &stored.meta;
        Self {
            title: Some(stored.title.clone()).filter(|title| is_set_title(title)),
            cwd: stored.cwd.clone(),
            draft: meta.input_draft.clone(),
            writers: meta.input_draft_writers,
            plan: meta.plan_path.clone(),
            shown: meta.plan_written,
            model: stored.model.clone(),
            is_planning: meta.mode == Some(StoredMode::Plan),
        }
    }

    /// These as `view` changed them. The file keeps apart what the host put into one box.
    fn told(self, view: &SessionView, boxed: Option<&(String, Self)>) -> Self {
        let title = view.title.clone().filter(|title| is_set_title(title));
        let cwd = view.cwd.as_ref();
        let cwd = cwd.map(|cwd| cwd.to_string_lossy().into_owned());
        let plan = view.plan_file.as_ref();
        let config = view.config.as_ref();
        let settings = Self {
            title: title.or(self.title),
            cwd: cwd.unwrap_or(self.cwd),
            plan: plan.map(|plan| plan.path.to_string_lossy().into_owned()),
            shown: plan.is_some_and(|plan| plan.shown),
            model: config.map_or(self.model, |config| config.model.clone()),
            is_planning: config.is_some_and(|config| matches!(config.mode, Mode::Plan { .. })),
            ..self
        };
        if let Some((_, opened)) = boxed.filter(|(text, _)| *text == view.draft) {
            return Self {
                draft: opened.draft.clone(),
                writers: opened.writers,
                ..settings
            };
        }
        Self {
            draft: Some(view.draft.clone()).filter(|draft| !draft.is_empty()),
            writers: view.draft_writers.as_ref().map(|writers| match writers {
                DraftWriters::Agent => StoredWriters::Agent,
                _ => StoredWriters::Unknown,
            }),
            ..settings
        }
    }
}

/// Everything the session was, as its host told it, oldest first.
#[derive(Default)]
struct Past {
    transcripts: Vec<Vec<Message>>,
    /// The transcript a reopened session was told with, which a restore may have
    /// repaired. The file is left as it was until something happens.
    opened: usize,
    spent: Vec<Spent>,
    settings: Vec<Settings>,
    /// The box as the host opened it with what waited, and what the file had then.
    boxed: Option<(String, Settings)>,
    /// What each call answered, as first told. A moved one keeps its receipt.
    outputs: HashMap<String, String>,
    /// Whose outputs were told since the open, oldest first. Not of a call a
    /// rewind had cut by then.
    answered: Vec<String>,
    /// The calls and the subagents told before the last rewind to nothing, which
    /// took the file and its archive, and those of a deleted task.
    forgotten: HashSet<String>,
    /// The tasks somebody deleted.
    deleted: HashSet<String>,
    /// The calls that went to the background.
    moved: HashSet<String>,
    marks: Vec<Mark>,
    /// When each rewind was asked for that did not cut yet.
    rewinds: VecDeque<Instant>,
    /// The calls a rewind cut. One to nothing cuts every call of the chat.
    cut: HashSet<String>,
    /// The calls the last process moved and left without an answer.
    owed: Vec<String>,
    /// Every subagent by its call or its session.
    tasks: HashMap<String, Told>,
    /// Those of a process before, which a client only hears of as they ended.
    earlier: HashSet<String>,
    /// What nothing reached at some compaction or rewind since the open, so the
    /// file may be without it.
    unreached: HashSet<String>,
    /// What a rewind left unreached, so the file must be without it.
    swept: HashSet<String>,
    dropped: HashSet<String>,
    /// The results that may still start a run.
    waking: HashSet<String>,
    /// Those that were in as a client stopped all, heard of or not, and then none has to.
    stopped: HashSet<String>,
    /// The results some run told, unless a rewind cut them since.
    told: HashSet<String>,
}

/// How much was told by some moment, and from when on a crash may not take it.
struct Mark {
    due: Instant,
    transcript: usize,
    spent: usize,
    settings: usize,
    answered: usize,
}

/// What a crash can no longer take.
#[derive(Clone, Default)]
struct Floor {
    transcript: usize,
    /// Each transcript that was the newest one the disk had to have.
    flushed: Vec<usize>,
    spent: usize,
    settings: usize,
    session: Option<Arc<StoredSession>>,
    /// How many outputs were told by then.
    answered: usize,
    /// It was told so long ago that a file must have it.
    is_due: bool,
    /// The file as it was then.
    log: Vec<u8>,
    /// The prompts the host had by then.
    prompts: Vec<String>,
}

struct World {
    whose: Whose,
    wakes: bool,
    holding: Option<Holding>,
    /// What the host told and must not have.
    wrong: Option<String>,
    tail: u32,
    script: Script,
    censor: Censor,
    host: LocalHost,
    state: TempDir,
    session: SessionId,
    subscription: Subscription,
    view: SessionView,
    past: Past,
    floor: Floor,
    prompts: Vec<String>,
    blocked: bool,
    /// The disk failed since the last save, so what it is owed waits longer.
    was_blocked: bool,
    /// The file as a crash tore it, until something is written over it.
    torn: Option<Vec<u8>>,
    /// The directories of the hosts that died, whose writers may still run.
    graves: Vec<TempDir>,
}

/// Since the client holds wakes. The host may have handed a run to the agent just
/// before, unless another one was open.
struct Holding {
    may_start: bool,
}

impl Past {
    /// All that a prune to `kept` reaches, which has `at_work` beside it, and
    /// notes the rest. A `cut` also spares the tasks nobody knows a call of.
    fn prune(&mut self, kept: &[String], at_work: Vec<String>, held: Option<&[String]>) {
        let is_cut = |id: &String| self.cut.contains(id);
        let mut reached: HashSet<&String> = kept.iter().chain(&at_work).collect();
        let running =
            |id: &String, task: &Told| !task.has_ended && !is_cut(id) && !is_cut(task.owner(id));
        for (id, task) in &self.tasks {
            if running(id, task) {
                reached.extend([id, task.owner(id)]);
            }
        }
        if let Some(held) = held {
            let made = self.tasks.values().flat_map(|task| &task.calls);
            let named: HashSet<&String> = held.iter().chain(made).chain(&self.cut).collect();
            let unnamed = self.tasks.iter();
            let unnamed = unnamed.filter(|(_, task)| !task.is_stray);
            let unnamed = unnamed.filter(|(id, task)| !named.contains(task.owner(id)));
            reached.extend(unnamed.map(|(id, _)| id));
        }
        let mut before = 0;
        while reached.len() > before {
            before = reached.len();
            for (id, task) in &self.tasks {
                if reached.contains(id) || reached.contains(task.owner(id)) {
                    reached.insert(id);
                    reached.extend(&task.calls);
                }
            }
        }
        let tasks = self.tasks.iter();
        let tasks = tasks.flat_map(|(id, task)| iter::once(id).chain(&task.calls));
        let lost = self.outputs.keys().chain(tasks);
        let lost: Vec<String> = lost.filter(|id| !reached.contains(id)).cloned().collect();
        self.tasks.retain(|id, _| !lost.contains(id));
        if held.is_some() {
            // One that ended just before a compaction may have outlived that, and
            // then no call is known of it.
            let known = lost.iter().filter(|id| !self.unreached.contains(*id));
            self.swept.extend(known.cloned());
        }
        self.unreached.extend(lost);
    }

    /// Whether a rewind cut the call the subagent runs under.
    fn is_cut(&self, subagent: &Subagent) -> bool {
        let opened_by = &subagent.origin.parent_tool_call;
        let mut owners = subagent.parent_call.iter().chain([opened_by]);
        owners.any(|call| self.cut.contains(&call.0))
    }

    fn newest_stored(&self) -> usize {
        match self.transcripts.len() - 1 {
            newest if newest == self.opened => 0,
            newest => newest,
        }
    }

    fn mark(&mut self, wait: Duration) {
        self.marks.push(Mark {
            due: Instant::now() + wait,
            transcript: self.newest_stored(),
            spent: self.spent.len() - 1,
            settings: self.settings.len() - 1,
            answered: self.answered.len(),
        });
    }

    /// A prompt that landed goes out at once. Of the rest nobody promises that.
    fn mark_prompt(&mut self) {
        self.marks.push(Mark {
            due: Instant::now(),
            transcript: self.newest_stored(),
            spent: 0,
            settings: 0,
            answered: 0,
        });
    }

    /// Nothing of the task may be in the file any more, while an older archive
    /// may have it. The call that opened it stays, with its output.
    fn delete(&mut self, id: &str) {
        let task = self.tasks.remove(id).unwrap_or_default();
        self.swept.extend(task.calls.iter().cloned());
        self.deleted.insert(id.to_owned());
        for gone in [&mut self.unreached, &mut self.forgotten] {
            gone.extend(task.calls.iter().cloned());
        }
    }
}

fn policy(wakes: bool) -> Policy {
    Policy {
        background: match wakes {
            true => BackgroundMode::Wake,
            false => BackgroundMode::Detached,
        },
        questions: QuestionMode::Excluded,
        tools: ExcludedTools::default(),
    }
}

/// Goes on with the model a session was stored on, as a frontend does. Another
/// one would have the host look up the price of the first online.
struct Stack {
    scripted: ScriptedStack,
    tail: u32,
}

#[async_trait]
impl SessionFactory for Stack {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
        let stored = request.resumed.session.as_ref();
        let id = stored.and_then(|stored| Some(stored.model.split_once('/')?.1.to_owned()));
        let mut setup = self.scripted.setup(request).await?;
        setup.model = model(id.unwrap_or(setup.model.id));
        setup.config.compaction_keep_recent = self.tail;
        Ok(setup)
    }

    fn model_policy(&self) -> Arc<ModelPolicy> {
        self.scripted.model_policy()
    }

    fn connector(&self) -> Option<Arc<dyn Connector>> {
        self.scripted.connector()
    }
}

/// With a price, or the next open would look it up online for each row a cut turn
/// left without one.
fn model(id: String) -> Model {
    Model {
        id,
        pricing: ModelPricing {
            input: PRICE,
            ..ModelPricing::default()
        },
        ..ScriptedProvider::model()
    }
}

fn host_on(
    state: &TempDir,
    script: &Script,
    censor: &Censor,
    whose: Whose,
    tail: u32,
) -> LocalHost {
    let of_process = || Arc::new(StorageWriter::new(storage(state), unbounded_channel().0));
    let writer = (whose == Whose::Tui).then(of_process);
    host_through(writer, state, script, censor, tail)
}

/// Of a TUI if its process has a `writer`.
fn host_through(
    writer: Option<Arc<StorageWriter>>,
    state: &TempDir,
    script: &Script,
    censor: &Censor,
    tail: u32,
) -> LocalHost {
    let registry = ToolRegistry::new();
    registry.set_agent_hook(censor.clone());
    let source = ToolSource {
        plugin: Arc::from(WORK),
    };
    registry.register(Arc::new(Work), source).unwrap();
    let stack = Stack {
        scripted: ScriptedStack::with_registry(script.clone(), Arc::new(registry)),
        tail,
    };
    LocalHost::new(HostParams {
        is_tui: writer.is_some(),
        writer,
        ..HostParams::new(Arc::new(stack), storage(state))
    })
}

fn storage(state: &TempDir) -> StateDir {
    StateDir::from_path(state.path().to_path_buf())
}

/// The prompts of `messages`, a steered one unwrapped.
fn prompts_in(messages: &[Message]) -> Vec<String> {
    let texts = messages.iter().filter_map(Message::user_text);
    texts
        .flat_map(str::split_whitespace)
        .filter(|word| is_prompt(word))
        .map(str::to_owned)
        .collect()
}

fn is_prompt(word: &str) -> bool {
    word.strip_prefix('p')
        .is_some_and(|nth| !nth.is_empty() && nth.bytes().all(|byte| byte.is_ascii_digit()))
}

fn total(spent: &Spent) -> u64 {
    spent.values().map(|usage| usage.input).sum()
}

impl World {
    async fn new(whose: Whose, wakes: bool, tail: u32) -> Self {
        let state = state_dir();
        let script = Script::default();
        let censor = Censor::default();
        let host = host_on(&state, &script, &censor, whose, tail);
        let open = OpenSession::New {
            id: None,
            cwd: state.path().to_path_buf(),
            policy: policy(wakes),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let subscription = subscribe(&host, &session).await;
        let settings = Settings::new(state.path());
        let mut world = Self {
            whose,
            wakes,
            holding: None,
            wrong: None,
            tail,
            script,
            censor,
            host,
            state,
            session,
            subscription,
            view: SessionView::default(),
            past: Past::default(),
            floor: Floor::default(),
            prompts: Vec::new(),
            blocked: false,
            was_blocked: false,
            torn: None,
            graves: Vec::new(),
        };
        world.past.transcripts.push(Vec::new());
        world.past.spent.push(Spent::new());
        world.past.settings.push(settings);
        world.look();
        world
    }

    fn id(&self) -> MakiId {
        session_ref(&self.session).unwrap().id()
    }

    fn log(&self) -> PathBuf {
        log_in(self.state.path(), self.id())
    }

    /// Reads what the host told by now.
    fn look(&mut self) {
        while let Some(Some(told)) = self.subscription.events.next().now_or_never() {
            self.hear(&told);
        }
    }

    fn hear(&mut self, told: &Sequenced) {
        trace(format!("  {:?}", told.event));
        let fault = queue_fault(&self.view, told).map(str::to_owned);
        self.wrong = self.wrong.take().or(fault);
        let root = told.origin.is_none();
        self.note_task(told);
        if root {
            self.note_wakes(told);
        }
        match &told.event {
            SessionEvent::HistoryReset { keep_through, .. } if root => {
                self.note_reset(keep_through.as_ref().map(|id| id.0.as_str()), &told.event);
            }
            SessionEvent::ToolCall { call } => {
                if call.moved_at.is_some() {
                    self.past.moved.insert(call.id.0.clone());
                }
                if let Some(output) = &call.output {
                    let id = &call.id.0;
                    let by = told.origin.as_ref();
                    let by = by.and_then(|by| self.view.subagents.get(&by.child));
                    let is_cut =
                        self.past.cut.contains(id) || by.is_some_and(|by| self.past.is_cut(by));
                    let told = self.past.outputs.entry(id.clone());
                    told.or_insert_with(|| output.as_text());
                    if !is_cut && !self.past.answered.contains(id) {
                        self.past.answered.push(id.clone());
                    }
                }
            }
            SessionEvent::Usage { model, turn, .. } if turn.usage.input > 0 => {
                let mut spent = self.past.spent.last().cloned().unwrap_or_default();
                let billed = TokenUsage {
                    input: turn.usage.input,
                    output: turn.usage.output,
                    ..TokenUsage::default()
                };
                *spent.entry(model.clone()).or_default() += billed.billed(turn.cost);
                self.past.spent.push(spent);
            }
            SessionEvent::ItemDropped { item, .. } => {
                let queued = self.view.queue.iter().find(|queued| queued.id == *item);
                if let Some(text) = queued.and_then(|queued| queued_text(&queued.work)) {
                    self.past.dropped.insert(text);
                }
            }
            SessionEvent::Steered {
                kind: SteerKind::MessageDropped,
                text,
                ..
            } if root => self.censor.is_heeded(text),
            SessionEvent::TaskForgotten { call, .. } => self.past.delete(&call.0),
            _ => {}
        }
        self.view.apply(told);
        let changes = matches!(
            told.event,
            SessionEvent::HistoryReset { .. } | SessionEvent::MessageCommitted(_)
        );
        let settings = self.past.settings.last().unwrap();
        let boxed = self.past.boxed.as_ref();
        let told_now = settings.clone().told(&self.view, boxed);
        if *settings != told_now {
            self.past.settings.push(told_now);
        }
        if root && changes {
            let transcript = self.view.root.transcript.iter();
            let transcript: Vec<Message> = transcript
                .map(|committed| Message::clone(&committed.message))
                .collect();
            self.past.transcripts.push(transcript);
        }
        let has_ended = root && matches!(told.event, SessionEvent::RunEnded { .. });
        self.past.mark(match has_ended {
            true => Duration::ZERO,
            false => GAP + A_TICK,
        });
        if let SessionEvent::MessageCommitted(told) = &told.event
            && root
            && !prompts_in(slice::from_ref(&*told.message)).is_empty()
        {
            self.past.mark_prompt();
        }
    }

    fn note_wakes(&mut self, told: &Sequenced) {
        let past = &mut self.past;
        let mut wrong = None;
        match &told.event {
            SessionEvent::ToolCall { call } => {
                let id = &call.id.0;
                let has_ended = call.ended_at.is_some() && call.status == ToolStatus::Done;
                if has_ended && !past.cut.contains(id) && !past.told.contains(id) {
                    past.waking.insert(id.clone());
                }
            }
            SessionEvent::MessageCommitted(committed) => {
                if let Some(id) = settles(&committed.message) {
                    past.waking.remove(id);
                    if !past.told.insert(id.clone()) {
                        wrong = Some(format!("{id} was told twice"));
                    }
                }
            }
            SessionEvent::RunStarted { cause, .. } => {
                let is_wake = *cause == RunCause::Wake;
                if is_wake && (!self.wakes || past.waking.is_empty()) {
                    wrong = Some("a run was woken for nothing".into());
                }
                let holding = self.holding.as_mut().filter(|_| self.wakes);
                let may_start = holding.is_none_or(|holding| mem::take(&mut holding.may_start));
                if told.by.is_none() && !may_start {
                    wrong = Some(format!("{cause:?} started under a hold"));
                }
            }
            _ => {}
        }
        self.wrong = self.wrong.take().or(wrong);
    }

    fn note_task(&mut self, told: &Sequenced) {
        match (&told.event, &told.origin) {
            (
                SessionEvent::Subagent {
                    origin,
                    parent_call,
                    ended,
                    ..
                },
                _,
            ) => {
                let id = &origin.parent_tool_call.0;
                let task = self.past.tasks.entry(id.clone()).or_default();
                task.under = parent_call.as_ref().map(|call| call.0.clone());
                task.has_ended = ended.is_some();
                if task.has_ended {
                    let calls = |said: &Vec<Message>| said.iter().flat_map(tool_use_ids).collect();
                    let handed = sessions::handed(id).as_ref().map(calls);
                    task.calls = handed.unwrap_or_default();
                }
            }
            (SessionEvent::ToolCall { call }, Some(origin)) => {
                let id = &origin.parent_tool_call.0;
                let task = self.past.tasks.entry(id.clone()).or_default();
                task.calls.insert(call.id.0.clone());
            }
            _ => {}
        }
    }

    fn note_reset(&mut self, keep_through: Option<&str>, event: &SessionEvent) {
        let SessionEvent::HistoryReset { messages, .. } = event else {
            return;
        };
        let calls = |told: &[CommittedMessage]| -> Vec<String> {
            let messages = told.iter().map(|committed| &*committed.message);
            messages.flat_map(tool_use_ids).collect()
        };
        let transcript = &self.view.root.transcript;
        let at_work = self.view.root.calls.values().map(|state| &state.call);
        let at_work = at_work.filter(|call| {
            call.backgrounded || matches!(call.status, ToolStatus::Pending | ToolStatus::Running)
        });
        let mut at_work: Vec<String> = at_work.map(|call| call.id.0.clone()).collect();
        if !messages.is_empty() {
            at_work.retain(|id| !self.past.cut.contains(id));
            self.past.prune(&calls(messages), at_work, None);
            return;
        }
        let kept = keep_through
            .and_then(|id| transcript.iter().position(|kept| kept.id.0 == id))
            .map_or(0, |last| last + 1);
        let (kept, gone) = transcript.split_at(kept);
        if kept.is_empty() {
            let subagents = self.view.subagents.values();
            let subagents = subagents.map(|subagent| &subagent.origin.parent_tool_call.0);
            let told = subagents.chain(&self.past.answered).cloned();
            self.past.forgotten.extend(told);
            let mut flushed = Held::default();
            if let Some(session) = &self.floor.session {
                flushed.add(session);
            }
            for flushed in flushed.state() {
                self.past.forgotten.extend(flushed.drain());
            }
            // Nothing is left that knows of a call, whatever a summary took before.
            let past = &mut self.past;
            let named = past.transcripts.iter().flatten().flat_map(tool_use_ids);
            let told = self.view.root.calls.keys().map(|call| call.0.clone());
            past.cut
                .extend(named.chain(told).chain(past.owed.iter().cloned()));
            // Not even one an earlier process made, which only its tasks still name.
            let owners = past.tasks.values().filter_map(|task| task.under.clone());
            past.cut.extend(owners);
        }
        self.past.cut.extend(calls(gone));
        for id in gone.iter().filter_map(|gone| settles(&gone.message)) {
            self.past.told.remove(id);
        }
        let Past { waking, cut, .. } = &mut self.past;
        waking.retain(|id| !cut.contains(id));
        at_work.retain(|id| !self.past.cut.contains(id));
        self.past
            .prune(&calls(kept), at_work, Some(&calls(transcript)));
        // The session stood still since the rewind was asked for, and what came
        // meanwhile went with it.
        let asked = self.past.rewinds.pop_front().unwrap_or_else(Instant::now);
        self.past.marks.retain(|mark| mark.due < asked);
    }

    async fn send(&mut self, command: Command, model: Option<Model>) -> Option<CommandAck> {
        let hosted = self.host.live(&self.session)?;
        let by = self.subscription.id.clone();
        let path = hosted.plans.look_up(&command).await;
        let sent = request(&hosted.requests, &self.session, |reply| Request::Command {
            by,
            key: CommandKey(mint()),
            command,
            model: model.map(Box::new),
            path,
            is_frontends: false,
            reply,
        });
        let ack = sent.await.ok()?.ok();
        self.look();
        ack
    }

    async fn prompt(&mut self, steer: bool, text: String) {
        self.prompts.push(text.clone());
        let input = PromptInput {
            text,
            images: Vec::new(),
        };
        let command = match steer {
            true => Command::Steer { input },
            false => Command::Prompt { input },
        };
        self.send(command, None).await;
    }

    async fn configure(&mut self, change: ConfigChange, model: Option<Model>) {
        self.send(Command::Config { change }, model).await;
    }

    async fn take(&mut self, step: &Step) -> Checked {
        match step {
            Prompt => self.prompt(false, format!("p{}", next_name())).await,
            Steer => self.prompt(true, format!("p{}", next_name())).await,
            Compact => {
                self.send(Command::Compact { instructions: None }, None)
                    .await;
            }
            Cancel => {
                let target = CancelTarget::All;
                self.send(Command::Cancel { target }, None).await;
                self.look();
                let unheard = self.stopped_unheard();
                let Past {
                    waking, stopped, ..
                } = &mut self.past;
                stopped.extend(waking.iter().cloned());
                stopped.extend(unheard);
            }
            Remove(nth) => {
                if let Some(at) = pick(*nth, self.view.queue.len()) {
                    let item = self.view.queue[at].id.clone();
                    self.send(Command::QueueRemove { item }, None).await;
                }
            }
            Rewind(nth) => {
                if let Some(at) = pick(*nth, self.view.root.transcript.len()) {
                    let to = Cursor {
                        message: self.view.root.transcript[at].id.clone(),
                        side: CursorSide::Before,
                    };
                    self.past.rewinds.push_back(Instant::now());
                    if self.send(Command::Rewind { to }, None).await.is_none() {
                        self.past.rewinds.pop_back();
                    }
                }
            }
            Switch(nth) => {
                let model = model(format!("model-{nth}"));
                let change = ConfigChange::Model {
                    model: model.spec(),
                };
                self.configure(change, Some(model)).await;
            }
            Plan(on) => {
                let mode = match on {
                    true => Mode::Plan { path: None },
                    false => Mode::Build,
                };
                self.configure(ConfigChange::Mode { mode }, None).await;
            }
            Draft(is_typed) => {
                let nth = next_name();
                let text = is_typed.then(|| format!("d{nth}")).unwrap_or_default();
                let writers = [
                    None,
                    Some(DraftWriters::Agent),
                    Some(DraftWriters::Unvouched),
                ];
                let writers = writers[usize::try_from(nth).unwrap() % writers.len()].clone();
                self.send(Command::SetDraft { text, writers }, None).await;
            }
            Title => {
                let title = format!("{TITLE}{}", next_name());
                self.send(Command::SetTitle { title }, None).await;
            }
            Cd(nth) => {
                let cwd = self.state.path().join(format!("folder-{nth}"));
                fs::create_dir_all(&cwd).unwrap();
                self.send(Command::SetCwd { cwd }, None).await;
            }
            PlanFile(nth) => {
                let known = self.view.plan_file.as_ref().map(|plan| plan.path.clone());
                let path = match nth % 3 {
                    0 => Some(new_plan_path(&storage(&self.state)).unwrap()),
                    1 => known,
                    _ => None,
                };
                let shown = nth % 2 == 0;
                // The next process misses one that was shown and has no file.
                if let Some(path) = path.as_ref().filter(|_| shown) {
                    fs::write(path, PLANNED).unwrap();
                }
                self.send(Command::SetPlanFile { path, shown }, None).await;
            }
            Forget(nth) => {
                let mut tasks: Vec<&String> = self.past.tasks.keys().collect();
                tasks.sort_unstable();
                if let Some(at) = pick(*nth, tasks.len()) {
                    let call = ToolCallId(tasks[at].clone());
                    self.send(Command::TaskForget { call, part: None }, None)
                        .await;
                }
            }
            Answer(reply) => self.script.say(reply.clone()),
            EndWork(nth) => {
                end_work(*nth);
            }
            Stop(nth) => {
                if let Some(at) = pick(*nth, self.view.background.len()) {
                    let call = self.view.background[at].call.clone();
                    let target = CancelTarget::Tool { call };
                    self.send(Command::Cancel { target }, None).await;
                }
            }
            Hold(on) => self.hold(*on).await,
            AskCompact => {
                let _ = SessionMailbox::request_compact(self.id(), None);
            }
            Censors => self.censor.arm(),
            Turns(turns) => {
                for _ in 0..*turns {
                    yield_now().await;
                }
            }
            Wait(ms) => {
                sleep(Duration::from_millis((*ms).into())).await;
                self.look();
                // The clock moves once nothing else can, so what was handed over
                // before the hold has started.
                if let Some(holding) = self.holding.as_mut().filter(|_| *ms > 0) {
                    holding.may_start = false;
                }
            }
            Save => self.save().await?,
            BlockDisk => self.block(true),
            UnblockDisk => self.block(false),
            Restart => self.restart().await?,
            Look => self.peek().await?,
            Reload => self.reload().await?,
            HandOver => self.hand_over().await?,
            Crash(cut) => self.crash(*cut).await?,
        }
        self.look();
        self.wrong.take().map_or(Ok(()), Err)
    }

    /// The results a cancel of all has just stopped, also those whose end is still on its way
    /// to the clients. With a wake left in the mailbox one came behind the cancel, and its run
    /// tells them all.
    fn stopped_unheard(&self) -> Vec<String> {
        let Ok(mailbox) = SessionMailbox::open(self.id()) else {
            return Vec::new();
        };
        if mailbox.backlog().wake {
            return Vec::new();
        }
        let mut results = mailbox.unsettled();
        results.retain(|id| mailbox.queued_end(id).is_some());
        results
    }

    async fn hold(&mut self, on: bool) {
        self.send(Command::HoldWakes { on }, None).await;
        let may_start = !self.is_running();
        self.holding = match on {
            true => self.holding.take().or(Some(Holding { may_start })),
            false => None,
        };
    }

    fn is_running(&self) -> bool {
        let last = self.view.root.runs.last();
        last.is_some_and(|run| run.ended.is_none())
    }

    fn check_own(&self) -> Checked {
        let torn = self.torn.as_ref();
        let is_torn = torn.is_some_and(|torn| fs::read(self.log()).is_ok_and(|log| log == *torn));
        self.check(self.state.path(), is_torn)?;
        let answered = self.past.transcripts.last().unwrap();
        let mut answered = answered.iter().filter_map(settles);
        match answered.find(|id| self.past.cut.contains(*id)) {
            Some(id) => Err(format!("{id} was cut and answered")),
            None => Ok(()),
        }
    }

    fn block(&mut self, blocked: bool) {
        let log = self.log();
        if blocked && !self.blocked {
            self.blocked = sessions::block(&log);
            self.was_blocked |= self.blocked;
        } else if !blocked && self.blocked {
            sessions::unblock(&log);
            self.blocked = false;
        }
    }

    /// What the host told by now is on disk once every gap passed and the writer
    /// is done.
    async fn save(&mut self) -> Checked {
        self.look();
        let floor = Floor {
            transcript: self.past.newest_stored(),
            spent: self.past.spent.len() - 1,
            settings: self.past.settings.len() - 1,
            answered: self.past.answered.len(),
            is_due: true,
            prompts: self.prompts.clone(),
            ..Floor::default()
        };
        sleep(A_WHILE).await;
        self.host.writer().flush().await;
        self.look();
        if self.blocked {
            return Ok(());
        }
        self.was_blocked = false;
        let log = fs::read(self.log()).unwrap_or_default();
        let stored = StoredSession::read_only(self.id(), &storage(&self.state)).ok();
        self.floor = Floor {
            session: stored.map(Arc::new),
            log,
            ..floor
        };
        self.check_own()?;
        self.check_censored()?;
        self.check_plugins()
    }

    /// The next process would send it again.
    fn check_censored(&self) -> Checked {
        let censored = self.censor.dropped();
        let stored = self.floor.session.iter();
        let mut queued = stored.flat_map(|session| &session.meta.queued_messages);
        let back = queued.find(|text| censored.contains(*text));
        ensure(back.is_none(), || {
            format!("{back:?} waits, and a plugin dropped it")
        })
    }

    /// A task names its plugin once it left the turn, whether it still runs or
    /// not. A restore goes by that.
    fn check_plugins(&self) -> Checked {
        let stored = self.floor.session.iter();
        for kept in stored.flat_map(|session| session.subagents()) {
            let mut told = self.view.subagents.values();
            let id = &kept.tool_use_id;
            if !told.any(|told| told.origin.parent_tool_call.0 == *id)
                || self.past.earlier.contains(id)
            {
                continue;
            }
            let has_moved = self
                .past
                .moved
                .contains(kept.parent_call.as_ref().unwrap_or(id));
            let is_beside = kept.parent_call.is_none() && id.starts_with(SESSION);
            ensure(kept.plugin.is_some() == (has_moved || is_beside), || {
                format!("{kept:?} is off the turn: {has_moved} {is_beside}")
            })?;
        }
        Ok(())
    }

    /// Whether a session that says this has a file.
    fn is_born(&self, told: &[Message]) -> bool {
        match self.whose {
            Whose::Tui => !told.is_empty(),
            Whose::Script => told.iter().any(|m| m.role == Role::Assistant),
        }
    }

    /// Whatever the file at `state` holds is what the session once was, no older
    /// than the floor. A `torn` one lost the record its last messages came with.
    fn check(&self, state: &Path, torn: bool) -> Checked {
        let dir = StateDir::from_path(state.to_path_buf());
        let Self { past, floor, .. } = self;
        let told = &past.transcripts[floor.transcript..];
        let loaded = match StoredSession::read_only(self.id(), &dir) {
            Ok(loaded) => loaded,
            Err(e) if e.is_not_found() => {
                let emptied = told.iter().any(Vec::is_empty);
                ensure(floor.session.is_none() || emptied, || {
                    "the file is gone".into()
                })?;
                let is_owed = floor.is_due && told.iter().all(|told| self.is_born(told));
                ensure(!is_owed, || UNWRITTEN.into())?;
                return Ok(());
            }
            Err(e) => return Err(format!("the file does not load: {e}")),
        };
        let at = told
            .iter()
            .rposition(|told| told == loaded.messages())
            .map(|at| floor.transcript + at)
            .ok_or_else(|| {
                format!(
                    "a transcript the session never had, or an older one: {:?}, flushed {:?}, last {:?}",
                    outline(loaded.messages()),
                    outline(&told[0]),
                    told.last().map(|told| outline(told)),
                )
            })?;
        let spent = &past.spent[floor.spent..];
        ensure(spent.contains(loaded.usage_by_spec()), || {
            format!(
                "a spend the session never had: {:?}, flushed {:?}, last {:?}",
                loaded.usage_by_spec(),
                spent[0],
                spent.last()
            )
        })?;
        let (billed, spent) = (loaded.token_usage.input, total(loaded.usage_by_spec()));
        ensure(billed == spent, || {
            format!("billed {billed} for a spend of {spent}")
        })?;
        let settings = &past.settings[floor.settings..];
        let stored = Settings::of(&loaded);
        ensure(settings.contains(&stored), || {
            format!("settings the session never had, or older ones: {stored:?} of {settings:?}")
        })?;
        let held = Held::of(&loaded, &dir)?;
        self.check_state(&loaded, torn)?;
        self.check_flushed(&loaded, &held)?;
        self.check_listed(&loaded, &dir)?;
        check_receipts(&loaded)?;
        self.check_queue(&loaded, at)
    }

    /// What `--continue` goes by, which reads less of the file than a load.
    fn check_listed(&self, loaded: &StoredSession, dir: &StateDir) -> Checked {
        let listed = StoredSession::list(&loaded.cwd, dir);
        let listed = listed.map_err(|e| e.to_string())?;
        let [listed] = &listed[..] else {
            return Err(format!("listed {} sessions for one", listed.len()));
        };
        let floor = self.floor.session.as_ref();
        let flushed_at = floor.map_or(loaded.created_at, |floor| floor.updated_at);
        ensure(
            listed.id == self.id()
                && listed.title == loaded.title
                && listed.updated_at >= flushed_at,
            || {
                format!(
                    "listed as {:?} of {}, stored as {:?} of {flushed_at}",
                    listed.title, listed.updated_at, loaded.title
                )
            },
        )
    }

    /// The outputs, the subagents and the title. A `torn` file can hold the start
    /// of a transcript.
    fn check_state(&self, loaded: &StoredSession, torn: bool) -> Checked {
        for (id, output) in loaded.tool_outputs() {
            let text = output.as_text();
            let told = self.past.outputs.get(id);
            ensure(told == Some(&text), || {
                format!("{id} is stored as {text:?} and was told as {told:?}")
            })?;
            let has_state = output.state().is_some_and(|state| *state == state_of(id));
            ensure(has_state == text.starts_with("out of"), || {
                format!("{id} lost its state")
            })?;
        }
        for (id, transcript) in loaded.subagent_messages() {
            let is_handed = sessions::handed(id).is_some_and(|handed| match torn {
                true => handed.starts_with(transcript),
                false => handed == **transcript,
            });
            ensure(is_handed, || format!("the transcript of {id} is another"))?;
        }
        Ok(())
    }

    /// What the disk had and the file is without, nothing reaches any more, and
    /// an archive has it. A rewind to nothing took the archive too, and what a run
    /// says once a rewind was asked for is never stored.
    fn check_flushed(&self, loaded: &StoredSession, held: &Held) -> Checked {
        let Self { past, floor, .. } = self;
        let emptied = past.transcripts.iter().rposition(Vec::is_empty);
        let is_since = |at: usize| emptied.is_none_or(|emptied| at > emptied);
        let mut flushed = Held::default();
        let answered = &past.answered[..floor.answered];
        flushed.outputs.extend(answered.iter().cloned());
        if let Some(session) = &floor.session {
            flushed.add(session);
            let is_kept = loaded.title == session.title || is_set_title(&loaded.title);
            ensure(is_kept, || {
                format!("the title {:?} became {:?}", session.title, loaded.title)
            })?;
        }
        let mut reached = Held {
            messages: flushed.messages.clone(),
            ..Held::default()
        };
        reached.add(loaded);
        for reached in reached.state() {
            reached.extend(past.unreached.iter().cloned());
        }
        for reached in [&mut reached.transcripts, &mut reached.subagents] {
            reached.extend(past.deleted.iter().cloned());
        }
        reached
            .check(&flushed)
            .map_err(|why| format!("{why}, and something still reaches it"))?;

        for flushed in flushed.state() {
            flushed.retain(|id| !past.forgotten.contains(id));
        }
        for flushed in [&mut flushed.transcripts, &mut flushed.subagents] {
            flushed.retain(|id| !past.deleted.contains(id));
        }
        if !is_since(floor.transcript) {
            flushed.messages.clear();
        }
        for &due in floor.flushed.iter().filter(|due| is_since(**due)) {
            let transcript = &past.transcripts[due];
            if self.is_born(transcript) {
                let named = transcript.iter().filter_map(|m| m.message_id.clone());
                flushed.messages.extend(named);
            }
        }
        held.check(&flushed)
            .map_err(|why| format!("{why}, and no archive has it"))
    }

    /// `at` is the transcript the file holds. A prompt it never landed waits.
    fn check_queue(&self, loaded: &StoredSession, at: usize) -> Checked {
        let landed: HashSet<String> = self.past.transcripts[..=at]
            .iter()
            .flat_map(|told| prompts_in(told))
            .collect();
        let held = prompts_in(loaded.messages());
        let censored = self.censor.dropped();
        for prompt in &self.prompts {
            let count = |held: &[String]| held.iter().filter(|held| *held == prompt).count();
            let (said, queued) = (count(&held), count(&loaded.meta.queued_messages));
            let gone = landed.contains(prompt)
                || self.past.dropped.contains(prompt)
                || censored.contains(prompt)
                || !self.floor.prompts.contains(prompt);
            let holds = match said + queued {
                0 => gone,
                1 => true,
                _ => false,
            };
            ensure(holds, || {
                format!("{prompt} is {said} times in the transcript and {queued} in the queue")
            })?;
        }
        Ok(())
    }

    /// Whether something waits to start a run, which nothing but a hold may keep
    /// it from in a session that rests.
    fn is_due(&self) -> bool {
        let mailbox = SessionMailbox::open(self.id());
        self.wakes && mailbox.is_ok_and(|mailbox| mailbox.due().now_or_never().is_some())
    }

    /// The model answers all it is asked, every work ends, and the disk works.
    async fn settle(&mut self) {
        self.block(false);
        self.hold(false).await;
        for _ in 0..MAX_ROUNDS {
            self.look();
            while end_work(0) {}
            if self.is_running() || !self.view.queue.is_empty() {
                self.script.say(Reply::Text);
            }
            sleep(A_WHILE).await;
            self.look();
            if !self.is_running()
                && !self.is_due()
                && self.view.queue.is_empty()
                && self.view.background.is_empty()
                && !is_working()
            {
                return;
            }
        }
        panic!("the session never came to rest");
    }

    /// What a session at peace left is all its host told.
    fn check_settled(&self) -> Checked {
        self.check_own()?;
        let told = self.past.transcripts.last().unwrap();
        let untouched = &self.past.transcripts[self.past.newest_stored()];
        let Ok(loaded) = StoredSession::read_only(self.id(), &storage(&self.state)) else {
            return ensure(!self.is_born(told), || UNWRITTEN.into());
        };
        let is_told = [told, untouched].contains(&&loaded.messages().to_vec());
        ensure(is_told, || {
            format!(
                "stored {:?}, told {:?}",
                outline(loaded.messages()),
                outline(told)
            )
        })?;
        let spent = self.past.spent.last().unwrap();
        ensure(loaded.usage_by_spec() == spent, || {
            format!("stored {:?}, spent {spent:?}", loaded.usage_by_spec())
        })?;
        for call in loaded.messages().iter().flat_map(tool_use_ids) {
            let state = self.view.root.calls.get(&ToolCallId(call.clone()));
            let has_output = state.is_some_and(|state| state.call.output.is_some());
            let kept = loaded.tool_outputs().contains_key(&call);
            ensure(kept || !has_output, || {
                format!("the output of {call} is gone")
            })?;
        }
        let held = Held::of(&loaded, &storage(&self.state))?;
        for subagent in self.view.subagents.values() {
            let id = &subagent.origin.parent_tool_call.0;
            let kept = loaded
                .subagents()
                .iter()
                .find(|kept| kept.tool_use_id == *id);
            let is_unreached = self.past.unreached.contains(id);
            ensure(kept.is_some() || is_unreached, || {
                format!("subagent {id} is gone")
            })?;
            let is_held = held.subagents.contains(id)
                || self.past.is_cut(subagent)
                || self.past.forgotten.contains(id);
            ensure(is_held, || format!("no archive has subagent {id}"))?;
            if let Some(kept) = kept {
                let cost = self.view.children.get(&subagent.origin.child);
                let cost = cost.and_then(|thread| thread.totals.cost);
                // The end of one its process did not outlive has no time.
                let ended = subagent.ended.as_ref();
                let ended = ended.is_some_and(|ended| ended.ended_at.is_some());
                ensure(
                    kept.name == subagent.name
                        && kept.cost == cost
                        && kept.ended_at.is_some() == ended,
                    || format!("subagent {kept:?} was told as {subagent:?} at {cost:?}"),
                )?;
            }
        }
        let mut kept = held_tasks(&loaded).chain(loaded.tool_outputs().keys());
        let gone = |id: &&String| self.past.cut.contains(*id) || self.past.swept.contains(*id);
        // An answer can be owed with nothing left of its call.
        let mut owed = loaded.meta.pending_background.iter();
        let back = kept
            .find(gone)
            .or_else(|| owed.find(|id| self.past.cut.contains(*id)));
        ensure(back.is_none(), || format!("{back:?} was cut and came back"))?;
        let mut tasks = held_tasks(&loaded);
        let back = tasks.find(|id| self.past.deleted.contains(*id));
        ensure(back.is_none(), || {
            format!("{back:?} was deleted and came back")
        })?;
        // One that no run told yet is owed. A stored session tells it as lost.
        let moved = self.past.moved.iter();
        let mut untold =
            moved.filter(|id| !self.past.told.contains(*id) && !self.past.cut.contains(*id));
        let owed = &loaded.meta.pending_background;
        let lost = untold.find(|id| !owed.contains(id));
        ensure(lost.is_none(), || {
            format!("nobody was told of {lost:?}, and it is not owed")
        })?;
        Ok(())
    }

    /// Closes the session and hears all its host still had to say. Returns what
    /// it did not say: the last turn of each subagent still at work, which is
    /// cut once nobody listens any more.
    async fn close(&mut self) -> Vec<TokenUsage> {
        let unheard = bill_untold();
        let _ = self.host.close(self.session.clone()).await;
        while let Some(told) = self.subscription.events.next().await {
            self.hear(&told);
        }
        stop_work();
        self.until_gone().await;
        unheard
    }

    async fn until_gone(&self) {
        for _ in 0..MAX_ROUNDS {
            if SessionMailbox::open(self.id()).is_err() {
                return;
            }
            sleep(A_WHILE).await;
        }
        panic!("the session outlived its close");
    }

    async fn restart(&mut self) -> Checked {
        self.end().await?;
        self.reopen().await;
        Ok(())
    }

    async fn peek(&mut self) -> Checked {
        self.end().await?;
        let before = fs::read(self.log()).ok();
        if before.is_some() {
            self.open().await;
            sleep(A_WHILE).await;
            self.look();
            self.close().await;
            let after = fs::read(self.log()).ok();
            ensure(before == after, || "a look changed the file".into())?;
        }
        self.reopen().await;
        Ok(())
    }

    async fn reload(&mut self) -> Checked {
        self.look();
        let recorder = Recorder::last_opened().unwrap();
        let writer = self.host.writer();
        self.close().await;
        let Taken {
            session,
            claim,
            is_on_disk,
        } = recorder.take().unwrap();
        // What is not in here is lost, and the files checked below lack it too.
        let past = &self.past;
        let untouched = &past.transcripts[past.newest_stored()];
        let told = [past.transcripts.last().unwrap(), untouched];
        let settings = past.settings.last().unwrap();
        ensure(
            told.contains(&&session.messages().to_vec()) && Settings::of(&session) == *settings,
            || {
                format!(
                    "told {:?} and {settings:?}, taken back as {session:?}",
                    told[0]
                )
            },
        )?;
        let _ = writer.shutdown(A_WHILE).await;
        // What it still owes keeps the session claimed.
        drop(writer);
        let is_born = self.is_born(session.messages());
        ensure(is_on_disk || self.blocked || !is_born, || {
            "a write that landed is not known".into()
        })?;
        self.block(false);
        let before = fs::read(self.log()).ok();

        let (script, censor) = (Script::default(), Censor::default());
        let host = host_on(&self.state, &script, &censor, self.whose, self.tail);
        let planned = session.meta.plan_path.clone().map(PathBuf::from);
        let policy = policy(self.wakes);
        let start = host.admit(StartConfig::default(), &[], planned);
        let start = start.await.unwrap();
        let launch = Launch {
            cwd: PathBuf::from(&session.cwd),
            start,
            resumed: Resumed::stored(
                session_ref(&self.session).unwrap(),
                StoredSession::clone(&session),
            ),
            claim,
            is_on_disk,
            policy,
            mcp_servers: Vec::new(),
        };
        host.spawn(launch).await.unwrap();
        sleep(A_WHILE).await;
        host.close(self.session.clone()).await.unwrap();
        self.until_gone().await;

        // What only the open changed is in no file, and is no reason to write.
        if is_on_disk {
            let after = fs::read(self.log()).ok();
            ensure(before == after, || "a look changed the file".into())?;
        } else if is_born {
            let dir = storage(&self.state);
            let stored = StoredSession::read_only(self.id(), &dir).map_err(|e| e.to_string())?;
            ensure(
                stored.messages() == session.messages()
                    && stored.usage_by_spec() == session.usage_by_spec()
                    && stored.meta.queued_messages == session.meta.queued_messages
                    && Settings::of(&stored) == Settings::of(&session),
                || format!("taken back as {session:?}, stored as {stored:?}"),
            )?;
        }
        self.reopen().await;
        Ok(())
    }

    async fn hand_over(&mut self) -> Checked {
        let Some(writer) = self.host.params.writer.clone() else {
            return self.restart().await;
        };
        self.look();
        let unheard = self.close().await;
        let has_file = self.log().exists();
        self.block(false);
        if has_file || writer.owes(self.id()) {
            let (script, censor) = (Script::default(), Censor::default());
            let writer = Some(writer);
            let host = host_through(writer, &self.state, &script, &censor, self.tail);
            let open = OpenSession::Resume {
                id: self.session.clone(),
                cwd: None,
                policy: policy(self.wakes),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let opened = host.open(open).await;
            opened.map_err(|why| format!("the next host does not open it: {why}"))?;
            sleep(A_WHILE).await;
            host.close(self.session.clone()).await.unwrap();
            self.until_gone().await;
        }
        self.check_ended(unheard)?;
        self.reopen().await;
        Ok(())
    }

    /// The session closes in peace.
    async fn end(&mut self) -> Checked {
        self.block(false);
        let unheard = self.close().await;
        self.check_ended(unheard)
    }

    fn check_ended(&mut self, unheard: Vec<TokenUsage>) -> Checked {
        if let Ok(stored) = StoredSession::read_only(self.id(), &storage(&self.state)) {
            let mut spent = self.past.spent.last().cloned().unwrap_or_default();
            for usage in unheard {
                *spent.entry(stored.model.clone()).or_default() += usage.billed(usage.cost);
            }
            self.past.spent.push(spent);
        }
        let since = &self.past.transcripts[self.floor.transcript..];
        if since.iter().any(Vec::is_empty) {
            self.floor.session = None;
        }
        self.floor.transcript = self.past.newest_stored();
        self.floor.spent = self.past.spent.len() - 1;
        self.floor.settings = self.past.settings.len() - 1;
        self.check_settled()
    }

    /// A new process opens what the last one left.
    async fn reopen(&mut self) {
        let queued = self.open().await;
        // A crash can leave one in the file that was dropped just before.
        for text in &queued {
            self.censor.forgets(text);
        }
        let mut held = self.view.draft.split_whitespace();
        let is_held = queued.iter().all(|text| held.any(|word| word == text));
        if !is_held || !self.view.queue.is_empty() {
            self.wrong = Some(format!("{queued:?} waited, now {:?}", self.view.draft));
        }
    }

    /// Returns what waits in the file.
    async fn open(&mut self) -> Vec<String> {
        let loaded = StoredSession::read_only(self.id(), &storage(&self.state)).ok();
        self.script = Script::default();
        self.host = host_on(
            &self.state,
            &self.script,
            &self.censor,
            self.whose,
            self.tail,
        );
        let policy = policy(self.wakes);
        let settings = match &loaded {
            Some(loaded) => Settings::of(loaded),
            None => Settings::new(self.state.path()),
        };
        let (config, mcp_servers) = (StartConfig::default(), Vec::new());
        let open = match &loaded {
            Some(_) => OpenSession::Resume {
                id: self.session.clone(),
                cwd: None,
                policy,
                config,
                mcp_servers,
            },
            None => OpenSession::New {
                id: None,
                cwd: self.state.path().to_path_buf(),
                policy,
                config,
                mcp_servers,
            },
        };
        self.session = self.host.open(open).await.unwrap().id;
        self.subscription = subscribe(&self.host, &self.session).await;
        self.holding = None;
        self.view = SessionView::default();
        let past = mem::take(&mut self.past);
        if let Some(loaded) = &loaded
            && !loaded.meta.queued_messages.is_empty()
        {
            let mut meta = loaded.meta.clone();
            hold_queued_prompts(&mut meta);
            let text = meta.input_draft.unwrap_or_default();
            self.past.boxed = Some((text, settings.clone()));
        }
        self.past.settings.push(settings);
        let queued = match &loaded {
            Some(loaded) => {
                self.past.transcripts.push(loaded.messages().to_vec());
                self.past.spent.push(loaded.usage_by_spec().clone());
                self.past.owed.clone_from(&loaded.meta.pending_background);
                let told = loaded.messages().iter().filter_map(settles);
                self.past.told.extend(told.cloned());
                for (id, transcript) in loaded.subagent_messages() {
                    sessions::hand(id.clone(), transcript.to_vec());
                }
                loaded.meta.queued_messages.clone()
            }
            None => {
                self.past.transcripts.push(Vec::new());
                self.past.spent.push(Spent::new());
                Vec::new()
            }
        };
        self.past.outputs = past.outputs;
        let mut tasks: HashMap<String, Told> = HashMap::new();
        if let Some(loaded) = &loaded {
            for (id, said) in loaded.subagent_messages() {
                let task = tasks.entry(id.clone()).or_default();
                task.is_stray = !has_subagent(loaded, id);
                task.calls = said.iter().flat_map(tool_use_ids).collect();
            }
            for kept in loaded.subagents() {
                let task = tasks.entry(kept.tool_use_id.clone()).or_default();
                task.under.clone_from(&kept.parent_call);
            }
            for task in tasks.values_mut() {
                task.has_ended = true;
            }
        }
        self.floor = Floor {
            log: fs::read(self.log()).unwrap_or_default(),
            session: loaded.map(Arc::new),
            ..Floor::default()
        };
        self.prompts.clear();
        self.look();
        self.wrong = self.wrong.take().or(self.check_rows().err());
        // Nothing of the restore is written before something happens.
        self.past.opened = self.past.transcripts.len() - 1;
        self.past.answered.clear();
        self.past.forgotten.clear();
        self.past.unreached.clear();
        self.past.earlier = tasks.keys().cloned().collect();
        self.past.tasks = tasks;
        self.past.marks.clear();
        self.was_blocked = false;
        queued
    }

    /// A client that just attached has all the file knows of the earlier turns.
    fn check_rows(&self) -> Checked {
        let Some(loaded) = &self.floor.session else {
            return Ok(());
        };
        let check = |thread: &ThreadView, said: &[Message]| -> Checked {
            for id in said.iter().flat_map(tool_use_ids) {
                let told = thread.calls.get(&ToolCallId(id.clone()));
                let told = told.map(|state| &state.call);
                let is_over = told.is_some_and(|call| {
                    let is_open = matches!(call.status, ToolStatus::Pending | ToolStatus::Running);
                    call.output.is_some() && !is_open && !call.backgrounded
                });
                ensure(is_over || !loaded.tool_outputs().contains_key(&id), || {
                    format!("the stored {id} was told as {told:?}")
                })?;
            }
            Ok(())
        };
        check(&self.view.root, loaded.messages())?;
        for kept in loaded.subagents() {
            let id = &kept.tool_use_id;
            let Some(chat) = loaded.subagent_messages().get(id) else {
                continue;
            };
            let mut told = self.view.subagents.values();
            let told = told.find(|told| told.origin.parent_tool_call.0 == *id);
            let thread = told.filter(|told| told.ended.is_some());
            let thread = thread.and_then(|told| self.view.children.get(&told.origin.child));
            let thread = thread.ok_or_else(|| format!("{id} was told as {told:?}"))?;
            ensure(thread.transcript.len() == chat.len(), || {
                format!("the chat of {id} was told as {:?}", thread.transcript)
            })?;
            check(thread, chat)?;
        }
        Ok(())
    }

    /// Raises the floor to what the disk must have by now.
    fn raise_floor(&mut self) {
        let now = Instant::now();
        let marks = self.past.marks.iter().rev();
        for mark in marks.filter(|mark| mark.due < now) {
            let floor = &mut self.floor;
            let since = floor.transcript..floor.transcript.max(mark.transcript);
            floor.transcript = since.end;
            floor.flushed.push(mark.transcript);
            // A rewind to nothing took the file with it.
            if self.past.transcripts[since].iter().any(Vec::is_empty) {
                floor.session = None;
            }
            floor.spent = floor.spent.max(mark.spent);
            floor.settings = floor.settings.max(mark.settings);
            floor.answered = floor.answered.max(mark.answered);
            floor.is_due = true;
        }
    }

    /// A `cut` takes back a write that may have been long done, so only without
    /// one the disk is held to what it must have by now.
    async fn crash(&mut self, cut: Option<u16>) -> Checked {
        if cut.is_none() && !self.was_blocked {
            self.raise_floor();
        }
        let copy = state_dir();
        copy_dir(self.state.path(), copy.path());
        // A listing can miss a file that is just replaced.
        let log = log_in(copy.path(), self.id());
        if !log.exists() {
            let _ = fs::copy(self.log(), &log);
        }
        // It only grows, so taken after the file it has all the file is without.
        let archive = Path::new(SESSIONS_DIR).join(ARCHIVE_DIR);
        copy_dir(
            &self.state.path().join(&archive),
            &copy.path().join(&archive),
        );
        let torn = tear(&log, &self.floor.log, cut);
        self.block(false);
        // The copy may be ahead of what was told. All that comes is.
        self.close().await;
        self.check(copy.path(), torn)?;
        self.graves.push(mem::replace(&mut self.state, copy));
        self.torn = torn.then(|| fs::read(self.log()).unwrap());
        self.reopen().await;
        Ok(())
    }
}

/// Every task a restore could list or open.
fn held_tasks(session: &StoredSession) -> impl Iterator<Item = &String> {
    let listed = session.subagents().iter().map(|kept| &kept.tool_use_id);
    listed.chain(session.subagent_messages().keys())
}

fn is_set_title(title: &str) -> bool {
    title.starts_with(TITLE)
}

fn has_subagent(session: &StoredSession, id: &str) -> bool {
    session
        .subagents()
        .iter()
        .any(|kept| kept.tool_use_id == *id)
}

fn queued_text(work: &QueuedWork) -> Option<String> {
    match work {
        QueuedWork::Prompt { input, .. } => Some(input.text.clone()),
        _ => None,
    }
}

async fn subscribe(host: &LocalHost, session: &SessionId) -> Subscription {
    let request = SubscribeRequest {
        session: session.clone(),
        subscriber: Subscriber {
            asks: AskKinds {
                permission: true,
                ..AskKinds::default()
            },
            client: ClientInfo {
                name: WORK.into(),
                version: String::new(),
                kind: ClientKind::Tui,
            },
        },
        resume: None,
        rebind: None,
    };
    host.subscribe(request).await.unwrap()
}

/// Plays `steps`, then lets the session come to rest, close and open again.
fn play(whose: Whose, wakes: bool, tail: u32, steps: &[Step]) -> Checked {
    sessions::restart(TRACE_VAR);
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .event_interval(1)
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let mut world = World::new(whose, wakes, tail).await;
        for (at, step) in steps.iter().enumerate() {
            trace(format!("{step:?}"));
            let taken = world.take(step).await;
            taken.map_err(|why| format!("step {at}, {step:?}: {why}"))?;
        }
        trace("settle".into());
        world.settle().await;
        let Past {
            waking, stopped, ..
        } = &world.past;
        let untold = waking.difference(stopped).find(|_| world.wakes);
        ensure(untold.is_none(), || format!("{untold:?} woke nobody"))?;
        world.save().await?;
        world.check_settled()?;
        world.restart().await
    })
}

fn any_reply() -> impl Strategy<Value = Reply> {
    prop_oneof![
        4 => Just(Reply::Text),
        1 => Just(Reply::Piece),
        6 => vec(Kind::any(), 1..4).prop_map(Reply::Calls),
        1 => Just(Reply::Refuse),
    ]
}

fn any_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => Just(Prompt),
        2 => Just(Steer),
        2 => Just(Compact),
        2 => Just(Cancel),
        1 => PICKS.prop_map(Remove),
        3 => PICKS.prop_map(Rewind),
        2 => PICKS.prop_map(Switch),
        1 => any::<bool>().prop_map(Plan),
        3 => weighted(0.8).prop_map(Draft),
        1 => Just(Title),
        1 => PICKS.prop_map(Cd),
        2 => PICKS.prop_map(PlanFile),
        3 => PICKS.prop_map(Forget),
        16 => any_reply().prop_map(Answer),
        6 => PICKS.prop_map(EndWork),
        1 => PICKS.prop_map(Stop),
        2 => weighted(0.6).prop_map(Hold),
        1 => Just(AskCompact),
        2 => Just(Censors),
        12 => TASK_TURNS.prop_map(Turns),
        6 => prop_oneof![SHORT_WAIT_MS, LONG_WAIT_MS].prop_map(Wait),
        4 => Just(Save),
        1 => Just(BlockDisk),
        1 => Just(UnblockDisk),
        2 => Just(Restart),
        1 => Just(Look),
        2 => Just(Reload),
        2 => Just(HandOver),
        4 => option::of(any::<u16>()).prop_map(Crash),
    ]
}

fn anybodys() -> impl Strategy<Value = Whose> {
    prop_oneof![2 => Just(Whose::Tui), 3 => Just(Whose::Script)]
}

/// None at all is the default.
fn any_tail() -> impl Strategy<Value = u32> {
    prop_oneof![Just(0), TAILS]
}

#[test]
fn a_crash_loses_nothing_that_was_flushed() {
    let hunt = Hunt {
        cases_var: CASES_VAR,
        seed_var: SEED_VAR,
        cases: CASES,
        seed: SEED,
        max_shrinks: MAX_SHRINKS,
    };
    let steps = vec(any_step(), 1..=MAX_STEPS);
    hunt.run(
        &(anybodys(), any::<bool>(), any_tail(), steps),
        |(whose, wakes, tail, steps)| play(*whose, *wakes, *tail, steps),
        |(whose, wakes, tail, steps)| {
            format!("wakes {wakes}, a tail of {tail}\nWhose::{whose:?}, &{steps:?}")
        },
    );
}

/// What the test above found, shrunk.
#[test_case(Whose::Script, &[Prompt, Save, Crash(None)] ; "a_prompt_nobody_answered")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Text), Turns(30), Prompt, Turns(30), Wait(1), Crash(None)] ; "a_prompt_as_the_model_reads_it")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Text), Turns(30), Prompt, Answer(Reply::Calls(vec![Kind::Held])), Turns(30), Wait(1), Crash(None)] ; "a_prompt_whose_call_is_at_work")]
#[test_case(Whose::Script, &[Prompt, Cancel, Save, Rewind(0), Answer(Reply::Refuse), Prompt] ; "a_rewind_to_nothing")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Text), Save, Rewind(0), Answer(Reply::Refuse), Prompt, Restart] ; "a_rewind_to_nothing_and_a_restart")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Calls(vec![Kind::MovedTask])), Answer(Reply::Calls(vec![Kind::Quick])), Wait(17), Crash(Some(7380)), Prompt] ; "a_receipt_and_a_reply_cut_from_their_record")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Turns(30), Answer(Reply::Text), Turns(30), EndWork(0), Turns(30), Rewind(1), Turns(30), Prompt, Answer(Reply::Text), Save] ; "a_result_whose_call_was_cut_before_the_next_run")]
#[test_case(Whose::Script, &[Answer(Reply::Calls(vec![Kind::Quick])), Answer(Reply::Calls(vec![Kind::MovedTask])), Prompt, Wait(1), Rewind(1), Wait(1), Crash(None)] ; "a_receipt_on_disk_whose_cut_was_not")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Turns(30), Answer(Reply::Text), Turns(30), EndWork(0), Turns(30), Prompt, Answer(Reply::Text), Turns(39), Rewind(4), Turns(30), Save, Prompt, Answer(Reply::Text), Turns(39), Save, Crash(None)] ; "an_answer_cut_from_its_receipt")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Calls(vec![Kind::Task])), Turns(30), Restart, Prompt, Answer(Reply::Text), Turns(30), Restart] ; "a_subagent_cut_at_the_close")]
#[test_case(Whose::Tui, &[Prompt, Switch(1), Answer(Reply::Piece), Restart, Prompt, Answer(Reply::Text)] ; "a_turn_cut_on_the_model_before")]
#[test_case(Whose::Tui, &[Answer(Reply::Calls(vec![Kind::Held, Kind::Moved])), Prompt, Save, Prompt, Wait(1), Crash(None), Prompt, Rewind(1), Rewind(0)] ; "a_lost_answer_whose_call_never_got_its_receipt")]
#[test_case(Whose::Script, &[Answer(Reply::Calls(vec![Kind::MovedTask])), Prompt, Turns(5), Cancel, Turns(9), Compact, Rewind(3), Answer(Reply::Text), Restart] ; "a_task_that_ends_as_a_rewind_holds_a_compaction_back")]
#[test_case(Whose::Tui, &[Prompt, Answer(Reply::Calls(vec![Kind::Batch, Kind::MovedTask, Kind::Session])), Turns(30), Save, Restart] ; "tasks_at_work_since_their_calls_moved")]
#[test_case(Whose::Tui, &[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Turns(30), Draft(true), Title, PlanFile(0), Crash(None), Look] ; "a_look_at_a_session_with_a_lost_task")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Calls(vec![Kind::Task])), Turns(30), EndWork(0), Turns(30), Answer(Reply::Text), Restart, Forget(0), Save, Crash(None)] ; "a_task_of_an_earlier_process_deleted")]
#[test_case(Whose::Tui, &[Prompt, Turns(30), BlockDisk, Reload] ; "a_reload_of_a_session_its_file_has")]
#[test_case(Whose::Tui, &[BlockDisk, Prompt, Answer(Reply::Text), Turns(30), Reload] ; "a_reload_of_a_session_with_no_file")]
#[test_case(Whose::Tui, &[Prompt, Answer(Reply::Text), Save, BlockDisk, Cd(0), Title, Reload] ; "a_reload_of_a_session_ahead_of_its_file")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Calls(vec![Kind::Moved, Kind::Task])), Turns(8), Cancel, Answer(Reply::Text), Turns(14), Compact, Prompt, Rewind(4)] ; "a_rewind_to_nothing_past_a_summary_on_its_way")]
#[test_case(Whose::Tui, &[Prompt, Wait(4), Restart, Prompt, Prompt, Turns(3), Rewind(1), Hold(false), Draft(true), AskCompact, Save, Look] ; "a_prompt_behind_a_compaction_as_it_closes")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Text), Turns(30), Prompt, Answer(Reply::Text), Turns(30), Compact, Answer(Reply::Text), Turns(30), Save, Compact, Answer(Reply::Text), Turns(30), Save, Crash(None)] ; "a_summary_of_a_summary_over_the_same_turns")]
#[test_case(Whose::Tui, &[Prompt, Answer(Reply::Text), Turns(30), Prompt, Answer(Reply::Calls(vec![Kind::Moved, Kind::Quick])), Turns(30), Answer(Reply::Text), Turns(30), Compact, Answer(Reply::Text), Turns(30), Save, EndWork(0), Turns(30), Answer(Reply::Text), Turns(30), Rewind(5), Turns(30), Crash(None)] ; "a_receipt_among_the_turns_a_compaction_kept")]
#[test_case(Whose::Tui, &[Answer(Reply::Calls(vec![Kind::Batch, Kind::Batch, Kind::Batch])), Steer, Turns(30), Prompt, Answer(Reply::Text), Answer(Reply::Text), Draft(true), Turns(1), AskCompact, Compact, Prompt, Answer(Reply::Calls(vec![Kind::Session, Kind::Moved])), EndWork(0), Reload, Rewind(0), Prompt, Turns(29), Crash(None)] ; "a_rewind_to_nothing_takes_the_tasks_of_an_earlier_process")]
#[test_case(Whose::Tui, &[Prompt, Remove(0), Answer(Reply::Text)] ; "a_remove_of_a_prompt_the_agent_has")]
#[test_case(Whose::Tui, &[Prompt, Cancel] ; "a_cancel_of_a_prompt_the_agent_has")]
#[test_case(Whose::Tui, &[Prompt, Steer, Answer(Reply::Text), Answer(Reply::Text)] ; "a_steer_behind_a_prompt_the_agent_has")]
#[test_case(Whose::Tui, &[Prompt, Wait(1), Censors, Steer, Answer(Reply::Calls(vec![Kind::Quick])), Wait(1), Save, Crash(None)] ; "a_steer_a_plugin_dropped_whose_run_goes_on")]
#[test_case(Whose::Script, &[Prompt, Wait(1), Censors, Prompt, Prompt, Answer(Reply::Text), Wait(1), Save, Crash(None)] ; "one_of_two_prompts_a_plugin_dropped")]
#[test_case(Whose::Script, &[Prompt, Restart, Plan(true)] ; "plan_mode_after_a_restart")]
#[test_case(Whose::Script, &[Prompt, Restart, Plan(true), Reload] ; "plan_mode_after_a_restart_and_a_reload")]
#[test_case(Whose::Script, &[Prompt, Restart, Plan(true), Title, Save, Prompt, Answer(Reply::Text)] ; "plan_mode_after_a_restart_and_then_a_run")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Text), PlanFile(0), Restart, PlanFile(2)] ; "a_plan_taken_back_after_a_restart")]
#[test_case(Whose::Tui, &[BlockDisk, Prompt, Answer(Reply::Text), Turns(30), HandOver] ; "a_next_host_for_a_session_with_no_file")]
#[test_case(Whose::Tui, &[Prompt, Answer(Reply::Text), Save, BlockDisk, Switch(1), Title, Prompt, Answer(Reply::Text), Turns(30), HandOver, Prompt, Answer(Reply::Text)] ; "a_next_host_for_a_session_ahead_of_its_file")]
#[test_case(Whose::Script, &[Prompt, Answer(Reply::Text), Restart, Switch(1), Wait(300), Crash(None)] ; "a_model_picked_and_no_prompt_after_it")]
#[test_case(Whose::Tui, &[Prompt, Answer(Reply::Text), Restart, Plan(true), Save, Crash(None)] ; "a_mode_picked_and_no_prompt_after_it")]
fn a_crash_loses_nothing(whose: Whose, steps: &[Step]) {
    for tail in SOME_TAILS {
        for wakes in [false, true] {
            if let Err(why) = play(whose, wakes, tail, steps) {
                panic!("wakes {wakes}, a tail of {tail}: {why}\n{}", traced());
            }
        }
    }
}

#[test_case(&[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Answer(Reply::Text), Turns(30), EndWork(0), Turns(4), Crash(None)] ; "between_its_result_and_its_run")]
#[test_case(&[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Answer(Reply::Text), Turns(30), Hold(true), EndWork(0), Turns(30), Rewind(0), Hold(false), Turns(30)] ; "a_result_whose_call_a_rewind_cuts")]
#[test_case(&[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Answer(Reply::Text), Turns(30), EndWork(0), Turns(4), Rewind(3), Turns(30)] ; "a_rewind_behind_a_wake")]
#[test_case(&[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Answer(Reply::Text), Turns(30), Stop(0), Turns(30), AskCompact, Hold(true), Prompt, Answer(Reply::Text), Turns(30)] ; "a_stopped_call_and_a_compaction")]
#[test_case(&[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Answer(Reply::Text), Turns(30), Hold(true), Wait(1), EndWork(0), Turns(30), Restart] ; "a_held_result_at_the_close")]
#[test_case(&[Prompt, Answer(Reply::Calls(vec![Kind::Moved])), Answer(Reply::Text), Turns(30), Hold(true), Wait(1), EndWork(0), Turns(30), Cancel, Hold(false), Turns(30)] ; "a_held_result_a_cancel_stopped")]
#[test_case(&[Answer(Reply::Calls(vec![Kind::Moved])), Prompt, Answer(Reply::Text), Turns(26), EndWork(0), Cancel] ; "a_result_a_cancel_stopped_before_anybody_heard_of_it")]
fn a_waking_session_tells_each_result_once(steps: &[Step]) {
    for whose in [Whose::Script, Whose::Tui] {
        for tail in SOME_TAILS {
            if let Err(why) = play(whose, true, tail, steps) {
                panic!("{whose:?}, a tail of {tail}: {why}\n{}", traced());
            }
        }
    }
}

/// The rewind is asked for a moment before the result comes, a moment after, or
/// between its coming and its run.
#[test]
fn a_rewind_cuts_a_result_at_any_moment() {
    for turns in TASK_TURNS {
        let steps = [
            Prompt,
            Answer(Reply::Calls(vec![Kind::Moved])),
            Answer(Reply::Text),
            Turns(TASK_TURNS.end),
            EndWork(0),
            Turns(turns),
            Rewind(0),
            Turns(TASK_TURNS.end),
        ];
        if let Err(why) = play(Whose::Script, true, SOME_TAILS[0], &steps) {
            panic!("{turns} turns: {why}\n{}", traced());
        }
    }
}
