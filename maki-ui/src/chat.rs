//! Rebuilds display messages from stored sessions. Tool outputs get syntax
//! highlighted, missing outputs fall back to plain text from `ToolResult`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::app::shell::{SHELL_TOOL, command_of, shell_code};
use crate::app::tasks::{TaskClock, TaskOutcome, TaskParent, TaskStatus};
use crate::components::input::Draft;
use crate::components::messages::{
    CallFacts, CallRow, ClickOutcome, MessagesPanel, PromptProgress, ScrollPos,
};
use crate::components::tool_display::format_timestamp;
use crate::components::{
    BackgroundBadge, BackgroundOutcome, DisplayMessage, DisplayRole, NoticeDetail, ToolRole,
    ToolStatus,
};
use crate::markdown::{TRUNCATION_PREFIX, truncate_output};

use crate::selection::{DocPos, RowPos, Selection};
use jiff::Timestamp;
use maki_agent::diff::{DiffLine, compute_hunks};
use maki_agent::tools::{MAIN_TASK_ID, ToolInvocation, ToolRegistry};
use maki_agent::types::append_annotation;
use maki_agent::user_shell::read_told;
use maki_agent::{
    BufferSnapshot, DisplayItem, SessionControl, ToolOutput, display_order, observation_detail,
};
use maki_config::{ClockFormat, ToolOutputLines, UiConfig};
use maki_lua::{ChatItem, LuaCommandInfo, WinView};
use maki_protocol::{
    ChunkKind, CompactionStage, RunOutcome, SessionEvent, SessionId, ShellRun, SteerKind, Subagent,
    TaskEnd, ToolBodyPatch, ToolCall,
};
use maki_providers::{ContentBlock, ImageSource, Message, RequestOptions, Role, format_tokens};
use maki_storage::id::MakiId;
use maki_storage::sessions::{StoredSubagent, StoredThinking};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::repaint::{Cadence, Dirty};

pub(crate) const DONE_TEXT: &str = "Done!";
pub(crate) const ERROR_TEXT: &str = "Error";
pub(crate) const CANCELLED_TEXT: &str = "Cancelled";
const COMPACTING_TEXT: &str = "Compacting...";
pub(crate) const LOST_TEXT: &str = "Lost";
const REWRITTEN_PREFIX: &str = "A plugin rewrote this message. The model got:";
const DROPPED_PREFIX: &str = "A plugin kept this message from the model:";
const CONTINUED_PREFIX: &str = "A plugin kept the agent going:";
const COMPACT_DEFERRED_PREFIX: &str =
    "A plugin paused an automatic compaction. The model was told:";
const COMPACT_CONTINUED_PREFIX: &str = "A plugin told the model after the compaction:";
pub(crate) const INBOX_DROPPED_SUFFIX: &str =
    " queued message(s) dropped: the subagent finished first";

/// An API error carries the provider's raw response body, sometimes a whole
/// HTML page from a broken proxy, and the bubble stays for the rest of the
/// session. Well above any real error message, small enough to not drown chat.
pub(crate) const ERROR_BUBBLE_MAX_CHARS: usize = 2_000;

pub(crate) fn cap_error_text(message: &str) -> String {
    match message.char_indices().nth(ERROR_BUBBLE_MAX_CHARS) {
        Some((end, _)) => format!("{}{TRUNCATION_PREFIX}", &message[..end]),
        None => message.to_owned(),
    }
}

pub enum ChatEventResult {
    Continue,
    Done,
    Error(String),
}

/// A call this chat's agent started that has not reported done.
pub(crate) struct RunningCall {
    pub(crate) id: String,
    pub(crate) tool: Arc<str>,
}

pub struct Chat {
    pub name: String,
    /// The plugin that opened this task with `maki.agent.session`. A tool task
    /// has none: it lives for one turn of the main chat and is swept with it,
    /// while a plugin task answers only to its plugin and to Esc in its tab.
    pub(crate) plugin: Option<Arc<str>>,
    /// A plugin task between runs: its run ended, its session did not.
    pub(crate) idle: bool,
    /// Shows a call moved off its turn. The call is out until its final
    /// result, whatever its runs do in between, so it never reads idle.
    pub(crate) backs_moved_call: bool,
    /// The row this tab opened with shows the body of its moved call, until a
    /// subagent of the call speaks here.
    pub(crate) mirrors_body: bool,
    /// The moved call `/tasks` lists this task under.
    pub(crate) parent: Option<TaskParent>,
    /// The subagent whose thread made the call of this tab, `None` for the
    /// session's own.
    pub(crate) called_in: Option<SessionId>,
    pub(crate) clock: Option<TaskClock>,
    pub cost: Option<f64>,
    /// This chat's slice of the session's list-price reference cost; mirrors
    /// `cost`, but only ever set for subsidised models.
    pub list_cost: Option<f64>,
    pub context_size: u32,
    pub model_id: Option<String>,
    /// A subagent's own settings; `None` on the main chat, which reads the
    /// session's.
    pub opts: Option<RequestOptions>,
    /// The inbox of a running subagent of this process, for the queue panel. The
    /// host delivers what is typed for one, see `App::queue_for_subagent`. Taken
    /// when the chat finishes, since nothing would drain it after that.
    pub(crate) control: Option<Arc<SessionControl>>,
    /// What this tab sent the subagent of another host and that one has yet to read, oldest
    /// first. On this machine `control` has it.
    pub(crate) unread: Vec<String>,
    /// Whether a subagent speaks here, so its host delivers what is typed.
    has_inbox: bool,
    /// Parked while another chat is in front, see `App::set_active_chat`.
    pub(crate) draft: Draft,
    pending_turn_usage: Option<String>,
    messages_panel: MessagesPanel,
    /// The ending and the index of the bubble announcing it, so a later, better
    /// informed outcome can fix that bubble instead of appending a second one.
    finish: Option<(TaskOutcome, usize)>,
    /// Candidates only: a row can stop running without a `ToolDone` (a cancel,
    /// a retry), so [`Self::running_calls`] checks each against its row.
    running_calls: Vec<RunningCall>,
}

impl Chat {
    /// A chat belongs to one session for life: every path that changes
    /// `App::state.session` rebuilds the chats after the swap. `task_id` is
    /// `None` for the main chat, the subagent's `tool_use_id` otherwise.
    pub fn new(
        session_id: MakiId,
        task_id: Option<&str>,
        name: String,
        ui_config: UiConfig,
        lua_event_handle: maki_lua::EventHandle,
    ) -> Self {
        let mut messages_panel = MessagesPanel::new(ui_config, lua_event_handle);
        messages_panel.set_chat(session_id, task_id.map(Arc::from));
        Self {
            name,
            plugin: None,
            idle: false,
            backs_moved_call: false,
            mirrors_body: false,
            parent: None,
            called_in: None,
            clock: None,
            cost: None,
            list_cost: None,
            context_size: 0,
            model_id: None,
            opts: None,
            control: None,
            unread: Vec::new(),
            has_inbox: false,
            draft: Draft::default(),
            pending_turn_usage: None,
            messages_panel,
            finish: None,
            running_calls: Vec::new(),
        }
    }

    /// The handle `maki.task` addresses a task by, see `app::tasks`.
    pub(crate) fn task_id(&self) -> Option<&Arc<str>> {
        self.messages_panel.task_id()
    }

    pub(crate) fn request_restores(&mut self) {
        self.messages_panel.request_restores();
    }

    pub(crate) fn defer_restores(&mut self) {
        self.messages_panel.defer_restores();
    }

    pub(crate) fn task_id_or_main(&self) -> Arc<str> {
        self.task_id()
            .map_or_else(|| Arc::from(MAIN_TASK_ID), Arc::clone)
    }

    pub(crate) fn task_status(&self) -> TaskStatus {
        match self.finish {
            Some((outcome, _)) => outcome.into(),
            None if self.idle && !self.backs_moved_call => TaskStatus::Idle,
            None => TaskStatus::Working,
        }
    }

    /// A plugin task that still answers to its plugin. Its session lives in
    /// the Lua host, so neither a rewind nor a reload of the chrome ends it.
    pub(crate) fn is_live_plugin_task_of(&self, session: MakiId) -> bool {
        self.plugin.is_some()
            && !self.is_finished()
            && self.messages_panel.session_id() == Some(session)
    }

    /// An ending takes the inbox along. A chat that has one keeps it.
    pub(crate) fn show_inbox(&mut self, inbox: Option<Arc<SessionControl>>) {
        if self.control.is_none() && !self.is_finished() {
            self.control = inbox;
        }
    }

    /// `text` waits no more, if this tab sent it.
    pub(crate) fn settle_unread(&mut self, text: &str) {
        if let Some(at) = self.unread.iter().position(|sent| sent == text) {
            self.unread.remove(at);
        }
    }

    /// `subagent` speaks here, and its host delivers what is typed.
    pub(crate) fn takes_input(&mut self, subagent: &Subagent) {
        self.has_inbox = true;
        self.opts = self.opts.or_else(|| {
            let told = subagent.options.as_ref()?;
            let thinking = StoredThinking::parse_setting(&told.thinking).ok()?;
            Some(RequestOptions {
                thinking: thinking.into(),
                fast: told.fast,
                ..RequestOptions::default()
            })
        });
    }

    pub fn set_pending_turn_usage(&mut self, usage: String) {
        self.pending_turn_usage = Some(usage);
    }

    pub(crate) fn set_restore_channel(&mut self, event_tx: Option<maki_agent::EventSender>) {
        self.messages_panel.set_restore_channel(event_tx);
    }

    /// See [`MessagesPanel::restore_run`].
    pub(crate) fn restore_run(&self) -> u64 {
        self.messages_panel.restore_run()
    }

    /// Draws `event` of the thread this chat shows. The App draws what takes
    /// more than this chat to place: the calls and their bodies, the subagents
    /// and the bubble of a queued item.
    pub fn draw(&mut self, event: &SessionEvent) -> ChatEventResult {
        match event {
            SessionEvent::RunStarted { .. } => self.idle = false,
            SessionEvent::RunEnded { outcome, .. } => {
                self.idle = self.plugin.is_some();
                self.messages_panel.flush();
                return match outcome {
                    RunOutcome::Error(failure) => ChatEventResult::Error(failure.message.clone()),
                    RunOutcome::Done { .. } => ChatEventResult::Done,
                };
            }
            // A failure no run was open to carry.
            SessionEvent::SessionEnded {
                failure: Some(failure),
                ..
            } => {
                self.messages_panel.flush();
                return ChatEventResult::Error(failure.message.clone());
            }
            SessionEvent::Retry { .. } => self.messages_panel.stream_reset(),
            SessionEvent::MessageChunk { kind, delta, .. } => self.chunk(kind, delta),
            SessionEvent::MessageCommitted(committed) => self.committed(&committed.message),
            SessionEvent::ToolMovable { call, movable } => {
                self.messages_panel.set_tool_movable(&call.0, *movable);
            }
            SessionEvent::Steered {
                kind,
                text,
                item: None,
            } => self.steered(kind, text),
            SessionEvent::Observation {
                text,
                detail,
                markdown,
                end,
            } => self.observation(text.clone(), detail.clone(), *markdown, end.as_ref()),
            SessionEvent::Compaction { stage } => self.compaction(stage),
            SessionEvent::Notice { text } => self.notice(text.clone()),
            SessionEvent::PromptProgress {
                processed,
                total,
                cache,
            } => self.prompt_progress(*processed, *total, *cache),
            _ => {}
        }
        ChatEventResult::Continue
    }

    fn chunk(&mut self, kind: &ChunkKind, delta: &str) {
        match kind {
            ChunkKind::Text => {
                self.messages_panel.clear_prompt_progress();
                self.messages_panel.text_delta(delta);
            }
            ChunkKind::Thinking => {
                self.messages_panel.clear_prompt_progress();
                self.messages_panel.thinking_delta(delta);
            }
            ChunkKind::Progress => self.messages_panel.progress_update(delta.to_owned()),
        }
    }

    /// The row of a call of this thread, from its whole state.
    pub fn tool_call(&mut self, call: &ToolCall, facts: CallFacts<'_>) {
        let row = CallRow::new(call, facts);
        let id = call.id.0.as_str();
        if row.is_settled() {
            self.running_calls.retain(|call| call.id != id);
        } else if row.is_running() && !self.running_calls.iter().any(|call| call.id == id) {
            self.running_calls.push(RunningCall {
                id: id.to_owned(),
                tool: Arc::from(call.tool.as_str()),
            });
        }
        self.messages_panel.tool_call(row);
    }

    /// The moved call this tab opened with ended, so the row it opened with
    /// shows the final result. The tab of an adopted subagent shows its
    /// transcript, which has no such row.
    pub fn moved_call_ended(&mut self, call: &ToolCall, facts: CallFacts<'_>) {
        if self.messages_panel.opens_with_tool(&call.id.0) {
            self.messages_panel
                .tool_call(CallRow::new(call, facts).without_badge());
        }
    }

    /// `id` is a call's, or the task id of a part in that part's own tab.
    pub fn tool_body(&mut self, id: &str, patch: &ToolBodyPatch) {
        self.messages_panel.tool_body(id, patch);
    }

    /// See [`MessagesPanel::needs_whole_body`].
    pub fn needs_whole_body(&self, id: &str) -> bool {
        self.messages_panel.needs_whole_body(id)
    }

    /// The subagent of the call this tab opened with speaks here from now on,
    /// so the card that summed it up goes from the row above its transcript.
    pub fn taken_by_subagent(&mut self, call: &str) {
        self.mirrors_body = false;
        if self.messages_panel.opens_with_tool(call) {
            self.messages_panel.drop_tool_body(call);
        }
    }

    /// What a committed message adds to what is drawn: the images of a reply,
    /// of a prompt, or those its calls returned, and the end of a turn that
    /// made calls.
    fn committed(&mut self, message: &Message) {
        match message.role {
            Role::Assistant => self.reply_images(message),
            Role::User => {
                self.results_committed(message);
                self.prompt_images(message);
            }
        }
    }

    /// The bubble of a message a subagent read says only its text. One drawn
    /// with its images has them already.
    fn prompt_images(&mut self, message: &Message) {
        let images = user_images(message);
        if !images.is_empty() && !message.is_from_host() {
            self.messages_panel
                .attach_prompt_images(message.user_text().unwrap_or_default(), images);
        }
    }

    fn reply_images(&mut self, reply: &Message) {
        for block in &reply.content {
            if let ContentBlock::Image { source, .. } = block {
                self.messages_panel.flush();
                self.messages_panel.push(DisplayMessage::with_images(
                    DisplayRole::Assistant,
                    String::new(),
                    vec![source.clone()],
                ));
            }
        }
    }

    /// An image that names a call with no result here has no row to go to.
    fn results_committed(&mut self, message: &Message) {
        let mut holds_results = false;
        for block in &message.content {
            let ContentBlock::ToolResult {
                tool_use_id: call, ..
            } = block
            else {
                continue;
            };
            holds_results = true;
            let returned: Vec<ImageSource> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Image {
                        source,
                        tool_use_id: Some(returned_by),
                    } if returned_by == call => Some(source.clone()),
                    _ => None,
                })
                .collect();
            if !returned.is_empty() {
                self.messages_panel.attach_images(call, &returned);
            }
        }
        if holds_results {
            self.stamp_turn_usage();
        }
    }

    fn stamp_turn_usage(&mut self) {
        if let Some(usage) = self.pending_turn_usage.take() {
            self.messages_panel.set_turn_usage_on_last_tool(usage);
        }
    }

    fn compaction(&mut self, stage: &CompactionStage) {
        let row = match stage {
            CompactionStage::Started { .. } => {
                DisplayMessage::new(DisplayRole::Assistant, COMPACTING_TEXT.into())
            }
            CompactionStage::Done {
                context_size_before,
                context_size_after,
                duration_ms,
                plugin,
                ..
            } => {
                let source = plugin
                    .as_ref()
                    .map(|name| format!(" ({name})"))
                    .unwrap_or_default();
                DisplayMessage::new(
                    DisplayRole::Notice,
                    format!(
                        "Compacted in {:.1}s{source} · context {} → {} tokens",
                        Duration::from_millis(*duration_ms).as_secs_f64(),
                        format_tokens(*context_size_before),
                        format_tokens(*context_size_after),
                    ),
                )
            }
        };
        self.messages_panel.flush();
        self.messages_panel.push(row);
    }

    /// `Interrupted` is a message the run read at a turn boundary, so it shows
    /// as the user's.
    fn steered(&mut self, kind: &SteerKind, text: &str) {
        let prefix = match kind {
            SteerKind::MessageRewritten => REWRITTEN_PREFIX,
            SteerKind::MessageDropped => DROPPED_PREFIX,
            SteerKind::Continued => CONTINUED_PREFIX,
            SteerKind::CompactDeferred => COMPACT_DEFERRED_PREFIX,
            SteerKind::CompactContinued => COMPACT_CONTINUED_PREFIX,
            SteerKind::Interrupted => {
                self.settle_unread(text);
                return self.show_user_message(text, Vec::new());
            }
        };
        self.messages_panel.flush();
        self.messages_panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("{prefix}\n\n{text}"),
        ));
    }

    /// One row per streak: a wedged model can spend twenty nudges, and twenty
    /// identical rows bury the conversation they are about.
    fn notice(&mut self, text: String) {
        self.messages_panel.flush();
        if self.messages_panel.last_message_text() != text {
            self.messages_panel
                .push(DisplayMessage::new(DisplayRole::Notice, text));
        }
    }

    fn observation(
        &mut self,
        text: String,
        detail: Option<String>,
        markdown: bool,
        end: Option<&TaskEnd>,
    ) {
        self.messages_panel.flush();
        self.messages_panel.push(task_notice(
            text,
            detail.map(|text| NoticeDetail { text, markdown }),
            end.map(BackgroundOutcome::told),
        ));
    }

    fn prompt_progress(&mut self, processed: u32, total: u32, cache: u32) {
        self.messages_panel
            .set_prompt_progress((processed < total).then_some(PromptProgress {
                processed,
                total,
                cache,
            }));
    }

    pub fn scroll(&mut self, delta: i32) {
        self.messages_panel.scroll(delta);
    }

    pub fn scroll_to_row(&mut self, doc_row: u32) {
        self.messages_panel.scroll_to_row(doc_row);
    }

    pub fn half_page(&self) -> i32 {
        self.messages_panel.half_page()
    }

    pub fn page(&self) -> i32 {
        self.messages_panel.page()
    }

    pub fn win_view(&self) -> WinView {
        self.messages_panel.win_view()
    }

    pub fn auto_scroll(&self) -> bool {
        self.messages_panel.auto_scroll()
    }

    pub fn scroll_to_top(&mut self) {
        self.messages_panel.scroll_to_top();
    }

    pub fn enable_auto_scroll(&mut self) {
        self.messages_panel.enable_auto_scroll();
    }

    pub fn scroll_to_segment(&mut self, segment_index: usize) {
        self.messages_panel.scroll_to_segment(segment_index);
    }

    pub fn restore_scroll(&mut self, scroll: ScrollPos, auto_scroll: bool) {
        self.messages_panel.restore_scroll(scroll, auto_scroll);
    }

    pub fn set_highlight_segment(&mut self, idx: Option<usize>) {
        self.messages_panel.set_highlight_segment(idx);
    }

    pub fn set_accent(&mut self, color: Color) {
        self.messages_panel.set_accent(color);
    }

    /// Leaves out the tips a session of another host cannot follow.
    pub(crate) fn show_tips_for_another_host(&mut self) {
        self.messages_panel.idle_splash.is_of_another_host = true;
    }

    pub fn tick(&mut self) -> Dirty {
        self.messages_panel.tick()
    }

    pub fn cadence(&self) -> Cadence {
        self.messages_panel.cadence()
    }

    pub fn view(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        has_selection: bool,
        images_visible: bool,
        lua_commands: &[LuaCommandInfo],
    ) {
        self.messages_panel
            .view(frame, area, has_selection, images_visible, lua_commands);
    }

    pub fn scroll_pos(&self) -> ScrollPos {
        self.messages_panel.scroll_pos()
    }

    pub fn doc_pos_at(&self, rel_row: u16, col: u16) -> DocPos {
        self.messages_panel.doc_pos_at(rel_row, col)
    }

    pub fn project_row(&self, pos: DocPos) -> RowPos {
        self.messages_panel.project_row(pos)
    }

    pub fn segment_search_texts(&self) -> Vec<String> {
        self.messages_panel.segment_search_texts()
    }

    pub fn extract_selection_text(&self, sel: &Selection, msg_area: Rect) -> String {
        self.messages_panel.extract_selection_text(sel, msg_area)
    }

    pub fn handle_click(&mut self, row: u16, col: u16, area: Rect) -> ClickOutcome {
        self.messages_panel.handle_click(row, col, area)
    }

    pub fn toggle_click(&mut self, row: u16, area: Rect) -> ClickOutcome {
        self.messages_panel.toggle_click(row, area)
    }

    pub(crate) fn is_plugin_drawn(&self, row: u16, area: Rect) -> bool {
        self.messages_panel.is_plugin_drawn(row, area)
    }

    pub fn has_tool(&self, tool_id: &str) -> bool {
        self.messages_panel.has_tool(tool_id)
    }

    pub fn tool_snapshot(
        &mut self,
        tool_id: &str,
        snapshot: BufferSnapshot,
        theme_gen: Option<u64>,
    ) {
        self.messages_panel
            .tool_snapshot(tool_id, snapshot, theme_gen);
    }

    pub fn tool_header_snapshot(
        &mut self,
        tool_id: &str,
        snapshot: BufferSnapshot,
        theme_gen: Option<u64>,
    ) {
        self.messages_panel
            .tool_header_snapshot(tool_id, snapshot, theme_gen);
    }

    pub fn flush(&mut self) {
        self.messages_panel.flush();
    }

    pub fn cancel_in_progress(&mut self) {
        self.messages_panel.cancel_in_progress();
    }

    pub fn fail_in_progress_with_message(&mut self, message: String) {
        self.messages_panel.fail_in_progress_with_message(message);
    }

    pub fn fail_in_progress_except(&mut self, message: String, excluded: &HashSet<String>) {
        self.messages_panel
            .fail_in_progress_except(message, excluded);
    }

    pub fn push(&mut self, msg: DisplayMessage) {
        self.messages_panel.push(msg);
    }

    /// Ends the task before its work says so, after a stop or a loss. Rows
    /// still in progress would never hear back, so they are cancelled here.
    pub(crate) fn end_early(&mut self, outcome: TaskOutcome, text: &str) {
        self.flush();
        self.cancel_in_progress();
        self.mark_finished(outcome, text);
    }

    /// Like [`Self::mark_finished`], but the latest word wins. A part's tab
    /// only mirrors reports, and a report that lands after its call ended
    /// knows better than the call did.
    pub(crate) fn end_as(&mut self, outcome: TaskOutcome, text: &str) {
        match self.finish {
            Some((previous, _)) if previous == outcome => {}
            Some((_, bubble)) => {
                self.finish = Some((outcome, bubble));
                self.messages_panel
                    .replace(bubble, DisplayMessage::new(outcome.role(), text.into()));
            }
            None => self.mark_finished(outcome, text),
        }
    }

    pub(crate) fn finish_outcome(&self) -> Option<TaskOutcome> {
        self.finish.map(|(outcome, _)| outcome)
    }

    /// The call this tab is a part of, see [`TaskParent::Part`].
    pub(crate) fn part_of(&self) -> Option<&Arc<str>> {
        match &self.parent {
            Some(TaskParent::Part(call)) => Some(call),
            _ => None,
        }
    }

    /// The call whose receipt the model holds for this task. A batch child
    /// goes by its batch, since only the batch has a receipt.
    pub(crate) fn receipt(&self) -> Option<&Arc<str>> {
        self.parent
            .as_ref()
            .map(TaskParent::call)
            .or(self.task_id())
    }

    /// Ends the transcript with the bubble [`TaskOutcome::role`] picks. A chat
    /// only ever grows one ending, but a caller who knows more than the one who
    /// got here first rewrites it in place. See [`TaskOutcome::refines`].
    ///
    /// The plugin that ran the task knows best why it failed, so its word beats
    /// any other ending but a stop. A failed prompt may have left that same
    /// error as the last bubble, which then becomes the ending.
    pub(crate) fn mark_finished(&mut self, outcome: TaskOutcome, text: &str) {
        if let Some((previous, bubble)) = self.finish {
            if outcome.refines(previous) {
                self.finish = Some((outcome, bubble));
                self.messages_panel
                    .replace(bubble, DisplayMessage::new(outcome.role(), text.into()));
            }
            return;
        }
        self.messages_panel.flush();
        if let Some(clock) = &mut self.clock {
            clock.stop();
        }
        let control = self.control.take();
        let undelivered =
            control.as_ref().map_or(0, |control| control.len()) + self.unread.drain(..).count();
        if undelivered > 0 {
            self.messages_panel.push(DisplayMessage::new(
                DisplayRole::Error,
                format!("{undelivered}{INBOX_DROPPED_SUFFIX}"),
            ));
        }
        let reported = control
            .filter(|_| outcome != TaskOutcome::Cancelled)
            .and_then(|control| control.failure());
        let (outcome, text) = match &reported {
            Some(error) => (TaskOutcome::Error, error.as_str()),
            None => (outcome, text),
        };
        let ending = DisplayMessage::new(outcome.role(), cap_error_text(text));
        let panel = &mut self.messages_panel;
        let shown = panel.last_message_text();
        let shown = shown.strip_suffix(TRUNCATION_PREFIX).unwrap_or(shown);
        let is_shown = outcome == TaskOutcome::Error
            && panel.last_message_role() == Some(&DisplayRole::Error)
            && text.contains(shown);
        let bubble = if is_shown {
            let last = panel.message_count() - 1;
            panel.replace(last, ending);
            last
        } else {
            panel.push(ending)
        };
        self.finish = Some((outcome, bubble));
    }

    /// Takes back an ending the turn wrote for a task that outlived it. Its
    /// bubble stays as the record of that Esc. The inbox the ending dropped is
    /// for [`Self::show_inbox`].
    pub(crate) fn reopen(&mut self) {
        self.finish = None;
        if let Some(clock) = &mut self.clock {
            clock.resume();
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finish.is_some()
    }

    /// A moved call's task has no inbox, a finished one nothing to read it.
    pub(crate) fn takes_messages(&self) -> bool {
        self.has_inbox && !self.is_finished()
    }

    /// A plugin-owned transcript item: `running` creates or re-titles a
    /// spinner item, a terminal status closes it, creating the row when its
    /// running call never reached the transcript.
    pub(crate) fn apply_chat_item(&mut self, item: &ChatItem) {
        self.messages_panel.upsert_plugin_item(item);
    }

    pub fn set_tool_turn_usage(&mut self, tool_id: &str, usage: String) {
        self.messages_panel.set_tool_turn_usage(tool_id, usage);
    }

    /// The calls still running now, oldest first.
    pub(crate) fn running_calls(&mut self) -> &[RunningCall] {
        let panel = &self.messages_panel;
        self.running_calls.retain(|call| {
            panel.tool_message(&call.id).is_some_and(|msg| {
                matches!(&msg.role, DisplayRole::Tool(t) if t.status == ToolStatus::InProgress)
            })
        });
        &self.running_calls
    }

    pub(crate) fn tool_message(&self, tool_id: &str) -> Option<DisplayMessage> {
        self.messages_panel.tool_message(tool_id)
    }

    pub(crate) fn opens_with_tool(&self, tool_id: &str) -> bool {
        self.messages_panel.opens_with_tool(tool_id)
    }

    pub(crate) fn tool_name(&self, tool_id: &str) -> Option<Arc<str>> {
        self.messages_panel.tool_name(tool_id)
    }

    pub(crate) fn settle_tool(&mut self, tool_id: &str, status: ToolStatus) {
        self.messages_panel.settle_tool(tool_id, status);
    }

    pub(crate) fn set_tool_background(&mut self, tool_id: &str, badge: BackgroundBadge) {
        self.messages_panel.set_tool_background(tool_id, badge);
    }

    pub(crate) fn set_background_outcome(&mut self, tool_id: &str, outcome: BackgroundOutcome) {
        self.messages_panel.set_background_outcome(tool_id, outcome);
    }

    #[cfg(test)]
    pub(crate) fn has_background_badge(&self, tool_id: &str) -> bool {
        self.messages_panel.has_background_badge(tool_id)
    }

    pub(crate) fn background_badges(&self) -> Vec<BackgroundBadge> {
        self.messages_panel.background_badges()
    }

    pub fn load_messages(&mut self, msgs: Vec<DisplayMessage>) {
        self.running_calls.clear();
        self.messages_panel.load_messages(msgs);
    }

    /// Replaces everything shown, what is still streaming included.
    pub fn redraw(&mut self, msgs: Vec<DisplayMessage>) {
        self.pending_turn_usage = None;
        self.messages_panel.stream_reset();
        self.load_messages(msgs);
    }

    /// Whether the transcript already shows what the subagent was asked.
    pub(crate) fn has_user_message(&self) -> bool {
        self.messages_panel.has_user_message()
    }

    pub fn push_user_message(&mut self, text: impl Into<String>) {
        self.messages_panel
            .push(DisplayMessage::new(DisplayRole::User, text.into()));
    }

    /// Flush, push, and re-pin scroll in one shot to avoid
    /// the one-frame hop where the bubble briefly lands in the wrong row.
    pub fn show_user_message(&mut self, text: impl Into<String>, images: Vec<ImageSource>) {
        self.flush();
        self.messages_panel.push(DisplayMessage::with_images(
            DisplayRole::User,
            text.into(),
            images,
        ));
        self.enable_auto_scroll();
    }

    /// Takes the newest bubble that says `text` off the screen.
    pub fn take_bubble_back(&mut self, text: &str) {
        self.messages_panel.remove_bubble(text);
    }

    /// The row of a command line of the user, as it is now.
    pub fn shell(&mut self, shell: &ShellRun) {
        self.messages_panel.tool_call(CallRow::of_shell(shell));
    }

    #[cfg(test)]
    pub fn message_count(&self) -> usize {
        self.messages_panel.message_count()
    }

    #[cfg(test)]
    pub fn message_at(&self, index: usize) -> Option<&DisplayMessage> {
        self.messages_panel.message_at(index)
    }

    #[cfg(test)]
    pub fn in_progress_count(&self) -> usize {
        self.messages_panel.in_progress_count()
    }

    #[cfg(test)]
    pub fn last_message_text(&self) -> &str {
        self.messages_panel.last_message_text()
    }

    #[cfg(test)]
    pub fn last_message_is_plan(&self) -> bool {
        self.messages_panel.last_message_is_plan()
    }

    #[cfg(test)]
    pub fn last_message_role(&self) -> Option<&DisplayRole> {
        self.messages_panel.last_message_role()
    }

    #[cfg(test)]
    pub fn streaming_text_is_empty(&self) -> bool {
        self.messages_panel.streaming_text_is_empty()
    }

    #[cfg(test)]
    pub fn streaming_text(&self) -> &str {
        self.messages_panel.streaming_text()
    }

    #[cfg(test)]
    pub fn streaming_thinking_is_empty(&self) -> bool {
        self.messages_panel.streaming_thinking_is_empty()
    }

    #[cfg(test)]
    pub fn tool_turn_usage(&self, tool_id: &str) -> Option<&str> {
        self.messages_panel.tool_turn_usage(tool_id)
    }

    #[cfg(test)]
    pub fn tool_annotation(&self, tool_id: &str) -> Option<&str> {
        self.messages_panel.tool_annotation(tool_id)
    }
}

pub fn history_to_display(
    messages: &[Message],
    tool_outputs: &HashMap<String, Arc<ToolOutput>>,
    tool_output_lines: &ToolOutputLines,
    clock_format: ClockFormat,
) -> Vec<DisplayMessage> {
    let results = build_tool_results_map(messages);
    let mut display = Vec::new();
    for item in display_order(messages) {
        let msg = match item {
            DisplayItem::Message(msg) => msg,
            DisplayItem::ObservationLine { index, text } => {
                let message = &messages[index];
                display.push(task_notice(
                    text.to_owned(),
                    observation_detail(message).map(|text| NoticeDetail {
                        text: text.to_owned(),
                        markdown: message.markdown,
                    }),
                    message.answered().map(|settled| settled.end.into()),
                ));
                continue;
            }
        };
        if msg.is_context_update() || msg.is_observation() {
            continue;
        }
        match msg.role {
            Role::User => {
                // An empty `display_text` marks a message the transcript never
                // shows, so its attachments must not sneak in either.
                if msg.display_text.as_deref() == Some("") {
                    continue;
                }
                let images = user_images(msg);
                let text = msg.user_text();
                if text.is_some() || !images.is_empty() {
                    display.push(DisplayMessage::with_images(
                        DisplayRole::User,
                        text.unwrap_or_default().to_owned(),
                        images,
                    ));
                }
                display.extend(shell_row(msg, tool_output_lines));
            }
            Role::Assistant => {
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } if !text.is_empty() => {
                            display.push(DisplayMessage::new(DisplayRole::Assistant, text.clone()));
                        }
                        ContentBlock::Image { source, .. } => {
                            display.push(DisplayMessage::with_images(
                                DisplayRole::Assistant,
                                String::new(),
                                vec![source.clone()],
                            ));
                        }
                        ContentBlock::Thinking {
                            thinking,
                            progress_update,
                            ..
                        } if !thinking.is_empty() => {
                            let role = if *progress_update {
                                DisplayRole::Assistant
                            } else {
                                DisplayRole::Thinking
                            };
                            display.push(DisplayMessage::new(role, thinking.clone()));
                        }
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => {
                            let static_name = name.as_str();
                            let tool_call: Option<Box<dyn ToolInvocation>> = ToolRegistry::global()
                                .get(name)
                                .and_then(|entry| entry.try_parse(input));
                            let tool_call = tool_call.as_deref();
                            // A call no tool took never started, so it had none live either.
                            let summary = tool_call
                                .map(|call| call.start_header().into_ready().text())
                                .unwrap_or_default();
                            let (status, result_text) = results
                                .get(id.as_str())
                                .map(|(err, text)| {
                                    let s = if *err {
                                        ToolStatus::Error
                                    } else {
                                        ToolStatus::Success
                                    };
                                    (s, Some(&**text))
                                })
                                .unwrap_or((ToolStatus::Success, None));
                            let stored = tool_outputs.get(id.as_str());
                            let (text, truncated_lines, tool_output, note) = build_loaded_tool(
                                static_name,
                                &summary,
                                stored.cloned(),
                                result_text,
                                tool_output_lines,
                            );
                            let mut annotation = tool_call.and_then(|call| call.start_annotation());
                            if let Some(note) = note {
                                append_annotation(&mut annotation, &note);
                            }
                            display.push(DisplayMessage {
                                role: DisplayRole::Tool(Box::new(ToolRole {
                                    id: id.clone(),
                                    status,
                                    name: static_name.into(),
                                })),
                                text,
                                images: Vec::new(),
                                tool_input: None,
                                tool_raw_input: Some(Arc::new(input.clone())),
                                tool_output,
                                annotation,
                                plan_path: None,
                                timestamp: tool_clock(msg, clock_format),
                                turn_usage: None,
                                truncated_lines,
                                render_snapshot: None,
                                render_header: None,
                                snapshot_theme_gen: 0,
                                thinking_expanded: false,
                                movable: false,
                                background: None,
                                detail: None,
                                detail_expanded: false,
                                task_end: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    display
}

/// The rows of the calls that opened `subagents` name their models, ahead of any other note.
pub(crate) fn note_models(rows: &mut [DisplayMessage], subagents: &[StoredSubagent]) {
    for subagent in subagents {
        let row = rows.iter_mut().rfind(
            |row| matches!(&row.role, DisplayRole::Tool(tool) if tool.id == subagent.tool_use_id),
        );
        if let (Some(row), Some(model)) = (row, &subagent.model) {
            let note = row.annotation.replace(model.clone());
            if let Some(note) = note {
                append_annotation(&mut row.annotation, &note);
            }
        }
    }
}

/// The row below the line of a command the user ran, from what the model read of it.
fn shell_row(msg: &Message, tool_output_lines: &ToolOutputLines) -> Option<DisplayMessage> {
    let id = msg.message_id.clone()?;
    let command = command_of(msg.display_text.as_deref()?)?;
    let (output, is_error) = read_told(command, msg.first_text_content()?)?;
    let (text, truncated_lines, tool_output, annotation) =
        build_loaded_tool(SHELL_TOOL, command, None, Some(output), tool_output_lines);
    let status = match is_error {
        true => ToolStatus::Error,
        false => ToolStatus::Success,
    };
    let role = DisplayRole::Tool(Box::new(ToolRole {
        id,
        status,
        name: SHELL_TOOL.into(),
    }));
    Some(DisplayMessage {
        tool_input: Some(Arc::new(shell_code(command.to_owned()))),
        tool_output,
        annotation,
        truncated_lines,
        ..DisplayMessage::new(role, text)
    })
}

fn task_notice(
    text: String,
    detail: Option<NoticeDetail>,
    task_end: Option<BackgroundOutcome>,
) -> DisplayMessage {
    DisplayMessage {
        detail,
        task_end,
        ..DisplayMessage::new(DisplayRole::Notice, text)
    }
}

/// `ToolResult` is gone after session load, so we rebuild from
/// whatever the `DisplayMessage` kept. A rerender: the transcript was
/// already replayed once, this asks for one call's buf again.
pub(crate) fn restore_item_for(
    msg: &DisplayMessage,
    tool_output_lines: maki_config::ToolOutputLines,
    theme_gen: u64,
) -> Option<maki_lua::RestoreItem> {
    let DisplayRole::Tool(role) = &msg.role else {
        return None;
    };
    let input = msg.tool_raw_input.as_deref()?;
    let stored = msg.tool_output.as_deref()?;
    // Rust draws structured outputs like a diff in full, and a Lua snapshot
    // would swap that for a poorer text view.
    if stored.structured_display_text().is_some() {
        return None;
    }
    let output = stored.as_text();
    let state = stored.state().cloned();
    Some(maki_lua::RestoreItem {
        tool: role.name.clone(),
        tool_use_id: role.id.clone(),
        output,
        input: input.clone(),
        is_error: role.status == ToolStatus::Error,
        tool_output_lines,
        theme_gen: Some(theme_gen),
        clicks: Vec::new(),
        state,
        session_id: None,
        task_id: None,
        reason: maki_lua::RestoreReason::Rerender,
    })
}

/// Mirrors the live `tool_done` path so restored sessions
/// look the same as streamed ones.
fn build_loaded_tool(
    tool: &str,
    summary: &str,
    reconstructed: Option<Arc<ToolOutput>>,
    result_text: Option<&str>,
    tool_output_lines: &ToolOutputLines,
) -> (String, usize, Option<Arc<ToolOutput>>, Option<String>) {
    match reconstructed {
        Some(output) => {
            let annotation = output.annotation().or_else(|| diff_stat(&output));
            (summary.to_owned(), 0, Some(output), annotation)
        }
        None => {
            let result = result_text.unwrap_or("");
            if result.is_empty() {
                return (summary.to_owned(), 0, None, None);
            }
            // Kept like `tool_done` keeps it, so a restore can be built from
            // this message when it scrolls into view.
            let output = Arc::new(ToolOutput::Plain(result.into()));
            let annotation = output.annotation();
            let tr = truncate_output(result, tool_output_lines.get(tool));
            (
                format!("{summary}\n{}", tr.kept),
                tr.skipped,
                Some(output),
                annotation,
            )
        }
    }
}

/// The lines an edit added and removed. Its plugin says so live, and the session keeps only
/// the texts.
fn diff_stat(output: &ToolOutput) -> Option<String> {
    let ToolOutput::Diff { before, after, .. } = output else {
        return None;
    };
    let (mut added, mut removed) = (0, 0);
    for line in compute_hunks(before, after)
        .iter()
        .flat_map(|hunk| &hunk.lines)
    {
        match line {
            DiffLine::Added(_) => added += 1,
            DiffLine::Removed(_) => removed += 1,
            DiffLine::Unchanged(_) => {}
        }
    }
    Some(format!("+{added} -{removed}"))
}

/// Images the user attached. A tool result also rides in a user message, and
/// its images already render under the tool itself, so those stay out.
fn user_images(msg: &Message) -> Vec<ImageSource> {
    if msg
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    {
        return Vec::new();
    }
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image { source, .. } => Some(source.clone()),
            _ => None,
        })
        .collect()
}

/// Tool rows show the one clock the transcript draws, taken from the assistant
/// message that made the call. An older message without a stamp draws none.
fn tool_clock(message: &Message, format: ClockFormat) -> Option<String> {
    let at = message.created_at?;
    let at = Timestamp::from_millisecond(i64::try_from(at).ok()?).ok()?;
    Some(format_timestamp(at, format))
}

fn build_tool_results_map(messages: &[Message]) -> HashMap<&str, (bool, &str)> {
    let mut map = HashMap::new();
    for msg in messages {
        if !matches!(msg.role, Role::User) || msg.is_from_host() {
            continue;
        }
        for block in &msg.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } = block
            {
                map.insert(tool_use_id.as_str(), (*is_error, content.as_str()));
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::{IMAGE_PLACEHOLDER, PluginItemRole};
    use maki_agent::types::{ALLOWED_BY, TodoItem, TodoPriority, TodoStatus, tool_results};
    use maki_agent::user_shell::told_as;
    use maki_agent::{
        AgentEvent, DoneReason, GrepFileEntry, GrepMatchGroup, InstructionBlock, NO_FILES_FOUND,
        RunTotals, SharedBuf, SnapshotLine, SteerKind, SubagentInfo, TextOutput, ToolDoneEvent,
        ToolOutput, ToolStartEvent, TurnCompleteEvent,
    };
    use maki_config::UiConfig;
    use maki_lua::ChatItemStatus;
    use maki_protocol::{
        Origin, QueueItemId, SessionId, SessionTotals, SteerKind as WireSteer, Subagent,
        ToolCallId, ToolStatus as WireStatus,
    };
    use maki_providers::{ImageMediaType, TaskAnswer, TaskEnd, TaskSettled};
    use maki_server::projection::{Child, Input, Projected, Projection};
    use serde_json::{Value, json};
    use std::ops::{Deref, DerefMut};
    use test_case::test_case;

    const IMAGE_DATA: &str = "dGVzdA==";
    const SAID_AT_MS: u64 = 1_700_003_600_000;
    const COMPACTION_SUMMARY: &str = "summary";
    const COMPACTION_THINKING: &str = "thinking";
    const COMPACTION_ERROR: &str = "compaction failed";
    const COMPACTED_ZERO: &str = "Compacted in 0.0s · context 0 → 0 tokens";
    const COMPACTED_CONTEXT: &str = "Compacted in 12.4s · context 148.0k → 23.0k tokens";
    const COMPACTION_PLUGIN: &str = "compaction";
    const COMPACTED_BY_PLUGIN: &str =
        "Compacted in 12.4s (compaction) · context 148.0k → 23.0k tokens";

    fn image() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA))
    }

    #[test_case(USER_TEXT, USER_TEXT ; "captioned")]
    #[test_case("", IMAGE_PLACEHOLDER ; "image_only")]
    fn history_delivers_images_without_synthetic_or_tool_attachments(text: &str, expected: &str) {
        let mut hidden = Message::synthetic(USER_TEXT.into());
        hidden.content.push(ContentBlock::image(image()));
        let mut observation = Message::observation(USER_TEXT.into());
        observation.content.push(ContentBlock::image(image()));
        let tool_result = Message {
            role: Role::User,
            content: vec![
                ContentBlock::tool_result(TASK_ID, USER_TEXT, false),
                ContentBlock::image(image()),
            ],
            ..Default::default()
        };
        let assistant = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::image(image())],
            ..Default::default()
        };
        let display = history_to_display(
            &[
                Message::user_with_images(text.into(), vec![image()]),
                hidden,
                observation,
                tool_result,
                assistant,
            ],
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert_eq!(display.len(), 2);
        assert_eq!(display[0].role, DisplayRole::User);
        assert_eq!(display[0].text, expected);
        assert_eq!(display[1].role, DisplayRole::Assistant);
        assert_eq!(display[1].text, IMAGE_PLACEHOLDER);
        for message in display {
            assert_eq!(message.images.len(), 1);
            assert_eq!(&*message.images[0].data, IMAGE_DATA);
        }
    }

    #[test]
    fn queued_user_images_reach_display() {
        let mut chat = chat();
        chat.show_user_message(String::new(), vec![image()]);
        let message = chat.message_at(0).unwrap();
        assert_eq!(message.role, DisplayRole::User);
        assert_eq!(message.text, IMAGE_PLACEHOLDER);
        assert_eq!(message.images.len(), 1);
        assert_eq!(&*message.images[0].data, IMAGE_DATA);
    }

    /// What streamed is on screen already, so the commit adds the images alone.
    #[test_case("" ; "image_only")]
    #[test_case(REPLY_TEXT ; "streamed_text")]
    fn a_committed_reply_delivers_images_without_replaying_text(text: &str) {
        let mut chat = chat();
        if !text.is_empty() {
            text_delta(&mut chat, text);
        }
        for event in replied(vec![
            ContentBlock::Text { text: text.into() },
            ContentBlock::image(image()),
        ]) {
            chat.hear(event);
        }
        let image_index = usize::from(!text.is_empty());
        assert_eq!(chat.message_count(), image_index + 1);
        if !text.is_empty() {
            assert_eq!(chat.message_at(0).unwrap().text, text);
            assert!(chat.message_at(0).unwrap().images.is_empty());
        }
        let message = chat.message_at(image_index).unwrap();
        assert_eq!(message.role, DisplayRole::Assistant);
        assert_eq!(message.text, IMAGE_PLACEHOLDER);
        assert_eq!(message.images.len(), 1);
        assert_eq!(&*message.images[0].data, IMAGE_DATA);
    }

    fn tool_start(id: &str, tool: &str) -> AgentEvent {
        AgentEvent::ToolStart(Box::new(ToolStartEvent {
            id: id.into(),
            tool: tool.into(),
            summary: String::new(),
            compact_header: None,
            annotation: None,
            input: None,
            raw_input: None,
            render_header: None,
        }))
    }

    fn tool_done(id: &str, tool: &str, output: ToolOutput) -> AgentEvent {
        tool_done_with_written_path(id, tool, output, None)
    }

    fn tool_done_with_written_path(
        id: &str,
        tool: &str,
        output: ToolOutput,
        written_path: Option<String>,
    ) -> AgentEvent {
        AgentEvent::ToolDone(Box::new(ToolDoneEvent {
            call: None,
            id: id.into(),
            tool: tool.into(),
            output: Arc::new(output),
            is_error: false,
            annotation: None,
            written_path,
            backgrounded: false,
        }))
    }

    fn edit_output(path: &str) -> ToolOutput {
        ToolOutput::Diff {
            path: path.into(),
            before: String::new(),
            after: String::new(),
            summary: String::new(),
        }
    }

    fn empty_outputs() -> HashMap<String, Arc<ToolOutput>> {
        HashMap::new()
    }

    const MAIN_NAME: &str = "Main";
    const SUBAGENT_NAME: &str = "research";
    const TASK_ID: &str = "toolu_01";
    const USER_TEXT: &str = "one more thing";
    const REPLY_TEXT: &str = "on it";
    const NOTICE_BODY: &str = "Background task find auth finished:\n\nok";
    const NOTICE_LINE: &str = "Background agent finished: find auth";
    const TASK_PLUGIN: &str = "monitor";

    /// A chat that draws what its agent says, as the App feeds it: every event
    /// goes through the projection first.
    struct Fed {
        chat: Chat,
        /// The stamp of a subagent's events.
        stamp: Option<SubagentInfo>,
        projection: Projection<fn() -> String>,
    }

    impl Deref for Fed {
        type Target = Chat;

        fn deref(&self) -> &Chat {
            &self.chat
        }
    }

    impl DerefMut for Fed {
        fn deref_mut(&mut self) -> &mut Chat {
            &mut self.chat
        }
    }

    impl Fed {
        fn new(task_id: Option<&str>, name: &str, stamp: Option<SubagentInfo>) -> Self {
            let mint: fn() -> String = || MakiId::generate().to_string();
            Self {
                chat: Chat::new(
                    MakiId::generate(),
                    task_id,
                    name.into(),
                    UiConfig::default(),
                    maki_lua::EventHandle::disconnected_for_test(),
                ),
                stamp,
                projection: Projection::new(mint, SessionTotals::default()),
            }
        }

        fn hear(&mut self, event: AgentEvent) {
            let projected = self.projection.project(Input::Agent {
                event,
                subagent: self.stamp.as_ref().map(|info| Child {
                    info,
                    started_at: STARTED_AT,
                }),
                at: MOVED_AT,
            });
            for Projected { origin, event } in projected {
                match event {
                    _ if origin.is_some() != self.stamp.is_some() => {}
                    SessionEvent::ToolCall { call } => {
                        self.chat.tool_call(&call, CallFacts::default());
                    }
                    SessionEvent::ToolBody { call, body } => {
                        self.chat.tool_body(&call.0, &body);
                    }
                    event => {
                        self.chat.draw(&event);
                    }
                }
            }
        }
    }

    fn chat() -> Fed {
        Fed::new(None, MAIN_NAME, None)
    }

    fn subagent_chat() -> Fed {
        let stamp = SubagentInfo {
            parent_tool_use_id: TASK_ID.into(),
            name: SUBAGENT_NAME.into(),
            prompt: None,
            model: None,
            opts: None,
            answer_tx: None,
            control: Arc::default(),
            parent_call: None,
            plugin: None,
        };
        Fed::new(Some(TASK_ID), SUBAGENT_NAME, Some(stamp))
    }

    fn end(chat: &mut Chat, outcome: TaskOutcome) {
        chat.mark_finished(outcome, outcome.text());
    }

    fn text_delta(chat: &mut Fed, text: &str) {
        chat.hear(AgentEvent::TextDelta { text: text.into() });
    }

    #[test]
    fn tool_lifecycle() {
        let mut chat = chat();
        chat.hear(tool_start("t1", "bash"));
        assert_eq!(chat.in_progress_count(), 1);

        chat.hear(tool_done("t1", "bash", ToolOutput::Plain("ok".into())));
        assert_eq!(chat.in_progress_count(), 0);
    }

    /// The call never opened a prompt, so the row is the only place the user
    /// learns something let it through. A code_execution run marks its row
    /// once per inner call, and the row needs to say it only once.
    #[test]
    fn a_call_a_plugin_allowed_is_marked_on_its_row_once() {
        const PLUGIN: &str = "automode";
        let mut chat = chat();
        chat.hear(tool_start("t1", "code_execution"));
        for _ in 0..2 {
            chat.hear(AgentEvent::AllowedByPlugin {
                id: "t1".into(),
                plugin: PLUGIN.into(),
            });
        }
        let row = chat.message_at(0).expect("the tool row");
        assert_eq!(
            row.annotation.as_deref(),
            Some(format!("{ALLOWED_BY} {PLUGIN}").as_str())
        );
    }

    #[test]
    fn history_skips_empty_text() {
        let msgs = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: String::new(),
            }],
            ..Default::default()
        }];
        assert!(
            history_to_display(
                &msgs,
                &empty_outputs(),
                &ToolOutputLines::default(),
                ClockFormat::Hour24
            )
            .is_empty()
        );
    }

    /// The model read the output, and the message has it for the user too.
    #[test_case(false, ToolStatus::Success ; "that_worked")]
    #[test_case(true, ToolStatus::Error ; "that_failed")]
    fn a_restored_shell_line_shows_its_output(is_error: bool, status: ToolStatus) {
        let msgs = vec![Message {
            message_id: Some(CALL.into()),
            ..Message::user_display(told_as("make", "built", is_error), "! make".into())
        }];
        let display = history_to_display(
            &msgs,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        let [line, row] = &display[..] else {
            panic!("a line and its row: {display:?}");
        };
        assert_eq!(line.role, DisplayRole::User);
        assert_eq!(line.text, "! make");
        assert_eq!(row.text, "make\nbuilt");
        let DisplayRole::Tool(tool) = &row.role else {
            panic!("the output has a row: {row:?}");
        };
        assert_eq!((tool.id.as_str(), tool.status), (CALL, status));
    }

    #[test_case(Message::observation("build failed".into()) ; "observation")]
    #[test_case(Message::context_update("<context-update>Date is now tomorrow.</context-update>".into(), Default::default()) ; "context_update")]
    fn history_hides_host_messages_but_keeps_the_prompt(host: Message) {
        let msgs = vec![host, Message::user(USER_TEXT.into())];
        let display = history_to_display(
            &msgs,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        let shown: Vec<(DisplayRole, &str)> = display
            .iter()
            .map(|d| (d.role.clone(), d.text.as_str()))
            .collect();
        assert_eq!(shown, [(DisplayRole::User, USER_TEXT)]);
    }

    /// The line is saved with the observation, so a restored session shows
    /// it as a notice row, and the body stays the model's alone. Where the
    /// row goes is `display_order`'s call.
    #[test_case(Some(NOTICE_LINE), &[(DisplayRole::User, USER_TEXT), (DisplayRole::Notice, NOTICE_LINE)] ; "labelled")]
    #[test_case(None, &[(DisplayRole::User, USER_TEXT)] ; "unlabelled")]
    fn a_restored_observation_shows_only_its_line(
        line: Option<&str>,
        expected: &[(DisplayRole, &str)],
    ) {
        let mut observation = Message::observation(NOTICE_BODY.into());
        observation.display_text = line.map(str::to_owned);
        let next = Message::user(USER_TEXT.into());
        let saved = serde_json::to_string(&[observation, next]).unwrap();
        let restored: Vec<Message> = serde_json::from_str(&saved).unwrap();

        let display = history_to_display(
            &restored,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );

        let shown: Vec<(DisplayRole, &str)> = display
            .iter()
            .map(|d| (d.role.clone(), d.text.as_str()))
            .collect();
        assert_eq!(shown, expected);
    }

    const NOTICE_OUTPUT: &str = "ok";

    /// The line already names the task, so a background result unfolds to
    /// its output alone, and its dot says how the task ended.
    #[test_case(Some(TaskEnd::Failed), NOTICE_OUTPUT, Some(BackgroundOutcome::Error) ; "a_result")]
    #[test_case(None, NOTICE_BODY, None ; "a_plain_observation")]
    fn a_restored_notice_unfolds_to_what_it_reports(
        end: Option<TaskEnd>,
        detail: &str,
        task_end: Option<BackgroundOutcome>,
    ) {
        let mut observation = Message::observation(NOTICE_BODY.into());
        observation.display_text = Some(NOTICE_LINE.into());
        observation.answers = end.map(|end| {
            TaskAnswer::Settles(TaskSettled {
                task: TASK_ID.into(),
                end,
            })
        });

        let display = history_to_display(
            &[observation],
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );

        assert_eq!(
            display[0]
                .detail
                .as_ref()
                .map(|detail| detail.text.as_str()),
            Some(detail)
        );
        assert_eq!(display[0].task_end, task_end);
    }

    fn tool_use_pair(
        tool: &str,
        input: serde_json::Value,
        result: &str,
        is_error: bool,
    ) -> Vec<Message> {
        vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("t1", tool, input)],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("t1", result, is_error)],
                ..Default::default()
            },
        ]
    }

    #[test]
    fn a_restored_tool_row_keeps_its_callers_stamp() {
        let mut msgs = tool_use_pair(
            "bash",
            serde_json::json!({"command": "ls"}),
            "output",
            false,
        );
        msgs[0].created_at = Some(SAID_AT_MS);
        let older = tool_use_pair(
            "bash",
            serde_json::json!({"command": "pwd"}),
            "older",
            false,
        );

        let display = history_to_display(
            &[
                msgs[0].clone(),
                msgs[1].clone(),
                older[0].clone(),
                older[1].clone(),
            ],
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );

        let said = tool_clock(&msgs[0], ClockFormat::Hour24);
        assert_eq!(display[0].timestamp, said);
        assert_eq!(display[1].timestamp, None, "an unstamped call has no clock");
    }

    #[test]
    fn a_restored_tool_header_shows_its_callers_stamp() {
        let mut msgs = tool_use_pair(
            "bash",
            serde_json::json!({"command": "ls"}),
            "output",
            false,
        );
        msgs[0].created_at = Some(SAID_AT_MS);
        let display = history_to_display(
            &msgs,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        let mut chat = chat();
        chat.load_messages(display);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| chat.view(frame, frame.area(), false, true, &[]))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        let said = tool_clock(&msgs[0], ClockFormat::Hour24).unwrap();
        assert!(screen.contains(&said), "{screen:?}");
    }

    #[test_case(false, ToolStatus::Success ; "success")]
    #[test_case(true,  ToolStatus::Error   ; "error")]
    fn history_tool_result_status(is_error: bool, expected: ToolStatus) {
        let msgs = tool_use_pair(
            "bash",
            serde_json::json!({"command": "ls"}),
            "output",
            is_error,
        );
        let display = history_to_display(
            &msgs,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert_eq!(display.len(), 1);
        assert!(matches!(&display[0].role, DisplayRole::Tool(t) if t.status == expected));
    }

    #[test]
    fn history_mixed_conversation() {
        let msgs = vec![
            Message::user("do something".into()),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "Sure, let me help.".into(),
                    },
                    ContentBlock::tool_use("t1", "bash", serde_json::json!({"command": "echo hi"})),
                ],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("t1", "hi", false)],
                ..Default::default()
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "Done!".into(),
                }],
                ..Default::default()
            },
        ];
        let display = history_to_display(
            &msgs,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert_eq!(display.len(), 4);
        assert_eq!(display[0].role, DisplayRole::User);
        assert_eq!(display[1].role, DisplayRole::Assistant);
        assert!(matches!(display[2].role, DisplayRole::Tool(_)));
        assert_eq!(display[3].role, DisplayRole::Assistant);
        assert_eq!(display[3].text, "Done!");
    }

    #[test]
    fn history_stored_output_variants_pass_through() {
        let variants: Vec<(&str, serde_json::Value, ToolOutput)> = vec![
            (
                "edit",
                serde_json::json!({"path": "a", "old_string": "x", "new_string": "y"}),
                ToolOutput::Diff {
                    path: "a".into(),
                    before: "x\n".into(),
                    after: "y\n".into(),
                    summary: "edited a".into(),
                },
            ),
            (
                "read",
                serde_json::json!({"path": "/src/main.rs"}),
                ToolOutput::ReadCode {
                    path: "/src/main.rs".into(),
                    start_line: 1,
                    lines: vec!["fn main() {}".into()],
                    total_lines: 1,
                    instructions: None,
                },
            ),
            (
                "grep",
                serde_json::json!({"pattern": "TODO"}),
                ToolOutput::GrepResult { entries: vec![] },
            ),
            (
                "todo_write",
                serde_json::json!({"todos": []}),
                ToolOutput::Plain("Todos cleared".into()),
            ),
        ];
        for (tool_name, input_json, output) in variants {
            let discriminant = std::mem::discriminant(&output);
            let msgs = tool_use_pair(tool_name, input_json, "ok", false);
            let outputs = HashMap::from([("t1".into(), Arc::new(output))]);
            let display = history_to_display(
                &msgs,
                &outputs,
                &ToolOutputLines::default(),
                ClockFormat::Hour24,
            );
            assert_eq!(
                std::mem::discriminant(display[0].tool_output.as_deref().unwrap()),
                discriminant,
                "stored {tool_name} output should pass through"
            );
        }
    }

    #[test]
    fn history_stored_write_has_annotation() {
        let write_output = ToolOutput::WriteCode {
            path: "/src/main.rs".into(),
            byte_count: 12,
            lines: vec!["fn main() {}".into()],
        };
        let msgs = tool_use_pair(
            "write",
            serde_json::json!({"path": "/src/main.rs", "content": "fn main() {}"}),
            "wrote 12 bytes",
            false,
        );
        let outputs = HashMap::from([("t1".into(), Arc::new(write_output))]);
        let display = history_to_display(
            &msgs,
            &outputs,
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert!(display[0].annotation.is_some());
    }

    #[test]
    fn a_restored_edit_counts_its_lines() {
        let edit = ToolOutput::Diff {
            path: "a".into(),
            before: "keep\nold\nkeep too\nlast\n".into(),
            after: "keep\nnew\nnewer\nkeep too\n".into(),
            summary: "edited a".into(),
        };
        let msgs = tool_use_pair("edit", json!({"path": "a"}), "edited a", false);
        let display = history_to_display(
            &msgs,
            &HashMap::from([("t1".into(), Arc::new(edit))]),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert_eq!(display[0].annotation.as_deref(), Some("+2 -2"));
    }

    /// The row says which tool it was already.
    #[test]
    fn a_restored_call_no_tool_took_has_no_header() {
        let display = history_to_display(
            &tool_use_pair("frobnicate", json!({}), "unknown tool", true),
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert_eq!(display[0].text, "\nunknown tool");
    }

    #[test]
    fn history_bash_output_truncated() {
        let long_output = (0..200).map(|i| format!("line {i}")).collect::<Vec<_>>();
        let joined = long_output.join("\n");
        let msgs = tool_use_pair(
            "bash",
            serde_json::json!({"command": "cmd"}),
            &joined,
            false,
        );
        let display = history_to_display(
            &msgs,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        let line_count = display[0].text.lines().count();
        assert!(
            line_count < long_output.len(),
            "output should be truncated, got {line_count} lines for {} input lines",
            long_output.len()
        );
    }
    #[test]
    fn history_no_stored_output_falls_back_to_plain_text() {
        let msgs = tool_use_pair(
            "read",
            serde_json::json!({"path": "/src/main.rs"}),
            "1: fn main() {}",
            false,
        );
        let display = history_to_display(
            &msgs,
            &empty_outputs(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert!(matches!(
            display[0].tool_output.as_deref(),
            Some(ToolOutput::Plain(_))
        ));
        assert!(display[0].text.contains("fn main"));
    }

    #[test_case(false, DisplayRole::Thinking ; "reasoning")]
    #[test_case(true, DisplayRole::Assistant ; "progress_update")]
    fn history_to_display_thinking_blocks(progress_update: bool, role: DisplayRole) {
        let msgs = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "reasoning".into(),
                    signature: None,
                    reasoning_id: None,
                    progress_update,
                },
                ContentBlock::Text {
                    text: "answer".into(),
                },
                ContentBlock::RedactedThinking { data: "x".into() },
            ],
            ..Default::default()
        }];
        let display = history_to_display(
            &msgs,
            &HashMap::new(),
            &ToolOutputLines::default(),
            ClockFormat::Hour24,
        );
        assert_eq!(display.len(), 2);
        assert_eq!(display[0].role, role);
        assert_eq!(display[0].text, "reasoning");
        assert_eq!(display[1].role, DisplayRole::Assistant);
    }

    const RESTORE_OUTPUT: &str = "rendered output";

    fn tool_msg_with_input(tool: &str) -> DisplayMessage {
        let mut msg = DisplayMessage::new(DisplayRole::User, String::new());
        msg.role = DisplayRole::Tool(Box::new(ToolRole {
            id: "t1".into(),
            status: ToolStatus::Success,
            name: tool.into(),
        }));
        msg.tool_raw_input = Some(Arc::new(serde_json::json!({ "q": tool })));
        msg.tool_output = Some(Arc::new(ToolOutput::Plain(RESTORE_OUTPUT.into())));
        msg
    }

    const RESTORE_THEME_GEN: u64 = 7;

    #[test]
    fn restore_item_for_round_trips_fields() {
        let msg = tool_msg_with_input("bash");
        let item = restore_item_for(&msg, ToolOutputLines::default(), RESTORE_THEME_GEN)
            .expect("tool message with input and output must produce a RestoreItem");
        assert_eq!(&*item.tool, "bash");
        assert_eq!(item.tool_use_id, "t1");
        assert!(!item.is_error);
        assert_eq!(item.output, RESTORE_OUTPUT);
        assert_eq!(item.theme_gen, Some(RESTORE_THEME_GEN));
        assert_eq!(item.input, serde_json::json!({ "q": "bash" }));
    }

    #[test]
    fn restore_item_for_skips_structured_outputs_rust_renders() {
        let mut msg = tool_msg_with_input("edit");
        msg.tool_output = Some(Arc::new(edit_output("/src/main.rs")));
        assert!(restore_item_for(&msg, ToolOutputLines::default(), RESTORE_THEME_GEN).is_none());
    }

    #[test]
    fn history_structured_output_produces_no_restore_item() {
        let msgs = tool_use_pair(
            "edit",
            serde_json::json!({"path": "a", "old_string": "x", "new_string": "y"}),
            "edited a",
            false,
        );
        let outputs = HashMap::from([("t1".to_owned(), Arc::new(edit_output("a")))]);
        let tol = ToolOutputLines::default();
        let restorable = |outputs| {
            history_to_display(&msgs, outputs, &tol, ClockFormat::Hour24)
                .iter()
                .filter_map(|msg| restore_item_for(msg, tol, RESTORE_THEME_GEN))
                .count()
        };
        assert_eq!(
            restorable(&outputs),
            0,
            "Rust owns Diff rendering on restore"
        );
        assert_eq!(
            restorable(&empty_outputs()),
            1,
            "text-only history still restores via Lua"
        );
    }

    #[test]
    fn restore_item_for_returns_none_when_data_missing() {
        let tol = ToolOutputLines::default();

        let plain = DisplayMessage::new(DisplayRole::Assistant, "hi".into());
        assert!(restore_item_for(&plain, tol, RESTORE_THEME_GEN).is_none());

        let mut no_input = tool_msg_with_input("bash");
        no_input.tool_raw_input = None;
        assert!(restore_item_for(&no_input, tol, RESTORE_THEME_GEN).is_none());

        let mut no_output = tool_msg_with_input("bash");
        no_output.tool_output = None;
        assert!(restore_item_for(&no_output, tol, RESTORE_THEME_GEN).is_none());
    }

    fn message_rows(chat: &Chat) -> Vec<(&DisplayRole, &str)> {
        (0..chat.message_count())
            .map(|index| {
                let message = chat.message_at(index).unwrap();
                (&message.role, message.text.as_str())
            })
            .collect()
    }

    #[test_case(false ; "manual")]
    #[test_case(true ; "automatic")]
    fn compaction_started_flushes_prior_stream_once(automatic: bool) {
        let mut chat = chat();
        text_delta(&mut chat, REPLY_TEXT);
        chat.hear(AgentEvent::ThinkingDelta {
            text: COMPACTION_THINKING.into(),
        });
        if automatic {
            chat.hear(AgentEvent::AutoCompacting {
                context_size: 0,
                context_window: 0,
            });
        }

        chat.hear(AgentEvent::CompactionStarted);

        assert!(chat.streaming_text_is_empty());
        assert!(chat.streaming_thinking_is_empty());
        assert_eq!(
            message_rows(&chat),
            [
                (&DisplayRole::Thinking, COMPACTION_THINKING),
                (&DisplayRole::Assistant, REPLY_TEXT),
                (&DisplayRole::Assistant, COMPACTING_TEXT),
            ]
        );
    }

    #[test_case(0, 0, 0, None, COMPACTED_ZERO ; "zero")]
    #[test_case(12_400, 148_000, 23_000, None, COMPACTED_CONTEXT ; "typical_context")]
    #[test_case(12_400, 148_000, 23_000, Some(COMPACTION_PLUGIN), COMPACTED_BY_PLUGIN ; "names_the_plugin")]
    fn compaction_done_flushes_streaming_buffers(
        duration_ms: u64,
        context_size_before: u32,
        context_size_after: u32,
        plugin: Option<&str>,
        expected: &str,
    ) {
        let mut chat = chat();
        chat.hear(AgentEvent::CompactionStarted);
        text_delta(&mut chat, COMPACTION_SUMMARY);
        chat.hear(AgentEvent::ThinkingDelta {
            text: COMPACTION_THINKING.into(),
        });
        assert!(!chat.streaming_text_is_empty());
        assert!(!chat.streaming_thinking_is_empty());

        chat.hear(AgentEvent::CompactionDone {
            context_size_before,
            context_size_after,
            context_window: 0,
            summary: COMPACTION_SUMMARY.into(),
            duration_ms,
            plugin: plugin.map(str::to_owned),
        });
        assert!(chat.streaming_text_is_empty());
        assert!(chat.streaming_thinking_is_empty());
        assert_eq!(
            message_rows(&chat),
            [
                (&DisplayRole::Assistant, COMPACTING_TEXT),
                (&DisplayRole::Thinking, COMPACTION_THINKING),
                (&DisplayRole::Assistant, COMPACTION_SUMMARY),
                (&DisplayRole::Notice, expected),
            ]
        );

        text_delta(&mut chat, REPLY_TEXT);
        chat.flush();
        assert_eq!(chat.message_count(), 5);
        assert_eq!(chat.last_message_text(), REPLY_TEXT);
        assert_eq!(chat.last_message_role(), Some(&DisplayRole::Assistant));
    }

    #[test_case(AgentEvent::Error { message: COMPACTION_ERROR.into(), auth: false, totals: RunTotals::default() } ; "error")]
    #[test_case(AgentEvent::Done { usage: Default::default(), cost: None, list_cost: None, context_size: 0, context_window: 0, num_turns: 0, reason: DoneReason::Cancelled } ; "cancelled")]
    fn interrupted_compaction_has_no_success_notice(ending: AgentEvent) {
        let mut chat = chat();
        chat.hear(AgentEvent::CompactionStarted);
        text_delta(&mut chat, COMPACTION_SUMMARY);

        chat.hear(ending);

        assert!(chat.streaming_text_is_empty());
        assert_eq!(
            message_rows(&chat),
            [
                (&DisplayRole::Assistant, COMPACTING_TEXT),
                (&DisplayRole::Assistant, COMPACTION_SUMMARY),
            ]
        );
    }

    /// The transcript keeps growing after the ending, since the subagent chat
    /// stays on screen while the parent turn talks on. A fix aimed at the last
    /// message would eat whatever landed in between.
    #[test]
    fn a_correction_rewrites_the_recorded_bubble_not_the_last_one() {
        let mut chat = chat();
        end(&mut chat, TaskOutcome::Unknown);
        let ending = chat.message_count() - 1;

        chat.show_user_message(USER_TEXT, Vec::new());
        text_delta(&mut chat, REPLY_TEXT);
        chat.flush();
        let before = chat.message_count();

        end(&mut chat, TaskOutcome::Error);

        assert_eq!(chat.message_count(), before);
        let bubble = chat
            .message_at(ending)
            .expect("recorded ending still there");
        assert_eq!(bubble.text, ERROR_TEXT);
        assert_eq!(bubble.role, DisplayRole::Error);
        assert_eq!(
            chat.message_at(ending + 1).map(|m| &m.role),
            Some(&DisplayRole::User)
        );
        assert_eq!(
            chat.message_at(ending + 1).map(|m| m.text.as_str()),
            Some(USER_TEXT)
        );
        assert_eq!(chat.last_message_text(), REPLY_TEXT);
        assert_eq!(chat.last_message_role(), Some(&DisplayRole::Assistant));
    }

    /// The stream is flushed before the ending is pushed, so a reply still in
    /// the buffer keeps its place ahead of it and the recorded index points at
    /// the ending, not at the flushed text.
    #[test]
    fn a_pending_stream_lands_before_the_ending_bubble() {
        let mut chat = chat();
        text_delta(&mut chat, REPLY_TEXT);
        assert!(!chat.streaming_text_is_empty());

        end(&mut chat, TaskOutcome::Unknown);

        assert!(chat.streaming_text_is_empty());
        assert_eq!(chat.message_count(), 2);
        assert_eq!(
            chat.message_at(0).map(|m| m.text.as_str()),
            Some(REPLY_TEXT)
        );
        assert_eq!(chat.last_message_text(), DONE_TEXT);

        end(&mut chat, TaskOutcome::Error);

        assert_eq!(chat.message_count(), 2);
        assert_eq!(
            chat.message_at(0).map(|m| m.text.as_str()),
            Some(REPLY_TEXT)
        );
        assert_eq!(
            chat.message_at(0).map(|m| &m.role),
            Some(&DisplayRole::Assistant)
        );
        assert_eq!(chat.last_message_text(), ERROR_TEXT);
        assert_eq!(chat.last_message_role(), Some(&DisplayRole::Error));
    }

    /// Every order two endings can arrive in. Only the placeholder gives way,
    /// a verdict is never walked back, and no order grows a second bubble.
    #[test_case(TaskOutcome::Unknown, TaskOutcome::Done, DONE_TEXT, DisplayRole::Done, TaskStatus::Done   ; "placeholder_settles_as_done")]
    #[test_case(TaskOutcome::Unknown, TaskOutcome::Error, ERROR_TEXT, DisplayRole::Error, TaskStatus::Error ; "placeholder_corrected_to_error")]
    #[test_case(TaskOutcome::Done, TaskOutcome::Error, DONE_TEXT, DisplayRole::Done, TaskStatus::Done     ; "verdict_survives_late_error")]
    #[test_case(TaskOutcome::Error, TaskOutcome::Done, ERROR_TEXT, DisplayRole::Error, TaskStatus::Error  ; "verdict_survives_late_done")]
    #[test_case(TaskOutcome::Done, TaskOutcome::Done, DONE_TEXT, DisplayRole::Done, TaskStatus::Done      ; "repeated_verdict")]
    #[test_case(TaskOutcome::Unknown, TaskOutcome::Unknown, DONE_TEXT, DisplayRole::Done, TaskStatus::Done ; "repeated_placeholder")]
    fn a_second_ending_never_adds_a_bubble(
        first: TaskOutcome,
        second: TaskOutcome,
        text: &str,
        role: DisplayRole,
        status: TaskStatus,
    ) {
        let mut chat = chat();
        chat.show_user_message(USER_TEXT, Vec::new());
        end(&mut chat, first);
        let count = chat.message_count();

        end(&mut chat, second);

        assert_eq!(chat.message_count(), count);
        assert_eq!(chat.last_message_text(), text);
        assert_eq!(chat.last_message_role(), Some(&role));
        assert_eq!(chat.task_status(), status);
    }

    /// The shape `maki.task.list()` serializes: the main chat is not a task,
    /// and a subagent is one from the moment it starts, working until an
    /// ending lands on it.
    #[test]
    fn only_a_subagent_reports_a_task_and_its_status() {
        let main = chat();
        assert!(main.task_id().is_none());
        assert!(!main.is_finished());

        let mut sub = subagent_chat();
        assert_eq!(sub.task_id().map(|id| &**id), Some(TASK_ID));
        assert_eq!(sub.task_status(), TaskStatus::Working);
        assert!(!sub.is_finished());

        end(&mut sub, TaskOutcome::Error);

        assert!(sub.is_finished());
        assert_eq!(sub.task_status(), TaskStatus::Error);
        assert_eq!(sub.task_id().map(|id| &**id), Some(TASK_ID));
    }

    /// Once its run ends, only another run brings a task back. A woken run
    /// opens with no prompt, and what trails a run says nothing of the next.
    #[test_case(AgentEvent::TextDelta { text: USER_TEXT.into() }, TaskStatus::Working ; "a_run_streams")]
    #[test_case(AgentEvent::ObservationLine { text: USER_TEXT.into(), detail: None, markdown: false, end: None }, TaskStatus::Working ; "a_woken_run_lands_its_notice")]
    #[test_case(AgentEvent::SubagentHistory { tool_use_id: TASK_ID.into(), messages: Vec::new() }, TaskStatus::Idle ; "transcript_trails_the_run")]
    #[test_case(AgentEvent::StreamClosed, TaskStatus::Idle ; "close_trails_the_run")]
    #[test_case(moved_call_ended(), TaskStatus::Idle ; "a_call_it_moved_ends")]
    #[test_case(parts_reported(), TaskStatus::Idle ; "a_call_it_moved_reports_parts")]
    #[test_case(movable_told(), TaskStatus::Idle ; "a_call_tells_if_it_can_move")]
    fn only_a_run_event_brings_an_idle_task_back(event: AgentEvent, status: TaskStatus) {
        let mut sub = subagent_chat();
        sub.plugin = Some(TASK_PLUGIN.into());
        sub.hear(AgentEvent::Error {
            message: ERROR_TEXT.into(),
            auth: false,
            totals: RunTotals::default(),
        });
        assert_eq!(sub.task_status(), TaskStatus::Idle);

        sub.hear(event);

        assert_eq!(sub.task_status(), status);
    }

    fn moved_call_ended() -> AgentEvent {
        AgentEvent::MovedCallEnded {
            id: TASK_ID.into(),
            end: TaskEnd::Finished,
            done: None,
        }
    }

    fn parts_reported() -> AgentEvent {
        AgentEvent::ToolParts {
            id: TASK_ID.into(),
            parts: Vec::new(),
        }
    }

    fn movable_told() -> AgentEvent {
        AgentEvent::ToolMovable {
            id: TASK_ID.into(),
            movable: false,
        }
    }

    const STEER_TEXT: &str = "keep going";

    #[test_case(SteerKind::MessageRewritten, REWRITTEN_PREFIX ; "message_rewritten")]
    #[test_case(SteerKind::MessageDropped, DROPPED_PREFIX ; "message_dropped")]
    #[test_case(SteerKind::Continued, CONTINUED_PREFIX ; "continued")]
    #[test_case(SteerKind::CompactDeferred, COMPACT_DEFERRED_PREFIX ; "compact_deferred")]
    #[test_case(SteerKind::CompactContinued, COMPACT_CONTINUED_PREFIX ; "compact_continued")]
    fn steered_shows_one_prefixed_assistant_message(kind: SteerKind, prefix: &str) {
        let mut chat = chat();
        chat.hear(AgentEvent::Steered {
            kind,
            text: STEER_TEXT.into(),
            item: None,
        });
        assert_eq!(chat.message_count(), 1);
        let text = chat.last_message_text();
        assert!(
            text.starts_with(prefix) && text.ends_with(STEER_TEXT),
            "{text}"
        );
        assert_eq!(chat.last_message_role(), Some(&DisplayRole::Assistant));
    }

    const CALL: &str = "toolu_call";
    const EDIT_CALL: &str = "toolu_edit";
    const TOOL: &str = "bash";
    const COMMAND: &str = "cargo test";
    const DEADLINE: &str = "2m timeout";
    const OUTPUT: &str = "running 3 tests\nok";
    const RECEIPT: &str = "moved to the background";
    const FINAL_OUTPUT: &str = "test result: ok";
    const NOTE: &str = "3 passed";
    const PLUGIN: &str = "automode";
    const OTHER_PLUGIN: &str = "guard";
    const MODEL: &str = "claude-haiku";
    const TURN_USAGE: &str = "1.2k tokens";
    const FILE: &str = "src/main.rs";
    const LINE: &str = "fn main() {}";
    const STALE_REPLY: &str = "Started the bu";
    const RETRY_REASON: &str = "overloaded";
    const STARTED_AT: u64 = 1_000;
    const MOVED_AT: u64 = 5_000;
    const ENDED_AT: u64 = 9_000;
    const ROW_DIFFERS: &str = "the row must show what the agent's own output shows";

    /// What the reader sees of a row, less the marks that follow the clock.
    #[derive(Debug, PartialEq)]
    struct Drawn {
        role: DisplayRole,
        text: String,
        /// `None` on a moved row, which draws its background badge instead.
        annotation: Option<String>,
        header: Option<BufferSnapshot>,
        body: Option<BufferSnapshot>,
        output: Option<Value>,
        images: usize,
        usage: Option<String>,
        truncated_lines: usize,
        moved: bool,
    }

    fn drawn(chat: &mut Chat) -> Vec<Drawn> {
        chat.flush();
        (0..chat.message_count())
            .map(|index| {
                let row = chat.message_at(index).unwrap();
                Drawn {
                    role: row.role.clone(),
                    text: row.text.clone(),
                    annotation: row.annotation.clone().filter(|_| row.background.is_none()),
                    header: row.render_header.clone(),
                    body: row.render_snapshot.clone(),
                    output: row
                        .tool_output
                        .as_ref()
                        .map(|output| serde_json::to_value(output).unwrap()),
                    images: row.images.len(),
                    usage: row.turn_usage.clone(),
                    truncated_lines: row.truncated_lines,
                    moved: row.background.is_some(),
                }
            })
            .collect()
    }

    /// The bill is the App's to hand over.
    fn drawn_from(trace: Vec<AgentEvent>) -> Vec<Drawn> {
        let mut chat = chat();
        chat.set_pending_turn_usage(TURN_USAGE.into());
        for event in trace {
            chat.hear(event);
        }
        drawn(&mut chat)
    }

    fn assistant(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::Assistant,
            content,
            ..Message::default()
        }
    }

    /// One reply as the agent reports it: the turn, then the history.
    fn replied(content: Vec<ContentBlock>) -> [AgentEvent; 2] {
        let turn = TurnCompleteEvent {
            message: assistant(content.clone()),
            usage: Default::default(),
            model: String::new(),
            provider: Default::default(),
            cost: None,
            subsidised_list_cost: None,
            context_size: None,
            context_window: 0,
            stop_reason: None,
            duration_ms: 0,
            ttft_ms: None,
        };
        [
            AgentEvent::TurnComplete(Box::new(turn)),
            AgentEvent::HistoryAppended {
                message: Box::new(assistant(content)),
            },
        ]
    }

    fn started() -> AgentEvent {
        AgentEvent::ToolStart(Box::new(ToolStartEvent {
            id: CALL.into(),
            tool: TOOL.into(),
            summary: COMMAND.into(),
            annotation: Some(DEADLINE.into()),
            input: None,
            raw_input: Some(json!({ "command": COMMAND })),
            render_header: Some(BufferSnapshot::plain_text(COMMAND.into())),
            compact_header: None,
        }))
    }

    fn pending() -> AgentEvent {
        AgentEvent::ToolPending {
            id: CALL.into(),
            name: TOOL.into(),
        }
    }

    fn finished(id: &str, output: ToolOutput) -> ToolDoneEvent {
        ToolDoneEvent::new(id.into(), TOOL.into(), output, false)
    }

    fn done_run() -> AgentEvent {
        AgentEvent::Done {
            usage: Default::default(),
            cost: None,
            list_cost: None,
            context_size: 0,
            context_window: 0,
            num_turns: 1,
            reason: DoneReason::EndTurn,
        }
    }

    /// A call round with {output}, whose result history commits, and a reply.
    fn call_round(body: Option<&str>, output: ToolOutput) -> Vec<AgentEvent> {
        let done = finished(CALL, output);
        let results = || Box::new(tool_results(vec![done.clone()]));
        let mut trace = vec![
            AgentEvent::ThinkingDelta {
                text: COMPACTION_THINKING.into(),
            },
            AgentEvent::TextDelta {
                text: REPLY_TEXT.into(),
            },
            pending(),
        ];
        trace.extend(replied(vec![ContentBlock::tool_use(
            CALL,
            TOOL,
            Value::Null,
        )]));
        trace.push(started());
        if let Some(body) = body {
            let buf = SharedBuf::new();
            buf.set_lines_with_head(vec![SnapshotLine::plain(body.into())], 1);
            trace.push(AgentEvent::LiveToolBuf {
                id: CALL.into(),
                body: Arc::new(buf),
            });
        }
        trace.extend([
            AgentEvent::ToolDone(Box::new(done.clone())),
            AgentEvent::ToolResultsSubmitted { message: results() },
            AgentEvent::HistoryAppended { message: results() },
            AgentEvent::ProgressUpdate {
                text: STEER_TEXT.into(),
            },
            AgentEvent::TextDelta {
                text: REPLY_TEXT.into(),
            },
        ]);
        trace.extend(replied(vec![ContentBlock::image(image())]));
        trace.push(done_run());
        trace
    }

    fn text_output() -> ToolOutput {
        ToolOutput::Plain(OUTPUT.into())
    }

    fn markdown_output() -> ToolOutput {
        ToolOutput::Markdown(TextOutput {
            instructions: Some(vec![InstructionBlock {
                path: FILE.into(),
                content: NOTE.into(),
            }]),
            ..OUTPUT.into()
        })
    }

    /// The image reaches the row with the committed result, not the call.
    fn screenshot_output() -> ToolOutput {
        ToolOutput::Plain(TextOutput {
            images: vec![image()],
            ..OUTPUT.into()
        })
    }

    fn picture_output() -> ToolOutput {
        ToolOutput::Image {
            source: image(),
            text: NOTE.into(),
        }
    }

    fn diff_output() -> ToolOutput {
        ToolOutput::Diff {
            path: FILE.into(),
            before: OUTPUT.into(),
            after: LINE.into(),
            summary: NOTE.into(),
        }
    }

    fn read_output() -> ToolOutput {
        ToolOutput::ReadCode {
            path: FILE.into(),
            start_line: 3,
            lines: vec![LINE.into()],
            total_lines: 7,
            instructions: None,
        }
    }

    fn write_output() -> ToolOutput {
        ToolOutput::WriteCode {
            path: FILE.into(),
            byte_count: LINE.len(),
            lines: vec![LINE.into()],
        }
    }

    fn grep_output() -> ToolOutput {
        ToolOutput::GrepResult {
            entries: vec![GrepFileEntry {
                path: FILE.into(),
                groups: vec![GrepMatchGroup::single(3, LINE)],
            }],
        }
    }

    fn empty_grep_output() -> ToolOutput {
        ToolOutput::GrepResult {
            entries: Vec::new(),
        }
    }

    fn todo_output() -> ToolOutput {
        ToolOutput::TodoList(vec![TodoItem {
            content: NOTE.into(),
            status: TodoStatus::InProgress,
            priority: TodoPriority::High,
        }])
    }

    /// Nothing the row shows gets lost on the way over a `ToolCall`.
    #[test_case(text_output, Some(OUTPUT) ; "text")]
    #[test_case(markdown_output, Some(OUTPUT) ; "markdown_with_instructions")]
    #[test_case(screenshot_output, Some(OUTPUT) ; "image_beside_text")]
    #[test_case(picture_output, None ; "image")]
    #[test_case(diff_output, None ; "diff")]
    #[test_case(read_output, None ; "read")]
    #[test_case(write_output, None ; "write")]
    #[test_case(grep_output, None ; "grep")]
    #[test_case(empty_grep_output, Some(NO_FILES_FOUND) ; "empty_grep")]
    #[test_case(todo_output, None ; "todo")]
    fn a_calls_row_shows_what_the_agents_output_holds(
        output: fn() -> ToolOutput,
        text: Option<&str>,
    ) {
        let annotation = match output().annotation() {
            Some(count) => format!("{DEADLINE} · {count}"),
            None => DEADLINE.into(),
        };
        let expected = Drawn {
            role: DisplayRole::Tool(Box::new(ToolRole {
                id: CALL.into(),
                status: ToolStatus::Success,
                name: TOOL.into(),
            })),
            text: text.map_or(COMMAND.into(), |text| format!("{COMMAND}\n{text}")),
            annotation: Some(annotation),
            header: Some(BufferSnapshot::plain_text(COMMAND.into())),
            body: None,
            output: Some(serde_json::to_value(output()).unwrap()),
            images: 0,
            usage: Some(TURN_USAGE.into()),
            truncated_lines: 0,
            moved: false,
        };

        let rows = drawn_from(call_round(None, output()));

        let row = rows
            .into_iter()
            .find(|row| matches!(row.role, DisplayRole::Tool(_)));
        assert_eq!(row, Some(expected), "{ROW_DIFFERS}");
    }

    #[test]
    fn a_live_body_is_drawn_in_place_of_the_text() {
        let rows = drawn_from(call_round(Some(LINE), text_output()));

        let row = rows
            .iter()
            .find(|row| matches!(row.role, DisplayRole::Tool(_)))
            .expect("the row of the call");
        let body = row.body.as_ref().expect("the body it streamed");
        assert_eq!(body.first_line_text(), LINE);
        assert_eq!(body.head, 1);
        assert_eq!(row.text, COMMAND);
    }

    fn moved_round() -> Vec<AgentEvent> {
        let receipt = ToolDoneEvent {
            backgrounded: true,
            ..finished(CALL, ToolOutput::Plain(RECEIPT.into()))
        };
        vec![
            pending(),
            started(),
            AgentEvent::ToolMovable {
                id: CALL.into(),
                movable: true,
            },
            AgentEvent::ToolDone(Box::new(receipt)),
        ]
    }

    /// The reply cut by the retry is gone, its call failed, and the attempt
    /// after it names its own call by the same id.
    fn retried_round() -> Vec<AgentEvent> {
        let mut trace = vec![
            pending(),
            AgentEvent::TextDelta {
                text: STALE_REPLY.into(),
            },
            AgentEvent::Retry {
                attempt: 1,
                message: RETRY_REASON.into(),
                delay_ms: 0,
            },
        ];
        trace.extend(call_round(None, text_output()));
        trace
    }

    fn host_lines() -> Vec<AgentEvent> {
        vec![
            AgentEvent::TextDelta {
                text: REPLY_TEXT.into(),
            },
            AgentEvent::Notice {
                text: NOTICE_LINE.into(),
            },
            AgentEvent::ObservationLine {
                text: NOTICE_LINE.into(),
                detail: Some(NOTICE_BODY.into()),
                markdown: true,
                end: Some(TaskEnd::Lost),
            },
            AgentEvent::Steered {
                kind: SteerKind::MessageDropped,
                text: STEER_TEXT.into(),
                item: None,
            },
        ]
    }

    /// A row by what it is and the first line it says.
    #[derive(Debug, PartialEq)]
    enum Row {
        Call(ToolStatus),
        Said(DisplayRole, &'static str),
    }

    const ROUND: &[Row] = &[
        Row::Said(DisplayRole::Thinking, COMPACTION_THINKING),
        Row::Said(DisplayRole::Assistant, REPLY_TEXT),
        Row::Call(ToolStatus::Success),
        Row::Said(DisplayRole::Assistant, STEER_TEXT),
        Row::Said(DisplayRole::Assistant, REPLY_TEXT),
        Row::Said(DisplayRole::Assistant, IMAGE_PLACEHOLDER),
    ];
    const HOST_LINES: &[Row] = &[
        Row::Said(DisplayRole::Assistant, REPLY_TEXT),
        Row::Said(DisplayRole::Notice, NOTICE_LINE),
        Row::Said(DisplayRole::Notice, NOTICE_LINE),
        Row::Said(DisplayRole::Assistant, DROPPED_PREFIX),
    ];

    #[test_case(call_round(None, text_output()), &[], ROUND ; "a_call_round")]
    #[test_case(call_round(Some(LINE), text_output()), &[], ROUND ; "a_call_with_a_live_body")]
    #[test_case(retried_round(), &[Row::Call(ToolStatus::Error)], ROUND ; "a_retry_drops_what_streamed")]
    #[test_case(moved_round(), &[], &[Row::Call(ToolStatus::Success)] ; "a_moved_call")]
    #[test_case(host_lines(), &[], HOST_LINES ; "lines_of_the_host")]
    fn a_trace_draws_its_rows_in_order(trace: Vec<AgentEvent>, first: &[Row], then: &[Row]) {
        let rows: Vec<(DisplayRole, String)> = drawn_from(trace)
            .into_iter()
            .map(|row| (row.role, row.text))
            .collect();

        assert_eq!(rows.len(), first.len() + then.len(), "{rows:?}");
        for ((role, text), expected) in rows.iter().zip(first.iter().chain(then)) {
            match (role, expected) {
                (DisplayRole::Tool(tool), Row::Call(status)) => assert_eq!(tool.status, *status),
                (_, expected) => assert_eq!(
                    Some((role, text.lines().next().unwrap_or_default())),
                    match expected {
                        Row::Said(role, line) => Some((role, *line)),
                        Row::Call(_) => None,
                    }
                ),
            }
        }
    }

    #[test]
    fn a_streak_of_nudges_is_one_notice() {
        let mut chat = chat();
        for _ in 0..2 {
            chat.hear(AgentEvent::Nudge);
        }
        let [(role, _)] = message_rows(&chat)[..] else {
            panic!("{:?}", message_rows(&chat));
        };
        assert_eq!(role, &DisplayRole::Notice);
    }

    #[test_case(None, &[(DisplayRole::User, USER_TEXT)] ; "a_subagent_read_it")]
    #[test_case(Some(QueueItemId(CALL.into())), &[] ; "a_queued_item_the_app_draws")]
    fn a_message_read_mid_run_is_the_users(
        item: Option<QueueItemId>,
        expected: &[(DisplayRole, &str)],
    ) {
        let mut chat = subagent_chat();
        let steered = SessionEvent::Steered {
            kind: WireSteer::Interrupted,
            text: USER_TEXT.into(),
            item,
        };
        chat.draw(&steered);

        let rows: Vec<(DisplayRole, &str)> = message_rows(&chat)
            .into_iter()
            .map(|(role, text)| (role.clone(), text))
            .collect();
        assert_eq!(rows, expected);
    }

    fn wire_call(status: WireStatus) -> ToolCall {
        ToolCall {
            id: ToolCallId(CALL.into()),
            tool: TOOL.into(),
            status,
            summary: Some(COMMAND.into()),
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: false,
            parts: Vec::new(),
            output: None,
            header: None,
            duration_ms: None,
            moved_at: None,
            ended_at: None,
        }
    }

    fn with_output(call: ToolCall, text: &str) -> ToolCall {
        ToolCall {
            output: Some(Arc::new(ToolOutput::Plain(text.into()))),
            ..call
        }
    }

    fn receipt() -> ToolCall {
        ToolCall {
            backgrounded: true,
            moved_at: Some(MOVED_AT),
            ..with_output(wire_call(WireStatus::Done), RECEIPT)
        }
    }

    fn ended(status: WireStatus) -> ToolCall {
        ToolCall {
            moved_at: Some(MOVED_AT),
            ended_at: Some(ENDED_AT),
            ..with_output(wire_call(status), FINAL_OUTPUT)
        }
    }

    fn show(chat: &mut Chat, call: &ToolCall) {
        chat.tool_call(call, CallFacts::default());
    }

    fn row_status(chat: &Chat) -> ToolStatus {
        match chat.tool_message(CALL).map(|row| row.role) {
            Some(DisplayRole::Tool(tool)) => tool.status,
            other => panic!("expected the row of the call, got {other:?}"),
        }
    }

    #[test_case(WireStatus::Done, BackgroundOutcome::Done ; "finished")]
    #[test_case(WireStatus::Error, BackgroundOutcome::Error ; "failed")]
    #[test_case(WireStatus::Cancelled, BackgroundOutcome::Cancelled ; "stopped")]
    #[test_case(WireStatus::Lost, BackgroundOutcome::Lost ; "lost")]
    fn a_moved_row_keeps_its_receipt_and_learns_the_outcome(
        status: WireStatus,
        outcome: BackgroundOutcome,
    ) {
        let mut chat = chat();
        for call in [wire_call(WireStatus::Running), receipt(), ended(status)] {
            show(&mut chat, &call);
        }

        let row = chat.tool_message(CALL).unwrap();
        assert!(row.text.contains(RECEIPT), "{}", row.text);
        assert_eq!(row.background.unwrap().outcome, Some(outcome));
        assert!(chat.running_calls().is_empty());
    }

    /// The tab of a moved call: a copy of the row it left, from before the
    /// receipt.
    fn task_tab() -> Fed {
        let mut origin = chat();
        show(&mut origin, &wire_call(WireStatus::Running));
        let mut tab = Fed::new(Some(CALL), COMMAND, None);
        tab.backs_moved_call = true;
        tab.load_messages(vec![origin.tool_message(CALL).unwrap()]);
        tab
    }

    #[test]
    fn the_tab_of_a_moved_call_shows_its_final_result() {
        let mut tab = task_tab();
        assert_eq!(row_status(&tab), ToolStatus::InProgress);

        tab.moved_call_ended(&ended(WireStatus::Done), CallFacts::default());

        assert_eq!(row_status(&tab), ToolStatus::Success);
        let row = tab.tool_message(CALL).unwrap();
        assert!(row.text.contains(FINAL_OUTPUT), "{}", row.text);
        assert!(!tab.has_background_badge(CALL));
    }

    /// An adopted subagent's tab is its transcript, not the call's row.
    #[test]
    fn a_moved_subagents_transcript_gets_no_row_of_its_call() {
        let mut tab = task_tab();
        tab.load_messages(Vec::new());
        tab.moved_call_ended(&ended(WireStatus::Done), CallFacts::default());
        assert_eq!(tab.message_count(), 0);
    }

    #[test]
    fn upserts_replace_the_notes_instead_of_adding_up() {
        let mut chat = chat();
        let subagent = Subagent {
            origin: Origin {
                parent_tool_call: ToolCallId(CALL.into()),
                child: SessionId(TASK_ID.into()),
                depth: 1,
            },
            name: SUBAGENT_NAME.into(),
            prompt: None,
            model: Some(MODEL.into()),
            parent_call: None,
            options: None,
            started_at: STARTED_AT,
            context_tokens: None,
            ended: None,
            plugin: None,
        };
        let facts = CallFacts {
            subagent: Some(&subagent),
            stored: None,
        };
        let noted = |annotation: &str| ToolCall {
            annotation: Some(annotation.into()),
            allowed_by: Some(format!("{PLUGIN} · {OTHER_PLUGIN}")),
            ..wire_call(WireStatus::Running)
        };
        chat.tool_call(&noted(DEADLINE), facts);
        chat.tool_call(&noted(NOTE), facts);

        let row = chat.tool_message(CALL).unwrap();
        assert_eq!(row.text, SUBAGENT_NAME);
        assert_eq!(
            row.annotation,
            Some(format!(
                "{MODEL} · {NOTE} · {ALLOWED_BY} {PLUGIN} · {ALLOWED_BY} {OTHER_PLUGIN}"
            ))
        );
    }

    /// A retry can name its calls by the ids of the attempt it replaces, and
    /// those are new ones. Anything else said of a settled call must not make
    /// its row spin again.
    #[test_case(WireStatus::Pending, 2, ToolStatus::InProgress ; "named_again")]
    #[test_case(WireStatus::Running, 1, ToolStatus::Success ; "a_late_upsert")]
    fn only_a_new_call_runs_again_under_a_settled_id(
        status: WireStatus,
        rows: usize,
        expected: ToolStatus,
    ) {
        let mut chat = chat();
        show(&mut chat, &wire_call(WireStatus::Running));
        show(&mut chat, &with_output(wire_call(WireStatus::Done), OUTPUT));

        show(&mut chat, &wire_call(status));

        assert_eq!(chat.message_count(), rows);
        assert_eq!(row_status(&chat), expected);
    }

    #[test]
    fn a_later_upsert_keeps_the_images_the_result_brought() {
        let mut chat = chat();
        let done = with_output(wire_call(WireStatus::Done), OUTPUT);
        show(&mut chat, &wire_call(WireStatus::Running));
        show(&mut chat, &done);
        let output = ToolOutput::Plain(TextOutput {
            images: vec![image()],
            ..OUTPUT.into()
        });
        chat.committed(&tool_results(vec![finished(CALL, output)]));
        show(&mut chat, &done);

        let row = chat.tool_message(CALL).unwrap();
        assert_eq!(row.tool_output.unwrap().images().len(), 1);
    }

    /// The link outlived its result, as after a repair of the history.
    #[test]
    fn an_image_whose_call_has_no_result_goes_to_no_row() {
        let mut chat = chat();
        show(&mut chat, &wire_call(WireStatus::Running));
        show(&mut chat, &with_output(wire_call(WireStatus::Done), OUTPUT));
        chat.committed(&Message {
            content: vec![
                ContentBlock::tool_result(EDIT_CALL, OUTPUT, false),
                ContentBlock::Image {
                    source: image(),
                    tool_use_id: Some(CALL.into()),
                },
            ],
            ..Message::default()
        });

        let row = chat.tool_message(CALL).unwrap();
        assert!(row.tool_output.unwrap().images().is_empty());
        assert_eq!(chat.message_count(), 1);
    }

    const TEST_ITEM_LABEL: &str = "monitor";
    const TEST_ITEM_TITLE: &str = "watch tests";
    const TEST_ITEM_DETAIL: &str = "exited (code 0)";

    fn chat_item(status: ChatItemStatus, detail: Option<String>) -> ChatItem {
        ChatItem {
            id: format!("{TEST_ITEM_LABEL}:1").into(),
            label: TEST_ITEM_LABEL.into(),
            title: TEST_ITEM_TITLE.into(),
            status,
            detail,
        }
    }

    fn item_role(chat: &Chat, index: usize) -> (&PluginItemRole, &str) {
        let msg = chat.messages_panel.message_at(index).unwrap();
        let DisplayRole::PluginItem(item) = &msg.role else {
            panic!("expected a plugin item");
        };
        (item, &msg.text)
    }

    #[test]
    fn chat_item_running_creates_its_own_row() {
        let mut chat = chat();
        chat.apply_chat_item(&chat_item(ChatItemStatus::Running, None));
        let (role, text) = item_role(&chat, 0);
        assert_eq!(&*role.name, TEST_ITEM_LABEL);
        assert_eq!(role.status, ChatItemStatus::Running);
        assert_eq!(text, TEST_ITEM_TITLE);
    }

    #[test]
    fn chat_item_done_closes_with_the_detail() {
        let mut chat = chat();
        chat.apply_chat_item(&chat_item(ChatItemStatus::Running, None));
        chat.apply_chat_item(&chat_item(
            ChatItemStatus::Done,
            Some(TEST_ITEM_DETAIL.into()),
        ));
        assert_eq!(
            chat.messages_panel.message_count(),
            1,
            "done updates in place"
        );
        let (role, text) = item_role(&chat, 0);
        assert_eq!(role.status, ChatItemStatus::Done);
        assert_eq!(text, TEST_ITEM_DETAIL);
    }

    #[test]
    fn chat_item_failed_marks_the_item_as_failed() {
        let mut chat = chat();
        chat.apply_chat_item(&chat_item(ChatItemStatus::Running, None));
        chat.apply_chat_item(&chat_item(ChatItemStatus::Failed, None));
        let (role, _) = item_role(&chat, 0);
        assert_eq!(role.status, ChatItemStatus::Failed);
    }

    #[test]
    fn a_terminal_chat_item_creates_the_row_when_running_was_never_shown() {
        let mut chat = chat();
        chat.apply_chat_item(&chat_item(
            ChatItemStatus::Done,
            Some(TEST_ITEM_DETAIL.into()),
        ));
        assert_eq!(chat.messages_panel.message_count(), 1);
        let (role, text) = item_role(&chat, 0);
        assert_eq!(role.status, ChatItemStatus::Done);
        assert_eq!(text, TEST_ITEM_DETAIL);
    }

    #[test]
    fn chat_item_cancelled_marks_the_item_as_cancelled() {
        let mut chat = chat();
        chat.apply_chat_item(&chat_item(ChatItemStatus::Running, None));
        chat.apply_chat_item(&chat_item(ChatItemStatus::Cancelled, None));
        let (role, _) = item_role(&chat, 0);
        assert_eq!(role.status, ChatItemStatus::Cancelled);
    }
}
