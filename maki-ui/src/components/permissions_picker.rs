use crate::components::Overlay;
use crate::components::keybindings::key;
use crate::components::list_picker::{ListPicker, PickerItem};
use crate::components::scrollbar::ScrollOwner;

use crossterm::event::{KeyCode, KeyEvent};
use maki_protocol::{PermissionRule, PermissionRules, RuleEffect, RuleLayer};

const TITLE: &str = " Permissions ";
const FOOTER: &[(&str, &str)] = &[("↑↓", "select"), (key::DELETE.label, "remove")];
const CONFIRM: &str = "Press Ctrl+D again to remove this rule";
const WAITING_NOTICE: &str = "waiting for the host to list the rules";
const EMPTY_ROW_LABEL: &str = "[no permission rules]";
const UNTRUSTED_PROJECT_NOTICE: &str = "project rules are read-only until you trust this folder";
const UNTRUSTED_PROJECT_ALERT: &str =
    "maki does not write to an untrusted folder, run /trust or edit .maki/permissions.toml";

/// In the order of the list.
const LAYERS: [RuleLayer; 3] = [RuleLayer::Session, RuleLayer::Project, RuleLayer::Global];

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
    }
}

#[derive(Clone)]
pub(crate) struct PermissionEntry {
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
        }
    }
}

/// A rule, or the placeholder that keeps an empty layer visible.
#[derive(Clone)]
pub(crate) enum PickerRow {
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

/// Removing a rule takes two presses, the way the sessions and rewind pickers
/// delete. Enter stays free for editing a rule.
pub struct PermissionsPicker {
    /// What is open, for the app to draw and scroll.
    pub(crate) list: ListPicker<PickerRow>,
    project_read_only: bool,
}

impl PermissionsPicker {
    pub fn new() -> Self {
        Self {
            list: ListPicker::new(ScrollOwner::Permissions).with_footer(FOOTER),
            project_read_only: false,
        }
    }

    /// `None` before the host told its rules, which reads as such and not as none.
    pub fn open(&mut self, rules: Option<&PermissionRules>) {
        self.list.set_error_text(None);
        self.list.open(Vec::new(), TITLE);
        match rules {
            Some(rules) => self.show(rules),
            None => self.list.set_notice(Some(WAITING_NOTICE)),
        }
    }

    /// The rules changed, or came. So the next press asks again, as another one may be
    /// selected by now.
    pub fn show(&mut self, rules: &PermissionRules) {
        if !self.list.is_open() {
            return;
        }
        self.project_read_only = rules.project_read_only;
        self.list.replace_items(layout(&rules.rules));
        self.list.set_error_text(rules.error.clone());
        let notice = rules.project_read_only.then_some(UNTRUSTED_PROJECT_NOTICE);
        self.list.set_notice(notice);
    }

    /// The rule to remove, once {key} is the second press for it.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<PermissionRule> {
        if !key::DELETE.matches(key) {
            if key.code != KeyCode::Enter {
                self.list.handle_key(key);
            }
            return None;
        }
        let PickerRow::Rule(entry) = self.list.selected_item()? else {
            return None;
        };
        let rule = entry.rule.clone();
        if self.project_read_only && rule.layer == RuleLayer::Project {
            self.list.warn(UNTRUSTED_PROJECT_ALERT);
            return None;
        }
        self.list.ask_again(CONFIRM).then_some(rule)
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
            .list
            .selected_item()
            .map(PickerItem::label)
            .unwrap_or_default()
            .to_string()
    }

    fn delete_key() -> KeyEvent {
        kb::DELETE.to_key_event()
    }

    fn press(picker: &mut PermissionsPicker, code: KeyCode) -> Option<PermissionRule> {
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

        assert_eq!(picker.handle_key(delete_key()), None);
        assert_eq!(picker.alert_text(), Some(CONFIRM));
        let action = picker.handle_key(delete_key());

        assert_eq!(action, Some(rule));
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
        assert_eq!(picker.handle_key(delete_key()), None);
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
        assert_eq!(picker.handle_key(delete_key()), None);
    }

    /// The host is away, or has yet to answer.
    #[test]
    fn rules_nobody_told_yet_do_not_read_as_none() {
        let mut picker = PermissionsPicker::new();
        picker.open(None);

        assert_eq!(selected_label(&picker), "");
        assert_eq!(picker.handle_key(delete_key()), None);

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

        assert_eq!(action, None);
        assert!(picker.list.is_open());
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

            assert_eq!(action, None);
            assert_eq!(picker.alert_text(), Some(UNTRUSTED_PROJECT_ALERT));
        }
    }

    #[test]
    fn esc_closes_without_deleting() {
        let mut picker = picker_with(vec![rule("ls *", RuleEffect::Allow, RuleLayer::Global)]);

        let action = press(&mut picker, KeyCode::Esc);

        assert_eq!(action, None);
        assert!(!picker.list.is_open());
    }

    #[test]
    fn layers_run_session_then_project_then_global() {
        let rows = layout(&[
            rule("g *", RuleEffect::Allow, RuleLayer::Global),
            rule("p *", RuleEffect::Allow, RuleLayer::Project),
            rule("z *", RuleEffect::Allow, RuleLayer::Session),
            rule("a *", RuleEffect::Allow, RuleLayer::Session),
        ]);

        assert_eq!(
            rows.iter().map(PickerItem::label).collect::<Vec<_>>(),
            ["bash a *", "bash z *", "bash p *", "bash g *"]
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

        assert_eq!(action, None);
        assert!(picker.list.is_open());
        assert!(picker.alert_text().is_none());
    }

    impl PermissionsPicker {
        pub(crate) fn alert_text(&self) -> Option<&str> {
            self.list.alert_text()
        }
    }
}
