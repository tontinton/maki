//! The queue of a session and its runs: what waits is the fold's, what is handed to the agent
//! runs, and what is typed meanwhile may join that run.

use std::collections::VecDeque;
use std::iter;
use std::sync::Arc;

use maki_agent::headless::{self, Batch, SessionInput, batch_key};
use maki_agent::{AgentEvent, AgentInput, CompactTrigger, InputId, RunTotals, SessionDefaults};
use maki_protocol::{
    ApiError, CommandAck, CommandKey, Cursor, DropReason, MessageId, PromptInput, QueueItem,
    QueueItemId, QueuedWork, RejectCode, RunCause, SessionEvent, SessionTotals, SteerKind,
    SubscriptionId,
};
use maki_providers::{ImageSource, Role};
use maki_storage::now_millis;

use super::Driver;
use super::clients::source;
use crate::host::{agent_mode, cut_at, ended, rejected};
use crate::projection::Input;
use crate::runtime::{JoinKey, SessionRuntime, Steering};
use crate::services::commands::{Attached, Queued};

const ITEM_NOT_QUEUED: &str = "the item already left the queue";
const ITEM_TAKEN: &str = "the run in flight already took the item";
const NEVER_STARTED: &str = "the session ended before this work started";

/// What the agent has in its hands and no event told of yet, which the fold cannot know.
pub(super) struct InHand {
    pub(super) dispatched: Option<Dispatch>,
    /// Who asked for each rewind the agent has yet to take, oldest first,
    /// so its cut or its miss names the client that asked.
    pub(super) rewinds: VecDeque<SubscriptionId>,
    /// Where the run in flight takes queued prompts from. The queue stays
    /// the fold's: this only holds what the run took until it lands.
    pub(super) steering: Arc<Steering>,
    /// What a prompt must share with the root run, handed over or open, to join it at a turn
    /// boundary. `None` if nothing joins: no run is open, it compacts or resolves an MCP
    /// prompt, or a cut ends it.
    pub(super) joining: Option<JoinKey>,
}

impl InHand {
    pub(super) fn new(steering: Arc<Steering>) -> Self {
        Self {
            dispatched: None,
            rewinds: VecDeque::new(),
            steering,
            joining: None,
        }
    }
}

/// Work the host handed the idle agent, whose run has not started yet.
/// There is one at most, since the host hands work only to an idle agent.
///
/// Its run opens on the agent's own `RunStarted`, not at the hand-over: the
/// agent may run something else first (a compaction a plugin asked for, unless
/// the host starts those), and that run must keep its own cause. What may join
/// it is offered at the hand-over, so its first turn boundary finds it.
pub(super) struct Dispatch {
    /// What the run that answers it names in its `RunOrigin`.
    pub(super) input: InputId,
    pub(super) cause: RunCause,
    /// The sender of its item.
    pub(super) by: Option<SubscriptionId>,
}

impl Dispatch {
    /// Whether the root agent's `event` starts this work's run, or ends the
    /// work before its run could start: an error while no root run is open.
    pub(super) fn opened_by(&self, event: &AgentEvent, root_running: bool) -> bool {
        match event {
            AgentEvent::RunStarted { origin } => origin.input() == Some(self.input),
            AgentEvent::Error { .. } => !root_running,
            _ => false,
        }
    }
}

impl Driver {
    /// Whether the agent may be handed work: it answered all it was handed, and
    /// every rewind, since only the cut tells which results of the user's commands
    /// a prompt behind it has to bring.
    pub(super) fn is_idle(&self) -> bool {
        self.runtime().is_some_and(SessionRuntime::idle)
            && self.hand.rewinds.is_empty()
            && self.hand.dispatched.is_none()
            && !self.root_running()
    }

    /// The item is the command's key (decision 15). A key the session
    /// already queued, runs or committed a prompt under is a resend, even
    /// one the ack cache lost, like after a reopen, so it acts once.
    pub(super) fn enqueue(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        work: QueuedWork,
    ) -> Result<CommandAck, ApiError> {
        let id = QueueItemId(key.0.clone());
        if self.knows_item(&id) {
            return Ok(CommandAck::Queued { item: id });
        }
        let item = QueueItem {
            id: id.clone(),
            by: Some(by.clone()),
            work,
        };
        if self.input_ended || self.runtime().is_none() {
            return Err(ended(&self.session));
        }
        let mut items = self.log.view.queue.clone();
        items.push(item);
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Queue { items });
        self.dispatch();
        self.offer_steering();
        Ok(CommandAck::Queued { item: id })
    }

    /// What a prompt queues as: a leading `/compact` is a compaction, and
    /// any other prompt keeps the session's mode and workflow of now.
    pub(super) fn prompt_work(&self, input: PromptInput) -> Result<QueuedWork, ApiError> {
        let queued = self
            .commands
            .queued(&input.text)
            .map_err(|usage| rejected(RejectCode::CommandUsage, &usage))?;
        let command = match queued {
            Queued::Compact(instructions) => return Ok(QueuedWork::Compact { instructions }),
            Queued::Command(name) => Some(name),
            Queued::Prompt => None,
        };
        Ok(QueuedWork::Prompt {
            input,
            mode: self.mode(),
            workflow: self.defaults().workflow,
            command,
        })
    }

    /// Hands the oldest queued item to the agent once it answered every
    /// input before, so a run's cause names exactly the items it runs. The
    /// prompts behind it that would share its run go with it, so a burst
    /// that queued up behind a run costs one run and one request. An item
    /// that cannot run any more leaves the queue, and the next one goes. The
    /// others stay in it until the fold has their messages.
    pub(super) fn dispatch(&mut self) {
        while self.is_idle() && !self.log.view.queue.is_empty() {
            let mut items = self.log.view.queue.clone();
            let QueueItem { id, by, work, .. } = items.remove(0);
            let input = match self.session_input(work, by.as_ref()) {
                Ok(input) => input,
                Err(message) => {
                    self.drop_item(id, DropReason::Failed { message }, None);
                    continue;
                }
            };
            // `session_input` reads an item as a prompt or a compaction.
            let (input, cause, joining) = match input {
                SessionInput::Prompt(first) => {
                    let key = batch_key(&first).map(|key| (by.clone(), key));
                    let joined = self.prompts_like(key.as_ref(), &items);
                    items.drain(..joined.len());
                    let mut first = (id, first);
                    self.give_results(&mut first);
                    let prompts: Vec<_> = iter::once(first).chain(joined).collect();
                    let cause = RunCause::Prompt {
                        items: prompts.iter().map(|(item, _)| item.clone()).collect(),
                    };
                    // Never empty: it holds the front item.
                    let Some(batch) = Batch::of(prompts.into_iter().map(batched).collect()) else {
                        return;
                    };
                    (SessionInput::Batch(batch), cause, key)
                }
                compaction => (compaction, RunCause::Compact { item: id }, None),
            };
            self.hand.joining = joining;
            let offer = self.steering_offer(&items);
            let sent = self
                .runtime()
                .map(|runtime| self.hand.steering.hand_over(offer, || runtime.send(input)));
            let Some(Ok(sent)) = sent else {
                self.hand.joining = None;
                return;
            };
            self.hand.dispatched = Some(Dispatch {
                input: sent,
                cause,
                by,
            });
        }
    }

    /// What the agent runs for a queued item. A prompt's leading slash
    /// command expands now, against the commands the session offers now,
    /// and the run is its sender's: plugins read where it came from.
    fn session_input(
        &self,
        work: QueuedWork,
        by: Option<&SubscriptionId>,
    ) -> Result<SessionInput, String> {
        let (PromptInput { text, images }, mode, workflow, command) = match work {
            QueuedWork::Prompt {
                input,
                mode,
                workflow,
                command,
            } => (input, mode, workflow, command),
            // The frame it leaves behind carries the tools the next run sends.
            QueuedWork::Compact { instructions } => {
                return Ok(SessionInput::Compaction {
                    trigger: CompactTrigger::Manual(instructions),
                    workflow: self.defaults().workflow,
                });
            }
        };
        let images: Vec<ImageSource> = images.into_iter().map(ImageSource::from).collect();
        // A command's expansion already used the whole line, so only the
        // images follow it.
        let content = |attached| match attached {
            Attached::All => (text.clone(), images),
            Attached::AfterCommand => (String::new(), images),
        };
        let defaults = SessionDefaults {
            workflow,
            ..self.defaults()
        };
        let mode = agent_mode(&mode).map_err(|e| e.to_string())?;
        self.commands.input(
            &text,
            command.as_deref(),
            content,
            &mode,
            defaults,
            source(&self.log, by),
        )
    }

    /// Opens the run of dispatched work, as its sender's.
    pub(super) fn start(&mut self, dispatch: Dispatch) {
        let projected = self.projection.project(Input::Started {
            cause: dispatch.cause,
        });
        self.publish_projected(projected, dispatch.by.as_ref());
    }

    /// Work the agent stopped before starting still gets its one run.
    pub(super) fn fail_unstarted(&mut self) {
        let Some(dispatch) = self.hand.dispatched.take() else {
            return;
        };
        self.start(dispatch);
        let projected = self.projection.project(Input::Agent {
            event: AgentEvent::Error {
                message: NEVER_STARTED.into(),
                auth: false,
                totals: RunTotals::default(),
            },
            subagent: None,
            at: now_millis(),
        });
        self.publish_projected(projected, None);
    }

    /// Offers the run in flight the prompts at the front of the queue that may
    /// join it, to take at its next turn boundary, in place of the last offer. The
    /// first of them brings what the model has yet to hear of the user's
    /// commands. The run takes nothing while that is worked out, or it could read
    /// a result twice.
    pub(super) fn offer_steering(&mut self) {
        if self.shells.has_untold() {
            self.hand.steering.withdraw();
        }
        let mut offer = self.steering_offer(&self.log.view.queue);
        if let Some(first) = offer.first_mut() {
            self.give_results(first);
        }
        self.hand.steering.offer(offer);
    }

    fn give_results(&mut self, prompt: &mut (QueueItemId, AgentInput)) {
        let given_to = self.shells.given_to();
        let held = given_to.filter(|item| self.holds(item)).cloned().collect();
        self.shells.go_with(prompt, &held);
    }

    /// What the run takes of `queue`, which also lists what the agent holds until its
    /// message is told.
    fn steering_offer(&self, queue: &[QueueItem]) -> Vec<(QueueItemId, AgentInput)> {
        let free = queue.iter().filter(|queued| !self.holds(&queued.id));
        self.prompts_like(self.hand.joining.as_ref(), free)
    }

    /// The prompts at the front of `queued` that may share the run of `like`,
    /// each as the agent runs it, up to the first that cannot.
    fn prompts_like<'a>(
        &self,
        like: Option<&JoinKey>,
        queued: impl IntoIterator<Item = &'a QueueItem>,
    ) -> Vec<(QueueItemId, AgentInput)> {
        queued
            .into_iter()
            .map_while(|queued| {
                let Ok(SessionInput::Prompt(input)) =
                    self.session_input(queued.work.clone(), queued.by.as_ref())
                else {
                    return None;
                };
                let key = (queued.by.clone(), batch_key(&input)?);
                (like == Some(&key)).then(|| (queued.id.clone(), input))
            })
            .collect()
    }

    /// The run landed the oldest item it took, so the item joins it.
    pub(super) fn steered(&mut self, text: &str) {
        let Some(item) = self.hand.steering.landed() else {
            return;
        };
        let queued = self.log.view.queue.iter().find(|queued| queued.id == item);
        let by = queued.and_then(|queued| queued.by.clone());
        let steered = SessionEvent::Steered {
            kind: SteerKind::Interrupted,
            text: text.to_owned(),
            item: Some(item),
        };
        self.log.publish(None, by, steered);
    }

    /// What the ended run took and never landed never ran, so it stays
    /// queued, unless a cancel or remove named it.
    pub(super) fn settle_unlanded(&mut self) {
        for (item, reason) in self.hand.steering.release() {
            self.drop_item(item, reason, None);
        }
    }

    /// Cancels the run in flight, or the work handed over for one. A cut
    /// run takes nothing more off the queue.
    pub(super) fn cut_run(&mut self) {
        self.end_wake();
        self.hand.joining = None;
        self.hand.steering.withdraw();
        self.canceller.cancel();
    }

    /// Cuts the run if it took `item` and has not landed it, since the run
    /// is about to read it. The item drops for `reason` as the run ends,
    /// unless it landed first and the run's end is its end.
    pub(super) fn cut_if_taken(&mut self, item: &QueueItemId, reason: DropReason) -> bool {
        self.hand.steering.withdraw();
        let taken = self.hand.steering.cancel(item, reason);
        if taken {
            self.cut_run();
        }
        taken
    }

    /// Drops `item` if the agent does not hold it yet. It never cuts a run: one
    /// the run in flight has is refused, since the run reads it unless it is cut
    /// first. One it took and did not land then drops for `reason` instead of
    /// queueing again.
    pub(super) fn unqueue(
        &mut self,
        item: QueueItemId,
        reason: DropReason,
        by: &SubscriptionId,
    ) -> Result<(), ApiError> {
        self.hand.steering.withdraw();
        let is_taken = self.hand.steering.cancel(&item, reason.clone()) || self.holds(&item);
        let unqueued = if is_taken {
            Err(rejected(RejectCode::ItemNotQueued, ITEM_TAKEN))
        } else if self.log.view.queue.iter().any(|queued| queued.id == item) {
            self.drop_item(item, reason, Some(by));
            self.end_if_drained();
            Ok(())
        } else {
            Err(rejected(RejectCode::ItemNotQueued, ITEM_NOT_QUEUED))
        };
        self.offer_steering();
        unqueued
    }

    /// The item's one terminal fact when it never runs.
    fn drop_item(&mut self, item: QueueItemId, reason: DropReason, by: Option<&SubscriptionId>) {
        if reason != DropReason::SessionEnded {
            self.recorder.drop_waiting(&item);
        }
        self.log.publish(
            None,
            by.cloned(),
            SessionEvent::ItemDropped { item, reason },
        );
    }

    /// An item the agent [holds](Self::holds) is left to the end of its run. That
    /// drops one the run took and did not land.
    pub(super) fn drop_queue(&mut self, reason: DropReason, by: Option<&SubscriptionId>) {
        self.hand.steering.withdraw();
        let queued: Vec<QueueItemId> = self
            .log
            .view
            .queue
            .iter()
            .map(|item| item.id.clone())
            .collect();
        for item in queued {
            if !self.hand.steering.cancel(&item, reason.clone()) && !self.holds(&item) {
                self.drop_item(item, reason.clone(), by);
            }
        }
    }

    /// Whether `item` is queued, held by the agent, named by a run this
    /// epoch, or a prompt the history committed under it.
    fn knows_item(&self, item: &QueueItemId) -> bool {
        self.log.view.queue.iter().any(|queued| queued.id == *item)
            || self.holds(item)
            || self
                .log
                .view
                .root
                .runs
                .iter()
                .any(|record| runs(&record.cause, item))
            || self.log.view.root.transcript.iter().any(|committed| {
                committed.message.role == Role::User
                    && committed.message.message_id.as_ref() == Some(&item.0)
            })
    }

    /// Whether the agent holds `item`: handed over, taken by the run in
    /// flight, or named by it, and that run not ended.
    pub(super) fn holds(&self, item: &QueueItemId) -> bool {
        self.hand.steering.holds(item)
            || self
                .hand
                .dispatched
                .as_ref()
                .map(|dispatch| &dispatch.cause)
                .into_iter()
                .chain(self.open_root_run().map(|record| &record.cause))
                .any(|cause| runs(cause, item))
    }

    /// Cuts the transcript at `to`, as the clients were told it. A run still
    /// open is cut too, and the agent takes the rewind once it ended, ahead
    /// of any work sent after it. The `HistoryReset` comes as the agent cut,
    /// so the ack says only that the cut is on its way. A rewind the agent
    /// misses gets no reset, only a notice to `by`.
    pub(super) fn rewind(
        &mut self,
        to: &Cursor,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let transcript = &self.log.view.root.transcript;
        let keep = cut_at(transcript, Some(to), |committed| &*committed.message)?;
        let through = keep
            .checked_sub(1)
            .map(|last| transcript[last].id.0.clone());
        runtime.rewind(through).map_err(|_| ended(&self.session))?;
        self.hand.rewinds.push_back(by.clone());
        if self.root_running() || self.hand.dispatched.is_some() {
            self.cut_run();
        }
        Ok(CommandAck::Accepted)
    }

    /// Every client heard of the cut by now. The context it left rides a
    /// `Usage` that spent nothing, as at open, and a session it emptied
    /// leaves disk only now, so no client finds it gone first.
    pub(super) fn rewound(&mut self, emptied: bool, context_size: u32) {
        let view = &self.log.view;
        self.shells.rewound(view);
        let usage = SessionEvent::Usage {
            // A cut to nothing leaves no message to name, and a minted id
            // would name one nobody holds.
            message: view
                .root
                .transcript
                .last()
                .map_or_else(|| MessageId(String::new()), |kept| kept.id.clone()),
            model: view
                .config
                .as_ref()
                .map(|config| config.model.clone())
                .unwrap_or_default(),
            turn: SessionTotals::default(),
            totals: self.projection.totals().clone(),
            context_size: Some(context_size),
            context_window: view.context.as_ref().map_or(0, |context| context.window),
            stop_reason: None,
        };
        self.log.publish(None, None, usage);
        self.withdraw_plan();
        if emptied {
            self.recorder.delete_emptied();
        }
    }
}

/// A prompt as its run takes it: its message joins the history under its item, so clients
/// find it by the key they sent, after a reopen too.
fn batched((item, input): (QueueItemId, AgentInput)) -> headless::Queued {
    headless::Queued {
        text: input.message.clone(),
        input,
        key: Some(item.0),
    }
}

/// Whether a run of `cause` runs `item`.
fn runs(cause: &RunCause, item: &QueueItemId) -> bool {
    cause.items().contains(item)
}

#[cfg(test)]
mod tests {
    use maki_agent::RunOrigin;
    use test_case::test_case;

    use super::*;

    const INPUT: InputId = 3;

    fn started(origin: RunOrigin) -> AgentEvent {
        AgentEvent::RunStarted { origin }
    }

    fn prompted(input: InputId) -> AgentEvent {
        started(RunOrigin::Prompt {
            input,
            text: String::new(),
        })
    }

    fn failed() -> AgentEvent {
        AgentEvent::Error {
            message: NEVER_STARTED.into(),
            auth: false,
            totals: RunTotals::default(),
        }
    }

    #[test_case(prompted(INPUT), false, true ; "its_own_run_starts_it")]
    #[test_case(started(RunOrigin::Compact { input: INPUT }), false, true ; "its_compaction_starts_it")]
    #[test_case(prompted(INPUT + 1), false, false ; "another_inputs_run_does_not")]
    #[test_case(started(RunOrigin::Requested { input: None }), false, false ; "a_plugin_compaction_does_not")]
    #[test_case(failed(), false, true ; "an_error_before_any_run_ends_it")]
    #[test_case(failed(), true, false ; "an_error_in_another_run_does_not")]
    fn dispatched_work_opens_only_its_own_run(event: AgentEvent, root_running: bool, opens: bool) {
        let dispatch = Dispatch {
            input: INPUT,
            cause: RunCause::Prompt { items: Vec::new() },
            by: None,
        };
        assert_eq!(dispatch.opened_by(&event, root_running), opens);
    }
}
