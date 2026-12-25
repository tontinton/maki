use crate::app::tasks::count_phrase;
use crate::components::Overlay;
use crate::components::keybindings::key;
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Cadence;

use crossterm::event::{KeyCode, KeyEvent};
use maki_config::{Effect, PermissionRule};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

const TITLE: &str = " Permissions ";
const FOOTER: &[(&str, &str)] = &[("↑↓", "select"), (key::DELETE.label, "remove")];
const SESSION_CONFIRM: &str = "Press Ctrl+D again to remove this rule";
const SAVED_CONFIRM_PREFIX: &str = "Press Ctrl+D again to remove this rule and reload";
const STOPS_PREFIX: &str = ", stopping ";
const STOPS_JOIN: &str = " and ";
const ONE_TASK: &str = "1 background task";
const MANY_TASKS_SUFFIX: &str = " background tasks";
const RUN_STOP: &str = "the current run";
const EMPTY_ROW_LABEL: &str = "[no permission rules]";
const UNTRUSTED_PROJECT_NOTICE: &str = "project rules are read-only until you trust this folder";
const UNTRUSTED_PROJECT_ALERT: &str =
    "maki does not write to an untrusted folder, run /trust or edit .maki/permissions.toml";

/// The layer a rule came from. The order is the list order, session first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuleLayer {
    Session,
    Project,
    Global,
}

impl RuleLayer {
    fn title(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Project => "Project",
            Self::Global => "Global",
        }
    }
}

#[derive(Clone)]
pub struct PermissionEntry {
    pub rule: PermissionRule,
    pub layer: RuleLayer,
    label: String,
    detail: String,
}

impl PermissionEntry {
    pub fn new(rule: PermissionRule, layer: RuleLayer) -> Self {
        let label = match &rule.scope {
            Some(scope) => format!("{} {scope}", rule.tool),
            None => rule.tool.to_string(),
        };
        let detail = match rule.effect {
            Effect::Allow => "allow",
            Effect::Deny => "deny",
        };
        Self {
            rule,
            layer,
            label,
            detail: detail.to_string(),
        }
    }
}

impl PickerItem for PermissionEntry {
    fn label(&self) -> &str {
        &self.label
    }

    fn detail(&self) -> Option<&str> {
        Some(&self.detail)
    }

    fn section(&self) -> Option<&str> {
        Some(self.layer.title())
    }
}

/// A rule, or the placeholder that keeps an empty layer visible.
#[derive(Clone)]
enum PickerRow {
    Rule(PermissionEntry),
    Empty(RuleLayer),
}

impl PickerRow {
    fn layer(&self) -> RuleLayer {
        match self {
            Self::Rule(entry) => entry.layer,
            Self::Empty(layer) => *layer,
        }
    }
}

impl PickerItem for PickerRow {
    fn label(&self) -> &str {
        match self {
            Self::Rule(entry) => &entry.label,
            Self::Empty(_) => EMPTY_ROW_LABEL,
        }
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Self::Rule(entry) => Some(&entry.detail),
            Self::Empty(_) => None,
        }
    }

    fn section(&self) -> Option<&str> {
        Some(self.layer().title())
    }

    fn is_placeholder(&self) -> bool {
        matches!(self, Self::Empty(_))
    }
}

pub enum PermissionsPickerAction {
    Consumed,
    Delete(PermissionEntry),
    Close,
}

/// Removing a rule takes two presses, the way the sessions and rewind pickers
/// delete. Enter stays free for editing a rule.
pub struct PermissionsPicker {
    picker: ListPicker<PickerRow>,
    /// The rule the confirm line was shown for, so a second press on the same
    /// rule removes it while any move asks again.
    armed: Option<(RuleLayer, PermissionRule)>,
    /// A permissions file that could not be read, restored once a confirm
    /// line is gone.
    load_error: Option<String>,
    /// Background tasks a reload for a saved rule would stop.
    running_tasks: usize,
    /// Whether the focused session has a turn running or queued, which a
    /// reload interrupts too. Background tasks are named separately.
    run_working: bool,
    project_read_only: bool,
}

impl PermissionsPicker {
    pub fn new() -> Self {
        Self {
            picker: ListPicker::new(ScrollOwner::Permissions).with_footer(FOOTER),
            armed: None,
            load_error: None,
            running_tasks: 0,
            run_working: false,
            project_read_only: false,
        }
    }

    pub fn open(
        &mut self,
        entries: Vec<PermissionEntry>,
        error: Option<String>,
        running_tasks: usize,
        run_working: bool,
        project_read_only: bool,
    ) {
        self.load_error = error;
        self.running_tasks = running_tasks;
        self.run_working = run_working;
        self.project_read_only = project_read_only;
        self.armed = None;
        self.picker.open(layout(entries), TITLE);
        self.show_line();
        self.picker
            .set_notice(project_read_only.then_some(UNTRUSTED_PROJECT_NOTICE));
    }

    pub fn replace(&mut self, entries: Vec<PermissionEntry>) {
        self.armed = None;
        self.picker.replace_items(layout(entries));
        self.show_line();
    }

    pub fn is_open(&self) -> bool {
        self.picker.is_open()
    }

    #[cfg(test)]
    pub(crate) fn alert_text(&self) -> Option<&str> {
        self.picker.alert_text()
    }

    pub fn close(&mut self) {
        self.picker.close();
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.picker.contains(pos)
    }

    pub fn scroll(&mut self, delta: i32) {
        self.picker.scroll(delta);
        self.disarm_if_moved();
    }

    pub fn scroll_to(&mut self, offset: u32) {
        self.picker.scroll_to(offset);
        self.disarm_if_moved();
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PermissionsPickerAction {
        if key::DELETE.matches(key) {
            return self.handle_remove_key();
        }
        if key.code == KeyCode::Enter {
            return PermissionsPickerAction::Consumed;
        }
        let action = match self.picker.handle_key(key) {
            PickerAction::Close => PermissionsPickerAction::Close,
            PickerAction::Consumed | PickerAction::Select(_) | PickerAction::Toggle(..) => {
                PermissionsPickerAction::Consumed
            }
        };
        self.disarm_if_moved();
        action
    }

    fn handle_remove_key(&mut self) -> PermissionsPickerAction {
        let Some(PickerRow::Rule(entry)) = self.picker.selected_item().cloned() else {
            return PermissionsPickerAction::Consumed;
        };
        if self.is_read_only(&entry) {
            self.picker
                .set_alert_text(Some(UNTRUSTED_PROJECT_ALERT.into()));
            return PermissionsPickerAction::Consumed;
        }
        if !self.armed_for(&entry) {
            self.armed = Some((entry.layer, entry.rule.clone()));
            self.picker
                .set_alert_text(Some(self.confirm_text(entry.layer)));
            return PermissionsPickerAction::Consumed;
        }
        self.armed = None;
        self.show_line();
        PermissionsPickerAction::Delete(entry)
    }

    fn armed_for(&self, entry: &PermissionEntry) -> bool {
        self.armed
            .as_ref()
            .is_some_and(|(layer, rule)| *layer == entry.layer && *rule == entry.rule)
    }

    fn is_read_only(&self, entry: &PermissionEntry) -> bool {
        self.project_read_only && entry.layer == RuleLayer::Project
    }

    /// What the reload that saves this removal stops, named in full.
    fn confirm_text(&self, layer: RuleLayer) -> String {
        if layer == RuleLayer::Session {
            return SESSION_CONFIRM.into();
        }
        let mut text = SAVED_CONFIRM_PREFIX.to_string();
        let mut stops = Vec::new();
        if self.running_tasks > 0 {
            stops.push(count_phrase(
                self.running_tasks,
                ONE_TASK,
                MANY_TASKS_SUFFIX,
            ));
        }
        if self.run_working {
            stops.push(RUN_STOP.into());
        }
        if !stops.is_empty() {
            text.push_str(STOPS_PREFIX);
            text.push_str(&stops.join(STOPS_JOIN));
        }
        text
    }

    /// The confirm line belongs to one rule, so moving off it asks again.
    fn disarm_if_moved(&mut self) {
        let moved = match (self.armed.as_ref(), self.picker.selected_item()) {
            (Some((layer, rule)), Some(PickerRow::Rule(entry))) => {
                *layer != entry.layer || *rule != entry.rule
            }
            (Some(_), _) => true,
            (None, _) => false,
        };
        if moved {
            self.armed = None;
            self.show_line();
        }
    }

    fn show_line(&mut self) {
        match &self.load_error {
            Some(error) => self.picker.set_error_text(Some(error.clone())),
            None => self.picker.set_alert_text(None),
        }
    }

    pub fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        self.picker.view(frame, area)
    }

    pub fn handle_paste(&mut self, text: &str) {
        self.picker.handle_paste(text);
        self.disarm_if_moved();
    }
}

fn sorted(mut entries: Vec<PermissionEntry>) -> Vec<PermissionEntry> {
    entries.sort_by(|a, b| {
        a.layer
            .cmp(&b.layer)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.detail.cmp(&b.detail))
    });
    entries
}

/// Sorted rows with a placeholder in every layer that has no rules, so an
/// empty scope reads as empty rather than as a missing layer.
fn layout(entries: Vec<PermissionEntry>) -> Vec<PickerRow> {
    let mut rows: Vec<PickerRow> = sorted(entries).into_iter().map(PickerRow::Rule).collect();
    for layer in [RuleLayer::Session, RuleLayer::Project, RuleLayer::Global] {
        if rows.iter().any(|row| row.layer() == layer) {
            continue;
        }
        let at = rows
            .iter()
            .position(|row| row.layer() > layer)
            .unwrap_or(rows.len());
        rows.insert(at, PickerRow::Empty(layer));
    }
    rows
}

impl Overlay for PermissionsPicker {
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
        self.picker.cadence()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::keybindings::key as kb;
    use maki_config::ToolKey;

    fn entry(tool: &str, scope: &str, effect: Effect, layer: RuleLayer) -> PermissionEntry {
        PermissionEntry::new(
            PermissionRule {
                tool: ToolKey::native(tool),
                scope: Some(scope.into()),
                effect,
            },
            layer,
        )
    }

    fn picker_with(entries: Vec<PermissionEntry>) -> PermissionsPicker {
        let mut picker = PermissionsPicker::new();
        picker.open(entries, None, 0, false, false);
        picker
    }

    fn selected_label(picker: &PermissionsPicker) -> String {
        picker
            .picker
            .selected_item()
            .map(PickerItem::label)
            .unwrap_or_default()
            .to_string()
    }

    /// The empty Session and Project layers sit above the only global rule.
    fn move_to_global(picker: &mut PermissionsPicker) {
        picker.handle_key(KeyEvent::from(KeyCode::Down));
        picker.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(selected_label(picker), "bash git *");
    }

    fn delete_key() -> KeyEvent {
        kb::DELETE.to_key_event()
    }

    fn press(picker: &mut PermissionsPicker, code: KeyCode) -> PermissionsPickerAction {
        picker.handle_key(KeyEvent::from(code))
    }

    #[test]
    fn ctrl_d_removes_the_rule_on_the_second_press() {
        let entry = entry("bash", "cargo *", Effect::Deny, RuleLayer::Session);
        let mut picker = picker_with(vec![entry.clone()]);

        assert!(matches!(
            picker.handle_key(delete_key()),
            PermissionsPickerAction::Consumed
        ));
        let action = picker.handle_key(delete_key());

        assert!(matches!(
            action,
            PermissionsPickerAction::Delete(deleted)
                if deleted.rule == entry.rule && deleted.layer == RuleLayer::Session
        ));
    }

    #[test]
    fn the_first_press_says_what_the_second_would_do() {
        let mut picker = PermissionsPicker::new();
        picker.open(
            vec![
                entry("bash", "cargo *", Effect::Allow, RuleLayer::Session),
                entry("bash", "git *", Effect::Allow, RuleLayer::Global),
            ],
            None,
            1,
            false,
            false,
        );
        picker.handle_key(KeyEvent::from(KeyCode::Down));
        picker.handle_key(KeyEvent::from(KeyCode::Down));

        picker.handle_key(delete_key());

        let alert = picker.picker.alert_text().unwrap();
        assert!(alert.contains("Ctrl+D again"), "{alert}");
        assert!(alert.contains("reload"), "a saved rule reloads: {alert}");
        assert!(alert.contains("1 background task"), "{alert}");
    }

    #[test]
    fn a_session_rule_costs_nothing_but_the_answer() {
        let mut picker = PermissionsPicker::new();
        picker.open(
            vec![entry("bash", "cargo *", Effect::Allow, RuleLayer::Session)],
            None,
            3,
            false,
            false,
        );

        picker.handle_key(delete_key());

        let alert = picker.picker.alert_text().unwrap();
        assert!(!alert.contains("reload"), "no reload for a session rule");
        assert!(!alert.contains("task"), "no tasks stop: {alert}");
    }

    #[test]
    fn moving_off_a_rule_asks_again() {
        let mut picker = picker_with(vec![
            entry("bash", "cargo *", Effect::Allow, RuleLayer::Session),
            entry("bash", "git *", Effect::Allow, RuleLayer::Session),
        ]);
        picker.handle_key(delete_key());

        picker.handle_key(KeyEvent::from(KeyCode::Down));
        picker.handle_key(KeyEvent::from(KeyCode::Up));

        assert!(
            picker.picker.alert_text().is_none(),
            "the confirm line followed the old rule"
        );
        assert!(matches!(
            picker.handle_key(delete_key()),
            PermissionsPickerAction::Consumed
        ));
    }

    #[test]
    fn enter_never_removes() {
        let mut picker = picker_with(vec![entry(
            "bash",
            "cargo *",
            Effect::Allow,
            RuleLayer::Session,
        )]);

        let action = press(&mut picker, KeyCode::Enter);

        assert!(matches!(action, PermissionsPickerAction::Consumed));
        assert!(picker.is_open());
        assert_eq!(selected_label(&picker), "bash cargo *");
    }

    #[test]
    fn a_read_only_rule_says_why_it_stays() {
        let mut picker = PermissionsPicker::new();
        picker.open(
            vec![entry("bash", "rm -rf *", Effect::Deny, RuleLayer::Project)],
            None,
            0,
            false,
            true,
        );
        picker.handle_key(KeyEvent::from(KeyCode::Down));

        let action = picker.handle_key(delete_key());

        assert!(matches!(action, PermissionsPickerAction::Consumed));
        assert!(
            picker
                .picker
                .alert_text()
                .is_some_and(|text| text.contains("untrusted")),
            "{:?}",
            picker.picker.alert_text()
        );
    }

    #[test]
    fn esc_closes_without_deleting() {
        let mut picker = picker_with(vec![entry(
            "bash",
            "cargo *",
            Effect::Allow,
            RuleLayer::Global,
        )]);

        let action = press(&mut picker, KeyCode::Esc);

        assert!(matches!(action, PermissionsPickerAction::Close));
    }

    #[test]
    fn entries_sort_by_layer_then_label() {
        let mut picker = picker_with(vec![
            entry("bash", "z *", Effect::Deny, RuleLayer::Global),
            entry("bash", "a *", Effect::Allow, RuleLayer::Project),
            entry("bash", "b *", Effect::Allow, RuleLayer::Session),
        ]);

        assert_eq!(selected_label(&picker), "bash b *");
        picker.replace(vec![entry("bash", "z *", Effect::Deny, RuleLayer::Global)]);
        assert_eq!(
            selected_label(&picker),
            EMPTY_ROW_LABEL,
            "the freed Session layer shows its placeholder again"
        );
    }

    #[test]
    fn layers_run_session_then_project_then_global() {
        let rows = layout(vec![
            entry("bash", "g *", Effect::Allow, RuleLayer::Global),
            entry("bash", "p *", Effect::Allow, RuleLayer::Project),
            entry("bash", "s *", Effect::Allow, RuleLayer::Session),
        ]);

        assert_eq!(
            rows.iter().map(PickerItem::label).collect::<Vec<_>>(),
            ["bash s *", "bash p *", "bash g *"]
        );
    }

    #[test]
    fn an_empty_layer_shows_a_placeholder_under_its_header() {
        let rows = layout(vec![entry("bash", "g *", Effect::Allow, RuleLayer::Global)]);

        let shape: Vec<(&str, RuleLayer, bool)> = rows
            .iter()
            .map(|row| (row.label(), row.layer(), row.is_placeholder()))
            .collect();
        assert_eq!(
            shape,
            [
                (EMPTY_ROW_LABEL, RuleLayer::Session, true),
                (EMPTY_ROW_LABEL, RuleLayer::Project, true),
                ("bash g *", RuleLayer::Global, false),
            ]
        );
    }

    #[test]
    fn ctrl_d_on_a_placeholder_does_nothing() {
        let mut picker = picker_with(Vec::new());

        let action = picker.handle_key(delete_key());

        assert!(matches!(action, PermissionsPickerAction::Consumed));
        assert!(picker.is_open());
        assert!(picker.picker.alert_text().is_none());
    }

    #[test]
    fn a_reload_names_the_running_turn_it_interrupts() {
        let mut picker = PermissionsPicker::new();
        picker.open(
            vec![entry("bash", "git *", Effect::Allow, RuleLayer::Global)],
            None,
            0,
            true,
            false,
        );
        move_to_global(&mut picker);

        picker.handle_key(delete_key());

        let alert = picker.picker.alert_text().unwrap();
        assert!(alert.contains("the current run"), "{alert}");
        assert!(!alert.contains("task"), "no tasks run: {alert}");
    }

    #[test]
    fn tasks_and_a_running_turn_are_named_together() {
        let mut picker = PermissionsPicker::new();
        picker.open(
            vec![entry("bash", "git *", Effect::Allow, RuleLayer::Global)],
            None,
            2,
            true,
            false,
        );
        move_to_global(&mut picker);

        picker.handle_key(delete_key());

        let alert = picker.picker.alert_text().unwrap();
        assert!(
            alert.contains("2 background tasks and the current run"),
            "{alert}"
        );
    }
}
