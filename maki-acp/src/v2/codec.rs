//! `SessionEvent` to ACP v2 `session/update` and back, one [`Encoder`] per
//! connection and root session. The encoder reads the connection's
//! `SessionView`, so what it restates (the session state, the config) is the
//! fold's (decision 11), never a copy of its own.
//!
//! A peer that advertises [`EVENTS_CAPABILITY`] gets every event, losslessly:
//! - An event v2 has updates for goes as those updates, filled as a plain
//!   peer gets them, with the event in the `_meta` of the last one. What the
//!   standard fields carry exactly (a chunk's text and message id) is left
//!   out of the `_meta`, see `carried`. A call's upsert keeps the event
//!   under [`CALL_KEY`] and a body patch under [`BODY_KEY`], since a later
//!   upsert's `_meta` patches the stored one key by key.
//!   What v2 has no field for, like a call's styled header, when it moved
//!   or the plugin that owns a subagent, is in that event alone.
//! - Any other event goes as a `_sh.maki/<type>` update holding its fields,
//!   like the `PartBody` of a moved call, which v2 has no parts for.
//! - The notification's `_meta` holds the event's `seq`, `by` and `origin`.
//!   A descendant's events go to its own session id, and each names its
//!   origin, so a decoder that never saw the `Subagent` still places it.
//!
//! A plain peer gets the standard updates alone, plus what v2 says through
//! state it never sees: the session state around asks, the usage gauge, the
//! messages a subagent was sent and answered with, the images a call returned,
//! and the transcript a `HistoryReset` leaves. A maki peer has a call's images
//! in the events.
//!
//! An ask is answered through a request, which a plain peer gets in place
//! of the event. The frontend puts each [`Wire::Ask`] to a client that can
//! answer its kind, and withdraws it on [`Wire::CancelAsk`] with
//! `$/cancel_request`.
//!
//! What a client may do to what it is told, like cancel a call or fork at a
//! message, is advertised per entity, and only as far as the host's
//! [`Abilities`] reach.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::iter::once;
use std::mem;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;

use agent_client_protocol_schema::MaybeUndefined;
use agent_client_protocol_schema::v2::{
    AbsolutePath, AgentMessage, AgentThought, AvailableCommand, AvailableCommandInput,
    AvailableCommandsUpdate, BackgroundTerminal, BackgroundToolCall, BackgroundWork,
    Command as AcpCommand, CompactionStatus, CompactionUpdate, ConfigOptionUpdate, ContentBlock,
    ContentChunk, Cost, CumulativeUsage, CursorAnchor, CursorAnchorPosition, CursorCapabilities,
    CursorForkCapabilities, CursorMessageAnchor, CursorUpdate, Diff, DiffChange, DiffFileType,
    Error as AcpError, ErrorStopReason, IdleStateUpdate, ImageContent, Meta, Notice,
    NoticeSeverity, OtherSessionUpdate, PlanEntry as AcpPlanEntry, PlanEntryPriority,
    PlanEntryStatus, PlanItems, PlanUpdate, PlanUpdateContent, ReplayComplete,
    RequiresActionStateUpdate, RunningStateUpdate, SessionCancelCapabilities, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigSelectOption, SessionId as AcpSessionId,
    SessionInfoUpdate, SessionMessage, SessionUpdate, StateUpdate, StopReason as AcpStopReason,
    SubagentSessionCapabilities, SubagentUpdate, Terminal, TerminalCancelCapabilities,
    TerminalCapabilities, TerminalExitStatus, TerminalOutput, TerminalOutputChunk, TerminalUpdate,
    TextCommandInput, TokenUsage as AcpTokenUsage, ToolCallCancelCapabilities,
    ToolCallCapabilities, ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate,
    ToolKind, UpdateSessionNotification, Usage as AcpUsage, UsageUpdate, UserMessage,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use maki_agent::tools::ToolRegistry;
use maki_protocol::{
    Ask, AskId, CallBody, ChunkKind, CommandInfo, CommittedMessage, CompactionStage, Cursor,
    CursorSide, DoneReason, FailureKind, HostInfo, MessageId, ModelInfo, Origin, PendingAsk,
    PermissionAsk, PlanEntry, PlanPriority, PlanStatus, RunOutcome, Seq, Sequenced, SessionConfig,
    SessionEvent, SessionId, SessionTotals, SessionView, StyledLine, SubagentEnd, SubagentStatus,
    SubscriptionId, ThreadView, TokenUsage, ToolBodyPatch, ToolCall, ToolCallId, ToolOutput,
    ToolStatus, feature,
};
use maki_providers::{ContentBlock as MsgBlock, Message, Role};
use serde_json::{Map, Value};
use similar::Algorithm;
use similar::udiff::unified_diff;
use thiserror::Error;
use tracing::warn;

use crate::connection::INTERNAL_ERROR;
use crate::methods::{MODE_BUILD, MODE_PLAN, MODEL_CONFIG_ID, mode_id};
use crate::translate::{
    CallResult, FileChange, Picture, as_streamed, call_results, carried_images, fenced,
    file_change, input_spot, output_text, written_path,
};
use crate::v2::extensions;

/// The capability `_meta` entry of a peer that reads this codec's
/// extensions, valued with the version it reads (decision 1).
pub const EVENTS_CAPABILITY: &str = "sh.maki/events";
pub const EVENTS_VERSION: u64 = 1;
/// Where a standard update carries its event for a maki peer.
pub const EVENT_KEY: &str = "sh.maki/event";
/// Where a call's upsert carries its `ToolCall` event, the call's whole state.
pub const CALL_KEY: &str = "sh.maki/call";
/// Where an update carries its `ToolBody` event, a patch to the call's body.
pub const BODY_KEY: &str = "sh.maki/body";
const SEQ_KEY: &str = "sh.maki/seq";
/// Where a maki peer reads the `LogEpoch` every `seq` it is sent belongs to,
/// in the `_meta` of the answer that opened the session.
pub const EPOCH_KEY: &str = "sh.maki/epoch";
/// The `replayFrom` of a maki peer that resumes after the `{ epoch, seq }`
/// it last read.
pub const SEQ_REPLAY: &str = "_sh.maki/seq";
const BY_KEY: &str = "sh.maki/by";
const ORIGIN_KEY: &str = "sh.maki/origin";
/// The `sessionUpdate` of an event v2 has no update for, before its type,
/// and of a value v2 has no name for.
const EXTENSION_PREFIX: &str = "_sh.maki/";
const TYPE: &str = "type";
const SESSION_ID: &str = "sessionId";
const UPDATE: &str = "update";
const UPDATE_KIND: &str = "sessionUpdate";
const META: &str = "_meta";
const MESSAGE_ID: &str = "messageId";
const CONTENT: &str = "content";
const TEXT: &str = "text";
const MESSAGE_CHUNK: &str = "message_chunk";
const TOOL_CALL: &str = "tool_call";
const TOOL_BODY: &str = "tool_body";
const MESSAGE_FIELD: &str = "message";
const DELTA_FIELD: &str = "delta";
const CHUNK_CARRIED: &[(&str, &[&str])] = &[
    (MESSAGE_FIELD, &[MESSAGE_ID]),
    (DELTA_FIELD, &[CONTENT, TEXT]),
];
/// The session has one todo list, and v2 names each plan.
const PLAN_ID: &str = "todo";
const COMPACTION_PREFIX: &str = "compaction-";
const PROMPT_SUFFIX: &str = "prompt";
const SUMMARY_SUFFIX: &str = "summary";
/// Its output streams to a v2 terminal named by the call's id.
const BASH_TOOL: &str = "bash";
const COMMAND_FIELD: &str = "command";
const TERMINAL_NEWLINE: &str = "\r\n";
const PATCH_CONTEXT: usize = 3;
const DEV_NULL: &str = "/dev/null";
const NEW_FILE_MODE: &str = "new file mode 100644\n";
/// Model pricing is quoted in US dollars.
const CURRENCY: &str = "USD";
/// What a value this build cannot name reads as.
const UNKNOWN: &str = "unknown";
pub const MODE_CONFIG: &str = "mode";
pub const YOLO_CONFIG: &str = "yolo";
const MODEL_NAME: &str = "Model";
const MODE_NAME: &str = "Mode";
const YOLO_NAME: &str = "Yolo";
const MODES: [(&str, &str); 2] = [(MODE_BUILD, "Build"), (MODE_PLAN, "Plan")];
/// A cursor's id is its side and its message: the host cuts at any message,
/// so the cursor needs no state to find again.
const CURSOR_SEPARATOR: char = ':';
const BEFORE: &str = "before";
const AFTER: &str = "after";
/// What a child that failed with no summary says it ended with.
const SUBAGENT_FAILED: &str = "the subagent failed";

/// What the host lets a client do to what it is told, from
/// `HostInfo::features`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Abilities {
    /// Fork at a message, so each gets a cursor.
    pub fork: bool,
    pub cancel_tool: bool,
    pub cancel_subagent: bool,
    /// Prompt a running child with `_sh.maki/subagent/send`. The frontend
    /// clears it for a client that was not offered the extension.
    pub subagent_send: bool,
}

impl Abilities {
    pub fn of(host: &HostInfo) -> Self {
        let has = |key: &str| host.features.contains_key(key);
        Self {
            fork: has(feature::FORK),
            cancel_tool: has(feature::CANCEL_TOOL),
            cancel_subagent: has(feature::CANCEL_SUBAGENT),
            subagent_send: has(feature::SUBAGENT_SEND),
        }
    }
}

/// What the client said it reads, in its capability `_meta`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Peer {
    /// Gets every event, losslessly.
    Maki,
    /// Gets the standard updates, and loses what they cannot say.
    #[default]
    Plain,
}

impl Peer {
    pub fn from_capabilities(meta: Option<&Meta>) -> Self {
        let version = meta
            .and_then(|meta| meta.get(EVENTS_CAPABILITY))
            .and_then(Value::as_u64);
        match version {
            Some(version) if version >= EVENTS_VERSION => Self::Maki,
            _ => Self::Plain,
        }
    }
}

/// The capability `_meta` that tells a peer this side reads and writes the
/// codec's extensions.
pub fn advertised() -> Meta {
    Meta::from_iter([(EVENTS_CAPABILITY.to_owned(), EVENTS_VERSION.into())])
}

#[derive(Debug, Clone, PartialEq)]
pub enum Wire {
    Update(Box<UpdateSessionNotification>),
    /// For the frontend to put to the client, if the client can answer it.
    Ask {
        id: AskId,
        ask: Ask,
        /// The subagent that asked, `None` for the root.
        origin: Option<Origin>,
    },
    /// Another client or the host resolved the ask, so the request the
    /// frontend made for it goes with `$/cancel_request`.
    CancelAsk(AskId),
}

/// What a committed message went to a plain peer as, so a `HistoryReset`
/// that cuts it can blank it.
enum Upserted {
    Nothing,
    User,
    Agent { thought: bool },
}

struct SentMessage {
    id: MessageId,
    upserted: Upserted,
    /// Of the updates it went as, to tell whether a reset changed it.
    digest: u64,
}

impl SentMessage {
    fn new(id: &MessageId, updates: &[SessionUpdate]) -> Self {
        let mut hasher = DefaultHasher::new();
        for update in updates {
            serde_json::to_string(update)
                .unwrap_or_default()
                .hash(&mut hasher);
        }
        Self {
            id: id.clone(),
            upserted: upserted(updates),
            digest: hasher.finish(),
        }
    }
}

/// A call whose images were sent. A moved call has a result of its own once it
/// ended, so its `ended_at` tells that one from its receipt.
type Pictured = (SessionId, ToolCallId, Option<u64>);

pub struct Encoder {
    root: SessionId,
    /// The connection's own, so an ask it answered is not cancelled on it.
    subscription: SubscriptionId,
    peer: Peer,
    /// What relative paths in calls resolve against.
    cwd: PathBuf,
    home: Option<PathBuf>,
    /// Per session, the `seq` of the compaction start still open, which
    /// names the compaction.
    compactions: HashMap<SessionId, Seq>,
    /// Plain peers only: per session, every committed message in order.
    transcripts: HashMap<SessionId, Vec<SentMessage>>,
    /// Plain peers only: the `session_message` ids already sent.
    relayed: HashSet<String>,
    /// Plain peers only.
    pictured: HashSet<Pictured>,
    /// The root's cursors the client holds, so a reset withdraws those it
    /// cut.
    cursors: Vec<Cursor>,
    /// The moved `bash` calls last listed as background terminals, so one
    /// that leaves the list is told exited first, as v2 asks.
    terminals: Vec<ToolCallId>,
    abilities: Abilities,
}

impl Encoder {
    pub fn new(
        root: SessionId,
        subscription: SubscriptionId,
        peer: Peer,
        cwd: PathBuf,
        home: Option<PathBuf>,
        abilities: Abilities,
    ) -> Self {
        Self {
            root,
            subscription,
            peer,
            cwd,
            home,
            compactions: HashMap::new(),
            transcripts: HashMap::new(),
            relayed: HashSet::new(),
            pictured: HashSet::new(),
            cursors: Vec::new(),
            terminals: Vec::new(),
            abilities,
        }
    }

    /// `view` is the connection's, with `sequenced` already applied.
    pub fn encode(&mut self, view: &SessionView, sequenced: &Sequenced) -> Vec<Wire> {
        let Sequenced {
            seq,
            origin,
            by,
            event,
        } = sequenced;
        let session = origin
            .as_ref()
            .map_or(&self.root, |origin| &origin.child)
            .clone();
        // TODO(WP16): plugin UI that waits on an answer may move to
        // `_sh.maki/ui/*` requests. Until then a `Ui` goes to a maki peer as
        // an extension update and to a plain one not at all.
        let standard = self.standard(view, &session, *seq, origin.as_ref(), event);
        let mut wire: Vec<Wire> = match self.peer {
            Peer::Maki => {
                let meta = sequence_meta(*seq, origin.as_ref(), by.as_ref());
                maki_updates(event, standard)
                    .into_iter()
                    .map(|update| notification(&session, update, Some(meta.clone())))
                    .collect()
            }
            Peer::Plain => {
                let derived = self.fallback(view, &session, event, &standard);
                standard
                    .into_iter()
                    .map(|update| (session.clone(), update))
                    .chain(derived)
                    .map(|(session, update)| notification(&session, update, None))
                    .collect()
            }
        };
        if origin.is_none() {
            wire.extend(
                self.cursors(view, event)
                    .into_iter()
                    .map(|update| notification(&session, update, None)),
            );
        }
        match event {
            // Each child the replay announced has its own end of replay,
            // ahead of the root's.
            SessionEvent::ReplayComplete if origin.is_none() => {
                let children = view.subagents.keys().map(|child| {
                    notification(
                        child,
                        SessionUpdate::ReplayComplete(ReplayComplete::new()),
                        None,
                    )
                });
                wire = children.chain(wire).collect();
            }
            SessionEvent::Ask { id, ask } => wire.push(Wire::Ask {
                id: id.clone(),
                ask: ask.clone(),
                origin: origin.clone(),
            }),
            SessionEvent::AskResolved { id, .. } if by.as_ref() != Some(&self.subscription) => {
                wire.push(Wire::CancelAsk(id.clone()));
            }
            _ => {}
        }
        wire
    }

    /// The updates a plain peer gets for the event.
    fn standard(
        &mut self,
        view: &SessionView,
        session: &SessionId,
        seq: Seq,
        origin: Option<&Origin>,
        event: &SessionEvent,
    ) -> Vec<SessionUpdate> {
        let root = origin.is_none();
        let update = match event {
            SessionEvent::RunStarted { .. } if root => SessionUpdate::StateUpdate(root_state(view)),
            SessionEvent::RunStarted { .. } => {
                SessionUpdate::StateUpdate(StateUpdate::Running(RunningStateUpdate::new()))
            }
            SessionEvent::RunEnded { outcome, .. } => {
                let mut idle = IdleStateUpdate::new().stop_reason(stop_reason(outcome));
                if root {
                    idle = idle.background(background(view));
                }
                SessionUpdate::StateUpdate(StateUpdate::Idle(idle))
            }
            SessionEvent::MessageChunk {
                message,
                kind,
                delta,
            } => match message_chunk(message, kind, delta) {
                Some(update) => update,
                None => return Vec::new(),
            },
            SessionEvent::MessageCommitted(committed) => return message_upserts(committed),
            SessionEvent::ToolCall { call } => return self.tool_call(session, call, Vec::new()),
            SessionEvent::ToolBody { call, body } => return tool_body(view, origin, call, body),
            SessionEvent::Retry { message, .. } => notice(NoticeSeverity::Warning, message, None),
            SessionEvent::Observation { text, detail, .. } => {
                notice(NoticeSeverity::Info, text, detail.clone())
            }
            SessionEvent::Notice { text } => notice(NoticeSeverity::Info, text, None),
            SessionEvent::Background { tasks } if root => {
                let running: Vec<ToolCallId> = tasks
                    .iter()
                    .filter(|task| task.tool == BASH_TOOL)
                    .map(|task| task.call.clone())
                    .collect();
                let listed = mem::replace(&mut self.terminals, running);
                return listed
                    .into_iter()
                    .filter(|call| !self.terminals.contains(call))
                    .map(|call| {
                        SessionUpdate::TerminalUpdate(
                            TerminalUpdate::new(call.0).exit_status(TerminalExitStatus::new()),
                        )
                    })
                    .chain(once(SessionUpdate::StateUpdate(root_state(view))))
                    .collect();
            }
            SessionEvent::Usage { model, turn, .. } => SessionUpdate::TokenUsage(
                AcpTokenUsage::new(usage(&turn.usage)).model(model.clone()),
            ),
            SessionEvent::Plan { entries } => plan(entries),
            SessionEvent::Config { config } => config_update(config, &view.models),
            SessionEvent::Models { models } => match &view.config {
                Some(config) => config_update(config, models),
                None => return Vec::new(),
            },
            SessionEvent::Commands { commands } => available_commands(commands),
            SessionEvent::Title { title } => {
                SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(title.clone()))
            }
            SessionEvent::Subagent {
                origin,
                name,
                ended,
                ..
            } => subagent_update(origin, name, ended.as_ref(), &self.abilities),
            SessionEvent::Compaction { stage } => match self.compaction(session, seq, stage) {
                Some(update) => update,
                None => return Vec::new(),
            },
            SessionEvent::ReplayComplete => SessionUpdate::ReplayComplete(ReplayComplete::new()),
            // A run the end cut off never ends on its own, and the client
            // that closed the session stopped it (v2 `cancelled`).
            SessionEvent::SessionEnded { failure, .. } if root && root_running(view) => {
                let reason = match failure {
                    Some(failure) => error_stop(&failure.message, &failure.kind),
                    None => AcpStopReason::Cancelled,
                };
                SessionUpdate::StateUpdate(StateUpdate::Idle(
                    IdleStateUpdate::new().stop_reason(reason),
                ))
            }
            _ => return Vec::new(),
        };
        vec![update]
    }

    /// What a plain peer cannot work out from the standard updates alone.
    fn fallback(
        &mut self,
        view: &SessionView,
        session: &SessionId,
        event: &SessionEvent,
        standard: &[SessionUpdate],
    ) -> Vec<(SessionId, SessionUpdate)> {
        let thread = if *session == self.root {
            Some(&view.root)
        } else {
            view.children.get(session)
        };
        let updates = match event {
            SessionEvent::MessageCommitted(committed) => {
                self.transcripts
                    .entry(session.clone())
                    .or_default()
                    .push(SentMessage::new(&committed.id, standard));
                self.image_calls(session, thread, &committed.message)
            }
            SessionEvent::ToolCall { call } if carried_images(call).next().is_some() => {
                self.pictured.insert(pictured(session, call));
                Vec::new()
            }
            SessionEvent::HistoryReset {
                keep_through,
                messages,
            } => self.replay(session, thread, keep_through.as_ref(), messages),
            // Only foreground work waits on an ask, so an idle session stays
            // idle (v2 "Session States").
            SessionEvent::Ask { .. } | SessionEvent::AskResolved { .. } if root_running(view) => {
                return vec![(
                    self.root.clone(),
                    SessionUpdate::StateUpdate(root_state(view)),
                )];
            }
            SessionEvent::Usage {
                totals,
                context_size,
                context_window,
                ..
            } => vec![usage_update(totals, *context_size, *context_window)],
            SessionEvent::Subagent {
                origin,
                prompt,
                ended,
                ..
            } => self.subagent_messages(session, origin, prompt.as_deref(), ended.as_ref()),
            _ => Vec::new(),
        };
        updates
            .into_iter()
            .map(|update| (session.clone(), update))
            .collect()
    }

    /// The call's whole state. Its content is the output once it ended, and
    /// left to its body until then. A `bash` call's body is a terminal.
    /// Only a `root` call is offered to cancel: a child's is reached by
    /// cancelling the child (decision 25). An upsert is a patch, so content
    /// with images the client already has is left out. `linked` are those of
    /// the message that commits the result.
    fn tool_call(
        &self,
        session: &SessionId,
        call: &ToolCall,
        linked: Vec<Picture<'_>>,
    ) -> Vec<SessionUpdate> {
        let root = *session == self.root;
        let id = &call.id.0;
        let bash = call.tool == BASH_TOOL;
        let mut update = ToolCallUpdate::new(id.clone())
            .name(call.tool.clone())
            .title(call.summary.clone().unwrap_or_else(|| call.tool.clone()))
            .kind(tool_kind(&call.tool))
            .raw_input(call.raw_input.clone());
        if let Some(status) = tool_status(&call.status) {
            update = update.status(status);
        }
        if root && self.abilities.cancel_tool {
            let cancel = cancellable(call, false)
                .then(|| ToolCallCapabilities::new().cancel(ToolCallCancelCapabilities::new()));
            update = update.capabilities(cancel);
        }
        let terminal = (bash && (call.output.is_none() || call.backgrounded))
            .then(|| ToolCallContent::from(Terminal::new(id.clone())));
        let output = call.output.as_deref();
        let images: Vec<Picture<'_>> = match self.peer {
            Peer::Plain if linked.is_empty() => carried_images(call).collect(),
            _ => linked,
        };
        let blank = terminal.is_none() && output.is_none() && images.is_empty();
        if !blank && !self.pictured.contains(&pictured(session, call)) {
            let shown = output.map(|output| self.output_content(output));
            let pictures = images.into_iter().map(image_block);
            update = update.content(
                terminal
                    .into_iter()
                    .chain(shown.into_iter().flatten())
                    .chain(pictures.map(ToolCallContent::from))
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(text) = output.map(output_text).filter(|text| !text.is_empty()) {
            update = update.raw_output(Value::String(text.into_owned()));
        }
        let locations = self.locations(call);
        if !locations.is_empty() {
            update = update.locations(locations);
        }
        let update = SessionUpdate::ToolCallUpdate(update);
        if !bash {
            return vec![update];
        }
        vec![
            SessionUpdate::TerminalUpdate(self.terminal(call, root)),
            update,
        ]
    }

    /// The calls `message` commits images of, each with those images. The fold
    /// may lack the call: a stored session has no calls, and a catch-up sends
    /// the transcript ahead of them.
    fn image_calls(
        &mut self,
        session: &SessionId,
        thread: Option<&ThreadView>,
        message: &Message,
    ) -> Vec<SessionUpdate> {
        let Some(thread) = thread else {
            return Vec::new();
        };
        // A session stored before decision 32 can hold an id twice, for a call
        // with images of its own.
        for (id, ..) in message.tool_uses() {
            self.pictured
                .remove(&(session.clone(), ToolCallId(id.to_owned()), None));
        }
        let mut updates = Vec::new();
        let (results, _) = call_results(message);
        for result in results.into_iter().filter(|told| !told.images.is_empty()) {
            let call = match thread.calls.get(&ToolCallId(result.id.to_owned())) {
                Some(state) => Cow::Borrowed(&state.call),
                None => Cow::Owned(stored_call(thread, &result)),
            };
            let shown = pictured(session, &call);
            if !self.pictured.contains(&shown) {
                updates.extend(self.tool_call(session, &call, result.images));
                self.pictured.insert(shown);
            }
        }
        updates
    }

    /// As v1 shows it: a diff for a file change, else the text fenced.
    fn output_content(&self, output: &ToolOutput) -> Vec<ToolCallContent> {
        if let Some(change) = file_change(output.content.as_ref()) {
            return vec![ToolCallContent::from(self.diff(&change))];
        }
        let text = output_text(output);
        if text.is_empty() {
            return Vec::new();
        }
        vec![ToolCallContent::from(fenced(&text))]
    }

    fn diff(&self, change: &FileChange<'_>) -> Diff {
        let path = self.cwd.join(change.path);
        let operation = match change.old_text {
            Some(_) => DiffChange::modify(path.clone()),
            None => DiffChange::add(path.clone()),
        };
        Diff::patch(
            git_patch(&path, change.old_text, change.new_text),
            vec![operation.file_type(DiffFileType::Text)],
        )
    }

    /// The file a file tool's input names, with its 1-based line, or what
    /// another tool wrote once it ended.
    fn locations(&self, call: &ToolCall) -> Vec<ToolCallLocation> {
        let home = self.home.as_deref();
        let failed = !matches!(call.status, ToolStatus::Done);
        input_spot(&call.tool, call.raw_input.as_ref(), &self.cwd, home)
            .map(|spot| ToolCallLocation::new(spot.path).line(spot.line))
            .or_else(|| written_path(call, failed, &self.cwd, home).map(ToolCallLocation::new))
            .into_iter()
            .collect()
    }

    fn terminal(&self, call: &ToolCall, root: bool) -> TerminalUpdate {
        let mut terminal =
            TerminalUpdate::new(call.id.0.clone()).cwd(AbsolutePath::new(self.cwd.clone()));
        if let Some(command) = call
            .raw_input
            .as_ref()
            .and_then(|input| input.get(COMMAND_FIELD))
            .and_then(Value::as_str)
        {
            terminal = terminal.command(command);
        }
        if exited(call) {
            terminal = terminal.exit_status(TerminalExitStatus::new());
        }
        if root && self.abilities.cancel_tool {
            let cancel = cancellable(call, true)
                .then(|| TerminalCapabilities::new().cancel(TerminalCancelCapabilities::new()));
            terminal = terminal.capabilities(cancel);
        }
        terminal
    }

    /// A cursor to fork at for each message the client now holds: before a
    /// prompt, to ask it again, and after a reply, to go on from there. A
    /// reset withdraws the cursors of the messages it cut, since the host
    /// refuses them now.
    fn cursors(&mut self, view: &SessionView, event: &SessionEvent) -> Vec<SessionUpdate> {
        if !self.abilities.fork {
            return Vec::new();
        }
        let (withdrawn, messages) = match event {
            SessionEvent::MessageCommitted(committed) => (Vec::new(), slice::from_ref(committed)),
            SessionEvent::HistoryReset { messages, .. } => {
                let held = |cursor: &Cursor| {
                    view.root
                        .transcript
                        .iter()
                        .any(|committed| committed.id == cursor.message)
                };
                let (kept, cut): (Vec<Cursor>, Vec<Cursor>) =
                    mem::take(&mut self.cursors).into_iter().partition(held);
                self.cursors = kept;
                (cut, messages.as_slice())
            }
            _ => return Vec::new(),
        };
        let mut updates: Vec<SessionUpdate> = withdrawn
            .iter()
            .map(|cursor| {
                SessionUpdate::CursorUpdate(
                    CursorUpdate::new(cursor_id(cursor)).capabilities(None::<CursorCapabilities>),
                )
            })
            .collect();
        for (cursor, update) in messages.iter().filter_map(cursor_update) {
            if !self.cursors.contains(&cursor) {
                self.cursors.push(cursor);
                updates.push(update);
            }
        }
        updates
    }

    /// What a client that resumed is told of the session as it is now: the
    /// background work, each call announced before the list names it, then
    /// the root's state.
    pub fn current_state(&self, view: &SessionView) -> Vec<Wire> {
        view.background
            .iter()
            .filter_map(|task| view.root.calls.get(&task.call))
            .flat_map(|state| self.tool_call(&self.root, &state.call, Vec::new()))
            .chain(once(SessionUpdate::StateUpdate(root_state(view))))
            .map(|update| notification(&self.root, update, None))
            .collect()
    }

    /// The call a permission asks about, as its upsert shows it, so the
    /// client applies it like one.
    pub fn permission_call(
        &self,
        view: &SessionView,
        ask: &PermissionAsk,
        origin: Option<&Origin>,
    ) -> ToolCallUpdate {
        let session = origin.map_or(&self.root, |origin| &origin.child);
        view.thread(origin)
            .and_then(|thread| thread.calls.get(&ask.tool_call))
            .and_then(|state| {
                self.tool_call(session, &state.call, Vec::new())
                    .into_iter()
                    .find_map(|update| match update {
                        SessionUpdate::ToolCallUpdate(call) => Some(call),
                        _ => None,
                    })
            })
            .unwrap_or_else(|| {
                ToolCallUpdate::new(ask.tool_call.0.clone())
                    .name(ask.tool.clone())
                    .title(ask.tool.clone())
                    .kind(tool_kind(&ask.tool))
                    .raw_input(ask.raw_input.clone())
            })
    }

    /// Named by the `seq` of its start, which every replay of the log
    /// repeats. A connection that resumed past the start names the end by
    /// its own `seq`.
    fn compaction(
        &mut self,
        session: &SessionId,
        seq: Seq,
        stage: &CompactionStage,
    ) -> Option<SessionUpdate> {
        let (started, status) = match stage {
            CompactionStage::Started { .. } => {
                self.compactions.insert(session.clone(), seq);
                (seq, CompactionStatus::InProgress)
            }
            CompactionStage::Done { .. } => (
                self.compactions.remove(session).unwrap_or(seq),
                CompactionStatus::Completed,
            ),
            CompactionStage::Unknown(_) => return None,
        };
        let mut update =
            CompactionUpdate::new(format!("{COMPACTION_PREFIX}{}", started.0)).status(status);
        if let CompactionStage::Done { summary, .. } = stage {
            update = update.summary(vec![ContentBlock::from(summary.clone())]);
        }
        Some(SessionUpdate::CompactionUpdate(update))
    }

    /// v2 upserts messages by id and cannot drop one, so a message the reset
    /// cut is sent again empty, and what it sends is upserted. What the client
    /// has already, like the turns a compaction kept, is not told again.
    fn replay(
        &mut self,
        session: &SessionId,
        thread: Option<&ThreadView>,
        keep_through: Option<&MessageId>,
        messages: &[CommittedMessage],
    ) -> Vec<SessionUpdate> {
        let mut transcript = self.transcripts.remove(session).unwrap_or_default();
        let known: HashMap<&MessageId, u64> = transcript
            .iter()
            .map(|sent| (&sent.id, sent.digest))
            .collect();
        let (sent, upserts): (Vec<SentMessage>, Vec<Vec<SessionUpdate>>) = messages
            .iter()
            .map(|committed| {
                let mut updates = message_upserts(committed);
                let sent = SentMessage::new(&committed.id, &updates);
                if known.get(&committed.id) == Some(&sent.digest) {
                    return (sent, Vec::new());
                }
                updates.extend(self.image_calls(session, thread, &committed.message));
                (sent, updates)
            })
            .unzip();
        let kept = keep_through
            .and_then(|id| transcript.iter().position(|sent| sent.id == *id))
            .map_or(0, |last| last + 1);
        let cut = transcript.split_off(kept);
        transcript.extend(sent);
        self.transcripts.insert(session.clone(), transcript);
        let resent: HashSet<&MessageId> = messages.iter().map(|committed| &committed.id).collect();
        cut.iter()
            .filter(|gone| !resent.contains(&gone.id))
            .flat_map(blanked)
            .chain(upserts.into_iter().flatten())
            .collect()
    }

    /// The prompt a subagent was sent and the summary it answered with, as
    /// messages between its parent and it, each sent once.
    fn subagent_messages(
        &mut self,
        parent: &SessionId,
        origin: &Origin,
        prompt: Option<&str>,
        ended: Option<&SubagentEnd>,
    ) -> Vec<SessionUpdate> {
        let child = &origin.child;
        let sent = prompt.map(|text| (format!("{child}/{PROMPT_SUFFIX}"), parent, child, text));
        let answered = ended
            .and_then(|end| end.summary.as_deref())
            .map(|text| (format!("{child}/{SUMMARY_SUFFIX}"), child, parent, text));
        sent.into_iter()
            .chain(answered)
            .filter(|(id, ..)| self.relayed.insert(id.clone()))
            .map(|(id, sender, recipient, text)| {
                SessionUpdate::SessionMessage(
                    SessionMessage::new(id)
                        .sender_session_id(AcpSessionId::new(sender.0.clone()))
                        .recipient_session_id(AcpSessionId::new(recipient.0.clone()))
                        .content(vec![ContentBlock::from(text.to_owned())]),
                )
            })
            .collect()
    }
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("the session update has no `{0}`")]
    Missing(&'static str),
    #[error("an update for session {0}, which names no origin of it")]
    UnknownSession(String),
    #[error("malformed maki event: {0}")]
    Malformed(#[from] serde_json::Error),
}

/// Reads a maki host's `session/update`s back into the events they carry.
pub struct Decoder {
    root: SessionId,
}

impl Decoder {
    pub fn new(root: SessionId) -> Self {
        Self { root }
    }

    /// The event the params of a `session/update` carry. `None` for an
    /// update that carries none, like the first of an event's several.
    pub fn decode(&self, params: &Value) -> Result<Option<Sequenced>, DecodeError> {
        let update = params.get(UPDATE).ok_or(DecodeError::Missing(UPDATE))?;
        let Some(fields) = event_fields(update)? else {
            return Ok(None);
        };
        let event: SessionEvent = serde_json::from_value(Value::Object(fields))?;
        let session = params
            .get(SESSION_ID)
            .and_then(Value::as_str)
            .ok_or(DecodeError::Missing(SESSION_ID))?;
        let meta = params.get(META);
        let origin = self.origin(session, meta)?;
        let seq = meta
            .and_then(|meta| meta.get(SEQ_KEY))
            .and_then(Value::as_u64)
            .ok_or(DecodeError::Missing(SEQ_KEY))?;
        let by = meta
            .and_then(|meta| meta.get(BY_KEY))
            .and_then(Value::as_str)
            .map(|by| SubscriptionId(by.to_owned()));
        Ok(Some(Sequenced {
            seq: Seq(seq),
            origin,
            by,
            event,
        }))
    }

    fn origin(&self, session: &str, meta: Option<&Value>) -> Result<Option<Origin>, DecodeError> {
        if session == self.root.0 {
            return Ok(None);
        }
        let unknown = || DecodeError::UnknownSession(session.to_owned());
        let origin = meta
            .and_then(|meta| meta.get(ORIGIN_KEY))
            .ok_or_else(unknown)?;
        let origin: Origin = serde_json::from_value(origin.clone())?;
        if origin.child.0 != session {
            return Err(unknown());
        }
        Ok(Some(origin))
    }
}

fn event_fields(update: &Value) -> Result<Option<Map<String, Value>>, DecodeError> {
    let kind = update
        .get(UPDATE_KIND)
        .and_then(Value::as_str)
        .ok_or(DecodeError::Missing(UPDATE_KIND))?;
    if let Some(tag) = kind.strip_prefix(EXTENSION_PREFIX) {
        let mut fields = update.as_object().cloned().unwrap_or_default();
        fields.remove(UPDATE_KIND);
        fields.insert(TYPE.to_owned(), tag.into());
        return Ok(Some(fields));
    }
    let carried_event = update.get(META).and_then(|meta| {
        [EVENT_KEY, CALL_KEY, BODY_KEY]
            .into_iter()
            .find_map(|key| meta.get(key))
    });
    let Some(Value::Object(carried_event)) = carried_event else {
        return Ok(None);
    };
    let mut fields = carried_event.clone();
    for &(field, path) in carried(fields.get(TYPE).and_then(Value::as_str)) {
        let value = path
            .iter()
            .try_fold(update, |value, key| value.get(*key))
            .ok_or(DecodeError::Missing(field))?;
        fields.insert(field.to_owned(), value.clone());
    }
    Ok(Some(fields))
}

/// Event fields a standard update carries exactly, which its `_meta` leaves
/// out: each field of the event with this tag, and its path in the update.
fn carried(tag: Option<&str>) -> &'static [(&'static str, &'static [&'static str])] {
    match tag {
        Some(MESSAGE_CHUNK) => CHUNK_CARRIED,
        _ => &[],
    }
}

/// The standard updates with the event in the last one's `_meta`, or the
/// event as an extension update when there are none.
fn maki_updates(event: &SessionEvent, mut standard: Vec<SessionUpdate>) -> Vec<SessionUpdate> {
    let mut fields = match serde_json::to_value(event) {
        Ok(Value::Object(fields)) => fields,
        Ok(other) => {
            warn!(event = %other, "an event that is no JSON object has no v2 update");
            return standard;
        }
        Err(e) => {
            warn!(error = %e, "an event that cannot be encoded has no v2 update");
            return standard;
        }
    };
    if standard.is_empty() {
        let Some(Value::String(tag)) = fields.remove(TYPE) else {
            warn!("an event with no type has no v2 update");
            return standard;
        };
        let other = OtherSessionUpdate::new(
            format!("{EXTENSION_PREFIX}{tag}"),
            fields.into_iter().collect(),
        );
        return vec![SessionUpdate::Other(other)];
    }
    let tag = fields.get(TYPE).and_then(Value::as_str);
    let key = match tag {
        Some(TOOL_CALL) => CALL_KEY,
        Some(TOOL_BODY) => BODY_KEY,
        _ => EVENT_KEY,
    };
    for &(field, _) in carried(tag) {
        fields.remove(field);
    }
    if let Some(last) = standard.last_mut() {
        set_meta(
            last,
            Meta::from_iter([(key.to_owned(), Value::Object(fields))]),
        );
    }
    standard
}

/// Every update [`Encoder::standard`] can end with needs an arm here, or a
/// maki peer loses its event.
fn set_meta(update: &mut SessionUpdate, meta: Meta) {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) | SessionUpdate::AgentThoughtChunk(chunk) => {
            chunk.meta = Some(meta);
        }
        SessionUpdate::UserMessage(message) => message.meta = MaybeUndefined::Value(meta),
        SessionUpdate::AgentMessage(message) => message.meta = MaybeUndefined::Value(meta),
        SessionUpdate::AgentThought(thought) => thought.meta = MaybeUndefined::Value(meta),
        SessionUpdate::StateUpdate(StateUpdate::Running(state)) => state.meta = Some(meta),
        SessionUpdate::StateUpdate(StateUpdate::Idle(state)) => state.meta = Some(meta),
        SessionUpdate::StateUpdate(StateUpdate::RequiresAction(state)) => state.meta = Some(meta),
        SessionUpdate::ToolCallUpdate(call) => call.meta = MaybeUndefined::Value(meta),
        SessionUpdate::TerminalUpdate(terminal) => terminal.meta = MaybeUndefined::Value(meta),
        SessionUpdate::TerminalOutputChunk(chunk) => chunk.meta = Some(meta),
        SessionUpdate::PlanUpdate(plan) => plan.meta = Some(meta),
        SessionUpdate::AvailableCommandsUpdate(commands) => commands.meta = Some(meta),
        SessionUpdate::ConfigOptionUpdate(config) => config.meta = Some(meta),
        SessionUpdate::SessionInfoUpdate(info) => info.meta = MaybeUndefined::Value(meta),
        SessionUpdate::Notice(notice) => notice.meta = Some(meta),
        SessionUpdate::CompactionUpdate(compaction) => {
            compaction.meta = MaybeUndefined::Value(meta);
        }
        SessionUpdate::ReplayComplete(replay) => replay.meta = Some(meta),
        SessionUpdate::SubagentUpdate(subagent) => subagent.meta = MaybeUndefined::Value(meta),
        SessionUpdate::TokenUsage(usage) => usage.meta = Some(meta),
        _ => warn!("a standard update with no room for its maki event"),
    }
}

fn notification(session: &SessionId, update: SessionUpdate, meta: Option<Meta>) -> Wire {
    Wire::Update(Box::new(
        UpdateSessionNotification::new(session.0.clone(), update).meta(meta),
    ))
}

fn sequence_meta(seq: Seq, origin: Option<&Origin>, by: Option<&SubscriptionId>) -> Meta {
    let mut meta = Meta::from_iter([(SEQ_KEY.to_owned(), seq.0.into())]);
    if let Some(by) = by {
        meta.insert(BY_KEY.to_owned(), by.0.clone().into());
    }
    match origin.map(serde_json::to_value) {
        Some(Ok(origin)) => {
            meta.insert(ORIGIN_KEY.to_owned(), origin);
        }
        Some(Err(e)) => warn!(error = %e, "an origin that cannot be encoded"),
        None => {}
    }
    meta
}

fn root_running(view: &SessionView) -> bool {
    view.root.runs.last().is_some_and(|run| run.ended.is_none())
}

/// The root's foreground state. An ask blocks it only while it runs, and
/// only if the ask is not one of background work.
fn root_state(view: &SessionView) -> StateUpdate {
    let background = background(view);
    if !root_running(view) {
        StateUpdate::Idle(IdleStateUpdate::new().background(background))
    } else if view
        .asks
        .iter()
        .any(|pending| blocks_foreground(view, pending))
    {
        StateUpdate::RequiresAction(RequiresActionStateUpdate::new().background(background))
    } else {
        StateUpdate::Running(RunningStateUpdate::new().background(background))
    }
}

fn blocks_foreground(view: &SessionView, pending: &PendingAsk) -> bool {
    let call = match &pending.ask {
        Ask::Permission(permission) if pending.origin.is_none() => Some(&permission.tool_call),
        Ask::Question { tool_call, .. } => tool_call.as_ref(),
        _ => None,
    };
    !call.is_some_and(|call| view.background.iter().any(|task| task.call == *call))
}

/// A moved `bash` call runs on as the process of its terminal, so it is
/// listed by the terminal, which says when it exits. Any other moved call
/// has no process of its own.
fn background(view: &SessionView) -> Vec<BackgroundWork> {
    view.background
        .iter()
        .map(|task| match task.tool.as_str() {
            BASH_TOOL => BackgroundWork::Terminal(BackgroundTerminal::new(task.call.0.clone())),
            _ => BackgroundWork::ToolCall(BackgroundToolCall::new(task.call.0.clone())),
        })
        .collect()
}

fn message_chunk(message: &MessageId, kind: &ChunkKind, delta: &str) -> Option<SessionUpdate> {
    let chunk = || ContentChunk::new(ContentBlock::from(delta.to_owned()), message.0.clone());
    match kind {
        ChunkKind::Text | ChunkKind::Progress => Some(SessionUpdate::AgentMessageChunk(chunk())),
        ChunkKind::Thinking => Some(SessionUpdate::AgentThoughtChunk(chunk())),
        ChunkKind::Unknown(_) => None,
    }
}

/// A prompt or a reply, as the user saw it stream: a reply's thoughts and
/// its words, each under the message's id. Host text, like tool results
/// and the images that came with them, has no v2 message.
fn message_upserts(committed: &CommittedMessage) -> Vec<SessionUpdate> {
    let CommittedMessage { id, message } = committed;
    match message.role {
        Role::User if message.is_from_host() => Vec::new(),
        Role::User => {
            let content = user_content(message);
            if content.is_empty() {
                return Vec::new();
            }
            vec![SessionUpdate::UserMessage(
                UserMessage::new(id.0.clone()).content(content),
            )]
        }
        Role::Assistant => {
            let (thoughts, words) = assistant_content(message);
            let thought = (!thoughts.is_empty()).then(|| {
                SessionUpdate::AgentThought(AgentThought::new(id.0.clone()).content(thoughts))
            });
            thought
                .into_iter()
                .chain(once(SessionUpdate::AgentMessage(
                    AgentMessage::new(id.0.clone()).content(words),
                )))
                .collect()
        }
    }
}

fn user_content(message: &Message) -> Vec<ContentBlock> {
    let text = message
        .user_text()
        .map(|text| ContentBlock::from(text.to_owned()));
    let (_, attached) = call_results(message);
    text.into_iter()
        .chain(attached.into_iter().map(image_block))
        .collect()
}

fn image_block((data, mime): Picture<'_>) -> ContentBlock {
    ContentBlock::Image(ImageContent::new(data, mime))
}

fn pictured(session: &SessionId, call: &ToolCall) -> Pictured {
    (session.clone(), call.id.clone(), call.ended_at)
}

/// The ended call of `result` as the transcript tells it.
fn stored_call(thread: &ThreadView, result: &CallResult<'_>) -> ToolCall {
    let id = result.id;
    let (tool, raw_input) = thread
        .transcript
        .iter()
        .rev()
        .flat_map(|committed| committed.message.tool_uses())
        .find(|(used, ..)| *used == id)
        .map_or((id, None), |(_, tool, input)| (tool, Some(input.clone())));
    ToolCall {
        id: ToolCallId(id.to_owned()),
        tool: tool.to_owned(),
        status: if result.is_error {
            ToolStatus::Error
        } else {
            ToolStatus::Done
        },
        summary: None,
        raw_input,
        annotation: None,
        allowed_by: None,
        written_path: None,
        backgrounded: false,
        parts: Vec::new(),
        output: Some(Arc::new(ToolOutput {
            text: result.text.to_owned(),
            content: None,
            instructions: Vec::new(),
            images: Vec::new(),
        })),
        header: None,
        duration_ms: None,
        moved_at: None,
        ended_at: None,
    }
}

/// A progress note streams as words, other thinking as thoughts.
fn assistant_content(message: &Message) -> (Vec<ContentBlock>, Vec<ContentBlock>) {
    let mut thoughts = Vec::new();
    let mut words = Vec::new();
    for block in &message.content {
        match block {
            MsgBlock::Text { text } => words.push(ContentBlock::from(as_streamed(text).to_owned())),
            MsgBlock::Thinking {
                thinking,
                progress_update: true,
                ..
            } => words.push(ContentBlock::from(thinking.clone())),
            MsgBlock::Thinking { thinking, .. } => {
                thoughts.push(ContentBlock::from(thinking.clone()));
            }
            _ => {}
        }
    }
    (thoughts, words)
}

fn upserted(updates: &[SessionUpdate]) -> Upserted {
    let thought = updates
        .iter()
        .any(|update| matches!(update, SessionUpdate::AgentThought(_)));
    match updates.last() {
        Some(SessionUpdate::UserMessage(_)) => Upserted::User,
        Some(SessionUpdate::AgentMessage(_)) => Upserted::Agent { thought },
        _ => Upserted::Nothing,
    }
}

fn blanked(sent: &SentMessage) -> Vec<SessionUpdate> {
    let id = &sent.id.0;
    match sent.upserted {
        Upserted::Nothing => Vec::new(),
        Upserted::User => vec![SessionUpdate::UserMessage(
            UserMessage::new(id.clone()).content(Vec::new()),
        )],
        Upserted::Agent { thought } => thought
            .then(|| SessionUpdate::AgentThought(AgentThought::new(id.clone()).content(Vec::new())))
            .into_iter()
            .chain(once(SessionUpdate::AgentMessage(
                AgentMessage::new(id.clone()).content(Vec::new()),
            )))
            .collect(),
    }
}

/// A `bash` body streams to its terminal. Any other body is the call's
/// content, fenced whole as v1 fences output, until the call ends and its
/// output takes over. v2 can add content but not change a part of it, and an
/// added item would be a fence of its own, so each change sends the whole. Only
/// one that moves the head alone leaves the text as it was.
fn tool_body(
    view: &SessionView,
    origin: Option<&Origin>,
    call: &ToolCallId,
    body: &ToolBodyPatch,
) -> Vec<SessionUpdate> {
    let state = view
        .thread(origin)
        .and_then(|thread| thread.calls.get(call));
    let folded = state.and_then(|state| state.body.as_ref());
    if state.is_some_and(|state| state.call.tool == BASH_TOOL) {
        return terminal_output(call, body, folded).into_iter().collect();
    }
    if matches!(body, ToolBodyPatch::Splice { start, end, lines, .. } if start == end && lines.is_empty())
    {
        return Vec::new();
    }
    let Some(folded) = folded.filter(|_| state.is_some_and(|state| state.call.output.is_none()))
    else {
        return Vec::new();
    };
    let content = vec![ToolCallContent::from(fenced(&plain_text(&folded.lines)))];
    vec![SessionUpdate::ToolCallUpdate(
        ToolCallUpdate::new(call.0.clone()).content(content),
    )]
}

/// The terminal shows the output, so a body's head (the command) stays out. It
/// can only be added to or set whole, so a splice sets what the body folds to.
fn terminal_output(
    call: &ToolCallId,
    body: &ToolBodyPatch,
    folded: Option<&CallBody>,
) -> Option<SessionUpdate> {
    let whole = |head: u32, lines: &[StyledLine]| {
        let head = usize::try_from(head).unwrap_or(usize::MAX);
        let output = lines.get(head..).unwrap_or_default();
        SessionUpdate::TerminalUpdate(
            TerminalUpdate::new(call.0.clone()).output(TerminalOutput::new(terminal_bytes(output))),
        )
    };
    match body {
        ToolBodyPatch::Append { lines } => Some(SessionUpdate::TerminalOutputChunk(
            TerminalOutputChunk::new(call.0.clone(), terminal_bytes(lines)),
        )),
        ToolBodyPatch::Replace { head, lines } => Some(whole(*head, lines)),
        ToolBodyPatch::Splice { .. } => folded.map(|body| whole(body.head, &body.lines)),
        ToolBodyPatch::Unknown(_) => None,
    }
}

fn terminal_bytes(lines: &[StyledLine]) -> String {
    let mut text = String::new();
    for line in lines {
        for span in &line.spans {
            text.push_str(&span.text);
        }
        text.push_str(TERMINAL_NEWLINE);
    }
    STANDARD.encode(text)
}

fn plain_text(lines: &[StyledLine]) -> String {
    let mut text = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        for span in &line.spans {
            text.push_str(&span.text);
        }
    }
    text
}

/// What `git diff` would print for the change.
fn git_patch(path: &Path, old_text: Option<&str>, new_text: &str) -> String {
    let shown = path.to_string_lossy();
    let shown = shown.trim_start_matches('/');
    let old_name = match old_text {
        Some(_) => format!("a/{shown}"),
        None => DEV_NULL.to_owned(),
    };
    let new_name = format!("b/{shown}");
    let hunks = unified_diff(
        Algorithm::Myers,
        old_text.unwrap_or_default(),
        new_text,
        PATCH_CONTEXT,
        Some((old_name.as_str(), new_name.as_str())),
    );
    let mut patch = format!("diff --git a/{shown} b/{shown}\n");
    if old_text.is_none() {
        patch.push_str(NEW_FILE_MODE);
    }
    patch.push_str(&hunks);
    patch
}

fn tool_kind(tool: &str) -> ToolKind {
    ToolRegistry::global()
        .get(tool)
        .and_then(|entry| entry.tool.tool_kind().map(str::to_owned))
        .and_then(|kind| serde_json::from_value(Value::String(kind)).ok())
        .unwrap_or(ToolKind::Other)
}

fn tool_status(status: &ToolStatus) -> Option<ToolCallStatus> {
    Some(match status {
        ToolStatus::Pending => ToolCallStatus::Pending,
        ToolStatus::Running => ToolCallStatus::InProgress,
        ToolStatus::Done => ToolCallStatus::Completed,
        ToolStatus::Error => ToolCallStatus::Failed,
        ToolStatus::Cancelled => ToolCallStatus::Cancelled,
        ToolStatus::Unknown(_) => return None,
    })
}

/// `None` for an end v2 has no reason for, which leaves `stopReason` out
/// rather than claim the turn simply ended. A failure the provider's
/// credentials caused is `auth_required`, so the client offers to sign in.
fn stop_reason(outcome: &RunOutcome) -> Option<AcpStopReason> {
    match outcome {
        RunOutcome::Done { reason, .. } => done_reason(reason),
        RunOutcome::Error(failure) => Some(error_stop(&failure.message, &failure.kind)),
        RunOutcome::Unknown(_) => None,
    }
}

fn error_stop(message: &str, kind: &FailureKind) -> AcpStopReason {
    let error = match kind {
        FailureKind::Auth => AcpError::auth_required().data(Value::String(message.to_owned())),
        FailureKind::Other | FailureKind::Unknown(_) => {
            AcpError::new(INTERNAL_ERROR, message.to_owned())
        }
    };
    AcpStopReason::Error(ErrorStopReason::new().error(error))
}

/// As v1 maps them (`translate::stop_reason`), but a dropped prompt: v2
/// keeps `refusal` for the model declining, and the turn simply ended. A
/// spent budget is no model request limit, and v2 has no name for it.
fn done_reason(reason: &DoneReason) -> Option<AcpStopReason> {
    Some(match reason {
        DoneReason::MaxTokens => AcpStopReason::MaxTokens,
        DoneReason::MaxTurns => AcpStopReason::MaxTurnRequests,
        DoneReason::Cancelled => AcpStopReason::Cancelled,
        DoneReason::EndTurn | DoneReason::Compact | DoneReason::Dropped => AcpStopReason::EndTurn,
        DoneReason::MaxBudget | DoneReason::Unknown(_) => return None,
    })
}

fn notice(severity: NoticeSeverity, title: &str, description: Option<String>) -> SessionUpdate {
    SessionUpdate::Notice(Notice::new(severity, title.to_owned()).description(description))
}

fn usage(tokens: &TokenUsage) -> AcpUsage {
    let input = tokens
        .input
        .saturating_add(tokens.cache_read)
        .saturating_add(tokens.cache_creation);
    AcpUsage::new(input.saturating_add(tokens.output))
        .input_tokens(input)
        .output_tokens(tokens.output)
        .cached_read_tokens(tokens.cache_read)
        .cached_write_tokens(tokens.cache_creation)
}

fn usage_update(
    totals: &SessionTotals,
    context_size: Option<u32>,
    context_window: u32,
) -> SessionUpdate {
    let mut update = UsageUpdate::new()
        .size(u64::from(context_window))
        .cumulative_usage(CumulativeUsage::new(usage(&totals.usage)));
    if let Some(size) = context_size {
        update = update.used(u64::from(size));
    }
    if let Some(cost) = totals.cost {
        update = update.cost(Cost::new(cost, CURRENCY));
    }
    SessionUpdate::UsageUpdate(update)
}

fn plan(entries: &[PlanEntry]) -> SessionUpdate {
    let entries = entries
        .iter()
        .map(|entry| {
            AcpPlanEntry::new(
                entry.content.clone(),
                plan_priority(&entry.priority),
                plan_status(&entry.status),
            )
        })
        .collect();
    SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::Items(PlanItems::new(
        PLAN_ID, entries,
    ))))
}

fn plan_status(status: &PlanStatus) -> PlanEntryStatus {
    match status {
        PlanStatus::Pending => PlanEntryStatus::Pending,
        PlanStatus::InProgress => PlanEntryStatus::InProgress,
        PlanStatus::Completed => PlanEntryStatus::Completed,
        PlanStatus::Cancelled => PlanEntryStatus::Cancelled,
        PlanStatus::Unknown(raw) => PlanEntryStatus::Other(extension_value(raw)),
    }
}

fn plan_priority(priority: &PlanPriority) -> PlanEntryPriority {
    match priority {
        PlanPriority::High => PlanEntryPriority::High,
        PlanPriority::Medium => PlanEntryPriority::Medium,
        PlanPriority::Low => PlanEntryPriority::Low,
        PlanPriority::Unknown(raw) => PlanEntryPriority::Other(extension_value(raw)),
    }
}

/// A value of a newer host, named as an extension: v2 reserves the names
/// that do not start with `_` for its own future values.
fn extension_value(raw: &Value) -> String {
    format!("{EXTENSION_PREFIX}{}", raw.as_str().unwrap_or(UNKNOWN))
}

fn config_update(config: &SessionConfig, models: &[ModelInfo]) -> SessionUpdate {
    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options(config, models)))
}

/// The options `session/set_config_option` takes: the model among those the
/// session offers, the mode, and yolo, a boolean since v2 has them. Model
/// and mode take v2's categories, and nothing in v2 names yolo's.
pub fn config_options(config: &SessionConfig, models: &[ModelInfo]) -> Vec<SessionConfigOption> {
    let mut specs: Vec<SessionConfigSelectOption> = models
        .iter()
        .map(|model| select_option(&model.spec))
        .collect();
    if !models.iter().any(|model| model.spec == config.model) {
        specs.insert(0, select_option(&config.model));
    }
    let modes: Vec<SessionConfigSelectOption> = MODES
        .iter()
        .map(|&(id, name)| SessionConfigSelectOption::new(id, name))
        .collect();
    vec![
        SessionConfigOption::select(MODEL_CONFIG_ID, MODEL_NAME, config.model.clone(), specs)
            .category(SessionConfigOptionCategory::Model),
        SessionConfigOption::select(MODE_CONFIG, MODE_NAME, mode_id(Some(&config.mode)), modes)
            .category(SessionConfigOptionCategory::Mode),
        SessionConfigOption::boolean(YOLO_CONFIG, YOLO_NAME, config.yolo),
    ]
}

fn select_option(value: &str) -> SessionConfigSelectOption {
    SessionConfigSelectOption::new(value.to_owned(), value.to_owned())
}

fn available_commands(commands: &[CommandInfo]) -> SessionUpdate {
    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands_offered(commands)))
}

pub fn commands_offered(commands: &[CommandInfo]) -> Vec<AvailableCommand> {
    commands
        .iter()
        .map(|command| {
            let input = command
                .hint
                .clone()
                .map(|hint| AvailableCommandInput::Text(TextCommandInput::new(hint)));
            AvailableCommand::Command(
                AcpCommand::new(command.name.clone(), command.description.clone()).input(input),
            )
        })
        .collect()
}

/// The prompt it was sent goes as a `session_message`, not a description.
/// A running child can be cancelled on its own if the host can (per-child
/// capabilities, v2 "Restricted methods").
/// What a running child takes is advertised on it, and withdrawn once it
/// ended: a cancel, and a maki client's `_sh.maki/subagent/send`.
fn subagent_update(
    origin: &Origin,
    name: &str,
    ended: Option<&SubagentEnd>,
    abilities: &Abilities,
) -> SessionUpdate {
    let state = match ended {
        None => StateUpdate::Running(RunningStateUpdate::new()),
        Some(end) => StateUpdate::Idle(IdleStateUpdate::new().stop_reason(subagent_stop(end))),
    };
    let mut update = SubagentUpdate::new(origin.child.0.clone())
        .title(name.to_owned())
        .state(state);
    if abilities.cancel_subagent || abilities.subagent_send {
        let capabilities = ended.is_none().then(|| {
            let cancel = abilities
                .cancel_subagent
                .then(SessionCancelCapabilities::new);
            let send = abilities.subagent_send.then(extensions::subagent_send);
            SubagentSessionCapabilities::new().cancel(cancel).meta(send)
        });
        update = update.capabilities(capabilities);
    }
    SessionUpdate::SubagentUpdate(update)
}

/// Whether a cancel can still stop the call's work, or with `terminal` the
/// process of its terminal, as v2 `tool_call/cancel` and `terminal/cancel`
/// ask. A moved call has its receipt's status, and its work runs on until
/// its end.
pub fn cancellable(call: &ToolCall, terminal: bool) -> bool {
    let runs =
        call.backgrounded || matches!(call.status, ToolStatus::Pending | ToolStatus::Running);
    runs && (!terminal || (call.tool == BASH_TOOL && !exited(call)))
}

/// A moved call's command runs on, so only an ended call in place has
/// exited.
fn exited(call: &ToolCall) -> bool {
    call.output.is_some() && !call.backgrounded
}

/// A user message the client was sent is anchored before, an agent message
/// after. Host text, like tool results, has no message to anchor to.
fn cursor_update(committed: &CommittedMessage) -> Option<(Cursor, SessionUpdate)> {
    let CommittedMessage { id, message } = committed;
    let (side, position) = match message.role {
        Role::User if message.is_from_host() || user_content(message).is_empty() => return None,
        Role::User => (CursorSide::Before, CursorAnchorPosition::Before),
        // A fork never splits a call from its result.
        Role::Assistant if message.has_tool_calls() => return None,
        Role::Assistant => (CursorSide::After, CursorAnchorPosition::After),
    };
    let anchored = CursorMessageAnchor::new(id.0.clone(), position);
    let anchor = match side {
        CursorSide::Before => CursorAnchor::UserMessage(anchored),
        _ => CursorAnchor::AgentMessage(anchored),
    };
    let cursor = Cursor {
        message: id.clone(),
        side,
    };
    let update = SessionUpdate::CursorUpdate(
        CursorUpdate::new(cursor_id(&cursor))
            .capabilities(CursorCapabilities::new().fork(CursorForkCapabilities::new()))
            .anchor(anchor),
    );
    Some((cursor, update))
}

fn cursor_id(cursor: &Cursor) -> String {
    let side = match cursor.side {
        CursorSide::Before => BEFORE,
        _ => AFTER,
    };
    format!("{side}{CURSOR_SEPARATOR}{}", cursor.message)
}

/// The position a cursor this codec announced names. `None` for any other
/// id, which the client must not have made up.
pub fn cursor(id: &str) -> Option<Cursor> {
    let (side, message) = id.split_once(CURSOR_SEPARATOR)?;
    let side = match side {
        BEFORE => CursorSide::Before,
        AFTER => CursorSide::After,
        _ => return None,
    };
    Some(Cursor {
        message: MessageId(message.to_owned()),
        side,
    })
}

/// A child that failed says why, with its summary when it left one.
fn subagent_stop(end: &SubagentEnd) -> Option<AcpStopReason> {
    Some(match end.status {
        SubagentStatus::Done => AcpStopReason::EndTurn,
        SubagentStatus::Cancelled => AcpStopReason::Cancelled,
        SubagentStatus::Error => error_stop(
            end.summary.as_deref().unwrap_or(SUBAGENT_FAILED),
            &FailureKind::Other,
        ),
        SubagentStatus::Unknown(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use maki_protocol::testing::fixtures::{Fixture, load};
    use maki_protocol::{
        AskResolver, BackgroundTask, BtwId, BtwUpdate, BufId, DraftWriters, DropReason, EndReason,
        Failure, Hint, Image, InstructionFile, KeyHint, Keymap, McpServer, McpStatus, Mode,
        PermissionRule, PermissionRules, ProviderQuota, QueueItem, QueueItemId, QueuedWork,
        QuotaState, RuleEffect, RuleLayer, RunCause, RunId, Segment, ShellEnd, ShellId,
        ShellUpdate, SpanStyle, SteerKind, StopReason, StyledSpan, SubagentOptions, TaskEnd,
        ToolContent, ToolInfo, UiRequest,
    };
    use maki_providers::{ImageMediaType, ImageSource};
    use serde_json::json;
    use strum::VariantNames;
    use test_case::test_case;

    use super::*;

    const ROOT: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CHILD: &str = "3n1JkqdKt4wRBXkNUyC5Ew";
    const OWN: &str = "s-own";
    const OTHER: &str = "s-other";
    const RUN: &str = "r-1";
    const CALL: &str = "toolu_01";
    const MESSAGE: &str = "m-1";
    const REPLY_MESSAGE: &str = "m-2";
    const SUMMARY_MESSAGE: &str = "m-3";
    const CUT_MESSAGE: &str = "m-4";
    const ITEM: &str = "q-1";
    const ASK: &str = "a-1";
    const BTW: &str = "b-1";
    const TEXT: &str = "hello";
    const NEXT_TEXT: &str = "world";
    const REPLY: &str = "hi there";
    const THOUGHT: &str = "they greeted me";
    const TOOL: &str = "bash";
    const GREP_TOOL: &str = "grep";
    const READ_TOOL: &str = "read";
    const INSERT_TOOL: &str = "insert_lines";
    const AGENT: &str = "explore";
    const MODEL: &str = "anthropic/claude-sonnet-4-5";
    const THINKING: &str = "high";
    const STYLE: &str = "keyword";
    const KEY: &str = "<C-g>";
    const PLUGIN: &str = "git";
    const CWD: &str = "/work";
    const HOME: &str = "/home/user";
    const PATH: &str = "/work/src/main.rs";
    const RELATIVE_PATH: &str = "src/main.rs";
    const OLD_TEXT: &str = "fn main() {}\n";
    const NEW_TEXT: &str = "fn main() { run() }\n";
    const FENCED_TEXT: &str = "```\nhello\n```";
    const FENCED_NEXT_TEXT: &str = "```\nworld\n```";
    const FENCED_BODY: &str = "```\nhello\nworld\n```";
    const TERMINAL_TEXT: &str = "world\r\n";
    const GIT_HEADER: &str = "diff --git a/work/src/main.rs b/work/src/main.rs\n--- a/work/src/main.rs\n+++ b/work/src/main.rs\n";
    const IMAGE_DATA: &str = "iVBORw0KGgo=";
    const FUTURE_TAG: &str = "from_a_newer_host";
    const FUTURE_PLAN_VALUE: &str = "_sh.maki/from_a_newer_host";
    const FUTURE_FIELD: &str = "field";
    const STARTED_AT: u64 = 1_700_000_000_000;
    const DURATION_MS: u64 = 1_500;
    const MOVED_AT: u64 = STARTED_AT + DURATION_MS;
    const ENDED_AT: u64 = MOVED_AT + DURATION_MS;
    const PART: &str = "1";
    const INSTRUCTIONS_PATH: &str = "docs/AGENTS.md";
    const INSTRUCTIONS_TEXT: &str = "be brief";
    const TEXT_WITH_INSTRUCTIONS: &str =
        "hello\n\n---\nInstructions from: docs/AGENTS.md\nbe brief";
    const CONTEXT_WINDOW: u32 = 200_000;
    const SEQ: Seq = Seq(7);
    const CHILD_SEQ: Seq = Seq(8);
    const LATER_SEQ: Seq = Seq(9);
    /// No event is sent as `unknown`.
    const NOT_UPDATES: &[&str] = &["unknown"];
    const MAKI_MARK: &str = "sh.maki";
    const UI_UPDATE: &str = "_sh.maki/ui";
    const MESSAGE_COMMITTED_UPDATE: &str = "_sh.maki/message_committed";
    const OTHER_CALL: &str = "toolu_gone";
    const TOOL_BODY_UPDATE: &str = "_sh.maki/tool_body";
    const PART_BODY_UPDATE: &str = "_sh.maki/part_body";
    const DRAFT_UPDATE: &str = "_sh.maki/draft";
    const CWD_UPDATE: &str = "_sh.maki/cwd";
    const TASK_FORGOTTEN_UPDATE: &str = "_sh.maki/task_forgotten";
    const PLAN_FILE_UPDATE: &str = "_sh.maki/plan_file";
    const MCP_UPDATE: &str = "_sh.maki/mcp";
    const SHELL_UPDATE: &str = "_sh.maki/shell";
    const QUOTA_UPDATE: &str = "_sh.maki/quota";
    const PERMISSION_RULES_UPDATE: &str = "_sh.maki/permission_rules";
    const STATE_UPDATE: &str = "state_update";
    const REQUIRES_ACTION: &str = "requires_action";
    const RUNNING: &str = "running";
    const IDLE: &str = "idle";
    const END_TURN: &str = "end_turn";
    const TOKEN_USAGE: &str = "token_usage";
    const USAGE_UPDATE: &str = "usage_update";
    const USER_MESSAGE: &str = "user_message";
    const AGENT_MESSAGE: &str = "agent_message";
    const AGENT_THOUGHT: &str = "agent_thought";
    const SUBAGENT_UPDATE: &str = "subagent_update";
    const SESSION_MESSAGE: &str = "session_message";
    const TOOL_CALL_UPDATE: &str = "tool_call_update";
    const TERMINAL_UPDATE: &str = "terminal_update";
    const TERMINAL_OUTPUT_CHUNK: &str = "terminal_output_chunk";
    const COMPACTION_UPDATE: &str = "compaction_update";
    const DIFF_CONTENT: &str = "diff";
    const TERMINAL_CONTENT: &str = "terminal";
    const IMAGE_BLOCK: &str = "image";
    const TEXT_BLOCK: &str = "text";
    const KIND_POINTER: &str = "/update/sessionUpdate";
    const STATE_POINTER: &str = "/update/state";
    const STOP_REASON_POINTER: &str = "/update/stopReason";
    const MESSAGE_POINTER: &str = "/update/messageId";
    const CONTENT_POINTER: &str = "/update/content";
    const CONTENT_TYPE_POINTER: &str = "/update/content/0/type";
    const CONTENT_TEXT_POINTER: &str = "/update/content/0/content/text";
    const PATCH_POINTER: &str = "/update/content/0/patch/text";
    const TITLE_POINTER: &str = "/update/title";
    const RAW_OUTPUT_POINTER: &str = "/update/rawOutput";
    const LOCATION_PATH_POINTER: &str = "/update/locations/0/path";
    const LOCATION_LINE_POINTER: &str = "/update/locations/0/line";
    const TERMINAL_DATA_POINTER: &str = "/update/data";
    const TERMINAL_OUTPUT_POINTER: &str = "/update/output/data";
    const DESCRIPTION_POINTER: &str = "/update/description";
    const COMPACTION_ID_POINTER: &str = "/update/compactionId";
    const PLAN_STATUS_POINTER: &str = "/update/plan/entries/0/status";
    const PLAN_PRIORITY_POINTER: &str = "/update/plan/entries/0/priority";
    const UPDATE_META_POINTER: &str = "/update/_meta";
    const CURSOR_ID_POINTER: &str = "/update/cursorId";
    const ANCHOR_TYPE_POINTER: &str = "/update/anchor/type";
    const FORK_POINTER: &str = "/update/capabilities/fork";
    const CANCEL_POINTER: &str = "/update/capabilities/cancel";
    const SEND_POINTER: &str = "/update/capabilities/_meta/sh.maki~1subagent_send";
    const CAPABILITIES_POINTER: &str = "/update/capabilities";
    const SESSION_POINTER: &str = "/sessionId";
    const CURSOR_UPDATE: &str = "cursor_update";
    const REPLAY_COMPLETE: &str = "replay_complete";
    const USER_ANCHOR: &str = "user_message";
    const AGENT_ANCHOR: &str = "agent_message";
    const PATH_FIELD: &str = "path";
    const OFFSET_FIELD: &str = "offset";
    const LINE_FIELD: &str = "line";
    const READ_OFFSET: u32 = 5;
    const AUTH_REQUIRED: i32 = -32000;
    const ERROR_STOP: &str = "error";
    const CANCELLED_STOP: &str = "cancelled";
    const ERROR_CODE_POINTER: &str = "/update/error/code";
    const CHILD_STOP_POINTER: &str = "/update/state/stopReason";
    const CHILD_ERROR_POINTER: &str = "/update/state/error/message";
    const FIRST_BACKGROUND_POINTER: &str = "/update/background/0";
    const EXIT_STATUS_POINTER: &str = "/update/exitStatus";
    const TERMINAL_WORK: &str = "terminal";
    const TOOL_CALL_WORK: &str = "tool_call";
    const TERMINAL_ID_FIELD: &str = "terminalId";
    const TOOL_CALL_ID_FIELD: &str = "toolCallId";

    fn root() -> SessionId {
        SessionId(ROOT.into())
    }

    fn own() -> SubscriptionId {
        SubscriptionId(OWN.into())
    }

    fn other() -> SubscriptionId {
        SubscriptionId(OTHER.into())
    }

    fn call() -> ToolCallId {
        ToolCallId(CALL.into())
    }

    fn message() -> MessageId {
        MessageId(MESSAGE.into())
    }

    fn item() -> QueueItemId {
        QueueItemId(ITEM.into())
    }

    fn ask_id() -> AskId {
        AskId(ASK.into())
    }

    fn child_origin() -> Origin {
        Origin {
            parent_tool_call: call(),
            child: SessionId(CHILD.into()),
            depth: 1,
        }
    }

    fn totals() -> SessionTotals {
        SessionTotals {
            usage: TokenUsage {
                input: 100,
                output: 20,
                cache_creation: 5,
                cache_read: 50,
            },
            cost: Some(0.25),
            list_cost: Some(0.5),
        }
    }

    fn line(text: &str) -> StyledLine {
        StyledLine {
            spans: vec![StyledSpan {
                text: text.into(),
                style: SpanStyle::Named { name: STYLE.into() },
            }],
            layout: None,
        }
    }

    fn user(id: &str, text: &str) -> CommittedMessage {
        CommittedMessage {
            id: MessageId(id.into()),
            message: Message::user(text.into()),
        }
    }

    fn assistant(id: &str, text: &str) -> CommittedMessage {
        CommittedMessage {
            id: MessageId(id.into()),
            message: Message {
                role: Role::Assistant,
                content: vec![MsgBlock::Text { text: text.into() }],
                ..Message::default()
            },
        }
    }

    fn thinking_assistant(id: &str) -> CommittedMessage {
        let mut committed = assistant(id, REPLY);
        committed.message.content.insert(
            0,
            MsgBlock::Thinking {
                thinking: THOUGHT.into(),
                signature: None,
                reasoning_id: None,
                progress_update: false,
            },
        );
        committed
    }

    fn user_with_image(id: &str) -> CommittedMessage {
        let mut committed = user(id, TEXT);
        committed
            .message
            .content
            .push(MsgBlock::image(ImageSource::new(
                ImageMediaType::Png,
                Arc::from(IMAGE_DATA),
            )));
        committed
    }

    fn pixels() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA))
    }

    /// The result of [`CALL`], with an image linked to `linked`.
    fn result_with_image(linked: Option<&str>) -> CommittedMessage {
        CommittedMessage {
            id: MessageId(MESSAGE.into()),
            message: Message {
                content: vec![
                    MsgBlock::tool_result(CALL, TEXT, false),
                    MsgBlock::Image {
                        source: pixels(),
                        tool_use_id: linked.map(str::to_owned),
                    },
                ],
                ..Message::default()
            },
        }
    }

    fn images_shown(update: &Value) -> usize {
        update
            .pointer(CONTENT_POINTER)
            .and_then(Value::as_array)
            .map_or(0, |content| {
                content
                    .iter()
                    .filter(|item| item[CONTENT][TYPE] == json!(IMAGE_BLOCK))
                    .count()
            })
    }

    fn plugin_ask() -> Ask {
        Ask::Plugin {
            plugin: TOOL.into(),
            payload: json!({ TEXT: TEXT }),
        }
    }

    /// Asked by the call, like the `question` tool.
    fn call_ask() -> Ask {
        Ask::Question {
            questions: Vec::new(),
            tool_call: Some(call()),
        }
    }

    fn subagent(ended: Option<SubagentEnd>) -> SessionEvent {
        SessionEvent::Subagent {
            origin: child_origin(),
            name: AGENT.into(),
            prompt: Some(TEXT.into()),
            model: Some(MODEL.into()),
            parent_call: Some(call()),
            options: Some(SubagentOptions {
                thinking: THINKING.into(),
                fast: true,
            }),
            started_at: STARTED_AT,
            context_tokens: Some(1000),
            ended,
            plugin: Some(PLUGIN.into()),
        }
    }

    fn usage_event() -> SessionEvent {
        SessionEvent::Usage {
            message: message(),
            model: MODEL.into(),
            turn: totals(),
            totals: totals(),
            context_size: Some(1000),
            context_window: CONTEXT_WINDOW,
            stop_reason: Some(StopReason::ToolUse),
        }
    }

    fn run_started() -> SessionEvent {
        SessionEvent::RunStarted {
            run: RunId(RUN.into()),
            cause: RunCause::Prompt {
                items: vec![item()],
            },
        }
    }

    fn run_ended(reason: DoneReason) -> SessionEvent {
        SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome: RunOutcome::Done {
                reason,
                num_turns: 3,
            },
            spent: totals(),
        }
    }

    fn tool_call(tool: &str, raw_input: Option<Value>, output: Option<ToolOutput>) -> SessionEvent {
        SessionEvent::ToolCall {
            call: ToolCall {
                id: call(),
                tool: tool.into(),
                status: if output.is_some() {
                    ToolStatus::Done
                } else {
                    ToolStatus::Running
                },
                summary: Some(TEXT.into()),
                raw_input,
                annotation: None,
                allowed_by: None,
                written_path: None,
                backgrounded: false,
                parts: Vec::new(),
                output: output.map(Arc::new),
                header: Some(line(TEXT)),
                duration_ms: Some(DURATION_MS),
                moved_at: Some(MOVED_AT),
                ended_at: Some(ENDED_AT),
            },
        }
    }

    fn output(text: &str, instructions: Vec<InstructionFile>) -> ToolOutput {
        ToolOutput {
            text: text.into(),
            content: None,
            instructions,
            images: Vec::new(),
        }
    }

    fn instructions() -> Vec<InstructionFile> {
        vec![InstructionFile {
            path: INSTRUCTIONS_PATH.into(),
            content: INSTRUCTIONS_TEXT.into(),
        }]
    }

    fn part_body(patch: ToolBodyPatch) -> SessionEvent {
        SessionEvent::PartBody {
            call: call(),
            part: PART.into(),
            body: patch,
        }
    }

    fn body(patch: ToolBodyPatch) -> SessionEvent {
        SessionEvent::ToolBody {
            call: call(),
            body: patch,
        }
    }

    fn spliced(start: u32, end: u32, texts: &[&str]) -> ToolBodyPatch {
        ToolBodyPatch::Splice {
            head: 0,
            start,
            end,
            lines: texts.iter().map(|text| line(text)).collect(),
        }
    }

    fn background_task() -> BackgroundTask {
        BackgroundTask {
            call: call(),
            tool: TOOL.into(),
            name: TEXT.into(),
            status: ToolStatus::Running,
            started_at: STARTED_AT,
        }
    }

    fn plugin_draft() -> SessionEvent {
        SessionEvent::Draft {
            text: TEXT.into(),
            writers: Some(DraftWriters::Agent),
        }
    }

    fn moved_folder() -> SessionEvent {
        SessionEvent::Cwd { cwd: CWD.into() }
    }

    fn task_forgotten() -> SessionEvent {
        SessionEvent::TaskForgotten {
            call: call(),
            part: None,
        }
    }

    fn plan_file() -> SessionEvent {
        SessionEvent::PlanFile {
            path: Some(CWD.into()),
            shown: true,
            content: Some(TEXT.into()),
        }
    }

    fn mcp_servers() -> SessionEvent {
        SessionEvent::Mcp {
            servers: vec![McpServer {
                name: TOOL.into(),
                status: McpStatus::Connected {
                    tools: 3,
                    prompts: 2,
                },
                transport: Some(TEXT.into()),
            }],
            error: Some(TEXT.into()),
        }
    }

    fn shell(update: ShellUpdate) -> SessionEvent {
        SessionEvent::Shell {
            id: ShellId(ITEM.into()),
            update,
        }
    }

    fn shell_started() -> SessionEvent {
        shell(ShellUpdate::Started {
            command: TEXT.into(),
            hide_from_model: true,
            after: Some(message()),
        })
    }

    fn quota() -> SessionEvent {
        SessionEvent::Quota {
            providers: vec![ProviderQuota {
                provider: TEXT.into(),
                state: QuotaState::Ready {
                    plan: Some(TEXT.into()),
                    limits: Vec::new(),
                    models_today: Vec::new(),
                },
            }],
        }
    }

    fn permission_rules() -> SessionEvent {
        SessionEvent::PermissionRules(PermissionRules {
            rules: vec![PermissionRule {
                layer: RuleLayer::Global,
                tool: TOOL.into(),
                scope: Some(TEXT.into()),
                effect: RuleEffect::Deny,
            }],
            project_read_only: true,
            error: None,
        })
    }

    fn compaction_started() -> SessionEvent {
        SessionEvent::Compaction {
            stage: CompactionStage::Started { auto: true },
        }
    }

    fn compaction_done() -> SessionEvent {
        SessionEvent::Compaction {
            stage: CompactionStage::Done {
                context_size_before: 150_000,
                context_size_after: 20_000,
                context_window: CONTEXT_WINDOW,
                summary: TEXT.into(),
                duration_ms: 1500,
                plugin: None,
            },
        }
    }

    fn at(origin: Option<Origin>, by: Option<SubscriptionId>, event: SessionEvent) -> Sequenced {
        Sequenced {
            seq: SEQ,
            origin,
            by,
            event,
        }
    }

    /// A connection: its view of the session and its encoder.
    struct Wired {
        view: SessionView,
        encoder: Encoder,
    }

    impl Wired {
        fn new(peer: Peer) -> Self {
            Self::able(peer, Abilities::default())
        }

        fn able(peer: Peer, abilities: Abilities) -> Self {
            Self {
                view: SessionView::default(),
                encoder: Encoder::new(
                    root(),
                    own(),
                    peer,
                    CWD.into(),
                    Some(HOME.into()),
                    abilities,
                ),
            }
        }

        fn send(&mut self, sequenced: &Sequenced) -> Vec<Wire> {
            self.view.apply(sequenced);
            self.encoder.encode(&self.view, sequenced)
        }

        fn event(&mut self, event: SessionEvent) -> Vec<Value> {
            updates(&self.send(&at(None, None, event)))
        }

        fn event_at(&mut self, seq: Seq, origin: Option<Origin>, event: SessionEvent) -> Value {
            let sequenced = Sequenced {
                seq,
                origin,
                by: None,
                event,
            };
            updates(&self.send(&sequenced)).remove(0)
        }
    }

    /// At least one of every event, and one of each way an event maps.
    fn examples() -> Vec<SessionEvent> {
        vec![
            run_started(),
            run_ended(DoneReason::MaxTurns),
            SessionEvent::RunEnded {
                run: RunId(RUN.into()),
                outcome: RunOutcome::Error(Failure {
                    message: TEXT.into(),
                    kind: FailureKind::Auth,
                }),
                spent: totals(),
            },
            SessionEvent::MessageChunk {
                message: message(),
                kind: ChunkKind::Text,
                delta: TEXT.into(),
            },
            SessionEvent::MessageChunk {
                message: message(),
                kind: ChunkKind::Thinking,
                delta: TEXT.into(),
            },
            SessionEvent::MessageChunk {
                message: message(),
                kind: ChunkKind::Progress,
                delta: TEXT.into(),
            },
            SessionEvent::MessageChunk {
                message: message(),
                kind: ChunkKind::Unknown(json!(FUTURE_TAG)),
                delta: TEXT.into(),
            },
            SessionEvent::MessageCommitted(user(MESSAGE, TEXT)),
            SessionEvent::MessageCommitted(thinking_assistant(REPLY_MESSAGE)),
            tool_call(GREP_TOOL, Some(json!({ TEXT: TEXT })), None),
            body(ToolBodyPatch::Replace {
                head: 1,
                lines: vec![line(TEXT), line(TEXT)],
            }),
            body(ToolBodyPatch::Append {
                lines: vec![line(TEXT)],
            }),
            body(spliced(1, 2, &[NEXT_TEXT])),
            body(spliced(1, 1, &[])),
            body(ToolBodyPatch::Unknown(json!({ TYPE: FUTURE_TAG }))),
            tool_call(
                GREP_TOOL,
                Some(json!({ TEXT: TEXT })),
                Some(output(TEXT, instructions())),
            ),
            tool_call(TOOL, Some(json!({ COMMAND_FIELD: TEXT })), None),
            body(ToolBodyPatch::Append {
                lines: vec![line(TEXT)],
            }),
            body(ToolBodyPatch::Replace {
                head: 1,
                lines: vec![line(TEXT), line(TEXT)],
            }),
            body(spliced(1, 2, &[NEXT_TEXT])),
            body(spliced(1, 1, &[])),
            part_body(ToolBodyPatch::Replace {
                head: 1,
                lines: vec![line(TEXT), line(TEXT)],
            }),
            part_body(spliced(1, 2, &[NEXT_TEXT])),
            part_body(ToolBodyPatch::Append {
                lines: vec![line(TEXT)],
            }),
            SessionEvent::ToolMovable {
                call: call(),
                movable: true,
            },
            SessionEvent::Ask {
                id: ask_id(),
                ask: plugin_ask(),
            },
            SessionEvent::AskResolved {
                id: ask_id(),
                resolver: AskResolver::Answered,
            },
            SessionEvent::Retry {
                attempt: 1,
                delay_ms: 500,
                message: TEXT.into(),
            },
            SessionEvent::Steered {
                kind: SteerKind::Continued,
                text: TEXT.into(),
                item: Some(item()),
            },
            SessionEvent::Observation {
                text: TEXT.into(),
                detail: Some(TEXT.into()),
                markdown: true,
                end: Some(TaskEnd::Finished),
            },
            SessionEvent::PromptProgress {
                processed: 10,
                total: 20,
                cache: 5,
            },
            SessionEvent::Background {
                tasks: vec![background_task()],
            },
            SessionEvent::Queue {
                items: vec![QueueItem {
                    id: item(),
                    by: Some(own()),
                    work: QueuedWork::Compact { instructions: None },
                    steer: false,
                }],
            },
            SessionEvent::ItemDropped {
                item: item(),
                reason: DropReason::Failed {
                    message: TEXT.into(),
                },
            },
            usage_event(),
            SessionEvent::Notice { text: TEXT.into() },
            SessionEvent::Plan {
                entries: vec![PlanEntry {
                    content: TEXT.into(),
                    status: PlanStatus::InProgress,
                    priority: PlanPriority::High,
                }],
            },
            SessionEvent::Models {
                models: vec![ModelInfo { spec: MODEL.into() }],
            },
            SessionEvent::Config {
                config: SessionConfig {
                    model: MODEL.into(),
                    mode: Mode::Build,
                    thinking: Some(THINKING.into()),
                    fast: false,
                    yolo: true,
                    workflow: false,
                    context_window: None,
                },
            },
            SessionEvent::Models {
                models: vec![ModelInfo { spec: MODEL.into() }],
            },
            SessionEvent::Commands {
                commands: vec![CommandInfo {
                    name: TOOL.into(),
                    description: TEXT.into(),
                    hint: Some(TEXT.into()),
                    ..CommandInfo::default()
                }],
            },
            SessionEvent::Keymaps {
                keymaps: vec![Keymap {
                    id: 4,
                    key: KEY.into(),
                    mode: TEXT.into(),
                    buf: Some(BufId(1)),
                    plugin: PLUGIN.into(),
                    desc: TEXT.into(),
                }],
            },
            SessionEvent::Hints {
                hints: vec![Hint {
                    plugin: PLUGIN.into(),
                    session: None,
                    keys: vec![KeyHint {
                        key: KEY.into(),
                        label: TEXT.into(),
                    }],
                }],
                segments: vec![Segment {
                    plugin: PLUGIN.into(),
                    id: TEXT.into(),
                    session: Some(root()),
                    text: TEXT.into(),
                    style: STYLE.into(),
                }],
            },
            SessionEvent::Title { title: TEXT.into() },
            SessionEvent::Draft {
                text: TEXT.into(),
                writers: None,
            },
            plugin_draft(),
            moved_folder(),
            task_forgotten(),
            plan_file(),
            mcp_servers(),
            shell_started(),
            shell(ShellUpdate::Output { delta: TEXT.into() }),
            shell(ShellUpdate::Ended(ShellEnd {
                status: ToolStatus::Error,
                message: Some(TEXT.into()),
            })),
            quota(),
            permission_rules(),
            SessionEvent::Btw {
                id: BtwId(BTW.into()),
                update: BtwUpdate::Chunk {
                    kind: ChunkKind::Text,
                    delta: TEXT.into(),
                },
            },
            SessionEvent::Clients {
                clients: Vec::new(),
            },
            SessionEvent::Tools {
                tools: vec![ToolInfo { name: TOOL.into() }],
            },
            subagent(Some(SubagentEnd {
                status: SubagentStatus::Done,
                summary: Some(REPLY.into()),
                ended_at: Some(ENDED_AT),
            })),
            compaction_started(),
            compaction_done(),
            SessionEvent::HistoryReset {
                keep_through: Some(message()),
                messages: vec![user(REPLY_MESSAGE, REPLY)],
            },
            SessionEvent::ReplayComplete,
            SessionEvent::Ui {
                request: UiRequest::Flash { text: TEXT.into() },
            },
            SessionEvent::SessionEnded {
                reason: EndReason::Failed,
                failure: Some(Failure {
                    message: TEXT.into(),
                    kind: FailureKind::Other,
                }),
                totals: totals(),
            },
            SessionEvent::Unknown(json!({ TYPE: FUTURE_TAG, FUTURE_FIELD: TEXT })),
        ]
    }

    fn updates(wire: &[Wire]) -> Vec<Value> {
        wire.iter()
            .filter_map(|wire| match wire {
                Wire::Update(notification) => Some(serde_json::to_value(notification).unwrap()),
                _ => None,
            })
            .collect()
    }

    fn kinds(updates: &[Value]) -> Vec<&str> {
        updates
            .iter()
            .filter_map(|update| update.pointer(KIND_POINTER)?.as_str())
            .collect()
    }

    fn states(updates: &[Value]) -> Vec<&str> {
        updates
            .iter()
            .filter(|update| update.pointer(KIND_POINTER) == Some(&json!(STATE_UPDATE)))
            .filter_map(|update| update.pointer(STATE_POINTER)?.as_str())
            .collect()
    }

    fn round_trip(wired: &mut Wired, decoder: &Decoder, sequenced: &Sequenced) -> Vec<Sequenced> {
        updates(&wired.send(sequenced))
            .iter()
            .filter_map(|params| decoder.decode(params).unwrap())
            .collect()
    }

    #[test]
    fn the_examples_cover_every_event() {
        let covered: BTreeSet<String> = examples()
            .iter()
            .filter_map(|event| {
                serde_json::to_value(event).unwrap()[TYPE]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        let missing: Vec<&str> = SessionEvent::VARIANTS
            .iter()
            .copied()
            .filter(|name| !NOT_UPDATES.contains(name) && !covered.contains(*name))
            .collect();
        assert_eq!(missing, Vec::<&str>::new());
    }

    /// No `Subagent` announces the child first: each of its events names
    /// its origin, as one does to a decoder that resumed past the
    /// announcement.
    #[test_case(None ; "root")]
    #[test_case(Some(child_origin()) ; "subagent")]
    fn every_event_round_trips_for_a_maki_peer(origin: Option<Origin>) {
        let mut wired = Wired::new(Peer::Maki);
        let decoder = Decoder::new(root());
        for event in examples() {
            let sequenced = at(origin.clone(), Some(other()), event);
            assert_eq!(round_trip(&mut wired, &decoder, &sequenced), [sequenced]);
        }
    }

    #[test_case(Fixture::BackgroundWake ; "background_wake")]
    #[test_case(Fixture::Subagent ; "subagent")]
    #[test_case(Fixture::RetryMidStream ; "retry_mid_stream")]
    #[test_case(Fixture::Cancel ; "cancel")]
    fn a_recorded_session_round_trips_for_a_maki_peer(fixture: Fixture) {
        let log = load(fixture);
        let mut wired = Wired::new(Peer::Maki);
        let decoder = Decoder::new(root());
        let decoded: Vec<Sequenced> = log
            .iter()
            .flat_map(|sequenced| round_trip(&mut wired, &decoder, sequenced))
            .collect();
        assert_eq!(decoded, log);
    }

    #[test]
    fn a_child_update_without_its_origin_is_refused() {
        let mut wired = Wired::new(Peer::Maki);
        let event = at(
            Some(child_origin()),
            None,
            SessionEvent::Notice { text: TEXT.into() },
        );
        let mut params = updates(&wired.send(&event)).remove(0);
        params[META].as_object_mut().unwrap().remove(ORIGIN_KEY);
        assert!(matches!(
            Decoder::new(root()).decode(&params),
            Err(DecodeError::UnknownSession(session)) if session == CHILD
        ));
    }

    #[test]
    fn a_body_patch_never_overwrites_the_call_in_meta() {
        let mut wired = Wired::new(Peer::Maki);
        let upsert = wired.event(tool_call(GREP_TOOL, None, None)).remove(0);
        let patch = wired
            .event(body(ToolBodyPatch::Replace {
                head: 0,
                lines: vec![line(TEXT)],
            }))
            .remove(0);
        let keys = |update: &Value| -> Vec<String> {
            update
                .pointer(UPDATE_META_POINTER)
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        assert_eq!(
            kinds(&[upsert.clone(), patch.clone()]),
            [TOOL_CALL_UPDATE, TOOL_CALL_UPDATE]
        );
        assert_eq!(keys(&upsert), [CALL_KEY]);
        assert_eq!(keys(&patch), [BODY_KEY]);
    }

    #[test]
    fn a_plain_peer_never_sees_a_maki_extension() {
        let mut wired = Wired::new(Peer::Plain);
        for event in examples() {
            for update in updates(&wired.send(&at(None, Some(other()), event))) {
                assert!(!update.to_string().contains(MAKI_MARK), "{update}");
            }
        }
    }

    #[test]
    fn a_reset_reaches_a_plain_peer_as_what_it_changed() {
        let mut wired = Wired::new(Peer::Plain);
        for committed in [user(MESSAGE, TEXT), assistant(REPLY_MESSAGE, REPLY)] {
            wired.event(SessionEvent::MessageCommitted(committed));
        }
        let reset = SessionEvent::HistoryReset {
            keep_through: Some(message()),
            messages: Vec::new(),
        };

        let replayed = wired.event(reset);

        let told: Vec<Value> = replayed
            .iter()
            .map(|update| {
                json!([
                    update.pointer(KIND_POINTER),
                    update.pointer(MESSAGE_POINTER),
                    update.pointer(CONTENT_POINTER),
                ])
            })
            .collect();
        assert_eq!(told, [json!([AGENT_MESSAGE, REPLY_MESSAGE, []])]);
    }

    /// A compaction sends all it leaves, and a plain client still has the turns
    /// it kept, with the image of their call.
    #[test]
    fn a_reset_tells_a_plain_peer_no_kept_turn_twice() {
        let mut wired = Wired::able(Peer::Plain, forking());
        wired.event(SessionEvent::MessageCommitted(user(CUT_MESSAGE, TEXT)));
        let kept = call_with_image();
        for committed in kept.clone() {
            wired.event(SessionEvent::MessageCommitted(committed));
        }

        let reset = SessionEvent::HistoryReset {
            keep_through: None,
            messages: once(user(SUMMARY_MESSAGE, NEXT_TEXT)).chain(kept).collect(),
        };
        let told = wired.event(reset.clone());

        let upserts: Vec<(Option<&str>, Option<&str>)> = told
            .iter()
            .map(|update| {
                (
                    update.pointer(KIND_POINTER),
                    update.pointer(MESSAGE_POINTER),
                )
            })
            .map(|(kind, message)| {
                (
                    kind.and_then(Value::as_str),
                    message.and_then(Value::as_str),
                )
            })
            .filter(|(kind, _)| *kind != Some(CURSOR_UPDATE))
            .collect();
        let cut_and_new = [CUT_MESSAGE, SUMMARY_MESSAGE];
        let cut_and_new = cut_and_new.map(|id| (Some(USER_MESSAGE), Some(id)));
        assert_eq!(upserts, cut_and_new);
        assert!(wired.event(reset).is_empty());
    }

    #[test]
    fn a_replay_keeps_thoughts_and_images() {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(SessionEvent::MessageCommitted(thinking_assistant(MESSAGE)));
        let reset = SessionEvent::HistoryReset {
            keep_through: None,
            messages: vec![thinking_assistant(REPLY_MESSAGE), user_with_image(MESSAGE)],
        };

        let replayed = wired.event(reset);

        assert_eq!(
            kinds(&replayed),
            [AGENT_THOUGHT, AGENT_MESSAGE, USER_MESSAGE]
        );
        let blocks = replayed[2].pointer(CONTENT_POINTER).unwrap();
        assert_eq!(blocks[0][TYPE], json!(TEXT_BLOCK));
        assert_eq!(blocks[1][TYPE], json!(IMAGE_BLOCK));
    }

    /// A call that carries its images has shown them before its result
    /// commits. An upsert is a patch, so a later one repeats none.
    #[test_case(None, Vec::new(), 0, &[TOOL_CALL_UPDATE] ; "beside_its_text")]
    #[test_case(Some(ToolContent::Image { image: Image::from(&pixels()) }), Vec::new(), 1, &[] ; "an_image_output")]
    #[test_case(None, vec![Image::from(&pixels())], 1, &[] ; "a_moved_calls_final_result")]
    fn a_plain_peer_sees_a_tools_image_under_its_call(
        content: Option<ToolContent>,
        images: Vec<Image>,
        at_its_end: usize,
        with_its_result: &[&str],
    ) {
        let done = tool_call(
            GREP_TOOL,
            None,
            Some(ToolOutput {
                content,
                images,
                ..output(TEXT, Vec::new())
            }),
        );
        let mut wired = Wired::able(Peer::Plain, forking());

        let ended = wired.event(done.clone());
        assert_eq!(images_shown(&ended[0]), at_its_end);

        let committed = wired.event(SessionEvent::MessageCommitted(result_with_image(Some(
            CALL,
        ))));
        assert_eq!(kinds(&committed), with_its_result);

        let told_again = wired.event(done);
        assert_eq!(told_again[0].pointer(CONTENT_POINTER), None);
        for update in &committed {
            assert_eq!(images_shown(update), 1);
            assert_eq!(
                update.pointer(CONTENT_TEXT_POINTER),
                Some(&json!(FENCED_TEXT))
            );
        }
    }

    /// A reply that makes [`CALL`], and its result with an image.
    fn call_with_image() -> [CommittedMessage; 2] {
        let mut calling = assistant(REPLY_MESSAGE, REPLY);
        calling
            .message
            .content
            .push(MsgBlock::tool_use(CALL, GREP_TOOL, json!({ TEXT: TEXT })));
        [calling, result_with_image(Some(CALL))]
    }

    /// The fold of a stored session has no calls, so the call is told as the
    /// transcript has it.
    #[test_case(1 ; "once")]
    #[test_case(2 ; "its_id_used_again")]
    fn a_replay_shows_a_stored_tools_image_under_its_call(calls: usize) {
        let mut wired = Wired::able(Peer::Plain, forking());

        let replayed = wired.event(SessionEvent::HistoryReset {
            keep_through: None,
            messages: vec![call_with_image(); calls].concat(),
        });

        assert_eq!(
            kinds(&replayed),
            [AGENT_MESSAGE, TOOL_CALL_UPDATE].repeat(calls)
        );
        for told in replayed.iter().skip(1).step_by(2) {
            assert_eq!(told.pointer(TITLE_POINTER), Some(&json!(GREP_TOOL)));
            assert_eq!(
                told.pointer(CONTENT_TEXT_POINTER),
                Some(&json!(FENCED_TEXT))
            );
            assert_eq!(images_shown(told), 1);
        }
    }

    /// The prefix sends the transcript and then the calls.
    #[test_case(None, None ; "in_place")]
    #[test_case(Some(ENDED_AT), Some(FENCED_NEXT_TEXT) ; "moved_and_ended_since")]
    fn a_call_after_its_transcript_sends_only_new_content(
        ended_at: Option<u64>,
        content: Option<&str>,
    ) {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(SessionEvent::HistoryReset {
            keep_through: None,
            messages: call_with_image().to_vec(),
        });
        let mut event = tool_call(GREP_TOOL, None, Some(output(NEXT_TEXT, Vec::new())));
        if let SessionEvent::ToolCall { call } = &mut event {
            call.ended_at = ended_at;
        }

        let upsert = wired.event(event).remove(0);

        let told = upsert.pointer(CONTENT_TEXT_POINTER).and_then(Value::as_str);
        assert_eq!(told, content);
    }

    #[test_case(None ; "stored_before_the_link")]
    #[test_case(Some(OTHER_CALL) ; "its_result_is_gone")]
    fn an_image_of_no_known_call_stays_a_user_message(linked: Option<&str>) {
        let mut wired = Wired::new(Peer::Plain);
        let updates = wired.event(SessionEvent::MessageCommitted(result_with_image(linked)));
        assert_eq!(kinds(&updates), [USER_MESSAGE]);
    }

    #[test]
    fn a_maki_peer_reads_a_tools_image_from_the_event() {
        let mut wired = Wired::new(Peer::Maki);
        let sequenced = at(
            None,
            None,
            SessionEvent::MessageCommitted(result_with_image(Some(CALL))),
        );
        let sent = updates(&wired.send(&sequenced));
        assert_eq!(kinds(&sent), [MESSAGE_COMMITTED_UPDATE]);
        let decoded = Decoder::new(root()).decode(&sent[0]).unwrap();
        assert_eq!(decoded, Some(sequenced));
    }

    #[test_case(false, &[], &[], &[] ; "idle_stays_idle")]
    #[test_case(true, &[], &[REQUIRES_ACTION], &[RUNNING] ; "a_running_session_waits")]
    #[test_case(true, &[background_task()], &[RUNNING], &[RUNNING] ; "background_work_waits_alone")]
    fn a_plain_peer_hears_what_an_ask_blocks(
        running: bool,
        tasks: &[BackgroundTask],
        asked: &[&str],
        resolved: &[&str],
    ) {
        let mut wired = Wired::new(Peer::Plain);
        if running {
            wired.event(run_started());
        }
        wired.event(SessionEvent::Background {
            tasks: tasks.to_vec(),
        });
        let asked_updates = wired.event(SessionEvent::Ask {
            id: ask_id(),
            ask: call_ask(),
        });
        let resolved_updates = wired.event(SessionEvent::AskResolved {
            id: ask_id(),
            resolver: AskResolver::Answered,
        });
        assert_eq!(states(&asked_updates), asked);
        assert_eq!(states(&resolved_updates), resolved);
    }

    #[test]
    fn an_ask_left_when_the_run_ends_leaves_the_session_idle() {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(run_started());
        wired.event(SessionEvent::Ask {
            id: ask_id(),
            ask: call_ask(),
        });
        let ended = wired.event(run_ended(DoneReason::EndTurn));
        assert_eq!(states(&ended), [IDLE]);
        assert_eq!(states(&wired.event(run_started())), [REQUIRES_ACTION]);
    }

    #[test_case(other(), true ; "another_client_answered")]
    #[test_case(own(), false ; "this_client_answered")]
    fn an_ask_is_put_and_withdrawn_once_another_answered(
        answered_by: SubscriptionId,
        cancelled: bool,
    ) {
        let mut wired = Wired::new(Peer::Plain);
        let asked = wired.send(&at(
            None,
            None,
            SessionEvent::Ask {
                id: ask_id(),
                ask: plugin_ask(),
            },
        ));
        let resolved = wired.send(&at(
            None,
            Some(answered_by),
            SessionEvent::AskResolved {
                id: ask_id(),
                resolver: AskResolver::Answered,
            },
        ));
        assert!(asked.contains(&Wire::Ask {
            id: ask_id(),
            ask: plugin_ask(),
            origin: None,
        }));
        assert_eq!(resolved.contains(&Wire::CancelAsk(ask_id())), cancelled);
    }

    #[test]
    fn a_plain_peer_hears_a_turn_and_the_gauge() {
        let mut wired = Wired::new(Peer::Plain);
        assert_eq!(
            kinds(&wired.event(usage_event())),
            [TOKEN_USAGE, USAGE_UPDATE]
        );
    }

    #[test]
    fn a_plain_peer_hears_what_a_subagent_was_sent_once() {
        let mut wired = Wired::new(Peer::Plain);
        let announced = wired.event(subagent(None));
        let again = wired.event(subagent(None));
        assert_eq!(kinds(&announced), [SUBAGENT_UPDATE, SESSION_MESSAGE]);
        assert_eq!(kinds(&again), [SUBAGENT_UPDATE]);
        assert_eq!(announced[0].pointer(DESCRIPTION_POINTER), None);
    }

    #[test_case(Peer::Maki, &[UI_UPDATE] ; "maki")]
    #[test_case(Peer::Plain, &[] ; "plain")]
    fn plugin_ui_reaches_a_maki_peer_alone(peer: Peer, expected: &[&str]) {
        let mut wired = Wired::new(peer);
        let ui = SessionEvent::Ui {
            request: UiRequest::Flash { text: TEXT.into() },
        };
        assert_eq!(kinds(&wired.event(ui)), expected);
    }

    #[test_case(plugin_draft(), DRAFT_UPDATE ; "draft")]
    #[test_case(moved_folder(), CWD_UPDATE ; "cwd")]
    #[test_case(task_forgotten(), TASK_FORGOTTEN_UPDATE ; "task_forgotten")]
    #[test_case(plan_file(), PLAN_FILE_UPDATE ; "plan_file")]
    #[test_case(mcp_servers(), MCP_UPDATE ; "mcp")]
    #[test_case(shell_started(), SHELL_UPDATE ; "shell")]
    #[test_case(quota(), QUOTA_UPDATE ; "quota")]
    #[test_case(permission_rules(), PERMISSION_RULES_UPDATE ; "permission_rules")]
    fn session_state_v2_cannot_say_reaches_a_maki_peer_alone(event: SessionEvent, told: &str) {
        assert_eq!(kinds(&Wired::new(Peer::Maki).event(event.clone())), [told]);
        assert!(Wired::new(Peer::Plain).event(event).is_empty());
    }

    #[test]
    fn a_finished_edit_is_a_diff() {
        let output = ToolOutput {
            text: TEXT.into(),
            content: Some(ToolContent::Diff {
                path: PATH.into(),
                old_text: Some(OLD_TEXT.into()),
                new_text: NEW_TEXT.into(),
                summary: TEXT.into(),
            }),
            ..output(TEXT, Vec::new())
        };
        let mut wired = Wired::new(Peer::Plain);
        let update = wired
            .event(tool_call(GREP_TOOL, None, Some(output)))
            .remove(0);
        assert_eq!(
            update.pointer(CONTENT_TYPE_POINTER),
            Some(&json!(DIFF_CONTENT))
        );
        let patch = update
            .pointer(PATCH_POINTER)
            .and_then(Value::as_str)
            .unwrap();
        assert!(patch.starts_with(GIT_HEADER), "{patch}");
        assert_eq!(update.pointer(RAW_OUTPUT_POINTER), Some(&json!(TEXT)));
    }

    #[test]
    fn finished_output_is_fenced() {
        let output = output(TEXT, Vec::new());
        let mut wired = Wired::new(Peer::Plain);
        let update = wired
            .event(tool_call(GREP_TOOL, None, Some(output)))
            .remove(0);
        assert_eq!(
            update.pointer(CONTENT_TEXT_POINTER),
            Some(&json!(FENCED_TEXT))
        );
        assert_eq!(update.pointer(RAW_OUTPUT_POINTER), Some(&json!(TEXT)));
    }

    /// A plain client knows no `instructions`, so its output reads as it did
    /// when `text` held them.
    #[test]
    fn finished_output_ends_with_the_instructions_it_loaded() {
        let told = |output| {
            let mut wired = Wired::new(Peer::Plain);
            wired.event(tool_call(READ_TOOL, None, Some(output)))
        };
        assert_eq!(
            told(output(TEXT, instructions())),
            told(output(TEXT_WITH_INSTRUCTIONS, Vec::new()))
        );
    }

    #[test_case(Peer::Maki, &[PART_BODY_UPDATE] ; "maki")]
    #[test_case(Peer::Plain, &[] ; "plain")]
    fn a_part_body_reaches_a_maki_peer_alone(peer: Peer, expected: &[&str]) {
        let mut wired = Wired::new(peer);
        let patch = ToolBodyPatch::Replace {
            head: 0,
            lines: vec![line(TEXT)],
        };
        assert_eq!(kinds(&wired.event(part_body(patch))), expected);
    }

    #[test_case(READ_TOOL, json!({ PATH_FIELD: RELATIVE_PATH, OFFSET_FIELD: READ_OFFSET }), Some(READ_OFFSET) ; "read_offset")]
    #[test_case(INSERT_TOOL, json!({ PATH_FIELD: PATH, LINE_FIELD: 0 }), Some(1) ; "insert_at_the_top")]
    #[test_case(READ_TOOL, json!({ PATH_FIELD: PATH }), None ; "no_line")]
    fn a_file_tool_is_located_by_its_input(tool: &str, input: Value, line: Option<u32>) {
        let mut wired = Wired::new(Peer::Plain);
        let update = wired.event(tool_call(tool, Some(input), None)).remove(0);
        assert_eq!(update.pointer(LOCATION_PATH_POINTER), Some(&json!(PATH)));
        assert_eq!(
            update.pointer(LOCATION_LINE_POINTER),
            line.map(|line| json!(line)).as_ref()
        );
    }

    #[test]
    fn bash_output_streams_to_a_terminal() {
        let mut wired = Wired::new(Peer::Plain);
        let started = wired.event(tool_call(TOOL, Some(json!({ COMMAND_FIELD: TEXT })), None));
        let appended = wired.event(body(ToolBodyPatch::Append {
            lines: vec![line(NEXT_TEXT)],
        }));
        assert_eq!(kinds(&started), [TERMINAL_UPDATE, TOOL_CALL_UPDATE]);
        assert_eq!(
            started[1].pointer(CONTENT_TYPE_POINTER),
            Some(&json!(TERMINAL_CONTENT))
        );
        assert_eq!(kinds(&appended), [TERMINAL_OUTPUT_CHUNK]);
        assert_eq!(
            appended[0].pointer(TERMINAL_DATA_POINTER),
            Some(&json!(STANDARD.encode(TERMINAL_TEXT)))
        );
    }

    /// A terminal is set whole, without the head the splice left.
    #[test_case(Peer::Plain ; "plain")]
    #[test_case(Peer::Maki ; "maki")]
    fn a_splice_sets_the_terminal_to_the_whole_output(peer: Peer) {
        let mut wired = Wired::new(peer);
        wired.event(tool_call(TOOL, Some(json!({ COMMAND_FIELD: TEXT })), None));
        wired.event(body(ToolBodyPatch::Replace {
            head: 0,
            lines: vec![line(TEXT), line(TEXT)],
        }));
        let spliced = wired.event(body(ToolBodyPatch::Splice {
            head: 1,
            start: 1,
            end: 2,
            lines: vec![line(NEXT_TEXT)],
        }));
        assert_eq!(kinds(&spliced), [TERMINAL_UPDATE]);
        assert_eq!(
            spliced[0].pointer(TERMINAL_OUTPUT_POINTER),
            Some(&json!(STANDARD.encode(TERMINAL_TEXT)))
        );
    }

    #[test_case(Peer::Plain, &[] ; "plain")]
    #[test_case(Peer::Maki, &[TOOL_BODY_UPDATE] ; "maki")]
    fn a_new_head_alone_sends_no_text(peer: Peer, expected: &[&str]) {
        let mut wired = Wired::new(peer);
        wired.event(tool_call(GREP_TOOL, None, None));
        wired.event(body(ToolBodyPatch::Replace {
            head: 1,
            lines: vec![line(TEXT)],
        }));
        assert_eq!(kinds(&wired.event(body(spliced(1, 1, &[])))), expected);
    }

    #[test_case(ToolBodyPatch::Append { lines: vec![line(NEXT_TEXT)] } ; "appended")]
    #[test_case(spliced(1, 1, &[NEXT_TEXT]) ; "spliced")]
    fn a_changed_body_is_the_whole_body_fenced(patch: ToolBodyPatch) {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(tool_call(GREP_TOOL, None, None));
        wired.event(body(ToolBodyPatch::Replace {
            head: 0,
            lines: vec![line(TEXT)],
        }));
        let appended = wired.event(body(patch));
        assert_eq!(kinds(&appended), [TOOL_CALL_UPDATE]);
        assert_eq!(
            appended[0]
                .pointer(CONTENT_POINTER)
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            appended[0].pointer(CONTENT_TEXT_POINTER),
            Some(&json!(FENCED_BODY))
        );
    }

    #[test]
    fn a_compaction_is_named_by_its_start() {
        let mut wired = Wired::new(Peer::Plain);
        let started = wired.event_at(SEQ, None, compaction_started());
        let child_started = wired.event_at(CHILD_SEQ, Some(child_origin()), compaction_started());
        let done = wired.event_at(LATER_SEQ, None, compaction_done());
        let ids = [&started, &child_started, &done]
            .map(|update| update.pointer(COMPACTION_ID_POINTER).cloned());
        assert_eq!(
            ids,
            [
                Some(json!(format!("{COMPACTION_PREFIX}{}", SEQ.0))),
                Some(json!(format!("{COMPACTION_PREFIX}{}", CHILD_SEQ.0))),
                Some(json!(format!("{COMPACTION_PREFIX}{}", SEQ.0))),
            ]
        );
        assert_eq!(kinds(&[done]), [COMPACTION_UPDATE]);
    }

    #[test]
    fn a_compaction_resumed_past_its_start_is_named_by_its_end() {
        let mut wired = Wired::new(Peer::Plain);
        let done = wired.event_at(LATER_SEQ, None, compaction_done());
        assert_eq!(
            done.pointer(COMPACTION_ID_POINTER),
            Some(&json!(format!("{COMPACTION_PREFIX}{}", LATER_SEQ.0)))
        );
    }

    #[test]
    fn a_plan_value_from_a_newer_host_is_an_extension() {
        let mut wired = Wired::new(Peer::Plain);
        let plan = SessionEvent::Plan {
            entries: vec![PlanEntry {
                content: TEXT.into(),
                status: PlanStatus::Unknown(json!(FUTURE_TAG)),
                priority: PlanPriority::Unknown(json!(FUTURE_TAG)),
            }],
        };
        let update = wired.event(plan).remove(0);
        assert_eq!(
            update.pointer(PLAN_STATUS_POINTER),
            Some(&json!(FUTURE_PLAN_VALUE))
        );
        assert_eq!(
            update.pointer(PLAN_PRIORITY_POINTER),
            Some(&json!(FUTURE_PLAN_VALUE))
        );
    }

    #[test]
    fn a_dropped_prompt_ends_the_turn() {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(run_started());
        let ended = wired.event(run_ended(DoneReason::Dropped)).remove(0);
        assert_eq!(ended.pointer(STOP_REASON_POINTER), Some(&json!(END_TURN)));
    }

    #[test_case(Some(Value::Object(advertised())), Peer::Maki ; "advertised")]
    #[test_case(Some(json!({ EVENTS_CAPABILITY: 0 })), Peer::Plain ; "older_than_any_version")]
    #[test_case(Some(json!({ EVENTS_CAPABILITY: TEXT })), Peer::Plain ; "not_a_version")]
    #[test_case(None, Peer::Plain ; "not_advertised")]
    fn a_peer_reads_extensions_once_it_advertises_them(meta: Option<Value>, peer: Peer) {
        let meta: Option<Meta> = meta.map(|meta| serde_json::from_value(meta).unwrap());
        assert_eq!(Peer::from_capabilities(meta.as_ref()), peer);
    }

    fn forking() -> Abilities {
        Abilities {
            fork: true,
            ..Abilities::default()
        }
    }

    fn cursor_of(updates: &[Value]) -> Option<&Value> {
        updates
            .iter()
            .find(|update| update.pointer(KIND_POINTER) == Some(&json!(CURSOR_UPDATE)))
    }

    #[test_case(SessionEvent::MessageCommitted(user(MESSAGE, TEXT)), MESSAGE, CursorSide::Before, USER_ANCHOR ; "before_a_prompt")]
    #[test_case(SessionEvent::MessageCommitted(thinking_assistant(REPLY_MESSAGE)), REPLY_MESSAGE, CursorSide::After, AGENT_ANCHOR ; "after_a_reply")]
    #[test_case(SessionEvent::HistoryReset { keep_through: None, messages: vec![user(MESSAGE, TEXT)] }, MESSAGE, CursorSide::Before, USER_ANCHOR ; "for_each_replayed_message")]
    fn a_fork_can_cut_at_each_message_it_announces(
        event: SessionEvent,
        message: &str,
        side: CursorSide,
        anchor: &str,
    ) {
        for peer in [Peer::Plain, Peer::Maki] {
            let mut wired = Wired::able(peer, forking());
            let updates = wired.event(event.clone());
            let announced = cursor_of(&updates).expect("a cursor is announced");

            assert_eq!(announced.pointer(ANCHOR_TYPE_POINTER), Some(&json!(anchor)));
            assert_eq!(announced.pointer(FORK_POINTER), Some(&json!({})));
            let id = announced
                .pointer(CURSOR_ID_POINTER)
                .unwrap()
                .as_str()
                .unwrap();
            assert_eq!(
                cursor(id),
                Some(Cursor {
                    message: MessageId(message.into()),
                    side: side.clone(),
                })
            );
        }
    }

    #[test]
    fn a_host_that_cannot_fork_announces_no_cursor() {
        let mut wired = Wired::new(Peer::Plain);
        let updates = wired.event(SessionEvent::MessageCommitted(user(MESSAGE, TEXT)));
        assert_eq!(cursor_of(&updates), None);
    }

    #[test_case("" ; "empty")]
    #[test_case(MESSAGE ; "no_side")]
    #[test_case("sideways:m-1" ; "unknown_side")]
    fn an_id_this_codec_never_made_names_no_cursor(id: &str) {
        assert_eq!(cursor(id), None);
    }

    #[test]
    fn a_call_can_be_cancelled_until_it_ends() {
        let cancelling = Abilities {
            cancel_tool: true,
            ..Abilities::default()
        };
        let mut wired = Wired::able(Peer::Plain, cancelling);
        let running = wired.event(tool_call(GREP_TOOL, None, None)).remove(0);
        assert_eq!(running.pointer(CANCEL_POINTER), Some(&json!({})));

        let output = output(TEXT, Vec::new());
        let done = wired
            .event(tool_call(GREP_TOOL, None, Some(output)))
            .remove(0);
        assert_eq!(done.pointer(CAPABILITIES_POINTER), Some(&Value::Null));
    }

    /// A process is offered on its terminal as well as on its call.
    #[test_case(TOOL, &[TERMINAL_UPDATE, TOOL_CALL_UPDATE] ; "a_process")]
    #[test_case(GREP_TOOL, &[TOOL_CALL_UPDATE] ; "other_work")]
    fn a_moved_call_can_be_cancelled_until_its_end(tool: &str, told: &[&str]) {
        let cancelling = Abilities {
            cancel_tool: true,
            ..Abilities::default()
        };
        let mut wired = Wired::able(Peer::Plain, cancelling);
        let mut tell = |backgrounded| {
            let mut event = tool_call(tool, None, Some(output(TEXT, Vec::new())));
            if let SessionEvent::ToolCall { call } = &mut event {
                call.backgrounded = backgrounded;
            }
            wired.event(event)
        };

        let moved = tell(true);
        let ended = tell(false);

        assert_eq!(kinds(&moved), told);
        assert_eq!(kinds(&ended), told);
        for update in &moved {
            assert_eq!(update.pointer(CANCEL_POINTER), Some(&json!({})));
        }
        for update in &ended {
            assert_eq!(update.pointer(CAPABILITIES_POINTER), Some(&Value::Null));
        }
    }

    #[test]
    fn a_call_is_not_offered_to_cancel_by_a_host_that_cannot() {
        let mut wired = Wired::new(Peer::Plain);
        let running = wired.event(tool_call(GREP_TOOL, None, None)).remove(0);
        assert_eq!(running.pointer(CAPABILITIES_POINTER), None);
    }

    #[test]
    fn each_child_ends_its_replay_before_the_root() {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(subagent(None));
        let updates = wired.event(SessionEvent::ReplayComplete);

        let sessions: Vec<&Value> = updates
            .iter()
            .filter(|update| update.pointer(KIND_POINTER) == Some(&json!(REPLAY_COMPLETE)))
            .filter_map(|update| update.pointer(SESSION_POINTER))
            .collect();
        assert_eq!(sessions, [&json!(CHILD), &json!(ROOT)]);
    }

    #[test]
    fn a_resumed_client_hears_the_state_last() {
        let wired = Wired::new(Peer::Plain);
        let sync = updates(&wired.encoder.current_state(&wired.view));
        assert_eq!(kinds(&sync), [STATE_UPDATE]);
        assert_eq!(states(&sync), [IDLE]);
    }

    #[test]
    fn a_child_call_is_cancelled_through_its_child() {
        let cancelling = Abilities {
            cancel_tool: true,
            ..Abilities::default()
        };
        let mut wired = Wired::able(Peer::Plain, cancelling);
        let called = at(Some(child_origin()), None, tool_call(GREP_TOOL, None, None));
        let running = updates(&wired.send(&called)).remove(0);
        assert_eq!(running.pointer(CAPABILITIES_POINTER), None);
    }

    #[test]
    fn a_reset_withdraws_the_cursors_of_what_it_cut() {
        for peer in [Peer::Plain, Peer::Maki] {
            let mut wired = Wired::able(peer, forking());
            for committed in [user(MESSAGE, TEXT), assistant(REPLY_MESSAGE, REPLY)] {
                wired.event(SessionEvent::MessageCommitted(committed));
            }
            let reset = SessionEvent::HistoryReset {
                keep_through: Some(message()),
                messages: Vec::new(),
            };

            let updates = wired.event(reset);

            let cut = Cursor {
                message: MessageId(REPLY_MESSAGE.into()),
                side: CursorSide::After,
            };
            let withdrawn: Vec<(Option<&Value>, Option<&Value>)> = updates
                .iter()
                .filter(|update| update.pointer(KIND_POINTER) == Some(&json!(CURSOR_UPDATE)))
                .map(|update| {
                    (
                        update.pointer(CURSOR_ID_POINTER),
                        update.pointer(CAPABILITIES_POINTER),
                    )
                })
                .collect();
            assert_eq!(
                withdrawn,
                [(Some(&json!(cursor_id(&cut))), Some(&Value::Null))]
            );
        }
    }

    #[test_case(RunOutcome::Unknown(json!(FUTURE_TAG)) ; "unknown_outcome")]
    #[test_case(RunOutcome::Done { reason: DoneReason::Unknown(json!(FUTURE_TAG)), num_turns: 1 } ; "unknown_reason")]
    #[test_case(RunOutcome::Done { reason: DoneReason::MaxBudget, num_turns: 1 } ; "spent_budget")]
    fn an_end_v2_has_no_reason_for_leaves_it_out(outcome: RunOutcome) {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(run_started());
        let ended = SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome,
            spent: totals(),
        };

        let idle = wired.event(ended).remove(0);

        assert_eq!(idle.pointer(STATE_POINTER), Some(&json!(IDLE)));
        assert_eq!(idle.pointer(STOP_REASON_POINTER), None);
    }

    #[test_case(FailureKind::Auth, AUTH_REQUIRED ; "credentials")]
    #[test_case(FailureKind::Other, INTERNAL_ERROR ; "anything_else")]
    #[test_case(FailureKind::Unknown(json!(FUTURE_TAG)), INTERNAL_ERROR ; "a_kind_from_the_future")]
    fn a_failed_run_says_why(kind: FailureKind, code: i32) {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(run_started());
        let ended = SessionEvent::RunEnded {
            run: RunId(RUN.into()),
            outcome: RunOutcome::Error(Failure {
                message: TEXT.into(),
                kind,
            }),
            spent: totals(),
        };

        let idle = wired.event(ended).remove(0);

        assert_eq!(idle.pointer(STOP_REASON_POINTER), Some(&json!(ERROR_STOP)));
        assert_eq!(idle.pointer(ERROR_CODE_POINTER), Some(&json!(code)));
    }

    #[test]
    fn a_run_the_end_cut_off_is_told_cancelled() {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(run_started());
        let end = SessionEvent::SessionEnded {
            reason: EndReason::Closed,
            failure: None,
            totals: totals(),
        };

        let told = wired.event(end);

        assert_eq!(states(&told), [IDLE]);
        assert_eq!(
            told[0].pointer(STOP_REASON_POINTER),
            Some(&json!(CANCELLED_STOP))
        );
    }

    #[test]
    fn a_failed_child_says_why() {
        let mut wired = Wired::new(Peer::Plain);
        let end = SubagentEnd {
            status: SubagentStatus::Error,
            summary: Some(REPLY.into()),
            ended_at: None,
        };

        let updates = wired.event(subagent(Some(end)));

        let announced = updates
            .iter()
            .find(|update| update.pointer(KIND_POINTER) == Some(&json!(SUBAGENT_UPDATE)))
            .unwrap();
        assert_eq!(
            announced.pointer(CHILD_STOP_POINTER),
            Some(&json!(ERROR_STOP))
        );
        assert_eq!(announced.pointer(CHILD_ERROR_POINTER), Some(&json!(REPLY)));
    }

    #[test]
    fn a_running_child_alone_offers_to_be_prompted() {
        let sending = Abilities {
            subagent_send: true,
            ..Abilities::default()
        };
        let mut wired = Wired::able(Peer::Maki, sending);
        let announced = |updates: Vec<Value>| {
            updates
                .into_iter()
                .find(|update| update.pointer(KIND_POINTER) == Some(&json!(SUBAGENT_UPDATE)))
                .unwrap()
        };

        let running = announced(wired.event(subagent(None)));
        let end = SubagentEnd {
            status: SubagentStatus::Done,
            summary: None,
            ended_at: None,
        };
        let ended = announced(wired.event(subagent(Some(end))));

        assert_eq!(running.pointer(SEND_POINTER), Some(&json!(1)));
        assert_eq!(running.pointer(CANCEL_POINTER), None);
        assert_eq!(ended.pointer(CAPABILITIES_POINTER), Some(&Value::Null));
    }
    #[test_case(TOOL, TERMINAL_WORK, TERMINAL_ID_FIELD ; "a_process")]
    #[test_case(GREP_TOOL, TOOL_CALL_WORK, TOOL_CALL_ID_FIELD ; "other_work")]
    fn background_work_is_listed_by_what_runs_it(tool: &str, kind: &str, id_field: &str) {
        let mut wired = Wired::new(Peer::Plain);
        let task = BackgroundTask {
            tool: tool.into(),
            ..background_task()
        };

        let idle = wired
            .event(SessionEvent::Background { tasks: vec![task] })
            .remove(0);

        let work = idle.pointer(FIRST_BACKGROUND_POINTER).unwrap();
        assert_eq!(work[TYPE], kind);
        assert_eq!(work[id_field], CALL);
    }

    #[test]
    fn a_background_terminal_exits_before_it_leaves_the_list() {
        let mut wired = Wired::new(Peer::Plain);
        wired.event(SessionEvent::Background {
            tasks: vec![background_task()],
        });

        let left = wired.event(SessionEvent::Background { tasks: Vec::new() });

        assert_eq!(kinds(&left), [TERMINAL_UPDATE, STATE_UPDATE]);
        assert!(left[0].pointer(EXIT_STATUS_POINTER).is_some());
    }
}
