//! What a call's row shows, read off its `ToolCall`. The row owns all of it,
//! because the fold lets go of settled calls that are still on screen, so
//! painting must never read them back from there.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use maki_agent::types::{
    ALLOWED_BY, ANNOTATION_SEP, TodoItem, TodoPriority, TodoStatus, append_annotation,
};
use maki_agent::{
    BufferSnapshot, GrepFileEntry, GrepLine, GrepMatchGroup, ImageSource, InstructionBlock,
    TextOutput, ToolOutput,
};
use maki_lua::snapshot_line;
use maki_protocol::{
    GrepFile, InstructionFile, PlanEntry, PlanPriority, PlanStatus, Subagent, ToolCall,
    ToolContent, ToolOutput as WireOutput, ToolStatus as WireStatus,
};
use maki_server::clock::now_ms;
use serde_json::Value;

use crate::components::{BackgroundBadge, BackgroundOutcome, ToolStatus};

/// What a call's row shows that the call itself does not say.
#[derive(Clone, Copy, Default)]
pub struct CallFacts<'a> {
    /// The subagent the call opened, which names the row.
    pub subagent: Option<&'a Subagent>,
    /// How the row names that subagent's model, see
    /// [`Model::subagent_label`](maki_providers::model::Model::subagent_label).
    pub model: Option<&'a str>,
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
    pub(super) raw_input: Option<Arc<Value>>,
    pub(super) output: Option<Arc<ToolOutput>>,
    pub(super) badge: Option<BackgroundBadge>,
}

impl CallRow {
    pub fn new(call: &ToolCall, facts: CallFacts<'_>) -> Self {
        let name = facts.subagent.map(|subagent| &subagent.name);
        Self {
            id: call.id.0.clone(),
            tool: Arc::from(call.tool.as_str()),
            pending: call.status == WireStatus::Pending,
            status: row_status(&call.status),
            summary: name.or(call.summary.as_ref()).cloned().unwrap_or_default(),
            header: call
                .header
                .clone()
                .map(|line| BufferSnapshot::from_arc(Arc::new(vec![snapshot_line(line)]))),
            annotation: notes(call, facts.model),
            raw_input: call.raw_input.clone().map(Arc::new),
            output: call
                .output
                .as_deref()
                .map(|output| row_output(call, output, facts.stored)),
            badge: badge(call),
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
        WireStatus::Error | WireStatus::Cancelled => ToolStatus::Error,
        WireStatus::Pending | WireStatus::Running | WireStatus::Unknown(_) => {
            ToolStatus::InProgress
        }
    }
}

/// Built whole for every upsert, since each one replaces the last. The model
/// of the subagent goes first, as it is known long before the result's note.
fn notes(call: &ToolCall, model: Option<&str>) -> Option<String> {
    let mut notes = model.map(str::to_owned);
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
    output: &WireOutput,
    stored: Option<&Arc<ToolOutput>>,
) -> Arc<ToolOutput> {
    match stored {
        Some(stored) if call.moved_at.is_none() => Arc::clone(stored),
        _ => {
            let state = stored.and_then(|stored| stored.state()).cloned();
            Arc::new(agent_output(output, state))
        }
    }
}

/// The output as the agent's own type, which the rows still render. It goes
/// once they render `maki_protocol::ToolOutput`.
fn agent_output(output: &WireOutput, state: Option<Value>) -> ToolOutput {
    let text = output.text.clone();
    let beside_text = |text| TextOutput {
        text,
        instructions: blocks(&output.instructions),
        state,
        loaded_tools: Vec::new(),
        images: output
            .images
            .iter()
            .filter_map(|image| ImageSource::try_from(image.clone()).ok())
            .collect(),
    };
    match &output.content {
        None | Some(ToolContent::Unknown(_)) => ToolOutput::Plain(beside_text(text)),
        Some(ToolContent::Markdown) => ToolOutput::Markdown(beside_text(text)),
        Some(ToolContent::Diff {
            path,
            old_text,
            new_text,
            summary,
        }) => ToolOutput::Diff {
            path: shown_path(path),
            before: old_text.clone().unwrap_or_default(),
            after: new_text.clone(),
            summary: summary.clone(),
        },
        Some(ToolContent::ReadCode {
            path,
            start_line,
            lines,
            total_lines,
            instructions,
        }) => ToolOutput::ReadCode {
            path: shown_path(path),
            start_line: *start_line as usize,
            lines: lines.clone(),
            total_lines: *total_lines as usize,
            instructions: blocks(instructions),
        },
        Some(ToolContent::WriteCode {
            path,
            byte_count,
            lines,
        }) => ToolOutput::WriteCode {
            path: shown_path(path),
            byte_count: usize::try_from(*byte_count).unwrap_or(usize::MAX),
            lines: lines.clone(),
        },
        Some(ToolContent::TodoList { entries }) => {
            ToolOutput::TodoList(entries.iter().map(todo).collect())
        }
        Some(ToolContent::GrepResult { files }) => ToolOutput::GrepResult {
            entries: files.iter().map(grep_entry).collect(),
        },
        Some(ToolContent::Image { image }) => match ImageSource::try_from(image.clone()) {
            Ok(source) => ToolOutput::Image { source, text },
            Err(_) => ToolOutput::Plain(beside_text(text)),
        },
        Some(ToolContent::Instructions { files }) => ToolOutput::Instructions {
            blocks: blocks(files).unwrap_or_default(),
        },
    }
}

fn shown_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn blocks(files: &[InstructionFile]) -> Option<Vec<InstructionBlock>> {
    (!files.is_empty()).then(|| {
        files
            .iter()
            .map(|file| InstructionBlock {
                path: shown_path(&file.path),
                content: file.content.clone(),
            })
            .collect()
    })
}

fn todo(entry: &PlanEntry) -> TodoItem {
    TodoItem {
        content: entry.content.clone(),
        status: match entry.status {
            PlanStatus::Pending | PlanStatus::Unknown(_) => TodoStatus::Pending,
            PlanStatus::InProgress => TodoStatus::InProgress,
            PlanStatus::Completed => TodoStatus::Completed,
            PlanStatus::Cancelled => TodoStatus::Cancelled,
        },
        priority: match entry.priority {
            PlanPriority::High => TodoPriority::High,
            PlanPriority::Medium | PlanPriority::Unknown(_) => TodoPriority::Medium,
            PlanPriority::Low => TodoPriority::Low,
        },
    }
}

fn grep_entry(file: &GrepFile) -> GrepFileEntry {
    GrepFileEntry {
        path: shown_path(&file.path),
        groups: file
            .groups
            .iter()
            .map(|lines| GrepMatchGroup {
                lines: lines
                    .iter()
                    .map(|line| GrepLine {
                        line_nr: line.line as usize,
                        text: line.text.clone(),
                        is_match: line.is_match,
                        cut: line.cut,
                    })
                    .collect(),
            })
            .collect(),
    }
}
