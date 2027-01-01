//! `maki host DIR`, which clients start: the sessions of one folder, until nobody needs
//! them.

use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::Context;
use maki_acp::daemon::{IDLE_LIMIT, Listening, Place, say_started, use_lent_agent};
use maki_server::services::models::Models;
use maki_server::{LocalHost, PluginUi, TerminalPrograms};

use super::acp::host_params;
use crate::bootstrap::{Bootstrap, Mode};
use crate::cli::Cli;

/// The folder is taken before any plugin or `.env` of it loads, so two hosts of one folder
/// never run together, and its clients wait on the socket meanwhile. Whoever loses the race
/// for it goes without a word.
pub async fn run(cli: Cli, socket: PathBuf, folder: PathBuf) -> Result<()> {
    say_started().context("leave the output to the starter")?;
    env::set_current_dir(&folder).with_context(|| format!("enter {}", folder.display()))?;
    let place = Place::at(socket)?;
    use_lent_agent(&place);
    let Some(listening) = Listening::at(&place, &folder).await? else {
        return Ok(());
    };
    let Bootstrap {
        launch,
        mut stack,
        teardown,
        interrupt,
        ..
    } = Bootstrap::start(cli, Mode::Host).await?;
    let interrupt = interrupt.expect("a host catches signals at startup");
    let mut params = host_params(&stack, &launch);
    params.models = Models::discover(params.factory.model_policy());
    params.settings.folder = Some(folder);
    params.ui = PluginUi::of(&mut stack.plugin_host, None);
    params.terminals = TerminalPrograms::of_this_process();
    let host = Arc::new(LocalHost::new(params));
    listening.serve(host, IDLE_LIMIT, interrupt.stop()).await;
    teardown.finish(stack.plugin_host);
    interrupt.exit_if_caught().await;
    Ok(())
}
