use std::env;
use std::sync::Arc;

use color_eyre::Result;
#[cfg(not(unix))]
use color_eyre::eyre::bail;

use maki_acp::{AcpParams, RELAYED_ENV};
use maki_agent::CancelToken;
use maki_server::services::mcp::McpStartup;
use maki_server::{ENDED_LOG_BYTES, HostParams, HostSettings, LuaHost};

use crate::bootstrap::{Bootstrap, Mode};
use crate::cli::Cli;

/// `worker` is set by the daemon, which reads the trust the process started with from
/// its `HostInfo` and restarts it once the store says otherwise. `attach` serves the
/// client from this machine's `maki serve` instead, with no stack of its own.
pub async fn run(cli: Cli, worker: bool, attach: bool) -> Result<()> {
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
    let factory = stack.session_factory(&launch, McpStartup::Background, CancelToken::none());
    let host = HostParams {
        lua: Some(LuaHost::shared(stack.plugin_host.event_handle())),
        settings: HostSettings {
            unattended_asks: stack.config.unattended_asks,
            custom_commands: !launch.cli.no_commands,
            tells_open_trust: true,
            // The daemon's clients dial again after a lost link. An editor on
            // this process's stdio cannot.
            ended_log_bytes: if worker { ENDED_LOG_BYTES } else { 0 },
            ..HostSettings::default()
        },
        trusted: worker.then_some(trusted),
        ..HostParams::new(Arc::new(factory), launch.storage.clone())
    };
    maki_acp::run(AcpParams {
        host,
        launch_dir: launch.cwd.canonicalize().unwrap_or(launch.cwd),
        child_env,
        relay,
        background: launch.cli.background_wait().is_some(),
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
