//! How a row is laid out: mark, icon and label on the left, the detail on the right.

use std::ops::Range;

use maki_agent::SnapshotSpan;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use super::{DETAIL_RIGHT_PAD, PickerItem, truncate_label};
use crate::animation::{animation_elapsed_ms, spinner_str};
use crate::components::lua_float::{bake_span, spins_in};
use crate::theme;

pub(super) const ELLIPSIS: char = '\u{2026}';
/// As wide as the spinner that takes its place.
const NO_MARKER: &str = "  ";
/// For each row this one is nested under.
const NESTED_INDENT: &str = "  ";
const SUFFIX_GAP: &str = "  ";
const SECONDARY_DIM: f32 = 0.4;
/// How far the background of a peer goes to that of the selected row.
const PEER_BLEND: f32 = 0.25;
/// What parts keep before the label is cut for them.
const MIN_PARTS_COLS: usize = 6;
const PARTS_GAP: usize = 1;

/// What the list knows about a row and its item does not.
pub(super) struct Look<'a> {
    pub(super) is_selected: bool,
    /// It has the key of the selected row, so it is the same thing once more.
    pub(super) is_peer: bool,
    /// For a list that switches its rows on and off.
    pub(super) enabled: Option<bool>,
    /// Waits for an answer, so it takes the place of the detail.
    pub(super) question: Option<&'a str>,
    /// Byte ranges of the label that match what is typed.
    pub(super) hits: Vec<Range<usize>>,
}

enum Right<'a> {
    /// Is never cut, the label is.
    Whole(Span<'a>),
    /// Gives way to the label, first in the part of this index.
    Parts(Vec<Span<'a>>, Option<usize>),
}

pub(super) fn is_spinning<T: PickerItem>(item: &T) -> bool {
    let mut parts = item.icon().iter().chain(item.detail_parts());
    item.is_spinning() || parts.any(|part| spins_in(&part.style).is_some())
}

pub(super) fn line<'a, T: PickerItem>(item: &'a T, look: Look<'a>, width: usize) -> Line<'a> {
    let t = theme::current();
    let is_highlighted = item.is_highlighted();
    let (style, detail_style) = match (look.is_selected, is_highlighted) {
        (true, true) => {
            let s = t.item_selected.fg(t.accent.fg.unwrap_or_default());
            (s, theme::dim_style(s, SECONDARY_DIM))
        }
        (true, false) => (t.item_selected, t.item_selected),
        (false, true) => (t.accent, theme::dim_style(t.accent, SECONDARY_DIM)),
        (false, false) if item.is_section_row() => {
            let s = t.keybind_section;
            (s, theme::dim_style(s, SECONDARY_DIM))
        }
        (false, false) if item.is_placeholder() => (t.item_desc, t.item_desc),
        (false, false) => (t.item, t.item_desc),
    };
    let hit_style = match (look.is_selected, is_highlighted) {
        // A match has the accent color too, so in such a row only bold tells it apart.
        (_, true) => style.add_modifier(Modifier::BOLD),
        (true, false) => t.item_match_selected,
        (false, false) => t.item_match,
    };
    let checkbox = look.enabled.map(|is_on| {
        let sym = if is_on { "✓ " } else { "✗ " };
        let sty = if look.is_selected {
            style
        } else if is_on {
            t.item
        } else {
            t.item_desc
        };
        Span::styled(sym, sty)
    });

    let marker = match item.is_spinning() {
        true => spinner_str(animation_elapsed_ms()),
        false => NO_MARKER,
    };
    let over = look.is_selected.then_some(style);
    let mut left = vec![
        Span::styled(marker, style),
        Span::styled(NESTED_INDENT.repeat(item.depth().into()), style),
    ];
    left.extend(item.icon().iter().map(|part| painted(part, over)));
    left.extend(highlighted(item.label(), &look.hits, style, hit_style));
    let suffix = item.suffix().map_or_else(Vec::new, |suffix| {
        vec![
            Span::styled(SUFFIX_GAP, style),
            Span::styled(suffix, theme::dim_style(style, SECONDARY_DIM)),
        ]
    });
    let parts = item.detail_parts();
    let right = if let Some(question) = look.question {
        let question = format!(" {question}");
        Some(Right::Whole(Span::styled(question, hit_style)))
    } else if !parts.is_empty() {
        let parts = parts.iter().map(|part| painted(part, over)).collect();
        Some(Right::Parts(parts, item.elastic_part()))
    } else {
        item.detail()
            .map(|detail| Right::Whole(Span::styled(detail, detail_style)))
    };

    let mut spans: Vec<Span<'a>> = checkbox.into_iter().collect();
    match right {
        Some(right) => spans.extend(spread(left, suffix, right, width, style)),
        None => spans.extend(left.into_iter().chain(suffix)),
    }
    if look.is_peer {
        for span in &mut spans {
            span.style = tinted(span.style);
        }
    }
    Line::from(spans)
}

/// A color of the palette cannot be blended, so there the text takes that of the selection.
fn tinted(style: Style) -> Style {
    let theme = theme::current();
    match (theme.background, theme.item_selected.bg) {
        (Color::Rgb(r, g, b), Some(Color::Rgb(to_r, to_g, to_b))) => style.bg(Color::Rgb(
            theme::lerp_u8(r, to_r, PEER_BLEND),
            theme::lerp_u8(g, to_g, PEER_BLEND),
            theme::lerp_u8(b, to_b, PEER_BLEND),
        )),
        (_, Some(selected)) => style.fg(selected),
        _ => style,
    }
}

pub(super) fn header<'a>(section: &str, detail: &'a [SnapshotSpan], width: usize) -> Line<'a> {
    let style = theme::current().keybind_section;
    let left = vec![Span::styled(format!("{NO_MARKER}{section}"), style)];
    if detail.is_empty() {
        return Line::from(left);
    }
    let parts = detail.iter().map(|part| painted(part, None)).collect();
    let right = Right::Parts(parts, None);
    Line::from(spread(left, Vec::new(), right, width, style))
}

/// How many bytes of {text} fit {cols}, and the cells they take.
pub(super) fn fitting(text: &str, cols: usize) -> (usize, usize) {
    let mut width = 0;
    for (at, ch) in text.char_indices() {
        let next = width + ch.width().unwrap_or(0);
        if next > cols {
            return (at, width);
        }
        width = next;
    }
    (text.len(), width)
}

/// {over} is the style of a selected row, which its parts take on.
fn painted(part: &SnapshotSpan, over: Option<Style>) -> Span<'_> {
    let span = bake_span(part);
    match over {
        Some(style) => span.style(style),
        None => span,
    }
}

fn highlighted<'a>(
    label: &'a str,
    hits: &[Range<usize>],
    base: Style,
    hit_style: Style,
) -> Vec<Span<'a>> {
    let mut spans = Vec::with_capacity(hits.len() * 2 + 1);
    let mut from = 0;
    for hit in hits {
        if from < hit.start {
            spans.push(Span::styled(&label[from..hit.start], base));
        }
        spans.push(Span::styled(&label[hit.clone()], hit_style));
        from = hit.end;
    }
    if from < label.len() {
        spans.push(Span::styled(&label[from..], base));
    }
    spans
}

/// Puts {right} at the end of a row of {width} cells and cuts {left} to what remains.
fn spread<'a>(
    left: Vec<Span<'a>>,
    suffix: Vec<Span<'a>>,
    right: Right<'a>,
    width: usize,
    style: Style,
) -> Vec<Span<'a>> {
    let end_pad = usize::from(DETAIL_RIGHT_PAD);
    let room = width.saturating_sub(width_of(&suffix) + end_pad + 1);
    let (right, gap) = match right {
        Right::Whole(span) => (vec![span], 0),
        Right::Parts(parts, elastic) => {
            let room = room.saturating_sub(PARTS_GAP);
            let beside = room.saturating_sub(width_of(&left));
            let cols = beside.max(MIN_PARTS_COLS).min(room);
            (shrink(parts, elastic, cols), PARTS_GAP)
        }
    };
    let right_cols = width_of(&right);
    let mut spans = cut(left, room.saturating_sub(right_cols + gap));
    let pad = room.saturating_sub(width_of(&spans) + right_cols);
    spans.extend(suffix);
    spans.push(Span::styled(" ".repeat(pad), style));
    spans.extend(right);
    spans.push(Span::styled(" ".repeat(end_pad), style));
    spans
}

/// Cuts the elastic part alone, so what comes after it stays whole. When that is not enough, or
/// none is elastic, the end goes.
fn shrink(mut parts: Vec<Span<'_>>, elastic: Option<usize>, cols: usize) -> Vec<Span<'_>> {
    if cols == 0 {
        return Vec::new();
    }
    let excess = width_of(&parts).saturating_sub(cols);
    if let Some(part) = elastic.and_then(|at| parts.get_mut(at))
        && part.width() > excess
    {
        part.content = truncate_label(&part.content, part.width() - excess).into();
    }
    cut(parts, cols)
}

/// The ellipsis has the style of the text it stands for.
fn cut(spans: Vec<Span<'_>>, cols: usize) -> Vec<Span<'_>> {
    if width_of(&spans) <= cols {
        return spans;
    }
    let mut room = cols.saturating_sub(1);
    let mut kept = Vec::with_capacity(spans.len());
    for span in spans {
        let (end, width) = fitting(&span.content, room);
        if end < span.content.len() {
            let head = format!("{}{ELLIPSIS}", &span.content[..end]);
            kept.push(Span::styled(head, span.style));
            break;
        }
        room -= width;
        kept.push(span);
    }
    kept
}

fn width_of(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    const LABEL: &str = "a long label 世界";

    fn text_of(spans: &[Span<'_>]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    fn plain<'a>(texts: &[&'a str]) -> Vec<Span<'a>> {
        texts.iter().map(|text| Span::raw(*text)).collect()
    }

    #[test_case(20, "tag, tag, tag  4 kB"  ; "all_fits")]
    #[test_case(14, "tag, ta…  4 kB"       ; "only_the_elastic_part")]
    #[test_case(7, "…  4 kB"               ; "down_to_its_ellipsis")]
    #[test_case(6, "tag, …"                ; "no_room_for_the_rest")]
    #[test_case(0, ""                      ; "no_room_at_all")]
    fn a_narrow_row_cuts_the_elastic_part(cols: usize, expected: &str) {
        let parts = plain(&["tag, tag, tag", "  4 kB"]);
        assert_eq!(text_of(&shrink(parts, Some(0), cols)), expected);
    }

    #[test_case(7, "世界  9"  ; "fits")]
    #[test_case(6, "世…  9"  ; "one_char_goes")]
    #[test_case(5, "…  9"    ; "half_a_char_is_none")]
    fn wide_chars_are_never_halved(cols: usize, expected: &str) {
        let spans = shrink(plain(&["世界", "  9"]), Some(0), cols);
        assert_eq!(text_of(&spans), expected);
        assert!(width_of(&spans) <= cols);
    }

    #[test]
    fn the_ellipsis_wears_the_style_of_what_it_cuts() {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let spans = cut(vec![Span::raw("ab"), Span::styled("cdef", bold)], 4);
        assert_eq!(text_of(&spans), "abc…");
        assert_eq!(spans[1].style, bold);
    }

    /// A cell too many pushes the end of the detail out of the window.
    #[test]
    fn a_row_with_parts_never_outgrows_its_width() {
        for width in 2..60 {
            for detail in [&["世界世界", "  4 kB"][..], &["x"]] {
                let right = Right::Parts(plain(detail), Some(0));
                let spans = spread(plain(&[LABEL]), Vec::new(), right, width, Style::new());
                assert!(width_of(&spans) <= width, "{width}: {}", text_of(&spans));
            }
        }
    }

    #[test]
    fn a_cut_label_keeps_a_gap_to_the_parts() {
        let right = Right::Parts(plain(&["4 kB"]), None);
        let spans = spread(plain(&[LABEL]), Vec::new(), right, 14, Style::new());
        assert_eq!(text_of(&spans), "a long… 4 kB ");
    }
}
