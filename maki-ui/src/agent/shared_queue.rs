//! The tab's queue as the tab shows it. The queue itself is the host's: the
//! tab posts each change to the host as it is made, so the host applies
//! them in the order made, and shows an item from the moment it is typed
//! until the host's events say it ran, joined a run or dropped.

use std::borrow::Cow;
use std::collections::HashMap;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::permissions::PermissionAnswer as AgentAnswer;
use maki_agent::{AgentInput, CompactRequest, CompactTrigger, ImageSource};
use maki_protocol::{
    ApiError, AskAnswer, AskId, BtwId, CancelTarget, Command, CommandAck, CommandKey, ConfigChange,
    Cursor, DropReason, Image, PermissionAnswer, PromptInput, QueueItemId, RunCause, RunId,
    RunRecord, SessionConfig, SessionId, ToolCallId,
};
use maki_providers::provider::BoxFuture;
use maki_server::persist::SteeredQueue;
use maki_server::{LocalInput, LocalSession, LocalWork};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::settings::Settings;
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
    pub(crate) ack: BoxFuture<'static, Result<CommandAck, ApiError>>,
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
    /// A rewind, which the tab applies only once the host cut.
    Rewind,
    /// A message typed in a subagent's tab, which then never reaches it.
    SubagentSend,
    /// The tab's answer to a host ask, which then did not count.
    Answer(AskId),
}

/// What the panel shows of an item.
enum Shown {
    /// `displayed` ones already sit in the chat, so hiding them here stops
    /// the panel from reserving a row the run is about to free, which used
    /// to make the bubble hop up by one frame.
    Message {
        text: String,
        displayed: bool,
    },
    Compact(Cow<'static, str>),
}

struct Entry {
    item: QueueItemId,
    run_id: u64,
    shown: Shown,
    /// The host listed it, so it leaving the host's queue means it left.
    confirmed: bool,
}

impl Entry {
    fn of(item: QueueItemId, queued: &QueueItem) -> Self {
        let shown = match queued {
            QueueItem::Message(message) => Shown::Message {
                text: message.text.clone(),
                displayed: message.displayed,
            },
            QueueItem::Compact(compaction) => Shown::Compact(compaction.label()),
        };
        Self {
            item,
            run_id: queued.run_id(),
            shown,
            confirmed: false,
        }
    }

    fn visible_in_panel(&self) -> bool {
        !matches!(
            self.shown,
            Shown::Message {
                displayed: true,
                ..
            }
        )
    }

    fn as_queue_entry(&self) -> QueueEntry<'static> {
        match &self.shown {
            Shown::Message { text, .. } => QueueEntry {
                text: Cow::Owned(text.clone()),
                color: theme::current().foreground,
            },
            Shown::Compact(label) => QueueEntry {
                text: label.clone(),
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
    /// The host is stopping the session, which takes nothing more.
    withdrawn: bool,
    /// The tab's run id of every item it posted that has not ended.
    runs: HashMap<QueueItemId, u64>,
    open: Option<OpenRun>,
    /// A running subagent's child session, by the call that opened it.
    subagents: HashMap<String, SessionId>,
    /// What other clients queued and no run holds yet.
    others: Vec<Other>,
    /// The last run that ended, until the tab hears the queue drained or the
    /// next run starts.
    ended: Option<Drain>,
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
    /// What the panel shows as messages is what the session keeps as queued.
    fn texts(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|entry| entry.visible_in_panel())
            .filter_map(|entry| match &entry.shown {
                Shown::Message { text, .. } => Some(text.clone()),
                Shown::Compact(_) => None,
            })
            .collect()
    }

    fn left(&mut self, item: &QueueItemId) {
        self.items.retain(|entry| entry.item != *item);
        self.handed.retain(|entry| entry.item != *item);
        self.others.retain(|other| other.item != *item);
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
    /// as the run about to take it has no name yet.
    fn cancel_through(&mut self, run_id: u64) -> Vec<Command> {
        self.first_live = self.first_live.max(run_id.saturating_add(1));
        let first_live = self.first_live;
        self.items.retain(|entry| entry.run_id >= first_live);
        let covers =
            |items: &[QueueItemId]| self.run_of(items).is_none_or(|newest| newest < first_live);
        let handed: Vec<QueueItemId> = self.handed.iter().map(|entry| entry.item.clone()).collect();
        let handed_newer = !covers(&handed);
        let open_newer = self.open.as_ref().is_some_and(|open| !covers(&open.items));
        let newer = open_newer || handed_newer;
        let mut commands: Vec<Command> = self
            .open
            .iter()
            .filter(|_| !open_newer)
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
        let others = self.others.iter().filter(|other| other.handed && !newer);
        commands.extend(others.map(|other| Command::Cancel {
            target: CancelTarget::Item {
                item: other.item.clone(),
            },
        }));
        commands
    }
}

struct Shared {
    entries: Mutex<Entries>,
    /// `None` for a tab no host serves, which shows what it queues and
    /// sends it nowhere.
    host: Option<Arc<LocalSession>>,
    /// The session's settings as the tab shows them, `None` with no host.
    settings: Option<Mutex<Settings>>,
}

impl Shared {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settings(&self) -> Option<MutexGuard<'_, Settings>> {
        let settings = self.settings.as_ref()?;
        Some(settings.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// What the host keeps queued when it stops the session: the tab's view,
/// and nothing typed after. The host hands nothing more to the session
/// first, so nothing the view keeps queued runs after all.
impl SteeredQueue for Shared {
    fn withdraw(&self) -> Vec<String> {
        if let Some(host) = &self.host {
            host.withdraw();
        }
        let mut entries = self.entries();
        entries.withdrawn = true;
        entries.texts()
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

/// `host` comes with the settings the tab starts its session on.
pub(crate) fn queue(
    host: Option<(Arc<LocalSession>, SessionConfig)>,
) -> (TabQueue, QueueFeed, UnboundedReceiver<Posted>) {
    let (posted, posted_rx) = unbounded_channel();
    let (host, settings) = host
        .map(|(host, config)| (host, Mutex::new(Settings::new(config))))
        .unzip();
    let shared = Arc::new(Shared {
        entries: Mutex::default(),
        host,
        settings,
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
        let item = QueueItemId(key.0.clone());
        {
            let mut entries = self.shared.entries();
            if entries.withdrawn || queued.run_id() < entries.first_live {
                return None;
            }
            entries.items.push(Entry::of(item.clone(), &queued));
            entries.runs.insert(item.clone(), queued.run_id());
        }
        if let Some(host) = &self.shared.host {
            let (command, local) = command_of(queued);
            let ack = Box::pin(host.post(key, command, Some(local)));
            let _ = self.posted.send(Posted {
                asked: Asked::Item(item.clone()),
                ack,
            });
        }
        Some(item)
    }

    pub(crate) fn remove(&self, index: usize) -> Option<QueueItemId> {
        let item = {
            let mut entries = self.shared.entries();
            (index < entries.items.len()).then(|| entries.items.remove(index).item)
        }?;
        self.post(Command::QueueRemove { item: item.clone() });
        Some(item)
    }

    /// Whether the tab posted `item`, and no end of it was heard.
    pub(crate) fn sent(&self, item: &QueueItemId) -> bool {
        self.shared.entries().runs.contains_key(item)
    }

    pub(crate) fn len(&self) -> usize {
        self.shared.entries().items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Hands back what it took out, all that was sent under run `through` or
    /// before it. What the host handed to a run stays.
    pub(crate) fn clear_through(&self, through: u64) -> Vec<QueueItemId> {
        self.take_out(|entry| entry.run_id <= through)
    }

    /// Hands back what it took out, all that the panel shows.
    pub(crate) fn clear_panel(&self) -> Vec<QueueItemId> {
        self.take_out(Entry::visible_in_panel)
    }

    fn take_out(&self, is_out: impl Fn(&Entry) -> bool) -> Vec<QueueItemId> {
        let removed: Vec<QueueItemId> = self
            .shared
            .entries()
            .items
            .extract_if(.., |entry| is_out(entry))
            .map(|entry| entry.item)
            .collect();
        for item in &removed {
            self.post(Command::QueueRemove { item: item.clone() });
        }
        removed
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
            self.post(command);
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
        self.post(Command::Cancel { target });
    }

    /// The running subagent the call {call} opened, as the host announced
    /// it. `None` for one of a session the host does not run.
    pub(crate) fn subagent(&self, call: &str) -> Option<SessionId> {
        self.shared.entries().subagents.get(call).cloned()
    }

    /// A message typed in a subagent's tab, for its inbox.
    pub(crate) fn send_to_subagent(&self, child: SessionId, input: PromptInput) {
        let command = Command::SubagentSend { child, input };
        self.ask(mint_key(), command, Asked::SubagentSend);
    }

    /// The user's answer to the host's permission ask {ask}. A refusal
    /// means another answer won, see [`super::HostUpdate::AnswerLost`].
    pub(crate) fn answer(&self, ask: AskId, answer: AgentAnswer) {
        let answer = AskAnswer::Permission {
            answer: permission(answer),
        };
        let command = Command::Answer {
            ask: ask.clone(),
            answer,
        };
        self.ask(mint_key(), command, Asked::Answer(ask));
    }

    /// For a command whose refusal changes nothing the tab shows: one that
    /// names what already left, or a session that ended.
    fn post(&self, command: Command) {
        if let Some(host) = &self.shared.host {
            drop(host.post(mint_key(), command, None));
        }
    }

    /// For a command the tab shows as done already: its refusal comes back
    /// as what it undoes, see [`super::HostUpdate`].
    fn ask(&self, key: CommandKey, command: Command, asked: Asked) {
        if let Some(host) = &self.shared.host {
            let ack = Box::pin(host.post(key, command, None));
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

    /// Cuts the session back to `to` on the host. It answers with
    /// [`super::HostUpdate::Rewound`] or [`super::HostUpdate::RewindSkipped`].
    pub(crate) fn rewind(&self, to: Cursor) {
        self.ask(mint_key(), Command::Rewind { to }, Asked::Rewind);
    }

    /// What the panel lists, by item.
    #[cfg(test)]
    pub(super) fn items(&self) -> Vec<QueueItemId> {
        let entries = self.shared.entries();
        let items = entries.items.iter();
        items.map(|entry| entry.item.clone()).collect()
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        self.shared.entries().texts()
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
    /// What the host withdraws as it stops the session.
    pub(super) fn steering(&self) -> Arc<dyn SteeredQueue> {
        Arc::clone(&self.shared) as Arc<dyn SteeredQueue>
    }

    /// The session's settings as the host announced them.
    pub(super) fn announced(&self, config: SessionConfig) {
        if let Some(mut settings) = self.shared.settings() {
            settings.announced(config);
        }
    }

    /// The host answered the setting change `key`. `true` when it was still
    /// pending, so what the tab shows may change.
    pub(super) fn settled(&self, key: &CommandKey) -> bool {
        self.shared
            .settings()
            .is_some_and(|mut settings| settings.settled(key))
    }

    /// The host's queue now, in its order. An item it listed before and no
    /// longer lists went to a run. One it never listed is still on its way,
    /// and keeps its place behind.
    pub(super) fn queued(&self, queued: &[QueueItemId]) {
        let mut entries = self.shared.entries();
        let (kept, handed): (Vec<Entry>, Vec<Entry>) = mem::take(&mut entries.items)
            .into_iter()
            .partition(|entry| !entry.confirmed || queued.contains(&entry.item));
        entries.items = kept;
        entries.handed.extend(handed);
        for item in queued {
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
    }

    /// One the session dropped as it ended never ran, so it stays queued for
    /// the session file, the run it was handed to included, which never
    /// started then. Returns the run whose drain this was waiting on.
    pub(super) fn dropped(&self, item: &QueueItemId, reason: &DropReason) -> Option<Drain> {
        let mut entries = self.shared.entries();
        if *reason != DropReason::SessionEnded {
            entries.left(item);
        } else if entries.handed.iter().any(|entry| entry.item == *item) {
            let mut restored = mem::take(&mut entries.handed);
            restored.append(&mut entries.items);
            entries.items = restored;
        }
        entries.runs.remove(item);
        entries.drained()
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
        let known = entries.items.len();
        entries
            .items
            .retain(|entry| entry.confirmed || entry.item != *item);
        entries.items.len() < known
    }

    /// After a rebuilt catch-up: lets go of what left the queue for a run the
    /// catch-up does not name, since it dropped unheard. The tab's id of its run
    /// stays, for the one case where the host was just about to start it.
    pub(super) fn drop_unnamed(&self) -> Vec<QueueItemId> {
        let mut entries = self.shared.entries();
        let own = mem::take(&mut entries.handed);
        let others = entries.others.extract_if(.., |other| other.handed);
        let others: Vec<QueueItemId> = others.map(|other| other.item).collect();
        own.into_iter()
            .map(|entry| entry.item)
            .chain(others)
            .collect()
    }

    /// The run whose drain waited on what is gone now.
    pub(super) fn drained(&self) -> Option<Drain> {
        self.shared.entries().drained()
    }

    /// The open run took it at a turn boundary.
    pub(super) fn steered(&self, item: QueueItemId) {
        let mut entries = self.shared.entries();
        entries.left(&item);
        if let Some(open) = &mut entries.open {
            open.items.push(item);
        }
    }

    /// Returns the tab's id of the run, `None` for one the host started on
    /// its own.
    pub(super) fn run_started(&self, run: RunId, cause: RunCause) -> Option<u64> {
        let items = cause.items().to_vec();
        let mut entries = self.shared.entries();
        for item in &items {
            entries.left(item);
        }
        let run_id = entries.run_of(&items);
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
pub(super) fn mint_key() -> CommandKey {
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
    use std::slice;

    use maki_agent::InputSource;
    use test_case::test_case;

    use super::*;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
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

        let withdrawn = feed.steering().withdraw();
        feed.dropped(&posted[0], &reason);
        tx.push(message(SECOND, 0, false));

        assert_eq!(withdrawn, [FIRST]);
        assert_eq!(tx.text_messages(), kept);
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

        feed.steering().withdraw();
        if handed {
            feed.dropped(&posted[0], &DropReason::SessionEnded);
        } else {
            let ended = ApiError::Ended {
                session: SessionId(SESSION.into()),
            };
            feed.refused(&posted[0], &ended);
        }

        assert_eq!(feed.steering().withdraw(), [FIRST], "{NOT_KEPT_ONCE}");
    }
}
