use crate::animation::Typewriter;
use crate::components::thinking::{self, LiveTail};
use crate::markdown::paint_semantic;
use crate::theme;
use crate::wrap;

use maki_markdown::render::{Renderer, Slots};
use ratatui::style::Style;
use ratatui::text::Line;
use std::sync::Arc;

const STREAMING_MAX_LINE_BYTES: usize = 5_000;

/// When the lines were painted for: a change to either repaints everything.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    width: u16,
    theme_gen: u64,
}

/// How a stream paints: the label that opens the message and the two styles.
#[derive(Clone, Copy)]
struct Paint {
    prefix: &'static str,
    text: Style,
    label: Style,
}

/// Streaming markdown cache.
///
/// A stream only ever grows, and everything before [`maki_markdown::stable_prefix`]
/// can no longer change, so that part is painted once and kept. A repaint
/// renders just the tail that can still change, which is what keeps a frame's
/// cost tied to the bytes that arrived instead of to the length of the reply.
#[derive(Default)]
struct StreamingCache {
    key: Option<CacheKey>,
    /// Painted lines for `committed` source bytes plus the last tail.
    lines: Arc<Vec<Line<'static>>>,
    /// Source bytes whose lines are final.
    committed: usize,
    /// Lines of `lines` that come from committed source.
    stable_lines: usize,
    /// Code and table slots the committed blocks used.
    slots: Slots,
    /// The committed source ends in a block that draws its own blank rules.
    pad_after: bool,
    /// Rows the committed lines take at the key's width.
    committed_rows: u32,
    /// Rows of all of `lines` at the key's width, tail included.
    rows: u16,
    /// Visible byte length `lines` was built for.
    src_len: usize,
}

impl StreamingCache {
    fn invalidate(&mut self) {
        *self = Self::default();
    }

    /// Returns `true` when the cache was repopulated. The caller passes a
    /// renderer so the highlighter/table-width state persists across calls
    /// for a stable streamed view.
    ///
    /// `visible` may only have grown since the last call, by appending: the
    /// committed prefix is never read again. A caller that replaces the text
    /// calls [`Self::invalidate`] first.
    fn get_or_update(
        &mut self,
        renderer: &mut Renderer,
        visible: &str,
        paint: Paint,
        width: u16,
    ) -> bool {
        let key = CacheKey {
            width,
            theme_gen: theme::generation(),
        };
        let fresh = self.key != Some(key) || visible.len() < self.committed;
        if fresh {
            self.invalidate();
            self.key = Some(key);
        } else if self.src_len == visible.len() {
            return false;
        }

        let lines = Arc::make_mut(&mut self.lines);
        lines.truncate(self.stable_lines);

        let newly = maki_markdown::stable_prefix(&visible[self.committed..]);
        if newly > 0 {
            let committed_before = lines.len();
            let chunk = &visible[self.committed..self.committed + newly];
            let mut pad_after = self.pad_after;
            paint_chunk(
                renderer,
                lines,
                chunk,
                paint,
                width,
                &mut self.slots,
                &mut pad_after,
            );
            self.pad_after = pad_after;
            self.committed_rows = self
                .committed_rows
                .saturating_add(measure_rows(&lines[committed_before..], width));
            self.committed += newly;
            self.stable_lines = lines.len();
        }

        let tail = &visible[self.committed..];
        if !tail.is_empty() || lines.is_empty() {
            let mut slots = self.slots;
            let mut pad_after = self.pad_after;
            paint_chunk(
                renderer,
                lines,
                tail,
                paint,
                width,
                &mut slots,
                &mut pad_after,
            );
        }

        // Blank lines at the end are not content: the full render trims them,
        // and the next chunk must not come after a blank the tail left behind.
        // The one blank of an empty document's prefix line stays.
        let floor = self.stable_lines.max(1).min(lines.len());
        let mut end = lines.len();
        while end > floor && is_blank(&lines[end - 1]) {
            end -= 1;
        }
        lines.truncate(end);

        let tail_rows = measure_rows(&lines[self.stable_lines..], width);
        self.rows = self
            .committed_rows
            .saturating_add(tail_rows)
            .min(u32::from(u16::MAX)) as u16;
        self.src_len = visible.len();
        true
    }
}

/// Paints one piece of the document onto `lines`. `chunk` starts at a line
/// boundary, so a blank first line separates it from what came before, and a
/// block that draws its own blank rules gets one either way.
fn paint_chunk(
    renderer: &mut Renderer,
    lines: &mut Vec<Line<'static>>,
    chunk: &str,
    paint: Paint,
    width: u16,
    slots: &mut Slots,
    pad_after: &mut bool,
) {
    let text = maki_markdown::render::truncate_long_lines_at(chunk, STREAMING_MAX_LINE_BYTES);
    let rendered = renderer.render_at(text.as_ref(), width, *slots);
    let prefix = if lines.is_empty() { paint.prefix } else { "" };
    let painted = paint_semantic(&rendered.lines, prefix, paint.text, paint.label);
    // A code fence or a table opens with a blank rule of its own, so only a
    // piece that starts with anything else needs one put in front of it.
    let opens_blank = painted.first().is_some_and(is_blank);
    if !lines.is_empty()
        && !opens_blank
        && (chunk.starts_with('\n') || *pad_after || rendered.padded_start)
    {
        lines.push(Line::default());
    }
    lines.extend(painted);
    *pad_after = rendered.padded_end;
    *slots = rendered.slots;
}

/// Whether a painted line draws nothing, the way the renderer's blank lines
/// do.
fn is_blank(line: &Line<'_>) -> bool {
    line.spans.iter().all(|span| span.content.is_empty())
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

#[derive(Clone, Copy, PartialEq, Eq)]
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
    renderer: Renderer,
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
            renderer: Renderer::streaming(),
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
        self.renderer = Renderer::streaming();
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
        self.cache.get_or_update(
            &mut self.renderer,
            self.typewriter.visible(),
            self.paint,
            width,
        );
        self.cache.lines.as_slice()
    }

    /// The same lines, shared with the caller, and the rows they take at
    /// `width`. The cache counts the rows it paints, so a live segment drawn
    /// from them needs no walk of its own.
    pub fn render_shared(&mut self, width: u16) -> (Arc<Vec<Line<'static>>>, u16) {
        self.typewriter.tick();
        self.cache.get_or_update(
            &mut self.renderer,
            self.typewriter.visible(),
            self.paint,
            width,
        );
        (Arc::clone(&self.cache.lines), self.cache.rows)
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
        if self.tail.as_ref().is_none_or(|(cached, _)| *cached != key) {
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
        Paint { prefix, ..paint() }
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

    fn fresh_renderer() -> Renderer {
        Renderer::streaming()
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
        let mut renderer = fresh_renderer();
        theme::set(theme::load_by_name(THEME_A).expect(THEME_A));
        cache.get_or_update(&mut renderer, FIRST_MESSAGE, paint(), TEST_WIDTH);
        let before = cache.lines.clone();

        theme::set(theme::load_by_name(THEME_B).expect(THEME_B));
        let rerendered = cache.get_or_update(&mut renderer, FIRST_MESSAGE, paint(), TEST_WIDTH);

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
        let mut renderer = fresh_renderer();

        let step = 7;
        let mut end = step;
        while end <= full_text.len() {
            if !full_text.is_char_boundary(end) {
                end += 1;
                continue;
            }
            let shown = &full_text[..end];
            cache.get_or_update(&mut renderer, shown, style_of(prefix), width);
            assert_eq!(
                cache_lines_text(&cache),
                fresh_stream_lines(shown, prefix, width),
                "prefix mismatch at {shown:?}"
            );
            end += step;
        }

        cache.get_or_update(&mut renderer, full_text, style_of(prefix), width);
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

    fn fresh_stream_lines(text: &str, prefix: &str, width: u16) -> Vec<String> {
        let style = Style::default();
        let mut renderer = fresh_renderer();
        let rendered = renderer.render_at(text, width, Slots::default());
        paint_semantic(&rendered.lines, prefix, style, style)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn incremental_cache_correct_after_content_jump() {
        let width = 80;
        let mut cache = StreamingCache::default();
        let mut renderer = fresh_renderer();

        cache.get_or_update(&mut renderer, "partial text", paint(), width);

        let text = "block1\n```py\nx=1\n```\nblock2\n```js\ny=2\n```\ntail";
        cache.get_or_update(&mut renderer, text, paint(), width);

        let expected = full_render_lines(text, "", width);
        assert_eq!(cache_lines_text(&cache), expected);
    }

    #[test]
    fn invalidate_then_rerender_matches_full() {
        let width = 80;
        let mut cache = StreamingCache::default();
        let mut renderer = fresh_renderer();
        let text = "hello\n```rust\nfn x(){}\n```\nafter";
        cache.get_or_update(&mut renderer, text, paint(), width);
        cache.invalidate();
        cache.get_or_update(&mut renderer, text, paint(), width);
        assert_eq!(cache_lines_text(&cache), full_render_lines(text, "", width));
    }

    /// The cache commits what it rendered and never reads it back, so a
    /// caller that replaces the text instead of appending has to invalidate
    /// first: a same-length replacement must not come back as a cache hit.
    #[test]
    fn invalidated_cache_rerenders_equal_length_content() {
        let width = 80;
        let mut cache = StreamingCache::default();
        let mut renderer = fresh_renderer();

        let first = "**bold text**";
        let second = "*italic txt*!";
        assert_eq!(first.len(), second.len());

        cache.get_or_update(&mut renderer, first, paint(), width);
        let first_lines = cache_lines_text(&cache);
        assert_eq!(first_lines, full_render_lines(first, "", width));

        cache.invalidate();
        cache.get_or_update(&mut renderer, second, paint(), width);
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
        let mut renderer = fresh_renderer();
        let text = "```rust\nfn extremely_long_function_name_that_definitely_will_not_fit(arg_one: &str, arg_two: usize) {}\n```";

        cache.get_or_update(&mut renderer, text, paint(), 200);
        let wide = cache.lines.len();
        cache.get_or_update(&mut renderer, text, paint(), 30);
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
        let mut renderer = fresh_renderer();

        cache.get_or_update(&mut renderer, base, paint(), width);
        let mut prev_count = cache.lines.len();

        let chars: Vec<char> = suffix.chars().collect();
        for i in 1..=chars.len() {
            let partial: String = chars[..i].iter().collect();
            let text = format!("{base}{partial}");
            cache.get_or_update(&mut renderer, &text, paint(), width);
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
        let mut renderer = fresh_renderer();

        let base = "| A | B |\n| --- | --- |\n| 1 | 2 |";
        cache.get_or_update(&mut renderer, base, paint(), width);
        let base_lines = cache_lines_text(&cache);

        let partial = format!("{base}\n| 3 | in pro");
        cache.get_or_update(&mut renderer, &partial, paint(), width);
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
        cache.get_or_update(&mut renderer, &complete, paint(), width);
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
        let mut renderer = fresh_renderer();
        cache.get_or_update(&mut renderer, "hello", paint(), 80);
        let hit = cache.get_or_update(&mut renderer, "hello", paint(), 80);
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
        let mut renderer = fresh_renderer();
        let repopulated = cache.get_or_update(&mut renderer, "", paint(), 80);
        assert!(repopulated);
        assert!(
            !cache.lines.is_empty(),
            "empty content should still produce lines"
        );
    }
}
