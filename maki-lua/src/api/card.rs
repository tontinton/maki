//! The live card a `:prompt()` paints into the buffer a plugin hands it as
//! `view`. The card lives in Rust, so the plugin's Lua never sees the stream of
//! tokens behind it.

use std::collections::VecDeque;
use std::future::Future;
use std::iter;
use std::mem;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::channel::try_recv;
use maki_agent::{
    AgentEvent, BufferSnapshot, CutShort, SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle,
    ToolStartEvent,
};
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

pub const RUNNING: &str = "running";
pub const FAILED: &str = "failed";
pub const CANCELLED: &str = "cancelled";
pub const ONE_TOOL: &str = "1 tool";
pub const TOOL_MARK: &str = "⟶ ";
const SEP: &str = " · ";
const TOOLS: &str = " tools";
const TURN: &str = "turn ";
pub(crate) const TEXT_INDENT: &str = "  ";
const ELLIPSIS: &str = "…";
pub(crate) const STYLE_TOOL: &str = "tool";
const STYLE_DIM: &str = "dim";
const STYLE_SPINNER: &str = "spinner";
const STYLE_THINKING: &str = "thinking";
const STYLE_PREFIX: &str = "tool_prefix";
const STYLE_SUCCESS: &str = "tool_success";
const STYLE_ERROR: &str = "tool_error";

/// What a session did that its card shows. A call comes with the header its
/// tool drew and never with its input, so a call that writes a big file does
/// not copy that file into the feed.
#[derive(Debug, PartialEq)]
pub(crate) enum SessionActivity {
    Text(String),
    ToolStart {
        id: String,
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
            // Whatever streams next is the reply, so the update ends its own line.
            AgentEvent::ProgressUpdate { text } => Self::Text(format!("{text}\n")),
            AgentEvent::ToolStart(start) => Self::ToolStart {
                id: start.id.clone(),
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
/// disagree about a call.
fn drawn_header(start: &ToolStartEvent) -> Vec<SnapshotSpan> {
    start
        .render_header
        .as_ref()
        .and_then(first_line)
        .unwrap_or_else(|| {
            let text = match start.summary.trim() {
                "" => &*start.tool,
                summary => summary,
            };
            vec![span(text, STYLE_TOOL)]
        })
}

fn first_line(snapshot: &BufferSnapshot) -> Option<Vec<SnapshotSpan>> {
    let line = snapshot.lines.first()?;
    line.spans
        .iter()
        .any(|span| !span.text.trim().is_empty())
        .then(|| line.spans.clone())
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
    header: Vec<SnapshotSpan>,
    state: CallState,
}

impl Call {
    fn line(&self) -> SnapshotLine {
        let (mark, style) = match self.state {
            CallState::Running => (" ·", STYLE_SPINNER),
            CallState::Done => (" ✓", STYLE_SUCCESS),
            CallState::Failed => (" ✗", STYLE_ERROR),
            CallState::Cancelled => (" ⊘", STYLE_DIM),
        };
        let mut spans = Vec::with_capacity(self.header.len() + 2);
        spans.push(span(TOOL_MARK, STYLE_PREFIX));
        spans.extend(self.header.iter().cloned());
        spans.push(span(mark, style));
        SnapshotLine::from(spans)
    }
}

/// One card of a session: what it saw, and the buffer it paints.
pub(crate) struct Card {
    buf: Arc<SharedBuf>,
    /// Lines under the status line, shared by the calls and the streamed text.
    lines: usize,
    calls: VecDeque<Call>,
    call_count: usize,
    turns: u32,
    /// Kept a little past what the card shows, so a long line still gets its
    /// ellipsis without the whole line piling up in memory.
    streaming: String,
    last_line: String,
    ending: Option<Ending>,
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
            call_count: 0,
            turns: 0,
            streaming: String::new(),
            last_line: String::new(),
            ending: None,
            dirty: false,
            next_paint: Instant::now(),
            owed,
        }
    }

    /// A nudge prompt hands over the same buffer again and should keep
    /// counting where the last prompt stopped. Another buffer starts afresh.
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
        self.end_line();
        if self.ending.take().is_some() {
            self.dirty = true;
        }
    }

    fn apply(&mut self, activity: SessionActivity) {
        match activity {
            SessionActivity::Text(piece) => {
                self.stream(&piece);
                self.dirty = true;
            }
            SessionActivity::ToolStart { id, header } => {
                self.end_line();
                self.call_count += 1;
                if self.calls.len() == MAX_LINES {
                    self.calls.pop_front();
                }
                self.calls.push_back(Call {
                    id,
                    header,
                    state: CallState::Running,
                });
                self.dirty = true;
            }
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
                self.end_line();
                self.turns += 1;
                self.dirty = true;
            }
        }
    }

    /// A change paints at once, unless the last frame was less than
    /// [`REFRESH`] ago. Then it waits out the rest, and whatever else changes
    /// meanwhile lands in the same frame.
    fn due(&self) -> Option<Instant> {
        self.dirty.then_some(self.next_paint)
    }

    fn paint(&mut self) {
        self.dirty = false;
        self.next_paint = Instant::now() + REFRESH;
        if !self.quiet() {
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
        self.end_line();
        self.ending = Some(ending);
        self.dirty = false;
        for call in &mut self.calls {
            if call.state == CallState::Running {
                call.state = CallState::Cancelled;
            }
        }
        // A card with nothing to say leaves the buffer to the plugin, whose own
        // frame says more than a bare status line would.
        (!self.quiet()).then(|| self.frame())
    }

    fn quiet(&self) -> bool {
        self.call_count == 0 && self.turns == 0 && self.shown_text().is_none()
    }

    fn stream(&mut self, piece: &str) {
        let mut lines = piece.split('\n');
        if let Some(first) = lines.next() {
            self.push_streaming(first);
        }
        for line in lines {
            self.end_line();
            self.push_streaming(line);
        }
    }

    fn push_streaming(&mut self, text: &str) {
        let room = (TEXT_CLIP_BYTES + 1).saturating_sub(self.streaming.len());
        self.streaming
            .push_str(&text[..text.ceil_char_boundary(room)]);
    }

    fn end_line(&mut self) {
        if self.streaming.trim().is_empty() {
            self.streaming.clear();
        } else {
            self.last_line = mem::take(&mut self.streaming);
        }
    }

    fn shown_text(&self) -> Option<&str> {
        [&self.streaming, &self.last_line]
            .into_iter()
            .map(|line| line.trim_end())
            .find(|line| !line.trim_start().is_empty())
    }

    fn frame(&self) -> Frame {
        let text = self.shown_text();
        let room_for_calls = self.lines.saturating_sub(usize::from(text.is_some()));
        let mut lines = Vec::with_capacity(self.lines + 1);
        lines.push(self.status_line());
        lines.extend(
            self.calls
                .iter()
                .skip(self.calls.len().saturating_sub(room_for_calls))
                .map(Call::line),
        );
        if let Some(text) = text {
            lines.push(SnapshotLine {
                spans: vec![span(format!("{TEXT_INDENT}{}", clip(text)), STYLE_THINKING)],
                layout: None,
            });
        }
        Frame {
            buf: Arc::clone(&self.buf),
            lines,
        }
    }

    fn status_line(&self) -> SnapshotLine {
        let (word, style) = match self.ending {
            None => (RUNNING, STYLE_SPINNER),
            Some(Ending::Failed) => (FAILED, STYLE_DIM),
            Some(Ending::Cancelled) => (CANCELLED, STYLE_DIM),
        };
        let calls = match self.call_count {
            0 => None,
            1 => Some(ONE_TOOL.to_owned()),
            count => Some(format!("{count}{TOOLS}")),
        };
        let turns = (self.turns > 0).then(|| format!("{TURN}{}", self.turns));
        let mut spans = vec![span(word, style)];
        for count in [calls, turns].into_iter().flatten() {
            spans.push(span(SEP, STYLE_DIM));
            spans.push(span(count, STYLE_DIM));
        }
        SnapshotLine::from(spans)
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
    iter::from_fn(|| try_recv(feed).ok())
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
        card.apply(SessionActivity::TurnDone);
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

    fn start(card: &mut Card, id: &str) {
        card.apply(SessionActivity::ToolStart {
            id: id.into(),
            header: vec![span(id, STYLE_TOOL)],
        });
    }

    fn done(card: &mut Card, id: &str, ok: bool) {
        card.apply(SessionActivity::ToolDone { id: id.into(), ok });
    }

    fn text(card: &mut Card, piece: &str) {
        card.apply(SessionActivity::Text(piece.into()));
    }

    #[test]
    fn a_progress_update_keeps_its_own_line() {
        let mut card = card(DEFAULT_LINES);
        let update = AgentEvent::ProgressUpdate {
            text: UPDATE.into(),
        };
        card.apply(SessionActivity::of(&update).unwrap());
        assert_eq!(card.shown_text(), Some(UPDATE));
        text(&mut card, REPLY);
        assert_eq!(card.shown_text(), Some(REPLY));
    }

    #[test_case(0, 1, "running · turn 1" ; "turns_only")]
    #[test_case(1, 0, "running · 1 tool" ; "one_call")]
    #[test_case(3, 2, "running · 3 tools · turn 2" ; "calls_and_turns")]
    fn the_status_line_counts_calls_and_turns(calls: usize, turns: usize, status: &str) {
        let mut card = card(MAX_LINES);
        for id in 0..calls {
            start(&mut card, &id.to_string());
        }
        for _ in 0..turns {
            card.apply(SessionActivity::TurnDone);
        }
        assert_eq!(frame_text(&card)[0], status);
    }

    #[test_case(Some(true), " ✓", STYLE_SUCCESS ; "done")]
    #[test_case(Some(false), " ✗", STYLE_ERROR ; "failed")]
    #[test_case(None, " ⊘", STYLE_DIM ; "cut_off_by_the_run")]
    fn a_call_ends_on_its_mark(ok: Option<bool>, mark: &str, style: &str) {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, "ls");
        match ok {
            Some(ok) => done(&mut card, "ls", ok),
            None => {
                card.end(Ending::Failed);
            }
        }
        assert_eq!(
            styles(&card.frame().lines[1]),
            [(TOOL_MARK, STYLE_PREFIX), ("ls", STYLE_TOOL), (mark, style)]
        );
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
    fn a_redrawn_header_replaces_the_call_and_keeps_its_mark() {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, "save");
        done(&mut card, "save", true);
        card.apply(SessionActivity::ToolHeader {
            id: "save".into(),
            header: vec![span(DRAWN, DRAWN_STYLE)],
        });
        assert_eq!(
            styles(&card.frame().lines[1]),
            [
                (TOOL_MARK, STYLE_PREFIX),
                (DRAWN, DRAWN_STYLE),
                (" ✓", STYLE_SUCCESS)
            ]
        );
    }

    #[test_case(false, &["0", "1"] ; "calls_fill_the_room")]
    #[test_case(true, &["1"] ; "streamed_text_takes_a_call_line")]
    fn the_card_keeps_the_newest_calls_that_fit(streamed: bool, shown: &[&str]) {
        let mut card = card(2);
        for id in ["old", "0", "1"] {
            start(&mut card, id);
        }
        if streamed {
            text(&mut card, "thinking");
        }
        let frame = frame_text(&card);
        let calls: Vec<_> = frame[1..]
            .iter()
            .filter_map(|line| line.strip_prefix(TOOL_MARK)?.strip_suffix(" ·"))
            .collect();
        assert_eq!(calls, shown);
        assert_eq!(
            frame.len(),
            3,
            "the status line plus the two lines asked for"
        );
    }

    #[test]
    fn the_status_line_counts_calls_the_card_no_longer_shows() {
        let mut card = card(MAX_LINES);
        for id in 0..MAX_LINES + 3 {
            start(&mut card, &id.to_string());
        }
        assert_eq!(card.calls.len(), MAX_LINES);
        assert_eq!(
            frame_text(&card)[0],
            format!("{RUNNING}{SEP}{}{TOOLS}", MAX_LINES + 3)
        );
    }

    #[test_case(&["a\nb\nc"], "c" ; "the_line_still_streaming")]
    #[test_case(&["half", " a line"], "half a line" ; "pieces_of_one_line")]
    #[test_case(&["keep me  \n\n   \n"], "keep me" ; "blank_lines_keep_the_last_real_one")]
    fn the_card_shows_the_last_line_with_words_on_it(pieces: &[&str], shown: &str) {
        let mut card = card(DEFAULT_LINES);
        for piece in pieces {
            text(&mut card, piece);
        }
        assert_eq!(
            frame_text(&card).last().unwrap(),
            &format!("{TEXT_INDENT}{shown}")
        );
    }

    #[test_case("x", TEXT_CLIP_BYTES, false ; "at_the_cap")]
    #[test_case("x", TEXT_CLIP_BYTES + 1, true ; "one_past_the_cap")]
    #[test_case("→", TEXT_CLIP_BYTES, true ; "multibyte")]
    fn a_long_line_is_cut_on_a_character_with_an_ellipsis(unit: &str, count: usize, cut: bool) {
        let mut card = card(DEFAULT_LINES);
        text(&mut card, &unit.repeat(count));
        let shown = frame_text(&card).pop().unwrap();
        let shown = shown.strip_prefix(TEXT_INDENT).unwrap();
        assert!(shown.len() <= TEXT_CLIP_BYTES, "{} bytes", shown.len());
        assert_eq!(shown.ends_with(ELLIPSIS), cut);
        assert!(card.streaming.len() <= TEXT_CLIP_BYTES + unit.len());
    }

    #[test]
    fn every_line_of_the_card_is_head() {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::TurnDone);
        card.paint();
        let snapshot = card.buf.take();
        assert_eq!(snapshot.head, snapshot.lines.len());
    }

    fn started(summary: &str, drawn: Option<SnapshotSpan>) -> ToolStartEvent {
        ToolStartEvent {
            id: "call".into(),
            tool: "mcp__figma__save".into(),
            summary: summary.into(),
            render_header: drawn.map(|span| {
                BufferSnapshot::from_arc(Arc::new(vec![SnapshotLine::from(vec![span])]))
            }),
            annotation: None,
            input: None,
            raw_input: None,
        }
    }

    #[test_case(started("ls", Some(span(DRAWN, DRAWN_STYLE))), DRAWN, DRAWN_STYLE ; "what_the_tool_drew")]
    #[test_case(started("ls", Some(span(" ", DRAWN_STYLE))), "ls", STYLE_TOOL ; "the_summary_under_a_blank_drawing")]
    #[test_case(started("", None), "mcp__figma__save", STYLE_TOOL ; "the_name_when_nothing_else")]
    fn a_call_shows_the_header_its_row_shows(start: ToolStartEvent, text: &str, style: &str) {
        assert_eq!(drawn_header(&start), [span(text, style)]);
    }

    #[test_case(Ending::Failed, FAILED ; "failed")]
    #[test_case(Ending::Cancelled, CANCELLED ; "cancelled")]
    fn a_bad_ending_keeps_the_frame_and_says_how_it_ended(ending: Ending, word: &str) {
        let mut card = card(DEFAULT_LINES);
        start(&mut card, "ls");
        card.finish(Some(ending));
        assert_eq!(
            buf_text(&card.buf),
            [format!("{word}{SEP}{ONE_TOOL}"), format!("{TOOL_MARK}ls ⊘")]
        );
    }

    #[test_case(true, None, &[] ; "a_good_run_hands_the_row_back")]
    #[test_case(false, None, &[PLUGIN_FRAME] ; "a_quiet_good_run_touches_nothing")]
    #[test_case(false, Some(Ending::Failed), &[PLUGIN_FRAME] ; "a_quiet_bad_run_touches_nothing")]
    fn a_card_only_touches_the_buffer_once_it_has_something_to_show(
        busy: bool,
        ending: Option<Ending>,
        left: &[&str],
    ) {
        let mut card = card(DEFAULT_LINES);
        card.buf
            .set_lines(vec![SnapshotLine::plain(PLUGIN_FRAME.into())]);
        if busy {
            start(&mut card, "ls");
        }
        card.finish(ending);
        assert_eq!(buf_text(&card.buf), left);
    }

    #[test]
    fn a_prompt_on_the_same_buffer_goes_on_with_the_card() {
        let mut slot = Some(card(DEFAULT_LINES));
        let buf = Arc::clone(&slot.as_ref().unwrap().buf);
        let card = slot.as_mut().unwrap();
        start(card, "ls");
        card.finish(Some(Ending::Cancelled));

        let view = View { buf, lines: 2 };
        let card = Card::for_view(&mut slot, view, OwedPaints::default());
        card.start();
        assert_eq!(card.lines, 2, "the new prompt's room counts");
        card.paint();
        assert_eq!(
            buf_text(&card.buf),
            [
                format!("{RUNNING}{SEP}{ONE_TOOL}"),
                format!("{TOOL_MARK}ls ⊘")
            ]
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
        card.apply(SessionActivity::TurnDone);
        card.abandon();
        card.start();
        assert_eq!(buf_text(&card.buf), [format!("{CANCELLED}{SEP}turn 1")]);
        card.paint();
        assert_eq!(buf_text(&card.buf), [format!("{RUNNING}{SEP}turn 1")]);
    }

    #[test_case(true, REFRESH ; "right_after_a_paint_waits_out_the_refresh")]
    #[test_case(false, Duration::ZERO ; "on_a_rested_card_paints_at_once")]
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_activity_lands_in_one_frame(just_painted: bool, wait: Duration) {
        let mut card = card(DEFAULT_LINES);
        card.apply(SessionActivity::TurnDone);
        card.paint();
        if !just_painted {
            sleep(REFRESH).await;
        }
        let painted_at = Arc::new(Mutex::new(Vec::new()));
        card.buf.set_on_change({
            let painted_at = Arc::clone(&painted_at);
            move || painted_at.lock().unwrap().push(Instant::now())
        });
        let (relay, mut feed) = unbounded_channel();
        for piece in ["a", "b"] {
            relay.send(SessionActivity::Text(piece.into())).unwrap();
        }
        relay
            .send(SessionActivity::ToolStart {
                id: "ls".into(),
                header: vec![span("ls", STYLE_TOOL)],
            })
            .unwrap();

        let burst_at = Instant::now();
        let mut painter = Painter::new(&mut feed, Some(&mut card));
        painter.race(sleep(REFRESH * 2)).await;
        drop(painter);

        assert_eq!(*painted_at.lock().unwrap(), [burst_at + wait]);
        assert_eq!(
            buf_text(&card.buf),
            [
                format!("{RUNNING}{SEP}{ONE_TOOL}{SEP}{TURN}1"),
                format!("{TOOL_MARK}ls ·"),
                format!("{TEXT_INDENT}ab"),
            ]
        );
    }
}
