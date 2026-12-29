//! The sessions of a folder on another host. On this machine the `sessions` plugin draws
//! them.

use std::cmp::Reverse;
use std::time::{SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_protocol::{LiveState, SessionId, SessionSummary};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use crate::components::Overlay;
use crate::components::keybindings::Bind;
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Cadence;

const TITLE: &str = " Sessions ";
const NEW: Bind = Bind {
    code: KeyCode::Char('n'),
    modifiers: KeyModifiers::CONTROL,
    label: "Ctrl+N",
};
const FOOTER: &[(&str, &str)] = &[("Enter", "open"), (NEW.label, "new")];
const LOADING: &str = "Loading sessions…";
const UNTITLED: &str = "New session";
const NEEDS_INPUT: &str = "needs input";
const CURRENT: &str = "current";
const JUST_NOW: &str = "just now";
/// In seconds, the longest first.
const AGE_UNITS: [(u64, &str); 6] = [
    (31_536_000, "y"),
    (2_592_000, "mo"),
    (604_800, "w"),
    (86_400, "d"),
    (3_600, "h"),
    (60, "m"),
];
const MS_PER_SECOND: u64 = 1000;

pub(crate) enum SessionPickerAction {
    Consumed,
    Open(SessionId),
    New,
}

struct Row {
    /// `None` until the host answered.
    id: Option<SessionId>,
    title: String,
    detail: String,
    state: Option<LiveState>,
    needs_input: bool,
}

impl PickerItem for Row {
    fn label(&self) -> &str {
        &self.title
    }

    fn suffix(&self) -> Option<&str> {
        self.needs_input.then_some(NEEDS_INPUT)
    }

    fn detail(&self) -> Option<&str> {
        Some(&self.detail)
    }

    fn is_spinning(&self) -> bool {
        self.id.is_none() || self.state == Some(LiveState::Running)
    }

    fn is_highlighted(&self) -> bool {
        self.state.is_some()
    }

    fn is_placeholder(&self) -> bool {
        self.id.is_none()
    }
}

impl Row {
    fn loading() -> Self {
        Self {
            id: None,
            title: LOADING.into(),
            detail: String::new(),
            state: None,
            needs_input: false,
        }
    }

    fn of(told: SessionSummary, current: &SessionId, now: u64) -> Self {
        let waits = told.state == Some(LiveState::RequiresAction);
        Self {
            detail: match told.id == *current {
                true => CURRENT.into(),
                false => age(told.updated_at, now),
            },
            id: Some(told.id),
            title: told.title.unwrap_or_else(|| UNTITLED.into()),
            state: told.state,
            needs_input: told.needs_input || waits,
        }
    }
}

/// Both in epoch milliseconds, of two clocks that may differ.
fn age(updated_at: Option<u64>, now: u64) -> String {
    let Some(updated_at) = updated_at else {
        return String::new();
    };
    let secs = now.saturating_sub(updated_at) / MS_PER_SECOND;
    let unit = AGE_UNITS.iter().find(|(length, _)| secs >= *length);
    unit.map_or_else(
        || JUST_NOW.into(),
        |(length, unit)| format!("{}{unit} ago", secs / length),
    )
}

pub(crate) struct SessionPicker(ListPicker<Row>);

impl SessionPicker {
    pub(crate) fn new() -> Self {
        let picker = ListPicker::new(ScrollOwner::SessionPicker);
        Self(picker.with_footer(FOOTER))
    }

    /// Up at once, and [`Self::show`] fills it.
    pub(crate) fn open(&mut self) {
        self.0.open(vec![Row::loading()], TITLE);
    }

    /// The current one comes first, then the one used last.
    pub(crate) fn show(&mut self, mut told: Vec<SessionSummary>, current: &SessionId) {
        told.sort_by_key(|told| (told.id != *current, Reverse(told.updated_at)));
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_or(0, |now| now.as_secs() * MS_PER_SECOND);
        let rows = told.into_iter().map(|told| Row::of(told, current, now));
        self.0.replace_items(rows.collect());
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> SessionPickerAction {
        if NEW.matches(key) {
            self.0.close();
            return SessionPickerAction::New;
        }
        let selected = self.0.selected_item();
        let is_loading = selected.is_some_and(PickerItem::is_placeholder);
        if key.code == KeyCode::Enter && is_loading {
            return SessionPickerAction::Consumed;
        }
        match self.0.handle_key(key) {
            PickerAction::Select(Row { id: Some(id), .. }) => SessionPickerAction::Open(id),
            _ => SessionPickerAction::Consumed,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.0.is_open()
    }

    pub(crate) fn close(&mut self) {
        self.0.close();
    }

    pub(crate) fn contains(&self, pos: Position) -> bool {
        self.0.contains(pos)
    }

    pub(crate) fn scroll(&mut self, delta: i32) {
        self.0.scroll(delta);
    }

    pub(crate) fn scroll_to(&mut self, offset: u32) {
        self.0.scroll_to(offset);
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        self.0.handle_paste(text);
    }

    pub(crate) fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        self.0.view(frame, area)
    }
}

impl Overlay for SessionPicker {
    fn is_prompting(&self) -> bool {
        false
    }

    fn is_open(&self) -> bool {
        self.is_open()
    }

    fn close(&mut self) {
        self.close();
    }

    fn cadence(&self) -> Cadence {
        self.0.cadence()
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const NOW: u64 = 1_700_000_000_000;

    #[test_case(Some(NOW), "just now" ; "now")]
    #[test_case(Some(NOW + 5_000), "just now" ; "by_a_clock_ahead")]
    #[test_case(Some(NOW - 90_000), "1m ago" ; "minutes")]
    #[test_case(Some(NOW - 3 * 86_400_000), "3d ago" ; "days")]
    #[test_case(None, "" ; "never_said")]
    fn a_session_says_how_old_it_is(updated_at: Option<u64>, said: &str) {
        assert_eq!(age(updated_at, NOW), said);
    }
}
