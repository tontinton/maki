use crate::components::Overlay;
use crate::components::keybindings::key;
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Cadence;

use crossterm::event::{KeyCode, KeyEvent};
use maki_protocol::{PermissionRule, PermissionRules, RuleEffect, RuleLayer};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

const TITLE: &str = " Permissions ";
const FOOTER: &[(&str, &str)] = &[("↑↓", "select"), (key::DELETE.label, "remove")];
const CONFIRM: &str = "Press Ctrl+D again to remove this rule";
const WAITING_NOTICE: &str = "waiting for the host to list the rules";
const EMPTY_ROW_LABEL: &str = "[no permission rules]";
const UNTRUSTED_PROJECT_NOTICE: &str = "project rules are read-only until you trust this folder";
const UNTRUSTED_PROJECT_ALERT: &str =
    "maki does not write to an untrusted folder, run /trust or edit .maki/permissions.toml";

/// In the order of the list. One this build does not know comes last.
const LAYERS: [RuleLayer; 3] = [RuleLayer::Session, RuleLayer::Project, RuleLayer::Global];
const UNKNOWN: &str = "unknown";

fn rank(layer: &RuleLayer) -> usize {
    LAYERS
        .iter()
        .position(|it| it == layer)
        .unwrap_or(LAYERS.len())
}

fn title(layer: &RuleLayer) -> &'static str {
    match layer {
        RuleLayer::Session => "Session",
        RuleLayer::Project => "Project",
        RuleLayer::Global => "Global",
        RuleLayer::Unknown(_) => "Other",
    }
}

#[derive(Clone)]
struct PermissionEntry {
    rule: PermissionRule,
    label: String,
}

impl PermissionEntry {
    fn new(rule: PermissionRule) -> Self {
        let label = match &rule.scope {
            Some(scope) => format!("{} {scope}", rule.tool),
            None => rule.tool.clone(),
        };
        Self { rule, label }
    }

    fn effect(&self) -> &'static str {
        match self.rule.effect {
            RuleEffect::Allow => "allow",
            RuleEffect::Deny => "deny",
            RuleEffect::Unknown(_) => UNKNOWN,
        }
    }
}

/// A rule, or the placeholder that keeps an empty layer visible.
#[derive(Clone)]
enum PickerRow {
    Rule(PermissionEntry),
    Empty(RuleLayer),
}

impl PickerRow {
    fn layer(&self) -> &RuleLayer {
        match self {
            Self::Rule(entry) => &entry.rule.layer,
            Self::Empty(layer) => layer,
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
            Self::Rule(entry) => Some(entry.effect()),
            Self::Empty(_) => None,
        }
    }

    fn section(&self) -> Option<&str> {
        Some(title(self.layer()))
    }

    fn is_placeholder(&self) -> bool {
        matches!(self, Self::Empty(_))
    }
}

pub enum PermissionsPickerAction {
    Consumed,
    Delete(PermissionRule),
    Close,
}

/// Removing a rule takes two presses, the way the sessions and rewind pickers
/// delete. Enter stays free for editing a rule.
pub struct PermissionsPicker {
    picker: ListPicker<PickerRow>,
    /// The rule the confirm line was shown for, so a second press on the same
    /// rule removes it while any move asks again.
    armed: Option<PermissionRule>,
    /// A permissions file that could not be read, restored once a confirm
    /// line is gone.
    load_error: Option<String>,
    project_read_only: bool,
}

impl PermissionsPicker {
    pub fn new() -> Self {
        Self {
            picker: ListPicker::new(ScrollOwner::Permissions).with_footer(FOOTER),
            armed: None,
            load_error: None,
            project_read_only: false,
        }
    }

    /// `None` before the host told its rules, which reads as such and not as none.
    pub fn open(&mut self, rules: Option<&PermissionRules>) {
        self.armed = None;
        self.load_error = None;
        self.picker.open(Vec::new(), TITLE);
        self.show_line();
        match rules {
            Some(rules) => self.show(rules),
            None => self.picker.set_notice(Some(WAITING_NOTICE)),
        }
    }

    /// The rules changed, or came. So the next press asks again, as another one may be
    /// selected by now.
    pub fn show(&mut self, rules: &PermissionRules) {
        if !self.is_open() {
            return;
        }
        self.armed = None;
        self.load_error.clone_from(&rules.error);
        self.project_read_only = rules.project_read_only;
        self.picker.replace_items(layout(&rules.rules));
        self.show_line();
        let notice = rules.project_read_only.then_some(UNTRUSTED_PROJECT_NOTICE);
        self.picker.set_notice(notice);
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
        let Some(PickerRow::Rule(entry)) = self.picker.selected_item() else {
            return PermissionsPickerAction::Consumed;
        };
        let rule = entry.rule.clone();
        if self.project_read_only && rule.layer == RuleLayer::Project {
            self.picker
                .set_alert_text(Some(UNTRUSTED_PROJECT_ALERT.into()));
            return PermissionsPickerAction::Consumed;
        }
        if self.armed.as_ref() != Some(&rule) {
            self.armed = Some(rule);
            self.picker.set_alert_text(Some(CONFIRM.into()));
            return PermissionsPickerAction::Consumed;
        }
        self.armed = None;
        self.show_line();
        PermissionsPickerAction::Delete(rule)
    }

    /// The confirm line belongs to one rule, so moving off it asks again.
    fn disarm_if_moved(&mut self) {
        let selected = match self.picker.selected_item() {
            Some(PickerRow::Rule(entry)) => Some(&entry.rule),
            _ => None,
        };
        if self.armed.is_some() && self.armed.as_ref() != selected {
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

/// Sorted rows with a placeholder in every layer that has no rules, so an
/// empty scope reads as empty rather than as a missing layer.
fn layout(rules: &[PermissionRule]) -> Vec<PickerRow> {
    let entries = rules.iter().cloned().map(PermissionEntry::new);
    let mut rows: Vec<PickerRow> = entries.map(PickerRow::Rule).collect();
    for layer in LAYERS {
        if !rows.iter().any(|row| *row.layer() == layer) {
            rows.push(PickerRow::Empty(layer));
        }
    }
    rows.sort_by(|a, b| {
        rank(a.layer())
            .cmp(&rank(b.layer()))
            .then_with(|| a.label().cmp(b.label()))
            .then_with(|| a.detail().cmp(&b.detail()))
    });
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
    use test_case::test_case;

    const BROKEN: &str = "failed to parse permissions.toml";

    fn rule(scope: &str, effect: RuleEffect, layer: RuleLayer) -> PermissionRule {
        PermissionRule {
            layer,
            tool: "bash".into(),
            scope: Some(scope.into()),
            effect,
        }
    }

    fn told(rules: Vec<PermissionRule>) -> PermissionRules {
        PermissionRules {
            rules,
            project_read_only: false,
            error: None,
        }
    }

    fn picker_with(rules: Vec<PermissionRule>) -> PermissionsPicker {
        let mut picker = PermissionsPicker::new();
        picker.open(Some(&told(rules)));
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

    fn delete_key() -> KeyEvent {
        kb::DELETE.to_key_event()
    }

    fn press(picker: &mut PermissionsPicker, code: KeyCode) -> PermissionsPickerAction {
        picker.handle_key(KeyEvent::from(code))
    }

    #[test_case(RuleLayer::Session, 0 ; "of_the_session")]
    #[test_case(RuleLayer::Global, 2 ; "saved")]
    fn ctrl_d_removes_the_rule_on_the_second_press(layer: RuleLayer, below: usize) {
        let rule = rule("cargo *", RuleEffect::Deny, layer);
        let mut picker = picker_with(vec![rule.clone()]);
        for _ in 0..below {
            press(&mut picker, KeyCode::Down);
        }

        assert!(matches!(
            picker.handle_key(delete_key()),
            PermissionsPickerAction::Consumed
        ));
        assert_eq!(picker.alert_text(), Some(CONFIRM));
        let action = picker.handle_key(delete_key());

        assert!(matches!(action, PermissionsPickerAction::Delete(gone) if gone == rule));
        assert_eq!(picker.alert_text(), None);
    }

    #[test]
    fn moving_off_a_rule_asks_again() {
        let mut picker = picker_with(vec![
            rule("cargo *", RuleEffect::Allow, RuleLayer::Session),
            rule("git *", RuleEffect::Allow, RuleLayer::Session),
        ]);
        picker.handle_key(delete_key());

        picker.handle_key(KeyEvent::from(KeyCode::Down));
        picker.handle_key(KeyEvent::from(KeyCode::Up));

        assert!(
            picker.alert_text().is_none(),
            "the confirm line followed the old rule"
        );
        assert!(matches!(
            picker.handle_key(delete_key()),
            PermissionsPickerAction::Consumed
        ));
    }

    /// Another client took the rule away right before the second press.
    #[test]
    fn a_list_that_changed_asks_again() {
        let [first, second] =
            ["cargo *", "git *"].map(|scope| rule(scope, RuleEffect::Deny, RuleLayer::Session));
        let mut picker = picker_with(vec![first, second.clone()]);
        picker.handle_key(delete_key());

        picker.show(&told(vec![second]));

        assert_eq!(selected_label(&picker), "bash git *");
        assert!(matches!(
            picker.handle_key(delete_key()),
            PermissionsPickerAction::Consumed
        ));
    }

    /// The host is away, or has yet to answer.
    #[test]
    fn rules_nobody_told_yet_do_not_read_as_none() {
        let mut picker = PermissionsPicker::new();
        picker.open(None);

        assert_eq!(selected_label(&picker), "");
        assert!(matches!(
            picker.handle_key(delete_key()),
            PermissionsPickerAction::Consumed
        ));

        picker.show(&told(Vec::new()));
        assert_eq!(selected_label(&picker), EMPTY_ROW_LABEL);
    }

    /// The rules that count stay in sight, with why a file cannot be read.
    #[test]
    fn a_broken_file_is_named_above_the_rules() {
        let mut picker = PermissionsPicker::new();
        picker.open(Some(&PermissionRules {
            error: Some(BROKEN.into()),
            ..told(vec![rule("git *", RuleEffect::Deny, RuleLayer::Session)])
        }));

        assert!(picker.alert_text().is_some_and(|it| it.contains(BROKEN)));
        assert_eq!(selected_label(&picker), "bash git *");
        picker.handle_key(delete_key());
        press(&mut picker, KeyCode::Down);
        assert!(picker.alert_text().is_some_and(|it| it.contains(BROKEN)));
    }

    #[test]
    fn enter_never_removes() {
        let mut picker = picker_with(vec![rule("ls *", RuleEffect::Allow, RuleLayer::Session)]);

        let action = press(&mut picker, KeyCode::Enter);

        assert!(matches!(action, PermissionsPickerAction::Consumed));
        assert!(picker.is_open());
        assert_eq!(selected_label(&picker), "bash ls *");
    }

    #[test]
    fn a_read_only_rule_says_why_it_stays() {
        let mut picker = PermissionsPicker::new();
        picker.open(Some(&PermissionRules {
            project_read_only: true,
            ..told(vec![rule("rm *", RuleEffect::Deny, RuleLayer::Project)])
        }));
        picker.handle_key(KeyEvent::from(KeyCode::Down));

        for _ in 0..2 {
            let action = picker.handle_key(delete_key());

            assert!(matches!(action, PermissionsPickerAction::Consumed));
            assert_eq!(picker.alert_text(), Some(UNTRUSTED_PROJECT_ALERT));
        }
    }

    #[test]
    fn esc_closes_without_deleting() {
        let mut picker = picker_with(vec![rule("ls *", RuleEffect::Allow, RuleLayer::Global)]);

        let action = press(&mut picker, KeyCode::Esc);

        assert!(matches!(action, PermissionsPickerAction::Close));
    }

    /// One of a newer host comes last and takes nothing down.
    #[test]
    fn layers_run_session_then_project_then_global() {
        let rows = layout(&[
            rule("n *", RuleEffect::Allow, RuleLayer::Unknown("team".into())),
            rule("g *", RuleEffect::Allow, RuleLayer::Global),
            rule("p *", RuleEffect::Allow, RuleLayer::Project),
            rule("z *", RuleEffect::Allow, RuleLayer::Session),
            rule("a *", RuleEffect::Allow, RuleLayer::Session),
        ]);

        assert_eq!(
            rows.iter().map(PickerItem::label).collect::<Vec<_>>(),
            ["bash a *", "bash z *", "bash p *", "bash g *", "bash n *"]
        );
    }

    #[test]
    fn an_empty_layer_shows_a_placeholder_under_its_header() {
        let rows = layout(&[rule("g *", RuleEffect::Allow, RuleLayer::Global)]);

        let shape: Vec<(&str, &RuleLayer, bool)> = rows
            .iter()
            .map(|row| (row.label(), row.layer(), row.is_placeholder()))
            .collect();
        assert_eq!(
            shape,
            [
                (EMPTY_ROW_LABEL, &RuleLayer::Session, true),
                (EMPTY_ROW_LABEL, &RuleLayer::Project, true),
                ("bash g *", &RuleLayer::Global, false),
            ]
        );
    }

    #[test]
    fn ctrl_d_on_a_placeholder_does_nothing() {
        let mut picker = picker_with(Vec::new());

        let action = picker.handle_key(delete_key());

        assert!(matches!(action, PermissionsPickerAction::Consumed));
        assert!(picker.is_open());
        assert!(picker.alert_text().is_none());
    }
}
