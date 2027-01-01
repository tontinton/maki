use std::collections::{HashMap, HashSet};
use std::env;
use std::future::pending;
use std::pin::pin;
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use maki_config::AgentConfig;
use maki_providers::provider::Provider;
use maki_providers::retry::RetryPolicy;
use maki_providers::{
    CompactionMark, ContentBlock, ContextGauge, IMAGE_PLACEHOLDER, Message, Model, RequestOptions,
    Role, StopReason, estimate_message_tokens, estimate_prompt_tokens,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until};
use tracing::{info, warn};

use super::call_ids::CallIds;
use super::frame::{NewFrame, RunContextBuilder, new_frame};
use super::history::{
    History, SentPrefix, UNAVAILABLE_RESULT, close_dangling_tool_calls,
    remove_orphaned_tool_results, stamp_new, strip_thinking,
};
use super::hook::{
    AGENT_CHAIN_MAX, AgentHooks, AgentSlot, CompactAnswer, CompactJob, CompactLink, CompactResult,
    Served, SummaryCall, SummaryInputs, SummaryMode,
};
use super::streaming::{
    Answered, OutputBudget, StreamError, StreamRequest, min_output, stream_with_retry,
};
use super::transcript::resolve_given;
use crate::mcp::McpSession;
use crate::tools::hook::Verdict;
use crate::tools::registry::BoxFuture;
use crate::tools::truncate_bytes;
use crate::{
    AgentError, AgentEvent, CompactRequest, DoneReason, EventSender, RunLedger, SessionMailbox,
    SteerKind, TurnCompleteEvent,
};

/// Used only when no `agent.compact` layer brings its own words, so they stay
/// short and name no tool a user may have turned off.
const FALLBACK_SYSTEM: &str = "You summarize a conversation between a user and an AI coding agent, so the agent can carry on from the summary alone. Respond with text only. Do not call any tools. Produce the summary as your response.";
const FALLBACK_PROMPT: &str = "Summarize the conversation so far: the goal, what was done, the current state, and the next steps. Keep file paths, names, and decisions exact.";
pub(super) const FALLBACK_RESUME: &str = "Continue if you have next steps, or stop and ask for clarification if you are unsure how to proceed.";
const SUMMARY_QUESTION: &str = "What did we do so far?";
const ADDITIONAL_INSTRUCTIONS: &str = "\n\nAdditional instructions:\n";
const FORK_TEXT_ONLY: &str = "Reply with text only and call no tools. They are listed only so this request shares the session's prompt cache.";
const TOOL_RESULT_PLACEHOLDER: &str = "[tool result]";
/// How much of the newest tool output survives a compaction verbatim. This
/// used to be a count, which kept three huge results and threw away thirty
/// cheap ones, so one giant MCP dump could sit in the protected tail and blow
/// the window on every retry.
const RECENT_TOOL_RESULT_BUDGET: usize = 64 * 1024;
/// A summary runs to a few thousand tokens. Giving compaction the full turn
/// budget would reserve tens of thousands it cannot use, on the one request
/// already sent under the most context pressure a session ever sees.
const SUMMARY_OUTPUT_BUDGET: u32 = 16_384;
/// Ceiling on everything [`reserved`] holds back, as a share of the window.
///
/// The floor under a reservation is a fixed token count and the buffer can be
/// written as one, so on a small window either can reach the whole context. A
/// reservation that large leaves no usable window at all: every turn reads as
/// an overflow, and compaction cannot get under a threshold of zero, so a
/// llama.cpp server started with `n_ctx 4096` summarized itself before every
/// single turn.
const MAX_RESERVED_PERCENT: u32 = 50;
/// Ceiling on the kept tail, as a share of `usable`. A tail that eats the room
/// on a small window keeps the next prompt over the threshold, so every turn
/// reads as a new compaction.
const MAX_TAIL_PERCENT: u32 = 25;
/// The synthetic user message between the summary and an assistant-led tail,
/// keeping the roles alternating after the head's assistant message.
const TAIL_BRIDGE: &str = "Here are the most recent messages, kept verbatim:";
/// A layer only needs a taste of each result to judge it. Shipping a 40 KB
/// build log to Lua for every result of a long session would cost more than
/// the layer saves. `bytes` still tells the full size.
const PREPARE_TEXT_MAX: usize = 4 * 1024;
/// Overflow pruning and the empty and cut summary retries share this budget.
const MAX_SUMMARY_ATTEMPTS: u32 = 3;
const SHORTER_SUMMARY: &str = "\n\nYour last summary ran past its output limit. Write a shorter one and keep where the work stands now.";
const TEXT_ONLY_SUMMARY: &str = "You called a tool. Tool calls are not allowed here. Respond with a text summary only, no tool calls.";
const TOOL_CALL_REFUSED: &str = "Error: tool calls are not allowed in a summary request.";

pub(super) const FIELD_SKIP: &str = "skip";
const FIELD_REASON: &str = "reason";
const FIELD_INSTRUCTIONS: &str = "instructions";
pub(super) const FIELD_CONTINUE: &str = "continue";
pub(super) const FIELD_DEFER: &str = "defer";
const FIELD_COLLAPSE: &str = "collapse";

/// What a summary request offers the model: nothing, so it can only write.
static NO_TOOLS: Value = Value::Array(Vec::new());

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompactReason {
    Auto,
    /// The provider already refused the prompt as too long. Compaction is the
    /// only way out, so a layer cannot skip this one.
    Overflow,
    Manual,
    /// A plugin asked through `maki.session.request_compact`. Hooks get it as
    /// its own reason so a layer honoring user intent can tell it from a
    /// typed `/compact`.
    Requested,
}

impl CompactReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Overflow => "overflow",
            Self::Manual => "manual",
            Self::Requested => "requested",
        }
    }
}

/// Why a compaction runs, with what its asker brought. Policy reads this and
/// nothing else: who may skip, who may defer and how, who is announced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactTrigger {
    /// The gauge crossed the threshold.
    Auto,
    /// The provider refused the prompt as too long. Compaction is the only
    /// way out, so it is never skipped or deferred.
    Overflow,
    /// A host `/compact`, with the user's words.
    Manual(Option<String>),
    /// A plugin's `maki.session.request_compact`. It carries its own defer
    /// bit, so a request deferred once is compacted at the next gate.
    Requested(CompactRequest),
}

impl CompactTrigger {
    pub fn reason(&self) -> CompactReason {
        match self {
            Self::Auto => CompactReason::Auto,
            Self::Overflow => CompactReason::Overflow,
            Self::Manual(_) => CompactReason::Manual,
            Self::Requested(_) => CompactReason::Requested,
        }
    }

    /// The asker's own words, merged after the configured ones.
    pub(super) fn instructions(&self) -> Option<&str> {
        match self {
            Self::Manual(instructions) => instructions.as_deref(),
            Self::Requested(request) => request.instructions.as_deref(),
            Self::Auto | Self::Overflow => None,
        }
    }

    pub(super) fn skippable(&self) -> bool {
        !matches!(self, Self::Overflow)
    }

    /// Auto and overflow, the ones nobody asked for, are announced with
    /// `AutoCompacting`.
    pub(super) fn announces(&self) -> bool {
        matches!(self, Self::Auto | Self::Overflow)
    }

    /// Auto: once per gauge. Requested: once per request, and only with a
    /// `requeue` mailbox to put it back in, which an idle compaction and a
    /// task child never pass. Both need room for the turn that saves first,
    /// or the next request would overflow instead of landing the compaction.
    pub(super) fn can_defer(
        &self,
        gauge: &ContextGauge,
        model: &Model,
        requeue: Option<&SessionMailbox>,
    ) -> bool {
        let licensed = match self {
            Self::Auto => !gauge.defer_used(),
            Self::Requested(request) => !request.deferred && requeue.is_some(),
            Self::Overflow | Self::Manual(_) => false,
        };
        licensed
            && u64::from(gauge.size()) + u64::from(min_output(model))
                <= u64::from(model.context_window)
    }

    /// Auto spends the gauge's one defer, recording the `usable` budget it was
    /// spent under. Requested goes back to `requeue` with `deferred` set.
    pub(super) fn defer(
        self,
        gauge: &mut ContextGauge,
        requeue: Option<&SessionMailbox>,
        usable: u32,
    ) {
        match self {
            Self::Auto => gauge.mark_deferred(usable),
            Self::Requested(request) => {
                if let Some(mailbox) = requeue {
                    mailbox.requeue_compact(CompactRequest {
                        deferred: true,
                        ..request
                    });
                }
            }
            Self::Overflow | Self::Manual(_) => {}
        }
    }
}

/// Both strings go on top of the configured ones and never replace them, so a
/// plugin cannot quietly drop what the user put in config.
pub(super) struct CompactSteer {
    pub reason: CompactReason,
    /// The configured instructions, then the `/compact` request's own words,
    /// then the layer's.
    pub instructions: Option<String>,
    pub continue_text: Option<String>,
}

#[cfg(test)]
impl CompactSteer {
    pub(super) fn manual() -> Self {
        Self {
            reason: CompactReason::Manual,
            instructions: None,
            continue_text: None,
        }
    }
}

fn join_lines<'a>(parts: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    let joined = parts
        .into_iter()
        .filter_map(normalize)
        .collect::<Vec<_>>()
        .join("\n");
    (!joined.is_empty()).then_some(joined)
}

/// `agent.stop` and `agent.compact.before` both resume the run with it.
pub(super) fn continue_text(value: &Value) -> Option<&str> {
    normalize(value.get(FIELD_CONTINUE).and_then(Value::as_str))
}

/// What a layer settled on for a compaction.
pub(super) enum CompactionPlan {
    /// The compaction is skipped. The gauge stays where it was, so an
    /// automatic one simply asks again before the next turn.
    Skipped,
    /// The layer bought the transcript one turn: the nudge is the model's
    /// next message and the ask after that turn is granted.
    Deferred(String),
    Proceed(CompactSteer),
}

/// `can_defer` comes from [`CompactTrigger::can_defer`].
pub(super) async fn steer_compaction(
    hooks: &AgentHooks<'_>,
    config: &AgentConfig,
    trigger: &CompactTrigger,
    can_defer: bool,
) -> CompactionPlan {
    let reason = trigger.reason();
    let request = trigger.instructions();
    let verdict = hooks
        .fire(AgentSlot::CompactBefore, || {
            json!({
                FIELD_REASON: reason.as_str(),
                "context_size": hooks.context_size,
                "usable": usable(hooks.model, config),
                "request_instructions": request,
            })
        })
        .await;
    let (skip, added, continue_with, defer) = match &verdict {
        Verdict::Replaced(value) => (
            value
                .get(FIELD_SKIP)
                .and_then(Value::as_bool)
                .unwrap_or(false),
            value.get(FIELD_INSTRUCTIONS).and_then(Value::as_str),
            continue_text(value),
            normalize(value.get(FIELD_DEFER).and_then(Value::as_str)),
        ),
        Verdict::Denied(why) => {
            info!(reason = %why, "agent.compact.before asked to skip");
            (true, None, None, None)
        }
        Verdict::Unchanged | Verdict::Ask { .. } => (false, None, None, None),
    };
    // A defer is one turn, so it works the same in a task child as in main.
    if can_defer && let Some(nudge) = defer {
        info!("agent.compact.before deferred the compaction");
        return CompactionPlan::Deferred(nudge.to_owned());
    }
    if skip && trigger.skippable() {
        info!(
            reason = reason.as_str(),
            "agent.compact.before skipped the compaction"
        );
        return CompactionPlan::Skipped;
    }
    CompactionPlan::Proceed(CompactSteer {
        reason,
        instructions: join_lines([config.compaction_instructions.as_deref(), request, added]),
        continue_text: continue_with.map(str::to_owned),
    })
}

fn percent_of(tokens: u32, percent: u32) -> u32 {
    (u64::from(tokens) * u64::from(percent) / 100) as u32
}

fn normalize(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|t| !t.is_empty())
}

fn saturate(tokens: u64) -> u32 {
    tokens.min(u64::from(u32::MAX)) as u32
}

/// The instruction lines follow the prompt, but for those it already holds,
/// so a layer that placed them has them once and one that did not loses none.
/// maki's own prompt takes them all.
fn summary_prompt(inputs: &SummaryInputs) -> String {
    let instructions = inputs.instructions.as_deref();
    let (prompt, extra) = match inputs.prompt.as_deref() {
        Some(prompt) => (prompt, instructions.map(|text| unplaced(text, prompt))),
        None => (FALLBACK_PROMPT, instructions.map(str::to_owned)),
    };
    match normalize(extra.as_deref()) {
        Some(extra) => format!("{prompt}{ADDITIONAL_INSTRUCTIONS}{extra}"),
        None => prompt.to_owned(),
    }
}

/// The non-blank lines of `instructions` that `prompt` does not contain,
/// joined as they stood.
fn unplaced(instructions: &str, prompt: &str) -> String {
    instructions
        .lines()
        .filter(|&line| normalize(Some(line)).is_some_and(|line| !prompt.contains(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn continue_message(resume: &str, added: Option<&str>) -> String {
    match added {
        Some(extra) => format!("{resume}\n\n{extra}"),
        None => resume.to_owned(),
    }
}

/// What lands, and what it paid for.
struct Chosen {
    answer: CompactAnswer,
    /// What the summary request read, `None` when none was paid for, so the
    /// size reported before counts no other request.
    input_tokens: Option<u32>,
}

impl Chosen {
    fn served(served: Served) -> Self {
        Self {
            answer: CompactAnswer {
                result: served.result,
                plugin: None,
                author: None,
            },
            input_tokens: Some(served.input_tokens),
        }
    }
}

/// What a compaction produced, before anything of the session changed.
pub(super) struct Compacted {
    chosen: Chosen,
    /// `history[..summarized]` is what the result replaces.
    summarized: usize,
    /// The last `carry_len` messages are input no turn has answered yet.
    carry_len: usize,
    duration: Duration,
}

/// What follows a landing, which decides the message the transcript ends on.
pub(super) enum After {
    /// A run goes on: with nothing carried the model is told to resume.
    Run,
    /// Nothing answers until the user does.
    Idle,
}

/// What a landing leaves its caller. The events go out only after the
/// session is whole again, so a closed channel can never leave it without
/// its frame.
pub(super) struct Landed {
    /// Messages ahead of the kept tail and the carried input: the result,
    /// then the post-compaction instructions. A rollback goes back this far.
    pub lead: usize,
    /// Where input no turn has answered starts: past the kept tail, which
    /// the next request puts in front of the model, so a later compaction
    /// may summarize it. The carried input ahead of it stays carried until
    /// a turn answers it.
    pub carry_from: usize,
    continued: Option<String>,
    done: AgentEvent,
}

impl Landed {
    pub(super) fn announce(self, event_tx: &EventSender) -> Result<(), AgentError> {
        if let Some(text) = self.continued {
            event_tx.send(AgentEvent::Steered {
                kind: SteerKind::CompactContinued,
                text,
                item: None,
            })?;
        }
        event_tx.send(self.done)
    }
}

/// What one compaction replaces: `history[..summarized]`.
struct Replaced<'a> {
    history: &'a History,
    summarized: usize,
    reason: CompactReason,
}

impl Replaced<'_> {
    /// What the summary asked with `inputs` reads.
    fn read(&self, inputs: &SummaryInputs) -> Result<Vec<Message>, AgentError> {
        let transcript = self.history.as_slice();
        match &inputs.input {
            None => Ok(transcript[..self.summarized].to_vec()),
            Some(given) => {
                resolve_given(transcript, given.clone()).map_err(|error| AgentError::Config {
                    message: error.to_string(),
                })
            }
        }
    }
}

/// The index where a verbatim tail may begin: walk backwards from the newest
/// message until `keep` tokens are covered, then snap forward to the first
/// message that can open the kept region. The message that pushes the walk
/// past `keep` is left out, so one large message cannot make the tail
/// outgrow the budget. A `keep` of 0, a budget over the whole transcript, or
/// a window with no seam leaves no tail and keeps the old behavior.
fn recent_cut(transcript: &[Message], keep: u32) -> usize {
    if keep == 0 {
        return transcript.len();
    }
    let mut spent: u32 = 0;
    let mut walked = transcript.len();
    for (at, message) in transcript.iter().enumerate().rev() {
        spent = spent.saturating_add(estimate_message_tokens(slice::from_ref(message)));
        walked = at;
        if spent >= keep {
            break;
        }
    }
    // A tail covering the whole transcript would only add a summary on top of
    // the history it summarizes.
    if walked == 0 {
        return transcript.len();
    }
    // The crossing message can be far larger than the room the walk had
    // left. When it pushed the walk past `keep`, the search starts after it,
    // so the tail stays under the budget.
    let from = if spent > keep { walked + 1 } else { walked };
    // A window of nothing but tool results has no seam and keeps no tail.
    (from..transcript.len())
        .find(|&at| opens_segment(&transcript[at]))
        .unwrap_or(transcript.len())
}

/// Whether a message can open the kept region: any message but a tool result
/// or host bookkeeping. A result at the seam would lose its call to the
/// summary, and an assistant message is fine because the head's bridge restores
/// the alternation. Context updates are dropped from the carried part anyway,
/// and a synthetic nudge at the seam would open the tail with it.
fn opens_segment(message: &Message) -> bool {
    !message.is_context_update()
        && message.display_text.as_deref() != Some("")
        && !message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// The tail budget for this compaction: none on an overflow, which must dig the
/// session out, and never more than a share of the room, so a small window does
/// not keep a tail that eats it.
fn tail_budget(steer: &CompactSteer, usable: u32, config: &AgentConfig) -> u32 {
    if steer.reason == CompactReason::Overflow {
        return 0;
    }
    config
        .compaction_keep_recent
        .min(percent_of(usable, MAX_TAIL_PERCENT))
}

/// Runs the `agent.compact` chain, or the host's own summary, over the head
/// of `history`, and changes nothing: [`land`] installs the result.
///
/// The tail held out of the summary is the newer of two protections: the last
/// `carry_len` messages, so input no turn has answered yet survives verbatim,
/// and the recent window `config.compaction_keep_recent` covers, so the model
/// keeps the last messages for context.
///
/// `frame` is the frame the landing will install, so a result is measured
/// against the prompt it will really go out under.
pub(super) async fn compact_history(
    summarizer: &Summarizer<'_>,
    history: &History,
    steer: &CompactSteer,
    carry_len: usize,
    frame: &NewFrame,
    config: &AgentConfig,
) -> Result<Compacted, AgentError> {
    let started = Instant::now();
    summarizer.event_tx.send(AgentEvent::CompactionStarted)?;
    let session_model = summarizer.hooks.model;
    let transcript = Arc::clone(&history.snapshot().messages);
    let usable = usable(session_model, config);
    let summarized = recent_cut(&transcript, tail_budget(steer, usable, config))
        .min(transcript.len().saturating_sub(carry_len));
    let (link, calls) = CompactLink::new();
    let job = CompactJob {
        reason: steer.reason,
        instructions: steer.instructions.clone(),
        model: summarizer.model.spec(),
        usable,
        window: session_model.context_window,
        budget: result_budget(usable, frame, &transcript[summarized..], config),
        previous: history
            .previous()
            .filter(|previous| previous.len <= summarized),
        transcript,
        summarized,
        link,
    };
    let replaced = Replaced {
        history,
        summarized,
        reason: steer.reason,
    };
    let chosen = summarizer.produce(job, calls, &replaced).await?;
    let duration = started.elapsed();
    info!(
        model = %summarizer.model.id,
        duration_ms = duration.as_millis() as u64,
        plugin = chosen.answer.plugin.as_deref(),
        author = chosen.answer.author.as_deref(),
        summarized,
        input_tokens = chosen.input_tokens,
        "compaction produced"
    );
    Ok(Compacted {
        chosen,
        summarized,
        carry_len,
        duration,
    })
}

/// Tokens a result may take and still leave the next prompt, `frame` with
/// `carried` and the post-compaction instructions, under `usable`. `None`
/// when those alone reach it.
fn result_budget(
    usable: u32,
    frame: &NewFrame,
    carried: &[Message],
    config: &AgentConfig,
) -> Option<u32> {
    let post = normalize(config.post_compaction_instructions.as_deref())
        .map(|text| Message::synthetic(text.to_owned()));
    let kept = estimate_prompt_tokens(
        carried,
        frame.stored.prefix().unwrap_or_default(),
        &frame.live.wire,
    )
    .saturating_add(estimate_message_tokens(post.as_slice()));
    usable.checked_sub(kept).filter(|&left| left > 0)
}

/// The one install of a compaction, idle or mid-run, in a single step:
/// the rebuilt transcript goes in with `frame`, the gauge starts over, and
/// the request queued in `mailbox` is settled, since this landing answers
/// it. The mark names who wrote the messages, so `req.previous` goes back
/// to them, while `CompactionDone` names who gets the credit.
#[allow(clippy::too_many_arguments)]
pub(super) fn land(
    history: &mut History,
    gauge: &mut ContextGauge,
    frame: NewFrame,
    compacted: Compacted,
    continue_text: Option<String>,
    after: After,
    mailbox: Option<&SessionMailbox>,
    config: &AgentConfig,
    model: &Model,
) -> Landed {
    let Compacted {
        chosen:
            Chosen {
                answer:
                    CompactAnswer {
                        result,
                        plugin,
                        author,
                    },
                input_tokens,
            },
        summarized,
        carry_len,
        duration,
    } = compacted;
    let old = history.as_slice();
    let (mut messages, lead) = rebuild_history(
        result.messages,
        old,
        summarized,
        config.post_compaction_instructions.as_deref(),
        author.as_deref(),
    );
    let unanswered = &old[old.len().saturating_sub(carry_len)..];
    let carry_from = rebuilt_start(unanswered, &messages, lead);
    let prompt_start = rebuilt_start(history.since_prompt(), &messages, lead);
    // An unanswered prompt says what to do next better than the generic
    // nudge, so it stands in for it. A layer's own words still go in. A kept
    // tail is no longer carried input, so the resume lands beside it.
    let tail = match after {
        After::Run if messages.len() == carry_from => Some(continue_message(
            result.resume.as_deref().unwrap_or(FALLBACK_RESUME),
            continue_text.as_deref(),
        )),
        After::Run | After::Idle => continue_text.clone(),
    };
    messages.extend(tail.map(|text| stamp_new(Message::synthetic(text))));
    // The summariser read a subset of the session's prompt, so its own count
    // is a floor on the size before, and the only number a gauge that has not
    // seen a turn yet can offer.
    let context_size_before = gauge.size().max(input_tokens.unwrap_or(0));
    history.restart(messages, frame, prompt_start);
    // The measurement the gauge holds describes the transcript that was just
    // summarized away, so what is left is all it may count.
    if let Some((system, tools)) = history.request_prefix() {
        gauge.reset(history.as_slice(), system, tools);
    }
    if let Some(mailbox) = mailbox {
        mailbox.settle_compact();
    }
    Landed {
        lead,
        carry_from,
        continued: continue_text,
        done: AgentEvent::CompactionDone {
            context_size_before,
            context_size_after: gauge.size(),
            context_window: model.context_window,
            summary: result.summary,
            duration_ms: duration.as_millis() as u64,
            plugin: plugin.map(|plugin| plugin.to_string()),
        },
    }
}

/// What the host's own summary needs, borrowed for the length of one
/// compaction. Built with named fields, because swapping the two providers
/// would still compile.
pub(super) struct Summarizer<'a> {
    /// Writes a summary, with `model`.
    pub provider: &'a dyn Provider,
    pub model: &'a Model,
    /// Serves the session's own model in `hooks`, for a fork.
    pub session_provider: &'a dyn Provider,
    pub event_tx: &'a EventSender,
    pub hooks: &'a AgentHooks<'a>,
    pub retry: RetryPolicy,
    /// Bills every request, whether its summary lands or not.
    pub ledger: &'a RunLedger,
}

/// Where the summary the chain asked for stands.
enum Door<'a> {
    Never,
    Serving {
        /// It reads the whole replaced part.
        whole: bool,
        /// Dropped unfinished once the chain answers without it.
        summary: BoxFuture<'a, Result<Served, AgentError>>,
    },
    Served {
        result: Result<Served, AgentError>,
        whole: bool,
    },
}

impl Door<'_> {
    /// Holds the summary once it is written. Pending unless one is being
    /// written.
    async fn settle(&mut self) {
        let Self::Serving { whole, summary } = self else {
            return pending().await;
        };
        let whole = *whole;
        let result = summary.as_mut().await;
        *self = Self::Served { result, whole };
    }
}

/// What a chain's ending leaves the host to do.
enum Resolution<'a> {
    Use(Chosen),
    /// The summary over the whole part is still being written, and it is
    /// what lands.
    AwaitServing(BoxFuture<'a, Result<Served, AgentError>>),
    /// The host writes its own over the whole part.
    Summarize(SummaryInputs),
    Fail(AgentError),
}

/// The chain's answer wins. Without one, a served summary that failed fails
/// the compaction, whether or not it covered the whole part: a retry over the
/// whole part asks for more and would pay twice. One served over the whole
/// part is used, paid once. A successful one over less than the whole, as a
/// layer keeping recent turns asks for, never lands alone: the host writes it
/// again over the whole part, as the layers last asked, since paying twice
/// beats losing the turns it left out.
fn resolve<'a>(
    answer: Option<CompactAnswer>,
    door: Door<'a>,
    asked: Option<SummaryInputs>,
    instructions: Option<String>,
) -> Resolution<'a> {
    if let Some(answer) = answer {
        let input_tokens = match &door {
            Door::Served {
                result: Ok(served), ..
            } => Some(served.input_tokens),
            _ => None,
        };
        return Resolution::Use(Chosen {
            answer,
            input_tokens,
        });
    }
    match door {
        Door::Serving {
            whole: true,
            summary,
        } => Resolution::AwaitServing(summary),
        Door::Served {
            result: Err(error), ..
        } => Resolution::Fail(error),
        Door::Served {
            result: Ok(served),
            whole: true,
        } => Resolution::Use(Chosen::served(served)),
        Door::Never | Door::Serving { whole: false, .. } | Door::Served { whole: false, .. } => {
            Resolution::Summarize(asked.map_or_else(
                || SummaryInputs {
                    instructions,
                    ..SummaryInputs::default()
                },
                SummaryInputs::widened,
            ))
        }
    }
}

/// The time `agent.compact` layers have. It runs while they do and stops
/// while the host writes the summary they wait on, which may take minutes.
struct LayerClock {
    left: Duration,
    since: Option<Instant>,
}

impl LayerClock {
    fn start() -> Self {
        Self {
            left: AGENT_CHAIN_MAX,
            since: Some(Instant::now()),
        }
    }

    fn pause(&mut self) {
        if let Some(since) = self.since.take() {
            self.left = self.left.saturating_sub(since.elapsed());
        }
    }

    fn resume(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }

    async fn lapsed(&self) {
        match self.since {
            Some(since) => sleep_until(since + self.left).await,
            None => pending().await,
        }
    }
}

/// How the summary is asked for.
enum Route<'a> {
    /// The summary model, under the layer's system or maki's own.
    Summary {
        system: &'a str,
        /// A summary still cut after the shorter retry lands, unless it came
        /// from `/compact`, where the user sees the failure. Failing would keep
        /// the history over the threshold, so every next prompt would pay for
        /// the same cut summary again.
        lands_cut: bool,
    },
    /// The session's next turn on its live prefix, which a warm prompt cache
    /// holds.
    Fork(SentPrefix<'a>),
}

impl Route<'_> {
    fn mode(&self) -> SummaryMode {
        match self {
            Self::Summary { .. } => SummaryMode::Summary,
            Self::Fork(_) => SummaryMode::Fork,
        }
    }
}

/// Why a summary attempt cannot be used.
#[derive(Debug)]
enum SummaryFault {
    Empty,
    /// Cut at the full output budget, so it may end before the state the
    /// session goes on from.
    Truncated,
    /// A fork sees the session's tools and may still call one. Its text then
    /// only leads into the call, and asking again would most likely call
    /// again.
    CalledTools,
    /// The prompt left the answer too little room: the server refused it as
    /// too long, or the summary was cut at an output budget the window
    /// squeezed. A smaller prompt is the cure.
    NoRoom(AgentError),
}

impl From<SummaryFault> for AgentError {
    fn from(fault: SummaryFault) -> Self {
        match fault {
            SummaryFault::Empty | SummaryFault::CalledTools => Self::EmptySummary,
            SummaryFault::Truncated => Self::TruncatedSummary,
            SummaryFault::NoRoom(error) => error,
        }
    }
}

impl Summarizer<'_> {
    /// Runs the chain and serves its bottom layer the host's summary, once.
    /// The layers' own time is bounded by [`AGENT_CHAIN_MAX`], the summary's
    /// is not. Past it the chain is dropped, which ends its Lua run, and the
    /// host resolves as if it answered nothing.
    async fn produce<'s>(
        &'s self,
        job: CompactJob,
        calls: oneshot::Receiver<SummaryCall>,
        replaced: &'s Replaced<'s>,
    ) -> Result<Chosen, AgentError> {
        let link = Arc::clone(&job.link);
        let instructions = job.instructions.clone();
        let (answer, door) = {
            let mut chain = pin!(self.hooks.compact(job));
            // The link dropping uncalled says nothing the chain's own end
            // does not.
            let mut calls = pin!(async move {
                match calls.await {
                    Ok(call) => call,
                    Err(_) => pending().await,
                }
            });
            let mut door = Door::Never;
            let mut clock = LayerClock::start();
            let answer = loop {
                tokio::select! {
                    biased;
                    () = self.hooks.cancel.cancelled() => return Err(AgentError::Cancelled),
                    answer = &mut chain => break answer,
                    call = &mut calls, if matches!(door, Door::Never) => {
                        clock.pause();
                        door = Door::Serving {
                            whole: call.inputs.covers_whole(replaced.summarized),
                            summary: self.serve(replaced, call),
                        };
                    }
                    () = door.settle() => clock.resume(),
                    () = clock.lapsed() => {
                        warn!(
                            limit_ms = AGENT_CHAIN_MAX.as_millis() as u64,
                            "agent.compact layers ran out of time"
                        );
                        break None;
                    }
                }
            };
            (answer, door)
        };
        match resolve(answer, door, link.asked(), instructions) {
            Resolution::Use(chosen) => Ok(chosen),
            Resolution::AwaitServing(summary) => summary.await.map(Chosen::served),
            Resolution::Summarize(inputs) => {
                info!("no usable agent.compact answer, summarizing the whole part");
                self.summarize(replaced, &inputs).await.map(Chosen::served)
            }
            Resolution::Fail(error) => Err(error),
        }
    }

    /// Writes the summary a layer asked for and hands it down the link.
    fn serve<'s>(
        &'s self,
        replaced: &'s Replaced<'s>,
        call: SummaryCall,
    ) -> BoxFuture<'s, Result<Served, AgentError>> {
        Box::pin(async move {
            let SummaryCall { inputs, reply } = call;
            let result = self.summarize(replaced, &inputs).await;
            let _ = reply.send(
                result
                    .as_ref()
                    .map(Served::clone)
                    .map_err(ToString::to_string),
            );
            result
        })
    }

    /// The host's own summary, as a fork where [`Self::fork_prefix`] finds
    /// one pays. A fork only saves cost, so any failure but a cancel
    /// summarizes instead.
    async fn summarize(
        &self,
        replaced: &Replaced<'_>,
        inputs: &SummaryInputs,
    ) -> Result<Served, AgentError> {
        let read = replaced.read(inputs)?;
        let prompt = summary_prompt(inputs);
        if inputs.mode == SummaryMode::Fork {
            let messages = fork_messages(&read, &prompt);
            if let Some(live) = self.fork_prefix(replaced, inputs, &messages) {
                match self.request(&Route::Fork(live), messages).await {
                    result @ (Ok(_) | Err(AgentError::Cancelled)) => return result,
                    Err(error) => {
                        warn!(model = %self.hooks.model.id, %error, "fork failed, summarizing instead");
                    }
                }
            }
        }
        let route = Route::Summary {
            system: inputs.system.as_deref().unwrap_or(FALLBACK_SYSTEM),
            lands_cut: replaced.reason != CompactReason::Manual,
        };
        self.host_summary(read, &prompt, &route).await
    }

    /// The live prefix a fork would read from the prompt cache, only while
    /// the fork pays: the prefix did not just overflow, a request on this
    /// frame for this model was answered since the last rewrite, `inputs`
    /// extends exactly that request, its cache entry is still warm and
    /// cheaper than fresh input, and the replay fits the window.
    fn fork_prefix<'h>(
        &self,
        replaced: &Replaced<'h>,
        inputs: &SummaryInputs,
        messages: &[Message],
    ) -> Option<SentPrefix<'h>> {
        let model = self.hooks.model;
        let refused = |why: &str| {
            info!(why, "summarizing instead of forking");
            None
        };
        if replaced.reason == CompactReason::Overflow {
            return refused("the live prefix just overflowed");
        }
        let Some(live) = replaced.history.sent_prefix(model) else {
            return refused("nothing sent on the live prefix");
        };
        if inputs.kept_prefix(replaced.summarized) < live.messages_len {
            return refused("the input does not extend the last request");
        }
        let warm = self
            .session_provider
            .prompt_cache_ttl()
            .is_some_and(|ttl| live.at.elapsed() < ttl);
        if !warm {
            return refused("the prompt cache is cold");
        }
        if !model.pricing.discounts_cached_input() {
            return refused("cached input costs the full rate");
        }
        let replay = u64::from(estimate_prompt_tokens(messages, live.system, live.tools))
            + u64::from(live.output_budget);
        if replay > u64::from(model.context_window) {
            return refused("the replay does not fit the window");
        }
        Some(live)
    }

    /// Asks the summary model about a stripped, collapsed copy of `read`,
    /// which is pruned further on overflow.
    async fn host_summary(
        &self,
        mut messages: Vec<Message>,
        prompt: &str,
        route: &Route<'_>,
    ) -> Result<Served, AgentError> {
        pair_tool_calls(&mut messages);
        strip_images(&mut messages);
        strip_thinking(&mut messages);
        prepare_collapse(self.hooks, &mut messages, RECENT_TOOL_RESULT_BUDGET).await;
        messages.push(Message::user(prompt.to_owned()));
        self.request(route, messages).await
    }

    /// A summary retries once on an empty or cut answer and prunes a prompt
    /// that left the answer no room. A fork does neither, never waits on a retry
    /// and never shrinks its replayed budget: it has a summary to fall back
    /// on.
    async fn request(
        &self,
        route: &Route<'_>,
        mut messages: Vec<Message>,
    ) -> Result<Served, AgentError> {
        let summary_route = matches!(route, Route::Summary { .. });
        let lands_cut = matches!(
            route,
            Route::Summary {
                lands_cut: true,
                ..
            }
        );
        let mut retried_empty = false;
        let mut retried_cut = false;
        let mut retried_called = false;
        let mut called_tool_message: Option<Message> = None;
        let mut attempt = 0;

        loop {
            let can_retry = attempt + 1 < MAX_SUMMARY_ATTEMPTS;
            let retries_cut = summary_route && can_retry && !retried_cut;
            let request = self.stream_request(route, &messages);
            let (model, opts) = (request.model, request.opts);
            // Neither a rewrite of the transcript nor a fork is the session's
            // next prompt. Sizing this request as the session would trim the
            // summariser's budget by the weight of the messages it is
            // deleting, and its measurement describes a prompt the session
            // never had.
            let fault = match stream_with_retry(request, None, self.event_tx, self.hooks.cancel)
                .await
            {
                Ok(answered) => {
                    let usage = answered.response.usage;
                    // Banked before the text is checked, because an unusable
                    // summary was still paid for.
                    let billed = model.billed_cost(&usage, opts.fast);
                    self.ledger.record(
                        &model.spec(),
                        usage,
                        billed,
                        model.subsidised_list_cost(&usage, opts.fast),
                    );
                    self.ledger
                        .add(usage, billed, model.list_cost(&usage, opts.fast));
                    if answered.response.message.has_tool_calls() {
                        called_tool_message = Some(answered.response.message.clone());
                    }
                    match finish_compact(
                        answered,
                        model,
                        opts,
                        lands_cut && !retries_cut,
                        can_retry,
                        self.event_tx,
                        self.hooks,
                    ) {
                        Ok(result) => {
                            info!(attempt, model = %model.id, mode = route.mode().as_str(), "compaction summary written");
                            return Ok(Served {
                                result,
                                mode: route.mode(),
                                input_tokens: saturate(usage.total_input()),
                            });
                        }
                        Err(fault) => fault,
                    }
                }
                Err(StreamError::Other(e)) if e.is_context_overflow() => SummaryFault::NoRoom(e),
                Err(e) => return Err(e.into()),
            };
            match fault {
                // Truncation eats from the front, so it can never shrink an
                // oversized result sitting in the protected tail. Collapse
                // that first, and once there is nothing left to collapse,
                // drop the oldest round rather than resend the same request.
                SummaryFault::NoRoom(_) if summary_route && can_retry => {
                    warn!(attempt, model = %model.id, ?fault, "compaction prompt left no room, pruning");
                    if !collapse_tool_results(&mut messages, 0) {
                        truncate_oldest_round(&mut messages);
                    }
                }
                // Just once. This is the biggest request a session sends, and
                // a model that comes back empty twice, say because its
                // thinking eats the whole budget, will keep doing it.
                SummaryFault::Empty if summary_route && can_retry && !retried_empty => {
                    retried_empty = true;
                    warn!(attempt, model = %model.id, "compaction returned no summary text, retrying");
                }
                SummaryFault::CalledTools if summary_route && can_retry && !retried_called => {
                    retried_called = true;
                    warn!(attempt, model = %model.id, "compaction summary contained a tool call, retrying with the call shown and a text-only instruction");
                    if let Some(mut msg) = called_tool_message.take() {
                        // Get the summary prompt text before pushing the model's
                        // response, since last() would then be the assistant message.
                        let prompt_text = messages
                            .last()
                            .and_then(|m| m.user_text())
                            .unwrap_or_default()
                            .to_owned();
                        // The call came with the provider's own id, which one in
                        // the transcript may have too.
                        let call_ids = CallIds::default();
                        call_ids.claim(&messages);
                        let called = Arc::make_mut(&mut msg.content).iter_mut();
                        let tool_results: Vec<ContentBlock> = called
                            .filter_map(|b| match b {
                                ContentBlock::ToolUse { id, .. } => {
                                    *id = call_ids.take(id);
                                    Some(ContentBlock::tool_result(
                                        id.clone(),
                                        TOOL_CALL_REFUSED,
                                        true,
                                    ))
                                }
                                _ => None,
                            })
                            .collect();
                        messages.push(msg);
                        let mut content = tool_results;
                        content.push(ContentBlock::Text {
                            text: format!("{prompt_text}\n\n{TEXT_ONLY_SUMMARY}"),
                        });
                        messages.push(Message {
                            role: Role::User,
                            content: content.into(),
                            ..Default::default()
                        });
                    }
                }
                SummaryFault::Truncated if retries_cut => {
                    retried_cut = true;
                    warn!(attempt, model = %model.id, "compaction summary cut at its output limit, asking for a shorter one");
                    if let Some(ContentBlock::Text { text }) = messages
                        .last_mut()
                        .and_then(|prompt| Arc::make_mut(&mut prompt.content).last_mut())
                    {
                        text.push_str(SHORTER_SUMMARY);
                    }
                }
                fault => {
                    warn!(attempt, model = %model.id, ?fault, "compaction summary unusable");
                    return Err(fault.into());
                }
            }
            attempt += 1;
        }
    }

    /// A summary is never fast, so it costs the standard rate. A fork sends
    /// what the session's last request did, as any other setting misses the
    /// cache and the output budget sets the thinking budget, and fits by
    /// [`Self::fork_prefix`].
    fn stream_request<'r>(
        &'r self,
        route: &'r Route<'r>,
        messages: &'r [Message],
    ) -> StreamRequest<'r> {
        let session_id = self.hooks.session_id;
        match route {
            Route::Summary { system, .. } => StreamRequest {
                provider: self.provider,
                model: self.model,
                messages,
                system,
                tools: &NO_TOOLS,
                opts: RequestOptions::default(),
                output_budget: OutputBudget::Planned(SUMMARY_OUTPUT_BUDGET),
                session_id,
                retry: self.retry,
                call_ids: None,
            },
            Route::Fork(live) => StreamRequest {
                provider: self.session_provider,
                model: self.hooks.model,
                messages,
                system: live.system,
                tools: live.tools,
                opts: live.opts,
                output_budget: OutputBudget::Replayed(live.output_budget),
                session_id,
                retry: self.retry.without_waits(),
                call_ids: None,
            },
        }
    }
}

/// The transcript as sent, thinking included, then the summary prompt as the
/// session's next turn.
fn fork_messages(read: &[Message], prompt: &str) -> Vec<Message> {
    let mut messages = read.to_vec();
    pair_tool_calls(&mut messages);
    messages.push(Message::user(format!("{FORK_TEXT_ONLY}\n\n{prompt}")));
    messages
}

/// A cut through the transcript may leave a result without its call, or a
/// call answered after the cut. A provider takes neither, so the one goes
/// and the other is closed.
fn pair_tool_calls(messages: &mut Vec<Message>) {
    remove_orphaned_tool_results(messages);
    close_dangling_tool_calls(messages, UNAVAILABLE_RESULT);
}

/// Rebuild the transcript after a compaction: the result, its last message
/// marked as the head it wrote, then the tail that was not summarized, which
/// carries no mark. Returns the new list and the length of its head. Context
/// updates are dropped here, as [`History::restart`] would, so the counts
/// hold. A layer may cut between a tool call and its result. No provider takes
/// that, so the head is paired before it lands. A tail that opens with an
/// assistant message gets a synthetic user bridge between it and the head, so
/// the roles alternate.
///
/// The head carries the first kept message's stamp, not "now". It is followed
/// by the carried tail, whose stamps predate the summary call that just
/// returned. Stamping the head now would run the transcript's clock backwards
/// at the join, and a timing reader would see a negative gap. The compaction
/// call's own wall time then falls to the first carried message instead.
fn rebuild_history(
    mut result: Vec<Message>,
    history: &[Message],
    summarized: usize,
    post_compaction_instructions: Option<&str>,
    author: Option<&str>,
) -> (Vec<Message>, usize) {
    let carried_at = history.get(summarized).and_then(|m| m.created_at);
    // What a layer hands back of `history` is a message of its own in the head.
    // Under the id it had, a rewind to the tail would cut at the copy, and two
    // compactions could start with the same message and look like none.
    let taken: HashSet<&str> = history
        .iter()
        .filter_map(|m| m.message_id.as_deref())
        .collect();
    let stamp = |msg: Message| {
        let message_id = msg.message_id.filter(|id| !taken.contains(id.as_str()));
        stamp_new(Message {
            created_at: carried_at,
            compaction: None,
            message_id,
            ..msg
        })
    };
    result.retain(|m| !m.is_context_update());
    pair_tool_calls(&mut result);
    let mut new_history: Vec<Message> = result.into_iter().map(stamp).collect();
    let len = new_history.len();
    if let Some(last) = new_history.last_mut() {
        last.compaction = Some(CompactionMark {
            len,
            plugin: author.map(str::to_owned),
        });
    }
    // Part of the head and not the carried input, so the next compaction
    // summarizes this copy away instead of carrying a duplicate.
    new_history.extend(
        normalize(post_compaction_instructions)
            .map(|text| stamp(Message::synthetic(text.to_owned()))),
    );
    // The carried part gets the same pairing as the head. The seam keeps a
    // tail cut clean, but the carry can begin wherever unanswered input
    // starts, and a provider rejects a result whose call is gone.
    let mut carried: Vec<Message> = history[summarized..]
        .iter()
        .filter(|m| !m.is_context_update())
        .map(|msg| Message {
            compaction: None,
            ..msg.clone()
        })
        .collect();
    pair_tool_calls(&mut carried);
    // The head ends with the summary's assistant message, so an assistant-led
    // tail needs a user message between the two. The bridge is part of the
    // head, so the next compaction summarizes it away.
    let needs_bridge = new_history
        .last()
        .is_some_and(|last| matches!(last.role, Role::Assistant))
        && carried
            .first()
            .is_some_and(|first| matches!(first.role, Role::Assistant));
    if needs_bridge {
        new_history.push(stamp(Message::synthetic(TAIL_BRIDGE.to_owned())));
    }
    let lead = new_history.len();
    new_history.extend(carried);
    (new_history, lead)
}

/// Where `tail`, the end of the old transcript, starts in the `rebuilt` one.
/// Counted from the end, without the context updates [`rebuild_history`]
/// drops. Never inside the head, even when part of `tail` was summarized.
fn rebuilt_start(tail: &[Message], rebuilt: &[Message], lead: usize) -> usize {
    let kept = tail.iter().filter(|m| !m.is_context_update()).count();
    rebuilt.len().saturating_sub(kept).max(lead)
}

/// Reports the summary turn and pairs the question with its answer, text
/// only: thinking and calls are signed for the request that made them, so
/// they cannot travel into a new one.
///
/// A summary cut at its output limit fails unless `lands_cut`. One cut at a
/// squeezed budget is pruned and retried while {can_retry} holds, as pruning
/// makes it room.
fn finish_compact(
    answered: Answered,
    model: &Model,
    opts: RequestOptions,
    lands_cut: bool,
    can_retry: bool,
    event_tx: &EventSender,
    hooks: &AgentHooks<'_>,
) -> Result<CompactResult, SummaryFault> {
    let Answered {
        mut response,
        squeezed,
        duration_ms,
        ttft_ms,
        ..
    } = answered;
    if response.stop_reason == Some(StopReason::Refusal) {
        // As in a turn, what came before the refusal is void.
        Arc::make_mut(&mut response.message.content).clear();
    }
    let called_tools = response.message.has_tool_calls();
    Arc::make_mut(&mut response.message.content)
        .retain(|block| matches!(block, ContentBlock::Text { .. }));
    let summary = (!called_tools)
        .then(|| response.message.first_text_content().map(str::to_owned))
        .flatten();
    let cut = matches!(response.stop_reason, Some(StopReason::MaxTokens));
    let verdict = match summary {
        Some(_) if cut && squeezed && can_retry => {
            Err(SummaryFault::NoRoom(AgentError::TruncatedSummary))
        }
        Some(_) if cut && !lands_cut => Err(SummaryFault::Truncated),
        Some(summary) if cut => {
            warn!(
                model = %model.id,
                output_tokens = response.usage.output,
                summary_len = summary.len(),
                "compaction summary cut at its output limit, landing it anyway"
            );
            Ok(summary)
        }
        Some(summary) => Ok(summary),
        None if called_tools => Err(SummaryFault::CalledTools),
        None => Err(SummaryFault::Empty),
    };
    // An unusable summary leaves the session as it was, so it keeps its size.
    let context_size = if verdict.is_ok() {
        saturate(response.usage.output)
    } else {
        hooks.context_size
    };
    let _ = event_tx.send(AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
        message: response.message.clone(),
        usage: response.usage,
        model: model.id.clone(),
        provider: Arc::clone(&model.provider),
        cost: model.billed_cost(&response.usage, opts.fast),
        subsidised_list_cost: model.subsidised_list_cost(&response.usage, opts.fast),
        context_size: Some(context_size),
        context_window: hooks.model.context_window,
        stop_reason: response.stop_reason,
        duration_ms,
        ttft_ms,
    })));
    // Swapping the history for a summary the model never finished would
    // throw the session away for nothing.
    Ok(CompactResult {
        messages: vec![Message::user(SUMMARY_QUESTION.into()), response.message],
        summary: verdict?,
        resume: None,
    })
}

/// `context` builds what the session would start with now. The summary goes
/// out under a fresh frame built from it, for the session's own model in
/// `hooks`, so the gauge measures the prompt the next request really sends and
/// the frame never goes missing between runs. `model` is the one writing the
/// summary, billed to `ledger`, whose totals the `Done` reports.
/// `session_provider` serves the session's model, for a fork.
///
/// `trigger` says why and decides the policy. An idle compaction never
/// defers, since no turn follows to save anything. A landing settles the
/// request queued in `mailbox`.
///
/// Every ending but an `Err` sends its `Done`, a cancel's too, like
/// [`Agent::run`](super::Agent::run). A retry in here can honour a server
/// `Retry-After` that parks the request for an hour, so esc has to reach it.
/// The cancel comes back as `Ok(DoneReason::Cancelled)`, to leave the error
/// path for real failures. One that fired before the call counts too, so a
/// driver that waited on something under the same token need not check.
///
/// An empty history ends at once: summarizing nothing would pay for a summary
/// the model made up.
#[allow(clippy::too_many_arguments)]
pub async fn compact(
    provider: &dyn Provider,
    model: &Model,
    session_provider: &dyn Provider,
    history: &mut History,
    gauge: &mut ContextGauge,
    context: &RunContextBuilder,
    workflow: bool,
    mcp: Option<&McpSession>,
    event_tx: &EventSender,
    hooks: &AgentHooks<'_>,
    config: &AgentConfig,
    trigger: CompactTrigger,
    mailbox: Option<&SessionMailbox>,
    retry: RetryPolicy,
    ledger: &RunLedger,
) -> Result<DoneReason, AgentError> {
    let size_before = gauge.size();
    // Only a summary that landed is a turn, so an ending that changed nothing
    // reports none.
    let end =
        |ending: DoneReason, landed: bool, context_size: u32| -> Result<DoneReason, AgentError> {
            let totals = ledger.totals();
            event_tx.send(AgentEvent::Done {
                usage: totals.usage,
                cost: totals.cost,
                list_cost: totals.list_cost,
                context_size,
                context_window: hooks.model.context_window,
                num_turns: u32::from(landed),
                reason: ending,
            })?;
            Ok(ending)
        };
    let plan = if history.is_empty() {
        CompactionPlan::Skipped
    } else {
        steer_compaction(hooks, config, &trigger, false).await
    };
    if hooks.cancel.is_cancelled() {
        return end(DoneReason::Cancelled, false, size_before);
    }
    // `Compact` and not `EndTurn`, so a goal loop reading this sees
    // housekeeping and does not treat it as a turn boundary.
    let CompactionPlan::Proceed(steer) = plan else {
        return end(DoneReason::Compact, false, size_before);
    };
    // Asked for before the transcript goes, while a cancel can still end
    // this with nothing changed.
    let Ok(next) = hooks.cancel.race(context(hooks.model, workflow)).await else {
        return end(DoneReason::Cancelled, false, size_before);
    };
    let frame = new_frame(next, mcp, hooks.model);
    let summarizer = Summarizer {
        provider,
        model,
        session_provider,
        event_tx,
        hooks,
        retry,
        ledger,
    };
    let compacted = match compact_history(&summarizer, history, &steer, 0, &frame, config).await {
        Ok(compacted) => compacted,
        // Nothing is written before the landing, so a cancel leaves the
        // transcript and the gauge untouched and the session carries on.
        Err(AgentError::Cancelled) => return end(DoneReason::Cancelled, false, size_before),
        Err(e) => return Err(e),
    };
    land(
        history,
        gauge,
        frame,
        compacted,
        steer.continue_text,
        After::Idle,
        mailbox,
        config,
        hooks.model,
    )
    .announce(event_tx)?;
    end(DoneReason::Compact, true, gauge.size())
}

/// Context held back from the transcript.
///
/// Never below [`min_output`], the floor a request may ask for, so under this
/// threshold the window still houses the prompt and an answer and a server
/// checking `prompt + max_tokens <= context_window` has nothing to object to.
/// That floor tracks the model's own cap, or a small-window model would compact
/// itself over output tokens it could never emit.
///
/// Reserving a whole [`AgentConfig::max_turn_output`] would guarantee more and
/// cost more: on a small window that is half the context, and compacting that
/// early hurts worse than the odd turn whose output budget gets trimmed.
///
/// Whatever the floor and the buffer work out to, [`MAX_RESERVED_PERCENT`] has
/// the last word, because a reservation that eats the window leaves compaction
/// nothing to compact into.
pub(super) fn reserved(model: &Model, config: &AgentConfig) -> u32 {
    config
        .compaction_buffer
        .resolve(model.context_window)
        .max(min_output(model))
        .min(percent_of(model.context_window, MAX_RESERVED_PERCENT))
}

/// What [`reserved`] leaves the transcript. Always a real number of tokens, so
/// `>=` against it is a threshold a session can sit below.
pub(super) fn usable(model: &Model, config: &AgentConfig) -> u32 {
    model.context_window - reserved(model, config)
}

pub(super) fn is_overflow(context_tokens: u64, model: &Model, config: &AgentConfig) -> bool {
    context_tokens >= u64::from(usable(model, config))
}

fn strip_images(messages: &mut [Message]) {
    for msg in messages {
        let is_image = |block: &ContentBlock| matches!(block, ContentBlock::Image { .. });
        if !msg.content.iter().any(is_image) {
            continue;
        }
        for block in Arc::make_mut(&mut msg.content) {
            if is_image(block) {
                *block = ContentBlock::Text {
                    text: IMAGE_PLACEHOLDER.into(),
                };
            }
        }
    }
}

/// Where every tool result sits, oldest first, as `(message, block)`.
fn tool_result_positions(messages: &[Message]) -> Vec<(usize, usize)> {
    messages
        .iter()
        .enumerate()
        .flat_map(|(m, msg)| {
            msg.content
                .iter()
                .enumerate()
                .filter(|(_, block)| matches!(block, ContentBlock::ToolResult { .. }))
                .map(move |(b, _)| (m, b))
        })
        .collect()
}

fn tool_result(messages: &[Message], (m, b): (usize, usize)) -> (&str, &str, bool) {
    match &messages[m].content[b] {
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => (tool_use_id, content, *is_error),
        _ => ("", "", false),
    }
}

/// Walks newest first and marks every result that does not fit in what is left
/// of `budget`. One oversized result gets marked on its own and leaves the
/// budget to the older ones. That is the whole point: charging it would spend
/// the tail on a block that is no longer there.
fn default_collapse(
    messages: &[Message],
    positions: &[(usize, usize)],
    mut budget: usize,
) -> Vec<bool> {
    let mut collapse = vec![false; positions.len()];
    for (i, &pos) in positions.iter().enumerate().rev() {
        match budget.checked_sub(tool_result(messages, pos).1.len()) {
            Some(rest) => budget = rest,
            None => collapse[i] = true,
        }
    }
    collapse
}

/// Returns whether anything actually shrank, so a caller retrying on overflow
/// can tell progress from a no-op.
fn apply_collapse(
    messages: &mut [Message],
    positions: &[(usize, usize)],
    collapse: &[bool],
) -> bool {
    let mut collapsed = false;
    for (&(m, b), _) in positions.iter().zip(collapse).filter(|(_, c)| **c) {
        if let ContentBlock::ToolResult { content, .. } =
            &mut Arc::make_mut(&mut messages[m].content)[b]
        {
            collapsed |= content != TOOL_RESULT_PLACEHOLDER;
            *content = TOOL_RESULT_PLACEHOLDER.into();
        }
    }
    collapsed
}

fn collapse_tool_results(messages: &mut [Message], budget: usize) -> bool {
    let positions = tool_result_positions(messages);
    let collapse = default_collapse(messages, &positions, budget);
    apply_collapse(messages, &positions, &collapse)
}

/// The host's own pick rides along in `collapse`, so a layer that only wants
/// to spare one result edits that list and hands it back, instead of redoing
/// the budget math. Indices start at 1 because a Lua list does.
fn prepare_value(
    messages: &[Message],
    positions: &[(usize, usize)],
    collapse: &[bool],
    budget: usize,
) -> Value {
    let calls: HashMap<&str, (&str, &Value)> = messages
        .iter()
        .flat_map(Message::tool_uses)
        .map(|(id, name, input)| (id, (name, input)))
        .collect();
    let results: Vec<Value> = positions
        .iter()
        .enumerate()
        .map(|(i, &pos)| {
            let (tool_use_id, text, is_error) = tool_result(messages, pos);
            let (tool, input) = calls
                .get(tool_use_id)
                .map_or((None, None), |(name, input)| (Some(*name), Some(*input)));
            json!({
                "index": i + 1,
                "tool": tool,
                "input": input,
                "bytes": text.len(),
                "text": truncate_bytes(text, PREPARE_TEXT_MAX),
                "is_error": is_error,
            })
        })
        .collect();
    let picked: Vec<usize> = collapse
        .iter()
        .enumerate()
        .filter(|(_, c)| **c)
        .map(|(i, _)| i + 1)
        .collect();
    json!({ "results": results, "budget": budget, FIELD_COLLAPSE: picked })
}

/// The layer only picks. The host still makes the edit, so no layer can
/// orphan a tool call or lose the user's message along the way.
async fn prepare_collapse(hooks: &AgentHooks<'_>, messages: &mut [Message], budget: usize) {
    let positions = tool_result_positions(messages);
    if positions.is_empty() {
        return;
    }
    let mut collapse = default_collapse(messages, &positions, budget);
    let verdict = hooks
        .fire(AgentSlot::CompactPrepare, || {
            prepare_value(messages, &positions, &collapse, budget)
        })
        .await;
    if let Verdict::Replaced(value) = verdict
        && let Some(picked) = value.get(FIELD_COLLAPSE).and_then(Value::as_array)
    {
        collapse.fill(false);
        let indices = picked.iter().filter_map(Value::as_u64);
        for i in indices.filter_map(|index| (index as usize).checked_sub(1)) {
            if let Some(slot) = collapse.get_mut(i) {
                *slot = true;
            }
        }
    }
    apply_collapse(messages, &positions, &collapse);
}

fn truncate_oldest_round(messages: &mut Vec<Message>) {
    if messages.len() <= 1 {
        return;
    }

    let removed_user = matches!(messages.remove(0).role, Role::User);
    if removed_user
        && messages.len() > 1
        && matches!(
            messages.first().map(|message| &message.role),
            Some(Role::Assistant)
        )
    {
        messages.remove(0);
    }
    remove_orphaned_tool_results(messages);

    while messages.len() > 1
        && matches!(
            messages.first().map(|message| &message.role),
            Some(Role::Assistant)
        )
    {
        messages.remove(0);
        remove_orphaned_tool_results(messages);
    }
}

pub(super) fn auto_compact_enabled() -> bool {
    env::var("MAKI_DISABLE_AUTOCOMPACT")
        .map(|v| v != "1" && v != "true")
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::iter;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use arc_swap::ArcSwap;
    use maki_providers::model::FastSupport;
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        ContentBlock, FastPricing, Message, Model, ModelInfo, ModelPricing, ProviderEvent,
        RequestOptions, Role, StopReason, StreamResponse, ThinkingConfig, TokenUsage,
    };
    use maki_storage::id::{MakiId, SessionRef};
    use maki_storage::sessions::{SealedBy, SessionClaim, has_same_head};
    use maki_storage::usage::{UsageLog, flush, usage_scan};
    use serde_json::Value;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::time::sleep;

    use super::*;
    use crate::agent::frame::{RunContext, fit_frame};
    use crate::agent::hook::Given;
    use crate::agent::hook::testing::{script, script_compact};
    use crate::agent::testing::{default_model, text_response};
    use crate::cancel::CancelToken;
    use crate::session::StoredSession;
    use crate::tools::{RequestTools, ToolRegistry};
    use crate::{AgentConfig, RunTotals};
    use maki_config::CompactionBuffer;

    #[test]
    fn rebuild_history_keeps_timestamps_monotonic_at_the_join() {
        let history = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "summarized".into(),
                }]
                .into(),
                created_at: Some(100),
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "first kept".into(),
                }]
                .into(),
                created_at: Some(1_000),
                ..Default::default()
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "kept".into(),
                }]
                .into(),
                created_at: Some(2_000),
                ..Default::default()
            },
        ];
        let summary = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "the summary".into(),
            }]
            .into(),
            ..Default::default()
        };

        let result = vec![Message::user(SUMMARY_QUESTION.into()), summary];
        let (rebuilt, lead) = rebuild_history(result, &history, 1, None, None);
        assert_eq!(lead, 2, "a prompt and its summary head the transcript");
        assert_eq!(rebuilt.len(), 2 + 2, "pair + the carried tail");
        assert_eq!(
            rebuilt[1].compaction,
            Some(CompactionMark {
                len: lead,
                plugin: None
            })
        );
        // The pair takes the first kept message's stamp (1_000), never "now": the
        // summary call started after the tail was written, so "now" would postdate
        // it and run the transcript clock backwards at the join.
        assert_eq!(rebuilt[0].created_at, Some(1_000));
        assert_eq!(rebuilt[1].created_at, Some(1_000));
        let mut prev = 0;
        for msg in &rebuilt {
            let at = msg.created_at.expect("every rebuilt message is stamped");
            assert!(at >= prev, "timestamps must not go backwards: {rebuilt:?}");
            prev = at;
        }
    }

    const CUT_ID: &str = "cut";

    /// The mark is set after pairing, so it counts the head that landed.
    #[test_case(vec![Message::user(KEPT_TEXT.into()), tool_use(CUT_ID)] ; "trailing_call_is_closed")]
    #[test_case(vec![Message { role: Role::User, content: vec![tool_result(CUT_ID)].into(), ..Default::default() }, Message::user(KEPT_TEXT.into())] ; "orphan_result_is_dropped")]
    fn rebuild_history_pairs_a_cut_head(result: Vec<Message>) {
        let carried = [Message::user(CARRIED.into())];
        let (rebuilt, lead) = rebuild_history(result, &carried, 0, None, None);

        let head_end = &rebuilt[lead - 1];
        assert_eq!(head_end.compaction.as_ref().map(|m| m.len), Some(lead));
        assert!(!head_end.has_tool_calls(), "{rebuilt:?}");
        assert_tool_results_have_calls(&rebuilt);
    }

    const UNANSWERED: &str = "unanswered";

    /// The kept tail is in front of the model by the next request, so it
    /// leaves the carry. The input no turn has answered stays carried.
    #[test]
    fn rebuild_history_keeps_only_the_unanswered_part_carried() {
        let history = vec![
            Message::user("summarized".into()),
            Message::user("kept tail".into()),
            Message::user(UNANSWERED.into()),
        ];
        let result = vec![
            Message::user(SUMMARY_QUESTION.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "the summary".into(),
                }]
                .into(),
                ..Default::default()
            },
        ];
        // The cut kept the last two messages, but only the last one is input
        // no turn has answered.
        let (rebuilt, lead) = rebuild_history(result, &history, 1, None, None);
        let carry_from = rebuilt_start(&history[2..], &rebuilt, lead);

        assert_eq!(lead, 2);
        assert_eq!(
            rebuilt.len(),
            4,
            "the head, the tail and the unanswered input"
        );
        assert_eq!(carry_from, 3, "the carry resumes at the unanswered input");
        assert!(contains_text(&rebuilt[carry_from..], UNANSWERED));
    }

    const CONFIG_EXTRA: &str = "Record anything that belongs in plan.md";
    const REQUEST_EXTRA: &str = "Keep the failing test names";
    const POST: &str = "Re-read plan.md and agent.md";
    const OVERFLOW_MESSAGE: &str = "prompt is too long";
    const OVERFLOW_STATUS: u16 = 413;
    /// Differs from the session window, so a report that mixes them up shows.
    const SUMMARY_CONTEXT_WINDOW: u32 = 128_000;
    /// Shorter than [`NEW_RESULT`], so the budget-burn case below is the only
    /// reason it collapses.
    const OLD_RESULT: &str = "old";
    const NEW_RESULT: &str = "new result";
    const KEPT_TEXT: &str = "keep me";
    const REPEATED_CALL: &str = "tc_1";
    const LEDGER_PROJECT: &str = "/home/dev/maki";
    /// These tests assert on the transcript and on gauge sizes relative to each
    /// other, so the baseline would only add noise.
    const NO_SYSTEM: &str = "";

    fn bare_context() -> RunContextBuilder {
        Arc::new(|model, _| {
            let tools =
                RequestTools::assembled(Value::Array(Vec::new()), &AgentConfig::default(), model);
            Box::pin(ready(RunContext::fixed(NO_SYSTEM.into(), tools)))
        })
    }

    struct MockProvider {
        responses: Mutex<Vec<Result<StreamResponse, AgentError>>>,
        requests: Mutex<Vec<Vec<Message>>>,
        systems: Mutex<Vec<String>>,
        sessions: Mutex<Vec<Option<String>>>,
        tools: Mutex<Vec<Value>>,
        opts: Mutex<Vec<RequestOptions>>,
        turn_outputs: Mutex<Vec<Option<u32>>>,
        cache_ttl: Option<Duration>,
        delay: Duration,
    }

    impl MockProvider {
        fn new(responses: Vec<Result<StreamResponse, AgentError>>) -> Self {
            Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
                systems: Mutex::new(Vec::new()),
                sessions: Mutex::new(Vec::new()),
                tools: Mutex::new(Vec::new()),
                opts: Mutex::new(Vec::new()),
                turn_outputs: Mutex::new(Vec::new()),
                cache_ttl: None,
                delay: Duration::ZERO,
            }
        }

        /// Serves the session model from a prompt cache that is still warm.
        fn warm(self) -> Self {
            Self {
                cache_ttl: Some(CACHE_TTL),
                ..self
            }
        }

        fn slow(self, delay: Duration) -> Self {
            Self { delay, ..self }
        }
    }

    impl Provider for MockProvider {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            opts: RequestOptions,
            session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                self.requests.lock().unwrap().push(messages.to_vec());
                self.systems.lock().unwrap().push(system.to_owned());
                self.tools.lock().unwrap().push(tools.clone());
                self.opts.lock().unwrap().push(opts);
                self.turn_outputs
                    .lock()
                    .unwrap()
                    .push(model.turn_output_tokens);
                self.sessions
                    .lock()
                    .unwrap()
                    .push(session_id.map(|s| s.as_str().to_string()));
                let response = {
                    let mut responses = self.responses.lock().unwrap();
                    assert!(!responses.is_empty(), "MockProvider: no more responses");
                    responses.remove(0)
                };
                sleep(self.delay).await;
                response
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }

        fn prompt_cache_ttl(&self) -> Option<Duration> {
            self.cache_ttl
        }
    }

    fn small_context_model(context_window: u32) -> Model {
        let mut model = default_model();
        model.context_window = context_window;
        model
    }

    fn overflow_error() -> AgentError {
        AgentError::api(OVERFLOW_STATUS, OVERFLOW_MESSAGE)
    }

    fn test_hooks<'a>(
        registry: &'a ToolRegistry,
        session_id: Option<&'a SessionRef>,
        model: &'a Model,
        cancel: &'a CancelToken,
    ) -> AgentHooks<'a> {
        AgentHooks {
            registry,
            session_id,
            task_id: None,
            model,
            cancel,
            context_size: 0,
        }
    }

    fn trigger(reason: CompactReason, instructions: Option<&str>) -> CompactTrigger {
        let instructions = instructions.map(str::to_owned);
        match reason {
            CompactReason::Auto => CompactTrigger::Auto,
            CompactReason::Overflow => CompactTrigger::Overflow,
            CompactReason::Manual => CompactTrigger::Manual(instructions),
            CompactReason::Requested => CompactTrigger::Requested(CompactRequest {
                instructions,
                deferred: false,
            }),
        }
    }

    async fn summarize(
        provider: &MockProvider,
        history: &mut History,
        gauge: &mut ContextGauge,
        config: &AgentConfig,
        instructions: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<DoneReason, AgentError> {
        let (raw_tx, _rx) = unbounded_channel();
        let registry = ToolRegistry::new();
        let model = default_model();
        compact(
            provider,
            &model,
            provider,
            history,
            gauge,
            &bare_context(),
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &test_hooks(&registry, None, &model, cancel),
            config,
            trigger(CompactReason::Manual, instructions),
            None,
            RetryPolicy::default(),
            &RunLedger::default(),
        )
        .await
    }

    async fn summarize_history(
        provider: &MockProvider,
        history: &mut History,
        carry_len: usize,
        session_id: Option<&SessionRef>,
        config: &AgentConfig,
    ) {
        let registry = ToolRegistry::new();
        let model = default_model();
        let cancel = CancelToken::none();
        compact_head(
            provider,
            &model,
            provider,
            history,
            &test_hooks(&registry, session_id, &model, &cancel),
            config,
            CompactSteer::manual(),
            carry_len,
            &RunLedger::default(),
        )
        .await
        .unwrap();
    }

    /// Runs the chain over `history` the way a run does and lands the result
    /// idle. Returns the plugin credited with it.
    #[allow(clippy::too_many_arguments)]
    async fn compact_head(
        summary: &dyn Provider,
        model: &Model,
        session: &dyn Provider,
        history: &mut History,
        hooks: &AgentHooks<'_>,
        config: &AgentConfig,
        steer: CompactSteer,
        carry_len: usize,
        ledger: &RunLedger,
    ) -> Result<Option<String>, AgentError> {
        let (raw_tx, _rx) = unbounded_channel();
        let event_tx = EventSender::new(raw_tx, 0);
        let summarizer = Summarizer {
            provider: summary,
            model,
            session_provider: session,
            event_tx: &event_tx,
            hooks,
            retry: RetryPolicy::default(),
            ledger,
        };
        let frame = new_frame(bare_context()(hooks.model, false).await, None, hooks.model);
        let compacted =
            compact_history(&summarizer, history, &steer, carry_len, &frame, config).await?;
        let landed = land(
            history,
            &mut ContextGauge::default(),
            frame,
            compacted,
            steer.continue_text,
            After::Idle,
            None,
            config,
            hooks.model,
        );
        let AgentEvent::CompactionDone { plugin, .. } = landed.done else {
            panic!("{:?}", landed.done);
        };
        Ok(plugin)
    }

    #[tokio::test]
    async fn compact_replaces_history_with_summary() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![
            Message::user("first".into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "reply".into(),
                }]
                .into(),
                ..Default::default()
            },
        ]);

        summarize(
            &provider,
            &mut history,
            &mut ContextGauge::default(),
            &AgentConfig::default(),
            None,
            &CancelToken::none(),
        )
        .await
        .unwrap();

        let msgs = history.as_slice();
        assert_eq!(msgs.len(), 2);
        assert!(matches!(msgs[0].role, Role::User));
        assert!(matches!(msgs[1].role, Role::Assistant));
        assert!(
            history.request_prefix().is_some(),
            "a standalone compaction leaves the session a frame, or `/btw` and the gauge have no prompt to read"
        );
    }

    const SUMMARISED_PROMPT: u32 = 150_000;
    const SUMMARISED_INPUT: u64 = 150_000;

    /// The measurement the gauge holds is of the transcript compaction just
    /// deleted, so left in place it sizes every later turn against a session
    /// that no longer exists.
    #[tokio::test]
    async fn compact_leaves_the_gauge_describing_the_summary() {
        let provider = MockProvider::new(vec![Ok(StreamResponse {
            usage: TokenUsage {
                input: SUMMARISED_INPUT,
                ..Default::default()
            },
            ..text_response(StopReason::EndTurn)
        })]);
        let mut history = History::new(vec![Message::user("first".into())]);
        let mut gauge = ContextGauge::restored(SUMMARISED_PROMPT);

        summarize(
            &provider,
            &mut history,
            &mut gauge,
            &AgentConfig::default(),
            None,
            &CancelToken::none(),
        )
        .await
        .unwrap();

        assert!(
            gauge.size() < SUMMARISED_PROMPT,
            "the gauge still sizes the session by the transcript it summarized away"
        );
    }

    #[test_case(vec![] ; "no_content")]
    #[test_case(vec![ContentBlock::Text { text: " \n".into() }] ; "blank_text")]
    #[test_case(vec![ContentBlock::Thinking { thinking: KEPT_TEXT.into(), signature: None, reasoning_id: None, progress_update: false }] ; "thinking_only")]
    #[tokio::test]
    async fn a_failed_compaction_leaves_the_context_alone(content: Vec<ContentBlock>) {
        let empty = || {
            Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content: content.clone().into(),
                    ..Default::default()
                },
                usage: TokenUsage {
                    input: SUMMARISED_INPUT / 2,
                    output: SUMMARISED_INPUT / 10,
                    ..Default::default()
                },
                stop_reason: Some(StopReason::EndTurn),
                ..Default::default()
            })
        };
        let provider = MockProvider::new(vec![empty(), empty()]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let mut gauge = ContextGauge::restored(SUMMARISED_PROMPT);
        let (raw_tx, mut rx) = unbounded_channel();
        let registry = ToolRegistry::new();
        let model = default_model();
        let cancel = CancelToken::none();
        let mut hooks = test_hooks(&registry, None, &model, &cancel);
        hooks.context_size = gauge.size();

        let result = compact(
            &provider,
            &small_context_model(SUMMARY_CONTEXT_WINDOW),
            &provider,
            &mut history,
            &mut gauge,
            &bare_context(),
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &hooks,
            &AgentConfig::default(),
            trigger(CompactReason::Manual, None),
            None,
            RetryPolicy::default(),
            &RunLedger::default(),
        )
        .await;

        assert!(matches!(result, Err(AgentError::EmptySummary)));
        assert_eq!(gauge.size(), SUMMARISED_PROMPT);
        assert_eq!(history.len(), 1);
        assert_eq!(history.as_slice()[0].user_text(), Some(KEPT_TEXT));
        let events: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .map(|e| e.event)
            .collect();
        let [
            AgentEvent::CompactionStarted,
            AgentEvent::ReplyStarted { .. },
            AgentEvent::TurnComplete(first),
            AgentEvent::ReplyStarted { .. },
            AgentEvent::TurnComplete(retry),
        ] = events.as_slice()
        else {
            panic!("{events:?}");
        };
        for turn in [first, retry] {
            assert_eq!(turn.context_size, Some(SUMMARISED_PROMPT));
            assert_eq!(turn.context_window, model.context_window);
        }
    }

    const ATTEMPT_INPUT: u64 = 1_000;

    enum Reply {
        Overflow,
        Empty,
        RefusedMidway,
        Summary,
        ToolCall,
    }

    fn scripted(reply: &Reply) -> Result<StreamResponse, AgentError> {
        let usage = TokenUsage {
            input: ATTEMPT_INPUT,
            ..Default::default()
        };
        match reply {
            Reply::Overflow => Err(overflow_error()),
            Reply::Empty => Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    ..Default::default()
                },
                usage,
                stop_reason: Some(StopReason::MaxTokens),
                ..Default::default()
            }),
            Reply::RefusedMidway => Ok(StreamResponse {
                usage,
                ..text_response(StopReason::Refusal)
            }),
            Reply::Summary => Ok(StreamResponse {
                usage,
                ..text_response(StopReason::EndTurn)
            }),
            Reply::ToolCall => Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Text {
                            text: "Let me compact this session.".into(),
                        },
                        ContentBlock::tool_use(
                            REPEATED_CALL,
                            "compact",
                            serde_json::json!({"instructions": "summarize"}),
                        ),
                    ]
                    .into(),
                    ..Default::default()
                },
                usage,
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            }),
        }
    }

    /// Every attempt that came back is a paid request, so each reports its own
    /// turn and the `Done` usage sums them all.
    #[test_case(&[Reply::Empty, Reply::Summary], true ; "empty_then_summary")]
    #[test_case(&[Reply::Overflow, Reply::Empty, Reply::Summary], true ; "overflow_then_empty_then_summary")]
    #[test_case(&[Reply::Overflow, Reply::Overflow, Reply::Empty], false ; "no_retry_past_the_attempt_budget")]
    #[test_case(&[Reply::RefusedMidway, Reply::Summary], true ; "refused_midway_then_summary")]
    #[test_case(&[Reply::RefusedMidway, Reply::RefusedMidway], false ; "refused_midway_twice_fails")]
    #[test_case(&[Reply::ToolCall, Reply::Summary], true ; "tool_call_then_summary")]
    #[test_case(&[Reply::ToolCall, Reply::ToolCall], false ; "tool_call_twice_fails")]
    #[tokio::test]
    async fn empty_summary_retry(replies: &[Reply], summarised: bool) {
        let provider = MockProvider::new(replies.iter().map(scripted).collect());
        let mut history = History::new(vec![
            Message::user(KEPT_TEXT.into()),
            Message::user("second".into()),
        ]);
        let (raw_tx, mut rx) = unbounded_channel();
        let registry = ToolRegistry::new();
        let model = default_model();
        let cancel = CancelToken::none();

        let result = compact(
            &provider,
            &model,
            &provider,
            &mut history,
            &mut ContextGauge::default(),
            &bare_context(),
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &test_hooks(&registry, None, &model, &cancel),
            &AgentConfig::default(),
            trigger(CompactReason::Manual, None),
            None,
            RetryPolicy::default(),
            &RunLedger::default(),
        )
        .await;

        assert_eq!(provider.requests.lock().unwrap().len(), replies.len());
        let answered = replies
            .iter()
            .filter(|reply| !matches!(reply, Reply::Overflow))
            .count();
        let events: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .map(|e| e.event)
            .collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::CompactionStarted))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::CompactionDone { .. }))
                .count(),
            usize::from(summarised)
        );
        let turns = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::TurnComplete(_)))
            .count();
        assert_eq!(turns, answered);
        let kept = history
            .as_slice()
            .iter()
            .any(|message| message.user_text() == Some(KEPT_TEXT));
        assert_eq!(kept, !summarised);
        if summarised {
            assert_eq!(result.unwrap(), DoneReason::Compact);
            let Some(AgentEvent::Done { usage, .. }) = events.last() else {
                panic!("{events:?}");
            };
            assert_eq!(usage.input, ATTEMPT_INPUT * answered as u64);
        } else {
            assert!(matches!(result, Err(AgentError::EmptySummary)));
        }
        // When a tool call triggered a retry, the second request should show
        // the model's tool call followed by error results and a correction.
        if replies.iter().any(|r| matches!(r, Reply::ToolCall)) {
            let requests = provider.requests.lock().unwrap();
            if requests.len() > 1 {
                let second = &requests[1];
                let has_tool_call = second
                    .iter()
                    .any(|m| m.role == Role::Assistant && m.has_tool_calls());
                assert!(has_tool_call, "second request should include the tool call");
                let has_tool_result = second.iter().any(|m| {
                    m.content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
                });
                assert!(
                    has_tool_result,
                    "second request should include tool results"
                );
                let last = second.last().unwrap();
                assert_eq!(last.role, Role::User);
                let text = last
                    .content
                    .iter()
                    .find_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .unwrap_or_default();
                assert!(
                    text.ends_with(TEXT_ONLY_SUMMARY),
                    "last message should end with TEXT_ONLY_SUMMARY"
                );
                assert!(
                    !text.contains("Let me compact this session"),
                    "last message should not contain the model's response text"
                );
            }
        }
    }

    /// The transcript can hold the id the refused call comes with, since some
    /// providers count theirs from the start in each reply.
    #[tokio::test]
    async fn a_refused_call_goes_back_under_an_id_of_its_own() {
        let replies = [Reply::ToolCall, Reply::Summary];
        let provider = MockProvider::new(replies.iter().map(scripted).collect());
        let answered = Message {
            content: vec![tool_result(REPEATED_CALL)].into(),
            ..Message::default()
        };
        let mut history = History::new(vec![
            Message::user(KEPT_TEXT.into()),
            tool_use(REPEATED_CALL),
            answered,
        ]);

        summarize(
            &provider,
            &mut history,
            &mut ContextGauge::default(),
            &AgentConfig::default(),
            None,
            &CancelToken::none(),
        )
        .await
        .unwrap();

        let requests = provider.requests.lock().unwrap();
        let retry = requests[1].iter();
        let calls: Vec<&str> = retry
            .clone()
            .flat_map(|m| m.tool_uses().map(|(id, ..)| id))
            .collect();
        let results: Vec<&str> = retry
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, results);
        let [first, refused] = calls[..] else {
            panic!("{calls:?}");
        };
        assert_eq!(first, REPEATED_CALL);
        assert_ne!(refused, REPEATED_CALL);
    }

    #[tokio::test]
    async fn compact_reports_a_cancel_as_an_ending_not_a_failure() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let (trigger, cancel) = CancelToken::new();
        trigger.cancel();

        let reason = summarize(
            &provider,
            &mut history,
            &mut ContextGauge::default(),
            &AgentConfig::default(),
            None,
            &cancel,
        )
        .await
        .expect("a cancel is an ending, not a failure");

        assert_eq!(reason, DoneReason::Cancelled);
        assert!(
            provider.requests.lock().unwrap().is_empty(),
            "the cancel should have landed before the request went out"
        );
        assert_eq!(
            history.as_slice()[0].user_text(),
            Some(KEPT_TEXT),
            "a cancelled compaction must leave the transcript alone"
        );
    }

    const CARRIED_INPUT: u64 = 900_000;

    /// Runs a manual compaction from an empty gauge and hands back every event
    /// it sent.
    async fn compact_events(
        provider: &MockProvider,
        history: &mut History,
        ledger: &RunLedger,
        cancel: &CancelToken,
        context: &RunContextBuilder,
        registry: &ToolRegistry,
    ) -> (Result<DoneReason, AgentError>, Vec<AgentEvent>) {
        let (raw_tx, mut rx) = unbounded_channel();
        let model = default_model();
        let result = compact(
            provider,
            &model,
            provider,
            history,
            &mut ContextGauge::default(),
            context,
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &test_hooks(registry, None, &model, cancel),
            &AgentConfig::default(),
            trigger(CompactReason::Manual, None),
            None,
            RetryPolicy::default(),
            ledger,
        )
        .await;
        (
            result,
            iter::from_fn(|| rx.try_recv().ok())
                .map(|e| e.event)
                .collect(),
        )
    }

    /// The mock holds no responses, so any request would panic. A cancel wins
    /// over an empty history: it is what the user asked for last.
    #[test_case(Vec::new(), false, DoneReason::Compact ; "empty_history")]
    #[test_case(Vec::new(), true, DoneReason::Cancelled ; "cancel_on_an_empty_history")]
    #[test_case(vec![Message::user(KEPT_TEXT.into())], true, DoneReason::Cancelled ; "cancel_before_the_call")]
    #[tokio::test]
    async fn an_ending_without_a_request_sends_one_done_with_no_turn(
        messages: Vec<Message>,
        cancelled: bool,
        expected: DoneReason,
    ) {
        let provider = MockProvider::new(Vec::new());
        let mut history = History::new(messages);
        let (trigger, cancel) = CancelToken::new();
        if cancelled {
            trigger.cancel();
        }

        let (result, events) = compact_events(
            &provider,
            &mut history,
            &RunLedger::default(),
            &cancel,
            &bare_context(),
            &ToolRegistry::new(),
        )
        .await;

        assert_eq!(result.unwrap(), expected);
        let endings: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Done {
                    num_turns, reason, ..
                } => Some((*num_turns, *reason)),
                _ => None,
            })
            .collect();
        assert_eq!(endings, [(0, expected)]);
    }

    /// The mock holds no responses, so a summary request would panic.
    #[tokio::test]
    async fn a_cancel_during_the_context_build_ends_it_before_the_summary() {
        let provider = MockProvider::new(Vec::new());
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let (trigger, cancel) = CancelToken::new();
        let fire = trigger.handle();
        let stuck: RunContextBuilder = Arc::new(move |_, _| {
            let fire = fire.clone();
            Box::pin(async move {
                fire.fire();
                pending().await
            })
        });

        let (result, events) = compact_events(
            &provider,
            &mut history,
            &RunLedger::default(),
            &cancel,
            &stuck,
            &ToolRegistry::new(),
        )
        .await;

        assert_eq!(result.unwrap(), DoneReason::Cancelled);
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Done {
                reason: DoneReason::Cancelled,
                ..
            }
        )));
        assert_eq!(history.as_slice()[0].user_text(), Some(KEPT_TEXT));
    }

    /// `summary_prompt_appends_instructions` covers the merge, this one the
    /// wiring around it.
    #[tokio::test]
    async fn compact_sends_instructions_and_appends_post() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user("work".into())]);
        let config = AgentConfig {
            compaction_instructions: Some(CONFIG_EXTRA.into()),
            post_compaction_instructions: Some(POST.into()),
            ..Default::default()
        };

        summarize(
            &provider,
            &mut history,
            &mut ContextGauge::default(),
            &config,
            Some(REQUEST_EXTRA),
            &CancelToken::none(),
        )
        .await
        .unwrap();

        let requests = provider.requests.lock().unwrap();
        assert!(matches!(
            &requests[0].last().unwrap().content[0],
            ContentBlock::Text { text }
                if text.contains(CONFIG_EXTRA) && text.contains(REQUEST_EXTRA)
        ));
        assert!(matches!(
            &history.as_slice().last().unwrap().content[0],
            ContentBlock::Text { text } if text == POST
        ));
    }

    const LAYER_EXTRA: &str = "Name every file you touched";
    const SUMMARY: &str = "We fixed the flaky test in run.rs";

    fn before_answers(value: Value) -> impl Fn(AgentSlot, &Value) -> Verdict + Send + Sync {
        move |slot, _| match slot {
            AgentSlot::CompactBefore => Verdict::Replaced(value.clone()),
            _ => Verdict::Unchanged,
        }
    }

    /// Runs a compaction with a gauge at [`SUMMARISED_PROMPT`] and hands
    /// back every event it sent.
    async fn summarize_steered(
        provider: &MockProvider,
        history: &mut History,
        instructions: Option<&str>,
        reason: CompactReason,
        answer: impl Fn(AgentSlot, &Value) -> Verdict + Send + Sync + 'static,
    ) -> (Result<DoneReason, AgentError>, Vec<AgentEvent>) {
        let (raw_tx, mut rx) = unbounded_channel();
        let result = summarize_steered_to(
            provider,
            history,
            instructions,
            reason,
            answer,
            &EventSender::new(raw_tx, 0),
        )
        .await;
        (
            result,
            iter::from_fn(|| rx.try_recv().ok())
                .map(|e| e.event)
                .collect(),
        )
    }

    async fn summarize_steered_to(
        provider: &MockProvider,
        history: &mut History,
        instructions: Option<&str>,
        reason: CompactReason,
        answer: impl Fn(AgentSlot, &Value) -> Verdict + Send + Sync + 'static,
        event_tx: &EventSender,
    ) -> Result<DoneReason, AgentError> {
        let registry = ToolRegistry::new();
        script(&registry, answer);
        let model = default_model();
        let cancel = CancelToken::none();
        compact(
            provider,
            &small_context_model(SUMMARY_CONTEXT_WINDOW),
            provider,
            history,
            &mut ContextGauge::restored(SUMMARISED_PROMPT),
            &bare_context(),
            false,
            None,
            event_tx,
            &test_hooks(&registry, None, &model, &cancel),
            &AgentConfig::default(),
            trigger(reason, instructions),
            None,
            RetryPolicy::default(),
            &RunLedger::default(),
        )
        .await
    }

    /// The mock holds no responses, so any request would panic.
    #[tokio::test]
    async fn manual_compact_skipped_by_layer_ends_without_a_request() {
        let provider = MockProvider::new(Vec::new());
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let (result, events) = summarize_steered(
            &provider,
            &mut history,
            None,
            CompactReason::Manual,
            before_answers(json!({ FIELD_SKIP: true })),
        )
        .await;

        assert_eq!(result.unwrap(), DoneReason::Compact);
        assert_eq!(history.len(), 1);
        assert_eq!(history.as_slice()[0].user_text(), Some(KEPT_TEXT));
        assert!(!events.iter().any(|e| matches!(
            e,
            AgentEvent::CompactionStarted | AgentEvent::CompactionDone { .. }
        )));
        let done: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Done {
                    usage,
                    context_size,
                    context_window,
                    reason,
                    ..
                } => Some((*usage, *context_size, *context_window, *reason)),
                _ => None,
            })
            .collect();
        assert_eq!(
            done,
            [(
                TokenUsage::default(),
                SUMMARISED_PROMPT,
                default_model().context_window,
                DoneReason::Compact
            )]
        );
    }

    #[tokio::test]
    async fn layer_instructions_follow_the_requests_own() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user("work".into())]);

        let (result, _) = summarize_steered(
            &provider,
            &mut history,
            Some(REQUEST_EXTRA),
            CompactReason::Manual,
            before_answers(json!({ FIELD_INSTRUCTIONS: LAYER_EXTRA })),
        )
        .await;
        result.unwrap();

        let requests = provider.requests.lock().unwrap();
        let prompt = requests[0].last().unwrap().first_text_content().unwrap();
        let request_at = prompt.find(REQUEST_EXTRA).expect(prompt);
        let layer_at = prompt.find(LAYER_EXTRA).expect(prompt);
        assert!(request_at < layer_at, "{prompt}");
    }

    #[test_case(CompactReason::Manual, "manual" ; "manual")]
    #[test_case(CompactReason::Requested, "requested" ; "requested")]
    #[tokio::test]
    async fn compact_tells_the_layer_why(reason: CompactReason, expected: &str) {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user("work".into())]);
        let seen = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&seen);

        let (result, _) = summarize_steered(
            &provider,
            &mut history,
            None,
            reason,
            move |slot, payload| {
                if matches!(slot, AgentSlot::CompactBefore) {
                    *captured.lock().unwrap() = payload
                        .get(FIELD_REASON)
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                Verdict::Unchanged
            },
        )
        .await;

        result.unwrap();
        assert_eq!(seen.lock().unwrap().as_deref(), Some(expected));
    }

    const KEEP_GOING: &str = "keep going after the summary";

    #[tokio::test]
    async fn manual_compact_steers_the_layers_words() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user("work".into())]);

        let (result, events) = summarize_steered(
            &provider,
            &mut history,
            None,
            CompactReason::Manual,
            before_answers(json!({ FIELD_CONTINUE: KEEP_GOING })),
        )
        .await;
        assert_eq!(result.unwrap(), DoneReason::Compact);

        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::Steered { kind: SteerKind::CompactContinued, text, .. } if text == KEEP_GOING
            )),
            "the TUI hears the layer's words: {events:?}"
        );
        assert_eq!(
            history.as_slice().last().unwrap().first_text_content(),
            Some(KEEP_GOING)
        );
    }

    #[tokio::test]
    async fn manual_compact_reports_the_summary() {
        let usage = TokenUsage {
            input: SUMMARISED_INPUT / 2,
            output: SUMMARY.len() as u64,
            ..Default::default()
        };
        let provider = MockProvider::new(vec![Ok(StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: SUMMARY.into(),
                }]
                .into(),
                ..Default::default()
            },
            usage,
            ..text_response(StopReason::EndTurn)
        })]);
        // The session owns the observer, on the stream the run reports to.
        let (raw_tx, mut rx) = unbounded_channel();
        let mut history = History::new(vec![Message::user("work".into())])
            .reporting_to(EventSender::new(raw_tx.clone(), 0));

        let result = summarize_steered_to(
            &provider,
            &mut history,
            None,
            CompactReason::Manual,
            |_, _| Verdict::Unchanged,
            &EventSender::new(raw_tx, 0),
        )
        .await;
        assert_eq!(result.unwrap(), DoneReason::Compact);

        let events: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .map(|e| e.event)
            .collect();
        let [
            AgentEvent::CompactionStarted,
            AgentEvent::ReplyStarted { .. },
            AgentEvent::TurnComplete(turn),
            AgentEvent::HistoryReplaced { messages: landed },
            AgentEvent::CompactionDone {
                context_size_after,
                context_window,
                summary,
                ..
            },
            AgentEvent::Done {
                usage: done_usage,
                context_size,
                context_window: done_window,
                ..
            },
        ] = events.as_slice()
        else {
            panic!("{events:?}");
        };
        assert_eq!(summary, SUMMARY);
        assert_eq!(landed.as_slice(), history.as_slice());
        assert_eq!(*done_usage, usage);
        assert_eq!(context_size, context_size_after);
        let session_window = default_model().context_window;
        assert_eq!(
            [turn.context_window, *context_window, *done_window],
            [session_window; 3]
        );
    }

    #[test_case(None, None, false, false ; "no_instructions")]
    #[test_case(Some(CONFIG_EXTRA), None, true, false ; "config_only")]
    #[test_case(None, Some(REQUEST_EXTRA), false, true ; "request_only")]
    #[test_case(Some(CONFIG_EXTRA), Some(REQUEST_EXTRA), true, true ; "both_kept")]
    #[test_case(Some(CONFIG_EXTRA), Some("   "), true, false ; "blank_request_ignored")]
    #[test_case(Some(" \n "), Some(REQUEST_EXTRA), false, true ; "blank_config_ignored")]
    fn summary_prompt_appends_instructions(
        config_extra: Option<&str>,
        request: Option<&str>,
        has_config: bool,
        has_request: bool,
    ) {
        let prompt = summary_prompt(&SummaryInputs {
            instructions: join_lines([config_extra, request]),
            ..SummaryInputs::default()
        });

        assert!(prompt.starts_with(FALLBACK_PROMPT));
        assert_eq!(
            prompt.len() > FALLBACK_PROMPT.len(),
            has_config || has_request
        );
        assert_eq!(prompt.contains(CONFIG_EXTRA), has_config);
        assert_eq!(prompt.contains(REQUEST_EXTRA), has_request);
    }

    const LAYER_PLUGIN: &str = "condenser";
    const LAYER_TEXT: &str = "Written by the layer";
    const SUMMARY_FAILURE: &str = "model not found";
    const NOT_FOUND_STATUS: u16 = 404;
    const RATE_LIMITED_STATUS: u16 = 429;
    const LAYER_INPUT_MSG: &str = "the layer's input replaces the transcript";
    const SUMMARY_PAIR_LEN: usize = 2;
    /// Longer than any test takes, so a cache only goes cold on purpose.
    const CACHE_TTL: Duration = Duration::from_secs(60 * 60);
    /// What a narrowed summary read, then the whole one that landed.
    const PARTIAL_INPUT: u64 = 1_000;
    const WHOLE_INPUT: u64 = 3_000;

    fn layer_answer() -> CompactAnswer {
        CompactAnswer {
            result: CompactResult {
                messages: vec![Message::user(LAYER_TEXT.into())],
                summary: LAYER_TEXT.into(),
                resume: None,
            },
            plugin: Some(LAYER_PLUGIN.into()),
            author: Some(LAYER_PLUGIN.into()),
        }
    }

    /// Asks for the summary with `inputs` the way the bottom of the chain
    /// does, after the layers passed them down.
    fn ask(
        req: &CompactJob,
        inputs: SummaryInputs,
    ) -> Option<oneshot::Receiver<Result<Served, String>>> {
        req.link.note_asked(&inputs);
        req.link.open(inputs)
    }

    /// A layer that hands the bottom of the chain `inputs`, waits for the
    /// summary, then answers nothing, as a layer failing after `prev` does.
    fn serve_then_fail(
        inputs: impl Fn() -> SummaryInputs + Send + Sync + 'static,
    ) -> impl Fn(CompactJob) -> BoxFuture<'static, Option<CompactAnswer>> + Send + Sync + 'static
    {
        move |req: CompactJob| -> BoxFuture<'static, Option<CompactAnswer>> {
            let reply = ask(&req, inputs());
            Box::pin(async move {
                if let Some(reply) = reply {
                    let _ = reply.await;
                }
                None
            })
        }
    }

    /// A layer that hands the bottom of the chain `inputs` and answers with
    /// the summary it gets, as one that only looks does.
    fn serve_then_pass(
        inputs: impl Fn() -> SummaryInputs + Send + Sync + 'static,
    ) -> impl Fn(CompactJob) -> BoxFuture<'static, Option<CompactAnswer>> + Send + Sync + 'static
    {
        move |req: CompactJob| -> BoxFuture<'static, Option<CompactAnswer>> {
            let reply = ask(&req, inputs());
            Box::pin(async move {
                let served = reply?.await.ok()?.ok()?;
                Some(CompactAnswer {
                    result: served.result,
                    plugin: None,
                    author: None,
                })
            })
        }
    }

    /// A layer that asks for the summary, waits for it, then answers with
    /// its own result.
    fn serve_then_answer(req: CompactJob) -> BoxFuture<'static, Option<CompactAnswer>> {
        let reply = ask(&req, SummaryInputs::default());
        Box::pin(async move {
            let _ = reply?.await;
            Some(layer_answer())
        })
    }

    async fn compact_with_layer(
        provider: &MockProvider,
        history: &mut History,
        carry_len: usize,
        layer: impl Fn(CompactJob) -> BoxFuture<'static, Option<CompactAnswer>> + Send + Sync + 'static,
    ) -> Result<Option<String>, AgentError> {
        let registry = ToolRegistry::new();
        script_compact(&registry, layer);
        let model = default_model();
        let cancel = CancelToken::none();
        let config = AgentConfig {
            post_compaction_instructions: Some(POST.into()),
            ..Default::default()
        };
        compact_head(
            provider,
            &model,
            provider,
            history,
            &test_hooks(&registry, None, &model, &cancel),
            &config,
            CompactSteer::manual(),
            carry_len,
            &RunLedger::default(),
        )
        .await
    }

    fn texts(history: &History) -> Vec<Option<&str>> {
        history
            .as_slice()
            .iter()
            .map(Message::first_text_content)
            .collect()
    }

    /// A layer may hand back messages it was given, one of the tail too. Both
    /// landings keep as many messages and start with the same one.
    #[tokio::test]
    async fn what_a_layer_hands_back_gets_an_id_of_its_own() {
        let (reports, _told) = unbounded_channel();
        let tail = Message {
            created_at: Some(1),
            ..Message::user(CARRIED.into())
        };
        let mut history = History::new(Vec::new()).reporting_to(EventSender::new(reports, 0));
        history.replace(vec![Message::user(KEPT_TEXT.into()), tail]);
        let carried = history.as_slice().last().cloned();
        let provider = MockProvider::new(Vec::new());
        let mut heads = Vec::new();
        for _ in 0..2 {
            compact_with_layer(&provider, &mut history, 1, |req| {
                let mut answer = layer_answer();
                let given = [req.transcript.first(), req.transcript.last()];
                let given = given.into_iter().flatten().cloned();
                answer.result.messages.splice(..0, given);
                Box::pin(ready(Some(answer)))
            })
            .await
            .unwrap();

            let landed = history.as_slice();
            assert_eq!(landed.last(), carried.as_ref());
            let names: HashSet<_> = landed.iter().map(|m| m.message_id.clone()).collect();
            assert_eq!(names.len(), landed.len());
            heads.push(landed[..1].to_vec());
        }
        assert!(!has_same_head(&heads[0], &heads[1]));
    }

    /// The mock holds no responses, so a summary request would panic.
    #[tokio::test]
    async fn a_layer_result_replaces_the_summarized_part() {
        let provider = MockProvider::new(Vec::new());
        let mut history = History::new(vec![
            Message::user(KEPT_TEXT.into()),
            Message::user(CARRIED.into()),
        ]);

        let plugin = compact_with_layer(&provider, &mut history, 1, |_| {
            Box::pin(ready(Some(layer_answer())))
        })
        .await
        .unwrap();

        assert_eq!(plugin.as_deref(), Some(LAYER_PLUGIN));
        assert_eq!(
            texts(&history),
            [Some(LAYER_TEXT), Some(POST), Some(CARRIED)]
        );
    }

    /// The mark names who wrote the messages, so `req.previous` goes back to
    /// them alone. `CompactionDone` names who gets the credit, and a layer
    /// that only rewrote the summary gets it too.
    #[test_case(Some(LAYER_PLUGIN), Some(LAYER_PLUGIN) ; "layer_wrote_the_messages")]
    #[test_case(Some(LAYER_PLUGIN), None ; "layer_rewrote_only_the_summary")]
    #[test_case(None, None ; "maki_wrote_it")]
    #[tokio::test]
    async fn the_mark_names_the_author_and_the_event_the_credit(
        credit: Option<&'static str>,
        author: Option<&'static str>,
    ) {
        let provider = MockProvider::new(Vec::new());
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let plugin = compact_with_layer(&provider, &mut history, 0, move |_| {
            Box::pin(ready(Some(CompactAnswer {
                plugin: credit.map(Into::into),
                author: author.map(Into::into),
                ..layer_answer()
            })))
        })
        .await
        .unwrap();

        assert_eq!(plugin.as_deref(), credit);
        assert_eq!(
            history.previous().and_then(|mark| mark.plugin).as_deref(),
            author
        );
    }

    #[tokio::test]
    async fn a_failed_chain_reuses_the_served_summary() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let plugin = compact_with_layer(
            &provider,
            &mut history,
            0,
            serve_then_fail(SummaryInputs::default),
        )
        .await
        .unwrap();

        assert_eq!(provider.requests.lock().unwrap().len(), 1);
        assert_eq!(plugin, None);
        assert_eq!(
            texts(&history),
            [Some(SUMMARY_QUESTION), Some("response"), Some(POST)]
        );
    }

    /// The mock holds one response, so a second request would panic.
    #[tokio::test]
    async fn a_failed_summary_is_not_requested_twice() {
        let provider = MockProvider::new(vec![Err(AgentError::api(
            NOT_FOUND_STATUS,
            SUMMARY_FAILURE,
        ))]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let result = compact_with_layer(
            &provider,
            &mut history,
            0,
            serve_then_fail(SummaryInputs::default),
        )
        .await;

        let err = result.err().unwrap().to_string();
        assert!(err.contains(SUMMARY_FAILURE), "{err}");
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
        assert_eq!(texts(&history), [Some(KEPT_TEXT)]);
    }

    #[test_case(
        || SummaryInputs { system: Some(LAYER_TEXT.into()), ..Default::default() },
        |sent, _| assert_eq!(sent.len(), 1, "a whole summary is paid once"),
        |systems| assert_eq!(systems, [LAYER_TEXT])
        ; "system"
    )]
    #[test_case(
        || SummaryInputs { input: Some(vec![Given::New(Box::new(Message::user(LAYER_TEXT.into())))]), ..Default::default() },
        |sent, transcript| {
            assert_eq!(sent[0][0].first_text_content(), Some(LAYER_TEXT));
            assert_eq!(sent[0].len(), 2, "{LAYER_INPUT_MSG}");
            assert_eq!(sent[1][..transcript.len()], *transcript, "the whole part, after a failed narrowing layer");
        },
        |systems| assert_eq!(systems, [FALLBACK_SYSTEM; 2])
        ; "input"
    )]
    #[tokio::test]
    async fn layer_inputs_reach_the_summarizer(
        inputs: fn() -> SummaryInputs,
        check_sent: fn(&[Vec<Message>], &[Message]),
        check_systems: fn(&[String]),
    ) {
        let provider = MockProvider::new(vec![
            Ok(text_response(StopReason::EndTurn)),
            Ok(text_response(StopReason::EndTurn)),
        ]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let transcript = history.as_slice().to_vec();

        compact_with_layer(&provider, &mut history, 0, serve_then_fail(inputs))
            .await
            .unwrap();

        check_sent(&provider.requests.lock().unwrap(), &transcript);
        check_systems(&provider.systems.lock().unwrap());
    }

    fn instructions() -> String {
        format!("{REQUEST_EXTRA}\n{LAYER_EXTRA}")
    }

    /// A line the prompt holds is not repeated. Every other line, like one a
    /// layer read but did not place, is appended, and maki's own prompt takes
    /// them all.
    #[test_case(Some(format!("{LAYER_TEXT}\n{}", instructions())), false ; "placed_lines_are_not_repeated")]
    #[test_case(Some(LAYER_TEXT.into()), false ; "read_but_unplaced_lines_are_appended")]
    #[test_case(Some(format!("{LAYER_TEXT}\n{REQUEST_EXTRA}")), false ; "partial_placement_appends_the_missing_lines")]
    #[test_case(None, false ; "no_prompt_falls_back_with_all")]
    #[test_case(None, true ; "fork")]
    #[tokio::test]
    async fn each_instruction_line_reaches_the_summarizer_once(prompt: Option<String>, fork: bool) {
        let model = default_model();
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]).warm();
        let mut history = live_session(&model, Some(RequestOptions::default()));
        let mode = if fork {
            SummaryMode::Fork
        } else {
            SummaryMode::Summary
        };

        compact_forked(
            CompactReason::Manual,
            &provider,
            &provider,
            &mut history,
            &model,
            move || SummaryInputs {
                prompt: prompt.clone(),
                instructions: Some(instructions()),
                mode,
                ..Default::default()
            },
            &RunLedger::default(),
        )
        .await
        .unwrap();

        let requests = provider.requests.lock().unwrap();
        let sent = requests[0].last().unwrap().first_text_content().unwrap();
        assert_eq!(sent.starts_with(FORK_TEXT_ONLY), fork, "{sent}");
        for line in [REQUEST_EXTRA, LAYER_EXTRA] {
            assert_eq!(sent.matches(line).count(), 1, "{sent}");
        }
    }

    /// The layer answers nothing at once, as one failing before or right after
    /// `prev` does. The host summarizes with whatever the layers asked for.
    #[test_case(false, FALLBACK_SYSTEM ; "door_left_shut")]
    #[test_case(true, LAYER_TEXT ; "door_opened_then_torn")]
    #[tokio::test]
    async fn an_unserved_chain_falls_back_to_the_host_summary(open: bool, system: &str) {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let plugin = compact_with_layer(&provider, &mut history, 0, move |req| {
            if open {
                let _ = ask(
                    &req,
                    SummaryInputs {
                        system: Some(LAYER_TEXT.into()),
                        ..Default::default()
                    },
                );
            }
            Box::pin(ready(None))
        })
        .await
        .unwrap();

        assert_eq!(plugin, None);
        assert_eq!(*provider.systems.lock().unwrap(), [system]);
    }

    /// The mock holds no responses, so a summary request would panic.
    #[tokio::test]
    async fn esc_during_the_chain_cancels() {
        let provider = MockProvider::new(Vec::new());
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let (trigger, cancel) = CancelToken::new();
        let fire = trigger.handle();
        let registry = ToolRegistry::new();
        script_compact(&registry, move |_| {
            fire.fire();
            Box::pin(pending())
        });

        let (result, _) = compact_events(
            &provider,
            &mut history,
            &RunLedger::default(),
            &cancel,
            &bare_context(),
            &registry,
        )
        .await;

        assert_eq!(result.unwrap(), DoneReason::Cancelled);
        assert_eq!(texts(&history), [Some(KEPT_TEXT)]);
    }

    /// A layer that parks forever gives way after its time, while a summary
    /// that takes ten times that is waited out, as it is not the layer's.
    #[test_case(|_| Box::pin(pending()), None, 0 ; "parks_before_prev")]
    #[test_case(serve_then_answer, Some(LAYER_PLUGIN), AGENT_CHAIN_MAX.as_secs() * 10 ; "slow_summary")]
    #[tokio::test(start_paused = true)]
    async fn a_parked_layer_is_bounded_but_the_summary_is_not(
        layer: fn(CompactJob) -> BoxFuture<'static, Option<CompactAnswer>>,
        credited: Option<&str>,
        summary_secs: u64,
    ) {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))])
            .slow(Duration::from_secs(summary_secs));
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let plugin = compact_with_layer(&provider, &mut history, 0, layer)
            .await
            .unwrap();

        assert_eq!(plugin.as_deref(), credited);
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }

    /// Never answers, and says when it was asked and when its request went
    /// away.
    struct HangingProvider {
        asked: Mutex<Option<oneshot::Sender<()>>>,
        dropped: Arc<AtomicBool>,
    }

    struct SetOnDrop(Arc<AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl Provider for HangingProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let _request = SetOnDrop(Arc::clone(&self.dropped));
                if let Some(asked) = self.asked.lock().unwrap().take() {
                    let _ = asked.send(());
                }
                pending().await
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    /// The summary is in flight when the layer answers on its own, so it is
    /// dropped unfinished: the answer is in, and nobody is left to read it.
    #[tokio::test]
    async fn a_chain_answer_drops_the_in_flight_summary() {
        let (asked, summary_started) = oneshot::channel();
        let provider = HangingProvider {
            asked: Mutex::new(Some(asked)),
            dropped: Arc::default(),
        };
        let summary_started = Mutex::new(Some(summary_started));
        let registry = ToolRegistry::new();
        script_compact(&registry, move |req| {
            let reply = ask(&req, SummaryInputs::default());
            let started = summary_started.lock().unwrap().take();
            Box::pin(async move {
                let _reply = reply;
                let _ = started?.await;
                Some(layer_answer())
            })
        });
        let model = default_model();
        let cancel = CancelToken::none();
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let plugin = compact_head(
            &provider,
            &model,
            &provider,
            &mut history,
            &test_hooks(&registry, None, &model, &cancel),
            &AgentConfig::default(),
            CompactSteer::manual(),
            0,
            &RunLedger::default(),
        )
        .await
        .unwrap();

        assert_eq!(plugin.as_deref(), Some(LAYER_PLUGIN));
        assert!(provider.dropped.load(Ordering::SeqCst));
    }

    /// The size before is what the landed summary read. The narrowed summary
    /// was paid for too, and a driver's ledger can open with spend that read
    /// none of the transcript, but neither describes the session.
    #[tokio::test]
    async fn size_before_counts_only_the_landed_request() {
        let read = |input| {
            Ok(StreamResponse {
                usage: TokenUsage {
                    input,
                    ..Default::default()
                },
                ..text_response(StopReason::EndTurn)
            })
        };
        let provider = MockProvider::new(vec![read(PARTIAL_INPUT), read(WHOLE_INPUT)]);
        let mut history = History::new(vec![
            Message::user(KEPT_TEXT.into()),
            Message::user(CARRIED.into()),
        ]);
        let carried = RunTotals {
            usage: TokenUsage {
                input: CARRIED_INPUT,
                ..Default::default()
            },
            ..Default::default()
        };
        let registry = ToolRegistry::new();
        script_compact(
            &registry,
            serve_then_fail(|| SummaryInputs {
                input: Some(vec![Given::Transcript(0)]),
                ..Default::default()
            }),
        );

        let (result, events) = compact_events(
            &provider,
            &mut history,
            &RunLedger::carrying(&Arc::default(), carried),
            &CancelToken::none(),
            &bare_context(),
            &registry,
        )
        .await;

        assert_eq!(result.unwrap(), DoneReason::Compact);
        let sizes_before: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::CompactionDone {
                    context_size_before,
                    ..
                } => Some(u64::from(*context_size_before)),
                _ => None,
            })
            .collect();
        assert_eq!(sizes_before, [WHOLE_INPUT]);
    }

    /// What a resolution did, as far as the table below cares.
    #[derive(Debug, PartialEq)]
    enum Outcome {
        Use {
            plugin: Option<&'static str>,
            paid: Option<u32>,
        },
        AwaitServing,
        Summarize {
            whole: bool,
            system: Option<String>,
        },
        Fail,
    }

    fn outcome(resolution: Resolution<'_>) -> Outcome {
        match resolution {
            Resolution::Use(chosen) => Outcome::Use {
                plugin: chosen.answer.plugin.map(|_| LAYER_PLUGIN),
                paid: chosen.input_tokens,
            },
            Resolution::AwaitServing(_) => Outcome::AwaitServing,
            Resolution::Summarize(inputs) => Outcome::Summarize {
                whole: inputs.input.is_none(),
                system: inputs.system,
            },
            Resolution::Fail(_) => Outcome::Fail,
        }
    }

    const SERVED_INPUT: u32 = 2_000;

    fn served() -> Result<Served, AgentError> {
        Ok(Served {
            result: layer_answer().result,
            mode: SummaryMode::Summary,
            input_tokens: SERVED_INPUT,
        })
    }

    fn serving(whole: bool) -> Door<'static> {
        Door::Serving {
            whole,
            summary: Box::pin(pending()),
        }
    }

    /// One case per row: an answer wins and drops what is in flight, a whole
    /// summary is paid once, a failed one fails, and a partial one never
    /// replaces the whole part.
    #[test_case(true, || serving(true), Outcome::Use { plugin: Some(LAYER_PLUGIN), paid: None } ; "answer_drops_the_summary_in_flight")]
    #[test_case(true, || Door::Served { result: served(), whole: false }, Outcome::Use { plugin: Some(LAYER_PLUGIN), paid: Some(SERVED_INPUT) } ; "answer_over_a_served_summary")]
    #[test_case(false, || serving(true), Outcome::AwaitServing ; "whole_summary_in_flight")]
    #[test_case(false, || Door::Served { result: served(), whole: true }, Outcome::Use { plugin: None, paid: Some(SERVED_INPUT) } ; "whole_summary_served")]
    #[test_case(false, || Door::Served { result: Err(AgentError::EmptySummary), whole: true }, Outcome::Fail ; "summary_failed")]
    #[test_case(false, || serving(false), Outcome::Summarize { whole: true, system: Some(LAYER_TEXT.into()) } ; "partial_summary_in_flight")]
    #[test_case(false, || Door::Served { result: served(), whole: false }, Outcome::Summarize { whole: true, system: Some(LAYER_TEXT.into()) } ; "partial_summary_served")]
    #[test_case(false, || Door::Never, Outcome::Summarize { whole: true, system: Some(LAYER_TEXT.into()) } ; "never_served")]
    fn resolve_picks_one_outcome_per_row(
        answered: bool,
        door: fn() -> Door<'static>,
        expected: Outcome,
    ) {
        let asked = SummaryInputs {
            system: Some(LAYER_TEXT.into()),
            input: Some(vec![Given::Transcript(0)]),
            ..Default::default()
        };
        let answer = answered.then(layer_answer);

        assert_eq!(
            outcome(resolve(answer, door(), Some(asked), None)),
            expected
        );
    }

    #[test]
    fn a_chain_that_asked_nothing_gets_the_summary_with_the_instructions() {
        let Resolution::Summarize(inputs) = resolve(None, Door::Never, None, Some(instructions()))
        else {
            panic!("only a summary is left");
        };
        assert_eq!(inputs.instructions, Some(instructions()));
    }

    /// `req.previous` is what the last compaction wrote, without the
    /// post-compaction instructions after it, and only while all of it is
    /// summarized again. Carrying part of it would hand a layer a head it
    /// cannot replace.
    #[test_case(0, Some(SUMMARY_PAIR_LEN) ; "whole_head_summarized")]
    #[test_case(SUMMARY_PAIR_LEN, None ; "head_reaches_into_the_carried_part")]
    #[tokio::test]
    async fn previous_is_the_head_the_last_compaction_wrote(
        carry_len: usize,
        expected: Option<usize>,
    ) {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let config = AgentConfig {
            post_compaction_instructions: Some(POST.into()),
            ..Default::default()
        };
        summarize(
            &provider,
            &mut history,
            &mut ContextGauge::default(),
            &config,
            None,
            &CancelToken::none(),
        )
        .await
        .unwrap();
        let seen = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&seen);

        compact_with_layer(&provider, &mut history, carry_len, move |req| {
            *captured.lock().unwrap() = Some(req.previous.map(|head| head.len));
            Box::pin(ready(Some(layer_answer())))
        })
        .await
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), Some(expected));
    }

    const LIVE_SYSTEM: &str = "the session's own system prompt";
    const LIVE_TOOL: &str = "live_tool";
    const THOUGHT: &str = "thinking it over";
    const SIGNATURE: &str = "signed";
    const OTHER_SPEC: &str = "anthropic/claude-opus-5";
    const THINKING_BUDGET: u32 = 4_096;
    /// Above the thinking room and below the model's cap, so a request asks
    /// for exactly this, and not [`SUMMARY_OUTPUT_BUDGET`].
    const LIVE_OUTPUT_BUDGET: u32 = 20_000;

    fn thinking_reply(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: THOUGHT.into(),
                    signature: Some(SIGNATURE.into()),
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text { text: text.into() },
            ]
            .into(),
            ..Default::default()
        }
    }

    /// A session that sent requests for `model` with `sent`, under a frame
    /// built before its messages so their signatures stay.
    fn live_session(model: &Model, sent: Option<RequestOptions>) -> History {
        let mut history = History::new(Vec::new());
        let tools = RequestTools::assembled(
            json!([{ "name": LIVE_TOOL }]),
            &AgentConfig::default(),
            model,
        );
        fit_frame(
            &mut history,
            RunContext::fixed(LIVE_SYSTEM.into(), tools),
            None,
            model,
        );
        for message in [
            Message::user(KEPT_TEXT.into()),
            thinking_reply(LAYER_TEXT),
            Message::user(CARRIED.into()),
            thinking_reply(SUMMARY),
        ] {
            history.push(message);
        }
        if let Some(opts) = sent {
            history.note_sent(opts, LIVE_OUTPUT_BUDGET, Instant::now().into_std());
        }
        history
    }

    fn thinking_opts() -> RequestOptions {
        RequestOptions {
            thinking: ThinkingConfig::Budget(THINKING_BUDGET),
            ..Default::default()
        }
    }

    fn fork_inputs() -> SummaryInputs {
        SummaryInputs {
            mode: SummaryMode::Fork,
            ..Default::default()
        }
    }

    /// `summary` writes a summary and `session` serves the session model.
    /// The layer passes on what it is served.
    async fn compact_forked(
        reason: CompactReason,
        summary: &MockProvider,
        session: &MockProvider,
        history: &mut History,
        session_model: &Model,
        inputs: impl Fn() -> SummaryInputs + Send + Sync + 'static,
        ledger: &RunLedger,
    ) -> Result<Option<String>, AgentError> {
        let registry = ToolRegistry::new();
        script_compact(&registry, serve_then_pass(inputs));
        let cancel = CancelToken::none();
        compact_head(
            summary,
            &default_model(),
            session,
            history,
            &test_hooks(&registry, None, session_model, &cancel),
            &AgentConfig::default(),
            CompactSteer {
                reason,
                ..CompactSteer::manual()
            },
            0,
            ledger,
        )
        .await
    }

    /// The summary provider holds no responses, so a summary would panic.
    #[tokio::test]
    async fn fork_sends_the_live_prefix_and_keeps_only_text() {
        let model = default_model();
        let session = MockProvider::new(vec![Ok(StreamResponse {
            message: thinking_reply(SUMMARY),
            ..text_response(StopReason::EndTurn)
        })])
        .warm();
        let mut history = live_session(&model, Some(thinking_opts()));
        let transcript = history.as_slice().to_vec();
        let wire = history.request_prefix().unwrap().1.clone();

        compact_forked(
            CompactReason::Manual,
            &MockProvider::new(Vec::new()),
            &session,
            &mut history,
            &model,
            fork_inputs,
            &RunLedger::default(),
        )
        .await
        .unwrap();

        assert_eq!(*session.systems.lock().unwrap(), [LIVE_SYSTEM]);
        assert_eq!(*session.tools.lock().unwrap(), [wire]);
        assert_eq!(
            *session.opts.lock().unwrap(),
            [thinking_opts().clamped(&model)]
        );
        assert_eq!(
            *session.turn_outputs.lock().unwrap(),
            [Some(LIVE_OUTPUT_BUDGET)]
        );
        let requests = session.requests.lock().unwrap();
        let [sent] = requests.as_slice() else {
            panic!("{requests:?}");
        };
        assert_eq!(sent[..transcript.len()], transcript);
        assert_eq!(sent.len(), transcript.len() + 1);
        let prompt = sent.last().unwrap().first_text_content().unwrap();
        assert!(prompt.starts_with(FORK_TEXT_ONLY));
        assert_eq!(
            *history.as_slice()[1].content,
            [ContentBlock::Text {
                text: SUMMARY.into()
            }]
        );
    }

    /// One way a fork can stop paying, set up on a session that would
    /// otherwise fork.
    struct ForkCase {
        model: Model,
        history: History,
        cache_ttl: Option<Duration>,
        reason: CompactReason,
        input: Option<Vec<Given>>,
    }

    fn fork_case() -> ForkCase {
        let model = default_model();
        ForkCase {
            history: live_session(&model, Some(thinking_opts())),
            model,
            cache_ttl: Some(CACHE_TTL),
            reason: CompactReason::Manual,
            input: None,
        }
    }

    /// Whichever provider gets the one request tells which route ran. Late
    /// tools are left to `History::sent_prefix`'s own cases.
    #[test_case(|_| {}, true ; "whole_input")]
    #[test_case(|case| case.input = Some((0..case.history.len()).map(Given::Transcript).collect()), true ; "whole_input_by_identity")]
    #[test_case(|case| case.history = live_session(&case.model, None), false ; "fresh_frame")]
    #[test_case(|case| case.input = Some(vec![Given::Transcript(0), Given::Transcript(1)]), false ; "narrowed_input")]
    #[test_case(|case| case.cache_ttl = Some(Duration::ZERO), false ; "stale")]
    #[test_case(|case| case.cache_ttl = None, false ; "unknown_cache")]
    #[test_case(|case| case.reason = CompactReason::Overflow, false ; "overflow")]
    #[test_case(|case| case.model.context_window = LIVE_OUTPUT_BUDGET, false ; "budget_does_not_fit")]
    #[test_case(|case| case.model.pricing = ModelPricing::per_million(3.0, 15.0, 0.0, 3.0), false ; "no_cache_discount")]
    #[test_case(|case| { case.history.strip_thinking(); }, false ; "rewritten_history")]
    #[test_case(|case| case.history = live_session(&Model::from_spec(OTHER_SPEC).unwrap(), Some(thinking_opts())), false ; "switched_model")]
    #[tokio::test]
    async fn fork_only_extends_a_warm_sent_request(change: fn(&mut ForkCase), forked: bool) {
        let mut case = fork_case();
        change(&mut case);
        let ForkCase {
            model,
            mut history,
            cache_ttl,
            reason,
            input,
        } = case;
        let reply = || vec![Ok(text_response(StopReason::EndTurn))];
        let summary = MockProvider::new(reply());
        let session = MockProvider {
            cache_ttl,
            ..MockProvider::new(reply())
        };

        compact_forked(
            reason,
            &summary,
            &session,
            &mut history,
            &model,
            move || SummaryInputs {
                input: input.clone(),
                ..fork_inputs()
            },
            &RunLedger::default(),
        )
        .await
        .unwrap();

        let asked = |provider: &MockProvider| provider.requests.lock().unwrap().len();
        assert_eq!(
            (asked(&session), asked(&summary)),
            (usize::from(forked), usize::from(!forked))
        );
    }

    fn tool_call_reply() -> Result<StreamResponse, AgentError> {
        let mut reply = thinking_reply(SUMMARY);
        Arc::make_mut(&mut reply.content).extend_from_slice(&tool_use(LIVE_TOOL).content);
        Ok(StreamResponse {
            message: reply,
            ..text_response(StopReason::ToolUse)
        })
    }

    fn empty_reply() -> Result<StreamResponse, AgentError> {
        Ok(StreamResponse {
            message: Message {
                role: Role::Assistant,
                ..Default::default()
            },
            ..text_response(StopReason::EndTurn)
        })
    }

    const BAD_REQUEST_STATUS: u16 = 400;
    /// Quotes room for less than [`LIVE_OUTPUT_BUDGET`], which a planned
    /// budget would be retried at.
    const BUDGET_OVERFLOW: &str =
        "input length and `max_tokens` exceed context limit: 30000 + 20000 > 40000";

    /// The session provider holds one response, so a retry would panic, and
    /// a wait would hang. A smaller replayed budget would miss the cache.
    #[test_case(|| Ok(text_response(StopReason::MaxTokens)) ; "truncated")]
    #[test_case(|| Ok(text_response(StopReason::Refusal)) ; "refused_midway")]
    #[test_case(empty_reply ; "empty")]
    #[test_case(tool_call_reply ; "called_tools")]
    #[test_case(|| Err(AgentError::api(RATE_LIMITED_STATUS, SUMMARY_FAILURE)) ; "rate_limited")]
    #[test_case(|| Err(overflow_error()) ; "overflow")]
    #[test_case(|| Err(AgentError::api(BAD_REQUEST_STATUS, BUDGET_OVERFLOW)) ; "budget_overflow")]
    #[test_case(|| Err(AgentError::api(NOT_FOUND_STATUS, SUMMARY_FAILURE)) ; "error")]
    #[tokio::test]
    async fn a_fork_fault_summarizes_instead(reply: fn() -> Result<StreamResponse, AgentError>) {
        let model = default_model();
        let session = MockProvider::new(vec![reply()]).warm();
        let summary = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = live_session(&model, Some(thinking_opts()));

        compact_forked(
            CompactReason::Manual,
            &summary,
            &session,
            &mut history,
            &model,
            fork_inputs,
            &RunLedger::default(),
        )
        .await
        .unwrap();

        assert_eq!(session.requests.lock().unwrap().len(), 1);
        assert_eq!(*summary.systems.lock().unwrap(), [FALLBACK_SYSTEM]);
        assert_eq!(texts(&history), [Some(SUMMARY_QUESTION), Some("response")]);
    }

    /// A summary cut at the full budget is asked once for a shorter one, and
    /// one cut at a squeezed budget is pruned instead. Still cut, it lands
    /// unless the user typed `/compact`. The mock holds exactly {attempts}
    /// responses, so one more retry would panic.
    #[test_case(CompactReason::Manual, None, 2, false ; "manual_fails")]
    #[test_case(CompactReason::Auto, None, 2, true ; "auto_lands")]
    #[test_case(CompactReason::Requested, None, 2, true ; "requested_lands")]
    #[test_case(CompactReason::Overflow, None, 2, true ; "overflow_lands")]
    #[test_case(CompactReason::Manual, Some(SUMMARY_OUTPUT_BUDGET), MAX_SUMMARY_ATTEMPTS, false ; "squeezed_manual_fails_after_its_retries")]
    #[test_case(CompactReason::Overflow, Some(SUMMARY_OUTPUT_BUDGET), MAX_SUMMARY_ATTEMPTS, true ; "squeezed_overflow_lands_on_the_last_attempt")]
    #[tokio::test]
    async fn a_cut_summary_lands_unless_manual(
        reason: CompactReason,
        summary_window: Option<u32>,
        attempts: u32,
        lands: bool,
    ) {
        let provider = MockProvider::new(
            (0..attempts)
                .map(|_| Ok(text_response(StopReason::MaxTokens)))
                .collect(),
        );
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let registry = ToolRegistry::new();
        let model = default_model();
        let summary_model = summary_window.map_or_else(default_model, small_context_model);
        let cancel = CancelToken::none();

        let result = compact_head(
            &provider,
            &summary_model,
            &provider,
            &mut history,
            &test_hooks(&registry, None, &model, &cancel),
            &AgentConfig::default(),
            CompactSteer {
                reason,
                ..CompactSteer::manual()
            },
            0,
            &RunLedger::default(),
        )
        .await;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), attempts as usize);
        let asked_shorter = requests
            .last()
            .unwrap()
            .last()
            .and_then(Message::first_text_content)
            .is_some_and(|prompt| prompt.ends_with(SHORTER_SUMMARY));
        assert_eq!(asked_shorter, summary_window.is_none());
        if lands {
            result.unwrap();
            assert_eq!(texts(&history), [Some(SUMMARY_QUESTION), Some("response")]);
        } else {
            assert!(matches!(result, Err(AgentError::TruncatedSummary)));
            assert_eq!(texts(&history), [Some(KEPT_TEXT)]);
        }
    }

    /// The summary provider holds no responses, so a fallback would panic.
    #[tokio::test]
    async fn a_cancelled_fork_does_not_fall_back() {
        let model = default_model();
        let session = MockProvider::new(vec![Err(AgentError::Cancelled)]).warm();
        let mut history = live_session(&model, Some(thinking_opts()));
        let transcript = history.as_slice().to_vec();

        let result = compact_forked(
            CompactReason::Manual,
            &MockProvider::new(Vec::new()),
            &session,
            &mut history,
            &model,
            fork_inputs,
            &RunLedger::default(),
        )
        .await;

        assert!(matches!(result, Err(AgentError::Cancelled)));
        assert_eq!(history.as_slice(), transcript);
    }

    #[tokio::test]
    async fn fork_bills_the_session_rate() {
        const INPUT_TOKENS: u64 = 1_000;
        const OUTPUT_TOKENS: u64 = 100;
        let usage = TokenUsage {
            input: INPUT_TOKENS,
            output: OUTPUT_TOKENS,
            ..Default::default()
        };
        let mut model = default_model();
        model.supports_fast_override = Some(FastSupport::Supported);
        model.pricing = ModelPricing {
            input: 1.0,
            output: 2.0,
            fast: Some(FastPricing {
                input: 3.0,
                output: 6.0,
            }),
            ..Default::default()
        };
        let session = MockProvider::new(vec![Ok(StreamResponse {
            usage,
            ..text_response(StopReason::EndTurn)
        })])
        .warm();
        let fast = RequestOptions {
            fast: true,
            ..Default::default()
        };
        let mut history = live_session(&model, Some(fast));
        let ledger = RunLedger::default();

        compact_forked(
            CompactReason::Manual,
            &MockProvider::new(Vec::new()),
            &session,
            &mut history,
            &model,
            fork_inputs,
            &ledger,
        )
        .await
        .unwrap();

        assert!(session.opts.lock().unwrap()[0].fast);
        let totals = ledger.totals();
        assert_eq!(totals.cost, model.billed_cost(&usage, true));
        assert_eq!(totals.list_cost, model.list_cost(&usage, true));
    }

    /// A summary is billed to the session like any other round, so it reaches
    /// the ledger under the model that wrote it.
    #[tokio::test]
    async fn a_compaction_round_reaches_the_session_ledger() {
        const INPUT_TOKENS: u64 = 1_000;
        const OUTPUT_TOKENS: u64 = 100;
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let ledger = RunLedger::default().with_usage(Some(Arc::new(UsageLog::new(
            tmp.path().to_path_buf(),
            id,
            Arc::new(ArcSwap::from_pointee(LEDGER_PROJECT.to_owned())),
        ))));
        let provider = MockProvider::new(vec![Ok(StreamResponse {
            usage: TokenUsage {
                input: INPUT_TOKENS,
                output: OUTPUT_TOKENS,
                ..Default::default()
            },
            ..text_response(StopReason::EndTurn)
        })])
        .warm();
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);

        let (result, _) = compact_events(
            &provider,
            &mut history,
            &ledger,
            &CancelToken::none(),
            &bare_context(),
            &ToolRegistry::new(),
        )
        .await;
        assert_eq!(result.unwrap(), DoneReason::Compact);

        flush().await;
        let rows = usage_scan(tmp.path()).unwrap();
        let recorded = rows.get(&id).expect("the round is recorded");
        let [row] = recorded.as_slice() else {
            panic!("expected one row, got {}", recorded.len());
        };
        assert_eq!(row.model, default_model().spec());
        assert_eq!(row.usage.input, INPUT_TOKENS);
        assert_eq!(row.usage.output, OUTPUT_TOKENS);
    }

    #[tokio::test]
    async fn compact_preparation_removes_orphan_result_and_tool_image() {
        use std::sync::Arc;

        use maki_providers::{ImageMediaType, ImageSource};

        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let image =
            ContentBlock::image(ImageSource::new(ImageMediaType::Png, Arc::from("aGVsbG8=")));
        let mut orphan = Message {
            role: Role::User,
            content: vec![tool_result("orphan"), image.clone()].into(),
            ..Default::default()
        };
        Arc::make_mut(&mut orphan.content).push(ContentBlock::Text {
            text: "keep text".into(),
        });
        let chat_image = Message {
            role: Role::User,
            content: vec![image].into(),
            ..Default::default()
        };
        let mut history = History::new(vec![orphan, chat_image]);
        summarize_history(&provider, &mut history, 0, None, &AgentConfig::default()).await;

        let requests = provider.requests.lock().unwrap();
        let request = &requests[0];
        assert!(
            !request
                .iter()
                .flat_map(|message| message.content.iter())
                .any(|block| matches!(
                    block,
                    ContentBlock::ToolResult { .. } | ContentBlock::Image { .. }
                ))
        );
        assert!(
            request
                .iter()
                .flat_map(|message| message.content.iter())
                .any(|block| matches!(block, ContentBlock::Text { text } if text == "keep text"))
        );
        assert!(request.iter().flat_map(|message| message.content.iter()).any(
            |block| matches!(block, ContentBlock::Text { text } if text == IMAGE_PLACEHOLDER)
        ));
    }

    #[test_case(159_999, 0,       0,       0,      200_000, false ; "below_threshold")]
    #[test_case(160_000, 0,       0,       0,      200_000, true  ; "at_threshold")]
    #[test_case(100,     0,       0,       0,      100,     true  ; "tiny_context_window")]
    #[test_case(5_000,   165_000, 10_000,  0,      200_000, true  ; "cached_tokens_count_toward_overflow")]
    #[test_case(100_000, 0,       0,       80_000, 200_000, true  ; "output_tokens_count_toward_overflow")]
    #[test_case(262_144, 0,       0,       0,      262_144, true  ; "equal_context_and_max_output")]
    #[test_case(51_199,  0,       0,       0,      64_000,  false ; "small_window_below_scaled_threshold")]
    #[test_case(51_200,  0,       0,       0,      64_000,  true  ; "small_window_at_scaled_threshold")]
    // The output floor alone is the whole window here, so without a ceiling on
    // the reservation every one of these would overflow on an empty transcript.
    #[test_case(2_047,   0,       0,       0,      4_096,   false ; "llama_cpp_default_window_is_usable")]
    #[test_case(2_048,   0,       0,       0,      4_096,   true  ; "llama_cpp_default_window_still_compacts")]
    #[test_case(0,       0,       0,       0,      1_024,   false ; "an_empty_transcript_never_overflows")]
    fn overflow_detection(
        input: u64,
        cache_read: u64,
        cache_creation: u64,
        output: u64,
        ctx_window: u32,
        expected: bool,
    ) {
        let model = small_context_model(ctx_window);
        let usage = TokenUsage {
            input,
            output,
            cache_read,
            cache_creation,
            ..Default::default()
        };
        assert_eq!(
            is_overflow(usage.context_tokens(), &model, &AgentConfig::default()),
            expected
        );
    }

    #[test_case(CompactionBuffer::Tokens(10_000), 53_999, false ; "explicit_tokens_below")]
    #[test_case(CompactionBuffer::Tokens(10_000), 54_000, true  ; "explicit_tokens_honored")]
    #[test_case(CompactionBuffer::Percent(50),    32_000, true  ; "explicit_percent_at_threshold")]
    // A buffer under the output floor cannot leave a turn room to answer.
    #[test_case(CompactionBuffer::Tokens(1_000),  60_000, true  ; "buffer_below_the_output_floor_is_raised")]
    fn overflow_with_explicit_buffer(buffer: CompactionBuffer, input: u64, expected: bool) {
        let model = small_context_model(64_000);
        let config = AgentConfig {
            compaction_buffer: buffer,
            ..AgentConfig::default()
        };
        assert_eq!(is_overflow(input, &model, &config), expected);
    }

    #[test]
    fn strip_images_replaces_with_placeholder() {
        use maki_providers::{ImageMediaType, ImageSource};
        use std::sync::Arc;
        let source = ImageSource::new(ImageMediaType::Png, Arc::from("abc"));
        let mut messages = vec![Message::user_with_images("hello".into(), vec![source])];
        strip_images(&mut messages);
        assert_eq!(messages[0].content.len(), 2);
        assert!(
            matches!(&messages[0].content[0], ContentBlock::Text { text } if text == IMAGE_PLACEHOLDER)
        );
        assert!(matches!(&messages[0].content[1], ContentBlock::Text { text } if text == "hello"));
    }

    #[test]
    fn strip_thinking_removes_thinking_blocks() {
        let mut messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: Some("sig".into()),
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text {
                    text: "hello".into(),
                },
                ContentBlock::RedactedThinking {
                    data: "opaque".into(),
                },
                ContentBlock::EncryptedReasoning {
                    reasoning_id: None,
                    model: None,
                    data: "opaque".into(),
                },
            ]
            .into(),
            ..Default::default()
        }];
        strip_thinking(&mut messages);
        assert_eq!(messages[0].content.len(), 1);
        assert!(matches!(&messages[0].content[0], ContentBlock::Text { text } if text == "hello"));
    }

    #[test_case(OLD_RESULT.len() + NEW_RESULT.len(), &[OLD_RESULT, NEW_RESULT] ; "whole_tail_fits")]
    #[test_case(NEW_RESULT.len(), &[TOOL_RESULT_PLACEHOLDER, NEW_RESULT] ; "only_newest_fits")]
    #[test_case(NEW_RESULT.len() - 1, &[OLD_RESULT, TOOL_RESULT_PLACEHOLDER] ; "oversized_newest_spares_the_older_ones")]
    fn collapse_tool_results_budgets_the_tail(budget: usize, expected: &[&str]) {
        let mut messages = vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::tool_result("t1", OLD_RESULT, false),
                ContentBlock::tool_result("t2", NEW_RESULT, false),
                ContentBlock::Text {
                    text: KEPT_TEXT.into(),
                },
            ]
            .into(),
            ..Default::default()
        }];
        collapse_tool_results(&mut messages, budget);

        for (block, expected) in messages[0].content.iter().zip(expected) {
            assert!(
                matches!(block, ContentBlock::ToolResult { content, .. } if content == expected)
            );
        }
        assert!(
            matches!(&messages[0].content[2], ContentBlock::Text { text } if text == KEPT_TEXT)
        );
    }

    /// The layer flips the host's pick, and its index past the end is dropped
    /// rather than trusted.
    #[tokio::test]
    async fn prepare_layer_picks_what_collapses() {
        const TOOL: &str = "read";
        const OUT_OF_RANGE: usize = 99;
        let mut messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::tool_use("t1", TOOL, json!({})),
                    ContentBlock::tool_use("t2", TOOL, json!({})),
                ]
                .into(),
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::tool_result("t1", OLD_RESULT, false),
                    ContentBlock::tool_result("t2", NEW_RESULT, true),
                ]
                .into(),
                ..Default::default()
            },
        ];
        let registry = ToolRegistry::new();
        let seen = script(&registry, |_, _| {
            Verdict::Replaced(json!({ FIELD_COLLAPSE: [2, OUT_OF_RANGE] }))
        });
        let model = default_model();
        let cancel = CancelToken::none();

        prepare_collapse(
            &test_hooks(&registry, None, &model, &cancel),
            &mut messages,
            NEW_RESULT.len(),
        )
        .await;

        let (slot, value) = seen.lock().unwrap()[0].clone();
        assert_eq!(slot, AgentSlot::CompactPrepare);
        assert_eq!(value[FIELD_COLLAPSE], json!([1]));
        assert_eq!(value["results"][0]["tool"], TOOL);
        assert_eq!(value["results"][0]["is_error"], false);
        assert_eq!(value["results"][1]["is_error"], true);
        let contents: Vec<&str> = messages[1]
            .content
            .iter()
            .map(|b| match b {
                ContentBlock::ToolResult { content, .. } => content.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(contents, [OLD_RESULT, TOOL_RESULT_PLACEHOLDER]);
    }

    fn tool_use(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(id, "bash", serde_json::json!({}))].into(),
            ..Default::default()
        }
    }

    fn tool_result(id: &str) -> ContentBlock {
        ContentBlock::tool_result(id, "output", false)
    }

    #[track_caller]
    fn assert_tool_results_have_calls(messages: &[Message]) {
        for (index, message) in messages.iter().enumerate() {
            for block in message.content.iter() {
                let ContentBlock::ToolResult { tool_use_id, .. } = block else {
                    continue;
                };
                assert!(matches!(message.role, Role::User));
                assert!(index > 0);
                assert!(
                    messages[index - 1]
                        .tool_uses()
                        .any(|(id, _, _)| id == tool_use_id)
                );
            }
        }
    }

    #[tokio::test]
    async fn compact_history_retries_without_reproduced_orphan() {
        const TOOL_USE_ID: &str = "call_dMZDTpEfz2JxMvFbqFHua1Zy";

        let provider = MockProvider::new(vec![
            Err(overflow_error()),
            Err(overflow_error()),
            Ok(text_response(StopReason::EndTurn)),
        ]);
        let mut history = History::new(vec![
            Message::user("request".into()),
            tool_use(TOOL_USE_ID),
            Message {
                role: Role::User,
                content: vec![tool_result(TOOL_USE_ID)].into(),
                ..Default::default()
            },
            Message::user("prompt".into()),
        ]);
        summarize_history(&provider, &mut history, 0, None, &AgentConfig::default()).await;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0]
            .iter()
            .flat_map(|message| message.content.iter())
            .any(|block| matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == TOOL_USE_ID)));
        // Attempt 1 only collapses the result, attempt 2 drops the round.
        assert!(requests[1]
            .iter()
            .flat_map(|message| message.content.iter())
            .any(|block| matches!(block, ContentBlock::ToolResult { content, .. } if content == TOOL_RESULT_PLACEHOLDER)));
        assert!(
            !requests[2]
                .iter()
                .flat_map(|message| message.content.iter())
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        );
    }

    const NO_COLLAPSE_MSG: &str =
        "with no tool result to collapse the retry must prune instead of resending";

    /// A summary cut at a budget the window squeezed did not fit, like an
    /// overflow, and is cured the same way, even compacting for an overflow.
    /// Cut at the full budget it is asked for a shorter one instead, see
    /// `a_cut_summary_lands_unless_manual`.
    #[test_case(|| Err(overflow_error()), None ; "overflow")]
    #[test_case(|| Ok(text_response(StopReason::MaxTokens)), Some(SUMMARY_OUTPUT_BUDGET) ; "truncated_under_a_squeezed_budget")]
    #[tokio::test]
    async fn compact_history_prunes_when_there_is_nothing_to_collapse(
        first: fn() -> Result<StreamResponse, AgentError>,
        summary_window: Option<u32>,
    ) {
        let provider = MockProvider::new(vec![first(), Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![
            Message::user("first".into()),
            Message::user("second".into()),
        ]);
        let registry = ToolRegistry::new();
        let session_model = default_model();
        let summary_model = summary_window.map_or_else(default_model, small_context_model);
        let cancel = CancelToken::none();

        compact_head(
            &provider,
            &summary_model,
            &provider,
            &mut history,
            &test_hooks(&registry, None, &session_model, &cancel),
            &AgentConfig::default(),
            CompactSteer {
                reason: CompactReason::Overflow,
                ..CompactSteer::manual()
            },
            0,
            &RunLedger::default(),
        )
        .await
        .unwrap();

        let requests = provider.requests.lock().unwrap();
        assert!(requests[1].len() < requests[0].len(), "{NO_COLLAPSE_MSG}");
    }

    /// OpenCode Go rejects requests without `x-opencode-session`, so the
    /// summariser must ride the conversation's id like every other turn.
    #[tokio::test]
    async fn compact_history_sends_the_conversations_session_id() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![Message::user("work".into())]);
        let session = SessionRef::generate();
        summarize_history(
            &provider,
            &mut history,
            0,
            Some(&session),
            &AgentConfig::default(),
        )
        .await;

        let sessions = provider.sessions.lock().unwrap();
        assert_eq!(sessions[0].as_deref(), Some(session.as_str()));
    }

    const CARRIED: &str = "answer this next";
    const CARRY_UNSENT_MSG: &str = "carried input is not the summariser's to read";
    const CARRY_KEPT_MSG: &str = "carried input must outlive the summary verbatim";

    #[tokio::test]
    async fn compact_history_carries_the_tail_past_the_summary() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![
            Message::user("first".into()),
            Message::user(CARRIED.into()),
        ]);
        summarize_history(&provider, &mut history, 1, None, &AgentConfig::default()).await;

        let carried = |messages: &[Message]| {
            messages
                .iter()
                .flat_map(|message| message.content.iter())
                .any(|block| matches!(block, ContentBlock::Text { text } if text == CARRIED))
        };
        assert!(
            !carried(&provider.requests.lock().unwrap()[0]),
            "{CARRY_UNSENT_MSG}"
        );
        assert!(carried(history.as_slice()), "{CARRY_KEPT_MSG}");
    }

    const TAIL_TEXT: &str = "the tail question";
    const NEXT_SUMMARY: &str = "We fixed the flaky test and then its neighbour";
    const TAIL_UNSENT_MSG: &str = "the kept tail is not the summariser's to read";
    const TAIL_KEPT_MSG: &str = "the kept tail must outlive the summary verbatim";

    /// Exact token sizes: 10, 1, 1, 4. A budget of 5 stops the walk on the
    /// tool result at index 2, a budget of 6 on the call at index 1.
    fn sized_tail_history() -> Vec<Message> {
        vec![
            Message::user("o".repeat(40)),
            tool_use("x"),
            Message {
                role: Role::User,
                content: vec![tool_result("x")].into(),
                ..Default::default()
            },
            Message::user(TAIL_TEXT.into()),
        ]
    }

    fn contains_text(messages: &[Message], text: &str) -> bool {
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .any(|block| matches!(block, ContentBlock::Text { text: at } if at == text))
    }

    #[test]
    fn recent_cut_disabled_when_zero() {
        let transcript = sized_tail_history();
        assert_eq!(recent_cut(&transcript, 0), transcript.len());
    }

    #[test]
    fn recent_cut_skips_the_tail_when_the_budget_covers_everything() {
        let transcript = sized_tail_history();
        assert_eq!(recent_cut(&transcript, 1_000), transcript.len());
    }

    #[test]
    fn recent_cut_snaps_forward_past_a_tool_result() {
        // The walk stops on the tool result at index 2, but a result never
        // opens a segment: the seam is the tail question at index 3.
        let transcript = sized_tail_history();
        assert_eq!(recent_cut(&transcript, 5), 3);
    }

    #[test]
    fn recent_cut_takes_an_assistant_seam() {
        let transcript = vec![
            Message::user("o".repeat(40)),
            tool_use("x"),
            Message {
                role: Role::User,
                content: vec![tool_result("x")].into(),
                ..Default::default()
            },
            tool_use("y"),
            Message {
                role: Role::User,
                content: vec![tool_result("y")].into(),
                ..Default::default()
            },
        ];
        // A run of tool calls has no user prompt to cut at, so the seam is
        // the call that opens the tail, at index 3.
        assert_eq!(recent_cut(&transcript, 3), 3);
    }

    #[test]
    fn recent_cut_drops_the_tail_when_no_seam_follows() {
        let transcript = vec![
            Message::user("o".repeat(40)),
            tool_use("x"),
            Message {
                role: Role::User,
                content: vec![tool_result("x")].into(),
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![tool_result("y")].into(),
                ..Default::default()
            },
        ];
        // The walk stops on the last result at index 3 and nothing after it
        // opens a segment, so no tail is kept.
        assert_eq!(recent_cut(&transcript, 1), transcript.len());
    }

    #[test]
    fn recent_cut_passes_over_a_synthetic_nudge() {
        let transcript = vec![
            Message::user("o".repeat(40)),
            tool_use("x"),
            Message {
                role: Role::User,
                content: vec![tool_result("x")].into(),
                ..Default::default()
            },
            Message::synthetic("save your notes first".into()),
            Message::user(TAIL_TEXT.into()),
        ];
        // The walk stops on the nudge at index 3, which is bookkeeping, so
        // the seam is the real message after it.
        assert_eq!(recent_cut(&transcript, 6), 4);
    }

    /// Sizes 10, 100, 1. The budget of 50 stops on the 100-token message, and
    /// it is far larger than the room left, so the tail is the message after
    /// it alone.
    #[test]
    fn recent_cut_drops_a_message_that_overshoots_the_budget() {
        let transcript = vec![
            Message::user("a".repeat(40)),
            Message::user("x".repeat(400)),
            Message::user("newest".into()),
        ];
        assert_eq!(recent_cut(&transcript, 50), 2);

        // The newest message alone over the budget leaves no tail at all.
        let transcript = vec![
            Message::user("a".repeat(40)),
            Message::user("x".repeat(400)),
        ];
        assert_eq!(recent_cut(&transcript, 50), transcript.len());
    }

    #[test_case(CompactReason::Overflow, 20_000, 100_000, 0 ; "overflow_keeps_no_tail")]
    #[test_case(CompactReason::Auto, 20_000, 100_000, 20_000 ; "budget_under_the_cap")]
    #[test_case(CompactReason::Auto, 100_000, 51_200, 12_800 ; "capped_at_a_quarter_of_the_room")]
    fn tail_budget_is_none_on_overflow_and_capped(
        reason: CompactReason,
        keep: u32,
        usable: u32,
        expected: u32,
    ) {
        let steer = CompactSteer {
            reason,
            instructions: None,
            continue_text: None,
        };
        let config = AgentConfig {
            compaction_keep_recent: keep,
            ..AgentConfig::default()
        };
        assert_eq!(tail_budget(&steer, usable, &config), expected);
    }

    #[tokio::test]
    async fn compaction_keeps_the_recent_tail_beside_the_summary() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(sized_tail_history());
        let config = AgentConfig {
            compaction_keep_recent: 5,
            ..AgentConfig::default()
        };
        summarize_history(&provider, &mut history, 0, None, &config).await;

        assert!(
            !contains_text(&provider.requests.lock().unwrap()[0], TAIL_TEXT),
            "{TAIL_UNSENT_MSG}"
        );
        let msgs = history.as_slice();
        assert!(contains_text(msgs, TAIL_TEXT), "{TAIL_KEPT_MSG}");
        // The head plus the tail question, the tool round summarized away.
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[0].role, Role::User));
        assert!(matches!(msgs[1].role, Role::Assistant));
    }

    /// Two compactions over the same first kept message write the same
    /// question with the same stamp, so only the summary tells them apart.
    #[test_case(5, 0 ; "kept_tail")]
    #[test_case(0, 1 ; "unanswered_prompt")]
    #[tokio::test]
    async fn a_summary_replaced_over_the_same_tail_is_archived(keep: u32, carry_len: usize) {
        let summary = |text: &str| {
            Ok(StreamResponse {
                message: thinking_reply(text),
                ..text_response(StopReason::EndTurn)
            })
        };
        let provider = MockProvider::new(vec![summary(SUMMARY), summary(NEXT_SUMMARY)]);
        let stamped = (1..)
            .zip(sized_tail_history())
            .map(|(at, message)| Message {
                created_at: Some(at),
                ..message
            });
        let mut history = History::new(stamped.collect());
        let config = AgentConfig {
            compaction_keep_recent: keep,
            ..AgentConfig::default()
        };
        let tmp = TempDir::new().unwrap();
        let mut session = Arc::new(StoredSession::new("model", "/p"));
        let claim = SessionClaim::acquire_in(session.id, tmp.path()).unwrap();
        let mut save = |history: &History| {
            let meta = session.meta.clone();
            StoredSession::checkpoint(
                &mut session,
                Some(history.snapshot()),
                meta,
                TokenUsage::default(),
                |_| Vec::new(),
                Vec::new,
            );
            claim.persist(&session).unwrap();
        };

        save(&history);
        summarize_history(&provider, &mut history, carry_len, None, &config).await;
        save(&history);
        let summarized_once = history.as_slice().to_vec();
        summarize_history(&provider, &mut history, carry_len, None, &config).await;
        save(&history);
        save(&history);

        assert_eq!(history.as_slice()[0], summarized_once[0]);
        assert!(contains_text(history.as_slice(), NEXT_SUMMARY));
        let windows = StoredSession::archive_windows_in(claim.id(), tmp.path());
        let [_, last] = windows[..] else {
            panic!("{windows:?}");
        };
        assert_eq!(last.sealed_by, SealedBy::Compaction);
        let archived = StoredSession::archive_in(claim.id(), last.seq, tmp.path())
            .unwrap()
            .unwrap();
        assert_eq!(archived.messages(), summarized_once);
    }

    /// The summary, or an older message in the kept tail, must not pass for
    /// the prompt's answer.
    #[test_case(7, true ; "kept_tail_reaches_back_past_the_prompt")]
    #[test_case(0, false ; "prompt_is_summarized_away")]
    #[tokio::test]
    async fn compaction_moves_the_prompt_start(keep_recent: u32, kept: bool) {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(sized_tail_history());
        history.start_prompt();
        history.push(Message::user(KEPT_TEXT.into()));
        let prompted = history.since_prompt().to_vec();
        let config = AgentConfig {
            compaction_keep_recent: keep_recent,
            ..AgentConfig::default()
        };
        summarize_history(&provider, &mut history, 0, None, &config).await;

        assert_eq!(contains_text(history.as_slice(), TAIL_TEXT), kept);
        let expected = if kept { prompted } else { Vec::new() };
        assert_eq!(history.since_prompt(), expected);
    }

    #[tokio::test]
    async fn compaction_bridges_an_assistant_led_tail() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![
            Message::user("o".repeat(40)),
            tool_use("x"),
            Message {
                role: Role::User,
                content: vec![tool_result("x")].into(),
                ..Default::default()
            },
            tool_use("y"),
            Message {
                role: Role::User,
                content: vec![tool_result("y")].into(),
                ..Default::default()
            },
        ]);
        let config = AgentConfig {
            compaction_keep_recent: 3,
            ..AgentConfig::default()
        };
        summarize_history(&provider, &mut history, 0, None, &config).await;

        let msgs = history.as_slice();
        // The head, the bridge, then the tool round the tail opens with.
        assert_eq!(msgs.len(), 5);
        assert!(matches!(msgs[2].role, Role::User));
        assert!(contains_text(msgs, TAIL_BRIDGE));
        assert!(matches!(msgs[3].role, Role::Assistant));
        assert_tool_results_have_calls(msgs);
    }

    #[tokio::test]
    async fn overflow_compaction_keeps_no_tail() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(sized_tail_history());
        let config = AgentConfig {
            compaction_keep_recent: 5,
            ..AgentConfig::default()
        };
        let registry = ToolRegistry::new();
        let model = default_model();
        let cancel = CancelToken::none();
        let steer = CompactSteer {
            reason: CompactReason::Overflow,
            instructions: None,
            continue_text: None,
        };
        compact_head(
            &provider,
            &model,
            &provider,
            &mut history,
            &test_hooks(&registry, None, &model, &cancel),
            &config,
            steer,
            0,
            &RunLedger::default(),
        )
        .await
        .unwrap();

        // The escape hatch reads everything and lands the summary alone.
        assert!(contains_text(
            &provider.requests.lock().unwrap()[0],
            TAIL_TEXT
        ));
        assert_eq!(history.as_slice().len(), 2);
    }

    #[tokio::test]
    async fn kept_tail_never_eats_unanswered_input() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(sized_tail_history());
        let config = AgentConfig {
            compaction_keep_recent: 5,
            ..AgentConfig::default()
        };
        // The tool round and the tail question are unanswered input, so the
        // carry, not the tail budget, is where the cut stops.
        summarize_history(&provider, &mut history, 3, None, &config).await;

        let request = &provider.requests.lock().unwrap()[0];
        assert_eq!(request.len(), 2, "only the oldest message was summarized");
        let msgs = history.as_slice();
        assert!(contains_text(msgs, TAIL_TEXT), "{TAIL_KEPT_MSG}");
        // The carried tool round opens with an assistant message, so the head
        // gets its bridge.
        assert_eq!(
            msgs.len(),
            6,
            "the head, the bridge and the three carried messages"
        );
        assert_tool_results_have_calls(msgs);
    }

    #[tokio::test]
    async fn compaction_keeps_observation_before_dependent_reply() {
        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let mut history = History::new(vec![
            Message::observation("[monitor] build failed".into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "I will fix it".into(),
                }]
                .into(),
                ..Default::default()
            },
        ]);
        summarize_history(&provider, &mut history, 0, None, &AgentConfig::default()).await;

        let requests = provider.requests.lock().unwrap();
        assert!(requests[0][0].is_observation());
        assert!(matches!(requests[0][1].role, Role::Assistant));
    }

    #[test]
    fn truncate_oldest_round_preserves_text_beside_orphan() {
        let mut messages = vec![
            Message::user("request".into()),
            tool_use("expected"),
            Message {
                role: Role::User,
                content: vec![
                    tool_result("mismatched"),
                    ContentBlock::Text {
                        text: "keep me".into(),
                    },
                ]
                .into(),
                ..Default::default()
            },
            Message::user("prompt".into()),
        ];

        truncate_oldest_round(&mut messages);
        assert_tool_results_have_calls(&messages);

        assert_eq!(messages.len(), 2);
        assert!(
            matches!(&messages[0].content[..], [ContentBlock::Text { text }] if text == "keep me")
        );
        assert_tool_results_have_calls(&messages);
    }

    #[test]
    fn truncate_oldest_round_removes_single_user_message() {
        let mut messages = vec![
            Message::user("first".into()),
            Message::user("second".into()),
        ];
        truncate_oldest_round(&mut messages);
        assert_tool_results_have_calls(&messages);
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0].content[0], ContentBlock::Text { text } if text == "second"));
    }

    #[test]
    fn truncate_oldest_round_removes_assistant_tool_pair() {
        let mut messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("t1", "bash", serde_json::json!({}))].into(),
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("t1", "output", false)].into(),
                ..Default::default()
            },
            Message::user("keep me".into()),
        ];
        truncate_oldest_round(&mut messages);
        assert_tool_results_have_calls(&messages);
        assert_eq!(messages.len(), 1);
        assert!(
            matches!(&messages[0].content[0], ContentBlock::Text { text } if text == "keep me")
        );
    }

    #[test]
    fn truncate_oldest_round_removes_assistant_without_matching_tool_result() {
        let mut messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("t1", "bash", serde_json::json!({}))].into(),
                ..Default::default()
            },
            Message::user("no tool result".into()),
        ];
        truncate_oldest_round(&mut messages);
        assert_tool_results_have_calls(&messages);
        assert_eq!(messages.len(), 1);
        assert!(
            matches!(&messages[0].content[0], ContentBlock::Text { text } if text == "no tool result")
        );
    }

    #[test]
    fn truncate_oldest_round_noop_on_single_message() {
        let mut messages = vec![Message::user("only".into())];
        truncate_oldest_round(&mut messages);
        assert_tool_results_have_calls(&messages);
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn truncate_oldest_round_removes_plain_assistant() {
        let mut messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "reply".into(),
                }]
                .into(),
                ..Default::default()
            },
            Message::user("keep me".into()),
        ];
        truncate_oldest_round(&mut messages);
        assert_tool_results_have_calls(&messages);
        assert_eq!(messages.len(), 1);
        assert!(
            matches!(&messages[0].content[0], ContentBlock::Text { text } if text == "keep me")
        );
    }

    #[test]
    fn truncate_oldest_round_consecutive_assistants_drains_until_user() {
        // [User, Assistant(no tools), Assistant(tools), User(results)] drains 2,
        // leaving Assistant-first — keep draining until first is User.
        let mut messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "plain reply".into(),
                }]
                .into(),
                ..Default::default()
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("t1", "bash", serde_json::json!({}))].into(),
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("t1", "output", false)].into(),
                ..Default::default()
            },
            Message::user("keep me".into()),
        ];
        truncate_oldest_round(&mut messages);
        assert_tool_results_have_calls(&messages);
        assert_eq!(messages.len(), 1);
        assert!(
            matches!(&messages[0].content[..], [ContentBlock::Text { text }] if text == "keep me")
        );
    }
}
