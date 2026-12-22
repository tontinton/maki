//! What the session says, folded into [`App::view`] and drawn. Rows own what
//! they show, since the fold lets go of settled calls that are still on
//! screen. It is read for the call, the part or the subagent an event is
//! about, and never while painting.

use std::sync::Arc;
use std::time::{Duration, Instant};

use maki_agent::ToolOutput;
use maki_protocol::{
    CompactionStage, Origin, QueuedWork, Sequenced, SessionEvent, SessionId, SessionTotals,
    SessionView, Subagent, SubagentEnd, ToolBodyPatch, ToolCall, ToolCallId, ToolStatus,
};
use maki_providers::{ImageSource, TokenUsage, add_cost};

use super::tasks::{TaskClock, TaskOutcome, TaskParent, tool_owner};
use super::{App, ERROR_BUBBLE_MAX_CHARS, ExitOnDone, MAIN_CHAT, MISSING_TOOL_COMPLETION};
use crate::chat::{Chat, ChatEventResult, DONE_TEXT, ERROR_TEXT};
use crate::components::messages::CallFacts;
use crate::components::{
    BackgroundOutcome, DisplayMessage, DisplayRole, ExitRequest, RetryInfo, Status,
};
use crate::markdown::TRUNCATION_PREFIX;

/// What a moved call has as its output once it ended.
pub(super) enum EndOutput {
    /// It left no result, so this is still the receipt the model got when it
    /// moved.
    Receipt,
    /// Its final result, for the plugin state in it, which no event carries.
    Result(Option<Arc<ToolOutput>>),
}

/// What an event does not say itself, read before the fold replaces it.
#[derive(Default)]
struct Replaced {
    /// The prompt behind the queued item a run read.
    prompt: Option<QueuedWork>,
    /// Set for the one event that ends a moved call.
    left: Option<EndOutput>,
}

fn cap_error_text(message: &str) -> String {
    match message.char_indices().nth(ERROR_BUBBLE_MAX_CHARS) {
        Some((end, _)) => format!("{}{TRUNCATION_PREFIX}", &message[..end]),
        None => message.to_owned(),
    }
}

fn counters(spent: &SessionTotals) -> TokenUsage {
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
fn subsidised(turn: &SessionTotals) -> Option<f64> {
    turn.list_cost.filter(|_| turn.list_cost != turn.cost)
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

/// Whether the run got past the failure it was about to retry.
fn ends_retry(event: &SessionEvent) -> bool {
    match event {
        SessionEvent::ToolCall { call } => call.moved_at.is_none(),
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
    /// `cut` marks what a run the tab stopped following still says, after Esc
    /// or a rewind. It folds, but draws only what outlives the run: its
    /// spend, and the calls and subagents it moved to the background.
    /// `final_output` is the result of the moved call that `told` may end.
    pub(super) fn follow(
        &mut self,
        told: Sequenced,
        cut: bool,
        final_output: Option<Arc<ToolOutput>>,
    ) {
        let replaced = self.about_to_replace(&told, final_output);
        self.view.apply(&told);
        let Sequenced { origin, event, .. } = told;
        match origin {
            None => self.follow_root(event, replaced, cut),
            Some(origin) => self.follow_child(&origin, event, replaced),
        }
    }

    fn about_to_replace(
        &self,
        told: &Sequenced,
        final_output: Option<Arc<ToolOutput>>,
    ) -> Replaced {
        match &told.event {
            SessionEvent::Steered {
                item: Some(item), ..
            } => Replaced {
                prompt: self
                    .view
                    .queue
                    .iter()
                    .find(|queued| queued.id == *item)
                    .map(|queued| queued.work.clone()),
                ..Replaced::default()
            },
            SessionEvent::ToolCall { call } if call.ended_at.is_some() => Replaced {
                left: self
                    .view
                    .thread(told.origin.as_ref())
                    .and_then(|thread| thread.calls.get(&call.id))
                    .filter(|known| known.call.backgrounded)
                    .map(|known| {
                        if known.call.output == call.output {
                            EndOutput::Receipt
                        } else {
                            EndOutput::Result(final_output)
                        }
                    }),
                ..Replaced::default()
            },
            _ => Replaced::default(),
        }
    }

    fn follow_root(&mut self, event: SessionEvent, replaced: Replaced, cut: bool) {
        if !cut && ends_retry(&event) {
            self.retry_info = None;
        }
        match event {
            SessionEvent::Usage {
                turn,
                totals,
                context_size,
                ..
            } => {
                self.state.token_usage = self.stored_spend.usage;
                self.state.token_usage += counters(&totals);
                self.state.cost = self.stored_spend.cost;
                add_cost(&mut self.state.cost, totals.cost);
                add_cost(&mut self.state.subsidised_list_cost, subsidised(&turn));
                self.bill_chat(MAIN_CHAT, &turn);
                if !cut {
                    self.measure_turn(MAIN_CHAT, &turn, context_size);
                }
            }
            SessionEvent::Subagent { origin, .. } => self.follow_subagent(&origin.child, cut),
            SessionEvent::ToolBody { call, body } => {
                self.chats[MAIN_CHAT].tool_body(&call.0, &body);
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
                    self.follow_call(MAIN_CHAT, None, &call, replaced.left);
                }
            }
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
                item: Some(_),
                text,
                ..
            } => {
                let images = match replaced.prompt {
                    Some(QueuedWork::Prompt { input, .. }) => input.images,
                    _ => Vec::new(),
                };
                let images = images
                    .into_iter()
                    .filter_map(|image| ImageSource::try_from(image).ok())
                    .collect();
                self.on_queue_item_consumed(text, images);
            }
            event => {
                self.measure_compaction(MAIN_CHAT, &event);
                let result = self.chats[MAIN_CHAT].draw(&event);
                self.end_main_turn(result);
            }
        }
    }

    /// Never `cut`: a subagent goes with its turn, which took its chat off
    /// [`App::chat_index`], or is off the turn and has a run of its own.
    fn follow_child(&mut self, origin: &Origin, event: SessionEvent, replaced: Replaced) {
        if let SessionEvent::Usage { turn, .. } = &event {
            // The session's own next `Usage` counts it too.
            self.state.token_usage += counters(turn);
            add_cost(&mut self.state.cost, turn.cost);
            add_cost(&mut self.state.subsidised_list_cost, subsidised(turn));
        }
        let Some(idx) = self.chat_of_subagent(origin) else {
            return;
        };
        if let SessionEvent::ToolBody { call, body } = &event {
            self.chats[idx].tool_body(&call.0, body);
            self.moved_body(Some(&origin.child), call, body);
            return;
        }
        if !self.follows_chat(idx) {
            return;
        }
        match &event {
            SessionEvent::Usage {
                turn, context_size, ..
            } => {
                self.bill_chat(idx, turn);
                self.measure_turn(idx, turn, *context_size);
                let so_far = counters(turn).format_sum_cost(self.chats[idx].cost);
                self.chats[MAIN_CHAT].set_tool_turn_usage(&origin.parent_tool_call.0, so_far);
            }
            SessionEvent::PartBody { call, part, body } => {
                self.sync_parts(Some(&origin.child), &call.0, Some((part, body)));
            }
            SessionEvent::ToolCall { call } => {
                self.follow_call(idx, Some(&origin.child), call, replaced.left);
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

    fn measure_turn(&mut self, idx: usize, turn: &SessionTotals, context_size: Option<u32>) {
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
        if call.ended_at.is_some() {
            self.finish_background_call(idx, child, call, left);
        } else if call.moved_at.is_some() {
            self.badge_early_ending(idx, child, call);
        } else if child.is_none() {
            self.finish_turn_subagent(call);
        }
        self.sync_parts(child, &call.id.0, None);
    }

    fn draw_call(&mut self, idx: usize, child: Option<&SessionId>, call: &ToolCall) {
        let id = &call.id;
        let facts = CallFacts {
            subagent: subagent_of(&self.view, child, id),
            stored: self
                .state
                .session
                .tool_outputs()
                .get(&id.0)
                .map(Arc::as_ref),
        };
        self.chats[idx].tool_call(call, facts);
    }

    /// A moved call's row and its task tab show the same body when the call
    /// streamed one by the time it moved, which left the tab its buf. The tab
    /// of a subagent shows the transcript that the card on the row sums up.
    fn moved_body(&mut self, child: Option<&SessionId>, call: &ToolCallId, body: &ToolBodyPatch) {
        if subagent_of(&self.view, child, call).is_some() {
            return;
        }
        if let Some(tab) = self.tab_of_call(child, &call.0).filter(|&tab| {
            let chat = &self.chats[tab];
            chat.opens_with_tool(&call.0) && chat.live_buf(&call.0).is_some()
        }) {
            self.chats[tab].tool_body(&call.0, body);
        }
    }

    /// The result of a call that stayed on the turn is the verdict on the
    /// subagent it ran.
    fn finish_turn_subagent(&mut self, call: &ToolCall) {
        let Some(&idx) = self.chat_index.get(&call.id.0) else {
            return;
        };
        let (outcome, text) = match call.status {
            ToolStatus::Done => (TaskOutcome::Done, DONE_TEXT),
            ToolStatus::Error | ToolStatus::Cancelled => (TaskOutcome::Error, ERROR_TEXT),
            _ => return,
        };
        self.chats[idx].mark_finished(outcome, text);
    }

    /// What the session says of a subagent: that it opened, more of what it
    /// runs with, or that it closed.
    fn follow_subagent(&mut self, child: &SessionId, cut: bool) {
        let Some(subagent) = self.view.subagents.get(child).cloned() else {
            return;
        };
        let id = subagent.origin.parent_tool_call.0.as_str();
        if self.deleted_tasks.contains(id) {
            return;
        }
        let known = self.chat_of_subagent(&subagent.origin);
        let Some(idx) = known.or_else(|| self.open_subagent(&subagent, cut)) else {
            return;
        };
        if let Some(plugin) = self.moved_with(&subagent) {
            self.adopt_subagent(idx, &plugin);
        }
        if !self.follows_chat(idx) {
            return;
        }
        let chat = &mut self.chats[idx];
        // Its handles come with its first word, see `App::take_handles`.
        if chat.control.is_none() {
            chat.taken_by_subagent(id);
        }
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
        self.end_subagent(idx, subagent.ended.as_ref());
    }

    /// The chat of a subagent whose call has no tab yet. A run that was cut
    /// opens none, unless the subagent is off the turn anyway.
    fn open_subagent(&mut self, subagent: &Subagent, cut: bool) -> Option<usize> {
        let id = subagent.origin.parent_tool_call.0.as_str();
        let is_plugin_session = self.view.is_plugin_session(&subagent.origin.child);
        if cut && !is_plugin_session && self.moved_with(subagent).is_none() {
            return None;
        }
        let mut chat = Chat::new(
            self.state.session.id,
            Some(id),
            subagent.name.clone(),
            self.ui_config.clone(),
            self.lua_event_handle.clone(),
        );
        chat.set_restore_channel(self.restore_event_tx.clone());
        chat.clock = Some(TaskClock::started_at_ms(subagent.started_at));
        let idx = self.chats.len();
        if is_plugin_session {
            chat.plugin = subagent.plugin.as_deref().map(Arc::from);
            // Its first run says so when it starts.
            chat.idle = true;
        } else {
            self.chat_index.insert(id.to_owned(), idx);
        }
        self.chats.push(chat);
        Some(idx)
    }

    /// The plugin a subagent answers to since the call it runs under moved.
    fn moved_with(&self, subagent: &Subagent) -> Option<Arc<str>> {
        let under = [
            Some(&subagent.origin.parent_tool_call),
            subagent.parent_call.as_ref(),
        ];
        let moved = under
            .into_iter()
            .flatten()
            .filter_map(|call| self.view.root.calls.get(call))
            .find(|state| state.call.moved_at.is_some())?;
        Some(match &subagent.plugin {
            Some(plugin) => Arc::from(plugin.as_str()),
            None => tool_owner(&Arc::from(moved.call.tool.as_str())),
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

    /// Its session closed, which carries no verdict: the result of the call it
    /// ran under can still refine it. If Esc already ended the task, its
    /// `Cancelled` stays. A close mid-prompt leaves tools without a result,
    /// and nothing after this would settle them.
    pub(super) fn end_subagent(&mut self, idx: usize, ended: Option<&SubagentEnd>) {
        if ended.is_none() {
            return;
        }
        let chat = &mut self.chats[idx];
        let is_off_the_turn = chat.plugin.is_some();
        if is_off_the_turn {
            chat.cancel_in_progress();
        }
        if chat.is_finished() {
            return;
        }
        chat.mark_finished(TaskOutcome::Unknown, DONE_TEXT);
        if is_off_the_turn {
            self.set_badge_outcome(idx, BackgroundOutcome::Done);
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

    fn end_main_turn(&mut self, result: ChatEventResult) {
        match result {
            ChatEventResult::Done => {
                self.status_bar.clear_flash();
                self.terminalize_turn(MISSING_TOOL_COMPLETION);
                self.chat_index.clear();
                self.status = Status::Idle;
                if let Some(ExitOnDone { background_wait }) = self.exit_on_done {
                    self.exit_request = ExitRequest::Success;
                    self.background_deadline = self
                        .background_deadline
                        .or_else(|| background_wait.map(|wait| Instant::now() + wait));
                }
            }
            ChatEventResult::Error(message) => {
                self.status = Status::error(message.clone());
                self.status_bar.clear_flash();
                self.main_chat().push(DisplayMessage::new(
                    DisplayRole::Error,
                    cap_error_text(&message),
                ));
                self.terminalize_turn(&message);
                self.recoverable_queue = self.queue.text_messages();
                self.queue.clear();
                self.chat_index.clear();
                if self.exits_on_done() {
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
        AgentEvent, DoneReason, Envelope, PartStatus, SharedBuf, SnapshotLine, SubagentInfo,
        TaskEnd, TextOutput, ToolDoneEvent, ToolPart, TurnCompleteEvent,
    };
    use maki_protocol::AskId;
    use maki_providers::{ContentBlock, ImageMediaType, Message};
    use serde_json::json;
    use test_case::test_case;

    use super::super::tasks::TaskStatus;
    use super::super::tests::{
        MOVE_RECEIPT, MOVED_ID, RESEARCH_NAME, SLOW_TOOL, agent_msg, app_with_moved_call,
        app_with_subagent_call, build_rewind_app, cancel_app, done, end_moved_call, end_turn,
        host_asks, moved_call_ended, moved_done, moved_subagent_event, rewind_confirmed,
        rewind_to_second_turn, streaming_app, subagent_info, test_app, tool_start,
    };
    use super::*;
    use crate::app::Msg;
    use crate::app::queue::{QueuedMessage, SubmitOutcome};
    use crate::components::ToolStatus as RowStatus;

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
    const ASK: &str = "ask-1";
    const RECEIPT_STATE: &str = "still running";
    const FINAL_STATE: &str = "usage and notes";
    const RESULT_NOTE: &str = "3 lines";
    const PART: &str = "1";
    const IMAGE_DATA: &str = "dGVzdA==";
    const TURN_COST: f64 = 0.25;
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

    /// The fold counts from zero, on top of what the session file says. The
    /// session's own total counts a subagent's turn too, which must not count
    /// twice.
    #[test]
    fn a_resumed_session_goes_on_from_what_it_spent() {
        let mut app = streaming_app();
        app.state.token_usage = STORED;
        app.state.cost = Some(STORED_COST);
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

    /// The stream outlives a session swap, and so does what the session before
    /// this one runs in the background.
    #[test]
    fn the_session_swapped_out_says_nothing_here() {
        let (mut app, _buf) = app_with_moved_call();
        let old = app.run_id;
        app.reset_session();
        app.run_id += 1;
        app.runs_from = app.run_id;

        for event in [text(STALE_TEXT), turn()] {
            from_run(&mut app, old, event);
        }
        end_moved_call(&mut app, MOVED_ID, TaskEnd::Finished, Some(FINAL_OUTPUT));

        assert_eq!(app.chats.len(), 1);
        assert!(rows(&app.chats[MAIN_CHAT]).is_empty());
        assert_eq!(app.state.cost, None);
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
    #[test_case(Some((TaskEnd::Lost, TaskStatus::Error, BackgroundOutcome::Error)) ; "moved_and_lost")]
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
    /// one drawn after the move never gets there.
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
        let copied = drawn_before.then_some(BODY);
        assert_eq!(row_of(&app, tab, MOVED_ID).body.as_deref(), copied);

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
}
