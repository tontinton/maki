//! The [`SessionFactory`] a process opens its own sessions with: `-p`, the
//! SDK and ACP alike.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use maki_agent::headless::SessionSetup;
use maki_agent::permissions::PluginRuleStore;
use maki_agent::tools::{LocalTools, ToolRegistry};
use maki_agent::{AgentConfig, CancelToken, HostPrompt};
use maki_config::project::TrustMode;
use maki_config::{ModelPolicy, SessionDefaults, TrustConfig, load_permissions};
use maki_protocol::ApiError;
use maki_providers::Timeouts;
use maki_providers::model::Model;
use maki_storage::StateDir;

use crate::host::{SessionFactory, SetupRequest, TrustGate};
use crate::services::login::{Logins, OAuthLogins};
use crate::services::mcp::{self, McpStartup};
use crate::services::trust::{self, AskTrust};

/// The process's plugins, `init.lua` and model, under each session folder's
/// own trust, permissions and MCP servers. A `-p` session's folder is the
/// launch folder, so the rule is ACP's for every frontend. Plugins answer
/// for their prompt slots before each run, through the runtime.
pub struct StackFactory {
    pub model: Model,
    pub config: AgentConfig,
    pub timeouts: Timeouts,
    /// The `always_*` knobs.
    pub defaults: SessionDefaults,
    pub model_policy: Arc<ModelPolicy>,
    pub plugin_rules: Arc<PluginRuleStore>,
    pub host_prompt: HostPrompt,
    /// `--yolo` or `always_yolo`, over every folder's permissions.
    pub yolo: bool,
    pub storage: StateDir,
    /// How a folder with no stored trust decision is treated. `--trust`
    /// makes it [`TrustMode::Session`], which covers every folder.
    pub trust_mode: TrustMode,
    /// Folders the global `init.lua` answered for in advance. Nothing asks
    /// here, so this is the only yes a folder with no stored decision gets.
    pub trust_policy: Arc<TrustConfig>,
    /// `Some` has each session in a folder nobody answered for ask its
    /// client whether to trust it, unless `trust.prompt` is off. Only a
    /// daemon's worker asks: its client sits in front of a card, and the
    /// daemon restarts it once the answer changed the folder's trust.
    pub ask_trust: Option<AskTrust>,
    pub mcp: McpStartup,
    /// Stops every session, beside each one's own close.
    pub stop: CancelToken,
}

#[async_trait]
impl SessionFactory for StackFactory {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
        let SetupRequest {
            cwd,
            resumed,
            mcp_servers,
        } = request;
        let project_config =
            trust::session_project_config(&cwd, &self.storage, self.trust_mode, &self.trust_policy);
        let (mcp_handle, mcp_error) =
            mcp::start(&cwd, &mcp_servers, project_config.clone(), self.mcp).await;
        Ok(SessionSetup {
            model: self.model.clone(),
            registry: Arc::clone(ToolRegistry::global_arc()),
            config: self.config.clone(),
            permissions_config: load_permissions(&project_config),
            timeouts: self.timeouts,
            mcp_handle,
            mcp_error,
            initial_wd: cwd,
            resumed,
            yolo: self.yolo,
            host_prompt: self.host_prompt.clone(),
            defaults: self.defaults,
            model_policy: Arc::clone(&self.model_policy),
            plugin_rules: Arc::clone(&self.plugin_rules),
            project_config,
            local_tools: LocalTools::default(),
            stop: self.stop.clone(),
        })
    }

    fn model_policy(&self) -> Arc<ModelPolicy> {
        Arc::clone(&self.model_policy)
    }

    fn logins(&self) -> Option<Arc<dyn Logins>> {
        Some(Arc::new(OAuthLogins::new(self.storage.clone())))
    }

    fn trust_gate(&self, cwd: &Path) -> Option<TrustGate> {
        let asking = self
            .ask_trust
            .as_ref()
            .filter(|_| self.trust_policy.prompt)?;
        Some(trust::trust_gate(
            cwd,
            &self.storage,
            self.trust_mode,
            asking,
        ))
    }
}
