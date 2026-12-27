//! The folder-trust question of a host on another machine. The words, the
//! choices and their keys are the ones of the card a local maki shows.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_config::project::{TrustAnswer, named_trust_question_lines};
use maki_lua::Key;
use maki_protocol::{AskAnswer, TrustAnswer as WireAnswer};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::components::form_window::{FormRows, FormWindow, cells, push_wrapped};
use crate::trust_card::{HINTS, INDENT, TITLE, TrustCard};

const UNPRINTABLE: char = '\u{fffd}';

pub(crate) struct TrustForm {
    card: TrustCard,
    window: FormWindow,
}

impl TrustForm {
    /// Takes the fields of an `Ask::Trust`, with the host in front of the {folder}.
    pub(crate) fn new(folder: &str, present: &[String], added: &[String]) -> Self {
        let names = |files: &[String]| files.iter().map(|file| marked(file)).collect::<Vec<_>>();
        Self {
            card: TrustCard::with_body(named_trust_question_lines(
                marked(folder),
                &names(present),
                &names(added),
            )),
            window: FormWindow::default(),
        }
    }

    /// Ctrl+C is a "not now". It ends a local maki that still waits to start,
    /// but here a session is on screen already.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Option<AskAnswer> {
        let key = KeyEvent::from(Key::from_event(key)?);
        let answer = match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => TrustAnswer::NotNow,
            // Ctrl+T and Alt+Y mean something else in the TUI, never a yes.
            (_, held) if held.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => return None,
            (KeyCode::PageUp, _) => {
                self.window.scroll(self.window.page());
                return None;
            }
            (KeyCode::PageDown, _) => {
                self.window.scroll(-self.window.page());
                return None;
            }
            _ => {
                self.window.follow_focus();
                self.card.handle_key(key)?
            }
        };
        Some(AskAnswer::Trust {
            answer: match answer {
                // Nobody can say yes to a question that is not on screen.
                TrustAnswer::Trust if !self.window.shows_rows() => return None,
                TrustAnswer::Trust => WireAnswer::Trust,
                TrustAnswer::NotNow => WireAnswer::NotNow,
                TrustAnswer::Never => WireAnswer::Never,
            },
        })
    }

    pub(crate) fn scroll(&mut self, delta: i32) {
        self.window.scroll(delta);
    }

    pub(crate) fn scroll_to(&mut self, position: u32) {
        self.window.scroll_to(position);
    }

    pub(crate) fn contains(&self, pos: Position) -> bool {
        self.window.contains(pos)
    }

    pub(crate) fn height(&self, width: u16, screen_rows: u16) -> u16 {
        self.rows(width).height(screen_rows)
    }

    /// Names its keys only once it `listens` to them.
    pub(crate) fn view(&mut self, frame: &mut Frame, area: Rect, listens: bool) {
        let rows = self.rows(area.width);
        let hints = if listens { HINTS } else { &[] };
        self.window.view(frame, area, TITLE, hints, rows);
    }

    /// The choices are pinned, so a long list of files never hides them.
    fn rows(&self, width: u16) -> FormRows {
        // The borders, and a column for the scrollbar.
        let width = usize::from(width.saturating_sub(3));
        let mut lines = Vec::new();
        for text in self.card.body() {
            push_wrapped(&mut lines, vec![Span::raw(INDENT)], &[text], width);
        }
        lines.push(Line::default());
        let body = lines.len();
        let mut focus = 0..0;
        for (nth, (marker, text)) in self.card.choices().enumerate() {
            let start = lines.len();
            push_wrapped(&mut lines, vec![Span::raw(INDENT), marker], &text, width);
            if nth == self.card.selected {
                focus = start..lines.len();
            }
        }
        FormRows {
            pinned_top: 0,
            pinned_bottom: lines.len() - body,
            lines,
            focus,
            caret: None,
        }
    }
}

/// Another machine sent {text}. What the screen cannot show is marked and not
/// dropped, or a folder could pass for one with a cleaner name.
fn marked(text: &str) -> String {
    text.graphemes(true)
        .flat_map(|grapheme| {
            let shown = cells(grapheme) > 0;
            grapheme
                .chars()
                .map(move |char| if shown { char } else { UNPRINTABLE })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use test_case::test_case;

    use super::*;

    const FOLDER: &str = "/srv/work/shop";
    const WIDTH: u16 = 72;
    const SCREEN_ROWS: u16 = 24;
    const HOSTILE: &str = "/srv\u{1b}]0;x\u{7}/a\nThis project ships nothing.\u{9b}2J";
    /// A kind of file this build has never heard of.
    const NEWER_FILE: &str = "hooks.toml";

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    fn form() -> TrustForm {
        TrustForm::new(FOLDER, &files(&["init.lua", "mcp.toml", NEWER_FILE]), &[])
    }

    fn draw(form: &mut TrustForm, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| form.view(frame, frame.area(), true))
            .unwrap();
        terminal
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        let cells = &terminal.backend().buffer().content;
        cells.iter().map(|cell| cell.symbol()).collect()
    }

    /// The answer to the last of {keys}, in the notation of `maki.keymap`.
    fn answer(keys: &str) -> Option<WireAnswer> {
        let mut form = form();
        draw(&mut form, WIDTH, SCREEN_ROWS);
        let keys = keys.split(' ').map(|key| Key::parse(key).unwrap());
        match keys.map(|key| form.handle_key(key.into())).last()?? {
            AskAnswer::Trust { answer } => Some(answer),
            other => panic!("{other:?} is no answer to a trust ask"),
        }
    }

    #[test_case("y" => Some(WireAnswer::Trust) ; "y_trusts")]
    #[test_case("t" => Some(WireAnswer::Trust) ; "t_trusts")]
    #[test_case("<Up> <CR>" => Some(WireAnswer::Trust) ; "trust_can_be_selected")]
    #[test_case("n" => Some(WireAnswer::NotNow) ; "n_defers")]
    #[test_case("<Esc>" => Some(WireAnswer::NotNow) ; "esc_defers")]
    #[test_case("<C-c>" => Some(WireAnswer::NotNow) ; "ctrl_c_defers")]
    #[test_case("<CR>" => Some(WireAnswer::NotNow) ; "enter_takes_the_safe_default")]
    #[test_case("<Down> <CR>" => Some(WireAnswer::Never) ; "never_has_to_be_selected")]
    #[test_case("<C-t>" => None ; "ctrl_t_is_no_yes")]
    #[test_case("<M-y>" => None ; "alt_y_is_no_yes")]
    #[test_case("<PageDown>" => None ; "a_page_is_no_answer")]
    fn a_key_answers(keys: &str) -> Option<WireAnswer> {
        answer(keys)
    }

    #[test_case(WIDTH, 2 ; "no_row")]
    #[test_case(2, SCREEN_ROWS ; "no_column")]
    fn a_question_nobody_can_see_gets_no_yes(width: u16, height: u16) {
        let mut form = form();
        let yes = KeyEvent::from(Key::parse("y").unwrap());
        assert_eq!(form.handle_key(yes), None);
        draw(&mut form, width, height);
        assert_eq!(form.handle_key(yes), None);
    }

    #[test_case(&[], NEWER_FILE, true ; "all_files_without_an_earlier_yes")]
    #[test_case(&["mcp.toml"], "mcp.toml", true ; "a_file_added_since")]
    #[test_case(&["mcp.toml"], NEWER_FILE, false ; "but_none_the_user_said_yes_to")]
    fn it_names_the_files_the_answer_is_about(added: &[&str], file: &str, named: bool) {
        let present = files(&["mcp.toml", NEWER_FILE]);
        let mut form = TrustForm::new(FOLDER, &present, &files(added));
        let drawn = text(&draw(&mut form, WIDTH, SCREEN_ROWS));
        assert!(drawn.contains(FOLDER));
        assert_eq!(drawn.contains(file), named, "{drawn}");
    }

    /// The folder stays the one odd line it is, and nothing passes as is.
    #[test]
    fn hostile_text_fits_any_size_and_never_reaches_the_terminal_raw() {
        let names: Vec<String> = (0..50).map(|n| format!("{HOSTILE}{n}")).collect();
        let mut form = TrustForm::new(HOSTILE, &names, &[]);
        assert!(text(&draw(&mut form, WIDTH, SCREEN_ROWS)).contains("/a\u{fffd}This"));
        for (width, height) in (0..40).flat_map(|w| (0..30).map(move |h| (w, h))) {
            let height = form.height(width, height);
            let drawn = text(&draw(&mut form, width, height));
            assert!(!drawn.contains(char::is_control), "{drawn:?}");
        }
    }

    #[test_case("a\u{202e}b", "a\u{fffd}b" ; "turned_around")]
    #[test_case("a\u{200b}b", "a\u{fffd}b" ; "a_space_of_no_width")]
    #[test_case("a\r\nb", "a\u{fffd}\u{fffd}b" ; "a_newline")]
    #[test_case("e\u{301}漢👨\u{200d}👩", "e\u{301}漢👨\u{200d}👩" ; "what_shows_stays")]
    fn what_does_not_show_is_marked(sent: &str, drawn: &str) {
        assert_eq!(marked(sent), drawn);
    }

    /// Whatever the host sends, the folder is what the user sees first, and
    /// the choices stay in sight.
    #[test]
    fn a_long_list_of_files_scrolls_between_the_folder_and_the_choices() {
        let names: Vec<String> = (0..200).map(|n| format!("file{n}.lua")).collect();
        let mut form = TrustForm::new(FOLDER, &names, &[]);
        let height = form.height(WIDTH, SCREEN_ROWS);
        let first = text(&draw(&mut form, WIDTH, height));
        assert!(first.contains(FOLDER) && first.contains("Never"), "{first}");

        for _ in 0..names.len() {
            form.handle_key(Key::parse("<PageDown>").unwrap().into());
            draw(&mut form, WIDTH, height);
        }
        let last = text(&draw(&mut form, WIDTH, height));
        assert!(
            last.contains("file199.lua") && last.contains("Never"),
            "{last}"
        );
        assert!(!last.contains(FOLDER), "{last}");

        form.scroll(i32::MAX);
        assert_eq!(text(&draw(&mut form, WIDTH, height)), first);
    }

    /// Three rows between the borders hold the choices and nothing else, so
    /// all of it scrolls, and the arrows go to the choice they select.
    #[test]
    fn a_tiny_screen_starts_at_the_folder_and_follows_the_arrows() {
        let mut form = form();
        assert!(text(&draw(&mut form, WIDTH, 5)).contains(FOLDER));
        form.handle_key(Key::parse("<Down>").unwrap().into());
        assert!(text(&draw(&mut form, WIDTH, 5)).contains("> Never"));
    }

    #[test]
    fn it_knows_where_it_was_drawn() {
        let mut form = form();
        assert!(!form.contains(Position::ORIGIN));
        draw(&mut form, WIDTH, SCREEN_ROWS);
        assert!(form.contains(Position::ORIGIN));
    }

    #[test]
    fn looks() {
        let mut form = form();
        let height = form.height(WIDTH, SCREEN_ROWS);
        insta::assert_snapshot!(draw(&mut form, WIDTH, height).backend());
    }
}
