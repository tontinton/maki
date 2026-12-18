use std::time::{Duration, Instant};

use maki_providers::provider::Provider;
use maki_providers::retry::{RetryPolicy, RetryState};
use maki_providers::{
    ContentBlock, ContextGauge, Message, Model, Overflow, ProviderEvent, QuotaReset,
    RequestOptions, StreamResponse, estimate_prompt_tokens,
};
use maki_storage::id::SessionRef;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::sleep;
use tracing::warn;

use crate::cancel::CancelToken;
use crate::{AgentError, AgentEvent, EventSender};

const FUNCTIONS_PREFIX: &str = "functions.";
/// Floor for the budget below, never applied above the model's own cap.
/// Anthropic derives the thinking budget from `max_tokens` (half of it, at
/// least 1024) and rejects a request where the two are equal, so flooring the
/// cap all the way down to 1024 would trade an overflow for a 400.
const MIN_OUTPUT_TOKENS: u32 = 4096;
/// Each round halves the ask, or lands exactly when the server quoted its own
/// numbers, so two is enough for both. Past that the prompt is the problem.
const MAX_BUDGET_RETRIES: u32 = 2;
/// `AgentError::retry_message` falls back to the raw `API error (400): ...`
/// body for an overflow, which is a paragraph of server arithmetic in a
/// one-line status bar. The only part the user can act on is that the same
/// turn is on its way back, asking for less.
const BUDGET_RETRY_MESSAGE: &str = "output budget too large, retrying smaller";
const QUOTA_WAIT_MESSAGE: &str = "quota used up, waiting for it to reset";
const QUOTA_RESET_SUFFIX: &str = ", resets in ";
const QUOTA_WINDOW_SUFFIX: &str = " (";
const QUOTA_WINDOW_CLOSE: &str = ")";
/// GPT models sometimes emit `functions.<name>`, a Codex training habit.
/// Stripped here at the provider boundary so no raw name enters the agent;
/// the batch plugin mirrors the rule in Lua.
pub(crate) fn canonical_tool_name(name: &str) -> &str {
    name.strip_prefix(FUNCTIONS_PREFIX).unwrap_or(name)
}

fn canonicalize_tool_names(message: &mut Message) {
    for block in &mut message.content {
        if let ContentBlock::ToolUse { name, .. } = block {
            *name = canonical_tool_name(name).to_owned();
        }
    }
}

/// Returns the text the attempt streamed, or `None` when the server sent
/// nothing back at all. A call announces itself only where it `runs_tools`:
/// a fork lists the session's tools only to share its prompt cache.
async fn forward_provider_events(
    mut prx: UnboundedReceiver<ProviderEvent>,
    event_tx: &EventSender,
    runs_tools: bool,
) -> Option<String> {
    let mut streamed: Option<String> = None;
    while let Some(pe) = prx.recv().await {
        let reply = streamed.get_or_insert_default();
        let ae = match pe {
            ProviderEvent::TextDelta { text } => {
                reply.push_str(&text);
                AgentEvent::TextDelta { text }
            }
            ProviderEvent::ThinkingDelta { text } => AgentEvent::ThinkingDelta { text },
            ProviderEvent::ProgressUpdate { text } => AgentEvent::ProgressUpdate { text },
            ProviderEvent::ToolUseStart { .. } if !runs_tools => continue,
            ProviderEvent::ToolUseStart { id, name } => AgentEvent::ToolPending {
                id,
                name: canonical_tool_name(&name).to_owned(),
            },
            ProviderEvent::PromptProgress {
                processed,
                total,
                cache,
            } => AgentEvent::PromptProgress {
                processed,
                total,
                cache,
            },
        };
        if event_tx.send(ae).is_err() {
            break;
        }
    }
    streamed
}

/// Cancelling mid-stream carries the text the user still sees on screen,
/// so the caller can keep it in history. A cancel during the retry backoff
/// carries nothing: the `Retry` event already made the view drop the failed
/// attempt's text (`stream_reset`), and history must agree with the view.
#[derive(Debug)]
pub(crate) enum StreamError {
    Cancelled {
        streamed: String,
    },
    /// The server turned the body down before sending anything back. Only
    /// then can the body be the cause. An error frame after the reply began
    /// means the server took the body and failed later.
    Refused(AgentError),
    Other(AgentError),
}

impl From<AgentError> for StreamError {
    fn from(e: AgentError) -> Self {
        Self::Other(e)
    }
}

impl From<StreamError> for AgentError {
    fn from(e: StreamError) -> Self {
        match e {
            StreamError::Cancelled { .. } => Self::Cancelled,
            StreamError::Refused(e) | StreamError::Other(e) => e,
        }
    }
}

/// The `max_tokens` one turn asks for.
///
/// Deliberately not "everything the window can spare": that ties `max_tokens`
/// to a prompt estimate, and an estimate that reads low buys a rejection from
/// every server enforcing `prompt + max_tokens <= context_window`. A turn asks
/// for what a turn needs, so the size the server checks is one maki chose.
///
/// Thinking is the exception, and not a small one. A dialect spends at most
/// half its `max_tokens` on thinking ([`Model::thinking_ceiling`]), so an
/// effort level the user picked arrives cut down unless twice its budget fits
/// here. On a high level that is most of the model's output cap.
///
/// The window clamp at the end is a backstop. Compaction reserves [`min_output`]
/// where the window can spare it ([`compaction::reserved`]), so a session that
/// compacts on schedule only meets it when the thinking reservation is what
/// crowds the window, and then the ceiling walks the thinking back down.
///
/// A model that declares no cap still gets a budget: "let the provider pick" is
/// unbounded on the servers that most need bounding (llama.cpp hands over the
/// rest of the window), and a size maki never set is one [`shrunk_budget`]
/// cannot climb down from.
///
/// [`compaction::reserved`]: super::compaction::reserved
fn planned_output(model: &Model, opts: RequestOptions, budget: u32, prompt: u32) -> u32 {
    let thinking_room = opts
        .thinking
        .reserved_thinking(model)
        .map_or(0, |n| n.saturating_mul(2));
    budget
        .max(thinking_room)
        .min(model.max_output_tokens.unwrap_or(u32::MAX))
        .min(model.context_window.saturating_sub(prompt))
        .max(min_output(model))
}

/// Smallest cap a turn may be trimmed to, never above what the model declared,
/// since it would reject a number it never offered. Compaction reserves the
/// same floor, so a session that compacts on schedule never reaches it.
pub(super) fn min_output(model: &Model) -> u32 {
    MIN_OUTPUT_TOKENS.min(model.max_output_tokens.unwrap_or(MIN_OUTPUT_TOKENS))
}

/// The budget to try after a server refused the last one.
///
/// A server that quoted its own numbers already did the arithmetic, so the next
/// attempt fits exactly. Without them, halving converges in a round or two.
/// `None` means nothing above `floor` is small enough and the prompt itself has
/// to give, which is the caller's problem.
fn shrunk_budget(current: u32, overflow: Overflow, window: u32, floor: u32) -> Option<u32> {
    let Overflow::Budget { prompt, limit } = overflow else {
        return None;
    };
    // A quote landing at or above the budget just refused was not the
    // arithmetic the server ran: `window` is maki's own number, and providers
    // that resolve limits per request (catalog, opencode) override it on the
    // way out. Halving is the honest answer then.
    let next = match prompt.map(|p| limit.unwrap_or(window).saturating_sub(p)) {
        Some(exact) if exact < current => exact,
        _ => current / 2,
    };
    (next >= floor && next < current).then_some(next)
}

#[derive(Clone, Copy)]
pub(crate) enum OutputBudget {
    /// Output tokens this kind of turn may generate. A summary needs far less
    /// than a coding turn, so the caller decides. See [`planned_output`].
    Planned(u32),
    /// The `max_tokens` an earlier request on the same prefix went out with,
    /// sent as is: planning it again against another prompt, cutting it to
    /// the window or shrinking it after a refusal would move the thinking
    /// budget derived from it, and with it the cache. The caller checks it
    /// fits, and a refusal is the caller's to fall back from.
    Replayed(u32),
}

impl OutputBudget {
    /// The `max_tokens` for a prompt of `prompt` tokens.
    fn for_prompt(self, model: &Model, opts: RequestOptions, prompt: u32) -> u32 {
        match self {
            Self::Planned(budget) => planned_output(model, opts, budget, prompt),
            Self::Replayed(budget) => budget,
        }
    }
}

/// A request the server answered.
pub(crate) struct Answered {
    pub response: StreamResponse,
    /// The `max_tokens` it was answered under.
    pub output_budget: u32,
    /// The window or a budget retry cut `output_budget` below what an empty
    /// prompt would get, so an answer cut at it says the prompt is too big.
    pub squeezed: bool,
    /// When the answered attempt went out, which is when its prompt cache
    /// entry was last read or written.
    pub sent_at: Instant,
}

/// One request, with everything that describes it. A struct and not a dozen
/// positional arguments, because the retry loop below re-sends it with one
/// field changed, and a caller swapping two `&str` would not be caught.
pub(crate) struct StreamRequest<'a> {
    pub provider: &'a dyn Provider,
    pub model: &'a Model,
    pub messages: &'a [Message],
    pub system: &'a str,
    pub tools: &'a Value,
    pub opts: RequestOptions,
    pub output_budget: OutputBudget,
    pub session_id: Option<&'a SessionRef>,
    pub retry: RetryPolicy,
}

/// `gauge` is `None` for a request whose messages are not the session's, as
/// compaction's stripped and collapsed rewrite and a fork are: neither its
/// size nor the count it comes back with says anything about the session,
/// and no tool call it streams runs.
pub(crate) async fn stream_with_retry(
    req: StreamRequest<'_>,
    mut gauge: Option<&mut ContextGauge>,
    event_tx: &EventSender,
    cancel: &CancelToken,
) -> Result<Answered, StreamError> {
    let StreamRequest {
        provider,
        model,
        messages,
        system,
        tools,
        opts,
        output_budget,
        session_id,
        retry,
    } = req;
    let runs_tools = gauge.is_some();
    let opts = opts.clamped(model);
    // The session's own size wins where it is larger, being a count a provider
    // made rather than a byte estimate.
    let measured = gauge.as_deref().map_or(0, ContextGauge::size);
    let prompt = estimate_prompt_tokens(messages, system, tools).max(measured);
    let floor = min_output(model);
    let roomy = output_budget.for_prompt(model, opts, 0);
    let mut budget = output_budget.for_prompt(model, opts, prompt);
    let mut budget_retries = 0;
    // Counted here rather than off `retry`, which neither a budget retry nor a
    // rotation spends, so the number otel and the status bar show never repeats
    // or walks backwards.
    let mut attempt = 0;
    // Rebuilding images a provider would refuse can take real time on the
    // first request of a session full of screenshots, and it all happens
    // before anything below can observe a cancel.
    let adapted = cancel
        .race(maki_providers::adapt_images_for_model(model, messages))
        .await
        .map_err(|_| StreamError::Cancelled {
            streamed: String::new(),
        })?;
    let messages = &*adapted;
    let wait_for_quota_reset = retry.wait_for_quota_reset;
    let mut retry = RetryState::new(retry, provider.keys().map_or(1, |keys| keys.key_count()));
    loop {
        // The turn budget is all that moves. What the model declares stays put:
        // the thinking a request may spend is read off the `max_tokens` this
        // produces, so the two can never disagree, whatever a provider
        // rewrites on the way out.
        let fitted = model.with_turn_output(budget);
        let model = &fitted;
        let started = Instant::now();
        let (ptx, prx) = unbounded_channel();
        let forwarder = tokio::spawn({
            let event_tx = event_tx.clone();
            async move { forward_provider_events(prx, &event_tx, runs_tools).await }
        });
        // `race` checks the token before it polls, so a run cancelled while a
        // retry slept on a server `Retry-After` never pays for the attempt it
        // woke up to make.
        let result = cancel
            .race(provider.stream_message(model, messages, system, tools, &ptx, opts, session_id))
            .await
            .unwrap_or(Err(AgentError::Cancelled));
        drop(ptx);
        let streamed = forwarder.await.expect("provider event forwarder panicked");
        match result {
            Ok(mut r) => {
                canonicalize_tool_names(&mut r.message);
                emit_api_request(model, &r, opts, started.elapsed());
                if let Some(gauge) = gauge.as_deref_mut() {
                    gauge.record(r.usage.total_input().min(u32::MAX as u64) as u32);
                }
                return Ok(Answered {
                    response: r,
                    output_budget: budget,
                    squeezed: budget < roomy,
                    sent_at: started,
                });
            }
            Err(AgentError::Cancelled) => {
                return Err(StreamError::Cancelled {
                    streamed: streamed.unwrap_or_default(),
                });
            }
            Err(e) => {
                attempt += 1;
                emit_api_error(model, &e, attempt, started.elapsed());
                // Nothing below would retry a refused body or switch keys for
                // it, so it can leave right here.
                if streamed.is_none() && e.is_body_refused() {
                    return Err(StreamError::Refused(e));
                }
                // Rotation is decided above anything `retry_kind()` says: a
                // fresh key and a delay cure different problems. A 401 or a 403
                // is dead for the key that produced it, fine for the next one,
                // and carries no retry kind at all, while waiting is the only
                // answer for a throttled account. So the pool gets walked
                // first, on nobody's budget.
                let rotated = e.should_rotate_key()
                    && retry.book_rotation()
                    && provider.keys().is_some_and(|keys| keys.rotate());
                // Every arm below only decides what the next attempt costs, so
                // the one tail after them is the only way round the loop.
                // The refusal itself is the real request, so armed replays
                // go out before usage is consulted: usage can lag the
                // window that just cleared, and Codex in particular still
                // reports a saturated window while the next real request
                // is accepted. A bounded burst of those replays, with a
                // short growing pause between them, is tried first; only
                // once they are spent does `fetch_usage` name the reset
                // to wait out, and that wait re-arms the burst after it. A
                // refusal marked `x-should-retry: false` is not replayed.
                let quota_probe = if rotated || !e.is_quota_refusal() || e.is_retry_refused() {
                    None
                } else {
                    retry.quota_probe()
                };
                // A saturated window that resets past the allowed total fails
                // the turn at once: the hinted retry would wake into the same
                // refusal. Usage names that window even when the 429 body
                // quotes a nearer reset for another window.
                let quota_reset_in = if rotated || quota_probe.is_some() {
                    None
                } else {
                    quota_reset(provider, &e, wait_for_quota_reset, cancel).await
                };
                let quota_wait = quota_reset_in
                    .as_ref()
                    .and_then(|reset| retry.quota_delay(Some(reset.wait)));
                let (message, delay) = if rotated || quota_probe.is_some() {
                    (
                        quota_retry_message(&e, quota_reset_in.as_ref()),
                        quota_probe.unwrap_or_default(),
                    )
                } else if let Some(wait) = quota_wait {
                    retry.arm_quota_probe();
                    (quota_wait_message(wait, quota_reset_in.as_ref()), wait)
                } else if let Some(reset) = &quota_reset_in {
                    return Err(quota_failure(&e, reset).into());
                } else if let Some(kind) = e.backoff_kind() {
                    let Some(delay) = retry.next_delay(kind, e.retry_after()) else {
                        return Err(e.into());
                    };
                    (e.retry_message(), delay)
                } else {
                    // A budget overflow is the one rejection maki caused itself,
                    // by asking for more output than the prompt left room for.
                    // Asking for less costs nothing, so it happens here instead
                    // of falling through to the caller, whose only remedy is to
                    // summarize the session away.
                    let Some(
                        overflow @ Overflow::Budget {
                            prompt: measured, ..
                        },
                    ) = e.overflow()
                    else {
                        return Err(e.into());
                    };
                    // The server counted the prompt maki could only estimate.
                    if let Some(gauge) = gauge.as_deref_mut() {
                        gauge.record(measured.unwrap_or(0));
                    }
                    let shrinks = matches!(output_budget, OutputBudget::Planned(_))
                        && budget_retries < MAX_BUDGET_RETRIES;
                    let Some(next) = shrinks
                        .then(|| shrunk_budget(budget, overflow, model.context_window, floor))
                        .flatten()
                    else {
                        return Err(e.into());
                    };
                    budget_retries += 1;
                    warn!(
                        model = %model.id,
                        from = budget,
                        to = next,
                        measured_prompt = measured,
                        "output budget did not fit the window, retrying smaller"
                    );
                    budget = next;
                    (BUDGET_RETRY_MESSAGE.to_owned(), Duration::ZERO)
                };
                // Every way back around the loop passes here, and it has to:
                // `AgentEvent::Retry` is the view's only cue to drop what the
                // failed attempt streamed (`stream_reset`). A path that looped
                // in silence would leave that text for the next attempt to be
                // appended to.
                let delay_ms = delay.as_millis() as u64;
                warn!(attempt, delay_ms, rotated, error = %e, "retryable, will retry");
                event_tx.send(AgentEvent::Retry {
                    attempt,
                    message,
                    delay_ms,
                })?;
                if !delay.is_zero() {
                    let _ = cancel.race(sleep(delay)).await;
                }
            }
        }
    }
}

/// The binding reset that refused this request, when waiting for it is on:
/// how long until it clears, and the window's own label when usage names
/// one. Usage is asked first: its binding saturated reset names the window
/// that refuses longest, which a body quoting only another window's reset
/// (Codex does, in `resets_in_seconds`) would understate. The error's own
/// hint — a `Retry-After` header, an Anthropic unified-reset header, or a
/// reset the 429 body itself quotes — is the fallback for a provider with
/// no usage endpoint, and its `None` leaves the ordinary budgets to decide.
async fn quota_reset(
    provider: &dyn Provider,
    error: &AgentError,
    enabled: bool,
    cancel: &CancelToken,
) -> Option<QuotaReset> {
    if !enabled || !error.is_quota_refusal() {
        return None;
    }
    let now_millis = jiff::Timestamp::now().as_millisecond().max(0) as u64;
    let usage_reset = match cancel.race(provider.fetch_usage()).await {
        Ok(Ok(Some(usage))) => usage.quota_reset_in(now_millis),
        _ => None,
    };
    match (usage_reset, error.retry_after().max(error.quota_reset())) {
        (Some(mut reset), Some(hint)) => {
            reset.wait = reset.wait.max(hint);
            Some(reset)
        }
        (reset, hint) => reset.or_else(|| {
            hint.map(|wait| QuotaReset {
                wait,
                label: String::new(),
            })
        }),
    }
}

fn quota_window_suffix(reset: Option<&QuotaReset>) -> String {
    match reset {
        Some(reset) if !reset.label.is_empty() => {
            format!("{QUOTA_WINDOW_SUFFIX}{}{QUOTA_WINDOW_CLOSE}", reset.label)
        }
        _ => String::new(),
    }
}

fn quota_retry_message(error: &AgentError, reset: Option<&QuotaReset>) -> String {
    format!("{}{}", error.retry_message(), quota_window_suffix(reset))
}

fn quota_wait_message(wait: Duration, reset: Option<&QuotaReset>) -> String {
    format!(
        "{QUOTA_WAIT_MESSAGE}{QUOTA_RESET_SUFFIX}{}s{}",
        wait.as_secs(),
        quota_window_suffix(reset)
    )
}

fn quota_failure(error: &AgentError, reset: &QuotaReset) -> AgentError {
    AgentError::Config {
        message: format!(
            "{}{}{QUOTA_RESET_SUFFIX}{}s",
            error.user_message(),
            quota_window_suffix(Some(reset)),
            reset.wait.as_secs()
        ),
    }
}

fn emit_api_request(model: &Model, r: &StreamResponse, opts: RequestOptions, took: Duration) {
    if !maki_otel::enabled() {
        return;
    }
    let usage = &r.usage;
    maki_otel::emit::api_request(&maki_otel::emit::ApiRequest {
        model: &model.id,
        provider: &model.provider,
        input_tokens: usage.input,
        output_tokens: usage.output,
        cache_read_tokens: usage.cache_read,
        cache_creation_tokens: usage.cache_creation,
        cost_usd: model.billed_cost(usage, opts.fast).unwrap_or(0.0),
        duration: took,
        stop_reason: r.stop_reason.map(<&'static str>::from),
    });
}

fn emit_api_error(model: &Model, error: &AgentError, attempt: u32, took: Duration) {
    if !maki_otel::enabled() {
        return;
    }
    maki_otel::emit::api_error(&maki_otel::emit::ApiError {
        model: &model.id,
        provider: &model.provider,
        error: &error_description(error),
        status_code: match error {
            AgentError::Api { status, .. } => Some(*status),
            _ => None,
        },
        attempt,
        duration: took,
    });
}

/// A provider's error body is often echoed request content (quoted message
/// text, masked keys, whatever a gateway returns), so only the status is
/// reported. Every other variant is generated locally.
fn error_description(error: &AgentError) -> String {
    match error {
        AgentError::Api { status, .. } => format!("API error ({status})"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::iter;
    use std::sync::Mutex;

    use maki_providers::{
        Effort, KeyHeader, KeyPool, KeyRotation, ResolvedAuth, Role, ThinkingConfig, TokenUsage,
    };
    use serde_json::json;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedSender;

    use super::*;

    const SECRET_BODY: &str = "messages.0.content: \"my private prompt\", key sk-abc";
    const WINDOW: u32 = 262_144;
    /// The shape that started all this: the declared output cap is the whole
    /// window, so "ask for what fits" asks for everything.
    const HUGE_MAX_OUTPUT: u32 = WINDOW;
    const SMALL_MAX_OUTPUT: u32 = 2_048;
    /// Half the window, as the real models declare it: `claude-sonnet-4` offers
    /// 128k of output against a 200k window. A cap equal to the whole window
    /// leaves no prompt small enough for `max` effort to fit beside it.
    const DECLARED_MAX_OUTPUT: u32 = WINDOW / 2;
    const TURN_BUDGET: u32 = 32_768;
    const SMALL_PROMPT: u32 = 1_000;
    const EXPLICIT_THINKING: u32 = 30_000;
    /// Less room than `TURN_BUDGET` wants.
    const CROWDED_ROOM: u32 = 10_000;
    const CROWDING_PROMPT: u32 = WINDOW - CROWDED_ROOM;

    fn model_with(max_output_tokens: Option<u32>) -> Model {
        let mut model = Model::from_spec("anthropic/claude-sonnet-4-20250514").unwrap();
        model.context_window = WINDOW;
        model.max_output_tokens = max_output_tokens;
        model
    }

    fn opts_with(thinking: ThinkingConfig) -> RequestOptions {
        RequestOptions {
            thinking,
            ..Default::default()
        }
    }

    // The budget does not move with the prompt, so no estimate error can make
    // the request malformed.
    #[test_case(Some(HUGE_MAX_OUTPUT), SMALL_PROMPT, TURN_BUDGET; "budget_ignores_a_small_prompt")]
    #[test_case(Some(HUGE_MAX_OUTPUT), WINDOW / 2, TURN_BUDGET; "budget_ignores_a_large_prompt")]
    #[test_case(Some(SMALL_MAX_OUTPUT), SMALL_PROMPT, SMALL_MAX_OUTPUT; "the_model_cap_still_wins")]
    // Backstop, reached only once compaction has been turned off or outrun.
    #[test_case(Some(HUGE_MAX_OUTPUT), CROWDING_PROMPT, CROWDED_ROOM; "a_crowded_window_trims_the_budget")]
    #[test_case(Some(HUGE_MAX_OUTPUT), WINDOW + 1, MIN_OUTPUT_TOKENS; "prompt_over_window_floors_at_minimum")]
    #[test_case(Some(SMALL_MAX_OUTPUT), WINDOW + 1, SMALL_MAX_OUTPUT; "floor_never_exceeds_the_model_cap")]
    // A size maki never set is one it cannot climb down from later.
    #[test_case(None, SMALL_PROMPT, TURN_BUDGET; "an_undeclared_cap_still_gets_a_budget")]
    fn the_output_budget_is_flat(
        max_output_tokens: Option<u32>,
        prompt_tokens: u32,
        expected: u32,
    ) {
        assert_eq!(
            planned_output(
                &model_with(max_output_tokens),
                opts_with(ThinkingConfig::Off),
                TURN_BUDGET,
                prompt_tokens
            ),
            expected
        );
    }

    /// The declared model and the one a request would carry, checked on the way
    /// out against the invariant that has to hold for every one of them:
    /// whatever the turn or a provider does to the output cap, the thinking is
    /// at most half the number on the wire, so the answer always has room and
    /// no dialect is handed a budget its own `max_tokens` refuses.
    fn fitted_with(thinking: ThinkingConfig, prompt: u32) -> (Model, Model) {
        let declared = model_with(Some(DECLARED_MAX_OUTPUT));
        let budget = planned_output(&declared, opts_with(thinking), TURN_BUDGET, prompt);
        let fitted = declared.with_turn_output(budget);

        let asked = fitted.output_tokens().expect("a budget is always set");
        assert!(
            thinking.request_thinking(&fitted).unwrap_or(0) * 2 <= asked,
            "{thinking} thinking does not fit under a {asked} token cap"
        );
        (declared, fitted)
    }

    /// The regression this half of the fix exists for. A dialect can only spend
    /// half its `max_tokens` on thinking, so a turn budget that ignored the
    /// effort level cut `high` on a 64k-cap model from 19200 thinking tokens to
    /// 9830. The turn asks for room instead, and the level is untouched.
    #[test_case(ThinkingConfig::Effort(Effort::Max) ; "the_top_effort_level")]
    #[test_case(ThinkingConfig::Budget(EXPLICIT_THINKING) ; "an_explicit_budget")]
    fn a_turn_budget_never_rescales_the_thinking_it_makes_room_for(thinking: ThinkingConfig) {
        let (declared, fitted) = fitted_with(thinking, SMALL_PROMPT);

        assert_eq!(
            thinking.request_thinking(&fitted),
            thinking.reserved_thinking(&declared)
        );
    }

    /// A window too full to hold the thinking the effort level asked for. The
    /// reservation used to ignore the window and ask for `2 x thinking` anyway,
    /// which Anthropic refuses with `input length and max_tokens exceed context
    /// limit`, and maki answered a refusal it had caused itself by compacting.
    /// On a 200k window that hit every `high` turn past 123k of prompt, well
    /// under the 160k where compaction was due.
    #[test_case(ThinkingConfig::Effort(Effort::Max), CROWDING_PROMPT ; "a_sliver_of_room_left")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), WINDOW + 1 ; "no_room_left_at_all")]
    #[test_case(ThinkingConfig::Budget(EXPLICIT_THINKING), WINDOW + 1 ; "an_explicit_budget_gives_too")]
    fn a_crowded_window_cuts_the_thinking_instead_of_the_request(
        thinking: ThinkingConfig,
        prompt: u32,
    ) {
        let (declared, fitted) = fitted_with(thinking, prompt);
        let asked = fitted.output_tokens().expect("a budget is always set");
        let room = WINDOW.saturating_sub(prompt);

        assert!(
            asked <= room.max(min_output(&declared)),
            "asked for {asked} of output with {room} left in the window"
        );
        assert!(
            thinking.request_thinking(&fitted) < thinking.reserved_thinking(&declared),
            "the thinking has to give where the window cannot house it"
        );
    }

    const SERVER_LIMIT: u32 = 200_000;
    const SERVER_PROMPT: u32 = 180_000;

    const UNQUOTED: Overflow = Overflow::Budget {
        prompt: None,
        limit: None,
    };

    #[test_case(
        TURN_BUDGET,
        Overflow::Budget { prompt: Some(SERVER_PROMPT), limit: Some(SERVER_LIMIT) },
        Some(SERVER_LIMIT - SERVER_PROMPT)
        ; "quoted_numbers_land_exactly"
    )]
    #[test_case(TURN_BUDGET, UNQUOTED, Some(TURN_BUDGET / 2) ; "otherwise_halve")]
    // Our window is a fallback the provider overrides, so the subtraction
    // comes out above what was just refused and says nothing.
    #[test_case(
        TURN_BUDGET,
        Overflow::Budget { prompt: Some(SMALL_PROMPT), limit: None },
        Some(TURN_BUDGET / 2)
        ; "a_quote_that_cannot_be_the_real_arithmetic_falls_back_to_halving"
    )]
    // No budget is small enough, so the transcript is what has to give.
    #[test_case(
        TURN_BUDGET,
        Overflow::Budget { prompt: Some(WINDOW), limit: None },
        None
        ; "a_full_window_cannot_be_fixed_by_shrinking"
    )]
    // Halving below the floor would trade the overflow for a 400 on the very
    // same request, so the retrying stops here.
    #[test_case(MIN_OUTPUT_TOKENS, UNQUOTED, None ; "the_floor_is_the_last_stop")]
    #[test_case(TURN_BUDGET, Overflow::Prompt, None ; "a_prompt_overflow_is_not_ours_to_retry")]
    fn shrinking_answers_what_the_server_said(
        current: u32,
        overflow: Overflow,
        expected: Option<u32>,
    ) {
        assert_eq!(
            shrunk_budget(current, overflow, WINDOW, MIN_OUTPUT_TOKENS),
            expected
        );
    }

    #[test]
    fn tool_use_names_canonicalized() {
        let mut message = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text { text: "hi".into() },
                ContentBlock::tool_use("t1", "functions.bash", json!({})),
                ContentBlock::tool_use("t2", "read", json!({})),
                ContentBlock::tool_use("t3", "my_functions.x", json!({})),
            ],
            ..Default::default()
        };
        canonicalize_tool_names(&mut message);
        let names: Vec<&str> = message.tool_uses().map(|(_, name, _)| name).collect();
        assert_eq!(names, ["bash", "read", "my_functions.x"]);
    }

    #[test]
    fn a_reported_api_error_leaves_the_provider_body_behind() {
        let error = AgentError::api(400, SECRET_BODY);
        let reported = error_description(&error);
        assert!(!reported.contains("private"));
        assert_eq!(reported, "API error (400)");
    }

    /// The kind of server this module exists for: it enforces
    /// `prompt + max_tokens <= window` and counts the prompt with its own
    /// tokenizer, which reads higher than maki's byte estimate. Any budget
    /// derived from that estimate is too big by construction.
    struct StrictServer {
        window: u32,
        requests: Mutex<Vec<u32>>,
        called: Mutex<Vec<Instant>>,
    }

    impl StrictServer {
        fn new(window: u32) -> Self {
            Self {
                window,
                requests: Mutex::default(),
                called: Mutex::default(),
            }
        }
    }

    impl Provider for StrictServer {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> maki_providers::provider::BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let prompt = (estimate_prompt_tokens(messages, system, tools) as f32
                    * UNDERCOUNT_FACTOR) as u32;
                let asked = model.output_tokens().unwrap_or(0);
                self.requests.lock().unwrap().push(asked);
                self.called.lock().unwrap().push(Instant::now());
                if prompt + asked > self.window {
                    return Err(AgentError::api(
                        400,
                        format!(
                            "This model's maximum context length is {} tokens. However, you requested {} tokens ({prompt} in the messages, {asked} in the completion).",
                            self.window,
                            prompt + asked
                        ),
                    ));
                }
                Ok(StreamResponse {
                    message: Message::user("ok".into()),
                    usage: TokenUsage {
                        input: u64::from(prompt),
                        ..Default::default()
                    },
                    stop_reason: Some(maki_providers::StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(
            &self,
        ) -> maki_providers::provider::BoxFuture<
            '_,
            Result<Vec<maki_providers::ModelInfo>, AgentError>,
        > {
            Box::pin(async { unimplemented!() })
        }
    }

    const UNDERCOUNT_FACTOR: f32 = 1.25;
    const TRANSCRIPT_BYTES: usize = 200_000;
    const STRICT_WINDOW: u32 = 262_144;
    /// Roomy enough for the transcript, too tight for the transcript plus a
    /// whole turn budget.
    const CROWDED_WINDOW: u32 = 80_000;

    fn transcript() -> Vec<Message> {
        vec![Message::user("x".repeat(TRANSCRIPT_BYTES))]
    }

    fn strict_model(window: u32) -> Model {
        let mut model = model_with(Some(window));
        model.context_window = window;
        model
    }

    async fn send(
        provider: &dyn Provider,
        model: &Model,
        gauge: Option<&mut ContextGauge>,
        retry: RetryPolicy,
        output_budget: OutputBudget,
    ) -> (Result<Answered, StreamError>, Vec<AgentEvent>) {
        let (tx, mut rx) = unbounded_channel();
        let result = stream_with_retry(
            StreamRequest {
                provider,
                model,
                messages: &transcript(),
                system: "",
                tools: &json!([]),
                opts: RequestOptions::default(),
                output_budget,
                session_id: None,
                retry,
            },
            gauge,
            &EventSender::new(tx, 0),
            &CancelToken::none(),
        )
        .await;
        (
            result,
            iter::from_fn(|| rx.try_recv().ok())
                .map(|envelope| envelope.event)
                .collect(),
        )
    }

    fn retries_of(events: &[AgentEvent]) -> Vec<(u32, &str, u64)> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Retry {
                    attempt,
                    message,
                    delay_ms,
                } => Some((*attempt, message.as_str(), *delay_ms)),
                _ => None,
            })
            .collect()
    }

    /// A subscription provider that refuses with a bare 429 `refusals`
    /// times, then answers, and reports a reset one second out through
    /// `fetch_usage`. `usage_calls` counts that endpoint, so a test can
    /// assert the replays happen before it is read. `retry_refused` marks the
    /// refusals `x-should-retry: false`.
    struct QuotaServer {
        calls: Mutex<u32>,
        refusals: u32,
        usage_calls: Mutex<u32>,
        retry_refused: bool,
    }

    impl Provider for QuotaServer {
        fn stream_message<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> maki_providers::provider::BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                if *calls <= self.refusals {
                    return Err(AgentError::Api {
                        status: 429,
                        message: "rate limited".into(),
                        retry_after: None,
                        quota_reset: None,
                        retry_refused: self.retry_refused,
                    });
                }
                Ok(StreamResponse {
                    message: Message::user("ok".into()),
                    usage: TokenUsage::default(),
                    stop_reason: Some(maki_providers::StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(
            &self,
        ) -> maki_providers::provider::BoxFuture<
            '_,
            Result<Vec<maki_providers::ModelInfo>, AgentError>,
        > {
            Box::pin(async { Ok(vec![]) })
        }

        fn fetch_usage(
            &self,
        ) -> maki_providers::provider::BoxFuture<
            '_,
            Result<Option<maki_providers::ProviderUsage>, AgentError>,
        > {
            Box::pin(async move {
                *self.usage_calls.lock().unwrap() += 1;
                let reset_at = (jiff::Timestamp::now().as_millisecond() + 1_000) as u64;
                Ok(Some(maki_providers::ProviderUsage {
                    plan: None,
                    limits: vec![maki_providers::UsageLimit {
                        label: "session".into(),
                        percentage: Some(100),
                        reset_at: Some(reset_at),
                        detail: None,
                    }],
                    by_model_today: vec![],
                }))
            })
        }
    }

    fn quota_waiting_policy() -> RetryPolicy {
        RetryPolicy {
            wait_for_quota_reset: true,
            quota_wait_max: Duration::from_secs(60),
            ..RetryPolicy::default()
        }
    }

    /// Refusals are replayed at once, before usage is consulted at all:
    /// the real request is the only proof a window usage still calls shut
    /// has cleared, and Codex does exactly that. The burst is bounded —
    /// the first replay is immediate, later ones pause briefly — and only
    /// once it is spent is the announced reset waited out whole. The
    /// unhinted budget is zero: no ordinary retry may spend those attempts.
    #[tokio::test(start_paused = true)]
    async fn a_quota_429_is_replayed_at_once_before_consulting_usage() {
        let server = QuotaServer {
            calls: Mutex::default(),
            refusals: 4,
            usage_calls: Mutex::default(),
            retry_refused: false,
        };

        let (result, events) = send(
            &server,
            &strict_model(STRICT_WINDOW),
            None,
            RetryPolicy {
                max_retries: 0,
                ..quota_waiting_policy()
            },
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await;

        result.expect("the turn resumes after the wait");
        let retries = retries_of(&events);
        assert_eq!(
            retries.len(),
            4,
            "three replays, then the wait, got {retries:?}"
        );
        assert_eq!(retries[0].2, NO_WAIT, "the first replay waits for nothing");
        for retry in &retries[..3] {
            assert!(
                !retry.1.starts_with(QUOTA_WAIT_MESSAGE),
                "a replay is not a wait: {}",
                retry.1
            );
        }
        assert!(
            retries[1].2 > NO_WAIT && retries[1].2 < 60_000,
            "later replays pause briefly, not for an hour: {retries:?}"
        );
        assert!(
            retries[3].1.starts_with(QUOTA_WAIT_MESSAGE),
            "a spent burst earns the wait: {}",
            retries[3].1
        );
        assert!(
            retries[3].2 > NO_WAIT,
            "the wait sleeps to the announced reset: {retries:?}"
        );
        assert_eq!(
            *server.calls.lock().unwrap(),
            5,
            "refused four times, answered by the replay after the wait"
        );
        assert_eq!(
            *server.usage_calls.lock().unwrap(),
            1,
            "usage is read only for the wait that follows the spent burst"
        );
    }

    /// A window still shut refuses every replay. Each burst is bounded
    /// and followed by one wait, which re-arms the burst after it, so two
    /// waits are never taken in a row on the same stale usage answer.
    #[tokio::test(start_paused = true)]
    async fn a_quota_429_is_waited_out_when_the_user_opted_in() {
        let server = QuotaServer {
            calls: Mutex::default(),
            refusals: 5,
            usage_calls: Mutex::default(),
            retry_refused: false,
        };

        let (result, events) = send(
            &server,
            &strict_model(STRICT_WINDOW),
            None,
            quota_waiting_policy(),
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await;

        result.expect("the turn resumes after the wait");
        let retries = retries_of(&events);
        assert_eq!(
            retries.len(),
            5,
            "three replays, a wait, one replay, then the answer, got {retries:?}"
        );
        assert!(
            retries[3].1.starts_with(QUOTA_WAIT_MESSAGE),
            "a spent burst earns the wait: {}",
            retries[3].1
        );
        assert_eq!(
            retries[4].2, NO_WAIT,
            "the replay after the wait is at once"
        );
        assert!(
            !retries[4].1.starts_with(QUOTA_WAIT_MESSAGE),
            "a replay is not a wait: {}",
            retries[4].1
        );
        assert_eq!(
            *server.calls.lock().unwrap(),
            6,
            "refused five times over burst/wait/burst, then answered"
        );
    }

    /// With waiting off, the same server fails the turn on its first refusal
    /// and usage is never read.
    #[tokio::test(start_paused = true)]
    async fn a_quota_429_fails_fast_when_waiting_is_off() {
        let server = QuotaServer {
            calls: Mutex::default(),
            refusals: 1,
            usage_calls: Mutex::default(),
            retry_refused: false,
        };

        let (result, _events) = send(
            &server,
            &strict_model(STRICT_WINDOW),
            None,
            RetryPolicy {
                max_retries: 0,
                ..RetryPolicy::default()
            },
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await;

        assert!(result.is_err(), "no waiting was asked for");
        assert_eq!(*server.calls.lock().unwrap(), 1, "asked once and stopped");
        assert_eq!(
            *server.usage_calls.lock().unwrap(),
            0,
            "usage is never read"
        );
    }

    /// `x-should-retry: false` says the same request fails the same way, so
    /// the refusal is not replayed: usage names the reset and the first retry
    /// is the wait.
    #[tokio::test(start_paused = true)]
    async fn a_refused_quota_429_waits_without_replaying() {
        let server = QuotaServer {
            calls: Mutex::default(),
            refusals: 1,
            usage_calls: Mutex::default(),
            retry_refused: true,
        };

        let (result, events) = send(
            &server,
            &strict_model(STRICT_WINDOW),
            None,
            quota_waiting_policy(),
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await;

        result.expect("the turn resumes after the wait");
        let retries = retries_of(&events);
        assert_eq!(retries.len(), 1, "one wait and no replay: {retries:?}");
        assert!(
            retries[0].1.starts_with(QUOTA_WAIT_MESSAGE),
            "the first retry is the wait: {}",
            retries[0].1
        );
        assert_eq!(*server.usage_calls.lock().unwrap(), 1, "usage named it");
        assert_eq!(
            *server.calls.lock().unwrap(),
            2,
            "refused once, answered after the wait"
        );
    }

    /// A refusal whose body names the weekly window, while usage shows that
    /// window saturated days out and the 5-hour window still open. Waiting
    /// for the 5-hour reset would wake into the weekly refusal again, so
    /// the binding (latest saturated) reset decides; past the allowed wait
    /// the turn fails instead of looping on the hinted 1h cap.
    struct WeeklyQuotaServer {
        calls: Mutex<u32>,
        usage_calls: Mutex<u32>,
    }

    impl Provider for WeeklyQuotaServer {
        fn stream_message<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> maki_providers::provider::BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                *self.calls.lock().unwrap() += 1;
                Err(AgentError::from_parts(
                    429,
                    |_| None,
                    r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_at":1797793413,"eligible_promo":null,"limit_window_minutes":10080,"resets_in_seconds":482452}}"#.into(),
                ))
            })
        }

        fn list_models(
            &self,
        ) -> maki_providers::provider::BoxFuture<
            '_,
            Result<Vec<maki_providers::ModelInfo>, AgentError>,
        > {
            Box::pin(async { Ok(vec![]) })
        }

        fn fetch_usage(
            &self,
        ) -> maki_providers::provider::BoxFuture<
            '_,
            Result<Option<maki_providers::ProviderUsage>, AgentError>,
        > {
            Box::pin(async move {
                *self.usage_calls.lock().unwrap() += 1;
                let now = jiff::Timestamp::now().as_millisecond() as u64;
                Ok(Some(maki_providers::ProviderUsage {
                    plan: Some("plus".into()),
                    limits: vec![
                        maki_providers::UsageLimit {
                            label: "5-hour usage".into(),
                            percentage: Some(38),
                            reset_at: Some(now + 17_280_000),
                            detail: None,
                        },
                        maki_providers::UsageLimit {
                            label: "Weekly usage".into(),
                            percentage: Some(100),
                            reset_at: Some(now + 482_452_000),
                            detail: None,
                        },
                    ],
                    by_model_today: vec![],
                }))
            })
        }
    }

    /// On the paused clock a timeout counts the turn's own sleeps, so it
    /// fails if the turn sleeps out any wait longer than this.
    const FAIL_FAST_WITHIN: Duration = Duration::from_secs(30);

    #[tokio::test(start_paused = true)]
    async fn a_weekly_saturated_quota_fails_fast_past_the_allowed_wait() {
        let server = WeeklyQuotaServer {
            calls: Mutex::default(),
            usage_calls: Mutex::default(),
        };

        let (result, events) = tokio::time::timeout(
            FAIL_FAST_WITHIN,
            send(
                &server,
                &strict_model(STRICT_WINDOW),
                None,
                quota_waiting_policy(),
                OutputBudget::Planned(TURN_BUDGET),
            ),
        )
        .await
        .expect("the wait is refused at once, not slept out");

        let Err(failure) = result else {
            panic!("the weekly reset is past the allowed wait");
        };
        let failure = match &failure {
            StreamError::Refused(error) | StreamError::Other(error) => error.user_message(),
            StreamError::Cancelled { .. } => String::new(),
        };
        assert!(
            failure.contains("weekly usage limit reached (Weekly usage), resets in "),
            "the failure names the weekly window and its reset: {failure}"
        );
        let retries = retries_of(&events);
        assert!(
            retries
                .iter()
                .all(|retry| retry.1.contains("Weekly usage limit reached")),
            "probes name the weekly window from the body: {retries:?}"
        );
        assert!(
            retries.iter().all(|retry| retry.2 < 3_600_000),
            "no hour-long hinted retry: {retries:?}"
        );
        assert_eq!(
            *server.calls.lock().unwrap(),
            4,
            "three probes, then a failure on the binding reset: {retries:?}"
        );
    }

    const FIRST_ATTEMPT: u32 = 1;
    const NO_WAIT: u64 = 0;

    /// A race wakes from whichever side gets there first, so racing the token
    /// against the request still sent it about half the time. `race` checks the
    /// token before it polls at all.
    #[tokio::test]
    async fn a_cancelled_run_is_never_billed_for_a_request() {
        let server = StrictServer::new(STRICT_WINDOW);
        let (trigger, cancel) = CancelToken::new();
        trigger.cancel();
        let (tx, _rx) = unbounded_channel();

        let result = stream_with_retry(
            StreamRequest {
                provider: &server,
                model: &strict_model(STRICT_WINDOW),
                messages: &transcript(),
                system: "",
                tools: &json!([]),
                opts: RequestOptions::default(),
                output_budget: OutputBudget::Planned(TURN_BUDGET),
                session_id: None,
                retry: RetryPolicy::default(),
            },
            None,
            &EventSender::new(tx, 0),
            &cancel,
        )
        .await;

        assert!(matches!(result, Err(StreamError::Cancelled { .. })));
        assert!(
            server.requests.lock().unwrap().is_empty(),
            "a cancelled run reached the provider"
        );
    }

    /// `AgentEvent::Retry` is the only thing that makes the view drop what the
    /// refused attempt already streamed, so a budget retry that shrinks the ask
    /// silently leaves the dead attempt's text on screen for the answer that
    /// replaces it to be appended to.
    #[test_case(STRICT_WINDOW, &[] ; "a_request_that_fits_reports_nothing")]
    #[test_case(CROWDED_WINDOW, &[(FIRST_ATTEMPT, BUDGET_RETRY_MESSAGE, NO_WAIT)] ; "a_shrunk_budget_is_reported_like_any_other_retry")]
    #[tokio::test]
    async fn every_way_round_the_loop_tells_the_view_to_start_over(
        window: u32,
        expected: &[(u32, &str, u64)],
    ) {
        let server = StrictServer::new(window);
        let mut gauge = ContextGauge::default();

        let (result, events) = send(
            &server,
            &strict_model(window),
            Some(&mut gauge),
            RetryPolicy::default(),
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await;

        result.expect("a shrunk budget is answered");
        assert_eq!(retries_of(&events), expected);
    }

    #[test_case(STRICT_WINDOW, 1 ; "a_window_sized_cap_still_leaves_room_for_the_prompt")]
    // A retry is cheap and compaction is not, so a budget that genuinely does
    // not fit comes back smaller, with nothing summarized away to get there.
    #[test_case(CROWDED_WINDOW, 2 ; "a_budget_that_does_not_fit_is_retried_smaller")]
    #[tokio::test]
    async fn a_strict_server_is_answered_without_dropping_context(window: u32, attempts: usize) {
        let server = StrictServer::new(window);
        let mut gauge = ContextGauge::default();

        let answered = send(
            &server,
            &strict_model(window),
            Some(&mut gauge),
            RetryPolicy::default(),
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await
        .0
        .expect("a flat budget leaves the window room for the prompt");

        let asks = server.requests.lock().unwrap().clone();
        assert_eq!(asks.len(), attempts, "asked for {asks:?}");
        assert!(
            asks[0] <= TURN_BUDGET,
            "the first ask is a turn budget, not the window"
        );
        assert!(
            asks.windows(2).all(|pair| pair[1] < pair[0]),
            "every retry asks for less than the ask that was refused"
        );
        assert_eq!(
            u64::from(gauge.size()),
            answered.response.usage.input,
            "the session keeps the server's count, not the estimate under it"
        );
    }

    /// A fork's prompt cache was written under the thinking budget this sets,
    /// so a smaller one would send it cold. The caller falls back instead.
    #[tokio::test]
    async fn a_replayed_budget_is_never_shrunk() {
        let server = StrictServer::new(CROWDED_WINDOW);

        let (result, _) = send(
            &server,
            &strict_model(CROWDED_WINDOW),
            None,
            RetryPolicy::default(),
            OutputBudget::Replayed(TURN_BUDGET),
        )
        .await;

        assert!(
            result.is_err(),
            "a refused replay is the caller's to answer"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    /// The cache entry a request reads or writes lives from when the answered
    /// attempt went out: not from the refused one before it, nor from the end
    /// of a reply that may have streamed for minutes.
    #[tokio::test]
    async fn the_sent_time_is_when_the_answered_attempt_went_out() {
        let server = StrictServer::new(CROWDED_WINDOW);

        let answered = send(
            &server,
            &strict_model(CROWDED_WINDOW),
            Some(&mut ContextGauge::default()),
            RetryPolicy::default(),
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await
        .0
        .expect("a shrunk budget is answered");

        let called = server.called.lock().unwrap().clone();
        let [refused, accepted] = called[..] else {
            panic!("{called:?}");
        };
        assert!((refused..=accepted).contains(&answered.sent_at));
        assert!(answered.squeezed, "the retry cut the budget");
    }

    const POOL_KEYS: [&str; 3] = ["sk-first", "sk-second", "sk-third"];
    const FULL_POOL: usize = POOL_KEYS.len();
    const SINGLE_KEY: usize = 1;
    const ONE_RETRY: u32 = 1;
    const RATE_LIMITED: u16 = 429;
    const UNAUTHORIZED: u16 = 401;
    const FORBIDDEN: u16 = 403;
    const REJECTED_BODY: &str = "this key is done";
    const POOLED_SLUG: &str = "pooled-test-server";

    /// Every rotation case runs with nothing to spend, so any path that reaches
    /// a budget fails on the spot: that the walk happens anyway is the proof
    /// that a fresh key costs neither a retry nor a delay, and that no case
    /// sleeps.
    fn no_budget() -> RetryPolicy {
        RetryPolicy {
            max_retries: 0,
            max_timeout_retries: 0,
            ..RetryPolicy::default()
        }
    }

    /// A server behind a key pool: it rejects with `status` until the key in
    /// `relents_for` is the current one, and records the key every request was
    /// made with, so a walk shows up as distinct keys rather than as a count.
    struct PooledServer {
        pool: KeyPool,
        auth: Mutex<ResolvedAuth>,
        status: u16,
        relents_for: Option<&'static str>,
        retry_refused: bool,
        seen: Mutex<Vec<String>>,
    }

    impl PooledServer {
        fn new(keys: usize, status: u16, relents_for: Option<&'static str>) -> Self {
            let pool = KeyPool::from_keys(POOL_KEYS[..keys].iter().map(|k| (*k).into()).collect());
            let auth = ResolvedAuth::bearer(POOLED_SLUG, pool.current()).unwrap();
            Self {
                pool,
                auth: Mutex::new(auth),
                status,
                relents_for,
                retry_refused: false,
                seen: Mutex::default(),
            }
        }

        fn keys_seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Provider for PooledServer {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> maki_providers::provider::BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let key = self.pool.current().to_owned();
                let relents = self.relents_for == Some(key.as_str());
                self.seen.lock().unwrap().push(key);
                if !relents {
                    return Err(AgentError::Api {
                        status: self.status,
                        message: REJECTED_BODY.into(),
                        retry_after: None,
                        quota_reset: None,
                        retry_refused: self.retry_refused,
                    });
                }
                Ok(StreamResponse {
                    message: Message::user("ok".into()),
                    usage: TokenUsage::default(),
                    stop_reason: Some(maki_providers::StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(
            &self,
        ) -> maki_providers::provider::BoxFuture<
            '_,
            Result<Vec<maki_providers::ModelInfo>, AgentError>,
        > {
            Box::pin(async { unimplemented!() })
        }

        fn keys(&self) -> Option<KeyRotation<'_>> {
            Some(KeyRotation::new(&self.pool, &self.auth, KeyHeader::Bearer))
        }
    }

    /// Sends one turn through the pool and checks what the loop's tail owes the
    /// view for every rotation it took: a `Retry` event at all, so the failed
    /// attempt's half printed text is dropped instead of appended to, and a
    /// zero delay, because a fresh key waits for nothing.
    async fn send_pooled(server: &PooledServer) -> Result<Answered, StreamError> {
        let (result, events) = send(
            server,
            &strict_model(STRICT_WINDOW),
            None,
            no_budget(),
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await;

        let retries = retries_of(&events);
        assert_eq!(
            retries.len(),
            server.keys_seen().len() - 1,
            "every rotation announces itself: {events:?}"
        );
        for (nth, (attempt, _, delay_ms)) in retries.iter().enumerate() {
            assert_eq!(*attempt as usize, nth + 1, "attempts count up from one");
            assert_eq!(*delay_ms, NO_WAIT, "a rotation waits for nothing");
        }
        result
    }

    /// The reported regression: a 429 on the first key used to spend the rate
    /// limit budget before anything rotated, so a pool whose budget was zero
    /// never reached its other keys at all.
    #[tokio::test]
    async fn a_fresh_key_is_tried_without_spending_the_retry_budget() {
        let server = PooledServer::new(FULL_POOL, RATE_LIMITED, Some(POOL_KEYS[FULL_POOL - 1]));

        send_pooled(&server)
            .await
            .expect("the last key in the pool answers");

        assert_eq!(
            server.keys_seen(),
            POOL_KEYS,
            "the walk tries each key once, in the pool's order"
        );
    }

    /// A 401 and a 403 carry no retry kind at all, which is why rotation is
    /// decided above `retry_kind()`: the key that produced one is dead and the
    /// next one may be fine. `x-should-retry: false` is about the same request,
    /// and another key makes another request, so it does not stop the walk.
    /// Whatever the status, the walk ends when the pool does.
    #[test_case(RATE_LIMITED, FULL_POOL, false  ; "a_rate_limit_walks_the_whole_pool")]
    #[test_case(UNAUTHORIZED, FULL_POOL, false  ; "unauthorized_walks_the_whole_pool")]
    #[test_case(FORBIDDEN, FULL_POOL, false     ; "forbidden_walks_the_whole_pool")]
    #[test_case(UNAUTHORIZED, SINGLE_KEY, false ; "a_lone_key_is_tried_once")]
    #[test_case(RATE_LIMITED, FULL_POOL, true   ; "a_refused_rate_limit_walks_the_whole_pool")]
    #[test_case(UNAUTHORIZED, FULL_POOL, true   ; "a_refused_unauthorized_walks_the_whole_pool")]
    #[tokio::test]
    async fn a_spent_pool_is_walked_once_and_then_gives_up(
        status: u16,
        keys: usize,
        retry_refused: bool,
    ) {
        let server = PooledServer {
            retry_refused,
            ..PooledServer::new(keys, status, None)
        };

        let result = send_pooled(&server).await;

        assert!(result.is_err(), "no key in the pool is accepted");
        assert_eq!(server.keys_seen().len(), keys, "and no key is tried twice");
    }

    #[test_case(false, FIRST_ATTEMPT + ONE_RETRY ; "an_unrefused_rate_limit_is_waited_out")]
    #[test_case(true, FIRST_ATTEMPT              ; "a_refused_rate_limit_is_not_waited_out")]
    #[tokio::test]
    async fn x_should_retry_false_skips_the_backoff(retry_refused: bool, requests: u32) {
        let server = PooledServer {
            retry_refused,
            ..PooledServer::new(SINGLE_KEY, RATE_LIMITED, None)
        };
        let budget = RetryPolicy {
            base_delay: Duration::ZERO,
            max_retries: ONE_RETRY,
            ..no_budget()
        };

        let (result, _) = send(
            &server,
            &strict_model(STRICT_WINDOW),
            None,
            budget,
            OutputBudget::Planned(TURN_BUDGET),
        )
        .await;

        assert!(result.is_err(), "the lone key is never accepted");
        assert_eq!(server.keys_seen().len(), requests as usize);
    }
}
