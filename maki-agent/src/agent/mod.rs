mod call_ids;
mod compaction;
mod display_order;
mod frame;
mod history;
pub mod hook;
mod instructions;
mod run;
mod streaming;
pub mod tool_dispatch;
mod transcript;

pub use call_ids::CallIds;
pub use compaction::{CompactReason, CompactTrigger, compact};
pub use display_order::{DisplayItem, display_order, observation_detail, observation_line};
pub use frame::{HostPrompt, RunContext, RunContextBuilder, base_tools, plan_mode_update};
pub use history::{
    Cutter, History, HistorySnapshot, SharedHeader, SharedMessages, UNAVAILABLE_RESULT,
    USER_CANCEL_MARKER, close_dangling_tool_calls, cut_size, live_header, live_history,
    live_snapshot, publish_live_history, publish_live_session, retitle_live, told_mode,
    unbind_thinking,
};
pub use hook::{
    AgentCall, AgentHook, AgentHooks, AgentSlot, CompactAnswer, CompactJob, CompactLink,
    CompactResult, Given, Served, SummaryCall, SummaryInputs, SummaryMode,
};
pub use instructions::{
    CallInstructions, Instructions, LoadedInstructions, build_system_prompt,
    default_instruction_files, find_subdirectory_instructions, is_instruction_file,
    load_instruction_text, load_instructions,
};
#[cfg(test)]
pub(crate) use run::testing;
pub use run::{
    Agent, AgentParams, AgentRunParams, FYI_NOTICES, ModelSlot, asks_to_go_on,
    resolve_compaction_model,
};
pub use transcript::{
    NEWER_FORMAT, SessionExport, Transcript, TranscriptError, check_messages, resolve_given,
};
