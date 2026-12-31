//! `/mcp` draws and switches the servers of the host, whichever that is.

use crossterm::event::KeyCode;
use maki_protocol::{Command, McpServer, McpStatus, SessionEvent, SessionView};
use test_case::test_case;

use super::{REASON, There, config, view_with};
use crate::agent::host::HostUpdate;
use crate::app::Msg;
use crate::components::key;
use crate::event_loop::{RunNotificationState, follow_host};

const MCP: &str = "/mcp";
const RUNS: &str = "github";
const LOCKED: &str = "linear";
const BAD_CONFIG: &str = "failed to parse mcp.toml";
const TOOLS: &str = "5 tools";
const DISABLED: &str = "disabled";

fn server(name: &str, status: McpStatus) -> McpServer {
    McpServer {
        name: name.into(),
        status,
        transport: None,
    }
}

fn told() -> SessionView {
    let runs = McpStatus::Connected {
        tools: 5,
        prompts: 0,
    };
    SessionView {
        mcp: vec![server(RUNS, runs), server(LOCKED, McpStatus::NeedsAuth)],
        mcp_error: Some(BAD_CONFIG.into()),
        ..view_with(config())
    }
}

impl There {
    /// Enter on the server that is selected, and what the host is asked for.
    fn switch(&mut self) -> Vec<(String, bool)> {
        let actions = self.app.update(Msg::Key(key(KeyCode::Enter)));
        assert!(actions.is_empty());
        let posts = self.posts().into_iter();
        posts
            .filter_map(|command| match command {
                Command::McpToggle { server, enabled } => Some((server, enabled)),
                _ => None,
            })
            .collect()
    }
}

/// A server of this machine names no host, so its row ends at the border.
#[test_case(There::open, "run 'maki mcp auth linear' on box" ; "of_another_host")]
#[test_case(There::here, "run 'maki mcp auth linear'\u{2502}" ; "of_this_process")]
fn mcp_lists_and_switches_the_servers_of_the_host(on: fn(SessionView) -> There, login: &str) {
    let mut there = on(told());
    assert!(there.run(MCP, "").is_empty());
    let screen = there.screen();
    for shown in [RUNS, TOOLS, login, BAD_CONFIG] {
        assert!(screen.contains(shown), "{shown}: {screen}");
    }

    assert_eq!(there.switch(), [(RUNS.to_owned(), false)]);
    there.tell(SessionEvent::Mcp {
        servers: vec![server(RUNS, McpStatus::Disabled)],
        error: None,
    });
    let screen = there.screen();
    assert!(screen.contains(DISABLED), "{screen}");
    for old in [TOOLS, LOCKED, BAD_CONFIG] {
        assert!(!screen.contains(old), "{old}: {screen}");
    }
    assert_eq!(there.switch(), [(RUNS.to_owned(), true)]);
}

/// Or the list would show it as off, and the next key ask for what is so already.
#[test_case(There::open ; "of_another_host")]
#[test_case(There::here ; "of_this_process")]
fn a_switch_the_host_refuses_shows_as_undone(on: fn(SessionView) -> There) {
    let mut there = on(told());
    there.run(MCP, "");
    assert_eq!(there.switch(), [(RUNS.to_owned(), false)]);

    let refused = HostUpdate::Refused {
        message: REASON.into(),
    };
    let mut notifications = RunNotificationState::default();
    follow_host(&mut there.app, &there.queue, &mut notifications, refused);

    assert_eq!(there.flash(), REASON);
    assert_eq!(there.switch(), [(RUNS.to_owned(), false)]);
}
