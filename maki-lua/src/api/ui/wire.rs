//! Lines of a buffer in their wire shape, and what changed between two
//! versions of a buffer, which is all a tool body sends.

use std::ops::Range;

use maki_agent::types::{DefaultColor, InlineStyle, SpanColor};
use maki_agent::{LineLayout, SnapshotLine, SnapshotSpan, SpanStyle};
use maki_protocol::{LineLayout as WireLayout, SpanColor as WireColor, SpanStyle as WireStyle};
use maki_protocol::{StyledLine, StyledSpan};

/// The lines of {old} that make way for lines of {new}, and those lines. Both
/// start at the first line that differs, and are empty when none does. The
/// caller knows the first {same} lines to be equal, so they are not compared.
pub fn changed_lines(
    old: &[SnapshotLine],
    new: &[SnapshotLine],
    same: usize,
) -> (Range<usize>, Range<usize>) {
    let same = same.min(old.len()).min(new.len());
    let equal = |(a, b): &(&SnapshotLine, &SnapshotLine)| a == b;
    let start = same
        + old[same..]
            .iter()
            .zip(&new[same..])
            .take_while(equal)
            .count();
    let kept = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(equal)
        .count();
    (start..old.len() - kept, start..new.len() - kept)
}

fn wire_count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

pub fn styled_line(line: &SnapshotLine) -> StyledLine {
    StyledLine {
        spans: line
            .spans
            .iter()
            .map(|span| StyledSpan {
                text: span.text.clone(),
                style: wire_style(&span.style),
            })
            .collect(),
        layout: line.layout.as_ref().map(wire_layout),
    }
}

fn wire_layout(layout: &LineLayout) -> WireLayout {
    match *layout {
        LineLayout::Markdown { lines, max_width } => WireLayout::Markdown {
            lines: wire_count(lines),
            max_width: max_width.map(u32::from),
        },
        LineLayout::Fold {
            lines,
            max_lines,
            open_lines,
            tail,
            dropped,
        } => WireLayout::Fold {
            lines: wire_count(lines),
            max_lines: wire_count(max_lines),
            open_lines: open_lines.map(wire_count),
            tail,
            dropped: wire_count(dropped),
        },
        LineLayout::Row { tail, flush } => WireLayout::Row {
            tail: wire_count(tail),
            flush,
        },
    }
}

fn wire_style(style: &SpanStyle) -> WireStyle {
    match style {
        SpanStyle::Default => WireStyle::Default,
        SpanStyle::Named(name) => WireStyle::Named { name: name.clone() },
        SpanStyle::Inline(inline) => WireStyle::Inline {
            fg: inline.fg.map(wire_color),
            bg: inline.bg.map(wire_color),
            bold: inline.bold,
            italic: inline.italic,
            underline: inline.underline,
            dim: inline.dim,
            strikethrough: inline.strikethrough,
            reversed: inline.reversed,
        },
    }
}

fn wire_color(color: SpanColor) -> WireColor {
    match color {
        SpanColor::Rgb((r, g, b)) => WireColor::Rgb { r, g, b },
        SpanColor::Ansi(index) => WireColor::Ansi { index },
        SpanColor::Default(_) => WireColor::Terminal,
    }
}

/// A style or layout this build cannot name draws as plain text, so the words
/// still show.
pub fn snapshot_line(line: StyledLine) -> SnapshotLine {
    SnapshotLine {
        spans: line
            .spans
            .into_iter()
            .map(|span| SnapshotSpan {
                text: span.text,
                style: local_style(span.style),
            })
            .collect(),
        layout: line.layout.and_then(local_layout),
    }
}

fn local_layout(layout: WireLayout) -> Option<LineLayout> {
    Some(match layout {
        WireLayout::Markdown { lines, max_width } => LineLayout::Markdown {
            lines: lines as usize,
            max_width: max_width.map(|cols| u16::try_from(cols).unwrap_or(u16::MAX)),
        },
        WireLayout::Fold {
            lines,
            max_lines,
            open_lines,
            tail,
            dropped,
        } => LineLayout::Fold {
            lines: lines as usize,
            max_lines: max_lines as usize,
            open_lines: open_lines.map(|lines| lines as usize),
            tail,
            dropped: dropped as usize,
        },
        WireLayout::Row { tail, flush } => LineLayout::Row {
            tail: tail as usize,
            flush,
        },
        WireLayout::Unknown(_) => return None,
    })
}

fn local_style(style: WireStyle) -> SpanStyle {
    match style {
        WireStyle::Named { name } => SpanStyle::Named(name),
        WireStyle::Inline {
            fg,
            bg,
            bold,
            italic,
            underline,
            dim,
            strikethrough,
            reversed,
        } => SpanStyle::Inline(InlineStyle {
            fg: fg.and_then(local_color),
            bg: bg.and_then(local_color),
            bold,
            italic,
            underline,
            dim,
            strikethrough,
            reversed,
        }),
        WireStyle::Default | WireStyle::Unknown(_) => SpanStyle::Default,
    }
}

fn local_color(color: WireColor) -> Option<SpanColor> {
    Some(match color {
        WireColor::Rgb { r, g, b } => SpanColor::Rgb((r, g, b)),
        WireColor::Ansi { index } => SpanColor::Ansi(index),
        WireColor::Terminal => SpanColor::Default(DefaultColor::Default),
        WireColor::Unknown(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn lines(texts: &[&str]) -> Vec<SnapshotLine> {
        texts.iter().copied().map(line).collect()
    }

    #[test_case(&["a", "b"], &["a", "b"], 2..2, 2..2 ; "unchanged")]
    #[test_case(&["a"], &["a", "b"], 1..1, 1..2 ; "append")]
    #[test_case(&["a", "b", "c"], &["a", "x", "c"], 1..2, 1..2 ; "middle_rewrite")]
    #[test_case(&["a", "b"], &[], 0..2, 0..0 ; "cleared")]
    #[test_case(&["a", "a"], &["a"], 1..2, 1..1 ; "repeated_lines_shrink_once")]
    #[test_case(&["a", "b", "c", "d"], &["a", "x", "y", "d", "e"], 1..4, 1..5 ; "two_runs_in_one_patch")]
    fn changed_lines_names_only_what_changed(
        old: &[&str],
        new: &[&str],
        gone: Range<usize>,
        added: Range<usize>,
    ) {
        let (old, new) = (lines(old), lines(new));
        let changed = changed_lines(&old, &new, 0);
        assert_eq!(changed, (gone.clone(), added.clone()));

        let mut applied = old;
        applied.splice(gone, new[added].iter().cloned());
        assert_eq!(applied, new, "the change turns old into new");
    }

    #[test_case(None ; "as_it_is")]
    #[test_case(Some(LineLayout::Markdown { lines: 3, max_width: Some(80) }) ; "markdown")]
    #[test_case(Some(LineLayout::Fold { lines: 3, max_lines: 2, open_lines: Some(9), tail: true, dropped: 4 }) ; "fold")]
    #[test_case(Some(LineLayout::Row { tail: 1, flush: true }) ; "row")]
    fn styled_lines_survive_the_wire(layout: Option<LineLayout>) {
        let line = SnapshotLine {
            spans: vec![
                SnapshotSpan {
                    text: "fn".into(),
                    style: SpanStyle::Named("keyword".into()),
                },
                SnapshotSpan {
                    text: " main".into(),
                    style: SpanStyle::Inline(InlineStyle {
                        fg: Some(SpanColor::Rgb((1, 2, 3))),
                        bg: Some(SpanColor::Default(DefaultColor::Default)),
                        bold: true,
                        ..InlineStyle::default()
                    }),
                },
            ],
            layout,
        };
        assert_eq!(snapshot_line(styled_line(&line)), line);
    }

    #[test]
    fn a_style_from_a_newer_host_draws_plain() {
        let line = StyledLine {
            spans: vec![StyledSpan {
                text: "x".into(),
                style: WireStyle::Unknown(json!({ "type": "_sh.maki/sparkle" })),
            }],
            layout: Some(WireLayout::Unknown(json!({ "type": "_sh.maki/ruby" }))),
        };
        assert_eq!(snapshot_line(line), SnapshotLine::plain("x".into()));
    }
}
