use std::collections::HashMap;
use std::env;
use std::sync::Arc;
use std::time::{Duration, Instant};

use maki_config::AgentConfig;
use maki_providers::retry::RetryPolicy;
use maki_providers::tokens::{CHARS_PER_TOKEN, estimate_prompt_tokens};
use maki_providers::{
    ContentBlock, ContextGauge, IMAGE_PLACEHOLDER, Message, Model, RequestOptions, Role,
    StreamResponse,
};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::frame::{RunContextBuilder, fit_frame};
use super::history::{History, remove_orphaned_tool_results, stamp_new, strip_thinking};
use super::hook::{AgentHooks, AgentSlot};
use super::streaming::{StreamError, StreamRequest, min_output, stream_with_retry};
use crate::mcp::McpSession;
use crate::prompt::COMPACTION_USER;
use crate::tools::hook::Verdict;
use crate::tools::truncate_bytes;
use crate::{
    AgentError, AgentEvent, DoneReason, EventSender, RunLedger, SteerKind, TurnCompleteEvent,
};

const CONTINUE_AFTER_COMPACT: &str = "You are resuming from a context checkpoint. Read the latest checkpoint and its Next action. Before acting, verify the current state with your tools and do not redo or revert completed work. Execute the Next action; if it is missing or ambiguous, stop and ask. If the checkpoint contains a todo list, restore it with todo_write and keep it updated. Save durable project context to memory if it would otherwise be lost.";
/// Stable recognition prefix. The rest of the header may be reworded; sessions
/// written by an older build are still recognized by this sentence.
const CHECKPOINT_MARKER: &str = "Context checkpoint from a previous compaction.";
/// The first message of a compacted transcript. It frames the summary as a
/// checkpoint to resume from, not a past answer to a recap question, and marks
/// the pair so the next compaction can carry it forward as an anchor.
const CHECKPOINT_HEADER: &str = "Context checkpoint from a previous compaction. The summary below is the authoritative state of this session at the time of compaction. Build on it and do not redo completed work. Later instructions take precedence. If the task is unchanged, use the checkpoint's Next action to resume.";
/// Section label for the previous checkpoint inside the summary prompt.
const CURRENT_CHECKPOINT: &str = "Current checkpoint (authoritative; carry forward every accepted decision and the next action):";
/// Appended to the summary prompt when the previous checkpoint is present.
const UPDATE_CHECKPOINT: &str = "The conversation above contains the turns since the checkpoint. Update the checkpoint with them: carry forward accepted decisions, rejected alternatives, open questions, and the next action unless the new turns change them. Remove items that are complete, resolved, or superseded, but keep completed work where it prevents it from being redone. Output the complete updated checkpoint, not a summary of the previous checkpoint.";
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
/// Share of the compaction model's usable window the summarizer may spend on
/// its own answer and on the newest tool output it reads. The output floor can
/// override the share on small windows.
const COMPACTION_BUDGET_PERCENT: u32 = 10;
/// Ceiling on everything [`reserved`] holds back, as a share of the window.
///
/// The floor under a reservation is a fixed token count and the buffer can be
/// written as one, so on a small window either can reach the whole context. A
/// reservation that large leaves no usable window at all: every turn reads as
/// an overflow, and compaction cannot get under a threshold of zero, so a
/// llama.cpp server started with `n_ctx 4096` summarized itself before every
/// single turn.
const MAX_RESERVED_PERCENT: u32 = 50;
/// A layer only needs a taste of each result to judge it. Shipping a 40 KB
/// build log to Lua for every result of a long session would cost more than
/// the layer saves. `bytes` still tells the full size.
const PREPARE_TEXT_MAX: usize = 4 * 1024;
/// Overflow pruning and the empty summary retry share this budget.
const MAX_SUMMARY_ATTEMPTS: u32 = 3;

pub(super) const FIELD_SKIP: &str = "skip";
const FIELD_REASON: &str = "reason";
const FIELD_INSTRUCTIONS: &str = "instructions";
pub(super) const FIELD_CONTINUE: &str = "continue";
pub(super) const FIELD_DEFER: &str = "defer";
const FIELD_COLLAPSE: &str = "collapse";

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
    const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Overflow => "overflow",
            Self::Manual => "manual",
            Self::Requested => "requested",
        }
    }
}

/// Both strings go on top of the configured ones and never replace them, so a
/// plugin cannot quietly drop what the user put in config.
#[derive(Default)]
pub(super) struct CompactSteer {
    /// Already holds the `/compact` request's own words, with the layer's
    /// after them.
    pub instructions: Option<String>,
    pub continue_text: Option<String>,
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
    /// next message and the ask after that turn is granted. One defer per
    /// compaction, automatic only, so a layer cannot starve the gauge.
    Deferred(String),
    Proceed(CompactSteer),
}

pub(super) async fn steer_compaction(
    hooks: &AgentHooks<'_>,
    config: &AgentConfig,
    reason: CompactReason,
    request: Option<&str>,
    can_defer: bool,
) -> CompactionPlan {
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
    if skip && reason != CompactReason::Overflow {
        info!(
            reason = reason.as_str(),
            "agent.compact.before skipped the compaction"
        );
        return CompactionPlan::Skipped;
    }
    CompactionPlan::Proceed(CompactSteer {
        instructions: join_lines([request, added]),
        continue_text: continue_with.map(str::to_owned),
    })
}

fn percent_of(tokens: u32, percent: u32) -> u32 {
    (u64::from(tokens) * u64::from(percent) / 100) as u32
}

fn normalize(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|t| !t.is_empty())
}

/// Config instructions steer every compaction, `request` only the one the user
/// asked for with `/compact <guidance>`, so both are kept and neither wins.
fn summary_prompt(config: &AgentConfig, request: Option<&str>, checkpoint: Option<&str>) -> String {
    let extras = [
        normalize(config.compaction_instructions.as_deref()),
        normalize(request),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n");
    let mut prompt = if extras.is_empty() {
        COMPACTION_USER.to_string()
    } else {
        format!("{COMPACTION_USER}\n\nAdditional instructions:\n{extras}")
    };
    if let Some(checkpoint) = checkpoint {
        prompt.push_str("\n\n");
        prompt.push_str(CURRENT_CHECKPOINT);
        prompt.push('\n');
        prompt.push_str(checkpoint);
        prompt.push_str("\n\n");
        prompt.push_str(UPDATE_CHECKPOINT);
    }
    prompt
}

fn checkpoint_text(message: &Message) -> Option<String> {
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

fn is_checkpoint_header(message: &Message) -> bool {
    message.role == Role::User
        && message.display_text.as_deref() == Some("")
        && message
            .first_text_content()
            .is_some_and(|text| text.starts_with(CHECKPOINT_MARKER))
}

fn previous_checkpoint(messages: &[Message]) -> Option<String> {
    if !messages.first().is_some_and(is_checkpoint_header) {
        return None;
    }
    let summary = messages.get(1)?;
    if !matches!(summary.role, Role::Assistant) {
        return None;
    }
    checkpoint_text(summary)
}

/// Takes the pair a previous compaction left at the head of the transcript.
/// The summary is returned so the next summarizer request can anchor on it
/// instead of reading it as an ordinary assistant turn.
fn take_previous_checkpoint(messages: &mut Vec<Message>) -> Option<String> {
    let summary = previous_checkpoint(messages)?;
    messages.drain(..2);
    Some(summary)
}

pub(super) fn continue_message(added: Option<&str>) -> String {
    match added {
        Some(extra) => format!("{CONTINUE_AFTER_COMPACT}\n\n{extra}"),
        None => CONTINUE_AFTER_COMPACT.to_string(),
    }
}

pub(super) struct Compacted {
    pub summary: String,
    pub duration: Duration,
    /// How many unanswered messages follow the summary. Context updates are
    /// never among them, see [`History::restart`].
    pub carried: usize,
}

/// Replaces `history` with a summary of itself, retrying on overflow by
/// pruning what it sends, and once on an empty summary.
///
/// The last `carry_len` messages are held out of the summary and re-appended
/// after it, so input no turn has answered yet survives verbatim without ever
/// leaving `history`. Anything less and the mirror would publish a transcript
/// missing that input for the length of the summary request.
#[allow(clippy::too_many_arguments)]
pub(super) async fn compact_history(
    provider: &dyn maki_providers::provider::Provider,
    model: &Model,
    history: &mut History,
    event_tx: &EventSender,
    hooks: &AgentHooks<'_>,
    config: &AgentConfig,
    instructions: Option<&str>,
    carry_len: usize,
    retry: RetryPolicy,
    ledger: &RunLedger,
) -> Result<Compacted, AgentError> {
    let compact_start = Instant::now();
    event_tx.send(AgentEvent::CompactionStarted)?;
    let summarized = history.len().saturating_sub(carry_len);
    let mut compaction_history: Vec<Message> = history.as_slice()[..summarized].to_vec();
    let checkpoint = previous_checkpoint(&compaction_history);
    let anchored_prompt = checkpoint
        .as_deref()
        .map(|checkpoint| summary_prompt(config, instructions, Some(checkpoint)));
    let empty_tools = serde_json::json!([]);
    let keep_anchor = anchored_prompt.as_ref().is_some_and(|prompt| {
        let minimal = estimate_prompt_tokens(
            &[Message::user(prompt.clone())],
            crate::prompt::COMPACTION_SYSTEM,
            &empty_tools,
        );
        minimal.saturating_add(min_output(model)) < usable(model, config)
    });
    if keep_anchor {
        take_previous_checkpoint(&mut compaction_history);
    } else if checkpoint.is_some() {
        warn!(
            model = %model.id,
            "carried checkpoint does not fit the compaction model, summarizing without the anchor"
        );
    }
    remove_orphaned_tool_results(&mut compaction_history);
    strip_images(&mut compaction_history);
    strip_thinking(&mut compaction_history);
    let prompt = match (keep_anchor, anchored_prompt) {
        (true, Some(prompt)) => prompt,
        _ => summary_prompt(config, instructions, None),
    };
    compaction_history.push(Message::user(prompt));
    let output_budget = summary_output_budget(model);
    let prompt_tokens = estimate_prompt_tokens(
        &compaction_history,
        crate::prompt::COMPACTION_SYSTEM,
        &empty_tools,
    );
    let tool_budget = if prompt_tokens.saturating_add(output_budget) < usable(model, config) {
        RECENT_TOOL_RESULT_BUDGET
    } else {
        recent_tool_result_budget(model, config)
    };
    prepare_collapse(hooks, &mut compaction_history, tool_budget).await;
    let mut retried_empty = false;
    let mut attempt = 0;

    loop {
        let can_retry = attempt + 1 < MAX_SUMMARY_ATTEMPTS;
        match stream_with_retry(
            StreamRequest {
                provider,
                model,
                messages: &compaction_history,
                system: crate::prompt::COMPACTION_SYSTEM,
                tools: &empty_tools,
                opts: RequestOptions::default(),
                output_budget,
                session_id: hooks.session_id,
                retry,
            },
            // A stripped, collapsed rewrite of the transcript, far smaller than
            // it. Sizing this request as the session would trim the
            // summariser's budget by the weight of the messages it is deleting,
            // and its measurement describes a prompt the session never had.
            None,
            event_tx,
            hooks.cancel,
        )
        .await
        {
            Ok(response) => {
                // The summary request never asks for fast mode, so it costs the
                // standard rate. It is banked before the text is checked,
                // because an unusable summary was still paid for.
                ledger.add(
                    response.usage,
                    model.billed_cost(&response.usage, false),
                    model.list_cost(&response.usage, false),
                );
                let stop_reason = response.stop_reason;
                match finish_compact(
                    response, history, summarized, event_tx, model, hooks, config,
                ) {
                    // Just once. This is the biggest request a session sends,
                    // and a model that comes back empty twice, say because its
                    // thinking eats the whole budget, will keep doing it.
                    Err(AgentError::EmptySummary) if can_retry && !retried_empty => {
                        retried_empty = true;
                        warn!(
                            attempt,
                            model = %model.id,
                            ?stop_reason,
                            "compaction returned no summary text, retrying"
                        );
                    }
                    result => {
                        let (summary, carried) = result?;
                        let duration = compact_start.elapsed();
                        info!(
                            model = %model.id,
                            duration_ms = duration.as_millis() as u64,
                            attempt,
                            "compaction completed"
                        );
                        return Ok(Compacted {
                            summary,
                            duration,
                            carried,
                        });
                    }
                }
            }
            Err(StreamError::Other(e)) if can_retry && e.is_context_overflow() => {
                // Truncation eats from the front, so it can never shrink an
                // oversized result sitting in the protected tail. Collapse that
                // first, and once there is nothing left to collapse, drop the
                // oldest round rather than resend the same request.
                if !collapse_tool_results(&mut compaction_history, 0) {
                    truncate_oldest_round(&mut compaction_history);
                }
            }
            Err(e) => return Err(e.into()),
        }
        attempt += 1;
    }
}

/// Rebuild the transcript after a compaction: a summary pair, then the tail that
/// was not summarized. Returns the new list and the length of the summary pair,
/// so the caller can report how many messages carried over.
///
/// The summary pair carries the first kept message's stamp, not "now". The pair
/// is followed by the carried tail, whose stamps predate the summary call that
/// just returned; stamping the pair now would run the transcript's clock backwards
/// at the join, and a timing reader would see a negative gap. The compaction
/// call's own wall time then falls to the first carried message instead.
fn rebuild_history(
    summary: Message,
    history: &[Message],
    summarized: usize,
    post_compaction_instructions: Option<&str>,
) -> (Vec<Message>, usize) {
    let carried_at = history.get(summarized).and_then(|m| m.created_at);
    let stamp = |msg: Message| {
        stamp_new(Message {
            created_at: carried_at,
            ..msg
        })
    };
    let mut new_history = vec![
        stamp(Message::synthetic(CHECKPOINT_HEADER.into())),
        stamp(summary),
    ];
    // Part of the summary block and not the carried input, so the next
    // compaction summarizes this copy away instead of carrying a duplicate.
    new_history.extend(
        normalize(post_compaction_instructions)
            .map(|text| stamp(Message::synthetic(text.to_owned()))),
    );
    let summary_len = new_history.len();
    new_history.extend_from_slice(&history[summarized..]);
    (new_history, summary_len)
}

fn finish_compact(
    response: StreamResponse,
    history: &mut History,
    summarized: usize,
    event_tx: &EventSender,
    model: &Model,
    hooks: &AgentHooks<'_>,
    config: &AgentConfig,
) -> Result<(String, usize), AgentError> {
    let summary = checkpoint_text(&response.message);
    // An unusable summary leaves the session as it was, so it keeps its size.
    let context_size = if summary.is_some() {
        response.usage.output.min(u32::MAX as u64) as u32
    } else {
        hooks.context_size
    };
    let _ = event_tx.send(AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
        message: response.message.clone(),
        usage: response.usage,
        model: model.id.clone(),
        provider: Arc::clone(&model.provider),
        cost: model.billed_cost(&response.usage, false),
        subsidised_list_cost: model.subsidised_list_cost(&response.usage, false),
        context_size: Some(context_size),
        context_window: hooks.model.context_window,
    })));

    // Swapping the history for a summary the model never wrote would throw the
    // session away for nothing.
    let Some(summary) = summary else {
        return Err(AgentError::EmptySummary);
    };

    let (new_history, summary_len) = rebuild_history(
        response.message,
        history.as_slice(),
        summarized,
        config.post_compaction_instructions.as_deref(),
    );
    history.restart(new_history);

    Ok((summary, history.len() - summary_len))
}

/// `context` builds what the session would start with now. The summary goes
/// out under a fresh frame built from it, for the session's own model in `hooks`, so the
/// gauge measures the prompt the next request really sends and the frame never
/// goes missing between runs. `model` is the one writing the summary, billed to
/// `ledger`, whose totals the `Done` reports.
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
    provider: &dyn maki_providers::provider::Provider,
    model: &Model,
    history: &mut History,
    gauge: &mut ContextGauge,
    context: &RunContextBuilder,
    workflow: bool,
    mcp: Option<&McpSession>,
    event_tx: &EventSender,
    hooks: &AgentHooks<'_>,
    config: &AgentConfig,
    instructions: Option<&str>,
    retry: RetryPolicy,
    reason: CompactReason,
    ledger: &RunLedger,
) -> Result<DoneReason, AgentError> {
    let size_before = gauge.size();
    let spent_before = ledger.totals();
    // Only a summary that landed is a turn, so an ending that changed nothing
    // reports none.
    let end = |ending: DoneReason,
               summarized: bool,
               context_size: u32|
     -> Result<DoneReason, AgentError> {
        let totals = ledger.totals();
        event_tx.send(AgentEvent::Done {
            usage: totals.usage,
            cost: totals.cost,
            list_cost: totals.list_cost,
            context_size,
            context_window: hooks.model.context_window,
            num_turns: u32::from(summarized),
            reason: ending,
        })?;
        Ok(ending)
    };
    let plan = if history.is_empty() {
        CompactionPlan::Skipped
    } else {
        steer_compaction(hooks, config, reason, instructions, false).await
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
    let Compacted {
        summary, duration, ..
    } = match compact_history(
        provider,
        model,
        history,
        event_tx,
        hooks,
        config,
        steer.instructions.as_deref(),
        0,
        retry,
        ledger,
    )
    .await
    {
        Ok(compacted) => compacted,
        // `finish_compact` is the only writer in here, so a cancel leaves the
        // transcript and the gauge untouched and the session carries on.
        Err(AgentError::Cancelled) => return end(DoneReason::Cancelled, false, size_before),
        Err(e) => return Err(e),
    };
    if let Some(text) = steer.continue_text {
        event_tx.send(AgentEvent::Steered {
            kind: SteerKind::CompactContinued,
            text: text.clone(),
        })?;
        history.push(Message::synthetic(text));
    }
    fit_frame(history, next, mcp, hooks.model);
    if let Some((system, tools)) = history.request_prefix() {
        gauge.reset(history.as_slice(), system, tools);
    }

    // The summariser read a subset of the session's prompt, so its own count is
    // a floor on the size before, and the only number a gauge that has not seen
    // a turn yet can offer. The ledger can open with spend carried from moved
    // work, which read none of it.
    let summarized_input = ledger.totals().since(&spent_before).usage.total_input();
    let context_size_before = size_before.max(summarized_input.min(u32::MAX as u64) as u32);
    let context_size_after = gauge.size();
    event_tx.send(AgentEvent::CompactionDone {
        context_size_before,
        context_size_after,
        context_window: hooks.model.context_window,
        summary,
        duration_ms: duration.as_millis() as u64,
    })?;
    end(DoneReason::Compact, true, context_size_after)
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

/// Cap the summary by the model that writes it, not by the session model.
fn summary_output_budget(model: &Model) -> u32 {
    let cap = model.max_output_tokens.unwrap_or(SUMMARY_OUTPUT_BUDGET);
    SUMMARY_OUTPUT_BUDGET.min(cap).max(min_output(model))
}

/// How much of the newest tool output the summarizer reads verbatim. Fixed
/// bytes were too much for a small window and too little for a large one.
fn recent_tool_result_budget(model: &Model, config: &AgentConfig) -> usize {
    let tokens = usable(model, config) / COMPACTION_BUDGET_PERCENT;
    (tokens as usize)
        .saturating_mul(CHARS_PER_TOKEN)
        .min(RECENT_TOOL_RESULT_BUDGET)
}

fn strip_images(messages: &mut [Message]) {
    for msg in messages {
        for block in &mut msg.content {
            if matches!(block, ContentBlock::Image { .. }) {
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
        if let ContentBlock::ToolResult { content, .. } = &mut messages[m].content[b] {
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
    use std::sync::{Arc, Mutex};

    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        ContentBlock, Message, Model, ProviderEvent, RequestOptions, Role, StopReason,
        StreamResponse, TokenUsage,
    };
    use maki_storage::id::SessionRef;
    use serde_json::Value;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;
    use crate::agent::frame::RunContext;
    use crate::agent::hook::testing::script;
    use crate::cancel::CancelToken;
    use crate::tools::{RequestTools, ToolRegistry};
    use crate::{AgentConfig, RunTotals};
    use maki_config::CompactionBuffer;

    #[test]
    fn continue_message_appends_layer_text_after_the_contract() {
        let extra = "layer words";
        let message = continue_message(Some(extra));

        assert!(message.starts_with(CONTINUE_AFTER_COMPACT));
        assert!(message.ends_with(extra));
        assert_eq!(continue_message(None), CONTINUE_AFTER_COMPACT);
    }

    #[test]
    fn take_previous_checkpoint_removes_the_pair() {
        let mut messages = vec![
            Message::synthetic(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "the summary".into(),
                }],
                ..Default::default()
            },
            Message::user("kept".into()),
        ];

        assert_eq!(
            take_previous_checkpoint(&mut messages).as_deref(),
            Some("the summary")
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].first_text_content(), Some("kept"));
    }

    #[test]
    fn restored_checkpoint_pair_is_recognized() {
        let pair = vec![
            Message::synthetic(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "the summary".into(),
                }],
                ..Default::default()
            },
        ];
        let json = serde_json::to_string(&pair).unwrap();
        let mut restored: Vec<Message> = serde_json::from_str(&json).unwrap();

        assert_eq!(
            take_previous_checkpoint(&mut restored).as_deref(),
            Some("the summary")
        );
        assert!(restored.is_empty());
    }

    #[test]
    fn checkpoint_text_joins_every_text_block() {
        let message = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "Goal: ship the migration".into(),
                },
                ContentBlock::Thinking {
                    thinking: "not the checkpoint".into(),
                    signature: None,
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text {
                    text: "Next action: run the gate".into(),
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            checkpoint_text(&message).as_deref(),
            Some("Goal: ship the migration\nNext action: run the gate")
        );
    }

    #[test]
    fn take_previous_checkpoint_keeps_every_text_block() {
        let mut messages = vec![
            Message::synthetic(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "Goal: ship the migration".into(),
                    },
                    ContentBlock::Text {
                        text: "Next action: run the gate".into(),
                    },
                ],
                ..Default::default()
            },
            Message::user("kept".into()),
        ];

        assert_eq!(
            take_previous_checkpoint(&mut messages).as_deref(),
            Some("Goal: ship the migration\nNext action: run the gate")
        );
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn take_previous_checkpoint_ignores_a_typed_header() {
        let mut messages = vec![
            Message::user(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "the summary".into(),
                }],
                ..Default::default()
            },
        ];

        assert_eq!(take_previous_checkpoint(&mut messages), None);
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn rebuild_history_uses_a_checkpoint_header() {
        let history = vec![Message::user("kept".into())];
        let summary = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "the summary".into(),
            }],
            ..Default::default()
        };

        let (rebuilt, _) = rebuild_history(summary, &history, 0, None);

        assert_eq!(rebuilt[0].first_text_content(), Some(CHECKPOINT_HEADER));
        assert_eq!(rebuilt[0].display_text.as_deref(), Some(""));
        assert!(matches!(rebuilt[0].role, Role::User));
        assert_eq!(rebuilt[1].first_text_content(), Some("the summary"));
        assert!(matches!(rebuilt[1].role, Role::Assistant));
    }

    #[test]
    fn rebuild_history_puts_carried_instructions_after_the_checkpoint() {
        let history = vec![
            Message::user("old".into()),
            Message::user("Stop. Only explain.".into()),
        ];
        let summary = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "Apply the migration".into(),
            }],
            ..Default::default()
        };

        let (rebuilt, _) = rebuild_history(summary, &history, 1, None);

        assert_eq!(rebuilt[0].first_text_content(), Some(CHECKPOINT_HEADER));
        assert_eq!(rebuilt[1].first_text_content(), Some("Apply the migration"));
        assert_eq!(
            rebuilt.last().unwrap().first_text_content(),
            Some("Stop. Only explain.")
        );
    }

    #[test]
    fn rebuild_history_keeps_timestamps_monotonic_at_the_join() {
        let history = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "summarized".into(),
                }],
                created_at: Some(100),
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "first kept".into(),
                }],
                created_at: Some(1_000),
                ..Default::default()
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "kept".into(),
                }],
                created_at: Some(2_000),
                ..Default::default()
            },
        ];
        let summary = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "the summary".into(),
            }],
            ..Default::default()
        };

        let (rebuilt, summary_len) = rebuild_history(summary, &history, 1, None);
        assert_eq!(
            summary_len, 2,
            "a prompt and its summary head the transcript"
        );
        assert_eq!(rebuilt.len(), 2 + 2, "pair + the carried tail");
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
        sessions: Mutex<Vec<Option<String>>>,
    }

    impl MockProvider {
        fn new(responses: Vec<Result<StreamResponse, AgentError>>) -> Self {
            Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
                sessions: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for MockProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            messages: &'a [Message],
            _: &'a str,
            _: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                self.requests.lock().unwrap().push(messages.to_vec());
                self.sessions
                    .lock()
                    .unwrap()
                    .push(session_id.map(|s| s.as_str().to_string()));
                let mut responses = self.responses.lock().unwrap();
                assert!(!responses.is_empty(), "MockProvider: no more responses");
                responses.remove(0)
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    fn default_model() -> Model {
        Model::from_spec("anthropic/claude-sonnet-4-20250514").unwrap()
    }

    fn small_context_model(context_window: u32) -> Model {
        let mut model = default_model();
        model.context_window = context_window;
        model
    }

    fn overflow_error() -> AgentError {
        AgentError::api(OVERFLOW_STATUS, OVERFLOW_MESSAGE)
    }

    fn text_response_with(text: &str) -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: text.into() }],
                ..Default::default()
            },
            usage: TokenUsage::default(),
            stop_reason: Some(StopReason::EndTurn),
            ..Default::default()
        }
    }

    fn text_response(stop_reason: StopReason) -> StreamResponse {
        StreamResponse {
            stop_reason: Some(stop_reason),
            ..text_response_with("response")
        }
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
            history,
            gauge,
            &bare_context(),
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &test_hooks(&registry, None, &model, cancel),
            config,
            instructions,
            RetryPolicy::default(),
            CompactReason::Manual,
            &RunLedger::default(),
        )
        .await
    }

    async fn summarize_history(
        provider: &MockProvider,
        history: &mut History,
        carry_len: usize,
        session_id: Option<&SessionRef>,
    ) {
        summarize_history_with_model(provider, history, &default_model(), carry_len, session_id)
            .await;
    }

    async fn summarize_history_with_model(
        provider: &MockProvider,
        history: &mut History,
        model: &Model,
        carry_len: usize,
        session_id: Option<&SessionRef>,
    ) {
        let (raw_tx, _rx) = unbounded_channel();
        let registry = ToolRegistry::new();
        let cancel = CancelToken::none();
        compact_history(
            provider,
            model,
            history,
            &EventSender::new(raw_tx, 0),
            &test_hooks(&registry, session_id, model, &cancel),
            &AgentConfig::default(),
            None,
            carry_len,
            RetryPolicy::default(),
            &RunLedger::default(),
        )
        .await
        .unwrap();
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
                }],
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
                    content: content.clone(),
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
            &mut history,
            &mut gauge,
            &bare_context(),
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &hooks,
            &AgentConfig::default(),
            None,
            RetryPolicy::default(),
            CompactReason::Manual,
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
            AgentEvent::TurnComplete(first),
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
        Summary,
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
            Reply::Summary => Ok(StreamResponse {
                usage,
                ..text_response(StopReason::EndTurn)
            }),
        }
    }

    /// Every attempt that came back is a paid request, so each reports its own
    /// turn and the `Done` usage sums them all.
    #[test_case(&[Reply::Empty, Reply::Summary], true ; "empty_then_summary")]
    #[test_case(&[Reply::Overflow, Reply::Empty, Reply::Summary], true ; "overflow_then_empty_then_summary")]
    #[test_case(&[Reply::Overflow, Reply::Overflow, Reply::Empty], false ; "no_retry_past_the_attempt_budget")]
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
            &mut history,
            &mut ContextGauge::default(),
            &bare_context(),
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &test_hooks(&registry, None, &model, &cancel),
            &AgentConfig::default(),
            None,
            RetryPolicy::default(),
            CompactReason::Manual,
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
    ) -> (Result<DoneReason, AgentError>, Vec<AgentEvent>) {
        let (raw_tx, mut rx) = unbounded_channel();
        let registry = ToolRegistry::new();
        let model = default_model();
        let result = compact(
            provider,
            &model,
            history,
            &mut ContextGauge::default(),
            context,
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &test_hooks(&registry, None, &model, cancel),
            &AgentConfig::default(),
            None,
            RetryPolicy::default(),
            CompactReason::Manual,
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

    /// A driver's ledger can open with what moved work spent, which read none
    /// of the transcript.
    #[tokio::test]
    async fn the_size_before_ignores_spend_the_ledger_carried() {
        let provider = MockProvider::new(vec![Ok(StreamResponse {
            usage: TokenUsage {
                input: SUMMARISED_INPUT,
                ..Default::default()
            },
            ..text_response(StopReason::EndTurn)
        })]);
        let mut history = History::new(vec![Message::user(KEPT_TEXT.into())]);
        let carried = RunTotals {
            usage: TokenUsage {
                input: CARRIED_INPUT,
                ..Default::default()
            },
            ..Default::default()
        };
        let ledger = RunLedger::carrying(&Arc::default(), carried);

        let (result, events) = compact_events(
            &provider,
            &mut history,
            &ledger,
            &CancelToken::none(),
            &bare_context(),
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
        assert_eq!(sizes_before, [SUMMARISED_INPUT]);
    }

    /// `summary_prompt_merges_instructions` covers the merge, this one the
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
        let registry = ToolRegistry::new();
        script(&registry, answer);
        let model = default_model();
        let cancel = CancelToken::none();
        let result = compact(
            provider,
            &small_context_model(SUMMARY_CONTEXT_WINDOW),
            history,
            &mut ContextGauge::restored(SUMMARISED_PROMPT),
            &bare_context(),
            false,
            None,
            &EventSender::new(raw_tx, 0),
            &test_hooks(&registry, None, &model, &cancel),
            &AgentConfig::default(),
            instructions,
            RetryPolicy::default(),
            reason,
            &RunLedger::default(),
        )
        .await;
        (
            result,
            iter::from_fn(|| rx.try_recv().ok())
                .map(|e| e.event)
                .collect(),
        )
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
                AgentEvent::Steered { kind: SteerKind::CompactContinued, text } if text == KEEP_GOING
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
                }],
                ..Default::default()
            },
            usage,
            ..text_response(StopReason::EndTurn)
        })]);
        let mut history = History::new(vec![Message::user("work".into())]);

        let (result, events) = summarize_steered(
            &provider,
            &mut history,
            None,
            CompactReason::Manual,
            |_, _| Verdict::Unchanged,
        )
        .await;
        assert_eq!(result.unwrap(), DoneReason::Compact);

        let [
            AgentEvent::CompactionStarted,
            AgentEvent::TurnComplete(turn),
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
    fn summary_prompt_merges_instructions(
        config_extra: Option<&str>,
        request: Option<&str>,
        has_config: bool,
        has_request: bool,
    ) {
        let config = AgentConfig {
            compaction_instructions: config_extra.map(str::to_string),
            ..Default::default()
        };
        let prompt = summary_prompt(&config, request, None);

        assert!(prompt.starts_with(COMPACTION_USER));
        assert_eq!(
            prompt.len() > COMPACTION_USER.len(),
            has_config || has_request
        );
        assert_eq!(prompt.contains(CONFIG_EXTRA), has_config);
        assert_eq!(prompt.contains(REQUEST_EXTRA), has_request);
    }

    #[test]
    fn summary_prompt_includes_the_checkpoint_and_update_when_anchored() {
        let prompt = summary_prompt(&AgentConfig::default(), None, Some("the checkpoint"));

        assert!(prompt.starts_with(COMPACTION_USER));
        assert!(prompt.contains(CURRENT_CHECKPOINT));
        assert!(prompt.contains("the checkpoint"));
        assert!(prompt.ends_with(UPDATE_CHECKPOINT));
        assert!(!summary_prompt(&AgentConfig::default(), None, None).contains(UPDATE_CHECKPOINT));
    }

    #[test]
    fn summary_output_budget_is_capped_by_the_compaction_model() {
        let mut model = default_model();
        model.max_output_tokens = Some(4_096);

        assert_eq!(summary_output_budget(&model), 4_096);
    }

    #[test]
    fn summary_output_budget_keeps_the_cap_on_a_large_window() {
        let mut model = small_context_model(1_000_000);
        model.max_output_tokens = Some(32_768);

        assert_eq!(summary_output_budget(&model), SUMMARY_OUTPUT_BUDGET);
    }

    #[test]
    fn summary_output_budget_keeps_the_cap_on_a_mid_size_window() {
        let model = small_context_model(128_000);

        assert_eq!(summary_output_budget(&model), SUMMARY_OUTPUT_BUDGET);
    }

    /// 32k window, default 20% buffer, 10% share, four bytes per token.
    const SMALL_WINDOW_TOOL_BUDGET: usize = 10_240;

    #[test]
    fn recent_tool_result_budget_shrinks_on_a_small_window() {
        let model = small_context_model(32_000);

        assert_eq!(
            recent_tool_result_budget(&model, &AgentConfig::default()),
            SMALL_WINDOW_TOOL_BUDGET
        );
    }

    #[test]
    fn recent_tool_result_budget_keeps_the_cap_on_a_large_window() {
        let model = small_context_model(1_000_000);

        assert_eq!(
            recent_tool_result_budget(&model, &AgentConfig::default()),
            RECENT_TOOL_RESULT_BUDGET
        );
    }

    const SMALL_WINDOW: u32 = 32_000;
    const LARGE_WINDOW: u32 = 1_000_000;
    const LARGE_TOOL_RESULT_BYTES: usize = 11 * 1024;
    const KEPT_TOOL_RESULT_BYTES: usize = 1024;
    const OVERFLOWING_TOOL_RESULT_BYTES: usize = 110 * 1024;
    const OVERSIZED_CHECKPOINT_BYTES: usize = 256 * 1024;
    const DIAGNOSTIC: &str = "archive_header_checksum";
    const OLD_DIAGNOSTIC: &str = "obsolete_header_checksum";

    #[tokio::test]
    async fn small_window_keeps_a_large_tool_result_when_the_request_fits() {
        let provider = MockProvider::new(vec![Ok(text_response_with("summary"))]);
        let mut history = History::new(vec![
            Message::user("run the failing test".into()),
            tool_use("t1"),
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    "t1",
                    format!("{}\n{DIAGNOSTIC}", "x".repeat(LARGE_TOOL_RESULT_BYTES)),
                    true,
                )],
                ..Default::default()
            },
        ]);
        let model = small_context_model(SMALL_WINDOW);

        summarize_history_with_model(&provider, &mut history, &model, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        assert!(
            requests[0]
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(block, ContentBlock::ToolResult { content, .. } if content.contains(DIAGNOSTIC))),
            "the diagnostic survives when the summary request has room"
        );
    }

    #[tokio::test]
    async fn small_window_collapses_results_when_the_request_does_not_fit() {
        let provider = MockProvider::new(vec![Ok(text_response_with("summary"))]);
        let mut history = History::new(vec![
            Message::user("run the failing tests".into()),
            tool_use("t1"),
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    "t1",
                    format!(
                        "{}\n{OLD_DIAGNOSTIC}",
                        "o".repeat(OVERFLOWING_TOOL_RESULT_BYTES)
                    ),
                    true,
                )],
                ..Default::default()
            },
            tool_use("t2"),
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    "t2",
                    format!("{}\n{DIAGNOSTIC}", "n".repeat(KEPT_TOOL_RESULT_BYTES)),
                    true,
                )],
                ..Default::default()
            },
        ]);
        let model = small_context_model(SMALL_WINDOW);

        summarize_history_with_model(&provider, &mut history, &model, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requested_tool_result(&requests[0], "t1"),
            TOOL_RESULT_PLACEHOLDER
        );
        assert!(requested_tool_result(&requests[0], "t2").contains(DIAGNOSTIC));
    }

    #[tokio::test]
    async fn large_window_collapses_results_above_the_ceiling() {
        let provider = MockProvider::new(vec![Ok(text_response_with("summary"))]);
        let mut history = History::new(vec![
            Message::user("run the failing tests".into()),
            tool_use("t1"),
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    "t1",
                    format!(
                        "{}\n{OLD_DIAGNOSTIC}",
                        "o".repeat(RECENT_TOOL_RESULT_BUDGET + KEPT_TOOL_RESULT_BYTES)
                    ),
                    true,
                )],
                ..Default::default()
            },
            tool_use("t2"),
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    "t2",
                    format!("{}\n{DIAGNOSTIC}", "n".repeat(KEPT_TOOL_RESULT_BYTES)),
                    true,
                )],
                ..Default::default()
            },
        ]);
        let model = small_context_model(LARGE_WINDOW);

        summarize_history_with_model(&provider, &mut history, &model, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requested_tool_result(&requests[0], "t1"),
            TOOL_RESULT_PLACEHOLDER
        );
        assert!(requested_tool_result(&requests[0], "t2").contains(DIAGNOSTIC));
    }

    #[tokio::test]
    async fn oversized_checkpoint_is_summarized_without_the_anchor() {
        const SENTINEL: &str = "stale_checkpoint_sentinel";
        let provider = MockProvider::new(vec![
            Err(overflow_error()),
            Ok(text_response_with("summary")),
        ]);
        let mut history = History::new(vec![
            Message::synthetic(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: format!("{SENTINEL}{}", "x".repeat(OVERSIZED_CHECKPOINT_BYTES)),
                }],
                ..Default::default()
            },
            Message::user("carry on".into()),
        ]);
        let model = small_context_model(SMALL_WINDOW);

        summarize_history_with_model(&provider, &mut history, &model, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            !requests[0].iter().any(|message| message
                .first_text_content()
                .is_some_and(|text| text.contains(CURRENT_CHECKPOINT))),
            "the oversized checkpoint must not be anchored"
        );
        assert!(
            requests[0].iter().any(|message| message
                .first_text_content()
                .is_some_and(|text| text.contains(SENTINEL))),
            "the checkpoint stays in the transcript for the retry to prune"
        );
        assert!(
            !requests[1].iter().any(|message| message
                .first_text_content()
                .is_some_and(|text| text.contains(SENTINEL))),
            "the retry prunes the checkpoint from the front"
        );
    }

    #[tokio::test]
    async fn small_checkpoint_is_anchored() {
        const SUMMARY: &str = "Goal: ship the migration";
        let provider = MockProvider::new(vec![Ok(text_response_with("summary"))]);
        let mut history = History::new(vec![
            Message::synthetic(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: SUMMARY.into(),
                }],
                ..Default::default()
            },
            Message::user("carry on".into()),
        ]);
        let model = small_context_model(SMALL_WINDOW);

        summarize_history_with_model(&provider, &mut history, &model, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        assert!(
            requests[0].iter().any(|message| message
                .first_text_content()
                .is_some_and(|text| text.contains(CURRENT_CHECKPOINT) && text.contains(SUMMARY))),
            "the checkpoint is carried as the anchor"
        );
        assert!(
            !requests[0]
                .iter()
                .any(|message| message.first_text_content() == Some(SUMMARY)),
            "the pair is removed from the transcript"
        );
    }

    #[tokio::test]
    async fn compact_preparation_removes_orphan_result_and_tool_image() {
        use std::sync::Arc;

        use maki_providers::{ImageMediaType, ImageSource};

        let provider = MockProvider::new(vec![Ok(text_response(StopReason::EndTurn))]);
        let image = ContentBlock::Image {
            source: ImageSource::new(ImageMediaType::Png, Arc::from("aGVsbG8=")),
        };
        let mut orphan = Message {
            role: Role::User,
            content: vec![tool_result("orphan"), image.clone()],
            ..Default::default()
        };
        orphan.content.push(ContentBlock::Text {
            text: "keep text".into(),
        });
        let chat_image = Message {
            role: Role::User,
            content: vec![image],
            ..Default::default()
        };
        let mut history = History::new(vec![orphan, chat_image]);
        summarize_history(&provider, &mut history, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        let request = &requests[0];
        assert!(
            !request
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(
                    block,
                    ContentBlock::ToolResult { .. } | ContentBlock::Image { .. }
                ))
        );
        assert!(
            request
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(block, ContentBlock::Text { text } if text == "keep text"))
        );
        assert!(request.iter().flat_map(|message| &message.content).any(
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
            ],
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
            ],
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
                ],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::tool_result("t1", OLD_RESULT, false),
                    ContentBlock::tool_result("t2", NEW_RESULT, true),
                ],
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
            content: vec![ContentBlock::tool_use(id, "bash", serde_json::json!({}))],
            ..Default::default()
        }
    }

    fn tool_result(id: &str) -> ContentBlock {
        ContentBlock::tool_result(id, "output", false)
    }

    fn requested_tool_result<'a>(messages: &'a [Message], id: &str) -> &'a str {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id.as_str() == id => Some(content.as_str()),
                _ => None,
            })
            .unwrap()
    }

    #[track_caller]
    fn assert_tool_results_have_calls(messages: &[Message]) {
        for (index, message) in messages.iter().enumerate() {
            for block in &message.content {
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
                content: vec![tool_result(TOOL_USE_ID)],
                ..Default::default()
            },
            Message::user("prompt".into()),
        ]);
        summarize_history(&provider, &mut history, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0]
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == TOOL_USE_ID)));
        // Attempt 1 only collapses the result, attempt 2 drops the round.
        assert!(requests[1]
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ToolResult { content, .. } if content == TOOL_RESULT_PLACEHOLDER)));
        assert!(
            !requests[2]
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        );
    }

    const NO_COLLAPSE_MSG: &str =
        "with no tool result to collapse the retry must prune instead of resending";

    #[tokio::test]
    async fn compact_history_prunes_when_there_is_nothing_to_collapse() {
        let provider = MockProvider::new(vec![
            Err(overflow_error()),
            Ok(text_response(StopReason::EndTurn)),
        ]);
        let mut history = History::new(vec![
            Message::user("first".into()),
            Message::user("second".into()),
        ]);
        summarize_history(&provider, &mut history, 0, None).await;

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
        summarize_history(&provider, &mut history, 0, Some(&session)).await;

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
        summarize_history(&provider, &mut history, 1, None).await;

        let carried = |messages: &[Message]| {
            messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(block, ContentBlock::Text { text } if text == CARRIED))
        };
        assert!(
            !carried(&provider.requests.lock().unwrap()[0]),
            "{CARRY_UNSENT_MSG}"
        );
        assert!(carried(history.as_slice()), "{CARRY_KEPT_MSG}");
    }

    const PREVIOUS_CHECKPOINT: &str =
        "Decision: keep the archive format. Next action: run the gate.";
    const UPDATED_CHECKPOINT: &str =
        "Decision: keep the archive format. Next action: run the gate. Tests pass.";

    #[tokio::test]
    async fn previous_checkpoint_is_anchored() {
        let provider = MockProvider::new(vec![Ok(text_response_with(UPDATED_CHECKPOINT))]);
        let mut history = History::new(vec![
            Message::synthetic(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: PREVIOUS_CHECKPOINT.into(),
                }],
                ..Default::default()
            },
            Message::user("new work".into()),
        ]);

        summarize_history(&provider, &mut history, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        let request = &requests[0];
        let prompt = request
            .last()
            .expect("the summary prompt is the last message");
        let prompt_text = prompt.first_text_content().expect("the prompt is text");
        assert!(prompt_text.starts_with(COMPACTION_USER));
        assert!(prompt_text.contains(CURRENT_CHECKPOINT));
        assert!(prompt_text.contains(PREVIOUS_CHECKPOINT));
        assert!(prompt_text.contains(UPDATE_CHECKPOINT));
        assert_eq!(
            request
                .iter()
                .filter(|m| m
                    .first_text_content()
                    .is_some_and(|text| { text.contains(PREVIOUS_CHECKPOINT) }))
                .count(),
            1,
            "the previous checkpoint appears once, in the prompt"
        );
        assert!(
            !request
                .iter()
                .any(|m| m.first_text_content() == Some(CHECKPOINT_HEADER)),
            "the old header is not sent as a normal message"
        );

        let messages = history.as_slice();
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.first_text_content() == Some(CHECKPOINT_HEADER))
                .count(),
            1,
            "the rebuilt history has exactly one checkpoint"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.first_text_content() == Some(UPDATED_CHECKPOINT))
        );
    }

    #[tokio::test]
    async fn old_history_without_checkpoint_falls_back() {
        let provider = MockProvider::new(vec![Ok(text_response_with("summary"))]);
        let mut history = History::new(vec![
            Message::user("first".into()),
            Message::user("second".into()),
        ]);

        summarize_history(&provider, &mut history, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        let request = &requests[0];
        assert!(
            !request.iter().any(|m| m
                .first_text_content()
                .is_some_and(|text| text.starts_with(CURRENT_CHECKPOINT))),
            "a history with no checkpoint must not grow an anchor"
        );
        assert!(!request.iter().any(|m| {
            m.first_text_content()
                .is_some_and(|text| text.contains(UPDATE_CHECKPOINT))
        }));
    }

    #[tokio::test]
    async fn overflow_retry_keeps_the_previous_checkpoint() {
        let provider = MockProvider::new(vec![
            Err(overflow_error()),
            Ok(text_response_with(UPDATED_CHECKPOINT)),
        ]);
        let mut history = History::new(vec![
            Message::synthetic(CHECKPOINT_HEADER.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: PREVIOUS_CHECKPOINT.into(),
                }],
                ..Default::default()
            },
            Message::user("old work".into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "old reply".into(),
                }],
                ..Default::default()
            },
            Message::user("new work".into()),
        ]);

        summarize_history(&provider, &mut history, 0, None).await;

        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(
                request
                    .iter()
                    .filter(|m| m
                        .first_text_content()
                        .is_some_and(|text| { text.contains(PREVIOUS_CHECKPOINT) }))
                    .count(),
                1,
                "the previous checkpoint survives every attempt"
            );
            assert!(
                request.iter().any(|m| m
                    .first_text_content()
                    .is_some_and(|text| { text.contains(UPDATE_CHECKPOINT) })),
                "the update instruction survives every attempt"
            );
        }
        assert!(
            requests[1].len() < requests[0].len(),
            "the retry drops an eligible round"
        );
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
                }],
                ..Default::default()
            },
        ]);
        summarize_history(&provider, &mut history, 0, None).await;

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
                ],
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
                content: vec![ContentBlock::tool_use("t1", "bash", serde_json::json!({}))],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("t1", "output", false)],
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
                content: vec![ContentBlock::tool_use("t1", "bash", serde_json::json!({}))],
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
                }],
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
                }],
                ..Default::default()
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("t1", "bash", serde_json::json!({}))],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("t1", "output", false)],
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
