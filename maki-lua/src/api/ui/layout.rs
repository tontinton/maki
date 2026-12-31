//! Draws the lines of a buffer that ask for it at the width of whoever shows
//! them, see [`LineLayout`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem;
use std::ops::Range;
use std::sync::mpsc::{Receiver, Sender, channel};

use maki_agent::types::InlineStyle;
use maki_agent::{LineLayout, SnapshotLine, SnapshotSpan, SpanStyle, syntax_style_name};
use maki_highlight::{BlockSegments, highlight_block, pool, theme_generation};
use maki_markdown::Emphasis;
use maki_markdown::render::{Draft, Line as MarkdownLine, PlainCode, Span, StyleToken};

use super::buf::span_color;
use crate::api::card::{clip_to, spans_cols};

const MIN_MARKDOWN_COLS: usize = 20;
/// Kept free beside every document and row, so a result reads the same in a row
/// of its own as under the indent of a `batch`.
const MARKDOWN_INSET_COLS: usize = 2;
/// A long tail leaves a row this much for its title, even if the row then wraps.
const MIN_HEAD_COLS: usize = 20;
/// A note takes a line too, so it never stands for a single one.
const MIN_HIDDEN_LINES: usize = 2;
const NOTE_STYLE: &str = "dim";
/// Wide enough that no phrase somebody looks for is cut by a wrap.
const SEARCH_COLS: u16 = 4096;

/// What a buffer draws at one width.
#[derive(Debug, Default, PartialEq)]
pub struct LaidOut<'a> {
    pub lines: Vec<Cow<'a, SnapshotLine>>,
    /// The buffer line each of `lines` came from, 0-based. A click names that
    /// one, since only the client knows what it drew.
    pub sources: Vec<usize>,
}

/// The markdown documents of one body, as laid out last. A body is drawn again
/// for every change of any of its lines, and a document that did not change is
/// neither parsed nor wrapped nor highlighted for it.
#[derive(Default)]
pub struct Documents {
    drafts: HashMap<DraftKey, Draft>,
    colors: Option<(Sender<Colored>, Receiver<Colored>)>,
    drafted: usize,
}

/// The length rides along with the hash, so only a hit on both can be wrong.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DraftKey {
    hash: u64,
    bytes: usize,
    cols: u16,
}

struct Colored {
    document: DraftKey,
    block: usize,
    segments: BlockSegments,
    theme_gen: u64,
}

/// One document of a body, on its way to the rows it draws.
struct Document<'a> {
    key: DraftKey,
    /// What stands ahead of the first row. The other rows are indented as far.
    prefix: &'a [SnapshotSpan],
}

#[derive(Clone, Copy)]
struct Row {
    source: usize,
    draws: Draws,
}

#[derive(Clone, Copy)]
enum Draws {
    Line,
    Row { tail: usize, flush: bool },
    Document { index: usize, row: usize },
    Note { hidden: usize, opens: bool },
}

impl Documents {
    /// `None` when no line asks for a layout, so the buffer draws as it is.
    ///
    /// Code nobody highlighted yet comes plain, and its colors are worked out on
    /// the highlight thread for the rows a fold keeps. [`Self::poll`] says when
    /// to lay out again.
    pub fn lay_out<'a>(&mut self, lines: &'a [SnapshotLine], width: u16) -> Option<LaidOut<'a>> {
        let old = mem::take(&mut self.drafts);
        if lines.iter().all(|line| line.layout.is_none()) {
            return None;
        }
        let (documents, rows) = self.place(lines, width, old);
        self.highlight(&documents, &rows);
        let draw = |row: &Row| match row.draws {
            Draws::Line => Cow::Borrowed(&lines[row.source]),
            Draws::Row { tail, flush } => Cow::Owned(cut(&lines[row.source], tail, flush, width)),
            Draws::Document { index, row } => {
                let Document { key, prefix } = &documents[index];
                Cow::Owned(document_row(&self.drafts[key], prefix, row))
            }
            Draws::Note { hidden, opens } => Cow::Owned(note(&lines[row.source], hidden, opens)),
        };
        Some(LaidOut {
            lines: rows.iter().map(draw).collect(),
            sources: rows.iter().map(|row| row.source).collect(),
        })
    }

    /// Takes the colors that are done. True when there were any, which only the
    /// next [`Self::lay_out`] shows. The rows stay the same ones.
    ///
    /// Colors of an older theme are dropped. They could land on top of newer ones,
    /// and the layout every theme change brings asks for all of them again.
    pub fn poll(&mut self) -> bool {
        let Some((_, done)) = &self.colors else {
            return false;
        };
        let theme_gen = theme_generation();
        let mut any = false;
        for colored in done.try_iter() {
            if colored.theme_gen == theme_gen
                && let Some(draft) = self.drafts.get_mut(&colored.document)
            {
                draft.color(colored.block, &colored.segments);
                any = true;
            }
        }
        any
    }

    /// How many documents were laid out so far, which is the work a test counts.
    pub fn drafted(&self) -> usize {
        self.drafted
    }

    fn place<'a>(
        &mut self,
        lines: &'a [SnapshotLine],
        width: u16,
        mut old: HashMap<DraftKey, Draft>,
    ) -> (Vec<Document<'a>>, Vec<Row>) {
        let mut documents = Vec::new();
        let mut rows: Vec<Row> = Vec::with_capacity(lines.len());
        let mut at = 0;
        while let Some(line) = lines.get(at) {
            let mut taken = 1;
            match line.layout {
                None => rows.push(Row {
                    source: at,
                    draws: Draws::Line,
                }),
                Some(LineLayout::Row { tail, flush }) => rows.push(Row {
                    source: at,
                    draws: Draws::Row { tail, flush },
                }),
                Some(LineLayout::Markdown { max_width, .. }) => {
                    let source = document_lines(lines, at);
                    taken = source.len();
                    let prefix = prefix(line);
                    let key = DraftKey::new(source, markdown_cols(prefix, width, max_width));
                    let draft = self.drafts.entry(key).or_insert_with(|| {
                        old.remove(&key).unwrap_or_else(|| {
                            self.drafted += 1;
                            Draft::new(&source_text(source), key.cols)
                        })
                    });
                    let height = draft.lines().len().max(usize::from(!prefix.is_empty()));
                    let index = documents.len();
                    documents.push(Document { key, prefix });
                    rows.extend((0..height).map(|row| Row {
                        source: at,
                        draws: Draws::Document { index, row },
                    }));
                }
                Some(LineLayout::Fold {
                    lines: len,
                    max_lines,
                    open_lines,
                    tail,
                    dropped,
                }) => {
                    let first = at.saturating_sub(len);
                    let start = rows.iter().position(|row| row.source >= first);
                    let start = start.unwrap_or(rows.len());
                    let over = (rows.len() - start).saturating_sub(max_lines);
                    let hidden = over.saturating_add(dropped);
                    let opens = open_lines.is_some();
                    let shows_itself = opens && dropped == 0 && over < MIN_HIDDEN_LINES;
                    if hidden > 0 && !shows_itself {
                        let gone = if tail {
                            start..start + over
                        } else {
                            rows.len() - over..rows.len()
                        };
                        let note = Row {
                            source: at,
                            draws: Draws::Note { hidden, opens },
                        };
                        rows.splice(gone, [note]);
                    }
                }
            }
            at += taken;
        }
        (documents, rows)
    }

    fn highlight(&mut self, documents: &[Document], rows: &[Row]) {
        let mut shown: Vec<Option<Range<usize>>> = vec![None; documents.len()];
        for row in rows {
            if let Draws::Document { index, row } = row.draws {
                let shown = shown[index].get_or_insert(row..row);
                *shown = shown.start.min(row)..shown.end.max(row + 1);
            }
        }
        let mut plain: Vec<(DraftKey, PlainCode)> = Vec::new();
        for (document, shown) in documents.iter().zip(shown) {
            if let (Some(draft), Some(shown)) = (self.drafts.get_mut(&document.key), shown) {
                let code = draft.take_plain(shown);
                plain.extend(code.into_iter().map(|code| (document.key, code)));
            }
        }
        if plain.is_empty() {
            return;
        }
        let done = self.colors.get_or_insert_with(channel).0.clone();
        pool::spawn(move || {
            for (document, PlainCode { block, lang, code }) in plain {
                let theme_gen = theme_generation();
                let colored = Colored {
                    document,
                    block,
                    segments: highlight_block(&lang, &code),
                    theme_gen,
                };
                if done.send(colored).is_err() {
                    return;
                }
            }
        });
    }
}

impl DraftKey {
    fn new(source: &[SnapshotLine], cols: u16) -> Self {
        let mut hasher = DefaultHasher::new();
        let mut bytes = 0;
        for line in source {
            let text = markdown_source(line);
            text.hash(&mut hasher);
            bytes += text.len();
        }
        Self {
            hash: hasher.finish(),
            bytes,
            cols,
        }
    }
}

/// What a search finds in {lines}: the words they draw, with nothing folded away
/// and no phrase broken by a wrap.
pub fn search_text(lines: &[SnapshotLine]) -> String {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut at = 0;
    while let Some(line) = lines.get(at) {
        let mut taken = 1;
        match line.layout {
            None | Some(LineLayout::Row { .. }) => out.push(spans_text(&line.spans)),
            Some(LineLayout::Fold { .. }) => {}
            Some(LineLayout::Markdown { .. }) => {
                let source = document_lines(lines, at);
                taken = source.len();
                let text = |line: &MarkdownLine| {
                    line.spans.iter().map(|span| span.text.as_str()).collect()
                };
                let first = out.len();
                out.extend(
                    Draft::new(&source_text(source), SEARCH_COLS)
                        .lines()
                        .iter()
                        .map(text),
                );
                let prefix = spans_text(prefix(line));
                match out.get_mut(first) {
                    Some(row) => row.insert_str(0, &prefix),
                    None => out.push(prefix),
                }
            }
        }
        at += taken;
    }
    out.join("\n")
}

/// The lines of the document that opens at {at}, which claims a count of its
/// own.
fn document_lines(lines: &[SnapshotLine], at: usize) -> &[SnapshotLine] {
    let len = match lines[at].layout {
        Some(LineLayout::Markdown { lines, .. }) => lines,
        _ => 1,
    };
    &lines[at..at + len.clamp(1, lines.len() - at)]
}

fn markdown_source(line: &SnapshotLine) -> &str {
    line.spans.last().map_or("", |span| span.text.as_str())
}

fn source_text(source: &[SnapshotLine]) -> String {
    let lines: Vec<&str> = source.iter().map(markdown_source).collect();
    lines.join("\n")
}

fn prefix(line: &SnapshotLine) -> &[SnapshotSpan] {
    line.spans.split_last().map_or(&[], |(_, prefix)| prefix)
}

fn spans_text(spans: &[SnapshotSpan]) -> String {
    spans.iter().map(|span| span.text.as_str()).collect()
}

/// A row as it draws at `width`. A pad flushes the tail right.
fn cut(line: &SnapshotLine, tail: usize, flush: bool, width: u16) -> SnapshotLine {
    let (head, tail) = line.spans.split_at(line.spans.len().saturating_sub(tail));
    let cols = usize::from(width).saturating_sub(MARKDOWN_INSET_COLS);
    let room = cols.saturating_sub(spans_cols(tail)).max(MIN_HEAD_COLS);
    let mut spans = head.to_vec();
    clip_to(&mut spans, room);
    if flush {
        spans.push(SnapshotSpan {
            text: " ".repeat(room.saturating_sub(spans_cols(&spans))),
            style: SpanStyle::Default,
        });
    }
    spans.extend_from_slice(tail);
    spans.into()
}

fn markdown_cols(prefix: &[SnapshotSpan], width: u16, max_width: Option<u16>) -> u16 {
    let cols = usize::from(width)
        .saturating_sub(spans_cols(prefix).max(MARKDOWN_INSET_COLS))
        .max(MIN_MARKDOWN_COLS);
    let cols = u16::try_from(cols).unwrap_or(u16::MAX);
    max_width.map_or(cols, |max| cols.min(max))
}

fn document_row(draft: &Draft, prefix: &[SnapshotSpan], row: usize) -> SnapshotLine {
    let mut spans = match prefix.last() {
        Some(last) if row > 0 => vec![SnapshotSpan {
            text: " ".repeat(spans_cols(prefix)),
            style: last.style.clone(),
        }],
        _ => prefix.to_vec(),
    };
    if let Some(line) = draft.lines().get(row) {
        spans.extend(line.spans.iter().cloned().map(snapshot_span));
    }
    spans.into()
}

fn note(line: &SnapshotLine, hidden: usize, opens: bool) -> SnapshotLine {
    let text = if opens {
        format!("... ({hidden} lines) (click to expand)")
    } else {
        format!("{hidden} lines omitted")
    };
    let mut spans = line.spans.clone();
    spans.push(SnapshotSpan {
        text,
        style: SpanStyle::Named(NOTE_STYLE.into()),
    });
    spans.into()
}

/// Most spans become a named style. `Highlight` tokens carry their own colors,
/// so they become an inline one, unless they name their scopes.
///
/// No wildcard arm on `StyleToken`: adding a variant is a compile error
/// here, so we can't forget to map it.
pub(super) fn snapshot_span(span: Span) -> SnapshotSpan {
    let name = match span.style {
        StyleToken::Text => emphasis_style_name(span.emphasis),
        StyleToken::InlineCode => "inline_code",
        StyleToken::Highlight {
            scopes: Some(scopes),
            ..
        } => {
            return SnapshotSpan {
                text: span.text,
                style: SpanStyle::Named(syntax_style_name(&scopes, None)),
            };
        }
        StyleToken::Highlight {
            fg,
            bold,
            italic,
            underline,
            scopes: None,
        } => {
            return SnapshotSpan {
                text: span.text,
                style: SpanStyle::Inline(InlineStyle {
                    fg: Some(span_color(fg)),
                    bold,
                    italic,
                    underline,
                    ..InlineStyle::default()
                }),
            };
        }
        StyleToken::CodeBar => "code_gutter",
        StyleToken::Heading => "heading",
        StyleToken::ListMarker => "list_marker",
        StyleToken::TableBorder => "table_border",
        StyleToken::HorizontalRule => "horizontal_rule",
    };
    SnapshotSpan {
        text: span.text,
        style: SpanStyle::Named(name.into()),
    }
}

/// Flatten `Emphasis` to a single named style. Strike wins over bold/italic
/// (the Lua theme has no combined slot). Underline only appears in
/// `Highlight` tokens, not here.
pub(super) fn emphasis_style_name(e: Emphasis) -> &'static str {
    if e.strike {
        "strikethrough"
    } else if e.bold && e.italic {
        "bold_italic"
    } else if e.bold {
        "bold"
    } else if e.italic {
        "italic"
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use std::slice;
    use std::time::Duration;

    use maki_markdown::render;
    use test_case::test_case;

    use super::*;

    const ELLIPSIS: &str = "…";
    const WIDTH: u16 = 60;
    const NARROW: u16 = 30;
    const RULE: &str = "---";
    const RULE_CHAR: &str = "─";
    const PROSE: &str = "one two three four five six seven eight nine ten";
    const DOCUMENT: &str = "# Title\n\nSome **bold** text.\n\n---\n\n| a | b |\n|---|---|\n| long cell text to wrap somewhere | c |\n\n```rust\nfn main() { println!(\"a line too long for a narrow screen\"); }\n```\n\n- item";

    /// The highlight thread is shared with every other test of the process.
    const COLORS_TIMEOUT: Duration = Duration::from_secs(60);
    const CODE_LINES: usize = 1000;
    /// A blank row, which stands above every block of code, and two of code.
    const FOLDED_ROWS: usize = 3;
    const CHILDREN: usize = 24;
    const REDRAWS: usize = 50;
    const TITLE: &str = "● task> look at the cards of a batch";
    const RESULT: &str = "  3 lines";
    const NOTES: &str = " (claude-opus · 12 lines)  12.3k↑ 456↓ $0.123";

    fn lay_out(lines: &[SnapshotLine], width: u16) -> Option<LaidOut<'_>> {
        Documents::default().lay_out(lines, width)
    }

    /// Takes the next piece of code the highlight thread finished, and returns
    /// how many lines it had to highlight.
    fn await_colors(documents: &mut Documents) -> usize {
        let (_, done) = documents.colors.as_ref().unwrap();
        let colored = done.recv_timeout(COLORS_TIMEOUT).unwrap();
        let draft = documents.drafts.get_mut(&colored.document).unwrap();
        draft.color(colored.block, &colored.segments);
        colored.segments.len()
    }

    fn fold(lines: usize, max_lines: usize, open_lines: Option<usize>, tail: bool) -> LineLayout {
        LineLayout::Fold {
            lines,
            max_lines,
            open_lines,
            tail,
            dropped: 0,
        }
    }

    fn with_layout(layout: LineLayout) -> SnapshotLine {
        SnapshotLine {
            spans: vec![],
            layout: Some(layout),
        }
    }

    /// Each document gets code of its own, or the colors of one would come from
    /// the cache for the next.
    fn code(name: &str, lines: usize) -> String {
        let code: String = (0..lines)
            .map(|n| format!("let {name}_{n} = {n};\n"))
            .collect();
        format!("```rust\n{code}```")
    }

    fn plain(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn document(text: &str, prefix: &[SnapshotSpan], max_width: Option<u16>) -> Vec<SnapshotLine> {
        let mut lines: Vec<SnapshotLine> = text.split('\n').map(plain).collect();
        lines[0].spans.splice(0..0, prefix.iter().cloned());
        lines[0].layout = Some(LineLayout::Markdown {
            lines: lines.len(),
            max_width,
        });
        lines
    }

    fn span(text: &str, style: &str) -> SnapshotSpan {
        SnapshotSpan {
            text: text.into(),
            style: SpanStyle::Named(style.into()),
        }
    }

    fn row(title: &str, tail: &str, flush: bool) -> SnapshotLine {
        SnapshotLine {
            spans: vec![span(title, "tool"), span(tail, NOTE_STYLE)],
            layout: Some(LineLayout::Row { tail: 1, flush }),
        }
    }

    fn texts(drawn: &LaidOut) -> Vec<String> {
        let text = |line: &Cow<SnapshotLine>| line.spans.iter().map(|s| s.text.as_str()).collect();
        drawn.lines.iter().map(text).collect()
    }

    #[test]
    fn lines_without_a_layout_draw_as_they_are() {
        assert_eq!(lay_out(&[plain("a"), plain(RULE)], WIDTH), None);
    }

    #[test_case(WIDTH ; "wide")]
    #[test_case(NARROW ; "narrow")]
    #[test_case(10 ; "narrower_than_markdown_can_get")]
    fn a_document_draws_at_the_width_it_is_shown_at(width: u16) {
        let lines = document(DOCUMENT, &[], None);
        let mut documents = Documents::default();
        let rows = documents.lay_out(&lines, width).unwrap().sources;
        await_colors(&mut documents);
        let drawn = documents.lay_out(&lines, width).unwrap();
        assert_eq!(drawn.sources, rows, "colors move no row");

        let cols = (width - 2).max(20);
        let expected: Vec<SnapshotLine> = render::render(DOCUMENT, cols)
            .into_iter()
            .map(|line| {
                let spans: Vec<_> = line.spans.into_iter().map(snapshot_span).collect();
                spans.into()
            })
            .collect();
        assert_eq!(
            drawn.lines,
            expected.iter().map(Cow::Borrowed).collect::<Vec<_>>()
        );
        assert!(drawn.sources.iter().all(|&source| source == 0));
    }

    #[test_case(&[], None, 58 ; "bare")]
    #[test_case(&[("  ", "")], None, 58 ; "under_a_batch_like_a_row_of_its_own")]
    #[test_case(&[("    ", "bold")], None, 56 ; "deeper_indent")]
    #[test_case(&[], Some(40), 40 ; "capped")]
    #[test_case(&[], Some(200), 58 ; "a_cap_wider_than_the_screen")]
    fn a_rule_ends_where_the_body_does(
        prefix: &[(&str, &str)],
        max_width: Option<u16>,
        expected: usize,
    ) {
        let prefix: Vec<_> = prefix
            .iter()
            .map(|(text, style)| span(text, style))
            .collect();
        let lines = document(RULE, &prefix, max_width);
        let drawn = texts(&lay_out(&lines, WIDTH).unwrap());
        assert_eq!(drawn.concat().trim_start(), RULE_CHAR.repeat(expected));
    }

    #[test]
    fn rows_below_a_prefix_are_indented_by_it() {
        let lines = document(PROSE, &[span("Q1. ", "bold")], None);
        let drawn = lay_out(&lines, NARROW).unwrap();
        let expected = [
            "Q1. one two three four five",
            "    six seven eight nine ten",
        ];
        assert_eq!(texts(&drawn), expected);
        assert_eq!(drawn.lines[1].spans[0], span("    ", "bold"));
    }

    /// The result ends in one column whatever stands before it, a wide character
    /// that is cut off included.
    #[test_case(TITLE ; "a_short_title")]
    #[test_case(&"x".repeat(300) ; "a_long_title")]
    #[test_case(&"界".repeat(300) ; "wide_characters")]
    fn a_flush_tail_ends_in_one_column(title: &str) {
        let line = row(title, RESULT, true);
        for width in [WIDTH, 80, 200, WIDTH] {
            let drawn = lay_out(slice::from_ref(&line), width).unwrap();
            let cols = usize::from(width) - MARKDOWN_INSET_COLS;
            assert_eq!(spans_cols(&drawn.lines[0].spans), cols);
            let text = texts(&drawn).concat();
            assert!(text.ends_with(RESULT), "{text}");
            assert_eq!(text.contains(ELLIPSIS), title != TITLE, "{text}");
        }
    }

    #[test_case(200, TITLE ; "fits")]
    #[test_case(80, "● task> look at the cards of a b…" ; "cut_to_the_width")]
    #[test_case(20, "● task> look at the…" ; "keeps_its_least")]
    fn notes_stand_right_behind_the_title(width: u16, title: &str) {
        let line = row(TITLE, NOTES, false);
        let drawn = lay_out(slice::from_ref(&line), width).unwrap();
        assert_eq!(texts(&drawn), [format!("{title}{NOTES}")]);
    }

    #[test]
    fn a_prefix_without_a_document_still_shows() {
        let lines = document("", &[span("Q1. ", "bold")], None);
        assert_eq!(texts(&lay_out(&lines, WIDTH).unwrap()), ["Q1. "]);
    }

    #[test_case(fold(3, 3, Some(9), false), &["a", "b", "c"], &[0, 1, 2] ; "all_fit")]
    #[test_case(fold(3, 2, Some(9), false), &["a", "b", "c"], &[0, 1, 2] ; "a_single_line_takes_the_place_of_its_note")]
    #[test_case(fold(3, 1, Some(9), false), &["a", "... (2 lines) (click to expand)"], &[0, 3] ; "head")]
    #[test_case(fold(3, 1, Some(9), true), &["... (2 lines) (click to expand)", "c"], &[3, 2] ; "tail")]
    #[test_case(fold(3, 2, None, false), &["a", "b", "1 lines omitted"], &[0, 1, 3] ; "open")]
    #[test_case(LineLayout::Fold { lines: 3, max_lines: 1, open_lines: Some(9), tail: false, dropped: 5 }, &["a", "... (7 lines) (click to expand)"], &[0, 3] ; "dropped_lines_count")]
    #[test_case(LineLayout::Fold { lines: 3, max_lines: 3, open_lines: None, tail: false, dropped: 5 }, &["a", "b", "c", "5 lines omitted"], &[0, 1, 2, 3] ; "only_dropped_lines")]
    fn a_fold_shows_its_first_or_last_lines(
        layout: LineLayout,
        expected: &[&str],
        sources: &[usize],
    ) {
        let mut lines = ["a", "b", "c"].map(plain).to_vec();
        lines.push(with_layout(layout));
        let drawn = lay_out(&lines, WIDTH).unwrap();
        assert_eq!(texts(&drawn), expected);
        assert_eq!(drawn.sources, sources);
    }

    /// The rows a document takes depend on the width, so the count of what a
    /// fold hides does too. Lines above the fold are none of its business.
    #[test_case(WIDTH, &["head", "one two three four five six seven eight nine ten"] ; "fits")]
    #[test_case(NARROW - 10, &["head", "one two three four", "    ... (2 lines) (click to expand)"] ; "narrow")]
    fn a_fold_counts_the_rows_drawn(width: u16, expected: &[&str]) {
        let mut lines = vec![plain("head")];
        lines.extend(document(PROSE, &[], Some(width - 2)));
        lines.push(SnapshotLine {
            spans: vec![span("    ", "")],
            layout: Some(fold(1, 1, Some(9), false)),
        });
        assert_eq!(texts(&lay_out(&lines, width).unwrap()), expected);
    }

    /// The counts come from a plugin, so they can say anything.
    #[test_case(LineLayout::Markdown { lines: 0, max_width: Some(0) } ; "no_document")]
    #[test_case(LineLayout::Markdown { lines: usize::MAX, max_width: None } ; "document_past_the_end")]
    #[test_case(LineLayout::Row { tail: usize::MAX, flush: true } ; "all_tail")]
    #[test_case(fold(usize::MAX, 0, Some(9), true) ; "fold_past_the_start")]
    #[test_case(fold(0, usize::MAX, None, false) ; "empty_fold")]
    #[test_case(LineLayout::Fold { lines: 1, max_lines: 0, open_lines: Some(0), tail: false, dropped: usize::MAX } ; "dropped_past_counting")]
    fn a_layout_that_miscounts_still_draws(layout: LineLayout) {
        let lines = [
            plain("above"),
            SnapshotLine {
                layout: Some(layout),
                ..plain("line")
            },
            plain("below"),
        ];
        for width in [0, WIDTH] {
            let drawn = lay_out(&lines, width).unwrap();
            assert_eq!(drawn.lines.len(), drawn.sources.len());
            assert!(texts(&drawn).iter().any(|text| text == "below"));
        }
    }

    /// Highlighting costs most of a render, so a long document that shows three
    /// rows pays for those alone, and not again when it is drawn again.
    #[test]
    fn only_the_code_a_fold_shows_is_highlighted() {
        let mut lines = document(&code("folded", CODE_LINES), &[], None);
        lines.push(with_layout(fold(
            lines.len(),
            FOLDED_ROWS,
            Some(CODE_LINES),
            false,
        )));
        let mut documents = Documents::default();

        let drawn = documents.lay_out(&lines, WIDTH).unwrap();
        assert_eq!(drawn.lines.len(), FOLDED_ROWS + 1);
        assert_eq!(await_colors(&mut documents), FOLDED_ROWS - 1);

        documents.lay_out(&lines, WIDTH);
        lines.pop();
        let drawn = documents.lay_out(&lines, WIDTH).unwrap();
        assert_eq!(drawn.lines.len(), CODE_LINES + 1);
        assert_eq!(await_colors(&mut documents), CODE_LINES);
        assert_eq!(documents.drafted(), 1);
    }

    /// The same code in another document can bring the colors of a new theme before
    /// the ones asked for under the old theme are read.
    #[test]
    fn late_colors_of_an_older_theme_are_dropped() {
        let lines = document(&code("themed", 1), &[], None);
        let mut documents = Documents::default();
        documents.lay_out(&lines, WIDTH);
        let (sender, done) = documents.colors.as_ref().unwrap();
        let mut late = done.recv_timeout(COLORS_TIMEOUT).unwrap();
        late.theme_gen = late.theme_gen.wrapping_sub(1);
        sender.send(late).unwrap();
        assert!(!documents.poll());
    }

    /// A `batch` is drawn again for every line one of its children prints.
    #[test]
    fn a_document_that_did_not_change_is_laid_out_once() {
        let mut lines = Vec::new();
        for child in 0..CHILDREN {
            lines.extend(document(
                &code(&format!("child{child}"), FOLDED_ROWS),
                &[],
                None,
            ));
        }
        let printed = lines.len();
        lines.push(plain(""));
        let mut documents = Documents::default();
        for redraw in 0..REDRAWS {
            lines[printed] = plain(&redraw.to_string());
            documents.lay_out(&lines, WIDTH);
        }
        assert_eq!(documents.drafted(), CHILDREN);

        documents.lay_out(&lines, NARROW);
        assert_eq!(
            documents.drafted(),
            2 * CHILDREN,
            "another width, other rows"
        );
        documents.lay_out(
            &lines[document(&code("child0", FOLDED_ROWS), &[], None).len()..],
            NARROW,
        );
        assert_eq!(
            documents.drafts.len(),
            CHILDREN - 1,
            "one that left is let go"
        );
    }

    #[test]
    fn a_search_finds_the_part_of_a_row_that_is_cut() {
        let title = "x".repeat(90);
        let found = search_text(&[row(&title, RESULT, true)]);
        assert_eq!(found, format!("{title}{RESULT}"));
    }

    #[test]
    fn a_search_finds_what_is_drawn_and_what_is_folded() {
        let long = format!("{PROSE} {PROSE} foo **bar** baz");
        let mut lines = vec![plain("above")];
        lines.extend(document(&long, &[span("Q1. ", "bold")], Some(NARROW)));
        lines.push(with_layout(fold(1, 1, Some(9), false)));
        lines.push(plain("below"));
        let expected = format!("above\nQ1. {PROSE} {PROSE} foo bar baz\nbelow");
        assert_eq!(search_text(&lines), expected);
    }
}
