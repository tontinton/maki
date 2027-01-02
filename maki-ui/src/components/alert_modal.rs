use crate::components::keybindings::key;
use crate::components::modal::{BORDER, Modal, inset};
use crate::components::{Overlay, hint_line};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

const TITLE: &str = " Action Required ";
const HINTS: &[(&str, &str)] = &[("Enter/Esc", "Dismiss")];
const WRAP: Wrap = Wrap { trim: false };
const H_PAD: u16 = 2;
const WIDTH_PERCENT: u16 = 60;
const MAX_HEIGHT_PERCENT: u16 = 80;
/// What is left out, the hint and a blank row, in view however long the message is.
const FOOTER_ROWS: u16 = 3;
/// Between two notices of one message.
const NOTICE_BREAK: &str = "\n\n";

/// A message too important for a flash: it stays up until dismissed.
pub struct AlertModal {
    message: Option<String>,
}

impl AlertModal {
    pub fn new() -> Self {
        Self { message: None }
    }

    pub fn open(&mut self, message: String) {
        self.message = Some(message);
    }

    pub fn is_open(&self) -> bool {
        self.message.is_some()
    }

    pub fn close(&mut self) {
        self.message = None;
    }

    pub fn handle_key(&mut self, key_event: KeyEvent) {
        if matches!(key_event.code, KeyCode::Esc | KeyCode::Enter) || key::QUIT.matches(key_event) {
            self.close();
        }
    }

    pub fn view(&self, frame: &mut Frame, area: Rect) -> Rect {
        let Some(message) = &self.message else {
            return Rect::default();
        };
        let modal = Modal {
            title: TITLE,
            width_percent: WIDTH_PERCENT,
            min_width: 0,
            max_height_percent: MAX_HEIGHT_PERCENT,
        };
        let padded_width = modal.width(area.width).saturating_sub(BORDER + H_PAD * 2);
        let room = modal
            .max_content_height(area.height)
            .saturating_sub(FOOTER_ROWS);

        let notices: Vec<&str> = message.split(NOTICE_BREAK).collect();
        let mut lines: Vec<Line> = Vec::new();
        let mut rows = 0;
        let mut shown = 0;
        for notice in &notices {
            let mut next = lines.clone();
            next.push(Line::default());
            next.extend(notice.lines().map(Line::raw));
            let height = Paragraph::new(next.clone())
                .wrap(WRAP)
                .line_count(padded_width);
            if shown > 0 && height > usize::from(room) {
                break;
            }
            lines = next;
            rows = height;
            shown += 1;
        }
        let left_out = match notices.len() - shown {
            0 => Line::default(),
            more => Line::raw(format!("and {more} more")),
        };
        let footer = vec![left_out, hint_line(HINTS), Line::default()];

        let height = rows.min(usize::from(room)) as u16 + FOOTER_ROWS;
        let (popup, inner) = modal.render(frame, area, height);
        let split = [Constraint::Min(0), Constraint::Length(FOOTER_ROWS)];
        let [text, bottom] = Layout::vertical(split).areas(inset(inner, H_PAD));
        frame.render_widget(Paragraph::new(lines).wrap(WRAP), text);
        frame.render_widget(Paragraph::new(footer), bottom);
        popup
    }
}

impl Overlay for AlertModal {
    fn is_prompting(&self) -> bool {
        self.is_open()
    }

    fn is_open(&self) -> bool {
        self.is_open()
    }

    fn close(&mut self) {
        self.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::{buffer_text, key as key_ev};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use test_case::test_case;

    const MESSAGE: &str = "provider scripts no longer run";

    fn opened() -> AlertModal {
        let mut modal = AlertModal::new();
        modal.open(MESSAGE.to_owned());
        modal
    }

    #[test_case(key_ev(KeyCode::Esc)     ; "esc_dismisses")]
    #[test_case(key_ev(KeyCode::Enter)   ; "enter_dismisses")]
    #[test_case(key::QUIT.to_key_event() ; "ctrl_c_dismisses")]
    fn handle_key_dismisses(k: KeyEvent) {
        let mut modal = opened();
        modal.handle_key(k);
        assert!(!modal.is_open());
    }

    /// Whoever does not see the hint does not know how to go on, and whoever does not
    /// see that there is more believes that this was all.
    #[test_case("x", 1, None ; "all_of_it_fits")]
    #[test_case("x", 40, Some("more") ; "many_notices")]
    #[test_case(&"long ".repeat(400), 2, Some("and 1 more") ; "one_that_fills_the_screen")]
    fn a_long_message_hides_neither_the_hint_nor_that_there_is_more(
        notice: &str,
        count: usize,
        more: Option<&str>,
    ) {
        let mut modal = AlertModal::new();
        modal.open(vec![notice; count].join(NOTICE_BREAK));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                modal.view(frame, frame.area());
            })
            .unwrap();

        let screen = buffer_text(terminal.backend().buffer());
        assert!(screen.contains("Dismiss"), "{screen}");
        assert!(screen.contains(notice.split(' ').next().unwrap()));
        assert_eq!(screen.contains("more"), more.is_some(), "{screen}");
        assert!(screen.contains(more.unwrap_or_default()), "{screen}");
    }

    #[test]
    fn other_keys_keep_it_open() {
        let mut modal = opened();
        modal.handle_key(key_ev(KeyCode::Char('a')));
        assert!(modal.is_open());
    }
}
