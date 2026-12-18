use std::cell::Cell;
use std::collections::HashMap;
use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use maki_agent::agent::SessionExport;
use maki_agent::{Envelope, SubagentInfo, TaskEnd, Transcript};
use maki_protocol::Viewport;
use maki_storage::id::MakiId;
use mlua::{Lua, RegistryKey, Result as LuaResult, Value};
use serde::de::DeserializeOwned;
use strum::{EnumString, VariantNames};
use tokio::sync::mpsc::UnboundedSender;

use crate::api::ui::calls::{self, CallReply, PendingCall};
use crate::api::ui::float::OpenedFloat;
use crate::api::ui::marks::Mark;
use crate::api::ui::wire::{Routed, UiTarget};
use crate::api::util::convert::json_to_lua;
use crate::api::util::pair::{Pair, try_pair};
use crate::key::Key;
use crate::plugin_permissions::{Permission, PluginReach};
use crate::runtime::Lineage;

pub const NO_UI_ERR: &str = "no interactive UI attached";
pub(crate) const UI_DROPPED_ERR: &str = "ui event loop dropped the request";
pub(crate) const PLUGIN_LOADING_ERR: &str =
    "not available while a plugin loads: call it from a callback";

/// Text in the chat input is what the user's Enter sends.
const EDITS_TEXT: &[Permission] = &[
    Permission::Input,
    Permission::Agent,
    Permission::SessionWrite,
];
const ROW_REFINE: &str = "refine";
const ROW_CLEAR_AND_IMPLEMENT: &str = "clear_and_implement";
const ROW_IMPLEMENT: &str = "implement";

#[derive(Clone)]
pub struct LuaCommandInfo {
    pub name: Arc<str>,
    pub description: Arc<str>,
    pub plugin: Arc<str>,
    /// The handler runs with this, so a plugin calling it through
    /// `maki.api.run_command` must reach as far. Otherwise it could borrow
    /// this plugin's reach and pick the arguments.
    pub reach: PluginReach,
    pub max_args: usize,
}

#[derive(Clone, Default)]
pub struct LuaCommandSnapshot {
    pub commands: Vec<LuaCommandInfo>,
    pub generation: u64,
}

#[derive(Clone)]
pub struct LuaCommandReader(Arc<ArcSwap<LuaCommandSnapshot>>);

impl LuaCommandReader {
    pub fn empty() -> Self {
        Self(Arc::new(ArcSwap::from_pointee(
            LuaCommandSnapshot::default(),
        )))
    }

    pub fn from_commands(commands: Vec<LuaCommandInfo>) -> Self {
        Self(Arc::new(ArcSwap::from_pointee(LuaCommandSnapshot {
            commands,
            generation: 1,
        })))
    }

    pub fn load(&self) -> arc_swap::Guard<Arc<LuaCommandSnapshot>> {
        self.0.load()
    }
}

pub(crate) struct LuaCommandWriter {
    store: Arc<ArcSwap<LuaCommandSnapshot>>,
    generation: AtomicU64,
}

impl LuaCommandWriter {
    pub fn new() -> (Self, LuaCommandReader) {
        let inner = Arc::new(ArcSwap::from_pointee(LuaCommandSnapshot::default()));
        (
            Self {
                store: Arc::clone(&inner),
                generation: AtomicU64::new(0),
            },
            LuaCommandReader(inner),
        )
    }

    pub fn publish(&self, commands: Vec<LuaCommandInfo>) {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.store.store(Arc::new(LuaCommandSnapshot {
            commands,
            generation,
        }));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HintEntry {
    pub plugin: Arc<str>,
    /// `None` shows in every tab.
    pub session: Option<MakiId>,
    pub spans: Vec<(String, String)>,
}

pub type HintEntries = Vec<HintEntry>;

/// One status bar segment a plugin asked for. The id names it, so a plugin
/// updates and removes its own segments exactly.
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentEntry {
    pub plugin: Arc<str>,
    pub id: String,
    /// `None` shows in every tab.
    pub session: Option<MakiId>,
    pub text: String,
    pub style: String,
}

/// One snapshot of what plugins asked the status bar to show: their key
/// hints and their segments. Plugin-keyed on the way in, flattened here in
/// plugin order, so every tab renders the same spans.
#[derive(Clone, Default)]
pub struct HintSnapshot {
    pub entries: HintEntries,
    /// The segments, rendered as `[ text ]` on the right of the bar.
    pub segments: Vec<SegmentEntry>,
}

impl HintSnapshot {
    /// A plugin's hint for this session takes the place of its every-tab
    /// hint here. A plugin often sets both, one from a keymap and one from a
    /// tool call, and the tab would show it twice otherwise.
    pub fn visible_in(&self, session: MakiId) -> impl Iterator<Item = &HintEntry> {
        self.entries
            .iter()
            .filter(move |entry| match entry.session {
                Some(owner) => owner == session,
                None => !self
                    .entries
                    .iter()
                    .any(|other| other.plugin == entry.plugin && other.session == Some(session)),
            })
    }

    /// The segments of this session, with the every-tab ones of a plugin
    /// left out when that plugin has a segment for this session: the same
    /// rule the hints follow.
    pub fn visible_segments(&self, session: MakiId) -> impl Iterator<Item = &SegmentEntry> {
        self.segments
            .iter()
            .filter(move |entry| match entry.session {
                Some(owner) => owner == session,
                None => !self.segments.iter().any(|other| {
                    other.plugin == entry.plugin
                        && other.id == entry.id
                        && other.session == Some(session)
                }),
            })
    }
}

#[derive(Clone)]
pub struct HintReader(Arc<ArcSwap<HintSnapshot>>);

impl HintReader {
    pub fn empty() -> Self {
        Self(Arc::new(ArcSwap::from_pointee(HintSnapshot::default())))
    }

    /// Full `Arc` rather than a `Guard`: the UI keeps the last one alive to
    /// compare identity against the next, which is how it notices a publish.
    pub fn load_full(&self) -> Arc<HintSnapshot> {
        self.0.load_full()
    }
}

/// Publishing end of a plugin's status hints, owned by the Lua thread.
pub(crate) struct HintWriter {
    store: Arc<ArcSwap<HintSnapshot>>,
}

impl HintWriter {
    pub fn new() -> (Self, HintReader) {
        let inner = Arc::new(ArcSwap::from_pointee(HintSnapshot::default()));
        (
            Self {
                store: Arc::clone(&inner),
            },
            HintReader(inner),
        )
    }

    pub fn publish(&self, entries: HintEntries, segments: Vec<SegmentEntry>) {
        self.store
            .store(Arc::new(HintSnapshot { entries, segments }));
    }
}

pub(crate) struct CommandEntry {
    pub handler: RegistryKey,
    pub description: Arc<str>,
    pub reach: PluginReach,
    pub max_args: usize,
}

pub(crate) type CommandHandlerMap = HashMap<Arc<str>, HashMap<Arc<str>, CommandEntry>>;

pub(crate) fn publish_command_snapshot(map: &CommandHandlerMap, writer: &LuaCommandWriter) {
    let commands = map
        .iter()
        .flat_map(|(plugin, cmds)| {
            cmds.iter().map(move |(name, entry)| LuaCommandInfo {
                name: Arc::clone(name),
                description: Arc::clone(&entry.description),
                plugin: Arc::clone(plugin),
                reach: entry.reach.clone(),
                max_args: entry.max_args,
            })
        })
        .collect();
    writer.publish(commands);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    Abs(u16),
    Percent(u16),
}

impl Dimension {
    pub fn resolve(self, total: u16) -> u16 {
        match self {
            Self::Abs(n) => n,
            Self::Percent(p) => (total as u32 * p as u32 / 100) as u16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Anchor {
    #[default]
    NW,
    NE,
    SW,
    SE,
    /// The cell the chat input caret is drawn in. Named after the widget,
    /// because a window can hold a caret of its own.
    InputCaret,
}

impl Anchor {
    pub fn parse(s: &str) -> Self {
        match s {
            "NE" => Self::NE,
            "SW" => Self::SW,
            "SE" => Self::SE,
            "input_caret" => Self::InputCaret,
            _ => Self::NW,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Border {
    None,
    Single,
    Double,
    #[default]
    Rounded,
}

impl Border {
    pub fn parse(s: &str) -> Self {
        match s {
            "none" => Self::None,
            "single" => Self::Single,
            "double" => Self::Double,
            _ => Self::Rounded,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Split {
    #[default]
    None,
    Above,
    Below,
    Left,
    Right,
    Panel,
}

/// The renderer and layout read `Axis` rather than matching on `Split`, so a
/// new direction never needs a new match arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    /// Reserves rows: a band on the top or bottom edge.
    Vertical,
    /// Reserves columns: a band on the left or right edge.
    Horizontal,
}

/// `at_start` means the top or left edge, otherwise the bottom or right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    pub axis: Axis,
    pub at_start: bool,
}

impl Split {
    pub fn parse(s: &str) -> Self {
        match s {
            "above" => Self::Above,
            "below" => Self::Below,
            "left" => Self::Left,
            "right" => Self::Right,
            "panel" => Self::Panel,
            _ => Self::None,
        }
    }

    /// The one place a direction turns into geometry, so the mapping lives in a
    /// single spot. `None` means the split is off.
    pub fn edge(self) -> Option<Edge> {
        Some(match self {
            Self::None | Self::Panel => return None,
            Self::Above => Edge {
                axis: Axis::Vertical,
                at_start: true,
            },
            Self::Below => Edge {
                axis: Axis::Vertical,
                at_start: false,
            },
            Self::Left => Edge {
                axis: Axis::Horizontal,
                at_start: true,
            },
            Self::Right => Edge {
                axis: Axis::Horizontal,
                at_start: false,
            },
        })
    }

    /// Every real direction, in carve order: columns before rows. Callers loop
    /// over this so they stay exhaustive without a match. It is hand-written, so
    /// `all_lists_exactly_the_edge_bearing_variants` keeps it honest.
    pub const ALL: [Split; 4] = [Split::Left, Split::Right, Split::Above, Split::Below];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TitlePos {
    #[default]
    Left,
    Center,
    Right,
}

impl TitlePos {
    pub fn parse(s: &str) -> Self {
        match s {
            "center" => Self::Center,
            "right" => Self::Right,
            _ => Self::Left,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloatConfig {
    pub width: Dimension,
    pub height: Dimension,
    pub row: Option<i16>,
    pub col: Option<i16>,
    pub anchor: Anchor,
    pub border: Border,
    pub title: String,
    pub title_pos: TitlePos,
    pub footer: Vec<(String, String)>,
    pub zindex: u16,
    pub cursor_line: bool,
    pub reserved_bottom: usize,
    pub reserved_top: usize,
    pub split: Split,
    pub order: u16,
    pub visible: bool,
    pub needs_input: bool,
    /// Opt in to corner stacking: the UI offsets this window past the other
    /// stacked windows sharing its anchor. Open time only, so no patch field.
    pub stack: bool,
    /// The keys this window takes while it is on screen without being
    /// focused, parsed from the same notation `maki.keymap.set` reads. A
    /// focused window is handed every key and declares none. Open time only,
    /// so no patch field: the list the user sees in the footer is the list
    /// the window opened with, and it dies with the window.
    pub keys: Vec<Key>,
}

impl Default for FloatConfig {
    fn default() -> Self {
        Self {
            width: Dimension::Percent(60),
            height: Dimension::Percent(70),
            row: None,
            col: None,
            anchor: Anchor::default(),
            border: Border::default(),
            title: String::new(),
            title_pos: TitlePos::default(),
            footer: Vec::new(),
            zindex: 50,
            cursor_line: false,
            reserved_bottom: 0,
            reserved_top: 0,
            split: Split::None,
            order: 50,
            visible: true,
            needs_input: false,
            stack: false,
            keys: Vec::new(),
        }
    }
}

macro_rules! apply_opt {
    ($self:ident, $patch:ident, $($field:ident),+ $(,)?) => {
        $(if let Some(v) = $patch.$field { $self.$field = v; })+
    };
}

impl FloatConfig {
    pub fn apply_patch(&mut self, patch: FloatConfigPatch) {
        apply_opt!(
            self,
            patch,
            width,
            height,
            row,
            col,
            anchor,
            border,
            title,
            title_pos,
            footer,
            zindex,
            cursor_line,
            reserved_bottom,
            reserved_top,
            split,
            order,
            visible,
            needs_input
        );
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FloatConfigPatch {
    pub width: Option<Dimension>,
    pub height: Option<Dimension>,
    pub row: Option<Option<i16>>,
    pub col: Option<Option<i16>>,
    pub anchor: Option<Anchor>,
    pub border: Option<Border>,
    pub title: Option<String>,
    pub title_pos: Option<TitlePos>,
    pub footer: Option<Vec<(String, String)>>,
    pub zindex: Option<u16>,
    pub cursor_line: Option<bool>,
    pub reserved_bottom: Option<usize>,
    pub reserved_top: Option<usize>,
    pub split: Option<Split>,
    pub order: Option<u16>,
    pub visible: Option<bool>,
    pub needs_input: Option<bool>,
}

pub enum WinEvent {
    Key { key: Key },
    Resize { width: u16, height: u16 },
    Paste { text: String },
    Close,
}

pub enum WinCommand {
    SetConfig(FloatConfigPatch),
    SetCursor(usize),
    SetVisible(bool),
    Close,
}

pub enum SessionRequest {
    List,
    Live,
    Current,
    /// UI-mode fallback for `maki.session.read` when no headless host answers
    /// for the session — the UI resolves the id and returns a
    /// `session_snapshot_json` payload, or [`crate::SessionSnapshot::stored`]
    /// for an id no tab has open. Headless hosts register each session they
    /// run instead, so `read` doesn't need a UI.
    Read {
        id: Option<String>,
    },
    /// {transcript} is parsed but not validated yet. The UI lays it over the
    /// focused tab's blank session, the one place that decides a new
    /// session's defaults, and answers what is wrong with it. Without
    /// {prompt} or {focus} it is only stored, otherwise it opens in a tab.
    New {
        transcript: Box<Transcript>,
        prompt: Option<String>,
        focus: bool,
    },
    Prompt {
        id: Option<String>,
        text: String,
    },
    Focus {
        id: String,
    },
    Delete {
        id: String,
    },
    /// Plan or build, for the live session {id} names: a plan form row fires
    /// for the session its plan belongs to, which is not always the focused
    /// one.
    SetMode {
        id: Option<String>,
        mode: String,
    },
    SetTitle {
        id: String,
        title: String,
    },
}

pub enum TaskRequest {
    List,
    Focus { id: String },
    Remove { id: String },
    Stop { id: String, session: String },
}

pub enum ModelRequest {
    Get,
    Available,
    Set {
        spec: Option<String>,
        thinking: Option<String>,
        fast: Option<bool>,
        /// `Some(Some(n))` sets a per-session override, `Some(None)` clears it.
        context_window: Option<Option<u32>>,
    },
}

/// The plan surface `maki.plan` drives. Plan state is per session, so every
/// request names one, and `None` means the focused session.
pub enum PlanRequest {
    /// Snapshot of the current plan: `{ mode, path, content, ready }`.
    Read { session: Option<String> },
}

impl PlanRequest {
    pub fn session(&self) -> Option<&str> {
        match self {
            Self::Read { session } => session.as_deref(),
        }
    }
}

/// The built-in outcome a plan form row names, which only the host can run.
/// A row may carry one, a plugin handler, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanRowAction {
    Refine,
    ClearAndImplement,
    Implement,
}

impl PlanRowAction {
    /// The `action` tag a row carries in Lua.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Refine => ROW_REFINE,
            Self::ClearAndImplement => ROW_CLEAR_AND_IMPLEMENT,
            Self::Implement => ROW_IMPLEMENT,
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            ROW_REFINE => Some(Self::Refine),
            ROW_CLEAR_AND_IMPLEMENT => Some(Self::ClearAndImplement),
            ROW_IMPLEMENT => Some(Self::Implement),
            _ => None,
        }
    }
}

/// One row of the plan form menu. The host proposes its built-in rows and the
/// `ui.plan_form.actions` chain hands back the list the form draws.
///
/// `id` is what a layer targets a row by, so reordering or relabelling a row
/// never moves its handler. A row with a `plugin` runs that plugin's handler
/// first, and its `action` after, unless the handler said otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFormRow {
    pub id: String,
    pub label: String,
    pub desc: String,
    /// The host outcome the row falls through to, if any.
    pub action: Option<PlanRowAction>,
    /// The plugin whose handler is stashed for this row, `None` on a pure
    /// host row. Picking one names it, so its jobs and its log lines land on
    /// the plugin that wrote it.
    pub plugin: Option<Arc<str>>,
}

/// What became of a pick on a plan form row that carries a plugin handler.
/// A veto says nothing to the user, while a failure is the user pressing a
/// key and getting neither the handler nor the built-in outcome the row
/// promised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanActionOutcome {
    /// The handler ran, and the row's built-in action follows.
    Proceed,
    /// The handler ran and answered `false`, so the action is deliberately
    /// dropped.
    Vetoed,
    /// The handler failed, ran out of its window, or was never reached at
    /// all.
    Failed,
}
/// The menu one draft's chain answered with. `generation` is the request
/// number the UI asked with, and the form echoes it back on a pick, so a pick
/// from a menu a newer draft replaced cannot reach that draft's handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanMenu {
    pub generation: u64,
    pub rows: Vec<PlanFormRow>,
}

/// Offsets are flat byte counts into the whole input, newlines counted as one
/// byte each, because Lua indexes strings by byte.
#[derive(Debug)]
pub struct TextEdit {
    pub start: usize,
    pub stop: usize,
    pub text: String,
}

impl TextEdit {
    pub fn changes_text(&self) -> bool {
        self.start != self.stop || !self.text.is_empty()
    }
}

pub struct InputEdit {
    /// All planned against the value at {version}, and applied together as
    /// one change.
    pub edits: Vec<TextEdit>,
    /// Where to leave the cursor, in the value the edits produce. The end of
    /// the text of the edit with the highest start when absent, or where the
    /// cursor is now when {edits} is empty.
    pub cursor: Option<usize>,
    /// Selects from here to the cursor, counted like {cursor}. Nothing stays
    /// selected when absent.
    pub anchor: Option<usize>,
    /// The value counter the reader was handed. Required, because an optional
    /// guard makes the shortest call the unguarded one.
    pub version: u64,
    /// Refuses any {version} but the current one instead of mapping the edits
    /// past what changed since.
    pub strict: bool,
    /// The tab the offsets were read from, refused once another is focused.
    /// Required for the same reason as {version}.
    pub session_id: String,
    /// What the edit may change, checked on the UI side, which alone knows
    /// the text the edits land on. Its owner rides along on the
    /// `InputChanged` this edit fires, so one input plugin can tell another's
    /// writes from its own, and owns {marks}.
    pub caller: PluginReach,
    /// Counted in the value the edits produce, like {cursor}, and placed in
    /// the same change as the text, so no frame shows one without the other.
    pub marks: Option<InputMarks>,
}

/// Everything a plugin's namespace {ns} holds from now on.
pub struct InputMarks {
    pub ns: String,
    pub marks: Vec<Mark>,
}

/// Marks planned against the value at {version} of the input of
/// {session_id}, which guard them like they guard an [`InputEdit`].
pub struct InputDecorate {
    pub version: u64,
    pub session_id: String,
    pub plugin: Arc<str>,
    pub marks: InputMarks,
}

/// Sends the input of {session_id} the way Enter does, only while it still
/// holds {version}.
pub struct InputSubmit {
    pub version: u64,
    pub session_id: String,
    /// What the send may reach, checked on the UI side, which alone knows
    /// what Enter would do with the text.
    pub caller: PluginReach,
}

pub enum InputRequest {
    Read,
    Edit(InputEdit),
    Decorate(InputDecorate),
    Submit(InputSubmit),
}

pub type UiReply = Result<serde_json::Value, String>;

/// Viewport of the focused chat transcript, zero-based like the rest of the
/// UI; `maki.fn.winsaveview` is what puts it in Vim's 1-based shape.
pub type WinView = Viewport;

/// Lua sees these through `maki.ui.action` as the snake_case variant
/// names, so renaming a variant breaks user configs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumString, VariantNames)]
#[strum(serialize_all = "snake_case")]
pub enum BuiltinAction {
    FilePicker,
    Search,
    Help,
    PlanToggle,
    PlanEditor,
    EditInput,
    PopQueue,
    PrevChat,
    NextChat,
    ModelPicker,
    InputRaw,
    Undo,
    Redo,
    HistoryPrev,
    HistoryNext,
    Newline,
    /// Moves the main chat's movable running calls to the background.
    Background,
}

impl BuiltinAction {
    /// The built-ins that change the chat input. A plugin runs them only
    /// with `input`, like an edit, and the text they leave is the plugin's.
    /// Switching chats is not one of them: it shows another chat's own draft.
    pub fn changes_input(self) -> bool {
        self.needs().contains(&Permission::Input)
    }

    /// What a plugin needs to run this through `maki.ui.action`, the same
    /// price as the API that does the same thing. Matched without a fallback,
    /// so a new action has to be priced before it builds.
    ///
    /// Most actions open something the user then sees and drives, or move
    /// focus like `maki.task.focus`, so they are open. The plan form only
    /// shows, and the user decides there. Popping the queue throws away a
    /// prompt the user wrote, with nobody asked. An edit of the chat input
    /// needs what `maki.ui.input_edit` needs to change the text.
    pub fn needs(self) -> &'static [Permission] {
        match self {
            Self::FilePicker
            | Self::Search
            | Self::Help
            | Self::PlanToggle
            | Self::PlanEditor
            | Self::EditInput
            | Self::PrevChat
            | Self::NextChat
            | Self::ModelPicker
            | Self::InputRaw => &[],
            Self::PopQueue => &[Permission::SessionWrite],
            Self::Undo | Self::Redo | Self::HistoryPrev | Self::HistoryNext | Self::Newline => {
                EDITS_TEXT
            }
            // Each moved call's result wakes the chat and costs a turn, the
            // price of `notify{ wake = true }`.
            Self::Background => &[Permission::Agent],
        }
    }
}

/// What the plugin host asks of the in-process UI. Plugin UI travels in its
/// wire shape. The in-process float client folds float requests as the host
/// makes them and hands the event loop each window it opens, and the rest
/// comes as [`UiAction::Ui`]. The other variants are host requests the TUI
/// answers until the host owns sessions (WP14). Every answer goes back by
/// call id through a [`CallReply`].
pub enum UiAction {
    Ui(Box<Routed>),
    /// A plugin window to put in the tab of its session.
    OpenFloat(Box<OpenedFloat>),
    Flash(String),
    SetWindowTitle(String),
    OpenEditor {
        path: PathBuf,
        reply_tx: CallReply<i32>,
    },
    Session {
        req: SessionRequest,
        reply_tx: CallReply<UiReply>,
    },
    /// `maki.session.export` and `messages`: a live tab answers from memory,
    /// unsaved messages included, any other id from disk. Typed rather than
    /// JSON, with the messages shared, so neither the UI thread nor the Lua
    /// thread copies them.
    ExportSession {
        id: MakiId,
        reply_tx: CallReply<Result<SessionExport, String>>,
    },
    Model {
        req: ModelRequest,
        reply_tx: CallReply<UiReply>,
    },
    /// Usage from the focused session's live provider, the same instance
    /// `/usage` reads, so key rotation and retries are already accounted for.
    ProviderUsage {
        slug: String,
        reply_tx: CallReply<UiReply>,
    },
    Plan {
        req: PlanRequest,
        reply_tx: CallReply<UiReply>,
    },
    Input {
        req: InputRequest,
        reply_tx: CallReply<UiReply>,
    },
    Task {
        req: TaskRequest,
        reply_tx: CallReply<UiReply>,
    },
    WinSaveView {
        reply_tx: CallReply<WinView>,
    },
    WinRestView {
        scroll_top: u32,
    },
    /// `reply_tx` answers whether the action did anything, which is what lets
    /// a key handler try one action and fall back to another.
    Builtin {
        action: BuiltinAction,
        caller: PluginReach,
        reply_tx: CallReply<bool>,
    },
    /// The handler of the keystroke with this ticket id returned. It comes
    /// after everything the handler asked of the UI, so the keys typed after
    /// that keystroke can go.
    KeybindDone(u64),
    /// The handler of the keystroke with this ticket id called
    /// `ev.fallback()`: run what the host itself does for that key, before
    /// the keys typed after it.
    KeybindFallback(u64),
    /// The plugin of this name was unloaded, or a fresh load of it starts, so
    /// whatever it left in the UI has to go.
    PluginUnloaded(Arc<str>),
    /// `reply_tx` answers whether {cmdline} resolved to a known command, not
    /// how the command itself went: `/compact` streams for a minute, and the
    /// Lua caller must not park for that long.
    RunCommand {
        cmdline: String,
        depth: u8,
        /// Checked on the UI side, since only the UI knows what each command
        /// can reach.
        caller: PluginReach,
        reply_tx: CallReply<Result<(), String>>,
    },
    /// An event from a subagent session a plugin opened on a chat session,
    /// which shows it as a task. A tab keeps its channels across `/new`, so
    /// the chat session id is the only way to tell if the tab still shows the
    /// session that owns it.
    PluginTaskEvent {
        session: MakiId,
        plugin: Arc<str>,
        envelope: Box<Envelope>,
    },
    PluginTaskOpened {
        session: MakiId,
        plugin: Arc<str>,
        info: Box<SubagentInfo>,
    },
    /// How moved call `id` ended, when its final reply cannot say. A stopped
    /// call's reply often reads as a failure, since its process was killed,
    /// so `Cancelled` comes first. A `Lost` call never replies at all.
    PluginTaskEnded {
        session: MakiId,
        id: String,
        end: TaskEnd,
    },
    /// A plugin-owned transcript item for one chat session: `running` creates
    /// or re-titles it, `done` / `failed` closes it. The `id` is already
    /// plugin-scoped.
    ChatItem {
        session: MakiId,
        item: ChatItem,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatItemStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct ChatItem {
    pub id: Arc<str>,
    pub label: Arc<str>,
    pub title: String,
    pub status: ChatItemStatus,
    pub detail: Option<String>,
}

// Lives on the Lua thread so `ui_roundtrip` can consult it without threading
// a handle through every `#[ctx]` sender.
thread_local! {
    static PLUGIN_LOADING: Cell<bool> = const { Cell::new(false) };
}

/// Hand an action to the UI event loop. A closed channel and a missing sender
/// mean the same thing: nobody is there to run it. The loop closes the
/// channel once it stops draining, before its teardown runs `SessionEnd`.
pub(crate) fn ui_send(
    tx: Option<&UnboundedSender<UiAction>>,
    action: UiAction,
) -> Result<(), &'static str> {
    tx.ok_or(NO_UI_ERR)?.send(action).map_err(|_| NO_UI_ERR)
}

/// Whether an action sent now would reach an event loop, for a call that must
/// refuse before doing anything a missing UI would leave half done.
pub(crate) fn ui_reachable(tx: Option<&UnboundedSender<UiAction>>) -> bool {
    tx.is_some_and(|tx| !tx.is_closed())
}

/// Runs a plugin's top level, where every [`ui_roundtrip`] fails at once.
/// The host blocks on the load and starts the event loop only after every
/// plugin loaded, so an answer would never come. The flag is up only while
/// {load} itself is polled: a task the executor runs while the load is
/// parked, and a callback the load scheduled, still reach the UI.
pub(crate) async fn as_plugin_load<F: Future>(load: F) -> F::Output {
    let mut load = pin!(load);
    poll_fn(|cx| {
        let outer = PLUGIN_LOADING.replace(true);
        let polled = load.as_mut().poll(cx);
        PLUGIN_LOADING.set(outer);
        polled
    })
    .await
}

/// Send an action carrying a reply and await the answer. Only works from a
/// callback: the loop drains `UiAction` between frames, so a call from a
/// plugin's top level fails, see [`as_plugin_load`].
///
/// No deadline on purpose: the loop legitimately stops answering for a long
/// time (`open_editor` holds it for as long as the editor is up). The call
/// ends when the client answers or refuses, when teardown detaches the UI
/// (which fails the send outright), or when the caller is cancelled, which
/// withdraws the call and tells the client.
///
/// The call goes to the client the running task serves, and only that
/// client's answer counts.
pub(crate) async fn ui_roundtrip<T: DeserializeOwned + Send + 'static>(
    lua: &Lua,
    tx: Option<&UnboundedSender<UiAction>>,
    action: impl FnOnce(CallReply<T>) -> UiAction,
) -> Result<T, &'static str> {
    roundtrip(lua, tx, calls::open, action).await
}

/// [`ui_roundtrip`] for an answer only the in-process UI gives, too big to
/// copy through JSON.
pub(crate) async fn ui_local_roundtrip<T: Send + 'static>(
    lua: &Lua,
    tx: Option<&UnboundedSender<UiAction>>,
    action: impl FnOnce(CallReply<T>) -> UiAction,
) -> Result<T, &'static str> {
    roundtrip(lua, tx, calls::open_local, action).await
}

type OpenCall<T> =
    fn(UiTarget, Option<UnboundedSender<UiAction>>) -> (CallReply<T>, PendingCall<T>);

async fn roundtrip<T: Send + 'static>(
    lua: &Lua,
    tx: Option<&UnboundedSender<UiAction>>,
    open: OpenCall<T>,
    action: impl FnOnce(CallReply<T>) -> UiAction,
) -> Result<T, &'static str> {
    if PLUGIN_LOADING.get() {
        return Err(PLUGIN_LOADING_ERR);
    }
    let (reply, pending) = open(UiTarget::of(&Lineage::current(lua)), tx.cloned());
    ui_send(tx, action(reply))?;
    pending.await
}

/// `ui_roundtrip` for JSON replies, shaped into the `(value, err)` pair Lua
/// expects. Never reaching the UI and the UI refusing both land in the error
/// slot.
pub(crate) async fn ui_json_roundtrip(
    lua: &Lua,
    tx: Option<&UnboundedSender<UiAction>>,
    action: impl FnOnce(CallReply<UiReply>) -> UiAction,
) -> LuaResult<Pair<Value>> {
    let reply = try_pair!(ui_roundtrip(lua, tx, action).await);
    let value = try_pair!(reply);
    Ok((Some(json_to_lua(lua, &value)?), None))
}

#[cfg(test)]
mod tests {
    use maki_protocol::UiRequest;

    use super::*;
    use crate::plugin_permissions::PluginPermissions;
    use futures::FutureExt;
    use mlua::Lua;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    fn make_entry(lua: &Lua, desc: &str) -> CommandEntry {
        let f = lua.create_function(|_, ()| Ok(())).unwrap();
        let key = lua.create_registry_value(f).unwrap();
        CommandEntry {
            handler: key,
            description: Arc::from(desc),
            reach: PluginReach::new(PluginPermissions::trusted()),
            max_args: 0,
        }
    }

    #[test]
    fn publish_snapshot_from_multiple_plugins() {
        let lua = Lua::new();
        let mut map: CommandHandlerMap = HashMap::new();
        map.entry(Arc::from("plugA"))
            .or_default()
            .insert(Arc::from("/cmd1"), make_entry(&lua, "desc1"));
        map.entry(Arc::from("plugA"))
            .or_default()
            .insert(Arc::from("/cmd2"), make_entry(&lua, "desc2"));
        map.entry(Arc::from("plugB"))
            .or_default()
            .insert(Arc::from("/cmd3"), make_entry(&lua, "desc3"));

        let (writer, reader) = LuaCommandWriter::new();
        publish_command_snapshot(&map, &writer);

        let snap = reader.load();
        assert_eq!(snap.commands.len(), 3);
        assert_eq!(snap.generation, 1);

        let names: Vec<&str> = snap.commands.iter().map(|c| c.name.as_ref()).collect();
        assert!(names.contains(&"/cmd1"));
        assert!(names.contains(&"/cmd2"));
        assert!(names.contains(&"/cmd3"));

        let plug_a_cmds: Vec<_> = snap
            .commands
            .iter()
            .filter(|c| c.plugin.as_ref() == "plugA")
            .collect();
        assert_eq!(plug_a_cmds.len(), 2);
    }

    #[test]
    fn builtin_action_names_are_snake_case() {
        for name in BuiltinAction::VARIANTS {
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "lua-facing action name '{name}' is not snake_case"
            );
        }
    }

    #[test]
    fn writer_generation_increments() {
        let (writer, reader) = LuaCommandWriter::new();
        writer.publish(vec![]);
        assert_eq!(reader.load().generation, 1);
        writer.publish(vec![]);
        assert_eq!(reader.load().generation, 2);
    }

    /// The receiver lives through the loop's teardown, so only closing it
    /// keeps a roundtrip from parking on a reply nobody is left to send.
    #[tokio::test]
    async fn ui_roundtrip_fails_once_the_loop_closed_the_channel() {
        let lua = Lua::new();
        let (tx, mut rx) = unbounded_channel();
        rx.close();

        let refused = ui_roundtrip(&lua, Some(&tx), |reply_tx| UiAction::WinSaveView {
            reply_tx,
        })
        .await;

        assert_eq!(refused.err(), Some(NO_UI_ERR));
        assert!(!ui_reachable(Some(&tx)));
    }

    /// The load is refused, while a task that runs as the load waits is not.
    #[tokio::test]
    async fn only_the_plugin_load_itself_is_refused_a_roundtrip() {
        let lua = Lua::new();
        let (tx, mut rx) = unbounded_channel();
        let (resume_tx, mut resume_rx) = unbounded_channel::<()>();

        let (in_load, beside_load) = tokio::join!(
            as_plugin_load(async {
                let refused = ui_roundtrip(&lua, Some(&tx), |reply_tx| UiAction::WinSaveView {
                    reply_tx,
                })
                .await;
                resume_rx.recv().await;
                refused
            }),
            async {
                let sent = ui_roundtrip(&lua, Some(&tx), |reply_tx| UiAction::WinSaveView {
                    reply_tx,
                })
                .now_or_never();
                resume_tx.send(()).ok();
                sent
            },
        );

        assert_eq!(in_load.err(), Some(PLUGIN_LOADING_ERR));
        assert!(beside_load.is_none(), "still waiting for the UI's answer");
        assert!(matches!(rx.try_recv(), Ok(UiAction::WinSaveView { .. })));
        assert!(
            matches!(
                rx.try_recv(),
                Ok(UiAction::Ui(routed))
                    if matches!(routed.request, UiRequest::Cancel { .. })
            ),
            "the call dropped unanswered is withdrawn"
        );
        assert!(rx.is_empty(), "the refused call never reached the UI");
    }

    /// A remote client answers with `UiEvent::Reply`, naming the call the
    /// request carried.
    #[tokio::test]
    async fn a_roundtrip_is_answered_by_call_id() {
        let lua = Lua::new();
        let (tx, mut rx) = unbounded_channel();
        let view = WinView {
            scroll_top: 3,
            line_count: 40,
            height: 10,
            auto_scroll: true,
        };
        let answered = view.clone();

        let (saved, ()) = tokio::join!(
            ui_roundtrip(&lua, Some(&tx), |reply_tx| UiAction::WinSaveView {
                reply_tx
            }),
            async {
                let Some(UiAction::WinSaveView { reply_tx }) = rx.recv().await else {
                    panic!("expected the save request");
                };
                let wire = serde_json::to_value(&answered).unwrap();
                assert!(calls::answer(reply_tx.call(), None, wire));
                drop(reply_tx);
            },
        );

        assert_eq!(saved, Ok(view));
    }

    #[test_case(Dimension::Abs(42), 200 => 42 ; "abs_ignores_total")]
    #[test_case(Dimension::Percent(50), 200 => 100 ; "percent_half")]
    #[test_case(Dimension::Percent(100), 80 => 80 ; "percent_full")]
    #[test_case(Dimension::Percent(0), 80 => 0 ; "percent_zero")]
    #[test_case(Dimension::Percent(33), 100 => 33 ; "percent_truncates")]
    #[test_case(Dimension::Percent(1), 3 => 0 ; "percent_rounds_down_small")]
    fn dimension_resolve(dim: Dimension, total: u16) -> u16 {
        dim.resolve(total)
    }

    #[test_case("NW" => Anchor::NW ; "nw")]
    #[test_case("NE" => Anchor::NE ; "ne")]
    #[test_case("SW" => Anchor::SW ; "sw")]
    #[test_case("SE" => Anchor::SE ; "se")]
    #[test_case("input_caret" => Anchor::InputCaret ; "input_caret")]
    #[test_case("garbage" => Anchor::NW ; "unknown_defaults_nw")]
    fn anchor_parse(s: &str) -> Anchor {
        Anchor::parse(s)
    }

    #[test_case("none" => Border::None ; "none")]
    #[test_case("single" => Border::Single ; "single")]
    #[test_case("double" => Border::Double ; "double")]
    #[test_case("rounded" => Border::Rounded ; "rounded")]
    #[test_case("unknown" => Border::Rounded ; "unknown_defaults_rounded")]
    fn border_parse(s: &str) -> Border {
        Border::parse(s)
    }

    #[test_case("center" => TitlePos::Center ; "center")]
    #[test_case("right" => TitlePos::Right ; "right")]
    #[test_case("left" => TitlePos::Left ; "left")]
    #[test_case("" => TitlePos::Left ; "empty_defaults_left")]
    fn title_pos_parse(s: &str) -> TitlePos {
        TitlePos::parse(s)
    }

    #[test_case("panel" => Split::Panel ; "panel")]
    #[test_case("above" => Split::Above ; "above")]
    #[test_case("below" => Split::Below ; "below")]
    #[test_case("left" => Split::Left ; "left")]
    #[test_case("right" => Split::Right ; "right")]
    #[test_case("none" => Split::None ; "none")]
    #[test_case("" => Split::None ; "empty_defaults_none")]
    #[test_case("Below" => Split::None ; "exact_match_is_case_sensitive")]
    #[test_case("garbage" => Split::None ; "unknown_defaults_none")]
    fn split_parse(s: &str) -> Split {
        Split::parse(s)
    }

    #[test_case(Split::Panel => None ; "panel_has_no_edge")]
    #[test_case(Split::None => None ; "none_has_no_edge")]
    #[test_case(Split::Above => Some(Edge { axis: Axis::Vertical, at_start: true }) ; "above_is_vertical_start")]
    #[test_case(Split::Below => Some(Edge { axis: Axis::Vertical, at_start: false }) ; "below_is_vertical_end")]
    #[test_case(Split::Left => Some(Edge { axis: Axis::Horizontal, at_start: true }) ; "left_is_horizontal_start")]
    #[test_case(Split::Right => Some(Edge { axis: Axis::Horizontal, at_start: false }) ; "right_is_horizontal_end")]
    fn split_edge(split: Split) -> Option<Edge> {
        split.edge()
    }

    /// A variant belongs in `ALL` exactly when it carries an edge, so a dropped
    /// direction can never ship. The case list is exhaustive: add a variant and
    /// this fails until `ALL` agrees.
    #[test_case(Split::None)]
    #[test_case(Split::Above)]
    #[test_case(Split::Below)]
    #[test_case(Split::Left)]
    #[test_case(Split::Right)]
    #[test_case(Split::Panel)]
    fn all_lists_exactly_the_edge_bearing_variants(variant: Split) {
        assert_eq!(
            variant.edge().is_some(),
            Split::ALL.contains(&variant),
            "{variant:?}: edge-bearing variants belong in ALL, others must not",
        );
    }

    #[test]
    fn apply_patch_selective_fields() {
        let mut cfg = FloatConfig::default();
        let patch = FloatConfigPatch {
            title: Some("hello".into()),
            zindex: Some(99),
            cursor_line: Some(true),
            ..FloatConfigPatch::default()
        };
        cfg.apply_patch(patch);
        assert_eq!(cfg.title, "hello");
        assert_eq!(cfg.zindex, 99);
        assert!(cfg.cursor_line);
        assert_eq!(cfg.width, Dimension::Percent(60), "untouched fields stay");
        assert_eq!(cfg.border, Border::Rounded, "untouched fields stay");
    }

    #[test]
    fn apply_patch_row_col_option_option_semantics() {
        let mut cfg = FloatConfig {
            row: Some(10),
            col: Some(20),
            ..FloatConfig::default()
        };
        let patch = FloatConfigPatch {
            row: Some(None),
            col: Some(Some(5)),
            ..FloatConfigPatch::default()
        };
        cfg.apply_patch(patch);
        assert_eq!(cfg.row, None, "Some(None) clears the value");
        assert_eq!(cfg.col, Some(5), "Some(Some(5)) overwrites it");
    }

    #[test]
    fn apply_patch_sets_split() {
        let mut cfg = FloatConfig::default();
        assert_eq!(cfg.split, Split::None);
        let patch = FloatConfigPatch {
            split: Some(Split::Below),
            ..FloatConfigPatch::default()
        };
        cfg.apply_patch(patch);
        assert_eq!(cfg.split, Split::Below);
        assert_eq!(cfg.border, Border::Rounded, "untouched fields stay");
    }

    #[test]
    fn apply_patch_empty_is_noop() {
        let original = FloatConfig::default();
        let mut cfg = original.clone();
        cfg.apply_patch(FloatConfigPatch::default());
        assert_eq!(cfg, original);
    }

    #[test]
    fn hint_snapshot_publish_and_read() {
        let (writer, reader) = HintWriter::new();
        assert!(reader.load_full().entries.is_empty());

        writer.publish(
            vec![hint(OTHER_PLUGIN, None, EVERY_TAB_HINT)],
            vec![segment(OTHER_PLUGIN, "2 running")],
        );

        let snap = reader.load_full();
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.segments.len(), 1);
        assert_eq!(snap.segments[0].text, "2 running");
        assert_eq!(snap.segments[0].style, "status_dim");
    }

    const SHADOWED_PLUGIN: &str = "shadowed";
    const OTHER_PLUGIN: &str = "other";
    const EVERY_TAB_HINT: &str = "every tab";
    const SESSION_HINT: &str = "session";

    fn hint(plugin: &str, session: Option<MakiId>, text: &str) -> HintEntry {
        HintEntry {
            plugin: Arc::from(plugin),
            session,
            spans: vec![(text.into(), String::new())],
        }
    }

    fn segment(plugin: &str, text: &str) -> SegmentEntry {
        SegmentEntry {
            plugin: Arc::from(plugin),
            id: "jobs".into(),
            session: None,
            text: text.into(),
            style: "status_dim".into(),
        }
    }

    #[test_case(true, &[EVERY_TAB_HINT, SESSION_HINT] ; "own_tab_swaps_in_the_session_hint")]
    #[test_case(false, &[EVERY_TAB_HINT, EVERY_TAB_HINT] ; "other_tab_keeps_the_every_tab_hint")]
    fn session_hint_shadows_the_plugins_every_tab_hint(own_tab: bool, expected: &[&str]) {
        let owner = MakiId::generate();
        let snap = HintSnapshot {
            entries: vec![
                hint(OTHER_PLUGIN, None, EVERY_TAB_HINT),
                hint(SHADOWED_PLUGIN, None, EVERY_TAB_HINT),
                hint(SHADOWED_PLUGIN, Some(owner), SESSION_HINT),
            ],
            segments: Vec::new(),
        };
        let tab = if own_tab { owner } else { MakiId::generate() };

        let shown: Vec<_> = snap
            .visible_in(tab)
            .map(|entry| entry.spans[0].0.as_str())
            .collect();

        assert_eq!(shown, expected);
    }
}
