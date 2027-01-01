//! The [`SessionFactory`] a process opens its own sessions with: `-p`, the
//! SDK and ACP alike, and a TUI with what it settled as it started.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use maki_agent::headless::{Connector, SessionSetup};
use maki_agent::permissions::{PermissionManager, PluginRuleStore};
use maki_agent::tools::{LocalTools, ToolRegistry};
use maki_agent::{AgentConfig, CancelToken, HostPrompt, ToolOutputLines};
use maki_config::project::TrustMode;
use maki_config::{ModelPolicy, SessionDefaults, TrustConfig, load_permissions};
use maki_protocol::ApiError;
use maki_providers::Timeouts;
use maki_providers::model::Model;
use maki_storage::StateDir;

use crate::host::{SessionFactory, SetupRequest};
use crate::services::first_login::FirstLogin;
use crate::services::mcp::SharedMcp;
use crate::services::trust;

/// The process's plugins, `init.lua` and model, under each session folder's
/// own trust and permissions, on MCP servers the sessions share. A `-p`
/// session's folder is the launch folder, so the rule is ACP's for every
/// frontend. Plugins answer for their prompt slots before each run, through
/// the runtime.
pub struct StackFactory {
    pub model: Model,
    /// Set if `model` only stands in for the one that nobody signed in for yet.
    pub first_login: Option<Arc<FirstLogin>>,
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
    /// `None` looks at the folder of each session anew.
    pub fixed: Option<Fixed>,
    pub mcp: SharedMcp,
    /// Stops every session, beside each one's own close.
    pub stop: CancelToken,
}

/// What a TUI settled as it started. It counts for every session it opens, also for one in
/// another folder after a `/cd`.
pub struct Fixed {
    /// The one it started in, whose MCP servers all its sessions run on.
    pub folder: PathBuf,
    /// The rules of that folder with its `--yolo`, and the trust its user gave it. "Not now" is
    /// stored nowhere, so nobody can look that up. Each session gets a fork, and keeps its own
    /// rules to itself.
    pub permissions: Arc<PermissionManager>,
}

#[async_trait]
impl SessionFactory for StackFactory {
    async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
        let SetupRequest {
            cwd,
            resumed,
            mcp_servers,
        } = request;
        let (folder, permissions, project_config, permissions_config) = match &self.fixed {
            Some(Fixed {
                folder,
                permissions,
            }) => (
                folder,
                Some(Arc::new(permissions.fork())),
                permissions.project_config().clone(),
                permissions.saved_config(),
            ),
            None => {
                let (mode, policy) = (self.trust_mode, &self.trust_policy);
                let project = trust::session_project_config(&cwd, &self.storage, mode, policy);
                let rules = load_permissions(&project);
                (&cwd, None, project, rules)
            }
        };
        let servers = self.mcp.join(folder, &mcp_servers, project_config.clone());
        let (mcp_handle, mcp_error) = servers.await;
        let found = match &self.first_login {
            Some(login) => login.model().await,
            None => None,
        };
        Ok(SessionSetup {
            model: found.unwrap_or_else(|| self.model.clone()),
            registry: Arc::clone(ToolRegistry::global_arc()),
            config: self.config.clone(),
            tool_output_lines: self.tool_output_lines,
            permissions,
            permissions_config,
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

    fn connector(&self) -> Option<Arc<dyn Connector>> {
        let login = Arc::clone(self.first_login.as_ref()?);
        Some(login)
    }

    async fn after_login(&self, model: String) -> String {
        match &self.first_login {
            Some(login) => login.instead_of(model).await,
            None => model,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use maki_agent::PermissionsConfig;
    use maki_agent::session::Resumed;
    use maki_config::project;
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

    const OTHER_SERVERS: &str = r#"
[mcp.other]
command = ["/nonexistent/other-server"]
enabled = false
"#;
    const NO_SERVERS: &str = "a session has no servers";

    fn factory(state: &TempDir) -> StackFactory {
        StackFactory {
            model: Model::from_spec(MODEL).unwrap(),
            first_login: None,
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
            fixed: None,
            mcp: SharedMcp::new(McpStartup::Background),
            stop: CancelToken::none(),
        }
    }

    fn with_servers(cwd: &TempDir, servers: &str) {
        let dir = cwd.path().join(CONFIG_DIR);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), servers).unwrap();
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
        with_servers(&cwd, SERVERS);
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

    /// The other folder brings its own servers, and nobody trusted it.
    #[tokio::test]
    async fn a_session_after_cd_runs_on_the_rules_of_the_start() {
        let (start, elsewhere) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let state = TempDir::new().unwrap();
        with_servers(&start, SERVERS);
        with_servers(&elsewhere, OTHER_SERVERS);
        let permissions = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            start.path().to_path_buf(),
            project::resolve_noninteractive(start.path(), TrustMode::Session).project_config,
            Arc::default(),
        ));
        let factory = StackFactory {
            trust_mode: TrustMode::Consult,
            fixed: Some(Fixed {
                folder: start.path().to_path_buf(),
                permissions: Arc::clone(&permissions),
            }),
            ..factory(&state)
        };

        let first = factory.setup(request(&start)).await.unwrap();
        let after_cd = factory.setup(request(&elsewhere)).await.unwrap();

        assert_eq!(after_cd.initial_wd, elsewhere.path());
        assert!(after_cd.project_config.is_trusted());
        let own = [&first, &after_cd].map(|setup| setup.permissions.clone().unwrap());
        assert!(own.iter().all(|own| own.shares_saved_rules(&permissions)));
        assert!(!Arc::ptr_eq(&own[0], &own[1]));
        let servers = [first, after_cd].map(|setup| setup.mcp_handle);
        let [Some(first), Some(after_cd)] = servers else {
            panic!("{NO_SERVERS}");
        };
        assert!(Arc::ptr_eq(&first, &after_cd));
    }
}
