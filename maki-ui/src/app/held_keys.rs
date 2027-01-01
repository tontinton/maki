//! What becomes of the keys that wait behind a key handler, see [`Typeahead`].

use std::mem;

use super::keyboard::{HELD_KEYS_DROPPED, ctrl_h_to_backspace};
use super::typeahead::{Holder, KeyboardFocus, Pressed, Typeahead};
use super::{App, HELD_KEYS_ABANDONED};
use crate::components::Action;
use crate::repaint::Dirty;
use crate::terminal::ctrl_h_is_backspace;

impl App {
    /// Everything the handler of {ticket} asked of the UI arrived before this,
    /// so the keys typed after it can go now.
    pub(crate) fn keybind_done(&mut self, ticket: u64) -> Vec<Action> {
        if self.typeahead.held_by(&Holder::Ticket(ticket)) {
            self.release_typeahead();
        }
        self.take_actions()
    }

    /// `ev.fallback()` from the handler of {ticket}.
    pub(crate) fn keybind_fallback(&mut self, ticket: u64) -> Vec<Action> {
        self.fall_back(&Holder::Ticket(ticket));
        self.take_actions()
    }

    /// The handler that {holder} waits for passed its key on.
    ///
    /// The press is only still around while it holds the keys typed after it
    /// and neither the keyboard nor the caret has moved. Any later and the
    /// key would land behind those keys, or somewhere the user never aimed
    /// it, like a `!` put in front of the draft.
    pub(super) fn fall_back(&mut self, holder: &Holder) {
        let focus = self.keyboard_focus();
        let input = self.input_at();
        let mode = self.sync_input_mode();
        let Some(mut pressed) = self.typeahead.take_fallback(holder, focus, mode, &input) else {
            tracing::debug!(
                "ev.fallback() dropped: its key no longer holds the keys after it, or the keyboard, the mode, the cursor or the selection moved"
            );
            return;
        };
        // A fallback acts as if nothing bound the key, and an unbound Ctrl+H is
        // Backspace here.
        if let Pressed::Key(key, _) = &mut pressed
            && ctrl_h_is_backspace()
        {
            *key = ctrl_h_to_backspace(*key);
        }
        match pressed {
            Pressed::Key(key, sight) => self.handle_builtin_key(key, sight, mode),
            Pressed::Paste(text) => self.builtin_paste(&text),
        }
        self.typeahead.fell_back(holder, &input, self.input_at());
    }

    pub(super) fn release_typeahead(&mut self) {
        let input = self.input_at();
        if self.typeahead.release(&input, self.keyboard_focus()) {
            self.flash(HELD_KEYS_DROPPED.to_owned());
        }
        self.replay();
    }

    /// The event loop asks for the rest of [`Self::replay`].
    pub(crate) fn replay_typeahead(&mut self) -> Vec<Action> {
        self.replay();
        self.take_actions()
    }

    /// Replays the held keys up to the first one that hands the event loop
    /// actions. An action can move the keyboard, like `/fork` to the new tab,
    /// so the event loop runs them before it asks for the rest, and the keys
    /// after them land where the user typed them.
    pub(super) fn replay(&mut self) {
        while self.actions.is_empty()
            && let Some((msg, sight, turn)) = self.typeahead.next()
        {
            self.handle_msg(msg, sight, &turn);
        }
    }

    /// The keys held for a key handler, for the tab the keyboard moves to.
    /// Replaying them here would send them, Enter and all, to a tab the user
    /// already left. They keep waiting there for the same handler, which is
    /// usually still at work on that tab after switching to it. Keys no
    /// handler holds any more replay there, see [`Self::replay_typeahead`].
    pub(crate) fn hand_typeahead_to(&mut self, to: &mut App) {
        // A modal or a prompt already open on that tab is not where these
        // keys were typed, so it must not take them.
        let focus = KeyboardFocus {
            prompts: None,
            ..to.keyboard_focus()
        };
        let input = to.input_at();
        to.typeahead
            .adopt(mem::take(&mut self.typeahead), focus, input);
    }

    /// The chat is on the screen again, see [`Typeahead::behind_a_terminal`].
    pub(crate) fn back_from_terminal(&mut self) {
        self.typeahead = Typeahead::behind_a_terminal();
    }

    pub(super) fn tick_typeahead(&mut self) -> Dirty {
        if !self.typeahead.stale(|| self.keyboard_focus()) {
            return Dirty::NO;
        }
        let is_lost = self.typeahead.holds_for_window();
        self.release_typeahead();
        // The window may have taken those on their way, so they cannot be typed again.
        if is_lost {
            self.flash(HELD_KEYS_ABANDONED.to_owned());
        }
        Dirty::YES
    }
}
