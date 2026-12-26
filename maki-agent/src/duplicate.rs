//! The copy a host folds while the TUI records the same events for what no
//! `SessionEvent` carries, like plugin state and transcripts (WP15).
//! `AgentEvent` is no `Clone` on purpose, so the copy is spelled out here,
//! where a new variant has to be classified.

use crate::types::{AgentEvent, Envelope, TurnCompleteEvent};

impl Envelope {
    pub fn duplicate(&self) -> Self {
        Self {
            event: event(&self.event),
            subagent: self.subagent.clone(),
            run_id: self.run_id,
        }
    }
}

fn event(event: &AgentEvent) -> AgentEvent {
    match event {
        AgentEvent::RunStarted { origin } => AgentEvent::RunStarted {
            origin: origin.clone(),
        },
        AgentEvent::ReplyStarted { id } => AgentEvent::ReplyStarted { id: id.clone() },
        AgentEvent::TextDelta { text } => AgentEvent::TextDelta { text: text.clone() },
        AgentEvent::ThinkingDelta { text } => AgentEvent::ThinkingDelta { text: text.clone() },
        AgentEvent::ProgressUpdate { text } => AgentEvent::ProgressUpdate { text: text.clone() },
        AgentEvent::ToolPending { id, name } => AgentEvent::ToolPending {
            id: id.clone(),
            name: name.clone(),
        },
        AgentEvent::ToolStart(start) => AgentEvent::ToolStart(start.clone()),
        AgentEvent::ToolOutput { id, content } => AgentEvent::ToolOutput {
            id: id.clone(),
            content: content.clone(),
        },
        AgentEvent::ToolDone(done) => AgentEvent::ToolDone(done.clone()),
        AgentEvent::MovedCallEnded { id, end, done } => AgentEvent::MovedCallEnded {
            id: id.clone(),
            end: *end,
            done: done.clone(),
        },
        AgentEvent::ToolMovable { id, movable } => AgentEvent::ToolMovable {
            id: id.clone(),
            movable: *movable,
        },
        AgentEvent::ToolParts { id, parts } => AgentEvent::ToolParts {
            id: id.clone(),
            parts: parts.clone(),
        },
        AgentEvent::TurnComplete(turn) => AgentEvent::TurnComplete(Box::new(turn_complete(turn))),
        AgentEvent::ToolResultsSubmitted { message } => AgentEvent::ToolResultsSubmitted {
            message: message.clone(),
        },
        AgentEvent::HistoryAppended { message } => AgentEvent::HistoryAppended {
            message: message.clone(),
        },
        AgentEvent::HistoryReplaced { messages } => AgentEvent::HistoryReplaced {
            messages: messages.clone(),
        },
        AgentEvent::HistoryCut {
            keep_through,
            context_size,
        } => AgentEvent::HistoryCut {
            keep_through: keep_through.clone(),
            context_size: *context_size,
        },
        AgentEvent::RewindMissed => AgentEvent::RewindMissed,
        AgentEvent::QueueItemConsumed { text, images } => AgentEvent::QueueItemConsumed {
            text: text.clone(),
            images: images.clone(),
        },
        AgentEvent::QueueDrained => AgentEvent::QueueDrained,
        AgentEvent::Done {
            usage,
            cost,
            list_cost,
            context_size,
            context_window,
            num_turns,
            reason,
        } => AgentEvent::Done {
            usage: *usage,
            cost: *cost,
            list_cost: *list_cost,
            context_size: *context_size,
            context_window: *context_window,
            num_turns: *num_turns,
            reason: *reason,
        },
        AgentEvent::AutoCompacting {
            context_size,
            context_window,
        } => AgentEvent::AutoCompacting {
            context_size: *context_size,
            context_window: *context_window,
        },
        AgentEvent::CompactionStarted => AgentEvent::CompactionStarted,
        AgentEvent::CompactionDone {
            context_size_before,
            context_size_after,
            context_window,
            summary,
            duration_ms,
            plugin,
        } => AgentEvent::CompactionDone {
            context_size_before: *context_size_before,
            context_size_after: *context_size_after,
            context_window: *context_window,
            summary: summary.clone(),
            duration_ms: *duration_ms,
            plugin: plugin.clone(),
        },
        AgentEvent::Retry {
            attempt,
            message,
            delay_ms,
        } => AgentEvent::Retry {
            attempt: *attempt,
            message: message.clone(),
            delay_ms: *delay_ms,
        },
        AgentEvent::Error {
            message,
            auth,
            totals,
        } => AgentEvent::Error {
            message: message.clone(),
            auth: *auth,
            totals: *totals,
        },
        AgentEvent::PermissionRequest {
            id,
            tool,
            scopes,
            reason,
        } => AgentEvent::PermissionRequest {
            id: id.clone(),
            tool: tool.clone(),
            scopes: scopes.clone(),
            reason: reason.clone(),
        },
        AgentEvent::AllowedByPlugin { id, plugin } => AgentEvent::AllowedByPlugin {
            id: id.clone(),
            plugin: plugin.clone(),
        },
        AgentEvent::AuthRequired => AgentEvent::AuthRequired,
        AgentEvent::Nudge => AgentEvent::Nudge,
        AgentEvent::Notice { text } => AgentEvent::Notice { text: text.clone() },
        AgentEvent::ObservationLine {
            text,
            detail,
            markdown,
            end,
        } => AgentEvent::ObservationLine {
            text: text.clone(),
            detail: detail.clone(),
            markdown: *markdown,
            end: *end,
        },
        AgentEvent::Steered { kind, text, item } => AgentEvent::Steered {
            kind: *kind,
            text: text.clone(),
            item: item.clone(),
        },
        AgentEvent::SubagentOpened => AgentEvent::SubagentOpened,
        AgentEvent::SubagentHistory {
            tool_use_id,
            messages,
        } => AgentEvent::SubagentHistory {
            tool_use_id: tool_use_id.clone(),
            messages: messages.clone(),
        },
        AgentEvent::ToolSnapshot {
            id,
            snapshot,
            theme_gen,
        } => AgentEvent::ToolSnapshot {
            id: id.clone(),
            snapshot: snapshot.clone(),
            theme_gen: *theme_gen,
        },
        AgentEvent::ToolHeaderSnapshot {
            id,
            snapshot,
            theme_gen,
        } => AgentEvent::ToolHeaderSnapshot {
            id: id.clone(),
            snapshot: snapshot.clone(),
            theme_gen: *theme_gen,
        },
        AgentEvent::LiveToolBuf { id, body } => AgentEvent::LiveToolBuf {
            id: id.clone(),
            body: body.clone(),
        },
        AgentEvent::PromptProgress {
            processed,
            total,
            cache,
        } => AgentEvent::PromptProgress {
            processed: *processed,
            total: *total,
            cache: *cache,
        },
        AgentEvent::StreamClosed => AgentEvent::StreamClosed,
    }
}

fn turn_complete(turn: &TurnCompleteEvent) -> TurnCompleteEvent {
    let TurnCompleteEvent {
        message,
        usage,
        model,
        provider,
        cost,
        subsidised_list_cost,
        context_size,
        context_window,
        stop_reason,
        duration_ms,
        ttft_ms,
    } = turn;
    TurnCompleteEvent {
        message: message.clone(),
        usage: *usage,
        model: model.clone(),
        provider: provider.clone(),
        cost: *cost,
        subsidised_list_cost: *subsidised_list_cost,
        context_size: *context_size,
        context_window: *context_window,
        stop_reason: *stop_reason,
        duration_ms: *duration_ms,
        ttft_ms: *ttft_ms,
    }
}
