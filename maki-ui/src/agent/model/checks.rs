//! What must hold, as the module doc lists it.

use std::collections::HashSet;
use std::iter;
use std::mem;

use maki_agent::SessionMailbox;
use maki_protocol::{
    MessageId, PlanFile, QueuedWork, RunCause, RunRecord, SessionId, SessionView, ToolCallId,
};
use maki_providers::TokenUsage;
use maki_server::persist::GAP;
use maki_server::testing::Watch;
use maki_server::testing::sessions::{Checked, end_work, hosts_go_on, is_working, trace};
use maki_storage::sessions::SessionMeta;

use super::desk::{
    A_TICK, A_WHILE, MAX_ROUNDS, OWN_PROMPT, STILL_TRACKED, chat_words, open_run, transcript_words,
};
use super::overheard::{Overheard, ids_of};
use super::process::End;
use super::script::Script;
use super::stored::{Wanted, boxed, check_alone, check_kept, words_in};
use super::world::{Fired, Goad, Tab, World};
use crate::AppSession;
use crate::agent::tui_subscriber;

const TURN_START: &str = "TurnStart";
/// How the autocmds start that come from the agent. The tab and the host fire the others.
const OF_THE_AGENT: [&str; 5] = [
    "Turn",
    "Tool",
    "AutoCompacting",
    "CompactionDone",
    "SessionRewound",
];
const TURN_ENDS: [&str; 2] = ["TurnEnd", "TurnError"];
/// The field of an autocmd that says what session it is of.
const OF_SESSION: &str = "session_id";

const NOT_OPENED_AND_CLOSED: &str = "plugins heard two turns start or end in a row, with";
const NOT_AS_SPOKEN: &str = "plugins heard something else than the agent said";
const UNHEARD: &str = "plugins and the tab did not hear the same of the agent";
const NEVER_ASKED: &str = "what a plugin asked for waits for good";
const NEVER_RESTS: &str = "it never comes to rest";
const OTHER_TRANSCRIPT: &str = "the session keeps another transcript than its clients saw";
const OTHER_DRAFT: &str = "the host has another draft than the tab";
const OTHER_PLAN: &str = "the host has another plan file than the tab";
const NEVER_DRAINED: &str = "the tab never heard the queue drained";
const TURN_LEFT_OPEN: &str = "plugins never heard the last turn end";
const EMPTIED_ON_DISK: &str = "a session a rewind emptied is still on disk";
const LEFT_NOT_AS_IT_ENDED: &str =
    "a session that ended has a file exactly when it has a transcript";
const LOST_DRAFT: &str = "the draft changed";
const LOOKED_AT: &str = "a session only looked at changed its file";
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

fn message_ids(view: &SessionView) -> Vec<MessageId> {
    let transcript = view.root.transcript.iter();
    transcript.map(|told| told.id.clone()).collect()
}

/// Whether the prompts of the user wait in the order he typed them.
fn is_in_turn(queued: &[String]) -> bool {
    let own = queued
        .iter()
        .filter_map(|text| text.strip_prefix(OWN_PROMPT));
    let typed: Vec<u64> = own.filter_map(|nth| nth.parse().ok()).collect();
    typed.is_sorted()
}

/// `may_be_ahead` if the host may know more of the plan by now than the tab had heard as it
/// left: that there is one, that it is offered, and in place of one nobody saw the next. If he
/// `plans_anew` the next is there in place of any.
fn check_plan(
    meta: &SessionMeta,
    plan: Option<&PlanFile>,
    (may_be_ahead, plans_anew): (bool, bool),
) -> Checked {
    let kept = meta.plan_path.as_ref().map(|path| PlanFile {
        path: path.into(),
        shown: meta.plan_written,
    });
    let is_ahead = |kept: &PlanFile| {
        plan.is_none_or(|plan| {
            let is_same = plan.path == kept.path;
            !plan.shown || is_same && kept.shown || !is_same && plans_anew
        })
    };
    check!(
        kept.as_ref() == plan || may_be_ahead && kept.as_ref().is_some_and(is_ahead),
        "the session keeps the plan {kept:?}, not {plan:?}"
    );
    Ok(())
}

impl Tab {
    /// What must hold at any time, `script` being the model of its process.
    fn check(&mut self, overheard: &Overheard, script: &Script) -> Checked {
        self.desk.check()?;
        if !self.is_open() {
            return Ok(());
        }
        let told = self.desk.app.told();
        self.committed.extend(transcript_words(told));
        let said = overheard.said(self.desk.id);
        self.desk.said.extend(said.cloned());
        let words = chat_words(&mut self.desk.app);
        let foreign = words.iter().find(|word| !self.is_own(word, script));
        check!(foreign.is_none(), "{foreign:?} is of another session");
        Ok(())
    }

    fn hear_plugin(&mut self, (event, data): Fired) -> Checked {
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
        Ok(())
    }

    /// Either can be ahead of the other.
    fn check_heard(&mut self) -> Checked {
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

    /// What must hold once nothing is left to do, with `view` as a client that just came was
    /// told the session.
    fn check_settled(&mut self, view: &SessionView, script: &Script) -> Checked {
        self.desk.check_settled(view, &HashSet::new())?;
        let app = &self.desk.app;
        check!(
            self.desk.is_known_draft(&view.draft),
            "{OTHER_DRAFT}: {:?}, not {:?}",
            view.draft,
            app.draft().text
        );
        check!(view.plan_file == app.told().plan_file, "{OTHER_PLAN}");
        check!(self.desk.app.has_drained(), "{NEVER_DRAINED}");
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
        check!(self.goad != Goad::Sent, "{NEVER_ASKED}");
        let left = app.tracked();
        check!(left.is_empty(), "{STILL_TRACKED} {left:?}");
        self.check_gone(view, script)
    }

    /// What the transcript no longer has is gone from the chat too.
    fn check_gone(&mut self, view: &SessionView, script: &Script) -> Checked {
        let told = transcript_words(view);
        let shown = chat_words(&mut self.desk.app);
        let void = script.voided();
        // One dropped as it went out again keeps its bubble.
        let censored = self.desk.censor.dropped();
        for word in shown.iter().filter(|word| !told.contains(word)) {
            if self.desk.summaries.contains(word) {
                continue;
            }
            let was_there = self.committed.contains(word);
            check!(
                self.desk.compacted || censored.contains(word) || !was_there,
                "{word} still shows after a rewind: shown {shown:?}, told {told:?}"
            );
            check!(
                !void.contains(word) || was_there || self.desk.is_left(word),
                "{word} still shows after a retry: shown {shown:?}, told {told:?}"
            );
        }
        Ok(())
    }

    /// The session opens no task whose transcript no process ever got. A call that moved has
    /// its row to show, whether its process got to the end of the turn or not.
    pub(super) fn check_restored(&self, had: &AppSession) -> Checked {
        let transcripts = had.subagent_messages();
        let chats = transcripts.values().flat_map(|chat| chat.iter());
        let receipts = had.messages().iter().chain(chats);
        let receipts = receipts.flat_map(|message| &message.receipts);
        let owed = &had.meta.pending_background;
        let moved: HashSet<&str> = receipts.chain(owed).map(String::as_str).collect();
        let mut tasks = self.desk.app.task_states();
        let empty =
            tasks.find(|task| !transcripts.contains_key(&**task.id) && !moved.contains(&**task.id));
        check!(empty.is_none(), "{NOTHING_TO_SHOW}");
        Ok(())
    }

    /// How many of the prompts in `meta` only stand in the box: those that waited as the
    /// session opened, until somebody changed the box.
    fn held_in(&self, meta: &SessionMeta) -> usize {
        let is_there = meta.queued_messages.starts_with(&self.held);
        match is_there && self.desk.app.told().draft == self.boxed {
            true => self.held.len(),
            false => 0,
        }
    }
}

impl World {
    /// What must hold at any time.
    pub(super) fn check(&mut self) -> Checked {
        self.hear_plugins()?;
        let (overheard, script) = (&self.overheard, &self.process.script);
        let mut tabs = iter::once(&mut self.tab).chain(&mut self.others);
        tabs.try_for_each(|tab| tab.check(overheard, script))
    }

    pub(super) fn hear_plugins(&mut self) -> Checked {
        self.process.listen();
        for (event, data) in mem::take(&mut self.process.fired) {
            trace(format!("  plugins hear {event}"));
            if !OF_THE_AGENT.iter().any(|kind| event.starts_with(kind)) {
                continue;
            }
            let of = data[OF_SESSION].as_str().unwrap_or_default().to_owned();
            let mut tabs = self.tabs_mut().filter(|tab| tab.nth > 0);
            if let Some(tab) = tabs.find(|tab| tab.desk.id.to_string() == of) {
                tab.hear_plugin((event, data))?;
            }
        }
        self.tabs_mut().try_for_each(Tab::check_heard)
    }

    /// Lets everything end: the model answers, and all work is done.
    pub(super) async fn settle(&mut self) -> Checked {
        self.disk.unblock();
        hosts_go_on();
        self.process.censor.decide();
        for tab in self.tabs_mut() {
            tab.desk.app.close_all_overlays();
            tab.desk.is_held = false;
        }
        let mut rested = 0;
        let mut wound_up = false;
        for _ in 0..MAX_ROUNDS {
            let mut moved = self.catch_up(A_WHILE).await?;
            moved |= self.process.script.end(None) || end_work(0);
            rested = if moved { 0 } else { rested + 1 };
            if rested > 1 && self.tab.desk.resynced && !mem::replace(&mut wound_up, true) {
                self.tab.desk.check_let_go()?;
                // The run of the next prompt would fill a session a gap emptied.
                let view = self.tab.desk.phone.fold().await;
                self.disk.flush().await;
                self.check_emptied(&self.tab, &view)?;
                self.tab.type_prompt();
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
        let gone = self.others.iter().filter(|tab| !tab.is_open());
        for id in gone.map(|tab| tab.desk.id).collect::<Vec<_>>() {
            self.until_ended(id).await?;
        }
        let mut fresh = Vec::new();
        for tab in self.tabs().filter(|tab| tab.is_open()) {
            let session = SessionId(tab.desk.id.to_string());
            let host = &*self.process.host;
            fresh.push(Watch::attach(host, &session, tui_subscriber()).await);
        }
        // Each tab hears who came.
        self.catch_up(GAP + A_TICK).await?;
        self.disk.flush().await;
        let script = self.process.script.clone();
        let open = self.tabs_mut().filter(|tab| tab.is_open());
        for (tab, fresh) in open.zip(&mut fresh) {
            fresh.ready();
            tab.check_settled(&fresh.view, &script)?;
        }
        let open = self.tabs().filter(|tab| tab.is_open());
        for (tab, fresh) in open.zip(&fresh) {
            self.check_emptied(tab, &fresh.view)?;
            self.check_stored(tab)?;
            self.check_results_wait(tab)?;
            self.check_held(tab)?;
        }
        for tab in self.others.iter().filter(|tab| !tab.is_open()) {
            self.check_ended(tab, End::InTime)
                .map_err(|why| format!("in a session left: {why}"))?;
        }
        Ok(())
    }

    /// What the chat still waits for is with its mailbox. A result a wake took and never
    /// told would be owed for good. An agent that outlived its host takes none of them.
    fn check_results_wait(&self, tab: &Tab) -> Checked {
        let mailbox = SessionMailbox::open(tab.desk.id);
        let waiting = mailbox.map(|mailbox| mailbox.unsettled());
        let waiting = waiting.unwrap_or_default();
        let stored = self.disk.document(tab.desk.id);
        let mut owed = stored.iter().flat_map(|it| &it.meta.pending_background);
        let lost = owed.find(|call| !waiting.contains(call));
        check!(lost.is_none(), "{RESULT_LOST} {lost:?}");
        Ok(())
    }

    /// What must hold of the document the host stores once nothing moves and the disk has it.
    /// The tab shows that document.
    pub(super) fn check_stored(&self, tab: &Tab) -> Checked {
        let (id, app) = (tab.desk.id, &tab.desk.app);
        if self.is_deaf && is_working() && self.overheard.is_rewinding(id) {
            // Work that ignores its stop holds up the cut and the end of its task, and until
            // then the document stays as it was.
            return Ok(());
        }
        let told = app.told();
        self.check_deleted(told)?;
        // One that a cut took before its host heard of the delete keeps its tab.
        let is_forgotten = |id: &str| told.is_forgotten(&ToolCallId(id.to_owned()), None);
        let mut tasks = app.task_states();
        let back = tasks.find(|task| is_forgotten(task.id));
        check!(back.is_none(), "{DELETED_IS_LISTED}");
        tab.wanted().check_told(told)?;
        let Some(stored) = self.disk.document(id) else {
            check!(told.root.transcript.is_empty(), "{NOT_RECORDED}");
            return Ok(());
        };

        tab.wanted().check(&stored)?;
        let refused = self.process.censor.dropped();
        let held = self.check_queue(tab, &stored.meta, &refused)?;
        let draft = boxed(&stored.meta, held);
        check!(
            tab.desk.is_known_draft(&draft),
            "{OTHER_DRAFT}: {draft:?}, not {:?}",
            app.draft().text
        );
        check_kept(&stored, &tab.unsaid(), &refused, &tab.desk.said)?;
        if self.is_as_opened(tab) {
            // All the session has beyond that is what the open repaired.
            let (kept, seen) = (words_in(&stored), transcript_words(told));
            check!(kept == seen, "{OTHER_TRANSCRIPT}: {kept:?}, not {seen:?}");
            return Ok(());
        }
        let kept = stored.messages().iter();
        let is_same = kept.eq(told.root.transcript.iter().map(|told| &*told.message));
        let (ids, seen) = (ids_of(stored.messages()), message_ids(told));
        check!(is_same, "{OTHER_TRANSCRIPT}: {ids:?}, not {seen:?}");
        let spent = TokenUsage::from(app.spent());
        check!(
            spent == stored.token_usage,
            "{SHORT_TOTAL}: {spent:?}, not {:?}",
            stored.token_usage
        );
        self.overheard.check(&stored)?;
        check_alone(&stored)?;
        check_plan(&stored.meta, app.told().plan_file.as_ref(), (false, false))
    }

    /// The queue is the one the clients see, behind what only stands in the box. Returns how
    /// much that is. One a plugin dropped never runs, so the file lets go of it at once, and
    /// the queue as its run ends.
    fn check_queue(
        &self,
        tab: &Tab,
        meta: &SessionMeta,
        refused: &HashSet<String>,
    ) -> Result<usize, String> {
        let told = tab.desk.app.told();
        let running = open_run(told).map_or(&[][..], |open| open.cause.items());
        let queue = told.queue.iter().filter_map(|item| match &item.work {
            QueuedWork::Prompt { input, .. } => Some((&item.id, &input.text)),
            _ => None,
        });
        let queue = queue.filter(|(id, text)| !(running.contains(id) && refused.contains(*text)));
        let queue = queue.map(|(_, text)| text).filter(|text| !text.is_empty());
        let queue: Vec<_> = queue.collect();
        let held = tab.held_in(meta);
        let queued: Vec<_> = meta.queued_messages[held..].iter().collect();
        check!(queued == queue, "{OTHER_QUEUE}: {queued:?}, not {queue:?}");
        Ok(held)
    }

    fn check_deleted(&self, view: &SessionView) -> Checked {
        let tasks = view.tasks();
        let mut tasks = tasks.iter();
        let back = tasks.find(|task| self.overheard.is_deleted(&task.call.0));
        check!(back.is_none(), "{DELETED_IS_LISTED}: {back:?}");
        Ok(())
    }

    /// The file and its archive have all the session ever was.
    fn check_held(&self, tab: &Tab) -> Checked {
        let id = tab.desk.id;
        match self.overheard.is_empty(id) {
            true => Ok(()),
            false => self.disk.held(id).check(&self.overheard.held(id)),
        }
    }

    /// A session a rewind emptied leaves disk, whoever asked for it.
    fn check_emptied(&self, tab: &Tab, view: &SessionView) -> Checked {
        let is_emptied = tab.desk.rewound && view.root.transcript.is_empty();
        check!(
            !is_emptied || self.disk.document(tab.desk.id).is_none(),
            "{EMPTIED_ON_DISK}"
        );
        Ok(())
    }

    fn is_as_opened(&self, tab: &Tab) -> bool {
        let id = tab.desk.id;
        let is_same = tab.opened.is_some() && tab.opened == self.disk.file(id);
        is_same && !self.disk.writer.owes(id)
    }

    /// What must hold of a session that ended. Nobody writes one whose process is gone but
    /// the process that opens it next.
    pub(super) fn check_ended(&self, tab: &Tab, end: End) -> Checked {
        let id = tab.desk.id;
        if let Some(sealed) = &tab.sealed {
            check!(*sealed == self.disk.file(id), "{WROTE_LATE}");
            return Ok(());
        }
        let is_as_opened = self.is_as_opened(tab);
        let is_changed = self.overheard.is_changed(id);
        if !tab.is_touched && !is_changed && tab.opened.is_some() {
            check!(is_as_opened, "{LOOKED_AT}");
            return Ok(());
        }
        let stored = self.disk.document(id);
        check!(
            stored.is_none() == self.overheard.is_empty(id) || end == End::Hung,
            "{LEFT_NOT_AS_IT_ENDED}"
        );
        let Some(stored) = stored else {
            return Ok(());
        };
        check_alone(&stored)?;
        if end == End::Hung {
            return self.check_hung(tab, &stored);
        }
        self.check_wanted(tab, &stored)?;
        if is_as_opened && !is_changed {
            // Nothing that was done to it came to anything.
            return Ok(());
        }
        if tab.is_heard {
            let told = message_ids(&tab.desk.phone.view);
            let told: Vec<_> = told.into_iter().map(|id| id.0).collect();
            let ids = ids_of(stored.messages());
            check!(ids == told, "{OTHER_TRANSCRIPT}: {ids:?}, not {told:?}");
        }
        let plan = tab.desk.app.told().plan_file.as_ref();
        check_plan(&stored.meta, plan, (tab.has_planned, tab.plans_anew))?;
        let untold = self.process.script.billed(id);
        self.overheard.check_ended(&stored, untold)?;
        self.check_held(tab)
    }

    /// The host got to all the user did, and told him of no other end of a prompt.
    fn check_wanted(&self, tab: &Tab, stored: &AppSession) -> Checked {
        let meta = &stored.meta;
        let censored = self.process.censor.dropped();
        let said: HashSet<_> = self.overheard.said(stored.id).cloned().collect();
        check_kept(stored, &tab.unsaid(), &censored, &said)?;
        let held = tab.held_in(meta);
        let queued = &meta.queued_messages[held..];
        let taken_back = |text: &String| {
            let mut prompts = tab.desk.prompts.iter();
            prompts.any(|it| it.text == *text && it.is_taken_back()) || censored.contains(text)
        };
        let back = queued.iter().find(|text| taken_back(text));
        check!(back.is_none(), "{back:?} waits, and the user took it back");
        check!(
            tab.desk.is_reordered || is_in_turn(queued),
            "{OUT_OF_TURN}: {queued:?}"
        );
        tab.wanted().check(stored)?;
        let draft = boxed(meta, held);
        check!(
            tab.desk.is_known_draft(&draft),
            "{LOST_DRAFT}: {:?} is {draft:?}",
            tab.desk.app.draft().text
        );
        Ok(())
    }

    /// What a host that hangs had heard by the last rest is there. What came since it may have
    /// or not, and nothing tells the user.
    fn check_hung(&self, tab: &Tab, stored: &AppSession) -> Checked {
        let censored = self.process.censor.dropped();
        let said: HashSet<_> = self.overheard.said(stored.id).cloned().collect();
        let prompts = tab.desk.prompts.iter();
        let prompts = prompts.filter(|prompt| prompt.has_rested && prompt.is_sent());
        let prompts: Vec<_> = prompts.map(|prompt| prompt.text.clone()).collect();
        check_kept(stored, &prompts, &censored, &said)?;
        Wanted::check_any(&tab.wanted, stored)?;
        let draft = boxed(&stored.meta, tab.held_in(&stored.meta));
        check!(
            tab.drafts.contains(&draft) || tab.desk.is_known_draft(&draft),
            "{LOST_DRAFT}: {:?} is {draft:?}",
            tab.drafts
        );
        if self.is_as_opened(tab) && !self.overheard.is_changed(stored.id) {
            // What only the open repaired is no reason to write.
            return Ok(());
        }
        self.overheard.check_hung(stored, tab.rested)
    }
}
