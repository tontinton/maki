//! The `SessionApi` contract as a suite any host runs, and what it runs on:
//! a scripted model, tools that ask, and a [`LocalHost`] built from them.
//! WP11 runs the same [`Case`]s against `RemoteHost`.

mod provider;
mod suite;
mod tools;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::session::Resumed;
use maki_agent::tools::{LocalTools, ToolRegistry};
use maki_agent::{AgentConfig, CancelToken, HostPrompt, PermissionsConfig, SessionDefaults};
use maki_config::project::{self, TrustMode};
use maki_protocol::ApiError;
use maki_providers::Timeouts;
use maki_storage::StateDir;
use maki_storage::sessions::SessionClaim;

pub use provider::{ScriptedProvider, Turn};
pub use suite::{Case, guarded_call};

use crate::host::{HostParams, HostSettings, LocalHost, SessionFactory};

/// A host whose sessions run on `provider` and the suite's tools, keeping
/// their files in `storage`.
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

/// Every session on the scripted model with default config, trusted for
/// the session only.
pub struct ScriptedStack {
    provider: ScriptedProvider,
    registry: Arc<ToolRegistry>,
}

impl ScriptedStack {
    pub fn new(provider: ScriptedProvider) -> Self {
        Self {
            provider,
            registry: tools::registry(),
        }
    }
}

#[async_trait]
impl SessionFactory for ScriptedStack {
    async fn setup(
        &self,
        cwd: &Path,
        resumed: Resumed,
        claim: SessionClaim,
    ) -> Result<SessionSetup, ApiError> {
        Ok(SessionSetup {
            model: ScriptedProvider::model(),
            registry: Arc::clone(&self.registry),
            config: AgentConfig::default(),
            permissions_config: PermissionsConfig::default(),
            timeouts: Timeouts::default(),
            prompt_slots: Arc::default(),
            mcp_handle: None,
            initial_wd: cwd.to_path_buf(),
            resumed,
            claim,
            yolo: false,
            host_prompt: HostPrompt::default(),
            defaults: SessionDefaults::default(),
            model_policy: Arc::default(),
            plugin_rules: Arc::default(),
            project_config: project::resolve_noninteractive(cwd, TrustMode::Session).project_config,
            local_tools: LocalTools::default(),
            stop: CancelToken::none(),
        })
    }

    fn connector(&self) -> Option<Arc<dyn Connector>> {
        Some(Arc::new(self.provider.clone()))
    }
}
