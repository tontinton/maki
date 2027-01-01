use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Instant;

use arc_swap::ArcSwap;
use maki_providers::{
    CompactionMark, ContentBlock, ContextGauge, EMPTY_RESPONSE_MARKER, Message, Model,
    RequestOptions, Role, estimate_message_tokens,
};
use maki_storage::frame::{LiveFacts, StoredFrame};
use maki_storage::id::MakiId;
use maki_storage::now_millis;
use maki_storage::sessions::{SessionTools, TitleSource, next_epoch};
use serde_json::Value;
use strum::Display;
use tracing::warn;

use super::call_ids::CallIds;
use super::frame::{LiveFrame, NewFrame, RunContext, fingerprint};
use crate::mcp::{McpSession, ToolDeferral};
use crate::session::SessionHeader;
use crate::{AgentEvent, AgentMode, EventSender, InputSource};

/// Older sessions carry this one for every cut, whoever made it.
pub const USER_CANCEL_MARKER: &str = "[Cancelled by user]";
const PARENT_CANCEL_MARKER: &str = "[Cancelled by your parent agent or a plugin, not the user]";
/// Without this note a cancelled reply replays in history as a finished
/// turn, and a model resuming its own cut-off text can wedge the session
/// (seen with llama.cpp stuck on an unterminated tool call).
const USER_CUT_REPLY_NOTE: &str = "[Response cut off by user cancel]";
const PARENT_CUT_REPLY_NOTE: &str = "[Response cut off by your parent agent or a plugin]";
pub const UNAVAILABLE_RESULT: &str = "[Tool result not available]";

pub type HistorySnapshot = maki_storage::sessions::HistorySnapshot<Message>;
pub type SharedMessages = Arc<ArcSwap<HistorySnapshot>>;
pub type SharedHeader = Arc<ArcSwap<SessionHeader>>;

/// What `measured`, the size of a prompt carrying `messages`, leaves once
/// they are cut back to the first `keep`. Rewind and fork both size their
/// cut here, so the two never disagree.
///
/// The measure came from the provider, so it also counts the system prompt
/// and the tool schemas, a baseline no estimate sees. Only what the cut
/// drops comes off, or the gauge collapses until the next turn measures it
/// again. An emptied history is a fresh session, baseline included.
pub fn cut_size(messages: &[Message], keep: usize, measured: u32) -> u32 {
    let baseline = measured.saturating_sub(estimate_message_tokens(messages));
    let kept = estimate_message_tokens(&messages[..keep.min(messages.len())]);
    if kept == 0 {
        0
    } else {
        baseline.saturating_add(kept)
    }
}

/// Who cut a turn short or stopped a task. A subagent stopped by its parent
/// should not read that the user changed their mind, so the marker names the
/// right one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Display)]
pub enum Cutter {
    #[default]
    #[strum(serialize = "user")]
    User,
    /// The parent agent (`task_stop`) or a plugin.
    #[strum(serialize = "parent agent")]
    Parent,
}

impl Cutter {
    pub const fn of(source: InputSource) -> Self {
        match source {
            InputSource::Plugin => Self::Parent,
            InputSource::Tui | InputSource::Acp | InputSource::Headless => Self::User,
        }
    }

    pub const fn cancel_marker(self) -> &'static str {
        match self {
            Self::User => USER_CANCEL_MARKER,
            Self::Parent => PARENT_CANCEL_MARKER,
        }
    }

    pub const fn cut_reply_note(self) -> &'static str {
        match self {
            Self::User => USER_CUT_REPLY_NOTE,
            Self::Parent => PARENT_CUT_REPLY_NOTE,
        }
    }
}

struct LiveEntry {
    history: Weak<ArcSwap<HistorySnapshot>>,
    header: Weak<ArcSwap<SessionHeader>>,
    /// One a client set, which whoever publishes the header does not hear of.
    title: Option<String>,
}

impl LiveEntry {
    fn header(&self) -> Option<Arc<SessionHeader>> {
        let mut header = self.header.upgrade()?.load_full();
        if let Some(title) = &self.title {
            Arc::make_mut(&mut header).title.clone_from(title);
        }
        Some(header)
    }
}

/// Weak, so a session that ends takes its transcript with it. The dead entries
/// it leaves behind get swept on the next publish.
static LIVE_HISTORIES: LazyLock<Mutex<HashMap<MakiId, LiveEntry>>> = LazyLock::new(Mutex::default);

fn live_entries() -> MutexGuard<'static, HashMap<MakiId, LiveEntry>> {
    LIVE_HISTORIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The transcript with the session's settings next to it, so a reader answers for a session
/// nothing has saved yet without the disk. A second publish for the same id wins, which is
/// what a session that opens again wants.
pub fn publish_live_session(session: MakiId, mirror: &SharedMessages, header: &SharedHeader) {
    let mut live = live_entries();
    live.retain(|_, entry| entry.history.strong_count() > 0);
    let entry = LiveEntry {
        history: Arc::downgrade(mirror),
        header: Arc::downgrade(header),
        title: None,
    };
    live.insert(session, entry);
}

pub fn live_history(session: MakiId) -> Option<Arc<Vec<Message>>> {
    live_snapshot(session).map(|snapshot| Arc::clone(&snapshot.messages))
}

/// The messages together with the frame they were sent under, for a reader
/// that has to know what the model was told.
pub fn live_snapshot(session: MakiId) -> Option<Arc<HistorySnapshot>> {
    let mirror = live_entries().get(&session)?.history.upgrade()?;
    Some(mirror.load_full())
}

/// A client named the live session, which [`live_header`] says from here on.
pub fn retitle_live(session: MakiId, title: String) {
    if let Some(entry) = live_entries().get_mut(&session) {
        entry.title = Some(title);
    }
}

/// The settings of a live session a headless driver runs.
pub fn live_header(session: MakiId) -> Option<Arc<SessionHeader>> {
    live_entries().get(&session)?.header()
}

/// What the live prompt cache holds: the frame's system, the wire it sent and
/// what the last request carried with them.
pub(crate) struct SentPrefix<'a> {
    pub system: &'a str,
    pub tools: &'a Value,
    pub opts: RequestOptions,
    pub output_budget: u32,
    /// `history[..messages_len]` is what that request carried, so a fork
    /// reads its cache only while it extends exactly that.
    pub messages_len: usize,
    /// When the answered attempt went out: the cache entry it read or wrote
    /// expires from here.
    pub at: Instant,
}

/// The last request answered, held as it went out. [`History::sent_prefix`]
/// compares it with the session at the one place it is read, so no edit has
/// to remember to forget it.
struct SentRequest {
    /// Held, so its identity is the identity of the system prefix.
    frame: Arc<StoredFrame>,
    /// Held, so a wire that grew since is another allocation.
    wire: Arc<Value>,
    model: String,
    /// Moved by every edit that is not an append.
    epoch: u64,
    messages_len: usize,
    /// A fork has to send the same: other thinking settings miss the cache.
    opts: RequestOptions,
    /// The `max_tokens` on the wire, after every clamp and budget retry. It
    /// sets the thinking budget, which is part of the cache key.
    output_budget: u32,
    at: Instant,
}

pub struct History {
    /// The value the mirror publishes, held whole so the two can never
    /// disagree and so a new run can never inherit the last one's epoch.
    snapshot: HistorySnapshot,
    mirror: Option<SharedMessages>,
    /// The in-memory half of `snapshot.frame`. It sits next to the transcript
    /// because messages only make sense under the prefix they were sent with,
    /// and every frontend already keeps a `History` for the whole session.
    live: Option<LiveFrame>,
    sent: Option<SentRequest>,
    /// Hears every change to the messages, once and in order. Set once by
    /// whoever owns the session's history, so what a frontend appends between
    /// runs, like the results that close a dropped run's calls, still reaches
    /// the host, and the channel outlives no session. A run never sets it, and
    /// only names itself in it, see [`Self::report_under`].
    reports: Option<EventSender>,
    /// Next to the messages, since it has to live as long as the conversation
    /// and not one run. See [`Self::with_call_ids`].
    call_ids: CallIds,
    /// Where the current prompt starts. An index held outside would go stale
    /// when a compaction in the middle of the prompt shrinks the transcript.
    prompt_start: usize,
}

impl History {
    pub fn new(messages: Vec<Message>) -> Self {
        let call_ids = CallIds::default();
        call_ids.claim(&messages);
        Self {
            snapshot: HistorySnapshot::new(messages),
            mirror: None,
            live: None,
            sent: None,
            reports: None,
            call_ids,
            prompt_start: 0,
        }
    }

    /// Counts the calls of this history in `used` too, for a subagent the ids
    /// of its session, for a resumed session the ones its stored state uses.
    pub fn with_call_ids(mut self, used: CallIds) -> Self {
        used.claim(self.as_slice());
        self.call_ids = used;
        self
    }

    pub(crate) fn call_ids(&self) -> &CallIds {
        &self.call_ids
    }

    /// Every later change goes to `events` as [`AgentEvent::HistoryAppended`]
    /// or [`AgentEvent::HistoryReplaced`], for as long as this history lives.
    /// Without it the history reports nothing.
    pub fn reporting_to(mut self, events: EventSender) -> Self {
        self.reports = Some(events);
        self
    }

    /// What changes from here on is of run `run_id`, so a frontend can tell
    /// what the run it follows committed from what a cancelled one still does.
    /// A change between two runs goes under the one before it.
    pub(crate) fn report_under(&mut self, run_id: u64) {
        if let Some(reports) = &mut self.reports {
            *reports = reports.with_run_id(run_id);
        }
    }

    /// Call before [`Self::with_mirror`], which publishes.
    pub fn with_frame(mut self, frame: Option<Arc<StoredFrame>>) -> Self {
        self.snapshot.frame = frame;
        self
    }

    /// For a fork: starts under what a live session sends right now, its
    /// `frame` and its whole tool array, `wire`. The fingerprint comes from
    /// `context`, this session's own, so its runs keep the frame like one
    /// they built.
    pub fn with_live_frame(
        mut self,
        frame: &StoredFrame,
        wire: Arc<Value>,
        context: &RunContext,
        mcp: Option<&McpSession>,
        model: &Model,
    ) -> Self {
        let mut stored = frame.clone();
        stored.fingerprint = fingerprint(context, mcp, model);
        self.set_frame(NewFrame {
            stored,
            live: LiveFrame {
                tools: context.tools.clone(),
                wire,
                model: model.spec(),
            },
        });
        self
    }

    pub fn frame(&self) -> Option<&Arc<StoredFrame>> {
        self.snapshot.frame.as_ref()
    }

    pub(crate) fn live_frame(&self) -> Option<&LiveFrame> {
        self.live.as_ref()
    }

    /// What the model holds true: the frame's facts, with what it inherited
    /// from the start of the frame it replaced, and every update in the
    /// transcript applied in order. An update from before the frame was built
    /// still counts, because the model reads it after the prompt. The frame
    /// never folds updates in itself, so cutting one also takes back what it
    /// told.
    pub(crate) fn told(&self) -> Option<LiveFacts> {
        Some(facts_told(self.frame()?, self.as_slice()))
    }

    /// Late MCP tools go into the stored frame too, so a resumed session sends
    /// the exact same array.
    pub(crate) fn append_late_tools(&mut self, mcp: &McpSession, deferral: ToolDeferral) {
        let (Some(live), Some(stored)) = (&mut self.live, &mut self.snapshot.frame) else {
            return;
        };
        let added = live.append_late_tools(mcp, deferral);
        if added.is_empty() {
            return;
        }
        let mut grown = StoredFrame::clone(stored);
        grown.mcp_tools.extend_from_slice(added);
        *stored = Arc::new(grown);
        self.publish();
    }

    pub(crate) fn request_prefix(&self) -> Option<(&str, &Value)> {
        Some((
            self.snapshot.frame.as_ref()?.prefix()?,
            self.live.as_ref()?.wire.as_ref(),
        ))
    }

    /// Call once a request on the live frame is answered, with the
    /// `max_tokens` it was answered under and when that attempt went out.
    pub(crate) fn note_sent(&mut self, opts: RequestOptions, output_budget: u32, at: Instant) {
        let (Some(frame), Some(live)) = (&self.snapshot.frame, &self.live) else {
            return;
        };
        self.sent = Some(SentRequest {
            frame: Arc::clone(frame),
            wire: Arc::clone(&live.wire),
            model: live.model.clone(),
            epoch: self.snapshot.epoch,
            messages_len: self.snapshot.messages.len(),
            opts,
            output_budget,
            at,
        });
    }

    /// What the live prompt cache holds for `model`. `None` before the first
    /// request, or once the frame, the wire, the model or anything but an
    /// append to the transcript changed since.
    pub(crate) fn sent_prefix(&self, model: &Model) -> Option<SentPrefix<'_>> {
        let sent = self.sent.as_ref().filter(|sent| {
            self.frame()
                .is_some_and(|frame| Arc::ptr_eq(&sent.frame, frame))
                && self
                    .live
                    .as_ref()
                    .is_some_and(|live| Arc::ptr_eq(&sent.wire, &live.wire))
                && sent.epoch == self.snapshot.epoch
                && sent.model == model.spec()
        })?;
        Some(SentPrefix {
            system: sent.frame.prefix()?,
            tools: &sent.wire,
            opts: sent.opts,
            output_budget: sent.output_budget,
            messages_len: sent.messages_len,
            at: sent.at,
        })
    }

    /// The head the last compaction wrote, read off its mark: the first
    /// marked message sits at `len - 1`. `None` when no mark is there, or it
    /// no longer sits where its `len` says, as after a cut inside the head.
    pub(crate) fn previous(&self) -> Option<CompactionMark> {
        let (at, mark) = self
            .as_slice()
            .iter()
            .enumerate()
            .find_map(|(at, m)| Some((at, m.compaction.as_ref()?)))?;
        (at + 1 == mark.len).then(|| mark.clone())
    }

    pub(crate) fn adopt_frame(&mut self, live: LiveFrame) {
        self.live = Some(live);
        self.publish();
    }

    /// The fingerprint skips the model, so a kept frame follows a switch here.
    pub(crate) fn refit_live(&mut self, model: &Model) {
        let spec = model.spec();
        if let Some(live) = &mut self.live
            && live.model != spec
        {
            live.model = spec;
            self.publish();
        }
    }

    pub(crate) fn set_frame(&mut self, frame: NewFrame) {
        self.live = Some(frame.live);
        self.snapshot.frame = Some(Arc::new(frame.stored));
        self.publish();
    }

    /// For compaction: installs the rewritten transcript and its new `frame`
    /// in one step and publishes once, so no reader, and no failure after it,
    /// ever sees a transcript without a frame. Context updates go: a fresh
    /// prompt states those changes itself, and under the old text of a fork
    /// the next update tells them again.
    /// Thinking is unbound, as signatures belong to the old prefix, and the
    /// epoch moves, so nothing sent before counts as cached. The last request
    /// goes too, so the old frame and wire it holds are released now.
    pub(crate) fn restart(
        &mut self,
        mut messages: Vec<Message>,
        mut frame: NewFrame,
        prompt_start: usize,
    ) {
        if let Some(replaced) = self.frame() {
            frame.keep_stated_facts(replaced);
        }
        messages.retain(|m| !m.is_context_update());
        unbind_thinking(&mut messages);
        self.prompt_start = prompt_start;
        self.sent = None;
        self.live = Some(frame.live);
        self.snapshot.frame = Some(Arc::new(frame.stored));
        self.replace(messages);
    }

    pub fn restored(mut messages: Vec<Message>) -> Self {
        sanitize_restored(&mut messages);
        Self::new(messages)
    }

    pub fn with_mirror(mut self, mirror: SharedMessages) -> Self {
        self.mirror = Some(mirror);
        self.publish();
        self
    }

    pub fn as_slice(&self) -> &[Message] {
        &self.snapshot.messages
    }

    /// Whatever lands from here on belongs to a new prompt.
    pub fn start_prompt(&mut self) {
        self.prompt_start = self.len();
    }

    /// What landed since [`Self::start_prompt`] and is still in the
    /// transcript. [`Self::truncate`] and [`Self::replace`] can cut below the
    /// start, so it is clamped.
    pub fn since_prompt(&self) -> &[Message] {
        &self.as_slice()[self.prompt_start.min(self.len())..]
    }

    pub(crate) fn snapshot(&self) -> &HistorySnapshot {
        &self.snapshot
    }

    /// Call before pushing a message a layer kept. Only the message that
    /// names the session counts, and its typed text only when the kept text
    /// still holds it whole, as with context a layer wrapped around it. A
    /// layer that dropped or redacted the text may have kept a secret out,
    /// so the title then comes from what it kept.
    pub(crate) fn offer_title_source(&mut self, typed: &str, kept: &str) {
        if self
            .as_slice()
            .iter()
            .any(|m| m.first_user_text().is_some())
        {
            return;
        }
        let typed = typed.trim();
        self.snapshot.title_source =
            (!typed.is_empty() && kept.contains(typed)).then(|| Arc::from(typed));
    }

    pub fn push(&mut self, msg: Message) {
        self.edit(|msgs| msgs.push(stamp_new(msg)));
    }

    /// A run future that gets dropped never reaches its cancel path, so the tool
    /// calls it already recorded stay open. Closing them is an append, which
    /// keeps the prefix and any thinking bound to it valid.
    pub fn close_dangling_tool_calls(&mut self, note: &str) {
        if let Some(results) = dangling_results(self.as_slice(), note) {
            self.push(results);
        }
    }

    pub fn len(&self) -> usize {
        self.snapshot.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot.messages.is_empty()
    }

    /// Skips system padding so repeated nudges cannot push tool results
    /// out of the window.
    pub fn has_recent_tool_results(&self, depth: usize) -> bool {
        self.as_slice()
            .iter()
            .rev()
            .filter(|m| !is_system_padding(m))
            .take(depth)
            .any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            })
    }

    /// Reads the padding tail instead of keeping a counter, so any real
    /// message resets the nudge budget on its own.
    pub fn recent_nudges(&self) -> u32 {
        self.as_slice()
            .iter()
            .rev()
            .take_while(|m| is_system_padding(m))
            .filter(|m| is_empty_marker(m))
            .count() as u32
    }

    pub fn replace(&mut self, messages: Vec<Message>) {
        self.rewrite(|msgs| *msgs = messages);
    }

    pub fn truncate(&mut self, len: usize) {
        self.rewrite(|msgs| msgs.truncate(len));
    }

    /// How many messages [`Self::rewind`] keeps, `None` when it cuts nothing.
    pub(crate) fn kept_through(&self, through: Option<&str>) -> Option<usize> {
        let Some(id) = through else {
            return Some(0);
        };
        let mut names = self.as_slice().iter().map(|m| m.message_id.as_deref());
        names.position(|name| name == Some(id)).map(|last| last + 1)
    }

    /// A rewind: keeps the messages through the one named `through`, none
    /// when `None`, and leaves `gauge` at what they measure, see
    /// [`cut_size`]. Reported as [`AgentEvent::HistoryCut`]. `false`, with
    /// nothing changed, when no message carries that id, as after a
    /// compaction that landed since the cut was asked for.
    pub fn rewind(&mut self, through: Option<&str>, gauge: &mut ContextGauge) -> bool {
        let Some(keep) = self.kept_through(through) else {
            return false;
        };
        let context_size = cut_size(self.as_slice(), keep, gauge.size());
        *gauge = ContextGauge::restored(context_size);
        let cut = AgentEvent::HistoryCut {
            keep_through: through.map(str::to_owned),
            context_size,
        };
        self.rewrite_reporting(|msgs| msgs.truncate(keep), cut);
        true
    }

    /// Drops every thinking block and thought signature, the one edit that
    /// leaves later ones valid whatever moved under them. Returns how many
    /// thinking blocks went. With none, signatures stay too: no provider that
    /// binds thinking is sent them, so stripping only those would replay the
    /// same failing request.
    pub(crate) fn strip_thinking(&mut self) -> usize {
        let thinking = self
            .as_slice()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|b| b.is_thinking())
            .count();
        if thinking > 0 {
            self.rewrite(|msgs| strip_thinking(msgs));
        }
        thinking
    }

    /// Every signature is bound to the prefix it was written under, so a new
    /// frame voids them all. The reasoning text stays for the transcript, and
    /// a provider that needs a signature leaves unsigned thinking out.
    pub(crate) fn unbind_thinking(&mut self) {
        if self
            .as_slice()
            .iter()
            .flat_map(|m| m.content.iter())
            .any(is_bound)
        {
            self.rewrite(|msgs| unbind_thinking(msgs));
        }
    }

    pub fn into_vec(self) -> Vec<Message> {
        Arc::unwrap_or_clone(self.snapshot.messages)
    }

    /// An append: whatever a consumer already holds of the list stays good,
    /// so it only hears the new messages.
    fn edit(&mut self, f: impl FnOnce(&mut Vec<Message>)) {
        let old_len = self.len();
        self.change(old_len, f);
        if let Some(reports) = &self.reports {
            for message in self.as_slice().iter().skip(old_len) {
                reports.try_send(AgentEvent::HistoryAppended {
                    message: Box::new(message.clone()),
                });
            }
        }
    }

    /// Any other change, so a consumer has to start the list over.
    fn rewrite(&mut self, f: impl FnOnce(&mut Vec<Message>)) {
        self.snapshot.epoch = next_epoch();
        self.change(0, f);
        if let Some(reports) = &self.reports {
            reports.try_send(AgentEvent::HistoryReplaced {
                messages: self.as_slice().to_vec(),
            });
        }
    }

    /// A rewrite a consumer follows from `report` alone, without the list.
    fn rewrite_reporting(&mut self, f: impl FnOnce(&mut Vec<Message>), report: AgentEvent) {
        self.snapshot.epoch = next_epoch();
        self.change(0, f);
        if let Some(reports) = &self.reports {
            reports.try_send(report);
        }
    }

    /// Every change goes through here, so the mirror never misses one. The
    /// messages from `changed_from` on get an id if a host hears of them, and
    /// their call ids count as used.
    fn change(&mut self, changed_from: usize, f: impl FnOnce(&mut Vec<Message>)) {
        let messages = Arc::make_mut(&mut self.snapshot.messages);
        f(messages);
        if let Some(changed) = messages.get_mut(changed_from..) {
            if self.reports.is_some() {
                name_unnamed(changed);
            }
            self.call_ids.claim(changed);
        }
        self.publish();
    }

    /// The mirror gets the messages as they are. Closing dangling tool calls
    /// here used to make the snapshot as long as the real results that came
    /// next, so the log never saw them. Callers that need an API-valid list
    /// close the dangling calls on their own copy.
    ///
    /// Tools come from `live` only here, so a reader always sees the array
    /// the next request sends.
    fn publish(&mut self) {
        self.snapshot.tools = self.live.as_ref().map(|live| SessionTools {
            model: live.model.clone(),
            wire: Arc::clone(&live.wire),
        });
        let Some(mirror) = &self.mirror else { return };
        mirror.store(Arc::new(self.snapshot.clone()));
    }
}

/// [`History::told`] for a transcript held anywhere, a stored or exported one
/// included.
pub(super) fn facts_told(frame: &StoredFrame, messages: &[Message]) -> LiveFacts {
    let mut facts = frame.facts_at_start();
    for update in messages.iter().filter_map(Message::facts_update) {
        facts.apply(update);
    }
    facts
}

/// The mode the model of this chat was last told about. A fork stays in it, or
/// it would hear that plan mode ended and that it may edit files.
pub fn told_mode(snapshot: &HistorySnapshot) -> AgentMode {
    snapshot
        .frame
        .as_deref()
        .and_then(|frame| facts_told(frame, &snapshot.messages).plan)
        .map_or(AgentMode::Build, AgentMode::Plan)
}

pub(super) fn remove_orphaned_tool_results(messages: &mut Vec<Message>) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i < messages.len() {
        if !matches!(messages[i].role, Role::User) {
            i += 1;
            continue;
        }

        let valid_ids: Vec<String> = if i > 0 && matches!(messages[i - 1].role, Role::Assistant) {
            messages[i - 1]
                .tool_uses()
                .map(|(id, _, _)| id.to_owned())
                .collect()
        } else {
            Vec::new()
        };

        let is_result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
        let is_orphan = |b: &ContentBlock| match b {
            ContentBlock::ToolResult { tool_use_id, .. } => !valid_ids.contains(tool_use_id),
            _ => false,
        };
        if messages[i].content.iter().any(is_orphan) {
            let content = Arc::make_mut(&mut messages[i].content);
            content.retain(|b| !is_orphan(b));
            if !content.iter().any(is_result) {
                content.retain(|b| !matches!(b, ContentBlock::Image { .. }));
            }
            changed = true;
        }

        if messages[i].content.is_empty() {
            messages.remove(i);
            changed = true;
        } else {
            i += 1;
        }
    }

    changed
}

/// Thought signatures go with the thinking: they are bound to the same
/// prefix, so whatever voids one voids the other.
pub(super) fn strip_thinking(messages: &mut [Message]) {
    for msg in messages {
        if !msg.content.iter().any(|b| b.is_thinking() || is_bound(b)) {
            continue;
        }
        let content = Arc::make_mut(&mut msg.content);
        content.retain(|block| !block.is_thinking());
        for block in content {
            if let ContentBlock::ToolUse {
                thought_signature, ..
            } = block
            {
                *thought_signature = None;
            }
        }
    }
}

fn is_bound(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking {
            signature: Some(_),
            ..
        } | ContentBlock::RedactedThinking { .. }
            | ContentBlock::ToolUse {
                thought_signature: Some(_),
                ..
            }
    )
}

/// A redacted block is nothing but its binding, so it goes whole.
pub fn unbind_thinking(messages: &mut [Message]) {
    for msg in messages {
        if !msg.content.iter().any(is_bound) {
            continue;
        }
        let content = Arc::make_mut(&mut msg.content);
        content.retain(|block| !matches!(block, ContentBlock::RedactedThinking { .. }));
        for block in content {
            match block {
                ContentBlock::Thinking { signature, .. } => *signature = None,
                ContentBlock::ToolUse {
                    thought_signature, ..
                } => *thought_signature = None,
                _ => {}
            }
        }
    }
}

/// Empty markers and synthetic prompts (empty `display_text`) are
/// bookkeeping, not conversation.
fn is_system_padding(m: &Message) -> bool {
    is_empty_marker(m)
        || (m.display_text.as_deref() == Some("")
            && m.content
                .iter()
                .all(|b| matches!(b, ContentBlock::Text { .. })))
}

/// Role and `display_text` are part of the shape: a user who types the marker
/// text verbatim writes a real message, and it has to break the nudge streak
/// like any other.
fn is_empty_marker(m: &Message) -> bool {
    matches!(m.role, Role::Assistant)
        && m.display_text.is_none()
        && matches!(&m.content[..], [ContentBlock::Text { text }] if text == EMPTY_RESPONSE_MARKER)
}

/// Restored sessions can have orphaned tool_results or unclosed tool_uses
/// (e.g. the process was killed mid-turn). The API returns 400 if it sees those.
pub(super) fn sanitize_restored(messages: &mut Vec<Message>) {
    let len_before = messages.len();
    let mut changed = remove_orphaned_tool_results(messages);
    close_dangling_tool_calls(messages, UNAVAILABLE_RESULT);
    changed |= messages.len() != len_before;

    if changed {
        warn!(
            before = len_before,
            after = messages.len(),
            "sanitized restored history"
        );
    }
}

pub fn close_dangling_tool_calls(messages: &mut Vec<Message>, note: &str) {
    if let Some(results) = dangling_results(messages, note) {
        messages.push(results);
    }
}

/// Gives each message without an id the one clients will know it by. The id
/// is stored with the message, so it stays the same after a restart. A
/// message that has one, like a prompt under its queue item, keeps it.
fn name_unnamed(messages: &mut [Message]) {
    for message in messages.iter_mut().filter(|m| m.message_id.is_none()) {
        message.message_id = Some(MakiId::generate().to_string());
    }
}

/// Fill a message's `created_at` on append. An existing stamp is kept, so a
/// restored or replayed message holds the time it was first recorded, not now.
pub(crate) fn stamp_new(mut msg: Message) -> Message {
    if msg.created_at.is_none() {
        msg.created_at = Some(now_millis());
    }
    msg
}

fn dangling_results(messages: &[Message], note: &str) -> Option<Message> {
    let last = messages.last()?;
    if !matches!(last.role, Role::Assistant) || !last.has_tool_calls() {
        return None;
    }
    let error_results: Vec<ContentBlock> = last
        .tool_uses()
        .map(|(id, _, _)| ContentBlock::tool_result(id.to_owned(), note.to_owned(), true))
        .collect();
    Some(Message {
        role: Role::User,
        content: error_results.into(),
        display_text: Some(String::new()),
        ..Default::default()
    })
}

pub(crate) fn sanitize_cancelled_history(
    history: &mut History,
    rollback_len: usize,
    cutter: Cutter,
) {
    if history.len() <= rollback_len {
        return;
    }
    let marker = cutter.cancel_marker();
    // Close dangling tool calls and add the cancel marker, stamping both. The
    // free `close_dangling_tool_calls` is left for the restore path, which must
    // not re-time messages it is only repairing.
    let closing = dangling_results(history.as_slice(), marker).map(stamp_new);
    history.edit(|msgs| {
        if let Some(closing) = closing {
            msgs.push(closing);
        }
        msgs.push(stamp_new(Message::synthetic(marker.into())));
    });
}

#[cfg(test)]
mod tests {
    use maki_providers::{CompactionMark, ContentBlock, Message, Role};
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;
    use crate::Envelope;
    use crate::agent::testing::assert_ends_with_cancel_marker;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const GO: &str = "go";
    const SIGNATURE: &str = "sig";
    const UNKNOWN_BLOCK_TYPE: &str = "server_tool_use";
    const LAYER_PLUGIN: &str = "condenser";
    const COMPACTION_FIELD: &str = "compaction";
    const HEAD_LEN: usize = 2;
    const MEASURED: u32 = 50_000;
    /// More than two short messages estimate at.
    const SMALL_HISTORY: u32 = 100;
    const NOT_CUT: &str = "a rewind reports its cut";

    fn make_tool_use_msg(ids: &[&str]) -> Message {
        Message {
            role: Role::Assistant,
            content: ids
                .iter()
                .map(|id| ContentBlock::tool_use(*id, "read", serde_json::json!({})))
                .collect::<Vec<_>>()
                .into(),
            ..Default::default()
        }
    }

    fn make_tool_result_msg(ids: &[&str]) -> Message {
        Message {
            role: Role::User,
            content: ids
                .iter()
                .map(|id| ContentBlock::tool_result(id.to_string(), "ok", false))
                .collect::<Vec<_>>()
                .into(),
            display_text: Some(String::new()),
            ..Default::default()
        }
    }

    fn named(id: &str) -> Message {
        Message {
            message_id: Some(id.into()),
            ..Message::user(id.into())
        }
    }

    /// Dropping a short message shaves a few tokens off the gauge, never the
    /// baseline under it. With nothing measured the estimate is all there is.
    #[test_case(MEASURED, MEASURED - SMALL_HISTORY ; "keeps_the_measured_baseline")]
    #[test_case(0, 0 ; "falls_back_to_the_estimate")]
    fn a_cut_takes_off_only_what_it_drops(measured: u32, floor: u32) {
        let messages = [named(FIRST), named(SECOND)];
        let size = cut_size(&messages, 1, measured);
        assert!(
            size > floor && size < floor + SMALL_HISTORY,
            "context {size} left the {floor}..{} window",
            floor + SMALL_HISTORY
        );
    }

    /// An emptied history is a fresh session, baseline included.
    #[test]
    fn a_cut_to_nothing_measures_nothing() {
        assert_eq!(cut_size(&[named(FIRST)], 0, MEASURED), 0);
    }

    /// A rewind keeps the messages through the one it names, leaves the
    /// gauge at what they measure and reports both. A name it does not hold
    /// changes nothing.
    #[test]
    fn a_rewind_reports_its_cut_and_measure() {
        let (tx, mut reports) = unbounded_channel();
        let mut history =
            History::new(vec![named(FIRST), named(SECOND)]).reporting_to(EventSender::new(tx, 0));
        let mut gauge = ContextGauge::restored(MEASURED);

        assert!(!history.rewind(Some(GO), &mut gauge));
        assert!(history.rewind(Some(FIRST), &mut gauge));

        assert_eq!(history.len(), 1);
        let Ok(Envelope {
            event:
                AgentEvent::HistoryCut {
                    keep_through,
                    context_size,
                },
            ..
        }) = reports.try_recv()
        else {
            panic!("{NOT_CUT}");
        };
        assert_eq!(keep_through.as_deref(), Some(FIRST));
        assert_eq!(context_size, gauge.size());
    }

    /// The call can still run in the background, or have a row on screen.
    #[test_case(|_: &mut History| () ; "loaded")]
    #[test_case(|history: &mut History| history.truncate(0) ; "truncated")]
    #[test_case(|history: &mut History| history.replace(Vec::new()) ; "replaced")]
    #[test_case(|history: &mut History| assert!(history.rewind(None, &mut ContextGauge::default())) ; "rewound")]
    fn a_call_id_stays_used(change: fn(&mut History)) {
        let mut history = History::restored(vec![make_tool_use_msg(&[FIRST])]);
        history.push(make_tool_use_msg(&[SECOND]));

        change(&mut history);

        let mut reply = history.call_ids().reply();
        for used in [FIRST, SECOND] {
            assert_ne!(reply.announce(used.into()), used);
        }
        assert_eq!(reply.announce(GO.into()), GO);
    }

    fn make_mirror() -> SharedMessages {
        Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()))
    }

    #[track_caller]
    fn extract_error_ids(msg: &Message) -> Vec<&str> {
        msg.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error: true,
                    ..
                } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test_case(
        vec![Message::user("old".into())],
        1,
        1,
        false
        ; "no_new_messages_is_noop"
    )]
    #[test_case(
        vec![Message::user("hello".into())],
        0,
        2,
        true
        ; "user_only_appends_marker"
    )]
    #[test_case(
        vec![
            Message::user("hello".into()),
            Message { role: Role::Assistant, content: vec![ContentBlock::Text { text: "hi".into() }].into(), ..Default::default() },
        ],
        0,
        3,
        true
        ; "complete_turn_appends_marker"
    )]
    fn sanitize_cancelled_history_cases(
        messages: Vec<Message>,
        rollback_len: usize,
        expected_len: usize,
        expect_cancel_marker: bool,
    ) {
        let mut history = History::new(messages);
        sanitize_cancelled_history(&mut history, rollback_len, Cutter::User);
        assert_eq!(history.len(), expected_len);
        if expect_cancel_marker {
            assert_ends_with_cancel_marker(&history);
        }
    }

    #[test]
    fn mirror_is_verbatim_and_epoch_tracks_appends() {
        let mirror = make_mirror();
        let mut history = History::new(Vec::new()).with_mirror(Arc::clone(&mirror));
        let append_epoch = mirror.load().epoch;

        for i in 0..10 {
            history.push(Message::user(format!("msg-{i}")));
            assert_eq!(mirror.load().messages.len(), i + 1);
            assert_eq!(mirror.load().epoch, append_epoch, "push is an append");
        }

        history.truncate(3);
        assert_eq!(mirror.load().messages.len(), 3);
        assert_ne!(
            mirror.load().epoch,
            append_epoch,
            "truncate is not an append"
        );

        history.push(make_tool_use_msg(&["t_final"]));
        assert_eq!(history.len(), 4);
        assert_eq!(
            mirror.load().messages.len(),
            4,
            "dangling tool_use is mirrored verbatim"
        );
    }

    #[test]
    fn close_dangling_tool_uses_appends_error_results() {
        let mut messages = vec![Message::user("go".into()), make_tool_use_msg(&["t1", "t2"])];
        close_dangling_tool_calls(&mut messages, UNAVAILABLE_RESULT);

        assert_eq!(messages.len(), 3);
        let closing = &messages[2];
        assert!(matches!(closing.role, Role::User));
        assert_eq!(extract_error_ids(closing), ["t1", "t2"]);
        assert_eq!(closing.display_text.as_deref(), Some(""));
    }

    #[test]
    fn close_dangling_is_noop_when_tool_result_already_present() {
        let mut messages = vec![
            Message::user("go".into()),
            make_tool_use_msg(&["t1"]),
            make_tool_result_msg(&["t1"]),
        ];
        close_dangling_tool_calls(&mut messages, UNAVAILABLE_RESULT);
        assert_eq!(messages.len(), 3, "no extra closing after real result");
    }

    /// Cancelling closes the open tool calls and marks the turn, all onto the
    /// end of the list, so the log can keep appending instead of rewriting.
    /// Both carry the marker of whoever cut the turn.
    #[test_case(Cutter::User, USER_CANCEL_MARKER     ; "cut_by_the_user")]
    #[test_case(Cutter::Parent, PARENT_CANCEL_MARKER ; "cut_by_the_parent")]
    fn sanitize_cancelled_history_appends_onto_the_mirror(cutter: Cutter, marker: &str) {
        let mirror = make_mirror();
        let mut history = History::new(vec![Message::user(GO.into()), make_tool_use_msg(&["t1"])])
            .with_mirror(Arc::clone(&mirror));
        let epoch = mirror.load().epoch;

        sanitize_cancelled_history(&mut history, 0, cutter);

        let snap = mirror.load();
        assert_eq!(snap.epoch, epoch, "cancel cleanup is a pure append");
        assert_eq!(snap.messages.len(), history.len(), "mirror is verbatim");
        assert_eq!(extract_error_ids(&snap.messages[2]), ["t1"]);
        assert!(snap.messages[2].content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { content, .. } if content == marker
        )));
        assert!(matches!(
            &snap.messages[3].content[0],
            ContentBlock::Text { text } if text == marker
        ));
    }

    #[test]
    fn push_stamps_created_at_and_keeps_an_existing_one() {
        let mut history = History::new(vec![]);
        history.push(Message::user(GO.into()));
        assert!(
            history.as_slice()[0].created_at.is_some(),
            "push fills created_at on append"
        );

        history.push(Message {
            role: Role::Assistant,
            content: vec![].into(),
            created_at: Some(7),
            ..Default::default()
        });
        assert_eq!(
            history.as_slice()[1].created_at,
            Some(7),
            "an existing stamp survives a push"
        );
    }

    #[test]
    fn sanitize_cancelled_history_stamps_its_appends() {
        let mut history = History::new(vec![Message::user(GO.into()), make_tool_use_msg(&["t1"])]);
        sanitize_cancelled_history(&mut history, 0, Cutter::User);
        let [closing, marker] = &history.as_slice()[2..] else {
            panic!("expected a closing result and the cancel marker");
        };
        assert!(
            closing.created_at.is_some() && marker.created_at.is_some(),
            "a cancelled turn's appended messages are timed, so a plugin can measure it"
        );
    }

    fn text_msg(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }].into(),
            ..Default::default()
        }
    }

    #[test_case(
        vec![make_tool_result_msg(&["t1"])],
        0
        ; "orphan_at_start_removed"
    )]
    #[test_case(
        vec![
            Message::user("go".into()),
            text_msg(Role::Assistant, "done"),
            make_tool_result_msg(&["orphan1", "orphan2"]),
        ],
        2
        ; "orphans_after_non_tool_assistant_removed"
    )]
    #[test_case(
        vec![
            Message::user("go".into()),
            make_tool_use_msg(&["t1", "t2"]),
            make_tool_result_msg(&["t1", "t2"]),
        ],
        3
        ; "valid_pairing_preserved"
    )]
    #[test_case(
        vec![Message::user("go".into()), make_tool_use_msg(&["t1"])],
        3
        ; "dangling_tool_use_closed_with_synthetic_result"
    )]
    fn sanitize_restored_cases(messages: Vec<Message>, expected_len: usize) {
        let history = History::restored(messages);
        assert_eq!(history.len(), expected_len);
    }

    #[test]
    fn sanitize_restored_drops_image_when_all_results_orphaned() {
        let image_block = ContentBlock::image(maki_providers::ImageSource::new(
            maki_providers::ImageMediaType::Png,
            std::sync::Arc::from("aGVsbG8="),
        ));
        let mut orphaned = make_tool_result_msg(&["orphan"]);
        Arc::make_mut(&mut orphaned.content).push(image_block.clone());
        let history = History::restored(vec![Message::user("go".into()), orphaned]);
        assert_eq!(history.len(), 1);

        // Chat-pasted image (no tool results) is untouched.
        let history = History::restored(vec![Message {
            role: Role::User,
            content: vec![image_block].into(),
            ..Default::default()
        }]);
        assert_eq!(history.len(), 1);
        assert!(matches!(
            history.as_slice()[0].content[0],
            ContentBlock::Image { .. }
        ));
    }

    #[test]
    fn sanitize_restored_keeps_image_when_any_result_survives() {
        let mut msg = make_tool_result_msg(&["t1", "orphan"]);
        Arc::make_mut(&mut msg.content).push(ContentBlock::image(
            maki_providers::ImageSource::new(
                maki_providers::ImageMediaType::Png,
                std::sync::Arc::from("aGVsbG8="),
            ),
        ));
        let history = History::restored(vec![
            Message::user("go".into()),
            make_tool_use_msg(&["t1"]),
            msg,
        ]);
        let content = &history.as_slice()[2].content;
        assert_eq!(content.len(), 2);
        assert!(matches!(
            &content[0],
            ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "t1"
        ));
        assert!(matches!(content[1], ContentBlock::Image { .. }));
    }

    #[test]
    fn remove_orphaned_tool_results_reports_content_change() {
        let mut result = make_tool_result_msg(&["orphan"]);
        Arc::make_mut(&mut result.content).push(ContentBlock::Text {
            text: "keep me".into(),
        });
        let mut messages = vec![result];

        assert!(remove_orphaned_tool_results(&mut messages));
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            &messages[0].content[..],
            [ContentBlock::Text { text }] if text == "keep me"
        ));
        assert!(!remove_orphaned_tool_results(&mut messages));
    }

    /// The count drives the unbound-thinking retry, so it counts only
    /// thinking blocks: signatures go with them but never earn a retry.
    #[test_case(true, 1 ; "thinking_and_signature")]
    #[test_case(false, 0 ; "signature_only")]
    fn strip_thinking_counts_only_thinking_blocks(with_thinking: bool, expected: usize) {
        let mut call = make_tool_use_msg(&["t1"]);
        let ContentBlock::ToolUse {
            thought_signature, ..
        } = &mut Arc::make_mut(&mut call.content)[0]
        else {
            unreachable!()
        };
        *thought_signature = Some(SIGNATURE.into());
        if with_thinking {
            Arc::make_mut(&mut call.content).insert(
                0,
                ContentBlock::Thinking {
                    thinking: GO.into(),
                    signature: Some(SIGNATURE.into()),
                    reasoning_id: None,
                    progress_update: false,
                },
            );
        }
        let mut history = History::new(vec![Message::user(GO.into()), call]);

        assert_eq!(history.strip_thinking(), expected);
        let signature_kept = !with_thinking;
        assert!(matches!(
            &history.as_slice()[1].content[..],
            [ContentBlock::ToolUse { thought_signature, .. }] if thought_signature.is_some() == signature_kept
        ));
    }

    #[test]
    fn unbind_thinking_keeps_the_reasoning_text() {
        let thinking = |signature: Option<&str>| ContentBlock::Thinking {
            thinking: GO.into(),
            signature: signature.map(Into::into),
            reasoning_id: None,
            progress_update: false,
        };
        let tool_use = |thought_signature: Option<&str>| ContentBlock::ToolUse {
            id: FIRST.into(),
            name: SECOND.into(),
            input: serde_json::json!({}),
            thought_signature: thought_signature.map(Into::into),
            input_error: None,
        };
        let call = Message {
            role: Role::Assistant,
            content: vec![
                thinking(Some(SIGNATURE)),
                ContentBlock::RedactedThinking {
                    data: SIGNATURE.into(),
                },
                tool_use(Some(SIGNATURE)),
            ]
            .into(),
            ..Default::default()
        };
        let mut history = History::new(vec![Message::user(GO.into()), call]);

        history.unbind_thinking();

        assert_eq!(
            *history.as_slice()[1].content,
            [thinking(None), tool_use(None)]
        );
    }

    /// Dropping an orphaned result must not take a newer build's block with it.
    #[test]
    fn sanitize_restored_keeps_unknown_blocks() {
        let unknown = ContentBlock::Unknown(serde_json::json!({ "type": UNKNOWN_BLOCK_TYPE }));
        let mut orphaned = make_tool_result_msg(&["orphan"]);
        Arc::make_mut(&mut orphaned.content).push(unknown.clone());
        let history = History::restored(vec![Message::user(GO.into()), orphaned]);

        assert_eq!(*history.as_slice()[1].content, [unknown]);
    }

    #[test]
    fn sanitize_restored_partial_orphan_keeps_matched_ids() {
        let history = History::restored(vec![
            Message::user("go".into()),
            make_tool_use_msg(&["t1"]),
            make_tool_result_msg(&["t1", "t2"]),
        ]);
        let results: Vec<&str> = history.as_slice()[2]
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(results, ["t1"]);
    }

    #[test_case(
        vec![Message::user("go".into())],
        0
        ; "no_tool_results"
    )]
    #[test_case(
        vec![
            Message::user("go".into()),
            make_tool_result_msg(&["t1"]),
        ],
        1
        ; "recent_tool_result"
    )]
    #[test_case(
        vec![
            Message::user("old1".into()),
            Message::user("old2".into()),
            Message::user("old3".into()),
            Message::user("old4".into()),
            Message::user("old5".into()),
            make_tool_result_msg(&["t1"]),
        ],
        1
        ; "at_depth_boundary"
    )]
    #[test_case(
        vec![
            make_tool_result_msg(&["t1"]),
            Message::empty_marker(),
            Message::synthetic("nudge".into()),
            Message::empty_marker(),
            Message::synthetic("nudge".into()),
            Message::empty_marker(),
            Message::synthetic("continue".into()),
        ],
        1
        ; "padding_does_not_hide_tool_results"
    )]
    fn has_recent_tool_results(messages: Vec<Message>, depth: usize) {
        let history = History::new(messages);
        let result = if depth == 0 {
            history.has_recent_tool_results(0)
        } else {
            history.has_recent_tool_results(depth)
        };
        assert_eq!(result, depth > 0);
    }

    #[test_case(vec![], 0 ; "empty_history")]
    #[test_case(
        vec![
            make_tool_result_msg(&["t1"]),
            Message::empty_marker(),
            Message::synthetic("nudge".into()),
            Message::empty_marker(),
            Message::synthetic("nudge".into()),
            Message::empty_marker(),
        ],
        3
        ; "counts_markers_in_padding_tail"
    )]
    #[test_case(
        vec![
            Message::empty_marker(),
            Message::synthetic("nudge".into()),
            Message::user("continue".into()),
        ],
        0
        ; "user_message_resets_streak"
    )]
    #[test_case(
        vec![
            Message::empty_marker(),
            Message::synthetic("nudge".into()),
            Message::user(EMPTY_RESPONSE_MARKER.into()),
        ],
        0
        ; "user_typing_the_marker_text_resets_streak"
    )]
    fn recent_nudges(messages: Vec<Message>, expected: u32) {
        assert_eq!(History::new(messages).recent_nudges(), expected);
    }

    /// The writer thread serializes a snapshot while the user keeps typing, so
    /// a published snapshot must never move under it.
    #[test]
    fn published_snapshot_is_frozen_against_later_mutations() {
        let mirror = make_mirror();
        let mut history =
            History::new(vec![Message::user(FIRST.into())]).with_mirror(Arc::clone(&mirror));

        let after_new = mirror.load_full();
        history.push(Message::user(SECOND.into()));
        assert_eq!(after_new.messages.len(), 1);
        assert_eq!(after_new.messages[0].user_text(), Some(FIRST));
        assert!(!Arc::ptr_eq(&after_new.messages, &mirror.load().messages));

        let after_push = mirror.load_full();
        history.truncate(1);
        assert_eq!(after_push.messages.len(), 2);
        assert_eq!(after_push.messages[1].user_text(), Some(SECOND));
        assert!(!Arc::ptr_eq(&after_push.messages, &mirror.load().messages));
    }

    /// Once another session takes the mirror, the old one's messages must be
    /// gone from it right away, not only once the new run pushes something.
    #[test]
    fn with_mirror_overwrites_previous_run_snapshot_immediately() {
        let mirror = make_mirror();
        let run1 = History::new(vec![Message::user(FIRST.into())]).with_mirror(Arc::clone(&mirror));
        let run1_epoch = mirror.load().epoch;
        drop(run1);

        let _run2 = History::new(vec![Message::user(SECOND.into()), Message::user(GO.into())])
            .with_mirror(Arc::clone(&mirror));

        let snap = mirror.load();
        assert_eq!(snap.messages.len(), 2);
        assert_eq!(snap.messages[0].user_text(), Some(SECOND));
        assert_ne!(snap.epoch, run1_epoch, "run 2 is not an append onto run 1");
    }

    #[test]
    fn restored_mints_fresh_epoch_and_mirrors_sanitized_messages() {
        let mirror = make_mirror();
        let seed_epoch = mirror.load().epoch;

        let history = History::restored(vec![
            Message::user(GO.into()),
            make_tool_use_msg(&["t1"]),
            make_tool_result_msg(&["orphan"]),
        ])
        .with_mirror(Arc::clone(&mirror));

        let snap = mirror.load();
        assert_ne!(snap.epoch, seed_epoch);
        assert!(
            Arc::ptr_eq(&snap.messages, &history.snapshot.messages),
            "mirror shares the sanitized buffer verbatim"
        );
        assert_eq!(snap.messages.len(), 3);
        assert_eq!(extract_error_ids(&snap.messages[2]), ["t1"]);
    }

    #[test]
    fn sanitize_cancelled_history_noop_publishes_nothing() {
        let mirror = make_mirror();
        let mut history =
            History::new(vec![Message::user(GO.into())]).with_mirror(Arc::clone(&mirror));
        let before = mirror.load_full();
        let rollback_len = history.len();

        sanitize_cancelled_history(&mut history, rollback_len, Cutter::User);

        let after = mirror.load_full();
        assert_eq!(before.epoch, after.epoch);
        assert!(Arc::ptr_eq(&before.messages, &after.messages));
    }

    /// Compaction can swap the whole list for one of the same length, which a
    /// length-only check would miss and quietly corrupt the log.
    #[test]
    fn replace_mints_new_epoch_even_when_length_is_unchanged() {
        let mirror = make_mirror();
        let mut history =
            History::new(vec![Message::user(FIRST.into())]).with_mirror(Arc::clone(&mirror));
        let epoch = mirror.load().epoch;

        history.replace(vec![Message::user(SECOND.into())]);

        let snap = mirror.load();
        assert_ne!(snap.epoch, epoch);
        assert_eq!(snap.messages.len(), 1);
        assert_eq!(snap.messages[0].user_text(), Some(SECOND));
    }

    fn export_and_import(messages: &mut Vec<Message>) {
        let exported = serde_json::to_value(&*messages).unwrap();
        *messages = serde_json::from_value(exported).unwrap();
    }

    fn dropped_by_an_older_build(messages: &mut Vec<Message>) {
        let mut exported = serde_json::to_value(&*messages).unwrap();
        for message in exported.as_array_mut().unwrap() {
            message.as_object_mut().unwrap().remove(COMPACTION_FIELD);
        }
        *messages = serde_json::from_value(exported).unwrap();
    }

    /// The head travels with the transcript, and anything that moved or lost
    /// its last message reads as no head rather than a wrong one.
    #[test_case(|_: &mut Vec<Message>| {}, true ; "after_compaction")]
    #[test_case(|m: &mut Vec<Message>| m.truncate(HEAD_LEN - 1), false ; "truncated_inside_head")]
    #[test_case(|m: &mut Vec<Message>| m.truncate(HEAD_LEN), true ; "truncated_after_head")]
    #[test_case(|m: &mut Vec<Message>| m[0] = make_tool_result_msg(&["orphan"]), false ; "sanitize_drops_head_message")]
    #[test_case(export_and_import, true ; "export_import_round_trip")]
    #[test_case(dropped_by_an_older_build, false ; "older_build_dropped_field")]
    fn previous_lives_on_the_messages(change: fn(&mut Vec<Message>), kept: bool) {
        let head_end = Message {
            compaction: Some(CompactionMark {
                len: HEAD_LEN,
                plugin: Some(LAYER_PLUGIN.into()),
            }),
            ..Message::user(SECOND.into())
        };
        let mut messages = vec![
            Message::user(FIRST.into()),
            head_end,
            Message::user(GO.into()),
        ];

        change(&mut messages);

        let expected = kept.then(|| CompactionMark {
            len: HEAD_LEN,
            plugin: Some(LAYER_PLUGIN.into()),
        });
        assert_eq!(History::restored(messages).previous(), expected);
    }
}
