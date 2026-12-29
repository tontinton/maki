//! The tab's queue as the tab shows it. The queue itself is the host's: the
//! tab posts each change to the host as it is made, so the host applies
//! them in the order made, and shows an item from the moment it is typed
//! until the host's events say it ran, joined a run or dropped.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use maki_agent::permissions::PermissionAnswer as AgentAnswer;
use maki_agent::{AgentInput, CompactRequest, CompactTrigger, ImageSource, SessionControl};
use maki_lua::MoveOutcome;
use maki_protocol::{
    ApiError, AskAnswer, AskId, BtwId, CancelTarget, Command, CommandKey, ConfigChange, Cursor,
    DropReason, Image, PermissionAnswer, PermissionRule, PlanFile, PromptInput, QueueItemId,
    RunCause, RunId, RunRecord, SessionConfig, SessionId, ShellId, SubscriptionId, ToolCallId,
};
use maki_providers::provider::BoxFuture;
use maki_server::persist::{Leaving, Waiting};
use maki_server::{LocalInput, LocalPost, LocalWork};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use super::port::{Acked, SessionPort};
use super::settings::{Kept, Said, Settings};
use crate::components::input::Submission;
use crate::components::queue_panel::QueueEntry;
use crate::theme;

const COMPACT_LABEL: &str = "/compact";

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

#[derive(Clone)]
pub(crate) struct QueuedInput {
    pub(crate) text: String,
    pub(crate) input: AgentInput,
    pub(crate) run_id: u64,
    /// `true` when the UI already drew the bubble (immediate dispatch).
    /// `false` when the user typed while the agent was busy: the UI draws it
    /// once a run takes it.
    pub(crate) displayed: bool,
}

#[derive(Clone)]
pub(crate) struct Compaction {
    pub(crate) run_id: u64,
    /// A `/compact` or a plugin's request: only those two are queued.
    pub(crate) trigger: CompactTrigger,
    /// The session's workflow mode when it was asked for: the frame left
    /// behind must carry the tools the next run sends.
    pub(crate) workflow: bool,
}

impl Compaction {
    pub(crate) fn instructions(&self) -> Option<&str> {
        match &self.trigger {
            CompactTrigger::Manual(extra)
            | CompactTrigger::Requested(CompactRequest {
                instructions: extra,
                ..
            }) => extra.as_deref(),
            CompactTrigger::Auto | CompactTrigger::Overflow => None,
        }
    }

    fn label(&self) -> Cow<'static, str> {
        match self.instructions() {
            Some(extra) => Cow::Owned(format!("{COMPACT_LABEL} {extra}")),
            None => Cow::Borrowed(COMPACT_LABEL),
        }
    }
}

#[derive(Clone)]
pub(crate) enum QueueItem {
    Message(QueuedInput),
    Compact(Compaction),
}

impl QueueItem {
    /// The run the tab sent it under, which Esc cancels by.
    pub(crate) fn run_id(&self) -> u64 {
        match self {
            Self::Message(queued) => queued.run_id,
            Self::Compact(compaction) => compaction.run_id,
        }
    }

    /// It as it goes out again to wait in the panel.
    pub(crate) fn waiting(&self) -> Self {
        let mut waiting = self.clone();
        if let Self::Message(queued) = &mut waiting {
            queued.displayed = false;
        }
        waiting
    }

    pub(crate) fn set_run_id(&mut self, run_id: u64) {
        match self {
            Self::Message(queued) => queued.run_id = run_id,
            Self::Compact(compaction) => compaction.run_id = run_id,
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
    /// A rewind, which the tab applies only once the host cut, by its command's
    /// key.
    Rewind(CommandKey),
    /// A message typed in a subagent's tab, which then never reaches it.
    SubagentSend,
    /// The command `line` as it was typed, which then never runs, or nobody can tell.
    Shell { id: ShellId, line: String },
    /// The tab's answer to a host ask, which then did not count.
    Answer(AskId),
    /// The folder the user went to. The process is there all the same.
    Cwd,
    /// What the user stopped or took back. A host refuses that only for what is over, so
    /// nothing but a lost link leaves it going.
    Stop,
    /// A call the tab asked another host to move to the background.
    Move(oneshot::Sender<MoveOutcome>),
}

struct Entry {
    item: QueueItemId,
    /// As the tab sent it. `displayed` ones already sit in the chat, so hiding
    /// them here stops the panel from reserving a row the run is about to free,
    /// which used to make the bubble hop up by one frame.
    queued: QueueItem,
    /// The host listed it, so it leaving the host's queue means it left.
    confirmed: bool,
}

impl Entry {
    fn of(item: QueueItemId, queued: &QueueItem) -> Self {
        Self {
            item,
            queued: queued.clone(),
            confirmed: false,
        }
    }

    fn set_displayed(&mut self, on: bool) {
        if let QueueItem::Message(message) = &mut self.queued {
            message.displayed = on;
        }
    }

    /// What the session file keeps of it. `None` for a compaction and a wake, and for
    /// images alone, which the file has no place for.
    fn prompt(&self) -> Option<String> {
        match &self.queued {
            QueueItem::Message(message) => {
                Some(message.text.clone()).filter(|text| !text.is_empty())
            }
            QueueItem::Compact(_) => None,
        }
    }

    fn waiting(&self) -> Option<Waiting> {
        Some((self.item.clone(), self.prompt()?))
    }

    fn visible_in_panel(&self) -> bool {
        !matches!(&self.queued, QueueItem::Message(message) if message.displayed)
    }

    fn as_queue_entry(&self) -> QueueEntry<'static> {
        match &self.queued {
            QueueItem::Message(message) => QueueEntry {
                text: Cow::Owned(message.text.clone()),
                color: theme::current().foreground,
            },
            QueueItem::Compact(compaction) => QueueEntry {
                text: compaction.label(),
                color: theme::current()
                    .queue
                    .fg
                    .unwrap_or(theme::current().foreground),
            },
        }
    }
}

/// The root run the host has open, and the items it runs.
struct OpenRun {
    run: RunId,
    items: Vec<QueueItemId>,
    /// Those of the tab, until a model answered. A host that crashes before that may have
    /// none of them in its file.
    sent: Vec<Entry>,
}

#[derive(Default)]
struct Entries {
    items: Vec<Entry>,
    /// What left the host's queue for a run that has not started yet, in
    /// order. A session that ends before it starts leaves it queued.
    handed: Vec<Entry>,
    /// Esc's line: what the tab queues under it never goes out, and it
    /// only rises.
    first_live: u64,
    /// What the Esc about to come may stop of other clients. `None` when the
    /// tab did not say, and then all of it.
    shown: Option<Shown>,
    /// The tab is leaving the session, which takes nothing more.
    withdrawn: bool,
    /// The tab's run id of every item it posted that has not ended.
    runs: HashMap<QueueItemId, u64>,
    /// Those of them the host has yet to answer, so they may still be on their way. Once
    /// for each time one went out.
    unanswered: Vec<QueueItemId>,
    open: Option<OpenRun>,
    /// A running subagent's child session, by the call that opened it.
    subagents: HashMap<String, SessionId>,
    /// What other clients queued and no run holds yet.
    others: Vec<Other>,
    /// The tab's subscriptions, under which the host lists what it sent.
    own: Vec<SubscriptionId>,
    /// The host's queue as it told it last, what the user took out of the tab's
    /// included.
    listed: Vec<QueueItemId>,
    /// What the tab let go of though it heard no end of it. The next run to
    /// start either has it or proves it dropped.
    unnamed: Vec<QueueItemId>,
    /// Those of them that count as queued if the session ends before they ran.
    lost: Vec<Entry>,
    /// What waited as the tab asked for a rewind. A run may take it before the
    /// cut and lose it to that, and then it goes out again once the tab hears of
    /// the cut. A session that ends first keeps it queued.
    resend: Vec<(QueueItemId, QueueItem)>,
    /// All the user took back, noted as he does it. None ever leaves, whatever the tab
    /// hears of it: a run may have it by then, and the host may hang before it gets to
    /// what became of it there.
    taken_back: HashSet<QueueItemId>,
    /// The last run that ended, until the tab hears the queue drained or the
    /// next run starts.
    ended: Option<Drain>,
}

/// What runs of other clients the user saw as they hit Esc. The tab's host
/// hears of a run before the screen shows it.
pub(crate) struct Shown {
    pub(crate) run: Option<RunId>,
    /// What left the queue for a run.
    pub(crate) handed: Vec<QueueItemId>,
}

impl Shown {
    fn has(&self, open: &OpenRun) -> bool {
        self.run.as_ref() == Some(&open.run)
            || open.items.iter().any(|item| self.handed.contains(item))
    }
}

struct Other {
    item: QueueItemId,
    /// Off the host's queue, so a run is about to take it.
    handed: bool,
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
    fn list(&mut self, key: &CommandKey, queued: &QueueItem) -> Option<QueueItemId> {
        let item = QueueItemId(key.0.clone());
        if self.withdrawn || queued.run_id() < self.first_live {
            return None;
        }
        self.items.push(Entry::of(item.clone(), queued));
        self.runs.insert(item.clone(), queued.run_id());
        self.unanswered.push(item.clone());
        Some(item)
    }

    /// The prompts among `entries` that go out again if the session ends now.
    fn waiting<'a>(&self, entries: impl Iterator<Item = &'a Entry>) -> Vec<Waiting> {
        let live = entries.filter(|entry| !self.taken_back.contains(&entry.item));
        live.filter_map(Entry::waiting).collect()
    }

    /// The part of [`Leaving`] that is about prompts.
    fn left(&self) -> Leaving {
        let again = self.resend.iter();
        let again: Vec<Entry> = again
            .map(|(item, queued)| Entry::of(item.clone(), queued))
            .collect();
        let sent = self.handed.iter().chain(&self.lost).chain(&self.items);
        Leaving {
            taken_back: self.taken_back.clone(),
            waiting: self.waiting(again.iter()),
            sent: self.waiting(sent),
            ..Leaving::default()
        }
    }

    /// Returns what the tab sent as `item`.
    fn gone(&mut self, item: &QueueItemId) -> Option<Entry> {
        self.others.retain(|other| other.item != *item);
        let waiting = [&mut self.items, &mut self.handed, &mut self.lost];
        let mut gone = waiting
            .into_iter()
            .flat_map(|entries| entries.extract_if(.., |entry| entry.item == *item));
        gone.next()
    }

    /// The host answered `item`. `false` for an answer from before it went out again: then
    /// only the next one counts.
    fn take_answer(&mut self, item: &QueueItemId) -> bool {
        if let Some(at) = self.unanswered.iter().position(|sent| sent == item) {
            self.unanswered.swap_remove(at);
        }
        !self.unanswered.contains(item)
    }

    /// It dropped, so it goes out no more.
    fn forget_resend(&mut self, item: &QueueItemId) {
        self.resend.retain(|(waited, _)| waited != item);
    }

    /// Whether it is queued, on its way to a run or in the open one.
    fn holds(&self, item: &QueueItemId) -> bool {
        let mut waiting = self.items.iter().chain(&self.handed);
        let open = self.open.as_ref();
        self.listed.contains(item)
            || waiting.any(|entry| entry.item == *item)
            || open.is_some_and(|open| open.items.contains(item))
    }

    /// The tab's id of a run of `items`: its newest item's, the only run the
    /// tab still follows. `None` for a run the host started on its own.
    fn run_of(&self, items: &[QueueItemId]) -> Option<u64> {
        items
            .iter()
            .filter_map(|item| self.runs.get(item))
            .max()
            .copied()
    }

    /// With no run left, the tab hears the queue drained, once per run that
    /// ended. What the tab posted and the host has not listed yet still
    /// counts, so that run's end is the one that drains.
    fn drained(&mut self) -> Option<Drain> {
        let is_empty = self.items.is_empty() && self.handed.is_empty() && self.others.is_empty();
        if self.open.is_some() || !is_empty {
            return None;
        }
        self.ended.take()
    }

    /// Esc's line moves past {run_id}: what it covers leaves the panel, and
    /// the host stops the run each item went to, unless that run's newest
    /// item is above the line. A late Esc then stops nothing newer: an item
    /// it covers that a newer run holds stays the run's, and one still
    /// queued drops without cutting a newer run, which may have taken it.
    /// What another client queued stops by its item once it left the queue,
    /// as the run about to take it has no name yet. Nothing of another client
    /// stops that the user has not seen run.
    fn cancel_through(&mut self, run_id: u64) -> Vec<Command> {
        let shown = self.shown.take();
        self.first_live = self.first_live.max(run_id.saturating_add(1));
        let first_live = self.first_live;
        self.items
            .retain(|entry| entry.queued.run_id() >= first_live);
        let covered = self.runs.iter().filter(|(_, run)| **run < first_live);
        self.taken_back
            .extend(covered.map(|(item, _)| item.clone()));
        let is_covered = |(_, waited): &mut (_, QueueItem)| waited.run_id() < first_live;
        let covered = self.resend.extract_if(.., is_covered);
        self.taken_back.extend(covered.map(|(item, _)| item));
        let covers =
            |items: &[QueueItemId]| self.run_of(items).is_none_or(|newest| newest < first_live);
        let handed: Vec<QueueItemId> = self.handed.iter().map(|entry| entry.item.clone()).collect();
        let handed_newer = !covers(&handed);
        let open_newer = self.open.as_ref().is_some_and(|open| !covers(&open.items));
        let newer = open_newer || handed_newer;
        let is_seen = |open: &&OpenRun| {
            self.run_of(&open.items).is_some() || shown.as_ref().is_none_or(|it| it.has(open))
        };
        let mut commands: Vec<Command> = self
            .open
            .iter()
            .filter(|open| !open_newer && is_seen(open))
            .map(|cut| Command::Cancel {
                target: CancelTarget::Run {
                    run: cut.run.clone(),
                },
            })
            .collect();
        for (item, _) in self.runs.iter().filter(|(_, run)| **run < first_live) {
            let held = self
                .open
                .as_ref()
                .is_some_and(|open| open.items.contains(item))
                || (handed_newer && handed.contains(item));
            if held {
                continue;
            }
            let item = item.clone();
            commands.push(if newer {
                Command::QueueRemove { item }
            } else {
                Command::Cancel {
                    target: CancelTarget::Item { item },
                }
            });
        }
        let is_handed = |other: &&Other| {
            let shown = shown.as_ref();
            other.handed && shown.is_none_or(|it| it.handed.contains(&other.item))
        };
        let others = self
            .others
            .iter()
            .filter(|other| !newer && is_handed(other));
        commands.extend(others.map(|other| Command::Cancel {
            target: CancelTarget::Item {
                item: other.item.clone(),
            },
        }));
        commands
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
    pub(crate) fn push(&self, queued: QueueItem) -> Option<QueueItemId> {
        let key = mint_key();
        let mut entries = self.shared.entries();
        let item = entries.list(&key, &queued)?;
        if let Some(host) = self.shared.host() {
            let (command, local) = command_of(queued);
            let _ = self.posted.send(Posted {
                asked: Asked::Item(item.clone()),
                ack: host.post(key, command, Some(local)),
            });
        }
        Some(item)
    }

    /// [`Self::push`] for several at once. The host queues all of them in one
    /// step, so no save of its has only some.
    pub(crate) fn push_all(&self, queued: Vec<QueueItem>) -> Vec<Option<QueueItemId>> {
        let mut posts = Vec::with_capacity(queued.len());
        let mut entries = self.shared.entries();
        let list = |queued: QueueItem| {
            let key = mint_key();
            let item = entries.list(&key, &queued)?;
            let (command, local) = command_of(queued);
            let local = Some(local);
            posts.push(LocalPost {
                key,
                command,
                local,
            });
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

    /// By its place in the panel.
    pub(crate) fn remove(&self, index: usize) -> Option<QueueItemId> {
        let item = {
            let mut entries = self.shared.entries();
            let items = entries.items.iter().enumerate();
            let mut shown = items.filter(|(_, entry)| entry.visible_in_panel());
            let (at, _) = shown.nth(index)?;
            let item = entries.items.remove(at).item;
            entries.forget_resend(&item);
            entries.taken_back.insert(item.clone());
            item
        };
        self.withdraw(item.clone());
        Some(item)
    }

    /// Drops `item` unless it runs already.
    pub(crate) fn withdraw(&self, item: QueueItemId) {
        self.stop(Command::QueueRemove { item });
    }

    /// `item` runs as `run` from here on, unless it ran already.
    pub(crate) fn renumber(&self, item: &QueueItemId, run: u64) {
        let mut entries = self.shared.entries();
        let entries = &mut *entries;
        if let Some(sent_under) = entries.runs.get_mut(item) {
            *sent_under = run;
        }
        let waiting = entries.items.iter_mut().chain(&mut entries.handed);
        for entry in waiting.filter(|entry| entry.item == *item) {
            entry.queued.set_run_id(run);
        }
    }

    /// The panel lists `item` from here on, since its bubble left the chat.
    pub(crate) fn show(&self, item: &QueueItemId) {
        let mut entries = self.shared.entries();
        let entries = &mut *entries;
        let mut waiting = entries.items.iter_mut().chain(&mut entries.handed);
        if let Some(entry) = waiting.find(|entry| entry.item == *item) {
            entry.set_displayed(false);
        }
    }

    /// The tab leaves the session: it sends nothing more, and the host hands nothing
    /// more to a run. So all that is queued stays queued, for the session file. Returns
    /// the newest run the host has, one of another client the tab never heard of
    /// included.
    pub(crate) fn close(&self) -> u64 {
        self.shared.entries().withdrawn = true;
        let newest = self.shared.host().and_then(SessionPort::leave);
        newest.unwrap_or_default()
    }

    /// What the tab knows better than the host of what it sent, once it
    /// [closed](Self::close) the session.
    pub(crate) fn left(&self) -> Leaving {
        let mut left = self.shared.entries().left();
        if let Some(settings) = self.shared.settings() {
            left.changes = settings.unheard();
        }
        left.plan = self.shared.said().and_then(|said| said.unheard_plan());
        left
    }

    /// Whether the tab sent `item`, which the host lists as sent by `by`.
    pub(crate) fn is_own(&self, item: &QueueItemId, by: Option<&SubscriptionId>) -> bool {
        let entries = self.shared.entries();
        entries.runs.contains_key(item) || by.is_some_and(|by| entries.own.contains(by))
    }

    pub(crate) fn len(&self) -> usize {
        self.shared.entries().items.len()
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
        let shown = entries
            .items
            .extract_if(.., |entry| entry.visible_in_panel());
        shown.filter_map(|entry| entry.waiting()).collect()
    }

    /// Hands back what it took out, all that was sent under run `through` or
    /// before it. What the host handed to a run stays.
    pub(crate) fn clear_through(&self, through: u64) -> Vec<QueueItemId> {
        let removed: Vec<QueueItemId> = {
            let mut entries = self.shared.entries();
            // What is queued as the session stops is the session file's to keep.
            let is_live = !entries.withdrawn;
            let out = entries
                .items
                .extract_if(.., |entry| is_live && entry.queued.run_id() <= through);
            out.map(|entry| entry.item).collect()
        };
        self.take_back(removed.iter().cloned());
        for item in &removed {
            self.withdraw(item.clone());
        }
        removed
    }

    /// Says what the user sees of other clients, right before the Esc.
    pub(crate) fn shows(&self, shown: Shown) {
        self.shared.entries().shown = Some(shown);
    }

    /// Esc on {run_id}, a watermark on the tab's run ids: it and everything
    /// queued under it or before it never run, the run they are in stops,
    /// and a later Esc on an older run lets nothing back in. A run the host
    /// started on its own, like a compaction a plugin asked for, stops too.
    /// Nothing the line does not cover is touched, so a late Esc on a run
    /// that ended leaves the live one alone.
    pub(crate) fn cancel_through(&self, run_id: u64) {
        let commands = self.shared.entries().cancel_through(run_id);
        for command in commands {
            self.stop(command);
        }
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

    /// Has the host move {call} to the background, for a tab without the plugins of its
    /// session.
    pub(crate) fn move_to_background(&self, call: ToolCallId) -> oneshot::Receiver<MoveOutcome> {
        let (told, answer) = oneshot::channel();
        self.ask(mint_key(), Command::Background { call }, Asked::Move(told));
        answer
    }

    /// See [`SessionPort::inbox`].
    pub(crate) fn inbox(&self, call: &str) -> Option<Arc<SessionControl>> {
        self.shared.host()?.inbox(call)
    }

    /// A message typed in a subagent's tab, for its inbox.
    pub(crate) fn send_to_subagent(&self, child: SessionId, input: PromptInput) {
        let command = Command::SubagentSend { child, input };
        self.ask(mint_key(), command, Asked::SubagentSend);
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
            drop(host.post(mint_key(), command, None));
        }
    }

    /// For a command that stops something. The tab shows it as over, so the user has to
    /// hear if that never reaches the host.
    pub(super) fn stop(&self, command: Command) {
        self.ask(mint_key(), command, Asked::Stop);
    }

    /// For a command the tab shows as done already: its refusal comes back
    /// as what it undoes, see [`super::HostUpdate`].
    fn ask(&self, key: CommandKey, command: Command, asked: Asked) {
        if let Some(host) = self.shared.host() {
            let ack = host.post(key, command, None);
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

    /// Sends the host every setting the tab changed since it last sent or
    /// adopted. Called before anything goes out under them, so a pick
    /// reaches the host ahead of the prompt sent with it.
    pub(crate) fn sync_config(&self, wanted: SessionConfig) {
        let Some(edits) = self
            .shared
            .settings()
            .map(|mut settings| settings.edits(wanted, mint_key))
        else {
            return;
        };
        for (key, change) in edits {
            self.ask_change(key, change);
        }
    }

    /// Tells the host what else the session keeps and it does not know yet, see
    /// [`Said::news`]. Called after [`Self::sync_config`], since in plan mode the
    /// host takes no plan file but the one its mode names.
    pub(crate) fn sync_kept(&self, kept: Kept, draft_gap: Duration) {
        let Some(mut said) = self.shared.said() else {
            return;
        };
        let (asked, commands) = said.news(kept, draft_gap);
        drop(said);
        if let (Some(asked), Some(host)) = (asked, self.shared.host()) {
            host.ask_for(asked);
        }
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

    pub(crate) fn set_title(&self, title: String) {
        self.post(Command::SetTitle { title });
    }

    pub(crate) fn set_cwd(&self, cwd: PathBuf) {
        self.ask(mint_key(), Command::SetCwd { cwd }, Asked::Cwd);
    }

    pub(crate) fn forget_task(&self, call: ToolCallId, part: Option<String>) {
        self.post(Command::TaskForget { call, part });
    }

    /// The host's settings under the tab's changes it has not shown yet.
    pub(crate) fn shown_config(&self) -> Option<SessionConfig> {
        self.shared.settings().map(|settings| settings.shown())
    }

    /// The tab took over `config`, so it need not go back.
    pub(crate) fn adopted_config(&self, config: SessionConfig) {
        if let Some(mut settings) = self.shared.settings() {
            settings.adopted(config);
        }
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

    /// Has the host remove `rule`, which it told in every field like this.
    pub(crate) fn remove_permission_rule(&self, rule: PermissionRule) {
        let rule = Box::new(rule);
        let command = Command::RemovePermissionRule { rule };
        self.ask(mint_key(), command, Asked::Rules);
    }

    /// Cuts the session back to `to` on the host. It answers with
    /// [`super::HostUpdate::Rewound`] or [`super::HostUpdate::RewindSkipped`],
    /// and `waiting` is kept until then, see [`Self::take_resend`].
    pub(crate) fn rewind(&self, to: Cursor, waiting: Vec<(QueueItemId, QueueItem)>) -> CommandKey {
        let key = mint_key();
        {
            let mut entries = self.shared.entries();
            entries.resend = waiting;
            // The cut takes the run that is open and gives the user its prompt back.
            if let Some(open) = &mut entries.open {
                open.sent.clear();
            }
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
    pub(crate) fn take_resend(&self) -> Vec<(QueueItemId, QueueItem)> {
        mem::take(&mut self.shared.entries().resend)
    }

    /// What the tab still keeps track of, by the map that holds it.
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> Vec<&'static str> {
        let entries = self.shared.entries();
        [
            ("items", !entries.items.is_empty()),
            ("handed", !entries.handed.is_empty()),
            ("runs", !entries.runs.is_empty()),
            ("unanswered", !entries.unanswered.is_empty()),
            ("open", entries.open.is_some()),
            ("others", !entries.others.is_empty()),
            ("ended", entries.ended.is_some()),
            ("lost", !entries.lost.is_empty()),
            ("resend", !entries.resend.is_empty()),
        ]
        .into_iter()
        .filter_map(|(name, held)| held.then_some(name))
        .collect()
    }

    /// The item of row `index` of the panel.
    #[cfg(test)]
    pub(super) fn panel_item(&self, index: usize) -> Option<QueueItemId> {
        let entries = self.shared.entries();
        let mut shown = entries.items.iter().filter(|it| it.visible_in_panel());
        shown.nth(index).map(|entry| entry.item.clone())
    }

    /// What the tab posted and has not heard leave the queue, by item.
    #[cfg(test)]
    pub(super) fn items(&self) -> Vec<QueueItemId> {
        let entries = self.shared.entries();
        let items = entries.items.iter();
        items.map(|entry| entry.item.clone()).collect()
    }

    /// The prompts the panel shows.
    pub(crate) fn prompts(&self) -> Vec<Waiting> {
        let entries = self.shared.entries();
        let shown = entries
            .items
            .iter()
            .filter(|entry| entry.visible_in_panel());
        shown.filter_map(Entry::waiting).collect()
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        let prompts = self.prompts().into_iter();
        prompts.map(|(_, text)| text).collect()
    }

    pub(crate) fn panel_len(&self) -> usize {
        self.shared
            .entries()
            .items
            .iter()
            .filter(|entry| entry.visible_in_panel())
            .count()
    }

    pub(crate) fn panel_entries(&self) -> Vec<QueueEntry<'static>> {
        self.shared
            .entries()
            .items
            .iter()
            .filter(|entry| entry.visible_in_panel())
            .map(Entry::as_queue_entry)
            .collect()
    }
}

impl QueueFeed {
    /// The tab's commands reach the host as `id` from here on.
    pub(super) fn subscribed(&self, id: SubscriptionId) {
        self.shared.entries().own.push(id);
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

    /// The host's queue now, in its order. What the open run has is in there too,
    /// until its message is told, and waits no more. An item the host listed before
    /// and no longer lists went to a run. One it never listed is still on its way,
    /// and keeps its place behind.
    pub(super) fn queued(&self, queued: &[QueueItemId]) {
        let mut entries = self.shared.entries();
        let open = entries.open.as_ref();
        let waits = |item: &&QueueItemId| open.is_none_or(|open| !open.items.contains(item));
        let queued: Vec<QueueItemId> = queued.iter().filter(waits).cloned().collect();
        let (kept, handed): (Vec<Entry>, Vec<Entry>) = mem::take(&mut entries.items)
            .into_iter()
            .partition(|entry| !entry.confirmed || queued.contains(&entry.item));
        entries.items = kept;
        entries.handed.extend(handed);
        for item in &queued {
            let is_known = entries.runs.contains_key(item)
                || entries.others.iter().any(|other| other.item == *item);
            if !is_known {
                entries.others.push(Other {
                    item: item.clone(),
                    handed: false,
                });
            }
        }
        for other in &mut entries.others {
            other.handed = !queued.contains(&other.item);
        }
        for entry in &mut entries.items {
            entry.confirmed |= queued.contains(&entry.item);
        }
        entries.items.sort_by_key(|entry| {
            queued
                .iter()
                .position(|item| *item == entry.item)
                .unwrap_or(queued.len())
        });
        entries.listed = queued;
    }

    /// One the session dropped as it ended never ran, so it stays queued for
    /// the session file, the run it was handed to included, which never
    /// started then. Returns the run whose drain this was waiting on.
    pub(super) fn dropped(&self, item: &QueueItemId, reason: &DropReason) -> Option<Drain> {
        let mut entries = self.shared.entries();
        if *reason != DropReason::SessionEnded {
            entries.gone(item);
            entries.forget_resend(item);
            entries.runs.remove(item);
        } else if entries.handed.iter().any(|entry| entry.item == *item) {
            let mut restored = mem::take(&mut entries.handed);
            restored.append(&mut entries.items);
            entries.items = restored;
        }
        entries.drained()
    }

    /// What the tab still waited to run as `item`, unless the user took it back.
    pub(super) fn waiting(&self, item: &QueueItemId) -> Option<String> {
        let entries = self.shared.entries();
        let mut waiting = entries.items.iter().chain(&entries.handed);
        waiting
            .find(|entry| entry.item == *item && !entries.taken_back.contains(item))
            .map(|entry| entry.as_queue_entry().text.into_owned())
    }

    /// The host takes what the tab sent in order. So what it has no message of, ahead of one
    /// that `is_told`, dropped unheard and never goes out again. Hands that back.
    pub(super) fn passed_over(&self, is_told: impl Fn(&QueueItemId) -> bool) -> Vec<QueueItemId> {
        let mut entries = self.shared.entries();
        let waiting = [&entries.lost, &entries.handed, &entries.items];
        let waiting = waiting.into_iter().flatten();
        let mut passed: Vec<_> = waiting.map(|entry| entry.item.clone()).collect();
        passed.truncate(passed.iter().rposition(&is_told).unwrap_or_default());
        passed.retain(|item| !is_told(item));
        for item in &passed {
            entries.gone(item);
        }
        passed
    }

    /// The host lost all but the transcript, which `is_told` knows. What else the tab sent
    /// waits again, in the order it went out: what the open run had, what left the queue
    /// for one, and the rest.
    pub(super) fn restarted(&self, is_told: impl Fn(&QueueItemId) -> bool) {
        let mut entries = self.shared.entries();
        let entries = &mut *entries;
        let taken_back = &entries.taken_back;
        let is_wanted = |entry: &Entry| !taken_back.contains(&entry.item);
        let mut sent = Vec::new();
        if let Some(open) = &mut entries.open {
            sent.append(&mut open.sent);
            sent.retain(is_wanted);
        }
        sent.append(&mut entries.handed);
        sent.append(&mut entries.lost);
        sent.append(&mut entries.items);
        sent.retain(|entry| !is_told(&entry.item));
        (entries.items, entries.handed) = sent.into_iter().partition(is_wanted);
        for entry in &mut entries.items {
            entry.confirmed = false;
        }
        // The end of that run is not theirs.
        if let Some(open) = &mut entries.open {
            let waits = |item: &QueueItemId| entries.items.iter().any(|entry| entry.item == *item);
            open.items.retain(|item| !waits(item));
        }
    }

    /// What went out and the host does not list, oldest first. See [`Entries::list`].
    pub(super) fn unlisted(&self) -> Vec<(CommandKey, Command)> {
        let entries = self.shared.entries();
        let unsent = self.shared.host().map(SessionPort::unsent);
        let unsent = unsent.unwrap_or_default();
        let unlisted = entries.items.iter().filter(|entry| !entry.confirmed);
        unlisted
            .map(|entry| (CommandKey(entry.item.0.clone()), &entry.queued))
            .filter(|(key, _)| !unsent.contains(key))
            .map(|(key, queued)| (key, command_of(queued.clone()).0))
            .collect()
    }

    /// The host has the prompts of the open run in its file, so none goes out again.
    pub(super) fn answered(&self) {
        if let Some(open) = &mut self.shared.entries().open {
            open.sent.clear();
        }
    }

    /// `item` went out once more, so an answer from before says nothing any more.
    pub(super) fn sent_again(&self, item: &QueueItemId) {
        self.shared.entries().unanswered.push(item.clone());
    }

    /// See [`Entries::take_answer`].
    pub(super) fn take_answer(&self, item: &QueueItemId) -> bool {
        self.shared.entries().take_answer(item)
    }

    /// What of the tab's the host had queued, and no run is known to have.
    pub(super) fn unrun(&self) -> Vec<Waiting> {
        let entries = self.shared.entries();
        let listed = entries.items.iter().filter(|entry| entry.confirmed);
        let live = listed
            .chain(&entries.handed)
            .filter(|entry| !entries.taken_back.contains(&entry.item));
        live.map(|entry| (entry.item.clone(), entry.as_queue_entry().text.into_owned()))
            .collect()
    }

    pub(super) fn open_run(&self) -> Option<RunId> {
        let entries = self.shared.entries();
        entries.open.as_ref().map(|open| open.run.clone())
    }

    /// Whether the panel has `item`, and the tab never saw the host list it.
    pub(super) fn is_unheard(&self, item: &QueueItemId) -> bool {
        let entries = self.shared.entries();
        let mut items = entries.items.iter();
        items.any(|entry| entry.item == *item && !entry.confirmed)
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

    /// The host took `item`, which it lists before it answers. One the tab
    /// never saw listed, though it read everything up to the answer, came and
    /// went while the tab was behind. `true` for such a one, which goes.
    pub(super) fn took_unheard(&self, item: &QueueItemId) -> bool {
        let mut entries = self.shared.entries();
        if !entries.take_answer(item) {
            return false;
        }
        let is_unheard = |entry: &mut Entry| !entry.confirmed && entry.item == *item;
        let gone: Vec<Entry> = entries.items.extract_if(.., is_unheard).collect();
        let is_gone = !gone.is_empty();
        entries.lost.extend(gone);
        // The user may have removed its row before the answer came.
        if entries.runs.contains_key(item) && !entries.holds(item) {
            entries.unnamed.push(item.clone());
        }
        is_gone
    }

    /// After a rebuilt catch-up: lets go of what left the queue for a run the
    /// catch-up does not name, since it dropped unheard. The tab's id of its run
    /// stays, for the one case where the host was just about to start it.
    pub(super) fn drop_unnamed(&self) -> Vec<QueueItemId> {
        let mut entries = self.shared.entries();
        let own = mem::take(&mut entries.handed);
        let others = entries.others.extract_if(.., |other| other.handed);
        let others: Vec<QueueItemId> = others.map(|other| other.item).collect();
        let gone = own
            .iter()
            .map(|entry| entry.item.clone())
            .chain(others)
            .collect();
        entries.lost.extend(own);
        // What the user removed and Esc covered may have dropped unheard too.
        let sent = entries.runs.keys();
        let is_gone =
            |item: &&QueueItemId| !entries.holds(item) && !entries.unanswered.contains(item);
        let unnamed = sent.filter(is_gone);
        entries.unnamed = unnamed.cloned().collect();
        gone
    }

    /// The run whose drain waited on what is gone now.
    pub(super) fn drained(&self) -> Option<Drain> {
        self.shared.entries().drained()
    }

    /// The open run took it at a turn boundary.
    pub(super) fn steered(&self, item: QueueItemId) {
        let mut entries = self.shared.entries();
        let sent = entries.gone(&item);
        if let Some(open) = &mut entries.open {
            open.sent.extend(sent);
            open.items.push(item);
        }
    }

    /// Returns the tab's id of the run, `None` for one the host started on
    /// its own.
    pub(super) fn run_started(&self, run: RunId, cause: RunCause) -> Option<u64> {
        let items = cause.items().to_vec();
        let mut entries = self.shared.entries();
        let taken = items.iter().filter_map(|item| entries.gone(item));
        let mut sent: Vec<Entry> = taken.collect();
        // A rebuilt catch-up tells of the run in flight again.
        if let Some(open) = entries.open.take_if(|open| open.run == run) {
            sent.extend(open.sent);
        } else {
            entries.lost.clear();
            for item in mem::take(&mut entries.unnamed) {
                if !items.contains(&item) {
                    entries.runs.remove(&item);
                }
            }
        }
        let run_id = entries.run_of(&items);
        // Its bubble is in the chat from here on.
        sent.iter_mut().for_each(|entry| entry.set_displayed(true));
        entries.open = Some(OpenRun { run, items, sent });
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
        for item in &open.items {
            entries.runs.remove(item);
        }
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

/// The queue shows what the user typed. The agent runs what the tab built.
fn command_of(queued: QueueItem) -> (Command, LocalWork) {
    match queued {
        QueueItem::Message(QueuedInput {
            text,
            input,
            run_id,
            displayed,
        }) => (
            Command::Prompt {
                input: PromptInput {
                    text,
                    images: input.images.iter().map(Image::from).collect(),
                },
            },
            LocalWork {
                run: run_id,
                input: LocalInput::Prompt {
                    input,
                    shown: displayed,
                },
            },
        ),
        QueueItem::Compact(compaction) => (
            Command::Compact {
                instructions: compaction.instructions().map(str::to_owned),
            },
            LocalWork {
                run: compaction.run_id,
                input: LocalInput::Compaction {
                    trigger: compaction.trigger,
                    workflow: compaction.workflow,
                },
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::slice;
    use std::sync::{OnceLock, Weak};

    use maki_agent::{InputId, InputSource};
    use maki_protocol::{CursorSide, MessageId, Mode, ResumePoint, Subscription};
    use maki_server::persist::Asked as Wished;
    use maki_storage::sessions::{SessionMeta, StoredThinking};
    use test_case::test_case;

    use super::*;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const THIRD: &str = "third";
    const STALE_ANSWER: &str = "an answer of the host before was taken for the new one's";
    const HALF_SENT: &str = "the queue shows a prompt before it is posted";
    const NOT_SENT: &str = "a prompt that never went out passes for one that did";
    const GUIDANCE: &str = "keep the failing test names";
    const RUN_ID: u64 = 4;
    const SESSION: &str = "session-stopping";
    const LATE_ESC_CUT: &str = "an Esc cut a run newer than its line";
    const NOT_KEPT_ONCE: &str = "a message that never ran is kept queued exactly once";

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

    fn message(text: &str, run_id: u64, displayed: bool) -> QueueItem {
        QueueItem::Message(QueuedInput {
            text: text.into(),
            input: input(text),
            run_id,
            displayed,
        })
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
    #[test_case(QueueItem::Compact(Compaction { run_id: 0, trigger: CompactTrigger::Manual(None), workflow: false }), true ; "compact_visible")]
    fn panel_visibility(item: QueueItem, visible: bool) {
        let (tx, _feed) = detached();
        tx.push(item);
        let expected = usize::from(visible);
        assert_eq!(tx.panel_len(), expected);
        assert_eq!(tx.panel_entries().len(), expected);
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
        feed.took_unheard(item);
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
        tab.remove(0);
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

    fn removed_by_the_user(tab: &TabQueue, _feed: &QueueFeed, _item: &QueueItemId) {
        tab.remove(0);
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
        tx.push(QueueItem::Compact(Compaction {
            run_id: 0,
            trigger: CompactTrigger::Manual(Some(GUIDANCE.into())),
            workflow: false,
        }));
        assert_eq!(
            tx.panel_entries()[0].text,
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
    /// and until the host's queue no longer does.
    #[test]
    fn an_item_shows_until_the_host_moves_it_on() {
        let (tx, feed) = detached();
        tx.push(message(FIRST, 0, false));
        tx.push(message(SECOND, 0, false));
        let posted = tx.items();

        feed.queued(&posted[..1]);
        assert_eq!(tx.text_messages(), [FIRST, SECOND]);

        feed.queued(&[]);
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
        tab.remove(0);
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
        feed.queued(&[]);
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
        feed.queued(&[]);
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
        feed.queued(&[]);
        feed.run_started(run(), RunCause::Prompt { items: running });
        tx.push(message(SECOND, RUN_ID, false));
        let queued = tx.items();

        let commands = tx.shared.entries().cancel_through(RUN_ID);

        let item = queued[0].clone();
        assert_eq!(commands, [Command::QueueRemove { item }], "{LATE_ESC_CUT}");
    }

    /// Another client's prompt that left the queue has no run to name yet, so
    /// Esc stops it by its item. One still queued is that client's to run.
    #[test_case(false ; "still_queued")]
    #[test_case(true ; "handed_over")]
    fn esc_stops_what_another_client_has_about_to_run(handed: bool) {
        let (tx, feed) = detached();
        let item = QueueItemId(mint_key().0);
        feed.queued(slice::from_ref(&item));
        if handed {
            feed.queued(&[]);
        }

        let commands = tx.shared.entries().cancel_through(RUN_ID);

        let stopped = handed.then_some(Command::Cancel {
            target: CancelTarget::Item { item },
        });
        assert_eq!(commands, Vec::from_iter(stopped));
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
            feed.queued(&[]);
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

    /// The host restarts with one prompt in a run and one behind it, and the tab types a
    /// third. The answer of before must not pass for the one of the new host.
    #[test_case(false, &[FIRST, SECOND, THIRD] ; "nothing_reached_the_file")]
    #[test_case(true, &[SECOND, THIRD] ; "the_file_has_the_first")]
    fn what_a_restart_lost_goes_out_again_in_order(is_stored: bool, again: &[&str]) {
        let (tab, feed) = detached();
        let first = tab.push(message(FIRST, RUN_ID, true)).unwrap();
        let second = tab.push(message(SECOND, RUN_ID + 1, false)).unwrap();
        feed.queued(&[first.clone(), second.clone()]);
        assert!(!feed.took_unheard(&first));
        feed.queued(slice::from_ref(&second));
        feed.run_started(
            run(),
            RunCause::Prompt {
                items: vec![first.clone()],
            },
        );
        tab.push(message(THIRD, RUN_ID + 2, false));

        feed.restarted(|item| is_stored && *item == first);
        feed.queued(&[]);
        let unlisted = feed.unlisted().into_iter();
        let texts = unlisted.map(|(_, command)| match command {
            Command::Prompt { input } => input.text,
            other => panic!("{other:?}"),
        });
        assert_eq!(texts.collect::<Vec<_>>(), again);

        feed.sent_again(&second);
        assert!(!feed.took_unheard(&second), "{STALE_ANSWER}");
        assert!(tab.text_messages().contains(&SECOND.to_owned()));
        assert!(feed.took_unheard(&second));
    }

    /// A host out of reach, where all that is posted waits.
    #[derive(Default)]
    struct Away {
        tab: OnceLock<Weak<Shared>>,
        posted: Mutex<HashSet<CommandKey>>,
    }

    impl SessionPort for Away {
        fn post(
            &self,
            key: CommandKey,
            _: Command,
            _: Option<LocalWork>,
        ) -> BoxFuture<'static, Acked> {
            let tab = self.tab.get().and_then(Weak::upgrade).unwrap();
            assert!(tab.entries.try_lock().is_err(), "{HALF_SENT}");
            self.posted.lock().unwrap().insert(key);
            Box::pin(pending())
        }

        fn unsent(&self) -> HashSet<CommandKey> {
            self.posted.lock().unwrap().clone()
        }

        fn leave(&self) -> Option<InputId> {
            None
        }

        fn resubscribe(&self, _: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
            Box::pin(pending())
        }
    }

    /// The task of the tab asks what went out to the last host while the user types.
    #[test_case(|tab, queued| tab.push(queued) ; "alone")]
    #[test_case(|tab, queued| tab.push_all(vec![queued]).remove(0) ; "with_others")]
    fn a_prompt_that_waits_never_passes_for_one_that_went_out(
        push: fn(&TabQueue, QueueItem) -> Option<QueueItemId>,
    ) {
        let away = Arc::new(Away::default());
        let wished = Wished {
            thinking: StoredThinking::Off,
            thinking_explicit: false,
            fast: false,
        };
        let (tab, feed, _posted) = queue(Some(Start {
            host: Arc::clone(&away) as _,
            config: SessionConfig {
                model: SESSION.into(),
                mode: Mode::Build,
                thinking: None,
                fast: false,
                yolo: false,
                workflow: false,
                context_window: None,
            },
            said: Said::starting(&SessionMeta::default(), wished),
        }));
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
        feed.queued(&[]);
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
        feed.queued(&[]);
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
