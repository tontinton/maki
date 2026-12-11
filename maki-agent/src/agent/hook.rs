//! Slots the agent loop fires itself, at moments only the loop can see: a user
//! message arriving, a run about to stop, a compaction about to start. They
//! keep the contract of [`crate::tools::hook`], so a plugin author only learns
//! one: a table replaces the value, nothing leaves it alone, and `nil, reason`
//! stops where stopping makes sense.

use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use maki_providers::{CompactionMark, Message, Model, estimate_message_tokens};
use maki_storage::id::SessionRef;
use serde_json::Value;
use tokio::sync::oneshot;

use super::compaction::CompactReason;
use crate::cancel::CancelToken;
use crate::tools::ToolRegistry;
use crate::tools::hook::{Verdict, bounded};
use crate::tools::registry::BoxFuture;

/// A layer may shell out before it decides, but the user is waiting on every
/// one of these. Past this the loop moves on without it. `agent.compact`
/// layers share it as a clock that stops while the host writes the summary.
pub(super) const AGENT_CHAIN_MAX: Duration = Duration::from_secs(30);
const EMPTY_RESULT: &str = "an empty result would drop the messages it replaces";
const OVER_BUDGET: &str = "the result is over req.budget";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum AgentSlot {
    UserMessage,
    /// The model ended its turn without calling a tool.
    Stop,
    CompactBefore,
    /// Picks which tool results the summarizer reads collapsed.
    CompactPrepare,
    /// Produces the compaction. Its layers share [`AGENT_CHAIN_MAX`] of their
    /// own time, and the summary they wait on, which takes minutes, is not
    /// counted.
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

    /// Default: no answer, so the host writes its own summary. Messages a
    /// layer wrote have passed [`CompactJob::admit`]. maki's own summary,
    /// passed up as served, is never measured.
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
    /// The head the last compaction wrote, already dropped when it reaches
    /// past `summarized`. The chain hands it only to the layer of its plugin.
    pub previous: Option<CompactionMark>,
    /// Tokens a result may take and still leave the next prompt under
    /// `usable`, measured against the frame the landing installs. `None` when
    /// the carried part and that frame alone reach it: then no size can
    /// refuse a result, since none would fit.
    pub budget: Option<u32>,
    pub link: Arc<CompactLink>,
}

impl CompactJob {
    pub fn carried(&self) -> usize {
        self.transcript.len() - self.summarized
    }

    /// The one rule every answer meets, checked once per layer: non-empty
    /// unless nothing was replaced, and within `budget`.
    pub fn admit(&self, result: &CompactResult) -> Result<(), String> {
        if result.messages.is_empty() && self.summarized > 0 {
            return Err(EMPTY_RESULT.into());
        }
        let Some(budget) = self.budget else {
            return Ok(());
        };
        let tokens = estimate_message_tokens(&result.messages);
        if tokens > budget {
            return Err(format!("{OVER_BUDGET}: {tokens} > {budget} tokens"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum SummaryMode {
    #[default]
    Summary,
    /// Sent as the session's next turn on its live prefix, so a warm prompt
    /// cache covers most of it.
    Fork,
}

impl SummaryMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Fork => "fork",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::Summary, Self::Fork]
            .into_iter()
            .find(|mode| mode.as_str() == text)
    }
}

/// One entry of a message list a layer handed back. A message the chain gave
/// out comes back by identity, never compared by value, so coverage and the
/// fork's cached prefix are plain indices and nothing is lost in the trip
/// through Lua.
#[derive(Clone, Debug, PartialEq)]
pub enum Given {
    /// `transcript[i]`, verbatim, thinking and all.
    Transcript(usize),
    /// A message the layer built or edited, checked and stripped of thinking
    /// by [`resolve_given`](super::resolve_given).
    New(Message),
}

/// What the host's own summary is asked with. `None` keeps the host default.
#[derive(Clone, Debug, Default)]
pub struct SummaryInputs {
    pub system: Option<String>,
    /// The whole prompt but for the lines of `instructions` it does not
    /// place, see [`Self::placed_instructions`].
    pub prompt: Option<String>,
    pub instructions: Option<String>,
    /// What the summary reads instead of `transcript[..summarized]`.
    pub input: Option<Vec<Given>>,
    pub mode: SummaryMode,
    /// The instructions the owners of `prompt` read, and so placed in it
    /// themselves. The host appends every other line of `instructions` after
    /// `prompt`, and all of them after its own fallback, so no layer can drop
    /// the user's words by forgetting them, nor have them twice.
    pub placed_instructions: Option<String>,
}

impl SummaryInputs {
    /// Whether this reads all of `transcript[..summarized]`: `input` is unset,
    /// or holds every `Transcript(0..summarized)` in order, whatever new
    /// messages stand around them.
    pub fn covers_whole(&self, summarized: usize) -> bool {
        self.input.as_ref().is_none_or(|input| {
            input
                .iter()
                .filter_map(|given| match given {
                    Given::Transcript(index) => Some(*index),
                    Given::New(_) => None,
                })
                .eq(0..summarized)
        })
    }

    /// How many leading entries of `input` are `Transcript(j)` at position
    /// `j`, all `summarized` when `input` is unset. A fork keeps the cache
    /// exactly that far.
    pub fn kept_prefix(&self, summarized: usize) -> usize {
        self.input.as_ref().map_or(summarized, |input| {
            input
                .iter()
                .enumerate()
                .take_while(|(at, given)| matches!(given, Given::Transcript(index) if index == at))
                .count()
        })
    }

    /// The same request over the whole replaced part, for when a layer that
    /// narrowed `input` failed to write the rest.
    pub fn widened(self) -> Self {
        Self {
            input: None,
            ..self
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactResult {
    /// Replaces `transcript[..summarized]`.
    pub messages: Vec<Message>,
    pub summary: String,
    /// What the model is told to go on with when nothing is carried.
    pub resume: Option<String>,
}

/// What the chain stands on when it ends.
pub struct CompactAnswer {
    pub result: CompactResult,
    /// The layer credited with the result, for changing its messages or its
    /// summary. `None` when it is maki's own summary passed up unchanged.
    pub plugin: Option<Arc<str>>,
    /// The layer that wrote `result.messages`, `None` for maki's own. The
    /// head it lands as is handed back as `req.previous` to it alone.
    pub author: Option<Arc<str>>,
}

/// The host's summary as served to the bottom of the chain.
#[derive(Clone, Debug, PartialEq)]
pub struct Served {
    pub result: CompactResult,
    /// The route that ran, which may be a summary where a fork was asked.
    pub mode: SummaryMode,
    /// What the summary request read, the size the session had before.
    pub input_tokens: u32,
}

pub struct SummaryCall {
    pub inputs: SummaryInputs,
    pub reply: oneshot::Sender<Result<Served, String>>,
}

/// Shared by the agent and one firing of the chain, so it holds no Lua and
/// may drop anywhere. The bottom of the chain asks for the summary through
/// it once.
pub struct CompactLink {
    door: Mutex<Option<oneshot::Sender<SummaryCall>>>,
    /// The last inputs a layer passed down, already validated, so a host that
    /// summarizes after the chain failed asks what the layers asked.
    asked: Mutex<Option<SummaryInputs>>,
}

impl CompactLink {
    pub fn new() -> (Arc<Self>, oneshot::Receiver<SummaryCall>) {
        let (door, calls) = oneshot::channel();
        let link = Self {
            door: Mutex::new(Some(door)),
            asked: Mutex::new(None),
        };
        (Arc::new(link), calls)
    }

    /// `None` once used.
    pub fn open(&self, inputs: SummaryInputs) -> Option<oneshot::Receiver<Result<Served, String>>> {
        let door = self
            .door
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let (reply, answer) = oneshot::channel();
        door.send(SummaryCall { inputs, reply }).ok()?;
        Some(answer)
    }

    /// Called at every `prev` a layer makes, once its arguments passed.
    pub fn note_asked(&self, inputs: &SummaryInputs) {
        *self.asked.lock().unwrap_or_else(PoisonError::into_inner) = Some(inputs.clone());
    }

    pub fn asked(&self) -> Option<SummaryInputs> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const TEXT: &str = "a message";
    /// Far more than [`TINY_BUDGET`] allows.
    const LONG_TEXT_REPEATS: usize = 1_000;
    const TINY_BUDGET: u32 = 1;

    fn job(summarized: usize, budget: Option<u32>) -> CompactJob {
        CompactJob {
            reason: CompactReason::Manual,
            instructions: None,
            model: String::new(),
            usable: 0,
            window: 0,
            transcript: Arc::new(vec![Message::user(TEXT.into()); summarized]),
            summarized,
            previous: None,
            budget,
            link: CompactLink::new().0,
        }
    }

    fn result(messages: Vec<Message>) -> CompactResult {
        CompactResult {
            messages,
            summary: TEXT.into(),
            resume: None,
        }
    }

    #[test_case(1, None, Vec::new(), Some(EMPTY_RESULT) ; "empty_with_replaced")]
    #[test_case(0, Some(TINY_BUDGET), Vec::new(), None ; "empty_without_replaced")]
    #[test_case(1, Some(TINY_BUDGET), vec![Message::user(TEXT.repeat(LONG_TEXT_REPEATS))], Some(OVER_BUDGET) ; "over_budget")]
    #[test_case(1, None, vec![Message::user(TEXT.repeat(LONG_TEXT_REPEATS))], None ; "no_budget")]
    fn admit_has_one_rule(
        summarized: usize,
        budget: Option<u32>,
        messages: Vec<Message>,
        refusal: Option<&str>,
    ) {
        let verdict = job(summarized, budget).admit(&result(messages));
        match refusal {
            Some(refusal) => assert!(verdict.unwrap_err().starts_with(refusal)),
            None => verdict.unwrap(),
        }
    }

    #[test_case(None, 2, true ; "unset")]
    #[test_case(Some(vec![Given::Transcript(0), Given::Transcript(1)]), 2, true ; "whole")]
    #[test_case(Some(vec![Given::Transcript(0)]), 1, false ; "older_part")]
    #[test_case(Some(vec![Given::Transcript(0), Given::New(Message::user(TEXT.into()))]), 1, false ; "edited_tail")]
    #[test_case(Some(vec![Given::Transcript(1), Given::Transcript(0)]), 0, false ; "reordered")]
    #[test_case(Some(vec![Given::New(Message::user(TEXT.into())), Given::Transcript(0), Given::Transcript(1), Given::New(Message::user(TEXT.into()))]), 0, true ; "new_around_the_whole")]
    #[test_case(Some(vec![Given::Transcript(0), Given::Transcript(1), Given::Transcript(1)]), 2, false ; "repeated")]
    fn coverage_is_read_off_the_indices(input: Option<Vec<Given>>, kept: usize, whole: bool) {
        const SUMMARIZED: usize = 2;
        let inputs = SummaryInputs {
            input,
            ..SummaryInputs::default()
        };
        assert_eq!(inputs.kept_prefix(SUMMARIZED), kept);
        assert_eq!(inputs.covers_whole(SUMMARIZED), whole);
    }
}
