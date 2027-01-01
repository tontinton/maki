//! Keys a list brings of its own, as the pickers of plugins do, with what they ask before they
//! act. The native pickers go through [`ListPicker::handle_key`] and have none of this.

use crossterm::event::{KeyCode, KeyEvent};

use super::filter::Filter;
use super::{Key, ListPicker, PickDid, PickerItem, Then};
use crate::components::Overlay;
use crate::components::keybindings::key;
use crate::text_buffer::{EditResult, TextBuffer};

/// One that asks something needs a row to ask it about.
#[derive(Clone)]
pub struct PickKey {
    pub key: Key,
    pub then: Then,
    /// Asked on every row that has no question of its own. The same key again is the yes.
    pub confirm: Option<String>,
    /// Stands before a field with the label of the row to edit, in place of the filter line.
    pub prompt: Option<String>,
}

impl PickKey {
    /// Enter picks, unless the list binds it.
    fn built_in(key: Key) -> Option<Self> {
        let is_enter = key.code() == KeyCode::Enter && key.modifiers().is_empty();
        is_enter.then_some(Self {
            key,
            then: Then::Pick,
            confirm: None,
            prompt: None,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Did {
    Consumed,
    /// The row cannot be picked, and this is why.
    Locked(String),
    /// A key acts, a [`PickDid::Key`]. The list is closed already if it closes.
    Pressed(PickDid),
    /// The user left, or the list was closed already.
    Closed,
}

pub(super) enum Asks {
    Again(Question),
    Text(Box<Prompt>),
}

#[derive(PartialEq, Eq)]
pub(super) struct Question {
    key: Key,
    pub(super) text: String,
}

pub(super) struct Prompt {
    key: Key,
    then: Then,
    pub(super) label: String,
    pub(super) text: TextBuffer,
}

impl<T: PickerItem> ListPicker<T> {
    /// {keys} win over what a key does in the list, but not over Esc and `Ctrl+C`.
    pub fn with_own_keys(mut self, keys: Vec<PickKey>) -> Self {
        self.keys = keys;
        self
    }

    /// Filters by whole words, in the label and the section.
    pub fn with_word_filter(mut self) -> Self {
        self.filter = Filter::Words;
        self
    }

    /// Whether {event} acts, or asks before it does. All others need nobody but the list.
    pub fn acts(&self, event: KeyEvent) -> bool {
        let Some(s) = &self.state else {
            return false;
        };
        if event.code == KeyCode::Esc || key::QUIT.matches(event) {
            return false;
        }
        match &s.asks {
            Some(Asks::Text(_)) => event.code == KeyCode::Enter,
            _ => self.own_key(event).is_some(),
        }
    }

    fn own_key(&self, event: KeyEvent) -> Option<PickKey> {
        let pressed = Key::from_event(event)?;
        let own = self.keys.iter().find(|own| own.key == pressed).cloned();
        own.or_else(|| PickKey::built_in(pressed))
    }

    /// [`Self::handle_key`] for a list with keys of its own. The filter line also takes the
    /// editing keys of the chat input, where the list has no use for them.
    pub fn handle_own_key(&mut self, event: KeyEvent) -> Did {
        let Some(s) = self.state.as_mut() else {
            return Did::Closed;
        };
        if key::QUIT.matches(event) {
            self.close();
            return Did::Closed;
        }
        let asked = match (s.asks.take(), event.code) {
            (None, KeyCode::Esc) => {
                self.close();
                return Did::Closed;
            }
            // It ends the question, and the list only after that.
            (Some(_), KeyCode::Esc) => return Did::Consumed,
            (Some(Asks::Text(prompt)), KeyCode::Enter) => {
                let text = prompt.text.value().to_owned();
                return self.press(prompt.key, prompt.then, Some(text));
            }
            (Some(Asks::Text(mut prompt)), _) => {
                prompt.text.handle_key(event);
                s.asks = Some(Asks::Text(prompt));
                return Did::Consumed;
            }
            (Some(Asks::Again(question)), _) => Some(question),
            (None, _) => None,
        };
        if let Some(own) = self.own_key(event) {
            return self.run(own, asked);
        }
        let Some(s) = self.state.as_mut() else {
            return Did::Closed;
        };
        if !s.navigate(event) && s.search.handle_key(event) == EditResult::Changed {
            s.update_search_and_clamp();
        }
        Did::Consumed
    }

    /// Asks what {own} has to ask, and acts when nothing is left. {asked} is the question that
    /// was on this row when the key came.
    fn run(&mut self, own: PickKey, asked: Option<Question>) -> Did {
        let Some(s) = self.state.as_mut() else {
            return Did::Closed;
        };
        let Some(idx) = s.selected_item_index() else {
            let asks = own.confirm.is_some() || own.prompt.is_some();
            return match asks || own.then == Then::Pick {
                true => Did::Consumed,
                false => self.press(own.key, own.then, None),
            };
        };
        let item = &s.items[idx];
        if own.then == Then::Pick
            && let Some(why) = item.locked()
        {
            return Did::Locked(why.to_owned());
        }
        let question = item.confirm(own.key).or(own.confirm.as_deref());
        let question = question.map(|text| Question {
            key: own.key,
            text: text.to_owned(),
        });
        // Compared with its words, since new rows can make it ask about something else.
        if question.is_some() && question != asked {
            s.asks = question.map(Asks::Again);
            return Did::Consumed;
        }
        if let Some(label) = own.prompt {
            let mut text = TextBuffer::new(item.label().to_owned());
            text.move_to_end();
            s.asks = Some(Asks::Text(Box::new(Prompt {
                key: own.key,
                then: own.then,
                label,
                text,
            })));
            return Did::Consumed;
        }
        self.press(own.key, own.then, None)
    }

    fn press(&mut self, key: Key, then: Then, text: Option<String>) -> Did {
        let Some(s) = self.state.as_ref() else {
            return Did::Closed;
        };
        let did = PickDid::Key {
            key: key.notation(),
            row: self.selected_item().and_then(T::row_id).cloned(),
            query: s.search.value().to_owned(),
            text,
        };
        if then != Then::Stay {
            self.close();
        }
        Did::Pressed(did)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Picker, RowId};
    use super::*;
    use crate::components::buffer_text;
    use crate::components::scrollbar::ScrollOwner;
    use crate::repaint::Cadence;
    use crossterm::event::KeyModifiers;
    use maki_agent::{SnapshotSpan, SpanStyle};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use test_case::test_case;

    const DELETE: &str = "<C-d>";
    const RENAME: &str = "<C-r>";
    const REFRESH: &str = "R";
    const ENTER: &str = "<CR>";
    const DELETE_AGAIN: &str = "Ctrl+D again to delete";
    const RENAME_LABEL: &str = "Rename: ";
    const NO_TRANSCRIPT: &str = "a job has no transcript to open";
    const SCREEN: (u16, u16) = (80, 12);

    #[derive(Default)]
    struct Row {
        id: Option<RowId>,
        label: String,
        icon: Vec<SnapshotSpan>,
        detail: Vec<SnapshotSpan>,
        section: Option<String>,
        section_detail: Vec<SnapshotSpan>,
        depth: u8,
        locked: Option<String>,
        confirm: Option<String>,
    }

    impl PickerItem for Row {
        fn label(&self) -> &str {
            &self.label
        }
        fn section(&self) -> Option<&str> {
            self.section.as_deref()
        }
        fn row_id(&self) -> Option<&RowId> {
            self.id.as_ref()
        }
        fn icon(&self) -> &[SnapshotSpan] {
            &self.icon
        }
        fn detail_parts(&self) -> &[SnapshotSpan] {
            &self.detail
        }
        fn section_detail(&self) -> &[SnapshotSpan] {
            &self.section_detail
        }
        fn depth(&self) -> u8 {
            self.depth
        }
        fn locked(&self) -> Option<&str> {
            self.locked.as_deref()
        }
        fn confirm(&self, key: Key) -> Option<&str> {
            self.confirm.as_deref().filter(|_| key == named(DELETE))
        }
    }

    fn named(notation: &str) -> Key {
        Key::parse(notation).unwrap()
    }

    fn id(key: &str, nth: u16) -> RowId {
        RowId {
            key: key.into(),
            nth,
        }
    }

    /// Its label is its key.
    fn row(key: &str) -> Row {
        Row {
            id: Some(id(key, 0)),
            label: key.into(),
            ..Row::default()
        }
    }

    fn rows(keys: &[&str]) -> Vec<Row> {
        keys.iter().map(|key| row(key)).collect()
    }

    fn part(text: &str, style: &str) -> SnapshotSpan {
        SnapshotSpan {
            text: text.into(),
            style: SpanStyle::Named(style.into()),
        }
    }

    fn bound(key: &str, then: Then) -> PickKey {
        PickKey {
            key: named(key),
            then,
            confirm: None,
            prompt: None,
        }
    }

    fn opened(items: Vec<Row>) -> ListPicker<Row> {
        let delete = PickKey {
            confirm: Some(DELETE_AGAIN.into()),
            ..bound(DELETE, Then::Stay)
        };
        let rename = PickKey {
            prompt: Some(RENAME_LABEL.into()),
            ..bound(RENAME, Then::Stay)
        };
        let mut picker = ListPicker::new(ScrollOwner::ModelPicker)
            .with_word_filter()
            .with_own_keys(vec![delete, rename, bound(REFRESH, Then::Close)]);
        picker.open(items, " Test ");
        picker
    }

    fn press(picker: &mut ListPicker<Row>, notation: &str) -> Did {
        picker.handle_own_key(named(notation).into())
    }

    fn pressed(key: &str, row: Option<&str>, query: &str, text: Option<&str>) -> Did {
        Did::Pressed(PickDid::Key {
            key: key.into(),
            row: row.map(|key| id(key, 0)),
            query: query.into(),
            text: text.map(str::to_owned),
        })
    }

    fn selected(picker: &ListPicker<Row>) -> Option<&RowId> {
        picker.selected_item().and_then(Row::row_id)
    }

    fn query(picker: &ListPicker<Row>) -> &str {
        picker.state.as_ref().unwrap().search.value()
    }

    fn drawn(picker: &mut ListPicker<Row>) -> String {
        let mut terminal = Terminal::new(TestBackend::new(SCREEN.0, SCREEN.1)).unwrap();
        terminal.draw(|f| _ = picker.view(f, f.area())).unwrap();
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn new_rows_keep_the_query_and_the_cursor_on_its_key() {
        let mut picker = opened(rows(&["a1", "b", "a2", "a3"]));
        picker.handle_paste("a");
        press(&mut picker, "<Down>");
        assert_eq!(selected(&picker), Some(&id("a2", 0)));

        picker.replace_items(rows(&["a0", "a1", "c", "a3", "a2"]));

        assert_eq!(query(&picker), "a");
        assert_eq!(selected(&picker), Some(&id("a2", 0)));
    }

    #[test_case(&["a", "c"], "c" ; "the_next_row_takes_its_place")]
    #[test_case(&["a"], "a"      ; "the_last_row_when_none_follows")]
    fn the_cursor_stays_in_place_when_its_row_goes(left: &[&str], expected: &str) {
        let mut picker = opened(rows(&["a", "b", "c"]));
        press(&mut picker, "<Down>");
        picker.replace_items(rows(left));
        assert_eq!(selected(&picker), Some(&id(expected, 0)));
    }

    #[test_case(2, 1 ; "the_same_of_the_two")]
    #[test_case(1, 0 ; "the_other_one_when_it_is_gone")]
    fn a_key_on_two_rows_keeps_the_cursor(count: u16, expected: u16) {
        let twice = |count: u16| -> Vec<Row> {
            let note = |nth| Row {
                id: Some(id("note", nth)),
                ..row("note")
            };
            rows(&["a"])
                .into_iter()
                .chain((0..count).map(note))
                .collect()
        };
        let mut picker = opened(twice(2));
        press(&mut picker, "<Up>");
        picker.replace_items(twice(count));
        assert_eq!(selected(&picker), Some(&id("note", expected)));
    }

    #[test]
    fn a_second_press_acts_on_its_row() {
        let mut picker = opened(rows(&["a", "b"]));
        assert_eq!(press(&mut picker, DELETE), Did::Consumed);
        assert!(drawn(&mut picker).contains(DELETE_AGAIN));

        picker.replace_items(rows(&["new", "a", "b"]));

        assert_eq!(
            press(&mut picker, DELETE),
            pressed(DELETE, Some("a"), "", None)
        );
        assert!(!drawn(&mut picker).contains(DELETE_AGAIN));
        assert!(picker.is_open());
    }

    #[test_case(|p: &mut ListPicker<Row>| p.replace_items(rows(&["b", "c"])) ; "its_row_goes")]
    #[test_case(|p: &mut ListPicker<Row>| { press(p, "<Down>"); }              ; "the_cursor_moves")]
    #[test_case(|p: &mut ListPicker<Row>| p.handle_paste("b")                ; "the_filter_changes")]
    #[test_case(|p: &mut ListPicker<Row>| p.select(1)                        ; "another_row_is_selected")]
    #[test_case(|p: &mut ListPicker<Row>| { press(p, "<Esc>"); }               ; "esc")]
    fn a_second_press_never_hits_a_neighbour(between: fn(&mut ListPicker<Row>)) {
        let mut picker = opened(rows(&["a", "b", "c"]));
        press(&mut picker, DELETE);

        between(&mut picker);

        assert!(!drawn(&mut picker).contains(DELETE_AGAIN));
        assert_eq!(press(&mut picker, DELETE), Did::Consumed);
        assert!(drawn(&mut picker).contains(DELETE_AGAIN), "it asks anew");
    }

    #[test]
    fn a_row_that_asks_something_else_now_asks_again() {
        const STOP_ONE: &str = "stop one task";
        const STOP_TWO: &str = "stop two tasks";
        let asking = |question: &str| Row {
            confirm: Some(question.into()),
            ..row("a")
        };
        let mut picker = opened(vec![asking(STOP_ONE)]);
        press(&mut picker, DELETE);
        assert!(drawn(&mut picker).contains(STOP_ONE));

        picker.replace_items(vec![asking(STOP_TWO)]);

        assert_eq!(press(&mut picker, DELETE), Did::Consumed);
        assert!(drawn(&mut picker).contains(STOP_TWO));
        assert_eq!(
            press(&mut picker, DELETE),
            pressed(DELETE, Some("a"), "", None)
        );
    }

    #[test]
    fn a_prompt_edits_the_label_and_leaves_the_filter() {
        let mut picker = opened(rows(&["old", "older"]));
        picker.handle_paste("ol");
        assert_eq!(press(&mut picker, RENAME), Did::Consumed);
        assert!(drawn(&mut picker).contains(&format!("{RENAME_LABEL}old")));

        // Bound to close the list, but here it is a letter.
        press(&mut picker, REFRESH);
        picker.handle_paste("!");
        picker.replace_items(rows(&["older", "old"]));

        assert_eq!(
            press(&mut picker, ENTER),
            pressed(RENAME, Some("old"), "ol", Some("oldR!"))
        );
        assert!(picker.is_open());
        assert!(!drawn(&mut picker).contains(RENAME_LABEL));
    }

    #[test]
    fn a_prompt_ends_when_its_row_goes() {
        let mut picker = opened(rows(&["a", "b"]));
        press(&mut picker, RENAME);
        picker.replace_items(rows(&["b"]));
        assert!(!drawn(&mut picker).contains(RENAME_LABEL));
        assert_eq!(
            press(&mut picker, ENTER),
            pressed(ENTER, Some("b"), "", None)
        );
    }

    #[test_case(DELETE ; "question")]
    #[test_case(RENAME ; "prompt")]
    fn esc_ends_what_is_asked_before_the_list(asks: &str) {
        let mut picker = opened(rows(&["a"]));
        press(&mut picker, asks);
        assert_eq!(press(&mut picker, "<Esc>"), Did::Consumed);
        assert!(picker.is_open());
        assert_eq!(press(&mut picker, "<Esc>"), Did::Closed);
        assert!(!picker.is_open());
    }

    #[test]
    fn ctrl_c_closes_through_a_prompt() {
        let mut picker = opened(rows(&["a"]));
        press(&mut picker, RENAME);
        assert_eq!(press(&mut picker, "<C-c>"), Did::Closed);
        assert!(!picker.is_open());
    }

    #[test]
    fn a_locked_row_says_why_and_stays() {
        let mut picker = opened(vec![Row {
            locked: Some(NO_TRANSCRIPT.into()),
            ..row("job")
        }]);
        let locked = Did::Locked(NO_TRANSCRIPT.into());
        assert_eq!(press(&mut picker, ENTER), locked);
        assert!(picker.is_open());
        assert_eq!(
            press(&mut picker, REFRESH),
            pressed(REFRESH, Some("job"), "", None),
            "only picking is locked"
        );
    }

    #[test_case(ENTER, false   ; "nothing_to_pick")]
    #[test_case(DELETE, false  ; "nothing_to_confirm")]
    #[test_case(RENAME, false  ; "nothing_to_edit")]
    #[test_case(REFRESH, true  ; "a_key_of_the_list_needs_no_row")]
    fn keys_without_a_row(key: &str, acts: bool) {
        let mut picker = opened(Vec::new());
        let expected = match acts {
            true => pressed(key, None, "", None),
            false => Did::Consumed,
        };
        assert_eq!(press(&mut picker, key), expected);
        assert_eq!(picker.is_open(), !acts);
    }

    #[test_case(KeyCode::Char('a'), KeyModifiers::CONTROL, "!one two" ; "line_start")]
    #[test_case(KeyCode::Left, KeyModifiers::ALT, "one !two"          ; "word_left")]
    #[test_case(KeyCode::Left, KeyModifiers::CONTROL, "one !two"      ; "word_left_by_ctrl")]
    fn the_filter_line_moves_like_the_chat_input(
        code: KeyCode,
        modifiers: KeyModifiers,
        expected: &str,
    ) {
        let mut picker = opened(rows(&["a"]));
        picker.handle_paste("one two");
        picker.handle_own_key(KeyEvent::new(code, modifiers));
        press(&mut picker, "!");
        assert_eq!(query(&picker), expected);
    }

    #[test]
    fn the_end_of_the_filter_line_can_go() {
        let mut picker = opened(rows(&["one", "two"]));
        picker.handle_paste("one two");
        assert_eq!(selected(&picker), None);
        for notation in ["<C-a>", "<M-f>", "<C-k>"] {
            press(&mut picker, notation);
        }
        assert_eq!(query(&picker), "one");
        assert_eq!(selected(&picker), Some(&id("one", 0)));

        press(&mut picker, "<C-a>");
        press(&mut picker, "<C-e>");
        press(&mut picker, "!");
        assert_eq!(query(&picker), "one!");
    }

    #[test]
    fn typing_puts_the_cursor_on_the_first_match() {
        let child = Row {
            depth: 1,
            ..row("child")
        };
        let mut picker = opened(vec![row("other"), row("parent"), child, row("child two")]);
        press(&mut picker, "<Up>");
        picker.handle_paste("child");
        assert_eq!(selected(&picker), Some(&id("child", 0)));
        assert!(drawn(&mut picker).contains("parent"));
    }

    #[test]
    fn a_row_draws_its_parts_in_order() {
        let mut picker = opened(vec![Row {
            icon: vec![part("\u{25c6} ", "warning")],
            detail: vec![part("$0.10", "dim"), part("  task", "accent")],
            section: Some("Running".into()),
            section_detail: vec![part("2 of 3", "dim")],
            depth: 1,
            ..row("build")
        }]);
        let screen = drawn(&mut picker);
        assert!(screen.contains("    \u{25c6} build "), "{screen}");
        assert!(screen.contains(" $0.10  task "), "{screen}");
        assert!(screen.contains("  Running "), "{screen}");
        assert!(screen.contains(" 2 of 3 "), "{screen}");
    }

    #[test_case("<CR>", None => true          ; "enter")]
    #[test_case(DELETE, None => true          ; "a_key_of_the_list")]
    #[test_case("a", None => false            ; "typing")]
    #[test_case("<Down>", None => false       ; "moving")]
    #[test_case("<Esc>", None => false        ; "leaving")]
    #[test_case(REFRESH, Some(RENAME) => false ; "a_letter_of_a_new_name")]
    #[test_case(ENTER, Some(RENAME) => true   ; "the_end_of_a_new_name")]
    fn a_key_that_acts_is_known_ahead(key: &str, asks: Option<&str>) -> bool {
        let mut picker = opened(rows(&["a"]));
        if let Some(asks) = asks {
            press(&mut picker, asks);
        }
        picker.acts(named(key).into())
    }

    /// As in a list by tags, where one file has a row for each of its own.
    #[test]
    fn rows_with_the_key_of_the_selected_one_are_tinted() {
        let twice = Row {
            id: Some(id("a", 1)),
            ..row("a again")
        };
        let mut picker = opened(vec![row("a"), row("b"), twice]);
        let mut terminal = Terminal::new(TestBackend::new(SCREEN.0, SCREEN.1)).unwrap();
        terminal.draw(|f| _ = picker.view(f, f.area())).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = buffer_text(buffer);
        let style_of = |label: &str| {
            let before = &screen[..screen.find(label).unwrap()];
            let cell = &buffer.content()[before.chars().count()];
            (cell.fg, cell.bg)
        };
        assert_ne!(style_of("a again"), style_of("b"));
    }

    #[test_case("spinner:accent", Cadence::SPINNER ; "spinning")]
    #[test_case("accent", Cadence::IDLE            ; "still")]
    fn an_icon_that_spins_keeps_the_list_painting(style: &str, cadence: Cadence) {
        let picker = opened(vec![Row {
            icon: vec![part("\u{b7} ", style)],
            ..row("a")
        }]);
        assert_eq!(picker.cadence(), cadence);
    }
}
