//! Works around ratatui#2651. When a wide cluster holding VS16 (U+FE0F)
//! changes, ratatui's diff also writes the column the cluster covers, and the
//! crossterm backend sends that write with no cursor move. A terminal that
//! draws the cluster two columns wide is already past that column, so the
//! rest of the run lands one column right, over cells the diff left alone: a
//! `⚠️` table row reads `againstt300` and its border shifts. A terminal that
//! draws it one column wide needs that write, or the column keeps the last
//! frame's glyph.
//!
//! So the covered columns are written first, then the cluster, and the next
//! write moves the cursor, which is right whichever width the terminal picks.
//! Upstream fixed it the same way (ratatui#2686, ratatui#2721); drop this once
//! a ratatui release carries both.

use std::io::{self, Stdout, Write};

use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::{Cell, CellWidth};
use ratatui::layout::{Position, Size};

const VS16: char = '\u{FE0F}';

pub(crate) type Tui = Terminal<Vs16SafeBackend<CrosstermBackend<Stdout>>>;

pub(crate) struct Vs16SafeBackend<B>(B);

impl<B> Vs16SafeBackend<B> {
    pub(crate) fn new(inner: B) -> Self {
        Self(inner)
    }
}

type Update<'a> = (u16, u16, &'a Cell);

fn is_vs16_cluster(cell: &Cell) -> bool {
    cell.cell_width() > 1 && cell.symbol().contains(VS16)
}

impl<B: Backend> Vs16SafeBackend<B> {
    /// Every call starts with a cursor move, so a run never trusts where the
    /// terminal left the cursor after the previous one.
    fn draw_run(&mut self, run: &[Update]) -> Result<(), B::Error> {
        if run.is_empty() {
            return Ok(());
        }
        self.0.draw(run.iter().copied())
    }
}

impl<B: Backend> Backend for Vs16SafeBackend<B> {
    type Error = B::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = Update<'a>>,
    {
        let updates: Vec<Update> = content.collect();
        let mut run_start = 0;
        let mut i = 0;
        while i < updates.len() {
            let (x, y, cell) = updates[i];
            if !is_vs16_cluster(cell) {
                i += 1;
                continue;
            }
            let covered_end = x.saturating_add(cell.cell_width());
            let covered = updates[i + 1..]
                .iter()
                .take_while(|&&(cx, cy, _)| cy == y && cx < covered_end)
                .count();
            let next_run = i + 1 + covered;
            self.draw_run(&updates[run_start..i])?;
            self.draw_run(&updates[i + 1..next_run])?;
            self.draw_run(&updates[i..=i])?;
            run_start = next_run;
            i = next_run;
        }
        self.draw_run(&updates[run_start..])
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.0.append_lines(n)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.0.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.0.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.0.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.0.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.0.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.0.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.0.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.0.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush()
    }
}

impl<W: Write> Write for Vs16SafeBackend<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.0)
    }
}

#[cfg(test)]
mod tests {
    use ratatui::backend::{Backend, CrosstermBackend};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use test_case::test_case;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    use super::{VS16, Vs16SafeBackend};

    const ESC: char = '\u{1b}';
    const CURSOR_MOVE: char = 'H';
    const WIDTH: u16 = 16;
    const WARNING_ROW: &str = "⚠️ against 300 |";
    const PLAIN_ROW: &str = "about 128 req/s|";
    const SHIFTED_WARNING_ROW: &str = "ab⚠️ against 30|";

    /// Replays what the backend wrote the way a terminal would, drawing a
    /// VS16 cluster `vs16_width` columns wide. A covered column is empty, and
    /// writing over half a wide glyph blanks the other half, like terminals do.
    fn replay(bytes: &[u8], vs16_width: usize) -> String {
        let text = String::from_utf8(bytes.to_vec()).expect("the backend writes UTF-8");
        let mut row = vec![" ".to_string(); WIDTH as usize];
        let mut col = 0;
        let mut rest = text.as_str();
        while !rest.is_empty() {
            if let Some(sequence) = rest.strip_prefix(ESC).and_then(|s| s.strip_prefix('[')) {
                let end = sequence
                    .find(|c: char| c.is_ascii_alphabetic())
                    .expect("a CSI sequence ends in a letter");
                if sequence[end..].starts_with(CURSOR_MOVE) {
                    let (_, column) = sequence[..end].split_once(';').expect("row;col");
                    col = column.parse::<usize>().expect("a column number") - 1;
                }
                rest = &sequence[end + 1..];
                continue;
            }
            let printable = rest.find(ESC).unwrap_or(rest.len());
            for grapheme in rest[..printable].graphemes(true) {
                let width = if grapheme.contains(VS16) {
                    vs16_width
                } else {
                    grapheme.width()
                };
                if row[col].is_empty() {
                    row[col - 1] = " ".into();
                }
                if let Some(next) = row.get_mut(col + width)
                    && next.is_empty()
                {
                    *next = " ".into();
                }
                row[col] = grapheme.into();
                for covered in &mut row[col + 1..col + width] {
                    covered.clear();
                }
                col += width;
            }
            rest = &rest[printable..];
        }
        row.concat()
    }

    fn row(text: &str) -> Buffer {
        Buffer::with_lines([text])
    }

    #[test_case(PLAIN_ROW, 2, "⚠️ against 300 |" ; "wide_terminal_keeps_the_row_in_place")]
    #[test_case(PLAIN_ROW, 1, "⚠️  against 300 |" ; "narrow_terminal_blanks_the_covered_column")]
    #[test_case(SHIFTED_WARNING_ROW, 2, "⚠️ against 300 |" ; "wide_terminal_scrolling_emoji")]
    #[test_case(SHIFTED_WARNING_ROW, 1, "⚠️  against 300 |" ; "narrow_terminal_scrolling_emoji")]
    fn vs16_cluster_lands_where_the_buffer_put_it(previous: &str, vs16_width: usize, screen: &str) {
        let blank = Buffer::empty(Rect::new(0, 0, WIDTH, 1));
        let previous = row(previous);
        let next = row(WARNING_ROW);
        let mut bytes = Vec::new();
        let mut backend = Vs16SafeBackend::new(CrosstermBackend::new(&mut bytes));
        backend.draw(blank.diff(&previous).into_iter()).unwrap();
        backend.draw(previous.diff(&next).into_iter()).unwrap();
        assert_eq!(replay(&bytes, vs16_width), screen);
    }
}
