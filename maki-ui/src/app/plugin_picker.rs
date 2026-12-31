//! The list a plugin has the user pick from, in the picker maki has for lists of its own. All
//! of it but a key that acts stays here, so a slow link shows only then.

use crossterm::event::KeyEvent;
use maki_protocol::{CommandKey, OpenPick, SessionView, UiInput, WinId};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use super::App;
use super::host_windows::{OFFLINE_NOTE, clean, clean_hints, title_of};
use super::queue::MessageQueue;
use crate::components::Overlay;
use crate::components::list_picker::own_keys::{Did, PickKey};
use crate::components::list_picker::{
    Key, ListPicker, PickDid, PickList, PickPatch, PickRow, PickerItem, RowId, SnapshotSpan,
};
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Cadence;

const LIST_GONE: &str = "The list closed, as its host started anew";

/// With its text cleaned, see [`clean_row`].
impl PickerItem for PickRow {
    fn label(&self) -> &str {
        &self.label
    }

    fn section(&self) -> Option<&str> {
        self.section.as_deref()
    }

    fn row_id(&self) -> Option<&RowId> {
        Some(&self.id)
    }

    fn icon(&self) -> &[SnapshotSpan] {
        &self.icon
    }

    fn detail_parts(&self) -> &[SnapshotSpan] {
        &self.detail
    }

    fn elastic_part(&self) -> Option<usize> {
        self.elastic.map(usize::from)
    }

    fn section_detail(&self) -> &[SnapshotSpan] {
        &self.section_detail
    }

    fn depth(&self) -> u8 {
        self.depth
    }

    fn locked(&self) -> Option<&str> {
        self.locked.as_deref()
    }

    fn confirm(&self, key: Key) -> Option<&str> {
        let mut asks = self.confirm.iter();
        let (_, question) = asks.find(|(asks, _)| Key::parse(asks) == Ok(key))?;
        Some(question)
    }
}

/// All a screen shows of `told`. Its id stays as the host knows it.
fn clean_row(told: &PickRow) -> PickRow {
    let mut row = told.clone();
    row.label = clean(&row.label);
    for text in [&mut row.section, &mut row.locked].into_iter().flatten() {
        *text = clean(text);
    }
    for (_, question) in &mut row.confirm {
        *question = clean(question);
    }
    let parts = [&mut row.icon, &mut row.detail, &mut row.section_detail];
    for part in parts.into_iter().flatten() {
        part.text = clean(&part.text);
    }
    row
}

fn told<'a>(view: &'a SessionView, win: &WinId) -> Option<&'a OpenPick> {
    view.picks.iter().find(|pick| pick.win == *win)
}

struct Slot {
    win: WinId,
    picker: ListPicker<PickRow>,
    says_moves: bool,
    /// The row the plugin knows the cursor to be on.
    rests_on: Option<RowId>,
    /// The word of it, until the host has that. Only then the next one goes out.
    moved: Option<CommandKey>,
    /// The user moved or typed, so the cursor is his.
    is_touched: bool,
    is_offline: bool,
}

impl Slot {
    fn open(told: &OpenPick, host: Option<&str>) -> Self {
        let PickList {
            query,
            cursor,
            keys,
            says_moves,
            rows,
            ..
        } = &told.list;
        let keys = keys.iter().filter_map(|told| {
            Some(PickKey {
                key: Key::parse(&told.key).ok()?,
                then: told.then,
                confirm: told.confirm.as_deref().map(clean),
                prompt: told.prompt.as_deref().map(clean),
            })
        });
        let mut picker = ListPicker::new(ScrollOwner::PluginPicker)
            .with_word_filter()
            .with_own_keys(keys.collect());
        picker.open(rows.iter().map(clean_row).collect(), "");
        if !query.is_empty() {
            picker.handle_paste(query);
        }
        let mut slot = Self {
            win: told.win.clone(),
            picker,
            says_moves: *says_moves,
            rests_on: None,
            moved: None,
            is_touched: false,
            is_offline: false,
        };
        slot.dress(&told.list, host);
        slot.put_cursor(cursor.as_ref());
        slot.rests_on = slot.selected().cloned();
        slot
    }

    fn selected(&self) -> Option<&RowId> {
        self.picker.selected_item().map(|row| &row.id)
    }

    /// Everything around the rows.
    fn dress(&mut self, list: &PickList, host: Option<&str>) {
        let note = self.is_offline.then_some(OFFLINE_NOTE);
        self.picker.set_title(title_of(host, note, &list.title));
        self.picker.set_footer(clean_hints(&list.footer));
        let notice = Some(clean(&list.notice)).filter(|notice| !notice.is_empty());
        self.picker.set_notice(notice);
    }

    fn put_cursor(&mut self, cursor: Option<&RowId>) {
        if let Some(cursor) = cursor.filter(|_| !self.is_touched) {
            self.picker.select_item_by(|row| row.id == *cursor);
        }
    }

    /// Keeps what the user typed, and his cursor on its row.
    fn show_rows(&mut self, rows: &[PickRow]) {
        self.picker
            .replace_items(rows.iter().map(clean_row).collect());
    }
}

/// One for each tab, and the newest wins.
#[derive(Default)]
pub(crate) struct PluginPicker(Option<Slot>);

impl PluginPicker {
    pub(super) fn end(&mut self, win: &WinId) {
        self.0.take_if(|slot| slot.win == *win);
    }

    pub(super) fn answered(&mut self, command: &CommandKey) {
        if let Some(slot) = &mut self.0 {
            slot.moved.take_if(|moved| moved == command);
        }
    }

    pub(super) fn contains(&self, pos: Position) -> bool {
        self.0
            .as_ref()
            .is_some_and(|slot| slot.picker.contains(pos))
    }

    pub(super) fn scroll(&mut self, delta: i32) {
        if let Some(slot) = &mut self.0 {
            slot.picker.scroll(delta);
        }
    }

    /// Takes the cursor along.
    pub(super) fn scroll_to(&mut self, offset: u32) {
        if let Some(slot) = &mut self.0 {
            slot.is_touched = true;
            slot.picker.scroll_to(offset);
        }
    }

    pub(super) fn handle_paste(&mut self, text: &str) {
        if let Some(slot) = &mut self.0 {
            slot.is_touched = true;
            slot.picker.handle_paste(text);
        }
    }

    pub(super) fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        match &mut self.0 {
            Some(slot) => slot.picker.view(frame, area),
            None => (Rect::default(), None),
        }
    }

    /// Tells the host what needs no key: that the list is closed, or where the cursor rests.
    /// Returns the list if it closed.
    fn sync(&mut self, queue: &MessageQueue, is_reachable: bool) -> Option<WinId> {
        let slot = self.0.as_mut()?;
        let win = slot.win.clone();
        if !slot.picker.is_open() {
            self.0 = None;
            queue.tell_ui(UiInput::Close { win: win.clone() });
            return Some(win);
        }
        if slot.says_moves
            && is_reachable
            && slot.moved.is_none()
            && let Some(row) = slot.selected().cloned()
            && slot.rests_on.as_ref() != Some(&row)
        {
            slot.rests_on = Some(row.clone());
            let did = PickDid::Moved { row };
            slot.moved = queue.tell_ui(UiInput::Pick { win, did });
        }
        None
    }
}

impl Overlay for PluginPicker {
    fn is_open(&self) -> bool {
        self.0.as_ref().is_some_and(|slot| slot.picker.is_open())
    }

    /// The host hears of it with the next [`App::tell_plugins`].
    fn close(&mut self) {
        if let Some(slot) = &mut self.0 {
            slot.picker.close();
        }
    }

    fn is_prompting(&self) -> bool {
        false
    }

    fn cadence(&self) -> Cadence {
        let slot = self.0.as_ref();
        slot.map_or(Cadence::IDLE, |slot| slot.picker.cadence())
    }
}

impl App {
    /// `win` is in the fold.
    pub(super) fn show_pick(&mut self, win: &WinId) {
        let host = self.host_windows.host.as_deref();
        if let Some(told) = told(&self.view, win) {
            self.plugin_picker.0 = Some(Slot::open(told, host));
        }
    }

    pub(super) fn change_pick(&mut self, win: &WinId, patch: &PickPatch) {
        let host = self.host_windows.host.as_deref();
        let slot = self
            .plugin_picker
            .0
            .as_mut()
            .filter(|slot| slot.win == *win);
        if let Some((slot, told)) = slot.zip(told(&self.view, win)) {
            slot.dress(&told.list, host);
            if patch.rows.is_some() {
                slot.show_rows(&told.list.rows);
            }
            slot.put_cursor(patch.cursor.as_ref());
        }
    }

    /// The fold came anew. A list that is still there goes on as the user left it.
    pub(super) fn remake_pick(&mut self) {
        let view = &self.view;
        let closed = &mut self.host_windows.closed;
        closed.retain(|win| told(view, win).is_some() || view.ui.iter().any(|it| it.win == *win));
        let mut newest_first = view.picks.iter().rev();
        let told = newest_first
            .find(|pick| self.queue.is_for_tab(pick.to.as_ref()) && !closed.contains(&pick.win));
        let host = self.host_windows.host.as_deref();
        match (&mut self.plugin_picker.0, told) {
            (Some(slot), Some(told)) if slot.win == told.win => {
                slot.dress(&told.list, host);
                slot.show_rows(&told.list.rows);
                slot.put_cursor(told.list.cursor.as_ref());
            }
            (slot, Some(told)) => *slot = Some(Slot::open(told, host)),
            (slot, None) => {
                if slot.take().is_some() {
                    self.flash(LIST_GONE.to_owned());
                }
            }
        }
    }

    pub(super) fn tell_pick(&mut self, is_reachable: bool) {
        if let Some(slot) = &mut self.plugin_picker.0
            && slot.is_offline == is_reachable
            && let Some(told) = told(&self.view, &slot.win)
        {
            slot.is_offline = !is_reachable;
            slot.dress(&told.list, self.host_windows.host.as_deref());
        }
        let closed = self.plugin_picker.sync(&self.queue, is_reachable);
        self.host_windows.closed.extend(closed);
    }

    /// A key that acts needs the host. Without one in reach the list stays as it is.
    pub(super) fn plugin_picker_key(&mut self, key: KeyEvent) {
        let offline = self.out_of_reach();
        let Some(slot) = &mut self.plugin_picker.0 else {
            return;
        };
        if let Some(why) = offline.filter(|_| slot.picker.acts(key)) {
            return self.flash(why.to_owned());
        }
        slot.is_touched = true;
        match slot.picker.handle_own_key(key) {
            Did::Consumed | Did::Closed => {}
            Did::Locked(why) => self.flash(why),
            Did::Pressed(did) => {
                let win = slot.win.clone();
                let closed = (!slot.picker.is_open()).then(|| win.clone());
                let command = self.queue.tell_ui(UiInput::Pick { win, did });
                if let Some(win) = closed {
                    self.plugin_picker.end(&win);
                    self.host_windows.closed.push(win);
                    if let Some(command) = command {
                        self.hold_for_host(command, Vec::new());
                    }
                }
            }
        }
        let _ = self.tell_plugins();
    }
}
