use std::collections::{HashMap, HashSet, VecDeque};
use std::mem;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};

use arc_swap::ArcSwap;
use maki_config::ModelPolicy;
use maki_providers::{Message, RequestOptions, TaskAnswer, TaskEnd, TaskSettled, Timeouts};
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::{SessionMeta, is_answered};
use thiserror::Error;
use tokio::sync::Notify;
use tokio::sync::mpsc::unbounded_channel;

use crate::agent::{CallIds, default_instruction_files};
use crate::call_scope::CallScope;
use crate::cancel::CancelToken;
use crate::mcp::McpSession;
use crate::permissions::PermissionManager;
use crate::tools::registry::HeaderFuture;
use crate::tools::{BackgroundFor, FileAccess, ToolContext, ToolRegistry, interpreter_ctx};
use crate::{
    AgentConfig, AgentMode, Cutter, EventSender, ModelSlot, RunLedger, SessionDefaults,
    ToolOutputLines,
};

pub const BACKGROUND_PLAN_WRITE_DENIED: &str =
    "the chat is in plan mode, so background sessions can't change files";
const MAILBOX_CAPACITY: usize = 100;
const NOTICE_DISPLAY_MAX_BYTES: usize = 256;
const NOTICE_HEAD: &str = "Background";
const NOTICE_BODY_SEP: &str = ":\n\n";
/// A fork can drop the call a receipt came from, and then nobody knows the tool.
const LOST_TOOL: &str = "task";
const LOST_NOTICE_BODY: &str =
    "Maki exited or reloaded, or this session was forked, before it reported back.";
/// Nobody listens on an unattended context's events, so its run id is never read.
const UNATTENDED_RUN_ID: u64 = 0;

static LIVE_SESSIONS: LazyLock<Mutex<HashMap<MakiId, Weak<LiveSession>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Subagent mailboxes by the session that opened the task and the task id, so a
/// plugin that only sees the id in an event can reach one. Another session can
/// have a task of the same id.
static LIVE_TASKS: LazyLock<Mutex<HashMap<(MakiId, String), SessionMailbox>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Every frontend registers the mailbox, but only an interactive agent loop
/// publishes a seed. The seed is held weakly, so it dies with its loop. The
/// mailbox lives on over a `/reload`, because whoever shut the last host down
/// holds it until the next one opened the session.
#[derive(Default)]
struct LiveSession {
    mailbox: Mutex<Mailbox>,
    seed: Mutex<Weak<AgentSeed>>,
    /// Fires on every change that [`SessionMailbox::next_wake`],
    /// [`SessionMailbox::due`] or [`SessionMailbox::rests`] waits for.
    changed: Notify,
    /// The model calls running now, a moved one until its work settles, by
    /// call id, so a host stops one of them and nothing else.
    calls: Mutex<HashMap<String, Arc<CallScope>>>,
}

/// Besides the notices, it tracks every background receipt the model holds
/// until the answer to it is in a run's history: [`Self::outstanding`] while
/// the work runs, then the `settles` mark of its queued notice. A queued
/// answer is not read yet, so it still counts. Whatever is unsettled when the
/// process ends is what the session meta keeps, so a resumed model learns the
/// result is lost instead of waiting for it.
#[derive(Default)]
struct Mailbox {
    pending: VecDeque<Queued>,
    /// Compaction a plugin queued. Notice drains leave it alone.
    compact: Option<CompactRequest>,
    outstanding: Vec<String>,
    /// The tasks whose answer a run took, until its host heard that its history
    /// has it, see [`SessionMailbox::landed`]. One a rewind gave back is in here
    /// twice while the host is behind.
    delivering: Vec<String>,
    /// No run reads it again, so it takes no new receipts.
    closed: bool,
    /// Counts the sessions that opened it, see [`SessionMailbox::reopen`].
    opening: u64,
}

struct Queued {
    notice: Message,
    /// It starts a run by itself.
    wake: bool,
    /// That run was sent, and has yet to land it.
    claimed: bool,
}

/// A compaction a plugin queued through `maki.session.request_compact`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactRequest {
    pub instructions: Option<String>,
    /// Already deferred once, so the next gate compacts. It rides the request
    /// and not the gauge, so another compaction landing in between cannot
    /// leave a stale bit behind.
    pub deferred: bool,
}

/// How a notice names a task: its tool, plus the call's summary when that
/// says more than the tool name. The summary is squeezed onto one line, so
/// the head of a notice never wraps. That is how [`notice_body`] finds where
/// the head stops.
pub struct TaskLabel {
    tool: String,
    summary: Option<String>,
}

impl TaskLabel {
    pub fn new(tool: &str, summary: Option<&str>) -> Self {
        Self {
            tool: tool.to_owned(),
            summary: summary
                .map(one_line)
                .filter(|summary| !summary.is_empty() && summary != tool),
        }
    }

    /// Names receipt `id` after its call in `history`. A plugin tool's header
    /// comes from the Lua thread, so it may still be on its way. Then it is
    /// handed back to wait for.
    fn of_receipt(history: &[Message], id: &str) -> (Self, Option<HeaderFuture>) {
        let call = history
            .iter()
            .flat_map(Message::tool_uses)
            .find(|(call_id, _, _)| *call_id == id);
        let Some((_, tool, input)) = call else {
            return (Self::new(LOST_TOOL, None), None);
        };
        match ToolRegistry::global().start_header(tool, input) {
            Some(HeaderFuture::Ready(header)) => (Self::new(tool, Some(&header.text())), None),
            late => (Self::new(tool, None), late),
        }
    }
}

/// Work that goes on without the user. Both flags come from one lock on
/// purpose. Settling trades a receipt for its wake in a single step, and two
/// separate reads could land on either side of it, see neither, and make the
/// session look idle for a moment.
#[derive(Debug, PartialEq, Eq)]
pub struct Backlog {
    /// Some receipt's work still runs.
    pub running: bool,
    /// A notice waits to start a run, see [`SessionMailbox::claim_wake`].
    pub wake: bool,
}

/// The result of a background task, for the run that holds its receipt.
pub struct BackgroundNotice<'a> {
    pub text: String,
    pub display: Option<&'a str>,
    pub wake: bool,
    pub end: TaskEnd,
    /// `text` is markdown, see [`Message::markdown`].
    pub markdown: bool,
}

impl Mailbox {
    /// A full mailbox drops its oldest notice that answers no receipt. One
    /// that answers a receipt, even in part, is never dropped: the model waits
    /// for it, and nothing would tell it the result was lost. Each one comes
    /// from a moved call, so there are never many.
    fn push(&mut self, notice: Message, mut wake: bool) {
        let mut claimed = false;
        if self.pending.len() >= MAILBOX_CAPACITY
            && let Some(oldest) = self
                .pending
                .iter()
                .position(|queued| queued.notice.answers.is_none())
            && let Some(evicted) = self.pending.remove(oldest)
        {
            wake |= evicted.wake;
            claimed = evicted.claimed;
        }
        self.pending.push_back(Queued {
            notice,
            wake,
            claimed,
        });
    }

    fn wakes(&self) -> bool {
        self.pending.iter().any(|queued| queued.wake)
    }

    fn claim_wake(&mut self) -> bool {
        let wakes = self.wakes();
        for queued in &mut self.pending {
            queued.claimed |= mem::take(&mut queued.wake);
        }
        wakes
    }

    fn take(&mut self) -> Vec<Message> {
        let taken: Vec<Message> = self.pending.drain(..).map(|queued| queued.notice).collect();
        let settled = taken.iter().filter_map(Message::settles);
        self.delivering
            .extend(settled.map(|settled| settled.task.clone()));
        taken
    }

    /// How the tasks ended whose answer is queued.
    fn settled(&self) -> impl Iterator<Item = &TaskSettled> {
        self.pending
            .iter()
            .filter_map(|queued| queued.notice.settles())
    }

    fn unsettled(&self) -> impl Iterator<Item = &String> {
        self.outstanding
            .iter()
            .chain(self.settled().map(|settled| &settled.task))
    }

    /// Answers `id` with a quiet notice that its result is lost. It stays
    /// unsettled until a run drains it, so quitting before that keeps it.
    fn push_lost(&mut self, id: &str, label: &TaskLabel) {
        self.push(lost_notice(id, label), false);
    }

    /// A notice a run already read stays the way the model saw it.
    fn relabel_lost(&mut self, id: &str, label: &TaskLabel) {
        let lost = self.pending.iter_mut().find(|queued| {
            let settled = queued.notice.settles();
            settled.is_some_and(|settled| settled.task == id && settled.end == TaskEnd::Lost)
        });
        if let Some(queued) = lost {
            queued.notice = lost_notice(id, label);
        }
    }

    fn tracks(&self, id: &str) -> bool {
        self.outstanding.iter().any(|tracked| tracked == id)
    }

    /// Stops tracking `id` as running work. False when nothing tracked it.
    fn untrack(&mut self, id: &str) -> bool {
        let Some(index) = self.outstanding.iter().position(|tracked| tracked == id) else {
            return false;
        };
        self.outstanding.swap_remove(index);
        true
    }

    fn settle(&mut self, id: &str, notice: Option<BackgroundNotice<'_>>) {
        if !self.untrack(id) {
            tracing::debug!(id, "result of a background task nobody waits for");
            return;
        }
        if let Some(notice) = notice {
            let answer = TaskAnswer::Settles(settled(id, notice.end));
            self.push(
                answering(answer, notice.text, notice.display, notice.markdown),
                notice.wake,
            );
        }
    }
}

fn lost_notice(id: &str, label: &TaskLabel) -> Message {
    let (text, display) = notice(label, id, TaskEnd::Lost, TaskEnd::Lost, LOST_NOTICE_BODY);
    answering(
        TaskAnswer::Settles(settled(id, TaskEnd::Lost)),
        text,
        Some(&display),
        false,
    )
}

fn end_word(end: TaskEnd) -> &'static str {
    match end {
        TaskEnd::Finished => "finished",
        TaskEnd::Failed => "failed",
        TaskEnd::Cancelled => "cancelled",
        TaskEnd::Lost => "lost",
    }
}

/// Returns the text the model reads and the line the transcript shows. They
/// can disagree on the ending: a stopped command often exits with an error,
/// so the model reads `failed` while the user, who stopped it, sees
/// `cancelled`. [`notice_body`] parses the text back, so its shape lives
/// here alone.
fn notice(
    label: &TaskLabel,
    id: &str,
    read: TaskEnd,
    shown: TaskEnd,
    body: &str,
) -> (String, String) {
    let TaskLabel { tool, summary } = label;
    let (named, summarized) = summary
        .as_ref()
        .map(|summary| (format!(" ({summary})"), format!(": {summary}")))
        .unwrap_or_default();
    (
        format!(
            "{NOTICE_HEAD} {tool} {id}{named} {}{NOTICE_BODY_SEP}{body}",
            end_word(read)
        ),
        format!("{NOTICE_HEAD} {tool} {}{summarized}", end_word(shown)),
    )
}

/// The notice a moved call's final result becomes: the text the model reads,
/// the line the transcript shows, and how the task ended.
pub fn result_notice(
    label: &TaskLabel,
    id: &str,
    failed: bool,
    stopped: bool,
    output: &str,
) -> (String, String, TaskEnd) {
    let read = if failed {
        TaskEnd::Failed
    } else {
        TaskEnd::Finished
    };
    let shown = if stopped { TaskEnd::Cancelled } else { read };
    let (text, display) = notice(label, id, read, shown, output);
    (text, display, shown)
}

/// The part of a [`notice`] text after its head line, for a transcript line
/// that already names the task. Older builds did not squeeze the summary
/// onto one line, so a head that wraps is not trusted and the whole text
/// comes back.
pub fn notice_body(text: &str) -> &str {
    text.strip_prefix(NOTICE_HEAD)
        .and_then(|rest| rest.split_once(NOTICE_BODY_SEP))
        .filter(|(head, _)| !head.contains('\n'))
        .map_or(text, |(_, body)| body)
}

/// How a receipt names the task its call moved to.
pub fn receipt_tag(id: &str) -> String {
    format!("(task {id})")
}

fn observation(text: String, display: Option<&str>) -> Message {
    let mut message = Message::observation(text);
    message.display_text = display.and_then(notice_label);
    message
}

/// The answers in `cut` that the model waits for again with only `kept`, the
/// messages before it, left. Their receipts are in there, or in what a
/// compaction made a summary of.
fn cut_answers<'a>(
    kept: &'a [Message],
    cut: impl IntoIterator<Item = &'a Message> + Clone,
) -> impl Iterator<Item = &'a Message> {
    // A call can go before it got its receipt.
    let named = |message: &'a Message| {
        let calls = message.tool_uses().map(|(id, _, _)| id);
        calls.chain(message.receipts.iter().map(String::as_str))
    };
    let gone: HashSet<&str> = cut.clone().into_iter().flat_map(named).collect();
    let is_open = move |id: &String| {
        let is_kept = kept.iter().any(|message| message.receipts.contains(id));
        let is_summarized = !kept.is_empty() && !gone.contains(id.as_str());
        (is_kept || is_summarized) && !is_answered(kept, id)
    };
    cut.into_iter().filter(move |message| {
        let answered = message.answered();
        answered.is_some_and(|settled| is_open(&settled.task))
    })
}

/// Notes in `meta` that the answers `cut` takes from `kept` are owed again, for a
/// session no [`SessionMailbox`] gives them back to.
pub fn owe_cut_answers<'a>(
    meta: &mut SessionMeta,
    kept: &'a [Message],
    cut: impl IntoIterator<Item = &'a Message> + Clone,
) {
    for settled in cut_answers(kept, cut).filter_map(Message::settles) {
        if !meta.pending_background.contains(&settled.task) {
            meta.pending_background.push(settled.task.clone());
        }
    }
}

fn settled(task: &str, end: TaskEnd) -> TaskSettled {
    TaskSettled {
        task: task.to_owned(),
        end,
    }
}

fn answering(answer: TaskAnswer, text: String, display: Option<&str>, markdown: bool) -> Message {
    Message {
        answers: Some(answer),
        markdown,
        ..observation(text, display)
    }
}

#[derive(Debug, Error)]
pub enum MailboxError {
    #[error("session not live: {0}")]
    Session(MakiId),
    #[error("no live subagent with id {0}")]
    Task(String),
    #[error("a compaction is already pending")]
    AlreadyPending,
}

#[derive(Clone)]
pub struct SessionMailbox {
    session_id: MakiId,
    live: Arc<LiveSession>,
    /// The session this one is of, by [`Mailbox::opening`].
    opening: u64,
}

/// The chat's thinking and whether it plans, as the user has them right now, for the work
/// plugins start beside it. So that work never thinks harder than the user asked. We keep a
/// bool and not the mode on purpose. Handed to a background run, the mode would bring the plan
/// prompt along, plus a free pass to write the plan file.
///
/// It is there from before the session starts, and the host and the seed share it. So no work
/// finds a seed that has yet to hear of a switch.
#[derive(Default)]
pub struct ChatSettings(Mutex<(RequestOptions, bool)>);

/// What a session with these defaults asks of its model.
pub fn chat_options(defaults: &SessionDefaults) -> RequestOptions {
    RequestOptions {
        thinking: defaults.thinking.into(),
        fast: defaults.fast,
        ..RequestOptions::default()
    }
}

impl ChatSettings {
    pub fn new(opts: RequestOptions, mode: &AgentMode) -> Self {
        Self(Mutex::new((opts, is_planning(mode))))
    }

    pub fn set(&self, opts: RequestOptions, mode: &AgentMode) {
        *lock(&self.0) = (opts, is_planning(mode));
    }

    /// A thinking or fast switch leaves the mode as the last switch set it.
    pub fn set_opts(&self, opts: RequestOptions) {
        lock(&self.0).0 = opts;
    }

    pub fn set_mode(&self, mode: &AgentMode) {
        lock(&self.0).1 = is_planning(mode);
    }

    pub fn opts(&self) -> RequestOptions {
        lock(&self.0).0
    }

    fn plans(&self) -> bool {
        lock(&self.0).1
    }
}

fn is_planning(mode: &AgentMode) -> bool {
    mode.plan_path().is_some()
}

/// A plugin that starts a subagent outside of any tool call has no context
/// to clone, so it builds one from this.
pub struct AgentSeed {
    pub session_id: SessionRef,
    pub model_slot: Arc<ArcSwap<ModelSlot>>,
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
    pub permissions: Arc<PermissionManager>,
    /// The instruction file list background sessions resolve against. Starts
    /// at the built-in list and is swapped in by the owning loop's
    /// instruction reload.
    pub instruction_files: ArcSwap<Vec<String>>,
    pub mcp: Option<McpSession>,
    pub timeouts: Timeouts,
    pub file_access: Arc<FileAccess>,
    pub model_policy: Arc<ModelPolicy>,
    /// The session's own stream, where a host hears of the sessions plugins
    /// open on it by its id.
    pub events: EventSender,
    /// What those sessions bill, see [`SessionSpend::apart`].
    ///
    /// [`SessionSpend::apart`]: crate::SessionSpend::apart
    pub apart: Arc<RunLedger>,
    /// The session's, which those sessions share.
    pub call_ids: CallIds,
    pub chat: Arc<ChatSettings>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One line, cut on a character boundary, or `None` when nothing is left.
fn notice_label(text: &str) -> Option<String> {
    let line = one_line(text);
    let label = line[..line.floor_char_boundary(NOTICE_DISPLAY_MAX_BYTES)].trim_end();
    (!label.is_empty()).then(|| label.to_owned())
}

impl SessionMailbox {
    pub fn register(session_id: MakiId) -> Self {
        let mut sessions = lock(&LIVE_SESSIONS);
        if let Some(live) = sessions.get(&session_id).and_then(Weak::upgrade) {
            return Self::of(session_id, live);
        }

        let live = Arc::new(LiveSession::default());
        sessions.insert(session_id, Arc::downgrade(&live));
        Self::of(session_id, live)
    }

    fn of(session_id: MakiId, live: Arc<LiveSession>) -> Self {
        let opening = lock(&live.mailbox).opening;
        Self {
            session_id,
            live,
            opening,
        }
    }

    /// `display` becomes the observation's transcript line, shown and saved
    /// once an agent run accepts it. The model only ever reads `text`.
    pub fn notify(
        session_id: MakiId,
        text: String,
        display: Option<&str>,
        wake: bool,
    ) -> Result<(), MailboxError> {
        let mailbox = Self::open(session_id)?;
        mailbox.change(|state| state.push(observation(text, display), wake));
        Ok(())
    }

    /// Like [`Self::notify`], for the subagent behind `task_id`.
    pub fn notify_task(
        session_id: MakiId,
        task_id: &str,
        text: String,
        display: Option<&str>,
        wake: bool,
    ) -> Result<(), MailboxError> {
        Self::of_task(session_id, task_id)?
            .change(|state| state.push(observation(text, display), wake));
        Ok(())
    }

    fn of_task(session_id: MakiId, task_id: &str) -> Result<Self, MailboxError> {
        lock(&LIVE_TASKS)
            .get(&(session_id, task_id.to_owned()))
            .cloned()
            .ok_or_else(|| MailboxError::Task(task_id.to_owned()))
    }

    /// Makes `task_id` of `parent` reachable through [`Self::notify_task`].
    pub fn track_task(&self, task_id: &str, parent: MakiId) {
        lock(&LIVE_TASKS).insert((parent, task_id.to_owned()), self.clone());
    }

    /// Goes by the mailbox and not by the task id, which siblings can share.
    pub fn untrack_task(&self) {
        lock(&LIVE_TASKS).retain(|_, mailbox| !Arc::ptr_eq(&mailbox.live, &self.live));
    }

    /// Queues a compaction for `session_id`. A running agent applies it
    /// before its next model request, an idle one right away. While one sits
    /// unclaimed, a repeat request fails.
    pub fn request_compact(
        session_id: MakiId,
        instructions: Option<String>,
    ) -> Result<(), MailboxError> {
        Self::open(session_id)?.queue_compact(CompactRequest {
            instructions,
            deferred: false,
        })
    }

    /// [`Self::request_compact`] for a live subagent of `session_id`, whose
    /// own run then claims it.
    pub fn request_compact_task(
        session_id: MakiId,
        task_id: &str,
        instructions: Option<String>,
    ) -> Result<(), MailboxError> {
        Self::of_task(session_id, task_id)?.queue_compact(CompactRequest {
            instructions,
            deferred: false,
        })
    }

    fn queue_compact(&self, request: CompactRequest) -> Result<(), MailboxError> {
        self.change(|mailbox| {
            if mailbox.closed {
                return Err(MailboxError::Session(self.session_id));
            }
            if mailbox.compact.is_some() {
                return Err(MailboxError::AlreadyPending);
            }
            mailbox.compact = Some(request);
            Ok(())
        })
    }

    /// Takes the pending compaction request. One taker wins, so a host and
    /// a run cannot compact twice.
    pub fn take_compact(&self) -> Option<CompactRequest> {
        self.own()?.compact.take()
    }

    /// The last thing a session asks before it ends: under one lock, takes the
    /// queued request or closes the mailbox, so a request made after this
    /// fails with [`MailboxError::Session`] instead of vanishing.
    pub fn take_compact_or_close(&self) -> Option<CompactRequest> {
        let mut mailbox = self.own()?;
        let request = mailbox.compact.take();
        mailbox.closed |= request.is_none();
        request
    }

    /// Drops the queued request. Called when a compaction lands, because that
    /// compaction answers the request, whatever asked for it.
    pub fn settle_compact(&self) {
        lock(&self.live.mailbox).compact = None;
    }

    /// Puts a taken request back, unless a newer one arrived meanwhile.
    pub fn requeue_compact(&self, request: CompactRequest) {
        self.change(|mailbox| {
            mailbox.compact.get_or_insert(request);
        });
    }

    /// Whether something in here starts a run of an idle session: a compaction, and
    /// a notice that wakes if `wakes`.
    pub fn is_due(&self, wakes: bool) -> bool {
        self.own()
            .is_some_and(|mailbox| mailbox.compact.is_some() || wakes && mailbox.wakes())
    }

    /// Waits until something [is due](Self::is_due), and takes nothing.
    pub async fn due(&self, wakes: bool) {
        loop {
            let notified = self.live.changed.notified();
            if self.is_due(wakes) {
                return;
            }
            notified.await;
        }
    }

    /// Waits until no background work is out and none of its results wakes.
    pub async fn rests(&self) {
        loop {
            let notified = self.live.changed.notified();
            let Backlog { running, wake } = self.backlog();
            if !running && !wake {
                return;
            }
            notified.await;
        }
    }

    /// The mailbox of a live session, never a new one.
    pub fn open(session_id: MakiId) -> Result<Self, MailboxError> {
        let mut sessions = lock(&LIVE_SESSIONS);
        let Some(live) = sessions.get(&session_id).and_then(Weak::upgrade) else {
            sessions.remove(&session_id);
            return Err(MailboxError::Session(session_id));
        };
        Ok(Self::of(session_id, live))
    }

    pub fn session_id(&self) -> MakiId {
        self.session_id
    }

    pub fn drain(&self) -> Vec<Message> {
        self.own()
            .map(|mut mailbox| mailbox.take())
            .unwrap_or_default()
    }

    /// Whether a notice waits to start a run, asked by who then sends that run. Each
    /// one wakes once. They stay in here until the run lands them, so a rewind on the
    /// way there still takes out those it cuts, and a run that never starts loses none.
    pub fn claim_wake(&self) -> bool {
        self.own().is_some_and(|mut mailbox| mailbox.claim_wake())
    }

    /// The session ends. If the run that [`Self::claim_wake`] was asked for is still on
    /// its way, what it never lands starts one again for whoever takes the mailbox over.
    pub fn give_back_wake(&self) {
        if let Some(mut mailbox) = self.own() {
            for queued in &mut mailbox.pending {
                queued.wake |= mem::take(&mut queued.claimed);
            }
        }
        self.live.changed.notify_waiters();
    }

    /// The run that [`Self::claim_wake`] was asked for is over, or its user stopped it.
    /// What it did not land waits for his next prompt, and nobody gives that wake back.
    pub fn end_wake(&self) {
        if let Some(mut mailbox) = self.own() {
            for queued in &mut mailbox.pending {
                queued.claimed = false;
            }
        }
    }

    /// The user stopped what [is due](Self::is_due), or the run on its way to it. The
    /// notices wait for his next prompt, and nothing compacts.
    pub fn drop_due(&self, wakes: bool) {
        let Some(mut mailbox) = self.own() else {
            return;
        };
        mailbox.compact = None;
        for queued in mailbox.pending.iter_mut().filter(|_| wakes) {
            queued.wake = false;
            queued.claimed = false;
        }
    }

    pub fn has_notices(&self) -> bool {
        !lock(&self.live.mailbox).pending.is_empty()
    }

    /// The model holds a receipt for `id` and waits for its result. `false`
    /// once [`Self::close`]d: nobody would read the result.
    pub fn track(&self, id: &str) -> bool {
        let Some(mut mailbox) = self.own().filter(|mailbox| !mailbox.closed) else {
            return false;
        };
        if !mailbox.tracks(id) {
            mailbox.outstanding.push(id.to_owned());
        }
        true
    }

    pub fn close(&self) {
        if let Some(mut mailbox) = self.own() {
            mailbox.closed = true;
        }
    }

    /// The next session under this id takes the mailbox over, from one that closed it or from
    /// one that hangs. That one may go on, and from here on it takes nothing and ends nothing.
    pub fn reopen(&mut self) {
        let mut mailbox = lock(&self.live.mailbox);
        mailbox.closed = false;
        mailbox.opening += 1;
        self.opening = mailbox.opening;
    }

    /// For what only the session itself does. `None` once the next one has the mailbox.
    fn own(&self) -> Option<MutexGuard<'_, Mailbox>> {
        let mailbox = lock(&self.live.mailbox);
        (mailbox.opening == self.opening).then_some(mailbox)
    }

    /// The work behind `id` ended. `None` when the model already has the
    /// answer (its own stop waited for it). A notice for a receipt nobody
    /// tracks is dropped, so a result never answers a call the model no
    /// longer made.
    pub fn settle(&self, id: &str, notice: Option<BackgroundNotice<'_>>) {
        self.settle_telling(id, notice, || {});
    }

    /// [`Self::settle`] that has `tell` send the end to the host, whoever tracks `id`.
    /// It runs under the lock and may only send: a host that hears of the end finds
    /// the result in here, and whoever waits for the last receipt, and may end the
    /// session then, sees it settled only once the end is on its way.
    pub fn settle_telling(
        &self,
        id: &str,
        notice: Option<BackgroundNotice<'_>>,
        tell: impl FnOnce(),
    ) {
        self.release_call(id);
        self.change(|state| {
            state.settle(id, notice);
            tell();
        });
    }

    /// Answers part of `id`'s work early, while the rest still runs. Like
    /// [`Self::settle`], it drops the answer when nobody tracks `id`, and then
    /// says `false`.
    pub fn report_part(&self, id: &str, notice: BackgroundNotice<'_>) -> bool {
        self.change(|state| {
            if !state.tracks(id) {
                tracing::debug!(id, "part of a background task nobody waits for");
                return false;
            }
            let answer = TaskAnswer::Part(settled(id, notice.end));
            state.push(
                answering(answer, notice.text, notice.display, notice.markdown),
                notice.wake,
            );
            true
        })
    }

    /// Makes a model call stoppable by [`Self::cancel_call`] while it runs. A call
    /// that moved stays so until its work settles here.
    pub fn hold_call(&self, call: &Arc<CallScope>) -> CallHold {
        let id = call.id().to_owned();
        lock(&self.live.calls).insert(id.clone(), Arc::clone(call));
        CallHold {
            mailbox: Some(self.clone()),
            id,
        }
    }

    /// The user stops the running call `id`, moved or not, with the sessions
    /// under it, and nothing else. `false` when no call of this session runs
    /// under that id.
    pub fn cancel_call(&self, id: &str) -> bool {
        let call = self.release_call(id);
        call.inspect(|call| call.stop(Cutter::User)).is_some()
    }

    /// Handed out, so the lock is free by the time the scope drops.
    fn release_call(&self, id: &str) -> Option<Arc<CallScope>> {
        lock(&self.live.calls).remove(id)
    }

    /// The receipt for `id` left the history (a rewind): nothing may answer it.
    pub fn forget(&self, id: &str) {
        self.change(|state| {
            state.untrack(id);
            state.delivering.retain(|taken| taken != id);
            state.pending.retain(|queued| {
                let answered = queued.notice.answered();
                answered.is_none_or(|settled| settled.task != id)
            });
        });
    }

    /// [`Self::forget`] for each call in `cut`, the messages a rewind took.
    pub fn forget_calls(&self, cut: &[Message]) {
        for (id, ..) in cut.iter().flat_map(Message::tool_uses) {
            self.forget(id);
        }
    }

    /// A rewind left nothing of the chat, not even the summary that knew of a call
    /// it no longer names. So no answer is owed any more. What a plugin says on its
    /// own answers no call, and stays.
    pub fn forget_every_call(&self) {
        self.change(|state| {
            state.outstanding.clear();
            state.delivering.clear();
            state
                .pending
                .retain(|queued| queued.notice.answers.is_none());
        });
    }

    /// Queues the answers again that a rewind to `kept` takes with `cut`. They
    /// come ahead of what is queued, and wake nobody: the user rewound to say
    /// something. Call it before anyone hears of the cut, so whoever stores the
    /// session finds them owed.
    pub fn put_back(&self, kept: &[Message], cut: &[Message]) {
        let answers: Vec<Message> = cut_answers(kept, cut)
            .map(|answer| Message {
                created_at: None,
                compaction: None,
                message_id: None,
                ..answer.clone()
            })
            .collect();
        self.change(|state| {
            for answer in answers.into_iter().rev() {
                let is_open =
                    |settled: &TaskSettled| state.unsettled().any(|id| *id == settled.task);
                if !answer.settles().is_some_and(is_open) {
                    state.pending.push_front(Queued {
                        notice: answer,
                        wake: false,
                        claimed: false,
                    });
                }
            }
        });
    }

    /// Every receipt whose answer is not in a run's history yet.
    pub fn unsettled(&self) -> Vec<String> {
        lock(&self.live.mailbox).unsettled().cloned().collect()
    }

    /// [`Self::unsettled`], and every answer a run took that `history` does
    /// not have yet. A session file written in between must still say it is
    /// owed, or a crash leaves the model waiting for it forever.
    pub fn owed(&self, history: &[Message]) -> Vec<String> {
        let mailbox = lock(&self.live.mailbox);
        let mut owed: Vec<String> = mailbox.unsettled().cloned().collect();
        for id in &mailbox.delivering {
            if !is_answered(history, id) && !owed.contains(id) {
                owed.push(id.clone());
            }
        }
        owed
    }

    /// The history of a run took in the answer for `id`.
    pub fn landed(&self, id: &str) {
        let delivering = &mut lock(&self.live.mailbox).delivering;
        if let Some(landed) = delivering.iter().position(|taken| taken == id) {
            delivering.remove(landed);
        }
    }

    /// How the answer still queued for `id` says its task ended. `None` while
    /// the work runs or once a run took the answer.
    pub fn queued_end(&self, id: &str) -> Option<TaskEnd> {
        lock(&self.live.mailbox)
            .settled()
            .find(|settled| settled.task == id)
            .map(|settled| settled.end)
    }

    /// Background work still running for this mailbox's receipts.
    pub fn outstanding(&self) -> usize {
        lock(&self.live.mailbox).outstanding.len()
    }

    /// A copy, so nobody calls back into the mailbox while it is locked.
    pub fn outstanding_receipts(&self) -> Vec<String> {
        lock(&self.live.mailbox).outstanding.clone()
    }

    pub fn backlog(&self) -> Backlog {
        let mailbox = lock(&self.live.mailbox);
        Backlog {
            running: !mailbox.outstanding.is_empty(),
            wake: mailbox.wakes(),
        }
    }

    /// The receipts a stored session left unsettled, each answered with a
    /// quiet notice that its result is lost. One this process still tracks is
    /// skipped: its work runs here, or [`Self::lose`] already answered it. So is
    /// one `history` answers: a write cut short can keep the answer and lose the
    /// record that it came.
    ///
    /// On a resume the plugins are still loading when this runs, so a plugin
    /// tool cannot name its call yet. The notice goes out with just the tool
    /// name and picks up the summary when the plugin answers. A host that
    /// goes away first answers with the tool name, so no task waits on a dead
    /// host.
    pub fn restore_lost(&self, ids: &[String], history: &[Message]) {
        let late = self.change(|state| {
            let mut late = Vec::new();
            for id in ids {
                if state.unsettled().any(|unsettled| unsettled == id) || is_answered(history, id) {
                    continue;
                }
                let (label, header) = TaskLabel::of_receipt(history, id);
                state.push_lost(id, &label);
                if let Some(header) = header {
                    late.push((id.clone(), label.tool, header));
                }
            }
            late
        });
        for (id, tool, header) in late {
            let mailbox = self.clone();
            tokio::spawn(async move {
                let label = TaskLabel::new(&tool, Some(&header.await.text()));
                mailbox.change(|state| state.relabel_lost(&id, &label));
            });
        }
    }

    /// The work behind `id` died without a result, with the plugin host that
    /// ran it (`/reload`, exit). Nothing else would ever settle it.
    pub fn lose(&self, id: &str, label: &TaskLabel) {
        self.release_call(id);
        self.change(|state| {
            if state.untrack(id) {
                state.push_lost(id, label);
            }
        });
    }

    /// The notices of the next wake, waiting for one while background work is
    /// out, for an agent whose caller waits on its answer. Once nothing is out,
    /// no later run of it would read a quiet notice, like the cut output of a
    /// call the user stopped, so that is its last wake, and then `None`.
    pub async fn next_wake(&self) -> Option<Vec<Message>> {
        loop {
            let notified = self.live.changed.notified();
            {
                let mut mailbox = lock(&self.live.mailbox);
                if mailbox.wakes() {
                    return Some(mailbox.take());
                }
                if mailbox.outstanding.is_empty() {
                    return (!mailbox.pending.is_empty()).then(|| mailbox.take());
                }
            }
            notified.await;
        }
    }

    fn change<T>(&self, apply: impl FnOnce(&mut Mailbox) -> T) -> T {
        let changed = apply(&mut lock(&self.live.mailbox));
        self.live.changed.notify_waiters();
        changed
    }

    /// The registry only keeps a weak link, so the caller has to hold on to
    /// the seed. The file locks carry over from a session before that hangs, because
    /// background sessions opened there still edit through the old ones, and their edits
    /// have to keep taking turns with the new loop's.
    pub fn publish_seed(&self, mut seed: AgentSeed) -> Arc<AgentSeed> {
        let mut published = lock(&self.live.seed);
        if let Some(previous) = published.upgrade() {
            seed.file_access = previous.file_access.sharing_locks();
        }
        let seed = Arc::new(seed);
        *published = Arc::downgrade(&seed);
        seed
    }
}

/// A call's place in [`SessionMailbox::hold_call`]. Dropping it releases the
/// place, so a call that returns or is aborted leaves nothing to stop.
pub struct CallHold {
    mailbox: Option<SessionMailbox>,
    id: String,
}

impl CallHold {
    /// The call moved to the background: its place stays until its work
    /// settles in the mailbox.
    pub fn moved(mut self) {
        self.mailbox = None;
    }
}

impl Drop for CallHold {
    fn drop(&mut self) {
        if let Some(mailbox) = &self.mailbox {
            mailbox.release_call(&self.id);
        }
    }
}

impl Drop for SessionMailbox {
    fn drop(&mut self) {
        if Arc::strong_count(&self.live) != 1 {
            return;
        }
        let weak = Arc::downgrade(&self.live);
        let mut sessions = lock(&LIVE_SESSIONS);
        if Arc::strong_count(&self.live) == 1
            && sessions
                .get(&self.session_id)
                .is_some_and(|registered| registered.ptr_eq(&weak))
        {
            sessions.remove(&self.session_id);
        }
    }
}

impl AgentSeed {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: SessionRef,
        model_slot: Arc<ArcSwap<ModelSlot>>,
        config: AgentConfig,
        tool_output_lines: ToolOutputLines,
        permissions: Arc<PermissionManager>,
        mcp: Option<McpSession>,
        timeouts: Timeouts,
        model_policy: Arc<ModelPolicy>,
        events: EventSender,
        apart: Arc<RunLedger>,
        call_ids: CallIds,
        chat: Arc<ChatSettings>,
    ) -> Self {
        Self {
            session_id,
            model_slot,
            config,
            tool_output_lines,
            permissions,
            mcp,
            timeouts,
            file_access: FileAccess::fresh(),
            model_policy,
            events,
            apart,
            call_ids,
            chat,
            instruction_files: ArcSwap::from_pointee(default_instruction_files()),
        }
    }

    /// `None` when the session is closed or has no interactive loop, like a
    /// headless or ACP run.
    pub fn live(session_id: MakiId) -> Option<Arc<Self>> {
        let live = lock(&LIVE_SESSIONS).get(&session_id)?.upgrade()?;
        lock(&live.seed).upgrade()
    }

    /// Why background work for `chat` may not change a file right now.
    ///
    /// That work always runs in build mode, but plan mode still means "leave
    /// my files alone". So every write asks here, and a switch to plan mode
    /// also covers the next write of a prompt that is already running. A chat
    /// that is gone can't say it isn't planning, so that is a no too.
    pub fn background_write_block(chat: MakiId) -> Option<String> {
        let Some(seed) = Self::live(chat) else {
            return Some(MailboxError::Session(chat).to_string());
        };
        seed.chat
            .plans()
            .then(|| BACKGROUND_PLAN_WRITE_DENIED.to_owned())
    }

    /// No chat shows this work, so its events go to a channel nobody reads.
    /// Nobody can answer a permission prompt either, so there is no answer
    /// channel and `enforce` denies the call instead of waiting.
    pub fn tool_context(&self, cancel: CancelToken) -> ToolContext {
        let (sink, _) = unbounded_channel();
        let slot = self.model_slot.load();
        ToolContext {
            provider: Arc::clone(&slot.provider),
            model: Arc::new(slot.model.clone()),
            session_id: Some(self.session_id.clone()),
            background_for: BackgroundFor::Chat(self.session_id.id()),
            mcp: self.mcp.clone(),
            config: self.config.clone(),
            tool_output_lines: self.tool_output_lines,
            timeouts: self.timeouts,
            opts: self.chat.opts(),
            model_policy: Arc::clone(&self.model_policy),
            instruction_files: self.instruction_files.load_full(),
            ledger: Arc::clone(&self.apart),
            call_ids: self.call_ids.clone(),
            ..interpreter_ctx(
                &AgentMode::Build,
                &EventSender::new(sink, UNATTENDED_RUN_ID),
                cancel,
                Arc::clone(&self.permissions),
                self.file_access.sharing_locks(),
                None,
                Arc::clone(ToolRegistry::global_arc()),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use futures::FutureExt;
    use maki_config::ThinkingDisplay;
    use maki_providers::{ContentBlock, Role, ThinkingConfig};
    use test_case::test_case;

    use super::*;
    use crate::tools::FileKey;
    use crate::tools::test_support::{foreign_edit, stub_seed};

    const CHAT_OPTS: RequestOptions = RequestOptions {
        thinking: ThinkingConfig::Adaptive,
        fast: true,
        display: ThinkingDisplay::Summarized,
    };
    const PLAN_FILE: &str = "/tmp/plan.md";
    const EDITED_FILE: &str = "foo.rs";
    const NOTICE_BODY: &str = "child finished";
    const COMPACT_INSTRUCTIONS: &str = "keep the open questions";
    const LABEL_HEAD: &str = "Background agent finished:";
    const WIDE_CHAR: &str = "é";

    fn text(message: &Message) -> &str {
        message.first_text_content().unwrap()
    }

    #[test]
    fn notify_cuts_the_label_to_one_line_on_a_char_boundary() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let wide = WIDE_CHAR.repeat(NOTICE_DISPLAY_MAX_BYTES);
        let kept = (NOTICE_DISPLAY_MAX_BYTES - LABEL_HEAD.len() - 1) / WIDE_CHAR.len();
        let expected = format!("{LABEL_HEAD} {}", WIDE_CHAR.repeat(kept));
        assert_eq!(
            expected.len(),
            NOTICE_DISPLAY_MAX_BYTES - 1,
            "the byte limit must fall inside a character"
        );
        let label = format!("{LABEL_HEAD}\n {wide}");

        SessionMailbox::notify(id, NOTICE_BODY.into(), Some(&label), false).unwrap();

        let message = mailbox.drain().remove(0);
        assert_eq!(message.display_text, Some(expected));
        assert_eq!(text(&message), NOTICE_BODY);
    }

    #[test_case(None ; "absent")]
    #[test_case(Some(" \n ") ; "blank")]
    fn notify_leaves_a_notice_without_a_label_unlabelled(label: Option<&str>) {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);

        SessionMailbox::notify(id, NOTICE_BODY.into(), label, false).unwrap();

        let message = mailbox.drain().remove(0);
        assert_eq!(message.display_text, None);
        assert_eq!(text(&message), NOTICE_BODY);
    }

    #[test]
    fn notifications_drain_in_order_and_clear_wake() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, "first".into(), None, true).unwrap();
        SessionMailbox::notify(id, "second".into(), None, true).unwrap();

        let messages = mailbox.drain();
        assert_eq!(
            messages.iter().map(text).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert!(messages.iter().all(Message::is_observation));
        assert!(!mailbox.claim_wake());
    }

    #[test]
    fn quiet_notifications_do_not_claim_a_wake() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, "built".into(), None, false).unwrap();

        assert!(!mailbox.claim_wake());
        assert_eq!(mailbox.drain().len(), 1);
    }

    #[test]
    fn a_claimed_wake_leaves_every_message_to_its_run() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, "quiet".into(), None, false).unwrap();
        SessionMailbox::notify(id, "wake".into(), None, true).unwrap();

        assert!(mailbox.claim_wake());
        assert!(!mailbox.claim_wake());
        let messages = mailbox.drain();
        assert_eq!(
            messages.iter().map(text).collect::<Vec<_>>(),
            ["quiet", "wake"]
        );
    }

    #[test]
    fn notifications_drop_the_oldest_message_at_capacity() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        for index in 0..=MAILBOX_CAPACITY {
            SessionMailbox::notify(id, index.to_string(), None, false).unwrap();
        }

        let messages = mailbox.drain();
        assert_eq!(messages.len(), MAILBOX_CAPACITY);
        assert_eq!(text(&messages[0]), "1");
        assert_eq!(text(messages.last().unwrap()), MAILBOX_CAPACITY.to_string());
    }

    #[test]
    fn registrations_for_the_same_id_share_state() {
        let id = MakiId::generate();
        let first = SessionMailbox::register(id);
        let second = SessionMailbox::register(id);
        SessionMailbox::notify(id, "built".into(), None, false).unwrap();

        assert_eq!(second.drain().len(), 1);
        assert!(first.drain().is_empty());
    }

    #[test]
    fn dropping_the_last_registration_closes_the_mailbox() {
        let id = MakiId::generate();
        drop(SessionMailbox::register(id));

        assert!(!lock(&LIVE_SESSIONS).contains_key(&id));
        assert!(SessionMailbox::notify(id, "late".into(), None, false).is_err());
    }

    #[test]
    fn dropping_one_registration_keeps_the_shared_mailbox() {
        let id = MakiId::generate();
        let first = SessionMailbox::register(id);
        let second = SessionMailbox::register(id);

        drop(first);

        assert!(lock(&LIVE_SESSIONS).contains_key(&id));
        SessionMailbox::notify(id, "built".into(), None, false).unwrap();
        assert_eq!(second.drain().len(), 1);
    }

    #[test]
    fn stale_drop_does_not_remove_a_replacement() {
        let id = MakiId::generate();
        let stale = SessionMailbox::register(id);
        let replacement = SessionMailbox::of(id, Arc::new(LiveSession::default()));
        lock(&LIVE_SESSIONS).insert(id, Arc::downgrade(&replacement.live));

        drop(stale);
        SessionMailbox::notify(id, "built".into(), None, false).unwrap();

        assert_eq!(replacement.drain().len(), 1);
    }

    #[test]
    fn legacy_and_canonical_ids_address_the_same_mailbox() {
        let legacy: MakiId = "01965087-4c71-7f00-8000-000000000001".parse().unwrap();
        let canonical: MakiId = legacy.to_string().parse().unwrap();
        let mailbox = SessionMailbox::register(legacy);
        SessionMailbox::notify(canonical, "built".into(), None, false).unwrap();

        assert_eq!(mailbox.drain().len(), 1);
    }

    const TASK_ID: &str = "toolu_bg";
    const OTHER_TASK_ID: &str = "toolu_other";
    const KEPT_TASK_ID: &str = "toolu_quiet";
    const GIVEN_BACK: &str = "a cut gives back the answers to the receipts it left, and no other";
    const WAKE_LEFT: &str = "a notice that is gone must start no run";
    const TOOL: &str = "bash";
    const SUMMARY: &str = "Run the (slow) tests: all of them";
    const LOST_IS_QUIET: &str = "a lost notice must not wake";
    const QUIET_NOTICE: &str = "quiet";
    const TAKEN_OWED: &str = "an answer no history has yet is still owed";
    const LANDED_PAID: &str = "an answer in the history is owed no more";
    const ANSWERED_LOST: &str = "a task whose answer the model read is not lost";

    /// A session that hangs goes on once the next one has its mailbox.
    #[test]
    fn a_session_takes_and_ends_nothing_of_the_next_one() {
        let id = MakiId::generate();
        let mut old = SessionMailbox::register(id);
        old.reopen();
        let mut new = old.clone();
        new.reopen();
        assert!(new.track(TASK_ID));
        new.settle(TASK_ID, result(true));
        SessionMailbox::request_compact(id, None).unwrap();

        assert!(!old.is_due(true));
        assert!(!old.claim_wake());
        assert!(old.take_compact_or_close().is_none());
        assert!(old.drain().is_empty());
        old.drop_due(true);
        old.close();
        assert!(!old.track(KEPT_TASK_ID));
        assert!(new.track(OTHER_TASK_ID));
        assert!(new.take_compact().is_some());

        assert!(new.claim_wake());
        old.give_back_wake();
        assert!(!new.claim_wake());
        old.end_wake();
        new.give_back_wake();
        assert!(new.claim_wake());
    }

    fn result(wake: bool) -> Option<BackgroundNotice<'static>> {
        Some(BackgroundNotice {
            markdown: false,
            text: NOTICE_BODY.into(),
            display: None,
            wake,
            end: TaskEnd::Finished,
        })
    }

    /// Nobody sees the result without its end on the way, or the other way around.
    #[test_case(TASK_ID, true ; "tracked")]
    #[test_case(OTHER_TASK_ID, false ; "nobody_waits_for_it")]
    fn the_end_of_a_task_is_told_under_the_lock(id: &str, wakes: bool) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let mut is_locked = None;

        mailbox.settle_telling(id, result(true), || {
            is_locked = Some(mailbox.live.mailbox.try_lock().is_err());
        });

        assert_eq!(is_locked, Some(true));
        assert_eq!(mailbox.backlog().wake, wakes);
    }

    #[test]
    fn settled_notice_stays_unsettled_until_a_run_drains_it() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        assert_eq!(mailbox.unsettled(), [TASK_ID]);
        assert_eq!(
            mailbox.backlog(),
            Backlog {
                running: true,
                wake: false
            }
        );

        mailbox.settle(TASK_ID, result(true));
        assert_eq!(
            mailbox.backlog(),
            Backlog {
                running: false,
                wake: true
            }
        );
        assert_eq!(mailbox.unsettled(), [TASK_ID]);

        assert!(mailbox.claim_wake());
        assert_eq!(mailbox.unsettled(), [TASK_ID]);

        assert_eq!(text(&mailbox.drain()[0]), NOTICE_BODY);
        assert!(mailbox.unsettled().is_empty());
    }

    #[test_case(|_| {}, true ; "never_landed")]
    #[test_case(|mailbox| drop(mailbox.drain()), false ; "landed")]
    #[test_case(|mailbox| mailbox.forget(TASK_ID), false ; "forgotten")]
    #[test_case(SessionMailbox::end_wake, false ; "over")]
    fn a_wake_given_back_starts_a_run_for_what_never_landed(
        meanwhile: fn(&SessionMailbox),
        wakes: bool,
    ) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        mailbox.settle(TASK_ID, result(true));
        assert!(mailbox.claim_wake());
        meanwhile(&mailbox);
        SessionMailbox::notify(mailbox.session_id(), QUIET_NOTICE.into(), None, false).unwrap();

        mailbox.give_back_wake();

        assert_eq!(mailbox.claim_wake(), wakes);
    }

    #[test_case(false ; "waiting")]
    #[test_case(true ; "claimed")]
    fn what_was_due_and_dropped_starts_nothing(claimed: bool) {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, NOTICE_BODY.into(), None, true).unwrap();
        SessionMailbox::request_compact(id, None).unwrap();
        if claimed {
            assert!(mailbox.claim_wake());
        }

        mailbox.drop_due(true);
        mailbox.give_back_wake();

        assert!(!mailbox.is_due(true));
        assert!(mailbox.has_notices());
    }

    /// The model has yet to read what is left, whichever notice asked for the run.
    #[test_case(false ; "waiting")]
    #[test_case(true ; "claimed")]
    fn a_full_mailbox_keeps_the_wake_of_the_notice_it_drops(claimed: bool) {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, NOTICE_BODY.into(), None, true).unwrap();
        if claimed {
            assert!(mailbox.claim_wake());
        }
        for _ in 0..MAILBOX_CAPACITY {
            SessionMailbox::notify(id, QUIET_NOTICE.into(), None, false).unwrap();
        }

        mailbox.give_back_wake();

        assert!(mailbox.claim_wake());
    }

    /// Between a run taking an answer and its history having it, a crash would
    /// leave a file that says the model got it.
    #[test]
    fn an_answer_a_run_took_is_owed_until_its_history_has_it() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        mailbox.track(OTHER_TASK_ID);
        mailbox.settle(TASK_ID, result(false));

        let taken = mailbox.drain();
        assert_eq!(mailbox.unsettled(), [OTHER_TASK_ID]);
        assert_eq!(mailbox.owed(&[]), [OTHER_TASK_ID, TASK_ID], "{TAKEN_OWED}");
        assert_eq!(mailbox.owed(&taken), [OTHER_TASK_ID], "{LANDED_PAID}");

        mailbox.landed(TASK_ID);
        assert_eq!(mailbox.owed(&[]), [OTHER_TASK_ID], "{LANDED_PAID}");
    }

    /// A write cut short can keep an answer and lose the record that it came.
    /// Older sessions can hold an id twice, so only the last receipt counts.
    #[test_case(&[false, true], &[] ; "answered")]
    #[test_case(&[false, true, false], &[TASK_ID] ; "answered_then_moved_again")]
    #[test_case(&[false], &[TASK_ID] ; "never_answered")]
    fn restore_lost_skips_what_the_history_answers(answers: &[bool], lost: &[&str]) {
        let history: Vec<Message> = answers
            .iter()
            .map(|&is_answer| match is_answer {
                true => answering(
                    TaskAnswer::Settles(settled(TASK_ID, TaskEnd::Finished)),
                    NOTICE_BODY.into(),
                    None,
                    false,
                ),
                false => Message {
                    receipts: vec![TASK_ID.into()],
                    ..Message::user(NOTICE_BODY.into())
                },
            })
            .collect();
        let mailbox = SessionMailbox::register(MakiId::generate());

        mailbox.restore_lost(&[TASK_ID.to_owned()], &history);

        assert_eq!(mailbox.unsettled(), lost, "{ANSWERED_LOST}");
    }

    fn receipt(id: &str) -> Message {
        Message {
            receipts: vec![id.into()],
            ..Message::user(NOTICE_BODY.into())
        }
    }

    /// The model still holds the receipt, and the cut took its answer. It comes
    /// back once, ahead of what is newer, and as a message nobody saw yet.
    #[test]
    fn a_rewind_gives_back_the_answers_it_took() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        for id in [TASK_ID, OTHER_TASK_ID, KEPT_TASK_ID] {
            mailbox.track(id);
        }
        assert!(mailbox.report_part(TASK_ID, result(true).unwrap()));
        mailbox.settle(TASK_ID, result(true));
        let mut cut = mailbox.drain();
        cut[1].message_id = Some(NOTICE_BODY.into());
        cut.push(receipt(OTHER_TASK_ID));
        mailbox.settle(OTHER_TASK_ID, result(true));
        cut.extend(mailbox.drain());
        mailbox.settle(KEPT_TASK_ID, result(false));
        let kept = [receipt(TASK_ID)];

        mailbox.put_back(&kept, &cut);
        assert!(!mailbox.backlog().wake, "{GIVEN_BACK}");
        let again = mailbox.drain();
        let answered: Vec<&str> = again
            .iter()
            .map(|notice| notice.answered().unwrap().task.as_str())
            .collect();
        assert_eq!(answered, [TASK_ID, TASK_ID, KEPT_TASK_ID], "{GIVEN_BACK}");
        assert!(again.iter().all(|notice| notice.message_id.is_none()));

        // The host hears only now that it landed the first time.
        for still_owed in [true, false] {
            mailbox.landed(TASK_ID);
            let is_owed = mailbox.owed(&kept).iter().any(|id| id == TASK_ID);
            assert_eq!(is_owed, still_owed, "{GIVEN_BACK}");
        }
    }

    /// The model still knows of the task from the summary, as it does while the
    /// work runs on past the rewind.
    #[test]
    fn a_rewind_gives_back_an_answer_whose_receipt_was_summarized() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        mailbox.settle(TASK_ID, result(true));
        let cut = mailbox.drain();

        mailbox.put_back(&[Message::user(SUMMARY.into())], &cut);

        assert_eq!(mailbox.unsettled(), [TASK_ID], "{GIVEN_BACK}");
    }

    /// The user rewound to say something, so the result of a call that went
    /// starts no run, whatever quiet notice stays behind it.
    #[test]
    fn a_forgotten_result_takes_its_wake_along() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        for (id, wakes) in [(TASK_ID, true), (KEPT_TASK_ID, false)] {
            mailbox.track(id);
            mailbox.settle(id, result(wakes));
        }

        mailbox.forget(TASK_ID);

        assert!(!mailbox.claim_wake(), "{WAKE_LEFT}");
        assert_eq!(mailbox.unsettled(), [KEPT_TASK_ID]);
    }

    /// The receipt went with the cut, or was answered before it.
    #[test_case(0 ; "to_nothing")]
    #[test_case(1 ; "to_before_the_receipt")]
    #[test_case(3 ; "to_after_an_answer")]
    fn a_rewind_gives_back_nothing_else(keep: usize) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        mailbox.settle(TASK_ID, result(true));
        let mut history = vec![Message::user(SUMMARY.into()), receipt(TASK_ID)];
        let answers = mailbox.drain();
        history.extend([answers.clone(), answers].concat());
        let (kept, cut) = history.split_at(keep);

        mailbox.put_back(kept, cut);

        assert!(mailbox.drain().is_empty(), "{GIVEN_BACK}");
    }

    #[test_case(true ; "forgotten")]
    #[test_case(false ; "never_tracked")]
    fn settle_drops_the_result_of_an_untracked_receipt(tracked_then_forgotten: bool) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        if tracked_then_forgotten {
            mailbox.track(TASK_ID);
            mailbox.forget(TASK_ID);
        }

        mailbox.settle(TASK_ID, result(true));

        assert!(mailbox.drain().is_empty());
        assert!(mailbox.unsettled().is_empty());
    }

    #[test]
    fn settle_without_a_notice_only_untracks() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);

        mailbox.settle(TASK_ID, None);

        assert!(mailbox.unsettled().is_empty());
        assert!(mailbox.drain().is_empty());
    }

    #[test]
    fn a_part_answers_early_and_keeps_its_receipt_open() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);

        assert!(mailbox.report_part(TASK_ID, result(true).unwrap()));

        assert!(mailbox.claim_wake());
        let part = mailbox.drain().remove(0);
        assert_eq!(
            part.answers,
            Some(TaskAnswer::Part(settled(TASK_ID, TaskEnd::Finished)))
        );
        assert_eq!(mailbox.outstanding(), 1);
    }

    #[test]
    fn a_part_of_an_untracked_receipt_is_dropped() {
        let mailbox = SessionMailbox::register(MakiId::generate());

        assert!(!mailbox.report_part(TASK_ID, result(true).unwrap()));

        assert!(mailbox.drain().is_empty());
    }

    #[tokio::test]
    async fn forgetting_the_only_waking_result_leaves_nothing_to_wake_for() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        mailbox.settle(TASK_ID, result(true));

        mailbox.forget(TASK_ID);

        assert!(!mailbox.claim_wake());
        assert!(mailbox.rests().now_or_never().is_some());
    }

    #[test]
    fn a_full_mailbox_drops_plain_notices_before_results() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        mailbox.track(TASK_ID);
        mailbox.settle(TASK_ID, result(false));
        for index in 0..MAILBOX_CAPACITY {
            SessionMailbox::notify(id, index.to_string(), None, false).unwrap();
        }

        assert_eq!(mailbox.unsettled(), [TASK_ID]);
        assert_eq!(text(&mailbox.drain()[0]), NOTICE_BODY);
    }

    #[test]
    fn a_mailbox_full_of_results_keeps_every_one() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let ids: Vec<String> = (0..=MAILBOX_CAPACITY).map(|i| i.to_string()).collect();
        for id in &ids {
            mailbox.track(id);
            mailbox.settle(id, result(false));
        }

        assert_eq!(mailbox.unsettled(), ids);
        assert_eq!(mailbox.drain().len(), ids.len());
    }

    /// Running, queued, answered in part or taken by a run: the next chat hears of
    /// none. What a plugin says on its own is no answer.
    #[test]
    fn forgetting_every_call_leaves_only_what_answers_none() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        for id in [TASK_ID, OTHER_TASK_ID, KEPT_TASK_ID] {
            mailbox.track(id);
        }
        mailbox.settle(KEPT_TASK_ID, result(true));
        mailbox.drain();
        mailbox.report_part(TASK_ID, result(true).unwrap());
        mailbox.settle(OTHER_TASK_ID, result(true));
        SessionMailbox::notify(id, QUIET_NOTICE.into(), None, false).unwrap();

        mailbox.forget_every_call();
        mailbox.settle(TASK_ID, result(true));

        assert!(!mailbox.claim_wake(), "{WAKE_LEFT}");
        assert!(mailbox.owed(&[]).is_empty());
        let left = mailbox.drain();
        assert_eq!(left.iter().map(text).collect::<Vec<_>>(), [QUIET_NOTICE]);
    }

    #[test]
    fn forget_drops_every_queued_answer() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        mailbox.track(OTHER_TASK_ID);
        mailbox.report_part(TASK_ID, result(false).unwrap());
        mailbox.settle(TASK_ID, result(false));
        mailbox.settle(OTHER_TASK_ID, result(false));

        mailbox.forget(TASK_ID);

        assert_eq!(mailbox.unsettled(), [OTHER_TASK_ID]);
        assert_eq!(mailbox.drain().len(), 1);
    }

    #[test]
    fn restore_lost_answers_each_stored_receipt_once_and_skips_live_ones() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let stored = [TASK_ID.to_owned(), OTHER_TASK_ID.to_owned()];

        mailbox.restore_lost(&stored, &[]);
        mailbox.restore_lost(&stored, &[]);

        assert_eq!(mailbox.unsettled(), [TASK_ID, OTHER_TASK_ID]);
        assert!(!mailbox.claim_wake(), "{LOST_IS_QUIET}");
        let lost = mailbox.drain();
        assert_eq!(lost.len(), 1);
        assert!(text(&lost[0]).contains(OTHER_TASK_ID));
        assert!(text(&lost[0]).ends_with(LOST_NOTICE_BODY));
        assert_eq!(mailbox.unsettled(), [TASK_ID]);
    }

    #[test]
    fn lose_answers_outstanding_work_once_and_quietly() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);

        mailbox.lose(TASK_ID, &label(Some(SUMMARY)));
        mailbox.lose(TASK_ID, &label(Some(SUMMARY)));
        mailbox.lose(OTHER_TASK_ID, &label(Some(SUMMARY)));
        mailbox.restore_lost(&[TASK_ID.to_owned()], &[]);

        assert_eq!(mailbox.outstanding(), 0);
        assert_eq!(mailbox.unsettled(), [TASK_ID]);
        assert!(!mailbox.claim_wake(), "{LOST_IS_QUIET}");
        let lost = mailbox.drain();
        assert_eq!(lost.len(), 1);
        assert!(text(&lost[0]).ends_with(LOST_NOTICE_BODY));
        assert_eq!(lost[0].settles().cloned(), settles(TaskEnd::Lost));
    }

    fn label(summary: Option<&str>) -> TaskLabel {
        TaskLabel::new(TOOL, summary)
    }

    fn lost_line(mailbox: &SessionMailbox) -> Option<String> {
        mailbox.drain().pop()?.display_text
    }

    #[test]
    fn a_late_header_names_the_lost_notice_still_queued() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        mailbox.lose(TASK_ID, &label(None));

        mailbox.change(|state| state.relabel_lost(TASK_ID, &label(Some(SUMMARY))));

        let lost = mailbox.drain();
        assert_eq!(
            lost[0].display_text,
            Some(format!("{NOTICE_HEAD} {TOOL} lost: {SUMMARY}"))
        );
        assert!(text(&lost[0]).contains(SUMMARY));
        mailbox.change(|state| state.relabel_lost(TASK_ID, &label(Some(SUMMARY))));
        assert!(mailbox.drain().is_empty());
    }

    #[test_case(true,  TOOL      ; "its_call_in_history")]
    #[test_case(false, LOST_TOOL ; "no_call")]
    fn a_restored_lost_notice_names_the_call_in_history(in_history: bool, tool: &str) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let call = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(TASK_ID, TOOL, serde_json::json!({}))].into(),
            ..Default::default()
        };
        let history = if in_history { vec![call] } else { Vec::new() };

        mailbox.restore_lost(&[TASK_ID.to_owned()], &history);

        assert_eq!(
            lost_line(&mailbox),
            Some(format!("{NOTICE_HEAD} {tool} lost"))
        );
    }

    fn settles(end: TaskEnd) -> Option<TaskSettled> {
        Some(settled(TASK_ID, end))
    }

    #[test_case(false, false, TaskEnd::Finished ; "finished")]
    #[test_case(true,  false, TaskEnd::Failed   ; "failed")]
    #[test_case(true,  true,  TaskEnd::Cancelled ; "stopped")]
    fn a_result_notice_marks_the_receipt_it_settles(failed: bool, stopped: bool, end: TaskEnd) {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let (text, display, shown) =
            result_notice(&label(Some(SUMMARY)), TASK_ID, failed, stopped, NOTICE_BODY);

        mailbox.settle(
            TASK_ID,
            Some(BackgroundNotice {
                markdown: false,
                text,
                display: Some(&display),
                wake: false,
                end: shown,
            }),
        );

        assert_eq!(mailbox.drain()[0].settles().cloned(), settles(end));
    }

    #[test]
    fn a_plugin_notice_in_the_same_words_settles_nothing() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        let (text, display, _) =
            result_notice(&label(Some(SUMMARY)), TASK_ID, false, false, NOTICE_BODY);

        SessionMailbox::notify(mailbox.session_id(), text, Some(&display), false).unwrap();

        assert_eq!(mailbox.drain()[0].settles(), None);
    }

    #[test_case(Some(SUMMARY), NOTICE_BODY ; "plain")]
    #[test_case(None, NOTICE_BODY ; "unnamed")]
    #[test_case(Some(SUMMARY), "tests:\n\nall green" ; "output_with_the_separator")]
    #[test_case(Some(SUMMARY), "" ; "empty_output")]
    #[test_case(Some("Wait:\n\nthen print"), NOTICE_BODY ; "summary_with_the_separator")]
    #[test_case(Some("Wait\nthen print"), NOTICE_BODY ; "summary_with_a_line_break")]
    fn notice_body_is_what_follows_the_head(summary: Option<&str>, output: &str) {
        let (text, display, _) = result_notice(&label(summary), TASK_ID, false, false, output);

        assert_eq!(notice_body(&text), output);
        assert!(!display.contains('\n'), "{display}");
    }

    #[test_case(Some(TOOL), None ; "the_tool_name_says_nothing_more")]
    #[test_case(Some("  "), None ; "blank")]
    #[test_case(Some("Run\n  the tests"), Some("Run the tests") ; "kept_to_one_line")]
    fn a_label_summary_names_more_than_the_tool(summary: Option<&str>, kept: Option<&str>) {
        assert_eq!(label(summary).summary.as_deref(), kept);
    }

    #[test]
    fn notice_body_keeps_other_text_whole() {
        assert_eq!(notice_body(NOTICE_BODY), NOTICE_BODY);
        let spanning = format!("{NOTICE_HEAD} note\nsaid{NOTICE_BODY_SEP}{NOTICE_BODY}");
        assert_eq!(notice_body(&spanning), spanning);
    }

    #[tokio::test]
    async fn next_wake_waits_while_work_is_outstanding() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        SessionMailbox::notify(mailbox.session_id(), QUIET_NOTICE.into(), None, false).unwrap();
        let mut wake = Box::pin(mailbox.next_wake());
        assert!(wake.as_mut().now_or_never().is_none());

        mailbox.settle(TASK_ID, result(true));
        let woken = wake.await.unwrap();
        assert_eq!(
            woken.iter().map(text).collect::<Vec<_>>(),
            [QUIET_NOTICE, NOTICE_BODY]
        );
        assert!(mailbox.next_wake().await.is_none());
    }

    /// A quiet notice waits for whatever run comes next.
    #[tokio::test]
    async fn a_mailbox_rests_once_no_work_is_out_and_nothing_wakes() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let mut rests = Box::pin(mailbox.rests());
        assert!(rests.as_mut().now_or_never().is_none());

        mailbox.settle(TASK_ID, result(true));
        assert!(rests.as_mut().now_or_never().is_none());
        assert!(mailbox.claim_wake());
        assert!(mailbox.rests().now_or_never().is_some());

        mailbox.track(OTHER_TASK_ID);
        assert!(rests.as_mut().now_or_never().is_none());
        mailbox.settle(OTHER_TASK_ID, result(false));
        rests.await;
    }

    #[tokio::test]
    async fn next_wake_takes_a_quiet_last_result() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(TASK_ID);
        let mut wake = Box::pin(mailbox.next_wake());
        assert!(wake.as_mut().now_or_never().is_none());

        mailbox.settle(TASK_ID, result(false));
        let woken = wake.await.unwrap();
        assert_eq!(woken.iter().map(text).collect::<Vec<_>>(), [NOTICE_BODY]);
        assert!(mailbox.next_wake().await.is_none());
    }

    #[test]
    fn open_never_creates_a_mailbox() {
        let id = MakiId::generate();
        assert!(SessionMailbox::open(id).is_err());
        let registered = SessionMailbox::register(id);
        assert_eq!(SessionMailbox::open(id).unwrap().session_id(), id);
        drop(registered);
        assert!(SessionMailbox::open(id).is_err());
    }

    #[test]
    fn notify_task_reaches_the_subagent_mailbox() {
        let parent = MakiId::generate();
        let task_id = MakiId::generate().to_string();
        let subagent = SessionMailbox::register(MakiId::generate());
        subagent.track_task(&task_id, parent);

        SessionMailbox::notify_task(parent, &task_id, NOTICE_BODY.into(), None, false).unwrap();

        assert_eq!(text(&subagent.drain().remove(0)), NOTICE_BODY);
        subagent.untrack_task();
    }

    #[test]
    fn untracking_a_shared_task_id_keeps_the_newer_mailbox() {
        let parent = MakiId::generate();
        let task_id = MakiId::generate().to_string();
        let older = SessionMailbox::register(MakiId::generate());
        older.track_task(&task_id, parent);
        let newer = SessionMailbox::register(MakiId::generate());
        newer.track_task(&task_id, parent);

        older.untrack_task();
        SessionMailbox::notify_task(parent, &task_id, NOTICE_BODY.into(), None, false).unwrap();

        assert_eq!(text(&newer.drain().remove(0)), NOTICE_BODY);
        assert!(older.drain().is_empty());
        newer.untrack_task();
    }

    /// Some providers number their calls, so two sessions can each run a task
    /// of the same id.
    #[test]
    fn a_task_id_reaches_the_subagent_of_the_session_that_names_it() {
        let parents = [MakiId::generate(), MakiId::generate()];
        let task_id = MakiId::generate().to_string();
        let subagents = parents.map(|parent| {
            let subagent = SessionMailbox::register(MakiId::generate());
            subagent.track_task(&task_id, parent);
            subagent
        });
        let notify =
            |parent| SessionMailbox::notify_task(parent, &task_id, NOTICE_BODY.into(), None, false);

        for (parent, subagent) in parents.into_iter().zip(&subagents) {
            notify(parent).unwrap();
            assert_eq!(subagent.drain().len(), 1);
        }

        subagents[1].untrack_task();
        assert!(notify(parents[1]).is_err());
        notify(parents[0]).unwrap();
        assert_eq!(subagents[0].drain().len(), 1);
        subagents[0].untrack_task();
    }

    #[test_case(false ; "never tracked")]
    #[test_case(true ; "untracked")]
    fn notify_task_rejects_a_task_it_cannot_reach(tracked: bool) {
        let parent = MakiId::generate();
        let task_id = MakiId::generate().to_string();
        if tracked {
            let subagent = SessionMailbox::register(MakiId::generate());
            subagent.track_task(&task_id, parent);
            subagent.untrack_task();
        }

        let error = SessionMailbox::notify_task(parent, &task_id, NOTICE_BODY.into(), None, false)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            MailboxError::Task(task_id.clone()).to_string()
        );
    }

    #[test]
    fn notify_task_rejects_a_task_of_another_session() {
        let parent = MakiId::generate();
        let task_id = MakiId::generate().to_string();
        let subagent = SessionMailbox::register(MakiId::generate());
        subagent.track_task(&task_id, parent);

        let stranger = SessionMailbox::notify_task(
            MakiId::generate(),
            &task_id,
            NOTICE_BODY.into(),
            None,
            false,
        );

        assert!(stranger.is_err());
        assert!(subagent.drain().is_empty());
        subagent.untrack_task();
    }

    #[test]
    fn seed_is_live_only_while_its_owner_holds_it() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        assert!(AgentSeed::live(id).is_none());

        let owned = mailbox.publish_seed(stub_seed(id));
        assert!(Arc::ptr_eq(&AgentSeed::live(id).unwrap(), &owned));

        drop(owned);
        assert!(AgentSeed::live(id).is_none());
        SessionMailbox::notify(id, "built".into(), None, true).unwrap();
        assert!(mailbox.claim_wake());
    }

    /// The last one hangs and has the settings its user left behind.
    #[test]
    fn respawned_seed_wins_with_its_own_chat_settings() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let old = mailbox.publish_seed(stub_seed(id));

        let new = stub_seed(id);
        new.chat.set(CHAT_OPTS, &AgentMode::Plan(PLAN_FILE.into()));
        let new = mailbox.publish_seed(new);
        old.chat.set(RequestOptions::default(), &AgentMode::Build);
        drop(old);

        let live = AgentSeed::live(id).unwrap();
        assert!(Arc::ptr_eq(&live, &new));
        let ctx = live.tool_context(CancelToken::none());
        assert_eq!(ctx.opts, CHAT_OPTS);
        assert_eq!(ctx.mode, AgentMode::Build);
        assert_eq!(ctx.background_for.chat(), Some(id));
        assert_eq!(
            AgentSeed::background_write_block(id).as_deref(),
            Some(BACKGROUND_PLAN_WRITE_DENIED)
        );
    }

    /// A background session reads the seed's list: the built-in default until
    /// the owning loop's instruction reload swaps in the resolved one.
    #[test]
    fn tool_context_reads_the_seeds_current_instruction_files() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let seed = mailbox.publish_seed(stub_seed(id));

        assert_eq!(
            seed.tool_context(CancelToken::none()).instruction_files,
            Arc::new(default_instruction_files())
        );

        let resolved = Arc::new(vec!["RULES.md".to_owned()]);
        seed.instruction_files.store(Arc::clone(&resolved));
        assert_eq!(
            seed.tool_context(CancelToken::none()).instruction_files,
            resolved
        );
    }

    #[test]
    fn work_on_the_seed_bills_apart_from_the_runs() {
        let seed = stub_seed(MakiId::generate());
        let ledger = seed.tool_context(CancelToken::none()).ledger;
        assert!(Arc::ptr_eq(&ledger, &seed.apart));
    }

    /// A chat that is gone can't tell us it stopped planning.
    #[test]
    fn background_writes_stop_once_the_chat_is_gone() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let seed = mailbox.publish_seed(stub_seed(id));
        assert_eq!(AgentSeed::background_write_block(id), None);

        drop(seed);
        assert_eq!(
            AgentSeed::background_write_block(id),
            Some(MailboxError::Session(id).to_string())
        );
    }

    /// The loop reads a file, the user edits it, and a monitor reads it too.
    /// The loop must still be told its view is stale. After a rewind the
    /// monitor's edits must still wait for the new loop's.
    #[tokio::test]
    async fn background_reads_stay_apart_but_locks_survive_a_respawn() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(EDITED_FILE);
        fs::write(&path, "").unwrap();
        let key = FileKey::new(&path);
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let old = mailbox.publish_seed(stub_seed(id));
        let background = old.tool_context(CancelToken::none());

        old.file_access.record_read(&key);
        foreign_edit(&path);
        background.file_access.record_read(&key);
        assert!(old.file_access.check_before_edit(&key).is_err());

        let respawned = mailbox.publish_seed(stub_seed(id));
        drop(old);
        let _held = respawned.file_access.acquire(&key).await;
        assert!(
            background
                .file_access
                .acquire(&key)
                .now_or_never()
                .is_none()
        );
    }

    #[test]
    fn request_compact_queues_one_claimable_request() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::request_compact(id, Some(COMPACT_INSTRUCTIONS.to_owned())).unwrap();
        assert_eq!(
            mailbox.take_compact().unwrap().instructions.as_deref(),
            Some(COMPACT_INSTRUCTIONS)
        );
        assert!(mailbox.take_compact().is_none());
    }

    #[test]
    fn request_compact_rejects_a_second_request_until_claimed() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::request_compact(id, None).unwrap();
        assert!(matches!(
            SessionMailbox::request_compact(id, Some(COMPACT_INSTRUCTIONS.to_owned())),
            Err(MailboxError::AlreadyPending)
        ));
        mailbox.take_compact().unwrap();
        SessionMailbox::request_compact(id, Some(COMPACT_INSTRUCTIONS.to_owned())).unwrap();
        assert_eq!(
            mailbox.take_compact().unwrap().instructions.as_deref(),
            Some(COMPACT_INSTRUCTIONS)
        );
    }

    #[test]
    fn request_compact_rejects_a_dead_session() {
        let missing = MakiId::generate();
        assert!(matches!(
            SessionMailbox::request_compact(missing, None),
            Err(MailboxError::Session(id)) if id == missing
        ));
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        mailbox.close();
        assert!(matches!(
            SessionMailbox::request_compact(id, None),
            Err(MailboxError::Session(_))
        ));
    }

    #[test]
    fn take_compact_or_close_refuses_later_requests() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::request_compact(id, Some(COMPACT_INSTRUCTIONS.to_owned())).unwrap();

        assert_eq!(
            mailbox
                .take_compact_or_close()
                .unwrap()
                .instructions
                .as_deref(),
            Some(COMPACT_INSTRUCTIONS)
        );
        assert!(
            SessionMailbox::request_compact(id, None).is_ok(),
            "a taken request leaves the mailbox open"
        );
        mailbox.take_compact_or_close().unwrap();
        assert!(mailbox.take_compact_or_close().is_none());
        assert!(matches!(
            SessionMailbox::request_compact(id, None),
            Err(MailboxError::Session(closed)) if closed == id
        ));
    }

    #[test]
    fn request_compact_task_reaches_the_subagent_mailbox() {
        let parent = MakiId::generate();
        let parent_mailbox = SessionMailbox::register(parent);
        let task_id = "task-1";
        let subagent = SessionMailbox::register(MakiId::generate());
        subagent.track_task(task_id, parent);
        SessionMailbox::request_compact_task(parent, task_id, Some(COMPACT_INSTRUCTIONS.into()))
            .unwrap();
        assert_eq!(
            subagent.take_compact().unwrap().instructions.as_deref(),
            Some(COMPACT_INSTRUCTIONS)
        );
        assert!(
            matches!(SessionMailbox::request_compact_task(parent, "untracked", None),
                Err(MailboxError::Task(t)) if t == "untracked")
        );
        parent_mailbox.close();
    }

    /// For a session whose results ride the next prompt.
    #[test]
    fn a_result_is_due_only_where_it_wakes() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, NOTICE_BODY.into(), None, true).unwrap();
        assert!(!mailbox.is_due(false));

        SessionMailbox::request_compact(id, None).unwrap();
        assert!(mailbox.is_due(false));
        mailbox.drop_due(false);

        assert!(!mailbox.is_due(false));
        assert!(mailbox.is_due(true));
    }

    #[test_case(|id| SessionMailbox::notify(id, NOTICE_BODY.into(), None, true) ; "a_wake")]
    #[test_case(|id| SessionMailbox::request_compact(id, None) ; "a_compaction")]
    #[tokio::test]
    async fn what_is_due_stays_queued(queue: fn(MakiId) -> Result<(), MailboxError>) {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let mut due = Box::pin(mailbox.due(true));
        SessionMailbox::notify(id, QUIET_NOTICE.into(), None, false).unwrap();
        assert!(due.as_mut().now_or_never().is_none());

        queue(id).unwrap();

        due.await;
        assert!(mailbox.due(true).now_or_never().is_some());
    }

    #[test]
    fn requeue_keeps_a_newer_request() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::request_compact(id, None).unwrap();
        let taken = mailbox.take_compact().unwrap();
        SessionMailbox::request_compact(id, Some(COMPACT_INSTRUCTIONS.to_owned())).unwrap();

        mailbox.requeue_compact(taken);

        assert_eq!(
            mailbox.take_compact().unwrap().instructions.as_deref(),
            Some(COMPACT_INSTRUCTIONS)
        );
        mailbox.requeue_compact(CompactRequest {
            instructions: None,
            deferred: false,
        });
        assert!(mailbox.take_compact().unwrap().instructions.is_none());
    }
}
