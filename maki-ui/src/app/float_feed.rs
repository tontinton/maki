//! One window of [`FloatManager`], which reads the channels of a plugin. This stands at the
//! other end of them for a window whose plugin is not in reach of them, and goes once
//! `FloatManager` is told of its windows without channels.

use std::sync::Arc;

use maki_agent::channel::try_recv;
use maki_agent::{SharedBuf, SnapshotLine};
use maki_lua::{FloatConfig, FloatConfigPatch, Key, WinCommand, WinEvent};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::components::lua_float::FloatManager;

/// The window closes as this goes, with the next [`FloatManager::drain_commands`].
pub(super) struct FloatFeed {
    buf: Arc<SharedBuf>,
    commands: UnboundedSender<WinCommand>,
    events: UnboundedReceiver<WinEvent>,
}

impl FloatFeed {
    pub(super) fn open(
        floats: &mut FloatManager,
        config: FloatConfig,
        lines: Vec<SnapshotLine>,
        keys: Vec<Key>,
        focus: bool,
    ) -> Self {
        let (commands, cmd_rx) = unbounded_channel();
        let (event_tx, events) = unbounded_channel();
        let buf = Arc::new(SharedBuf::new());
        buf.set_lines(lines);
        floats.open_claiming(Arc::clone(&buf), config, keys, focus, event_tx, cmd_rx);
        Self {
            buf,
            commands,
            events,
        }
    }

    pub(super) fn show(&self, lines: Vec<SnapshotLine>) {
        self.buf.set_lines(lines);
    }

    pub(super) fn configure(&self, config: FloatConfig) {
        let visible = config.visible;
        self.send(WinCommand::SetConfig(patch(config)));
        self.send(WinCommand::SetVisible(visible));
    }

    pub(super) fn put_cursor(&self, line: u32) {
        self.send(WinCommand::SetCursor(line as usize));
    }

    fn send(&self, command: WinCommand) {
        let _ = self.commands.send(command);
    }

    /// What happened in the window next, if anything did.
    pub(super) fn next(&mut self) -> Option<WinEvent> {
        try_recv(&mut self.events).ok()
    }
}

/// Every field a window can change.
fn patch(config: FloatConfig) -> FloatConfigPatch {
    let FloatConfig {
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
        reserved_top,
        split,
        order,
        needs_input,
        reserved_bottom: _,
        visible: _,
        stack: _,
    } = config;
    FloatConfigPatch {
        width: Some(width),
        height: Some(height),
        row: Some(row),
        col: Some(col),
        anchor: Some(anchor),
        border: Some(border),
        title: Some(title),
        title_pos: Some(title_pos),
        footer: Some(footer),
        zindex: Some(zindex),
        cursor_line: Some(cursor_line),
        reserved_top: Some(reserved_top),
        split: Some(split),
        order: Some(order),
        needs_input: Some(needs_input),
    }
}
