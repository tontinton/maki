//! The tab's queue as the tab shows it. The queue itself is the host's: the app posts each
//! change to the task of its tab as it is made, so the host applies them in the order made. The
//! tab keeps one list of what it sent, see [`Entries`]. Which of it waits or runs says the fold
//! that the app draws, so each look at the list takes that as `told`. The panel shows what
//! waits, among what the host lists for other clients.

use std::borrow::Cow;
use std::collections::HashSet;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use maki_agent::ImageSource;
use maki_lua::MoveOutcome;
use maki_protocol::outbox::Acked;
use maki_protocol::{
    ApiError, AskAnswer, AskId, BtwId, CancelTarget, Command, CommandKey, ConfigChange, Cursor,
    Draft, DropReason, Image, PermissionAnswer, PermissionRule, PlanAct, PromptInput,
    QueueItem as HostItem, QueueItemId, QueuedWork, RunRecord, Sequenced, SessionConfig,
    SessionEvent, SessionId, SessionView, ShellId, SubscriptionId, ToolCallId, UiInput, Waiting,
};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use super::host::HostUpdate;
use super::notes::{A_PLUGIN, ANOTHER_CLIENT, is_of_the_link};
use super::settings::{Said, Settings};
use crate::components::input::Submission;
use crate::components::question_form::one_line;
use crate::components::queue_panel::QueueEntry;
use crate::theme;

const COMPACT_LABEL: &str = "/compact";

/// A prompt as the user typed it. Its clones share the pictures, where each [`PromptInput`]
/// has its own.
#[derive(Clone)]
pub struct QueuedMessage {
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

impl From<&QueuedMessage> for PromptInput {
    fn from(message: &QueuedMessage) -> Self {
        Self {
            text: message.text.clone(),
            images: message.images.iter().map(Image::from).collect(),
        }
    }
}

#[derive(Clone)]
pub(crate) enum Work {
    Prompt(QueuedMessage),
    /// A `/compact` with its guidance. The host starts what a plugin asks for by itself.
    Compact(Option<String>),
}

/// What the tab sends for a run.
#[derive(Clone)]
pub(crate) struct QueuedInput {
    pub(crate) work: Work,
    /// Its bubble is in the chat. One the user typed while the agent was busy gets its own
    /// once a run takes it, and a compaction has none.
    pub(crate) drawn: bool,
}

impl QueuedInput {
    pub(crate) fn message(&self) -> Option<&QueuedMessage> {
        match &self.work {
            Work::Prompt(message) => Some(message),
            Work::Compact(_) => None,
        }
    }

    /// What the session file keeps of it. `None` for a compaction, and for images alone,
    /// which the file has no place for.
    pub(super) fn prompt(&self) -> Option<String> {
        let text = &self.message()?.text;
        Some(text.clone()).filter(|text| !text.is_empty())
    }

    /// The host expands a command in it.
    fn command(&self) -> Command {
        match &self.work {
            Work::Prompt(message) => Command::Prompt {
                input: message.into(),
            },
            Work::Compact(instructions) => Command::Compact {
                instructions: instructions.clone(),
            },
        }
    }
}

/// What the app tells the task of its tab, which takes it in that order.
// Nearly all of them are the large one.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Word {
    /// For the host, whose answer comes back to what was `asked`.
    Send {
        key: CommandKey,
        command: Command,
        asked: Asked,
    },
    /// See [`RemoteTab::host_ends`](super::RemoteTab::host_ends).
    HostEnds,
    /// The tab goes and posts no prompt any more.
    Leave,
    /// To be told once the host answered all so far.
    WhenHeard(oneshot::Sender<()>),
    /// Whether the app reads what it is told. It does not while an editor has the terminal.
    Reads(bool),
}

/// What a refusal undoes.
pub(crate) enum Asked {
    /// Nothing the tab shows: the command names what already left, or the session ended.
    Nothing,
    /// A queued item, which then never runs.
    Item(QueueItemId),
    /// A side question, which then ends unanswered.
    Btw(BtwId),
    /// A setting the tab shows as changed already, by its command's key.
    Change(CommandKey),
    /// An MCP server switched on or off, which the tab only reads back.
    McpToggle,
    /// The permission rules, or one of them to go. The tab only reads them back too.
    Rules,
    /// What is left of the quota, which the tab only shows.
    Quota,
    /// A look for models, which the tab only shows too.
    Models,
    /// A rewind, which the tab applies only once the host cut, by its command's
    /// key.
    Rewind(CommandKey),
    /// What the user typed in the tab of the subagent `child`, which then never reaches it.
    SubagentSend {
        child: SessionId,
        message: QueueItemId,
    },
    /// The command `line` as it was typed, which then never runs, or nobody can tell.
    Shell { id: ShellId, line: String },
    /// The tab's answer to a host ask. Another one that came first settled it, which the host
    /// told by then.
    Answer,
    /// The folder the user went to. The process is there all the same.
    Cwd,
    /// What the user stopped or took back. A host refuses that only for what is over, so
    /// nothing but a lost link leaves it going.
    Stop,
    /// What the user does about the plan, which the tab shows only once the host says so.
    Plan(PlanAct),
    /// A call the tab asked another host to move to the background.
    Move(oneshot::Sender<MoveOutcome>),
    /// What the user typed for a plugin of the host, by its command's key. The host answers
    /// how much of it a window took.
    Ui(CommandKey),
}

/// A prompt or a compaction that the tab sent, until its run ended or it dropped.
struct Entry {
    item: QueueItemId,
    /// As the tab sent it. The panel reserves no row for one that is drawn, or its bubble
    /// would hop up by one as the run frees the row.
    queued: QueuedInput,
    /// Its queue, a run or its answer said that the host has it. Until then it may still be on
    /// its way, and once neither its queue nor a run names it, it is over.
    is_taken: bool,
    /// The session ended ahead of its run, so none comes. It stays for the session file.
    is_left: bool,
}

impl Entry {
    fn as_waiting(&self) -> Option<Waiting> {
        Some((self.item.clone(), self.queued.prompt()?))
    }

    /// As the panel says it.
    fn as_shown(&self) -> Waiting {
        let text = self.as_queue_entry().text.into_owned();
        (self.item.clone(), text)
    }

    fn visible_in_panel(&self) -> bool {
        !self.queued.drawn || self.queued.message().is_none()
    }

    fn as_queue_entry(&self) -> QueueEntry<'static> {
        match &self.queued.work {
            Work::Prompt(message) => prompt_entry(message.text.clone()),
            Work::Compact(instructions) => compact_entry(instructions.as_deref()),
        }
    }
}

fn prompt_entry(text: String) -> QueueEntry<'static> {
    QueueEntry {
        text: Cow::Owned(text),
        color: theme::current().foreground,
        client: None,
    }
}

fn compact_entry(instructions: Option<&str>) -> QueueEntry<'static> {
    let theme = theme::current();
    QueueEntry {
        text: match instructions {
            Some(extra) => Cow::Owned(format!("{COMPACT_LABEL} {extra}")),
            None => Cow::Borrowed(COMPACT_LABEL),
        },
        color: theme.queue.fg.unwrap_or(theme.foreground),
        client: None,
    }
}

/// Whether a plugin queued it, in whatever tab or client that was.
pub(crate) fn is_of_a_plugin(queued: &HostItem) -> bool {
    queued.by.as_ref().is_some_and(SubscriptionId::is_plugins)
}

/// What the screen calls the client `by`, which is not this one.
pub(crate) fn name_of<'a>(by: &SubscriptionId, told: &'a SessionView) -> &'a str {
    let client = told.clients.iter().find(|it| it.subscription == *by);
    match client {
        Some(client) => &client.subscriber.client.name,
        None if by.is_plugins() => A_PLUGIN,
        None => ANOTHER_CLIENT,
    }
}

/// A row of the panel.
enum Row<'a> {
    Own(&'a Entry),
    /// What another client or a plugin queued.
    Other(&'a HostItem),
}

impl Row<'_> {
    fn item(&self) -> &QueueItemId {
        match self {
            Self::Own(entry) => &entry.item,
            Self::Other(queued) => &queued.id,
        }
    }

    fn as_queue_entry(&self, told: &SessionView) -> QueueEntry<'static> {
        let queued = match self {
            Self::Own(entry) => return entry.as_queue_entry(),
            Self::Other(queued) => queued,
        };
        let entry = match &queued.work {
            QueuedWork::Prompt { input, .. } => prompt_entry(input.text.clone()),
            QueuedWork::Compact { instructions } => compact_entry(instructions.as_deref()),
        };
        let by = queued.by.as_ref();
        let client = by.map_or(ANOTHER_CLIENT, |by| name_of(by, told));
        QueueEntry {
            text: Cow::Owned(one_line(&entry.text)),
            client: Some(one_line(client)),
            ..entry
        }
    }
}

/// All that the tab sent, in order, each from the moment it is typed until the host told how it
/// ended. The panel shows what waits without a bubble in the chat. Esc puts all of it into
/// `stopped`, and a rewind what was on screen as the user asked for that. A run whose prompts of
/// this tab are all in there draws nothing, but one that took a prompt of `taken_back` shows it,
/// as the user was too late with his Ctrl+Q. A name leaves both sets once nothing here or on the
/// host goes by it any more.
#[derive(Default)]
struct Entries {
    sent: Vec<Entry>,
    /// What plugins had waiting at an Esc is in there too. It is nobody's own, so any Esc
    /// stops it.
    stopped: HashSet<QueueItemId>,
    /// Also of other clients.
    taken_back: HashSet<QueueItemId>,
    /// The tab is leaving the session, which takes nothing more.
    withdrawn: bool,
    /// The tab's subscriptions, under which the host lists what it sent. One lost for longer
    /// than the host's grace comes back under a new name, and what the tab asked for before
    /// still comes under the old. A run can take one Esc covers, which is no prompt of another
    /// client then.
    own: Vec<SubscriptionId>,
    /// The prompts that never got to the host, as the way there is gone or the session over.
    undelivered: Vec<(QueueItemId, QueuedMessage)>,
}

impl Entries {
    /// Lists `queued` under the item `key` names. `None` when the session is stopping, and
    /// then it goes nowhere.
    fn list(&mut self, key: &CommandKey, queued: QueuedInput) -> Option<QueueItemId> {
        if self.withdrawn {
            return None;
        }
        let item = QueueItemId(key.0.clone());
        self.sent.push(Entry {
            item: item.clone(),
            queued,
            is_taken: false,
            is_left: false,
        });
        Some(item)
    }

    fn entry(&mut self, item: &QueueItemId) -> Option<&mut Entry> {
        self.sent.iter_mut().find(|entry| entry.item == *item)
    }

    fn has_sent(&self, item: &QueueItemId) -> bool {
        self.sent.iter().any(|entry| entry.item == *item)
    }

    fn is_own(&self, by: &SubscriptionId) -> bool {
        self.own.contains(by)
    }

    fn is_unwanted(&self, item: &QueueItemId) -> bool {
        self.stopped.contains(item) || self.taken_back.contains(item)
    }

    fn wanted(&self) -> impl Iterator<Item = &Entry> {
        let sent = self.sent.iter();
        sent.filter(|entry| !self.is_unwanted(&entry.item))
    }

    /// What no run has yet, but for what the user wants no more.
    fn waiting<'a>(&'a self, told: &'a SessionView) -> impl Iterator<Item = &'a Entry> {
        let running = open_items(told);
        self.wanted()
            .filter(move |entry| !running.contains(&entry.item))
    }

    /// What the panel shows of the tab's own.
    fn panel<'a>(&'a self, told: &'a SessionView) -> impl Iterator<Item = &'a Entry> {
        self.waiting(told).filter(|entry| entry.visible_in_panel())
    }

    /// The rows of the panel, in the order they run. That is the host's, and what it does not
    /// list yet comes last. The queue of the fold also has what the open run took, until its
    /// message is told.
    fn rows<'a>(&'a self, told: &'a SessionView) -> Vec<Row<'a>> {
        let mut own: Vec<&Entry> = self.panel(told).collect();
        let running = open_items(told);
        let is_own = |queued: &HostItem| {
            queued.by.as_ref().is_some_and(|by| self.is_own(by)) || self.has_sent(&queued.id)
        };
        let mut rows = Vec::new();
        for queued in &told.queue {
            let is_gone = running.contains(&queued.id) || self.is_unwanted(&queued.id);
            if let Some(at) = own.iter().position(|entry| entry.item == queued.id) {
                rows.push(Row::Own(own.remove(at)));
            } else if !is_gone && !is_own(queued) {
                rows.push(Row::Other(queued));
            }
        }
        rows.extend(own.into_iter().map(Row::Own));
        rows
    }

    /// Lets go of each entry that `is_over`, and of every name that nothing goes by since.
    fn end(&mut self, told: &SessionView, is_over: impl Fn(&Entry) -> bool) {
        self.sent.retain(|entry| !is_over(entry));
        let sent = &self.sent;
        for names in [&mut self.stopped, &mut self.taken_back] {
            names.retain(|item| {
                sent.iter().any(|entry| entry.item == *item) || is_named(told, item)
            });
        }
    }

    /// The host has what it names.
    fn note_taken(&mut self, told: &SessionView) {
        for entry in &mut self.sent {
            entry.is_taken |= is_named(told, &entry.item);
        }
    }

    /// Once all the host told is read: lets go of what it took and neither queues nor runs
    /// any more. That is over, and the tab was behind as it was told.
    fn end_unnamed(&mut self, told: &SessionView) {
        self.end(told, |entry| {
            entry.is_taken && !entry.is_left && !is_named(told, &entry.item)
        });
    }

    /// The host told `event`, which `told` has by now.
    fn hear(&mut self, event: &SessionEvent, told: &SessionView) {
        match event {
            SessionEvent::Queue { .. }
            | SessionEvent::RunStarted { .. }
            | SessionEvent::Steered { .. } => self.note_taken(told),
            SessionEvent::ItemDropped {
                item,
                reason: DropReason::SessionEnded,
            } => {
                if let Some(entry) = self.entry(item) {
                    entry.is_left = true;
                }
            }
            SessionEvent::ItemDropped { item, .. } => self.end(told, |entry| entry.item == *item),
            SessionEvent::RunEnded { run, .. } => {
                let mut newest_first = told.root.runs.iter().rev();
                if let Some(record) = newest_first.find(|record| record.run == *run) {
                    let ran = record.cause.items();
                    self.end(told, |entry| ran.contains(&entry.item));
                }
            }
            _ => {}
        }
    }

    /// Whether the user waits for `item` and nothing says that it got to the host.
    fn is_unsent(&self, item: &QueueItemId, told: &SessionView) -> bool {
        let mut waiting = self.waiting(told);
        waiting.any(|entry| entry.item == *item && !entry.is_taken)
    }

    /// Nobody took `item`, for `error`. One refused as the session ends stays queued like the
    /// rest.
    fn refused(&mut self, item: &QueueItemId, error: &ApiError, told: &SessionView) {
        if matches!(error, ApiError::Ended { .. }) {
            if let Some(entry) = self.entry(item) {
                entry.is_left = true;
            }
        } else if !is_of_the_link(error) {
            self.end(told, |entry| entry.item == *item);
        } else if self.is_unsent(item, told) {
            self.undeliver(item, told);
        } else {
            // The host may have it all the same: it listed it, or the user took it back on its
            // way there. So a run of it that starts yet is the tab's.
            self.took(item, told);
        }
    }

    /// The host took `item`, or may have, and all it told of that is read.
    fn took(&mut self, item: &QueueItemId, told: &SessionView) {
        if let Some(entry) = self.entry(item) {
            entry.is_taken = true;
        }
        self.end_unnamed(told);
    }

    /// `item` never got to the host. A prompt that the user still wants is kept.
    fn undeliver(&mut self, item: &QueueItemId, told: &SessionView) {
        let lost = self.waiting(told).find(|entry| entry.item == *item);
        let lost = lost.and_then(|entry| entry.queued.message()).cloned();
        let lost = lost.map(|message| (item.clone(), message));
        self.undelivered.extend(lost);
        self.end(told, |entry| entry.item == *item);
    }

    /// See [`TabQueue::cancel`]. Returns what the host has to hear.
    ///
    /// The newest goes first and the run last. The host takes them one by one, and the run can
    /// end between two of them. It then starts all that still waits as one run.
    fn cancel(&mut self, told: &SessionView) -> Vec<Command> {
        let mut covered: Vec<_> = self.sent.iter().map(|entry| entry.item.clone()).collect();
        let of_plugins = told.queue.iter().filter(|queued| is_of_a_plugin(queued));
        covered.extend(of_plugins.map(|queued| queued.id.clone()));
        self.stopped.extend(covered.iter().cloned());

        let running = open_items(told);
        let queued = covered.into_iter().rev();
        let queued = queued.filter(|item| !running.contains(item));
        let queued = queued.map(|item| CancelTarget::Item { item });
        let cut = open_run(told).map(|open| CancelTarget::Run {
            run: open.run.clone(),
        });
        let targets = queued.chain(cut);
        targets.map(|target| Command::Cancel { target }).collect()
    }
}

/// The run of the session that started and did not end yet.
pub(crate) fn open_run(told: &SessionView) -> Option<&RunRecord> {
    let last = told.root.runs.last();
    last.filter(|record| record.ended.is_none())
}

/// What the open run of the fold took.
fn open_items(told: &SessionView) -> &[QueueItemId] {
    open_run(told).map_or(&[][..], |record| record.cause.items())
}

/// Whether the message of the prompt `item` is in the transcript.
pub(crate) fn is_told(told: &SessionView, item: &QueueItemId) -> bool {
    let mut transcript = told.root.transcript.iter();
    transcript.any(|message| message.id.0 == item.0)
}

/// Whether the host has `item` in its queue or in the open run.
fn is_named(told: &SessionView, item: &QueueItemId) -> bool {
    told.queue.iter().any(|queued| queued.id == *item) || open_items(told).contains(item)
}

/// What the tab knows better than its host. Nobody holds one of the locks while he waits for
/// anything.
struct Shared {
    entries: Mutex<Entries>,
    /// The session's settings as the tab shows them.
    settings: Mutex<Settings>,
    said: Mutex<Said>,
}

pub(super) fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        lock(&self.entries)
    }
}

/// The UI's end: what the panel shows, and every change the tab makes to
/// its session's queue and runs, posted as it is made.
#[derive(Clone)]
pub(crate) struct TabQueue {
    shared: Arc<Shared>,
    words: UnboundedSender<Word>,
}

/// What the tab starts its session with, which the host knows.
pub(crate) struct Start {
    pub(crate) config: SessionConfig,
    pub(crate) draft: Draft,
}

pub(crate) fn queue(start: Start) -> (TabQueue, UnboundedReceiver<Word>) {
    let (words, words_rx) = unbounded_channel();
    let shared = Arc::new(Shared {
        entries: Mutex::default(),
        settings: Mutex::new(Settings::new(start.config)),
        said: Mutex::new(Said::starting(start.draft)),
    });
    (TabQueue { shared, words }, words_rx)
}

impl TabQueue {
    /// Shows at once and goes to the host ahead of all that is posted later, under the item
    /// returned. `None` when the session is stopping, and then it goes nowhere.
    pub(crate) fn push(&self, queued: QueuedInput) -> Option<QueueItemId> {
        let key = mint_key();
        let command = queued.command();
        let mut entries = self.shared.entries();
        let item = entries.list(&key, queued)?;
        if !self.ask(key, command, Asked::Item(item.clone())) {
            let lost = entries.sent.pop();
            let lost = lost.and_then(|entry| entry.queued.message().cloned());
            entries
                .undelivered
                .extend(lost.map(|message| (item.clone(), message)));
        }
        Some(item)
    }

    /// The user takes `item` back, his own or that of another client.
    pub(crate) fn remove(&self, item: &QueueItemId) {
        self.shared.entries().taken_back.insert(item.clone());
        self.withdraw(item.clone());
    }

    /// Drops `item` unless it runs already.
    pub(crate) fn withdraw(&self, item: QueueItemId) {
        self.stop(Command::QueueRemove { item });
    }

    /// Whether `item` is the tab's own, and the host has yet to say how it ended.
    pub(crate) fn has_sent(&self, item: &QueueItemId) -> bool {
        self.shared.entries().has_sent(item)
    }

    /// The bubble of `item`, which is in the chat from here on. `None` if it is already, and for
    /// a compaction.
    pub(crate) fn draw(&self, item: &QueueItemId) -> Option<QueuedMessage> {
        let mut entries = self.shared.entries();
        let entry = entries.entry(item).filter(|entry| !entry.queued.drawn)?;
        let message = entry.queued.message()?.clone();
        entry.queued.drawn = true;
        Some(message)
    }

    /// Whether `item` is the tab's own and on screen.
    pub(crate) fn is_drawn(&self, item: &QueueItemId) -> bool {
        let mut entries = self.shared.entries();
        entries.entry(item).is_some_and(|entry| entry.queued.drawn)
    }

    /// The prompts of the tab on screen that are not over.
    pub(crate) fn drawn(&self) -> Vec<(QueueItemId, QueuedMessage)> {
        let entries = self.shared.entries();
        let sent = entries.sent.iter();
        let drawn = sent.filter(|entry| entry.queued.drawn && !entry.is_left);
        let drawn = drawn.filter_map(|entry| {
            let message = entry.queued.message()?;
            Some((entry.item.clone(), message.clone()))
        });
        drawn.collect()
    }

    /// The panel gets back what the tab drew and is to run, but for `stays`. Returns the
    /// bubbles that have to go.
    pub(crate) fn hold_back(&self, stays: &[QueueItemId]) -> Vec<QueuedMessage> {
        let mut entries = self.shared.entries();
        let held = entries.wanted().filter(|entry| !entry.is_left);
        let held = held.filter(|entry| !stays.contains(&entry.item));
        let held: Vec<QueueItemId> = held.map(|entry| entry.item.clone()).collect();
        let sent = entries.sent.iter_mut();
        let held = sent.filter(|entry| entry.queued.drawn && held.contains(&entry.item));
        let bubbles = held.filter_map(|entry| {
            entry.queued.drawn = false;
            entry.queued.message().cloned()
        });
        bubbles.collect()
    }

    /// The host told `event`, which `told` has by now.
    pub(crate) fn hear(&self, event: &Sequenced, told: &SessionView) {
        if event.origin.is_some() {
            return;
        }
        match &event.event {
            SessionEvent::Config { config } => {
                lock(&self.shared.settings).announced(config.clone())
            }
            SessionEvent::Draft { text, .. } => lock(&self.shared.said).heard(text),
            event => self.shared.entries().hear(event, told),
        }
    }

    /// What came of the rest that the tab sent, as it leaves and no screen shows it.
    pub(super) fn hear_out(&self, update: HostUpdate, told: &mut SessionView) {
        match update {
            HostUpdate::Session(event) => {
                told.apply(&event);
                self.hear(&event, told);
            }
            HostUpdate::Resync(view) => {
                *told = *view;
                self.resync(told);
                self.end_unnamed(told);
            }
            HostUpdate::Answered(asked, acked) => self.answered(&asked, &acked, told),
            HostUpdate::Subscribed(id) => self.subscribed(id),
            HostUpdate::Over(_) => {}
        }
    }

    /// The host told all of `told` anew. Lets go of what ran by then. The rest waits until
    /// [`Self::end_unnamed`].
    pub(crate) fn resync(&self, told: &SessionView) {
        if let Some(config) = &told.config {
            lock(&self.shared.settings).announced(config.clone());
        }
        if !told.draft.is_empty() {
            lock(&self.shared.said).heard(&told.draft);
        }
        let mut entries = self.shared.entries();
        entries.note_taken(told);
        let running = open_items(told);
        // A host that restarted has the prompts of before, but none of their runs.
        entries.end(told, |Entry { item, .. }| {
            let mut runs = told.root.runs.iter();
            !running.contains(item)
                && (is_told(told, item) || runs.any(|run| run.cause.items().contains(item)))
        });
    }

    /// See [`Entries::end_unnamed`].
    pub(crate) fn end_unnamed(&self, told: &SessionView) {
        self.shared.entries().end_unnamed(told);
    }

    /// What of the tab's own the answer to what it `asked` decides. All that the host told
    /// ahead of it is in `told`.
    pub(crate) fn answered(&self, asked: &Asked, acked: &Acked, told: &SessionView) {
        match (asked, acked) {
            (Asked::Change(key), _) => {
                lock(&self.shared.settings).settled(key);
            }
            (Asked::Item(item), Ok(_)) => self.shared.entries().took(item, told),
            (Asked::Item(item), Err(error)) => self.shared.entries().refused(item, error, told),
            _ => {}
        }
    }

    /// The host went away with `items`, which no run had.
    pub(crate) fn lost(&self, items: &[QueueItemId], told: &SessionView) {
        let mut entries = self.shared.entries();
        entries.end(told, |entry| items.contains(&entry.item));
    }

    /// Whether the user waits for a run.
    pub(crate) fn awaits_run(&self, told: &SessionView) -> bool {
        let entries = self.shared.entries();
        entries.waiting(told).any(|entry| !entry.is_left)
    }

    /// Whether no run is open and nothing is left that could start one, of any client.
    pub(crate) fn has_drained(&self, told: &SessionView) -> bool {
        let entries = self.shared.entries();
        let mut queued = told.queue.iter();
        open_run(told).is_none()
            && queued.all(|queued| entries.is_unwanted(&queued.id))
            && entries.wanted().next().is_none()
    }

    /// Whether the user stopped all that a run of `items` has of this tab. Asked as its start
    /// is drawn, since he may have hit Esc after the host started it.
    pub(crate) fn is_cut(&self, items: &[QueueItemId]) -> bool {
        let entries = self.shared.entries();
        let mut ours = items
            .iter()
            .filter(|item| entries.has_sent(item))
            .peekable();
        ours.peek().is_some() && ours.all(|item| entries.stopped.contains(item))
    }

    /// A rewind took `items`, which were on screen.
    pub(crate) fn rewound(&self, items: &[QueueItemId]) {
        let mut entries = self.shared.entries();
        let Entries { sent, stopped, .. } = &mut *entries;
        for entry in sent.iter_mut().filter(|entry| items.contains(&entry.item)) {
            entry.queued.drawn = false;
            stopped.insert(entry.item.clone());
        }
    }

    /// The tab leaves the session: it sends nothing more, and the host hands nothing
    /// more to a run. So all that is queued stays queued, for the session file.
    pub(crate) fn close(&self) {
        self.shared.entries().withdrawn = true;
        self.tell(Word::Leave);
    }

    pub(super) fn host_ends(&self) {
        self.tell(Word::HostEnds);
    }

    /// The tab's commands reach the host as `id` from here on.
    pub(crate) fn subscribed(&self, id: SubscriptionId) {
        let mut entries = self.shared.entries();
        if !entries.is_own(&id) {
            entries.own.push(id);
        }
    }

    /// Whether the tab sent what the host lists as sent by `by`.
    pub(crate) fn is_own(&self, by: Option<&SubscriptionId>) -> bool {
        by.is_some_and(|by| self.shared.entries().is_own(by))
    }

    /// Whether the tab shows what a plugin of the host shows `to` one client, or to all.
    pub(crate) fn is_for_tab(&self, to: Option<&SubscriptionId>) -> bool {
        to.is_none() || self.is_own(to)
    }

    /// Who the tab is to its host, `None` before it subscribed.
    pub(crate) fn subscription(&self) -> Option<SubscriptionId> {
        self.shared.entries().own.last().cloned()
    }

    pub(crate) fn len(&self, told: &SessionView) -> usize {
        self.shared.entries().waiting(told).count()
    }

    pub(crate) fn is_empty(&self, told: &SessionView) -> bool {
        self.len(told) == 0
    }

    /// The agent died. Hands back the prompts of the panel, for as long as the user may
    /// still want them, and empties it. No run comes for the rest.
    pub(crate) fn recover(&self, told: &SessionView) -> Vec<Waiting> {
        let mut entries = self.shared.entries();
        let shown: Vec<_> = entries.panel(told).map(|it| it.item.clone()).collect();
        let shown = entries
            .sent
            .extract_if(.., |entry| shown.contains(&entry.item));
        let shown = shown.filter_map(|entry| entry.as_waiting()).collect();
        for entry in &mut entries.sent {
            entry.is_left = true;
        }
        shown
    }

    /// The host ended. Hands over the prompts that no run is known to have, oldest first, but
    /// for what the user took back. The last are those that came too late for the task of the
    /// tab. If the session `is_blank` the model read none yet, and no file has the one whose run
    /// began.
    pub(crate) fn take_unrun(
        &self,
        told: &SessionView,
        is_blank: bool,
    ) -> Vec<(QueueItemId, QueuedMessage)> {
        let mut entries = self.shared.entries();
        let running = open_items(told);
        let unrun = entries.wanted();
        let unrun = unrun.filter(|entry| is_blank || !running.contains(&entry.item));
        let unrun: Vec<_> = unrun.map(|entry| entry.item.clone()).collect();
        let unrun = entries
            .sent
            .extract_if(.., |entry| unrun.contains(&entry.item));
        let prompts = unrun.filter_map(|Entry { item, queued, .. }| match queued.work {
            Work::Prompt(message) => Some((item, message)),
            Work::Compact(_) => None,
        });
        let prompts: Vec<_> = prompts.collect();
        let late = mem::take(&mut entries.undelivered);
        prompts.into_iter().chain(late).collect()
    }

    /// Whether [`Self::take_undelivered`] has `item`.
    pub(crate) fn is_undelivered(&self, item: &QueueItemId) -> bool {
        let entries = self.shared.entries();
        entries.undelivered.iter().any(|(lost, _)| lost == item)
    }

    /// The way to the host is gone, or the session over. Hands over the prompts that never got
    /// there, oldest first.
    pub(crate) fn take_undelivered(&self) -> Vec<(QueueItemId, QueuedMessage)> {
        mem::take(&mut self.shared.entries().undelivered)
    }

    /// Esc: all that the tab sent never runs or stops, and so does what plugins have waiting
    /// and the run on screen, whoever sent it.
    pub(crate) fn cancel(&self, told: &SessionView) {
        let commands = self.shared.entries().cancel(told);
        commands.into_iter().for_each(|command| self.stop(command));
    }

    /// Stops the run a result is about to start. Nobody can name that one yet, so the host
    /// is told to stop all.
    pub(crate) fn stop_wake(&self) {
        let target = CancelTarget::All;
        self.stop(Command::Cancel { target });
    }

    /// Stops the subagent the call {tool_use_id} opened, or the call itself
    /// before its subagent spoke.
    pub(crate) fn cancel_subagent(&self, tool_use_id: String, told: &SessionView) {
        let call = ToolCallId(tool_use_id);
        let child = told.tasks_of(&call).find(|child| child.ended.is_none());
        let child = child.map(|subagent| subagent.origin.child.clone());
        let target = match child {
            Some(child) => CancelTarget::Subagent { child },
            None => CancelTarget::Tool { call },
        };
        self.stop(Command::Cancel { target });
    }

    /// Has the plugin behind the task of {call} stop it, on the host of the session.
    pub(crate) fn stop_task(&self, call: ToolCallId) {
        self.stop(Command::TaskStop { call });
    }

    /// Has the host move {call} to the background.
    pub(crate) fn move_to_background(&self, call: ToolCallId) -> oneshot::Receiver<MoveOutcome> {
        let (told, answer) = oneshot::channel();
        self.ask(mint_key(), Command::Background { call }, Asked::Move(told));
        answer
    }

    /// Tells the host what the user did in the UI of a plugin. The answer to what he typed
    /// comes back under the key this returns, see [`App::host_answered`](crate::app::App::host_answered).
    pub(crate) fn tell_ui(&self, input: UiInput) -> CommandKey {
        let key = mint_key();
        let is_for_a_plugin = input.is_for_a_plugin();
        let command = Command::Ui(input);
        match is_for_a_plugin {
            true => {
                self.ask(key.clone(), command, Asked::Ui(key.clone()));
            }
            false => self.post(command),
        }
        key
    }

    /// A message typed in a subagent's tab, for its inbox. Returns what it goes by there.
    pub(crate) fn send_to_subagent(&self, child: SessionId, input: PromptInput) -> QueueItemId {
        let key = mint_key();
        let message = QueueItemId(key.0.clone());
        let asked = Asked::SubagentSend {
            child: child.clone(),
            message: message.clone(),
        };
        self.ask(key, Command::SubagentSend { child, input }, asked);
        message
    }

    /// Has the host run what the user typed as `line`, with `!` or `!!`.
    pub(crate) fn run_shell(&self, id: ShellId, line: String, command: String, visible: bool) {
        let key = CommandKey(id.0.clone());
        let command = Command::Shell {
            command,
            hide_from_model: !visible,
        };
        self.ask(key, command, Asked::Shell { id, line });
    }

    pub(crate) fn stop_shell(&self, id: ShellId) {
        let target = CancelTarget::Shell { id };
        self.stop(Command::Cancel { target });
    }

    /// The user's answer to the host's permission ask {ask}.
    pub(crate) fn answer(&self, ask: AskId, answer: PermissionAnswer) {
        self.answer_form(ask, AskAnswer::Permission { answer });
    }

    /// [`Self::answer`] for an ask of any other kind.
    pub(crate) fn answer_form(&self, ask: AskId, answer: AskAnswer) {
        let command = Command::Answer { ask, answer };
        self.ask(mint_key(), command, Asked::Answer);
    }

    /// For a command whose refusal changes nothing the tab shows: one that
    /// names what already left, or a session that ended.
    fn post(&self, command: Command) {
        self.ask(mint_key(), command, Asked::Nothing);
    }

    /// For a command that stops something. The tab shows it as over, so the user has to
    /// hear if that never reaches the host.
    pub(super) fn stop(&self, command: Command) {
        self.ask(mint_key(), command, Asked::Stop);
    }

    /// For a command the tab shows as done already: its refusal comes back with what it
    /// undoes. Returns what [`Self::tell`] does.
    fn ask(&self, key: CommandKey, command: Command, asked: Asked) -> bool {
        self.tell(Word::Send {
            key,
            command,
            asked,
        })
    }

    /// `false` if nobody listens, as the tab hears no more of its session.
    fn tell(&self, word: Word) -> bool {
        self.words.send(word).is_ok()
    }

    /// The app reads nothing that the host tells while not `on`.
    pub(crate) fn reads(&self, on: bool) {
        self.tell(Word::Reads(on));
    }

    /// Resolves once the host has all that the tab posted so far, or never will.
    fn when_heard(&self) -> oneshot::Receiver<()> {
        let (told, heard) = oneshot::channel();
        self.tell(Word::WhenHeard(told));
        heard
    }

    /// The same, if the host may have yet to hear of a setting the user picked.
    pub(crate) fn when_settings_heard(&self) -> Option<oneshot::Receiver<()>> {
        let is_pending = lock(&self.shared.settings).is_pending();
        is_pending.then(|| self.when_heard())
    }

    /// A change that leaves what the tab shows as it is, like connecting
    /// the same model again.
    pub(crate) fn configure(&self, change: ConfigChange) {
        self.ask_change(mint_key(), change);
    }

    fn ask_change(&self, key: CommandKey, change: ConfigChange) {
        self.ask(key.clone(), Command::Config { change }, Asked::Change(key));
    }

    /// The user set what `change` says. It goes out also if the tab shows it already: another
    /// client can have changed it since, and the tab has yet to hear of that.
    pub(crate) fn change(&self, change: ConfigChange) {
        let key = mint_key();
        lock(&self.shared.settings).sent(&change, &key);
        self.ask_change(key, change);
    }

    /// Tells the host the `draft` if it does not know it yet, see [`Said::news`].
    pub(crate) fn sync_draft(&self, draft: Draft, draft_gap: Duration) {
        let news = lock(&self.shared.said).news(draft, draft_gap);
        if let Some(command) = news {
            self.post(command);
        }
    }

    /// Whether the host has the draft of another client in place of that of the tab.
    pub(super) fn is_draft_overwritten(&self) -> bool {
        lock(&self.shared.said).is_overwritten()
    }

    /// Tells the host to start no run by itself while `on`, or that it may again. Told
    /// when it differs from what was said last, so no way out of a form can leave a hold
    /// behind.
    pub(crate) fn sync_hold(&self, on: bool) {
        let is_news = lock(&self.shared.said).holds_wakes(on);
        if is_news {
            self.post(Command::HoldWakes { on });
        }
    }

    pub(crate) fn set_cwd(&self, cwd: PathBuf) {
        self.ask(mint_key(), Command::SetCwd { cwd }, Asked::Cwd);
    }

    /// See [`Command::DrawCall`].
    pub(crate) fn draw_call(&self, call: ToolCallId, child: Option<SessionId>, click: Option<u32>) {
        self.post(Command::DrawCall { call, child, click });
    }

    /// The host's settings under the tab's changes it has not shown yet.
    pub(crate) fn shown_config(&self) -> SessionConfig {
        lock(&self.shared.settings).shown()
    }

    /// Has the host act on the plan, see [`App::plan_taken`](crate::app::App::plan_taken).
    pub(crate) fn act_on_plan(&self, act: PlanAct) {
        let asked = Asked::Plan(act.clone());
        self.ask(mint_key(), Command::Plan { act }, asked);
    }

    /// A side question for the host, whose answer comes as updates under
    /// the id this returns.
    pub(crate) fn btw(&self, question: String) -> BtwId {
        let id = BtwId(mint_key().0);
        let command = Command::Btw {
            id: id.clone(),
            question,
        };
        self.ask(mint_key(), command, Asked::Btw(id.clone()));
        id
    }

    /// Nobody reads its answer any more.
    pub(crate) fn cancel_btw(&self, id: BtwId) {
        self.post(Command::Cancel {
            target: CancelTarget::Btw { id },
        });
    }

    pub(crate) fn toggle_mcp(&self, server: String, enabled: bool) {
        let command = Command::McpToggle { server, enabled };
        self.ask(mint_key(), command, Asked::McpToggle);
    }

    /// Has the host tell the permission rules it goes by, and again whenever they
    /// change.
    pub(crate) fn read_permission_rules(&self) {
        self.ask(mint_key(), Command::ReadPermissionRules, Asked::Rules);
    }

    /// Has the host ask its providers what is left of the quota. It takes the command ahead
    /// of their answers.
    pub(crate) fn read_quota(&self) {
        self.ask(mint_key(), Command::ReadQuota, Asked::Quota);
    }

    /// Has the host ask its providers for their models again. It takes the command ahead of
    /// their answers.
    pub(crate) fn read_models(&self) {
        self.ask(mint_key(), Command::ReadModels, Asked::Models);
    }

    /// Has the host remove `rule`, which it told in every field like this.
    pub(crate) fn remove_permission_rule(&self, rule: PermissionRule) {
        let rule = Box::new(rule);
        let command = Command::RemovePermissionRule { rule };
        self.ask(mint_key(), command, Asked::Rules);
    }

    /// Cuts the session back to `to` on the host, see [`App::rewound`](crate::app::App::rewound).
    ///
    /// No prompt of the tab waits by now, see [`App::rewind_to`](crate::app::App::rewind_to).
    pub(crate) fn rewind(&self, to: Cursor) -> CommandKey {
        let key = mint_key();
        self.ask(
            key.clone(),
            Command::Rewind { to },
            Asked::Rewind(key.clone()),
        );
        key
    }

    /// The prompts of the tab that the panel shows.
    pub(crate) fn text_messages(&self, told: &SessionView) -> Vec<String> {
        let entries = self.shared.entries();
        let prompts = entries.panel(told).filter_map(Entry::as_waiting);
        prompts.map(|(_, text)| text).collect()
    }

    pub(crate) fn panel_len(&self, told: &SessionView) -> usize {
        self.shared.entries().rows(told).len()
    }

    pub(crate) fn panel_items(&self, told: &SessionView) -> Vec<QueueItemId> {
        let entries = self.shared.entries();
        let rows = entries.rows(told);
        rows.iter().map(|row| row.item().clone()).collect()
    }

    pub(crate) fn panel_entries(&self, told: &SessionView) -> Vec<QueueEntry<'static>> {
        let entries = self.shared.entries();
        let rows = entries.rows(told);
        rows.iter().map(|row| row.as_queue_entry(told)).collect()
    }
}

impl TabQueue {
    /// What `item` says, if the user still waits for a run of it.
    pub(super) fn waiting(&self, item: &QueueItemId, told: &SessionView) -> Option<String> {
        let entries = self.shared.entries();
        let entry = entries.waiting(told).find(|entry| entry.item == *item)?;
        Some(entry.as_queue_entry().text.into_owned())
    }

    /// Whether the user waits for `item` and nothing says that it got to the host.
    pub(super) fn is_unsent(&self, item: &QueueItemId, told: &SessionView) -> bool {
        self.shared.entries().is_unsent(item, told)
    }

    /// What of the tab's the host had queued, and no run is known to have.
    pub(super) fn unrun(&self, told: &SessionView) -> Vec<Waiting> {
        let entries = self.shared.entries();
        let had = entries.waiting(told).filter(|entry| entry.is_taken);
        had.map(Entry::as_shown).collect()
    }

    /// The compactions no run is known to have.
    pub(super) fn compactions(&self, told: &SessionView) -> Vec<Waiting> {
        let entries = self.shared.entries();
        let waiting = entries.waiting(told);
        let compactions = waiting.filter(|entry| entry.queued.message().is_none());
        compactions.map(Entry::as_shown).collect()
    }
}

/// Keys name commands, so none is ever reused, across processes too: the
/// host knows a prompt by the key it was queued under, after a reopen.
pub(crate) fn mint_key() -> CommandKey {
    CommandKey(MakiId::generate().to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::slice;

    use maki_protocol::{CommandAck, DoneReason, RunCause, RunId, RunOutcome, Seq, SessionTotals};
    use maki_providers::ImageMediaType;
    use test_case::test_case;

    use super::*;
    use crate::app::session_state::blank_config;

    const MODEL: &str = "test-model";
    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const THIRD: &str = "third";
    const ELSEWHERE: &str = "item-of-a-phone";
    const GUIDANCE: &str = "keep the failing test names";
    const COMMAND_LINE: &str = "/project:review src";
    const SESSION: &str = "session-stopping";
    const RUN_ENDS_FIRST: &str = "a run can end between two commands of one Esc";
    const NOT_KEPT_ONCE: &str = "a message that never ran is kept queued exactly once";

    /// Takes note of what the host would get, and never answers.
    pub(crate) struct Takes(Mutex<(UnboundedReceiver<Word>, Vec<Command>)>);

    impl Takes {
        pub(crate) fn commands(&self) -> Vec<Command> {
            let mut taken = lock(&self.0);
            let (words, commands) = &mut *taken;
            while let Ok(word) = words.try_recv() {
                if let Word::Send { command, .. } = word {
                    commands.push(command);
                }
            }
            commands.clone()
        }
    }

    /// The queue of a tab on a session that has nothing yet.
    pub(crate) fn queue_alone() -> (TabQueue, Takes) {
        let (queue, words) = queue(Start {
            config: blank_config(MODEL.into()),
            draft: Draft::default(),
        });
        (queue, Takes(Mutex::new((words, Vec::new()))))
    }

    /// The tab and what the host told it so far.
    struct Told {
        tab: TabQueue,
        takes: Takes,
        view: SessionView,
    }

    impl Told {
        fn new() -> Self {
            let (tab, takes) = queue_alone();
            Self {
                tab,
                takes,
                view: SessionView::default(),
            }
        }

        fn push(&self, queued: QueuedInput) -> QueueItemId {
            self.tab.push(queued).unwrap()
        }

        fn hears(&mut self, event: SessionEvent) {
            let told = Sequenced {
                seq: Seq(0),
                origin: None,
                by: None,
                event,
            };
            self.view.apply(&told);
            self.tab.hear(&told, &self.view);
        }

        fn queues(&mut self, items: &[QueueItemId]) {
            let items = items.iter().map(|id| HostItem {
                id: id.clone(),
                by: None,
                work: QueuedWork::Compact { instructions: None },
            });
            self.hears(SessionEvent::Queue {
                items: items.collect(),
            });
        }

        fn drops(&mut self, item: &QueueItemId, reason: DropReason) {
            let item = item.clone();
            self.hears(SessionEvent::ItemDropped { item, reason });
        }

        fn starts(&mut self, items: &[QueueItemId]) -> RunId {
            let run = RunId(MakiId::generate().to_string());
            let items = items.to_vec();
            self.hears(SessionEvent::RunStarted {
                run: run.clone(),
                cause: RunCause::Prompt { items },
            });
            run
        }

        fn ends(&mut self, run: RunId) {
            self.hears(SessionEvent::RunEnded {
                run,
                outcome: RunOutcome::Done {
                    reason: DoneReason::EndTurn,
                    num_turns: 1,
                },
                spent: SessionTotals::default(),
            });
        }

        fn answers(&self, item: &QueueItemId, acked: Acked) {
            let asked = Asked::Item(item.clone());
            self.tab.answered(&asked, &acked, &self.view);
        }

        /// Returns what the host gets to hear.
        fn esc(&self) -> Vec<Command> {
            self.tab.shared.entries().cancel(&self.view)
        }

        fn texts(&self) -> Vec<String> {
            self.tab.text_messages(&self.view)
        }

        fn unrun(&self, is_blank: bool) -> Vec<String> {
            let unrun = self.tab.take_unrun(&self.view, is_blank).into_iter();
            unrun.map(|(_, message)| message.text).collect()
        }
    }

    fn message(text: &str, drawn: bool) -> QueuedInput {
        QueuedInput {
            work: Work::Prompt(QueuedMessage {
                text: text.into(),
                images: Vec::new(),
            }),
            drawn,
        }
    }

    fn compaction(instructions: Option<&str>) -> QueuedInput {
        QueuedInput {
            work: Work::Compact(instructions.map(str::to_owned)),
            drawn: false,
        }
    }

    #[test_case(message(FIRST, false), true ; "deferred_message_visible")]
    #[test_case(message(FIRST, true), false ; "drawn_message_hidden")]
    #[test_case(compaction(None), true ; "compact_visible")]
    fn panel_visibility(item: QueuedInput, visible: bool) {
        let Told { tab, view, takes } = Told::new();
        tab.push(item);
        let expected = usize::from(visible);
        assert_eq!(tab.panel_len(&view), expected);
        assert_eq!(tab.panel_entries(&view).len(), expected);
        drop(takes);
    }

    #[test]
    fn only_a_text_is_kept_queued() {
        let told = Told::new();
        for text in ["", FIRST] {
            told.push(message(text, false));
        }
        assert_eq!(told.texts(), [FIRST]);
    }

    fn answered(told: &mut Told, item: &QueueItemId) {
        told.answers(item, Ok(CommandAck::Accepted));
    }

    fn told_anew(told: &mut Told, _item: &QueueItemId) {
        told.tab.resync(&told.view);
        told.tab.end_unnamed(&told.view);
    }

    /// The user took the prompt out while the host lists it behind another run, which may
    /// take it all the same. So a run of it is the tab's to cut.
    #[test_case(answered ; "as_the_host_answers")]
    #[test_case(told_anew ; "as_the_host_tells_its_fold")]
    fn a_prompt_the_host_still_lists_keeps_its_run(hears: fn(&mut Told, &QueueItemId)) {
        let mut told = Told::new();
        let item = told.push(message(FIRST, false));
        told.queues(slice::from_ref(&item));
        told.tab.remove(&item);
        hears(&mut told, &item);

        told.esc();
        assert!(told.tab.is_cut(slice::from_ref(&item)));
        assert!(!told.tab.is_cut(&[elsewhere()]));
    }

    fn elsewhere() -> QueueItemId {
        QueueItemId(ELSEWHERE.into())
    }

    /// The model reads what was typed since the Esc, and nobody cut that.
    #[test]
    fn a_run_is_cut_if_all_it_has_of_the_tab_is() {
        let told = Told::new();
        let first = told.push(message(FIRST, true));
        told.esc();
        let second = told.push(message(SECOND, true));

        let tab = &told.tab;
        assert!(tab.is_cut(slice::from_ref(&first)));
        assert!(tab.is_cut(&[first.clone(), elsewhere()]));
        assert!(!tab.is_cut(&[first, second]));
        assert!(!tab.is_cut(&[]));
    }

    /// A session can last for weeks.
    #[test]
    fn a_name_goes_with_its_prompt() {
        let mut told = Told::new();
        let of_a_plugin = HostItem {
            id: elsewhere(),
            by: Some(SubscriptionId::plugins()),
            work: QueuedWork::Compact { instructions: None },
        };
        let removed = told.push(message(FIRST, false));
        let stopped = told.push(message(SECOND, false));
        told.tab.remove(&removed);
        told.hears(SessionEvent::Queue {
            items: vec![of_a_plugin],
        });
        told.esc();

        for item in [removed, stopped, elsewhere()] {
            told.drops(&item, DropReason::Cancelled);
        }

        let entries = told.tab.shared.entries();
        assert!(entries.sent.is_empty());
        assert!(entries.stopped.is_empty() && entries.taken_back.is_empty());
    }

    #[test]
    fn a_compaction_shows_its_guidance() {
        let told = Told::new();
        told.push(compaction(Some(GUIDANCE)));
        assert_eq!(
            told.tab.panel_entries(&told.view)[0].text,
            format!("{COMPACT_LABEL} {GUIDANCE}")
        );
    }

    /// What was sent leaves the panel at once, and the next prompt is none of it.
    #[test]
    fn esc_drops_all_that_was_sent_and_nothing_typed_later() {
        let told = Told::new();
        told.push(message(FIRST, false));

        told.tab.cancel(&told.view);
        told.push(message(SECOND, false));

        assert_eq!(told.texts(), [SECOND]);
    }

    /// An item shows from the moment it is typed: before the host lists it,
    /// and until a run has it.
    #[test]
    fn an_item_shows_until_the_host_moves_it_on() {
        let mut told = Told::new();
        let posted = [FIRST, SECOND].map(|text| told.push(message(text, false)));

        told.queues(&posted[..1]);
        assert_eq!(told.texts(), [FIRST, SECOND]);

        told.starts(&posted[..1]);
        assert_eq!(told.texts(), [SECOND]);
    }

    /// The quit race: what the session dropped as it ended never ran, so the
    /// file keeps it queued. Anything else that dropped is gone.
    #[test_case(DropReason::SessionEnded, &[FIRST] ; "kept_when_the_session_ended")]
    #[test_case(DropReason::Cancelled, &[] ; "gone_when_cancelled")]
    fn a_dropped_item_stays_only_when_the_session_ended(reason: DropReason, kept: &[&str]) {
        let mut told = Told::new();
        let item = told.push(message(FIRST, false));
        told.queues(slice::from_ref(&item));

        told.tab.close();
        assert_eq!(told.texts(), [FIRST]);
        told.drops(&item, reason);
        assert!(told.tab.push(message(SECOND, false)).is_none());

        assert_eq!(told.texts(), kept);
    }

    /// The queue drained once no run is open and nothing the tab queued is left.
    #[test_case(false ; "drains_when_nothing_is_left")]
    #[test_case(true ; "waits_for_what_is_still_queued")]
    fn a_run_drains_once_nothing_is_left(queued_behind: bool) {
        let mut told = Told::new();
        let posted = [FIRST, SECOND].map(|text| told.push(message(text, true)));
        told.queues(&posted);
        if queued_behind {
            told.push(message(FIRST, false));
        }

        let run = told.starts(&posted);
        assert!(!told.tab.has_drained(&told.view));
        told.ends(run);

        assert_eq!(told.tab.has_drained(&told.view), !queued_behind);
    }

    /// However often the first one comes, it says nothing of a prompt typed behind it.
    #[test]
    fn a_second_esc_stops_what_was_typed_since_the_first() {
        let told = Told::new();
        told.push(message(FIRST, true));
        told.esc();
        let item = told.push(message(SECOND, true));
        assert_eq!(told.tab.items(&told.view), slice::from_ref(&item));
        assert!(!told.tab.is_cut(slice::from_ref(&item)));

        let stops = told.esc();

        assert!(told.tab.is_cut(slice::from_ref(&item)));
        let target = CancelTarget::Item { item };
        assert!(stops.contains(&Command::Cancel { target }));
    }

    /// The user saw it run, whoever sent it.
    #[test_case(true ; "with_a_prompt_of_the_tab")]
    #[test_case(false ; "of_another_client")]
    fn esc_stops_the_open_run(is_own: bool) {
        let mut told = Told::new();
        let mut items = vec![elsewhere()];
        if is_own {
            items.push(told.push(message(FIRST, false)));
        }
        let run = told.starts(&items);

        let target = CancelTarget::Run { run };
        assert_eq!(told.esc(), [Command::Cancel { target }]);
    }

    /// Between two commands the cut run could end, and a prompt that still waits would start
    /// one more.
    #[test_case(true ; "of_a_run_the_tab_knows")]
    #[test_case(false ; "of_a_run_the_tab_has_yet_to_hear_of")]
    fn an_esc_stops_what_waits_ahead_of_the_run(is_heard: bool) {
        let mut told = Told::new();
        let running = told.push(message(FIRST, true));
        let covered = told.push(message(SECOND, false));
        let run = is_heard.then(|| told.starts(slice::from_ref(&running)));
        let before = told.takes.commands().len();

        told.tab.cancel(&told.view);

        let cut = match run {
            Some(run) => CancelTarget::Run { run },
            None => CancelTarget::Item { item: running },
        };
        let targets = [CancelTarget::Item { item: covered }, cut];
        let esc = targets.map(|target| Command::Cancel { target });
        assert_eq!(told.takes.commands()[before..], esc, "{RUN_ENDS_FIRST}");
    }

    /// It still has them if its host ends.
    #[test]
    fn a_prompt_goes_out_as_typed_with_its_pictures() {
        let Told { tab, takes, view } = Told::new();
        let picture = ImageSource::new(ImageMediaType::Png, Arc::from(SECOND));
        let input = PromptInput {
            text: COMMAND_LINE.into(),
            images: vec![Image::from(&picture)],
        };
        let typed = QueuedMessage {
            text: COMMAND_LINE.into(),
            images: vec![picture],
        };
        tab.push(QueuedInput {
            work: Work::Prompt(typed),
            drawn: true,
        });

        let sent = Command::Prompt {
            input: input.clone(),
        };
        assert_eq!(takes.commands(), [sent]);
        let unrun = tab.take_unrun(&view, false).into_iter();
        let unrun = unrun.map(|(_, message)| PromptInput::from(&message));
        assert_eq!(unrun.collect::<Vec<_>>(), [input]);
    }

    /// What another client queued is that client's to run.
    #[test]
    fn esc_spares_what_another_client_has_queued() {
        let mut told = Told::new();
        told.queues(&[elsewhere()]);
        let commands = told.esc();
        assert!(commands.is_empty(), "{commands:?}");
    }

    /// The host queues a prompt until its message is told. So a queue told early in a run
    /// lists what the run has too, and that waits no more.
    #[test]
    fn a_queue_told_in_a_run_lets_it_drain() {
        let mut told = Told::new();
        let [running, next] = [FIRST, SECOND].map(|item| QueueItemId(item.into()));
        told.queues(slice::from_ref(&running));
        let run = told.starts(slice::from_ref(&running));
        told.queues(&[running, next.clone()]);
        told.drops(&next, DropReason::Removed);
        told.ends(run);

        assert!(told.tab.has_drained(&told.view));
    }

    /// A message the host refuses as the session stops, or hands to a run
    /// that never starts, never ran: the file keeps it queued, once.
    #[test_case(false ; "refused_as_the_session_ends")]
    #[test_case(true ; "handed_to_a_run_that_never_started")]
    fn a_message_caught_by_the_stop_stays_queued_once(handed: bool) {
        let mut told = Told::new();
        let item = told.push(message(FIRST, false));
        if handed {
            told.queues(slice::from_ref(&item));
        }

        told.tab.close();
        if handed {
            told.drops(&item, DropReason::SessionEnded);
        } else {
            let session = SessionId(SESSION.into());
            told.answers(&item, Err(ApiError::Ended { session }));
        }

        assert_eq!(told.texts(), [FIRST], "{NOT_KEPT_ONCE}");
    }

    /// The host ends with the first prompt in a run and the second behind it. The third never
    /// got there, and the user took the last one back.
    #[test]
    fn what_no_run_had_as_the_host_ended_is_handed_over_in_order() {
        let mut told = Told::new();
        let posted = [FIRST, SECOND].map(|text| told.push(message(text, false)));
        told.queues(&posted);
        told.starts(&posted[..1]);
        told.push(compaction(None));
        told.push(message(THIRD, true));
        let taken_back = told.push(message(GUIDANCE, false));
        told.tab.remove(&taken_back);

        assert_eq!(told.unrun(false), [SECOND, THIRD]);
        assert!(told.tab.is_empty(&told.view));
    }

    /// The run began, and the host ended before it told a message. A session without one has
    /// no file, so only the tab has the prompt.
    #[test_case(true, &[FIRST] ; "in_a_blank_session")]
    #[test_case(false, &[] ; "in_one_with_a_file")]
    fn a_first_prompt_whose_run_began_is_handed_over(is_blank: bool, unrun: &[&str]) {
        let mut told = Told::new();
        let item = told.push(message(FIRST, true));
        told.starts(&[item]);
        assert_eq!(told.unrun(is_blank), unrun);
    }

    /// The tab was behind as the prompt dropped, and only that the host names it nowhere
    /// says so. One it has yet to answer may still be on its way.
    #[test]
    fn what_the_host_took_and_names_nowhere_is_over() {
        let mut told = Told::new();
        let taken = told.push(message(FIRST, false));
        told.push(message(SECOND, false));
        answered(&mut told, &taken);
        assert_eq!(told.texts(), [SECOND]);
    }

    /// Nobody took back what waited as the agent died, and the tab may have been the only
    /// one to know of it.
    #[test_case(false ; "in_the_panel")]
    #[test_case(true ; "on_screen_already")]
    fn what_waits_as_the_agent_dies_is_not_taken_back(drawn: bool) {
        let mut told = Told::new();
        let item = told.push(message(FIRST, drawn));
        told.drops(&item, DropReason::SessionEnded);
        let recovered = told.tab.recover(&told.view);

        let kept = recovered.into_iter().map(|(item, _)| item);
        let kept = kept.chain(told.tab.items(&told.view));
        assert_eq!(kept.collect::<Vec<_>>(), [item]);
    }

    impl TabQueue {
        /// What the tab still keeps track of, by the map that holds it.
        pub(crate) fn tracked(&self) -> Vec<&'static str> {
            let entries = self.shared.entries();
            let mut names = entries.stopped.iter().chain(&entries.taken_back);
            [
                ("sent", entries.sent.iter().any(|entry| !entry.is_left)),
                ("names", names.any(|item| !entries.has_sent(item))),
            ]
            .into_iter()
            .filter_map(|(name, held)| held.then_some(name))
            .collect()
        }

        /// All the tab has yet to hear the end of, and what the bubble of each says.
        pub(crate) fn unsettled(&self) -> Vec<(QueueItemId, Option<String>)> {
            let entries = self.shared.entries();
            let sent = entries.sent.iter();
            let unsettled = sent.filter(|entry| !entry.is_left);
            let said = |entry: &Entry| Some(entry.queued.message()?.text.clone());
            unsettled.map(|it| (it.item.clone(), said(it))).collect()
        }

        /// The prompt that says `text` and is not on screen, which the agent's own events do not
        /// name.
        pub(crate) fn undrawn(&self, text: &str) -> Option<QueueItemId> {
            let entries = self.shared.entries();
            let mut undrawn = entries.sent.iter().filter(|entry| !entry.queued.drawn);
            let says = undrawn.find(|entry| {
                let message = entry.queued.message();
                message.is_some_and(|message| message.text == text)
            });
            says.map(|entry| entry.item.clone())
        }

        pub(in crate::agent) async fn until_heard(&self) {
            let _ = self.when_heard().await;
        }

        /// The rows of the panel the tab sent itself.
        pub(in crate::agent) fn own_panel(&self, told: &SessionView) -> Vec<QueueItemId> {
            let entries = self.shared.entries();
            entries
                .panel(told)
                .map(|entry| entry.item.clone())
                .collect()
        }

        /// What the tab posted and no run has yet, by item.
        pub(in crate::agent) fn items(&self, told: &SessionView) -> Vec<QueueItemId> {
            let entries = self.shared.entries();
            let items = entries.waiting(told);
            items.map(|entry| entry.item.clone()).collect()
        }
    }
}
