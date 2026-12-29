//! `maki serve`: starts the daemon in the background, or runs it here with
//! `--foreground`, and `status`, `stop` and `restart` reach the running one.

use std::env;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};
use maki_acp::daemon::{self, DaemonParams, SocketError, Status};
use maki_agent::tools::ToolRegistry;
use maki_config::{ServeConfig, StorageConfig, TelemetryConfig, TrustConfig, UiConfig};
use maki_lua::{InitFiles, Interaction, PluginHost};
use maki_protocol::{ListFilter, SessionApi};
use maki_server::HostSettings;
use maki_storage::id::MakiId;
use maki_storage::{StateDir, now_epoch, paths};
use rustix::process::setsid;
use tokio::time::{Instant, sleep};
use tracing::debug;

use super::session::{Live, LiveSessions};
use crate::bootstrap::report_warnings;
use crate::cli::ServeAction;
use crate::interrupt::Interrupt;
use crate::setup;

const SERVE_COMMAND: &str = "serve";
const FOREGROUND_FLAG: &str = "--foreground";
const SOCKET_FLAG: &str = "--socket";
/// Where the daemon runs, so it holds no folder of the user's open and
/// reads no project's config.
const ROOT: &str = "/";
const LOG_FILE: &str = "serve.log";
const PREVIOUS_LOG_FILE: &str = "serve.log.1";
const START_TIMEOUT: Duration = Duration::from_secs(30);
const START_POLL: Duration = Duration::from_millis(100);
const LOG_TAIL_LINES: usize = 20;
const NO_EXECUTABLE: &str = "find the maki executable";
const NOT_RUNNING: &str = "maki serve is not running";
const ALREADY_RUNNING: &str = "maki serve already runs on";
const LISTENING: &str = "maki serve listening on";
const EXITED: &str = "maki serve exited while starting";
const NOT_STARTED: &str = "maki serve did not start listening within";
const DRAINING: &str = "waiting for every run to finish";
const STOPPED: &str = "maki serve stopped";
/// What a daemon exits with when another serves its socket already, and
/// only then. A start that lost a race to another reads it as that one
/// serving.
const SERVING_ELSEWHERE_EXIT_CODE: i32 = 75;
/// What a daemon exits with when another held the lock past the wait and
/// never served, so its start fails at once rather than wait for nothing.
const LOCK_HELD_EXIT_CODE: i32 = 69;
const NO_PID: &str = "-";
const UI_IGNORED: &str = "the global init.lua's ui settings are ignored";
const TRUST_IGNORED: &str = "the global init.lua's trust settings are ignored";
const TRUSTED: &str = "trusted";
const RESTRICTED: &str = "restricted";
const RETIRING: &str = ", restarting";
const DRAINING_STATE: &str = ", draining";

/// What the daemon and its clients read of the config: the global init.lua
/// alone. A project's files, its `.env` and every plugin stay out, so no
/// folder decides where clients connect or what the daemon's env holds.
pub(super) struct ServeSettings {
    pub(super) serve: ServeConfig,
    pub(super) storage: StorageConfig,
    pub(super) telemetry: TelemetryConfig,
    /// How a TUI on a remote host draws (decision 8).
    pub(super) ui: UiConfig,
    /// Which folders need no question.
    pub(super) trust: TrustConfig,
}

/// `given_socket` is the one a start picked for the daemon it spawns.
pub async fn run(
    action: Option<ServeAction>,
    foreground: bool,
    given_socket: Option<PathBuf>,
    no_jit: bool,
) -> Result<()> {
    // Before anything reads config, so nothing a config load set reaches
    // the daemon or any worker it starts.
    let started_env: Vec<(OsString, OsString)> = env::vars_os().collect();
    if foreground && action.is_none() {
        return run_here(started_env, given_socket.as_deref(), no_jit).await;
    }
    let base_env = daemon::base_env(started_env);
    let socket = daemon::socket_path(serve_config(no_jit).await?.serve.socket.as_deref())?;
    match action {
        None => start(&socket, &base_env).await,
        Some(ServeAction::Status) => status(&socket).await,
        Some(ServeAction::Stop { drain }) => stop(&socket, drain).await,
        Some(ServeAction::Restart { drain }) => {
            stop(&socket, drain).await?;
            start(&socket, &base_env).await
        }
    }
}

/// The sessions the daemon runs, for `maki session list`: in this folder,
/// or everywhere with `global`. Empty when no daemon runs.
pub async fn live_sessions(no_jit: bool, global: bool) -> Result<LiveSessions> {
    let configured = serve_config(no_jit).await?.serve.socket;
    let socket = match daemon::socket_path(configured.as_deref()) {
        Ok(socket) => socket,
        Err(SocketError::NoRuntimeDir) => return Ok(LiveSessions::default()),
        Err(e) => return Err(e.into()),
    };
    let feed_capacity = HostSettings::default().feed_capacity;
    let Some(host) = daemon::remote(&socket, feed_capacity).await? else {
        return Ok(LiveSessions::default());
    };
    let filter = ListFilter {
        cwd: (!global).then(env::current_dir).transpose()?,
        live_only: true,
    };
    let listed = host.list(filter).await?;
    Ok(listed
        .into_iter()
        .filter_map(|summary| {
            let id = summary.id.0.parse::<MakiId>().ok()?;
            let live = Live {
                state: summary.state?,
                needs_input: summary.needs_input,
            };
            Some((id, live))
        })
        .collect())
}

/// Runs the global init.lua in a Lua VM of its own that loads no plugin,
/// opens no provider registration and is gone before this returns. Read
/// whatever flags a process ran with, `--no-plugins` included, so the
/// daemon and every client agree on the socket.
pub(super) async fn serve_config(no_jit: bool) -> Result<ServeSettings> {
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
    Ok(ServeSettings {
        serve: ServeConfig::from_file(raw.serve).context("invalid config")?,
        storage: StorageConfig::from_file(raw.storage),
        telemetry: raw.telemetry,
        ui,
        trust,
    })
}

/// The daemon itself. Its workers get `started_env`, the env it started on:
/// the login env when maki started it, or what a service manager or a shell
/// gave `--foreground`. It binds `given_socket` over its own config's, since
/// the login env may name another runtime dir or config than the start that
/// waits on that socket.
async fn run_here(
    started_env: Vec<(OsString, OsString)>,
    given_socket: Option<&Path>,
    no_jit: bool,
) -> Result<()> {
    let executable = env::current_exe().context(NO_EXECUTABLE)?;
    // Leaving the terminal's session outlives the terminal and an ssh logout.
    // One a shell runs as its own job, like `--foreground` by hand, leads its
    // process group already, which `setsid` refuses, and stays as asked.
    if let Err(error) = setsid() {
        debug!(%error, "maki serve stays in the terminal's session");
    }
    env::set_current_dir(ROOT).with_context(|| format!("enter {ROOT}"))?;
    let settings = serve_config(no_jit).await?;
    setup::init_logging(&settings.storage, Path::new(ROOT));
    setup::init_telemetry(&settings.telemetry);
    setup::install_panic_log_hook();
    let socket = daemon::socket_path(given_socket.or(settings.serve.socket.as_deref()))?;
    let storage = StateDir::resolve().context("resolve state directory")?;
    let interrupt = Interrupt::install();
    let served = daemon::serve(DaemonParams {
        socket,
        storage,
        executable,
        worker_env: started_env,
        idle_timeout: settings.serve.idle_timeout,
        feed_capacity: HostSettings::default().feed_capacity,
        stop: interrupt.stop(),
    })
    .await;
    if let Err(e) = &served {
        let code = match e.downcast_ref::<SocketError>() {
            Some(SocketError::InUse(_)) => Some(SERVING_ELSEWHERE_EXIT_CODE),
            Some(SocketError::LockHeld(_)) => Some(LOCK_HELD_EXIT_CODE),
            _ => None,
        };
        if let Some(code) = code {
            eprintln!("{e}");
            crate::exit(code);
        }
    }
    served?;
    interrupt.exit_if_caught();
    Ok(())
}

async fn start(socket: &Path, base_env: &[(OsString, OsString)]) -> Result<()> {
    match ensure_running(socket, base_env).await? {
        true => println!("{LISTENING} {}", socket.display()),
        false => println!("{ALREADY_RUNNING} {}", socket.display()),
    }
    Ok(())
}

/// Starts the daemon with a fixed command line in the background unless one
/// serves `socket`, and waits until it listens. `false` when one served
/// already. Prints nothing, since `maki attach --stdio` has the wire on
/// stdout. Its stderr goes to a log, whose tail explains a start that
/// failed. Two starts that race both spawn a daemon, and the lock beside
/// the socket leaves one to serve: the other exits saying so, and its start
/// waits for the one that serves. The daemon runs on the user's login env
/// over `base_env` ([`daemon::launch_env`]), taken only now, so no client
/// that finds one running waits on a login shell.
pub(super) async fn ensure_running(
    socket: &Path,
    base_env: &[(OsString, OsString)],
) -> Result<bool> {
    if running(socket).await? {
        return Ok(false);
    }
    let launch_env = daemon::launch_env(base_env).await;
    let log = rotate_log(&paths::logs_dir().context("find the logs directory")?);
    // Appended to, so a daemon that loses the race never wipes the log of
    // the one that serves.
    let output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("open {}", log.display()))?;
    let executable = env::current_exe().context(NO_EXECUTABLE)?;
    let mut child = daemon_command(&executable, socket, &launch_env)
        .stderr(output)
        .spawn()
        .context("start maki serve")?;
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if running(socket).await? {
            return Ok(true);
        }
        if let Some(status) = child.try_wait().context("wait for maki serve")?
            && status.code() != Some(SERVING_ELSEWHERE_EXIT_CODE)
        {
            bail!("{EXITED} ({status}):\n{}", log_tail(&log));
        }
        sleep(START_POLL).await;
    }
    bail!(
        "{NOT_STARTED} {}s, see {}",
        START_TIMEOUT.as_secs(),
        log.display()
    )
}

/// Moves the last start's log aside, so a failed start's tail is its own.
/// A start that lost a race moves the winner's log aside, never wipes it.
fn rotate_log(logs: &Path) -> PathBuf {
    let log = logs.join(LOG_FILE);
    if let Err(error) = fs::rename(&log, logs.join(PREVIOUS_LOG_FILE))
        && error.kind() != io::ErrorKind::NotFound
    {
        debug!(%error, "the last maki serve log stays in place");
    }
    log
}

/// Exactly `launch_env`, never this process's env as it is now.
fn daemon_command(
    executable: &Path,
    socket: &Path,
    launch_env: &[(OsString, OsString)],
) -> Command {
    let mut command = Command::new(executable);
    command
        .args([SERVE_COMMAND, FOREGROUND_FLAG, SOCKET_FLAG])
        .arg(socket)
        .current_dir(ROOT)
        .env_clear()
        .envs(launch_env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

async fn running(socket: &Path) -> Result<bool> {
    match daemon::connect(socket).await {
        Ok(_) => Ok(true),
        Err(e) if e.is_absent() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

async fn status(socket: &Path) -> Result<()> {
    if !running(socket).await? {
        bail!(NOT_RUNNING);
    }
    let status = daemon::status(socket).await?;
    print!("{}", render_status(&status, now_epoch()));
    Ok(())
}

async fn stop(socket: &Path, drain: bool) -> Result<()> {
    if !running(socket).await? {
        println!("{NOT_RUNNING}");
        return Ok(());
    }
    if drain {
        println!("{DRAINING}");
    }
    daemon::stop(socket, drain).await?;
    println!("{STOPPED}");
    Ok(())
}

fn render_status(status: &Status, now: u64) -> String {
    let mut out = String::new();
    let draining = if status.draining { DRAINING_STATE } else { "" };
    let _ = writeln!(
        out,
        "maki serve {} (pid {}) on {}, up {}s, {} client(s){draining}",
        status.version,
        status.pid,
        status.socket.display(),
        now.saturating_sub(status.started_at),
        status.clients,
    );
    for worker in &status.workers {
        let pid = worker
            .pid
            .map_or_else(|| NO_PID.to_owned(), |pid| pid.to_string());
        let trust = if worker.trusted { TRUSTED } else { RESTRICTED };
        let retiring = if worker.retiring { RETIRING } else { "" };
        let _ = writeln!(
            out,
            "  {}  pid {pid}, {} session(s), {trust}{retiring}",
            paths::tilde(&worker.folder),
            worker.sessions,
        );
    }
    out
}

fn log_tail(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
}

#[cfg(test)]
mod tests {
    use std::iter;

    use clap::Parser;
    use maki_config::project::{self, TrustMode, TrustQuestion};
    use maki_config::{DEFAULT_FLASH_DURATION_MS, DEFAULT_MOUSE_SCROLL_LINES, PROJECT_DIR};
    use maki_providers::test_support::isolated_home;
    use maki_storage::trusted_folders::CanonicalFolder;
    use tempfile::TempDir;

    use super::*;
    use crate::cli::{Cli, Command as CliCommand};

    const PROJECT_VAR: &str = "MAKI_TEST_PROJECT_ENV";
    const PROJECT_ENV: &str = "MAKI_TEST_PROJECT_ENV=from the project\n";
    const ENV_FILE: &str = ".env";
    const INIT_FILE: &str = "init.lua";
    const GLOBAL_UI: &str = "maki.setup({ ui = { scrollbar = false } })";
    const PROJECT_UI: &str = "maki.setup({ ui = { scrollbar = true, flash_duration_ms = 9 } })";
    const UI_OUT_OF_RANGE: &str = "maki.setup({ ui = { mouse_scroll_lines = 0 } })";
    const UI_DROPPED: &str = "the global init.lua's ui settings did not reach the client";
    const GIT_DIR: &str = ".git";
    const EXECUTABLE: &str = "/opt/maki/bin/maki";
    const SOCKET: &str = "/run/user/1000/maki/serve.sock";
    const NOT_PARSED: &str = "the daemon's command line is not one the CLI takes";
    const NOT_NAMED: &str = "the daemon is not told the socket its start waits on";
    const NOT_TRUSTED: &str = "the project must be trusted, or no config load reads its .env";
    const LEAKED: &str = "a project's .env reached the daemon";
    const LAST_START: &str = "the last start";
    const OLDER_START: &str = "an older start";
    const STALE_LOG: &str = "a new start's log holds an older start's text";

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

        let ui = serve_config(true).await.unwrap().ui;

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

        let ui = serve_config(true).await.unwrap().ui;

        assert_eq!(ui.mouse_scroll_lines, DEFAULT_MOUSE_SCROLL_LINES);
    }

    /// From a trusted project, whose `.env` a full config load would set,
    /// the daemon and its workers still get the env `maki serve` started
    /// with.
    #[tokio::test]
    async fn a_project_env_never_reaches_the_daemon_or_its_workers() {
        let _home = isolated_home();
        let _project = enter_project_with(ENV_FILE, PROJECT_ENV);
        let launch_env: Vec<(OsString, OsString)> = env::vars_os().collect();

        serve_config(true).await.unwrap();

        assert!(env::var_os(PROJECT_VAR).is_none(), "{LEAKED}");
        let daemon = daemon_command(Path::new(EXECUTABLE), Path::new(SOCKET), &launch_env);
        assert!(
            daemon.get_envs().all(|(key, _)| key != PROJECT_VAR),
            "{LEAKED}"
        );
    }

    /// The daemon's login env may resolve another socket, which its start
    /// would never find it on.
    #[test]
    fn a_start_names_its_socket_to_the_daemon() {
        let daemon = daemon_command(Path::new(EXECUTABLE), Path::new(SOCKET), &[]);

        let argv = iter::once(daemon.get_program()).chain(daemon.get_args());
        let cli = Cli::try_parse_from(argv).expect(NOT_PARSED);

        let Some(CliCommand::Serve {
            action: None,
            foreground: true,
            socket,
        }) = cli.command
        else {
            panic!("{NOT_PARSED}");
        };
        assert_eq!(socket.as_deref(), Some(Path::new(SOCKET)), "{NOT_NAMED}");
    }

    #[test]
    fn a_start_keeps_one_previous_log() {
        let logs = TempDir::new().unwrap();
        let previous = logs.path().join(PREVIOUS_LOG_FILE);
        fs::write(logs.path().join(LOG_FILE), LAST_START).unwrap();
        fs::write(&previous, OLDER_START).unwrap();

        let log = rotate_log(logs.path());

        assert!(!log.exists(), "{STALE_LOG}");
        assert_eq!(fs::read_to_string(previous).unwrap(), LAST_START);
    }
}
