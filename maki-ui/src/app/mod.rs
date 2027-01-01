//! Elm-style `update(Msg) -> Vec<Action>`; side effects are dispatched by the caller.
//! Double-esc: first esc flashes a hint, second within `flash_duration` cancels/rewinds.

mod agent_events;
mod answers;
mod attention;
mod builtin;
mod calls;
mod commands;
mod held_keys;
pub(crate) mod host;
pub(crate) mod host_lists;
mod host_windows;
mod image_paste;
mod keyboard;
mod leave;
pub(crate) mod mention;
pub(crate) mod mode;
mod mouse;
pub(crate) mod next;
mod overlays;
mod plan_form;
pub(crate) mod plugin_calls;
mod plugin_input;
mod plugin_picker;
mod queue;
mod resync;
mod send;
pub(crate) mod session;
mod session_events;
pub(crate) mod session_state;
pub(crate) mod shell;
mod subagents;
pub(crate) mod tasks;
mod typeahead;
mod updates;
pub(crate) mod view;
mod work;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyEvent, MouseEvent};
use maki_config::UiConfig;
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{
    ChatItem, EventHandle, InputRule, InputRulesReader, KeymapReader, PLAN_FORM_SLOT_DEADLINE,
    PLAN_ROW_HANDLER_DEADLINE, WinView,
};
use maki_protocol::{
    AskId, CommandKey, Cursor, QueueItemId, SessionId, SessionView, ToolCallId, Waiting,
};
use maki_storage::StateDir;
use maki_storage::input_history::InputHistory;
use maki_storage::state_writer::StateWriter;
use ratatui::layout::Position;

use crate::agent::{TabQueue, Unanswered};
use crate::app::tasks::BackgroundMoves;
use crate::chat::Chat;
use crate::clipboard::ClipboardState;
use crate::components::alert_modal::AlertModal;
use crate::components::btw_modal::BtwModal;
use crate::components::command::CommandPalette;
use crate::components::file_picker::FilePickerModal;
use crate::components::help_modal::HelpModal;
use crate::components::host_forms::HostForms;
use crate::components::input::{InputBox, Placeholder};
use crate::components::keybindings::key;
use crate::components::list_picker::Picker;
use crate::components::login_picker::LoginPicker;
use crate::components::lua_float::FloatManager;
use crate::components::mcp_picker::McpPicker;
use crate::components::messages::RowAsk;
use crate::components::model_picker::ModelPicker;
use crate::components::pack_review::PackReview;
use crate::components::permission_prompt::PermissionPrompt;
use crate::components::permissions_picker::PermissionsPicker;
use crate::components::plan_form::PlanForm;
use crate::components::rewind_picker::{RewindEntry, RewindPicker};
use crate::components::scrollbar::{ScrollOwner, ScrollTarget};
use crate::components::search_modal::SearchModal;
use crate::components::status_bar::StatusBar;
use crate::components::theme_picker::ThemePicker;
use crate::components::usage_modal::UsageModal;
use crate::components::{Action, ExitRequest, Overlay, RetryInfo, Status, scrollbar};
use crate::repaint::{Cadence, Dirty, Watch};
use crate::selection::{SelectionState, SelectionZone, ZoneRegistry};
use crate::text_buffer::{RuleSet, Writers};
#[cfg(test)]
use maki_agent::Envelope;

pub(crate) use crate::agent::QueuedMessage;
#[cfg(test)]
pub(crate) use answers::NotTaken;
pub(crate) use attention::{Attention, Notification, RunNotificationState, SessionStatus};
pub use commands::ByUser;
#[cfg(test)]
pub(crate) use host::NOT_HERE_MSG;
pub(crate) use host::{Client, OwnHost};
pub(crate) use host_windows::clean;
pub(crate) use keyboard::HELD_KEYS_DROPPED;
pub(crate) use leave::{ALREADY_TRUSTED_MSG, NOTHING_TO_TRUST_MSG, trusted_words};
pub(crate) use mode::Mode;
pub(crate) use queue::MessageQueue;
#[cfg(test)]
pub(crate) use work::CANCEL_MSG;

use host::{Link, PluginEnds};
use host_lists::HostLists;
use host_windows::HostWindows;
use image_paste::Reads;
use keyboard::KeyboardOwner;
use leave::ExitOnDone;
use next::Next;
use overlays::PICKERS;
use plan_form::{Implement, PlanAnswers};
use plugin_input::InputWriter;
use plugin_picker::PluginPicker;
use send::{EXIT_COMMAND, Sending};
use session_state::SessionState;
use shell::SentLine;
use typeahead::{InputAt, Sight, Turn, Typeahead};
use work::MISSING_TOOL_COMPLETION;

const MAIN_CHAT: usize = 0;
pub(crate) const AUTH_EXPIRED_MSG: &str =
    "Token expired. Run `maki auth login` in another terminal, then press Enter to retry.";
const FLASH_NO_PLAN: &str = "No plan file";
const FLASH_PLAN_ACTION_LOST: &str = "The plugin host never took that plan action";
const FLASH_PLAN_ACTION_FAILED: &str = "That plan action did not run";
const FLASH_PLAN_FORM_SLOW: &str = "The plugin host was slow, opened the built-in plan form";
/// What both plan waits add on top of the host's own budget. It covers the
/// request queue a `/reload` or a long tool call holds, plus the executor
/// getting round to the answer, neither of which the host's deadline starts
/// counting until it has dequeued the request.
const PLAN_FORM_QUEUE_SLACK_SECS: u64 = 10;
/// How long the form waits on the `ui.plan_form*` chains before it gives up
/// and opens the built-in one. Strictly longer than [`PLAN_FORM_SLOT_DEADLINE`],
/// the whole budget the host gives both chains, so this only ever fires for a
/// host that never answered at all: a legitimate answer that used every second
/// it was allowed still beats it, and the user never sees
/// [`FLASH_PLAN_FORM_SLOW`] for a layer that behaved.
const PLAN_FORM_ANSWER_WAIT: Duration =
    Duration::from_secs(PLAN_FORM_SLOT_DEADLINE.as_secs() + PLAN_FORM_QUEUE_SLACK_SECS);
/// The same bound for a picked row's handler, derived the same way from
/// [`PLAN_ROW_HANDLER_DEADLINE`], the whole budget the host gives one. It
/// covers a pick that never reached the host, since the host cuts a parked
/// handler off itself, and a handler that spent every second it was allowed
/// still beats it.
const PLAN_ACTION_ANSWER_WAIT: Duration =
    Duration::from_secs(PLAN_ROW_HANDLER_DEADLINE.as_secs() + PLAN_FORM_QUEUE_SLACK_SECS);
pub(crate) const HELD_KEYS_ABANDONED: &str = "Dropped keys typed behind a plugin.";
const IMPLEMENT_MSG_PREFIX: &str = "Implement the plan";
const IMPLEMENT_PARALLEL_HINT: &str = "Use batch+task to parallelize, assign each subagent a separate module and restrict its tests to that module to avoid interference.";

/// Depth budget for `maki.api.run_command` chains. Aliases nest a level or two
/// in practice; the cap only exists so a command aliasing itself reports an
/// error instead of ping-ponging with the Lua thread forever.
pub(crate) const MAX_COMMAND_DEPTH: u8 = 8;
pub(crate) const COMMAND_DEPTH_MSG: &str = "slash command nested too deeply (alias cycle?)";

pub enum Msg {
    Key(KeyEvent),
    Paste(String),
    Mouse(MouseEvent),
    Scroll {
        column: u16,
        row: u16,
        delta: i32,
    },
    #[cfg(test)]
    Agent(Box<Envelope>),
}

/// A rewind the tab asked for.
pub(super) struct PendingRewind {
    entry: RewindEntry,
    /// Where the host cuts.
    cursor: Cursor,
    /// The calls that go with the cut. Those of the transcript as the user asked,
    /// and what the fold had to drop since.
    cut: HashSet<String>,
    /// The command that asks for it.
    key: CommandKey,
    /// The host took that command.
    is_taken: bool,
    /// A rebuilt catch-up came since, which may have swallowed the host's word of
    /// the cut.
    is_resynced: bool,
    /// What the tab had sent that was on screen as the user asked. It goes with the cut.
    on_screen: Vec<QueueItemId>,
}

/// A drag that started on a thumb: what it scrolls and how many rows below the
/// thumb's top the pointer grabbed it.
pub(super) struct ScrollDrag {
    pub(super) owner: ScrollOwner,
    pub(super) grab: u16,
}

pub struct App {
    pub(super) chats: Vec<Chat>,
    pub(super) active_chat: usize,
    pub(super) chat_index: HashMap<String, usize>,
    /// Cancel marks a task finished while its agent is still shutting down,
    /// so the user can delete it before its last events arrive. Those events
    /// would bring it back, so we drop them.
    pub(super) deleted_tasks: HashSet<String>,
    pub(crate) input_box: InputBox,
    pub(crate) command_palette: CommandPalette,
    pub(super) theme_picker: ThemePicker,
    pub(super) model_picker: ModelPicker,
    pub(super) login_picker: LoginPicker,
    pub(super) mcp_picker: McpPicker,
    pub(super) rewind_picker: RewindPicker,
    /// The rewind the host has yet to confirm or refuse, see
    /// [`Self::rewind_to`].
    pub(super) pending_rewind: Option<PendingRewind>,
    /// The prompt that the last rewind put into the box. The next one takes it out again if the
    /// user left it as it was.
    pub(super) rewound_prompt: String,
    pub(super) alert_modal: AlertModal,
    pub(super) help_modal: HelpModal,
    pub(super) usage_modal: UsageModal,
    pub(super) btw_modal: BtwModal,
    pub(super) float_mgr: FloatManager,
    /// Whose windows those of `float_mgr` are, on the host of the session.
    host_windows: HostWindows,
    pub(super) plugin_picker: PluginPicker,
    pub(super) search_modal: SearchModal,
    pub(super) file_picker: FilePickerModal,
    lists: HostLists,
    pub(super) pack_review: PackReview,
    pub(super) permission_prompt: PermissionPrompt,
    /// The other asks of a session on another host.
    pub(super) host_forms: HostForms,
    /// The host asks the tab answered, until they resolve, so an answer that
    /// lost the race is told, see [`Self::follow_asks`].
    answered_asks: HashSet<AskId>,
    pub(super) permissions_picker: PermissionsPicker,
    pub(super) plan_form: PlanForm,
    pub(super) status_bar: StatusBar,
    pub status: Status,
    pub(crate) state: session_state::SessionState,
    pub exit_request: ExitRequest,
    exit_on_done: Option<ExitOnDone>,
    /// The overall budget of the background wait, armed by the first held
    /// exit and never reset, not even by [`Self::clear_exit_request`].
    background_deadline: Option<Instant>,
    pub(crate) queue: MessageQueue,
    /// What the user has yet to hear of the last run.
    pub(crate) notifications: RunNotificationState,
    recoverable_queue: Vec<Waiting>,
    /// Bumped whenever the host opens a prompt, see [`Self::open_prompt`].
    /// The plugin windows that need input count their own, see
    /// [`Self::prompts`].
    prompts_opened: u64,
    pub(super) retry_info: Option<RetryInfo>,
    pub(super) zones: ZoneRegistry,
    pub(super) selection_state: Option<SelectionState>,
    pub(super) scroll_targets: Vec<ScrollTarget>,
    pub(super) scrollbar_drag: Option<ScrollDrag>,
    pub(super) clipboard: ClipboardState,
    pub(super) last_esc: Option<Instant>,
    /// The last key was a `Ctrl+C` that copied, see [`Self::handle_ctrl`].
    quit_copied: bool,
    pub(super) last_quit: Option<Instant>,
    /// Background tasks running in the other open sessions, which a quit
    /// ends too. Only the event loop sees every session, so it keeps this.
    pub(crate) background_elsewhere: usize,
    pub(super) background_moves: BackgroundMoves,
    /// The session as its host tells it, see [`Self::follow`].
    pub(super) view: SessionView,
    /// The session is in a run the tab stopped following, or between that and
    /// the next.
    root_cut: bool,
    /// Somebody deleted the session.
    is_deleted: bool,
    /// What stands in for the host in a test that has none.
    #[cfg(test)]
    pub(crate) alone: Option<tests::alone::Alone>,

    pub(crate) storage: StateDir,
    reads: Reads,
    link: Link,
    /// Only if the host of the session is in this process, see [`Self::meets`].
    pub(crate) own_host: Option<Arc<OwnHost>>,
    /// `Some` while the host opens the session this tab goes to.
    next: Option<Next>,
    /// The next session starts with the plan of this one.
    first: Option<Implement>,
    state_writer: StateWriter,
    sent_lines: Vec<SentLine>,
    pub(crate) ui_config: UiConfig,
    pub(crate) lua_event_handle: EventHandle,
    /// The input Lua was last told about. A fast typist would otherwise wake
    /// every handler once per keystroke. A caret or a selection that moved on
    /// its own is reported once, and a frame that moved nothing is silent.
    /// The version stands in for the text, so an idle tick never compares
    /// the whole value.
    announced_input: InputAt,
    input_writer: InputWriter,
    /// Whether this frame's tick already fired `InputChanged`, so the focus
    /// announcement drained below it does not repeat that value. A tab that
    /// did not tick clears it too ([`Self::tick_background`]): whatever it
    /// holds was last announced in an earlier frame.
    input_fired_this_frame: bool,
    pub(super) keymap_reader: KeymapReader,
    pub(super) input_rules_reader: InputRulesReader,
    input_rules: Watch<Vec<InputRule>>,
    pub(super) plan_answers: PlanAnswers,
    /// The plan as this transcript shows it, by its file. Drawn once more the same text would
    /// only print it twice and wake plugins for nothing.
    shown_plan: Option<(PathBuf, String)>,
    /// What the event loop has to do, see [`Self::take_actions`]. It also looks itself after each
    /// tick, as the handler of a plan row answers long after the key that started it.
    pub(super) actions: Vec<Action>,
    typeahead: Typeahead,
}

impl App {
    pub(crate) fn new(
        state: SessionState,
        client: Client,
        queue: TabQueue,
        history: InputHistory,
        unanswered: Arc<Unanswered>,
    ) -> Self {
        let Client {
            storage,
            state_writer,
            ui_config,
            picker_memory,
            host,
            link,
            own_host,
            ..
        } = client;
        let plugins = own_host.as_deref().map(|own| own.plugins.clone());
        let PluginEnds {
            commands,
            keymaps: keymap_reader,
            input_rules: input_rules_reader,
            events: lua_event_handle,
        } = plugins.unwrap_or_else(PluginEnds::none);
        scrollbar::set_enabled(ui_config.scrollbar);
        let typewriter = ui_config.typewriter_ms_per_char;
        let flash = ui_config.flash_duration();
        let mut input_box = InputBox::new(history, ui_config.max_input_lines);
        let input_rules = input_rules_reader.load_full();
        input_box
            .buffer
            .set_rules(RuleSet::with_plugins(&input_rules));
        Self {
            chats: vec![Chat::new(None, "Main".into(), ui_config.clone())],
            active_chat: 0,
            chat_index: HashMap::new(),
            deleted_tasks: HashSet::new(),
            input_box,
            command_palette: CommandPalette::new(commands),
            theme_picker: ThemePicker::new(),
            model_picker: ModelPicker::new().sharing(picker_memory),
            login_picker: LoginPicker::new(),
            mcp_picker: McpPicker::new(),
            rewind_picker: RewindPicker::new(),
            pending_rewind: None,
            rewound_prompt: String::new(),
            alert_modal: AlertModal::new(),
            help_modal: HelpModal::new(),
            usage_modal: UsageModal::new(),
            btw_modal: BtwModal::new(typewriter, ui_config.thinking_lines),
            float_mgr: FloatManager::new(),
            host_windows: HostWindows::default(),
            plugin_picker: PluginPicker::default(),
            search_modal: SearchModal::new(),
            file_picker: FilePickerModal::new(),
            lists: HostLists::default(),
            pack_review: PackReview::new(),
            permission_prompt: PermissionPrompt::new(),
            host_forms: HostForms::default(),
            answered_asks: HashSet::new(),
            permissions_picker: PermissionsPicker::new(),
            plan_form: PlanForm::new(),
            status_bar: StatusBar::new(flash),
            status: Status::Idle,
            state,
            exit_request: ExitRequest::None,
            exit_on_done: None,
            background_deadline: None,
            queue: MessageQueue::new(queue),
            notifications: RunNotificationState::default(),
            recoverable_queue: Vec::new(),
            prompts_opened: 0,
            retry_info: None,
            zones: ZoneRegistry::new(),
            selection_state: None,
            scroll_targets: Vec::new(),
            scrollbar_drag: None,
            clipboard: ClipboardState::new(),
            last_esc: None,
            quit_copied: false,
            last_quit: None,
            background_elsewhere: 0,
            background_moves: BackgroundMoves::default(),
            view: SessionView::default(),
            root_cut: false,
            is_deleted: false,
            #[cfg(test)]
            alone: None,
            storage,
            reads: Reads::default(),
            link: Link::new(host, link, unanswered),
            own_host,
            next: None,
            first: None,
            state_writer,
            sent_lines: Vec::new(),
            ui_config,
            lua_event_handle,
            announced_input: InputAt::default(),
            input_writer: InputWriter::Untouched,
            input_fired_this_frame: false,
            keymap_reader,
            input_rules: Watch::seeded(input_rules),
            input_rules_reader,
            plan_answers: PlanAnswers::default(),
            shown_plan: None,
            actions: Vec::new(),
            typeahead: Typeahead::default(),
        }
    }

    pub(crate) fn main_chat(&mut self) -> &mut Chat {
        &mut self.chats[MAIN_CHAT]
    }

    fn is_main_chat(&self) -> bool {
        self.active_chat == MAIN_CHAT
    }

    /// Whether the chat in front shows the input box. A running subagent's
    /// chat does, so a message can be queued for that subagent while it is
    /// watched. A finished one, or a task with no inbox like a moved `bash`,
    /// is a transcript, so it does not: Esc leaves it and `/tasks` stops it.
    pub(super) fn chat_accepts_input(&self) -> bool {
        self.is_main_chat() || self.chats[self.active_chat].takes_messages()
    }

    pub(super) fn input_placeholder(&self) -> Placeholder {
        if !self.is_main_chat() {
            return Placeholder::SubagentQueue;
        }
        if self.status == Status::Streaming {
            return Placeholder::Queue;
        }
        let waiting_on = self.awaited_tasks();
        if waiting_on > 0 {
            Placeholder::Background(waiting_on)
        } else if !self.has_content() {
            Placeholder::Suggestion
        } else {
            Placeholder::Blank
        }
    }

    /// One input box serves every chat, so the draft in it moves to the chat
    /// being left and the new chat's draft comes back. Without this, `Enter`
    /// in a subagent's chat would send a message typed for the main agent.
    pub(super) fn set_active_chat(&mut self, idx: usize) {
        if idx == self.active_chat {
            return;
        }
        self.close_popup();
        let draft = mem::take(&mut self.chats[idx].draft);
        self.chats[self.active_chat].draft = self.input_box.swap_draft(draft);
        self.active_chat = idx;
    }

    /// The session's draft is the main agent's, which the box only holds while
    /// the main chat is in front. Its writers come from the same place.
    pub(super) fn main_draft(&self) -> (String, &Writers) {
        if self.is_main_chat() {
            (self.input_box.draft_text(), self.input_box.draft_writers())
        } else {
            let draft = &self.chats[MAIN_CHAT].draft;
            (draft.text.clone(), draft.writers())
        }
    }

    fn plan_form_open(&self) -> bool {
        self.plan_toggle_ready() && self.plan_form.is_visible()
    }

    /// A question takes its place until it is answered.
    fn plan_form_active(&self) -> bool {
        self.is_main_chat() && self.plan_form_open() && !self.host_forms.is_open()
    }

    /// What the event loop has to do about all that happened since the last time it asked.
    /// Everything it calls for a key, a word of the host or a plugin ends with this.
    pub(crate) fn take_actions(&mut self) -> Vec<Action> {
        mem::take(&mut self.actions)
    }

    pub(crate) fn flash(&mut self, msg: String) {
        self.status_bar.flash(msg);
    }

    /// For a warning the user did not ask for, so a run that produced several
    /// shows all of them rather than whichever was reported last.
    pub(crate) fn queue_flash(&mut self, msg: String) {
        self.status_bar.queue_flash(msg);
    }

    pub(crate) fn handle_chat_item(&mut self, item: &ChatItem) {
        self.main_chat().apply_chat_item(item);
    }

    pub(crate) fn fire_session_event(&self, event: HostEvent<'_>) {
        self.lua_event_handle.fire(Some(&self.state.id), event);
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.is_deleted
    }

    pub fn tick_error_expiry(&mut self) -> Dirty {
        if !self.status.is_error_expired() {
            return Dirty::NO;
        }
        self.status = Status::Idle;
        Dirty::YES
    }

    fn active_chat(&mut self) -> &mut Chat {
        &mut self.chats[self.active_chat]
    }

    pub(crate) fn win_view(&self) -> WinView {
        self.chats[self.active_chat].win_view()
    }

    pub(crate) fn scroll_to_row(&mut self, doc_row: u32) {
        self.active_chat().scroll_to_row(doc_row);
    }

    fn clear_selection_unless_pending_copy(&mut self) {
        if !self
            .selection_state
            .as_ref()
            .is_some_and(|s| s.is_pending_copy())
        {
            self.selection_state = None;
        }
    }

    /// Dropping the keys waiting behind a handler is the first thing `Ctrl+C`
    /// does. When keys were dropped, that press does nothing else, since the
    /// input it would clear is not what the user typed yet, and the next one
    /// acts as usual.
    pub fn update(&mut self, msg: Msg) -> Vec<Action> {
        self.receive(msg);
        self.take_actions()
    }

    fn receive(&mut self, msg: Msg) {
        if let Msg::Key(key) = msg
            && key::QUIT.matches(key)
            && self.typeahead.abandon()
        {
            self.flash(HELD_KEYS_ABANDONED.to_owned());
        } else if let Some((msg, sight, turn)) = self.typeahead.defer(msg) {
            self.handle_msg(msg, sight, &turn);
        }
    }

    fn handle_msg(&mut self, msg: Msg, sight: Sight, turn: &Turn) {
        match msg {
            Msg::Key(key) => self.handle_key(key, sight, turn),
            Msg::Paste(text) => {
                if text.is_empty() {
                    if self.input_focused() && self.reads.paste.is_empty() {
                        self.start_clipboard_paste();
                    }
                } else if !self.keeps_from_prompt(self.keyboard_owner(), sight) {
                    self.route_text_paste(&text, turn);
                }
            }
            Msg::Mouse(event) => self.handle_mouse(event),
            Msg::Scroll { column, row, delta } => self.handle_scroll(column, row, delta),
            #[cfg(test)]
            Msg::Agent(envelope) => self.hear(*envelope),
        }
    }

    fn scroll_at(&mut self, column: u16, row: u16, delta: i32) -> Option<SelectionZone> {
        if self.btw_modal.is_open() {
            self.btw_modal.scroll(delta);
            return None;
        }
        if self.help_modal.is_open() {
            self.help_modal.scroll(delta);
            return None;
        }
        if self.usage_modal.is_open() {
            self.usage_modal.scroll(delta);
            return None;
        }
        if self.search_modal.is_open() {
            self.search_modal.scroll(delta);
            return None;
        }
        if self.scroll_surface_at(Position::new(column, row), delta) {
            return None;
        }
        let zone = self.zone_at(row, column)?.zone;
        self.scroll_zone(zone, delta);
        Some(zone)
    }

    /// A float or picker under {pos} takes the scroll, so it does not leak to
    /// the zone behind it.
    fn scroll_surface_at(&mut self, pos: Position, delta: i32) -> bool {
        if self.plugin_picker.is_open() {
            self.plugin_picker.scroll_at(pos, delta);
            return true;
        }
        if self.float_mgr.is_open() && self.float_mgr.contains(pos) {
            self.float_mgr.scroll(delta);
            return true;
        }
        for owner in PICKERS {
            if let Some(picker) = self.picker_mut(owner).filter(|picker| picker.is_open()) {
                picker.scroll_at(pos, delta);
                return true;
            }
        }
        if self.host_forms.contains(pos) {
            self.host_forms.scroll(delta);
            return true;
        }
        false
    }

    /// Every poller that feeds the screen, in one place and never in `view`;
    /// see [`crate::repaint`] for why.
    pub fn tick(&mut self) -> Dirty {
        self.ask_for_rows();
        // `|` never short-circuits: every poller must run on every tick.
        #[cfg(test)]
        let projected = self.tick_projection();
        #[cfg(not(test))]
        let projected = Dirty::NO;
        // The held keys stop at an action, so they go ahead of the files, which ask for one.
        projected
            | self.float_mgr.tick()
            | self.tick_typeahead()
            | self.tick_files()
            | self.tick_host_windows()
            | self.tick_edge_scroll()
            | self.tick_error_expiry()
            | self.poll_paste()
            | self.poll_mouse_paste()
            | self.status_bar.clear_expired_hint()
            | self.model_picker.refresh()
            | self.poll_input_rules()
            | Dirty::from(self.input_box.poll_decor())
            | self.tick_plan()
            | self.tick_input_changed()
            | self.tick_files()
            | self.file_picker.tick()
            | self.tick_background_moves()
            | Dirty::any(self.chats.iter_mut().map(Chat::tick))
    }

    /// What a tab nobody is looking at still owes the frame. Its plan form has
    /// to drain, or a draft in a background tab would
    /// sit unanswered until the user focused it. So do the replies to a
    /// Ctrl+B pressed just before the user switched away. Nothing it holds
    /// was announced this frame, because it never diffed its input, so the
    /// announcement has to speak when this tab takes focus. It holds no keys:
    /// those left with the focus, see [`Self::hand_typeahead_to`].
    pub fn tick_background(&mut self) {
        self.input_fired_this_frame = false;
        let _ = self.float_mgr.tick();
        let _ = self.tick_host_windows();
        let _ = self.tick_plan();
        let _ = self.poll_input_rules();
        let _ = self.input_box.poll_decor();
        let _ = self.tick_background_moves();
    }

    /// What moves with the clock alone; changes that come from arriving data
    /// are reported by [`Self::tick`] instead. Overlays answer as a group, so
    /// giving one a [`KeyboardOwner`] is enough.
    pub fn cadence(&self) -> Cadence {
        Cadence::any([
            Cadence::any(self.overlays().map(Overlay::cadence)),
            self.status_bar.cadence(&self.status_motion()),
            self.selection_state
                .as_ref()
                .map_or(Cadence::IDLE, SelectionState::cadence),
            // Only the chat on screen draws motion. The rest only take data,
            // which `tick` polls in every chat.
            self.chats[self.active_chat].cadence(),
            // A Ctrl+B reply wakes nothing, so the loop polls until it is in.
            Cadence::when(!self.background_moves.pending.is_empty(), Cadence::PENDING),
            Cadence::when(self.lists.is_pending(), Cadence::PENDING),
        ])
    }

    fn new_chat(&self, id: Option<&str>, name: String) -> Chat {
        Chat::new(id, name, self.ui_config.clone())
    }

    /// Has the host draw the rows of finished calls that came into view or were clicked.
    pub(super) fn ask_for_rows(&mut self) {
        for idx in 0..self.chats.len() {
            for RowAsk { call, click } in self.chats[idx].take_row_asks() {
                let child = self.maker_of(idx, &call);
                self.queue.tab.draw_call(ToolCallId(call), child, click);
            }
        }
    }

    /// The subagent whose `call` chat `idx` shows. The tab of a moved call opens with a call of
    /// another thread than its own.
    fn maker_of(&self, idx: usize, call: &str) -> Option<SessionId> {
        let chat = &self.chats[idx];
        let task = chat.task_id()?;
        match **task == *call {
            true => chat.called_in.clone(),
            false => self.child_of(task),
        }
    }
}
