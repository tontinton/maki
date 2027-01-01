//! What the driver makes of the events of the agent: the recorder hears of each first, then the
//! clients, and then the session goes on.

use maki_agent::{AgentEvent, Envelope};
use maki_protocol::{
    AskResolver, BackgroundTask, PermissionAsk, SessionEvent, SubscriptionId, ToolCall, ToolCallId,
    ToolStatus,
};
use maki_storage::now_millis;
use serde_json::Value;

use super::Driver;
use super::plan::went_well;
use super::queue::opens;
use crate::clock::epoch_ms;
use crate::host::log::EventLog;
use crate::persist::Recorder;
use crate::projection::{self, Child, Input, Projected};

/// What is left to do once the clients were told of an event.
enum Then {
    Nothing,
    TellSpend,
    AskPermission(Box<PermissionAsk>),
    AskLogin,
    /// A rewind a client asked for is through. `None` for one that missed.
    EndRewind(Option<Cut>),
}

struct Cut {
    emptied: bool,
    context_size: u32,
}

impl Driver {
    /// Not async, like every handler: the session stands still for as long as
    /// one takes.
    pub(super) fn on_envelope(&mut self, envelope: Envelope) {
        let Envelope {
            event, subagent, ..
        } = envelope;
        let subagent = subagent.as_ref();
        self.recorder.record(&event, subagent, &self.log.view);
        match subagent {
            Some(info) => self.inboxes.note(info),
            None if self.hear_root(&event) => return,
            None => {}
        }
        let then = self.then(&event, subagent.is_none());
        let by = match (&then, &event) {
            (Then::EndRewind(_), _) => self.hand.rewinds.pop_front(),
            (_, AgentEvent::ToolDone(done)) if done.backgrounded => self.moves.sender(&done.id),
            _ => None,
        };
        let child = subagent.map(|info| Child {
            info,
            started_at: epoch_ms(info.control.opened()),
        });
        let projected = self.projection.project(Input::Agent {
            event,
            subagent: child,
            at: now_millis(),
        });
        self.publish_projected(projected, by.as_ref());
        match then {
            Then::Nothing => {}
            Then::TellSpend => tell_spend(&self.recorder, &mut self.log),
            Then::AskPermission(ask) => self.ask_permission(ask, subagent),
            Then::AskLogin => self.ask_login(subagent),
            Then::EndRewind(cut) => {
                if let Some(cut) = cut {
                    self.rewound(cut.emptied, cut.context_size);
                }
                self.dispatch();
                self.end_if_drained();
            }
        }
    }

    /// An event of the session itself. `true` if that is all there is to it: the run of the
    /// work that was handed over is open.
    fn hear_root(&mut self, event: &AgentEvent) -> bool {
        if let (AgentEvent::Notice { text }, Some(held)) = (event, &mut self.notices) {
            held.push(text.clone());
        }
        let running = self.root_running();
        let dispatched = &mut self.hand.dispatched;
        if let Some(dispatch) = dispatched.take_if(|_| opens(event, running)) {
            self.start(dispatch);
            return matches!(event, AgentEvent::RunStarted { .. });
        }
        match event {
            AgentEvent::QueueItemConsumed { text, .. } => self.steered(text),
            AgentEvent::ModelKept { spec } => self.on_model_kept(spec.clone()),
            _ => {}
        }
        false
    }

    fn then(&self, event: &AgentEvent, is_root: bool) -> Then {
        match event {
            AgentEvent::TurnComplete(_) => Then::TellSpend,
            AgentEvent::AuthRequired => Then::AskLogin,
            AgentEvent::PermissionRequest {
                id,
                tool,
                scopes,
                reason,
            } => Then::AskPermission(Box::new(PermissionAsk {
                tool_call: ToolCallId(id.clone()),
                tool: tool.to_string(),
                raw_input: Value::Null,
                scopes: scopes.clone(),
                reason: reason.clone(),
                project_answers: self.project_answers.clone(),
            })),
            AgentEvent::HistoryCut {
                keep_through,
                context_size,
            } if is_root => Then::EndRewind(Some(Cut {
                emptied: keep_through.is_none(),
                context_size: *context_size,
            })),
            AgentEvent::RewindMissed if is_root => Then::EndRewind(None),
            _ => Then::Nothing,
        }
    }

    pub(super) fn publish_projected(
        &mut self,
        projected: Vec<Projected>,
        by: Option<&SubscriptionId>,
    ) {
        for Projected { origin, event } in projected {
            match event {
                SessionEvent::RunEnded { ref outcome, .. } => {
                    let went_well = went_well(outcome);
                    let withdrawn = self.router.withdraw_thread(origin.as_ref());
                    let root = origin.is_none();
                    if root {
                        self.note_turn_end(outcome);
                    }
                    // Work already handed over keeps what may join its run.
                    if root && self.hand.dispatched.is_none() {
                        self.end_wake();
                        self.hand.joining = None;
                    }
                    if root {
                        self.tell_wakes();
                        self.announce_plan(went_well);
                    }
                    self.log.publish(origin, by.cloned(), event);
                    self.publish_resolved(withdrawn, AskResolver::Withdrawn);
                    if root {
                        self.settle_unlanded();
                        self.dispatch();
                        self.offer_steering();
                        self.read_plan_after_run(went_well);
                        self.end_if_drained();
                    }
                }
                SessionEvent::ToolCall { ref call } => {
                    let root_call = origin.is_none().then(|| call.id.clone());
                    self.log.publish(origin, by.cloned(), event);
                    if let Some(call) = root_call {
                        self.list_background(&call);
                    }
                    let withdrawn = self.router.withdraw_settled(&self.log.view);
                    self.publish_resolved(withdrawn, AskResolver::Withdrawn);
                }
                SessionEvent::Subagent(ref subagent) => {
                    let child = subagent.origin.child.clone();
                    self.log.publish(origin, by.cloned(), event);
                    let view = &self.log.view;
                    if let Some(subagent) = view.subagents.get(&child) {
                        self.recorder.keep_subagent(subagent, view);
                    }
                }
                _ => self.log.publish(origin, by.cloned(), event),
            }
        }
    }

    /// Keeps the background list in step with the root call `id`, read off the
    /// fold like the rest of the host's state (decision 11). It follows the
    /// call's own event, so a list never names a call nobody announced.
    fn list_background(&mut self, id: &ToolCallId) {
        let view = &self.log.view;
        let running = view
            .root
            .calls
            .get(id)
            .and_then(|state| background_task(&state.call));
        let listed = view.background.iter().position(|task| task.call == *id);
        if listed.map(|at| &view.background[at]) == running.as_ref() {
            return;
        }
        let mut tasks = view.background.clone();
        match (listed, running) {
            (Some(at), Some(task)) => tasks[at] = task,
            (Some(at), None) => {
                tasks.remove(at);
            }
            (None, Some(task)) => {
                // They answer to their plugin from now on, and are stored so.
                let moved_along = view.subagents.values().filter(|subagent| {
                    subagent.origin.parent_tool_call == *id
                        || subagent.parent_call.as_ref() == Some(id)
                });
                for subagent in moved_along {
                    self.recorder.keep_subagent(subagent, view);
                }
                tasks.push(task);
            }
            (None, None) => {}
        }
        let wakes = self.has_wake();
        self.log
            .publish(None, None, SessionEvent::Background { tasks, wakes });
    }
}

/// By the rows of the session file, which have a turn by the time the log tells of it.
pub(super) fn tell_spend(recorder: &Recorder, log: &mut EventLog) {
    let Some(stored) = recorder.session() else {
        return;
    };
    let models = projection::spent_by_model(&stored);
    if models != log.view.spend {
        log.publish(None, None, SessionEvent::Spend { models });
    }
}

/// Whether `event` only streams a piece of what a later one says whole.
pub(super) fn is_piece(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TextDelta { .. }
            | AgentEvent::ThinkingDelta { .. }
            | AgentEvent::ProgressUpdate { .. }
            | AgentEvent::PromptProgress { .. }
            | AgentEvent::ToolOutput { .. }
    )
}

/// What the background list says of a root call, `None` unless it runs there.
/// Its status is the work's, where the call's own is its receipt's.
fn background_task(call: &ToolCall) -> Option<BackgroundTask> {
    let started_at = call.moved_at.filter(|_| call.backgrounded)?;
    Some(BackgroundTask {
        call: call.id.clone(),
        tool: call.tool.clone(),
        name: call.summary.clone().unwrap_or_else(|| call.tool.clone()),
        status: ToolStatus::Running,
        started_at,
    })
}
