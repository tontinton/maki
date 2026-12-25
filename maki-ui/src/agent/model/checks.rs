//! What must hold, as the module doc lists it.

use std::collections::HashSet;
use std::mem;

use maki_protocol::{
    DoneReason, MessageId, QueueItemId, RunCause, RunOutcome, RunRecord, SessionView,
};
use maki_server::testing::sessions::{Checked, Held, end_work, trace};

use super::shadow::{check_runs_once, compare};
use super::world::{
    A_WHILE, Fate, Left, MAX_ROUNDS, Prompt, Words, World, chat_words, message_words, open_run,
    transcript_words,
};
use crate::AppSession;
use crate::components::Status;

const TURN_START: &str = "TurnStart";
const TURN_ENDS: [&str; 2] = ["TurnEnd", "TurnError"];

const HOST_TASK_ENDED: &str = "the tab's host task ended";
const NOT_OPENED_AND_CLOSED: &str = "plugins heard two turns start or end in a row, with";
const IDLE_IN_A_RUN: &str = "the user knows of an open run, and the tab reads";
const NEVER_RESTS: &str = "it never comes to rest";
const HOST_STILL_QUEUES: &str = "the host still has prompts queued";
const HOST_STILL_RUNS: &str = "the host still has a run open";
const OTHER_FOLD: &str = "the tab's fold has another transcript than its host";
const OTHER_FILE: &str = "the session keeps another transcript";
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
const LOST_DRAFT: &str = "a reload changed the draft";
const ONE_FILE: &str = "of a session left, only one of the two writers has a file";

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

/// Every one of `prompts` is in the transcript or in the queue, unless a summary stands
/// for it.
pub(super) fn check_kept(
    saved: &AppSession,
    prompts: &[String],
    said: &HashSet<String>,
) -> Checked {
    let is_summed_up = saved.messages().iter().any(|it| it.compaction.is_some());
    let transcript = saved.messages().iter().flat_map(message_words);
    let queued = saved.meta.queued_messages.iter().cloned();
    let words: Words = transcript.chain(queued).collect();
    for text in prompts {
        check!(
            words.contains(text) || is_summed_up && said.contains(text),
            "{text} is not in the session left: {words:?}"
        );
    }
    Ok(())
}

pub(super) fn same_draft(before: &str, after: &str) -> Checked {
    check!(before == after, "{LOST_DRAFT}: {before:?} is {after:?}");
    Ok(())
}

impl World {
    /// What must hold at any time.
    pub(super) fn check(&mut self) -> Checked {
        if let Some(why) = self.failed.take() {
            return Err(why);
        }
        check!(!self.tab.session.is_finished(), "{HOST_TASK_ENDED}");
        self.hear_plugins()?;

        let app = &self.tab.app;
        self.committed.extend(transcript_words(app.told()));
        let history = self.tab.session.history.load();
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
        while let Some((event, _)) = self.plugins.try_recv_autocmd() {
            trace(format!("  plugins hear {event}"));
            let starts = event == TURN_START;
            if !starts && !TURN_ENDS.contains(&event.as_str()) {
                continue;
            }
            check!(self.in_turn != starts, "{NOT_OPENED_AND_CLOSED} {event}");
            self.in_turn = starts;
            self.turns += usize::from(!starts);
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
                prompt.map_or("a compaction or a wake", |prompt| &prompt.text)
            })
            .collect();
        names.join(", ")
    }

    /// Lets everything end: the model answers, and all work is done.
    pub(super) async fn settle(&mut self) -> Checked {
        self.disk.unblock();
        let mut rested = 0;
        let mut wound_up = false;
        for _ in 0..MAX_ROUNDS {
            let mut moved = self.catch_up(A_WHILE).await?;
            moved |= self.script.end(None) || end_work(0);
            rested = if moved { 0 } else { rested + 1 };
            if rested > 1 && self.resynced && !mem::replace(&mut wound_up, true) {
                // What dropped while the tab was behind is let go of as the
                // next run starts. That run would fill a session a gap emptied.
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

    /// What must hold once nothing is left to do.
    async fn check_settled(&mut self) -> Checked {
        let view = self.phone.fold().await;
        let app = &self.tab.app;
        check!(view.queue.is_empty(), "{HOST_STILL_QUEUES}");
        check!(open_run(&view).is_none(), "{HOST_STILL_RUNS}");
        let ids = message_ids(&view);
        check!(ids == message_ids(app.told()), "{OTHER_FOLD}");
        let saved = app.state.session.messages().iter();
        let saved: Vec<_> = saved.filter_map(|it| it.message_id.clone()).collect();
        let told: Vec<_> = ids.into_iter().map(|id| id.0).collect();
        check!(saved == told, "{OTHER_FILE}: {saved:?}, not {told:?}");

        check!(
            matches!(app.status, Status::Idle | Status::Error { .. }),
            "{NEVER_IDLE} as {:?}",
            app.status
        );
        check!(!app.is_working(), "{NEVER_IDLE}");
        check!(app.queue.panel_len() == 0, "{PANEL_NOT_EMPTY}");
        let kept = app.kept();
        check!(
            self.is_tabs_draft(&view.draft, &kept.draft),
            "{OTHER_DRAFT}: {:?}, not {:?}",
            view.draft,
            kept.draft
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
        let left: Vec<_> = self
            .tab
            .session
            .queue
            .tracked()
            .into_iter()
            .chain(app.tracked())
            .collect();
        check!(left.is_empty(), "{STILL_TRACKED} {left:?}");
        let in_flight: Vec<_> = app.queue.in_flight().map(|(item, ..)| item).collect();
        check!(
            in_flight.is_empty(),
            "{STILL_IN_FLIGHT}: {}",
            self.named(in_flight)
        );
        self.check_runs(&view)?;
        self.check_words(&view)?;
        self.check_prompts(&view)?;
        for left in mem::take(&mut self.left) {
            self.check_left(left).await?;
        }
        self.check_emptied(&view).await?;
        self.compare()?;
        self.check_files().await?;
        self.check_archives()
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

    /// `/new` leaves every prompt in the file of the session it was for, and both
    /// writers keep the same of it.
    pub(super) async fn check_left(&mut self, mut left: Left) -> Checked {
        self.disk.flush().await;
        if let Some((mut phone, plan)) = left.heard.take() {
            let view = phone.look().await;
            check!(
                self.is_tabs_draft(&view.draft, ""),
                "{OTHER_DRAFT}: {:?} in a session left",
                view.draft
            );
            check!(view.plan_file == plan, "{OTHER_PLAN} in a session left");
        }
        let saved = AppSession::load(left.id, &self.disk.storage);
        let is_empty = left.history.load().messages.is_empty();
        check!(saved.is_err() == is_empty, "{LEFT_NOT_AS_IT_ENDED}");
        let Ok(saved) = saved else {
            check!(self.disk.recorded(left.id).is_none(), "{ONE_FILE}");
            return Ok(());
        };
        check_kept(&saved, &left.prompts, &left.said)?;
        let host = self.recorded(left.id)?;
        let accepted = self.accepted_left(left.id, left.kept_queued);
        compare(&saved, &host, &accepted)
            .and_then(|()| self.check_host_file(&host, left.untouched.as_ref()))
            .and_then(|()| self.check_host(&host))
            .and_then(|()| check_runs_once(&saved))
            .map_err(|why| format!("in a session left: {why}"))
    }

    /// The recorder has all the tab does between file and archive. It can have more: a
    /// frame can hide from the tab what came and was cut within it (D12).
    fn check_archives(&self) -> Checked {
        let id = self.tab.app.state.session.id;
        let held = |dir| {
            let stored = AppSession::read_only(id, dir).ok();
            stored.map(|stored| Held::of(&stored, dir)).transpose()
        };
        let Some(mut tab) = held(&self.disk.storage)? else {
            return Ok(());
        };
        // A task with nothing to show is in the tab's alone, see D2.
        tab.subagents.retain(|id| tab.transcripts.contains(id));
        for held in tab.state() {
            held.retain(|id| !self.overheard.may_lack(id));
        }
        tab.messages.retain(|id| !self.overheard.may_lack(id));
        let host = held(self.disk.shadow.storage())?.unwrap_or_default();
        host.check(&tab)
            .map_err(|why| format!("on the recorder's disk {why}"))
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
            check!(
                self.stopped_runs.contains(&record.run)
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
        for word in shown.iter().filter(|word| !told.contains(word)) {
            check!(
                self.compacted || !self.committed.contains(word),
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
