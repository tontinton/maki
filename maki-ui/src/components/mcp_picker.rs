use crossterm::event::KeyEvent;
use maki_protocol::{McpServer, McpStatus, SessionView};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use crate::components::Overlay;
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Cadence;

const TITLE: &str = " MCP Servers ";
const SEPARATOR: &str = " \u{00b7} ";

fn detail(server: &McpServer, on_host: &str) -> String {
    let mut parts = Vec::from_iter(server.transport.clone());
    match &server.status {
        McpStatus::Connecting => parts.push("connecting\u{2026}".into()),
        McpStatus::Connected {
            tools: 0,
            prompts: 0,
        } => parts.push("no capabilities".into()),
        McpStatus::Connected { tools, prompts } => {
            for (count, what) in [(tools, "tools"), (prompts, "prompts")] {
                if *count > 0 {
                    parts.push(format!("{count} {what}"));
                }
            }
        }
        McpStatus::Disabled => parts.push("disabled".into()),
        McpStatus::Failed { error } => parts.push(format!("error: {error}")),
        McpStatus::NeedsAuth => {
            let login = format!("run 'maki mcp auth {}'{on_host}", server.name);
            parts.extend(["needs auth".into(), login]);
        }
    }
    parts.join(SEPARATOR)
}

struct McpEntry {
    name: String,
    detail_text: String,
}

impl PickerItem for McpEntry {
    fn label(&self) -> &str {
        &self.name
    }

    fn detail(&self) -> Option<&str> {
        Some(&self.detail_text)
    }
}

pub struct McpPicker {
    picker: ListPicker<McpEntry>,
    on_host: String,
}

impl McpPicker {
    pub fn new() -> Self {
        Self {
            picker: ListPicker::new(ScrollOwner::McpPicker),
            on_host: String::new(),
        }
    }

    /// The servers run on another {host}, so a login counts only there.
    pub(crate) fn name_host(&mut self, host: &str) {
        self.on_host = format!(" on {host}");
    }

    pub fn open(&mut self, told: &SessionView) {
        self.picker.open_toggleable(Vec::new(), Vec::new(), TITLE);
        self.show(told);
    }

    /// The host told its servers, or they are to show as it did.
    pub fn show(&mut self, told: &SessionView) {
        if !self.is_open() {
            return;
        }
        let entries = told.mcp.iter().map(|server| McpEntry {
            name: server.name.clone(),
            detail_text: detail(server, &self.on_host),
        });
        let is_on = |server: &McpServer| {
            matches!(
                server.status,
                McpStatus::Connecting | McpStatus::Connected { .. }
            )
        };
        let enabled = told.mcp.iter().map(is_on).collect();
        self.picker.replace_toggleable(entries.collect(), enabled);
        self.picker.set_error_text(told.mcp_error.clone());
    }

    pub fn is_open(&self) -> bool {
        self.picker.is_open()
    }

    pub fn handle_paste(&mut self, text: &str) {
        self.picker.handle_paste(text);
    }

    /// The server this key switches, and whether to on.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<(String, bool)> {
        let PickerAction::Toggle(idx, enabled) = self.picker.handle_key(key) else {
            return None;
        };
        Some((self.picker.item(idx)?.name.clone(), enabled))
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.picker.contains(pos)
    }

    pub fn scroll(&mut self, delta: i32) {
        self.picker.scroll(delta);
    }

    pub fn scroll_to(&mut self, offset: u32) {
        self.picker.scroll_to(offset);
    }

    pub fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        self.picker.view(frame, area)
    }
}

impl Overlay for McpPicker {
    fn is_prompting(&self) -> bool {
        false
    }

    fn is_open(&self) -> bool {
        self.is_open()
    }

    fn close(&mut self) {
        self.picker.close()
    }

    fn cadence(&self) -> Cadence {
        self.picker.cadence()
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use test_case::test_case;

    use super::*;
    use crate::components::key;
    use crate::components::keybindings::key as kb;

    const NAME: &str = "github";
    const STDIO: &str = "stdio";

    fn connected(tools: u32, prompts: u32) -> McpStatus {
        McpStatus::Connected { tools, prompts }
    }

    #[test_case(McpStatus::Connecting => "stdio \u{b7} connecting\u{2026}" ; "connecting")]
    #[test_case(connected(5, 0) => "stdio \u{b7} 5 tools" ; "tools")]
    #[test_case(connected(5, 2) => "stdio \u{b7} 5 tools \u{b7} 2 prompts" ; "tools_and_prompts")]
    #[test_case(connected(0, 0) => "stdio \u{b7} no capabilities" ; "neither")]
    #[test_case(McpStatus::Disabled => "stdio \u{b7} disabled" ; "disabled")]
    #[test_case(McpStatus::Failed { error: "gone".into() } => "stdio \u{b7} error: gone" ; "failed")]
    #[test_case(McpStatus::NeedsAuth => "stdio \u{b7} needs auth \u{b7} run 'maki mcp auth github'" ; "needs_auth")]
    fn a_server_says_how_it_is(status: McpStatus) -> String {
        let server = McpServer {
            name: NAME.into(),
            status,
            transport: Some(STDIO.into()),
        };
        detail(&server, "")
    }

    #[test_case(key(KeyCode::Esc)       ; "esc_closes")]
    #[test_case(kb::QUIT.to_key_event() ; "ctrl_c_closes")]
    fn close_keys(cancel_key: KeyEvent) {
        let mut p = McpPicker::new();
        p.open(&SessionView::default());
        assert_eq!(p.handle_key(cancel_key), None);
        assert!(!p.is_open());
    }
}
