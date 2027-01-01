//! Prompt size accounting.
//!
//! An estimate maki computes from message bytes, and the count the provider
//! returns with a response. [`ContextGauge`] carries one session's running
//! total, so a measurement is never re-derived from an estimate. Every
//! measurement also teaches it a bytes-per-token ratio, so the text appended
//! between measurements is estimated as closely as the session can know it.

use serde_json::Value;

use crate::types::{ContentBlock, Message, is_deferred_tool};

const CHARS_PER_TOKEN: usize = 4;
/// Flat per image, because all we have is the encoded blob, and its size
/// tracks compression rather than the tile count the provider bills. A
/// screenshot at the sizes [`crate::adapt_images_for_model`] allows lands near
/// this. Counting nothing understated exactly the transcripts most likely to
/// overflow.
const TOKENS_PER_IMAGE: u32 = 1_500;
/// Bounds of the learned bytes-per-token ratio, narrow enough that no
/// measurement can make an estimate absurd.
const MIN_CHARS_PER_TOKEN: f64 = CHARS_PER_TOKEN as f64 / 2.0;
const MAX_CHARS_PER_TOKEN: f64 = CHARS_PER_TOKEN as f64 * 2.0;
/// An observation with fewer text tokens than this teaches nothing: the
/// image charge comes off the measurement as an estimate, and its error
/// can exceed a remainder this small.
const MIN_TEXT_TOKENS: u32 = 1_000;

/// Counts message content only. The system prompt and the tool schemas, a five
/// figure baseline on a full tool set, are not in here, so this must never
/// replace a context size the provider measured.
pub fn estimate_message_tokens(messages: &[Message]) -> u32 {
    estimate_message_tokens_at(messages, CHARS_PER_TOKEN as f64)
}

/// [`estimate_message_tokens`] with a learned bytes-per-token ratio in place
/// of the built-in constant. Images keep their flat charge whatever the
/// ratio, since what they bill is the tiles, not the encoded size.
fn estimate_message_tokens_at(messages: &[Message], chars_per_token: f64) -> u32 {
    let (total_bytes, _, images) = content_stats(messages);
    let text = (total_bytes as f64 / chars_per_token).round() as u32;
    // Any content costs at least one token, whatever the ratio.
    text.max(u32::from(total_bytes > 0)) + images * TOKENS_PER_IMAGE
}

/// [`estimate_message_tokens`] plus the system prompt and the serialized tool
/// schemas, which a server checking `prompt + max_tokens <= context_window`
/// counts too. A deferred definition travels in the request but not in the
/// context, so it is not counted.
pub fn estimate_prompt_tokens(messages: &[Message], system: &str, tools: &Value) -> u32 {
    estimate_prompt_tokens_at(messages, system, tools, CHARS_PER_TOKEN as f64)
}

fn estimate_prompt_tokens_at(
    messages: &[Message],
    system: &str,
    tools: &Value,
    chars_per_token: f64,
) -> u32 {
    let overhead = ((system.len() + tools_bytes(tools)) as f64 / chars_per_token).round() as u32;
    estimate_message_tokens_at(messages, chars_per_token).saturating_add(overhead)
}

/// What a sent prompt contributes to a ratio observation: its text bytes and
/// its image count. Reasoning stays out of the bytes, because templates that
/// drop it before counting would push the learned ratio high.
pub fn prompt_observation(messages: &[Message], system: &str, tools: &Value) -> (usize, u32) {
    let (content, reasoning, images) = content_stats(messages);
    (
        system.len() + tools_bytes(tools) + content.saturating_sub(reasoning),
        images,
    )
}

/// Content bytes, the reasoning bytes inside them, and the image count.
/// `Thinking` is tracked apart so the observation can leave it out. The
/// redacted and encrypted blobs count for neither, because a provider that
/// never replays them would size the prompt above what is sent.
fn content_stats(messages: &[Message]) -> (usize, usize, u32) {
    messages.iter().flat_map(|m| m.content.iter()).fold(
        (0usize, 0usize, 0u32),
        |(bytes, reasoning, images), block| match block {
            ContentBlock::Text { text } => (bytes + text.len(), reasoning, images),
            ContentBlock::ToolResult { content, .. } => (bytes + content.len(), reasoning, images),
            ContentBlock::ToolUse { input, .. } => (bytes + json_len(input), reasoning, images),
            ContentBlock::Thinking { thinking, .. } => {
                (bytes + thinking.len(), reasoning + thinking.len(), images)
            }
            ContentBlock::Image { .. } => (bytes, reasoning, images + 1),
            // Which provider replays a blob depends on the model and the
            // replay policy, so counting it would size the prompt above
            // what is sent. It counts nothing, like an unknown block.
            ContentBlock::RedactedThinking { .. }
            | ContentBlock::EncryptedReasoning { .. }
            | ContentBlock::Unknown(_) => (bytes, reasoning, images),
        },
    )
}

fn tools_bytes(tools: &Value) -> usize {
    match tools.as_array() {
        Some(arr) => arr
            .iter()
            .filter(|t| !is_deferred_tool(t))
            .map(json_len)
            .sum(),
        None => json_len(tools),
    }
}

/// Serialized length without building the string, since this runs over the
/// whole transcript and the tool catalog before every request.
fn json_len(value: &Value) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => counter.0,
        Err(_) => 0,
    }
}

/// The running prompt size of one session: the provider's own count for the
/// last prompt it was sent, plus a byte estimate of everything appended since.
///
/// The two are held apart because only one of them can be wrong, and every
/// response shrinks the guessed part back to nothing.
///
/// The guessed part is sized by a bytes-per-token ratio the gauge learns from
/// each measurement, bounded near the built-in constant, so text that has
/// never been sent is estimated as well as the session can know it.
///
/// Lives as long as the transcript, which is longer than one agent run. A gauge
/// rebuilt per user turn throws away every measurement the session ever made
/// and is back to guessing.
#[derive(Debug, Clone, Default)]
pub struct ContextGauge {
    measured: u32,
    /// Byte estimate of the messages appended since that count.
    appended: u32,
    /// Bytes per token learned from the measurements of this session, used
    /// for the `appended` estimate in place of the built-in constant. None
    /// until the first measurement.
    chars_per_token: Option<f64>,
    /// The `usable` budget an `agent.compact.before` defer was spent under, or
    /// `None` when no defer is pending. A landing compaction, or any other
    /// reset, renews it.
    deferred_under: Option<u32>,
}

impl ContextGauge {
    /// A session read back from disk was measured before it was stored, so it
    /// starts from that count rather than from an estimate of its transcript.
    pub fn restored(measured: u32) -> Self {
        Self {
            measured,
            appended: 0,
            chars_per_token: None,
            deferred_under: None,
        }
    }

    pub fn size(&self) -> u32 {
        self.measured.saturating_add(self.appended)
    }

    /// The ratio estimates use: the learned one, or the built-in constant
    /// until a measurement teaches one.
    fn ratio(&self) -> f64 {
        self.chars_per_token.unwrap_or(CHARS_PER_TOKEN as f64)
    }

    /// Ground truth for a prompt that was just sent, from a response or from a
    /// rejection that quoted its own count. It covers every message that
    /// request carried, so it replaces the total instead of adding to it.
    ///
    /// `text_bytes` and `images` describe the request (see
    /// [`prompt_observation`]). The provider charges images per tile, so
    /// their share comes off the measurement before the ratio divides, and
    /// what is left too small to teach anything teaches nothing. The ratio
    /// itself is clamped near the built-in constant and takes each
    /// measurement as it comes. The observation covers the whole prompt, so
    /// one response does not move it far on its own, and a model switch or a
    /// compaction is corrected by the very next response.
    ///
    /// A zero measurement means the provider reported no usage (Z.AI streams
    /// without it), not an empty prompt, so it overwrites nothing.
    pub fn record(&mut self, measured: u32, text_bytes: usize, images: u32) {
        if measured == 0 {
            return;
        }
        let text_tokens = measured.saturating_sub(images * TOKENS_PER_IMAGE);
        if text_bytes > 0 && text_tokens >= MIN_TEXT_TOKENS {
            let observed = text_bytes as f64 / text_tokens as f64;
            self.chars_per_token = Some(observed.clamp(MIN_CHARS_PER_TOKEN, MAX_CHARS_PER_TOKEN));
        }
        self.measured = measured;
        self.appended = 0;
    }

    /// Messages appended since the last measurement, estimated until the next
    /// response measures them along with the rest.
    pub fn append(&mut self, messages: &[Message]) {
        self.appended = self
            .appended
            .saturating_add(estimate_message_tokens_at(messages, self.ratio()));
    }

    /// Starts over from a transcript nobody has sent yet, as compaction leaves
    /// behind. Whatever was measured describes messages that no longer exist.
    ///
    /// Takes the whole prompt and not just the transcript, because the system
    /// prompt and the tool schemas stay in every request compaction did not
    /// touch. Sized from the messages alone, a freshly compacted session reads
    /// as having a five figure baseline of room it does not have, and spends it
    /// on a provider overflow instead of the next scheduled compaction.
    ///
    /// The learned ratio survives: compaction changes the content, not the
    /// tokenizer, and a bounded ratio is still a better guess than the
    /// constant.
    pub fn reset(&mut self, messages: &[Message], system: &str, tools: &Value) {
        let ratio = self.ratio();
        self.measured = 0;
        self.appended = estimate_prompt_tokens_at(messages, system, tools, ratio);
        self.deferred_under = None;
    }

    /// Whether a deferral of compaction is already owed to this transcript.
    pub fn defer_used(&self) -> bool {
        self.deferred_under.is_some()
    }

    /// Spends the one deferral a transcript may buy between two compactions,
    /// recording the `usable` budget it was spent under.
    pub fn mark_deferred(&mut self, usable: u32) {
        self.deferred_under = Some(usable);
    }

    /// Whether a deferred compaction is still owed at this `usable` budget.
    /// A defer is honored only while the budget is no larger than the one it
    /// was spent under. A bigger window already has the room the defer protected.
    pub fn defer_owed(&self, usable: u32) -> bool {
        self.deferred_under.is_some_and(|under| usable <= under)
    }

    /// A resumed session can already fill the window, and the gauge only learns
    /// the real size from a response, so without this its first request goes
    /// out unguarded.
    pub fn seed_if_empty(&mut self, messages: &[Message], system: &str, tools: &Value) {
        if self.size() == 0 {
            self.reset(messages, system, tools);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::types::{ImageMediaType, ImageSource, Role};

    const MEASURED: u32 = 10_000;
    const TEXT_BYTES: usize = 4_000;
    const TEXT_TOKENS: u32 = (TEXT_BYTES / CHARS_PER_TOKEN) as u32;
    const DEFER_USABLE: u32 = 50_000;

    fn text_message(len: usize) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "x".repeat(len),
            }]
            .into(),
            ..Default::default()
        }
    }

    fn image_message() -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::image(ImageSource::new(
                ImageMediaType::Png,
                "".into(),
            ))]
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_measurement_replaces_the_estimate_and_later_appends_stack_on_it() {
        let mut gauge = ContextGauge::default();
        gauge.append(&[text_message(TEXT_BYTES)]);
        assert_eq!(gauge.size(), TEXT_TOKENS);

        // A prompt of MEASURED * CHARS_PER_TOKEN bytes keeps the learned
        // ratio at the constant, so the appends below stay comparable.
        gauge.record(MEASURED, MEASURED as usize * CHARS_PER_TOKEN, 0);
        assert_eq!(
            gauge.size(),
            MEASURED,
            "the estimate the measurement covers is not counted twice"
        );

        gauge.record(0, TEXT_BYTES, 0);
        assert_eq!(
            gauge.size(),
            MEASURED,
            "a provider that reports no usage overwrites nothing"
        );

        gauge.append(&[text_message(TEXT_BYTES)]);
        assert_eq!(gauge.size(), MEASURED + TEXT_TOKENS);
    }

    /// The transcript compaction summarized away is gone, so the measurement
    /// describing it cannot keep sizing the session.
    #[test]
    fn a_reset_drops_the_measurement_with_the_transcript() {
        let mut gauge = ContextGauge::restored(MEASURED);
        gauge.reset(&[text_message(TEXT_BYTES)], "", &json!([]));
        assert_eq!(gauge.size(), TEXT_TOKENS);
    }

    /// The one deferred compaction is a promise about the next ask, and a
    /// reset is exactly the point where the transcript it described changes.
    #[test]
    fn a_deferral_is_spent_once_and_renewed_by_reset() {
        let mut gauge = ContextGauge::restored(MEASURED);
        gauge.mark_deferred(DEFER_USABLE);
        gauge.reset(&[], "", &json!([]));
        assert!(!gauge.defer_used(), "the next crossing may defer again");
    }

    /// A defer is honored only while the budget it was spent under holds. Once
    /// the window grows past it, the session has the room the defer protected.
    #[test]
    fn a_defer_is_owed_only_until_the_window_grows() {
        let mut gauge = ContextGauge::restored(MEASURED);
        gauge.mark_deferred(DEFER_USABLE);
        assert!(
            gauge.defer_owed(DEFER_USABLE),
            "the same budget still owes it"
        );
        assert!(
            gauge.defer_owed(DEFER_USABLE - 1),
            "a smaller budget still owes it"
        );
        assert!(
            !gauge.defer_owed(DEFER_USABLE + 1),
            "a bigger window retires the defer"
        );
    }

    /// Compaction shrinks the transcript and nothing else, so a gauge that
    /// forgets the baseline here under-reports by the whole tool catalog and
    /// lets the session sail past the threshold that would have compacted it.
    #[test]
    fn a_reset_keeps_the_system_prompt_and_tool_schemas_in_the_size() {
        let messages = [text_message(TEXT_BYTES)];
        let tools = json!([{"name": "read", "input_schema": {"path": "string"}}]);

        let mut bare = ContextGauge::default();
        bare.reset(&messages, "", &json!([]));

        let mut with_baseline = ContextGauge::default();
        with_baseline.reset(&messages, &"s".repeat(TEXT_BYTES), &tools);

        assert_eq!(bare.size(), TEXT_TOKENS);
        assert_eq!(
            with_baseline.size(),
            estimate_prompt_tokens(&messages, &"s".repeat(TEXT_BYTES), &tools)
        );
        assert!(
            with_baseline.size() > bare.size() + TEXT_TOKENS,
            "the reset size is blind to the system prompt and the tool schemas"
        );
    }

    /// Two entry points onto one size: if they ever disagree, whichever one a
    /// call site happens to use decides when the session overflows.
    #[test]
    fn reset_and_seeding_size_the_same_prompt_alike() {
        let messages = [text_message(TEXT_BYTES)];
        let system = "s".repeat(TEXT_BYTES);
        let tools = json!([{"name": "read"}]);

        let mut reset = ContextGauge::restored(MEASURED);
        reset.reset(&messages, &system, &tools);
        let mut seeded = ContextGauge::default();
        seeded.seed_if_empty(&messages, &system, &tools);

        assert_eq!(reset.size(), seeded.size());
    }

    #[test]
    fn seeding_only_fills_an_empty_gauge() {
        let messages = [text_message(TEXT_BYTES)];
        let mut gauge = ContextGauge::default();
        gauge.seed_if_empty(&messages, "", &json!([]));
        assert_eq!(gauge.size(), TEXT_TOKENS);

        gauge.seed_if_empty(&[text_message(TEXT_BYTES * 10)], "", &json!([]));
        assert_eq!(gauge.size(), TEXT_TOKENS, "a seeded gauge is not reseeded");
    }

    #[test]
    fn the_prompt_estimate_covers_the_system_prompt_and_the_tool_schemas() {
        let messages = [text_message(TEXT_BYTES)];
        let system = "s".repeat(TEXT_BYTES);
        assert!(
            estimate_prompt_tokens(&messages, &system, &json!([{"name": "read"}]))
                > estimate_message_tokens(&messages) + TEXT_TOKENS
        );
    }

    #[test]
    fn deferred_tool_schemas_are_not_counted_in_the_prompt_estimate() {
        let messages = [text_message(TEXT_BYTES)];
        let schema = json!({"description": "d".repeat(TEXT_BYTES)});
        let eager = json!([{"name": "srv__big", "input_schema": schema}]);
        let mut deferred = eager.clone();
        deferred[0][crate::types::DEFER_LOADING_KEY] = json!(true);

        let without = estimate_prompt_tokens(&messages, "", &json!([]));
        assert_eq!(estimate_prompt_tokens(&messages, "", &deferred), without);
        assert!(estimate_prompt_tokens(&messages, "", &eager) > without);
    }

    #[test]
    fn images_are_charged_even_though_their_bytes_are_not() {
        let with_image = [image_message()];
        let empty_text = [text_message(0)];
        assert_eq!(
            estimate_message_tokens(&with_image) - estimate_message_tokens(&empty_text),
            TOKENS_PER_IMAGE
        );
    }

    /// The measurement teaches the ratio, and the next append is sized by it
    /// instead of the built-in constant.
    #[test]
    fn a_learned_ratio_sizes_the_next_append() {
        let mut gauge = ContextGauge::default();
        // 16_000 bytes measured as 2_000 tokens: the widest ratio the clamp
        // allows, so one measurement is enough to see it take effect.
        gauge.record(2_000, 16_000, 0);
        assert_eq!(gauge.size(), 2_000);

        gauge.append(&[text_message(5_000)]);
        assert_eq!(gauge.size(), 2_000 + 625, "5_000 bytes at 8 per token");
    }

    /// The ratio takes each measurement as it comes: the next observation
    /// replaces it, so a model switch or a compaction is corrected by one
    /// response instead of several.
    #[test]
    fn one_measurement_replaces_the_ratio() {
        let mut gauge = ContextGauge::default();
        gauge.record(2_000, 16_000, 0);
        // The clamp's top left the ratio at 8. The second observes 4 bytes
        // per token and replaces it outright.
        gauge.record(4_000, 16_000, 0);

        gauge.append(&[text_message(5_000)]);
        // 5_000 bytes at 4 per token rounds to 1250.
        assert_eq!(gauge.size(), 4_000 + 1250);
    }

    /// A measurement absurd enough to ask for a ratio outside the clamp
    /// cannot put it there, on either side.
    #[test]
    fn the_ratio_stays_clamped_after_an_absurd_measurement() {
        let mut slow = ContextGauge::default();
        slow.record(1_000_000, 8_000, 0);
        slow.append(&[text_message(5_000)]);
        assert_eq!(slow.size(), 1_000_000 + 2_500, "clamped to 2 per token");

        let mut fast = ContextGauge::default();
        fast.record(2_000, 80_000, 0);
        fast.append(&[text_message(5_000)]);
        assert_eq!(fast.size(), 2_000 + 625, "clamped to 8 per token");
    }

    /// What a provider counted is a floor: the ratio learned from it cannot
    /// take the size below that count.
    #[test]
    fn the_size_never_falls_below_the_measurement() {
        let mut gauge = ContextGauge::default();
        // An absurd measurement clamps the ratio to its narrowest, the
        // smallest the estimates may ever be.
        gauge.record(MEASURED, 1, 0);
        gauge.append(&[text_message(TEXT_BYTES)]);
        assert!(gauge.size() >= MEASURED);
    }

    /// The ratio sizes text only. An image is charged its flat count
    /// whatever the ratio, since its token count tracks the tiles.
    #[test]
    fn images_keep_their_flat_charge_under_a_learned_ratio() {
        let mut gauge = ContextGauge::default();
        gauge.record(2_000, 16_000, 0);
        gauge.append(&[image_message()]);
        assert_eq!(gauge.size(), 2_000 + TOKENS_PER_IMAGE);
    }

    /// The provider charges images per tile, not per byte, so their share
    /// comes off the measurement before the ratio divides. The raw quotient
    /// here is 2.5, which would drag the ratio toward the narrow clamp, the
    /// charge removed it leaves the true 4.
    #[test]
    fn the_image_charge_comes_off_before_the_ratio_divides() {
        let mut gauge = ContextGauge::default();
        gauge.record(16_000, 40_000, 4);
        gauge.append(&[text_message(TEXT_BYTES)]);
        assert_eq!(gauge.size(), 16_000 + TEXT_TOKENS);
    }

    /// A measurement that leaves too little text after the image charge
    /// teaches nothing, the constant keeps sizing the appends.
    #[test]
    fn a_measurement_that_leaves_too_little_text_teaches_nothing() {
        let mut gauge = ContextGauge::default();
        // The charge leaves 500 text tokens, too few to teach a ratio.
        gauge.record(3_500, 40_000, 2);
        gauge.append(&[text_message(TEXT_BYTES)]);
        assert_eq!(
            gauge.size(),
            3_500 + TEXT_TOKENS,
            "the constant still sizes it"
        );
    }

    /// The observation carries the text bytes and the image count, and
    /// nothing else. Reasoning stays out of the bytes, so the text bytes do
    /// not move with the thinking count, and every image lands in the
    /// count. Dropping either the reasoning subtraction or the image count
    /// fails here.
    #[test_case(0, 0 ; "no_reasoning_no_images")]
    #[test_case(1, 0 ; "reasoning_stays_out")]
    #[test_case(0, 1 ; "images_counted")]
    #[test_case(2, 1 ; "reasoning_and_image")]
    fn the_observation_carries_text_bytes_and_an_image_count(thinking: usize, images: usize) {
        const THINKING_BYTES: usize = 700;
        let system = "s".repeat(TEXT_BYTES);
        let tools = json!([]);
        let mut content = vec![ContentBlock::Text {
            text: "x".repeat(TEXT_BYTES),
        }];
        for _ in 0..thinking {
            content.push(ContentBlock::Thinking {
                thinking: "y".repeat(THINKING_BYTES),
                signature: None,
                reasoning_id: None,
                progress_update: false,
            });
        }
        for _ in 0..images {
            content.push(ContentBlock::image(ImageSource::new(
                ImageMediaType::Png,
                "".into(),
            )));
        }
        let messages = [Message {
            role: Role::Assistant,
            content: content.into(),
            ..Default::default()
        }];

        let (text_bytes, image_count) = prompt_observation(&messages, &system, &tools);

        // The reasoning bytes never enter, so the text bytes do not move
        // with the thinking count.
        assert_eq!(text_bytes, system.len() + TEXT_BYTES);
        assert_eq!(image_count, images as u32);
    }

    /// The blobs count for neither the estimate nor the observation, because
    /// a provider that never replays them would size the prompt above what
    /// is sent and cut the output budget.
    #[test]
    fn reasoning_blobs_count_nothing() {
        const BLOB: usize = 900;
        let messages = [Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::RedactedThinking {
                    data: "d".repeat(BLOB),
                },
                ContentBlock::EncryptedReasoning {
                    reasoning_id: None,
                    model: None,
                    data: "d".repeat(BLOB),
                },
            ]
            .into(),
            ..Default::default()
        }];
        let (text_bytes, _) = prompt_observation(&messages, "", &json!([]));
        assert_eq!(text_bytes, 0);
        assert_eq!(estimate_message_tokens(&messages), 0);
    }
}
