//! What the host says of the session, folded into [`App::view`] and drawn.
//! Rows own what they show, since the fold lets go of settled calls that are
//! still on screen. It is read for the call, the part or the subagent an event
//! is about, and never while painting. Only a resync draws the chats from it.

use std::collections::HashSet;
use std::mem;
use std::slice;
use std::sync::Arc;
use std::time::{Duration, Instant};

use maki_agent::ToolOutput;
use maki_protocol::{
    CallBody, CallState, CommandKey, CommittedMessage, CompactionStage, EndReason, Origin,
    PromptInput, QueueItemId, Sequenced, SessionEvent, SessionId, SessionTotals, SessionView,
    Subagent, SubagentEnd, SubagentStatus, SubscriptionId, ThreadView, ToolBodyPatch, ToolCall,
    ToolCallId, ToolStatus,
};
use maki_providers::{ContentBlock, IMAGE_PLACEHOLDER, Role, TokenUsage, add_cost};

use super::session::cut_calls;
use super::shell::{show_again, with_shells};
use super::tasks::{TaskOutcome, TaskParent, tool_owner};
use super::{App, ExitOnDone, MAIN_CHAT, MISSING_TOOL_COMPLETION, PendingRewind};
use crate::agent::{QueuedMessage, Resync, Told};
use crate::chat::{
    Chat, ChatEventResult, DONE_TEXT, ERROR_TEXT, cap_error_text, history_to_display,
};
use crate::components::messages::{CallFacts, CallRow};
use crate::components::{
    BackgroundOutcome, DisplayMessage, DisplayRole, ExitRequest, RetryInfo, Status,
};

/// What a moved call has as its output once it ended.
pub(super) enum EndOutput {
    /// It left no result, so this is still the receipt the model got when it
    /// moved.
    Receipt,
    /// With what no event carries of it, see [`Recorder::late_result`].
    ///
    /// [`Recorder::late_result`]: maki_server::persist::Recorder::late_result
    Result(Option<Arc<ToolOutput>>),
}

impl EndOutput {
    /// What `ended` has left, given the call as it was known, with what the host has
    /// `stored` of it. `None` unless the call ends right here.
    fn of(
        known: Option<&CallState>,
        ended: &ToolCall,
        stored: impl FnOnce() -> Option<Arc<ToolOutput>>,
    ) -> Option<Self> {
        let known = known.filter(|known| known.call.backgrounded)?;
        ended.ended_at?;
        Some(if known.call.output == ended.output {
            Self::Receipt
        } else {
            Self::Result(stored())
        })
    }
}

pub(super) fn counters(spent: &SessionTotals) -> TokenUsage {
    TokenUsage {
        input: spent.usage.input,
        output: spent.usage.output,
        cache_creation: spent.usage.cache_creation,
        cache_read: spent.usage.cache_read,
        cost: None,
    }
}

/// What a turn would have cost at the list price, when it was billed at
/// another one.
pub(super) fn subsidised(turn: &SessionTotals) -> Option<f64> {
    turn.list_cost.filter(|_| turn.list_cost != turn.cost)
}

/// What the main chat spent of the session's `total`, given what each subagent did. Another
/// host counts what they spent last only with the session's next turn.
fn own_cost(total: Option<f64>, theirs: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let theirs: f64 = theirs.flatten().sum();
    total.map(|total| (total - theirs).max(0.0))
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

fn is_open(call: &ToolCall) -> bool {
    matches!(call.status, ToolStatus::Pending | ToolStatus::Running)
}

/// Whether all that `call` left of itself is the receipt the model got as it moved.
fn left_its_receipt(thread: &ThreadView, call: &ToolCall) -> bool {
    let Some(output) = &call.output else {
        return true;
    };
    let output = output.as_text();
    let mut blocks = thread
        .transcript
        .iter()
        .flat_map(|told| &told.message.content);
    blocks.any(|block| {
        matches!(
            block,
            ContentBlock::ToolResult { tool_use_id, content, .. }
                if *tool_use_id == call.id.0 && *content == output
        )
    })
}

fn whole(body: &CallBody) -> ToolBodyPatch {
    ToolBodyPatch::Replace {
        head: body.head,
        lines: body.lines.clone(),
    }
}

/// The fold drops all of `transcript` but the first `keep`, and the rewind on its
/// way is why, or takes them too.
fn note_cut(asked: &mut Option<PendingRewind>, transcript: &[CommittedMessage], keep: usize) {
    if let Some(asked) = asked {
        let messages = transcript.iter().map(|committed| &*committed.message);
        asked.cut.extend(cut_calls(messages, keep));
    }
}

/// Whether drawing `event` reads what the host stored with it.
fn reads_saved(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::ToolCall { .. }
            | SessionEvent::Subagent { .. }
            | SessionEvent::HistoryReset { .. }
            | SessionEvent::Title { .. }
            | SessionEvent::Usage { .. }
    )
}

/// Whether the run got past the failure it was about to retry.
fn ends_retry(event: &SessionEvent) -> bool {
    match event {
        SessionEvent::ToolCall { call } => call.moved_at.is_none() && is_open(call),
        SessionEvent::RunStarted { .. }
        | SessionEvent::RunEnded { .. }
        | SessionEvent::SessionEnded { .. }
        | SessionEvent::MessageChunk { .. }
        | SessionEvent::MessageCommitted(_)
        | SessionEvent::Usage { .. }
        | SessionEvent::Compaction { .. }
        | SessionEvent::Observation { .. }
        | SessionEvent::Steered { .. }
        | SessionEvent::Notice { .. }
        | SessionEvent::PromptProgress { .. } => true,
        _ => false,
    }
}

impl App {
    /// One event of the session. `heard` hears those of the session's own run
    /// that the tab follows.
    ///
    /// What a run the tab stopped following still says, after Esc or a rewind,
    /// is `cut`. It folds, but draws only what outlives the run: its spend, and
    /// the calls and subagents it moved to the background.
    pub(crate) fn follow(
        &mut self,
        Told { event: told, run }: Told,
        mut heard: impl FnMut(&SessionEvent),
    ) {
        let is_root = told.origin.is_none();
        if is_root && matches!(told.event, SessionEvent::RunStarted { .. }) {
            self.enter_run(run);
        }
        let cut = self.root_cut;
        if is_root && !cut {
            heard(&told.event);
        }
        let left = self.about_to_replace(&told);
        self.view.apply(&told);
        self.note_told(&told);
        if let SessionEvent::Ask { id, .. } = &told.event {
            self.show_logins(|ask, _| ask == id);
        }
        if reads_saved(&told.event) {
            self.refresh();
        }
        let Sequenced {
            origin, event, by, ..
        } = told;
        match origin {
            None => {
                match &event {
                    SessionEvent::RunStarted { cause, .. } => {
                        if !cut {
                            self.hold_back_prompts(cause.items());
                        }
                        self.queue.stop_awaiting(cause.items());
                        if !cut {
                            self.run_began();
                            if run.is_none() {
                                self.yield_plan_to_run();
                            }
                        }
                    }
                    SessionEvent::Steered {
                        item: Some(item), ..
                    } => self.queue.stop_awaiting(slice::from_ref(item)),
                    SessionEvent::ItemDropped { .. } => self.settle_status(),
                    // Plan mode names the file too.
                    SessionEvent::PlanFile { .. } | SessionEvent::Config { .. } => {
                        self.follow_plan_file();
                    }
                    SessionEvent::PlanOffer { .. } => self.follow_plan_offer(),
                    SessionEvent::RunEnded { run, .. } => {
                        let mut newest_first = self.view.root.runs.iter().rev();
                        if let Some(record) = newest_first.find(|record| record.run == *run) {
                            self.queue.settled(record.cause.items());
                        }
                    }
                    SessionEvent::SessionEnded { reason, .. } => {
                        self.is_deleted = *reason == EndReason::Deleted;
                        self.remake_host_windows();
                    }
                    _ => {}
                }
                self.follow_root(event, by.as_ref(), left, cut);
            }
            Some(origin) => self.follow_child(&origin, event, left),
        }
    }

    /// Whether the tab was told of every run end that plugins heard of, which is ahead
    /// of the stream. A handler that submits a prompt meets a tab that still reads as
    /// streaming until then. A catch-up from the fold tells every run again, so none is
    /// ever missed.
    pub(crate) fn knows_what_plugins_heard(&self) -> bool {
        let open = usize::from(self.open_run().is_some());
        self.view.root.runs.len() - open >= self.plugins.runs_ended()
    }

    /// Reads what an event does not say itself before the fold replaces it: the
    /// prompt behind a queued item, and what the call that ends here left.
    fn about_to_replace(&mut self, told: &Sequenced) -> Option<EndOutput> {
        match &told.event {
            // The bubble of what another client sent.
            SessionEvent::RunStarted { cause, .. } if told.origin.is_none() => {
                self.hand_over(cause.items());
            }
            SessionEvent::ItemDropped { item, .. } => {
                self.queue.settled(slice::from_ref(item));
            }
            SessionEvent::Steered {
                item: Some(item),
                text,
                ..
            } => {
                let mut queue = self.view.queue.iter();
                if let Some(queued) = queue.find(|queued| queued.id == *item) {
                    self.queue.handed(queued);
                }
                let input = PromptInput {
                    text: text.clone(),
                    images: Vec::new(),
                };
                self.queue.taken(item, Some(&input));
            }
            SessionEvent::ToolCall { call } => {
                let origin = told.origin.as_ref();
                let opened_by = origin.map(|origin| origin.parent_tool_call.0.as_str());
                let thread = self.view.thread(origin);
                let known = thread.and_then(|thread| thread.calls.get(&call.id));
                let stored = || self.saved.late_result(opened_by, &call.id.0);
                return EndOutput::of(known, call, stored);
            }
            // Only a cut sends no messages.
            SessionEvent::HistoryReset {
                keep_through,
                messages,
            } if messages.is_empty() && told.origin.is_none() => {
                let transcript = &self.view.root.transcript;
                let keep = keep_through.as_ref().map_or(0, |last| {
                    let mut ids = transcript.iter().map(|told| &told.id);
                    ids.position(|id| id == last)
                        .map_or(transcript.len(), |at| at + 1)
                });
                note_cut(&mut self.pending_rewind, transcript, keep);
            }
            _ => {}
        }
        None
    }

    /// The open run has `running`, whose bubbles the queue still knows.
    fn hand_over(&mut self, running: &[QueueItemId]) {
        for queued in &self.view.queue {
            if running.contains(&queued.id) {
                self.queue.handed(queued);
            }
        }
    }

    /// As the document has it. The totals the host tells lack what subagents spent since
    /// the last turn of the session itself. Those of another host are all there is.
    pub(super) fn show_spend(&mut self) {
        if self.elsewhere.is_some() {
            let total = &self.view.root.totals;
            self.state.token_usage = counters(total);
            self.state.cost = total.cost;
            self.state.subsidised_list_cost = subsidised(total);
            return;
        }
        let rows = self.state.session.usage_by_spec().values();
        self.state.token_usage = TokenUsage::default();
        self.state.cost = None;
        self.state.subsidised_list_cost = None;
        for row in rows {
            self.state.token_usage += (*row).into();
            add_cost(&mut self.state.cost, row.cost);
            add_cost(
                &mut self.state.subsidised_list_cost,
                row.subsidised_list_cost,
            );
        }
    }

    fn follow_root(
        &mut self,
        event: SessionEvent,
        by: Option<&SubscriptionId>,
        left: Option<EndOutput>,
        cut: bool,
    ) {
        if !cut && ends_retry(&event) {
            self.retry_info = None;
        }
        match event {
            SessionEvent::Usage {
                turn, context_size, ..
            } => {
                self.show_spend();
                self.bill_chat(MAIN_CHAT, &turn);
                // One that spent nothing is the host's word on what a rewind left, and the
                // tab left its run for that rewind.
                let is_left = context_size.is_some() && turn == SessionTotals::default();
                if !cut || is_left {
                    self.measure_turn(MAIN_CHAT, &turn, context_size);
                }
            }
            SessionEvent::Subagent { origin, ended, .. } => {
                let is_left = cut || self.outlives_its_call(&origin.child);
                if let Some(idx) = self.follow_subagent(&origin.child, is_left) {
                    self.end_subagent(idx, ended.as_ref());
                }
            }
            SessionEvent::ToolBody { call, body } => {
                self.draw_body(MAIN_CHAT, None, &call, &body);
                self.moved_body(None, &call, &body);
            }
            SessionEvent::PartBody { call, part, body } => {
                self.sync_parts(None, &call.0, Some((&part, &body)));
            }
            SessionEvent::ToolCall { call } => {
                let is_on_screen = || {
                    self.chats[MAIN_CHAT].has_tool(&call.id.0)
                        || self.tab_of_call(None, &call.id.0).is_some()
                };
                if !cut || (call.moved_at.is_some() && is_on_screen()) {
                    self.follow_call(MAIN_CHAT, None, &call, left);
                }
            }
            SessionEvent::Mcp { .. } => self.mcp_picker.show(&self.view),
            SessionEvent::Commands { .. } => self.offer_commands(),
            SessionEvent::PermissionRules(rules) => self.permissions_picker.show(&rules),
            SessionEvent::Ui(event) => self.follow_ui(&event),
            SessionEvent::TaskForgotten { call, part } => {
                self.drop_forgotten(&call, part.as_deref());
            }
            SessionEvent::Shell { id, update } => self.follow_shell(&id, &update),
            _ if cut => {}
            SessionEvent::Retry {
                attempt,
                delay_ms,
                ref message,
            } => {
                self.retry_info = Some(RetryInfo {
                    attempt,
                    message: message.clone(),
                    deadline: Instant::now() + Duration::from_millis(delay_ms),
                });
                self.chats[MAIN_CHAT].draw(&event);
            }
            SessionEvent::Steered {
                item: Some(item), ..
            } => self.run_takes(slice::from_ref(&item)),
            // The answer to a client's command. The tab flashes its own.
            SessionEvent::Notice { .. } if by.is_some() => {}
            event => {
                if let SessionEvent::RunStarted { cause, .. } = &event {
                    self.queue.expect_commits(cause.items());
                    self.run_takes(cause.items());
                }
                if let SessionEvent::MessageCommitted(committed) = &event
                    && let Some(text) = committed.message.user_text()
                    && let item = QueueItemId(committed.id.0.clone())
                    && let Some(QueuedMessage { text, images }) =
                        self.queue.draw_committed(&item, text)
                {
                    self.main_chat().show_user_message(text, images);
                }
                self.measure_compaction(MAIN_CHAT, &event);
                let is_over = matches!(event, SessionEvent::SessionEnded { .. });
                let result = self.chats[MAIN_CHAT].draw(&event);
                self.end_main_turn(result, is_over);
            }
        }
    }

    /// Never `cut`: a subagent goes with its turn, which took its chat off
    /// [`App::chat_index`], or is off the turn and has a run of its own.
    fn follow_child(&mut self, origin: &Origin, event: SessionEvent, left: Option<EndOutput>) {
        if let SessionEvent::Usage { turn, .. } = &event {
            self.show_child_spend(turn);
        }
        let Some(idx) = self.chat_of_subagent(origin) else {
            return;
        };
        if let SessionEvent::ToolBody { call, body } = &event {
            self.draw_body(idx, Some(&origin.child), call, body);
            self.moved_body(Some(&origin.child), call, body);
            return;
        }
        if !self.follows_chat(idx) {
            // Its rows are drawn once they are seen, and their headers come like this.
            if let SessionEvent::ToolCall { call } = &event {
                self.head_call(idx, Some(&origin.child), call);
            }
            return;
        }
        match &event {
            SessionEvent::Usage {
                turn, context_size, ..
            } => {
                self.bill_chat(idx, turn);
                self.measure_turn(idx, turn, *context_size);
                let so_far = counters(turn).format_total_cost(self.chats[idx].cost);
                self.chats[MAIN_CHAT].set_tool_turn_usage(&origin.parent_tool_call.0, so_far);
            }
            SessionEvent::PartBody { call, part, body } => {
                self.sync_parts(Some(&origin.child), &call.0, Some((part, body)));
            }
            SessionEvent::ToolCall { call } => {
                self.follow_call(idx, Some(&origin.child), call, left);
            }
            event => {
                self.measure_compaction(idx, event);
                let result = self.chats[idx].draw(event);
                if self.chats[idx].plugin.is_some() {
                    self.end_plugin_prompt(idx, result);
                }
            }
        }
    }

    /// Only a call of the session opens a subagent, and its tab is the
    /// subagent's chat.
    pub(super) fn chat_of_subagent(&self, origin: &Origin) -> Option<usize> {
        self.tab_of_call(None, &origin.parent_tool_call.0)
    }

    /// Whether the chat still hears its subagent: the turn runs it, or it is
    /// a task off the turn. What a turn's sweep ended says no more.
    pub(super) fn follows_chat(&self, idx: usize) -> bool {
        let chat = &self.chats[idx];
        chat.plugin.is_some()
            || chat
                .task_id()
                .is_some_and(|id| self.chat_index.get(&**id) == Some(&idx))
    }

    fn bill_chat(&mut self, idx: usize, turn: &SessionTotals) {
        let chat = &mut self.chats[idx];
        add_cost(&mut chat.cost, turn.cost);
        add_cost(&mut chat.list_cost, subsidised(turn));
    }

    /// A cut tells what it left with a turn that spent nothing, which no row
    /// quotes.
    fn measure_turn(&mut self, idx: usize, turn: &SessionTotals, context_size: Option<u32>) {
        let is_turn = *turn != SessionTotals::default();
        if let Some(size) = context_size.filter(|_| !is_turn) {
            return self.set_context_size(idx, size);
        }
        let usage = counters(turn);
        let size = context_size
            .unwrap_or_else(|| u32::try_from(usage.context_tokens()).unwrap_or(u32::MAX));
        self.set_context_size(idx, size);
        self.chats[idx].set_pending_turn_usage(usage.format(turn.cost));
    }

    /// Compaction is the one thing that lowers the context size with no turn
    /// behind it. The number is stored in the session meta and seeds the
    /// next run's gauge, so left stale a session compacted just before exit
    /// gets compacted again on resume.
    fn measure_compaction(&mut self, idx: usize, event: &SessionEvent) {
        if let SessionEvent::Compaction {
            stage: CompactionStage::Done {
                context_size_after, ..
            },
        } = event
        {
            self.set_context_size(idx, *context_size_after);
        }
    }

    /// Chat 0 is the session itself, and its size is the one stored in the
    /// session meta.
    pub(super) fn set_context_size(&mut self, idx: usize, size: u32) {
        self.chats[idx].context_size = size;
        if idx == MAIN_CHAT {
            self.state.context_size = size;
            self.take_told_window();
        }
    }

    /// An upsert of a call of the thread `child`, whose rows chat `idx`
    /// draws.
    fn follow_call(
        &mut self,
        idx: usize,
        child: Option<&SessionId>,
        call: &ToolCall,
        left: Option<EndOutput>,
    ) {
        if call.moved_at.is_some() {
            self.open_background_call(idx, child, call);
        }
        self.draw_call(idx, child, call);
        let tab = self.tab_of_call(child, &call.id.0);
        if let Some(tab) = tab.filter(|&tab| self.chats[tab].mirrors_body) {
            self.head_call(tab, child, call);
        }
        if call.ended_at.is_some() {
            self.finish_background_call(idx, child, call, left);
        } else if call.moved_at.is_some() {
            self.badge_early_ending(idx, child, call);
        } else if child.is_none() {
            self.finish_turn_subagent(call);
        }
        self.sync_parts(child, &call.id.0, None);
    }

    pub(super) fn draw_call(&mut self, idx: usize, child: Option<&SessionId>, call: &ToolCall) {
        let id = &call.id;
        let subagent = subagent_of(&self.view, child, id);
        let facts = CallFacts {
            subagent,
            stored: self.state.session.tool_outputs().get(&id.0),
        };
        self.chats[idx].tool_call(call, facts);
    }

    fn head_call(&mut self, idx: usize, child: Option<&SessionId>, call: &ToolCall) {
        let facts = CallFacts {
            subagent: subagent_of(&self.view, child, &call.id),
            stored: None,
        };
        self.chats[idx].head_call(call, facts);
    }

    /// A moved call's row and its task tab show the same body. The tab of a
    /// subagent shows the transcript that the card on the row sums up.
    fn moved_body(&mut self, child: Option<&SessionId>, call: &ToolCallId, body: &ToolBodyPatch) {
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
    fn draw_body(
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

    /// The result of a call that stayed on the turn is the verdict on the
    /// subagent it ran.
    fn finish_turn_subagent(&mut self, call: &ToolCall) {
        let Some(&idx) = self.chat_index.get(&call.id.0) else {
            return;
        };
        let (outcome, text) = match call.status {
            ToolStatus::Done => (TaskOutcome::Done, DONE_TEXT),
            ToolStatus::Error | ToolStatus::Cancelled | ToolStatus::Lost => {
                (TaskOutcome::Error, ERROR_TEXT)
            }
            _ => return,
        };
        self.chats[idx].mark_finished(outcome, text);
    }

    /// What the session says of a subagent: that it opened, or more of what it
    /// runs with. Returns its chat, `None` for one the tab does not follow.
    /// `is_left` is for one of a run that was cut or is over, which gets no
    /// chat, unless it is off the turn anyway.
    fn follow_subagent(&mut self, child: &SessionId, is_left: bool) -> Option<usize> {
        let subagent = self.view.subagents.get(child).cloned()?;
        let id = subagent.origin.parent_tool_call.0.as_str();
        if self.deleted_tasks.contains(id) {
            return None;
        }
        let known = self.chat_of_subagent(&subagent.origin);
        let idx = known.or_else(|| self.open_subagent(&subagent, is_left))?;
        if let Some(plugin) = self.moved_with(&subagent) {
            self.adopt_subagent(idx, &plugin);
        }
        if !self.follows_chat(idx) {
            return None;
        }
        self.show_inbox(idx, id);
        let chat = &mut self.chats[idx];
        if chat.mirrors_body {
            chat.taken_by_subagent(id);
        }
        chat.takes_input(&subagent);
        if chat.parent.is_none() {
            chat.parent = subagent
                .parent_call
                .as_ref()
                .map(|call| TaskParent::Started(Arc::from(call.0.as_str())));
        }
        if !chat.is_finished() {
            if chat.model_id.is_none() {
                chat.model_id.clone_from(&subagent.model);
            }
            if let Some(prompt) = &subagent.prompt
                && !chat.has_user_message()
            {
                chat.push_user_message(prompt);
            }
        }
        if chat.plugin.is_none()
            && let Some(state) = self.view.root.calls.get(&subagent.origin.parent_tool_call)
        {
            // Its name and model go on the row of the call that opened it.
            let call = state.call.clone();
            self.draw_call(MAIN_CHAT, None, &call);
        }
        Some(idx)
    }

    /// The chat of a subagent whose call has no tab yet.
    fn open_subagent(&mut self, subagent: &Subagent, is_left: bool) -> Option<usize> {
        let id = subagent.origin.parent_tool_call.0.as_str();
        let is_plugin_session = self.view.is_plugin_session(&subagent.origin.child);
        if is_left && !is_plugin_session && self.moved_with(subagent).is_none() {
            return None;
        }
        // Of an earlier process, whose plugin had it off every turn.
        let is_its_plugins = subagent.ended.is_some() && self.calls_of(subagent).next().is_none();
        let plugin = subagent.plugin.as_deref();
        let plugin = plugin.filter(|_| is_plugin_session || is_its_plugins);
        let mut chat = self.new_chat(Some(id), subagent.name.clone());
        let idx = self.chats.len();
        if let Some(plugin) = plugin {
            chat.plugin = Some(Arc::from(plugin));
            // Its first run says so when it starts.
            chat.idle = true;
        } else {
            self.chat_index.insert(id.to_owned(), idx);
        }
        self.chats.push(chat);
        Some(idx)
    }

    /// The calls of the session a subagent runs under.
    fn calls_of(&self, subagent: &Subagent) -> impl Iterator<Item = &ToolCall> {
        let under = [
            self.view.root.calls.get(&subagent.origin.parent_tool_call),
            subagent
                .parent_call
                .as_ref()
                .and_then(|call| self.view.root.calls.get(call)),
        ];
        under.into_iter().flatten().map(|state| &state.call)
    }

    /// Whether a call the subagent `child` runs under is over. What a run the
    /// tab left started can still speak once the next one began.
    fn outlives_its_call(&self, child: &SessionId) -> bool {
        let subagent = self.view.subagents.get(child);
        subagent.is_some_and(|it| self.calls_of(it).any(|call| !is_open(call)))
    }

    /// The plugin a subagent answers to since the call it runs under moved.
    fn moved_with(&self, subagent: &Subagent) -> Option<Arc<str>> {
        let moved = self
            .calls_of(subagent)
            .find(|call| call.moved_at.is_some())?;
        Some(match &subagent.plugin {
            Some(plugin) => Arc::from(plugin.as_str()),
            None => tool_owner(&Arc::from(moved.tool.as_str())),
        })
    }

    /// The subagents of a call that moved go on with it, one that is quiet
    /// just as well, or the turn's end would take it down.
    pub(super) fn adopt_subagents_of(&mut self, call: &ToolCallId) {
        let started: Vec<Subagent> = self
            .view
            .subagents
            .values()
            .filter(|subagent| {
                subagent.origin.parent_tool_call == *call
                    || subagent.parent_call.as_ref() == Some(call)
            })
            .cloned()
            .collect();
        for subagent in started {
            if let Some(idx) = self.chat_of_subagent(&subagent.origin)
                && let Some(plugin) = self.moved_with(&subagent)
            {
                self.adopt_subagent(idx, &plugin);
                self.end_subagent(idx, subagent.ended.as_ref());
            }
        }
    }

    /// Its session closed, which carries no verdict unless its plugin reported
    /// an error: the result of the call it ran under can still refine it. If Esc
    /// already ended the task, its `Cancelled` stays. A close mid-prompt leaves
    /// tools without a result, and nothing after this would settle them.
    pub(super) fn end_subagent(&mut self, idx: usize, ended: Option<&SubagentEnd>) {
        if ended.is_some() {
            self.finish_subagent(idx, ended);
        }
    }

    fn finish_subagent(&mut self, idx: usize, ended: Option<&SubagentEnd>) {
        let chat = &mut self.chats[idx];
        let is_off_the_turn = chat.plugin.is_some();
        if is_off_the_turn {
            chat.cancel_in_progress();
        }
        if chat.is_finished() {
            return;
        }
        let failed = ended.filter(|ended| ended.status != SubagentStatus::Done);
        // Its control says why too, but can be gone before the chat got hold of it.
        let why = chat.task_id().filter(|_| failed.is_some());
        let why = why.and_then(|call| self.saved.failure(call));
        let told = failed.filter(|failed| failed.status == SubagentStatus::Error);
        match why.or_else(|| told?.summary.clone()) {
            Some(error) => chat.mark_finished(TaskOutcome::Error, &error),
            None => chat.mark_finished(TaskOutcome::Unknown, DONE_TEXT),
        }
        let badge = match chat.finish_outcome() {
            Some(TaskOutcome::Error) => BackgroundOutcome::Error,
            _ => BackgroundOutcome::Done,
        };
        if is_off_the_turn {
            self.set_badge_outcome(idx, badge);
        }
    }

    /// The host told its fold in place of events the tab never got, so the
    /// chats are drawn from that. A tab that just attached has drawn it all
    /// from what another host told as it opened, and only takes the fold and what
    /// plugins have open.
    pub(crate) fn resync(
        &mut self,
        Resync {
            view,
            run,
            attached,
            missed_end,
            rewind_taken,
        }: Resync,
    ) {
        let before = mem::replace(&mut self.view, *view);
        for (call, part) in self.view.forgotten.clone() {
            self.drop_forgotten(&call, part.as_deref());
        }
        self.mcp_picker.show(&self.view);
        self.offer_commands();
        if attached {
            self.follow_plan_file();
            self.follow_plan_offer();
            return self.remake_host_windows();
        }
        self.note_resync();
        self.refresh();
        if let Some(asked) = &self.pending_rewind {
            // The word of its cut may be in the gap, and what it took is in the fold
            // from before.
            let transcript = &before.root.transcript;
            let mut ids = transcript.iter().map(|told| &told.id);
            if let Some(keep) = ids.position(|id| *id == asked.cursor.message) {
                note_cut(&mut self.pending_rewind, transcript, keep);
            }
        }
        let running = self.open_run().map(|record| record.cause.items().to_vec());
        let is_open = running.is_some();
        let running = running.unwrap_or_default();
        self.hand_over(&running);
        let root = &self.view.root;
        let is_told = |item: &QueueItemId| root.transcript.iter().any(|told| told.id.0 == item.0);
        // A host that restarted has the prompts of before, but none of their runs.
        let ran = |item: &QueueItemId| root.runs.iter().any(|it| it.cause.items().contains(item));
        self.queue
            .resync(&running, |item| is_told(item) || ran(item));
        self.queue.expect_commits(&running);
        for item in &running {
            // Drawn below, with all the rest.
            if is_told(item) {
                self.queue.is_told(item);
            } else if self.queue.is_unheard(item) {
                break;
            } else {
                let _ = self.queue.draw(item);
            }
        }
        self.show_spend();
        let context = self.view.context.as_ref();
        let size = context.and_then(|context| context.size);
        if let Some(asked) = &mut self.pending_rewind {
            asked.resynced = true;
        }
        self.settle_rewind(rewind_taken.as_ref());
        if let Some(size) = size {
            self.set_context_size(MAIN_CHAT, size);
        }
        self.take_told_window();
        let last = |view: &SessionView| view.root.runs.last().map(|record| record.run.clone());
        // One the tab was in already stays cut, or not.
        if (is_open || missed_end) && last(&before) != last(&self.view) {
            self.enter_run(run);
        }
        if is_open && !self.root_cut {
            self.run_began();
            // Their rows go anyway, below.
            let _ = self.queue.hold_back(&running);
        }

        self.redraw();
        self.resync_subagents(&before);
        self.resync_moved_calls(None, &before);
        // The total counts the subagents too, whose chats show their own.
        let children = self.view.children.values();
        let theirs = children.map(|child| child.totals.cost);
        self.chats[MAIN_CHAT].cost = own_cost(self.state.cost, theirs.chain(self.untold_costs()));
        let calls: Vec<ToolCall> = self
            .view
            .root
            .calls
            .values()
            .filter(|state| state.call.moved_at.is_none())
            .map(|state| state.call.clone())
            .collect();
        for call in &calls {
            self.finish_turn_subagent(call);
        }
        self.show_logins(|_, _| true);
        if self.permissions_picker.is_open() {
            // A host that restarted tells no rules until somebody asks.
            self.open_permissions();
        }
        self.state.plan.forget_revision();
        self.follow_plan_file();
        self.follow_plan_offer();
        self.remake_host_windows();
    }

    /// What the subagents spent that no host tells of. One whose process went before it had a
    /// chat has nothing to open, and only the file knows its cost.
    fn untold_costs(&self) -> impl Iterator<Item = Option<f64>> {
        let is_told = |id: &str| {
            let mut told = self.view.subagents.values();
            told.any(|subagent| subagent.origin.parent_tool_call.0 == id)
        };
        let kept = self.state.session.subagents().iter();
        kept.filter(move |kept| !is_told(&kept.tool_use_id))
            .map(|kept| kept.cost)
    }

    /// The host took the rewind `taken`. If that is the one the tab waits on and
    /// a rebuilt catch-up swallowed the word of its cut, the fold has no more
    /// what the tab goes back to.
    pub(crate) fn settle_rewind(&mut self, taken: Option<&CommandKey>) {
        let asked = self.pending_rewind.as_ref();
        let Some(asked) = asked.filter(|it| it.resynced && it.key.as_ref() == taken) else {
            return;
        };
        let transcript = &self.view.root.transcript;
        if !transcript
            .iter()
            .any(|told| told.id == asked.cursor.message)
        {
            let context = self.view.context.as_ref();
            let context_size = context.and_then(|context| context.size);
            // The host cuts between runs, so one that is open came after. The tab is in it
            // already, unless Esc cut it.
            let is_open = self.open_run().is_some();
            let was_cut = self.root_cut;
            let actions = self.rewound(context_size.unwrap_or_default());
            self.pending_actions.extend(actions);
            if is_open {
                self.root_cut = was_cut;
                if !was_cut {
                    self.run_began();
                }
            }
            self.redraw();
        }
    }

    /// The main chat from the fold: a client cut the session, or the tab missed what
    /// changed.
    pub(crate) fn redraw(&mut self) {
        self.draw_thread(MAIN_CHAT, None);
        self.show_untold_prompts();
        self.show_sent_lines();
        self.chats[MAIN_CHAT].request_restores();
    }

    /// The prompts on screen that the transcript does not hold yet, below it.
    pub(super) fn show_untold_prompts(&mut self) {
        let transcript = &self.view.root.transcript;
        let is_told = |item: &QueueItemId| transcript.iter().any(|told| told.id.0 == item.0);
        let running = self
            .open_run()
            .map_or(&[][..], |record| record.cause.items());
        let mut untold: Vec<(&QueueItemId, QueuedMessage)> = self
            .queue
            .drawn()
            .filter(|(item, _)| !is_told(item))
            .map(|(item, bubble)| (item, bubble.clone()))
            .collect();
        // In the order the run has them, which need not be the one sent.
        untold.sort_by_key(|(item, _)| {
            let at = running.iter().position(|running| running == *item);
            at.unwrap_or(running.len())
        });
        let untold: Vec<QueuedMessage> = untold.into_iter().map(|(_, bubble)| bubble).collect();
        for QueuedMessage { text, images } in untold {
            self.main_chat().show_user_message(text, images);
        }
    }

    fn resync_subagents(&mut self, before: &SessionView) {
        // One the fold has no more went with its host. The next host tells of it under
        // another id, or nothing will say how it ended.
        for (child, Subagent { origin, .. }) in &before.subagents {
            if !self.view.subagents.contains_key(child)
                && let Some(idx) = self.chat_of_subagent(origin)
            {
                let call = &origin.parent_tool_call;
                let ended = self.view.tasks_of(call).find_map(|it| it.ended.clone());
                self.finish_subagent(idx, ended.as_ref());
            }
        }
        let mut children: Vec<(u64, SessionId)> = self
            .view
            .subagents
            .iter()
            .map(|(child, subagent)| (subagent.started_at, child.clone()))
            .collect();
        children.sort_unstable();
        for (_, child) in children {
            // One the tab knew without a chat was of a run it had left.
            let is_left = before.subagents.contains_key(&child);
            let Some(idx) = self.follow_subagent(&child, is_left) else {
                continue;
            };
            if self.chats[idx].is_finished() {
                continue;
            }
            self.settle_missed(idx, &child, before);
            self.draw_thread(idx, Some(&child));
            // What the plugins hold of the old rows is unfolded as the user left it. Asked
            // for once the chat is seen, as when a session loads.
            self.chats[idx].defer_restores();
            self.resync_moved_calls(Some(&child), before);
            let cost = self.view.children.get(&child).and_then(|it| it.totals.cost);
            self.chats[idx].cost = cost;
            let ended = self.view.subagents.get(&child);
            let ended = ended.and_then(|subagent| subagent.ended.clone());
            self.end_subagent(idx, ended.as_ref());
        }
    }

    /// The subagent `child` read messages of this tab in the gap, and its transcript has
    /// them. One that was compacted since tells of none, and then all count as read.
    fn settle_missed(&mut self, idx: usize, child: &SessionId, before: &SessionView) {
        let Some(thread) = self.view.children.get(child) else {
            return;
        };
        let chat = &mut self.chats[idx];
        let known = before.children.get(child);
        let missed = match known.and_then(|known| known.transcript.last()) {
            None => &thread.transcript[..],
            Some(last) => {
                let mut ids = thread.transcript.iter().map(|told| &told.id);
                let Some(at) = ids.position(|id| *id == last.id) else {
                    chat.unread.clear();
                    return;
                };
                &thread.transcript[at + 1..]
            }
        };
        let read = missed.iter().map(|told| &told.message);
        for message in read.filter(|message| message.role == Role::User) {
            match message.user_text() {
                // It was sent without a word.
                Some(IMAGE_PLACEHOLDER) => chat.settle_unread(""),
                Some(text) => chat.settle_unread(text),
                None => {}
            }
        }
    }

    /// The tabs of the calls `child` moved, or the session itself.
    fn resync_moved_calls(&mut self, child: Option<&SessionId>, before: &SessionView) {
        let known = child.map_or(Some(&before.root), |child| before.children.get(child));
        let thread = child.map_or(Some(&self.view.root), |child| self.view.children.get(child));
        let moved: Vec<CallState> = thread
            .into_iter()
            .flat_map(|thread| thread.calls.values())
            .filter(|state| state.call.moved_at.is_some())
            .cloned()
            .collect();
        let idx = child.map_or(Some(MAIN_CHAT), |child| {
            let subagent = self.view.subagents.get(child)?;
            self.chat_of_subagent(&subagent.origin)
        });
        let Some(idx) = idx else {
            return;
        };
        // One that ended and that a cut then took out of the transcript is in the
        // fold no more, and nothing will say how it ended.
        let is_running =
            |state: &&CallState| state.call.moved_at.is_some() && state.call.ended_at.is_none();
        let before = known.into_iter().flat_map(|thread| thread.calls.values());
        for state in before.filter(is_running) {
            let id = &state.call.id.0;
            if self.call_in(child, id).is_none()
                && let Some(tab) = self.tab_of_call(child, id)
                && !self.chats[tab].is_finished()
            {
                self.chats[tab].mark_finished(TaskOutcome::Unknown, DONE_TEXT);
                self.set_badge_outcome(tab, BackgroundOutcome::Done);
            }
        }
        let opened_by = child.and_then(|child| self.view.subagents.get(child));
        let opened_by = opened_by.map(|subagent| subagent.origin.parent_tool_call.0.clone());
        let is_receipt = |call: &ToolCall| {
            let thread = child.map_or(Some(&self.view.root), |child| self.view.children.get(child));
            thread.is_some_and(|thread| left_its_receipt(thread, call))
        };
        let receipts: HashSet<ToolCallId> = moved
            .iter()
            .filter(|state| is_receipt(&state.call))
            .map(|state| state.call.id.clone())
            .collect();
        for state in moved {
            let id = &state.call.id;
            let stored = || self.saved.late_result(opened_by.as_deref(), &id.0);
            let known = known.and_then(|thread| thread.calls.get(id));
            // One that moved and ended unheard left its result.
            let is_news = known.is_none_or(|known| known.call.moved_at.is_none());
            let left = if is_news && state.call.ended_at.is_some() {
                Some(match receipts.contains(id) {
                    true => EndOutput::Receipt,
                    false => EndOutput::Result(stored()),
                })
            } else {
                EndOutput::of(known, &state.call, stored)
            };
            self.follow_call(idx, child, &state.call, left);
            match &state.body {
                Some(body) => self.moved_body(child, id, &whole(body)),
                None => {
                    if let Some(tab) = self.tab_of_call(child, &id.0) {
                        self.chats[tab].defer_restores();
                    }
                }
            }
            for (part, body) in &state.part_bodies {
                self.sync_parts(child, &id.0, Some((part, &whole(body))));
            }
        }
    }

    /// The rows of a thread from its fold: the transcript, then what its calls
    /// show beyond it, then what no message holds yet.
    fn draw_thread(&mut self, idx: usize, child: Option<&SessionId>) {
        let view = &self.view;
        let thread = match child {
            None => &view.root,
            Some(child) => match view.children.get(child) {
                Some(thread) => thread,
                None => return,
            },
        };
        let shells = match child {
            None => &view.shells[..],
            Some(_) => &[],
        };
        let stored = self.state.session.tool_outputs();
        let facts = |call: &ToolCall| CallFacts {
            subagent: subagent_of(view, child, &call.id),
            stored: stored.get(&call.id.0),
        };
        let call_row = |id: &str| {
            let state = thread.calls.get(&ToolCallId(id.to_owned()))?;
            Some(CallRow::new(&state.call, facts(&state.call)))
        };
        let mut rows = history_to_display(
            &with_shells(&thread.transcript, shells),
            call_row,
            &self.ui_config.tool_output_lines,
            self.ui_config.clock_format,
        );
        let chat = &mut self.chats[idx];
        if let Some(subagent) = child.and_then(|child| view.subagents.get(child)) {
            if let (true, Some(prompt)) = (rows.is_empty(), &subagent.prompt) {
                rows.push(DisplayMessage::new(DisplayRole::User, prompt.clone()));
            }
            // The tab of a moved call opens with its row.
            let call = &subagent.origin.parent_tool_call.0;
            let head = Some(&*chat).filter(|chat| chat.opens_with_tool(call));
            rows.splice(..0, head.and_then(|chat| chat.tool_message(call)));
        }
        let named: HashSet<String> = rows
            .iter()
            .filter_map(|row| match &row.role {
                DisplayRole::Tool(tool) => Some(tool.id.clone()),
                _ => None,
            })
            .collect();
        let badges = chat.background_badges();
        chat.redraw(rows);
        for badge in badges {
            let id = ToolCallId(badge.id.clone());
            if !thread.calls.contains_key(&id) {
                chat.set_tool_background(&id.0, badge);
            }
        }
        let draw = |chat: &mut Chat, state: &CallState| {
            let id = &state.call.id;
            // The row of one that is over has the rest already.
            if is_open(&state.call) {
                chat.tool_call(&state.call, facts(&state.call));
            }
            if let Some(body) = &state.body {
                chat.tool_body(&id.0, &whole(body));
            }
            if state.movable {
                chat.draw(&SessionEvent::ToolMovable {
                    call: id.clone(),
                    movable: true,
                });
            }
        };
        let calls = thread.calls.values();
        let (named, unnamed): (Vec<_>, Vec<_>) =
            calls.partition(|state| named.contains(&state.call.id.0));
        for state in named {
            draw(chat, state);
        }
        let is_cut = child.is_none() && self.root_cut;
        for streaming in thread.streaming.iter().filter(|_| !is_cut) {
            for chunk in &streaming.chunks {
                chat.draw(&SessionEvent::MessageChunk {
                    message: streaming.id.clone(),
                    kind: chunk.kind.clone(),
                    delta: chunk.text.clone(),
                });
            }
        }
        for state in unnamed.into_iter().filter(|_| !is_cut) {
            draw(chat, state);
        }
        if is_cut {
            chat.cancel_in_progress();
        }
        for shell in shells {
            show_again(chat, shell);
        }
    }

    /// Either way the prompt has returned, and the session waits for the next
    /// one. A run its Lua task's end cut short mid-tool has no
    /// `handle_cancel` to settle the tool, so it is settled here.
    fn end_plugin_prompt(&mut self, chat_idx: usize, result: ChatEventResult) {
        let chat = &mut self.chats[chat_idx];
        match result {
            ChatEventResult::Done => chat.cancel_in_progress(),
            ChatEventResult::Error(message) => {
                chat.cancel_in_progress();
                // Esc in the tab already wrote the task's ending, and the
                // error its cut short run sends after that would say it twice.
                if !chat.is_finished() {
                    chat.push(DisplayMessage::new(
                        DisplayRole::Error,
                        cap_error_text(&message),
                    ));
                }
            }
            ChatEventResult::Continue => {}
        }
    }

    /// `is_over` when the session ended with the turn. Only then nothing queued
    /// runs any more, or it goes on after a turn that failed.
    pub(super) fn end_main_turn(&mut self, result: ChatEventResult, is_over: bool) {
        match result {
            ChatEventResult::Done => {
                self.status_bar.clear_flash();
                self.terminalize_turn(MISSING_TOOL_COMPLETION);
                self.status = Status::Idle;
                if let Some(ExitOnDone { background_wait }) = self.exit_on_done
                    && !self.exits_all_the_same()
                {
                    self.exit_request = ExitRequest::Success;
                    self.background_deadline = self
                        .background_deadline
                        .or_else(|| background_wait.map(|wait| Instant::now() + wait));
                }
            }
            ChatEventResult::Error(message) => {
                let message = self.name_login_host(message);
                self.status = Status::error(message.clone());
                self.status_bar.clear_flash();
                self.main_chat().push(DisplayMessage::new(
                    DisplayRole::Error,
                    cap_error_text(&message),
                ));
                self.terminalize_turn(&message);
                if is_over {
                    self.recoverable_queue = self.queue.recover();
                }
                if self.exits_on_done() && (is_over || !self.exits_all_the_same()) {
                    self.exit_request = ExitRequest::Error;
                }
            }
            ChatEventResult::Continue => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use maki_agent::types::ANNOTATION_SEP;
    use maki_agent::{
        AgentEvent, BufferSnapshot, DoneReason, Envelope, PartStatus, SharedBuf, SnapshotLine,
        SubagentInfo, TaskEnd, TextOutput, ToolDoneEvent, ToolOutput, ToolPart, TurnCompleteEvent,
    };
    use maki_protocol::{AskId, CommittedMessage, MessageId, Seq};
    use maki_providers::{ImageMediaType, ImageSource, Message};
    use maki_server::testing::{LiveBody, body_edit, body_runner};
    use proptest::collection::vec;
    use proptest::prop_assert_eq;
    use serde_json::json;
    use test_case::test_case;

    use super::super::agent_events::{TabProjection, project, projection};
    use super::super::tasks::TaskStatus;
    use super::super::tests::{
        MOVE_RECEIPT, MOVED_ID, RESEARCH_NAME, SLOW_TOOL, agent_msg, app_with_moved_call,
        app_with_plugin_task, app_with_subagent_call, build_rewind_app, cancel_app, done,
        end_moved_call, end_turn, host_asks, moved_call_ended, moved_done, moved_subagent_event,
        rewind_confirmed, rewind_to_second_turn, streaming_app, subagent_info, test_app,
        tool_start,
    };
    use super::*;
    use crate::app::Msg;
    use crate::app::queue::{QueuedMessage, SubmitOutcome};
    use crate::components::ToolStatus as RowStatus;
    use crate::components::tool_display::format_timestamp;
    use jiff::Timestamp;

    const PROMPT: &str = "run the build";
    const NEXT_PROMPT: &str = "never mind, run the tests";
    const STALE_TEXT: &str = "Started the bu";
    const OVERLOADED: &str = "overloaded";
    const REPLY: &str = "The tests pass.";
    const FINAL_OUTPUT: &str = "test result: ok";
    const BODY: &str = "running 3 tests";
    const MODEL: &str = "claude-haiku";
    const CALL: &str = "call_0";
    const NESTED_ID: &str = "toolu_nested";
    const TASK: &str = "toolu_task";
    const ASK: &str = "ask-1";
    const RECEIPT_STATE: &str = "still running";
    const FINAL_STATE: &str = "usage and notes";
    const RESULT_NOTE: &str = "3 lines";
    const PART: &str = "1";
    const IMAGE_DATA: &str = "dGVzdA==";
    const TURN_COST: f64 = 0.25;
    const LIST_COST: f64 = 0.75;
    const STORED_COST: f64 = 1.5;
    const TURN: TokenUsage = TokenUsage {
        input: 100,
        output: 20,
        cache_creation: 0,
        cache_read: 0,
        cost: None,
    };
    const STORED: TokenUsage = TokenUsage {
        input: 4_000,
        output: 500,
        cache_creation: 0,
        cache_read: 0,
        cost: None,
    };
    /// Each case builds an app.
    const CASES: u32 = 64;
    const MAX_EDITS: usize = 40;
    const CALLED_AT_MS: u64 = 1_700_003_600_000;
    const CUT_RUN_SHOWN: &str = "a run the tab stopped following still draws";

    fn from_run(app: &mut App, run_id: u64, event: AgentEvent) {
        app.update(Msg::Agent(Box::new(Envelope {
            event,
            subagent: None,
            run_id,
        })));
    }

    fn from_subagent(app: &mut App, id: &str, event: AgentEvent) {
        app.update(Msg::Agent(Box::new(Envelope {
            event,
            subagent: Some(subagent_info(id, RESEARCH_NAME)),
            run_id: app.run_id,
        })));
    }

    fn text(text: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: text.into() }
    }

    fn turn() -> AgentEvent {
        AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message: Message::default(),
            usage: TURN,
            model: MODEL.into(),
            provider: Arc::from(""),
            cost: Some(TURN_COST),
            subsidised_list_cost: None,
            context_size: None,
            context_window: 0,
            stop_reason: None,
            duration_ms: 0,
            ttft_ms: None,
        }))
    }

    fn submit(app: &mut App, text: &str) -> u64 {
        let message = QueuedMessage {
            text: text.into(),
            images: Vec::new(),
        };
        assert!(matches!(
            app.submit_prompt(message),
            SubmitOutcome::Started(_)
        ));
        app.run_id
    }

    fn rows(chat: &Chat) -> Vec<String> {
        (0..chat.message_count())
            .filter_map(|index| chat.message_at(index))
            .map(|row| row.text.clone())
            .collect()
    }

    /// Esc cuts the run before its agent got to it, or while it streams.
    /// Nothing it says after that shows, and the next run shows all of its own.
    #[test_case(false ; "before_it_started")]
    #[test_case(true ; "while_it_streams")]
    fn a_run_cut_by_esc_never_shows_again(started: bool) {
        let mut app = test_app();
        let cut = submit(&mut app, PROMPT);
        if started {
            from_run(&mut app, cut, text(STALE_TEXT));
        }
        cancel_app(&mut app);
        let drawn = rows(&app.chats[MAIN_CHAT]);
        for event in [text(STALE_TEXT), tool_start(CALL, SLOW_TOOL), done()] {
            from_run(&mut app, cut, event);
        }
        app.main_chat().flush();
        assert_eq!(rows(&app.chats[MAIN_CHAT]), drawn, "{CUT_RUN_SHOWN}");
        assert_eq!(app.status, Status::Idle);

        let next = submit(&mut app, NEXT_PROMPT);
        from_run(&mut app, cut, done());
        assert_eq!(app.status, Status::Streaming, "{CUT_RUN_SHOWN}");
        from_run(&mut app, next, text(REPLY));
        from_run(&mut app, next, done());

        let shown = rows(&app.chats[MAIN_CHAT]);
        assert_eq!(shown[drawn.len()..], [NEXT_PROMPT, REPLY]);
        assert_eq!(app.status, Status::Idle);
    }

    /// The next attempt says the reply from its start.
    #[test]
    fn a_retry_takes_back_the_half_reply() {
        let mut app = streaming_app();
        let run = app.run_id;
        from_run(&mut app, run, text(STALE_TEXT));
        let retry = AgentEvent::Retry {
            attempt: 1,
            message: OVERLOADED.into(),
            delay_ms: 0,
        };
        from_run(&mut app, run, retry);
        assert!(app.retry_info.is_some());

        from_run(&mut app, run, text(REPLY));
        assert!(app.retry_info.is_none(), "the run got past the failure");
        from_run(&mut app, run, done());
        assert_eq!(rows(&app.chats[MAIN_CHAT]), [REPLY]);
    }

    /// The cut run is still talking when the tab rebuilds what is left.
    #[test]
    fn a_run_cut_by_a_rewind_revives_no_row() {
        let mut app = build_rewind_app();
        let cut = submit(&mut app, PROMPT);
        from_run(&mut app, cut, tool_start(CALL, SLOW_TOOL));
        rewind_confirmed(&mut app, rewind_to_second_turn());
        let left = rows(&app.chats[MAIN_CHAT]);
        assert!(!left.iter().any(|row| row == PROMPT));

        let late = ToolDoneEvent::new(
            CALL.into(),
            SLOW_TOOL.into(),
            ToolOutput::Plain(FINAL_OUTPUT.into()),
            false,
        );
        for event in [
            text(STALE_TEXT),
            AgentEvent::ToolDone(Box::new(late)),
            done(),
        ] {
            from_run(&mut app, cut, event);
        }
        app.main_chat().flush();
        assert_eq!(rows(&app.chats[MAIN_CHAT]), left, "{CUT_RUN_SHOWN}");

        let next = submit(&mut app, NEXT_PROMPT);
        from_run(&mut app, next, text(REPLY));
        from_run(&mut app, next, done());
        let shown = rows(&app.chats[MAIN_CHAT]);
        assert_eq!(shown[left.len()..], [NEXT_PROMPT, REPLY]);
    }

    /// The provider billed the turn all the same. What the turn measured is
    /// about a context the next run does not have.
    #[test]
    fn a_cut_run_still_bills_its_turn() {
        let mut app = streaming_app();
        let cut = app.run_id;
        cancel_app(&mut app);
        from_run(&mut app, cut, turn());

        assert_eq!(app.state.token_usage, TURN);
        assert_eq!(app.state.cost, Some(TURN_COST));
        assert_eq!(app.state.session.usage_by_spec()[MODEL].input, TURN.input);
        assert_eq!(app.state.context_size, 0);
    }

    /// The session's own total counts a subagent's turn too, which must not count
    /// twice.
    #[test]
    fn a_resumed_session_goes_on_from_what_it_spent() {
        let mut app = streaming_app();
        let stored = STORED.billed(Some(STORED_COST));
        let session = app.state.session_mut();
        session.add_model_usage(MODEL, "", stored);
        app.start_view();
        from_run(&mut app, 1, tool_start(CALL, SLOW_TOOL));

        from_subagent(&mut app, CALL, turn());
        assert_eq!(app.state.cost, Some(STORED_COST + TURN_COST));
        from_run(&mut app, 1, turn());

        assert_eq!(app.state.cost, Some(STORED_COST + 2.0 * TURN_COST));
        assert_eq!(app.state.token_usage.input, STORED.input + 2 * TURN.input);
        assert_eq!(
            app.state.token_usage.output,
            STORED.output + 2 * TURN.output
        );
    }

    #[test]
    fn a_tab_that_missed_turns_shows_all_they_cost() {
        let mut app = streaming_app();
        let missed = TURN.billed_with_subsidised_list_cost(Some(TURN_COST), Some(LIST_COST));
        app.state.session_mut().add_model_usage(MODEL, "", missed);

        app.resync(Resync {
            view: Box::default(),
            run: None,
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });

        assert_eq!(app.state.token_usage, TURN);
        assert_eq!(app.state.cost, Some(TURN_COST));
        assert_eq!(app.state.subsidised_list_cost, Some(LIST_COST));
    }

    fn row_of(app: &App, idx: usize, call: &str) -> CallRow {
        let row = app.chats[idx].tool_message(call).expect("the call's row");
        let DisplayRole::Tool(tool) = row.role else {
            unreachable!("`tool_message` finds the rows of calls");
        };
        CallRow {
            in_progress: tool.status == RowStatus::InProgress,
            body: row.render_snapshot.map(|body| body.text()),
        }
    }

    #[derive(Debug, PartialEq)]
    struct CallRow {
        in_progress: bool,
        body: Option<String>,
    }

    fn badge_of(app: &App, idx: usize, call: &str) -> Option<Option<BackgroundOutcome>> {
        let row = app.chats[idx].tool_message(call).expect("the call's row");
        row.background.map(|badge| badge.outcome)
    }

    /// Threads stay apart even when a call of a subagent has the id of the
    /// call that opened it. Each chat draws its own, and moved to the
    /// background it ends alone.
    #[test_case(None ; "on_the_turn")]
    #[test_case(Some((TaskEnd::Finished, TaskStatus::Done, BackgroundOutcome::Done)) ; "moved_and_done")]
    #[test_case(Some((TaskEnd::Cancelled, TaskStatus::Cancelled, BackgroundOutcome::Cancelled)) ; "moved_and_cancelled")]
    #[test_case(Some((TaskEnd::Lost, TaskStatus::Error, BackgroundOutcome::Lost)) ; "moved_and_lost")]
    fn the_same_call_id_in_a_subagent_is_another_call(
        moved: Option<(TaskEnd, TaskStatus, BackgroundOutcome)>,
    ) {
        let mut app = app_with_subagent_call(CALL);
        let subagent = app.chat_of_task(CALL).unwrap();
        let buf = SharedBuf::new();
        buf.append(SnapshotLine::plain(BODY.into()));
        from_subagent(&mut app, CALL, tool_start(CALL, SLOW_TOOL));
        from_subagent(
            &mut app,
            CALL,
            AgentEvent::LiveToolBuf {
                id: CALL.into(),
                body: Arc::new(buf),
            },
        );
        if moved.is_some() {
            from_subagent(&mut app, CALL, moved_done(CALL));
        } else {
            let done = ToolDoneEvent::new(
                CALL.into(),
                SLOW_TOOL.into(),
                ToolOutput::Plain(FINAL_OUTPUT.into()),
                false,
            );
            from_subagent(&mut app, CALL, AgentEvent::ToolDone(Box::new(done)));
        }

        let running = CallRow {
            in_progress: true,
            body: None,
        };
        assert_eq!(row_of(&app, MAIN_CHAT, CALL), running);
        let over = CallRow {
            in_progress: false,
            body: Some(BODY.into()),
        };
        assert_eq!(row_of(&app, subagent, CALL), over);
        assert!(app.chats[subagent].plugin.is_none(), "still on its turn");
        assert_eq!(app.chats[subagent].task_status(), TaskStatus::Working);
        assert_eq!(app.chats.len(), if moved.is_some() { 3 } else { 2 });

        let Some((end, status, outcome)) = moved else {
            return;
        };
        let tab = app.chats.len() - 1;
        // One more subagent of the root call, which the end must spare too.
        app.update(Msg::Agent(Box::new(started_by(CALL, text(STALE_TEXT)))));
        let sibling = app.chat_of_task(NESTED_ID).unwrap();
        host_asks(&mut app, ASK, SLOW_TOOL, Some(CALL));
        let output = (end != TaskEnd::Lost).then_some(FINAL_OUTPUT);
        from_subagent(&mut app, CALL, moved_call_ended(CALL, end, output));

        assert_eq!(app.chats[tab].task_status(), status);
        assert_eq!(badge_of(&app, subagent, CALL), Some(Some(outcome)));
        assert_eq!(badge_of(&app, MAIN_CHAT, CALL), None);
        assert_eq!(row_of(&app, MAIN_CHAT, CALL), running);
        for spared in [subagent, sibling] {
            assert_eq!(app.chats[spared].task_status(), TaskStatus::Working);
        }
        assert!(
            app.permission_prompt.holds(&AskId(ASK.into())),
            "the subagent still asks"
        );
    }

    /// Here the root call moved too, and the stop goes to the call the part is
    /// of, not to the first task under that id.
    #[test]
    fn a_stopped_part_of_a_subagents_call_stops_that_call() {
        let mut app = app_with_subagent_call(CALL);
        from_run(&mut app, 1, moved_done(CALL));
        from_subagent(&mut app, CALL, tool_start(CALL, SLOW_TOOL));
        from_subagent(&mut app, CALL, moved_done(CALL));
        let part = ToolPart {
            id: PART.into(),
            name: RESEARCH_NAME.into(),
            tool: SLOW_TOOL.into(),
            status: PartStatus::Working,
            body: None,
        };
        let report = AgentEvent::ToolParts {
            id: CALL.into(),
            parts: vec![part],
        };
        from_subagent(&mut app, CALL, report);
        let subagent = app.chat_of_task(CALL).unwrap();
        let part = app.chats.last().and_then(Chat::task_id).cloned().unwrap();

        app.stop_task(&part).unwrap();

        assert_eq!(app.chats[subagent].task_status(), TaskStatus::Working);
        assert_eq!(badge_of(&app, MAIN_CHAT, CALL), Some(None));
        assert_eq!(
            badge_of(&app, subagent, CALL),
            Some(Some(BackgroundOutcome::Cancelled))
        );
    }

    fn stateful(id: &str, text: &str, state: &str, backgrounded: bool) -> ToolDoneEvent {
        let output = ToolOutput::Plain(TextOutput {
            state: Some(json!(state)),
            ..text.into()
        });
        ToolDoneEvent {
            backgrounded,
            ..ToolDoneEvent::new(id.into(), SLOW_TOOL.into(), output, false)
        }
    }

    fn receipt_with_state() -> AgentEvent {
        AgentEvent::ToolDone(Box::new(stateful(
            MOVED_ID,
            MOVE_RECEIPT,
            RECEIPT_STATE,
            true,
        )))
    }

    fn end_with_state() -> AgentEvent {
        AgentEvent::MovedCallEnded {
            id: MOVED_ID.into(),
            end: TaskEnd::Finished,
            done: Some(Box::new(stateful(
                MOVED_ID,
                FINAL_OUTPUT,
                FINAL_STATE,
                false,
            ))),
        }
    }

    fn late_parts() -> AgentEvent {
        AgentEvent::ToolParts {
            id: MOVED_ID.into(),
            parts: vec![ToolPart {
                id: PART.into(),
                name: RESEARCH_NAME.into(),
                tool: SLOW_TOOL.into(),
                status: PartStatus::Done,
                body: None,
            }],
        }
    }

    /// The plugin draws the tab again from the state of the final result, after
    /// a theme change or a click. The row the call left keeps its receipt's.
    #[test_case(&[receipt_with_state, end_with_state] ; "receipt_first")]
    #[test_case(&[end_with_state, receipt_with_state] ; "end_first")]
    #[test_case(&[late_parts, receipt_with_state, end_with_state, late_parts] ; "a_part_reports_after_the_end")]
    fn the_tab_of_a_moved_call_keeps_the_plugin_state_of_its_result(events: &[fn() -> AgentEvent]) {
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(MOVED_ID, SLOW_TOOL));
        for event in events {
            from_run(&mut app, 1, event());
        }

        let state_in = |chat: usize| {
            let row = app.chats[chat].tool_message(MOVED_ID)?;
            row.tool_output?.state().cloned()
        };
        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
        assert_eq!(state_in(tab), Some(json!(FINAL_STATE)));
        assert_eq!(state_in(MAIN_CHAT), Some(json!(RECEIPT_STATE)));
    }

    fn shown_in(app: &App, idx: usize, call: &str) -> Option<String> {
        let row = app.chats[idx].tool_message(call)?;
        row.tool_output.map(|output| output.as_text())
    }

    /// The session keeps only the receipt of a moved call.
    #[test_case(Ahead::Nobody ; "in_step")]
    #[test_case(Ahead::Host ; "the_host_ahead")]
    fn the_tab_of_a_moved_call_shows_its_result_not_the_receipt(ahead: Ahead) {
        let mut app = streaming_app();
        let ended = moved_call_ended(MOVED_ID, TaskEnd::Finished, Some(FINAL_OUTPUT));
        let envelopes = [tool_start(MOVED_ID, SLOW_TOOL), moved_done(MOVED_ID), ended];

        feed(&mut app, &envelopes.map(of_run), ahead);

        let stored = &app.state.session.tool_outputs()[MOVED_ID];
        assert_eq!(stored.as_text(), MOVE_RECEIPT);
        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
        assert_eq!(shown_in(&app, tab, MOVED_ID).unwrap(), FINAL_OUTPUT);
        assert_eq!(shown_in(&app, MAIN_CHAT, MOVED_ID).unwrap(), MOVE_RECEIPT);
    }

    /// Drawn again from the fold, which has the result, while the session still
    /// has the receipt.
    #[test]
    fn a_resync_shows_the_result_of_a_moved_call_not_its_receipt() {
        let mut app = streaming_app();
        let call = ContentBlock::tool_use(MOVED_ID, SLOW_TOOL, json!({}));
        let receipt = ContentBlock::tool_result(MOVED_ID, MOVE_RECEIPT, false);
        let envelopes = [
            tool_start(MOVED_ID, SLOW_TOOL),
            committed(Role::Assistant, vec![call]),
            moved_done(MOVED_ID),
            committed(Role::User, vec![receipt]),
            moved_call_ended(MOVED_ID, TaskEnd::Finished, Some(FINAL_OUTPUT)),
        ];
        let mut projection = projection();
        let mut view = Box::<SessionView>::default();
        for envelope in envelopes.map(of_run) {
            app.store_alone(&envelope.event, None);
            for told in project(&mut projection, envelope) {
                view.apply(&told.event);
            }
        }

        app.resync(Resync {
            view,
            run: Some(1),
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });

        let stored = &app.state.session.tool_outputs()[MOVED_ID];
        assert_eq!(stored.as_text(), MOVE_RECEIPT);
        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
        for chat in [MAIN_CHAT, tab] {
            assert_eq!(shown_in(&app, chat, MOVED_ID).unwrap(), FINAL_OUTPUT);
        }
    }

    /// It left no result, so its tab must not pass the receipt off as one.
    #[test]
    fn a_late_part_report_brings_no_receipt_to_the_tab_of_a_lost_call() {
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(MOVED_ID, SLOW_TOOL));
        from_run(&mut app, 1, late_parts());
        from_run(&mut app, 1, moved_done(MOVED_ID));
        end_moved_call(&mut app, MOVED_ID, TaskEnd::Lost, None);
        from_run(&mut app, 1, late_parts());

        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
        let row = app.chats[tab].tool_message(MOVED_ID).unwrap();
        assert!(!row.text.contains(MOVE_RECEIPT), "{}", row.text);
    }

    fn nested(event: AgentEvent) -> Envelope {
        started_by(MOVED_ID, event)
    }

    fn started_by(call: &str, event: AgentEvent) -> Envelope {
        Envelope {
            event,
            subagent: Some(SubagentInfo {
                parent_call: Some(call.into()),
                ..subagent_info(NESTED_ID, RESEARCH_NAME)
            }),
            run_id: 1,
        }
    }

    /// Esc sweeps the subagents of the turn before the receipt of their batch
    /// lands. The receipt takes back what Esc said of them, and one that
    /// closed in between ends rather than spin forever.
    #[test_case(false, TaskStatus::Working ; "still_running")]
    #[test_case(true, TaskStatus::Done ; "closed_in_between")]
    fn a_batch_moved_as_esc_hit_keeps_its_subagents(closed: bool, status: TaskStatus) {
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(MOVED_ID, SLOW_TOOL));
        app.update(Msg::Agent(Box::new(nested(text(STALE_TEXT)))));
        cancel_app(&mut app);
        if closed {
            app.update(Msg::Agent(Box::new(nested(AgentEvent::StreamClosed))));
        }
        from_run(&mut app, 1, moved_done(MOVED_ID));

        let subagent = app.chat_of_task(NESTED_ID).unwrap();
        assert_eq!(app.chats[subagent].task_status(), status);
        assert_eq!(app.chats[subagent].plugin.as_deref(), Some(SLOW_TOOL));
        let batch = app.chat_of_task(MOVED_ID).unwrap();
        assert_eq!(app.chats[batch].task_status(), TaskStatus::Working);
    }

    /// A stopped call takes along what it started, whoever stopped it.
    #[test]
    fn the_end_of_a_stopped_call_ends_the_subagents_it_started() {
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(MOVED_ID, SLOW_TOOL));
        app.update(Msg::Agent(Box::new(nested(text(STALE_TEXT)))));
        from_run(&mut app, 1, moved_done(MOVED_ID));

        end_moved_call(&mut app, MOVED_ID, TaskEnd::Cancelled, Some(FINAL_OUTPUT));

        let subagent = app.chat_of_task(NESTED_ID).unwrap();
        assert_eq!(app.chats[subagent].task_status(), TaskStatus::Cancelled);
    }

    /// A task started in the background moves before its subagent speaks, so
    /// its tab opens as a copy of the row. The card on that row sums up the
    /// transcript, so it goes once the tab shows the transcript itself, and
    /// never comes back.
    #[test_case(true ; "card_drawn_before_the_move")]
    #[test_case(false ; "card_drawn_after_the_move")]
    fn the_tab_of_a_background_task_never_repeats_its_card(drawn_before: bool) {
        let card = Arc::new(SharedBuf::new());
        card.append(SnapshotLine::plain(BODY.into()));
        let draws = AgentEvent::LiveToolBuf {
            id: MOVED_ID.into(),
            body: Arc::clone(&card),
        };
        let mut events = [draws, moved_done(MOVED_ID)];
        if !drawn_before {
            events.reverse();
        }
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(MOVED_ID, SLOW_TOOL));
        for event in events {
            from_run(&mut app, 1, event);
        }
        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
        assert_eq!(row_of(&app, tab, MOVED_ID).body.as_deref(), Some(BODY));

        from_subagent(&mut app, MOVED_ID, text(REPLY));
        app.chats[tab].flush();
        assert_eq!(row_of(&app, tab, MOVED_ID).body, None);
        assert_eq!(app.chats[tab].last_message_text(), REPLY);

        app.stop_task(MOVED_ID).unwrap();
        card.append(SnapshotLine::plain(STALE_TEXT.into()));
        let _ = app.tick();
        end_moved_call(&mut app, MOVED_ID, TaskEnd::Cancelled, Some(FINAL_OUTPUT));
        let _ = app.tick();

        assert_eq!(row_of(&app, tab, MOVED_ID).body, None);
        let left = row_of(&app, MAIN_CHAT, MOVED_ID).body.unwrap();
        assert!(left.contains(STALE_TEXT), "the row keeps its card: {left}");
    }

    /// The model is known when the subagent opens, so the note of the result
    /// joins behind it.
    #[test]
    fn the_row_of_a_task_names_the_model_ahead_of_the_result() {
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(CALL, SLOW_TOOL));
        app.update(Msg::Agent(Box::new(Envelope {
            event: text(REPLY),
            subagent: Some(SubagentInfo {
                model: Some(MODEL.into()),
                ..subagent_info(CALL, RESEARCH_NAME)
            }),
            run_id: 1,
        })));
        let output = ToolOutput::Plain(FINAL_OUTPUT.into());
        let done = ToolDoneEvent {
            annotation: Some(RESULT_NOTE.into()),
            ..ToolDoneEvent::new(CALL.into(), SLOW_TOOL.into(), output, false)
        };
        from_run(&mut app, 1, AgentEvent::ToolDone(Box::new(done)));

        let row = app.chats[MAIN_CHAT].tool_message(CALL).unwrap();
        assert_eq!(
            row.annotation,
            Some(format!("{MODEL}{ANNOTATION_SEP}{RESULT_NOTE}"))
        );
    }

    /// The user can stop a moved call before its subagent said a word. What it
    /// says after that belongs to the tab that was stopped.
    #[test]
    fn a_subagent_first_heard_after_its_call_was_stopped_opens_no_second_tab() {
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(MOVED_ID, SLOW_TOOL));
        from_run(&mut app, 1, moved_done(MOVED_ID));
        app.stop_task(MOVED_ID).unwrap();

        from_subagent(&mut app, MOVED_ID, text(STALE_TEXT));

        assert_eq!(app.chats.len(), 2);
        assert_eq!(app.chats[1].task_status(), TaskStatus::Cancelled);
    }

    fn compacted() -> AgentEvent {
        AgentEvent::HistoryReplaced {
            messages: vec![Message::user(PROMPT.into())],
        }
    }

    /// A compaction rewrites what the model reads, not what the user did. The
    /// fold lets go of the calls it cut, and their rows and tabs stay.
    #[test]
    fn a_compaction_keeps_the_rows_and_tabs() {
        let (mut app, buf) = app_with_moved_call();
        let part = ToolPart {
            id: PART.into(),
            name: RESEARCH_NAME.into(),
            tool: SLOW_TOOL.into(),
            status: PartStatus::Working,
            body: Some(buf),
        };
        let report = |parts| AgentEvent::ToolParts {
            id: MOVED_ID.into(),
            parts,
        };
        app.update(agent_msg(report(vec![part.clone()])));
        end_moved_call(&mut app, MOVED_ID, TaskEnd::Finished, Some(FINAL_OUTPUT));
        let tabs = app.chats.len();
        let drawn = rows(&app.chats[MAIN_CHAT]);

        app.update(agent_msg(compacted()));
        app.settle_stranded_parts();

        assert!(
            app.view.root.calls.is_empty(),
            "the fold let go of the call"
        );
        assert_eq!(rows(&app.chats[MAIN_CHAT]), drawn);
        assert!(drawn.iter().any(|row| row.contains(MOVE_RECEIPT)));
        assert_eq!(app.chats.len(), tabs);

        // The last report travels apart from the call's end.
        let failed = ToolPart {
            status: PartStatus::Error,
            ..part
        };
        app.update(agent_msg(report(vec![failed])));
        assert_eq!(app.chats.len(), tabs);
        assert_eq!(app.chats[tabs - 1].task_status(), TaskStatus::Error);
    }

    /// The bubble of a queued message appears once the run reads it.
    #[test]
    fn a_queued_message_shows_its_images_once_read() {
        let image = ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA));
        let mut app = streaming_app();
        let read = AgentEvent::QueueItemConsumed {
            text: PROMPT.into(),
            images: vec![image],
        };
        from_run(&mut app, 1, read);

        let chat = &app.chats[MAIN_CHAT];
        assert_eq!(chat.message_count(), 1);
        let bubble = chat.message_at(0).unwrap();
        assert_eq!(
            (&bubble.role, bubble.text.as_str()),
            (&DisplayRole::User, PROMPT)
        );
        let data: Vec<&str> = bubble.images.iter().map(|image| &*image.data).collect();
        assert_eq!(data, [IMAGE_DATA]);
    }

    /// The event says only the text of a message the user sent a subagent, and
    /// the commit brings its image.
    #[test]
    fn a_message_a_subagent_read_shows_its_image() {
        let image = ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA));
        let mut app = app_with_subagent_call(CALL);
        from_subagent(
            &mut app,
            CALL,
            AgentEvent::QueueItemConsumed {
                text: PROMPT.into(),
                images: vec![image.clone()],
            },
        );
        let read = Message {
            content: vec![
                ContentBlock::image(image),
                ContentBlock::Text {
                    text: PROMPT.into(),
                },
            ],
            ..Message::default()
        };
        from_subagent(
            &mut app,
            CALL,
            AgentEvent::HistoryAppended {
                message: Box::new(read),
            },
        );

        let chat = &app.chats[app.chat_of_task(CALL).unwrap()];
        let bubble = chat.message_at(chat.message_count() - 1).unwrap();
        assert_eq!(
            (&bubble.role, bubble.text.as_str()),
            (&DisplayRole::User, PROMPT)
        );
        assert_eq!(bubble.images.len(), 1);
    }

    /// The host flashes why it skipped a rewind, so a row would say it twice.
    #[test]
    fn a_skipped_rewind_draws_no_row() {
        let mut app = streaming_app();
        app.update(agent_msg(AgentEvent::RewindMissed));
        assert!(rows(&app.chats[MAIN_CHAT]).is_empty());
    }

    /// A run ended by its own event loop hears of the tab's own run alone.
    #[test]
    fn only_the_followed_run_is_told_to_the_event_loop() {
        let mut app = app_with_subagent_call(CALL);
        let mut ends = 0;
        let mut hear = |app: &mut App, run_id, subagent: Option<SubagentInfo>| {
            let event = AgentEvent::Done {
                usage: TURN,
                cost: None,
                list_cost: None,
                context_size: 0,
                context_window: 0,
                num_turns: 1,
                reason: DoneReason::EndTurn,
            };
            let envelope = Envelope {
                event,
                subagent,
                run_id,
            };
            app.hear(envelope, |event| {
                ends += u32::from(matches!(event, SessionEvent::RunEnded { .. }));
            });
        };
        hear(&mut app, 0, None);
        hear(&mut app, 1, Some(subagent_info(CALL, RESEARCH_NAME)));
        hear(&mut app, 1, None);
        assert_eq!(ends, 1);
    }

    /// What a moved subagent says lands once its turn is over too, and what an
    /// unmoved one trails after its turn does not.
    #[test_case(true ; "moved")]
    #[test_case(false ; "on_the_turn")]
    fn only_a_moved_subagent_speaks_after_its_turn(moved: bool) {
        let mut app = app_with_subagent_call(MOVED_ID);
        if moved {
            app.update(agent_msg(moved_done(MOVED_ID)));
        }
        end_turn(&mut app);
        let before = app.chats[1].message_count();
        moved_subagent_event(&mut app, MOVED_ID, tool_start(CALL, SLOW_TOOL));

        assert_eq!(app.chats.len(), 2);
        assert_eq!(app.chats[1].message_count() > before, moved);
    }

    /// The host stored all there is before the tab hears of any, or the tab hears of
    /// each event as it is stored. It has nothing but the host's stream either way.
    #[derive(Clone, Copy)]
    enum Ahead {
        Host,
        Nobody,
    }

    fn feed(app: &mut App, envelopes: &[Envelope], ahead: Ahead) {
        feed_on(app, &mut projection(), envelopes, ahead);
    }

    /// [`feed`] of a session that said more before.
    fn feed_on(
        app: &mut App,
        projection: &mut TabProjection,
        envelopes: &[Envelope],
        ahead: Ahead,
    ) {
        let told: Vec<Vec<Told>> = envelopes
            .iter()
            .map(|envelope| project(projection, envelope.clone()))
            .collect();
        let store = |app: &mut App, envelope: &Envelope| {
            app.store_alone(&envelope.event, envelope.subagent.as_ref());
        };
        if matches!(ahead, Ahead::Host) {
            envelopes.iter().for_each(|envelope| store(app, envelope));
        }
        for (envelope, told) in envelopes.iter().zip(told) {
            if matches!(ahead, Ahead::Nobody) {
                store(app, envelope);
            }
            for told in told {
                app.follow(told, |_| {});
            }
        }
        app.refresh();
    }

    fn of_run(event: AgentEvent) -> Envelope {
        Envelope {
            event,
            subagent: None,
            run_id: 1,
        }
    }

    fn of_subagent(id: &str, event: AgentEvent) -> Envelope {
        Envelope {
            subagent: Some(subagent_info(id, RESEARCH_NAME)),
            ..of_run(event)
        }
    }

    fn live_buf(id: &str) -> (AgentEvent, Arc<SharedBuf>) {
        let buf = Arc::new(SharedBuf::new());
        buf.append(SnapshotLine::plain(BODY.into()));
        let event = AgentEvent::LiveToolBuf {
            id: id.into(),
            body: Arc::clone(&buf),
        };
        (event, buf)
    }

    /// The subagent speaks before it has a chat, and the tab reaches it all the same.
    #[test_case(Ahead::Nobody ; "in_step")]
    #[test_case(Ahead::Host ; "the_host_ahead")]
    fn a_subagents_chat_gets_its_handles_and_bodies(ahead: Ahead) {
        let mut app = streaming_app();
        let info = subagent_info(CALL, RESEARCH_NAME);
        let (live, _buf) = live_buf(NESTED_ID);
        let mut envelopes = vec![of_run(tool_start(CALL, SLOW_TOOL))];
        envelopes.extend(
            [text(REPLY), tool_start(NESTED_ID, SLOW_TOOL), live].map(|event| Envelope {
                subagent: Some(info.clone()),
                ..of_run(event)
            }),
        );

        feed(&mut app, &envelopes, ahead);

        let idx = app.chat_of_task(CALL).unwrap();
        assert!(app.chats[idx].takes_messages());
        let inbox = app.chats[idx].control.as_ref().unwrap();
        assert!(Arc::ptr_eq(inbox, &info.control));
        assert_eq!(row_of(&app, idx, NESTED_ID).body.as_deref(), Some(BODY));
    }

    /// No event carries the state, so the tab asks what its host stored, which is there
    /// by then. A catch-up tells of an end just as well.
    #[test_case(false ; "told")]
    #[test_case(true ; "missed")]
    fn a_moved_calls_state_is_there_as_its_end_is_told(is_missed: bool) {
        let mut app = streaming_app();
        let mut projection = projection();
        let moved = [tool_start(MOVED_ID, SLOW_TOOL), receipt_with_state()];
        feed_on(&mut app, &mut projection, &moved.map(of_run), Ahead::Host);
        let end = of_run(end_with_state());
        app.store_alone(&end.event, None);

        let told = project(&mut projection, end);
        if is_missed {
            let mut view = Box::new(app.told().clone());
            told.iter().for_each(|told| view.apply(&told.event));
            app.resync(Resync {
                view,
                run: Some(1),
                attached: false,
                missed_end: false,
                rewind_taken: None,
            });
        } else {
            told.into_iter().for_each(|told| app.follow(told, |_| {}));
        }

        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
        let row = app.chats[tab].tool_message(MOVED_ID).unwrap();
        let output = row.tool_output.unwrap();
        assert_eq!(output.state(), Some(&json!(FINAL_STATE)));
    }

    /// Both rows of a moved call show the plugin state of what they show, and
    /// the tab goes on with the body its row had.
    #[test_case(Ahead::Nobody ; "in_step")]
    #[test_case(Ahead::Host ; "the_host_ahead")]
    fn a_moved_call_keeps_its_state_and_body(ahead: Ahead) {
        let mut app = streaming_app();
        let (live, _buf) = live_buf(MOVED_ID);
        let events = [
            tool_start(MOVED_ID, SLOW_TOOL),
            live,
            receipt_with_state(),
            end_with_state(),
        ];

        feed(&mut app, &events.map(of_run), ahead);

        let state_in = |chat: usize| {
            let row = app.chats[chat].tool_message(MOVED_ID)?;
            row.tool_output?.state().cloned()
        };
        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
        assert_eq!(state_in(MAIN_CHAT), Some(json!(RECEIPT_STATE)));
        assert_eq!(state_in(tab), Some(json!(FINAL_STATE)));
        assert!(app.chats[tab].mirrors_body);
        assert_eq!(row_of(&app, tab, MOVED_ID).body.as_deref(), Some(BODY));
    }

    /// The tab starts as a copy of the row, which no patch of the host made.
    #[test_case(Ahead::Nobody ; "in_step")]
    #[test_case(Ahead::Host ; "the_host_ahead")]
    fn a_line_changed_after_the_move_changes_in_both_rows(ahead: Ahead) {
        let lines = |texts: [&str; 3]| texts.map(|text| SnapshotLine::plain(text.into())).to_vec();
        let mut app = streaming_app();
        let mut projection = projection();
        let (live, buf) = live_buf(MOVED_ID);
        buf.set_lines(lines([PROMPT, BODY, REPLY]));
        let moved = [tool_start(MOVED_ID, SLOW_TOOL), live, moved_done(MOVED_ID)];
        feed_on(&mut app, &mut projection, &moved.map(of_run), ahead);

        let changed = [PROMPT, FINAL_OUTPUT, REPLY];
        buf.set_lines(lines(changed));
        let looked = AgentEvent::ToolMovable {
            id: MOVED_ID.into(),
            movable: false,
        };
        feed_on(&mut app, &mut projection, &[of_run(looked)], ahead);

        for chat in [MAIN_CHAT, app.tab_of_call(None, MOVED_ID).unwrap()] {
            let body = row_of(&app, chat, MOVED_ID).body;
            assert_eq!(body, Some(changed.join("\n")));
        }
    }

    /// The row patches its own lines.
    #[test]
    fn a_row_has_the_body_the_host_has() {
        let outcome = body_runner(CASES).run(&vec(body_edit(), 1..MAX_EDITS), |edits| {
            let mut app = streaming_app();
            let (mut live, started) = LiveBody::start(CALL);
            let follow = |app: &mut App, event| {
                let event = Sequenced {
                    seq: Seq(0),
                    origin: None,
                    by: None,
                    event,
                };
                app.follow(Told { event, run: None }, |_| {});
            };
            started
                .into_iter()
                .for_each(|event| follow(&mut app, event));
            for edit in edits {
                for event in live.edit(edit) {
                    follow(&mut app, event);
                }
                let row = app.chats[MAIN_CHAT].tool_message(CALL).unwrap();
                let told = live.told().map(|body| BufferSnapshot {
                    lines: Arc::new(body.lines.clone()),
                    head: body.head as usize,
                });
                prop_assert_eq!(row.render_snapshot, told);
            }
            Ok(())
        });
        outcome.unwrap();
    }

    /// No tab shows the call, so nothing asks for its result any more.
    #[test]
    fn the_result_of_a_call_whose_tab_is_gone_is_let_go() {
        let mut app = streaming_app();
        for event in [tool_start(MOVED_ID, SLOW_TOOL), receipt_with_state()] {
            from_run(&mut app, 1, event);
        }
        app.stop_task(MOVED_ID).unwrap();
        app.host_forgets(MOVED_ID);

        from_run(&mut app, 1, end_with_state());

        assert!(app.saved.late_result(None, MOVED_ID).is_none());
    }

    /// Esc hit as the batch moved. Its subagent runs on under the old run id,
    /// and its transcript has to reach the session file.
    #[test_case(Ahead::Nobody ; "in_step")]
    #[test_case(Ahead::Host ; "the_host_ahead")]
    fn work_moved_as_esc_hit_is_recorded(ahead: Ahead) {
        let mut app = streaming_app();
        from_run(&mut app, 1, tool_start(MOVED_ID, SLOW_TOOL));
        cancel_app(&mut app);
        let transcript = AgentEvent::SubagentHistory {
            tool_use_id: NESTED_ID.into(),
            messages: vec![Message::user(PROMPT.into())],
        };
        let envelopes = [
            of_run(tool_start(MOVED_ID, SLOW_TOOL)),
            of_run(moved_done(MOVED_ID)),
            nested(text(REPLY)),
            of_run(transcript),
        ];

        feed(&mut app, &envelopes, ahead);

        let session = &app.state.session;
        assert!(session.subagent_messages().contains_key(NESTED_ID));
        assert!(session.tool_outputs().contains_key(MOVED_ID));
    }

    /// A cancelled run's subagent can say its last words once the next run
    /// started. It had no tab before, and gets none for that.
    #[test]
    fn a_subagent_of_a_run_that_is_over_opens_no_chat() {
        let mut app = streaming_app();
        let mut projection = projection();
        let start = of_run(tool_start(CALL, SLOW_TOOL));
        for envelope in [start, of_run(done())] {
            for told in project(&mut projection, envelope) {
                app.follow(told, |_| {});
            }
        }
        submit(&mut app, NEXT_PROMPT);
        for event in [text(STALE_TEXT), AgentEvent::StreamClosed] {
            for told in project(&mut projection, of_subagent(CALL, event)) {
                app.follow(told, |_| {});
            }
        }

        assert_eq!(app.chats.len(), 1);
    }

    fn committed(role: Role, content: Vec<ContentBlock>) -> AgentEvent {
        AgentEvent::HistoryAppended {
            message: Box::new(Message {
                role,
                content,
                ..Message::default()
            }),
        }
    }

    fn said(text: &str) -> ContentBlock {
        ContentBlock::Text { text: text.into() }
    }

    fn done_with(id: &str, text: &str) -> AgentEvent {
        let output = ToolOutput::Plain(text.into());
        AgentEvent::ToolDone(Box::new(ToolDoneEvent::new(
            id.into(),
            SLOW_TOOL.into(),
            output,
            false,
        )))
    }

    #[derive(Debug, PartialEq)]
    struct Drawn {
        name: String,
        status: TaskStatus,
        rows: Vec<(DisplayRole, String, Option<String>)>,
    }

    fn drawn(app: &mut App) -> Vec<Drawn> {
        for chat in &mut app.chats {
            chat.flush();
        }
        app.chats
            .iter()
            .map(|chat| Drawn {
                name: chat.name.clone(),
                status: chat.task_status(),
                rows: (0..chat.message_count())
                    .filter_map(|index| chat.message_at(index))
                    .map(|row| {
                        let body = row.render_snapshot.as_ref().map(BufferSnapshot::text);
                        (row.role.clone(), row.text.clone(), body)
                    })
                    .collect(),
            })
            .collect()
    }

    /// Wherever the tab lost the stream, the fold brings it to what it would
    /// show had it heard every event.
    #[test]
    fn a_resync_draws_what_was_missed() {
        let (live, _buf) = live_buf(CALL);
        let (moved_live, _moved_buf) = live_buf(MOVED_ID);
        let calls = vec![
            said(REPLY),
            ContentBlock::tool_use(CALL, SLOW_TOOL, json!({})),
            ContentBlock::tool_use(MOVED_ID, SLOW_TOOL, json!({})),
            ContentBlock::tool_use(TASK, SLOW_TOOL, json!({})),
        ];
        let results = [
            (CALL, FINAL_OUTPUT),
            (MOVED_ID, MOVE_RECEIPT),
            (TASK, FINAL_OUTPUT),
        ];
        let results = results.map(|(id, text)| ContentBlock::tool_result(id, text, false));
        let envelopes = [
            of_run(committed(Role::User, vec![said(PROMPT)])),
            of_run(text(REPLY)),
            of_run(tool_start(CALL, SLOW_TOOL)),
            of_run(tool_start(MOVED_ID, SLOW_TOOL)),
            of_run(tool_start(TASK, SLOW_TOOL)),
            of_run(committed(Role::Assistant, calls)),
            of_run(live),
            of_run(moved_live),
            of_subagent(TASK, committed(Role::User, vec![said(NEXT_PROMPT)])),
            of_subagent(TASK, text(FINAL_OUTPUT)),
            of_subagent(TASK, committed(Role::Assistant, vec![said(FINAL_OUTPUT)])),
            of_run(done_with(CALL, FINAL_OUTPUT)),
            of_run(moved_done(MOVED_ID)),
            of_run(late_parts()),
            of_subagent(TASK, AgentEvent::StreamClosed),
            of_run(done_with(TASK, FINAL_OUTPUT)),
            of_run(moved_call_ended(
                MOVED_ID,
                TaskEnd::Finished,
                Some(FINAL_OUTPUT),
            )),
            of_run(committed(Role::User, results.to_vec())),
            of_run(text(STALE_TEXT)),
        ];
        let envelopes = envelopes.map(|envelope| Envelope {
            subagent: envelope.subagent.map(|info| SubagentInfo {
                prompt: Some(NEXT_PROMPT.into()),
                ..info
            }),
            ..envelope
        });
        let mut projection = projection();
        let told: Vec<Sequenced> = envelopes
            .iter()
            .flat_map(|envelope| project(&mut projection, envelope.clone()))
            .map(|told| told.event)
            .collect();
        let tab = |heard: usize| {
            let mut app = test_app();
            submit(&mut app, PROMPT);
            for event in &told[..heard] {
                let event = event.clone();
                let run = Some(1);
                app.follow(Told { event, run }, |_| {});
            }
            app
        };
        let whole = drawn(&mut tab(told.len()));
        assert_eq!(whole.len(), 4, "the session, two tasks and a part");

        for heard in 0..told.len() {
            let mut app = tab(heard);
            let mut view = Box::<SessionView>::default();
            told.iter().for_each(|event| view.apply(event));
            app.resync(Resync {
                view,
                run: Some(1),
                attached: false,
                missed_end: false,
                rewind_taken: None,
            });

            assert_eq!(drawn(&mut app), whole, "after {heard}");
            assert_eq!(app.status, Status::Streaming);
        }
    }

    #[test]
    fn a_resync_keeps_the_clock_of_each_call() {
        let mut app = test_app();
        let mut view = Box::<SessionView>::default();
        view.root.transcript = vec![CommittedMessage {
            id: MessageId(REPLY.into()),
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(CALL, SLOW_TOOL, json!({}))],
                created_at: Some(CALLED_AT_MS),
                ..Message::default()
            }
            .into(),
        }];

        app.resync(Resync {
            view,
            run: None,
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });

        let called_at = Timestamp::from_millisecond(CALLED_AT_MS as i64).unwrap();
        let shown = format_timestamp(called_at, app.ui_config.clock_format);
        let row = app.main_chat().tool_message(CALL).unwrap();
        assert_eq!(row.timestamp, Some(shown));
    }

    /// A host that restarted tells the tasks of before under ids of its own.
    #[test]
    fn a_task_that_went_with_its_host_ends_as_the_next_one_says() {
        let mut app = app_with_plugin_task();
        let mut view = Box::new(app.view.clone());
        let (_, mut task) = view.subagents.pop_first().unwrap();
        view.children.clear();
        task.origin.child = SessionId(REPLY.into());
        task.ended = Some(SubagentEnd {
            status: SubagentStatus::Error,
            summary: Some(REPLY.into()),
            ended_at: Some(CALLED_AT_MS),
        });
        view.subagents.insert(task.origin.child.clone(), task);

        app.resync(Resync {
            view,
            run: None,
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });

        let chat = &app.chats[1];
        assert_eq!(chat.task_status(), TaskStatus::Error);
        assert_eq!(chat.last_message_text(), REPLY);
        assert_eq!(app.view.tasks().remove(0).ended_at, Some(CALLED_AT_MS));
    }

    /// The host cut as asked, but the tab only learned it from the fold.
    #[test]
    fn a_rewind_the_tab_missed_still_puts_the_prompt_back() {
        let mut app = build_rewind_app();
        app.rewind_to(rewind_to_second_turn());
        let mut view = Box::<SessionView>::default();
        let kept = app.state.session.messages()[..2].iter();
        let messages = kept.enumerate().map(|(index, message)| CommittedMessage {
            id: MessageId(index.to_string()),
            message: message.clone().into(),
        });
        view.root.transcript = messages.collect();

        app.resync(Resync {
            view,
            run: None,
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });

        assert!(app.pending_rewind.is_none());
        let shown = rows(&app.chats[MAIN_CHAT]);
        assert!(!shown.iter().any(|row| row == "second prompt"), "{shown:?}");
        assert!(!app.input_box.is_empty());
    }
}
