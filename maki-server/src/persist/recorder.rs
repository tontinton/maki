//! What a host writes of a session it serves, for every frontend.
//!
//! The driver tells the [`Recorder`] each event as it comes and has it take a
//! checkpoint after each step. The transcript is the one the agent publishes,
//! and the rest is what the events and the host's fold say. A checkpoint hands
//! the writer a snapshot only when something changed, and no more often than
//! [`Keep::gap`], so a burst of events costs one write.
//!
//! The recorder copies no message. The agent does: its history copies the
//! transcript on each push, since whoever reads the published one still holds
//! it. A snapshot the writer still holds makes the next change copy the maps
//! around the transcript and the outputs, at most once per write.

#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashSet;
use std::iter;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use maki_agent::permissions::PermissionManager;
use maki_agent::session::{StoredSession, tool_use_ids};
use maki_agent::{
    AgentEvent, RunTotals, SessionMailbox, SessionSpend, SharedMessages, SubagentInfo,
    owe_cut_answers,
};
use maki_protocol::{
    CommittedMessage, DraftWriters, Mode, QueueItem, QueueItemId, QueuedWork, SessionConfig,
    SessionEvent, SessionId, SessionView, Subagent, ToolCallId, ToolStatus,
};
use maki_providers::{Message, Model, Role, TokenUsage, add_cost, model_cost};
use maki_storage::sessions::{
    HistorySnapshot, SessionClaim, SessionError, SessionMeta, StoredMode, StoredSubagent,
    StoredThinking, StoredWriters,
};
use tokio::time::Instant;

use super::{
    StorageWriter, lock, measured, remove_calls, rules_to_stored, session_has_content,
    spared_tasks, unnamed_tasks, writer_gone,
};

/// The shortest gap between two writes. A crash loses no more than this, or for
/// a headless session the rest a slow disk gets if that is longer, see
/// [`StorageWriter::offer`].
pub const GAP: Duration = Duration::from_secs(1);
/// The same for what the agent does in a tab, about a frame.
const TAB_CONTENT_GAP: Duration = Duration::from_millis(16);
const MS_PER_SECOND: u64 = 1000;

/// What a session keeps, by whose it is. A title and a folder a client set are
/// stored for both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// A tab. It is written from its first message on, with its queue, its
    /// draft, its plan file, its rules and its yolo, and as fast as the disk
    /// can.
    Tab,
    /// Any other session. It is written once a model answered, and what it does
    /// not load (the queue, the draft, the plan file, the rules, yolo) stays as
    /// it was, or the host would wipe it. Its settings are those its runs ran
    /// under.
    Headless,
}

impl Keep {
    fn gap(self, is_meta: bool) -> Duration {
        match self {
            Self::Tab if !is_meta => TAB_CONTENT_GAP,
            Self::Tab | Self::Headless => GAP,
        }
    }
}

/// What a [`Recorder`] starts from.
pub struct Recording {
    pub keep: Keep,
    pub claim: SessionClaim,
    /// `None` for a session nothing was ever stored for.
    pub stored: Option<Arc<StoredSession>>,
    /// Whether the file holds `stored` as it is. One forked in memory has no file,
    /// and one taken back can be ahead of its own, see [`Taken::is_on_disk`].
    pub is_on_disk: bool,
    pub cwd: PathBuf,
    /// What the session runs on, and a new one is stored under.
    pub model: Model,
    /// The agent's own, which runs ahead of its events.
    pub transcript: SharedMessages,
    pub mailbox: SessionMailbox,
    pub permissions: Arc<PermissionManager>,
    pub spend: SessionSpend,
    /// Weak, so an owner that shuts its writer down never waits on a driver
    /// that is stuck.
    pub writer: Weak<StorageWriter>,
}

/// A prompt that did not run yet, by the id its message will have.
pub type Waiting = (QueueItemId, String);

/// What the frontend of a session that ends still knows better than its host.
#[derive(Default)]
pub struct Leaving {
    /// Prompts the frontend would send again, oldest first. A rewind can take
    /// one with the run that had it, and nobody else knows of it then.
    pub waiting: Vec<Waiting>,
    /// The calls of tasks deleted while they still stopped.
    pub forgotten: Vec<String>,
}

/// What the user of a tab asked its model for. The model may not do it yet, so
/// the config of a run can say another level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Asked {
    pub thinking: StoredThinking,
    /// Somebody picked `thinking`, so no config moves it any more.
    pub thinking_explicit: bool,
    pub fast: bool,
}

/// A session handed back, for whoever opens it next.
pub struct Taken {
    pub session: Arc<StoredSession>,
    pub claim: SessionClaim,
    /// `false` as long as its last write failed or may still be on its way.
    pub is_on_disk: bool,
}

/// The one writer of an open session. Every clone is the same recorder, so
/// whoever takes the session back with [`Self::take`] seals it for the driver
/// too: a sealed recorder does nothing, however late it is asked. The default
/// is one sealed from the start, for a session its frontend writes.
#[derive(Clone, Default)]
pub struct Recorder(Arc<Mutex<State>>);

#[derive(Default)]
enum State {
    Open(Box<Record>),
    /// The session ended and is written no more. The claim is held for as long
    /// as somebody has a clone of the recorder and may still take it.
    Closed(Ended),
    #[default]
    Sealed,
}

struct Ended {
    session: Arc<StoredSession>,
    claim: SessionClaim,
    writer: Weak<StorageWriter>,
    /// The writer got all of it.
    is_sent: bool,
}

impl Ended {
    fn is_on_disk(&self) -> bool {
        let writer = self.writer.upgrade();
        self.is_sent && writer.is_some_and(|writer| !writer.owes(self.session.id))
    }
}

impl From<Record> for Ended {
    fn from(record: Record) -> Self {
        Self {
            is_sent: record.sent.has(&record.session),
            session: record.session,
            claim: record.claim,
            writer: record.writer,
        }
    }
}

impl State {
    /// Ends an open record with what is left to write.
    fn close(&mut self) {
        *self = match mem::take(self) {
            Self::Open(mut record) => {
                record.bill_unheard();
                record.catch_up();
                record.write(false);
                Self::Closed(Ended::from(*record))
            }
            ended => ended,
        };
    }
}

struct Record {
    keep: Keep,
    claim: SessionClaim,
    session: Arc<StoredSession>,
    transcript: SharedMessages,
    mailbox: SessionMailbox,
    permissions: Arc<PermissionManager>,
    spend: SessionSpend,
    /// What the session had spent before this process opened it.
    opened_usage: TokenUsage,
    /// What it was heard to spend since. The ledger is ahead of the events, and
    /// a file that took its total from there would name a spend no model has.
    heard: RunTotals,
    writer: Weak<StorageWriter>,
    /// What the transcript last measured.
    context_size: u32,
    /// Somebody picked the session's thinking level, so it does not follow the
    /// config any more.
    is_thinking_picked: bool,
    /// Goes over what the config says, once a frontend told it.
    asked: Option<Asked>,
    /// The run that started last, until the transcript hears of it: one that
    /// never got going leaves the session on what the last one ran under.
    starting: Option<Started>,
    /// What a run that got going since the last checkpoint runs on.
    ran: Option<Started>,
    /// A headless session no model answered yet, which gets no file.
    unborn: bool,
    /// The calls and subagents a rewind cut. What still runs of them says
    /// things that no longer belong to the session.
    cut: HashSet<String>,
    /// What ran as the agent last replaced its transcript, until that is adopted.
    /// It waits for a rewind on its way, and work that ends meanwhile was still
    /// at it when a compaction took its call.
    outlived: Vec<String>,
    /// The host's queue at the last checkpoint.
    queued: Vec<Waiting>,
    /// The items a run took off the queue, until the transcript has them.
    handed: Vec<Waiting>,
    /// Those of a run that is over, until its transcript is adopted. A rewind on
    /// its way holds that back.
    left: Vec<Waiting>,
    /// The host has queued something, so the queue as loaded is over.
    has_queued: bool,
    /// The next write waits for nothing: a run ended, or turns are about to go
    /// or just went.
    is_urgent: bool,
    sent: Sent,
    /// When a change held back by a gap may go.
    due: Option<Instant>,
}

/// What runs beside the transcript, for a prune to spare: each subagent at work
/// with the calls it made, and each root call that is open or moved. The outputs
/// of a running subagent are stored before the transcript that names them.
fn running(told: &SessionView, cut: &HashSet<String>) -> Vec<String> {
    let calls = told.root.calls.values().map(|state| &state.call);
    let at_work = calls.filter(|call| {
        call.backgrounded || matches!(call.status, ToolStatus::Pending | ToolStatus::Running)
    });
    let at_work = at_work.map(|call| &call.id.0);
    let mut running: Vec<String> = at_work.filter(|id| !cut.contains(*id)).cloned().collect();
    for (child, subagent) in &told.subagents {
        let opened_by = iter::once(&subagent.origin.parent_tool_call);
        let owners = opened_by.chain(&subagent.parent_call).map(|call| &call.0);
        if subagent.ended.is_some() || owners.clone().any(|id| cut.contains(id)) {
            continue;
        }
        running.extend(owners.cloned());
        running.extend(calls_of(told, child));
    }
    running
}

/// The calls the subagent `child` made, as far as its thread names them.
fn calls_of(told: &SessionView, child: &SessionId) -> impl Iterator<Item = String> {
    told.children.get(child).into_iter().flat_map(|thread| {
        let said = thread.transcript.iter();
        let calls = thread.calls.keys().map(|call| call.0.clone());
        calls.chain(said.flat_map(|committed| tool_use_ids(&committed.message)))
    })
}

/// What was spent on each model that has no price yet.
pub type Unpriced = Vec<(String, TokenUsage)>;

struct Started {
    config: SessionConfig,
    /// It is no compaction, which keeps the settings of the prompt before it.
    is_turn: bool,
    /// Somebody picked the thinking level in `config`.
    is_thinking_picked: bool,
}

/// How far along the session was when the writer last got it. The default is a
/// file that has nothing of it.
#[derive(Default)]
struct Sent {
    revision: Option<u64>,
    content_revision: Option<u64>,
    /// `None` before the first write.
    at: Option<Instant>,
}

#[cfg(test)]
thread_local! {
    /// For a test that takes a session back from under its host.
    static LAST_OPENED: RefCell<Weak<Mutex<State>>> = const { RefCell::new(Weak::new()) };
}

impl Recorder {
    #[cfg(test)]
    pub(crate) fn last_opened() -> Option<Self> {
        LAST_OPENED.with_borrow(Weak::upgrade).map(Self)
    }

    /// Takes over the session under `claim`. What the restore repaired is taken
    /// in memory only: a session nothing happens in keeps its file as it is,
    /// and the first change writes the repair with it. One the file does not
    /// have goes out at once.
    ///
    /// The mailbox gets the receipts the last process left unanswered, unless it
    /// has them. From here on it says what is owed, so one it never heard of
    /// would be gone from the file.
    ///
    /// Also returns what the catalog has yet to price of the spend so far, for
    /// [`Self::price`].
    pub fn open(recording: Recording) -> (Self, Unpriced) {
        let Recording {
            keep,
            claim,
            stored,
            is_on_disk,
            cwd,
            model,
            transcript,
            mailbox,
            permissions,
            spend,
            writer,
        } = recording;
        let restored = transcript.load_full();
        let unborn = keep == Keep::Headless && !is_on_disk && !is_answered(&restored.messages);
        let mut session = stored.unwrap_or_else(|| {
            let mut session = StoredSession::new(&model.spec(), &cwd.to_string_lossy());
            session.id = claim.id();
            Arc::new(session)
        });
        let mut unpriced = Unpriced::new();
        if session.token_usage != TokenUsage::default() {
            unpriced = settle_spend(Arc::make_mut(&mut session), &model);
        }
        StoredSession::adopt_opened(&mut session, &restored);
        mailbox.restore_lost(&session.meta.pending_background, &restored.messages);
        let recorder = Self(Arc::new(Mutex::new(State::Open(Box::new(Record {
            keep,
            claim,
            transcript,
            mailbox,
            permissions,
            spend,
            opened_usage: session.token_usage,
            heard: RunTotals::default(),
            writer,
            context_size: session.meta.context_size,
            is_thinking_picked: session.meta.thinking_explicit,
            asked: None,
            starting: None,
            ran: None,
            unborn,
            cut: HashSet::new(),
            outlived: Vec::new(),
            queued: Vec::new(),
            handed: Vec::new(),
            left: Vec::new(),
            has_queued: false,
            is_urgent: false,
            sent: match is_on_disk {
                true => Sent::of(&session, None),
                false => Sent::default(),
            },
            due: None,
            session,
        })))));
        #[cfg(test)]
        LAST_OPENED.set(Arc::downgrade(&recorder.0));
        (recorder, unpriced)
    }

    /// What a tab's fold has to start from, since the recorder stores its draft
    /// and its plan file as the fold has them.
    pub fn told_at_open(&self) -> Vec<SessionEvent> {
        self.with(|record| match record.keep {
            Keep::Tab => told_of(&record.session.meta),
            Keep::Headless => Vec::new(),
        })
        .unwrap_or_default()
    }

    /// The fold is up. What opening alone changed, like a model that is gone or a
    /// level it cannot do, is no reason to write, so a session somebody only
    /// looks at keeps its file as it is. The first real change takes it along. A
    /// session the file does not have is written whatever happens.
    pub fn opened(&self, told: &SessionView) {
        self.with(|record| {
            record.adopt(told, false);
            match record.sent.revision {
                Some(_) => record.sent = Sent::of(&record.session, None),
                None => record.write(true),
            }
        });
    }

    /// Adds what the catalog priced, by model, to the rows that had no price.
    /// The session's turns may have added theirs meanwhile. Like the rest of the
    /// restore it goes out with the first change.
    pub fn price(&self, priced: &[(String, f64)]) {
        self.with(|record| {
            let was_sent = record.sent.has(&record.session);
            let rows = record.edit().usage_by_spec_mut();
            for (spec, cost) in priced {
                add_cost(&mut rows.entry(spec.clone()).or_default().cost, Some(*cost));
            }
            if was_sent && record.sent.at.is_none() {
                record.sent = Sent::of(&record.session, None);
            }
        });
    }

    /// The session as it stands, ahead of the disk. Whoever holds on to it
    /// costs the next change a copy, as a queued write does. `None` once sealed.
    pub fn session(&self) -> Option<Arc<StoredSession>> {
        match &*lock(&self.0) {
            State::Open(record) => Some(Arc::clone(&record.session)),
            State::Closed(ended) => Some(Arc::clone(&ended.session)),
            State::Sealed => None,
        }
    }

    /// What the transcript measured last, which [`Self::session`] says from the
    /// next checkpoint on. `None` once sealed.
    pub fn context_size(&self) -> Option<u32> {
        match &*lock(&self.0) {
            State::Open(record) => Some(record.context_size),
            State::Closed(ended) => Some(ended.session.meta.context_size),
            State::Sealed => None,
        }
    }

    /// The title a client gave the session, which no prompt changes any more.
    pub fn set_title(&self, title: String) {
        self.with(|record| {
            if record.session.title != title {
                record.edit().set_title(title);
            }
        });
    }

    pub fn set_cwd(&self, cwd: String) {
        self.with(|record| {
            if record.session.cwd != cwd {
                record.edit().set_cwd(cwd);
            }
        });
    }

    /// Drops the task `call` opened, and says whether the session had it. The
    /// fold remembers it from here on, see [`Self::record`].
    pub fn forget(&self, call: &str) -> bool {
        self.with(|record| record.forget(call)).unwrap_or_default()
    }

    /// Takes in one event of the agent, ahead of the fold hearing of it, so
    /// whoever sees a call end finds its output here. `told` is the fold so
    /// far. What a forgotten task still says is not stored. `waiting` names what was
    /// handed to a run that has yet to start, which the end of another leaves alone.
    pub fn record(
        &self,
        event: &AgentEvent,
        subagent: Option<&SubagentInfo>,
        told: &SessionView,
        waiting: &[QueueItemId],
    ) {
        self.with(|record| {
            record.record(event, subagent, told);
            if subagent.is_none()
                && matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. })
            {
                let over = |(id, _): &mut Waiting| !waiting.contains(id);
                record.left.extend(record.handed.extract_if(.., over));
            }
        });
    }

    /// The host announced a subagent, or something new of one.
    pub fn keep_subagent(&self, subagent: &Subagent, told: &SessionView) {
        self.with(|record| record.keep_subagent(subagent, told));
    }

    /// Whether somebody picked the thinking level, which the next run stores
    /// with it.
    pub fn pick_thinking(&self, is_picked: bool) {
        self.with(|record| record.is_thinking_picked = is_picked);
    }

    /// The next checkpoint stores what the user asked for, whatever his model runs.
    pub fn ask_for(&self, asked: Asked) {
        self.with(|record| record.asked = Some(asked));
    }

    /// A run took `items` off the queue. They count as queued until the
    /// transcript has them, so each prompt is in one of the two at any time.
    pub fn hand_over(&self, items: impl IntoIterator<Item = QueueItem>) {
        self.with(|record| {
            if record.keep == Keep::Tab {
                record.handed.extend(items.into_iter().filter_map(waiting));
            }
        });
    }

    /// Hands the writer what changed since the last time, or notes when it
    /// may. `cutting` while a rewind is on its way: the transcript can show the
    /// cut before [`Self::record`] heard of it, and would pass for a compaction.
    pub fn checkpoint(&self, told: &SessionView, cutting: bool) {
        self.with(|record| {
            record.adopt(told, cutting);
            // What a run left while a rewind is on its way is adopted after it.
            let paced = cutting || !mem::take(&mut record.is_urgent);
            record.write(paced);
        });
    }

    /// When [`Self::checkpoint`] is due although nothing happens.
    pub fn deadline(&self) -> Option<Instant> {
        self.with(|record| record.due).flatten()
    }

    /// Hands the writer all the session is by now, for a process about to quit.
    /// It asks no driver, which may hang.
    pub fn save_now(&self) {
        self.with(|record| {
            record.catch_up();
            record.write(false);
        });
    }

    /// A rewind emptied the session and every client heard of it, so its file
    /// goes, whoever wrote it. The next answer writes it again.
    pub fn delete_emptied(&self) {
        self.with(|record| {
            if !session_has_content(&record.session)
                && let Some(writer) = record.writer.upgrade()
            {
                writer.delete(record.session.id, Some(record.claim.clone()), |_| {});
                record.sent = Sent::default();
            }
        });
    }

    /// [`Self::close`] by a driver, once nothing is said any more. `cut` when
    /// the last run never got to say how it ended.
    pub fn finish(&self, told: &SessionView, cut: bool, leaving: Leaving) {
        let mut state = lock(&self.0);
        if let State::Open(record) = &mut *state {
            record.unborn &= !cut;
            record.bill_unheard();
            record.adopt(told, false);
            record.left = leaving.waiting;
            for call in &leaving.forgotten {
                record.forget(call);
            }
        }
        state.close();
    }

    /// The session ended. What the last checkpoint held back goes out without
    /// waiting for a gap, and nothing after it. Whoever still has a clone can
    /// take the session.
    pub fn close(&self) {
        lock(&self.0).close();
    }

    /// Seals the recorder and hands the session and its claim back, once. One
    /// that is still open is closed first.
    pub fn take(&self) -> Option<Taken> {
        let ended = self.seal(State::close)?;
        Some(Taken {
            is_on_disk: ended.is_on_disk(),
            session: ended.session,
            claim: ended.claim,
        })
    }

    /// Seals the recorder and deletes the session. Nothing brings it back, as
    /// long as its agent may go on.
    pub fn delete(&self, done: impl FnOnce(Result<(), SessionError>) + Send + 'static) {
        let ended = self.seal(|_| {});
        let writer = ended.as_ref().and_then(|ended| ended.writer.upgrade());
        match ended.zip(writer) {
            Some((ended, writer)) => writer.delete(ended.session.id, Some(ended.claim), done),
            None => done(Err(writer_gone())),
        }
    }

    /// Takes the session out of reach of every clone, after `last`.
    fn seal(&self, last: impl FnOnce(&mut State)) -> Option<Ended> {
        let mut state = lock(&self.0);
        last(&mut state);
        match mem::take(&mut *state) {
            State::Open(record) => Some(Ended::from(*record)),
            State::Closed(ended) => Some(ended),
            State::Sealed => None,
        }
    }

    fn with<T>(&self, act: impl FnOnce(&mut Record) -> T) -> Option<T> {
        match &mut *lock(&self.0) {
            State::Open(record) => Some(act(record)),
            State::Closed(_) | State::Sealed => None,
        }
    }
}

impl Sent {
    fn of(session: &StoredSession, at: Option<Instant>) -> Self {
        Self {
            revision: Some(session.revision()),
            content_revision: Some(session.content_revision()),
            at,
        }
    }

    fn has(&self, session: &StoredSession) -> bool {
        self.revision == Some(session.revision())
    }
}

impl Record {
    fn record(&mut self, event: &AgentEvent, subagent: Option<&SubagentInfo>, told: &SessionView) {
        // What a subagent spends counts, whatever became of its call.
        if let AgentEvent::TurnComplete(turn) = event {
            let billed = turn
                .usage
                .billed_with_subsidised_list_cost(turn.cost, turn.subsidised_list_cost);
            self.heard += RunTotals {
                usage: turn.usage,
                cost: turn.cost,
                list_cost: None,
            };
            self.edit()
                .add_model_usage(&turn.model, &turn.provider, billed);
        }
        let from_gone = subagent.is_some_and(|info| {
            self.is_cut(&info.parent_tool_use_id, info.parent_call.as_deref())
                || is_forgotten(told, &info.parent_tool_use_id)
        });
        match event {
            AgentEvent::ToolDone(done) if !from_gone && !self.cut.contains(&done.id) => {
                self.edit()
                    .insert_tool_output(done.id.clone(), Arc::clone(&done.output));
            }
            AgentEvent::SubagentHistory {
                tool_use_id,
                messages,
            } if !self.cut.contains(tool_use_id) && !is_forgotten(told, tool_use_id) => {
                self.edit().set_subagent_messages(
                    tool_use_id.clone(),
                    messages.clone(),
                    tool_use_ids,
                );
            }
            _ => {}
        }
        if subagent.is_none() {
            self.record_root(event, told);
        }
    }

    fn record_root(&mut self, event: &AgentEvent, told: &SessionView) {
        if let Some(size) = measured(event) {
            self.context_size = size;
        }
        match event {
            AgentEvent::RunStarted { origin } => {
                self.starting = told.config.clone().map(|config| Started {
                    config,
                    is_turn: origin.is_turn(),
                    is_thinking_picked: self.is_thinking_picked,
                });
            }
            AgentEvent::HistoryAppended { message } => {
                self.got_going();
                if let Some(settled) = message.settles() {
                    self.mailbox.landed(&settled.task);
                }
            }
            AgentEvent::HistoryReplaced { .. } => {
                self.got_going();
                self.outlived.extend(running(told, &self.cut));
            }
            // The turns a summary will drop are on disk before it lands.
            AgentEvent::CompactionStarted => self.is_urgent = true,
            AgentEvent::HistoryCut { keep_through, .. } => {
                self.cut_through(keep_through.as_deref(), told);
                self.is_urgent = true;
            }
            // A run that failed before any model answered gives no birth.
            AgentEvent::Done { .. } => {
                self.unborn &= self.transcript.load().messages.is_empty();
                self.is_urgent = true;
            }
            AgentEvent::Error { .. } => {
                self.is_urgent = true;
            }
            _ => {}
        }
    }

    /// The ledger is final, and has what no event told of, like a turn that was
    /// cut once nobody listened any more. It says not which model that was, so
    /// the session's gets it.
    fn bill_unheard(&mut self) {
        let unheard = self.spend.totals().since(&self.heard);
        if unheard.usage != TokenUsage::default() {
            let model = self.session.model.clone();
            let billed = unheard.usage.billed(unheard.cost);
            self.edit().add_model_usage(&model, "", billed);
            self.heard += unheard;
        }
    }

    fn got_going(&mut self) {
        if let Some(started) = self.starting.take() {
            self.ran = Some(started);
        }
    }

    /// Cuts the session as the agent cut its transcript, with all that hung off
    /// the calls that went. Those of the run the cut ended may only be in
    /// `told`, since no transcript is adopted while a cut is on its way.
    fn cut_through(&mut self, through: Option<&str>, told: &SessionView) {
        self.offer_before_cut();
        self.left.clear();
        let committed = |committed: &CommittedMessage, id: &str| committed.id.0 == id;
        let kept = kept_through(&told.root.transcript, through, committed);
        let (kept, gone) = told.root.transcript.split_at(kept);
        let calls = |committed: &CommittedMessage| tool_use_ids(&committed.message);
        let kept_calls = kept.iter().flat_map(calls);
        self.cut.extend(gone.iter().flat_map(calls));
        if through.is_none() {
            // No summary is left that knew of a call it does not name. One an
            // earlier process moved is only known by its receipt or its answer.
            let answered = gone.iter().filter_map(|gone| gone.message.answered());
            let owed = self.session.meta.pending_background.iter().cloned();
            self.cut
                .extend(told.root.calls.keys().map(|call| call.0.clone()));
            self.cut
                .extend(answered.map(|settled| settled.task.clone()));
            self.cut.extend(owed);
            self.outlived.clear();
        }
        self.cut_what_ran_under(told);

        let named = |message: &Message, id: &str| message.message_id.as_deref() == Some(id);
        let messages = Arc::clone(self.session.shared_messages());
        let kept = kept_through(&messages, through, named);
        let (kept, cut) = messages.split_at(kept);
        // The transcript stored here can be behind the one the cut leaves.
        self.outlived.retain(|id| !self.cut.contains(id));
        let mut roots = running(told, &self.cut);
        roots.extend(self.outlived.iter().cloned());
        roots.extend(kept_calls);
        roots.extend(unnamed_tasks(&self.session, &self.cut));
        let session = Arc::make_mut(&mut self.session);
        // Another cut may be on its way, and until then nothing asks the mailbox.
        owe_cut_answers(&mut session.meta, kept, cut);
        session.truncate_messages(kept.len());
        remove_calls(session, &self.cut, roots);
        self.unborn |= self.keep == Keep::Headless && !session_has_content(&self.session);
    }

    /// A subagent of a cut call goes too, and so does what its own calls opened.
    fn cut_what_ran_under(&mut self, told: &SessionView) {
        let mut before = 0;
        while self.cut.len() > before {
            before = self.cut.len();
            for (child, subagent) in &told.subagents {
                let id = &subagent.origin.parent_tool_call.0;
                let under = subagent.parent_call.as_ref().map(|call| call.0.as_str());
                if self.is_cut(id, under) {
                    self.cut.insert(id.clone());
                    self.cut.extend(calls_of(told, child));
                }
            }
        }
    }

    fn is_cut(&self, id: &str, under: Option<&str>) -> bool {
        self.cut.contains(id) || under.is_some_and(|call| self.cut.contains(call))
    }

    fn keep_subagent(&mut self, subagent: &Subagent, told: &SessionView) {
        let id = &subagent.origin.parent_tool_call.0;
        let under = subagent.parent_call.as_ref().map(|call| call.0.as_str());
        if self.is_cut(id, under) {
            return;
        }
        let options = subagent.options.as_ref();
        let mut subagents = self.session.subagents().to_vec();
        let kept = subagents.iter_mut().find(|kept| kept.tool_use_id == *id);
        let known = kept.as_ref().and_then(|kept| kept.plugin.clone());
        let plugin = subagent.plugin.as_deref();
        let plugin = plugin.filter(|_| is_off_the_turn(subagent, told));
        let stored = StoredSubagent {
            tool_use_id: id.clone(),
            name: subagent.name.clone(),
            model: subagent.model.clone(),
            thinking: options
                .and_then(|options| StoredThinking::parse_setting(&options.thinking).ok()),
            fast: options.is_some_and(|options| options.fast),
            plugin: plugin.map(Arc::from).or(known),
            parent_call: subagent.parent_call.as_ref().map(|call| call.0.clone()),
            cost: told
                .children
                .get(&subagent.origin.child)
                .and_then(|thread| thread.totals.cost),
            started_at: Some(subagent.started_at / MS_PER_SECOND),
            ended_at: subagent
                .ended
                .as_ref()
                .and_then(|end| end.ended_at)
                .map(|at| at / MS_PER_SECOND),
        };
        match kept {
            Some(kept) => *kept = stored,
            None => subagents.push(stored),
        }
        self.edit().set_subagents(subagents);
    }

    /// Its transcript, its calls' outputs and its entry go. The call that opened
    /// it stays in the chat.
    fn forget(&mut self, call: &str) -> bool {
        let mut subagents = self.session.subagents().iter();
        let is_known = subagents.any(|kept| kept.tool_use_id == call)
            || self.session.subagent_messages().contains_key(call);
        if is_known {
            self.edit().remove_subagent(call, tool_use_ids);
        }
        is_known
    }

    /// Takes in the transcript and what the host knows beside it.
    fn adopt(&mut self, told: &SessionView, cutting: bool) {
        let snapshot = (!cutting).then(|| self.transcript.load_full());
        let snapshot: Option<&HistorySnapshot<Message>> = snapshot.as_deref();
        if self.keep == Keep::Tab {
            self.queued = told.queue.iter().cloned().filter_map(waiting).collect();
            if !cutting {
                self.left.clear();
            }
        }
        let mut meta = self.meta_with(snapshot);
        let ran = match self.keep {
            Keep::Tab => {
                self.settle_tab(&mut meta, told);
                told.config.clone().map(|config| Started {
                    config,
                    is_turn: true,
                    is_thinking_picked: self.is_thinking_picked,
                })
            }
            Keep::Headless => self.ran.take(),
        };
        if let Some(ran) = ran {
            let config = &ran.config;
            meta.context_window = config.context_window;
            if ran.is_turn {
                settle_config(&mut meta, config);
                meta.thinking_explicit = ran.is_thinking_picked;
            }
            if self.session.model != config.model {
                self.edit().set_model(config.model.clone());
            }
        }
        if let Some(asked) = self.asked {
            meta.thinking = Some(asked.thinking);
            meta.thinking_explicit = asked.thinking_explicit;
            meta.fast = asked.fast;
        }
        if snapshot.is_some_and(|next| self.session.loses_turns_to(next)) {
            self.offer_before_cut();
        }
        let spared = snapshot.map(|next| {
            let tasks = spared_tasks(&self.session, next, &self.cut);
            [mem::take(&mut self.outlived), tasks].concat()
        });
        let spared = spared.unwrap_or_default();
        let usage = self.spent();
        let cut = &self.cut;
        StoredSession::checkpoint(
            &mut self.session,
            snapshot,
            meta,
            usage,
            tool_use_ids,
            || [running(told, cut), spared].concat(),
        );
    }

    /// Takes in what the agent said since the last checkpoint, with no fold to
    /// ask. What a cut takes only a fold can say, so the transcript from before
    /// one stays.
    fn catch_up(&mut self) {
        let snapshot = self.transcript.load_full();
        let grown = (!self.session.loses_turns_to(&snapshot)).then_some(&*snapshot);
        let meta = self.meta_with(grown);
        let usage = self.spent();
        StoredSession::checkpoint(
            &mut self.session,
            grown,
            meta,
            usage,
            tool_use_ids,
            Vec::new,
        );
    }

    /// What the recorder knows by itself of the session with the transcript
    /// `next`, or with the one it has while a cut is on its way.
    fn meta_with(&mut self, next: Option<&HistorySnapshot<Message>>) -> SessionMeta {
        let messages = next.map_or_else(
            || Arc::clone(self.session.shared_messages()),
            |next| Arc::clone(&next.messages),
        );
        if self.unborn && !Arc::ptr_eq(self.session.shared_messages(), &messages) {
            self.unborn = !is_answered(&messages);
        }
        let mut meta = SessionMeta {
            context_size: self.context_size,
            pending_background: match next {
                Some(_) => self.owed(&messages),
                // The agent may have forgotten a call it cut, while the
                // transcript stored here still has its receipt.
                None => self.session.meta.pending_background.clone(),
            },
            ..self.session.meta.clone()
        };
        if self.keep == Keep::Tab {
            self.settle_queue(&mut meta, &messages);
        }
        meta
    }

    fn settle_tab(&self, meta: &mut SessionMeta, told: &SessionView) {
        meta.session_rules = rules_to_stored(&self.permissions.session_rules_snapshot());
        meta.yolo = self.permissions.persisted_yolo();
        meta.input_draft = Some(&told.draft).filter(|draft| !draft.is_empty()).cloned();
        meta.input_draft_writers = told.draft_writers.as_ref().map(|writers| match writers {
            DraftWriters::Agent => StoredWriters::Agent,
            DraftWriters::Unvouched | DraftWriters::Unknown(_) => StoredWriters::Unknown,
        });
        let plan = told.plan_file.as_ref();
        meta.plan_path = plan.map(|plan| plan.path.to_string_lossy().into_owned());
        meta.plan_written = plan.is_some_and(|plan| plan.shown);
    }

    fn spent(&self) -> TokenUsage {
        let mut usage = self.opened_usage;
        usage += self.heard.usage;
        usage
    }

    fn owed(&self, messages: &[Message]) -> Vec<String> {
        let mut owed = self.mailbox.owed(messages);
        // The agent forgets a call it cut a moment after it says so.
        owed.retain(|id| !self.cut.contains(id));
        owed
    }

    /// The prompts the transcript does not have, what runs next first, each once.
    /// `messages` is the transcript this queue is stored with, so no prompt is
    /// in both or in neither. A queue the session was loaded with stays until
    /// the host queues something.
    fn settle_queue(&mut self, meta: &mut SessionMeta, messages: &[Message]) {
        let holds_none = self.left.is_empty() && self.handed.is_empty() && self.queued.is_empty();
        if holds_none && !self.has_queued {
            return;
        }
        self.has_queued = true;
        let mut placed: HashSet<&str> = messages
            .iter()
            .filter_map(|message| message.message_id.as_deref())
            .collect();
        self.handed
            .retain(|(id, _)| !placed.contains(id.0.as_str()));
        meta.queued_messages = self
            .left
            .iter()
            .chain(&self.handed)
            .chain(&self.queued)
            .filter(|(id, _)| placed.insert(&id.0))
            .map(|(_, text)| text.clone())
            .collect();
    }

    /// `paced` waits for the gap and for the disk.
    fn write(&mut self, paced: bool) {
        self.offer(paced);
        if !paced && let Some(writer) = self.writer.upgrade() {
            writer.hurry();
        }
    }

    /// For right before a change that drops something: the archive has only what
    /// was written, and the writer skips no snapshot from before a cut. The rows
    /// by model are ahead of the bill until a checkpoint, so that comes along.
    fn offer_before_cut(&mut self) {
        let (meta, usage) = (self.session.meta.clone(), self.spent());
        StoredSession::checkpoint(&mut self.session, None, meta, usage, tool_use_ids, Vec::new);
        self.offer(false);
    }

    fn offer(&mut self, paced: bool) {
        self.due = None;
        // An empty transcript never replaces a stored one: a restore repaired
        // down to nothing would wipe the only copy.
        if self.unborn || !session_has_content(&self.session) || self.sent.has(&self.session) {
            return;
        }
        let is_meta = self.sent.content_revision == Some(self.session.content_revision());
        // Nothing ran yet, so opening a session does not touch its file.
        if is_meta && self.keep == Keep::Headless && self.sent.at.is_none() {
            return;
        }
        let now = Instant::now();
        let due = self.sent.at.map(|at| at + self.keep.gap(is_meta));
        if paced && due.is_some_and(|due| due > now) {
            self.due = due;
            return;
        }
        let Some(writer) = self.writer.upgrade() else {
            return;
        };
        let (session, claim) = (Arc::clone(&self.session), self.claim.clone());
        match self.keep {
            Keep::Tab => writer.send(session, claim),
            Keep::Headless => writer.offer(session, claim),
        }
        self.sent = Sent::of(&self.session, Some(now));
    }

    fn edit(&mut self) -> &mut StoredSession {
        Arc::make_mut(&mut self.session)
    }
}

/// Older builds counted what a headless session spent but not on which model, or
/// not at what price. A turn that is added to such a row makes it look paid in
/// full, so the estimate goes in first, as it does when a tab opens the session.
/// What no row has goes to the model the session was stored on, since the one it
/// resumes on, `current`, earned none of it. From then on the rows add up to the
/// bill, so the next open finds nothing to add.
///
/// Returns what stayed without a price since no provider is known for it yet.
fn settle_spend(session: &mut StoredSession, current: &Model) -> Unpriced {
    let (usage, model) = (session.token_usage, session.model.clone());
    let fast = session.meta.fast;
    let rows = session.usage_by_spec_mut();
    let mut spent: Vec<(String, TokenUsage)> = rows
        .iter()
        .filter(|(_, row)| row.cost.is_none())
        .map(|(spec, row)| (spec.clone(), (*row).into()))
        .collect();
    let mut counted = RunTotals::default();
    for row in rows.values() {
        counted.usage += (*row).into();
    }
    let billed = RunTotals {
        usage,
        ..RunTotals::default()
    };
    let missing = billed.since(&counted).usage;
    if missing != TokenUsage::default() {
        *rows.entry(model.clone()).or_default() += missing.billed(None);
        spent.push((model, missing));
    }
    spent.retain(|(spec, usage)| {
        let cost = model_cost(spec, &usage.billed(None), current, fast);
        add_cost(&mut rows.entry(spec.clone()).or_default().cost, cost);
        cost.is_none() && *spec != current.spec() && Model::from_spec(spec).is_err()
    });
    spent
}

fn is_answered(messages: &[Message]) -> bool {
    let mut roles = messages.iter().map(|message| &message.role);
    roles.any(|role| *role == Role::Assistant)
}

/// `None` for a prompt without a text too: a tab sends one to wake its session, and the
/// next process would send that again as if the user had. One of images alone goes with
/// it, as the file keeps no images of what waits.
fn waiting(item: QueueItem) -> Option<Waiting> {
    match item.work {
        QueuedWork::Prompt { input, .. } if !input.text.is_empty() => Some((item.id, input.text)),
        QueuedWork::Prompt { .. } | QueuedWork::Compact { .. } | QueuedWork::Unknown(_) => None,
    }
}

fn is_forgotten(told: &SessionView, call: &str) -> bool {
    !told.forgotten.is_empty() && told.is_forgotten(&ToolCallId(call.to_owned()), None)
}

/// Whether the subagent answers to its plugin and to no turn: a call it runs
/// under moved to the background, or none opened it. A tab stores the plugin of
/// only these.
fn is_off_the_turn(subagent: &Subagent, told: &SessionView) -> bool {
    let opened_by = iter::once(&subagent.origin.parent_tool_call);
    let mut calls = opened_by
        .chain(&subagent.parent_call)
        .filter_map(|call| told.root.calls.get(call));
    calls.any(|state| state.call.moved_at.is_some())
        || told.is_plugin_session(&subagent.origin.child)
}

/// The draft and the plan file as `meta` has them.
fn told_of(meta: &SessionMeta) -> Vec<SessionEvent> {
    let draft = meta.input_draft.clone().map(|text| SessionEvent::Draft {
        text,
        writers: meta.input_draft_writers.map(|writers| match writers {
            StoredWriters::Agent => DraftWriters::Agent,
            StoredWriters::Unknown => DraftWriters::Unvouched,
        }),
    });
    let plan = meta.plan_path.clone().map(|path| SessionEvent::PlanFile {
        path: Some(path.into()),
        shown: meta.plan_written,
        content: None,
    });
    draft.into_iter().chain(plan).collect()
}

/// What a resume takes from the config a prompt ran under.
fn settle_config(meta: &mut SessionMeta, config: &SessionConfig) {
    meta.mode = Some(match config.mode {
        Mode::Plan { .. } => StoredMode::Plan,
        Mode::Build | Mode::Unknown(_) => StoredMode::Build,
    });
    let thinking = config.thinking.as_deref();
    meta.thinking = Some(
        thinking
            .and_then(|setting| StoredThinking::parse_setting(setting).ok())
            .unwrap_or(StoredThinking::Off),
    );
    meta.fast = config.fast;
    meta.workflow = config.workflow;
}

/// How many of `messages` a cut through the one named `through` keeps. All of
/// them when it names none.
fn kept_through<T>(
    messages: &[T],
    through: Option<&str>,
    is_named: impl Fn(&T, &str) -> bool,
) -> usize {
    let Some(through) = through else {
        return 0;
    };
    messages
        .iter()
        .position(|message| is_named(message, through))
        .map_or(messages.len(), |last| last + 1)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use maki_agent::{
        BackgroundNotice, DoneReason, Envelope, EventSender, History, RunLedger, RunOrigin,
        TaskEnd, TextOutput, ToolDoneEvent, ToolOutput, TurnCompleteEvent,
    };
    use maki_config::project::{self, TrustMode};
    use maki_config::{Effect, PermissionRule, PermissionsConfig, ToolKey};
    use maki_protocol::{
        Image, ImageMediaType, MessageId, PromptInput, QueueItemId, Seq, Sequenced, SessionEvent,
        SessionTotals,
    };
    use maki_providers::{ContentBlock, ContextGauge, ModelPricing};
    use maki_storage::StateDir;
    use maki_storage::frame::StoredFrame;
    use maki_storage::id::MakiId;
    use maki_storage::sessions::{Effort, SESSIONS_DIR, SealedBy, StoredEffect, StoredRule};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use tokio::sync::oneshot;
    use tokio::time::{sleep, sleep_until};

    use super::*;
    use crate::persist::tests::{NOT_ARCHIVED, SLOW_FLUSH, stall};
    use crate::persist::{MAX_RETRY_DELAY, SAVE_FAILED_PREFIX, SAVE_RECOVERED};
    use crate::projection::{Child, Input, Projection};
    use crate::testing::ScriptedProvider;

    const CWD: &str = "/project";
    const OTHER_CWD: &str = "/elsewhere";
    const MODEL: &str = "anthropic/claude-test";
    const OTHER_MODEL: &str = "other/model";
    /// One the price table knows.
    const CURATED_MODEL: &str = "anthropic/claude-sonnet-4-5";
    const PROVIDER: &str = "anthropic";
    const MODEL_ID: &str = "claude-test";
    const PROMPT: &str = "fix the login bug";
    const WRAPPED_PROMPT: &str = "Memories: the login uses OAuth.\n\nfix the login bug";
    const SECOND_PROMPT: &str = "now the tests";
    const REPLY: &str = "Fixed.";
    const OBSERVATION: &str = "build failed";
    const TITLE: &str = "a title the user set";
    const PLAN: &str = "/plans/plan.md";
    const DRAFT: &str = "half a thought";
    const TOOL: &str = "bash";
    const CALL: &str = "toolu_1";
    const TASK_CALL: &str = "toolu_task";
    const INNER_CALL: &str = "toolu_inner";
    const NESTED_TASK: &str = "nested";
    const OTHER_TASK: &str = "toolu_other";
    const RUNNING_TASK: &str = "toolu_running";
    const RUNNING_CALL: &str = "toolu_running_inner";
    const OUTPUT: &str = "tool output";
    const HELPER: &str = "helper";
    const CONTEXT: u32 = 42_000;
    const WINDOW: u32 = 200_000;
    const INPUT_TOKENS: u64 = 1_000;
    const COST: f64 = 0.25;
    /// USD per million tokens, so [`INPUT_TOKENS`] list at [`LIST_COST`].
    const INPUT_PRICE: f64 = 500.0;
    const LIST_COST: f64 = 0.5;
    const BURST: usize = 40;
    const RUN: u64 = 1;
    const FULL_DISK: &str = "/dev/full";
    const LINKED_LOG: &str = "linked.jsonl";

    const UNBORN: &str = "a session no model answered must have no file";
    const BORN: &str = "a session a model answered must be on disk";
    const UNTOUCHED: &str = "a session nothing happened in must keep its file as it was";
    const NOT_WRITTEN: &str = "a session its file does not have must not stay in memory";
    const APPENDED: &str = "what only grew must be appended, never written anew";
    const ONE_WRITE: &str = "a burst must cost one write, not one per event";
    const HELD: &str = "a change held back must say when it goes";
    const LOADED_KEPT: &str = "a host must not wipe what it never loaded";
    const ONCE: &str = "a prompt is in the transcript or in the queue, never in both or neither";
    const SEALED: &str = "a sealed recorder must do nothing";
    const IMAGE_DATA: &str = "aGk=";
    const TAKEN_ONCE: &str = "a session is handed back once";
    const GONE_FOR_GOOD: &str = "nothing may bring a deleted session back";
    const ANSWERED: &str = "whoever deletes a session must hear how it went";
    const NO_REST: &str = "a tab writes as fast as its disk can";
    const NOT_FORGOTTEN: &str = "what a forgotten task still says must not be stored";
    const TOLD_ONCE: &str = "a disk that keeps failing is told once";
    const OWED: &str = "a receipt whose answer is on its way is still owed";
    const CUT_CAME_BACK: &str = "what a cut call still says must not come back";
    const NOT_A_REWIND: &str = "the archive of a rewind must say so";
    const LOST_TOO_MUCH: &str = "a crash must lose no more than the gap between two writes";
    const CUT_OR_END_WAITS: &str = "the end of a run and a cut must not wait for the gap";
    const TAKEN_LATE: &str = "a session taken back must be on disk as it was handed over";
    const EARLIER_COST: &str = "what a session cost before it was resumed must stay in its file";
    const ONE_BILL: &str = "the bill of a session must be what its models spent";
    const NO_START: &str = "a run that never got going must not name its model";

    /// A session as the release build writes it: a full rewrite followed by
    /// appended records, the last meta record winning. Inline rather than a
    /// file, which the Nix source filter would leave out.
    const RELEASE_FIXTURE: &str = r#"{"t":"header","v":3,"id":"CNK1hV6GWoysH3KQMm5zq","model":"anthropic/claude-sonnet-4","cwd":"/home/user/project","created_at":1765000000}
{"t":"msg","d":{"role":"user","content":[{"type":"text","text":"fix the login bug"}]}}
{"t":"msg","d":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_read","name":"read","input":{"path":"src/auth.rs"}},{"type":"tool_use","id":"toolu_task","name":"task","input":{"prompt":"find the cookie"}}],"created_at":1765000001000}}
{"t":"msg","d":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_read","content":"fn login() {}"},{"type":"tool_result","tool_use_id":"toolu_task","content":"in src/cookie.rs"}],"created_at":1765000002000}}
{"t":"out","id":"toolu_read","d":{"Plain":{"text":"fn login() {}","state":{"rows":1}}}}
{"t":"sub_msg","sub":"toolu_task","d":{"role":"user","content":[{"type":"text","text":"find the cookie"}]}}
{"t":"sub_msg","sub":"toolu_task","d":{"role":"assistant","content":[{"type":"text","text":"in src/cookie.rs"}],"created_at":1765000001500}}
{"t":"meta","title":"fix the login bug","token_usage":{"input_tokens":900,"output_tokens":120,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"updated_at":1765000002,"mode":"build","plan_path":null,"plan_written":false,"session_rules":[],"context_size":9000,"thinking":{"kind":"adaptive"}}
{"t":"msg","d":{"role":"assistant","content":[{"type":"text","text":"Fixed: the session cookie expired early."}],"created_at":1765000003000}}
{"t":"meta","title":"fix the login bug","token_usage":{"input_tokens":1200,"output_tokens":300,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"updated_at":1765000003,"subagents":[{"tool_use_id":"toolu_task","name":"find the cookie","model":"anthropic/claude-haiku-4","thinking":{"kind":"off"},"cost":0.0012,"started_at":1765000001,"ended_at":1765000002}],"usage_by_spec":{"anthropic/claude-sonnet-4":{"input":1200,"output":300,"cache_creation":0,"cache_read":0,"cost":0.0081},"anthropic/claude-haiku-4":{"input":200,"output":40,"cache_creation":0,"cache_read":0,"cost":0.0012}},"mode":"build","plan_path":null,"plan_written":false,"session_rules":[{"tool":"bash","scope":"cargo test","effect":"allow"}],"context_size":18000,"input_draft":"now the tests","queued_messages":["and update the docs"],"thinking":{"kind":"adaptive"},"pending_background":["toolu_bg"]}
"#;
    /// The same session as 0.8.2 writes it, with a task that ran in a `batch`,
    /// which that build ties to its call.
    const NESTED_FIXTURE: &str = r#"{"t":"header","v":3,"id":"CNK1hV6GWoysH3KQMm5zq","model":"anthropic/claude-sonnet-4","cwd":"/home/user/project","created_at":1765000000}
{"t":"msg","d":{"role":"user","content":[{"type":"text","text":"fix the login bug"}]}}
{"t":"msg","d":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_read","name":"read","input":{"path":"src/auth.rs"}},{"type":"tool_use","id":"toolu_task","name":"task","input":{"prompt":"find the cookie"}},{"type":"tool_use","id":"toolu_batch","name":"batch","input":{"tool_calls":[{"tool":"task","parameters":{"prompt":"find the expiry"}}]}}],"created_at":1765000001000}}
{"t":"msg","d":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_read","content":"fn login() {}"},{"type":"tool_result","tool_use_id":"toolu_task","content":"in src/cookie.rs"},{"type":"tool_result","tool_use_id":"toolu_batch","content":"in src/expiry.rs"}],"created_at":1765000002000}}
{"t":"out","id":"toolu_read","d":{"Plain":{"text":"fn login() {}","state":{"rows":1}}}}
{"t":"out","id":"toolu_grep","d":{"Plain":{"text":"src/expiry.rs:3"}}}
{"t":"sub_msg","sub":"toolu_task","d":{"role":"user","content":[{"type":"text","text":"find the cookie"}]}}
{"t":"sub_msg","sub":"toolu_task","d":{"role":"assistant","content":[{"type":"text","text":"in src/cookie.rs"}],"created_at":1765000001500}}
{"t":"sub_msg","sub":"session-7Hq2mVtXb4RkPzNcYw9sLd","d":{"role":"user","content":[{"type":"text","text":"find the expiry"}]}}
{"t":"sub_msg","sub":"session-7Hq2mVtXb4RkPzNcYw9sLd","d":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_grep","name":"grep","input":{"pattern":"expiry"}}],"created_at":1765000001600}}
{"t":"meta","title":"fix the login bug","token_usage":{"input_tokens":900,"output_tokens":120,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"updated_at":1765000002,"mode":"build","plan_path":null,"plan_written":false,"session_rules":[],"context_size":9000,"thinking":{"kind":"adaptive"}}
{"t":"msg","d":{"role":"assistant","content":[{"type":"text","text":"Fixed: the session cookie expired early."}],"created_at":1765000003000}}
{"t":"meta","title":"fix the login bug","token_usage":{"input_tokens":1200,"output_tokens":300,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"updated_at":1765000003,"subagents":[{"tool_use_id":"toolu_task","name":"find the cookie","model":"anthropic/claude-haiku-4","thinking":{"kind":"off"},"cost":0.0012,"started_at":1765000001,"ended_at":1765000002},{"tool_use_id":"session-7Hq2mVtXb4RkPzNcYw9sLd","name":"find the expiry","thinking":{"kind":"off"},"parent_call":"toolu_batch","started_at":1765000001,"ended_at":1765000002}],"usage_by_spec":{"anthropic/claude-sonnet-4":{"input":1200,"output":300,"cache_creation":0,"cache_read":0,"cost":0.0081},"anthropic/claude-haiku-4":{"input":200,"output":40,"cache_creation":0,"cache_read":0,"cost":0.0012}},"mode":"build","plan_path":null,"plan_written":false,"session_rules":[{"tool":"bash","scope":"cargo test","effect":"allow"}],"context_size":18000,"input_draft":"now the tests","queued_messages":["and update the docs"],"thinking":{"kind":"adaptive"},"pending_background":["toolu_bg"]}
"#;
    const FIXTURE_ID: &str = "CNK1hV6GWoysH3KQMm5zq";
    const FIXTURE_TITLE: &str = "fix the login bug";
    const FIXTURE_PROMPT: &str = "fix the login bug";
    const FIXTURE_REPLY: &str = "Fixed: the session cookie expired early.";
    const FIXTURE_DRAFT: &str = "now the tests";
    const FIXTURE_QUEUED: &str = "and update the docs";
    const FIXTURE_RECEIPT: &str = "toolu_bg";
    const FIXTURE_CONTEXT: u32 = 18_000;
    const FIXTURE_MESSAGES: usize = 4;
    const FIXTURE_CALL: &str = "toolu_read";
    const FIXTURE_ROWS: &str = "rows";
    const FIXTURE_TASK: &str = "toolu_task";
    const FIXTURE_NESTED_TASK: &str = "session-7Hq2mVtXb4RkPzNcYw9sLd";
    const FIXTURE_BATCH: &str = "toolu_batch";
    const FIXTURE_TASK_MESSAGES: usize = 2;
    const FIXTURE_TASK_COST: f64 = 0.0012;
    const FIXTURE_TASK_MODEL: &str = "anthropic/claude-haiku-4";
    /// How a rewrite orders the records, whatever order they were appended in.
    const RECORD_ORDER: [&str; 5] = ["header", "msg", "out", "sub_msg", META_RECORD];
    const RELEASE_READS_IT: &str =
        "a host-written file must hold the records the release build writes, value for value";
    const META_RECORD: &str = "meta";
    const UPDATED_AT: &str = "updated_at";
    const FIXTURE_LOADS: &str = "a session the release build wrote must load";
    const HOST_WRITE_LOADS: &str = "what the host wrote back must load as it was";

    struct Rig {
        dir: StateDir,
        id: MakiId,
        writer: Arc<StorageWriter>,
        warnings: UnboundedReceiver<String>,
        recorder: Recorder,
        unpriced: Unpriced,
        history: History,
        transcript: SharedMessages,
        spoken: UnboundedReceiver<Envelope>,
        mailbox: SessionMailbox,
        permissions: Arc<PermissionManager>,
        spend: SessionSpend,
        projection: Projection<fn() -> String>,
        view: SessionView,
        cutting: bool,
        waiting: Vec<QueueItemId>,
        _tmp: Arc<TempDir>,
    }

    fn mint() -> String {
        MakiId::generate().to_string()
    }

    fn model() -> Model {
        Model {
            id: MODEL_ID.into(),
            provider: Arc::from(PROVIDER),
            pricing: ModelPricing {
                input: INPUT_PRICE,
                ..ModelPricing::default()
            },
            ..ScriptedProvider::model()
        }
    }

    fn config(model: &str, mode: Mode) -> SessionConfig {
        SessionConfig {
            model: model.into(),
            mode,
            thinking: Some(StoredThinking::Adaptive.to_string()),
            fast: true,
            yolo: false,
            workflow: true,
            context_window: None,
        }
    }

    fn plan() -> Mode {
        Mode::Plan {
            path: Some(PLAN.into()),
        }
    }

    fn root_dir() -> (Arc<TempDir>, StateDir) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        (Arc::new(tmp), dir)
    }

    /// A new session.
    fn rig(keep: Keep) -> Rig {
        let (tmp, dir) = root_dir();
        let claim = SessionClaim::fresh(&dir);
        rig_on(keep, tmp, dir, claim, None, false)
    }

    /// `stored` as another process left it on disk, opened here.
    fn reopened(keep: Keep, stored: StoredSession) -> Rig {
        let (tmp, dir) = root_dir();
        let claim = SessionClaim::acquire(stored.id, &dir).unwrap();
        claim.persist(&stored).unwrap();
        drop(claim);
        reopen(keep, tmp, dir, stored.id)
    }

    fn reopen(keep: Keep, tmp: Arc<TempDir>, dir: StateDir, id: MakiId) -> Rig {
        let (stored, claim) = StoredSession::claim_and_load(id, &dir).unwrap();
        rig_on(keep, tmp, dir, claim, Some(stored), true)
    }

    /// Spawns its writer, so it needs a runtime.
    fn rig_on(
        keep: Keep,
        tmp: Arc<TempDir>,
        dir: StateDir,
        claim: SessionClaim,
        stored: Option<StoredSession>,
        is_on_disk: bool,
    ) -> Rig {
        let id = claim.id();
        let (warn, warnings) = unbounded_channel();
        let writer = Arc::new(StorageWriter::new(dir.clone(), warn));
        let transcript = SharedMessages::default();
        let (speak, spoken) = unbounded_channel();
        let messages = stored.as_ref().map(|stored| stored.messages().to_vec());
        let frame = stored.as_ref().and_then(|stored| stored.frame().cloned());
        let history = History::restored(messages.unwrap_or_default())
            .with_frame(frame)
            .with_mirror(Arc::clone(&transcript))
            .reporting_to(EventSender::new(speak, RUN));
        let mailbox = SessionMailbox::register(id);
        let permissions = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            tmp.path().to_path_buf(),
            project::resolve_noninteractive(tmp.path(), TrustMode::Session).project_config,
            Arc::default(),
        ));
        let spend = SessionSpend::default();
        let (recorder, unpriced) = Recorder::open(Recording {
            keep,
            claim,
            stored: stored.map(Arc::new),
            is_on_disk,
            cwd: CWD.into(),
            model: model(),
            transcript: Arc::clone(&transcript),
            mailbox: mailbox.clone(),
            permissions: Arc::clone(&permissions),
            spend: spend.clone(),
            writer: Arc::downgrade(&writer),
        });
        let mut rig = Rig {
            dir,
            id,
            writer,
            warnings,
            recorder,
            unpriced,
            spoken,
            mailbox,
            permissions,
            spend,
            projection: Projection::new(mint as fn() -> String, SessionTotals::default()),
            view: SessionView::default(),
            cutting: false,
            waiting: Vec::new(),
            _tmp: tmp,
            history,
            transcript,
        };
        rig.publish(SessionEvent::HistoryReset {
            keep_through: None,
            messages: rig
                .history
                .as_slice()
                .iter()
                .map(|message| CommittedMessage {
                    id: MessageId(message.message_id.clone().unwrap_or_default()),
                    message: message.clone(),
                })
                .collect(),
        });
        rig.configure(config(MODEL, Mode::Build));
        for event in rig.recorder.told_at_open() {
            rig.publish(event);
        }
        rig.recorder.opened(&rig.view);
        rig
    }

    impl Rig {
        fn publish(&mut self, event: SessionEvent) {
            self.view.apply(&Sequenced {
                seq: Seq(0),
                origin: None,
                by: None,
                event,
            });
        }

        fn configure(&mut self, config: SessionConfig) {
            self.publish(SessionEvent::Config { config });
        }

        fn asked(&mut self, thinking: StoredThinking, thinking_explicit: bool) {
            self.recorder.ask_for(super::Asked {
                thinking,
                thinking_explicit,
                fast: true,
            });
            self.recorder.checkpoint(&self.view, self.cutting);
        }

        fn draft(&mut self, text: &str, writers: Option<DraftWriters>) {
            let text = text.to_owned();
            self.publish(SessionEvent::Draft { text, writers });
        }

        /// One step of the driver.
        fn tell(&mut self, event: AgentEvent, subagent: Option<&SubagentInfo>) {
            self.recorder
                .record(&event, subagent, &self.view, &self.waiting);
            let projected = self.projection.project(Input::Agent {
                event,
                subagent: subagent.map(|info| Child {
                    info,
                    started_at: MS_PER_SECOND,
                }),
                at: MS_PER_SECOND,
            });
            for projected in projected {
                let of = match &projected.event {
                    SessionEvent::Subagent { origin, .. } => Some(origin.child.clone()),
                    _ => None,
                };
                self.view.apply(&Sequenced {
                    seq: Seq(0),
                    origin: projected.origin,
                    by: None,
                    event: projected.event,
                });
                if let Some(subagent) = of.and_then(|child| self.view.subagents.get(&child)) {
                    self.recorder.keep_subagent(subagent, &self.view);
                }
            }
            self.recorder.checkpoint(&self.view, self.cutting);
        }

        fn say(&mut self, event: AgentEvent) {
            self.tell(event, None);
        }

        /// The host hears what the history reported.
        fn hear(&mut self) {
            while let Ok(envelope) = self.spoken.try_recv() {
                self.say(envelope.event);
            }
        }

        fn push(&mut self, message: Message) {
            self.history.push(message);
            self.hear();
        }

        fn start(&mut self) {
            self.say(AgentEvent::RunStarted {
                origin: RunOrigin::Prompt {
                    input: RUN,
                    text: PROMPT.into(),
                },
            });
        }

        fn prompt(&mut self, id: &str) {
            self.start();
            self.push(named(id, Message::user(id.into())));
        }

        fn answered(&mut self) {
            self.push(reply());
        }

        fn end(&mut self) {
            self.say(done());
        }

        fn last_id(&self) -> String {
            let last = self.history.as_slice().last().unwrap();
            last.message_id.clone().unwrap()
        }

        /// A compaction that keeps nothing but `summary`.
        fn summarize(&mut self, summary: &str) {
            self.history.replace(vec![Message::user(summary.into())]);
            self.hear();
        }

        fn rewind(&mut self, through: Option<&str>) {
            self.cutting = true;
            let cut = self
                .history
                .rewind(through, &mut ContextGauge::restored(CONTEXT));
            assert!(cut);
            self.recorder.checkpoint(&self.view, self.cutting);
            self.cutting = false;
            self.hear();
        }

        /// Lets every write that is due land.
        async fn settle(&mut self) {
            while let Some(deadline) = self.recorder.deadline() {
                sleep_until(deadline).await;
                self.recorder.checkpoint(&self.view, self.cutting);
            }
            self.writer.flush().await;
        }

        /// Lets time pass, and each write that comes due in it go, without
        /// making any go early.
        async fn pass(&mut self, time: Duration) {
            let end = Instant::now() + time;
            while let Some(deadline) = self.recorder.deadline().filter(|due| *due <= end) {
                sleep_until(deadline).await;
                self.recorder.checkpoint(&self.view, self.cutting);
            }
            sleep_until(end).await;
            self.written().await;
        }

        /// What was sent to the writer by now is on disk, but for what it holds
        /// back.
        async fn written(&self) {
            let (done, reached) = oneshot::channel();
            self.writer.persist(move |_| {
                let _ = done.send(());
            });
            reached.await.unwrap();
        }

        fn load(&self) -> StoredSession {
            StoredSession::load(self.id, &self.dir).expect(BORN)
        }

        fn archived(&self) -> Vec<StoredSession> {
            let windows = StoredSession::archive_windows(self.id, &self.dir).into_iter();
            windows
                .filter_map(|window| {
                    StoredSession::archive(self.id, window.seq, &self.dir).unwrap()
                })
                .collect()
        }

        fn is_stored(&self) -> bool {
            StoredSession::load(self.id, &self.dir).is_ok()
        }

        async fn stored(&mut self) -> StoredSession {
            self.settle().await;
            self.load()
        }

        fn log(&self) -> std::path::PathBuf {
            log_path(&self.dir, self.id)
        }

        /// Closes the session as the driver does, and opens it again.
        async fn restart(mut self, keep: Keep) -> Self {
            self.recorder.finish(&self.view, false, Leaving::default());
            drop(self.recorder);
            self.writer.flush().await;
            self.spoken.close();
            let Self { _tmp, dir, id, .. } = self;
            reopen(keep, _tmp, dir, id)
        }
    }

    fn log_path(dir: &StateDir, id: MakiId) -> std::path::PathBuf {
        dir.path().join(SESSIONS_DIR).join(format!("{id}.jsonl"))
    }

    /// Every write leaves one.
    fn writes(log: &Path) -> usize {
        let log = std::fs::read_to_string(log).unwrap();
        log.lines()
            .filter(|line| line.starts_with(r#"{"t":"meta""#))
            .count()
    }

    fn named(id: &str, message: Message) -> Message {
        Message {
            message_id: Some(id.into()),
            ..message
        }
    }

    fn reply() -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: REPLY.into() }],
            ..Message::default()
        }
    }

    fn calling(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(id, TOOL, json!({}))],
            ..Message::default()
        }
    }

    fn result_of(id: &str) -> Message {
        Message {
            content: vec![ContentBlock::tool_result(id, OUTPUT, false)],
            ..Message::default()
        }
    }

    fn output() -> Arc<ToolOutput> {
        Arc::new(ToolOutput::Plain(TextOutput {
            state: Some(json!({ "rows": 3 })),
            ..OUTPUT.into()
        }))
    }

    fn tool_done(id: &str) -> AgentEvent {
        AgentEvent::ToolDone(Box::new(ToolDoneEvent {
            id: id.into(),
            tool: Arc::from(TOOL),
            output: output(),
            is_error: false,
            annotation: None,
            written_path: None,
            call: None,
            backgrounded: false,
        }))
    }

    fn moved_call(id: &str) -> AgentEvent {
        AgentEvent::ToolDone(Box::new(ToolDoneEvent {
            backgrounded: true,
            ..ToolDoneEvent::new(
                id.into(),
                Arc::from(TOOL),
                ToolOutput::Plain(OUTPUT.into()),
                false,
            )
        }))
    }

    fn done() -> AgentEvent {
        AgentEvent::Done {
            usage: TokenUsage::default(),
            cost: None,
            list_cost: None,
            context_size: CONTEXT,
            context_window: WINDOW,
            num_turns: 1,
            reason: DoneReason::EndTurn,
        }
    }

    fn failed() -> AgentEvent {
        AgentEvent::Error {
            message: OBSERVATION.into(),
            auth: false,
            totals: RunTotals::default(),
        }
    }

    fn usage() -> TokenUsage {
        TokenUsage {
            input: INPUT_TOKENS,
            ..TokenUsage::default()
        }
    }

    fn turn_complete(model: &str) -> AgentEvent {
        AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message: reply(),
            usage: usage(),
            model: model.into(),
            provider: Arc::from(PROVIDER),
            cost: Some(COST),
            subsidised_list_cost: None,
            context_size: Some(CONTEXT),
            context_window: WINDOW,
            stop_reason: None,
        }))
    }

    fn subagent(id: &str, under: Option<&str>, plugin: Option<&str>) -> SubagentInfo {
        SubagentInfo {
            parent_tool_use_id: id.into(),
            name: HELPER.into(),
            prompt: None,
            model: Some(OTHER_MODEL.into()),
            opts: None,
            answer_tx: None,
            control: Arc::default(),
            parent_call: under.map(str::to_owned),
            plugin: plugin.map(Arc::from),
        }
    }

    /// All a subagent leaves behind: a call of its own, its bill, its
    /// transcript and its end.
    fn work_as(rig: &mut Rig, info: &SubagentInfo, inner: &str) {
        rig.tell(tool_done(inner), Some(info));
        rig.tell(turn_complete(HELPER), Some(info));
        rig.say(AgentEvent::SubagentHistory {
            tool_use_id: info.parent_tool_use_id.clone(),
            messages: vec![Message::user(PROMPT.into()), calling(inner)],
        });
        rig.tell(AgentEvent::StreamClosed, Some(info));
    }

    fn texts(session: &StoredSession) -> Vec<&str> {
        session
            .messages()
            .iter()
            .filter(|message| message.role == Role::User)
            .filter_map(Message::user_text)
            .collect()
    }

    fn sorted_outputs(session: &StoredSession) -> Vec<&str> {
        let mut ids: Vec<&str> = session.tool_outputs().keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }

    fn subagent_ids(session: &StoredSession) -> Vec<&str> {
        let subagents = session.subagents().iter();
        subagents.map(|kept| kept.tool_use_id.as_str()).collect()
    }

    /// A transcript cut off mid-turn, which a restore repairs: the result at
    /// its end answers no call.
    fn stored_with_an_orphan() -> StoredSession {
        let mut stored = StoredSession::new(MODEL, CWD);
        stored.replace_messages(vec![
            named(PROMPT, Message::user(PROMPT.into())),
            result_of(CALL),
        ]);
        stored
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Said {
        Nothing,
        Prompted,
        Answered,
        Failed,
        Cancelled,
        CutOff,
    }

    #[test_case(Keep::Headless, Said::Nothing, false ; "opened_and_left")]
    #[test_case(Keep::Headless, Said::Prompted, false ; "prompted")]
    #[test_case(Keep::Headless, Said::Answered, true ; "answered_with_the_run_still_open")]
    #[test_case(Keep::Headless, Said::Failed, false ; "failed_before_an_answer")]
    #[test_case(Keep::Headless, Said::Cancelled, true ; "cancelled_before_an_answer")]
    #[test_case(Keep::Headless, Said::CutOff, true ; "ended_without_a_word")]
    #[test_case(Keep::Tab, Said::Nothing, false ; "tab_opened_and_left")]
    #[test_case(Keep::Tab, Said::Prompted, true ; "tab_prompted")]
    #[tokio::test(start_paused = true)]
    async fn a_new_session_gets_a_file(keep: Keep, said: Said, stored: bool) {
        let mut rig = rig(keep);
        if said != Said::Nothing {
            rig.prompt(PROMPT);
        }
        match said {
            Said::Answered => rig.answered(),
            Said::Failed => rig.say(failed()),
            Said::Cancelled => rig.end(),
            _ => {}
        }
        let cut = said == Said::CutOff;
        rig.recorder.finish(&rig.view, cut, Leaving::default());
        rig.settle().await;
        assert_eq!(rig.is_stored(), stored, "{UNBORN}");
    }

    /// The prompt of a failed run stays in the history, so the first answer
    /// stores it too.
    #[tokio::test(start_paused = true)]
    async fn the_first_answer_stores_the_prompt_of_a_failed_run() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.say(failed());
        rig.prompt(SECOND_PROMPT);
        rig.answered();

        assert_eq!(texts(&rig.stored().await)[..2], [PROMPT, SECOND_PROMPT]);
    }

    /// Opening a session, a run that changes nothing and a setting switched
    /// before any prompt all leave the file alone: a write would reorder
    /// `--continue`, name a model no turn ran on and put the repair over the
    /// only copy of the transcript.
    #[test_case(false ; "a_run_that_never_got_going")]
    #[test_case(true ; "settings_switched")]
    #[tokio::test(start_paused = true)]
    async fn a_session_nothing_happened_in_keeps_its_file(switched: bool) {
        let mut rig = reopened(Keep::Headless, stored_with_an_orphan());
        let before = std::fs::read(rig.log()).unwrap();

        rig.configure(config(OTHER_MODEL, plan()));
        if !switched {
            rig.start();
            rig.say(failed());
        }
        rig.recorder.finish(&rig.view, false, Leaving::default());
        rig.settle().await;

        assert_eq!(std::fs::read(rig.log()).unwrap(), before, "{UNTOUCHED}");
    }

    /// Its settings follow what this process can run, its row gets a price, its
    /// transcript a repair and its lost task an answer. None of that is news.
    #[tokio::test(start_paused = true)]
    async fn a_tab_somebody_only_looked_at_keeps_its_file() {
        let mut stored = stored_as_a_tab();
        stored.push_message(result_of(CALL));
        stored.meta.pending_background = vec![TASK_CALL.into()];
        stored.meta.input_draft_writers = Some(StoredWriters::Agent);
        stored.token_usage = usage();
        let mut rig = reopened(Keep::Tab, stored);
        let before = std::fs::read(rig.log()).unwrap();

        rig.recorder.checkpoint(&rig.view, false);
        rig.pass(GAP).await;
        let mut rig = rig.restart(Keep::Tab).await;
        assert_eq!(std::fs::read(rig.log()).unwrap(), before, "{UNTOUCHED}");

        rig.draft("", None);
        rig.recorder.checkpoint(&rig.view, false);
        let stored = rig.stored().await;
        assert_eq!(stored.meta.input_draft, None);
        assert_eq!(texts(&stored), [PROMPT]);
        assert!(stored.usage_by_spec()[MODEL].cost.is_some());
    }

    /// The mailbox says what is owed, and at first it knows of nothing the last
    /// process left.
    #[test_case(Keep::Headless ; "headless")]
    #[test_case(Keep::Tab ; "tab")]
    #[tokio::test(start_paused = true)]
    async fn a_receipt_of_the_last_process_survives_the_open(keep: Keep) {
        let mut stored = stored_as_a_tab();
        stored.meta.pending_background = vec![TASK_CALL.into()];
        let mut rig = reopened(keep, stored);
        rig.prompt(SECOND_PROMPT);

        assert_eq!(rig.mailbox.unsettled(), [TASK_CALL]);
        let pending = rig.stored().await.meta.pending_background;
        assert_eq!(pending, [TASK_CALL], "{OWED}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_change_writes_the_repair_with_it() {
        let mut rig = reopened(Keep::Headless, stored_with_an_orphan());
        rig.prompt(SECOND_PROMPT);

        let stored = rig.stored().await;
        assert_eq!(texts(&stored), [PROMPT, SECOND_PROMPT]);
        let orphan = stored.messages().iter().flat_map(|m| &m.content);
        assert!(
            !orphan
                .into_iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        );
    }

    /// All a run produces, while it is still open, as a resume reads it back.
    #[tokio::test(start_paused = true)]
    async fn an_open_run_is_on_disk_with_all_it_produced() {
        let mut rig = rig(Keep::Headless);
        let mut plan_config = config(MODEL, plan());
        plan_config.context_window = Some(WINDOW);
        rig.configure(plan_config);
        rig.prompt(PROMPT);
        rig.push(Message::observation(OBSERVATION.into()));
        RunLedger::child(&rig.spend.runs).add(usage(), Some(COST), None);
        rig.say(turn_complete(MODEL_ID));
        rig.push(calling(CALL));
        rig.push(calling(TASK_CALL));
        rig.say(tool_done(CALL));
        RunLedger::child(&rig.spend.runs).add(usage(), Some(COST), None);
        work_as(&mut rig, &subagent(TASK_CALL, None, None), INNER_CALL);

        let stored = rig.stored().await;
        assert_eq!((stored.id, stored.cwd.as_str()), (rig.id, CWD));
        assert_eq!(
            (stored.model.as_str(), stored.title.as_str()),
            (MODEL, PROMPT)
        );
        assert_eq!(stored.messages(), rig.history.as_slice());
        assert!(stored.messages()[1].is_observation());
        assert_eq!(sorted_outputs(&stored), [CALL, INNER_CALL]);
        assert_eq!(
            stored.tool_outputs()[CALL].state(),
            output().state(),
            "a restore renders from the state"
        );
        assert_eq!(stored.subagent_messages()[TASK_CALL].len(), 2);
        let [kept] = stored.subagents() else {
            panic!("{:?}", stored.subagents());
        };
        assert_eq!((kept.name.as_str(), kept.cost), (HELPER, Some(COST)));
        assert_eq!((kept.started_at, kept.ended_at), (Some(1), Some(1)));
        assert_eq!(stored.token_usage.input, 2 * INPUT_TOKENS);
        for model in [MODEL_ID, HELPER] {
            let row = &stored.usage_by_spec()[&format!("{PROVIDER}/{model}")];
            assert_eq!((row.input, row.cost), (INPUT_TOKENS, Some(COST)));
        }
        let meta = &stored.meta;
        assert_eq!(meta.context_size, CONTEXT);
        assert_eq!(meta.context_window, Some(WINDOW));
        assert_eq!(meta.mode, Some(StoredMode::Plan));
        assert_eq!(meta.thinking, Some(StoredThinking::Adaptive));
        assert!(meta.fast && meta.workflow);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wrapped_prompt_saves_the_typed_title() {
        let mut rig = rig(Keep::Tab);
        let wrapped = named(PROMPT, Message::user(WRAPPED_PROMPT.into()));
        let typed = HistorySnapshot {
            title_source: Some(Arc::from(PROMPT)),
            ..HistorySnapshot::new(vec![wrapped])
        };
        rig.transcript.store(Arc::new(typed));
        rig.recorder.checkpoint(&rig.view, false);

        let stored = rig.stored().await;
        assert_eq!(stored.title, PROMPT);
        assert_eq!(texts(&stored), [WRAPPED_PROMPT]);
    }

    /// A compaction keeps the settings of the prompt before it, and a run that
    /// never got going those of the last one.
    #[tokio::test(start_paused = true)]
    async fn the_file_names_what_the_last_prompt_ran_under() {
        let mut rig = rig(Keep::Headless);
        rig.configure(config(MODEL, plan()));
        rig.prompt(PROMPT);
        rig.answered();
        rig.end();
        rig.configure(config(OTHER_MODEL, Mode::Build));
        rig.start();
        rig.say(failed());
        assert_eq!(rig.stored().await.model, MODEL, "{NO_START}");

        rig.say(AgentEvent::RunStarted {
            origin: RunOrigin::Compact { input: RUN },
        });
        rig.history
            .replace(vec![Message::user(TITLE.into()), reply()]);
        rig.hear();
        rig.end();

        let stored = rig.stored().await;
        assert_eq!(stored.model, OTHER_MODEL);
        assert_eq!(stored.meta.mode, Some(StoredMode::Plan));
    }

    /// The tool state of the turns a summary dropped goes with them, or it
    /// rides every later rewrite and lands in each archive again. So does what
    /// nothing names any more. A subagent at work keeps its state, though its
    /// calls are not in any transcript yet.
    #[tokio::test(start_paused = true)]
    async fn a_compaction_drops_the_state_of_the_turns_it_dropped() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        for id in [CALL, TASK_CALL, OTHER_TASK] {
            rig.push(calling(id));
            rig.push(result_of(id));
            rig.say(tool_done(id));
        }
        work_as(&mut rig, &subagent(TASK_CALL, None, None), INNER_CALL);
        rig.say(tool_done(NESTED_TASK));
        let at_work = subagent(RUNNING_TASK, None, Some(HELPER));
        rig.tell(tool_done(RUNNING_CALL), Some(&at_work));

        let kept = calling(OTHER_TASK);
        rig.history.replace(vec![Message::user(TITLE.into()), kept]);
        rig.hear();

        let stored = rig.stored().await;
        assert_eq!(sorted_outputs(&stored), [OTHER_TASK, RUNNING_CALL]);
        assert_eq!(subagent_ids(&stored), [RUNNING_TASK]);
        assert!(stored.subagent_messages().is_empty());
        let [window] = StoredSession::archive_windows(rig.id, &rig.dir)[..] else {
            panic!("the dropped turns must be in the archive");
        };
        assert_eq!(window.sealed_by, SealedBy::Compaction);
    }

    /// The turns a summary left as they were keep what hangs off them, and a
    /// receipt among them is owed until its one answer. The archive has all else.
    #[tokio::test(start_paused = true)]
    async fn a_kept_tail_keeps_what_hangs_off_it() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.push(calling(TASK_CALL));
        rig.push(result_of(TASK_CALL));
        rig.say(tool_done(TASK_CALL));
        work_as(&mut rig, &subagent(TASK_CALL, None, None), INNER_CALL);
        let summarized = rig.history.len();
        rig.prompt(SECOND_PROMPT);
        rig.push(calling(OTHER_TASK));
        let receipt = Message {
            receipts: vec![OTHER_TASK.into()],
            ..result_of(OTHER_TASK)
        };
        rig.push(named(OTHER_TASK, receipt));
        rig.say(tool_done(OTHER_TASK));
        rig.mailbox.track(OTHER_TASK);
        work_as(&mut rig, &subagent(OTHER_TASK, None, None), CALL);
        rig.answered();

        let tail = &rig.history.as_slice()[summarized..];
        let head = [Message::user(TITLE.into()), reply()];
        let compacted = head.into_iter().chain(tail.iter().cloned()).collect();
        rig.history.replace(compacted);
        rig.hear();

        let stored = rig.stored().await;
        assert_eq!(texts(&stored), [TITLE, SECOND_PROMPT]);
        assert_eq!(sorted_outputs(&stored), [CALL, OTHER_TASK]);
        assert_eq!(subagent_ids(&stored), [OTHER_TASK]);
        assert!(stored.subagent_messages().contains_key(OTHER_TASK));
        assert_eq!(stored.meta.pending_background, [OTHER_TASK], "{OWED}");
        let [archived] = &rig.archived()[..] else {
            panic!("{NOT_ARCHIVED}");
        };
        assert_eq!(subagent_ids(archived), [TASK_CALL, OTHER_TASK]);
        assert!(archived.subagent_messages().contains_key(TASK_CALL));
        let outputs = sorted_outputs(archived);
        assert_eq!(outputs, [CALL, INNER_CALL, OTHER_TASK, TASK_CALL]);

        let notice = BackgroundNotice {
            markdown: false,
            text: OBSERVATION.into(),
            display: None,
            wake: true,
            end: TaskEnd::Finished,
        };
        rig.mailbox.settle(OTHER_TASK, Some(notice));
        for notice in rig.mailbox.drain() {
            rig.push(notice);
        }
        assert!(rig.stored().await.meta.pending_background.is_empty());
        rig.cutting = true;
        let gauge = &mut ContextGauge::restored(CONTEXT);
        assert!(rig.history.rewind(Some(OTHER_TASK), gauge));
        rig.hear();
        let stored = rig.stored().await;
        assert_eq!(stored.meta.pending_background, [OTHER_TASK], "{OWED}");
        assert_eq!(sorted_outputs(&stored), [CALL, OTHER_TASK]);
        assert_eq!(subagent_ids(&stored), [OTHER_TASK]);

        // The process dies here, and the next one tells the model once.
        drop(rig.recorder);
        let Rig { _tmp, dir, id, .. } = rig;
        let rig = reopen(Keep::Headless, _tmp, dir, id);
        let lost = rig.mailbox.drain();
        let lost: Vec<_> = lost.iter().filter_map(Message::settles).collect();
        assert_eq!(lost.len(), 1);
        assert_eq!(
            (lost[0].task.as_str(), lost[0].end),
            (OTHER_TASK, TaskEnd::Lost)
        );
    }

    /// What works while a summary takes its call out of the chat.
    #[derive(Clone, Copy, PartialEq)]
    enum AtWork {
        /// A `task` that moved.
        Subagent,
        /// One in a `batch` that moved, beside one that finished.
        InBatch,
        /// A moved call with no subagent.
        Call,
    }

    /// It stays for as long as it works, with all it did so far. The first
    /// summary after its end takes it, as it takes any other.
    #[test_case(AtWork::Subagent ; "a_subagent")]
    #[test_case(AtWork::InBatch ; "a_task_in_a_batch")]
    #[test_case(AtWork::Call ; "a_moved_call")]
    #[tokio::test(start_paused = true)]
    async fn a_compaction_spares_what_still_works(work: AtWork) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.push(calling(TASK_CALL));
        rig.say(moved_call(TASK_CALL));
        let task = match work {
            AtWork::Subagent => Some(subagent(TASK_CALL, None, Some(HELPER))),
            AtWork::InBatch => {
                let sibling = subagent(OTHER_TASK, Some(TASK_CALL), Some(HELPER));
                work_as(&mut rig, &sibling, CALL);
                Some(subagent(NESTED_TASK, Some(TASK_CALL), Some(HELPER)))
            }
            AtWork::Call => None,
        };
        if let Some(task) = &task {
            rig.tell(tool_done(INNER_CALL), Some(task));
        }
        rig.summarize(TITLE);
        let stored = rig.stored().await;
        let (outputs, tasks): (&[_], &[_]) = match work {
            AtWork::Subagent => (&[INNER_CALL, TASK_CALL], &[TASK_CALL]),
            AtWork::InBatch => (&[CALL, INNER_CALL, TASK_CALL], &[OTHER_TASK, NESTED_TASK]),
            AtWork::Call => (&[TASK_CALL], &[]),
        };
        assert_eq!(sorted_outputs(&stored), outputs);
        assert_eq!(subagent_ids(&stored), tasks);
        let finished = stored.subagent_messages().contains_key(OTHER_TASK);
        assert_eq!(finished, work == AtWork::InBatch);

        if let Some(task) = &task {
            work_as(&mut rig, task, INNER_CALL);
        }
        rig.say(AgentEvent::MovedCallEnded {
            id: TASK_CALL.into(),
            end: TaskEnd::Finished,
            done: None,
        });
        rig.summarize(DRAFT);
        let stored = rig.stored().await;
        assert!(stored.tool_outputs().is_empty());
        assert!(stored.subagents().is_empty());
        assert!(stored.subagent_messages().is_empty());
    }

    /// A rewind on its way holds the summary back, and a task can end until it is
    /// adopted. It worked when the summary took its call, so it stays.
    #[tokio::test(start_paused = true)]
    async fn a_compaction_held_back_spares_what_worked_then() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.push(calling(TASK_CALL));
        rig.push(result_of(TASK_CALL));
        let task = subagent(TASK_CALL, None, Some(HELPER));
        rig.tell(tool_done(INNER_CALL), Some(&task));
        rig.settle().await;

        rig.cutting = true;
        rig.summarize(TITLE);
        work_as(&mut rig, &task, INNER_CALL);
        rig.cutting = false;
        rig.say(AgentEvent::RewindMissed);

        let stored = rig.stored().await;
        assert_eq!(texts(&stored), [TITLE]);
        assert_eq!(subagent_ids(&stored), [TASK_CALL]);
        assert!(stored.subagent_messages().contains_key(TASK_CALL));
        assert_eq!(sorted_outputs(&stored), [INNER_CALL]);
    }

    /// What takes turns out of a session.
    #[derive(Clone, Copy)]
    enum Cut {
        Summary,
        Rewind,
        /// With a new turn as long as the one it cut.
        RewindAndGoOn,
    }

    /// The turns before a cut can be too young to have gone to the writer, or
    /// wait there for the disk, and then the next snapshot takes their place.
    #[test_case(false, &[Cut::Summary] ; "a_summary")]
    #[test_case(false, &[Cut::Rewind] ; "a_rewind")]
    #[test_case(false, &[Cut::RewindAndGoOn] ; "a_rewind_and_a_new_turn")]
    #[test_case(true, &[Cut::Summary] ; "a_summary_on_a_slow_disk")]
    #[test_case(true, &[Cut::Rewind] ; "a_rewind_on_a_slow_disk")]
    #[test_case(true, &[Cut::RewindAndGoOn] ; "a_rewind_and_a_new_turn_on_a_slow_disk")]
    #[test_case(true, &[Cut::RewindAndGoOn, Cut::Summary, Cut::Rewind] ; "one_after_the_other_on_a_slow_disk")]
    #[tokio::test(start_paused = true)]
    async fn the_archive_has_all_a_cut_dropped(is_slow: bool, cuts: &[Cut]) {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        rig.settle().await;
        if is_slow {
            stall(&rig.writer, &rig.dir, SLOW_FLUSH).await;
        }
        let mut dropped = Vec::new();
        for (nth, cut) in cuts.iter().enumerate() {
            let before = rig.last_id();
            let [task, call] = [TASK_CALL, INNER_CALL].map(|id| format!("{id}-{nth}"));
            rig.push(calling(&task));
            rig.push(result_of(&task));
            work_as(&mut rig, &subagent(&task, None, Some(HELPER)), &call);
            match cut {
                Cut::Summary => {
                    // The agent is ahead of what it tells, the bill included.
                    rig.history.replace(vec![Message::user(TITLE.into())]);
                    rig.say(turn_complete(HELPER));
                    rig.hear();
                }
                Cut::Rewind | Cut::RewindAndGoOn => rig.rewind(Some(&before)),
            }
            if matches!(cut, Cut::RewindAndGoOn) {
                rig.prompt(&format!("{SECOND_PROMPT}-{nth}"));
                rig.answered();
            }
            dropped.push((task, call));
        }

        let stored = rig.stored().await;
        assert_eq!(stored.messages(), rig.history.as_slice());
        assert!(stored.subagents().is_empty());
        let archived = rig.archived();
        for (task, call) in dropped {
            let has_all = |old: &StoredSession| {
                old.messages()
                    .iter()
                    .flat_map(tool_use_ids)
                    .any(|id| id == task)
                    && subagent_ids(old).contains(&task.as_str())
                    && old.subagent_messages().contains_key(&task)
                    && old.tool_outputs().contains_key(&call)
            };
            assert!(archived.iter().any(has_all), "{NOT_ARCHIVED}: {task}");
        }
        for old in &archived {
            assert_eq!(rows_of(old), old.token_usage, "{ONE_BILL}");
        }
    }

    /// A task goes with the `batch` above the one that ran it, and no sooner.
    #[test_case(true ; "behind_the_batch")]
    #[test_case(false ; "over_the_batch")]
    #[tokio::test(start_paused = true)]
    async fn a_cut_takes_a_task_two_levels_deep_only_with_its_batch(kept: bool) {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        let before = rig.last_id();
        rig.prompt(SECOND_PROMPT);
        rig.push(calling(TASK_CALL));
        rig.push(result_of(TASK_CALL));
        let nested = subagent(NESTED_TASK, Some(TASK_CALL), Some(HELPER));
        work_as(&mut rig, &nested, INNER_CALL);
        let deep = subagent(OTHER_TASK, Some(INNER_CALL), Some(HELPER));
        work_as(&mut rig, &deep, CALL);
        let behind = rig.last_id();
        rig.prompt(OBSERVATION);
        rig.answered();
        rig.end();

        let stored = rig.stored().await;
        let owners = stored.subagents().iter().map(|task| &task.parent_call);
        let owners: Vec<Option<&str>> = owners.map(Option::as_deref).collect();
        assert_eq!(owners, [Some(TASK_CALL), Some(INNER_CALL)]);

        rig.rewind(Some(if kept { &behind } else { &before }));
        let stored = rig.stored().await;
        let (outputs, tasks): (&[_], &[_]) = match kept {
            true => (&[CALL, INNER_CALL], &[NESTED_TASK, OTHER_TASK]),
            false => (&[], &[]),
        };
        assert_eq!(sorted_outputs(&stored), outputs);
        assert_eq!(subagent_ids(&stored), tasks);
        assert_eq!(stored.subagent_messages().len(), tasks.len());
    }

    /// A cut keeps the task a plugin runs beside the chat, and the one an older
    /// build stored without its owner, which may well be in what the cut left. So
    /// does a compaction with the second, but it takes the first.
    #[test_case(true, &[OTHER_TASK, NESTED_TASK], &[CALL, INNER_CALL] ; "a_rewind")]
    #[test_case(false, &[NESTED_TASK], &[INNER_CALL] ; "a_compaction")]
    #[tokio::test(start_paused = true)]
    async fn the_tasks_no_call_is_known_of_are_spared(
        is_cut: bool,
        kept: &[&str],
        outputs: &[&str],
    ) {
        let mut stored = stored_as_a_tab();
        let tasks = [
            (OTHER_TASK, Some(HELPER), CALL),
            (NESTED_TASK, None, INNER_CALL),
        ];
        for (id, _, call) in tasks {
            stored.set_subagent_messages(id.into(), vec![calling(call)], tool_use_ids);
            stored.insert_tool_output(call.into(), output());
        }
        let subagents = tasks.map(|(id, plugin, _)| StoredSubagent {
            tool_use_id: id.into(),
            name: HELPER.into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: plugin.map(Arc::from),
            parent_call: None,
            cost: None,
            started_at: None,
            ended_at: None,
        });
        stored.set_subagents(subagents.to_vec());
        let mut rig = reopened(Keep::Headless, stored);
        let before = rig.last_id();
        rig.prompt(SECOND_PROMPT);
        rig.answered();
        rig.end();
        match is_cut {
            true => rig.rewind(Some(&before)),
            false => rig.summarize(DRAFT),
        }

        let stored = rig.stored().await;
        assert_eq!(subagent_ids(&stored), kept);
        assert_eq!(stored.subagent_messages().len(), kept.len());
        assert_eq!(sorted_outputs(&stored), outputs);
    }

    /// A hard link keeps the inode of the first write, which a rewrite would
    /// leave behind.
    #[tokio::test(start_paused = true)]
    async fn what_only_grew_is_appended() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        rig.settle().await;
        let linked = rig.dir.path().join(LINKED_LOG);
        std::fs::hard_link(rig.log(), &linked).unwrap();
        let first = std::fs::read(&linked).unwrap();

        rig.push(calling(CALL));
        rig.say(tool_done(CALL));
        rig.settle().await;
        rig.say(turn_complete(MODEL_ID));
        rig.settle().await;

        let grown = std::fs::read(&linked).unwrap();
        assert!(
            grown.len() > first.len() && grown.starts_with(&first),
            "{APPENDED}"
        );
        assert_eq!(grown, std::fs::read(rig.log()).unwrap(), "{APPENDED}");
    }

    /// Hundreds of events in one instant, then one write now and one a gap
    /// later. In a tab a receipt or a setting alone waits longer.
    #[test_case(Keep::Headless ; "headless")]
    #[test_case(Keep::Tab ; "tab")]
    #[tokio::test(start_paused = true)]
    async fn a_burst_costs_one_write_and_the_rest_waits_its_turn(keep: Keep) {
        let mut rig = rig(keep);
        rig.prompt(PROMPT);
        rig.answered();
        rig.settle().await;
        let before = writes(&rig.log());
        for nth in 0..BURST {
            rig.push(calling(&format!("{CALL}-{nth}")));
            rig.say(tool_done(&format!("{CALL}-{nth}")));
        }
        assert!(rig.recorder.deadline().is_some(), "{HELD}");
        rig.settle().await;
        assert_eq!(rig.load().tool_outputs().len(), BURST);
        assert_eq!(writes(&rig.log()), before + 1, "{ONE_WRITE}");

        rig.mailbox.track(TASK_CALL);
        rig.recorder.checkpoint(&rig.view, false);
        sleep(TAB_CONTENT_GAP).await;
        rig.recorder.checkpoint(&rig.view, false);
        rig.writer.flush().await;
        assert_eq!(writes(&rig.log()), before + 1, "{ONE_WRITE}");
        let pending = rig.stored().await.meta.pending_background;
        assert_eq!(pending, [TASK_CALL], "{HELD}");
    }

    /// Decision 36 promises this for a disk that keeps up. The file is read at
    /// any moment, as a crash leaves it, and nothing is flushed for it.
    #[test_case(Keep::Headless, GAP ; "headless")]
    #[test_case(Keep::Tab, TAB_CONTENT_GAP ; "tab")]
    #[tokio::test(start_paused = true)]
    async fn a_crash_loses_no_more_than_the_gap(keep: Keep, gap: Duration) {
        const PIECES: u32 = 7;
        let mut rig = rig(keep);
        rig.prompt(PROMPT);
        rig.answered();
        rig.written().await;
        let mut said = Vec::new();
        for nth in 0..BURST {
            let id = format!("{CALL}-{nth}");
            rig.push(calling(&id));
            rig.say(tool_done(&id));
            said.push((Instant::now(), id));
            rig.pass(gap / PIECES).await;

            let stored = rig.load();
            let owed = said.iter().filter(|(at, _)| at.elapsed() >= gap);
            for (_, id) in owed {
                assert!(stored.tool_outputs().contains_key(id), "{LOST_TOO_MUCH}");
                let mut calls = stored.messages().iter().flat_map(tool_use_ids);
                assert!(calls.any(|call| call == *id), "{LOST_TOO_MUCH}");
            }
        }
    }

    #[test_case(Keep::Headless ; "headless")]
    #[test_case(Keep::Tab ; "tab")]
    #[tokio::test(start_paused = true)]
    async fn a_crash_loses_a_second_of_meta(keep: Keep) {
        let mut rig = rig(keep);
        rig.prompt(PROMPT);
        rig.answered();
        rig.written().await;

        rig.mailbox.track(TASK_CALL);
        rig.recorder.checkpoint(&rig.view, false);
        rig.pass(GAP).await;

        let pending = rig.load().meta.pending_background;
        assert_eq!(pending, [TASK_CALL], "{LOST_TOO_MUCH}");
    }

    /// Whoever waits for a run to end may look at its file next, or kill the
    /// process. A summary drops what was said before it, so that goes out as it
    /// starts.
    #[test_case(done() ; "done")]
    #[test_case(failed() ; "failed")]
    #[test_case(AgentEvent::CompactionStarted ; "a_summary_starts")]
    #[tokio::test(start_paused = true)]
    async fn the_end_of_a_run_is_written_at_once(end: AgentEvent) {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        rig.push(calling(CALL));
        assert!(rig.recorder.deadline().is_some(), "{HELD}");
        let started = Instant::now();
        rig.say(end);
        rig.written().await;

        assert_eq!(started.elapsed(), Duration::ZERO, "{CUT_OR_END_WAITS}");
        assert!(rig.recorder.deadline().is_none(), "{CUT_OR_END_WAITS}");
        assert_eq!(rig.load().messages(), rig.history.as_slice());
    }

    #[tokio::test(start_paused = true)]
    async fn a_rewind_is_written_at_once() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        rig.written().await;
        let through = rig.last_id();
        rig.push(calling(CALL));
        let started = Instant::now();
        rig.rewind(Some(&through));
        rig.written().await;

        assert_eq!(started.elapsed(), Duration::ZERO, "{CUT_OR_END_WAITS}");
        assert_eq!(rig.load().messages(), rig.history.as_slice());
    }

    /// The agent skips a rewind to a message a compaction dropped, and what the
    /// compaction left while the rewind was on its way is still the end of a run.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_ends_beside_a_rewind_is_written_after_it() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        rig.cutting = true;
        rig.push(calling(CALL));
        rig.end();
        rig.cutting = false;
        rig.say(AgentEvent::RewindMissed);
        rig.written().await;

        assert_eq!(
            rig.load().messages(),
            rig.history.as_slice(),
            "{CUT_OR_END_WAITS}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_taken_back_leaves_nothing_behind() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        rig.push(calling(CALL));
        assert!(rig.recorder.deadline().is_some(), "{HELD}");

        let Taken { session, .. } = rig.recorder.take().unwrap();
        rig.written().await;
        assert_eq!(rig.load().messages(), session.messages(), "{TAKEN_LATE}");
        assert_eq!(session.messages(), rig.history.as_slice(), "{TAKEN_LATE}");
    }

    /// A process that dies with work out leaves only the meta to say so. An
    /// answer a run took is owed until the transcript on disk has it.
    #[tokio::test(start_paused = true)]
    async fn a_receipt_is_owed_until_the_transcript_answers_it() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.mailbox.track(TASK_CALL);
        rig.answered();
        assert_eq!(rig.stored().await.meta.pending_background, [TASK_CALL]);

        let notice = BackgroundNotice {
            markdown: false,
            text: OBSERVATION.into(),
            display: None,
            wake: true,
            end: TaskEnd::Finished,
        };
        rig.mailbox.settle(TASK_CALL, Some(notice));
        let taken = rig.mailbox.drain();
        rig.end();
        let pending = rig.stored().await.meta.pending_background;
        assert_eq!(pending, [TASK_CALL], "{OWED}");

        for notice in taken {
            rig.push(notice);
        }
        let stored = rig.stored().await;
        assert!(stored.meta.pending_background.is_empty(), "{OWED}");
        assert!(stored.messages().last().unwrap().settles().is_some());
    }

    /// Work moved off the last run keeps paying, and a session a plugin opened
    /// by the chat's id bills apart from every run. The file has it all, once,
    /// and a resume adds to that.
    #[tokio::test(start_paused = true)]
    async fn late_and_apart_spend_is_stored_once_and_resumed() {
        let mut rig = rig(Keep::Headless);
        for opened in 1..=2 {
            rig.prompt(PROMPT);
            rig.answered();
            rig.end();
            let moved = RunLedger::child(&rig.spend.runs);
            RunLedger::child(&rig.spend.apart).add(usage(), None, None);
            moved.add(usage(), None, None);
            rig = rig.restart(Keep::Headless).await;
            assert_eq!(rig.load().token_usage.input, opened * 2 * INPUT_TOKENS);
        }
    }

    /// Older builds stored the bill of a headless session with no breakdown, or
    /// a breakdown with no price. The next turn on the model lands in the same
    /// row, which then says what both cost.
    #[test_case(false ; "no_breakdown")]
    #[test_case(true ; "no_price")]
    #[tokio::test(start_paused = true)]
    async fn a_resume_keeps_what_the_session_cost_before(broken_down: bool) {
        let mut stored = StoredSession::new(MODEL, CWD);
        stored.push_message(named(PROMPT, Message::user(PROMPT.into())));
        stored.token_usage = usage();
        if broken_down {
            stored.add_model_usage(MODEL_ID, PROVIDER, usage().billed(None));
        }
        let mut rig = reopened(Keep::Headless, stored);
        rig.prompt(SECOND_PROMPT);
        rig.say(turn_complete(MODEL_ID));
        rig.answered();

        let stored = rig.stored().await;
        assert_eq!(stored.usage_by_spec().len(), 1, "{EARLIER_COST}");
        let row = stored.usage_by_spec()[MODEL];
        assert_eq!(row.input, 2 * INPUT_TOKENS, "{EARLIER_COST}");
        assert_eq!(row.cost, Some(LIST_COST + COST), "{EARLIER_COST}");
        assert_eq!(stored.token_usage.input, 2 * INPUT_TOKENS, "{EARLIER_COST}");
    }

    fn rows_of(session: &StoredSession) -> TokenUsage {
        let mut rows = TokenUsage::default();
        for row in session.usage_by_spec().values() {
            rows += (*row).into();
        }
        rows
    }

    /// A tab wrote the rows, and an older build's `-p -c` only the bill it ran up
    /// after that. What no row has goes to the model the file names, whichever
    /// one goes on, and no later open finds it missing again.
    #[test_case(MODEL ; "on_the_model_it_was_stored_on")]
    #[test_case(CURATED_MODEL ; "on_another_model")]
    #[tokio::test(start_paused = true)]
    async fn a_bill_beyond_its_breakdown_gets_a_row_once(stored_on: &str) {
        let mut stored = StoredSession::new(stored_on, CWD);
        stored.push_message(named(PROMPT, Message::user(PROMPT.into())));
        let (provider, model) = stored_on.split_once('/').unwrap();
        stored.add_model_usage(model, provider, usage().billed(Some(COST)));
        stored.token_usage = usage();
        stored.token_usage += usage();
        let mut rig = reopened(Keep::Headless, stored);
        let row = rig.recorder.session().unwrap().usage_by_spec()[stored_on];
        assert_eq!(row.input, 2 * INPUT_TOKENS, "{ONE_BILL}");
        assert!(row.cost.is_some_and(|cost| cost > COST), "{ONE_BILL}");

        for turns in 1..=2 {
            rig.prompt(&format!("{SECOND_PROMPT} {turns}"));
            rig.say(turn_complete(HELPER));
            rig.answered();
            let stored = rig.stored().await;
            assert_eq!(stored.usage_by_spec()[stored_on], row, "{ONE_BILL}");
            assert_eq!(stored.token_usage.input, (2 + turns) * INPUT_TOKENS);
            assert_eq!(rows_of(&stored), stored.token_usage, "{ONE_BILL}");
            rig = rig.restart(Keep::Headless).await;
        }
    }

    /// The reader stops as the session closes, and what is cut after that has
    /// paid for a turn nobody hears of.
    #[tokio::test(start_paused = true)]
    async fn a_turn_nobody_heard_of_is_billed_at_the_close() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        RunLedger::child(&rig.spend.runs).add(usage(), Some(COST), None);
        rig.say(turn_complete(HELPER));
        RunLedger::child(&rig.spend.runs).add(usage(), Some(COST), None);

        for _ in 0..2 {
            rig = rig.restart(Keep::Headless).await;
            let stored = rig.load();
            let row = stored.usage_by_spec()[MODEL];
            assert_eq!((row.input, row.cost), (INPUT_TOKENS, Some(COST)));
            assert_eq!(stored.token_usage.input, 2 * INPUT_TOKENS, "{ONE_BILL}");
            assert_eq!(rows_of(&stored), stored.token_usage, "{ONE_BILL}");
        }
    }

    /// The price of a model only the catalog knows comes after the open, and a
    /// turn on that model can come before it.
    #[tokio::test(start_paused = true)]
    async fn a_price_that_comes_late_joins_what_the_turns_paid() {
        let mut stored = StoredSession::new(OTHER_MODEL, CWD);
        stored.push_message(named(PROMPT, Message::user(PROMPT.into())));
        stored.token_usage = usage();
        let mut rig = reopened(Keep::Headless, stored);
        assert_eq!(rig.unpriced, [(OTHER_MODEL.to_owned(), usage())]);
        let before = std::fs::read(rig.log()).unwrap();

        let priced = [(OTHER_MODEL.to_owned(), LIST_COST)];
        rig.recorder.price(&priced);
        rig.recorder.checkpoint(&rig.view, false);
        rig.settle().await;
        assert_eq!(std::fs::read(rig.log()).unwrap(), before, "{UNTOUCHED}");

        rig.prompt(SECOND_PROMPT);
        let (provider, model) = OTHER_MODEL.split_once('/').unwrap();
        let mut turn = turn_complete(model);
        if let AgentEvent::TurnComplete(turn) = &mut turn {
            turn.provider = Arc::from(provider);
        }
        rig.say(turn);
        rig.recorder.price(&priced);
        let row = rig.stored().await.usage_by_spec()[OTHER_MODEL];
        assert_eq!(row.cost, Some(2.0 * LIST_COST + COST), "{EARLIER_COST}");
    }

    /// The ledger has a turn before its event comes. A crash in between would
    /// leave a bill no model of the file accounts for, and no resume mends that.
    #[tokio::test(start_paused = true)]
    async fn the_bill_never_runs_ahead_of_its_breakdown() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        RunLedger::child(&rig.spend.runs).add(usage(), Some(COST), None);
        rig.push(calling(CALL));
        let stored = rig.stored().await;
        assert_eq!(stored.token_usage, TokenUsage::default(), "{ONE_BILL}");
        assert!(stored.usage_by_spec().is_empty(), "{ONE_BILL}");

        rig.say(turn_complete(MODEL_ID));
        let stored = rig.stored().await;
        assert_eq!(stored.token_usage, usage(), "{ONE_BILL}");
        assert_eq!(stored.usage_by_spec()[MODEL].input, INPUT_TOKENS);
    }

    fn stored_as_a_tab() -> StoredSession {
        let mut stored = StoredSession::new(MODEL, CWD);
        stored.push_message(named(PROMPT, Message::user(PROMPT.into())));
        stored.set_title(TITLE.into());
        stored.meta = SessionMeta {
            plan_path: Some(PLAN.into()),
            plan_written: true,
            input_draft: Some(DRAFT.into()),
            queued_messages: vec![SECOND_PROMPT.into()],
            session_rules: vec![StoredRule {
                tool: TOOL.into(),
                scope: None,
                effect: StoredEffect::Allow,
            }],
            yolo: Some(true),
            ..stored.meta
        };
        stored
    }

    /// A headless host loads none of these, so all of them stay as the tab that
    /// wrote the session left them, whatever a client sets. A title and a folder
    /// need no loading.
    #[tokio::test(start_paused = true)]
    async fn a_headless_host_keeps_what_it_never_loads() {
        let before = stored_as_a_tab();
        let mut rig = reopened(Keep::Headless, before.clone());
        rig.recorder.hand_over([queued(OTHER_TASK)]);
        rig.prompt(OTHER_TASK);
        rig.answered();
        rig.end();

        rig.recorder.set_title(OBSERVATION.into());
        rig.recorder.set_cwd(OTHER_CWD.into());
        rig.draft(OBSERVATION, None);
        rig.publish(SessionEvent::PlanFile {
            path: None,
            shown: false,
            content: None,
        });
        rig.recorder.checkpoint(&rig.view, false);

        let stored = rig.stored().await;
        assert_eq!((&*stored.title, &*stored.cwd), (OBSERVATION, OTHER_CWD));
        assert_eq!(texts(&stored), [PROMPT, OTHER_TASK]);
        let kept = SessionMeta {
            queued_messages: before.meta.queued_messages,
            session_rules: before.meta.session_rules,
            yolo: before.meta.yolo,
            plan_path: before.meta.plan_path,
            plan_written: before.meta.plan_written,
            input_draft: before.meta.input_draft,
            ..stored.meta.clone()
        };
        assert_eq!(stored.meta, kept, "{LOADED_KEPT}");
    }

    /// The queue as loaded stays until the host queues something, since its
    /// tab sends those prompts again only once it is up.
    #[tokio::test(start_paused = true)]
    async fn a_tab_stores_its_rules_its_yolo_and_its_queue() {
        let mut rig = reopened(Keep::Tab, stored_as_a_tab());
        rig.permissions.set_session_yolo(Some(false));
        rig.permissions.load_session_rules(vec![PermissionRule {
            tool: ToolKey::native(CALL),
            scope: None,
            effect: Effect::Deny,
        }]);
        rig.recorder.checkpoint(&rig.view, false);
        let meta = rig.stored().await.meta;
        assert_eq!(meta.yolo, Some(false));
        let [rule] = &meta.session_rules[..] else {
            panic!("{:?}", meta.session_rules);
        };
        assert_eq!(
            (rule.tool.as_str(), rule.effect),
            (CALL, StoredEffect::Deny)
        );
        assert_eq!(meta.queued_messages, [SECOND_PROMPT], "{LOADED_KEPT}");

        rig.publish(SessionEvent::Queue {
            items: vec![queued(OTHER_TASK)],
        });
        rig.recorder.checkpoint(&rig.view, false);
        assert_eq!(rig.stored().await.meta.queued_messages, [OTHER_TASK]);
        rig.publish(SessionEvent::Queue { items: Vec::new() });
        rig.recorder.checkpoint(&rig.view, false);
        assert!(rig.stored().await.meta.queued_messages.is_empty());
    }

    /// What a client set comes back with the next open. The title is no longer
    /// the one of the first prompt, and the folder is not the one it opened in.
    #[tokio::test(start_paused = true)]
    async fn a_tab_stores_what_its_client_set() {
        let mut rig = rig(Keep::Tab);
        rig.recorder.set_title(TITLE.into());
        rig.recorder.set_cwd(OTHER_CWD.into());
        rig.draft(DRAFT, Some(DraftWriters::Agent));
        rig.publish(SessionEvent::PlanFile {
            path: Some(PLAN.into()),
            shown: true,
            content: None,
        });
        rig.prompt(PROMPT);

        rig = rig.restart(Keep::Tab).await;
        let stored = rig.load();
        assert_eq!((&*stored.title, &*stored.cwd), (TITLE, OTHER_CWD));
        assert_eq!(rig.view.draft, DRAFT);
        assert_eq!(rig.view.draft_writers, Some(DraftWriters::Agent));
        let plan = rig.view.plan_file.clone().unwrap();
        assert_eq!((plan.path, plan.shown), (PLAN.into(), true));

        rig.draft("", Some(DraftWriters::Agent));
        rig.publish(SessionEvent::PlanFile {
            path: None,
            shown: false,
            content: None,
        });
        rig.recorder.checkpoint(&rig.view, false);
        let meta = rig.stored().await.meta;
        assert_eq!((meta.input_draft, meta.input_draft_writers), (None, None));
        assert_eq!((meta.plan_path, meta.plan_written), (None, false));
    }

    /// The mode says it alone, and a build keeps the plan it was given.
    #[tokio::test(start_paused = true)]
    async fn a_tab_stores_the_plan_file_its_mode_names() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.configure(config(MODEL, plan()));
        rig.recorder.checkpoint(&rig.view, false);
        assert_eq!(rig.stored().await.meta.plan_path.as_deref(), Some(PLAN));

        rig.configure(config(MODEL, Mode::Build));
        rig.recorder.checkpoint(&rig.view, false);
        let meta = rig.stored().await.meta;
        assert_eq!(meta.plan_path.as_deref(), Some(PLAN));
        assert_eq!(meta.mode, Some(StoredMode::Build));
    }

    /// The writes of other sessions keep a slow disk busy, and the rest it gets
    /// from them would hold a tab back for up to half a minute.
    #[tokio::test(start_paused = true)]
    async fn a_tab_writes_through_the_rest_of_a_slow_disk() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.written().await;
        stall(&rig.writer, &rig.dir, SLOW_FLUSH).await;

        rig.answered();
        rig.written().await;
        assert_eq!(rig.load().messages(), rig.history.as_slice(), "{NO_REST}");
    }

    fn prompt_of(input: PromptInput) -> QueuedWork {
        QueuedWork::Prompt {
            input,
            mode: Mode::Build,
            workflow: false,
            command: None,
        }
    }

    fn queued(id: &str) -> QueueItem {
        QueueItem {
            id: QueueItemId(id.into()),
            by: None,
            work: prompt_of(PromptInput {
                text: id.into(),
                images: Vec::new(),
            }),
            steer: false,
        }
    }

    /// From the moment it is queued until its run ended, whichever of the
    /// queue, the hand-over and the transcript moves first.
    #[tokio::test(start_paused = true)]
    async fn a_prompt_is_in_the_queue_or_in_the_transcript() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.answered();
        rig.end();
        let check = async |rig: &mut Rig, landed: bool| {
            rig.recorder.checkpoint(&rig.view, false);
            let stored = rig.stored().await;
            let in_transcript = texts(&stored).contains(&SECOND_PROMPT);
            let in_queue = stored.meta.queued_messages == [SECOND_PROMPT];
            assert_eq!((in_transcript, in_queue), (landed, !landed), "{ONCE}");
        };

        rig.publish(SessionEvent::Queue {
            items: vec![queued(SECOND_PROMPT)],
        });
        check(&mut rig, false).await;
        rig.recorder.hand_over([queued(SECOND_PROMPT)]);
        rig.publish(SessionEvent::Queue { items: Vec::new() });
        check(&mut rig, false).await;
        rig.start();
        check(&mut rig, false).await;
        // The transcript runs ahead of its events.
        let prompt = Message::user(SECOND_PROMPT.into());
        rig.history.push(named(SECOND_PROMPT, prompt));
        check(&mut rig, true).await;
        rig.hear();
        rig.end();
        check(&mut rig, true).await;
    }

    #[test_case(Vec::new() ; "a_wake")]
    #[test_case(vec![Image { media_type: ImageMediaType::Png, data: IMAGE_DATA.into() }] ; "images_alone")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_without_a_text_is_not_stored(images: Vec<Image>) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        let mut untyped = queued("");
        let text = String::new();
        untyped.work = prompt_of(PromptInput { text, images });
        rig.publish(SessionEvent::Queue {
            items: vec![untyped.clone()],
        });
        rig.recorder.checkpoint(&rig.view, false);
        rig.recorder.hand_over([untyped]);
        assert!(rig.stored().await.meta.queued_messages.is_empty());
    }

    /// The file keeps the transcript from before while a rewind is on its way, so
    /// it also keeps the prompts that are not in there yet.
    #[test_case(true ; "the_rewind_cuts_it")]
    #[test_case(false ; "the_rewind_misses")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_of_a_run_that_ends_beside_a_rewind_is_kept_once(is_cut: bool) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.answered();
        rig.end();
        let through = rig.last_id();
        rig.settle().await;

        rig.cutting = true;
        rig.recorder.hand_over([queued(SECOND_PROMPT)]);
        rig.prompt(SECOND_PROMPT);
        rig.end();
        let stored = rig.stored().await;
        assert!(!texts(&stored).contains(&SECOND_PROMPT));
        assert_eq!(stored.meta.queued_messages, [SECOND_PROMPT], "{ONCE}");

        match is_cut {
            true => rig.rewind(Some(&through)),
            false => {
                rig.cutting = false;
                rig.say(AgentEvent::RewindMissed);
            }
        }
        let stored = rig.stored().await;
        assert_eq!(texts(&stored).contains(&SECOND_PROMPT), !is_cut);
        assert!(stored.meta.queued_messages.is_empty(), "{ONCE}");
    }

    /// A compaction a plugin asked for goes ahead of a prompt the agent has already.
    /// Its end is not the prompt's, which a close right then would lose.
    #[tokio::test(start_paused = true)]
    async fn a_prompt_waits_out_the_end_of_the_run_ahead_of_it() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.answered();
        rig.recorder.hand_over([queued(SECOND_PROMPT)]);
        rig.waiting = vec![queued(SECOND_PROMPT).id];
        rig.end();
        let queue = rig.stored().await.meta.queued_messages.clone();
        assert_eq!(queue, [SECOND_PROMPT], "{ONCE}");

        rig.waiting.clear();
        rig.start();
        rig.end();
        assert!(rig.stored().await.meta.queued_messages.is_empty(), "{ONCE}");
    }

    /// While a cut is on its way the session stands still, or the cut would
    /// pass for a compaction. What a cut call still does in the background, a
    /// session a plugin opened under it included, no longer belongs here, but
    /// what it spends does.
    #[tokio::test(start_paused = true)]
    async fn a_rewind_takes_what_hung_off_the_turns_it_cut() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.push(calling(CALL));
        rig.push(result_of(CALL));
        rig.say(tool_done(CALL));
        let other = subagent(OTHER_TASK, None, Some(HELPER));
        work_as(&mut rig, &other, MODEL_ID);
        rig.end();
        let through = rig.history.as_slice().last().unwrap().message_id.clone();
        rig.settle().await;

        rig.prompt(SECOND_PROMPT);
        rig.push(calling(TASK_CALL));
        rig.say(tool_done(TASK_CALL));
        let task = subagent(TASK_CALL, None, Some(HELPER));
        let nested = subagent(NESTED_TASK, Some(TASK_CALL), Some(HELPER));
        for moved in [CALL, TASK_CALL] {
            rig.mailbox.track(moved);
        }
        rig.tell(tool_done(INNER_CALL), Some(&task));
        rig.tell(AgentEvent::SubagentOpened, Some(&nested));
        rig.settle().await;
        rig.rewind(through.as_deref());

        for cut in [&task, &nested] {
            work_as(&mut rig, cut, INNER_CALL);
        }
        let stored = rig.stored().await;
        assert_eq!(texts(&stored), [PROMPT]);
        assert_eq!(stored.meta.pending_background, [CALL], "{CUT_CAME_BACK}");
        assert_eq!(sorted_outputs(&stored), [MODEL_ID, CALL], "{CUT_CAME_BACK}");
        assert_eq!(subagent_ids(&stored), [OTHER_TASK], "{CUT_CAME_BACK}");
        let transcripts: Vec<&String> = stored.subagent_messages().keys().collect();
        assert_eq!(transcripts, [OTHER_TASK], "{CUT_CAME_BACK}");
        let spent = stored.usage_by_spec()[&format!("{PROVIDER}/{HELPER}")];
        assert_eq!(spent.input, 3 * INPUT_TOKENS);
        let windows = StoredSession::archive_windows(rig.id, &rig.dir);
        assert!(
            windows
                .iter()
                .all(|window| window.sealed_by == SealedBy::Rewind),
            "{NOT_A_REWIND}: {windows:?}"
        );
        assert!(!windows.is_empty(), "{NOT_A_REWIND}");
    }

    /// When the host hears of a summary and of the rewinds to nothing after it.
    #[derive(Clone, Copy, PartialEq)]
    enum Emptied {
        /// The summary is stored by then.
        Later,
        /// The work ended in between.
        AfterTheWork,
        /// All at once, since the rewinds were asked for as it compacted.
        AtOnce,
    }

    /// The summary names none of the calls it took, and with it gone nobody knows
    /// of them. Only the session a plugin runs beside the chat stays.
    #[test_case(Emptied::Later, 1 ; "after_the_summary")]
    #[test_case(Emptied::AfterTheWork, 1 ; "after_the_work")]
    #[test_case(Emptied::AtOnce, 1 ; "beside_the_summary")]
    #[test_case(Emptied::AtOnce, 2 ; "twice_beside_the_summary")]
    #[tokio::test(start_paused = true)]
    async fn a_rewind_to_nothing_cuts_what_only_a_summary_knew(emptied: Emptied, rewinds: usize) {
        const DEEP_CALL: &str = "toolu_deep_inner";
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        for moved in [CALL, TASK_CALL] {
            rig.push(calling(moved));
            rig.push(result_of(moved));
            rig.say(moved_call(moved));
            rig.mailbox.track(moved);
        }
        let nested = subagent(NESTED_TASK, Some(TASK_CALL), Some(HELPER));
        let deep = subagent(RUNNING_TASK, Some(INNER_CALL), Some(HELPER));
        let beside = subagent(OTHER_TASK, None, Some(HELPER));
        let work = [
            (&deep, DEEP_CALL),
            (&nested, INNER_CALL),
            (&beside, RUNNING_CALL),
        ];
        for (task, inner) in work {
            rig.tell(tool_done(inner), Some(task));
        }
        rig.settle().await;
        let finish = |rig: &mut Rig| {
            for (task, inner) in work {
                work_as(rig, task, inner);
            }
            for moved in [CALL, TASK_CALL] {
                rig.say(AgentEvent::MovedCallEnded {
                    id: moved.into(),
                    end: TaskEnd::Finished,
                    done: None,
                });
            }
        };

        rig.cutting = emptied == Emptied::AtOnce;
        rig.summarize(TITLE);
        if emptied == Emptied::AfterTheWork {
            finish(&mut rig);
        }
        rig.settle().await;
        rig.cutting = true;
        let gauge = &mut ContextGauge::restored(CONTEXT);
        for _ in 0..rewinds {
            assert!(rig.history.rewind(None, gauge));
        }
        rig.hear();
        rig.cutting = false;
        if emptied != Emptied::AfterTheWork {
            finish(&mut rig);
        }
        rig.prompt(SECOND_PROMPT);
        rig.answered();

        let stored = rig.stored().await;
        assert_eq!(texts(&stored), [SECOND_PROMPT]);
        assert_eq!(subagent_ids(&stored), [OTHER_TASK], "{CUT_CAME_BACK}");
        let transcripts: Vec<&String> = stored.subagent_messages().keys().collect();
        assert_eq!(transcripts, [OTHER_TASK], "{CUT_CAME_BACK}");
        assert_eq!(sorted_outputs(&stored), [RUNNING_CALL], "{CUT_CAME_BACK}");
        assert!(stored.meta.pending_background.is_empty(), "{CUT_CAME_BACK}");
        let spent = stored.usage_by_spec()[&format!("{PROVIDER}/{HELPER}")];
        assert_eq!(spent.input, 3 * INPUT_TOKENS, "{ONE_BILL}");
    }

    /// Only what is owed, or the notice that it is lost, names a call the last
    /// process moved and a summary took.
    #[test_case(false ; "still_owed")]
    #[test_case(true ; "told_it_is_lost")]
    #[tokio::test(start_paused = true)]
    async fn a_rewind_to_nothing_cuts_a_call_of_the_last_process(is_told: bool) {
        let mut stored = stored_as_a_tab();
        let tasks = [TASK_CALL, OTHER_TASK].map(|id| StoredSubagent {
            tool_use_id: id.into(),
            name: HELPER.into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: Some(Arc::from(HELPER)),
            parent_call: None,
            cost: None,
            started_at: None,
            ended_at: None,
        });
        stored.set_subagents(tasks.to_vec());
        stored.meta.pending_background = vec![TASK_CALL.into()];
        let mut rig = reopened(Keep::Headless, stored);
        rig.start();
        if is_told {
            for notice in rig.mailbox.drain() {
                rig.push(notice);
            }
        }
        rig.answered();
        rig.end();

        rig.rewind(None);
        rig.prompt(SECOND_PROMPT);
        rig.answered();

        let stored = rig.stored().await;
        assert_eq!(subagent_ids(&stored), [OTHER_TASK], "{CUT_CAME_BACK}");
        assert!(stored.meta.pending_background.is_empty(), "{CUT_CAME_BACK}");
    }

    /// The config of a run says what the model does, which is not what the user
    /// asked for if the model cannot do it yet. A mode switch says the config again.
    #[test_case(true ; "a_level_somebody_picked")]
    #[test_case(false ; "a_level_that_follows_the_config")]
    #[tokio::test(start_paused = true)]
    async fn a_tab_keeps_what_its_user_asked_for(explicit: bool) {
        const WISH: StoredThinking = StoredThinking::Effort {
            level: Effort::High,
        };
        let clamped = |mode| SessionConfig {
            thinking: Some(StoredThinking::Off.to_string()),
            fast: false,
            ..config(MODEL, mode)
        };
        let mut rig = rig(Keep::Tab);
        rig.configure(clamped(Mode::Build));
        rig.prompt(PROMPT);
        rig.asked(WISH, explicit);
        rig.recorder.pick_thinking(!explicit);
        rig.configure(clamped(plan()));
        rig.answered();
        rig.end();

        let meta = rig.stored().await.meta;
        assert_eq!(meta.mode, Some(StoredMode::Plan));
        assert_eq!(
            (meta.thinking, meta.thinking_explicit, meta.fast),
            (Some(WISH), explicit, true)
        );
    }

    /// The model waits again for an answer the rewind took. Another cut can be on
    /// its way, and the file must say so by then.
    #[tokio::test(start_paused = true)]
    async fn a_rewind_is_owed_the_answers_it_cut() {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.push(calling(CALL));
        rig.push(named(
            CALL,
            Message {
                receipts: vec![CALL.into()],
                ..result_of(CALL)
            },
        ));
        rig.answered();
        rig.mailbox.track(CALL);
        rig.mailbox.settle(
            CALL,
            Some(BackgroundNotice {
                markdown: false,
                text: OBSERVATION.into(),
                display: None,
                wake: true,
                end: TaskEnd::Finished,
            }),
        );
        rig.prompt(SECOND_PROMPT);
        for notice in rig.mailbox.drain() {
            rig.push(notice);
        }
        assert!(rig.stored().await.meta.pending_background.is_empty());

        rig.cutting = true;
        let gauge = &mut ContextGauge::restored(CONTEXT);
        assert!(rig.history.rewind(Some(CALL), gauge));
        rig.hear();

        let stored = rig.stored().await;
        assert_eq!(stored.messages().len(), 3);
        assert_eq!(stored.meta.pending_background, [CALL], "{OWED}");
    }

    /// The agent's cut to nothing leaves the file, so no client finds it gone
    /// before the reset. The delete after it takes the file whoever wrote it,
    /// unless a prompt queued behind the rewind stored the session again.
    #[test_case(true, false ; "written_here_goes_after_the_reset")]
    #[test_case(false, false ; "loaded_and_rewound_at_once_goes")]
    #[test_case(true, true ; "stored_again_by_a_queued_prompt_stays")]
    #[tokio::test(start_paused = true)]
    async fn a_rewind_to_nothing_deletes_only_after_the_reset(by_turn: bool, stored_again: bool) {
        let mut rig = if by_turn {
            let mut rig = rig(Keep::Headless);
            rig.prompt(PROMPT);
            rig.answered();
            rig.end();
            rig
        } else {
            reopened(Keep::Headless, stored_as_a_tab())
        };
        rig.settle().await;
        rig.rewind(None);
        rig.settle().await;
        assert!(rig.is_stored());

        if stored_again {
            rig.prompt(SECOND_PROMPT);
            rig.answered();
        }
        rig.recorder.delete_emptied();
        rig.settle().await;
        assert_eq!(rig.is_stored(), stored_again);

        rig.prompt(SECOND_PROMPT);
        rig.answered();
        rig.end();
        assert_eq!(texts(&rig.stored().await)[0], SECOND_PROMPT);
    }

    /// A reload can take the session back while its old driver still runs.
    #[tokio::test(start_paused = true)]
    async fn a_sealed_recorder_never_writes() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.settle().await;
        let before = std::fs::read(rig.log()).unwrap();

        let Taken { session, claim, .. } = rig.recorder.clone().take().expect(SEALED);
        assert_eq!(texts(&session), [PROMPT]);
        rig.prompt(SECOND_PROMPT);
        rig.rewind(None);
        rig.recorder.delete_emptied();
        rig.recorder.finish(&rig.view, true, Leaving::default());
        rig.settle().await;

        assert!(rig.recorder.take().is_none(), "{SEALED}");
        assert!(rig.recorder.session().is_none(), "{SEALED}");
        assert_eq!(std::fs::read(rig.log()).unwrap(), before, "{SEALED}");
        assert_eq!(claim.id(), rig.id);
    }

    /// A reload takes the session from whoever still has a clone, and the driver
    /// lets go of its own as the session ends.
    #[tokio::test(start_paused = true)]
    async fn a_session_that_ended_is_there_to_take_once() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.answered();
        rig.end();
        let recorder = rig.recorder.clone();
        rig.recorder.close();
        rig.writer.flush().await;
        let before = std::fs::read(rig.log()).unwrap();

        rig.prompt(SECOND_PROMPT);
        recorder.save_now();
        rig.settle().await;
        assert_eq!(std::fs::read(rig.log()).unwrap(), before, "{SEALED}");
        assert_eq!(recorder.context_size(), Some(CONTEXT));
        let kept = recorder.session().expect(TAKEN_ONCE);

        let Taken { session, claim, .. } = recorder.take().expect(TAKEN_ONCE);
        assert!(Arc::ptr_eq(&session, &kept), "{TAKEN_LATE}");
        assert_eq!(claim.id(), rig.id);
        assert!(rig.recorder.take().is_none(), "{TAKEN_ONCE}");
        assert_eq!(rig.recorder.context_size(), None, "{SEALED}");
    }

    /// One forked in memory, and one ahead of its file. Somebody opens it, only
    /// looks and closes it.
    #[test_case(false ; "it_has_no_file")]
    #[test_case(true ; "its_file_is_older")]
    #[tokio::test(start_paused = true)]
    async fn a_session_its_file_does_not_have_is_written_as_it_opens(has_older: bool) {
        let (tmp, dir) = root_dir();
        let mut stored = stored_as_a_tab();
        let claim = SessionClaim::acquire(stored.id, &dir).unwrap();
        if has_older {
            claim.persist(&stored).unwrap();
        }
        stored.push_message(named(SECOND_PROMPT, Message::user(SECOND_PROMPT.into())));
        let mut rig = rig_on(Keep::Tab, tmp, dir, claim, Some(stored.clone()), false);

        let looked_at = rig.stored().await;
        assert_eq!(looked_at.messages(), stored.messages(), "{NOT_WRITTEN}");
        let before = std::fs::read(rig.log()).unwrap();
        let rig = rig.restart(Keep::Tab).await;
        assert_eq!(std::fs::read(rig.log()).unwrap(), before, "{UNTOUCHED}");
    }

    #[derive(Clone, Copy, PartialEq)]
    enum LastWrite {
        Landed,
        Pending,
        Failed,
    }

    /// A reload opens the session from memory again, so the next recorder has to
    /// know what the last one never got to the disk.
    #[test_case(LastWrite::Landed ; "landed")]
    #[test_case(LastWrite::Pending ; "on_its_way")]
    #[test_case(LastWrite::Failed ; "failed")]
    #[tokio::test(start_paused = true)]
    async fn a_session_taken_back_says_whether_its_file_has_it(last_write: LastWrite) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.settle().await;
        let blocker = (last_write == LastWrite::Failed).then(|| sicken(&rig, Sick::Once));
        rig.answered();
        rig.recorder.close();
        if last_write != LastWrite::Pending {
            rig.writer.flush().await;
        }

        let taken = rig.recorder.take().expect(TAKEN_ONCE);
        assert_eq!(taken.is_on_disk, last_write == LastWrite::Landed);
        let Rig {
            writer, dir, _tmp, ..
        } = rig;
        let writer = Arc::into_inner(writer).unwrap();
        let _ = writer.shutdown(MAX_RETRY_DELAY).await;
        if let Some(blocker) = blocker {
            std::fs::remove_dir(blocker).unwrap();
        }
        let Taken {
            session,
            claim,
            is_on_disk,
        } = taken;
        let stored = StoredSession::clone(&session);
        let mut rig = rig_on(Keep::Tab, _tmp, dir, claim, Some(stored), is_on_disk);
        let looked_at = rig.stored().await;
        assert_eq!(looked_at.messages(), session.messages(), "{NOT_WRITTEN}");
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Until {
        Open,
        Closed,
        Taken,
    }

    #[test_case(Until::Open ; "open")]
    #[test_case(Until::Closed ; "closed")]
    #[test_case(Until::Taken ; "taken")]
    #[tokio::test(start_paused = true)]
    async fn a_deleted_session_stays_deleted(until: Until) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.settle().await;
        let taken = match until {
            Until::Open => None,
            Until::Closed => {
                rig.recorder.close();
                None
            }
            Until::Taken => rig.recorder.take(),
        };
        let (done, deleted) = oneshot::channel();
        rig.recorder.delete(move |result| {
            let _ = done.send(result.is_ok());
        });
        rig.answered();
        rig.recorder.finish(&rig.view, true, Leaving::default());
        rig.settle().await;

        let is_deleted = until != Until::Taken;
        assert_eq!(deleted.await, Ok(is_deleted), "{ANSWERED}");
        assert_eq!(rig.is_stored(), !is_deleted, "{GONE_FOR_GOOD}");
        assert_eq!(taken.is_some(), !is_deleted);
    }

    /// Who asks no driver, since that one hangs.
    #[derive(Clone, Copy)]
    enum Asked {
        SaveNow,
        Take,
        Close,
    }

    /// The agent goes on without its driver, and its prompt is in the transcript
    /// by then and in no queue any more. A cut stays for the driver to tell.
    #[test_case(Asked::SaveNow, false ; "a_quit")]
    #[test_case(Asked::Take, false ; "a_reload")]
    #[test_case(Asked::Close, false ; "a_driver_that_died")]
    #[test_case(Asked::Take, true ; "a_cut_nobody_told_of")]
    #[tokio::test(start_paused = true)]
    async fn what_a_driver_never_heard_is_saved_without_it(asked: Asked, is_cut: bool) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.answered();
        rig.end();
        rig.publish(SessionEvent::Queue {
            items: vec![queued(SECOND_PROMPT), queued(OBSERVATION)],
        });
        rig.recorder.checkpoint(&rig.view, false);
        let prompt = Message::user(SECOND_PROMPT.into());
        rig.history.push(named(SECOND_PROMPT, prompt));
        rig.mailbox.track(TASK_CALL);
        if is_cut {
            let gauge = &mut ContextGauge::restored(CONTEXT);
            assert!(rig.history.rewind(None, gauge));
        }

        match asked {
            Asked::SaveNow => rig.recorder.save_now(),
            Asked::Take => drop(rig.recorder.take()),
            Asked::Close => rig.recorder.close(),
        }
        rig.writer.flush().await;

        let stored = rig.load();
        let (said, waits, owed): (&[&str], &[&str], &[&str]) = match is_cut {
            false => (&[PROMPT, SECOND_PROMPT], &[OBSERVATION], &[TASK_CALL]),
            true => (&[PROMPT], &[SECOND_PROMPT, OBSERVATION], &[]),
        };
        assert_eq!(texts(&stored), said);
        assert_eq!(stored.meta.queued_messages, waits, "{ONCE}");
        assert_eq!(stored.meta.pending_background, owed, "{OWED}");
    }

    /// What the frontend still wants goes ahead of what the host has queued, but
    /// for what the session has already.
    #[tokio::test(start_paused = true)]
    async fn a_session_ends_with_what_its_frontend_still_wants() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        let task = subagent(TASK_CALL, None, Some(HELPER));
        work_as(&mut rig, &task, INNER_CALL);
        rig.publish(SessionEvent::Queue {
            items: vec![queued(OBSERVATION)],
        });
        let wanted = [PROMPT, SECOND_PROMPT, OBSERVATION];
        let leaving = Leaving {
            waiting: wanted.into_iter().map(queued).filter_map(waiting).collect(),
            forgotten: vec![TASK_CALL.into()],
        };
        rig.recorder.finish(&rig.view, false, leaving);

        let stored = rig.stored().await;
        let queue = &stored.meta.queued_messages;
        assert_eq!(queue, &[SECOND_PROMPT, OBSERVATION], "{ONCE}");
        assert!(stored.subagents().is_empty(), "{NOT_FORGOTTEN}");
        assert!(stored.subagent_messages().is_empty(), "{NOT_FORGOTTEN}");
        assert!(stored.tool_outputs().is_empty(), "{NOT_FORGOTTEN}");
    }

    /// Its agent can say more after its end, and an earlier process may have run
    /// it, so only the file knows of it.
    #[test_case(false ; "of_this_process")]
    #[test_case(true ; "of_the_last_process")]
    #[tokio::test(start_paused = true)]
    async fn a_forgotten_task_is_out_of_the_session(is_restored: bool) {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        for (id, inner) in [(TASK_CALL, INNER_CALL), (OTHER_TASK, CALL)] {
            work_as(&mut rig, &subagent(id, None, Some(HELPER)), inner);
        }
        rig.end();
        if is_restored {
            rig = rig.restart(Keep::Headless).await;
        }
        assert!(rig.recorder.forget(TASK_CALL));
        assert!(!rig.recorder.forget(TASK_CALL));
        rig.publish(SessionEvent::TaskForgotten {
            call: ToolCallId(TASK_CALL.into()),
            part: None,
        });
        let task = subagent(TASK_CALL, None, Some(HELPER));
        work_as(&mut rig, &task, INNER_CALL);

        let stored = rig.stored().await;
        assert_eq!(subagent_ids(&stored), [OTHER_TASK], "{NOT_FORGOTTEN}");
        assert_eq!(stored.subagent_messages().len(), 1, "{NOT_FORGOTTEN}");
        assert_eq!(sorted_outputs(&stored), [CALL], "{NOT_FORGOTTEN}");
    }

    /// How a subagent runs, seen from the turn.
    #[derive(Clone, Copy)]
    enum Runs {
        OnTheTurn,
        InAMovedCall,
        BesideTheChat,
    }

    /// A restore lists a task that names a plugin as that plugin's own.
    #[test_case(Runs::OnTheTurn, None ; "on_the_turn")]
    #[test_case(Runs::InAMovedCall, Some(HELPER) ; "in_a_moved_call")]
    #[test_case(Runs::BesideTheChat, Some(HELPER) ; "beside_the_chat")]
    #[tokio::test(start_paused = true)]
    async fn only_a_task_off_the_turn_names_its_plugin(runs: Runs, expected: Option<&str>) {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        let under = matches!(runs, Runs::InAMovedCall).then_some(TASK_CALL);
        if !matches!(runs, Runs::BesideTheChat) {
            let opened_by = under.unwrap_or(NESTED_TASK);
            rig.push(calling(opened_by));
            rig.say(AgentEvent::ToolDone(Box::new(ToolDoneEvent {
                backgrounded: under.is_some(),
                ..ToolDoneEvent::new(
                    opened_by.into(),
                    Arc::from(TOOL),
                    ToolOutput::Plain(OUTPUT.into()),
                    false,
                )
            })));
        }
        let task = subagent(NESTED_TASK, under, Some(HELPER));
        rig.tell(AgentEvent::SubagentOpened, Some(&task));
        rig.tell(AgentEvent::StreamClosed, Some(&task));

        let stored = rig.stored().await;
        let [kept] = stored.subagents() else {
            panic!("{:?}", stored.subagents());
        };
        assert_eq!(kept.plugin.as_deref(), expected);
        assert!(kept.ended_at.is_some());
    }

    #[derive(Clone, Copy)]
    enum Sick {
        /// Every byte of a write is refused.
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        Full,
        /// One write fails, the next one works.
        Once,
    }

    /// The writer starts the file over once somebody touched it, through a
    /// temp file this puts something in the way of.
    fn sicken(rig: &Rig, sick: Sick) -> std::path::PathBuf {
        let tmp = rig.log().with_extension("jsonl.tmp");
        std::fs::write(rig.log(), "").unwrap();
        match sick {
            #[cfg(unix)]
            Sick::Full => std::os::unix::fs::symlink(FULL_DISK, &tmp).unwrap(),
            #[cfg(not(unix))]
            Sick::Full => unreachable!("{FULL_DISK}"),
            Sick::Once => std::fs::create_dir(&tmp).unwrap(),
        }
        tmp
    }

    /// Nothing of what happened meanwhile is lost, and the user hears of it
    /// once, and once more as it works again.
    #[cfg_attr(target_os = "linux", test_case(Sick::Full ; "a_full_disk"))]
    #[test_case(Sick::Once ; "a_write_that_fails_once")]
    #[tokio::test(start_paused = true)]
    async fn a_failing_write_loses_nothing(sick: Sick) {
        let mut rig = rig(Keep::Headless);
        rig.prompt(PROMPT);
        rig.answered();
        rig.settle().await;

        let blocker = sicken(&rig, sick);
        let tries = match sick {
            Sick::Full => BURST,
            Sick::Once => 1,
        };
        for nth in 0..tries {
            rig.push(calling(&format!("{CALL}-{nth}")));
            rig.say(tool_done(&format!("{CALL}-{nth}")));
            rig.settle().await;
        }
        let warning = rig.warnings.recv().await.unwrap();
        assert!(warning.starts_with(SAVE_FAILED_PREFIX), "{warning}");
        assert!(rig.warnings.is_empty(), "{TOLD_ONCE}");

        match sick {
            Sick::Full => std::fs::remove_file(blocker).unwrap(),
            Sick::Once => std::fs::remove_dir(blocker).unwrap(),
        }
        // Nothing new happens and nobody asks: the write that failed is owed all
        // the same.
        sleep(MAX_RETRY_DELAY).await;
        assert_eq!(rig.warnings.recv().await.unwrap(), SAVE_RECOVERED);
        assert!(rig.warnings.is_empty(), "{TOLD_ONCE}");
        let stored = rig.load();
        assert_eq!(stored.messages(), rig.history.as_slice());
        assert_eq!(stored.tool_outputs().len(), tries);
    }

    #[tokio::test(start_paused = true)]
    async fn the_frame_goes_with_the_transcript() {
        let frame = Arc::new(StoredFrame::new(
            OBSERVATION.into(),
            CALL.into(),
            None,
            vec![json!({ "name": TOOL })],
        ));
        let mut stored = StoredSession::new(MODEL, CWD);
        stored.push_message(Message::user(PROMPT.into()));
        stored.set_frame(Some(Arc::clone(&frame)));
        let mut rig = reopened(Keep::Headless, stored);
        rig.prompt(SECOND_PROMPT);

        assert_eq!(rig.stored().await.frame(), Some(&frame));
    }
    fn fixture_id() -> MakiId {
        FIXTURE_ID.parse().unwrap()
    }

    /// The log's records as written, but for the one value every write moves.
    fn records(log: &str) -> Vec<Value> {
        log.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let mut record: Value = serde_json::from_str(line).unwrap();
                if record["t"] == META_RECORD
                    && let Some(fields) = record.as_object_mut()
                {
                    fields.remove(UPDATED_AT);
                }
                record
            })
            .collect()
    }

    fn assert_fixture_session(session: &StoredSession) {
        assert_eq!(session.title, FIXTURE_TITLE);
        assert_eq!(session.messages().len(), FIXTURE_MESSAGES);
        assert_eq!(session.messages()[0].user_text(), Some(FIXTURE_PROMPT));
        let reply = session.messages().last().unwrap();
        assert_eq!(reply.role, Role::Assistant);
        assert_eq!(reply.first_text_content(), Some(FIXTURE_REPLY));
        let meta = &session.meta;
        assert_eq!(meta.mode, Some(StoredMode::Build));
        assert_eq!(meta.context_size, FIXTURE_CONTEXT);
        assert_eq!(meta.input_draft.as_deref(), Some(FIXTURE_DRAFT));
        assert_eq!(meta.queued_messages, [FIXTURE_QUEUED]);
        assert_eq!(meta.pending_background, [FIXTURE_RECEIPT]);
        assert_eq!(meta.session_rules.len(), 1);
        let state = session.tool_outputs()[FIXTURE_CALL].state();
        assert!(state.is_some_and(|state| state[FIXTURE_ROWS] == 1));
        let transcript = &session.subagent_messages()[FIXTURE_TASK];
        assert_eq!(transcript.len(), FIXTURE_TASK_MESSAGES);
        assert_eq!(session.subagents()[0].cost, Some(FIXTURE_TASK_COST));
        let task_usage = session.usage_by_spec()[FIXTURE_TASK_MODEL];
        assert_eq!(task_usage.cost, Some(FIXTURE_TASK_COST));
    }

    /// The host takes over a session the release build wrote, first with the
    /// full rewrite a new owner starts with, then with the append of a turn
    /// whose message `History` stamped. Every record comes out as the release
    /// build wrote it, content blocks and the header's version included, and the
    /// new messages carry only what the release build writes, so the release
    /// build resumes it.
    #[test_case(RELEASE_FIXTURE, &[(FIXTURE_TASK, None)] ; "before_owners_were_stored")]
    #[test_case(NESTED_FIXTURE, &[(FIXTURE_TASK, None), (FIXTURE_NESTED_TASK, Some(FIXTURE_BATCH))] ; "with_the_owner_of_a_nested_task")]
    #[tokio::test(start_paused = true)]
    async fn a_host_written_session_resumes_in_the_release_build(
        fixture: &str,
        tasks: &[(&str, Option<&str>)],
    ) {
        let (tmp, dir) = root_dir();
        let id = fixture_id();
        let path = log_path(&dir, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, fixture).unwrap();
        let mut rig = reopen(Keep::Headless, tmp, dir, id);
        let loaded = StoredSession::load(id, &rig.dir).expect(FIXTURE_LOADS);
        assert_fixture_session(&loaded);
        let owned = loaded.subagents().iter();
        let owned = owned.map(|task| (&*task.tool_use_id, task.parent_call.as_deref()));
        assert_eq!(owned.collect::<Vec<_>>(), tasks);
        // One that reports to no host names no message, as the release build.
        let mut history = History::restored(rig.history.as_slice().to_vec());
        let opened = rig.transcript.load_full();
        for text in [PROMPT, SECOND_PROMPT] {
            history.push(Message::user(text.into()));
            // The opened transcript's epoch, so the second write is an append.
            rig.transcript.store(Arc::new(HistorySnapshot {
                messages: Arc::new(history.as_slice().to_vec()),
                ..HistorySnapshot::clone(&opened)
            }));
            rig.recorder.checkpoint(&rig.view, false);
            rig.settle().await;
        }
        assert!(rig.warnings.is_empty());

        let mut expected = records(fixture);
        let last_meta = expected.last().cloned().unwrap();
        expected.retain(|record| record["t"] != META_RECORD);
        let new = |message: &Message| {
            json!({
                "t": "msg",
                "d": {
                    "role": "user",
                    "content": [{"type": "text", "text": message.user_text()}],
                    "created_at": message.created_at,
                },
            })
        };
        let [.., first, second] = history.as_slice() else {
            unreachable!("both were pushed");
        };
        expected.extend([new(first), last_meta.clone()]);
        // The outputs and the subagents come in no order of their own.
        let rewritten = expected.len();
        let sort = |records: &mut [Value]| {
            records.sort_by_key(|record| {
                let kind = RECORD_ORDER.iter().position(|kind| record["t"] == *kind);
                (kind, record["id"].to_string(), record["sub"].to_string())
            });
        };
        sort(&mut expected);
        expected.extend([new(second), last_meta]);
        let mut written = records(&std::fs::read_to_string(&path).unwrap());
        sort(&mut written[..rewritten]);
        assert_eq!(written, expected, "{RELEASE_READS_IT}");

        let reloaded = StoredSession::load(id, &rig.dir).expect(HOST_WRITE_LOADS);
        assert_eq!(
            reloaded.messages(),
            history.as_slice(),
            "{HOST_WRITE_LOADS}"
        );
        let session = rig.recorder.session().unwrap();
        assert_eq!(reloaded.meta, session.meta, "{HOST_WRITE_LOADS}");
        assert_eq!(reloaded.subagents(), session.subagents());
        assert_eq!(reloaded.usage_by_spec(), session.usage_by_spec());
    }
}
