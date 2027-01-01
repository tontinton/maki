//! What plugins on the host show and ask, and what a user does there.
//!
//! A window is state of its session, like an ask: `SessionView::ui` has the open
//! ones, and the prefix of a subscribe brings each of them once. It ends with its
//! `UiEvent::Close`, with its session, or with the `LogEpoch`, since a host
//! that starts anew has none. The same holds for the lists to pick from
//! (`SessionView::picks`) and for the calls (`SessionView::ui_calls`), and the
//! keys and hints (`SessionView::ui_lists`) are told anew by a new host.
//!
//! **Who sees it.** `to` names the one client a window or a flash is for, the
//! one whose command made the plugin act. `None` is for every client of the
//! session. All clients get all events and fold them, and each shows only what
//! has no `to` or its own `SubscriptionId` there. A client that cannot draw
//! windows shows none of it.
//!
//! **Acks that wait for a plugin.** Those of `Run`, of `Press`, of a bound key in
//! `Keys` and of a `Pick` that closes a list of the sender come once a handler that runs for the sender ended.
//! Or already once a plugin showed it the next thing to act on: a window with
//! `focus`, a list, or a call. Whatever came of it until then is told ahead of the
//! ack. So the sender holds back what is typed until the ack, and knows from then
//! on where it belongs.

use std::path::PathBuf;

use maki_agent::SnapshotLine;
use maki_agent::float::FloatConfig;
use maki_agent::pick::{PickDid, PickList, PickPatch};
use serde::{Deserialize, Serialize};

use crate::event::ToolBodyPatch;
use crate::ids::{SessionId, SubscriptionId, UiCallId, WinId};

/// What a plugin shows, from the host to its clients. The envelope names no
/// `origin` and no `by`, as the plugin did it and `to` says for whom.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiEvent {
    /// A plugin opened a window, or the prefix tells of one that is open. The
    /// host sends it once per window and always ahead of the ack of the
    /// `UiInput::Run` that led to it.
    Open(OpenWindow),
    /// The plugin changed an open window. `None` leaves a part as it is, and
    /// at least one is set. The parts hold in the order they stand here, so
    /// the cursor is a line of the new body.
    Change {
        win: WinId,
        /// All of them, replacing the last ones. A plugin binds the keys of a window
        /// once that is open.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bound: Option<Vec<UiBinding>>,
        /// The whole config, `visible` included. `stack` and `reserved_bottom`
        /// stay those of the `Open`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<FloatConfig>,
        /// A change to the lines. A window has no `head`, so that is 0.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<ToolBodyPatch>,
        /// The line the plugin put the cursor on, 0-based. It can lie past the
        /// end, and then the last line has it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<u32>,
    },
    /// The window is gone, for every client that showed it. Sent once, whoever
    /// closed it: the plugin, a `UiInput::Close`, the unload of the plugin, or
    /// the end of the subscription in `to`. One whose stream only dropped ends
    /// with its rebind grace. A list ends the same way, and with a
    /// `PickDid::Key` that closes it.
    Close { win: WinId },
    /// A plugin opened a list to pick from, or the prefix tells of one that is
    /// open. It is a window that the client runs by itself: it filters, moves,
    /// asks and closes without a word to the host. While it is open it has the
    /// keyboard, ahead of every window. A client that has it already keeps the
    /// typed text and the cursor.
    ///
    /// A client shows one list. The host closes the last one of a client ahead
    /// of the next.
    Pick(OpenPick),
    /// The plugin changed an open list. Each patch builds on the one before it.
    PickChange { win: WinId, patch: PickPatch },
    /// A plugin wants something that only the client in `to` can do, and waits
    /// for its `UiInput::Reply`. There is no deadline, as an editor can be open
    /// for an hour. A client hears of a call again in a prefix, and does it only
    /// if it did not begin before.
    Call(PendingCall),
    /// The call is over. Sent once, as the `Reply` comes in or as the subscription
    /// in `to` ends. For an edited file it waits until the text is written.
    CallOver {
        call: UiCallId,
        /// Why the host did not write the text of a `UiAnswer::Edited`. The client
        /// keeps its copy until it hears of the end, and tells the user where it is
        /// if this is set, or if a new fold has the call no more.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed: Option<String>,
    },
    /// Everything of it, replacing the last one. Sent as the session opens if
    /// there is any, and whenever a plugin changes it.
    Lists(UiLists),
    /// A short note in the status bar. It is no state, so no prefix has it. A
    /// resume may bring one late.
    Flash {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<SubscriptionId>,
        text: String,
    },
}

/// A window as a plugin opened it. In a fold or a prefix every `UiEvent::Change` since is
/// in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenWindow {
    pub win: WinId,
    /// The client that shows it, `None` for all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<SubscriptionId>,
    /// The window takes the keyboard. In a prefix too, so of several the
    /// last one has it, as if they opened one after the other.
    pub focus: bool,
    /// The keys a window without `focus` takes while it is on screen, in
    /// `maki.keymap` notation like `<C-n>`. They never change. One with
    /// `focus` takes every key, so it names none.
    pub keys: Vec<String>,
    /// The keys plugins bound for the text of the window. One without `focus`
    /// takes them like `keys`, each in its mode. In one with `focus` a client
    /// needs them only to know what each key does there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bound: Vec<UiBinding>,
    /// A client places and draws the window by it on its own screen.
    pub config: FloatConfig,
    /// All of them. Their colors are names of styles, which the client
    /// resolves with its own theme.
    pub lines: Vec<SnapshotLine>,
    /// As in `UiEvent::Change`, `None` until the plugin set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u32>,
}

/// A list to pick from, with every `UiEvent::PickChange` since as in [`OpenWindow`]. What the
/// user typed and where his cursor is only his client knows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenPick {
    pub win: WinId,
    /// As in [`OpenWindow`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<SubscriptionId>,
    /// All rows, also those that no filter leaves.
    pub list: PickList,
}

/// What a plugin waits for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingCall {
    pub call: UiCallId,
    pub to: SubscriptionId,
    pub ask: UiAsk,
}

/// What only a client can do. All else a plugin asks for the host answers
/// itself: sessions, models, tasks and plans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiAsk {
    /// Go to this session of the host, in a tab that has it or a new one. The
    /// host made it already if it is new. The answer goes out on the session that
    /// asked, behind the `UiInput::Focus` that leaves it.
    OpenSession {
        session: SessionId,
        /// Without it the session opens in a tab behind the others, and the user
        /// stays where he is. Only a host in the client's own process asks for
        /// that, as it cannot open a session by itself.
        focus: bool,
    },
    /// Show the transcript of this task of the session, by its `Task::id`, or
    /// `main` for the chat itself.
    ShowTask { task: String },
    /// Have the user edit a file with the `$EDITOR` of the client.
    Edit {
        /// On the host. A copy keeps the name, as an editor goes by it.
        path: PathBuf,
        /// What is in the file, for a client that edits a copy. `None` comes only
        /// from a host in the client's own process, whose file it opens itself.
        /// A client refuses that from any other host, which could name any file
        /// of the client's machine. The host refuses the plugin a file that is
        /// too large or no UTF-8, and asks nobody.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

/// What came of a [`UiAsk`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiAnswer {
    /// The session or the task is on screen.
    Done,
    /// The editor is closed.
    Edited {
        /// Its exit code.
        code: i32,
        /// What the copy has now, if that is not what the host sent. The host
        /// writes it only if the file still is as it was then, and says in
        /// `UiEvent::CallOver` if it did not.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// It could not, or does not know how. For the plugin, which may show it.
    Refused { why: String },
}

/// What plugins show around the input box of a session, and the keys they bound
/// everywhere.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiLists {
    pub keys: Vec<UiBinding>,
    /// Text and the name of its style, in order, on one line.
    pub hints: Vec<(String, String)>,
    /// The same for the segments of the status bar, each of them one.
    pub segments: Vec<(String, String)>,
}

/// A key that a plugin bound: for a window, or for none and then sent as
/// `UiInput::Press`. Of the latter the host leaves out what types or edits text,
/// like letters, `<CR>`, `<Tab>`, `<BS>` and the arrows, since each would wait for
/// the way to the host. A client ignores one it needs itself, like `<Esc>` while a
/// run goes on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiBinding {
    /// In `maki.keymap` notation like `<C-p>`.
    pub key: String,
    /// Bound for normal mode, when what is typed does not go into the input box.
    /// Otherwise for when it does. A key for both is here twice.
    pub normal: bool,
    /// What it does, for the help.
    pub desc: String,
}

/// What the user does in the UI of a plugin, from a client to the host. The
/// sender is the client that `UiEvent`s it leads to are for (`to`).
///
/// `CommandAck::Accepted` says that the host has it, and it comes at once but
/// where `Self::is_for_a_plugin` says otherwise. What the plugin makes of it
/// comes as `UiEvent`s. A host whose plugins have no UI refuses all of them with
/// `ApiError::Unsupported`, as `feature::UI`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiInput {
    /// The size of the client's terminal in cells: the first command after each
    /// subscribe, a rebind too, and again whenever it changes. For a client
    /// that never said it, a plugin opens no window. It reads as closed at once.
    Screen { cols: u16, rows: u16 },
    /// Which task of the session the user looks at, by its `Task::id` or `main`.
    /// `None` while the client shows another session, and ahead of the `Reply` to
    /// a `UiAsk::OpenSession` that leaves this one, so the plugin can delete the
    /// session. Sent behind each `Screen` that follows a subscribe, and only when it
    /// changes. A client that never said it looks at nothing.
    Focus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
    },
    /// What was typed for an open window, in order. Either the window has the
    /// focus or each key is one of its `keys` or `bound`.
    ///
    /// The ack is `CommandAck::Took` and comes once the plugin read all of it,
    /// or once the window closed. A bound key ends the batch, and its ack waits as
    /// the module says. If its handler calls `ev.fallback()`, a window with `focus`
    /// reads the key after all. One without it took none, and the client does with
    /// the key what it would without plugins. A client has one of these on its way per
    /// window and gathers what is typed meanwhile. What the window did not take
    /// goes to whatever has the keyboard by then, ahead of what was gathered.
    /// So nothing typed is lost, and no two parts of it change places.
    Keys {
        win: WinId,
        keys: Vec<UiKey>,
        /// As in `Press`. A window with `focus` is always in normal mode.
        normal: bool,
    },
    /// A key of `UiLists::keys`, as `UiBinding` names it. The ack is
    /// `CommandAck::Took` and waits as the module says. It has a count of 0 if
    /// nobody binds the key any more, or as soon as the handler calls
    /// `ev.fallback()`, and the client does with the key what it would without
    /// plugins.
    Press { key: String, normal: bool },
    /// The size of the inside of the window, as the sender drew it. Sent once
    /// it drew the window first, and when that changed.
    Resize { win: WinId, width: u16, height: u16 },
    /// The user closed the window or the list at the client, a list with `<Esc>`
    /// or `<C-c>`. The host closes it for all and tells the plugin. The client
    /// need not wait for the `UiEvent::Close`.
    Close { win: WinId },
    /// What the user did in an open list. The plugin gets the row as it is by
    /// then, and nothing happens for one that is gone, but that the host flashes
    /// it.
    ///
    /// A key whose `PickKey::then` is not `Then::Stay` closes the list, at the
    /// client before it sends this, and its ack waits as the module says, unless
    /// the list is for all clients. Any other ack comes at once. Of `PickDid::Moved` a client has one on its way,
    /// and sends only the newest after that. `Accepted` for a list that is gone.
    Pick { win: WinId, did: PickDid },
    /// The answer to a `UiEvent::Call` for the sender. `Accepted` for a call that
    /// is over too.
    Reply { call: UiCallId, answer: UiAnswer },
    /// A slash command of a plugin (`CommandInfo::plugin`) as it was typed,
    /// with its slash and arguments. It runs beside a run of the agent and
    /// queues nothing. The ack waits as the module says. The handler gets whatever
    /// arguments there are, and a line that names no such command is
    /// `RejectCode::CommandUsage`.
    Run { line: String },
}

impl UiInput {
    /// Whether the ack can wait for a plugin, which takes as long as it wants. So
    /// nobody who leaves waits for it. It is about what was on screen, so it does
    /// not wait for a lost link either, and no host that starts anew gets it again.
    pub fn is_for_a_plugin(&self) -> bool {
        matches!(
            self,
            Self::Keys { .. } | Self::Press { .. } | Self::Pick { .. } | Self::Run { .. }
        )
    }
}

/// One thing typed into a window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiKey {
    /// In `maki.keymap` notation like `<C-n>`.
    Key(String),
    Paste(String),
}
