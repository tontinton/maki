//! The agent's events as session events. Every `AgentEvent` either becomes
//! `SessionEvent`s in `Projection::agent` or is dropped there with its
//! reason. The projection mints the host's ids through the source it was
//! given, and reads no clock and does no I/O: what the agent never says (the
//! queue items a run runs) the host feeds in as an [`Input`] of its own.
//! The transcript comes from the history's own report of each change, so it
//! is exactly what the agent keeps.

use std::collections::{HashMap, VecDeque};
use std::iter::once;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::tools::is_timeout_annotation;
use maki_agent::types::{TodoItem, TodoPriority, TodoStatus, append_annotation};
use maki_agent::{
    AgentEvent, BufWatch, BufferSnapshot, DoneReason as AgentDoneReason, EndReason as ControlEnd,
    GrepFileEntry, GrepLine as AgentGrepLine, InstructionBlock, PartStatus, RunOrigin, RunTotals,
    SessionControl, SharedBuf, SnapshotLine, SteerKind as AgentSteerKind, SubagentInfo, TaskEnd,
    ToolDoneEvent, ToolOutput as AgentToolOutput, ToolPart as AgentToolPart, ToolStartEvent,
    TurnCompleteEvent, UiWaker, WriteId,
};
use maki_lua::{changed_lines, styled_line};
use maki_protocol::{
    ChunkKind, CommittedMessage, CompactionStage, DoneReason, EndReason, Failure, FailureKind,
    GrepFile, GrepLine, Image, InstructionFile, MessageId, Origin, PlanEntry, PlanPriority,
    PlanStatus, QueueItemId, RunCause, RunId, RunOutcome, SessionEvent, SessionId, SessionTotals,
    SteerKind, StyledLine, Subagent, SubagentEnd, SubagentOptions, SubagentStatus, ToolBodyPatch,
    ToolCall, ToolCallId, ToolContent, ToolOutput, ToolPart, ToolStatus,
};
use maki_providers::{Message, RequestOptions, Role};

/// Events of a nested subagent come up stamped with the top-level subagent
/// above it, so every child the projection sees is one of the root's.
pub(crate) const TOP_LEVEL_DEPTH: u8 = 1;
const MODEL_SPEC_SEPARATOR: &str = "/";
const LINE_SEPARATOR: char = '\n';
const REWIND_MISSED: &str =
    "The rewind was skipped: the history changed before it landed, so pick the point again";
const NUDGED: &str = "Model stalled after tool calls, nudging...";
/// Per session, enough that a part report still on its way finds its call.
const ENDED_CALLS_KEPT: usize = 16;
/// How far a live buffer may fall behind while other events keep coming.
const SAMPLE_EVERY_MS: u64 = 100;

/// One fact the host learned, fed in the order it learned them.
#[derive(Debug)]
pub enum Input<'a> {
    /// An envelope's event, with the subagent stamp it came under, `None`
    /// for the root session's own events.
    Agent {
        event: AgentEvent,
        subagent: Option<Child<'a>>,
        /// Epoch milliseconds the host took it in, by the host's clock.
        at: u64,
    },
    /// The root agent started the run of work the host handed it, so the run
    /// names that work. The host feeds it in place of the agent's
    /// `RunStarted`, and ahead of an error that ended the work before its run
    /// started, so that work still gets its one run.
    Started { cause: RunCause },
}

/// The subagent stamp of an envelope. It holds live handles, so the
/// projection only borrows it.
#[derive(Debug)]
pub struct Child<'a> {
    pub info: &'a SubagentInfo,
    /// Epoch milliseconds of `SessionControl::opened`, by the host's clock.
    pub started_at: u64,
}

/// How a subagent's session ended, read once its stream closed. A failure
/// after a stop or cancel is how the stop reached it, so it reads as
/// cancelled. A close with no report, or with no end written down, reads as
/// done.
fn subagent_end(control: &SessionControl) -> (SubagentStatus, Option<String>) {
    let ended = control.ended().unwrap_or(ControlEnd::Closed);
    let stopped = matches!(ended, ControlEnd::Stopped(_) | ControlEnd::Cancelled);
    match control.result() {
        Some(Ok(answer)) => (SubagentStatus::Done, Some(answer)),
        Some(Err(why)) if stopped => (SubagentStatus::Cancelled, Some(why)),
        Some(Err(why)) => (SubagentStatus::Error, Some(why)),
        None if ended == ControlEnd::Closed => (SubagentStatus::Done, None),
        None => (SubagentStatus::Cancelled, Some(ended.to_string())),
    }
}

/// A projected event and the subagent session it belongs to. The host's log
/// stamps `seq` and `by`.
#[derive(Debug, Clone, PartialEq)]
pub struct Projected {
    pub origin: Option<Origin>,
    pub event: SessionEvent,
}

pub struct Projection<M> {
    mint: M,
    root: Stream,
    /// By the `tool_use` id of the call that opened them.
    subagents: HashMap<String, SubagentSession>,
    /// Every live tool buffer wakes it, so a call that writes while nothing
    /// else happens still reaches the clients.
    waker: UiWaker,
    /// When an event last had every live buffer read, by the host's clock.
    sampled_at: u64,
}

/// What one session of the tree is in the middle of.
#[derive(Default)]
struct Stream {
    run: Option<RunId>,
    /// The message the chunks since the last commit belong to.
    message: Option<MessageId>,
    /// `AutoCompacting` came, so the next compaction started on its own.
    auto_compact: bool,
    /// Calls still open, and moved ones, which can still change.
    calls: HashMap<String, Call>,
    /// The newest moved calls that ended with parts, oldest first. Their
    /// last part report travels apart from their result and may come after
    /// it. Nothing says which report is the last, so a newer call pushes the
    /// oldest out.
    ended: VecDeque<Call>,
    /// The bodies of the calls in `calls`, and of any that reported one
    /// since the last sample.
    bodies: HashMap<String, Body>,
    /// The session's spend so far. The root's counts its descendants' too.
    totals: SessionTotals,
}

impl Stream {
    /// Drops what streamed since the last commit and the calls that will
    /// never report back, as the view does on a `Retry` or `RunEnded`.
    fn drop_in_flight(&mut self) {
        self.message = None;
        self.calls.retain(|_, call| !is_open(&call.told));
    }

    /// The view may drop any ended call on a `HistoryReset`, part bodies
    /// included. A late report then brings the call back, so what was sent of
    /// its parts no longer counts and the next patch is a `Replace`.
    fn reset(&mut self) {
        self.message = None;
        for call in &mut self.ended {
            call.parts.clear();
        }
    }

    fn call(&mut self, id: &str) -> Option<&mut Call> {
        let Self { calls, ended, .. } = self;
        calls
            .get_mut(id)
            .or_else(|| ended.iter_mut().rfind(|call| call.told.id.0 == id))
    }

    /// The call has its result, and only a moved one's parts can still
    /// change.
    fn end_call(&mut self, id: &str) {
        let Some(call) = self
            .calls
            .remove(id)
            .filter(|call| call.moved() && !call.told.parts.is_empty())
        else {
            return;
        };
        if self.ended.len() == ENDED_CALLS_KEPT {
            self.ended.pop_front();
        }
        self.ended.push_back(call);
    }

    /// The id `ReplyStarted` named. Without one, the first chunk of a
    /// message mints it, or the turn's `Usage` when nothing streamed.
    fn message_id(&mut self, mut mint: impl FnMut() -> String) -> MessageId {
        self.message
            .get_or_insert_with(|| MessageId(mint()))
            .clone()
    }

    /// What each live buffer gained since the last look. A call that left
    /// `calls` gets this last look and is forgotten, so its next body
    /// starts with a `Replace`.
    fn sample(&mut self) -> Vec<SessionEvent> {
        let mut events: Vec<SessionEvent> = self
            .bodies
            .iter_mut()
            .filter_map(|(id, body)| Some(tool_body(id, body.sample()?)))
            .collect();
        let calls = self.calls.values_mut().chain(&mut self.ended);
        events.extend(
            calls
                .filter(|call| call.moved())
                .flat_map(Call::sample_parts),
        );
        let calls = &self.calls;
        self.bodies.retain(|id, _| calls.contains_key(id));
        events
    }

    /// The same for one call and its parts.
    fn sample_call(&mut self, id: &str) -> Vec<SessionEvent> {
        let body = self.bodies.get_mut(id).and_then(Body::sample);
        if !self.calls.contains_key(id) {
            self.bodies.remove(id);
        }
        let parts = self
            .call(id)
            .filter(|call| call.moved())
            .map(Call::sample_parts);
        body.map(|patch| tool_body(id, patch))
            .into_iter()
            .chain(parts.into_iter().flatten())
            .collect()
    }

    /// What must land ahead of `event`. Most say nothing of a call, so a
    /// stream of deltas costs no look per delta.
    fn sample_before(&mut self, event: &AgentEvent) -> Vec<SessionEvent> {
        match event {
            AgentEvent::ToolPending { id, .. }
            | AgentEvent::ToolOutput { id, .. }
            | AgentEvent::MovedCallEnded { id, .. }
            | AgentEvent::ToolMovable { id, .. }
            | AgentEvent::ToolParts { id, .. }
            | AgentEvent::PermissionRequest { id, .. }
            | AgentEvent::AllowedByPlugin { id, .. }
            | AgentEvent::ToolSnapshot { id, .. }
            | AgentEvent::ToolHeaderSnapshot { id, .. }
            | AgentEvent::LiveToolBuf { id, .. } => self.sample_call(id),
            AgentEvent::ToolStart(start) => self.sample_call(&start.id),
            AgentEvent::ToolDone(done) => self.sample_call(&done.id),
            // Each may settle or drop any call of the session.
            AgentEvent::Done { .. }
            | AgentEvent::Error { .. }
            | AgentEvent::Retry { .. }
            | AgentEvent::HistoryReplaced { .. }
            | AgentEvent::HistoryCut { .. }
            | AgentEvent::StreamClosed => self.sample(),
            _ => Vec::new(),
        }
    }

    fn body(&mut self, id: &str) -> &mut Body {
        self.bodies.entry(id.to_owned()).or_default()
    }
}

/// A call as the clients were last told, and what they were not.
struct Call {
    told: ToolCall,
    /// How the call ended, when its work beat the receipt here. Told once
    /// the receipt is, or the receipt would open it as moved for good.
    early_end: Option<MovedEnd>,
    /// The annotation it started with. Each result adds its own note to it,
    /// so a moved call's final one takes the place of its receipt's.
    start_note: Option<String>,
    /// The bodies of `told.parts` by part id. Only a moved call shows its
    /// parts, so nothing is sent before the move.
    parts: HashMap<String, Body>,
}

/// How a moved call ended, see [`AgentEvent::MovedCallEnded`].
pub(crate) struct MovedEnd {
    pub(crate) end: TaskEnd,
    pub(crate) done: Option<Box<ToolDoneEvent>>,
    pub(crate) at: u64,
}

/// A call that ran and ended before this process, as its events would have left it.
/// `moved` is when it left its turn, and how it ended then.
pub(crate) fn settled_call(
    start: ToolStartEvent,
    done: ToolDoneEvent,
    moved: Option<(u64, MovedEnd)>,
) -> ToolCall {
    let mut call = Call::new(start.id.clone(), start.tool.to_string());
    call.start(start);
    if let Some((at, _)) = &moved {
        call.leave_turn(*at);
    }
    call.take_result(done, Vec::new());
    if let Some((_, end)) = moved {
        call.end_moved(end);
    }
    call.told
}

impl Call {
    fn new(id: String, tool: String) -> Self {
        Self {
            early_end: None,
            told: ToolCall {
                id: ToolCallId(id),
                tool,
                status: ToolStatus::Pending,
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
            start_note: None,
            parts: HashMap::new(),
        }
    }

    fn event(&self) -> SessionEvent {
        SessionEvent::ToolCall {
            call: self.told.clone(),
        }
    }

    fn start(&mut self, start: ToolStartEvent) {
        // `input` is `raw_input` typed, and only the card drawn beside the agent
        // reads `compact_header`.
        let ToolStartEvent {
            id: _,
            tool,
            summary,
            annotation,
            raw_input,
            render_header,
            input: _,
            compact_header: _,
        } = start;
        self.start_note.clone_from(&annotation);
        let told = &mut self.told;
        told.tool = tool.to_string();
        told.status = ToolStatus::Running;
        told.summary = Some(summary);
        told.header = render_header.as_ref().and_then(header_line);
        told.annotation = annotation;
        told.raw_input = raw_input;
    }

    /// The call left its turn, which lifted its deadline.
    fn leave_turn(&mut self, at: u64) {
        self.told.moved_at = Some(at);
        self.start_note.take_if(|note| is_timeout_annotation(note));
    }

    /// Whether it ever moved, which its final result does not undo.
    fn moved(&self) -> bool {
        self.told.moved_at.is_some()
    }

    /// What a result says of the call, a receipt and a final one alike. A
    /// final one carries no record, so the time the receipt measured stands.
    /// `images` are those no committed message will have.
    fn take_result(&mut self, done: ToolDoneEvent, images: Vec<Image>) {
        let written_path = done.written_path().map(PathBuf::from);
        let ToolDoneEvent {
            id: _,
            tool: _,
            output,
            is_error,
            annotation,
            written_path: _,
            call: record,
            backgrounded: _,
        } = done;
        let told = &mut self.told;
        told.status = if is_error {
            ToolStatus::Error
        } else {
            ToolStatus::Done
        };
        told.annotation.clone_from(&self.start_note);
        if let Some(note) = annotation.or_else(|| output.annotation()) {
            append_annotation(&mut told.annotation, &note);
        }
        if let Some(record) = record {
            let ran = u64::try_from(record.duration.as_millis());
            told.duration_ms = Some(ran.unwrap_or(u64::MAX));
            told.raw_input = Some(record.input);
        }
        told.written_path = written_path;
        told.output = Some(Arc::new(ToolOutput {
            images,
            ..tool_output(&output)
        }));
    }

    /// The end of a moved call. One that left no result keeps its receipt as
    /// its output, the only thing the model ever got for it.
    fn end_moved(&mut self, MovedEnd { end, done, at }: MovedEnd) {
        if let Some(done) = done {
            // The notice to the model is text alone, so no committed message
            // has them.
            let images = images_beside_text(&done.output);
            self.take_result(*done, images);
        }
        let told = &mut self.told;
        told.status = match end {
            TaskEnd::Finished => ToolStatus::Done,
            TaskEnd::Failed | TaskEnd::Lost => ToolStatus::Error,
            TaskEnd::Cancelled => ToolStatus::Cancelled,
        };
        told.backgrounded = false;
        // An end that beat its receipt was taken in before the move.
        told.ended_at = told.moved_at.map(|moved_at| moved_at.max(at));
    }

    fn report_parts(&mut self, parts: Vec<AgentToolPart>) {
        self.parts
            .retain(|id, _| parts.iter().any(|part| part.id == *id));
        for part in &parts {
            if let Some(buf) = &part.body {
                self.parts.entry(part.id.clone()).or_default().watch(buf);
            }
        }
        self.told.parts = parts.into_iter().map(tool_part).collect();
    }

    /// From the move on, what a part writes wakes the host and goes out.
    fn stream_parts(&mut self, waker: &UiWaker, out: &mut Out) {
        for live in self.parts.values().filter_map(|body| body.live.as_ref()) {
            live.buf().wake_on_change(waker);
        }
        for event in self.sample_parts() {
            out.push(event);
        }
    }

    fn sample_parts(&mut self) -> Vec<SessionEvent> {
        let Self { told, parts, .. } = self;
        told.parts
            .iter()
            .filter_map(|part| {
                Some(SessionEvent::PartBody {
                    call: told.id.clone(),
                    part: part.id.clone(),
                    body: parts.get_mut(&part.id)?.sample()?,
                })
            })
            .collect()
    }
}

/// What the clients were last sent of a body, a call's or a part's, and the
/// live buffer it streams from.
#[derive(Default)]
struct Body {
    /// `None` until a patch went, so the first one is a `Replace`.
    sent: Option<SentBody>,
    live: Option<BufWatch>,
}

/// A copy, not the buffer's `Arc`: holding that would make every append to
/// the buffer clone it whole.
struct SentBody {
    head: usize,
    lines: Vec<SnapshotLine>,
    /// The write of the live buffer they came from, `None` for lines that
    /// came as they are.
    write: Option<WriteId>,
}

impl Body {
    /// Every part report names the buffer again, and the one watched already
    /// keeps its place.
    fn watch(&mut self, buf: &Arc<SharedBuf>) {
        let watched = self
            .live
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(live.buf(), buf));
        if !watched {
            self.live = Some(BufWatch::new(Arc::clone(buf)));
        }
    }

    fn sample(&mut self) -> Option<ToolBodyPatch> {
        let (snapshot, write) = self.live.as_mut()?.written()?;
        self.update(snapshot.head, &snapshot.lines, Some(write))
    }

    /// The smallest patch that turns what was sent into `lines`, `None` when
    /// nothing changed. A buffer that was only appended to costs the lines it
    /// gained. Any other is compared line by line, which is less than its
    /// writer spent on setting them all.
    fn update(
        &mut self,
        head: usize,
        lines: &[SnapshotLine],
        write: Option<WriteId>,
    ) -> Option<ToolBodyPatch> {
        let Some(sent) = &mut self.sent else {
            return Some(self.replace(head, lines, write));
        };
        let len = sent.lines.len();
        let only_grew = write.is_some() && sent.write == write;
        let (gone, added) = changed_lines(&sent.lines, lines, if only_grew { len } else { 0 });
        let added = &lines[added];
        let same_head = sent.head == head;
        if same_head && gone.is_empty() && added.is_empty() {
            sent.write = write;
            return None;
        }
        let appends = same_head && gone.start == len;
        if gone == (0..len) && !appends {
            return Some(self.replace(head, lines, write));
        }
        sent.head = head;
        sent.write = write;
        sent.lines.splice(gone.clone(), added.iter().cloned());
        let lines = added.iter().map(styled_line).collect();
        Some(if appends {
            ToolBodyPatch::Append { lines }
        } else {
            ToolBodyPatch::Splice {
                head: saturate(head),
                start: saturate(gone.start),
                end: saturate(gone.end),
                lines,
            }
        })
    }

    fn replace(
        &mut self,
        head: usize,
        lines: &[SnapshotLine],
        write: Option<WriteId>,
    ) -> ToolBodyPatch {
        self.sent = Some(SentBody {
            head,
            lines: lines.to_vec(),
            write,
        });
        ToolBodyPatch::Replace {
            head: saturate(head),
            lines: lines.iter().map(styled_line).collect(),
        }
    }
}

struct SubagentSession {
    /// What its last `SessionEvent::Subagent` said.
    announced: Subagent,
    stream: Stream,
}

impl SubagentSession {
    fn event(&self) -> SessionEvent {
        let announced = &self.announced;
        SessionEvent::Subagent {
            origin: announced.origin.clone(),
            name: announced.name.clone(),
            prompt: announced.prompt.clone(),
            model: announced.model.clone(),
            parent_call: announced.parent_call.clone(),
            options: announced.options.clone(),
            started_at: announced.started_at,
            context_tokens: announced.context_tokens,
            ended: announced.ended.clone(),
            plugin: announced.plugin.clone(),
        }
    }

    /// A tab can open before its session speaks, so each field fills in from
    /// the first stamp that names it, as the TUI's does. True when one did.
    fn fill_missing(&mut self, info: &SubagentInfo) -> bool {
        let announced = &mut self.announced;
        let mut filled = false;
        if announced.model.is_none() && info.model.is_some() {
            announced.model.clone_from(&info.model);
            filled = true;
        }
        if announced.parent_call.is_none()
            && let Some(call) = &info.parent_call
        {
            announced.parent_call = Some(ToolCallId(call.clone()));
            filled = true;
        }
        if announced.options.is_none()
            && let Some(opts) = info.opts
        {
            announced.options = Some(subagent_options(opts));
            filled = true;
        }
        if announced.plugin.is_none()
            && let Some(plugin) = &info.plugin
        {
            announced.plugin = Some(plugin.to_string());
            filled = true;
        }
        filled
    }
}

/// Whom a projected event is about: the session that sent the input, or the
/// root, which hears what happens to its subagents.
enum About {
    Sender,
    Root,
}

#[derive(Default)]
struct Out {
    events: Vec<(About, SessionEvent)>,
}

impl Out {
    fn push(&mut self, event: SessionEvent) {
        self.events.push((About::Sender, event));
    }

    fn push_root(&mut self, event: SessionEvent) {
        self.events.push((About::Root, event));
    }
}

impl<M: FnMut() -> String> Projection<M> {
    /// `mint` hands out host ids that are never reused. `settled` is what
    /// the session spent before, as its log says.
    pub fn new(mint: M, settled: SessionTotals) -> Self {
        Self {
            mint,
            root: Stream {
                totals: settled,
                ..Stream::default()
            },
            subagents: HashMap::new(),
            waker: UiWaker::default(),
            sampled_at: 0,
        }
    }

    /// The origin of the subagent whose stamp names `parent_tool_use_id`,
    /// once it spoke.
    pub fn origin(&self, parent_tool_use_id: &str) -> Option<&Origin> {
        self.subagents
            .get(parent_tool_use_id)
            .map(|subagent| &subagent.announced.origin)
    }

    /// What the session spent, its subagents since its own last turn too, which no
    /// `Usage` of the root told yet.
    pub fn totals(&self) -> &SessionTotals {
        &self.root.totals
    }

    /// Adds spend from before this open that was priced only now to the
    /// root's totals, and returns them.
    pub fn settle(&mut self, priced: &SessionTotals) -> &SessionTotals {
        add(&mut self.root.totals, priced);
        &self.root.totals
    }

    /// Lets go of the ended `call`, whose whole task was forgotten, so its last
    /// part report says nothing. After only one part was, the others still
    /// report.
    pub fn forget(&mut self, call: &str) {
        let children = self.subagents.values_mut();
        for stream in once(&mut self.root).chain(children.map(|child| &mut child.stream)) {
            stream.ended.retain(|ended| ended.told.id.0 != call);
        }
    }

    /// The live buffers of a call are sampled ahead of an event about it, so
    /// what it wrote lands before what happened to it next. All others wait
    /// for [`Self::sample`], but no longer than [`SAMPLE_EVERY_MS`]: the host
    /// takes events first, so a flood of them would keep it from ever looking.
    pub fn project(&mut self, input: Input<'_>) -> Vec<Projected> {
        let mut projected = Vec::new();
        let mut out = Out::default();
        let session = match input {
            Input::Agent {
                event,
                subagent,
                at,
            } => {
                let session = subagent
                    .as_ref()
                    .map(|child| child.info)
                    .map(|info| info.parent_tool_use_id.as_str());
                projected = if at.abs_diff(self.sampled_at) >= SAMPLE_EVERY_MS {
                    self.sampled_at = at;
                    self.sample()
                } else {
                    self.sample_before(session, &event)
                };
                match &subagent {
                    Some(child) => {
                        self.enter(child, &mut out);
                        if matches!(event, AgentEvent::StreamClosed) {
                            let key = child.info.parent_tool_use_id.as_str();
                            let (status, summary) = subagent_end(&child.info.control);
                            self.close(key, status, summary, at, &mut out);
                        } else {
                            self.agent(event, at, session, &mut out);
                        }
                    }
                    None => self.agent(event, at, session, &mut out),
                }
                session
            }
            Input::Started { cause } => {
                self.open_run(None, cause, &mut out);
                None
            }
        };
        projected.extend(self.stamp(session, out));
        projected
    }

    /// The root's stream closed. Its moved calls and the subagents still open
    /// are stopped with the session, and nothing said after this is heard. So
    /// each ends here as cancelled, the subagents in the order they started
    /// and ahead of the calls, which they may run under.
    pub fn finish(&mut self, at: u64) -> Vec<Projected> {
        let mut projected = self.sample();
        let mut open: Vec<(u64, String)> = self
            .subagents
            .iter()
            .filter(|(_, subagent)| subagent.announced.ended.is_none())
            .map(|(key, subagent)| (subagent.announced.started_at, key.clone()))
            .collect();
        open.sort_unstable();
        for (_, key) in open {
            let summary = Some(ControlEnd::Cancelled.to_string());
            let mut out = Out::default();
            self.close(&key, SubagentStatus::Cancelled, summary, at, &mut out);
            projected.extend(self.stamp(Some(&key), out));
        }
        let mut out = Out::default();
        self.cut_moved(None, at, &mut out);
        projected.extend(self.stamp(None, out));
        projected
    }

    /// Resolves once a live tool buffer changed. Many changes before the
    /// next look wake it once, so a chatty call costs one sample per look
    /// and not one per line.
    pub async fn changed(&self) {
        self.waker.woken().await;
    }

    /// What the live tool buffers gained since the last input or sample.
    pub fn sample(&mut self) -> Vec<Projected> {
        let mut projected = stamped(None, self.root.sample());
        for subagent in self.subagents.values_mut() {
            let events = subagent.stream.sample();
            projected.extend(stamped(Some(&subagent.announced.origin), events));
        }
        projected
    }

    fn sample_before(&mut self, session: Option<&str>, event: &AgentEvent) -> Vec<Projected> {
        let Some(key) = session else {
            return stamped(None, self.root.sample_before(event));
        };
        let Some(subagent) = self.subagents.get_mut(key) else {
            return Vec::new();
        };
        let events = subagent.stream.sample_before(event);
        stamped(Some(&subagent.announced.origin), events)
    }

    fn agent(&mut self, event: AgentEvent, at: u64, session: Option<&str>, out: &mut Out) {
        if opens_run(&event, session.is_none()) {
            self.open_run(session, RunCause::Prompt { items: Vec::new() }, out);
        }
        match event {
            // `Input::Started` opens the runs of the host's work. One the
            // host did not hand over opens here.
            AgentEvent::RunStarted { origin } => {
                if self.stream(session).0.run.is_none() {
                    let cause = self.cause(origin);
                    self.open_run(session, cause, out);
                }
            }
            AgentEvent::ReplyStarted { id } => self.stream(session).0.message = Some(MessageId(id)),
            AgentEvent::TextDelta { text } => self.chunk(session, ChunkKind::Text, text, out),
            AgentEvent::ThinkingDelta { text } => {
                self.chunk(session, ChunkKind::Thinking, text, out);
            }
            AgentEvent::ProgressUpdate { text } => {
                self.chunk(session, ChunkKind::Progress, text, out);
            }
            AgentEvent::ToolPending { id, name } => {
                let call = Call::new(id.clone(), name);
                out.push(call.event());
                self.stream(session).0.calls.insert(id, call);
            }
            AgentEvent::ToolStart(start) => {
                let (stream, _) = self.stream(session);
                let call = stream
                    .calls
                    .entry(start.id.clone())
                    .or_insert_with_key(|id| Call::new(id.clone(), start.tool.to_string()));
                call.start(*start);
                out.push(call.event());
            }
            // The whole output so far, unstyled.
            AgentEvent::ToolOutput { id, content } => {
                let lines: Vec<SnapshotLine> = content
                    .split(LINE_SEPARATOR)
                    .map(|line| SnapshotLine::plain(line.to_owned()))
                    .collect();
                let body = self.stream(session).0.body(&id);
                if let Some(patch) = body.update(0, &lines, None) {
                    out.push(tool_body(&id, patch));
                }
            }
            AgentEvent::ToolDone(done) => self.tool_done(*done, at, session, out),
            AgentEvent::MovedCallEnded { id, end, done } => {
                self.moved_ended(&id, MovedEnd { end, done, at }, session, out);
            }
            AgentEvent::ToolMovable { id, movable } => out.push(SessionEvent::ToolMovable {
                call: ToolCallId(id),
                movable,
            }),
            AgentEvent::ToolParts { id, parts } => self.tool_parts(&id, parts, session, out),
            AgentEvent::TurnComplete(turn) => self.turn_complete(*turn, session, out),
            // `HistoryAppended` commits the results as history keeps them.
            AgentEvent::ToolResultsSubmitted { .. } => {}
            AgentEvent::HistoryAppended { message } => self.commit(session, *message, out),
            AgentEvent::HistoryReplaced { messages } => {
                let (stream, mint) = self.stream(session);
                stream.reset();
                let messages = messages
                    .into_iter()
                    .map(|mut message| CommittedMessage {
                        id: named(&mut message, || MessageId(mint())),
                        message,
                    })
                    .collect();
                out.push(SessionEvent::HistoryReset {
                    keep_through: None,
                    messages,
                });
            }
            // The context it leaves is the host's to say, see the driver.
            AgentEvent::HistoryCut { keep_through, .. } => {
                self.stream(session).0.reset();
                out.push(SessionEvent::HistoryReset {
                    keep_through: keep_through.map(MessageId),
                    messages: Vec::new(),
                });
            }
            // The root's prompt lands as `HistoryAppended`, and the host's
            // queue says it left. A subagent has no queue here, and its
            // commits cannot tell what the user typed for it, since a nested
            // session commits under the same stamp.
            AgentEvent::QueueItemConsumed { text, images: _ } => {
                if session.is_some() {
                    out.push(SessionEvent::Steered {
                        kind: SteerKind::Interrupted,
                        text,
                        item: None,
                    });
                }
            }
            // The host's queue fold emits `Queue`.
            AgentEvent::QueueDrained => {}
            AgentEvent::Done {
                usage,
                cost,
                list_cost,
                num_turns,
                reason,
                context_size: _,
                context_window: _,
            } => {
                let outcome = RunOutcome::Done {
                    reason: done_reason(reason),
                    num_turns,
                };
                let totals = SessionTotals {
                    usage: usage.into(),
                    cost,
                    list_cost,
                };
                self.end_run(session, outcome, totals, out);
            }
            // Absorbed into the `Compaction` start that follows it. Its sizes
            // are the last `Usage`'s.
            AgentEvent::AutoCompacting { .. } => self.stream(session).0.auto_compact = true,
            AgentEvent::CompactionStarted => {
                let auto = mem::take(&mut self.stream(session).0.auto_compact);
                out.push(SessionEvent::Compaction {
                    stage: CompactionStage::Started { auto },
                });
            }
            AgentEvent::CompactionDone {
                context_size_before,
                context_size_after,
                context_window,
                summary,
                duration_ms,
                plugin,
            } => out.push(SessionEvent::Compaction {
                stage: CompactionStage::Done {
                    context_size_before,
                    context_size_after,
                    context_window,
                    summary,
                    duration_ms,
                    plugin,
                },
            }),
            AgentEvent::Retry {
                attempt,
                message,
                delay_ms,
            } => {
                self.stream(session).0.drop_in_flight();
                out.push(SessionEvent::Retry {
                    attempt,
                    delay_ms,
                    message,
                });
            }
            AgentEvent::Error {
                message,
                auth,
                totals,
            } => self.end_run(
                session,
                RunOutcome::Error(failure(message, auth)),
                spent(totals),
                out,
            ),
            // The host's ask router raises `Ask::Permission` with the context
            // this event lacks (input, file, where answers land) and mints
            // its `AskId`.
            AgentEvent::PermissionRequest { .. } => {}
            AgentEvent::AllowedByPlugin { id, plugin } => {
                self.upsert(session, &id, out, |call| {
                    append_annotation(&mut call.allowed_by, &plugin);
                });
            }
            // The host raises `Ask::Auth` with the provider and URL this
            // event lacks (decision 9).
            AgentEvent::AuthRequired => {}
            AgentEvent::Nudge => out.push(SessionEvent::Notice {
                text: NUDGED.into(),
            }),
            AgentEvent::Notice { text } => out.push(SessionEvent::Notice { text }),
            // No `HistoryReset` follows, so the client that asked hears it
            // here, see the driver.
            AgentEvent::RewindMissed => out.push(SessionEvent::Notice {
                text: REWIND_MISSED.into(),
            }),
            AgentEvent::ObservationLine {
                text,
                detail,
                markdown,
                end,
            } => out.push(SessionEvent::Observation {
                text,
                detail,
                markdown,
                end: end.map(Into::into),
            }),
            AgentEvent::Steered { kind, text, .. } => out.push(SessionEvent::Steered {
                kind: steer_kind(kind),
                text,
                item: None,
            }),
            // A plugin task's transcript so far, for the session file. Its
            // history already reported every message.
            AgentEvent::SubagentHistory { .. } => {}
            // Its stamp announced it.
            AgentEvent::SubagentOpened => {}
            AgentEvent::ToolSnapshot {
                id,
                snapshot,
                theme_gen: _,
            } => {
                // Whole even if little changed. A client that watches the buffer
                // itself lets go of what it holds only for a `Replace`.
                let patch =
                    self.stream(session)
                        .0
                        .body(&id)
                        .replace(snapshot.head, &snapshot.lines, None);
                out.push(tool_body(&id, patch));
            }
            AgentEvent::ToolHeaderSnapshot {
                id,
                snapshot,
                theme_gen: _,
            } => self.tool_header(&id, &snapshot, session, out),
            // A shared buffer is a pointer, sampled into `ToolBody` patches
            // now, ahead of every later event of the call and whenever it
            // wakes the host.
            AgentEvent::LiveToolBuf { id, body: buf } => {
                buf.wake_on_change(&self.waker);
                let body = self.stream(session).0.body(&id);
                body.live = Some(BufWatch::new(buf));
                if let Some(patch) = body.sample() {
                    out.push(tool_body(&id, patch));
                }
            }
            AgentEvent::PromptProgress {
                processed,
                total,
                cache,
            } => out.push(SessionEvent::PromptProgress {
                processed,
                total,
                cache,
            }),
            // The root's own `SessionEvents::next` swallows. A subagent's
            // ends it in `Self::close`.
            AgentEvent::StreamClosed => {}
        }
    }

    /// Subagent `key` closed, after everything it said, so its end can never
    /// overtake its last commit. A run it left open was cut, and still gets
    /// its one `RunEnded`. The end of a call it moved would only come after
    /// the close, so that is told here too. Every end of a subagent comes
    /// through here.
    fn close(
        &mut self,
        key: &str,
        status: SubagentStatus,
        summary: Option<String>,
        at: u64,
        out: &mut Out,
    ) {
        let Some(subagent) = self
            .subagents
            .get(key)
            .filter(|subagent| subagent.announced.ended.is_none())
        else {
            return;
        };
        if subagent.stream.run.is_some() {
            let cut = RunOutcome::Done {
                reason: DoneReason::Cancelled,
                num_turns: 0,
            };
            self.end_run(Some(key), cut, SessionTotals::default(), out);
        }
        self.cut_moved(Some(key), at, out);
        if let Some(subagent) = self.subagents.get_mut(key) {
            let announced = &mut subagent.announced;
            announced.ended = Some(SubagentEnd {
                status,
                summary,
                ended_at: Some(announced.started_at.max(at)),
            });
            out.push_root(subagent.event());
        }
    }

    /// Announces a subagent the first time it speaks, and again when a
    /// later stamp names what the first lacked.
    fn enter(&mut self, child: &Child<'_>, out: &mut Out) {
        let key = &child.info.parent_tool_use_id;
        if let Some(subagent) = self.subagents.get_mut(key) {
            if subagent.fill_missing(child.info) {
                out.push_root(subagent.event());
            }
            return;
        }
        let info = child.info;
        let subagent = SubagentSession {
            announced: Subagent {
                origin: Origin {
                    parent_tool_call: ToolCallId(key.clone()),
                    child: SessionId((self.mint)()),
                    depth: TOP_LEVEL_DEPTH,
                },
                name: info.name.clone(),
                prompt: info.prompt.clone(),
                model: info.model.clone(),
                parent_call: info.parent_call.clone().map(ToolCallId),
                options: info.opts.map(subagent_options),
                started_at: child.started_at,
                context_tokens: None,
                ended: None,
                plugin: info.plugin.as_deref().map(str::to_owned),
            },
            stream: Stream::default(),
        };
        out.push_root(subagent.event());
        self.subagents.insert(key.clone(), subagent);
    }

    /// One `Origin` clone per event of a subagent, none per input.
    fn stamp(&self, session: Option<&str>, out: Out) -> Vec<Projected> {
        let origin = session
            .and_then(|key| self.subagents.get(key))
            .map(|subagent| &subagent.announced.origin);
        out.events
            .into_iter()
            .map(|(about, event)| Projected {
                origin: match about {
                    About::Sender => origin.cloned(),
                    About::Root => None,
                },
                event,
            })
            .collect()
    }

    fn stream(&mut self, session: Option<&str>) -> (&mut Stream, &mut M) {
        let stream = match session.and_then(|key| self.subagents.get_mut(key)) {
            Some(subagent) => &mut subagent.stream,
            None => &mut self.root,
        };
        (stream, &mut self.mint)
    }

    fn open_run(&mut self, session: Option<&str>, cause: RunCause, out: &mut Out) {
        let (stream, mint) = self.stream(session);
        if stream.run.is_some() {
            return;
        }
        let run = RunId(mint());
        stream.run = Some(run.clone());
        out.push(SessionEvent::RunStarted { run, cause });
    }

    /// A run the host never dispatched answers no queue item.
    fn cause(&mut self, origin: RunOrigin) -> RunCause {
        match origin {
            RunOrigin::Prompt { .. } => RunCause::Prompt { items: Vec::new() },
            // The result that woke it lands as an observation.
            RunOrigin::Woken { .. } => RunCause::Wake,
            // A plugin's request is an item the host mints (decision 16).
            RunOrigin::Compact { .. } | RunOrigin::Requested { .. } => RunCause::Compact {
                item: QueueItemId((self.mint)()),
            },
        }
    }

    fn chunk(&mut self, session: Option<&str>, kind: ChunkKind, delta: String, out: &mut Out) {
        let (stream, mint) = self.stream(session);
        let message = stream.message_id(mint);
        out.push(SessionEvent::MessageChunk {
            message,
            kind,
            delta,
        });
    }

    /// A message commits under the id history gave it, which for a reply is
    /// the one its chunks streamed under, so it replaces them. One history
    /// left unnamed commits under the streamed id or a new one.
    fn commit(&mut self, session: Option<&str>, mut message: Message, out: &mut Out) {
        let (stream, mint) = self.stream(session);
        let streamed = match message.role {
            Role::Assistant => stream.message.take(),
            Role::User => None,
        };
        let id = named(&mut message, || {
            streamed.unwrap_or_else(|| MessageId(mint()))
        });
        out.push(SessionEvent::MessageCommitted(CommittedMessage {
            id,
            message,
        }));
    }

    fn upsert(
        &mut self,
        session: Option<&str>,
        id: &str,
        out: &mut Out,
        change: impl FnOnce(&mut ToolCall),
    ) {
        if let Some(call) = self.stream(session).0.call(id) {
            change(&mut call.told);
            out.push(call.event());
        }
    }

    /// The header a reply came with. Most repeat the one the call started
    /// with, which is no news.
    fn tool_header(
        &mut self,
        id: &str,
        snapshot: &BufferSnapshot,
        session: Option<&str>,
        out: &mut Out,
    ) {
        let Some(header) = header_line(snapshot) else {
            return;
        };
        let summary = snapshot.first_line_text();
        let Some(call) = self.stream(session).0.call(id) else {
            return;
        };
        let told = &mut call.told;
        if told.header.as_ref() == Some(&header) && told.summary.as_ref() == Some(&summary) {
            return;
        }
        told.header = Some(header);
        told.summary = Some(summary);
        out.push(call.event());
    }

    /// The parts go out ahead of their bodies, since a view drops the body
    /// of a part it does not know.
    fn tool_parts(
        &mut self,
        id: &str,
        parts: Vec<AgentToolPart>,
        session: Option<&str>,
        out: &mut Out,
    ) {
        let waker = self.waker.clone();
        let Some(call) = self.stream(session).0.call(id) else {
            return;
        };
        call.report_parts(parts);
        out.push(call.event());
        if call.moved() {
            call.stream_parts(&waker, out);
        }
    }

    /// A moved call's output is its receipt, and the call stays known for
    /// the parts it reports from the background, until its end.
    fn tool_done(&mut self, done: ToolDoneEvent, at: u64, session: Option<&str>, out: &mut Out) {
        let id = done.id.clone();
        let backgrounded = done.backgrounded;
        let waker = self.waker.clone();
        let (stream, _) = self.stream(session);
        let call = stream
            .calls
            .entry(id.clone())
            .or_insert_with_key(|id| Call::new(id.clone(), done.tool.to_string()));
        if backgrounded {
            call.leave_turn(at);
        }
        call.take_result(done, Vec::new());
        call.told.backgrounded = backgrounded;
        out.push(call.event());
        if !backgrounded {
            // An early end goes with it: its receipt was denied, so as far
            // as anyone was told the call never moved.
            stream.end_call(&id);
            return;
        }
        call.stream_parts(&waker, out);
        if let Some(early) = call.early_end.take() {
            self.moved_ended(&id, early, session, out);
        }
    }

    /// Only a call in the background can end so, which makes a second end say
    /// nothing. One whose receipt is still on its way waits for it.
    fn moved_ended(&mut self, id: &str, ended: MovedEnd, session: Option<&str>, out: &mut Out) {
        let (stream, _) = self.stream(session);
        let Some(call) = stream.calls.get_mut(id) else {
            return;
        };
        if !call.told.backgrounded {
            call.early_end.get_or_insert(ended);
            return;
        }
        call.end_moved(ended);
        out.push(call.event());
        stream.end_call(id);
    }

    /// Ends the calls `session` still has in the background, oldest first.
    fn cut_moved(&mut self, session: Option<&str>, at: u64, out: &mut Out) {
        let (stream, _) = self.stream(session);
        let mut moved: Vec<(Option<u64>, String)> = stream
            .calls
            .iter()
            .filter(|(_, call)| call.told.backgrounded)
            .map(|(id, call)| (call.told.moved_at, id.clone()))
            .collect();
        moved.sort_unstable();
        for (_, id) in moved {
            let cut = MovedEnd {
                end: TaskEnd::Cancelled,
                done: None,
                at,
            };
            self.moved_ended(&id, cut, session, out);
        }
    }

    /// The turn's message commits when history keeps it, under the id its
    /// `Usage` names. A subagent's spend counts toward the root's too.
    fn turn_complete(&mut self, turn: TurnCompleteEvent, session: Option<&str>, out: &mut Out) {
        let TurnCompleteEvent {
            message: _,
            usage,
            model,
            provider,
            cost,
            subsidised_list_cost,
            context_size,
            context_window,
            stop_reason,
            // Plugins read the timing, off the agent's own event.
            duration_ms: _,
            ttft_ms: _,
        } = turn;
        let spent = SessionTotals {
            usage: usage.into(),
            cost,
            list_cost: subsidised_list_cost.or(cost),
        };
        if session.is_some() {
            add(&mut self.root.totals, &spent);
        }
        let (stream, mint) = self.stream(session);
        add(&mut stream.totals, &spent);
        out.push(SessionEvent::Usage {
            message: stream.message_id(mint),
            model: model_spec(&provider, &model),
            turn: spent,
            totals: stream.totals.clone(),
            context_size,
            context_window,
            stop_reason: stop_reason.map(Into::into),
        });
        if let Some(subagent) = session.and_then(|key| self.subagents.get_mut(key)) {
            subagent.announced.context_tokens = Some(saturate(usage.context_tokens()));
            out.push_root(subagent.event());
        }
    }

    /// `totals` is what the run spent, its subagents' runs included. An
    /// error with no run to end is the root session failing, so it ends
    /// the session.
    fn end_run(
        &mut self,
        session: Option<&str>,
        outcome: RunOutcome,
        totals: SessionTotals,
        out: &mut Out,
    ) {
        let (stream, _) = self.stream(session);
        stream.drop_in_flight();
        stream.auto_compact = false;
        if let Some(run) = stream.run.take() {
            out.push(SessionEvent::RunEnded {
                run,
                outcome,
                spent: totals,
            });
        } else if let RunOutcome::Error(failure) = outcome {
            out.push(SessionEvent::SessionEnded {
                reason: EndReason::Failed,
                failure: Some(failure),
                totals: self.root.totals.clone(),
            });
        }
    }
}

/// Whether `event` only happens inside a run, so a session that sent it
/// with no run open (a subagent's, whose runs open with no `RunStarted`) is
/// running now. A root error outside a run is the session failing instead.
fn opens_run(event: &AgentEvent, root: bool) -> bool {
    match event {
        AgentEvent::Error { .. } => !root,
        AgentEvent::ReplyStarted { .. }
        | AgentEvent::TextDelta { .. }
        | AgentEvent::ThinkingDelta { .. }
        | AgentEvent::ProgressUpdate { .. }
        | AgentEvent::ToolPending { .. }
        | AgentEvent::ToolStart(_)
        | AgentEvent::TurnComplete(_)
        | AgentEvent::ToolResultsSubmitted { .. }
        | AgentEvent::QueueItemConsumed { .. }
        | AgentEvent::Done { .. }
        | AgentEvent::AutoCompacting { .. }
        | AgentEvent::CompactionStarted
        | AgentEvent::CompactionDone { .. }
        | AgentEvent::Retry { .. }
        | AgentEvent::AuthRequired
        | AgentEvent::ObservationLine { .. }
        | AgentEvent::Steered { .. }
        | AgentEvent::PromptProgress { .. } => true,
        // Opens its own run, with its cause.
        AgentEvent::RunStarted { .. }
        // A moved call reports, asks and ends after its run did, and a
        // frontend edits the history between runs.
        | AgentEvent::ToolOutput { .. }
        | AgentEvent::ToolDone(_)
        | AgentEvent::MovedCallEnded { .. }
        | AgentEvent::ToolMovable { .. }
        | AgentEvent::ToolParts { .. }
        | AgentEvent::PermissionRequest { .. }
        | AgentEvent::AllowedByPlugin { .. }
        | AgentEvent::HistoryAppended { .. }
        | AgentEvent::HistoryReplaced { .. }
        | AgentEvent::HistoryCut { .. }
        // Trail a run or say nothing about one.
        | AgentEvent::QueueDrained
        | AgentEvent::Nudge
        | AgentEvent::Notice { .. }
        | AgentEvent::RewindMissed
        | AgentEvent::SubagentHistory { .. }
        | AgentEvent::SubagentOpened
        | AgentEvent::ToolSnapshot { .. }
        | AgentEvent::ToolHeaderSnapshot { .. }
        | AgentEvent::LiveToolBuf { .. }
        | AgentEvent::StreamClosed => false,
    }
}

/// The id `message` carries, or one `mint` makes, stamped on it, so the
/// message a client holds names itself as its event does.
pub(crate) fn named(message: &mut Message, mint: impl FnOnce() -> MessageId) -> MessageId {
    if let Some(id) = &message.message_id {
        return MessageId(id.clone());
    }
    let id = mint();
    message.message_id = Some(id.0.clone());
    id
}

fn stamped(origin: Option<&Origin>, events: Vec<SessionEvent>) -> Vec<Projected> {
    events
        .into_iter()
        .map(|event| Projected {
            origin: origin.cloned(),
            event,
        })
        .collect()
}

fn tool_body(id: &str, body: ToolBodyPatch) -> SessionEvent {
    SessionEvent::ToolBody {
        call: ToolCallId(id.to_owned()),
        body,
    }
}

/// A row shows only the first line of a header.
pub(crate) fn header_line(header: &BufferSnapshot) -> Option<StyledLine> {
    header.lines.first().map(styled_line)
}

pub(crate) fn is_open(call: &ToolCall) -> bool {
    matches!(call.status, ToolStatus::Pending | ToolStatus::Running)
}

/// A text output keeps the instructions it loaded apart from its text. Any
/// other kind says it all in `text`, and what a frontend renders in its
/// content. Images beside a text output are left to the message that commits
/// it. A moved call's final result has none, see `Call::end_moved`.
fn tool_output(output: &AgentToolOutput) -> ToolOutput {
    let (text, instructions) = match output {
        AgentToolOutput::Plain(out)
        | AgentToolOutput::Markdown(out)
        | AgentToolOutput::ReadDir(out) => {
            let loaded = out.instructions.as_deref().map(instruction_files);
            (out.text.clone(), loaded.unwrap_or_default())
        }
        _ => (output.as_text(), Vec::new()),
    };
    ToolOutput {
        text,
        content: tool_content(output),
        instructions,
        images: Vec::new(),
    }
}

/// `ToolContent::Image` carries the image of an output that is one.
fn images_beside_text(output: &AgentToolOutput) -> Vec<Image> {
    match output {
        AgentToolOutput::Plain(out)
        | AgentToolOutput::Markdown(out)
        | AgentToolOutput::ReadDir(out) => out.images.iter().map(Image::from).collect(),
        _ => Vec::new(),
    }
}

/// The kinds a frontend renders from fields. A diff comes only from the edit
/// tools, which change a file that exists, so `old_text` is always there.
/// `write`, the one tool that creates files, answers in plain text.
fn tool_content(output: &AgentToolOutput) -> Option<ToolContent> {
    let content = match output {
        AgentToolOutput::Diff {
            path,
            before,
            after,
            summary,
        } => ToolContent::Diff {
            path: PathBuf::from(path),
            old_text: Some(before.clone()),
            new_text: after.clone(),
            summary: summary.clone(),
        },
        AgentToolOutput::ReadCode {
            path,
            start_line,
            lines,
            total_lines,
            instructions,
        } => ToolContent::ReadCode {
            path: PathBuf::from(path),
            start_line: saturate(*start_line),
            lines: lines.clone(),
            total_lines: saturate(*total_lines),
            instructions: instructions
                .as_deref()
                .map(instruction_files)
                .unwrap_or_default(),
        },
        AgentToolOutput::WriteCode {
            path,
            byte_count,
            lines,
        } => ToolContent::WriteCode {
            path: PathBuf::from(path),
            byte_count: u64::try_from(*byte_count).unwrap_or(u64::MAX),
            lines: lines.clone(),
        },
        AgentToolOutput::TodoList(items) => ToolContent::TodoList {
            entries: items.iter().map(plan_entry).collect(),
        },
        AgentToolOutput::GrepResult { entries } => ToolContent::GrepResult {
            files: entries.iter().map(grep_file).collect(),
        },
        AgentToolOutput::Image { source, text: _ } => ToolContent::Image {
            image: Image::from(source),
        },
        AgentToolOutput::Markdown(_) => ToolContent::Markdown,
        AgentToolOutput::Instructions { blocks } => ToolContent::Instructions {
            files: instruction_files(blocks),
        },
        AgentToolOutput::Plain(_) | AgentToolOutput::ReadDir(_) | AgentToolOutput::Batch { .. } => {
            return None;
        }
    };
    Some(content)
}

fn instruction_files(blocks: &[InstructionBlock]) -> Vec<InstructionFile> {
    blocks
        .iter()
        .map(|block| InstructionFile {
            path: PathBuf::from(&block.path),
            content: block.content.clone(),
        })
        .collect()
}

fn plan_entry(item: &TodoItem) -> PlanEntry {
    PlanEntry {
        content: item.content.clone(),
        status: match item.status {
            TodoStatus::Pending => PlanStatus::Pending,
            TodoStatus::InProgress => PlanStatus::InProgress,
            TodoStatus::Completed => PlanStatus::Completed,
            TodoStatus::Cancelled => PlanStatus::Cancelled,
        },
        priority: match item.priority {
            TodoPriority::High => PlanPriority::High,
            TodoPriority::Medium => PlanPriority::Medium,
            TodoPriority::Low => PlanPriority::Low,
        },
    }
}

fn grep_file(entry: &GrepFileEntry) -> GrepFile {
    GrepFile {
        path: PathBuf::from(&entry.path),
        groups: entry
            .groups
            .iter()
            .map(|group| group.lines.iter().map(grep_line).collect())
            .collect(),
    }
}

fn grep_line(line: &AgentGrepLine) -> GrepLine {
    GrepLine {
        line: saturate(line.line_nr),
        text: line.text.clone(),
        is_match: line.is_match,
        cut: line.cut,
    }
}

fn subagent_options(opts: RequestOptions) -> SubagentOptions {
    SubagentOptions {
        thinking: opts.thinking.to_string(),
        fast: opts.fast,
    }
}

/// Its live buffer is a pointer, streamed as `PartBody` once the call moved.
fn tool_part(part: AgentToolPart) -> ToolPart {
    ToolPart {
        id: part.id,
        name: part.name,
        tool: part.tool.to_string(),
        status: match part.status {
            PartStatus::Working => ToolStatus::Running,
            PartStatus::Done => ToolStatus::Done,
            PartStatus::Error => ToolStatus::Error,
            PartStatus::Cancelled => ToolStatus::Cancelled,
        },
    }
}

fn done_reason(reason: AgentDoneReason) -> DoneReason {
    match reason {
        AgentDoneReason::EndTurn => DoneReason::EndTurn,
        AgentDoneReason::MaxTokens => DoneReason::MaxTokens,
        AgentDoneReason::MaxTurns => DoneReason::MaxTurns,
        AgentDoneReason::MaxBudget => DoneReason::MaxBudget,
        AgentDoneReason::Cancelled => DoneReason::Cancelled,
        AgentDoneReason::Compact => DoneReason::Compact,
        AgentDoneReason::Dropped => DoneReason::Dropped,
    }
}

fn steer_kind(kind: AgentSteerKind) -> SteerKind {
    match kind {
        AgentSteerKind::MessageRewritten => SteerKind::MessageRewritten,
        AgentSteerKind::MessageDropped => SteerKind::MessageDropped,
        AgentSteerKind::Continued => SteerKind::Continued,
        AgentSteerKind::CompactDeferred => SteerKind::CompactDeferred,
        AgentSteerKind::CompactContinued => SteerKind::CompactContinued,
    }
}

/// The agent tells only a rejected login apart from other failures.
fn failure(message: String, auth: bool) -> Failure {
    let kind = match auth {
        true => FailureKind::Auth,
        false => FailureKind::Other,
    };
    Failure { message, kind }
}

pub(crate) fn spent(totals: RunTotals) -> SessionTotals {
    SessionTotals {
        usage: totals.usage.into(),
        cost: totals.cost,
        list_cost: totals.list_cost,
    }
}

/// `model` is a bare id, so the provider that served the turn names it.
fn model_spec(provider: &str, model: &str) -> String {
    if provider.is_empty() {
        model.to_owned()
    } else {
        [provider, model].join(MODEL_SPEC_SEPARATOR)
    }
}

fn saturate(count: impl TryInto<u32>) -> u32 {
    count.try_into().unwrap_or(u32::MAX)
}

pub(crate) fn add(total: &mut SessionTotals, more: &SessionTotals) {
    total.usage.input += more.usage.input;
    total.usage.output += more.usage.output;
    total.usage.cache_creation += more.usage.cache_creation;
    total.usage.cache_read += more.usage.cache_read;
    total.cost = add_cost(total.cost, more.cost);
    total.list_cost = add_cost(total.list_cost, more.list_cost);
}

fn add_cost(total: Option<f64>, more: Option<f64>) -> Option<f64> {
    match (total, more) {
        (Some(total), Some(more)) => Some(total + more),
        (total, more) => total.or(more),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::{env, fs};

    use futures::FutureExt;
    use maki_agent::types::{ANNOTATION_SEP, tool_results};
    use maki_agent::{
        CallRecord, Cutter, GrepMatchGroup, ImageMediaType, ImageSource, InputId, LineLayout,
        TextOutput, USER_CANCEL_MARKER,
    };
    use maki_config::ToolKey;
    use maki_protocol::testing::fixtures::{Fixture, RECORD};
    use maki_protocol::{Seq, Sequenced, SessionView, SpanStyle, StopReason, StyledSpan};
    use maki_providers::{ContentBlock, StopReason as ProviderStopReason, TokenUsage};
    use serde_json::{Value, json};
    use test_case::test_case;

    use super::*;

    const ID_PREFIX: &str = "id-";
    const TAG: &str = "type";
    const UPDATE_FIXTURES: &str = "MAKI_UPDATE_FIXTURES";
    const UPDATE: &str = "1";
    const LINE_END: &str = "\n";
    const CUT_SEPARATOR: &str = "\n\n";

    const INPUT: InputId = 1;
    const ITEM: &str = "key-1";
    const PROMPT: &str = "build it and find the auth check";
    const CALL: &str = "toolu_bash";
    const TOOL: &str = "bash";
    const SUMMARY: &str = "make";
    const DONE_HEADER: &str = "make (exit 0)";
    const TIMEOUT_NOTE: &str = "120s timeout";
    const COUNT_NOTE: &str = "3 edits";
    const DONE_NOTE: &str = "exit 0";
    const LINE_COUNT: &str = "1 line";
    const PART: &str = "1";
    const OTHER_PART: &str = "2";
    const RECEIPT: &str = "moved to the background";
    const ANSWER: &str = "Started the build.";
    const WAKE_RESULT: &str = "make finished with exit code 0";
    const OBSERVATION: &str = "bash finished";
    const WOKEN_ANSWER: &str = "The build passed.";
    const TASK_CALL: &str = "toolu_task";
    const TASK_TOOL: &str = "task";
    const TASK_PLUGIN: &str = "task_plugin";
    const SUBAGENT_NAME: &str = "explore";
    const SUBAGENT_PROMPT: &str = "find where auth is checked";
    const SUBAGENT_MODEL: &str = "anthropic/claude-haiku";
    const STARTED_AT: u64 = 1_765_000_000_000;
    const MOVED_AT: u64 = STARTED_AT + 5_000;
    const ENDED_AT: u64 = MOVED_AT + 60_000;
    const LATE_AT: u64 = ENDED_AT + 1_000;
    const OPEN_SUBAGENTS: u32 = 3;
    const READ_CALL: &str = "toolu_read";
    const READ_TOOL: &str = "read";
    const FILE_PATH: &str = "src/auth.rs";
    const FILE_TEXT: &str = "fn check() {}";
    const SUBAGENT_ANSWER: &str = "auth lives in src/auth.rs";
    const FINAL_ANSWER: &str = "Auth is checked in src/auth.rs.";
    const STALE_DELTA: &str = "Started the bu";
    const RETRY_MESSAGE: &str = "overloaded";
    const RETRY_DELAY_MS: u64 = 1_000;
    const ERROR_MESSAGE: &str = "invalid x-api-key";
    const PARTIAL: &str = "Partial answer  ";
    const THOUGHT: &str = "thinking it over";
    const PLUGIN: &str = "guard";
    const OTHER_PLUGIN: &str = "automode";
    const NOTICE: &str = "the date changed";
    const MODEL: &str = "claude-sonnet";
    const PROVIDER: &str = "anthropic";
    const TURN_COST: f64 = 0.01;
    const CONTEXT_SIZE: u32 = 1_200;
    const CONTEXT_WINDOW: u32 = 200_000;
    const INPUT_TOKENS: u64 = 1_000;
    const OUTPUT_TOKENS: u64 = 200;
    const PROCESSED: u32 = 10;
    const TOTAL: u32 = 20;
    const CACHED: u32 = 5;
    const DURATION_MS: u64 = 3_000;
    const IMAGE_DATA: &str = "iVBORw0KGgo=";
    const OUTPUT_FIRST: &str = "Compiling maki";
    const OUTPUT_NEXT: &str = "Finished dev";
    const OUTPUT_LAST: &str = "Running tests";
    const FINISHED_CHILDREN: usize = 24;
    const RUNNING_CHILD: usize = 7;
    const DOCUMENT_LINE: &str =
        "- an item of a list that a child wrote, with **bold** and `code` in it";
    const DOCUMENT_BYTES: usize = 10_000;
    const DOCUMENT_LINES: usize = DOCUMENT_BYTES / DOCUMENT_LINE.len();
    const REDRAWS: usize = 50;
    const PATCH_BYTES: usize = 256;
    const NOT_WOKEN: &str = "a change to a live buffer wakes the host";
    const WOKEN_PER_LINE: &str = "changes before a look wake the host once";
    const CHATTY_EVENTS: usize = 100;
    const FLOOD_TICKS: u64 = 5;
    const EVENTS_PER_TICK: u64 = 10;
    const LOOKED_PER_EVENT: &str = "a live buffer is read once per tick, not per event";
    const WOKEN_UNMOVED: &str = "a part of a call that never moved wakes nobody";

    const RUN_STARTED: &str = "run_started";
    const RUN_ENDED: &str = "run_ended";
    const CHUNK: &str = "message_chunk";
    const COMMITTED: &str = "message_committed";
    const HISTORY_RESET: &str = "history_reset";
    const NAMED_REPLY: &str = "reply-named-by-the-agent";
    const PART_BODY: &str = "part_body";
    const USAGE: &str = "usage";
    const TOOL_CALL: &str = "tool_call";
    const TOOL_BODY: &str = "tool_body";
    const TOOL_MOVABLE: &str = "tool_movable";
    const COMPACTION: &str = "compaction";
    const RETRY: &str = "retry";
    const NOTICE_KIND: &str = "notice";
    const OBSERVATION_KIND: &str = "observation";
    const STEERED: &str = "steered";
    const PROMPT_PROGRESS: &str = "prompt_progress";
    const SUBAGENT: &str = "subagent";
    const SESSION_ENDED: &str = "session_ended";

    const DIFF: &str = "diff";
    const READ_CODE: &str = "read_code";
    const WRITE_CODE: &str = "write_code";
    const TODO_LIST: &str = "todo_list";
    const GREP_RESULT: &str = "grep_result";
    const IMAGE: &str = "image";
    const MARKDOWN: &str = "markdown";
    const INSTRUCTIONS: &str = "instructions";

    /// One input of a trajectory, owned, so a trajectory needs no
    /// `SubagentInfo` to borrow until it is projected.
    enum Step {
        Root(AgentEvent),
        Child(AgentEvent),
        Started,
        ChildEnded,
    }

    impl Step {
        fn input(self, explorer: &SubagentInfo) -> Input<'_> {
            match self {
                Self::Root(event) => Input::Agent {
                    event,
                    subagent: None,
                    at: STARTED_AT,
                },
                Self::Child(event) => Input::Agent {
                    event,
                    subagent: Some(Child {
                        info: explorer,
                        started_at: STARTED_AT,
                    }),
                    at: STARTED_AT,
                },
                Self::Started => Input::Started {
                    cause: RunCause::Prompt {
                        items: vec![item()],
                    },
                },
                Self::ChildEnded => {
                    explorer.control.report(Ok(SUBAGENT_ANSWER.into()), None);
                    Input::Agent {
                        event: AgentEvent::StreamClosed,
                        subagent: Some(Child {
                            info: explorer,
                            started_at: STARTED_AT,
                        }),
                        at: STARTED_AT,
                    }
                }
            }
        }
    }

    fn projection() -> Projection<impl FnMut() -> String> {
        let mut minted = 0;
        Projection::new(
            move || {
                minted += 1;
                minted_id(minted)
            },
            SessionTotals::default(),
        )
    }

    fn minted_id(nth: u32) -> String {
        format!("{ID_PREFIX}{nth}")
    }

    fn project_all(steps: Vec<Step>) -> Vec<Projected> {
        let explorer = explorer();
        let mut projection = projection();
        steps
            .into_iter()
            .flat_map(|step| projection.project(step.input(&explorer)))
            .collect()
    }

    fn root(event: AgentEvent) -> Step {
        Step::Root(event)
    }

    fn child(event: AgentEvent) -> Step {
        Step::Child(event)
    }

    fn explorer() -> SubagentInfo {
        SubagentInfo {
            parent_tool_use_id: TASK_CALL.into(),
            name: SUBAGENT_NAME.into(),
            prompt: Some(SUBAGENT_PROMPT.into()),
            model: Some(SUBAGENT_MODEL.into()),
            opts: Some(RequestOptions::default()),
            answer_tx: None,
            control: Arc::default(),
            parent_call: None,
            plugin: Some(Arc::from(TASK_PLUGIN)),
        }
    }

    fn item() -> QueueItemId {
        QueueItemId(ITEM.into())
    }

    fn prompt_run() -> AgentEvent {
        AgentEvent::RunStarted {
            origin: RunOrigin::Prompt {
                input: INPUT,
                text: PROMPT.into(),
            },
        }
    }

    fn text(delta: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: delta.into() }
    }

    fn appended(message: Message) -> AgentEvent {
        AgentEvent::HistoryAppended {
            message: Box::new(message),
        }
    }

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
            ..Default::default()
        }
    }

    fn calling(id: &str, tool: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(id, tool, json!({}))],
            ..Default::default()
        }
    }

    fn usage() -> TokenUsage {
        TokenUsage {
            input: INPUT_TOKENS,
            output: OUTPUT_TOKENS,
            ..Default::default()
        }
    }

    fn turn_spent() -> SessionTotals {
        SessionTotals {
            usage: usage().into(),
            cost: Some(TURN_COST),
            list_cost: Some(TURN_COST),
        }
    }

    fn turn_event(message: Message) -> TurnCompleteEvent {
        TurnCompleteEvent {
            message,
            usage: usage(),
            model: MODEL.into(),
            provider: Arc::from(PROVIDER),
            cost: Some(TURN_COST),
            subsidised_list_cost: None,
            context_size: Some(CONTEXT_SIZE),
            context_window: CONTEXT_WINDOW,
            stop_reason: None,
            duration_ms: 0,
            ttft_ms: None,
        }
    }

    fn turn(message: Message) -> AgentEvent {
        AgentEvent::TurnComplete(Box::new(turn_event(message)))
    }

    fn done(reason: AgentDoneReason, num_turns: u32) -> AgentEvent {
        AgentEvent::Done {
            usage: usage(),
            cost: Some(TURN_COST),
            list_cost: Some(TURN_COST),
            context_size: CONTEXT_SIZE,
            context_window: CONTEXT_WINDOW,
            num_turns,
            reason,
        }
    }

    fn auth_error() -> AgentEvent {
        AgentEvent::Error {
            message: ERROR_MESSAGE.into(),
            auth: true,
            totals: RunTotals::default(),
        }
    }

    fn auth_failure() -> Failure {
        Failure {
            message: ERROR_MESSAGE.into(),
            kind: FailureKind::Auth,
        }
    }

    fn retry() -> AgentEvent {
        AgentEvent::Retry {
            attempt: 1,
            message: RETRY_MESSAGE.into(),
            delay_ms: RETRY_DELAY_MS,
        }
    }

    fn pending(id: &str, tool: &str) -> AgentEvent {
        AgentEvent::ToolPending {
            id: id.into(),
            name: tool.into(),
        }
    }

    fn start(id: &str, tool: &str) -> AgentEvent {
        AgentEvent::ToolStart(Box::new(ToolStartEvent {
            id: id.into(),
            tool: Arc::from(tool),
            summary: SUMMARY.into(),
            render_header: None,
            annotation: None,
            input: None,
            raw_input: Some(json!({ "command": SUMMARY })),
            compact_header: None,
        }))
    }

    fn allowed(id: &str, plugin: &str) -> AgentEvent {
        AgentEvent::AllowedByPlugin {
            id: id.into(),
            plugin: plugin.into(),
        }
    }

    fn finished(id: &str, tool: &str, output: &str) -> ToolDoneEvent {
        ToolDoneEvent::new(
            id.into(),
            Arc::from(tool),
            AgentToolOutput::Plain(output.into()),
            false,
        )
    }

    fn tool_done(done: ToolDoneEvent) -> AgentEvent {
        AgentEvent::ToolDone(Box::new(done))
    }

    fn results(done: ToolDoneEvent) -> AgentEvent {
        AgentEvent::ToolResultsSubmitted {
            message: Box::new(tool_results(vec![done])),
        }
    }

    fn part() -> AgentToolPart {
        AgentToolPart {
            id: CALL.into(),
            name: SUMMARY.into(),
            tool: Arc::from(TOOL),
            status: PartStatus::Working,
            body: None,
        }
    }

    /// What `turn` persists for a cancelled stream.
    fn cut_reply() -> Message {
        let note = Cutter::User.cut_reply_note();
        assistant(&[PARTIAL.trim_end(), note].join(CUT_SEPARATOR))
    }

    fn background_wake_run() -> Vec<Step> {
        let moved = ToolDoneEvent {
            backgrounded: true,
            ..finished(CALL, TOOL, RECEIPT)
        };
        vec![
            Step::Started,
            root(appended(Message::user(PROMPT.into()))),
            root(pending(CALL, TOOL)),
            root(turn(calling(CALL, TOOL))),
            root(appended(calling(CALL, TOOL))),
            root(start(CALL, TOOL)),
            root(AgentEvent::ToolMovable {
                id: CALL.into(),
                movable: true,
            }),
            root(tool_done(moved.clone())),
            root(results(moved.clone())),
            root(appended(tool_results(vec![moved]))),
            root(text(ANSWER)),
            root(turn(assistant(ANSWER))),
            root(appended(assistant(ANSWER))),
            root(done(AgentDoneReason::EndTurn, 2)),
            root(AgentEvent::RunStarted {
                origin: RunOrigin::Woken {
                    input: None,
                    text: WAKE_RESULT.into(),
                },
            }),
            root(appended(Message::synthetic(WAKE_RESULT.into()))),
            root(AgentEvent::ObservationLine {
                text: OBSERVATION.into(),
                detail: Some(WAKE_RESULT.into()),
                markdown: false,
                end: Some(TaskEnd::Finished),
            }),
            root(text(WOKEN_ANSWER)),
            root(turn(assistant(WOKEN_ANSWER))),
            root(appended(assistant(WOKEN_ANSWER))),
            root(done(AgentDoneReason::EndTurn, 1)),
        ]
    }

    /// A subagent's runs open with no `RunStarted`, as `run_turns` drives them.
    /// What its relay sends up: no `ToolPending`, its run's `Done` stamped,
    /// then its stamped close.
    fn subagent_run() -> Vec<Step> {
        let read = finished(READ_CALL, READ_TOOL, FILE_TEXT);
        let task = finished(TASK_CALL, TASK_TOOL, SUBAGENT_ANSWER);
        vec![
            Step::Started,
            root(appended(Message::user(PROMPT.into()))),
            root(pending(TASK_CALL, TASK_TOOL)),
            root(turn(calling(TASK_CALL, TASK_TOOL))),
            root(appended(calling(TASK_CALL, TASK_TOOL))),
            root(start(TASK_CALL, TASK_TOOL)),
            child(appended(Message::user(SUBAGENT_PROMPT.into()))),
            child(turn(calling(READ_CALL, READ_TOOL))),
            child(appended(calling(READ_CALL, READ_TOOL))),
            child(start(READ_CALL, READ_TOOL)),
            child(tool_done(read.clone())),
            child(results(read.clone())),
            child(appended(tool_results(vec![read]))),
            child(text(SUBAGENT_ANSWER)),
            child(turn(assistant(SUBAGENT_ANSWER))),
            child(appended(assistant(SUBAGENT_ANSWER))),
            child(done(AgentDoneReason::EndTurn, 2)),
            Step::ChildEnded,
            root(tool_done(task.clone())),
            root(results(task.clone())),
            root(appended(tool_results(vec![task]))),
            root(text(FINAL_ANSWER)),
            root(turn(assistant(FINAL_ANSWER))),
            root(appended(assistant(FINAL_ANSWER))),
            root(done(AgentDoneReason::EndTurn, 2)),
        ]
    }

    fn retry_run() -> Vec<Step> {
        vec![
            Step::Started,
            root(appended(Message::user(PROMPT.into()))),
            root(text(STALE_DELTA)),
            root(retry()),
            root(text(ANSWER)),
            root(turn(assistant(ANSWER))),
            root(appended(assistant(ANSWER))),
            root(done(AgentDoneReason::EndTurn, 1)),
        ]
    }

    /// The cut turn reports what streamed, then the history reports the cut
    /// reply and the marker before the `Done`.
    fn cancel_run() -> Vec<Step> {
        let streamed = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: THOUGHT.into(),
                    signature: None,
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text {
                    text: PARTIAL.into(),
                },
            ],
            ..Default::default()
        };
        vec![
            Step::Started,
            root(appended(Message::user(PROMPT.into()))),
            root(AgentEvent::ThinkingDelta {
                text: THOUGHT.into(),
            }),
            root(text(PARTIAL)),
            root(turn(streamed)),
            root(appended(cut_reply())),
            root(appended(Message::synthetic(USER_CANCEL_MARKER.into()))),
            root(done(AgentDoneReason::Cancelled, 0)),
        ]
    }

    fn tag_of(value: Value) -> String {
        value[TAG].as_str().unwrap_or_default().to_owned()
    }

    fn kind(event: &SessionEvent) -> String {
        tag_of(serde_json::to_value(event).unwrap())
    }

    fn kinds(projected: &[Projected]) -> Vec<String> {
        projected
            .iter()
            .map(|projected| kind(&projected.event))
            .collect()
    }

    fn chunk_ids(projected: &[Projected]) -> Vec<&MessageId> {
        projected
            .iter()
            .filter_map(|projected| match &projected.event {
                SessionEvent::MessageChunk { message, .. } => Some(message),
                _ => None,
            })
            .collect()
    }

    fn last_assistant_commit(projected: &[Projected]) -> &CommittedMessage {
        projected
            .iter()
            .rev()
            .find_map(|projected| match &projected.event {
                SessionEvent::MessageCommitted(committed)
                    if committed.message.role == Role::Assistant =>
                {
                    Some(committed)
                }
                _ => None,
            })
            .unwrap()
    }

    fn last_usage_totals(projected: &[Projected], origin: Option<&Origin>) -> SessionTotals {
        projected
            .iter()
            .rev()
            .filter(|projected| projected.origin.as_ref() == origin)
            .find_map(|projected| match &projected.event {
                SessionEvent::Usage { totals, .. } => Some(totals.clone()),
                _ => None,
            })
            .unwrap()
    }

    #[test_case(prompt_run(), &[] ; "run_started")]
    #[test_case(text(ANSWER), &[CHUNK] ; "text_delta")]
    #[test_case(AgentEvent::ThinkingDelta { text: THOUGHT.into() }, &[CHUNK] ; "thinking_delta")]
    #[test_case(AgentEvent::ProgressUpdate { text: ANSWER.into() }, &[CHUNK] ; "progress_update")]
    #[test_case(pending(READ_CALL, READ_TOOL), &[TOOL_CALL] ; "tool_pending")]
    #[test_case(start(CALL, TOOL), &[TOOL_CALL] ; "tool_start")]
    #[test_case(AgentEvent::ToolOutput { id: CALL.into(), content: FILE_TEXT.into() }, &[TOOL_BODY] ; "tool_output")]
    #[test_case(tool_done(finished(CALL, TOOL, FILE_TEXT)), &[TOOL_CALL] ; "tool_done")]
    #[test_case(moved_end(CALL, TaskEnd::Lost, None), &[] ; "moved_call_ended_before_its_receipt")]
    #[test_case(AgentEvent::SubagentOpened, &[] ; "subagent_opened")]
    #[test_case(AgentEvent::ToolMovable { id: CALL.into(), movable: true }, &[TOOL_MOVABLE] ; "tool_movable")]
    #[test_case(AgentEvent::ToolParts { id: CALL.into(), parts: vec![part()] }, &[TOOL_CALL] ; "tool_parts")]
    #[test_case(turn(assistant(ANSWER)), &[USAGE] ; "turn_complete")]
    #[test_case(results(finished(CALL, TOOL, FILE_TEXT)), &[] ; "tool_results_submitted")]
    #[test_case(appended(assistant(ANSWER)), &[COMMITTED] ; "history_appended")]
    #[test_case(AgentEvent::HistoryReplaced { messages: vec![assistant(ANSWER)] }, &[HISTORY_RESET] ; "history_replaced")]
    #[test_case(AgentEvent::HistoryCut { keep_through: None, context_size: 0 }, &[HISTORY_RESET] ; "history_cut")]
    #[test_case(AgentEvent::RewindMissed, &[NOTICE_KIND] ; "rewind_missed")]
    #[test_case(AgentEvent::QueueItemConsumed { text: PROMPT.into(), images: Vec::new() }, &[] ; "queue_item_consumed")]
    #[test_case(AgentEvent::QueueDrained, &[] ; "queue_drained")]
    #[test_case(done(AgentDoneReason::EndTurn, 1), &[RUN_ENDED] ; "done")]
    #[test_case(AgentEvent::AutoCompacting { context_size: CONTEXT_SIZE, context_window: CONTEXT_WINDOW }, &[] ; "auto_compacting")]
    #[test_case(AgentEvent::CompactionStarted, &[COMPACTION] ; "compaction_started")]
    #[test_case(AgentEvent::CompactionDone { context_size_before: CONTEXT_SIZE, context_size_after: CONTEXT_SIZE, context_window: CONTEXT_WINDOW, summary: ANSWER.into(), duration_ms: DURATION_MS, plugin: None }, &[COMPACTION] ; "compaction_done")]
    #[test_case(retry(), &[RETRY] ; "retry")]
    #[test_case(auth_error(), &[RUN_ENDED] ; "error")]
    #[test_case(AgentEvent::PermissionRequest { id: CALL.into(), tool: ToolKey::Native(Arc::from(TOOL)), scopes: Vec::new(), reason: None }, &[] ; "permission_request")]
    #[test_case(allowed(CALL, PLUGIN), &[TOOL_CALL] ; "allowed_by_plugin")]
    #[test_case(AgentEvent::AuthRequired, &[] ; "auth_required")]
    #[test_case(AgentEvent::Nudge, &[NOTICE_KIND] ; "nudge")]
    #[test_case(AgentEvent::Notice { text: NOTICE.into() }, &[NOTICE_KIND] ; "notice")]
    #[test_case(AgentEvent::ObservationLine { text: OBSERVATION.into(), detail: None, markdown: false, end: Some(TaskEnd::Finished) }, &[OBSERVATION_KIND] ; "observation_line")]
    #[test_case(AgentEvent::Steered { kind: AgentSteerKind::Continued, text: PROMPT.into(), item: None }, &[STEERED] ; "steered")]
    #[test_case(AgentEvent::SubagentHistory { tool_use_id: TASK_CALL.into(), messages: Vec::new() }, &[] ; "subagent_history")]
    #[test_case(AgentEvent::ToolSnapshot { id: CALL.into(), snapshot: BufferSnapshot::plain_text(FILE_TEXT.into()), theme_gen: None }, &[TOOL_BODY] ; "tool_snapshot")]
    #[test_case(AgentEvent::ToolHeaderSnapshot { id: CALL.into(), snapshot: BufferSnapshot::plain_text(SUMMARY.into()), theme_gen: None }, &[TOOL_CALL] ; "tool_header_snapshot")]
    #[test_case(AgentEvent::LiveToolBuf { id: CALL.into(), body: Arc::new(SharedBuf::default()) }, &[] ; "live_tool_buf")]
    #[test_case(AgentEvent::PromptProgress { processed: PROCESSED, total: TOTAL, cache: CACHED }, &[PROMPT_PROGRESS] ; "prompt_progress")]
    #[test_case(AgentEvent::StreamClosed, &[] ; "stream_closed")]
    #[test_case(AgentEvent::ReplyStarted { id: NAMED_REPLY.into() }, &[] ; "reply_started")]
    fn every_agent_event_maps_or_is_dropped(event: AgentEvent, expected: &[&str]) {
        let explorer = explorer();
        let mut projection = projection();
        for step in [Step::Started, root(pending(CALL, TOOL))] {
            projection.project(step.input(&explorer));
        }
        assert_eq!(
            kinds(&projection.project(root(event).input(&explorer))),
            expected
        );
    }

    #[test]
    fn a_message_a_subagent_reads_is_told_under_its_origin() {
        let consumed = AgentEvent::QueueItemConsumed {
            text: PROMPT.into(),
            images: Vec::new(),
        };
        let projected = project_all(vec![Step::Started, child(consumed)]);

        let last = projected.last().unwrap();
        assert_eq!(
            last.event,
            SessionEvent::Steered {
                kind: SteerKind::Interrupted,
                text: PROMPT.into(),
                item: None,
            }
        );
        let origin = last.origin.as_ref();
        assert_eq!(
            origin.map(|origin| origin.parent_tool_call.0.as_str()),
            Some(TASK_CALL)
        );
    }

    fn output(content: &str) -> Step {
        root(AgentEvent::ToolOutput {
            id: CALL.into(),
            content: content.into(),
        })
    }

    fn bodies(projected: &[Projected]) -> Vec<ToolBodyPatch> {
        projected
            .iter()
            .filter_map(|projected| match &projected.event {
                SessionEvent::ToolBody { body, .. } => Some(body.clone()),
                _ => None,
            })
            .collect()
    }

    fn plain_lines(lines: &[&str]) -> Vec<StyledLine> {
        lines
            .iter()
            .map(|text| StyledLine {
                spans: vec![StyledSpan {
                    text: (*text).into(),
                    style: SpanStyle::Default,
                }],
                layout: None,
            })
            .collect()
    }

    fn replaced(lines: &[&str]) -> ToolBodyPatch {
        ToolBodyPatch::Replace {
            head: 0,
            lines: plain_lines(lines),
        }
    }

    fn appended_lines(lines: &[&str]) -> ToolBodyPatch {
        ToolBodyPatch::Append {
            lines: plain_lines(lines),
        }
    }

    fn spliced(head: u32, start: u32, end: u32, lines: &[&str]) -> ToolBodyPatch {
        ToolBodyPatch::Splice {
            head,
            start,
            end,
            lines: plain_lines(lines),
        }
    }

    #[test_case(&["a", "b"], 0, &["a", "b"], None ; "nothing_changed")]
    #[test_case(&["a"], 0, &["a", "a"], Some(appended_lines(&["a"])) ; "a_line_like_the_last_one")]
    #[test_case(&[], 0, &["a"], Some(appended_lines(&["a"])) ; "the_first_line")]
    #[test_case(&["a", "b", "c"], 0, &["a", "x", "y", "c"], Some(spliced(0, 1, 2, &["x", "y"])) ; "a_line_in_the_middle")]
    #[test_case(&["a", "b"], 0, &["x", "a", "b"], Some(spliced(0, 0, 0, &["x"])) ; "a_line_on_top")]
    #[test_case(&["a", "b"], 0, &["a"], Some(spliced(0, 1, 2, &[])) ; "a_line_less")]
    #[test_case(&["a", "b"], 2, &["a", "b"], Some(spliced(2, 2, 2, &[])) ; "the_head_alone")]
    #[test_case(&["a", "b"], 2, &["a", "b", "c"], Some(spliced(2, 2, 2, &["c"])) ; "a_head_with_a_line_more")]
    #[test_case(&["a", "b"], 0, &["x", "y"], Some(replaced(&["x", "y"])) ; "nothing_kept")]
    #[test_case(&["a", "b"], 0, &[], Some(replaced(&[])) ; "emptied")]
    fn a_body_sends_the_smallest_patch(
        sent: &[&str],
        head: usize,
        lines: &[&str],
        expected: Option<ToolBodyPatch>,
    ) {
        let snapshot = |lines: &[&str]| -> Vec<SnapshotLine> {
            let line = |line: &&str| SnapshotLine::plain((*line).into());
            lines.iter().map(line).collect()
        };
        let mut body = Body::default();
        body.update(0, &snapshot(sent), None);
        assert_eq!(body.update(head, &snapshot(lines), None), expected);
    }

    /// The document changed in one line, so its marker stays as it was.
    #[test_case(&["a", "b"], &["a", "c"], 2, 1 ; "of_the_same_length")]
    #[test_case(&["a", "b"], &["a", "b", "c"], 1, 3 ; "a_line_longer")]
    fn a_document_and_its_marker_change_together(
        old: &[&str],
        new: &[&str],
        start: u32,
        sent: usize,
    ) {
        let written = |document: &[&str]| {
            let mut lines = vec![SnapshotLine::plain(OUTPUT_FIRST.into())];
            lines.extend(markdown(document));
            lines.push(SnapshotLine::plain(OUTPUT_LAST.into()));
            lines
        };
        let mut body = Body::default();
        body.update(0, &written(old), None);
        let patch = body.update(0, &written(new), None);
        let Some(ToolBodyPatch::Splice {
            start: from, lines, ..
        }) = patch
        else {
            panic!("{patch:?}");
        };
        assert_eq!((from, lines.len()), (start, sent));
    }

    fn markdown(texts: &[&str]) -> Vec<SnapshotLine> {
        let mut lines: Vec<_> = texts
            .iter()
            .map(|text| SnapshotLine::plain((*text).into()))
            .collect();
        lines[0].layout = Some(LineLayout::Markdown {
            lines: lines.len(),
            max_width: None,
        });
        lines
    }

    fn wire_size(events: &[Projected]) -> usize {
        let size = |told: &Projected| serde_json::to_string(&told.event).unwrap().len();
        events.iter().map(size).sum()
    }

    /// Like a `batch` whose other children are done: it sets its whole body for
    /// each change of the one that still runs.
    #[test]
    fn a_batch_sends_only_the_child_that_changed() {
        let source = [DOCUMENT_LINE; DOCUMENT_LINES];
        let written = |redraw: usize| -> Vec<SnapshotLine> {
            let finished = |child: usize| {
                let title = SnapshotLine::plain(format!("{TOOL} {child}"));
                once(title).chain(markdown(&source))
            };
            let running = SnapshotLine::plain(format!("{OUTPUT_FIRST} {redraw}"));
            let (above, below) = (0..RUNNING_CHILD, RUNNING_CHILD..FINISHED_CHILDREN);
            above
                .flat_map(finished)
                .chain(once(running))
                .chain(below.flat_map(finished))
                .collect()
        };
        let (mut projection, buf) = streaming_call();
        buf.set_lines(written(0));
        assert!(wire_size(&projection.sample()) > FINISHED_CHILDREN * DOCUMENT_BYTES);

        let mut changes = Vec::new();
        for redraw in 1..=REDRAWS {
            buf.set_lines(written(redraw));
            changes.extend(projection.sample());
        }

        assert_eq!(changes.len(), REDRAWS);
        for change in bodies(&changes) {
            assert!(matches!(change, ToolBodyPatch::Splice { lines, .. } if lines.len() == 1));
        }
        let sent = wire_size(&changes);
        assert!(sent < REDRAWS * PATCH_BYTES, "{sent}");
    }

    fn grown() -> String {
        [OUTPUT_FIRST, OUTPUT_NEXT].join(LINE_END)
    }

    #[test_case(
        vec![output(OUTPUT_FIRST), output(&grown()), output(&grown()), output(OUTPUT_NEXT)],
        vec![replaced(&[OUTPUT_FIRST]), appended_lines(&[OUTPUT_NEXT]), spliced(0, 0, 1, &[])]
        ; "appends_while_it_only_grows"
    )]
    #[test_case(
        vec![output(OUTPUT_FIRST), root(tool_done(finished(CALL, TOOL, FILE_TEXT))), output(&grown())],
        vec![replaced(&[OUTPUT_FIRST]), replaced(&[OUTPUT_FIRST, OUTPUT_NEXT])]
        ; "starts_over_once_its_call_ended"
    )]
    fn tool_output_patches_the_body(steps: Vec<Step>, expected: Vec<ToolBodyPatch>) {
        let started = vec![Step::Started, root(start(CALL, TOOL))];
        let projected = project_all(started.into_iter().chain(steps).collect());
        assert_eq!(bodies(&projected), expected);
    }

    /// Like a long, chatty bash: the buffer grows while the agent says
    /// nothing else.
    #[test]
    fn a_live_buffer_streams_without_other_input() {
        let explorer = explorer();
        let mut projection = projection();
        let buf = Arc::new(SharedBuf::default());
        buf.append(SnapshotLine::plain(OUTPUT_FIRST.into()));
        let live = AgentEvent::LiveToolBuf {
            id: CALL.into(),
            body: Arc::clone(&buf),
        };
        let mut projected = Vec::new();
        for step in [Step::Started, root(start(CALL, TOOL)), root(live)] {
            projected.extend(projection.project(step.input(&explorer)));
        }
        buf.append(SnapshotLine::plain(OUTPUT_NEXT.into()));
        buf.append(SnapshotLine::plain(OUTPUT_LAST.into()));
        assert!(projection.changed().now_or_never().is_some(), "{NOT_WOKEN}");
        assert!(
            projection.changed().now_or_never().is_none(),
            "{WOKEN_PER_LINE}"
        );
        projected.extend(projection.sample());
        buf.set_lines(vec![SnapshotLine::plain(OUTPUT_NEXT.into())]);
        let movable = AgentEvent::ToolMovable {
            id: CALL.into(),
            movable: true,
        };
        projected.extend(projection.project(root(movable).input(&explorer)));
        assert_eq!(
            bodies(&projected),
            [
                replaced(&[OUTPUT_FIRST]),
                appended_lines(&[OUTPUT_NEXT, OUTPUT_LAST]),
                replaced(&[OUTPUT_NEXT]),
            ]
        );
    }

    /// A running call and the buffer it writes to.
    fn streaming_call() -> (Projection<impl FnMut() -> String>, Arc<SharedBuf>) {
        let mut projection = projection();
        let buf = Arc::new(SharedBuf::default());
        let live = AgentEvent::LiveToolBuf {
            id: CALL.into(),
            body: Arc::clone(&buf),
        };
        for step in [Step::Started, root(start(CALL, TOOL)), root(live)] {
            projection.project(step.input(&explorer()));
        }
        (projection, buf)
    }

    /// Another call is as good as text: neither says anything about this one.
    fn beside_the_call(step: usize) -> Step {
        if step.is_multiple_of(2) {
            root(text(ANSWER))
        } else {
            root(start(READ_CALL, READ_TOOL))
        }
    }

    /// The buffer grows with every event, so each look that reads it sends a
    /// patch, and the patches count the looks.
    #[test_case(None, vec![] ; "events_of_others_take_no_look")]
    #[test_case(Some(tool_done(finished(CALL, TOOL, FILE_TEXT))), vec![TOOL_BODY, TOOL_CALL] ; "its_own_result_comes_after_its_body")]
    #[test_case(Some(done(AgentDoneReason::EndTurn, 1)), vec![TOOL_BODY, RUN_ENDED] ; "the_end_of_the_run_comes_after_its_body")]
    fn a_body_is_read_per_tick_and_ahead_of_what_ends_its_call(
        last: Option<AgentEvent>,
        expected: Vec<&str>,
    ) {
        let explorer = explorer();
        let (mut projection, buf) = streaming_call();

        let mut looks = 0;
        for step in 0..CHATTY_EVENTS {
            write_to(&buf, OUTPUT_NEXT);
            let projected = projection.project(beside_the_call(step).input(&explorer));
            looks += bodies(&projected).len();
        }
        assert_eq!(looks, 0, "{LOOKED_PER_EVENT}");

        let told = match last {
            Some(event) => kinds(&projection.project(root(event).input(&explorer))),
            None => Vec::new(),
        };
        assert_eq!(told, expected);
        let ticked = bodies(&projection.sample()).len();
        assert_eq!(
            ticked,
            usize::from(expected.is_empty()),
            "{LOOKED_PER_EVENT}"
        );
    }

    /// The host takes events ahead of [`Projection::changed`], so while a
    /// subagent streams without a pause nothing else would send the body.
    #[test]
    fn a_body_keeps_up_with_a_flood_of_other_events() {
        let explorer = explorer();
        let (mut projection, buf) = streaming_call();

        let mut looked_at = Vec::new();
        for step in 0..=FLOOD_TICKS * EVENTS_PER_TICK {
            let at = STARTED_AT + step * SAMPLE_EVERY_MS / EVENTS_PER_TICK;
            write_to(&buf, OUTPUT_NEXT);
            let projected = projection.project(Input::Agent {
                event: text(SUBAGENT_ANSWER),
                subagent: Some(Child {
                    info: &explorer,
                    started_at: STARTED_AT,
                }),
                at,
            });
            if !bodies(&projected).is_empty() {
                looked_at.push(at);
            }
        }
        let due: Vec<u64> = (1..=FLOOD_TICKS)
            .map(|tick| STARTED_AT + tick * SAMPLE_EVERY_MS)
            .collect();
        assert_eq!(looked_at, due, "{LOOKED_PER_EVENT}");
    }

    fn calls(projected: &[Projected]) -> Vec<&ToolCall> {
        projected
            .iter()
            .filter_map(|projected| match &projected.event {
                SessionEvent::ToolCall { call } => Some(call),
                _ => None,
            })
            .collect()
    }

    fn started_as(header: &str, note: Option<&str>) -> Step {
        root(AgentEvent::ToolStart(Box::new(ToolStartEvent {
            id: CALL.into(),
            tool: Arc::from(TOOL),
            summary: header.into(),
            render_header: Some(BufferSnapshot::plain_text(header.into())),
            annotation: note.map(str::to_owned),
            input: None,
            raw_input: None,
            compact_header: None,
        })))
    }

    #[test_case(SUMMARY, 1 ; "the_same_one_is_no_news")]
    #[test_case(DONE_HEADER, 2 ; "a_new_one_is_told")]
    fn a_reply_refreshes_the_header(reply: &str, told: usize) {
        let lines = [reply, OUTPUT_FIRST].map(|line| SnapshotLine::plain(line.into()));
        let replied = AgentEvent::ToolHeaderSnapshot {
            id: CALL.into(),
            snapshot: BufferSnapshot::from_arc(Arc::new(lines.into())),
            theme_gen: None,
        };
        let projected = project_all(vec![
            Step::Started,
            started_as(SUMMARY, None),
            root(replied),
        ]);
        let calls = calls(&projected);
        assert_eq!(calls.len(), told);
        let call = calls[told - 1];
        assert_eq!(call.summary.as_deref(), Some(reply));
        assert_eq!(call.header, plain_lines(&[reply]).pop());
    }

    fn noted(note: Option<&str>) -> ToolDoneEvent {
        ToolDoneEvent {
            annotation: note.map(str::to_owned),
            ..finished(CALL, TOOL, FILE_TEXT)
        }
    }

    fn receipt(done: ToolDoneEvent) -> ToolDoneEvent {
        ToolDoneEvent {
            backgrounded: true,
            ..done
        }
    }

    fn moved_end(id: &str, end: TaskEnd, done: Option<ToolDoneEvent>) -> AgentEvent {
        AgentEvent::MovedCallEnded {
            id: id.into(),
            end,
            done: done.map(Box::new),
        }
    }

    fn moved_done(done: ToolDoneEvent) -> AgentEvent {
        moved_end(&done.id.clone(), TaskEnd::Finished, Some(done))
    }

    #[test_case(Some(TIMEOUT_NOTE), vec![tool_done(noted(Some(DONE_NOTE)))], &[TIMEOUT_NOTE, DONE_NOTE] ; "start_and_done")]
    #[test_case(Some(TIMEOUT_NOTE), vec![tool_done(noted(None))], &[TIMEOUT_NOTE, LINE_COUNT] ; "a_line_count_stands_in_for_a_done_note")]
    #[test_case(None, vec![tool_done(noted(None))], &[LINE_COUNT] ; "line_count_alone")]
    #[test_case(Some(DONE_NOTE), vec![tool_done(noted(Some(DONE_NOTE)))], &[DONE_NOTE] ; "the_same_note_once")]
    #[test_case(Some(COUNT_NOTE), vec![tool_done(receipt(noted(Some(DONE_NOTE)))), moved_done(noted(None))], &[COUNT_NOTE, LINE_COUNT] ; "a_final_result_replaces_the_receipts_note")]
    #[test_case(Some(TIMEOUT_NOTE), vec![tool_done(receipt(noted(Some(DONE_NOTE))))], &[DONE_NOTE] ; "a_moved_call_has_no_timeout")]
    #[test_case(Some(TIMEOUT_NOTE), vec![tool_done(receipt(noted(Some(DONE_NOTE)))), moved_done(noted(None))], &[LINE_COUNT] ; "a_moved_call_that_ended_has_no_timeout")]
    fn a_calls_notes_are_joined(start: Option<&str>, results: Vec<AgentEvent>, notes: &[&str]) {
        let results = results.into_iter().map(root);
        let steps = [Step::Started, started_as(SUMMARY, start)];
        let projected = project_all(steps.into_iter().chain(results).collect());
        let expected = notes.join(ANNOTATION_SEP);
        let last = calls(&projected).pop().unwrap();
        assert_eq!(last.annotation, Some(expected));
    }

    #[test_case(&[PLUGIN, OTHER_PLUGIN], &[PLUGIN, OTHER_PLUGIN] ; "several")]
    #[test_case(&[PLUGIN, OTHER_PLUGIN, PLUGIN], &[PLUGIN, OTHER_PLUGIN] ; "each_once")]
    fn a_call_names_every_plugin_that_allowed_it(plugins: &[&str], expected: &[&str]) {
        let marks = plugins.iter().map(|plugin| root(allowed(CALL, plugin)));
        let steps = [Step::Started, root(start(CALL, TOOL))];
        let projected = project_all(steps.into_iter().chain(marks).collect());
        let last = calls(&projected).pop().unwrap();
        assert_eq!(last.allowed_by, Some(expected.join(ANNOTATION_SEP)));
    }

    fn part_report() -> AgentEvent {
        AgentEvent::ToolParts {
            id: CALL.into(),
            parts: vec![part()],
        }
    }

    #[test_case(
        vec![(ENDED_AT, tool_done(noted(None)))],
        &[(false, None, None)]
        ; "never_moved"
    )]
    #[test_case(
        vec![
            (MOVED_AT, tool_done(receipt(noted(None)))),
            (LATE_AT, part_report()),
        ],
        &[(true, Some(MOVED_AT), None), (true, Some(MOVED_AT), None)]
        ; "still_in_the_background"
    )]
    #[test_case(
        vec![
            (STARTED_AT, part_report()),
            (MOVED_AT, tool_done(receipt(noted(None)))),
            (ENDED_AT, moved_done(noted(None))),
            (LATE_AT, part_report()),
        ],
        &[
            (false, None, None),
            (true, Some(MOVED_AT), None),
            (false, Some(MOVED_AT), Some(ENDED_AT)),
            (false, Some(MOVED_AT), Some(ENDED_AT)),
        ]
        ; "ended"
    )]
    #[test_case(
        vec![
            (STARTED_AT, moved_done(noted(None))),
            (MOVED_AT, tool_done(receipt(noted(None)))),
        ],
        &[(true, Some(MOVED_AT), None), (false, Some(MOVED_AT), Some(MOVED_AT))]
        ; "ended_before_its_receipt"
    )]
    #[test_case(
        vec![
            (STARTED_AT, moved_end(CALL, TaskEnd::Lost, None)),
            (ENDED_AT, tool_done(noted(None))),
        ],
        &[(false, None, None)]
        ; "its_receipt_was_denied"
    )]
    #[test_case(
        vec![
            (MOVED_AT, tool_done(receipt(noted(None)))),
            (ENDED_AT, moved_done(noted(None))),
            (LATE_AT, moved_end(CALL, TaskEnd::Lost, None)),
        ],
        &[(true, Some(MOVED_AT), None), (false, Some(MOVED_AT), Some(ENDED_AT))]
        ; "ended_twice"
    )]
    fn a_moved_call_says_when_it_moved_and_ended(
        events: Vec<(u64, AgentEvent)>,
        expected: &[(bool, Option<u64>, Option<u64>)],
    ) {
        let explorer = explorer();
        let mut projection = projection();
        projection.project(root(start(CALL, TOOL)).input(&explorer));
        let projected: Vec<Projected> = events
            .into_iter()
            .flat_map(|(at, event)| {
                projection.project(Input::Agent {
                    event,
                    subagent: None,
                    at,
                })
            })
            .collect();
        let told: Vec<_> = calls(&projected)
            .iter()
            .map(|call| (call.backgrounded, call.moved_at, call.ended_at))
            .collect();
        assert_eq!(told, expected);
    }

    #[test]
    fn a_moved_call_keeps_the_time_it_ran_before_the_move() {
        let timed = ToolDoneEvent {
            call: Some(Box::new(CallRecord {
                input: json!({}),
                duration: Duration::from_millis(DURATION_MS),
            })),
            ..receipt(noted(None))
        };
        let projected = project_all(vec![
            Step::Started,
            root(start(CALL, TOOL)),
            root(tool_done(timed)),
            root(moved_done(noted(None))),
        ]);
        let ran: Vec<Option<u64>> = calls(&projected)
            .iter()
            .map(|call| call.duration_ms)
            .collect();
        assert_eq!(ran, [None, Some(DURATION_MS), Some(DURATION_MS)]);
    }

    fn part_of(id: &str, status: PartStatus, body: Option<&Arc<SharedBuf>>) -> AgentToolPart {
        AgentToolPart {
            id: id.into(),
            status,
            body: body.cloned(),
            ..part()
        }
    }

    fn working(id: &str, body: &Arc<SharedBuf>) -> AgentToolPart {
        part_of(id, PartStatus::Working, Some(body))
    }

    fn reported(call: &str, parts: Vec<AgentToolPart>) -> Step {
        root(AgentEvent::ToolParts {
            id: call.into(),
            parts,
        })
    }

    fn written(text: &str) -> Arc<SharedBuf> {
        let buf = Arc::new(SharedBuf::default());
        write_to(&buf, text);
        buf
    }

    fn write_to(buf: &SharedBuf, text: &str) {
        buf.append(SnapshotLine::plain(text.into()));
    }

    fn part_bodies(projected: &[Projected]) -> Vec<(&str, ToolBodyPatch)> {
        projected
            .iter()
            .filter_map(|projected| match &projected.event {
                SessionEvent::PartBody { part, body, .. } => Some((part.as_str(), body.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_part_streams_from_the_move_on() {
        let explorer = explorer();
        let mut projection = projection();
        let buf = written(OUTPUT_FIRST);
        let mut before = Vec::new();
        for step in [
            Step::Started,
            root(start(CALL, TOOL)),
            reported(CALL, vec![working(PART, &buf)]),
        ] {
            before.extend(projection.project(step.input(&explorer)));
        }
        write_to(&buf, OUTPUT_NEXT);
        assert!(
            projection.changed().now_or_never().is_none(),
            "{WOKEN_UNMOVED}"
        );
        assert!(part_bodies(&before).is_empty(), "{before:?}");

        let moved = root(tool_done(receipt(noted(None))));
        let moved = projection.project(moved.input(&explorer));
        write_to(&buf, OUTPUT_LAST);
        assert!(projection.changed().now_or_never().is_some(), "{NOT_WOKEN}");
        let grown = projection.sample();

        assert_eq!(kinds(&moved), [TOOL_CALL, PART_BODY]);
        assert_eq!(
            part_bodies(&moved),
            [(PART, replaced(&[OUTPUT_FIRST, OUTPUT_NEXT]))]
        );
        assert_eq!(
            part_bodies(&grown),
            [(PART, appended_lines(&[OUTPUT_LAST]))]
        );
    }

    #[test]
    fn a_part_dropped_and_listed_again_starts_over() {
        let (buf, other) = (written(OUTPUT_FIRST), written(OUTPUT_NEXT));
        let both = || vec![working(PART, &buf), working(OTHER_PART, &other)];
        let projected = project_all(vec![
            Step::Started,
            root(start(CALL, TOOL)),
            root(tool_done(receipt(noted(None)))),
            reported(CALL, both()),
            reported(CALL, vec![working(OTHER_PART, &other)]),
            reported(CALL, both()),
        ]);
        assert_eq!(
            part_bodies(&projected),
            [
                (PART, replaced(&[OUTPUT_FIRST])),
                (OTHER_PART, replaced(&[OUTPUT_NEXT])),
                (PART, replaced(&[OUTPUT_FIRST])),
            ]
        );
    }

    fn ended_moved_call(id: &str, parts: Vec<AgentToolPart>) -> Vec<Step> {
        vec![
            root(start(id, TOOL)),
            reported(id, parts),
            root(tool_done(receipt(finished(id, TOOL, RECEIPT)))),
            root(moved_done(finished(id, TOOL, FILE_TEXT))),
        ]
    }

    #[test_case(TaskEnd::Finished, true, ToolStatus::Done, FILE_TEXT ; "finished")]
    #[test_case(TaskEnd::Failed, true, ToolStatus::Error, FILE_TEXT ; "failed")]
    #[test_case(TaskEnd::Cancelled, true, ToolStatus::Cancelled, FILE_TEXT ; "cancelled")]
    #[test_case(TaskEnd::Lost, false, ToolStatus::Error, RECEIPT ; "lost")]
    fn a_moved_calls_end_sets_its_status_and_output(
        end: TaskEnd,
        replied: bool,
        status: ToolStatus,
        text: &str,
    ) {
        let done = replied.then(|| finished(CALL, TOOL, FILE_TEXT));
        let projected = project_all(vec![
            Step::Started,
            root(start(CALL, TOOL)),
            root(tool_done(receipt(finished(CALL, TOOL, RECEIPT)))),
            root(moved_end(CALL, end, done)),
        ]);
        let last = calls(&projected).pop().unwrap();
        assert_eq!(last.status, status);
        assert_eq!(last.output.as_ref().unwrap().text, text);
        assert!(!last.backgrounded);
    }

    fn pixels() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA))
    }

    fn text_with_image(kind: fn(TextOutput) -> AgentToolOutput) -> AgentToolOutput {
        kind(TextOutput {
            images: vec![pixels()],
            ..TextOutput::from(ANSWER)
        })
    }

    fn picture() -> AgentToolOutput {
        AgentToolOutput::Image {
            source: pixels(),
            text: SUMMARY.into(),
        }
    }

    /// The images a client reads off the call: beside its text, and as its
    /// content.
    fn images_on(call: &ToolCall) -> (usize, usize) {
        let output = call.output.as_ref().unwrap();
        let content = matches!(output.content, Some(ToolContent::Image { .. }));
        (output.images.len(), usize::from(content))
    }

    /// No committed message has the images of a moved call's final result, so
    /// they ride the call, each once. The committed result of any other call
    /// has them, so a text output's never double on the call.
    #[test_case(text_with_image(AgentToolOutput::Plain), (0, 0), (1, 0) ; "beside_plain_text")]
    #[test_case(text_with_image(AgentToolOutput::Markdown), (0, 0), (1, 0) ; "beside_markdown")]
    #[test_case(text_with_image(AgentToolOutput::ReadDir), (0, 0), (1, 0) ; "beside_a_listing")]
    #[test_case(picture(), (0, 1), (0, 1) ; "an_image_output")]
    #[test_case(AgentToolOutput::Plain(ANSWER.into()), (0, 0), (0, 0) ; "no_image")]
    fn only_a_moved_calls_final_result_carries_the_images_beside_its_text(
        output: AgentToolOutput,
        in_place: (usize, usize),
        moved: (usize, usize),
    ) {
        let done = ToolDoneEvent::new(CALL.into(), Arc::from(TOOL), output, false);
        let finals = [
            (vec![tool_done(done.clone())], in_place),
            (
                vec![
                    tool_done(receipt(finished(CALL, TOOL, RECEIPT))),
                    moved_done(done),
                ],
                moved,
            ),
        ];
        for (results, expected) in finals {
            let steps = once(start(CALL, TOOL)).chain(results).map(root).collect();
            let projected = project_all(steps);
            assert_eq!(images_on(calls(&projected).pop().unwrap()), expected);
        }
    }

    /// Several calls with several images each, as a client reads them.
    #[test]
    fn a_committed_result_names_the_call_of_each_image() {
        let images = |id: &str, count| {
            let output = AgentToolOutput::Plain(TextOutput {
                images: vec![pixels(); count],
                ..TextOutput::from(ANSWER)
            });
            ToolDoneEvent::new(id.into(), Arc::from(TOOL), output, false)
        };
        let results = tool_results(vec![images(CALL, 2), images(READ_CALL, 1)]);
        let projected = project_all(vec![root(appended(results))]);
        let Some(SessionEvent::MessageCommitted(committed)) =
            projected.last().map(|projected| &projected.event)
        else {
            panic!("the results never committed: {projected:?}");
        };
        let named: Vec<Option<&str>> = committed
            .message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Image { tool_use_id, .. } => Some(tool_use_id.as_deref()),
                _ => None,
            })
            .collect();
        assert_eq!(named, [Some(CALL), Some(CALL), Some(READ_CALL)]);
    }

    /// Each end, with whether it is a child's.
    fn cut_calls(projected: &[Projected]) -> Vec<(bool, ToolStatus, Option<u64>)> {
        projected
            .iter()
            .filter_map(|projected| match &projected.event {
                SessionEvent::ToolCall { call } if !call.backgrounded => Some((
                    projected.origin.is_some(),
                    call.status.clone(),
                    call.ended_at,
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_session_that_ends_ends_its_moved_calls_once() {
        let explorer = explorer();
        let mut projection = projection();
        for step in [
            Step::Started,
            root(start(CALL, TOOL)),
            root(tool_done(receipt(finished(CALL, TOOL, RECEIPT)))),
            child(start(CALL, TOOL)),
            child(tool_done(receipt(finished(CALL, TOOL, RECEIPT)))),
        ] {
            projection.project(step.input(&explorer));
        }

        let ended = projection.finish(ENDED_AT);

        let cut = |of_child| (of_child, ToolStatus::Cancelled, Some(ENDED_AT));
        assert_eq!(cut_calls(&ended), [cut(true), cut(false)]);
        assert!(projection.finish(LATE_AT).is_empty());
    }

    /// Each subagent still open ends with the session: its run, then the calls
    /// it moved, then itself, in the order they started.
    #[test]
    fn a_session_that_ends_ends_its_open_subagents_once() {
        let mut projection = projection();
        projection.project(Step::Started.input(&explorer()));
        for nth in (0..OPEN_SUBAGENTS).rev() {
            let info = SubagentInfo {
                parent_tool_use_id: minted_id(nth),
                ..explorer()
            };
            for event in [
                start(CALL, TOOL),
                tool_done(receipt(finished(CALL, TOOL, RECEIPT))),
            ] {
                projection.project(Input::Agent {
                    event,
                    subagent: Some(Child {
                        info: &info,
                        started_at: STARTED_AT + u64::from(nth),
                    }),
                    at: STARTED_AT,
                });
            }
        }

        let ended = projection.finish(ENDED_AT);

        assert_eq!(
            kinds(&ended),
            [RUN_ENDED, TOOL_CALL, SUBAGENT].repeat(OPEN_SUBAGENTS as usize)
        );
        let closed: Vec<(String, SubagentStatus, Option<u64>)> = ended
            .into_iter()
            .filter_map(|projected| match projected.event {
                SessionEvent::Subagent {
                    origin,
                    ended: Some(end),
                    ..
                } => Some((origin.parent_tool_call.0, end.status, end.ended_at)),
                _ => None,
            })
            .collect();
        let expected: Vec<_> = (0..OPEN_SUBAGENTS)
            .map(|nth| (minted_id(nth), SubagentStatus::Cancelled, Some(ENDED_AT)))
            .collect();
        assert_eq!(closed, expected);
        assert!(projection.finish(LATE_AT).is_empty());
    }

    /// The clock may step back between the two, and no run time is negative.
    #[test_case(None, ENDED_AT, SubagentStatus::Cancelled, ENDED_AT ; "closed_with_no_report")]
    #[test_case(Some(Ok(SUBAGENT_ANSWER)), ENDED_AT, SubagentStatus::Done, ENDED_AT ; "answered")]
    #[test_case(Some(Err(ERROR_MESSAGE)), ENDED_AT, SubagentStatus::Error, ENDED_AT ; "failed")]
    #[test_case(Some(Ok(SUBAGENT_ANSWER)), STARTED_AT - 1, SubagentStatus::Done, STARTED_AT ; "clock_stepped_back")]
    fn a_subagent_says_when_it_ended(
        report: Option<Result<&str, &str>>,
        at: u64,
        status: SubagentStatus,
        ended_at: u64,
    ) {
        let explorer = explorer();
        match report {
            Some(report) => {
                let report = report.map(str::to_owned).map_err(str::to_owned);
                explorer.control.report(report, None);
            }
            None => {
                explorer.control.end(ControlEnd::Cancelled);
            }
        }
        let mut projection = projection();
        projection.project(child(text(SUBAGENT_ANSWER)).input(&explorer));
        let closed = projection.project(Input::Agent {
            event: AgentEvent::StreamClosed,
            subagent: Some(Child {
                info: &explorer,
                started_at: STARTED_AT,
            }),
            at,
        });
        let Some(SessionEvent::Subagent {
            ended: Some(end), ..
        }) = closed.last().map(|projected| &projected.event)
        else {
            panic!("the subagent never ended: {closed:?}");
        };
        assert_eq!((&end.status, end.ended_at), (&status, Some(ended_at)));
    }

    #[test]
    fn a_subagent_that_closes_ends_its_moved_calls() {
        let projected = project_all(vec![
            Step::Started,
            root(start(TASK_CALL, TASK_TOOL)),
            child(start(CALL, TOOL)),
            child(tool_done(receipt(finished(CALL, TOOL, RECEIPT)))),
            Step::ChildEnded,
        ]);
        let last = calls(&projected).pop().unwrap();
        assert_eq!(last.id.0, CALL);
        assert_eq!(last.status, ToolStatus::Cancelled);
        assert!(!last.backgrounded);
        assert_eq!(kinds(&projected).pop().as_deref(), Some(SUBAGENT));
    }

    /// However many calls a session moves, the projection holds those still
    /// running and the few ended ones a late part report may name.
    #[test]
    fn ended_moved_calls_are_forgotten() {
        let explorer = explorer();
        let mut projection = projection();
        let steps = (0..=2 * ENDED_CALLS_KEPT).flat_map(|nth| {
            let id = minted_id(nth as u32);
            let mut steps = ended_moved_call(&id, vec![working(PART, &written(OUTPUT_FIRST))]);
            steps.insert(
                1,
                root(AgentEvent::LiveToolBuf {
                    id,
                    body: written(OUTPUT_FIRST),
                }),
            );
            steps
        });
        for step in steps {
            projection.project(step.input(&explorer));
        }
        projection.sample();

        let Stream {
            calls,
            ended,
            bodies,
            ..
        } = &projection.root;
        assert_eq!(
            (calls.len(), ended.len(), bodies.len()),
            (0, ENDED_CALLS_KEPT, 0)
        );
    }

    #[test]
    fn a_part_report_after_the_final_result_still_lands() {
        let buf = written(OUTPUT_FIRST);
        let mut steps = ended_moved_call(CALL, vec![part_of(PART, PartStatus::Working, None)]);
        steps.push(reported(
            CALL,
            vec![part_of(PART, PartStatus::Done, Some(&buf))],
        ));
        let projected = project_all(steps);
        let last = calls(&projected).pop().unwrap();
        assert_eq!(last.parts[0].status, ToolStatus::Done);
        assert_eq!(last.output.as_ref().unwrap().text, FILE_TEXT);
        assert_eq!(part_bodies(&projected), [(PART, replaced(&[OUTPUT_FIRST]))]);
    }

    /// The view dropped the call with its part bodies, so a patch that only
    /// adds to them would leave it with a cut body, and no patch with none.
    #[test_case(AgentEvent::HistoryReplaced { messages: vec![assistant(SUMMARY)] }, &[] ; "compacted_with_nothing_new")]
    #[test_case(AgentEvent::HistoryReplaced { messages: vec![assistant(SUMMARY)] }, &[OUTPUT_LAST] ; "compacted_with_more_output")]
    #[test_case(AgentEvent::HistoryCut { keep_through: None, context_size: 0 }, &[] ; "rewound_with_nothing_new")]
    #[test_case(AgentEvent::HistoryCut { keep_through: None, context_size: 0 }, &[OUTPUT_LAST] ; "rewound_with_more_output")]
    fn a_late_part_report_after_a_reset_sends_the_body_whole(reset: AgentEvent, more: &[&str]) {
        let explorer = explorer();
        let mut projection = projection();
        let buf = written(OUTPUT_FIRST);
        let mut view = SessionView::default();
        let mut fold = |projected: Vec<Projected>| {
            for Projected { origin, event } in projected {
                view.apply(&Sequenced {
                    seq: Seq(0),
                    origin,
                    by: None,
                    event,
                });
            }
            view.root.calls.clone()
        };
        for step in ended_moved_call(CALL, vec![working(PART, &buf)]) {
            fold(projection.project(step.input(&explorer)));
        }
        let left = fold(projection.project(root(reset).input(&explorer)));
        assert!(left.is_empty(), "{left:?}");

        for line in more {
            write_to(&buf, line);
        }
        let done = part_of(PART, PartStatus::Done, Some(&buf));
        let late = projection.project(reported(CALL, vec![done]).input(&explorer));

        let whole = [&[OUTPUT_FIRST][..], more].concat();
        assert_eq!(part_bodies(&late), [(PART, replaced(&whole))]);
        let revived = fold(late);
        let body = &revived[&ToolCallId(CALL.into())].part_bodies[PART];
        assert_eq!(body.lines, plain_lines(&whole));
    }

    #[test_case(ended_moved_call(CALL, Vec::new()) ; "a_moved_call_with_no_parts")]
    #[test_case(vec![root(start(CALL, TOOL)), reported(CALL, vec![part()]), root(tool_done(noted(None)))] ; "a_call_that_never_moved")]
    #[test_case(
        (0..=ENDED_CALLS_KEPT)
            .map(|nth| if nth == 0 { CALL.to_owned() } else { minted_id(nth as u32) })
            .flat_map(|id| ended_moved_call(&id, vec![part()]))
            .collect()
        ; "one_pushed_out_by_newer_calls"
    )]
    fn a_part_report_of_a_forgotten_call_says_nothing(steps: Vec<Step>) {
        let explorer = explorer();
        let mut projection = projection();
        for step in steps {
            projection.project(step.input(&explorer));
        }
        let late = projection.project(reported(CALL, vec![part()]).input(&explorer));
        assert!(late.is_empty(), "{late:?}");
    }

    #[test]
    fn a_forgotten_task_reports_no_more_parts() {
        let explorer = explorer();
        let mut projection = projection();
        let ended = [CALL, READ_CALL].map(|id| ended_moved_call(id, vec![part()]));
        for step in ended.into_iter().flatten() {
            projection.project(step.input(&explorer));
        }

        projection.forget(CALL);

        let told = [CALL, READ_CALL].map(|id| {
            let late = projection.project(reported(id, vec![part()]).input(&explorer));
            !late.is_empty()
        });
        assert_eq!(told, [false, true]);
    }

    #[test]
    fn a_later_stamp_names_the_owner() {
        let unowned = SubagentInfo {
            plugin: None,
            ..explorer()
        };
        let owned = explorer();
        let mut projection = projection();
        let projected: Vec<Projected> = [&unowned, &owned]
            .into_iter()
            .flat_map(|info| projection.project(child(text(SUBAGENT_ANSWER)).input(info)))
            .collect();
        let owners: Vec<Option<&str>> = projected
            .iter()
            .filter_map(|projected| match &projected.event {
                SessionEvent::Subagent { plugin, .. } => Some(plugin.as_deref()),
                _ => None,
            })
            .collect();
        assert_eq!(owners, [None, Some(TASK_PLUGIN)]);
    }

    #[test_case(vec![Step::Started], RunCause::Prompt { items: vec![item()] } ; "started_work_names_its_items")]
    #[test_case(vec![root(prompt_run())], RunCause::Prompt { items: Vec::new() } ; "a_prompt_the_host_never_handed_over_names_none")]
    #[test_case(vec![root(AgentEvent::RunStarted { origin: RunOrigin::Woken { input: None, text: WAKE_RESULT.into() } })], RunCause::Wake ; "woken_is_a_wake")]
    #[test_case(vec![root(AgentEvent::RunStarted { origin: RunOrigin::Requested { input: None } })], RunCause::Compact { item: QueueItemId(minted_id(1)) } ; "requested_compact_mints_its_item")]
    #[test_case(vec![child(text(SUBAGENT_ANSWER))], RunCause::Prompt { items: Vec::new() } ; "subagent_runs_from_its_first_word")]
    fn each_run_starts_once_where_it_is_caused(steps: Vec<Step>, expected: RunCause) {
        let causes: Vec<RunCause> = project_all(steps)
            .into_iter()
            .filter_map(|projected| match projected.event {
                SessionEvent::RunStarted { cause, .. } => Some(cause),
                _ => None,
            })
            .collect();
        assert_eq!(causes, [expected]);
    }

    #[test_case(
        vec![Step::Started, root(auth_error())],
        &[RUN_STARTED, RUN_ENDED],
        SessionEvent::RunEnded {
            run: RunId(minted_id(1)),
            outcome: RunOutcome::Error(auth_failure()),
            spent: SessionTotals::default(),
        } ; "startup_error_ends_the_dispatched_run"
    )]
    #[test_case(
        vec![root(auth_error())],
        &[SESSION_ENDED],
        SessionEvent::SessionEnded {
            reason: EndReason::Failed,
            failure: Some(auth_failure()),
            totals: SessionTotals::default(),
        } ; "error_with_no_run_ends_the_session"
    )]
    #[test_case(
        vec![child(auth_error())],
        &[SUBAGENT, RUN_STARTED, RUN_ENDED],
        SessionEvent::RunEnded {
            run: RunId(minted_id(2)),
            outcome: RunOutcome::Error(auth_failure()),
            spent: SessionTotals::default(),
        } ; "subagent_error_ends_its_run"
    )]
    fn errors_end_what_they_can(steps: Vec<Step>, expected_kinds: &[&str], last: SessionEvent) {
        let projected = project_all(steps);
        assert_eq!(kinds(&projected), expected_kinds);
        assert_eq!(
            projected.last().map(|projected| &projected.event),
            Some(&last)
        );
    }

    #[test]
    fn cancel_commits_the_persisted_text_over_its_chunks() {
        let projected = project_all(cancel_run());
        let committed = last_assistant_commit(&projected);
        let stamped = Message {
            message_id: Some(committed.id.0.clone()),
            ..cut_reply()
        };
        assert_eq!(committed.message, stamped);
        assert!(
            chunk_ids(&projected).iter().all(|id| **id == committed.id),
            "the cut reply replaces what streamed"
        );
    }

    #[test]
    fn retry_streams_the_answer_under_a_new_message() {
        let projected = project_all(retry_run());
        let [stale, answer] = chunk_ids(&projected)[..] else {
            panic!("expected a chunk before and after the retry");
        };
        assert_ne!(stale, answer);
        assert_eq!(last_assistant_commit(&projected).id, *answer);
    }

    /// The agent names a reply before it streams, and the commit carries
    /// that name, so chunks, commit and a reopen all agree on the id.
    #[test]
    fn a_named_reply_streams_and_commits_under_its_name() {
        let reply = Message {
            message_id: Some(NAMED_REPLY.into()),
            ..assistant(ANSWER)
        };
        let projected = project_all(vec![
            root(AgentEvent::ReplyStarted {
                id: NAMED_REPLY.into(),
            }),
            root(AgentEvent::TextDelta {
                text: ANSWER.into(),
            }),
            root(appended(reply.clone())),
        ]);
        let named = MessageId(NAMED_REPLY.into());
        assert_eq!(chunk_ids(&projected), [&named]);
        let committed = last_assistant_commit(&projected);
        assert_eq!(committed.id, named);
        assert_eq!(committed.message, reply);
    }

    #[test_case(retry() ; "retry")]
    #[test_case(done(AgentDoneReason::Cancelled, 0) ; "run_end")]
    fn open_calls_are_dropped_on(closing: AgentEvent) {
        let explorer = explorer();
        let mut projection = projection();
        for step in [Step::Started, root(pending(CALL, TOOL)), root(closing)] {
            projection.project(step.input(&explorer));
        }
        assert!(
            projection
                .project(root(allowed(CALL, PLUGIN)).input(&explorer))
                .is_empty()
        );
    }

    #[test]
    fn call_ids_repeat_across_sessions() {
        let projected = project_all(vec![
            Step::Started,
            root(pending(CALL, TOOL)),
            child(pending(CALL, TOOL)),
            child(tool_done(finished(CALL, TOOL, FILE_TEXT))),
            root(allowed(CALL, PLUGIN)),
        ]);
        let Some(SessionEvent::ToolCall { call }) =
            projected.last().map(|projected| &projected.event)
        else {
            panic!("the root's call is still open: {projected:?}");
        };
        assert_eq!(call.status, ToolStatus::Pending);
    }

    #[test]
    fn root_totals_count_every_turn_of_the_tree_once() {
        let projected = project_all(vec![
            Step::Started,
            root(turn(calling(TASK_CALL, TASK_TOOL))),
            child(turn(assistant(SUBAGENT_ANSWER))),
            root(turn(assistant(FINAL_ANSWER))),
        ]);
        let origin = projected
            .iter()
            .find_map(|projected| projected.origin.clone())
            .unwrap();
        let mut whole = SessionTotals::default();
        for _ in 0..3 {
            add(&mut whole, &turn_spent());
        }
        assert_eq!(last_usage_totals(&projected, Some(&origin)), turn_spent());
        assert_eq!(last_usage_totals(&projected, None), whole);
    }

    #[test_case(ProviderStopReason::ToolUse, StopReason::ToolUse ; "a_known_one")]
    #[test_case(ProviderStopReason::Refusal, StopReason::Unknown(json!("refusal")) ; "a_refusal_by_its_name")]
    fn usage_carries_the_turns_stop_reason(reason: ProviderStopReason, told: StopReason) {
        let stopped = TurnCompleteEvent {
            stop_reason: Some(reason),
            ..turn_event(calling(CALL, TOOL))
        };
        let stopped = AgentEvent::TurnComplete(Box::new(stopped));
        let projected = project_all(vec![Step::Started, root(stopped)]);
        let reported = projected
            .iter()
            .find_map(|projected| match &projected.event {
                SessionEvent::Usage { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            });
        assert_eq!(reported, Some(Some(told)));
    }

    /// The close comes after everything the subagent said, and a run it
    /// left open still ends once.
    #[test]
    fn a_subagent_closed_mid_run_ends_its_run_then_itself() {
        let projected = project_all(vec![
            Step::Started,
            child(text(SUBAGENT_ANSWER)),
            Step::ChildEnded,
        ]);
        let (run_end, ended) = (
            &projected[projected.len() - 2],
            &projected[projected.len() - 1],
        );
        assert_eq!(kind(&run_end.event), RUN_ENDED);
        assert!(run_end.origin.is_some());
        assert!(matches!(
            &ended.event,
            SessionEvent::Subagent { ended: Some(end), .. } if end.status == SubagentStatus::Done
        ));
    }

    /// The relay sends a subagent's own end stamped, so its run ends with its
    /// real outcome and bill, and the close after it cuts nothing.
    #[test_case(
        done(AgentDoneReason::EndTurn, 2),
        RunOutcome::Done { reason: DoneReason::EndTurn, num_turns: 2 } ; "done"
    )]
    #[test_case(auth_error(), RunOutcome::Error(auth_failure()) ; "failed")]
    fn a_subagent_run_ends_with_its_own_outcome(end: AgentEvent, expected: RunOutcome) {
        let projected = project_all(vec![
            Step::Started,
            child(text(SUBAGENT_ANSWER)),
            child(end),
            Step::ChildEnded,
        ]);
        let child_ends: Vec<&RunOutcome> = projected
            .iter()
            .filter(|projected| projected.origin.is_some())
            .filter_map(|projected| match &projected.event {
                SessionEvent::RunEnded { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect();
        assert_eq!(child_ends, [&expected]);
    }

    #[test]
    fn subagent_is_announced_once_and_ended_once() {
        let mut steps = subagent_run();
        steps.push(Step::ChildEnded);
        let projected = project_all(steps);
        let states: Vec<(&Option<Origin>, &Origin, &Option<SubagentEnd>)> = projected
            .iter()
            .filter_map(|projected| match &projected.event {
                SessionEvent::Subagent { origin, ended, .. } => {
                    Some((&projected.origin, origin, ended))
                }
                _ => None,
            })
            .collect();
        let (_, child, first) = states[0];
        assert!(first.is_none());
        assert_eq!(
            states.iter().filter(|(.., ended)| ended.is_some()).count(),
            1
        );
        assert!(states.iter().all(|(about, ..)| about.is_none()));
        assert!(
            projected
                .iter()
                .filter_map(|projected| projected.origin.as_ref())
                .all(|origin| origin == child)
        );
    }

    fn todo() -> AgentToolOutput {
        AgentToolOutput::TodoList(vec![TodoItem {
            content: SUMMARY.into(),
            status: TodoStatus::InProgress,
            priority: TodoPriority::High,
        }])
    }

    fn grep() -> AgentToolOutput {
        AgentToolOutput::GrepResult {
            entries: vec![GrepFileEntry {
                path: FILE_PATH.into(),
                groups: vec![GrepMatchGroup::single(1, FILE_TEXT)],
            }],
        }
    }

    #[test_case(AgentToolOutput::Diff { path: FILE_PATH.into(), before: String::new(), after: FILE_TEXT.into(), summary: SUMMARY.into() }, Some(DIFF) ; "diff")]
    #[test_case(AgentToolOutput::ReadCode { path: FILE_PATH.into(), start_line: 1, lines: vec![FILE_TEXT.into()], total_lines: 1, instructions: None }, Some(READ_CODE) ; "read_code")]
    #[test_case(AgentToolOutput::WriteCode { path: FILE_PATH.into(), byte_count: FILE_TEXT.len(), lines: vec![FILE_TEXT.into()] }, Some(WRITE_CODE) ; "write_code")]
    #[test_case(todo(), Some(TODO_LIST) ; "todo_list")]
    #[test_case(grep(), Some(GREP_RESULT) ; "grep_result")]
    #[test_case(AgentToolOutput::Image { source: ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA)), text: SUMMARY.into() }, Some(IMAGE) ; "image")]
    #[test_case(AgentToolOutput::Markdown(TextOutput::from(ANSWER)), Some(MARKDOWN) ; "markdown")]
    #[test_case(AgentToolOutput::Instructions { blocks: vec![InstructionBlock { path: FILE_PATH.into(), content: FILE_TEXT.into() }] }, Some(INSTRUCTIONS) ; "instructions")]
    #[test_case(AgentToolOutput::Plain(TextOutput::from(ANSWER)), None ; "plain")]
    fn tool_output_keeps_what_frontends_render(output: AgentToolOutput, expected: Option<&str>) {
        let content = tool_output(&output).content;
        let tag = content.map(|content| tag_of(serde_json::to_value(content).unwrap()));
        assert_eq!(tag.as_deref(), expected);
    }

    fn instruction() -> InstructionBlock {
        InstructionBlock {
            path: FILE_PATH.into(),
            content: FILE_TEXT.into(),
        }
    }

    #[test_case(AgentToolOutput::Plain ; "plain")]
    #[test_case(AgentToolOutput::Markdown ; "markdown")]
    #[test_case(AgentToolOutput::ReadDir ; "read_dir")]
    fn a_text_output_carries_its_instructions_apart(kind: fn(TextOutput) -> AgentToolOutput) {
        let output = tool_output(&kind(TextOutput {
            instructions: Some(vec![instruction()]),
            ..TextOutput::from(ANSWER)
        }));
        assert_eq!(output.text, ANSWER);
        assert_eq!(output.instructions, instruction_files(&[instruction()]));
    }

    #[test]
    fn read_code_keeps_its_own_instructions() {
        let output = tool_output(&AgentToolOutput::ReadCode {
            path: FILE_PATH.into(),
            start_line: 1,
            lines: vec![ANSWER.into()],
            total_lines: 1,
            instructions: Some(vec![instruction()]),
        });
        assert!(output.instructions.is_empty());
        assert!(output.text.contains(FILE_TEXT), "{output:?}");
        assert!(matches!(
            output.content,
            Some(ToolContent::ReadCode { instructions, .. })
                if instructions == instruction_files(&[instruction()])
        ));
    }

    #[test_case(Fixture::BackgroundWake, background_wake_run() ; "background_wake")]
    #[test_case(Fixture::Subagent, subagent_run() ; "subagent")]
    #[test_case(Fixture::RetryMidStream, retry_run() ; "retry_mid_stream")]
    #[test_case(Fixture::Cancel, cancel_run() ; "cancel")]
    fn fixture_matches_its_trajectory(fixture: Fixture, steps: Vec<Step>) {
        let recorded: String = project_all(steps)
            .into_iter()
            .zip(1..)
            .map(|(projected, seq)| {
                let sequenced = Sequenced {
                    seq: Seq(seq),
                    origin: projected.origin,
                    by: None,
                    event: projected.event,
                };
                serde_json::to_string(&sequenced).unwrap() + LINE_END
            })
            .collect();
        let path = fixture.path();
        if env::var(UPDATE_FIXTURES).is_ok_and(|value| value == UPDATE) {
            fs::write(&path, &recorded).unwrap();
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap_or_default(),
            recorded,
            "{} is stale, record it again with `{RECORD}`",
            fixture.name()
        );
    }
}
