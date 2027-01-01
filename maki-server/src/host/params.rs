//! What a process says of the host it starts.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::session::Resumed;
use maki_config::{ModelPolicy, UnattendedAsks};
use maki_protocol::{ApiError, McpServerConfig};
use maki_storage::StateDir;

use super::terminal::TerminalPrograms;
use super::ui::PluginUi;
use crate::lua::LuaHost;
use crate::persist::StorageWriter;
use crate::services::models::Models;

/// Long enough to ride out a reconnect or a laptop lid, short enough that
/// a client that never comes back hands its asks on.
pub(super) const DEFAULT_REBIND_GRACE: Duration = Duration::from_secs(5 * 60);
/// Live events a subscriber may fall behind. A streaming turn sends a few
/// per token, so a reader that pauses for seconds stays well under it.
const DEFAULT_FEED_CAPACITY: usize = 4096;
/// Many times the feed, so a subscriber dropped for falling behind still
/// resumes from the log rather than the prefix.
const DEFAULT_RETAINED_EVENTS: usize = 64 * 1024;
/// What one session's log may hold on to, measured on the wire.
const DEFAULT_RETAINED_BYTES: usize = 31 * 1024 * 1024;
/// Hundreds of usual outputs, and little to send to a client that attaches over a slow
/// link.
pub(super) const DEFAULT_EARLIER_BYTES: usize = 2 * 1024 * 1024;

/// Builds what a session runs on: model, tools, config, MCP and the rest of
/// the process's stack. The host applies the client's `StartConfig` over
/// what it builds.
#[async_trait]
pub trait SessionFactory: Send + Sync {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError>;

    /// What models the sessions may run on. The host checks an open's model
    /// against it before `setup`, so a refused one sets nothing up, and its
    /// sessions run under it whatever their setup says.
    fn model_policy(&self) -> Arc<ModelPolicy>;

    /// What the sessions' models talk to, `None` for the providers the
    /// process registered.
    fn connector(&self) -> Option<Arc<dyn Connector>> {
        None
    }

    /// The model that a session on `model` goes on with, now that somebody signed in here.
    async fn after_login(&self, model: String) -> String {
        model
    }
}

/// One session to set up. The host owns ids, claims and transcripts, and
/// hands `resumed` through for the setup to carry.
pub struct SetupRequest {
    pub cwd: PathBuf,
    pub resumed: Resumed,
    /// The client's own servers for this session, to start beside the
    /// project's, see [`crate::services::mcp::SharedMcp`].
    pub mcp_servers: Vec<McpServerConfig>,
}

pub struct HostParams {
    pub factory: Arc<dyn SessionFactory>,
    pub storage: StateDir,
    /// `None` runs sessions no plugin hears of.
    pub lua: Option<LuaHost>,
    /// What those plugins show, if the clients draw it, run their commands and press their
    /// keys. Any other host refuses `Command::Ui`.
    pub ui: Option<PluginUi>,
    pub settings: HostSettings,
    /// The own host of a TUI. The person in front of it opened each session here, so one
    /// brings back the permission rules and the yolo of its file, which no other host does.
    pub is_tui: bool,
    /// The one of a process whose hosts follow each other, which outlives them all. What it
    /// cannot write is the process's to say in the end. `None` gives the host one of its own,
    /// which ends with [`LocalHost::end`].
    pub writer: Option<Arc<StorageWriter>>,
    /// What `SessionEvent::Models` tells, as it grows.
    pub models: Models,
    /// What runs in the terminals of the clients. Any host but that of a TUI refuses them.
    pub terminals: Option<TerminalPrograms>,
}

impl HostParams {
    /// What every host needs. The rest defaults: no plugins and
    /// [`HostSettings::default`], so a caller names only what it changes.
    pub fn new(factory: Arc<dyn SessionFactory>, storage: StateDir) -> Self {
        Self {
            factory,
            storage,
            lua: None,
            ui: None,
            settings: HostSettings::default(),
            is_tui: false,
            writer: None,
            models: Models::default(),
            terminals: None,
        }
    }
}

/// How a host treats its subscribers. None of it is on the wire.
#[derive(Debug, Clone)]
pub struct HostSettings {
    /// The canonical folder of a host that serves clients over a wire. It opens a
    /// session nowhere else, whose project would run under the config, `.env` and
    /// trust of this one. `None` goes where the request says.
    pub folder: Option<PathBuf>,
    /// What an ask nobody attached answers does (decision 7). A process
    /// nobody can attach to (`maki -p`) denies at once with a zero
    /// `deny_after`.
    pub unattended_asks: UnattendedAsks,
    /// How long a subscription whose stream dropped stays in `Clients`,
    /// rebindable and attending its asks (decision 15).
    pub rebind_grace: Duration,
    /// Live events a subscriber may fall behind before the host drops it
    /// (decision 21).
    pub feed_capacity: usize,
    /// The log keeps its newest events within both of these. A resume from
    /// before them gets the prefix instead (decision 21). With no events to keep
    /// it does not measure them either.
    pub retained_events: usize,
    pub retained_bytes: usize,
    /// What a session told of the calls and subagents of its earlier turns may take as
    /// it opens, the newest first (decision 39). A host whose clients show none of them
    /// sets 0. The own host of a TUI tells them all.
    pub earlier_bytes: usize,
    /// `false` (`--no-commands`) offers only `/compact` and MCP prompts, no
    /// custom commands from disk.
    pub custom_commands: bool,
    /// Whether a session tells its first user what of a permissions file does not
    /// count, and that nobody answered for its folder yet, so the project files stayed
    /// out. A process that says so before it opens a session leaves it off.
    pub tells_open_trust: bool,
    /// Whether a session whose model cannot be reached as it opens ends with the error.
    /// Otherwise it goes on with a notice, and a switch connects it. One to the model it is
    /// on does too, after a login.
    pub ends_without_model: bool,
    /// Whether a session ends once its last client left it, as soon as it has no work. A host
    /// whose clients come back to one leaves this off.
    pub ends_left: bool,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            folder: None,
            custom_commands: true,
            tells_open_trust: false,
            ends_without_model: false,
            ends_left: false,
            unattended_asks: UnattendedAsks::default(),
            rebind_grace: DEFAULT_REBIND_GRACE,
            feed_capacity: DEFAULT_FEED_CAPACITY,
            retained_events: DEFAULT_RETAINED_EVENTS,
            retained_bytes: DEFAULT_RETAINED_BYTES,
            earlier_bytes: DEFAULT_EARLIER_BYTES,
        }
    }
}
