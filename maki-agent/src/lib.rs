//! Async agent loop with tools.

#![cfg_attr(test, allow(clippy::disallowed_methods))]
// They panic once nobody reads. Use those of `maki_storage`.
#![warn(clippy::print_stdout, clippy::print_stderr)]

pub mod agent;
mod buffer;
pub mod call_scope;
pub mod cancel;
pub mod channel;
pub mod child_guard;
pub use child_guard::ChildGuard;
pub mod file_index;
pub use file_index::{
    FILE_MATCH_CONFIG, FileIndex, FileMatch, FileQuery, FileReader, Ranked, WalkEnd,
    byte_highlights, cancel_walks, file_haystack, file_haystack_owned, file_index, file_pattern,
    invalidate_for, on_walk_end, resolved_index,
};
pub mod float;
pub mod headless;
pub mod live_session;
pub mod mcp;
pub use mcp::config::{McpConfigError, McpConfigErrors, McpServerInfo, McpServerStatus};
pub use mcp::transport::PromptRole;
pub use mcp::{
    McpCommand, McpHandle, McpPromptArg, McpPromptInfo, McpSession, McpSnapshot, McpSnapshotReader,
    ToolDeferral,
};
pub mod session;
mod session_control;
pub use session_control::{Activity, Delivery, EndReason, SessionControl};
mod session_loop;
pub use agent::{
    Agent, AgentParams, AgentRunParams, CallIds, CompactReason, CompactTrigger, Cutter,
    DisplayItem, History, HistorySnapshot, HostPrompt, Instructions, LoadedInstructions, ModelSlot,
    RunContext, RunContextBuilder, SharedMessages, Transcript, UNAVAILABLE_RESULT,
    USER_CANCEL_MARKER, asks_to_go_on, close_dangling_tool_calls, cut_size, display_order,
    find_subdirectory_instructions, is_instruction_file, observation_detail, observation_line,
    unbind_thinking,
};
pub use call_scope::{AlreadyMoved, CallGuard, CallScope, MovedTrigger, SessionStub, TaskHome};
pub use cancel::{CancelHandle, CancelMap, CancelToken, CancelTrigger};
pub use live_session::{
    AgentSeed, BackgroundNotice, Backlog, ChatSettings, CompactRequest, MailboxError,
    SessionMailbox, TaskLabel, chat_options, owe_cut_answers, receipt_tag, result_notice,
};
pub use maki_config::{AgentConfig, PermissionsConfig, SessionDefaults, ToolOutputLines};
pub use session_loop::{CutShort, TurnHost, run_turns};
pub mod command;
pub mod diff;
mod events;
pub mod permissions;
pub mod pick;
pub mod prompt;
mod spend;
pub mod template;
mod tool_output;
pub mod tools;
pub use tools::ToolFilter;
pub mod user_shell;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use buffer::{
    BufWatch, BufferSnapshot, DefaultColor, InlineStyle, LineLayout, SYNTAX_DIM, SharedBuf,
    SnapshotLine, SnapshotSpan, SpanColor, SpanStyle, UiWaker, WriteId, parse_reveal, parse_syntax,
    reveal_style, syntax_style_name,
};
pub use events::{
    ALLOWED_BY, ANNOTATION_SEP, AgentEvent, CallRecord, DoneReason, Envelope, EventSender,
    EventStreamGuard, PartStatus, RunOrigin, RunTracker, SessionEndReason, SessionEvents,
    SteerKind, SubagentInfo, ToolDoneEvent, ToolPart, ToolStartEvent, TurnCompleteEvent,
    append_annotation, event_stream, tool_results,
};
pub use maki_providers::AgentError;
use maki_providers::Message;
pub use maki_providers::{
    EMPTY_RESPONSE_MARKER, ImageMediaType, ImageSource, TaskEnd, ThinkingConfig,
};
pub use spend::{RunLedger, RunTotals, SessionSpend};
pub use tool_output::{
    GrepFileEntry, GrepLine, GrepMatchGroup, InstructionBlock, NO_FILES_FOUND, TextOutput,
    TodoItem, TodoPriority, TodoStatus, ToolInput, ToolOutput,
};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum AgentMode {
    #[default]
    Build,
    Plan(PathBuf),
}

impl AgentMode {
    pub fn plan_path(&self) -> Option<&Path> {
        match self {
            Self::Plan(p) => Some(p),
            Self::Build => None,
        }
    }
}

pub enum ExtractedCommand {
    /// Every message the user queued back to back, so one turn answers them
    /// all. A source must stop there and hand anything else over on its own,
    /// since a command like `/compact` rewrites the history the later messages
    /// land in.
    Interrupt(Vec<InterruptInput>),
    /// A typed `/compact` with the user's words, or a plugin's request just as
    /// it came out of the mailbox, so a request that was deferred once
    /// remembers it.
    Compact(CompactTrigger),
}

pub trait InterruptSource: Send + Sync {
    fn poll(&self) -> Option<ExtractedCommand>;

    /// Who cut the run, asked only after its token fired.
    fn cut_by(&self) -> Cutter {
        Cutter::User
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpPromptRef {
    pub qualified_name: String,
    pub arguments: HashMap<String, String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InputSource {
    Tui,
    Acp,
    /// `maki -p` and sdk mode.
    Headless,
    /// A plugin prompting a session of its own, `task` subagents included.
    Plugin,
}

impl InputSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Acp => "acp",
            Self::Headless => "headless",
            Self::Plugin => "plugin",
        }
    }
}

/// A message queued ahead of the one that drives a run. It stays apart from
/// the preamble so `agent.user_message` gets to judge it like any other.
#[derive(Clone)]
pub struct EarlierInput {
    pub message: String,
    pub images: Vec<ImageSource>,
    pub preamble: Vec<Message>,
    /// The id its message joins the history under. See [`InterruptInput::key`].
    pub key: Option<String>,
}

impl From<AgentInput> for EarlierInput {
    fn from(input: AgentInput) -> Self {
        Self {
            message: input.message,
            images: input.images,
            preamble: input.preamble,
            key: None,
        }
    }
}

/// A message that joins a run in flight at a turn boundary.
pub struct InterruptInput {
    pub input: AgentInput,
    /// The id its message joins the history under: the host's queue item,
    /// which clients know it by, after a reopen too. `None` gets a fresh id.
    pub key: Option<String>,
}

impl From<AgentInput> for InterruptInput {
    fn from(input: AgentInput) -> Self {
        Self { input, key: None }
    }
}

#[derive(Clone)]
pub struct AgentInput {
    pub message: String,
    pub mode: AgentMode,
    pub images: Vec<ImageSource>,
    pub preamble: Vec<Message>,
    /// The rest of a burst of queued messages, oldest first.
    pub earlier: Vec<EarlierInput>,
    pub thinking: ThinkingConfig,
    pub fast: bool,
    /// No `Default` on this struct so adding a field forces every call site to update.
    pub workflow: bool,
    pub prompt: Option<Box<McpPromptRef>>,
    pub source: InputSource,
}

impl AgentInput {
    /// What a host with no toggle UI sends. `-p`, the SDK and ACP know nothing
    /// about the toggles beyond what config says, so they all build their input
    /// here and a knob added to [`SessionDefaults`] reaches every one of them.
    /// The host has settled `defaults.thinking` for the model by then, see
    /// [`SessionDefaults::thinking_for`].
    pub fn from_defaults(
        message: String,
        mode: AgentMode,
        images: Vec<ImageSource>,
        defaults: SessionDefaults,
        source: InputSource,
    ) -> Self {
        Self {
            message,
            mode,
            images,
            preamble: Vec::new(),
            earlier: Vec::new(),
            thinking: defaults.thinking.into(),
            fast: defaults.fast,
            workflow: defaults.workflow,
            prompt: None,
            source,
        }
    }
}
