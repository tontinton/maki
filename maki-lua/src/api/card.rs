//! The live card a `:prompt()` paints into the buffer a plugin hands it as
//! `view`. The card lives in Rust, so the plugin's Lua never sees the stream of
//! tokens behind it.

use std::collections::VecDeque;
use std::future::Future;
use std::iter;
use std::mem;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::{
    AgentEvent, BufferSnapshot, CutShort, SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle,
    ToolStartEvent,
};
use maki_providers::format_elapsed;
use mlua::{Lua, Result as LuaResult, Table, Value as LuaValue};
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{Duration, Instant, sleep_until};

use crate::api::ui::buf::BufHandle;
use crate::api::util::convert::TableExt;

const MIN_LINES: usize = 1;
pub(crate) const DEFAULT_LINES: usize = 4;
const MAX_LINES: usize = 12;
const VIEW_OPT: &str = "view";
const LINES_OPT: &str = "lines";
const VIEW_TYPE_ERR: &str = "view must be a maki.ui.buf";
/// Every repaint wakes the buffer's Lua watchers, so the card paints at most
/// once this often. It matches how often the UI flushes shell output
/// (`STREAM_FLUSH_INTERVAL` in maki-ui's `app/shell.rs`). maki-lua does not
/// depend on maki-ui, so the two can't share one constant.
const REFRESH: Duration = Duration::from_millis(100);
const TEXT_CLIP_BYTES: usize = 160;
/// A step quicker than this needs no timer to say it is slow.
const TIMER_FROM_SECS: u64 = 10;

/// The marks of the chat's tool rows and of batch's children. The UI animates
/// a spinner-styled span, so a running row leads with a spinner.
pub(crate) const RUNNING_MARK: &str = "· ";
pub const FINISHED_MARK: &str = "● ";
/// A tool row's prefix is its name and this, as in the chat (`bash> `).
const TOOL_PROMPT: &str = ">";
const HEADER_GAP: &str = " ";
const TIMER_GAP: &str = "  ";
const THINKING: &str = "thinking>";
/// Worded like the status bar's retry banner, without its countdown.
const RETRYING: &str = " · retrying (#";
const RETRY_END: &str = ")";
const ELLIPSIS: &str = "…";
const MARKDOWN_MARKERS: [char; 4] = ['#', '>', '-', '*'];
const LIST_NUMBER_ENDS: [char; 2] = ['.', ')'];
pub(crate) const STYLE_TOOL: &str = "tool";
const STYLE_DIM: &str = "dim";
const STYLE_SPINNER: &str = "spinner";
const STYLE_THINKING: &str = "thinking";
const STYLE_PREFIX: &str = "tool_prefix";
const STYLE_SUCCESS: &str = "tool_success";
const STYLE_ERROR: &str = "tool_error";
const STYLE_CANCELLED: &str = "tool_cancelled";
const STYLE_ERROR_TEXT: &str = "error";

/// What a session did that its card shows. A call comes with the header its
/// tool drew and never with its input, so a call that writes a big file does
/// not copy that file into the feed.
#[derive(Debug, PartialEq)]
pub(crate) enum SessionActivity {
    Text(String),
    Thinking,
    /// A note the model wrote between calls.
    Note(String),
    Retry {
        attempt: u32,
        message: String,
    },
    /// The model has begun writing a call's input, so the call is not drawn
    /// yet. The chat shows such a call as a running row already.
    ToolPending {
        id: String,
        tool: Arc<str>,
    },
    ToolStart {
        id: String,
        tool: Arc<str>,
        header: Vec<SnapshotSpan>,
    },
    ToolHeader {
        id: String,
        header: Vec<SnapshotSpan>,
    },
    ToolDone {
        id: String,
        ok: bool,
    },
    TurnDone,
}

impl SessionActivity {
    pub(crate) fn of(event: &AgentEvent) -> Option<Self> {
        Some(match event {
            AgentEvent::TextDelta { text } => Self::Text(text.clone()),
            AgentEvent::ThinkingDelta { .. } => Self::Thinking,
            AgentEvent::ProgressUpdate { text } => Self::Note(text.clone()),
            AgentEvent::Retry {
                attempt, message, ..
            } => Self::Retry {
                attempt: *attempt,
                message: message.lines().next().unwrap_or_default().to_owned(),
            },
            AgentEvent::ToolPending { id, name } => Self::ToolPending {
                id: id.clone(),
                tool: Arc::from(name.as_str()),
            },
            AgentEvent::ToolStart(start) => Self::ToolStart {
                id: start.id.clone(),
                tool: Arc::clone(&start.tool),
                header: drawn_header(start),
            },
            AgentEvent::ToolHeaderSnapshot { id, snapshot, .. } => Self::ToolHeader {
                id: id.clone(),
                header: first_line(snapshot)?,
            },
            AgentEvent::ToolDone(done) => Self::ToolDone {
                id: done.id.clone(),
                ok: !done.is_error,
            },
            AgentEvent::TurnComplete(_) => Self::TurnDone,
            _ => return None,
        })
    }
}

/// The header the tool drew for its row, so the card and the row never
/// disagree about a call. Empty when the row shows only the tool's name.
fn drawn_header(start: &ToolStartEvent) -> Vec<SnapshotSpan> {
    start
        .render_header
        .as_ref()
        .and_then(first_line)
        .unwrap_or_else(|| match start.summary.trim() {
            "" => Vec::new(),
            summary => vec![span(summary, STYLE_TOOL)],
        })
}

fn first_line(snapshot: &BufferSnapshot) -> Option<Vec<SnapshotSpan>> {
    let line = snapshot.lines.first()?;
    line.spans
        .iter()
        .any(|span| !span.text.trim().is_empty())
        .then(|| line.spans.iter().map(held_still).collect())
}

/// The UI animates every spinner-styled span, so a spinner a tool drew in its
/// header would keep spinning on the card after its call finished.
fn held_still(drawn: &SnapshotSpan) -> SnapshotSpan {
    match &drawn.style {
        SpanStyle::Named(style) if style == STYLE_SPINNER => span(drawn.text.clone(), STYLE_TOOL),
        _ => drawn.clone(),
    }
}

fn span(text: impl Into<String>, style: &str) -> SnapshotSpan {
    SnapshotSpan {
        text: text.into(),
        style: SpanStyle::Named(style.to_owned()),
    }
}

fn clip(text: &str) -> String {
    if text.len() <= TEXT_CLIP_BYTES {
        return text.to_owned();
    }
    let cut = text.floor_char_boundary(TEXT_CLIP_BYTES - ELLIPSIS.len());
    format!("{}{ELLIPSIS}", &text[..cut])
}

/// What a line says without the markdown that opens it: headings, quotes,
/// bullets, emphasis and list numbers.
fn strip_markers(line: &str) -> &str {
    let mut rest = line;
    loop {
        rest =
            rest.trim_start_matches(|c: char| c.is_whitespace() || MARKDOWN_MARKERS.contains(&c));
        let after_number = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        match after_number.strip_prefix(LIST_NUMBER_ENDS) {
            Some(after)
                if after_number.len() < rest.len() && after.starts_with(char::is_whitespace) =>
            {
                rest = after;
            }
            _ => return rest,
        }
    }
}

/// The timer of a step that has run long enough to show one.
fn timer(since: Instant, at: Instant) -> Option<SnapshotSpan> {
    let secs = at.saturating_duration_since(since).as_secs();
    (secs >= TIMER_FROM_SECS)
        .then(|| span(format!("{TIMER_GAP}{}", format_elapsed(secs)), STYLE_DIM))
}

/// When a step's timer next shows a new second, its first one included.
fn next_tick(since: Instant, at: Instant) -> Instant {
    let secs = at.saturating_duration_since(since).as_secs();
    since + Duration::from_secs(secs.max(TIMER_FROM_SECS - 1) + 1)
}

/// How a run that did not end well ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    Failed,
    Cancelled,
}

impl From<&CutShort> for Ending {
    fn from(cut: &CutShort) -> Self {
        match cut {
            CutShort::Cancelled | CutShort::Ended(_) => Self::Cancelled,
            CutShort::Failed(_) | CutShort::Dropped => Self::Failed,
        }
    }
}

/// The `view` and `lines` options of `:prompt()`.
pub(crate) struct View {
    buf: Arc<SharedBuf>,
    lines: usize,
}

impl View {
    pub(crate) fn from_opts(opts: Option<&Table>) -> LuaResult<Option<Self>> {
        let Some(view) = opts.opt::<LuaValue>(VIEW_OPT)? else {
            return Ok(None);
        };
        let buf = view
            .as_userdata()
            .and_then(|view| view.borrow::<BufHandle>().ok())
            .map(|handle| Arc::clone(&handle.buf))
            .ok_or_else(|| mlua::Error::runtime(VIEW_TYPE_ERR))?;
        let lines = opts
            .opt::<usize>(LINES_OPT)?
            .unwrap_or(DEFAULT_LINES)
            .clamp(MIN_LINES, MAX_LINES);
        Ok(Some(Self { buf, lines }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallState {
    Running,
    Done,
    Failed,
    Cancelled,
}

struct Call {
    id: String,
    tool: Arc<str>,
    header: Vec<SnapshotSpan>,
    state: CallState,
    started: Instant,
}

impl Call {
    fn line(&self, at: Instant) -> SnapshotLine {
        let (mark, style) = match self.state {
            CallState::Running => (RUNNING_MARK, STYLE_SPINNER),
            CallState::Done => (FINISHED_MARK, STYLE_SUCCESS),
            CallState::Failed => (FINISHED_MARK, STYLE_ERROR),
            CallState::Cancelled => (FINISHED_MARK, STYLE_CANCELLED),
        };
        let gap = if self.header.is_empty() {
            ""
        } else {
            HEADER_GAP
        };
        let mut spans = Vec::with_capacity(self.header.len() + 3);
        spans.push(span(mark, style));
        spans.push(span(
            format!("{}{TOOL_PROMPT}{gap}", self.tool),
            STYLE_PREFIX,
        ));
        spans.extend(self.header.iter().cloned());
        if self.state == CallState::Running {
            spans.extend(timer(self.started, at));
        }
        SnapshotLine { spans }
    }
}

/// The first line with words in some streamed text, without the markdown that
/// opens it. Kept a little past what the card shows, so a long line still gets
/// its ellipsis without the whole line piling up in memory.
#[derive(Default)]
struct FirstLine {
    text: String,
    complete: bool,
}

impl FirstLine {
    fn of(text: &str) -> Self {
        let mut line = Self::default();
        line.push(text);
        line
    }

    /// Whether the line the card shows may have changed.
    fn push(&mut self, piece: &str) -> bool {
        if self.complete {
            return false;
        }
        let mut lines = piece.split('\n');
        let mut changed = lines.next().is_some_and(|line| self.keep(line));
        for line in lines {
            if !self.text.is_empty() {
                self.complete = true;
                break;
            }
            changed |= self.keep(line);
        }
        changed
    }

    /// Markers are dropped as soon as they arrive, so `text` is empty until
    /// the line has words.
    fn keep(&mut self, piece: &str) -> bool {
        let room = (TEXT_CLIP_BYTES + 1).saturating_sub(self.text.len());
        let kept = &piece[..piece.ceil_char_boundary(room)];
        self.text.push_str(kept);
        let markers = self.text.len() - strip_markers(&self.text).len();
        self.text.replace_range(..markers, "");
        !kept.is_empty()
    }

    fn shown(&self) -> &str {
        self.text.trim_end()
    }
}

/// What the subagent does between its calls.
enum Doing {
    Thinking,
    Retrying { attempt: u32, message: String },
    Noting(FirstLine),
    Writing(FirstLine),
}

struct Now {
    doing: Doing,
    since: Instant,
}

impl Now {
    fn new(doing: Doing) -> Self {
        Self {
            doing,
            since: Instant::now(),
        }
    }

    fn has_words(&self) -> bool {
        match &self.doing {
            Doing::Noting(line) | Doing::Writing(line) => !line.shown().is_empty(),
            Doing::Thinking | Doing::Retrying { .. } => true,
        }
    }

    fn line(&self, at: Instant) -> SnapshotLine {
        let mut spans = vec![span(RUNNING_MARK, STYLE_SPINNER)];
        match &self.doing {
            Doing::Thinking => spans.push(span(THINKING, STYLE_THINKING)),
            Doing::Retrying { attempt, message } => {
                spans.push(span(clip(message), STYLE_ERROR_TEXT));
                spans.push(span(format!("{RETRYING}{attempt}{RETRY_END}"), STYLE_DIM));
            }
            Doing::Noting(line) | Doing::Writing(line) => {
                spans.push(span(clip(line.shown()), STYLE_TOOL));
            }
        }
        spans.extend(timer(self.since, at));
        SnapshotLine { spans }
    }
}

/// One card of a session: what it saw, and the buffer it paints.
pub(crate) struct Card {
    buf: Arc<SharedBuf>,
    /// Rows the card shows: the newest calls, then what the subagent does now.
    lines: usize,
    calls: VecDeque<Call>,
    now: Option<Now>,
    ending: Option<Ending>,
    /// The buffer holds this card's frame instead of the plugin's own, so an
    /// ending must paint over it even with nothing left to show.
    painted: bool,
    dirty: bool,
    next_paint: Instant,
    owed: OwedPaints,
}

impl Card {
    fn new(view: View, owed: OwedPaints) -> Self {
        Self {
            buf: view.buf,
            lines: view.lines,
            calls: VecDeque::new(),
            now: None,
            ending: None,
            painted: false,
            dirty: false,
            next_paint: Instant::now(),
            owed,
        }
    }

    /// A nudge prompt hands over the same buffer again and should keep the
    /// calls the last prompt showed. Another buffer starts afresh.
    pub(crate) fn for_view(slot: &mut Option<Card>, view: View, owed: OwedPaints) -> &mut Card {
        let card = match slot.take() {
            Some(mut card) if Arc::ptr_eq(&card.buf, &view.buf) => {
                card.lines = view.lines;
                card
            }
            _ => Card::new(view, owed),
        };
        slot.insert(card)
    }

    fn start(&mut self) {
        // Runs before this prompt paints, so a frame owed by the prompt we
        // replace can never land on top of the new run.
        self.owed.paint();
        if self.ending.take().is_some() {
            self.dirty = true;
        }
    }

    fn apply(&mut self, activity: SessionActivity) {
        match activity {
            SessionActivity::Text(piece) => match &mut self.now {
                Some(Now {
                    doing: Doing::Writing(line),
                    ..
                }) => self.dirty |= line.push(&piece),
                _ => self.now_doing(Doing::Writing(FirstLine::of(&piece))),
            },
            SessionActivity::Thinking => {
                if !matches!(
                    self.now,
                    Some(Now {
                        doing: Doing::Thinking,
                        ..
                    })
                ) {
                    self.now_doing(Doing::Thinking);
                }
            }
            SessionActivity::Note(text) => self.now_doing(Doing::Noting(FirstLine::of(&text))),
            SessionActivity::Retry { attempt, message } => {
                self.cut_running_calls();
                self.now_doing(Doing::Retrying { attempt, message });
            }
            SessionActivity::ToolPending { id, tool } => self.start_call(id, tool, Vec::new()),
            SessionActivity::ToolStart { id, tool, header } => self.start_call(id, tool, header),
            SessionActivity::ToolHeader { id, header } => {
                if let Some(call) = self.calls.iter_mut().rfind(|call| call.id == id) {
                    call.header = header;
                    self.dirty = true;
                }
            }
            SessionActivity::ToolDone { id, ok } => {
                if let Some(call) = self
                    .calls
                    .iter_mut()
                    .rfind(|call| call.id == id && call.state == CallState::Running)
                {
                    call.state = if ok {
                        CallState::Done
                    } else {
                        CallState::Failed
                    };
                    self.dirty = true;
                }
            }
            SessionActivity::TurnDone => {
                if self.now.take().is_some() {
                    self.dirty = true;
                }
            }
        }
    }

    /// A call announced while pending keeps its row and its timer when it
    /// starts, so the step counts from when the model began writing it.
    fn start_call(&mut self, id: String, tool: Arc<str>, header: Vec<SnapshotSpan>) {
        self.now = None;
        self.dirty = true;
        if let Some(call) = self
            .calls
            .iter_mut()
            .rfind(|call| call.id == id && call.state == CallState::Running)
        {
            call.tool = tool;
            call.header = header;
            return;
        }
        if self.calls.len() == MAX_LINES {
            self.calls.pop_front();
        }
        self.calls.push_back(Call {
            id,
            tool,
            header,
            state: CallState::Running,
            started: Instant::now(),
        });
    }

    /// A retry restarts the stream, so a call it was still writing never
    /// starts: the chat marks such rows cancelled too.
    fn cut_running_calls(&mut self) {
        for call in &mut self.calls {
            if call.state == CallState::Running {
                call.state = CallState::Cancelled;
            }
        }
    }

    fn now_doing(&mut self, doing: Doing) {
        self.now = Some(Now::new(doing));
        self.dirty = true;
    }

    /// A change paints at once, unless the last frame was less than
    /// [`REFRESH`] ago. Then it waits out the rest, and whatever else changes
    /// meanwhile lands in the same frame. A timer on the card also paints each
    /// new second it shows.
    fn due(&self) -> Option<Instant> {
        let at = Instant::now();
        let ticks = self.timed_steps().map(|since| next_tick(since, at));
        self.dirty
            .then_some(self.next_paint)
            .into_iter()
            .chain(ticks)
            .min()
    }

    fn paint(&mut self) {
        self.dirty = false;
        self.next_paint = Instant::now() + REFRESH;
        if !self.quiet() {
            self.painted = true;
            self.frame().paint();
        }
    }

    /// A good run hands the row back to the reply. A bad one keeps its last
    /// frame, so the row still shows what the subagent did before it stopped.
    fn finish(&mut self, ending: Option<Ending>) {
        let frame = match ending {
            Some(ending) => self.end(ending),
            None => {
                self.dirty = false;
                (!self.quiet()).then(|| Frame {
                    buf: Arc::clone(&self.buf),
                    lines: Vec::new(),
                })
            }
        };
        if let Some(frame) = frame {
            frame.paint();
        }
    }

    /// Called from a `Drop`, which may run inside a GC sweep. See
    /// [`OwedPaints`] for why the frame must wait.
    fn abandon(&mut self) {
        if let Some(frame) = self.end(Ending::Cancelled) {
            self.owed.owe(frame);
        }
    }

    fn end(&mut self, ending: Ending) -> Option<Frame> {
        self.ending = Some(ending);
        self.now = None;
        self.dirty = false;
        self.cut_running_calls();
        // A card that never showed anything leaves the buffer to the plugin,
        // whose own frame says more than an empty card would.
        (!self.quiet()).then(|| self.frame())
    }

    fn quiet(&self) -> bool {
        !self.painted && self.calls.is_empty() && self.shown_now().is_none()
    }

    /// The now line shows only between calls, and only once it has words.
    fn shown_now(&self) -> Option<&Now> {
        let between_calls = self
            .calls
            .iter()
            .all(|call| call.state != CallState::Running);
        self.now
            .as_ref()
            .filter(|now| between_calls && now.has_words())
    }

    fn shown_calls(&self) -> impl Iterator<Item = &Call> + '_ {
        let room = self
            .lines
            .saturating_sub(usize::from(self.shown_now().is_some()));
        self.calls
            .iter()
            .skip(self.calls.len().saturating_sub(room))
    }

    /// When each shown step that may need a timer began.
    fn timed_steps(&self) -> impl Iterator<Item = Instant> + '_ {
        self.shown_calls()
            .filter(|call| call.state == CallState::Running)
            .map(|call| call.started)
            .chain(self.shown_now().map(|now| now.since))
    }

    fn frame(&self) -> Frame {
        let at = Instant::now();
        let lines = self
            .shown_calls()
            .map(|call| call.line(at))
            .chain(self.shown_now().map(|now| now.line(at)))
            .collect();
        Frame {
            buf: Arc::clone(&self.buf),
            lines,
        }
    }
}

struct Frame {
    buf: Arc<SharedBuf>,
    lines: Vec<SnapshotLine>,
}

impl Frame {
    /// Every line is head, so a task that moved to its own tab still shows
    /// the whole card on the row it left.
    fn paint(self) {
        let head = self.lines.len();
        self.buf.set_lines_with_head(self.lines, head);
    }
}

/// Frames a `Drop` could not paint yet.
///
/// Writing a buffer runs its `buf:on("change")` watchers right away, and those
/// are Lua calls. Batch watches every task card that way. A prompt can be
/// dropped while the GC sweeps its dead coroutine, and a Lua call made from
/// inside a sweep aborts the process. So the drop only leaves its frame here,
/// and the Lua thread paints it later from [`OwedPaints::serve`]. Painting from
/// a tokio worker instead would run plugin Lua off the Lua thread.
#[derive(Clone, Default)]
pub(crate) struct OwedPaints(Arc<Owed>);

#[derive(Default)]
struct Owed {
    frames: Mutex<Vec<Frame>>,
    wake: Notify,
}

impl OwedPaints {
    fn frames(&self) -> MutexGuard<'_, Vec<Frame>> {
        self.0.frames.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owe(&self, frame: Frame) {
        self.frames().push(frame);
        self.0.wake.notify_one();
    }

    /// Only from the Lua thread, outside any GC sweep.
    pub(crate) fn paint(&self) {
        let frames = mem::take(&mut *self.frames());
        for frame in frames {
            frame.paint();
        }
    }

    pub(crate) async fn serve(self) {
        loop {
            self.0.wake.notified().await;
            self.paint();
        }
    }
}

/// The runtime installs the queue and serves it. A bare VM, as in unit tests,
/// gets one on first use and paints it by hand.
pub(crate) fn owed_paints(lua: &Lua) -> OwedPaints {
    if let Some(owed) = lua.app_data_ref::<OwedPaints>() {
        return owed.clone();
    }
    let owed = OwedPaints::default();
    lua.set_app_data(owed.clone());
    owed
}

/// One prompt's hold on the session's activity feed, and on the card when the
/// plugin handed a `view`. The feed is read even without a card, so a long run
/// nobody watches does not pile its tokens up in the channel.
pub(crate) struct Painter<'a> {
    feed: &'a mut UnboundedReceiver<SessionActivity>,
    card: Option<&'a mut Card>,
}

impl<'a> Painter<'a> {
    pub(crate) fn new(
        feed: &'a mut UnboundedReceiver<SessionActivity>,
        mut card: Option<&'a mut Card>,
    ) -> Self {
        if let Some(card) = card.as_deref_mut() {
            card.start();
        }
        Self { feed, card }
    }

    pub(crate) async fn race<F: Future>(&mut self, run: F) -> F::Output {
        let Self { feed, card } = self;
        let mut run = pin!(run);
        loop {
            let due = card.as_ref().and_then(|card| card.due());
            tokio::select! {
                biased;
                out = &mut run => return out,
                () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    if let Some(card) = card.as_deref_mut() {
                        card.paint();
                    }
                }
                // Without taking in the rest too, a burst on a card that may
                // paint now would paint once per event.
                Some(activity) = feed.recv() => {
                    take_in(card, iter::once(activity).chain(waiting(feed)));
                }
            }
        }
    }

    /// Takes in what the relay queued after the race, then paints how the run
    /// ended.
    pub(crate) fn finish(mut self, ending: Option<Ending>) {
        take_in(&mut self.card, waiting(self.feed));
        if let Some(card) = self.card.take() {
            card.finish(ending);
        }
    }
}

fn waiting(
    feed: &mut UnboundedReceiver<SessionActivity>,
) -> impl Iterator<Item = SessionActivity> + '_ {
    iter::from_fn(|| feed.try_recv().ok())
}

/// Drains the activities even without a card, so the feed never piles up.
fn take_in(card: &mut Option<&mut Card>, activities: impl Iterator<Item = SessionActivity>) {
    for activity in activities {
        if let Some(card) = card.as_deref_mut() {
            card.apply(activity);
        }
    }
}

impl Drop for Painter<'_> {
    /// Only a prompt dropped mid-run gets here with its card, since `finish`
    /// takes it.
    fn drop(&mut self) {
        if let Some(card) = self.card.take() {
            card.abandon();
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    const BUSY_CALL: &str = "busy";

    /// A prompt's painter over a card that has drawn something, leaked so the
    /// collector can be the one to drop it.
    pub(crate) fn busy_painter(buf: Arc<SharedBuf>, owed: OwedPaints) -> Painter<'static> {
        let card = Box::leak(Box::new(Card::new(
            View {
                buf,
                lines: DEFAULT_LINES,
            },
            owed,
        )));
        card.apply(SessionActivity::ToolStart {
            id: BUSY_CALL.into(),
            tool: BUSY_CALL.into(),
            header: Vec::new(),
        });
        let (_, feed) = unbounded_channel();
        Painter::new(Box::leak(Box::new(feed)), Some(card))
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::time::sleep;

    use super::*;

    const PLUGIN_FRAME: &str = "the plugin's own frame";
    const DRAWN: &str = "save the frame";
    const DRAWN_STYLE: &str = "string";
    const UPDATE: &str = "Found the config loader, checking the callers next.";
    const REPLY: &str = "It reads init.lua";
    const TOOL: &str = "bash";
    const MCP_TOOL: &str = "mcp__figma__save";
    const CALL_ID: &str = "call";
    const ID: &str = "ls";
    const ATTEMPT: u32 = 2;
    const RETRY_REASON: &str = "529 overloaded";
    const RETRY_BODY: &str = "{\"type\":\"error\"}";

    fn card(lines: usize) -> Card {
        let view = View {
            buf: Arc::new(SharedBuf::new()),
            lines,
        };
        Card::new(view, OwedPaints::default())
    }

    fn text_of(line: &SnapshotLine) -> String {
        line.spans.iter().map(|span| span.text.as_str()).collect()
    }

    fn frame_text(card: &Card) -> Vec<String> {
        card.frame().lines.iter().map(text_of).collect()
    }

    fn buf_text(buf: &SharedBuf) -> Vec<String> {
        buf.read().iter().map(text_of).collect()
    }

    fn styles(line: &SnapshotLine) -> Vec<(&str, &str)> {
        line.spans
            .iter()
            .map(|span| match &span.style {
                SpanStyle::Named(style) => (span.text.as_str(), style.as_str()),
                _ => (span.text.as_str(), ""),
            })
            .collect()
    }

    fn paint_times(buf: &SharedBuf) -> Arc<Mutex<Vec<Instant>>> {
        let painted_at = Arc::new(Mutex::new(Vec::new()));
        buf.set_on_change({
            let painted_at = Arc::clone(&painted_at);
            move || painted_at.lock().unwrap().push(Instant::now())
        });
        painted_at
    }

    fn tool_start(id: &str) -> SessionActivity {
        SessionActivity::ToolStart {
            id: id.into(),
            tool: TOOL.into(),
            header: vec![span(id, STYLE_TOOL)],
        }
    }

    fn start(card: &mut Card, id: &str) {
        card.apply(tool_start(id));
    }

    fn done(card: &mut Card, id: &str, ok: bool) {
        card.apply(SessionActivity::ToolDone { id: id.into(), ok });
    }

    fn text(card: &mut Card, piece: &str) {
        card.apply(SessionActivity::Text(piece.into()));
    }

    fn prefix() -> String {
        format!("{TOOL}{TOOL_PROMPT}{HEADER_GAP}")
    }

    fn row(mark: &str, id: &str) -> String {
        format!("{mark}{}{id}", prefix())
    }

    fn now_row(text: &str) -> String {
        format!("{RUNNING_MARK}{text}")
    }

    fn last_row(card: &Card) -> SnapshotLine {
        card.frame().lines.pop().expect("the card shows no row")
    }

    #[test_case(|_| (), RUNNING_MARK, STYLE_SPINNER ; "running")]
    #[test_case(|card| done(card, ID, true), FINISHED_MARK, STYLE_SUCCESS ; "succeeded")]
    #[test_case(|card| done(card, ID, false), FINISHED_MARK, STYLE_ERROR ; "failed")]
    #[test_case(|card| { card.end(Ending::Failed); }, FINISHED_MARK, STYLE_CANCELLED ; "cut_off_by_the_run")]
    fn a_call_row_leads_with_its_mark_then_its_tool_name(
        settle: fn(&mut Card),
        mark: &str,
        style: &str,
    ) {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        settle(&mut card);
        let prefix = prefix();
        assert_eq!(
            styles(&card.frame().lines[0]),
            [
                (mark, style),
                (prefix.as_str(), STYLE_PREFIX),
                (ID, STYLE_TOOL)
            ]
        );
    }

    #[test]
    fn a_pending_call_shows_its_tool_and_keeps_its_row_once_it_starts() {
        let mut card = card(DEFAULT_LINES);
        text(&mut card, REPLY);
        card.apply(SessionActivity::ToolPending {
            id: ID.into(),
            tool: TOOL.into(),
        });
        assert_eq!(
            frame_text(&card),
            [format!("{RUNNING_MARK}{TOOL}{TOOL_PROMPT}")]
        );
        start(&mut card, ID);
        assert_eq!(frame_text(&card), [row(RUNNING_MARK, ID)]);
    }

    #[test]
    fn a_retry_cancels_the_call_it_cut_off_and_shows_itself() {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::ToolPending {
            id: ID.into(),
            tool: TOOL.into(),
        });
        card.apply(SessionActivity::Retry {
            attempt: ATTEMPT,
            message: RETRY_REASON.into(),
        });
        assert_eq!(
            frame_text(&card),
            [
                format!("{FINISHED_MARK}{TOOL}{TOOL_PROMPT}"),
                now_row(&format!("{RETRY_REASON}{RETRYING}{ATTEMPT}{RETRY_END}")),
            ]
        );
        assert_eq!(
            card.timed_steps().count(),
            1,
            "only the retry keeps a timer"
        );
    }

    #[test]
    fn a_call_with_no_header_shows_its_bare_tool_name() {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::ToolStart {
            id: ID.into(),
            tool: TOOL.into(),
            header: Vec::new(),
        });
        assert_eq!(
            frame_text(&card),
            [format!("{RUNNING_MARK}{TOOL}{TOOL_PROMPT}")]
        );
    }

    fn started(summary: &str, drawn: Option<SnapshotSpan>) -> ToolStartEvent {
        ToolStartEvent {
            id: CALL_ID.into(),
            tool: MCP_TOOL.into(),
            summary: summary.into(),
            render_header: drawn.map(|span| {
                BufferSnapshot::from_arc(Arc::new(vec![SnapshotLine { spans: vec![span] }]))
            }),
            annotation: None,
            input: None,
            raw_input: None,
            output: None,
        }
    }

    #[test_case(started(ID, Some(span(DRAWN, DRAWN_STYLE))), vec![span(DRAWN, DRAWN_STYLE)] ; "what_the_tool_drew")]
    #[test_case(started(ID, Some(span(DRAWN, STYLE_SPINNER))), vec![span(DRAWN, STYLE_TOOL)] ; "a_drawn_spinner_holds_still")]
    #[test_case(started(ID, Some(span(" ", DRAWN_STYLE))), vec![span(ID, STYLE_TOOL)] ; "the_summary_under_a_blank_drawing")]
    #[test_case(started(" ", None), Vec::new() ; "nothing_when_neither")]
    fn a_call_shows_its_tool_name_and_the_header_its_row_shows(
        start: ToolStartEvent,
        header: Vec<SnapshotSpan>,
    ) {
        let event = AgentEvent::ToolStart(Box::new(start));
        assert_eq!(
            SessionActivity::of(&event),
            Some(SessionActivity::ToolStart {
                id: CALL_ID.into(),
                tool: MCP_TOOL.into(),
                header,
            })
        );
    }

    #[test_case(AgentEvent::ThinkingDelta { text: UPDATE.into() }, SessionActivity::Thinking ; "thinking_without_its_text")]
    #[test_case(AgentEvent::ProgressUpdate { text: UPDATE.into() }, SessionActivity::Note(UPDATE.into()) ; "a_note")]
    #[test_case(
        AgentEvent::Retry { attempt: ATTEMPT, message: format!("{RETRY_REASON}\n{RETRY_BODY}"), delay_ms: 0 },
        SessionActivity::Retry { attempt: ATTEMPT, message: RETRY_REASON.into() }
        ; "a_retry_with_the_first_line_of_its_reason"
    )]
    fn an_event_becomes_what_the_card_shows(event: AgentEvent, activity: SessionActivity) {
        assert_eq!(SessionActivity::of(&event), Some(activity));
    }

    #[test]
    fn news_of_a_call_the_card_never_saw_changes_nothing() {
        let mut card = card(DEFAULT_LINES);
        done(&mut card, "elsewhere", true);
        card.apply(SessionActivity::ToolHeader {
            id: "elsewhere".into(),
            header: vec![span(DRAWN, DRAWN_STYLE)],
        });
        assert!(card.quiet());
        assert!(!card.dirty);
    }

    #[test]
    fn a_redrawn_header_keeps_the_tool_name_and_the_mark() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        done(&mut card, ID, true);
        card.apply(SessionActivity::ToolHeader {
            id: ID.into(),
            header: vec![span(DRAWN, DRAWN_STYLE)],
        });
        let prefix = prefix();
        assert_eq!(
            styles(&card.frame().lines[0]),
            [
                (FINISHED_MARK, STYLE_SUCCESS),
                (prefix.as_str(), STYLE_PREFIX),
                (DRAWN, DRAWN_STYLE)
            ]
        );
    }

    #[test_case(&["Checking callers\nthen the rest"], "Checking callers" ; "the_first_line_of_the_segment")]
    #[test_case(&["half", " a line"], "half a line" ; "pieces_of_one_line")]
    #[test_case(&["first\n", "second"], "first" ; "later_lines_never_replace_it")]
    #[test_case(&["\n  \n---\nkeep me  \n"], "keep me" ; "blank_and_rule_lines_are_skipped")]
    #[test_case(&["## Plan"], "Plan" ; "a_heading")]
    #[test_case(&["> - item"], "item" ; "a_quoted_bullet")]
    #[test_case(&["*", "*Bold"], "Bold" ; "emphasis_split_across_pieces")]
    #[test_case(&["1", "2. step"], "step" ; "a_list_number_split_across_pieces")]
    #[test_case(&["3.5 seconds"], "3.5 seconds" ; "a_number_that_is_no_list_marker")]
    fn the_now_line_shows_the_first_line_with_words(pieces: &[&str], shown: &str) {
        let mut card = card(DEFAULT_LINES);
        for piece in pieces {
            text(&mut card, piece);
        }
        assert_eq!(
            styles(&last_row(&card)),
            [(RUNNING_MARK, STYLE_SPINNER), (shown, STYLE_TOOL)]
        );
    }

    #[test_case(vec![SessionActivity::Thinking, SessionActivity::Text(REPLY.into())], REPLY ; "text_after_thinking")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::Thinking], THINKING ; "thinking_after_text")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::Note(UPDATE.into())], UPDATE ; "a_note_replaces_the_text")]
    #[test_case(vec![SessionActivity::Note(UPDATE.into()), SessionActivity::Text(REPLY.into())], REPLY ; "text_after_a_note_starts_a_new_segment")]
    #[test_case(vec![SessionActivity::Text(format!("{UPDATE}\n")), SessionActivity::TurnDone, SessionActivity::Text(REPLY.into())], REPLY ; "text_after_a_turn_starts_a_new_segment")]
    fn the_newest_activity_holds_the_now_line(activities: Vec<SessionActivity>, shown: &str) {
        let mut card = card(DEFAULT_LINES);
        for activity in activities {
            card.apply(activity);
        }
        assert_eq!(frame_text(&card), [now_row(shown)]);
    }

    #[test]
    fn a_retry_says_why_then_which_attempt() {
        let mut card = card(DEFAULT_LINES);
        text(&mut card, REPLY);
        card.apply(SessionActivity::Retry {
            attempt: ATTEMPT,
            message: RETRY_REASON.into(),
        });
        let attempt = format!("{RETRYING}{ATTEMPT}{RETRY_END}");
        assert_eq!(
            styles(&last_row(&card)),
            [
                (RUNNING_MARK, STYLE_SPINNER),
                (RETRY_REASON, STYLE_ERROR_TEXT),
                (attempt.as_str(), STYLE_DIM)
            ]
        );
    }

    #[test]
    fn thinking_shows_its_label() {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::Thinking);
        assert_eq!(
            styles(&last_row(&card)),
            [(RUNNING_MARK, STYLE_SPINNER), (THINKING, STYLE_THINKING)]
        );
    }

    #[test_case(|card| card.apply(SessionActivity::TurnDone) ; "a_finished_turn")]
    #[test_case(|card| { start(card, ID); done(card, ID, true); } ; "a_call")]
    #[test_case(|card| { card.end(Ending::Cancelled); } ; "the_end_of_the_run")]
    fn the_now_line_goes_with(clear: fn(&mut Card)) {
        let mut card = card(DEFAULT_LINES);
        text(&mut card, REPLY);
        clear(&mut card);
        assert!(card.shown_now().is_none());
    }

    #[test]
    fn the_now_line_waits_for_the_running_calls() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        text(&mut card, REPLY);
        assert_eq!(frame_text(&card), [row(RUNNING_MARK, ID)]);
        done(&mut card, ID, true);
        assert_eq!(frame_text(&card), [row(FINISHED_MARK, ID), now_row(REPLY)]);
    }

    #[test_case("x", TEXT_CLIP_BYTES, false ; "at_the_cap")]
    #[test_case("x", TEXT_CLIP_BYTES + 1, true ; "one_past_the_cap")]
    #[test_case("→", TEXT_CLIP_BYTES, true ; "multibyte")]
    fn a_long_line_is_cut_on_a_character_with_an_ellipsis(unit: &str, count: usize, cut: bool) {
        let mut card = card(DEFAULT_LINES);
        for _ in 0..count {
            text(&mut card, unit);
        }
        let row = text_of(&last_row(&card));
        let shown = row.strip_prefix(RUNNING_MARK).unwrap();
        assert!(shown.len() <= TEXT_CLIP_BYTES, "{} bytes", shown.len());
        assert_eq!(shown.ends_with(ELLIPSIS), cut);
        let Some(Now {
            doing: Doing::Writing(line),
            ..
        }) = &card.now
        else {
            panic!("the text is not the now line");
        };
        assert!(line.text.len() <= TEXT_CLIP_BYTES + unit.len());
    }

    #[test_case(false, &["0", "1"] ; "calls_fill_the_room")]
    #[test_case(true, &["1"] ; "the_now_line_takes_the_oldest_row")]
    fn the_card_shows_its_newest_rows(thinking: bool, calls: &[&str]) {
        let mut card = card(2);
        for id in ["old", "0", "1"] {
            start(&mut card, id);
            done(&mut card, id, true);
        }
        if thinking {
            card.apply(SessionActivity::Thinking);
        }
        let rows: Vec<_> = calls
            .iter()
            .map(|id| row(FINISHED_MARK, id))
            .chain(thinking.then(|| now_row(THINKING)))
            .collect();
        assert_eq!(frame_text(&card), rows);
    }

    #[test_case(|card| start(card, ID) ; "a_running_call")]
    #[test_case(|card| card.apply(SessionActivity::Thinking) ; "the_now_line")]
    #[tokio::test(start_paused = true)]
    async fn a_step_shows_its_timer_from_ten_seconds_on(begin: fn(&mut Card)) {
        let mut card = card(DEFAULT_LINES);
        begin(&mut card);
        sleep(Duration::from_secs(TIMER_FROM_SECS - 1)).await;
        assert!(!text_of(&last_row(&card)).contains(TIMER_GAP));

        sleep(Duration::from_secs(1)).await;
        let timer = format!("{TIMER_GAP}{}", format_elapsed(TIMER_FROM_SECS));
        assert_eq!(
            styles(&last_row(&card)).last(),
            Some(&(timer.as_str(), STYLE_DIM))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_shown_timer_repaints_on_each_whole_second() {
        const TICKS: u64 = 3;
        let mut card = card(DEFAULT_LINES);
        let painted_at = paint_times(&card.buf);
        let (relay, mut feed) = unbounded_channel();
        relay.send(tool_start(ID)).unwrap();

        let started = Instant::now();
        let mut painter = Painter::new(&mut feed, Some(&mut card));
        painter
            .race(sleep(
                Duration::from_secs(TIMER_FROM_SECS + TICKS) - REFRESH,
            ))
            .await;
        drop(painter);

        let ticks = (TIMER_FROM_SECS..TIMER_FROM_SECS + TICKS)
            .map(|secs| started + Duration::from_secs(secs));
        assert_eq!(
            *painted_at.lock().unwrap(),
            iter::once(started).chain(ticks).collect::<Vec<_>>()
        );
    }

    #[test_case(Ending::Failed ; "failed")]
    #[test_case(Ending::Cancelled ; "cancelled")]
    #[tokio::test(start_paused = true)]
    async fn a_bad_ending_freezes_the_card_without_its_timers(ending: Ending) {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        sleep(Duration::from_secs(TIMER_FROM_SECS)).await;
        card.finish(Some(ending));
        assert_eq!(buf_text(&card.buf), [row(FINISHED_MARK, ID)]);
        assert_eq!(card.due(), None, "a frozen card never ticks");
    }

    #[test]
    fn a_bad_ending_drops_the_now_line() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        done(&mut card, ID, true);
        text(&mut card, REPLY);
        card.finish(Some(Ending::Failed));
        assert_eq!(buf_text(&card.buf), [row(FINISHED_MARK, ID)]);
    }

    #[test_case(|card| start(card, ID), None, &[] ; "a_good_run_hands_the_row_back")]
    #[test_case(|_| (), None, &[PLUGIN_FRAME] ; "a_quiet_good_run_touches_nothing")]
    #[test_case(|_| (), Some(Ending::Failed), &[PLUGIN_FRAME] ; "a_quiet_bad_run_touches_nothing")]
    #[test_case(|card| card.apply(SessionActivity::Thinking), Some(Ending::Failed), &[PLUGIN_FRAME] ; "an_unpainted_now_line_touches_nothing")]
    #[test_case(|card| { card.apply(SessionActivity::Thinking); card.paint(); }, Some(Ending::Failed), &[] ; "a_painted_now_line_goes_with_a_bad_run")]
    #[test_case(|card| { card.apply(SessionActivity::Thinking); card.paint(); card.apply(SessionActivity::TurnDone); }, None, &[] ; "a_painted_now_line_hands_the_row_back")]
    fn a_card_only_touches_the_buffer_once_it_has_something_to_show(
        run: fn(&mut Card),
        ending: Option<Ending>,
        left: &[&str],
    ) {
        let mut card = card(DEFAULT_LINES);
        card.buf
            .set_lines(vec![SnapshotLine::plain(PLUGIN_FRAME.into())]);
        run(&mut card);
        card.finish(ending);
        assert_eq!(buf_text(&card.buf), left);
    }

    #[test]
    fn every_line_of_the_card_is_head() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        card.apply(SessionActivity::Thinking);
        card.paint();
        let snapshot = card.buf.take();
        assert_eq!(snapshot.head, snapshot.lines.len());
    }

    #[test]
    fn a_prompt_on_the_same_buffer_goes_on_with_the_card() {
        let mut slot = Some(card(DEFAULT_LINES));
        let buf = Arc::clone(&slot.as_ref().unwrap().buf);
        let card = slot.as_mut().unwrap();
        start(card, ID);
        card.finish(Some(Ending::Cancelled));

        let view = View { buf, lines: 2 };
        let card = Card::for_view(&mut slot, view, OwedPaints::default());
        card.start();
        assert_eq!(card.lines, 2, "the new prompt's room counts");
        card.apply(SessionActivity::Thinking);
        card.paint();
        assert_eq!(
            buf_text(&card.buf),
            [row(FINISHED_MARK, ID), now_row(THINKING)]
        );

        let other = View {
            buf: Arc::new(SharedBuf::new()),
            lines: 2,
        };
        assert!(Card::for_view(&mut slot, other, OwedPaints::default()).quiet());
    }

    #[test]
    fn a_new_prompt_paints_what_an_old_one_still_owes_first() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        card.abandon();
        assert!(
            card.buf.is_empty(),
            "an abandoned card paints nothing itself"
        );
        card.start();
        assert_eq!(buf_text(&card.buf), [row(FINISHED_MARK, ID)]);
    }

    #[test_case(true, REFRESH ; "right_after_a_paint_waits_out_the_refresh")]
    #[test_case(false, Duration::ZERO ; "on_a_rested_card_paints_at_once")]
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_activity_lands_in_one_frame(just_painted: bool, wait: Duration) {
        let mut card = card(DEFAULT_LINES);
        card.paint();
        if !just_painted {
            sleep(REFRESH).await;
        }
        let painted_at = paint_times(&card.buf);
        let (relay, mut feed) = unbounded_channel();
        relay.send(tool_start(ID)).unwrap();
        relay
            .send(SessionActivity::ToolDone {
                id: ID.into(),
                ok: true,
            })
            .unwrap();
        for piece in ["a", "b"] {
            relay.send(SessionActivity::Text(piece.into())).unwrap();
        }

        let burst_at = Instant::now();
        let mut painter = Painter::new(&mut feed, Some(&mut card));
        painter.race(sleep(REFRESH * 2)).await;
        drop(painter);

        assert_eq!(*painted_at.lock().unwrap(), [burst_at + wait]);
        assert_eq!(buf_text(&card.buf), [row(FINISHED_MARK, ID), now_row("ab")]);
    }
}
