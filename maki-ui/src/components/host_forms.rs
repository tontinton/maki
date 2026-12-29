//! The questions of the model of a host on another machine. In this process a plugin draws
//! them. The permission prompt draws the other asks.

use std::collections::VecDeque;

use crossterm::event::KeyEvent;
use maki_protocol::{Ask, AskAnswer, AskId};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use super::Overlay;
use super::permission_prompt::Withdrawn;
use super::question_form::{QuestionForm, QuestionFormAction};

struct Pending {
    ask: AskId,
    form: QuestionForm,
}

#[derive(Default)]
pub(crate) struct HostForms {
    /// The front is the one on screen.
    queue: VecDeque<Pending>,
}

impl Overlay for HostForms {
    /// A question put aside is not in the way of the chat.
    fn is_open(&self) -> bool {
        self.front().is_some_and(|form| !form.is_hidden())
    }

    /// Only the host says that an ask is over: one of a task in the background outlives the
    /// run that a cancel cuts.
    fn close(&mut self) {
        if let Some(form) = self.front_mut() {
            form.put_aside();
        }
    }

    fn is_prompting(&self) -> bool {
        self.is_open()
    }

    fn is_modal(&self) -> bool {
        false
    }
}

impl HostForms {
    /// Leaves an ask no form is for.
    pub(crate) fn push(&mut self, ask: AskId, asked: Ask) {
        if let Ask::Question { questions, .. } = asked {
            let form = QuestionForm::new(questions);
            self.queue.push_back(Pending { ask, form });
        }
    }

    fn front(&self) -> Option<&QuestionForm> {
        self.queue.front().map(|pending| &pending.form)
    }

    fn front_mut(&mut self) -> Option<&mut QuestionForm> {
        self.queue.front_mut().map(|pending| &mut pending.form)
    }

    pub(crate) fn asks(&self) -> impl Iterator<Item = &AskId> {
        self.queue.iter().map(|pending| &pending.ask)
    }

    pub(crate) fn holds(&self, ask: &AskId) -> bool {
        self.asks().any(|held| held == ask)
    }

    /// The host settled `ask` without an answer from here.
    pub(crate) fn withdraw(&mut self, ask: &AskId) -> Option<Withdrawn> {
        let at = self.queue.iter().position(|pending| pending.ask == *ask)?;
        let draft = self.queue.remove(at)?.form.withdraw();
        Some(Withdrawn { draft })
    }

    /// The question waits for its answer behind a notice above the chat input.
    pub(crate) fn is_hidden(&self) -> bool {
        self.front().is_some_and(QuestionForm::is_hidden)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Option<(AskId, AskAnswer)> {
        match self.front_mut()?.handle_key(key) {
            QuestionFormAction::Answer(answer) => Some((self.queue.pop_front()?.ask, answer)),
            QuestionFormAction::Consumed | QuestionFormAction::Passthrough => None,
        }
    }

    /// Whether `key` brought back a question the user put aside.
    pub(crate) fn comes_back(&mut self, key: KeyEvent) -> bool {
        self.front_mut().is_some_and(|form| {
            form.is_hidden() && form.handle_key(key) == QuestionFormAction::Consumed
        })
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        if let Some(form) = self.front_mut() {
            form.handle_paste(text);
        }
    }

    pub(crate) fn scroll(&mut self, delta: i32) {
        if let Some(form) = self.front_mut() {
            form.scroll(delta);
        }
    }

    pub(crate) fn scroll_to(&mut self, position: u32) {
        if let Some(form) = self.front_mut() {
            form.scroll_to(position);
        }
    }

    pub(crate) fn contains(&self, pos: Position) -> bool {
        self.front().is_some_and(|form| form.contains(pos))
    }

    pub(crate) fn height(&self, width: u16, screen_rows: u16) -> u16 {
        self.front()
            .map_or(0, |form| form.height(width, screen_rows))
    }

    /// Returns the cell the caret of a typed answer was painted in.
    pub(crate) fn view(&mut self, frame: &mut Frame, area: Rect) -> Option<Position> {
        self.front_mut()?.view(frame, area)
    }
}
