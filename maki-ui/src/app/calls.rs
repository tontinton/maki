//! The rows of calls and their bodies, from the fold.

use maki_protocol::{
    CallBody, CallState, SessionId, SessionTotals, SessionView, Subagent, ThreadView,
    ToolBodyPatch, ToolCall, ToolCallId, ToolStatus,
};
use maki_providers::{ContentBlock, TokenUsage};

use super::App;
use crate::components::messages::CallRow;
use crate::components::usage_modal::billed;

/// What a moved call has as its output once it ended.
pub(super) enum EndOutput {
    /// It left no result, so this is still the receipt the model got when it
    /// moved.
    Receipt,
    Result,
}

impl EndOutput {
    /// What `ended` has left, given the call as it was known. `None` unless the call ends
    /// right here.
    pub(super) fn of(known: Option<&CallState>, ended: &ToolCall) -> Option<Self> {
        let known = known.filter(|known| known.call.backgrounded)?;
        ended.ended_at?;
        Some(if known.call.output == ended.output {
            Self::Receipt
        } else {
            Self::Result
        })
    }
}

/// The subagent that `call` of the thread `child` opened. Only a call of the
/// session opens one.
fn subagent_of<'a>(
    view: &'a SessionView,
    child: Option<&SessionId>,
    call: &ToolCallId,
) -> Option<&'a Subagent> {
    let mut subagents = view.subagents.values();
    subagents.find(|subagent| child.is_none() && subagent.origin.parent_tool_call == *call)
}

/// The row of `state`, a call of the thread `child`, or of the session's own.
pub(super) fn row_of(view: &SessionView, child: Option<&SessionId>, state: &CallState) -> CallRow {
    let subagent = subagent_of(view, child, &state.call.id);
    let thread = subagent.and_then(|it| view.children.get(&it.origin.child));
    let totals = thread.map(|thread| &thread.totals);
    let totals = totals.filter(|totals| **totals != SessionTotals::default());
    CallRow {
        movable: state.movable,
        spent: totals.map(|totals| {
            let spent = TokenUsage::from(billed(totals));
            spent.format_total_cost(totals.cost)
        }),
        ..CallRow::new(&state.call, subagent)
    }
}

pub(super) fn is_open(call: &ToolCall) -> bool {
    matches!(call.status, ToolStatus::Pending | ToolStatus::Running)
}

/// Whether all that `call` left of itself is the receipt the model got as it moved.
pub(super) fn left_its_receipt(thread: &ThreadView, call: &ToolCall) -> bool {
    let Some(output) = &call.output else {
        return true;
    };
    let output = output.as_text();
    let mut blocks = thread
        .transcript
        .iter()
        .flat_map(|told| told.message.content.iter());
    blocks.any(|block| {
        matches!(
            block,
            ContentBlock::ToolResult { tool_use_id, content, .. }
                if *tool_use_id == call.id.0 && *content == output
        )
    })
}

pub(super) fn whole(body: &CallBody) -> ToolBodyPatch {
    ToolBodyPatch::Replace {
        head: body.head,
        lines: body.lines.clone(),
    }
}

impl App {
    /// An upsert of a call of the thread `child`, whose rows chat `idx`
    /// draws.
    pub(super) fn follow_call(
        &mut self,
        idx: usize,
        child: Option<&SessionId>,
        call: &ToolCall,
        left: Option<EndOutput>,
    ) {
        if call.moved_at.is_some() {
            self.open_background_call(idx, child, call);
        }
        self.draw_call(idx, child, &call.id);
        let tab = self.tab_of_call(child, &call.id.0);
        if let Some(tab) = tab.filter(|&tab| self.chats[tab].mirrors_body) {
            self.head_call(tab, child, &call.id);
        }
        if call.ended_at.is_some() {
            self.finish_background_call(idx, child, call, left);
        } else if call.moved_at.is_some() {
            self.badge_early_ending(idx, child, call);
        } else if child.is_none() {
            self.finish_turn_subagent(&call.id);
        }
        self.sync_parts(child, &call.id.0, None);
    }

    pub(super) fn draw_call(&mut self, idx: usize, child: Option<&SessionId>, call: &ToolCallId) {
        if let Some(state) = self.call_in(child, &call.0) {
            let row = row_of(&self.view, child, state);
            self.chats[idx].tool_call(row);
        }
    }

    pub(super) fn head_call(&mut self, idx: usize, child: Option<&SessionId>, call: &ToolCallId) {
        if let Some(state) = self.call_in(child, &call.0) {
            let row = row_of(&self.view, child, state);
            self.chats[idx].head_call(row);
        }
    }

    /// A moved call's row and its task tab show the same body. The tab of a
    /// subagent shows the transcript that the card on the row sums up.
    pub(super) fn moved_body(
        &mut self,
        child: Option<&SessionId>,
        call: &ToolCallId,
        body: &ToolBodyPatch,
    ) {
        if subagent_of(&self.view, child, call).is_some() {
            return;
        }
        if let Some(tab) = self.tab_of_call(child, &call.0).filter(|&tab| {
            let chat = &self.chats[tab];
            chat.opens_with_tool(&call.0) && chat.mirrors_body
        }) {
            self.draw_body(tab, child, call, body);
        }
    }

    /// A patch changes the body the host sent before it, so a row that shows
    /// another one gets what the patches fold to.
    pub(super) fn draw_body(
        &mut self,
        idx: usize,
        child: Option<&SessionId>,
        call: &ToolCallId,
        patch: &ToolBodyPatch,
    ) {
        let folded = self.chats[idx]
            .needs_whole_body(&call.0)
            .then(|| self.call_in(child, &call.0)?.body.as_ref().map(whole))
            .flatten();
        self.chats[idx].tool_body(&call.0, folded.as_ref().unwrap_or(patch));
    }
}
