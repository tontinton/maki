//! What every session this process opens runs on: the launch folder's stack,
//! with the folder's trust, permissions and MCP servers per session.

use std::sync::Arc;

use async_trait::async_trait;
use maki_agent::headless::SessionSetup;
use maki_agent::tools::{LocalTools, ToolRegistry};
use maki_agent::{CancelToken, HostPrompt};
use maki_config::ModelPolicy;
use maki_config::project::TrustMode;
use maki_protocol::ApiError;
use maki_server::services::{mcp, trust};
use maki_server::{SessionFactory, SetupRequest};
use maki_storage::StateDir;

use crate::ProjectStack;

pub(crate) struct Stack {
    pub(crate) project: ProjectStack,
    pub(crate) storage: StateDir,
    pub(crate) trust_mode: TrustMode,
    pub(crate) host_prompt: HostPrompt,
}

#[async_trait]
impl SessionFactory for Stack {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
        let SetupRequest {
            cwd,
            resumed,
            claim,
            mcp_servers,
        } = request;
        let stack = &self.project;
        let project_config = trust::session_project_config(
            &cwd,
            &self.storage,
            self.trust_mode,
            &stack.trust_policy,
        );
        let mcp_handle =
            mcp::start(&cwd, mcp::injected(&mcp_servers), project_config.clone()).await;
        Ok(SessionSetup {
            model: stack.model.clone(),
            registry: Arc::clone(ToolRegistry::global_arc()),
            config: stack.config.clone(),
            permissions_config: maki_config::load_permissions(&project_config),
            timeouts: stack.timeouts,
            prompt_slots: Arc::clone(&stack.prompt_slots),
            mcp_handle,
            initial_wd: cwd,
            resumed,
            claim,
            yolo: stack.yolo,
            host_prompt: self.host_prompt.clone(),
            defaults: stack.defaults,
            model_policy: Arc::clone(&stack.model_policy),
            plugin_rules: Arc::clone(&stack.plugin_rules),
            project_config,
            local_tools: LocalTools::default(),
            // The session's own close stops it.
            stop: CancelToken::none(),
        })
    }

    fn model_policy(&self) -> Arc<ModelPolicy> {
        Arc::clone(&self.project.model_policy)
    }
}
