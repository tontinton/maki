//! The tab's queue as the tab shows it. The queue itself is the host's: the
//! tab posts each change to the host as it is made, so the host applies
//! them in the order made. The tab keeps one list of what it sent, see [`Entries`]. The panel
//! shows what of it waits, among what the host lists for other clients.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::PathBuf;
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

/// How far the screen is with an entry. The tab's host hears of each step ahead of it.
#[derive(PartialEq)]
enum Heard {
    Nothing,
    Start,
    End,
}

/// A prompt or a compaction that the tab sent.
struct Entry {
    item: QueueItemId,
    /// As the tab sent it. The panel reserves no row for one that is drawn, or its bubble
    /// would hop up by one as the run frees the row.
    queued: QueuedInput,
    /// Its queue, a run or its answer said that the host has it. Until then it may still be on
    /// its way, and once neither its queue nor a run names it, it is over.
    is_taken: bool,
    /// Its run ended or it dropped. The screen may have yet to hear even of the start.
    is_over: bool,
    heard: Heard,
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

/// All that the tab sent, in order, each from the moment it is typed until the screen heard how
/// it ended. The host says which of it waits, runs or is over, and the panel shows what waits
/// without a bubble in the chat. Esc puts all of it into `stopped`, and a rewind what was on
/// screen as the user asked for that. A run whose prompts of this tab are all in there draws
/// nothing, but one that took a prompt of `taken_back` shows it, as the user was too late with
/// his Ctrl+Q. A name leaves both sets once nothing here or on the host goes by it any more.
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
    /// A run ended, and the tab has yet to hear that nothing is left.
    ended: bool,
    /// The prompts that never got to the host, as the way there is gone.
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
            is_over: false,
            heard: Heard::Nothing,
        });
        Some(item)
    }

    fn entry(&mut self, item: &QueueItemId) -> Option<&mut Entry> {
        self.sent.iter_mut().find(|entry| entry.item == *item)
    }

    fn has_sent(&self, item: &QueueItemId) -> bool {
        self.sent.iter().any(|entry| entry.item == *item)
    }

    fn runs(&self, item: &QueueItemId) -> bool {
        let open = self.open.as_ref();
        open.is_some_and(|open| open.items.contains(item))
    }

    fn is_unwanted(&self, item: &QueueItemId) -> bool {
        self.stopped.contains(item) || self.taken_back.contains(item)
    }

    /// What the host is not done with.
    fn live(&self) -> impl Iterator<Item = &Entry> {
        self.sent.iter().filter(|entry| !entry.is_over)
    }

    /// What no run has yet, but for what the user wants no more.
    fn waiting(&self) -> impl Iterator<Item = &Entry> {
        let free = self.live().filter(move |entry| !self.runs(&entry.item));
        free.filter(move |entry| !self.is_unwanted(&entry.item))
    }

    /// The same as far as the screen is.
    fn awaited(&self) -> impl Iterator<Item = &Entry> {
        let sent = self.sent.iter();
        let unheard = sent.filter(|entry| entry.heard == Heard::Nothing);
        unheard.filter(move |entry| !self.is_unwanted(&entry.item))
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
        let running = open_items(told);
        let is_own = |queued: &HostItem| {
            queued.by.as_ref().is_some_and(|by| self.own.contains(by)) || self.has_sent(&queued.id)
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

    /// The host has `items`.
    fn host_has(&mut self, items: &[QueueItemId]) {
        for entry in &mut self.sent {
            entry.is_taken |= items.contains(&entry.item);
        }
    }

    /// The host is done with `items`.
    fn end(&mut self, items: &[QueueItemId]) {
        for entry in &mut self.sent {
            entry.is_over |= items.contains(&entry.item);
        }
    }

    /// The open run has `items`.
    fn joined(&mut self, items: &[QueueItemId]) {
        self.host_has(items);
        self.listed.retain(|item| !items.contains(item));
    }

    /// It dropped, so it goes out no more.
    fn forget_resend(&mut self, item: &QueueItemId) {
        self.resend.retain(|(waited, _)| waited != item);
    }

    /// Whether the tab hears now that the queue drained: no run is left, and it is told once
    /// per run that ended. What the tab posted and the host has not listed yet still counts,
    /// so that run's end is the one that drains.
    fn drained(&mut self) -> bool {
        let is_wanted = |item: &QueueItemId| !self.is_unwanted(item);
        let is_left =
            self.listed.iter().any(is_wanted) || self.live().any(|entry| is_wanted(&entry.item));
        self.open.is_none() && !is_left && mem::take(&mut self.ended)
    }

    /// See [`TabQueue::cancel`]. Returns what the host has to hear.
    ///
    /// The newest goes first and the run last. The host takes them one by one, and the run can
    /// end between two of them. It then starts all that still waits as one run.
    fn cancel(&mut self, shown: Option<&RunId>, of_plugins: Vec<QueueItemId>) -> Vec<Command> {
        self.resend.clear();
        let mut covered: Vec<_> = self.live().map(|entry| entry.item.clone()).collect();
        covered.extend(of_plugins);
        // The screen may have yet to draw the run of one that is over.
        let sent = self.sent.iter().map(|entry| entry.item.clone());
        self.stopped.extend(sent.chain(covered.iter().cloned()));

        let open = self.open.as_ref();
        let cut = open.filter(|open| {
            shown == Some(&open.run) || open.items.iter().any(|item| self.has_sent(item))
        });
        let cut = cut.map(|open| CancelTarget::Run {
            run: open.run.clone(),
        });
        let queued = covered.into_iter().rev().filter(|item| !self.runs(item));
        let queued = queued.map(|item| CancelTarget::Item { item });
        let targets = queued.chain(cut);
        targets.map(|target| Command::Cancel { target }).collect()
    }
}

/// What the open run of the fold took.
fn open_items(told: &SessionView) -> &[QueueItemId] {
    let open = told.root.runs.last();
    let open = open.filter(|record| record.ended.is_none());
    open.map_or(&[][..], |record| record.cause.items())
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
    /// returned. `None` when the session is stopping, and then it goes nowhere.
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

    /// Whether `item` is the tab's own, and the screen has yet to hear how it ended.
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

    /// The prompts of the tab on screen, whose end it has yet to hear.
    pub(crate) fn drawn(&self) -> Vec<(QueueItemId, QueuedMessage)> {
        let entries = self.shared.entries();
        let sent = entries.sent.iter();
        let drawn = sent.filter(|entry| entry.queued.drawn && entry.heard != Heard::End);
        let drawn = drawn.filter_map(|entry| {
            let message = entry.queued.message()?;
            Some((entry.item.clone(), message.clone()))
        });
        drawn.collect()
    }

    /// A run started with `running`, so the panel gets back what the tab drew and that run does
    /// not have, or has behind a prompt that is not drawn. `others` are those of other clients
    /// that are. Returns the bubbles that have to go.
    pub(crate) fn hold_back(
        &self,
        running: &[QueueItemId],
        others: &HashSet<QueueItemId>,
    ) -> Vec<QueuedMessage> {
        let mut entries = self.shared.entries();
        let is_drawn = |item: &&QueueItemId| {
            let mut sent = entries.sent.iter();
            others.contains(*item) || sent.any(|entry| entry.item == **item && entry.queued.drawn)
        };
        let ahead: Vec<&QueueItemId> = running.iter().take_while(is_drawn).collect();
        let held = entries.awaited().filter(|entry| entry.queued.drawn);
        let held = held.filter(|entry| !ahead.contains(&&entry.item));
        let held: Vec<QueueItemId> = held.map(|entry| entry.item.clone()).collect();
        let sent = entries.sent.iter_mut();
        let held = sent.filter(|entry| held.contains(&entry.item));
        let bubbles = held.filter_map(|entry| {
            entry.queued.drawn = false;
            entry.queued.message().cloned()
        });
        bubbles.collect()
    }

    /// The screen heard that a run took `items`.
    pub(crate) fn started(&self, items: &[QueueItemId]) {
        let mut entries = self.shared.entries();
        let sent = entries.sent.iter_mut();
        for entry in sent.filter(|entry| items.contains(&entry.item)) {
            if entry.heard == Heard::Nothing {
                entry.heard = Heard::Start;
            }
        }
    }

    /// The screen heard how `items` ended, its fold being `told` by now. What the host is done
    /// with too goes. One that the session dropped as it ended never ran and stays, for the
    /// session file.
    pub(crate) fn settled(&self, items: &[QueueItemId], told: &SessionView) {
        let mut entries = self.shared.entries();
        let Entries {
            sent,
            stopped,
            taken_back,
            ..
        } = &mut *entries;
        sent.retain_mut(|entry| {
            if items.contains(&entry.item) {
                entry.heard = Heard::End;
            }
            !(entry.is_over && entry.heard == Heard::End)
        });
        let running = open_items(told);
        for names in [stopped, taken_back] {
            names.retain(|item| {
                sent.iter().any(|entry| entry.item == *item)
                    || told.queue.iter().any(|queued| queued.id == *item)
                    || running.contains(item)
            });
        }
    }

    /// The screen took a fold, in which the open run has `running` and `is_over` picks what
    /// ended. The rest waits until the tab's host says that it is gone.
    pub(crate) fn resync(&self, running: &[QueueItemId], is_over: impl Fn(&QueueItemId) -> bool) {
        let mut entries = self.shared.entries();
        let sent = entries.sent.iter_mut();
        for entry in sent.filter(|entry| entry.heard != Heard::End) {
            entry.heard = match &entry.item {
                item if running.contains(item) => Heard::Start,
                item if is_over(item) => Heard::End,
                _ => Heard::Nothing,
            };
        }
    }

    /// Whether the screen has yet to hear of a run that the user waits for.
    pub(crate) fn awaits_run(&self) -> bool {
        self.shared.entries().awaited().next().is_some()
    }

    /// Whether the user stopped all that a run of `items` has of this tab. Asked as its start
    /// is drawn, since he may have hit Esc after the tab's host heard of that.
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
            entry.heard = Heard::End;
            stopped.insert(entry.item.clone());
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

    /// The agent died. Hands back the prompts of the panel, for as long as the user may
    /// still want them, and empties it. No run comes for the rest.
    pub(crate) fn recover(&self) -> Vec<Waiting> {
        let mut entries = self.shared.entries();
        let shown: Vec<_> = entries.panel().map(|entry| entry.item.clone()).collect();
        let shown = entries
            .sent
            .extract_if(.., |entry| shown.contains(&entry.item));
        let shown = shown.filter_map(|entry| entry.as_waiting()).collect();
        let unheard = entries.sent.iter_mut();
        for entry in unheard.filter(|entry| entry.heard == Heard::Nothing) {
            entry.heard = Heard::Start;
        }
        shown
    }

    /// The host ended. Hands over the prompts that no run is known to have, oldest first, but
    /// for what the user took back. If the session `is_blank` the model read none yet, and no
    /// file has the one whose run began.
    pub(crate) fn take_unrun(&self, is_blank: bool) -> Vec<(QueueItemId, QueuedMessage)> {
        let mut entries = self.shared.entries();
        if is_blank {
            entries.open = None;
        }
        let unrun: Vec<_> = entries.waiting().map(|entry| entry.item.clone()).collect();
        let unrun = entries
            .sent
            .extract_if(.., |entry| unrun.contains(&entry.item));
        let prompts = unrun.filter_map(|Entry { item, queued, .. }| match queued.work {
            Work::Prompt(message) => Some((item, message)),
            Work::Compact(_) => None,
        });
        prompts.collect()
    }

    /// Whether [`Self::take_undelivered`] has `item`.
    pub(crate) fn is_undelivered(&self, item: &QueueItemId) -> bool {
        let entries = self.shared.entries();
        entries.undelivered.iter().any(|(lost, _)| lost == item)
    }

    /// The way to the host is gone. Hands over the prompts that never got there, oldest first.
    pub(crate) fn take_undelivered(&self) -> Vec<(QueueItemId, QueuedMessage)> {
        mem::take(&mut self.shared.entries().undelivered)
    }

    /// Esc: all that the tab sent never runs or stops, and so does what plugins have waiting.
    /// The open run goes if it has a prompt of the tab, or if it is the one on screen, `shown`.
    /// The tab's host hears of a run ahead of the screen, and nothing of another client stops
    /// that the user has not seen run.
    pub(crate) fn cancel(&self, shown: Option<&RunId>, of_plugins: Vec<QueueItemId>) {
        let commands = self.shared.entries().cancel(shown, of_plugins);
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
    /// [`super::HostUpdate::Rewound`] or [`super::HostUpdate::RewindSkipped`].
    ///
    /// What waits in the panel stays in the queue, runs after the cut and is kept until then,
    /// see [`Self::take_resend`]. A prompt on screen goes with the cut, also when it still
    /// waits behind a run the tab has yet to hear of.
    pub(crate) fn rewind(&self, to: Cursor) -> CommandKey {
        let mut entries = self.shared.entries();
        let awaited = entries.awaited();
        let awaited = awaited.map(|entry| (entry.item.clone(), entry.queued.clone()));
        let (drawn, waiting): (Vec<_>, Vec<_>) = awaited.partition(|(_, queued)| queued.drawn);
        entries.resend = waiting;
        drop(entries);
        for (item, _) in drawn {
            self.withdraw(item);
        }
        let key = mint_key();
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
        let mut names = entries.stopped.iter().chain(&entries.taken_back);
        [
            ("sent", entries.live().next().is_some()),
            ("open", entries.open.is_some()),
            ("listed", !entries.listed.is_empty()),
            ("ended", entries.ended),
            ("resend", !entries.resend.is_empty()),
            ("names", names.any(|item| !entries.has_sent(item))),
        ]
        .into_iter()
        .filter_map(|(name, held)| held.then_some(name))
        .collect()
    }

    /// All the screen has yet to hear the end of, and what the bubble of each says.
    #[cfg(test)]
    pub(crate) fn unsettled(&self) -> Vec<(QueueItemId, Option<String>)> {
        let entries = self.shared.entries();
        let sent = entries.sent.iter();
        let unsettled = sent.filter(|entry| entry.heard != Heard::End);
        let said = |entry: &Entry| Some(entry.queued.message()?.text.clone());
        unsettled.map(|it| (it.item.clone(), said(it))).collect()
    }

    /// The prompt that says `text` and is not on screen, which the agent's own events do not
    /// name.
    #[cfg(test)]
    pub(crate) fn undrawn(&self, text: &str) -> Option<QueueItemId> {
        let entries = self.shared.entries();
        let mut undrawn = entries.sent.iter().filter(|entry| !entry.queued.drawn);
        let says = undrawn.find(|entry| {
            let message = entry.queued.message();
            message.is_some_and(|message| message.text == text)
        });
        says.map(|entry| entry.item.clone())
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
    /// the session file. Returns whether the queue drained with it.
    pub(super) fn dropped(&self, item: &QueueItemId, reason: &DropReason) -> bool {
        let mut entries = self.shared.entries();
        if *reason != DropReason::SessionEnded {
            entries.end(slice::from_ref(item));
            entries.listed.retain(|listed| listed != item);
            entries.forget_resend(item);
        }
        entries.drained()
    }

    /// The cut is there, so what still waits or runs by now was not in it.
    pub(super) fn was_cut(&self) {
        let mut entries = self.shared.entries();
        let Entries { resend, sent, .. } = &mut *entries;
        resend.retain(|(waited, _)| {
            let mut live = sent.iter().filter(|entry| !entry.is_over);
            live.all(|entry| entry.item != *waited)
        });
    }

    /// What the tab still waited to run as `item`, unless the user took it back.
    pub(super) fn waiting(&self, item: &QueueItemId) -> Option<String> {
        let entries = self.shared.entries();
        let entry = entries.waiting().find(|entry| entry.item == *item)?;
        Some(entry.as_queue_entry().text.into_owned())
    }

    /// What of the tab's the host had queued, and no run is known to have.
    pub(super) fn unrun(&self) -> Vec<Waiting> {
        let entries = self.shared.entries();
        let had = entries.waiting().filter(|entry| entry.is_taken);
        had.map(Entry::as_shown).collect()
    }

    /// The compactions no run is known to have.
    pub(super) fn compactions(&self) -> Vec<Waiting> {
        let entries = self.shared.entries();
        let waiting = entries.waiting();
        let compactions = waiting.filter(|entry| entry.queued.message().is_none());
        compactions.map(Entry::as_shown).collect()
    }

    /// Whether the user waits for `item` and nothing says that it got to the host.
    pub(super) fn is_unsent(&self, item: &QueueItemId) -> bool {
        let entries = self.shared.entries();
        let mut waiting = entries.waiting();
        waiting.any(|entry| entry.item == *item && !entry.is_taken)
    }

    /// The host refused it, so it never runs. One refused as the session
    /// ends stays queued like the rest.
    pub(super) fn refused(&self, item: &QueueItemId, error: &ApiError) -> bool {
        let reason = match error {
            ApiError::Ended { .. } => DropReason::SessionEnded,
            _ => DropReason::Removed,
        };
        self.dropped(item, &reason)
    }

    /// The way to the host refused `item`, which never got there. The tab keeps a prompt the
    /// user still wants, see [`TabQueue::take_undelivered`].
    pub(super) fn undelivered(&self, item: &QueueItemId) -> bool {
        {
            let mut entries = self.shared.entries();
            let lost = entries.waiting().find(|entry| entry.item == *item);
            let lost = lost.and_then(|entry| entry.queued.message()).cloned();
            entries
                .undelivered
                .extend(lost.map(|message| (item.clone(), message)));
        }
        self.dropped(item, &DropReason::Removed)
    }

    /// The host took `item`, or may have, which what it tells next says.
    pub(super) fn took(&self, item: &QueueItemId) {
        self.shared.entries().host_has(slice::from_ref(item));
    }

    /// Once all the host told is read: lets go of what it took and neither queues nor runs
    /// any more. That is over, and the tab was behind as it was told.
    pub(super) fn drop_unnamed(&self) -> Vec<QueueItemId> {
        let mut entries = self.shared.entries();
        let taken = entries.live().filter(|entry| entry.is_taken);
        let unnamed = taken.filter(|entry| {
            let item = &entry.item;
            !entries.listed.contains(item) && !entries.runs(item)
        });
        let over: Vec<_> = unnamed.map(|entry| entry.item.clone()).collect();
        entries.end(&over);
        over
    }

    /// Whether the queue drained with what is gone now.
    pub(super) fn drained(&self) -> bool {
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

    pub(super) fn run_started(&self, run: RunId, cause: RunCause) {
        let items = cause.items().to_vec();
        let mut entries = self.shared.entries();
        entries.joined(&items);
        // A rebuilt catch-up tells of the run in flight again.
        entries.open = Some(OpenRun { run, items });
        entries.ended = false;
    }

    /// Whether the tab has yet to hear of the end of a run: it is the one
    /// the tab has open, or it ran what the tab still waits on.
    pub(super) fn awaits_end(&self, record: &RunRecord) -> bool {
        let entries = self.shared.entries();
        let is_open = entries
            .open
            .as_ref()
            .is_some_and(|open| open.run == record.run);
        let ran = record.cause.items();
        is_open || entries.live().any(|entry| ran.contains(&entry.item))
    }

    /// Returns whether its end drained the queue.
    pub(super) fn run_ended(&self, run: &RunId) -> bool {
        let mut entries = self.shared.entries();
        let Some(open) = entries.open.take_if(|open| open.run == *run) else {
            return false;
        };
        entries.ended = true;
        entries.end(&open.items);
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

    use maki_protocol::{CursorSide, MessageId, ResumePoint, Subscription};
    use maki_providers::ImageMediaType;
    use maki_storage::sessions::SessionMeta;
    use test_case::test_case;

    use super::*;

    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const THIRD: &str = "third";
    const ELSEWHERE: &str = "item-of-a-phone";
    const GUIDANCE: &str = "keep the failing test names";
    const COMMAND_LINE: &str = "/project:review src";
    const SESSION: &str = "session-stopping";
    const RUN_ENDS_FIRST: &str = "a run can end between two commands of one Esc";
    const NOT_KEPT_ONCE: &str = "a message that never ran is kept queued exactly once";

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

    fn detached() -> (TabQueue, QueueFeed) {
        let (tx, feed, _posted) = queue(None);
        (tx, feed)
    }

    fn run() -> RunId {
        RunId(MakiId::generate().to_string())
    }

    #[test_case(message(FIRST, false), true ; "deferred_message_visible")]
    #[test_case(message(FIRST, true), false ; "drawn_message_hidden")]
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
            tab.push(message(text, false));
        }
        assert_eq!(tab.text_messages(), [FIRST]);
    }

    fn answered(feed: &QueueFeed, item: &QueueItemId) {
        feed.took(item);
        feed.drop_unnamed();
    }

    fn told_anew(feed: &QueueFeed, _item: &QueueItemId) {
        feed.drop_unnamed();
    }

    /// The user took the prompt out while the host lists it behind another run, which may
    /// take it all the same. So a run of it is the tab's to cut.
    #[test_case(answered ; "as_the_host_answers")]
    #[test_case(told_anew ; "as_the_host_tells_its_fold")]
    fn a_prompt_the_host_still_lists_keeps_its_run(hears: fn(&QueueFeed, &QueueItemId)) {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, false)).unwrap();
        feed.queued(slice::from_ref(&item));
        tab.remove(&item);
        hears(&feed, &item);

        esc(&tab);
        assert!(tab.is_cut(slice::from_ref(&item)));
        assert!(!tab.is_cut(&[elsewhere()]));
    }

    fn elsewhere() -> QueueItemId {
        QueueItemId(ELSEWHERE.into())
    }

    /// Returns what the host gets to hear.
    fn esc(tab: &TabQueue) -> Vec<Command> {
        tab.shared.entries().cancel(None, Vec::new())
    }

    /// The model reads what was typed since the Esc, and nobody cut that.
    #[test]
    fn a_run_is_cut_if_all_it_has_of_the_tab_is() {
        let (tab, _feed) = detached();
        let first = tab.push(message(FIRST, true)).unwrap();
        esc(&tab);
        let second = tab.push(message(SECOND, true)).unwrap();

        assert!(tab.is_cut(slice::from_ref(&first)));
        assert!(tab.is_cut(&[first.clone(), elsewhere()]));
        assert!(!tab.is_cut(&[first, second]));
        assert!(!tab.is_cut(&[]));
    }

    /// The host is done with the run, and the screen has yet to draw its start.
    #[test]
    fn an_esc_as_the_run_ends_still_cuts_it() {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, true)).unwrap();
        let run = run();
        started(&feed, &run, &item);
        assert!(feed.run_ended(&run));

        assert!(esc(&tab).is_empty());
        assert!(tab.is_cut(slice::from_ref(&item)));
    }

    /// A session can last for weeks.
    #[test]
    fn a_name_goes_with_its_prompt() {
        let (tab, feed) = detached();
        let of_a_plugin = elsewhere();
        let removed = tab.push(message(FIRST, false)).unwrap();
        let stopped = tab.push(message(SECOND, false)).unwrap();
        tab.remove(&removed);
        tab.cancel(None, vec![of_a_plugin.clone()]);

        let items = [removed, stopped, of_a_plugin];
        for item in &items {
            feed.dropped(item, &DropReason::Cancelled);
        }
        tab.settled(&items, &SessionView::default());

        let entries = tab.shared.entries();
        assert!(entries.sent.is_empty());
        assert!(entries.stopped.is_empty() && entries.taken_back.is_empty());
    }

    fn untouched(_tab: &TabQueue, _feed: &QueueFeed, _item: &QueueItemId) {}

    fn removed_by_the_user(tab: &TabQueue, _feed: &QueueFeed, item: &QueueItemId) {
        tab.remove(item);
    }

    fn cut_by_esc(tab: &TabQueue, _feed: &QueueFeed, _item: &QueueItemId) {
        tab.cancel(None, Vec::new());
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
        let item = tab.push(message(FIRST, false)).unwrap();
        let to = Cursor {
            message: MessageId(SESSION.into()),
            side: CursorSide::Before,
        };
        tab.rewind(to);
        act(&tab, &feed, &item);

        let run = run();
        let items = vec![item];
        feed.run_started(run.clone(), RunCause::Prompt { items });
        feed.run_ended(&run);

        let again = tab.take_resend().into_iter();
        let again = again.map(|(_, queued)| queued.prompt().unwrap());
        assert_eq!(again.collect::<Vec<_>>(), kept);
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

    /// What was sent leaves the panel at once, and the next prompt is none of it.
    #[test]
    fn esc_drops_all_that_was_sent_and_nothing_typed_later() {
        let (tx, _feed) = detached();
        tx.push(message(FIRST, false));

        tx.cancel(None, Vec::new());
        tx.push(message(SECOND, false));

        assert_eq!(tx.text_messages(), [SECOND]);
    }

    /// An item shows from the moment it is typed: before the host lists it,
    /// and until a run has it.
    #[test]
    fn an_item_shows_until_the_host_moves_it_on() {
        let (tx, feed) = detached();
        tx.push(message(FIRST, false));
        tx.push(message(SECOND, false));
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
        tx.push(message(FIRST, false));
        let posted = tx.items();
        feed.queued(&posted);

        tx.close();
        assert_eq!(tx.text_messages(), [FIRST]);
        feed.dropped(&posted[0], &reason);
        assert!(tx.push(message(SECOND, false)).is_none());

        assert_eq!(tx.text_messages(), kept);
    }

    /// A run ends drained once nothing the tab queued is left.
    #[test_case(false ; "drains_when_nothing_is_left")]
    #[test_case(true ; "waits_for_what_is_still_queued")]
    fn a_run_drains_once_nothing_is_left(queued_behind: bool) {
        let (tx, feed) = detached();
        tx.push(message(FIRST, true));
        tx.push(message(SECOND, true));
        let posted = tx.items();
        feed.queued(&posted);
        if queued_behind {
            tx.push(message(FIRST, false));
        }
        let run = run();

        feed.run_started(run.clone(), RunCause::Prompt { items: posted });

        assert_eq!(feed.run_ended(&run), !queued_behind);
    }

    /// However often the first one comes, it says nothing of a prompt typed behind it.
    #[test]
    fn a_second_esc_stops_what_was_typed_since_the_first() {
        let (tab, _feed) = detached();
        tab.push(message(FIRST, true));
        esc(&tab);
        let item = tab.push(message(SECOND, true)).unwrap();
        assert_eq!(tab.items(), slice::from_ref(&item));
        assert!(!tab.is_cut(slice::from_ref(&item)));

        let stops = esc(&tab);

        assert!(tab.is_cut(slice::from_ref(&item)));
        let target = CancelTarget::Item { item };
        assert!(stops.contains(&Command::Cancel { target }));
    }

    /// The tab's host hears of a run ahead of the screen. So the one of another client stops
    /// only if the user saw it, and one with a prompt of his own in any case.
    #[test_case(true, false, true ; "with_a_prompt_of_the_tab")]
    #[test_case(false, true, true ; "of_another_client_on_screen")]
    #[test_case(false, false, false ; "of_another_client_unseen")]
    fn esc_stops_the_open_run(is_own: bool, is_shown: bool, stops: bool) {
        let (tx, feed) = detached();
        let mut items = vec![elsewhere()];
        if is_own {
            items.extend(tx.push(message(FIRST, false)));
        }
        let run = run();
        feed.run_started(run.clone(), RunCause::Prompt { items });

        let shown = is_shown.then_some(&run);
        let commands = tx.shared.entries().cancel(shown, Vec::new());

        let cut = stops.then(|| Command::Cancel {
            target: CancelTarget::Run { run: run.clone() },
        });
        assert_eq!(commands, Vec::from_iter(cut));
    }

    /// Takes note of what the host gets.
    #[derive(Default)]
    struct Takes(Mutex<Vec<Command>>);

    impl SessionPort for Takes {
        fn post(&self, _: CommandKey, command: Command) -> BoxFuture<'static, Acked> {
            self.0.lock().unwrap().push(command);
            Box::pin(pending())
        }

        fn leave(&self) {}

        fn resubscribe(&self, _: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
            Box::pin(pending())
        }
    }

    /// Between two commands the cut run could end, and a prompt that still waits would start
    /// one more.
    #[test_case(true ; "of_a_run_the_tab_knows")]
    #[test_case(false ; "of_a_run_the_tab_has_yet_to_hear_of")]
    fn an_esc_stops_what_waits_ahead_of_the_run(is_heard: bool) {
        let takes = Arc::new(Takes::default());
        let (tab, feed, _posted) = hosted(Arc::clone(&takes) as _);
        let running = tab.push(message(FIRST, true)).unwrap();
        let covered = tab.push(message(SECOND, false)).unwrap();
        let run = run();
        if is_heard {
            started(&feed, &run, &running);
        }
        takes.0.lock().unwrap().clear();

        tab.cancel(None, Vec::new());

        let cut = match is_heard {
            true => CancelTarget::Run { run },
            false => CancelTarget::Item { item: running },
        };
        let targets = [CancelTarget::Item { item: covered }, cut];
        let esc = targets.map(|target| Command::Cancel { target });
        assert_eq!(*takes.0.lock().unwrap(), esc, "{RUN_ENDS_FIRST}");
    }

    /// It still has them if its host ends.
    #[test]
    fn a_prompt_goes_out_as_typed_with_its_pictures() {
        let takes = Arc::new(Takes::default());
        let (tab, _feed, _posted) = hosted(Arc::clone(&takes) as _);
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
        assert_eq!(*takes.0.lock().unwrap(), [sent]);
        let unrun = tab.take_unrun(false).into_iter();
        let unrun = unrun.map(|(_, message)| PromptInput::from(&message));
        assert_eq!(unrun.collect::<Vec<_>>(), [input]);
    }

    /// What another client queued is that client's to run.
    #[test]
    fn esc_spares_what_another_client_has_queued() {
        let (tx, feed) = detached();
        feed.queued(&[QueueItemId(mint_key().0)]);
        let commands = esc(&tx);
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

        assert!(feed.run_ended(&run));
    }

    /// A message the host refuses as the session stops, or hands to a run
    /// that never starts, never ran: the file keeps it queued, once.
    #[test_case(false ; "refused_as_the_session_ends")]
    #[test_case(true ; "handed_to_a_run_that_never_started")]
    fn a_message_caught_by_the_stop_stays_queued_once(handed: bool) {
        let (tx, feed) = detached();
        tx.push(message(FIRST, false));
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

        assert_eq!(tx.text_messages(), [FIRST], "{NOT_KEPT_ONCE}");
    }

    /// The host ends with the first prompt in a run and the second behind it. The third never
    /// got there, and the user took the last one back.
    #[test]
    fn what_no_run_had_as_the_host_ended_is_handed_over_in_order() {
        let (tab, feed) = detached();
        let [first, second] = [FIRST, SECOND].map(|text| {
            let sent = tab.push(message(text, false));
            sent.unwrap()
        });
        feed.queued(&[first.clone(), second]);
        started(&feed, &run(), &first);
        tab.push(compaction(None));
        tab.push(message(THIRD, true));
        let taken_back = tab.push(message(GUIDANCE, false)).unwrap();
        tab.remove(&taken_back);

        let unrun = tab.take_unrun(false).into_iter();
        let unrun = unrun.map(|(_, message)| message.text);
        assert_eq!(unrun.collect::<Vec<_>>(), [SECOND, THIRD]);
        assert!(tab.is_empty());
    }

    /// The run began, and the host ended before it told a message. A session without one has
    /// no file, so only the tab has the prompt.
    #[test_case(true, &[FIRST] ; "in_a_blank_session")]
    #[test_case(false, &[] ; "in_one_with_a_file")]
    fn a_first_prompt_whose_run_began_is_handed_over(is_blank: bool, unrun: &[&str]) {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, true)).unwrap();
        started(&feed, &run(), &item);
        let taken = tab.take_unrun(is_blank).into_iter();
        let taken = taken.map(|(_, message)| message.text);
        assert_eq!(taken.collect::<Vec<_>>(), unrun);
    }

    /// The tab was behind as the prompt dropped, and only that the host names it nowhere
    /// says so. One it has yet to answer may still be on its way.
    #[test]
    fn what_the_host_took_and_names_nowhere_is_over() {
        let (tab, feed) = detached();
        let taken = tab.push(message(FIRST, false)).unwrap();
        tab.push(message(SECOND, false));
        answered(&feed, &taken);
        assert_eq!(tab.text_messages(), [SECOND]);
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

    fn started(feed: &QueueFeed, run: &RunId, item: &QueueItemId) {
        let items = vec![item.clone()];
        feed.run_started(run.clone(), RunCause::Prompt { items });
    }

    /// Nobody took back what waited as the agent died, and the tab may have been the only
    /// one to know of it.
    #[test_case(false ; "in_the_panel")]
    #[test_case(true ; "on_screen_already")]
    fn what_waits_as_the_agent_dies_is_not_taken_back(drawn: bool) {
        let (tab, feed) = detached();
        let item = tab.push(message(FIRST, drawn)).unwrap();
        feed.dropped(&item, &DropReason::SessionEnded);
        let recovered = tab.recover();

        let kept = recovered.into_iter().map(|(item, _)| item);
        assert_eq!(kept.chain(tab.items()).collect::<Vec<_>>(), [item]);
    }
}
