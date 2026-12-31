//! What a call's row shows, read off its `ToolCall`. The row owns all of it,
//! because the fold lets go of settled calls that are still on screen, so
//! painting must never read them back from there.

use std::sync::Arc;
use std::time::{Duration, Instant};

use maki_agent::types::{ALLOWED_BY, ANNOTATION_SEP, append_annotation};
use maki_agent::{BufferSnapshot, ToolInput, ToolOutput};
use maki_protocol::{ShellRun, Subagent, ToolCall, ToolStatus as WireStatus};
use maki_server::clock::now_ms;
use serde_json::Value;

use crate::app::shell::{SHELL_TOOL, shell_code};
use crate::app::tasks::first_line;
use crate::components::{BackgroundBadge, BackgroundOutcome, ToolStatus};

/// What a call's row shows that the call itself does not say.
#[derive(Clone, Copy, Default)]
pub struct CallFacts<'a> {
    /// The subagent the call opened, which names the row.
    pub subagent: Option<&'a Subagent>,
    /// What the tab keeps of the call's output: its result, or the receipt of
    /// one that moved. It has the plugin state, which never crosses the wire.
    pub stored: Option<&'a Arc<ToolOutput>>,
}

pub struct CallRow {
    pub(super) id: String,
    pub(super) tool: Arc<str>,
    /// The model named the call and it has yet to start.
    pub(super) pending: bool,
    pub(super) status: ToolStatus,
    pub(super) summary: String,
    pub(super) header: Option<BufferSnapshot>,
    pub(super) annotation: Option<String>,
    /// What the row shows as code.
    pub(super) input: Option<Arc<ToolInput>>,
    pub(super) raw_input: Option<Arc<Value>>,
    pub(super) output: Option<Arc<ToolOutput>>,
    pub(super) badge: Option<BackgroundBadge>,
}

impl CallRow {
    pub fn new(call: &ToolCall, facts: CallFacts<'_>) -> Self {
        let name = facts.subagent.map(|subagent| &subagent.name);
        let model = facts.subagent.and_then(|subagent| subagent.model.clone());
        Self {
            id: call.id.0.clone(),
            tool: Arc::from(call.tool.as_str()),
            pending: call.status == WireStatus::Pending,
            status: row_status(&call.status),
            summary: name.or(call.summary.as_ref()).cloned().unwrap_or_default(),
            header: call
                .header
                .clone()
                .map(|line| BufferSnapshot::from_arc(Arc::new(vec![line]))),
            annotation: notes(call, model),
            input: None,
            raw_input: call.raw_input.clone(),
            output: call
                .output
                .as_ref()
                .map(|output| row_output(call, output, facts.stored)),
            badge: badge(call),
        }
    }

    /// The row of a command line of the user, a running one with what it printed so far.
    pub fn of_shell(shell: &ShellRun) -> Self {
        let end = shell.ended.as_ref();
        let message = end.and_then(|end| end.message.as_deref());
        // The body of a row can be folded, so the end goes there only if nothing else does.
        let (text, note) = match shell.output.as_str() {
            "" => (message.unwrap_or_default(), None),
            printed => (printed, message),
        };
        let output = ToolOutput::Plain(text.into());
        let count = end.and_then(|_| output.annotation());
        Self {
            id: shell.id.0.clone(),
            tool: Arc::from(SHELL_TOOL),
            pending: false,
            status: end.map_or(ToolStatus::InProgress, |end| row_status(&end.status)),
            summary: shell.command.clone(),
            header: None,
            annotation: note.map(str::to_owned).or(count),
            input: Some(Arc::new(shell_code(shell.command.clone()))),
            raw_input: None,
            output: Some(Arc::new(output)),
            badge: None,
        }
    }

    /// The same call in the task tab it moved to. The badge belongs to the row
    /// it left.
    pub fn without_badge(self) -> Self {
        Self {
            badge: None,
            ..self
        }
    }

    /// What a tab of the call goes by.
    pub fn title(&self) -> &str {
        first_line(&self.summary).unwrap_or(&self.tool)
    }

    pub fn is_running(&self) -> bool {
        !self.pending && self.status == ToolStatus::InProgress
    }

    pub fn is_settled(&self) -> bool {
        self.status != ToolStatus::InProgress
    }
}

fn row_status(status: &WireStatus) -> ToolStatus {
    match status {
        WireStatus::Done => ToolStatus::Success,
        WireStatus::Error | WireStatus::Cancelled | WireStatus::Lost => ToolStatus::Error,
        WireStatus::Pending | WireStatus::Running => ToolStatus::InProgress,
    }
}

/// Built whole for every upsert, since each one replaces the last. The model
/// of the subagent goes first, as it is known long before the result's note.
fn notes(call: &ToolCall, model: Option<String>) -> Option<String> {
    let mut notes = model;
    if let Some(annotation) = &call.annotation {
        append_annotation(&mut notes, annotation);
    }
    let allowed_by = call.allowed_by.iter();
    for plugin in allowed_by.flat_map(|plugins| plugins.split(ANNOTATION_SEP)) {
        append_annotation(&mut notes, &format!("{ALLOWED_BY} {plugin}"));
    }
    notes
}

/// The badge counts from the call's start, `duration_ms` before it moved.
fn badge(call: &ToolCall) -> Option<BackgroundBadge> {
    let started_at = call
        .moved_at?
        .saturating_sub(call.duration_ms.unwrap_or_default());
    let since_start = Duration::from_millis(now_ms().saturating_sub(started_at));
    let now = Instant::now();
    Some(BackgroundBadge {
        id: call.id.0.clone(),
        started_at: Some(now.checked_sub(since_start).unwrap_or(now)),
        outcome: call
            .ended_at
            .map(|_| BackgroundOutcome::of_ended_call(&call.status)),
    })
}

/// Shares what is stored for a call that never moved. For one that did, that
/// can be the receipt while `output` is the result.
fn row_output(
    call: &ToolCall,
    output: &Arc<ToolOutput>,
    stored: Option<&Arc<ToolOutput>>,
) -> Arc<ToolOutput> {
    let Some(stored) = stored else {
        return Arc::clone(output);
    };
    if call.moved_at.is_none() {
        return Arc::clone(stored);
    }
    let mut output = Arc::clone(output);
    if let Some(state) = stored.state()
        && let ToolOutput::Plain(text) | ToolOutput::Markdown(text) | ToolOutput::ReadDir(text) =
            Arc::make_mut(&mut output)
    {
        text.state = Some(state.clone());
    }
    output
}
