use std::env;
use std::sync::Arc;

use color_eyre::Result;

use maki_acp::{AcpParams, ProjectStack, RELAYED_ENV};

use crate::bootstrap::{Bootstrap, Mode};
use crate::cli::Cli;

pub async fn run(cli: Cli, yolo: bool) -> Result<()> {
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
    let launch_dir = launch.cwd.canonicalize().unwrap_or(launch.cwd);
    let lua_handle = stack.plugin_host.event_handle();
    let prompt_slots = lua_handle.collect_prompt_slots(None).await;
    maki_acp::run(AcpParams {
        stack: ProjectStack {
            timeouts: stack.timeouts(),
            model: stack.model,
            config: stack.config.agent,
            prompt_slots: Arc::new(prompt_slots),
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy),
            plugin_rules: stack.plugin_host.plugin_rules(),
            trust_policy: Arc::new(stack.config.trust),
            yolo: yolo || stack.config.always_yolo,
            on_session_end: Some(Arc::new(move |id, reason| {
                let handle = lua_handle.clone();
                Box::pin(async move { handle.end_sessions([id], reason).await })
            })),
        },
        launch_dir,
        child_env,
        relay,
        trust_mode: launch.trust_mode,
        background: launch.cli.background_wait().is_some(),
        host_prompt: launch.cli.host_prompt(),
        commands: !launch.cli.no_commands,
        storage: launch.storage,
        stop: interrupt.stop(),
    })
    .await?;
    teardown.finish(stack.plugin_host);
    interrupt.exit_if_caught();
    Ok(())
}
