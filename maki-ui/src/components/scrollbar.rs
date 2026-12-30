use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::Frame;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget};

use crate::theme;

pub const SCROLLBAR_THUMB: &str = "\u{2590}";
/// ListPicker paints highlighted rows across the scrollbar column, so the thumb
/// keeps its own bg instead of picking up the row background. The window's
/// colors keep the thumb on the theme bg; Reset showed the terminal's.
fn thumb_style() -> Style {
    theme::current().scrollbar_thumb
}

static ENABLED: AtomicBool = AtomicBool::new(true);

thread_local! {
    /// Scrollbars are drawn deep inside components that have no way to hand
    /// anything back, so they report here. Outside `Thumbs::record` it stays
    /// empty and nothing is kept.
    static RECORDING: RefCell<Option<Thumbs>> = const { RefCell::new(None) };
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Lets a caller skip counting rows it would only hand to a scrollbar nobody
/// draws. Worth asking when the count is not already lying around.
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The component that drew a scrollbar, named down to the window or picker, so
/// a drag scrolls exactly what it grabbed and not whatever else is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScrollOwner {
    Messages,
    Input,
    Btw,
    Help,
    Usage,
    Search,
    Float(u32),
    FilePicker,
    SessionPicker,
    TaskPicker,
    RewindPicker,
    ThemePicker,
    ModelPicker,
    LoginPicker,
    McpPicker,
    Permissions,
    /// See `form_window`.
    Form,
}

/// One scrollbar painted this frame, kept so the mouse on its thumb can turn a
/// screen row into a scroll offset.
#[derive(Debug, Clone)]
pub struct ScrollTarget {
    pub owner: ScrollOwner,
    pub area: Rect,
    max_scroll: u32,
    thumb_top: u16,
    thumb_bottom: u16,
}

impl ScrollTarget {
    /// The offset that puts the top of the thumb on {row}, holding the spot the
    /// pointer grabbed it by: the thumb travels over the track minus its own
    /// length, so a tall thumb moves the content a little, not half a screen.
    pub fn position_at_row(&self, row: u16, grab: u16) -> u32 {
        let thumb_len = self.thumb_len();
        let last_top = self.area.bottom().saturating_sub(thumb_len);
        let top = row.saturating_sub(grab).clamp(self.area.y, last_top);
        let travel = u32::from(self.area.height.saturating_sub(thumb_len)).max(1);
        u32::from(top - self.area.y) * self.max_scroll / travel
    }

    pub fn grab_offset(&self, row: u16) -> u16 {
        row.saturating_sub(self.thumb_top)
    }

    pub fn holds_thumb(&self, row: u16) -> bool {
        (self.thumb_top..=self.thumb_bottom).contains(&row)
    }

    fn thumb_len(&self) -> u16 {
        self.thumb_bottom - self.thumb_top + 1
    }
}

/// A thumb is painted on the last column of its content, often right on top
/// of text. Selection copies text straight off the frame, so it would grab the
/// thumb glyph and lose the letter under it. Each painted thumb keeps the cell
/// it hid, so the copy can get that letter back.
#[derive(Debug, Default)]
pub struct Thumbs {
    covered: HashMap<Position, Cell>,
    targets: Vec<ScrollTarget>,
}

impl Thumbs {
    pub fn record<R>(draw: impl FnOnce() -> R) -> (R, Self) {
        RECORDING.set(Some(Self::default()));
        let drawn = draw();
        (drawn, RECORDING.take().unwrap_or_default())
    }

    pub fn covers(&self, buf: &Buffer, pos: Position) -> bool {
        buf.cell(pos).is_some_and(|cell| self.shows(cell, pos))
    }

    /// The scrollbars whose thumb is still in the final frame. A popup drawn
    /// over one hides it from the mouse the way it hides it from the eye.
    pub fn visible_targets(&self, buf: &Buffer) -> impl Iterator<Item = &ScrollTarget> {
        self.targets.iter().filter(|t| {
            (t.thumb_top..=t.thumb_bottom).any(|row| self.covers(buf, Position::new(t.area.x, row)))
        })
    }

    /// The frame as if no thumb was drawn, which is what a copy should read.
    pub fn uncovered(&self, buf: &Buffer) -> Buffer {
        let mut out = buf.clone();
        for (&pos, beneath) in &self.covered {
            if self.covers(buf, pos) {
                out[pos] = beneath.clone();
            }
        }
        out
    }

    /// Something drawn later, like a popup, can paint over a thumb. Then its
    /// text is what the user sees, and checking the glyph catches that.
    fn shows(&self, cell: &Cell, pos: Position) -> bool {
        cell.symbol() == SCROLLBAR_THUMB && self.covered.contains_key(&pos)
    }

    /// Call before painting the thumb. When two scrollbars hit the same cell,
    /// the first one already saved the real content, so we keep that.
    fn cover(&mut self, cell: &Cell, pos: Position) {
        if !self.shows(cell, pos) {
            self.covered.insert(pos, cell.clone());
        }
    }
}

pub fn render_vertical_scrollbar(
    frame: &mut Frame,
    area: Rect,
    owner: ScrollOwner,
    content_len: u32,
    position: u32,
) {
    if !is_enabled() {
        return;
    }
    let Some(column) = area.columns().next_back() else {
        return;
    };
    let max_scroll = content_len.saturating_sub(u32::from(area.height));
    let mut state = ScrollbarState::default()
        .content_length(max_scroll as usize + 1)
        .position(position as usize);

    // ratatui works out where the thumb goes on a blank scratch column. Then
    // we paint it ourselves, so we can save each cell before it gets covered.
    let mut probe = Buffer::empty(column);
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .thumb_symbol(SCROLLBAR_THUMB)
        .track_symbol(None)
        .begin_symbol(None)
        .end_symbol(None)
        .render(column, &mut probe, &mut state);

    let thumb = column
        .positions()
        .filter(|&pos| probe[pos].symbol() == SCROLLBAR_THUMB);
    let buf = frame.buffer_mut();
    RECORDING.with_borrow_mut(|recording| {
        let mut thumb_top = None;
        let mut thumb_bottom = 0;
        for pos in thumb {
            let Some(cell) = buf.cell_mut(pos) else {
                continue;
            };
            thumb_top.get_or_insert(pos.y);
            thumb_bottom = pos.y;
            if let Some(thumbs) = recording.as_mut() {
                thumbs.cover(cell, pos);
            }
            cell.set_symbol(SCROLLBAR_THUMB).set_style(thumb_style());
        }
        if let (Some(thumbs), Some(thumb_top)) = (recording.as_mut(), thumb_top)
            && max_scroll > 0
        {
            thumbs.targets.push(ScrollTarget {
                owner,
                area: column,
                max_scroll,
                thumb_top,
                thumb_bottom,
            });
        }
    });
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::ops::RangeInclusive;

    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::{Position, Rect};
    use ratatui::{Frame, Terminal};

    use super::{ScrollOwner, ScrollTarget, Thumbs, render_vertical_scrollbar};

    const CONTENT_SCREENS: u32 = 4;

    pub(crate) fn target(
        owner: ScrollOwner,
        area: Rect,
        max_scroll: u32,
        thumb: RangeInclusive<u16>,
    ) -> ScrollTarget {
        ScrollTarget {
            owner,
            area,
            max_scroll,
            thumb_top: *thumb.start(),
            thumb_bottom: *thumb.end(),
        }
    }

    pub(crate) fn render_scrollbar(frame: &mut Frame) {
        let area = frame.area();
        render_vertical_scrollbar(
            frame,
            area,
            ScrollOwner::Messages,
            u32::from(area.height) * CONTENT_SCREENS,
            0,
        );
    }

    pub(crate) fn thumb_cells(buf: &Buffer, thumbs: &Thumbs) -> Vec<Position> {
        buf.area
            .positions()
            .filter(|&pos| thumbs.covers(buf, pos))
            .collect()
    }

    /// Panics if no thumb got painted, so a test can't pass just because there
    /// was nothing to check.
    pub(crate) fn draw_recorded(content: Buffer, scrollbars: usize) -> (Buffer, Thumbs) {
        let area = content.area;
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let (_, thumbs) = Thumbs::record(|| {
            terminal
                .draw(|frame| {
                    *frame.buffer_mut() = content;
                    for _ in 0..scrollbars {
                        render_scrollbar(frame);
                    }
                })
                .unwrap()
        });
        let buf = terminal.backend().buffer().clone();
        assert!(!thumb_cells(&buf, &thumbs).is_empty(), "no thumb painted");
        (buf, thumbs)
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::test_support::{draw_recorded, thumb_cells};
    use super::*;

    const WIDTH: u16 = 4;
    const HEIGHT: u16 = 10;
    const FILL: &str = "x";

    fn filled(symbol: &'static str) -> Buffer {
        Buffer::filled(Rect::new(0, 0, WIDTH, HEIGHT), Cell::new(symbol))
    }

    /// Here the content itself is full of thumb glyphs, so only the recording
    /// can tell which ones the scrollbar painted. The plain run shows where
    /// ratatui puts the thumb.
    #[test]
    fn only_painted_thumbs_count() {
        let (plain, _) = draw_recorded(filled(FILL), 1);
        let painted: Vec<Position> = plain
            .area
            .positions()
            .filter(|&pos| plain[pos].symbol() == SCROLLBAR_THUMB)
            .collect();
        let (buf, thumbs) = draw_recorded(filled(SCROLLBAR_THUMB), 1);
        assert_eq!(thumb_cells(&buf, &thumbs), painted);
    }

    #[test]
    fn text_drawn_over_a_thumb_wins() {
        let (mut buf, thumbs) = draw_recorded(filled(SCROLLBAR_THUMB), 1);
        let cells = thumb_cells(&buf, &thumbs);
        let pos = cells[0];
        buf[pos].set_symbol(FILL);
        assert!(!thumbs.covers(&buf, pos));
        assert_eq!(thumbs.uncovered(&buf)[pos].symbol(), FILL);
        for pos in cells {
            buf[pos].set_symbol(FILL);
        }
        assert_eq!(
            thumbs.visible_targets(&buf).count(),
            0,
            "a thumb nobody can see takes no click"
        );
    }

    #[test]
    fn stacked_thumbs_uncover_to_the_content_beneath() {
        let (buf, thumbs) = draw_recorded(filled(FILL), 2);
        assert_eq!(thumbs.uncovered(&buf), filled(FILL));
    }

    const TRACK: Rect = Rect {
        x: 0,
        y: 2,
        width: 1,
        height: 10,
    };
    const MAX_SCROLL: u32 = 90;
    const MID_SCROLL: u32 = 51;
    const GRABBED_AT: u16 = 1;

    fn target() -> ScrollTarget {
        ScrollTarget {
            owner: ScrollOwner::Messages,
            area: TRACK,
            max_scroll: MAX_SCROLL,
            thumb_top: 4,
            thumb_bottom: 6,
        }
    }

    #[test]
    fn thumb_rows_map_to_scroll_positions() {
        let track = target();
        assert_eq!(track.position_at_row(TRACK.y, 0), 0);
        assert_eq!(track.position_at_row(TRACK.bottom() - 1, 0), MAX_SCROLL);
        assert_eq!(track.position_at_row(6, 0), MID_SCROLL);
    }

    #[test]
    fn grabbing_lower_on_the_thumb_keeps_that_row_under_the_pointer() {
        let track = target();
        assert_eq!(
            track.position_at_row(5, GRABBED_AT),
            25,
            "the thumb top stays where the grab left it, instead of jumping to the row"
        );
    }

    #[test]
    fn rows_outside_the_track_clamp_to_its_ends() {
        let track = target();
        assert_eq!(track.position_at_row(0, 0), 0);
        assert_eq!(track.position_at_row(u16::MAX, 0), MAX_SCROLL);
    }

    #[test_case(3, false ; "above")]
    #[test_case(4, true ; "top")]
    #[test_case(6, true ; "bottom")]
    #[test_case(7, false ; "below")]
    fn only_thumb_rows_hold_the_thumb(row: u16, held: bool) {
        assert_eq!(target().holds_thumb(row), held);
    }
}
