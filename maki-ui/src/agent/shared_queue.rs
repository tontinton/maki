//! The tab's queue: what its panel shows, and what the tab's host hands its
//! session runtime one run at a time. A runtime never holds a queue of its
//! own: the run in flight takes what queues up behind it straight out of
//! this one, so no item is ever both queued and taken.
//!
//! The host stops serving on teardown, or once the last [`QueueSender`] is
//! gone and the change channel closes.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::iter;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::headless::{self, Batch, BatchKey, Queued, SessionInput};
use maki_agent::{
    AgentInput, CompactRequest, CompactTrigger, ExtractedCommand, ImageSource, InterruptInput,
    InterruptSource,
};
use maki_server::persist::SteeredQueue;
use tokio::sync::mpsc::{Receiver, Sender, channel};

use crate::components::input::Submission;
use crate::components::queue_panel::QueueEntry;
use crate::theme;

const COMPACT_LABEL: &str = "/compact";

pub(crate) struct QueuedMessage {
    pub(crate) text: String,
    pub(crate) images: Vec<ImageSource>,
}

impl From<Submission> for QueuedMessage {
    fn from(sub: Submission) -> Self {
        Self {
            text: sub.text,
            images: sub.images,
        }
    }
}

pub(crate) struct QueuedInput {
    pub(crate) text: String,
    pub(crate) input: AgentInput,
    pub(crate) run_id: u64,
    /// `true` when the UI already drew the bubble (immediate dispatch).
    /// The agent then skips `QueueItemConsumed` so we don't draw it twice.
    /// `false` when the user typed while the agent was busy: the UI waits
    /// for `QueueItemConsumed` before drawing.
    pub(crate) displayed: bool,
}

impl QueuedInput {
    fn into_queued(self) -> Queued {
        Queued {
            text: self.text,
            input: self.input,
            shown: self.displayed,
            key: None,
        }
    }
}

pub(crate) struct Compaction {
    pub(crate) run_id: u64,
    /// A `/compact` or a plugin's request: only those two are queued.
    pub(crate) trigger: CompactTrigger,
    /// The session's workflow mode when it was asked for: the frame left
    /// behind must carry the tools the next run sends.
    pub(crate) workflow: bool,
}

impl Compaction {
    fn label(&self) -> Cow<'static, str> {
        match &self.trigger {
            CompactTrigger::Manual(Some(extra))
            | CompactTrigger::Requested(CompactRequest {
                instructions: Some(extra),
                ..
            }) => Cow::Owned(format!("{COMPACT_LABEL} {extra}")),
            _ => Cow::Borrowed(COMPACT_LABEL),
        }
    }
}

pub(crate) enum QueueItem {
    Message(QueuedInput),
    Compact(Compaction),
}

impl QueueItem {
    fn as_queue_entry(&self) -> QueueEntry<'static> {
        match self {
            Self::Message(queued) => QueueEntry {
                text: Cow::Owned(queued.text.clone()),
                color: theme::current().foreground,
            },
            Self::Compact(compaction) => QueueEntry {
                text: compaction.label(),
                color: theme::current()
                    .queue
                    .fg
                    .unwrap_or(theme::current().foreground),
            },
        }
    }

    fn batch_key(&self) -> Option<BatchKey> {
        match self {
            Self::Message(queued) => headless::batch_key(&queued.input),
            Self::Compact(_) => None,
        }
    }

    fn into_message(self) -> Option<QueuedInput> {
        match self {
            Self::Message(queued) => Some(queued),
            Self::Compact(_) => None,
        }
    }

    /// The run the tab sent it under, which Esc cancels by.
    fn run_id(&self) -> u64 {
        match self {
            Self::Message(queued) => queued.run_id,
            Self::Compact(compaction) => compaction.run_id,
        }
    }

    /// Immediate-dispatch messages already sit in the chat, so hiding them
    /// here stops the panel from reserving a row the agent is about to free,
    /// which used to make the bubble hop up by one frame.
    fn visible_in_panel(&self) -> bool {
        match self {
            Self::Message(queued) => !queued.displayed,
            Self::Compact(_) => true,
        }
    }
}

/// The items in order, with what decides which of them a run may take.
#[derive(Default)]
struct Entries {
    items: VecDeque<QueueItem>,
    /// Esc's line: what queued under it never runs, and it only rises.
    first_live: u64,
    /// The run the runtime is on, which takes the front of the queue at its
    /// next turn boundary unless Esc stopped it.
    in_flight: Option<u64>,
    /// The host stopped the runtime, which takes nothing from here on.
    withdrawn: bool,
}

impl Entries {
    fn drop_cancelled(&mut self) {
        let first_live = self.first_live;
        self.items.retain(|item| item.run_id() >= first_live);
    }

    /// How many items at the front go out as one run. Plain messages typed
    /// back to back under the same mode and workflow travel together, so the
    /// whole burst costs one run and one request. Everything else travels
    /// alone and keeps its place, since `/compact` rewrites the history the
    /// later messages land in.
    fn front_run(&self) -> usize {
        let mut items = self.items.iter();
        let Some(first) = items.next() else {
            return 0;
        };
        let key = first.batch_key();
        if key.is_none() {
            return 1;
        }
        1 + items.take_while(|item| item.batch_key() == key).count()
    }

    /// Takes the front run out for the run in flight to steer on.
    fn steer(&mut self) -> Option<ExtractedCommand> {
        if self.withdrawn || self.in_flight? < self.first_live {
            return None;
        }
        let len = self.front_run();
        let mut run = self.items.drain(..len);
        Some(match run.next()? {
            QueueItem::Compact(compaction) => ExtractedCommand::Compact(compaction.trigger),
            QueueItem::Message(first) => ExtractedCommand::Interrupt(
                iter::once(first)
                    .chain(run.filter_map(QueueItem::into_message))
                    .map(|queued| InterruptInput::from(queued.input))
                    .collect(),
            ),
        })
    }

    /// Takes the front run as the input that starts it and the id it goes
    /// by: its newest item's, the only run the tab still follows. Nothing
    /// while a run is in flight, since the runtime takes one at a time.
    fn take_run(&mut self) -> Option<(u64, SessionInput)> {
        if self.withdrawn || self.in_flight.is_some() {
            return None;
        }
        let len = self.front_run();
        let mut run: Vec<QueueItem> = self.items.drain(..len).collect();
        let run_id = run.last()?.run_id();
        let input = match run.pop()? {
            QueueItem::Compact(Compaction {
                trigger, workflow, ..
            }) => SessionInput::Compaction { trigger, workflow },
            QueueItem::Message(last) => SessionInput::Batch(Batch::of(
                run.into_iter()
                    .filter_map(QueueItem::into_message)
                    .chain([last])
                    .map(QueuedInput::into_queued)
                    .collect(),
            )?),
        };
        self.in_flight = Some(run_id);
        Some((run_id, input))
    }

    /// What the panel shows as messages is what the session keeps as queued.
    fn texts(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| item.visible_in_panel())
            .filter_map(|item| match item {
                QueueItem::Message(queued) => Some(queued.text.clone()),
                QueueItem::Compact(_) => None,
            })
            .collect()
    }
}

struct Shared(Mutex<Entries>);

impl Shared {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every change goes through here, so nothing Esc cancelled stays.
    fn update<T>(&self, change: impl FnOnce(&mut Entries) -> T) -> T {
        let mut entries = self.entries();
        let changed = change(&mut entries);
        entries.drop_cancelled();
        changed
    }
}

/// The run in flight steers straight off the queue, under its lock, so what
/// a run took is gone from the panel, the session file and `remove` the
/// moment it is taken.
impl InterruptSource for Shared {
    fn poll(&self) -> Option<ExtractedCommand> {
        self.entries().steer()
    }
}

/// Under the same lock as [`InterruptSource::poll`], so no steer slips in
/// between the withdrawal and the texts it returns.
impl SteeredQueue for Shared {
    fn withdraw(&self) -> Vec<String> {
        self.update(|entries| {
            entries.withdrawn = true;
            entries.texts()
        })
    }
}

/// The UI's end: what the panel shows and edits.
#[derive(Clone)]
pub(crate) struct QueueSender {
    shared: Arc<Shared>,
    changed: Sender<()>,
}

/// The host's end, see [`super::host`].
pub(crate) struct QueueReceiver {
    shared: Arc<Shared>,
}

pub(crate) fn queue() -> (QueueSender, QueueReceiver, Receiver<()>) {
    let (changed, changed_rx) = channel(1);
    let shared = Arc::new(Shared(Mutex::default()));
    (
        QueueSender {
            shared: Arc::clone(&shared),
            changed,
        },
        QueueReceiver { shared },
        changed_rx,
    )
}

impl QueueSender {
    pub(crate) fn push(&self, entry: QueueItem) {
        self.shared.update(|entries| entries.items.push_back(entry));
        let _ = self.changed.try_send(());
    }

    pub(crate) fn remove(&self, index: usize) -> Option<QueueItem> {
        self.shared.update(|entries| entries.items.remove(index))
    }

    pub(crate) fn len(&self) -> usize {
        self.shared.entries().items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn clear(&self) {
        self.shared.update(|entries| entries.items.clear());
    }

    /// Esc on {run_id}: it and everything queued under it or before it
    /// never run, and the run in flight takes nothing it covers.
    pub(crate) fn cancel_through(&self, run_id: u64) {
        self.shared.update(|entries| {
            entries.first_live = entries.first_live.max(run_id.saturating_add(1));
        });
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        self.shared.entries().texts()
    }

    pub(crate) fn panel_len(&self) -> usize {
        self.shared
            .entries()
            .items
            .iter()
            .filter(|item| item.visible_in_panel())
            .count()
    }

    pub(crate) fn panel_entries(&self) -> Vec<QueueEntry<'static>> {
        self.shared
            .entries()
            .items
            .iter()
            .filter(|item| item.visible_in_panel())
            .map(QueueItem::as_queue_entry)
            .collect()
    }
}

impl QueueReceiver {
    /// What the run in flight steers on.
    pub(super) fn interrupts(&self) -> Arc<dyn InterruptSource> {
        Arc::clone(&self.shared) as Arc<dyn InterruptSource>
    }

    /// What the host withdraws from the runtime when it stops it.
    pub(super) fn steering(&self) -> Arc<dyn SteeredQueue> {
        Arc::clone(&self.shared) as Arc<dyn SteeredQueue>
    }

    /// The next run, which is then the run in flight.
    pub(super) fn take_run(&self) -> Option<(u64, SessionInput)> {
        self.shared.update(Entries::take_run)
    }

    /// {run_id} ended and takes nothing more. Reports whether it was the run
    /// in flight: a stray ending of any other run changes nothing.
    pub(super) fn end_run(&self, run_id: u64) -> bool {
        self.shared.update(|entries| {
            let ended = entries.in_flight == Some(run_id);
            if ended {
                entries.in_flight = None;
            }
            ended
        })
    }

    /// Runs `publish` under the queue lock if the queue is empty, so a drain
    /// event can never interleave with a concurrent push. Reports whether it
    /// ran.
    pub(super) fn publish_if_empty(&self, publish: impl FnOnce()) -> bool {
        let entries = self.shared.entries();
        let empty = entries.items.is_empty();
        if empty {
            publish();
        }
        empty
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Barrier;
    use std::thread;

    use maki_agent::{AgentMode, InputSource, McpPromptRef};

    use super::*;
    use test_case::test_case;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const THIRD: &str = "third";
    const IN_FLIGHT: &str = "already running";
    const PROMPT_NAME: &str = "server/review";
    const PLAN_PATH: &str = "plan.md";
    const GUIDANCE: &str = "keep the failing test names";
    const NOT_A_QUEUED_COMPACTION: &str = "expected the compaction as it was queued";
    const NOTHING_TO_RUN: &str = "the queue holds a run";
    const TAKEN_STAYS_QUEUED: &str = "what a run took must leave the queue as it is taken";
    const STOPPED_RUN_STEERED: &str = "a run Esc stopped must take nothing";
    const WITHDRAWN_TAKEN: &str = "a runtime the host stopped must take nothing from the queue";
    const RUN_ID: u64 = 4;

    fn input(message: &str) -> AgentInput {
        AgentInput {
            message: message.into(),
            mode: Default::default(),
            images: Vec::new(),
            preamble: Vec::new(),
            earlier: Vec::new(),
            thinking: Default::default(),
            fast: false,
            workflow: false,
            prompt: None,
            source: InputSource::Tui,
        }
    }

    fn queued(text: &str, run_id: u64) -> QueuedInput {
        QueuedInput {
            text: text.into(),
            input: input(text),
            run_id,
            displayed: false,
        }
    }

    fn message(text: &str) -> QueueItem {
        QueueItem::Message(queued(text, 0))
    }

    fn plan_message(text: &str) -> QueueItem {
        let mut queued = queued(text, 0);
        queued.input.mode = AgentMode::Plan(PLAN_PATH.into());
        QueueItem::Message(queued)
    }

    fn workflow_message(text: &str) -> QueueItem {
        let mut queued = queued(text, 0);
        queued.input.workflow = true;
        QueueItem::Message(queued)
    }

    fn prompt_message(text: &str) -> QueueItem {
        let mut queued = queued(text, 0);
        queued.input.prompt = Some(Box::new(McpPromptRef {
            qualified_name: PROMPT_NAME.into(),
            arguments: Default::default(),
        }));
        QueueItem::Message(queued)
    }

    fn compact(instructions: Option<&str>) -> QueueItem {
        QueueItem::Compact(Compaction {
            run_id: 0,
            trigger: CompactTrigger::Manual(instructions.map(str::to_string)),
            workflow: false,
        })
    }

    /// A queue whose host started a run under {run_id}, which steers on
    /// what queues up behind it.
    fn running(run_id: u64) -> (QueueSender, QueueReceiver) {
        let (tx, rx, _changed) = queue();
        tx.push(QueueItem::Message(queued(IN_FLIGHT, run_id)));
        rx.take_run().expect(NOTHING_TO_RUN);
        (tx, rx)
    }

    /// The run in flight takes the queue run by run at its turn boundaries:
    /// the texts of a burst of messages, or `/compact` on its own.
    fn steered(rx: &QueueReceiver) -> Vec<Vec<String>> {
        let interrupts = rx.interrupts();
        iter::from_fn(|| interrupts.poll())
            .map(|command| match command {
                ExtractedCommand::Interrupt(inputs) => inputs
                    .into_iter()
                    .map(|taken| taken.input.message)
                    .collect(),
                ExtractedCommand::Compact(_) => vec![COMPACT_LABEL.into()],
            })
            .collect()
    }

    #[test_case(message(FIRST), true  ; "deferred_message_visible")]
    #[test_case(QueueItem::Message(QueuedInput { displayed: true, ..queued(FIRST, 0) }), false ; "displayed_message_hidden")]
    #[test_case(compact(None), true  ; "compact_visible")]
    fn panel_visibility(item: QueueItem, visible: bool) {
        let (tx, _rx, _changed) = queue();
        tx.push(item);
        let expected = usize::from(visible);
        assert_eq!(tx.panel_len(), expected);
        assert_eq!(tx.panel_entries().len(), expected);
    }

    #[test]
    fn nonempty_queue_does_not_publish_drain() {
        let (tx, rx, _changed) = queue();
        tx.push(message(FIRST));
        let called = Cell::new(false);

        assert!(!rx.publish_if_empty(|| called.set(true)));
        assert!(!called.get());
    }

    #[test]
    fn drain_publication_is_serialized_with_push() {
        let (tx, rx, _changed) = queue();
        let barrier = Arc::new(Barrier::new(2));
        let order = Arc::new(Mutex::new(Vec::new()));
        let worker_barrier = Arc::clone(&barrier);
        let worker_order = Arc::clone(&order);
        let worker = thread::spawn(move || {
            worker_barrier.wait();
            tx.push(message(FIRST));
            worker_order.lock().unwrap().push("push");
        });

        rx.publish_if_empty(|| {
            barrier.wait();
            order.lock().unwrap().push("drain");
        });
        worker.join().unwrap();

        assert_eq!(*order.lock().unwrap(), ["drain", "push"]);
    }

    #[test_case(vec![message(FIRST), message(SECOND), message(THIRD)], vec![vec![FIRST, SECOND, THIRD]] ; "adjacent_messages_ride_together")]
    #[test_case(vec![message(FIRST), compact(None), message(SECOND)], vec![vec![FIRST], vec![COMPACT_LABEL], vec![SECOND]] ; "compact_splits_the_drain_and_keeps_its_place")]
    #[test_case(vec![message(FIRST), prompt_message(SECOND), message(THIRD)], vec![vec![FIRST], vec![SECOND], vec![THIRD]] ; "mcp_prompt_runs_alone")]
    #[test_case(vec![message(FIRST)], vec![vec![FIRST]] ; "single_message_unchanged")]
    #[test_case(vec![plan_message(FIRST), plan_message(SECOND)], vec![vec![FIRST, SECOND]] ; "one_mode_rides_together")]
    #[test_case(vec![plan_message(FIRST), message(SECOND)], vec![vec![FIRST], vec![SECOND]] ; "mode_change_splits_the_drain")]
    #[test_case(vec![message(FIRST), workflow_message(SECOND), message(THIRD)], vec![vec![FIRST], vec![SECOND], vec![THIRD]] ; "workflow_change_splits_the_drain")]
    fn the_queue_goes_out_in_turns(items: Vec<QueueItem>, expected: Vec<Vec<&str>>) {
        let (tx, rx) = running(0);
        for item in items {
            tx.push(item);
        }

        assert_eq!(steered(&rx), expected);
        assert!(tx.is_empty(), "{TAKEN_STAYS_QUEUED}");
    }

    #[test_case(None, 2, Some(2) ; "nothing_cancelled")]
    #[test_case(Some(1), 1, Some(2) ; "cancelled_message_dropped")]
    #[test_case(Some(2), 0, None ; "whole_run_cancelled")]
    fn a_run_goes_by_its_newest_id_past_what_esc_cancelled(
        esc: Option<u64>,
        left: usize,
        expected: Option<u64>,
    ) {
        let (tx, rx, _changed) = queue();
        tx.push(QueueItem::Message(queued(FIRST, 1)));
        tx.push(QueueItem::Message(queued(SECOND, 2)));
        if let Some(run_id) = esc {
            tx.cancel_through(run_id);
        }

        assert_eq!(tx.len(), left);
        assert_eq!(rx.take_run().map(|(run_id, _)| run_id), expected);
    }

    #[test]
    fn a_queued_compaction_runs_with_the_workflow_it_was_asked_in() {
        let (tx, rx, _changed) = queue();
        tx.push(QueueItem::Compact(Compaction {
            run_id: RUN_ID,
            trigger: CompactTrigger::Manual(Some(GUIDANCE.into())),
            workflow: true,
        }));

        let Some((
            RUN_ID,
            SessionInput::Compaction {
                trigger: CompactTrigger::Manual(Some(guidance)),
                workflow: true,
            },
        )) = rx.take_run()
        else {
            panic!("{NOT_A_QUEUED_COMPACTION}");
        };
        assert_eq!(guidance, GUIDANCE);
    }

    #[test]
    fn an_idle_queue_is_not_steered_on() {
        let (tx, rx, _changed) = queue();
        tx.push(message(FIRST));

        assert!(rx.interrupts().poll().is_none());
    }

    fn requested(deferred: bool) -> CompactTrigger {
        CompactTrigger::Requested(CompactRequest {
            instructions: Some(GUIDANCE.into()),
            deferred,
        })
    }

    /// The agent gets the trigger as queued: the guidance, and a plugin
    /// request's defer bit, so a request deferred once is not deferred again.
    #[test_case(|| CompactTrigger::Manual(Some(GUIDANCE.into())) ; "manual")]
    #[test_case(|| requested(false) ; "requested")]
    #[test_case(|| requested(true) ; "requested_deferred")]
    fn a_steer_hands_the_queued_trigger_over(trigger: fn() -> CompactTrigger) {
        let (tx, rx) = running(0);
        tx.push(QueueItem::Compact(Compaction {
            run_id: 0,
            trigger: trigger(),
            workflow: false,
        }));

        let Some(ExtractedCommand::Compact(taken)) = rx.interrupts().poll() else {
            panic!("{NOT_A_QUEUED_COMPACTION}");
        };
        assert_eq!(taken, trigger());
    }

    #[test]
    fn esc_on_the_run_in_flight_stops_it_steering() {
        let (tx, rx) = running(1);
        tx.push(QueueItem::Message(queued(SECOND, 2)));

        tx.cancel_through(1);

        assert!(rx.interrupts().poll().is_none(), "{STOPPED_RUN_STEERED}");
        assert_eq!(tx.text_messages(), [SECOND]);
    }

    /// The quit race: the host withdraws the queue as it stops the runtime,
    /// so the run winding down takes none of it and no next run starts. What
    /// the host keeps as queued is exactly what is left.
    #[test]
    fn a_withdrawn_queue_offers_the_stopping_runtime_nothing() {
        let (tx, rx) = running(RUN_ID);
        tx.push(QueueItem::Message(queued(SECOND, RUN_ID + 1)));

        let kept = rx.steering().withdraw();

        assert!(rx.interrupts().poll().is_none(), "{WITHDRAWN_TAKEN}");
        rx.end_run(RUN_ID);
        assert!(rx.take_run().is_none(), "{WITHDRAWN_TAKEN}");
        assert_eq!(kept, [SECOND]);
        assert_eq!(tx.text_messages(), kept);
    }

    #[test]
    fn esc_drops_what_it_covers_from_the_steer() {
        let (tx, rx) = running(2);
        tx.push(QueueItem::Message(queued(FIRST, 1)));
        tx.push(QueueItem::Message(queued(SECOND, 2)));

        tx.cancel_through(1);

        assert_eq!(steered(&rx), [[SECOND]]);
    }

    /// Only the ending of the run in flight frees the queue for the next
    /// run. The ending of an older run, like one an earlier runtime was on,
    /// changes nothing.
    #[test_case(RUN_ID, None, Some(RUN_ID + 1) ; "its_own_ending_frees_the_queue")]
    #[test_case(RUN_ID - 1, Some(FIRST), None ; "a_stray_ending_changes_nothing")]
    fn the_queue_starts_one_run_at_a_time(
        ended: u64,
        steered_on: Option<&str>,
        next_run: Option<u64>,
    ) {
        let (tx, rx) = running(RUN_ID);
        tx.push(QueueItem::Message(queued(FIRST, RUN_ID + 1)));

        assert_eq!(rx.end_run(ended), next_run.is_some());
        assert_eq!(rx.take_run().map(|(run_id, _)| run_id), next_run);
        let expected: Vec<Vec<&str>> = steered_on.into_iter().map(|text| vec![text]).collect();
        assert_eq!(steered(&rx), expected);
    }
}
