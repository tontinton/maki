use std::collections::{HashMap, HashSet};
use std::iter;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use futures::future::join_all;
use maki_agent::mcp::config::{McpConfig, RawHttpFields, RawStdioFields, RawTransport};
use maki_agent::mcp::oauth::{self, Interaction};
use maki_agent::mcp::{self, McpCommand, McpHandle, McpSnapshot, McpSnapshotReader};
use maki_agent::{McpServerInfo, McpServerStatus};
use maki_config::{MAX_SERVER_NAME_LEN, ProjectConfig};
use maki_protocol::{ApiError, McpServer, McpServerConfig, McpStatus, NameValue, RejectCode};
use maki_storage::{StateDir, eprintln};
use tokio::task::JoinHandle;
use tracing::{info, warn};

const MCP_CONFIG_ERROR: &str = "MCP config error";
const UNSPOKEN_TRANSPORT: &str = "maki speaks only stdio and http to MCP server";
/// A server can answer with a whole page, and its error is told to every client
/// again with each change.
const MAX_ERROR_BYTES: usize = 1024;
const NAME_TAKEN: &str = "another MCP server of the session is named";

/// When [`SharedMcp::join`] returns, and who hears of a broken config.
#[derive(Debug, Clone, Copy)]
pub enum McpStartup {
    /// As soon as the config is read: the first prompt waits for the tools.
    Background,
    /// Once every server is ready, so the tools a session advertises at open
    /// name theirs too (the SDK's `init` message lists them). Config errors
    /// go to stderr as well, the one place a headless run shows them.
    Ready,
}

/// The MCP servers of a host. Its sessions share them like the tabs of a TUI, so a toggle
/// counts for all of them. A session whose config says anything else gets a set of its own:
/// one of a project with its own file, one opened after an edit, or one whose client brings
/// other servers. The first session of a set starts it, and the last one to end stops it.
pub struct SharedMcp {
    startup: McpStartup,
    signs_in: bool,
    running: Mutex<Vec<Running>>,
}

struct Running {
    started_from: McpConfig,
    snapshot: McpSnapshotReader,
    /// The sessions hold it, see [`SessionSetup::mcp_handle`].
    ///
    /// [`SessionSetup::mcp_handle`]: maki_agent::headless::SessionSetup::mcp_handle
    handle: Weak<McpHandle>,
    _login: Option<Login>,
}

/// Signs in to the servers that ask for it, once they are up. Dropping it stops the wait.
pub(crate) struct Login(JoinHandle<()>);

impl Login {
    pub(crate) fn start(mcp: McpHandle) -> Self {
        Self(tokio::spawn(authenticate(mcp)))
    }
}

impl Drop for Login {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Running {
    /// Whether a start from `config` would give these servers as they are now. A toggle is
    /// written to the config file, so what counts is not what they started with. One that
    /// failed does not say whether it is on, so there the file is right.
    fn is_from(&self, config: &McpConfig) -> bool {
        let mut now = self.started_from.clone();
        for info in &self.snapshot.load().infos {
            let Some(server) = now.mcp.get_mut(&info.name) else {
                continue;
            };
            match info.status {
                McpServerStatus::Disabled => server.enabled = false,
                McpServerStatus::Connecting | McpServerStatus::Running => server.enabled = true,
                McpServerStatus::Failed(_) | McpServerStatus::NeedsAuth { .. } => {
                    let wanted = config.mcp.get(&info.name);
                    server.enabled |= wanted.is_some_and(|wanted| wanted.enabled);
                }
            }
        }
        now == *config
    }
}

impl SharedMcp {
    pub fn new(startup: McpStartup) -> Self {
        Self {
            startup,
            signs_in: false,
            running: Mutex::default(),
        }
    }

    /// Opens the browser for a server that asks for a login, as it starts. For a process
    /// whose user sits in front of it.
    pub fn signing_in(self) -> Self {
        Self {
            signs_in: true,
            ..self
        }
    }

    /// Kills the process groups of all servers at once, so a quit never waits on one that
    /// hangs. [`Self::shutdown`] then reaps them.
    pub fn kill(&self) {
        for running in self.lock().iter() {
            mcp::kill_process_groups(&running.snapshot.load().pids);
        }
    }

    /// The servers that sessions run on. The last session of a set waits for its servers to
    /// stop as it ends, but not while somebody keeps these. [`Self::shutdown`] then finds them.
    pub fn held(&self) -> Vec<Arc<McpHandle>> {
        let running = self.lock();
        let held = running.iter().filter_map(|it| it.handle.upgrade());
        held.collect()
    }

    /// Stops the servers that somebody still holds.
    pub async fn shutdown(&self) {
        let handles = self.held();
        join_all(handles.iter().map(|handle| handle.shutdown())).await;
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The servers for a session in `cwd`, whose client may bring some of its own, named as
    /// it likes. The error names the config files that could not be read.
    pub async fn join(
        &self,
        cwd: &Path,
        servers: &[McpServerConfig],
        project_config: ProjectConfig,
    ) -> (Option<Arc<McpHandle>>, Option<String>) {
        let (config, errors) = mcp::config_with_extra(cwd, project_config, injected(servers)).await;
        let error = (!errors.is_empty()).then(|| errors.to_string());
        if let Some(error) = &error {
            warn!(errors = %error, "MCP config errors");
            if matches!(self.startup, McpStartup::Ready) {
                eprintln!("{MCP_CONFIG_ERROR}: {error}");
            }
        }
        let handle = self.running_from(config);
        if let (McpStartup::Ready, Some(handle)) = (self.startup, &handle) {
            handle.ready().await;
        }
        (handle, error)
    }

    /// Starts them if no session runs on them. Two sessions that open at once find each
    /// other, since nothing here waits.
    fn running_from(&self, config: McpConfig) -> Option<Arc<McpHandle>> {
        let mut running = self.lock();
        running.retain(|it| it.handle.strong_count() > 0);
        let same = running.iter().find(|it| it.is_from(&config));
        if let Some(handle) = same.and_then(|same| same.handle.upgrade()) {
            handle.send(McpCommand::Revive);
            return Some(handle);
        }
        let handle = Arc::new(mcp::start_with_config(config.clone())?);
        running.push(Running {
            started_from: config,
            snapshot: handle.reader(),
            handle: Arc::downgrade(&handle),
            _login: self
                .signs_in
                .then(|| Login::start(McpHandle::clone(&handle))),
        });
        Some(handle)
    }
}

/// Logs in to the servers that need it once MCP is up, in the background.
async fn authenticate(mcp: McpHandle) {
    mcp.ready().await;
    let snapshot = mcp.reader().load().clone();
    for info in snapshot.infos.iter() {
        let McpServerStatus::NeedsAuth { ref url } = info.status else {
            continue;
        };
        let Some(ref server_url) = info.url else {
            continue;
        };
        let handle = mcp.clone();
        let server_name = info.name.clone();
        let server_url = server_url.clone();
        let www_auth = url.clone();
        let oauth_config = info.oauth.clone();
        let ca_file = info.ca_file.clone();
        tokio::spawn(async move {
            let storage = match StateDir::resolve() {
                Ok(s) => s,
                Err(e) => {
                    warn!(server = %server_name, error = %e, "cannot resolve storage for OAuth");
                    return;
                }
            };
            if let Err(e) = oauth::authenticate(
                &server_name,
                &server_url,
                www_auth.as_deref(),
                &storage,
                Interaction::Background,
                oauth_config,
                ca_file.as_deref(),
            )
            .await
            {
                warn!(server = %server_name, error = %e, "background OAuth failed");
                return;
            }
            handle.send(McpCommand::Reconnect {
                server: server_name.clone(),
            });
            info!(server = %server_name, "MCP server authenticated via OAuth");
        });
    }
}

/// The servers as clients are told of them.
pub(crate) fn listed(snapshot: &McpSnapshot) -> Vec<McpServer> {
    snapshot.infos.iter().map(server).collect()
}

fn server(info: &McpServerInfo) -> McpServer {
    let status = match &info.status {
        McpServerStatus::Connecting => McpStatus::Connecting,
        McpServerStatus::Running => McpStatus::Connected {
            tools: info.tool_count as u32,
            prompts: info.prompt_count as u32,
        },
        McpServerStatus::Disabled => McpStatus::Disabled,
        McpServerStatus::Failed(error) => McpStatus::Failed {
            error: error[..error.floor_char_boundary(MAX_ERROR_BYTES)].to_owned(),
        },
        McpServerStatus::NeedsAuth { .. } => McpStatus::NeedsAuth,
    };
    McpServer {
        name: info.name.clone(),
        status,
        transport: Some(info.transport_kind.to_owned()),
    }
}

/// Refuses the servers a client brings that maki would not run as asked:
/// one of a transport it cannot speak, or one whose `mcp.toml` name another
/// of them has. A client is told at open instead of finding a tool missing.
pub fn check(servers: &[McpServerConfig]) -> Result<(), ApiError> {
    let mut names = HashSet::new();
    for server in servers {
        let (name, _) = transport(server).map_err(invalid)?;
        if !names.insert(name) {
            return Err(invalid(format!("{NAME_TAKEN} {}", configured_name(server))));
        }
    }
    Ok(())
}

/// The servers a client brings, under the names it gave them, made valid
/// `mcp.toml` names. The host refused any other at open (see [`check`]),
/// so one that gets here anyway is dropped like a broken `mcp.toml` entry.
fn injected(servers: &[McpServerConfig]) -> Vec<(String, RawTransport)> {
    servers
        .iter()
        .filter_map(|server| {
            transport(server)
                .inspect_err(|refused| warn!(%refused, "ignoring injected MCP server"))
                .ok()
        })
        .collect()
}

/// The server's `mcp.toml` name and transport, or why maki cannot run it.
fn transport(server: &McpServerConfig) -> Result<(String, RawTransport), String> {
    match server {
        McpServerConfig::Http { name, url, headers } => Ok((
            server_name(name),
            RawTransport::Http(RawHttpFields {
                url: url.clone(),
                headers: pairs(headers),
                oauth: None,
                ca_file: None,
            }),
        )),
        McpServerConfig::Stdio {
            name,
            command,
            args,
            env,
        } => Ok((
            server_name(name),
            RawTransport::Stdio(RawStdioFields {
                command: iter::once(command.to_string_lossy().into_owned())
                    .chain(args.iter().cloned())
                    .collect(),
                environment: pairs(env),
            }),
        )),
        McpServerConfig::Unspoken { name, transport } => {
            Err(format!("{UNSPOKEN_TRANSPORT} {name} ({transport})"))
        }
    }
}

/// The name as the client gave it, so a refusal names the server it knows.
fn configured_name(server: &McpServerConfig) -> &str {
    match server {
        McpServerConfig::Http { name, .. }
        | McpServerConfig::Stdio { name, .. }
        | McpServerConfig::Unspoken { name, .. } => name,
    }
}

fn invalid(message: String) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::InvalidValue,
        message,
    }
}

fn pairs(values: &[NameValue]) -> HashMap<String, String> {
    values
        .iter()
        .map(|pair| (pair.name.clone(), pair.value.clone()))
        .collect()
}

/// Clients name their servers freely, maki names them like `mcp.toml` does.
fn server_name(name: &str) -> String {
    name.chars()
        .take(MAX_SERVER_NAME_LEN)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use maki_config::project::{TrustMode, resolve_noninteractive};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::timeout;

    use super::*;

    const CONFIG_DIR: &str = ".maki";
    const CONFIG_FILE: &str = "mcp.toml";
    const OFF: &str = "off";
    const SERVERS: &str = r#"
[mcp.off]
command = ["/nonexistent/mcp-server"]
enabled = false
"#;
    const EDITED: &str = r#"
[mcp.off]
command = ["/nonexistent/mcp-server", "--edited"]
enabled = false
"#;
    const TURNED_ON: &str = r#"
[mcp.off]
command = ["/nonexistent/mcp-server"]
"#;

    const HANG_GUARD: Duration = Duration::from_secs(30);
    const STILL_UP: &str = "a server outlived the quit";
    const NAME: &str = "local";
    const COMMAND: &str = "/usr/bin/server";
    const ARG: &str = "--stdio";
    const URL: &str = "https://mcp.example.com";
    const TRANSPORT: &str = "sse";
    const DOTTED: &str = "kan.dev";
    const DASHED: &str = "kan-dev";

    #[test_case(McpServerStatus::Connecting, McpStatus::Connecting ; "connecting")]
    #[test_case(McpServerStatus::Running, McpStatus::Connected { tools: 3, prompts: 2 } ; "running")]
    #[test_case(McpServerStatus::Disabled, McpStatus::Disabled ; "disabled")]
    #[test_case(McpServerStatus::NeedsAuth { url: Some(URL.into()) }, McpStatus::NeedsAuth ; "needs_auth")]
    #[test_case(McpServerStatus::Failed(NAME.into()), McpStatus::Failed { error: NAME.into() } ; "failed")]
    #[test_case(McpServerStatus::Failed("é".repeat(MAX_ERROR_BYTES)), McpStatus::Failed { error: "é".repeat(MAX_ERROR_BYTES / 2) } ; "a_long_error_is_cut")]
    fn a_server_is_told_as_it_is(kept: McpServerStatus, status: McpStatus) {
        let info = McpServerInfo {
            name: NAME.into(),
            transport_kind: COMMAND,
            tool_count: 3,
            prompt_count: 2,
            status: kept,
            config_path: COMMAND.into(),
            url: Some(URL.into()),
            oauth: None,
            ca_file: None,
        };
        let snapshot = McpSnapshot {
            infos: vec![info],
            ..McpSnapshot::default()
        };
        let expected = McpServer {
            name: NAME.into(),
            status,
            transport: Some(COMMAND.into()),
        };
        assert_eq!(listed(&snapshot), [expected]);
    }

    fn project(config: &str) -> TempDir {
        let cwd = TempDir::new().unwrap();
        fs::create_dir(cwd.path().join(CONFIG_DIR)).unwrap();
        edit(&cwd, config);
        cwd
    }

    fn edit(cwd: &TempDir, config: &str) {
        fs::write(cwd.path().join(CONFIG_DIR).join(CONFIG_FILE), config).unwrap();
    }

    async fn join(
        shared: &SharedMcp,
        cwd: &TempDir,
        servers: &[McpServerConfig],
    ) -> Arc<McpHandle> {
        let project = resolve_noninteractive(cwd.path(), TrustMode::Session).project_config;
        shared.join(cwd.path(), servers, project).await.0.unwrap()
    }

    /// An editor has no `/reload`, so a session it opens gets what the files say by then.
    #[test_case(SERVERS, &[], true ; "as_it_was")]
    #[test_case(EDITED, &[], false ; "edited")]
    #[test_case(TURNED_ON, &[], false ; "turned_on_by_hand")]
    #[test_case(SERVERS, &[stdio(NAME)], false ; "with_servers_of_the_client")]
    #[tokio::test]
    async fn sessions_share_the_servers_their_configs_agree_on(
        config: &str,
        brought: &[McpServerConfig],
        shares: bool,
    ) {
        let shared = SharedMcp::new(McpStartup::Background);
        let cwd = project(SERVERS);
        let first = join(&shared, &cwd, &[]).await;

        edit(&cwd, config);
        let next = join(&shared, &cwd, brought).await;

        assert_eq!(Arc::ptr_eq(&first, &next), shares);
        let last = join(&shared, &cwd, brought).await;
        assert!(Arc::ptr_eq(&next, &last));
    }

    #[tokio::test]
    async fn another_project_has_servers_of_its_own() {
        let shared = SharedMcp::new(McpStartup::Background);
        let (here, there) = (project(SERVERS), project(SERVERS));
        let first = join(&shared, &here, &[]).await;
        let other = join(&shared, &there, &[]).await;
        assert!(!Arc::ptr_eq(&first, &other));
    }

    /// The toggle is in the file too, and must not pass for an edit.
    #[tokio::test]
    async fn a_session_joins_the_servers_as_they_were_toggled() {
        let shared = SharedMcp::new(McpStartup::Background);
        let cwd = project(SERVERS);
        let first = join(&shared, &cwd, &[]).await;
        let is_off = || first.reader().load().infos[0].status == McpServerStatus::Disabled;
        for enabled in [true, false] {
            first.send(McpCommand::Toggle {
                server: OFF.into(),
                enabled,
            });
            let mut changes = first.changes();
            while is_off() == enabled {
                changes.changed().await.unwrap();
            }
            let next = join(&shared, &cwd, &[]).await;
            assert!(Arc::ptr_eq(&first, &next));
        }
    }

    #[tokio::test]
    async fn the_servers_start_anew_once_no_session_is_left() {
        let shared = SharedMcp::new(McpStartup::Background);
        let cwd = project(SERVERS);
        let left = Arc::downgrade(&join(&shared, &cwd, &[]).await);
        assert!(left.upgrade().is_none());
        let next = join(&shared, &cwd, &[]).await;
        assert!(!left.ptr_eq(&Arc::downgrade(&next)));
    }

    /// At the quit one session may hang, and nobody waits for it.
    #[tokio::test]
    async fn a_shutdown_stops_the_servers_of_every_project() {
        let shared = SharedMcp::new(McpStartup::Background);
        let (here, there) = (project(SERVERS), project(SERVERS));
        let held = [
            join(&shared, &here, &[]).await,
            join(&shared, &there, &[]).await,
        ];

        shared.kill();
        shared.shutdown().await;

        for handle in held {
            let mut changes = handle.changes();
            let stopped = async { while changes.changed().await.is_ok() {} };
            timeout(HANG_GUARD, stopped).await.expect(STILL_UP);
        }
    }

    #[test_case("kan.dev/mcp", "kan-dev-mcp" ; "punctuation_becomes_dashes")]
    #[test_case("local", "local" ; "valid_name_kept")]
    fn injected_names_follow_mcp_toml(name: &str, expected: &str) {
        assert_eq!(server_name(name), expected);
    }

    fn stdio(name: &str) -> McpServerConfig {
        McpServerConfig::Stdio {
            name: name.into(),
            command: COMMAND.into(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    fn http(name: &str) -> McpServerConfig {
        McpServerConfig::Http {
            name: name.into(),
            url: URL.into(),
            headers: Vec::new(),
        }
    }

    fn unspoken() -> McpServerConfig {
        McpServerConfig::Unspoken {
            name: NAME.into(),
            transport: TRANSPORT.into(),
        }
    }

    #[test_case(vec![unspoken()], UNSPOKEN_TRANSPORT, NAME ; "unspoken_transport")]
    #[test_case(vec![unspoken()], UNSPOKEN_TRANSPORT, TRANSPORT ; "unspoken_transport_by_its_name")]
    #[test_case(vec![stdio(NAME), http(NAME)], NAME_TAKEN, NAME ; "same_name")]
    #[test_case(vec![stdio(DOTTED), http(DASHED)], NAME_TAKEN, DASHED ; "same_mcp_toml_name")]
    fn check_refuses_what_maki_would_not_run(
        servers: Vec<McpServerConfig>,
        reason: &str,
        named: &str,
    ) {
        let Err(ApiError::Rejected { code, message }) = check(&servers) else {
            panic!("{reason}");
        };
        assert_eq!(code, RejectCode::InvalidValue);
        assert!(message.starts_with(reason), "{message}");
        assert!(message.contains(named), "{message}");
    }

    #[test]
    fn check_takes_what_maki_runs() {
        assert_eq!(check(&[stdio(NAME), http(DASHED)]), Ok(()));
    }

    #[test]
    fn injected_keeps_what_maki_speaks() {
        let servers = [
            McpServerConfig::Stdio {
                name: NAME.into(),
                command: COMMAND.into(),
                args: vec![ARG.into()],
                env: Vec::new(),
            },
            unspoken(),
        ];
        let kept = injected(&servers);
        let [(name, RawTransport::Stdio(stdio))] = kept.as_slice() else {
            panic!("only the stdio server is kept: {}", kept.len());
        };
        assert_eq!(name, NAME);
        assert_eq!(stdio.command, [COMMAND, ARG]);
    }
}
