//! The lists a session tells its clients and its process keeps: the models it
//! can switch to, and its MCP servers.

use std::future::pending;

use maki_agent::mcp::McpHandle;
use maki_protocol::{ModelInfo, SessionEvent};
use tokio::sync::watch;

use super::log::EventLog;
use crate::services::mcp;
use crate::services::models::ModelCatalog;

pub(super) struct Lists {
    models: watch::Receiver<ModelCatalog>,
    mcp: Option<Mcp>,
    mcp_error: Option<String>,
}

struct Mcp {
    handle: McpHandle,
    changes: watch::Receiver<()>,
}

impl Lists {
    pub(super) fn new(
        models: watch::Receiver<ModelCatalog>,
        mcp: Option<McpHandle>,
        mcp_error: Option<String>,
    ) -> Self {
        let mcp = mcp.map(|handle| Mcp {
            changes: handle.changes(),
            handle,
        });
        Self {
            models,
            mcp,
            mcp_error,
        }
    }

    /// Waits for good once neither list can change any more.
    pub(super) async fn changed(&mut self) {
        let mcp = self.mcp.as_mut();
        let servers = async {
            match mcp {
                Some(mcp) => mcp.changes.changed().await.is_ok(),
                None => false,
            }
        };
        tokio::select! {
            Ok(()) = self.models.changed() => {}
            true = servers => {}
            else => pending().await,
        }
    }

    /// Each list replaces the last one, so one that is as it was told says
    /// nothing.
    pub(super) fn tell(&mut self, log: &mut EventLog) {
        let models: Vec<ModelInfo> = self
            .models
            .borrow_and_update()
            .specs()
            .iter()
            .map(|spec| ModelInfo { spec: spec.clone() })
            .collect();
        if models != log.view.models {
            log.publish(None, None, SessionEvent::Models { models });
        }
        let servers = self.mcp.as_mut().map_or_else(Vec::new, |mcp| {
            // Ahead of the load, so a change in between is heard again.
            mcp.changes.mark_unchanged();
            mcp::listed(&mcp.handle.reader().load())
        });
        if servers != log.view.mcp || self.mcp_error != log.view.mcp_error {
            let error = self.mcp_error.clone();
            log.publish(None, None, SessionEvent::Mcp { servers, error });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures::FutureExt;
    use maki_agent::headless::{Connector, SessionSetup};
    use maki_config::ModelPolicy;
    use maki_config::project::{TrustMode, resolve_noninteractive};
    use maki_protocol::{
        ApiError, AskKinds, Attendance, BackgroundMode, ClientInfo, ClientKind, Command,
        CommandKey, ExcludedTools, McpStatus, OpenSession, Policy, QuestionMode, Sequenced,
        SessionApi, SessionId, SessionView, StartConfig, Subscriber, UiSupport,
    };
    use maki_storage::StateDir;
    use tempfile::TempDir;

    use super::*;
    use crate::host::{HostParams, LocalHost, SessionFactory, SetupRequest, mint};
    use crate::services::mcp::McpStartup;
    use crate::testing::{ScriptedProvider, ScriptedStack, Watch};

    const CONFIG_DIR: &str = ".maki";
    const CONFIG_FILE: &str = "mcp.toml";
    const OFF: &str = "off";
    const BROKEN: &str = "broken";
    /// One is turned off, and the command of the other does not exist.
    const SERVERS: &str = r#"
[mcp.off]
command = ["/nonexistent/mcp-server"]
enabled = false

[mcp.broken]
command = ["/nonexistent/mcp-server"]
"#;
    const NOT_TOML: &str = "[mcp";
    const STDIO: &str = "stdio";
    const MODEL: &str = "scripted/first";
    const LATER_MODEL: &str = "scripted/second";
    const CLIENT: &str = "lists-tests";

    /// The scripted stack, on MCP servers started from a real config file.
    struct Served {
        stack: ScriptedStack,
        mcp: Option<McpHandle>,
        mcp_error: Option<String>,
    }

    #[async_trait]
    impl SessionFactory for Served {
        async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
            Ok(SessionSetup {
                mcp_handle: self.mcp.clone(),
                mcp_error: self.mcp_error.clone(),
                ..self.stack.setup(request).await?
            })
        }

        fn model_policy(&self) -> Arc<ModelPolicy> {
            self.stack.model_policy()
        }

        fn connector(&self) -> Option<Arc<dyn Connector>> {
            self.stack.connector()
        }
    }

    struct Rig {
        host: LocalHost,
        session: SessionId,
        models: watch::Sender<ModelCatalog>,
        mcp: Option<McpHandle>,
        _cwd: TempDir,
        _state: TempDir,
    }

    impl Rig {
        async fn new(config: &str) -> Self {
            let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let dir = cwd.path().join(CONFIG_DIR);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(CONFIG_FILE), config).unwrap();
            let project = resolve_noninteractive(cwd.path(), TrustMode::Session).project_config;
            let (mcp, mcp_error) =
                mcp::start(cwd.path(), &[], project, McpStartup::Background).await;
            let factory = Served {
                stack: ScriptedStack::new(ScriptedProvider::new(Vec::new())),
                mcp: mcp.clone(),
                mcp_error,
            };
            let (models, known) = watch::channel(ModelCatalog::new(vec![MODEL.into()]));
            let storage = StateDir::from_path(state.path().to_path_buf());
            let host = LocalHost::new(HostParams {
                models: known,
                ..HostParams::new(Arc::new(factory), storage)
            });
            let session = open(&host, cwd.path()).await;
            Self {
                host,
                session,
                models,
                mcp,
                _cwd: cwd,
                _state: state,
            }
        }

        async fn watch(&self) -> Watch {
            let subscriber = Subscriber {
                attendance: Attendance::Interactive,
                asks: AskKinds::default(),
                ui: UiSupport::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            };
            Watch::attach(&self.host, &self.session, subscriber).await
        }

        /// Once the server that cannot start is known not to.
        async fn settled(&self) -> Watch {
            let mut watch = self.watch().await;
            until(&mut watch, |view| {
                matches!(status(view, BROKEN), Some(McpStatus::Failed { .. }))
            })
            .await;
            watch
        }

        async fn send(&self, watch: &Watch, command: Command) {
            let sent = self.host.send(&watch.id, CommandKey(mint()), command);
            sent.await.unwrap();
        }
    }

    async fn open(host: &LocalHost, cwd: &Path) -> SessionId {
        let request = OpenSession::New {
            id: None,
            cwd: cwd.to_path_buf(),
            policy: Policy {
                background: BackgroundMode::Blocking,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        host.open(request).await.unwrap().id
    }

    async fn until(watch: &mut Watch, holds: impl Fn(&SessionView) -> bool) {
        while !holds(&watch.view) {
            watch.find(|_| Some(())).await;
        }
    }

    fn status<'a>(view: &'a SessionView, name: &str) -> Option<&'a McpStatus> {
        let server = view.mcp.iter().find(|server| server.name == name)?;
        Some(&server.status)
    }

    fn toggle(server: &str, enabled: bool) -> Command {
        Command::McpToggle {
            server: server.into(),
            enabled,
        }
    }

    fn specs(view: &SessionView) -> Vec<&str> {
        view.models.iter().map(|model| &*model.spec).collect()
    }

    fn lists(events: &[Sequenced]) -> Vec<&SessionEvent> {
        events
            .iter()
            .map(|told| &told.event)
            .filter(|event| {
                matches!(
                    event,
                    SessionEvent::Models { .. } | SessionEvent::Mcp { .. }
                )
            })
            .collect()
    }

    /// One client was there as the lists grew, the other comes after.
    #[tokio::test]
    async fn a_late_client_has_both_lists() {
        let rig = Rig::new(SERVERS).await;
        let mut first = rig.settled().await;
        assert_eq!(specs(&first.view), [MODEL]);

        rig.models
            .send_modify(|catalog| assert!(catalog.merge(vec![LATER_MODEL.into()])));
        until(&mut first, |view| view.models.len() > 1).await;
        let late = rig.watch().await;

        assert_eq!(specs(&late.view), [MODEL, LATER_MODEL]);
        assert_eq!(late.view.models, first.view.models);
        assert_eq!(late.view.mcp, first.view.mcp);
        assert_eq!(status(&late.view, OFF), Some(&McpStatus::Disabled));
        assert!(
            late.view
                .mcp
                .iter()
                .all(|server| server.transport.as_deref() == Some(STDIO))
        );
        assert_eq!(late.view.mcp_error, None);
    }

    #[tokio::test]
    async fn a_toggle_shows_to_a_second_client() {
        let rig = Rig::new(SERVERS).await;
        let first = rig.settled().await;
        let mut second = rig.watch().await;

        rig.send(&first, toggle(BROKEN, false)).await;

        until(&mut second, |view| {
            status(view, BROKEN) == Some(&McpStatus::Disabled)
        })
        .await;
    }

    /// Both keepers say that something changed, and the lists are as they were.
    #[tokio::test]
    async fn an_unchanged_list_says_nothing() {
        let rig = Rig::new(SERVERS).await;
        let mut watch = rig.settled().await;
        let mut changes = rig.mcp.as_ref().unwrap().changes();
        changes.mark_unchanged();

        rig.models.send_modify(|_| {});
        rig.send(&watch, toggle(OFF, false)).await;
        changes.changed().await.unwrap();
        // The driver hears of a change ahead of any command sent after it.
        let title = Command::SetTitle {
            title: CLIENT.into(),
        };
        rig.send(&watch, title).await;

        let told = watch.ready();
        assert!(!told.is_empty());
        assert_eq!(lists(told), Vec::<&SessionEvent>::new());
    }

    #[tokio::test]
    async fn a_config_file_nobody_can_read_is_named() {
        let rig = Rig::new(NOT_TOML).await;
        let view = rig.watch().await.view;
        assert!(view.mcp.is_empty(), "{:?}", view.mcp);
        let error = view.mcp_error.unwrap();
        assert!(error.contains(CONFIG_FILE), "{error}");
    }

    /// It shuts its servers down, which would read as each of them failing.
    #[tokio::test]
    async fn a_session_that_ends_says_nothing_of_its_servers() {
        let rig = Rig::new(SERVERS).await;
        let mut watch = rig.settled().await;

        rig.host.close(rig.session.clone()).await.unwrap();

        let told = watch.ready();
        assert!(matches!(
            told.last().map(|told| &told.event),
            Some(SessionEvent::SessionEnded { .. })
        ));
        assert_eq!(lists(told), Vec::<&SessionEvent>::new());
    }

    #[tokio::test]
    async fn a_host_that_keeps_neither_list_is_never_woken() {
        let models = watch::channel(ModelCatalog::default()).1;
        let mut lists = Lists::new(models, None, None);
        assert_eq!(lists.changed().now_or_never(), None);
    }
}
