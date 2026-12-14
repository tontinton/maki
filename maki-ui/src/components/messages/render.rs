use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui_image::{
    Image,
    sliced::{SignedPosition, SlicedImage, SlicedProtocol},
};

use crate::terminal_image::{ImagePicker, InlineImage, InlineProtocol};

use super::segment::Segment;

pub(super) struct RenderCursor {
    skip: u16,
    y: u16,
    bottom: u16,
    viewport: Rect,
}

impl RenderCursor {
    /// `skip` is the number of rows to drop from the first segment drawn, not
    /// a document offset.
    pub fn new(skip: u16, viewport: Rect) -> Self {
        Self {
            skip,
            y: viewport.y,
            bottom: viewport.y + viewport.height,
            viewport,
        }
    }

    pub fn past_bottom(&self) -> bool {
        self.y >= self.bottom
    }

    /// `visible` is false while an overlay covers the transcript. The encoded
    /// protocol is kept either way: releasing it here would re-decode and
    /// re-transmit every image each time a permission prompt opens and closes.
    pub fn render_image(
        &mut self,
        image: &mut InlineImage,
        picker: Option<&ImagePicker>,
        visible: bool,
        frame: &mut Frame,
    ) {
        if self.past_bottom() {
            return;
        }
        // Ask for the pixels before measuring: an image with no fallback row is
        // zero rows tall until its protocol lands, and the check below reads
        // zero rows as scrolled past, so it would never get around to asking.
        if let Some(picker) = picker.filter(|_| visible) {
            image.prepare(picker, self.viewport.width);
        }
        let height = image.height();
        if self.skip >= height {
            self.skip -= height;
            return;
        }
        let Some(protocol) = visible
            .then(|| image.protocol(self.viewport.width))
            .flatten()
        else {
            let fallback = image.fallback().map(Line::from);
            self.render(
                fallback.as_slice(),
                height,
                Style::default(),
                0,
                None,
                frame,
            );
            return;
        };
        let visible_rows = height
            .saturating_sub(self.skip)
            .min(self.bottom.saturating_sub(self.y));
        let area = Rect::new(self.viewport.x, self.y, self.viewport.width, visible_rows);
        match protocol {
            InlineProtocol::KittyVirtual(kitty) => {
                kitty.render(self.skip, area, frame.buffer_mut());
            }
            InlineProtocol::Iterm2(iterm2) => {
                iterm2.render(self.skip, area, frame.buffer_mut());
            }
            InlineProtocol::Ratatui(SlicedProtocol::Sliced(rows)) => {
                // Not `SlicedImage::new`: upstream renders `.skip(skip).take(len - drop)`
                // rows into `area`, which is `skip` rows too many when an image is
                // clipped at the top and the bottom at once, so it draws past `area`
                // into the segments below. Placing each row ourselves cannot overdraw.
                for (offset, row) in rows
                    .iter()
                    .skip(self.skip as usize)
                    .take(visible_rows as usize)
                    .enumerate()
                {
                    frame.render_widget(
                        Image::new(row),
                        Rect::new(area.x, area.y + offset as u16, area.width, 1),
                    );
                }
            }
            InlineProtocol::Ratatui(protocol) => {
                let position = SignedPosition::from((0, -(self.skip as i16)));
                frame.render_widget(SlicedImage::new(protocol, position), area);
            }
        }
        self.skip = 0;
        self.y += visible_rows;
    }

    fn render(
        &mut self,
        lines: &[Line<'static>],
        h: u16,
        base: Style,
        gutter_cols: u16,
        marker: Option<&Span<'static>>,
        frame: &mut Frame,
    ) {
        if self.skip >= h {
            self.skip -= h;
            return;
        }
        if self.y >= self.bottom {
            return;
        }
        let visible_h = h
            .saturating_sub(self.skip)
            .min(self.bottom.saturating_sub(self.y));
        let gutter_area = Rect::new(self.viewport.x, self.y, gutter_cols, visible_h);
        let seg_area = Rect::new(
            self.viewport.x + gutter_cols,
            self.y,
            self.viewport.width - gutter_cols,
            visible_h,
        );
        if gutter_cols > 0 {
            let marker = Line::from(marker.cloned().unwrap_or_default());
            frame.render_widget(Paragraph::new(marker).style(base), gutter_area);
        }
        let mut p = Paragraph::new(lines.to_vec())
            .wrap(Wrap { trim: false })
            .style(base);
        if self.skip > 0 {
            p = p.scroll((self.skip, 0));
            self.skip = 0;
        }
        frame.render_widget(p, seg_area);
        self.y += visible_h;
    }

    /// A scrolled `Paragraph` wraps every row above the viewport before it
    /// draws anything, so a tall segment used to cost its full height on every
    /// frame. Walking to the first visible row and drawing only what fits
    /// keeps the cost at one screen.
    pub fn render_segment(
        &mut self,
        seg: &Segment,
        style: Option<Style>,
        highlight: bool,
        frame: &mut Frame,
    ) {
        let h = seg.text_height(self.viewport.width);
        if self.skip >= h {
            self.skip -= h;
            return;
        }
        let mut base = style.unwrap_or_default();
        if highlight {
            base = base.add_modifier(Modifier::REVERSED);
        }
        let cols = seg.gutter_cols(self.viewport.width);
        let mut walk = seg.rows_from(self.skip, self.viewport.width);
        while self.y < self.bottom
            && let Some((lines, rows)) = walk.next_chunk(self.bottom - self.y)
        {
            // The first chunk starts at the top of the line `skip` lands in, so
            // only the rows above `skip` inside that line are left to drop.
            // `render` zeroes `skip`, so later chunks drop nothing.
            self.skip = self.skip.saturating_sub(rows.start);
            // The gutter paints from the top of what is visible, so the marker
            // only goes in while the segment's first row is on screen.
            let marker = seg
                .gutter
                .as_ref()
                .filter(|_| rows.start == 0 && self.skip == 0);
            self.render(lines, rows.end - rows.start, base, cols, marker, frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use base64::{Engine, engine::general_purpose::STANDARD};
    use color_eyre::eyre::Result;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use maki_providers::{ImageMediaType, ImageSource};
    use ratatui::{
        Terminal,
        backend::TestBackend,
        buffer::CellDiffOption,
        layout::Rect,
        text::{Line, Span},
    };
    use ratatui_image::{
        FontSize,
        picker::{Picker, ProtocolType},
    };
    use test_case::test_case;

    use super::RenderCursor;
    use crate::components::messages::segment::Segment;
    use crate::terminal_image::{ImagePicker, InlineImage};

    const VIEWPORT: Rect = Rect::new(2, 2, 4, 2);
    const IMAGE_HEIGHT: u16 = 6;
    const TOP_SKIP: u16 = 2;
    const KITTY_RESTORE_CURSOR: &str = "\x1b[u";
    const OVERDRAW: &str = "a clipped image must not paint outside the viewport";
    const BLANK_ROW: &str = "every viewport row must get some of the image";
    const WRONG_ROW: &str = "the clipped rows must be the ones the full draw put there";
    const HIDDEN_SKIP_CELL: &str = "hidden image must not leave Skip cells under an overlay";
    const HIDDEN_ESCAPE_CELL: &str = "hidden image must not emit graphics escape sequences";
    const GUTTER_VIEWPORT: Rect = Rect::new(0, 0, 8, 4);

    fn test_image_source() -> Result<ImageSource> {
        let pixels = RgbaImage::from_fn(8, 12, |_, y| Rgba([y as u8 * 20, 80, 160, 255]));
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(pixels).write_to(&mut png, ImageFormat::Png)?;
        Ok(ImageSource::new(
            ImageMediaType::Png,
            STANDARD.encode(png.into_inner()).into(),
        ))
    }

    #[test_case(ProtocolType::Iterm2; "iterm2")]
    #[test_case(ProtocolType::Kitty; "kitty")]
    #[test_case(ProtocolType::Halfblocks; "halfblocks")]
    fn image_clips_top_and_bottom(protocol: ProtocolType) -> Result<()> {
        #[allow(deprecated)]
        let mut raw_picker = Picker::from_fontsize(FontSize::new(2, 2));
        raw_picker.set_protocol_type(protocol);
        let picker = ImagePicker::from_ratatui(raw_picker);
        let mut image = InlineImage::new_prepared(test_image_source()?, &picker, VIEWPORT.width)?;
        assert_eq!(image.height(), IMAGE_HEIGHT);
        let mut terminal = Terminal::new(TestBackend::new(8, 8))?;
        let full_viewport = Rect {
            height: IMAGE_HEIGHT,
            ..VIEWPORT
        };
        let full = terminal
            .draw(|frame| {
                RenderCursor::new(0, full_viewport).render_image(
                    &mut image,
                    Some(&picker),
                    true,
                    frame,
                );
            })?
            .buffer
            .clone();
        let mut cursor = RenderCursor::new(TOP_SKIP, VIEWPORT);
        terminal.draw(|frame| {
            let before = frame.buffer_mut().clone();
            cursor.render_image(&mut image, Some(&picker), true, frame);
            let after = frame.buffer_mut();
            for y in before.area.y..before.area.bottom() {
                for x in before.area.x..before.area.right() {
                    if !VIEWPORT.contains((x, y).into()) {
                        assert_eq!(after[(x, y)], before[(x, y)], "{OVERDRAW}");
                    }
                }
            }
            for y in VIEWPORT.y..VIEWPORT.bottom() {
                assert!(
                    (VIEWPORT.x..VIEWPORT.right()).any(|x| after[(x, y)] != before[(x, y)]),
                    "{BLANK_ROW}"
                );
                for x in VIEWPORT.x..VIEWPORT.right() {
                    // Kitty packs a row into one cell and ends it by restoring
                    // the cursor to the far corner of the area it drew into, so
                    // that tail differs between a 6 row draw and a 2 row one.
                    // Everything before it describes the image.
                    if protocol == ProtocolType::Iterm2 {
                        if x == VIEWPORT.x && y == VIEWPORT.y {
                            assert!(
                                after[(x, y)]
                                    .symbol()
                                    .contains(";width=4;height=2;preserveAspectRatio=0;"),
                                "{WRONG_ROW}"
                            );
                            assert!(
                                full[(VIEWPORT.x, VIEWPORT.y)]
                                    .symbol()
                                    .contains(";width=4;height=6;preserveAspectRatio=0;"),
                                "{WRONG_ROW}"
                            );
                        } else {
                            assert_eq!(
                                after[(x, y)].diff_option,
                                CellDiffOption::Skip,
                                "{WRONG_ROW}"
                            );
                        }
                    } else if protocol == ProtocolType::Kitty && x == VIEWPORT.x {
                        assert_eq!(
                            after[(x, y)].symbol().split(KITTY_RESTORE_CURSOR).next(),
                            full[(x, y + TOP_SKIP)]
                                .symbol()
                                .split(KITTY_RESTORE_CURSOR)
                                .next(),
                            "{WRONG_ROW}"
                        );
                    } else {
                        assert_eq!(after[(x, y)], full[(x, y + TOP_SKIP)], "{WRONG_ROW}");
                    }
                }
            }
        })?;
        assert_eq!(cursor.skip, 0);
        assert_eq!(cursor.y, VIEWPORT.bottom());
        assert!(cursor.past_bottom());
        Ok(())
    }

    #[test]
    fn kitty_virtual_clips_top_and_bottom_without_skip_cells() -> Result<()> {
        let picker = ImagePicker::kitty_virtual(FontSize::new(2, 2));
        let mut image = InlineImage::new_prepared(test_image_source()?, &picker, VIEWPORT.width)?;
        assert_eq!(image.height(), IMAGE_HEIGHT);
        let mut terminal = Terminal::new(TestBackend::new(8, 8))?;
        let mut cursor = RenderCursor::new(TOP_SKIP, VIEWPORT);
        terminal.draw(|frame| {
            let before = frame.buffer_mut().clone();
            cursor.render_image(&mut image, Some(&picker), true, frame);
            let after = frame.buffer_mut();
            for y in before.area.y..before.area.bottom() {
                for x in before.area.x..before.area.right() {
                    if !VIEWPORT.contains((x, y).into()) {
                        assert_eq!(after[(x, y)], before[(x, y)], "{OVERDRAW}");
                    }
                }
            }
            for y in VIEWPORT.y..VIEWPORT.bottom() {
                for x in VIEWPORT.x..VIEWPORT.right() {
                    assert_ne!(
                        after[(x, y)].diff_option,
                        CellDiffOption::Skip,
                        "{WRONG_ROW}"
                    );
                    assert!(after[(x, y)].symbol().contains('\u{10EEEE}'), "{WRONG_ROW}");
                }
            }
        })?;
        assert_eq!(cursor.skip, 0);
        assert_eq!(cursor.y, VIEWPORT.bottom());
        assert!(cursor.past_bottom());
        Ok(())
    }

    #[test]
    fn hidden_image_keeps_height_without_emitting_skip_cells() -> Result<()> {
        #[allow(deprecated)]
        let mut raw_picker = Picker::from_fontsize(FontSize::new(2, 2));
        raw_picker.set_protocol_type(ProtocolType::Iterm2);
        let picker = ImagePicker::from_ratatui(raw_picker);
        let mut image = InlineImage::new_prepared(test_image_source()?, &picker, VIEWPORT.width)?;
        let mut terminal = Terminal::new(TestBackend::new(8, 8))?;
        let full_viewport = Rect {
            height: IMAGE_HEIGHT,
            ..VIEWPORT
        };
        let mut cursor = RenderCursor::new(0, full_viewport);
        terminal.draw(|frame| {
            cursor.render_image(&mut image, Some(&picker), false, frame);
            let buf = frame.buffer_mut();
            for y in full_viewport.y..full_viewport.bottom() {
                for x in full_viewport.x..full_viewport.right() {
                    assert_eq!(
                        buf[(x, y)].diff_option,
                        CellDiffOption::None,
                        "{HIDDEN_SKIP_CELL}"
                    );
                    assert!(
                        !buf[(x, y)].symbol().contains("1337"),
                        "{HIDDEN_ESCAPE_CELL}"
                    );
                }
            }
        })?;
        assert_eq!(cursor.y, full_viewport.bottom());
        Ok(())
    }

    #[test_case(0, &["● abcdef", "  ghijkl"] ; "first_row_carries_the_marker")]
    #[test_case(1, &["  ghijkl"] ; "no_marker_once_the_first_row_scrolls_off")]
    fn gutter_shows_the_marker_on_the_first_row_only(skip: u16, expected: &[&str]) -> Result<()> {
        let mut seg = Segment::with_lines(vec![Line::raw("abcdefghijkl")], None);
        seg.gutter = Some(Span::raw("● "));
        let mut terminal = Terminal::new(TestBackend::new(
            GUTTER_VIEWPORT.width,
            GUTTER_VIEWPORT.height,
        ))?;
        let buf = &terminal
            .draw(|frame| {
                RenderCursor::new(skip, GUTTER_VIEWPORT).render_segment(&seg, None, false, frame);
            })?
            .buffer;
        for (y, row) in expected.iter().enumerate() {
            let drawn: String = (0..GUTTER_VIEWPORT.width)
                .map(|x| buf[(x, y as u16)].symbol())
                .collect();
            assert_eq!(drawn, *row);
        }
        Ok(())
    }
}
