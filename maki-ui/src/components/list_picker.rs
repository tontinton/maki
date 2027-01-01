mod filter;
pub mod own_keys;
mod row;

use self::filter::{Filter, Query};
use self::own_keys::{Asks, PickKey};
use self::row::Look;
use crate::components::Overlay;
use crate::components::keybindings::key;
use crate::components::modal::{BORDER, Modal};
use crate::components::scrollbar::{ScrollOwner, render_vertical_scrollbar};
use crate::components::{chevron_span, hint_footer, is_ctrl, render_field};
use crate::repaint::Cadence;
use crate::text_buffer::TextBuffer;
use crate::theme;

use crossterm::event::{KeyCode, KeyEvent};
pub use maki_agent::SnapshotSpan;
pub use maki_agent::pick::{PickDid, PickList, PickPatch, PickRow, RowId, Then};
pub use maki_lua::Key;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

const NO_MATCHES: &str = "No matches";
const ERROR_LABEL: &str = "Error: ";
const MIN_WIDTH_PERCENT: u16 = 65;
/// Fits a long model id next to its tier and price columns.
const MIN_WIDTH_COLS: u16 = 72;
const MAX_HEIGHT_PERCENT: u16 = 80;
const SEARCH_ROW: u16 = 1;
const DETAIL_RIGHT_PAD: u16 = 1;

/// Key and action pairs for the bottom border, empty for none.
type Hints = &'static [(&'static str, &'static str)];

pub trait PickerItem {
    fn label(&self) -> &str;
    fn suffix(&self) -> Option<&str> {
        None
    }
    fn detail(&self) -> Option<&str> {
        None
    }
    fn section(&self) -> Option<&str> {
        None
    }
    fn is_spinning(&self) -> bool {
        false
    }
    fn is_highlighted(&self) -> bool {
        false
    }
    /// Drawn in place of its section header, so the cursor can land on the
    /// section itself. It stands out by style, so it gets no spacer above.
    fn is_section_row(&self) -> bool {
        false
    }
    /// A state line rather than a choice, such as "no rules here". Drawn in
    /// the inactive color so it never reads as selectable content.
    fn is_placeholder(&self) -> bool {
        false
    }
    /// Left out of the list until a search reaches for it.
    fn is_hidden(&self) -> bool {
        false
    }
    /// The cursor and a question stay on a row with an id when the rows are
    /// replaced. A list with keys of its own needs one on each row.
    fn row_id(&self) -> Option<&RowId> {
        None
    }
    /// In front of the label, with spinners as in the windows of plugins.
    fn icon(&self) -> &[SnapshotSpan] {
        &[]
    }
    /// A detail in more than one color, drawn instead of [`Self::detail`].
    /// Unlike that one it gives way to the label.
    fn detail_parts(&self) -> &[SnapshotSpan] {
        &[]
    }
    /// Which of the parts a narrow row cuts, so the ones after it stay whole.
    fn elastic_part(&self) -> Option<usize> {
        None
    }
    /// At the end of the section header, read from the first row under it.
    fn section_detail(&self) -> &[SnapshotSpan] {
        &[]
    }
    /// The row belongs to the last one above it with a smaller depth.
    fn depth(&self) -> u8 {
        0
    }
    /// Why the row cannot be picked.
    fn locked(&self) -> Option<&str> {
        None
    }
    /// What the row asks before {key} acts on it.
    fn confirm(&self, _key: Key) -> Option<&str> {
        None
    }
}

impl PickerItem for String {
    fn label(&self) -> &str {
        self
    }
}

pub enum PickerAction<T> {
    Consumed,
    Select(T),
    Toggle(usize, bool),
    Close,
}

pub struct ListPicker<T> {
    owner: ScrollOwner,
    state: Option<State<T>>,
    title: String,
    max_visible: Option<u16>,
    footer: Vec<(String, String)>,
    error_text: Option<String>,
    filter: Filter,
    keys: Vec<PickKey>,
}

struct State<T> {
    items: Vec<T>,
    filtered: Vec<usize>,
    selected: usize,
    search: TextBuffer,
    scroll_offset: usize,
    viewport_height: usize,
    inner_area: Rect,
    enabled: Option<Vec<bool>>,
    query: Query,
    notice: Option<String>,
    /// Always about the selected row, so it ends when the cursor leaves it.
    asks: Option<Asks>,
}

impl<T: PickerItem> State<T> {
    fn new(items: Vec<T>, filter: Filter) -> Self {
        let mut state = Self {
            items,
            filtered: Vec::new(),
            selected: 0,
            search: TextBuffer::new(String::new()),
            scroll_offset: 0,
            viewport_height: 20,
            inner_area: Rect::default(),
            enabled: None,
            query: Query::new(filter),
            notice: None,
            asks: None,
        };
        state.rebuild_filter();
        state
    }

    fn replace_items(&mut self, items: Vec<T>) {
        let selected = self.selected_item_index();
        let id = selected.and_then(|idx| self.items[idx].row_id()).cloned();
        self.items = items;
        self.rebuild_filter();
        let is_same_row = id.is_some_and(|id| self.follow(&id));
        if !is_same_row {
            self.asks = None;
        }
        self.clamp_selection();
    }

    /// Puts the cursor on the row {id}, or on another one with its key, and
    /// answers whether it is the very same row.
    fn follow(&mut self, id: &RowId) -> bool {
        let position = |is_it: &dyn Fn(&RowId) -> bool| {
            let mut rows = self.filtered.iter();
            rows.position(|&idx| self.items[idx].row_id().is_some_and(is_it))
        };
        let same = position(&|other| other == id);
        if let Some(at) = same.or_else(|| position(&|other| other.key == id.key)) {
            self.selected = at;
        }
        same.is_some()
    }

    fn rebuild_filter(&mut self) {
        self.filtered = self.query.apply(self.search.value(), &self.items);
    }

    fn clamp_selection(&mut self) {
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll_offset = 0;
        } else {
            self.selected = self.selected.min(self.filtered.len() - 1);
            self.scroll_offset = self.scroll_offset.min(self.selected);
        }
    }

    fn update_search_and_clamp(&mut self) {
        self.rebuild_filter();
        self.asks = None;
        if let Some(first) = self.query.first_hit(&self.items, &self.filtered) {
            self.selected = first;
        }
        self.clamp_selection();
    }

    fn select(&mut self, selected: usize) {
        if self.selected != selected {
            self.selected = selected;
            self.asks = None;
        }
    }

    /// Moves the cursor if {key} is one that does, and answers whether it is.
    fn navigate(&mut self, key: KeyEvent) -> bool {
        match key.code {
            _ if key::SCROLL_HALF_UP.matches(key) => self.page_up(),
            _ if key::SCROLL_HALF_DOWN.matches(key) => self.page_down(),
            _ if is_ctrl(&key) => return false,
            KeyCode::Up => self.move_up(),
            KeyCode::Down => self.move_down(),
            KeyCode::PageUp => self.page_up(),
            KeyCode::PageDown => self.page_down(),
            _ => return false,
        }
        true
    }

    fn move_up(&mut self) {
        let len = self.filtered.len();
        if len == 0 {
            return;
        }
        self.selected = if self.selected == 0 {
            len - 1
        } else {
            self.selected - 1
        };
        self.ensure_visible();
    }

    fn page_up(&mut self) {
        let len = self.filtered.len();
        if len == 0 {
            return;
        }
        let step = self.viewport_height.max(1);
        self.selected = self.selected.saturating_sub(step);
        self.ensure_visible();
    }

    fn page_down(&mut self) {
        let len = self.filtered.len();
        if len == 0 {
            return;
        }
        let step = self.viewport_height.max(1);
        self.selected = (self.selected + step).min(len - 1);
        self.ensure_visible();
    }

    fn move_down(&mut self) {
        let len = self.filtered.len();
        if len == 0 {
            return;
        }
        self.selected = if self.selected == len - 1 {
            0
        } else {
            self.selected + 1
        };
        self.ensure_visible();
    }

    fn ensure_visible(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        }
        let visual = visual_rows_in_range(
            &self.filtered,
            &self.items,
            self.scroll_offset,
            self.selected + 1,
        );
        if visual > self.viewport_height {
            self.scroll_offset = find_scroll_offset_for(
                &self.filtered,
                &self.items,
                self.selected,
                self.viewport_height,
            );
        }
        let max_offset =
            find_scroll_offset_for_bottom(&self.filtered, &self.items, self.viewport_height);
        self.scroll_offset = self.scroll_offset.min(max_offset);
    }

    fn selected_item_index(&self) -> Option<usize> {
        self.filtered.get(self.selected).copied()
    }
}

impl<T: PickerItem> ListPicker<T> {
    pub fn new(owner: ScrollOwner) -> Self {
        Self {
            owner,
            state: None,
            title: String::new(),
            max_visible: None,
            footer: Vec::new(),
            error_text: None,
            filter: Filter::Fuzzy,
            keys: Vec::new(),
        }
    }

    pub fn with_max_visible(mut self, max: u16) -> Self {
        self.max_visible = Some(max);
        self
    }

    pub fn with_footer(mut self, hints: Hints) -> Self {
        let owned = |&(key, does): &(&str, &str)| (key.to_owned(), does.to_owned());
        self.footer = hints.iter().map(owned).collect();
        self
    }

    pub fn set_footer(&mut self, hints: Vec<(String, String)>) {
        self.footer = hints;
    }

    pub fn set_title(&mut self, title: String) {
        self.title = title;
    }

    pub fn open_toggleable(&mut self, items: Vec<T>, enabled: Vec<bool>, title: impl Into<String>) {
        assert_eq!(
            items.len(),
            enabled.len(),
            "items and enabled must have same length"
        );
        self.title = title.into();
        let mut state = State::new(items, self.filter);
        state.enabled = Some(enabled);
        self.state = Some(state);
    }

    pub fn open(&mut self, items: Vec<T>, title: impl Into<String>) {
        self.title = title.into();
        self.state = Some(State::new(items, self.filter));
    }

    pub fn select(&mut self, index: usize) {
        if let Some(s) = self.state.as_mut() {
            s.select(index.min(s.filtered.len().saturating_sub(1)));
            s.ensure_visible();
        }
    }

    pub fn select_item_by(&mut self, predicate: impl Fn(&T) -> bool) -> bool {
        let Some(s) = self.state.as_mut() else {
            return false;
        };
        let Some(selected) = s
            .filtered
            .iter()
            .position(|&item_idx| predicate(&s.items[item_idx]))
        else {
            return false;
        };
        s.select(selected);
        s.ensure_visible();
        true
    }

    pub fn set_error_text(&mut self, text: Option<String>) {
        self.error_text = text.map(|text| format!("{ERROR_LABEL}{text}"));
    }

    /// A line in the error style that is not a failure, such as a question
    /// to confirm before acting.
    pub fn set_alert_text(&mut self, text: Option<String>) {
        self.error_text = text;
    }

    /// A dim line under the list, for state that is not an item.
    pub fn set_notice(&mut self, notice: Option<impl Into<String>>) {
        if let Some(s) = self.state.as_mut() {
            s.notice = notice.map(Into::into);
        }
    }

    pub fn replace_items(&mut self, items: Vec<T>) {
        if let Some(s) = self.state.as_mut() {
            s.replace_items(items);
        }
    }

    pub fn replace_toggleable(&mut self, items: Vec<T>, enabled: Vec<bool>) {
        if let Some(s) = self.state.as_mut() {
            s.enabled = Some(enabled);
            s.replace_items(items);
        }
    }

    pub fn is_open(&self) -> bool {
        self.state.is_some()
    }

    pub fn cadence(&self) -> Cadence {
        Cadence::when(
            self.state
                .as_ref()
                .is_some_and(|s| s.items.iter().any(row::is_spinning)),
            Cadence::SPINNER,
        )
    }

    pub fn close(&mut self) {
        self.state = None;
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.inner_area.contains(pos))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PickerAction<T> {
        if self.state.is_none() {
            return PickerAction::Close;
        }
        self.handle_ready_key(key)
    }

    fn handle_ready_key(&mut self, key: KeyEvent) -> PickerAction<T> {
        let s = self
            .state
            .as_mut()
            .expect("handle_ready_key called without state");

        if key::QUIT.matches(key) {
            self.state = None;
            return PickerAction::Close;
        }
        if key::DELETE_WORD.matches(key) {
            s.search.remove_word_before_cursor();
            s.update_search_and_clamp();
            return PickerAction::Consumed;
        }
        if s.navigate(key) || is_ctrl(&key) {
            return PickerAction::Consumed;
        }
        match key.code {
            KeyCode::Enter => {
                let idx = s.selected_item_index();
                if let (Some(enabled), Some(idx)) = (&mut s.enabled, idx) {
                    enabled[idx] = !enabled[idx];
                    return PickerAction::Toggle(idx, enabled[idx]);
                }
                if s.enabled.is_some() {
                    return PickerAction::Consumed;
                }
                match idx {
                    Some(idx) => {
                        let mut state = self.state.take().unwrap();
                        PickerAction::Select(state.items.swap_remove(idx))
                    }
                    None => PickerAction::Consumed,
                }
            }
            KeyCode::Esc => {
                self.state = None;
                PickerAction::Close
            }
            KeyCode::Char(c) => {
                s.search.push_char(c);
                s.update_search_and_clamp();
                PickerAction::Consumed
            }
            KeyCode::Backspace => {
                s.search.remove_char();
                s.update_search_and_clamp();
                PickerAction::Consumed
            }
            KeyCode::Left => {
                s.search.move_left();
                PickerAction::Consumed
            }
            KeyCode::Right => {
                s.search.move_right();
                PickerAction::Consumed
            }
            KeyCode::Home => {
                s.search.move_home();
                PickerAction::Consumed
            }
            KeyCode::End => {
                s.search.move_end();
                PickerAction::Consumed
            }
            _ => PickerAction::Consumed,
        }
    }

    pub fn selected_item(&self) -> Option<&T> {
        let s = self.state.as_ref()?;
        s.selected_item_index().map(|i| &s.items[i])
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.state.as_ref().and_then(|s| s.selected_item_index())
    }

    /// Closes with the selected item, for pickers that commit on more than
    /// Enter. Stays open when nothing is selected.
    pub fn take_selected(&mut self) -> Option<T> {
        let idx = self.selected_index()?;
        let mut state = self.state.take()?;
        Some(state.items.swap_remove(idx))
    }

    pub fn item(&self, idx: usize) -> Option<&T> {
        self.state.as_ref().and_then(|s| s.items.get(idx))
    }

    pub fn handle_paste(&mut self, text: &str) {
        let Some(s) = self.state.as_mut() else {
            return;
        };
        if let Some(Asks::Text(prompt)) = &mut s.asks {
            prompt.text.insert_text(text);
            return;
        }
        s.search.insert_text(text);
        s.update_search_and_clamp();
    }

    pub fn scroll(&mut self, delta: i32) {
        let Some(s) = self.state.as_mut() else {
            return;
        };
        if delta > 0 {
            s.scroll_offset = s.scroll_offset.saturating_sub(delta as usize);
        } else {
            let total_visual = visual_rows_in_range(&s.filtered, &s.items, 0, s.filtered.len());
            let max_offset = if total_visual <= s.viewport_height {
                0
            } else {
                find_scroll_offset_for_bottom(&s.filtered, &s.items, s.viewport_height)
            };
            s.scroll_offset = (s.scroll_offset + delta.unsigned_abs() as usize).min(max_offset);
        }
    }

    /// Scrolls to the visual row {offset}, the unit the scrollbar draws, and
    /// down to the item that starts there.
    pub fn scroll_to(&mut self, offset: u32) {
        let Some(s) = self.state.as_mut() else {
            return;
        };
        let len = s.filtered.len();
        // The cursor would move with the view, and typed text is lost with
        // the row it is about.
        if len == 0 || matches!(s.asks, Some(Asks::Text(_))) {
            return;
        }
        let rows = |start, end| visual_rows_in_range(&s.filtered, &s.items, start, end);
        let offset = offset as usize;
        let bottom = find_scroll_offset_for_bottom(&s.filtered, &s.items, s.viewport_height);
        // A view that opens mid-section draws its header again, a row the
        // scrollbar does not count, so its end has to mean the last item.
        let scroll_offset = if offset >= rows(0, len).saturating_sub(s.viewport_height) {
            bottom
        } else {
            (1..=len)
                .take_while(|&end| rows(0, end) <= offset)
                .count()
                .min(bottom)
        };
        // Left behind, the selection would drag the next frame back to itself,
        // and Enter would pick a row nobody can see.
        let last = (scroll_offset + 1..len)
            .take_while(|&idx| rows(scroll_offset, idx + 1) <= s.viewport_height)
            .last()
            .unwrap_or(scroll_offset);
        s.select(s.selected.clamp(scroll_offset, last));
        s.scroll_offset = scroll_offset;
    }

    pub fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        match self.state.as_mut() {
            None => (Rect::default(), None),
            Some(s) => render_ready(
                frame,
                area,
                s,
                &self.title,
                self.max_visible,
                &self.footer,
                self.error_text.as_deref(),
                &self.owner,
            ),
        }
    }
}

impl<T: PickerItem> Overlay for ListPicker<T> {
    fn is_prompting(&self) -> bool {
        false
    }

    fn is_open(&self) -> bool {
        self.is_open()
    }

    fn close(&mut self) {
        self.close()
    }

    fn cadence(&self) -> Cadence {
        self.cadence()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_ready<T: PickerItem>(
    frame: &mut Frame,
    area: Rect,
    s: &mut State<T>,
    title: &str,
    max_visible: Option<u16>,
    footer: &[(String, String)],
    error_text: Option<&str>,
    owner: &ScrollOwner,
) -> (Rect, Option<Position>) {
    let notice = s.notice.clone();
    let content_rows = if s.filtered.is_empty() {
        1
    } else {
        let rows = visual_rows_in_range(&s.filtered, &s.items, 0, s.filtered.len()) as u16;
        match max_visible {
            Some(max) => rows.min(max),
            None => rows,
        }
    };
    let error_rows = error_text.is_some() as u16;
    let notice_rows = notice.is_some() as u16;
    let footer = (!footer.is_empty()).then(|| hint_footer(footer));
    let footer_width = footer.as_ref().map_or(0, |footer| footer.width() as u16);
    let modal = Modal {
        title,
        width_percent: MIN_WIDTH_PERCENT,
        min_width: footer_width.max(MIN_WIDTH_COLS) + BORDER,
        max_height_percent: MAX_HEIGHT_PERCENT,
    };
    let (popup, inner) = modal.render_with_footer(
        frame,
        area,
        content_rows + SEARCH_ROW + error_rows + notice_rows,
        footer,
    );
    let viewport_h = inner
        .height
        .saturating_sub(error_rows + notice_rows + SEARCH_ROW);
    s.viewport_height = viewport_h as usize;
    s.ensure_visible();

    let mut constraints: Vec<Constraint> =
        Vec::with_capacity(3 + error_text.is_some() as usize + notice.is_some() as usize);
    if error_text.is_some() {
        constraints.push(Constraint::Length(1)); // error line
    }
    constraints.push(Constraint::Min(1)); // list
    if notice.is_some() {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(1)); // search

    let areas = Layout::vertical(constraints).split(inner);
    let mut area_idx = 0;

    if let Some(err) = error_text {
        let line = Line::from(Span::styled(format!("  {err}"), theme::current().error));
        frame.render_widget(Paragraph::new(vec![line]), areas[area_idx]);
        area_idx += 1;
    }

    let list_area = areas[area_idx];
    area_idx += 1;

    if let Some(notice) = notice {
        let line = Line::from(Span::styled(
            format!("  {notice}"),
            theme::current().tool_dim,
        ));
        frame.render_widget(Paragraph::new(vec![line]), areas[area_idx]);
        area_idx += 1;
    }

    let search_area = areas[area_idx];

    render_list(frame, list_area, s);
    let caret = match &s.asks {
        Some(Asks::Text(prompt)) => {
            let label = Span::styled(prompt.label.clone(), theme::current().tool_dim);
            render_search(frame, search_area, label, &prompt.text)
        }
        _ => render_search(frame, search_area, chevron_span(), &s.search),
    };

    let total_visual = visual_rows_in_range(&s.filtered, &s.items, 0, s.filtered.len());
    if total_visual as u16 > viewport_h {
        let visual_offset = visual_rows_in_range(&s.filtered, &s.items, 0, s.scroll_offset);
        render_vertical_scrollbar(
            frame,
            list_area,
            owner.clone(),
            total_visual as u32,
            visual_offset as u32,
        );
    }

    s.inner_area = inner;
    (popup, caret)
}

fn section_gap<T: PickerItem>(filtered: &[usize], items: &[T], idx: usize, start: usize) -> usize {
    let item = &items[filtered[idx]];
    let Some(sec) = item.section().filter(|_| !item.is_section_row()) else {
        return 0;
    };
    if idx == start {
        return 1;
    }
    let is_break = items[filtered[idx - 1]]
        .section()
        .is_none_or(|prev| prev != sec);
    if is_break { 2 } else { 0 }
}

fn visual_rows_in_range<T: PickerItem>(
    filtered: &[usize],
    items: &[T],
    start: usize,
    end: usize,
) -> usize {
    let item_count = end.saturating_sub(start);
    let section_rows: usize = (start..end)
        .map(|i| section_gap(filtered, items, i, start))
        .sum();
    item_count + section_rows
}

fn find_scroll_offset_for<T: PickerItem>(
    filtered: &[usize],
    items: &[T],
    target: usize,
    viewport_height: usize,
) -> usize {
    for start in (0..=target).rev() {
        let rows = visual_rows_in_range(filtered, items, start, target + 1);
        if rows > viewport_height {
            return (start + 1).min(target);
        }
    }
    0
}

fn find_scroll_offset_for_bottom<T: PickerItem>(
    filtered: &[usize],
    items: &[T],
    viewport_height: usize,
) -> usize {
    let len = filtered.len();
    if len == 0 {
        return 0;
    }
    find_scroll_offset_for(filtered, items, len - 1, viewport_height)
}

pub(crate) fn truncate_label(label: &str, max_width: usize) -> String {
    if label.width() <= max_width {
        return label.to_string();
    }
    let (end, _) = row::fitting(label, max_width.saturating_sub(1));
    format!("{}{}", &label[..end], row::ELLIPSIS)
}

fn render_list<T: PickerItem>(frame: &mut Frame, area: Rect, s: &mut State<T>) {
    if s.filtered.is_empty() {
        // The notice says why there is nothing.
        if s.items.is_empty() && s.notice.is_some() {
            return;
        }
        let line = Line::from(Span::styled(
            format!("  {NO_MATCHES}"),
            theme::current().item_desc,
        ));
        frame.render_widget(Paragraph::new(vec![line]), area);
        return;
    }

    let width = usize::from(area.width);
    let viewport_height = s.viewport_height;
    let question = match &s.asks {
        Some(Asks::Again(question)) => Some(question.text.as_str()),
        _ => None,
    };
    let key = |idx: usize| s.items[idx].row_id().map(|id| &id.key);
    let selected_key = s.selected_item_index().and_then(key).cloned();
    let mut lines: Vec<Line> = Vec::new();
    let mut last_section: Option<&str> = None;

    for (i, &item_idx) in s.filtered.iter().enumerate().skip(s.scroll_offset) {
        if lines.len() >= viewport_height {
            break;
        }
        let item = &s.items[item_idx];

        if let Some(sec) = item.section()
            && last_section.is_none_or(|prev| prev != sec)
        {
            if !item.is_section_row() {
                if !lines.is_empty() {
                    lines.push(Line::raw(""));
                }
                if lines.len() < viewport_height {
                    lines.push(row::header(sec, item.section_detail(), width));
                }
            }
            last_section = Some(sec);
        }

        if lines.len() >= viewport_height {
            break;
        }

        let is_selected = i == s.selected;
        let look = Look {
            is_selected,
            is_peer: !is_selected
                && selected_key.is_some()
                && item.row_id().map(|id| &id.key) == selected_key.as_ref(),
            enabled: s.enabled.as_ref().map(|enabled| enabled[item_idx]),
            question: question.filter(|_| is_selected),
            hits: s.query.hits(item.label()),
        };
        lines.push(row::line(item, look, width));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_search(
    frame: &mut Frame,
    area: Rect,
    prefix: Span<'static>,
    text: &TextBuffer,
) -> Option<Position> {
    render_field(
        frame,
        area,
        vec![prefix],
        text.value(),
        text.cursor_byte(),
        theme::current().cursor,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::key;
    use crate::components::keybindings::key as kb;
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use test_case::test_case;

    fn ready_state<T>(p: &ListPicker<T>) -> &State<T> {
        p.state.as_ref().expect("expected open state")
    }

    fn ready_state_mut<T>(p: &mut ListPicker<T>) -> &mut State<T> {
        p.state.as_mut().expect("expected open state")
    }

    struct Entry {
        label: String,
        detail: Option<String>,
        spinning: bool,
    }

    impl Entry {
        fn new(label: &str) -> Self {
            Self {
                label: label.into(),
                detail: None,
                spinning: false,
            }
        }
    }

    impl PickerItem for Entry {
        fn label(&self) -> &str {
            &self.label
        }
        fn detail(&self) -> Option<&str> {
            self.detail.as_deref()
        }
        fn is_spinning(&self) -> bool {
            self.spinning
        }
    }

    /// The running-task spinner is drawn here and nowhere else, so this is the
    /// only place that can tell the loop to keep painting it.
    #[test]
    fn a_spinning_item_animates_the_picker() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["idle task"]), " Test ");
        assert_eq!(p.cadence(), Cadence::IDLE);

        let mut running = Entry::new("running task");
        running.spinning = true;
        p.replace_items(vec![running]);
        assert_eq!(p.cadence(), Cadence::SPINNER);

        p.close();
        assert_eq!(p.cadence(), Cadence::IDLE, "a closed picker draws nothing");
    }

    fn entries(names: &[&str]) -> Vec<Entry> {
        names.iter().map(|n| Entry::new(n)).collect()
    }

    #[test]
    fn select_item_by_uses_visible_row_and_preserves_filter() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["Alpha", "Beta", "Alpine"]), " Test ");
        p.handle_key(key(KeyCode::Char('a')));
        p.handle_key(key(KeyCode::Char('l')));

        assert!(p.select_item_by(|entry| entry.label == "Alpine"));
        assert_eq!(p.selected_item().unwrap().label, "Alpine");
        assert_eq!(ready_state(&p).search.value(), "al");
        assert!(!p.select_item_by(|entry| entry.label == "Beta"));
        assert_eq!(p.selected_item().unwrap().label, "Alpine");
    }

    #[test]
    fn navigation_wraps_around() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["A", "B", "C"]), " Test ");

        p.handle_key(key(KeyCode::Up));
        assert_eq!(ready_state(&p).selected, 2);

        p.handle_key(key(KeyCode::Down));
        assert_eq!(ready_state(&p).selected, 0);
    }

    #[test]
    fn page_down_advances_and_clamps() {
        let items: Vec<Entry> = (0..50).map(|i| Entry::new(&format!("Item {i}"))).collect();
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(items, " Test ");
        ready_state_mut(&mut p).viewport_height = 10;

        p.handle_key(key(KeyCode::PageDown));
        assert_eq!(ready_state(&p).selected, 10);

        for _ in 0..10 {
            p.handle_key(key(KeyCode::PageDown));
        }
        assert_eq!(ready_state(&p).selected, 49);
    }

    #[test]
    fn page_up_retreats_and_clamps() {
        let items: Vec<Entry> = (0..50).map(|i| Entry::new(&format!("Item {i}"))).collect();
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(items, " Test ");
        let s = ready_state_mut(&mut p);
        s.viewport_height = 10;
        s.selected = 25;

        p.handle_key(key(KeyCode::PageUp));
        assert_eq!(ready_state(&p).selected, 15);

        for _ in 0..5 {
            p.handle_key(key(KeyCode::PageUp));
        }
        assert_eq!(ready_state(&p).selected, 0);
    }

    #[test]
    fn ctrl_d_and_ctrl_u_page_like_page_keys() {
        let items: Vec<Entry> = (0..50).map(|i| Entry::new(&format!("Item {i}"))).collect();
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(items, " Test ");
        ready_state_mut(&mut p).viewport_height = 10;

        p.handle_key(key::SCROLL_HALF_DOWN.to_key_event());
        assert_eq!(ready_state(&p).selected, 10);

        p.handle_key(key::SCROLL_HALF_UP.to_key_event());
        assert_eq!(ready_state(&p).selected, 0);
    }

    #[test]
    fn search_filters_progressively() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["Alpha", "Beta"]), " Test ");
        assert_eq!(ready_state(&p).filtered, vec![0, 1]);

        p.handle_key(key(KeyCode::Char('a')));
        assert_eq!(ready_state(&p).filtered, vec![0, 1]);

        p.handle_key(key(KeyCode::Char('l')));
        assert_eq!(ready_state(&p).filtered, vec![0]);
    }

    #[test]
    fn fuzzy_search_with_nucleo_matcher() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(
            entries(&["claude-sonnet", "claude-opus", "gemini-pro", "gpt-4"]),
            " Test ",
        );

        // Test fuzzy matching - should find "claude-sonnet" with "clu"
        p.handle_key(key(KeyCode::Char('c')));
        p.handle_key(key(KeyCode::Char('l')));
        p.handle_key(key(KeyCode::Char('u')));
        let filtered = ready_state(&p).filtered.clone();
        assert!(filtered.contains(&0)); // claude-sonnet should match
        assert!(filtered.contains(&1)); // claude-opus should match

        // Test that non-matching items are filtered out
        p.close();
        p.open(entries(&["claude-sonnet", "gemini-pro", "gpt-4"]), " Test ");
        p.handle_key(key(KeyCode::Char('c')));
        p.handle_key(key(KeyCode::Char('l')));
        p.handle_key(key(KeyCode::Char('u')));
        let filtered = ready_state(&p).filtered.clone();
        assert_eq!(filtered, vec![0]); // only claude-sonnet should match
    }

    #[test]
    fn enter_returns_selected_item() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["A", "B", "C"]), " Test ");
        p.handle_key(key(KeyCode::Down));

        let action = p.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, PickerAction::Select(ref e) if e.label == "B"));
        assert!(!p.is_open());
    }

    #[test_case(key(KeyCode::Esc) ; "esc_returns_close")]
    #[test_case(kb::QUIT.to_key_event() ; "ctrl_c_returns_close")]
    fn cancel_returns_close(cancel_key: KeyEvent) {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["A", "B"]), " Test ");

        let action = p.handle_key(cancel_key);
        assert!(matches!(action, PickerAction::Close));
        assert!(!p.is_open());
    }

    #[test]
    fn enter_on_empty_results_consumed() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["Alpha"]), " Test ");
        p.handle_key(key(KeyCode::Char('z')));

        let action = p.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, PickerAction::Consumed));
    }

    #[test_case(0, -3, 3  ; "scroll_down")]
    #[test_case(0, 100, 0  ; "clamp_at_top")]
    #[test_case(5, 3, 2    ; "scroll_up")]
    #[test_case(0, -100, 20 ; "clamp_at_bottom")]
    fn scroll_bounds(initial: usize, delta: i32, expected: usize) {
        let items: Vec<Entry> = (0..30).map(|i| Entry::new(&format!("Item {i}"))).collect();
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(items, " Test ");
        let s = ready_state_mut(&mut p);
        s.viewport_height = 10;
        s.scroll_offset = initial;

        p.scroll(delta);
        assert_eq!(ready_state(&p).scroll_offset, expected);
    }

    #[test]
    fn ctrl_w_deletes_word() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["A", "B"]), " Test ");
        p.handle_key(key(KeyCode::Char('h')));
        p.handle_key(key(KeyCode::Char('i')));
        assert_eq!(ready_state(&p).search.value(), "hi");

        p.handle_key(kb::DELETE_WORD.to_key_event());
        assert_eq!(ready_state(&p).search.value(), "");
    }

    /// They are for the lists of plugins, see `own_keys`.
    #[test]
    fn a_native_list_ignores_the_keys_of_a_text_line() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["A", "B"]), " Test ");
        p.handle_paste("one two");
        for bind in [kb::LINE_START, kb::KILL_LINE] {
            p.handle_key(bind.to_key_event());
        }
        p.handle_key(key(KeyCode::Char('!')));
        assert_eq!(ready_state(&p).search.value(), "one two!");
    }

    #[test]
    fn typed_letters_are_highlighted_where_they_match() {
        const AREA: Rect = Rect::new(0, 0, 80, 10);
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(entries(&["other", "x\u{4e16}yz"]), " Test ");
        p.handle_paste("y");

        let mut terminal = Terminal::new(TestBackend::new(AREA.width, AREA.height)).unwrap();
        terminal.draw(|f| _ = p.view(f, AREA)).unwrap();

        let buffer = terminal.backend().buffer();
        let row = ready_state(&p).inner_area;
        let t = theme::current();
        let symbols_in = |fg| -> String {
            (row.left()..row.right())
                .filter_map(|x| buffer.cell((x, row.y)))
                .filter(|cell| Some(cell.fg) == fg && !cell.symbol().trim().is_empty())
                .map(|cell| cell.symbol())
                .collect()
        };
        assert_eq!(symbols_in(t.item_match_selected.fg), "y");
    }

    struct SectionEntry {
        label: String,
        section: &'static str,
        is_section_row: bool,
    }

    impl PickerItem for SectionEntry {
        fn label(&self) -> &str {
            &self.label
        }
        fn section(&self) -> Option<&str> {
            Some(self.section)
        }
        fn is_section_row(&self) -> bool {
            self.is_section_row
        }
    }

    fn in_section(label: &str, section: &'static str) -> SectionEntry {
        SectionEntry {
            label: label.into(),
            section,
            is_section_row: false,
        }
    }

    fn heading(section: &'static str) -> SectionEntry {
        SectionEntry {
            label: section.into(),
            section,
            is_section_row: true,
        }
    }

    fn section_entries() -> Vec<SectionEntry> {
        vec![
            in_section("a1", "A"),
            in_section("a2", "A"),
            in_section("b1", "B"),
        ]
    }

    fn headed_entries() -> Vec<SectionEntry> {
        vec![
            heading("Anthropic"),
            in_section("a1", "Anthropic"),
            heading("Openrouter"),
            in_section("b1", "Openrouter"),
        ]
    }

    #[test]
    fn section_headers_counted_in_visual_rows() {
        let items = section_entries();
        let filtered: Vec<usize> = (0..items.len()).collect();
        let rows = visual_rows_in_range(&filtered, &items, 0, items.len());
        assert_eq!(rows, 6);
    }

    #[test]
    fn a_section_row_is_its_own_header() {
        let items = headed_entries();
        let filtered: Vec<usize> = (0..items.len()).collect();

        let rows = visual_rows_in_range(&filtered, &items, 0, items.len());
        assert_eq!(rows, 4, "no spacer or header text beside the section rows");
        assert_eq!(
            find_scroll_offset_for(&filtered, &items, 3, 3),
            2,
            "a view that opens under a section row still draws that header"
        );
    }

    #[test]
    fn section_navigation_accounts_for_headers() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(section_entries(), " Test ");
        let s = ready_state_mut(&mut p);
        s.viewport_height = 3;

        s.selected = 2;
        s.ensure_visible();
        assert_eq!(s.scroll_offset, 2);
    }

    #[test]
    fn scrolling_to_a_row_lands_on_the_item_under_it() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(section_entries(), " Test ");
        ready_state_mut(&mut p).viewport_height = 3;

        p.scroll_to(3);

        let s = ready_state(&p);
        let offset = visual_rows_in_range(&s.filtered, &s.items, 0, s.scroll_offset);
        assert!(offset <= 3, "the view must not scroll past the row");
        assert_eq!(s.selected, s.scroll_offset, "the selection stays in view");
    }

    #[test_case(&[("A", 30)]                       ; "one_section")]
    #[test_case(&[("A", 10), ("B", 10), ("C", 10)] ; "three_sections")]
    fn scroll_to_reaches_both_ends_past_section_headers(sections: &[(&'static str, usize)]) {
        const VIEWPORT: usize = 10;
        let items: Vec<SectionEntry> = sections
            .iter()
            .flat_map(|&(section, count)| {
                (0..count).map(move |i| in_section(&format!("{section}{i}"), section))
            })
            .collect();
        let len = items.len();
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open(items, " Test ");
        let s = ready_state_mut(&mut p);
        s.viewport_height = VIEWPORT;
        let max_scroll = visual_rows_in_range(&s.filtered, &s.items, 0, len) - VIEWPORT;

        p.scroll_to(max_scroll as u32);
        let s = ready_state_mut(&mut p);
        s.ensure_visible();
        assert!(
            visual_rows_in_range(&s.filtered, &s.items, s.scroll_offset, len) <= VIEWPORT,
            "the last item is on screen"
        );

        p.scroll_to(0);
        let s = ready_state_mut(&mut p);
        s.ensure_visible();
        assert_eq!(s.scroll_offset, 0, "the first item is on screen");
    }

    #[test]
    fn ensure_visible_clamps_scroll_offset_after_filter() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        let items: Vec<Entry> = (0..20).map(|i| Entry::new(&format!("Item {i}"))).collect();
        p.open(items, " Test ");
        let s = ready_state_mut(&mut p);
        s.viewport_height = 10;
        s.scroll_offset = 10;
        s.selected = 15;

        s.search.insert_text("0");
        s.update_search_and_clamp();
        s.ensure_visible();
        assert_eq!(s.scroll_offset, 0);
    }

    #[test]
    fn toggle_mode_enter_flips_enabled() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open_toggleable(entries(&["A", "B"]), vec![true, true], " Test ");
        let action = p.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, PickerAction::Toggle(0, false)));
        assert!(p.is_open());
    }

    #[test]
    fn toggle_mode_search_targets_correct_item() {
        let mut p = ListPicker::new(ScrollOwner::ModelPicker);
        p.open_toggleable(entries(&["Alpha", "Beta"]), vec![true, true], " Test ");
        p.handle_key(key(KeyCode::Char('b')));
        let action = p.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, PickerAction::Toggle(1, false)));
    }

    #[test_case("short", 10 => "short" ; "no_truncation_needed")]
    #[test_case("abcdefghijklmno", 10 => "abcdefghi\u{2026}" ; "long_ascii_truncated")]
    #[test_case("ab\u{4e16}\u{754c}cde", 6 => "ab\u{4e16}\u{2026}" ; "wide_chars_truncated")]
    fn truncate_label_cases(label: &str, max_width: usize) -> String {
        truncate_label(label, max_width)
    }

    #[test]
    fn detail_right_edge_consistent_for_long_and_short_labels() {
        let width: u16 = 40;
        let detail = "2h ago";
        let suffix_gap = 2usize;

        let end_col = |label: &str, suffix_w: usize| -> usize {
            let trailing = suffix_w + if suffix_w > 0 { suffix_gap } else { 0 };
            let max_label = width
                .saturating_sub(detail.width() as u16 + trailing as u16 + 1 + DETAIL_RIGHT_PAD)
                as usize;
            let t = truncate_label(label, max_label);
            let pad = (width as usize).saturating_sub(
                t.width() + trailing + detail.width() + DETAIL_RIGHT_PAD as usize + 1,
            );
            t.width() + trailing + pad + detail.width() + DETAIL_RIGHT_PAD as usize
        };

        let long = "  ".to_string() + &"x".repeat(60);
        assert_eq!(end_col(&long, 0), end_col("  hi", 0));
        assert!(end_col(&long, 0) <= width as usize);

        let sfx = "Anthropic".width();
        assert_eq!(end_col(&long, sfx), end_col("  hi", sfx));
        assert!(end_col(&long, sfx) <= width as usize);
    }

    /// Its first word is a count that changes, and nothing of it may be cut off.
    #[test]
    fn a_list_is_as_wide_as_its_bottom_line() {
        const COUNT: &str = "12 finished";
        let long = "k".repeat(usize::from(MIN_WIDTH_COLS));
        let mut picker = ListPicker::new(ScrollOwner::ModelPicker);
        picker.open(entries(&["one"]), "");
        picker.set_footer(vec![(COUNT.into(), long)]);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();

        terminal.draw(|f| _ = picker.view(f, f.area())).unwrap();

        let screen = terminal.backend().to_string();
        assert!(screen.contains(COUNT), "{screen}");
    }

    impl<T: PickerItem> ListPicker<T> {
        pub(crate) fn alert_text(&self) -> Option<&str> {
            self.error_text.as_deref()
        }
    }
}
