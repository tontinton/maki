use std::env;
use std::sync::Arc;

use color_eyre::Result;
#[cfg(not(unix))]
use color_eyre::eyre::bail;

use maki_acp::{AcpParams, RELAYED_ENV};
use maki_agent::CancelToken;
use maki_protocol::LoginSite;
use maki_server::services::mcp::McpStartup;
use maki_server::services::trust::AskTrust;
use maki_server::{ENDED_LOG_BYTES, HostParams, HostSettings, LuaHost, StackFactory};

use crate::bootstrap::{Bootstrap, Mode};
use crate::cli::Cli;

/// `login_site` is where the clients sit, as the process that spawned this
/// one says: over stdio the user sits at this machine or reached it over
/// ssh, which the provider's login tells by itself, and a daemon's worker
/// serves remote clients. `ask_trust` is set by the daemon, which restarts
/// the worker once an answer changed the folder's trust, and reads the
/// trust it started with from its `HostInfo`. `attach` serves the client
/// from this machine's `maki serve` instead, with no stack of its own.
pub async fn run(cli: Cli, login_site: LoginSite, ask_trust: bool, attach: bool) -> Result<()> {
    if attach {
        return attached(cli).await;
    }
    // Taken before any `.env` loads, so a child for another folder never sees this one's.
    let child_env = env::vars_os().collect();
    let relay = env::var_os(RELAYED_ENV).is_none();
    let Bootstrap {
        launch,
        trust,
        stack,
        teardown,
        interrupt,
        ..
    } = Bootstrap::start(cli, Mode::Acp).await?;
    let interrupt = interrupt.expect("ACP catches signals at startup");
    maki_ui::highlight_for_clients();
    let trusted = trust.project_config.is_trusted();
    // The session's own close stops it.
    let factory = StackFactory {
        ask_trust: ask_trust.then(|| AskTrust::new(trusted)),
        ..stack.session_factory(&launch, McpStartup::Background, CancelToken::none())
    };
    let host = HostParams {
        lua: Some(LuaHost::shared(stack.plugin_host.event_handle())),
        settings: HostSettings {
            unattended_asks: stack.config.unattended_asks,
            custom_commands: !launch.cli.no_commands,
            // The daemon's clients dial again after a lost link. An editor on
            // this process's stdio cannot.
            ended_log_bytes: if ask_trust { ENDED_LOG_BYTES } else { 0 },
            ..HostSettings::default()
        },
        trusted: ask_trust.then_some(trusted),
        ..HostParams::new(Arc::new(factory), launch.storage.clone())
    };
    maki_acp::run(AcpParams {
        host,
        launch_dir: launch.cwd.canonicalize().unwrap_or(launch.cwd),
        child_env,
        relay,
        background: launch.cli.background_wait().is_some(),
        login_site,
        stop: interrupt.stop(),
    })
    .await?;
    teardown.finish(stack.plugin_host);
    interrupt.exit_if_caught();
    Ok(())
}

#[cfg(unix)]
async fn attached(cli: Cli) -> Result<()> {
    super::attach::acp(cli).await
}

#[cfg(not(unix))]
async fn attached(_cli: Cli) -> Result<()> {
    bail!(super::REMOTE_UNIX_ONLY)
}
