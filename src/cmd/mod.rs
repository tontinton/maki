mod acp;
#[cfg(unix)]
mod attach;
mod migrate;
#[cfg(unix)]
mod serve;
mod session;
mod subcmd;
mod tui;
mod usage;

#[cfg(unix)]
pub use attach::stop_login;

use std::env;
use std::path::PathBuf;

use color_eyre::Result;
use color_eyre::eyre::Context;
#[cfg(not(unix))]
use color_eyre::eyre::bail;

use maki_storage::StateDir;

use self::session::LiveSessions;
use crate::bootstrap::{self, report_warnings, subcommand_stack};
use crate::cli::{
    AuthAction, Cli, Command, McpAction, MigrateAction, ServeAction, SessionAction, TrustAction,
};
use crate::project_trust;
use crate::remote::Target;
use crate::update;

const CWD_GONE_MSG: &str =
    "the current directory no longer exists. cd somewhere else and try again";
#[cfg(not(unix))]
const SERVE_UNIX_ONLY: &str = "maki serve runs on unix only";
#[cfg(not(unix))]
const REMOTE_UNIX_ONLY: &str = "maki serve and its clients run on unix only";
#[cfg(unix)]
const DAEMON_UNREACHABLE: &str = "warning: cannot ask maki serve which sessions it runs";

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
                    let live = live_sessions(&cli, global).await;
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
            worker,
            attach,
        }) => {
            // ACP reads its own `--model` and `--yolo`, never the top-level ones.
            cli.model = model;
            cli.yolo = yolo;
            acp::run(cli, worker, attach).await?;
        }
        Some(Command::Attach {
            target,
            stdio,
            folder,
            ask,
            json,
        }) => match stdio {
            true => bridge(folder.filter(|_| ask), &cli).await?,
            false => attach(target, json, &cli).await?,
        },
        Some(Command::Serve {
            action,
            foreground,
            socket,
        }) => {
            serve(action, foreground, socket, &cli).await?;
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
                    project_trust::add(&storage, path.as_deref(), yes)?
                }
                #[cfg(unix)]
                TrustAction::Ask { path } => project_trust::ask(&storage, &path)?,
                TrustAction::Remove { path } => project_trust::remove(&storage, path.as_deref())?,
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
    foreground: bool,
    socket: Option<PathBuf>,
    cli: &Cli,
) -> Result<()> {
    serve::run(action, foreground, socket, cli.no_jit).await
}

#[cfg(not(unix))]
async fn serve(
    _action: Option<ServeAction>,
    _foreground: bool,
    _socket: Option<PathBuf>,
    _cli: &Cli,
) -> Result<()> {
    bail!(SERVE_UNIX_ONLY)
}

#[cfg(unix)]
async fn attach(target: Option<Target>, json: bool, cli: &Cli) -> Result<()> {
    attach::list(target, json, cli.no_jit).await
}

#[cfg(not(unix))]
async fn attach(_target: Option<Target>, _json: bool, _cli: &Cli) -> Result<()> {
    bail!(REMOTE_UNIX_ONLY)
}

#[cfg(unix)]
async fn bridge(asked_about: Option<PathBuf>, cli: &Cli) -> Result<()> {
    attach::bridge(asked_about, cli.no_jit).await
}

#[cfg(not(unix))]
async fn bridge(_asked_about: Option<PathBuf>, _cli: &Cli) -> Result<()> {
    bail!(REMOTE_UNIX_ONLY)
}

/// What `maki serve` says of the sessions it runs, for `maki session list`.
/// Empty when no daemon runs. One that cannot be reached safely is reported
/// and left out, so the list still shows what is stored.
#[cfg(unix)]
async fn live_sessions(cli: &Cli, global: bool) -> LiveSessions {
    match serve::live_sessions(cli.no_jit, global).await {
        Ok(live) => live,
        Err(e) => {
            eprintln!("{DAEMON_UNREACHABLE}: {e:#}");
            LiveSessions::default()
        }
    }
}

#[cfg(not(unix))]
async fn live_sessions(_cli: &Cli, _global: bool) -> LiveSessions {
    LiveSessions::default()
}
