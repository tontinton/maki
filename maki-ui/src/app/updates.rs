//! What a tab does about each word of its host.

use std::mem;

use maki_protocol::{BtwId, BtwUpdate};

use super::App;
use crate::agent::HostUpdate;
use crate::components::Action;

impl App {
    /// Returns what the event loop has to do about `update`.
    pub(crate) fn take_in(&mut self, update: HostUpdate) -> Vec<Action> {
        match update {
            HostUpdate::Session(told) => {
                if self.is_own_cut(&told) {
                    self.begins_work();
                }
                self.follow(*told);
            }
            HostUpdate::Resync(view) => {
                let missed_end = self.missed_end(&view);
                self.notifications.resync(&view);
                self.resync(view);
                if let Some(told) = missed_end {
                    self.follow(told);
                }
            }
            HostUpdate::Answered(asked, acked) => self.answered(asked, acked),
            HostUpdate::Subscribed(id) => self.queue.tab.subscribed(id),
            HostUpdate::Over(end) => self.hear_last(end),
        }
        // Also after a run Esc cut: an end the user saw may wait for this.
        if self.has_drained() {
            self.notifications.on_drain();
        }
        // What a plugin asked for acts ahead of the next word of the host.
        mem::take(&mut self.pending_actions)
    }

    /// An answer of a `/btw`. Has the host stop once nobody reads it.
    pub(super) fn hear_btw(&mut self, id: BtwId, update: BtwUpdate) {
        if !self.btw_modal.hear(&id, update) {
            self.queue.tab.cancel_btw(id);
        }
    }

    /// Whatever the last run ended with is old news, and so is an `exit_on_done` exit that
    /// still waited on its drain.
    pub(crate) fn begins_work(&mut self) {
        if self.notifications.waiting_for_drain() {
            self.clear_exit_request();
        }
        self.notifications.reset();
    }
}
