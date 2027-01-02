use crate::animation::Typewriter;
use crate::components::thinking::{self, LiveTail};
use crate::markdown::paint_semantic;
use crate::theme;
use crate::wrap;

use maki_markdown::render::StreamRenderer;
use ratatui::style::Style;
use ratatui::text::Line;
use std::sync::Arc;

/// When the lines were painted for: a change to either repaints everything.
#[derive(PartialEq, Eq)]
struct CacheKey {
    width: u16,
    theme_gen: u64,
}

/// How a stream paints: the label that opens the message and the two styles.
struct Paint {
    prefix: &'static str,
    text: Style,
    label: Style,
}

/// Streaming markdown cache.
///
/// The stream only ever grows, and `StreamRenderer` keeps everything before
/// the end later text can rewrite, so that part is painted once. A repaint
/// paints just the lines the renderer hands back for what arrived since, which
/// keeps a frame's cost tied to the new bytes and not to the length of the
/// reply.
#[derive(Default)]
struct StreamingCache {
    key: Option<CacheKey>,
    stream: StreamRenderer,
    /// Painted lines for the committed source plus the last tail.
    lines: Arc<Vec<Line<'static>>>,
    /// Lines of `lines` that come from committed source.
    stable_lines: usize,
    /// The row each committed block of [`wrap::ROW_SAMPLE_LINES`] lines starts
    /// at, counted as the lines are painted.
    samples: Vec<u32>,
    /// Rows the committed lines take at the key's width.
    committed_rows: u32,
    /// Rows of all of `lines` at the key's width, tail included.
    rows: u16,
    /// Text length `lines` was built for.
    src_len: usize,
}

/// Painted lines shared with a live or freshly flushed segment, with the rows
/// and row checkpoints the cache counted while painting, so the segment needs
/// no measure of its own.
pub struct Painted {
    pub lines: Arc<Vec<Line<'static>>>,
    pub rows: u16,
    pub samples: Vec<u32>,
}

impl StreamingCache {
    fn invalidate(&mut self) {
        *self = Self::default();
    }

    /// Returns `true` when the cache was repopulated.
    ///
    /// `visible` may only have grown since the last call, by appending: the
    /// committed prefix is never read again. A caller that replaces the text
    /// calls [`Self::invalidate`] first.
    fn get_or_update(&mut self, visible: &str, paint: &Paint, width: u16) -> bool {
        let key = CacheKey {
            width,
            theme_gen: theme::generation(),
        };
        let fresh = self.key.as_ref() != Some(&key) || visible.len() < self.src_len;
        if fresh {
            self.invalidate();
            self.key = Some(key);
        } else if self.src_len == visible.len() {
            return false;
        }

        let lines = Arc::make_mut(&mut self.lines);
        lines.truncate(self.stable_lines);

        let streamed = self.stream.render(visible, width);
        if !streamed.committed.is_empty() {
            let before = lines.len();
            paint_piece(lines, streamed.committed, paint);
            let mut measure = wrap::Measure::new(width);
            for (offset, line) in lines[before..].iter().enumerate() {
                if (before + offset).is_multiple_of(wrap::ROW_SAMPLE_LINES) {
                    self.samples.push(self.committed_rows);
                }
                self.committed_rows = self
                    .committed_rows
                    .saturating_add(u32::from(measure.rows(line)));
            }
            self.stable_lines = lines.len();
        }
        if streamed.tail.is_empty() {
            // Nothing painted yet: the label still stands in for the message.
            if lines.is_empty() {
                lines.extend(paint_semantic(&[], paint.prefix, paint.text, paint.label));
            }
        } else {
            paint_piece(lines, streamed.tail, paint);
        }

        let tail_rows = measure_rows(&lines[self.stable_lines..], width);
        self.rows = self
            .committed_rows
            .saturating_add(tail_rows)
            .min(u32::from(u16::MAX)) as u16;
        self.src_len = visible.len();
        true
    }
}

/// Paints one piece of the document onto `lines`. The label opens the
/// message, so it goes on whatever is painted first.
fn paint_piece(
    lines: &mut Vec<Line<'static>>,
    piece: &[maki_markdown::render::Line],
    paint: &Paint,
) {
    if piece.is_empty() {
        return;
    }
    let prefix = if lines.is_empty() { paint.prefix } else { "" };
    lines.extend(paint_semantic(piece, prefix, paint.text, paint.label));
}

impl StreamingCache {
    fn painted(&self) -> Painted {
        Painted {
            lines: Arc::clone(&self.lines),
            rows: self.rows,
            samples: self.samples.clone(),
        }
    }
}

/// Rows `lines` take at `width`.
fn measure_rows(lines: &[Line<'_>], width: u16) -> u32 {
    let mut measure = wrap::Measure::new(width);
    lines.iter().fold(0u32, |rows, line| {
        rows.saturating_add(u32::from(measure.rows(line)))
    })
}

/// Memoized [`thinking::render_tail`] keyed by what it was asked for,
/// `None` result included, so a collapsed stream with nothing new to show
/// repaints for free.
type TailCache = Option<(TailKey, Option<Vec<Line<'static>>>)>;

#[derive(PartialEq, Eq)]
struct TailKey {
    width: u16,
    theme_gen: u64,
    /// Visible byte length; the tail only grows by appending.
    len: usize,
    rows: usize,
}

pub(crate) struct StreamingContent {
    typewriter: Typewriter,
    cache: StreamingCache,
    tail: TailCache,
    live_tail: LiveTail,
    paint: Paint,
    /// Newlines streamed so far, so the collapsed header's line count costs
    /// no walk of the whole buffer.
    newlines: usize,
}

impl StreamingContent {
    pub fn new(
        prefix: &'static str,
        text_style: Style,
        prefix_style: Style,
        ms_per_char: u64,
    ) -> Self {
        Self {
            typewriter: Typewriter::with_speed(ms_per_char),
            cache: StreamingCache::default(),
            tail: None,
            live_tail: LiveTail::default(),
            paint: Paint {
                prefix,
                text: text_style,
                label: prefix_style,
            },
            newlines: 0,
        }
    }

    pub fn push(&mut self, text: &str) {
        self.newlines += text.bytes().filter(|&b| b == b'\n').count();
        self.typewriter.push(text);
    }

    pub fn clear(&mut self) {
        self.take_all();
    }

    pub fn take_all(&mut self) -> String {
        self.cache.invalidate();
        self.tail = None;
        self.live_tail = LiveTail::default();
        self.newlines = 0;
        self.typewriter.take_all()
    }

    pub fn is_empty(&self) -> bool {
        self.typewriter.is_empty()
    }

    /// Counts everything streamed so far, revealed or not.
    pub fn line_count(&self) -> usize {
        if self.typewriter.is_empty() {
            0
        } else {
            self.newlines + 1
        }
    }

    pub fn is_animating(&self) -> bool {
        self.typewriter.is_animating()
    }

    pub fn ms_per_char(&self) -> u64 {
        self.typewriter.ms_per_char()
    }

    pub fn set_style(&mut self, prefix: &'static str, text_style: Style, prefix_style: Style) {
        self.paint = Paint {
            prefix,
            text: text_style,
            label: prefix_style,
        };
        self.cache.invalidate();
        self.tail = None;
    }

    #[cfg(test)]
    pub fn cached_lines(&self) -> &[Line<'static>] {
        &self.cache.lines
    }

    pub fn render_lines(&mut self, width: u16) -> &[Line<'static>] {
        self.typewriter.tick();
        self.cache
            .get_or_update(self.typewriter.visible(), &self.paint, width);
        self.cache.lines.as_slice()
    }

    /// The same lines shared with a live segment, with the rows and row
    /// checkpoints the cache counted while painting them, so the segment
    /// needs no walk of its own.
    pub fn render_shared(&mut self, width: u16) -> Painted {
        self.typewriter.tick();
        self.cache
            .get_or_update(self.typewriter.visible(), &self.paint, width);
        self.cache.painted()
    }

    /// The painted lines for the whole streamed buffer, for the message a
    /// flush turns this stream into: the segment reuses them instead of
    /// rendering the reply again. Whatever the typewriter had not revealed yet
    /// is painted here, in the same stream, so only that part gets rendered.
    ///
    /// `None` when a line is over the stream's truncation limit, since the
    /// finished message draws it in full and the lines would not match.
    pub fn flushed_lines(&mut self, width: u16) -> Option<Painted> {
        let buffer = self.typewriter.buffer();
        let fits = !buffer
            .lines()
            .any(|line| line.len() > maki_markdown::render::STREAM_MAX_LINE_BYTES);
        if !fits {
            return None;
        }
        self.cache.get_or_update(buffer, &self.paint, width);
        Some(self.cache.painted())
    }

    /// [`thinking::render_tail`] of what the typewriter has revealed.
    pub fn render_tail(&mut self, rows: usize, width: u16) -> Option<&[Line<'static>]> {
        self.typewriter.tick();
        let visible = self.typewriter.visible();
        let key = TailKey {
            width,
            theme_gen: theme::generation(),
            len: visible.len(),
            rows,
        };
        if self.tail.as_ref().is_none_or(|(cached, _)| cached != &key) {
            let lines = thinking::render_tail(
                visible,
                rows,
                width,
                self.paint.text,
                Some(&mut self.live_tail),
            );
            self.tail = Some((key, lines));
        }
        self.tail.as_ref().and_then(|(_, lines)| lines.as_deref())
    }

    #[cfg(test)]
    pub fn buffer(&self) -> &str {
        self.typewriter.buffer()
    }

    #[cfg(test)]
    pub fn set_buffer(&mut self, text: &str) {
        self.cache.invalidate();
        self.tail = None;
        self.newlines = text.bytes().filter(|&b| b == b'\n').count();
        self.typewriter.set_buffer(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::text_to_lines;
    use ratatui::style::Style;
    use test_case::test_case;

    /// A zero character delay makes every `render_lines` reveal the whole
    /// buffer, so nothing here depends on wall-clock timing.
    const INSTANT: u64 = 0;
    const CHUNK_BYTES: usize = 5;
    const TEST_WIDTH: u16 = 80;
    const THEME_A: &str = "dracula";
    const THEME_B: &str = "tokyonight";
    const FIRST_MESSAGE: &str = "intro\n```rust\nfn main() {\n    let x = 42;\n}\n```\ntail";
    /// Code block at the same index as the first message, different language and
    /// a shorter body: exactly the shape a reused `CodeHighlighter` gets wrong.
    const SECOND_MESSAGE: &str = "```python\nx = 1\ny = 2\n```\nend";

    fn lines_text(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn paint() -> Paint {
        let style = Style::default();
        Paint {
            prefix: "",
            text: style,
            label: style,
        }
    }

    fn style_of(prefix: &'static str) -> Paint {
        let style = Style::default();
        Paint {
            prefix,
            text: style,
            label: style,
        }
    }

    fn cache_lines_text(cache: &StreamingCache) -> Vec<String> {
        lines_text(&cache.lines)
    }

    fn full_render_lines(text: &str, prefix: &str, width: u16) -> Vec<String> {
        let style = Style::default();
        text_to_lines(text, prefix, style, style, width, None)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn stream_message(sc: &mut StreamingContent, text: &str) -> Vec<Line<'static>> {
        let mut sent = 0;
        while sent < text.len() {
            let mut end = (sent + CHUNK_BYTES).min(text.len());
            while !text.is_char_boundary(end) {
                end += 1;
            }
            sc.push(&text[sent..end]);
            sc.render_lines(TEST_WIDTH);
            sent = end;
        }
        sc.render_lines(TEST_WIDTH).to_vec()
    }

    /// Every render truncates the highlighter vector to the number of code
    /// blocks it saw, so a second message arriving with its fence already
    /// complete is where stale state actually survives.
    fn show_message(sc: &mut StreamingContent, text: &str) -> Vec<Line<'static>> {
        sc.push(text);
        sc.render_lines(TEST_WIDTH).to_vec()
    }

    /// The streaming highlighters are keyed by block position, ignore a language
    /// change, and replay their old spans when the new code is shorter. So a
    /// `StreamingContent` that does not rebuild its renderer on `take_all` or
    /// `clear` paints the previous message's code inside the next one.
    #[test_case(true  ; "take_all")]
    #[test_case(false ; "clear")]
    fn renderer_resets_between_messages(via_take_all: bool) {
        // The default syntect theme paints every scope the same colour, so
        // without a real one a leaked language would not show up in the styles.
        theme::set(theme::load_by_name(THEME_A).expect(THEME_A));
        let style = Style::default();
        let mut sc = StreamingContent::new("", style, style, INSTANT);
        stream_message(&mut sc, FIRST_MESSAGE);
        if via_take_all {
            assert_eq!(sc.take_all(), FIRST_MESSAGE);
        } else {
            sc.clear();
        }
        let reused = show_message(&mut sc, SECOND_MESSAGE);

        let expected = show_message(
            &mut StreamingContent::new("", style, style, INSTANT),
            SECOND_MESSAGE,
        );
        assert_eq!(
            reused, expected,
            "second message must not inherit the first message's highlighter state"
        );
    }

    /// `StreamingCache` keys on `theme::generation()` while the renderer inside
    /// it keys on `maki_highlight::theme_generation()`. The two only agree
    /// because `theme::set` refreshes the syntax theme, and if that coupling
    /// breaks, unchanged text keeps the old palette forever.
    #[test]
    fn theme_change_repaints_identical_text() {
        let mut cache = StreamingCache::default();
        theme::set(theme::load_by_name(THEME_A).expect(THEME_A));
        cache.get_or_update(FIRST_MESSAGE, &paint(), TEST_WIDTH);
        let before = cache.lines.clone();

        theme::set(theme::load_by_name(THEME_B).expect(THEME_B));
        let rerendered = cache.get_or_update(FIRST_MESSAGE, &paint(), TEST_WIDTH);

        assert!(rerendered, "a theme change must miss the cache");
        assert_eq!(
            cache_lines_text(&cache),
            lines_text(&before),
            "only the palette changed, the text must not"
        );
        assert_ne!(cache.lines, before, "the repaint must use the new palette");
    }

    /// The cache must draw what a one-shot render of the same prefix draws at
    /// every frame a live stream paints, and what the non-incremental path
    /// draws at the end, the shape a finished message is rendered with.
    #[test_case(
        "Hello **bold**\n```rust\nfn main() {}\n```\nAfter code\n- list item",
        "p> "
        ; "single_code_block_with_prefix"
    )]
    #[test_case(
        "text\n```py\nx=1\n```\nmiddle\n```js\ny=2\n```\ntail",
        ""
        ; "multiple_code_blocks"
    )]
    #[test_case(
        "Before table\n\n| Name | Value |\n| --- | --- |\n| foo | 42 |\n| bar | 99 |\n\nAfter table",
        ""
        ; "table_between_paragraphs"
    )]
    #[test_case(
        "| H |\n| --- |\n| d |",
        ""
        ; "table_only"
    )]
    #[test_case(
        "| Tier | Tools | When |\n| --- | --- | --- |\n| Best | code_execution | Chained calls |\n| Good | index | File structure |\n| Costly | read | Full file reads |",
        ""
        ; "table_many_rows"
    )]
    #[test_case(
        "Here is some code:\n```rust\nfn main() {}\n```\n\n| Tier | Tools |\n| --- | --- |\n| Best | code_execution |\n| Good | index |\n| Costly | read |",
        ""
        ; "table_after_code_block"
    )]
    fn streaming_cache_final_matches_full_render(full_text: &str, prefix: &'static str) {
        let width = 80;
        let mut cache = StreamingCache::default();

        let step = 7;
        let mut end = step;
        while end <= full_text.len() {
            if !full_text.is_char_boundary(end) {
                end += 1;
                continue;
            }
            let shown = &full_text[..end];
            cache.get_or_update(shown, &style_of(prefix), width);
            assert_eq!(
                cache_lines_text(&cache),
                fresh_stream_lines(shown, prefix, width),
                "prefix mismatch at {shown:?}"
            );
            end += step;
        }

        cache.get_or_update(full_text, &style_of(prefix), width);
        assert_eq!(
            cache_lines_text(&cache),
            fresh_stream_lines(full_text, prefix, width),
            "final render mismatch for:\n  {full_text:?}"
        );
        assert_eq!(
            cache_lines_text(&cache),
            full_render_lines(full_text, prefix, width),
            "final render mismatch for:\n  {full_text:?}"
        );
    }

    /// What a stream that started on `text` would paint in one go: the same
    /// pieces `StreamRenderer` hands back, joined the same way.
    fn fresh_stream_lines(text: &str, prefix: &'static str, width: u16) -> Vec<String> {
        let style = Style::default();
        let paint = Paint {
            prefix,
            text: style,
            label: style,
        };
        let mut stream = StreamRenderer::new();
        let mut lines = Vec::new();
        let streamed = stream.render(text, width);
        paint_piece(&mut lines, streamed.committed, &paint);
        paint_piece(&mut lines, streamed.tail, &paint);
        lines_text(&lines)
    }

    #[test]
    fn incremental_cache_correct_after_content_jump() {
        let width = 80;
        let mut cache = StreamingCache::default();

        cache.get_or_update("partial text", &paint(), width);

        let text = "block1\n```py\nx=1\n```\nblock2\n```js\ny=2\n```\ntail";
        cache.get_or_update(text, &paint(), width);

        let expected = full_render_lines(text, "", width);
        assert_eq!(cache_lines_text(&cache), expected);
    }

    #[test]
    fn invalidate_then_rerender_matches_full() {
        let width = 80;
        let mut cache = StreamingCache::default();
        let text = "hello\n```rust\nfn x(){}\n```\nafter";
        cache.get_or_update(text, &paint(), width);
        cache.invalidate();
        cache.get_or_update(text, &paint(), width);
        assert_eq!(cache_lines_text(&cache), full_render_lines(text, "", width));
    }

    /// The cache commits what it rendered and never reads it back, so a
    /// caller that replaces the text instead of appending has to invalidate
    /// first: a same-length replacement must not come back as a cache hit.
    #[test]
    fn invalidated_cache_rerenders_equal_length_content() {
        let width = 80;
        let mut cache = StreamingCache::default();

        let first = "**bold text**";
        let second = "*italic txt*!";
        assert_eq!(first.len(), second.len());

        cache.get_or_update(first, &paint(), width);
        let first_lines = cache_lines_text(&cache);
        assert_eq!(first_lines, full_render_lines(first, "", width));

        cache.invalidate();
        cache.get_or_update(second, &paint(), width);
        let second_lines = cache_lines_text(&cache);
        assert_eq!(second_lines, full_render_lines(second, "", width));
        assert_ne!(
            first_lines, second_lines,
            "cache must re-render when bytes change at equal length"
        );
    }

    #[test]
    fn cache_invalidates_on_width_change() {
        let mut cache = StreamingCache::default();
        let text = "```rust\nfn extremely_long_function_name_that_definitely_will_not_fit(arg_one: &str, arg_two: usize) {}\n```";

        cache.get_or_update(text, &paint(), 200);
        let wide = cache.lines.len();
        cache.get_or_update(text, &paint(), 30);
        let narrow = cache.lines.len();
        assert!(
            narrow > wide,
            "narrower width must produce more wrapped lines (wide={wide}, narrow={narrow})"
        );
    }

    #[test_case(
        "| Name | Value |\n| --- | --- |\n| foo | 42 |",
        "\n| bar | 99 |"
        ; "same_column_count_row"
    )]
    #[test_case(
        "| Col |\n| --- |\n| data |",
        "\n| new | val |"
        ; "row_adds_column_at_pipe_boundary"
    )]
    fn streaming_table_no_line_count_oscillation(base: &str, suffix: &str) {
        let width = 80;
        let mut cache = StreamingCache::default();

        cache.get_or_update(base, &paint(), width);
        let mut prev_count = cache.lines.len();

        let chars: Vec<char> = suffix.chars().collect();
        for i in 1..=chars.len() {
            let partial: String = chars[..i].iter().collect();
            let text = format!("{base}{partial}");
            cache.get_or_update(&text, &paint(), width);
            assert!(
                cache.lines.len() >= prev_count.saturating_sub(1),
                "line count dropped from {prev_count} to {} at partial {partial:?}",
                cache.lines.len()
            );
            prev_count = cache.lines.len();
        }
    }

    #[test]
    fn streaming_table_partial_row_always_in_table() {
        let width = 80;
        let mut cache = StreamingCache::default();

        let base = "| A | B |\n| --- | --- |\n| 1 | 2 |";
        cache.get_or_update(base, &paint(), width);
        let base_lines = cache_lines_text(&cache);

        let partial = format!("{base}\n| 3 | in pro");
        cache.get_or_update(&partial, &paint(), width);
        let partial_lines = cache_lines_text(&cache);
        assert!(
            partial_lines.len() > base_lines.len(),
            "partial row should add lines to the table"
        );
        let has_partial_content = partial_lines.iter().any(|l| l.contains("in pro"));
        assert!(
            has_partial_content,
            "partial cell content should be rendered in table"
        );

        let complete = format!("{base}\n| 3 | in progress |");
        cache.get_or_update(&complete, &paint(), width);
        let complete_lines = cache_lines_text(&cache);
        let has_complete_content = complete_lines.iter().any(|l| l.contains("in progress"));
        assert!(
            has_complete_content,
            "complete cell content should be rendered"
        );
    }

    #[test]
    fn mutations_invalidate_cache() {
        let style = Style::default();

        let mut sc = StreamingContent::new("", style, style, 4);
        sc.set_buffer("hello world");
        sc.render_lines(80);
        sc.clear();
        assert!(sc.is_empty());
        assert!(sc.cache.key.is_none());
        assert!(sc.cache.lines.is_empty());

        sc.set_buffer("hello");
        sc.render_lines(80);
        let text = sc.take_all();
        assert_eq!(text, "hello");
        assert!(sc.is_empty());
        assert!(sc.cache.key.is_none());

        let mut sc = StreamingContent::new("old> ", style, style, 4);
        sc.set_buffer("text");
        sc.render_lines(80);
        let new_style = Style::default().fg(ratatui::style::Color::Red);
        sc.set_style("new> ", new_style, new_style);
        assert!(sc.cache.lines.is_empty());
    }

    #[test]
    fn cache_hit_returns_false() {
        let mut cache = StreamingCache::default();
        cache.get_or_update("hello", &paint(), 80);
        let hit = cache.get_or_update("hello", &paint(), 80);
        assert!(
            !hit,
            "second identical call must be a cache hit (return false)"
        );
    }

    #[test]
    fn set_style_invalidates_visual_output() {
        let style = Style::default();
        let red = Style::default().fg(ratatui::style::Color::Red);

        let mut sc = StreamingContent::new("old> ", style, style, 4);
        sc.set_buffer("hello");
        let before: Vec<String> = sc
            .render_lines(80)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(before.iter().any(|l| l.contains("old> ")));

        sc.set_style("new> ", red, red);
        let after: Vec<String> = sc
            .render_lines(80)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(after.iter().any(|l| l.contains("new> ")));
        assert!(!after.iter().any(|l| l.contains("old> ")));
    }

    #[test]
    fn empty_content_produces_output() {
        let mut cache = StreamingCache::default();
        let repopulated = cache.get_or_update("", &paint(), 80);
        assert!(repopulated);
        assert!(
            !cache.lines.is_empty(),
            "empty content should still produce lines"
        );
    }
}
