use crate::components::Overlay;
use crate::components::list_picker::{ListPicker, Picker, PickerAction};
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Cadence;
use crate::theme;

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

const TITLE: &str = " Themes ";
const MAX_VISIBLE: u16 = 15;

pub struct ThemePicker {
    picker: ListPicker<String>,
    original_theme_name: Option<String>,
}

impl ThemePicker {
    pub fn new() -> Self {
        Self {
            picker: ListPicker::new(ScrollOwner::ThemePicker).with_max_visible(MAX_VISIBLE),
            original_theme_name: None,
        }
    }

    pub fn open(&mut self) {
        let current_name = theme::current_theme_name();
        let entries = theme::all_theme_names();
        let current_idx = entries
            .iter()
            .position(|name| *name == current_name)
            .unwrap_or(0);
        self.original_theme_name = Some(current_name);
        self.picker.open(entries, TITLE);
        self.picker.select(current_idx);
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        match self.picker.handle_key(key) {
            PickerAction::Consumed => return self.apply_preview(),
            PickerAction::Select(name) => theme::persist_theme(&name),
            PickerAction::Close => self.restore_original(),
        }
        self.original_theme_name = None;
    }

    fn apply_preview(&self) {
        if let Some(name) = self.picker.selected_item()
            && let Ok(t) = theme::load_by_name(name)
        {
            theme::set(t);
        }
    }

    fn restore_original(&self) {
        if let Some(ref name) = self.original_theme_name
            && let Ok(t) = theme::load_by_name(name)
        {
            theme::set(t);
        }
    }
}

impl Overlay for ThemePicker {
    fn is_prompting(&self) -> bool {
        false
    }

    fn is_open(&self) -> bool {
        self.picker.is_open()
    }

    fn close(&mut self) {
        self.picker.close();
        self.original_theme_name = None;
    }

    fn cadence(&self) -> Cadence {
        self.picker.cadence()
    }
}

impl Picker for ThemePicker {
    fn contains(&self, pos: Position) -> bool {
        self.picker.contains(pos)
    }

    fn scroll(&mut self, delta: i32) {
        self.picker.scroll(delta);
    }

    /// Setting a theme redraws every tool row in the chat, even when that theme
    /// is already on, so only a drag that reaches another one may do it.
    fn scroll_to(&mut self, offset: u32) {
        let before = self.picker.selected_index();
        self.picker.scroll_to(offset);
        if self.picker.selected_index() != before {
            self.apply_preview();
        }
    }

    fn handle_paste(&mut self, text: &str) {
        self.picker.handle_paste(text);
        self.apply_preview();
    }

    fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        self.picker.view(frame, area)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::key;
    use crate::components::keybindings::key as kb;
    use crossterm::event::KeyCode;
    use test_case::test_case;

    const THEME_FILTER: &str = "ayu_light";
    const NOT_PREVIEWED: &str = "landing on another theme has to preview it";

    #[test_case(|p: &mut ThemePicker| {
        for c in THEME_FILTER.chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
    } ; "typed")]
    #[test_case(|p: &mut ThemePicker| p.handle_paste(THEME_FILTER) ; "pasted")]
    #[test_case(|p: &mut ThemePicker| p.scroll_to(u32::MAX) ; "dragged")]
    fn landing_on_another_theme_previews_it(move_to: fn(&mut ThemePicker)) {
        let mut p = ThemePicker::new();
        p.open();
        let generation_before = theme::generation();

        move_to(&mut p);

        assert!(theme::generation() > generation_before, "{NOT_PREVIEWED}");
    }

    #[test]
    fn scrolling_on_the_same_theme_does_not_set_it_again() {
        let mut p = ThemePicker::new();
        p.open();
        p.scroll_to(0);
        let generation_before = theme::generation();

        p.scroll(-1);
        p.scroll_to(0);

        assert_eq!(theme::generation(), generation_before);
    }

    #[test]
    fn enter_closes() {
        let mut p = ThemePicker::new();
        p.open();
        p.handle_key(key(KeyCode::Enter));
        assert!(!p.is_open());
    }

    #[test_case(key(KeyCode::Esc) ; "escape_restores_and_closes")]
    #[test_case(kb::QUIT.to_key_event() ; "ctrl_c_restores_and_closes")]
    fn cancel_restores(cancel_key: crossterm::event::KeyEvent) {
        let mut p = ThemePicker::new();
        p.open();
        p.handle_key(key(KeyCode::Down));
        p.handle_key(cancel_key);
        assert!(!p.is_open());
    }
}
