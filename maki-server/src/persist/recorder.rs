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
use std::collections::{HashMap, HashSet};
use std::iter;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use maki_agent::permissions::PermissionManager;
use maki_agent::session::{StoredSession, tool_use_ids};
use maki_agent::{
    AgentEvent, RunTotals, SessionMailbox, SessionSpend, SharedMessages, SubagentInfo, ToolOutput,
    owe_cut_answers,
};
use maki_protocol::{
    CommittedMessage, ConfigChange, DraftWriters, Mode, PlanFile, QueueItem, QueueItemId,
    QueuedWork, SessionConfig, SessionEvent, SessionId, SessionView, Subagent, SubagentStatus,
    ToolCallId, ToolStatus,
};
use maki_providers::{ContentBlock, Message, Model, Role, TokenUsage, add_cost, model_cost};
use maki_storage::id::MakiId;
use maki_storage::sessions::{
    HistorySnapshot, SessionClaim, SessionError, SessionMeta, StoredMode, StoredSubagent,
    StoredThinking, StoredWriters,
};
use tokio::time::Instant;
use tracing::warn;

use super::held::Held;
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
/// What is stored of why a subagent failed. That can be the whole HTML page of
/// a broken proxy, and each change of the session's meta writes it again. It is
/// as much as a tab shows.
const MAX_FAILURE_CHARS: usize = 2_000;
const CUT_MARK: &str = "...";

/// What a session keeps, by whose it is. A title and a folder a client set are
/// stored for both, and so are the draft and the prompts that wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// A tab. It is written from its first message on, with its plan file, its
    /// rules and its yolo, and as fast as the disk can.
    Tab,
    /// Any other session. It is written once a model answered, or like a tab's if
    /// its host [is lasting](Recording::is_lasting). What it does not load (the
    /// plan file, the rules, yolo) stays as it was, or the host would wipe it. Its
    /// settings are those its runs ran under.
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
    /// The host outlives its clients, who come back for a session no model answered
    /// yet. A script that failed leaves none in the list.
    pub is_lasting: bool,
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

/// What the frontend of a session knows better than its host as it leaves. It goes
/// over what the host says from then on.
#[derive(Default)]
pub struct Leaving {
    /// The box as it is left. Its last keystrokes may not have reached the host, which
    /// can also be gone by then.
    pub draft: Option<Draft>,
    /// Prompts the frontend would send again, oldest first. A rewind can take
    /// one with the run that had it, and nobody else knows of it then.
    pub waiting: Vec<Waiting>,
    /// Its other prompts that did not run yet, in case the host never gets to those
    /// sent last.
    pub sent: Vec<Waiting>,
    /// The plan file the frontend set last, or that it has none, unless its host said since
    /// that it knows.
    pub plan: Option<Option<PlanFile>>,
    /// The settings the frontend changed that its host has yet to answer.
    pub changes: Vec<ConfigChange>,
    /// What the user wants of his model. The host may be at an older wish.
    pub asked: Option<Asked>,
    /// Prompts the user took back, which a run may have been handed just then.
    pub taken_back: HashSet<QueueItemId>,
    /// The calls of the tasks the user deleted. The host may not have got to some.
    pub forgotten: Vec<String>,
}

impl Leaving {
    /// The prompts that may not have run, what runs next first: the host's as `hosted`, and
    /// each that only the frontend would send again ahead of those typed after it. Ids are
    /// minted as the user types.
    fn prompts<'a>(&'a self, hosted: impl Iterator<Item = &'a Waiting>) -> Vec<&'a Waiting> {
        let mut prompts: Vec<_> = hosted.chain(&self.sent).collect();
        for waiting in &self.waiting {
            let (id, _) = waiting;
            if prompts.iter().all(|(known, _)| known != id) {
                let next = prompts.iter().position(|(known, _)| known > id);
                prompts.insert(next.unwrap_or(prompts.len()), waiting);
            }
        }
        prompts
    }

    /// See [`Record::outdated_wish`].
    fn drop_outdated(&mut self, wish: Option<Asked>) {
        self.asked.take_if(|asked| Some(*asked) == wish);
    }

    fn model(&self) -> Option<&String> {
        self.changes.iter().find_map(|change| match change {
            ConfigChange::Model { model } => Some(model),
            _ => None,
        })
    }

    fn store(&self, meta: &mut SessionMeta) {
        if let Some(draft) = &self.draft {
            draft.store(meta);
        }
        if let Some(plan) = &self.plan {
            store_plan(meta, plan.as_ref());
        }
        if let Some(asked) = self.asked {
            asked.store(meta);
        }
        for change in &self.changes {
            match change {
                ConfigChange::Mode { mode } => meta.mode = Some(stored_mode(mode)),
                ConfigChange::Workflow { on } => meta.workflow = *on,
                ConfigChange::ContextWindow { tokens } => meta.context_window = *tokens,
                // The model is no meta. `asked` has the level and fast mode, and the
                // permissions have yolo.
                ConfigChange::Model { .. }
                | ConfigChange::Thinking { .. }
                | ConfigChange::Fast { .. }
                | ConfigChange::Yolo { .. } => {}
            }
        }
    }
}

/// The text in the input box and who else wrote it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Draft {
    pub text: String,
    pub writers: Option<StoredWriters>,
}

impl Draft {
    pub(crate) fn load(meta: &SessionMeta) -> Self {
        Self {
            text: meta.input_draft.clone().unwrap_or_default(),
            writers: meta.input_draft_writers,
        }
    }

    /// As a client said it.
    pub(crate) fn said(text: String, writers: Option<&DraftWriters>) -> Self {
        Self {
            text,
            writers: writers.map(|writers| match writers {
                DraftWriters::Agent => StoredWriters::Agent,
                DraftWriters::Unvouched => StoredWriters::Unknown,
            }),
        }
    }

    pub(crate) fn told(self) -> SessionEvent {
        SessionEvent::Draft {
            text: self.text,
            writers: self.writers.map(|writers| match writers {
                StoredWriters::Agent => DraftWriters::Agent,
                StoredWriters::Unknown => DraftWriters::Unvouched,
            }),
        }
    }

    /// A box nobody wrote in is no draft.
    pub fn store(&self, meta: &mut SessionMeta) {
        meta.input_draft = Some(&self.text).filter(|text| !text.is_empty()).cloned();
        meta.input_draft_writers = self.writers;
    }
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

impl Asked {
    fn store(self, meta: &mut SessionMeta) {
        meta.thinking = Some(self.thinking);
        meta.thinking_explicit = self.thinking_explicit;
        meta.fast = self.fast;
    }
}

/// Says whether a session still has a recorder without holding on to its claim.
#[derive(Clone)]
pub(crate) struct WeakRecorder(Weak<Mutex<State>>);

impl WeakRecorder {
    pub(crate) fn upgrade(&self) -> Option<Recorder> {
        self.0.upgrade().map(Recorder)
    }

    pub(crate) fn is_open(&self) -> bool {
        self.upgrade()
            .is_some_and(|recorder| matches!(&*lock(&recorder.0), State::Open(_)))
    }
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
/// is one sealed from the start.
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
    permissions: Arc<PermissionManager>,
    /// The prompts that may not have run. The frontend knows neither all of those a run
    /// took nor those of other clients.
    prompts: Vec<Waiting>,
    /// See [`Record::outdated_wish`].
    outdated_wish: Option<Asked>,
    /// The writer got all of it.
    is_sent: bool,
}

impl Ended {
    fn is_on_disk(&self) -> bool {
        let writer = self.writer.upgrade();
        self.is_sent && writer.is_some_and(|writer| !writer.owes(self.session.id))
    }

    /// The agent is gone and its user is not, who still names things and types.
    fn amend(&mut self, edit: impl FnOnce(&mut StoredSession)) {
        let before = self.session.revision();
        edit(Arc::make_mut(&mut self.session));
        if self.session.revision() == before {
            return;
        }
        self.is_sent = false;
        if session_has_content(&self.session)
            && let Some(writer) = self.writer.upgrade()
        {
            writer.send(Arc::clone(&self.session), self.claim.clone());
            self.is_sent = true;
        }
    }

    fn amend_meta(&mut self, edit: impl FnOnce(&mut SessionMeta)) {
        let mut meta = self.session.meta.clone();
        store_permissions(&mut meta, &self.permissions);
        edit(&mut meta);
        self.amend(|session| session.set_meta(meta));
    }

    /// The agent died a while ago, and the user may have given up on what waited.
    fn leave(&mut self, mut leaving: Leaving) {
        leaving.drop_outdated(self.outdated_wish);
        self.amend(|session| {
            for call in &leaving.forgotten {
                session.remove_subagent(call, tool_use_ids);
            }
            if let Some(model) = leaving.model() {
                session.set_model(model.clone());
            }
        });
        let messages = Arc::clone(self.session.shared_messages());
        let is_over = |id: &QueueItemId| leaving.taken_back.contains(id);
        let waiting = leaving.prompts(self.prompts.iter());
        let queue = unplaced(waiting, ids_of(&messages).collect(), is_over);
        self.amend_meta(|meta| {
            leaving.store(meta);
            meta.queued_messages = queue;
        });
    }
}

impl From<Record> for Ended {
    fn from(record: Record) -> Self {
        let prompts = record.prompts().into_iter();
        let prompts = prompts.filter(|(id, _)| !record.dropped.contains(id));
        Self {
            prompts: prompts.cloned().collect(),
            outdated_wish: record.outdated_wish(),
            is_sent: record.sent.has(&record.session),
            session: record.session,
            claim: record.claim,
            writer: record.writer,
            permissions: record.permissions,
        }
    }
}

impl State {
    /// Ends an open record with what is left to write.
    fn close(&mut self) {
        *self = match mem::take(self) {
            Self::Open(mut record) => {
                for call in mem::take(&mut record.leaving.forgotten) {
                    record.forget(&call);
                }
                record.bill_unheard();
                record.catch_up();
                record.write(false);
                Self::Closed(Ended::from(*record))
            }
            ended => ended,
        };
    }
}

/// What the frontend set in the document and the host has yet to hear of.
#[derive(Default)]
struct Ahead {
    title: Option<String>,
    cwd: Option<Moved>,
    draft: Option<Draft>,
}

struct Moved {
    to: String,
    /// The folder the host has meanwhile, and stays in if it refuses.
    from: String,
}

impl Ahead {
    fn takes_title(&mut self, title: &str) -> bool {
        self.title.take_if(|ahead| ahead == title);
        self.title.is_none()
    }

    fn takes_cwd(&mut self, cwd: &str) -> bool {
        self.cwd.take_if(|ahead| ahead.to == cwd);
        if let Some(ahead) = &mut self.cwd {
            cwd.clone_into(&mut ahead.from);
        }
        self.cwd.is_none()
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
    /// Another client set the level or fast mode since, so the config is newer.
    is_wish_outdated: bool,
    /// The run that started last, until the transcript hears of it: one that
    /// never got going leaves the session on what the last one ran under.
    starting: Option<Started>,
    /// What a run that got going since the last checkpoint runs on.
    ran: Option<Started>,
    /// The file follows the plan file of the fold. In a headless session that was only
    /// opened, the one plan mode names waits for a run, as the mode does.
    takes_plan: bool,
    /// The session gets no file before a model answered.
    needs_answer: bool,
    /// It needs one, and none answered yet.
    unborn: bool,
    /// The calls and subagents a rewind cut. What still runs of them says
    /// things that no longer belong to the session.
    cut: HashSet<String>,
    /// What ran as the agent last replaced its transcript, until that is adopted.
    /// It waits for a rewind on its way, and work that ends meanwhile was still
    /// at it when a compaction took its call.
    outlived: Vec<String>,
    /// Why the subagents of this process failed, by the call that opened them.
    failures: HashMap<String, String>,
    /// See [`Recorder::late_result`]. By the call that opened the subagent whose call it
    /// was, `None` for one of the session itself, and the call. Each goes with its call.
    late: HashMap<(Option<String>, String), Arc<ToolOutput>>,
    /// The prompts that wait, what runs next first: those the fold queues, and at times
    /// some it let go of, see [`Self::adopt`].
    waits: Vec<Waiting>,
    /// The prompts the host refused as the session was ending.
    refused: Vec<Waiting>,
    /// The items that never run, as a client or a plugin dropped them or their user took
    /// them back. The frontend may not have heard of it as it leaves.
    dropped: HashSet<QueueItemId>,
    /// What waited as the last host of the session went, until somebody deals with it. The
    /// file keeps it as it was, a draft and a queue. A tab has nothing in here, as its
    /// frontend puts that into its box or sends it again.
    held: Held,
    /// The host has queued something, or a restored prompt it never got to was taken back.
    /// So the queue of a tab as loaded is over.
    has_queued: bool,
    /// The frontend let go of the session or its agent is gone, so that is what cuts a run
    /// from here on, and no user.
    is_ending: bool,
    leaving: Leaving,
    ahead: Ahead,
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
            is_lasting,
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
        let needs_answer = keep == Keep::Headless && !is_lasting;
        let unborn = needs_answer && !is_on_disk && !is_answered(&restored.messages);
        let mut session = stored.unwrap_or_else(|| {
            let mut session = StoredSession::new(&model.spec(), &cwd.to_string_lossy());
            session.id = claim.id();
            Arc::new(session)
        });
        let held = match keep {
            Keep::Tab => Held::default(),
            Keep::Headless => Held::of(&session.meta),
        };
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
            is_wish_outdated: false,
            starting: None,
            ran: None,
            takes_plan: !is_on_disk,
            needs_answer,
            unborn,
            cut: HashSet::new(),
            outlived: Vec::new(),
            failures: HashMap::new(),
            late: HashMap::new(),
            waits: Vec::new(),
            refused: Vec::new(),
            dropped: HashSet::new(),
            held,
            has_queued: keep == Keep::Headless,
            is_ending: false,
            leaving: Leaving::default(),
            ahead: Ahead::default(),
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

    /// What the fold has to start from: the title, and the draft and the plan file, which
    /// the recorder stores as the fold has them. A session that opens in `mode` on another
    /// plan file has left the stored one.
    pub fn told_at_open(&self, mode: &Mode) -> Vec<SessionEvent> {
        self.with(|record| {
            let meta = &record.session.meta;
            let is_left = |plan: &String| {
                matches!(mode, Mode::Plan { path: Some(named) } if named.as_path() != Path::new(plan))
            };
            let is_left =
                record.keep == Keep::Headless && meta.plan_path.as_ref().is_some_and(is_left);
            let draft = record.held.whole().unwrap_or_else(|| Draft::load(meta));
            let draft = Some(draft).filter(|draft| !draft.text.is_empty());
            let plan = plan_of(meta).filter(|_| !is_left);
            let title = record.title().cloned();
            let title = title.map(|title| SessionEvent::Title { title });
            let told = [title, draft.map(Draft::told), plan];
            told.into_iter().flatten().collect()
        })
        .unwrap_or_default()
    }

    /// The title of the session if `told` has another, as after the first prompt. One the
    /// frontend set is told as its command gets to the host, which says whose it is.
    pub fn untold_title(&self, told: &SessionView) -> Option<String> {
        self.with(|record| {
            let title = record.title()?;
            let is_told = told.title.as_ref() == Some(title);
            (!is_told && record.ahead.title.is_none()).then(|| title.clone())
        })
        .flatten()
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
            if record.ahead.takes_title(&title) {
                record.edit().set_title(title);
            }
        });
    }

    pub fn set_cwd(&self, cwd: String) {
        self.with(|record| {
            if record.ahead.takes_cwd(&cwd) {
                record.edit().set_cwd(cwd);
            }
        });
    }

    /// [`Self::set_title`] by the frontend, which tells its host too. Until that got to it,
    /// what the host says is older.
    pub fn rename(&self, title: String) {
        self.with(|record| record.ahead.title = Some(title.clone()));
        self.amend(|session| session.set_title(title));
    }

    /// The same for the folder.
    pub fn move_to(&self, cwd: String) {
        self.with(|record| {
            let last = record.ahead.cwd.take();
            let from = last.map_or_else(|| record.session.cwd.clone(), |last| last.from);
            let to = cwd.clone();
            record.ahead.cwd = Some(Moved { to, from });
        });
        self.amend(|session| session.set_cwd(cwd));
    }

    /// The host took none of it, so the session is where the host has it, and what that
    /// says of the folder counts again. A session on its way out refuses good folders too,
    /// and its user is in the one he set.
    pub fn folder_refused(&self) {
        self.with(|record| {
            if let Some(refused) = record.ahead.cwd.take()
                && !record.is_ending
            {
                record.edit().set_cwd(refused.from);
            }
        });
    }

    /// What a user sets, who may outlive the agent.
    fn amend(&self, edit: impl FnOnce(&mut StoredSession)) {
        match &mut *lock(&self.0) {
            State::Open(record) => edit(record.edit()),
            State::Closed(ended) => ended.amend(edit),
            State::Sealed => {}
        }
    }

    /// Drops the task `call` opened, and says whether the session had it. The
    /// fold remembers it from here on, see [`Self::record`].
    pub fn forget(&self, call: &str) -> bool {
        self.with(|record| record.forget(call)).unwrap_or_default()
    }

    /// What `call` of the session, or of the subagent the call `under` opened, ended with
    /// after it moved to the background, if its plugin draws from a state in there. No
    /// event carries that, and the file has only the receipt. For a tab alone.
    pub fn late_result(&self, under: Option<&str>, call: &str) -> Option<Arc<ToolOutput>> {
        let key = (under.map(str::to_owned), call.to_owned());
        self.with(|record| record.late.get(&key).cloned()).flatten()
    }

    /// Why the subagent `call` opened failed, for whoever has its transcript. The word of
    /// the fold can go on with the partial answer.
    pub fn failure(&self, call: &str) -> Option<String> {
        self.with(|record| record.failures.get(call).cloned())
            .flatten()
    }

    /// Takes in one event of the agent, ahead of the fold hearing of it, so
    /// whoever sees a call end finds its output here. `told` is the fold so
    /// far. What a forgotten task still says is not stored.
    pub fn record(&self, event: &AgentEvent, subagent: Option<&SubagentInfo>, told: &SessionView) {
        self.with(|record| record.record(event, subagent, told));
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

    /// A client set the plan file. That is no mode, so it waits for no run.
    pub fn plan_set(&self) {
        self.with(|record| record.takes_plan = true);
    }

    /// The next checkpoint stores what the user asked for, whatever his model runs.
    pub fn ask_for(&self, asked: Asked) {
        self.with(|record| {
            record.asked = Some(asked);
            record.is_wish_outdated = false;
        });
    }

    /// Another client set the level or fast mode, so what the config runs is what counts
    /// until the user of the frontend asks for something else.
    pub fn outdate_wish(&self) {
        self.with(|record| record.is_wish_outdated = true);
    }

    /// The frontend put all of the restored queue in the input box, and `draft` is what that
    /// has now. The two go in with one write.
    pub fn queue_to_draft(&self, draft: Draft) {
        self.with(|record| {
            record.has_queued = true;
            record.ahead.draft = Some(draft);
        });
    }

    /// A client from before a restart sends `prompt` again, which runs. Returns the box
    /// without it if it was in there.
    pub(crate) fn sent_again(&self, prompt: &str) -> Option<Draft> {
        self.with(|record| record.held.take_out(prompt)).flatten()
    }

    /// `draft` is of somebody who was not told of what is held. Returns the box with that
    /// behind it, if there is any.
    pub(crate) fn hold_behind(&self, draft: Draft) -> Option<Draft> {
        self.with(|record| {
            record.held.draft = draft;
            record.held.whole()
        })
        .flatten()
    }

    /// Somebody who saw all of the box says what is left of it.
    pub(crate) fn let_go_of_held(&self) {
        self.with(|record| record.held = Held::default());
    }

    /// The agent is gone. Told ahead of the fold hearing of it, since the end of a run
    /// takes its prompts off the queue, and nobody read these.
    pub fn ending(&self) {
        self.with(|record| record.is_ending = true);
    }

    /// The session is ending and takes `item` no more. The frontend that sent it may be
    /// gone, and then nobody but the file has it.
    pub fn refuse(&self, item: &QueueItem) {
        self.with(|record| record.refused.extend(waiting(item)));
    }

    /// A client dropped `item`, which may be in a run by then. It never runs.
    pub fn drop_waiting(&self, item: &QueueItemId) {
        self.with(|record| record.dropped.insert(item.clone()));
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

    /// The frontend is about to let go of the session, which may go on for a while.
    /// All it is by now goes to the writer.
    pub fn leave(&self, mut leaving: Leaving) {
        match &mut *lock(&self.0) {
            State::Open(record) => {
                leaving.drop_outdated(record.outdated_wish());
                let taken_back = mem::take(&mut leaving.taken_back);
                record.has_queued |= !taken_back.is_empty();
                record.dropped.extend(taken_back);
                record.is_ending = true;
                record.leaving = leaving;
                record.catch_up();
                record.write(false);
            }
            State::Closed(ended) => ended.leave(leaving),
            State::Sealed => {}
        }
    }

    /// Hands the writer all the session is by now, for a process about to quit or a
    /// rule that is gone. It asks no driver, which may hang.
    pub fn save_now(&self) {
        match &mut *lock(&self.0) {
            State::Open(record) => {
                record.catch_up();
                record.write(false);
            }
            State::Closed(ended) => ended.amend_meta(|_| {}),
            State::Sealed => {}
        }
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
    pub fn finish(&self, told: &SessionView, cut: bool) {
        let mut state = lock(&self.0);
        if let State::Open(record) = &mut *state {
            record.unborn &= !cut;
            record.bill_unheard();
            // The host got to all of them.
            record.leaving.sent.clear();
            record.adopt(told, false);
            record.warn_if_apart(told);
        }
        state.close();
    }

    /// The session ended. What the last checkpoint held back goes out without
    /// waiting for a gap, and nothing after it. Whoever still has a clone can
    /// take the session.
    pub fn close(&self) {
        lock(&self.0).close();
    }

    /// Resolves once the disk had its try at all that was written so far. The wait
    /// holds neither the recorder nor the writer. `None` once sealed.
    pub fn flush(&self) -> Option<impl Future<Output = Vec<MakiId>> + Send + 'static + use<>> {
        let writer = match &*lock(&self.0) {
            State::Open(record) => record.writer.upgrade(),
            State::Closed(ended) => ended.writer.upgrade(),
            State::Sealed => None,
        };
        writer.map(|writer| writer.flush())
    }

    pub(crate) fn downgrade(&self) -> WeakRecorder {
        WeakRecorder(Arc::downgrade(&self.0))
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
            AgentEvent::MovedCallEnded {
                id,
                done: Some(done),
                ..
            } if self.keep == Keep::Tab
                && done.output.state().is_some()
                && !from_gone
                && !self.cut.contains(id) =>
            {
                let under = subagent.map(|info| info.parent_tool_use_id.clone());
                // Only the first end of a call is told.
                let late = self.late.entry((under, id.clone()));
                late.or_insert_with(|| Arc::clone(&done.output));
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
            // The fold only has the whole report, which can go on with the partial
            // answer that is in the transcript already.
            AgentEvent::StreamClosed if !from_gone => {
                let failure = subagent.and_then(|info| Some((info, info.control.failure()?)));
                if let Some((info, why)) = failure {
                    let id = info.parent_tool_use_id.clone();
                    self.failures.insert(id, capped(&why));
                }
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
                // A client sends a prompt again that a host which crashed did not store, so
                // it goes to the disk ahead of what its run does. With the first answer the
                // session gets its file.
                self.is_urgent |= self.unborn || is_prompt(message);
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
            AgentEvent::Steered {
                item: Some(dropped),
                ..
            } => {
                self.dropped.insert(QueueItemId(dropped.clone()));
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
        self.takes_plan = true;
        if let Some(started) = self.starting.take() {
            self.ran = Some(started);
        }
    }

    /// Cuts the session as the agent cut its transcript, with all that hung off
    /// the calls that went. Those of the run the cut ended may only be in
    /// `told`, since no transcript is adopted while a cut is on its way.
    fn cut_through(&mut self, through: Option<&str>, told: &SessionView) {
        self.offer_before_cut();
        // Another cut may be on its way, and would hold on to what this one took.
        let is_queued = |id: &QueueItemId| told.queue.iter().any(|queued| queued.id == *id);
        self.waits.retain(|(id, _)| is_queued(id));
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
            // Nor of a task an earlier process ran for one. A plugin's own stay.
            let tasks = self.session.subagents().iter();
            let of_a_call = tasks.filter(|it| it.plugin.is_none() || it.parent_call.is_some());
            self.cut
                .extend(of_a_call.map(|task| task.tool_use_id.clone()));
            self.outlived.clear();
        }
        self.cut_what_ran_under(told);
        let is_cut = |id: &String| self.cut.contains(id);
        self.late
            .retain(|(under, call), _| !is_cut(call) && !under.as_ref().is_some_and(is_cut));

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
        self.unborn |= self.needs_answer && !session_has_content(&self.session);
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
        let ended = subagent.ended.as_ref();
        let has_failed = ended.is_some_and(|end| end.status == SubagentStatus::Error);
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
            ended_at: ended
                .and_then(|end| end.ended_at)
                .map(|at| at / MS_PER_SECOND),
            error: has_failed.then(|| self.failures.get(id).cloned()).flatten(),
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
        self.late
            .retain(|(under, id), _| under.as_deref().unwrap_or(id) != call);
        let mut subagents = self.session.subagents().iter();
        let is_known = subagents.any(|kept| kept.tool_use_id == call)
            || self.session.subagent_messages().contains_key(call);
        if is_known {
            self.edit().remove_subagent(call, tool_use_ids);
        }
        is_known
    }

    /// Takes in the transcript and what the host knows beside it. While a rewind is on its
    /// way the file lacks the messages told since, and what the end of the session cuts
    /// never ran. So in both cases a prompt waits on, though the fold let go of it. A new one
    /// is written at once: with a crash its client may be gone too.
    fn adopt(&mut self, told: &SessionView, cutting: bool) {
        let snapshot = (!cutting).then(|| self.transcript.load_full());
        let snapshot: Option<&HistorySnapshot<Message>> = snapshot.as_deref();
        let queue: Vec<Waiting> = told.queue.iter().filter_map(waiting).collect();
        let is_known = |(id, _): &Waiting| self.waits.iter().any(|(known, _)| known == id);
        self.is_urgent |= !queue.iter().all(is_known);
        let only_adds = cutting || self.is_ending;
        self.waits
            .retain(|(id, _)| only_adds && queue.iter().all(|(queued, _)| queued != id));
        self.waits.extend(queue);
        let mut meta = self.meta_with(snapshot);
        self.settle_draft(&mut meta, told);
        let ran = match self.keep {
            Keep::Tab => {
                store_plan(&mut meta, told.plan_file.as_ref());
                told.config.clone().map(|config| Started {
                    config,
                    is_turn: true,
                    is_thinking_picked: self.is_thinking_picked,
                })
            }
            Keep::Headless => {
                if self.takes_plan {
                    store_plan(&mut meta, told.plan_file.as_ref());
                }
                self.ran.take()
            }
        };
        if let Some(ran) = ran {
            let config = &ran.config;
            meta.context_window = config.context_window;
            if ran.is_turn {
                settle_config(&mut meta, config);
                meta.thinking_explicit = ran.is_thinking_picked;
            }
            if self.session.model != config.model && self.leaving.model().is_none() {
                self.edit().set_model(config.model.clone());
            }
        }
        self.settle_wishes(&mut meta);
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
        let mut meta = self.meta_with(grown);
        self.settle_wishes(&mut meta);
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

    /// What the frontend said last, if that is not what counts any more. It may not know.
    fn outdated_wish(&self) -> Option<Asked> {
        self.asked.filter(|_| self.is_wish_outdated)
    }

    /// What the user wants goes over what his host has got to.
    fn settle_wishes(&mut self, meta: &mut SessionMeta) {
        if let Some(asked) = self.asked.filter(|_| !self.is_wish_outdated) {
            asked.store(meta);
        }
        if let Some(draft) = &self.ahead.draft {
            draft.store(meta);
        }
        self.leaving.store(meta);
        if let Some(model) = self.leaving.model().cloned()
            && self.session.model != model
        {
            self.edit().set_model(model);
        }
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
        self.settle_queue(&mut meta, &messages);
        if self.keep == Keep::Tab {
            store_permissions(&mut meta, &self.permissions);
        }
        meta
    }

    /// The clients saw what is stored. If not, one of the two is wrong, and nobody
    /// would know.
    fn warn_if_apart(&self, told: &SessionView) {
        let stored = self.session.messages().iter();
        let stored = stored.map(|message| message.message_id.as_deref());
        let told = &told.root.transcript;
        let shown = told.iter().map(|committed| Some(committed.id.0.as_str()));
        if !stored.eq(shown) {
            warn!(
                session_id = %self.session.id,
                stored = self.session.messages().len(),
                told = told.len(),
                "a session is not stored as its clients saw it"
            );
        }
    }

    fn settle_draft(&mut self, meta: &mut SessionMeta, told: &SessionView) {
        if !self.held.prompts.is_empty() {
            self.held.draft.store(meta);
            return;
        }
        let draft = Draft::said(told.draft.clone(), told.draft_writers.as_ref());
        self.ahead.draft.take_if(|ahead| *ahead == draft);
        draft.store(meta);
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
    /// in both or in neither. What is held comes first, and the queue a tab was loaded
    /// with stays until the host queues something.
    fn settle_queue(&mut self, meta: &mut SessionMeta, messages: &[Message]) {
        if self.prompts().is_empty() {
            if self.has_queued {
                meta.queued_messages.clone_from(&self.held.prompts);
            }
            return;
        }
        self.has_queued = true;
        let landed: HashSet<&str> = ids_of(messages).collect();
        self.waits.retain(|(id, _)| !landed.contains(id.0.as_str()));
        let is_over = |id: &QueueItemId| self.dropped.contains(id);
        meta.queued_messages.clone_from(&self.held.prompts);
        let waiting = unplaced(self.prompts(), landed, is_over);
        meta.queued_messages.extend(waiting);
    }

    /// See [`Leaving::prompts`]. One can be named twice.
    fn prompts(&self) -> Vec<&Waiting> {
        self.leaving.prompts(self.waits.iter().chain(&self.refused))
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

    fn title(&self) -> Option<&String> {
        (!self.session.is_untitled()).then_some(&self.session.title)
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

fn ids_of(messages: &[Message]) -> impl Iterator<Item = &str> {
    let ids = messages.iter();
    ids.filter_map(|message| message.message_id.as_deref())
}

/// What the `prompts` say that have not `landed` and are not over, each once. One without
/// a text has images alone, and the file keeps none of what waits.
fn unplaced<'a>(
    prompts: Vec<&'a Waiting>,
    mut landed: HashSet<&'a str>,
    is_over: impl Fn(&QueueItemId) -> bool,
) -> Vec<String> {
    let prompts = prompts.into_iter();
    prompts
        .filter(|(id, text)| !text.trim().is_empty() && !is_over(id) && landed.insert(&id.0))
        .map(|(_, text)| text.clone())
        .collect()
}

fn store_plan(meta: &mut SessionMeta, plan: Option<&PlanFile>) {
    meta.plan_path = plan.map(|plan| plan.path.to_string_lossy().into_owned());
    meta.plan_written = plan.is_some_and(|plan| plan.shown);
}

fn store_permissions(meta: &mut SessionMeta, permissions: &PermissionManager) {
    meta.session_rules = rules_to_stored(&permissions.session_rules_snapshot());
    meta.yolo = permissions.persisted_yolo();
}

fn stored_mode(mode: &Mode) -> StoredMode {
    match mode {
        Mode::Plan { .. } => StoredMode::Plan,
        Mode::Build => StoredMode::Build,
    }
}

fn is_prompt(message: &Message) -> bool {
    let is_result = |block: &ContentBlock| matches!(block, ContentBlock::ToolResult { .. });
    message.role == Role::User && !message.is_from_host() && !message.content.iter().any(is_result)
}

fn is_answered(messages: &[Message]) -> bool {
    let mut roles = messages.iter().map(|message| &message.role);
    roles.any(|role| *role == Role::Assistant)
}

/// `None` for a compaction.
fn waiting(item: &QueueItem) -> Option<Waiting> {
    match &item.work {
        QueuedWork::Prompt { input, .. } => Some((item.id.clone(), input.text.clone())),
        QueuedWork::Compact { .. } => None,
    }
}

fn is_forgotten(told: &SessionView, call: &str) -> bool {
    !told.forgotten.is_empty() && told.is_forgotten(&ToolCallId(call.to_owned()), None)
}

fn capped(error: &str) -> String {
    match error.char_indices().nth(MAX_FAILURE_CHARS) {
        Some((end, _)) => format!("{}{CUT_MARK}", &error[..end]),
        None => error.to_owned(),
    }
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

fn plan_of(meta: &SessionMeta) -> Option<SessionEvent> {
    Some(SessionEvent::PlanFile {
        path: Some(meta.plan_path.clone()?.into()),
        shown: meta.plan_written,
        content: None,
    })
}

/// What a resume takes from the config a prompt ran under.
fn settle_config(meta: &mut SessionMeta, config: &SessionConfig) {
    meta.mode = Some(stored_mode(&config.mode));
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
        BackgroundNotice, DoneReason, EndReason, Envelope, EventSender, History, RunLedger,
        RunOrigin, SteerKind, TaskEnd, TextOutput, ToolDoneEvent, ToolOutput, TurnCompleteEvent,
    };
    use maki_config::project::{self, TrustMode};
    use maki_config::{Effect, PermissionRule, PermissionsConfig, ToolKey};
    use maki_protocol::{
        Image, ImageMediaType, MessageId, PromptInput, RunCause, Seq, Sequenced, SessionEvent,
        SessionTotals,
    };
    use maki_providers::{ContextGauge, ModelPricing};
    use maki_storage::StateDir;
    use maki_storage::frame::StoredFrame;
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
    const FAILURE: &str = "sub-agent error: API error (400)";
    const OBSERVATION: &str = "build failed";
    const TITLE: &str = "a title the user set";
    const PLAN: &str = "/plans/plan.md";
    const OTHER_PLAN: &str = "/plans/other.md";
    const DRAFT: &str = "half a thought";
    const LAST_DRAFT: &str = "half a thought more";
    const PICTURED: &str = "an image alone";
    const IMAGE_DATA: &str = "dGVzdA==";
    const REFUSED: &str = "a plugin says no";
    const UNHEARD_CHANGE: &str = "what the user changed last is stored, though no host heard it";
    const TAKEN_BACK: &str = "never mind that one";
    const UNHEARD: &str = "sent as the host hung";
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
    const TAKEN_ONCE: &str = "a session is handed back once";
    const GONE_FOR_GOOD: &str = "nothing may bring a deleted session back";
    const ANSWERED: &str = "whoever deletes a session must hear how it went";
    const STORED_LATE: &str = "a call can run before the disk has its prompt";
    const NO_REST: &str = "a tab writes as fast as its disk can";
    const NOT_FORGOTTEN: &str = "what a forgotten task still says must not be stored";
    const TOLD_ONCE: &str = "a disk that keeps failing is told once";
    const OWED: &str = "a receipt whose answer is on its way is still owed";
    const HELD_LATE: &str = "a result nobody asks for any more must go";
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
            is_lasting: false,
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
        for event in rig.recorder.told_at_open(&Mode::Build) {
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
            self.recorder.record(&event, subagent, &self.view);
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

        fn queue(&mut self, ids: &[&str]) {
            let items = ids.iter().map(|id| queued(id)).collect();
            self.publish(SessionEvent::Queue { items });
        }

        /// The run of the queued `ids` starts, and names them.
        fn start_on(&mut self, ids: &[&str]) {
            let items = ids.iter().map(|id| QueueItemId((*id).into())).collect();
            let cause = RunCause::Prompt { items };
            for started in self.projection.project(Input::Started { cause }) {
                self.publish(started.event);
            }
            self.start();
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
            self.recorder.finish(&self.view, false);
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

    fn moved_call_ended(id: &str) -> AgentEvent {
        let AgentEvent::ToolDone(done) = tool_done(id) else {
            unreachable!("`tool_done` is one");
        };
        AgentEvent::MovedCallEnded {
            id: id.into(),
            end: TaskEnd::Finished,
            done: Some(done),
        }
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
            duration_ms: 0,
            ttft_ms: None,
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
        rig.recorder.finish(&rig.view, cut);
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
        rig.recorder.finish(&rig.view, false);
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

    /// The file has the receipt of a moved call. What it ended with is for the tab of this
    /// process, which draws from the state in there, and nobody asks another host for it.
    #[test_case(Keep::Tab, None ; "of_the_session")]
    #[test_case(Keep::Tab, Some(OTHER_TASK) ; "of_a_subagent")]
    #[test_case(Keep::Headless, None ; "without_a_tab")]
    #[tokio::test(start_paused = true)]
    async fn a_tab_has_what_a_moved_call_ended_with(keep: Keep, under: Option<&str>) {
        let mut rig = rig(keep);
        rig.prompt(PROMPT);
        let task = under.map(|under| subagent(under, None, Some(HELPER)));
        rig.tell(moved_call(CALL), task.as_ref());
        assert!(rig.recorder.late_result(under, CALL).is_none());

        rig.tell(moved_call_ended(CALL), task.as_ref());

        let late = rig.recorder.late_result(under, CALL);
        assert_eq!(late.is_some(), keep == Keep::Tab);
        assert!(late.is_none_or(|late| late.state() == output().state()));
        let elsewhere = under.xor(Some(OTHER_TASK));
        assert!(rig.recorder.late_result(elsewhere, CALL).is_none());
        let stored = rig.recorder.session().unwrap();
        assert!(stored.tool_outputs()[CALL].state().is_none());
    }

    /// The work of a call a rewind cut goes on until it ends, and no tab asks for what it
    /// left.
    #[test_case(|rig, end| { rig.rewind(Some(PROMPT)); rig.say(end) } ; "cut_before_its_end")]
    #[test_case(|rig, end| { rig.say(end); rig.rewind(Some(PROMPT)) } ; "cut_after_its_end")]
    #[test_case(|rig, end| { rig.say(end); rig.recorder.forget(CALL); } ; "forgotten")]
    #[test_case(|rig, end| { rig.say(end); rig.recorder.close() } ; "the_session_ended")]
    #[tokio::test(start_paused = true)]
    async fn a_late_result_goes_with_its_call(lose: fn(&mut Rig, AgentEvent)) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.push(calling(CALL));
        rig.say(moved_call(CALL));
        rig.push(result_of(CALL));
        let end = moved_call_ended(CALL);
        let AgentEvent::MovedCallEnded {
            done: Some(done), ..
        } = &end
        else {
            unreachable!("it left a result");
        };
        let left = Arc::downgrade(&done.output);

        lose(&mut rig, end);

        assert!(left.upgrade().is_none(), "{HELD_LATE}");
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
            error: None,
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

    /// The agent can be ahead as its session ends, with a cut nobody heard of. What still
    /// works outlives all, and only a cut spares the task that ended beside the chat.
    #[test_case(Cut::Summary, &[TASK_CALL], &[] ; "a_summary")]
    #[test_case(Cut::Rewind, &[INNER_CALL, TASK_CALL], &[OTHER_TASK] ; "a_rewind")]
    #[test_case(Cut::RewindAndGoOn, &[INNER_CALL, TASK_CALL], &[OTHER_TASK] ; "a_rewind_and_a_new_turn")]
    #[tokio::test(start_paused = true)]
    async fn a_session_ends_on_a_cut_nobody_heard_of(cut: Cut, outputs: &[&str], tasks: &[&str]) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        let before = rig.last_id();
        let beside = subagent(OTHER_TASK, None, Some(HELPER));
        work_as(&mut rig, &beside, INNER_CALL);
        rig.push(calling(TASK_CALL));
        rig.say(moved_call(TASK_CALL));
        rig.push(calling(CALL));
        rig.say(tool_done(CALL));

        match cut {
            Cut::Summary => rig.history.replace(vec![Message::user(TITLE.into())]),
            Cut::Rewind | Cut::RewindAndGoOn => {
                let gauge = &mut ContextGauge::restored(CONTEXT);
                assert!(rig.history.rewind(Some(&before), gauge));
            }
        }
        if matches!(cut, Cut::RewindAndGoOn) {
            rig.history.push(Message::user(SECOND_PROMPT.into()));
        }
        rig.recorder.finish(&rig.view, false);

        let stored = rig.stored().await;
        assert_eq!(stored.messages(), rig.history.as_slice());
        assert_eq!(sorted_outputs(&stored), outputs);
        assert_eq!(subagent_ids(&stored), tasks);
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

    /// A headless host loads no rules, and nobody said a draft since. So all of these stay
    /// as the tab that wrote the session left them. A title and a folder need no loading.
    #[tokio::test(start_paused = true)]
    async fn a_headless_host_keeps_what_it_never_loads() {
        let before = stored_as_a_tab();
        let mut rig = reopened(Keep::Headless, before.clone());
        rig.queue(&[OTHER_TASK]);
        rig.prompt(OTHER_TASK);
        rig.answered();
        rig.end();

        rig.recorder.set_title(OBSERVATION.into());
        rig.recorder.set_cwd(OTHER_CWD.into());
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

    /// Nobody may be there who still has them once the host is gone.
    #[test_case(Keep::Headless ; "headless")]
    #[test_case(Keep::Tab ; "tab")]
    #[tokio::test(start_paused = true)]
    async fn a_session_stores_its_draft_and_what_waits(keep: Keep) {
        let mut rig = rig(keep);
        rig.prompt(PROMPT);
        rig.answered();
        rig.queue(&[SECOND_PROMPT]);
        rig.draft(DRAFT, Some(DraftWriters::Agent));
        rig.recorder.checkpoint(&rig.view, false);
        let meta = rig.stored().await.meta;
        assert_eq!(meta.queued_messages, [SECOND_PROMPT]);
        assert_eq!(meta.input_draft.as_deref(), Some(DRAFT));
        assert_eq!(meta.input_draft_writers, Some(StoredWriters::Agent));

        rig.queue(&[]);
        rig.draft("", None);
        rig.recorder.checkpoint(&rig.view, false);
        let meta = rig.stored().await.meta;
        assert_eq!((meta.input_draft, meta.queued_messages), (None, vec![]));
    }

    /// No time passes, so no gap between two writes does either.
    #[test_case(Keep::Headless ; "headless")]
    #[test_case(Keep::Tab ; "tab")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_is_on_disk_as_it_is_queued(keep: Keep) {
        let mut rig = rig(keep);
        rig.prompt(PROMPT);
        rig.answered();
        rig.settle().await;
        rig.queue(&[SECOND_PROMPT]);
        rig.recorder.checkpoint(&rig.view, false);
        rig.written().await;
        assert_eq!(rig.load().meta.queued_messages, [SECOND_PROMPT]);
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

    /// It tells the plan file as it opens, so one that is taken back stays away.
    #[tokio::test(start_paused = true)]
    async fn a_headless_host_forgets_a_plan_file_taken_back() {
        let mut rig = reopened(Keep::Headless, stored_as_a_tab());
        assert_eq!(rig.view.plan_file.as_ref().unwrap().path, Path::new(PLAN));
        rig.prompt(OTHER_TASK);
        rig.answered();
        rig.publish(SessionEvent::PlanFile {
            path: None,
            shown: false,
            content: None,
        });
        rig.recorder.checkpoint(&rig.view, false);
        let meta = rig.stored().await.meta;
        assert_eq!((meta.plan_path, meta.plan_written), (None, false));
    }

    /// Nobody has to prompt for that. What plan mode names before any run is a setting,
    /// see [`a_session_nothing_happened_in_keeps_its_file`].
    #[test_case(None ; "taken_back")]
    #[test_case(Some(OTHER_PLAN) ; "another")]
    #[tokio::test(start_paused = true)]
    async fn a_headless_host_stores_a_plan_file_set_before_any_run(set: Option<&str>) {
        let mut rig = reopened(Keep::Headless, stored_as_a_tab());
        rig.publish(SessionEvent::PlanFile {
            path: set.map(Into::into),
            shown: false,
            content: None,
        });
        rig.recorder.plan_set();
        rig.recorder.checkpoint(&rig.view, false);
        let meta = rig.stored().await.meta;
        assert_eq!((meta.plan_path.as_deref(), meta.plan_written), (set, false));
    }

    /// The mode says it alone, and a build keeps the plan it was given.
    #[test_case(Keep::Tab ; "of_a_tab")]
    #[test_case(Keep::Headless ; "of_a_headless_host")]
    #[tokio::test(start_paused = true)]
    async fn a_session_stores_the_plan_file_its_mode_names(keep: Keep) {
        let mut rig = rig(keep);
        rig.prompt(PROMPT);
        rig.answered();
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

    /// A client sends a prompt again that a host which crashed did not store. Its run may
    /// call a tool a moment later, so it waits for neither the gap nor the rest of the disk.
    #[test_case(true ; "of_a_new_session")]
    #[test_case(false ; "behind_another_run")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_is_on_disk_before_a_call_of_its_run(is_new: bool) {
        let mut rig = rig(Keep::Headless);
        if !is_new {
            rig.prompt(PROMPT);
            rig.answered();
            rig.end();
            rig.settle().await;
        }
        stall(&rig.writer, &rig.dir, SLOW_FLUSH).await;

        rig.prompt(SECOND_PROMPT);
        rig.written().await;
        if is_new {
            rig.push(calling(CALL));
            rig.written().await;
        }
        assert_eq!(
            rig.load().messages(),
            rig.history.as_slice(),
            "{STORED_LATE}"
        );
    }

    fn prompt_of(input: PromptInput) -> QueuedWork {
        QueuedWork::Prompt {
            input,
            mode: Mode::Build,
            workflow: false,
            command: None,
        }
    }

    fn an_image() -> Image {
        Image {
            media_type: ImageMediaType::Png,
            data: IMAGE_DATA.into(),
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

    /// From the moment it is queued until its run ended.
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

        rig.queue(&[SECOND_PROMPT]);
        check(&mut rig, false).await;
        rig.start_on(&[SECOND_PROMPT]);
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
    #[test_case(vec![an_image()] ; "images_alone")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_without_a_text_is_not_stored(images: Vec<Image>) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        let mut untyped = queued("");
        let text = String::new();
        untyped.work = prompt_of(PromptInput { text, images });
        rig.publish(SessionEvent::Queue {
            items: vec![untyped],
        });
        rig.recorder.checkpoint(&rig.view, false);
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
        rig.queue(&[SECOND_PROMPT]);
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

    /// The file says so from the moment the host heard of the cut, whoever has it written.
    /// What had yet to run waits on.
    #[tokio::test(start_paused = true)]
    async fn the_first_of_two_rewinds_takes_the_prompts_it_cut() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.answered();
        rig.end();
        let through = rig.last_id();
        rig.queue(&[SECOND_PROMPT, OBSERVATION]);
        rig.start_on(&[SECOND_PROMPT]);
        rig.cutting = true;
        rig.push(named(SECOND_PROMPT, Message::user(SECOND_PROMPT.into())));
        rig.end();
        let queue = rig.stored().await.meta.queued_messages;
        assert_eq!(queue, [SECOND_PROMPT, OBSERVATION], "{ONCE}");

        let gauge = &mut ContextGauge::restored(CONTEXT);
        assert!(rig.history.rewind(Some(&through), gauge));
        let cut = rig.spoken.try_recv().unwrap().event;
        rig.recorder.record(&cut, None, &rig.view);
        rig.recorder.save_now();
        assert_eq!(rig.stored().await.meta.queued_messages, [OBSERVATION]);
        rig.recorder.checkpoint(&rig.view, rig.cutting);
        assert_eq!(rig.stored().await.meta.queued_messages, [OBSERVATION]);
    }

    /// A compaction a plugin asked for goes ahead of a prompt the agent has already.
    /// Its end is not the prompt's, which a close right then would lose.
    #[tokio::test(start_paused = true)]
    async fn a_prompt_waits_out_the_end_of_the_run_ahead_of_it() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.answered();
        rig.queue(&[SECOND_PROMPT]);
        rig.end();
        let queue = rig.stored().await.meta.queued_messages.clone();
        assert_eq!(queue, [SECOND_PROMPT], "{ONCE}");

        rig.start_on(&[SECOND_PROMPT]);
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
            error: None,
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

    /// No rewind emptied it, so this may be the only copy, like that of a transcript a
    /// restore repaired down to nothing.
    #[test_case(true ; "written_here")]
    #[test_case(false ; "loaded")]
    #[tokio::test(start_paused = true)]
    async fn an_empty_history_does_not_wipe_a_stored_transcript(written_here: bool) {
        let mut rig = match written_here {
            true => rig(Keep::Tab),
            false => reopened(Keep::Tab, stored_as_a_tab()),
        };
        if written_here {
            rig.prompt(PROMPT);
        }
        rig.settle().await;

        rig.history.replace(Vec::new());
        rig.hear();
        rig.recorder.finish(&rig.view, false);

        assert_eq!(texts(&rig.stored().await), [PROMPT]);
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
        rig.recorder.finish(&rig.view, true);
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
        rig.recorder.finish(&rig.view, true);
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

    /// What the frontend would send again goes in with what the host has queued, in the
    /// order it was typed, but for what the session has already. A host that ended by itself knows of all that was
    /// sent. One that hangs may not, and then the last prompt counts too.
    #[test_case(true, &[OBSERVATION, SECOND_PROMPT] ; "the_host_ended")]
    #[test_case(false, &[OBSERVATION, SECOND_PROMPT, UNHEARD] ; "the_host_hangs")]
    #[tokio::test(start_paused = true)]
    async fn a_session_ends_with_what_its_frontend_still_wants(ended: bool, queue: &[&str]) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        let task = subagent(TASK_CALL, None, Some(HELPER));
        work_as(&mut rig, &task, INNER_CALL);
        rig.publish(SessionEvent::Queue {
            items: vec![queued(TAKEN_BACK), queued(OBSERVATION)],
        });
        rig.publish(SessionEvent::Draft {
            text: DRAFT.into(),
            writers: Some(DraftWriters::Unvouched),
        });
        let draft = Draft {
            text: LAST_DRAFT.into(),
            writers: None,
        };
        let waiting = |texts: &[&str]| {
            let items = texts.iter().map(|text| queued(text));
            items.filter_map(|item| super::waiting(&item)).collect()
        };
        rig.recorder.leave(Leaving {
            draft: Some(draft),
            waiting: waiting(&[PROMPT, SECOND_PROMPT, OBSERVATION]),
            sent: waiting(&[OBSERVATION, UNHEARD]),
            taken_back: HashSet::from([QueueItemId(TAKEN_BACK.into())]),
            forgotten: vec![TASK_CALL.into()],
            plan: Some(Some(plan_file())),
            changes: changes(),
            asked: Some(wish()),
        });
        // The host gets to an older one.
        rig.asked(StoredThinking::Off, false);
        rig.recorder.checkpoint(&rig.view, false);
        if ended {
            rig.recorder.finish(&rig.view, false);
        }
        drop(rig.recorder.take());

        let stored = rig.stored().await;
        assert_eq!(stored.meta.queued_messages, queue, "{ONCE}");
        assert_eq!(stored.meta.input_draft.as_deref(), Some(LAST_DRAFT));
        assert_eq!(stored.meta.input_draft_writers, None);
        assert!(stored.subagents().is_empty(), "{NOT_FORGOTTEN}");
        assert!(stored.subagent_messages().is_empty(), "{NOT_FORGOTTEN}");
        assert!(stored.tool_outputs().is_empty(), "{NOT_FORGOTTEN}");
        check_changed(&stored);
    }

    fn plan_file() -> PlanFile {
        PlanFile {
            path: PLAN.into(),
            shown: true,
            content: None,
        }
    }

    fn wish() -> super::Asked {
        super::Asked {
            thinking: StoredThinking::Effort {
                level: Effort::High,
            },
            thinking_explicit: true,
            fast: false,
        }
    }

    fn changes() -> Vec<ConfigChange> {
        vec![
            ConfigChange::Model {
                model: OTHER_MODEL.into(),
            },
            ConfigChange::Mode {
                mode: Mode::Plan {
                    path: Some(PLAN.into()),
                },
            },
            ConfigChange::Workflow { on: true },
            ConfigChange::ContextWindow {
                tokens: Some(CONTEXT),
            },
        ]
    }

    /// The file has [`changes`] and [`plan_file`].
    #[track_caller]
    fn check_changed(stored: &StoredSession) {
        let meta = &stored.meta;
        assert_eq!(stored.model, OTHER_MODEL, "{UNHEARD_CHANGE}");
        assert_eq!(meta.mode, Some(StoredMode::Plan), "{UNHEARD_CHANGE}");
        assert_eq!(meta.plan_path.as_deref(), Some(PLAN), "{UNHEARD_CHANGE}");
        assert!(meta.plan_written && meta.workflow, "{UNHEARD_CHANGE}");
        assert_eq!(meta.context_window, Some(CONTEXT), "{UNHEARD_CHANGE}");
        assert_eq!(meta.thinking, Some(wish().thinking), "{UNHEARD_CHANGE}");
        assert!(meta.thinking_explicit, "{UNHEARD_CHANGE}");
    }

    /// Its user still reads it, and names it, and types. He changes its settings, takes a
    /// rule back and deletes a task.
    #[tokio::test(start_paused = true)]
    async fn a_session_whose_agent_died_is_still_its_users() {
        let mut rig = rig(Keep::Tab);
        let rule = PermissionRule {
            tool: ToolKey::native(HELPER),
            scope: None,
            effect: Effect::Allow,
        };
        rig.permissions.add_session_rule(rule.clone());
        rig.prompt(PROMPT);
        let task = subagent(TASK_CALL, None, Some(HELPER));
        work_as(&mut rig, &task, INNER_CALL);
        rig.recorder.checkpoint(&rig.view, false);
        rig.recorder.close();
        assert_eq!(rig.stored().await.meta.session_rules.len(), 1);
        rig.permissions.remove_session_rule(&rule);
        rig.recorder.save_now();
        assert!(rig.stored().await.meta.session_rules.is_empty());

        rig.permissions.set_session_yolo(Some(true));
        rig.recorder.rename(LAST_DRAFT.into());
        rig.recorder.leave(Leaving {
            draft: Some(Draft {
                text: DRAFT.into(),
                writers: None,
            }),
            plan: Some(Some(plan_file())),
            changes: changes(),
            asked: Some(wish()),
            forgotten: vec![TASK_CALL.into()],
            ..Leaving::default()
        });

        let stored = rig.stored().await;
        check_changed(&stored);
        assert_eq!(stored.meta.yolo, Some(true));
        assert!(stored.subagents().is_empty(), "{NOT_FORGOTTEN}");
        assert_eq!(stored.title, LAST_DRAFT);
        assert_eq!(stored.meta.input_draft.as_deref(), Some(DRAFT));
        assert!(rig.recorder.take().unwrap().is_on_disk);
    }

    /// The host is behind and gets to the names one by one. Then other clients are heard
    /// again.
    #[tokio::test(start_paused = true)]
    async fn a_host_that_is_behind_undoes_no_newer_name() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        for (title, cwd) in [(TITLE, CWD), (LAST_DRAFT, OTHER_CWD)] {
            rig.recorder.rename(title.into());
            rig.recorder.move_to(cwd.into());
        }
        for (title, cwd) in [(TITLE, CWD), (LAST_DRAFT, OTHER_CWD)] {
            rig.recorder.set_title(title.into());
            rig.recorder.set_cwd(cwd.into());
            let stored = rig.recorder.session().unwrap();
            assert_eq!((&*stored.title, &*stored.cwd), (LAST_DRAFT, OTHER_CWD));
        }
        rig.recorder.set_title(TITLE.into());
        assert_eq!(rig.recorder.session().unwrap().title, TITLE);
    }

    /// The tab may not have heard that a run took the prompt. The end of the session cuts
    /// that run, and nobody else would send the prompt again. So does the end of its agent.
    /// What a client dropped stays gone.
    #[test_case(leave, true, false, &[SECOND_PROMPT] ; "its_run_told_its_end")]
    #[test_case(leave, false, false, &[SECOND_PROMPT] ; "its_run_told_nothing")]
    #[test_case(leave, true, true, &[] ; "another_client_dropped_it")]
    #[test_case(Recorder::ending, true, false, &[SECOND_PROMPT] ; "its_agent_is_gone")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_cut_by_the_end_of_its_session_stays_queued(
        end: fn(&Recorder),
        is_told: bool,
        is_dropped: bool,
        queue: &[&str],
    ) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.end();
        rig.queue(&[SECOND_PROMPT]);
        rig.start_on(&[SECOND_PROMPT]);
        end(&rig.recorder);
        if is_told {
            rig.end();
        }
        if is_dropped {
            rig.recorder.drop_waiting(&queued(SECOND_PROMPT).id);
        }
        rig.recorder.checkpoint(&rig.view, false);
        rig.recorder.finish(&rig.view, !is_told);
        let stored = rig.recorder.take().unwrap().session;
        assert_eq!(stored.meta.queued_messages, queue, "{ONCE}");
    }

    fn leave(recorder: &Recorder) {
        recorder.leave(Leaving {
            sent: vec![(queued(SECOND_PROMPT).id, SECOND_PROMPT.into())],
            ..Leaving::default()
        });
    }

    /// The agent tells of the drop in place of a message. It never runs, however the
    /// session goes on. What it judged before landed, and what it had yet to judge still
    /// waits.
    #[test_case(false ; "while_the_tab_is_there")]
    #[test_case(true ; "as_the_tab_leaves")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_a_plugin_dropped_is_not_sent_again(leaves: bool) {
        let mut rig = rig(Keep::Tab);
        let mut pictured = queued(PICTURED);
        pictured.work = prompt_of(PromptInput {
            text: String::new(),
            images: vec![an_image()],
        });
        let mut items = [PROMPT, PICTURED, SECOND_PROMPT, OBSERVATION].map(queued);
        items[1] = pictured;
        rig.publish(SessionEvent::Queue {
            items: items.into(),
        });
        rig.start_on(&[PROMPT, PICTURED, SECOND_PROMPT, OBSERVATION]);
        rig.push(named(PROMPT, Message::user(PROMPT.into())));
        rig.say(message_dropped(PICTURED));
        let waiting = [SECOND_PROMPT, OBSERVATION];
        rig.recorder.checkpoint(&rig.view, false);
        assert_eq!(rig.stored().await.meta.queued_messages, waiting, "{ONCE}");
        rig.say(message_dropped(SECOND_PROMPT));
        rig.recorder.checkpoint(&rig.view, false);
        assert_eq!(rig.stored().await.meta.queued_messages, [OBSERVATION]);

        if leaves {
            rig.recorder.leave(Leaving {
                waiting: vec![(queued(SECOND_PROMPT).id, SECOND_PROMPT.into())],
                ..Leaving::default()
            });
        }
        rig.end();
        rig.recorder.checkpoint(&rig.view, false);
        rig.recorder.finish(&rig.view, false);
        let queue = &rig.stored().await.meta.queued_messages;
        let left: &[&str] = if leaves { &[OBSERVATION] } else { &[] };
        assert_eq!(queue, left, "{ONCE}");
    }

    fn message_dropped(id: &str) -> AgentEvent {
        AgentEvent::Steered {
            kind: SteerKind::MessageDropped,
            text: REFUSED.into(),
            item: Some(id.into()),
        }
    }

    /// A rewind took the first of the two before the host heard of the drop.
    #[tokio::test(start_paused = true)]
    async fn a_plugin_drops_the_prompt_it_judged_and_no_other() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.end();
        let through = rig.last_id();
        rig.queue(&[SECOND_PROMPT, OBSERVATION]);
        rig.start_on(&[SECOND_PROMPT, OBSERVATION]);
        rig.cutting = true;
        rig.push(named(SECOND_PROMPT, Message::user(SECOND_PROMPT.into())));
        let gauge = &mut ContextGauge::restored(CONTEXT);
        assert!(rig.history.rewind(Some(&through), gauge));
        rig.say(message_dropped(OBSERVATION));
        rig.hear();
        rig.cutting = false;
        let both = [SECOND_PROMPT, OBSERVATION];
        rig.recorder.leave(Leaving {
            waiting: both.map(|text| (queued(text).id, text.into())).into(),
            ..Leaving::default()
        });

        let stored = rig.stored().await;
        assert_eq!(texts(&stored), [PROMPT]);
        assert_eq!(stored.meta.queued_messages, [SECOND_PROMPT], "{ONCE}");
    }

    /// The tab forgets what a run took, and never knew what another client sent.
    #[test_case(false, &[SECOND_PROMPT] ; "nobody_took_it_back")]
    #[test_case(true, &[] ; "its_user_took_it_back")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_a_dead_agent_had_stays_queued(is_taken_back: bool, queue: &[&str]) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.end();
        rig.queue(&[SECOND_PROMPT]);
        rig.start_on(&[SECOND_PROMPT]);
        rig.recorder.finish(&rig.view, true);
        let taken_back = is_taken_back.then(|| queued(SECOND_PROMPT).id);
        rig.recorder.leave(Leaving {
            taken_back: taken_back.into_iter().collect(),
            ..Leaving::default()
        });
        assert_eq!(rig.stored().await.meta.queued_messages, queue, "{ONCE}");
    }

    /// Its text was the whole queue. The host hears of the draft a moment later, and no write
    /// in between has it nowhere.
    #[tokio::test(start_paused = true)]
    async fn a_restored_prompt_back_in_the_input_is_the_draft() {
        let mut stored = stored_as_a_tab();
        stored.meta.queued_messages = vec![SECOND_PROMPT.into()];
        let mut rig = reopened(Keep::Tab, stored);
        rig.recorder.queue_to_draft(Draft {
            text: SECOND_PROMPT.into(),
            writers: None,
        });
        rig.recorder.save_now();
        let meta = &rig.stored().await.meta;
        assert!(meta.queued_messages.is_empty());
        assert_eq!(meta.input_draft.as_deref(), Some(SECOND_PROMPT));
        for heard in [None, Some(SECOND_PROMPT), Some(LAST_DRAFT)] {
            if let Some(text) = heard {
                rig.draft(text, None);
            }
            rig.recorder.checkpoint(&rig.view, false);
            let meta = &rig.stored().await.meta;
            assert!(meta.queued_messages.is_empty());
            assert_eq!(meta.input_draft.as_deref(), heard.or(Some(SECOND_PROMPT)));
        }
    }

    /// The host never got to a step, so it does not know that there was a queue.
    #[tokio::test(start_paused = true)]
    async fn a_restored_prompt_the_user_took_back_is_gone() {
        let mut stored = stored_as_a_tab();
        stored.meta.queued_messages = vec![SECOND_PROMPT.into()];
        let mut rig = reopened(Keep::Tab, stored);
        rig.recorder.leave(Leaving {
            taken_back: HashSet::from([queued(SECOND_PROMPT).id]),
            ..Leaving::default()
        });
        assert!(rig.stored().await.meta.queued_messages.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_folder_hides_no_later_one() {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        rig.recorder.move_to(OTHER_CWD.into());
        rig.recorder.folder_refused();
        rig.recorder.set_cwd(PLAN.into());
        assert_eq!(rig.recorder.session().unwrap().cwd, PLAN);
    }

    /// Else the session is filed under a folder that may not exist, and nobody finds it in
    /// its own. `taken` is what the host still got to of what was set before.
    #[test_case(&[OTHER_CWD], None, false, CWD ; "at_once")]
    #[test_case(&[OTHER_CWD, PLAN], None, false, CWD ; "with_one_set_before")]
    #[test_case(&[OTHER_CWD, PLAN], Some(OTHER_CWD), false, OTHER_CWD ; "after_one_it_took")]
    #[test_case(&[OTHER_CWD], None, true, OTHER_CWD ; "as_the_session_ends")]
    #[tokio::test(start_paused = true)]
    async fn a_refused_folder_leaves_the_file(
        set: &[&str],
        taken: Option<&str>,
        ends: bool,
        expected: &str,
    ) {
        let mut rig = rig(Keep::Tab);
        rig.prompt(PROMPT);
        for &cwd in set {
            rig.recorder.move_to(cwd.into());
        }
        if let Some(cwd) = taken {
            rig.recorder.set_cwd(cwd.into());
        }
        if ends {
            rig.recorder.ending();
        }
        rig.recorder.folder_refused();
        rig.recorder.checkpoint(&rig.view, false);
        assert_eq!(rig.stored().await.cwd, expected);
    }

    /// The driver says nothing of it, and may be idle for hours.
    #[tokio::test(start_paused = true)]
    async fn a_rule_that_is_gone_is_gone_from_the_file() {
        let mut rig = rig(Keep::Tab);
        let rule = PermissionRule {
            tool: ToolKey::native(HELPER),
            scope: None,
            effect: Effect::Allow,
        };
        rig.permissions.add_session_rule(rule.clone());
        rig.prompt(PROMPT);
        assert_eq!(rig.stored().await.meta.session_rules.len(), 1);
        rig.permissions.remove_session_rule(&rule);
        rig.recorder.save_now();
        assert!(rig.stored().await.meta.session_rules.is_empty());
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

    /// The report goes on with the partial answer, which the stored transcript has
    /// already. A stop is no failure.
    #[test_case(None, Some(FAILURE.into()) ; "failed")]
    #[test_case(Some(EndReason::Cancelled), None ; "stopped")]
    #[tokio::test(start_paused = true)]
    async fn why_a_task_failed_is_stored(stop: Option<EndReason>, expected: Option<String>) {
        let mut rig = rig(Keep::Tab);
        rig.push(Message::user(PROMPT.into()));
        let task = subagent(TASK_CALL, None, None);
        rig.tell(AgentEvent::SubagentOpened, Some(&task));
        let report = format!("{FAILURE}: {REPLY}");
        task.control.report(Err(report), Some(FAILURE.into()));
        if let Some(stop) = stop {
            task.control.end(stop);
        }
        rig.tell(AgentEvent::StreamClosed, Some(&task));

        let stored = rig.stored().await;
        let [kept] = stored.subagents() else {
            panic!("{:?}", stored.subagents());
        };
        assert_eq!(kept.error, expected);
    }

    #[test]
    fn a_stored_failure_is_cut_to_what_a_tab_shows() {
        let page = "é".repeat(MAX_FAILURE_CHARS + 1);
        let cut = capped(&page);
        assert_eq!(cut.chars().count(), MAX_FAILURE_CHARS + CUT_MARK.len());
        assert!(cut.ends_with(CUT_MARK));
        assert_eq!(capped(FAILURE), FAILURE);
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
