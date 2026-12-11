//! Slots the agent loop fires itself, at moments only the loop can see: a user
//! message arriving, a run about to stop, a compaction about to start. They
//! keep the contract of [`crate::tools::hook`], so a plugin author only learns
//! one: a table replaces the value, nothing leaves it alone, and `nil, reason`
//! stops where stopping makes sense.

use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use maki_providers::{Message, Model};
use maki_storage::id::SessionRef;
use serde_json::Value;
use tokio::sync::oneshot;

use super::compaction::CompactReason;
use crate::cancel::CancelToken;
use crate::tools::ToolRegistry;
use crate::tools::hook::{Verdict, bounded};
use crate::tools::registry::BoxFuture;

/// A layer may shell out before it decides, but the user is waiting on every
/// one of these. Past this the loop moves on without it.
const AGENT_CHAIN_MAX: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum AgentSlot {
    UserMessage,
    /// The model ended its turn without calling a tool.
    Stop,
    CompactBefore,
    /// Picks which tool results the summarizer reads collapsed.
    CompactPrepare,
    /// Produces the compaction. No deadline: a summary takes minutes.
    Compact,
}

impl AgentSlot {
    pub const fn name(self) -> &'static str {
        match self {
            Self::UserMessage => "agent.user_message",
            Self::Stop => "agent.stop",
            Self::CompactBefore => "agent.compact.before",
            Self::CompactPrepare => "agent.compact.prepare",
            Self::Compact => "agent.compact",
        }
    }
}

pub struct AgentCall<'a> {
    pub session_id: Option<&'a str>,
    pub task_id: Option<&'a str>,
    /// Spec of the session's model (`provider/id`), not the summarizer's.
    pub model: &'a str,
    pub context_size: u32,
    pub context_window: u32,
    pub cancel: &'a CancelToken,
}

pub trait AgentHook: Send + Sync + 'static {
    /// Sync and allocation free, because the loop asks before it builds the
    /// value. A slot nobody wrapped then costs a single lookup.
    fn wraps(&self, slot: AgentSlot) -> bool;

    /// How long past a chain's deadline this host may still answer, see
    /// [`bounded`].
    fn answer_grace(&self) -> Duration;

    fn run<'a>(
        &'a self,
        slot: AgentSlot,
        value: Value,
        call: &'a AgentCall<'a>,
        deadline: Instant,
    ) -> BoxFuture<'a, Verdict>;

    /// Default: no answer, so a host without the chain leaves it to the compactor.
    fn compact<'a>(
        &'a self,
        _req: CompactJob,
        _call: &'a AgentCall<'a>,
    ) -> BoxFuture<'a, Option<CompactAnswer>> {
        Box::pin(ready(None))
    }
}

/// What an `agent.compact` chain gets to work with.
pub struct CompactJob {
    pub reason: CompactReason,
    /// Config, `/compact` and `agent.compact.before` words, merged.
    pub instructions: Option<String>,
    /// Spec of the model that writes the summary.
    pub model: String,
    pub usable: u32,
    /// The session model's window.
    pub window: u32,
    pub transcript: Arc<Vec<Message>>,
    /// `transcript[..summarized]` is replaced, the rest is carried.
    pub summarized: usize,
    /// `transcript[..previous]` is what the last compaction wrote, 0 for none.
    pub previous: usize,
    pub door: SummaryDoor,
}

impl CompactJob {
    pub fn carried(&self) -> usize {
        self.transcript.len() - self.summarized
    }
}

/// What the host's own summary is asked with. `None` keeps the host default.
#[derive(Default)]
pub struct SummaryInputs {
    pub system: Option<String>,
    pub prompt: Option<String>,
    /// Appended to `prompt`, or to the default when that is `None`.
    pub instructions: Option<String>,
    pub input: Option<Vec<Message>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactResult {
    /// Replaces `transcript[..summarized]`.
    pub messages: Vec<Message>,
    pub summary: String,
    /// What the model is told to go on with when nothing is carried.
    pub resume: Option<String>,
}

pub struct CompactAnswer {
    pub result: CompactResult,
    pub plugin: Arc<str>,
}

pub struct SummaryCall {
    pub inputs: SummaryInputs,
    pub reply: oneshot::Sender<Result<CompactResult, String>>,
}

/// The bottom of an `agent.compact` chain asks the agent for the summary through
/// this, once. Dropping it uncalled tells the agent nothing will ask.
pub struct SummaryDoor(Mutex<Option<oneshot::Sender<SummaryCall>>>);

impl SummaryDoor {
    pub fn new() -> (Self, oneshot::Receiver<SummaryCall>) {
        let (door, calls) = oneshot::channel();
        (Self(Mutex::new(Some(door))), calls)
    }

    /// `None` once used.
    pub fn open(
        &self,
        inputs: SummaryInputs,
    ) -> Option<oneshot::Receiver<Result<CompactResult, String>>> {
        let door = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let (reply, answer) = oneshot::channel();
        door.send(SummaryCall { inputs, reply }).ok()?;
        Some(answer)
    }
}

/// Bundled so the standalone `/compact` path and a normal run fire slots
/// through the same door.
pub struct AgentHooks<'a> {
    pub registry: &'a ToolRegistry,
    pub session_id: Option<&'a SessionRef>,
    pub task_id: Option<&'a str>,
    pub model: &'a Model,
    pub cancel: &'a CancelToken,
    pub context_size: u32,
}

impl AgentHooks<'_> {
    pub fn wraps(&self, slot: AgentSlot) -> bool {
        self.registry.agent_hook().is_some_and(|h| h.wraps(slot))
    }

    fn call<'a>(&'a self, spec: &'a str, cancel: &'a CancelToken) -> AgentCall<'a> {
        AgentCall {
            session_id: self.session_id.map(SessionRef::as_str),
            task_id: self.task_id,
            model: spec,
            context_size: self.context_size,
            context_window: self.model.context_window,
            cancel,
        }
    }

    /// `value` is only built when a layer is there to read it. A cancelled,
    /// lapsed or absent chain answers [`Verdict::Unchanged`], because a layer
    /// is an opinion about the run and never a precondition for it.
    pub async fn fire(&self, slot: AgentSlot, value: impl FnOnce() -> Value) -> Verdict {
        let Some(hook) = self.registry.agent_hook().filter(|h| h.wraps(slot)) else {
            return Verdict::Unchanged;
        };
        let spec = self.model.spec();
        let call = self.call(&spec, self.cancel);
        let deadline = Instant::now() + AGENT_CHAIN_MAX;
        let chain = hook.run(slot, value(), &call, deadline);
        bounded(self.cancel, deadline, hook.answer_grace(), chain)
            .await
            .unwrap_or(Verdict::Unchanged)
    }

    /// Fires `agent.compact` with a child of `cancel`, whose trigger drops with this
    /// future, so the chain ends once nobody waits. `None` without a wrapping hook.
    pub async fn compact(&self, req: CompactJob) -> Option<CompactAnswer> {
        let hook = self
            .registry
            .agent_hook()
            .filter(|h| h.wraps(AgentSlot::Compact))?;
        let (_trigger, cancel) = self.cancel.child();
        let spec = self.model.spec();
        hook.compact(req, &self.call(&spec, &cancel)).await
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::future::ready;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::{AgentCall, AgentHook, AgentSlot, CompactAnswer, CompactJob};
    use crate::tools::ToolRegistry;
    use crate::tools::hook::Verdict;
    use crate::tools::registry::BoxFuture;

    pub(crate) type Seen = Arc<Mutex<Vec<(AgentSlot, Value)>>>;
    type Answer = Box<dyn Fn(AgentSlot, &Value) -> Verdict + Send + Sync>;

    /// Plays the plugin host with one layer on every slot, and remembers what
    /// it was asked.
    struct ScriptedHook {
        answer: Answer,
        seen: Seen,
    }

    impl AgentHook for ScriptedHook {
        fn wraps(&self, _: AgentSlot) -> bool {
            true
        }

        fn answer_grace(&self) -> Duration {
            Duration::ZERO
        }

        fn run<'a>(
            &'a self,
            slot: AgentSlot,
            value: Value,
            _: &'a AgentCall<'a>,
            _: Instant,
        ) -> BoxFuture<'a, Verdict> {
            let verdict = (self.answer)(slot, &value);
            self.seen.lock().unwrap().push((slot, value));
            Box::pin(ready(verdict))
        }
    }

    type Compactor =
        Box<dyn Fn(CompactJob) -> BoxFuture<'static, Option<CompactAnswer>> + Send + Sync>;

    /// Plays the plugin host with one `agent.compact` layer and nothing else.
    struct CompactHook(Compactor);

    impl AgentHook for CompactHook {
        fn wraps(&self, slot: AgentSlot) -> bool {
            slot == AgentSlot::Compact
        }

        fn answer_grace(&self) -> Duration {
            Duration::ZERO
        }

        fn run<'a>(
            &'a self,
            _: AgentSlot,
            _: Value,
            _: &'a AgentCall<'a>,
            _: Instant,
        ) -> BoxFuture<'a, Verdict> {
            Box::pin(ready(Verdict::Unchanged))
        }

        fn compact<'a>(
            &'a self,
            req: CompactJob,
            _: &'a AgentCall<'a>,
        ) -> BoxFuture<'a, Option<CompactAnswer>> {
            (self.0)(req)
        }
    }

    pub(crate) fn script(
        registry: &ToolRegistry,
        answer: impl Fn(AgentSlot, &Value) -> Verdict + Send + Sync + 'static,
    ) -> Seen {
        let seen = Seen::default();
        registry.set_agent_hook(ScriptedHook {
            answer: Box::new(answer),
            seen: Arc::clone(&seen),
        });
        seen
    }

    pub(crate) fn script_compact(
        registry: &ToolRegistry,
        compact: impl Fn(CompactJob) -> BoxFuture<'static, Option<CompactAnswer>>
        + Send
        + Sync
        + 'static,
    ) {
        registry.set_agent_hook(CompactHook(Box::new(compact)));
    }
}
