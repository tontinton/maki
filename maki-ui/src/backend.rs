//! Works around ratatui#2651. An emoji like `⚠️` ends in VS16 (U+FE0F), and
//! terminals don't agree on its width. Some draw it two columns wide, some
//! draw it one. ratatui's diff plays it safe and also writes the column the
//! emoji covers. The backend skips the cursor move between neighbours, so on
//! a terminal that drew the emoji two wide, that write lands one column too
//! far right and drags the rest of the row with it. A table row then reads
//! `againstt300` and its border moves.
//!
//! The fix is to write the covered columns before the emoji. Whatever comes
//! after the emoji is then never its neighbour, so the backend moves the
//! cursor there, and both kinds of terminal end up right. Upstream fixed it
//! the same way in ratatui#2686 and ratatui#2721. Drop this once a ratatui
//! release has both.

use std::io::{self, Stdout, Write};

use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::{Cell, CellWidth};
use ratatui::layout::{Position, Size};

const VS16: char = '\u{FE0F}';

pub(crate) type Tui = Terminal<Vs16SafeBackend<CrosstermBackend<Stdout>>>;

pub(crate) struct Vs16SafeBackend<B>(pub(crate) B);

impl<B: Backend> Backend for Vs16SafeBackend<B> {
    type Error = B::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut updates: Vec<_> = content.collect();
        let mut i = 0;
        while let Some(&(x, y, cell)) = updates.get(i) {
            i += 1;
            if cell.cell_width() < 2 || !cell.symbol().contains(VS16) {
                continue;
            }
            let covered_end = x.saturating_add(cell.cell_width());
            let covered = updates[i..]
                .iter()
                .take_while(|&&(cx, cy, _)| cy == y && cx < covered_end)
                .count();
            updates[i - 1..i + covered].rotate_left(1);
            i += covered;
        }
        self.0.draw(updates.into_iter())
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.0.append_lines(n)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.0.hide_cursor()
    }

    /// Never fails. A `Terminal` calls it as it drops, and panics where it cannot say on
    /// stderr that it failed, as on a terminal that was closed.
    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        let _ = self.0.show_cursor();
        Ok(())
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
    use std::io::{self, ErrorKind, Write};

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
    const NARROW_WARNING_SCREEN: &str = "⚠️  against 300 |";

    /// A terminal that was closed.
    struct Gone;

    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_closed_terminal_fails_no_drop() {
        let mut backend = Vs16SafeBackend(CrosstermBackend::new(Gone));
        assert!(backend.show_cursor().is_ok());
    }

    /// A tiny terminal for one row that draws a VS16 emoji `vs16_width`
    /// columns wide. A covered column holds "", and writing over half of a
    /// wide glyph blanks the other half, like real terminals do.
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

    #[test_case(PLAIN_ROW, 2, WARNING_ROW ; "wide_terminal_keeps_the_row_in_place")]
    #[test_case(PLAIN_ROW, 1, NARROW_WARNING_SCREEN ; "narrow_terminal_blanks_the_covered_column")]
    #[test_case(SHIFTED_WARNING_ROW, 2, WARNING_ROW ; "wide_terminal_scrolling_emoji")]
    #[test_case(SHIFTED_WARNING_ROW, 1, NARROW_WARNING_SCREEN ; "narrow_terminal_scrolling_emoji")]
    fn vs16_cluster_lands_where_the_buffer_put_it(previous: &str, vs16_width: usize, screen: &str) {
        let blank = Buffer::empty(Rect::new(0, 0, WIDTH, 1));
        let previous = Buffer::with_lines([previous]);
        let next = Buffer::with_lines([WARNING_ROW]);
        let mut bytes = Vec::new();
        let mut backend = Vs16SafeBackend(CrosstermBackend::new(&mut bytes));
        backend.draw(blank.diff(&previous).into_iter()).unwrap();
        backend.draw(previous.diff(&next).into_iter()).unwrap();
        assert_eq!(replay(&bytes, vs16_width), screen);
    }
}
