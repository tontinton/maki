//! Message and content types for provider communication.
//! `Message.display_text`: `Some("")` marks a message as synthetic (sent to the API but hidden
//! from the UI). `user_text()` returns `None` for these, so system-injected messages
//! (cancel markers, compaction prompts) stay invisible without a separate type.
//! `Message.kind` answers a different question. Synthetic text is ours and
//! trusted, it is just not worth showing. An observation comes from outside,
//! belongs in model context, and must never be mistaken for the user talking.

use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use jiff::Timestamp;
use maki_config::ThinkingDisplay;
use maki_storage::frame::FactsUpdate;
use maki_storage::intern;
pub use maki_storage::sessions::Effort;
use maki_storage::sessions::{
    MIN_THINKING_BUDGET, StoredThinking, THINKING_ADAPTIVE, THINKING_DEFAULT, TitleSource,
};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};
use strum::{Display, IntoStaticStr, VariantNames};
use tracing::{debug, warn};

use crate::TokenUsage;
use crate::image::{Fix, IMAGE_EVICTION_STEP, MAX_IMAGES, fix_for_wire};
use crate::model::Model;

const LOCAL_BUDGET_FIELD: &str = "thinking_budget_tokens";
const BLOCK_TYPE_KEY: &str = "type";
/// Every `type` the derived impl parses. Taken from the enum so a new variant
/// is never missing, minus `Unknown`, which is never parsed and so stays last.
const KNOWN_BLOCK_TYPES: &[&str] = match ContentBlock::VARIANTS.split_last() {
    Some((_unknown, known)) => known,
    None => &[],
};
pub const UNTYPED_BLOCK: &str = "a content block must be an object with a string `type`";
pub const CONTEXT_UPDATE_WITHOUT_FACTS: &str = "a context_update message must carry its facts";
/// Facts are only ever written beside a context update, so anywhere else
/// they are a fabricated or corrupted message, not something to drop.
pub const FACTS_WITHOUT_CONTEXT_UPDATE: &str = "only a context_update message carries facts";
pub const UNKNOWN_IMAGE_MEDIA_TYPE: &str = "unknown image media type";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageMediaType {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageMediaType {
    pub const ALL: [Self; 4] = [Self::Png, Self::Jpeg, Self::Gif, Self::Webp];

    /// Single source of truth for media-type strings: serde, data URLs,
    /// wire formats, and the Lua bridge all go through here.
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    pub fn from_mime(mime: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.mime() == mime)
    }
}

impl Serialize for ImageMediaType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.mime())
    }
}

impl<'de> Deserialize<'de> for ImageMediaType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_mime(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("{UNKNOWN_IMAGE_MEDIA_TYPE} '{s}'")))
    }
}

#[derive(Clone)]
pub struct ImageSource {
    pub media_type: ImageMediaType,
    pub data: Arc<str>,
    /// What [`adapt_images_for_model`] has to do with `data` before a provider
    /// will take it, decided at most once. It describes the payload, so it
    /// rides with it: every clone shares one verdict, and it dies with the
    /// pixels instead of outliving them in a side table.
    pub(crate) verdict: Arc<OnceLock<Fix>>,
    /// What the server of each model said about a request carrying this
    /// image. Like the verdict it is shared by every clone and never saved.
    /// It is kept per model because an answer tells us as much about the
    /// server as about the pixels, so other models still get an image one of
    /// them refused, and the next run that loads the session asks again.
    answers: Arc<Mutex<Vec<ServerAnswer>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Accepted,
    Refused,
}

/// Holds [`Model::spec`] in parts, so checking every image of every request
/// allocates nothing.
struct ServerAnswer {
    provider: Arc<str>,
    model: String,
    answer: Answer,
}

impl ServerAnswer {
    fn is_from(&self, model: &Model) -> bool {
        self.provider == model.provider && self.model == model.id
    }
}

/// The payload is the largest string a session holds, and a verdict can carry
/// a second one, so neither belongs in a log line.
impl fmt::Debug for ImageSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageSource")
            .field("media_type", &self.media_type)
            .field("base64_len", &self.data.len())
            .finish()
    }
}

impl<'de> Deserialize<'de> for ImageSource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Borrowed so a block read from its buffered `Value` copies the
        // payload once, into the final `Arc`. A reader that cannot lend
        // strings hands over an owned one instead.
        #[derive(Deserialize)]
        struct Wire<'a> {
            media_type: ImageMediaType,
            #[serde(borrow)]
            data: Cow<'a, str>,
        }
        let wire = Wire::deserialize(deserializer)?;
        // Base64 image payloads are the largest strings a session holds, and a
        // load decodes each one once per record that carries it.
        Ok(Self::new(wire.media_type, intern::shared_str(&wire.data)))
    }
}

impl Serialize for ImageSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("ImageSource", 3)?;
        state.serialize_field("type", "base64")?;
        state.serialize_field("media_type", &self.media_type)?;
        state.serialize_field("data", &self.data)?;
        state.end()
    }
}

/// The verdict is derived from the payload, so two sources with the same
/// pixels are the same source.
impl PartialEq for ImageSource {
    fn eq(&self, other: &Self) -> bool {
        self.media_type == other.media_type && self.data == other.data
    }
}

impl ImageSource {
    pub fn new(media_type: ImageMediaType, data: Arc<str>) -> Self {
        Self {
            media_type,
            data,
            verdict: Arc::default(),
            answers: Arc::default(),
        }
    }

    pub fn to_data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type.mime(), self.data)
    }

    fn answers(&self) -> MutexGuard<'_, Vec<ServerAnswer>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answer_from(&self, model: &Model) -> Option<Answer> {
        self.answers()
            .iter()
            .find(|answer| answer.is_from(model))
            .map(|answer| answer.answer)
    }

    /// Only the first answer of `model` counts, so an image it once took is
    /// never blamed for a later refusal. False when it had answered already.
    fn record(&self, model: &Model, answer: Answer) -> bool {
        let mut answers = self.answers();
        if answers.iter().any(|known| known.is_from(model)) {
            return false;
        }
        answers.push(ServerAnswer {
            provider: Arc::clone(&model.provider),
            model: model.id.clone(),
            answer,
        });
        true
    }

    /// False when `model` had not refused it.
    fn forgive(&self, model: &Model) -> bool {
        let mut answers = self.answers();
        let before = answers.len();
        answers.retain(|known| !(known.is_from(model) && known.answer == Answer::Refused));
        answers.len() != before
    }
}

pub const IMAGE_OMITTED_NOTE: &str =
    "[image omitted: the current model does not support image input]";
/// A broken payload has to leave the request, or every turn after it fails.
pub const IMAGE_UNUSABLE_NOTE: &str = "[image omitted: the image could not be decoded]";
/// Past [`MAX_IMAGES`] the request itself is refused, so the oldest pixels
/// make way rather than taking the whole session down.
pub const IMAGE_EVICTED_NOTE: &str = "[image omitted: too many images in this conversation]";
/// See [`refuse_sent_images`].
const IMAGE_REFUSED_NOTE: &str = "[image omitted: the server refused a request carrying it]";
/// Stands in for the text of a message that carries only images, both in model
/// context and in the transcript. One const so the two can never drift apart.
pub const IMAGE_PLACEHOLDER: &str = "[image]";
/// See [`Message::empty_marker`].
pub const EMPTY_RESPONSE_MARKER: &str = "(empty)";
/// Strict backends (Cohere behind OpenRouter) reject a tool result that carries
/// no output text, so an empty one goes on the wire as the marker instead.
pub fn non_empty_tool_result(content: &str) -> &str {
    if content.trim().is_empty() {
        EMPTY_RESPONSE_MARKER
    } else {
        content
    }
}
/// Marks a definition the API keeps out of the model's context until a
/// `tool_reference` loads it (see [`crate::Model::supports_deferred_tools`]).
pub const DEFER_LOADING_KEY: &str = "defer_loading";

pub fn is_deferred_tool(tool: &Value) -> bool {
    tool[DEFER_LOADING_KEY].as_bool() == Some(true)
}

/// One image of a request, at `(message, block)`.
struct PlannedImage {
    message: usize,
    block: usize,
    source: ImageSource,
    /// The note sent in its place when the model must not see it at all.
    withheld: Option<&'static str>,
}

/// Every image in `messages`, newest first, because old screenshots are the
/// ones a long session can spare when the request runs out of room. Both
/// [`adapt_images_for_model`] and [`sent_images`] ask this one place, so we
/// only ever judge images that really went out. The images are owned
/// because a borrow of `messages` held across an await stops callers from
/// proving their futures are `Send`.
fn plan_images(model: &Model, messages: &[Message]) -> Vec<PlannedImage> {
    let images: Vec<(usize, usize, &ImageSource)> = messages
        .iter()
        .enumerate()
        .rev()
        .flat_map(|(m, message)| {
            message
                .content
                .iter()
                .enumerate()
                .rev()
                .filter_map(move |(b, block)| match block {
                    ContentBlock::Image { source } => Some((m, b, source)),
                    _ => None,
                })
        })
        .collect();
    let vision = model.supports_vision();
    let kept = images_kept(images.len());
    images
        .into_iter()
        .enumerate()
        .map(|(newest_first, (message, block, source))| PlannedImage {
            message,
            block,
            source: source.clone(),
            withheld: if !vision {
                Some(IMAGE_OMITTED_NOTE)
            } else if newest_first >= kept {
                Some(IMAGE_EVICTED_NOTE)
            } else if source.answer_from(model) == Some(Answer::Refused) {
                Some(IMAGE_REFUSED_NOTE)
            } else {
                None
            },
        })
        .collect()
}

/// The images a request to `model` really carried: not withheld, and not
/// swapped for a note because they would not decode.
fn sent_images(model: &Model, messages: &[Message]) -> impl Iterator<Item = PlannedImage> {
    plan_images(model, messages).into_iter().filter(|image| {
        image.withheld.is_none() && !matches!(image.source.verdict.get(), Some(Fix::Drop))
    })
}

/// Called after the server of `model` took a request, so a later refusal
/// never blames these images.
pub fn accept_sent_images(model: &Model, messages: &[Message]) {
    for image in sent_images(model, messages) {
        image.source.record(model, Answer::Accepted);
    }
}

/// Called when the server of `model` refused a request. We guess an image it
/// never took was the reason, so [`adapt_images_for_model`] leaves it out of
/// every later request to that model while history keeps the pixels. An
/// image it took before is never blamed.
///
/// The images since the last reply go first, because a fresh paste is the
/// usual reason, and blaming only it keeps the cached prefix. When none of
/// those is left, the older ones this model never took are next. They come
/// from a resumed session (answers are never saved) or from a switch away
/// from a model that could not see them. Returns how many were blamed.
pub fn refuse_sent_images(model: &Model, messages: &[Message]) -> usize {
    let last_reply = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant);
    let blame = |older_too: bool| {
        sent_images(model, messages)
            .filter(|image| older_too || last_reply.is_none_or(|reply| image.message > reply))
            .filter(|image| image.source.record(model, Answer::Refused))
            .count()
    };
    match blame(false) {
        0 => blame(true),
        blamed => blamed,
    }
}

/// Takes back the blame `model` put on these images. A request without them
/// was refused too, so they were innocent, and the user should not lose them
/// over a wrong guess. Returns how many came back.
pub fn forgive_refused_images(model: &Model, messages: &[Message]) -> usize {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, ContentBlock::Image { source } if source.forgive(model)))
        .count()
}

/// The last stop before the wire for every image in a request, whatever put
/// it there. For models without vision, image blocks become a text note
/// instead of a block the API would reject, and history keeps the pixels, so
/// switching back to a vision-capable model restores them. The same goes for
/// images the model's server refused (see [`refuse_sent_images`]). For the
/// rest, oversized payloads are rewritten to fit provider limits, because one
/// image a provider refuses would otherwise fail every later request in the
/// session too.
pub async fn adapt_images_for_model<'a>(
    model: &Model,
    messages: &'a [Message],
) -> Cow<'a, [Message]> {
    let note = |text: &str| ContentBlock::Text { text: text.into() };
    let mut edits: Vec<(usize, usize, ContentBlock)> = Vec::new();
    for image in plan_images(model, messages) {
        // Decoding is the slow part, so a withheld image skips it, and a long
        // session pays nothing for the old screenshots past the cap.
        let edit = match image.withheld {
            Some(withheld) => note(withheld),
            None => match fix_for_wire(&image.source).await {
                Fix::Keep => continue,
                Fix::Replace(source) => ContentBlock::Image { source },
                Fix::Drop => note(IMAGE_UNUSABLE_NOTE),
            },
        };
        edits.push((image.message, image.block, edit));
    }
    if edits.is_empty() {
        return Cow::Borrowed(messages);
    }
    // A settled image hands its cached verdict back, so once anything here
    // needed repairing `edits` is non-empty on every later turn too. The owned
    // slice a provider takes has to carry every message, so the untouched ones
    // are still cloned, but only a message an edit lands on is rebuilt, and it
    // is rebuilt out of the blocks it keeps rather than cloned whole and then
    // written over. History keeps the originals on purpose: see above.
    // The walk above ran newest-first, so reversing the edits lines them up
    // with a single forward pass.
    let mut edits = edits.into_iter().rev().peekable();
    let mut adapted = Vec::with_capacity(messages.len());
    for (m, message) in messages.iter().enumerate() {
        if edits.peek().is_none_or(|&(edited, ..)| edited != m) {
            adapted.push(message.clone());
            continue;
        }
        let mut content = Vec::with_capacity(message.content.len());
        for (b, block) in message.content.iter().enumerate() {
            match edits.next_if(|&(edited, at, _)| (edited, at) == (m, b)) {
                Some((.., replacement)) => content.push(replacement),
                None => content.push(block.clone()),
            }
        }
        adapted.push(message.with_content(content));
    }
    Cow::Owned(adapted)
}

/// How many of the newest `total` images a request keeps. Past the cap a
/// whole [`IMAGE_EVICTION_STEP`] of the oldest goes at once, and new images
/// fill the gap one by one. It depends on the count alone, never on which
/// images decode, so which ones are evicted only moves once per step. An
/// unreadable image therefore holds its slot until it ages out.
fn images_kept(total: usize) -> usize {
    let over = total.saturating_sub(MAX_IMAGES);
    total - over.div_ceil(IMAGE_EVICTION_STEP) * IMAGE_EVICTION_STEP
}

/// A new variant is not skew-safe: an older build drops the whole record, so
/// it needs a `LOG_FORMAT_VERSION` bump.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Assistant,
}

impl Role {
    fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }
}

/// Part of the frozen session surface (disk, exports, Lua), so it only grows:
///
/// - Fields and variants are only added, fields always with a default.
///   Neither needs a log format bump.
/// - An older build keeps a variant it does not know as [`Self::Unknown`],
///   but drops a field it does not know on its next rewrite. So data an older
///   build must not lose goes in a new variant, never in a new field. A field
///   is for something whose loss falls back to a default (`loaded_tools`, a
///   flag).
/// - A known block holding a value an older build cannot read (a new media
///   type, a new image source) is kept whole as [`Self::Unknown`] too, so
///   loading never fails on a block. Strict readers ask [`Self::strict_error`].
/// - A new variant may sit beside `ToolUse`/`ToolResult` but never replace
///   them. An older build treats it as inert, so a call answered only by a
///   new variant would be left unanswered there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames, IntoStaticStr)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// The provider's id for the reasoning item, replayed by the responses
        /// codec. Kept apart from `signature`, which every codec reads as its
        /// own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_id: Option<String>,
        /// A note to the user between tool calls rather than reasoning, so it
        /// renders as assistant text. The wire still sends it back as thinking.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        progress_update: bool,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
        /// Set when the provider could not decode the call's JSON arguments.
        /// Dispatch reads it before the call reaches history, and providers
        /// reject it as an unknown wire field, so it never leaves memory.
        #[serde(skip)]
        input_error: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        /// Wire names of deferred tools this result loaded. A provider with
        /// API-side deferral replays them as `tool_reference` blocks, so the
        /// definitions expand here instead of rewriting the cached tools
        /// prefix; everyone else ignores them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        loaded_tools: Vec<String>,
    },
    Image {
        source: ImageSource,
    },
    /// A block this build cannot read, most likely written by a newer one.
    /// Kept as raw JSON and written back unchanged, never sent to a provider.
    /// Must stay the last variant (see [`KNOWN_BLOCK_TYPES`]).
    #[serde(skip)]
    Unknown(Value),
}

fn block_type(raw: &Value) -> Option<&str> {
    raw.get(BLOCK_TYPE_KEY)?.as_str()
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Value::deserialize(deserializer)?;
        match block_type(&raw) {
            None => warn!("keeping a content block without a string type as unknown"),
            Some(known) if KNOWN_BLOCK_TYPES.contains(&known) => match Self::deserialize(&raw) {
                Ok(block) => return Ok(block),
                // Expected under version skew and nothing the user can fix,
                // and loads are frequent. A strict import reports it loudly.
                Err(error) => debug!(
                    block_type = known,
                    %error,
                    "keeping a content block this build cannot read as unknown"
                ),
            },
            Some(newer) => debug!(
                block_type = newer,
                "keeping a content block of a type this build does not know"
            ),
        }
        Ok(Self::Unknown(raw))
    }
}

impl Serialize for ContentBlock {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown(raw) => raw.serialize(serializer),
            known => Self::serialize(known, serializer),
        }
    }
}

impl ContentBlock {
    pub fn is_thinking(&self) -> bool {
        matches!(self, Self::Thinking { .. } | Self::RedactedThinking { .. })
    }

    /// Why a strict reader (transcript import) must refuse this block, or
    /// `None` if it may keep it. An [`Self::Unknown`] of a type this build
    /// does not know is a newer build's block and passes. One without a
    /// string `type` gets [`UNTYPED_BLOCK`], and one of a known type gets the
    /// serde error that kept it from parsing.
    pub fn strict_error(&self) -> Option<String> {
        let Self::Unknown(raw) = self else {
            return None;
        };
        match block_type(raw) {
            None => Some(UNTYPED_BLOCK.to_owned()),
            Some(known) if KNOWN_BLOCK_TYPES.contains(&known) => {
                Self::deserialize(raw).err().map(|error| error.to_string())
            }
            Some(_) => None,
        }
    }
}

/// Who a message came from, which `role` cannot say. Providers only
/// accept user and assistant, so anything the host wants to report has to
/// travel as a user message, and without this there is no way to tell it
/// apart from the user actually typing. A prefix in the text would not do:
/// a log line can print one.
///
/// `Deserialize` reads a bare tag, or the nested `{"context_update": facts}`
/// that logs held before [`Message`] went flat. Nothing writes that anymore.
///
/// A new variant is not skew-safe: an older build drops the whole record, so
/// it needs a `LOG_FORMAT_VERSION` bump.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, IntoStaticStr)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum MessageKind {
    /// Someone said this, the user or the model.
    #[default]
    Turn,
    /// The host noticed it and passed it to the model. It stays in session
    /// history for conversation order but is hidden from user-facing views.
    Observation,
    /// Something the system prompt said has changed (date, model, plan
    /// mode...). Editing the prompt would void the cache and every thinking
    /// block bound to it, so we append this instead. Views hide it, since it
    /// mostly repeats what the user just did (`/cd`, a model switch).
    ///
    /// It carries the facts it told, so what the model holds true can be read
    /// off the transcript, even after a resume or a rewind.
    ContextUpdate(Arc<FactsUpdate>),
}

impl MessageKind {
    fn is_turn(&self) -> bool {
        matches!(self, Self::Turn)
    }
}

impl ContentBlock {
    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
            thought_signature: None,
            input_error: None,
        }
    }

    /// A call whose JSON arguments the provider could not decode. `error` is
    /// what the dispatcher reports in the tool result.
    pub fn invalid_tool_use(id: impl Into<String>, name: impl Into<String>, error: String) -> Self {
        Self::ToolUse {
            id: id.into(),
            name: name.into(),
            input: Value::Object(Default::default()),
            thought_signature: None,
            input_error: Some(error),
        }
    }

    pub fn tool_result(
        tool_use_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: content.into(),
            is_error,
            loaded_tools: Vec::new(),
        }
    }
}

/// How a background task ended, as the notice that settled its receipt tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskEnd {
    Finished,
    Failed,
    /// Stopped by the user or `task_stop`. Only the transcript line says so:
    /// the model reads `finished` or `failed`, and the output names the stop.
    Cancelled,
    Lost,
}

/// The receipt a background notice answers and how its task ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSettled {
    pub task: String,
    pub end: TaskEnd,
}

/// What a background notice answers. One enum rather than a field per kind,
/// so a notice can never close a receipt and leave it open at once.
///
/// Stored under its own key per variant (`settles` or `partial`), so a build
/// that predates [`Self::Part`] loads one as a plain notice instead of
/// closing the receipt early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskAnswer {
    /// The work behind the receipt is done, and the receipt closes.
    Settles(TaskSettled),
    /// One piece of the work ended early, like one call of a moved batch.
    /// The receipt stays open for the rest.
    Part(TaskSettled),
}

/// Part of the frozen session surface (disk, exports, Lua), written flat:
/// `{"role", "content", "display_text"?, "kind"?, "facts"?, "receipts"?,
/// "settles"?, "partial"?, "markdown"?, "created_at"?, "compaction"?}`, with
/// `kind` as a bare tag and `facts` beside a `context_update`. Older logs nest it as
/// `{"kind": {"context_update": facts}}`. Those still load, and are not
/// rewritten just for that.
///
/// `created_at` is the wall clock when the message was appended, in epoch
/// milliseconds. It is storage-only: providers build their wire body by hand and
/// never read it. Absent on messages written before the field existed, so it is
/// skipped when unset and a reader must treat a gap as unknown, not as idle.
///
/// It only grows, by the same rules as [`ContentBlock`].
#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
#[serde(try_from = "RawMessage")]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    pub display_text: Option<String>,
    pub kind: MessageKind,
    /// Calls whose results here are background receipts: each moved, and a
    /// later notice [`settles`](Self::settles) it.
    pub receipts: Vec<String>,
    /// Set on a notice that answers a receipt.
    pub answers: Option<TaskAnswer>,
    /// The text is markdown, like a `task` reply. Shell output is not, and
    /// a markdown renderer would eat its `#`, `*` and `-`. Only a background
    /// notice sets it, since a turn already renders by its role.
    pub markdown: bool,
    /// Wall clock (epoch ms) when this message was appended to the transcript.
    /// `None` for messages from before this field existed, and for ones built in
    /// a test or replay that never reached the live append path.
    #[serde(default)]
    pub created_at: Option<u64>,
    /// Set only on the last message a compaction wrote, so the head it wrote
    /// travels with the transcript through truncation, export and fork. A
    /// cut inside that head, or a build that drops the field, reads as no head.
    #[serde(default)]
    pub compaction: Option<CompactionMark>,
}

/// Where a compaction's head ends and who wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionMark {
    /// How many messages that compaction wrote, the marked one last.
    pub len: usize,
    /// The plugin whose `agent.compact` layer wrote it, `None` for maki's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
}

/// [`Message`] as stored, before `kind` and `facts` are paired up.
#[derive(Deserialize)]
struct RawMessage {
    role: Role,
    content: Vec<ContentBlock>,
    #[serde(default)]
    display_text: Option<String>,
    #[serde(default)]
    kind: Option<RawKind>,
    #[serde(default)]
    facts: Option<Arc<FactsUpdate>>,
    #[serde(default)]
    receipts: Vec<String>,
    #[serde(default, deserialize_with = "settles_or_none")]
    settles: Option<TaskSettled>,
    #[serde(default, deserialize_with = "settles_or_none")]
    partial: Option<TaskSettled>,
    #[serde(default)]
    markdown: bool,
    #[serde(default)]
    created_at: Option<u64>,
    #[serde(default)]
    compaction: Option<CompactionMark>,
}

/// A newer build may write a [`TaskEnd`] this one does not know. Only the
/// mark is dropped then, never the message, and the task reads as cancelled.
fn settles_or_none<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TaskSettled>, D::Error> {
    let Some(raw) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(TaskSettled::deserialize(raw)
        .inspect_err(|error| debug!(%error, "dropping a task mark this build cannot read"))
        .ok())
}

/// [`MessageKind`] reads every kind but the flat `context_update` tag, whose
/// facts sit beside it.
#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "a message kind: a tag, or a nested context_update"
)]
enum RawKind {
    Kind(MessageKind),
    ContextUpdateTag(ContextUpdateTag),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ContextUpdateTag {
    ContextUpdate,
}

impl TryFrom<RawMessage> for Message {
    type Error = &'static str;

    fn try_from(raw: RawMessage) -> Result<Self, Self::Error> {
        let kind = match (raw.kind, raw.facts) {
            (Some(RawKind::ContextUpdateTag(_)), Some(facts)) => MessageKind::ContextUpdate(facts),
            (Some(RawKind::ContextUpdateTag(_)), None) => return Err(CONTEXT_UPDATE_WITHOUT_FACTS),
            (_, Some(_)) => return Err(FACTS_WITHOUT_CONTEXT_UPDATE),
            (Some(RawKind::Kind(kind)), None) => kind,
            (None, None) => MessageKind::Turn,
        };
        Ok(Self {
            role: raw.role,
            content: raw.content,
            display_text: raw.display_text,
            kind,
            receipts: raw.receipts,
            answers: raw
                .settles
                .map(TaskAnswer::Settles)
                .or(raw.partial.map(TaskAnswer::Part)),
            markdown: raw.markdown,
            created_at: raw.created_at,
            compaction: raw.compaction,
        })
    }
}

/// By hand rather than `into = "RawMessage"`, which clones the message first,
/// and every rewrite serializes the whole history.
impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let facts = self.facts_update();
        let len = 2
            + usize::from(self.display_text.is_some())
            + usize::from(!self.kind.is_turn())
            + usize::from(facts.is_some())
            + usize::from(!self.receipts.is_empty())
            + usize::from(self.answers.is_some())
            + usize::from(self.markdown)
            + usize::from(self.created_at.is_some())
            + usize::from(self.compaction.is_some());
        let mut state = serializer.serialize_struct("Message", len)?;
        state.serialize_field("role", &self.role)?;
        state.serialize_field("content", &self.content)?;
        if let Some(display_text) = &self.display_text {
            state.serialize_field("display_text", display_text)?;
        }
        if !self.kind.is_turn() {
            state.serialize_field("kind", <&'static str>::from(&self.kind))?;
        }
        if let Some(facts) = facts {
            state.serialize_field("facts", facts)?;
        }
        if !self.receipts.is_empty() {
            state.serialize_field("receipts", &self.receipts)?;
        }
        match &self.answers {
            Some(TaskAnswer::Settles(settled)) => state.serialize_field("settles", settled)?,
            Some(TaskAnswer::Part(settled)) => state.serialize_field("partial", settled)?,
            None => {}
        }
        if self.markdown {
            state.serialize_field("markdown", &true)?;
        }
        if let Some(created_at) = self.created_at {
            state.serialize_field("created_at", &created_at)?;
        }
        if let Some(compaction) = &self.compaction {
            state.serialize_field("compaction", compaction)?;
        }
        state.end()
    }
}

impl Message {
    /// Stands in for an assistant turn with no text, thinking alone or empty,
    /// which providers reject as the trailing message. Never a real response:
    /// readers mining history for model text must skip it.
    pub fn empty_marker() -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: EMPTY_RESPONSE_MARKER.into(),
            }],
            ..Default::default()
        }
    }

    /// Something the host saw, reported to the model without pretending
    /// the user said it.
    pub fn observation(text: String) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text }],
            kind: MessageKind::Observation,
            ..Default::default()
        }
    }

    /// This message with {content} in place of its own, which is never
    /// cloned. Takes every field apart, so a new one cannot be left behind.
    pub fn with_content(&self, content: Vec<ContentBlock>) -> Self {
        let Self {
            role,
            content: _,
            display_text,
            kind,
            receipts,
            answers,
            markdown,
            created_at,
            compaction,
        } = self;
        Self {
            role: role.clone(),
            content,
            display_text: display_text.clone(),
            kind: kind.clone(),
            receipts: receipts.clone(),
            answers: answers.clone(),
            markdown: *markdown,
            created_at: *created_at,
            compaction: compaction.clone(),
        }
    }

    /// The receipt this notice closes.
    pub fn settles(&self) -> Option<&TaskSettled> {
        match &self.answers {
            Some(TaskAnswer::Settles(settled)) => Some(settled),
            _ => None,
        }
    }

    /// The receipt this notice answers, in full or in part.
    pub fn answered(&self) -> Option<&TaskSettled> {
        match self.answers.as_ref()? {
            TaskAnswer::Settles(settled) | TaskAnswer::Part(settled) => Some(settled),
        }
    }

    pub fn is_observation(&self) -> bool {
        self.kind == MessageKind::Observation
    }

    pub fn context_update(text: String, update: FactsUpdate) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text }],
            kind: MessageKind::ContextUpdate(Arc::new(update)),
            ..Default::default()
        }
    }

    pub fn is_context_update(&self) -> bool {
        self.facts_update().is_some()
    }

    /// Exactly what [`Self::context_update`] builds. Anything else tagged as
    /// one is not the host's, and a compaction would drop real content with it.
    pub fn is_host_context_update(&self) -> bool {
        self.is_context_update()
            && self.role == Role::User
            && self.display_text.is_none()
            && matches!(&self.content[..], [ContentBlock::Text { .. }])
    }

    pub fn facts_update(&self) -> Option<&FactsUpdate> {
        match &self.kind {
            MessageKind::ContextUpdate(update) => Some(update),
            _ => None,
        }
    }

    pub fn is_from_host(&self) -> bool {
        !self.kind.is_turn()
    }

    pub fn user(text: String) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text }],
            ..Default::default()
        }
    }

    pub fn user_display(ai_text: String, display: String) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text: ai_text }],
            display_text: Some(display),
            ..Default::default()
        }
    }

    pub fn user_with_images(text: String, images: Vec<ImageSource>) -> Self {
        let mut content: Vec<ContentBlock> = images
            .into_iter()
            .map(|source| ContentBlock::Image { source })
            .collect();
        if !text.is_empty() {
            content.push(ContentBlock::Text { text });
        }
        Self {
            role: Role::User,
            content,
            ..Default::default()
        }
    }

    pub fn synthetic(text: String) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text }],
            display_text: Some(String::new()),
            ..Default::default()
        }
    }

    pub fn user_text(&self) -> Option<&str> {
        match &self.display_text {
            Some(t) if t.is_empty() => None,
            Some(t) => Some(t),
            None => self.first_text_content(),
        }
    }

    pub fn first_text_content(&self) -> Option<&str> {
        self.content.iter().find_map(|b| match b {
            ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
    }

    pub fn tool_uses(&self) -> impl Iterator<Item = (&str, &str, &Value)> {
        self.tool_uses_with_input_errors()
            .map(|(id, name, input, _)| (id, name, input))
    }

    /// Like [`Self::tool_uses`], plus the provider's error when it could not
    /// decode the call's JSON arguments.
    pub fn tool_uses_with_input_errors(
        &self,
    ) -> impl Iterator<Item = (&str, &str, &Value, Option<&str>)> {
        self.content.iter().filter_map(|b| match b {
            ContentBlock::ToolUse {
                id,
                name,
                input,
                input_error,
                ..
            } => Some((id.as_str(), name.as_str(), input, input_error.as_deref())),
            _ => None,
        })
    }

    pub fn has_tool_calls(&self) -> bool {
        self.content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
    }
}

impl TitleSource for Message {
    fn first_user_text(&self) -> Option<&str> {
        if !self.role.is_user() || self.is_from_host() {
            return None;
        }
        self.user_text()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ProviderEvent {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    /// Sent whole once its block closes, so each update lands as its own
    /// message instead of running into the text around it.
    ProgressUpdate {
        text: String,
    },
    ToolUseStart {
        id: String,
        name: String,
    },
    PromptProgress {
        processed: u32,
        total: u32,
        cache: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Display, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
}

impl StopReason {
    pub fn from_anthropic(s: &str) -> Self {
        match s {
            "end_turn" => Self::EndTurn,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            _ => Self::EndTurn,
        }
    }

    pub fn from_openai(s: &str) -> Self {
        match s {
            "stop" => Self::EndTurn,
            "tool_calls" => Self::ToolUse,
            "length" => Self::MaxTokens,
            _ => Self::EndTurn,
        }
    }

    pub fn from_google(s: &str) -> Self {
        match s {
            "STOP" => Self::EndTurn,
            "MAX_TOKENS" => Self::MaxTokens,
            "SAFETY" | "RECITATION" => {
                warn!("Gemini stop reason: {s}, treating as end_turn");
                Self::EndTurn
            }
            _ => Self::EndTurn,
        }
    }
}

pub const THINKING_USAGE: &str =
    "Usage: /thinking [off|adaptive|default|minimal|low|medium|high|xhigh|max|<budget>]";

/// Effort levels are percentages, so they need a ceiling even when the model
/// never told us its output window. 32k matches common frontier thinking
/// caps. Explicit user budgets never go through this.
pub(crate) const FALLBACK_MAX_THINKING_BUDGET: u32 = 32_768;

/// First Claude version that speaks adaptive thinking. Opus got there a
/// generation early, at 4.7; the other families joined at 5.
const ADAPTIVE_SINCE: (u32, u32) = (5, 0);
const ADAPTIVE_SINCE_OPUS: (u32, u32) = (4, 7);
/// From 5 on every Claude model thinks when `thinking` is left out. Opus 5.5,
/// Fable and Mythos can't turn it off at all, and for the rest Anthropic
/// advises a low effort over `disabled`, which can make Opus 5 write its tool
/// calls as plain text.
const THINKS_BY_DEFAULT_SINCE: (u32, u32) = (5, 0);
const GEMINI_LEVEL_SINCE: u32 = 3;
const OPUS: &str = "opus";
/// Ask any other model for `updates` and its reasoning comes back empty, with
/// no update in its place, so it keeps `summarized`.
const PROGRESS_UPDATES_SINCE: [(&str, (u32, u32)); 4] = [
    (OPUS, (5, 5)),
    ("sonnet", (5, 5)),
    ("fable", (5, 0)),
    ("mythos", (5, 1)),
];
const CLAUDE: &str = "claude";
const GEMINI: &str = "gemini";
const LATEST: &str = "latest";
const SNAPSHOT_DATE_LEN: usize = "20250514".len();

/// `claude-opus-4.7` -> `("opus", (4, 7))`, `claude-opus-5-1m` -> `("opus", (5, 0))`.
/// Every provider dresses the id up its own way. Copilot writes `claude-opus-4.7`,
/// Bedrock `us.anthropic.claude-opus-4-7-v1:0`, Vertex `claude-opus-4-1@20250805`
/// and OpenRouter `anthropic/claude-opus-4.7:thinking`. So any char that is not
/// a letter or digit splits the id, and we read what follows the `claude` word.
/// Old ids put the version first (`claude-3-5-sonnet`), and a numeric family
/// tells us there is no modern version to read.
fn claude_version(model_id: &str) -> Option<(&str, (u32, u32))> {
    let mut tokens = model_id
        .split(|c: char| !c.is_ascii_alphanumeric())
        .skip_while(|token| *token != CLAUDE)
        .skip(1);
    let family = tokens.next().filter(|f| f.parse::<u32>().is_err())?;
    let major = tokens.next().and_then(version_number)?;
    let minor = tokens.next().and_then(version_number).unwrap_or(0);
    Some((family, (major, minor)))
}

/// Snapshot dates can sit right where the minor goes (`claude-opus-4-20250514`).
/// We once read that date as the minor, and Opus 4 looked newer than 4.7.
fn version_number(token: &str) -> Option<u32> {
    token
        .parse()
        .ok()
        .filter(|_| token.len() < SNAPSHOT_DATE_LEN)
}

/// Models from [`ADAPTIVE_SINCE`] on reject `type: "enabled"` with a 400. A
/// version check, not an allowlist, so future releases and new families work
/// automatically. Reads the id, not the provider, so a gateway serving Claude
/// is covered too.
fn requires_adaptive(model_id: &str) -> bool {
    claude_version(model_id).is_some_and(|(family, version)| {
        let since = if family == OPUS {
            ADAPTIVE_SINCE_OPUS
        } else {
            ADAPTIVE_SINCE
        };
        version >= since
    })
}

fn writes_progress_updates(model_id: &str) -> bool {
    claude_version(model_id).is_some_and(|(family, version)| {
        PROGRESS_UPDATES_SINCE
            .iter()
            .any(|(since_family, since)| family == *since_family && version >= *since)
    })
}

/// Read off the id like [`requires_adaptive`], so `off` is gone for these
/// models on every provider that serves them.
pub(crate) fn thinks_by_default(model_id: &str) -> bool {
    claude_version(model_id).is_some_and(|(_, version)| version >= THINKS_BY_DEFAULT_SINCE)
}

/// The releases that made thinking adaptive-only also reject any sampling
/// parameter (`top_p`, `temperature`) with a 400, even with thinking off.
pub(crate) fn rejects_sampling(model_id: &str) -> bool {
    requires_adaptive(model_id)
}

/// Gemini 3+ and the `-latest` aliases take `thinkingLevel` (`low`, `medium`,
/// `high`) in place of `thinkingBudget`. Only the 2.x series speaks budgets;
/// `minimal` is omitted from the dialect because Pro and Gemini 4 reject it
/// with a 400.
fn uses_google_thinking_level(model_id: &str) -> bool {
    let mut tokens = model_id
        .split(|c: char| !c.is_ascii_alphanumeric())
        .skip_while(|token| *token != GEMINI)
        .skip(1);
    let Some(first) = tokens.next() else {
        return false;
    };
    if let Some(major) = version_number(first) {
        major >= GEMINI_LEVEL_SINCE
    } else {
        tokens.any(|token| token == LATEST)
    }
}

/// How a provider's effort knob speaks: which levels its API accepts, what
/// `adaptive` means there, and whether "off" needs an explicit string.
/// New providers add a const in [`dialect`]; providers with dynamic model
/// listings build one from the model's declared levels (see OpenRouter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortDialect<'a> {
    /// Wire name of a declared dialect; `None` for one built at runtime.
    pub name: Option<&'static str>,
    /// Accepted levels, non-empty and ascending (checked by test).
    pub supported: &'a [Effort],
    /// What `Adaptive` maps to. `None` means the API has its own adaptive or
    /// default behavior: send nothing and let it decide.
    pub adaptive: Option<Effort>,
    /// Explicit opt-out string, e.g. GLM `"none"`.
    pub off: Option<&'static str>,
}

impl EffortDialect<'_> {
    /// The level `Adaptive` goes out as, `None` where nothing is sent.
    pub fn adaptive_effort(&self) -> Option<Effort> {
        self.adaptive.map(|level| level.snap(self.supported))
    }

    /// Mirrors [`ThinkingConfig::effort_str`], so the badge can name what the
    /// request will carry.
    pub fn sends(&self, choice: ThinkingConfig) -> ThinkingConfig {
        match choice {
            ThinkingConfig::Adaptive => self
                .adaptive_effort()
                .map_or(choice, ThinkingConfig::Effort),
            ThinkingConfig::Effort(level) => ThinkingConfig::Effort(level.snap(self.supported)),
            ThinkingConfig::Off | ThinkingConfig::ProviderDefault | ThinkingConfig::Budget(_) => {
                choice
            }
        }
    }

    /// Discovery may list other levels than the dialect knows. The wire and
    /// the badge both read them through here, so the two never disagree.
    fn as_discovered<R>(&self, model: &Model, render: impl FnOnce(&EffortDialect) -> R) -> R {
        match model.discovered_effort() {
            Some(effort) => render(&effort.refine(self)),
            None => render(self),
        }
    }
}

/// The model's own spelling of each thinking mode, parsed and validated by
/// maki-config. Turning one into wire bytes is this crate's job, see
/// [`declared_fragment`].
pub use maki_config::providers::ThinkingFields;

fn declared_effort(fields: &ThinkingFields, level: Effort) -> Option<Effort> {
    fields
        .levels
        .range(..=level)
        .next_back()
        .or_else(|| fields.levels.first_key_value())
        .map(|(&level, _)| level)
}

/// What a request says when the model's fields do not spell the mode asked
/// for. The fragment merge is identical everywhere, only this last step
/// differs, so paths hand it in rather than each growing their own apply fn.
#[derive(Debug, Clone, Copy)]
pub enum ThinkingFallback {
    /// Nothing. A generic openai-compat gateway takes whatever its upstream
    /// takes, and guessing would 400 the ones that are strict.
    None,
    /// An effort string, for thinking-capable models only.
    Dialect(&'static EffortDialect<'static>),
    /// llama.cpp's token budget field.
    BudgetField,
}

impl ThinkingFallback {
    /// What [`ThinkingConfig::apply_thinking`] sends `choice` as on `model`.
    /// A model that spells `Adaptive` itself keeps it, and an endpoint left
    /// to decide gets every choice as it is.
    pub(crate) fn sends(self, model: &Model, choice: ThinkingConfig) -> ThinkingConfig {
        let spelled = choice == ThinkingConfig::Adaptive
            && model
                .effective_thinking_fields()
                .is_some_and(|(fields, _)| fields.adaptive.is_some());
        match self {
            Self::Dialect(dialect) if !spelled => {
                dialect.as_discovered(model, |dialect| dialect.sends(choice))
            }
            Self::None | Self::Dialect(_) | Self::BudgetField => choice,
        }
    }
}

/// The setting the native fragment sends. Budgets survive only where the
/// adapter can forward them alongside a toggle.
fn declared_thinking(
    fields: &ThinkingFields,
    thinking: ThinkingConfig,
    model: &Model,
    fallback: ThinkingFallback,
) -> Option<ThinkingConfig> {
    let level = match thinking {
        ThinkingConfig::Off => return fields.off.as_ref().map(|_| thinking),
        ThinkingConfig::Adaptive => return fields.adaptive.as_ref().map(|_| thinking),
        // A mode with no field of its own is spelled by leaving the request
        // alone, which is not something a declared fragment can carry.
        ThinkingConfig::ProviderDefault => return None,
        ThinkingConfig::Effort(level) => level,
        ThinkingConfig::Budget(n) => {
            if fields.levels.is_empty() {
                return fields.adaptive.as_ref().map(|_| match fallback {
                    ThinkingFallback::BudgetField => thinking,
                    ThinkingFallback::None | ThinkingFallback::Dialect(_) => {
                        ThinkingConfig::Adaptive
                    }
                });
            }
            Effort::from_budget(
                n,
                model
                    .max_thinking_budget()
                    .unwrap_or(FALLBACK_MAX_THINKING_BUDGET),
            )
        }
    };
    declared_effort(fields, level)
        .map(ThinkingConfig::Effort)
        .or_else(|| fields.adaptive.as_ref().map(|_| ThinkingConfig::Adaptive))
}

fn declared_fragment<'a>(
    fields: &'a ThinkingFields,
    thinking: ThinkingConfig,
    model: &Model,
    fallback: ThinkingFallback,
) -> Option<(&'a Map<String, Value>, bool)> {
    let resolved = declared_thinking(fields, thinking, model, fallback)?;
    let fragment = match resolved {
        ThinkingConfig::Off => fields.off.as_ref(),
        ThinkingConfig::Adaptive | ThinkingConfig::Budget(_) => fields.adaptive.as_ref(),
        ThinkingConfig::ProviderDefault => return None,
        ThinkingConfig::Effort(level) => fields.levels.get(&level),
    }?;
    Some((fragment, matches!(resolved, ThinkingConfig::Budget(_))))
}

pub(crate) fn merge_body(body: &mut Map<String, Value>, fragment: &Map<String, Value>) {
    for (key, value) in fragment {
        match (body.get_mut(key), value.as_object()) {
            (Some(Value::Object(target)), Some(source)) => merge_body(target, source),
            _ => {
                body.insert(key.clone(), value.clone());
            }
        }
    }
}

/// One table, and every view of it is read off that table: the consts, the
/// wire names, and the lookup in both directions. Kept by hand they drift, and
/// a dialect missing from `by_name` is a declaration that stops loading.
macro_rules! dialects {
    ($(
        $(#[$attr:meta])+
        $konst:ident $name:literal {
            supported: [$($level:ident),+ $(,)?],
            adaptive: $adaptive:expr,
            off: $off:expr $(,)?
        }
    ),+ $(,)?) => {
        $(
            $(#[$attr])+
            pub const $konst: EffortDialect = EffortDialect {
                name: Some($name),
                supported: &[$($level),+],
                adaptive: $adaptive,
                off: $off,
            };
        )+

        /// Every dialect name, in declaration order.
        pub const NAMES: &[&str] = &[$($name),+];

        /// Resolve a dialect by its wire name, as listed in [`NAMES`].
        pub fn by_name(name: &str) -> Option<&'static EffortDialect<'static>> {
            match name {
                $($name => Some(&$konst),)+
                _ => None,
            }
        }
    };
}

pub mod dialect {
    use super::EffortDialect;
    use maki_storage::sessions::Effort::{High, Low, Max, Medium, Minimal, XHigh};

    /// Wire string that disables reasoning, for APIs that need an explicit
    /// opt-out.
    pub const OFF: &str = "none";

    dialects! {
        /// OpenAI platform, synthetic.
        STANDARD "standard" {
            supported: [Minimal, Low, Medium, High],
            adaptive: Some(Medium),
            off: None
        },
        /// OpenAI Responses API models whose highest effort is `xhigh`.
        CODEX "codex" {
            supported: [Low, Medium, High, XHigh],
            adaptive: Some(Medium),
            off: None
        },
        /// OpenAI GPT-5.1 Codex Responses API models.
        CODEX_5_1 "codex-5-1" {
            supported: [Low, Medium, High],
            adaptive: Some(Medium),
            off: None
        },
        /// OpenAI Coding Plan models that aren't Codex. They keep `minimal`, and
        /// the Responses API opts out of reasoning with an explicit "none".
        CODING_PLAN "coding-plan" {
            supported: [Minimal, Low, Medium, High, XHigh],
            adaptive: Some(Medium),
            off: Some(OFF)
        },
        /// OpenAI GPT-5.6 Coding Plan models (Luna, Terra, Sol), which also take
        /// `max`.
        GPT_5_6 "gpt-5-6" {
            supported: [Minimal, Low, Medium, High, XHigh, Max],
            adaptive: Some(Medium),
            off: Some(OFF)
        },
        /// OpenAI GPT-6 (Astra): `low` through `max`, no `minimal` and no
        /// explicit opt-out, so Off omits the reasoning field.
        GPT_6 "gpt-6" {
            supported: [Low, Medium, High, XHigh, Max],
            adaptive: Some(Medium),
            off: None
        },
        /// opencode chat-completions, openrouter (static fallback).
        PREFER_HIGH "prefer-high" {
            supported: [Low, Medium, High],
            adaptive: Some(High),
            off: None
        },
        /// Mistral.
        HIGH_ONLY "high-only" {
            supported: [High],
            adaptive: Some(High),
            off: None
        },
        /// Z.AI. GLM reasons by default, so Off sends "none" explicitly.
        /// Only use behind `Model::supports_thinking`.
        GLM "glm" {
            supported: [High, XHigh],
            adaptive: Some(High),
            off: Some(OFF)
        },
        /// DeepSeek accepts only "max"; Adaptive keeps the model's own default
        /// reasoning depth by sending no effort at all.
        DEEPSEEK "deepseek" {
            supported: [Max],
            adaptive: None,
            off: None
        },
        /// `output_config.effort` on Anthropic adaptive-thinking models, all of
        /// which take `xhigh` and `max`. The API has native adaptive mode, so
        /// Adaptive sends no effort.
        ANTHROPIC_ADAPTIVE "anthropic-adaptive" {
            supported: [Low, Medium, High, XHigh, Max],
            adaptive: None,
            off: None
        },
        /// Gemini 3+ `thinkingLevel`. Pro and Gemini 4 reject `minimal`.
        GEMINI "gemini" {
            supported: [Low, Medium, High],
            adaptive: None,
            off: None
        },
        /// TensorX routes models that may reason by default, so Off sends "none"
        /// explicitly and Adaptive asks for full depth.
        TENSORX "tensorx" {
            supported: [Low, Medium, High],
            adaptive: Some(High),
            off: Some(OFF)
        },
        /// xAI Grok 4.5/4.6. Adaptive defaults to high; Off sends nothing so the
        /// model keeps its own default. `xhigh` is advertised on Grok 4.6.
        GROK "grok" {
            supported: [Low, Medium, High, XHigh],
            adaptive: Some(High),
            off: None
        },
        /// Ollama's OpenAI-compat endpoint documents low, medium and high, and
        /// rejects the rest, so anything higher snaps down. A model with its own
        /// words for it says so through `thinking_fields` instead. Leaving effort
        /// out lets a capable model start reasoning on its own, so Off has to say
        /// "none" out loud. Only use behind `Model::supports_thinking`.
        OLLAMA "ollama" {
            supported: [Low, Medium, High],
            adaptive: Some(Medium),
            off: Some(OFF)
        },
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThinkingConfig {
    #[default]
    Off,
    Adaptive,
    /// No level of Maki's own. The request names no effort and the provider
    /// applies its own default, except on the APIs where leaving the field out
    /// would mean no thinking at all. Those get [`Self::Adaptive`]. The
    /// Responses wire still asks for the summary, since it returns the thinking
    /// only when asked, so the provider's own level stays readable.
    ProviderDefault,
    Effort(Effort),
    Budget(u32),
}

/// Resolved thinking value for token-budget APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Budgeted {
    Off,
    Adaptive,
    Tokens(u32),
}

impl ThinkingConfig {
    /// Whether the user asked for thinking. This is not what the request
    /// carries: on an API where leaving the reasoning field out would mean no
    /// thinking, [`Self::ProviderDefault`] goes out as [`Self::Adaptive`], so
    /// resolve with [`Self::omission_is_off`] first whenever the question is
    /// about the wire rather than about the user.
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off | Self::ProviderDefault)
    }

    /// Whether thinking is off outright. [`Self::ProviderDefault`] is not off,
    /// it states no level and lets the provider decide, so a caller asking
    /// whether the user asked for no thinking uses this rather than
    /// [`Self::is_enabled`].
    pub fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    /// Thinking tokens this config asks for on `model` before any request-level
    /// trim, or `None` when the provider decides (`Off`, `Adaptive`, or an
    /// unknown output window). This is the number a caller sizing `max_tokens`
    /// has to leave room for.
    pub fn reserved_thinking(self, model: &Model) -> Option<u32> {
        match self.budget(model.max_thinking_budget()) {
            Budgeted::Tokens(n) => Some(n),
            Budgeted::Off | Budgeted::Adaptive => None,
        }
    }

    /// What [`Self::reserved_thinking`] comes out as once the `max_tokens` on
    /// the wire has had its say.
    pub fn request_thinking(self, model: &Model) -> Option<u32> {
        let asked = self.reserved_thinking(model)?;
        Some(model.thinking_ceiling().map_or(asked, |c| asked.min(c)))
    }

    /// The budget one request carries: the level the user picked resolved
    /// against what the model declares (`declared`), then cut to what the
    /// `max_tokens` on the wire can house.
    ///
    /// Resolve then cut, never resolve against the cut. An effort level is a
    /// percentage, so handing it a trimmed ceiling redefines what the user
    /// picked, and an explicit budget read back through [`Effort::from_budget`]
    /// comes out as a *higher* level than it went in as. Cutting afterwards
    /// lowers the thinking exactly as far as the window forces and no further.
    fn request_budget(self, model: &Model, declared: Option<u32>) -> Budgeted {
        match (self.budget(declared), model.thinking_ceiling()) {
            (Budgeted::Tokens(asked), Some(ceiling)) => Budgeted::Tokens(asked.min(ceiling)),
            (budgeted, _) => budgeted,
        }
    }

    /// The effort string to send, snapped to the dialect's supported levels
    /// here and nowhere else (never chain snaps). `None` means send nothing:
    /// `Off` without an explicit off string, or `Adaptive` on APIs with their
    /// own default behavior.
    pub fn effort_str(self, dialect: &EffortDialect, model: &Model) -> Option<&'static str> {
        let level = match self {
            Self::Off => return dialect.off,
            Self::ProviderDefault => return None,
            Self::Adaptive => dialect.adaptive?,
            Self::Effort(e) => e,
            Self::Budget(n) => Effort::from_budget(
                n,
                model
                    .max_thinking_budget()
                    .unwrap_or(FALLBACK_MAX_THINKING_BUDGET),
            ),
        };
        Some(level.snap(dialect.supported).as_str())
    }

    /// The token budget to send, clamped to `[MIN_THINKING_BUDGET, max]` here
    /// and nowhere else. An unknown `max` never caps: the user's number goes
    /// through as asked, and effort levels scale the fallback ceiling.
    fn budget(self, max: Option<u32>) -> Budgeted {
        match self {
            Self::Off => Budgeted::Off,
            Self::ProviderDefault => Budgeted::Off,
            Self::Adaptive => Budgeted::Adaptive,
            Self::Effort(e) => {
                Budgeted::Tokens(e.budget(max.unwrap_or(FALLBACK_MAX_THINKING_BUDGET)))
            }
            Self::Budget(n) => Budgeted::Tokens(match max {
                Some(max) => n.clamp(MIN_THINKING_BUDGET, max.max(MIN_THINKING_BUDGET)),
                None => n.max(MIN_THINKING_BUDGET),
            }),
        }
    }

    /// Anthropic messages API body. Adaptive-thinking models get the native
    /// adaptive knob plus `output_config.effort`; legacy models get a plain
    /// token budget.
    pub fn apply_to_body(self, body: &mut Value, model: &Model, display: ThinkingDisplay) {
        let config = self.omission_is_off(model);
        if requires_adaptive(&model.id) {
            if matches!(config, Self::Off) {
                return;
            }
            // These models default `display` to "omitted", so thinking arrives
            // empty and tool calls pop up out of nowhere in the UI. Asking for
            // the summary back costs nothing: thinking tokens bill the same.
            body["thinking"] = json!({"type": "adaptive", "display": display});
            if let Some(effort) = config.effort_str(&dialect::ANTHROPIC_ADAPTIVE, model) {
                body["output_config"]["effort"] = json!(effort);
            }
            return;
        }
        match config.request_budget(model, model.max_thinking_budget()) {
            Budgeted::Off => {}
            Budgeted::Adaptive => body["thinking"] = json!({"type": "adaptive"}),
            Budgeted::Tokens(n) => {
                body["thinking"] = json!({"type": "enabled", "budget_tokens": n});
            }
        }
    }

    /// The mode the request carries for this one on `model`. A wire that reads
    /// a missing reasoning field as no thinking, which is what [`Self::Off`]
    /// already says, gets [`Self::Adaptive`] instead. Everywhere else
    /// [`Self::ProviderDefault`] sends nothing and lets the provider decide.
    pub fn omission_is_off(self, model: &Model) -> Self {
        if matches!(self, Self::ProviderDefault) && model.omission_is_off() {
            Self::Adaptive
        } else {
            self
        }
    }

    pub fn apply_reasoning_effort(self, body: &mut Value, dialect: &EffortDialect, model: &Model) {
        if let Some(effort) = self.effort_str(dialect, model) {
            body["reasoning_effort"] = json!(effort);
        }
    }

    /// What the model says about itself wins, and `fallback` covers the modes
    /// it left unsaid.
    pub fn apply_thinking(self, body: &mut Value, model: &Model, fallback: ThinkingFallback) {
        // A mode with no level of its own leaves the request alone, whatever
        // the fallback would have written in its place.
        if matches!(self, Self::ProviderDefault) {
            return;
        }
        if let Some(fields) = &model.thinking_fields
            && self.apply_fields(body, model, fields, fallback)
        {
            return;
        }
        match fallback {
            ThinkingFallback::None => {}
            ThinkingFallback::Dialect(dialect) => self.apply_dialect(body, model, dialect),
            // The model has no way to spell this mode, so the budget field
            // takes over: a request must never end up saying nothing.
            ThinkingFallback::BudgetField => {
                let budget = match self.request_budget(model, model.max_thinking_budget()) {
                    Budgeted::Off => 0,
                    Budgeted::Adaptive => -1,
                    Budgeted::Tokens(n) => i64::from(n),
                };
                body[LOCAL_BUDGET_FIELD] = json!(budget);
            }
        }
    }

    /// The effort `dialect` spells for this mode, for thinking-capable models
    /// only.
    pub(crate) fn apply_dialect(self, body: &mut Value, model: &Model, dialect: &EffortDialect) {
        if model.supports_thinking() {
            dialect.as_discovered(model, |dialect| {
                self.apply_reasoning_effort(body, dialect, model);
            });
        }
    }

    /// Merges the fragment `fields` spell for this mode, and says whether they
    /// spell it at all.
    pub(crate) fn apply_fields(
        self,
        body: &mut Value,
        model: &Model,
        fields: &ThinkingFields,
        fallback: ThinkingFallback,
    ) -> bool {
        let max = model.max_thinking_budget();
        let Some((fragment, keep_budget)) = declared_fragment(fields, self, model, fallback) else {
            return false;
        };
        let Some(object) = body.as_object_mut() else {
            return false;
        };
        merge_body(object, fragment);
        if keep_budget
            && matches!(fallback, ThinkingFallback::BudgetField)
            && let Budgeted::Tokens(budget) = self.request_budget(model, max)
        {
            body[LOCAL_BUDGET_FIELD] = json!(budget);
        }
        true
    }

    /// `max` is Google's own documented ceiling on thinking, which is a
    /// capability and so part of resolving the level, not a trim.
    pub fn apply_google_thinking(self, body: &mut Value, model: &Model, max: u32) {
        let config = self.omission_is_off(model);
        if uses_google_thinking_level(&model.id) {
            if matches!(config, Self::Off) {
                return;
            }
            let mut thoughts = json!({"includeThoughts": true});
            if let Some(level) = config.effort_str(&dialect::GEMINI, model) {
                thoughts["thinkingLevel"] = json!(level);
            }
            body["generationConfig"]["thinkingConfig"] = thoughts;
            return;
        }
        match config.request_budget(model, Some(max)) {
            Budgeted::Off => {}
            Budgeted::Adaptive => {
                body["generationConfig"]["thinkingConfig"] = json!({"includeThoughts": true});
            }
            Budgeted::Tokens(n) => {
                body["generationConfig"]["thinkingConfig"] =
                    json!({"includeThoughts": true, "thinkingBudget": n});
            }
        }
    }

    pub fn parse(input: &str, current: Self) -> Result<Self, &'static str> {
        if input.is_empty() {
            return Ok(if current.is_enabled() {
                Self::Off
            } else {
                Self::Adaptive
            });
        }
        StoredThinking::parse_setting(input)
            .map(Into::into)
            .map_err(|_| THINKING_USAGE)
    }

    /// Caps this config at `parent`. A subagent's thinking request is written
    /// by the model, not the user, so it may go down but never above what the
    /// parent session runs with. A parent of `Adaptive` set no ceiling at all,
    /// so the child gets whatever it asked for; but against a parent that did
    /// name a level or a count, a child's `Adaptive` is "let the model decide"
    /// with no upper bound, which sits above any concrete ceiling, so the
    /// parent's config wins. Concrete sides compare as token budgets, the only
    /// unit an effort level and an explicit count share; the winner keeps its
    /// original form either way.
    pub fn clamp_to(self, parent: Self) -> Self {
        // A side with no level of its own sets no ceiling, so the choice on the
        // other side stands. A parent that is off is the one case where it does
        // not: a child may go below what the parent decided, never back up.
        if matches!(self, Self::ProviderDefault) {
            return if parent.is_off() { parent } else { self };
        }
        if matches!(parent, Self::ProviderDefault) {
            return self;
        }
        match (parent.budget(None), self.budget(None)) {
            (Budgeted::Off, _) | (_, Budgeted::Off) => Self::Off,
            (Budgeted::Adaptive, _) => self,
            (_, Budgeted::Adaptive) => parent,
            (Budgeted::Tokens(ceiling), Budgeted::Tokens(asked)) => {
                if asked <= ceiling {
                    self
                } else {
                    parent
                }
            }
        }
    }

    /// Enforces thinking support without rewriting enabled intent. Effort
    /// stays a delegation ceiling even when the wire snaps it to a native
    /// level or sends a toggle. [`Self::shown`] resolves the displayed choice.
    pub fn clamped(self, model: &Model) -> Self {
        if !model.supports_thinking() {
            return Self::Off;
        }
        // A mode with no level of its own asks for nothing, so a model that has
        // to think is left to think its own way.
        if matches!(self, Self::ProviderDefault) {
            return self;
        }
        if model.requires_thinking() && !self.is_enabled() {
            return Self::Effort(Effort::Minimal);
        }
        self
    }

    /// The picker and badge follow the wire while stored intent keeps its
    /// delegation ceiling, so a level the model does not take shows as the
    /// one it goes out as. Declared fields keep `Adaptive` separate because
    /// their level fragments can differ from the provider fallback.
    /// [`Self::ProviderDefault`] is the exception: it states no level, and what
    /// a provider makes of a request with no field in it is not something Maki
    /// can know, so it shows as itself.
    pub fn shown(self, model: &Model) -> Self {
        if matches!(self, Self::ProviderDefault) {
            return self;
        }
        let config = if self.is_enabled() {
            self
        } else {
            self.clamped(model)
        };
        let fields = model.effective_thinking_fields();
        if let Some((fields, fallback)) = fields
            && let Some(shown) = declared_thinking(fields, config, model, fallback)
        {
            return shown;
        }
        if config == Self::Adaptive && fields.is_some_and(|(fields, _)| !fields.levels.is_empty()) {
            return config;
        }
        model.thinking_sent(config)
    }

    pub fn level(self) -> Option<Effort> {
        match self {
            Self::Effort(level) => Some(level),
            Self::Off | Self::Adaptive | Self::ProviderDefault | Self::Budget(_) => None,
        }
    }

    pub fn status_label(self) -> Option<Cow<'static, str>> {
        match self {
            Self::Off => None,
            Self::Adaptive => Some(Cow::Borrowed(THINKING_ADAPTIVE)),
            Self::ProviderDefault => Some(Cow::Borrowed(THINKING_DEFAULT)),
            Self::Effort(e) => Some(Cow::Borrowed(e.as_str())),
            Self::Budget(n) => Some(Cow::Owned(format!("{n} tokens"))),
        }
    }
}

impl std::fmt::Display for ThinkingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", StoredThinking::from(*self))
    }
}

impl From<StoredThinking> for ThinkingConfig {
    fn from(s: StoredThinking) -> Self {
        match s {
            StoredThinking::Off => Self::Off,
            StoredThinking::Adaptive => Self::Adaptive,
            StoredThinking::ProviderDefault => Self::ProviderDefault,
            StoredThinking::Effort { level } => Self::Effort(level),
            StoredThinking::Budget { tokens } => Self::Budget(tokens),
        }
    }
}

/// One place decides what silence means, so a session that never set a level, a
/// config without `always_thinking` and a frontend with no toggle all read it
/// the same way: off.
impl From<Option<StoredThinking>> for ThinkingConfig {
    fn from(s: Option<StoredThinking>) -> Self {
        s.map_or(Self::Off, Self::from)
    }
}

impl From<ThinkingConfig> for StoredThinking {
    fn from(c: ThinkingConfig) -> Self {
        match c {
            ThinkingConfig::Off => Self::Off,
            ThinkingConfig::Adaptive => Self::Adaptive,
            ThinkingConfig::ProviderDefault => Self::ProviderDefault,
            ThinkingConfig::Effort(e) => Self::Effort { level: e },
            ThinkingConfig::Budget(n) => Self::Budget { tokens: n },
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestOptions {
    pub thinking: ThinkingConfig,
    /// Raw user preference, reconciled by [`RequestOptions::clamped`] before use.
    pub fast: bool,
    /// Raw user preference like `fast`. Only the Anthropic codec reads it.
    pub display: ThinkingDisplay,
}

impl RequestOptions {
    /// Reconciles options with the model's capabilities. Called once before
    /// every request so UI state, restored sessions, and subagent flags all go
    /// through the same gate.
    pub fn clamped(self, model: &Model) -> Self {
        Self {
            thinking: self.thinking.clamped(model),
            fast: self.fast && model.supports_fast(),
            display: if writes_progress_updates(&model.id) {
                self.display
            } else {
                ThinkingDisplay::Summarized
            },
        }
    }
}

/// A change the API made to the request before the model read it, such as a
/// thinking block dropped because the prefix it was bound to changed. Kinds
/// and reasons stay strings, because the API keeps adding new ones.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InputTransformation {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct StreamResponse {
    pub message: Message,
    pub usage: TokenUsage,
    pub stop_reason: Option<StopReason>,
    pub input_transformations: Vec<InputTransformation>,
}

/// Provider-reported usage quota, independent of local token accounting. Not every
/// provider exposes a programmatic quota endpoint; check `Provider::fetch_usage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsage {
    /// Subscription/plan level when the provider reports one (e.g. "lite").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub limits: Vec<UsageLimit>,
    /// Per-model breakdown of the current UTC day, when the provider exposes
    /// one. The window is part of the contract: the modal labels these rows as
    /// today's, so a provider reporting a month or a lifetime needs its own
    /// field rather than this one. Sorted by the provider (typically spend
    /// desc).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model_today: Vec<ModelUsageRow>,
}

/// One row of a provider-reported per-model usage table. Money is kept as
/// integer micro-dollars to keep `ProviderUsage` in `Eq` territory for tests;
/// callers format at the UI layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsageRow {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Spend in micro-dollars (1_000_000 = $1.00).
    pub spend_microdollars: u64,
}

/// A single quota window (e.g. a 5-hour or weekly token quota).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimit {
    /// Human-readable label for the window, provided by the provider.
    pub label: String,
    /// Usage percentage within the window, 0-100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percentage: Option<u32>,
    /// When the window resets, as epoch milliseconds. Also read from an RFC
    /// 3339 timestamp, see [`deserialize_reset_at`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_reset_at"
    )]
    pub reset_at: Option<u64>,
    /// Extra provider-supplied context, e.g. "$2.33 spent" for usage credits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Epoch milliseconds of an RFC 3339 timestamp, clamped at the epoch. `None`
/// for a string that is no timestamp.
pub(crate) fn rfc3339_millis(at: &str) -> Option<u64> {
    at.parse::<Timestamp>()
        .ok()
        .map(|at| at.as_millisecond().max(0) as u64)
}

/// A usage hook may hand back the timestamp it read off the wire as is, so a
/// plugin needs no date parser that could drift from this one. A string that
/// is no timestamp reads as no reset, the way maki's own providers read one,
/// rather than failing the whole report over one field.
pub(crate) fn deserialize_reset_at<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ResetAt {
        Millis(u64),
        Timestamp(String),
    }
    Ok(match Option::<ResetAt>::deserialize(deserializer)? {
        Some(ResetAt::Millis(millis)) => Some(millis),
        Some(ResetAt::Timestamp(at)) => rfc3339_millis(&at),
        None => None,
    })
}

#[cfg(test)]
mod tests {

    use std::collections::BTreeMap;
    use std::sync::Arc;

    use maki_storage::frame::PlanChange;
    use maki_storage::sessions::generate_title;

    use super::*;
    use crate::model::FactSources;
    use crate::model::ThinkingSupport as Support;
    use test_case::test_case;

    /// Ollama is the one path that pairs a dialect with per-model fields.
    const DIALECT: ThinkingFallback = ThinkingFallback::Dialect(&dialect::OLLAMA);

    const UNKNOWN_DIALECT: &str = "name in NAMES must resolve";

    const INTERNED_DATA: &str = "aW50ZXJuZWQtcGF5bG9hZA==";
    /// Valid ASCII, but no image ever started with these bytes.
    const UNREADABLE_PAYLOAD: &str = "abc123";
    const OTHER_DATA: &str = "b3RoZXItcGF5bG9hZA==";
    /// Below `Minimal` against [`FALLBACK_MAX_THINKING_BUDGET`].
    const SMALL_BUDGET: u32 = 2048;
    /// Between `Medium` and `High` against [`FALLBACK_MAX_THINKING_BUDGET`].
    const LARGE_BUDGET: u32 = 16_384;

    const PROMPT: &str = "fix the flaky login test";
    const TASK_ID: &str = "toolu_moved";
    const UPDATE_TEXT: &str = "<context-update>plan mode is on</context-update>";
    const UPDATE_DATE: &str = "2026-10-02";
    const UPDATE_PLAN: &str = "/project/.maki/plan.md";
    const UPDATE_HINT_SLOT: &str = "memory/tags";
    const GONE_HINT_SLOT: &str = "todo/after_instructions";
    const UPDATE_HINT: &str = "rust, cache";

    const STORED_DISPLAY_TEXT: &str = "fix the test [image]";
    const STORED_AT: u64 = 1_793_600_000_123;
    const STORED_THINKING: &str = "the test waits on a timer";
    const STORED_SIGNATURE: &str = "sig";
    const STORED_REASONING_ID: &str = "rs_1";
    const STORED_TOOL: &str = "bash";
    const STORED_SIGNED_CALL: &str = "toolu_signed";
    const STORED_INPUT_ERROR: &str = "invalid JSON arguments";
    const STORED_NEWER_BLOCK: &str = "from_a_newer_build";
    const STORED_RECEIPT: &str = "moved to the background";
    const STORED_LOADED_TOOL: &str = "srv__fetch";
    const STORED_NOTICE: &str = "task finished";
    const STORED_MODEL: &str = "anthropic/claude-opus-5-5";
    const STORED_CWD: &str = "/project";
    const STORED_INSTRUCTIONS: &str = "be brief";
    const STORED_SUMMARY: &str = "we fixed the flaky test";
    const STORED_PLUGIN: &str = "condenser";
    const STORED_HEAD_LEN: usize = 2;
    /// Where [`stored_transcript`] keeps its assistant turn.
    const STORED_ASSISTANT_INDEX: usize = 2;
    const UNKNOWN_BLOCK_TYPE: &str = "server_tool_use";
    const NEWER_MEDIA_TYPE: &str = "image/heic";
    const UNKNOWN_VARIANT_NAME: &str = "unknown";
    const SERDE_UNKNOWN_VARIANT: &str = "unknown variant";
    const SERDE_INVALID_TYPE: &str = "invalid type";
    const SERDE_MISSING_ID: &str = "missing field `id`";

    #[test_case("end_turn", StopReason::EndTurn   ; "end_turn")]
    #[test_case("tool_use", StopReason::ToolUse   ; "tool_use")]
    #[test_case("max_tokens", StopReason::MaxTokens ; "max_tokens")]
    #[test_case("unknown", StopReason::EndTurn    ; "unknown_defaults_to_end_turn")]
    fn stop_reason_from_anthropic(input: &str, expected: StopReason) {
        assert_eq!(StopReason::from_anthropic(input), expected);
    }

    #[test_case("stop", StopReason::EndTurn       ; "stop_maps_to_end_turn")]
    #[test_case("tool_calls", StopReason::ToolUse ; "tool_calls_maps_to_tool_use")]
    #[test_case("length", StopReason::MaxTokens   ; "length_maps_to_max_tokens")]
    #[test_case("unknown", StopReason::EndTurn    ; "unknown_defaults_to_end_turn")]
    fn stop_reason_from_openai(input: &str, expected: StopReason) {
        assert_eq!(StopReason::from_openai(input), expected);
    }

    #[test]
    fn user_with_images_text_and_images() {
        let source = ImageSource::new(ImageMediaType::Png, Arc::from("abc123"));
        let msg = Message::user_with_images("hello".into(), vec![source]);
        assert_eq!(msg.content.len(), 2);
        assert!(matches!(&msg.content[0], ContentBlock::Image { .. }));
        assert!(matches!(&msg.content[1], ContentBlock::Text { text } if text == "hello"));
    }

    #[test]
    fn user_with_images_empty_text_only_images() {
        let source = ImageSource::new(ImageMediaType::Png, Arc::from("abc123"));
        let msg = Message::user_with_images(String::new(), vec![source]);
        assert_eq!(msg.content.len(), 1);
        assert!(matches!(&msg.content[0], ContentBlock::Image { .. }));
    }

    #[test]
    fn message_kind_is_backward_compatible() {
        let old: Message = serde_json::from_value(json!({
            "role": "user",
            "content": [{ "type": "text", "text": "hello" }]
        }))
        .unwrap();
        assert_eq!(old.kind, MessageKind::Turn);

        let turn = serde_json::to_value(Message::user("hello".into())).unwrap();
        assert!(turn.get("kind").is_none());

        let observation = Message::observation("built".into());
        assert_eq!(observation.first_user_text(), None);
        let observation = serde_json::to_value(observation).unwrap();
        assert_eq!(observation["kind"], "observation");
        let loaded: Message = serde_json::from_value(observation).unwrap();
        assert_eq!(loaded.kind, MessageKind::Observation);
    }

    fn plan_mode_facts() -> FactsUpdate {
        FactsUpdate {
            date: Some(UPDATE_DATE.into()),
            plan: Some(PlanChange::Entered(UPDATE_PLAN.into())),
            hints: BTreeMap::from([
                (UPDATE_HINT_SLOT.into(), Some(UPDATE_HINT.into())),
                (GONE_HINT_SLOT.into(), None),
            ]),
            ..FactsUpdate::default()
        }
    }

    fn plan_mode_facts_json() -> Value {
        json!({
            "date": UPDATE_DATE,
            "plan": { "entered": UPDATE_PLAN },
            "hints": { UPDATE_HINT_SLOT: UPDATE_HINT, GONE_HINT_SLOT: null }
        })
    }

    /// A resume reads what the model holds true from the stored updates, so
    /// the format is pinned. If it drifts, a resumed session forgets plan mode
    /// or the hints.
    #[test]
    fn context_update_writes_the_flat_shape() {
        let stored = json!({
            "role": "user",
            "content": [{ "type": "text", "text": UPDATE_TEXT }],
            "kind": "context_update",
            "facts": plan_mode_facts_json()
        });
        let update = Message::context_update(UPDATE_TEXT.into(), plan_mode_facts());
        assert_eq!(serde_json::to_value(&update).unwrap(), stored);

        let loaded: Message = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded, update);
    }

    #[test]
    fn context_update_reads_the_old_nested_shape() {
        let stored = json!({
            "role": "user",
            "content": [{ "type": "text", "text": UPDATE_TEXT }],
            "kind": { "context_update": plan_mode_facts_json() }
        });
        let loaded: Message = serde_json::from_value(stored).unwrap();
        assert_eq!(
            loaded,
            Message::context_update(UPDATE_TEXT.into(), plan_mode_facts())
        );
    }

    #[test_case(json!({ "role": "user", "content": [], "kind": "context_update" }), CONTEXT_UPDATE_WITHOUT_FACTS ; "tag_without_facts")]
    #[test_case(json!({ "role": "user", "content": [], "facts": plan_mode_facts_json() }), FACTS_WITHOUT_CONTEXT_UPDATE ; "facts_without_tag")]
    fn unpaired_context_update_is_an_error(stored: Value, expected: &str) {
        let err = serde_json::from_value::<Message>(stored).unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }

    /// A resume reads how each background task ended off these marks. Each
    /// answer has a key of its own, so an older build reads a part as a
    /// plain notice rather than as the end of its receipt.
    #[test_case(TaskAnswer::Settles, "settles" ; "settles")]
    #[test_case(TaskAnswer::Part, "partial" ; "part")]
    fn task_notices_write_the_flat_shape(answer: fn(TaskSettled) -> TaskAnswer, key: &str) {
        let mut stored = json!({
            "role": "user",
            "content": [],
            "receipts": [TASK_ID],
            "markdown": true,
        });
        stored[key] = json!({ "task": TASK_ID, "end": "cancelled" });
        let message = Message {
            receipts: vec![TASK_ID.into()],
            answers: Some(answer(TaskSettled {
                task: TASK_ID.into(),
                end: TaskEnd::Cancelled,
            })),
            markdown: true,
            ..Default::default()
        };
        assert_eq!(serde_json::to_value(&message).unwrap(), stored);
        assert_eq!(serde_json::from_value::<Message>(stored).unwrap(), message);
    }

    /// Every block, field and kind a session file can hold, next to a bare
    /// message that shows what is left out when unset.
    fn stored_transcript() -> Vec<Message> {
        let settled = |end| TaskSettled {
            task: TASK_ID.into(),
            end,
        };
        let context_update = |update| Message {
            kind: MessageKind::ContextUpdate(Arc::new(update)),
            ..Message::user(UPDATE_TEXT.into())
        };
        vec![
            Message::user(PROMPT.into()),
            Message {
                display_text: Some(STORED_DISPLAY_TEXT.into()),
                created_at: Some(STORED_AT),
                content: vec![
                    ContentBlock::Text {
                        text: PROMPT.into(),
                    },
                    ContentBlock::Image {
                        source: ImageSource::new(ImageMediaType::Png, INTERNED_DATA.into()),
                    },
                ],
                ..Default::default()
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: STORED_THINKING.into(),
                        signature: None,
                        reasoning_id: None,
                        progress_update: false,
                    },
                    ContentBlock::Thinking {
                        thinking: STORED_THINKING.into(),
                        signature: Some(STORED_SIGNATURE.into()),
                        reasoning_id: Some(STORED_REASONING_ID.into()),
                        progress_update: false,
                    },
                    ContentBlock::RedactedThinking {
                        data: OTHER_DATA.into(),
                    },
                    ContentBlock::tool_use(TASK_ID, STORED_TOOL, json!({"command": "ls"})),
                    ContentBlock::ToolUse {
                        id: STORED_SIGNED_CALL.into(),
                        name: STORED_TOOL.into(),
                        input: json!({}),
                        thought_signature: Some(STORED_SIGNATURE.into()),
                        input_error: Some(STORED_INPUT_ERROR.into()),
                    },
                    ContentBlock::Unknown(json!({"type": STORED_NEWER_BLOCK, "payload": [1, 2]})),
                ],
                ..Default::default()
            },
            Message {
                receipts: vec![TASK_ID.into()],
                content: vec![
                    ContentBlock::tool_result(TASK_ID, STORED_RECEIPT, false),
                    ContentBlock::ToolResult {
                        tool_use_id: STORED_SIGNED_CALL.into(),
                        content: STORED_INPUT_ERROR.into(),
                        is_error: true,
                        loaded_tools: vec![STORED_LOADED_TOOL.into()],
                    },
                ],
                ..Default::default()
            },
            Message {
                kind: MessageKind::Observation,
                answers: Some(TaskAnswer::Part(settled(TaskEnd::Failed))),
                ..Message::user(STORED_NOTICE.into())
            },
            Message {
                kind: MessageKind::Observation,
                answers: Some(TaskAnswer::Settles(settled(TaskEnd::Finished))),
                markdown: true,
                ..Message::user(STORED_NOTICE.into())
            },
            context_update(FactsUpdate {
                date: Some(UPDATE_DATE.into()),
                model: Some(STORED_MODEL.into()),
                cwd: Some(STORED_CWD.into()),
                instructions: Some(STORED_INSTRUCTIONS.into()),
                plan: Some(PlanChange::Entered(UPDATE_PLAN.into())),
                hints: BTreeMap::from([
                    (UPDATE_HINT_SLOT.into(), Some(UPDATE_HINT.into())),
                    (GONE_HINT_SLOT.into(), None),
                ]),
            }),
            context_update(FactsUpdate {
                plan: Some(PlanChange::Ended),
                ..FactsUpdate::default()
            }),
            Message {
                compaction: Some(CompactionMark {
                    len: STORED_HEAD_LEN,
                    plugin: Some(STORED_PLUGIN.into()),
                }),
                ..Message::user(STORED_SUMMARY.into())
            },
        ]
    }

    #[test]
    fn stored_messages_wire_format() {
        let transcript = stored_transcript();
        let stored = serde_json::to_value(&transcript).unwrap();
        insta::with_settings!({sort_maps => true}, {
            insta::assert_json_snapshot!(stored);
        });

        let mut read_back = transcript;
        for block in &mut read_back[STORED_ASSISTANT_INDEX].content {
            if let ContentBlock::ToolUse { input_error, .. } = block {
                *input_error = None;
            }
        }
        assert_eq!(
            serde_json::from_value::<Vec<Message>>(stored).unwrap(),
            read_back
        );
    }

    #[test]
    fn an_unknown_task_end_drops_only_the_mark() {
        let stored = json!({
            "role": "user",
            "content": [{ "type": "text", "text": PROMPT }],
            "settles": { "task": TASK_ID, "end": "timed_out" }
        });
        let loaded: Message = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded, Message::user(PROMPT.into()));
    }

    #[test_case(|_: &mut Message| {}, true ; "as_built")]
    #[test_case(|m: &mut Message| m.role = Role::Assistant, false ; "from_assistant")]
    #[test_case(|m: &mut Message| m.display_text = Some(PROMPT.into()), false ; "visible")]
    #[test_case(|m: &mut Message| m.content = vec![ContentBlock::tool_result("t1", PROMPT, false)], false ; "tool_result")]
    #[test_case(|m: &mut Message| m.content.push(ContentBlock::Text { text: PROMPT.into() }), false ; "two_blocks")]
    #[test_case(|m: &mut Message| m.kind = MessageKind::Turn, false ; "not_an_update")]
    fn host_context_update_is_the_constructed_shape(change: fn(&mut Message), expected: bool) {
        let mut message = Message::context_update(UPDATE_TEXT.into(), plan_mode_facts());
        change(&mut message);
        assert_eq!(message.is_host_context_update(), expected);
    }

    /// A block this build cannot read may hold a newer build's data, so it
    /// loads and writes back untouched. A strict import refuses it with the
    /// detail, unless only its type is new.
    #[test_case(json!({ "type": UNKNOWN_BLOCK_TYPE, "id": "srvtoolu_1" }), None                 ; "newer_type")]
    #[test_case(json!({ "type": "text", "text": 42 }), Some(SERDE_INVALID_TYPE)                     ; "text_wrong_type")]
    #[test_case(json!({ "type": "tool_use", "name": "read", "input": {} }), Some(SERDE_MISSING_ID) ; "tool_use_missing_id")]
    #[test_case(json!({ "type": "image", "source": { "type": "base64", "media_type": NEWER_MEDIA_TYPE, "data": INTERNED_DATA } }), Some(UNKNOWN_IMAGE_MEDIA_TYPE) ; "image_newer_media_type")]
    #[test_case(json!({ "text": PROMPT }), Some(UNTYPED_BLOCK)                                      ; "missing_type")]
    #[test_case(json!({ "type": 7, "text": PROMPT }), Some(UNTYPED_BLOCK)                           ; "non_string_type")]
    #[test_case(json!(PROMPT), Some(UNTYPED_BLOCK)                                                  ; "not_an_object")]
    fn unreadable_block_is_kept_as_written(stored: Value, strict_detail: Option<&str>) {
        let loaded: ContentBlock = serde_json::from_value(stored.clone()).unwrap();
        assert!(matches!(&loaded, ContentBlock::Unknown(raw) if *raw == stored));
        assert_eq!(serde_json::to_value(&loaded).unwrap(), stored);
        match (loaded.strict_error(), strict_detail) {
            (None, None) => {}
            (Some(error), Some(detail)) => assert!(error.contains(detail), "{error}"),
            (error, detail) => panic!("strict error {error:?}, expected {detail:?}"),
        }
    }

    /// A name strum derives but serde does not parse would turn every block
    /// of that type into `Unknown`. Such a block may fail on its fields,
    /// never on the tag.
    #[test]
    fn every_derived_block_type_is_a_serde_tag() {
        assert_eq!(ContentBlock::VARIANTS.last(), Some(&UNKNOWN_VARIANT_NAME));
        for &name in KNOWN_BLOCK_TYPES {
            if let Err(error) = ContentBlock::deserialize(json!({ BLOCK_TYPE_KEY: name })) {
                let error = error.to_string();
                assert!(!error.contains(SERDE_UNKNOWN_VARIANT), "{name}: {error}");
            }
        }
    }

    /// A first run in plan mode tells the model before the user's prompt, and
    /// the session must still be named after what the user typed.
    #[test_case(Message::context_update(UPDATE_TEXT.into(), plan_mode_facts()) ; "context_update")]
    #[test_case(Message::observation(UPDATE_TEXT.into())                       ; "observation")]
    fn title_skips_what_the_host_wrote(host: Message) {
        assert_eq!(
            generate_title(&[host, Message::user(PROMPT.into())]),
            PROMPT
        );
    }

    /// A result that loaded nothing must serialize to the same bytes as
    /// before, or every provider's cached transcript breaks on upgrade.
    #[test]
    fn tool_result_loaded_tools_is_backward_compatible() {
        let stored = json!({ "type": "tool_result", "tool_use_id": "t1", "content": "ok" });
        let old: ContentBlock = serde_json::from_value(stored.clone()).unwrap();
        assert!(
            matches!(&old, ContentBlock::ToolResult { loaded_tools, .. } if loaded_tools.is_empty())
        );
        assert_eq!(serde_json::to_value(&old).unwrap(), stored);
    }

    #[test_case(ImageMediaType::Png,  "image/png"  ; "png")]
    #[test_case(ImageMediaType::Jpeg, "image/jpeg" ; "jpeg")]
    #[test_case(ImageMediaType::Gif,  "image/gif"  ; "gif")]
    #[test_case(ImageMediaType::Webp, "image/webp" ; "webp")]
    fn image_source_data_url(media: ImageMediaType, mime: &str) {
        let source = ImageSource::new(media, Arc::from("dGVzdA=="));
        assert_eq!(source.to_data_url(), format!("data:{mime};base64,dGVzdA=="));
    }

    #[test_case("image/png",  Some(ImageMediaType::Png)  ; "png")]
    #[test_case("image/webp", Some(ImageMediaType::Webp) ; "webp")]
    #[test_case("image/bmp",  None                       ; "unsupported")]
    fn media_type_from_mime(mime: &str, expected: Option<ImageMediaType>) {
        assert_eq!(ImageMediaType::from_mime(mime), expected);
    }

    fn png_block(edge: usize) -> ContentBlock {
        let data = crate::image::png_base64(edge as u32, edge as u32);
        ContentBlock::Image {
            source: ImageSource::new(ImageMediaType::Png, Arc::from(data)),
        }
    }

    fn unreadable_block() -> ContentBlock {
        ContentBlock::Image {
            source: ImageSource::new(ImageMediaType::Png, Arc::from(UNREADABLE_PAYLOAD)),
        }
    }

    fn user_with(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::User,
            content,
            ..Default::default()
        }
    }

    async fn adapt(model: &Model, content: Vec<ContentBlock>) -> Vec<ContentBlock> {
        let messages = [user_with(content)];
        adapt_images_for_model(model, &messages).await[0]
            .content
            .clone()
    }

    fn image_count(blocks: &[ContentBlock]) -> usize {
        blocks
            .iter()
            .filter(|b| matches!(b, ContentBlock::Image { .. }))
            .count()
    }

    #[tokio::test]
    async fn adapt_images_borrows_when_nothing_has_to_change() {
        let model = clamp_test_model(anthropic_spec());
        let with_image = [user_with(vec![png_block(32)])];
        assert!(matches!(
            adapt_images_for_model(&model, &with_image).await,
            Cow::Borrowed(_)
        ));

        let mut text_only_model = model;
        text_only_model.supports_vision_override = Some(false);
        let no_images = vec![Message::user("hi".into())];
        assert!(matches!(
            adapt_images_for_model(&text_only_model, &no_images).await,
            Cow::Borrowed(_)
        ));
    }

    /// A repaired image is repaired for the rest of the session, so this path
    /// is walked on every later turn: the messages the repair does not reach
    /// must come out of it untouched, and history must keep its own pixels.
    #[tokio::test]
    async fn adapt_images_rebuilds_only_the_messages_that_change() {
        const CAPTION: &str = "look";
        const OVERSIZED: u32 = 2600;
        let model = clamp_test_model(anthropic_spec());
        let fine = ImageSource::new(
            ImageMediaType::Png,
            Arc::from(crate::image::png_base64(32, 32)),
        );
        let history = vec![
            Message::user(CAPTION.into()),
            user_with(vec![ContentBlock::Image {
                source: fine.clone(),
            }]),
            user_with(vec![
                ContentBlock::Text {
                    text: CAPTION.into(),
                },
                ContentBlock::Image {
                    source: ImageSource::new(
                        ImageMediaType::Png,
                        Arc::from(crate::image::png_base64(OVERSIZED, 30)),
                    ),
                },
            ]),
        ];

        let adapted = adapt_images_for_model(&model, &history).await;
        assert!(matches!(adapted, Cow::Owned(_)), "the repair needs a copy");
        assert_eq!(adapted[0].first_user_text(), Some(CAPTION));
        let ContentBlock::Image { source } = &adapted[1].content[0] else {
            panic!("an image nothing is wrong with must stay an image");
        };
        assert!(
            Arc::ptr_eq(&source.data, &fine.data),
            "an untouched image must not be re-encoded"
        );
        assert!(
            matches!(&adapted[2].content[0], ContentBlock::Text { text } if text == CAPTION),
            "the blocks beside a repaired one must survive"
        );
        let ContentBlock::Image { source } = &history[2].content[1] else {
            panic!("history must keep its image block");
        };
        assert_eq!(
            crate::image::dimensions(source),
            (OVERSIZED, 30),
            "only the copy going out is rewritten"
        );
    }

    #[tokio::test]
    async fn adapt_images_shrinks_what_a_provider_would_refuse() {
        let model = clamp_test_model(anthropic_spec());
        let oversized = ContentBlock::Image {
            source: ImageSource::new(
                ImageMediaType::Png,
                Arc::from(crate::image::png_base64(2600, 30)),
            ),
        };
        let text = ContentBlock::Text {
            text: "look".into(),
        };
        let blocks = adapt(&model, vec![text, oversized]).await;
        assert!(matches!(&blocks[0], ContentBlock::Text { .. }));
        let ContentBlock::Image { source } = &blocks[1] else {
            panic!("an image block must stay an image block");
        };
        let (width, height) = crate::image::dimensions(source);
        assert!(
            width.max(height) <= crate::image::MAX_EDGE,
            "{width}x{height}"
        );
    }

    /// Evicting edits early messages, which voids the cache and the thinking
    /// bound to them. So each new image must leave the request an append of
    /// the one before, except at most once per step when the oldest images
    /// make way, and the API cap is never crossed.
    #[tokio::test]
    async fn adapt_images_moves_the_prefix_once_per_step() {
        const LAST_TOTAL: usize = MAX_IMAGES + 2 * IMAGE_EVICTION_STEP + 1;
        let model = clamp_test_model(anthropic_spec());
        let images: Vec<ContentBlock> = (1..=LAST_TOTAL).map(png_block).collect();
        let wire = |blocks: &[ContentBlock]| serde_json::to_value(blocks).unwrap();
        let mut before = adapt(&model, images[..MAX_IMAGES].to_vec()).await;
        let mut last_move: Option<usize> = None;
        for total in MAX_IMAGES + 1..=LAST_TOTAL {
            let after = adapt(&model, images[..total].to_vec()).await;
            let kept = image_count(&after);
            assert!(kept <= MAX_IMAGES, "{kept} images sent");
            assert!(
                kept > MAX_IMAGES - IMAGE_EVICTION_STEP,
                "{kept} of {total} images kept"
            );
            assert!(
                after[..total - kept].iter().all(
                    |b| matches!(b, ContentBlock::Text { text } if text == IMAGE_EVICTED_NOTE)
                ),
                "the oldest images are the ones that make way"
            );
            if wire(&after[..total - 1]) != wire(&before) {
                assert!(
                    last_move.is_none_or(|at| total - at >= IMAGE_EVICTION_STEP),
                    "prefix moved at image {total}, last moved at {last_move:?}"
                );
                last_move = Some(total);
            }
            before = after;
        }
    }

    /// Readability must not decide what is evicted: an unreadable image that
    /// freed its slot would pull an evicted one back in, editing an early
    /// message outside the step schedule.
    #[tokio::test]
    async fn adapt_images_evicts_the_same_images_whatever_decodes() {
        let model = clamp_test_model(anthropic_spec());
        let readable: Vec<ContentBlock> = (1..=MAX_IMAGES + 1).map(png_block).collect();
        let mut content = readable.clone();
        content[MAX_IMAGES] = unreadable_block();
        let evicted = |blocks: &[ContentBlock]| -> Vec<usize> {
            blocks
                .iter()
                .enumerate()
                .filter(
                    |(_, b)| matches!(b, ContentBlock::Text { text } if text == IMAGE_EVICTED_NOTE),
                )
                .map(|(i, _)| i)
                .collect()
        };
        let blocks = adapt(&model, content).await;
        assert_eq!(evicted(&blocks), evicted(&adapt(&model, readable).await));
        assert!(
            matches!(&blocks[MAX_IMAGES], ContentBlock::Text { text } if text == IMAGE_UNUSABLE_NOTE)
        );
    }

    #[tokio::test]
    async fn adapt_images_replaces_blocks_for_text_only_model() {
        let mut model = clamp_test_model(anthropic_spec());
        model.supports_vision_override = Some(false);
        let tool_result = ContentBlock::tool_result("t1", "[image: pic.png 1KB]", false);
        let blocks = adapt(&model, vec![tool_result, unreadable_block()]).await;
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], ContentBlock::ToolResult { .. }));
        assert!(matches!(&blocks[1], ContentBlock::Text { text } if text == IMAGE_OMITTED_NOTE));
    }

    #[tokio::test]
    async fn a_refused_image_is_withheld_from_that_model_only() {
        const OTHER_MODEL: &str = "claude-other";
        let model = clamp_test_model(anthropic_spec());
        let mut other = model.clone();
        other.id = OTHER_MODEL.into();
        let content = vec![png_block(32)];
        let messages = vec![user_with(vec![content[0].clone()])];

        assert_eq!(refuse_sent_images(&model, &messages), 1);
        assert_eq!(
            refuse_sent_images(&model, &messages),
            0,
            "a withheld image did not go out, so it cannot be blamed again"
        );
        assert!(matches!(
            adapt(&model, content.clone()).await.as_slice(),
            [ContentBlock::Text { text }] if text == IMAGE_REFUSED_NOTE
        ));
        assert_eq!(image_count(&adapt(&other, content.clone()).await), 1);

        assert_eq!(forgive_refused_images(&model, &messages), 1);
        assert_eq!(image_count(&adapt(&model, content).await), 1);
    }

    #[test_case(true,  false, false, 1 ; "new")]
    #[test_case(false, false, false, 0 ; "text_only_model")]
    #[test_case(true,  true,  false, 0 ; "undecodable")]
    #[test_case(true,  false, true,  0 ; "taken_before")]
    #[tokio::test]
    async fn only_a_new_image_that_went_out_is_blamed(
        vision: bool,
        undecodable: bool,
        taken_before: bool,
        blamed: usize,
    ) {
        let mut model = clamp_test_model(anthropic_spec());
        model.supports_vision_override = Some(vision);
        let block = if undecodable {
            unreadable_block()
        } else {
            png_block(32)
        };
        let messages = vec![user_with(vec![block])];
        adapt_images_for_model(&model, &messages).await;
        if taken_before {
            accept_sent_images(&model, &messages);
        }
        assert_eq!(refuse_sent_images(&model, &messages), blamed);
    }

    #[tokio::test]
    async fn the_images_since_the_last_reply_are_blamed_first() {
        let model = clamp_test_model(anthropic_spec());
        let messages = vec![
            user_with(vec![png_block(32)]),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: "ok".into() }],
                ..Default::default()
            },
            user_with(vec![png_block(32)]),
        ];
        adapt_images_for_model(&model, &messages).await;

        assert_eq!(refuse_sent_images(&model, &messages), 1);
        let next = adapt_images_for_model(&model, &messages).await;
        assert_eq!(image_count(&next[0].content), 1);
        assert_eq!(image_count(&next[2].content), 0);

        assert_eq!(refuse_sent_images(&model, &messages), 1);
        let next = adapt_images_for_model(&model, &messages).await;
        assert_eq!(image_count(&next[0].content), 0);
    }

    fn image_block_source(wire: &[u8]) -> ImageSource {
        match serde_json::from_slice(wire).unwrap() {
            ContentBlock::Image { source } => source,
            other => panic!("expected an image, got {other:?}"),
        }
    }

    fn image_source_from_reader(wire: &[u8]) -> ImageSource {
        serde_json::from_reader(wire).unwrap()
    }

    /// A block borrows the payload from its buffered `Value`, while a reader
    /// cannot lend strings at all. Both must yield the same image.
    #[test_case(json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": INTERNED_DATA } }), image_block_source ; "block_borrowed_from_value")]
    #[test_case(json!({ "type": "base64", "media_type": "image/png", "data": INTERNED_DATA }), image_source_from_reader ; "source_owned_from_reader")]
    fn image_source_deserializes_borrowed_or_owned(stored: Value, read: fn(&[u8]) -> ImageSource) {
        let source = read(stored.to_string().as_bytes());
        assert_eq!(source.media_type, ImageMediaType::Png);
        assert_eq!(&*source.data, INTERNED_DATA);
    }

    /// The payloads a session repeats across records collapse to one
    /// allocation, and only while a load is in flight.
    #[test]
    fn image_source_deserialize_shares_identical_payloads_within_a_load() {
        let wire = |data: &str| json!({"media_type": "image/png", "data": data}).to_string();
        let read = |data: &str| serde_json::from_str::<ImageSource>(&wire(data)).unwrap();

        let (first, other) = {
            let _scope = intern::Scope::enter();
            let first = read(INTERNED_DATA);
            assert!(Arc::ptr_eq(&first.data, &read(INTERNED_DATA).data));
            (first, read(OTHER_DATA))
        };

        assert!(!Arc::ptr_eq(&first.data, &other.data));
        assert_eq!(&*first.data, INTERNED_DATA);
        assert!(!Arc::ptr_eq(&first.data, &read(INTERNED_DATA).data));
    }

    use Effort::{High, Low, Max, Medium, Minimal, XHigh};

    /// `max_output_tokens: 8192`, so `max_thinking_budget()` is 4096.
    fn thinking_model(id: &str) -> crate::model::Model {
        crate::model::Model {
            id: id.into(),
            ..clamp_test_model(anthropic_spec())
        }
    }

    fn native_thinking_model(id: &str, fields: Value) -> crate::model::Model {
        let mut model = thinking_model(id);
        model.provider = Arc::from("llama-cpp");
        model.thinking_fields = Some(Box::new(serde_json::from_value(fields).unwrap()));
        model
    }

    fn native_effort_model() -> crate::model::Model {
        native_thinking_model(
            "local-model",
            json!({
                "off": {"reasoning_effort": "none"},
                "adaptive": {"reasoning_effort": "medium"},
                "low": {"reasoning_effort": "low"},
                "medium": {"reasoning_effort": "medium"},
                "xhigh": {"reasoning_effort": "xhigh"}
            }),
        )
    }

    /// `Effort::snap` walks `supported` expecting it sorted.
    #[test]
    fn every_dialect_is_well_formed_and_named() {
        for name in dialect::NAMES {
            let d = dialect::by_name(name).expect(UNKNOWN_DIALECT);
            assert!(!d.supported.is_empty(), "{name} supports nothing");
            for pair in d.supported.windows(2) {
                assert!(pair[0] < pair[1], "{name} is not strictly ascending");
            }
            if let Some(adaptive) = d.adaptive {
                let supported = d.supported.contains(&adaptive);
                assert!(supported, "{name} adaptive is not a supported level");
            }
            assert_eq!(d.name, Some(*name));
        }
    }

    #[test_case(ThinkingConfig::Off, "claude-opus-4-5", json!({}) ; "off")]
    #[test_case(ThinkingConfig::Adaptive, "claude-opus-4-5", json!({"thinking": {"type": "adaptive"}}) ; "adaptive")]
    #[test_case(ThinkingConfig::Budget(2048), "claude-opus-4-5", json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}) ; "budget_legacy_in_range")]
    #[test_case(ThinkingConfig::Budget(10000), "claude-opus-4-5", json!({"thinking": {"type": "enabled", "budget_tokens": 4096}}) ; "budget_legacy_clamped_to_max")]
    #[test_case(ThinkingConfig::Budget(10000), "claude-sonnet-4-6", json!({"thinking": {"type": "enabled", "budget_tokens": 4096}}) ; "budget_legacy_sonnet")]
    #[test_case(ThinkingConfig::Budget(10000), "claude-opus-4-6", json!({"thinking": {"type": "enabled", "budget_tokens": 4096}}) ; "budget_legacy_opus_4_6")]
    #[test_case(ThinkingConfig::Off, "claude-opus-4-7", json!({}) ; "off_adaptive_model")]
    #[test_case(ThinkingConfig::Adaptive, "claude-opus-4-7", json!({"thinking": {"type": "adaptive", "display": "summarized"}}) ; "adaptive_adaptive_model")]
    #[test_case(ThinkingConfig::Budget(10000), "claude-opus-4-7", json!({"thinking": {"type": "adaptive", "display": "summarized"}, "output_config": {"effort": "max"}}) ; "budget_adaptive_opus_4_7")]
    #[test_case(ThinkingConfig::Effort(Low), "claude-opus-4-7", json!({"thinking": {"type": "adaptive", "display": "summarized"}, "output_config": {"effort": "low"}}) ; "effort_low_passthrough")]
    #[test_case(ThinkingConfig::Budget(10000), "claude-sonnet-5", json!({"thinking": {"type": "adaptive", "display": "summarized"}, "output_config": {"effort": "max"}}) ; "budget_adaptive_sonnet_5")]
    #[test_case(ThinkingConfig::Effort(Max), "claude-opus-5.5", json!({"thinking": {"type": "adaptive", "display": "summarized"}, "output_config": {"effort": "max"}}) ; "effort_max_passthrough")]
    #[test_case(ThinkingConfig::ProviderDefault, "claude-opus-4-5", json!({"thinking": {"type": "adaptive"}}) ; "default_asks_for_adaptive")]
    #[test_case(ThinkingConfig::ProviderDefault, "claude-opus-4-7", json!({"thinking": {"type": "adaptive", "display": "summarized"}}) ; "default_on_an_adaptive_model")]
    fn thinking_apply_to_body(config: ThinkingConfig, model_id: &str, expected: Value) {
        let mut body = json!({});
        config.apply_to_body(
            &mut body,
            &thinking_model(model_id),
            ThinkingDisplay::Summarized,
        );
        assert_eq!(body, expected);
    }

    #[test_case("claude-opus-4-7", Some(("opus", (4, 7))) ; "anthropic")]
    #[test_case("claude-opus-4.7", Some(("opus", (4, 7))) ; "copilot_dotted")]
    #[test_case("claude-opus-5-1m", Some(("opus", (5, 0))) ; "long_context_suffix")]
    #[test_case("anthropic/claude-opus-4-7", Some(("opus", (4, 7))) ; "gateway_prefix")]
    #[test_case("anthropic/claude-opus-5:thinking", Some(("opus", (5, 0))) ; "openrouter_variant")]
    #[test_case("anthropic.claude-opus-5-5", Some(("opus", (5, 5))) ; "bedrock")]
    #[test_case("us.anthropic.claude-sonnet-5-v1:0", Some(("sonnet", (5, 0))) ; "bedrock_region")]
    #[test_case("claude-opus-4-8@20260101", Some(("opus", (4, 8))) ; "vertex_snapshot")]
    #[test_case("claude-opus-4-20250514", Some(("opus", (4, 0))) ; "date_is_not_a_minor")]
    #[test_case("claude-3-5-sonnet-20241022", None ; "legacy_version_first")]
    #[test_case("gpt-5", None ; "not_claude")]
    fn claude_version_parses(model_id: &str, expected: Option<(&str, (u32, u32))>) {
        assert_eq!(claude_version(model_id), expected);
    }

    #[test_case("claude-opus-5-5", ThinkingDisplay::Updates ; "first_version")]
    #[test_case("claude-opus-6", ThinkingDisplay::Updates ; "later_version")]
    #[test_case("claude-opus-5", ThinkingDisplay::Summarized ; "earlier_version")]
    #[test_case("claude-haiku-5-5", ThinkingDisplay::Summarized ; "family_without_updates")]
    #[test_case("gpt-5", ThinkingDisplay::Summarized ; "not_claude")]
    fn request_options_clamped_display(model_id: &str, expected: ThinkingDisplay) {
        let opts = RequestOptions {
            display: ThinkingDisplay::Updates,
            ..Default::default()
        };
        assert_eq!(opts.clamped(&thinking_model(model_id)).display, expected);
    }

    const TRIMMED_TURN: u32 = 8_192;
    const REWRITTEN_CAP: u32 = 131_072;

    /// Providers that resolve limits per request rewrite `max_output_tokens`
    /// after the agent sized the turn (catalog, opencode). Cutting the budget
    /// to what the `max_tokens` on the wire can house means no rewrite leaves a
    /// request asking to think for longer than it may answer, which Anthropic
    /// refuses outright and every other dialect answers with nothing but
    /// thinking.
    #[test_case(ThinkingConfig::Effort(Max) ; "the_top_effort_level")]
    #[test_case(ThinkingConfig::Effort(Minimal) ; "the_lowest")]
    #[test_case(ThinkingConfig::Budget(LARGE_BUDGET) ; "an_explicit_budget")]
    fn a_provider_that_rewrites_the_output_cap_cannot_unbound_the_thinking(config: ThinkingConfig) {
        let model = crate::model::Model {
            turn_output_tokens: Some(TRIMMED_TURN),
            max_output_tokens: Some(REWRITTEN_CAP),
            ..thinking_model("claude-sonnet-4-20250514")
        };
        let budget = config.request_thinking(&model).expect("a budget is sent");

        assert!(
            budget * 2 <= TRIMMED_TURN,
            "{budget} thinking tokens under a {TRIMMED_TURN} token cap"
        );
    }

    #[test_case(&dialect::STANDARD, ThinkingConfig::Off,             None            ; "standard_off_noop")]
    #[test_case(&dialect::STANDARD, ThinkingConfig::Adaptive,        Some("medium")  ; "standard_adaptive")]
    #[test_case(&dialect::STANDARD, ThinkingConfig::Effort(Minimal), Some("minimal") ; "standard_minimal_passthrough")]
    #[test_case(&dialect::STANDARD, ThinkingConfig::Effort(Max),     Some("high")    ; "standard_max_snaps_down")]
    #[test_case(&dialect::STANDARD, ThinkingConfig::Budget(1024),    Some("medium")  ; "standard_quarter_budget")]
    #[test_case(&dialect::CODEX, ThinkingConfig::Adaptive,        Some("medium") ; "codex_adaptive")]
    #[test_case(&dialect::CODEX, ThinkingConfig::Effort(Minimal), Some("low")    ; "codex_minimal_snaps_up")]
    #[test_case(&dialect::CODEX, ThinkingConfig::Effort(Max),     Some("xhigh")  ; "codex_max_snaps_down")]
    #[test_case(&dialect::CODING_PLAN, ThinkingConfig::Effort(Minimal), Some("minimal") ; "coding_plan_minimal_passthrough")]
    #[test_case(&dialect::CODING_PLAN, ThinkingConfig::Effort(Max),     Some("xhigh")   ; "coding_plan_max_snaps_down")]
    #[test_case(&dialect::CODING_PLAN, ThinkingConfig::Off,             Some("none")    ; "coding_plan_off")]
    #[test_case(&dialect::GPT_5_6, ThinkingConfig::Off,                 Some("none")    ; "gpt_5_6_off")]
    #[test_case(&dialect::PREFER_HIGH, ThinkingConfig::Adaptive,        Some("high") ; "prefer_high_adaptive")]
    #[test_case(&dialect::HIGH_ONLY, ThinkingConfig::Adaptive,        Some("high") ; "high_only_adaptive")]
    #[test_case(&dialect::HIGH_ONLY, ThinkingConfig::Effort(Minimal), Some("high") ; "high_only_minimal")]
    #[test_case(&dialect::GLM, ThinkingConfig::Off,          Some("none")  ; "glm_off_explicit_none")]
    #[test_case(&dialect::GLM, ThinkingConfig::Adaptive,     Some("high")  ; "glm_adaptive")]
    #[test_case(&dialect::GLM, ThinkingConfig::Effort(Max),  Some("xhigh") ; "glm_max_snaps_to_xhigh")]
    #[test_case(&dialect::DEEPSEEK, ThinkingConfig::Adaptive,        None        ; "deepseek_adaptive_uses_api_default")]
    #[test_case(&dialect::DEEPSEEK, ThinkingConfig::Effort(Minimal), Some("max") ; "deepseek_minimal")]
    #[test_case(&dialect::ANTHROPIC_ADAPTIVE, ThinkingConfig::Adaptive,      None         ; "anthropic_adaptive_is_native")]
    #[test_case(&dialect::ANTHROPIC_ADAPTIVE, ThinkingConfig::Effort(XHigh), Some("xhigh") ; "anthropic_xhigh_passthrough")]
    #[test_case(&dialect::ANTHROPIC_ADAPTIVE, ThinkingConfig::Effort(Minimal), Some("low") ; "anthropic_minimal_snaps_up")]
    #[test_case(&dialect::TENSORX, ThinkingConfig::Off,             Some("none") ; "tensorx_off_explicit_none")]
    #[test_case(&dialect::OLLAMA, ThinkingConfig::Off,             Some("none")   ; "ollama_off_explicit_none")]
    #[test_case(&dialect::OLLAMA, ThinkingConfig::Adaptive,        Some("medium") ; "ollama_adaptive")]
    #[test_case(&dialect::OLLAMA, ThinkingConfig::Effort(Minimal), Some("low")    ; "ollama_minimal_snaps_up")]
    #[test_case(&dialect::OLLAMA, ThinkingConfig::Effort(Max),     Some("high")   ; "ollama_max_snaps_down")]
    #[test_case(&dialect::OLLAMA, ThinkingConfig::ProviderDefault,         None            ; "default_sends_no_field")]
    #[test_case(&dialect::PREFER_HIGH, ThinkingConfig::ProviderDefault,    None            ; "default_sends_no_field_on_chat")]
    fn thinking_apply_reasoning_effort(
        dialect: &EffortDialect,
        config: ThinkingConfig,
        expected: Option<&str>,
    ) {
        let mut body = json!({"model": "test"});
        config.apply_reasoning_effort(&mut body, dialect, &thinking_model("test-model"));
        match expected {
            Some(e) => assert_eq!(body["reasoning_effort"], e),
            None => assert!(body.get("reasoning_effort").is_none()),
        }
    }

    /// The model spells out `high` and nothing else. That one wins, and every
    /// other mode has to come from the fallback, or ollama keeps reasoning
    /// after the user turned thinking off. A generic gateway has no dialect to
    /// guess at, so there it stays quiet.
    #[test_case(ThinkingConfig::Effort(High), DIALECT, json!({"reasoning_effort": "xhigh"}) ; "declared_mode_uses_its_fragment")]
    #[test_case(ThinkingConfig::Off, DIALECT, json!({"reasoning_effort": "none"}) ; "unspelled_mode_falls_back_to_the_dialect")]
    #[test_case(ThinkingConfig::Off, ThinkingFallback::None, json!({}) ; "unspelled_mode_stays_quiet_without_one")]
    #[test_case(ThinkingConfig::ProviderDefault, DIALECT, json!({}) ; "default_outranks_the_dialect")]
    #[test_case(ThinkingConfig::ProviderDefault, ThinkingFallback::BudgetField, json!({}) ; "default_outranks_the_budget_field")]
    fn thinking_fields_come_first(
        thinking: ThinkingConfig,
        fallback: ThinkingFallback,
        expected: Value,
    ) {
        let model =
            native_thinking_model("partial", json!({"high": {"reasoning_effort": "xhigh"}}));
        let mut body = json!({});
        thinking.apply_thinking(&mut body, &model, fallback);
        assert_eq!(body, expected);
    }

    /// Ollama turns thinking on by itself, so "off" has to be said out loud,
    /// but only to models that can think: the rest reject the field.
    #[test_case(Support::Yes, json!({"reasoning_effort": "none"}) ; "capable_model_is_told_to_stop")]
    #[test_case(Support::No, json!({}) ; "model_that_cannot_think_is_left_alone")]
    fn dialect_fallback_follows_thinking_support(support: Support, expected: Value) {
        let mut model = thinking_model("ollama-model");
        model.thinking_override = Some(support);
        let mut body = json!({});
        ThinkingConfig::Off.apply_thinking(&mut body, &model, DIALECT);
        assert_eq!(body, expected);
    }

    /// `default` states no level, so the model's rules leave it alone and the
    /// badge keeps its word instead of guessing what the provider will make of
    /// a request with no field in it.
    #[test]
    fn default_states_no_level_and_keeps_its_word() {
        let model = thinking_model("claude-opus-4-5");
        assert!(!ThinkingConfig::ProviderDefault.is_enabled());
        assert_eq!(
            ThinkingConfig::ProviderDefault.clamped(&model),
            ThinkingConfig::ProviderDefault
        );
        assert_eq!(
            ThinkingConfig::ProviderDefault.shown(&model),
            ThinkingConfig::ProviderDefault
        );
        assert_eq!(
            ThinkingConfig::ProviderDefault.status_label().as_deref(),
            Some("default")
        );
    }

    #[test]
    fn default_on_a_model_that_cannot_think_is_off() {
        let mut model = thinking_model("no-think");
        model.thinking_override = Some(Support::No);
        assert_eq!(
            ThinkingConfig::ProviderDefault.clamped(&model),
            ThinkingConfig::Off
        );
    }

    /// The rewrite follows what the endpoint does with a request that has no
    /// reasoning field in it, not the slug: an endpoint that applies its own
    /// level leaves the mode alone.
    #[test_case("anthropic", ThinkingConfig::Adaptive ; "a_wire_that_reads_it_as_off")]
    #[test_case("openai", ThinkingConfig::ProviderDefault ; "a_wire_that_applies_its_own_level")]
    fn default_is_rewritten_only_where_omission_is_off(provider: &str, expected: ThinkingConfig) {
        let model = Model {
            provider: Arc::from(provider),
            ..thinking_model("claude-opus-4-5")
        };
        assert_eq!(
            ThinkingConfig::ProviderDefault.omission_is_off(&model),
            expected
        );
    }

    fn discovered_ollama(model_id: &str, supported: &[Effort], send_off: bool) -> Model {
        use crate::model::{ModelEffort, ModelInfo};

        crate::model_registry::set_known_models(
            "ollama",
            vec![ModelInfo {
                supports_thinking: Some(true),
                effort: Some(ModelEffort {
                    supported: supported.to_vec(),
                    send_off: Some(send_off),
                }),
                ..ModelInfo::id_only(model_id.into())
            }],
        );
        Model::from_spec(&format!("ollama/{model_id}")).unwrap()
    }

    /// The badge has to name what goes out, or a level the model does not
    /// take would show as itself while another one is sent.
    #[test_case(&[Low, Medium, High, XHigh] ; "named_levels")]
    #[test_case(&[Medium] ; "toggle")]
    fn ollama_shows_the_level_on_the_wire(supported: &[Effort]) {
        let model = discovered_ollama("badge", supported, true);

        for choice in Effort::ALL
            .map(ThinkingConfig::Effort)
            .into_iter()
            .chain([ThinkingConfig::Adaptive])
        {
            let mut body = json!({});
            choice.apply_thinking(&mut body, &model, DIALECT);
            let shown = choice.shown(&model).level().map(Effort::as_str);
            assert_eq!(body["reasoning_effort"].as_str(), shown, "{choice:?}");
        }
    }

    /// A model that cannot stop thinking gets nothing for off, rather than a
    /// "none" it would ignore.
    #[test_case(true, json!({"reasoning_effort": "none"}) ; "can_turn_off")]
    #[test_case(false, json!({}) ; "cannot_turn_off")]
    fn ollama_off_follows_discovery(send_off: bool, expected: Value) {
        let model = discovered_ollama("off", &[Low, Medium, High], send_off);
        let mut body = json!({});
        ThinkingConfig::Off.apply_thinking(&mut body, &model, DIALECT);
        assert_eq!(body, expected);
    }

    /// The badge reads as whatever the session is set to, and stays quiet when
    /// thinking is off.
    #[test_case(ThinkingConfig::Off, None ; "off_shows_no_badge")]
    #[test_case(ThinkingConfig::Adaptive, Some("adaptive") ; "adaptive")]
    #[test_case(ThinkingConfig::Effort(High), Some("high") ; "effort_names_the_level")]
    #[test_case(ThinkingConfig::Budget(8192), Some("8192 tokens") ; "budget_keeps_its_unit")]
    fn thinking_status_label(config: ThinkingConfig, expected: Option<&str>) {
        assert_eq!(config.status_label().as_deref(), expected);
    }

    #[test_case(ThinkingConfig::Off,             Some(4096), Budgeted::Off            ; "off")]
    #[test_case(ThinkingConfig::Adaptive,        Some(4096), Budgeted::Adaptive       ; "adaptive")]
    #[test_case(ThinkingConfig::Effort(Max),     Some(4096), Budgeted::Tokens(4096)   ; "effort_delegates_to_level_budget")]
    #[test_case(ThinkingConfig::Budget(2048),    Some(4096), Budgeted::Tokens(2048)   ; "budget_in_range")]
    #[test_case(ThinkingConfig::Budget(512),     Some(4096), Budgeted::Tokens(1024)   ; "budget_floored")]
    #[test_case(ThinkingConfig::Budget(10000),   Some(4096), Budgeted::Tokens(4096)   ; "budget_clamped_to_max")]
    #[test_case(ThinkingConfig::Budget(2048),    Some(512),  Budgeted::Tokens(1024)   ; "tiny_max_raised_to_floor")]
    #[test_case(ThinkingConfig::Budget(16384),   None,       Budgeted::Tokens(16384)  ; "unknown_max_passes_budget_through")]
    #[test_case(ThinkingConfig::Budget(512),     None,       Budgeted::Tokens(1024)   ; "unknown_max_still_floors")]
    #[test_case(ThinkingConfig::Effort(Max),     None,       Budgeted::Tokens(32_768) ; "unknown_max_effort_scales_fallback")]
    #[test_case(ThinkingConfig::Effort(Minimal), None,       Budgeted::Tokens(3_276)  ; "unknown_max_minimal_effort")]
    fn thinking_budget_resolver(config: ThinkingConfig, max: Option<u32>, expected: Budgeted) {
        assert_eq!(config.budget(max), expected);
    }

    #[test_case(ThinkingConfig::Off, ThinkingConfig::Effort(Max), ThinkingConfig::Off ; "parent_off_wins_over_any_request")]
    #[test_case(ThinkingConfig::Effort(Max), ThinkingConfig::Off, ThinkingConfig::Off ; "child_may_always_turn_it_off")]
    #[test_case(ThinkingConfig::Adaptive, ThinkingConfig::Off, ThinkingConfig::Off ; "child_off_beats_an_unbounded_parent")]
    #[test_case(ThinkingConfig::Adaptive, ThinkingConfig::Effort(Max), ThinkingConfig::Effort(Max) ; "parent_adaptive_is_not_a_ceiling")]
    #[test_case(ThinkingConfig::Adaptive, ThinkingConfig::Adaptive, ThinkingConfig::Adaptive ; "parent_adaptive_lets_the_child_stay_adaptive")]
    #[test_case(ThinkingConfig::Effort(Minimal), ThinkingConfig::Adaptive, ThinkingConfig::Effort(Minimal) ; "child_adaptive_cannot_escape_a_parent_effort")]
    #[test_case(ThinkingConfig::Effort(Max), ThinkingConfig::Adaptive, ThinkingConfig::Effort(Max) ; "child_adaptive_yields_even_to_the_top_effort")]
    #[test_case(ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Adaptive, ThinkingConfig::Budget(SMALL_BUDGET) ; "child_adaptive_cannot_escape_a_parent_budget")]
    #[test_case(ThinkingConfig::Effort(Low), ThinkingConfig::Effort(Max), ThinkingConfig::Effort(Low) ; "effort_capped_at_parent")]
    #[test_case(ThinkingConfig::Effort(Max), ThinkingConfig::Effort(Low), ThinkingConfig::Effort(Low) ; "effort_lower_child_kept")]
    #[test_case(ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Budget(LARGE_BUDGET), ThinkingConfig::Budget(SMALL_BUDGET) ; "budget_capped_at_parent")]
    #[test_case(ThinkingConfig::Budget(LARGE_BUDGET), ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Budget(SMALL_BUDGET) ; "budget_lower_child_kept")]
    #[test_case(ThinkingConfig::Effort(Minimal), ThinkingConfig::Budget(LARGE_BUDGET), ThinkingConfig::Effort(Minimal) ; "mixed_parent_effort_caps_child_budget")]
    #[test_case(ThinkingConfig::Effort(Max), ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Budget(SMALL_BUDGET) ; "mixed_lower_child_budget_keeps_its_tokens")]
    #[test_case(ThinkingConfig::ProviderDefault, ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Budget(SMALL_BUDGET) ; "a_parent_with_no_opinion_lets_the_child_stand")]
    #[test_case(ThinkingConfig::Effort(High), ThinkingConfig::ProviderDefault, ThinkingConfig::ProviderDefault ; "a_child_with_no_opinion_keeps_it")]
    #[test_case(ThinkingConfig::Off, ThinkingConfig::ProviderDefault, ThinkingConfig::Off ; "a_child_with_no_opinion_yields_to_a_parent_that_is_off")]
    #[test_case(ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Effort(High), ThinkingConfig::Budget(SMALL_BUDGET) ; "mixed_parent_budget_caps_child_effort")]
    #[test_case(ThinkingConfig::Budget(LARGE_BUDGET), ThinkingConfig::Effort(Minimal), ThinkingConfig::Effort(Minimal) ; "mixed_lower_child_effort_keeps_its_level")]
    fn thinking_clamp_to_parent(
        parent: ThinkingConfig,
        child: ThinkingConfig,
        expected: ThinkingConfig,
    ) {
        assert_eq!(child.clamp_to(parent), expected);
    }

    /// Google's own documented ceiling on thinking, which is a capability and
    /// so part of resolving the level.
    const GOOGLE_CAP: u32 = 8192;
    /// Roomy enough that the request ceiling is not what binds.
    const ROOMY_OUTPUT: Option<u32> = Some(65_536);

    #[test_case(ThinkingConfig::Off, "gemini-2.5-pro", ROOMY_OUTPUT, json!({})                                                                  ; "off")]
    #[test_case(ThinkingConfig::Adaptive, "gemini-2.5-pro", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true}}}) ; "adaptive")]
    #[test_case(ThinkingConfig::Budget(4096), "gemini-2.5-pro", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 4096}}}) ; "budget")]
    #[test_case(ThinkingConfig::Budget(10000), "gemini-2.5-pro", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 8192}}}) ; "budget_clamped_to_googles_cap")]
    // Half the `maxOutputTokens` the same request carries, or the answer has
    // nowhere to land.
    #[test_case(ThinkingConfig::Budget(10000), "gemini-2.5-pro", Some(GOOGLE_CAP), json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 4096}}}) ; "budget_cut_to_what_the_request_can_house")]
    #[test_case(ThinkingConfig::Off, "gemini-4-argon", ROOMY_OUTPUT, json!({}) ; "off_level_model")]
    #[test_case(ThinkingConfig::Adaptive, "gemini-4-argon", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true}}}) ; "adaptive_level_model")]
    #[test_case(ThinkingConfig::Effort(Minimal), "gemini-4-argon", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "low"}}}) ; "minimal_snaps_up_to_low_on_level_model")]
    #[test_case(ThinkingConfig::Effort(High), "gemini-4-argon", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "high"}}}) ; "high_level_model")]
    #[test_case(ThinkingConfig::Effort(XHigh), "gemini-3.6-flash", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "high"}}}) ; "xhigh_snaps_down_to_high_on_gemini_3")]
    #[test_case(ThinkingConfig::Budget(32768), "gemini-pro-latest", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "high"}}}) ; "budget_maps_to_level_on_latest_alias")]
    // Leaving the field out here means no thinking at all, so `default` asks
    // for thoughts and lets Gemini pick the depth, which is all `adaptive`
    // sends too.
    #[test_case(ThinkingConfig::ProviderDefault, "gemini-4-argon", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true}}}) ; "default_asks_for_thoughts_without_a_level")]
    #[test_case(ThinkingConfig::ProviderDefault, "gemini-2.5-pro", ROOMY_OUTPUT, json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true}}}) ; "default_on_a_budget_model")]
    fn thinking_apply_google_thinking(
        config: ThinkingConfig,
        model_id: &str,
        max_output_tokens: Option<u32>,
        expected: Value,
    ) {
        let mut body = json!({});
        let model = crate::model::Model {
            max_output_tokens,
            provider: Arc::from(google_spec().slug),
            ..thinking_model(model_id)
        };
        config.apply_google_thinking(&mut body, &model, GOOGLE_CAP);
        assert_eq!(body, expected);
    }

    #[test_case(ThinkingConfig::Off,            0    ; "off")]
    #[test_case(ThinkingConfig::Adaptive,       -1   ; "adaptive")]
    #[test_case(ThinkingConfig::Budget(4096),   4096 ; "budget")]
    #[test_case(ThinkingConfig::Budget(10000),  4096 ; "budget_clamped")]
    fn thinking_apply_budget_field(config: ThinkingConfig, expected: i64) {
        let mut body = json!({});
        config.apply_thinking(
            &mut body,
            &thinking_model("local-model"),
            ThinkingFallback::BudgetField,
        );
        assert_eq!(body["thinking_budget_tokens"], expected);
    }

    #[test_case(ThinkingConfig::Off,           json!({"reasoning_effort": "none"})   ; "off")]
    #[test_case(ThinkingConfig::Adaptive,      json!({"reasoning_effort": "medium"}) ; "adaptive")]
    #[test_case(ThinkingConfig::Effort(Low),   json!({"reasoning_effort": "low"})    ; "low")]
    #[test_case(ThinkingConfig::Effort(High),  json!({"reasoning_effort": "medium"}) ; "undeclared_high_snaps_down")]
    #[test_case(ThinkingConfig::Effort(XHigh), json!({"reasoning_effort": "xhigh"})  ; "xhigh")]
    #[test_case(ThinkingConfig::Budget(4096),  json!({"reasoning_effort": "xhigh"})  ; "numeric_budget_maps_to_declared_level")]
    fn local_native_effort_uses_declared_levels(config: ThinkingConfig, expected: Value) {
        let mut body = json!({});
        config.apply_thinking(
            &mut body,
            &native_effort_model(),
            ThinkingFallback::BudgetField,
        );
        assert_eq!(body, expected);
    }

    #[test_case(ThinkingConfig::Effort(Minimal), ThinkingConfig::Effort(Low) ; "below_lowest")]
    #[test_case(ThinkingConfig::Effort(Low), ThinkingConfig::Effort(Low) ; "declared_level")]
    #[test_case(ThinkingConfig::Effort(High), ThinkingConfig::Effort(Medium) ; "gap_snaps_down")]
    #[test_case(ThinkingConfig::Effort(Max), ThinkingConfig::Effort(XHigh) ; "above_highest")]
    #[test_case(ThinkingConfig::Adaptive, ThinkingConfig::Adaptive ; "adaptive_stays")]
    #[test_case(ThinkingConfig::Off, ThinkingConfig::Off ; "off_stays")]
    #[test_case(ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Effort(Medium) ; "budget_shows_its_native_level")]
    #[test_case(ThinkingConfig::Budget(LARGE_BUDGET), ThinkingConfig::Effort(XHigh) ; "large_budget_shows_highest_native_level")]
    fn shown_native_thinking_matches_the_encoded_level_without_rewriting_intent(
        requested: ThinkingConfig,
        expected: ThinkingConfig,
    ) {
        let model = native_effort_model();
        assert_eq!(requested.clamped(&model), requested);
        assert_eq!(requested.shown(&model), expected);
        let mut original = json!({});
        let mut normalized = json!({});
        requested.apply_thinking(&mut original, &model, ThinkingFallback::BudgetField);
        expected.apply_thinking(&mut normalized, &model, ThinkingFallback::BudgetField);
        assert_eq!(original, normalized);
    }

    #[test_case(Some(8192), SMALL_BUDGET, Medium ; "declared_output_cap")]
    #[test_case(None, SMALL_BUDGET, Low ; "unknown_cap_uses_encoder_fallback")]
    #[test_case(Some(8192), LARGE_BUDGET, XHigh ; "budget_above_cap")]
    fn typed_native_budget_keeps_its_ceiling_but_shows_the_encoded_level(
        max_output_tokens: Option<u32>,
        budget: u32,
        expected: Effort,
    ) {
        let mut model = native_effort_model();
        model.max_output_tokens = max_output_tokens;
        let thinking = ThinkingConfig::Budget(budget);
        assert_eq!(thinking.clamped(&model), thinking);
        assert_eq!(thinking.shown(&model), ThinkingConfig::Effort(expected));
        let mut body = json!({});
        thinking.apply_thinking(&mut body, &model, ThinkingFallback::BudgetField);
        assert_eq!(body, json!({"reasoning_effort": expected.as_str()}));
    }

    #[test]
    fn local_required_thinking_maps_off_to_lowest_native_effort() {
        let mut model = native_effort_model();
        model.thinking_override = Some(Support::Required);
        let thinking = RequestOptions {
            thinking: ThinkingConfig::Off,
            ..Default::default()
        }
        .clamped(&model)
        .thinking;
        assert_eq!(thinking, ThinkingConfig::Effort(Minimal));
        assert_eq!(thinking.shown(&model), ThinkingConfig::Effort(Low));
        let mut body = json!({});
        thinking.apply_thinking(&mut body, &model, ThinkingFallback::BudgetField);
        assert_eq!(body, json!({"reasoning_effort": "low"}));
    }

    #[test_case(ThinkingConfig::Off,          json!({"chat_template_kwargs": {"enable_thinking": false, "keep": 1}}) ; "off")]
    #[test_case(ThinkingConfig::Adaptive,     json!({"chat_template_kwargs": {"enable_thinking": true, "keep": 1}})  ; "adaptive")]
    #[test_case(ThinkingConfig::Effort(High), json!({"chat_template_kwargs": {"enable_thinking": true, "keep": 1}})  ; "effort_without_levels_uses_adaptive")]
    #[test_case(ThinkingConfig::Budget(2048), json!({"chat_template_kwargs": {"enable_thinking": true, "keep": 1}, "thinking_budget_tokens": 2048}) ; "numeric_budget")]
    fn local_native_toggle_merges_into_nested_object(config: ThinkingConfig, expected: Value) {
        let model = native_thinking_model(
            "local-toggle-model",
            json!({
                "off": {"chat_template_kwargs": {"enable_thinking": false}},
                "adaptive": {"chat_template_kwargs": {"enable_thinking": true}}
            }),
        );
        let mut body = json!({"chat_template_kwargs": {"keep": 1}});
        config.apply_thinking(&mut body, &model, ThinkingFallback::BudgetField);
        assert_eq!(body, expected);
    }

    #[test_case("llama-cpp", None, ThinkingConfig::Budget(LARGE_BUDGET), Some(4096) ; "llama_cpp_sends_a_clamped_count")]
    #[test_case("llama-cpp", Some(SMALL_BUDGET), ThinkingConfig::Budget(LARGE_BUDGET), Some(1024) ; "llama_cpp_respects_the_turn_cap")]
    #[test_case("ollama", None, ThinkingConfig::Adaptive, None ; "ollama_sends_only_the_toggle")]
    #[test_case("openai", None, ThinkingConfig::Adaptive, None ; "openai_chat_sends_only_the_toggle")]
    fn toggle_budget_is_shown_only_when_the_adapter_forwards_it(
        provider: &str,
        turn_output_tokens: Option<u32>,
        expected: ThinkingConfig,
        sent_budget: Option<u32>,
    ) {
        let mut model = native_thinking_model(
            "local-toggle-model",
            json!({"adaptive": {"enable_thinking": true}}),
        );
        model.provider = Arc::from(provider);
        model.thinking_override = Some(Support::Yes);
        model.turn_output_tokens = turn_output_tokens;
        let thinking = ThinkingConfig::Budget(LARGE_BUDGET);
        assert_eq!(thinking.clamped(&model), thinking);
        assert_eq!(thinking.shown(&model), expected);
        let (_, fallback) = model.effective_thinking_fields().unwrap();
        let mut body = json!({});
        thinking.apply_thinking(&mut body, &model, fallback);
        let mut expected_body = json!({"enable_thinking": true});
        if let Some(budget) = sent_budget {
            expected_body[LOCAL_BUDGET_FIELD] = json!(budget);
        }
        assert_eq!(body, expected_body);
    }

    #[test_case(Support::Yes, ThinkingConfig::Off, ThinkingConfig::Off ; "optional_off")]
    #[test_case(Support::Required, ThinkingConfig::Off, ThinkingConfig::Adaptive ; "required_off_enables_toggle")]
    #[test_case(Support::Yes, ThinkingConfig::Effort(High), ThinkingConfig::Adaptive ; "effort_uses_toggle")]
    #[test_case(Support::Yes, ThinkingConfig::Adaptive, ThinkingConfig::Adaptive ; "adaptive_stays")]
    #[test_case(Support::Yes, ThinkingConfig::Budget(SMALL_BUDGET), ThinkingConfig::Budget(SMALL_BUDGET) ; "explicit_budget_stays")]
    #[test_case(Support::No, ThinkingConfig::Adaptive, ThinkingConfig::Off ; "unsupported_stays_off")]
    fn shown_toggle_thinking_uses_only_the_declared_modes(
        support: Support,
        requested: ThinkingConfig,
        expected: ThinkingConfig,
    ) {
        let mut model = native_thinking_model(
            "local-toggle-model",
            json!({
                "off": {"enable_thinking": false},
                "adaptive": {"enable_thinking": true}
            }),
        );
        model.thinking_override = Some(support);
        let clamped = requested.clamped(&model);
        assert_eq!(clamped.shown(&model), expected);
    }

    /// A mode the model has no fragment for must still reach the server, so
    /// the budget field takes over instead of the request saying nothing.
    #[test_case(json!({"low": {"reasoning_effort": "low"}}), ThinkingConfig::Off, 0 ; "off_without_off")]
    #[test_case(json!({"adaptive": {"enable_thinking": true}}), ThinkingConfig::Off, 0 ; "toggle_without_off")]
    #[test_case(json!({"off": {"reasoning_effort": "none"}}), ThinkingConfig::Adaptive, -1 ; "adaptive_without_adaptive")]
    #[test_case(json!({"off": {"reasoning_effort": "none"}}), ThinkingConfig::Budget(4096), 4096 ; "budget_without_levels")]
    fn local_native_missing_fragment_falls_back_to_budget(
        fields: Value,
        config: ThinkingConfig,
        expected: i64,
    ) {
        let model = native_thinking_model("local-partial", fields);
        let mut body = json!({});
        config.apply_thinking(&mut body, &model, ThinkingFallback::BudgetField);
        assert_eq!(body, json!({ "thinking_budget_tokens": expected }));
    }

    /// llama.cpp models have no known output window; the budget the user
    /// asked for must reach the server untouched.
    #[test]
    fn local_thinking_unknown_window_passes_budget_through() {
        let mut model = thinking_model("llama-cpp-model");
        model.max_output_tokens = None;
        let mut body = json!({});
        ThinkingConfig::Budget(16_384).apply_thinking(
            &mut body,
            &model,
            ThinkingFallback::BudgetField,
        );
        assert_eq!(body["thinking_budget_tokens"], 16_384);
    }

    fn anthropic_spec() -> &'static crate::spec::ProviderSpec {
        crate::spec::ProviderRegistry::get("anthropic").unwrap()
    }

    fn google_spec() -> &'static crate::spec::ProviderSpec {
        crate::spec::ProviderRegistry::get("google").unwrap()
    }

    fn clamp_test_model(spec: &'static crate::spec::ProviderSpec) -> crate::model::Model {
        crate::model::Model {
            id: "test-model".into(),
            provider: std::sync::Arc::<str>::from(spec.slug),
            tier: crate::model::ModelTier::Medium,
            family: spec.family,
            supports_tool_examples_override: None,
            thinking_override: None,
            supports_vision_override: Some(spec.family.supports_vision()),
            supports_fast_override: None,
            pricing: crate::model::ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: Some(8192),
            turn_output_tokens: None,
            sources: FactSources::default(),
            context_window: 200_000,
            thinking_fields: None,
        }
    }

    #[test_case(None,                    ThinkingConfig::Adaptive, ThinkingConfig::Adaptive        ; "provider_default_keeps")]
    #[test_case(Some(Support::No),       ThinkingConfig::Adaptive, ThinkingConfig::Off             ; "unsupported_clamps_off")]
    #[test_case(Some(Support::Yes),      ThinkingConfig::Off,      ThinkingConfig::Off             ; "supported_keeps_off")]
    #[test_case(Some(Support::Required), ThinkingConfig::Off,      ThinkingConfig::Effort(Minimal) ; "required_raises_off_to_minimal")]
    #[test_case(Some(Support::Required), ThinkingConfig::Adaptive, ThinkingConfig::Adaptive        ; "required_keeps_enabled")]
    fn request_options_clamped_thinking(
        thinking_override: Option<Support>,
        thinking: ThinkingConfig,
        expected: ThinkingConfig,
    ) {
        let mut model = clamp_test_model(anthropic_spec());
        model.thinking_override = thinking_override;
        let opts = RequestOptions {
            thinking,
            ..Default::default()
        };
        assert_eq!(opts.clamped(&model).thinking, expected);
    }

    #[test_case("claude-opus-5.5", ThinkingConfig::Effort(Minimal) ; "copilot_opus_5_5")]
    #[test_case("anthropic.claude-opus-5", ThinkingConfig::Effort(Minimal) ; "bedrock_opus_5")]
    #[test_case("claude-sonnet-5.5", ThinkingConfig::Effort(Minimal) ; "sonnet_5_5")]
    #[test_case("claude-fable-5-1", ThinkingConfig::Effort(Minimal) ; "fable")]
    #[test_case("claude-opus-4.8", ThinkingConfig::Off ; "opus_4_8_turns_it_off")]
    fn off_rises_to_minimal_where_the_model_thinks_by_default(
        model_id: &str,
        expected: ThinkingConfig,
    ) {
        let mut model = thinking_model(model_id);
        model.thinking_override = Some(Support::Yes);

        assert_eq!(ThinkingConfig::Off.clamped(&model), expected);
        assert_eq!(ThinkingConfig::Off.shown(&model), expected);
    }

    #[test]
    fn a_spelled_off_survives_where_the_model_thinks_by_default() {
        let mut model = native_thinking_model(
            "claude-opus-5",
            json!({"off": {"thinking": {"type": "disabled"}}}),
        );
        model.thinking_override = Some(Support::Yes);

        assert_eq!(ThinkingConfig::Off.clamped(&model), ThinkingConfig::Off);
        assert_eq!(ThinkingConfig::Off.shown(&model), ThinkingConfig::Off);
    }

    /// The picker and the status bar read the level, but the session keeps
    /// `Adaptive`: a stored level would cap subagents where `Adaptive` does not.
    #[test_case(ThinkingConfig::Adaptive,    ThinkingConfig::Effort(High) ; "adaptive_reads_as_the_fixed_level")]
    #[test_case(ThinkingConfig::Effort(Low), ThinkingConfig::Effort(Low)  ; "a_named_level_stays")]
    #[test_case(ThinkingConfig::Off,         ThinkingConfig::Off          ; "off_stays")]
    fn shown_resolves_adaptive_without_changing_what_is_stored(
        thinking: ThinkingConfig,
        expected: ThinkingConfig,
    ) {
        let mut model = clamp_test_model(crate::spec::ProviderRegistry::get("xai").unwrap());
        model.thinking_override = Some(Support::Yes);

        assert_eq!(thinking.shown(&model), expected);
        assert_eq!(thinking.clamped(&model), thinking);
    }

    /// A model that spells `adaptive` itself keeps the mode, whatever the
    /// provider's dialect would have sent.
    #[test_case("llama-cpp", json!({"high": {"reasoning_effort": "xhigh"}}), Some(Effort::Medium) ; "unspelled_takes_the_dialect_level")]
    #[test_case("llama-cpp", json!({"adaptive": {"reasoning_effort": "auto"}}), None ; "spelled_stays_adaptive")]
    #[test_case("zai", json!({"adaptive": {"reasoning_effort": "auto"}}), Some(Effort::Medium) ; "inactive_fields_do_not_hide_the_fixed_mode")]
    fn fallback_adaptive_effort_defers_to_the_models_own_fields(
        provider: &str,
        fields: Value,
        expected: Option<Effort>,
    ) {
        let mut model = native_thinking_model("partial", fields);
        model.provider = Arc::from(provider);
        let adaptive =
            |fallback: ThinkingFallback| fallback.sends(&model, ThinkingConfig::Adaptive).level();
        assert_eq!(adaptive(DIALECT), expected);
        assert_eq!(adaptive(ThinkingFallback::None), None);
    }

    #[test_case(None,                           ThinkingConfig::Off      ; "absent_means_off")]
    #[test_case(Some(StoredThinking::Adaptive), ThinkingConfig::Adaptive ; "a_stored_level_carries_over")]
    fn optional_stored_thinking_into_config(
        stored: Option<StoredThinking>,
        expected: ThinkingConfig,
    ) {
        assert_eq!(ThinkingConfig::from(stored), expected);
    }

    #[test]
    fn request_options_clamped_fast_requires_model_support() {
        let model = clamp_test_model(google_spec());
        let opts = RequestOptions {
            thinking: ThinkingConfig::Off,
            fast: true,
            ..Default::default()
        };
        assert!(!opts.clamped(&model).fast);
    }

    #[test_case("",         ThinkingConfig::Off,      Ok(ThinkingConfig::Adaptive)  ; "toggle_on")]
    #[test_case("",         ThinkingConfig::Adaptive, Ok(ThinkingConfig::Off)       ; "toggle_off")]
    #[test_case("off",      ThinkingConfig::Adaptive, Ok(ThinkingConfig::Off)       ; "explicit_off")]
    #[test_case("adaptive", ThinkingConfig::Off,      Ok(ThinkingConfig::Adaptive)  ; "explicit_adaptive")]
    #[test_case("high",     ThinkingConfig::Off,      Ok(ThinkingConfig::Effort(High)) ; "explicit_effort")]
    #[test_case("8192",     ThinkingConfig::Off,      Ok(ThinkingConfig::Budget(8192)) ; "explicit_budget")]
    #[test_case("512",      ThinkingConfig::Off,      Ok(ThinkingConfig::Budget(512)) ; "small_budget")]
    #[test_case("0",        ThinkingConfig::Off,      Err(())                       ; "budget_zero")]
    #[test_case("garbage",  ThinkingConfig::Off,      Err(())                       ; "invalid_input")]
    fn thinking_parse(input: &str, current: ThinkingConfig, expected: Result<ThinkingConfig, ()>) {
        let result = ThinkingConfig::parse(input, current).map_err(|_| ());
        assert_eq!(result, expected);
    }

    #[test_case(ThinkingConfig::Off      ; "off")]
    #[test_case(ThinkingConfig::Adaptive ; "adaptive")]
    #[test_case(ThinkingConfig::Effort(Max) ; "effort")]
    #[test_case(ThinkingConfig::Budget(8192) ; "budget")]
    fn thinking_display_round_trip(config: ThinkingConfig) {
        let s = config.to_string();
        let parsed = ThinkingConfig::parse(&s, ThinkingConfig::Off).unwrap();
        assert_eq!(parsed, config);
    }

    const USAGE_LABEL: &str = "Spend";
    const RESET_MILLIS: u64 = 1_790_812_800_250;

    #[test_case(json!(RESET_MILLIS), Some(RESET_MILLIS) ; "epoch_millis")]
    #[test_case(json!("2026-10-01T02:00:00.25+02:00"), Some(RESET_MILLIS) ; "rfc3339_with_offset_and_fraction")]
    #[test_case(json!("1969-12-31T23:59:59Z"), Some(0) ; "before_the_epoch_clamps")]
    #[test_case(json!("next month"), None ; "not_a_timestamp")]
    #[test_case(Value::Null, None ; "null")]
    fn usage_limit_reset_at_reads_millis_or_rfc3339(reset_at: Value, expected: Option<u64>) {
        let limit: UsageLimit =
            serde_json::from_value(json!({ "label": USAGE_LABEL, "reset_at": reset_at })).unwrap();
        assert_eq!(limit.reset_at, expected);
    }

    #[test]
    fn usage_limit_without_reset_at_has_none() {
        let limit: UsageLimit = serde_json::from_value(json!({ "label": USAGE_LABEL })).unwrap();
        assert_eq!(limit.reset_at, None);
    }
}
