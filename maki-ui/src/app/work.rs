//! Whether the session works, and how the user stops it.

use super::{App, MAIN_CHAT};
use crate::agent::shared_queue::is_of_a_plugin;
use crate::app::tasks::{TaskOutcome, TaskStatus};
use crate::chat::{CANCELLED_TEXT, ERROR_TEXT};
use crate::components::status_bar::Motion;
use crate::components::{DisplayMessage, DisplayRole, ExitRequest, Overlay, Status};

pub(crate) const CANCEL_MSG: &str = "Cancelled.";
pub(super) const MISSING_TOOL_COMPLETION: &str =
    "Tool did not report completion before the turn ended";

impl App {
    /// True while something goes on without the user. Once it turns false
    /// Maki waits on them, and that is when a finished turn notifies. It never
    /// blocks input: the bar spins and the session reads "working", but a new
    /// prompt still starts right away.
    ///
    /// The calls that owe a result count, so a task whose tab already closed leaves
    /// no idle gap. As one ends, the host says ahead that its result starts a run.
    pub(crate) fn is_working(&self) -> bool {
        if self.is_over() {
            return false;
        }
        self.runs_turn()
            || self.running_background_tasks().next().is_some()
            || !self.view.background.is_empty()
            || self.is_plan_read()
            || self.view.wakes && !self.holds_wakes()
    }

    /// Queued input counts as a turn. The agent loop starts its run by itself,
    /// and restored queue items never pass through `start_run`, so the status
    /// alone would miss them.
    fn runs_turn(&self) -> bool {
        self.in_turn() || !self.queue.tab.is_empty(&self.view)
    }

    /// Whether Esc has something to stop in the main chat.
    pub(super) fn is_stoppable(&self) -> bool {
        self.in_turn() || self.awaits_wake()
    }

    /// Whether the host is about to start the run of a result, or did and the tab has yet to
    /// hear of it. Only a cancel of all stops that one, so it does not count while another
    /// client has a prompt queued, which would drop too. One of a plugin does with any Esc.
    fn awaits_wake(&self) -> bool {
        let mut queued = self.view.queue.iter();
        self.view.wakes
            && !self.is_over()
            && !self.holds_wakes()
            && self.open_run().is_none()
            && queued
                .all(|queued| self.queue.tab.is_own(queued.by.as_ref()) || is_of_a_plugin(queued))
    }

    /// Whether a result has to wait for the user, for a reason that the host cannot know.
    /// So the tab tells it, see [`TabQueue::sync_hold`]. The host knows its own asks, the
    /// queue and a rewind on its way.
    ///
    /// The user goes first at a form, and as long as there is text to recover after an
    /// agent error. A failed `--exit-on-done` turn ends the tab, which would only cut the
    /// run.
    ///
    /// [`TabQueue::sync_hold`]: crate::agent::shared_queue::TabQueue::sync_hold
    pub(super) fn holds_wakes(&self) -> bool {
        let is_at_a_form =
            self.pack_review.is_open() || self.plan_form_open() || self.float_mgr.needs_input();
        is_at_a_form
            || !self.recoverable_queue.is_empty()
            || self.exit_request == ExitRequest::Error
    }

    /// Whether the agent behind the chat in front is at work: the main
    /// chat's turn, or a task still working. The main chat waiting on a
    /// background task is not, since a prompt starts right away.
    pub(super) fn active_chat_working(&self) -> bool {
        if self.is_main_chat() {
            self.is_stoppable()
        } else {
            self.chats[self.active_chat].task_status() == TaskStatus::Working
        }
    }

    pub(super) fn status_motion(&self) -> Motion<'_> {
        Motion {
            working: self.is_working(),
            retry: self.retry_info.as_ref(),
            trouble: self.link_trouble(),
        }
    }

    /// Esc. Nobody is notified of an end the user made.
    pub(super) fn handle_cancel(&mut self) {
        let stops_wake = self.awaits_wake();
        // What the run still says draws nothing, see [`Self::follow`].
        self.root_cut = true;
        self.retry_info = None;
        self.close_all_overlays();
        self.finish_subagents(TaskOutcome::Cancelled, CANCELLED_TEXT);
        self.stop_shells();
        for chat in self.chats.iter_mut().filter(|c| c.plugin.is_none()) {
            chat.flush();
            chat.cancel_in_progress();
        }
        self.main_chat()
            .push(DisplayMessage::new(DisplayRole::Error, CANCEL_MSG.into()));
        self.queue.cancel(&self.view, stops_wake);
        // Nothing is due for the user any more, so the next key meets an idle tab. If the
        // host could not stop it, its run still shows.
        self.view.wakes &= !stops_wake;
        self.recoverable_queue.clear();
        self.status = Status::Idle;
        self.notifications.reset();
    }

    pub(super) fn handle_subagent_cancel(&mut self) {
        if self.is_over() {
            return self.flash(self.why_over().into());
        }
        // One that ended by now has nothing to stop.
        let _ = self.stop_task(&self.active_task_id());
    }

    /// Marks the subagent chats of the turn that are still running as ended.
    fn finish_subagents(&mut self, outcome: TaskOutcome, text: &str) {
        for (_, idx) in self.chat_index.drain() {
            if !self.chats[idx].is_finished() {
                self.chats[idx].mark_finished(outcome, text);
            }
        }
    }

    /// Terminalizes every tool left in progress when a turn ends, sparing
    /// shell commands that outlive the agent.
    pub(super) fn terminalize_turn(&mut self, message: &str) {
        self.finish_subagents(TaskOutcome::Error, ERROR_TEXT);
        let shells = self.running_shell_rows();
        self.chats[MAIN_CHAT].fail_in_progress_except(message.into(), &shells);
        for chat in self.chats.iter_mut().skip(1).filter(|c| c.plugin.is_none()) {
            chat.fail_in_progress_with_message(message.into());
        }
    }
}
