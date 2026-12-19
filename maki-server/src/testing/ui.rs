//! A plugin the suite drives through `Command::Ui`: each key it knows makes
//! one kind of plugin UI, so the cases run on any host built over it.

use std::sync::Arc;

use maki_protocol::{
    CommandInfo, Hint, KeyHint, Keymap, SubscriptionId, UiCallId, UiEvent, UiRequest,
};

use crate::host::{PluginUi, UiEvents, UiHub};

/// Flashes itself back to the client that pressed it.
pub const FLASH_KEY: &str = "<C-f>";
/// Flashes itself to every subscriber, as a timer would.
pub const BROADCAST_KEY: &str = "<C-b>";
/// Closes the window it was pressed in, for every subscriber.
pub const FLOAT_KEY: &str = "<C-w>";
/// Opens an editor on any client that answers calls, as a hook would.
pub const CALL_KEY: &str = "<C-e>";
/// Flashed to whoever a refused call was asked of.
pub const REFUSED: &str = "nobody could open an editor";
/// Publishes [`keymap`], [`hint`] and [`plugin_command`].
pub const BIND_KEY: &str = "<C-k>";
const BOUND_KEY: &str = "<C-n>";
const PLUGIN: &str = "scripted";
const PLUGIN_COMMAND: &str = "scripted-next";
const DESCRIPTION: &str = "go to the next one";
const LABEL: &str = "next";
const NORMAL_MODE: &str = "n";
const KEYMAP_ID: u64 = 1;
const MAX_ARGS: u32 = 1;
const EDITED: &str = "notes.md";
const CALL: UiCallId = UiCallId(1);

struct ScriptedUi(UiHub);

impl UiEvents for ScriptedUi {
    fn event(&self, from: Option<&SubscriptionId>, event: UiEvent) {
        let hub = &self.0;
        let (win, key) = match event {
            UiEvent::Key { win, key } => (win, key),
            UiEvent::Dropped { call: CALL } => {
                let text = REFUSED.into();
                hub.request(from.cloned(), UiRequest::Flash { text });
                return;
            }
            _ => return,
        };
        match key.as_str() {
            FLASH_KEY => hub.request(from.cloned(), UiRequest::Flash { text: key }),
            BROADCAST_KEY => hub.request(None, UiRequest::Flash { text: key }),
            FLOAT_KEY => hub.request(None, UiRequest::FloatClose { win }),
            CALL_KEY => {
                let path = EDITED.into();
                hub.request(None, UiRequest::OpenEditor { call: CALL, path });
            }
            BIND_KEY => {
                hub.keymaps(vec![keymap()]);
                hub.hints(vec![hint()], Vec::new());
                hub.commands(vec![plugin_command()]);
            }
            _ => {}
        }
    }
}

pub fn plugin_ui() -> PluginUi {
    let hub = UiHub::default();
    PluginUi {
        events: Arc::new(ScriptedUi(hub.clone())),
        hub,
    }
}

pub fn keymap() -> Keymap {
    Keymap {
        id: KEYMAP_ID,
        key: BOUND_KEY.into(),
        mode: NORMAL_MODE.into(),
        buf: None,
        plugin: PLUGIN.into(),
        desc: DESCRIPTION.into(),
    }
}

/// Shown in every session.
pub fn hint() -> Hint {
    Hint {
        plugin: PLUGIN.into(),
        session: None,
        keys: vec![KeyHint {
            key: BOUND_KEY.into(),
            label: LABEL.into(),
        }],
    }
}

pub fn plugin_command() -> CommandInfo {
    CommandInfo {
        name: PLUGIN_COMMAND.into(),
        description: DESCRIPTION.into(),
        hint: None,
        plugin: Some(PLUGIN.into()),
        max_args: Some(MAX_ARGS),
    }
}
