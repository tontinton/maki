//! The `SessionApi` contract as a suite any host runs, and what it runs on:
//! a scripted model, tools that ask, a scripted plugin's UI, and a
//! [`LocalHost`] built from them. WP11 runs the same [`Case`]s against
//! `RemoteHost`.

mod bodies;
mod login;
mod provider;
pub mod sessions;
mod suite;
mod tools;
mod ui;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::tools::{LocalTools, ToolRegistry};
use maki_agent::{AgentConfig, CancelToken, HostPrompt, PermissionsConfig, SessionDefaults};
use maki_config::ModelPolicy;
use maki_config::project::{self, TrustMode};
use maki_protocol::ApiError;
use maki_providers::Timeouts;
use maki_storage::StateDir;
use tempfile::TempDir;

pub use bodies::{BodyEdit, LiveBody, body_edit, body_runner};
pub use login::{
    LOGIN_CODE, LOGIN_PASTE, LOGIN_PROVIDER, LOGIN_URL, SIGNED_IN_PROVIDER, ScriptedLogins,
    WRONG_PASTE,
};
pub use provider::{ScriptedProvider, Turn};
pub use suite::{Case, Watch, body_lines, chatty_call, guarded_call};
pub use tools::{CHATTY_LINE_GAP, chatty_line};

use crate::host::{HostParams, HostSettings, LocalHost, SessionFactory, SetupRequest, TrustGate};
use crate::services::login::Logins;
use crate::services::trust::{self, AskTrust};

/// The one model spec the scripted policy refuses.
pub const EXCLUDED_MODEL: &str = "scripted/excluded-model";
const INVALID_POLICY: &str = "the scripted model policy compiles";
const NO_STATE_DIR: &str = "a temporary folder for the host's sessions";

/// A host whose sessions run on `provider`, the suite's tools and its
/// scripted plugin UI, keeping their files in `storage`.
pub fn local_host(
    provider: ScriptedProvider,
    storage: StateDir,
    settings: HostSettings,
) -> LocalHost {
    LocalHost::new(HostParams {
        settings,
        plugin_ui: Some(ui::plugin_ui()),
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

/// [`local_host`] as `maki serve` starts a worker in `cwd`: it says the
/// trust it started with, and each session in a folder nobody answered for
/// asks whether to trust it first.
pub fn asking_trust_host(provider: ScriptedProvider, storage: StateDir, cwd: &Path) -> LocalHost {
    let trusted = project::resolve(&storage, cwd, TrustMode::Consult)
        .project_config
        .is_trusted();
    let stack = ScriptedStack {
        ask_trust: Some((storage.clone(), AskTrust::new(trusted))),
        ..ScriptedStack::new(provider)
    };
    LocalHost::new(HostParams {
        plugin_ui: Some(ui::plugin_ui()),
        trusted: Some(trusted),
        ..HostParams::new(Arc::new(stack), storage)
    })
}

/// Every session on the scripted model with default config, trusted for
/// the session only. Its model policy refuses [`EXCLUDED_MODEL`], and it
/// signs in through [`ScriptedLogins`].
pub struct ScriptedStack {
    connector: Arc<dyn Connector>,
    registry: Arc<ToolRegistry>,
    model_policy: Arc<ModelPolicy>,
    /// Set for a worker that asks for its folder's trust, with the store
    /// that keeps the answer.
    ask_trust: Option<(StateDir, AskTrust)>,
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
            ask_trust: None,
        }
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
        let project_config =
            project::resolve_noninteractive(&cwd, TrustMode::Session).project_config;
        Ok(SessionSetup {
            model: ScriptedProvider::model(),
            registry: Arc::clone(&self.registry),
            config: AgentConfig::default(),
            permissions_config: PermissionsConfig::default(),
            timeouts: Timeouts::default(),
            mcp_handle: None,
            mcp_error: None,
            initial_wd: cwd,
            resumed,
            yolo: false,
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

    fn logins(&self) -> Option<Arc<dyn Logins>> {
        Some(Arc::new(ScriptedLogins))
    }

    fn trust_gate(&self, cwd: &Path) -> Option<TrustGate> {
        let (storage, asking) = self.ask_trust.as_ref()?;
        Some(trust::trust_gate(cwd, storage, TrustMode::Consult, asking))
    }
}
