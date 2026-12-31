//! Elm-style `update(Msg) -> Vec<Action>`; side effects are dispatched by the caller.
//! Double-esc: first esc flashes a hint, second within `flash_duration` cancels/rewinds.
//! `run_id` invalidates in-flight agent events. It bumps in exactly four
//! places, one per transition: `start_run`, `handle_cancel`, `rewound`
//! and `TabSession::attach`. `enter_run` catches up with a run sent behind a
//! rewind. Everything else only reads it.

mod agent_events;
#[cfg(test)]
mod alone;
mod btw;
mod commands;
pub(crate) mod elsewhere;
mod float_feed;
mod host_lists;
mod host_windows;
mod image_paste;
pub(crate) mod mode;
mod mouse;
mod plan_form;
mod queue;
mod session;
mod session_events;
pub(crate) mod session_state;
pub(crate) mod shell;
mod task_list;
pub(crate) mod tasks;
#[cfg(test)]
pub(crate) mod tests;
mod typeahead;
pub(crate) mod view;

use std::collections::{HashMap, HashSet};
use std::env;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

use crate::AppSession;
use crate::agent::shared_queue::mint_key;
use crate::app::tasks::{BackgroundMoves, TaskOutcome, TaskStatus, count_phrase};
use crate::chat::Chat;
use crate::chat::{CANCELLED_TEXT, ERROR_TEXT};
use crate::clipboard::ClipboardState;
use crate::components::alert_modal::AlertModal;
use crate::components::btw_modal::{BtwEvent, BtwModal};
use crate::components::command::{CommandAction, CommandPalette, PluginAccess, SUBMITS_PROMPT};
use crate::components::file_picker::{FilePickerModal, FilePickerModalAction};
use crate::components::help_modal::HelpModal;
use crate::components::host_forms::HostForms;
use crate::components::input::{InputAction, InputBox, Placeholder, Submission, sent_text};
use crate::components::keybindings::key;
use crate::components::list_picker::ListPicker;
use crate::components::login_picker::{LoginPicker, LoginPickerAction};
use crate::components::lua_float::FloatManager;
use crate::components::mcp_picker::{McpPicker, McpPickerAction};
use crate::components::messages::RowAsk;
use crate::components::model_picker::{ModelPicker, ModelPickerAction, PickerMemory};
use crate::components::pack_review::{PackReview, PackReviewAction};
use crate::components::permission_prompt::{AnsweredRequest, PermissionPrompt};
use crate::components::permissions_picker::PermissionsPicker;
use crate::components::plan_form::{PlanForm, PlanFormAction};
use crate::components::rewind_picker::{RewindEntry, RewindPicker, RewindPickerAction};
use crate::components::scrollbar::{self, ScrollOwner, ScrollTarget};
use crate::components::search_modal::{SearchAction, SearchModal};
use crate::components::session_picker::SessionPicker;
use crate::components::status_bar::{Motion, StatusBar};
use crate::components::theme_picker::{ThemePicker, ThemePickerAction};
use crate::components::usage_modal::UsageModal;
use crate::components::{
    Action, DisplayMessage, DisplayRole, ExitRequest, Overlay, Reach, RetryInfo, Status, is_ctrl,
};
use crate::repaint::{Cadence, Dirty, Watch};
use crate::selection::{SelectionState, SelectionZone, ZoneRegistry};
use crate::terminal::ctrl_h_is_backspace;
use crate::text_buffer::{RuleSet, TextBuffer, Writers, normalize_line_endings, sanitize};
use arc_swap::ArcSwapOption;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use maki_agent::permissions::PermissionManager;
#[cfg(test)]
use maki_agent::{AgentEvent, Envelope};
use maki_agent::{McpConfigErrors, McpSnapshotReader, SessionMailbox, SharedBuf, SharedMessages};
use maki_config::UiConfig;
use maki_config::project::{self, GatedFile, TrustState};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{
    BuiltinAction, ChatItem, EventHandle, HintReader, HintSnapshot, InputDecorate, InputEdit,
    InputMarks, InputMode, InputRule, InputRulesReader, InputSnapshot, InputSubmit, Key,
    KeymapReader, LuaCommandReader, PLAN_FORM_SLOT_DEADLINE, PLAN_ROW_HANDLER_DEADLINE, Permission,
    PluginReach, WinView, is_reserved,
};
use maki_protocol::{
    AskAnswer, AskId, BtwId, CommandKey, ConfigChange, Cursor, SessionId, SessionView, ShellId,
    ToolCallId,
};
use maki_providers::models_cache::ModelList;
use maki_providers::{ContentBlock, EMPTY_RESPONSE_MARKER, Message, Model, ThinkingConfig};
use maki_server::PluginFeed;
use maki_storage::StateDir;
use maki_storage::input_history::InputHistory;
use maki_storage::model::{persist_expanded_providers, persist_thinking};
use maki_storage::sessions::StoredThinking;

use crate::storage_writer::{Recorder, StorageWriter, Waiting};
use ratatui::layout::{Position, Rect};
use strum::{EnumIter, IntoEnumIterator};
use tokio::sync::oneshot;

pub(crate) use crate::agent::QueuedMessage;
#[cfg(test)]
use agent_events::TabProjection;
pub(crate) use elsewhere::Client;
use elsewhere::Elsewhere;
pub(crate) use elsewhere::NOT_HERE_MSG;
use host_windows::HostWindows;
use image_paste::PastedContent;
#[cfg(test)]
use image_paste::READING_CLIPBOARD_MSG;
pub(crate) use mode::{Mode, PlanState};
#[cfg(test)]
use mouse::EDGE_SCROLL_LINES;
#[cfg(test)]
use plan_form::PlanAction;
use plan_form::PlanAnswers;
pub(crate) use queue::{MessageQueue, SubmitOutcome};
pub(crate) use session::session_has_content;
use session_state::SessionState;
use shell::{SentLine, ShellPrefix, typed_as};
use task_list::TaskRow;
use typeahead::{Hold, InputAt, KeyboardFocus, Pressed, Prompts, Sight, Turn, Typeahead};

const CANCEL_MSG: &str = "Cancelled.";
const MAIN_CHAT: usize = 0;
const EXIT_WORD: &str = "exit";
const EXIT_COMMAND: &str = "/exit";
const FLASH_CANCEL: &str = "Press esc again to stop...";
const FLASH_REWIND: &str = "Press esc again to rewind...";
// Short, because the flash shares the status bar with the model and cost.
const ESC_ONE_RUNNING: &str = "1 task in background";
const ESC_MANY_RUNNING_SUFFIX: &str = " tasks in background";
const QUIT_ONE_RUNNING: &str = "1 background task stops if you quit again";
const QUIT_MANY_RUNNING_SUFFIX: &str = " background tasks stop if you quit again";
const RELOAD_ONE_RUNNING: &str = "1 background task would stop. /reload! reloads anyway";
const RELOAD_MANY_RUNNING_SUFFIX: &str = " background tasks would stop. /reload! reloads anyway";
const NEW_ONE_RUNNING: &str = "1 background task would stop. /new! starts anyway";
const NEW_MANY_RUNNING_SUFFIX: &str = " background tasks would stop. /new! starts anyway";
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
const FAST_UNSUPPORTED_MSG: &str = "Fast mode needs Anthropic Opus 4.6+ with an API key, or an eligible Codex model with a ChatGPT subscription";
const THINKING_UNSUPPORTED_MSG: &str = "Thinking requires a model that supports it";
const FAST_ON_MSG: &str = "Fast mode: on";
const FAST_PENDING_MSG: &str = "Fast mode: pending model discovery";
const FAST_OFF_MSG: &str = "Fast mode: off";
const WORKFLOW_ON_MSG: &str = "Workflow mode: on";
const WORKFLOW_OFF_MSG: &str = "Workflow mode: off";
const YOLO_ON_MSG: &str = "YOLO mode enabled";
const YOLO_OFF_MSG: &str = "YOLO mode disabled";
const BTW_USAGE_MSG: &str = "Usage: /btw <question>";
const AGENT_BUSY_MSG: &str = "Agent is busy, try again later";
const SHELL_CD_REFUSED_MSG: &str = "Only /cd can change the working directory";
const UNKNOWN_COMMAND_PREFIX: &str = "Unknown command:";
pub(crate) const NOTHING_TO_TRUST_MSG: &str = "nothing to trust in this folder";
pub(crate) const ALREADY_TRUSTED_MSG: &str = "this folder is already trusted";
pub(crate) const TRUSTED_VACANT_MSG: &str =
    "Trusted this folder, project answers are saved from now on";
const TRUSTED_PREFIX: &str = "Trusted this folder: ";
const PACK_CHANGES_DECLINED: &str = "Package changes declined";
pub(crate) const HELD_KEYS_DROPPED: &str =
    "Dropped the keys typed before a prompt opened, so they could not answer it";
const INPUT_CHANGED_UNSENT: &str = "The input changed while you typed. Press Enter to send.";
pub(crate) const HELD_KEYS_ABANDONED: &str = "Dropped keys typed behind a plugin.";
const IMPLEMENT_MSG_PREFIX: &str = "Implement the plan";
const IMPLEMENT_PARALLEL_HINT: &str = "Use batch+task to parallelize, assign each subagent a separate module and restrict its tests to that module to avoid interference.";

const MISSING_TOOL_COMPLETION: &str = "Tool did not report completion before the turn ended";
const NOTIFICATION_PREVIEW_CHARS: usize = 200;

/// Depth budget for `maki.api.run_command` chains. Aliases nest a level or two
/// in practice; the cap only exists so a command aliasing itself reports an
/// error instead of ping-ponging with the Lua thread forever.
pub(crate) const MAX_COMMAND_DEPTH: u8 = 8;
pub(crate) const COMMAND_DEPTH_MSG: &str = "slash command nested too deeply (alias cycle?)";

pub(crate) const INPUT_NOT_LIVE_ERR: &str =
    "the chat input is not on screen, so it cannot be edited";
pub(crate) const STALE_VERSION_ERR: &str = "input changed since version";
const SUBMIT_NOT_LIVE_ERR: &str =
    "Enter would not reach the chat input right now, so it cannot be sent";
const NOTHING_TO_SEND_ERR: &str = "the chat input is empty, so there is nothing to send";
const NO_COMMAND_MATCHED_ERR: &str =
    "the command palette is open but matches no command, so nothing was sent";
pub(crate) const SEND_MESSAGE: &str = "sending a chat message";
pub(crate) const RUN_SHELL_LINE: &str = "running a shell line";
const RUNS_SHELL: PluginAccess = PluginAccess::Needs(&[Permission::Run]);
pub(crate) const WRITTEN_COMMAND: &str = "command";
pub(crate) const WRITTEN_SHELL_LINE: &str = "shell line";
pub(crate) const WRITTEN_EXIT: &str = "exit line";
pub(crate) const WRITTEN_MESSAGE: &str = "message";
pub(crate) const TYPE_IT_YOURSELF: &str = "retype it yourself in a fresh input";
/// A writer whose name was lost, like that of a draft read back from disk.
pub(crate) const UNKNOWN_WRITER: &str = "a plugin";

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
enum KeyboardOwner {
    /// Drawn above everything else, so it answers keys before anything else.
    Alert,
    /// A focused floating Lua window, drawn under only [`Self::Alert`], so it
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
    SessionPicker,
    TaskPicker,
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

/// For a typed key `Swallowed` and `Handled` mean the same thing, the key is
/// used up. A plugin's submit has to tell them apart, because a swallowed
/// Enter ran nothing and sent nothing.
enum PaletteKey {
    Passthrough,
    Swallowed,
    Handled(Vec<Action>),
    /// Enter would run a command a sender may not, and left it in the input.
    Refused(String),
}

/// What Enter does with the input once the command palette passed it on.
/// The send, the check a plugin's send passes first and the check on the
/// plugins that wrote the text all read it here, so they cannot disagree.
enum Sending {
    /// Retries the turn a login cut short, whatever the input holds.
    AuthRetry,
    Nothing,
    /// `exit`, which quits like `/exit`.
    Exit,
    Shell(ShellPrefix),
    Message,
}

impl Sending {
    /// What Enter sends {text} as, once the command palette passed it on
    /// and no login retry waits.
    fn of(text: &str, has_images: bool) -> Self {
        if text.is_empty() && !has_images {
            return Self::Nothing;
        }
        if text.trim() == EXIT_WORD {
            return Self::Exit;
        }
        if let Some(prefix) = shell::parse_shell_prefix(text) {
            return Self::Shell(prefix);
        }
        Self::Message
    }

    /// A plugin needs what the direct way needs: `exit` what `/exit` needs,
    /// a shell line `run` since it starts a process, and a message what a
    /// turn needs, even one that waits in the queue first.
    fn refusal(&self, caller: &PluginReach, palette: &CommandPalette) -> Option<String> {
        match self {
            Self::Nothing => None,
            Self::Exit => palette.resolve_for_plugin(EXIT_COMMAND, caller).err(),
            Self::Shell(_) => RUNS_SHELL.refusal(RUN_SHELL_LINE, caller),
            Self::AuthRetry | Self::Message => SUBMITS_PROMPT.refusal(SEND_MESSAGE, caller),
        }
    }

    /// What the text is called when each plugin that wrote it has to pass
    /// [`Self::refusal`] too, `None` when nothing of it goes out. A message
    /// is held to it as well, because the user cannot be trusted to have
    /// read it. A plugin can hide text in more ways than we could ever spot,
    /// like a conceal, a char that draws nothing or a line scrolled away.
    /// A login retry sends none of the text.
    fn written_as(&self) -> Option<&'static str> {
        match self {
            Self::Exit => Some(WRITTEN_EXIT),
            Self::Shell(_) => Some(WRITTEN_SHELL_LINE),
            Self::Message => Some(WRITTEN_MESSAGE),
            Self::AuthRetry | Self::Nothing => None,
        }
    }

    /// Whether Enter acts on the text right away rather than handing it to
    /// the model.
    fn runs(&self) -> bool {
        matches!(self, Self::Exit | Self::Shell(_))
    }
}

/// Why a send may not go out. A key typed blind to what it would send sends
/// nothing, see [`Sight`]. Otherwise {refusal} is asked of {caller}, the
/// plugin sending if any.
fn send_refusal(
    sight: Sight,
    caller: Option<&PluginReach>,
    refusal: impl FnOnce(&PluginReach) -> Option<String>,
) -> Option<String> {
    if sight.blind {
        return Some(INPUT_CHANGED_UNSENT.to_owned());
    }
    caller.and_then(refusal)
}

/// Why Enter may not send {what} the plugins that wrote {buffer} left
/// there: {refusal}, asked of each of them. A plugin with `input` may write
/// anything, so what one of them could not run itself waits for the user to
/// retype it in a fresh input.
fn written_refusal(
    buffer: &TextBuffer,
    what: &str,
    refusal: impl Fn(&PluginReach) -> Option<String>,
) -> Option<String> {
    let refused: Vec<(&PluginReach, String)> = buffer
        .writers()
        .iter()
        .filter_map(|writer| Some((writer, refusal(writer)?)))
        .collect();
    let (_, reason) = refused.first()?;
    let names = refused
        .iter()
        .map(|(writer, _)| writer.owner().map_or(UNKNOWN_WRITER, AsRef::as_ref))
        .collect::<Vec<_>>()
        .join(", ");
    tracing::info!(
        what,
        writers = %names,
        reason = %reason,
        "send refused: a plugin wrote what it may not run"
    );
    Some(format!(
        "{names} wrote part of this {what}: {TYPE_IT_YOURSELF} ({reason})"
    ))
}

/// Who has moved the chat input since the last tick, and the buffer version
/// that writer left behind.
///
/// `InputChanged` names a plugin only when that plugin was the frame's sole
/// writer. Handlers ignore their own writes, so a frame that also carried a
/// keystroke or another plugin's edit has to reach them unlabelled, or they
/// drop a change they can never see again.
///
/// The version is what holds that rule up without every path to the value
/// having to remember this type exists. Submit, history recall, `$EDITOR` and
/// the rest write the whole value without passing through
/// [`App::input_changed`], and each of them bumps the buffer's version, which
/// strands the name on a value that is gone instead of pinning it on their
/// write.
///
/// A caret the user moved sets no writer at all: only an edit passes through
/// [`App::input_changed`], so a cursor-only frame is reported unlabelled,
/// which is what the rule already says about a change nobody claimed.
#[derive(Default)]
enum InputWriter {
    #[default]
    Untouched,
    Plugin(Arc<str>, u64),
    /// The user, or two writers in one frame: nobody may ignore this one.
    Anyone,
}

impl InputWriter {
    fn merge(self, next: Self) -> Self {
        match (self, next) {
            (Self::Untouched, next) => next,
            (Self::Plugin(name, _), Self::Plugin(next_name, version)) if name == next_name => {
                Self::Plugin(name, version)
            }
            _ => Self::Anyone,
        }
    }

    fn into_source(self, current_version: u64) -> Option<Arc<str>> {
        match self {
            Self::Plugin(name, version) if version == current_version => Some(name),
            _ => None,
        }
    }
}

/// What a session waits on the user for. The one list of prompts: the
/// `needs_input` status, the notifier, the OSC 7501 report and the `attention`
/// plugins read all come from [`App::attention`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Attention {
    Permission { tool: Option<String> },
    Authentication,
    PackReview,
    PlanReady,
    Question,
}

impl Attention {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Permission { .. } => "Permission requested",
            Self::Authentication => "Authentication required",
            Self::PackReview => "Package review",
            Self::PlanReady => "Plan ready",
            Self::Question => "Question requested",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Permission { tool: Some(tool) } => format!("Permission requested: {tool}"),
            Self::Permission { tool: None } => "Permission requested".into(),
            Self::Authentication => "Authentication required".into(),
            Self::PackReview => "Package changes to review".into(),
            Self::PlanReady => "Plan ready".into(),
            Self::Question => "Question requested".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Notification {
    TurnComplete { response: Option<String> },
    Attention(Attention),
    AgentError { message: String },
}
impl Notification {
    /// Prompts blocking the agent outrank turn completions.
    pub(crate) fn is_urgent(&self) -> bool {
        matches!(self, Self::Attention(_))
    }

    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::TurnComplete { .. } => "Turn complete",
            Self::Attention(attention) => attention.reason(),
            Self::AgentError { .. } => "Agent error",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::TurnComplete { response } => response
                .clone()
                .unwrap_or_else(|| "Agent turn complete".into()),
            Self::Attention(attention) => attention.message(),
            Self::AgentError { message } => message.clone(),
        }
    }

    pub(crate) fn error_completion() -> Self {
        Self::AgentError {
            message: "Agent stopped with an error".into(),
        }
    }
}

/// Lazy, so a huge response only costs the first `NOTIFICATION_PREVIEW_CHARS`
/// characters.
fn notification_preview<'a>(chunks: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut preview: String = chunks
        .flat_map(str::split_whitespace)
        .enumerate()
        .flat_map(|(i, word)| (i > 0).then_some(' ').into_iter().chain(word.chars()))
        .take(NOTIFICATION_PREVIEW_CHARS)
        .collect();
    if preview.ends_with(' ') {
        preview.pop();
    }
    (!preview.is_empty()).then_some(preview)
}

pub(crate) fn normalize_preview(text: &str) -> Option<String> {
    notification_preview(std::iter::once(text))
}

/// The marker history keeps for a reply without text is nothing to quote.
pub(crate) fn turn_response(message: &Message) -> Option<String> {
    if message.has_tool_calls() {
        return None;
    }

    notification_preview(message.content.iter().filter_map(|block| match block {
        ContentBlock::Text { text } if text != EMPTY_RESPONSE_MARKER => Some(text.as_str()),
        _ => None,
    }))
}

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
    /// The command that asks for it, once it went out.
    key: Option<CommandKey>,
    /// A rebuilt catch-up came since, which may have swallowed the host's word of
    /// the cut.
    resynced: bool,
    /// The newest run id the cut covers.
    through: u64,
}

/// `--exit-on-done`: the end of a turn exits the app.
struct ExitOnDone {
    /// How long a successful exit waits for background work, `None` for not
    /// at all. One deadline, from the first held exit on, covers the whole
    /// wait, so a chain of woken runs cannot keep the process up.
    background_wait: Option<Duration>,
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
    /// Those of them whose work the host still has at it, by the call and the part
    /// of it. It refuses to forget one until it ended.
    pub(super) unforgotten: Vec<(ToolCallId, Option<String>)>,
    pub(crate) input_box: InputBox,
    pub(super) command_palette: CommandPalette,
    pub(super) theme_picker: ThemePicker,
    pub(super) model_picker: ModelPicker,
    pub(super) login_picker: LoginPicker,
    pub(super) mcp_picker: McpPicker,
    pub(super) rewind_picker: RewindPicker,
    /// The rewind the host has yet to confirm or refuse, see
    /// [`Self::rewind_to`].
    pub(super) pending_rewind: Option<PendingRewind>,
    /// What the tab sends goes under no lower run id, as a rewind asked for cuts
    /// those before it. See [`Self::queue_run`].
    least_run: u64,
    pub(super) alert_modal: AlertModal,
    pub(super) help_modal: HelpModal,
    pub(super) usage_modal: UsageModal,
    pub(super) btw_modal: BtwModal,
    pub(super) float_mgr: FloatManager,
    /// Those of `float_mgr` that plugins on the host of the session opened.
    host_windows: HostWindows,
    pub(super) search_modal: SearchModal,
    pub(super) file_picker: FilePickerModal,
    /// For a session on another host.
    pub(super) session_picker: SessionPicker,
    /// The same, with its tasks.
    pub(super) task_picker: ListPicker<TaskRow>,
    pub(super) pack_review: PackReview,
    pub(super) permission_prompt: PermissionPrompt,
    /// The other asks of a session on another host.
    pub(super) host_forms: HostForms,
    /// The host asks the tab answered, until they resolve, so an answer that
    /// lost the race is told, see [`Self::ask_resolved`].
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
    recoverable_queue: Vec<Waiting>,
    /// Bumped whenever the host opens a prompt, see [`Self::open_prompt`].
    /// The plugin windows that need input count their own, see
    /// [`Self::prompts`].
    prompts_opened: u64,
    pub(crate) run_id: u64,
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
    /// The text of a finished plan that is offered once the run of a result, which goes
    /// first, is over.
    plan_due: Option<String>,
    /// The line Esc and a rewind move: the tab follows no run of its own under
    /// it. Not the newest run, since another client can reorder the queue.
    first_live: u64,
    #[cfg(test)]
    pub(super) projection: TabProjection,
    #[cfg(test)]
    pub(crate) alone: alone::Alone,

    pub(crate) storage: StateDir,
    /// The folder trust state this run was started with. Frozen at startup on
    /// purpose: a kind the project adds mid-session is not something the user
    /// was shown, so `/trust` must not cover it and the next start asks.
    pub(crate) trust: TrustState,
    /// The side question the modal shows, and where its answer goes.
    pub(crate) btw: Option<(BtwId, UnboundedSender<BtwEvent>)>,
    pub(crate) shared_history: Option<SharedMessages>,
    pub(crate) paste_rx: Vec<oneshot::Receiver<Result<PastedContent, String>>>,
    pub(crate) mouse_paste_rx: Vec<oneshot::Receiver<Option<String>>>,
    /// The session as its host stores it, which the tab reads and never writes. Sealed
    /// between a swap and its attach.
    pub(crate) saved: Recorder,
    /// `Some` for a session of another host, of which the tab knows what that host told
    /// ([`Self::view`]) and nothing else. `saved` is sealed for good then.
    pub(super) elsewhere: Option<Elsewhere>,
    /// For what is of no session.
    storage_writer: Arc<StorageWriter>,
    sent_lines: Vec<SentLine>,
    pub(crate) ui_config: UiConfig,
    /// What the config asks a new session to run with, which a tab keeps so a
    /// loaded session resolves its level the same way.
    pub(crate) permissions: Arc<PermissionManager>,
    pub(crate) lua_event_handle: EventHandle,
    /// How plugins hear of the session from its host. Silent for one the tab has yet to
    /// attach, and for one on another host.
    pub(crate) plugins: PluginFeed,
    /// The spec Lua was last told about. Seeded with the live model rather
    /// than the session's stored one: a restored session may name another
    /// model, and the event loop swaps the live one in on the first tick.
    announced_model_spec: String,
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
    pub(super) hint_reader: HintReader,
    hints: Watch<HintSnapshot>,
    pub(super) input_rules_reader: InputRulesReader,
    input_rules: Watch<Vec<InputRule>>,
    pub(super) plan_answers: PlanAnswers,
    /// Actions produced outside key handling, drained by the event loop. A
    /// plan row handler answers long after the key press that started it.
    pub(super) pending_actions: Vec<Action>,
    typeahead: Typeahead,
    /// The agent's mailbox, held here so the live session outlives every
    /// write of its receipts.
    pub(crate) mailbox: Option<SessionMailbox>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        model: &Model,
        session: AppSession,
        storage: StateDir,
        available_models: Arc<ArcSwapOption<ModelList>>,
        picker_memory: Arc<PickerMemory>,
        mcp_reader: McpSnapshotReader,
        mcp_config_errors: McpConfigErrors,
        lua_command_reader: LuaCommandReader,
        keymap_reader: KeymapReader,
        hint_reader: HintReader,
        input_rules_reader: InputRulesReader,
        storage_writer: Arc<StorageWriter>,
        ui_config: UiConfig,
        input_history_size: usize,
        permissions: Arc<PermissionManager>,
        custom_commands: Arc<[maki_agent::command::CustomCommand]>,
        lua_event_handle: EventHandle,
    ) -> Self {
        scrollbar::set_enabled(ui_config.scrollbar);
        let state = SessionState::from_session(session, model, &storage);
        let typewriter = ui_config.typewriter_ms_per_char;
        let flash = ui_config.flash_duration();
        let mut input_box = InputBox::new(
            InputHistory::load(
                &storage,
                &env::current_dir().unwrap_or_else(|_| PathBuf::from(&state.session.cwd)),
                input_history_size,
            ),
            ui_config.max_input_lines,
        );
        let input_rules = input_rules_reader.load_full();
        input_box
            .buffer
            .set_rules(RuleSet::with_plugins(&input_rules));
        let app = Self {
            chats: vec![Chat::new(
                state.session.id,
                None,
                "Main".into(),
                ui_config.clone(),
            )],
            active_chat: 0,
            chat_index: HashMap::new(),
            deleted_tasks: HashSet::new(),
            unforgotten: Vec::new(),
            input_box,
            command_palette: CommandPalette::new(
                custom_commands,
                mcp_reader.clone(),
                lua_command_reader,
            ),
            theme_picker: ThemePicker::new(),
            model_picker: ModelPicker::new(available_models).sharing(picker_memory),
            login_picker: LoginPicker::new(),
            mcp_picker: McpPicker::new(mcp_reader, mcp_config_errors),
            rewind_picker: RewindPicker::new(),
            pending_rewind: None,
            least_run: 0,
            alert_modal: AlertModal::new(),
            help_modal: HelpModal::new(),
            usage_modal: UsageModal::new(),
            btw_modal: BtwModal::new(typewriter, ui_config.thinking_lines),
            float_mgr: FloatManager::new(),
            host_windows: HostWindows::default(),
            search_modal: SearchModal::new(),
            file_picker: FilePickerModal::new(),
            session_picker: SessionPicker::new(),
            task_picker: task_list::picker(),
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
            queue: MessageQueue::default(),
            recoverable_queue: Vec::new(),
            prompts_opened: 0,
            run_id: 0,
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
            plan_due: None,
            first_live: 0,
            #[cfg(test)]
            alone: alone::Alone::default(),
            #[cfg(test)]
            projection: agent_events::projection(),
            storage,
            trust: TrustState::Inert,
            btw: None,
            shared_history: None,
            paste_rx: vec![],
            mouse_paste_rx: vec![],
            saved: Recorder::default(),
            elsewhere: None,
            storage_writer,
            sent_lines: Vec::new(),
            ui_config,
            permissions,
            lua_event_handle,
            plugins: PluginFeed::default(),
            announced_model_spec: model.spec(),
            announced_input: InputAt::default(),
            input_writer: InputWriter::Untouched,
            input_fired_this_frame: false,
            hints: Watch::seeded(hint_reader.load_full()),
            keymap_reader,
            hint_reader,
            input_rules: Watch::seeded(input_rules),
            input_rules_reader,
            plan_answers: PlanAnswers::default(),
            pending_actions: Vec::new(),
            typeahead: Typeahead::default(),
            mailbox: None,
        };
        // The manager arrives forked from the prototype the process was
        // started with, so a tab that resumes or spawns blank runs on
        // `--yolo` until its own meta is read back here.
        app.apply_stored_permissions(&app.state.session.meta);
        app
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

    /// Whether the agent behind the chat in front is at work: the main
    /// chat's turn, or a task still working. The main chat waiting on a
    /// background task is not, since a prompt starts right away.
    pub(super) fn active_chat_working(&self) -> bool {
        if self.is_main_chat() {
            self.is_stoppable()
        } else {
            self.chats[self.active_chat].task_status() == TaskStatus::Working
        }
    }

    /// Stores this tab's focus into the mode every tab shares, so only the
    /// focused tab may call it. `Insert` only while typed keys reach the chat
    /// input. Pickers count as taking the keyboard even though they have a
    /// search field, because they answer their keys before any binding, and
    /// the mode is about the chat input.
    pub(crate) fn sync_input_mode(&self) -> InputMode {
        self.keymap_reader.sync_mode(self.input_focused())
    }

    /// Whether typed keys reach the chat input. The terminal cursor does not
    /// follow this, it parks wherever [`Self::view`] says.
    fn input_focused(&self) -> bool {
        self.chat_accepts_input() && self.keyboard_owner() == KeyboardOwner::Chat
    }

    fn holds_keyboard(&self, owner: KeyboardOwner) -> bool {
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

    fn keyboard_owner(&self) -> KeyboardOwner {
        KeyboardOwner::iter()
            .find(|&owner| self.holds_keyboard(owner))
            .unwrap_or(KeyboardOwner::Chat)
    }

    /// The panel in a subagent chat shows that subagent's inbox, which
    /// the session queue's focus does not reach.
    fn queue_focused(&self) -> bool {
        self.is_main_chat() && self.queue.focus(&self.view).is_some()
    }

    fn keyboard_focus(&self) -> KeyboardFocus {
        KeyboardFocus {
            window: self.float_mgr.focused_id(),
            input: self.input_focused(),
            prompts: self.prompts(),
        }
    }

    /// Every modal and prompt that answers keys on its own, the one list held
    /// keys check, see [`Prompts`]. Pickers are not in it: typing ahead into
    /// one a key handler opened is what the user meant.
    fn prompts(&self) -> Option<Prompts> {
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
        } else if self.state.session.messages().is_empty() {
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

    /// One diff per frame covers every way a model can change (the picker,
    /// `/model`, `maki.model.set`, the provider fallback, loading another
    /// session, which swaps `state` wholesale), so no path has to remember to
    /// speak up. The spec alone decides: the background catalog fetch
    /// re-stores the running model once it learns its context window, and a
    /// hint has nothing new to draw for that. A switch waits for the level the
    /// host puts with it.
    pub(crate) fn emit_model_change(&mut self) {
        let spec = self.state.model.spec();
        if spec == self.announced_model_spec || self.is_switching() {
            return;
        }
        let previous_spec = std::mem::replace(&mut self.announced_model_spec, spec);
        self.fire_session_event(HostEvent::ModelChanged {
            model: self.model_state(),
            previous_spec,
        });
    }

    /// Takes the spelling `maki.model.set` accepts, which is what the
    /// `/thinking` plugin passes through. A blank {input} toggles.
    ///
    /// Stores the clamped value rather than the typed one, so the status bar
    /// can never read `off` on a model that is really sending minimal effort.
    ///
    /// The value is also queued for disk here, and only here: the next run
    /// seeds its sessions from it (`SessionDefaults`), the same way the model
    /// is remembered. A clamp on model change is not the user's choice, so it
    /// does not overwrite the file.
    pub(crate) fn set_thinking(&mut self, input: &str) -> Result<ThinkingConfig, String> {
        if !self.state.model.supports_thinking() {
            return Err(THINKING_UNSUPPORTED_MSG.into());
        }
        // A model that can't turn thinking off stores `off` as its floor, which
        // a toggle has to read as off again or it never turns thinking back on.
        let current = Some(self.state.thinking)
            .filter(|&thinking| thinking != ThinkingConfig::Off.clamped(&self.state.model))
            .unwrap_or(ThinkingConfig::Off);
        let level = ThinkingConfig::parse(input.trim(), current).map_err(str::to_owned)?;
        let stored = StoredThinking::from(level.clamped(&self.state.model));
        if self.elsewhere.is_none() {
            self.storage_writer
                .persist(move |dir| persist_thinking(dir, stored));
        }
        self.state.thinking_explicit = true;
        self.change(ConfigChange::Thinking {
            thinking: Some(stored.to_string()),
        });
        Ok(self.state.thinking)
    }

    pub(crate) fn set_fast(&mut self, fast: bool) -> Result<(), String> {
        if fast && !self.state.model.may_have_fast() {
            return Err(FAST_UNSUPPORTED_MSG.into());
        }
        self.change(ConfigChange::Fast { on: fast });
        Ok(())
    }

    /// What `maki.model.get` hands to Lua.
    pub(crate) fn model_state(&self) -> serde_json::Value {
        let model = &self.state.model;
        serde_json::json!({
            "spec": model.spec(),
            "id": model.id,
            "provider": model.provider.to_string(),
            "thinking": self.state.thinking.to_string(),
            "thinking_shown": self.state.thinking.shown(model).to_string(),
            "thinking_options": self.thinking_options(),
            "fast": self.state.fast,
            "supports_thinking": model.supports_thinking(),
            "supports_fast": model.supports_fast(),
            "context_window": model.context_window,
            "context_window_override": self.state.context_window,
        })
    }

    /// What `maki.ui.input` hands to Lua: text and offsets only. The terminal
    /// cell the caret sits in has no answer for half the modes the UI can be
    /// in, and the line and column the cursor is on are a slice of the two
    /// fields below, which Lua can take for itself.
    pub(crate) fn input_snapshot(&self) -> serde_json::Value {
        serde_json::json!(self.snapshot_input())
    }

    fn snapshot_input(&self) -> InputSnapshot {
        let buffer = &self.input_box.buffer;
        InputSnapshot {
            session_id: self.state.session.id.to_string(),
            text: buffer.value().to_owned(),
            cursor: buffer.cursor_byte(),
            anchor: buffer.anchor(),
            version: buffer.version(),
        }
    }

    /// Refuses an edit the input has moved on from: another tab now focused,
    /// a version the edit cannot be mapped forward from (any older one when
    /// it is strict), or a range the value has outgrown. See
    /// [`InputBox::apply_edits`]. Answers the version and the cursor the edit
    /// left, which the caller cannot work out for itself when its own version
    /// was stale.
    ///
    /// The version cannot stand in for the session check. The counter is per
    /// buffer and every buffer starts at 0, so two tabs typed in about as much
    /// collide.
    ///
    /// An input the user cannot see is refused too, or the text would be sent
    /// later without ever having been seen. {area} is the terminal the answer
    /// is worked out against, see [`App::input_live`] for what hides the box.
    ///
    /// The Lua side already checked `input`. The plugin joins the writers of
    /// the text it changes, see [`written_refusal`].
    pub(crate) fn apply_input_edit(
        &mut self,
        edit: InputEdit,
        area: Rect,
    ) -> Result<serde_json::Value, String> {
        self.check_input_session(&edit.session_id)?;
        if !self.input_live(area) {
            return Err(INPUT_NOT_LIVE_ERR.to_string());
        }
        if edit.strict {
            self.check_input_version(edit.version)?;
        }
        let plugin = edit
            .caller
            .owner()
            .map_or_else(|| Arc::from(UNKNOWN_WRITER), Arc::clone);
        let marks = edit.marks.map(|marks| (&*plugin, marks));
        let cursor = self.write_for(&edit.caller, |app| {
            app.input_box
                .apply_edits(edit.version, edit.edits, edit.cursor, edit.anchor, marks)
        })?;
        let version = self.input_box.buffer.version();
        self.input_changed(InputWriter::Plugin(plugin, version));
        Ok(serde_json::json!({ "version": version, "cursor": cursor }))
    }

    /// Places a plugin's marks with the same session guard as an edit. An
    /// input the user cannot see is fine here, since marks never reach the
    /// model. Answers the version the marks were mapped to.
    pub(crate) fn decorate_input(
        &mut self,
        req: InputDecorate,
    ) -> Result<serde_json::Value, String> {
        self.check_input_session(&req.session_id)?;
        let InputMarks { ns, marks } = req.marks;
        self.input_box
            .set_marks(req.version, &req.plugin, &ns, marks)?;
        Ok(serde_json::json!({ "version": self.input_box.buffer.version() }))
    }

    /// The drafts parked in other chats hold marks too, and would bring them
    /// back on the next switch.
    pub(crate) fn clear_plugin_marks(&mut self, plugin: &str) {
        self.input_box.clear_plugin_marks(plugin);
        for chat in &mut self.chats {
            chat.draft.clear_plugin_marks(plugin);
        }
    }

    /// Runs the same code as a typed Enter, so a plugin can never send
    /// something Enter would have handled another way. The `\` continuation
    /// is the one part left out, because the plugin asked to send.
    ///
    /// An edit gets moved past the typing since its version, but a send does
    /// not. That would send text the plugin never planned against and the user
    /// may not have read yet. An empty input still goes out while a login
    /// retry is pending, because Enter sends the retry then.
    ///
    /// The plugin gets no further than its own grants would take it: a
    /// command is held to what `maki.api.run_command` lets it run, and a send
    /// to [`Sending::refusal`]. The plugins that wrote the text are held to
    /// what an Enter holds them to, see [`written_refusal`]. A refused send
    /// leaves the input as it was.
    pub(crate) fn submit_input(
        &mut self,
        req: InputSubmit,
        area: Rect,
    ) -> Result<Vec<Action>, String> {
        self.check_input_session(&req.session_id)?;
        if !self.input_live(area) || !self.input_focused() {
            return Err(SUBMIT_NOT_LIVE_ERR.to_string());
        }
        self.check_input_version(req.version)?;
        let sight = Sight::default();
        let caller = Some(&req.caller);
        match self.dispatch_command_palette(KeyEvent::from(KeyCode::Enter), sight, caller) {
            PaletteKey::Handled(actions) => return Ok(actions),
            PaletteKey::Swallowed => return Err(NO_COMMAND_MATCHED_ERR.to_string()),
            PaletteKey::Refused(refusal) => return Err(refusal),
            PaletteKey::Passthrough => {}
        }
        let sending = self.input_sending();
        if matches!(sending, Sending::Nothing) {
            return Err(NOTHING_TO_SEND_ERR.to_string());
        }
        self.send_input(sending, sight, caller)
    }

    fn input_sending(&self) -> Sending {
        let input = &self.input_box;
        self.sending(sent_text(input.buffer.value()), input.has_images())
    }

    /// Sends the input the way Enter does. {sending} is what
    /// [`Self::input_sending`] read it as. It goes out only when {caller} may
    /// send it, see [`send_refusal`], and so may every plugin that wrote it,
    /// see [`written_refusal`]. A login retry sends none of the text, so it
    /// leaves the input as it was.
    fn send_input(
        &mut self,
        sending: Sending,
        sight: Sight,
        caller: Option<&PluginReach>,
    ) -> Result<Vec<Action>, String> {
        if matches!(sending, Sending::Message | Sending::Shell(_)) && self.is_over() {
            return Err(self.why_over().to_owned());
        }
        if !matches!(sending, Sending::Nothing) {
            let refusal = |plugin: &PluginReach| sending.refusal(plugin, &self.command_palette);
            if let Some(refusal) = send_refusal(sight, caller, refusal)
                .or_else(|| written_refusal(&self.input_box.buffer, sending.written_as()?, refusal))
            {
                return Err(refusal);
            }
        }
        let sub = if matches!(sending, Sending::AuthRetry) {
            Submission::default()
        } else {
            self.input_box.submit().unwrap_or_default()
        };
        Ok(self.handle_submit(sub))
    }

    fn check_input_version(&self, version: u64) -> Result<(), String> {
        let current = self.input_box.buffer.version();
        if version != current {
            return Err(format!(
                "{STALE_VERSION_ERR} {version} (it is now {current})"
            ));
        }
        Ok(())
    }

    fn check_input_session(&self, session_id: &str) -> Result<(), String> {
        let focused = self.state.session.id.to_string();
        if session_id != focused {
            return Err(format!(
                "input of session {session_id} is not focused (session {focused} is)"
            ));
        }
        Ok(())
    }

    /// The only path that can name a writer, see [`InputWriter`].
    fn input_changed(&mut self, writer: InputWriter) {
        self.input_writer = mem::take(&mut self.input_writer).merge(writer);
    }

    /// One event per frame at most, and only when the version, the caret or
    /// the selection changed, so holding a key down wakes a handler once and
    /// a frame that changed none of them leaves it asleep.
    ///
    /// A caret or a selection that moved on its own fires too, with
    /// `cursor_only` set. An input plugin anchored to what the caret is
    /// sitting in has no other way to learn it left: a popup on an `@`
    /// mention would stay up holding `<CR>` for a mention the user has
    /// arrowed out of.
    fn tick_input_changed(&mut self) -> Dirty {
        let now = self.input_at();
        self.input_fired_this_frame = now != self.announced_input;
        if !self.input_fired_this_frame {
            self.input_writer = InputWriter::Untouched;
            return Dirty::NO;
        }
        let source = mem::take(&mut self.input_writer).into_source(now.version);
        let cursor_only = now.version == self.announced_input.version;
        self.fire_input_changed(source, cursor_only);
        Dirty::NO
    }

    /// Focus moving to another tab changes what `maki.ui.input` answers
    /// without anyone editing anything, so the tab taking focus republishes
    /// what it holds.
    ///
    /// It stays quiet only when this frame's own tick already said it: the
    /// switch is drained below the tick that opened the frame, so a tab whose
    /// draft that tick restored has already fired the value. Comparing
    /// against what was last announced cannot stand in for the latch. Every
    /// tab keeps its own record, so two tabs holding the same text - an empty
    /// one is the common case - would announce nothing, and handlers would go
    /// on acting on the text of the tab they came from while `maki.ui.input`
    /// already answers with this one's.
    ///
    /// It is never `cursor_only`: the whole input changed hands, so a handler
    /// that only watches the text has to see it.
    pub(crate) fn announce_input(&mut self) {
        self.input_writer = InputWriter::Untouched;
        if mem::take(&mut self.input_fired_this_frame) {
            return;
        }
        self.fire_input_changed(None, false);
    }

    fn fire_input_changed(&mut self, source: Option<Arc<str>>, cursor_only: bool) {
        let now = self.input_at();
        self.fire_session_event(HostEvent::InputChanged {
            text: self.input_box.buffer.value(),
            cursor: now.cursor,
            anchor: now.anchor,
            version: now.version,
            source: source.as_deref(),
            cursor_only,
        });
        self.announced_input = now;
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
        self.lua_event_handle
            .fire(Some(&self.state.session.id), event);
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
        if let Msg::Key(key) = msg
            && key::QUIT.matches(key)
            && self.typeahead.abandon()
        {
            self.flash(HELD_KEYS_ABANDONED.to_owned());
            return vec![];
        }
        match self.typeahead.defer(msg) {
            Some((msg, sight, turn)) => self.handle_msg(msg, sight, &turn),
            None => vec![],
        }
    }

    fn handle_msg(&mut self, msg: Msg, sight: Sight, turn: &Turn) -> Vec<Action> {
        match msg {
            Msg::Key(key) => self.handle_key(key, sight, turn),
            Msg::Paste(text) => {
                if text.is_empty() {
                    if self.input_focused() && self.paste_rx.is_empty() {
                        self.start_clipboard_paste();
                    }
                } else if !self.keeps_from_prompt(self.keyboard_owner(), sight) {
                    self.route_text_paste(&text, turn);
                }
                vec![]
            }
            Msg::Mouse(event) => {
                self.handle_mouse(event);
                vec![]
            }
            Msg::Scroll { column, row, delta } => {
                self.handle_scroll(column, row, delta);
                vec![]
            }
            #[cfg(test)]
            Msg::Agent(envelope) => {
                self.hear(*envelope, |_| {});
                vec![]
            }
        }
    }

    /// The main turn waits on expired credentials: its own run or a
    /// subagent still on it. A task off the turn waits without holding it.
    fn turn_awaits_auth(&self) -> bool {
        self.lapsed_logins()
            .any(|(_, idx)| self.chats[idx].plugin.is_none())
    }

    /// One Enter retries every parked run: a lapsed login fails each of
    /// them, and one left out would wait forever.
    fn retry_auth(&mut self) -> Vec<Action> {
        let asks: Vec<AskId> = self.lapsed_logins().map(|(ask, _)| ask.clone()).collect();
        self.answered_asks.extend(asks.iter().cloned());
        let answer = |ask| Action::AnswerForm {
            ask,
            answer: AskAnswer::Auth,
        };
        asks.into_iter().map(answer).collect()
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
        if self.float_mgr.is_open() && self.float_mgr.contains(pos) {
            self.float_mgr.scroll(delta);
            return true;
        }
        macro_rules! try_picker {
            ($picker:expr) => {
                if $picker.is_open() {
                    if $picker.contains(pos) {
                        $picker.scroll(delta);
                    }
                    return true;
                }
            };
        }
        try_picker!(self.file_picker);
        try_picker!(self.session_picker);
        try_picker!(self.task_picker);
        try_picker!(self.rewind_picker);
        try_picker!(self.theme_picker);
        try_picker!(self.model_picker);
        try_picker!(self.login_picker);
        try_picker!(self.mcp_picker);
        try_picker!(self.permissions_picker);
        if self.host_forms.contains(pos) {
            self.host_forms.scroll(delta);
            return true;
        }
        false
    }

    fn handle_ctrl(&mut self, key: KeyEvent) -> Option<Vec<Action>> {
        if !is_ctrl(&key) {
            return None;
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
                return Some(vec![]);
            }
            return Some(if !self.chat_accepts_input() || self.input_box.is_empty() {
                if self.is_stoppable() {
                    return Some(self.handle_cancel());
                }
                self.quit()
            } else {
                self.input_box.discard();
                vec![]
            });
        }
        if key::HELP.matches(key) {
            return Some(self.run_builtin(BuiltinAction::Help));
        }
        if key::BACKGROUND.matches(key) {
            return Some(self.run_builtin(BuiltinAction::Background));
        }
        if key::SCROLL_HALF_UP.matches(key) {
            let half = self.chats[self.active_chat].half_page();
            self.active_chat().scroll(half);
            return Some(vec![]);
        }
        if key::SCROLL_HALF_DOWN.matches(key) {
            let half = self.chats[self.active_chat].half_page();
            self.active_chat().scroll(-half);
            return Some(vec![]);
        }
        if key::SCROLL_TOP.matches(key) {
            self.active_chat().scroll_to_top();
            return Some(vec![]);
        }
        None
    }

    /// The first holder of the keyboard, in [`KeyboardOwner`] order, answers
    /// the key. The plan form passes `<Tab>` on to the next holder. The chat
    /// answers `<C-t>` in plan mode between turns, and the keys its command
    /// palette takes when no other owner holds the keyboard. For every other
    /// key this returns `None`, leaving it to the rest of [`Self::handle_key`].
    fn dispatch_overlay(
        &mut self,
        key: KeyEvent,
        sight: Sight,
        turn: &Turn,
    ) -> Option<Vec<Action>> {
        KeyboardOwner::iter().find_map(|owner| {
            if !self.holds_keyboard(owner) {
                return None;
            }
            self.dispatch_to_owner(owner, key, sight, turn)
        })
    }

    /// Whether {owner} asks the user something, which nothing he typed for something else
    /// may answer. He hears of what that drops.
    fn keeps_from_prompt(&mut self, owner: KeyboardOwner, sight: Sight) -> bool {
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

    fn dispatch_to_owner(
        &mut self,
        owner: KeyboardOwner,
        key: KeyEvent,
        sight: Sight,
        turn: &Turn,
    ) -> Option<Vec<Action>> {
        if self.keeps_from_prompt(owner, sight) {
            return Some(vec![]);
        }
        match owner {
            KeyboardOwner::Alert => {
                self.alert_modal.handle_key(key);
                Some(vec![])
            }
            // Ctrl+B passes it by, so the user hears why the parked call stays.
            KeyboardOwner::Permission => {
                if key::BACKGROUND.matches(key) {
                    return Some(self.run_builtin(BuiltinAction::Background));
                }
                let Some(answered) = self.permission_prompt.handle_key(key) else {
                    return Some(vec![]);
                };
                let AnsweredRequest { ask, answer } = answered;
                self.answered_asks.insert(ask.clone());
                Some(vec![Action::AnswerAsk { ask, answer }])
            }
            KeyboardOwner::HostForm => {
                let Some((ask, answer)) = self.host_forms.handle_key(key) else {
                    return Some(vec![]);
                };
                self.answered_asks.insert(ask.clone());
                Some(vec![Action::AnswerForm { ask, answer }])
            }
            KeyboardOwner::PackReview => Some(match self.pack_review.handle_key(key) {
                Some(PackReviewAction::Accept(plan)) => self.quit_with(ExitRequest::Pack(plan)),
                Some(PackReviewAction::Decline) => {
                    self.flash(PACK_CHANGES_DECLINED.to_owned());
                    Vec::new()
                }
                None => Vec::new(),
            }),
            KeyboardOwner::PlanForm => match self.plan_form.handle_key(key) {
                PlanFormAction::Passthrough => None,
                action => Some(self.handle_plan_form_action(action)),
            },
            KeyboardOwner::Help => {
                self.help_modal.handle_key(key);
                Some(vec![])
            }
            KeyboardOwner::Usage => {
                if key::REFRESH.matches(key) {
                    self.refresh_usage();
                } else {
                    self.usage_modal.handle_key(key);
                }
                Some(vec![])
            }
            KeyboardOwner::Btw => {
                self.btw_modal.handle_key(key);
                Some(vec![])
            }
            KeyboardOwner::FocusedFloat
                if key::QUIT.matches(key) && self.holds_keyboard(KeyboardOwner::Permission) =>
            {
                self.dispatch_to_owner(KeyboardOwner::Permission, key, sight, turn)
            }
            KeyboardOwner::FocusedFloat | KeyboardOwner::FocusedSplit => {
                self.dispatch_focused_window(&Pressed::Key(key, sight), turn);
                Some(vec![])
            }
            KeyboardOwner::Search => {
                match self.search_modal.handle_key(key) {
                    SearchAction::Consumed => self.refresh_search_matches(),
                    SearchAction::Navigate => {
                        sync_search_highlight(
                            &self.search_modal,
                            &mut self.chats[self.active_chat],
                        );
                    }
                    SearchAction::Select(idx) => {
                        let chat = &mut self.chats[self.active_chat];
                        chat.scroll_to_segment(idx);
                        chat.set_highlight_segment(None);
                        self.search_modal.close();
                    }
                    SearchAction::Close(saved) => {
                        let chat = &mut self.chats[self.active_chat];
                        chat.set_highlight_segment(None);
                        if let Some((pos, auto)) = saved {
                            chat.restore_scroll(pos, auto);
                        }
                        self.search_modal.close();
                    }
                }
                Some(vec![])
            }
            KeyboardOwner::FilePicker if self.ends_mention(key) => Some(vec![]),
            KeyboardOwner::FilePicker => Some(match self.file_picker.handle_key(key) {
                FilePickerModalAction::Consumed => vec![],
                FilePickerModalAction::Select(path) => {
                    self.file_picker.close();
                    let path = self.picked(path);
                    if let InputAction::Changed = self.input_box.handle_paste_with_spaces(&path) {
                        self.input_changed(InputWriter::Anyone);
                    }
                    vec![]
                }
                FilePickerModalAction::Close => {
                    self.leave_files();
                    vec![]
                }
            }),
            KeyboardOwner::SessionPicker => {
                let action = self.session_picker.handle_key(key);
                Some(self.pick_session(action))
            }
            KeyboardOwner::TaskPicker => Some(self.task_list_key(key)),
            KeyboardOwner::Queue => {
                match key.code {
                    KeyCode::Up => self.queue.move_focus_up(&self.view),
                    KeyCode::Down => self.queue.move_focus_down(&self.view),
                    KeyCode::Enter => {
                        self.queue.remove_focused(&self.view);
                    }
                    KeyCode::Esc => self.queue.unfocus(),
                    _ if key::QUIT.matches(key) => self.queue.unfocus(),
                    _ if key::POP_QUEUE.matches(key) => {
                        self.queue.remove_at(0, &self.view);
                    }
                    _ => {}
                }
                Some(vec![])
            }
            KeyboardOwner::RewindPicker => Some(match self.rewind_picker.handle_key(key) {
                RewindPickerAction::Consumed => vec![],
                RewindPickerAction::Select(entry) => self.rewind_to(entry),
                RewindPickerAction::Fork(entry) => self.fork_to(entry),
                RewindPickerAction::Close => vec![],
            }),
            KeyboardOwner::ThemePicker => Some(match self.theme_picker.handle_key(key) {
                ThemePickerAction::Consumed => vec![],
                ThemePickerAction::Closed => vec![],
            }),
            KeyboardOwner::ModelPicker => Some(match self.model_picker.handle_key(key) {
                action if self.elsewhere.is_some() => self.pick_elsewhere(action),
                ModelPickerAction::Consumed => vec![],
                ModelPickerAction::Select(spec) => {
                    vec![Action::ChangeModel(spec)]
                }
                ModelPickerAction::AssignTier(spec, tier) => {
                    vec![Action::AssignTier(spec, tier)]
                }
                ModelPickerAction::UnassignTier(spec, tier) => {
                    vec![Action::UnassignTier(spec, tier)]
                }
                // Saved right here instead of going through an `Action`. A fold
                // only changes how the picker looks, and the writer lives here.
                ModelPickerAction::Folded => {
                    let slugs = self.model_picker.expanded_providers();
                    self.storage_writer
                        .persist(move |dir| persist_expanded_providers(dir, &slugs));
                    vec![]
                }
                ModelPickerAction::Login(slug) => {
                    self.model_picker.close();
                    let action = self.login_picker.open_for(self.storage.clone(), &slug);
                    self.handle_login_picker_action(action)
                }
                ModelPickerAction::Close => vec![],
            }),
            KeyboardOwner::LoginPicker => {
                let action = self.login_picker.handle_key(key);
                Some(self.handle_login_picker_action(action))
            }
            KeyboardOwner::McpPicker => Some(match self.mcp_picker.handle_key(key) {
                McpPickerAction::Consumed => vec![],
                McpPickerAction::Toggle {
                    server_name,
                    enabled,
                } => {
                    vec![Action::ToggleMcp(server_name, enabled)]
                }
                McpPickerAction::Close => vec![],
            }),
            KeyboardOwner::Permissions => {
                let action = self.permissions_picker.handle_key(key);
                Some(self.handle_permissions_action(action))
            }
            KeyboardOwner::Chat
                if sight.for_window && (key.code == KeyCode::Esc || key::QUIT.matches(key)) =>
            {
                Some(vec![])
            }
            KeyboardOwner::Chat => {
                if self.host_forms.comes_back(key) || self.holds_for_next(key) {
                    return Some(vec![]);
                }
                if let Some(actions) = self.plugin_key(key) {
                    return Some(actions);
                }
                if key::PLAN_TOGGLE.matches(key) && self.plan_toggle_ready() {
                    return Some(self.run_builtin(BuiltinAction::PlanToggle));
                }

                // The command palette is the host's overlay over the chat input, so it
                // is answered here with the rest of them rather than below the claims:
                // a plugin holding `<Tab>` or `<CR>` must not take them from the `/`
                // command the user is typing into.
                match self.dispatch_command_palette(key, sight, None) {
                    PaletteKey::Passthrough => None,
                    PaletteKey::Swallowed => Some(vec![]),
                    PaletteKey::Handled(actions) => Some(actions),
                    PaletteKey::Refused(refusal) => {
                        self.flash(refusal);
                        Some(vec![])
                    }
                }
            }
        }
    }

    /// Both ways into the login picker — its own keys, and Enter on a model
    /// picker row — land here, so the keys page always leaves as an `Action`.
    fn handle_login_picker_action(&mut self, action: LoginPickerAction) -> Vec<Action> {
        match action {
            LoginPickerAction::Consumed => vec![],
            LoginPickerAction::Close => vec![],
            LoginPickerAction::OpenUrl(url) => vec![Action::OpenUrl(url)],
            LoginPickerAction::Authenticated {
                model_spec,
                slug,
                url_changed,
            } => {
                let mut actions = if url_changed {
                    vec![Action::RefreshProvider { slug }]
                } else {
                    vec![]
                };
                actions.push(Action::ChangeModel(model_spec));
                actions.push(Action::RefreshModels);
                actions
            }
            LoginPickerAction::Configured { slug } => {
                vec![Action::RefreshProvider { slug }, Action::RefreshModels]
            }
        }
    }

    /// Ctrl keys pass the palette by, as they always did: `Ctrl+C` closes it
    /// and the rest belong to the input box and the built-in bindings. So does
    /// every key while the chat input is not what the keys reach: the `<Tab>` a
    /// plan form hands on must not complete a `/` command hidden behind it. So
    /// does ↑/↓ over an untouched recall, or a recalled command would trap the
    /// history walk in the palette it opens.
    ///
    /// The command an Enter would run is checked first, the way
    /// `maki.api.run_command` checks it, see [`send_refusal`], also for the
    /// plugins that wrote the text, see [`written_refusal`].
    fn dispatch_command_palette(
        &mut self,
        key: KeyEvent,
        sight: Sight,
        caller: Option<&PluginReach>,
    ) -> PaletteKey {
        if !self.input_focused() || is_ctrl(&key) {
            return PaletteKey::Passthrough;
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Down) && self.input_box.is_untouched_recall() {
            return PaletteKey::Passthrough;
        }
        if key.code == KeyCode::Enter
            && let Some(name) = self.command_palette.enter_target(&self.input_box.buffer)
        {
            let palette = &self.command_palette;
            let refusal = |plugin: &PluginReach| palette.resolve_for_plugin(&name, plugin).err();
            if let Some(refusal) = send_refusal(sight, caller, refusal)
                .or_else(|| written_refusal(&self.input_box.buffer, WRITTEN_COMMAND, refusal))
            {
                return PaletteKey::Refused(refusal);
            }
        }
        match self.command_palette.handle_key(key, &self.input_box.buffer) {
            CommandAction::Consumed => PaletteKey::Swallowed,
            CommandAction::Execute(cmd) => {
                // Commands act on the session, so the main chat comes to
                // front. Save the line first, then clear the box, or the
                // command would stay behind as the subagent chat's draft.
                if !cmd.args.is_empty() {
                    self.input_box.remember(cmd.line());
                }
                self.input_box.discard();
                self.set_active_chat(MAIN_CHAT);
                PaletteKey::Handled(self.execute_command(cmd, 0))
            }
            CommandAction::Complete(text) => {
                self.input_box.rewrite_input(&text);
                self.input_box.buffer.move_to_end();
                self.input_changed(InputWriter::Anyone);
                PaletteKey::Handled(vec![])
            }
            CommandAction::Passthrough => PaletteKey::Passthrough,
        }
    }

    /// While a turn runs the plan can still change under the form, and the
    /// form would take the keys the user is typing for the agent.
    fn plan_toggle_ready(&self) -> bool {
        self.state.mode == Mode::Plan && self.status != Status::Streaming
    }

    /// [`Self::run_action`] for a default key, which has no one to answer.
    pub(crate) fn run_builtin(&mut self, action: BuiltinAction) -> Vec<Action> {
        self.run_action(action, None).1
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
        match caller {
            Some(caller) if action.changes_input() => {
                self.write_for(caller, |app| app.run_builtin_action(action))
            }
            _ => self.run_builtin_action(action),
        }
    }

    /// Runs {write} for {writer}, who joins the writers of the text when it
    /// changed.
    fn write_for<T>(&mut self, writer: &PluginReach, write: impl FnOnce(&mut Self) -> T) -> T {
        let before = self.input_box.buffer.version();
        let written = write(self);
        self.input_box.buffer.written_by(writer, before);
        written
    }

    fn run_builtin_action(&mut self, action: BuiltinAction) -> (bool, Vec<Action>) {
        if self.elsewhere.is_some() && elsewhere::reach(action) == Reach::NotYet {
            self.flash(NOT_HERE_MSG.into());
            return (false, vec![]);
        }
        let handled = match action {
            BuiltinAction::FilePicker if self.elsewhere.is_some() => self.open_hosts_files(),
            BuiltinAction::FilePicker => {
                self.file_picker.open(&self.state.session.cwd);
                true
            }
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
                    self.plan_form.hide();
                } else if ready && !self.offer_plan_revision() {
                    // Nothing new on disk, so bring back the form for the plan
                    // the user already saw.
                    if self.state.plan.is_ready() {
                        self.open_prompt(|app| app.plan_form.toggle());
                    } else {
                        self.flash(FLASH_NO_PLAN.into());
                    }
                }
                ready
            }
            BuiltinAction::PlanEditor => {
                return match self.state.plan.path() {
                    Some(p) => (true, vec![Action::OpenEditor(p.to_path_buf())]),
                    None => {
                        self.flash(FLASH_NO_PLAN.into());
                        (false, vec![])
                    }
                };
            }
            BuiltinAction::EditInput => return (true, vec![Action::EditInputInEditor]),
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
                // Another host tells its models by itself.
                let is_here = self.elsewhere.is_none();
                let refresh = is_here.then_some(Action::RefreshModels);
                return (true, refresh.into_iter().collect());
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
        };
        (handled, vec![])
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
    /// 5. Global bindings, [`Self::dispatch_binding`] without a buffer.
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
    /// way back is `ev.fallback()`, which runs step 6, or the focused window's
    /// `recv` for its own buffer's binding, while the keys after it still wait.
    fn handle_key(&mut self, key: KeyEvent, sight: Sight, turn: &Turn) -> Vec<Action> {
        let key = if ctrl_h_is_backspace() {
            self.backspace_unless_bound(key)
        } else {
            key
        };
        self.clear_selection_unless_pending_copy();
        if !key::QUIT.matches(key) {
            self.quit_copied = false;
        }

        if key::SUSPEND.matches(key) && cfg!(unix) {
            return vec![Action::Suspend];
        }

        if let Some(actions) = self.dispatch_overlay(key, sight, turn) {
            return actions;
        }

        let pressed = Pressed::Key(key, sight);

        if self.dispatch_on_screen_windows(&pressed, turn) {
            return vec![];
        }

        if !self.reserved_by_host(key) && self.dispatch_binding(None, &pressed, turn) {
            return vec![];
        }

        self.handle_builtin_key(key, sight, self.sync_input_mode())
    }

    /// Asked at the key's turn, since a handler it waited for may have switched
    /// the mode or moved the keyboard.
    fn backspace_unless_bound(&mut self, key: KeyEvent) -> KeyEvent {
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
    fn has_active_binding(&mut self, key: KeyEvent) -> bool {
        let Some(key) = Key::from_event(key) else {
            return false;
        };
        let mode = self.sync_input_mode();
        let owner = self.keyboard_owner();
        let bound =
            |buffer: Option<&Arc<SharedBuf>>| self.keymap_reader.is_bound(key, mode, buffer);
        match owner {
            KeyboardOwner::FocusedFloat | KeyboardOwner::FocusedSplit => self
                .float_mgr
                .focused_buf()
                .is_some_and(|buf| bound(Some(&buf))),
            KeyboardOwner::Chat => {
                bound(None)
                    || self
                        .float_mgr
                        .on_screen_bufs()
                        .iter()
                        .any(|(id, buf)| bound(Some(buf)) || self.float_mgr.claims(*id, key))
            }
            _ => false,
        }
    }

    /// Step 6, also what `ev.fallback()` runs for a key.
    fn handle_builtin_key(&mut self, key: KeyEvent, sight: Sight, mode: InputMode) -> Vec<Action> {
        if let Some(actions) = self.handle_ctrl(key) {
            return actions;
        }

        if key::SCROLL_PAGE_UP.matches(key) {
            let page = self.chats[self.active_chat].page();
            self.active_chat().scroll(page);
            return vec![];
        }
        if key::SCROLL_PAGE_DOWN.matches(key) {
            let page = self.chats[self.active_chat].page();
            self.active_chat().scroll(-page);
            return vec![];
        }
        if key::SCROLL_BOTTOM.matches(key) {
            self.active_chat().enable_auto_scroll();
            return vec![];
        }

        self.handle_chat_key(key, sight, mode)
    }

    /// Step 2: the focused window's buffer bindings, then its `recv`. A
    /// focused window takes everything, so nothing is handed on.
    fn dispatch_focused_window(&mut self, pressed: &Pressed, turn: &Turn) {
        if let Some(buf) = self.float_mgr.focused_buf()
            && !self.dispatch_binding(Some(&buf), pressed, turn)
        {
            self.send_to_focused_window(pressed);
        }
    }

    /// A press no notation names is still spent on the window, see
    /// [`FloatManager::handle_focused_key`]. A hidden window keeps the focus,
    /// so a global binding's `ev.fallback()` must not reach it.
    fn send_to_focused_window(&self, pressed: &Pressed) -> bool {
        self.float_mgr.focused_on_screen()
            && match pressed {
                Pressed::Key(key, _) => self.float_mgr.handle_focused_key(*key),
                Pressed::Paste(text) => self.float_mgr.handle_paste(text),
            }
    }

    /// Step 3. Only keys reach a window's `keys` claims: a paste goes to a
    /// window's `recv` only while it is focused. A window of another host cannot
    /// keep the user from stopping a run.
    fn dispatch_on_screen_windows(&mut self, pressed: &Pressed, turn: &Turn) -> bool {
        let claim = match pressed {
            Pressed::Key(key, _) if self.elsewhere.is_some() && self.reserved_by_host(*key) => None,
            Pressed::Key(key, _) => Key::from_event(*key),
            Pressed::Paste(_) => None,
        };
        self.float_mgr.on_screen_bufs().iter().any(|(window, buf)| {
            self.dispatch_binding(Some(buf), pressed, turn)
                || claim.is_some_and(|key| self.float_mgr.take_claimed(*window, key))
        })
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
    fn reserved_by_host(&self, key: KeyEvent) -> bool {
        is_reserved(key) || (self.is_stoppable() && key.code == KeyCode::Esc)
    }

    /// Whether a plugin binding in {buffer}'s scope, or a global one when it is
    /// `None`, claimed {pressed}. The binding the keymap matched travels with the
    /// request, so one dropped on the Lua thread cannot leave this having
    /// consumed a key nothing will act on.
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
    fn dispatch_binding(
        &mut self,
        buffer: Option<&Arc<SharedBuf>>,
        pressed: &Pressed,
        _turn: &Turn,
    ) -> bool {
        let Some(key) = pressed.key().filter(|key| !key.is_reserved()) else {
            return false;
        };
        debug_assert!(!self.typeahead.holding(), "a bound press got past the wait");
        let mode = self.sync_input_mode();
        let mut hold = None;
        let claimed = self.keymap_reader.dispatch(key, mode, buffer, |ticket| {
            let mut ticket = ticket.with_input(self.snapshot_input());
            if let Pressed::Paste(text) = pressed {
                ticket = ticket.with_text(sanitize(text));
            }
            let pending = Hold::new(
                &ticket,
                self.keyboard_focus(),
                mode,
                pressed.clone(),
                self.input_at(),
            );
            let sent = self.lua_event_handle.run_keybind_callback(ticket);
            hold = sent.then_some(pending);
            sent
        });
        if let Some(hold) = hold {
            self.typeahead.hold(hold);
        }
        claimed
    }

    /// Everything the handler of {ticket} asked of the UI arrived before this,
    /// so the keys typed after it can go now.
    pub(crate) fn keybind_done(&mut self, ticket: u64) -> Vec<Action> {
        if !self.typeahead.held_by(ticket) {
            return vec![];
        }
        // The handler's window changes come on their own channel, so they land
        // before its held keys follow the keyboard.
        let _ = self.float_mgr.drain_commands();
        self.release_typeahead()
    }

    /// `ev.fallback()` from the handler of {ticket}. While a window has focus
    /// only its own bindings run, so the fallback is its `recv` and not the
    /// chat input hidden behind it.
    ///
    /// The press is only still around while it holds the keys typed after it
    /// and neither the keyboard nor the caret has moved. Any later and the
    /// key would land behind those keys, or somewhere the user never aimed
    /// it, like a `!` put in front of the draft.
    pub(crate) fn keybind_fallback(&mut self, ticket: u64) -> Vec<Action> {
        // The handler's window changes come on their own channel, so they land
        // before the focus is read.
        let _ = self.float_mgr.drain_commands();
        let focus = self.keyboard_focus();
        let input = self.input_at();
        let mode = self.sync_input_mode();
        let Some(mut pressed) = self.typeahead.take_fallback(ticket, focus, mode, &input) else {
            tracing::debug!(
                ticket,
                "ev.fallback() dropped: its key no longer holds the keys after it, or the keyboard, the mode, the cursor or the selection moved"
            );
            return vec![];
        };
        // A fallback acts as if nothing bound the key, and an unbound Ctrl+H is
        // Backspace here.
        if let Pressed::Key(key, _) = &mut pressed
            && ctrl_h_is_backspace()
        {
            *key = ctrl_h_to_backspace(*key);
        }
        if self.send_to_focused_window(&pressed) {
            return vec![];
        }
        let actions = match pressed {
            Pressed::Key(key, sight) => self.handle_builtin_key(key, sight, mode),
            Pressed::Paste(text) => {
                self.builtin_paste(&text);
                vec![]
            }
        };
        self.typeahead.fell_back(ticket, &input, self.input_at());
        actions
    }

    fn input_at(&self) -> InputAt {
        let buffer = &self.input_box.buffer;
        InputAt {
            version: buffer.version(),
            cursor: buffer.cursor_byte(),
            anchor: buffer.anchor(),
        }
    }

    fn release_typeahead(&mut self) -> Vec<Action> {
        let input = self.input_at();
        if self.typeahead.release(&input, self.keyboard_focus()) {
            self.flash(HELD_KEYS_DROPPED.to_owned());
        }
        self.replay_typeahead()
    }

    /// Replays the held keys up to the first one that hands the event loop
    /// actions, and returns those. An action can move the keyboard, like
    /// `/fork` to the new tab, so the event loop runs them before it asks for
    /// the rest, and the keys after them land where the user typed them.
    pub(crate) fn replay_typeahead(&mut self) -> Vec<Action> {
        while let Some((msg, sight, turn)) = self.typeahead.next() {
            let actions = self.handle_msg(msg, sight, &turn);
            if !actions.is_empty() {
                return actions;
            }
        }
        vec![]
    }

    /// The keys held for a key handler, for the tab the keyboard moves to.
    /// Replaying them here would send them, Enter and all, to a tab the user
    /// already left. They keep waiting there for the same handler, which is
    /// usually still at work on that tab after switching to it. Keys no
    /// handler holds any more replay there, see [`Self::replay_typeahead`].
    pub(crate) fn hand_typeahead_to(&mut self, to: &mut App) {
        // A modal or a prompt already open on that tab is not where these
        // keys were typed, so it must not take them.
        let focus = KeyboardFocus {
            prompts: None,
            ..to.keyboard_focus()
        };
        let input = to.input_at();
        to.typeahead
            .adopt(mem::take(&mut self.typeahead), focus, input);
    }

    fn tick_typeahead(&mut self) -> Dirty {
        if !self.typeahead.stale(|| self.keyboard_focus()) {
            return Dirty::NO;
        }
        let is_lost = self.typeahead.holds_for_window();
        let actions = self.release_typeahead();
        self.pending_actions.extend(actions);
        // The window may have taken those on their way, so they cannot be typed again.
        if is_lost {
            self.flash(HELD_KEYS_ABANDONED.to_owned());
        }
        Dirty::YES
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
    fn handle_chat_key(&mut self, key: KeyEvent, sight: Sight, mode: InputMode) -> Vec<Action> {
        if !self.chat_accepts_input() {
            return match key.code {
                KeyCode::Tab if !self.is_bash_input() => self.toggle_mode(),
                KeyCode::Esc => {
                    self.last_esc = None;
                    self.set_active_chat(MAIN_CHAT);
                    vec![]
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
                    self.handle_chat_key(key, sight, mode)
                }
                _ => vec![],
            };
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
            return vec![];
        }
        if is_ctrl(&key) {
            if key::POP_QUEUE.matches(key) {
                return self.run_builtin(BuiltinAction::PopQueue);
            } else if key::OPEN_EDITOR.matches(key) {
                return self.run_builtin(BuiltinAction::PlanEditor);
            } else if key::SEARCH.matches(key) {
                return self.run_builtin(BuiltinAction::Search);
            } else if key::FILE_PICKER.matches(key) {
                return self.run_builtin(BuiltinAction::FilePicker);
            } else if key::PASTE.matches(key) && self.paste_rx.is_empty() {
                self.start_clipboard_paste();
            } else if let InputAction::Changed = self.input_box.handle_key(key, mode) {
                self.input_changed(InputWriter::Anyone);
            }
            return vec![];
        }

        let working = self.active_chat_working();
        if working && key.code == KeyCode::Esc {
            self.input_box.buffer.deselect();
            return self.handle_esc(working);
        }
        match self.input_box.handle_key(key, mode) {
            InputAction::Submit => self
                .send_input(self.input_sending(), sight, None)
                .unwrap_or_else(|refusal| {
                    self.flash(refusal);
                    vec![]
                }),
            InputAction::Changed => {
                self.input_changed(InputWriter::Anyone);
                vec![]
            }
            InputAction::Passthrough(key) => {
                if key.code != KeyCode::Esc {
                    self.last_esc = None;
                }
                match key.code {
                    KeyCode::Up if working => {
                        self.active_chat().scroll(1);
                        vec![]
                    }
                    KeyCode::Down if working => {
                        self.active_chat().scroll(-1);
                        vec![]
                    }
                    KeyCode::Tab if !self.is_bash_input() => self.toggle_mode(),
                    KeyCode::Esc => self.handle_esc(working),
                    _ => vec![],
                }
            }
            InputAction::ContinueLine | InputAction::None => vec![],
        }
    }

    fn handle_esc(&mut self, working: bool) -> Vec<Action> {
        let in_subagent = !self.is_main_chat();
        let armed = self
            .last_esc
            .take()
            .is_some_and(|t| t.elapsed() < self.status_bar.flash_duration);
        if armed {
            return if in_subagent {
                self.handle_subagent_cancel()
            } else if working {
                self.handle_cancel()
            } else {
                self.open_rewind_picker()
            };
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
        vec![]
    }

    /// True while something goes on without the user. Once it turns false
    /// Maki waits on them, and that is when a finished turn notifies. It never
    /// blocks input: the bar spins and the session reads "working", but a new
    /// prompt still starts right away.
    ///
    /// The calls that owe a result count, so a task whose tab already closed leaves
    /// no idle gap. As one ends, the host says ahead that its result starts a run.
    pub(crate) fn is_working(&self) -> bool {
        if self.is_over() {
            return false;
        }
        self.runs_turn()
            || self.running_background_tasks().next().is_some()
            || !self.view.background.is_empty()
            || self.view.wakes && !self.holds_wakes()
    }

    /// Queued input counts as a turn. The agent loop starts its run by itself,
    /// and restored queue items never pass through `start_run`, so the status
    /// alone would miss them.
    fn runs_turn(&self) -> bool {
        self.in_turn() || !self.queue.is_empty()
    }

    /// Whether Esc has something to stop in the main chat.
    fn is_stoppable(&self) -> bool {
        self.in_turn() || self.awaits_wake()
    }

    /// Whether the host is about to start the run of a result, or did and the tab has yet to
    /// hear of it. Only a cancel of all stops that one, so it does not count while another
    /// client has a prompt queued, which would drop too.
    fn awaits_wake(&self) -> bool {
        let mut queued = self.view.queue.iter();
        self.view.wakes
            && !self.is_over()
            && !self.holds_wakes()
            && self.open_run().is_none()
            && queued.all(|queued| self.queue.is_own(queued))
    }

    fn status_motion(&self) -> Motion<'_> {
        Motion {
            working: self.is_working(),
            retry: self.retry_info.as_ref(),
            trouble: self.link_trouble(),
        }
    }

    /// Whether a result has to wait for the user, for a reason that the host cannot know.
    /// So the tab tells it, see [`TabQueue::sync_hold`]. The host knows its own asks, the
    /// queue and a rewind on its way.
    ///
    /// The user goes first at a form, and as long as there is text to recover after an
    /// agent error. A failed `--exit-on-done` turn ends the tab, which would only cut the
    /// run.
    ///
    /// [`TabQueue::sync_hold`]: crate::agent::shared_queue::TabQueue::sync_hold
    pub(super) fn holds_wakes(&self) -> bool {
        let is_at_a_form =
            self.pack_review.is_open() || self.plan_form_open() || self.float_mgr.needs_input();
        is_at_a_form
            || !self.recoverable_queue.is_empty()
            || self.exit_request == ExitRequest::Error
    }

    /// Background tasks of every open session. They all run in the one Lua
    /// host, which a quit or a reload ends.
    fn background_everywhere(&self) -> usize {
        self.background_here() + self.background_elsewhere
    }

    /// Those of this session that end with it. On another host they go on.
    pub(crate) fn background_here(&self) -> usize {
        match self.elsewhere {
            Some(_) => 0,
            None => self.running_background_tasks().count(),
        }
    }

    /// Flashes how many background tasks are {running}, if any, and says
    /// whether it did, so the caller holds off.
    fn warn_if_running(&mut self, running: usize, one: &str, many_suffix: &str) -> bool {
        if running == 0 {
            return false;
        }
        self.flash(count_phrase(running, one, many_suffix));
        true
    }

    /// With background tasks running, quitting takes a second press, the way
    /// Esc does.
    fn quit(&mut self) -> Vec<Action> {
        let running = self.background_everywhere();
        let armed = self
            .last_quit
            .take()
            .is_some_and(|t| t.elapsed() < self.status_bar.flash_duration);
        if !armed && self.warn_if_running(running, QUIT_ONE_RUNNING, QUIT_MANY_RUNNING_SUFFIX) {
            self.last_quit = Some(Instant::now());
            return vec![];
        }
        self.quit_with(ExitRequest::Success)
    }

    /// A press is easy to repeat, a typed command is not, so with background
    /// tasks running a reload takes the bang.
    fn reload(&mut self, force: bool) -> Vec<Action> {
        let running = self.background_everywhere();
        if !force && self.warn_if_running(running, RELOAD_ONE_RUNNING, RELOAD_MANY_RUNNING_SUFFIX) {
            return vec![];
        }
        self.quit_with(ExitRequest::Reload)
    }

    /// `/new` ends this session, and its background tasks with it. Only the
    /// tab's own count: other tabs keep running.
    fn start_new_session(&mut self, force: bool) -> Vec<Action> {
        let running = self.background_here();
        if !force && self.warn_if_running(running, NEW_ONE_RUNNING, NEW_MANY_RUNNING_SUFFIX) {
            return vec![];
        }
        self.reset_session()
    }

    /// `maki trust` lives outside the TUI, so without this a "not now" or a
    /// `.maki/` created mid-session is unrecoverable without quitting.
    fn trust_folder(&mut self) -> Vec<Action> {
        let Some(question) = self.trust.grantable().cloned() else {
            let reason = match self.trust {
                TrustState::Trusted => ALREADY_TRUSTED_MSG,
                _ => NOTHING_TO_TRUST_MSG,
            };
            self.flash(reason.into());
            return Vec::new();
        };
        if let Err(error) = project::grant(&self.storage, &question) {
            self.flash(error);
            return Vec::new();
        }
        if question.present.is_empty() {
            self.flash(TRUSTED_VACANT_MSG.into());
        } else {
            let covered: Vec<String> = question.present.iter().map(GatedFile::to_string).collect();
            self.flash(format!("{TRUSTED_PREFIX}{}", covered.join(", ")));
        }
        self.quit_with(ExitRequest::Reload)
    }

    /// An exit the user asks for goes now, never held by
    /// [`Self::awaits_background`].
    pub(crate) fn quit_with(&mut self, req: ExitRequest) -> Vec<Action> {
        self.save_input_history();
        self.exit_request = req;
        self.exit_on_done = None;
        vec![Action::ManualExit]
    }

    /// `--exit-on-done` holds a successful exit while work a run moved to the
    /// background is out: its result wakes a run, and that run's drain exits.
    /// A failed turn exits with its error. Once the deadline lapses the exit
    /// goes, the work stops with the process and the meta keeps its receipts.
    /// A result that is in still gets its run, unless that waits for a user. A compaction
    /// a plugin asked for goes on to its end, which says whether a result waits behind it.
    pub(crate) fn awaits_background(&self, now: Instant) -> bool {
        let has_result = self.view.wakes && !self.awaiting_input();
        let is_in_time = self.background_deadline.is_some_and(|until| now < until);
        self.exits_on_done()
            && self.exit_request == ExitRequest::Success
            && (has_result
                || self.open_run().is_some()
                || is_in_time && !self.view.background.is_empty())
    }

    pub(crate) fn exit_when_done(&mut self, background_wait: Option<Duration>) {
        self.exit_on_done = Some(ExitOnDone { background_wait });
    }

    pub(crate) fn exits_on_done(&self) -> bool {
        self.exit_on_done.is_some()
    }

    pub(crate) fn clear_exit_request(&mut self) {
        self.exit_request = ExitRequest::None;
    }

    fn sending(&self, text: &str, has_images: bool) -> Sending {
        if self.turn_awaits_auth() {
            return Sending::AuthRetry;
        }
        Sending::of(text, has_images)
    }

    pub(crate) fn handle_submit(&mut self, sub: Submission) -> Vec<Action> {
        let sending = self.sending(&sub.text, !sub.images.is_empty());
        let mut actions = self.retry_auth();
        actions.extend(match sending {
            Sending::AuthRetry | Sending::Nothing => vec![],
            Sending::Exit => self.quit(),
            Sending::Shell(prefix) => self.run_shell_line(prefix),
            // The palette passes by one with more arguments than it takes.
            Sending::Message if self.is_host_command(&sub.text) => self.run_on_host(sub.text),
            Sending::Message if self.is_main_chat() => self.submit_or_queue(sub.into()),
            Sending::Message => self.queue_for_subagent(sub.into()),
        });
        actions
    }

    fn run_shell_line(&mut self, prefix: ShellPrefix) -> Vec<Action> {
        // The shell belongs to the session, not to the subagent being watched,
        // so the main chat comes to front where the output lands.
        self.set_active_chat(MAIN_CHAT);
        let cmd = prefix.command.trim();
        if cmd == "cd" || cmd.starts_with("cd ") {
            self.flash(SHELL_CD_REFUSED_MSG.into());
        }
        let id = ShellId(mint_key().0);
        let line = typed_as(&prefix.command, prefix.visible);
        self.send_line(id.clone(), line.clone());
        vec![Action::ShellCommand {
            id,
            line,
            command: prefix.command,
            visible: prefix.visible,
        }]
    }

    fn handle_cancel(&mut self) -> Vec<Action> {
        let stops_wake = self.awaits_wake();
        let cancelled_run = self.queue_run();
        self.leave_run(cancelled_run);
        self.retry_info = None;
        self.close_all_overlays();
        self.finish_subagents(TaskOutcome::Cancelled, CANCELLED_TEXT);
        self.stop_shells();
        for chat in self.chats.iter_mut().filter(|c| c.plugin.is_none()) {
            chat.flush();
            chat.cancel_in_progress();
        }
        self.main_chat()
            .push(DisplayMessage::new(DisplayRole::Error, CANCEL_MSG.into()));
        let open = self.open_run().map(|record| record.run.clone());
        self.queue.cancel(open, stops_wake);
        // Its host may hear of the Esc only once a `/reload` is through.
        if let Some(mailbox) = self.live_mailbox() {
            match stops_wake {
                true => mailbox.drop_due(),
                false => mailbox.end_wake(),
            }
        }
        // Nothing is due for the user any more, so the next key meets an idle tab. If the
        // host could not stop it, its run still shows.
        self.view.wakes &= !stops_wake;
        self.recoverable_queue.clear();
        self.status = Status::Idle;
        vec![Action::CancelAgent {
            run_id: cancelled_run,
        }]
    }

    /// The tab stops following every run through `through`: what they still
    /// say draws nothing, see [`Self::follow`].
    fn leave_run(&mut self, through: u64) {
        self.run_id = self.run_id.max(through + 1);
        self.first_live = self.first_live.max(through + 1);
        self.root_cut = true;
    }

    fn handle_subagent_cancel(&mut self) -> Vec<Action> {
        let id = self.active_task_id();
        self.stop_task(&id).into_iter().collect()
    }

    /// `None` means the owner has no [`Overlay`] of its own, as for the plan
    /// form, the queue focus and the chat. A focused split shares the window
    /// manager with [`KeyboardOwner::FocusedFloat`], which alone lists it so
    /// it is closed and asked once.
    fn overlay(&self, owner: KeyboardOwner) -> Option<&dyn Overlay> {
        Some(match owner {
            KeyboardOwner::Alert => &self.alert_modal,
            KeyboardOwner::Permission => &self.permission_prompt,
            KeyboardOwner::HostForm => &self.host_forms,
            KeyboardOwner::PackReview => &self.pack_review,
            KeyboardOwner::Help => &self.help_modal,
            KeyboardOwner::Usage => &self.usage_modal,
            KeyboardOwner::Btw => &self.btw_modal,
            KeyboardOwner::FocusedFloat => &self.float_mgr,
            KeyboardOwner::Search => &self.search_modal,
            KeyboardOwner::FilePicker => &self.file_picker,
            KeyboardOwner::SessionPicker => &self.session_picker,
            KeyboardOwner::TaskPicker => &self.task_picker,
            KeyboardOwner::RewindPicker => &self.rewind_picker,
            KeyboardOwner::ThemePicker => &self.theme_picker,
            KeyboardOwner::ModelPicker => &self.model_picker,
            KeyboardOwner::LoginPicker => &self.login_picker,
            KeyboardOwner::McpPicker => &self.mcp_picker,
            KeyboardOwner::Permissions => &self.permissions_picker,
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
            KeyboardOwner::FilePicker => &mut self.file_picker,
            KeyboardOwner::SessionPicker => &mut self.session_picker,
            KeyboardOwner::TaskPicker => &mut self.task_picker,
            KeyboardOwner::RewindPicker => &mut self.rewind_picker,
            KeyboardOwner::ThemePicker => &mut self.theme_picker,
            KeyboardOwner::ModelPicker => &mut self.model_picker,
            KeyboardOwner::LoginPicker => &mut self.login_picker,
            KeyboardOwner::McpPicker => &mut self.mcp_picker,
            KeyboardOwner::Permissions => &mut self.permissions_picker,
            KeyboardOwner::PlanForm
            | KeyboardOwner::FocusedSplit
            | KeyboardOwner::Queue
            | KeyboardOwner::Chat => return None,
        })
    }

    fn overlays(&self) -> impl Iterator<Item = &dyn Overlay> {
        KeyboardOwner::iter().filter_map(|owner| self.overlay(owner))
    }

    pub fn any_overlay_open(&self) -> bool {
        self.overlays().any(Overlay::is_open)
    }

    pub(crate) fn awaiting_input(&self) -> bool {
        self.attention().is_some()
    }

    /// The most pressing prompt first. A permission prompt has a tool blocked
    /// on it, and a plan form only waits once its turn is over, while the
    /// package review takes the keys as soon as it opens.
    pub(crate) fn attention(&self) -> Option<Attention> {
        if let Some(tool) = self.permission_prompt.tool() {
            let tool = (!matches!(tool, maki_config::ToolKey::Wildcard))
                .then(|| normalize_preview(&tool.to_string()))
                .flatten();
            return Some(Attention::Permission { tool });
        }
        if !self.host_forms.is_empty() {
            return Some(Attention::Question);
        }
        if self.turn_awaits_auth() {
            return Some(Attention::Authentication);
        }
        if self.pack_review.is_open() {
            return Some(Attention::PackReview);
        }
        if self.plan_form_open() {
            return Some(Attention::PlanReady);
        }
        self.float_mgr.needs_input().then_some(Attention::Question)
    }

    pub fn has_modal_overlay(&self) -> bool {
        self.overlays()
            .any(|overlay| overlay.is_open() && overlay.is_modal())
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

    /// Every poller that feeds the screen, in one place and never in `view`;
    /// see [`crate::repaint`] for why.
    pub fn tick(&mut self) -> Dirty {
        self.ask_for_rows();
        // `|` never short-circuits: every poller must run on every tick.
        #[cfg(test)]
        let projected = self.tick_projection();
        #[cfg(not(test))]
        let projected = Dirty::NO;
        projected
            | self.tick_host_lists()
            | self.float_mgr.tick()
            | self.tick_typeahead()
            | self.tick_host_windows()
            | self.tick_edge_scroll()
            | self.tick_error_expiry()
            | self.poll_paste()
            | self.poll_mouse_paste()
            | self.btw_modal.poll()
            | self.status_bar.poll_branch_update()
            | self.status_bar.clear_expired_hint()
            | self.command_palette.refresh(&self.input_box.buffer)
            | self.mcp_picker.refresh()
            | self.model_picker.refresh()
            | self.hints.poll(self.hint_reader.load_full())
            | self.poll_input_rules()
            | Dirty::from(self.input_box.poll_decor())
            | self.tick_plan()
            | self.tick_file_picker()
            | self.tick_input_changed()
            | self.tick_background_moves()
            | Dirty::any(self.chats.iter_mut().map(Chat::tick))
    }

    pub(crate) fn open_alert(&mut self, message: String) {
        self.open_prompt(|app| app.alert_modal.open(message));
    }

    /// Every prompt opens through here. A prompt closed and opened again, or
    /// one replacing another of its kind, leaves the same ones up, and only
    /// the count tells the held keys it is not the prompt they were typed at,
    /// see [`Prompts`].
    fn open_prompt(&mut self, open: impl FnOnce(&mut Self)) {
        open(self);
        self.prompts_opened += 1;
    }

    fn toggle_prompt(&mut self, is_open: bool, toggle: impl FnOnce(&mut Self)) {
        if is_open {
            toggle(self);
        } else {
            self.open_prompt(toggle);
        }
    }

    /// What a tab nobody is looking at still owes the frame. Its floats have
    /// to drain, or a plugin writing to a window off screen would lose the
    /// output, and its plan form too, or a draft in a background tab would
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

    /// Rules hold for every session, so a background tab takes them up too
    /// and comes back to the front already matching them.
    fn poll_input_rules(&mut self) -> Dirty {
        let plugin_rules = self.input_rules_reader.load_full();
        let dirty = self.input_rules.poll(Arc::clone(&plugin_rules));
        if dirty == Dirty::YES {
            self.input_box
                .buffer
                .set_rules(RuleSet::with_plugins(&plugin_rules));
        }
        dirty
    }

    fn tick_file_picker(&mut self) -> Dirty {
        let (dirty, flash) = self.file_picker.tick();
        if let Some(flash) = flash {
            self.status_bar.flash(flash);
        }
        dirty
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
        ])
    }

    fn new_chat(&self, id: Option<&str>, name: String) -> Chat {
        Chat::new(self.state.session.id, id, name, self.ui_config.clone())
    }

    /// Has the host draw the rows of finished calls that came into view or were clicked.
    pub(super) fn ask_for_rows(&mut self) {
        for idx in 0..self.chats.len() {
            for RowAsk { call, click } in self.chats[idx].take_row_asks() {
                let child = self.maker_of(idx, &call);
                self.queue.draw_call(ToolCallId(call), child, click);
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

    /// Marks the subagent chats of the turn that are still running as ended.
    fn finish_subagents(&mut self, outcome: TaskOutcome, text: &str) {
        for (_, idx) in self.chat_index.drain() {
            if !self.chats[idx].is_finished() {
                self.chats[idx].mark_finished(outcome, text);
            }
        }
    }

    /// Terminalizes every tool left in progress when a turn ends, sparing
    /// shell commands that outlive the agent.
    fn terminalize_turn(&mut self, message: &str) {
        self.finish_subagents(TaskOutcome::Error, ERROR_TEXT);
        let shells = self.running_shell_rows();
        self.chats[MAIN_CHAT].fail_in_progress_except(message.into(), &shells);
        for chat in self.chats.iter_mut().skip(1).filter(|c| c.plugin.is_none()) {
            chat.fail_in_progress_with_message(message.into());
        }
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
    fn route_text_paste(&mut self, text: &str, turn: &Turn) {
        let text = &normalize_line_endings(text);
        match self.keyboard_owner() {
            KeyboardOwner::Alert
            | KeyboardOwner::PackReview
            | KeyboardOwner::PlanForm
            | KeyboardOwner::Help
            | KeyboardOwner::Usage
            | KeyboardOwner::Btw
            | KeyboardOwner::Queue => {}
            KeyboardOwner::Permission => self.permission_prompt.handle_paste(text),
            KeyboardOwner::HostForm => self.host_forms.handle_paste(text),
            KeyboardOwner::FocusedFloat | KeyboardOwner::FocusedSplit => {
                self.dispatch_focused_window(&Pressed::Paste(text.to_owned()), turn);
            }
            KeyboardOwner::Search => {
                self.search_modal.handle_paste(text);
                self.refresh_search_matches();
            }
            KeyboardOwner::FilePicker => self.file_picker.handle_paste(text),
            KeyboardOwner::SessionPicker => self.session_picker.handle_paste(text),
            KeyboardOwner::TaskPicker => self.task_picker.handle_paste(text),
            KeyboardOwner::RewindPicker => self.rewind_picker.handle_paste(text),
            KeyboardOwner::ThemePicker => self.theme_picker.handle_paste(text),
            KeyboardOwner::ModelPicker => self.model_picker.handle_paste(text),
            KeyboardOwner::LoginPicker => self.login_picker.handle_paste(text),
            KeyboardOwner::McpPicker => self.mcp_picker.handle_paste(text),
            KeyboardOwner::Permissions => self.permissions_picker.handle_paste(text),
            KeyboardOwner::Chat => {
                let pressed = Pressed::Paste(text.to_owned());
                if !self.dispatch_on_screen_windows(&pressed, turn)
                    && !self.dispatch_binding(None, &pressed, turn)
                {
                    self.builtin_paste(text);
                }
            }
        }
    }
}

/// Alt is kept, so Alt+Backspace still deletes a word.
fn ctrl_h_to_backspace(mut key: KeyEvent) -> KeyEvent {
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
