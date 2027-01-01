//! What the tab does as the host answers what it asked. It shows nearly all of that as done
//! from the start, so an answer mostly says only what has to be undone, and why.

use maki_lua::MoveOutcome;
use maki_protocol::outbox::Acked;
use maki_protocol::{BtwUpdate, CommandAck, PlanAct, QueueItemId, SessionView};

use super::{App, QueuedMessage};
use crate::agent::End;
use crate::agent::notes::{in_full, in_short, is_of_the_link};
use crate::agent::shared_queue::Asked;

/// Why no plugin got what the user typed for one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NotTaken {
    pub(crate) why: String,
    /// The way to the host lost it, so it may go out again. The host itself would only
    /// refuse it once more.
    pub(crate) is_link_lost: bool,
}

impl App {
    /// All that came of it was told ahead.
    pub(crate) fn answered(&mut self, asked: Asked, acked: Acked) {
        let error = acked.as_ref().err();
        let note = error.and_then(|error| self.queue.tab.refusal(&asked, error, &self.view));
        self.queue.tab.answered(&asked, &acked, &self.view);
        match (asked, acked) {
            (Asked::Item(_), _) => self.settle_status(),
            (Asked::Change(_), _) => self.follow_config(),
            // The list shows a switch as done from the key on.
            (Asked::McpToggle, Err(_)) => self.mcp_picker.show(&self.view),
            (Asked::Btw(id), Err(error)) => {
                let message = in_full(&error);
                self.hear_btw(id, BtwUpdate::Failed { message });
            }
            (Asked::Plan(PlanAct::Take), Ok(_)) => {
                let actions = self.plan_taken();
                self.pending_actions.extend(actions);
            }
            (Asked::Plan(PlanAct::Dismiss), _) => {}
            (Asked::Plan(_), Err(error)) => self.plan_refused(in_short(&error)),
            (Asked::Move(told), acked) => {
                let _ = told.send(match acked {
                    Ok(_) => MoveOutcome::Moved,
                    Err(error) => MoveOutcome::NotMovable(in_short(&error)),
                });
            }
            (Asked::Ui(command), acked) => {
                let took = match acked {
                    Ok(CommandAck::Took { count }) => Ok(count),
                    Ok(_) => Ok(0),
                    Err(error) => Err(NotTaken {
                        why: in_short(&error),
                        is_link_lost: is_of_the_link(&error),
                    }),
                };
                self.host_answered(&command, took);
            }
            // The rest says by itself what the user has to hear.
            (Asked::Rewind(key), Ok(_)) => return self.rewind_taken(&key),
            (Asked::Rewind(key), Err(error)) if is_of_the_link(&error) => {
                return self.rewind_lost(&key, in_full(&error));
            }
            (Asked::Rewind(_), Err(error)) => return self.rewind_skipped(in_full(&error)),
            (Asked::SubagentSend { child, message }, _) => {
                return self.message_answered(&child, &message, note.as_deref());
            }
            (Asked::Shell { id, .. }, _) => {
                if let Some(note) = note {
                    self.shell_refused(&id, &note);
                }
                return;
            }
            _ => {}
        }
        if let Some(note) = note {
            self.flash(note);
        }
    }

    /// The tab hears no more of the session.
    pub(crate) fn hear_last(&mut self, end: End) {
        let gone = self.queue.tab.gone_with(end, &self.view);
        let (items, notes): (Vec<QueueItemId>, Vec<String>) = gone.into_iter().unzip();
        self.queue.tab.lost(&items, &self.view);
        self.settle_status();
        if let Some(note) = notes.into_iter().next_back() {
            self.flash(note);
        }
    }

    /// See [`TabQueue::has_drained`](crate::agent::TabQueue::has_drained).
    pub(crate) fn has_drained(&self) -> bool {
        self.queue.tab.has_drained(&self.view)
    }

    /// See [`TabQueue::take_unrun`](crate::agent::TabQueue::take_unrun).
    pub(crate) fn take_unrun(&mut self) -> Vec<(QueueItemId, QueuedMessage)> {
        let is_blank = !self.has_content();
        self.queue.tab.take_unrun(&self.view, is_blank)
    }

    /// The session as its host told it.
    pub(crate) fn told(&self) -> &SessionView {
        &self.view
    }

    pub(crate) fn into_told(self) -> SessionView {
        self.view
    }
}
