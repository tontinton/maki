use std::time::{Duration, Instant};

use crate::clipboard::{self, CopyResult};
use crate::components::messages::ClickOutcome;
use crate::components::scrollbar::{ScrollOwner, ScrollTarget, Thumbs};
use crate::selection::{
    self, ContentRegion, DocPos, EdgeScroll, RowPos, ScreenSelection, Selection, SelectionState,
    SelectionZone,
};
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::components::Action;
use crate::components::input::InputAction;
use crate::image;
use crate::repaint::Dirty;

use super::image_paste::{spawn_read, take_ready};
use super::{App, InputWriter, MAIN_CHAT, Msg, ScrollDrag};

pub(super) const EDGE_SCROLL_LINES: i32 = 1;
pub(super) const EDGE_SCROLL_INTERVAL: Duration = Duration::from_millis(25);
pub(super) const FLASH_COPIED: &str = "Copied selection";

impl App {
    pub(super) fn handle_mouse(&mut self, event: MouseEvent) {
        match event.kind {
            // Mouse capture turns the terminal's middle-click paste into a
            // plain button event, so the selection is read back and routed
            // like a bracketed paste.
            MouseEventKind::Down(MouseButton::Middle) => {
                self.mouse_paste_rx
                    .push(spawn_read(clipboard::read_primary_selection));
            }
            // Windows consoles paste on right-click, but mouse capture eats
            // that click, so we read the clipboard ourselves.
            MouseEventKind::Down(MouseButton::Right) if cfg!(windows) => {
                self.mouse_paste_rx.push(spawn_read(clipboard::read_text));
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // tmux keeps the release when it lands on another pane, so an
                // old drag can still be here.
                self.scrollbar_drag = None;
                if self.has_modal_overlay()
                    && self
                        .zone_at(event.row, event.column)
                        .is_some_and(|zone| zone.zone != SelectionZone::Overlay)
                {
                    return;
                }
                if let Some(target) = self.scrollbar_at(event.row, event.column).cloned() {
                    self.selection_state = None;
                    self.scrollbar_drag = Some(ScrollDrag {
                        grab: target.grab_offset(event.row),
                        owner: target.owner,
                    });
                    return;
                }
                if let Some(zone) = self.zone_at(event.row, event.column) {
                    // Move the cursor to the click position in the input area.
                    if zone.zone == SelectionZone::Input {
                        self.input_box
                            .handle_click(zone.area, event.row, event.column);
                    }
                    let pos = self.doc_pos(zone.zone, zone.area, event.row, event.column);
                    self.selection_state = Some(SelectionState::Dragging {
                        sel: Selection::start(pos, zone.area, zone.zone),
                        edge_scroll: None,
                        last_drag_col: event.column,
                    });
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(position) = self.scrollbar_drag.as_ref().and_then(|drag| {
                    self.scroll_targets
                        .iter()
                        .find(|t| t.owner == drag.owner)
                        .map(|t| (drag.owner.clone(), t.position_at_row(event.row, drag.grab)))
                }) {
                    self.scroll_to(&position.0, position.1);
                }
                if self.scrollbar_drag.is_some() {
                    return;
                }
                self.handle_drag(event.row, event.column);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.scrollbar_drag.take().is_some() {
                    return;
                }
                if let Some(SelectionState::Dragging { sel, .. }) = self.selection_state {
                    if !sel.is_empty() {
                        self.selection_state = Some(SelectionState::PendingCopy { sel });
                    } else {
                        let zone = sel.zone;
                        self.selection_state = None;
                        if zone == SelectionZone::Messages {
                            self.click_messages(event.row, event.column, event.modifiers);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The topmost thumb under {col}, {row}. A popup drawn last wins the cell
    /// it covers, the way it wins it on screen.
    fn scrollbar_at(&self, row: u16, col: u16) -> Option<&ScrollTarget> {
        self.scroll_targets
            .iter()
            .rposition(|t| t.holds_thumb(row) && t.area.contains(Position::new(col, row)))
            .map(|idx| &self.scroll_targets[idx])
    }

    /// Scrolls the component that painted the dragged thumb to {position},
    /// which is in the same units its scrollbar draws.
    fn scroll_to(&mut self, owner: &ScrollOwner, position: u32) {
        let row = u16::try_from(position).unwrap_or(u16::MAX);
        match owner {
            ScrollOwner::Messages => self.chats[self.active_chat].scroll_to_row(position),
            ScrollOwner::Input => self.input_box.scroll_to(position),
            ScrollOwner::Btw => self.btw_modal.scroll_to(row),
            ScrollOwner::Help => self.help_modal.scroll_to(row),
            ScrollOwner::Usage => self.usage_modal.scroll_to(row),
            ScrollOwner::Search => self.search_modal.scroll_to(position),
            ScrollOwner::Float(id) => self.float_mgr.scroll_to(*id, position),
            ScrollOwner::FilePicker => self.file_picker.scroll_to(position),
            ScrollOwner::RewindPicker => self.rewind_picker.scroll_to(position),
            ScrollOwner::ThemePicker => self.theme_picker.scroll_to(position),
            ScrollOwner::ModelPicker => self.model_picker.scroll_to(position),
            ScrollOwner::LoginPicker => self.login_picker.scroll_to(position),
            ScrollOwner::McpPicker => self.mcp_picker.scroll_to(position),
            ScrollOwner::Permissions => self.permissions_picker.scroll_to(position),
        }
    }

    /// A moved row whose task tab was deleted, or never restored, has no task
    /// to open, so it takes the click any row would.
    fn click_messages(&mut self, row: u16, col: u16, modifiers: KeyModifiers) {
        let area = self.msg_area();
        let chat = self.active_chat;
        // Ctrl/Cmd-click on a link opens it, the way terminals and editors do
        // it; a plain click keeps the transcript's own click actions.
        if self.ui_config.hyperlinks
            && modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
            && let Some(url) = self.chats[chat]
                .link_hitmap()
                .iter()
                .find(|l| l.contains(row, col))
                .map(|l| l.url.clone())
        {
            self.handle_click_outcome(ClickOutcome::OpenUrl(url));
            return;
        }
        let outcome = self.chats[chat].handle_click(row, col, area);
        let outcome = match outcome {
            ClickOutcome::OpenTask(id) if self.chat_of_task(&id).is_err() => {
                self.chats[chat].toggle_click(row, area)
            }
            outcome => outcome,
        };
        self.handle_click_outcome(outcome);
    }

    pub(super) fn handle_click_outcome(&mut self, outcome: ClickOutcome) {
        match outcome {
            ClickOutcome::OpenTask(id) => {
                if let Err(e) = self.focus_task(&id) {
                    self.flash(e);
                }
            }
            ClickOutcome::MoveCall(id) => {
                self.move_to_background(Some(&id));
            }
            ClickOutcome::OpenUrl(url) => {
                self.pending_actions.push(Action::OpenUrl(url));
            }
            ClickOutcome::Handled | ClickOutcome::None => {}
        }
    }

    /// What the chat input does with a paste no one else took: a line that is
    /// an image path attaches the image, otherwise the text goes in.
    pub(super) fn builtin_paste(&mut self, text: &str) {
        // A finished tab has no input box, so the paste goes to the main
        // chat, the way typed keys do.
        if !self.chat_accepts_input() {
            self.last_esc = None;
            self.set_active_chat(MAIN_CHAT);
        }
        let mut any_image = false;
        for line in text.lines() {
            if let Some((path, media_type)) = image::try_parse_image_path(line) {
                self.start_file_image_paste(path, media_type);
                any_image = true;
            }
        }
        if !any_image && let InputAction::Changed = self.input_box.handle_paste(text) {
            self.input_changed(InputWriter::Anyone);
        }
    }

    /// The text is read in the background, so it comes back as a paste typed
    /// now and waits behind any keys still held, like one from the terminal.
    pub fn poll_mouse_paste(&mut self) -> Dirty {
        let mut dirty = Dirty::NO;
        while let Some(selection) = take_ready(&mut self.mouse_paste_rx) {
            dirty = Dirty::YES;
            if let Some(text) = selection.filter(|text| !text.is_empty()) {
                let actions = self.update(Msg::Paste(text));
                self.pending_actions.extend(actions);
            }
        }
        dirty
    }

    pub(super) fn handle_scroll(&mut self, column: u16, row: u16, delta: i32) {
        let drag_zone = match self.selection_state {
            Some(SelectionState::Dragging { ref sel, .. }) => Some(sel.zone),
            _ => None,
        };
        match self.scroll_at(column, row, delta) {
            Some(zone) if drag_zone == Some(zone) => self.drag_selection_to(row, column),
            _ => self.clear_selection_unless_pending_copy(),
        }
    }

    fn handle_drag(&mut self, row: u16, col: u16) {
        let Some(SelectionState::Dragging {
            sel,
            edge_scroll,
            last_drag_col,
        }) = &mut self.selection_state
        else {
            return;
        };
        *last_drag_col = col;
        let (zone, area) = (sel.zone, sel.area);

        let at_top = row <= area.y;
        let at_bottom = row + 1 >= area.bottom();

        if at_top || at_bottom {
            let dir = if at_top {
                EDGE_SCROLL_LINES
            } else {
                -EDGE_SCROLL_LINES
            };
            let first_edge_hit = edge_scroll.is_none();
            edge_scroll
                .get_or_insert_with(|| EdgeScroll {
                    dir,
                    last_tick: Instant::now(),
                })
                .dir = dir;
            if first_edge_hit {
                self.scroll_zone(zone, dir);
            }
            self.update_selection_to_edge(col);
        } else {
            *edge_scroll = None;
            self.drag_selection_to(row, col);
        }
    }

    /// Moves the drag cursor, always in the zone and area the drag started in.
    /// Reading the document position needs `&self` while writing it needs
    /// `&mut self`, hence the two matches.
    fn drag_selection_to(&mut self, row: u16, col: u16) {
        let Some(SelectionState::Dragging { ref sel, .. }) = self.selection_state else {
            return;
        };
        let pos = self.doc_pos(sel.zone, sel.area, row, col);
        if let Some(SelectionState::Dragging { sel, .. }) = &mut self.selection_state {
            sel.update(pos);
        }
    }

    fn update_selection_to_edge(&mut self, col: u16) {
        let Some(SelectionState::Dragging {
            ref sel,
            ref edge_scroll,
            ..
        }) = self.selection_state
        else {
            return;
        };
        let edge_row = if edge_scroll.as_ref().is_some_and(|es| es.dir > 0) {
            sel.area.y
        } else {
            sel.area.bottom().saturating_sub(1)
        };
        self.drag_selection_to(edge_row, col);
    }

    pub fn tick_edge_scroll(&mut self) -> Dirty {
        let (dir, zone, col) = match self.selection_state {
            Some(SelectionState::Dragging {
                ref sel,
                ref mut edge_scroll,
                last_drag_col,
            }) => {
                let Some(es) = edge_scroll else {
                    return Dirty::NO;
                };
                if es.last_tick.elapsed() < EDGE_SCROLL_INTERVAL {
                    return Dirty::NO;
                }
                let dir = es.dir;
                es.last_tick = Instant::now();
                (dir, sel.zone, last_drag_col)
            }
            _ => return Dirty::NO,
        };

        self.scroll_zone(zone, dir);
        self.update_selection_to_edge(col);
        Dirty::YES
    }

    pub(super) fn copy_selection(
        &mut self,
        buf: &mut ratatui::buffer::Buffer,
        sel: &Selection,
        render_chat: usize,
        thumbs: &Thumbs,
    ) {
        let text = match sel.zone {
            SelectionZone::Messages => {
                let msg_area = self.msg_area();
                self.chats[render_chat].extract_selection_text(sel, msg_area)
            }
            SelectionZone::Input => {
                let Some(screen_sel) = self.screen_selection(sel, render_chat) else {
                    self.selection_state = None;
                    return;
                };
                self.input_box.selected_text(sel.area, &screen_sel)
            }
            SelectionZone::Overlay => {
                let Some(screen_sel) = self.screen_selection(sel, render_chat) else {
                    self.selection_state = None;
                    return;
                };
                let regions = [ContentRegion {
                    area: sel.area,
                    ..Default::default()
                }];
                selection::extract_selected_text(&thumbs.uncovered(buf), &screen_sel, &regions)
            }
        };

        self.copy(&text);
        self.selection_state = None;
    }

    pub(super) fn copy(&mut self, text: &str) {
        match self.clipboard.copy_text(text) {
            Ok(CopyResult::Noop) => {}
            Ok(CopyResult::Copied) => self.status_bar.flash(FLASH_COPIED.into()),
            Err(e) => self.status_bar.flash(format!("Copy failed: {e}")),
        }
    }

    pub(super) fn zone_at(&self, row: u16, col: u16) -> Option<selection::SelectableZone> {
        self.zones.zone_at(row, col)
    }

    /// Wrap the active chat's link cells in OSC 8 escapes, after the frame is
    /// painted and before the diff is flushed. Cells under an overlay are
    /// left alone: the overlay owns them now.
    pub(crate) fn mark_hyperlinks(&self, buffer: &mut ratatui::buffer::Buffer) {
        if !self.ui_config.hyperlinks {
            return;
        }
        let links = self.chats[self.active_chat].link_hitmap();
        crate::hyperlinks::mark(buffer, links, |row, col| {
            matches!(
                self.zone_at(row, col).map(|z| z.zone),
                Some(SelectionZone::Messages)
            )
        });
    }

    /// The one place a screen position becomes a document position. The
    /// transcript's document is segments, every other zone's is a flat list of
    /// rows starting at that zone's own scroll offset.
    pub(super) fn doc_pos(&self, zone: SelectionZone, area: Rect, row: u16, col: u16) -> DocPos {
        let rel = selection::row_in_area(row, area);
        let col = selection::clamp_col(col, area);
        match zone {
            SelectionZone::Messages => self.chats[self.active_chat].doc_pos_at(rel, col),
            SelectionZone::Input => {
                DocPos::flat(self.input_box.scroll_y().saturating_add(rel), col)
            }
            SelectionZone::Overlay => DocPos::flat(rel, col),
        }
    }

    pub(super) fn screen_selection(&self, sel: &Selection, chat: usize) -> Option<ScreenSelection> {
        match sel.zone {
            SelectionZone::Messages => sel.to_screen(|pos| self.chats[chat].project_row(pos)),
            SelectionZone::Input => {
                sel.to_screen(|pos| RowPos::flat(pos, sel.area, self.input_box.scroll_y()))
            }
            SelectionZone::Overlay => sel.to_screen(|pos| RowPos::flat(pos, sel.area, 0)),
        }
    }

    pub(super) fn scroll_zone(&mut self, zone: SelectionZone, delta: i32) {
        match zone {
            SelectionZone::Messages => self.chats[self.active_chat].scroll(delta),
            SelectionZone::Input => self.input_box.scroll(delta),
            SelectionZone::Overlay => {}
        }
    }

    pub(super) fn msg_area(&self) -> Rect {
        self.zones
            .find(SelectionZone::Messages)
            .map(|z| {
                let a = z.area;
                Rect::new(a.x, a.y, a.width.saturating_sub(1), a.height)
            })
            .unwrap_or_default()
    }
}
