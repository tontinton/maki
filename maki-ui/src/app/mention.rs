//! The popup at the caret of the input box: files behind an `@`, and what the plugins of the
//! host offer behind that or a character of their own. It is drawn, moved and narrowed here,
//! so typing never waits for the host. What it asks the host for is in [`super::host_lists`].

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::{FileIndex, FileQuery, SnapshotLine, SnapshotSpan, SpanStyle};
use maki_lua::{Anchor, Border, Dimension, FloatConfig, InputMode, TextEdit};
use maki_protocol::{FoundFiles, Offers};
use unicode_width::UnicodeWidthStr;

use super::host_windows::clean;
use super::{App, InputWriter};
use crate::repaint::Dirty;

const NO_MATCHES: &str = "no matches";
/// The host still looks, so an empty list does not say that nothing is there.
const SCANNING: &str = "scanning…";
const LABEL_GAP: &str = "  ";
/// The style of what is no row, or only explains one.
const DIM: &str = "dim";
const FOOTER: [(&str, &str); 3] = [("↑/↓", "move"), ("Enter", "insert"), ("Esc", "close")];
/// Above the input box and the transcript, below anything modal.
const ZINDEX: u16 = 120;
const BORDER_CELLS: usize = 2;
/// A blank cell on either side of a row.
const PAD_CELLS: usize = 2;
/// How long the rows stay for the answer to the next letter. A host of this process is faster,
/// so there the list changes once per letter.
const ROWS_STAY: Duration = Duration::from_millis(100);
/// How long Enter waits for a row that matches before it closes the popup.
const SCAN_WAIT: Duration = Duration::from_secs(3);
/// To an Enter with nothing to take yet.
pub(crate) const STILL_LOOKS: &str = "Still looking, press Enter again once it is listed";
const NOT_INSERTED: &str = "The completion was not inserted:";
/// What the user types behind these goes to a shell or is a command.
const NO_PROMPT: [char; 2] = ['/', '!'];
static NEVER: AtomicBool = AtomicBool::new(false);

/// The word at the caret, if what it opens with could open a popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Word {
    pub start: usize,
    pub trigger: char,
    pub query: String,
}

impl Word {
    /// Only whole words, so the `@` of an email address is none.
    fn at(text: &str, caret: usize) -> Option<Self> {
        if text.trim_start().starts_with(NO_PROMPT) {
            return None;
        }
        let before = &text[..caret];
        let gap = before.rfind(|c: char| c.is_ascii_whitespace());
        let start = gap.map_or(0, |at| at + 1);
        let mut word = before[start..].chars();
        let trigger = word.next().filter(char::is_ascii_punctuation)?;
        Some(Self {
            start,
            trigger,
            query: word.as_str().to_owned(),
        })
    }
}

struct Row {
    text: String,
    label: Option<String>,
    /// The bytes of `text` that matched, as [`maki_agent::FileMatch`] has them.
    marks: Vec<(u32, u32)>,
    /// It answers what was typed before.
    stale: bool,
}

impl Row {
    /// Whether it is for what is typed by now. Its source matches as it likes, so a stale one
    /// has to say the whole word.
    fn answers(&self, query: &str) -> bool {
        let says = |text: &str| text.to_lowercase().contains(&query.to_lowercase());
        !self.stale || says(&self.text) || self.label.as_deref().is_some_and(says)
    }

    fn width(&self) -> usize {
        let label = self.label.as_ref();
        self.text.width() + label.map_or(0, |label| LABEL_GAP.len() + label.width())
    }

    fn line(&self, is_selected: bool) -> SnapshotLine {
        let (base, matched) = match is_selected {
            true => ("selected", "match_selected"),
            false => ("item", "match"),
        };
        let mut spans = vec![span(" ", base)];
        let mut at = 0;
        for &(first, last) in &self.marks {
            let (first, end) = (first as usize - 1, last as usize);
            spans.push(span(&self.text[at..first], base));
            spans.push(span(&self.text[first..end], matched));
            at = end;
        }
        spans.push(span(&self.text[at..], base));
        if let Some(label) = &self.label {
            spans.push(span(&format!("{LABEL_GAP}{label}"), DIM));
        }
        SnapshotLine {
            spans,
            layout: None,
        }
    }
}

fn span(text: &str, style: &str) -> SnapshotSpan {
    SnapshotSpan {
        text: text.to_owned(),
        style: SpanStyle::Named(style.to_owned()),
    }
}

pub(super) struct Popup {
    pub word: Word,
    /// Counts what was typed, see [`maki_protocol::Mention::nth`].
    pub nth: u32,
    typed_at: Instant,
    /// When the rows of the last word are narrowed to this one, if the host is not faster.
    pub narrows_at: Option<Instant>,
    /// The host has all there is for this word.
    is_complete: bool,
    offers: Option<Offers>,
    rows: Vec<Row>,
    selected: usize,
    /// A frame had the highlighted row, or the user moved there from one that had.
    is_seen: bool,
    /// In the float manager, from the first answer on. Whatever closes the floats closes it too,
    /// see [`App::is_popup_shown`].
    window: Option<u32>,
    /// The host completes nothing here, so this word needs no second question.
    pub is_off: bool,
}

impl Popup {
    fn new(word: Word, nth: u32) -> Self {
        Self {
            word,
            nth,
            typed_at: Instant::now(),
            narrows_at: None,
            is_complete: false,
            offers: None,
            rows: Vec::new(),
            selected: 0,
            is_seen: false,
            window: None,
            is_off: false,
        }
    }

    fn type_on(&mut self, word: Word) {
        self.word = word;
        self.nth += 1;
        self.typed_at = Instant::now();
        self.narrows_at = Some(self.typed_at + ROWS_STAY);
        self.is_complete = false;
        for offer in self.offers.iter_mut().flat_map(|it| &mut it.rows) {
            offer.stale = true;
        }
    }

    /// The best `files` for the word between what plugins offer. The highlight stays on its
    /// row while that is listed.
    fn rank(&mut self, files: &FileIndex) {
        self.narrows_at = None;
        let Some(offers) = &self.offers else {
            return;
        };
        let request = FileQuery {
            query: &self.word.query,
            limit: offers.max_items,
            highlights: true,
        };
        let found = files.query(&request, &NEVER);
        let files = found.into_iter().flat_map(|it| it.items).map(|file| Row {
            text: file.path,
            label: None,
            marks: file.highlights,
            stale: false,
        });
        let offered = |is_above: bool| {
            let rows = offers.rows.iter();
            rows.filter(move |it| it.above_files == is_above)
                .map(|offer| Row {
                    text: offer.text.clone(),
                    label: offer.label.clone(),
                    marks: Vec::new(),
                    stale: offer.stale,
                })
        };
        let rows = offered(true).chain(files).chain(offered(false));
        let rows: Vec<Row> = rows.take(offers.max_items).collect();
        let had = self.rows.get(self.selected).map(|row| &row.text);
        let stays = had.and_then(|had| rows.iter().position(|row| row.text == *had));
        self.is_seen &= stays.is_some();
        self.selected = stays.unwrap_or(0);
        self.rows = rows;
    }

    fn lines(&self) -> Vec<SnapshotLine> {
        if self.rows.is_empty() {
            let spans = vec![span(" ", DIM), span(self.says_nothing(), DIM)];
            return vec![SnapshotLine {
                spans,
                layout: None,
            }];
        }
        let rows = self.rows.iter().enumerate();
        rows.map(|(at, row)| row.line(at == self.selected))
            .collect()
    }

    fn says_nothing(&self) -> &'static str {
        match self.is_complete {
            true => NO_MATCHES,
            false => SCANNING,
        }
    }

    /// The float manager puts it at the caret, and makes it as wide as its footer at least.
    fn config(&self) -> FloatConfig {
        let widest = self.rows.iter().map(Row::width).max();
        let width = widest.unwrap_or(self.says_nothing().width()) + PAD_CELLS + BORDER_CELLS;
        let height = self.rows.len().max(1) + BORDER_CELLS;
        let cells = |count| Dimension::Abs(u16::try_from(count).unwrap_or(u16::MAX));
        FloatConfig {
            width: cells(width),
            height: cells(height),
            anchor: Anchor::InputCaret,
            border: Border::Rounded,
            footer: FOOTER.map(|(key, does)| (key.into(), does.into())).into(),
            zindex: ZINDEX,
            ..FloatConfig::default()
        }
    }
}

impl App {
    /// The text in the box or its caret changed. Moving the caret alone opens nothing, or the
    /// way back over an `@` that was left with Esc would.
    pub(super) fn follow_word(&mut self, is_caret_only: bool) {
        let buffer = &self.input_box.buffer;
        let word = Word::at(buffer.value(), buffer.cursor_byte())
            .filter(|_| self.input_focused() && self.cannot_ask().is_none());
        let Some(word) = word else {
            self.close_popup();
            return;
        };
        if let Some(popup) = &mut self.lists.popup
            && (popup.word.start, popup.word.trigger) == (word.start, word.trigger)
        {
            if popup.word != word {
                popup.type_on(word);
            }
            return;
        }
        let was_open = self.is_popup_shown();
        let nth = self.close_popup() + 1;
        if was_open || !is_caret_only {
            self.lists.forget();
            self.lists.popup = Some(Popup::new(word, nth));
        }
    }

    /// Returns the number of the last thing typed in one.
    pub(super) fn close_popup(&mut self) -> u32 {
        if let Some(popup) = self.lists.popup.take() {
            self.lists.nth = popup.nth;
            if let Some(window) = popup.window {
                self.float_mgr.close(window);
            }
        }
        self.lists.nth
    }

    /// Takes in what the host `found`, whose files are in the index of the lists.
    pub(super) fn popup_answered(&mut self, found: FoundFiles) {
        let Some(popup) = &mut self.lists.popup else {
            return;
        };
        let Some(mut offers) = found.offers else {
            popup.is_off = true;
            return;
        };
        for offer in &mut offers.rows {
            offer.text = clean(&offer.text);
            offer.label = offer.label.as_deref().map(clean);
        }
        popup.is_complete = found.complete && offers.complete;
        popup.offers = Some(offers);
        self.rank_popup();
    }

    fn rank_popup(&mut self) {
        if let Some(popup) = &mut self.lists.popup {
            popup.rank(&self.lists.files);
        }
        self.show_popup();
    }

    fn show_popup(&mut self) {
        let Some(popup) = self.lists.popup.as_mut().filter(|it| it.offers.is_some()) else {
            return;
        };
        let (config, lines) = (popup.config(), popup.lines());
        match popup.window {
            Some(window) => {
                self.float_mgr.configure(window, config);
                self.float_mgr.show(window, lines);
            }
            None => popup.window = Some(self.float_mgr.open(config, lines, Vec::new(), false)),
        }
    }

    /// The user sees by now what the last keys did.
    pub(super) fn popup_drawn(&mut self) {
        self.lists.is_pick_unseen = false;
        if let Some(popup) = &mut self.lists.popup {
            popup.is_seen = true;
        }
    }

    /// A prompt or a window over the box takes the popup away.
    pub(super) fn tick_popup(&mut self) -> Dirty {
        let Some(popup) = &self.lists.popup else {
            return Dirty::NO;
        };
        let is_lost = popup.window.is_some() && !self.is_popup_shown();
        if is_lost || !self.input_focused() {
            self.close_popup();
            return Dirty::YES;
        }
        if popup.narrows_at.is_none_or(|at| at > Instant::now()) {
            return Dirty::NO;
        }
        self.rank_popup();
        Dirty::YES
    }

    /// Whether the popup took `key`. Normal mode of a plugin keeps its own keys.
    pub(super) fn popup_key(&mut self, key: KeyEvent) -> bool {
        if !self.has_popup() || self.sync_input_mode() != InputMode::Insert {
            return false;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                self.move_in_popup(1);
            }
            (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                self.move_in_popup(-1);
            }
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.close_popup();
            }
            (KeyCode::Enter, KeyModifiers::NONE) => return self.accept_completion(),
            _ => return false,
        }
        true
    }

    /// What was typed since the last tick counts, or it would take a row for less.
    fn has_popup(&mut self) -> bool {
        if self.is_popup_shown() {
            self.follow_word(true);
        }
        self.is_popup_shown()
    }

    fn is_popup_shown(&self) -> bool {
        let window = self.lists.popup.as_ref().and_then(|it| it.window);
        window.is_some_and(|window| self.float_mgr.has(window))
    }

    fn move_in_popup(&mut self, by: isize) {
        if let Some(popup) = self.lists.popup.as_mut().filter(|it| !it.rows.is_empty()) {
            let count = popup.rows.len() as isize;
            popup.selected = (popup.selected as isize + by).rem_euclid(count) as usize;
            self.show_popup();
        }
    }

    /// Puts the highlighted row in the place of the word, or closes a popup without one that
    /// matches, unless the host still looks. A row that the user has not seen is only shown.
    /// `false` if there is no popup.
    pub(super) fn accept_completion(&mut self) -> bool {
        if !self.has_popup() {
            return false;
        }
        if self
            .lists
            .popup
            .as_ref()
            .is_some_and(|it| it.narrows_at.is_some())
        {
            self.rank_popup();
        }
        let Some(popup) = &self.lists.popup else {
            return false;
        };
        let row = popup.rows.get(popup.selected);
        if row.is_some() && !popup.is_seen {
            return true;
        }
        let row = row.filter(|row| row.answers(&popup.word.query));
        if row.is_none() && !popup.is_complete && popup.typed_at.elapsed() < SCAN_WAIT {
            self.flash(STILL_LOOKS.to_owned());
            return true;
        }
        let buffer = &self.input_box.buffer;
        let version = buffer.version();
        let edit = row.map(|row| TextEdit {
            start: popup.word.start,
            stop: buffer.cursor_byte(),
            text: format!("{} ", row.text),
        });
        self.close_popup();
        let Some(edit) = edit else {
            return true;
        };
        match self
            .input_box
            .apply_edits(version, vec![edit], None, None, None)
        {
            Ok(_) => {
                self.lists.is_pick_unseen = true;
                self.input_changed(InputWriter::Anyone);
            }
            Err(why) => self.flash(format!("{NOT_INSERTED} {why}")),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::Offer;
    use test_case::test_case;

    use super::*;
    use crate::app::Msg;
    use crate::app::tests::test_app;
    use crate::components::key;

    /// A host that never answers again holds no Enter for good.
    #[test]
    fn a_row_that_matches_no_more_is_waited_for_with_a_limit() {
        let mut app = test_app();
        for letter in "#1".chars() {
            app.update(Msg::Key(key(KeyCode::Char(letter))));
        }
        app.follow_word(false);
        let row = Offer {
            text: "#12".into(),
            label: None,
            above_files: false,
            stale: false,
        };
        let offers = Offers {
            max_items: 1,
            rows: vec![row],
            complete: true,
        };
        app.popup_answered(FoundFiles {
            paths: Vec::new(),
            complete: true,
            offers: Some(offers),
        });
        app.popup_drawn();
        app.update(Msg::Key(key(KeyCode::Char('3'))));

        app.update(Msg::Key(key(KeyCode::Enter)));
        assert!(app.is_popup_shown());
        app.lists.popup.as_mut().unwrap().typed_at -= SCAN_WAIT;
        app.update(Msg::Key(key(KeyCode::Enter)));

        assert!(!app.is_popup_shown());
        assert_eq!(app.input_box.buffer.value(), "#13");
    }

    #[test_case("explain @src/ma", 15 => Some((8, '@', "src/ma")) ; "at_the_caret")]
    #[test_case("@", 1 => Some((0, '@', "")) ; "a_bare_at_sign")]
    #[test_case("wörld@src", 10 => None ; "behind_a_multi_byte_letter")]
    #[test_case("mail nick@example.com", 21 => None ; "an_email_address")]
    #[test_case("@src/main.rs and then", 21 => None ; "past_a_space")]
    #[test_case("@one and @tw", 12 => Some((9, '@', "tw")) ; "the_last_one")]
    #[test_case("@src/ma and more", 6 => Some((0, '@', "src/m")) ; "up_to_the_caret")]
    #[test_case("héllo wörld @日本", 21 => Some((14, '@', "日本")) ; "counts_bytes")]
    #[test_case("first line\n@sec", 15 => Some((11, '@', "sec")) ; "after_a_line_break")]
    #[test_case("see #12", 7 => Some((4, '#', "12")) ; "another_character")]
    #[test_case(" !cat @src", 10 => None ; "a_shell_line")]
    #[test_case("/cd @src", 8 => None ; "a_command")]
    fn finds_the_word(text: &str, caret: usize) -> Option<(usize, char, &str)> {
        let word = Word::at(text, caret)?;
        let end = word.start + word.trigger.len_utf8() + word.query.len();
        assert_eq!(end, caret);
        Some((word.start, word.trigger, &text[word.start + 1..caret]))
    }
}
