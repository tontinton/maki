use std::any::Any;
use std::fmt::Write;
use std::ops::AddAssign;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::FutureExt;
use maki_config::ToolKey;
use maki_providers::{
    AgentError, ContentBlock, ImageSource, Message, RequestOptions, Role, StopReason, TaskEnd,
    TokenUsage, add_cost,
};
use maki_storage::eprintln;
use maki_storage::usage::UsageLog;
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use strum::{Display, VariantArray};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, watch};
use tracing::warn;

use crate::SessionControl;
pub const NO_FILES_FOUND: &str = "No files found";
const UNPRICED_UNDER_CAP: &str =
    "maki has no price for this model, so --max-budget-usd does not count its turns";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrepFileEntry {
    pub path: String,
    pub groups: Vec<GrepMatchGroup>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrepMatchGroup {
    pub lines: Vec<GrepLine>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrepLine {
    pub line_nr: usize,
    pub text: String,
    pub is_match: bool,
    /// `text` lost its end to the line limit and closes with a marker the
    /// file does not have.
    #[serde(default)]
    pub cut: bool,
}

impl GrepLine {
    pub fn matched(line_nr: usize, text: impl Into<String>) -> Self {
        Self {
            line_nr,
            text: text.into(),
            is_match: true,
            cut: false,
        }
    }

    pub fn context(line_nr: usize, text: impl Into<String>) -> Self {
        Self {
            line_nr,
            text: text.into(),
            is_match: false,
            cut: false,
        }
    }
}

impl GrepMatchGroup {
    pub fn single(line_nr: usize, text: impl Into<String>) -> Self {
        Self {
            lines: vec![GrepLine::matched(line_nr, text)],
        }
    }

    pub fn match_count(&self) -> usize {
        self.lines.iter().filter(|l| l.is_match).count()
    }
}

impl GrepFileEntry {
    pub fn match_count(&self) -> usize {
        self.groups.iter().map(|g| g.match_count()).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
    #[serde(default)]
    pub priority: TodoPriority,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl TodoStatus {
    pub fn marker(self) -> &'static str {
        match self {
            Self::Completed => "[✓]",
            Self::InProgress => "[•]",
            Self::Pending => "[ ]",
            Self::Cancelled => "[x]",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, strum::Display)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TodoPriority {
    High,
    #[default]
    Medium,
    Low,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolInput {
    Code {
        language: String,
        code: String,
    },
    /// Nothing produces this anymore (script rendering moved to Lua), but
    /// old persisted sessions still contain it and must keep loading.
    Script {
        language: String,
        code: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstructionBlock {
    pub path: String,
    pub content: String,
}

/// How the model reads the instruction files after a call's own text.
fn append_instructions(out: &mut String, blocks: &[InstructionBlock]) {
    for InstructionBlock { path, content } in blocks {
        out.push_str("\n\n---\nInstructions from: ");
        out.push_str(path);
        out.push('\n');
        out.push_str(content);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextOutput {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Vec<InstructionBlock>>,
    /// Structured plugin state saved with the session, so `restore` never
    /// has to re-parse its own llm output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<serde_json::Value>,
    /// Deferred MCP tools this call loaded, by wire name; copied into the
    /// [`ContentBlock::ToolResult`] for providers to expand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_tools: Vec<String>,
    /// Pixels the call returned beside its text, in the order `text` marks
    /// them. Each rides to the model as a [`ContentBlock::Image`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageSource>,
}

impl From<String> for TextOutput {
    fn from(text: String) -> Self {
        Self {
            text,
            instructions: None,
            state: None,
            loaded_tools: Vec::new(),
            images: Vec::new(),
        }
    }
}

impl From<&str> for TextOutput {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl<'de> Deserialize<'de> for TextOutput {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Legacy(String),
            Full {
                text: String,
                #[serde(default)]
                instructions: Option<Vec<InstructionBlock>>,
                #[serde(default)]
                state: Option<serde_json::Value>,
                #[serde(default)]
                loaded_tools: Vec<String>,
                #[serde(default)]
                images: Vec<ImageSource>,
            },
        }
        match Raw::deserialize(deserializer)? {
            Raw::Legacy(text) => Ok(text.into()),
            Raw::Full {
                text,
                instructions,
                state,
                loaded_tools,
                images,
            } => Ok(Self {
                text,
                instructions,
                state,
                loaded_tools,
                images,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolOutput {
    Plain(TextOutput),
    Markdown(TextOutput),
    ReadCode {
        path: String,
        start_line: usize,
        lines: Vec<String>,
        #[serde(default)]
        total_lines: usize,
        #[serde(default)]
        instructions: Option<Vec<InstructionBlock>>,
    },
    ReadDir(TextOutput),
    Diff {
        path: String,
        before: String,
        after: String,
        summary: String,
    },
    TodoList(Vec<TodoItem>),
    WriteCode {
        path: String,
        byte_count: usize,
        lines: Vec<String>,
    },

    GrepResult {
        entries: Vec<GrepFileEntry>,
    },
    /// Only here so legacy sessions still deserialize. Batch is a Lua
    /// plugin now and stores plain text plus a `state` payload, so the old
    /// per-child `entries` are dropped on load: nothing can render them.
    Batch {
        text: String,
    },
    Instructions {
        blocks: Vec<InstructionBlock>,
    },
    Image {
        source: maki_providers::ImageSource,
        /// Caption for the tool_result block, e.g. "[image: slack.jpeg 222KB]";
        /// the pixels ride separately as a `ContentBlock::Image`.
        text: String,
    },
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Whether the state a plugin saves can repeat its output. The keys are its own words.
fn holds_text(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(_) => true,
        serde_json::Value::Array(items) => items.iter().any(holds_text),
        serde_json::Value::Object(fields) => fields.values().any(holds_text),
        _ => false,
    }
}

/// Saturating arithmetic so callers can't overflow with any combination of inputs.
fn lines_remaining_after(total: usize, start_line: usize, shown: usize) -> usize {
    let end = start_line.saturating_add(shown).saturating_sub(1);
    total.saturating_sub(end)
}

impl ToolOutput {
    /// Short header suffix summarizing the output, e.g. `12 lines`.
    /// The UI uses it on tool completion, and `maki.agent.call_tool` falls
    /// back to it when the tool's reply has no annotation of its own.
    pub fn annotation(&self) -> Option<String> {
        match self {
            Self::ReadCode {
                lines, total_lines, ..
            } => {
                let shown = lines.len();
                if *total_lines > shown {
                    Some(format!("{shown} of {total_lines} lines"))
                } else {
                    Some(counted(shown, "line", "lines"))
                }
            }
            Self::WriteCode { byte_count, .. } => Some(counted(*byte_count, "byte", "bytes")),
            Self::GrepResult { entries } => {
                let matches: usize = entries.iter().map(|e| e.match_count()).sum();
                Some(format!(
                    "{} in {}",
                    counted(matches, "match", "matches"),
                    counted(entries.len(), "file", "files")
                ))
            }
            Self::ReadDir(t) => Some(counted(t.text.lines().count(), "entry", "entries")),
            Self::Plain(text) | Self::Markdown(text) if !text.text.is_empty() => {
                Some(counted(text.text.lines().count(), "line", "lines"))
            }
            Self::Image { text, .. } => Some(
                text.strip_prefix("[image: ")
                    .and_then(|t| t.strip_suffix(']'))
                    .unwrap_or(text)
                    .to_string(),
            ),
            _ => None,
        }
    }

    /// Only here for old persisted sessions that still have `WriteCode`/`Diff` variants.
    /// New code should use `ToolDoneEvent::written_path` instead.
    pub fn written_path(&self) -> Option<&str> {
        match self {
            Self::WriteCode { path, .. } | Self::Diff { path, .. } => Some(path),
            _ => None,
        }
    }

    pub fn instructions(&self) -> Option<&[InstructionBlock]> {
        match self {
            Self::Plain(t) | Self::Markdown(t) | Self::ReadDir(t) => t.instructions.as_deref(),
            Self::ReadCode { instructions, .. } => instructions.as_deref(),
            _ => None,
        }
    }

    pub fn loaded_tools(&self) -> &[String] {
        match self {
            Self::Plain(t) | Self::Markdown(t) => &t.loaded_tools,
            _ => &[],
        }
    }

    pub fn images(&self) -> &[ImageSource] {
        match self {
            Self::Plain(t) | Self::Markdown(t) | Self::ReadDir(t) => &t.images,
            Self::Image { source, .. } => slice::from_ref(source),
            _ => &[],
        }
    }

    pub fn owned_instructions(&self) -> Option<Vec<InstructionBlock>> {
        self.instructions()
            .filter(|b| !b.is_empty())
            .map(|b| b.to_vec())
    }

    pub fn is_markdown(&self) -> bool {
        matches!(self, Self::Markdown(_))
    }

    pub fn state(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Plain(t) | Self::Markdown(t) | Self::ReadDir(t) => t.state.as_ref(),
            _ => None,
        }
    }

    pub fn structured_display_text(&self) -> Option<String> {
        match self {
            Self::Diff { .. }
            | Self::ReadCode { .. }
            | Self::ReadDir(_)
            | Self::WriteCode { .. }
            | Self::GrepResult { .. }
            | Self::TodoList(_) => Some(self.as_display_text()),
            _ => None,
        }
    }

    /// The text a [`HookStage::Output`] hook may read and rewrite, or `None`
    /// when the output has none to lend. Only a plain-text shape with no text
    /// in its `state` qualifies: the other variants render from their own
    /// fields, and a `state` sidecar is saved with the session and re-rendered
    /// on restore, so text a hook redacted would come back verbatim after a
    /// restart. Numbers, like how many calls a task made, hold none.
    ///
    /// One accessor for both directions, so a getter and a setter can never
    /// drift into letting a hook read text it cannot write back.
    ///
    /// [`HookStage::Output`]: crate::tools::HookStage::Output
    pub fn filterable_text_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Plain(t) | Self::Markdown(t) | Self::ReadDir(t)
                if !t.state.as_ref().is_some_and(holds_text) =>
            {
                Some(&mut t.text)
            }
            _ => None,
        }
    }

    /// A hook that denies an output only ever saw its text, so the pixels
    /// beside it go too.
    pub fn drop_images(&mut self) {
        if let Self::Plain(t) | Self::Markdown(t) | Self::ReadDir(t) = self {
            t.images.clear();
        }
    }

    pub fn as_text(&self) -> String {
        let mut out = match self {
            Self::Diff { summary, .. } => summary.clone(),
            Self::TodoList(_) => "ok".into(),
            _ => self.as_display_text(),
        };
        if let Some(blocks) = self.instructions() {
            append_instructions(&mut out, blocks);
        }
        out
    }

    /// `None` for images and diffs, which have no slot for blocks.
    pub fn instructions_slot(&mut self) -> Option<&mut Option<Vec<InstructionBlock>>> {
        match self {
            Self::Plain(t) | Self::Markdown(t) | Self::ReadDir(t) => Some(&mut t.instructions),
            Self::ReadCode { instructions, .. } => Some(instructions),
            _ => None,
        }
    }

    pub fn as_display_text(&self) -> String {
        match self {
            Self::Plain(t) | Self::Markdown(t) | Self::ReadDir(t) => t.text.clone(),
            Self::ReadCode {
                start_line,
                lines,
                total_lines,
                ..
            } => {
                let mut out: String = lines
                    .iter()
                    .enumerate()
                    .map(|(i, line)| format!("{}: {line}", start_line + i))
                    .collect::<Vec<_>>()
                    .join("\n");
                let remaining = lines_remaining_after(*total_lines, *start_line, lines.len());
                if remaining > 0 {
                    out.push_str(&format!(
                        "\n\n...\n\nTruncated lines: {}-{}. Use offset={} to read further.",
                        start_line + lines.len(),
                        total_lines,
                        start_line + lines.len(),
                    ));
                }
                out
            }
            Self::Diff {
                path,
                before,
                after,
                summary,
            } => crate::diff::unified_text(
                before,
                after,
                summary,
                &crate::tools::relative_path(path),
            ),
            Self::TodoList(items) => {
                if items.is_empty() {
                    return "No todos.".into();
                }
                items
                    .iter()
                    .map(|t| format!("{} ({}) {}", t.status.marker(), t.priority, t.content))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            Self::WriteCode {
                path, byte_count, ..
            } => {
                let display = crate::tools::relative_path(path);
                format!("wrote {byte_count} bytes to {display}")
            }
            Self::GrepResult { entries } => {
                let mut out = String::new();
                for (i, entry) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str(&entry.path);
                    out.push(':');
                    let has_context = entry.groups.iter().any(|g| g.lines.len() > 1);
                    for (gi, group) in entry.groups.iter().enumerate() {
                        if gi > 0 && has_context {
                            out.push_str("\n  --");
                        }
                        for line in &group.lines {
                            let sep = if line.is_match { ":" } else { " " };
                            let _ = write!(out, "\n  {}{sep} {}", line.line_nr, line.text);
                        }
                    }
                }
                out
            }
            Self::Batch { text } | Self::Image { text, .. } => text.clone(),
            Self::Instructions { blocks } => {
                let mut out = String::new();
                append_instructions(&mut out, blocks);
                out
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolStartEvent {
    pub id: String,
    pub tool: Arc<str>,
    pub summary: String,
    pub render_header: Option<BufferSnapshot>,
    pub annotation: Option<String>,
    pub input: Option<ToolInput>,
    pub raw_input: Option<serde_json::Value>,
    /// Alternate plain text for compact displays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_header: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDoneEvent {
    pub id: String,
    pub tool: Arc<str>,
    pub output: Arc<ToolOutput>,
    pub is_error: bool,
    pub annotation: Option<String>,
    pub written_path: Option<String>,
    /// Only dispatch fills this, so an event made up anywhere else (a
    /// doom-loop refusal, a restored transcript) has none.
    #[serde(skip)]
    pub call: Option<Box<CallRecord>>,
    /// The call moved to the background and `output` is its receipt. Travels
    /// live only: a restored transcript shows the receipt text alone.
    #[serde(skip)]
    pub backgrounded: bool,
}

#[derive(Debug, Clone)]
pub struct CallRecord {
    /// After every input hook had its say.
    pub input: serde_json::Value,
    pub duration: Duration,
}

const UNKNOWN_TOOL: &str = "unknown";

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
        content,
        receipts,
        ..Default::default()
    }
}

/// Why a run ended. The provider's `StopReason` describes one turn, this
/// describes the whole run, including the endings only the agent knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Display, VariantArray)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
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

/// One spelling for the mark, whether the UI draws it on a row or
/// `maki.agent.call_tool` hands it to a caller's `on_annotation`.
pub const ALLOWED_BY: &str = "allowed by";

/// Between the notes of one call's annotation.
pub const ANNOTATION_SEP: &str = " · ";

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
#[derive(Debug, Clone, Serialize)]
pub struct ToolPart {
    /// Stable across reports, or the part opens a new tab each time.
    pub id: String,
    pub name: String,
    pub tool: Arc<str>,
    pub status: PartStatus,
    pub body: Option<Arc<SharedBuf>>,
}

/// A host input's number in its session, from 1. A cancel names the newest
/// one it covers, so it reaches what was sent before it and nothing after.
pub type InputId = u64;

/// Why a run exists. The session knows it when the run starts, so hosts read
/// it here instead of guessing from the events that follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "origin", rename_all = "snake_case")]
pub enum RunOrigin {
    /// Answers host input `input`.
    Prompt { input: InputId, text: String },
    /// A host `/compact`.
    Compact { input: InputId },
    /// Background work finished and woke the session. `input` is the one a host
    /// started the run with, `None` for a run the session started itself.
    Woken {
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<InputId>,
        text: String,
    },
    /// A plugin's `request_compact`, with `input` as for [`Self::Woken`].
    Requested {
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<InputId>,
    },
}

impl RunOrigin {
    /// The host input this run answers, `None` for one no host started.
    pub fn input(&self) -> Option<InputId> {
        match self {
            Self::Prompt { input, .. } | Self::Compact { input } => Some(*input),
            Self::Woken { input, .. } | Self::Requested { input } => *input,
        }
    }

    /// Prompt or Woken: the runs `TurnStart`, `TurnEnd` and `TurnError`
    /// describe. A compaction is never a turn, cancelled or not.
    pub fn is_turn(&self) -> bool {
        matches!(self, Self::Prompt { .. } | Self::Woken { .. })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    QueueItemConsumed {
        text: String,
        images: Vec<ImageSource>,
    },
    QueueDrained,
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
        #[serde(skip_serializing_if = "Option::is_none")]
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
        #[serde(flatten)]
        totals: RunTotals,
    },
    PermissionRequest {
        id: String,
        tool: ToolKey,
        scopes: Vec<String>,
        /// Why a plugin escalated this call to the user, if one did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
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
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        markdown: bool,
        /// Set when the line answers a background task, for its colored dot.
        #[serde(skip_serializing_if = "Option::is_none")]
        end: Option<TaskEnd>,
    },
    /// A plugin changed the run in a way the transcript alone would not show.
    /// `text` is the message as sent, the reason for a drop, or the message
    /// that kept the run going.
    Steered {
        kind: SteerKind,
        text: String,
        /// The queue item of a dropped message, for whoever keeps the queue.
        #[serde(skip)]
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
        /// Which theme baked these colors. `None` for live output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        theme_gen: Option<u64>,
    },
    ToolHeaderSnapshot {
        id: String,
        snapshot: BufferSnapshot,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        theme_gen: Option<u64>,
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

/// Wakes a loop, the UI's or a session host's, so a change made on another
/// thread shows now, not on the loop's next timed poll. Wakes pile up into one
/// until the loop looks, so a plugin writing in a tight loop costs one frame,
/// not one per write.
#[derive(Clone, Default)]
pub struct UiWaker(Arc<Notify>);

impl UiWaker {
    pub fn wake(&self) {
        self.0.notify_one();
    }

    /// Resolves once a wake came in that the loop has not taken yet.
    pub async fn woken(&self) {
        self.0.notified().await;
    }

    /// Takes a pending wake without waiting for one.
    pub fn take_wake(&self) -> bool {
        self.woken().now_or_never().is_some()
    }
}

/// Names one whole write of a buf. Appends keep it, so of two snapshots with the
/// same one the later only adds lines to the earlier, and nobody has to compare
/// them to know. It is never reused while somebody holds it.
#[derive(Debug, Clone, Default)]
pub struct WriteId(Arc<()>);

impl PartialEq for WriteId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Default)]
struct Written {
    snapshot: BufferSnapshot,
    id: WriteId,
}

/// Append-only buffer for streaming tool output to the UI. Writers append
/// to a watch channel, readers get a cheap Arc clone through a [`BufWatch`].
pub struct SharedBuf {
    committed: watch::Sender<Written>,
    /// Never marks anything seen, so a watch cloned from it sees the buf's
    /// content once a write happened, and nothing on an untouched buf.
    unseen: watch::Receiver<Written>,
    /// The loops that read this buffer when it changes: the UI for a plugin
    /// window that shows it, and the session host for a tool body it streams
    /// to its clients.
    wakers: Mutex<Vec<UiWaker>>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Opaque click handler owned by the Lua layer. It lives on the buffer
    /// itself, not on any one handle, so every handle wrapping this buf,
    /// even a foreign wrapper in another task, reaches the same handler.
    click: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
    notifying: AtomicBool,
}

impl SharedBuf {
    pub fn new() -> Self {
        let (committed, unseen) = watch::channel(Written::default());
        Self {
            committed,
            unseen,
            wakers: Mutex::default(),
            on_change: Mutex::new(None),
            click: Mutex::new(None),
            notifying: AtomicBool::new(false),
        }
    }

    pub fn set_click(&self, f: Arc<dyn Any + Send + Sync>) {
        *self.click.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    pub fn click(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.click.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear_click(&self) {
        *self.click.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Fires synchronously after every `append`/`set_lines`, on the
    /// mutating thread. The callback must not mutate this buffer; recursive
    /// notifications are silently dropped. One slot only: a second call
    /// replaces the previous watcher.
    pub fn set_on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.on_change.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// A watcher keeps everything it captured alive for as long as it is
    /// installed, so owners must clear it once the watching task retires.
    pub fn clear_on_change(&self) {
        *self.on_change.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Adding the same waker twice is a no-op.
    pub fn wake_on_change(&self, waker: &UiWaker) {
        let mut wakers = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        if !wakers.iter().any(|known| Arc::ptr_eq(&known.0, &waker.0)) {
            wakers.push(waker.clone());
        }
    }

    fn notify_change(&self) {
        for waker in self.wakers.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            waker.wake();
        }
        if self.notifying.swap(true, Ordering::AcqRel) {
            return;
        }
        let cb = self
            .on_change
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb();
        }
        self.notifying.store(false, Ordering::Release);
    }

    pub fn append(&self, line: SnapshotLine) {
        self.committed
            .send_modify(|written| Arc::make_mut(&mut written.snapshot.lines).push(line));
        self.notify_change();
    }

    pub fn set_lines(&self, lines: Vec<SnapshotLine>) {
        self.set_lines_with_head(lines, 0);
    }

    /// See [`BufferSnapshot::head`].
    pub fn set_lines_with_head(&self, lines: Vec<SnapshotLine>, head: usize) {
        self.committed.send_replace(Written {
            snapshot: BufferSnapshot {
                lines: Arc::new(lines),
                head,
            },
            id: WriteId::default(),
        });
        self.notify_change();
    }

    pub fn len(&self) -> usize {
        self.committed.borrow().snapshot.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn read(&self) -> Arc<Vec<SnapshotLine>> {
        self.take().lines
    }

    pub fn take(&self) -> BufferSnapshot {
        self.committed.borrow().snapshot.clone()
    }
}

/// One reader of a [`SharedBuf`]. A moved call streams into one buf that two
/// places draw, the row it left and its task tab. So every reader keeps its
/// own mark, and one reading never hides a change from the other.
pub struct BufWatch {
    buf: Arc<SharedBuf>,
    rx: watch::Receiver<Written>,
}

impl BufWatch {
    pub fn new(buf: Arc<SharedBuf>) -> Self {
        let rx = buf.unseen.clone();
        Self { buf, rx }
    }

    pub fn buf(&self) -> &Arc<SharedBuf> {
        &self.buf
    }

    /// The buf's lines, if they changed since this watch last looked.
    pub fn changed(&mut self) -> Option<BufferSnapshot> {
        self.written().map(|(snapshot, _)| snapshot)
    }

    /// The same, with the whole write the lines go back to.
    pub fn written(&mut self) -> Option<(BufferSnapshot, WriteId)> {
        if !self.rx.has_changed().unwrap_or(false) {
            return None;
        }
        let written = self.rx.borrow_and_update();
        Some((written.snapshot.clone(), written.id.clone()))
    }
}

impl Default for SharedBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SharedBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedBuf").finish_non_exhaustive()
    }
}

impl Serialize for SharedBuf {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_unit()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BufferSnapshot {
    pub lines: Arc<Vec<SnapshotLine>>,
    /// How many leading lines say what the buffer is about, like the command
    /// above a bash output. A tool row that moved to the background keeps
    /// only these, because the rest now streams in the task's tab.
    #[serde(skip)]
    pub head: usize,
}

impl BufferSnapshot {
    pub fn from_arc(lines: Arc<Vec<SnapshotLine>>) -> Self {
        Self { lines, head: 0 }
    }

    /// The [`Self::head`] lines alone, or `None` when there are none.
    pub fn head_only(&self) -> Option<Self> {
        let head = self.head.min(self.lines.len());
        (head > 0).then(|| Self {
            lines: Arc::new(self.lines[..head].to_vec()),
            head,
        })
    }

    pub fn plain_text(text: String) -> Self {
        Self::from_arc(Arc::new(vec![SnapshotLine::plain(text)]))
    }

    pub fn first_line_text(&self) -> String {
        self.lines
            .first()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect())
            .unwrap_or_default()
    }

    /// The lines as they were set. What the UI lays out itself reads as its
    /// source, a folded part included.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            for span in &line.spans {
                out.push_str(&span.text);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotLine {
    pub spans: Vec<SnapshotSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<LineLayout>,
}

impl SnapshotLine {
    pub fn plain(text: String) -> Self {
        Self::from(vec![SnapshotSpan {
            text,
            style: SpanStyle::Default,
        }])
    }
}

impl From<Vec<SnapshotSpan>> for SnapshotLine {
    fn from(spans: Vec<SnapshotSpan>) -> Self {
        Self {
            spans,
            layout: None,
        }
    }
}

/// The part of a body that needs a width, which only the client that draws it
/// has. It counts lines, so it holds wherever a plugin moves them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineLayout {
    /// This line and those below it, `lines` in all, are the source of one
    /// markdown document. The last span of each is source. What stands before
    /// it on the first line goes ahead of the first row drawn, and every other
    /// row is indented as far.
    Markdown {
        lines: usize,
        /// Columns the document takes at most.
        max_width: Option<u16>,
    },
    /// Of what the `lines` above this one draw, at most `max_lines` show. This
    /// line stands for the rest: its spans go ahead of a note that counts it.
    Fold {
        lines: usize,
        max_lines: usize,
        /// What `max_lines` becomes once somebody opens the fold, which then
        /// shows the first lines. `None` for one that opens no further, so its
        /// note offers no click.
        open_lines: Option<usize>,
        /// The last lines show, below the note, instead of the first ones.
        tail: bool,
        /// Lines the plugin had no room to keep. The note counts them too.
        dropped: usize,
    },
    /// One row of the screen. The last `tail` spans always show, and what
    /// stands before them is cut with an ellipsis if it does not fit.
    Row {
        tail: usize,
        /// The tail sits at the right edge, or else right behind the rest.
        flush: bool,
    },
}

/// A named style `reveal:<key>:<style>` asks the UI to type the span out like
/// streamed text, drawn in `<style>`. The key is the span's identity: the same
/// key with longer text types on from where it was, a new key on a live row
/// types from the start, and anything else shows at once.
const REVEAL_PREFIX: &str = "reveal:";
const REVEAL_SEP: char = ':';

pub fn reveal_style(key: u64, style: &str) -> SpanStyle {
    SpanStyle::Named(format!("{REVEAL_PREFIX}{key}{REVEAL_SEP}{style}"))
}

/// The key and the style a `reveal:` name carries.
pub fn parse_reveal(name: &str) -> Option<(u64, &str)> {
    let (key, style) = name.strip_prefix(REVEAL_PREFIX)?.split_once(REVEAL_SEP)?;
    Some((key.parse().ok()?, style))
}

/// A named style `syntax:<scopes>` is code in these TextMate scopes, outermost
/// first and parted by spaces. A host does not know the themes of its clients,
/// so each of them looks up what its own does with such code. A look can
/// follow, as in `syntax:<scopes>:<look>`: [`SYNTAX_DIM`], or the name of a
/// style like `diff_old` that lies behind the code.
const SYNTAX_PREFIX: &str = "syntax:";
const SYNTAX_SEP: char = ':';
pub const SYNTAX_DIM: &str = "dim";

pub fn syntax_style_name(scopes: &str, look: Option<&str>) -> String {
    match look {
        Some(look) => format!("{SYNTAX_PREFIX}{scopes}{SYNTAX_SEP}{look}"),
        None => format!("{SYNTAX_PREFIX}{scopes}"),
    }
}

/// The scopes and the look of a `syntax:` name. A look has no colon, so it is
/// never a `syntax:` name again.
pub fn parse_syntax(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix(SYNTAX_PREFIX)?;
    Some(match rest.rsplit_once(SYNTAX_SEP) {
        Some((scopes, look)) => (scopes, Some(look)),
        None => (rest, None),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSpan {
    pub text: String,
    pub style: SpanStyle,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum SpanStyle {
    #[default]
    Default,
    Named(String),
    Inline(InlineStyle),
}

/// A color a plugin can ask for. `Ansi` and `Default` keep terminal-owned
/// colors symbolic all the way to the renderer, so maki never has to guess
/// what a given index looks like on the user's terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpanColor {
    /// Serializes as `[r, g, b]`, matching sessions written before palette
    /// colors existed.
    Rgb((u8, u8, u8)),
    Ansi(u8),
    /// Serializes as the string `"default"`, the same spelling themes use.
    Default(DefaultColor),
}

/// Gives [`SpanColor::Default`] a distinct serialized shape under
/// `#[serde(untagged)]`, which has no room for a unit variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultColor {
    Default,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InlineStyle {
    pub fg: Option<SpanColor>,
    pub bg: Option<SpanColor>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub dim: bool,
    pub strikethrough: bool,
    pub reversed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnCompleteEvent {
    /// The reply as plugins hear it, ahead of its tool calls.
    /// `HistoryAppended` cannot stand in: history never gets the reply of a
    /// compaction or one without text, and keeps a cut one with a note.
    pub message: Message,
    pub usage: TokenUsage,
    pub model: String,
    /// The provider slug that served the turn. `model` is a bare id with no
    /// provider in it, so a provider reached only in earlier turns could not be
    /// named without this. Additive (`Serialize`-only event); empty when a
    /// fixture never set it.
    #[serde(default)]
    pub provider: Arc<str>,
    #[serde(skip)]
    pub cost: Option<f64>,
    /// What the same turn would have cost at the provider's published list
    /// price, `Some` only when the model is subsidised by a flat
    /// subscription and `cost` is therefore always `$0`. Narrower than the
    /// ledger's `list_cost`, which banks the list price on every model: this
    /// one exists to be shown beside a `$0` bill, so a metered turn has
    /// nothing to add. See [`maki_providers::Model::subsidised_list_cost`].
    #[serde(skip)]
    pub subsidised_list_cost: Option<f64>,
    /// Tokens the next request would carry. This is the one context number
    /// the host reports, so `Done` and the compaction trigger agree with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_size: Option<u32>,
    /// The model's context window, so consumers can gauge `context_size`
    /// against the ceiling without resolving the model.
    pub context_window: u32,
    /// Why the model stopped, as the provider said. `None` for a turn cut
    /// mid-stream, whose `usage` is an estimate since the provider's count
    /// never arrived, or a provider that did not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    /// The whole attempt that answered, without retries or backoff.
    pub duration_ms: u64,
    /// From the same start to the first event that is not prompt progress,
    /// `None` when nothing was streamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
}

/// What one run spent, itself and everything it spawned.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct RunTotals {
    pub usage: TokenUsage,
    pub cost: Option<f64>,
    /// Un-subsidised list price, banked for metered and subsidised models
    /// alike so the total is never a partial sum of whichever turns happened
    /// to be subsidised.
    pub list_cost: Option<f64>,
}

impl RunTotals {
    /// What `self` holds beyond `earlier`, a smaller total of the same spend.
    /// Every paid round carries tokens, so when none moved nothing was spent,
    /// whatever residue two float sums of the same rounds leave in the costs.
    pub fn since(&self, earlier: &Self) -> Self {
        let usage = TokenUsage {
            input: self.usage.input.saturating_sub(earlier.usage.input),
            output: self.usage.output.saturating_sub(earlier.usage.output),
            cache_creation: self
                .usage
                .cache_creation
                .saturating_sub(earlier.usage.cache_creation),
            cache_read: self
                .usage
                .cache_read
                .saturating_sub(earlier.usage.cache_read),
            cost: None,
        };
        if usage == TokenUsage::default() {
            return Self::default();
        }
        Self {
            usage,
            cost: cost_since(self.cost, earlier.cost),
            list_cost: cost_since(self.list_cost, earlier.list_cost),
        }
    }
}

impl AddAssign for RunTotals {
    fn add_assign(&mut self, rhs: Self) {
        self.usage += rhs.usage;
        add_cost(&mut self.cost, rhs.cost);
        add_cost(&mut self.list_cost, rhs.list_cost);
    }
}

fn cost_since(now: Option<f64>, earlier: Option<f64>) -> Option<f64> {
    now.map(|now| now - earlier.unwrap_or_default())
        .filter(|spent| *spent > 0.0)
}

/// Spend accumulator for one run, chained to the run that spawned it.
///
/// A round is added where it was paid for and walks up the chain, so every
/// ledger holds its own subtree: a subagent reports its own spend, and the
/// turn that spawned it still gets billed for the whole fan-out. Several
/// subagents run at once, hence the lock.
#[derive(Debug, Default)]
pub struct RunLedger {
    totals: Mutex<RunTotals>,
    parent: Option<Arc<RunLedger>>,
    /// The session's dollar cap. Only a root ledger has one: children pass
    /// their spend up, so the root sees every run, subagent and compaction.
    cap: Option<f64>,
    warned_unpriced: AtomicBool,
    /// The session's usage ledger, where every round is written as it is
    /// billed. `None` where a run records nothing, which is what [`Default`]
    /// gives.
    usage: Option<Arc<UsageLog>>,
}

impl RunLedger {
    /// A root ledger that stops the session once `limit_usd` is spent.
    pub fn capped(limit_usd: f64) -> Self {
        Self {
            cap: Some(limit_usd),
            ..Self::default()
        }
    }

    /// Attach the session's usage ledger, or `None` to record nothing.
    pub fn with_usage(self, log: Option<Arc<UsageLog>>) -> Self {
        Self { usage: log, ..self }
    }

    /// Whether this ledger or one above it has spent its cap. Spend is booked
    /// after the fact, so the check sits before each request.
    pub fn exhausted(&self) -> bool {
        self.cap
            .is_some_and(|cap| self.totals().cost.is_some_and(|spent| spent >= cap))
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.exhausted())
    }

    pub fn child(parent: &Arc<Self>) -> Arc<Self> {
        Self::carrying(parent, RunTotals::default())
    }

    /// A child that opens with `carried` on it: spend `parent` already holds,
    /// which this one reports again but never passes up.
    pub fn carrying(parent: &Arc<Self>, carried: RunTotals) -> Arc<Self> {
        Arc::new(Self {
            totals: Mutex::new(carried),
            parent: Some(Arc::clone(parent)),
            // A subagent bills the session it works for, so its rounds go to
            // the same ledger the run that spawned it writes to.
            usage: parent.usage.clone(),
            ..Self::default()
        })
    }

    /// Write one billed round to the session's usage ledger, for reports that
    /// price a round by the model it ran on. Separate from [`add`](Self::add),
    /// which carries no model.
    pub fn record(
        &self,
        model: &str,
        usage: TokenUsage,
        cost: Option<f64>,
        subsidised_list_cost: Option<f64>,
    ) {
        if let Some(log) = &self.usage {
            log.record(
                model,
                usage.billed_with_subsidised_list_cost(cost, subsidised_list_cost),
            );
        }
    }

    pub fn add(&self, usage: TokenUsage, cost: Option<f64>, list_cost: Option<f64>) {
        *self.locked() += RunTotals {
            usage,
            cost,
            list_cost,
        };
        if self.first_unpriced_turn_under_cap(cost) {
            warn!(
                cap_usd = self.cap,
                "unpriced turn, budget cap cannot count it"
            );
            eprintln!("warning: {UNPRICED_UNDER_CAP}");
        }
        if let Some(parent) = &self.parent {
            parent.add(usage, cost, list_cost);
        }
    }

    pub fn totals(&self) -> RunTotals {
        *self.locked()
    }

    fn first_unpriced_turn_under_cap(&self, cost: Option<f64>) -> bool {
        self.cap.is_some() && cost.is_none() && !self.warned_unpriced.swap(true, Ordering::Relaxed)
    }

    /// A poisoned lock only means another run panicked mid-update. The totals
    /// are still sound, and dropping a session's accounting over it is worse.
    fn locked(&self) -> MutexGuard<'_, RunTotals> {
        self.totals.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a session spends in this process: its runs, and apart from them the
/// sessions plugins open by its id. No run's bill holds what those spend and
/// no budget cap stops them, but the session's totals and its file count it.
#[derive(Debug, Clone, Default)]
pub struct SessionSpend {
    pub runs: Arc<RunLedger>,
    pub apart: Arc<RunLedger>,
}

impl SessionSpend {
    /// `cap` is the runs' own, while the rounds of both go to `usage`.
    pub fn recorded(cap: Option<f64>, usage: Option<Arc<UsageLog>>) -> Self {
        let runs = cap.map_or_else(RunLedger::default, RunLedger::capped);
        Self {
            runs: Arc::new(runs.with_usage(usage.clone())),
            apart: Arc::new(RunLedger::default().with_usage(usage)),
        }
    }

    pub fn totals(&self) -> RunTotals {
        let mut totals = self.runs.totals();
        totals += self.apart.totals();
        totals
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SubagentInfo {
    pub parent_tool_use_id: String,
    #[serde(rename = "parent_name")]
    pub name: String,
    #[serde(rename = "parent_prompt", skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(rename = "parent_model", skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What the subagent actually runs with, already reconciled against its
    /// model. `None` means unknown (a restore predating it), which reads as
    /// the parent's settings.
    #[serde(skip)]
    pub opts: Option<RequestOptions>,
    #[serde(skip)]
    pub answer_tx: Option<UnboundedSender<String>>,
    /// How a host reaches this subagent: its inbox, status and stop. Every
    /// subagent has one, so a chat without one has not heard from its
    /// subagent yet.
    #[serde(skip)]
    pub control: Arc<SessionControl>,
    /// The model's call this session runs under when that is not its own
    /// `task` call, like the `batch` it is a child of. Once that call moves,
    /// `/tasks` lists the session under it.
    #[serde(skip)]
    pub parent_call: Option<String>,
    /// The plugin that opened the session. `/tasks` names it as the owner
    /// once the call the session runs under moved.
    #[serde(skip)]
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

#[derive(Debug, Clone, Serialize)]
pub struct Envelope {
    #[serde(flatten)]
    pub event: AgentEvent,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<SubagentInfo>,
    pub run_id: u64,
}

impl Envelope {
    /// The host input whose run this ends, on that run's `Done` or `Error`.
    /// `origin` is what [`RunTracker::observe`] said of it.
    pub fn answered_input(&self, origin: Option<&RunOrigin>) -> Option<InputId> {
        let ends_run = matches!(
            self.event,
            AgentEvent::Done { .. } | AgentEvent::Error { .. }
        );
        if !ends_run || self.subagent.is_some() {
            return None;
        }
        origin?.input()
    }

    /// Whether this is the chat's own turn speaking: not a subagent, and not
    /// what a moved call says between turns: its parts, its end and a
    /// finished subagent's transcript.
    pub fn is_chat_turn(&self) -> bool {
        self.subagent.is_none()
            && !matches!(
                self.event,
                AgentEvent::SubagentHistory { .. }
                    | AgentEvent::MovedCallEnded { .. }
                    | AgentEvent::ToolParts { .. }
            )
    }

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
    use super::*;
    use arc_swap::ArcSwap;
    use maki_storage::id::MakiId;
    use maki_storage::usage::{UsageLog, flush, usage_scan};
    use std::pin::pin;
    use tempfile::TempDir;

    use futures::FutureExt;
    use maki_providers::ImageMediaType;
    use test_case::test_case;

    #[test_case(ToolOutput::Plain("ok".into()),                      Some("1 line")      ; "plain_short_annotates")]
    #[test_case(ToolOutput::Plain((0..20).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n").into()), Some("20 lines") ; "plain_long_annotates")]
    #[test_case(ToolOutput::Plain(String::new().into()),             None                ; "plain_empty_no_annotation")]
    #[test_case(ToolOutput::ReadCode { path: "a.rs".into(), start_line: 1, lines: vec!["x".into(); 5], total_lines: 5, instructions: None }, Some("5 lines") ; "read_code_full_file")]
    #[test_case(ToolOutput::ReadCode { path: "a.rs".into(), start_line: 10, lines: vec!["x".into(); 5], total_lines: 100, instructions: None }, Some("5 of 100 lines") ; "read_code_partial")]
    #[test_case(ToolOutput::WriteCode { path: "a.rs".into(), byte_count: 99, lines: vec![] }, Some("99 bytes") ; "write_code_bytes")]
    #[test_case(ToolOutput::GrepResult { entries: vec![GrepFileEntry { path: "a.rs".into(), groups: vec![GrepMatchGroup::single(1, "hit")] }] }, Some("1 match in 1 file") ; "grep_file_count")]
    #[test_case(ToolOutput::Diff { path: "a.rs".into(), before: String::new(), after: String::new(), summary: "ok".into() }, None ; "diff_no_annotation")]
    fn annotation_cases(output: ToolOutput, expected: Option<&str>) {
        assert_eq!(output.annotation().as_deref(), expected);
    }

    const FILTERABLE_TEXT: &str = "body";
    const PIXELS: &str = "aGVsbG8=";

    fn text_with_images(images: &[&str]) -> TextOutput {
        TextOutput {
            images: images
                .iter()
                .map(|data| ImageSource::new(ImageMediaType::Jpeg, Arc::from(*data)))
                .collect(),
            ..FILTERABLE_TEXT.into()
        }
    }

    fn text_with_state() -> TextOutput {
        text_beside(serde_json::json!({ "text": FILTERABLE_TEXT }))
    }

    fn text_beside(state: serde_json::Value) -> TextOutput {
        TextOutput {
            state: Some(state),
            ..FILTERABLE_TEXT.into()
        }
    }

    #[test_case(ToolOutput::Plain(FILTERABLE_TEXT.into()),   Some(FILTERABLE_TEXT) ; "plain_without_state_lends_text")]
    #[test_case(ToolOutput::Plain(text_with_state()),        None                  ; "plain_with_state_withholds_text")]
    #[test_case(ToolOutput::Markdown(text_with_state()),     None                  ; "markdown_with_state_withholds_text")]
    #[test_case(ToolOutput::Plain(text_beside(serde_json::json!([{ "deep": [FILTERABLE_TEXT] }]))), None ; "text_deep_in_the_state_withholds_text")]
    #[test_case(ToolOutput::Markdown(text_beside(serde_json::json!({ "calls": 2, "seen": [true, null] }))), Some(FILTERABLE_TEXT) ; "counts_in_the_state_lend_text")]
    #[test_case(ToolOutput::Plain(text_with_images(&[PIXELS])), Some(FILTERABLE_TEXT) ; "plain_with_images_lends_text")]
    #[test_case(ToolOutput::ReadDir(FILTERABLE_TEXT.into()), Some(FILTERABLE_TEXT) ; "read_dir_without_state_lends_text")]
    #[test_case(ToolOutput::Diff { path: "a.rs".into(), before: String::new(), after: String::new(), summary: FILTERABLE_TEXT.into() }, None ; "diff_withholds_text")]
    fn filterable_text_needs_text_to_be_the_sole_representation(
        mut output: ToolOutput,
        expected: Option<&str>,
    ) {
        assert_eq!(output.filterable_text_mut().map(|t| t.as_str()), expected);
    }

    #[test_case(None ; "no_stop_reason")]
    #[test_case(Some(StopReason::ToolUse) ; "tool_use")]
    fn stop_reason_without_its_own_ending_becomes_end_turn(stop: Option<StopReason>) {
        assert_eq!(DoneReason::from(stop), DoneReason::EndTurn);
    }

    #[test]
    fn clear_on_change_stops_notifications() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let buf = SharedBuf::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let f = Arc::clone(&fired);
        buf.set_on_change(move || {
            f.fetch_add(1, Ordering::SeqCst);
        });
        buf.append(SnapshotLine::default());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        buf.clear_on_change();
        buf.append(SnapshotLine::default());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_batch_output_with_entries_still_deserializes() {
        let json = r#"{"Batch":{"entries":[{"tool":"read","summary":"s","status":"Success","input":null,"output":null}],"text":"stored"}}"#;
        let out: ToolOutput =
            serde_json::from_str(json).expect("old persisted session JSON must load");
        assert_eq!(out.as_text(), "stored");
    }

    /// Search and the UI's error-dedup guard depend on this exact shape:
    /// spans join bare, lines join with one newline, no trailing newline.
    #[test]
    fn buffer_snapshot_text_joins_spans_and_lines() {
        let snap = BufferSnapshot::from_arc(Arc::new(vec![
            SnapshotLine {
                spans: vec![
                    SnapshotSpan {
                        text: "1 ".into(),
                        style: SpanStyle::Named("line_nr".into()),
                    },
                    SnapshotSpan {
                        text: "print('hi')".into(),
                        style: SpanStyle::Default,
                    },
                ],
                layout: None,
            },
            SnapshotLine::default(),
            SnapshotLine::plain("out".into()),
        ]));
        assert_eq!(snap.text(), "1 print('hi')\n\nout");
        assert_eq!(BufferSnapshot::from_arc(Arc::new(vec![])).text(), "");
    }

    #[test]
    fn as_display_text_diff_renders_unified_text() {
        let output = ToolOutput::Diff {
            path: "src/main.rs".into(),
            before: "keep\nold\n".into(),
            after: "keep\nnew\n".into(),
            summary: "Updated value".into(),
        };
        let display = output.as_display_text();
        assert!(display.starts_with("Updated value"));
        assert!(display.contains("--- src/main.rs"));
        assert!(display.contains("+++ src/main.rs"));
        assert!(display.contains("  keep"));
        assert!(display.contains("- old"));
        assert!(display.contains("+ new"));
        assert_eq!(output.as_text(), "Updated value");
    }

    #[test]
    fn as_text_grep_result_multi_file() {
        let output = ToolOutput::GrepResult {
            entries: vec![
                GrepFileEntry {
                    path: "src/a.rs".into(),
                    groups: vec![
                        GrepMatchGroup::single(3, "fn foo()"),
                        GrepMatchGroup::single(10, "fn bar()"),
                    ],
                },
                GrepFileEntry {
                    path: "src/b.rs".into(),
                    groups: vec![GrepMatchGroup::single(1, "use crate")],
                },
            ],
        };
        let text = output.as_text();
        assert!(text.contains("src/a.rs"));
        assert!(text.contains("3: fn foo()"));
        assert!(text.contains("10: fn bar()"));
        assert!(text.contains("src/b.rs"));
        assert!(text.contains("1: use crate"));
    }

    #[test]
    fn as_text_grep_result_with_context() {
        let output = ToolOutput::GrepResult {
            entries: vec![GrepFileEntry {
                path: "src/a.rs".into(),
                groups: vec![
                    GrepMatchGroup {
                        lines: vec![
                            GrepLine::context(2, "let x = 1;"),
                            GrepLine::matched(3, "fn foo()"),
                            GrepLine::context(4, "let y = 2;"),
                        ],
                    },
                    GrepMatchGroup::single(20, "fn bar()"),
                ],
            }],
        };
        let text = output.as_text();
        assert!(text.contains("2  let x = 1;"), "context before: {text}");
        assert!(text.contains("3: fn foo()"), "match line: {text}");
        assert!(text.contains("4  let y = 2;"), "context after: {text}");
        assert!(text.contains("--"), "group separator: {text}");
        assert!(text.contains("20: fn bar()"), "second group: {text}");
    }

    #[test_case(ToolOutput::WriteCode { path: "src/lib.rs".into(), byte_count: 10, lines: vec![] }, Some("src/lib.rs") ; "write_code")]
    #[test_case(ToolOutput::Diff { path: "src/lib.rs".into(), before: String::new(), after: String::new(), summary: String::new() }, Some("src/lib.rs") ; "diff")]
    #[test_case(ToolOutput::Plain("ok".into()), None ; "non_write_variant")]
    fn output_written_path(output: ToolOutput, expected: Option<&str>) {
        assert_eq!(output.written_path(), expected);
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

    #[test]
    fn text_output_images_survive_a_session_save() {
        let output = ToolOutput::Plain(text_with_images(&[PIXELS]));
        let saved = serde_json::to_string(&output).unwrap();
        let loaded: ToolOutput = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.as_text(), FILTERABLE_TEXT);
        assert_eq!(&*loaded.images()[0].data, PIXELS);
    }

    #[test_case(
        10,
        vec!["fn foo()".into(), "fn bar()".into()],
        Some(vec![InstructionBlock { path: "AGENTS.md".into(), content: "do stuff".into() }]),
        "10: fn foo()\n11: fn bar()\n\n...\n\nTruncated lines: 12-100. Use offset=12 to read further."
        ; "with_instructions"
    )]
    #[test_case(
        1,
        vec!["line1".into()],
        None,
        "1: line1\n\n...\n\nTruncated lines: 2-100. Use offset=2 to read further."
        ; "without_instructions"
    )]
    fn read_code_display_text(
        start_line: usize,
        lines: Vec<String>,
        instructions: Option<Vec<InstructionBlock>>,
        expected: &str,
    ) {
        let output = ToolOutput::ReadCode {
            path: "a.rs".into(),
            start_line,
            lines,
            total_lines: 100,
            instructions,
        };
        assert_eq!(output.as_display_text(), expected);
    }

    #[test]
    fn read_code_as_text_includes_instructions() {
        let output = ToolOutput::ReadCode {
            path: "a.rs".into(),
            start_line: 1,
            lines: vec!["fn main()".into()],
            total_lines: 1,
            instructions: Some(vec![InstructionBlock {
                path: "AGENTS.md".into(),
                content: "do stuff".into(),
            }]),
        };
        let text = output.as_text();
        assert!(text.contains("1: fn main()"));
        assert!(text.contains("Instructions from: AGENTS.md"));
        assert!(text.contains("do stuff"));
    }

    #[test]
    fn read_code_backward_compat_deserialization() {
        let json = r#"{"ReadCode":{"path":"a.rs","start_line":1,"lines":["x"]}}"#;
        let output: ToolOutput = serde_json::from_str(json).unwrap();
        match output {
            ToolOutput::ReadCode {
                total_lines,
                instructions,
                ..
            } => {
                assert_eq!(total_lines, 0);
                assert!(instructions.is_none());
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test_case(100, 10, 2, 89 ; "middle_of_file")]
    #[test_case(100, 1, 1, 99  ; "first_line_only")]
    #[test_case(5, 1, 5, 0     ; "all_lines_shown")]
    #[test_case(5, 1, 2, 3     ; "partial_from_start")]
    #[test_case(5, 3, 3, 0     ; "partial_to_end")]
    #[test_case(0, 1, 1, 0     ; "backward_compat_total_zero")]
    #[test_case(0, 1, 0, 0     ; "empty_lines_total_zero")]
    #[test_case(10, 10, 1, 0   ; "last_line")]
    fn lines_remaining(total: usize, start: usize, shown: usize, expected: usize) {
        assert_eq!(lines_remaining_after(total, start, shown), expected);
    }

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine {
            spans: vec![SnapshotSpan {
                text: text.into(),
                style: SpanStyle::Default,
            }],
            layout: None,
        }
    }

    #[test]
    fn every_watch_sees_each_change_once() {
        let buf = Arc::new(SharedBuf::new());
        let mut row = BufWatch::new(Arc::clone(&buf));
        let mut tab = BufWatch::new(Arc::clone(&buf));
        assert!(row.changed().is_none(), "an untouched buf has nothing new");

        buf.append(line("a"));
        buf.append(line("b"));

        for watch in [&mut row, &mut tab] {
            assert_eq!(watch.changed().unwrap().text(), "a\nb");
            assert!(watch.changed().is_none());
        }
    }

    #[test]
    fn only_appends_keep_the_write_id() {
        let buf = Arc::new(SharedBuf::new());
        let mut watch = BufWatch::new(Arc::clone(&buf));
        let mut last = || watch.written().unwrap().1;
        buf.append(line("a"));
        let first = last();
        buf.append(line("b"));
        assert_eq!(last(), first);
        buf.set_lines(vec![line("a"), line("b"), line("c")]);
        assert_ne!(last(), first);
    }

    #[test]
    fn every_waker_hears_a_change() {
        let buf = SharedBuf::new();
        let (ui, host) = (UiWaker::default(), UiWaker::default());
        buf.wake_on_change(&ui);
        buf.wake_on_change(&host);
        buf.append(line("a"));
        assert!(ui.take_wake());
        assert!(host.take_wake());
    }

    #[test]
    fn shared_buf_arc_snapshot_isolation() {
        let buf = SharedBuf::new();
        buf.append(line("a"));
        buf.append(line("b"));
        let snap = buf.read();
        buf.append(line("c"));
        assert_eq!(snap.len(), 2, "held Arc must not see new appends");
        assert_eq!(buf.read().len(), 3);
    }

    #[test_case(&[],         ""     ; "emptied_buf_reports_the_write")]
    #[test_case(&["a", "b"], "a\nb" ; "written_buf_shows_its_content")]
    fn fresh_watch_sees_what_was_written(written: &[&str], expected: &str) {
        let buf = Arc::new(SharedBuf::new());
        buf.set_lines(written.iter().copied().map(line).collect());
        let mut watch = BufWatch::new(buf);
        assert_eq!(watch.changed().unwrap().text(), expected);
        assert!(watch.changed().is_none());
    }

    #[test]
    fn buffer_snapshot_first_line_text() {
        assert_eq!(BufferSnapshot::default().first_line_text(), "");

        let multi = BufferSnapshot::from_arc(Arc::new(vec![SnapshotLine {
            spans: vec![
                SnapshotSpan {
                    text: "hello ".into(),
                    style: SpanStyle::Default,
                },
                SnapshotSpan {
                    text: "world".into(),
                    style: SpanStyle::Named("bold".into()),
                },
            ],
            layout: None,
        }]));
        assert_eq!(multi.first_line_text(), "hello world");
    }

    #[test_case(SpanStyle::Default ; "default")]
    #[test_case(SpanStyle::Named("comment".into()) ; "named")]
    #[test_case(SpanStyle::Inline(InlineStyle {
        fg: Some(SpanColor::Rgb((255, 0, 0))),
        bg: None,
        bold: true,
        italic: false,
        underline: true,
        dim: false,
        strikethrough: false,
        reversed: true,
    }) ; "inline")]
    fn snapshot_span_serde_roundtrip(style: SpanStyle) {
        let span = SnapshotSpan {
            text: "test".into(),
            style,
        };
        let json = serde_json::to_string(&span).unwrap();
        let parsed: SnapshotSpan = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, span);
    }

    /// `#[serde(untagged)]` exists purely so sessions written before palette
    /// colors still load, so the wire shapes are pinned rather than left to
    /// whatever the variant order happens to produce.
    #[test_case(SpanColor::Rgb((255, 0, 0)), "[255,0,0]" ; "rgb stays a triple")]
    #[test_case(SpanColor::Ansi(4), "4" ; "palette index is a bare number")]
    #[test_case(SpanColor::Default(DefaultColor::Default), "\"default\"" ; "terminal default is a string")]
    fn span_color_wire_format(color: SpanColor, expected: &str) {
        assert_eq!(serde_json::to_string(&color).unwrap(), expected);
        assert_eq!(
            serde_json::from_str::<SpanColor>(expected).unwrap(),
            color,
            "a stored session must read back as what wrote it"
        );
    }

    #[test]
    fn text_output_serde_legacy_bare_string() {
        const MSG: &str = "old sessions store Plain as a bare string";
        let json = r#"{"Plain":"hello world"}"#;
        let output: ToolOutput = serde_json::from_str(json).unwrap();
        match &output {
            ToolOutput::Plain(t) => {
                assert_eq!(t.text, "hello world", "{MSG}");
                assert!(t.instructions.is_none(), "{MSG}");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn text_output_serde_full_roundtrip() {
        const MSG: &str = "new format with instructions must roundtrip";
        let blocks = vec![InstructionBlock {
            path: "AGENTS.md".into(),
            content: "be nice".into(),
        }];
        let output = ToolOutput::Plain(TextOutput {
            text: "file contents".into(),
            instructions: Some(blocks),
            state: None,
            loaded_tools: Vec::new(),
            images: Vec::new(),
        });
        let json = serde_json::to_string(&output).unwrap();
        let parsed: ToolOutput = serde_json::from_str(&json).unwrap();
        match &parsed {
            ToolOutput::Plain(t) => {
                assert_eq!(t.text, "file contents", "{MSG}");
                let inst = t.instructions.as_ref().expect("instructions missing");
                assert_eq!(inst.len(), 1, "{MSG}");
                assert_eq!(inst[0].path, "AGENTS.md", "{MSG}");
                assert_eq!(inst[0].content, "be nice", "{MSG}");
            }
            _ => panic!("wrong variant"),
        }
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

    #[test]
    fn plain_with_instructions_as_text_includes_instructions() {
        const INCLUDES_MSG: &str = "as_text must include instructions";
        const EXCLUDES_MSG: &str = "as_display_text must exclude instructions";
        let output = ToolOutput::Plain(TextOutput {
            text: "fn main()".into(),
            instructions: Some(vec![InstructionBlock {
                path: "AGENTS.md".into(),
                content: "do stuff".into(),
            }]),
            state: None,
            loaded_tools: Vec::new(),
            images: Vec::new(),
        });
        let text = output.as_text();
        assert!(text.contains("fn main()"), "{INCLUDES_MSG}");
        assert!(
            text.contains("Instructions from: AGENTS.md"),
            "{INCLUDES_MSG}"
        );
        assert!(text.contains("do stuff"), "{INCLUDES_MSG}");

        let display = output.as_display_text();
        assert!(display.contains("fn main()"), "{EXCLUDES_MSG}");
        assert!(!display.contains("Instructions from:"), "{EXCLUDES_MSG}");
    }

    const FIRST_COST: f64 = 0.5;
    const SECOND_COST: f64 = 0.25;
    const FIRST_INPUT: u64 = 10;
    const SECOND_INPUT: u64 = 5;
    const OWN_SUBTREE_MSG: &str = "a child ledger reports only what it spent itself";
    const ROLLUP_MSG: &str = "a child's spend has to land in the parent's totals";
    const CARRIED_ONCE_MSG: &str =
        "a carried balance shows on the child and stays counted once on the parent";
    const FLOAT_RESIDUE: f64 = 1e-12;
    const LEDGER_MODEL: &str = "anthropic/claude-sonnet-4";
    const LEDGER_PROJECT: &str = "/home/dev/maki";
    const SUBSIDISED_COST: f64 = 1.5;
    const ROUNDS_PER_SESSION: usize = 2;
    const LEDGER_ROWS_MSG: &str = "every recorded round lands in the session ledger";
    const ROW_MODEL_MSG: &str = "every recorded round names the model it ran on";
    const ROW_TOKENS_MSG: &str = "recorded rounds carry the tokens the run billed";
    const ROW_SUBSIDISED_MSG: &str = "a recorded round keeps the subsidised list price";

    fn usage(input: u64) -> TokenUsage {
        TokenUsage {
            input,
            ..Default::default()
        }
    }

    #[test_case(Some(FIRST_COST), Some(SECOND_COST), Some(FIRST_COST + SECOND_COST) ; "priced_rounds_add_up")]
    #[test_case(None, None, None ; "unpriced_rounds_stay_unpriced")]
    fn ledger_folds_usage_and_cost_across_adds(
        first: Option<f64>,
        second: Option<f64>,
        expected: Option<f64>,
    ) {
        let ledger = RunLedger::default();
        ledger.add(usage(FIRST_INPUT), first, first);
        ledger.add(usage(SECOND_INPUT), second, second);

        let totals = ledger.totals();
        assert_eq!(totals.usage.input, FIRST_INPUT + SECOND_INPUT);
        assert_eq!(totals.cost, expected);
        assert_eq!(totals.list_cost, expected);
    }

    #[test]
    fn ledger_child_spend_rolls_up_into_parent() {
        let parent = Arc::new(RunLedger::default());
        parent.add(usage(FIRST_INPUT), Some(FIRST_COST), Some(FIRST_COST));
        let child = RunLedger::child(&parent);
        child.add(usage(SECOND_INPUT), Some(SECOND_COST), Some(SECOND_COST));

        let own = child.totals();
        assert_eq!(own.usage.input, SECOND_INPUT, "{OWN_SUBTREE_MSG}");
        assert_eq!(own.cost, Some(SECOND_COST), "{OWN_SUBTREE_MSG}");

        let rolled_up = parent.totals();
        assert_eq!(
            rolled_up.usage.input,
            FIRST_INPUT + SECOND_INPUT,
            "{ROLLUP_MSG}"
        );
        assert_eq!(
            rolled_up.cost,
            Some(FIRST_COST + SECOND_COST),
            "{ROLLUP_MSG}"
        );
    }

    #[test_case(false, Some(ROUNDS_PER_SESSION) ; "attached")]
    #[test_case(true, None ; "unattached")]
    #[tokio::test]
    async fn recorded_rounds_reach_the_session_ledger(unattached: bool, expected: Option<usize>) {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let ledger = if unattached {
            RunLedger::default()
        } else {
            RunLedger::default().with_usage(Some(Arc::new(UsageLog::new(
                tmp.path().to_path_buf(),
                id,
                Arc::new(ArcSwap::from_pointee(LEDGER_PROJECT.to_owned())),
            ))))
        };
        ledger.record(
            LEDGER_MODEL,
            usage(FIRST_INPUT),
            Some(FIRST_COST),
            Some(SUBSIDISED_COST),
        );
        // A subagent bills the session it works for, so its rounds land in the
        // same ledger as the run that spawned it.
        RunLedger::child(&Arc::new(ledger)).record(LEDGER_MODEL, usage(SECOND_INPUT), None, None);
        flush().await;

        let rows = usage_scan(tmp.path()).unwrap();
        let recorded = rows.get(&id);
        assert_eq!(recorded.map(Vec::len), expected, "{LEDGER_ROWS_MSG}");
        let Some(recorded) = recorded else {
            return;
        };
        assert!(
            recorded.iter().all(|row| row.model == LEDGER_MODEL),
            "{ROW_MODEL_MSG}"
        );
        assert_eq!(
            recorded.iter().map(|row| row.usage.input).sum::<u64>(),
            FIRST_INPUT + SECOND_INPUT,
            "{ROW_TOKENS_MSG}"
        );
        assert!(
            recorded
                .iter()
                .any(|row| row.usage.subsidised_list_cost == Some(SUBSIDISED_COST)),
            "{ROW_SUBSIDISED_MSG}"
        );
    }

    #[test]
    fn carried_spend_is_reported_by_the_child_but_not_passed_up() {
        let parent = Arc::new(RunLedger::default());
        parent.add(usage(FIRST_INPUT), Some(FIRST_COST), None);
        let child = RunLedger::carrying(&parent, parent.totals());
        child.add(usage(SECOND_INPUT), Some(SECOND_COST), None);

        for totals in [child.totals(), parent.totals()] {
            assert_eq!(
                totals.usage.input,
                FIRST_INPUT + SECOND_INPUT,
                "{CARRIED_ONCE_MSG}"
            );
            assert_eq!(
                totals.cost,
                Some(FIRST_COST + SECOND_COST),
                "{CARRIED_ONCE_MSG}"
            );
        }
    }

    #[test_case(SECOND_INPUT, Some(SECOND_COST) ; "spent_rounds_are_the_difference")]
    #[test_case(0, None ; "no_tokens_means_no_spend_despite_cost_residue")]
    fn totals_since_an_earlier_reading(input: u64, expected_cost: Option<f64>) {
        let earlier = RunTotals {
            usage: usage(FIRST_INPUT),
            cost: Some(FIRST_COST),
            list_cost: None,
        };
        let now = RunTotals {
            usage: usage(FIRST_INPUT + input),
            cost: Some(FIRST_COST + expected_cost.unwrap_or(FLOAT_RESIDUE)),
            list_cost: None,
        };

        let spent = now.since(&earlier);
        assert_eq!(spent.usage.input, input);
        assert_eq!(spent.cost, expected_cost);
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

    #[test]
    fn capped_ledger_sees_spend_from_every_child() {
        let root = Arc::new(RunLedger::capped(0.01));
        let run = RunLedger::child(&root);
        let subagent = RunLedger::child(&run);

        subagent.add(TokenUsage::default(), Some(0.004), None);
        assert!(!run.exhausted());
        subagent.add(TokenUsage::default(), Some(0.007), None);
        assert!(run.exhausted() && subagent.exhausted() && root.exhausted());
        assert!(!RunLedger::child(&Arc::default()).exhausted());
    }

    #[test]
    fn unpriced_turns_never_exhaust_the_cap_and_warn_once() {
        let root = Arc::new(RunLedger::capped(0.01));
        let subagent = RunLedger::child(&root);
        subagent.add(usage(FIRST_INPUT), None, None);

        assert!(!root.exhausted());
        assert!(root.warned_unpriced.load(Ordering::Relaxed));
        assert!(!root.first_unpriced_turn_under_cap(None));
    }

    #[test_case(None, None ; "uncapped")]
    #[test_case(Some(0.01), Some(FIRST_COST) ; "priced")]
    fn only_an_unpriced_turn_under_a_cap_warns(cap: Option<f64>, cost: Option<f64>) {
        let ledger = cap.map_or_else(RunLedger::default, RunLedger::capped);
        assert!(!ledger.first_unpriced_turn_under_cap(cost));
    }
}
