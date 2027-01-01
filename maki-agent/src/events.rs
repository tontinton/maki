//! What a session says while it runs, and the one stream that carries it to the host.

use std::sync::Arc;
use std::time::Duration;

use maki_config::ToolKey;
use maki_providers::{
    AgentError, ContentBlock, ImageSource, Message, RequestOptions, Role, StopReason, TaskEnd,
    TokenUsage,
};
use serde::{Deserialize, Serialize};
use strum::{Display, VariantArray};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::SessionControl;
use crate::buffer::{BufferSnapshot, SharedBuf};
use crate::spend::RunTotals;
use crate::tool_output::{ToolInput, ToolOutput};

const UNKNOWN_TOOL: &str = "unknown";
/// One spelling for the mark, whether the UI draws it on a row or
/// `maki.agent.call_tool` hands it to a caller's `on_annotation`.
pub const ALLOWED_BY: &str = "allowed by";
/// Between the notes of one call's annotation.
pub const ANNOTATION_SEP: &str = " · ";

#[derive(Debug, Clone)]
pub struct ToolStartEvent {
    pub id: String,
    pub tool: Arc<str>,
    pub summary: String,
    pub render_header: Option<BufferSnapshot>,
    pub annotation: Option<String>,
    pub input: Option<ToolInput>,
    pub raw_input: Option<serde_json::Value>,
    /// Alternate plain text for compact displays.
    pub compact_header: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ToolDoneEvent {
    pub id: String,
    pub tool: Arc<str>,
    pub output: Arc<ToolOutput>,
    pub is_error: bool,
    pub annotation: Option<String>,
    pub written_path: Option<String>,
    /// Only dispatch fills this, so an event made up anywhere else (a
    /// doom-loop refusal, a restored transcript) has none.
    pub call: Option<Box<CallRecord>>,
    /// The call moved to the background and `output` is its receipt. Travels
    /// live only: a restored transcript shows the receipt text alone.
    pub backgrounded: bool,
}

#[derive(Debug, Clone)]
pub struct CallRecord {
    /// After every input hook had its say.
    pub input: serde_json::Value,
    pub duration: Duration,
}

impl ToolDoneEvent {
    pub fn new(id: String, tool: Arc<str>, output: ToolOutput, is_error: bool) -> Self {
        Self {
            id,
            tool,
            output: Arc::new(output),
            is_error,
            annotation: None,
            written_path: None,
            call: None,
            backgrounded: false,
        }
    }

    pub fn error(id: String, message: impl Into<String>) -> Self {
        let message: String = message.into();
        Self::new(
            id,
            Arc::from(UNKNOWN_TOOL),
            ToolOutput::Plain(message.into()),
            true,
        )
    }

    pub fn written_path(&self) -> Option<&str> {
        if self.is_error {
            return None;
        }
        self.written_path
            .as_deref()
            .or_else(|| self.output.written_path())
    }
}

pub fn tool_results(results: Vec<ToolDoneEvent>) -> Message {
    let mut content = Vec::with_capacity(results.len());
    let mut images = Vec::new();
    let mut receipts = Vec::new();
    for r in results {
        images.extend(r.output.images().iter().map(|source| ContentBlock::Image {
            source: source.clone(),
            tool_use_id: Some(r.id.clone()),
        }));
        if r.backgrounded {
            receipts.push(r.id.clone());
        }
        content.push(ContentBlock::ToolResult {
            tool_use_id: r.id,
            content: r.output.as_text(),
            is_error: r.is_error,
            loaded_tools: r.output.loaded_tools().to_vec(),
        });
    }
    // Anthropic wants every tool_result before other content in the user
    // message, so images go after all results.
    content.extend(images);
    Message {
        role: Role::User,
        content: content.into(),
        receipts,
        ..Default::default()
    }
}

/// Why a run ended. The provider's `StopReason` describes one turn, this
/// describes the whole run, including the endings only the agent knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display, VariantArray)]
#[strum(serialize_all = "snake_case")]
pub enum DoneReason {
    EndTurn,
    MaxTokens,
    MaxTurns,
    /// The session spent its `max_budget_usd`.
    MaxBudget,
    Cancelled,
    /// A compaction run ended. No turn ends this way, so a goal loop never
    /// sees it as a turn boundary.
    Compact,
    /// Nothing new reached the model: an `agent.user_message` layer dropped
    /// the message, or [`crate::Agent::resume`] found nothing to answer.
    Dropped,
}

impl From<Option<StopReason>> for DoneReason {
    /// We only ask at the end of a turn that called no tool, so a tool-use stop
    /// and a provider that says nothing both mean the same thing: it is over.
    fn from(reason: Option<StopReason>) -> Self {
        match reason {
            Some(StopReason::MaxTokens) => Self::MaxTokens,
            Some(StopReason::EndTurn | StopReason::ToolUse | StopReason::Refusal) | None => {
                Self::EndTurn
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerKind {
    MessageRewritten,
    MessageDropped,
    /// `agent.stop` kept the run going after the model ended its turn.
    Continued,
    /// `agent.compact.before` deferred an automatic compaction; the text is
    /// the nudge that becomes the model's next message.
    CompactDeferred,
    /// The layer's post-compaction words from `agent.compact.before`.
    CompactContinued,
}

/// Why a session ended, as `SessionEnd` handlers see it in `data.reason`.
/// `Shutdown`, `Reload`, `Replaced`, and `Completed` tear the host down: no
/// UI is left to talk to and every handler shares one grace period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
#[strum(serialize_all = "snake_case")]
pub enum SessionEndReason {
    /// Every client left the session, as with `/new` or a pick of another one.
    Reset,
    /// Nothing says it any more. Plugins may still name it.
    Load,
    /// The tab was closed.
    Delete,
    /// The process is exiting.
    Shutdown,
    /// `/reload` is rebuilding the plugin host. The session carries on in the
    /// next generation, so a handler cleaning up for good wants `Shutdown`.
    Reload,
    /// An ACP client loaded this session again while it was open, and the
    /// reload took its place.
    Replaced,
    /// A headless run finished.
    Completed,
}

/// Skips a note the call already shows. A `code_execution` run sends the same
/// "allowed by" mark for every call a plugin let through.
pub fn append_annotation(annotation: &mut Option<String>, note: &str) {
    match annotation {
        Some(shown) if shown.split(ANNOTATION_SEP).any(|shown| shown == note) => {}
        Some(shown) => {
            shown.push_str(ANNOTATION_SEP);
            shown.push_str(note);
        }
        None => *annotation = Some(note.to_owned()),
    }
}

/// Spelled the way `maki.task.list()` spells a task's status, so a part reads
/// like any other task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartStatus {
    Working,
    Done,
    Error,
    Cancelled,
}

/// A piece of a call, like the `bash` child of a `batch`, that gets its own
/// task under the call once the call moves. A subagent child already has a
/// task of its own, so it is never a part.
#[derive(Debug, Clone)]
pub struct ToolPart {
    /// Stable across reports, or the part opens a new tab each time.
    pub id: String,
    pub name: String,
    pub tool: Arc<str>,
    pub status: PartStatus,
    pub body: Option<Arc<SharedBuf>>,
}

/// Why a run exists. The session knows it when the run starts, so hosts read
/// it here instead of guessing from the events that follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOrigin {
    Prompt {
        text: String,
    },
    /// A `/compact`.
    Compact,
    /// Background work finished and the host started a run for it.
    Woken {
        text: String,
    },
    /// A plugin's `request_compact`.
    Requested,
}

impl RunOrigin {
    /// Prompt or Woken: the runs `TurnStart`, `TurnEnd` and `TurnError`
    /// describe. A compaction is never a turn, cancelled or not.
    pub fn is_turn(&self) -> bool {
        matches!(self, Self::Prompt { .. } | Self::Woken { .. })
    }
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// The first event of every run, before anything can fail, so each run
    /// opens with its origin and ends with exactly one `Done` or `Error`.
    RunStarted {
        origin: RunOrigin,
    },
    /// A reply began streaming, ahead of its first delta, or ahead of its
    /// `TurnComplete` when nothing streamed. Its assistant message joins the
    /// history under `id`, so a host names the deltas, the turn's usage and
    /// the commit alike. Each attempt has its own.
    ReplyStarted {
        id: String,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    /// A note the model wrote to the user between tool calls.
    ProgressUpdate {
        text: String,
    },
    ToolPending {
        id: String,
        name: String,
    },
    ToolStart(Box<ToolStartEvent>),
    /// `content` is the **full accumulated output** so far, not a delta.
    /// Producers must accumulate into a growing buffer and send the whole thing each flush.
    ToolOutput {
        id: String,
        content: String,
    },
    ToolDone(Box<ToolDoneEvent>),
    /// A call that moved to the background ended, told once by whatever
    /// settled its receipt. The work races its receipt on another task, so
    /// this may come before the `ToolDone` that says the call moved.
    MovedCallEnded {
        id: String,
        end: TaskEnd,
        /// The final result, `None` for a call that ended without one.
        done: Option<Box<ToolDoneEvent>>,
    },
    /// A running top-level call gained (`true`) or lost a background hook, so
    /// a Ctrl+B press would move it now.
    ToolMovable {
        id: String,
        movable: bool,
    },
    /// What a running top-level call is made of now, see [`ToolPart`].
    ToolParts {
        id: String,
        parts: Vec<ToolPart>,
    },
    TurnComplete(Box<TurnCompleteEvent>),
    ToolResultsSubmitted {
        message: Box<Message>,
    },
    /// A message joined the history as history keeps it: stamped, and a
    /// prompt as the model saw it. [`History`] tells every append exactly
    /// once and in order, whoever made it, so folding these over the
    /// history a session opened with gives the one it holds.
    ///
    /// [`History`]: crate::History
    HistoryAppended {
        message: Box<Message>,
    },
    /// The history was rewritten and is now `messages`: a compaction, a cut,
    /// or thinking dropped from earlier turns.
    HistoryReplaced {
        messages: Vec<Message>,
    },
    /// A rewind cut the history back to its first messages: through the one
    /// whose id is `keep_through`, or to none when `None`. `context_size` is
    /// what the kept messages measure now.
    HistoryCut {
        keep_through: Option<String>,
        context_size: u32,
    },
    /// A rewind found no message under the id it named, as after a
    /// compaction that landed since it was asked for, so it cut nothing.
    RewindMissed,
    /// The session stays on the model `spec`, as the switch to another failed. It
    /// comes ahead of the end of the run that tried it.
    ModelKept {
        spec: String,
    },
    QueueItemConsumed {
        text: String,
        images: Vec<ImageSource>,
    },
    Done {
        usage: TokenUsage,
        /// Billed cost for the whole run, `None` while nothing was priced.
        cost: Option<f64>,
        /// What the run would have billed at the provider's published list
        /// price, un-subsidised. Equals `cost` on an ordinary metered run and
        /// stands beside a `$0` one, so a budget plugin can charge against
        /// either. `None` only when no model in the run had a price table.
        list_cost: Option<f64>,
        context_size: u32,
        context_window: u32,
        num_turns: u32,
        reason: DoneReason,
    },
    AutoCompacting {
        context_size: u32,
        context_window: u32,
    },
    CompactionStarted,
    CompactionDone {
        context_size_before: u32,
        context_size_after: u32,
        context_window: u32,
        /// So a plugin can check the summary kept what matters.
        summary: String,
        duration_ms: u64,
        /// The plugin whose `agent.compact` layer returned the result, `None` for maki's own.
        plugin: Option<String>,
    },
    Retry {
        attempt: u32,
        message: String,
        delay_ms: u64,
    },
    Error {
        message: String,
        /// The provider rejected the credentials, so a re-login is what fixes it.
        auth: bool,
        /// What the run spent before it failed, the same bill a `Done` carries,
        /// so a frontend settles either ending alike. Empty when no run started.
        totals: RunTotals,
    },
    PermissionRequest {
        id: String,
        tool: ToolKey,
        scopes: Vec<String>,
        /// Why a plugin escalated this call to the user, if one did.
        reason: Option<String>,
    },
    /// A `permission.prompt` layer allowed a call that would have prompted.
    /// The prompt is where the user learns what the agent is about to do, so
    /// a frontend marks the row instead. `id` is the closest row the user can
    /// see: for a call inside `code_execution` that is the script's row.
    AllowedByPlugin {
        id: String,
        plugin: String,
    },
    AuthRequired,
    Nudge,
    /// One line for the user about something the host did that the transcript
    /// won't show, like telling the model the date changed or rebuilding the
    /// prompt.
    Notice {
        text: String,
    },
    /// The transcript line of an observation the loop just accepted, such as
    /// a background result. History keeps the observation, so a restore
    /// shows the same line.
    ObservationLine {
        text: String,
        /// What the line unfolds to, see `observation_detail`.
        detail: Option<String>,
        /// `detail` is markdown, see [`Message::markdown`].
        markdown: bool,
        /// Set when the line answers a background task, for its colored dot.
        end: Option<TaskEnd>,
    },
    /// A plugin changed the run in a way the transcript alone would not show.
    /// `text` is the message as sent, the reason for a drop, or the message
    /// that kept the run going.
    Steered {
        kind: SteerKind,
        text: String,
        /// The queue item of a dropped message, for whoever keeps the queue.
        item: Option<String>,
    },
    SubagentHistory {
        tool_use_id: String,
        messages: Vec<Message>,
    },
    /// Stamped with a session a plugin opened by chat session id, ahead of
    /// its first prompt. No call opened it, so no run's bill holds what it
    /// spends.
    SubagentOpened,
    ToolSnapshot {
        id: String,
        snapshot: BufferSnapshot,
    },
    ToolHeaderSnapshot {
        id: String,
        snapshot: BufferSnapshot,
    },
    LiveToolBuf {
        id: String,
        body: Arc<SharedBuf>,
    },
    PromptProgress {
        processed: u32,
        total: u32,
        cache: u32,
    },
    /// End of a session's event stream. Unstamped, it is emitted only by
    /// [`EventStreamGuard::drop`] and swallowed by [`SessionEvents::next`], so
    /// a consumer sees `None` instead. Stamped with a subagent, it is that
    /// subagent's last event in its parent's stream, after everything it
    /// said, so the parent's reader learns of the end in order.
    StreamClosed,
}

impl AgentEvent {
    pub fn error(error: &AgentError, totals: RunTotals) -> Self {
        Self::Error {
            message: error.user_message(),
            auth: error.is_auth_error(),
            totals,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnCompleteEvent {
    /// The reply as plugins hear it, ahead of its tool calls.
    /// `HistoryAppended` cannot stand in: history never gets the reply of a
    /// compaction or one without text, and keeps a cut one with a note.
    pub message: Message,
    pub usage: TokenUsage,
    pub model: String,
    /// The provider slug that served the turn. `model` is a bare id with no
    /// provider in it, so a provider reached only in earlier turns could not be
    /// named without this.
    pub provider: Arc<str>,
    pub cost: Option<f64>,
    /// What the same turn would have cost at the provider's published list
    /// price, `Some` only when the model is subsidised by a flat
    /// subscription and `cost` is therefore always `$0`. Narrower than the
    /// ledger's `list_cost`, which banks the list price on every model: this
    /// one exists to be shown beside a `$0` bill, so a metered turn has
    /// nothing to add. See [`maki_providers::Model::subsidised_list_cost`].
    pub subsidised_list_cost: Option<f64>,
    /// Tokens the next request would carry. This is the one context number
    /// the host reports, so `Done` and the compaction trigger agree with it.
    pub context_size: Option<u32>,
    /// The model's context window, so consumers can gauge `context_size`
    /// against the ceiling without resolving the model.
    pub context_window: u32,
    /// Why the model stopped, as the provider said. `None` for a turn cut
    /// mid-stream, whose `usage` is an estimate since the provider's count
    /// never arrived, or a provider that did not say.
    pub stop_reason: Option<StopReason>,
    /// The whole attempt that answered, without retries or backoff.
    pub duration_ms: u64,
    /// From the same start to the first event that is not prompt progress,
    /// `None` when nothing was streamed.
    pub ttft_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct SubagentInfo {
    pub parent_tool_use_id: String,
    pub name: String,
    pub prompt: Option<String>,
    pub model: Option<String>,
    /// What the subagent actually runs with, already reconciled against its
    /// model. `None` means unknown (a restore predating it), which reads as
    /// the parent's settings.
    pub opts: Option<RequestOptions>,
    pub answer_tx: Option<UnboundedSender<String>>,
    /// How a host reaches this subagent: its inbox, status and stop. Every
    /// subagent has one, so a chat without one has not heard from its
    /// subagent yet.
    pub control: Arc<SessionControl>,
    /// The model's call this session runs under when that is not its own
    /// `task` call, like the `batch` it is a child of. Once that call moves,
    /// `/tasks` lists the session under it.
    pub parent_call: Option<String>,
    /// The plugin that opened the session. `/tasks` names it as the owner
    /// once the call the session runs under moved.
    pub plugin: Option<Arc<str>>,
}

#[derive(Debug, Clone)]
pub struct EventSender {
    tx: UnboundedSender<Envelope>,
    run_id: u64,
}

impl EventSender {
    pub fn new(tx: UnboundedSender<Envelope>, run_id: u64) -> Self {
        Self { tx, run_id }
    }

    pub fn send(&self, event: impl Into<AgentEvent>) -> Result<(), AgentError> {
        self.tx
            .send(Envelope {
                event: event.into(),
                subagent: None,
                run_id: self.run_id,
            })
            .map_err(|_| AgentError::Channel)
    }

    pub fn send_envelope(&self, envelope: Envelope) -> Result<(), AgentError> {
        self.tx.send(envelope).map_err(|_| AgentError::Channel)
    }

    pub fn try_send(&self, event: impl Into<AgentEvent>) {
        let _ = self.tx.send(Envelope {
            event: event.into(),
            subagent: None,
            run_id: self.run_id,
        });
    }

    pub fn run_id(&self) -> u64 {
        self.run_id
    }

    /// Same stream, different run. Lets a session body stamp per-turn ids
    /// without keeping the [`EventStreamGuard`] in scope.
    pub fn with_run_id(&self, run_id: u64) -> Self {
        Self {
            tx: self.tx.clone(),
            run_id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Envelope {
    pub event: AgentEvent,
    pub subagent: Option<SubagentInfo>,
    pub run_id: u64,
}

impl Envelope {
    /// The marker that ends the stream it rides. A subagent's own close is
    /// stamped and passes through.
    pub fn closes_stream(&self) -> bool {
        self.subagent.is_none() && matches!(self.event, AgentEvent::StreamClosed)
    }
}

/// Every run opens with [`AgentEvent::RunStarted`], so the newest one is all
/// a host needs to know whose events it is reading.
#[derive(Default)]
pub struct RunTracker {
    run: Option<(u64, RunOrigin)>,
}

impl RunTracker {
    /// Feed every envelope, in order. Returns the origin of the run it
    /// belongs to, or `None` for a run that never announced itself, like a
    /// stale sender's.
    pub fn observe(&mut self, envelope: &Envelope) -> Option<&RunOrigin> {
        if let AgentEvent::RunStarted { origin } = &envelope.event
            && envelope.subagent.is_none()
        {
            self.run = Some((envelope.run_id, origin.clone()));
        }
        self.run
            .as_ref()
            .filter(|(run_id, _)| *run_id == envelope.run_id)
            .map(|(_, origin)| origin)
    }
}

/// The only way to create a session event stream.
///
/// Never key a loop off sender disconnect instead: Lua tool contexts retain
/// [`EventSender`] clones until the VM garbage-collects them, which never
/// happens on an idle VM.
pub fn event_stream() -> (EventStreamGuard, SessionEvents) {
    let (tx, rx) = unbounded_channel();
    (EventStreamGuard { tx }, SessionEvents { rx, closed: false })
}

/// Dropping this ends the stream, and it is the only thing that does. Handing
/// out [`EventSender`]s is free, none of them extend it.
///
/// Nothing here bounds *when* the drop happens, that is the owner's job. An
/// owner that parks the guard in a struct (the Lua subagent session does) is
/// promising that the struct dies on a path it controls, not on a garbage
/// collector's schedule.
#[derive(Debug)]
pub struct EventStreamGuard {
    tx: UnboundedSender<Envelope>,
}

impl EventStreamGuard {
    pub fn sender(&self, run_id: u64) -> EventSender {
        EventSender::new(self.tx.clone(), run_id)
    }
}

impl Drop for EventStreamGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(Envelope {
            event: AgentEvent::StreamClosed,
            subagent: None,
            run_id: 0,
        });
    }
}

/// The single reader of a session's stream. Not `Clone`: two readers would
/// split the terminal item and one of them would wait forever.
#[derive(Debug)]
pub struct SessionEvents {
    rx: UnboundedReceiver<Envelope>,
    /// Kept instead of dropping `rx`, so a retained [`EventSender`] still
    /// reports success: the stream ends because the marker said so, never
    /// because a sender happened to notice a dead channel.
    closed: bool,
}

impl SessionEvents {
    /// `None` once the stream closed, forever after. The marker rides the same
    /// FIFO as the events, so everything sent before the guard dropped is
    /// delivered first and everything sent after it is lost. That is why a
    /// session drops its guard only once the run returned and history landed.
    ///
    /// Cancel-safe: the only suspension point is tokio's `recv`, which
    /// leaves a queued envelope in the queue when dropped.
    pub async fn next(&mut self) -> Option<Envelope> {
        if self.closed {
            return None;
        }
        match self.rx.recv().await {
            Some(envelope) if !envelope.closes_stream() => Some(envelope),
            _ => {
                self.closed = true;
                None
            }
        }
    }

    /// What was sent behind the end, which nobody hears but a test.
    pub async fn late_for_test(&mut self) -> Option<Envelope> {
        self.rx.recv().await
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use std::pin::pin;
    use test_case::test_case;

    use super::*;
    use crate::tool_output::tests::text_with_images;

    #[test_case(None ; "no_stop_reason")]
    #[test_case(Some(StopReason::ToolUse) ; "tool_use")]
    fn stop_reason_without_its_own_ending_becomes_end_turn(stop: Option<StopReason>) {
        assert_eq!(DoneReason::from(stop), DoneReason::EndTurn);
    }

    #[test]
    fn tool_results_builds_message_with_tool_result_blocks_and_receipts() {
        let msg = tool_results(vec![
            ToolDoneEvent {
                call: None,
                id: "t1".into(),
                tool: Arc::from("bash"),
                output: Arc::new(ToolOutput::Plain("ok".into())),
                is_error: false,
                annotation: None,
                written_path: None,
                backgrounded: true,
            },
            ToolDoneEvent {
                call: None,
                id: "t2".into(),
                tool: Arc::from("read"),
                output: Arc::new(ToolOutput::Plain("fail".into())),
                is_error: true,
                annotation: None,
                written_path: None,
                backgrounded: false,
            },
        ]);
        assert!(matches!(msg.role, Role::User));
        assert_eq!(msg.content.len(), 2);
        assert_eq!(msg.receipts, ["t1"]);
        assert!(
            matches!(&msg.content[0], ContentBlock::ToolResult { tool_use_id, is_error, .. } if tool_use_id == "t1" && !is_error)
        );
        assert!(
            matches!(&msg.content[1], ContentBlock::ToolResult { tool_use_id, is_error, .. } if tool_use_id == "t2" && *is_error)
        );
    }

    #[test]
    fn tool_results_appends_images_after_all_results() {
        let image = |data: &str| ToolOutput::Image {
            source: maki_providers::ImageSource::new(
                maki_providers::ImageMediaType::Png,
                Arc::from(data),
            ),
            text: "[image: pic.png 1KB]".into(),
        };
        let done = |id: &str, output: ToolOutput| ToolDoneEvent {
            call: None,
            id: id.into(),
            tool: Arc::from("t"),
            output: Arc::new(output),
            is_error: false,
            annotation: None,
            written_path: None,
            backgrounded: false,
        };

        let mcp_images = ToolOutput::Plain(text_with_images(&["b25l", "dHdv"]));

        let msg = tool_results(vec![
            done("t1", image("aGVsbG8=")),
            done("t2", mcp_images),
            done("t3", image("aW1n")),
        ]);
        let pixels: Vec<(Option<&str>, &str)> = msg
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Image {
                    source,
                    tool_use_id,
                } => Some((tool_use_id.as_deref(), &*source.data)),
                _ => None,
            })
            .collect();
        assert_eq!(
            pixels,
            [
                (Some("t1"), "aGVsbG8="),
                (Some("t2"), "b25l"),
                (Some("t2"), "dHdv"),
                (Some("t3"), "aW1n"),
            ]
        );
        assert_eq!(msg.content.len(), 7);
        assert!(
            matches!(&msg.content[0], ContentBlock::ToolResult { tool_use_id, content, .. } if tool_use_id == "t1" && content == "[image: pic.png 1KB]")
        );
        assert!(
            matches!(&msg.content[1], ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "t2")
        );
        assert!(
            matches!(&msg.content[2], ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "t3")
        );
    }

    #[test_case(
        ToolOutput::WriteCode { path: "/old/path".into(), byte_count: 10, lines: vec![] },
        Some("/new/path".into()), false, Some("/new/path")
        ; "prefers_field_over_output"
    )]
    #[test_case(
        ToolOutput::Diff { path: "/diff/path".into(), before: String::new(), after: String::new(), summary: String::new() },
        None, false, Some("/diff/path")
        ; "falls_back_to_output"
    )]
    #[test_case(
        ToolOutput::Plain("failed".into()), Some("/some/path".into()), true, None
        ; "none_when_error"
    )]
    fn tool_done_written_path(
        output: ToolOutput,
        written_path: Option<String>,
        is_error: bool,
        expected: Option<&str>,
    ) {
        let event = ToolDoneEvent {
            call: None,
            id: "id".into(),
            tool: Arc::from("tool"),
            output: Arc::new(output),
            is_error,
            annotation: None,
            written_path,
            backgrounded: false,
        };
        assert_eq!(event.written_path(), expected);
    }

    const STREAM_RUN_IDS: [u64; 3] = [1, 2, 3];

    const STILL_PENDING: &str = "an empty stream must not resolve `next()`";

    const NO_LATE_EVENTS: &str = "events queued after the marker must stay invisible";

    async fn drain(events: &mut SessionEvents) -> Vec<u64> {
        let mut seen = Vec::new();
        while let Some(envelope) = events.next().await {
            seen.push(envelope.run_id);
        }
        seen
    }

    /// The ordering the whole design rests on: the marker rides the same FIFO
    /// as the events, so nothing queued before it is lost. The first `next()`
    /// is polled on an empty queue and then dropped, the way a `select!` arm
    /// in the SDK pump does, and it must not swallow what lands afterwards.
    #[tokio::test]
    async fn queued_events_arrive_in_order_before_the_close() {
        let (guard, mut events) = event_stream();
        {
            let mut pending = pin!(events.next());
            assert!(pending.as_mut().now_or_never().is_none(), "{STILL_PENDING}");
            for run_id in STREAM_RUN_IDS {
                guard.sender(run_id).send(AgentEvent::Nudge).unwrap();
            }
        }
        drop(guard);
        assert_eq!(drain(&mut events).await, STREAM_RUN_IDS);
    }

    /// The marker is a point of no return, even for a reader that has not
    /// polled yet. A Lua tool context parks a sender on an idle VM forever, so
    /// its late send has to look fine to it and stay invisible to the reader.
    #[tokio::test]
    async fn events_sent_after_the_close_are_never_observed() {
        let (guard, mut events) = event_stream();
        let retained = guard.sender(STREAM_RUN_IDS[0]);
        retained.send(AgentEvent::Nudge).unwrap();
        drop(guard);
        retained.send(AgentEvent::Nudge).unwrap();
        assert_eq!(
            drain(&mut events).await,
            [STREAM_RUN_IDS[0]],
            "{NO_LATE_EVENTS}"
        );
        assert!(events.next().await.is_none(), "{NO_LATE_EVENTS}");
    }

    /// A derived sender is just another clone: it stamps its own run id on the
    /// same FIFO, and dropping it neither ends nor extends the stream.
    #[tokio::test]
    async fn with_run_id_restamps_without_forking_the_stream() {
        let (guard, mut events) = event_stream();
        let original = guard.sender(STREAM_RUN_IDS[0]);
        let derived = original.with_run_id(STREAM_RUN_IDS[1]);
        derived.send(AgentEvent::Nudge).unwrap();
        drop(derived);
        original.send(AgentEvent::Nudge).unwrap();
        drop(guard);
        assert_eq!(
            drain(&mut events).await,
            [STREAM_RUN_IDS[1], STREAM_RUN_IDS[0]],
            "{NO_LATE_EVENTS}"
        );
    }

    /// A consumer that exits first (SDK stdout closed, ACP client gone) leaves
    /// the guard sending the marker into a dead channel, often while unwinding.
    #[test]
    fn dropping_the_guard_after_the_reader_is_harmless() {
        let (guard, events) = event_stream();
        let retained = guard.sender(STREAM_RUN_IDS[0]);
        drop(events);
        drop(guard);
        assert!(matches!(
            retained.send(AgentEvent::Nudge),
            Err(AgentError::Channel)
        ));
    }
}
