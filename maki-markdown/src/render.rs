//! Width-aware markdown renderer. Theme-free: outputs semantic style
//! tokens that consumers (`maki-ui`, `maki-lua`) map to their own colours.
//!
//! Single source of truth for layout: tables, code bars, wrapping, blank
//! lines. Everyone consumes `Line` values from here.

use std::borrow::Cow;
use std::iter;
use std::mem;

use maki_highlight::{CodeHighlighter, SegmentColor, StyledSegment};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    Block, BlockKind, Emphasis, InlineSpan, LineBlock, SpanKind, block_prefix, parse, parse_inline,
};

pub const CODE_BAR: &str = "│ ";
pub const CODE_BAR_WRAP: &str = "│";
/// Lines longer than this get truncated with `...` to protect the parser
/// and terminal from runaway output.
pub const TOOL_OUTPUT_MAX_LINE_BYTES: usize = 1_500;
/// Live streams truncate lines at this many bytes so a runaway line cannot
/// stall a frame. Text that goes through [`StreamRenderer`] and is then kept
/// as a finished message is only identical to its full render under this
/// limit.
pub const STREAM_MAX_LINE_BYTES: usize = 5_000;
const HR_CHAR: char = '─';
const MIN_COL_WIDTH: usize = 5;
const LONG_LINE_SUFFIX: &str = "...";

/// Semantic style token. Emphasis (bold/italic/strike/underline) lives on
/// the `Span`, not here, so they compose independently.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StyleToken {
    Text,
    InlineCode,
    /// Syntax-highlighted token. Carries the resolved color + modifiers so the
    /// consumer doesn't need to know the language.
    Highlight {
        fg: SegmentColor,
        bold: bool,
        italic: bool,
        underline: bool,
    },
    CodeBar,
    Heading,
    ListMarker,
    TableBorder,
    HorizontalRule,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Span {
    pub text: String,
    pub style: StyleToken,
    pub emphasis: Emphasis,
}

impl Span {
    pub fn new(text: impl Into<String>, style: StyleToken) -> Self {
        Self {
            text: text.into(),
            style,
            emphasis: Emphasis::default(),
        }
    }

    pub fn with_emphasis(text: impl Into<String>, style: StyleToken, emphasis: Emphasis) -> Self {
        Self {
            text: text.into(),
            style,
            emphasis,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineKind {
    Paragraph,
    Heading,
    ListItem,
    Code,
    TableBorder,
    TableRow,
    HorizontalRule,
    Blank,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Line {
    pub kind: LineKind,
    pub spans: Vec<Span>,
}

impl Line {
    pub fn blank() -> Self {
        Self {
            kind: LineKind::Blank,
            spans: Vec::new(),
        }
    }

    pub fn width(&self) -> usize {
        self.spans.iter().map(|s| s.text.width()).sum()
    }

    pub fn is_blank(&self) -> bool {
        self.spans.is_empty() || self.spans.iter().all(|s| s.text.is_empty())
    }
}

pub fn render(text: &str, width: u16) -> Vec<Line> {
    Renderer::new().render(text, width)
}

/// Code blocks and tables a render has already used, so the pieces of a
/// document painted one after another carry the highlighter and table-width
/// caches on to the next piece.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Slots {
    code: usize,
    tables: usize,
}

/// One piece of a document, see [`Renderer::render_at`].
struct Rendered {
    lines: Vec<Line>,
    slots: Slots,
    /// The piece starts or ends with a block that draws its own blank lines
    /// around itself, a code fence or a table, so what sits next to the piece
    /// needs a blank line between them.
    padded_start: bool,
    padded_end: bool,
}

/// Reuses highlighter and table-width caches across calls so streaming
/// (successive prefixes of a growing message) doesn't re-highlight completed
/// code lines. Caches are flushed automatically when the syntax theme changes.
pub struct Renderer {
    highlighters: Vec<CodeHighlighter>,
    table_col_widths: Vec<Vec<usize>>,
    theme_gen: u64,
    wrap_paragraphs: bool,
    incremental: bool,
}

impl Default for Renderer {
    fn default() -> Self {
        Self {
            highlighters: Vec::new(),
            table_col_widths: Vec::new(),
            theme_gen: maki_highlight::theme_generation(),
            wrap_paragraphs: true,
            incremental: false,
        }
    }
}

impl Renderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Skip paragraph/heading/list wrapping (ratatui re-wraps those at
    /// paint time). Code blocks and tables still wrap.
    pub fn unwrapped() -> Self {
        Self {
            wrap_paragraphs: false,
            ..Self::default()
        }
    }

    /// For successive prefixes of one growing message: keeps per-block
    /// highlighter state so a new token costs one line, not one block.
    pub fn streaming() -> Self {
        Self {
            wrap_paragraphs: false,
            incremental: true,
            ..Self::default()
        }
    }

    /// [`Self::streaming`] that still wraps paragraphs, for callers that
    /// count the rows they get back.
    pub fn streaming_wrapped() -> Self {
        Self {
            incremental: true,
            ..Self::default()
        }
    }

    pub fn render(&mut self, text: &str, width: u16) -> Vec<Line> {
        let rendered = self.render_at(text, width, &Slots::default());
        self.highlighters.truncate(rendered.slots.code);
        self.table_col_widths.truncate(rendered.slots.tables);
        rendered.lines
    }

    /// [`Self::render`] for one piece of a document: the first code block and
    /// table in {text} are numbered from `slots`, so a caller painting a
    /// document in pieces reuses the state earlier pieces left behind instead
    /// of highlighting everything again. Hands back the slots the piece
    /// consumed.
    fn render_at(&mut self, text: &str, width: u16, slots: &Slots) -> Rendered {
        let theme_gen = maki_highlight::theme_generation();
        if theme_gen != self.theme_gen {
            self.highlighters.clear();
            self.theme_gen = theme_gen;
        }
        let text = text.trim_start_matches('\n');
        let blocks = parse(text);
        let padded_start = matches!(
            blocks.first(),
            Some(Block::Code { .. } | Block::Table { .. })
        );
        let padded_end = matches!(
            blocks.last(),
            Some(Block::Code { .. } | Block::Table { .. })
        );
        let mut lines: Vec<Line> = Vec::new();
        let mut state = RenderState {
            code_idx: slots.code,
            table_idx: slots.tables,
            highlighters: &mut self.highlighters,
            table_col_widths: &mut self.table_col_widths,
            incremental: self.incremental,
        };
        let ctx = RenderCtx {
            width,
            wrap_paragraphs: self.wrap_paragraphs,
        };

        for block in &blocks {
            render_block(block, &mut lines, &mut state, &ctx);
        }

        finalize_lines(&mut lines);
        Rendered {
            lines,
            slots: Slots {
                code: state.code_idx,
                tables: state.table_idx,
            },
            padded_start,
            padded_end,
        }
    }
}

/// A document rendered in pieces while its text arrives. Everything before
/// the end of what later appends cannot rewrite ([`crate::stable_prefix`]) is
/// rendered once and kept, and each piece is joined onto the last one here so
/// the blank-line rules live beside the blocks that draw them.
pub struct StreamRenderer {
    renderer: Renderer,
    /// Source bytes whose lines are final.
    committed: usize,
    /// Lines of `lines` rendered from committed source.
    stable_lines: usize,
    slots: Slots,
    /// The committed source ends in a block that draws its own blank rules.
    pad_after: bool,
    lines: Vec<Line>,
}

/// What one [`StreamRenderer::render`] left to paint: the lines that became
/// final since the last call, then the tail a later append can still rewrite.
pub struct Streamed<'a> {
    pub committed: &'a [Line],
    pub tail: &'a [Line],
}

impl Default for StreamRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamRenderer {
    pub fn new() -> Self {
        Self {
            renderer: Renderer::streaming(),
            committed: 0,
            stable_lines: 0,
            slots: Slots::default(),
            pad_after: false,
            lines: Vec::new(),
        }
    }

    /// Drops everything rendered, for a new text or a new width.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Renders {text}, which the caller may only have grown since the last
    /// call, and hands back the lines to paint. The committed lines were not
    /// painted for this text before; the tail is all of what a later append
    /// can still change.
    pub fn render(&mut self, text: &str, width: u16) -> Streamed<'_> {
        self.lines.truncate(self.stable_lines);
        let previously_stable = self.stable_lines;

        let newly = crate::stable_prefix(&text[self.committed..]);
        if newly > 0 {
            let chunk = &text[self.committed..self.committed + newly];
            render_piece(
                &mut self.renderer,
                &mut self.lines,
                chunk,
                width,
                &mut self.slots,
                &mut self.pad_after,
            );
            self.committed += newly;
            self.stable_lines = self.lines.len();
        }

        let tail = &text[self.committed..];
        if !tail.is_empty() || self.lines.is_empty() {
            // The tail can be rewritten by the next append, so the slots and
            // padding it uses stay where the committed source left them.
            let mut slots = self.slots.clone();
            let mut pad_after = self.pad_after;
            render_piece(
                &mut self.renderer,
                &mut self.lines,
                tail,
                width,
                &mut slots,
                &mut pad_after,
            );
        }

        // Blank lines at the end are not content: the full render trims them,
        // and the next piece must not come after a blank the tail left
        // behind. The one blank of an empty document's prefix line stays.
        let floor = self.stable_lines.max(1).min(self.lines.len());
        let mut end = self.lines.len();
        while end > floor && self.lines[end - 1].is_blank() {
            end -= 1;
        }
        self.lines.truncate(end);

        Streamed {
            committed: &self.lines[previously_stable..self.stable_lines],
            tail: &self.lines[self.stable_lines..],
        }
    }
}

/// Renders one piece of the document and joins it onto `lines`: a blank first
/// line, or a block that draws its own blank rules, separates it from what
/// came before.
fn render_piece(
    renderer: &mut Renderer,
    lines: &mut Vec<Line>,
    chunk: &str,
    width: u16,
    slots: &mut Slots,
    pad_after: &mut bool,
) {
    let text = truncate_long_lines_at(chunk, STREAM_MAX_LINE_BYTES);
    let rendered = renderer.render_at(text.as_ref(), width, slots);
    // A code fence or a table opens with a blank rule of its own, so only a
    // piece that starts with anything else needs one put in front of it.
    let opens_blank = rendered.lines.first().is_some_and(Line::is_blank);
    if !lines.is_empty()
        && !opens_blank
        && (chunk.starts_with('\n') || *pad_after || rendered.padded_start)
    {
        lines.push(Line::blank());
    }
    lines.extend(rendered.lines);
    *pad_after = rendered.padded_end;
    *slots = rendered.slots;
}

struct RenderCtx {
    width: u16,
    wrap_paragraphs: bool,
}

struct RenderState<'a> {
    code_idx: usize,
    table_idx: usize,
    highlighters: &'a mut Vec<CodeHighlighter>,
    table_col_widths: &'a mut Vec<Vec<usize>>,
    incremental: bool,
}

impl RenderState<'_> {
    /// A streaming block keeps growing, so it advances its own highlighter and
    /// pays only for the lines that just arrived. Everyone else renders text
    /// that is already finished, where the shared content cache turns a
    /// re-render at a new width into a lookup.
    fn code_segments(&mut self, lang: &str, code: &str) -> Vec<Vec<StyledSegment>> {
        if !self.incremental {
            return maki_highlight::highlight_block(lang, code).as_ref().clone();
        }
        // A theme swap clears the highlighters, so a piece numbered past the
        // start leaves empty slots for the blocks already painted from it.
        while self.highlighters.len() <= self.code_idx {
            self.highlighters.push(CodeHighlighter::new(lang));
        }
        self.highlighters[self.code_idx].update(code).to_vec()
    }
}

/// Streaming can split tokens differently than a oneshot render because the
/// highlighter sees partial input. Merging identical neighbours keeps the
/// span shape stable.
fn coalesce_adjacent_spans(spans: &mut Vec<Span>) {
    if spans.len() < 2 {
        return;
    }
    let mut write = 0;
    for read in 1..spans.len() {
        if spans[write].style == spans[read].style && spans[write].emphasis == spans[read].emphasis
        {
            let tail = mem::take(&mut spans[read].text);
            spans[write].text.push_str(&tail);
        } else {
            write += 1;
            if write != read {
                spans.swap(write, read);
            }
        }
    }
    spans.truncate(write + 1);
}

fn render_block(
    block: &Block,
    lines: &mut Vec<Line>,
    state: &mut RenderState<'_>,
    ctx: &RenderCtx,
) {
    match block {
        Block::Lines(line_blocks) => {
            for lb in line_blocks {
                render_line_block(lb, lines, ctx);
            }
        }
        Block::Code { lang, code } => {
            ensure_blank_line(lines);
            let segments = state.code_segments(lang, code);
            let start = lines.len();
            for segs in segments {
                let mut spans = vec![Span::new(CODE_BAR, StyleToken::CodeBar)];
                for seg in segs {
                    spans.push(Span::new(
                        seg.text,
                        StyleToken::Highlight {
                            fg: seg.fg,
                            bold: seg.bold,
                            italic: seg.italic,
                            underline: seg.underline,
                        },
                    ));
                }
                coalesce_adjacent_spans(&mut spans);
                lines.push(Line {
                    kind: LineKind::Code,
                    spans,
                });
            }
            wrap_code_lines(lines, start, ctx.width);
            ensure_blank_line(lines);
            state.code_idx += 1;
        }
        Block::Table { rows, header_end } => {
            ensure_blank_line(lines);
            if state.table_idx >= state.table_col_widths.len() {
                state
                    .table_col_widths
                    .resize_with(state.table_idx + 1, Vec::new);
            }
            let pw = &mut state.table_col_widths[state.table_idx];
            lines.extend(render_table(rows, *header_end, ctx.width, pw));
            ensure_blank_line(lines);
            state.table_idx += 1;
        }
    }
}

fn render_line_block(lb: &LineBlock, lines: &mut Vec<Line>, ctx: &RenderCtx) {
    if matches!(lb.kind, BlockKind::HorizontalRule) {
        lines.push(Line {
            kind: LineKind::HorizontalRule,
            spans: vec![Span::new(hr_text(ctx.width), StyleToken::HorizontalRule)],
        });
        return;
    }

    let marker = block_prefix(&lb.kind).map(|p| Span::new(p, StyleToken::ListMarker));

    let is_heading = matches!(lb.kind, BlockKind::Heading(_));
    let kind = match &lb.kind {
        BlockKind::Heading(_) => LineKind::Heading,
        BlockKind::UnorderedListItem { .. } | BlockKind::OrderedListItem { .. } => {
            LineKind::ListItem
        }
        _ => LineKind::Paragraph,
    };

    let mut content_spans: Vec<Span> = Vec::new();
    for InlineSpan {
        text,
        kind: sk,
        emphasis,
    } in parse_inline(&lb.inline)
    {
        // Code keeps its own token inside headings so consumers can layer
        // code colours on top. The Lua bridge collapses to one name per span.
        let style = if sk == SpanKind::Code {
            StyleToken::InlineCode
        } else if is_heading {
            StyleToken::Heading
        } else {
            StyleToken::Text
        };
        content_spans.push(Span::with_emphasis(text, style, emphasis));
    }

    let marker_width = marker.as_ref().map_or(0, |m| m.text.width());
    let width = ctx.width as usize;

    if width == 0 || !ctx.wrap_paragraphs {
        let mut spans = Vec::new();
        if let Some(m) = marker {
            spans.push(m);
        }
        spans.extend(content_spans);
        lines.push(Line { kind, spans });
        return;
    }

    // If the marker is wider than the line, it gets its own row.
    // Otherwise it shares row 1 and continuations indent to align.
    let (first_row_marker, cont_indent, content_width) = if marker_width >= width {
        if let Some(mut mk) = marker {
            mk.text = mk.text.trim_start_matches(' ').to_owned();
            lines.push(Line {
                kind: kind.clone(),
                spans: vec![mk],
            });
        }
        (None, None, width)
    } else {
        let indent = marker
            .as_ref()
            .map(|_| Span::new(" ".repeat(marker_width), StyleToken::ListMarker));
        (marker, indent, width - marker_width)
    };

    let wrapped = wrap_spans(content_spans, content_width);

    if wrapped.is_empty() {
        if let Some(m) = first_row_marker {
            lines.push(Line {
                kind,
                spans: vec![m],
            });
        }
        return;
    }

    let mut first_row_marker = first_row_marker;
    for (i, row) in wrapped.into_iter().enumerate() {
        let mut spans = Vec::new();
        if i == 0 {
            if let Some(m) = first_row_marker.take() {
                spans.push(m);
            }
        } else if let Some(ref ind) = cont_indent {
            spans.push(ind.clone());
        }
        spans.extend(row);
        lines.push(Line {
            kind: kind.clone(),
            spans,
        });
    }
}

fn finalize_lines(lines: &mut Vec<Line>) {
    let mut write = 0;
    let mut prev_blank = false;
    for read in 0..lines.len() {
        let blank = lines[read].is_blank();
        if blank && prev_blank {
            continue;
        }
        if write != read {
            lines.swap(write, read);
        }
        write += 1;
        prev_blank = blank;
    }
    lines.truncate(write);
    while lines.last().is_some_and(Line::is_blank) {
        lines.pop();
    }
}

fn ensure_blank_line(lines: &mut Vec<Line>) {
    if !lines.last().is_some_and(Line::is_blank) {
        lines.push(Line::blank());
    }
}

/// Clusters, not chars: `⚠` + U+FE0F is two columns together but 1 + 0 apart,
/// and callers charge back the width of the whole slice, so counting per char
/// underflows their budget.
fn fit_width(text: &str, max_width: usize) -> usize {
    let mut width = 0;
    for (i, cluster) in text.grapheme_indices(true) {
        let cw = cluster.width();
        if width + cw > max_width {
            return i;
        }
        width += cw;
    }
    text.len()
}

/// Callers use this to force progress when nothing fits. Taking a whole
/// cluster keeps a base character with its selector and combining marks.
fn first_grapheme_len(text: &str) -> usize {
    text.graphemes(true).next().map_or(1, str::len)
}

fn wrap_code_lines(lines: &mut Vec<Line>, start: usize, width: u16) {
    let width = width as usize;
    if width == 0 {
        return;
    }
    let tail = lines.split_off(start);
    for line in tail {
        if line.width() <= width {
            lines.push(line);
        } else {
            lines.extend(split_line_with_bar(line, width));
        }
    }
}

fn split_line_with_bar(line: Line, width: usize) -> Vec<Line> {
    if line.spans.is_empty() {
        return vec![line];
    }

    let bar_span = line.spans[0].clone();
    let content_spans = &line.spans[1..];
    let first_avail = width.saturating_sub(CODE_BAR.width());
    let cont_avail = width.saturating_sub(CODE_BAR_WRAP.width());

    let mut result: Vec<Line> = Vec::new();
    let mut current_spans: Vec<Span> = vec![bar_span];
    let mut remaining = first_avail;

    for span in content_spans {
        let mut text = span.text.as_str();
        let style = span.style.clone();
        let emphasis = span.emphasis;

        while !text.is_empty() {
            let fits = fit_width(text, remaining);
            if fits == 0 {
                if current_spans.len() > 1 {
                    result.push(Line {
                        kind: LineKind::Code,
                        spans: mem::take(&mut current_spans),
                    });
                    current_spans = vec![Span::new(CODE_BAR_WRAP, StyleToken::CodeBar)];
                    remaining = cont_avail;
                    continue;
                }
                let head = first_grapheme_len(text);
                current_spans.push(Span::with_emphasis(
                    text[..head].to_owned(),
                    style.clone(),
                    emphasis,
                ));
                text = &text[head..];
                result.push(Line {
                    kind: LineKind::Code,
                    spans: mem::take(&mut current_spans),
                });
                current_spans = vec![Span::new(CODE_BAR_WRAP, StyleToken::CodeBar)];
                remaining = cont_avail;
                continue;
            }
            current_spans.push(Span::with_emphasis(
                text[..fits].to_owned(),
                style.clone(),
                emphasis,
            ));
            remaining -= text[..fits].width();
            text = &text[fits..];
            if !text.is_empty() {
                result.push(Line {
                    kind: LineKind::Code,
                    spans: mem::take(&mut current_spans),
                });
                current_spans = vec![Span::new(CODE_BAR_WRAP, StyleToken::CodeBar)];
                remaining = cont_avail;
            }
        }
    }

    if current_spans.len() > 1 || result.is_empty() {
        result.push(Line {
            kind: LineKind::Code,
            spans: current_spans,
        });
    }

    result
}

fn cell_display_width(cell: &str) -> usize {
    parse_inline(cell).iter().map(|s| s.text.width()).sum()
}

fn constrain_col_widths(col_widths: &mut [usize], available: usize) {
    let total: usize = col_widths.iter().sum();
    if total <= available {
        return;
    }
    for w in col_widths.iter_mut() {
        *w = (*w * available / total).max(MIN_COL_WIDTH).min(*w);
    }
    let mut excess = col_widths.iter().sum::<usize>().saturating_sub(available);
    while excess > 0 {
        let max_w = col_widths.iter().copied().max().unwrap_or(0);
        if max_w <= MIN_COL_WIDTH {
            break;
        }
        for w in col_widths.iter_mut() {
            if excess == 0 {
                break;
            }
            if *w == max_w && *w > MIN_COL_WIDTH {
                *w -= 1;
                excess -= 1;
            }
        }
    }
}

/// Soft-break on spaces, hard-break on cluster boundaries for long runs.
fn wrap_spans(spans: Vec<Span>, max_width: usize) -> Vec<Vec<Span>> {
    if max_width == 0 {
        return vec![spans];
    }
    let mut result: Vec<Vec<Span>> = Vec::new();
    let mut current: Vec<Span> = Vec::new();
    let mut remaining = max_width;

    for span in spans {
        let mut text = span.text.as_str();
        let style = span.style.clone();
        let emphasis = span.emphasis;

        while !text.is_empty() {
            let fits = fit_width(text, remaining);
            let word_end = if fits == text.len() || text.as_bytes()[fits] == b' ' {
                Some(fits)
            } else {
                text[..fits].rfind(' ').filter(|&sp| sp > 0)
            };
            // The row already holds earlier spans, so a word here that does
            // not fit whole (inline code, say) moves down instead of being cut.
            if fits == 0 || (word_end.is_none() && !current.is_empty()) {
                if current.is_empty() {
                    let head = first_grapheme_len(text);
                    current.push(Span::with_emphasis(
                        text[..head].to_owned(),
                        style.clone(),
                        emphasis,
                    ));
                    text = &text[head..];
                }
                result.push(mem::take(&mut current));
                remaining = max_width;
                text = text.strip_prefix(' ').unwrap_or(text);
                continue;
            }
            let take = word_end.unwrap_or(fits);
            let skip = take + usize::from(text[take..].starts_with(' '));
            current.push(Span::with_emphasis(
                text[..take].to_owned(),
                style.clone(),
                emphasis,
            ));
            remaining -= text[..take].width();
            text = &text[skip..];
            if take < fits && !text.is_empty() {
                result.push(mem::take(&mut current));
                remaining = max_width;
            }
        }
    }
    if !current.is_empty() || result.is_empty() {
        result.push(current);
    }
    result
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.text.width()).sum()
}

fn cell_spans(cell: &str, header: bool) -> Vec<Span> {
    parse_inline(cell)
        .into_iter()
        .map(
            |InlineSpan {
                 text,
                 kind,
                 emphasis,
             }| {
                let mut emphasis = emphasis;
                if header {
                    emphasis.bold = true;
                }
                let style = if kind == SpanKind::Code {
                    StyleToken::InlineCode
                } else {
                    StyleToken::Text
                };
                Span::with_emphasis(text, style, emphasis)
            },
        )
        .collect()
}

fn render_table(
    rows: &[Vec<String>],
    header_end: usize,
    width: u16,
    persistent_widths: &mut Vec<usize>,
) -> Vec<Line> {
    let col_count = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if col_count == 0 {
        return Vec::new();
    }

    let overhead = col_count * 3 + 1;
    let min_box_width = overhead + col_count * MIN_COL_WIDTH;
    if (width as usize) < min_box_width {
        return render_table_compact(rows, header_end, width);
    }

    let mut col_widths = vec![0usize; col_count];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            col_widths[c] = col_widths[c].max(cell_display_width(cell));
        }
    }

    let available = (width as usize) - overhead;

    persistent_widths.resize(persistent_widths.len().max(col_count), 0);
    for (i, w) in col_widths.iter_mut().enumerate() {
        persistent_widths[i] = persistent_widths[i].max(*w);
        *w = persistent_widths[i];
    }

    constrain_col_widths(&mut col_widths, available);

    let mut lines = Vec::new();

    let border = |left: &str, mid: &str, right: &str, fill: &str| -> Line {
        let mut spans = vec![Span::new(left, StyleToken::TableBorder)];
        for (i, &w) in col_widths.iter().enumerate() {
            spans.push(Span::new(fill.repeat(w + 2), StyleToken::TableBorder));
            if i < col_count - 1 {
                spans.push(Span::new(mid, StyleToken::TableBorder));
            }
        }
        spans.push(Span::new(right, StyleToken::TableBorder));
        Line {
            kind: LineKind::TableBorder,
            spans,
        }
    };

    lines.push(border("╭", "┬", "╮", "─"));

    for (ri, row) in rows.iter().enumerate() {
        let header = ri < header_end;

        let wrapped_cells: Vec<Vec<Vec<Span>>> = (0..col_count)
            .map(|c| {
                let cell = row.get(c).map(String::as_str).unwrap_or("");
                wrap_spans(cell_spans(cell, header), col_widths[c])
            })
            .collect();

        let row_height = wrapped_cells.iter().map(|c| c.len()).max().unwrap_or(1);
        let row_emphasis = if header {
            Emphasis::BOLD
        } else {
            Emphasis::default()
        };

        for line_idx in 0..row_height {
            let mut spans = vec![Span::new("│ ", StyleToken::TableBorder)];
            for (c, &w) in col_widths.iter().enumerate() {
                let sub_line = wrapped_cells[c].get(line_idx);
                let content_width = sub_line.map_or(0, |sl| spans_width(sl));

                let pad = w.saturating_sub(content_width);

                if let Some(sl) = sub_line {
                    spans.extend(sl.iter().cloned());
                }
                spans.push(Span::with_emphasis(
                    " ".repeat(pad + 1),
                    StyleToken::Text,
                    row_emphasis,
                ));
                if c < col_count - 1 {
                    spans.push(Span::new("│ ", StyleToken::TableBorder));
                } else {
                    spans.push(Span::new("│", StyleToken::TableBorder));
                }
            }
            lines.push(Line {
                kind: LineKind::TableRow,
                spans,
            });
        }

        if ri + 1 < rows.len() {
            lines.push(border("├", "┼", "┤", "─"));
        }
    }

    lines.push(border("╰", "┴", "╯", "─"));

    lines
}

pub fn hr_text(width: u16) -> String {
    iter::repeat_n(HR_CHAR, width as usize).collect()
}

pub fn truncate_long_lines(text: &str) -> Cow<'_, str> {
    truncate_long_lines_at(text, TOOL_OUTPUT_MAX_LINE_BYTES)
}

pub fn truncate_long_lines_at(text: &str, max_bytes: usize) -> Cow<'_, str> {
    if !text.lines().any(|l| l.len() > max_bytes) {
        return Cow::Borrowed(text);
    }
    let mut result = String::with_capacity(text.len());
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            result.push('\n');
        }
        if line.len() > max_bytes {
            let mut boundary = max_bytes;
            while !line.is_char_boundary(boundary) {
                boundary -= 1;
            }
            result.push_str(&line[..boundary]);
            result.push_str(LONG_LINE_SUFFIX);
        } else {
            result.push_str(line);
        }
    }
    if text.ends_with('\n') {
        result.push('\n');
    }
    Cow::Owned(result)
}

/// Fallback when the terminal is too narrow for box-drawing borders.
fn render_table_compact(rows: &[Vec<String>], header_end: usize, width: u16) -> Vec<Line> {
    const CELL_SEP: &str = " | ";
    let mut lines = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let header = ri < header_end;
        let mut spans: Vec<Span> = Vec::new();
        for (c, cell) in row.iter().enumerate() {
            if c > 0 {
                spans.push(Span::new(CELL_SEP, StyleToken::TableBorder));
            }
            spans.extend(cell_spans(cell, header));
        }
        for row_spans in wrap_spans(spans, width as usize) {
            lines.push(Line {
                kind: LineKind::TableRow,
                spans: row_spans,
            });
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    use super::*;
    use syntect::highlighting::{Theme, ThemeSet};
    use test_case::test_case;

    const TEST_WIDTH: u16 = 80;
    const NARROW_WIDTH: u16 = 24;
    const COLORED_THEME: &str = "base16-ocean.dark";

    const WARNING_CLUSTER: &str = "\u{26a0}\u{fe0f}";
    const WARNING_CELL: &str = "\u{26a0}\u{fe0f} partly";
    /// Narrower than this and a two column table drops the box layout.
    const TABLE_MIN_WIDTH: u16 = 17;
    const TABLE_MAX_WIDTH: u16 = 48;

    const RAGGED_TABLE: &str = "every table line must be exactly as wide as the widest one";
    const OVER_BUDGET: &str = "nothing may exceed the width it was wrapped to";
    const CLUSTER_SPLIT: &str = "wrapping must not split a grapheme cluster";

    /// The code bodies wrap at [`NARROW_WIDTH`], so the reuse tests below can
    /// interleave widths and mean it.
    const SAME_BODY_AS_RUST: &str = "```rust\nfn x() { let y = 1; let z = y + 2; }\n```";
    const SAME_BODY_AS_PYTHON: &str = "```python\nfn x() { let y = 1; let z = y + 2; }\n```";
    const LONG_RUST_BLOCK: &str =
        "```rust\nfn a() { let a = 1; let b = 2; }\nfn b() {}\nlet c = 3;\n```";
    const SHORT_RUST_BLOCK: &str = "```rust\nlet c = 3;\n```";
    const STREAMED_CODE: &str = "```rust\nfn main() {\n    let x = 1;\n}\n```";

    const AGREEMENT_CORPUS: &[&str] = &[
        "hello world\n# heading\n\npara",
        "| H1 | H2 |\n| --- | --- |\n| a | b |\n| c | d |",
        "## title with `code`\n\n- one\n- two\n- three\n\n```py\nx=1\ny=2\n```\nend",
        "```notalang\nplain body\nsecond line\n```",
        "```\n```",
        "```rust\nlet a = 1;\n\nlet b = 2;   \n```",
        "- item\n\n  ```rust\n  fn nested() {}\n  ```\n\n- next",
        "text\n\n```python\ndef f():\n    return 1\n```\n\ntail",
        "```rust\nfn a() {}\nlet x = 1;\n```\n\n```python\nx = 1\n```",
    ];

    /// The syntax theme is a process global. Nextest gives every test its own
    /// process, `cargo test` does not, so a test holds this for as long as it
    /// cares about the palette and no sibling's swap lands mid output.
    fn exclusive_theme() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    const STALE_REUSE: &str = "a reused renderer must render like a fresh one";
    const INDISTINGUISHABLE: &str =
        "the two renders must differ, otherwise the assertion below cannot fail";

    fn lines_text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect())
            .collect()
    }

    fn joined(rows: &[Vec<Span>]) -> String {
        rows.iter().flatten().map(|s| s.text.as_str()).collect()
    }

    fn find_span<'a>(lines: &'a [Line], text: &str) -> Option<&'a Span> {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.text.trim() == text)
    }

    #[test]
    fn render_empty_input_yields_no_lines() {
        assert!(render("", TEST_WIDTH).is_empty());
    }

    #[test]
    fn render_bold_emits_text_with_bold_emphasis() {
        let lines = render("**bold**", TEST_WIDTH);
        let span = find_span(&lines, "bold").expect("bold span");
        assert_eq!(span.style, StyleToken::Text);
        assert_eq!(span.emphasis, Emphasis::BOLD);
    }

    #[test]
    fn render_inline_code_emits_inline_code_token() {
        let lines = render("a `b` c", TEST_WIDTH);
        let code = find_span(&lines, "b").expect("code span");
        assert_eq!(code.style, StyleToken::InlineCode);
    }

    #[test_case(1; "h1")]
    #[test_case(3; "h3")]
    #[test_case(6; "h6")]
    fn render_heading_emits_heading_kind_and_token(level: u8) {
        let input = format!("{} hello", "#".repeat(level as usize));
        let lines = render(&input, TEST_WIDTH);
        assert_eq!(lines[0].kind, LineKind::Heading);
        let hello = lines[0]
            .spans
            .iter()
            .find(|s| s.text == "hello")
            .expect("hello span");
        assert_eq!(hello.style, StyleToken::Heading);
    }

    #[test]
    fn render_heading_preserves_inline_styles() {
        let lines = render("## **bold** and `code`", TEST_WIDTH);
        assert_eq!(
            find_span(&lines, "code").unwrap().style,
            StyleToken::InlineCode
        );
        assert_eq!(
            find_span(&lines, "bold").unwrap().style,
            StyleToken::Heading
        );
    }

    #[test]
    fn render_horizontal_rule_emits_hr_token() {
        let lines = render("---", TEST_WIDTH);
        assert_eq!(lines[0].kind, LineKind::HorizontalRule);
        assert_eq!(lines[0].spans[0].style, StyleToken::HorizontalRule);
    }

    #[test]
    fn render_unordered_list_marker_then_content() {
        let lines = render("- item", TEST_WIDTH);
        assert_eq!(lines[0].kind, LineKind::ListItem);
        assert_eq!(lines[0].spans[0].text, "• ");
        assert_eq!(lines[0].spans[0].style, StyleToken::ListMarker);
        assert_eq!(lines[0].spans[1].text, "item");
    }

    #[test]
    fn render_code_block_emits_code_bar_then_highlight_tokens() {
        let lines = render("```rust\nfn x() {}\n```", TEST_WIDTH);
        let code_lines: Vec<_> = lines.iter().filter(|l| l.kind == LineKind::Code).collect();
        assert!(!code_lines.is_empty());
        assert_eq!(code_lines[0].spans[0].style, StyleToken::CodeBar);
        assert!(
            code_lines[0]
                .spans
                .iter()
                .skip(1)
                .all(|s| matches!(s.style, StyleToken::Highlight { .. })),
            "code line content spans must be highlight tokens"
        );
    }

    #[test]
    fn render_code_block_wraps_long_lines_with_continuation_bar() {
        let code = "a".repeat(40);
        let input = format!("```\n{code}\n```");
        let lines = render(&input, 15);
        let code_lines: Vec<_> = lines.iter().filter(|l| l.kind == LineKind::Code).collect();
        assert!(code_lines.len() > 1, "long code line should wrap");
        for line in &code_lines {
            assert!(line.width() <= 15);
            assert_eq!(line.spans[0].style, StyleToken::CodeBar);
        }
        let bar_text: Vec<_> = code_lines
            .iter()
            .map(|l| l.spans[0].text.as_str())
            .collect();
        assert_eq!(bar_text[0], CODE_BAR);
        assert_eq!(bar_text[1], CODE_BAR_WRAP);
    }

    #[test]
    fn render_code_block_narrow_width_does_not_loop() {
        let input = "```\n\u{4e16}\u{754c}\n```";
        for w in 1..=3 {
            let lines = render(input, w);
            let code_lines: Vec<_> = lines.iter().filter(|l| l.kind == LineKind::Code).collect();
            assert!(
                !code_lines.is_empty(),
                "width={w} should produce code lines"
            );
        }
    }

    #[test]
    fn render_table_emits_borders_and_rows() {
        let lines = render("| H |\n| --- |\n| d |", TEST_WIDTH);
        assert!(
            lines
                .iter()
                .filter(|l| l.kind == LineKind::TableBorder)
                .count()
                >= 2
        );
        assert!(lines.iter().any(|l| l.kind == LineKind::TableRow));
    }

    #[test]
    fn render_table_wraps_overflowing_cells_within_width() {
        let long = "x".repeat(60);
        let input = format!("| Col1 | Col2 |\n| --- | --- |\n| short | {long} |");
        let width: u16 = 40;
        let lines = render(&input, width);
        assert!(
            lines.iter().all(|l| l.width() <= width as usize),
            "line overflow"
        );
        let x_count: usize = lines_text(&lines).join("").matches('x').count();
        assert_eq!(x_count, 60, "wrap must preserve content");
    }

    #[test]
    fn render_never_emits_consecutive_blanks() {
        let lines = render("before\n```\ncode\n```\nafter", TEST_WIDTH);
        let consecutive = lines.windows(2).any(|w| w[0].is_blank() && w[1].is_blank());
        assert!(!consecutive, "should never have two consecutive blanks");
    }

    #[test]
    fn renderer_caches_table_column_widths_across_calls() {
        let mut r = Renderer::new();
        r.render("| A | B |\n| --- | --- |\n| hi | there |", 120);
        let widths_before = r.table_col_widths[0].clone();
        r.render(
            "| A | B |\n| --- | --- |\n| hi | there |\n| longer | x |",
            120,
        );
        for (i, (&old, &new)) in widths_before.iter().zip(&r.table_col_widths[0]).enumerate() {
            assert!(new >= old, "table width shrank at col {i}: {old} -> {new}");
        }
    }

    #[test]
    fn render_width_zero_does_not_panic() {
        let _ = render("```\nhello\n```", 0);
    }

    #[test]
    fn render_table_header_row_cells_are_bold() {
        let lines = render("| Header |\n| --- |\n| Data |", TEST_WIDTH);
        let header = find_span(&lines, "Header").expect("header span");
        assert!(header.emphasis.bold, "header cells must be bold");
    }

    #[test]
    fn truncate_long_lines_behavior() {
        let max = TOOL_OUTPUT_MAX_LINE_BYTES;

        assert_eq!(&*truncate_long_lines("short\nlines\n"), "short\nlines\n");
        assert_eq!(&*truncate_long_lines(&"a".repeat(max)), "a".repeat(max));
        assert_eq!(
            &*truncate_long_lines(&"a".repeat(max + 1)),
            format!("{}{LONG_LINE_SUFFIX}", "a".repeat(max))
        );

        let mut multibyte = "a".repeat(max - 1);
        multibyte.push('\u{00e9}');
        let result = truncate_long_lines(&multibyte);
        assert!(result.ends_with(LONG_LINE_SUFFIX));
        assert!(!result.contains('\u{00e9}'));

        let with_nl = format!("{}\n", "z".repeat(max + 10));
        assert!(truncate_long_lines(&with_nl).ends_with('\n'));
        let without_nl = "z".repeat(max + 10);
        assert!(!truncate_long_lines(&without_nl).ends_with('\n'));
    }

    #[test]
    fn finalize_lines_collapses_consecutive_blanks() {
        let para = |t| Line {
            kind: LineKind::Paragraph,
            spans: vec![Span::new(t, StyleToken::Text)],
        };
        let mut lines = vec![
            para("a"),
            Line::blank(),
            Line::blank(),
            Line::blank(),
            para("b"),
            Line::blank(),
            para("c"),
            Line::blank(),
            Line::blank(),
        ];
        finalize_lines(&mut lines);
        assert!(!lines.last().is_some_and(Line::is_blank));
        assert!(!lines.windows(2).any(|w| w[0].is_blank() && w[1].is_blank()));
        assert_eq!(lines_text(&lines), vec!["a", "", "b", "", "c"]);
    }

    #[test]
    fn unwrapped_mode_skips_paragraph_wrap_but_wraps_code() {
        let long_para = "word ".repeat(50);
        let mut r = Renderer::unwrapped();
        let para_lines = r.render(long_para.trim(), 30);
        assert_eq!(
            para_lines
                .iter()
                .filter(|l| l.kind == LineKind::Paragraph)
                .count(),
            1
        );

        let long_code = "a".repeat(60);
        let input = format!("```\n{long_code}\n```");
        let code_lines = r.render(&input, 20);
        assert!(
            code_lines
                .iter()
                .filter(|l| l.kind == LineKind::Code)
                .count()
                > 1
        );
    }

    #[test]
    fn table_compact_fallback_at_small_width() {
        let lines = render("| aa | bb |\n| --- | --- |\n| cc | dd |", 10);
        assert!(
            !lines.iter().any(|l| l.kind == LineKind::TableBorder),
            "compact: no borders"
        );
        assert!(
            lines.iter().any(|l| l.kind == LineKind::TableRow),
            "compact: has rows"
        );
    }

    /// The default theme paints every scope the same color, and
    /// `coalesce_adjacent_spans` then merges a whole line into one span, so a
    /// language mixup would render byte-identical and the reuse assertions
    /// below could not see it.
    fn use_colored_theme() {
        maki_highlight::set_theme(ThemeSet::load_defaults().themes[COLORED_THEME].clone());
    }

    /// A `Renderer` that is not `streaming()` is reused across every message and
    /// every width in the transcript. Its `highlighters` are keyed by block
    /// position, so that path would reuse block 0's highlighter under a new
    /// language and, through `CodeHighlighter::update`, replay the previous
    /// longer spans for a shorter body. The empty `highlighters` pins that only
    /// the content cache is in play, and that cache ignores width, so revisiting
    /// a width must not hand back the wrapping of the one in between.
    #[test_case(SAME_BODY_AS_RUST, SAME_BODY_AS_PYTHON; "language_changes_at_the_same_block_index")]
    #[test_case(LONG_RUST_BLOCK, SHORT_RUST_BLOCK; "code_body_shrinks_at_the_same_block_index")]
    fn a_reused_renderer_renders_each_text_like_a_fresh_one(first: &str, second: &str) {
        let _theme = exclusive_theme();
        use_colored_theme();
        let fresh = |text: &str, width| Renderer::unwrapped().render(text, width);
        assert_ne!(
            fresh(first, TEST_WIDTH),
            fresh(second, TEST_WIDTH),
            "{INDISTINGUISHABLE}"
        );
        assert!(
            fresh(first, NARROW_WIDTH).len() > fresh(first, TEST_WIDTH).len(),
            "the code must actually wrap at the narrow width"
        );

        let mut reused = Renderer::unwrapped();
        for (text, width) in [
            (first, TEST_WIDTH),
            (second, NARROW_WIDTH),
            (first, NARROW_WIDTH),
            (second, TEST_WIDTH),
            (first, TEST_WIDTH),
        ] {
            assert_eq!(
                reused.render(text, width),
                fresh(text, width),
                "{STALE_REUSE}: text={text:?} width={width}"
            );
        }
        assert!(
            reused.highlighters.is_empty(),
            "the non-incremental path must use the content cache, not position-keyed highlighters"
        );
    }

    /// A message goes through the streaming renderer while it arrives and
    /// through the cached path forever after, so any disagreement shows up as a
    /// flicker the moment it goes static. Nothing streams through a wrapping
    /// renderer, so this is the only convergence that has to hold.
    #[test]
    fn streamed_prefixes_end_where_the_cached_path_starts() {
        const WIDTHS: &[u16] = &[20, 40, TEST_WIDTH];
        let _theme = exclusive_theme();
        use_colored_theme();
        let wrapping_block = format!("```rust\nlet x = [{}];\n```", "\"aa\", ".repeat(40));
        let corpus = AGREEMENT_CORPUS
            .iter()
            .copied()
            .chain(iter::once(wrapping_block.as_str()));

        for text in corpus {
            for &width in WIDTHS {
                let mut streamer = Renderer::streaming();
                for end in 1..text.len() {
                    if text.is_char_boundary(end) {
                        let _ = streamer.render(&text[..end], width);
                    }
                }
                assert_eq!(
                    streamer.render(text, width),
                    Renderer::unwrapped().render(text, width),
                    "{STALE_REUSE}: text={text:?} width={width}"
                );
            }
        }
    }

    /// A theme change lands while a message is still arriving. Adopting the new
    /// generation is not enough: the highlighter still holds `completed_lines`
    /// of segments in the old palette, and unless the flush really drops them
    /// the user watches two-colored code until the message ends.
    #[test]
    fn a_mid_stream_theme_change_repaints_already_streamed_lines() {
        let _theme = exclusive_theme();
        maki_highlight::set_theme(Theme::default());
        let under_old_theme = Renderer::streaming().render(STREAMED_CODE, TEST_WIDTH);

        let mut streamer = Renderer::streaming();
        let switch_at = STREAMED_CODE.len() / 2;
        for end in 1..STREAMED_CODE.len() {
            if !STREAMED_CODE.is_char_boundary(end) {
                continue;
            }
            if end == switch_at {
                use_colored_theme();
            }
            let _ = streamer.render(&STREAMED_CODE[..end], TEST_WIDTH);
        }

        let under_new_theme = Renderer::streaming().render(STREAMED_CODE, TEST_WIDTH);
        assert_ne!(under_old_theme, under_new_theme, "{INDISTINGUISHABLE}");
        assert_eq!(
            streamer.render(STREAMED_CODE, TEST_WIDTH),
            under_new_theme,
            "already streamed lines must be repainted with the current theme"
        );
    }

    #[test]
    fn multiple_code_blocks_get_separate_highlighters() {
        let mut r = Renderer::streaming();
        r.render(
            "```rust\nfn a() {}\n```\n\n```python\nx = 1\n```",
            TEST_WIDTH,
        );
        assert_eq!(r.highlighters.len(), 2);
        r.render("```rust\nfn a() {}\n```", TEST_WIDTH);
        assert_eq!(r.highlighters.len(), 1);
    }

    #[test]
    fn paragraph_wrapping_preserves_all_content() {
        const INPUT: &str = "The **quick** brown _fox_ jumps over the `lazy` dog repeatedly";
        let lines = render(INPUT, 20);
        let rendered = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");
        let expected = INPUT.replace("**", "").replace(['_', '`'], "");
        assert_eq!(
            rendered.split_whitespace().collect::<Vec<_>>(),
            expected.split_whitespace().collect::<Vec<_>>(),
            "wrapped output must preserve all visible text"
        );
    }

    #[test]
    fn coalesce_merges_same_style_splits_different() {
        let mut spans = vec![
            Span::new("aa", StyleToken::Text),
            Span::new("bb", StyleToken::Text),
            Span::new("cc", StyleToken::InlineCode),
            Span::new("dd", StyleToken::InlineCode),
            Span::new("plain", StyleToken::Text),
            Span::with_emphasis("bold", StyleToken::Text, Emphasis::BOLD),
        ];
        coalesce_adjacent_spans(&mut spans);
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[0].text, "aabb");
        assert_eq!(spans[1].text, "ccdd");
        assert_eq!(spans[2].text, "plain");
        assert_eq!(spans[3].text, "bold");
    }

    #[test_case(10 ; "narrow")]
    #[test_case(40 ; "medium")]
    #[test_case(120 ; "wide")]
    fn table_with_empty_cell_does_not_panic(width: u16) {
        let lines = render("| a | | c |\n| --- | --- | --- |\n| d | | f |", width);
        assert!(
            lines
                .iter()
                .filter(|l| l.kind == LineKind::TableRow)
                .count()
                >= 2
        );
    }

    #[test]
    fn ordered_list_emits_correct_marker() {
        let lines = render("1. first", TEST_WIDTH);
        assert_eq!(lines[0].kind, LineKind::ListItem);
        assert_eq!(lines[0].spans[0].style, StyleToken::ListMarker);
        assert!(find_span(&lines, "first").is_some());
    }

    #[test]
    fn wrap_spans_hard_breaks_unbreakable_run() {
        let long_word = "x".repeat(30);
        let wrapped = wrap_spans(vec![Span::new(long_word.clone(), StyleToken::Text)], 10);
        assert!(wrapped.len() >= 3);
        assert_eq!(joined(&wrapped), long_word);
        assert!(wrapped.iter().all(|row| spans_width(row) <= 10));
    }

    #[test_case(&["call ", "collapsed"], 12 => vec!["call", "collapsed"] ; "span_starting_after_a_space")]
    #[test_case(&["call", " collapsed"], 12 => vec!["call", "collapsed"] ; "span_starting_with_a_space")]
    #[test_case(&["abcd efgh"], 4 => vec!["abcd", "efgh"] ; "space_right_after_the_fit")]
    fn wrap_spans_keeps_words_whole(spans: &[&str], width: usize) -> Vec<String> {
        let spans = spans
            .iter()
            .map(|text| Span::new(*text, StyleToken::Text))
            .collect();
        wrap_spans(spans, width)
            .iter()
            .map(|row| {
                let text: String = row.iter().map(|s| s.text.as_str()).collect();
                text.trim().to_owned()
            })
            .collect()
    }

    #[test_case(WARNING_CELL ; "emoji_presentation_sequence")]
    #[test_case("\u{2714}\u{fe0f} yes" ; "text_default_symbol_with_selector")]
    #[test_case("\u{1f1fa}\u{1f1f8} flag" ; "regional_indicator_pair")]
    #[test_case("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f466} family" ; "zwj_sequence")]
    #[test_case("\u{65e5}\u{672c}\u{8a9e}\u{30c6}\u{30ad}\u{30b9}\u{30c8}" ; "cjk")]
    #[test_case("cafe\u{301} cre\u{301}me" ; "combining_marks")]
    #[test_case("plain ascii cell" ; "ascii")]
    fn table_lines_all_share_one_width(cell: &str) {
        let text = format!("| Col1 | Col2 |\n| --- | --- |\n| x {cell} tail | plain |");
        for width in TABLE_MIN_WIDTH..=TABLE_MAX_WIDTH {
            let widths: Vec<usize> = render(&text, width)
                .iter()
                .filter(|l| matches!(l.kind, LineKind::TableBorder | LineKind::TableRow))
                .map(Line::width)
                .collect();
            let max = widths.iter().copied().max().unwrap_or(0);
            assert!(
                widths.iter().all(|w| *w == max),
                "{RAGGED_TABLE} (cell={cell:?}, width={width}): {widths:?}"
            );
            assert!(
                max <= width as usize,
                "{OVER_BUDGET} (cell={cell:?}, width={width}): {max}"
            );
        }
    }

    #[test_case(WARNING_CLUSTER, 1, 0 ; "sequence_does_not_fit_in_one_column")]
    #[test_case(WARNING_CLUSTER, 2, WARNING_CLUSTER.len() ; "sequence_fits_in_two_columns")]
    #[test_case("a\u{26a0}\u{fe0f}", 2, 1 ; "stops_before_sequence")]
    #[test_case("\u{2705}", 1, 0 ; "wide_emoji_needs_two")]
    #[test_case("abc", 2, 2 ; "ascii_counts_columns")]
    fn fit_width_measures_grapheme_clusters(text: &str, max_width: usize, expected: usize) {
        assert_eq!(fit_width(text, max_width), expected);
    }

    #[test_case(WARNING_CLUSTER ; "emoji_presentation_sequence")]
    #[test_case("cafe\u{301}" ; "combining_marks")]
    #[test_case("\u{1f1fa}\u{1f1f8}" ; "regional_indicator_pair")]
    fn wrap_spans_never_splits_a_cluster(cluster: &str) {
        let text = format!("word {cluster} word");
        for max_width in cluster.width()..=text.width() + 1 {
            let rows = wrap_spans(vec![Span::new(text.clone(), StyleToken::Text)], max_width);
            assert!(
                rows.iter().all(|row| spans_width(row) <= max_width),
                "{OVER_BUDGET} (max_width={max_width})"
            );
            let reassembled = joined(&rows);
            assert!(
                reassembled.contains(cluster),
                "{CLUSTER_SPLIT} (max_width={max_width}): {reassembled:?}"
            );
        }
    }

    #[test]
    fn code_block_wrapping_fits_emoji_clusters() {
        let text = format!("```rust\nlet warn = \"{WARNING_CELL}\"; let tail = 1;\n```");
        for width in 4..=NARROW_WIDTH {
            let lines = render(&text, width);
            assert!(
                lines.iter().all(|l| l.width() <= width as usize),
                "{OVER_BUDGET} (code block, width={width})"
            );
        }
    }

    #[test]
    fn render_leading_newlines_are_stripped() {
        let lines = render("\n\n\nhello", TEST_WIDTH);
        assert!(!lines.is_empty());
        assert_eq!(find_span(&lines, "hello").unwrap().text, "hello");
    }

    #[test]
    fn truncate_long_line_preserves_table_detection() {
        let long_cell = "A".repeat(500);
        let text = format!("| What | Why |\n| --- | --- |\n| Short cell | {long_cell} |");

        let full = Renderer::unwrapped().render(&text, 120);
        assert!(
            full.iter().any(|l| l.kind == LineKind::TableBorder),
            "full text must parse as a table"
        );

        let truncated = truncate_long_lines_at(&text, 500);
        assert_ne!(truncated.as_ref(), text, "truncation must modify the text");

        let trunc = Renderer::unwrapped().render(&truncated, 120);
        assert!(
            trunc.iter().any(|l| l.kind == LineKind::TableBorder),
            "table detection survives truncation (parser is lenient about missing closing |)"
        );
    }

    /// Text arriving in pieces must render to what one call over the same
    /// prefix renders, at every prefix and at the end.
    #[test_case("Hello **bold**\n```rust\nfn main() {}\n```\nAfter code\n- list item" ; "code_block")]
    #[test_case("text\n```py\nx=1\n```\nmiddle\n```js\ny=2\n```\ntail" ; "multiple_code_blocks")]
    #[test_case("Before table\n\n| Name | Value |\n| --- | --- |\n| foo | 42 |\n| bar | 99 |\n\nAfter table" ; "table_between_paragraphs")]
    #[test_case("| H |\n| --- |\n| d |" ; "table_only")]
    fn stream_renderer_matches_a_one_shot_render(full_text: &str) {
        let mut stream = StreamRenderer::new();
        let mut stable: Vec<Line> = Vec::new();
        let step = 7;
        let mut end = step;
        while end <= full_text.len() {
            if !full_text.is_char_boundary(end) {
                end += 1;
                continue;
            }
            let shown = &full_text[..end];
            let streamed = stream.render(shown, TEST_WIDTH);
            stable.extend_from_slice(streamed.committed);
            let mut lines = stable.clone();
            lines.extend_from_slice(streamed.tail);
            assert_eq!(
                lines_text(&lines),
                lines_text(&Renderer::streaming().render(shown, TEST_WIDTH)),
                "prefix mismatch at {shown:?}"
            );
            end += step;
        }
        let streamed = stream.render(full_text, TEST_WIDTH);
        stable.extend_from_slice(streamed.committed);
        let mut lines = stable;
        lines.extend_from_slice(streamed.tail);
        assert_eq!(
            lines_text(&lines),
            lines_text(&Renderer::streaming().render(full_text, TEST_WIDTH)),
            "final stream mismatch for {full_text:?}"
        );
        assert_eq!(
            lines_text(&lines),
            lines_text(&Renderer::unwrapped().render(full_text, TEST_WIDTH)),
            "final render mismatch for {full_text:?}"
        );
    }
}
