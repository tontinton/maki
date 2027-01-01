//! The one fold of a session's events (decision 11). The host and every
//! frontend keep a `SessionView` and apply each `Sequenced` in `seq` order.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

use maki_agent::SnapshotLine;
use maki_agent::float::FloatConfig;
use maki_agent::pick::{PickList, PickPatch, RowSplice};
use maki_providers::ContentBlock;

use crate::ask::Ask;
use crate::command::{DraftWriters, Mode};
use crate::event::{
    AttachedClient, BackgroundTask, ChunkKind, CommandInfo, CommittedMessage, CompactionStage,
    Location, McpServer, ModelList, Origin, PermissionRules, PlanOffer, ProviderQuota, QueueItem,
    RunCause, RunOutcome, Sequenced, SessionConfig, SessionEvent, ShellEnd, ShellUpdate, SpentOn,
    SubagentEnd, SubagentOptions, ToolBodyPatch, ToolCall, ToolInfo, ToolStatus, Unread,
    splice_lines,
};
use crate::ids::{
    AskId, MessageId, RunId, SessionId, ShellId, SubscriptionId, ToolCallId, UiCallId, WinId,
};
use crate::session::{LiveState, SessionTotals};
use crate::ui::{UiAsk, UiBinding, UiEvent, UiLists};

/// Turns the stream into a frontend's output. `on_event` runs right after
/// `SessionView::apply` took `event`, so `view` holds the state the event
/// leads to. What the event replaced is only in the event itself.
pub trait Encoder {
    fn on_event(&mut self, view: &SessionView, event: &Sequenced);
}

/// Session state as `fold(events)`. `apply` reads no clock, does no I/O and
/// mints no ids, so folding a prefix, or a replay from a resume point, gives
/// the view staying connected gives.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionView {
    /// Its `totals` are the session's spend, subagents included as of its own last turn.
    pub root: ThreadView,
    /// Each descendant's own content, keyed by `Origin::child`, so none of
    /// it lands in the root transcript.
    pub children: BTreeMap<SessionId, ThreadView>,
    pub subagents: BTreeMap<SessionId, Subagent>,
    /// The whole tree's, oldest first: one router answers them all, and each
    /// names the subagent that asked in `PendingAsk::origin`.
    pub asks: Vec<PendingAsk>,
    pub context: Option<ContextFill>,
    /// By model, see `SessionEvent::Spend`.
    pub spend: Vec<SpentOn>,
    /// What clients sent that has no message in the transcript yet. A prompt that runs
    /// stays in here until it is told, so the open run may name some of these.
    pub queue: Vec<QueueItem>,
    pub background: Vec<BackgroundTask>,
    /// A result waits and will start a run by itself, see
    /// `SessionEvent::Background`.
    pub wakes: bool,
    /// What `TaskForgotten` named: a call, or one part of it. Kept apart from
    /// `calls`, since a reset can drop the call while its subagent or a late
    /// report would still list the task. Read with [`Self::is_forgotten`].
    pub forgotten: BTreeSet<(ToolCallId, Option<String>)>,
    /// In plan mode always the file `config` names.
    pub plan_file: Option<PlanFile>,
    /// Of the plan in `plan_file`.
    pub plan_offer: PlanOffer,
    pub config: Option<SessionConfig>,
    pub commands: Vec<CommandInfo>,
    pub title: Option<String>,
    /// `None` until the session moved: it runs where `SessionInfo::cwd` said.
    pub cwd: Option<PathBuf>,
    pub location: Option<Location>,
    pub draft: String,
    /// `None` when the user alone wrote `draft`, or it is empty.
    pub draft_writers: Option<DraftWriters>,
    pub mcp: Vec<McpServer>,
    pub mcp_error: Option<String>,
    /// The command lines clients ran, oldest first. A `HistoryReset` lets go of
    /// the ended ones whose place it cut, see [`Self::prune_shells`].
    pub shells: Vec<ShellRun>,
    /// The last answer, empty until a client asked. A client that shows it asks
    /// again.
    pub quota: Vec<ProviderQuota>,
    /// `None` until a client asked.
    pub permission_rules: Option<PermissionRules>,
    pub clients: Vec<AttachedClient>,
    pub models: ModelList,
    pub tools: Vec<ToolInfo>,
    /// The open windows of plugins, in the order they opened, those for other
    /// clients too (`OpenWindow::to`). None is left once the session ended.
    pub ui: Vec<OpenWindow>,
    /// The lists plugins have open to pick from, at most one for each client. Told
    /// and ended like `ui`.
    pub picks: Vec<OpenPick>,
    /// What plugins wait for a client to do, oldest first. Told and ended like `ui`.
    pub ui_calls: Vec<PendingCall>,
    /// Empty once the session ended.
    pub ui_lists: UiLists,
}

/// What one session of the tree said: the root's, or a subagent's. In a tree
/// stored before decision 32 two of them can use one tool call id, so each
/// thread keys its own.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadView {
    pub transcript: Vec<CommittedMessage>,
    /// Messages still streaming, oldest first. Dropped as each commits, on a
    /// `Retry` or `HistoryReset`, and when the run ends.
    pub streaming: Vec<StreamingMessage>,
    /// A `HistoryReset` lets go of the settled ones the transcript it leaves
    /// no longer names, see [`Self::prune_calls`].
    pub calls: BTreeMap<ToolCallId, CallState>,
    pub runs: Vec<RunRecord>,
    /// The session's spend so far, as its last `Usage` said.
    pub totals: SessionTotals,
    /// The message the last `Usage` named, which may never commit.
    pub last_usage: Option<MessageId>,
    /// Of a subagent, see `SessionEvent::Inbox`.
    pub inbox: Vec<Unread>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamingMessage {
    pub id: MessageId,
    /// Consecutive deltas of one kind are merged.
    pub chunks: Vec<Chunk>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub kind: ChunkKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallState {
    pub call: ToolCall,
    /// Its `ToolBodyPatch`es folded, once one came.
    pub body: Option<CallBody>,
    /// Its parts' `PartBody` patches folded, by `ToolPart::id`. Only parts
    /// `call.parts` lists have one.
    pub part_bodies: BTreeMap<String, CallBody>,
    pub movable: bool,
}

impl CallState {
    fn upsert(&mut self, call: &ToolCall) {
        self.call.clone_from(call);
        self.part_bodies.retain(|part, _| lists(call, part));
    }
}

fn is_open(status: &ToolStatus) -> bool {
    matches!(status, ToolStatus::Pending | ToolStatus::Running)
}

fn lists(call: &ToolCall, part: &str) -> bool {
    call.parts.iter().any(|listed| listed.id == part)
}

/// A call's rendered body, as `ToolBodyPatch::Replace` says it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallBody {
    pub head: u32,
    pub lines: Vec<SnapshotLine>,
}

impl CallBody {
    fn patch(&mut self, patch: &ToolBodyPatch) {
        patch_lines(&mut self.lines, patch);
        if let ToolBodyPatch::Replace { head, .. } | ToolBodyPatch::Splice { head, .. } = patch {
            self.head = *head;
        }
    }
}

fn patch_lines(body: &mut Vec<SnapshotLine>, patch: &ToolBodyPatch) {
    match patch {
        ToolBodyPatch::Append { lines } => body.extend_from_slice(lines),
        ToolBodyPatch::Replace { lines, .. } => body.clone_from(lines),
        ToolBodyPatch::Splice {
            start, end, lines, ..
        } => splice_lines(body, *start, *end, lines.iter().cloned()),
    }
}

/// A `UiEvent::Open` with every `UiEvent::Change` since folded in.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenWindow {
    pub win: WinId,
    /// The client that shows it, `None` for all.
    pub to: Option<SubscriptionId>,
    pub focus: bool,
    pub keys: Vec<String>,
    pub bound: Vec<UiBinding>,
    pub config: FloatConfig,
    pub lines: Vec<SnapshotLine>,
    pub cursor: Option<u32>,
}

/// A `UiEvent::Pick` with every `UiEvent::PickChange` since folded in. What the user typed
/// and where his cursor is only his client knows.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenPick {
    pub win: WinId,
    /// As in [`OpenWindow`].
    pub to: Option<SubscriptionId>,
    pub list: PickList,
}

impl OpenPick {
    fn patch(&mut self, patch: &PickPatch) {
        let PickPatch {
            title,
            footer,
            notice,
            cursor,
            rows,
        } = patch;
        let list = &mut self.list;
        if let Some(title) = title {
            list.title.clone_from(title);
        }
        if let Some(footer) = footer {
            list.footer.clone_from(footer);
        }
        if let Some(notice) = notice {
            list.notice.clone_from(notice);
        }
        if cursor.is_some() {
            list.cursor.clone_from(cursor);
        }
        if let Some(RowSplice { start, end, rows }) = rows {
            splice_lines(&mut list.rows, *start, *end, rows.iter().cloned());
        }
    }
}

/// A `UiEvent::Call` that nothing ended yet.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingCall {
    pub call: UiCallId,
    pub to: SubscriptionId,
    pub ask: UiAsk,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    pub run: RunId,
    pub cause: RunCause,
    /// The `by` of its `RunStarted`: the sender of the item it runs. `None` for
    /// one nobody sent.
    pub by: Option<SubscriptionId>,
    pub ended: Option<RunEnd>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunEnd {
    pub outcome: RunOutcome,
    pub spent: SessionTotals,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingAsk {
    pub id: AskId,
    pub ask: Ask,
    /// The `origin` of its `Ask` event, `None` for the root's.
    pub origin: Option<Origin>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextFill {
    pub size: Option<u32>,
    pub window: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanFile {
    pub path: PathBuf,
    /// The user was shown the finished plan.
    pub shown: bool,
}

/// A `SessionEvent::Shell` folded.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellRun {
    pub id: ShellId,
    pub command: String,
    pub hide_from_model: bool,
    /// The message it ran after.
    pub after: Option<MessageId>,
    pub output: String,
    pub ended: Option<ShellEnd>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Subagent {
    pub origin: Origin,
    pub name: String,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub parent_call: Option<ToolCallId>,
    pub options: Option<SubagentOptions>,
    /// Epoch milliseconds.
    pub started_at: u64,
    pub context_tokens: Option<u32>,
    pub ended: Option<SubagentEnd>,
    pub plugin: Option<String>,
}

impl Subagent {
    /// Whether it still runs under the root call `call`, as its own `task` or
    /// as one piece of it.
    fn runs_under(&self, call: &ToolCallId) -> bool {
        self.ended.is_none()
            && (self.origin.parent_tool_call == *call || self.parent_call.as_ref() == Some(call))
    }
}

impl SessionView {
    pub fn apply(&mut self, sequenced: &Sequenced) {
        let event = &sequenced.event;
        match event {
            SessionEvent::Ask { id, ask } => self.asks.push(PendingAsk {
                id: id.clone(),
                ask: ask.clone(),
                origin: sequenced.origin.clone(),
            }),
            SessionEvent::AskResolved { id, .. } => self.asks.retain(|pending| pending.id != *id),
            SessionEvent::Subagent {
                origin,
                name,
                prompt,
                model,
                parent_call,
                options,
                started_at,
                context_tokens,
                ended,
                plugin,
            } if !self.is_forgotten(&origin.parent_tool_call, None) => {
                self.subagents.insert(
                    origin.child.clone(),
                    Subagent {
                        origin: origin.clone(),
                        name: name.clone(),
                        prompt: prompt.clone(),
                        model: model.clone(),
                        parent_call: parent_call.clone(),
                        options: options.clone(),
                        started_at: *started_at,
                        context_tokens: *context_tokens,
                        ended: ended.clone(),
                        plugin: plugin.clone(),
                    },
                );
            }
            _ => {}
        }
        let by = sequenced.by.as_ref();
        match &sequenced.origin {
            None => {
                self.apply_root(event);
                let subagents = &self.subagents;
                self.root.apply(event, by, |call| {
                    subagents.values().any(|subagent| subagent.runs_under(call))
                });
            }
            Some(origin) if self.is_forgotten(&origin.parent_tool_call, None) => {}
            // Every subagent runs under a call of the root.
            Some(origin) => self
                .children
                .entry(origin.child.clone())
                .or_default()
                .apply(event, by, |_| false),
        }
    }

    /// Whether the task of `call`, or of one `part` of it, is off the task
    /// list for good. A forgotten call takes all its parts along.
    pub fn is_forgotten(&self, call: &ToolCallId, part: Option<&str>) -> bool {
        self.forgotten
            .iter()
            .any(|(of, piece)| of == call && (piece.is_none() || piece.as_deref() == part))
    }

    /// Whether the task of `call`, or one `part` of it, is at work, or a plugin
    /// keeps it open. `TaskForget` is refused until it ended.
    pub fn runs_task(&self, call: &ToolCallId, part: Option<&str>) -> bool {
        let at_work = self.root.calls.get(call).map(|state| &state.call);
        let at_work = at_work.filter(|call| call.backgrounded || is_open(&call.status));
        match part {
            Some(part) => at_work.is_some_and(|call| {
                let mut parts = call.parts.iter();
                parts.any(|listed| listed.id == part && is_open(&listed.status))
            }),
            None => {
                let mut opened = self.tasks_of(call);
                at_work.is_some() || opened.any(|subagent| subagent.ended.is_none())
            }
        }
    }

    /// The subagents `call` opened itself.
    pub fn tasks_of<'a>(&'a self, call: &'a ToolCallId) -> impl Iterator<Item = &'a Subagent> {
        let subagents = self.subagents.values();
        subagents.filter(move |subagent| subagent.origin.parent_tool_call == *call)
    }

    /// The thread an event with this `origin` changed.
    pub fn thread(&self, origin: Option<&Origin>) -> Option<&ThreadView> {
        match origin {
            None => Some(&self.root),
            Some(origin) => self.children.get(&origin.child),
        }
    }

    /// Whether `child` is a running session a plugin opened by chat session
    /// id, which no call of the root opened. `plugin` alone does not tell, as
    /// a call's subagent names its plugin too. Only a running one is asked
    /// for: its call still runs, in the background or not, so this holds in a
    /// fold that lets settled calls go. Whoever needs it past the session's
    /// end keeps the answer.
    pub fn is_plugin_session(&self, child: &SessionId) -> bool {
        self.subagents.get(child).is_some_and(|subagent| {
            subagent.ended.is_none()
                && subagent.plugin.is_some()
                && subagent.parent_call.is_none()
                && !self
                    .root
                    .calls
                    .contains_key(&subagent.origin.parent_tool_call)
        })
    }

    /// An ask outside any run leaves the session idle: no run waits on it.
    /// `SessionSummary::needs_input` still flags it. A command line of the user is
    /// at work without a run.
    pub fn state(&self) -> LiveState {
        let has_run = self.root.runs.last().is_some_and(|run| run.ended.is_none());
        let runs_shell = self.shells.iter().any(|shell| shell.ended.is_none());
        if has_run && !self.asks.is_empty() {
            LiveState::RequiresAction
        } else if has_run || runs_shell {
            LiveState::Running
        } else {
            LiveState::Idle
        }
    }

    fn apply_root(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Usage {
                context_size,
                context_window,
                ..
            } => {
                self.context = Some(ContextFill {
                    size: *context_size,
                    window: *context_window,
                });
            }
            SessionEvent::Compaction {
                stage:
                    CompactionStage::Done {
                        context_size_after,
                        context_window,
                        ..
                    },
            } => {
                self.context = Some(ContextFill {
                    size: Some(*context_size_after),
                    window: *context_window,
                });
            }
            SessionEvent::SessionEnded { totals, .. } => {
                self.root.totals.clone_from(totals);
                self.plan_offer = PlanOffer::Closed;
                self.ui.clear();
                self.picks.clear();
                self.ui_calls.clear();
                self.ui_lists = UiLists::default();
            }
            SessionEvent::Queue { items } => self.queue.clone_from(items),
            SessionEvent::ItemDropped { item, .. } => {
                self.queue.retain(|queued| queued.id != *item)
            }
            SessionEvent::MessageCommitted(told) => {
                self.queue.retain(|queued| queued.id.0 != told.id.0)
            }
            // A compaction has no message, nor has a prompt that a plugin dropped.
            SessionEvent::RunEnded { run, .. } => {
                let mut newest_first = self.root.runs.iter().rev();
                if let Some(record) = newest_first.find(|record| record.run == *run) {
                    let ran = record.cause.items();
                    self.queue.retain(|queued| !ran.contains(&queued.id));
                }
            }
            SessionEvent::Steered {
                item: Some(item), ..
            } => {
                if let Some(RunRecord {
                    cause, ended: None, ..
                }) = self.root.runs.last_mut()
                {
                    match cause {
                        RunCause::Prompt { items } => items.push(item.clone()),
                        // Its end is the item's end, so it has to name it.
                        RunCause::Wake => {
                            *cause = RunCause::Prompt {
                                items: vec![item.clone()],
                            };
                        }
                        RunCause::Compact { .. } => {}
                    }
                }
            }
            SessionEvent::RunStarted { .. } => self.wakes = false,
            SessionEvent::Background { tasks, wakes } => {
                self.background.clone_from(tasks);
                self.wakes = *wakes;
            }
            SessionEvent::PlanFile { path, shown } => {
                if self.plan_file.as_ref().map(|plan| &plan.path) != path.as_ref() {
                    self.plan_offer = PlanOffer::Closed;
                }
                self.plan_file = path.clone().map(|path| PlanFile {
                    path,
                    shown: *shown,
                });
                self.follow_plan_mode();
            }
            SessionEvent::PlanOffer { offer } => self.plan_offer.clone_from(offer),
            SessionEvent::Config { config } => {
                self.config = Some(config.clone());
                self.follow_plan_mode();
            }
            SessionEvent::Commands { commands } => self.commands.clone_from(commands),
            SessionEvent::Title { title } => self.title = Some(title.clone()),
            SessionEvent::Cwd { cwd } => self.cwd = Some(cwd.clone()),
            SessionEvent::Location(location) => self.location = Some(location.clone()),
            SessionEvent::Draft { text, writers } => {
                self.draft.clone_from(text);
                self.draft_writers = writers.clone().filter(|_| !text.is_empty());
            }
            SessionEvent::TaskForgotten { call, part } => self.forget_task(call, part.as_deref()),
            SessionEvent::Mcp { servers, error } => {
                self.mcp.clone_from(servers);
                self.mcp_error.clone_from(error);
            }
            SessionEvent::Shell { id, update } => self.apply_shell(id, update),
            SessionEvent::HistoryReset {
                keep_through,
                messages,
            } => self.prune_shells(keep_through.as_ref(), messages),
            SessionEvent::Spend { models } => self.spend.clone_from(models),
            SessionEvent::Quota { providers } => self.quota.clone_from(providers),
            SessionEvent::PermissionRules(rules) => self.permission_rules = Some(rules.clone()),
            SessionEvent::Clients { clients } => self.clients.clone_from(clients),
            SessionEvent::Models(models) => self.models.clone_from(models),
            SessionEvent::Tools { tools } => self.tools.clone_from(tools),
            SessionEvent::Ui(event) => self.apply_ui(event),
            _ => {}
        }
    }

    /// In plan mode the path of the mode leads, so the two never disagree.
    fn follow_plan_mode(&mut self) {
        if let Some(SessionConfig {
            mode: Mode::Plan { path: Some(path) },
            ..
        }) = &self.config
            && self.plan_file.as_ref().map(|plan| &plan.path) != Some(path)
        {
            self.plan_offer = PlanOffer::Closed;
            self.plan_file = Some(PlanFile {
                path: path.clone(),
                shown: false,
            });
        }
    }

    fn apply_shell(&mut self, id: &ShellId, update: &ShellUpdate) {
        if let ShellUpdate::Started {
            command,
            hide_from_model,
            after,
        } = update
        {
            self.shells.push(ShellRun {
                id: id.clone(),
                command: command.clone(),
                hide_from_model: *hide_from_model,
                after: after.clone(),
                output: String::new(),
                ended: None,
            });
            return;
        }
        let Some(shell) = self.shells.iter_mut().rev().find(|shell| shell.id == *id) else {
            return;
        };
        match update {
            ShellUpdate::Output { delta } => shell.output.push_str(delta),
            ShellUpdate::Ended(end) => shell.ended = Some(end.clone()),
            ShellUpdate::Started { .. } => {}
        }
    }

    fn apply_ui(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Open {
                win,
                to,
                focus,
                keys,
                bound,
                config,
                lines,
                cursor,
            } => self.ui.push(OpenWindow {
                win: win.clone(),
                to: to.clone(),
                focus: *focus,
                keys: keys.clone(),
                bound: bound.clone(),
                config: config.clone(),
                lines: lines.clone(),
                cursor: *cursor,
            }),
            UiEvent::Change {
                win,
                bound,
                config,
                body,
                cursor,
            } => {
                let Some(window) = self.ui.iter_mut().find(|window| window.win == *win) else {
                    return;
                };
                if let Some(bound) = bound {
                    window.bound.clone_from(bound);
                }
                if let Some(config) = config {
                    window.config.clone_from(config);
                }
                if let Some(body) = body {
                    patch_lines(&mut window.lines, body);
                }
                window.cursor = cursor.or(window.cursor);
            }
            UiEvent::Close { win } => {
                self.ui.retain(|window| window.win != *win);
                self.picks.retain(|pick| pick.win != *win);
            }
            UiEvent::Pick { win, to, list } => self.picks.push(OpenPick {
                win: win.clone(),
                to: to.clone(),
                list: list.clone(),
            }),
            UiEvent::PickChange { win, patch } => {
                if let Some(pick) = self.picks.iter_mut().find(|pick| pick.win == *win) {
                    pick.patch(patch);
                }
            }
            UiEvent::Call { call, to, ask } => self.ui_calls.push(PendingCall {
                call: call.clone(),
                to: to.clone(),
                ask: ask.clone(),
            }),
            UiEvent::CallOver { call, .. } => {
                self.ui_calls.retain(|asked| asked.call != *call);
            }
            UiEvent::Lists(lists) => self.ui_lists.clone_from(lists),
            UiEvent::Flash { .. } => {}
        }
    }

    /// Lets go of the ended commands a reset leaves without a place, as
    /// [`ThreadView::prune_calls`] does with calls. One that ran ahead of the
    /// first message has its place while that message stays. Runs before the
    /// root's transcript is cut.
    fn prune_shells(&mut self, keep_through: Option<&MessageId>, messages: &[CommittedMessage]) {
        let kept = self.root.kept_through(keep_through);
        let left: HashSet<&MessageId> = self.root.transcript[..kept]
            .iter()
            .chain(messages)
            .map(|told| &told.id)
            .collect();
        self.shells.retain(|shell| {
            shell.ended.is_none()
                || match &shell.after {
                    Some(after) => left.contains(after),
                    None => kept > 0,
                }
        });
    }

    /// Subagents of its pieces are tasks of their own and stay.
    fn forget_task(&mut self, call: &ToolCallId, part: Option<&str>) {
        self.forgotten
            .insert((call.clone(), part.map(str::to_owned)));
        if part.is_some() {
            return;
        }
        let children = &mut self.children;
        self.subagents.retain(|child, subagent| {
            let kept = subagent.origin.parent_tool_call != *call;
            if !kept {
                children.remove(child);
            }
            kept
        });
    }
}

impl ThreadView {
    /// `runs_subagent` says whether a subagent still runs under a call.
    fn apply(
        &mut self,
        event: &SessionEvent,
        by: Option<&SubscriptionId>,
        runs_subagent: impl Fn(&ToolCallId) -> bool,
    ) {
        match event {
            SessionEvent::RunStarted { run, cause } => self.runs.push(RunRecord {
                run: run.clone(),
                cause: cause.clone(),
                by: by.cloned(),
                ended: None,
            }),
            SessionEvent::RunEnded {
                run,
                outcome,
                spent,
            } => {
                self.streaming.clear();
                self.fail_open_calls();
                if let Some(record) = self.runs.iter_mut().rev().find(|record| record.run == *run) {
                    record.ended = Some(RunEnd {
                        outcome: outcome.clone(),
                        spent: spent.clone(),
                    });
                }
            }
            SessionEvent::MessageChunk {
                message,
                kind,
                delta,
            } => self.stream(message, kind, delta),
            SessionEvent::MessageCommitted(committed) => {
                self.streaming
                    .retain(|streaming| streaming.id != committed.id);
                self.transcript.push(committed.clone());
            }
            SessionEvent::ToolCall { call } => match self.calls.get_mut(&call.id) {
                Some(state) => state.upsert(call),
                None => {
                    self.calls.insert(
                        call.id.clone(),
                        CallState {
                            call: call.clone(),
                            body: None,
                            part_bodies: BTreeMap::new(),
                            movable: false,
                        },
                    );
                }
            },
            SessionEvent::ToolBody { call, body } => {
                if let Some(state) = self.calls.get_mut(call) {
                    state.body.get_or_insert_default().patch(body);
                }
            }
            SessionEvent::PartBody { call, part, body } => {
                if let Some(state) = self.calls.get_mut(call)
                    && lists(&state.call, part)
                {
                    state
                        .part_bodies
                        .entry(part.clone())
                        .or_default()
                        .patch(body);
                }
            }
            SessionEvent::ToolMovable { call, movable } => {
                if let Some(state) = self.calls.get_mut(call) {
                    state.movable = *movable;
                }
            }
            SessionEvent::Usage {
                message, totals, ..
            } => {
                self.totals.clone_from(totals);
                self.last_usage = Some(message.clone());
            }
            SessionEvent::Inbox { messages } => self.inbox.clone_from(messages),
            SessionEvent::Retry { .. } => {
                self.streaming.clear();
                self.fail_open_calls();
            }
            SessionEvent::HistoryReset {
                keep_through,
                messages,
            } => {
                let kept = self.kept_through(keep_through.as_ref());
                self.prune_calls(kept, messages, runs_subagent);
                self.transcript.truncate(kept);
                self.transcript.extend_from_slice(messages);
                self.streaming.clear();
            }
            _ => {}
        }
    }

    /// How many messages a reset through `last` keeps. One never seen means the
    /// view drifted, and keeping none leaves what the reset sends rather than a
    /// stale mix.
    fn kept_through(&self, last: Option<&MessageId>) -> usize {
        last.and_then(|id| self.transcript.iter().position(|kept| kept.id == *id))
            .map_or(0, |last| last + 1)
    }

    /// Lets go of the calls a reset leaves without a row, bodies included, or
    /// a long session would hold every call it ever made. The transcript is
    /// about to be its first `kept` messages and then `messages`. A call stays
    /// while that names it, and while something may still be said of it: it is
    /// open or in the background, a subagent runs under it, or the transcript
    /// has yet to get its result. Only the view and the event decide, so a
    /// view folded from a prefix prunes as the one it was built from.
    fn prune_calls(
        &mut self,
        kept: usize,
        messages: &[CommittedMessage],
        runs_subagent: impl Fn(&ToolCallId) -> bool,
    ) {
        let mut held: HashSet<&str> = HashSet::new();
        for block in self
            .transcript
            .iter()
            .flat_map(|told| &told.message.content)
        {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    held.insert(id);
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    held.remove(tool_use_id.as_str());
                }
                _ => {}
            }
        }
        let remaining = self.transcript.iter().take(kept).chain(messages);
        held.extend(
            remaining
                .flat_map(|told| told.message.tool_uses())
                .map(|(id, ..)| id),
        );
        self.calls.retain(|id, state| {
            is_open(&state.call.status)
                || state.call.backgrounded
                || held.contains(id.0.as_str())
                || runs_subagent(id)
        });
    }

    /// What the TUI does to a run's calls that will never report back.
    fn fail_open_calls(&mut self) {
        for state in self.calls.values_mut() {
            if is_open(&state.call.status) {
                state.call.status = ToolStatus::Error;
                state.movable = false;
            }
        }
    }

    fn stream(&mut self, message: &MessageId, kind: &ChunkKind, delta: &str) {
        let index = self
            .streaming
            .iter()
            .position(|streaming| streaming.id == *message)
            .unwrap_or_else(|| {
                self.streaming.push(StreamingMessage {
                    id: message.clone(),
                    chunks: Vec::new(),
                });
                self.streaming.len() - 1
            });
        let chunks = &mut self.streaming[index].chunks;
        match chunks.last_mut() {
            Some(last) if last.kind == *kind => last.text.push_str(delta),
            _ => chunks.push(Chunk {
                kind: kind.clone(),
                text: delta.to_owned(),
            }),
        }
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use std::collections::HashSet;
    use std::iter::once;

    use futures::executor::block_on;
    use futures::{FutureExt, StreamExt};
    use maki_agent::pick::{PickRow, RowId};
    use maki_providers::{Message, Role};
    use serde_json::Value;
    use test_case::test_case;

    use super::*;
    use crate::testing::FakeHost;
    use crate::testing::fixtures::{Fixture, load};
    use crate::{
        AskKinds, ClientInfo, ClientKind, DoneReason, DropReason, EndReason, EventStream, HostInfo,
        PermissionRule, QueueItemId, QueuedWork, QuotaState, ResumePoint, RuleEffect, RuleLayer,
        Seq, SessionApi, SessionInfo, SteerKind, SubagentStatus, SubscribeRequest, Subscriber,
        Subscription, TokenUsage, ToolPart,
    };

    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CHILD: &str = "3n1JkqdKt4wRBXkNUyC5Ew";
    const CWD: &str = "/work";
    const CLIENT: &str = "test";
    const CALL: &str = "toolu_01";
    const TOOL: &str = "bash";
    const PART: &str = "1";
    const OTHER_PART: &str = "2";
    const PLAN: &str = "/state/plans/calm-red-fox.md";
    const OTHER_PLAN: &str = "/state/plans/bold-blue-owl.md";
    const RUN: &str = "r-1";
    const MESSAGE: &str = "m-1";
    const MODEL: &str = "anthropic/claude-sonnet-4-5";
    const RETRY_MESSAGE: &str = "overloaded";
    const CONTEXT_WINDOW: u32 = 200_000;
    const ROOT_INPUT: u64 = 1_000;
    const CHILD_INPUT: u64 = 300;
    const FINAL_INPUT: u64 = 1_500;
    const ITEM: &str = "q-1";
    const OTHER_ITEM: &str = "q-2";
    const COMMAND_LINE: &str = "$ cargo test";
    const OUTPUT_LINE: &str = "running 3 tests";
    const LAST_LINE: &str = "test result: ok";
    const NEW_LINE: &str = "test a ... ok";
    const HEAD: u32 = 2;
    const STEERED_TEXT: &str = "and the docs too";
    const ASK: &str = "a-1";
    const PLUGIN: &str = "review";
    const CALLING: &str = "m-2";
    const ANSWERED: &str = "m-3";
    const SUMMARY: &str = "m-4";
    const SHELL: &str = "k-1";
    const WINDOW: &str = "w-1";
    const OTHER_WINDOW: &str = "w-2";
    const CLAIMED: &str = "<Tab>";
    const PICK: &str = "w-3";
    const OTHER_PICK: &str = "w-4";
    const UI_CALL: &str = "c-1";
    const TITLED: &str = "notes";

    fn fold(events: &[Sequenced]) -> SessionView {
        let mut view = SessionView::default();
        events.iter().for_each(|event| view.apply(event));
        view
    }

    fn at(origin: Option<&Origin>, event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: Seq(1),
            origin: origin.cloned(),
            by: None,
            event,
        }
    }

    fn child() -> Origin {
        Origin {
            parent_tool_call: ToolCallId(CALL.into()),
            child: SessionId(CHILD.into()),
            depth: 1,
        }
    }

    fn call(status: ToolStatus) -> SessionEvent {
        SessionEvent::ToolCall {
            call: ToolCall {
                id: ToolCallId(CALL.into()),
                tool: TOOL.into(),
                status,
                summary: None,
                raw_input: None,
                annotation: None,
                allowed_by: None,
                written_path: None,
                backgrounded: false,
                parts: Vec::new(),
                output: None,
                header: None,
                duration_ms: None,
                moved_at: None,
                ended_at: None,
            },
        }
    }

    fn opened(plugin: Option<&str>, parent_call: Option<&str>, ended: bool) -> SessionEvent {
        SessionEvent::Subagent {
            origin: child(),
            name: PLUGIN.into(),
            prompt: None,
            model: None,
            parent_call: parent_call.map(|call| ToolCallId(call.into())),
            options: None,
            started_at: 0,
            context_tokens: None,
            ended: ended.then_some(SubagentEnd {
                status: SubagentStatus::Done,
                summary: None,
                error: None,
                ended_at: None,
            }),
            plugin: plugin.map(str::to_owned),
        }
    }

    #[test_case(None, opened(Some(PLUGIN), None, false), true ; "by_chat_session_id")]
    #[test_case(Some(ToolStatus::Running), opened(Some(PLUGIN), None, false), false ; "by_a_call")]
    #[test_case(None, opened(Some(PLUGIN), Some(CALL), false), false ; "nested_in_a_call")]
    #[test_case(None, opened(None, None, false), false ; "by_no_plugin")]
    #[test_case(None, opened(Some(PLUGIN), None, true), false ; "by_a_settled_call_let_go")]
    fn a_plugin_session_is_one_no_call_opened(
        status: Option<ToolStatus>,
        opened: SessionEvent,
        expected: bool,
    ) {
        let view = fold(
            &status
                .map(call)
                .into_iter()
                .chain(once(opened))
                .map(|event| at(None, event))
                .collect::<Vec<_>>(),
        );
        assert_eq!(view.is_plugin_session(&child().child), expected);
    }

    fn spent(input: u64) -> SessionTotals {
        SessionTotals {
            usage: TokenUsage {
                input,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn usage(totals: SessionTotals) -> SessionEvent {
        SessionEvent::Usage {
            message: MessageId(MESSAGE.into()),
            model: MODEL.into(),
            turn: totals.clone(),
            totals,
            context_size: None,
            context_window: CONTEXT_WINDOW,
            stop_reason: None,
        }
    }

    fn run_ended() -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome: RunOutcome::Done {
                reason: DoneReason::Cancelled,
                num_turns: 0,
            },
            spent: SessionTotals::default(),
        }
    }

    fn retry() -> SessionEvent {
        SessionEvent::Retry {
            attempt: 1,
            delay_ms: 0,
            message: RETRY_MESSAGE.into(),
        }
    }

    fn status(view: &SessionView, origin: Option<&Origin>) -> ToolStatus {
        let thread = view.thread(origin).unwrap();
        thread.calls[&ToolCallId(CALL.into())].call.status.clone()
    }

    #[test_case(run_ended() ; "run_ended")]
    #[test_case(retry() ; "retry")]
    fn open_calls_fail_in_their_own_thread_only(closing: SessionEvent) {
        let child = child();
        let mut view = fold(&[
            at(None, call(ToolStatus::Running)),
            at(Some(&child), call(ToolStatus::Pending)),
        ]);
        view.apply(&at(None, closing));
        assert_eq!(status(&view, None), ToolStatus::Error);
        assert_eq!(status(&view, Some(&child)), ToolStatus::Pending);
    }

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn lines_of(texts: &[&str]) -> Vec<SnapshotLine> {
        texts.iter().map(|text| line(text)).collect()
    }

    fn three_lines() -> ToolBodyPatch {
        ToolBodyPatch::Replace {
            head: 0,
            lines: lines_of(&[COMMAND_LINE, OUTPUT_LINE, LAST_LINE]),
        }
    }

    fn splice(start: u32, end: u32, texts: &[&str]) -> ToolBodyPatch {
        ToolBodyPatch::Splice {
            head: HEAD,
            start,
            end,
            lines: lines_of(texts),
        }
    }

    fn body(patch: ToolBodyPatch) -> SessionEvent {
        SessionEvent::ToolBody {
            call: ToolCallId(CALL.into()),
            body: patch,
        }
    }

    #[test_case(
        &[ToolBodyPatch::Replace { head: 1, lines: vec![line(COMMAND_LINE)] }, ToolBodyPatch::Append { lines: vec![line(OUTPUT_LINE)] }],
        1, &[COMMAND_LINE, OUTPUT_LINE]
        ; "append_extends_the_replaced_body"
    )]
    #[test_case(
        &[ToolBodyPatch::Append { lines: vec![line(COMMAND_LINE)] }, ToolBodyPatch::Replace { head: 0, lines: vec![line(OUTPUT_LINE)] }],
        0, &[OUTPUT_LINE]
        ; "replace_drops_what_came_before"
    )]
    #[test_case(&[three_lines(), splice(1, 2, &[NEW_LINE, NEW_LINE])], HEAD, &[COMMAND_LINE, NEW_LINE, NEW_LINE, LAST_LINE] ; "splice_replaces_its_range")]
    #[test_case(&[three_lines(), splice(1, 1, &[NEW_LINE])], HEAD, &[COMMAND_LINE, NEW_LINE, OUTPUT_LINE, LAST_LINE] ; "splice_of_an_empty_range_inserts")]
    #[test_case(&[three_lines(), splice(0, 2, &[])], HEAD, &[LAST_LINE] ; "splice_without_lines_cuts")]
    #[test_case(&[three_lines(), splice(0, 0, &[])], HEAD, &[COMMAND_LINE, OUTPUT_LINE, LAST_LINE] ; "splice_of_nothing_sets_the_head")]
    #[test_case(&[three_lines(), splice(2, u32::MAX, &[NEW_LINE])], HEAD, &[COMMAND_LINE, OUTPUT_LINE, NEW_LINE] ; "splice_ending_past_the_body")]
    #[test_case(&[three_lines(), splice(7, 9, &[NEW_LINE])], HEAD, &[COMMAND_LINE, OUTPUT_LINE, LAST_LINE, NEW_LINE] ; "splice_starting_past_the_body")]
    #[test_case(&[three_lines(), splice(u32::MAX, 1, &[NEW_LINE])], HEAD, &[COMMAND_LINE, NEW_LINE, OUTPUT_LINE, LAST_LINE] ; "splice_ending_before_it_starts")]
    #[test_case(&[splice(4, 5, &[NEW_LINE])], HEAD, &[NEW_LINE] ; "splice_of_a_body_never_sent")]
    fn body_patches_fold_into_the_call(patches: &[ToolBodyPatch], head: u32, lines: &[&str]) {
        let events: Vec<Sequenced> = once(call(ToolStatus::Running))
            .chain(patches.iter().cloned().map(body))
            .map(|event| at(None, event))
            .collect();
        let view = fold(&events);
        let folded = view.root.calls[&ToolCallId(CALL.into())].body.clone();
        assert_eq!(
            folded,
            Some(CallBody {
                head,
                lines: lines_of(lines),
            })
        );
    }

    fn listing(parts: &[&str]) -> SessionEvent {
        let SessionEvent::ToolCall { call } = call(ToolStatus::Done) else {
            unreachable!("`call` builds a tool call");
        };
        SessionEvent::ToolCall {
            call: ToolCall {
                backgrounded: true,
                parts: parts
                    .iter()
                    .map(|id| ToolPart {
                        id: (*id).into(),
                        name: TOOL.into(),
                        tool: TOOL.into(),
                        status: ToolStatus::Running,
                    })
                    .collect(),
                ..call
            },
        }
    }

    fn part_body(part: &str, body: ToolBodyPatch) -> SessionEvent {
        SessionEvent::PartBody {
            call: ToolCallId(CALL.into()),
            part: part.into(),
            body,
        }
    }

    fn started_part(part: &str) -> SessionEvent {
        part_body(
            part,
            ToolBodyPatch::Replace {
                head: 1,
                lines: vec![line(COMMAND_LINE)],
            },
        )
    }

    #[test_case(vec![], &[PART, OTHER_PART] ; "kept_while_listed")]
    #[test_case(vec![listing(&[OTHER_PART])], &[OTHER_PART] ; "dropped_with_its_part")]
    #[test_case(vec![listing(&[]), started_part(PART)], &[] ; "ignored_for_a_part_not_listed")]
    #[test_case(vec![listing(&[]), listing(&[PART])], &[] ; "gone_for_good_once_dropped")]
    fn part_bodies_follow_the_listed_parts(then: Vec<SessionEvent>, expected: &[&str]) {
        let both = [
            listing(&[PART, OTHER_PART]),
            started_part(PART),
            started_part(OTHER_PART),
        ];
        let events: Vec<Sequenced> = both
            .into_iter()
            .chain(then)
            .map(|event| at(None, event))
            .collect();
        let view = fold(&events);
        let bodies = &view.root.calls[&ToolCallId(CALL.into())].part_bodies;
        assert_eq!(bodies.keys().collect::<Vec<_>>(), expected);
    }

    fn committed(id: &str, message: Message) -> CommittedMessage {
        CommittedMessage {
            id: MessageId(id.into()),
            message: message.into(),
        }
    }

    fn prompted() -> CommittedMessage {
        committed(MESSAGE, Message::user(STEERED_TEXT.into()))
    }

    fn calling() -> CommittedMessage {
        let reply = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(CALL, TOOL, Value::Null)],
            ..Message::default()
        };
        committed(CALLING, reply)
    }

    fn answered() -> CommittedMessage {
        let results = Message {
            content: vec![ContentBlock::tool_result(CALL, OUTPUT_LINE, false)],
            ..Message::default()
        };
        committed(ANSWERED, results)
    }

    /// A prompt whose call has its result in the transcript.
    fn call_round() -> [CommittedMessage; 3] {
        [prompted(), calling(), answered()]
    }

    fn rewound(through: Option<&str>) -> SessionEvent {
        SessionEvent::HistoryReset {
            keep_through: through.map(|id| MessageId(id.into())),
            messages: Vec::new(),
        }
    }

    fn rewritten(messages: Vec<CommittedMessage>) -> SessionEvent {
        SessionEvent::HistoryReset {
            keep_through: None,
            messages,
        }
    }

    #[test_case(rewritten(vec![committed(SUMMARY, Message::user(OUTPUT_LINE.into()))]), false ; "compacted_away")]
    #[test_case(rewritten(call_round().into()), true ; "kept_by_a_compaction")]
    #[test_case(rewound(Some(MESSAGE)), false ; "rewound_past_it")]
    #[test_case(rewound(Some(ANSWERED)), true ; "rewound_to_after_it")]
    #[test_case(rewound(None), false ; "rewound_to_empty")]
    fn a_reset_drops_the_settled_calls_it_cut(reset: SessionEvent, kept: bool) {
        let ended = {
            let SessionEvent::ToolCall { call } = listing(&[PART]) else {
                unreachable!("`listing` builds a tool call");
            };
            SessionEvent::ToolCall {
                call: ToolCall {
                    backgrounded: false,
                    ..call
                },
            }
        };
        for origin in [None, Some(child())] {
            let log = [listing(&[PART]), started_part(PART), ended.clone()]
                .into_iter()
                .chain(call_round().map(SessionEvent::MessageCommitted))
                .chain([reset.clone()])
                .map(|event| at(origin.as_ref(), event))
                .collect::<Vec<_>>();
            let view = fold(&log);
            let bodies: Vec<usize> = view
                .thread(origin.as_ref())
                .unwrap()
                .calls
                .values()
                .map(|state| state.part_bodies.len())
                .collect();
            assert_eq!(bodies, vec![1; usize::from(kept)]);
        }
    }

    /// A subagent of one piece of the call, like of a `batch`.
    fn piece(ended: bool) -> SessionEvent {
        let mut opened = opened(None, Some(CALL), ended);
        if let SessionEvent::Subagent { origin, .. } = &mut opened {
            origin.parent_tool_call = ToolCallId(PART.into());
        }
        opened
    }

    fn settled_round() -> Vec<SessionEvent> {
        once(call(ToolStatus::Done))
            .chain(call_round().map(SessionEvent::MessageCommitted))
            .collect()
    }

    /// Each stays for as long as its reason does, and the next reset after
    /// that takes it.
    #[test_case(vec![call(ToolStatus::Running)], vec![call(ToolStatus::Done)] ; "while_it_is_open")]
    #[test_case(vec![listing(&[])], vec![call(ToolStatus::Done)] ; "while_in_the_background")]
    #[test_case(vec![opened(None, None, false)], vec![opened(None, None, true)] ; "while_its_subagent_runs")]
    #[test_case(vec![piece(false)], vec![piece(true)] ; "while_a_subagent_of_a_piece_runs")]
    fn a_reset_keeps_a_call_not_done_with(because: Vec<SessionEvent>, over: Vec<SessionEvent>) {
        let log: Vec<Sequenced> = settled_round()
            .into_iter()
            .chain(because)
            .chain([rewound(None)])
            .map(|event| at(None, event))
            .collect();
        let mut view = fold(&log);
        assert_eq!(view.root.calls.len(), 1);

        for event in over.into_iter().chain([rewound(None)]) {
            view.apply(&at(None, event));
        }
        assert!(view.root.calls.is_empty(), "{:?}", view.root.calls);
    }

    /// The reset came between the result and the message that commits it.
    #[test]
    fn a_reset_keeps_a_call_whose_result_is_not_committed() {
        let mut view = fold(&[
            at(None, SessionEvent::MessageCommitted(calling())),
            at(None, call(ToolStatus::Done)),
            at(None, rewound(None)),
        ]);
        assert_eq!(view.root.calls.len(), 1);
        view.apply(&at(None, rewound(None)));
        assert!(view.root.calls.is_empty(), "{:?}", view.root.calls);
    }

    /// A subagent still running keeps the call it was opened by, so it never
    /// reads as one a plugin opened by chat session id.
    #[test]
    fn a_reset_never_makes_a_calls_subagent_a_plugin_session() {
        let log: Vec<Sequenced> = settled_round()
            .into_iter()
            .chain([opened(Some(PLUGIN), None, false), rewound(None)])
            .map(|event| at(None, event))
            .collect();
        assert!(!fold(&log).is_plugin_session(&child().child));
    }

    fn forgotten(part: Option<&str>) -> SessionEvent {
        SessionEvent::TaskForgotten {
            call: ToolCallId(CALL.into()),
            part: part.map(str::to_owned),
        }
    }

    fn configured(mode: Mode) -> SessionEvent {
        SessionEvent::Config {
            config: SessionConfig {
                model: MODEL.into(),
                mode,
                thinking: None,
                thinking_picked: false,
                fast: false,
                yolo: false,
                workflow: false,
                context_window: None,
            },
        }
    }

    fn planning(path: &str) -> SessionEvent {
        configured(Mode::Plan {
            path: Some(path.into()),
        })
    }

    fn plan_file(path: Option<&str>, shown: bool) -> SessionEvent {
        SessionEvent::PlanFile {
            path: path.map(PathBuf::from),
            shown,
        }
    }

    fn shell(update: ShellUpdate) -> SessionEvent {
        SessionEvent::Shell {
            id: ShellId(SHELL.into()),
            update,
        }
    }

    fn shell_ran(after: Option<&str>, ended: bool) -> Vec<SessionEvent> {
        let end = ShellEnd {
            status: ToolStatus::Done,
            message: None,
        };
        let started = ShellUpdate::Started {
            command: COMMAND_LINE.into(),
            hide_from_model: false,
            after: after.map(|id| MessageId(id.into())),
        };
        let printed =
            [OUTPUT_LINE, LAST_LINE].map(|text| ShellUpdate::Output { delta: text.into() });
        once(started)
            .chain(printed)
            .chain(ended.then_some(ShellUpdate::Ended(end)))
            .map(shell)
            .collect()
    }

    fn rules() -> SessionEvent {
        SessionEvent::PermissionRules(PermissionRules {
            rules: vec![PermissionRule {
                layer: RuleLayer::Global,
                tool: TOOL.into(),
                scope: None,
                effect: RuleEffect::Deny,
            }],
            project_read_only: false,
            error: None,
        })
    }

    fn quota() -> SessionEvent {
        SessionEvent::Quota {
            providers: vec![ProviderQuota {
                provider: PLUGIN.into(),
                provider_name: None,
                state: QuotaState::Loading,
            }],
        }
    }

    fn drafted(text: &str, writers: Option<DraftWriters>) -> SessionEvent {
        SessionEvent::Draft {
            text: text.into(),
            writers,
        }
    }

    /// The subagent of a piece, like of a `batch`, is a task of its own.
    #[test_case(opened(None, None, true), None, 0 ; "its_own")]
    #[test_case(piece(true), None, 1 ; "of_a_piece")]
    #[test_case(opened(None, None, true), Some(PART), 1 ; "only_a_part_forgotten")]
    fn a_forgotten_task_takes_its_subagent_along(
        subagent: SessionEvent,
        part: Option<&str>,
        left: usize,
    ) {
        let view = fold(&[
            at(None, call(ToolStatus::Done)),
            at(None, subagent),
            at(Some(&child()), usage(spent(CHILD_INPUT))),
            at(None, forgotten(part)),
        ]);
        assert_eq!(view.subagents.len(), left);
        assert_eq!(view.children.len(), left);
    }

    /// A reset drops the call, and its late report brings the row back but not
    /// the task. Two clients may forget one task, and only the first changes
    /// anything.
    #[test_case(None, None => true ; "the_call")]
    #[test_case(None, Some(PART) => true ; "a_part_of_a_forgotten_call")]
    #[test_case(Some(PART), Some(PART) => true ; "the_part")]
    #[test_case(Some(PART), Some(OTHER_PART) => false ; "another_part")]
    #[test_case(Some(PART), None => false ; "the_call_of_a_forgotten_part")]
    fn a_forgotten_task_stays_forgotten(part: Option<&str>, asked: Option<&str>) -> bool {
        let mut view = fold(&[
            at(None, call(ToolStatus::Done)),
            at(None, forgotten(part)),
            at(None, rewound(None)),
            at(None, listing(&[PART, OTHER_PART])),
        ]);
        let before = view.clone();
        view.apply(&at(None, forgotten(part)));
        assert_eq!(view, before);
        view.is_forgotten(&ToolCallId(CALL.into()), asked)
    }

    /// `true` for a file that was shown.
    #[test_case(vec![planning(PLAN)], Some((PLAN, false)) ; "named_by_the_mode")]
    #[test_case(vec![planning(PLAN), configured(Mode::Build)], Some((PLAN, false)) ; "outlives_plan_mode")]
    #[test_case(vec![plan_file(Some(PLAN), true), planning(PLAN)], Some((PLAN, true)) ; "planning_on_in_the_same_file")]
    #[test_case(vec![plan_file(Some(PLAN), true), planning(OTHER_PLAN)], Some((OTHER_PLAN, false)) ; "planning_in_another_file")]
    #[test_case(vec![planning(PLAN), plan_file(Some(PLAN), true)], Some((PLAN, true)) ; "shown_while_planning")]
    #[test_case(vec![planning(PLAN), plan_file(Some(OTHER_PLAN), true)], Some((PLAN, false)) ; "the_mode_leads")]
    #[test_case(vec![plan_file(Some(PLAN), true), plan_file(None, false)], None ; "implemented")]
    fn the_plan_file_is_the_one_plan_mode_names(
        events: Vec<SessionEvent>,
        expected: Option<(&str, bool)>,
    ) {
        let events: Vec<_> = events.into_iter().map(|event| at(None, event)).collect();
        let expected = expected.map(|(path, shown)| PlanFile {
            path: path.into(),
            shown,
        });
        assert_eq!(fold(&events).plan_file, expected);
    }

    #[test_case(vec![plan_file(Some(PLAN), false)], true ; "the_same_file")]
    #[test_case(vec![planning(PLAN)], true ; "planning_on_in_it")]
    #[test_case(vec![planning(OTHER_PLAN)], false ; "planning_in_another_file")]
    #[test_case(vec![plan_file(Some(OTHER_PLAN), true)], false ; "another_file")]
    #[test_case(vec![plan_file(None, false)], false ; "implemented")]
    fn an_offer_goes_with_its_file(then: Vec<SessionEvent>, stands: bool) {
        let offer = PlanOffer::Open { text: PLAN.into() };
        let told = offer.clone();
        let mut events = vec![
            plan_file(Some(PLAN), true),
            SessionEvent::PlanOffer { offer: told },
        ];
        events.extend(then);
        let events: Vec<_> = events.into_iter().map(|event| at(None, event)).collect();
        let left = if stands { offer } else { PlanOffer::Closed };
        assert_eq!(fold(&events).plan_offer, left);
    }

    /// No run holds it, so what ends a run's calls leaves it.
    #[test_case(run_ended() ; "run_ended")]
    #[test_case(retry() ; "retry")]
    fn a_shell_command_outlives_the_run_beside_it(ending: SessionEvent) {
        let events: Vec<_> = shell_ran(None, false)
            .into_iter()
            .chain([
                ending,
                shell(ShellUpdate::Output {
                    delta: NEW_LINE.into(),
                }),
            ])
            .map(|event| at(None, event))
            .collect();
        let view = fold(&events);
        let [run] = view.shells.as_slice() else {
            panic!("one command ran: {:?}", view.shells);
        };
        assert_eq!(run.output, [OUTPUT_LINE, LAST_LINE, NEW_LINE].concat());
        assert_eq!(run.ended, None);
    }

    /// An ended command goes with the place it ran at, one that runs stays.
    #[test_case(None, true, rewound(Some(MESSAGE)) => 1 ; "ahead_of_a_message_that_stays")]
    #[test_case(None, true, rewound(None) => 0 ; "ahead_of_a_message_that_went")]
    #[test_case(Some(MESSAGE), true, rewound(Some(MESSAGE)) => 1 ; "behind_the_last_that_stays")]
    #[test_case(Some(ANSWERED), true, rewound(Some(MESSAGE)) => 0 ; "behind_one_that_went")]
    #[test_case(Some(ANSWERED), true, rewritten(call_round().into()) => 1 ; "behind_one_a_compaction_keeps")]
    #[test_case(Some(ANSWERED), true, rewritten(vec![prompted()]) => 0 ; "behind_one_a_compaction_drops")]
    #[test_case(Some(ANSWERED), false, rewound(None) => 1 ; "still_running")]
    fn a_reset_drops_the_ended_shell_commands_it_cut(
        after: Option<&str>,
        ended: bool,
        reset: SessionEvent,
    ) -> usize {
        let events: Vec<_> = call_round()
            .map(SessionEvent::MessageCommitted)
            .into_iter()
            .chain(shell_ran(after, ended))
            .chain([reset])
            .map(|event| at(None, event))
            .collect();
        fold(&events).shells.len()
    }

    /// They are the user's, not the history's.
    #[test]
    fn a_rewind_leaves_the_quota_and_the_rules() {
        let mut view = fold(&[quota(), rules()].map(|event| at(None, event)));
        let before = view.clone();
        assert!(before.permission_rules.is_some() && !before.quota.is_empty());
        view.apply(&at(None, rewound(None)));
        assert_eq!(view, before);
    }

    #[test_case(STEERED_TEXT, Some(DraftWriters::Agent) => Some(DraftWriters::Agent) ; "a_plugins")]
    #[test_case(STEERED_TEXT, None => None ; "the_users")]
    #[test_case("", Some(DraftWriters::Agent) => None ; "empty")]
    fn a_draft_replaces_the_writers_of_the_last(
        text: &str,
        writers: Option<DraftWriters>,
    ) -> Option<DraftWriters> {
        let last = drafted(OUTPUT_LINE, Some(DraftWriters::Unvouched));
        fold(&[at(None, last), at(None, drafted(text, writers))]).draft_writers
    }

    #[test]
    fn totals_are_the_last_value_of_each_session() {
        let child = child();
        let mut view = fold(&[
            at(None, usage(spent(ROOT_INPUT))),
            at(Some(&child), usage(spent(CHILD_INPUT))),
        ]);
        assert_eq!(view.root.totals, spent(ROOT_INPUT));
        assert_eq!(view.children[&child.child].totals, spent(CHILD_INPUT));
        view.apply(&at(
            None,
            SessionEvent::SessionEnded {
                reason: EndReason::Closed,
                failure: None,
                totals: spent(FINAL_INPUT),
            },
        ));
        assert_eq!(view.root.totals, spent(FINAL_INPUT));
    }

    fn queued(id: &str) -> QueueItem {
        QueueItem {
            id: QueueItemId(id.into()),
            by: None,
            work: QueuedWork::Compact { instructions: None },
            steer: false,
        }
    }

    #[test]
    fn a_dropped_item_leaves_the_queue() {
        let view = fold(&[
            at(
                None,
                SessionEvent::Queue {
                    items: vec![queued(ITEM), queued(OTHER_ITEM)],
                },
            ),
            at(
                None,
                SessionEvent::ItemDropped {
                    item: QueueItemId(ITEM.into()),
                    reason: DropReason::Removed,
                },
            ),
        ]);
        assert_eq!(view.queue, [queued(OTHER_ITEM)]);
    }

    fn started(cause: RunCause) -> SessionEvent {
        SessionEvent::RunStarted {
            run: RunId(RUN.into()),
            cause,
        }
    }

    fn steered(item: &str) -> SessionEvent {
        SessionEvent::Steered {
            kind: SteerKind::Interrupted,
            text: STEERED_TEXT.into(),
            item: Some(QueueItemId(item.into())),
        }
    }

    fn told(item: &str) -> SessionEvent {
        SessionEvent::MessageCommitted(committed(item, Message::user(STEERED_TEXT.into())))
    }

    fn compacting() -> RunCause {
        RunCause::Compact {
            item: QueueItemId(ITEM.into()),
        }
    }

    #[test_case(vec![started(prompt_of(&[ITEM]))], told(ITEM) ; "a_prompt")]
    #[test_case(vec![started(RunCause::Wake), steered(ITEM)], told(ITEM) ; "a_steer")]
    #[test_case(vec![started(prompt_of(&[ITEM]))], run_ended() ; "a_prompt_that_was_never_told")]
    #[test_case(vec![started(compacting())], run_ended() ; "a_compaction")]
    fn an_item_is_queued_until_its_message_is_told(runs: Vec<SessionEvent>, end: SessionEvent) {
        let items = vec![queued(ITEM), queued(OTHER_ITEM)];
        let mut view = SessionView::default();
        let queue = SessionEvent::Queue {
            items: items.clone(),
        };
        for event in once(queue).chain(runs) {
            view.apply(&at(None, event));
            assert_eq!(view.queue, items);
        }

        view.apply(&at(None, end));

        assert_eq!(view.queue, [queued(OTHER_ITEM)]);
    }

    fn prompt_of(items: &[&str]) -> RunCause {
        RunCause::Prompt {
            items: items
                .iter()
                .map(|item| QueueItemId((*item).into()))
                .collect(),
        }
    }

    #[test_case(prompt_of(&[OTHER_ITEM]), prompt_of(&[OTHER_ITEM, ITEM]) ; "of_a_prompt")]
    #[test_case(RunCause::Wake, prompt_of(&[ITEM]) ; "woken_by_a_result")]
    fn a_steered_item_joins_the_run_in_flight(cause: RunCause, joined: RunCause) {
        let view = fold(&[
            at(
                None,
                SessionEvent::Queue {
                    items: vec![queued(ITEM)],
                },
            ),
            at(None, started(cause)),
            at(None, steered(ITEM)),
        ]);
        assert_eq!(view.queue, [queued(ITEM)]);
        assert_eq!(view.root.runs[0].cause, joined);
    }

    fn committed_id(event: &Sequenced) -> Option<&MessageId> {
        match &event.event {
            SessionEvent::MessageCommitted(committed) => Some(&committed.id),
            _ => None,
        }
    }

    fn woke_from_background(_log: &[Sequenced], view: &SessionView) {
        assert!(view.root.runs.iter().any(|run| run.cause == RunCause::Wake));
    }

    fn subagent_stays_out_of_root(log: &[Sequenced], view: &SessionView) {
        let child_messages: HashSet<&MessageId> = log
            .iter()
            .filter(|event| event.origin.is_some())
            .filter_map(committed_id)
            .collect();
        assert!(!child_messages.is_empty());
        assert!(
            view.root
                .transcript
                .iter()
                .all(|message| !child_messages.contains(&message.id))
        );
        assert!(!view.subagents.is_empty());
        for (child, subagent) in &view.subagents {
            assert!(subagent.ended.is_some());
            let thread = view.thread(Some(&subagent.origin)).unwrap();
            assert!(!thread.transcript.is_empty(), "{child} has no transcript");
            assert!(!thread.runs.is_empty(), "{child} has no run");
        }
    }

    fn retry_drops_streamed_chunks(log: &[Sequenced], _view: &SessionView) {
        let retry = log
            .iter()
            .position(|event| matches!(event.event, SessionEvent::Retry { .. }))
            .unwrap();
        let origin = log[retry].origin.as_ref();
        let streaming = |view: SessionView| view.thread(origin).unwrap().streaming.len();
        assert_ne!(streaming(fold(&log[..retry])), 0);
        assert_eq!(streaming(fold(&log[..=retry])), 0);
    }

    fn cancel_commits_what_streamed(log: &[Sequenced], view: &SessionView) {
        let last_end = view.root.runs.last().and_then(|run| run.ended.as_ref());
        assert!(matches!(
            last_end.map(|end| &end.outcome),
            Some(RunOutcome::Done {
                reason: DoneReason::Cancelled,
                ..
            })
        ));
        let committed: HashSet<&MessageId> = view
            .root
            .transcript
            .iter()
            .map(|message| &message.id)
            .collect();
        let streamed = log
            .iter()
            .filter(|event| event.origin.is_none())
            .filter_map(|event| match &event.event {
                SessionEvent::MessageChunk { message, .. } => Some(message),
                _ => None,
            });
        for message in streamed {
            assert!(committed.contains(message), "{message} was never committed");
        }
    }

    /// Only a run can wait on an ask, so a drain never waits for one outside a run.
    #[test_case(false, LiveState::Idle ; "outside_a_run")]
    #[test_case(true, LiveState::RequiresAction ; "while_a_run_waits")]
    fn an_ask_requires_action_only_while_a_run_waits_on_it(running: bool, state: LiveState) {
        let started = SessionEvent::RunStarted {
            run: RunId(RUN.into()),
            cause: RunCause::Prompt {
                items: vec![QueueItemId(ITEM.into())],
            },
        };
        let raised = SessionEvent::Ask {
            id: AskId(ASK.into()),
            ask: Ask::Question {
                questions: Vec::new(),
                tool_call: None,
            },
        };
        let log: Vec<_> = running
            .then_some(started)
            .into_iter()
            .chain([raised])
            .map(|event| at(None, event))
            .collect();
        assert_eq!(fold(&log).state(), state);
    }

    /// A subagent has a run of its own, which reads no result of the root.
    #[test_case(None, false ; "of_the_root")]
    #[test_case(Some(child()), true ; "of_a_subagent")]
    fn a_wake_is_due_until_the_root_runs(runs: Option<Origin>, is_due: bool) {
        let told = SessionEvent::Background {
            tasks: Vec::new(),
            wakes: true,
        };
        let started = SessionEvent::RunStarted {
            run: RunId(RUN.into()),
            cause: RunCause::Wake,
        };
        assert!(fold(&[at(None, told.clone())]).wakes);
        let view = fold(&[at(None, told), at(runs.as_ref(), started)]);
        assert_eq!(view.wakes, is_due);
    }

    #[test_case(false, LiveState::Running ; "running")]
    #[test_case(true, LiveState::Idle ; "ended")]
    fn a_shell_command_is_work(ended: bool, state: LiveState) {
        let events = shell_ran(None, ended).into_iter();
        let events: Vec<_> = events.map(|event| at(None, event)).collect();
        assert_eq!(fold(&events).state(), state);
    }

    #[test_case(Fixture::BackgroundWake, woke_from_background ; "background_wake")]
    #[test_case(Fixture::Subagent, subagent_stays_out_of_root ; "subagent")]
    #[test_case(Fixture::RetryMidStream, retry_drops_streamed_chunks ; "retry_mid_stream")]
    #[test_case(Fixture::Cancel, cancel_commits_what_streamed ; "cancel")]
    fn fixture_folds_to_settled_view(fixture: Fixture, check: fn(&[Sequenced], &SessionView)) {
        let log = load(fixture);
        let view = fold(&log);
        assert_eq!(view.state(), LiveState::Idle);
        for thread in [&view.root].into_iter().chain(view.children.values()) {
            assert!(thread.streaming.is_empty());
            assert!(thread.runs.iter().all(|run| run.ended.is_some()));
            assert!(thread.calls.values().all(|state| !matches!(
                state.call.status,
                ToolStatus::Pending | ToolStatus::Running
            )));
        }
        check(&log, &view);
    }

    fn body_line(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn titled() -> FloatConfig {
        FloatConfig {
            title: TITLED.into(),
            ..FloatConfig::default()
        }
    }

    /// Told along with [`titled`].
    fn bound() -> Vec<UiBinding> {
        vec![UiBinding {
            key: CLAIMED.into(),
            normal: false,
            desc: TITLED.into(),
        }]
    }

    fn window(win: &str) -> OpenWindow {
        OpenWindow {
            win: WinId(win.into()),
            to: Some(SubscriptionId(CLIENT.into())),
            focus: false,
            keys: vec![CLAIMED.into()],
            bound: Vec::new(),
            config: FloatConfig::default(),
            lines: vec![body_line(COMMAND_LINE), body_line(OUTPUT_LINE)],
            cursor: None,
        }
    }

    fn window_opened(win: &str) -> UiEvent {
        let window = window(win);
        UiEvent::Open {
            win: window.win,
            to: window.to,
            focus: window.focus,
            keys: window.keys,
            bound: window.bound,
            config: window.config,
            lines: window.lines,
            cursor: window.cursor,
        }
    }

    fn window_changed(
        config: Option<FloatConfig>,
        body: Option<ToolBodyPatch>,
        cursor: Option<u32>,
    ) -> UiEvent {
        UiEvent::Change {
            win: WinId(WINDOW.into()),
            bound: config.is_some().then(bound),
            config,
            body,
            cursor,
        }
    }

    fn window_closed(win: &str) -> UiEvent {
        UiEvent::Close {
            win: WinId(win.into()),
        }
    }

    /// What becomes of [`window`] in single steps, each a change of its own.
    fn window_steps() -> [UiEvent; 4] {
        let appended = ToolBodyPatch::Append {
            lines: vec![body_line(LAST_LINE)],
        };
        let spliced = ToolBodyPatch::Splice {
            head: 0,
            start: 1,
            end: 2,
            lines: vec![body_line(NEW_LINE)],
        };
        [
            window_changed(None, Some(appended), Some(0)),
            window_changed(Some(titled()), None, None),
            window_changed(None, Some(spliced), None),
            window_changed(None, None, Some(2)),
        ]
    }

    /// [`window`] behind all of [`window_steps`].
    fn window_changed_last() -> OpenWindow {
        OpenWindow {
            bound: bound(),
            config: titled(),
            lines: [COMMAND_LINE, NEW_LINE, LAST_LINE].map(body_line).into(),
            cursor: Some(2),
            ..window(WINDOW)
        }
    }

    fn told_ui(events: impl IntoIterator<Item = UiEvent>) -> Vec<Sequenced> {
        let events = events.into_iter().zip(1..);
        events
            .map(|(event, seq)| Sequenced {
                seq: Seq(seq),
                ..at(None, SessionEvent::Ui(event))
            })
            .collect()
    }

    #[test]
    fn a_window_changes_alone_and_goes_as_it_closes() {
        let flash = UiEvent::Flash {
            to: None,
            text: TITLED.into(),
        };
        let mut log = vec![window_opened(WINDOW), flash, window_opened(OTHER_WINDOW)];
        log.extend(window_steps());
        let view = fold(&told_ui(log.clone()));
        assert_eq!(view.ui, [window_changed_last(), window(OTHER_WINDOW)]);

        // A change that crossed the close brings nothing back.
        log.push(window_closed(WINDOW));
        log.extend(window_steps());
        let view = fold(&told_ui(log.clone()));
        assert_eq!(view.ui, [window(OTHER_WINDOW)]);

        log.push(window_closed(OTHER_WINDOW));
        assert_eq!(fold(&told_ui(log)), SessionView::default());
    }

    #[test]
    fn a_change_in_pieces_equals_one_of_the_whole() {
        let OpenWindow {
            config,
            lines,
            cursor,
            ..
        } = window_changed_last();
        let whole = ToolBodyPatch::Replace { head: 0, lines };
        let whole = window_changed(Some(config), Some(whole), cursor);
        let in_pieces = [window_opened(WINDOW)].into_iter().chain(window_steps());
        assert_eq!(
            fold(&told_ui(in_pieces)),
            fold(&told_ui([window_opened(WINDOW), whole]))
        );
    }

    fn row(key: &str) -> PickRow {
        PickRow {
            id: RowId {
                key: key.into(),
                nth: 0,
            },
            label: key.into(),
            icon: Vec::new(),
            detail: Vec::new(),
            elastic: None,
            section: None,
            section_detail: Vec::new(),
            depth: 0,
            locked: None,
            confirm: Vec::new(),
        }
    }

    fn list_of(keys: &[&str]) -> PickList {
        PickList {
            title: TITLED.into(),
            notice: OUTPUT_LINE.into(),
            cursor: Some(row(COMMAND_LINE).id),
            rows: keys.iter().map(|key| row(key)).collect(),
            ..PickList::default()
        }
    }

    fn pick(win: &str, list: PickList) -> OpenPick {
        OpenPick {
            win: WinId(win.into()),
            to: Some(SubscriptionId(CLIENT.into())),
            list,
        }
    }

    fn pick_opened(win: &str, list: PickList) -> UiEvent {
        let OpenPick { win, to, list } = pick(win, list);
        UiEvent::Pick { win, to, list }
    }

    fn pick_changed(patch: PickPatch) -> UiEvent {
        UiEvent::PickChange {
            win: WinId(PICK.into()),
            patch,
        }
    }

    fn rows_changed(start: u32, end: u32, keys: &[&str]) -> UiEvent {
        pick_changed(PickPatch {
            rows: Some(RowSplice {
                start,
                end,
                rows: keys.iter().map(|key| row(key)).collect(),
            }),
            ..PickPatch::default()
        })
    }

    /// What a patch leaves out stays as it is, and it reaches no other list.
    #[test_case(rows_changed(1, 1, &[NEW_LINE]), list_of(&[COMMAND_LINE, NEW_LINE, LAST_LINE]) ; "a_row_more")]
    #[test_case(rows_changed(0, 1, &[]), list_of(&[LAST_LINE]) ; "a_row_less")]
    #[test_case(
        pick_changed(PickPatch { notice: Some(String::new()), ..PickPatch::default() }),
        PickList { notice: String::new(), ..list_of(&[COMMAND_LINE, LAST_LINE]) }
        ; "no_notice_any_more"
    )]
    #[test_case(
        pick_changed(PickPatch { cursor: Some(row(LAST_LINE).id), ..PickPatch::default() }),
        PickList { cursor: Some(row(LAST_LINE).id), ..list_of(&[COMMAND_LINE, LAST_LINE]) }
        ; "another_cursor"
    )]
    fn a_list_changes_alone_and_goes_as_it_closes(change: UiEvent, changed: PickList) {
        let list = || list_of(&[COMMAND_LINE, LAST_LINE]);
        let mut log = vec![
            pick_opened(PICK, list()),
            pick_opened(OTHER_PICK, list()),
            change,
        ];
        let view = fold(&told_ui(log.clone()));
        assert_eq!(view.picks, [pick(PICK, changed), pick(OTHER_PICK, list())]);

        log.push(window_closed(PICK));
        let view = fold(&told_ui(log));
        assert_eq!(view.picks, [pick(OTHER_PICK, list())]);
    }

    fn asked() -> PendingCall {
        PendingCall {
            call: UiCallId(UI_CALL.into()),
            to: SubscriptionId(CLIENT.into()),
            ask: UiAsk::ShowTask { task: CALL.into() },
        }
    }

    fn call_asked() -> UiEvent {
        let PendingCall { call, to, ask } = asked();
        UiEvent::Call { call, to, ask }
    }

    fn hinted(hint: &str) -> UiLists {
        UiLists {
            hints: vec![(hint.into(), CLAIMED.into())],
            ..UiLists::default()
        }
    }

    #[test]
    fn a_call_waits_until_it_is_over() {
        let over = UiEvent::CallOver {
            call: asked().call,
            failed: None,
        };
        let view = fold(&told_ui([call_asked()]));
        assert_eq!(view.ui_calls, [asked()]);
        let view = fold(&told_ui([call_asked(), over]));
        assert_eq!(view, SessionView::default());
    }

    #[test]
    fn the_last_lists_are_all_there_is() {
        let told = [hinted(TITLED), hinted(PLUGIN)].map(UiEvent::Lists);
        assert_eq!(fold(&told_ui(told)).ui_lists, hinted(PLUGIN));
    }

    #[test]
    fn nothing_of_a_plugin_outlives_its_session() {
        let mut log = told_ui([
            window_opened(WINDOW),
            pick_opened(PICK, list_of(&[LAST_LINE])),
            call_asked(),
            UiEvent::Lists(hinted(TITLED)),
        ]);
        let open = fold(&log);
        assert_eq!((open.ui.len(), open.picks.len()), (1, 1));
        log.push(at(
            None,
            SessionEvent::SessionEnded {
                reason: EndReason::Closed,
                failure: None,
                totals: SessionTotals::default(),
            },
        ));
        assert_eq!(fold(&log), SessionView::default());
    }

    #[test]
    fn a_window_changes_no_state_of_the_session() {
        let view = fold(&told_ui([window_opened(WINDOW)]));
        assert_eq!(view.state(), LiveState::Idle);
        let without = SessionView {
            ui: Vec::new(),
            ..view
        };
        assert_eq!(without, SessionView::default());
    }

    #[test]
    fn resuming_among_windows_equals_staying_connected() {
        let mut log = vec![window_opened(WINDOW), window_opened(OTHER_WINDOW)];
        log.extend(window_steps());
        log.push(window_closed(OTHER_WINDOW));
        let log = told_ui(log);
        for cut in 1..log.len() {
            let (stayed, resumed) = stayed_and_resumed(&log, cut);
            assert_eq!(stayed, fold(&log), "connected through {cut}");
            assert_eq!(resumed, fold(&log), "resumed behind {cut}");
        }
    }

    fn info() -> SessionInfo {
        SessionInfo {
            id: SessionId(SESSION.into()),
            cwd: PathBuf::from(CWD),
            history_cwd: None,
            host: HostInfo::default(),
        }
    }

    fn request(resume: Option<ResumePoint>) -> SubscribeRequest {
        SubscribeRequest {
            session: info().id,
            subscriber: Subscriber {
                asks: AskKinds::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            },
            resume,
            rebind: None,
        }
    }

    /// Folds what the stream already holds, which is all of it: the fake
    /// host sends synchronously.
    fn drain(view: &mut SessionView, mut events: EventStream) {
        while let Some(Some(event)) = events.next().now_or_never() {
            view.apply(&event);
        }
    }

    /// One subscriber stays connected while `log[cut..]` is pushed, another
    /// drops right after its catch-up and resumes from its `ReplayComplete`.
    fn stayed_and_resumed(log: &[Sequenced], cut: usize) -> (SessionView, SessionView) {
        let (before, after) = log.split_at(cut);
        let host = FakeHost::new(info(), before.to_vec());
        block_on(async {
            let stayed = host.subscribe(request(None)).await.unwrap();
            let Subscription {
                epoch, mut events, ..
            } = host.subscribe(request(None)).await.unwrap();
            let mut resumed = SessionView::default();
            let seq = loop {
                let event = events.next().await.unwrap();
                resumed.apply(&event);
                if matches!(event.event, SessionEvent::ReplayComplete) {
                    break event.seq;
                }
            };
            drop(events);
            after.iter().cloned().for_each(|event| host.push(event));
            let replayed = host
                .subscribe(request(Some(ResumePoint { epoch, seq })))
                .await
                .unwrap();
            drain(&mut resumed, replayed.events);
            let mut connected = SessionView::default();
            drain(&mut connected, stayed.events);
            (connected, resumed)
        })
    }

    #[test_case(Fixture::BackgroundWake ; "background_wake")]
    #[test_case(Fixture::Subagent ; "subagent")]
    #[test_case(Fixture::RetryMidStream ; "retry_mid_stream")]
    #[test_case(Fixture::Cancel ; "cancel")]
    fn resuming_at_any_seq_equals_staying_connected(fixture: Fixture) {
        let log = load(fixture);
        let folded = fold(&log);
        assert_eq!(fold(&log), folded);
        for cut in (1..log.len()).filter(|&cut| log[cut].seq > log[cut - 1].seq) {
            let (stayed, resumed) = stayed_and_resumed(&log, cut);
            let seq = log[cut - 1].seq;
            assert_eq!(stayed, folded, "connected through seq {seq}");
            assert_eq!(resumed, folded, "resumed at seq {seq}");
        }
    }
}
