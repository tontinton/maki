use std::env;
use std::sync::Arc;

use color_eyre::Result;

use maki_acp::{AcpParams, RELAYED_ENV};
use maki_agent::CancelToken;
use maki_protocol::LoginSite;
use maki_server::services::mcp::McpStartup;
use maki_server::{HostParams, HostSettings, LuaHost};

use crate::bootstrap::{Bootstrap, Mode};
use crate::cli::Cli;

pub async fn run(cli: Cli) -> Result<()> {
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
    // The session's own close stops it.
    let factory = stack.session_factory(&launch, McpStartup::Background, CancelToken::none());
    let host = HostParams {
        lua: Some(LuaHost::shared(stack.plugin_host.event_handle())),
        settings: HostSettings {
            unattended_asks: stack.config.unattended_asks,
            custom_commands: !launch.cli.no_commands,
            ..HostSettings::default()
        },
        ..HostParams::new(Arc::new(factory), launch.storage.clone())
    };
    maki_acp::run(AcpParams {
        host,
        launch_dir: launch.cwd.canonicalize().unwrap_or(launch.cwd),
        child_env,
        relay,
        background: launch.cli.background_wait().is_some(),
        // Over stdio the user sits at this machine, or reached it over ssh,
        // which the provider's login tells by itself.
        login_site: LoginSite::Local,
        stop: interrupt.stop(),
    })
    .await?;
    teardown.finish(stack.plugin_host);
    interrupt.exit_if_caught();
    Ok(())
}
