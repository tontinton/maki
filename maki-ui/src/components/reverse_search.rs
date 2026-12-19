use crate::components::keybindings::key;
use crate::components::{LABEL_INDENT, build_highlighted_line, pick_display_line, render_field};
use crate::text_buffer::TextBuffer;
use crate::theme;

use crossterm::event::{KeyCode, KeyEvent};
use maki_storage::input_history::InputHistory;
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

const HEIGHT: u16 = 2;
const PROMPT_PREFIX: &str = "(reverse-search) ";
const NO_MATCH: &str = "  No match";

pub enum ReverseSearchAction {
    Consumed,
    /// The selected history entry's index, for the input box to land through
    /// its history recall.
    Accept(usize),
    Closed,
}

/// Readline-style search over the input history. Typing narrows the query,
/// `Ctrl+R` walks to older matches, Enter puts the selected entry into the
/// input box, and Esc or `Ctrl+C` leaves the input as it was.
pub struct ReverseSearch {
    query: TextBuffer,
    /// History indices matching the query, newest first.
    matches: Vec<usize>,
    selected: usize,
    matcher: Matcher,
}

impl ReverseSearch {
    pub fn open(history: &InputHistory) -> Self {
        let mut search = Self {
            query: TextBuffer::new(String::new()),
            matches: Vec::new(),
            selected: 0,
            matcher: Matcher::new(Config::DEFAULT),
        };
        search.rematch(history);
        search
    }

    pub fn handle_key(&mut self, key: KeyEvent, history: &InputHistory) -> ReverseSearchAction {
        match key.code {
            KeyCode::Esc => ReverseSearchAction::Closed,
            KeyCode::Enter => match self.matches.get(self.selected) {
                Some(&index) => ReverseSearchAction::Accept(index),
                None => ReverseSearchAction::Consumed,
            },
            _ => {
                if key::QUIT.matches(key) {
                    return ReverseSearchAction::Closed;
                }
                if key::REVERSE_SEARCH.matches(key) {
                    if !self.matches.is_empty() {
                        self.selected = (self.selected + 1) % self.matches.len();
                    }
                } else {
                    self.query.handle_key(key);
                    self.rematch(history);
                }
                ReverseSearchAction::Consumed
            }
        }
    }

    pub fn handle_paste(&mut self, text: &str, history: &InputHistory) {
        self.query.insert_text(text);
        self.rematch(history);
    }

    fn rematch(&mut self, history: &InputHistory) {
        let query = self.query.value();
        let atom = Self::atom(query);
        self.matches = (0..history.len())
            .rev()
            .filter(|&index| {
                let Some(entry) = history.get(index) else {
                    return false;
                };
                if query.trim().is_empty() {
                    return true;
                }
                let mut buf = Vec::new();
                let mut indices = Vec::new();
                let haystack = Utf32Str::new(entry, &mut buf);
                atom.indices(haystack, &mut self.matcher, &mut indices)
                    .is_some()
            })
            .collect();
        self.selected = 0;
    }

    fn atom(query: &str) -> Atom {
        Atom::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Substring,
            false,
        )
    }

    pub fn view(
        &mut self,
        frame: &mut Frame,
        input_area: Rect,
        history: &InputHistory,
    ) -> Option<Position> {
        if input_area.y < HEIGHT {
            return None;
        }
        let area = Rect {
            x: input_area.x,
            y: input_area.y - HEIGHT,
            width: input_area.width,
            height: HEIGHT,
        };
        frame.render_widget(Clear, area);
        let [query_area, match_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
        let t = theme::current();
        let caret = render_field(
            frame,
            query_area,
            vec![Span::styled(PROMPT_PREFIX, t.tool_dim)],
            self.query.value(),
            self.query.cursor_byte(),
            t.cursor,
        );
        let match_line = match self.selected_display(history) {
            Some((display_line, display_indices)) => build_highlighted_line(
                &display_line,
                &display_indices,
                match_area.width.saturating_sub(LABEL_INDENT.len() as u16) as usize,
                false,
                &t,
            ),
            None => Line::from(Span::styled(NO_MATCH, t.item_desc)),
        };
        frame.render_widget(Paragraph::new(vec![match_line]), match_area);
        caret
    }

    /// The selected entry narrowed to its matched line, with the match
    /// indices remapped into that line.
    fn selected_display(&mut self, history: &InputHistory) -> Option<(String, Vec<u32>)> {
        let index = *self.matches.get(self.selected)?;
        let entry = history.get(index)?;
        let mut buf = Vec::new();
        let mut indices = Vec::new();
        let haystack = Utf32Str::new(entry, &mut buf);
        let _ = Self::atom(self.query.value()).indices(haystack, &mut self.matcher, &mut indices);
        Some(pick_display_line(entry, &indices))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState, KeyModifiers};
    use test_case::test_case;

    fn pressed(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn history() -> InputHistory {
        let mut history = InputHistory::default();
        history.push("fix the bug".into());
        history.push("show me the diff".into());
        history.push("add the tests".into());
        history
    }

    fn type_query(search: &mut ReverseSearch, text: &str, history: &InputHistory) {
        for c in text.chars() {
            search.handle_key(pressed(KeyCode::Char(c)), history);
        }
    }

    #[test]
    fn open_lists_every_entry_newest_first() {
        let history = history();
        let search = ReverseSearch::open(&history);
        assert_eq!(search.matches, vec![2, 1, 0]);
        assert_eq!(search.selected, 0);
    }

    #[test_case("the", vec![2, 1, 0] ; "substring")]
    #[test_case("THE", vec![2, 1, 0] ; "case_insensitive")]
    #[test_case("the diff", vec![1] ; "contiguous_only")]
    #[test_case("zzz", vec![] ; "no_match")]
    fn typing_narrows_to_substring_matches(query: &str, expected: Vec<usize>) {
        let history = history();
        let mut search = ReverseSearch::open(&history);
        type_query(&mut search, query, &history);
        assert_eq!(search.matches, expected);
        assert_eq!(search.selected, 0);
    }

    #[test]
    fn ctrl_r_walks_older_matches_and_wraps() {
        let history = history();
        let mut search = ReverseSearch::open(&history);
        assert_eq!(search.selected, 0);
        search.handle_key(ctrl('r'), &history);
        assert_eq!(search.selected, 1);
        search.handle_key(ctrl('r'), &history);
        assert_eq!(search.selected, 2);
        search.handle_key(ctrl('r'), &history);
        assert_eq!(search.selected, 0);
    }

    #[test]
    fn typing_again_restarts_at_the_newest() {
        let history = history();
        let mut search = ReverseSearch::open(&history);
        search.handle_key(ctrl('r'), &history);
        type_query(&mut search, "the", &history);
        assert_eq!(search.selected, 0);
    }

    #[test]
    fn enter_accepts_the_whole_entry_not_the_line() {
        let history = history();
        let mut search = ReverseSearch::open(&history);
        type_query(&mut search, "the", &history);
        assert!(matches!(
            search.handle_key(pressed(KeyCode::Enter), &history),
            ReverseSearchAction::Accept(2)
        ));
    }

    #[test]
    fn enter_without_a_match_consumes() {
        let history = history();
        let mut search = ReverseSearch::open(&history);
        type_query(&mut search, "zzz", &history);
        assert!(matches!(
            search.handle_key(pressed(KeyCode::Enter), &history),
            ReverseSearchAction::Consumed
        ));
    }

    #[test_case(pressed(KeyCode::Esc) ; "esc")]
    #[test_case(ctrl('c') ; "ctrl_c")]
    fn closing_keys(key: KeyEvent) {
        let history = history();
        let mut search = ReverseSearch::open(&history);
        assert!(matches!(
            search.handle_key(key, &history),
            ReverseSearchAction::Closed
        ));
    }

    #[test]
    fn backspace_widens_the_matches_again() {
        let history = history();
        let mut search = ReverseSearch::open(&history);
        type_query(&mut search, "the t", &history);
        assert_eq!(search.matches, vec![2]);
        search.handle_key(pressed(KeyCode::Backspace), &history);
        assert_eq!(search.matches, vec![2, 1, 0]);
    }

    #[test]
    fn view_draws_the_query_and_the_matched_entry() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let history = history();
        let mut search = ReverseSearch::open(&history);
        type_query(&mut search, "the t", &history);
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| {
                search.view(frame, Rect::new(0, 9, 80, 1), &history);
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let rows: Vec<String> = (0..buffer.area().height)
            .map(|y| {
                (0..buffer.area().width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
        assert!(
            rows.iter()
                .any(|row| row.contains("(reverse-search) the t")),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("add the tests")),
            "{rows:?}"
        );
    }
}
