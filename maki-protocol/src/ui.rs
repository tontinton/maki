//! The windows of plugins that run on the host, and what a user does in them.
//!
//! Only `maki host` lets plugins open windows for its clients. A window is
//! state of its session, like an ask: `SessionView::ui` has the open ones, and
//! the prefix of a subscribe brings each of them once. It ends with its
//! `UiEvent::Close`, with its session, or with the `LogEpoch`, since a host
//! that starts anew has none.
//!
//! **Who sees it.** `to` names the one client a window or a flash is for, the
//! one whose command made the plugin act. `None` is for every client of the
//! session. All clients get all events and fold them, and each shows only what
//! has no `to` or its own `SubscriptionId` there. A client that cannot draw
//! windows shows none of it.

use maki_agent::SnapshotLine;
use maki_agent::float::FloatConfig;
use serde::{Deserialize, Serialize};

use crate::event::ToolBodyPatch;
use crate::ids::{SubscriptionId, WinId};

/// What a plugin shows, from the host to its clients. The envelope names no
/// `origin` and no `by`, as the plugin did it and `to` says for whom.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiEvent {
    /// A plugin opened a window, or the prefix tells of one that is open. The
    /// host sends it once per window and always ahead of the ack of the
    /// `UiInput::Run` that led to it.
    Open {
        win: WinId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<SubscriptionId>,
        /// The window takes the keyboard. In a prefix too, so of several the
        /// last one has it, as if they opened one after the other.
        focus: bool,
        /// The keys a window without `focus` takes while it is on screen, in
        /// `maki.keymap` notation like `<C-n>`. They never change. One with
        /// `focus` takes every key, so it names none.
        keys: Vec<String>,
        /// A client places and draws the window by it on its own screen.
        config: FloatConfig,
        /// All of them. Their colors are names of styles, which the client
        /// resolves with its own theme.
        lines: Vec<SnapshotLine>,
        /// As in `Change`, `None` until the plugin set one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<u32>,
    },
    /// The plugin changed an open window. `None` leaves a part as it is, and
    /// at least one is set. The parts hold in the order they stand here, so
    /// the cursor is a line of the new body.
    Change {
        win: WinId,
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
    /// with its rebind grace.
    Close { win: WinId },
    /// A short note in the status bar. It is no state, so no prefix has it. A
    /// resume may bring one late.
    Flash {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<SubscriptionId>,
        text: String,
    },
}

/// What the user does in the UI of a plugin, from a client to the host. The
/// sender is the client that `UiEvent`s it leads to are for (`to`).
///
/// `CommandAck::Accepted` says that the host has it, and for all but `Keys` and
/// `Run` the ack comes at once. What the plugin makes of it comes as `UiEvent`s. A host whose plugins have no UI refuses
/// all of them with `ApiError::Unsupported`, as `feature::UI`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiInput {
    /// The size of the client's terminal in cells: the first command after each
    /// subscribe, a rebind too, and again whenever it changes. For a client
    /// that never said it, a plugin opens no window. It reads as closed at once.
    Screen { cols: u16, rows: u16 },
    /// What was typed for an open window, in order. Either the window has the
    /// focus or each key is one of its `keys`.
    ///
    /// The ack is `CommandAck::Took` and comes once the plugin read all of it,
    /// or once the window closed. A client has one of these on its way per
    /// window and gathers what is typed meanwhile. What the window did not take
    /// goes to whatever has the keyboard by then, ahead of what was gathered.
    /// So nothing typed is lost, and no two parts of it change places.
    Keys { win: WinId, keys: Vec<UiKey> },
    /// The size of the inside of the window, as the sender drew it. Sent once
    /// it drew the window first, and when that changed.
    Resize { win: WinId, width: u16, height: u16 },
    /// The user closed the window at the client. The host closes it for all
    /// and tells the plugin. The client need not wait for the `UiEvent::Close`.
    Close { win: WinId },
    /// A slash command of a plugin (`CommandInfo::plugin`) as it was typed,
    /// with its slash and arguments. It runs beside a run of the agent and
    /// queues nothing.
    ///
    /// The ack comes once the handler ended, or once it opened a window with
    /// `focus` for the sender, whichever is first. So a client knows from then
    /// on where the next key belongs, and holds back what is typed until then.
    /// A line that names no such command, or gives it more arguments than it
    /// takes, is `RejectCode::CommandUsage`.
    Run { line: String },
}

/// One thing typed into a window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiKey {
    /// In `maki.keymap` notation like `<C-n>`.
    Key(String),
    Paste(String),
}
