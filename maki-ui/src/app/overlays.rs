//! All that can lie over the chat, as one list. What answers keys comes first, see
//! [`KeyboardOwner`].

use strum::IntoEnumIterator;

use super::App;
use super::keyboard::KeyboardOwner;
use super::typeahead::Prompts;
use crate::components::Overlay;
use crate::components::list_picker::Picker;

/// The pickers of maki itself, in the order they are drawn.
pub(super) const PICKERS: [KeyboardOwner; 7] = [
    KeyboardOwner::FilePicker,
    KeyboardOwner::RewindPicker,
    KeyboardOwner::ThemePicker,
    KeyboardOwner::ModelPicker,
    KeyboardOwner::LoginPicker,
    KeyboardOwner::McpPicker,
    KeyboardOwner::Permissions,
];

impl App {
    /// `None` means the owner has no [`Overlay`] of its own, as for the plan
    /// form, the queue focus and the chat. A focused split shares the window
    /// manager with [`KeyboardOwner::FocusedFloat`], which alone lists it so
    /// it is closed and asked once.
    pub(super) fn overlay(&self, owner: KeyboardOwner) -> Option<&dyn Overlay> {
        Some(match owner {
            KeyboardOwner::Alert => &self.alert_modal,
            KeyboardOwner::Permission => &self.permission_prompt,
            KeyboardOwner::HostForm => &self.host_forms,
            KeyboardOwner::PackReview => &self.pack_review,
            KeyboardOwner::Help => &self.help_modal,
            KeyboardOwner::Usage => &self.usage_modal,
            KeyboardOwner::Btw => &self.btw_modal,
            KeyboardOwner::PluginPicker => &self.plugin_picker,
            KeyboardOwner::FocusedFloat => &self.float_mgr,
            KeyboardOwner::Search => &self.search_modal,
            KeyboardOwner::FilePicker => &self.file_picker,
            KeyboardOwner::RewindPicker => &self.rewind_picker.list,
            KeyboardOwner::ThemePicker => &self.theme_picker,
            KeyboardOwner::ModelPicker => &self.model_picker,
            KeyboardOwner::LoginPicker => &self.login_picker,
            KeyboardOwner::McpPicker => &self.mcp_picker.list,
            KeyboardOwner::Permissions => &self.permissions_picker.list,
            KeyboardOwner::PlanForm
            | KeyboardOwner::FocusedSplit
            | KeyboardOwner::Queue
            | KeyboardOwner::Chat => return None,
        })
    }

    fn overlay_mut(&mut self, owner: KeyboardOwner) -> Option<&mut dyn Overlay> {
        Some(match owner {
            KeyboardOwner::Alert => &mut self.alert_modal,
            KeyboardOwner::Permission => &mut self.permission_prompt,
            KeyboardOwner::HostForm => &mut self.host_forms,
            KeyboardOwner::PackReview => &mut self.pack_review,
            KeyboardOwner::Help => &mut self.help_modal,
            KeyboardOwner::Usage => &mut self.usage_modal,
            KeyboardOwner::Btw => &mut self.btw_modal,
            KeyboardOwner::FocusedFloat => &mut self.float_mgr,
            KeyboardOwner::Search => &mut self.search_modal,
            _ => return self.picker_mut(owner).map(|picker| picker as _),
        })
    }

    pub(super) fn picker_mut(&mut self, owner: KeyboardOwner) -> Option<&mut dyn Picker> {
        Some(match owner {
            KeyboardOwner::PluginPicker => &mut self.plugin_picker,
            KeyboardOwner::FilePicker => &mut self.file_picker,
            KeyboardOwner::RewindPicker => &mut self.rewind_picker.list,
            KeyboardOwner::ThemePicker => &mut self.theme_picker,
            KeyboardOwner::ModelPicker => &mut self.model_picker,
            KeyboardOwner::LoginPicker => &mut self.login_picker,
            KeyboardOwner::McpPicker => &mut self.mcp_picker.list,
            KeyboardOwner::Permissions => &mut self.permissions_picker.list,
            _ => return None,
        })
    }

    pub(super) fn overlays(&self) -> impl Iterator<Item = &dyn Overlay> {
        KeyboardOwner::iter().filter_map(|owner| self.overlay(owner))
    }

    /// Every modal and prompt that answers keys on its own, the one list held
    /// keys check, see [`Prompts`]. Pickers are not in it: typing ahead into
    /// one a key handler opened is what the user meant.
    pub(super) fn prompts(&self) -> Option<Prompts> {
        let overlays = self.overlays().map(|overlay| overlay.is_prompting());
        let up = [self.turn_awaits_auth(), self.plan_form_active()]
            .into_iter()
            .chain(overlays)
            .fold(0, |up, open| up << 1 | u32::from(open));
        (up != 0).then(|| Prompts {
            up,
            opened: self.prompts_opened + self.float_mgr.prompts_opened(),
        })
    }

    pub fn any_overlay_open(&self) -> bool {
        self.overlays().any(Overlay::is_open)
    }

    pub fn has_modal_overlay(&self) -> bool {
        self.overlays()
            .any(|overlay| overlay.is_open() && overlay.is_modal())
    }

    pub fn close_all_overlays(&mut self) {
        self.close_overlays(|_| true);
    }

    pub(super) fn close_overlays(&mut self, closes: impl Fn(&dyn Overlay) -> bool) {
        for owner in KeyboardOwner::iter() {
            if let Some(overlay) = self.overlay_mut(owner)
                && closes(overlay)
            {
                overlay.close();
            }
        }
    }

    pub(crate) fn open_alert(&mut self, message: String) {
        self.open_prompt(|app| app.alert_modal.open(message));
    }

    /// Every prompt opens through here. A prompt closed and opened again, or
    /// one replacing another of its kind, leaves the same ones up, and only
    /// the count tells the held keys it is not the prompt they were typed at,
    /// see [`Prompts`].
    pub(super) fn open_prompt(&mut self, open: impl FnOnce(&mut Self)) {
        open(self);
        self.prompts_opened += 1;
    }

    pub(super) fn toggle_prompt(&mut self, is_open: bool, toggle: impl FnOnce(&mut Self)) {
        if is_open {
            toggle(self);
        } else {
            self.open_prompt(toggle);
        }
    }
}
