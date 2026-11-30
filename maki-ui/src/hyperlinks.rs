//! OSC 8 terminal hyperlinks: after a frame is painted, the cells of a link
//! get their symbol wrapped in `ESC ] 8 ; ; url BEL glyph ESC ] 8 ; ; BEL`
//! with `CellDiffOption::ForcedWidth`, so ratatui's diff emits the escapes as
//! zero-width around the glyph and the terminal makes the text clickable.
//! Terminals without hyperlink support ignore the escapes.

use std::num::NonZeroU16;

use ratatui::buffer::{Buffer, CellDiffOption, CellWidth};

/// A link's painted cells on screen: `width` columns from `(x, y)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScreenLink {
    pub y: u16,
    pub x: u16,
    pub width: u16,
    pub url: String,
}

impl ScreenLink {
    pub(crate) fn contains(&self, row: u16, col: u16) -> bool {
        self.y == row && col >= self.x && col < self.x.saturating_add(self.width)
    }
}

/// A destination repeats in every linked cell, so oversized URLs stay plain.
const MAX_DESTINATION_BYTES: usize = 8 * 1024;
/// An autolink's label is its URL, so its escapes grow with the URL squared.
const MAX_LINK_BYTES: usize = 256 * 1024;

/// The parser only produces http/https URLs; the caps keep a pathological
/// target from flooding the output with escapes.
pub(crate) fn markable(link: &ScreenLink) -> bool {
    let url = &link.url;
    let is_http = url.starts_with("https://") || url.starts_with("http://");
    is_http
        && url.len() <= MAX_DESTINATION_BYTES
        && url.len().saturating_mul(usize::from(link.width)) <= MAX_LINK_BYTES
        && !url.chars().any(char::is_control)
}

/// Wrap every linked cell's symbol in an OSC 8 pair. `on_transcript` decides
/// whether a cell is still the transcript's to mark, so a link under an
/// overlay is left alone.
pub(crate) fn mark(
    buffer: &mut Buffer,
    links: &[ScreenLink],
    on_transcript: impl Fn(u16, u16) -> bool,
) {
    for link in links {
        if !markable(link) {
            continue;
        }
        let mut covered = 0usize;
        for x in link.x..link.x.saturating_add(link.width) {
            if covered > 0 {
                covered -= 1;
                continue;
            }
            if !on_transcript(link.y, x) {
                continue;
            }
            let Some(cell) = buffer.cell_mut((x, link.y)) else {
                continue;
            };
            if cell.diff_option != CellDiffOption::None {
                continue;
            }
            let cell_width = cell.cell_width().max(1);
            covered = usize::from(cell_width) - 1;
            let symbol = format!("\x1b]8;;{}\x07{}\x1b]8;;\x07", link.url, cell.symbol());
            cell.set_symbol(&symbol)
                .set_diff_option(CellDiffOption::ForcedWidth(
                    NonZeroU16::new(cell_width).unwrap_or(NonZeroU16::MIN),
                ));
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::{Buffer, CellDiffOption};
    use ratatui::layout::Rect;

    use super::*;

    const URL: &str = "https://example.com";
    const WRAPPED: &str = "\x1b]8;;https://example.com\x07x\x1b]8;;\x07";

    fn buffer_with_text(text: &str) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        for (i, c) in text.chars().enumerate() {
            buf[(i as u16, 0)].set_symbol(c.to_string().as_str());
        }
        buf
    }

    fn always(_: u16, _: u16) -> bool {
        true
    }

    #[test]
    fn mark_wraps_each_linked_cell_and_forces_its_width() {
        let mut buf = buffer_with_text("go x now");
        let links = vec![ScreenLink {
            y: 0,
            x: 3,
            width: 1,
            url: URL.to_owned(),
        }];
        mark(&mut buf, &links, always);
        assert_eq!(buf[(3, 0)].symbol(), WRAPPED);
        assert_eq!(
            buf[(3, 0)].diff_option,
            CellDiffOption::ForcedWidth(NonZeroU16::new(1).unwrap())
        );
        assert_eq!(buf[(0, 0)].symbol(), "g");
    }

    #[test]
    fn mark_skips_cells_off_the_transcript() {
        let mut buf = buffer_with_text("go x now");
        let links = vec![ScreenLink {
            y: 0,
            x: 3,
            width: 1,
            url: URL.to_owned(),
        }];
        mark(&mut buf, &links, |_, x| x != 3);
        assert_eq!(buf[(3, 0)].symbol(), "x");
    }

    #[test]
    fn mark_skips_non_http_and_oversized_targets() {
        let mut buf = buffer_with_text("go x now");
        let links = vec![
            ScreenLink {
                y: 0,
                x: 3,
                width: 1,
                url: "file:///etc/passwd".to_owned(),
            },
            ScreenLink {
                y: 0,
                x: 4,
                width: 1,
                url: format!("https://{}.com", "a".repeat(MAX_DESTINATION_BYTES)),
            },
        ];
        mark(&mut buf, &links, always);
        assert_eq!(buf[(3, 0)].symbol(), "x");
        assert_eq!(buf[(4, 0)].symbol(), " ");
    }

    #[test]
    fn mark_skips_wide_glyph_continuation_cells() {
        let mut buf = buffer_with_text("a東");
        buf[(3, 0)].set_symbol("b");
        let links = vec![ScreenLink {
            y: 0,
            x: 1,
            width: 2,
            url: URL.to_owned(),
        }];
        mark(&mut buf, &links, always);
        assert!(buf[(1, 0)].symbol().contains("東"));
        // The continuation cell of the wide glyph is skipped, not wrapped.
        assert_eq!(buf[(2, 0)].symbol(), " ");
    }

    #[test]
    fn screen_link_contains_tests_its_rect() {
        let link = ScreenLink {
            y: 2,
            x: 5,
            width: 3,
            url: URL.to_owned(),
        };
        assert!(link.contains(2, 5));
        assert!(link.contains(2, 7));
        assert!(!link.contains(2, 8));
        assert!(!link.contains(3, 5));
    }
}
