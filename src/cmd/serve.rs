//! `maki serve`: what the background hosts of this machine do, one per folder, and how to
//! stop them.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::Context;
use futures::future::join_all;
use maki_acp::daemon::{self, Holder, Place, Status, canonical};
use maki_acp::router::quoted;
use maki_agent::tools::ToolRegistry;
use maki_config::{StorageConfig, TelemetryConfig, TrustConfig, UiConfig};
use maki_lua::{InitFiles, Interaction, PluginHost};
use maki_protocol::{Ending, plain_line};
use maki_storage::id::MakiId;
use maki_storage::{StateDir, eprintln, paths, println};

use super::listen;
use super::session::{Live, LiveSessions};
use crate::bootstrap::report_warnings;
use crate::cli::ServeAction;
use crate::setup;

const NONE_RUNS: &str = "no host runs";
const NONE_THERE: &str = "no host runs for";
const STOPPED: &str = "stopped the host of";
const WORKING: &str = "working";
const IDLE: &str = "idle";
const CANNOT_SAVE: &str = "cannot save";
/// The host tried once more as it ended, and only its log says whether that worked.
const MAYBE_LOST: &str = "its disk refused these sessions until the end, so they may be lost:";
const NO_ANSWER: &str = "no answer";
const UI_IGNORED: &str = "the global init.lua's ui settings are ignored";
const TRUST_IGNORED: &str = "the global init.lua's trust settings are ignored";

/// What a client of a host reads of the config: the global init.lua alone. A project's
/// files, its `.env` and every plugin stay out, since the host reads those.
pub(super) struct ClientSettings {
    pub(super) storage: StorageConfig,
    pub(super) telemetry: TelemetryConfig,
    /// How a TUI on a remote host draws (decision 8).
    pub(super) ui: UiConfig,
    /// Which folders need no question.
    pub(super) trust: TrustConfig,
}

/// Runs the global init.lua in a Lua VM of its own that loads no plugin, opens no provider
/// registration and is gone before this returns.
pub(super) async fn client_settings(no_jit: bool) -> Result<ClientSettings> {
    let host = PluginHost::start(Arc::new(ToolRegistry::new()), Interaction::None, !no_jit)
        .context("initialize lua")?;
    let mut warnings = Vec::new();
    let raw = host
        .load_init_files(InitFiles::Global, &mut warnings)
        .context("load the global init.lua")?
        .unwrap_or_default();
    drop(host);
    let mut ui = UiConfig::from_file(raw.ui);
    if let Err(error) = ui.validate() {
        warnings.push(format!("{UI_IGNORED}: {error}"));
        ui = UiConfig::default();
    }
    let trust = TrustConfig::from_file(raw.trust).unwrap_or_else(|error| {
        warnings.push(format!("{TRUST_IGNORED}: {error}"));
        TrustConfig::default()
    });
    report_warnings(warnings);
    Ok(ClientSettings {
        storage: StorageConfig::from_file(raw.storage),
        telemetry: raw.telemetry,
        ui,
        trust,
    })
}

pub async fn run(action: ServeAction) -> Result<()> {
    let state = setup::state_dir()?;
    match action {
        ServeAction::Status => status(&state).await,
        ServeAction::Stop { folder } => stop(&state, folder.as_deref()).await,
        ServeAction::Secret { new } => listen::secret(&state, new),
    }
}

async fn status(state: &StateDir) -> Result<()> {
    let hosts = Place::held(state).await;
    if hosts.is_empty() {
        println!("{NONE_RUNS}");
    }
    let asked = hosts.iter().map(|(place, _)| daemon::status(place));
    let said = join_all(asked).await;
    for ((_, holder), status) in hosts.iter().zip(said) {
        println!("{}", describe(holder, status.ok().as_ref()));
    }
    Ok(())
}

fn describe(Holder { pid, folder, .. }: &Holder, status: Option<&Status>) -> String {
    let folder = paths::tilde(folder);
    let Some(status) = status else {
        return format!("{folder}  pid {pid}, {NO_ANSWER}");
    };
    let work = match (&status.unsaved[..], status.is_busy) {
        ([], true) => WORKING.to_owned(),
        ([], false) => IDLE.to_owned(),
        (titles, _) => format!("{CANNOT_SAVE} {}", listed(titles)),
    };
    let (version, sessions) = (&status.version, status.sessions);
    format!("{folder}  pid {pid}, maki {version}, {sessions} session(s), {work}")
}

fn listed(titles: &[String]) -> String {
    plain_line(&titles.join(", "))
}

/// All of them, or the one of `folder`.
async fn stop(state: &StateDir, folder: Option<&Path>) -> Result<()> {
    let mut hosts = Place::held(state).await;
    if let Some(folder) = folder {
        // One whose folder is gone still runs under the name it had.
        let folder = canonical(folder).unwrap_or_else(|_| folder.to_path_buf());
        hosts.retain(|(_, holder)| holder.folder == folder);
        if hosts.is_empty() {
            println!("{NONE_THERE} {}", folder.display());
        }
    } else if hosts.is_empty() {
        println!("{NONE_RUNS}");
    }
    stop_all(hosts).await.map(drop)
}

/// At once, since each may take a while to save its sessions. Fails if one does not end,
/// after it tried all.
async fn stop_all(hosts: Vec<(Place, Holder)>) -> Result<()> {
    let stops = hosts.iter().map(async |(place, holder)| {
        // One that hangs does not say.
        let unsaved = daemon::status(place).await.map(|status| status.unsaved);
        daemon::stop(place).await?;
        println!("{STOPPED} {}", holder.folder.display());
        if let Ok(titles) = unsaved
            && !titles.is_empty()
        {
            eprintln!("{MAYBE_LOST} {}", listed(&titles));
        }
        Ok(())
    });
    join_all(stops).await.into_iter().collect()
}

/// The hosts whose folder lies in the project at `root`.
async fn hosts_under(state: &StateDir, root: &Path) -> Vec<(Place, Holder)> {
    let mut hosts = Place::held(state).await;
    hosts.retain(|(_, holder)| holder.folder.starts_with(root));
    hosts
}

/// Returns once none of them runs any more, so nothing works on under a trust that was
/// taken back.
pub async fn stop_under(state: &StateDir, root: &Path) -> Result<()> {
    stop_all(hosts_under(state, root).await).await
}

/// Ends those without work, so the next client gets one that knows of the trust given to
/// `root`, and names the others.
pub async fn renew_under(state: &StateDir, root: &Path) {
    let hosts = hosts_under(state, root).await;
    let ended = join_all(hosts.iter().map(|(place, _)| daemon::stop_if_idle(place))).await;
    for ((_, holder), ended) in hosts.iter().zip(ended) {
        let (why, price) = match ended {
            Ok(Ending::Ends) => continue,
            Ok(Ending::Unsaved(titles)) => (
                format!(
                    "stays, as its disk refused these sessions: {}",
                    listed(&titles)
                ),
                "loses them",
            ),
            Ok(Ending::Works) | Err(_) => ("is at work".to_owned(), "cuts its run off"),
        };
        let folder = holder.folder.display();
        eprintln!(
            "The host of {folder} {why}. The trust counts from its next start. To end it now, which {price}: maki serve stop {}",
            quoted(&folder.to_string())
        );
    }
}

pub async fn folder_of(pid: u32, state: &StateDir) -> Option<PathBuf> {
    let mut hosts = Place::held(state).await.into_iter();
    let (_, holder) = hosts.find(|(_, holder)| holder.pid == pid)?;
    Some(holder.folder)
}

/// The sessions that run in a host, for `maki session list`: of this folder, or of all with
/// `global`. A host that does not answer is named and left out.
pub async fn live_sessions(global: bool) -> Result<LiveSessions> {
    let state = setup::state_dir()?;
    let mut hosts = Place::held(&state).await;
    if !global {
        let here = env::current_dir()?;
        hosts.retain(|(_, holder)| holder.folder == here);
    }
    let asked = join_all(hosts.iter().map(|(place, _)| daemon::live_sessions(place))).await;
    let mut live = HashMap::new();
    for ((_, holder), sessions) in hosts.iter().zip(asked) {
        let folder = holder.folder.display();
        let sessions = sessions.unwrap_or_else(|error| {
            eprintln!("warning: cannot ask the host of {folder} which sessions it runs: {error:#}");
            Vec::new()
        });
        live.extend(sessions.into_iter().filter_map(|summary| {
            let id = summary.id.0.parse::<MakiId>().ok()?;
            let live = Live {
                state: summary.state?,
                needs_input: summary.needs_input,
            };
            Some((id, live))
        }));
    }
    Ok(live)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use maki_config::project::{self, TrustMode, TrustQuestion};
    use maki_config::{DEFAULT_FLASH_DURATION_MS, DEFAULT_MOUSE_SCROLL_LINES, PROJECT_DIR};
    use maki_providers::test_support::isolated_home;
    use maki_storage::trusted_folders::CanonicalFolder;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const PROJECT_VAR: &str = "MAKI_TEST_PROJECT_ENV";
    const PROJECT_ENV: &str = "MAKI_TEST_PROJECT_ENV=from the project\n";
    const ENV_FILE: &str = ".env";
    const INIT_FILE: &str = "init.lua";
    const GLOBAL_UI: &str = "maki.setup({ ui = { scrollbar = false } })";
    const PROJECT_UI: &str = "maki.setup({ ui = { scrollbar = true, flash_duration_ms = 9 } })";
    const UI_OUT_OF_RANGE: &str = "maki.setup({ ui = { mouse_scroll_lines = 0 } })";
    const UI_DROPPED: &str = "the global init.lua's ui settings did not reach the client";
    const GIT_DIR: &str = ".git";
    const NOT_TRUSTED: &str = "the project must be trusted, or no config load reads its .env";
    const LEAKED: &str = "a project's .env reached a client";
    const FOLDER: &str = "/srv/app";

    /// The process works in a trusted project whose config holds `file`.
    fn enter_project_with(file: &str, content: &str) -> TempDir {
        let project = TempDir::new().unwrap();
        fs::create_dir(project.path().join(GIT_DIR)).unwrap();
        fs::create_dir(project.path().join(PROJECT_DIR)).unwrap();
        fs::write(project.path().join(PROJECT_DIR).join(file), content).unwrap();
        let storage = StateDir::resolve().unwrap();
        let folder = CanonicalFolder::resolve(project.path()).unwrap();
        project::grant(&storage, &TrustQuestion::for_folder(&folder)).unwrap();
        let decision = project::resolve(&storage, project.path(), TrustMode::Consult);
        assert!(decision.project_config.is_trusted(), "{NOT_TRUSTED}");
        env::set_current_dir(project.path()).unwrap();
        project
    }

    /// The host's project is not here, and a folder of the same path may be.
    #[tokio::test]
    async fn a_client_draws_by_the_global_config_alone() {
        let _home = isolated_home();
        let global = paths::config_dir().unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::write(global.join(INIT_FILE), GLOBAL_UI).unwrap();
        let _project = enter_project_with(INIT_FILE, PROJECT_UI);

        let ui = client_settings(true).await.unwrap().ui;

        assert!(!ui.scrollbar, "{UI_DROPPED}");
        assert_eq!(ui.flash_duration_ms, DEFAULT_FLASH_DURATION_MS);
    }

    /// The session runs on the host, so a bad `ui` value here never stops it.
    #[tokio::test]
    async fn a_ui_value_out_of_range_leaves_the_defaults() {
        let _home = isolated_home();
        let global = paths::config_dir().unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::write(global.join(INIT_FILE), UI_OUT_OF_RANGE).unwrap();

        let ui = client_settings(true).await.unwrap().ui;

        assert_eq!(ui.mouse_scroll_lines, DEFAULT_MOUSE_SCROLL_LINES);
    }

    /// From a trusted project, whose `.env` a full config load would set.
    #[tokio::test]
    async fn a_project_env_never_reaches_a_client() {
        let _home = isolated_home();
        let _project = enter_project_with(ENV_FILE, PROJECT_ENV);

        client_settings(true).await.unwrap();

        assert!(env::var_os(PROJECT_VAR).is_none(), "{LEAKED}");
    }

    /// A dev server in the background keeps a host up, and here one sees which.
    #[test_case(Some(true), &[], "/srv/app  pid 7, maki 1.2.3, 2 session(s), working" ; "at_work")]
    #[test_case(Some(false), &[], "/srv/app  pid 7, maki 1.2.3, 2 session(s), idle" ; "without_work")]
    #[test_case(Some(true), &["a", "b\n"], "/srv/app  pid 7, maki 1.2.3, 2 session(s), cannot save a, b " ; "with_a_full_disk")]
    #[test_case(None, &[], "/srv/app  pid 7, no answer" ; "silent")]
    fn a_host_takes_one_line(is_busy: Option<bool>, unsaved: &[&str], expected: &str) {
        let holder = Holder {
            pid: 7,
            wire: None,
            folder: FOLDER.into(),
        };
        let status = is_busy.map(|is_busy| Status {
            version: "1.2.3".into(),
            sessions: 2,
            is_busy,
            unsaved: unsaved.iter().map(|title| (*title).to_owned()).collect(),
            pid: 7,
            folder: FOLDER.into(),
        });
        assert_eq!(describe(&holder, status.as_ref()), expected);
    }
}
