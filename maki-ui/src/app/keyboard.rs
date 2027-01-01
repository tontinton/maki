//! Who has the keyboard, and what each key does. [`App::handle_key`] is the whole way of a key,
//! and a paste goes the same one in [`App::route_text_paste`].

use std::mem;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{BuiltinAction, InputMode, Key, PASTE, is_reserved};
use maki_protocol::AskAnswer;
use maki_storage::model::persist_expanded_providers;
use strum::{EnumIter, IntoEnumIterator};

use super::plugin_input::InputWriter;
use super::send::PaletteKey;
use super::typeahead::{Holder, KeyboardFocus, Pressed, Sight, Turn};
use super::{App, MAIN_CHAT};
use crate::app::tasks::count_phrase;
use crate::chat::Chat;
use crate::components::file_picker::FilePickerModalAction;
use crate::components::input::InputAction;
use crate::components::keybindings::key;
use crate::components::login_picker::LoginPickerAction;
use crate::components::model_picker::ModelPickerAction;
use crate::components::pack_review::PackReviewAction;
use crate::components::permission_prompt::AnsweredRequest;
use crate::components::plan_form::PlanFormAction;
use crate::components::rewind_picker::RewindPickerAction;
use crate::components::search_modal::{SearchAction, SearchModal};
use crate::components::{Action, ExitRequest, Needs, Overlay, is_ctrl};
use crate::terminal::ctrl_h_is_backspace;
use crate::text_buffer::{normalize_line_endings, sanitize};

const PACK_CHANGES_DECLINED: &str = "Package changes declined";
pub(crate) const HELD_KEYS_DROPPED: &str =
    "Dropped the keys typed before a prompt opened, so they could not answer it";
pub(super) const FLASH_CANCEL: &str = "Press esc again to stop...";
const FLASH_REWIND: &str = "Press esc again to rewind...";

// Short, because the flash shares the status bar with the model and cost.
pub(super) const ESC_ONE_RUNNING: &str = "1 task in background";
const ESC_MANY_RUNNING_SUFFIX: &str = " tasks in background";

/// Who the keyboard belongs to. The first variant, in declaration order, whose
/// state holds it answers the key, takes the paste and gets the IME caret, see
/// [`App::keyboard_owner`]. Those used to be three hand-kept lists, and they
/// drifted apart. So a new overlay goes in here, where it answers keys, and the
/// compiler points at every `match` that has to place it.
///
/// This is not the paint order: the permission prompt, pack review and plan
/// form sit in the bottom panel under every modal, picker and float, yet
/// answer before the modals and pickers once no alert or focused floating Lua
/// window holds the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter)]
pub(super) enum KeyboardOwner {
    /// Drawn above everything else, so it answers keys before anything else.
    Alert,
    /// The list of a plugin, drawn over its windows. It has the rank of
    /// [`Self::FocusedFloat`] against all that is under that, `<C-c>` included.
    PluginPicker,
    /// A focused floating Lua window, drawn under only those two, so it
    /// answers before the permission prompt, pack review and plan form. The
    /// one exception is `<C-c>`, which still denies a permission prompt under
    /// it, so a plugin that stopped reading keys cannot hang the tool call.
    /// An unfocused popup never holds the keyboard.
    FocusedFloat,
    /// A tool is blocked on it and it owns the bottom panel, hiding the pack
    /// review and plan form, so after [`Self::FocusedFloat`] it goes before
    /// both. The pack review waits on nothing.
    Permission,
    PackReview,
    /// Hands `<Tab>` on to the owner under it, see [`PlanFormAction::Passthrough`].
    PlanForm,
    Help,
    Usage,
    Btw,
    /// A question of the model. It can come while the user reads one of the modals
    /// above, whose Esc must not dismiss it. It lets go of the keys while it is put
    /// aside.
    HostForm,
    /// A focused Lua split. The prompts in the bottom panel answer first: a
    /// side split sits beside the panel, not over it, and a `below` split is
    /// taken out of the layout while the panel is up. An unfocused split
    /// never holds the keyboard.
    FocusedSplit,
    Search,
    FilePicker,
    Queue,
    RewindPicker,
    ThemePicker,
    ModelPicker,
    LoginPicker,
    McpPicker,
    Permissions,
    /// Nothing above holds the keyboard: the chat input, or the transcript of
    /// a tab with no input. It comes last because the command palette it
    /// answers is drawn under every modal above. Window bindings, global
    /// bindings and maki's built-in keys run from here.
    Chat,
}

impl App {
    /// Stores this tab's focus into the mode every tab shares, so only the
    /// focused tab may call it. `Insert` only while typed keys reach the chat
    /// input. Pickers count as taking the keyboard even though they have a
    /// search field, because they answer their keys before any binding, and
    /// the mode is about the chat input.
    pub(crate) fn sync_input_mode(&self) -> InputMode {
        self.keymap_reader.sync_mode(self.input_focused())
    }

    /// The mode is global, so the caller keeps {announced} across tabs, and a
    /// tab switch that leaves the mode alone stays quiet.
    pub(crate) fn announce_mode(&self, announced: &mut InputMode) {
        let mode = self.sync_input_mode();
        let old = mem::replace(announced, mode);
        if old != mode {
            self.lua_event_handle.fire(
                None,
                HostEvent::ModeChanged {
                    old_mode: old.letter(),
                    new_mode: mode.letter(),
                },
            );
        }
    }

    /// Whether typed keys reach the chat input. The terminal cursor does not
    /// follow this, it parks wherever [`Self::view`] says.
    pub(super) fn input_focused(&self) -> bool {
        self.chat_accepts_input() && self.keyboard_owner() == KeyboardOwner::Chat
    }

    pub(super) fn holds_keyboard(&self, owner: KeyboardOwner) -> bool {
        match owner {
            KeyboardOwner::FocusedFloat => {
                self.float_mgr.focused_on_screen() && Overlay::is_modal(&self.float_mgr)
            }
            KeyboardOwner::FocusedSplit => self.float_mgr.focused_on_screen(),
            KeyboardOwner::PlanForm => self.plan_form_active(),
            KeyboardOwner::Queue => self.queue_focused(),
            KeyboardOwner::Chat => true,
            _ => self.overlay(owner).is_some_and(Overlay::is_open),
        }
    }

    pub(super) fn keyboard_owner(&self) -> KeyboardOwner {
        KeyboardOwner::iter()
            .find(|&owner| self.holds_keyboard(owner))
            .unwrap_or(KeyboardOwner::Chat)
    }

    /// The panel in a subagent chat shows that subagent's inbox, which
    /// the session queue's focus does not reach.
    fn queue_focused(&self) -> bool {
        self.is_main_chat() && self.queue.focus(&self.view).is_some()
    }

    pub(super) fn keyboard_focus(&self) -> KeyboardFocus {
        KeyboardFocus {
            window: self.float_mgr.focused_id(),
            input: self.input_focused(),
            prompts: self.prompts(),
        }
    }

    /// One handler per key, the first match in one order. Same list as the
    /// Key resolution docs, keep both in step.
    ///
    /// 1. `<C-c>` and `<C-z>`, which never wait behind a key handler, see
    ///    [`Self::update`]. `Ctrl+Z` suspends right here. `Ctrl+C` is not
    ///    answered here: no binding can take it and [`Self::reserved_by_host`]
    ///    skips the global bindings for it, but the modals and a focused
    ///    window still see it. A permission prompt takes it from a focused
    ///    float over it, so the prompt can always be denied.
    /// 2. [`Self::dispatch_overlay`]: the holder of the keyboard, in
    ///    [`KeyboardOwner`] order, which includes the focused window,
    ///    [`Self::dispatch_focused_window`], and for the chat the `/` command
    ///    list and `<C-t>` in plan mode between turns.
    /// 3. Windows on screen, front first, [`Self::dispatch_on_screen_windows`].
    /// 4. `<Esc>` while the agent runs, which [`Self::reserved_by_host`] keeps
    ///    from the global bindings, so it reaches the cancel in step 6.
    /// 5. Global bindings: those the host tells of, [`Self::send_bound_key`],
    ///    then the ones that type or edit, [`Self::dispatch_binding`].
    /// 6. maki's built-in keys and the chat input, [`Self::handle_builtin_key`].
    ///
    /// A focused float is above the overlays opened under it because it is
    /// the window the user is in. A focused side split sits beside the
    /// bottom panel and a `below` split leaves the layout while the panel is
    /// up, so the prompts there answer first. A focused window that is hidden
    /// or painted nothing holds no keys. An unfocused window is below the
    /// overlays because it is not where the user is: the popup is up while
    /// the user works underneath, so a modal opened over it outranks it, and
    /// its keys come back the moment the modal closes. The command palette is
    /// one of those overlays, so a popup's `<Tab>` or `<CR>` leaves the `/`
    /// command being typed alone.
    ///
    /// Every step either answers the key or passes it on untouched, and no key
    /// is ever handed back after the fact, because a keystroke replayed into a
    /// UI that has moved on lands somewhere the user never aimed it. The one
    /// way back is `ev.fallback()`, which runs step 6, while the keys after it
    /// still wait.
    pub(super) fn handle_key(&mut self, key: KeyEvent, sight: Sight, turn: &Turn) {
        let key = if ctrl_h_is_backspace() {
            self.backspace_unless_bound(key)
        } else {
            key
        };
        let sight = Sight {
            blind: sight.blind || self.lists.is_pick_unseen,
            ..sight
        };
        self.clear_selection_unless_pending_copy();
        if !key::QUIT.matches(key) {
            self.quit_copied = false;
        }

        if key::SUSPEND.matches(key) && cfg!(unix) {
            return self.actions.push(Action::Suspend);
        }

        let is_taken = self.dispatch_overlay(key, sight, turn)
            || self.dispatch_on_screen_windows(&Pressed::Key(key, sight))
            || !self.reserved_by_host(key)
                && (self.send_bound_key(key, sight)
                    || self.dispatch_binding(&Pressed::Key(key, sight), turn));
        if !is_taken {
            self.handle_builtin_key(key, sight, self.sync_input_mode());
        }
    }

    /// The first holder of the keyboard, in [`KeyboardOwner`] order, answers
    /// the key. The plan form passes `<Tab>` on to the next holder. The chat
    /// answers `<C-t>` in plan mode between turns, and the keys its command
    /// palette takes when no other owner holds the keyboard. For every other
    /// key this returns `false`, leaving it to the rest of [`Self::handle_key`].
    fn dispatch_overlay(&mut self, key: KeyEvent, sight: Sight, turn: &Turn) -> bool {
        KeyboardOwner::iter().any(|owner| {
            self.holds_keyboard(owner) && self.dispatch_to_owner(owner, key, sight, turn)
        })
    }

    /// Whether {owner} asks the user something, which nothing he typed for something else
    /// may answer. He hears of what that drops.
    pub(super) fn keeps_from_prompt(&mut self, owner: KeyboardOwner, sight: Sight) -> bool {
        let is_kept = sight.blind
            && matches!(
                owner,
                KeyboardOwner::Permission
                    | KeyboardOwner::PackReview
                    | KeyboardOwner::PlanForm
                    | KeyboardOwner::HostForm
            );
        if is_kept {
            self.flash(HELD_KEYS_DROPPED.to_owned());
        }
        is_kept
    }

    /// `false` if {owner} leaves the key to the next one.
    fn dispatch_to_owner(
        &mut self,
        owner: KeyboardOwner,
        key: KeyEvent,
        sight: Sight,
        turn: &Turn,
    ) -> bool {
        if self.keeps_from_prompt(owner, sight) {
            return true;
        }
        match owner {
            KeyboardOwner::Alert => self.alert_modal.handle_key(key),
            // Ctrl+B passes it by, so the user hears why the parked call stays.
            KeyboardOwner::Permission if key::BACKGROUND.matches(key) => {
                self.run_builtin(BuiltinAction::Background);
            }
            KeyboardOwner::Permission => {
                let answered = self.permission_prompt.handle_key(key);
                if let Some(AnsweredRequest { ask, answer }) = answered {
                    self.answer(ask, AskAnswer::Permission { answer });
                }
            }
            KeyboardOwner::HostForm => {
                if let Some((ask, answer)) = self.host_forms.handle_key(key) {
                    self.answer(ask, answer);
                }
            }
            KeyboardOwner::PackReview => match self.pack_review.handle_key(key) {
                Some(PackReviewAction::Accept(plan)) => self.quit_with(ExitRequest::Pack(plan)),
                Some(PackReviewAction::Decline) => self.flash(PACK_CHANGES_DECLINED.to_owned()),
                None => {}
            },
            KeyboardOwner::PlanForm => match self.plan_form.handle_key(key) {
                PlanFormAction::Passthrough => return false,
                action => self.handle_plan_form_action(action),
            },
            KeyboardOwner::Help => {
                self.help_modal.handle_key(key);
            }
            KeyboardOwner::Usage if key::REFRESH.matches(key) => self.refresh_usage(),
            KeyboardOwner::Usage => self.usage_modal.handle_key(key),
            KeyboardOwner::Btw => self.btw_modal.handle_key(key),
            KeyboardOwner::PluginPicker | KeyboardOwner::FocusedFloat
                if key::QUIT.matches(key) && self.holds_keyboard(KeyboardOwner::Permission) =>
            {
                return self.dispatch_to_owner(KeyboardOwner::Permission, key, sight, turn);
            }
            KeyboardOwner::PluginPicker => self.plugin_picker_key(key),
            KeyboardOwner::FocusedFloat | KeyboardOwner::FocusedSplit => {
                self.dispatch_focused_window(&Pressed::Key(key, sight), turn);
            }
            KeyboardOwner::Search => self.search_key(key),
            KeyboardOwner::FilePicker => self.file_picker_key(key),
            KeyboardOwner::Queue => self.queue_key(key),
            KeyboardOwner::RewindPicker => match self.rewind_picker.handle_key(key) {
                RewindPickerAction::Select(entry) => self.rewind_to(entry),
                RewindPickerAction::Fork(entry) => self.fork_session(Some(entry)),
                RewindPickerAction::Consumed => {}
            },
            KeyboardOwner::ThemePicker => self.theme_picker.handle_key(key),
            KeyboardOwner::ModelPicker => self.model_picker_key(key),
            KeyboardOwner::LoginPicker => {
                let action = self.login_picker.handle_key(key);
                self.handle_login_picker_action(action);
            }
            KeyboardOwner::McpPicker => {
                if let Some((server, enabled)) = self.mcp_picker.handle_key(key) {
                    self.queue.tab.toggle_mcp(server, enabled);
                }
            }
            KeyboardOwner::Permissions => {
                // The host takes it out for every session that goes by it, and tells the
                // list without it, or refuses.
                if let Some(rule) = self.permissions_picker.handle_key(key) {
                    self.queue.tab.remove_permission_rule(rule);
                }
            }
            KeyboardOwner::Chat => return self.chat_takes_first(key, sight),
        }
        true
    }

    /// The keys of the chat that no binding gets, see [`Self::handle_key`].
    fn chat_takes_first(&mut self, key: KeyEvent, sight: Sight) -> bool {
        if sight.for_window && (key.code == KeyCode::Esc || key::QUIT.matches(key)) {
            return true;
        }
        if self.host_forms.comes_back(key) || self.holds_for_next(key) {
            return true;
        }
        if key::PLAN_TOGGLE.matches(key) && self.plan_toggle_ready() {
            self.run_builtin(BuiltinAction::PlanToggle);
            return true;
        }
        // The command palette is the host's overlay over the chat input, so it
        // is answered here with the rest of them rather than below the claims:
        // a plugin holding `<Tab>` or `<CR>` must not take them from the `/`
        // command the user is typing into.
        match self.dispatch_command_palette(key, sight, None) {
            PaletteKey::Passthrough => return self.popup_key(key),
            PaletteKey::Swallowed | PaletteKey::Handled => {}
            PaletteKey::Refused(refusal) => self.flash(refusal),
        }
        true
    }

    fn search_key(&mut self, key: KeyEvent) {
        let action = self.search_modal.handle_key(key);
        let chat = &mut self.chats[self.active_chat];
        match action {
            SearchAction::Consumed => self.refresh_search_matches(),
            SearchAction::Navigate => sync_search_highlight(&self.search_modal, chat),
            SearchAction::Select(idx) => {
                chat.scroll_to_segment(idx);
                chat.set_highlight_segment(None);
                self.search_modal.close();
            }
            SearchAction::Close(saved) => {
                chat.set_highlight_segment(None);
                if let Some((pos, auto)) = saved {
                    chat.restore_scroll(pos, auto);
                }
                self.search_modal.close();
            }
        }
    }

    /// Derived fresh every time rather than snapshotted on open: output can
    /// land behind the modal, and a `!` shell command streams into a segment
    /// that already existed without ever setting [`Status::Streaming`]. The
    /// copy is cheaper than the match pass that follows it over the same bytes.
    fn refresh_search_matches(&mut self) {
        let chat = &mut self.chats[self.active_chat];
        self.search_modal
            .update_matches(|| chat.segment_search_texts());
        sync_search_highlight(&self.search_modal, chat);
    }

    fn file_picker_key(&mut self, key: KeyEvent) {
        match self.file_picker.handle_key(key) {
            FilePickerModalAction::Consumed => {}
            FilePickerModalAction::Select(path) => {
                self.file_picker.close();
                if let InputAction::Changed = self.input_box.handle_paste_with_spaces(&path) {
                    self.input_changed(InputWriter::Anyone);
                }
            }
            FilePickerModalAction::Close => self.file_picker.close(),
        }
    }

    fn queue_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up => self.queue.move_focus_up(&self.view),
            KeyCode::Down => self.queue.move_focus_down(&self.view),
            KeyCode::Enter => self.queue.remove_focused(&self.view),
            KeyCode::Esc => self.queue.unfocus(),
            _ if key::QUIT.matches(key) => self.queue.unfocus(),
            _ if key::POP_QUEUE.matches(key) => self.queue.remove_at(0, &self.view),
            _ => {}
        }
    }

    fn model_picker_key(&mut self, key: KeyEvent) {
        match self.model_picker.handle_key(key) {
            ModelPickerAction::AssignTier(..)
            | ModelPickerAction::UnassignTier(..)
            | ModelPickerAction::Login(_)
                if !self.meets(Needs::OwnHost) => {}
            ModelPickerAction::Consumed => {}
            ModelPickerAction::Select(spec) => self.actions.push(Action::ChangeModel(spec)),
            ModelPickerAction::AssignTier(spec, tier) => {
                self.actions.push(Action::AssignTier(spec, tier));
            }
            ModelPickerAction::UnassignTier(spec, tier) => {
                self.actions.push(Action::UnassignTier(spec, tier));
            }
            // Saved right here instead of going through an `Action`. A fold
            // only changes how the picker looks, and the writer lives here. The
            // providers of another host would take the place of those here.
            ModelPickerAction::Folded => {
                if self.own_host.is_some() {
                    let slugs = self.model_picker.expanded_providers();
                    self.state_writer
                        .persist(move |dir| persist_expanded_providers(dir, &slugs));
                }
            }
            ModelPickerAction::Login(slug) => {
                self.model_picker.close();
                let action = self.login_picker.open_for(self.storage.clone(), &slug);
                self.handle_login_picker_action(action);
            }
        }
    }

    /// Both ways into the login picker — its own keys, and Enter on a model
    /// picker row — land here, so the keys page always leaves as an `Action`.
    fn handle_login_picker_action(&mut self, action: LoginPickerAction) {
        match action {
            LoginPickerAction::Consumed | LoginPickerAction::Close => {}
            LoginPickerAction::OpenUrl(url) => self.actions.push(Action::OpenUrl(url)),
            LoginPickerAction::Authenticated {
                model_spec,
                slug,
                url_changed,
            } => {
                if url_changed {
                    self.actions.push(Action::RefreshProvider { slug });
                }
                self.actions.push(Action::ChangeModel(model_spec));
                self.look_for_models();
            }
            LoginPickerAction::Configured { slug } => {
                self.actions.push(Action::RefreshProvider { slug });
                self.look_for_models();
            }
        }
    }

    /// Asked at the key's turn, since a handler it waited for may have switched
    /// the mode or moved the keyboard.
    pub(super) fn backspace_unless_bound(&self, key: KeyEvent) -> KeyEvent {
        let unbound = ctrl_h_to_backspace(key);
        if unbound != key && self.has_active_binding(key) {
            key
        } else {
            unbound
        }
    }

    /// Whether a plugin binding or a window's `keys` could answer {key} now.
    /// Only the scopes [`Self::handle_key`] would ask count, so a global
    /// `<C-h>` does not take Backspace from the search field of a picker.
    fn has_active_binding(&self, key: KeyEvent) -> bool {
        let Some(key) = Key::from_event(key) else {
            return false;
        };
        let mode = self.sync_input_mode();
        match self.keyboard_owner() {
            KeyboardOwner::FocusedFloat | KeyboardOwner::FocusedSplit => {
                self.float_mgr.focused_claims(key)
            }
            KeyboardOwner::Chat => {
                self.float_mgr.claims(key, mode)
                    || self.is_bound_there(key)
                    || self.keymap_reader.is_bound(key, mode, None)
            }
            _ => false,
        }
    }

    /// Step 2. A focused window takes everything, so nothing is handed on, not even a
    /// press no notation names, see [`FloatManager::handle_focused_key`]. The host asks
    /// the bindings of its buffer before its `recv`.
    fn dispatch_focused_window(&mut self, pressed: &Pressed, _turn: &Turn) {
        match pressed {
            Pressed::Key(key, _) => self.float_mgr.handle_focused_key(*key),
            Pressed::Paste(text) if self.float_mgr.focused_claims(PASTE) => {
                self.float_mgr.handle_paste(&sanitize(text))
            }
            Pressed::Paste(text) => self.float_mgr.handle_paste(text),
        };
        let _ = self.take_typed_in_windows();
    }

    /// Step 3. The host asks the bindings of a window's buffer before its `keys`. A window
    /// of another host cannot keep the user from stopping a run.
    fn dispatch_on_screen_windows(&mut self, pressed: &Pressed) -> bool {
        let is_kept = match pressed {
            Pressed::Key(key, _) => self.own_host.is_none() && self.reserved_by_host(*key),
            Pressed::Paste(_) => false,
        };
        !is_kept && self.send_claimed_key(pressed)
    }

    /// The keys the host answers before any plugin *binding* sees them.
    ///
    /// `Ctrl+C` is how the user leaves, and the app has to stay leavable
    /// whatever a plugin bound or how badly its handler is stuck. `Ctrl+Z` is
    /// resolved above every step of the chain, for the same reason. Both come
    /// from [`maki_lua::RESERVED_KEYS`], the list `maki.keymap.set` refuses
    /// and the list a window's `keys` refuses, so neither can be bound nor
    /// claimed.
    ///
    /// A focused plugin window is handed `Ctrl+C` all the same, before this
    /// runs: being handed every key is what focus is, and the bundled pickers
    /// answer it by closing, which is how the user gets back to a chat they
    /// can quit from. `Ctrl+Z` is the one key not even a focused window sees,
    /// because suspending cannot wait on a plugin reading its events.
    ///
    /// `Esc` joins them while the agent runs, because stopping a turn is the
    /// other thing a user cannot be made to wait for. Only `Ctrl+C` and
    /// `Ctrl+Z` skip the keys waiting behind a key handler. `Esc` waits its
    /// turn like any key, because the window that takes it may be bound to
    /// start a handler of its own. A popup that put
    /// `Esc close` in its own footer is already past this: an unfocused window
    /// takes its keys in [`Self::dispatch_on_screen_windows`], which runs
    /// above, so the popup takes the first `Esc` and the next one, with the
    /// popup gone, arms the cancel.
    pub(super) fn reserved_by_host(&self, key: KeyEvent) -> bool {
        is_reserved(key) || (self.is_stoppable() && key.code == KeyCode::Esc)
    }

    /// Whether a global binding of a plugin in this process claimed {pressed}. The
    /// binding the keymap matched travels with the request, so one dropped on the Lua
    /// thread cannot leave this having consumed a key nothing will act on.
    ///
    /// `false` is the only fall-through there is, and it is answered here, in
    /// the keystroke the user pressed: no binding matched or its load is gone.
    /// The next step then runs with the UI exactly as the user left it.
    ///
    /// A claimed key makes the keys after it wait for its handler, see
    /// [`Typeahead`]. The handler gets the input as it was at the press, so it
    /// works on the text the user pressed the key on, even if we stopped
    /// waiting and later keys landed first. The hold keeps {pressed} for
    /// `ev.fallback()`. Only a press that waited its [`Turn`] gets here, so
    /// none starts a second handler while one holds: the keys that skip the
    /// wait can never be bound.
    fn dispatch_binding(&mut self, pressed: &Pressed, _turn: &Turn) -> bool {
        let Some(key) = pressed.key().filter(|key| !key.is_reserved()) else {
            return false;
        };
        debug_assert!(!self.typeahead.holding(), "a bound press got past the wait");
        let mode = self.sync_input_mode();
        let mut held = None;
        let claimed = self.keymap_reader.dispatch(key, mode, None, |ticket| {
            let mut ticket = ticket.with_input(self.snapshot_input());
            if let Pressed::Paste(text) = pressed {
                ticket = ticket.with_text(sanitize(text));
            }
            let id = ticket.id();
            let sent = self.lua_event_handle.run_keybind_callback(ticket);
            held = sent.then_some(id);
            sent
        });
        if let Some(ticket) = held {
            self.hold_for_key(Holder::Ticket(ticket), mode, pressed.clone());
        }
        claimed
    }

    /// Step 6, also what `ev.fallback()` runs for a key.
    pub(super) fn handle_builtin_key(&mut self, key: KeyEvent, sight: Sight, mode: InputMode) {
        if self.handle_ctrl(key) {
            return;
        }
        if key::SCROLL_PAGE_UP.matches(key) {
            let page = self.active_chat().page();
            self.active_chat().scroll(page);
        } else if key::SCROLL_PAGE_DOWN.matches(key) {
            let page = self.active_chat().page();
            self.active_chat().scroll(-page);
        } else if key::SCROLL_BOTTOM.matches(key) {
            self.active_chat().enable_auto_scroll();
        } else {
            self.handle_chat_key(key, sight, mode);
        }
    }

    fn handle_ctrl(&mut self, key: KeyEvent) -> bool {
        if !is_ctrl(&key) {
            return false;
        }
        if key::QUIT.matches(key) {
            self.command_palette.close();
            // Copying lets go of the selection, so the next press clears the
            // input and the one after quits, just like without one. A press
            // right after a copy never copies, or a plugin that selects again
            // after every change could keep the user from leaving.
            if !mem::take(&mut self.quit_copied)
                && self.chat_accepts_input()
                && let Some(text) = self.input_box.take_selected_text()
            {
                self.copy(&text);
                self.quit_copied = true;
            } else if self.chat_accepts_input() && !self.input_box.is_empty() {
                self.input_box.discard();
            } else if self.is_stoppable() {
                self.handle_cancel();
            } else {
                self.quit();
            }
        } else if key::HELP.matches(key) {
            self.run_builtin(BuiltinAction::Help);
        } else if key::BACKGROUND.matches(key) {
            self.run_builtin(BuiltinAction::Background);
        } else if key::SCROLL_HALF_UP.matches(key) {
            let half = self.active_chat().half_page();
            self.active_chat().scroll(half);
        } else if key::SCROLL_HALF_DOWN.matches(key) {
            let half = self.active_chat().half_page();
            self.active_chat().scroll(-half);
        } else if key::SCROLL_TOP.matches(key) {
            self.active_chat().scroll_to_top();
        } else {
            return false;
        }
        true
    }

    /// A message typed while watching a running subagent is for that
    /// subagent, see [`Self::queue_for_subagent`]. `Esc` follows the chat in front
    /// too: armed twice in a running subagent's chat it cancels that subagent
    /// alone. A chat without an input box, see [`Self::chat_accepts_input`],
    /// answers only the mode toggle, and Esc goes back to the main chat.
    ///
    /// While the agent in front works, `Esc` drops a selection and arms the
    /// cancel in the same press, for the reason [`Self::reserved_by_host`]
    /// gives: a plugin that keeps setting a selection must not be able to
    /// keep the user from stopping. Idle, it only drops the selection, so it
    /// never arms the rewind.
    ///
    /// {mode} is the one the key was pressed in. A fallback must not type in
    /// insert mode a key a plugin matched in normal mode.
    fn handle_chat_key(&mut self, key: KeyEvent, sight: Sight, mode: InputMode) {
        if !self.chat_accepts_input() {
            match key.code {
                KeyCode::Tab if !self.is_bash_input() => self.toggle_mode(),
                KeyCode::Esc => {
                    self.last_esc = None;
                    self.set_active_chat(MAIN_CHAT);
                }
                // A tab without an input box used to swallow typing, so the
                // keys go to the main chat instead.
                // Without an input box the mode always reads normal, so the
                // real one is read again once the main chat has focus.
                KeyCode::Char(_)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.last_esc = None;
                    self.set_active_chat(MAIN_CHAT);
                    let mode = self.sync_input_mode();
                    self.handle_chat_key(key, sight, mode);
                }
                _ => {}
            }
            return;
        }
        if key::EDIT_INPUT.matches(key) {
            return self.run_builtin(BuiltinAction::EditInput);
        }
        if key::MODEL_PICKER.matches(key) {
            return self.run_builtin(BuiltinAction::ModelPicker);
        }
        if key::UNDO.matches(key) {
            if mode == InputMode::Insert && self.input_box.undo() {
                self.input_changed(InputWriter::Anyone);
            }
            return;
        }
        if is_ctrl(&key) {
            if key::POP_QUEUE.matches(key) {
                self.run_builtin(BuiltinAction::PopQueue);
            } else if key::OPEN_EDITOR.matches(key) {
                self.run_builtin(BuiltinAction::PlanEditor);
            } else if key::SEARCH.matches(key) {
                self.run_builtin(BuiltinAction::Search);
            } else if key::FILE_PICKER.matches(key) {
                self.run_builtin(BuiltinAction::FilePicker);
            } else if key::PASTE.matches(key) && self.reads.paste.is_empty() {
                self.start_clipboard_paste();
            } else if let InputAction::Changed = self.input_box.handle_key(key, mode) {
                self.input_changed(InputWriter::Anyone);
            }
            return;
        }

        let working = self.active_chat_working();
        if working && key.code == KeyCode::Esc {
            self.input_box.buffer.deselect();
            return self.handle_esc(working);
        }
        match self.input_box.handle_key(key, mode) {
            InputAction::Submit if self.connects_again() => {
                self.quit_with(ExitRequest::Redial(None));
            }
            InputAction::Submit => {
                if let Err(refusal) = self.send_input(self.input_sending(), sight, None) {
                    self.flash(refusal);
                }
            }
            InputAction::Changed => self.input_changed(InputWriter::Anyone),
            InputAction::Passthrough(key) => {
                if key.code != KeyCode::Esc {
                    self.last_esc = None;
                }
                match key.code {
                    KeyCode::Up if working => self.active_chat().scroll(1),
                    KeyCode::Down if working => self.active_chat().scroll(-1),
                    KeyCode::Tab if !self.is_bash_input() => self.toggle_mode(),
                    KeyCode::Esc => self.handle_esc(working),
                    _ => {}
                }
            }
            InputAction::ContinueLine | InputAction::None => {}
        }
    }

    fn handle_esc(&mut self, working: bool) {
        let in_subagent = !self.is_main_chat();
        let armed = self
            .last_esc
            .take()
            .is_some_and(|t| t.elapsed() < self.status_bar.flash_duration);
        if armed {
            if in_subagent {
                self.handle_subagent_cancel();
            } else if working {
                self.handle_cancel();
            } else {
                self.open_rewind_picker();
            }
            return;
        }
        self.last_esc = Some(Instant::now());
        let hint = if in_subagent || working {
            FLASH_CANCEL
        } else {
            FLASH_REWIND
        };
        // Esc never reaches background work, which a flash about stopping
        // would otherwise suggest.
        let running = self.running_background_tasks().count();
        let flash = if in_subagent || running == 0 {
            hint.to_owned()
        } else {
            let still = count_phrase(running, ESC_ONE_RUNNING, ESC_MANY_RUNNING_SUFFIX);
            format!("{hint} {still}")
        };
        self.status_bar.flash(flash);
    }

    /// A paste walks the steps of [`Self::handle_key`] as the `<Paste>` key.
    /// The host's prompts and pickers have no bindings, they just take the
    /// text. Every route gets `\n` line endings. A binding's `ev.text` is also
    /// cleaned the way the input cleans what lands in it, so a `<Paste>`
    /// handler counting offsets over it counts what inserting it adds, while
    /// a prompt, a picker or a plugin window's `recv` keeps its tabs.
    ///
    /// The owner of the keyboard, [`KeyboardOwner`], takes the paste as well,
    /// and one with no field for it drops it. The chat input and the bindings
    /// under a modal get none of its keys, so they get none of its pastes
    /// either.
    pub(super) fn route_text_paste(&mut self, text: &str, turn: &Turn) {
        let text = &normalize_line_endings(text);
        match self.keyboard_owner() {
            KeyboardOwner::Permission => self.permission_prompt.handle_paste(text),
            KeyboardOwner::HostForm => self.host_forms.handle_paste(text),
            KeyboardOwner::FocusedFloat | KeyboardOwner::FocusedSplit => {
                self.dispatch_focused_window(&Pressed::Paste(text.to_owned()), turn);
            }
            KeyboardOwner::Search => {
                self.search_modal.handle_paste(text);
                self.refresh_search_matches();
            }
            KeyboardOwner::Chat => {
                let pressed = Pressed::Paste(text.to_owned());
                if !self.dispatch_on_screen_windows(&pressed)
                    && !self.dispatch_binding(&pressed, turn)
                {
                    self.builtin_paste(text);
                }
            }
            owner => {
                if let Some(picker) = self.picker_mut(owner) {
                    picker.handle_paste(text);
                }
            }
        }
    }
}

/// Alt is kept, so Alt+Backspace still deletes a word.
pub(super) fn ctrl_h_to_backspace(mut key: KeyEvent) -> KeyEvent {
    if key.code == KeyCode::Char('h')
        && key.modifiers.difference(KeyModifiers::ALT) == KeyModifiers::CONTROL
    {
        key.code = KeyCode::Backspace;
        key.modifiers.remove(KeyModifiers::CONTROL);
    }
    key
}

fn sync_search_highlight(modal: &SearchModal, chat: &mut Chat) {
    let idx = modal.current_segment_index();
    if let Some(i) = idx {
        chat.scroll_to_segment(i);
    }
    chat.set_highlight_segment(idx);
}
