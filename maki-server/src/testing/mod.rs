//! The `SessionApi` contract as a suite any host runs, and what it runs on:
//! a scripted model, tools that ask, a scripted plugin's UI, and a
//! [`LocalHost`] built from them. WP11 runs the same [`Case`]s against
//! `RemoteHost`.

mod login;
mod provider;
mod suite;
mod tools;
mod ui;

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

pub use login::{
    LOGIN_CODE, LOGIN_PASTE, LOGIN_PROVIDER, LOGIN_URL, SIGNED_IN_PROVIDER, ScriptedLogins,
    WRONG_PASTE,
};
pub use provider::{ScriptedProvider, Turn};
pub use suite::{Case, guarded_call};

use crate::host::{HostParams, HostSettings, LocalHost, SessionFactory, SetupRequest};
use crate::services::login::Logins;

/// The one model spec the scripted policy refuses.
pub const EXCLUDED_MODEL: &str = "scripted/excluded-model";
const INVALID_POLICY: &str = "the scripted model policy compiles";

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

/// Every session on the scripted model with default config, trusted for
/// the session only. Its model policy refuses [`EXCLUDED_MODEL`], and it
/// signs in through [`ScriptedLogins`].
pub struct ScriptedStack {
    provider: ScriptedProvider,
    registry: Arc<ToolRegistry>,
    model_policy: Arc<ModelPolicy>,
}

impl ScriptedStack {
    pub fn new(provider: ScriptedProvider) -> Self {
        let policy = ModelPolicy::new(&[], &[EXCLUDED_MODEL.into()]).expect(INVALID_POLICY);
        Self {
            provider,
            registry: tools::registry(),
            model_policy: Arc::new(policy),
        }
    }
}

#[async_trait]
impl SessionFactory for ScriptedStack {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
        let SetupRequest {
            cwd,
            resumed,
            claim,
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
            initial_wd: cwd,
            resumed,
            claim,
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
        Some(Arc::new(self.provider.clone()))
    }

    fn logins(&self) -> Option<Arc<dyn Logins>> {
        Some(Arc::new(ScriptedLogins))
    }
}
