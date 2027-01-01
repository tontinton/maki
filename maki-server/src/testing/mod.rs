//! The `SessionApi` contract as a suite any host runs, and what it runs on:
//! a scripted model, tools that ask, a scripted plugin's UI, and a
//! [`LocalHost`] built from them. WP11 runs the same [`Case`]s against
//! `RemoteHost`.

mod bodies;
mod provider;
pub mod sessions;
mod suite;
mod tools;

use std::sync::Arc;

use async_trait::async_trait;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::tools::{LocalTools, ToolRegistry};
use maki_agent::{
    AgentConfig, CancelToken, HostPrompt, PermissionsConfig, SessionDefaults, ToolOutputLines,
};
use maki_config::ModelPolicy;
use maki_config::project::{self, TrustMode};
use maki_protocol::ApiError;
use maki_providers::Timeouts;
use maki_storage::StateDir;
use tempfile::TempDir;

pub use crate::host::stored_view;
pub use bodies::{BodyEdit, LiveBody, body_edit, body_runner};
pub use provider::{ScriptedProvider, Turn};
pub use suite::{Case, Watch, body_lines, chatty_call, guarded_call};
pub use tools::{CHATTY_LINE_GAP, chatty_line};

use crate::host::{HostParams, HostSettings, LocalHost, SessionFactory, SetupRequest};

/// The one model spec the scripted policy refuses.
pub const EXCLUDED_MODEL: &str = "scripted/excluded-model";
const INVALID_POLICY: &str = "the scripted model policy compiles";
const NO_STATE_DIR: &str = "a temporary folder for the host's sessions";

/// A host whose sessions run on `provider` and the suite's tools, keeping their
/// files in `storage`.
pub fn local_host(
    provider: ScriptedProvider,
    storage: StateDir,
    settings: HostSettings,
) -> LocalHost {
    LocalHost::new(HostParams {
        settings,
        ..HostParams::new(Arc::new(ScriptedStack::new(provider)), storage)
    })
}

/// A [`local_host`] whose sessions answer from `script`, and the folder it
/// keeps them in, which must outlive it.
pub fn scripted_host(script: Vec<Turn>, settings: HostSettings) -> (Arc<LocalHost>, TempDir) {
    let state = TempDir::new().expect(NO_STATE_DIR);
    let storage = StateDir::from_path(state.path().to_path_buf());
    let host = local_host(ScriptedProvider::new(script), storage, settings);
    (Arc::new(host), state)
}

/// [`local_host`] as `maki acp` runs one: a session in a folder nobody answered for says so.
pub fn consulting_host(
    provider: ScriptedProvider,
    storage: StateDir,
    settings: HostSettings,
) -> LocalHost {
    let stack = ScriptedStack {
        consults: Some(storage.clone()),
        ..ScriptedStack::new(provider)
    };
    LocalHost::new(HostParams {
        settings: HostSettings {
            tells_open_trust: true,
            ..settings
        },
        ..HostParams::new(Arc::new(stack), storage)
    })
}

/// Every session on the scripted model with default config, trusted for
/// the session only unless it is a [`consulting_host`]'s. Its model policy refuses [`EXCLUDED_MODEL`].
pub struct ScriptedStack {
    connector: Arc<dyn Connector>,
    registry: Arc<ToolRegistry>,
    model_policy: Arc<ModelPolicy>,
    config: AgentConfig,
    /// The trust store its sessions go by. `None` trusts every folder.
    consults: Option<StateDir>,
    yolo: bool,
}

impl ScriptedStack {
    pub fn new(provider: ScriptedProvider) -> Self {
        Self::with_registry(provider, tools::registry())
    }

    /// Runs the tools of `registry`, like a plugin host's, not the suite's.
    pub fn with_registry(connector: impl Connector + 'static, registry: Arc<ToolRegistry>) -> Self {
        let policy = ModelPolicy::new(&[], &[EXCLUDED_MODEL.into()]).expect(INVALID_POLICY);
        Self {
            connector: Arc::new(connector),
            registry,
            model_policy: Arc::new(policy),
            config: AgentConfig::default(),
            consults: None,
            yolo: false,
        }
    }

    /// A compaction keeps the last `tail` tokens as they are.
    pub fn keeping(mut self, tail: u32) -> Self {
        self.config.compaction_keep_recent = tail;
        self
    }

    /// As with `--yolo`, if `on`.
    pub fn with_yolo(self, on: bool) -> Self {
        Self { yolo: on, ..self }
    }

    /// Its policy refuses `model`, and no other.
    pub fn refusing(self, model: &str) -> Self {
        let policy = ModelPolicy::new(&[], &[model.into()]).expect(INVALID_POLICY);
        Self {
            model_policy: Arc::new(policy),
            ..self
        }
    }
}

#[async_trait]
impl SessionFactory for ScriptedStack {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
        let SetupRequest {
            cwd,
            resumed,
            mcp_servers: _,
        } = request;
        let project_config = match &self.consults {
            Some(storage) => project::resolve(storage, &cwd, TrustMode::Consult),
            None => project::resolve_noninteractive(&cwd, TrustMode::Session),
        }
        .project_config;
        Ok(SessionSetup {
            model: ScriptedProvider::model(),
            registry: Arc::clone(&self.registry),
            config: self.config.clone(),
            tool_output_lines: ToolOutputLines::default(),
            permissions: None,
            permissions_config: PermissionsConfig::default(),
            timeouts: Timeouts::default(),
            mcp_handle: None,
            mcp_error: None,
            initial_wd: cwd,
            resumed,
            yolo: self.yolo,
            host_prompt: HostPrompt::default(),
            defaults: SessionDefaults::default(),
            model_policy: Arc::clone(&self.model_policy),
            plugin_rules: Arc::default(),
            project_config,
            local_tools: LocalTools::default(),
            stop: CancelToken::none(),
        })
    }

    fn model_policy(&self) -> Arc<ModelPolicy> {
        Arc::clone(&self.model_policy)
    }

    fn connector(&self) -> Option<Arc<dyn Connector>> {
        Some(Arc::clone(&self.connector))
    }
}
