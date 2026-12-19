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
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::api::ui::buf::BufHandle;
use crate::api::util::convert::TableExt;

const MIN_LINES: usize = 1;
pub(crate) const DEFAULT_LINES: usize = 3;
const MAX_LINES: usize = 12;
const VIEW_OPT: &str = "view";
const LINES_OPT: &str = "lines";
const VIEW_TYPE_ERR: &str = "view must be a maki.ui.buf";
/// Every repaint wakes the buffer's Lua watchers, so the card paints at most
/// once this often. It matches how often the UI flushes shell output
/// (`STREAM_FLUSH_INTERVAL` in maki-ui's `app/shell.rs`). maki-lua does not
/// depend on maki-ui, so the two can't share one constant.
const REFRESH: Duration = Duration::from_millis(100);
/// Batch indents a child's card by 4 columns, so at this width each line
/// still fits one row of an 80-column terminal.
const LINE_COLS: usize = 72;
/// How much of a streamed line the card keeps: a row's worth even of 4-byte
/// characters.
const TEXT_CLIP_BYTES: usize = LINE_COLS * char::MAX_LEN_UTF8;
/// A step quicker than this needs no timer to say it is slow.
const TIMER_FROM_SECS: u64 = 10;

/// The marks of the chat's tool rows and of batch's children. The UI animates
/// a spinner-styled span, so a running row leads with a spinner.
pub(crate) const RUNNING_MARK: &str = "· ";
pub const FINISHED_MARK: &str = "● ";
/// Text the model wrote carries no mark once written, as in the chat, but
/// keeps the column so it lines up with the calls.
pub(crate) const TEXT_MARK: &str = "  ";
/// A tool row's prefix is its name and this, as in the chat (`bash> `).
const TOOL_PROMPT: &str = ">";
const HEADER_GAP: &str = " ";
const TIMER_GAP: &str = "  ";
/// A word, not a tool prompt, since thinking calls no tool.
const THINKING: &str = "thinking";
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

/// Measured cluster by cluster, the way the UI lays a row out, so measuring
/// and cutting always agree. A whole-string width can differ, and a cut by
/// characters can split an emoji from its selector or its joiner.
fn display_cols(text: &str) -> usize {
    text.graphemes(true).map(UnicodeWidthStr::width).sum()
}

fn width(spans: &[SnapshotSpan]) -> usize {
    spans.iter().map(|span| display_cols(&span.text)).sum()
}

/// One row of the card. The head gives way to what trails it, because the
/// timer and the thinking tail are what tell a stuck step from a busy one.
fn fitted(mut head: Vec<SnapshotSpan>, trailing: Vec<SnapshotSpan>) -> SnapshotLine {
    clip_to(&mut head, LINE_COLS.saturating_sub(width(&trailing)));
    head.extend(trailing);
    SnapshotLine { spans: head }
}

/// Cuts inside the span that crosses `cols` and drops the ones after it, so
/// every span left keeps its style.
fn clip_to(spans: &mut Vec<SnapshotSpan>, cols: usize) {
    if width(spans) <= cols {
        return;
    }
    let mut room = cols.saturating_sub(ELLIPSIS.width());
    let crossing = spans
        .iter()
        .map(|span| display_cols(&span.text))
        .take_while(|&span_width| {
            let fits = span_width <= room;
            if fits {
                room -= span_width;
            }
            fits
        })
        .count();
    spans.truncate(crossing + 1);
    let text = &mut spans[crossing].text;
    let cut = cut_at(text, room);
    text.truncate(cut);
    text.push_str(ELLIPSIS);
}

/// The byte where `text` passes `room` columns, between two clusters.
fn cut_at(text: &str, room: usize) -> usize {
    let mut used = 0;
    text.grapheme_indices(true)
        .find(|(_, cluster)| {
            used += cluster.width();
            used > room
        })
        .map_or(text.len(), |(at, _)| at)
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
        let mut head = Vec::with_capacity(self.header.len() + 2);
        head.push(span(mark, style));
        head.push(span(
            format!("{}{TOOL_PROMPT}{gap}", self.tool),
            STYLE_PREFIX,
        ));
        head.extend(self.header.iter().cloned());
        let trailing = match self.state {
            CallState::Running => timer(self.started, at).into_iter().collect(),
            _ => Vec::new(),
        };
        fitted(head, trailing)
    }
}

/// The first line with words in some streamed text, without the markdown that
/// opens it. Kept only up to [`TEXT_CLIP_BYTES`], so a long line never piles
/// up in memory.
#[derive(Default)]
struct FirstLine {
    text: String,
    complete: bool,
    /// Combining marks take bytes but no columns, so a line cut by what the
    /// card keeps may still fit its row and must say it was cut.
    cut: bool,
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
        let room = TEXT_CLIP_BYTES.saturating_sub(self.text.len());
        let kept = &piece[..piece.ceil_char_boundary(room)];
        let newly_cut = kept.len() < piece.len() && !self.cut;
        self.cut |= newly_cut;
        self.text.push_str(kept);
        let markers = self.text.len() - strip_markers(&self.text).len();
        self.text.replace_range(..markers, "");
        !kept.is_empty() || newly_cut
    }

    fn shown(&self) -> &str {
        self.text.trim_end()
    }
}

/// One row of what the subagent did, in the order it did it.
enum Step {
    Call(Call),
    /// The first line of some text the model wrote, or of a note.
    Text {
        line: FirstLine,
        writing: bool,
    },
}

impl Step {
    /// Text shows only once it has words, so markdown that opens it never
    /// takes a row of its own.
    fn shown(&self) -> bool {
        match self {
            Self::Call(_) => true,
            Self::Text { line, .. } => !line.shown().is_empty(),
        }
    }

    fn line(&self, at: Instant) -> SnapshotLine {
        match self {
            Self::Call(call) => call.line(at),
            Self::Text { line, writing } => {
                let mark = if *writing {
                    span(RUNNING_MARK, STYLE_SPINNER)
                } else {
                    span(TEXT_MARK, STYLE_TOOL)
                };
                let mut head = vec![mark, span(line.shown(), STYLE_TOOL)];
                if line.cut {
                    head.push(span(ELLIPSIS, STYLE_TOOL));
                }
                fitted(head, Vec::new())
            }
        }
    }
}

/// What the subagent waits on, under its steps while it lasts.
enum Waiting {
    Thinking,
    Retrying { attempt: u32, message: String },
}

struct Now {
    waiting: Waiting,
    since: Instant,
}

impl Now {
    /// The retry's attempt trails with the timer, so a long reason never
    /// hides which attempt this is.
    fn line(&self, at: Instant) -> SnapshotLine {
        let mut head = vec![span(RUNNING_MARK, STYLE_SPINNER)];
        let mut trailing = Vec::new();
        match &self.waiting {
            Waiting::Thinking => head.push(span(THINKING, STYLE_THINKING)),
            Waiting::Retrying { attempt, message } => {
                head.push(span(message.as_str(), STYLE_ERROR_TEXT));
                trailing.push(span(format!("{RETRYING}{attempt}{RETRY_END}"), STYLE_DIM));
            }
        }
        trailing.extend(timer(self.since, at));
        fitted(head, trailing)
    }
}

/// One card of a session: what it saw, and the buffer it paints.
pub(crate) struct Card {
    buf: Arc<SharedBuf>,
    /// Rows the card shows: the newest steps, then what the subagent waits on.
    lines: usize,
    steps: VecDeque<Step>,
    now: Option<Now>,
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
            steps: VecDeque::new(),
            now: None,
            painted: false,
            dirty: false,
            next_paint: Instant::now(),
            owed,
        }
    }

    /// A nudge prompt hands over the same buffer again and should keep the
    /// steps the last prompt showed. Another buffer starts afresh.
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

    /// The run waits on the model from its first moment, so the card says so
    /// at once instead of growing a row when the first token lands.
    fn start(&mut self) {
        // Runs before this prompt paints, so a frame owed by the prompt we
        // replace can never land on top of the new run.
        self.owed.paint();
        self.wait_on(Waiting::Thinking);
    }

    fn apply(&mut self, activity: SessionActivity) {
        if !matches!(activity, SessionActivity::Text(_)) {
            self.stop_writing();
        }
        match activity {
            SessionActivity::Text(piece) => {
                self.dirty |= self.now.take().is_some();
                match self.steps.back_mut() {
                    Some(Step::Text {
                        line,
                        writing: true,
                    }) => self.dirty |= line.push(&piece),
                    _ => self.push_step(Step::Text {
                        line: FirstLine::of(&piece),
                        writing: true,
                    }),
                }
            }
            SessionActivity::Thinking => {
                if !matches!(
                    self.now,
                    Some(Now {
                        waiting: Waiting::Thinking,
                        ..
                    })
                ) {
                    self.wait_on(Waiting::Thinking);
                }
            }
            SessionActivity::Note(text) => {
                self.now = None;
                self.push_step(Step::Text {
                    line: FirstLine::of(&text),
                    writing: false,
                });
            }
            SessionActivity::Retry { attempt, message } => {
                self.wait_on(Waiting::Retrying { attempt, message });
            }
            SessionActivity::ToolStart { id, tool, header } => {
                self.now = None;
                self.push_step(Step::Call(Call {
                    id,
                    tool,
                    header,
                    state: CallState::Running,
                    started: Instant::now(),
                }));
            }
            SessionActivity::ToolHeader { id, header } => {
                if let Some(call) = self.call(&id) {
                    call.header = header;
                    self.dirty = true;
                }
            }
            SessionActivity::ToolDone { id, ok } => {
                if let Some(call) = self
                    .call(&id)
                    .filter(|call| call.state == CallState::Running)
                {
                    call.state = if ok {
                        CallState::Done
                    } else {
                        CallState::Failed
                    };
                    self.dirty = true;
                }
            }
            SessionActivity::TurnDone => self.dirty |= self.now.take().is_some(),
        }
    }

    fn push_step(&mut self, step: Step) {
        if self.steps.len() == MAX_LINES {
            self.steps.pop_front();
        }
        self.steps.push_back(step);
        self.dirty = true;
    }

    fn call(&mut self, id: &str) -> Option<&mut Call> {
        self.steps.iter_mut().rev().find_map(|step| match step {
            Step::Call(call) if call.id == id => Some(call),
            _ => None,
        })
    }

    /// Text ends when anything else happens, and its spinner goes with it.
    fn stop_writing(&mut self) {
        if let Some(Step::Text { writing, .. }) = self.steps.back_mut()
            && *writing
        {
            *writing = false;
            self.dirty = true;
        }
    }

    /// A run that ends early never finishes its calls: the chat marks such
    /// rows cancelled too.
    fn cut_running_calls(&mut self) {
        for step in &mut self.steps {
            if let Step::Call(call) = step
                && call.state == CallState::Running
            {
                call.state = CallState::Cancelled;
            }
        }
    }

    fn wait_on(&mut self, waiting: Waiting) {
        self.now = Some(Now {
            waiting,
            since: Instant::now(),
        });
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

    /// Every run leaves its card on the row, to show what the subagent did. A
    /// good run's reply then swaps its `body` in for the card in one step,
    /// where emptying the card first would flash an empty row. A good run
    /// repaints even with nothing new, so a moved row lets go of its head.
    fn finish(&mut self, ending: Option<Ending>) {
        match ending {
            Some(_) => {
                if let Some(frame) = self.end() {
                    frame.paint();
                }
            }
            None => {
                self.stop_writing();
                self.dirty = false;
                if !self.quiet() {
                    self.frame().hand_back();
                }
            }
        }
    }

    /// Called from a `Drop`, which may run inside a GC sweep. See
    /// [`OwedPaints`] for why the frame must wait.
    fn abandon(&mut self) {
        if let Some(frame) = self.end() {
            self.owed.owe(frame);
        }
    }

    fn end(&mut self) -> Option<Frame> {
        self.now = None;
        self.stop_writing();
        self.cut_running_calls();
        self.dirty = false;
        // A card that never showed anything leaves the buffer to the plugin,
        // whose own frame says more than an empty card would.
        (!self.quiet()).then(|| self.frame())
    }

    fn quiet(&self) -> bool {
        !self.painted && self.shown_steps().next().is_none() && self.shown_now().is_none()
    }

    /// Thinking shows only before the first step: after one, the newest
    /// step says what the subagent works on. A retry always shows.
    fn shown_now(&self) -> Option<&Now> {
        self.now.as_ref().filter(|now| match now.waiting {
            Waiting::Thinking => !self.steps.iter().any(Step::shown),
            Waiting::Retrying { .. } => true,
        })
    }

    fn shown_steps(&self) -> impl Iterator<Item = &Step> + '_ {
        let room = self
            .lines
            .saturating_sub(usize::from(self.shown_now().is_some()));
        let shown = self.steps.iter().filter(|step| step.shown());
        let hidden = shown.clone().count().saturating_sub(room);
        shown.skip(hidden)
    }

    /// When each shown step that may need a timer began.
    fn timed_steps(&self) -> impl Iterator<Item = Instant> + '_ {
        self.shown_steps()
            .filter_map(|step| match step {
                Step::Call(call) if call.state == CallState::Running => Some(call.started),
                _ => None,
            })
            .chain(self.shown_now().map(|now| now.since))
    }

    fn frame(&self) -> Frame {
        let at = Instant::now();
        let lines = self
            .shown_steps()
            .map(|step| step.line(at))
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

    /// A moved row keeps no head of a finished card, since the answer reaches
    /// the chat as a notice.
    fn hand_back(self) {
        self.buf.set_lines_with_head(self.lines, 0);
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
    const OTHER_ID: &str = "cd";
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

    fn written(text: &str) -> String {
        format!("{TEXT_MARK}{text}")
    }

    fn last_row(card: &Card) -> SnapshotLine {
        card.frame().lines.pop().expect("the card shows no row")
    }

    fn timer_of(secs: u64) -> String {
        format!("{TIMER_GAP}{}", format_elapsed(secs))
    }

    #[test_case(|_| (), RUNNING_MARK, STYLE_SPINNER ; "running")]
    #[test_case(|card| done(card, ID, true), FINISHED_MARK, STYLE_SUCCESS ; "succeeded")]
    #[test_case(|card| done(card, ID, false), FINISHED_MARK, STYLE_ERROR ; "failed")]
    #[test_case(|card| { card.end(); }, FINISHED_MARK, STYLE_CANCELLED ; "cut_off_by_the_run")]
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
            styles(&card.frame().lines[0])[..3],
            [
                (mark, style),
                (prefix.as_str(), STYLE_PREFIX),
                (ID, STYLE_TOOL)
            ]
        );
    }

    /// Its input still streams, so it has no header yet, and a row for it
    /// would only blank the call before it until it starts.
    #[test]
    fn a_pending_call_waits_for_its_start() {
        let pending = AgentEvent::ToolPending {
            id: ID.into(),
            name: TOOL.into(),
        };
        assert_eq!(SessionActivity::of(&pending), None);
    }

    #[test]
    fn a_retry_shows_itself_under_the_calls() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        done(&mut card, ID, true);
        card.apply(SessionActivity::Retry {
            attempt: ATTEMPT,
            message: RETRY_REASON.into(),
        });
        assert_eq!(
            frame_text(&card),
            [
                row(FINISHED_MARK, ID),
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
            styles(&card.frame().lines[0])[..3],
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
    fn text_shows_its_first_line_with_words(pieces: &[&str], shown: &str) {
        let mut card = card(DEFAULT_LINES);
        for piece in pieces {
            text(&mut card, piece);
        }
        assert_eq!(
            styles(&last_row(&card)),
            [(RUNNING_MARK, STYLE_SPINNER), (shown, STYLE_TOOL)]
        );
    }

    #[test_case(vec![SessionActivity::Thinking, SessionActivity::Text(REPLY.into())], vec![now_row(REPLY)] ; "text_after_thinking")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::Thinking], vec![written(REPLY)] ; "thinking_after_text")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::Note(UPDATE.into())], vec![written(REPLY), written(UPDATE)] ; "a_note_after_the_text")]
    #[test_case(vec![SessionActivity::Note(UPDATE.into()), SessionActivity::Text(REPLY.into())], vec![written(UPDATE), now_row(REPLY)] ; "text_after_a_note")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::TurnDone], vec![written(REPLY)] ; "a_finished_turn_keeps_its_text")]
    #[test_case(vec![SessionActivity::Text(UPDATE.into()), SessionActivity::TurnDone, SessionActivity::Text(REPLY.into())], vec![written(UPDATE), now_row(REPLY)] ; "text_after_a_turn")]
    #[test_case(vec![SessionActivity::Text("\n## ".into())], Vec::new() ; "text_without_words_takes_no_row")]
    fn steps_show_in_the_order_they_happened(activities: Vec<SessionActivity>, rows: Vec<String>) {
        let mut card = card(DEFAULT_LINES);
        for activity in activities {
            card.apply(activity);
        }
        assert_eq!(frame_text(&card), rows);
    }

    #[test]
    fn text_then_its_calls_keep_the_newest_rows() {
        let mut card = card(DEFAULT_LINES);
        text(&mut card, UPDATE);
        card.apply(SessionActivity::TurnDone);
        text(&mut card, REPLY);
        card.apply(SessionActivity::TurnDone);
        start(&mut card, ID);
        done(&mut card, ID, true);
        start(&mut card, OTHER_ID);
        assert_eq!(
            frame_text(&card),
            [
                written(REPLY),
                row(FINISHED_MARK, ID),
                row(RUNNING_MARK, OTHER_ID)
            ]
        );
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
    fn thinking_before_any_call_takes_its_own_row() {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::Thinking);
        assert_eq!(
            styles(&last_row(&card)),
            [(RUNNING_MARK, STYLE_SPINNER), (THINKING, STYLE_THINKING)]
        );
    }

    /// A thinking row or tail under a finished call read as the call itself
    /// thinking, and its clock repainted the card every second.
    #[test]
    fn thinking_after_a_call_leaves_the_card_to_the_call() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        done(&mut card, ID, true);
        card.apply(SessionActivity::Thinking);
        assert_eq!(frame_text(&card), [row(FINISHED_MARK, ID)]);
        assert_eq!(card.timed_steps().count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_header_gives_way_to_its_timer() {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::ToolStart {
            id: ID.into(),
            tool: TOOL.into(),
            header: vec![
                span(DRAWN, DRAWN_STYLE),
                span(UPDATE.repeat(LINE_COLS), STYLE_TOOL),
                span(REPLY, DRAWN_STYLE),
            ],
        });
        sleep(Duration::from_secs(TIMER_FROM_SECS)).await;
        let row = last_row(&card);
        let text = text_of(&row);
        assert!(
            text.ends_with(&format!("{ELLIPSIS}{}", timer_of(TIMER_FROM_SECS))),
            "{text}"
        );
        assert_eq!(display_cols(&text), LINE_COLS);
        let kept_styles: Vec<_> = styles(&row).into_iter().map(|(_, style)| style).collect();
        assert_eq!(
            kept_styles,
            [
                STYLE_SPINNER,
                STYLE_PREFIX,
                DRAWN_STYLE,
                STYLE_TOOL,
                STYLE_DIM
            ],
            "the cut span keeps its style and the span past it goes"
        );
    }

    #[test_case("⚠\u{fe0f}" ; "an_emoji_with_its_presentation_selector")]
    #[test_case("👩\u{200d}💻" ; "a_zwj_sequence")]
    fn a_long_header_of_emoji_fills_its_row_without_splitting_one(emoji: &str) {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::ToolStart {
            id: ID.into(),
            tool: TOOL.into(),
            header: vec![span(emoji.repeat(LINE_COLS), STYLE_TOOL)],
        });
        let row = text_of(&last_row(&card));
        let kept = row
            .strip_prefix(&format!("{RUNNING_MARK}{}", prefix()))
            .and_then(|header| header.strip_suffix(ELLIPSIS))
            .expect("the header is not cut");
        assert!(
            kept.graphemes(true).all(|cluster| cluster == emoji),
            "{row}"
        );
        let used = display_cols(&row);
        assert!(
            used <= LINE_COLS && used + display_cols(emoji) > LINE_COLS,
            "{used} columns"
        );
    }

    #[test_case(|card| start(card, ID) ; "a_call")]
    #[test_case(|card| card.apply(SessionActivity::Thinking) ; "thinking")]
    #[test_case(|card| { card.end(); } ; "the_end_of_the_run")]
    fn written_text_keeps_its_row_without_its_spinner(next: fn(&mut Card)) {
        let mut card = card(DEFAULT_LINES);
        text(&mut card, REPLY);
        next(&mut card);
        assert_eq!(frame_text(&card)[0], written(REPLY));
    }

    #[test_case("x", LINE_COLS - RUNNING_MARK.width(), false ; "a_full_row")]
    #[test_case("x", LINE_COLS - RUNNING_MARK.width() + 1, true ; "one_past_the_row")]
    #[test_case("界", LINE_COLS, true ; "wide_characters")]
    #[test_case("→", TEXT_CLIP_BYTES, true ; "past_what_the_card_keeps")]
    #[test_case("\u{e01}\u{e34}\u{e48}", TEXT_CLIP_BYTES, true ; "past_what_the_card_keeps_though_its_marks_fit_the_row")]
    fn a_long_line_is_cut_to_one_row_with_an_ellipsis(unit: &str, count: usize, cut: bool) {
        let mut card = card(DEFAULT_LINES);
        for _ in 0..count {
            text(&mut card, unit);
        }
        let row = text_of(&last_row(&card));
        let cols = display_cols(&row);
        assert!(cols <= LINE_COLS, "{cols} columns");
        assert_eq!(row.ends_with(ELLIPSIS), cut);
        let Some(Step::Text { line, .. }) = card.steps.back() else {
            panic!("the text is not a step");
        };
        assert!(line.text.len() <= TEXT_CLIP_BYTES + unit.len());
    }

    #[test_case(SessionActivity::Thinking, vec![row(FINISHED_MARK, "0"), row(FINISHED_MARK, "1")] ; "thinking_leaves_the_rows_to_calls")]
    #[test_case(SessionActivity::Text(REPLY.into()), vec![row(FINISHED_MARK, "1"), now_row(REPLY)] ; "a_written_line_takes_the_oldest_row")]
    fn the_card_shows_its_newest_rows(activity: SessionActivity, rows: Vec<String>) {
        let mut card = card(2);
        for id in ["old", "0", "1"] {
            start(&mut card, id);
            done(&mut card, id, true);
        }
        card.apply(activity);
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
        let timer = timer_of(TIMER_FROM_SECS);
        assert_eq!(
            styles(&last_row(&card)).last(),
            Some(&(timer.as_str(), STYLE_DIM))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_thinks_from_its_start_and_repaints_each_whole_second() {
        const TICKS: u64 = 3;
        let mut card = card(DEFAULT_LINES);
        let painted_at = paint_times(&card.buf);
        let (_relay, mut feed) = unbounded_channel();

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
        assert_eq!(
            buf_text(&card.buf),
            [format!(
                "{}{}",
                now_row(THINKING),
                timer_of(TIMER_FROM_SECS + TICKS - 1)
            )]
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
    fn a_bad_ending_keeps_the_text_after_its_calls() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        done(&mut card, ID, true);
        text(&mut card, REPLY);
        card.finish(Some(Ending::Failed));
        assert_eq!(
            buf_text(&card.buf),
            [row(FINISHED_MARK, ID), written(REPLY)]
        );
    }

    #[test_case(|card| { start(card, ID); card.paint(); done(card, ID, true); card.apply(SessionActivity::TurnDone); }, None, vec![row(FINISHED_MARK, ID)] ; "a_good_run_paints_its_last_change_for_the_reply_to_replace")]
    #[test_case(|card| { card.start(); text(card, REPLY); card.paint(); card.apply(SessionActivity::TurnDone); }, None, vec![written(REPLY)] ; "a_good_run_keeps_its_written_line")]
    #[test_case(|card| { card.start(); card.paint(); card.apply(SessionActivity::TurnDone); }, None, Vec::new() ; "a_turn_that_only_thought_leaves_no_line")]
    #[test_case(|_| (), None, vec![PLUGIN_FRAME.to_owned()] ; "a_quiet_good_run_touches_nothing")]
    #[test_case(|_| (), Some(Ending::Failed), vec![PLUGIN_FRAME.to_owned()] ; "a_quiet_bad_run_touches_nothing")]
    #[test_case(|card| card.start(), Some(Ending::Failed), vec![PLUGIN_FRAME.to_owned()] ; "a_run_that_never_painted_touches_nothing")]
    #[test_case(|card| { card.start(); card.paint(); }, Some(Ending::Failed), Vec::new() ; "a_painted_now_line_goes_with_a_bad_run")]
    fn a_finished_card_leaves_the_buffer(
        run: fn(&mut Card),
        ending: Option<Ending>,
        left: Vec<String>,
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
        card.paint();
        assert_eq!(buf_text(&card.buf), [row(FINISHED_MARK, ID)]);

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

    /// The run's opening frame paints at once, so the burst lands either
    /// right after it or on a card that has rested since.
    #[test_case(Duration::ZERO, REFRESH ; "right_after_a_paint_waits_out_the_refresh")]
    #[test_case(REFRESH, Duration::ZERO ; "on_a_rested_card_paints_at_once")]
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_activity_lands_in_one_frame(rest: Duration, wait: Duration) {
        let mut card = card(DEFAULT_LINES);
        let painted_at = paint_times(&card.buf);
        let (relay, mut feed) = unbounded_channel();
        let burst = async move {
            sleep(rest).await;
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
            sleep(REFRESH * 2).await;
        };

        let started = Instant::now();
        let mut painter = Painter::new(&mut feed, Some(&mut card));
        painter.race(burst).await;
        drop(painter);

        assert_eq!(
            *painted_at.lock().unwrap(),
            [started, started + rest + wait]
        );
        assert_eq!(buf_text(&card.buf), [row(FINISHED_MARK, ID), now_row("ab")]);
    }
}
