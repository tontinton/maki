//! What must hold, as the module doc lists it.

use std::collections::HashSet;
use std::mem;
use std::sync::Arc;
use std::time::Instant;

use maki_protocol::{
    DoneReason, MessageId, PlanFile, QueueItemId, QueuedWork, RunCause, RunOutcome, RunRecord,
    SessionView, ToolCallId,
};
use maki_providers::TokenUsage;
use maki_server::persist::{Draft, GAP};
use maki_server::testing::sessions::{Checked, Held, end_work, hosts_go_on, is_working, trace};
use maki_storage::sessions::SessionMeta;
use tokio::time::sleep;

use super::overheard::ids_of;
use super::process::End;
use super::stored::{check_alone, check_kept};
use super::world::{
    A_TICK, A_WHILE, Fate, Goad, Left, MAX_ROUNDS, OWN_PROMPT, Prompt, Words, World, chat_words,
    message_words, open_run, transcript_words,
};
use crate::AppSession;
use crate::components::Status;

const TURN_START: &str = "TurnStart";
/// How the autocmds start that come from the agent. The tab fires the others.
const OF_THE_AGENT: [&str; 5] = [
    "Turn",
    "Tool",
    "AutoCompacting",
    "CompactionDone",
    "SessionRewound",
];
const TURN_ENDS: [&str; 2] = ["TurnEnd", "TurnError"];

const HOST_TASK_ENDED: &str = "the tab's host task ended";
const NOT_OPENED_AND_CLOSED: &str = "plugins heard two turns start or end in a row, with";
const NOT_AS_SPOKEN: &str = "plugins heard something else than the agent said";
const UNHEARD: &str = "plugins and the tab did not hear the same of the agent";
const HELD_UP: &str = "what plugins ask for waits for good";
const IDLE_IN_A_RUN: &str = "the user knows of an open run, and the tab reads";
const NEVER_RESTS: &str = "it never comes to rest";
const HOST_STILL_QUEUES: &str = "the host still has prompts queued";
const HOST_STILL_RUNS: &str = "the host still has a run open";
const OTHER_FOLD: &str = "the tab's fold has another transcript than its host";
const OTHER_TRANSCRIPT: &str = "the session keeps another transcript than its clients saw";
const OTHER_DRAFT: &str = "the host has another draft than the tab";
const OTHER_PLAN: &str = "the host has another plan file than the tab";
const NEVER_IDLE: &str = "the tab works for good";
const PANEL_NOT_EMPTY: &str = "the panel still lists prompts";
const NEVER_DRAINED: &str = "the tab never heard the queue drained";
const NEVER_NOTIFIED: &str = "the end of a turn is never notified";
const TURN_LEFT_OPEN: &str = "plugins never heard the last turn end";
const STILL_TRACKED: &str = "the tab still tracks";
const STILL_IN_FLIGHT: &str = "still in flight";
const EMPTIED_ON_DISK: &str = "a session a rewind emptied is still on disk";
const LEFT_NOT_AS_IT_ENDED: &str =
    "a session left has a file exactly when it ended with a transcript";
const OUT_OF_ORDER: &str = "the rows are out of order";
const LOST_DRAFT: &str = "the draft changed";
const LOOKED_AT: &str = "a session only looked at changed its file";
const OLD_COPY: &str = "the tab shows an old copy of its session";
const OUT_OF_TURN: &str = "the prompts wait in another order than they were typed";
const SHORT_TOTAL: &str = "the tab shows another total than its session has";
const NOT_RECORDED: &str = "the host stores nothing of the session";
const OTHER_QUEUE: &str = "the session keeps another queue than its clients saw";
const WROTE_LATE: &str = "a session of the last process was written since";
const RESULT_LOST: &str = "no run will read the result of";
const DELETED_IS_LISTED: &str = "a task the user deleted is listed again";
const NOTHING_TO_SHOW: &str = "the tab lists a task that has nothing to show";

macro_rules! check {
    ($holds:expr, $($why:tt)+) => {
        if !$holds {
            return Err(format!($($why)+));
        }
    };
}

fn is_cancelled(record: &RunRecord) -> bool {
    let outcome = record.ended.as_ref().map(|end| &end.outcome);
    matches!(
        outcome,
        Some(RunOutcome::Done {
            reason: DoneReason::Cancelled,
            ..
        })
    )
}

fn message_ids(view: &SessionView) -> Vec<MessageId> {
    let transcript = view.root.transcript.iter();
    transcript.map(|told| told.id.clone()).collect()
}

/// Whether the prompts of the user wait in the order he typed them.
pub(super) fn is_in_turn(queued: &[String]) -> bool {
    let own = queued
        .iter()
        .filter_map(|text| text.strip_prefix(OWN_PROMPT));
    let typed: Vec<u32> = own.filter_map(|nth| nth.parse().ok()).collect();
    typed.is_sorted()
}

pub(super) fn same_draft(before: &Draft, after: &Draft) -> Checked {
    check!(before == after, "{LOST_DRAFT}: {before:?} is {after:?}");
    Ok(())
}

/// `may_be_ahead` if the host may know more of the plan by now than the tab had heard as it
/// left: that there is one, and that it is offered.
fn check_plan(meta: &SessionMeta, plan: Option<&PlanFile>, may_be_ahead: bool) -> Checked {
    let kept = meta.plan_path.as_ref().map(|path| PlanFile {
        path: path.into(),
        shown: meta.plan_written,
    });
    let is_ahead = |kept: &PlanFile| {
        plan.is_none_or(|plan| plan.path == kept.path && (kept.shown || !plan.shown))
    };
    check!(
        kept.as_ref() == plan || may_be_ahead && kept.as_ref().is_some_and(is_ahead),
        "the session keeps the plan {kept:?}, not {plan:?}"
    );
    Ok(())
}

impl World {
    /// What must hold at any time.
    pub(super) fn check(&mut self) -> Checked {
        if let Some(why) = self.failed.take() {
            return Err(why);
        }
        check!(!self.tab.session().is_finished(), "{HOST_TASK_ENDED}");
        self.hear_plugins()?;

        let app = &self.tab.app;
        self.committed.extend(transcript_words(app.told()));
        let history = self.tab.session().history.load();
        self.said
            .extend(history.messages.iter().flat_map(message_words));
        if let Some(open) = open_run(app.told())
            && !self.left_runs.contains(&open.run)
        {
            check!(
                app.status == Status::Streaming,
                "{IDLE_IN_A_RUN} {:?}",
                app.status
            );
        }
        check!(
            self.waiting.is_empty() || app.is_working(),
            "the tab reads idle, though {} it sent is not over",
            self.named(&self.waiting)
        );

        let words = chat_words(&mut self.tab.app);
        for (at, word) in words.iter().enumerate() {
            check!(!words[..at].contains(word), "{word} shows twice: {words:?}");
            check!(!self.stale.contains(word), "{word} is of a session before");
        }
        Ok(())
    }

    pub(super) fn hear_plugins(&mut self) -> Checked {
        while let Some((event, data)) = self.plugins.try_recv_autocmd() {
            trace(format!("  plugins hear {event}"));
            if !OF_THE_AGENT.iter().any(|kind| event.starts_with(kind)) {
                continue;
            }
            let starts = event == TURN_START;
            if starts || TURN_ENDS.contains(&event.as_str()) {
                check!(self.in_turn != starts, "{NOT_OPENED_AND_CLOSED} {event}");
                self.in_turn = starts;
                self.turns += usize::from(!starts);
                if !starts && self.goad == Goad::Armed {
                    self.goad = Goad::Sent;
                }
            }
            self.heard.push_back((event, data));
        }
        // Either can be ahead of the other.
        while let (Some(heard), Some(spoken)) = (self.heard.front(), self.spoken.front()) {
            check!(
                heard == spoken,
                "{NOT_AS_SPOKEN}: {heard:?}, not {spoken:?}"
            );
            self.heard.pop_front();
            self.spoken.pop_front();
        }
        Ok(())
    }

    /// The prompts behind `items`.
    fn named<'a>(&self, items: impl IntoIterator<Item = &'a QueueItemId>) -> String {
        let names: Vec<&str> = items
            .into_iter()
            .map(|item| {
                let mut prompts = self.prompts.iter();
                let prompt = prompts.find(|prompt| prompt.items.contains(item));
                prompt.map_or("a compaction", |prompt| &prompt.text)
            })
            .collect();
        names.join(", ")
    }

    /// Lets everything end: the model answers, and all work is done.
    pub(super) async fn settle(&mut self) -> Checked {
        self.disk.unblock();
        hosts_go_on();
        self.censor.decide();
        self.tab.app.close_all_overlays();
        self.is_held = false;
        let mut rested = 0;
        let mut wound_up = false;
        for _ in 0..MAX_ROUNDS {
            let mut moved = self.catch_up(A_WHILE).await?;
            moved |= self.script.end(None) || end_work(0);
            rested = if moved { 0 } else { rested + 1 };
            if rested > 1 && self.resynced && !mem::replace(&mut wound_up, true) {
                self.check_let_go()?;
                // The run of the next prompt would fill a session a gap emptied.
                let view = self.phone.fold().await;
                self.check_emptied(&view).await?;
                self.type_prompt();
                self.note_sent();
                rested = 0;
            }
            if rested > 1 {
                return self.check_settled().await;
            }
        }
        Err(NEVER_RESTS.into())
    }

    /// Whatever the tab missed, no prompt it sent is left once nothing moves.
    fn check_let_go(&self) -> Checked {
        let left = self.tab.session().queue.tracked();
        check!(left.is_empty(), "{STILL_TRACKED} {left:?}");
        let in_flight = self.tab.app.queue.in_flight();
        let in_flight: Vec<_> = in_flight.map(|(item, ..)| item).collect();
        check!(
            in_flight.is_empty(),
            "{STILL_IN_FLIGHT}: {}",
            self.named(in_flight)
        );
        Ok(())
    }

    /// What must hold once nothing is left to do.
    async fn check_settled(&mut self) -> Checked {
        let view = self.phone.fold().await;
        let app = &self.tab.app;
        check!(view.queue.is_empty(), "{HOST_STILL_QUEUES}");
        check!(open_run(&view).is_none(), "{HOST_STILL_RUNS}");
        let ids = message_ids(&view);
        check!(ids == message_ids(app.told()), "{OTHER_FOLD}");
        self.check_deleted(&view)?;

        check!(
            matches!(app.status, Status::Idle | Status::Error { .. }),
            "{NEVER_IDLE} as {:?}",
            app.status
        );
        check!(!app.is_working(), "{NEVER_IDLE}");
        check!(app.queue.panel_len(app.told()) == 0, "{PANEL_NOT_EMPTY}");
        let kept = app.kept();
        check!(
            self.is_tabs_draft(&view.draft, &kept.draft.text),
            "{OTHER_DRAFT}: {:?}, not {:?}",
            view.draft,
            kept.draft.text
        );
        check!(view.plan_file == kept.plan, "{OTHER_PLAN}");
        check!(!self.undrained, "{NEVER_DRAINED}");
        check!(
            !self.tab.notifications.waiting_for_drain(),
            "{NEVER_NOTIFIED}"
        );
        check!(!self.in_turn, "{TURN_LEFT_OPEN}");
        let is_turn = |record: &&RunRecord| !matches!(record.cause, RunCause::Compact { .. });
        let turns = view.root.runs.iter().filter(is_turn).count();
        check!(
            self.turns == turns,
            "plugins heard {} turns of {turns}",
            self.turns
        );
        check!(
            self.heard.is_empty() && self.spoken.is_empty(),
            "{UNHEARD}: {:?}, {:?}",
            self.heard,
            self.spoken
        );
        let is_held_up = self.tab.holds_plugins_up(Instant::now()) || self.goad == Goad::Sent;
        check!(!is_held_up, "{HELD_UP}");
        let app = &self.tab.app;
        let left = app.tracked();
        check!(left.is_empty(), "{STILL_TRACKED} {left:?}");
        self.check_let_go()?;
        self.check_runs(&view)?;
        self.check_words(&view)?;
        self.check_prompts(&view)?;
        for left in mem::take(&mut self.left) {
            self.check_left(left).await?;
        }
        self.check_emptied(&view).await?;
        self.check_stored()?;
        sleep(GAP + A_TICK).await;
        self.disk.writer.flush().await;
        self.tab.app.refresh();
        let stored = Arc::clone(&self.tab.app.state.session);
        self.check_on_disk(&stored)?;
        self.check_results_wait(&stored)?;
        self.check_held(&stored)
    }

    /// What the chat still waits for is with its mailbox. A result a wake took and never
    /// told would be owed for good. An agent that outlived its host reads the same mailbox,
    /// and only that host could have told what it took.
    fn check_results_wait(&self, stored: &AppSession) -> Checked {
        let waiting = self.tab.session().mailbox().unsettled();
        let mut owed = stored.meta.pending_background.iter();
        let lost = owed.find(|call| !waiting.contains(call));
        check!(self.was_hung || lost.is_none(), "{RESULT_LOST} {lost:?}");
        Ok(())
    }

    /// What must hold of the document the host stores once nothing moves. The tab shows
    /// that document.
    pub(super) fn check_stored(&mut self) -> Checked {
        let app = &self.tab.app;
        let stored = app.saved.session().ok_or(NOT_RECORDED)?;
        let waits = self.overheard.is_rewinding(stored.id);
        if self.is_deaf && is_working() && waits {
            // Work that ignores its stop holds up the cut and the end of its task, and until
            // then the document stays as it was.
            return Ok(());
        }
        check!(
            app.state.session.revision() == stored.revision(),
            "{OLD_COPY}"
        );
        let spent = TokenUsage::from(app.spent());
        check!(
            spent == stored.token_usage,
            "{SHORT_TOTAL}: {spent:?}, not {:?}",
            stored.token_usage
        );
        let told = message_ids(app.told());
        let told: Vec<_> = told.into_iter().map(|id| id.0).collect();
        let ids = ids_of(stored.messages());
        check!(ids == told, "{OTHER_TRANSCRIPT}: {ids:?}, not {told:?}");
        // One a plugin dropped never runs, so the file lets go of it at once, and the queue
        // as its run ends.
        let refused = self.censor.dropped();
        let running = open_run(app.told()).map_or(&[][..], |open| open.cause.items());
        let queue = app.told().queue.iter().filter_map(|item| match &item.work {
            QueuedWork::Prompt { input, .. } => Some((&item.id, &input.text)),
            _ => None,
        });
        let queue = queue.filter(|(id, text)| !(running.contains(id) && refused.contains(*text)));
        let queue = queue.map(|(_, text)| text).filter(|text| !text.is_empty());
        let queue: Vec<_> = queue.collect();
        let meta = &stored.meta;
        let queued: Vec<_> = meta.queued_messages.iter().collect();
        check!(queued == queue, "{OTHER_QUEUE}: {queued:?}, not {queue:?}");

        self.overheard.check(&stored)?;
        self.check_deleted(app.told())?;
        // One that a cut took before its host heard of the delete keeps its tab.
        let is_forgotten = |id: &str| app.told().is_forgotten(&ToolCallId(id.to_owned()), None);
        let mut tasks = app.task_states();
        let back = tasks.find(|task| is_forgotten(task.id));
        check!(back.is_none(), "{DELETED_IS_LISTED}");
        check_alone(&stored)?;
        check_kept(&stored, &self.unsaid_so_far(), &refused, &self.said)?;
        self.wanted.check(&stored)?;
        let kept = app.kept();
        self.check_draft(meta, &kept.draft.text)?;
        check_plan(meta, kept.plan.as_ref(), false)?;
        self.rested = self.overheard.moments(stored.id);
        Ok(())
    }

    fn check_deleted(&self, view: &SessionView) -> Checked {
        let tasks = view.tasks();
        let mut tasks = tasks.iter();
        let back = tasks.find(|task| self.overheard.is_deleted(&task.call.0));
        check!(back.is_none(), "{DELETED_IS_LISTED}: {back:?}");
        Ok(())
    }

    fn check_draft(&self, meta: &SessionMeta, of_tab: &str) -> Checked {
        let draft = meta.input_draft.as_deref().unwrap_or_default();
        check!(
            self.is_tabs_draft(draft, of_tab),
            "{OTHER_DRAFT}: {draft:?}, not {of_tab:?}"
        );
        Ok(())
    }

    fn check_held(&self, stored: &AppSession) -> Checked {
        if stored.messages().is_empty() {
            return Ok(());
        }
        Held::of(stored, &self.disk.storage)?.check(&self.overheard.held(stored.id))
    }

    /// A restore opens no task whose transcript no process ever got. A call that moved has its
    /// row to show, whether its process got to the end of the turn or not.
    pub(super) fn check_restored(&self) -> Checked {
        let app = &self.tab.app;
        let session = &app.state.session;
        let transcripts = session.subagent_messages();
        let chats = transcripts.values().flat_map(|chat| chat.iter());
        let receipts = session.messages().iter().chain(chats);
        let receipts = receipts.flat_map(|message| &message.receipts);
        let owed = &session.meta.pending_background;
        let moved: HashSet<&str> = receipts.chain(owed).map(String::as_str).collect();
        let mut tasks = app.task_states();
        let empty =
            tasks.find(|task| !transcripts.contains_key(&**task.id) && !moved.contains(&**task.id));
        check!(empty.is_none(), "{NOTHING_TO_SHOW}");
        Ok(())
    }

    /// A session a rewind emptied leaves disk, whoever asked for it.
    async fn check_emptied(&self, view: &SessionView) -> Checked {
        if !self.rewound || !view.root.transcript.is_empty() {
            return Ok(());
        }
        self.disk.writer.flush().await;
        let id = self.tab.app.state.session.id;
        check!(
            AppSession::load(id, &self.disk.storage).is_err(),
            "{EMPTIED_ON_DISK}"
        );
        Ok(())
    }

    /// `/new` leaves every prompt in the file of the session it was for.
    pub(super) async fn check_left(&mut self, mut left: Left) -> Checked {
        self.check_end_on_disk(&mut left, End::InTime).await
    }

    /// Nobody writes what a process let go of but the one that takes it over.
    pub(super) fn check_sealed(&self, left: &Left) -> Checked {
        let is_as_sealed = left.sealed == Some(self.disk.file(left.id));
        check!(is_as_sealed, "{WROTE_LATE}");
        Ok(())
    }

    pub(super) async fn check_end_on_disk(&mut self, left: &mut Left, end: End) -> Checked {
        self.disk.writer.flush().await;
        if left.sealed.is_some() {
            return self.check_sealed(left);
        }
        let is_as_opened = left.opened.is_some() && left.opened == self.disk.file(left.id);
        if left.is_untouched && left.opened.is_some() {
            check!(is_as_opened, "{LOOKED_AT}");
            return Ok(());
        }
        let stored = AppSession::load(left.id, &self.disk.storage);
        let is_empty = left.history.load().messages.is_empty();
        check!(
            stored.is_err() == is_empty || end == End::Hung,
            "{LEFT_NOT_AS_IT_ENDED}"
        );
        let Ok(stored) = stored else {
            return Ok(());
        };
        if is_as_opened && !self.overheard.is_changed(left.id) {
            // Nothing that was done to it came to anything.
            return self.check_wanted(left, &stored, end);
        }
        if let Some(mut phone) = left.heard.take() {
            let view = phone.look().await;
            let told = message_ids(view).into_iter().map(|id| id.0);
            let (ids, told) = (ids_of(stored.messages()), told.collect::<Vec<_>>());
            check!(ids == told, "{OTHER_TRANSCRIPT}: {ids:?}, not {told:?}");
        }
        self.check_end(left, &stored, end)
            .and_then(|()| match end {
                End::InTime => self.check_held(&stored),
                End::Hung => Ok(()),
            })
            .map_err(|why| format!("in a session left: {why}"))
    }

    /// A session the tab let go of `stored` all of it, and what the user said last.
    pub(super) fn check_end(&mut self, left: &Left, stored: &AppSession, end: End) -> Checked {
        check_alone(stored)?;
        self.check_wanted(left, stored, end)?;
        check_plan(&stored.meta, left.plan.as_ref(), left.has_planned)?;
        if end == End::Hung {
            let agent = &left.history.load().messages;
            return self.overheard.check_hung(stored, left.rested, agent);
        }
        let untold = self.script.billed(left.id);
        self.overheard.check_ended(stored, untold)
    }

    /// Whatever its host got to.
    fn check_wanted(&self, left: &Left, stored: &AppSession, end: End) -> Checked {
        let meta = &stored.meta;
        let censored = self.censor.dropped();
        check_kept(stored, &left.prompts, &censored, &left.said)?;
        let mut queued = meta.queued_messages.iter();
        // A hung host heard of no drop.
        let is_back = |text: &String| {
            left.taken_back.contains(text) || end == End::InTime && censored.contains(text)
        };
        let back = queued.find(|text| is_back(text));
        check!(
            back.is_none(),
            "{back:?} would run, and the user took it back"
        );
        let queued = &meta.queued_messages;
        check!(
            left.is_reordered || is_in_turn(queued),
            "{OUT_OF_TURN}: {queued:?}"
        );
        left.wanted.check(stored)?;
        let draft = meta.input_draft.as_deref().unwrap_or_default();
        check!(
            draft == left.draft,
            "{LOST_DRAFT}: {:?} is {draft:?}",
            left.draft
        );
        Ok(())
    }

    /// A cancel hits only what the user saw, or another client named.
    fn check_runs(&self, view: &SessionView) -> Checked {
        for record in view.root.runs.iter().filter(|it| is_cancelled(it)) {
            let items = record.cause.items();
            let typed_after =
                |item: &&QueueItemId| self.known.contains(item) && !self.left_items.contains(item);
            if self.left_runs.contains(&record.run)
                && let Some(item) = items.iter().find(typed_after)
            {
                let name = self.named([item]);
                return Err(format!("{name} went with a run the user cut before"));
            }
            // A stop of what else was there hits the run of a result that nobody saw yet.
            let is_woken = record.cause == RunCause::Wake && !self.stopped_items.is_empty();
            check!(
                is_woken
                    || self.stopped_runs.contains(&record.run)
                    || items.iter().any(|item| self.stopped_items.contains(item)),
                "the run of {} was cut, though nobody meant it",
                self.named(items)
            );
        }
        Ok(())
    }

    /// Whether the user cut the run `word` is of.
    fn is_left(&self, word: &str) -> bool {
        let run = self.said_in.get(word);
        let mut prompts = self.prompts.iter().filter(|prompt| prompt.text == word);
        run.is_some_and(|run| self.left_runs.contains(run))
            || prompts.any(|it| it.items.iter().any(|item| self.left_items.contains(item)))
    }

    /// The rows agree with the transcript.
    fn check_words(&mut self, view: &SessionView) -> Checked {
        let is_reply = |word: &String| !self.summaries.contains(word);
        let mut told = transcript_words(view);
        told.retain(is_reply);
        let mut shown = chat_words(&mut self.tab.app);
        shown.retain(is_reply);
        let seen = format!("shown {shown:?}, told {told:?}");
        for word in &told {
            check!(
                shown.contains(word) || self.is_left(word),
                "{word} does not show: {seen}"
            );
        }
        let common = |words: &Words, others: &Words| -> Words {
            // One cut before it ran stays where it was typed.
            let is_placed = |word: &&String| others.contains(word) && !self.is_left(word);
            let words = words.iter().filter(is_placed);
            words.cloned().collect()
        };
        check!(
            common(&told, &shown) == common(&shown, &told),
            "{OUT_OF_ORDER}: {seen}"
        );
        let void: HashSet<String> = self.script.voided();
        // One dropped as it went out again keeps its bubble.
        let censored = self.censor.dropped();
        for word in shown.iter().filter(|word| !told.contains(word)) {
            check!(
                self.compacted || censored.contains(word) || !self.committed.contains(word),
                "{word} still shows after a rewind: {seen}"
            );
            check!(
                !void.contains(word) || self.committed.contains(word) || self.is_left(word),
                "{word} still shows after a retry: {seen}"
            );
        }
        Ok(())
    }

    /// No prompt is lost, and each that ran has its bubble.
    fn check_prompts(&mut self, view: &SessionView) -> Checked {
        let told = transcript_words(view);
        let shown = chat_words(&mut self.tab.app);
        let draft = self.tab.app.input_box.buffer.value();
        for prompt in &self.prompts {
            let Prompt { text, fate, .. } = prompt;
            let mut runs = view.root.runs.iter().map(|record| record.cause.items());
            let ran = runs.any(|items| items.iter().any(|item| prompt.items.contains(item)));
            check!(
                ran || prompt.told
                    || draft.contains(text)
                    || prompt.is_known()
                    || self.resynced && *fate == Some(Fate::Dropped),
                "{text} is lost ({fate:?})"
            );
            check!(
                !ran || fate.is_some()
                    || self.compacted
                    || shown.contains(text)
                    || self.is_left(text),
                "{text} ran and has no bubble: shown {shown:?}, told {told:?}"
            );
        }
        Ok(())
    }
}
