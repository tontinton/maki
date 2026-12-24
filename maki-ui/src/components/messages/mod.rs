mod call;
mod render;
mod scroll;
mod segment;
mod selection;
#[cfg(test)]
mod tests;

pub use self::call::{CallFacts, CallRow};
pub use self::scroll::ScrollPos;

use self::render::RenderCursor;
use self::scroll::Layout;
use self::segment::{Segment, SegmentCache, body_width};

use super::tool_display::{
    MOVABLE_HINT, RenderCtx, RoleStyle, ToolLines, append_right_info, assistant_style,
    build_instructions_lines, build_tool_lines, done_style, error_style, format_timestamp_now,
    hint_columns, instructions_search_text, notice_style, outcome_glyph, replace_header,
    search_text_for, thinking_style, truncate_to_header, user_style,
};
use super::{
    BackgroundBadge, BackgroundOutcome, DisplayMessage, DisplayRole, IMAGE_PLACEHOLDER,
    NoticeDetail, PluginItemRole, ToolRole, ToolStatus, code_view::SectionFlags,
};
use crate::animation::spinner_str;
use crate::components::keybindings::key;
use crate::markdown::{hr_line, plain_lines, text_to_lines, truncate_output};
use crate::render_worker::RenderWorker;
use crate::selection::{DocPos, RowPos, Selection};
use crate::splash::{ColorTransition, Splash};
use crate::terminal_image;
use crate::theme;
use crate::update;
use maki_config::{ClockFormat, ThinkingLines, ToolOutputLines, UiConfig};
use ratatui_image::picker::Picker;

use std::collections::{HashMap, HashSet, VecDeque};
use std::mem;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::scrollbar::{self, render_vertical_scrollbar};
use super::streaming_content::StreamingContent;
use super::thinking;
use maki_agent::types::append_annotation;
use maki_agent::{
    BufWatch, BufferSnapshot, EventSender, ImageSource, InstructionBlock, NO_FILES_FOUND,
    SharedBuf, ToolDoneEvent, ToolOutput, ToolStartEvent,
};
use maki_lua::{
    ChatItem, ChatItemStatus, Documents, EventHandle, LuaCommandInfo, WARM_TOOL_CAP, WinView,
    snapshot_line,
};
use maki_protocol::{ToolBodyPatch, splice_lines};
use maki_storage::id::{MakiId, SessionRef};

use ratatui::Frame;
use ratatui::layout::Rect;

use crate::repaint::{Cadence, Dirty};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use tracing::warn;

const REFLOW_MARGIN_VIEWPORTS: u32 = 1;
/// How far outside the drawn range an image keeps its encoded protocol.
const IMAGE_KEEP_MARGIN_SEGMENTS: usize = 8;
/// A click on transcript thinking expands or collapses it.
const CLICKABLE: bool = true;
const NOTICE_COLLAPSED_MARK: &str = " ▸";
const NOTICE_EXPANDED_MARK: &str = " ▾";
const NOTICE_DETAIL_DIM: f32 = 0.25;
/// What a click in the transcript asks of the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickOutcome {
    None,
    Handled,
    /// A moved row: open its task tab.
    OpenTask(String),
    /// A running row's hint: move only this call.
    MoveCall(String),
}

#[derive(Clone, Copy)]
pub struct PromptProgress {
    pub processed: u32,
    pub total: u32,
    pub cache: u32,
}

pub struct MessagesPanel {
    messages: Vec<DisplayMessage>,
    streaming_thinking: StreamingContent,
    streaming_text: StreamingContent,
    started_at: Instant,
    scroll: ScrollPos,
    auto_scroll: bool,
    viewport_height: u16,
    viewport_width: u16,
    cache: SegmentCache,
    hl_worker: RenderWorker,
    image_picker: Option<Picker>,
    inline_images: bool,
    image_generation: u64,
    theme_generation: u64,
    highlight_segment: Option<usize>,
    idle_splash: Splash,
    accent: ColorTransition,
    expanded_tools: HashMap<String, SectionFlags>,
    /// Per-tool log of post-completion click rows, replayed on restore.
    lua_clicks: HashMap<String, Vec<usize>>,
    /// Bufs of the calls on screen, so what a warm click writes to a finished
    /// one shows, whose body nobody streams any more. Purely local: every
    /// finished-tool click carries a restore fallback, so we never track the
    /// runtime's warm cache.
    watched_bufs: VecDeque<(String, BufWatch)>,
    /// Rows whose body [`Self::tool_body`] changed since they were last
    /// built. A chatty call patches many times a frame, so [`Self::view`]
    /// builds each once.
    patched_bodies: HashSet<String>,
    /// Rows whose body is the host's, patch by patch since a `Replace`. See
    /// [`Self::needs_whole_body`].
    host_bodies: HashSet<String>,
    #[cfg(test)]
    rebuilds: usize,
    tool_output_lines: ToolOutputLines,
    lua_event_handle: EventHandle,
    restore_event_tx: Option<EventSender>,
    /// Calls whose restore waits until their segment nears the viewport, so
    /// loading a long transcript costs what is on screen, not every call in
    /// it. Ids only: the item is built when it goes out, so the output of a
    /// call nobody scrolls to is never copied.
    pending_restores: HashSet<String>,
    thinking_lines: ThinkingLines,
    /// The reader's click on the live thinking, handed to its message by
    /// [`Self::flush_thinking`].
    live_thinking_expanded: bool,
    clock_format: ClockFormat,
    /// One re-bake per tool per generation; `snapshot_theme_gen`
    /// only bumps when colors actually land.
    rebake_requested: HashMap<String, u64>,
    prompt_progress: Option<PromptProgress>,
    /// The chat this panel shows, stamped on every restore it requests so a
    /// plugin files the call where the live one went.
    session_id: Option<SessionRef>,
    task_id: Option<Arc<str>>,
    /// Where the streaming segments start. `view` drops and rebuilds them
    /// every frame, so they always sit at the end of the cache.
    live_start: usize,
}

impl MessagesPanel {
    pub fn new(ui_config: UiConfig, lua_event_handle: EventHandle) -> Self {
        let thinking = thinking_style();
        let assistant = assistant_style();
        let ms = ui_config.typewriter_ms_per_char;
        Self {
            messages: Vec::new(),
            streaming_thinking: StreamingContent::new(
                thinking.label,
                thinking.text_style,
                thinking.label_style(),
                ms,
            ),
            streaming_text: StreamingContent::new(
                assistant.label,
                assistant.text_style,
                assistant.label_style(),
                ms,
            ),
            started_at: Instant::now(),
            scroll: ScrollPos::default(),
            auto_scroll: true,
            viewport_height: 24,
            viewport_width: crossterm::terminal::size().map_or(80, |(w, _)| w.saturating_sub(1)),
            cache: SegmentCache::new(),
            hl_worker: RenderWorker::new(),
            image_picker: terminal_image::picker(ui_config.inline_images),
            inline_images: ui_config.inline_images,
            image_generation: terminal_image::generation(),
            theme_generation: theme::generation(),
            highlight_segment: None,
            idle_splash: Splash::new(ui_config.splash_animation),
            accent: ColorTransition::new(theme::current().mode_build),
            expanded_tools: HashMap::new(),
            lua_clicks: HashMap::new(),
            watched_bufs: VecDeque::new(),
            patched_bodies: HashSet::new(),
            host_bodies: HashSet::new(),
            #[cfg(test)]
            rebuilds: 0,
            tool_output_lines: ui_config.tool_output_lines,
            lua_event_handle,
            restore_event_tx: None,
            pending_restores: HashSet::new(),
            thinking_lines: ui_config.thinking_lines,
            live_thinking_expanded: false,
            clock_format: ui_config.clock_format,
            rebake_requested: HashMap::new(),
            prompt_progress: None,
            session_id: None,
            task_id: None,
            live_start: 0,
        }
    }

    pub fn set_restore_channel(&mut self, event_tx: Option<EventSender>) {
        self.restore_event_tx = event_tx;
    }

    pub(crate) fn set_chat(&mut self, session_id: MakiId, task_id: Option<Arc<str>>) {
        self.session_id = Some(SessionRef::from(session_id));
        self.task_id = task_id;
    }

    pub(crate) fn session_id(&self) -> Option<MakiId> {
        self.session_id.as_ref().map(SessionRef::id)
    }

    fn stamp_chat(&self, item: &mut maki_lua::RestoreItem) {
        item.session_id = self.session_id.clone();
        item.task_id = self.task_id.clone();
    }

    pub(crate) fn task_id(&self) -> Option<&Arc<str>> {
        self.task_id.as_ref()
    }

    /// The tail goes out now, because a loaded chat opens pinned to the bottom
    /// and the restore spinner waits for what is sent before it. A call takes
    /// at least a row, so a viewport's worth fills the screen. If the panel
    /// guessed its height short, the first frame sends the rest.
    pub(crate) fn request_restores(&mut self) {
        self.defer_restores();
        let tail: Vec<String> = self
            .tool_ids()
            .rev()
            .take(usize::from(self.viewport_height))
            .map(str::to_owned)
            .collect();
        for id in tail {
            self.pending_restores.remove(&id);
            self.send_restore(&id);
        }
    }

    pub(crate) fn defer_restores(&mut self) {
        self.pending_restores = self.tool_ids().map(str::to_owned).collect();
    }

    pub(crate) fn tool_ids(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.messages.iter().filter_map(|msg| match &msg.role {
            DisplayRole::Tool(role) => Some(role.id.as_str()),
            _ => None,
        })
    }

    fn send_restore(&self, tool_id: &str) {
        let (Some(tx), Some(mut item)) = (&self.restore_event_tx, self.lua_restore_item(tool_id))
        else {
            return;
        };
        item.reason = maki_lua::RestoreReason::Load;
        self.lua_event_handle.request_restore(item, tx.clone());
    }

    /// Hands back the index of the message, which [`Self::replace`] needs to
    /// correct it later.
    pub fn push(&mut self, msg: DisplayMessage) -> usize {
        self.messages.push(msg);
        self.messages.len() - 1
    }

    /// Drops the whole segment cache, so keep it for one-off corrections and
    /// never for streaming. Marking the message stale is not enough: only the
    /// segments the viewport reaches get reflowed, so a fix above it would
    /// keep painting the old bubble.
    pub fn replace(&mut self, index: usize, msg: DisplayMessage) {
        let Some(slot) = self.messages.get_mut(index) else {
            return;
        };
        *slot = msg;
        self.cache.clear();
    }

    pub fn load_messages(&mut self, msgs: Vec<DisplayMessage>) {
        self.messages = msgs;
        self.cache.clear();
        self.expanded_tools.clear();
        self.lua_clicks.clear();
        self.watched_bufs.clear();
        self.patched_bodies.clear();
        self.host_bodies.clear();
        self.rebake_requested.clear();
        self.pending_restores.clear();
        self.highlight_segment = None;
        self.live_thinking_expanded = false;
    }

    pub fn remove_bubble(&mut self, text: &str) {
        let mut newest_first = self.messages.iter().rev();
        let is_bubble = |row: &DisplayMessage| row.role == DisplayRole::User && row.text == text;
        if let Some(behind) = newest_first.position(is_bubble) {
            self.messages.remove(self.messages.len() - 1 - behind);
            self.cache.clear();
            self.highlight_segment = None;
        }
    }

    pub fn thinking_delta(&mut self, text: &str) {
        self.streaming_thinking.push(text);
    }

    pub fn text_delta(&mut self, text: &str) {
        self.flush_thinking();
        self.streaming_text.push(text);
    }

    pub fn progress_update(&mut self, text: String) {
        self.flush();
        self.messages
            .push(DisplayMessage::new(DisplayRole::Assistant, text));
    }

    /// A running row for a call the transcript does not show yet. Hands back
    /// its index.
    fn open_row(&mut self, id: String, tool: Arc<str>) -> usize {
        self.flush();
        self.host_bodies.remove(&id);
        let role = DisplayRole::Tool(Box::new(ToolRole {
            id,
            status: ToolStatus::InProgress,
            name: tool,
        }));
        let mut msg = DisplayMessage::new(role, String::new());
        msg.timestamp = Some(format_timestamp_now(self.clock_format));
        self.push(msg)
    }

    pub fn tool_start(&mut self, event: ToolStartEvent) {
        let index = self.open_row(event.id, event.tool);
        let msg = &mut self.messages[index];
        msg.text = event.summary;
        msg.tool_input = event.input.map(Arc::new);
        msg.tool_raw_input = event.raw_input.map(Arc::new);
        msg.annotation = event.annotation;
        msg.render_header = event.render_header;
    }

    /// The call's whole state, replacing what its row showed of the last one.
    /// A retry can name its calls by the ids of the attempt it replaces, whose
    /// rows failed, so a pending call opens a row of its own below what the
    /// retry said before it. A settled row never runs again, and a call first
    /// heard of by its result gets none.
    pub fn tool_call(&mut self, call: CallRow) {
        let CallRow {
            id,
            tool,
            pending,
            status,
            summary,
            header,
            annotation,
            raw_input,
            output,
            badge,
        } = call;
        let known = self
            .tool_index(&id)
            .filter(|&index| !pending || self.is_in_progress(index));
        let index = match known {
            Some(index) => index,
            // It ran inside another call, whose row is the one to see.
            None if status != ToolStatus::InProgress => return,
            None => self.open_row(id.clone(), Arc::clone(&tool)),
        };
        let max_output_lines = self.tool_output_lines.get(&tool);
        let theme_generation = self.theme_generation;
        let msg = &mut self.messages[index];
        let ended = badge.as_ref().and_then(|badge| badge.outcome);
        let moved = badge.is_some();
        // The row a call moved out of keeps its receipt. The final result is
        // the task tab's to show, and a stop that was drawn already stands.
        if let (Some(shown), Some(outcome)) = (&mut msg.background, ended) {
            shown.outcome.get_or_insert(outcome);
            self.rebuild_tool_segment(&id);
            return;
        }
        if let DisplayRole::Tool(row) = &mut msg.role {
            row.name = tool;
            if status != ToolStatus::InProgress {
                row.status = status;
                msg.movable = false;
            }
        }
        msg.text = summary;
        msg.annotation = annotation;
        if header.is_some() {
            msg.render_header = header;
            msg.snapshot_theme_gen = theme_generation;
        }
        if raw_input.is_some() {
            msg.tool_raw_input = raw_input;
        }
        if msg.background.is_none() {
            msg.background = badge;
        }
        if let Some(mut output) = output {
            if let Some(shown) = &msg.tool_output {
                add_images(&mut output, shown.images());
            }
            let fell_back = show_output(msg, output, max_output_lines);
            if fell_back && !moved && self.watching(&id) {
                // The plugin streamed a body but none ever landed: this is
                // the raw llm_output glitch users report.
                warn!(
                    tool_id = %id,
                    ?status,
                    "live buf had no body when the call ended, falling back to llm_output"
                );
            }
        }
        self.rebuild_tool_segment(&id);
    }

    /// A change to the body of `tool_id`, a call's or a part's. It extends the
    /// row's own lines in place, so a long output is never copied per patch.
    pub fn tool_body(&mut self, tool_id: &str, patch: &ToolBodyPatch) {
        let theme_generation = self.theme_generation;
        let Some(msg) = self.find_tool_msg_mut(tool_id) else {
            return;
        };
        match patch {
            ToolBodyPatch::Append { lines } => {
                let body = msg.render_snapshot.get_or_insert_default();
                Arc::make_mut(&mut body.lines).extend(lines.iter().cloned().map(snapshot_line));
            }
            ToolBodyPatch::Replace { head, lines } => {
                msg.render_snapshot = Some(BufferSnapshot {
                    lines: Arc::new(lines.iter().cloned().map(snapshot_line).collect()),
                    head: *head as usize,
                });
            }
            ToolBodyPatch::Splice {
                head,
                start,
                end,
                lines,
            } => {
                let body = msg.render_snapshot.get_or_insert_default();
                body.head = *head as usize;
                let lines = lines.iter().cloned().map(snapshot_line);
                splice_lines(Arc::make_mut(&mut body.lines), *start, *end, lines);
            }
            ToolBodyPatch::Unknown(_) => return,
        }
        truncate_to_header(&mut msg.text);
        msg.snapshot_theme_gen = theme_generation;
        // A reply can bring a body of its own, which what the buf held before
        // must not overwrite.
        if matches!(patch, ToolBodyPatch::Replace { .. }) {
            if let Some((_, watch)) = self.watched_bufs.iter_mut().find(|(id, _)| id == tool_id) {
                let _ = watch.changed();
            }
            if !self.host_bodies.contains(tool_id) {
                self.host_bodies.insert(tool_id.to_owned());
            }
        }
        if !self.patched_bodies.contains(tool_id) {
            self.patched_bodies.insert(tool_id.to_owned());
        }
    }

    /// Whether the row of `tool_id` shows a body the host's next patch does not
    /// start from, so it needs the whole one: a restore or a click wrote it, or
    /// the row is new.
    pub fn needs_whole_body(&self, tool_id: &str) -> bool {
        !self.host_bodies.contains(tool_id) && self.tool_index(tool_id).is_some()
    }

    /// Takes the body off the row of `tool_id`, and lets go of the buf that
    /// would bring it back.
    pub fn drop_tool_body(&mut self, tool_id: &str) {
        self.stop_watching(tool_id);
        self.host_bodies.remove(tool_id);
        let body = self
            .find_tool_msg_mut(tool_id)
            .and_then(|msg| msg.render_snapshot.take());
        if body.is_some() {
            self.rebuild_tool_segment(tool_id);
        }
    }

    /// The images the committed result of `tool_id` names as the call's.
    pub fn attach_images(&mut self, tool_id: &str, images: &[ImageSource]) {
        self.update_tool(tool_id, |msg| {
            if let Some(output) = &mut msg.tool_output {
                add_images(output, images);
            }
        });
    }

    pub fn tool_output(&mut self, tool_id: &str, content: &str) {
        let Some(msg) = self
            .messages
            .iter_mut()
            .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))
        else {
            return;
        };
        let tool_name = msg.role.tool_name().unwrap_or("");
        truncate_to_header(&mut msg.text);
        let truncated = truncate_output(content, self.tool_output_lines.get(tool_name));
        msg.truncated_lines = truncated.skipped;
        msg.text.push('\n');
        msg.text.push_str(&truncated.kept);
        msg.live_output = Some(content.to_owned());
        self.rebuild_tool_segment(tool_id);
    }

    pub fn tool_done(&mut self, event: ToolDoneEvent) {
        if let Some(msg) = self.find_tool_msg_mut(&event.id) {
            if let DisplayRole::Tool(t) = &mut msg.role {
                t.status = if event.is_error {
                    ToolStatus::Error
                } else {
                    ToolStatus::Success
                };
            }
            msg.movable = false;
        }
        let max_output_lines = self.tool_output_lines.get(&event.tool);
        let Some(msg) = self.find_tool_msg_mut(&event.id) else {
            return;
        };
        let done_annotation = event
            .annotation
            .as_deref()
            .map(str::to_owned)
            .or_else(|| event.output.annotation());
        if let Some(suffix) = &done_annotation {
            append_annotation(&mut msg.annotation, suffix);
        }

        show_output(msg, event.output, max_output_lines);
        self.rebuild_tool_segment(&event.id);
    }

    /// Ends a row no result will reach.
    pub fn settle_tool(&mut self, tool_id: &str, status: ToolStatus) {
        self.update_tool(tool_id, |msg| {
            if let DisplayRole::Tool(tool) = &mut msg.role {
                tool.status = status;
            }
        });
    }

    /// A plugin's own item: it starts running, and its title may track
    /// progress while it runs. It is not a tool call, so a turn settling or
    /// an Esc leaves it alone.
    pub fn plugin_item_start(&mut self, item: &ChatItem) {
        if let Some(index) = self.plugin_item_index(&item.id) {
            let Some(msg) = self.messages.get_mut(index) else {
                return;
            };
            if let DisplayRole::PluginItem(role) = &mut msg.role {
                role.status = ChatItemStatus::Running;
                role.name = Arc::clone(&item.label);
            }
            msg.text = item.title.clone();
            self.reflow_msg_segment(index);
            return;
        }
        self.flush();
        let msg = DisplayMessage::new(
            DisplayRole::PluginItem(Box::new(PluginItemRole {
                id: item.id.to_string(),
                status: ChatItemStatus::Running,
                name: Arc::clone(&item.label),
            })),
            item.title.clone(),
        );
        self.messages.push(msg);
    }

    /// Closes a plugin's item. A terminal call for an id the transcript
    /// never showed creates the item already closed, so a job that finished
    /// before its running call reached the screen still gets a row.
    pub fn plugin_item_finish(&mut self, item: &ChatItem) {
        if self.plugin_item_index(&item.id).is_none() {
            self.flush();
            let msg = DisplayMessage::new(
                DisplayRole::PluginItem(Box::new(PluginItemRole {
                    id: item.id.to_string(),
                    status: item.status,
                    name: Arc::clone(&item.label),
                })),
                item.detail.clone().unwrap_or_else(|| item.title.clone()),
            );
            self.messages.push(msg);
            return;
        }
        let index = self
            .plugin_item_index(&item.id)
            .expect("the item was found");
        let Some(msg) = self.messages.get_mut(index) else {
            return;
        };
        if let DisplayRole::PluginItem(role) = &mut msg.role {
            role.status = item.status;
            role.name = Arc::clone(&item.label);
        }
        msg.text = item.detail.clone().unwrap_or_else(|| item.title.clone());
        self.reflow_msg_segment(index);
    }

    fn plugin_item_index(&self, id: &str) -> Option<usize> {
        self.messages
            .iter()
            .rposition(|m| matches!(&m.role, DisplayRole::PluginItem(item) if item.id == id))
    }

    /// Draws a message that changed in place again, so its row shows the new
    /// text. A message the transcript has not drawn yet needs no redraw: the
    /// next draw builds it from the message.
    fn reflow_msg_segment(&mut self, msg_index: usize) {
        if let Some(seg_idx) = self.cache.find_by_msg_index(msg_index) {
            self.reflow_text_segment(seg_idx, self.viewport_width);
        }
    }

    pub fn set_tool_movable(&mut self, tool_id: &str, movable: bool) {
        self.update_tool(tool_id, |msg| msg.movable = movable);
    }

    pub fn set_tool_background(&mut self, tool_id: &str, badge: BackgroundBadge) {
        self.update_tool(tool_id, |msg| msg.background = Some(badge));
    }

    pub fn set_background_outcome(&mut self, tool_id: &str, outcome: BackgroundOutcome) {
        self.update_tool(tool_id, |msg| {
            if let Some(badge) = &mut msg.background {
                badge.outcome = Some(outcome);
            }
        });
    }

    #[cfg(test)]
    pub fn has_background_badge(&self, tool_id: &str) -> bool {
        self.find_tool_msg(tool_id)
            .is_some_and(|m| m.background.is_some())
    }

    pub fn background_badges(&self) -> Vec<BackgroundBadge> {
        self.messages
            .iter()
            .filter_map(|m| m.background.clone())
            .collect()
    }

    /// A copy of the tool's row, for a task tab that shows the same call.
    pub fn tool_message(&self, tool_id: &str) -> Option<DisplayMessage> {
        self.find_tool_msg(tool_id).cloned()
    }

    pub fn tool_name(&self, tool_id: &str) -> Option<Arc<str>> {
        match &self.find_tool_msg(tool_id)?.role {
            DisplayRole::Tool(tool) => Some(Arc::clone(&tool.name)),
            _ => None,
        }
    }

    /// The buf the call writes to, while this panel still watches it.
    pub fn live_buf(&self, tool_id: &str) -> Option<Arc<SharedBuf>> {
        self.watched_bufs
            .iter()
            .find_map(|(id, watch)| (id == tool_id).then(|| Arc::clone(watch.buf())))
    }

    pub fn has_tool(&self, tool_id: &str) -> bool {
        self.find_tool_msg(tool_id).is_some()
    }

    pub fn tool_snapshot(
        &mut self,
        tool_id: &str,
        snapshot: BufferSnapshot,
        theme_gen: Option<u64>,
    ) {
        self.store_snapshot(tool_id, snapshot, false, theme_gen);
    }

    pub fn tool_header_snapshot(
        &mut self,
        tool_id: &str,
        snapshot: BufferSnapshot,
        theme_gen: Option<u64>,
    ) {
        self.store_snapshot(tool_id, snapshot, true, theme_gen);
    }

    /// A subagent stamps its own cumulative usage on the task header, and that
    /// header is usually the last tool of the turn, so an existing stamp wins.
    pub fn set_turn_usage_on_last_tool(&mut self, usage: String) {
        let last_tool = self.messages.iter().rev().find_map(|msg| match &msg.role {
            DisplayRole::Tool(tool) => Some((tool.id.clone(), msg.turn_usage.is_none())),
            _ => None,
        });
        if let Some((id, unstamped)) = last_tool
            && unstamped
        {
            self.set_tool_turn_usage(&id, usage);
        }
    }

    pub fn set_tool_turn_usage(&mut self, tool_id: &str, usage: String) {
        self.update_tool(tool_id, |msg| msg.turn_usage = Some(usage));
    }

    fn upsert_instruction_segment(&mut self, parent_id: &str, blocks: &[InstructionBlock]) {
        if blocks.is_empty() {
            return;
        }
        let inst_id = segment::instruction_id(parent_id);
        let Some(seg_idx) = self.cache.find_by_tool_id(&inst_id) else {
            return;
        };
        let exp = self
            .expanded_tools
            .get(&inst_id)
            .copied()
            .unwrap_or_default();
        let tl = build_instructions_lines(blocks, body_width(self.viewport_width), exp.output);

        // The spacer gets its line only now. Empty means no rows, so a tool
        // that never sends instructions leaves no gap behind.
        if let Some(spacer) = self.cache.get_mut(seg_idx - 1)
            && spacer.lines().is_empty()
        {
            spacer.set_lines(vec![Line::default()]);
        }
        let seg = self.cache.get_mut(seg_idx).unwrap();
        seg.update_with_reuse(tl, &self.hl_worker);
    }

    fn update_tool(&mut self, tool_id: &str, update_msg: impl FnOnce(&mut DisplayMessage)) {
        let Some(msg) = self.find_tool_msg_mut(tool_id) else {
            return;
        };
        update_msg(msg);
        self.rebuild_tool_segment(tool_id);
    }

    pub fn stream_reset(&mut self) {
        self.streaming_thinking.clear();
        self.streaming_text.clear();
        self.live_thinking_expanded = false;
        self.cancel_in_progress();
    }

    pub fn fail_in_progress_with_message(&mut self, message: String) {
        self.fail_in_progress_except(message, &HashSet::new());
    }

    pub fn fail_in_progress_except(&mut self, message: String, excluded: &HashSet<String>) {
        let ids: Vec<(String, Arc<str>)> = self
            .messages
            .iter()
            .filter_map(|m| {
                if let DisplayRole::Tool(t) = &m.role
                    && t.status == ToolStatus::InProgress
                    && !excluded.contains(&t.id)
                {
                    Some((t.id.clone(), Arc::clone(&t.name)))
                } else {
                    None
                }
            })
            .collect();
        for (id, tool) in ids {
            self.tool_done(ToolDoneEvent {
                call: None,
                id,
                tool,
                output: Arc::new(ToolOutput::Plain(message.clone().into())),
                is_error: true,
                annotation: None,
                written_path: None,
                backgrounded: false,
            });
        }
    }

    pub fn cancel_in_progress(&mut self) {
        let affected_ids: Vec<String> = self
            .messages
            .iter_mut()
            .filter_map(|msg| {
                if let DisplayRole::Tool(t) = &mut msg.role
                    && t.status == ToolStatus::InProgress
                {
                    t.status = ToolStatus::Error;
                    Some(t.id.clone())
                } else {
                    None
                }
            })
            .collect();

        for id in &affected_ids {
            self.rebuild_tool_segment(id);
        }
    }

    pub fn in_progress_count(&self) -> usize {
        self.messages
            .iter()
            .filter(
                |m| matches!(&m.role, DisplayRole::Tool(t) if t.status == ToolStatus::InProgress),
            )
            .count()
    }

    #[cfg(test)]
    pub fn toggle_expansion(&mut self, tool_id: &str) -> bool {
        let Some(seg) = self
            .cache
            .segments()
            .iter()
            .find(|s| s.tool_id.as_deref() == Some(tool_id))
        else {
            return false;
        };
        let exp = self
            .expanded_tools
            .get(tool_id)
            .copied()
            .unwrap_or_default();
        if !seg.truncation.any() && !exp.any() {
            return false;
        }
        let tool_id = tool_id.to_owned();
        let entry = self.expanded_tools.entry(tool_id.clone()).or_default();
        entry.script = !entry.script;
        entry.output = !entry.output;
        self.rebuild_expanded_tool(&tool_id);
        true
    }

    #[cfg(test)]
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    #[cfg(test)]
    pub fn message_at(&self, index: usize) -> Option<&DisplayMessage> {
        self.messages.get(index)
    }

    /// Whether the transcript opens with the row of `tool_id`.
    pub fn opens_with_tool(&self, tool_id: &str) -> bool {
        self.messages
            .first()
            .is_some_and(|msg| matches!(&msg.role, DisplayRole::Tool(tool) if tool.id == tool_id))
    }

    /// `images` go to the newest bubble that says `text`, unless it was drawn
    /// with them.
    pub fn attach_prompt_images(&mut self, text: &str, images: Vec<ImageSource>) {
        let bubble = self
            .messages
            .iter()
            .rposition(|msg| msg.role == DisplayRole::User && msg.text == text);
        if let Some(index) = bubble.filter(|&index| self.messages[index].images.is_empty()) {
            self.replace(
                index,
                DisplayMessage::with_images(DisplayRole::User, text.to_owned(), images),
            );
        }
    }

    pub fn has_user_message(&self) -> bool {
        self.messages.iter().any(|m| m.role == DisplayRole::User)
    }

    pub fn last_message_text(&self) -> &str {
        self.messages.last().map(|m| m.text.as_str()).unwrap_or("")
    }

    #[cfg(test)]
    pub fn last_message_is_plan(&self) -> bool {
        self.messages.last().is_some_and(|m| m.plan_path.is_some())
    }

    #[cfg(test)]
    pub fn last_message_role(&self) -> Option<&DisplayRole> {
        self.messages.last().map(|m| &m.role)
    }

    #[cfg(test)]
    pub fn rebake_requested_gen(&self, tool_id: &str) -> Option<u64> {
        self.rebake_requested.get(tool_id).copied()
    }

    #[cfg(test)]
    pub fn snapshot_gen_of(&self, tool_id: &str) -> Option<u64> {
        self.current_snapshot_gen(tool_id)
    }

    #[cfg(test)]
    pub fn streaming_text_is_empty(&self) -> bool {
        self.streaming_text.is_empty()
    }

    #[cfg(test)]
    pub fn streaming_text(&self) -> &str {
        self.streaming_text.text()
    }

    #[cfg(test)]
    pub fn streaming_thinking_is_empty(&self) -> bool {
        self.streaming_thinking.is_empty()
    }

    #[cfg(test)]
    pub fn tool_turn_usage(&self, tool_id: &str) -> Option<&str> {
        self.messages.iter().rev().find_map(|msg| match &msg.role {
            DisplayRole::Tool(tool) if tool.id == tool_id => msg.turn_usage.as_deref(),
            _ => None,
        })
    }

    #[cfg(test)]
    pub fn tool_annotation(&self, tool_id: &str) -> Option<&str> {
        self.messages.iter().rev().find_map(|msg| match &msg.role {
            DisplayRole::Tool(tool) if tool.id == tool_id => msg.annotation.as_deref(),
            _ => None,
        })
    }

    pub fn set_prompt_progress(&mut self, progress: Option<PromptProgress>) {
        self.prompt_progress = progress;
    }

    pub fn clear_prompt_progress(&mut self) {
        self.prompt_progress = None;
    }

    pub fn flush(&mut self) {
        self.flush_thinking();
        self.prompt_progress = None;
        if !self.streaming_text.is_empty() {
            self.messages.push(DisplayMessage::new(
                DisplayRole::Assistant,
                self.streaming_text.take_all(),
            ));
        }
    }

    fn layout(&self) -> Layout<'_> {
        Layout::new(&self.cache, self.viewport_width)
    }

    /// Positive scrolls up. Clamping is immediate rather than deferred to the
    /// next `view`, so scrolling back up starts from the bottom row and not
    /// from wherever an overscroll left the position.
    pub fn scroll(&mut self, delta: i32) {
        let rows = delta.unsigned_abs();
        let layout = self.layout();
        let moved = if delta >= 0 {
            layout.retreat(self.scroll, rows)
        } else {
            layout.advance(self.scroll, rows)
        };
        let clamped = moved.min(layout.bottom(self.viewport_height));
        self.scroll_to(clamped);
    }

    /// Always unpins, and the next `view` re-pins if this lands on the
    /// bottom line.
    fn scroll_to(&mut self, pos: ScrollPos) {
        self.scroll = pos;
        self.auto_scroll = false;
    }

    pub fn auto_scroll(&self) -> bool {
        self.auto_scroll
    }

    pub fn scroll_to_top(&mut self) {
        self.scroll_to(ScrollPos::default());
    }

    pub fn enable_auto_scroll(&mut self) {
        self.auto_scroll = true;
    }

    pub fn scroll_to_segment(&mut self, segment_index: usize) {
        self.scroll_to(ScrollPos {
            seg: segment_index,
            row: 0,
        });
    }

    /// Backs `maki.fn.winrestview`, the one caller that still speaks in
    /// document rows.
    pub fn scroll_to_row(&mut self, doc_row: u32) {
        self.scroll_to(self.layout().at_row(doc_row));
    }

    pub fn restore_scroll(&mut self, scroll: ScrollPos, auto_scroll: bool) {
        self.scroll = scroll;
        self.auto_scroll = auto_scroll;
    }

    pub fn set_highlight_segment(&mut self, idx: Option<usize>) {
        self.highlight_segment = idx;
    }

    pub fn half_page(&self) -> i32 {
        self.viewport_height as i32 / 2
    }

    pub fn page(&self) -> i32 {
        self.viewport_height.max(1) as i32
    }

    pub fn set_accent(&mut self, color: ratatui::style::Color) {
        self.accent.set(color);
    }

    /// {col} is the screen column, for the right-aligned move hint.
    pub fn handle_click(&mut self, row: u16, col: u16, area: Rect) -> ClickOutcome {
        self.tool_target_at(row, col, area)
            .unwrap_or_else(|| self.toggle_click(row, area))
    }

    /// The click a row takes when it targets no task, for a moved row whose
    /// task is gone.
    pub fn toggle_click(&mut self, row: u16, area: Rect) -> ClickOutcome {
        if self.toggle_at(row, area) {
            ClickOutcome::Handled
        } else {
            ClickOutcome::None
        }
    }

    /// A moved row opens its task from anywhere on it. On a running row only
    /// the hint moves that one call, so the rest of the row keeps its clicks.
    fn tool_target_at(&self, row: u16, col: u16, area: Rect) -> Option<ClickOutcome> {
        if area.height == 0 {
            return None;
        }
        let pos = self
            .layout()
            .advance(self.scroll, u32::from(row.saturating_sub(area.y)));
        if pos.seg >= self.live_start {
            return None;
        }
        let seg = self.cache.get(pos.seg)?;
        let tool_id = seg.tool_id.as_deref()?;
        let msg = self.find_tool_msg(tool_id)?;
        if let Some(badge) = &msg.background {
            return Some(ClickOutcome::OpenTask(badge.id.clone()));
        }
        let col = col.checked_sub(area.x + seg.gutter_cols(area.width))?;
        (pos.row == 0 && hint_columns(seg.lines().first()?)?.contains(&col))
            .then(|| ClickOutcome::MoveCall(tool_id.to_owned()))
    }

    fn toggle_at(&mut self, row: u16, area: Rect) -> bool {
        if area.height == 0 {
            return false;
        }
        let pos = self
            .layout()
            .advance(self.scroll, u32::from(row.saturating_sub(area.y)));
        let width = self.viewport_width;
        if pos.seg >= self.live_start {
            return self.try_toggle_live_thinking(pos);
        }
        let Some(seg) = self.cache.get(pos.seg) else {
            return false;
        };
        if !seg.images.is_empty() && pos.row >= seg.text_height(width) {
            return false;
        }
        let Some(tool_id) = seg.tool_id.as_deref() else {
            return self.try_toggle_cached_thinking(pos.seg, width)
                || self.try_toggle_cached_notice(pos.seg, width);
        };
        // A moved row unfolds in its task's tab, not here.
        if self
            .find_tool_msg(tool_id)
            .is_some_and(|msg| msg.background.is_some())
        {
            return false;
        }

        if self.has_snapshot(tool_id) {
            let buf_row = seg
                .source_line_at(pos.row, width)
                .map_or(0, |l| seg.buf_row(l));
            if self.tool_in_progress(tool_id) {
                self.lua_event_handle
                    .request_click(tool_id.to_owned(), buf_row);
                return true;
            }
            // Recorded even when the warm path serves the click: theme
            // rebake and session restore replay the full sequence.
            self.lua_clicks
                .entry(tool_id.to_owned())
                .or_default()
                .push(buf_row);
            let item = self.lua_restore_item(tool_id).map(|mut item| {
                item.clicks = self.lua_clicks[tool_id].clone();
                item
            });
            let Some(tx) = self.restore_event_tx.clone() else {
                return true;
            };
            let eh = &self.lua_event_handle;
            // Watching the buf means a runtime-side warm click would be
            // visible here, so try the fast path; the fallback item lets
            // the runtime degrade to restore+replay if its cache is cold.
            // Without the buf only a fresh restore can show the result.
            match (self.watching(tool_id), item) {
                (true, Some(item)) => {
                    eh.request_click_with_fallback(tool_id.to_owned(), buf_row, item, tx);
                }
                (true, None) => eh.request_click(tool_id.to_owned(), buf_row),
                (false, Some(item)) => eh.request_restore(item, tx),
                (false, None) => {}
            }
            return true;
        }

        let exp = self
            .expanded_tools
            .get(tool_id)
            .copied()
            .unwrap_or_default();
        if !seg.truncation.any() && !exp.any() {
            return false;
        }
        let tool_id = tool_id.to_owned();
        let truncation = seg.truncation;

        let entry = self.expanded_tools.entry(tool_id.clone()).or_default();
        if truncation.output || entry.output {
            entry.output = !entry.output;
        } else if truncation.script || entry.script {
            entry.script = !entry.script;
        }
        self.rebuild_expanded_tool(&tool_id);
        true
    }

    fn rebuild_expanded_tool(&mut self, tool_id: &str) {
        if segment::is_instruction_segment(tool_id) {
            if let Some(parent_id) = segment::instruction_parent(tool_id)
                && let Some(blocks) = self.get_instructions_for_tool(parent_id)
            {
                self.upsert_instruction_segment(parent_id, &blocks);
            }
        } else {
            self.rebuild_tool_segment(tool_id);
        }
    }

    fn get_instructions_for_tool(&self, tool_id: &str) -> Option<Vec<InstructionBlock>> {
        let msg = self
            .messages
            .iter()
            .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))?;
        msg.tool_output.as_deref()?.owned_instructions()
    }

    /// Drains the highlight worker, every watched tool buffer and the finished
    /// image decodes. These used to run inside [`Self::view`], which is why a
    /// running tool had to claim it was animating: it was the only way to keep
    /// them fed.
    pub fn tick(&mut self) -> Dirty {
        let mut dirty = self.drain_highlights() | self.poll_watched_bufs() | self.refresh_images();
        if self.show_idle_splash() {
            dirty |= self.idle_splash.poll_update(update::latest_version());
        }
        dirty
    }

    pub fn cadence(&self) -> Cadence {
        let smooth = self.streaming_text.is_animating()
            || self.accent.is_animating()
            || self.cache.segments().iter().any(Segment::reveals_animating)
            || (self.streaming_thinking.is_animating()
                && thinking::reveals_text(self.thinking_lines, self.live_thinking_expanded));
        Cadence::any([
            // A running tool draws a spinner, and so may a moved row. Its
            // output arriving is data, and `tick` reports that separately.
            Cadence::when(
                self.in_progress_count() > 0
                    || self
                        .cache
                        .segments()
                        .iter()
                        .any(|seg| !seg.spinner_lines.is_empty()),
                Cadence::SPINNER,
            ),
            // A moved row's elapsed time only changes once a second, and it
            // may tick for hours.
            self.elapsed_due().map_or(Cadence::IDLE, Cadence::clock),
            Cadence::when(smooth, Cadence::SMOOTH),
            Cadence::when(self.show_idle_splash(), self.idle_splash.cadence()),
        ])
    }

    fn show_idle_splash(&self) -> bool {
        self.messages.is_empty()
            && self.streaming_thinking.is_empty()
            && self.streaming_text.is_empty()
    }

    /// A resume can come back to a terminal whose font size changed while we
    /// were suspended, and the picker caches those cell metrics, so rebuild it
    /// and drop every protocol encoded against the old ones.
    fn refresh_images(&mut self) -> Dirty {
        let generation = terminal_image::generation();
        if generation == self.image_generation {
            return Dirty::any(
                self.cache
                    .segments_mut()
                    .iter_mut()
                    .map(Segment::poll_images),
            );
        }
        self.image_generation = generation;
        self.image_picker = terminal_image::picker(self.inline_images);
        for seg in self.cache.segments_mut() {
            seg.release_images();
        }
        Dirty::YES
    }

    /// Rebuilding an encoded protocol costs a decode, a resize and, on kitty, a
    /// retransmit of megabytes. Releasing exactly at the viewport edge would
    /// make a one row scroll thrash, so segments just outside keep theirs.
    fn release_images_outside(&mut self, last_drawn: usize) {
        let keep = self.scroll.seg.saturating_sub(IMAGE_KEEP_MARGIN_SEGMENTS)
            ..=last_drawn.saturating_add(IMAGE_KEEP_MARGIN_SEGMENTS);
        for (i, seg) in self.cache.segments_mut().iter_mut().enumerate() {
            if !keep.contains(&i) {
                seg.release_images();
            }
        }
    }

    pub fn view(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        has_selection: bool,
        images_visible: bool,
        lua_commands: &[LuaCommandInfo],
    ) {
        self.viewport_height = area.height;
        let width = area.width.saturating_sub(1);
        let theme_gen = theme::generation();
        let theme_changed = self.theme_generation != theme_gen;
        let needs_reflow = self.viewport_width != width || theme_changed;
        if needs_reflow {
            self.viewport_width = width;
            self.theme_generation = theme_gen;
        }
        if theme_changed {
            self.rebake_stale_snapshots(theme_gen);
        }

        // Last frame's streaming segments go first. Otherwise a message that
        // `flush` just committed would be built after them and show up twice.
        self.cache.truncate(self.live_start);
        if self.show_idle_splash() {
            let accent = self.accent.resolve();
            self.idle_splash
                .render(area, frame.buffer_mut(), accent, lua_commands);
            return;
        }

        if needs_reflow {
            self.cache.mark_all_stale();
            let thinking = thinking_style();
            let assistant = assistant_style();
            self.streaming_thinking.set_style(
                thinking.label,
                thinking.text_style,
                thinking.label_style(),
            );
            self.streaming_text.set_style(
                assistant.label,
                assistant.text_style,
                assistant.label_style(),
            );
        }
        self.rebuild_patched_bodies();
        self.rebuild_line_cache();
        if self.in_progress_count() > 0 || self.elapsed_due().is_some() {
            self.update_spinners();
        }

        self.rebuild_live_segments(width);

        // The reflow window is picked from `scroll` and the bottom pin, and
        // the reflow changes the heights both are derived from: resolve
        // before to aim the window, and after to place the result.
        self.resolve_scroll(has_selection);
        self.reflow_viewport(width);
        self.resolve_scroll(has_selection);
        // After the reflow, whose rebuilds bake every reveal in full.
        for seg in self.cache.segments_mut() {
            seg.tick_reveals();
        }

        let viewport = Rect::new(area.x, area.y, width, area.height);
        let mut cursor = RenderCursor::new(self.scroll.row, viewport);

        let mut last_drawn = self.scroll.seg;
        for (i, seg) in self
            .cache
            .segments_mut()
            .iter_mut()
            .enumerate()
            .skip(self.scroll.seg)
        {
            if cursor.past_bottom() {
                break;
            }
            let highlight = self.highlight_segment == Some(i);
            let style = if seg.tool_id.is_some() {
                Some(theme::current().tool_bg)
            } else if seg.msg_index.is_some_and(|idx| {
                self.messages
                    .get(idx)
                    .is_some_and(|m| matches!(&m.role, DisplayRole::User))
            }) {
                Some(theme::current().user_bg)
            } else {
                None
            };
            cursor.render_segment(seg, style, highlight, frame);
            for image in &mut seg.images {
                cursor.render_image(image, self.image_picker.as_ref(), images_visible, frame);
            }
            last_drawn = i;
        }
        self.release_images_outside(last_drawn);

        if let Some(pp) = self.prompt_progress
            && pp.total > 0
        {
            let ratio = pp.processed as f64 / pp.total as f64;
            let bar_width = (width as f64 * 0.1).round() as u16;
            let label = " Processing ";
            let label_width = label.len() as u16;
            let total_width = label_width + bar_width;
            let bar_x = area.x + width.saturating_sub(total_width);
            let bar_y = area.y + area.height.saturating_sub(1);
            let bar_area = Rect::new(bar_x, bar_y, total_width, 1);
            crate::components::progress_bar::render(
                frame,
                bar_area,
                &crate::components::progress_bar::ProgressBarConfig {
                    ratio,
                    style: theme::current().progress_bar,
                    cache_ratio: pp.cache as f64 / pp.total as f64,
                    cache_style: Style::new().fg(Color::Green),
                    label: Some(label),
                    label_style: Some(theme::current().tool_dim),
                    bar_width,
                },
            );
        }

        // Both walks are O(transcript) and a resize makes each one re-wrap
        // every segment it touches, so they stay behind the toggle that
        // decides whether anything is drawn from them.
        if scrollbar::is_enabled() {
            let layout = self.layout();
            let total_rows = layout.total_rows();
            if total_rows > u32::from(area.height) {
                render_vertical_scrollbar(frame, area, total_rows, layout.doc_row(self.scroll));
            }
        }
    }

    /// Same order and spacers as `rebuild_line_cache` builds once they flush,
    /// so a [`ScrollPos`] still points at the same text after the flush.
    fn rebuild_live_segments(&mut self, width: u16) {
        self.live_start = self.cache.len();
        if !self.streaming_thinking.is_empty() {
            let collapsed = thinking::collapsed_view(
                thinking::tail_rows(self.thinking_lines, self.live_thinking_expanded),
                self.streaming_thinking.line_count(),
                CLICKABLE,
                |rows| {
                    self.streaming_thinking
                        .render_tail(rows, width)
                        .map(<[_]>::to_vec)
                },
            );
            let drawn_collapsed = collapsed.is_some();
            let lines =
                collapsed.unwrap_or_else(|| self.streaming_thinking.render_lines(width).to_vec());
            self.push_live_segment(lines, drawn_collapsed);
        }
        if !self.streaming_text.is_empty() {
            let lines = self.streaming_text.render_lines(width).to_vec();
            self.push_live_segment(lines, false);
        }
    }

    fn push_live_segment(&mut self, lines: Vec<Line<'static>>, collapsed: bool) {
        self.cache.push_spacer_if_needed();
        let mut seg = Segment::with_lines(lines, None);
        seg.truncation.output = collapsed;
        self.cache.push(seg);
    }

    pub fn scroll_pos(&self) -> ScrollPos {
        self.scroll
    }

    /// Where a click at `rel_row` rows into the viewport lands, as a place a
    /// resize cannot move.
    pub fn doc_pos_at(&self, rel_row: u16, col: u16) -> DocPos {
        let pos = self.layout().advance(self.scroll, u32::from(rel_row));
        DocPos {
            seg: pos.seg,
            row: pos.row,
            col,
        }
    }

    /// Walks at most a viewport worth of segments, so a live selection costs
    /// O(viewport) per frame rather than O(transcript).
    pub fn project_row(&self, pos: DocPos) -> RowPos {
        let at = ScrollPos {
            seg: pos.seg,
            row: pos.row,
        };
        if at < self.scroll {
            return RowPos::Above;
        }
        let rows = self.layout().rows_from(self.scroll, at);
        if rows >= u32::from(self.viewport_height) {
            RowPos::Below
        } else {
            RowPos::At(rows as u16)
        }
    }

    /// Backs `maki.fn.winsaveview`. The clamp matters: a pinned or restored
    /// scroll position can sit past the end until the next `view` resolves it
    /// against the current line count.
    pub fn win_view(&self) -> WinView {
        let layout = self.layout();
        let bottom = layout.bottom(self.viewport_height);
        WinView {
            scroll_top: layout.doc_row(layout.clamp(self.scroll.min(bottom))),
            line_count: layout.total_rows(),
            height: self.viewport_height,
            auto_scroll: self.auto_scroll,
        }
    }

    /// Built on demand rather than retained: a plain-text copy of the whole
    /// transcript, sitting beside the rendered one, was the second largest
    /// thing the panel held. Entry `i` must describe segment `i`, because
    /// `SearchAction::Select` feeds the index straight back to
    /// [`Self::scroll_to_segment`].
    pub fn segment_search_texts(&self) -> Vec<String> {
        let by_tool: HashMap<&str, &DisplayMessage> = self
            .messages
            .iter()
            .filter_map(|m| match &m.role {
                DisplayRole::Tool(t) => Some((t.id.as_str(), m)),
                _ => None,
            })
            .collect();
        let tool_text = |id: &str| match segment::instruction_parent(id) {
            Some(parent) => by_tool
                .get(parent)
                .and_then(|m| m.tool_output.as_deref())
                .and_then(ToolOutput::instructions)
                .map(instructions_search_text),
            None => by_tool.get(id).map(|m| search_text_for(m)),
        };
        self.cache
            .segments()
            .iter()
            .map(|seg| {
                match seg.tool_id.as_deref() {
                    Some(id) => tool_text(id),
                    None => seg
                        .msg_index
                        .and_then(|i| self.messages.get(i))
                        .map(message_search_text),
                }
                .unwrap_or_default()
            })
            .collect()
    }

    pub fn extract_selection_text(&self, sel: &Selection, msg_area: Rect) -> String {
        selection::extract_selection_text(&self.cache, self.viewport_width, sel, msg_area)
    }

    fn tool_in_progress(&self, tool_id: &str) -> bool {
        self.messages
            .iter()
            .rev()
            .find_map(|m| match &m.role {
                DisplayRole::Tool(t) if t.id == tool_id => Some(t.status),
                _ => None,
            })
            .is_some_and(|s| s == ToolStatus::InProgress)
    }

    fn watching(&self, tool_id: &str) -> bool {
        self.watched_bufs.iter().any(|(id, _)| id == tool_id)
    }

    fn stop_watching(&mut self, tool_id: &str) {
        self.watched_bufs.retain(|(id, _)| id != tool_id);
    }

    fn has_snapshot(&self, tool_id: &str) -> bool {
        self.messages
            .iter()
            .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))
            .is_some_and(|m| m.render_snapshot.is_some())
    }

    fn lua_restore_item(&self, tool_id: &str) -> Option<maki_lua::RestoreItem> {
        let msg = self
            .messages
            .iter()
            .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))?;
        self.restore_item_for(msg, self.theme_generation)
    }

    fn restore_item_for(
        &self,
        msg: &DisplayMessage,
        theme_gen: u64,
    ) -> Option<maki_lua::RestoreItem> {
        let mut item = crate::chat::restore_item_for(msg, self.tool_output_lines, theme_gen)?;
        self.stamp_chat(&mut item);
        Some(item)
    }

    /// Re-restores every snapshot still painted with old-theme colors.
    /// Replies carry a generation so stale ones can't overwrite fresher colors.
    fn rebake_stale_snapshots(&mut self, current_gen: u64) {
        let Some(tx) = self.restore_event_tx.clone() else {
            return;
        };
        let eh = &self.lua_event_handle;
        self.rebake_requested.retain(|_, g| *g >= current_gen);
        let mut requested = Vec::new();
        for msg in &self.messages {
            let DisplayRole::Tool(role) = &msg.role else {
                continue;
            };
            if !self.should_request_rebake(
                &role.id,
                msg.snapshot_is_stale(current_gen),
                current_gen,
            ) {
                continue;
            }
            if let Some(mut item) = self.restore_item_for(msg, current_gen) {
                item.clicks = self.lua_clicks.get(&role.id).cloned().unwrap_or_default();
                eh.request_restore(item, tx.clone());
                requested.push(role.id.clone());
            }
        }
        for id in requested {
            // The watched buf still carries old-theme lines; clicks in
            // the rebake window must go through restore, not warm.
            self.stop_watching(&id);
            self.rebake_requested.insert(id, current_gen);
        }
    }

    fn should_request_rebake(&self, tool_id: &str, stale: bool, current_gen: u64) -> bool {
        stale && self.rebake_requested.get(tool_id) != Some(&current_gen)
    }

    /// Live snapshots (`None`) get the panel's current generation.
    /// Re-bake replies are monotonic: drop if something newer landed.
    fn resolve_snapshot_gen(&self, tool_id: &str, incoming: Option<u64>) -> Option<u64> {
        let Some(incoming_gen) = incoming else {
            return Some(self.theme_generation);
        };
        match self.current_snapshot_gen(tool_id) {
            Some(applied) if applied > incoming_gen => None,
            _ => Some(incoming_gen),
        }
    }

    fn current_snapshot_gen(&self, tool_id: &str) -> Option<u64> {
        self.messages
            .iter()
            .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))
            .map(|m| m.snapshot_theme_gen)
    }

    fn store_snapshot(
        &mut self,
        tool_id: &str,
        snapshot: BufferSnapshot,
        is_header: bool,
        theme_gen: Option<u64>,
    ) {
        if theme_gen.is_some() {
            // A generation only comes with restore replies. The restore
            // superseded the old live view (and evicted the runtime's
            // warm handle), so its buf must not overwrite this snapshot.
            self.stop_watching(tool_id);
        }
        let Some(applied_gen) = self.resolve_snapshot_gen(tool_id, theme_gen) else {
            return;
        };
        if !is_header {
            self.host_bodies.remove(tool_id);
        }
        if let Some(msg) = self.find_tool_msg_mut(tool_id) {
            if is_header {
                replace_header(&mut msg.text, &snapshot.first_line_text());
                msg.render_header = Some(snapshot);
            } else {
                truncate_to_header(&mut msg.text);
                msg.render_snapshot = Some(snapshot);
            }
            msg.snapshot_theme_gen = applied_gen;
            self.rebuild_tool_segment(tool_id);
        } else {
            warn!(
                tool_id,
                is_header, "snapshot dropped: no tool message with this id"
            );
        }
    }

    fn tool_index(&self, tool_id: &str) -> Option<usize> {
        self.messages
            .iter()
            .rposition(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))
    }

    fn is_in_progress(&self, index: usize) -> bool {
        matches!(
            &self.messages[index].role,
            DisplayRole::Tool(tool) if tool.status == ToolStatus::InProgress
        )
    }

    fn find_tool_msg(&self, tool_id: &str) -> Option<&DisplayMessage> {
        self.tool_index(tool_id).map(|index| &self.messages[index])
    }

    fn find_tool_msg_mut(&mut self, tool_id: &str) -> Option<&mut DisplayMessage> {
        self.messages
            .iter_mut()
            .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))
    }

    fn rctx(&self) -> RenderCtx<'_> {
        RenderCtx {
            started_at: self.started_at,
            width: body_width(self.viewport_width),
            tool_output_lines: &self.tool_output_lines,
        }
    }

    /// The buf the call writes to from here on. The cap lets go of the oldest
    /// one whose call is over, or a call that runs for long would lose its buf
    /// to the quick ones that came after it.
    pub fn watch_buf(&mut self, id: String, body: Arc<SharedBuf>) {
        self.stop_watching(&id);
        self.watched_bufs.push_back((id, BufWatch::new(body)));
        if self.watched_bufs.len() > WARM_TOOL_CAP {
            let over = self
                .watched_bufs
                .iter()
                .position(|(id, _)| !self.find_tool_msg(id).is_some_and(DisplayMessage::streams))
                .unwrap_or_default();
            self.watched_bufs.remove(over);
        }
    }

    /// Snapshots are baked at the last width `view` saw, and a resize
    /// invalidates every segment anyway (see `width_changed` in `view`), so
    /// polling ahead of the frame that reflows them is safe.
    ///
    /// While a call runs, [`Self::tool_body`] brings what its buf gains.
    fn poll_watched_bufs(&mut self) -> Dirty {
        let updated: Vec<_> = self
            .watched_bufs
            .iter_mut()
            .filter_map(|(id, watch)| watch.changed().map(|snapshot| (id.clone(), snapshot)))
            .collect();
        let mut dirty = Dirty::NO;
        for (tool_id, snapshot) in updated {
            let is_over = self
                .find_tool_msg(&tool_id)
                .is_some_and(|msg| !msg.streams());
            if is_over {
                self.store_snapshot(&tool_id, snapshot, false, None);
                dirty = Dirty::YES;
            }
        }
        dirty
    }

    fn build_tool_segment_lines(
        msg: &DisplayMessage,
        status: ToolStatus,
        rctx: &RenderCtx,
        exp: SectionFlags,
        documents: &mut Documents,
    ) -> ToolLines {
        let mut tl = build_tool_lines(msg, status, rctx, exp, documents);
        if let Some(header) = tl.lines.first_mut() {
            let running = status == ToolStatus::InProgress;
            let hint = (msg.movable && running).then_some(MOVABLE_HINT);
            let usage = msg
                .turn_usage
                .as_deref()
                .filter(|_| msg.timestamp.is_some());
            append_right_info(header, hint, usage, msg.timestamp.as_deref(), rctx.width);
        }
        tl
    }

    fn flush_thinking(&mut self) {
        if self.streaming_thinking.is_empty() {
            return;
        }
        let mut msg =
            DisplayMessage::new(DisplayRole::Thinking, self.streaming_thinking.take_all());
        msg.thinking_expanded = mem::take(&mut self.live_thinking_expanded);
        self.messages.push(msg);
    }

    fn try_toggle_live_thinking(&mut self, pos: ScrollPos) -> bool {
        // Thinking is always the first live segment, so it sits right after
        // the spacer that separates it from whatever came before.
        let thinking_seg = self.live_start + usize::from(self.live_start > 0);
        if pos.seg != thinking_seg || self.streaming_thinking.is_empty() {
            return false;
        }
        let drawn_collapsed = self.cache.get(pos.seg).is_some_and(|s| s.truncation.output);
        if !thinking::click_toggles(self.live_thinking_expanded, drawn_collapsed) {
            return false;
        }
        self.live_thinking_expanded = !self.live_thinking_expanded;
        true
    }

    fn try_toggle_cached_thinking(&mut self, seg_idx: usize, width: u16) -> bool {
        let Some(seg) = self.cache.get(seg_idx) else {
            return false;
        };
        let drawn_collapsed = seg.truncation.output;
        let Some(msg) = seg
            .msg_index
            .and_then(|idx| self.messages.get_mut(idx))
            .filter(|m| matches!(m.role, DisplayRole::Thinking))
        else {
            return false;
        };
        if !thinking::click_toggles(msg.thinking_expanded, drawn_collapsed) {
            return false;
        }
        msg.thinking_expanded = !msg.thinking_expanded;
        self.reflow_text_segment(seg_idx, width);
        true
    }

    fn try_toggle_cached_notice(&mut self, seg_idx: usize, width: u16) -> bool {
        let msg_index = self.cache.get(seg_idx).and_then(|seg| seg.msg_index);
        let Some(msg) = msg_index
            .and_then(|idx| self.messages.get_mut(idx))
            .filter(|m| matches!(m.role, DisplayRole::Notice) && m.detail.is_some())
        else {
            return false;
        };
        msg.detail_expanded = !msg.detail_expanded;
        self.reflow_text_segment(seg_idx, width);
        true
    }

    fn elapsed_due(&self) -> Option<Duration> {
        self.cache
            .segments()
            .iter()
            .filter_map(Segment::elapsed_due)
            .min()
    }

    fn update_spinners(&mut self) {
        let spinner_span = Span::styled(
            spinner_str(self.started_at.elapsed().as_millis()),
            theme::current().spinner,
        );
        for seg in self.cache.segments_mut() {
            seg.update_spinners(&spinner_span);
            seg.update_elapsed();
        }
    }

    fn drain_highlights(&mut self) -> Dirty {
        let mut dirty = Dirty::NO;
        while let Some(result) = self.hl_worker.try_recv() {
            if let Some(seg) = self
                .cache
                .segments_mut()
                .iter_mut()
                .find(|s| s.matches_pending_highlight(result.id))
            {
                seg.apply_highlight_result(result.lines);
                dirty = Dirty::YES;
            }
        }
        let colored: Vec<String> = self
            .cache
            .segments_mut()
            .iter_mut()
            .filter_map(|seg| seg.documents.poll().then(|| seg.tool_id.clone())?)
            .collect();
        for tool_id in colored {
            self.rebuild_tool_segment(&tool_id);
            dirty = Dirty::YES;
        }
        dirty
    }

    /// A row with no segment yet needs nothing: the line cache builds it from
    /// the message, whose body is already whole.
    fn rebuild_patched_bodies(&mut self) {
        for tool_id in mem::take(&mut self.patched_bodies) {
            self.rebuild_tool_segment(&tool_id);
        }
    }

    fn rebuild_tool_segment(&mut self, tool_id: &str) {
        self.patched_bodies.remove(tool_id);
        let Some(msg) = self
            .messages
            .iter()
            .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))
        else {
            return;
        };
        let DisplayRole::Tool(t) = &msg.role else {
            unreachable!()
        };
        let status = t.status;
        let Some(seg_idx) = self.cache.find_by_tool_id(tool_id) else {
            return;
        };

        let exp = self
            .expanded_tools
            .get(tool_id)
            .copied()
            .unwrap_or_default();
        let mut documents = mem::take(&mut self.cache.segments_mut()[seg_idx].documents);
        let rctx = self.rctx();
        let tl = Self::build_tool_segment_lines(msg, status, &rctx, exp, &mut documents);

        let instructions = msg
            .tool_output
            .as_deref()
            .and_then(|o| o.owned_instructions());

        let seg = self.cache.get_mut(seg_idx).unwrap();
        seg.documents = documents;
        seg.update_with_reuse(tl, &self.hl_worker);
        seg.sync_reveals(self.streaming_text.ms_per_char());
        seg.set_images(message_images(msg));
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }

        if let Some(blocks) = instructions {
            self.upsert_instruction_segment(tool_id, &blocks);
        }
    }

    fn rebuild_line_cache(&mut self) {
        if !self.cache.needs_rebuild(self.messages.len()) {
            return;
        }
        for i in self.cache.msg_count()..self.messages.len() {
            let msg = &self.messages[i];

            if let DisplayRole::Tool(t) = &msg.role {
                let exp = self.expanded_tools.get(&t.id).copied().unwrap_or_default();
                let status = t.status;
                let id = t.id.clone();
                let mut seg = Segment::with_tool(id.clone());
                let tl = Self::build_tool_segment_lines(
                    msg,
                    status,
                    &self.rctx(),
                    exp,
                    &mut seg.documents,
                );
                self.cache.push_spacer_if_needed();
                seg.apply_highlight(tl, &self.hl_worker);
                seg.sync_reveals(self.streaming_text.ms_per_char());
                seg.set_images(message_images(msg));
                self.cache.push(seg);
                self.cache.reserve_instructions(&id);

                let blocks = msg
                    .tool_output
                    .as_deref()
                    .and_then(|o| o.owned_instructions());
                if let Some(blocks) = blocks {
                    self.upsert_instruction_segment(&id, &blocks);
                }
            } else {
                let view = message_view(msg, self.thinking_lines, self.viewport_width);
                self.cache.push_spacer_if_needed();
                let mut seg = Segment::with_lines(view.lines, Some(i));
                seg.gutter = view.gutter;
                seg.truncation.output = view.collapsed;
                seg.set_images(message_images(msg));
                self.cache.push(seg);
            }
        }
        self.cache.mark_built(self.messages.len());
    }

    /// Clamps the scroll position against the document end and applies the
    /// bottom pin.
    fn resolve_scroll(&mut self, has_selection: bool) {
        let bottom = self.layout().bottom(self.viewport_height);
        self.scroll = self.layout().clamp(self.scroll.min(bottom));
        if !has_selection {
            if self.scroll >= bottom {
                self.auto_scroll = true;
            }
            if self.auto_scroll {
                self.scroll = bottom;
            }
        }
    }

    /// Re-lays out the stale segments the viewport plus its margin reaches.
    /// The scroll position names a segment, so reflowing cannot slide the
    /// content the reader is looking at; the window only has to cover what is
    /// on screen. Skipping the rest only costs fidelity, see
    /// [`Segment::stale`].
    ///
    /// Heights are counted after each segment is reflowed, so the window is
    /// right the first time.
    fn reflow_viewport(&mut self, width: u16) {
        let viewport = u32::from(self.viewport_height);
        let margin = viewport.saturating_mul(REFLOW_MARGIN_VIEWPORTS);
        // The first visible row sits `scroll.row` rows into the starting
        // segment, so the downward window has to clear those before it starts
        // covering the viewport.
        let below = viewport
            .saturating_add(margin)
            .saturating_add(u32::from(self.scroll.row));
        let start = self.scroll.seg.min(self.cache.len().saturating_sub(1));

        self.reflow_run(start..self.cache.len(), below, width);
        self.reflow_run((0..start).rev(), margin, width);
    }

    fn reflow_run(&mut self, indices: impl Iterator<Item = usize>, row_budget: u32, width: u16) {
        let mut rows = 0;
        for i in indices {
            if rows >= row_budget {
                return;
            }
            rows += self.reflowed_height(i, width);
            self.send_pending_restore(i);
        }
    }

    /// Reflows `seg_idx` if it is stale, then reports the height it draws at.
    fn reflowed_height(&mut self, seg_idx: usize, width: u16) -> u32 {
        // A tool segment and its instruction segment both map back to the
        // same parent, and one `rebuild_tool_segment` clears both flags.
        // Re-check so the parent is not rebuilt twice.
        if self.cache.get(seg_idx).is_some_and(|s| s.stale) {
            self.reflow_segment(seg_idx, width);
        }
        self.cache
            .get(seg_idx)
            .map_or(0, |s| s.height(width) as u32)
    }

    /// The reflow window is what the reader is about to see, which makes it
    /// the moment a held back restore becomes worth its cost.
    fn send_pending_restore(&mut self, seg_idx: usize) {
        if let Some(id) = self
            .cache
            .get(seg_idx)
            .and_then(|s| s.tool_id.as_deref())
            .and_then(|id| self.pending_restores.take(id))
        {
            self.send_restore(&id);
        }
    }

    fn reflow_segment(&mut self, seg_idx: usize, width: u16) {
        // Clear up front so a reflow that bails early (message gone, empty
        // instructions) costs one frame of old-width lines instead of
        // retrying forever.
        let Some(seg) = self.cache.get_mut(seg_idx) else {
            return;
        };
        seg.stale = false;
        let Some(tid) = seg.tool_id.clone() else {
            self.reflow_text_segment(seg_idx, width);
            return;
        };
        let parent = segment::instruction_parent(&tid)
            .map(str::to_string)
            .unwrap_or(tid);
        self.rebuild_tool_segment(&parent);
    }

    fn reflow_text_segment(&mut self, seg_idx: usize, width: u16) {
        let Some(msg_idx) = self.cache.get(seg_idx).and_then(|s| s.msg_index) else {
            return;
        };
        let Some(msg) = self.messages.get(msg_idx) else {
            return;
        };
        let view = message_view(msg, self.thinking_lines, width);
        let Some(seg) = self.cache.get_mut(seg_idx) else {
            return;
        };
        seg.gutter = view.gutter;
        seg.set_lines(view.lines);
        seg.truncation.output = view.collapsed;
    }
}

/// Puts `output` on the row. A text output is drawn as it is only where no
/// body was rendered for it, and whether it was is handed back.
fn show_output(msg: &mut DisplayMessage, output: Arc<ToolOutput>, max_lines: usize) -> bool {
    truncate_to_header(&mut msg.text);
    let falls_back = match output.as_ref() {
        ToolOutput::Plain(text) | ToolOutput::Markdown(text) | ToolOutput::ReadDir(text)
            if msg.render_snapshot.is_none() =>
        {
            let truncated = truncate_output(&text.text, max_lines);
            msg.truncated_lines = truncated.skipped;
            if !truncated.kept.is_empty() {
                msg.text.push('\n');
                msg.text.push_str(&truncated.kept);
            }
            true
        }
        ToolOutput::GrepResult { entries } if entries.is_empty() => {
            msg.text.push('\n');
            msg.text.push_str(NO_FILES_FOUND);
            false
        }
        _ => false,
    };
    msg.tool_output = Some(output);
    msg.live_output = None;
    falls_back
}

/// The images a call returned beside its text. An output that has its own
/// keeps those, so each is drawn once. The session shares the output, so it is
/// copied only when there is something to add.
fn add_images(output: &mut Arc<ToolOutput>, images: &[ImageSource]) {
    if images.is_empty() || !output.images().is_empty() {
        return;
    }
    if let ToolOutput::Plain(text) | ToolOutput::Markdown(text) | ToolOutput::ReadDir(text) =
        Arc::make_mut(output)
    {
        text.images = images.to_vec();
    }
}

/// An image the message carries is all there is to see, so a terminal without
/// graphics gets an `[image]` line in its place. A tool's image already has a
/// header naming the file above it, so it needs no stand-in.
fn message_images(
    msg: &DisplayMessage,
) -> impl Iterator<Item = (ImageSource, Option<&'static str>)> + '_ {
    msg.images
        .iter()
        .map(|source| (source.clone(), Some(IMAGE_PLACEHOLDER)))
        .chain(
            msg.tool_output
                .iter()
                .flat_map(|output| output.images())
                .map(|source| (source.clone(), None)),
        )
}

fn message_style(role: &DisplayRole) -> RoleStyle {
    match role {
        DisplayRole::User => user_style(),
        DisplayRole::Assistant => assistant_style(),
        DisplayRole::Thinking => thinking_style(),
        DisplayRole::Error => error_style(),
        DisplayRole::Done => done_style(),
        DisplayRole::Notice => notice_style(),
        DisplayRole::PluginItem(item) => plugin_item_style(item.status),
        DisplayRole::Tool(_) => unreachable!(),
    }
}

/// A plugin item draws its own row: it is not a tool call, so it must not
/// look like one.
fn plugin_item_style(status: ChatItemStatus) -> RoleStyle {
    let (accent, text_style) = match status {
        ChatItemStatus::Running => (theme::current().tool_dim, theme::current().tool_dim),
        ChatItemStatus::Done => (theme::current().tool_success, theme::current().assistant),
        ChatItemStatus::Failed => (theme::current().tool_error, theme::current().error),
        ChatItemStatus::Cancelled => (
            theme::current().todo_cancelled,
            theme::current().todo_cancelled,
        ),
    };
    RoleStyle {
        accent,
        label: "",
        text_style,
        use_markdown: false,
        max_line_bytes: None,
    }
}

/// A plan message draws its own rule and path instead of the role label.
fn message_label(msg: &DisplayMessage, style: &RoleStyle) -> &'static str {
    if msg.plan_path.is_some() {
        ""
    } else {
        style.label
    }
}

/// Starts with the label the reader sees, so a query for "you>" or
/// "thinking>" lands on it too. Collapsed thinking draws its header from the
/// same label, so it needs no case of its own.
fn message_search_text(msg: &DisplayMessage) -> String {
    if let DisplayRole::PluginItem(item) = &msg.role {
        return format!("{}{}", item.name, msg.text);
    }
    let style = message_style(&msg.role);
    format!("{}{}", message_label(msg, &style), msg.text)
}

struct MessageView {
    lines: Vec<Line<'static>>,
    gutter: Option<Span<'static>>,
    /// Thinking drawn collapsed, which is what makes a click on it expand it.
    collapsed: bool,
}

/// A non-Tool message's lines. Prose sits flush left; only a finished task's
/// notice keeps a gutter, for its outcome dot.
fn message_view(msg: &DisplayMessage, mode: ThinkingLines, width: u16) -> MessageView {
    let style = message_style(&msg.role);
    let gutter = msg.task_end.map(outcome_glyph);
    let body = if gutter.is_some() {
        body_width(width)
    } else {
        width
    };
    if let DisplayRole::PluginItem(item) = &msg.role {
        let label = format!("{}  ", item.name);
        return MessageView {
            lines: plain_lines(
                &msg.text,
                &label,
                style.text_style,
                theme::current().tool_dim,
            ),
            gutter,
            collapsed: false,
        };
    }
    if matches!(msg.role, DisplayRole::Thinking)
        && let Some(lines) = thinking::collapsed_view(
            thinking::tail_rows(mode, msg.thinking_expanded),
            thinking::line_count(&msg.text),
            CLICKABLE,
            |rows| thinking::render_tail(&msg.text, rows, body, style.text_style, None),
        )
    {
        return MessageView {
            lines,
            gutter,
            collapsed: true,
        };
    }
    let mut lines = build_message_lines(msg, &style, body, width);
    if matches!(msg.role, DisplayRole::Notice)
        && let Some(detail) = &msg.detail
    {
        push_notice_detail(&mut lines, detail, msg.detail_expanded, body);
    }
    MessageView {
        lines,
        gutter,
        collapsed: false,
    }
}

fn push_notice_detail(
    lines: &mut Vec<Line<'static>>,
    detail: &NoticeDetail,
    expanded: bool,
    width: u16,
) {
    let mark = if expanded {
        NOTICE_EXPANDED_MARK
    } else {
        NOTICE_COLLAPSED_MARK
    };
    if let Some(last) = lines.last_mut() {
        last.spans
            .push(Span::styled(mark, notice_style().text_style));
    }
    if expanded {
        lines.extend(notice_detail_lines(detail, width));
    }
}

/// Fading every span, highlights too, keeps the output quieter than the
/// conversation while it stays easy to read.
fn notice_detail_lines(detail: &NoticeDetail, width: u16) -> impl Iterator<Item = Line<'static>> {
    let text_style = theme::current().assistant;
    let lines = if detail.markdown {
        text_to_lines(&detail.text, "", text_style, text_style, width, None)
    } else {
        plain_lines(&detail.text, "", text_style, text_style)
    };
    lines.into_iter().map(|mut line| {
        for span in &mut line.spans {
            span.style = theme::dim_style(span.style, NOTICE_DETAIL_DIM);
        }
        line
    })
}

/// Builds ratatui lines for a non-Tool message shown in full at the given
/// width. Shared by `rebuild_line_cache` (new messages) and
/// `reflow_text_segment` (stale-on-resize messages) so both paths produce
/// identical segments. Plan rules span the full `width`, prose the `body`.
fn build_message_lines(
    msg: &DisplayMessage,
    style: &RoleStyle,
    body: u16,
    width: u16,
) -> Vec<Line<'static>> {
    let prefix = message_label(msg, style);
    let text = if !msg.images.is_empty() && msg.text == IMAGE_PLACEHOLDER {
        ""
    } else {
        &msg.text
    };
    let mut lines = if style.use_markdown {
        text_to_lines(
            text,
            prefix,
            style.text_style,
            style.label_style(),
            body,
            style.max_line_bytes,
        )
    } else {
        plain_lines(text, prefix, style.text_style, style.label_style())
    };
    if let Some(pp) = &msg.plan_path {
        if !msg.text.is_empty() {
            let rule = hr_line(width, theme::current().plan_rule);
            lines.insert(0, rule.clone());
            lines.push(rule);
        } else {
            lines.clear();
        }
        if !msg.text.is_empty() {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            pp.to_owned(),
            theme::current().plan_path,
        )));
        lines.push(Line::from(Span::styled(
            format!(
                "{} to open in editor ($VISUAL / $EDITOR)",
                key::OPEN_EDITOR.label
            ),
            theme::current().tool_dim,
        )));
    }
    lines
}
