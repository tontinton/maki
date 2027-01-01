//! The tab's queue as the tab shows it. The queue itself is the host's: the
//! tab posts each change to the host as it is made, so the host applies
//! them in the order made. The tab keeps one list of what it sent, from the moment
//! it is typed until its run ends or it drops. The panel shows what of it waits, among what the
//! host lists for other clients.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use maki_agent::ImageSource;
use maki_agent::permissions::PermissionAnswer as AgentAnswer;
use maki_lua::MoveOutcome;
use maki_protocol::{
    ApiError, AskAnswer, AskId, BtwId, CancelTarget, Command, CommandKey, ConfigChange, Cursor,
    DropReason, Image, Mode, PermissionAnswer, PermissionRule, PlanAct, PlanFile, PromptInput,
    QueueItem as HostItem, QueueItemId, QueuedWork, RunCause, RunId, RunRecord, SessionConfig,
    SessionId, SessionView, ShellId, SubscriptionId, ToolCallId, UiInput,
};
use maki_providers::provider::BoxFuture;
#[cfg(test)]
use maki_server::persist::Leaving;
use maki_server::persist::Waiting;
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use super::host::{A_PLUGIN, ANOTHER_CLIENT};
use super::port::{Acked, SessionPort};
use super::settings::{Kept, Said, Settings};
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
    /// The tab's own number of the run it is for, which no host knows. It says what the fold
    /// cannot: which of the prompts that went out an Esc or a rewind was meant for, as the
    /// host may hear of that before or after it starts their run.
    pub(crate) run_id: u64,
    /// `true` when the UI already drew the bubble (immediate dispatch).
    /// `false` when the user typed while the agent was busy: the UI draws it
    /// once a run takes it. A compaction has none.
    pub(crate) displayed: bool,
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
    fn prompt(&self) -> Option<String> {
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

/// A command the tab posted, and the host's answer to come.
pub(crate) struct Posted {
    pub(crate) asked: Asked,
    pub(crate) ack: BoxFuture<'static, Acked>,
}

/// What a refusal undoes.
pub(crate) enum Asked {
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
    /// The tab's answer to a host ask, which then did not count.
    Answer(AskId),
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

/// What the host has of an entry.
#[derive(PartialEq)]
enum Stage {
    /// Nobody said that it has it, so it may still be on its way.
    Sent,
    /// Its queue, a run or its answer said so. Once neither its queue nor a run names it,
    /// it is over.
    Taken,
    /// A model answered behind it, or a rewind takes it. A host that restarts does not get
    /// it again, also if a summary took its message.
    Stored,
}

/// What the tab sent, until its run ended or it dropped. One the user took back stays as
/// well, since a run may have been faster and is then still his.
struct Entry {
    item: QueueItemId,
    /// As the tab sent it. `displayed` ones already sit in the chat, so hiding
    /// them here stops the panel from reserving a row the run is about to free,
    /// which used to make the bubble hop up by one frame.
    queued: QueuedInput,
    stage: Stage,
    /// The answers to come, one for each time it went out. After a restart one of the host
    /// before can still come, and only the last counts.
    unanswered: usize,
}

impl Entry {
    fn as_waiting(&self) -> Option<Waiting> {
        Some((self.item.clone(), self.queued.prompt()?))
    }

    fn visible_in_panel(&self) -> bool {
        !self.queued.displayed || self.queued.message().is_none()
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
        let mut clients = told.clients.iter();
        let client = clients.find(|it| Some(&it.subscription) == queued.by.as_ref());
        let unnamed = match is_of_a_plugin(queued) {
            true => A_PLUGIN,
            false => ANOTHER_CLIENT,
        };
        let client = client.map_or(unnamed, |it| it.subscriber.client.name.as_str());
        QueueEntry {
            text: Cow::Owned(one_line(&entry.text)),
            client: Some(one_line(client)),
            ..entry
        }
    }
}

/// The root run the host has open, and the items it runs.
struct OpenRun {
    run: RunId,
    items: Vec<QueueItemId>,
}

#[derive(Default)]
struct Entries {
    /// All the tab sent that is not over, in order.
    sent: Vec<Entry>,
    /// Esc's line: what the tab queues under it never goes out, and it
    /// only rises.
    first_live: u64,
    /// The run on screen as the user hit Esc, the only one of another client that may stop:
    /// the tab's host hears of a run before the screen shows it. `None` if the tab did not
    /// say, and then any may.
    shown: Option<Option<RunId>>,
    /// What plugins had queued as the user hit Esc. It is nobody's own, so any Esc stops it.
    of_plugins: Vec<QueueItemId>,
    /// The tab is leaving the session, which takes nothing more.
    withdrawn: bool,
    open: Option<OpenRun>,
    /// A running subagent's child session, by the call that opened it.
    subagents: HashMap<String, SessionId>,
    /// The tab's subscriptions, under which the host lists what it sent. A run can take one
    /// Esc covers, which is no prompt of another client then.
    own: Vec<SubscriptionId>,
    /// What waits on the host, of every client. While another one has something there, no
    /// end of a run drains the queue.
    listed: Vec<QueueItemId>,
    /// What waited as the tab asked for a rewind. A run may take it before the
    /// cut and lose it to that. Its end takes the entry, and the screen hears of the cut
    /// later, which sends this again. A session that ends first keeps it queued.
    resend: Vec<(QueueItemId, QueuedInput)>,
    /// All the user took back, noted as he does it. None ever leaves, whatever the tab
    /// hears of it: a run may have it by then, and the host may hang before it gets to
    /// what became of it there.
    taken_back: HashSet<QueueItemId>,
    /// The last run that ended, until the tab hears the queue drained or the
    /// next run starts.
    ended: Option<Drain>,
}

/// The end of a run that left nothing to run. `run_id` is the tab's own id of
/// it, `None` for one another client or the host started.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Drain {
    pub(super) run_id: Option<u64>,
}

impl Entries {
    /// Lists `queued` under the item `key` names. `None` when Esc already covers
    /// its run or the session is stopping, and then it goes nowhere.
    ///
    /// The caller posts it before it lets go of the lock, or [`QueueFeed::unlisted`] could
    /// take one that has yet to be posted for one that went out.
    fn list(&mut self, key: &CommandKey, queued: QueuedInput) -> Option<QueueItemId> {
        let item = QueueItemId(key.0.clone());
        if self.withdrawn || queued.run_id < self.first_live {
            return None;
        }
        self.sent.push(Entry {
            item: item.clone(),
            queued,
            stage: Stage::Sent,
            unanswered: 1,
        });
        Some(item)
    }

    fn entry(&mut self, item: &QueueItemId) -> Option<&mut Entry> {
        self.sent.iter_mut().find(|entry| entry.item == *item)
    }

    fn runs(&self, item: &QueueItemId) -> bool {
        let open = self.open.as_ref();
        open.is_some_and(|open| open.items.contains(item))
    }

    /// What no run has yet, but for what the user took back.
    fn waiting(&self) -> impl Iterator<Item = &Entry> {
        let sent = self.sent.iter();
        let free = sent.filter(move |entry| !self.runs(&entry.item));
        free.filter(move |entry| !self.taken_back.contains(&entry.item))
    }

    /// What the panel shows of the tab's own.
    fn panel(&self) -> impl Iterator<Item = &Entry> {
        self.waiting().filter(|entry| entry.visible_in_panel())
    }

    /// The rows of the panel, in the order they run. That is the host's, and what it does not
    /// list yet comes last. The queue of the fold also has what the open run took, until its
    /// message is told.
    fn rows<'a>(&'a self, told: &'a SessionView) -> Vec<Row<'a>> {
        let mut own: Vec<&Entry> = self.panel().collect();
        let open = told.root.runs.last();
        let open = open.filter(|record| record.ended.is_none());
        let running = open.map_or(&[][..], |record| record.cause.items());
        let is_own = |queued: &HostItem| {
            queued.by.as_ref().is_some_and(|by| self.own.contains(by))
                || self.sent.iter().any(|entry| entry.item == queued.id)
        };
        let mut rows = Vec::new();
        for queued in &told.queue {
            let is_gone = running.contains(&queued.id) || self.taken_back.contains(&queued.id);
            if let Some(at) = own.iter().position(|entry| entry.item == queued.id) {
                rows.push(Row::Own(own.remove(at)));
            } else if !is_gone && !is_own(queued) {
                rows.push(Row::Other(queued));
            }
        }
        rows.extend(own.into_iter().map(Row::Own));
        rows
    }

    /// The part of [`Leaving`] that is about prompts.
    #[cfg(test)]
    fn left(&self) -> Leaving {
        let again = self.resend.iter();
        let again = again.filter(|(item, _)| !self.taken_back.contains(item));
        Leaving {
            taken_back: self.taken_back.clone(),
            waiting: again
                .filter_map(|(item, queued)| Some((item.clone(), queued.prompt()?)))
                .collect(),
            sent: self.waiting().filter_map(Entry::as_waiting).collect(),
            ..Leaving::default()
        }
    }

    /// The host has `items`.
    fn host_has(&mut self, items: &[QueueItemId]) {
        for entry in &mut self.sent {
            if entry.stage == Stage::Sent && items.contains(&entry.item) {
                entry.stage = Stage::Taken;
            }
        }
    }

    /// The open run has `items`, whose bubbles are in the chat from here on, also if they
    /// wait again after a restart.
    fn joined(&mut self, items: &[QueueItemId]) {
        self.host_has(items);
        self.listed.retain(|item| !items.contains(item));
        let joined = self.sent.iter_mut();
        for entry in joined.filter(|entry| items.contains(&entry.item)) {
            entry.queued.displayed = true;
        }
    }

    /// What the open run has goes out no more.
    fn store_running(&mut self) {
        if let Some(open) = &self.open {
            let running = self.sent.iter_mut();
            for entry in running.filter(|entry| open.items.contains(&entry.item)) {
                entry.stage = Stage::Stored;
            }
        }
    }

    /// It dropped, so it goes out no more.
    fn forget_resend(&mut self, item: &QueueItemId) {
        self.resend.retain(|(waited, _)| waited != item);
    }

    /// The tab's id of a run of `items`: its newest item's, the only run the
    /// tab still follows. `None` for a run the host started on its own.
    fn run_of(&self, items: &[QueueItemId]) -> Option<u64> {
        let own = self.sent.iter();
        let own = own.filter(|entry| items.contains(&entry.item));
        own.map(|entry| entry.queued.run_id).max()
    }

    /// With no run left, the tab hears the queue drained, once per run that
    /// ended. What the tab posted and the host has not listed yet still
    /// counts, so that run's end is the one that drains.
    fn drained(&mut self) -> Option<Drain> {
        let sent = self.sent.iter().map(|entry| &entry.item);
        let mut waiting = self.listed.iter().chain(sent);
        if self.open.is_some() || waiting.any(|item| !self.taken_back.contains(item)) {
            return None;
        }
        self.ended.take()
    }

    /// Esc's line moves past {run_id}: what it covers leaves the panel, and
    /// the host stops the run each item went to, unless that run's newest
    /// item is above the line. A late Esc then stops nothing newer: an item
    /// it covers that a newer run holds stays the run's, and one still
    /// queued drops without cutting a newer run, which may have taken it.
    /// Nothing of another client stops that the user has not seen run.
    fn cancel_through(&mut self, run_id: u64) -> Vec<Command> {
        let shown = self.shown.take();
        self.first_live = self.first_live.max(run_id.saturating_add(1));
        let first_live = self.first_live;
        let is_covered = |queued: &QueuedInput| queued.run_id < first_live;
        let sent = self.sent.iter().filter(|entry| is_covered(&entry.queued));
        let sent: Vec<QueueItemId> = sent.map(|entry| entry.item.clone()).collect();
        let resend = self.resend.extract_if(.., |(_, waited)| is_covered(waited));
        self.taken_back.extend(resend.map(|(item, _)| item));
        let mut covered = sent;
        covered.append(&mut self.of_plugins);
        self.taken_back.extend(covered.iter().cloned());

        let newest = self.open.as_ref().and_then(|open| self.run_of(&open.items));
        let is_newer = newest.is_some_and(|newest| newest >= first_live);
        let is_seen = |run: &RunId| {
            let shown = shown.as_ref();
            newest.is_some() || shown.is_none_or(|shown| shown.as_ref() == Some(run))
        };
        let open = self.open.as_ref();
        let cut = open.filter(|open| !is_newer && is_seen(&open.run));
        let cut = cut.map(|open| Command::Cancel {
            target: CancelTarget::Run {
                run: open.run.clone(),
            },
        });
        let queued = covered.into_iter().filter(|item| !self.runs(item));
        let queued = queued.map(|item| match is_newer {
            true => Command::QueueRemove { item },
            false => Command::Cancel {
                target: CancelTarget::Item { item },
            },
        });
        cut.into_iter().chain(queued).collect()
    }
}

/// The session on its host, and what the tab told it.
struct Host {
    session: Arc<dyn SessionPort>,
    /// The session's settings as the tab shows them.
    settings: Mutex<Settings>,
    said: Mutex<Said>,
}

struct Shared {
    entries: Mutex<Entries>,
    /// `None` for a tab no host serves, which shows what it queues and
    /// sends it nowhere.
    host: Option<Host>,
}

impl Shared {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn host(&self) -> Option<&dyn SessionPort> {
        self.host.as_ref().map(|host| &*host.session)
    }

    fn settings(&self) -> Option<MutexGuard<'_, Settings>> {
        let settings = &self.host.as_ref()?.settings;
        Some(settings.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn said(&self) -> Option<MutexGuard<'_, Said>> {
        let said = &self.host.as_ref()?.said;
        Some(said.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The UI's end: what the panel shows, and every change the tab makes to
/// its session's queue and runs, posted to the host as it is made.
#[derive(Clone)]
pub(crate) struct TabQueue {
    shared: Arc<Shared>,
    posted: UnboundedSender<Posted>,
}

/// The end the tab's host keeps current from the session's events.
pub(crate) struct QueueFeed {
    shared: Arc<Shared>,
}

/// What the tab starts its session with, which the host knows.
pub(crate) struct Start {
    pub(crate) host: Arc<dyn SessionPort>,
    pub(crate) config: SessionConfig,
    pub(crate) said: Said,
}

pub(crate) fn queue(start: Option<Start>) -> (TabQueue, QueueFeed, UnboundedReceiver<Posted>) {
    let (posted, posted_rx) = unbounded_channel();
    let host = start.map(|start| Host {
        settings: Mutex::new(Settings::new(start.config)),
        said: Mutex::new(start.said),
        session: start.host,
    });
    let shared = Arc::new(Shared {
        entries: Mutex::default(),
        host,
    });
    (
        TabQueue {
            shared: Arc::clone(&shared),
            posted,
        },
        QueueFeed { shared },
        posted_rx,
    )
}

impl TabQueue {
    /// Shows at once and reaches the host before this returns, under the item
    /// returned. `None` when Esc already covers its run or the session is
    /// stopping, and then it goes nowhere.
    pub(crate) fn push(&self, queued: QueuedInput) -> Option<QueueItemId> {
        let key = mint_key();
        let command = queued.command();
        let mut entries = self.shared.entries();
        let item = entries.list(&key, queued)?;
        if let Some(host) = self.shared.host() {
            let _ = self.posted.send(Posted {
                asked: Asked::Item(item.clone()),
                ack: host.post(key, command),
            });
        }
        Some(item)
    }

    /// [`Self::push`] for several at once. The host queues all of them in one
    /// step, so no save of its has only some.
    pub(crate) fn push_all(&self, queued: Vec<QueuedInput>) -> Vec<Option<QueueItemId>> {
        let mut posts = Vec::with_capacity(queued.len());
        let mut entries = self.shared.entries();
        let list = |queued: QueuedInput| {
            let key = mint_key();
            let command = queued.command();
            let item = entries.list(&key, queued)?;
            posts.push((key, command));
            Some(item)
        };
        let items: Vec<_> = queued.into_iter().map(list).collect();
        if let Some(host) = self.shared.host().filter(|_| !posts.is_empty()) {
            let sent = items.iter().flatten().cloned();
            for (item, ack) in sent.zip(host.post_all(posts)) {
                let _ = self.posted.send(Posted {
                    asked: Asked::Item(item),
                    ack,
                });
            }
        }
        items
    }

    /// The user takes `item` back, his own or that of another client.
    pub(crate) fn remove(&self, item: &QueueItemId) {
        {
            let mut entries = self.shared.entries();
            entries.forget_resend(item);
            entries.taken_back.insert(item.clone());
        }
        self.withdraw(item.clone());
    }

    /// Drops `item` unless it runs already.
    pub(crate) fn withdraw(&self, item: QueueItemId) {
        self.stop(Command::QueueRemove { item });
    }

    /// `item` runs as `run` from here on, unless it ran already.
    pub(crate) fn renumber(&self, item: &QueueItemId, run: u64) {
        let mut entries = self.shared.entries();
        if let Some(entry) = entries.entry(item) {
            entry.queued.run_id = run;
        }
    }

    /// The panel lists `item` from here on, since its bubble left the chat.
    pub(crate) fn show(&self, item: &QueueItemId) {
        let mut entries = self.shared.entries();
        if let Some(entry) = entries.entry(item) {
            entry.queued.displayed = false;
        }
    }

    /// The tab leaves the session: it sends nothing more, and the host hands nothing
    /// more to a run. So all that is queued stays queued, for the session file.
    pub(crate) fn close(&self) {
        self.shared.entries().withdrawn = true;
        if let Some(host) = self.shared.host() {
            host.leave();
        }
    }

    /// What the tab knows better than the host of what it sent, once it
    /// [closed](Self::close) the session. Only of use to an attached one.
    #[cfg(test)]
    pub(crate) fn left(&self) -> Leaving {
        let mut left = self.shared.entries().left();
        if let Some(settings) = self.shared.settings() {
            left.changes = settings.unheard();
        }
        left.plan = self.shared.said().and_then(|said| said.unheard_plan());
        left
    }

    /// Whether the tab sent what the host lists as sent by `by`.
    pub(crate) fn is_own(&self, by: Option<&SubscriptionId>) -> bool {
        by.is_some_and(|by| self.shared.entries().own.contains(by))
    }

    /// Who the tab is to its host, `None` before it subscribed.
    pub(crate) fn subscription(&self) -> Option<SubscriptionId> {
        self.shared.entries().own.last().cloned()
    }

    pub(crate) fn len(&self) -> usize {
        self.shared.entries().waiting().count()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The user wants none of `items` any more, which the panel let go of before.
    pub(crate) fn take_back(&self, items: impl IntoIterator<Item = QueueItemId>) {
        self.shared.entries().taken_back.extend(items);
    }

    /// The agent died. Hands back the prompts of the panel, for as long as the user may
    /// still want them, and empties it.
    pub(crate) fn recover(&self) -> Vec<Waiting> {
        let mut entries = self.shared.entries();
        let shown: Vec<_> = entries.panel().map(|entry| entry.item.clone()).collect();
        let shown = entries
            .sent
            .extract_if(.., |entry| shown.contains(&entry.item));
        shown.filter_map(|entry| entry.as_waiting()).collect()
    }

    /// Hands back what it took out, all that was sent under run `through` or
    /// before it. What the host handed to a run stays.
    pub(crate) fn clear_through(&self, through: u64) -> Vec<QueueItemId> {
        let removed: Vec<QueueItemId> = {
            let mut entries = self.shared.entries();
            // What is queued as the session stops is the session file's to keep.
            let is_live = !entries.withdrawn;
            let out = entries.waiting();
            let out = out.filter(|entry| is_live && entry.queued.run_id <= through);
            let out: Vec<_> = out.map(|entry| entry.item.clone()).collect();
            entries.taken_back.extend(out.iter().cloned());
            out
        };
        for item in &removed {
            self.withdraw(item.clone());
        }
        removed
    }

    /// Says which run is on screen and what plugins have queued, right before the Esc.
    pub(crate) fn shows(&self, open: Option<RunId>, of_plugins: Vec<QueueItemId>) {
        let mut entries = self.shared.entries();
        entries.shown = Some(open);
        entries.of_plugins = of_plugins;
    }

    /// Esc on {run_id}, a watermark on the tab's run ids: it and everything
    /// queued under it or before it never run, the run they are in stops,
    /// and a later Esc on an older run lets nothing back in. A run the host
    /// started on its own, like a compaction a plugin asked for, stops too.
    /// Nothing the line does not cover is touched, so a late Esc on a run
    /// that ended leaves the live one alone.
    pub(crate) fn cancel_through(&self, run_id: u64) {
        let commands = self.shared.entries().cancel_through(run_id);
        self.stop_together(commands);
    }

    /// Stops the run a result is about to start. Nobody can name that one yet, so the host
    /// is told to stop all.
    pub(crate) fn stop_wake(&self) {
        let target = CancelTarget::All;
        self.stop(Command::Cancel { target });
    }

    /// Stops the subagent the call {tool_use_id} opened, or the call itself
    /// before its subagent spoke.
    pub(crate) fn cancel_subagent(&self, tool_use_id: String) {
        let child = self.shared.entries().subagents.get(&tool_use_id).cloned();
        let target = match child {
            Some(child) => CancelTarget::Subagent { child },
            None => CancelTarget::Tool {
                call: ToolCallId(tool_use_id),
            },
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
    /// comes back under the key this returns, see [`super::HostUpdate::UiAnswered`].
    pub(crate) fn tell_ui(&self, input: UiInput) -> CommandKey {
        let key = mint_key();
        let is_for_a_plugin = input.is_for_a_plugin();
        let command = Command::Ui(input);
        match is_for_a_plugin {
            true => self.ask(key.clone(), command, Asked::Ui(key.clone())),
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

    /// The user's answer to the host's permission ask {ask}. A refusal
    /// means another answer won, see [`super::HostUpdate::AnswerLost`].
    pub(crate) fn answer(&self, ask: AskId, answer: AgentAnswer) {
        self.answer_form(
            ask,
            AskAnswer::Permission {
                answer: permission(answer),
            },
        );
    }

    /// [`Self::answer`] for an ask of any other kind.
    pub(crate) fn answer_form(&self, ask: AskId, answer: AskAnswer) {
        let command = Command::Answer {
            ask: ask.clone(),
            answer,
        };
        self.ask(mint_key(), command, Asked::Answer(ask));
    }

    /// For a command whose refusal changes nothing the tab shows: one that
    /// names what already left, or a session that ended.
    fn post(&self, command: Command) {
        if let Some(host) = self.shared.host() {
            drop(host.post(mint_key(), command));
        }
    }

    /// For a command that stops something. The tab shows it as over, so the user has to
    /// hear if that never reaches the host.
    pub(super) fn stop(&self, command: Command) {
        self.ask(mint_key(), command, Asked::Stop);
    }

    /// [`Self::stop`] for several, which the host takes in one step where that is possible.
    /// One by one, the run that the first cuts can end before the next one comes. The host
    /// then starts what waited behind it as one run, and a cancel of an old prompt in there
    /// cuts the newer ones too.
    fn stop_together(&self, commands: Vec<Command>) {
        let Some(host) = self.shared.host().filter(|_| !commands.is_empty()) else {
            return;
        };
        let posts = commands.into_iter().map(|command| (mint_key(), command));
        for ack in host.post_all(posts.collect()) {
            let asked = Asked::Stop;
            let _ = self.posted.send(Posted { asked, ack });
        }
    }

    /// For a command the tab shows as done already: its refusal comes back
    /// as what it undoes, see [`super::HostUpdate`].
    fn ask(&self, key: CommandKey, command: Command, asked: Asked) {
        if let Some(host) = self.shared.host() {
            let ack = host.post(key, command);
            let _ = self.posted.send(Posted { asked, ack });
        }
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
        if let Some(mut settings) = self.shared.settings() {
            settings.sent(&change, &key);
        }
        if let ConfigChange::Mode {
            mode: Mode::Plan { path: Some(path) },
        } = &change
            && let Some(mut said) = self.shared.said()
        {
            said.plans_in(path);
        }
        self.ask_change(key, change);
    }

    /// Tells the host what else the session keeps and it does not know yet, see
    /// [`Said::news`]. In plan mode the host takes no plan file but the one its mode names,
    /// which went out ahead of this by [`Self::change`].
    pub(crate) fn sync_kept(&self, kept: Kept, draft_gap: Duration) {
        let Some(mut said) = self.shared.said() else {
            return;
        };
        let commands = said.news(kept, draft_gap);
        drop(said);
        for command in commands {
            self.post(command);
        }
    }

    /// Tells the host to start no run by itself while `on`, or that it may again. Told
    /// when it differs from what was said last, so no way out of a form can leave a hold
    /// behind.
    pub(crate) fn sync_hold(&self, on: bool) {
        let said = self.shared.said();
        if said.is_some_and(|mut said| said.holds_wakes(on)) {
            self.post(Command::HoldWakes { on });
        }
    }

    /// See [`Said::adopted_plan`].
    pub(crate) fn adopted_plan(&self, plan: Option<PlanFile>) {
        if let Some(mut said) = self.shared.said() {
            said.adopted_plan(plan);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_title(&self, title: String) {
        self.post(Command::SetTitle { title });
    }

    pub(crate) fn set_cwd(&self, cwd: PathBuf) {
        self.ask(mint_key(), Command::SetCwd { cwd }, Asked::Cwd);
    }

    /// See [`Command::DrawCall`].
    pub(crate) fn draw_call(&self, call: ToolCallId, child: Option<SessionId>, click: Option<u32>) {
        self.post(Command::DrawCall { call, child, click });
    }

    /// The host's settings under the tab's changes it has not shown yet.
    pub(crate) fn shown_config(&self) -> Option<SessionConfig> {
        self.shared.settings().map(|settings| settings.shown())
    }

    /// See [`Settings::is_switching`].
    #[cfg(test)]
    pub(crate) fn is_switching(&self) -> bool {
        let settings = self.shared.settings();
        settings.is_some_and(|settings| settings.is_switching())
    }

    /// Has the host act on the plan, see [`super::HostUpdate::PlanTaken`].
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

    /// Cuts the session back to `to` on the host. It answers with
    /// [`super::HostUpdate::Rewound`] or [`super::HostUpdate::RewindSkipped`],
    /// and `waiting` is kept until then, see [`Self::take_resend`].
    pub(crate) fn rewind(
        &self,
        to: Cursor,
        waiting: Vec<(QueueItemId, QueuedInput)>,
    ) -> CommandKey {
        let key = mint_key();
        {
            let mut entries = self.shared.entries();
            entries.resend = waiting;
            // The cut takes the run that is open and gives the user its prompt back.
            entries.store_running();
        }
        self.ask(
            key.clone(),
            Command::Rewind { to },
            Asked::Rewind(key.clone()),
        );
        key
    }

    /// What waited as the tab asked for the rewind that is settled now, and
    /// neither the user nor another client took out since.
    pub(crate) fn take_resend(&self) -> Vec<(QueueItemId, QueuedInput)> {
        mem::take(&mut self.shared.entries().resend)
    }

    /// What the tab still keeps track of, by the map that holds it.
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> Vec<&'static str> {
        let entries = self.shared.entries();
        [
            ("sent", !entries.sent.is_empty()),
            ("open", entries.open.is_some()),
            ("listed", !entries.listed.is_empty()),
            ("ended", entries.ended.is_some()),
            ("resend", !entries.resend.is_empty()),
        ]
        .into_iter()
        .filter_map(|(name, held)| held.then_some(name))
        .collect()
    }

    /// The rows of the panel the tab sent itself.
    #[cfg(test)]
    pub(super) fn own_panel(&self) -> Vec<QueueItemId> {
        let entries = self.shared.entries();
        entries.panel().map(|entry| entry.item.clone()).collect()
    }

    /// What the tab posted and no run has yet, by item.
    #[cfg(test)]
    pub(super) fn items(&self) -> Vec<QueueItemId> {
        let entries = self.shared.entries();
        let items = entries.waiting();
        items.map(|entry| entry.item.clone()).collect()
    }

    /// The prompts of the tab that the panel shows.
    pub(crate) fn prompts(&self) -> Vec<Waiting> {
        let entries = self.shared.entries();
        entries.panel().filter_map(Entry::as_waiting).collect()
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        let prompts = self.prompts().into_iter();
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

impl QueueFeed {
    /// The tab's commands reach the host as `id` from here on.
    pub(super) fn subscribed(&self, id: SubscriptionId) {
        self.shared.entries().own.push(id);
    }

    /// A hold goes with its subscription, so a new one needs it said again. That goes out
    /// under the lock, or it could follow the word of the tab that it holds no more.
    pub(super) fn hold_again(&self) {
        if let (Some(said), Some(host)) = (self.shared.said(), self.shared.host())
            && said.is_holding_wakes()
        {
            drop(host.post(mint_key(), Command::HoldWakes { on: true }));
        }
    }

    /// The session's settings as the host announced them.
    pub(super) fn announced(&self, config: SessionConfig) {
        if let Some(mut settings) = self.shared.settings() {
            settings.announced(config);
        }
    }

    /// See [`Said::heard_plan`].
    pub(super) fn heard_plan(&self, path: Option<&Path>, shown: bool) {
        if let Some(mut said) = self.shared.said() {
            said.heard_plan(path, shown);
        }
    }

    /// The host answered the setting change `key`. `true` when it was still
    /// pending, so what the tab shows may change.
    pub(super) fn settled(&self, key: &CommandKey) -> bool {
        self.shared
            .settings()
            .is_some_and(|mut settings| settings.settled(key))
    }

    /// The host's queue now. What the open run has is in there too, until its message is
    /// told, and waits no more.
    pub(super) fn queued(&self, queued: &[QueueItemId]) {
        let mut entries = self.shared.entries();
        entries.host_has(queued);
        let waits = queued.iter().filter(|item| !entries.runs(item));
        let waits = waits.cloned().collect();
        entries.listed = waits;
    }

    /// One the session dropped as it ended never ran, so it stays queued for
    /// the session file. Returns the run whose drain this was waiting on.
    pub(super) fn dropped(&self, item: &QueueItemId, reason: &DropReason) -> Option<Drain> {
        let mut entries = self.shared.entries();
        if *reason != DropReason::SessionEnded {
            entries.sent.retain(|entry| entry.item != *item);
            entries.listed.retain(|listed| listed != item);
            entries.forget_resend(item);
        }
        entries.drained()
    }

    /// What the tab still waited to run as `item`, unless the user took it back.
    pub(super) fn waiting(&self, item: &QueueItemId) -> Option<String> {
        let entries = self.shared.entries();
        let entry = entries.waiting().find(|entry| entry.item == *item)?;
        Some(entry.as_queue_entry().text.into_owned())
    }

    /// The host lost all but the transcript, which `is_told` knows. What else the tab sent
    /// waits again, in the order it went out. Hands back what is over: what is stored, what
    /// the user took back, and all up to the last one that `is_told`. The host takes them
    /// in order, so one of those it has no message of dropped unheard.
    pub(super) fn restarted(&self, is_told: impl Fn(&QueueItemId) -> bool) -> Vec<QueueItemId> {
        let mut entries = self.shared.entries();
        let entries = &mut *entries;
        let sent = &mut entries.sent;
        let last_told = sent.iter().rposition(|entry| is_told(&entry.item));
        let behind = sent.split_off(last_told.map_or(0, |last| last + 1));
        let mut over = mem::take(sent);
        for mut entry in behind {
            if entry.stage == Stage::Stored || entries.taken_back.contains(&entry.item) {
                over.push(entry);
            } else {
                entry.stage = Stage::Sent;
                sent.push(entry);
            }
        }
        // The end of that run is not theirs.
        if let Some(open) = &mut entries.open {
            open.items.clear();
        }
        over.into_iter().map(|entry| entry.item).collect()
    }

    /// What went out and the host does not list, oldest first. See [`Entries::list`].
    pub(super) fn unlisted(&self) -> Vec<(CommandKey, Command)> {
        let entries = self.shared.entries();
        let unsent = self.shared.host().map(SessionPort::unsent);
        let unsent = unsent.unwrap_or_default();
        let unlisted = entries.waiting().filter(|entry| entry.stage == Stage::Sent);
        unlisted
            .map(|entry| (CommandKey(entry.item.0.clone()), &entry.queued))
            .filter(|(key, _)| !unsent.contains(key))
            .map(|(key, queued)| (key, queued.command()))
            .collect()
    }

    /// The host has the prompts of the open run in its file, so none goes out again.
    pub(super) fn answered(&self) {
        self.shared.entries().store_running();
    }

    /// `item` went out once more, so an answer from before says nothing any more.
    pub(super) fn sent_again(&self, item: &QueueItemId) {
        if let Some(entry) = self.shared.entries().entry(item) {
            entry.unanswered += 1;
        }
    }

    /// The host answered `item`. `false` if that says nothing: it is over already, or it
    /// went out again since.
    pub(super) fn take_answer(&self, item: &QueueItemId) -> bool {
        let mut entries = self.shared.entries();
        let Some(entry) = entries.entry(item) else {
            return false;
        };
        entry.unanswered = entry.unanswered.saturating_sub(1);
        entry.unanswered == 0
    }

    /// What of the tab's the host had queued, and no run is known to have.
    pub(super) fn unrun(&self) -> Vec<Waiting> {
        let entries = self.shared.entries();
        let had = entries.waiting().filter(|entry| entry.stage != Stage::Sent);
        had.map(|entry| (entry.item.clone(), entry.as_queue_entry().text.into_owned()))
            .collect()
    }

    pub(super) fn open_run(&self) -> Option<RunId> {
        let entries = self.shared.entries();
        entries.open.as_ref().map(|open| open.run.clone())
    }

    /// Whether the user waits for `item` and nothing says that it got to the host.
    pub(super) fn is_unsent(&self, item: &QueueItemId) -> bool {
        let entries = self.shared.entries();
        let mut waiting = entries.waiting();
        waiting.any(|entry| entry.item == *item && entry.stage == Stage::Sent)
    }

    /// The host refused it, so it never runs. One refused as the session
    /// ends stays queued like the rest.
    pub(super) fn refused(&self, item: &QueueItemId, error: &ApiError) -> Option<Drain> {
        let reason = match error {
            ApiError::Ended { .. } => DropReason::SessionEnded,
            _ => DropReason::Removed,
        };
        self.dropped(item, &reason)
    }

    /// The host took `item`, or may have, which what it tells next says.
    pub(super) fn took(&self, item: &QueueItemId) {
        self.shared.entries().host_has(slice::from_ref(item));
    }

    /// Once all the host told is read: lets go of what it took and neither queues nor runs
    /// any more. That is over, and the tab was behind as it was told.
    pub(super) fn drop_unnamed(&self) -> Vec<QueueItemId> {
        let mut entries = self.shared.entries();
        let Entries {
            sent, listed, open, ..
        } = &mut *entries;
        let running = open.as_ref().map_or(&[][..], |open| &open.items[..]);
        let is_named = |item: &QueueItemId| listed.contains(item) || running.contains(item);
        let is_over = |entry: &mut Entry| entry.stage != Stage::Sent && !is_named(&entry.item);
        let over = sent.extract_if(.., is_over);
        over.map(|entry| entry.item).collect()
    }

    /// The run whose drain waited on what is gone now.
    pub(super) fn drained(&self) -> Option<Drain> {
        self.shared.entries().drained()
    }

    /// The open run took it at a turn boundary.
    pub(super) fn steered(&self, item: QueueItemId) {
        let mut entries = self.shared.entries();
        entries.joined(slice::from_ref(&item));
        if let Some(open) = &mut entries.open {
            open.items.push(item);
        }
    }

    /// Returns the tab's id of the run, `None` for one the host started on
    /// its own.
    pub(super) fn run_started(&self, run: RunId, cause: RunCause) -> Option<u64> {
        let items = cause.items().to_vec();
        let mut entries = self.shared.entries();
        entries.joined(&items);
        let run_id = entries.run_of(&items);
        // A rebuilt catch-up tells of the run in flight again.
        entries.open = Some(OpenRun { run, items });
        entries.ended = None;
        run_id
    }

    /// The tab's id of a run it may have heard nothing of.
    pub(super) fn run_of(&self, record: &RunRecord) -> Option<u64> {
        self.shared.entries().run_of(record.cause.items())
    }

    /// Whether the tab has yet to hear of the end of a run: it is the one
    /// the tab has open, or it ran what the tab still waits on.
    pub(super) fn awaits_end(&self, record: &RunRecord) -> bool {
        let entries = self.shared.entries();
        let is_open = entries
            .open
            .as_ref()
            .is_some_and(|open| open.run == record.run);
        is_open || entries.run_of(record.cause.items()).is_some()
    }

    /// Returns the end when it drained the queue.
    pub(super) fn run_ended(&self, run: &RunId) -> Option<Drain> {
        let mut entries = self.shared.entries();
        let open = entries.open.take_if(|open| open.run == *run)?;
        entries.ended = Some(Drain {
            run_id: entries.run_of(&open.items),
        });
        entries
            .sent
            .retain(|entry| !open.items.contains(&entry.item));
        entries.drained()
    }

    pub(crate) fn subagent(&self, call: String, child: Option<SessionId>) {
        let mut entries = self.shared.entries();
        match child {
            Some(child) => entries.subagents.insert(call, child),
            None => entries.subagents.remove(&call),
        };
    }
}

/// Keys name commands, so none is ever reused, across processes too: the
/// host knows a prompt by the key it was queued under, after a reopen.
pub(crate) fn mint_key() -> CommandKey {
    CommandKey(MakiId::generate().to_string())
}

fn permission(answer: AgentAnswer) -> PermissionAnswer {
    match answer {
        AgentAnswer::AllowOnce => PermissionAnswer::AllowOnce,
        AgentAnswer::AllowSession => PermissionAnswer::AllowSession,
        AgentAnswer::AllowAlwaysProject => PermissionAnswer::AllowAlwaysProject,
        AgentAnswer::AllowAlwaysGlobal => PermissionAnswer::AllowAlwaysGlobal,
        AgentAnswer::Deny | AgentAnswer::Unattended => PermissionAnswer::Deny,
        AgentAnswer::DenyWithGuidance(guidance) => PermissionAnswer::DenyWithGuidance { guidance },
        AgentAnswer::DenyAlwaysProject => PermissionAnswer::DenyAlwaysProject,
        AgentAnswer::DenyAlwaysGlobal => PermissionAnswer::DenyAlwaysGlobal,
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::{OnceLock, Weak};

    use maki_protocol::{CursorSide, MessageId, ResumePoint, Subscription};
    use maki_providers::ImageMediaType;
    use maki_storage::sessions::SessionMeta;
    use test_case::test_case;

    use super::*;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const THIRD: &str = "third";
    const STALE_ANSWER: &str = "an answer of the host before was taken for the new one's";
    const HALF_SENT: &str = "the queue shows a prompt before it is posted";
    const NOT_SENT: &str = "a prompt that never went out passes for one that did";
    const GUIDANCE: &str = "keep the failing test names";
    const COMMAND_LINE: &str = "/project:review src";
    const RUN_ID: u64 = 4;
    const SESSION: &str = "session-stopping";
    const LATE_ESC_CUT: &str = "an Esc cut a run newer than its line";
    const ESC_IN_PARTS: &str = "a run can end between two commands of one Esc";
    const NOT_KEPT_ONCE: &str = "a message that never ran is kept queued exactly once";

    fn message(text: &str, run_id: u64, displayed: bool) -> QueuedInput {
        QueuedInput {
            work: Work::Prompt(QueuedMessage {
                text: text.into(),
                images: Vec::new(),
            }),
            run_id,
            displayed,
        }
    }

    fn compaction(instructions: Option<&str>) -> QueuedInput {
        QueuedInput {
            work: Work::Compact(instructions.map(str::to_owned)),
            run_id: 0,
            displayed: false,
        }
    }

    fn detached() -> (TabQueue, QueueFeed) {
        let (tx, feed, _posted) = queue(None);
        (tx, feed)
    }

    fn run() -> RunId {
        RunId(MakiId::generate().to_string())
    }

    #[test_case(message(FIRST, 0, false), true ; "deferred_message_visible")]
    #[test_case(message(FIRST, 0, true), false ; "displayed_message_hidden")]
    #[test_case(compaction(None), true ; "compact_visible")]
    fn panel_visibility(item: QueuedInput, visible: bool) {
        let (tx, _feed) = detached();
        tx.push(item);
        let expected = usize::from(visible);
        let told = SessionView::default();
        assert_eq!(tx.panel_len(&told), expected);
        assert_eq!(tx.panel_entries(&told).len(), expected);
    }

    #[test]
    fn only_a_text_is_kept_queued() {
        let (tab, _feed) = detached();
        for text in ["", FIRST] {
            tab.push(message(text, RUN_ID, false));
        }
        assert_eq!(tab.text_messages(), [FIRST]);
        assert_eq!(left(&tab), [FIRST]);
    }

    fn answered(feed: &QueueFeed, item: &QueueItemId) {
        assert!(feed.take_answer(item));
        feed.took(item);
        feed.drop_unnamed();
    }

    fn told_anew(feed: &QueueFeed, _item: &QueueItemId) {
        feed.drop_unnamed();
    }

    /// The user took the prompt out while the host lists it behind another run.
    /// Its own run is the tab's all the same, or one Esc cut would come back.
    #[test_case(answered ; "as_the_host_answers")]
    #[test_case(told_anew ; "as_the_host_tells_its_fold")]
    fn a_prompt_the_host_still_lists_keeps_its_run(hears: fn(&QueueFeed, &QueueItemId)) {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, RUN_ID, false)).unwrap();
        feed.queued(slice::from_ref(&item));
        tab.remove(&item);
        hears(&feed, &item);

        let elsewhere = QueueItemId(SECOND.into());
        for (item, own) in [(elsewhere, None), (item, Some(RUN_ID))] {
            let run = run();
            let items = vec![item];
            let started = feed.run_started(run.clone(), RunCause::Prompt { items });
            assert_eq!(started, own);
            feed.run_ended(&run);
        }
    }

    fn untouched(_tab: &TabQueue, _feed: &QueueFeed, _item: &QueueItemId) {}

    fn removed_by_the_user(tab: &TabQueue, _feed: &QueueFeed, item: &QueueItemId) {
        tab.remove(item);
    }

    fn cut_by_esc(tab: &TabQueue, _feed: &QueueFeed, _item: &QueueItemId) {
        tab.clear_through(u64::MAX);
        tab.cancel_through(RUN_ID);
    }

    fn dropped_elsewhere(_tab: &TabQueue, feed: &QueueFeed, item: &QueueItemId) {
        feed.dropped(item, &DropReason::Cancelled);
    }

    /// A run took the prompt before the cut, and the session ends before the tab
    /// hears of either. It stays queued, unless somebody took it out.
    #[test_case(untouched, &[FIRST] ; "untouched")]
    #[test_case(removed_by_the_user, &[] ; "removed_by_the_user")]
    #[test_case(cut_by_esc, &[] ; "cut_by_esc")]
    #[test_case(dropped_elsewhere, &[] ; "dropped_elsewhere")]
    fn what_waits_behind_a_rewind_stays_queued(
        act: fn(&TabQueue, &QueueFeed, &QueueItemId),
        kept: &[&str],
    ) {
        let (tab, feed) = detached();
        let queued = message(FIRST, RUN_ID, false);
        let item = tab.push(queued.clone()).unwrap();
        let to = Cursor {
            message: MessageId(SESSION.into()),
            side: CursorSide::Before,
        };
        tab.rewind(to, vec![(item.clone(), queued)]);
        act(&tab, &feed, &item);

        let run = run();
        let items = vec![item];
        feed.run_started(run.clone(), RunCause::Prompt { items });
        feed.run_ended(&run);

        assert_eq!(left(&tab), kept);
    }

    #[test]
    fn a_compaction_shows_its_guidance() {
        let (tx, _feed) = detached();
        tx.push(compaction(Some(GUIDANCE)));
        assert_eq!(
            tx.panel_entries(&SessionView::default())[0].text,
            format!("{COMPACT_LABEL} {GUIDANCE}")
        );
    }

    /// Esc is a watermark: what it covers leaves the panel at once, and a
    /// push under it is refused later too.
    #[test]
    fn esc_drops_what_it_covers_and_refuses_it_later() {
        let (tx, _feed) = detached();
        tx.push(message(FIRST, RUN_ID, false));
        tx.push(message(SECOND, RUN_ID + 1, false));

        tx.cancel_through(RUN_ID);
        tx.push(message(FIRST, RUN_ID, false));

        assert_eq!(tx.text_messages(), [SECOND]);
    }

    /// An item shows from the moment it is typed: before the host lists it,
    /// and until a run has it.
    #[test]
    fn an_item_shows_until_the_host_moves_it_on() {
        let (tx, feed) = detached();
        tx.push(message(FIRST, 0, false));
        tx.push(message(SECOND, 0, false));
        let posted = tx.items();

        feed.queued(&posted[..1]);
        assert_eq!(tx.text_messages(), [FIRST, SECOND]);

        started(&feed, &run(), &posted[0]);
        assert_eq!(tx.text_messages(), [SECOND]);
    }

    /// The quit race: what the session dropped as it ended never ran, so the
    /// file keeps it queued. Anything else that dropped is gone.
    #[test_case(DropReason::SessionEnded, &[FIRST] ; "kept_when_the_session_ended")]
    #[test_case(DropReason::Cancelled, &[] ; "gone_when_cancelled")]
    fn a_dropped_item_stays_only_when_the_session_ended(reason: DropReason, kept: &[&str]) {
        let (tx, feed) = detached();
        tx.push(message(FIRST, 0, false));
        let posted = tx.items();
        feed.queued(&posted);

        tx.close();
        assert_eq!(left(&tx), [FIRST]);
        feed.dropped(&posted[0], &reason);
        assert!(tx.push(message(SECOND, 0, false)).is_none());

        assert_eq!(left(&tx), kept);
    }

    /// The host stored it as it ended, so it has to hear that nobody wants it.
    #[test]
    fn a_prompt_taken_back_from_a_dead_session_is_named() {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, RUN_ID, false)).unwrap();
        feed.dropped(&item, &DropReason::SessionEnded);
        tab.remove(&item);
        assert_eq!(tab.left().taken_back, HashSet::from([item]));
    }

    /// A run ends drained once nothing the tab queued is left, and it goes by
    /// the tab's id of its newest item.
    #[test_case(false, Some(RUN_ID + 1) ; "drains_when_nothing_is_left")]
    #[test_case(true, None ; "waits_for_what_is_still_queued")]
    fn a_run_drains_by_its_newest_item(queued_behind: bool, newest: Option<u64>) {
        let (tx, feed) = detached();
        tx.push(message(FIRST, RUN_ID, true));
        tx.push(message(SECOND, RUN_ID + 1, true));
        let posted = tx.items();
        feed.queued(&posted);
        if queued_behind {
            tx.push(message(FIRST, RUN_ID + 1, false));
        }
        let run = run();

        feed.run_started(run.clone(), RunCause::Prompt { items: posted });

        let drained = newest.map(|run_id| Drain {
            run_id: Some(run_id),
        });
        assert_eq!(feed.run_ended(&run), drained);
    }

    /// However often the first one comes, it says nothing of a prompt typed behind it.
    #[test]
    fn a_second_esc_stops_what_was_typed_since_the_first() {
        let (tab, _feed) = detached();
        tab.push(message(FIRST, RUN_ID, true));
        tab.cancel_through(RUN_ID);
        let item = tab.push(message(SECOND, RUN_ID + 1, true)).unwrap();
        let stop = Command::Cancel {
            target: CancelTarget::Item { item },
        };
        let esc = |run_id| tab.shared.entries().cancel_through(run_id);
        assert!(!esc(RUN_ID).contains(&stop), "{LATE_ESC_CUT}");
        assert!(esc(RUN_ID + 1).contains(&stop));
    }

    /// The run each item went to stops only when Esc's line covers its
    /// newest item: a late Esc on an older run leaves the newer one alone,
    /// even with an older item of it in it.
    #[test_case(RUN_ID, false ; "late_esc_leaves_the_newer_run")]
    #[test_case(RUN_ID + 1, true ; "esc_on_the_run_stops_it")]
    fn esc_stops_a_run_only_through_its_newest_item(esc: u64, stops: bool) {
        let (tx, feed) = detached();
        tx.push(message(FIRST, RUN_ID, false));
        tx.push(message(SECOND, RUN_ID + 1, false));
        let posted = tx.items();
        feed.queued(&posted);
        let run = run();
        feed.run_started(run.clone(), RunCause::Prompt { items: posted });

        let commands = tx.shared.entries().cancel_through(esc);

        let cut = stops.then_some(Command::Cancel {
            target: CancelTarget::Run { run },
        });
        assert_eq!(commands, Vec::from_iter(cut), "{LATE_ESC_CUT}");
    }

    /// An item the line covers that is still queued drops, but never by a
    /// cancel that would cut the newer run, which may have taken it.
    #[test]
    fn a_late_esc_removes_what_is_queued_without_cutting() {
        let (tx, feed) = detached();
        tx.push(message(FIRST, RUN_ID + 1, true));
        let running = tx.items();
        feed.queued(&running);
        feed.run_started(run(), RunCause::Prompt { items: running });
        tx.push(message(SECOND, RUN_ID, false));
        let queued = tx.items();

        let commands = tx.shared.entries().cancel_through(RUN_ID);

        let item = queued[0].clone();
        assert_eq!(commands, [Command::QueueRemove { item }], "{LATE_ESC_CUT}");
    }

    /// Takes note of what the host gets in one step.
    #[derive(Default)]
    struct Steps(Mutex<Vec<Vec<Command>>>);

    impl SessionPort for Steps {
        fn post(&self, _: CommandKey, command: Command) -> BoxFuture<'static, Acked> {
            self.0.lock().unwrap().push(vec![command]);
            Box::pin(pending())
        }

        fn post_all(&self, posts: Vec<(CommandKey, Command)>) -> Vec<BoxFuture<'static, Acked>> {
            let commands: Vec<_> = posts.into_iter().map(|(_, command)| command).collect();
            let answer = |_: &Command| -> BoxFuture<'static, Acked> { Box::pin(pending()) };
            let answers = commands.iter().map(answer).collect();
            self.0.lock().unwrap().push(commands);
            answers
        }

        fn leave(&self) {}

        fn resubscribe(&self, _: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
            Box::pin(pending())
        }
    }

    /// Between two steps the cut run could end, and the covered prompt would go out in one
    /// run with the newer one. Its cancel would then cut both.
    #[test_case(true ; "of_a_run_the_tab_knows")]
    #[test_case(false ; "of_a_run_the_tab_has_yet_to_hear_of")]
    fn an_esc_reaches_the_host_in_one_step(is_heard: bool) {
        let steps = Arc::new(Steps::default());
        let (tab, feed, _posted) = hosted(Arc::clone(&steps) as _);
        let running = tab.push(message(FIRST, RUN_ID, true)).unwrap();
        let covered = tab.push(message(SECOND, RUN_ID, false)).unwrap();
        tab.push(message(THIRD, RUN_ID + 1, false));
        let run = run();
        if is_heard {
            started(&feed, &run, &running);
        }
        steps.0.lock().unwrap().clear();

        tab.cancel_through(RUN_ID);

        let cut = match is_heard {
            true => CancelTarget::Run { run },
            false => CancelTarget::Item { item: running },
        };
        let targets = [cut, CancelTarget::Item { item: covered }];
        let esc = targets.map(|target| Command::Cancel { target }).to_vec();
        assert_eq!(*steps.0.lock().unwrap(), [esc], "{ESC_IN_PARTS}");
    }

    /// Also as it goes out again to a host that restarted.
    #[test]
    fn a_prompt_goes_out_as_typed_with_its_pictures() {
        let steps = Arc::new(Steps::default());
        let (tab, feed, _posted) = hosted(Arc::clone(&steps) as _);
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
            run_id: RUN_ID,
            displayed: true,
        });

        let sent = vec![Command::Prompt { input }];
        assert_eq!(steps.0.lock().unwrap().concat(), sent);
        let again = feed.unlisted().into_iter().map(|(_, command)| command);
        assert_eq!(again.collect::<Vec<_>>(), sent);
    }

    /// What another client queued is that client's to run.
    #[test]
    fn esc_spares_what_another_client_has_queued() {
        let (tx, feed) = detached();
        feed.queued(&[QueueItemId(mint_key().0)]);
        let commands = tx.shared.entries().cancel_through(RUN_ID);
        assert!(commands.is_empty(), "{commands:?}");
    }

    /// The host queues a prompt until its message is told. So a queue told early in a run
    /// lists what the run has too, and that waits no more.
    #[test]
    fn a_queue_told_in_a_run_lets_it_drain() {
        let (_tab, feed) = detached();
        let [running, next] = [FIRST, SECOND].map(|item| QueueItemId(item.into()));
        let run = run();
        let items = vec![running.clone()];
        feed.queued(&items);
        feed.run_started(run.clone(), RunCause::Prompt { items });
        feed.queued(&[running, next.clone()]);
        feed.dropped(&next, &DropReason::Removed);

        assert_eq!(feed.run_ended(&run), Some(Drain { run_id: None }));
    }

    /// A message the host refuses as the session stops, or hands to a run
    /// that never starts, never ran: the file keeps it queued, once.
    #[test_case(false ; "refused_as_the_session_ends")]
    #[test_case(true ; "handed_to_a_run_that_never_started")]
    fn a_message_caught_by_the_stop_stays_queued_once(handed: bool) {
        let (tx, feed) = detached();
        tx.push(message(FIRST, RUN_ID, false));
        let posted = tx.items();
        if handed {
            feed.queued(&posted);
        }

        tx.close();
        if handed {
            feed.dropped(&posted[0], &DropReason::SessionEnded);
        } else {
            let ended = ApiError::Ended {
                session: SessionId(SESSION.into()),
            };
            feed.refused(&posted[0], &ended);
        }

        assert_eq!(left(&tx), [FIRST], "{NOT_KEPT_ONCE}");
    }

    fn texts(sent: Vec<(CommandKey, Command)>) -> Vec<String> {
        let texts = sent.into_iter().map(|(_, command)| match command {
            Command::Prompt { input } => input.text,
            other => panic!("{other:?}"),
        });
        texts.collect()
    }

    /// The host restarts with one prompt in a run and one behind it, and the tab types a
    /// third.
    #[test_case(false, &[FIRST, SECOND, THIRD] ; "nothing_reached_the_file")]
    #[test_case(true, &[SECOND, THIRD] ; "the_file_has_the_first")]
    fn what_a_restart_lost_goes_out_again_in_order(is_stored: bool, again: &[&str]) {
        let (tab, feed) = detached();
        let first = tab.push(message(FIRST, RUN_ID, true)).unwrap();
        let second = tab.push(message(SECOND, RUN_ID + 1, false)).unwrap();
        feed.queued(&[first.clone(), second]);
        started(&feed, &run(), &first);
        tab.push(message(THIRD, RUN_ID + 2, false));

        let over = feed.restarted(|item| is_stored && *item == first);
        assert_eq!(over.contains(&first), is_stored);
        feed.queued(&[]);
        assert_eq!(texts(feed.unlisted()), again);
    }

    /// The new host has only the last prompt. It takes them in order, so somebody dropped
    /// the one ahead of it.
    #[test]
    fn what_a_restarted_host_passed_over_is_over() {
        let (tab, feed) = detached();
        let sent = [FIRST, SECOND, THIRD].map(|text| tab.push(message(text, RUN_ID, false)));
        let [first, second, _] = sent.map(Option::unwrap);
        feed.queued(&[first.clone(), second.clone()]);

        assert_eq!(feed.restarted(|item| *item == second), [first, second]);
        assert_eq!(texts(feed.unlisted()), [THIRD]);
    }

    /// The host before the restart answers late. Taken for the new one's, that would say
    /// that the prompt is over.
    #[test]
    fn only_the_answer_to_the_last_post_counts() {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, RUN_ID, false)).unwrap();
        feed.restarted(|_| false);
        feed.sent_again(&item);

        assert!(!feed.take_answer(&item), "{STALE_ANSWER}");
        assert!(feed.drop_unnamed().is_empty(), "{STALE_ANSWER}");
        assert_eq!(tab.text_messages(), [FIRST]);
        assert!(feed.take_answer(&item));
    }

    /// The tab was behind as the prompt dropped, and only that the host names it nowhere
    /// says so. One it has yet to answer may still be on its way.
    #[test]
    fn what_the_host_took_and_names_nowhere_is_over() {
        let (tab, feed) = detached();
        let taken = tab.push(message(FIRST, RUN_ID, false)).unwrap();
        tab.push(message(SECOND, RUN_ID, false));
        answered(&feed, &taken);
        assert_eq!(tab.text_messages(), [SECOND]);
    }

    /// A host out of reach, where all that is posted waits.
    #[derive(Default)]
    struct Away {
        tab: OnceLock<Weak<Shared>>,
        posted: Mutex<HashSet<CommandKey>>,
    }

    impl SessionPort for Away {
        fn post(&self, key: CommandKey, _: Command) -> BoxFuture<'static, Acked> {
            let tab = self.tab.get().and_then(Weak::upgrade).unwrap();
            assert!(tab.entries.try_lock().is_err(), "{HALF_SENT}");
            self.posted.lock().unwrap().insert(key);
            Box::pin(pending())
        }

        fn unsent(&self) -> HashSet<CommandKey> {
            self.posted.lock().unwrap().clone()
        }

        fn leave(&self) {}

        fn resubscribe(&self, _: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
            Box::pin(pending())
        }
    }

    /// A tab whose session `host` runs.
    fn hosted(host: Arc<dyn SessionPort>) -> (TabQueue, QueueFeed, UnboundedReceiver<Posted>) {
        queue(Some(Start {
            host,
            config: SessionConfig {
                model: SESSION.into(),
                mode: Mode::Build,
                thinking: None,
                thinking_picked: false,
                fast: false,
                yolo: false,
                workflow: false,
                context_window: None,
            },
            said: Said::starting(&SessionMeta::default()),
        }))
    }

    /// The task of the tab asks what went out to the last host while the user types.
    #[test_case(|tab, queued| tab.push(queued) ; "alone")]
    #[test_case(|tab, queued| tab.push_all(vec![queued]).remove(0) ; "with_others")]
    fn a_prompt_that_waits_never_passes_for_one_that_went_out(
        push: fn(&TabQueue, QueuedInput) -> Option<QueueItemId>,
    ) {
        let away = Arc::new(Away::default());
        let (tab, feed, _posted) = hosted(Arc::clone(&away) as _);
        assert!(away.tab.set(Arc::downgrade(&tab.shared)).is_ok());

        assert!(push(&tab, message(FIRST, RUN_ID, false)).is_some());
        assert_eq!(tab.text_messages(), [FIRST]);
        assert!(feed.unlisted().is_empty(), "{NOT_SENT}");
    }

    /// He took it back, and the host may not have heard of that.
    #[test_case(cut_by_esc ; "cut_by_esc")]
    #[test_case(rewound ; "rewound")]
    fn a_prompt_nobody_wants_does_not_go_out_again(act: fn(&TabQueue, &QueueFeed, &QueueItemId)) {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, RUN_ID, true)).unwrap();
        feed.queued(slice::from_ref(&item));
        started(&feed, &run(), &item);
        act(&tab, &feed, &item);
        feed.restarted(|_| false);
        assert!(feed.unlisted().is_empty());
    }

    fn rewound(tab: &TabQueue, _feed: &QueueFeed, _item: &QueueItemId) {
        let to = Cursor {
            message: MessageId(SESSION.into()),
            side: CursorSide::Before,
        };
        tab.rewind(to, Vec::new());
    }

    fn started(feed: &QueueFeed, run: &RunId, item: &QueueItemId) {
        let items = vec![item.clone()];
        feed.run_started(run.clone(), RunCause::Prompt { items });
    }

    fn ended(feed: &QueueFeed, run: &RunId, _item: &QueueItemId) {
        feed.run_ended(run);
    }

    /// The host may have handed the prompt to a run just then, and may never hear what
    /// that did with it.
    #[test_case(removed_by_the_user, &[], true ; "removed_by_the_user")]
    #[test_case(removed_by_the_user, &[started], true ; "removed_as_its_run_started")]
    #[test_case(removed_by_the_user, &[started, ended], true ; "removed_as_its_run_ended")]
    #[test_case(cut_by_esc, &[], true ; "cut_by_esc")]
    #[test_case(cut_by_esc, &[started], true ; "cut_as_its_run_started")]
    #[test_case(cut_by_esc, &[started, ended], true ; "cut_as_its_run_ended")]
    #[test_case(untouched, &[], false ; "untouched")]
    #[test_case(untouched, &[started], false ; "untouched_as_its_run_started")]
    fn what_the_user_took_back_is_told_as_the_tab_leaves(
        act: fn(&TabQueue, &QueueFeed, &QueueItemId),
        heard: &[fn(&QueueFeed, &RunId, &QueueItemId)],
        is_back: bool,
    ) {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, RUN_ID, false)).unwrap();
        feed.queued(slice::from_ref(&item));
        act(&tab, &feed, &item);
        let run = run();
        for hear in heard {
            hear(&feed, &run, &item);
        }
        assert_eq!(tab.left().taken_back.contains(&item), is_back);
    }

    /// Nobody took back what waited as the agent died, and the tab may have been the only
    /// one to know of it.
    #[test_case(false ; "in_the_panel")]
    #[test_case(true ; "on_screen_already")]
    fn what_waits_as_the_agent_dies_is_not_taken_back(displayed: bool) {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, RUN_ID, displayed)).unwrap();
        feed.dropped(&item, &DropReason::SessionEnded);
        let recovered = tab.recover();

        let Leaving {
            sent, taken_back, ..
        } = tab.left();
        assert_eq!([recovered, sent].concat(), [(item, FIRST.to_owned())]);
        assert!(taken_back.is_empty());
    }

    /// The prompts that would go out again, each once.
    fn left(tab: &TabQueue) -> Vec<String> {
        let Leaving { waiting, sent, .. } = tab.left();
        let mut left: Vec<Waiting> = Vec::new();
        for prompt in waiting.into_iter().chain(sent) {
            if left.iter().all(|(item, _)| *item != prompt.0) {
                left.push(prompt);
            }
        }
        left.into_iter().map(|(_, text)| text).collect()
    }
}
