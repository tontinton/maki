//! What the host says of the session. [`App::view`] folds all of it, and an event only says
//! what of that to put on screen anew: a call, a subagent, the folder, the plan. A tab that
//! opens, or that missed some, puts all of it there by the same functions, see [`App::resync`].
//!
//! Only of the moment, drawn from the event and gone with the next [`App::resync`], as no fold
//! has it:
//! - a reply as it streams in. Its text is in the fold, the typing is not, and a run that fails
//!   leaves half a reply on the screen that heard it,
//! - how far the prompt is read, and the countdown to a retry,
//! - the rows of what a plugin did to the run, of notices and compactions, and of what the
//!   user stopped,
//! - what a turn spent, on the row of its last call,
//! - each flash and notification, and who was behind a change.
//!
//! Rows own what they show, since the fold lets go of settled calls that are still on screen.
//! It is never read while painting.

use std::slice;
use std::time::{Duration, Instant};

use maki_protocol::{
    CommittedMessage, EndReason, ModelProvider, Origin, ProviderState, QueueItemId, Sequenced,
    SessionEvent, SessionTotals, Subagent, SubscriptionId,
};
use maki_providers::TokenUsage;

use super::calls::{EndOutput, is_open};
use super::mode::as_told;
use super::session::{cut_calls, messages_of};
use super::shell::show_again;
use super::{App, ExitOnDone, MAIN_CHAT, MISSING_TOOL_COMPLETION, PendingRewind};
use crate::agent::QueuedMessage;
use crate::chat::ChatEventResult;
use crate::components::question_form::one_line;
use crate::components::usage_modal::billed;
use crate::components::{ExitRequest, RetryInfo, Status};

fn usage_of(turn: &SessionTotals) -> String {
    TokenUsage::from(billed(turn)).format(turn.cost)
}

/// What the main chat spent of the session's `total`, given what each subagent did.
fn own_cost(total: Option<f64>, theirs: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let theirs: f64 = theirs.flatten().sum();
    total.map(|total| (total - theirs).max(0.0))
}

/// The fold drops all of `transcript` but the first `keep`, and the rewind on its
/// way is why, or takes them too.
pub(super) fn note_cut(
    asked: &mut Option<PendingRewind>,
    transcript: &[CommittedMessage],
    keep: usize,
) {
    if let Some(asked) = asked {
        asked.cut.extend(cut_calls(messages_of(transcript), keep));
    }
}

/// Only a cut sends no messages.
pub(super) fn is_cut(told: &Sequenced) -> bool {
    let SessionEvent::HistoryReset { messages, .. } = &told.event else {
        return false;
    };
    told.origin.is_none() && messages.is_empty()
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
    /// One event of the session.
    ///
    /// What a run the tab stopped following still says, after Esc or a rewind,
    /// is `cut`. It folds, but draws only what outlives the run: its spend, and
    /// the calls and subagents it moved to the background.
    pub(crate) fn follow(&mut self, told: Sequenced) {
        if let SessionEvent::Btw { id, update } = told.event {
            if self.queue.tab.is_own(told.by.as_ref()) {
                self.hear_btw(id, update);
            }
            return;
        }
        let is_root = told.origin.is_none();
        if let SessionEvent::RunStarted { cause, .. } = &told.event
            && is_root
        {
            self.enter_run(cause.items());
        }
        let cut = self.root_cut;
        if is_root && !cut {
            self.notifications.follow(&told.event);
        }
        if let SessionEvent::Models(list) = &told.event {
            self.warn_of_offline(&list.providers);
        }
        let left = self.about_to_replace(&told);
        let note = self.queue.tab.note_of(&told, &self.view);
        self.view.apply(&told);
        self.queue.tab.hear(&told, &self.view);
        #[cfg(test)]
        self.refresh();
        match &told.event {
            SessionEvent::Ask { id, .. } => {
                self.show_logins(|ask, _| ask == id);
                self.follow_asks(|ask| ask == id);
            }
            SessionEvent::AskResolved { id, resolver } => {
                self.ask_resolved(id, resolver, told.by.as_ref());
            }
            _ => {}
        }
        let Sequenced {
            origin, event, by, ..
        } = told;
        match origin {
            None => self.follow_root(event, by.as_ref(), left, cut),
            Some(origin) => self.follow_child(&origin, event, left),
        }
        if let Some(note) = note {
            self.flash(note);
        }
    }

    /// The tab shows the host's settings under its own changes that the host has not shown
    /// yet.
    pub(crate) fn follow_config(&mut self) {
        let shown = self.queue.tab.shown_config();
        if shown != self.state.config {
            self.show_config(&shown);
        }
    }

    /// Whether `told` is the cut of a rewind that the tab asked for.
    pub(crate) fn is_own_cut(&self, told: &Sequenced) -> bool {
        is_cut(told) && self.queue.tab.is_own(told.by.as_ref())
    }

    /// Each of `providers` that was not offline as the host told last.
    fn warn_of_offline(&mut self, providers: &[ModelProvider]) {
        let known = &self.view.models.providers;
        let news = providers.iter().filter(|told| !known.contains(told));
        let mut reasons = news.filter_map(|told| match &told.state {
            ProviderState::Offline { reason } => Some(one_line(reason)),
            ProviderState::Live | ProviderState::NoKey => None,
        });
        if let Some(reason) = reasons.next_back() {
            self.flash(reason);
        }
    }

    /// The host can know more of the model the tab shows by now too, like its window.
    pub(super) fn show_models(&mut self) {
        self.model_picker.show(&self.view.models);
        let model = as_told(self.state.catalog_model().clone(), &self.view);
        self.state.update_model(&model);
    }

    /// Reads what an event does not say itself before the fold replaces it: what the call
    /// that ends here left.
    fn about_to_replace(&mut self, told: &Sequenced) -> Option<EndOutput> {
        match &told.event {
            SessionEvent::ToolCall { call } => {
                let thread = self.view.thread(told.origin.as_ref());
                let known = thread.and_then(|thread| thread.calls.get(&call.id));
                return EndOutput::of(known, call);
            }
            SessionEvent::HistoryReset { keep_through, .. } if is_cut(told) => {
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

    /// The main chat shows what is left of the total, since each subagent has a chat that
    /// shows its own.
    pub(super) fn show_spend(&mut self) {
        let spent = self.spent();
        let children = self.view.children.values();
        let theirs: Vec<_> = children.map(|child| billed(&child.totals)).collect();
        let costs = theirs.iter().map(|theirs| theirs.cost);
        let cost = own_cost(spent.cost, costs);
        let listed = theirs.iter().map(|theirs| theirs.subsidised_list_cost);
        let list_cost = own_cost(spent.subsidised_list_cost, listed);
        let main = self.main_chat();
        main.cost = cost;
        main.list_cost = list_cost;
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
            SessionEvent::Cwd { .. } => self.show_folder(),
            SessionEvent::Models(_) => self.show_models(),
            // Plan mode names the file too.
            SessionEvent::PlanFile { .. } => self.follow_plan_file(),
            SessionEvent::Config { .. } => {
                self.follow_plan_file();
                self.follow_config();
            }
            SessionEvent::PlanOffer { .. } => self.follow_plan_offer(),
            SessionEvent::ItemDropped { item, .. } => {
                self.queue.settled(slice::from_ref(&item));
                self.settle_status();
            }
            SessionEvent::Usage { turn, .. } => {
                self.show_context();
                // A cut tells what it left with a turn that spent nothing, which no row quotes.
                if !cut && turn != SessionTotals::default() {
                    self.main_chat().set_pending_turn_usage(usage_of(&turn));
                }
            }
            SessionEvent::Subagent(Subagent { origin, ended, .. }) => {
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
            SessionEvent::ToolMovable { call, .. } if !cut => {
                self.draw_call(MAIN_CHAT, None, &call);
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
            SessionEvent::Spend { .. } => self.show_spend(),
            SessionEvent::Mcp { .. } => self.mcp_picker.show(&self.view),
            SessionEvent::Commands { .. } => self.offer_commands(),
            SessionEvent::PermissionRules(rules) => self.permissions_picker.show(&rules),
            SessionEvent::Ui(event) => self.follow_ui(&event),
            SessionEvent::TaskForgotten { call, part } => {
                self.drop_forgotten(&call, part.as_deref());
            }
            SessionEvent::Shell { id, update } => self.follow_shell(&id, &update),
            SessionEvent::HistoryReset { ref messages, .. } if messages.is_empty() => {
                if self.queue.tab.is_own(by) {
                    self.rewound();
                } else {
                    let badges = self.chats[MAIN_CHAT].background_badges();
                    self.redraw_cut(badges);
                }
            }
            // The answer to a client's command, which for the tab is to its rewind.
            SessionEvent::Notice { text } if by.is_some() => {
                if self.queue.tab.is_own(by) {
                    self.rewind_skipped(text);
                }
            }
            SessionEvent::RunEnded { ref run, .. } => {
                let mut newest_first = self.view.root.runs.iter().rev();
                if let Some(record) = newest_first.find(|record| record.run == *run) {
                    self.queue.settled(record.cause.items());
                }
                if !cut {
                    self.end_turn(&event);
                }
            }
            SessionEvent::SessionEnded { ref reason, .. } => {
                self.is_deleted = *reason == EndReason::Deleted;
                self.remake_host_windows();
                if !cut {
                    self.end_turn(&event);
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
                // It failed all that was at work, and no command of the user is part of a run.
                let shells = self.view.shells.iter();
                for shell in shells.filter(|shell| shell.ended.is_none()) {
                    show_again(&mut self.chats[MAIN_CHAT], shell);
                }
            }
            SessionEvent::Steered {
                item: Some(item), ..
            } => self.run_takes(slice::from_ref(&item)),
            SessionEvent::RunStarted { ref cause, .. } => {
                let items = cause.items();
                self.hold_back_prompts(items);
                self.run_began();
                if !self.queue.has_any(items) {
                    self.yield_plan_to_run();
                }
                self.run_takes(items);
                self.main_chat().draw(&event);
            }
            SessionEvent::MessageCommitted(ref committed) => {
                self.show_prompt(committed);
                self.main_chat().draw(&event);
            }
            SessionEvent::Compaction { .. } => {
                self.show_context();
                self.main_chat().draw(&event);
            }
            event => {
                self.main_chat().draw(&event);
            }
        }
    }

    /// The bubble of a prompt that only its message told of.
    fn show_prompt(&mut self, committed: &CommittedMessage) {
        let item = QueueItemId(committed.id.0.clone());
        let run = self.open_run();
        if run.is_some_and(|run| run.cause.items().contains(&item))
            && let Some(text) = committed.message.user_text()
            && let Some(QueuedMessage { text, images }) = self.queue.draw_committed(&item, text)
        {
            self.main_chat().show_user_message(text, images);
        }
    }

    fn end_turn(&mut self, end: &SessionEvent) {
        let is_over = matches!(end, SessionEvent::SessionEnded { .. });
        let result = self.main_chat().draw(end);
        self.end_main_turn(result, is_over);
    }

    /// Never `cut`: a subagent goes with its turn, which took its chat off
    /// [`App::chat_index`], or is off the turn and has a run of its own.
    fn follow_child(&mut self, origin: &Origin, event: SessionEvent, left: Option<EndOutput>) {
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
                self.head_call(idx, Some(&origin.child), &call.id);
            }
            return;
        }
        match &event {
            SessionEvent::Usage { turn, .. } => {
                self.show_subagent(idx, &origin.child);
                self.chats[idx].set_pending_turn_usage(usage_of(turn));
            }
            SessionEvent::Inbox { .. } => self.show_inbox(idx, &origin.child),
            SessionEvent::ToolMovable { call, .. } => {
                self.draw_call(idx, Some(&origin.child), call);
            }
            SessionEvent::PartBody { call, part, body } => {
                self.sync_parts(Some(&origin.child), &call.0, Some((part, body)));
            }
            SessionEvent::ToolCall { call } => {
                self.follow_call(idx, Some(&origin.child), call, left);
            }
            event => {
                let is_turning = matches!(
                    event,
                    SessionEvent::RunStarted { .. } | SessionEvent::RunEnded { .. }
                );
                if is_turning {
                    self.show_subagent(idx, &origin.child);
                }
                let result = self.chats[idx].draw(event);
                if self.chats[idx].plugin.is_some() {
                    self.end_plugin_prompt(idx, result);
                }
            }
        }
    }

    /// How full the context is, as the host measured it last.
    pub(super) fn show_context(&mut self) {
        let context = self.view.context.as_ref();
        match context.and_then(|context| context.size) {
            Some(size) => self.set_context_size(size),
            None => self.take_told_window(),
        }
    }

    pub(super) fn show_folder(&mut self) {
        if let Some(cwd) = &self.view.cwd {
            self.state.cwd.clone_from(cwd);
        }
    }

    /// Of the session itself, whose size is the one stored in its meta.
    pub(super) fn set_context_size(&mut self, size: u32) {
        self.chats[MAIN_CHAT].context_size = size;
        self.state.context_size = size;
        self.take_told_window();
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
                    self.show_failure(chat_idx, message);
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
                let named = self.name_login_host(message.clone());
                self.status = Status::error(named.clone());
                self.status_bar.clear_flash();
                self.show_failure(MAIN_CHAT, message);
                self.terminalize_turn(&named);
                if is_over {
                    self.recoverable_queue = self.queue.recover(&self.view);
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
    use std::sync::Arc;

    use maki_agent::{
        ANNOTATION_SEP, AgentEvent, BufferSnapshot, DoneReason, Envelope, PartStatus, RunOrigin,
        RunTotals, SharedBuf, SnapshotLine, SubagentInfo, TaskEnd, TextOutput, ToolDoneEvent,
        ToolOutput, ToolPart, TurnCompleteEvent, tool_results,
    };
    use maki_protocol::{
        AskId, CommittedMessage, Failure, FailureKind, MessageId, PlanOffer, RunCause, RunId,
        RunOutcome, Seq, SessionId, SessionView, SpentOn, SubagentEnd, SubagentStatus,
    };
    use maki_providers::{ContentBlock, ImageMediaType, ImageSource, Message, Role};
    use maki_server::testing::{LiveBody, body_edit, body_runner};
    use proptest::collection::vec;
    use proptest::prop_assert_eq;
    use serde_json::json;
    use test_case::test_case;

    use super::super::tasks::TaskStatus;
    use super::super::tests::alone::{TabProjection, project, projection};
    use super::super::tests::{
        MONITOR_ID, MOVE_RECEIPT, MOVED_ID, RESEARCH_NAME, SLOW_TOOL, agent_msg,
        app_with_moved_call, app_with_plugin_task, app_with_subagent_call, build_rewind_app,
        cancel_app, done, end_moved_call, end_turn, host_asks, moved_call_ended, moved_done,
        moved_subagent_event, plugin_event, rendered, rewind_confirmed, rewind_to_second_turn,
        streaming_app, subagent_info, test_app, tool_start,
    };
    use super::*;
    use crate::agent::HostUpdate;
    use crate::app::Msg;
    use crate::app::queue::QueuedMessage;
    use crate::chat::Chat;
    use crate::components::tool_display::format_timestamp;
    use crate::components::{
        BackgroundOutcome, DisplayMessage, DisplayRole, ToolStatus as RowStatus,
    };
    use jiff::Timestamp;

    const PROMPT: &str = "run the build";
    const STEERED: &str = "and the tests";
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
    const RESULT_NOTE: &str = "3 lines";
    const PART: &str = "1";
    const IMAGE_DATA: &str = "dGVzdA==";
    const TURN_COST: f64 = 0.25;
    const LIST_COST: f64 = 0.75;
    const COMPACTED_TO: u32 = 7;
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
    const PLAN: &str = "/state/plans/calm-red-fox.md";
    const CALLED_AT_MS: u64 = 1_700_003_600_000;
    const CUT_RUN_SHOWN: &str = "a run the tab stopped following still draws";

    /// The agent counts its runs.
    const FIRST_RUN: u64 = 1;
    const NEXT_RUN: u64 = 2;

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
            run_id: FIRST_RUN,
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

    fn submit(app: &mut App, text: &str) {
        app.submit_prompt(QueuedMessage {
            text: text.into(),
            images: Vec::new(),
        });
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
        submit(&mut app, PROMPT);
        if started {
            from_run(&mut app, FIRST_RUN, text(STALE_TEXT));
        }
        cancel_app(&mut app);
        let drawn = rows(&app.chats[MAIN_CHAT]);
        for event in [text(STALE_TEXT), tool_start(CALL, SLOW_TOOL), done()] {
            from_run(&mut app, FIRST_RUN, event);
        }
        app.main_chat().flush();
        assert_eq!(rows(&app.chats[MAIN_CHAT]), drawn, "{CUT_RUN_SHOWN}");
        assert_eq!(app.status, Status::Idle);

        submit(&mut app, NEXT_PROMPT);
        from_run(&mut app, FIRST_RUN, done());
        assert_eq!(app.status, Status::Streaming, "{CUT_RUN_SHOWN}");
        from_run(&mut app, NEXT_RUN, text(REPLY));
        from_run(&mut app, NEXT_RUN, done());

        let shown = rows(&app.chats[MAIN_CHAT]);
        assert_eq!(shown[drawn.len()..], [NEXT_PROMPT, REPLY]);
        assert_eq!(app.status, Status::Idle);
    }

    fn noticed() -> AgentEvent {
        AgentEvent::Notice {
            text: PROMPT.into(),
        }
    }

    fn thought_delta() -> AgentEvent {
        AgentEvent::ThinkingDelta {
            text: STALE_TEXT.into(),
        }
    }

    /// The next attempt says the reply from its start. What came in between stays, and so does
    /// the reply before.
    #[test_case(vec![text(STALE_TEXT)], &[] ; "as_it_streams")]
    #[test_case(vec![text(STALE_TEXT), noticed(), text(STALE_TEXT)], &[PROMPT] ; "around_a_notice")]
    #[test_case(vec![thought_delta(), text(STALE_TEXT)], &[] ; "behind_a_thought")]
    #[test_case(vec![text(NEXT_PROMPT), committed(Role::Assistant, vec![said(NEXT_PROMPT)]), noticed(), text(STALE_TEXT)], &[NEXT_PROMPT, PROMPT] ; "behind_another_reply")]
    fn a_retry_takes_back_the_half_reply(ahead: Vec<AgentEvent>, left: &[&str]) {
        let mut app = streaming_app();
        for event in ahead {
            from_run(&mut app, FIRST_RUN, event);
        }
        let retry = AgentEvent::Retry {
            attempt: 1,
            message: OVERLOADED.into(),
            delay_ms: 0,
        };
        from_run(&mut app, FIRST_RUN, retry);
        assert!(app.retry_info.is_some());

        from_run(&mut app, FIRST_RUN, text(REPLY));
        assert!(app.retry_info.is_none(), "the run got past the failure");
        from_run(&mut app, FIRST_RUN, done());
        assert_eq!(rows(&app.chats[MAIN_CHAT]), [left, &[REPLY]].concat());
    }

    /// The cut run is still talking when the tab rebuilds what is left.
    #[test]
    fn a_run_cut_by_a_rewind_revives_no_row() {
        let mut app = build_rewind_app();
        submit(&mut app, PROMPT);
        from_run(&mut app, FIRST_RUN, tool_start(CALL, SLOW_TOOL));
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
            from_run(&mut app, FIRST_RUN, event);
        }
        app.main_chat().flush();
        assert_eq!(rows(&app.chats[MAIN_CHAT]), left, "{CUT_RUN_SHOWN}");

        submit(&mut app, NEXT_PROMPT);
        from_run(&mut app, NEXT_RUN, text(REPLY));
        from_run(&mut app, NEXT_RUN, done());
        let shown = rows(&app.chats[MAIN_CHAT]);
        assert_eq!(shown[left.len()..], [NEXT_PROMPT, REPLY]);
    }

    /// The provider billed the turn all the same, and the next run goes on with what it left.
    #[test]
    fn a_cut_run_still_bills_its_turn() {
        let mut app = streaming_app();
        cancel_app(&mut app);
        from_run(&mut app, FIRST_RUN, turn());

        assert_eq!(app.spent(), TURN.billed(Some(TURN_COST)));
        assert_eq!(app.session().usage_by_spec()[MODEL].input, TURN.input);
        assert_eq!(u64::from(app.state.context_size), TURN.context_tokens());
    }

    /// The session's own total counts a subagent's turn too, which must not count
    /// twice.
    #[test]
    fn a_resumed_session_goes_on_from_what_it_spent() {
        let mut app = streaming_app();
        let stored = STORED.billed(Some(STORED_COST));
        let session = app.session_mut();
        session.add_model_usage(MODEL, "", stored);
        app.refresh();
        app.open_alone();
        from_run(&mut app, FIRST_RUN, tool_start(CALL, SLOW_TOOL));

        from_subagent(&mut app, CALL, turn());
        assert_eq!(app.spent().cost, Some(STORED_COST + TURN_COST));
        from_run(&mut app, FIRST_RUN, turn());

        let spent = app.spent();
        assert_eq!(spent.cost, Some(STORED_COST + 2.0 * TURN_COST));
        assert_eq!(spent.input, STORED.input + 2 * TURN.input);
        assert_eq!(spent.output, STORED.output + 2 * TURN.output);
    }

    #[test]
    fn a_tab_that_missed_turns_shows_all_they_cost() {
        let mut app = streaming_app();
        let missed = TURN.billed_with_subsidised_list_cost(Some(TURN_COST), Some(LIST_COST));
        let spent = SessionTotals {
            usage: TURN.into(),
            cost: missed.cost,
            list_cost: missed.subsidised_list_cost,
        };
        let view = SessionView {
            spend: vec![SpentOn {
                model: MODEL.into(),
                spent,
            }],
            ..SessionView::default()
        };

        app.resync(Box::new(view));

        assert_eq!(app.spent(), missed);
        assert_eq!(app.chats[MAIN_CHAT].cost, Some(TURN_COST));
        assert_eq!(app.chats[MAIN_CHAT].list_cost, Some(LIST_COST));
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
        from_run(&mut app, FIRST_RUN, moved_done(CALL));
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

        let stored = &app.session().tool_outputs()[MOVED_ID];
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
                view.apply(&told);
            }
        }

        app.resync(view);

        let stored = &app.session().tool_outputs()[MOVED_ID];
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
        from_run(&mut app, FIRST_RUN, tool_start(MOVED_ID, SLOW_TOOL));
        from_run(&mut app, FIRST_RUN, late_parts());
        from_run(&mut app, FIRST_RUN, moved_done(MOVED_ID));
        end_moved_call(&mut app, MOVED_ID, TaskEnd::Lost, None);
        from_run(&mut app, FIRST_RUN, late_parts());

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
            run_id: FIRST_RUN,
        }
    }

    /// Esc sweeps the subagents of the turn before the receipt of their batch
    /// lands. The receipt takes back what Esc said of them, and one that
    /// closed in between ends rather than spin forever.
    #[test_case(false, TaskStatus::Working ; "still_running")]
    #[test_case(true, TaskStatus::Done ; "closed_in_between")]
    fn a_batch_moved_as_esc_hit_keeps_its_subagents(closed: bool, status: TaskStatus) {
        let mut app = streaming_app();
        from_run(&mut app, FIRST_RUN, tool_start(MOVED_ID, SLOW_TOOL));
        app.update(Msg::Agent(Box::new(nested(text(STALE_TEXT)))));
        cancel_app(&mut app);
        if closed {
            app.update(Msg::Agent(Box::new(nested(AgentEvent::StreamClosed))));
        }
        from_run(&mut app, FIRST_RUN, moved_done(MOVED_ID));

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
        from_run(&mut app, FIRST_RUN, tool_start(MOVED_ID, SLOW_TOOL));
        app.update(Msg::Agent(Box::new(nested(text(STALE_TEXT)))));
        from_run(&mut app, FIRST_RUN, moved_done(MOVED_ID));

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
        from_run(&mut app, FIRST_RUN, tool_start(MOVED_ID, SLOW_TOOL));
        for event in events {
            from_run(&mut app, FIRST_RUN, event);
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
        from_run(&mut app, FIRST_RUN, tool_start(CALL, SLOW_TOOL));
        app.update(Msg::Agent(Box::new(Envelope {
            event: text(REPLY),
            subagent: Some(SubagentInfo {
                model: Some(MODEL.into()),
                ..subagent_info(CALL, RESEARCH_NAME)
            }),
            run_id: FIRST_RUN,
        })));
        let output = ToolOutput::Plain(FINAL_OUTPUT.into());
        let done = ToolDoneEvent {
            annotation: Some(RESULT_NOTE.into()),
            ..ToolDoneEvent::new(CALL.into(), SLOW_TOOL.into(), output, false)
        };
        from_run(&mut app, FIRST_RUN, AgentEvent::ToolDone(Box::new(done)));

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
        from_run(&mut app, FIRST_RUN, tool_start(MOVED_ID, SLOW_TOOL));
        from_run(&mut app, FIRST_RUN, moved_done(MOVED_ID));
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
        from_run(&mut app, FIRST_RUN, read);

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
            ]
            .into(),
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

    /// The end of a subagent, or of a run that Esc cut, is none to notify of.
    #[test]
    fn only_the_followed_run_has_an_end_to_tell() {
        let mut app = app_with_subagent_call(CALL);
        let hear = |app: &mut App, run_id, subagent: Option<SubagentInfo>| {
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
            app.hear(envelope);
            app.notifications.waiting_for_drain()
        };
        let subagent = subagent_info(CALL, RESEARCH_NAME);
        assert!(!hear(&mut app, FIRST_RUN, Some(subagent)));
        cancel_app(&mut app);
        assert!(!hear(&mut app, FIRST_RUN, None));
        assert!(hear(&mut app, NEXT_RUN, None));
    }

    /// Once its run ends, only another run brings a session of a plugin back. A woken run opens
    /// with no prompt, and what trails a run says nothing of the next.
    #[test_case(text(REPLY), TaskStatus::Working ; "a_run_streams")]
    #[test_case(AgentEvent::ObservationLine { text: REPLY.into(), detail: None, markdown: false, end: None }, TaskStatus::Working ; "a_woken_run_lands_its_notice")]
    #[test_case(AgentEvent::SubagentHistory { tool_use_id: MONITOR_ID.into(), messages: Vec::new() }, TaskStatus::Idle ; "transcript_trails_the_run")]
    #[test_case(moved_call_ended(CALL, TaskEnd::Finished, None), TaskStatus::Idle ; "a_call_it_moved_ends")]
    #[test_case(AgentEvent::ToolParts { id: CALL.into(), parts: Vec::new() }, TaskStatus::Idle ; "a_call_it_moved_reports_parts")]
    #[test_case(AgentEvent::ToolMovable { id: CALL.into(), movable: false }, TaskStatus::Idle ; "a_call_tells_if_it_can_move")]
    fn only_a_run_event_brings_an_idle_task_back(event: AgentEvent, status: TaskStatus) {
        let mut app = app_with_plugin_task();
        plugin_event(&mut app, failed());
        assert_eq!(app.chats[1].task_status(), TaskStatus::Idle);

        plugin_event(&mut app, event);

        assert_eq!(app.chats[1].task_status(), status);
    }

    #[test]
    fn the_tab_of_a_subagent_says_how_full_its_context_is() {
        let mut app = app_with_subagent_call(CALL);
        from_subagent(&mut app, CALL, turn());
        assert_eq!(u64::from(app.chats[1].context_size), TURN.context_tokens());

        from_subagent(
            &mut app,
            CALL,
            AgentEvent::CompactionDone {
                context_size_before: 0,
                context_size_after: COMPACTED_TO,
                context_window: 0,
                summary: REPLY.into(),
                duration_ms: 0,
                plugin: None,
            },
        );

        assert_eq!(app.chats[1].context_size, COMPACTED_TO);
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
        let told: Vec<Vec<Sequenced>> = envelopes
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
                app.follow_alone(told);
            }
        }
        app.refresh();
    }

    fn of_run(event: AgentEvent) -> Envelope {
        Envelope {
            event,
            subagent: None,
            run_id: FIRST_RUN,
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
    fn a_subagents_chat_takes_messages_and_shows_bodies(ahead: Ahead) {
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
        assert_eq!(row_of(&app, idx, NESTED_ID).body.as_deref(), Some(BODY));
    }

    /// The tab goes on with the body its row had.
    #[test_case(Ahead::Nobody ; "in_step")]
    #[test_case(Ahead::Host ; "the_host_ahead")]
    fn a_moved_call_keeps_its_body(ahead: Ahead) {
        let mut app = streaming_app();
        let (live, _buf) = live_buf(MOVED_ID);
        let ended = moved_call_ended(MOVED_ID, TaskEnd::Finished, Some(FINAL_OUTPUT));
        let events = [
            tool_start(MOVED_ID, SLOW_TOOL),
            live,
            moved_done(MOVED_ID),
            ended,
        ];

        feed(&mut app, &events.map(of_run), ahead);

        let tab = app.tab_of_call(None, MOVED_ID).unwrap();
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
                app.follow(event);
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

    /// Esc hit as the batch moved. Its subagent runs on, and its transcript has to reach the
    /// session file.
    #[test_case(Ahead::Nobody ; "in_step")]
    #[test_case(Ahead::Host ; "the_host_ahead")]
    fn work_moved_as_esc_hit_is_recorded(ahead: Ahead) {
        let mut app = streaming_app();
        from_run(&mut app, FIRST_RUN, tool_start(MOVED_ID, SLOW_TOOL));
        cancel_app(&mut app);
        app.alone_mut().is_cut = true;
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

        let session = app.session();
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
                app.follow(told);
            }
        }
        submit(&mut app, NEXT_PROMPT);
        for event in [text(STALE_TEXT), AgentEvent::StreamClosed] {
            for told in project(&mut projection, of_subagent(CALL, event)) {
                app.follow(told);
            }
        }

        assert_eq!(app.chats.len(), 1);
    }

    fn committed(role: Role, content: Vec<ContentBlock>) -> AgentEvent {
        AgentEvent::HistoryAppended {
            message: Box::new(Message {
                role,
                content: content.into(),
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
        context_size: u32,
        cost: Option<f64>,
        unread: Vec<String>,
        rows: Vec<DrawnRow>,
    }

    /// All of a row but for its clock and what a turn spent, which no fold has.
    #[derive(Debug, PartialEq)]
    struct DrawnRow {
        role: DisplayRole,
        text: String,
        note: Option<String>,
        body: Option<String>,
        images: usize,
        spent: Option<String>,
        movable: bool,
        badge: Option<Option<BackgroundOutcome>>,
    }

    /// What a turn spent is on its last row only as it ends.
    fn is_of_subagent(row: &DisplayMessage) -> bool {
        matches!(&row.role, DisplayRole::Tool(tool) if tool.id == TASK)
    }

    fn drawn(app: &mut App) -> Vec<Drawn> {
        for chat in &mut app.chats {
            chat.flush();
        }
        let row = |row: &DisplayMessage| DrawnRow {
            role: row.role.clone(),
            text: row.text.clone(),
            note: row.annotation.clone(),
            body: row.render_snapshot.as_ref().map(BufferSnapshot::text),
            images: row.images.len()
                + row
                    .tool_output
                    .iter()
                    .map(|it| it.images().len())
                    .sum::<usize>(),
            spent: row.turn_usage.clone().filter(|_| is_of_subagent(row)),
            movable: row.movable,
            badge: row.background.as_ref().map(|badge| badge.outcome),
        };
        app.chats
            .iter()
            .map(|chat| Drawn {
                name: chat.name.clone(),
                status: chat.task_status(),
                context_size: chat.context_size,
                cost: chat.cost,
                unread: chat.unread().map(|it| it.text.clone()).collect(),
                rows: (0..chat.message_count())
                    .filter_map(|index| chat.message_at(index))
                    .map(row)
                    .collect(),
            })
            .collect()
    }

    /// Calls that end, move and open a subagent, in the middle of a reply.
    fn calls_of_each_kind() -> Vec<Envelope> {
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
        let movable = AgentEvent::ToolMovable {
            id: CALL.into(),
            movable: true,
        };
        let envelopes = [
            of_run(text(REPLY)),
            of_run(tool_start(CALL, SLOW_TOOL)),
            of_run(movable),
            of_run(tool_start(MOVED_ID, SLOW_TOOL)),
            of_run(tool_start(TASK, SLOW_TOOL)),
            of_run(committed(Role::Assistant, calls)),
            of_run(live),
            of_run(moved_live),
            of_subagent(TASK, committed(Role::User, vec![said(NEXT_PROMPT)])),
            of_subagent(TASK, text(FINAL_OUTPUT)),
            of_subagent(TASK, turn()),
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
        envelopes.into()
    }

    /// A task, a movable call and one that prints, all still at work.
    fn work_goes_on() -> Vec<Envelope> {
        calls_of_each_kind().into_iter().take(12).collect()
    }

    /// The images are in the message that has the result, and not in what the call left.
    fn an_image_is_read() -> Vec<Envelope> {
        let image = ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA));
        let mut output = TextOutput::from(FINAL_OUTPUT.to_owned());
        output.images = vec![image];
        let read = ToolDoneEvent::new(
            CALL.into(),
            SLOW_TOOL.into(),
            ToolOutput::Plain(output),
            false,
        );
        let results = tool_results(vec![read.clone()]);
        let call = ContentBlock::tool_use(CALL, SLOW_TOOL, json!({}));
        let events = [
            tool_start(CALL, SLOW_TOOL),
            committed(Role::Assistant, vec![call]),
            AgentEvent::ToolDone(Box::new(read)),
            AgentEvent::HistoryAppended {
                message: Box::new(results),
            },
        ];
        events.map(of_run).into()
    }

    /// The reply thinks again between two texts.
    fn a_reply_thinks_twice() -> Vec<Envelope> {
        let thought = |text: &str| ContentBlock::Thinking {
            thinking: text.into(),
            signature: None,
            reasoning_id: None,
            progress_update: false,
        };
        let reply = vec![said(REPLY), thought(STALE_TEXT), said(FINAL_OUTPUT)];
        let events = [
            text(REPLY),
            thought_delta(),
            text(FINAL_OUTPUT),
            committed(Role::Assistant, reply),
        ];
        events.map(of_run).into()
    }

    /// The first attempt got as far as to name a call.
    fn a_call_is_retried() -> Vec<Envelope> {
        let pending = |id: &str| AgentEvent::ToolPending {
            id: id.into(),
            name: SLOW_TOOL.into(),
        };
        let retry = AgentEvent::Retry {
            attempt: 1,
            message: OVERLOADED.into(),
            delay_ms: 0,
        };
        let events = [
            pending(CALL),
            retry,
            pending(NESTED_ID),
            tool_start(NESTED_ID, SLOW_TOOL),
        ];
        events.map(of_run).into()
    }

    fn of_plugin(event: AgentEvent) -> Envelope {
        Envelope {
            event,
            subagent: Some(SubagentInfo {
                prompt: Some(NEXT_PROMPT.into()),
                ..subagent_info(TASK, RESEARCH_NAME)
            }),
            run_id: 0,
        }
    }

    /// A plugin has its session at work.
    fn a_plugins_session_works() -> Vec<Envelope> {
        vec![
            of_plugin(AgentEvent::SubagentOpened),
            of_plugin(committed(Role::User, vec![said(NEXT_PROMPT)])),
            of_plugin(text(REPLY)),
        ]
    }

    /// It waits for the next prompt.
    fn a_plugins_session_waits() -> Vec<Envelope> {
        let mut told = a_plugins_session_works();
        told.push(of_plugin(committed(Role::Assistant, vec![said(REPLY)])));
        told.push(of_plugin(done()));
        told
    }

    fn failed() -> AgentEvent {
        AgentEvent::Error {
            message: OVERLOADED.into(),
            auth: false,
            totals: RunTotals::default(),
        }
    }

    fn a_plugins_session_fails() -> Vec<Envelope> {
        let mut told = a_plugins_session_works();
        told.push(of_plugin(committed(Role::Assistant, vec![said(REPLY)])));
        told.push(of_plugin(failed()));
        told
    }

    fn the_run_fails() -> Vec<Envelope> {
        vec![of_run(failed())]
    }

    /// Has the run that `told` begins with answer `item`, whose message comes right behind.
    fn answers(told: &mut [Sequenced], item: QueueItemId) {
        for event in told.iter_mut().map(|told| &mut told.event).take(2) {
            match event {
                SessionEvent::RunStarted { cause, .. } => {
                    *cause = RunCause::Prompt {
                        items: vec![item.clone()],
                    };
                }
                SessionEvent::MessageCommitted(prompt) => prompt.id = MessageId(item.0.clone()),
                _ => {}
            }
        }
    }

    /// Wherever the tab lost the stream, the fold brings it to what it would
    /// show had it heard every event.
    #[test_case(calls_of_each_kind ; "calls_of_each_kind")]
    #[test_case(work_goes_on ; "work_that_goes_on")]
    #[test_case(an_image_is_read ; "an_image_a_call_read")]
    #[test_case(a_reply_thinks_twice ; "a_reply_that_thinks_twice")]
    #[test_case(a_call_is_retried ; "a_call_of_a_failed_attempt")]
    #[test_case(a_plugins_session_works ; "a_session_of_a_plugin_at_work")]
    #[test_case(a_plugins_session_waits ; "a_session_of_a_plugin_that_waits")]
    #[test_case(a_plugins_session_fails ; "a_session_of_a_plugin_that_failed")]
    #[test_case(the_run_fails ; "a_run_that_failed")]
    fn a_resync_draws_what_was_missed(script: fn() -> Vec<Envelope>) {
        let mut projection = projection();
        let start = AgentEvent::RunStarted {
            origin: RunOrigin::Prompt {
                text: PROMPT.into(),
            },
        };
        let asked = committed(Role::User, vec![said(PROMPT)]);
        let told: Vec<Sequenced> = [start, asked]
            .map(of_run)
            .into_iter()
            .chain(script())
            .flat_map(|envelope| project(&mut projection, envelope))
            .collect();
        let tab = |heard: usize| {
            let mut app = test_app();
            submit(&mut app, PROMPT);
            let mut told = told.clone();
            answers(&mut told, app.queue.on_screen().remove(0));
            for event in &told[..heard] {
                app.follow(event.clone());
            }
            (app, told)
        };
        let (mut whole, _) = tab(told.len());
        let (status, whole) = (whole.status.clone(), drawn(&mut whole));

        for heard in 0..=told.len() {
            let (mut app, told) = tab(heard);
            let mut view = Box::<SessionView>::default();
            told.iter().for_each(|event| view.apply(event));
            app.take_in(HostUpdate::Resync(view));

            assert_eq!(drawn(&mut app), whole, "after {heard}");
            assert_eq!(app.status, status);
        }
    }

    fn tell(app: &mut App, event: SessionEvent) {
        app.follow(Sequenced {
            seq: Seq(0),
            origin: None,
            by: None,
            event,
        });
    }

    /// The fold still has the run as its last one.
    #[test_case(false, &[] ; "as_the_tab_hears_of_the_cut")]
    #[test_case(true, &[] ; "drawn_from_the_fold")]
    #[test_case(false, &[PROMPT] ; "as_the_tab_hears_of_a_cut_in_the_run")]
    #[test_case(true, &[PROMPT] ; "cut_in_the_run_and_drawn_from_the_fold")]
    fn a_cut_takes_the_failure_of_its_run_along(is_missed: bool, kept: &[&str]) {
        let mut app = test_app();
        let run = RunId(CALL.into());
        let prompt = |text: &str| {
            SessionEvent::MessageCommitted(CommittedMessage {
                id: MessageId(text.into()),
                message: Message::user(text.into()).into(),
            })
        };
        let failure = Failure {
            message: OVERLOADED.into(),
            kind: FailureKind::Other,
        };
        let events = [
            SessionEvent::RunStarted {
                run: run.clone(),
                cause: RunCause::Prompt {
                    items: [PROMPT, STEERED].map(|id| QueueItemId(id.into())).into(),
                },
            },
            prompt(PROMPT),
            prompt(STEERED),
            SessionEvent::RunEnded {
                run,
                outcome: RunOutcome::Error(failure),
                spent: SessionTotals::default(),
            },
        ];
        for event in events {
            tell(&mut app, event);
        }
        assert_eq!(rows(app.main_chat()), [PROMPT, STEERED, OVERLOADED]);

        tell(
            &mut app,
            SessionEvent::HistoryReset {
                keep_through: kept.last().map(|id| MessageId((*id).into())),
                messages: Vec::new(),
            },
        );
        if is_missed {
            let view = Box::new(app.view.clone());
            app.resync(view);
        }

        assert_eq!(rows(app.main_chat()), kept);
    }

    /// The fold cannot say when the next attempt comes, or whether it came.
    #[test]
    fn a_resync_ends_the_countdown_to_a_retry() {
        let mut app = streaming_app();
        tell(
            &mut app,
            SessionEvent::Retry {
                attempt: 1,
                delay_ms: 0,
                message: OVERLOADED.into(),
            },
        );
        let view = Box::new(app.view.clone());

        app.resync(view);

        assert!(app.retry_info.is_none());
    }

    /// What the user read already does not type itself once more.
    #[test]
    fn a_resync_shows_what_streams_at_once() {
        let mut app = streaming_app();
        from_run(&mut app, FIRST_RUN, text(STALE_TEXT));
        let view = Box::new(app.view.clone());

        app.resync(view);

        assert!(rendered(&mut app).contains(STALE_TEXT));
    }

    /// He reads further up, and his prompt is in no message yet.
    #[test]
    fn a_resync_leaves_the_user_where_he_scrolled_to() {
        let mut app = test_app();
        submit(&mut app, PROMPT);
        app.main_chat().scroll_to_top();
        let view = Box::new(app.view.clone());

        app.resync(view);

        assert_eq!(rows(app.main_chat()), [PROMPT]);
        assert!(!app.main_chat().auto_scroll());
    }

    /// A rewind takes it off the screen like all that is in no message.
    #[test]
    fn a_plan_offered_again_after_a_cut_comes_with_its_text() {
        let mut app = streaming_app();
        let cut = SessionEvent::HistoryReset {
            keep_through: None,
            messages: Vec::new(),
        };
        let file = SessionEvent::PlanFile {
            path: Some(PLAN.into()),
            shown: true,
        };
        let offer = |offer| SessionEvent::PlanOffer { offer };
        let open = offer(PlanOffer::Open { text: REPLY.into() });
        let plans = |app: &mut App| {
            rows(app.main_chat())
                .iter()
                .filter(|row| *row == REPLY)
                .count()
        };

        for event in [file, open.clone()] {
            tell(&mut app, event);
        }
        assert_eq!(plans(&mut app), 1);
        for event in [cut, offer(PlanOffer::Closed)] {
            tell(&mut app, event);
        }
        assert_eq!(plans(&mut app), 0);
        tell(&mut app, open);

        assert_eq!(plans(&mut app), 1);
    }

    #[test]
    fn a_resync_keeps_the_clock_of_each_call() {
        let mut app = test_app();
        let mut view = Box::<SessionView>::default();
        view.root.transcript = vec![CommittedMessage {
            id: MessageId(REPLY.into()),
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(CALL, SLOW_TOOL, json!({}))].into(),
                created_at: Some(CALLED_AT_MS),
                ..Message::default()
            }
            .into(),
        }];

        app.resync(view);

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
            summary: None,
            error: Some(REPLY.into()),
            ended_at: Some(CALLED_AT_MS),
        });
        view.subagents.insert(task.origin.child.clone(), task);

        app.resync(view);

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
        let asked = app.pending_rewind.as_ref().map(|asked| asked.key.clone());
        app.rewind_taken(&asked.unwrap());
        let mut view = Box::<SessionView>::default();
        let kept = app.session().messages()[..2].iter();
        let messages = kept.enumerate().map(|(index, message)| CommittedMessage {
            id: MessageId(index.to_string()),
            message: message.clone().into(),
        });
        view.root.transcript = messages.collect();

        app.resync(view);

        assert!(app.pending_rewind.is_none());
        let shown = rows(&app.chats[MAIN_CHAT]);
        assert!(!shown.iter().any(|row| row == "second prompt"), "{shown:?}");
        assert!(!app.input_box.is_empty());
    }
}
