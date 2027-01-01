//! maki's own actions, for its default keys and for `maki.ui.action`.

use maki_lua::{BuiltinAction, PluginReach};
use maki_protocol::PlanAct;

use super::plugin_input::InputWriter;
use super::{App, FLASH_NO_PLAN, Mode};
use crate::components::input::InputBox;
use crate::components::plan_form::PlanFormAction;
use crate::components::{Action, Status};

impl App {
    /// For a default key, which has no one to answer.
    pub(crate) fn run_builtin(&mut self, action: BuiltinAction) {
        self.run_builtin_action(action);
    }

    /// Single implementation behind both the default keybindings and
    /// `maki.ui.action`, so a Lua rebind can never drift from the original
    /// key's behavior. The `bool` says whether the action did anything, so a
    /// handler can try something else when it did not.
    ///
    /// {caller} is the plugin that ran it, `None` for the user. The Lua side
    /// already checked `input` for an action that
    /// [changes the input](BuiltinAction::changes_input), and the plugin
    /// joins the writers of the text it changes, see [`written_refusal`]. A
    /// chat switch is not one of them: the draft it brings back carries its
    /// own writers.
    pub(crate) fn run_action(
        &mut self,
        action: BuiltinAction,
        caller: Option<&PluginReach>,
    ) -> (bool, Vec<Action>) {
        let handled = match caller {
            Some(caller) if action.changes_input() => {
                self.write_for(caller, |app| app.run_builtin_action(action))
            }
            _ => self.run_builtin_action(action),
        };
        (handled, self.take_actions())
    }

    fn run_builtin_action(&mut self, action: BuiltinAction) -> bool {
        match action {
            BuiltinAction::FilePicker => self.open_files(),
            BuiltinAction::CompletionAccept => self.accept_completion(),
            BuiltinAction::Search => {
                let chat = &self.chats[self.active_chat];
                self.search_modal
                    .open(chat.scroll_pos(), chat.auto_scroll());
                true
            }
            BuiltinAction::Help => {
                self.toggle_prompt(self.help_modal.is_open(), |app| app.help_modal.toggle());
                true
            }
            BuiltinAction::PlanToggle => {
                let ready = self.plan_toggle_ready();
                if ready && self.plan_form.is_visible() {
                    self.handle_plan_form_action(PlanFormAction::Hide);
                } else if ready {
                    self.act_on_plan(PlanAct::Offer);
                }
                ready
            }
            BuiltinAction::PlanEditor => {
                if self.view.plan_file.is_none() {
                    self.flash(FLASH_NO_PLAN.into());
                    return false;
                }
                self.act_on_plan(PlanAct::Edit);
                true
            }
            BuiltinAction::EditInput => {
                self.actions.push(Action::EditInputInEditor);
                true
            }
            BuiltinAction::PopQueue => {
                self.pop_active_queue();
                true
            }
            BuiltinAction::PrevChat => {
                self.set_active_chat(self.active_chat.saturating_sub(1));
                true
            }
            BuiltinAction::NextChat => {
                self.set_active_chat((self.active_chat + 1).min(self.chats.len() - 1));
                true
            }
            BuiltinAction::ModelPicker => {
                self.model_picker.open(&self.state.model.spec());
                self.look_for_models();
                true
            }
            BuiltinAction::InputRaw => {
                self.input_box.buffer.toggle_raw();
                true
            }
            BuiltinAction::Undo => self.input_action(InputBox::undo),
            BuiltinAction::Redo => self.input_action(InputBox::redo),
            BuiltinAction::HistoryPrev => self.input_action(InputBox::history_up),
            BuiltinAction::HistoryNext => self.input_action(InputBox::history_down),
            BuiltinAction::Newline => self.input_action(|input| {
                input.newline();
                true
            }),
            BuiltinAction::Background => self.move_to_background(None),
        }
    }

    /// The input actions skip the mode check the keys make. The mode decides
    /// what a typed key does, and an action is a plugin asking on purpose: a
    /// vim plugin's `u` runs `undo` from normal mode.
    fn input_action(&mut self, edit: impl FnOnce(&mut InputBox) -> bool) -> bool {
        if !self.chat_accepts_input() {
            return false;
        }
        let changed = edit(&mut self.input_box);
        if changed {
            self.input_changed(InputWriter::Anyone);
        }
        changed
    }

    /// While a turn runs the plan can still change under the form, and the
    /// form would take the keys the user is typing for the agent.
    pub(super) fn plan_toggle_ready(&self) -> bool {
        self.state.mode() == Mode::Plan && self.status != Status::Streaming
    }
}
