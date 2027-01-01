//! What the user types while the host opens the session the tab goes to, as for `/new` and
//! `/fork`.

use crossterm::event::{KeyCode, KeyEvent};

use super::plan_form::Implement;
use super::session::turn_writers;
use super::{App, MAIN_CHAT, Msg};
use crate::components::Action;
use crate::components::input::Draft;
use crate::components::keybindings::key;

const STILL_OPENING_MSG: &str = "the new session is still on its way";
pub(crate) const STAYED_MSG: &str = "stayed in this session";

/// The host opens the session this tab goes to, which takes a round trip at least. What
/// the user types until then is for that one.
#[derive(Default)]
pub(super) struct Next {
    /// The last key was an Enter.
    submits: bool,
    /// What the box had before, which stays with the session it was typed for.
    left: Draft,
}

/// What a tab hands to the one that comes after it.
pub(crate) struct Typed {
    /// See [`App::hand_on_draft`].
    left: Draft,
    draft: Draft,
    submits: bool,
    first: Option<Implement>,
}

impl App {
    /// Why the host cannot open another session now.
    pub(crate) fn cannot_open(&self) -> Option<&'static str> {
        match self.is_awaiting_next() {
            true => Some(STILL_OPENING_MSG),
            false => self.out_of_reach(),
        }
    }

    /// From here on what the user types is for the session the host opens.
    pub(crate) fn awaits_next(&mut self) {
        self.set_active_chat(MAIN_CHAT);
        self.next = Some(Next {
            submits: false,
            left: self.input_box.swap_draft(Draft::default()),
        });
    }

    /// The user stays in this session. The box has its draft again, and below that what he
    /// typed for the next one, and what that was to start with.
    pub(crate) fn stay(&mut self) {
        let first = self.first.take();
        let Some(Next { left, .. }) = self.next.take() else {
            return;
        };
        if !(left.text.is_empty() && left.images.is_empty()) {
            let typed = self.input_box.swap_draft(left);
            if !typed.text.is_empty() {
                self.keep_draft(&typed.text);
            }
        }
        // The host let go of the plan already, so only this has it carried out.
        if let Some(first) = first {
            self.keep_draft(&first.prompt);
        }
    }

    pub(crate) fn is_awaiting_next(&self) -> bool {
        self.next.is_some()
    }

    /// The host opened none. What was typed for it stays where it is, unsent.
    pub(crate) fn no_next(&mut self, why: String) {
        self.stay();
        self.flash(why);
    }

    /// The tab of the next session is here, and gets what was typed for it.
    pub(crate) fn take_typed(&mut self) -> Typed {
        let Next { submits, left } = self.next.take().unwrap_or_default();
        Typed {
            left: Draft::default(),
            draft: self.input_box.swap_draft(left),
            submits,
            first: self.first.take(),
        }
    }

    /// The tab goes. A session without a message is gone with it, so what stood in the box
    /// goes along ahead of what was `typed` for the next one.
    pub(crate) fn hand_on_draft(&mut self, typed: &mut Typed) {
        if !self.has_content() {
            typed.left = self.input_box.swap_draft(Draft::default());
        }
    }

    /// Goes on with what the user `typed` in the tab before, below the `draft` the session
    /// starts with, or the one the host kept of it. That one he may have forgotten, so
    /// nothing is sent along with it.
    pub(crate) fn go_on_with(&mut self, draft: Option<String>, typed: Typed) -> Vec<Action> {
        let Typed {
            left,
            draft: typed,
            submits,
            first,
        } = typed;
        let first = first.map(|first| self.carry_out(first));
        let mut actions = first.unwrap_or_default();
        if !(left.text.is_empty() && left.images.is_empty()) {
            drop(self.input_box.swap_draft(left));
        }
        let submits = submits && (draft.is_some() || self.input_box.is_empty());
        if let Some(draft) = draft {
            self.restore_input(&draft, turn_writers(&draft));
        }
        if self.input_box.is_empty() {
            drop(self.input_box.swap_draft(typed));
        } else if !typed.text.is_empty() {
            self.keep_draft(&typed.text);
        }
        self.input_box.buffer.move_to_end();
        if submits {
            actions.extend(self.update(Msg::Key(KeyCode::Enter.into())));
        }
        actions
    }

    /// Keeps `key` from the session the user is about to leave. Only what sends has to
    /// wait, so typing shows at once.
    pub(super) fn holds_for_next(&mut self, key: KeyEvent) -> bool {
        let Some(next) = &mut self.next else {
            return false;
        };
        if key::QUIT.matches(key) {
            self.no_next(STAYED_MSG.into());
            return true;
        }
        // Whatever comes behind the Enter was not meant to go with it.
        next.submits = key.code == KeyCode::Enter && key.modifiers.is_empty();
        next.submits
    }
}
