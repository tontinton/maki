//! The rows of a form that may be taller than the screen: some stay pinned to
//! its top and bottom, the rest scrolls. Drawn like the split a Lua form opens.

use std::mem;
use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_segmentation::UnicodeSegmentation;

use crate::components::form::render_form;
use crate::components::scrollbar::{ScrollOwner, render_vertical_scrollbar};
use crate::components::{Caret, hint_footer, painted_caret, painted_width};
use crate::theme;

const BORDER_ROWS: u16 = 2;
const MAX_HEIGHT_PERCENT: u32 = 75;

pub(crate) struct FormRows {
    /// Already wrapped, a row that is still too wide is cut.
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) pinned_top: usize,
    pub(crate) pinned_bottom: usize,
    /// The rows [`FormWindow::follow_focus`] brings into view.
    pub(crate) focus: Range<usize>,
    pub(crate) caret: Option<(usize, Caret)>,
}

impl FormRows {
    /// The rows a form takes of a screen with {screen_rows}, borders included.
    pub(crate) fn height(&self, screen_rows: u16) -> u16 {
        let max = u32::from(screen_rows) * MAX_HEIGHT_PERCENT / 100;
        let wanted = u32::try_from(self.lines.len())
            .unwrap_or(u32::MAX)
            .saturating_add(BORDER_ROWS.into());
        u16::try_from(wanted.min(max)).unwrap_or(u16::MAX)
    }
}

#[derive(Default)]
pub(crate) struct FormWindow {
    scroll: usize,
    /// Only the next frame scrolls to the focused rows, so the wheel can leave
    /// them behind.
    follow: bool,
    /// Where the last frame drew the form, borders included.
    area: Rect,
    /// The rows of the last frame that scroll.
    viewport: u16,
}

impl FormWindow {
    pub(crate) fn follow_focus(&mut self) {
        self.follow = true;
    }

    /// A positive {delta} goes up. The next frame stops it at the end.
    pub(crate) fn scroll(&mut self, delta: i32) {
        let by = delta.unsigned_abs() as usize;
        self.scroll = if delta > 0 {
            self.scroll.saturating_sub(by)
        } else {
            self.scroll.saturating_add(by)
        };
    }

    /// Brings the row at {position} of those that scroll to the top.
    pub(crate) fn scroll_to(&mut self, position: u32) {
        self.scroll = position as usize;
    }

    pub(crate) fn page(&self) -> i32 {
        self.viewport.max(1).into()
    }

    pub(crate) fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Whether the last frame had room for more than the borders.
    pub(crate) fn shows_rows(&self) -> bool {
        !self.area.inner(Margin::new(1, 1)).is_empty()
    }

    /// Returns the cell the caret of {rows} was painted in.
    pub(crate) fn view(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        title: &str,
        hints: &[(&str, &str)],
        rows: FormRows,
    ) -> Option<Position> {
        let t = theme::current();
        let inner = render_form(&t, title, frame, area, Vec::new(), (0, 0));
        frame.render_widget(
            Block::new()
                .title_bottom(hint_footer(hints))
                .title_style(t.panel_title),
            area.inner(Margin::new(1, 0)),
        );

        // With no room left between the pinned rows, all of them scroll.
        let fits = usize::from(inner.height) > rows.pinned_top + rows.pinned_bottom;
        let (top, bottom) = if fits {
            (rows.pinned_top, rows.pinned_bottom)
        } else {
            (0, 0)
        };
        let mut head = rows.lines;
        let mut body = head.split_off(top);
        let foot = body.split_off(body.len() - bottom);
        // Pinned rows fit into {inner}, whose height is a u16.
        let [head_area, body_area, foot_area] = Layout::vertical([
            Constraint::Length(top as u16),
            Constraint::Min(0),
            Constraint::Length(bottom as u16),
        ])
        .areas(inner);

        let viewport = usize::from(body_area.height);
        let resized = self.area != area && !self.area.is_empty();
        self.area = area;
        self.viewport = body_area.height;
        let focus = rows.focus.start.saturating_sub(top)..rows.focus.end.saturating_sub(top);
        if (mem::take(&mut self.follow) || resized) && focus.end <= body.len() {
            // The first row goes last, so it wins when they do not all fit.
            for row in [focus.end.saturating_sub(1), focus.start] {
                self.scroll = self.scroll.max((row + 1).saturating_sub(viewport)).min(row);
            }
        }
        let total = body.len();
        self.scroll = self.scroll.min(total.saturating_sub(viewport));

        let visible: Vec<_> = body.into_iter().skip(self.scroll).take(viewport).collect();
        frame.render_widget(Paragraph::new(head), head_area);
        frame.render_widget(Paragraph::new(visible), body_area);
        frame.render_widget(Paragraph::new(foot), foot_area);
        if total > viewport {
            let clamped = |rows| u32::try_from(rows).unwrap_or(u32::MAX);
            render_vertical_scrollbar(
                frame,
                body_area,
                ScrollOwner::Form,
                clamped(total),
                clamped(self.scroll),
            );
        }

        let (row, caret) = rows.caret?;
        let row = row.checked_sub(top + self.scroll)?;
        painted_caret(frame.buffer_mut(), body_area, &caret, row)
    }
}

/// The cells {text} is painted in. `UnicodeWidthStr` counts some letters, like
/// an Arabic lam and alef, as one when they join, but each gets its own cell.
pub(crate) fn cells(text: &str) -> usize {
    painted_width(&[Span::raw(text)])
}

/// Adds {spans} wrapped to {width}, with {lead} before the first row and as
/// much space before the others.
pub(crate) fn push_wrapped(
    lines: &mut Vec<Line<'static>>,
    lead: Vec<Span<'static>>,
    spans: &[Span<'_>],
    width: usize,
) {
    let indent = painted_width(&lead);
    let mut lead = Some(lead);
    for wrapped in wrap_spans(spans, width.saturating_sub(indent)) {
        let mut row = lead
            .take()
            .unwrap_or_else(|| vec![Span::raw(" ".repeat(indent))]);
        row.extend(wrapped);
        lines.push(Line::from(row));
    }
}

/// Breaks {spans} at spaces, and a word too long for a row inside the word.
/// Always at least one row. Rows of no width would never end, so {width} 0
/// leaves the text in one.
pub(crate) fn wrap_spans(spans: &[Span<'_>], width: usize) -> Vec<Vec<Span<'static>>> {
    let mut rows = Rows::default();
    for span in spans {
        for (nth, word) in span.content.split(' ').enumerate() {
            // A row never starts with a space.
            if nth > 0 && rows.used > 0 {
                rows.spaces += 1;
            }
            if word.is_empty() {
                continue;
            }
            let word_width = cells(word);
            if width == 0 || rows.used + rows.spaces + word_width <= width {
                rows.push_spaces(span);
                rows.push(word, word_width, span);
            } else if word_width <= width {
                rows.finish_row();
                rows.push(word, word_width, span);
            } else {
                if rows.used + rows.spaces < width {
                    rows.push_spaces(span);
                } else {
                    rows.finish_row();
                }
                for grapheme in word.graphemes(true) {
                    let taken = cells(grapheme);
                    if rows.used > 0 && rows.used + taken > width {
                        rows.finish_row();
                    }
                    rows.push(grapheme, taken, span);
                }
            }
        }
    }
    rows.finish_row();
    rows.done
}

#[derive(Default)]
struct Rows {
    done: Vec<Vec<Span<'static>>>,
    row: Vec<Span<'static>>,
    used: usize,
    /// Seen but not in the row yet, since they go when the row ends here.
    spaces: usize,
}

impl Rows {
    fn push(&mut self, text: &str, cells: usize, like: &Span) {
        match self.row.last_mut() {
            Some(last) if last.style == like.style => last.content.to_mut().push_str(text),
            _ => self.row.push(Span::styled(text.to_owned(), like.style)),
        }
        self.used += cells;
    }

    fn push_spaces(&mut self, like: &Span) {
        let spaces = mem::take(&mut self.spaces);
        if spaces > 0 {
            self.push(&" ".repeat(spaces), spaces, like);
        }
    }

    fn finish_row(&mut self) {
        self.done.push(mem::take(&mut self.row));
        (self.used, self.spaces) = (0, 0);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Style;
    use test_case::test_case;

    use super::*;

    const WIDTH: u16 = 12;
    const TITLE: &str = " T ";
    const HINTS: &[(&str, &str)] = &[("k", "do")];

    fn wrapped(text: &str, width: usize) -> Vec<String> {
        wrap_spans(&[Span::raw(text)], width)
            .iter()
            .map(|row| row.iter().map(|span| span.content.as_ref()).collect())
            .collect()
    }

    #[test_case("", 5, &[""] ; "nothing_is_one_row")]
    #[test_case("  a  b ", 5, &["a  b"] ; "outer_spaces_go")]
    #[test_case("foo bar", 5, &["foo", "bar"] ; "at_a_space")]
    #[test_case("abcdefg", 3, &["abc", "def", "g"] ; "inside_a_long_word")]
    #[test_case("see abcdefgh", 6, &["see ab", "cdefgh"] ; "a_long_word_keeps_the_space_before_it")]
    #[test_case("see abcdef", 4, &["see", "abcd", "ef"] ; "a_long_word_after_a_full_row")]
    #[test_case("你好世界", 5, &["你好", "世界"] ; "a_wide_char_is_never_split")]
    #[test_case("你好", 1, &["你", "好"] ; "a_wide_char_in_one_cell")]
    #[test_case("e\u{301}e\u{301}", 1, &["e\u{301}", "e\u{301}"] ; "an_accent_stays_with_its_letter")]
    #[test_case("لالالا", 4, &["لالا", "لا"] ; "joined_letters_have_a_cell_each")]
    #[test_case("👨‍👩‍👧👨‍👩‍👧", 3, &["👨‍👩‍👧", "👨‍👩‍👧"] ; "a_joined_emoji_is_never_split")]
    #[test_case("a b", 0, &["a b"] ; "no_width_does_not_wrap")]
    fn wrap_spans_cases(text: &str, width: usize, expected: &[&str]) {
        assert_eq!(wrapped(text, width), expected);
    }

    #[test]
    fn a_style_survives_the_break() {
        let bold = Style::new().bold();
        let rows = wrap_spans(&[Span::raw("a "), Span::styled("bb cc", bold)], 4);
        assert_eq!(
            rows,
            [
                vec![Span::raw("a"), Span::styled(" bb", bold)],
                vec![Span::styled("cc", bold)],
            ]
        );
    }

    /// Row 0 is pinned on top, row 7 at the bottom.
    fn rows(focus: Range<usize>) -> FormRows {
        FormRows {
            lines: (0..8).map(|n| Line::raw(format!("row {n}"))).collect(),
            pinned_top: 1,
            pinned_bottom: 1,
            focus,
            caret: None,
        }
    }

    /// The numbers of the rows on screen.
    fn drawn(window: &mut FormWindow, height: u16, rows: FormRows) -> String {
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, height)).unwrap();
        terminal
            .draw(|frame| {
                window.view(frame, frame.area(), TITLE, HINTS, rows);
            })
            .unwrap();
        let text = terminal.backend().to_string();
        text.chars().filter(char::is_ascii_digit).collect()
    }

    #[test_case(10, 1..2 => "01234567" ; "all_fit")]
    #[test_case(6, 1..2 => "0127" ; "focus_at_the_top")]
    #[test_case(6, 6..7 => "0567" ; "focus_at_the_end")]
    #[test_case(6, 3..6 => "0347" ; "focus_taller_than_the_window_shows_its_start")]
    #[test_case(4, 4..5 => "34" ; "pinned_rows_scroll_when_nothing_fits_between")]
    #[test_case(3, 7..8 => "7" ; "one_row")]
    #[test_case(2, 4..5 => "" ; "only_borders")]
    #[test_case(1, 4..5 => "" ; "one_line")]
    fn a_frame_shows_the_pinned_rows_and_the_focus(height: u16, focus: Range<usize>) -> String {
        let mut window = FormWindow::default();
        window.follow_focus();
        drawn(&mut window, height, rows(focus))
    }

    #[test]
    fn the_wheel_leaves_the_focus_until_a_key_or_a_resize() {
        let mut window = FormWindow::default();
        assert_eq!(drawn(&mut window, 6, rows(1..2)), "0127");
        window.scroll(-100);
        assert_eq!(drawn(&mut window, 6, rows(1..2)), "0567");
        window.scroll(1);
        assert_eq!(drawn(&mut window, 6, rows(1..2)), "0457");
        window.follow_focus();
        assert_eq!(drawn(&mut window, 6, rows(1..2)), "0127");
        window.scroll(-1);
        assert_eq!(drawn(&mut window, 5, rows(1..2)), "017");
    }

    #[test_case(8, 40 => 10 ; "as_tall_as_its_rows")]
    #[test_case(8, 10 => 7 ; "three_quarters_of_a_short_screen")]
    #[test_case(100_000, u16::MAX => 49_151 ; "more_rows_than_a_screen_can_have")]
    #[test_case(8, 0 => 0 ; "no_screen")]
    fn height_cases(lines: usize, screen_rows: u16) -> u16 {
        FormRows {
            lines: vec![Line::default(); lines],
            ..rows(0..1)
        }
        .height(screen_rows)
    }
}
