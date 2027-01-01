use crossterm::event::{KeyCode, KeyEvent};
use maki_protocol::{McpServer, McpStatus, SessionView};

use crate::components::Overlay;
use crate::components::list_picker::{ListPicker, PickerItem};
use crate::components::scrollbar::ScrollOwner;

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

pub(crate) struct McpEntry {
    name: String,
    detail_text: String,
    is_on: bool,
}

impl PickerItem for McpEntry {
    fn label(&self) -> &str {
        &self.name
    }

    fn detail(&self) -> Option<&str> {
        Some(&self.detail_text)
    }

    fn enabled(&self) -> Option<bool> {
        Some(self.is_on)
    }
}

pub struct McpPicker {
    /// What is open, for the app to draw and scroll.
    pub(crate) list: ListPicker<McpEntry>,
    on_host: String,
}

impl McpPicker {
    pub fn new() -> Self {
        Self {
            list: ListPicker::new(ScrollOwner::McpPicker),
            on_host: String::new(),
        }
    }

    /// The servers run on another {host}, so a login counts only there.
    pub(crate) fn name_host(&mut self, host: &str) {
        self.on_host = format!(" on {host}");
    }

    pub fn open(&mut self, told: &SessionView) {
        self.list.open(Vec::new(), TITLE);
        self.show(told);
    }

    /// The host told its servers, or they are to show as it did.
    pub fn show(&mut self, told: &SessionView) {
        if !self.list.is_open() {
            return;
        }
        let entries = told.mcp.iter().map(|server| McpEntry {
            name: server.name.clone(),
            detail_text: detail(server, &self.on_host),
            is_on: matches!(
                server.status,
                McpStatus::Connecting | McpStatus::Connected { .. }
            ),
        });
        self.list.replace_items(entries.collect());
        self.list.set_error_text(told.mcp_error.clone());
    }

    /// The server this key switches, and whether to on.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<(String, bool)> {
        if key.code != KeyCode::Enter {
            self.list.handle_key(key);
            return None;
        }
        let entry = self.list.selected_item_mut()?;
        entry.is_on = !entry.is_on;
        Some((entry.name.clone(), entry.is_on))
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::components::key;
    use crate::components::keybindings::key as kb;
    use crate::components::list_picker::Picker;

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
        assert!(!p.list.is_open());
    }

    /// The row shows it at once, and the host has the last word.
    #[test]
    fn enter_switches_the_server_the_cursor_is_on() {
        let server = |name: &str, status| McpServer {
            name: name.into(),
            status,
            transport: None,
        };
        let told = SessionView {
            mcp: vec![
                server("files", connected(1, 0)),
                server(NAME, McpStatus::Disabled),
            ],
            ..SessionView::default()
        };
        let mut p = McpPicker::new();
        p.open(&told);
        p.list.handle_paste(NAME);
        for is_on in [true, false] {
            let switched = p.handle_key(key(KeyCode::Enter));
            assert_eq!(switched, Some((NAME.to_owned(), is_on)));
        }
        assert!(p.list.is_open());
    }
}
