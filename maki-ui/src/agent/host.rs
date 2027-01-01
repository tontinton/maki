//! What a tab hears of its host. The host queues, batches, steers, dispatches and cancels the
//! tab's runs, see [`TabQueue`], and this hands the tab every event the host publishes, in
//! order, as any other client gets it. What is read when is up to [`TabTask`].
//!
//! [`TabQueue`]: super::shared_queue::TabQueue
//! [`TabTask`]: super::task::TabTask

use std::future::pending;
use std::mem;

use maki_protocol::outbox::Acked;
use maki_protocol::{
    Sequenced, SessionEvent, SessionView, Subscription, SubscriptionId, ToolBodyPatch, splice_lines,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, sleep_until};

use super::shared_queue::Asked;
use crate::animation::SPINNER_FRAME;

/// What the host says, in the order it says it.
pub(crate) enum HostUpdate {
    /// One event of the session, as the host published it.
    Session(Box<Sequenced>),
    /// The session as its host's fold has it, in place of the events that led there.
    Resync(Box<SessionView>),
    /// The host answered what the tab `asked`, or nobody did. All that came of it was told
    /// ahead.
    Answered(Asked, Acked),
    /// What the tab sends reaches the host as this from here on.
    Subscribed(SubscriptionId),
    /// The last word.
    Over(End),
}

/// What the tab hears no more of, and so what becomes of all it has queued there.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum End {
    /// The user left. The session goes on, and runs it.
    Tab,
    /// It never runs any more.
    Session,
    /// The session goes on in another tab. That one gets the prompts, see
    /// [`TabQueue::take_unrun`](super::shared_queue::TabQueue::take_unrun).
    Host,
}

/// What live bodies gained since the tab last heard of any. A chatty tool
/// writes far faster than its row paints, and each patch the tab gets costs it
/// a wake and a frame, so they reach it merged and once per frame.
#[derive(Default)]
struct LiveBodies {
    held: Vec<Sequenced>,
    /// When the tab may hear of one again.
    due: Option<Instant>,
}

impl LiveBodies {
    /// `true` once the tab may hear of them. A patch counts the lines of the
    /// body as the last one left it, so it joins that one or goes behind it.
    fn hold(&mut self, mut told: Sequenced) -> bool {
        let last = self
            .held
            .iter_mut()
            .rfind(|held| change_same_body(held, &told));
        if !last.is_some_and(|held| merge(held, &mut told)) {
            self.held.push(told);
        }
        self.due.is_none_or(|due| due <= Instant::now())
    }

    async fn due(&self) {
        match self.due {
            Some(due) if !self.held.is_empty() => sleep_until(due).await,
            _ => pending().await,
        }
    }

    fn take(&mut self) -> Vec<Sequenced> {
        if !self.held.is_empty() {
            self.due = Some(Instant::now() + SPINNER_FRAME);
        }
        mem::take(&mut self.held)
    }
}

fn is_live_body(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::ToolBody { .. } | SessionEvent::PartBody { .. }
    )
}

fn change_same_body(held: &Sequenced, next: &Sequenced) -> bool {
    held.origin == next.origin
        && match (&held.event, &next.event) {
            (
                SessionEvent::ToolBody { call, .. },
                SessionEvent::ToolBody {
                    call: next_call, ..
                },
            ) => call == next_call,
            (
                SessionEvent::PartBody { call, part, .. },
                SessionEvent::PartBody {
                    call: next_call,
                    part: next_part,
                    ..
                },
            ) => (call, part) == (next_call, next_part),
            _ => false,
        }
}

fn patch_of(told: &mut Sequenced) -> Option<&mut ToolBodyPatch> {
    match &mut told.event {
        SessionEvent::ToolBody { body, .. } | SessionEvent::PartBody { body, .. } => Some(body),
        _ => None,
    }
}

/// Takes `next` into `held`, a patch to the same body. `false`, with both left
/// as they were, when no one patch says the two.
fn merge(held: &mut Sequenced, next: &mut Sequenced) -> bool {
    let (Some(held), Some(next)) = (patch_of(held), patch_of(next)) else {
        return false;
    };
    match (held, next) {
        (
            ToolBodyPatch::Append { lines } | ToolBodyPatch::Replace { lines, .. },
            ToolBodyPatch::Append { lines: more },
        ) => lines.append(more),
        (
            ToolBodyPatch::Replace { head, lines },
            ToolBodyPatch::Splice {
                head: next_head,
                start,
                end,
                lines: more,
            },
        ) => {
            *head = *next_head;
            splice_lines(lines, *start, *end, mem::take(more));
        }
        (
            ToolBodyPatch::Splice {
                head,
                start,
                end,
                lines,
            },
            ToolBodyPatch::Splice {
                head: next_head,
                start: next_start,
                end: next_end,
                lines: more,
            },
        ) => {
            let added = u32::try_from(lines.len()).unwrap_or(u32::MAX);
            let lines_end = start.saturating_add(added);
            // The lines between two ranges apart are in neither patch.
            if *next_start > lines_end || *next_end < *start {
                return false;
            }
            splice_lines(
                lines,
                next_start.saturating_sub(*start),
                *next_end - *start,
                mem::take(more),
            );
            *head = *next_head;
            *end = end.saturating_add(next_end.saturating_sub(lines_end));
            *start = (*start).min(*next_start);
        }
        (held, next @ ToolBodyPatch::Replace { .. }) => mem::swap(held, next),
        // An append says nothing of how long the body was.
        _ => return false,
    }
    true
}

/// The catch-up after the tab came back, until it is whole.
enum CatchUp {
    /// It goes on from what the tab heard last, so it is followed as if it were live.
    Replay,
    /// The host rebuilt it from its fold. That tells the session from its start, and announces
    /// only the asks still pending (decision 11), so it counts only once it is whole.
    Rebuilt(Box<SessionView>),
}

pub(super) struct TabHost {
    updates: UnboundedSender<HostUpdate>,
    catch_up: Option<CatchUp>,
    bodies: LiveBodies,
    /// See [`Self::skip`].
    kept: Vec<Sequenced>,
}

impl TabHost {
    pub(super) fn new(updates: UnboundedSender<HostUpdate>) -> Self {
        Self {
            updates,
            catch_up: None,
            bodies: LiveBodies::default(),
            kept: Vec::new(),
        }
    }

    /// The tab lost its stream, and goes on with `subscription`.
    pub(super) fn rebound(&mut self, subscription: &Subscription) {
        self.catch_up = Some(match subscription.resumed {
            true => CatchUp::Replay,
            false => CatchUp::Rebuilt(Box::default()),
        });
        self.tell(HostUpdate::Subscribed(subscription.id.clone()));
    }

    pub(super) fn is_catching_up(&self) -> bool {
        self.catch_up.is_some()
    }

    /// Whether what the tab hears now waits until the catch-up is whole.
    pub(super) fn holds_back(&self) -> bool {
        matches!(self.catch_up, Some(CatchUp::Rebuilt(_)))
    }

    pub(super) fn hear(&mut self, told: Sequenced) {
        if let Some(catch_up) = &mut self.catch_up {
            if matches!(told.event, SessionEvent::ReplayComplete) {
                return self.caught_up();
            }
            if let CatchUp::Rebuilt(view) = catch_up {
                return view.apply(&told);
            }
        }
        if is_live_body(&told.event) {
            if self.bodies.hold(told) {
                self.tell_bodies();
            }
            return;
        }
        self.tell_bodies();
        self.tell_event(told);
    }

    fn caught_up(&mut self) {
        if let Some(CatchUp::Rebuilt(view)) = self.catch_up.take() {
            // The fold has them.
            let _ = self.bodies.take();
            self.tell(HostUpdate::Resync(view));
            self.tell_kept();
        }
    }

    /// The app is far behind, and gets a fold in place of `told` and all else it has yet to hear.
    /// What the user has to hear and no fold says is told all the same, and behind the fold if
    /// that would take it off the screen.
    pub(super) fn skip(&mut self, told: Sequenced) {
        match told.event {
            SessionEvent::Btw { .. } | SessionEvent::ItemDropped { .. } => self.tell_event(told),
            SessionEvent::Notice { .. } | SessionEvent::SessionEnded { .. } => self.kept.push(told),
            _ => {}
        }
    }

    fn tell_kept(&mut self) {
        for told in mem::take(&mut self.kept) {
            self.tell_event(told);
        }
    }

    /// Resolves once [`Self::tell_bodies`] has to tell of some.
    pub(super) async fn bodies_due(&self) {
        self.bodies.due().await;
    }

    /// Whatever the tab hears next comes after what the bodies held before it.
    pub(super) fn tell_bodies(&mut self) {
        for body in self.bodies.take() {
            self.tell_event(body);
        }
    }

    /// Counts only once all the host told before is read, since that tells what it means.
    pub(super) fn answered(&self, asked: Asked, acked: Acked) {
        self.tell(HostUpdate::Answered(asked, acked));
    }

    /// The tab hears no more of the session, and no file of this process keeps what it
    /// posted. So the user hears of all that was refused or never got an answer, as the last
    /// `answers` have it, but for what the tab behind this one still has.
    pub(super) fn settle(&mut self, end: End, answers: Vec<(Asked, Acked)>) {
        self.tell_kept();
        for (asked, acked) in answers {
            if end != End::Host || !matches!(asked, Asked::Item(_)) {
                self.answered(asked, acked);
            }
        }
        self.tell(HostUpdate::Over(end));
    }

    fn tell_event(&self, event: Sequenced) {
        self.tell(HostUpdate::Session(Box::new(event)));
    }

    fn tell(&self, update: HostUpdate) {
        let _ = self.updates.send(update);
    }
}

#[cfg(test)]
mod tests {
    use std::iter;
    use std::slice;
    use std::time::Duration;

    use futures::{StreamExt, stream};
    use maki_agent::SnapshotLine;
    use maki_protocol::{
        ApiError, Ask, AskId, ChunkKind, CommandAck, CommittedMessage, DoneReason, DropReason,
        LogEpoch, MessageId, Mode, PermissionAsk, ProjectAnswers, PromptInput, QueueItem,
        QueueItemId, QueuedWork, RunCause, RunId, RunOutcome, Seq, SessionTotals, ShellId,
        ToolCallId,
    };
    use maki_providers::Message;
    use maki_server::testing::{LiveBody, body_edit, body_runner};
    use proptest::bool::weighted;
    use proptest::collection::vec;
    use proptest::prop_assert_eq;
    use serde_json::Value;

    use test_case::test_case;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::*;
    use crate::agent::notes::{DROPPED, HOST_RESTARTED};
    use crate::agent::shared_queue::TabQueue;
    use crate::agent::shared_queue::tests::{Takes, queue_alone};
    use crate::app::tests::{cancel_app, test_app};
    use crate::app::{App, MessageQueue, QueuedMessage, SubmitOutcome};
    use crate::components::rewind_picker::RewindEntry;
    use crate::components::{Action, Status};
    use crate::event_loop::{RunNotificationState, follow_host};

    const CALL: &str = "toolu_moved";
    const OWN: &str = "sub-own";
    const OTHER: &str = "sub-other";
    const KEPT: &str = "m-kept";
    const SKIPPED: &str = "the rewind was skipped";
    const ASK: &str = "ask-1";
    const ASKED_CALL: &str = "toolu_asked";
    const ASKED_TOOL: &str = "bash";
    const EPOCH: &str = "e-1";
    const RESUMED_AT: u64 = 7;
    /// Where the host's log stands when the tab resubscribes.
    const HEAD: u64 = 20;

    /// Longer than any machine takes to get through a test.
    const SLOW_FRAME: Duration = Duration::from_secs(3_600);
    const LINE: &str = "running 3 tests";
    const NEXT_LINE: &str = "test result: ok";
    const CASES: u32 = 256;
    const MAX_EDITS: usize = 40;
    /// How often a frame is over behind an edit.
    const FRAMES: f64 = 0.15;

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn append(text: &str) -> ToolBodyPatch {
        let lines = vec![line(text)];
        ToolBodyPatch::Append { lines }
    }

    fn replace(texts: &[&str]) -> ToolBodyPatch {
        let lines = texts.iter().map(|text| line(text)).collect();
        ToolBodyPatch::Replace { head: 0, lines }
    }

    fn body(call: &str, body: ToolBodyPatch) -> Sequenced {
        let call = ToolCallId(call.into());
        at(RESUMED_AT, SessionEvent::ToolBody { call, body })
    }

    /// The tab hears of a body at once, then of all it gained since once per
    /// frame, and each body's changes stay in order.
    #[test_case(append(NEXT_LINE), replace(&[LINE, NEXT_LINE]) ; "more_lines")]
    #[test_case(replace(&[NEXT_LINE]), replace(&[NEXT_LINE]) ; "another_body")]
    #[test_case(splice(1, 1, &[NEXT_LINE]), replace(&[LINE, NEXT_LINE]) ; "a_line_put_in")]
    #[test_case(splice(9, 4, &[NEXT_LINE]), replace(&[LINE, NEXT_LINE]) ; "a_range_that_does_not_fit")]
    fn what_a_body_gains_in_a_frame_comes_as_one(next: ToolBodyPatch, merged: ToolBodyPatch) {
        let mut bodies = LiveBodies::default();
        assert!(bodies.hold(body(CALL, append(LINE))));
        assert_eq!(bodies.take(), [body(CALL, append(LINE))]);
        assert!(bodies.due.is_some());

        bodies.due = Some(Instant::now() + SLOW_FRAME);
        assert!(!bodies.hold(body(CALL, replace(&[LINE]))));
        assert!(!bodies.hold(body(ASKED_CALL, append(LINE))));
        assert!(!bodies.hold(body(CALL, next)));

        let expected = [body(CALL, merged), body(ASKED_CALL, append(LINE))];
        assert_eq!(bodies.take(), expected);
        assert!(bodies.take().is_empty());
    }

    fn splice(start: u32, end: u32, texts: &[&str]) -> ToolBodyPatch {
        ToolBodyPatch::Splice {
            head: 0,
            start,
            end,
            lines: texts.iter().map(|text| line(text)).collect(),
        }
    }

    /// Lines 2 and 3 made way for three, then the next patch comes.
    #[test_case(splice(3, 4, &["x"]), &[splice(2, 4, &["a", "x", "c"])] ; "within")]
    #[test_case(splice(3, 7, &["x"]), &[splice(2, 6, &["a", "x"])] ; "over_the_end")]
    #[test_case(splice(1, 3, &["x"]), &[splice(1, 4, &["x", "b", "c"])] ; "over_the_start")]
    #[test_case(splice(0, 9, &["x"]), &[splice(0, 8, &["x"])] ; "over_all_of_it")]
    #[test_case(splice(5, 5, &["x"]), &[splice(2, 4, &["a", "b", "c", "x"])] ; "right_behind")]
    #[test_case(splice(0, 2, &["x"]), &[splice(0, 4, &["x", "a", "b", "c"])] ; "right_ahead")]
    #[test_case(splice(7, 8, &["x"]), &[splice(2, 4, &["a", "b", "c"]), splice(7, 8, &["x"])] ; "apart_behind")]
    #[test_case(splice(0, 1, &["x"]), &[splice(2, 4, &["a", "b", "c"]), splice(0, 1, &["x"])] ; "apart_ahead")]
    #[test_case(append("x"), &[splice(2, 4, &["a", "b", "c"]), append("x")] ; "an_append")]
    #[test_case(splice(4, u32::MAX, &[]), &[splice(2, u32::MAX - 1, &["a", "b"])] ; "to_no_end")]
    #[test_case(replace(&["x"]), &[replace(&["x"])] ; "a_whole_body")]
    fn a_splice_joins_the_one_it_touches(next: ToolBodyPatch, expected: &[ToolBodyPatch]) {
        let mut bodies = LiveBodies::default();
        bodies.hold(body(CALL, splice(2, 4, &["a", "b", "c"])));
        bodies.hold(body(CALL, next));
        let expected: Vec<_> = expected
            .iter()
            .map(|patch| body(CALL, patch.clone()))
            .collect();
        assert_eq!(bodies.take(), expected);
    }

    /// Two calls write at random, and the tab hears of them at random times.
    /// Each time it has the bodies the host told last.
    #[test]
    fn a_paced_body_is_the_one_the_host_has() {
        const CALLS: [&str; 2] = [CALL, ASKED_CALL];
        let step = (0..CALLS.len(), body_edit(), weighted(FRAMES));
        let outcome = body_runner(CASES).run(&vec(step, 1..MAX_EDITS), |steps| {
            let mut tab = SessionView::default();
            let mut lives = CALLS.map(|call| {
                let (live, started) = LiveBody::start(call);
                for event in started {
                    tab.apply(&at(RESUMED_AT, event));
                }
                live
            });
            let mut bodies = LiveBodies::default();
            for (which, edit, is_due) in steps {
                for event in lives[which].edit(edit) {
                    bodies.hold(at(RESUMED_AT, event));
                }
                if !is_due {
                    continue;
                }
                bodies.take().iter().for_each(|told| tab.apply(told));
                for (call, live) in CALLS.iter().zip(&lives) {
                    let state = &tab.root.calls[&ToolCallId((*call).into())];
                    prop_assert_eq!(state.body.as_ref(), live.told());
                }
            }
            Ok(())
        });
        outcome.unwrap();
    }

    fn cut(keep_through: Option<&str>) -> SessionEvent {
        SessionEvent::HistoryReset {
            keep_through: keep_through.map(|id| MessageId(id.into())),
            messages: Vec::new(),
        }
    }

    fn rewritten() -> SessionEvent {
        SessionEvent::HistoryReset {
            keep_through: None,
            messages: vec![CommittedMessage {
                id: MessageId(KEPT.into()),
                message: Message::default().into(),
            }],
        }
    }

    fn skipped() -> SessionEvent {
        SessionEvent::Notice {
            text: SKIPPED.into(),
        }
    }

    /// The tab hears only of its own rewind as it happens: the cut, or why it was
    /// skipped, which no reset follows.
    #[test_case(Some(OWN), false, cut(Some(KEPT)), true ; "its_cut")]
    #[test_case(Some(OWN), false, cut(None), true ; "its_cut_to_nothing")]
    #[test_case(Some(OWN), false, skipped(), true ; "its_skip")]
    #[test_case(Some(OTHER), false, cut(Some(KEPT)), false ; "another_clients_cut")]
    #[test_case(Some(OWN), true, cut(Some(KEPT)), false ; "a_replayed_cut")]
    #[test_case(None, false, skipped(), false ; "the_agents_own_notice")]
    #[test_case(Some(OWN), false, rewritten(), false ; "a_rewrite")]
    fn only_the_tabs_own_live_rewind_reaches_it(
        by: Option<&str>,
        replaying: bool,
        event: SessionEvent,
        is_over: bool,
    ) {
        let mut told = Hosted::new();
        told.asks_to_rewind();
        let is_skip = is_over && event == skipped();
        if replaying {
            told.back(OWN, false);
        }
        told.host.hear(Sequenced {
            by: by.map(|by| SubscriptionId(by.into())),
            ..at(RESUMED_AT, event)
        });
        if replaying {
            told.host.hear(at(HEAD, SessionEvent::ReplayComplete));
        }
        told.take();

        assert_eq!(!told.awaits_rewind(), is_over);
        assert_eq!(told.app.flash_text() == Some(SKIPPED), is_skip);
    }

    fn asked() -> Box<PermissionAsk> {
        Box::new(PermissionAsk {
            tool_call: ToolCallId(ASKED_CALL.into()),
            tool: ASKED_TOOL.into(),
            raw_input: Value::Null,
            scopes: Vec::new(),
            reason: None,
            project_answers: ProjectAnswers::Saved,
        })
    }

    fn at(seq: u64, event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(seq),
            origin: None,
            by: None,
            event,
        }
    }

    /// A catch-up the host rebuilt from its fold announces each ask that still stands, so any
    /// other is over. A replay of the log goes on from what the tab knew.
    #[test_case(true, true ; "a_replay_of_the_log")]
    #[test_case(false, false ; "a_prefix_of_the_fold")]
    fn an_ask_that_is_not_announced_again(resumed: bool, stands: bool) {
        let mut told = Hosted::new();
        let ask = SessionEvent::Ask {
            id: AskId(ASK.into()),
            ask: Ask::Permission(asked()),
        };
        told.hear(RESUMED_AT, ask);
        assert!(told.app.awaiting_input());

        told.back(OWN, resumed);
        told.hear(HEAD, SessionEvent::ReplayComplete);
        assert_eq!(told.app.awaiting_input(), stands);
    }

    const PROMPT: &str = "run the tests";
    const RUN: &str = "run-1";
    const NEXT_RUN: &str = "run-2";
    const ELSEWHERE: &str = "item-of-a-phone";
    const DRAWN_ONCE: &str = "a prompt's bubble shows once, whatever the tab missed";

    /// The tab's end of a session the test tells, and a tab that sent one
    /// prompt there and queued another behind it.
    struct Hosted {
        host: TabHost,
        updates: UnboundedReceiver<HostUpdate>,
        app: App,
        queue: TabQueue,
        notifications: RunNotificationState,
        sent: Vec<QueueItemId>,
        /// Each test answers for the host itself.
        _takes: Takes,
    }

    impl Hosted {
        fn new() -> Self {
            let (queue, takes) = queue_alone();
            queue.subscribed(SubscriptionId(OWN.into()));
            let (tell, updates) = unbounded_channel();
            let host = TabHost::new(tell);
            let mut app = test_app();
            app.queue = MessageQueue::new(queue.clone());
            let mut told = Self {
                host,
                updates,
                app,
                sent: Vec::new(),
                _takes: takes,
                queue,
                notifications: RunNotificationState::default(),
            };
            told.types();
            told.types();
            told.sent = told.queue.items(told.app.told());
            told
        }

        fn types(&mut self) {
            let typed = QueuedMessage {
                text: PROMPT.into(),
                images: Vec::new(),
            };
            let SubmitOutcome::Started(actions) = self.app.submit_prompt(typed) else {
                return;
            };
            for action in actions {
                if let Action::SendMessage(message) = action {
                    self.app.send_started(message);
                }
            }
        }

        /// Another client emptied the queue.
        fn drops_all(&mut self) {
            for item in self.sent.clone() {
                let reason = DropReason::Cancelled;
                self.hear(RESUMED_AT, SessionEvent::ItemDropped { item, reason });
            }
        }

        /// The host says it, and the tab hears what comes of it.
        fn hear(&mut self, seq: u64, event: SessionEvent) {
            self.host.hear(at(seq, event));
            self.take();
        }

        /// The tab subscribed again, as `id`, to the log it was on.
        fn back(&mut self, id: &str, resumed: bool) {
            self.host.rebound(&Subscription {
                id: SubscriptionId(id.into()),
                epoch: LogEpoch(EPOCH.into()),
                resumed,
                events: stream::empty().boxed(),
            });
        }

        /// The tab was behind, and the host tells `prefix` from its fold.
        fn rebuild(&mut self, prefix: Vec<SessionEvent>) {
            self.back(OWN, false);
            for event in prefix {
                self.hear(HEAD, event);
            }
            self.hear(HEAD, SessionEvent::ReplayComplete);
        }

        fn take(&mut self) {
            while let Ok(update) = self.updates.try_recv() {
                let notifications = &mut self.notifications;
                let _ = follow_host(&mut self.app, notifications, update);
            }
        }

        fn asks_to_rewind(&mut self) {
            let [first, second] = <[_; 2]>::try_from(self.sent.clone()).unwrap();
            self.hear(RESUMED_AT, started(RUN, &first));
            let prompt = CommittedMessage {
                id: MessageId(first.0),
                message: Message::user(PROMPT.into()).into(),
            };
            self.hear(RESUMED_AT, SessionEvent::MessageCommitted(prompt));
            let (item, reason) = (second, DropReason::Cancelled);
            self.hear(RESUMED_AT, SessionEvent::ItemDropped { item, reason });
            let entry = RewindEntry {
                turn_index: 0,
                prompt_preview: String::new(),
                prompt_text: String::new(),
            };
            for action in self.app.rewind_to(entry) {
                if let Action::Rewind(to) = action {
                    self.app.send_rewind(to);
                }
            }
        }

        fn awaits_rewind(&self) -> bool {
            !self.app.tracked().is_empty()
        }

        fn bubbles(&mut self) -> usize {
            self.app.main_chat().message_count()
        }

        fn rows(&mut self) -> Vec<String> {
            let chat = self.app.main_chat();
            chat.flush();
            let rows = (0..chat.message_count()).filter_map(|at| chat.message_at(at));
            rows.map(|row| row.text.clone()).collect()
        }
    }

    fn says(text: &str) -> SessionEvent {
        SessionEvent::MessageChunk {
            message: MessageId(KEPT.into()),
            kind: ChunkKind::Text,
            delta: text.into(),
        }
    }

    fn queue_of(items: &[QueueItemId]) -> SessionEvent {
        let items = items.iter().map(|id| QueueItem {
            id: id.clone(),
            by: None,
            work: QueuedWork::Prompt {
                input: PromptInput {
                    text: PROMPT.into(),
                    images: Vec::new(),
                },
                mode: Mode::Build,
                workflow: false,
                command: None,
            },
        });
        SessionEvent::Queue {
            items: items.collect(),
        }
    }

    fn started(run: &str, item: &QueueItemId) -> SessionEvent {
        SessionEvent::RunStarted {
            run: RunId(run.into()),
            cause: RunCause::Prompt {
                items: vec![item.clone()],
            },
        }
    }

    fn ended(run: &str) -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(run.into()),
            outcome: RunOutcome::Done {
                reason: DoneReason::EndTurn,
                num_turns: 1,
            },
            spent: SessionTotals::default(),
        }
    }

    /// The run the tab was in ended while it was behind, and so did one of
    /// another client after it, which is no news by itself.
    #[test]
    fn a_run_whose_end_was_missed_leaves_the_tab_idle() {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        let dropped = SessionEvent::ItemDropped {
            item: second,
            reason: DropReason::Cancelled,
        };
        told.hear(RESUMED_AT, dropped);
        told.hear(RESUMED_AT, started(RUN, &first));
        assert_eq!(told.app.status, Status::Streaming);

        let elsewhere = QueueItemId(ELSEWHERE.into());
        told.rebuild(vec![
            started(RUN, &first),
            ended(RUN),
            started(NEXT_RUN, &elsewhere),
            ended(NEXT_RUN),
        ]);

        assert_eq!(told.app.status, Status::Idle);
        assert!(!told.app.is_working());
    }

    /// Another client emptied the queue before anything ran, so no end of a run
    /// tells the tab.
    #[test]
    fn a_prompt_dropped_before_its_run_leaves_the_tab_idle() {
        let mut told = Hosted::new();
        for item in told.sent.clone() {
            assert_eq!(told.app.status, Status::Streaming);
            let reason = DropReason::Cancelled;
            told.hear(RESUMED_AT, SessionEvent::ItemDropped { item, reason });
        }
        assert_eq!(told.app.status, Status::Idle);
    }

    /// The fold does not name the queued prompt. One the host had listed is
    /// gone, one it never listed may be on its way until the host took it.
    #[test_case(true ; "listed_before")]
    #[test_case(false ; "never_listed")]
    fn a_prompt_the_fold_does_not_name_is_waited_on_only_while_it_may_come(listed: bool) {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        told.hear(RESUMED_AT, queue_of(slice::from_ref(&first)));
        if listed {
            told.hear(RESUMED_AT, queue_of(&told.sent.clone()));
        }

        let transcript = SessionEvent::HistoryReset {
            keep_through: None,
            messages: vec![CommittedMessage {
                id: MessageId(first.0.clone()),
                message: Message::user(PROMPT.into()).into(),
            }],
        };
        told.rebuild(vec![transcript, started(RUN, &first), ended(RUN)]);
        assert_eq!(told.app.is_working(), !listed);
        let took = CommandAck::Queued {
            item: second.clone(),
        };
        told.host.answered(Asked::Item(second), Ok(took));
        told.take();
        assert!(!told.app.is_working());
        assert_eq!(told.app.status, Status::Idle);
        assert_eq!(told.bubbles(), 1);
    }

    /// The user who quits or whose link is gone has no use for the news that a quota is
    /// missing.
    #[test_case(ApiError::Transport { message: PROMPT.into() }, false ; "the_link_is_lost")]
    #[test_case(ApiError::Unsupported { feature: PROMPT.into() }, true ; "the_host_refuses")]
    fn only_a_refused_quota_is_told(error: ApiError, is_told: bool) {
        let mut told = Hosted::new();
        told.host.answered(Asked::Quota, Err(error));
        told.take();
        assert_eq!(told.app.flash_text().is_some(), is_told);
    }

    /// The host neither queues nor runs what it had, so nothing is left to wait for, also
    /// ahead of the next run.
    #[test]
    fn a_prompt_a_rebuilt_catch_up_lacks_is_over() {
        let mut told = Hosted::new();
        told.hear(RESUMED_AT, queue_of(&told.sent.clone()));
        told.rebuild(Vec::new());

        let unsettled = told.app.queue.unsettled();
        assert!(unsettled.is_empty(), "{unsettled:?}");
        let tracked = told.queue.tracked();
        assert!(tracked.is_empty(), "{tracked:?}");
        assert!(!told.app.is_working());
    }

    /// The user gets the prompts back in the box, so nothing says that they are lost, whatever
    /// became of their answers. Of the rest he hears.
    #[test]
    fn a_host_that_ended_takes_no_prompt_along() {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        told.hear(RESUMED_AT, queue_of(slice::from_ref(&first)));
        told.app.queue_compact(None);
        let unanswered = || {
            let message = HOST_RESTARTED.to_owned();
            Err(ApiError::Transport { message })
        };
        let line = Asked::Shell {
            id: ShellId(CALL.into()),
            line: LINE.into(),
        };
        let asked = [Asked::Item(second.clone()), line];
        let answers = asked.map(|asked| (asked, unanswered()));

        told.host.settle(End::Host, answers.into());

        let updates = iter::from_fn(|| told.updates.try_recv().ok());
        let notes = updates.flat_map(|update| told.queue.notes(&update, told.app.told()));
        let notes: Vec<_> = notes.collect();
        let compaction = format!("{DROPPED} ({HOST_RESTARTED}): /compact");
        assert_eq!(notes, [format!("{LINE}: {HOST_RESTARTED}"), compaction]);
        let unrun = told.queue.take_unrun(told.app.told(), false).into_iter();
        let unrun = unrun.map(|(item, _)| item);
        assert_eq!(unrun.collect::<Vec<_>>(), [first, second]);
    }

    /// What another client asked shows with the run, though its message is yet to come.
    #[test_case(false, 2 ; "as_the_run_starts")]
    #[test_case(true, 1 ; "in_a_catch_up_from_the_fold")]
    fn another_clients_prompt_shows_ahead_of_its_message(missed: bool, bubbles: usize) {
        let mut told = Hosted::new();
        told.drops_all();
        assert_eq!(told.bubbles(), 1);
        let item = QueueItemId(ELSEWHERE.into());
        let events = vec![queue_of(slice::from_ref(&item)), started(RUN, &item)];

        if missed {
            told.rebuild(events);
        } else {
            for event in events {
                told.hear(RESUMED_AT, event);
            }
        }

        assert_eq!(told.bubbles(), bubbles, "{DRAWN_ONCE}");
    }

    /// Esc let go of both prompts, but the host has yet to hear of it as it
    /// takes the second one off its queue. Once the tab missed what became of
    /// that one, nothing tells.
    #[test]
    fn a_prompt_cut_by_esc_is_not_waited_on_again() {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        told.hear(RESUMED_AT, queue_of(&told.sent.clone()));
        told.hear(RESUMED_AT, queue_of(slice::from_ref(&second)));
        told.hear(RESUMED_AT, started(RUN, &first));
        cancel_app(&mut told.app);

        told.hear(RESUMED_AT, queue_of(&[]));
        assert!(!told.app.is_working());
        told.rebuild(vec![started(RUN, &first), ended(RUN)]);

        assert!(!told.app.is_working());
        assert_eq!(told.app.status, Status::Idle);
    }

    /// The user took the prompt out as a run took it, so it runs after all, and
    /// shows what the run answers.
    #[test]
    fn a_prompt_removed_too_late_still_shows() {
        let mut told = Hosted::new();
        let [first, second] = <[_; 2]>::try_from(told.sent.clone()).unwrap();
        told.hear(RESUMED_AT, started(RUN, &first));
        told.hear(RESUMED_AT, ended(RUN));
        told.app.queue.tab.remove(&second);
        assert!(!told.app.is_working());

        told.hear(RESUMED_AT, started(NEXT_RUN, &second));
        assert_eq!(told.bubbles(), 2, "{DRAWN_ONCE}");
    }

    /// The host told of the run, and the user hits Esc before the tab read that.
    #[test]
    fn esc_between_the_start_and_its_drawing_cuts_the_run() {
        let mut told = Hosted::new();
        let first = told.sent[0].clone();
        told.host.hear(at(RESUMED_AT, started(RUN, &first)));
        cancel_app(&mut told.app);
        let left = told.rows();

        told.take();
        told.hear(RESUMED_AT, says(LINE));

        assert_eq!(told.app.status, Status::Idle);
        assert!(!told.app.is_working());
        assert_eq!(told.rows(), left);
    }

    fn woken(run: &str) -> Vec<SessionEvent> {
        vec![SessionEvent::RunStarted {
            run: RunId(run.into()),
            cause: RunCause::Wake,
        }]
    }

    fn sent_from_a_phone(run: &str) -> Vec<SessionEvent> {
        let item = QueueItemId(format!("{ELSEWHERE}-{run}"));
        vec![queue_of(slice::from_ref(&item)), started(run, &item)]
    }

    /// No prompt of the tab is in such a run, so Esc goes by the one on screen.
    #[test_case(woken ; "a_wake")]
    #[test_case(sent_from_a_phone ; "of_another_client")]
    fn a_run_nobody_sent_here_is_cut_and_the_next_one_shows(starts: fn(&str) -> Vec<SessionEvent>) {
        let mut told = Hosted::new();
        told.drops_all();
        let hear = |told: &mut Hosted, run| {
            for event in starts(run).into_iter().chain([says(LINE)]) {
                told.hear(RESUMED_AT, event);
            }
        };
        hear(&mut told, RUN);
        assert_eq!(told.app.status, Status::Streaming);
        cancel_app(&mut told.app);
        let left = told.rows();

        told.hear(RESUMED_AT, says(NEXT_LINE));
        told.hear(RESUMED_AT, ended(RUN));
        assert_eq!(told.rows(), left);
        assert_eq!(told.app.status, Status::Idle);

        hear(&mut told, NEXT_RUN);
        assert_eq!(told.app.status, Status::Streaming);
        assert_eq!(told.rows().last().map(String::as_str), Some(LINE));
    }

    /// Typed with a run going on it waits in the panel, and else it is on screen at once.
    #[test_case(true ; "in_a_run")]
    #[test_case(false ; "while_idle")]
    fn a_prompt_typed_behind_a_rewind_is_not_cut(in_run: bool) {
        let mut told = Hosted::new();
        told.asks_to_rewind();
        if !in_run {
            told.hear(RESUMED_AT, ended(RUN));
        }
        told.types();
        if in_run {
            told.hear(RESUMED_AT, ended(RUN));
        }
        told.host.hear(Sequenced {
            by: Some(SubscriptionId(OWN.into())),
            ..at(RESUMED_AT, cut(None))
        });
        told.take();
        let waiting = told.queue.items(told.app.told());
        assert_eq!(waiting.len(), 1);

        let cause = RunCause::Prompt { items: waiting };
        let run = RunId(NEXT_RUN.into());
        told.hear(RESUMED_AT, SessionEvent::RunStarted { run, cause });

        assert_eq!(told.app.status, Status::Streaming);
        assert_eq!(told.rows(), [PROMPT]);
    }

    /// The link was gone for longer than the host keeps a subscription, so the
    /// cut comes under the one the tab had when it asked.
    #[test]
    fn a_rewind_is_the_tabs_own_after_it_got_a_new_subscription() {
        let mut told = Hosted::new();
        told.asks_to_rewind();
        told.back(OTHER, true);
        told.host.hear(Sequenced {
            by: Some(SubscriptionId(OWN.into())),
            ..at(RESUMED_AT + 1, cut(None))
        });
        told.host
            .hear(at(RESUMED_AT + 1, SessionEvent::ReplayComplete));

        told.take();
        assert!(!told.awaits_rewind());
    }
}
