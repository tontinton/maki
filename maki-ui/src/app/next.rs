//! What the user types while the host opens the session the tab goes to, as for `/new` and
//! `/fork`, and what the tab of a session gets that takes the place of one whose host ended or
//! was dialed anew.

use std::mem;

use crossterm::event::{KeyCode, KeyEvent};
use maki_protocol::{QueueItemId, TEXT_GAP};

use super::plan_form::Implement;
use super::session::{turn_writers, unknown_writer};
use super::{App, MAIN_CHAT, Msg, QueuedMessage};
use crate::components::Action;
use crate::components::input::Draft;
use crate::components::keybindings::key;
use crate::storage_writer::TEXT_GAP;

const STILL_OPENING_MSG: &str = "the new session is still on its way";
pub(crate) const STAYED_MSG: &str = "stayed in this session";
pub(crate) const HOST_ENDED_MSG: &str =
    "The host ended, and with it all that ran. What waited stands in the input";
pub(crate) const UNSENT_DRAFT: &str = "Not sent, still in the input";

/// What a tab hands to the one that opens its session again, and no host has for sure.
#[derive(Clone)]
pub struct InputLeft {
    typed: Draft,
    /// The prompts it sent and heard of no run with.
    unrun: Vec<(QueueItemId, QueuedMessage)>,
}

impl InputLeft {
    /// For the user, if no tab comes that has it in its box.
    pub(crate) fn note(&self) -> Option<String> {
        let sent = self.unrun.iter().map(|(_, message)| &*message.text);
        let texts = sent.chain([&*self.typed.text]);
        let texts: Vec<&str> = texts.filter(|text| !text.is_empty()).collect();
        (!texts.is_empty()).then(|| format!("{UNSENT_DRAFT}: {}", texts.join(TEXT_GAP)))
    }
}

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

/// Whether `text` is one of those that stand in `whole`, each apart from the next. The file of
/// a session has no ids of what waited, so nothing else says it.
fn stands_in(whole: &str, text: &str) -> bool {
    let apart = |text: &str| format!("{TEXT_GAP}{text}{TEXT_GAP}");
    apart(whole).contains(&apart(text))
}

impl App {
    /// Why the host cannot open another session now.
    pub(crate) fn cannot_open(&self) -> Option<&'static str> {
        match self.is_awaiting_next() {
            true => Some(STILL_OPENING_MSG),
            false if self.is_awaiting_reopen() => Some(self.why_over()),
            false => self.out_of_reach(),
        }
    }

    /// This tab has the session of `before` as the next host found it in its file. Nothing runs
    /// by itself: the box has what the host kept of it, each of the `unrun` prompts that tab
    /// sent, and what was typed there.
    pub(crate) fn take_over(
        &mut self,
        before: &mut Self,
        unrun: Vec<(QueueItemId, QueuedMessage)>,
    ) {
        self.show_notice(HOST_ENDED_MSG.into());
        self.host_windows.copies = mem::take(&mut before.host_windows.copies);
        self.lose_copies();
        self.go_on_from(before.input_left(unrun));
    }

    /// The input of a tab that goes, with the `unrun` prompts it sent.
    pub(crate) fn input_left(&mut self, unrun: Vec<(QueueItemId, QueuedMessage)>) -> InputLeft {
        self.set_active_chat(MAIN_CHAT);
        let typed = self.input_box.swap_draft(Draft::default());
        InputLeft { typed, unrun }
    }

    /// The input goes on as the tab before on this session left it. None of it is sent.
    pub(crate) fn go_on_from(&mut self, InputLeft { typed, unrun }: InputLeft) {
        // He went on with the draft after the host had stored it.
        if typed.text.contains(self.input_box.buffer.value()) {
            drop(self.input_box.swap_draft(Draft::default()));
        }
        self.keep_unrun(unrun, typed);
    }

    /// The session does not come back, and the box has what the tab sent and no run took.
    pub(crate) fn take_back(&mut self, unrun: Vec<(QueueItemId, QueuedMessage)>) {
        let items: Vec<QueueItemId> = unrun.iter().map(|(item, _)| item.clone()).collect();
        self.queue.settled(&items, &self.view);
        let InputLeft { typed, unrun } = self.input_left(unrun);
        self.keep_unrun(unrun, typed);
    }

    /// Whether the host has the prompt in its queue, in a run or behind one.
    fn is_known_there(&self, item: &QueueItemId) -> bool {
        let mut runs = self.view.root.runs.iter();
        let mut transcript = self.view.root.transcript.iter();
        self.view.queue.iter().any(|queued| queued.id == *item)
            || runs.any(|record| record.cause.items().contains(item))
            || transcript.any(|told| told.id.0 == item.0)
    }

    /// Puts `unrun` behind what the box holds, less what stands in there or what the host has
    /// after all, and `typed` behind that.
    fn keep_unrun(&mut self, unrun: Vec<(QueueItemId, QueuedMessage)>, mut typed: Draft) {
        let held = self.input_box.buffer.value().to_owned();
        for (item, QueuedMessage { text, images }) in unrun {
            if self.is_known_there(&item) {
                continue;
            }
            // The file has none.
            for image in images {
                self.input_box.attach_image(image);
            }
            if !text.is_empty() && !stands_in(&held, &text) {
                self.hold(&text);
                self.input_box.buffer.insert_text(TEXT_GAP);
                // A plugin may have sent it, and Enter would run it by now.
                if let Some(writers) = turn_writers(&text) {
                    self.input_box.buffer.add_writer(&unknown_writer(writers));
                }
            }
        }
        if self.input_box.is_empty() {
            drop(self.input_box.swap_draft(typed));
        } else {
            if stands_in(&held, &typed.text) {
                typed.text.clear();
            }
            self.add_below(typed, Self::hold);
        }
        self.input_box.buffer.move_to_end();
    }

    /// Joins all of `typed` to what the box holds, its text by `put`.
    pub(super) fn add_below(&mut self, typed: Draft, put: fn(&mut Self, &str)) {
        if !typed.text.is_empty() {
            put(self, &typed.text);
            for writer in typed.writers().iter() {
                self.input_box.buffer.add_writer(writer);
            }
        }
        for image in typed.images {
            self.input_box.attach_image(image);
        }
    }

    /// Puts `text` behind what the box holds, apart from it.
    pub(super) fn hold(&mut self, text: &str) {
        let buffer = &mut self.input_box.buffer;
        buffer.move_to_end();
        if !buffer.is_empty() && !buffer.value().ends_with(TEXT_GAP) {
            buffer.insert_text(TEXT_GAP);
        }
        buffer.insert_text(text);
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
            self.add_below(typed, Self::keep_draft);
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
        } else {
            self.add_below(typed, Self::keep_draft);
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
