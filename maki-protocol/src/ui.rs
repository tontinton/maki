//! Plugin UI on the wire. The host owns the state (floats, hints, keymaps)
//! and sends it as data. A float is a `WinId` showing a `BufId`, and both
//! change by patches. A question to a client names a `UiCallId`, and the
//! answer names it back. The lists a client reads (keymaps, hints, plugin
//! commands) are session state, so they travel as logged `SessionEvent`s a
//! reconnect gets back. See DECISIONS.md, decision 23.

use std::ops::Not;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

use crate::ids::{BufId, SessionId, WinId};
use crate::open_enum::open_enum;

/// Names one question the host asked a client, so the answer finds its
/// caller. Minted by the host and never reused while it runs, so an answer
/// to a call the host gave up on finds nothing and is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UiCallId(pub u64);

/// Plugin UI the host asks subscribers to show, delivered as
/// `SessionEvent::Ui` on their streams and never logged.
///
/// A request caused by one client goes to that client only. Autonomous UI
/// (a spawned loop, a timer) goes to every subscriber. The host picks the
/// target, the request does not carry it. A subscriber gets the requests
/// made while its stream is attached and no others: a catch-up holds none.
/// It gets only the kinds its `UiSupport` renders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum UiRequest {
    Flash {
        text: String,
    },
    SetTitle {
        title: String,
    },
    /// Opens window `win` on buffer `buf`. `win` names the float in every
    /// later request and event. `lines` is the buffer as it is now and
    /// replaces the client's copy of `buf`, which every window showing it
    /// shares. `None` session opens it in the tab the client has focused.
    FloatOpen {
        win: WinId,
        buf: BufId,
        session: Option<SessionId>,
        focus: bool,
        options: FloatOptions,
        lines: Vec<StyledLine>,
    },
    /// Replaces lines `start..end` of `buf` with `lines` in every window
    /// showing it, so an append is `start == end == len` and a full rewrite
    /// is `0..len`. Lines changed before a request about a window come
    /// before that request.
    BufLines {
        buf: BufId,
        start: u32,
        end: u32,
        lines: Vec<StyledLine>,
    },
    FloatPatch {
        win: WinId,
        patch: FloatPatch,
    },
    /// `row` is a line of the buffer, 0-based. A line that asks for a layout can
    /// draw several rows, which only the client can count.
    FloatCursor {
        win: WinId,
        row: u32,
    },
    /// Closes the float for every subscriber.
    FloatClose {
        win: WinId,
    },
    /// The client sent `key` to `win` after the window closed, so nothing
    /// took it. The client handles it as if no window had been there.
    KeyReturned {
        win: WinId,
        key: String,
    },
    /// Answered with the editor's exit code, `-1` if it could not start.
    OpenEditor {
        call: UiCallId,
        path: PathBuf,
    },
    /// Answered with the focused transcript's `Viewport`.
    SaveView {
        call: UiCallId,
    },
    RestoreView {
        scroll_top: u32,
    },
    /// The caller stopped waiting: an answer to `call` is dropped, and UI
    /// opened only for it can go.
    Cancel {
        call: UiCallId,
    },
    /// The binding a `UiEvent::Keybind` named is done with `ticket`, and
    /// every request its work made came before this. The client lets go of
    /// the keys it held back since. Only the client that sent the ticket
    /// gets it.
    KeybindDone {
        ticket: u64,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// A subscriber's input to plugin UI, sent as `Command::Ui` through its
/// subscription. The UI it causes goes to that subscription alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum UiEvent {
    /// Closing a float closes it for every subscriber. It names the window,
    /// so it never closes a newer one on the same buffer.
    Closed {
        win: WinId,
    },
    /// In `maki.keymap` notation, like `<C-n>`. A key for a window that
    /// has closed comes back as `UiRequest::KeyReturned`.
    Key {
        win: WinId,
        key: String,
    },
    Resize {
        win: WinId,
        width: u16,
        height: u16,
    },
    Paste {
        win: WinId,
        text: String,
    },
    /// The client matched `keymap`, an id from `SessionEvent::Keymaps`,
    /// against a key, and holds the keys typed after it. The host answers
    /// with the binding's work, then `UiRequest::KeybindDone` with the same
    /// `ticket`, always, so the client never holds them for good.
    Keybind {
        ticket: u64,
        keymap: u64,
    },
    /// The answer to `call`, shaped as its request says. Only the client
    /// the call was asked of can answer it.
    Reply {
        call: UiCallId,
        value: Value,
    },
    /// The client will not answer `call`, so its caller fails now instead of
    /// waiting.
    Dropped {
        call: UiCallId,
    },
    #[serde(skip)]
    Unknown(Value),
}

impl UiRequest {
    /// The question this request asks, which a client answers or refuses.
    /// `None` for `Unknown`, and calls have no deadline, so a new call kind
    /// needs its own `UiSupport` flag, `false` by default, or an older client
    /// leaves its caller waiting for good (decision 23).
    pub fn call(&self) -> Option<UiCallId> {
        match self {
            Self::OpenEditor { call, .. } | Self::SaveView { call } => Some(*call),
            _ => None,
        }
    }
}

/// The plugin UI a subscriber can render. WP16 grows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSupport {
    pub floats: bool,
    /// Answers calls (`OpenEditor`, `SaveView`) and takes what follows
    /// them (`RestoreView`, `Cancel`).
    pub calls: bool,
}

impl UiSupport {
    /// Whether a subscriber with this support gets `request`. A flash or a
    /// title needs nothing, since any client may show or skip it. Nor does
    /// `KeybindDone`, which only goes to a client that sent a `Keybind`.
    pub fn renders(&self, request: &UiRequest) -> bool {
        match request {
            UiRequest::FloatOpen { .. }
            | UiRequest::BufLines { .. }
            | UiRequest::FloatPatch { .. }
            | UiRequest::FloatCursor { .. }
            | UiRequest::FloatClose { .. }
            | UiRequest::KeyReturned { .. } => self.floats,
            UiRequest::OpenEditor { .. }
            | UiRequest::SaveView { .. }
            | UiRequest::RestoreView { .. }
            | UiRequest::Cancel { .. } => self.calls,
            UiRequest::Flash { .. }
            | UiRequest::SetTitle { .. }
            | UiRequest::KeybindDone { .. }
            | UiRequest::Unknown(_) => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FloatOptions {
    pub width: FloatSize,
    pub height: FloatSize,
    pub row: Option<i16>,
    pub col: Option<i16>,
    pub anchor: FloatAnchor,
    pub border: FloatBorder,
    pub title: String,
    pub title_pos: TitlePos,
    pub footer: Vec<KeyHint>,
    pub zindex: u16,
    pub cursor_line: bool,
    /// The first lines of the buffer, which stay in place while the rest
    /// scrolls. Lines of the buffer and not rows, like `FloatCursor::row`.
    pub reserved_top: u32,
    /// The last ones, counted the same way.
    pub reserved_bottom: u32,
    pub split: FloatSplit,
    pub order: u16,
    pub visible: bool,
    pub needs_input: bool,
    pub stack: bool,
    /// Keys an unfocused float takes, in `maki.keymap` notation.
    pub keys: Vec<String>,
}

/// Only the fields set change. Open-time fields (`stack`, `keys`) have none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FloatPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<FloatSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<FloatSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<FloatAnchor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<FloatBorder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_pos: Option<TitlePos>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<Vec<KeyHint>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zindex: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_line: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserved_top: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserved_bottom: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split: Option<FloatSplit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_input: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum FloatSize {
    Cells {
        n: u16,
    },
    Percent {
        n: u16,
    },
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum FloatAnchor {
    Nw,
    Ne,
    Sw,
    Se,
    InputCaret,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum FloatBorder {
    None,
    Single,
    Double,
    Rounded,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum FloatSplit {
    None,
    Above,
    Below,
    Left,
    Right,
    Panel,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TitlePos {
    Left,
    Center,
    Right,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyHint {
    pub key: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StyledLine {
    pub spans: Vec<StyledSpan>,
    /// What the client lays out from here for its own screen. Without it, or
    /// for one the client cannot name, the line is drawn as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LineLayout>,
}

/// The part of a body that needs a width, which only the client that draws it
/// has. It counts lines, so it holds wherever a plugin moves them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum LineLayout {
    /// This line and those below it, `lines` in all, are the source of one
    /// markdown document. The last span of each is source. What stands before
    /// it on the first line goes ahead of the first row drawn, and every other
    /// row is indented as far.
    Markdown {
        lines: u32,
        /// Columns the document takes at most.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_width: Option<u32>,
    },
    /// Of what the `lines` above this one draw, at most `max_lines` show. This
    /// line stands for the rest: its spans go ahead of a note that counts it.
    Fold {
        lines: u32,
        max_lines: u32,
        /// What `max_lines` becomes once somebody opens the fold, which then
        /// shows the first lines. `None` for one that opens no further, so its
        /// note offers no click.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open_lines: Option<u32>,
        /// The last lines show, below the note, instead of the first ones.
        #[serde(default, skip_serializing_if = "Not::not")]
        tail: bool,
        /// Lines the plugin had no room to keep. The note counts them too.
        #[serde(default, skip_serializing_if = "is_zero")]
        dropped: u32,
    },
    #[serde(skip)]
    Unknown(Value),
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StyledSpan {
    pub text: String,
    pub style: SpanStyle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SpanStyle {
    Default,
    /// A theme style, like `keyword`.
    Named {
        name: String,
    },
    Inline {
        fg: Option<SpanColor>,
        bg: Option<SpanColor>,
        bold: bool,
        italic: bool,
        underline: bool,
        dim: bool,
        strikethrough: bool,
        reversed: bool,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// `Ansi` and `Terminal` stay symbolic up to the client's renderer, so the
/// user's palette decides what they look like.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SpanColor {
    Rgb {
        r: u8,
        g: u8,
        b: u8,
    },
    Ansi {
        index: u8,
    },
    Terminal,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hint {
    pub plugin: String,
    /// `None` shows in every tab.
    pub session: Option<SessionId>,
    pub keys: Vec<KeyHint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub plugin: String,
    pub id: String,
    /// `None` shows in every tab.
    pub session: Option<SessionId>,
    pub text: String,
    /// A theme style name.
    pub style: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Keymap {
    /// What `UiEvent::Keybind` names.
    pub id: u64,
    /// In `maki.keymap` notation.
    pub key: String,
    /// The `maki.keymap` mode letter, like `n` or `i`.
    pub mode: String,
    /// `None` is a global binding, asked after the focused float's own.
    pub buf: Option<BufId>,
    pub plugin: String,
    pub desc: String,
}

/// The focused transcript's viewport, 0-based. `auto_scroll` is true while
/// it follows streaming output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewport {
    pub scroll_top: u32,
    pub line_count: u32,
    pub height: u16,
    pub auto_scroll: bool,
}

open_enum!(
    UiRequest,
    UiEvent,
    FloatSize,
    FloatAnchor,
    FloatBorder,
    FloatSplit,
    TitlePos,
    LineLayout,
    SpanStyle,
    SpanColor
);
