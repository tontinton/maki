//! The asks of a host on another machine that the permission prompt does not draw: the
//! questions of the model, and whether to trust the folder of the session. In this process
//! a plugin draws the first and the binary the second.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use maki_protocol::{Ask, AskAnswer, AskId};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use super::Overlay;
use super::permission_prompt::Withdrawn;
use super::question_form::{QuestionForm, QuestionFormAction};
use super::trust_form::TrustForm;
use crate::repaint::Cadence;

/// How long nobody typed before the trust question takes a key. One `y` loads the project's
/// code, so the end of a sentence typed for the chat must not reach it.
const QUIET: Duration = Duration::from_millis(500);

enum Form {
    Question(Box<QuestionForm>),
    Trust(TrustForm),
}

struct Pending {
    ask: AskId,
    form: Form,
}

#[derive(Default)]
pub(crate) struct HostForms {
    host: Arc<str>,
    /// The front is the one on screen.
    queue: VecDeque<Pending>,
    /// Since when the front one is on screen and no key was typed at something else.
    /// `None` until it was drawn.
    quiet_since: Option<Instant>,
}

impl Overlay for HostForms {
    /// A question put aside is not in the way of the chat.
    fn is_open(&self) -> bool {
        self.front().is_some() && !self.is_hidden()
    }

    /// Only the host says that an ask is over: one of a task in the background outlives the
    /// run that a cancel cuts.
    fn close(&mut self) {
        if let Some(Form::Question(form)) = self.front_mut() {
            form.put_aside();
        }
    }

    fn is_prompting(&self) -> bool {
        self.is_open()
    }

    fn is_modal(&self) -> bool {
        false
    }

    /// The trust question says when it listens, which only the clock tells.
    fn cadence(&self) -> Cadence {
        Cadence::when(self.is_open() && !self.listens(), Cadence::SPINNER)
    }
}

impl HostForms {
    pub(crate) fn of(host: Arc<str>) -> Self {
        Self {
            host,
            ..Self::default()
        }
    }

    /// Leaves an ask no form is for.
    pub(crate) fn push(&mut self, ask: AskId, asked: Ask) {
        let form = match asked {
            Ask::Question { questions, .. } => {
                Form::Question(Box::new(QuestionForm::new(questions)))
            }
            Ask::Trust {
                path,
                present,
                added,
            } => {
                let folder = format!("{}:{}", self.host, path.display());
                Form::Trust(TrustForm::new(&folder, &present, &added))
            }
            Ask::Permission(_) | Ask::Auth { .. } | Ask::Plugin { .. } | Ask::Unknown(_) => {
                return;
            }
        };
        self.queue.push_back(Pending { ask, form });
    }

    fn front(&self) -> Option<&Form> {
        self.queue.front().map(|pending| &pending.form)
    }

    fn front_mut(&mut self) -> Option<&mut Form> {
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
        let draft = match self.take(at)?.form {
            Form::Question(form) => form.withdraw(),
            Form::Trust(_) => None,
        };
        Some(Withdrawn { draft })
    }

    fn take(&mut self, at: usize) -> Option<Pending> {
        if at == 0 {
            self.quiet_since = None;
        }
        self.queue.remove(at)
    }

    /// The question waits for its answer behind a notice above the chat input.
    pub(crate) fn is_hidden(&self) -> bool {
        matches!(self.front(), Some(Form::Question(form)) if form.is_hidden())
    }

    pub(crate) fn asks_for_trust(&self) -> bool {
        matches!(self.front(), Some(Form::Trust(_)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Whether a key is for the form on screen.
    pub(crate) fn listens(&self) -> bool {
        self.listens_at(Instant::now())
    }

    fn listens_at(&self, now: Instant) -> bool {
        let is_quiet = || {
            let since = self.quiet_since;
            since.is_some_and(|since| now.saturating_duration_since(since) >= QUIET)
        };
        self.is_open() && (!self.asks_for_trust() || is_quiet())
    }

    /// The user typed at what was there before the form.
    pub(crate) fn note_key(&mut self) {
        if !self.listens()
            && let Some(since) = &mut self.quiet_since
        {
            *since = Instant::now();
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Option<(AskId, AskAnswer)> {
        let answer = match self.front_mut()? {
            Form::Question(form) => match form.handle_key(key) {
                QuestionFormAction::Answer(answer) => answer,
                QuestionFormAction::Consumed | QuestionFormAction::Passthrough => return None,
            },
            Form::Trust(form) => form.handle_key(key)?,
        };
        Some((self.take(0)?.ask, answer))
    }

    /// Whether `key` brought back a question the user put aside.
    pub(crate) fn comes_back(&mut self, key: KeyEvent) -> bool {
        match self.front_mut() {
            Some(Form::Question(form)) if form.is_hidden() => {
                form.handle_key(key) == QuestionFormAction::Consumed
            }
            _ => false,
        }
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        if let Some(Form::Question(form)) = self.front_mut() {
            form.handle_paste(text);
        }
    }

    pub(crate) fn scroll(&mut self, delta: i32) {
        match self.front_mut() {
            Some(Form::Question(form)) => form.scroll(delta),
            Some(Form::Trust(form)) => form.scroll(delta),
            None => {}
        }
    }

    pub(crate) fn scroll_to(&mut self, position: u32) {
        match self.front_mut() {
            Some(Form::Question(form)) => form.scroll_to(position),
            Some(Form::Trust(form)) => form.scroll_to(position),
            None => {}
        }
    }

    pub(crate) fn contains(&self, pos: Position) -> bool {
        match self.front() {
            Some(Form::Question(form)) => form.contains(pos),
            Some(Form::Trust(form)) => form.contains(pos),
            None => false,
        }
    }

    pub(crate) fn height(&self, width: u16, screen_rows: u16) -> u16 {
        match self.front() {
            Some(Form::Question(form)) => form.height(width, screen_rows),
            Some(Form::Trust(form)) => form.height(width, screen_rows),
            None => 0,
        }
    }

    /// Returns the cell the caret of a typed answer was painted in.
    pub(crate) fn view(&mut self, frame: &mut Frame, area: Rect) -> Option<Position> {
        self.quiet_since.get_or_insert_with(Instant::now);
        let listens = self.listens();
        match self.front_mut()? {
            Form::Question(form) => form.view(frame, area),
            Form::Trust(form) => {
                form.view(frame, area, listens);
                None
            }
        }
    }

    /// As if nobody typed for long enough.
    #[cfg(test)]
    pub(crate) fn wait_out_the_quiet(&mut self) {
        if let Some(since) = &mut self.quiet_since {
            *since -= QUIET;
        }
    }
}
