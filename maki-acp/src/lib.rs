pub mod commands;
pub mod connection;
pub mod elicitation;
mod factory;
pub mod methods;
pub mod permissions;
mod pump;
pub mod router;
pub mod server;
pub mod translate;

pub use router::RELAYED_ENV;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::permissions::PluginRuleStore;
use maki_agent::prompt::ResolvedPrompts;
use maki_agent::{AgentConfig, CancelToken, HostPrompt};
use maki_config::project::TrustMode;
use maki_config::{ModelPolicy, SessionDefaults, TrustConfig};
use maki_providers::Timeouts;
use maki_providers::model::Model;
use maki_server::{HostSettings, LuaHost};
use maki_storage::StateDir;

/// What the launch folder's plugin host, `init.lua` and model give every
/// session this process runs.
pub struct ProjectStack {
    pub model: Model,
    pub config: AgentConfig,
    pub timeouts: Timeouts,
    pub prompt_slots: Arc<ResolvedPrompts>,
    /// ACP exposes no toggles of its own, so the `always_*` knobs are the whole
    /// answer for every prompt this server runs.
    pub defaults: SessionDefaults,
    pub model_policy: Arc<ModelPolicy>,
    pub plugin_rules: Arc<PluginRuleStore>,
    /// Folders the global `init.lua` answered for in advance. ACP never asks,
    /// so this is the only yes a cwd with no stored decision can get.
    pub trust_policy: Arc<TrustConfig>,
    pub yolo: bool,
    /// The plugin host that hears every session's events, and its end when
    /// it closes, is replaced or the server exits. `None` runs sessions that
    /// no plugin hears of.
    pub lua: Option<LuaHost>,
}

pub struct AcpParams {
    pub stack: ProjectStack,
    /// The canonical folder `maki acp` was launched in. One process serves one
    /// folder.
    pub launch_dir: PathBuf,
    /// The env a child `maki acp` for another folder starts with: the process
    /// env from before any `.env` was loaded, so this folder's `.env` never
    /// leaks into another project.
    pub child_env: Vec<(OsString, OsString)>,
    /// `false` in a child started by the relay ([`RELAYED_ENV`]): it runs every
    /// session itself, whatever its folder, so relaying never recurses.
    pub relay: bool,
    /// How a session cwd with no stored trust decision is treated. `--trust`
    /// makes it [`TrustMode::Session`], which covers every cwd the client picks.
    pub trust_mode: TrustMode,
    pub storage: StateDir,
    /// `false` keeps every tool call blocking. Otherwise calls can move to the
    /// background and their results ride the next prompt. The server is long
    /// lived, so it never waits for them: closing the session stops them.
    pub background: bool,
    pub host_prompt: HostPrompt,
    /// How the host treats its sessions: `unattended_asks` from config, and
    /// `--no-commands` as `custom_commands`.
    pub settings: HostSettings,
    /// Firing it shuts the server down as end of input does, without waiting
    /// for the client to close stdin.
    pub stop: CancelToken,
}

pub async fn run(params: AcpParams) -> color_eyre::Result<()> {
    server::serve(params).await
}
