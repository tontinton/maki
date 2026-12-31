mod acp;
#[cfg(unix)]
mod attach;
#[cfg(unix)]
mod host;
#[cfg(unix)]
mod knock;
#[cfg(unix)]
mod listen;
mod migrate;
#[cfg(unix)]
mod port;
#[cfg(unix)]
mod serve;
mod session;
mod subcmd;
mod tui;
mod usage;

#[cfg(unix)]
pub use attach::stop_login;

use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};

#[cfg(unix)]
use maki_storage::eprintln;
use maki_storage::{StateDir, println};

use self::session::LiveSessions;
use crate::bootstrap::{self, report_warnings, subcommand_stack};
use crate::cli::{
    AuthAction, Cli, Command, McpAction, MigrateAction, ServeAction, SessionAction, TrustAction,
};
use crate::project_trust;
use crate::update;

const CWD_GONE_MSG: &str =
    "the current directory no longer exists. cd somewhere else and try again";
#[cfg(not(unix))]
const HOSTS_UNIX_ONLY: &str = "sessions run in the background on unix only";
#[cfg(unix)]
const HOSTS_UNREACHABLE: &str = "warning: cannot tell which sessions run in the background";

pub async fn dispatch(mut cli: Cli) -> Result<()> {
    env::current_dir().context(CWD_GONE_MSG)?;
    cli.check_remote_flags()?;
    cli.check_run_path_flags()?;
    // First, so anything moved out of `~/.maki` lands before this start writes
    // a file of its own. `migrate xdg` is the same move asked for by hand.
    let legacy_notice = match cli.command {
        Some(Command::Migrate { .. }) => None,
        _ => migrate::startup_notice(),
    };
    // The TUI shows it on its own channel, which stderr from here would sit
    // under. Everything else, `-p`, the SDK and ACP included, prints it.
    let owns_channel = cli.command.is_none() && !cli.print;
    let legacy_notice = if owns_channel {
        legacy_notice
    } else {
        report_warnings(legacy_notice);
        None
    };
    let trust_mode = bootstrap::trust_mode(&cli);
    match cli.command.take() {
        Some(Command::Auth { action }) => {
            let storage = StateDir::resolve().context("resolve data directory")?;
            // Providers registered by a Lua plugin only reach the registry once
            // plugin load has published them, and `login`/`logout` drive a hook
            // that runs on the host's Lua thread, so `_host` stays bound for the
            // whole arm.
            let _host = subcommand_stack(cli.no_plugins, cli.no_jit, trust_mode).await?;
            match action {
                AuthAction::Login { provider } => {
                    subcmd::auth_login(provider.as_deref(), &storage).await?
                }
                AuthAction::Logout { provider } => subcmd::auth_logout(&provider, &storage).await?,
                AuthAction::Status => subcmd::auth_status(&storage).await?,
            }
        }
        Some(Command::Index { path }) => {
            subcmd::index(&path, cli.no_plugins, cli.no_jit, trust_mode).await?;
        }
        Some(Command::Models { refresh }) => {
            subcmd::models(cli.no_plugins, cli.no_jit, refresh, trust_mode).await?
        }
        Some(Command::Session { action }) => {
            let storage = StateDir::resolve().context("resolve data directory")?;
            match action {
                SessionAction::List { global, json } => {
                    let live = live_sessions(global).await;
                    session::list(global, json, &storage, &live)?
                }
                SessionAction::Delete { session_id, force } => {
                    session::delete(&session_id, force, &storage)?
                }
                SessionAction::Export { session_id } => session::export(&session_id, &storage)?,
                SessionAction::Import { file } => session::import(file.as_deref(), &storage)?,
            }
        }
        Some(Command::Usage {
            by,
            global,
            project,
            model,
            provider,
            since,
            before,
            json,
        }) => {
            let storage = StateDir::resolve().context("resolve data directory")?;
            // Pricing resolves each session's model against the registry, so
            // plugin providers and the catalog must load first, as in `maki
            // models`.
            let _host = subcommand_stack(cli.no_plugins, cli.no_jit, trust_mode).await?;
            usage::run(
                usage::Options {
                    period: by,
                    global,
                    project,
                    model,
                    provider,
                    since,
                    before,
                    json,
                },
                &storage,
            )?;
        }
        Some(Command::Mcp { action }) => {
            let storage = StateDir::resolve().context("resolve data directory")?;
            match action {
                McpAction::Auth { server } => {
                    subcmd::mcp_auth(&server, &storage, trust_mode).await?
                }
                McpAction::Logout { server } => subcmd::mcp_logout(&server, &storage)?,
            }
        }
        Some(Command::Update { yes, no_color }) => {
            update::update(yes, no_color)
                .await
                .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        }
        Some(Command::Rollback) => {
            update::rollback().map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        }
        Some(Command::Acp {
            model,
            yolo,
            attach,
        }) => {
            // ACP reads its own `--model` and `--yolo`, never the top-level ones.
            cli.model = model;
            cli.yolo = yolo;
            acp::run(cli, attach).await?;
        }
        #[cfg(unix)]
        Some(Command::Attach {
            ask,
            redial,
            folder,
            ..
        }) => {
            attach::bridge(&folder, ask, redial, cli.no_jit).await?;
        }
        #[cfg(unix)]
        Some(Command::Host { socket, folder }) => host::run(cli, socket, folder).await?,
        Some(Command::Serve { listen, action }) => {
            serve(action, listen.flatten(), cli.no_jit).await?
        }
        Some(Command::Migrate { action }) => match action {
            MigrateAction::Xdg => migrate::xdg()?,
            MigrateAction::Providers => {
                // A script counts as ported once a plugin registers its slug.
                let _host = subcommand_stack(cli.no_plugins, cli.no_jit, trust_mode).await?;
                migrate::providers()?
            }
        },
        Some(Command::Trust { action }) => {
            let storage = StateDir::resolve().context("resolve state directory")?;
            match action {
                TrustAction::Add { path, yes } => {
                    if let Some(root) = project_trust::add(&storage, path.as_deref(), yes)? {
                        trust_given(&storage, &root).await;
                    }
                }
                #[cfg(unix)]
                TrustAction::Ask { path } => {
                    if let Some(root) = project_trust::ask(&storage, &path)? {
                        trust_given(&storage, &root).await;
                    }
                }
                TrustAction::Remove { path } => {
                    let root = project_trust::remove(&storage, path.as_deref())?;
                    trust_taken(&storage, &root).await?;
                }
                TrustAction::List => {
                    for decision in project_trust::list(&storage)? {
                        println!("{decision}");
                    }
                }
            }
        }
        Some(Command::Prompt(args)) => {
            subcmd::prompt(
                args,
                cli.host_prompt(),
                cli.no_plugins,
                cli.no_jit,
                trust_mode,
            )
            .await?;
        }
        None => {
            tui::run(cli, legacy_notice).await?;
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn serve(
    action: Option<ServeAction>,
    listen: Option<SocketAddr>,
    no_jit: bool,
) -> Result<()> {
    match (action, listen) {
        (Some(action), _) => serve::run(action).await,
        (None, Some(address)) => listen::run(address, no_jit).await,
        (None, None) => bail!(listen::NO_ADDRESS),
    }
}

#[cfg(not(unix))]
async fn serve(
    _action: Option<ServeAction>,
    _listen: Option<SocketAddr>,
    _no_jit: bool,
) -> Result<()> {
    bail!(HOSTS_UNIX_ONLY)
}

/// A run is never cut off for a trust that only adds.
#[cfg(unix)]
async fn trust_given(storage: &StateDir, root: &Path) {
    serve::renew_under(storage, root).await;
}

#[cfg(not(unix))]
async fn trust_given(_storage: &StateDir, _root: &Path) {}

/// Nothing runs on under a trust that was taken back once this returns.
#[cfg(unix)]
async fn trust_taken(storage: &StateDir, root: &Path) -> Result<()> {
    serve::stop_under(storage, root).await
}

#[cfg(not(unix))]
async fn trust_taken(_storage: &StateDir, _root: &Path) -> Result<()> {
    Ok(())
}

/// The folder of the background host that runs as `pid`.
#[cfg(unix)]
pub async fn folder_of_host(pid: u32, storage: &StateDir) -> Option<PathBuf> {
    serve::folder_of(pid, storage).await
}

#[cfg(not(unix))]
pub async fn folder_of_host(_pid: u32, _storage: &StateDir) -> Option<PathBuf> {
    None
}

/// What runs in the hosts of this machine, for `maki session list`. What they say is left
/// out when they cannot be reached, so the list still shows what is stored.
#[cfg(unix)]
async fn live_sessions(global: bool) -> LiveSessions {
    serve::live_sessions(global).await.unwrap_or_else(|e| {
        eprintln!("{HOSTS_UNREACHABLE}: {e:#}");
        LiveSessions::default()
    })
}

#[cfg(not(unix))]
async fn live_sessions(_global: bool) -> LiveSessions {
    LiveSessions::default()
}
