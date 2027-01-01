//! Styled lines: what a tool or a plugin writes while it runs, and how the host follows it.

use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};

const REVEAL_SEP: char = ':';
const SYNTAX_SEP: char = ':';
pub const SYNTAX_DIM: &str = "dim";

/// Wakes a loop, the UI's or a session host's, so a change made on another
/// thread shows now, not on the loop's next timed poll. Wakes pile up into one
/// until the loop looks, so a plugin writing in a tight loop costs one frame,
/// not one per write.
#[derive(Clone, Default)]
pub struct UiWaker(Arc<Notify>);

impl UiWaker {
    pub fn wake(&self) {
        self.0.notify_one();
    }

    /// Resolves once a wake came in that the loop has not taken yet.
    pub async fn woken(&self) {
        self.0.notified().await;
    }

    /// Takes a pending wake without waiting for one.
    pub fn take_wake(&self) -> bool {
        self.woken().now_or_never().is_some()
    }
}

/// Names one whole write of a buf. Appends keep it, so of two snapshots with the
/// same one the later only adds lines to the earlier, and nobody has to compare
/// them to know. It is never reused while somebody holds it.
#[derive(Debug, Clone, Default)]
pub struct WriteId(Arc<()>);

impl PartialEq for WriteId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Default)]
struct Written {
    snapshot: BufferSnapshot,
    id: WriteId,
}

/// Append-only buffer for streaming tool output to the UI. Writers append
/// to a watch channel, readers get a cheap Arc clone through a [`BufWatch`].
pub struct SharedBuf {
    committed: watch::Sender<Written>,
    /// Never marks anything seen, so a watch cloned from it sees the buf's
    /// content once a write happened, and nothing on an untouched buf.
    unseen: watch::Receiver<Written>,
    /// The loops that read this buffer when it changes: the UI for a plugin
    /// window that shows it, and the session host for a tool body it streams
    /// to its clients.
    wakers: Mutex<Vec<UiWaker>>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Opaque click handler owned by the Lua layer. It lives on the buffer
    /// itself, not on any one handle, so every handle wrapping this buf,
    /// even a foreign wrapper in another task, reaches the same handler.
    click: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
    notifying: AtomicBool,
}

impl SharedBuf {
    pub fn new() -> Self {
        let (committed, unseen) = watch::channel(Written::default());
        Self {
            committed,
            unseen,
            wakers: Mutex::default(),
            on_change: Mutex::new(None),
            click: Mutex::new(None),
            notifying: AtomicBool::new(false),
        }
    }

    pub fn set_click(&self, f: Arc<dyn Any + Send + Sync>) {
        *self.click.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    pub fn click(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.click.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear_click(&self) {
        *self.click.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Fires synchronously after every `append`/`set_lines`, on the
    /// mutating thread. The callback must not mutate this buffer; recursive
    /// notifications are silently dropped. One slot only: a second call
    /// replaces the previous watcher.
    pub fn set_on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.on_change.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// A watcher keeps everything it captured alive for as long as it is
    /// installed, so owners must clear it once the watching task retires.
    pub fn clear_on_change(&self) {
        *self.on_change.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Adding the same waker twice is a no-op.
    pub fn wake_on_change(&self, waker: &UiWaker) {
        let mut wakers = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        if !wakers.iter().any(|known| Arc::ptr_eq(&known.0, &waker.0)) {
            wakers.push(waker.clone());
        }
    }

    fn notify_change(&self) {
        for waker in self.wakers.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            waker.wake();
        }
        if self.notifying.swap(true, Ordering::AcqRel) {
            return;
        }
        let cb = self
            .on_change
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb();
        }
        self.notifying.store(false, Ordering::Release);
    }

    pub fn append(&self, line: SnapshotLine) {
        self.committed
            .send_modify(|written| Arc::make_mut(&mut written.snapshot.lines).push(line));
        self.notify_change();
    }

    pub fn set_lines(&self, lines: Vec<SnapshotLine>) {
        self.set_lines_with_head(lines, 0);
    }

    /// See [`BufferSnapshot::head`].
    pub fn set_lines_with_head(&self, lines: Vec<SnapshotLine>, head: usize) {
        self.committed.send_replace(Written {
            snapshot: BufferSnapshot {
                lines: Arc::new(lines),
                head,
            },
            id: WriteId::default(),
        });
        self.notify_change();
    }

    pub fn len(&self) -> usize {
        self.committed.borrow().snapshot.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn read(&self) -> Arc<Vec<SnapshotLine>> {
        self.take().lines
    }

    pub fn take(&self) -> BufferSnapshot {
        self.committed.borrow().snapshot.clone()
    }
}

/// One reader of a [`SharedBuf`]. A moved call streams into one buf that two
/// places draw, the row it left and its task tab. So every reader keeps its
/// own mark, and one reading never hides a change from the other.
pub struct BufWatch {
    buf: Arc<SharedBuf>,
    rx: watch::Receiver<Written>,
}

impl BufWatch {
    pub fn new(buf: Arc<SharedBuf>) -> Self {
        let rx = buf.unseen.clone();
        Self { buf, rx }
    }

    pub fn buf(&self) -> &Arc<SharedBuf> {
        &self.buf
    }

    /// The buf's lines, if they changed since this watch last looked.
    pub fn changed(&mut self) -> Option<BufferSnapshot> {
        self.written().map(|(snapshot, _)| snapshot)
    }

    /// The same, with the whole write the lines go back to.
    pub fn written(&mut self) -> Option<(BufferSnapshot, WriteId)> {
        if !self.rx.has_changed().unwrap_or(false) {
            return None;
        }
        let written = self.rx.borrow_and_update();
        Some((written.snapshot.clone(), written.id.clone()))
    }
}

impl Default for SharedBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SharedBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedBuf").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BufferSnapshot {
    pub lines: Arc<Vec<SnapshotLine>>,
    /// How many leading lines say what the buffer is about, like the command
    /// above a bash output. A tool row that moved to the background keeps
    /// only these, because the rest now streams in the task's tab.
    #[serde(skip)]
    pub head: usize,
}

impl BufferSnapshot {
    pub fn from_arc(lines: Arc<Vec<SnapshotLine>>) -> Self {
        Self { lines, head: 0 }
    }

    /// The [`Self::head`] lines alone, or `None` when there are none.
    pub fn head_only(&self) -> Option<Self> {
        let head = self.head.min(self.lines.len());
        (head > 0).then(|| Self {
            lines: Arc::new(self.lines[..head].to_vec()),
            head,
        })
    }

    pub fn plain_text(text: String) -> Self {
        Self::from_arc(Arc::new(vec![SnapshotLine::plain(text)]))
    }

    pub fn first_line_text(&self) -> String {
        self.lines
            .first()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect())
            .unwrap_or_default()
    }

    /// The lines as they were set. What the UI lays out itself reads as its
    /// source, a folded part included.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            for span in &line.spans {
                out.push_str(&span.text);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotLine {
    pub spans: Vec<SnapshotSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<LineLayout>,
}

impl SnapshotLine {
    pub fn plain(text: String) -> Self {
        Self::from(vec![SnapshotSpan {
            text,
            style: SpanStyle::Default,
        }])
    }
}

impl From<Vec<SnapshotSpan>> for SnapshotLine {
    fn from(spans: Vec<SnapshotSpan>) -> Self {
        Self {
            spans,
            layout: None,
        }
    }
}

/// The part of a body that needs a width, which only the client that draws it
/// has. It counts lines, so it holds wherever a plugin moves them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineLayout {
    /// This line and those below it, `lines` in all, are the source of one
    /// markdown document. The last span of each is source. What stands before
    /// it on the first line goes ahead of the first row drawn, and every other
    /// row is indented as far.
    Markdown {
        lines: usize,
        /// Columns the document takes at most.
        max_width: Option<u16>,
    },
    /// Of what the `lines` above this one draw, at most `max_lines` show. This
    /// line stands for the rest: its spans go ahead of a note that counts it.
    Fold {
        lines: usize,
        max_lines: usize,
        /// What `max_lines` becomes once somebody opens the fold, which then
        /// shows the first lines. `None` for one that opens no further, so its
        /// note offers no click.
        open_lines: Option<usize>,
        /// The last lines show, below the note, instead of the first ones.
        tail: bool,
        /// Lines the plugin had no room to keep. The note counts them too.
        dropped: usize,
    },
    /// One row of the screen. The last `tail` spans always show, and what
    /// stands before them is cut with an ellipsis if it does not fit.
    Row {
        tail: usize,
        /// The tail sits at the right edge, or else right behind the rest.
        flush: bool,
    },
}

/// A named style `reveal:<key>:<style>` asks the UI to type the span out like
/// streamed text, drawn in `<style>`. The key is the span's identity: the same
/// key with longer text types on from where it was, a new key on a live row
/// types from the start, and anything else shows at once.
const REVEAL_PREFIX: &str = "reveal:";

pub fn reveal_style(key: u64, style: &str) -> SpanStyle {
    SpanStyle::Named(format!("{REVEAL_PREFIX}{key}{REVEAL_SEP}{style}"))
}

/// The key and the style a `reveal:` name carries.
pub fn parse_reveal(name: &str) -> Option<(u64, &str)> {
    let (key, style) = name.strip_prefix(REVEAL_PREFIX)?.split_once(REVEAL_SEP)?;
    Some((key.parse().ok()?, style))
}

/// A named style `syntax:<scopes>` is code in these TextMate scopes, outermost
/// first and parted by spaces. A host does not know the themes of its clients,
/// so each of them looks up what its own does with such code. A look can
/// follow, as in `syntax:<scopes>:<look>`: [`SYNTAX_DIM`], or the name of a
/// style like `diff_old` that lies behind the code.
const SYNTAX_PREFIX: &str = "syntax:";

pub fn syntax_style_name(scopes: &str, look: Option<&str>) -> String {
    match look {
        Some(look) => format!("{SYNTAX_PREFIX}{scopes}{SYNTAX_SEP}{look}"),
        None => format!("{SYNTAX_PREFIX}{scopes}"),
    }
}

/// The scopes and the look of a `syntax:` name. A look has no colon, so it is
/// never a `syntax:` name again.
pub fn parse_syntax(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix(SYNTAX_PREFIX)?;
    Some(match rest.rsplit_once(SYNTAX_SEP) {
        Some((scopes, look)) => (scopes, Some(look)),
        None => (rest, None),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSpan {
    pub text: String,
    pub style: SpanStyle,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum SpanStyle {
    #[default]
    Default,
    Named(String),
    Inline(InlineStyle),
}

/// A color a plugin can ask for. `Ansi` and `Default` keep terminal-owned
/// colors symbolic all the way to the renderer, so maki never has to guess
/// what a given index looks like on the user's terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpanColor {
    /// Serializes as `[r, g, b]`, matching sessions written before palette
    /// colors existed.
    Rgb((u8, u8, u8)),
    Ansi(u8),
    /// Serializes as the string `"default"`, the same spelling themes use.
    Default(DefaultColor),
}

/// Gives [`SpanColor::Default`] a distinct serialized shape under
/// `#[serde(untagged)]`, which has no room for a unit variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultColor {
    Default,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InlineStyle {
    pub fg: Option<SpanColor>,
    pub bg: Option<SpanColor>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub dim: bool,
    pub strikethrough: bool,
    pub reversed: bool,
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test]
    fn clear_on_change_stops_notifications() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let buf = SharedBuf::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let f = Arc::clone(&fired);
        buf.set_on_change(move || {
            f.fetch_add(1, Ordering::SeqCst);
        });
        buf.append(SnapshotLine::default());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        buf.clear_on_change();
        buf.append(SnapshotLine::default());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    /// Search and the UI's error-dedup guard depend on this exact shape:
    /// spans join bare, lines join with one newline, no trailing newline.
    #[test]
    fn buffer_snapshot_text_joins_spans_and_lines() {
        let snap = BufferSnapshot::from_arc(Arc::new(vec![
            SnapshotLine {
                spans: vec![
                    SnapshotSpan {
                        text: "1 ".into(),
                        style: SpanStyle::Named("line_nr".into()),
                    },
                    SnapshotSpan {
                        text: "print('hi')".into(),
                        style: SpanStyle::Default,
                    },
                ],
                layout: None,
            },
            SnapshotLine::default(),
            SnapshotLine::plain("out".into()),
        ]));
        assert_eq!(snap.text(), "1 print('hi')\n\nout");
        assert_eq!(BufferSnapshot::from_arc(Arc::new(vec![])).text(), "");
    }

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine {
            spans: vec![SnapshotSpan {
                text: text.into(),
                style: SpanStyle::Default,
            }],
            layout: None,
        }
    }

    #[test]
    fn every_watch_sees_each_change_once() {
        let buf = Arc::new(SharedBuf::new());
        let mut row = BufWatch::new(Arc::clone(&buf));
        let mut tab = BufWatch::new(Arc::clone(&buf));
        assert!(row.changed().is_none(), "an untouched buf has nothing new");

        buf.append(line("a"));
        buf.append(line("b"));

        for watch in [&mut row, &mut tab] {
            assert_eq!(watch.changed().unwrap().text(), "a\nb");
            assert!(watch.changed().is_none());
        }
    }

    #[test]
    fn only_appends_keep_the_write_id() {
        let buf = Arc::new(SharedBuf::new());
        let mut watch = BufWatch::new(Arc::clone(&buf));
        let mut last = || watch.written().unwrap().1;
        buf.append(line("a"));
        let first = last();
        buf.append(line("b"));
        assert_eq!(last(), first);
        buf.set_lines(vec![line("a"), line("b"), line("c")]);
        assert_ne!(last(), first);
    }

    #[test]
    fn every_waker_hears_a_change() {
        let buf = SharedBuf::new();
        let (ui, host) = (UiWaker::default(), UiWaker::default());
        buf.wake_on_change(&ui);
        buf.wake_on_change(&host);
        buf.append(line("a"));
        assert!(ui.take_wake());
        assert!(host.take_wake());
    }

    #[test]
    fn shared_buf_arc_snapshot_isolation() {
        let buf = SharedBuf::new();
        buf.append(line("a"));
        buf.append(line("b"));
        let snap = buf.read();
        buf.append(line("c"));
        assert_eq!(snap.len(), 2, "held Arc must not see new appends");
        assert_eq!(buf.read().len(), 3);
    }

    #[test_case(&[],         ""     ; "emptied_buf_reports_the_write")]
    #[test_case(&["a", "b"], "a\nb" ; "written_buf_shows_its_content")]
    fn fresh_watch_sees_what_was_written(written: &[&str], expected: &str) {
        let buf = Arc::new(SharedBuf::new());
        buf.set_lines(written.iter().copied().map(line).collect());
        let mut watch = BufWatch::new(buf);
        assert_eq!(watch.changed().unwrap().text(), expected);
        assert!(watch.changed().is_none());
    }

    #[test]
    fn buffer_snapshot_first_line_text() {
        assert_eq!(BufferSnapshot::default().first_line_text(), "");

        let multi = BufferSnapshot::from_arc(Arc::new(vec![SnapshotLine {
            spans: vec![
                SnapshotSpan {
                    text: "hello ".into(),
                    style: SpanStyle::Default,
                },
                SnapshotSpan {
                    text: "world".into(),
                    style: SpanStyle::Named("bold".into()),
                },
            ],
            layout: None,
        }]));
        assert_eq!(multi.first_line_text(), "hello world");
    }

    #[test_case(SpanStyle::Default ; "default")]
    #[test_case(SpanStyle::Named("comment".into()) ; "named")]
    #[test_case(SpanStyle::Inline(InlineStyle {
        fg: Some(SpanColor::Rgb((255, 0, 0))),
        bg: None,
        bold: true,
        italic: false,
        underline: true,
        dim: false,
        strikethrough: false,
        reversed: true,
    }) ; "inline")]
    fn snapshot_span_serde_roundtrip(style: SpanStyle) {
        let span = SnapshotSpan {
            text: "test".into(),
            style,
        };
        let json = serde_json::to_string(&span).unwrap();
        let parsed: SnapshotSpan = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, span);
    }

    /// `#[serde(untagged)]` exists purely so sessions written before palette
    /// colors still load, so the wire shapes are pinned rather than left to
    /// whatever the variant order happens to produce.
    #[test_case(SpanColor::Rgb((255, 0, 0)), "[255,0,0]" ; "rgb stays a triple")]
    #[test_case(SpanColor::Ansi(4), "4" ; "palette index is a bare number")]
    #[test_case(SpanColor::Default(DefaultColor::Default), "\"default\"" ; "terminal default is a string")]
    fn span_color_wire_format(color: SpanColor, expected: &str) {
        assert_eq!(serde_json::to_string(&color).unwrap(), expected);
        assert_eq!(
            serde_json::from_str::<SpanColor>(expected).unwrap(),
            color,
            "a stored session must read back as what wrote it"
        );
    }
}
