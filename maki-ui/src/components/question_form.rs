//! The form of the `question` tool.

use std::cell::RefCell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_lua::Key;
use maki_markdown::render::render;
use maki_protocol::{AskAnswer, Question};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::components::form::selected_prefix;
use crate::components::form_window::{FormRows, FormWindow, cells, push_wrapped, wrap_spans};
use crate::components::keybindings::{Bind, key};
use crate::components::{Caret, field_line, painted_width};
use crate::markdown::paint_semantic;
use crate::text_buffer::{TextBuffer, is_newline_key, sanitize};
use crate::theme;

const TITLE: &str = " Question ";
const CUSTOM_OPTION: &str = "Type your own answer";
const SINGLE_ANSWER: &str = "  (single answer)";
const MULTIPLE_ANSWERS: &str = "  (multiple answers)";
const NO_ANSWER: &str = "(no answer)";
const REVIEW_TAB: &str = " Review ";
const REVIEW_TITLE: &str = " Review your answers:";
const ANSWER_SEPARATOR: &str = ", ";
const DESC_SEPARATOR: &str = " - ";
const ANSWER_ARROW: &str = "    → ";
const EDITOR_PROMPT: &str = "  ❯ ";
const TAB_DIVIDER: &str = "│";
const RULE: &str = "─";
/// The cursor and the check mark before an option's label.
const MARKS_WIDTH: usize = 4;

/// Hides the form to read the chat, and brings it back.
const HIDE: Bind = Bind {
    code: KeyCode::Char('q'),
    modifiers: KeyModifiers::ALT,
    label: "Alt+Q",
};
const NOTICE_ROWS: u16 = 1;
const NOTICE: &str = " Question waiting, ";
const NOTICE_END: &str = " to show";

type Hint = (&'static str, &'static str);
const HIDE_HINT: Hint = (HIDE.label, "hide");
const TOGGLE_HINTS: &[Hint] = &[
    ("Enter", "toggle"),
    ("Tab", "next"),
    ("Esc", "dismiss"),
    HIDE_HINT,
];
const PICK_HINTS: &[Hint] = &[
    ("Enter", "submit"),
    ("Tab", "next"),
    ("Esc", "dismiss"),
    HIDE_HINT,
];
const EDIT_HINTS: &[Hint] = &[
    ("Enter", "submit"),
    ("Shift+Enter", "newline"),
    ("Esc", "cancel"),
    HIDE_HINT,
];
const REVIEW_HINTS: &[Hint] = &[
    ("Enter", "submit"),
    ("Shift+Tab", "back"),
    ("Esc", "dismiss"),
    HIDE_HINT,
];

#[derive(Debug, PartialEq)]
pub(crate) enum QuestionFormAction {
    Consumed,
    /// The form is hidden, so the key is for the chat.
    Passthrough,
    Answer(AskAnswer),
}

pub(crate) struct QuestionForm {
    /// As the host sent them, so an answer names an option the way the host
    /// spelled it. What is drawn is cleaned first.
    questions: Vec<Question>,
    /// Per question, in the order they were given.
    answers: Vec<Vec<String>>,
    /// The question on screen. One past the last is the review.
    tab: usize,
    /// The option under the cursor. One past the last is the user's own answer.
    cursor: usize,
    /// Open while the user types an answer.
    editor: Option<TextBuffer>,
    /// Per question, since code in one is highlighted and every frame asks.
    markdown: RefCell<Vec<Option<Drawn>>>,
    window: FormWindow,
    hidden: bool,
}

/// A question as Markdown, and what it was drawn for.
struct Drawn {
    width: u16,
    theme: u64,
    lines: Vec<Line<'static>>,
}

impl QuestionForm {
    /// Takes the questions of an `Ask::Question`.
    pub(crate) fn new(questions: Vec<Question>) -> Self {
        let mut window = FormWindow::default();
        window.follow_focus();
        Self {
            answers: vec![Vec::new(); questions.len()],
            tab: 0,
            cursor: 0,
            editor: None,
            markdown: RefCell::new(questions.iter().map(|_| None).collect()),
            window,
            hidden: false,
            questions,
        }
    }

    /// Lets go of an ask that another client answered or that no longer
    /// stands. Returns what the user typed for it, so it is not lost.
    pub(crate) fn withdraw(mut self) -> Option<String> {
        if let Some(editor) = self.editor.take() {
            self.set_custom(editor.value().trim());
        }
        let typed: Vec<&str> = (0..self.questions.len())
            .filter_map(|tab| Some(self.answers[tab][self.custom_at(tab)?].as_str()))
            .collect();
        (!typed.is_empty()).then(|| typed.join("\n"))
    }

    /// Whether only the one row notice is left of the form. It goes above the
    /// chat input then, and the chat has the caret, the keys, the paste and the
    /// wheel. The ask still waits for its answer.
    pub(crate) fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub(crate) fn put_aside(&mut self) {
        self.hidden = true;
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> QuestionFormAction {
        // Named as plugins read keys, since terminals spell some in several ways.
        let named = Key::from_event(key).map(KeyEvent::from);
        if named.is_some_and(|key| HIDE.matches(key)) {
            self.hidden = !self.hidden;
            self.window.follow_focus();
            return QuestionFormAction::Consumed;
        }
        if self.hidden {
            return QuestionFormAction::Passthrough;
        }
        named
            .and_then(|key| self.answer(key))
            .map_or(QuestionFormAction::Consumed, QuestionFormAction::Answer)
    }

    fn answer(&mut self, key: KeyEvent) -> Option<AskAnswer> {
        self.window.follow_focus();
        if key::QUIT.matches(key) {
            Some(AskAnswer::Dismissed)
        } else if self.editor.is_some() {
            self.edit(key)
        } else if self.tab < self.questions.len() {
            self.select(key)
        } else {
            self.review(key)
        }
    }

    /// Only the answer the user types has a place for {text}. `false` when the
    /// form is hidden, so the paste is for the chat.
    pub(crate) fn handle_paste(&mut self, text: &str) -> bool {
        if self.hidden {
            return false;
        }
        if let Some(editor) = &mut self.editor {
            editor.insert_text(text);
            self.window.follow_focus();
        }
        true
    }

    pub(crate) fn scroll(&mut self, delta: i32) {
        self.window.scroll(delta);
    }

    pub(crate) fn scroll_to(&mut self, position: u32) {
        self.window.scroll_to(position);
    }

    pub(crate) fn contains(&self, pos: Position) -> bool {
        !self.hidden && self.window.contains(pos)
    }

    pub(crate) fn height(&self, width: u16, screen_rows: u16) -> u16 {
        if self.hidden {
            return NOTICE_ROWS;
        }
        self.rows(width).height(screen_rows)
    }

    /// Returns the cell the caret of the typed answer was painted in.
    pub(crate) fn view(&mut self, frame: &mut Frame, area: Rect) -> Option<Position> {
        if self.hidden {
            let t = theme::current();
            let notice = Line::from(vec![
                Span::styled(NOTICE, t.bold),
                Span::styled(HIDE.label, t.keybind_key),
                Span::styled(NOTICE_END, t.tool_dim),
            ]);
            frame.render_widget(Paragraph::new(notice), area);
            return None;
        }
        let hints = match self.questions.get(self.tab) {
            _ if self.editor.is_some() => EDIT_HINTS,
            Some(question) if question.multi_select => TOGGLE_HINTS,
            Some(_) => PICK_HINTS,
            None => REVIEW_HINTS,
        };
        let rows = self.rows(area.width);
        self.window.view(frame, area, TITLE, hints, rows)
    }

    /// One question with one answer is sent as soon as it is picked. No
    /// question at all leaves nothing but the review.
    fn has_review(&self) -> bool {
        !matches!(self.questions.as_slice(), [question] if !question.multi_select)
    }

    fn select(&mut self, key: KeyEvent) -> Option<AskAnswer> {
        let question = &self.questions[self.tab];
        let custom = question.options.len();
        match (key.code, key.modifiers) {
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let Some(option) = question.options.get(self.cursor) else {
                    let typed = self.custom_at(self.tab);
                    let mut editor = TextBuffer::new(String::new());
                    editor.insert_text(typed.map_or("", |at| &self.answers[self.tab][at]));
                    self.editor = Some(editor);
                    return None;
                };
                let label = option.label.clone();
                let answers = &mut self.answers[self.tab];
                if !question.multi_select {
                    *answers = vec![label];
                    return self.advance();
                }
                match answers.iter().position(|answer| *answer == label) {
                    Some(at) => drop(answers.remove(at)),
                    None => answers.push(label),
                }
            }
            (KeyCode::Tab | KeyCode::Right, KeyModifiers::NONE) if self.has_review() => {
                self.go_to(self.tab + 1);
            }
            (KeyCode::BackTab, KeyModifiers::SHIFT) | (KeyCode::Left, KeyModifiers::NONE)
                if self.has_review() && self.tab > 0 =>
            {
                self.go_to(self.tab - 1);
            }
            (KeyCode::Esc, KeyModifiers::NONE) => return Some(AskAnswer::Dismissed),
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.cursor = (self.cursor + 1).min(custom);
            }
            (KeyCode::PageUp, KeyModifiers::NONE) => self.cursor = 0,
            (KeyCode::PageDown, KeyModifiers::NONE) => self.cursor = custom,
            _ => {}
        }
        None
    }

    fn edit(&mut self, key: KeyEvent) -> Option<AskAnswer> {
        let editor = self.editor.as_mut()?;
        if is_newline_key(&key) {
            editor.add_line();
        } else if key.code == KeyCode::Enter {
            if editor.value()[..editor.cursor_byte()].ends_with('\\') {
                editor.remove_char();
                editor.add_line();
                return None;
            }
            let text = editor.value().trim().to_owned();
            self.editor = None;
            self.set_custom(&text);
            if !text.is_empty() && !self.questions[self.tab].multi_select {
                return self.advance();
            }
        } else if (key.code, key.modifiers) == (KeyCode::Esc, KeyModifiers::NONE) {
            self.editor = None;
        } else {
            editor.handle_key(key);
        }
        None
    }

    fn review(&mut self, key: KeyEvent) -> Option<AskAnswer> {
        match (key.code, key.modifiers) {
            (KeyCode::Enter, KeyModifiers::NONE) => return Some(self.submit()),
            (KeyCode::BackTab, KeyModifiers::SHIFT) | (KeyCode::Left, KeyModifiers::NONE) => {
                self.go_to(self.questions.len().saturating_sub(1));
            }
            (KeyCode::Esc, KeyModifiers::NONE) => return Some(AskAnswer::Dismissed),
            _ => {}
        }
        None
    }

    fn go_to(&mut self, tab: usize) {
        (self.tab, self.cursor) = (tab, 0);
    }

    fn advance(&mut self) -> Option<AskAnswer> {
        if !self.has_review() {
            return Some(self.submit());
        }
        self.go_to(self.tab + 1);
        None
    }

    fn submit(&self) -> AskAnswer {
        AskAnswer::Question {
            answers: self.answers.clone(),
        }
    }

    /// Where the answers to question {tab} hold the user's own one, which is
    /// the one no option names.
    fn custom_at(&self, tab: usize) -> Option<usize> {
        let options = &self.questions[tab].options;
        self.answers[tab]
            .iter()
            .position(|answer| options.iter().all(|option| option.label != *answer))
    }

    /// Replaces the user's own answer to the question on screen. An empty
    /// {text} takes it back.
    fn set_custom(&mut self, text: &str) {
        let typed = self.custom_at(self.tab);
        let answers = &mut self.answers[self.tab];
        match typed {
            Some(at) if text.is_empty() => drop(answers.remove(at)),
            _ if text.is_empty() => {}
            _ if !self.questions[self.tab].multi_select => *answers = vec![text.to_owned()],
            Some(at) => answers[at] = text.to_owned(),
            None => answers.push(text.to_owned()),
        }
    }

    fn rows(&self, width: u16) -> FormRows {
        let width = width.saturating_sub(2);
        match self.questions.get(self.tab) {
            Some(question) => self.question_rows(question, width),
            None => self.review_rows(width),
        }
    }

    fn question_rows(&self, question: &Question, width: u16) -> FormRows {
        let t = theme::current();
        // The last column is the scrollbar's.
        let usable = width.saturating_sub(1);
        let width = usize::from(width);
        let mut lines = Vec::new();
        if self.has_review() {
            lines.extend([self.tab_bar(width), Line::default()]);
        }
        let pinned_top = lines.len();
        self.push_markdown(&mut lines, self.tab, " ", usable, width);
        let kind = if question.multi_select {
            MULTIPLE_ANSWERS
        } else {
            SINGLE_ANSWER
        };
        lines.extend([Line::styled(kind, t.tool_dim), Line::default()]);

        let usable = usize::from(usable);
        let answers = &self.answers[self.tab];
        let typed = self.custom_at(self.tab).map(|at| one_line(&answers[at]));
        let own = (CUSTOM_OPTION.to_owned(), typed.clone().unwrap_or_default());
        let options = question.options.iter().map(|option| {
            let picked = answers.contains(&option.label);
            let shown = (one_line(&option.label), one_line(&option.description));
            (picked, shown)
        });
        let mut focus = 0..0;
        let mut caret = None;
        for (at, (picked, (label, description))) in
            options.chain([(typed.is_some(), own)]).enumerate()
        {
            if at > 0 {
                lines.push(rule(width));
            }
            let start = lines.len();
            let own = at == question.options.len();
            if let Some(editor) = self.editor.as_ref().filter(|_| own) {
                caret = push_editor(&mut lines, editor, usable);
                focus = caret
                    .as_ref()
                    .map_or(start..lines.len(), |(row, _)| *row..row + 1);
                continue;
            }
            let on_cursor = at == self.cursor;
            let marks = [
                Span::styled(selected_prefix(&t, on_cursor).0, t.tool_dim),
                match (picked, question.multi_select) {
                    (true, true) => Span::styled("✓ ", t.todo_completed),
                    (true, false) => Span::styled("● ", t.todo_completed),
                    (false, true) => Span::raw("  "),
                    (false, false) => Span::raw("○ "),
                },
            ];
            let style = if on_cursor {
                t.active
            } else {
                Style::default()
            };
            let label = Span::styled(label, style);
            push_option(&mut lines, marks, label, &description, usable);
            if on_cursor {
                focus = start..lines.len();
            }
        }
        FormRows {
            lines,
            pinned_top,
            pinned_bottom: 0,
            focus,
            caret,
        }
    }

    fn review_rows(&self, width: u16) -> FormRows {
        let t = theme::current();
        let columns = usize::from(width);
        let mut lines = vec![self.tab_bar(columns), Line::default()];
        let pinned_top = lines.len();
        lines.extend([Line::styled(REVIEW_TITLE, t.bold), Line::default()]);
        for (tab, answers) in self.answers.iter().enumerate() {
            if tab > 0 {
                lines.push(rule(columns));
            }
            let number = format!(" {}. ", tab + 1);
            let wrap = width.saturating_sub(number.len() as u16);
            self.push_markdown(&mut lines, tab, &number, wrap, columns);
            let answer = if answers.is_empty() {
                NO_ANSWER.to_owned()
            } else {
                one_line(&answers.join(ANSWER_SEPARATOR))
            };
            let arrow = vec![Span::styled(ANSWER_ARROW, t.tool_dim)];
            let answer = Span::styled(answer, t.todo_completed);
            push_wrapped(&mut lines, arrow, &[answer], columns);
        }
        FormRows {
            lines,
            pinned_top,
            pinned_bottom: 0,
            focus: pinned_top..pinned_top + 1,
            caret: None,
        }
    }

    /// Drops tabs on the left until the one on screen fits, since the bar is
    /// cut on the right.
    fn tab_bar(&self, width: usize) -> Line<'static> {
        let t = theme::current();
        let mut tabs: Vec<Span> = self
            .questions
            .iter()
            .enumerate()
            .map(|(tab, question)| {
                let header = match one_line(&question.header) {
                    header if header.is_empty() => format!("Q{}", tab + 1),
                    header => header,
                };
                if tab == self.tab {
                    Span::styled(format!(" {header} "), t.active)
                } else if !self.answers[tab].is_empty() {
                    Span::styled(format!(" {header} ✓ "), t.todo_completed)
                } else {
                    Span::styled(format!(" {header} "), t.tool_dim)
                }
            })
            .collect();
        let review = if self.tab == self.questions.len() {
            t.active
        } else {
            t.tool_dim
        };
        tabs.push(Span::styled(REVIEW_TAB, review));

        let shown = &tabs[..=self.tab];
        let mut needed = painted_width(shown) + self.tab * cells(TAB_DIVIDER);
        let mut first = 0;
        while first < self.tab && needed > width {
            needed -= cells(&tabs[first].content) + cells(TAB_DIVIDER);
            first += 1;
        }
        let mut spans = Vec::new();
        for tab in tabs.drain(first..) {
            if !spans.is_empty() {
                spans.push(Span::styled(TAB_DIVIDER, t.tool_dim));
            }
            spans.push(tab);
        }
        Line::from(spans)
    }

    /// Adds question {tab}, laid out for {wrap} columns, behind {lead}.
    fn push_markdown(
        &self,
        lines: &mut Vec<Line<'static>>,
        tab: usize,
        lead: &str,
        wrap: u16,
        width: usize,
    ) {
        let theme = theme::generation();
        let mut markdown = self.markdown.borrow_mut();
        let cached = &mut markdown[tab];
        if !matches!(cached, Some(drawn) if (drawn.width, drawn.theme) == (wrap, theme)) {
            let semantic = render(&sanitize(&self.questions[tab].question), wrap);
            *cached = Some(Drawn {
                width: wrap,
                theme,
                lines: paint_semantic(&semantic, "", Style::default(), Style::default()),
            });
        }
        for (nth, line) in cached.iter().flat_map(|drawn| &drawn.lines).enumerate() {
            let lead = if nth == 0 {
                lead.to_owned()
            } else {
                " ".repeat(lead.width())
            };
            push_wrapped(lines, vec![Span::raw(lead)], &line.spans, width);
        }
    }
}

/// Labels, headers and answers take one row until they are wrapped, and
/// another machine sent them, so nothing in them may move the cursor.
pub(crate) fn one_line(text: &str) -> String {
    sanitize(text).replace('\n', " ")
}

fn rule(width: usize) -> Line<'static> {
    let dim = theme::current().tool_dim;
    Line::styled(RULE.repeat(width.saturating_sub(1)), dim)
}

/// The description sits right of its label. A label too long for that gets
/// half of {width}, and both wrap in a column of their own.
fn push_option(
    lines: &mut Vec<Line<'static>>,
    marks: [Span<'static>; 2],
    label: Span<'static>,
    description: &str,
    width: usize,
) {
    if description.is_empty() {
        push_wrapped(lines, marks.into(), &[label], width);
        return;
    }
    let dim = theme::current().tool_dim;
    let most = (width / 2).saturating_sub(MARKS_WIDTH);
    let label_width = cells(&label.content);
    let column = label_width.min(most);
    let labels = if label_width > most {
        wrap_spans(&[label], most)
    } else {
        vec![vec![label]]
    };
    let left = MARKS_WIDTH + column + DESC_SEPARATOR.width();
    let description = Span::styled(description, dim);
    let descriptions = wrap_spans(&[description], width.saturating_sub(left));

    let (mut marks, mut separator) = (Some(marks), Some(DESC_SEPARATOR));
    let count = labels.len().max(descriptions.len());
    let (mut labels, mut descriptions) = (labels.into_iter(), descriptions.into_iter());
    for _ in 0..count {
        let mut row = marks
            .take()
            .map_or_else(|| vec![Span::raw(" ".repeat(MARKS_WIDTH))], Vec::from);
        row.extend(labels.next().unwrap_or_default());
        let gap = (MARKS_WIDTH + column).saturating_sub(painted_width(&row));
        row.push(Span::raw(" ".repeat(gap)));
        row.push(match separator.take() {
            Some(separator) => Span::styled(separator, dim),
            None => Span::raw(" ".repeat(DESC_SEPARATOR.width())),
        });
        row.extend(descriptions.next().unwrap_or_default());
        lines.push(Line::from(row));
    }
}

/// Adds the text being typed, broken where a row is full. Returns the caret and
/// which of {lines} holds it.
fn push_editor(
    lines: &mut Vec<Line<'static>>,
    editor: &TextBuffer,
    width: usize,
) -> Option<(usize, Caret)> {
    let t = theme::current();
    let indent = EDITOR_PROMPT.width();
    let first = lines.len();
    let mut spot = None;
    for y in 0..editor.line_count() {
        let bytes = editor.line_range(y);
        let end = bytes.end;
        let mut start = bytes.start;
        loop {
            let lead = if lines.len() == first {
                EDITOR_PROMPT.to_owned()
            } else {
                " ".repeat(indent)
            };
            let lead = Span::styled(lead, t.tool_dim);
            let rest = &editor.value()[start..end];
            let text = &rest[..row_end(rest, width.saturating_sub(indent))];
            let stop = start + text.len();
            let cursor = editor.cursor_byte();
            // Behind the last character of a full row, the caret starts the
            // next one.
            if (start..stop).contains(&cursor) || (cursor == stop && stop == end) {
                let at = grapheme_start(text, cursor - start);
                let (line, caret) = field_line(vec![lead], text, at, t.cursor, Style::default());
                spot = Some((lines.len(), caret));
                lines.push(line);
            } else {
                lines.push(Line::from(vec![lead, Span::raw(text.to_owned())]));
            }
            start = stop;
            if start == end {
                break;
            }
        }
    }
    spot
}

/// The arrows stop inside a joined character, but only all of it is drawn, so
/// the caret goes to its start.
fn grapheme_start(text: &str, cursor: usize) -> usize {
    text.grapheme_indices(true)
        .find(|(at, grapheme)| cursor < at + grapheme.len())
        .map_or(text.len(), |(at, _)| at)
}

/// How many bytes of {text} fit in {width}, at least one character.
fn row_end(text: &str, width: usize) -> usize {
    let mut used = 0;
    text.grapheme_indices(true)
        .find(|(at, grapheme)| {
            used += cells(grapheme);
            *at > 0 && used > width
        })
        .map_or(text.len(), |(at, _)| at)
}

#[cfg(test)]
mod tests {
    use maki_protocol::QuestionOption;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use test_case::test_case;

    use super::*;

    const SCREEN: (u16, u16) = (60, 40);
    const HIDE_KEY: &str = "<M-q>";
    const LONG: &str = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda";
    /// Writes to the clipboard, moves the cursor, turns the text around, and
    /// has Markdown make one more escape.
    const HOSTILE: &str = "\u{1b}]52;c;eA==\u{7}a\r\nb\tc\u{1b}[2J\u{9b}1m\u{202e}漢\u{0}&#27;[2J";

    fn option(label: &str, description: &str) -> QuestionOption {
        QuestionOption {
            label: label.into(),
            description: description.into(),
        }
    }

    fn question(text: &str, header: &str, options: &[(&str, &str)]) -> Question {
        Question {
            question: text.into(),
            header: header.into(),
            options: options.iter().map(|(l, d)| option(l, d)).collect(),
            multi_select: false,
        }
    }

    fn many(question: Question) -> Question {
        Question {
            multi_select: true,
            ..question
        }
    }

    fn one() -> Vec<Question> {
        let options = [
            ("axum", "tokio based, and what the rest uses"),
            ("actix", ""),
        ];
        vec![question("Which **framework**?", "", &options)]
    }

    fn picks() -> Vec<Question> {
        let options = [("auth", ""), ("uploads", ""), ("search", "")];
        vec![many(question("Which features?", "Features", &options))]
    }

    fn two() -> Vec<Question> {
        vec![one().remove(0), picks().remove(0)]
    }

    /// What the last of {keys} did.
    fn press(form: &mut QuestionForm, keys: &str) -> QuestionFormAction {
        parse(keys)
            .map(|key| form.handle_key(key))
            .last()
            .unwrap_or(QuestionFormAction::Consumed)
    }

    /// Keys in the notation of `maki.keymap`, with a space between them.
    fn parse(keys: &str) -> impl Iterator<Item = KeyEvent> {
        keys.split_whitespace()
            .map(|key| KeyEvent::from(Key::parse(key).unwrap()))
    }

    fn draw(form: &mut QuestionForm, (width, height): (u16, u16)) -> (Buffer, Option<Position>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut caret = None;
        terminal
            .draw(|frame| caret = form.view(frame, frame.area()))
            .unwrap();
        (terminal.backend().buffer().clone(), caret)
    }

    fn text(buffer: &Buffer) -> String {
        buffer.content.iter().map(|cell| cell.symbol()).collect()
    }

    fn picked(answers: &[&[&str]]) -> AskAnswer {
        AskAnswer::Question {
            answers: answers
                .iter()
                .map(|labels| labels.iter().map(|&label| label.to_owned()).collect())
                .collect(),
        }
    }

    /// Only the last key ends the form.
    #[test_case(one(), "j k <Down> <CR>", picked(&[&["actix"]]) ; "pick_one")]
    #[test_case(one(), "<PageDown> <CR> h i <S-CR> y o \\ <CR> u <Left> x <CR>", picked(&[&["hi\nyo\nxu"]]) ; "type_an_answer")]
    #[test_case(one(), "<PageDown> <CR> a <Esc> <CR> <CR> <Tab> <PageUp> <Esc>", AskAnswer::Dismissed ; "cancel_the_editor_then_dismiss")]
    #[test_case(one(), "<PageDown> <CR> a <C-c>", AskAnswer::Dismissed ; "ctrl_c_while_typing")]
    #[test_case(picks(), "<CR> j <CR> <CR> j <CR> j <CR> o w n <CR> <CR> <BS> <CR> <Tab> <CR>", picked(&[&["auth", "search", "ow"]]) ; "toggle_and_type")]
    #[test_case(picks(), "<CR> <PageDown> <CR> x <CR> <CR> <BS> <CR> <Right> <S-Tab> <Left> <Tab> <CR>", picked(&[&["auth"]]) ; "take_the_typed_answer_back")]
    #[test_case(two(), "<Left> <CR> <S-Tab> <Tab> <CR> <Tab> <Left> <Right> <CR>", picked(&[&["axum"], &["auth"]]) ; "review")]
    #[test_case(two(), "<Tab> <Tab> <Tab> j <CR>", picked(&[&[], &[]]) ; "skip_all")]
    #[test_case(two(), "<Tab> <Tab> <Esc>", AskAnswer::Dismissed ; "dismiss_the_review")]
    #[test_case(picks(), "j <CR> <M-q> k <CR> <Esc> <C-c> <M-q> k <CR> <Tab> <M-q> <M-q> <CR>", picked(&[&["uploads", "auth"]]) ; "hide_and_show")]
    #[test_case(one(), "<PageDown> <CR> a <M-q> b <Left> <M-q> c <CR>", picked(&[&["ac"]]) ; "hide_while_typing")]
    fn keys_lead_to_an_answer(questions: Vec<Question>, keys: &str, answer: AskAnswer) {
        let mut form = QuestionForm::new(questions);
        let mut actions: Vec<_> = parse(keys).map(|key| form.handle_key(key)).collect();
        assert_eq!(actions.pop(), Some(QuestionFormAction::Answer(answer)));
        let ended = |action: &QuestionFormAction| matches!(action, QuestionFormAction::Answer(_));
        assert!(!actions.iter().any(ended), "{actions:?}");
    }

    /// Clean text on the screen, the host's own spelling in the answer.
    #[test]
    fn an_answer_names_the_option_as_the_host_did() {
        let mut form = QuestionForm::new(vec![question("?", "", &[(HOSTILE, "")])]);
        let answer = picked(&[&[HOSTILE]]);
        assert_eq!(press(&mut form, "<CR>"), QuestionFormAction::Answer(answer));
    }

    /// Every text of the ask is hostile, and typed into the answer as well.
    #[test_case("" ; "selecting")]
    #[test_case("<PageDown> <CR>" ; "typing")]
    #[test_case("<PageDown> <CR> <CR> <Tab> <Tab>" ; "reviewing")]
    #[test_case("<PageDown> <CR> <M-q>" ; "hidden")]
    fn hostile_text_fits_any_size_and_never_reaches_the_terminal_raw(keys: &str) {
        let long = format!("{HOSTILE} {LONG}{HOSTILE}{HOSTILE}");
        let hostile = question(&long, HOSTILE, &[(&long, &long), (&long, ""), ("", &long)]);
        let mut form = QuestionForm::new(vec![many(hostile.clone()), hostile]);
        for key in parse(keys) {
            form.handle_key(key);
            form.handle_paste(&long);
        }
        for (width, height) in (0..40).flat_map(|w| (0..30).map(move |h| (w, h))) {
            let height = form.height(width, height);
            let (buffer, _) = draw(&mut form, (width, height));
            let drawn = text(&buffer);
            assert!(!drawn.contains(char::is_control), "{drawn:?}");
            assert!(!drawn.contains('\u{202e}'), "{drawn:?}");
        }
    }

    #[test_case(&[], "", None ; "nothing_picked")]
    #[test_case(&["<CR>"], "", None ; "a_picked_option_is_not_typed")]
    #[test_case(&["<PageDown> <CR>"], "half a thou", Some("half a thou") ; "still_typing")]
    #[test_case(&["<PageDown> <CR>"], "  ", None ; "only_spaces")]
    #[test_case(&["<PageDown> <CR> a <M-q>"], "for the chat", Some("a") ; "hidden_while_typing")]
    #[test_case(&["<PageDown> <CR> a <CR>", "<PageDown> <CR>"], "b", Some("a\nb") ; "an_earlier_question_too")]
    #[test_case(&["<PageDown> <CR> a <CR> <Left> <PageDown> <CR> b"], "c", Some("abc") ; "a_reopened_answer_counts_once")]
    fn an_ask_settled_elsewhere_hands_back_what_was_typed(
        keys: &[&str],
        pasted: &str,
        draft: Option<&str>,
    ) {
        let mut form = QuestionForm::new(two());
        for keys in keys {
            press(&mut form, keys);
        }
        form.handle_paste(pasted);
        assert_eq!(form.withdraw().as_deref(), draft);
    }

    #[test]
    fn a_paste_lands_only_in_the_typed_answer() {
        let mut form = QuestionForm::new(one());
        assert!(form.handle_paste("dropped"));
        press(&mut form, "<PageDown> <CR>");
        assert!(form.handle_paste("kept"));
        press(&mut form, HIDE_KEY);
        assert!(!form.handle_paste("for the chat"));
        assert_eq!(form.withdraw().as_deref(), Some("kept"));
    }

    /// Super+J has no name a plugin could read, but a form on screen spends it
    /// all the same.
    #[test]
    fn a_key_without_a_name_is_the_chats_only_while_hidden() {
        let unnamed = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::SUPER);
        let mut form = QuestionForm::new(one());
        assert_eq!(form.handle_key(unnamed), QuestionFormAction::Consumed);
        press(&mut form, HIDE_KEY);
        assert_eq!(form.handle_key(unnamed), QuestionFormAction::Passthrough);
    }

    /// A row breaks between characters as a reader sees them.
    #[test_case("漢" ; "wide")]
    #[test_case("e\u{301}" ; "accent")]
    #[test_case("👨\u{200d}👩\u{200d}👧" ; "joined")]
    #[test_case("لا" ; "letters_that_join")]
    fn the_caret_stays_in_sight_in_any_text(grapheme: &str) {
        let mut form = QuestionForm::new(one());
        press(&mut form, "<PageDown> <CR>");
        let typed = grapheme.repeat(12);
        form.handle_paste(&typed);
        for _ in typed.chars() {
            press(&mut form, "<Left>");
            let (buffer, caret) = draw(&mut form, (17, 30));
            assert!(caret.is_some(), "{buffer:?}");
            let drawn: usize = text(&buffer).matches(grapheme).count();
            assert_eq!(drawn, 12, "{buffer:?}");
        }
    }

    /// The host never asks nothing, but another version of it might.
    #[test]
    fn an_ask_without_questions_can_be_sent_back() {
        let mut form = QuestionForm::new(Vec::new());
        draw(&mut form, SCREEN);
        assert_eq!(
            press(&mut form, "<Left> j <Tab>"),
            QuestionFormAction::Consumed
        );
        let answer = QuestionFormAction::Answer(picked(&[]));
        assert_eq!(press(&mut form, "<CR>"), answer);
    }

    #[test_case("?", LONG, "" ; "label")]
    #[test_case("?", "short", LONG ; "description")]
    #[test_case("?", LONG, LONG ; "both")]
    #[test_case(LONG, "short", "" ; "question")]
    fn long_text_is_shown_whole(asked: &str, label: &str, description: &str) {
        let options = [(label, description)];
        let mut form = QuestionForm::new(vec![question(asked, "", &options)]);
        let drawn = text(&draw(&mut form, (30, 30)).0);
        for word in LONG.split(' ') {
            assert!(drawn.contains(word), "{word} is missing from {drawn}");
        }
    }

    #[test]
    fn the_tab_on_screen_stays_in_the_bar() {
        let ask = |n| question("?", &format!("header{n}"), &[]);
        let mut form = QuestionForm::new((0..9).map(ask).collect());
        for n in 0..9 {
            let drawn = text(&draw(&mut form, (30, 20)).0);
            assert!(drawn.contains(&format!("header{n} ")), "{n}: {drawn}");
            press(&mut form, "<Tab>");
        }
        assert!(text(&draw(&mut form, (30, 20)).0).contains(REVIEW_TAB));
    }

    #[test]
    fn it_knows_where_it_was_drawn() {
        let mut form = QuestionForm::new(one());
        assert!(!form.contains(Position::ORIGIN));
        draw(&mut form, SCREEN);
        assert!(form.contains(Position::ORIGIN));
    }

    #[test_case("question_form_selecting", "" ; "selecting")]
    #[test_case("question_form_typing", "<PageDown> <CR> w a r p" ; "typing")]
    #[test_case("question_form_review", "<CR> <CR> <Tab>" ; "review")]
    fn looks(snapshot: &str, keys: &str) {
        let mut form = QuestionForm::new(two());
        press(&mut form, keys);
        let (width, rows) = SCREEN;
        let mut terminal =
            Terminal::new(TestBackend::new(width, form.height(width, rows))).unwrap();
        terminal
            .draw(|frame| {
                form.view(frame, frame.area());
            })
            .unwrap();
        insta::assert_snapshot!(snapshot, terminal.backend());
    }
}
