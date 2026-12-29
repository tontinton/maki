use crate::theme;

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Clear};

/// The border, in cells, on each axis.
pub const BORDER: u16 = 2;

fn percent_of(total: u16, percent: u16) -> u16 {
    (u32::from(total) * u32::from(percent) / 100) as u16
}

/// The rect inside `rect` after `pad` on each side.
pub fn inset(rect: Rect, pad: u16) -> Rect {
    Rect {
        x: rect.x + pad,
        width: rect.width.saturating_sub(pad * 2),
        ..rect
    }
}

pub struct Modal<'a> {
    pub title: &'a str,
    /// A floor, not the size: the content and `min_width` can widen the popup.
    pub width_percent: u16,
    pub min_width: u16,
    /// A ceiling, not the size: `render` shrinks the popup to the content.
    pub max_height_percent: u16,
}

impl Modal<'_> {
    pub fn width(&self, screen: u16) -> u16 {
        percent_of(screen, self.width_percent)
            .max(self.min_width)
            .min(screen)
    }

    /// The most rows of content the popup has room for.
    pub fn max_content_height(&self, screen: u16) -> u16 {
        percent_of(screen, self.max_height_percent).saturating_sub(BORDER)
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, content_height: u16) -> (Rect, Rect) {
        self.render_with_footer(frame, area, content_height, None)
    }

    /// Keybind hints go on the bottom border, like the Lua floats draw them,
    /// so they cost no content row.
    pub fn render_with_footer(
        &self,
        frame: &mut Frame,
        area: Rect,
        content_height: u16,
        footer: Option<Line<'_>>,
    ) -> (Rect, Rect) {
        let total_h = (content_height + BORDER)
            .min(percent_of(area.height, self.max_height_percent))
            .max(BORDER + 1);

        let popup = area.centered(
            Constraint::Length(self.width(area.width)),
            Constraint::Length(total_h),
        );

        frame.render_widget(Clear, popup);

        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::current().panel_border)
            .title(self.title)
            .title_style(theme::current().panel_title)
            .style(Style::new().bg(theme::current().background));
        if let Some(footer) = footer {
            block = block.title_bottom(footer);
        }

        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        (popup, inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use test_case::test_case;

    const MODAL: Modal<'static> = Modal {
        title: " Title ",
        width_percent: 50,
        min_width: 20,
        max_height_percent: 80,
    };
    const CONTENT_HEIGHT: u16 = 3;

    #[test_case(40, 11, "modal_even_margins" ; "even_margins")]
    #[test_case(41, 12, "modal_odd_margins"  ; "odd_margins")]
    fn popup_is_centred_with_its_footer_on_the_border(width: u16, height: u16, snapshot: &str) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                MODAL.render_with_footer(
                    frame,
                    frame.area(),
                    CONTENT_HEIGHT,
                    Some(Line::from(" Esc close ")),
                );
            })
            .unwrap();
        insta::assert_snapshot!(snapshot, terminal.backend());
    }
}
