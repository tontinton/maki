//! The live card a `:prompt()` paints into the buffer a plugin hands it as
//! `view`. The card lives in Rust, so the plugin's Lua never sees the stream of
//! tokens behind it.

use std::collections::VecDeque;
use std::future::Future;
use std::iter;
use std::mem;
use std::ops::Range;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::FutureExt;
use maki_agent::{
    AgentEvent, BufferSnapshot, SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle, ToolStartEvent,
    reveal_style,
};
use maki_providers::format_elapsed;
use mlua::{Function, Lua, Result as LuaResult, Table, Value as LuaValue};
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{Duration, Instant, sleep_until};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::api::agent::{Progress, SessionStats};
use crate::api::tool::compact_line;
use crate::api::ui::buf::BufHandle;
use crate::api::ui::terminal_cells;
use crate::api::util::convert::TableExt;
use crate::runtime::recv_ready;

const MIN_LINES: usize = 1;
pub(crate) const DEFAULT_LINES: usize = 3;
const MAX_LINES: usize = 12;
/// Entries the card keeps for "all steps". Its counters go on past them.
const HISTORY: usize = 24;
const VIEW_OPT: &str = "view";
const LINES_OPT: &str = "lines";
const VIEW_TYPE_ERR: &str = "view must be a maki.ui.buf";
/// Every repaint wakes the buffer's Lua watchers. As often as maki-ui flushes
/// shell output (`STREAM_FLUSH_INTERVAL` in its `app/shell.rs`).
const REFRESH: Duration = Duration::from_millis(100);
/// In a batch a card starts 4 columns in: 2 of chat gutter, 2 of indent. The
/// right edge keeps 2 free, so both sides breathe the same.
const ROW_CHROME_COLS: usize = 6;
const MIN_ROW_COLS: usize = 20;
/// A streamed line may never end, and no terminal row shows more than this.
const TEXT_CLIP_BYTES: usize = 1024;
const TAIL_BYTES: usize = 4096;
const OUTPUT_LINES: usize = 6;
const PROSE_ROWS: usize = 8;
/// A text's row key, then one per wrapped row of its tail, which wraps to at
/// most one row per byte and one more.
const PROSE_KEYS: u64 = TAIL_BYTES as u64 + 2;
const TIMER_FROM_SECS: u64 = 10;
const SLOT_GAP: usize = 2;

/// The chat's marks. The UI animates the spinner-styled running one.
const RUNNING_MARK: &str = "· ";
pub const FINISHED_MARK: &str = "● ";
const THOUGHT_MARK: &str = "∴ ";
pub(crate) const TEXT_MARK: &str = "› ";
const TOOL_PROMPT: &str = ">";
const HEADER_GAP: &str = " ";
const TIMER_GAP: &str = "  ";
const THINKING: &str = "thinking";
const RETRYING: &str = " · retrying (#";
const RETRY_END: &str = ")";
const ELLIPSIS: &str = "…";
const MARKDOWN_MARKERS: [char; 6] = ['#', '>', '-', '*', '_', '`'];
const LIST_NUMBER_ENDS: [char; 2] = ['.', ')'];
const EMPHASIS_MARKS: [char; 2] = ['*', '_'];
const CODE_MARK: char = '`';
/// Followed by a space they end a sentence, as a newline does.
const SENTENCE_ENDS: [char; 3] = ['.', '?', '!'];
const SPACE: char = ' ';
pub(crate) const STATS_MARK: &str = "⋯ ";
const ALL_STEPS: &str = "▾ all steps";
const STAT_SEP: &str = " · ";
const EARLIER: &str = " earlier";
const TURN_WORDS: [&str; 2] = ["turn", "turns"];
const CALL_WORDS: [&str; 2] = ["call", "calls"];
const LINE_WORDS: [&str; 2] = ["line", "lines"];
const EARLIER_LINE_WORDS: [&str; 2] = ["earlier line", "earlier lines"];
const FAILED: &str = "failed";
const CANCELLED: &str = "cancelled";
const GAP_MARK: &str = "┄ ";
const GAP_END: &str = " more ┄";
const EVICTED_END: &str = " earlier · /tasks";
pub(crate) const DETAIL_GUTTER: &str = "  │ ";
const DIFF_ADDED: char = '+';
const DIFF_REMOVED: char = '-';
pub(crate) const STYLE_TOOL: &str = "tool";
const STYLE_DIM: &str = "dim";
const STYLE_SPINNER: &str = "spinner";
const STYLE_THINKING: &str = "thinking";
const STYLE_PREFIX: &str = "tool_prefix";
const STYLE_SUCCESS: &str = "tool_success";
const STYLE_ERROR: &str = "tool_error";
const STYLE_CANCELLED: &str = "tool_cancelled";
const STYLE_ERROR_TEXT: &str = "error";
const STYLE_ANNOTATION: &str = "tool_annotation";
const STYLE_SUCCESS_DIM: &str = "tool_success_dim";
const STYLE_ERROR_DIM: &str = "tool_error_dim";

/// One counter for the whole process, so two cards merged into one batch
/// board never share a reveal key.
static REVEAL_KEYS: AtomicU64 = AtomicU64::new(0);

/// What a session did that its card shows. A call never brings its input or
/// its whole output, so a call that writes a big file does not copy it here.
#[derive(Debug, PartialEq)]
pub(crate) enum SessionActivity {
    Text(String),
    Thinking(String),
    Note(String),
    Retry {
        attempt: u32,
        message: String,
    },
    ToolStart {
        id: String,
        tool: Arc<str>,
        header: Vec<SnapshotSpan>,
        /// The tool named what its card shows, so a redrawn header leaves it.
        pinned: bool,
    },
    ToolHeader {
        id: String,
        header: Vec<SnapshotSpan>,
    },
    ToolOutput {
        id: String,
        tail: OutputTail,
    },
    ToolDone {
        id: String,
        ok: bool,
        annotation: Option<String>,
        tail: OutputTail,
    },
    TurnDone,
    /// A click on the last frame, counted as `ev.row` is: 1 is its first line.
    Click(usize),
    Progress(Progress),
}

impl SessionActivity {
    pub(crate) fn of(event: &AgentEvent) -> Option<Self> {
        Some(match event {
            AgentEvent::TextDelta { text } => Self::Text(text.clone()),
            AgentEvent::ThinkingDelta { text } => Self::Thinking(text.clone()),
            AgentEvent::ProgressUpdate { text } => Self::Note(text.clone()),
            AgentEvent::Retry {
                attempt, message, ..
            } => Self::Retry {
                attempt: *attempt,
                message: message.lines().next().unwrap_or_default().to_owned(),
            },
            AgentEvent::ToolStart(start) => {
                let compact_header = start.compact_header.as_deref().and_then(compact_line);
                Self::ToolStart {
                    id: start.id.clone(),
                    tool: Arc::clone(&start.tool),
                    pinned: compact_header.is_some(),
                    header: compact_header
                        .map_or_else(|| drawn_header(start), |line| vec![span(line, STYLE_TOOL)]),
                }
            }
            AgentEvent::ToolHeaderSnapshot { id, snapshot, .. } => Self::ToolHeader {
                id: id.clone(),
                header: first_line(snapshot)?,
            },
            AgentEvent::ToolOutput { id, content } => Self::ToolOutput {
                id: id.clone(),
                tail: OutputTail::of(content),
            },
            // A failed call's output annotation only counts the lines of its
            // error, which says less than the word `failed`.
            AgentEvent::ToolDone(done) => Self::ToolDone {
                id: done.id.clone(),
                ok: !done.is_error,
                annotation: done.annotation.clone().or_else(|| {
                    if done.is_error {
                        None
                    } else {
                        done.output.annotation()
                    }
                }),
                tail: OutputTail::of(&done.output.as_display_text()),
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

/// The UI animates every spinner-styled span, so a spinner the tool drew
/// would keep spinning on the card after its call finished.
fn first_line(snapshot: &BufferSnapshot) -> Option<Vec<SnapshotSpan>> {
    let line = snapshot.lines.first()?;
    let held_still = |drawn: &SnapshotSpan| match &drawn.style {
        SpanStyle::Named(style) if style == STYLE_SPINNER => span(drawn.text.clone(), STYLE_TOOL),
        _ => drawn.clone(),
    };
    line.spans
        .iter()
        .any(|span| !span.text.trim().is_empty())
        .then(|| line.spans.iter().map(held_still).collect())
}

/// The last lines of a call's output, each cut to what a row can show.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct OutputTail {
    lines: Vec<String>,
    earlier: usize,
}

impl OutputTail {
    pub(crate) fn of(output: &str) -> Self {
        let output = output.trim_end();
        let earlier = output.lines().count().saturating_sub(OUTPUT_LINES);
        let lines = output
            .lines()
            .skip(earlier)
            .map(|line| line[..line.floor_char_boundary(TEXT_CLIP_BYTES)].to_owned())
            .collect();
        Self { lines, earlier }
    }
}

fn span(text: impl Into<String>, style: &str) -> SnapshotSpan {
    SnapshotSpan {
        text: text.into(),
        style: SpanStyle::Named(style.to_owned()),
    }
}

fn revealed(text: impl Into<String>, key: u64, style: &str) -> SnapshotSpan {
    SnapshotSpan {
        text: text.into(),
        style: reveal_style(key, style),
    }
}

fn reveal_keys(count: u64) -> u64 {
    REVEAL_KEYS.fetch_add(count, Ordering::Relaxed)
}

fn counted(count: usize, [one, many]: [&str; 2]) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Cluster by cluster, as the UI lays a row out, so measuring and cutting
/// agree and a cut never splits an emoji from its selector or its joiner.
fn display_cols(text: &str) -> usize {
    text.graphemes(true).map(UnicodeWidthStr::width).sum()
}

fn width(spans: &[SnapshotSpan]) -> usize {
    spans.iter().map(|span| display_cols(&span.text)).sum()
}

fn terminal_row_cols() -> usize {
    let (cols, _) = terminal_cells();
    usize::from(cols)
        .saturating_sub(ROW_CHROME_COLS)
        .max(MIN_ROW_COLS)
}

/// One row of the card. The head gives way to what trails it, because the
/// timer and the retry's attempt are what tell a stuck step from a busy one.
fn fitted(mut head: Vec<SnapshotSpan>, trailing: Vec<SnapshotSpan>, cols: usize) -> SnapshotLine {
    clip_to(&mut head, cols.saturating_sub(width(&trailing)));
    head.extend(trailing);
    SnapshotLine { spans: head }
}

/// A row with `slot` flush right, so the results of a column of calls line up.
fn slotted(mut head: Vec<SnapshotSpan>, slot: Vec<SnapshotSpan>, cols: usize) -> SnapshotLine {
    if !slot.is_empty() {
        let slot_cols = width(&slot);
        clip_to(&mut head, cols.saturating_sub(slot_cols + SLOT_GAP));
        let pad = cols.saturating_sub(width(&head) + slot_cols);
        head.push(span(HEADER_GAP.repeat(pad), STYLE_DIM));
    }
    fitted(head, slot, cols)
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
    text.truncate(cut_at(text, room));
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

/// `text` word-wrapped to `cols`. A word wider than a row is cut.
fn wrap(text: &str, cols: usize) -> Vec<&str> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_end();
        let first = rows.len();
        while display_cols(rest) > cols {
            // A cluster wider than a row still takes one, or `rest` never shrinks.
            let cut = match cut_at(rest, cols) {
                0 => rest.graphemes(true).next().map_or(rest.len(), str::len),
                cut => cut,
            };
            let (row, next) = match rest[..cut].rfind(SPACE) {
                Some(space) if space > 0 => rest.split_at(space),
                _ => rest.split_at(cut),
            };
            rows.push(row.trim_end());
            rest = next.trim_start();
        }
        if !rest.is_empty() || rows.len() == first {
            rows.push(rest);
        }
    }
    rows
}

/// A line without the markdown that opens it, list numbers included.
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

/// `text` without code marks and doubled emphasis marks. A lone emphasis mark
/// at its end may pair with the next piece, so it waits, and what a growing
/// text shows only ever grows.
fn plain(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let marker = c == CODE_MARK
            || EMPHASIS_MARKS.contains(&c)
                && (chars.next_if_eq(&c).is_some() || chars.peek().is_none());
        if !marker {
            shown.push(c);
        }
    }
    shown
}

/// The last sentence with words in `text`, and the byte it starts at. Once a
/// sentence ends the next one is still empty, so this stays on the one that
/// ended until the next has words.
fn last_sentence(text: &str) -> Option<(usize, &str)> {
    let ends = text
        .char_indices()
        .filter(|&(at, c)| {
            c == '\n'
                || (SENTENCE_ENDS.contains(&c) && text[at + c.len_utf8()..].starts_with(SPACE))
        })
        .map(|(at, c)| at + c.len_utf8());
    let mut start = 0;
    let mut last = None;
    for end in ends.chain(iter::once(text.len())) {
        let sentence = strip_markers(text[start..end].trim_end());
        if !sentence.is_empty() {
            last = Some((start, sentence));
        }
        start = end;
    }
    last
}

fn timer(since: Instant, at: Instant) -> Option<String> {
    let secs = at.saturating_duration_since(since).as_secs();
    (secs >= TIMER_FROM_SECS).then(|| format_elapsed(secs))
}

/// A call's annotation, with the counts of a diff stat in their colors.
fn annotated(annotation: &str) -> Vec<SnapshotSpan> {
    let count = |word: &str| {
        word.get(1..)
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    };
    annotation
        .split_inclusive(SPACE)
        .map(|piece| {
            let word = piece.trim_end();
            let style = match word.chars().next() {
                Some(DIFF_ADDED) if count(word) => STYLE_SUCCESS_DIM,
                Some(DIFF_REMOVED) if count(word) => STYLE_ERROR_DIM,
                _ => STYLE_ANNOTATION,
            };
            span(piece, style)
        })
        .collect()
}

/// An open entry's rows under a gutter, after a count of those left out.
fn details(
    earlier: usize,
    rows: impl Iterator<Item = SnapshotSpan>,
    cols: usize,
) -> Vec<SnapshotLine> {
    let count = (earlier > 0).then(|| {
        let text = format!("{ELLIPSIS} {}", counted(earlier, EARLIER_LINE_WORDS));
        span(text, STYLE_DIM)
    });
    count
        .into_iter()
        .chain(rows)
        .map(|content| {
            fitted(
                vec![span(DETAIL_GUTTER, STYLE_DIM), content],
                Vec::new(),
                cols,
            )
        })
        .collect()
}

/// Too short to need a fit.
fn note_line(text: String) -> SnapshotLine {
    SnapshotLine {
        spans: vec![span(text, STYLE_DIM)],
    }
}

pub(crate) struct View {
    pub(super) buf: Arc<SharedBuf>,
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
    pinned: bool,
    state: CallState,
    started: Instant,
    annotation: Option<String>,
    tail: OutputTail,
}

impl Call {
    fn line(&self, at: Instant, cols: usize) -> SnapshotLine {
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
        let prefix = span(format!("{}{TOOL_PROMPT}{gap}", self.tool), STYLE_PREFIX);
        let head = [span(mark, style), prefix]
            .into_iter()
            .chain(self.header.iter().cloned())
            .collect();
        slotted(head, self.slot(at), cols)
    }

    fn slot(&self, at: Instant) -> Vec<SnapshotSpan> {
        match self.state {
            CallState::Running => timer(self.started, at)
                .map(|timer| vec![span(timer, STYLE_DIM)])
                .unwrap_or_default(),
            CallState::Done => self
                .annotation
                .as_deref()
                .map(annotated)
                .unwrap_or_default(),
            CallState::Failed => vec![span(
                self.annotation.as_deref().unwrap_or(FAILED),
                STYLE_ERROR_DIM,
            )],
            CallState::Cancelled => vec![span(CANCELLED, STYLE_CANCELLED)],
        }
    }

    fn details(&self, cols: usize) -> Vec<SnapshotLine> {
        let lines = self
            .tail
            .lines
            .iter()
            .map(|line| span(line.as_str(), STYLE_DIM));
        details(self.tail.earlier, lines, cols)
    }
}

/// The newest [`TAIL_BYTES`] of a thought or a text, for its open rows.
struct Prose {
    text: String,
    /// Bytes cut off the front, so a place in `text` maps to one in the whole.
    dropped: usize,
    keys: u64,
}

impl Default for Prose {
    fn default() -> Self {
        Self {
            text: String::new(),
            dropped: 0,
            keys: reveal_keys(PROSE_KEYS),
        }
    }
}

impl Prose {
    fn push(&mut self, piece: &str) {
        self.text.push_str(piece);
        let excess = self.text.len().saturating_sub(TAIL_BYTES);
        if excess > 0 {
            let cut = self.text.ceil_char_boundary(excess);
            self.text.drain(..cut);
            self.dropped += cut;
        }
    }

    /// A key per wrapped row, so each row types on as it grows.
    fn details(&self, style: &str, cols: usize) -> Vec<SnapshotLine> {
        let rows = wrap(
            self.text.trim(),
            cols.saturating_sub(display_cols(DETAIL_GUTTER)),
        );
        let earlier = rows.len().saturating_sub(PROSE_ROWS);
        let shown = (earlier..)
            .zip(&rows[earlier..])
            .map(|(at, row)| revealed(*row, self.keys + 1 + at as u64, style));
        details(earlier, shown, cols)
    }
}

/// What the model thought, shown by its newest sentence: the one it is on
/// while it thinks, its conclusion once it is done.
#[derive(Default)]
struct Thought {
    prose: Prose,
    /// Where the shown sentence starts in the whole thought, and its reveal
    /// key. A new sentence takes a new key, so each key's text only grows.
    sentence: Option<(usize, u64)>,
}

impl Thought {
    fn push(&mut self, piece: &str) {
        self.prose.push(piece);
        let start = last_sentence(&self.prose.text).map(|(at, _)| self.prose.dropped + at);
        if start != self.sentence.map(|(at, _)| at) {
            self.sentence = start.map(|at| (at, reveal_keys(1)));
        }
    }

    fn line(&self, cols: usize) -> SnapshotLine {
        let sentence = last_sentence(&self.prose.text).map_or("", |(_, sentence)| sentence);
        let key = self.sentence.map_or(0, |(_, key)| key);
        let head = vec![
            span(THOUGHT_MARK, STYLE_THINKING),
            revealed(plain(sentence), key, STYLE_THINKING),
        ];
        fitted(head, Vec::new(), cols)
    }
}

/// Text the model wrote, or a note, shown by its first line with words.
#[derive(Default)]
struct Text {
    prose: Prose,
    /// The first line with words, without the markdown that opens it, which
    /// goes as it arrives. Kept only up to [`TEXT_CLIP_BYTES`].
    first: String,
    first_done: bool,
    newlines: usize,
}

impl Text {
    fn push(&mut self, piece: &str) {
        self.prose.push(piece);
        self.newlines += piece.matches('\n').count();
        for (at, line) in piece.split('\n').enumerate() {
            if self.first_done || (at > 0 && !self.first.is_empty()) {
                self.first_done = true;
                return;
            }
            let room = TEXT_CLIP_BYTES.saturating_sub(self.first.len());
            self.first.push_str(&line[..line.ceil_char_boundary(room)]);
            let markers = self.first.len() - strip_markers(&self.first).len();
            self.first.replace_range(..markers, "");
        }
    }

    fn lines(&self) -> usize {
        self.newlines + usize::from(!self.prose.text.ends_with('\n'))
    }

    fn line(&self, cols: usize) -> SnapshotLine {
        let mut head = vec![
            span(TEXT_MARK, STYLE_PREFIX),
            revealed(plain(self.first.trim_end()), self.prose.keys, STYLE_TOOL),
        ];
        // Combining marks take bytes but no columns, so a line cut by what
        // the card keeps may still fit its row and must say it was cut.
        if self.first.len() >= TEXT_CLIP_BYTES {
            head.push(span(ELLIPSIS, STYLE_TOOL));
        }
        let lines = self.lines();
        let slot = (lines > 1).then(|| span(counted(lines, LINE_WORDS), STYLE_DIM));
        slotted(head, slot.into_iter().collect(), cols)
    }
}

enum Entry {
    Call(Call),
    Thought(Thought),
    Text(Text),
}

impl Entry {
    /// Whether a thought or a text of that kind took the piece.
    fn take(&mut self, piece: &str, thought: bool) -> bool {
        match self {
            Self::Thought(newest) if thought => newest.push(piece),
            Self::Text(newest) if !thought => newest.push(piece),
            _ => return false,
        }
        true
    }

    /// Text and thoughts show only once they have words, so markdown that
    /// opens them never takes a row of its own.
    fn shown(&self) -> bool {
        match self {
            Self::Call(_) => true,
            Self::Thought(thought) => thought.sentence.is_some(),
            Self::Text(text) => !text.first.is_empty(),
        }
    }

    fn line(&self, at: Instant, cols: usize) -> SnapshotLine {
        match self {
            Self::Call(call) => call.line(at, cols),
            Self::Thought(thought) => thought.line(cols),
            Self::Text(text) => text.line(cols),
        }
    }

    fn details(&self, cols: usize) -> Vec<SnapshotLine> {
        match self {
            Self::Call(call) => call.details(cols),
            Self::Thought(thought) => thought.prose.details(STYLE_THINKING, cols),
            Self::Text(text) => text.prose.details(STYLE_TOOL, cols),
        }
    }
}

/// What the subagent waits on, under its steps while it lasts: the model, or
/// a retry's attempt and reason.
struct Now {
    retry: Option<(u32, String)>,
    since: Instant,
}

impl Now {
    /// The retry's attempt trails with the timer, so a long reason never
    /// hides which attempt this is.
    fn line(&self, at: Instant, cols: usize) -> SnapshotLine {
        let mut head = vec![span(RUNNING_MARK, STYLE_SPINNER)];
        let mut trailing = Vec::new();
        match &self.retry {
            None => head.push(span(THINKING, STYLE_THINKING)),
            Some((attempt, message)) => {
                head.push(span(message.as_str(), STYLE_ERROR_TEXT));
                trailing.push(span(format!("{RETRYING}{attempt}{RETRY_END}"), STYLE_DIM));
            }
        }
        trailing.extend(
            timer(self.since, at).map(|timer| span(format!("{TIMER_GAP}{timer}"), STYLE_DIM)),
        );
        fitted(head, trailing, cols)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RunState {
    #[default]
    Running,
    Done,
    CutShort,
}

/// What a click on a row opens.
#[derive(Clone, Copy)]
enum Target {
    Stats,
    /// An entry by its place among every entry the card took in.
    Entry(usize),
}

type Row = (SnapshotLine, Option<Target>);

/// One card of a session: what it saw, and the buffer it paints.
#[derive(Default)]
pub(crate) struct Card {
    buf: Arc<SharedBuf>,
    /// Entries the window shows, shared with the line for a wait.
    lines: usize,
    /// Columns a row fills. Measured before each live paint, so the card
    /// follows a resize.
    cols: usize,
    entries: VecDeque<Entry>,
    /// Entries let go of to keep [`HISTORY`]. An entry's number is this plus
    /// its place in `entries`.
    evicted: usize,
    pub(super) stats: SessionStats,
    run: RunState,
    /// The newest entry takes the next delta of its kind.
    streaming: bool,
    now: Option<Now>,
    open: Option<usize>,
    all: bool,
    targets: Vec<Option<Target>>,
    /// The buffer holds this card's frame instead of the plugin's own, so an
    /// ending must paint over it even with nothing left to show.
    painted: bool,
    dirty: bool,
    last_paint: Option<Instant>,
    owed: OwedPaints,
}

impl Card {
    fn new(view: View, owed: OwedPaints) -> Self {
        Self {
            buf: view.buf,
            lines: view.lines,
            cols: terminal_row_cols(),
            owed,
            ..Self::default()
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

    /// The card says it waits on the model at once, instead of growing a row
    /// when the first token lands. A frame owed by the prompt we replace
    /// paints first, so it never lands on top of the new run.
    fn start(&mut self) {
        self.owed.paint();
        self.run = RunState::Running;
        self.wait_on(None);
    }

    fn apply(&mut self, activity: SessionActivity) {
        let streams = matches!(
            activity,
            SessionActivity::Text(_) | SessionActivity::Thinking(_)
        );
        match activity {
            SessionActivity::Click(row) => return self.click(row),
            SessionActivity::Progress(_) => return,
            SessionActivity::Text(piece) => self.stream(&piece, false),
            SessionActivity::Thinking(piece) => self.stream(&piece, true),
            SessionActivity::Note(text) => {
                self.now = None;
                self.streaming = false;
                self.stream(&text, false);
            }
            SessionActivity::Retry { attempt, message } => {
                self.wait_on(Some((attempt, message)));
            }
            SessionActivity::ToolStart {
                id,
                tool,
                header,
                pinned,
            } => {
                self.now = None;
                self.push_entry(Entry::Call(Call {
                    id,
                    tool,
                    header,
                    pinned,
                    state: CallState::Running,
                    started: Instant::now(),
                    annotation: None,
                    tail: OutputTail::default(),
                }));
            }
            SessionActivity::ToolHeader { id, header } => {
                if let Some((_, call)) = self.call(&id).filter(|(_, call)| !call.pinned) {
                    call.header = header;
                    self.dirty = true;
                }
            }
            SessionActivity::ToolOutput { id, tail } => {
                let open = self.open;
                if let Some((number, call)) = self.running_call(&id) {
                    call.tail = tail;
                    self.dirty |= open == Some(number);
                }
            }
            SessionActivity::ToolDone {
                id,
                ok,
                annotation,
                tail,
            } => {
                self.stats.tool_done(!ok);
                self.dirty = true;
                if let Some((_, call)) = self.running_call(&id) {
                    call.state = if ok {
                        CallState::Done
                    } else {
                        CallState::Failed
                    };
                    call.annotation = annotation;
                    call.tail = tail;
                }
            }
            SessionActivity::TurnDone => {
                self.stats.turns += 1;
                self.now = None;
                self.dirty = true;
            }
        }
        self.streaming = streams;
    }

    /// The model answered, so the retry it waited on is over. A piece repaints
    /// only when it changed the newest row, or the newest entry is open.
    fn stream(&mut self, piece: &str, thought: bool) {
        if self.now.as_ref().is_some_and(|now| now.retry.is_some()) {
            self.now = None;
            self.dirty = true;
        }
        let open = self
            .open
            .is_some_and(|open| open + 1 == self.evicted + self.entries.len());
        if self.streaming
            && let Some(newest) = self.entries.back_mut()
        {
            let at = Instant::now();
            let shown = newest.line(at, self.cols);
            if newest.take(piece, thought) {
                self.dirty |= open || newest.line(at, self.cols) != shown;
                return;
            }
        }
        let mut entry = if thought {
            Entry::Thought(Thought::default())
        } else {
            Entry::Text(Text::default())
        };
        entry.take(piece, thought);
        self.push_entry(entry);
    }

    /// Repaints at once, since the user waits on what the click opens.
    fn click(&mut self, row: usize) {
        let Some(target) = row
            .checked_sub(1)
            .and_then(|at| self.targets.get(at).copied().flatten())
        else {
            return;
        };
        match target {
            Target::Stats => self.all = !self.all,
            Target::Entry(number) => self.open = (self.open != Some(number)).then_some(number),
        }
        self.dirty = true;
        self.last_paint = None;
    }

    /// An entry that never got words is over once another comes, so only the
    /// newest entry can lack a row.
    fn push_entry(&mut self, entry: Entry) {
        if self.entries.back().is_some_and(|newest| !newest.shown()) {
            self.entries.pop_back();
        }
        if self.entries.len() == HISTORY {
            self.entries.pop_front();
            self.evicted += 1;
        }
        self.entries.push_back(entry);
        self.dirty = true;
    }

    fn call(&mut self, id: &str) -> Option<(usize, &mut Call)> {
        let evicted = self.evicted;
        self.entries
            .iter_mut()
            .enumerate()
            .rev()
            .find_map(|(index, entry)| match entry {
                Entry::Call(call) if call.id == id => Some((evicted + index, call)),
                _ => None,
            })
    }

    fn running_call(&mut self, id: &str) -> Option<(usize, &mut Call)> {
        self.call(id)
            .filter(|(_, call)| call.state == CallState::Running)
    }

    fn wait_on(&mut self, retry: Option<(u32, String)>) {
        self.now = Some(Now {
            retry,
            since: Instant::now(),
        });
        self.dirty = true;
    }

    /// A change paints at once, or [`REFRESH`] after the last frame, which
    /// gathers what else changes meanwhile. A timer paints each new second.
    fn due(&self) -> Option<Instant> {
        let at = Instant::now();
        let ticks = self.timed().map(|since| {
            let secs = at.saturating_duration_since(since).as_secs();
            since + Duration::from_secs(secs.max(TIMER_FROM_SECS - 1) + 1)
        });
        let paint = self.last_paint.map_or(at, |painted| painted + REFRESH);
        self.dirty.then_some(paint).into_iter().chain(ticks).min()
    }

    fn paint(&mut self) {
        self.dirty = false;
        self.last_paint = Some(Instant::now());
        if !self.quiet() {
            self.painted = true;
            self.frame().paint();
        }
    }

    /// Every run leaves its card on the row for the reply's `body` to replace
    /// in one step, where emptying it first would flash an empty row. A good
    /// run lets go of the head, since a moved row's answer comes as a notice.
    fn finish(&mut self, ok: bool) {
        if let Some(Frame { buf, lines }) = self.end(ok) {
            let head = if ok { 0 } else { lines.len() };
            buf.set_lines_with_head(lines, head);
        }
    }

    /// Called from a `Drop`, which may run inside a GC sweep. See
    /// [`OwedPaints`] for why the frame must wait.
    fn abandon(&mut self) {
        if let Some(frame) = self.end(false) {
            self.owed.owe(frame);
        }
    }

    /// The frame a run leaves behind is collapsed, so a failed run's body and
    /// the next prompt start from the plain card. A run cut short never
    /// finishes its calls, and the chat marks such rows cancelled too.
    fn end(&mut self, ok: bool) -> Option<Frame> {
        if !ok {
            for entry in &mut self.entries {
                if let Entry::Call(call) = entry
                    && call.state == CallState::Running
                {
                    call.state = CallState::Cancelled;
                }
            }
        }
        self.run = if ok {
            RunState::Done
        } else {
            RunState::CutShort
        };
        self.now = None;
        self.streaming = false;
        self.open = None;
        self.all = false;
        self.dirty = false;
        // A card that never showed anything leaves the buffer to the plugin,
        // whose own frame says more than an empty card would.
        (!self.quiet()).then(|| self.frame())
    }

    fn quiet(&self) -> bool {
        !self.painted && self.kept() == 0 && self.shown_now().is_none()
    }

    /// Entries with a row: all but a newest one without words.
    fn kept(&self) -> usize {
        let wordless = self.entries.back().is_some_and(|newest| !newest.shown());
        self.entries.len() - usize::from(wordless)
    }

    /// Thinking shows only before the first entry: after one, the newest
    /// entry says what the subagent works on. A retry always shows.
    fn shown_now(&self) -> Option<&Now> {
        self.now
            .as_ref()
            .filter(|now| now.retry.is_some() || self.kept() == 0)
    }

    /// The entries shown, by place in `entries`: all kept ones, or the newest
    /// under the open entry when it slid out of them.
    fn window(&self) -> (Option<usize>, Range<usize>) {
        let kept = self.kept();
        if self.all {
            return (None, 0..kept);
        }
        let room = self
            .lines
            .saturating_sub(usize::from(self.shown_now().is_some()));
        let first = kept.saturating_sub(room);
        let pinned = self
            .open
            .and_then(|open| open.checked_sub(self.evicted))
            .filter(|&index| index < first);
        (pinned, first..kept)
    }

    fn timed(&self) -> impl Iterator<Item = Instant> + '_ {
        let (pinned, window) = self.window();
        pinned
            .into_iter()
            .chain(window)
            .filter_map(move |index| match &self.entries[index] {
                Entry::Call(call) if call.state == CallState::Running => Some(call.started),
                _ => None,
            })
            .chain(self.shown_now().map(|now| now.since))
    }

    /// The stats row shows once the window is full, so a short run reads as
    /// just its steps.
    fn layout(&self) -> Vec<Row> {
        let at = Instant::now();
        let mut rows = Vec::new();
        let (pinned, window) = self.window();
        let total = self.evicted + self.kept();
        if self.all || total >= self.lines || self.run == RunState::CutShort {
            rows.push((self.stats_line(total - window.len()), Some(Target::Stats)));
        }
        if self.all && self.evicted > 0 {
            let evicted = format!("{GAP_MARK}{}{EVICTED_END}", self.evicted);
            rows.push((note_line(evicted), None));
        }
        if let Some(open) = pinned {
            self.entry_rows(open, at, &mut rows);
            let between = window.start - open - 1;
            if between > 0 {
                rows.push((note_line(format!("{GAP_MARK}{between}{GAP_END}")), None));
            }
        }
        for index in window {
            self.entry_rows(index, at, &mut rows);
        }
        rows.extend(self.shown_now().map(|now| (now.line(at, self.cols), None)));
        rows
    }

    fn entry_rows(&self, index: usize, at: Instant, rows: &mut Vec<Row>) {
        let number = self.evicted + index;
        let target = Some(Target::Entry(number));
        let entry = &self.entries[index];
        rows.push((entry.line(at, self.cols), target));
        if self.open == Some(number) {
            rows.extend(
                entry
                    .details(self.cols)
                    .into_iter()
                    .map(|line| (line, target)),
            );
        }
    }

    fn stats_line(&self, earlier: usize) -> SnapshotLine {
        let lead = if self.all {
            format!("{ALL_STEPS}{STAT_SEP}")
        } else if earlier > 0 {
            format!("{STATS_MARK}{earlier}{EARLIER}{STAT_SEP}")
        } else {
            STATS_MARK.to_owned()
        };
        let stats = &self.stats;
        let turns = match self.run {
            RunState::Running => format!("{} {}", TURN_WORDS[0], stats.turns + 1),
            RunState::Done | RunState::CutShort => counted(stats.turns, TURN_WORDS),
        };
        let calls = counted(stats.tool_calls, CALL_WORDS);
        let mut spans = vec![span(format!("{lead}{turns}{STAT_SEP}{calls}"), STYLE_DIM)];
        if stats.failed_tool_calls > 0 {
            spans.push(span(STAT_SEP, STYLE_DIM));
            spans.push(span(
                format!("{} {FAILED}", stats.failed_tool_calls),
                STYLE_ERROR_DIM,
            ));
        }
        fitted(spans, Vec::new(), self.cols)
    }

    fn frame(&mut self) -> Frame {
        let (lines, targets) = self.layout().into_iter().unzip();
        self.targets = targets;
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
/// plugin handed a `view`.
pub(crate) struct Painter<'a> {
    feed: &'a mut UnboundedReceiver<SessionActivity>,
    card: Option<&'a mut Card>,
    on_event: Option<Function>,
}

impl<'a> Painter<'a> {
    pub(crate) fn new(
        feed: &'a mut UnboundedReceiver<SessionActivity>,
        mut card: Option<&'a mut Card>,
        on_event: Option<Function>,
    ) -> Self {
        if let Some(card) = card.as_deref_mut() {
            card.start();
        }
        Self {
            feed,
            card,
            on_event,
        }
    }

    pub(crate) async fn race<F: Future>(&mut self, run: F) -> F::Output {
        let Self {
            feed,
            card,
            on_event,
        } = self;
        let mut run = pin!(run);
        loop {
            let due = card.as_ref().and_then(|card| card.due());
            tokio::select! {
                biased;
                out = &mut run => return out,
                () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    if let Some(card) = card.as_deref_mut() {
                        card.cols = terminal_row_cols();
                        card.paint();
                    }
                }
                // Without taking in the rest too, a burst on a card that may
                // paint now would paint once per event.
                Some(activity) = feed.recv() => {
                    take_in(card, on_event, iter::once(activity).chain(waiting(feed)));
                }
            }
        }
    }

    /// Takes in what the relay queued after the race, then paints how the run
    /// ended.
    pub(crate) fn finish(mut self, ok: bool) {
        take_in(&mut self.card, &mut self.on_event, waiting(self.feed));
        if let Some(card) = self.card.take() {
            card.finish(ok);
        }
    }
}

fn waiting(
    feed: &mut UnboundedReceiver<SessionActivity>,
) -> impl Iterator<Item = SessionActivity> + '_ {
    iter::from_fn(|| recv_ready(feed))
}

fn take_in(
    card: &mut Option<&mut Card>,
    on_event: &mut Option<Function>,
    activities: impl Iterator<Item = SessionActivity>,
) {
    for activity in activities {
        if let SessionActivity::Progress(event) = activity {
            if let Some(callback) = on_event {
                match callback.call_async::<()>(event).now_or_never() {
                    Some(Ok(())) => continue,
                    Some(Err(error)) => tracing::warn!(%error, "session on_event failed"),
                    None => tracing::warn!("session on_event must not yield"),
                }
                *on_event = None;
            }
        } else if let Some(card) = card.as_deref_mut() {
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
    pub(crate) fn busy_painter(
        buf: Arc<SharedBuf>,
        owed: OwedPaints,
        observer: Function,
    ) -> Painter<'static> {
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
            pinned: false,
        });
        let (_, feed) = unbounded_channel();
        Painter::new(Box::leak(Box::new(feed)), Some(card), Some(observer))
    }
}

#[cfg(test)]
mod tests {
    use maki_agent::{ToolDoneEvent, ToolOutput, parse_reveal};
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::time::sleep;

    use super::*;

    const LINE_COLS: usize = 72;
    const PLUGIN_FRAME: &str = "the plugin's own frame";
    const DRAWN: &str = "save the frame";
    const DRAWN_STYLE: &str = "string";
    const UPDATE: &str = "Found the config loader, checking the callers next.";
    const REPLY: &str = "It reads init.lua";
    const THOUGHT: &str = "The flag looks like an opt-out. Let me confirm it";
    const THOUGHT_END: &str = "Let me confirm it";
    const TOOL: &str = "bash";
    const MCP_TOOL: &str = "mcp__figma__save";
    const COMMAND: &str = "cargo test -p server";
    const ANNOTATION: &str = "14 matches in 5 files";
    const EXIT: &str = "exit 101";
    /// What `ToolOutput::annotation` says of a one-line output.
    const ONE_LINE: &str = "1 line";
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
        Card {
            cols: LINE_COLS,
            ..Card::new(view, OwedPaints::default())
        }
    }

    fn text_of(line: &SnapshotLine) -> String {
        line.spans.iter().map(|span| span.text.as_str()).collect()
    }

    fn frame_text(card: &mut Card) -> Vec<String> {
        card.frame().lines.iter().map(text_of).collect()
    }

    fn buf_text(buf: &SharedBuf) -> Vec<String> {
        buf.read().iter().map(text_of).collect()
    }

    /// A revealed span reads as the style it is drawn in.
    fn span_styles(spans: &[SnapshotSpan]) -> Vec<(&str, &str)> {
        spans
            .iter()
            .map(|span| match &span.style {
                SpanStyle::Named(style) => (
                    span.text.as_str(),
                    parse_reveal(style).map_or(style.as_str(), |(_, drawn)| drawn),
                ),
                _ => (span.text.as_str(), ""),
            })
            .collect()
    }

    fn styles(line: &SnapshotLine) -> Vec<(&str, &str)> {
        span_styles(&line.spans)
    }

    fn reveal_key(span: &SnapshotSpan) -> Option<u64> {
        match &span.style {
            SpanStyle::Named(style) => parse_reveal(style).map(|(key, _)| key),
            _ => None,
        }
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
            pinned: false,
        }
    }

    fn start(card: &mut Card, id: &str) {
        card.apply(tool_start(id));
    }

    fn settled(id: &str, ok: bool, annotation: Option<&str>, output: &str) -> SessionActivity {
        SessionActivity::ToolDone {
            id: id.into(),
            ok,
            annotation: annotation.map(Into::into),
            tail: OutputTail::of(output),
        }
    }

    fn done(card: &mut Card, id: &str, ok: bool) {
        card.apply(settled(id, ok, None, ""));
    }

    fn text(card: &mut Card, piece: &str) {
        card.apply(SessionActivity::Text(piece.into()));
    }

    fn think(card: &mut Card, piece: &str) {
        card.apply(SessionActivity::Thinking(piece.into()));
    }

    fn click(card: &mut Card, row: usize) {
        card.frame();
        card.apply(SessionActivity::Click(row));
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

    fn thought(text: &str) -> String {
        format!("{THOUGHT_MARK}{text}")
    }

    fn detail_row(text: &str) -> String {
        format!("{DETAIL_GUTTER}{text}")
    }

    fn slot_row(head: &str, slot: &str) -> String {
        let pad = LINE_COLS - display_cols(head) - display_cols(slot);
        format!("{head}{}{slot}", HEADER_GAP.repeat(pad))
    }

    fn cancelled_row(id: &str) -> String {
        slot_row(&row(FINISHED_MARK, id), CANCELLED)
    }

    fn earlier(count: usize) -> String {
        format!("{STATS_MARK}{count}{EARLIER}{STAT_SEP}")
    }

    fn stats(lead: &str, turn: usize, calls: usize) -> String {
        let calls = counted(calls, CALL_WORDS);
        format!("{lead}{} {turn}{STAT_SEP}{calls}", TURN_WORDS[0])
    }

    fn ended_stats(turns: usize, calls: usize) -> String {
        let (turns, calls) = (counted(turns, TURN_WORDS), counted(calls, CALL_WORDS));
        format!("{STATS_MARK}{turns}{STAT_SEP}{calls}")
    }

    fn last_row(card: &mut Card) -> SnapshotLine {
        card.frame().lines.pop().expect("the card shows no row")
    }

    fn numbered_lines(count: usize) -> Vec<String> {
        (0..count).map(|line| format!("{REPLY} {line}")).collect()
    }

    #[test_case(|_| (), RUNNING_MARK, STYLE_SPINNER ; "running")]
    #[test_case(|card| done(card, ID, true), FINISHED_MARK, STYLE_SUCCESS ; "succeeded")]
    #[test_case(|card| done(card, ID, false), FINISHED_MARK, STYLE_ERROR ; "failed")]
    #[test_case(|card| { card.end(false); }, FINISHED_MARK, STYLE_CANCELLED ; "cut_off_by_the_run")]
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
            styles(&last_row(&mut card))[..3],
            [
                (mark, style),
                (prefix.as_str(), STYLE_PREFIX),
                (ID, STYLE_TOOL)
            ]
        );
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
        let attempt = format!("{RETRYING}{ATTEMPT}{RETRY_END}");
        let frame = card.frame();
        assert_eq!(text_of(&frame.lines[0]), row(FINISHED_MARK, ID));
        assert_eq!(
            styles(&frame.lines[1]),
            [
                (RUNNING_MARK, STYLE_SPINNER),
                (RETRY_REASON, STYLE_ERROR_TEXT),
                (attempt.as_str(), STYLE_DIM)
            ]
        );
        assert_eq!(card.timed().count(), 1, "only the retry keeps a timer");
        text(&mut card, REPLY);
        assert_eq!(
            frame_text(&mut card),
            [row(FINISHED_MARK, ID), written(REPLY)],
            "the answer ends the retry"
        );
    }

    #[test]
    fn a_call_with_no_header_shows_its_bare_tool_name() {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::ToolStart {
            id: ID.into(),
            tool: TOOL.into(),
            header: Vec::new(),
            pinned: false,
        });
        assert_eq!(
            frame_text(&mut card),
            [format!("{RUNNING_MARK}{TOOL}{TOOL_PROMPT}")]
        );
    }

    fn started(
        summary: &str,
        drawn: Option<SnapshotSpan>,
        compact_header: Option<String>,
    ) -> ToolStartEvent {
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
            compact_header,
        }
    }

    #[test_case(started(ID, Some(span(DRAWN, DRAWN_STYLE)), None), vec![span(DRAWN, DRAWN_STYLE)], false ; "what_the_tool_drew")]
    #[test_case(started(ID, Some(span(DRAWN, STYLE_SPINNER)), None), vec![span(DRAWN, STYLE_TOOL)], false ; "a_drawn_spinner_holds_still")]
    #[test_case(started(ID, Some(span(" ", DRAWN_STYLE)), None), vec![span(ID, STYLE_TOOL)], false ; "the_summary_under_a_blank_drawing")]
    #[test_case(started(" ", None, None), Vec::new(), false ; "nothing_when_neither")]
    #[test_case(started(ID, Some(span(DRAWN, DRAWN_STYLE)), Some(format!(" {COMMAND}\n{UPDATE}"))), vec![span(COMMAND, STYLE_TOOL)], true ; "the_first_line_of_its_compact_header")]
    #[test_case(started(ID, Some(span(DRAWN, DRAWN_STYLE)), Some(" ".into())), vec![span(DRAWN, DRAWN_STYLE)], false ; "the_drawing_under_a_blank_compact_header")]
    fn a_call_shows_its_tool_name_and_the_header_its_row_shows(
        start: ToolStartEvent,
        header: Vec<SnapshotSpan>,
        pinned: bool,
    ) {
        let event = AgentEvent::ToolStart(Box::new(start));
        assert_eq!(
            SessionActivity::of(&event),
            Some(SessionActivity::ToolStart {
                id: CALL_ID.into(),
                tool: MCP_TOOL.into(),
                header,
                pinned,
            })
        );
    }

    #[test]
    fn a_retry_brings_the_first_line_of_its_reason() {
        let retry = AgentEvent::Retry {
            attempt: ATTEMPT,
            message: format!("{RETRY_REASON}\n{RETRY_BODY}"),
            delay_ms: 0,
        };
        assert_eq!(
            SessionActivity::of(&retry),
            Some(SessionActivity::Retry {
                attempt: ATTEMPT,
                message: RETRY_REASON.into()
            })
        );
    }

    #[test_case(false, None, Some(ONE_LINE) ; "a_good_call_falls_back_to_its_output")]
    #[test_case(false, Some(ANNOTATION), Some(ANNOTATION) ; "the_tool_annotation_comes_first")]
    #[test_case(true, None, None ; "a_failed_call_says_only_what_its_tool_said")]
    #[test_case(true, Some(EXIT), Some(EXIT) ; "a_failed_call_with_an_annotation")]
    fn a_finished_call_brings_its_annotation_and_output_tail(
        is_error: bool,
        annotation: Option<&str>,
        expected: Option<&str>,
    ) {
        let mut finished = ToolDoneEvent::new(
            ID.into(),
            TOOL.into(),
            ToolOutput::Plain(REPLY.into()),
            is_error,
        );
        finished.annotation = annotation.map(Into::into);
        assert_eq!(
            SessionActivity::of(&AgentEvent::ToolDone(Box::new(finished))),
            Some(settled(ID, !is_error, expected, REPLY))
        );
    }

    #[test_case(String::new(), Vec::new(), 0 ; "no_output")]
    #[test_case(format!("{REPLY}\n\n"), vec![REPLY.to_owned()], 0 ; "trailing_blank_lines_go")]
    #[test_case(numbered_lines(OUTPUT_LINES + 4).join("\n"), numbered_lines(OUTPUT_LINES + 4)[4..].to_vec(), 4 ; "the_last_lines_of_a_long_output")]
    #[test_case("→".repeat(TEXT_CLIP_BYTES), vec!["→".repeat(TEXT_CLIP_BYTES / "→".len())], 0 ; "a_long_line_is_clipped")]
    fn an_output_tail_keeps_the_last_lines(output: String, lines: Vec<String>, earlier: usize) {
        assert_eq!(OutputTail::of(&output), OutputTail { lines, earlier });
    }

    #[test]
    fn a_rejected_call_counts_without_adding_a_row() {
        let mut card = card(DEFAULT_LINES);
        done(&mut card, "elsewhere", false);
        card.apply(SessionActivity::ToolHeader {
            id: "elsewhere".into(),
            header: vec![span(DRAWN, DRAWN_STYLE)],
        });
        card.apply(SessionActivity::ToolOutput {
            id: "elsewhere".into(),
            tail: OutputTail::of(REPLY),
        });
        assert!(card.quiet());
        assert_eq!(card.stats.tool_calls, 1);
        assert_eq!(card.stats.failed_tool_calls, 1);
    }

    #[test_case(false, DRAWN, DRAWN_STYLE ; "a_drawn_header_is_replaced")]
    #[test_case(true, ID, STYLE_TOOL ; "a_compact_header_stays")]
    fn a_redrawn_header_keeps_the_tool_name_and_the_mark(pinned: bool, header: &str, style: &str) {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::ToolStart {
            id: ID.into(),
            tool: TOOL.into(),
            header: vec![span(ID, STYLE_TOOL)],
            pinned,
        });
        done(&mut card, ID, true);
        card.apply(SessionActivity::ToolHeader {
            id: ID.into(),
            header: vec![span(DRAWN, DRAWN_STYLE)],
        });
        let prefix = prefix();
        assert_eq!(
            styles(&last_row(&mut card))[..3],
            [
                (FINISHED_MARK, STYLE_SUCCESS),
                (prefix.as_str(), STYLE_PREFIX),
                (header, style)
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
    #[test_case(&["**Core impl:** `src/animation.rs`"], "Core impl: src/animation.rs" ; "inline_emphasis_and_code")]
    #[test_case(&["a *", "*b*", "*"], "a b" ; "emphasis_marks_split_across_pieces")]
    #[test_case(&["snake_case and 2 * 3"], "snake_case and 2 * 3" ; "lone_marks_stay")]
    #[test_case(&["```\nfenced"], "fenced" ; "a_code_fence_has_no_words")]
    fn text_shows_its_first_line_with_words(pieces: &[&str], shown: &str) {
        let mut card = card(DEFAULT_LINES);
        for piece in pieces {
            text(&mut card, piece);
        }
        assert_eq!(
            styles(&last_row(&mut card))[..2],
            [(TEXT_MARK, STYLE_PREFIX), (shown, STYLE_TOOL)]
        );
    }

    #[test]
    fn a_text_of_more_lines_says_how_many() {
        let mut card = card(DEFAULT_LINES);
        text(&mut card, &numbered_lines(3).join("\n"));
        let first = numbered_lines(1).remove(0);
        assert_eq!(
            text_of(&last_row(&mut card)),
            slot_row(&written(&first), &counted(3, LINE_WORDS))
        );
    }

    #[test_case(vec![SessionActivity::Thinking(THOUGHT.into()), SessionActivity::Text(REPLY.into())], vec![thought(THOUGHT_END), written(REPLY)] ; "text_after_thinking")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::Thinking(THOUGHT.into())], vec![written(REPLY), thought(THOUGHT_END)] ; "thinking_after_text")]
    #[test_case(vec![SessionActivity::Thinking(THOUGHT.into()), tool_start(ID), SessionActivity::Thinking(UPDATE.into())], vec![thought(THOUGHT_END), row(RUNNING_MARK, ID), thought(UPDATE)] ; "thoughts_around_a_call")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::Note(UPDATE.into())], vec![written(REPLY), written(UPDATE)] ; "a_note_after_the_text")]
    #[test_case(vec![SessionActivity::Note(UPDATE.into()), SessionActivity::Text(REPLY.into())], vec![written(UPDATE), written(REPLY)] ; "text_after_a_note")]
    #[test_case(vec![SessionActivity::Text(REPLY.into()), SessionActivity::TurnDone], vec![written(REPLY)] ; "a_finished_turn_keeps_its_text")]
    #[test_case(vec![SessionActivity::Text(UPDATE.into()), SessionActivity::TurnDone, SessionActivity::Text(REPLY.into())], vec![written(UPDATE), written(REPLY)] ; "text_after_a_turn")]
    #[test_case(vec![SessionActivity::Text("\n## ".into())], Vec::new() ; "text_without_words_takes_no_row")]
    #[test_case(vec![SessionActivity::Thinking("\n ".into()), tool_start(ID)], vec![row(RUNNING_MARK, ID)] ; "a_thought_without_words_gives_its_place_up")]
    fn entries_show_in_the_order_they_happened(
        activities: Vec<SessionActivity>,
        rows: Vec<String>,
    ) {
        let mut card = card(MAX_LINES);
        for activity in activities {
            card.apply(activity);
        }
        assert_eq!(frame_text(&mut card), rows);
    }

    #[test_case(&[THOUGHT], THOUGHT_END ; "the_newest_sentence")]
    #[test_case(&["The flag looks", " right."], "The flag looks right." ; "a_sentence_across_pieces")]
    #[test_case(&["Settled.", " Next"], "Next" ; "an_end_across_pieces")]
    #[test_case(&["Settled.\n\n"], "Settled." ; "a_finished_thought_keeps_its_conclusion")]
    #[test_case(&["Settled. ", "  "], "Settled." ; "a_blank_start_keeps_the_last_sentence")]
    #[test_case(&["Why? Because! so"], "so" ; "questions_and_exclamations_end_too")]
    #[test_case(&["**Plan**\nCheck it"], "Check it" ; "a_newline_ends_one")]
    #[test_case(&["v1.2 works"], "v1.2 works" ; "a_dot_inside_a_word_ends_nothing")]
    #[test_case(&["Use `", "Card::new`", " __now__"], "Use Card::new now" ; "inline_markdown")]
    fn a_thought_shows_its_last_sentence_with_words(pieces: &[&str], shown: &str) {
        let mut card = card(DEFAULT_LINES);
        for piece in pieces {
            think(&mut card, piece);
        }
        assert_eq!(
            styles(&last_row(&mut card)),
            [(THOUGHT_MARK, STYLE_THINKING), (shown, STYLE_THINKING)]
        );
    }

    /// A reveal key's text must only grow, or the typewriter starts over.
    #[test_case(think ; "a_thought")]
    #[test_case(text ; "a_text")]
    fn inline_markdown_never_shrinks_a_row_as_it_streams(write: fn(&mut Card, &str)) {
        let mut card = card(DEFAULT_LINES);
        let mut shown = String::new();
        for piece in [
            "Core ", "*", "*impl", "*", "*: `", "x", "`", " _", "_y_", "_",
        ] {
            write(&mut card, piece);
            let now = last_row(&mut card).spans[1].text.clone();
            assert!(now.starts_with(&shown), "{shown:?} became {now:?}");
            shown = now;
        }
        assert_eq!(shown, "Core impl: x y");
    }

    #[test]
    fn a_sentence_keeps_its_reveal_key_while_it_grows() {
        fn key_after(card: &mut Card, piece: &str) -> Option<u64> {
            think(card, piece);
            reveal_key(&last_row(card).spans[1])
        }
        let mut card = card(DEFAULT_LINES);
        let first = key_after(&mut card, "Let me");
        assert!(first.is_some(), "the sentence types out");
        assert_eq!(key_after(&mut card, " check."), first);
        assert_ne!(
            key_after(&mut card, " Then"),
            first,
            "a new sentence types anew"
        );
    }

    #[test_case(|_| () ; "from_the_start")]
    #[test_case(|card| think(card, "\n ") ; "through_a_thought_without_words")]
    fn thinking_before_any_entry_takes_its_own_row(next: fn(&mut Card)) {
        let mut card = card(DEFAULT_LINES);
        card.start();
        next(&mut card);
        assert_eq!(
            styles(&last_row(&mut card)),
            [(RUNNING_MARK, STYLE_SPINNER), (THINKING, STYLE_THINKING)]
        );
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
            pinned: false,
        });
        sleep(Duration::from_secs(TIMER_FROM_SECS)).await;
        let row = last_row(&mut card);
        let text = text_of(&row);
        let gap = HEADER_GAP.repeat(SLOT_GAP);
        assert!(
            text.ends_with(&format!(
                "{ELLIPSIS}{gap}{}",
                format_elapsed(TIMER_FROM_SECS)
            )),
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
                STYLE_DIM,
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
            pinned: false,
        });
        let row = text_of(&last_row(&mut card));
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

    #[test_case("x", LINE_COLS - TEXT_MARK.width(), false ; "a_full_row")]
    #[test_case("x", LINE_COLS - TEXT_MARK.width() + 1, true ; "one_past_the_row")]
    #[test_case("界", LINE_COLS, true ; "wide_characters")]
    #[test_case("→", TEXT_CLIP_BYTES, true ; "past_what_the_card_keeps")]
    #[test_case("\u{e01}\u{e34}\u{e48}", TEXT_CLIP_BYTES, true ; "past_what_the_card_keeps_though_its_marks_fit_the_row")]
    fn a_long_line_is_cut_to_one_row_with_an_ellipsis(unit: &str, count: usize, cut: bool) {
        let mut card = card(DEFAULT_LINES);
        for _ in 0..count {
            text(&mut card, unit);
        }
        let row = text_of(&last_row(&mut card));
        let cols = display_cols(&row);
        assert!(cols <= LINE_COLS, "{cols} columns");
        assert_eq!(row.ends_with(ELLIPSIS), cut);
        let Some(Entry::Text(text)) = card.entries.back() else {
            panic!("the text is not an entry");
        };
        assert!(text.first.len() <= TEXT_CLIP_BYTES + unit.len());
        assert!(text.prose.text.len() <= TAIL_BYTES);
    }

    #[test_case(|card| card.apply(settled(ID, true, Some(ANNOTATION), "")), ANNOTATION, STYLE_ANNOTATION ; "an_annotation")]
    #[test_case(|card| done(card, ID, false), FAILED, STYLE_ERROR_DIM ; "a_failure")]
    #[test_case(|card| card.apply(settled(ID, false, Some(EXIT), "")), EXIT, STYLE_ERROR_DIM ; "a_failure_with_its_annotation")]
    #[test_case(|card| { card.end(false); }, CANCELLED, STYLE_CANCELLED ; "a_cancelled_call")]
    fn a_result_sits_flush_right_in_its_style(settle: fn(&mut Card), slot: &str, style: &str) {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        settle(&mut card);
        let line = last_row(&mut card);
        assert_eq!(text_of(&line), slot_row(&row(FINISHED_MARK, ID), slot));
        assert_eq!(styles(&line).last().map(|(_, drawn)| *drawn), Some(style));
    }

    #[test_case("+12 -3", vec![("+12 ", STYLE_SUCCESS_DIM), ("-3", STYLE_ERROR_DIM)] ; "a_diff_stat")]
    #[test_case("+12 lines", vec![("+12 ", STYLE_SUCCESS_DIM), ("lines", STYLE_ANNOTATION)] ; "added_lines")]
    #[test_case("-x +", vec![("-x ", STYLE_ANNOTATION), ("+", STYLE_ANNOTATION)] ; "signs_without_counts")]
    #[test_case("12 bytes", vec![("12 ", STYLE_ANNOTATION), ("bytes", STYLE_ANNOTATION)] ; "no_diff_stat")]
    fn a_diff_stat_shows_its_counts_in_color(annotation: &str, expected: Vec<(&str, &str)>) {
        assert_eq!(span_styles(&annotated(annotation)), expected);
    }

    #[test_case(DEFAULT_LINES - 1 => None ; "not_before_the_window_fills")]
    #[test_case(DEFAULT_LINES => Some(stats(STATS_MARK, 1, DEFAULT_LINES)) ; "once_the_window_fills")]
    #[test_case(DEFAULT_LINES + 1 => Some(stats(&earlier(1), 1, DEFAULT_LINES + 1)) ; "with_what_it_hides")]
    fn the_stats_row_shows_once_the_window_fills(calls: usize) -> Option<String> {
        let mut card = card(DEFAULT_LINES);
        for call in 0..calls {
            start(&mut card, &call.to_string());
            done(&mut card, &call.to_string(), true);
        }
        let rows = frame_text(&mut card);
        assert_eq!(
            rows.len(),
            calls.min(DEFAULT_LINES) + usize::from(calls >= DEFAULT_LINES)
        );
        rows.into_iter()
            .next()
            .filter(|row| row.starts_with(STATS_MARK))
    }

    #[test]
    fn the_stats_row_counts_turns_and_failed_calls() {
        let mut card = card(1);
        start(&mut card, ID);
        done(&mut card, ID, false);
        card.apply(SessionActivity::TurnDone);
        let failed = format!("1 {FAILED}");
        let running = stats(STATS_MARK, 2, 1);
        assert_eq!(
            styles(&card.frame().lines[0]),
            [
                (running.as_str(), STYLE_DIM),
                (STAT_SEP, STYLE_DIM),
                (failed.as_str(), STYLE_ERROR_DIM)
            ]
        );
        card.finish(true);
        assert_eq!(
            buf_text(&card.buf)[0],
            format!("{}{STAT_SEP}{failed}", ended_stats(1, 1))
        );
    }

    #[test_case(|_| (), Vec::new() ; "nothing_opens_by_itself")]
    #[test_case(|card| click(card, 1), vec![detail_row(REPLY)] ; "an_entry_opens")]
    #[test_case(|card| { click(card, 1); click(card, 2); }, Vec::new() ; "its_details_close_it")]
    #[test_case(|card| { click(card, 1); click(card, 3); }, vec![detail_row(UPDATE)] ; "opening_one_closes_the_other")]
    #[test_case(|card| click(card, 0), Vec::new() ; "the_tool_header_opens_nothing")]
    #[test_case(|card| click(card, 3), Vec::new() ; "a_row_past_the_card_opens_nothing")]
    fn a_click_opens_one_entry_at_a_time(clicks: fn(&mut Card), details: Vec<String>) {
        let mut card = card(DEFAULT_LINES);
        for (id, output) in [(ID, REPLY), (OTHER_ID, UPDATE)] {
            start(&mut card, id);
            card.apply(settled(id, true, None, output));
        }
        clicks(&mut card);
        let opened: Vec<_> = frame_text(&mut card)
            .into_iter()
            .filter(|row| row.starts_with(DETAIL_GUTTER))
            .collect();
        assert_eq!(opened, details);
    }

    #[test]
    fn an_open_call_shows_the_tail_of_its_output_as_it_runs() {
        let lines = numbered_lines(OUTPUT_LINES + 2);
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        click(&mut card, 1);
        card.dirty = false;
        card.apply(SessionActivity::ToolOutput {
            id: ID.into(),
            tail: OutputTail::of(&lines.join("\n")),
        });
        assert!(card.dirty, "an open call repaints with its output");
        let earlier = format!("{ELLIPSIS} {}", counted(2, EARLIER_LINE_WORDS));
        let expected: Vec<_> = iter::once(row(RUNNING_MARK, ID))
            .chain(iter::once(detail_row(&earlier)))
            .chain(lines[2..].iter().map(|line| detail_row(line.as_str())))
            .collect();
        assert_eq!(frame_text(&mut card), expected);
    }

    const WRAP_COLS: usize = 4;
    /// Hangul lead jamo join into one grapheme cluster, here wider than a row.
    const WIDE_CLUSTER: &str = "ᄀᄀᄀᄀᄀ";

    #[test_case("ab cd ef", vec!["ab", "cd", "ef"] ; "words_break_at_spaces")]
    #[test_case("abcdefgh", vec!["abcd", "efgh"] ; "a_long_word_is_cut")]
    #[test_case(WIDE_CLUSTER, vec![WIDE_CLUSTER] ; "a_cluster_wider_than_a_row_takes_one")]
    fn wrap_fits_rows_to_cols(text: &str, rows: Vec<&str>) {
        assert_eq!(wrap(text, WRAP_COLS), rows);
    }

    #[test_case(think, STYLE_THINKING ; "a_thought")]
    #[test_case(text, STYLE_TOOL ; "a_text")]
    fn open_prose_shows_its_newest_rows_wrapped(write: fn(&mut Card, &str), style: &str) {
        const WORDS: usize = 200;
        let mut card = card(DEFAULT_LINES);
        write(&mut card, &format!("{REPLY} ").repeat(WORDS));
        click(&mut card, 1);
        let frame = card.frame();
        let details = &frame.lines[1..];
        assert_eq!(
            details.len(),
            PROSE_ROWS + 1,
            "the newest rows, after a count of the rest"
        );
        assert!(text_of(&details[0]).starts_with(&detail_row(ELLIPSIS)));
        let keys: Vec<_> = details[1..]
            .iter()
            .map(|line| {
                assert!(display_cols(&text_of(line)) <= LINE_COLS);
                assert_eq!(styles(line)[1].1, style);
                reveal_key(&line.spans[1]).expect("a wrapped row types out")
            })
            .collect();
        assert!(
            keys.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "{keys:?}"
        );
    }

    #[test]
    fn an_open_entry_that_slides_out_stays_pinned_above_the_window() {
        let mut card = card(2);
        start(&mut card, ID);
        card.apply(settled(ID, true, None, REPLY));
        click(&mut card, 1);
        for id in ["0", "1", "2"] {
            start(&mut card, id);
        }
        assert_eq!(
            frame_text(&mut card),
            [
                stats(&earlier(2), 1, 1),
                row(FINISHED_MARK, ID),
                detail_row(REPLY),
                format!("{GAP_MARK}1{GAP_END}"),
                row(RUNNING_MARK, "1"),
                row(RUNNING_MARK, "2"),
            ]
        );
    }

    #[test]
    fn all_steps_shows_every_kept_entry_and_counts_the_rest() {
        const EVICTED: usize = 2;
        let mut card = card(DEFAULT_LINES);
        for call in 0..HISTORY + EVICTED {
            start(&mut card, &call.to_string());
        }
        click(&mut card, 1);
        let rows = frame_text(&mut card);
        let lead = format!("{ALL_STEPS}{STAT_SEP}");
        assert_eq!(
            rows[..3],
            [
                stats(&lead, 1, 0),
                format!("{GAP_MARK}{EVICTED}{EVICTED_END}"),
                row(RUNNING_MARK, &EVICTED.to_string()),
            ]
        );
        assert_eq!(rows.len(), HISTORY + 2);
        click(&mut card, 1);
        assert_eq!(frame_text(&mut card).len(), DEFAULT_LINES + 1);
    }

    #[test]
    fn an_ending_collapses_the_card() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        card.apply(settled(ID, true, None, REPLY));
        click(&mut card, 1);
        card.finish(false);
        assert_eq!(
            buf_text(&card.buf),
            [ended_stats(0, 1), row(FINISHED_MARK, ID)]
        );
    }

    #[test_case(|card| start(card, ID), "" ; "a_running_call")]
    #[test_case(|card| card.start(), TIMER_GAP ; "the_now_line")]
    #[tokio::test(start_paused = true)]
    async fn a_step_shows_its_timer_from_ten_seconds_on(begin: fn(&mut Card), gap: &str) {
        let mut card = card(DEFAULT_LINES);
        begin(&mut card);
        sleep(Duration::from_secs(TIMER_FROM_SECS - 1)).await;
        assert_ne!(
            styles(&last_row(&mut card)).last().map(|(_, style)| *style),
            Some(STYLE_DIM)
        );

        sleep(Duration::from_secs(1)).await;
        let timer = format!("{gap}{}", format_elapsed(TIMER_FROM_SECS));
        assert_eq!(
            styles(&last_row(&mut card)).last(),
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
        let mut painter = Painter::new(&mut feed, Some(&mut card), None);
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
                "{}{TIMER_GAP}{}",
                now_row(THINKING),
                format_elapsed(TIMER_FROM_SECS + TICKS - 1)
            )]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_bad_ending_freezes_the_card_without_its_timers() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        sleep(Duration::from_secs(TIMER_FROM_SECS)).await;
        text(&mut card, REPLY);
        card.finish(false);
        assert_eq!(
            buf_text(&card.buf),
            [ended_stats(0, 0), cancelled_row(ID), written(REPLY)]
        );
        assert_eq!(card.due(), None, "a frozen card never ticks");
    }

    #[test_case(|card| { start(card, ID); card.paint(); done(card, ID, true); card.apply(SessionActivity::TurnDone); }, true, vec![row(FINISHED_MARK, ID)] ; "a_good_run_paints_its_last_change_for_the_reply_to_replace")]
    #[test_case(|card| { card.start(); text(card, REPLY); card.paint(); card.apply(SessionActivity::TurnDone); }, true, vec![written(REPLY)] ; "a_good_run_keeps_its_written_line")]
    #[test_case(|card| { card.start(); card.paint(); card.apply(SessionActivity::TurnDone); }, true, Vec::new() ; "a_turn_that_only_thought_leaves_no_line")]
    #[test_case(|_| (), true, vec![PLUGIN_FRAME.to_owned()] ; "a_quiet_good_run_touches_nothing")]
    #[test_case(|_| (), false, vec![PLUGIN_FRAME.to_owned()] ; "a_quiet_bad_run_touches_nothing")]
    #[test_case(|card| card.start(), false, vec![PLUGIN_FRAME.to_owned()] ; "a_run_that_never_painted_touches_nothing")]
    #[test_case(|card| { card.start(); card.paint(); }, false, vec![ended_stats(0, 0)] ; "a_painted_bad_run_leaves_its_counts")]
    fn a_finished_card_leaves_the_buffer(run: fn(&mut Card), ok: bool, left: Vec<String>) {
        let mut card = card(DEFAULT_LINES);
        card.buf
            .set_lines(vec![SnapshotLine::plain(PLUGIN_FRAME.into())]);
        run(&mut card);
        card.finish(ok);
        assert_eq!(buf_text(&card.buf), left);
    }

    #[test]
    fn every_line_of_the_card_is_head() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        think(&mut card, THOUGHT);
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
        card.finish(false);

        let view = View { buf, lines: 2 };
        let card = Card::for_view(&mut slot, view, OwedPaints::default());
        card.start();
        assert_eq!(card.lines, 2, "the new prompt's room counts");
        card.paint();
        assert_eq!(buf_text(&card.buf), [cancelled_row(ID)]);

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
        assert_eq!(buf_text(&card.buf), [ended_stats(0, 0), cancelled_row(ID)]);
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
            relay.send(settled(ID, true, None, "")).unwrap();
            for piece in ["a", "b"] {
                relay.send(SessionActivity::Text(piece.into())).unwrap();
            }
            sleep(REFRESH * 2).await;
        };

        let started = Instant::now();
        let mut painter = Painter::new(&mut feed, Some(&mut card), None);
        painter.race(burst).await;
        drop(painter);

        assert_eq!(
            *painted_at.lock().unwrap(),
            [started, started + rest + wait]
        );
        assert_eq!(buf_text(&card.buf), [row(FINISHED_MARK, ID), written("ab")]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_click_repaints_at_once() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, ID);
        card.apply(settled(ID, true, None, REPLY));
        let painted_at = paint_times(&card.buf);
        let (relay, mut feed) = unbounded_channel();
        let clicked = async move {
            sleep(REFRESH / 2).await;
            relay.send(SessionActivity::Click(1)).unwrap();
            sleep(REFRESH).await;
        };

        let started = Instant::now();
        let mut painter = Painter::new(&mut feed, Some(&mut card), None);
        painter.race(clicked).await;
        drop(painter);

        assert_eq!(
            *painted_at.lock().unwrap(),
            [started, started + REFRESH / 2]
        );
        assert_eq!(
            buf_text(&card.buf),
            [row(FINISHED_MARK, ID), detail_row(REPLY)]
        );
    }
}
