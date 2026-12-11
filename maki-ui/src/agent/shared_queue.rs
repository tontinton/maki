//! Queue of work handed from the UI to the agent loop.
//!
//! Shutdown rides on `Drop`: when the last [`QueueSender`] goes away, the
//! notify channel closes, so the loop's notify receiver wakes with `None`
//! and the agent loop falls out of its main loop on its own. That way
//! nobody needs a separate "please stop" flag, and callers can't forget to
//! set it.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::{
    AgentInput, AgentMode, CompactRequest, CompactTrigger, EarlierInput, ExtractedCommand,
    ImageSource, InputId, InterruptSource, RunOrigin,
};
use tokio::sync::mpsc::{Receiver, Sender, channel};

use crate::components::input::Submission;
use crate::components::queue_panel::QueueEntry;
use crate::theme;

const COMPACT_LABEL: &str = "/compact";

type Items = Arc<Mutex<VecDeque<QueueItem>>>;
/// What a message must agree on with its neighbours to share their turn.
type BatchKey = (AgentMode, bool);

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
    /// The set of messages this one may share a turn with, or `None` when it
    /// has to run alone: the agent resolves one MCP prompt per run. `mode` is
    /// a permission boundary and `workflow` picks the tool catalog, so a
    /// message queued under either may not execute under another one.
    ///
    /// Destructured on purpose: a new `AgentInput` field then has to be
    /// classified here instead of silently merging across.
    fn batch_key(&self) -> Option<BatchKey> {
        let AgentInput {
            mode,
            workflow,
            prompt,
            message: _,
            images: _,
            preamble: _,
            earlier: _,
            thinking: _,
            fast: _,
            source: _,
        } = &self.input;
        prompt.is_none().then(|| (mode.clone(), *workflow))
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

/// One turn's worth of work. Plain messages typed back to back under the same
/// mode and workflow travel together, so the whole burst costs one run and one
/// request. Everything else travels alone and keeps its place, since
/// `/compact` rewrites the history the later messages land in.
pub(crate) enum QueueRun {
    Messages(Vec<QueuedInput>),
    Compact(Compaction),
}

impl QueueRun {
    /// The UI's run id stands for the input, since Esc cancels by it. Only a
    /// plugin's compaction request answers nobody: a run woken by background
    /// work is a prompt without text here.
    pub(crate) fn origin(&self, run_id: InputId) -> RunOrigin {
        match self {
            Self::Messages(messages) => RunOrigin::Prompt {
                input: run_id,
                text: messages
                    .last()
                    .map(|queued| queued.text.clone())
                    .unwrap_or_default(),
            },
            Self::Compact(Compaction {
                trigger: CompactTrigger::Requested(_),
                ..
            }) => RunOrigin::Requested,
            Self::Compact(_) => RunOrigin::Compact { input: run_id },
        }
    }

    /// Forgets whatever the user cancelled before we got to it, and reports
    /// the id the rest rides on: the newest one, the only run the UI still
    /// considers current.
    pub(crate) fn drop_cancelled(&mut self, min_run_id: u64) -> Option<u64> {
        match self {
            Self::Messages(messages) => {
                messages.retain(|queued| queued.run_id >= min_run_id);
                Some(messages.last()?.run_id)
            }
            Self::Compact(compaction) => {
                (compaction.run_id >= min_run_id).then_some(compaction.run_id)
            }
        }
    }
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
            Self::Message(queued) => queued.batch_key(),
            Self::Compact(_) => None,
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub(crate) struct QueueSender {
    items: Items,
    notify_tx: Sender<()>,
}

pub(crate) struct QueueReceiver {
    items: Items,
}

pub(crate) fn queue() -> (QueueSender, QueueReceiver, Receiver<()>) {
    let (notify_tx, notify_rx) = channel(1);
    let items: Items = Arc::new(Mutex::new(VecDeque::new()));
    (
        QueueSender {
            items: Arc::clone(&items),
            notify_tx,
        },
        QueueReceiver { items },
        notify_rx,
    )
}

impl QueueSender {
    pub(crate) fn push(&self, entry: QueueItem) {
        lock(&self.items).push_back(entry);
        let _ = self.notify_tx.try_send(());
    }

    pub(crate) fn remove(&self, index: usize) -> Option<QueueItem> {
        let mut items = lock(&self.items);
        (index < items.len()).then(|| items.remove(index)).flatten()
    }

    pub(crate) fn len(&self) -> usize {
        lock(&self.items).len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn clear(&self) {
        lock(&self.items).clear();
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        lock(&self.items)
            .iter()
            .filter(|item| item.visible_in_panel())
            .filter_map(|item| match item {
                QueueItem::Message(queued) => Some(queued.text.clone()),
                QueueItem::Compact(_) => None,
            })
            .collect()
    }

    pub(crate) fn panel_len(&self) -> usize {
        lock(&self.items)
            .iter()
            .filter(|item| item.visible_in_panel())
            .count()
    }

    pub(crate) fn panel_entries(&self) -> Vec<QueueEntry<'static>> {
        lock(&self.items)
            .iter()
            .filter(|item| item.visible_in_panel())
            .map(QueueItem::as_queue_entry)
            .collect()
    }
}

impl QueueReceiver {
    /// Takes the next item plus every message queued right behind it that
    /// shares its batch key.
    pub(crate) fn pop_run(&self) -> Option<QueueRun> {
        let mut items = lock(&self.items);
        let first = match items.pop_front()? {
            QueueItem::Compact(compaction) => return Some(QueueRun::Compact(compaction)),
            QueueItem::Message(first) => first,
        };
        let key = first.batch_key();
        let mut run = vec![first];
        while key.is_some() && items.front().and_then(QueueItem::batch_key) == key {
            let Some(QueueItem::Message(next)) = items.pop_front() else {
                break;
            };
            run.push(next);
        }
        Some(QueueRun::Messages(run))
    }

    /// Runs `publish` under the queue lock, so a drain event can never
    /// interleave with a concurrent push.
    pub(crate) fn publish_if_empty(&self, publish: impl FnOnce()) {
        let items = lock(&self.items);
        if items.is_empty() {
            publish();
        }
    }
}

impl InterruptSource for QueueReceiver {
    fn poll(&self) -> Option<ExtractedCommand> {
        Some(match self.pop_run()? {
            QueueRun::Compact(compaction) => ExtractedCommand::Compact(compaction.trigger),
            QueueRun::Messages(run) => {
                ExtractedCommand::Interrupt(run.into_iter().map(|queued| queued.input).collect())
            }
        })
    }
}

/// Folds a run of queued messages into one agent input. The last message
/// drives the run and the earlier ones ride in front of it as their own user
/// messages, so each keeps its images and the model answers the burst in one
/// request. They stay messages rather than preamble, so `agent.user_message`
/// gets to judge every one. The run shares one mode and one workflow by
/// construction, so only the preferences (thinking, fast) come from the last
/// message, the user's most recent intent.
pub(crate) fn merge_inputs(mut inputs: Vec<AgentInput>) -> Option<AgentInput> {
    let mut last = inputs.pop()?;
    last.earlier = inputs.into_iter().map(EarlierInput::from).collect();
    Some(last)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Barrier;
    use std::thread;

    use maki_agent::{ImageMediaType, InputSource, McpPromptRef};

    use super::*;
    use test_case::test_case;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const THIRD: &str = "third";
    const PROMPT_NAME: &str = "server/review";
    const PLAN_PATH: &str = "plan.md";
    const NOT_AN_INTERRUPT: &str = "expected an interrupt carrying the queued messages";
    const GUIDANCE: &str = "keep the failing test names";
    const NOT_A_QUEUED_COMPACTION: &str = "expected the compaction as it was queued";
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

    /// Drains the queue and names every run it hands over: the texts of a
    /// burst of messages, or `/compact` on its own.
    fn runs(rx: &QueueReceiver) -> Vec<Vec<String>> {
        let mut runs = Vec::new();
        while let Some(run) = rx.pop_run() {
            runs.push(match run {
                QueueRun::Messages(messages) => {
                    messages.into_iter().map(|queued| queued.text).collect()
                }
                QueueRun::Compact { .. } => vec![COMPACT_LABEL.into()],
            });
        }
        runs
    }

    #[test_case(message(FIRST), true  ; "deferred_message_visible")]
    #[test_case(QueueItem::Message(QueuedInput { displayed: true, ..queued(FIRST, 0) }), false ; "displayed_message_hidden")]
    #[test_case(compact(None), true  ; "compact_visible")]
    fn panel_visibility(item: QueueItem, visible: bool) {
        let (tx, _rx, _notify_rx) = queue();
        tx.push(item);
        let expected = usize::from(visible);
        assert_eq!(tx.panel_len(), expected);
        assert_eq!(tx.panel_entries().len(), expected);
    }

    #[test]
    fn nonempty_queue_does_not_publish_drain() {
        let (tx, rx, _notify_rx) = queue();
        tx.push(message(FIRST));
        let called = Cell::new(false);

        rx.publish_if_empty(|| called.set(true));
        assert!(!called.get());
    }

    #[test]
    fn drain_publication_is_serialized_with_push() {
        let (tx, rx, _notify_rx) = queue();
        let barrier = Arc::new(Barrier::new(2));
        let order = Arc::new(Mutex::new(Vec::new()));
        let worker_barrier = Arc::clone(&barrier);
        let worker_order = Arc::clone(&order);
        let worker = thread::spawn(move || {
            worker_barrier.wait();
            tx.push(message(FIRST));
            lock(&worker_order).push("push");
        });

        rx.publish_if_empty(|| {
            barrier.wait();
            lock(&order).push("drain");
        });
        worker.join().unwrap();

        assert_eq!(*lock(&order), ["drain", "push"]);
    }

    #[test_case(vec![message(FIRST), message(SECOND), message(THIRD)], vec![vec![FIRST, SECOND, THIRD]] ; "adjacent_messages_ride_together")]
    #[test_case(vec![message(FIRST), compact(None), message(SECOND)], vec![vec![FIRST], vec![COMPACT_LABEL], vec![SECOND]] ; "compact_splits_the_drain_and_keeps_its_place")]
    #[test_case(vec![message(FIRST), prompt_message(SECOND), message(THIRD)], vec![vec![FIRST], vec![SECOND], vec![THIRD]] ; "mcp_prompt_runs_alone")]
    #[test_case(vec![message(FIRST)], vec![vec![FIRST]] ; "single_message_unchanged")]
    #[test_case(vec![plan_message(FIRST), plan_message(SECOND)], vec![vec![FIRST, SECOND]] ; "one_mode_rides_together")]
    #[test_case(vec![plan_message(FIRST), message(SECOND)], vec![vec![FIRST], vec![SECOND]] ; "mode_change_splits_the_drain")]
    #[test_case(vec![message(FIRST), workflow_message(SECOND), message(THIRD)], vec![vec![FIRST], vec![SECOND], vec![THIRD]] ; "workflow_change_splits_the_drain")]
    fn pop_run_groups_the_queue_into_turns(items: Vec<QueueItem>, expected: Vec<Vec<&str>>) {
        let (tx, rx, _notify_rx) = queue();
        for item in items {
            tx.push(item);
        }

        assert_eq!(runs(&rx), expected);
        assert!(tx.is_empty());
    }

    #[test_case(0, Some(2) ; "nothing_cancelled")]
    #[test_case(2, Some(2) ; "cancelled_message_dropped")]
    #[test_case(3, None    ; "whole_run_cancelled")]
    fn drop_cancelled_keeps_the_newest_run_id(min_run_id: u64, expected: Option<u64>) {
        let mut run = QueueRun::Messages(vec![queued(FIRST, 1), queued(SECOND, 2)]);

        assert_eq!(run.drop_cancelled(min_run_id), expected);
    }

    fn compaction(trigger: CompactTrigger) -> QueueRun {
        QueueRun::Compact(Compaction {
            run_id: RUN_ID,
            trigger,
            workflow: false,
        })
    }

    fn requested(deferred: bool) -> CompactTrigger {
        CompactTrigger::Requested(CompactRequest {
            instructions: Some(GUIDANCE.into()),
            deferred,
        })
    }

    /// A turn starts with the message that drives the burst, and only a
    /// plugin's compaction answers nobody.
    #[test_case(QueueRun::Messages(vec![queued(FIRST, RUN_ID), queued(SECOND, RUN_ID)]), RunOrigin::Prompt { input: RUN_ID, text: SECOND.into() } ; "message_burst")]
    #[test_case(compaction(CompactTrigger::Manual(None)), RunOrigin::Compact { input: RUN_ID } ; "user_compact")]
    #[test_case(compaction(requested(false)), RunOrigin::Requested ; "plugin_compact")]
    fn a_run_opens_with_its_origin(run: QueueRun, expected: RunOrigin) {
        assert_eq!(run.origin(RUN_ID), expected);
    }

    #[test]
    fn poll_hands_the_whole_message_run_to_one_turn() {
        let (tx, rx, _notify_rx) = queue();
        for text in [FIRST, SECOND, THIRD] {
            tx.push(message(text));
        }

        let Some(ExtractedCommand::Interrupt(inputs)) = rx.poll() else {
            panic!("{NOT_AN_INTERRUPT}");
        };
        let messages: Vec<_> = inputs.iter().map(|i| i.message.as_str()).collect();

        assert_eq!(messages, [FIRST, SECOND, THIRD]);
        assert!(rx.poll().is_none());
    }

    /// The agent gets the trigger as queued: the guidance, and a plugin
    /// request's defer bit, so a request deferred once is not deferred again.
    #[test_case(|| CompactTrigger::Manual(Some(GUIDANCE.into())) ; "manual")]
    #[test_case(|| requested(false) ; "requested")]
    #[test_case(|| requested(true) ; "requested_deferred")]
    fn poll_hands_the_queued_trigger_over(trigger: fn() -> CompactTrigger) {
        let (tx, rx, _notify_rx) = queue();
        tx.push(QueueItem::Compact(Compaction {
            run_id: 0,
            trigger: trigger(),
            workflow: false,
        }));

        let Some(ExtractedCommand::Compact(polled)) = rx.poll() else {
            panic!("{NOT_A_QUEUED_COMPACTION}");
        };
        assert_eq!(polled, trigger());
    }

    #[test_case(&[FIRST] ; "single_message_stays_alone")]
    #[test_case(&[FIRST, SECOND, THIRD] ; "earlier_messages_stay_messages")]
    fn merge_inputs_keeps_every_message_with_its_own_image(texts: &[&str]) {
        let inputs = texts
            .iter()
            .map(|text| AgentInput {
                images: vec![ImageSource::new(ImageMediaType::Png, Arc::from(*text))],
                ..input(text)
            })
            .collect();

        let merged = merge_inputs(inputs).unwrap();

        let (last, earlier) = texts.split_last().unwrap();
        assert_eq!(merged.message, *last);
        assert_eq!(merged.images.len(), 1);
        assert!(merged.preamble.is_empty());
        let kept: Vec<_> = merged
            .earlier
            .iter()
            .map(|e| (e.message.as_str(), e.images.len()))
            .collect();
        let expected: Vec<_> = earlier.iter().map(|text| (*text, 1)).collect();
        assert_eq!(kept, expected);
    }
}
