//! The [`SessionFactory`] a process opens its own sessions with: `-p`, the
//! SDK and ACP alike.

use std::sync::Arc;

use async_trait::async_trait;
use maki_agent::headless::SessionSetup;
use maki_agent::permissions::PluginRuleStore;
use maki_agent::tools::{LocalTools, ToolRegistry};
use maki_agent::{AgentConfig, CancelToken, HostPrompt, ToolOutputLines};
use maki_config::project::TrustMode;
use maki_config::{ModelPolicy, SessionDefaults, TrustConfig, load_permissions};
use maki_protocol::ApiError;
use maki_providers::Timeouts;
use maki_providers::model::Model;
use maki_storage::StateDir;

use crate::host::{SessionFactory, SetupRequest};
use crate::services::mcp::SharedMcp;
use crate::services::trust;

/// The process's plugins, `init.lua` and model, under each session folder's
/// own trust and permissions, on MCP servers the sessions share. A `-p`
/// session's folder is the launch folder, so the rule is ACP's for every
/// frontend. Plugins answer for their prompt slots before each run, through
/// the runtime.
pub struct StackFactory {
    pub model: Model,
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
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
    pub mcp: SharedMcp,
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
        let servers = self.mcp.join(&cwd, &mcp_servers, project_config.clone());
        let (mcp_handle, mcp_error) = servers.await;
        Ok(SessionSetup {
            model: self.model.clone(),
            registry: Arc::clone(ToolRegistry::global_arc()),
            config: self.config.clone(),
            tool_output_lines: self.tool_output_lines,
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
}

#[cfg(test)]
mod tests {
    use std::fs;

    use maki_agent::session::Resumed;
    use maki_storage::id::{MakiId, SessionRef};
    use tempfile::TempDir;

    use super::*;
    use crate::services::mcp::McpStartup;

    const MODEL: &str = "anthropic/claude-sonnet-4-5";
    const OUTPUT_LINES: ToolOutputLines = ToolOutputLines {
        bash: ToolOutputLines::DEFAULT.bash + 1,
        ..ToolOutputLines::DEFAULT
    };
    const CONFIG_DIR: &str = ".maki";
    const CONFIG_FILE: &str = "mcp.toml";
    const SERVERS: &str = r#"
[mcp.off]
command = ["/nonexistent/mcp-server"]
enabled = false
"#;

    fn factory(state: &TempDir) -> StackFactory {
        StackFactory {
            model: Model::from_spec(MODEL).unwrap(),
            config: AgentConfig::default(),
            tool_output_lines: OUTPUT_LINES,
            timeouts: Timeouts::default(),
            defaults: SessionDefaults::default(),
            model_policy: Arc::default(),
            plugin_rules: Arc::default(),
            host_prompt: HostPrompt::default(),
            yolo: false,
            storage: StateDir::from_path(state.path().to_path_buf()),
            trust_mode: TrustMode::Session,
            trust_policy: Arc::default(),
            mcp: SharedMcp::new(McpStartup::Background),
            stop: CancelToken::none(),
        }
    }

    fn request(cwd: &TempDir) -> SetupRequest {
        SetupRequest {
            cwd: cwd.path().to_path_buf(),
            resumed: Resumed::empty(SessionRef::from(MakiId::generate())),
            mcp_servers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn two_sessions_of_a_host_share_their_mcp_servers() {
        let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let dir = cwd.path().join(CONFIG_DIR);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), SERVERS).unwrap();
        let factory = factory(&state);

        let first = factory.setup(request(&cwd)).await.unwrap();
        let second = factory.setup(request(&cwd)).await.unwrap();

        let [first, second] = [first, second].map(|setup| setup.mcp_handle.unwrap());
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn a_session_draws_as_many_lines_as_the_config_says() {
        let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let setup = factory(&state).setup(request(&cwd)).await.unwrap();
        assert_eq!(setup.tool_output_lines, OUTPUT_LINES);
    }
}
