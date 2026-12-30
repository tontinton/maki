use std::env;
use std::sync::Arc;

use color_eyre::Result;
#[cfg(not(unix))]
use color_eyre::eyre::bail;

use maki_acp::{AcpParams, RELAYED_ENV};
use maki_agent::CancelToken;
use maki_server::services::mcp::McpStartup;
use maki_server::{HostParams, HostSettings, LuaHost};

use crate::bootstrap::{Bootstrap, Launch, Mode, Stack};
use crate::cli::Cli;

/// `attach` serves the client from the host of the folder instead, with no stack of its own.
pub async fn run(cli: Cli, attach: bool) -> Result<()> {
    if attach {
        return attached(cli).await;
    }
    // Taken before any `.env` loads, so a child for another folder never sees this one's.
    let child_env = env::vars_os().collect();
    let relay = env::var_os(RELAYED_ENV).is_none();
    let Bootstrap {
        launch,
        stack,
        teardown,
        interrupt,
        ..
    } = Bootstrap::start(cli, Mode::Acp).await?;
    let interrupt = interrupt.expect("ACP catches signals at startup");
    maki_acp::run(AcpParams {
        host: host_params(&stack, &launch),
        launch_dir: launch.cwd.canonicalize().unwrap_or(launch.cwd),
        child_env,
        relay,
        background: launch.cli.background_wait().is_some(),
        stop: interrupt.stop(),
    })
    .await?;
    teardown.finish(stack.plugin_host);
    interrupt.exit_if_caught().await;
    Ok(())
}

/// For a process that serves clients over a wire.
pub(super) fn host_params(stack: &Stack, launch: &Launch) -> HostParams {
    maki_ui::highlight_for_clients();
    // The session's own close stops it.
    let factory = stack.session_factory(launch, McpStartup::Background, CancelToken::none());
    HostParams {
        lua: Some(LuaHost::shared(stack.plugin_host.event_handle())),
        settings: HostSettings {
            unattended_asks: stack.config.unattended_asks,
            custom_commands: !launch.cli.no_commands,
            tells_open_trust: true,
            ..HostSettings::default()
        },
        ..HostParams::new(Arc::new(factory), launch.storage.clone())
    }
}

#[cfg(unix)]
async fn attached(cli: Cli) -> Result<()> {
    super::attach::acp(cli).await
}

#[cfg(not(unix))]
async fn attached(_cli: Cli) -> Result<()> {
    bail!(super::HOSTS_UNIX_ONLY)
}
