//! How a client reaches the host of a folder, and starts it when none runs. The host gets
//! a fixed command line and the env of a login, never what a client asks for: the folder is
//! the only word that comes from there.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use maki_agent::child_guard::sigkill_process_group;
use maki_storage::eprintln;
use rustix::io::write;
use rustix::process::setsid;
use rustix::stdio::{dup2_stdout, stdout};
use shell_words::quote;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use super::renew;
use super::socket::{self, Place, SocketError};

/// The hidden command a host runs as.
pub const HOST_COMMAND: &str = "host";
pub const SOCKET_FLAG: &str = "--socket";
/// Ends the options, so no folder reads as one.
const END_OF_OPTIONS: &str = "--";
/// What a host takes of the env of the client that starts it. The login shell runs on it
/// alone, and so does the host when no login shell gets it started. A name ending in `*`
/// takes every variable it starts. `SSH_CONNECTION` lets a login name the site it runs on.
const BASE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "LANG",
    "LC_*",
    "TZ",
    "TMPDIR",
    "XDG_*",
    "TERM",
    "SSH_CONNECTION",
];
const ENV_PREFIX_MARK: char = '*';
const SHELL_VAR: &str = "SHELL";
const LOGIN_ARGS: [&str; 2] = ["-l", "-c"];
/// The host goes to its folder by itself.
const LAUNCH_DIR: &str = "/";
/// What a host says first on its stdout, so its starter knows that the login shell got
/// there. NULs keep apart what the profile prints.
const STARTED: &[u8] = b"\0maki host\0";
const NUL: u8 = b'\0';
const DEV_NULL: &str = "/dev/null";
/// A profile that hangs, like on a network mount, must not hold the start. A heavy one on
/// a loaded machine still gets through, since without it the host misses the user's keys.
const LOGIN_LIMIT: Duration = Duration::from_secs(15);
/// A host answers a client once its plugins are loaded, which the first start of a folder
/// may have to install.
const REACH_LIMIT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_millis(50);
const LOG_MODE: u32 = 0o600;
const OLD_LOG_EXTENSION: &str = "log.1";
const LOG_TAIL_LINES: usize = 20;
const BASE_ENV_ONLY: &str = "maki: the login shell did not start the host, so it runs without what your shell profile exports";

#[derive(Debug, Error)]
pub enum StartError {
    #[error(transparent)]
    Socket(#[from] SocketError),
    #[error("{0} is not a folder maki can work in: {1}")]
    Folder(PathBuf, io::Error),
    #[error("the path of the folder is not UTF-8: {0}")]
    NotUtf8(PathBuf),
    #[error("could not start the maki host of {0}: {1}")]
    Spawn(PathBuf, io::Error),
    #[error("the maki host of {folder} exited while starting ({status}):\n{log}")]
    Exited {
        folder: PathBuf,
        status: ExitStatus,
        log: String,
    },
    #[error("the maki host of {0} did not answer in time, see {1}")]
    Silent(PathBuf, PathBuf),
}

/// What every host runs, whoever asked for it.
#[derive(Debug, Clone)]
pub struct Launcher {
    executable: PathBuf,
    base_env: Vec<(OsString, OsString)>,
}

impl Launcher {
    /// `executable` is resolved once, so a client that outlives an update never runs a
    /// deleted file. `vars` is the env a client began with, before any config could add to
    /// it.
    pub fn new(executable: PathBuf, vars: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        let base = vars
            .into_iter()
            .filter(|(name, _)| name.to_str().is_some_and(allowed));
        Self {
            executable,
            base_env: base.collect(),
        }
    }

    /// A connection to the host of `folder`, which is canonical, started if none answers.
    /// Any that dies or stops before it answered is replaced, unless this start began it.
    /// Two starts that race both spawn a host, and the lock leaves one to serve.
    ///
    /// If it `renews`, a host of another wire that has no work is ended for a new one. One at
    /// work is handed out as it is, since only the client knows whether the two understand
    /// each other, and says so if not ([`Dialer::ways_out`]).
    ///
    /// [`Dialer::ways_out`]: crate::Dialer::ways_out
    pub async fn reach(
        &self,
        place: &Place,
        folder: &Path,
        renews: bool,
    ) -> Result<UnixStream, StartError> {
        timeout(REACH_LIMIT, self.answered(place, folder, renews))
            .await
            .unwrap_or_else(|_| Err(StartError::Silent(folder.into(), place.log())))
    }

    async fn answered(
        &self,
        place: &Place,
        folder: &Path,
        mut renews: bool,
    ) -> Result<UnixStream, StartError> {
        let mut started: Option<Child> = None;
        loop {
            // Asked first, so one that ended has had its chance to answer.
            let ended = match &mut started {
                Some(host) => host
                    .try_wait()
                    .map_err(|e| StartError::Spawn(folder.into(), e))?,
                None => None,
            };
            match socket::connect(place.socket()).await {
                Ok(stream) => {
                    if let Some(stream) = greeted(stream).await {
                        // Whatever a new one speaks is what the maki on the disk does.
                        if !renews || started.is_some() || is_of_this_wire(place).await {
                            return Ok(stream);
                        }
                        // Once, or a host that stays would be asked for good.
                        renews = false;
                        match renew(place, stream).await {
                            Ok(ended) => info!(ended, "met a host of another wire"),
                            Err(error) => warn!(%error, "could not end a host of another wire"),
                        }
                        continue;
                    }
                }
                Err(e) if e.is_absent() => {}
                Err(e) => return Err(e.into()),
            }
            match ended {
                // Another host served by then, and that one is gone too.
                Some(status) if status.success() => started = None,
                Some(status) => {
                    return Err(StartError::Exited {
                        folder: folder.into(),
                        status,
                        log: log_tail(&place.log()),
                    });
                }
                None if started.is_some() => sleep(POLL).await,
                None => started = Some(self.start(place, folder).await?),
            }
        }
    }

    /// By the user's login shell, which gives it the keys of his profile, or without it
    /// when that does not get there in time.
    pub(super) async fn start(&self, place: &Place, folder: &Path) -> Result<Child, StartError> {
        let spawn_failed = |e| StartError::Spawn(folder.into(), e);
        place.make_dir()?;
        let log = new_log(&place.log()).map_err(spawn_failed)?;
        if let Some(mut login) = self.login(place, folder)? {
            login.stderr(log.try_clone().map_err(spawn_failed)?);
            match login.spawn() {
                Ok(mut shell) => {
                    if timeout(LOGIN_LIMIT, says_started(&mut shell)).await == Ok(true) {
                        return Ok(shell);
                    }
                    if let Some(pid) = shell.id() {
                        sigkill_process_group(pid);
                    }
                    let _ = shell.wait().await;
                }
                Err(error) => warn!(%error, "the login shell did not run"),
            }
        }
        warn!("{BASE_ENV_ONLY}");
        // Read by the client of a bridge, which has no log. A TUI may draw by now.
        if !io::stdin().is_terminal() {
            eprintln!("{BASE_ENV_ONLY}");
        }
        let mut host = Command::new(&self.executable);
        host.args([HOST_COMMAND, SOCKET_FLAG])
            .arg(place.socket())
            .arg(END_OF_OPTIONS)
            .arg(folder)
            .stdout(Stdio::null())
            .stderr(log);
        self.detached(&mut host).spawn().map_err(spawn_failed)
    }

    /// `None` without a `SHELL`.
    fn login(&self, place: &Place, folder: &Path) -> Result<Option<Command>, StartError> {
        let shell = self.base_env.iter().find(|(name, _)| name == SHELL_VAR);
        let Some((_, shell)) = shell else {
            return Ok(None);
        };
        let word = |path: &Path| {
            let word = path.to_str().map(quoted);
            word.ok_or_else(|| StartError::NotUtf8(path.into()))
        };
        let script = format!(
            "exec {} {HOST_COMMAND} {SOCKET_FLAG} {} {END_OF_OPTIONS} {}",
            word(&self.executable)?,
            word(place.socket())?,
            word(folder)?,
        );
        let mut login = Command::new(shell);
        login.args(LOGIN_ARGS).arg(script).stdout(Stdio::piped());
        self.detached(&mut login);
        Ok(Some(login))
    }

    /// In a session of its own, so it outlives the terminal and an ssh logout, and leads a
    /// process group that can be killed with all in it.
    fn detached<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        let env = self.base_env.iter().map(|(name, value)| (name, value));
        command
            .current_dir(LAUNCH_DIR)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null());
        // SAFETY: setsid is async-signal-safe, so it is sound in pre_exec.
        unsafe {
            command.pre_exec(|| {
                setsid()?;
                Ok(())
            });
        }
        command
    }
}

fn allowed(name: &str) -> bool {
    BASE_ENV
        .iter()
        .any(|entry| match entry.strip_suffix(ENV_PREFIX_MARK) {
            Some(prefix) => name.starts_with(prefix),
            None => name == *entry,
        })
}

/// The folder of a host as it is named everywhere, links resolved.
pub fn canonical(folder: &Path) -> Result<PathBuf, StartError> {
    let found = fs::canonicalize(folder).map_err(|e| StartError::Folder(folder.into(), e))?;
    match (found.is_dir(), found.to_str().is_some()) {
        (true, true) => Ok(found),
        (true, false) => Err(StartError::NotUtf8(found)),
        (false, _) => Err(StartError::Folder(
            found,
            io::ErrorKind::NotADirectory.into(),
        )),
    }
}

/// One word for whatever shell reads it. A backslash stays outside of single quotes, where
/// fish alone would read it.
pub fn quoted(word: &str) -> String {
    let parts: Vec<_> = word.split('\\').map(quote).collect();
    parts.join(r"\\")
}

/// Tells the starter that the login shell got here, if it still listens. Nobody reads the
/// stdout after that, and a write to a pipe without a reader is an error.
pub fn say_started() -> io::Result<()> {
    let _ = write(stdout(), STARTED);
    dup2_stdout(OpenOptions::new().write(true).open(DEV_NULL)?)?;
    Ok(())
}

/// `false` once its output ended. Reads no further than the word, since a job the profile
/// left running may hold the output open for good.
async fn says_started(shell: &mut Child) -> bool {
    let Some(printed) = shell.stdout.take() else {
        return false;
    };
    let mut printed = BufReader::new(printed);
    let mut said = Vec::new();
    loop {
        said.clear();
        match printed.read_until(NUL, &mut said).await {
            Ok(1..) if said == STARTED[1..] => return true,
            Ok(1..) => {}
            Ok(0) | Err(_) => return false,
        }
    }
}

/// The host wrote its lock file before it bound its socket, so one that answers is in there.
/// One that nobody finds there any more is left to the handshake.
async fn is_of_this_wire(place: &Place) -> bool {
    let holder = place.holder().await;
    holder.is_none_or(|holder| holder.is_of_this_wire())
}

/// The host says a byte once it serves the connection. `None` if it went away before that,
/// like one that was stopping, or one whose config does not load.
pub(super) async fn greeted(mut stream: UnixStream) -> Option<UnixStream> {
    match stream.read_u8().await {
        Ok(_) => Some(stream),
        Err(error) => {
            debug!(%error, "the host went away before it answered");
            None
        }
    }
}

/// Moves the last start's log aside, so a failed start's tail is its own.
fn new_log(log: &Path) -> io::Result<File> {
    if let Err(error) = fs::rename(log, log.with_extension(OLD_LOG_EXTENSION))
        && error.kind() != io::ErrorKind::NotFound
    {
        debug!(%error, "the last log of the host stays in place");
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(LOG_MODE)
        .open(log)
}

fn log_tail(log: &Path) -> String {
    let text = fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
}
