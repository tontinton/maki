//! The link to a host by a command that runs `maki attach --stdio` there ([`Way`]), what the
//! command says meanwhile, and what that tells of a login that failed.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use async_trait::async_trait;
use color_eyre::Result;
use color_eyre::eyre::bail;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use maki_acp::Dialer;
use maki_acp::remote_host::{Dialed, Unreached, no_host};
use maki_agent::child_guard::sigkill_process_group;
use maki_protocol::{ApiError, plain_line, plain_text};
use rustix::process::{Pid, Signal, kill_process};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf, stderr,
};
use tokio::process::{Child, ChildStdout};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::info;

use super::way::{ASK, ASK_ARGS, BRIDGE_ARGS, Errand, REDIAL, Way};

/// What ssh exits with when it fails itself. Any other code is the host's
/// command's.
const SSH_FAILED: i32 = 255;
/// ssh's words for a login that no later try gets through without a person,
/// see [`is_refusal`]. OpenSSH translates none of its messages: it only ever
/// sets `LC_CTYPE`.
const HOST_KEY_REFUSED: &str = "Host key verification failed.";
const DENIED: &str = "Permission denied (";
const DENIED_END: &str = ").";
const HUNG_UP: &str = "Received disconnect from ";
const TOO_MANY_KEYS: &str = "Too many authentication failures";
/// How the line starts that ssh says once it is logged in. What comes after
/// it may be the host's words, or those of the ssh behind a `ProxyJump` host,
/// whose own ssh says it too under a `LogLevel VERBOSE` of the user.
const LOGGED_IN: &str = "Authenticated to ";
/// What ssh says of its own as it goes, which tells nobody why it went.
const PARTING_WORDS: [&str; 2] = ["Transferred: ", "Bytes per second: "];
/// For the last lines of a command that ended, in case something it left behind
/// holds its stderr open.
const LAST_WORDS_TIMEOUT: Duration = Duration::from_secs(1);
const LOGIN_REFUSED: &str = "and by itself maki never asks for a password or a host key. ssh said";
const SHUT_OUT: &str = "took the login and hung up";
/// A host that never ends a line on stderr is split there rather than
/// buffered.
const STDERR_LINE_MAX: u64 = 64 * 1024;
/// The first dial includes the login of ssh, which may wait on a password, a second
/// factor or a key touch, and a host that installs its plugins.
pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Nobody is asked anything on a redial, so one that hangs is given up soon.
/// The host of the folder goes on starting, for the next dial.
pub(super) const REDIAL_TIMEOUT: Duration = Duration::from_secs(30);
/// ssh's keepalives end a dead link after a minute, also during an upload. They only see
/// the network, and an ssh that goes through a `ControlMaster` of the user sends none. A
/// stalled ssh, a paused container, or a host side that stopped answering, keeps the link
/// open and silent too. So the host is probed on the wire as well.
pub(super) const PROBE_INTERVAL: Duration = Duration::from_secs(10);
/// Ctrl+C at the question, which ends a local maki the same way.
const INTERRUPTED_EXIT_CODE: i32 = 130;
const NOT_ASKED: &str = "ask whether to trust the folder on";
const NO_PIPES: &str = "the command of the link started without its pipes";
/// The command that runs and that nobody else may use, 0 for none.
static LINK_PID: AtomicI32 = AtomicI32::new(0);

/// For a process that is about to exit, which runs no destructor. A TUI said all it had to by
/// then. An ssh that still logs in would go on asking on the shell of the user, and a redial has
/// no terminal to hang up on it. One that is let go instead, see [`CommandOutput::is_lent`], hears
/// from the exit of this process that its input ended.
pub fn hang_up() {
    if let Some(command) = Pid::from_raw(LINK_PID.swap(0, Ordering::AcqRel)) {
        kill_link(command);
    }
}

/// A redial leads a group of its own, with the ssh of a `ProxyJump` in it. No group has
/// the pid of the first command.
fn kill_link(command: Pid) {
    sigkill_process_group(command.as_raw_nonzero().get().cast_unsigned());
    let _ = kill_process(command, Signal::KILL);
}

/// The trust question on the plain terminal, by the maki there, before any session
/// starts there. What it answered stands in the store of that host, and only there is it
/// read, so this side has no word to pass on that could be taken for a yes.
pub(super) async fn ask_there(way: &Way, folder: &Path) -> Result<()> {
    let mut asking = way.start(Errand::Question, &ASK_ARGS, folder)?;
    let pid = asking.id().map_or(0, u32::cast_signed);
    LINK_PID.store(pid, Ordering::Release);
    let status = asking.wait().await?;
    LINK_PID.store(0, Ordering::Release);
    match status.code() {
        Some(0) => Ok(()),
        Some(INTERRUPTED_EXIT_CODE) => crate::exit(INTERRUPTED_EXIT_CODE).await,
        _ => bail!("{NOT_ASKED} {}: {status}", way.host()),
    }
}

/// Runs `maki attach --stdio` there by a command, once per dial.
///
/// The first dial is the user's: the command shares the terminal, so a password
/// prompt of ssh reaches them, and what it and the host's maki say goes to this
/// process's stderr, as plain text. It ignores Ctrl+C, which is for this
/// process to act on.
///
/// Every later dial has no terminal at all, and what it says goes to the
/// log. The login of ssh is over only after [`Dialer::dial`] returned, so
/// [`Dialer::autopsy`] tells how it went.
pub(super) struct CommandDialer {
    way: Way,
    session: SessionFolder,
    /// Set once the terminal is no longer the first command's to write to.
    hushed: Arc<AtomicBool>,
    /// How the last command ended, once it did. `None` if it never ran.
    last: Mutex<Option<Shared<BoxFuture<'static, Heard>>>>,
}

pub(super) struct SessionFolder {
    pub(super) path: PathBuf,
    /// Whether the first dial may end at the trust question of the folder. No other one
    /// does: it has no terminal, so the host goes on without an answer.
    pub(super) asks: bool,
}

/// How one command ended. What it says of a login counts for ssh alone.
#[derive(Clone, Default)]
struct Heard {
    /// What it exited with, if the host never said a word.
    unheard: Option<i32>,
    /// The refusal of a login that no later try gets through without a person.
    refusal: Option<String>,
    /// ssh was logged in, and it was over before the host said a word.
    shut_out: bool,
    last_words: Option<String>,
}

impl CommandDialer {
    pub(super) fn new(way: Way, session: SessionFolder, hushed: Arc<AtomicBool>) -> Self {
        Self {
            way,
            session,
            hushed,
            last: Mutex::default(),
        }
    }

    /// See [`Heard::unheard`].
    pub(super) async fn unheard(&self) -> Option<i32> {
        self.last()?.await.unheard
    }

    fn last(&self) -> Option<Shared<BoxFuture<'static, Heard>>> {
        self.slot().clone()
    }

    fn slot(&self) -> MutexGuard<'_, Option<Shared<BoxFuture<'static, Heard>>>> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Dialer for CommandDialer {
    async fn dial(&self, is_redial: bool) -> Result<Dialed, Unreached> {
        *self.slot() = None;
        let errand = match is_redial {
            true => Errand::Redial,
            false => Errand::FirstDial,
        };
        let SessionFolder { path, asks } = &self.session;
        let mut args = BRIDGE_ARGS.to_vec();
        args.extend((*asks && !is_redial).then_some(ASK));
        args.extend(is_redial.then_some(REDIAL));
        let mut command = self.way.start(errand, &args, path)?;
        let (Some(input), Some(output), Some(errors)) = (
            command.stdin.take(),
            command.stdout.take(),
            command.stderr.take(),
        ) else {
            return Err(io::Error::other(NO_PIPES).into());
        };
        if let Some(pid) = command.id() {
            LINK_PID.store(pid.cast_signed(), Ordering::Release);
        }
        let words = Words {
            host: self.way.host().to_owned(),
            terminal: (!is_redial).then(stderr),
            hushed: Arc::clone(&self.hushed),
            logged_in: false,
            refusal: None,
            last: None,
        };
        let (ended, end) = oneshot::channel();
        let heard = tokio::spawn(hear_out(words, errors, end))
            .map(Result::unwrap_or_default)
            .boxed()
            .shared();
        *self.slot() = Some(heard);
        let reader = CommandOutput {
            output,
            answered: false,
            can_be_master: !is_redial && matches!(self.way, Way::Ssh(_)),
            command: Some((command, ended)),
        };
        Ok((Box::new(reader), Box::new(input)))
    }

    fn handshake_timeout(&self, is_redial: bool) -> Duration {
        match is_redial {
            true => REDIAL_TIMEOUT,
            false => HANDSHAKE_TIMEOUT,
        }
    }

    fn probe_interval(&self) -> Option<Duration> {
        Some(PROBE_INTERVAL)
    }

    /// A login that the host takes and then refuses, as for a locked account, reads like a lost
    /// link. A container has no login and bans nobody, and one that restarts refuses for as long
    /// as that takes.
    async fn autopsy(&self) -> Option<Unreached> {
        let heard = self.last()?.await;
        let of_ssh = match &self.way {
            Way::Ssh(host) => Some(host),
            Way::Exec(..) => None,
        };
        match (of_ssh, heard.refusal, heard.last_words) {
            (Some(host), Some(refusal), _) => Some(Unreached::Refused(no_host(&format_args!(
                "ssh could not log in to {host} again, {LOGIN_REFUSED}: {refusal}"
            )))),
            (Some(host), None, words) if heard.shut_out => {
                let words = words.map_or_else(String::new, |words| format!("{words} "));
                let message = format!("{words}({host} {SHUT_OUT})");
                Some(Unreached::Failed(ApiError::Transport { message }))
            }
            (_, _, words) => {
                let lost = |message| Unreached::Lost(ApiError::Transport { message });
                words.map(lost)
            }
        }
    }

    fn ways_out(&self) -> String {
        // The host may have named it, for the last target.
        let folder = plain_line(&self.session.path.to_string_lossy());
        let update = self.way.update();
        let local = format!("local:{folder}");
        let work_there = self.way.typed(true, &["--remote", &local]);
        let stop = self.way.typed(false, &["serve", "stop", &folder]);
        format!(
            "Update the older one, there or here, or work with the maki that is there:\n  \
             {update}\n  maki update\n  {work_there}\n\
             If the one there is up to date, a run keeps its old host up. Wait for the end of the \
             run, or end the host now, which saves its sessions and cuts off its runs:\n  \
             {stop}\nThen start maki again"
        )
    }
}

/// Listens to one command until it ended. The refusal of an ssh is `None` when its link was
/// lost or let go. Three things make a refusal: ssh failed itself, it said so in its own
/// words, before it was logged in or as its last ones, and nothing ever came
/// from the host. The last one also covers a login through a
/// `ControlMaster`, which ssh does not tell of. Whatever it cannot tell apart
/// is a lost link.
async fn hear_out(
    mut words: Words<impl AsyncWrite + Unpin>,
    errors: impl AsyncRead + Unpin,
    end: oneshot::Receiver<Ended>,
) -> Heard {
    let ended = async {
        let Ended {
            mut command,
            answered,
        } = end.await.ok()?;
        // One that others use may stay for hours.
        if answered {
            return None;
        }
        // `None` for one that was killed.
        command.wait().await.ok()?.code()
    };
    let unheard = {
        let mut ended = pin!(ended);
        let mut listening = pin!(words.listen(errors));
        tokio::select! {
            ended = &mut ended => {
                let _ = timeout(LAST_WORDS_TIMEOUT, listening).await;
                ended
            }
            () = &mut listening => ended.await,
        }
    };
    let Words {
        logged_in,
        refusal,
        last,
        ..
    } = words;
    Heard {
        unheard,
        refusal: refusal.filter(|_| unheard == Some(SSH_FAILED)),
        shut_out: unheard.is_some_and(|code| logged_in || code != SSH_FAILED),
        last_words: last,
    }
}

/// What one command says on stderr, its host's words included.
struct Words<T> {
    host: String,
    /// `None` for a redial, whose words go to the log.
    terminal: Option<T>,
    hushed: Arc<AtomicBool>,
    logged_in: bool,
    refusal: Option<String>,
    last: Option<String>,
}

impl<T: AsyncWrite + Unpin> Words<T> {
    /// Line by line, without the escapes and control characters a hostile
    /// host could drive this terminal with, and under its name: ssh asks for a password at
    /// this moment too.
    async fn listen(&mut self, errors: impl AsyncRead + Unpin) {
        let mut errors = BufReader::new(errors);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut errors)
                .take(STDERR_LINE_MAX)
                .read_until(b'\n', &mut line)
                .await
            {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let plain = plain_text(&String::from_utf8_lossy(&line));
            self.note(plain.trim_end());
            match &mut self.terminal {
                Some(terminal) if !self.hushed.load(Ordering::Acquire) => {
                    let named = said_by(&self.host, &plain);
                    let _ = terminal.write_all(named.as_bytes()).await;
                }
                _ => info!(line = plain.trim_end(), "the command of the link"),
            }
        }
    }

    fn note(&mut self, line: &str) {
        if is_refusal(line) {
            self.refusal.get_or_insert_with(|| line.to_owned());
        } else if self.logged_in {
            self.refusal = None;
        }
        let logs_in = line.starts_with(LOGGED_IN);
        self.logged_in |= logs_in;
        let is_parting = PARTING_WORDS.iter().any(|words| line.starts_with(words));
        if !line.is_empty() && !logs_in && !is_parting {
            self.last = Some(line.to_owned());
        }
    }
}

/// Whether the whole line is ssh's own, since a host's banner may talk of the
/// same things. A denial ends in the methods the host takes and names
/// `user@host` first, which ssh before 7.6 does not.
fn is_refusal(line: &str) -> bool {
    let denied = |(login, methods): (&str, &str)| {
        (login.is_empty() || login.contains('@') && login.ends_with(": "))
            && methods.ends_with(DENIED_END)
    };
    line == HOST_KEY_REFUSED
        || line.split_once(DENIED).is_some_and(denied)
        || line.starts_with(HUNG_UP) && line.contains(TOO_MANY_KEYS)
}

struct Ended {
    command: Child,
    /// Whether the maki there said anything, so the login worked.
    answered: bool,
}

/// A command's output, which holds the command: once the connection lets go of it, that
/// is killed, so a link given up on never leaves one running, unless it [`Self::is_lent`].
struct CommandOutput {
    output: ChildStdout,
    answered: bool,
    can_be_master: bool,
    command: Option<(Child, oneshot::Sender<Ended>)>,
}

impl CommandOutput {
    /// With `ControlMaster auto` in the config of the user the first ssh is the master of his
    /// other sessions on that machine from its login on, and a kill would drop them all. So it
    /// ends by itself once its pipes are closed, as it does for who leaves his first shell, and
    /// its keepalives bound that on a dead link. Until the host said something it may still ask
    /// for a password.
    fn is_lent(&self) -> bool {
        self.can_be_master && self.answered
    }
}

/// A later one may run by now.
fn forget(command: &Child) {
    if let Some(pid) = command.id() {
        let (own, none) = (pid.cast_signed(), 0);
        let _ = LINK_PID.compare_exchange(own, none, Ordering::AcqRel, Ordering::Relaxed);
    }
}

/// Whether what came is of the bridge there, which begins with an empty line, or of a host,
/// and not the words of docker, which says on stdout that it found no maki.
fn is_of_maki(output: &[u8]) -> bool {
    output.first() == Some(&b'\n') || output.contains(&b'{')
}

impl AsyncRead for CommandOutput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.output).poll_read(cx, buf);
        if !self.answered && is_of_maki(&buf.filled()[before..]) {
            self.answered = true;
            if let Some((command, _)) = self.command.as_ref().filter(|_| self.is_lent()) {
                forget(command);
            }
        }
        polled
    }
}

impl Drop for CommandOutput {
    fn drop(&mut self) {
        let Some((mut command, ended)) = self.command.take() else {
            return;
        };
        if !self.is_lent() {
            // Nobody waited on it yet, so its pid is still its own, and one that already
            // ended keeps its exit status.
            if let Some(pid) = command
                .id()
                .and_then(|pid| Pid::from_raw(pid.cast_signed()))
            {
                kill_link(pid);
            }
            let _ = command.start_kill();
        }
        forget(&command);
        let answered = self.answered;
        let _ = ended.send(Ended { command, answered });
    }
}

/// The words of another machine for the plain terminal. Each line has the name of `who` in
/// front, so none passes for one of maki, ssh or the shell here.
pub(super) fn said_by(who: &str, words: &str) -> String {
    plain_text(words)
        .lines()
        .map(|line| format!("{who}: {}\n", plain_line(line)))
        .collect()
}

/// `eprint!` panics once the terminal is gone.
pub(super) fn say(text: &str) {
    let _ = io::stderr().write_all(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs::{self, File, Permissions};
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::{env, thread};

    use maki_acp::RemoteHost;
    use maki_acp::daemon::Launcher;
    use maki_protocol::{HostInfo, LinkState};
    use maki_providers::test_support::isolated_home;
    use rustix::process::getsid;
    use rustix::stdio::dup2_stderr;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::super::attach::{Client, UNREACHABLE};
    use super::super::serve;
    use super::super::way::{NO_ASKPASS, NOT_STARTED, QUESTION_ARGS, REDIAL_ARGS, SSH, SSH_ARGS};
    use super::*;
    use crate::remote::{Engine, MAKI_THERE, Target};

    const COMPRESSED: &str = "-o Compression=yes";
    const HOST: &str = "box";
    const PATH_VAR: &str = "PATH";
    const CONTAINER: &str = "docker://box";
    /// Each argument by itself, with the bridge and its flags in between.
    const RUNS_IN_BOX: &str = "<-e><SHELL=><box><maki>";
    /// How the fake ssh and the fake docker note what they got.
    const NOTES_WORDS: &str = r#"echo "$* [$SSH_ASKPASS]""#;
    const NOTES_ARGS: &str = r#"printf '<%s>' "${0##*/}" "$@"; echo"#;
    /// As the shell of the host gets it, which must read it as one word again.
    const FOLDER: &str = "/srv/it's; reboot #";
    const QUOTED_FOLDER: &str = r"'/srv/it'\''s; reboot #'";
    /// What goes in front of the arguments of the maki there.
    const RUNS_MAKI: &str =
        r#"sh -c 'exec env PATH="$PATH"":$HOME/.local/bin:$HOME/.cargo/bin" maki "$@"' maki"#;
    const THERE_PLACEHOLDER: &str = "{maki}";
    const CALLS: &str = "calls";
    const USER_ASKPASS: &str = "window";
    const ACT: &str = "act";
    const ALIVE: &str = "alive";
    const NEVER: &str = "never";
    /// The bridge at an open question.
    const ASKS: &str = "exit 78";
    const DROP_LINK: &str = "drop";
    const TERMINAL: &str = "terminal";
    const EXECUTABLE_MODE: u32 = 0o755;
    const FIFO_MODE: libc::mode_t = 0o600;
    const GUARD: Duration = Duration::from_secs(60);
    const LOGGED_IN_LINE: &str = r#"Authenticated to box ([10.0.0.1]:22) using "publickey"."#;
    const REFUSED: &str = "me@box: Permission denied (publickey,password).";
    /// Before OpenSSH 7.6.
    const REFUSED_BY_OLD_SSH: &str = "Permission denied (publickey).";
    /// A `ProxyJump` host's ssh says it too, with the user's `LogLevel VERBOSE`.
    const JUMP_LOGGED_IN: &str = r#"Authenticated to jump ([10.0.0.2]:22) using "publickey"."#;
    const BANNER_KEYS: &str = "Too many authentication failures get you banned.";
    const BANNER_DENIED: &str =
        "Permission denied (see /policy). Host key verification failed. Bye";
    /// A login shell's profile may run an ssh of its own.
    const PROFILE_REFUSED: &str = "git@github.com: Permission denied (publickey).";
    const HOST_KEY: &str = "Host key verification failed.";
    const TOO_MANY: &str =
        "Received disconnect from 10.0.0.1 port 22:2: Too many authentication failures";
    const JUMP_CLOSED: &str = "Connection closed by UNKNOWN port 65535";
    const TIMED_OUT: &str = "ssh: connect to host box port 22: Connection timed out";
    const NO_NAME: &str =
        "ssh: Could not resolve hostname box: Temporary failure in name resolution";
    const PARTED: &str = "Bytes per second: sent 1234.5, received 678.9";
    const CLOSED: &str = "Connection closed by 10.0.0.1 port 22";
    const NOT_FOUND: &str = "sh: 1: maki: not found";
    /// What docker 29 says, on its stdout.
    const EXEC_FAILED: &str = r#"OCI runtime exec failed: exec failed: unable to start container process: exec: "maki": executable file not found in $PATH"#;
    const LINK_LOST: &str = "Timeout, server box not responding.";
    const NOT_RUNNING: &str = "Error response from daemon: container 8f1c2d is not running";
    const NOT_RUNNABLE: &str = "sh: 1: maki: Permission denied";
    /// Says its pid, then stays until its input ends.
    const STAY: &str = "echo $$; read -r _";
    /// The two answers a dial waits for, then the link is gone.
    /// A host answers `initialize` with what a client of its own wire asks.
    const GREET: &str = r#"read -r asked
asked=${asked#*'"params":'}
echo '{"jsonrpc":"2.0","id":0,"result":'"${asked%\}}"'}'
read -r _
echo '{"jsonrpc":"2.0","id":1,"result":@INFO@}'"#;
    const INFO_PLACEHOLDER: &str = "@INFO@";

    const SETUP_FAILED: &str = "cannot build the fake ssh";
    const NOT_DIALED: &str = "ssh did not start";
    const NOT_REFUSED: &str = "a refused login was taken for a lost link";
    const TAKEN_FOR_REFUSED: &str = "a lost link was taken for a refused login";
    const KNOCKED_AGAIN: &str = "a refused login was tried again";
    const LEFT: &str = "left";
    const WAITED: &str = "maki waited for an ssh that others use";
    const KILLED: &str = "an ssh that others may use was killed";
    const OUTLIVED: &str = "a link given up on left a process running";
    const NOT_CONNECTED: &str = "the fake host was not reached";
    const REACHED: &str = "an ssh that fails reached a host";
    const NEVER_GONE: &str = "a refused redial did not end the client's host";
    const DRAWN_OVER: &str = "ssh wrote on the terminal after the first dial";
    const NO_PID: &str = "the fake ssh named no pid";

    /// The only program on `PATH`, beside a docker and a podman that do the same, so no
    /// test can start a real one. It notes its arguments and askpass, then does what `act`
    /// says, with shell builtins alone.
    struct FakeSsh {
        dir: TempDir,
        _home: TempDir,
    }

    impl FakeSsh {
        fn new() -> Self {
            let home = isolated_home();
            let dir = TempDir::new().expect(SETUP_FAILED);
            let at = dir.path().display();
            let [docker, podman] = [Engine::Docker, Engine::Podman].map(Engine::name);
            for (program, notes) in [
                (SSH, NOTES_WORDS),
                (docker, NOTES_ARGS),
                (podman, NOTES_ARGS),
            ] {
                let script =
                    format!("#!/bin/sh\ncd '{at}'\n{{ {notes}; }} >>{CALLS}\nset --\n. ./{ACT}\n");
                let program = dir.path().join(program);
                fs::write(&program, script).expect(SETUP_FAILED);
                fs::set_permissions(&program, Permissions::from_mode(EXECUTABLE_MODE))
                    .expect(SETUP_FAILED);
            }
            // SAFETY: Nextest runs each test in its own process, as
            // `isolated_home` checked, and nothing reads the env yet.
            unsafe {
                env::set_var(PATH_VAR, dir.path());
                env::set_var(NO_ASKPASS.0, USER_ASKPASS);
            }
            Self { dir, _home: home }
        }

        fn acts(&self, act: &str) {
            fs::write(self.dir.path().join(ACT), act).expect(SETUP_FAILED);
        }

        fn calls(&self) -> Vec<String> {
            let calls = fs::read_to_string(self.dir.path().join(CALLS)).unwrap_or_default();
            calls.lines().map(str::to_owned).collect()
        }

        fn fifo(&self, name: &str) -> PathBuf {
            let path = self.dir.path().join(name);
            let c_path = CString::new(path.as_os_str().as_bytes()).expect(SETUP_FAILED);
            // SAFETY: `c_path` is a valid C string for the whole call.
            let made = unsafe { libc::mkfifo(c_path.as_ptr(), FIFO_MODE) };
            assert_eq!(made, 0, "{SETUP_FAILED}");
            path
        }
    }

    fn dialer() -> CommandDialer {
        dialer_by(Way::Ssh(HOST.into()), FOLDER)
    }

    fn dialer_by(way: Way, folder: &str) -> CommandDialer {
        let session = SessionFolder {
            path: folder.into(),
            asks: true,
        };
        CommandDialer::new(way, session, Arc::default())
    }

    fn into_container(engine: Engine) -> Way {
        Way::Exec(engine, HOST.into())
    }

    /// One whole ssh, from its dial until it ended by itself.
    async fn run_out(ssh: &CommandDialer, is_redial: bool) -> Option<Unreached> {
        let (mut reader, _input) = ssh.dial(is_redial).await.expect(NOT_DIALED);
        let _ = reader.read_to_end(&mut Vec::new()).await;
        drop(reader);
        ssh.autopsy().await
    }

    fn says(lines: &[&str], code: i32) -> String {
        let said: String = lines
            .iter()
            .map(|line| format!("printf '%s\\r\\n' '{line}' >&2\n"))
            .collect();
        format!("{said}exit {code}")
    }

    #[test_case(&says(&[REFUSED], SSH_FAILED), REFUSED ; "no_way_to_log_in")]
    #[test_case(&says(&[HOST_KEY], SSH_FAILED), HOST_KEY ; "unknown_or_changed_host_key")]
    #[test_case(&says(&[TOO_MANY], SSH_FAILED), TOO_MANY ; "too_many_keys")]
    #[test_case(&says(&[REFUSED, JUMP_CLOSED], SSH_FAILED), REFUSED ; "a_jump_host_refuses")]
    #[test_case(&says(&[JUMP_LOGGED_IN, REFUSED], SSH_FAILED), REFUSED ; "refused_behind_a_jump_host")]
    #[test_case(&says(&[REFUSED_BY_OLD_SSH], SSH_FAILED), REFUSED_BY_OLD_SSH ; "refused_by_an_old_ssh")]
    #[tokio::test]
    async fn a_refused_login_is_no_lost_link(act: &str, reason: &str) {
        let fake = FakeSsh::new();
        fake.acts(act);

        let refused = run_out(&dialer(), true).await;

        let Some(Unreached::Refused(why)) = refused else {
            panic!("{NOT_REFUSED}: {refused:?}");
        };
        assert!(why.to_string().contains(reason), "{why}");
    }

    #[test_case(&says(&[TIMED_OUT], SSH_FAILED) ; "no_route")]
    #[test_case(&says(&[NO_NAME], SSH_FAILED) ; "no_name")]
    #[test_case(&says(&[JUMP_CLOSED], SSH_FAILED) ; "hung_up_on")]
    #[test_case(&says(&[BANNER_KEYS, BANNER_DENIED, TIMED_OUT], SSH_FAILED) ; "lost_after_a_banner")]
    #[test_case(&format!("echo; {}", says(&[PROFILE_REFUSED, LINK_LOST], SSH_FAILED)) ; "lost_after_the_host_spoke")]
    #[tokio::test]
    async fn a_lost_link_is_dialed_again(act: &str) {
        let fake = FakeSsh::new();
        fake.acts(act);

        let lost = run_out(&dialer(), true).await;

        let is_lost = matches!(lost, Some(Unreached::Lost(_)));
        assert!(is_lost, "{TAKEN_FOR_REFUSED}: {lost:?}");
    }

    /// As when the account is locked after the key, or the host has no maki any more.
    #[test_case(&says(&[LOGGED_IN_LINE, CLOSED], SSH_FAILED), CLOSED ; "refused_after_the_login")]
    #[test_case(&says(&[LOGGED_IN_LINE, PROFILE_REFUSED, LINK_LOST], SSH_FAILED), LINK_LOST ; "lost_after_the_login")]
    #[test_case("exit 0", SHUT_OUT ; "without_a_word")]
    #[test_case(&says(&[NOT_FOUND], 127), NOT_FOUND ; "without_maki")]
    #[test_case(&says(&[NOT_RUNNABLE], 126), NOT_RUNNABLE ; "with_a_maki_that_does_not_run")]
    #[test_case(&says(&[PROFILE_REFUSED], 127), PROFILE_REFUSED ; "with_a_profile_that_is_refused")]
    #[tokio::test]
    async fn a_host_that_hangs_up_on_the_login_fails(act: &str, reason: &str) {
        let fake = FakeSsh::new();
        fake.acts(act);

        let failed = run_out(&dialer(), true).await;

        let Some(Unreached::Failed(why)) = failed else {
            panic!("{NOT_REFUSED}: {failed:?}");
        };
        assert!(why.to_string().contains(reason), "{why}");
    }

    /// The status bar shows it for as long as the host is away.
    #[test_case(&says(&[TIMED_OUT], SSH_FAILED), Some(TIMED_OUT) ; "its_error")]
    #[test_case(&says(&[LINK_LOST, PARTED], SSH_FAILED), Some(LINK_LOST) ; "without_its_statistics")]
    #[test_case(&says(&[], SSH_FAILED), None ; "nothing_said")]
    #[tokio::test]
    async fn the_last_words_of_ssh_say_what_is_wrong(act: &str, words: Option<&str>) {
        let fake = FakeSsh::new();
        fake.acts(act);
        let words = words.map(|words| {
            let message = words.to_owned();
            Unreached::Lost(ApiError::Transport { message })
        });
        assert_eq!(run_out(&dialer(), true).await, words);
    }

    /// Whether something has the fifo `alive` open, and then that nothing does any more.
    fn watched(alive: PathBuf) -> (oneshot::Receiver<()>, oneshot::Receiver<bool>) {
        let (opened, up) = oneshot::channel();
        let (gone, all_gone) = oneshot::channel();
        thread::spawn(move || {
            let mut alive = File::open(alive).expect(SETUP_FAILED);
            let _ = opened.send(());
            gone.send(alive.read_to_end(&mut Vec::new()).is_ok())
        });
        (up, all_gone)
    }

    /// He quit as others go through it, like a shell in the next window, and it stays for them.
    #[test_case(false ; "let_go")]
    #[test_case(true ; "maki_exits")]
    #[tokio::test]
    async fn an_ssh_that_others_may_use_ends_by_itself(exits: bool) {
        let fake = FakeSsh::new();
        let ssh = dialer();
        let others = fake.fifo(NEVER);
        let (_, all_gone) = watched(fake.fifo(ALIVE));
        fake.acts(&format!(
            "exec 9>{ALIVE}; echo; read -r _; read -r _ <{NEVER}; : >{LEFT}"
        ));
        let (mut reader, input) = ssh.dial(false).await.expect(NOT_DIALED);
        let said = timeout(GUARD, reader.read_u8()).await;
        assert_eq!(said.expect(NOT_DIALED).unwrap(), b'\n');

        if exits {
            hang_up();
        }
        drop((reader, input));

        let unheard = timeout(GUARD, ssh.unheard()).await;
        assert_eq!(unheard.expect(WAITED), None);
        thread::spawn(move || fs::write(others, "\n"));
        let all_gone = timeout(GUARD, all_gone).await;
        assert!(matches!(all_gone, Ok(Ok(true))), "{OUTLIVED}");
        assert!(fake.dir.path().join(LEFT).exists(), "{KILLED}");
    }

    /// It may still ask for a password, and would do so on the shell of the user.
    #[tokio::test]
    async fn no_ssh_that_logs_in_outlives_the_tui() {
        let fake = FakeSsh::new();
        let ssh = dialer();
        fake.fifo(NEVER);
        let (up, all_gone) = watched(fake.fifo(ALIVE));
        fake.acts(&format!("exec 9>{ALIVE}; read -r _ <{NEVER}"));
        let _dialed = ssh.dial(false).await.expect(NOT_DIALED);
        timeout(GUARD, up).await.expect(NOT_DIALED).unwrap();

        hang_up();

        let all_gone = timeout(GUARD, all_gone).await;
        assert!(matches!(all_gone, Ok(Ok(true))), "{OUTLIVED}");
    }

    #[test_case("slow", "box: slow\n" ; "one_line")]
    #[test_case("slow\r\nmaki: \u{202e}hi\n", "box: slow\nbox: maki: hi\n" ; "two_lines")]
    #[test_case("", "" ; "nothing")]
    fn each_line_of_a_host_has_its_name(words: &str, expected: &str) {
        assert_eq!(said_by(HOST, words), expected);
    }

    /// The first dial has the terminal of its session for as long as a login
    /// takes. No later one can open a terminal, ask or take long.
    #[tokio::test]
    async fn only_the_first_dial_may_ask() {
        let fake = FakeSsh::new();
        fake.acts(STAY);
        let ssh = dialer();
        let mut sessions = Vec::new();
        let mut limits = Vec::new();
        for is_redial in [false, true] {
            limits.push(ssh.handshake_timeout(is_redial));
            let (reader, _input) = ssh.dial(is_redial).await.expect(NOT_DIALED);
            // Its drop kills ssh, and macOS tells no session of a dead process.
            let mut output = BufReader::new(reader).lines();
            let said = output.next_line().await;
            let pid = said.ok().flatten().and_then(|pid| pid.parse().ok());
            let pid = pid.and_then(Pid::from_raw).expect(NO_PID);
            sessions.push((pid, getsid(Some(pid)).expect(NO_PID)));
        }

        let [(_, first), (redial, own)] = sessions[..] else {
            panic!("{NOT_DIALED}");
        };
        assert_eq!(first, getsid(None).unwrap());
        assert_eq!(own, redial);
        assert_eq!(limits, [HANDSHAKE_TIMEOUT, REDIAL_TIMEOUT]);
        let bridge = format!("-- {HOST} {RUNS_MAKI} attach --stdio");
        let (options, redial) = (SSH_ARGS.join(" "), REDIAL_ARGS.join(" "));
        assert!(options.contains(COMPRESSED));
        assert_eq!(
            fake.calls(),
            [
                format!("-T {options} {bridge} --ask -- {QUOTED_FOLDER} [{USER_ASKPASS}]"),
                format!("-T {options} {redial} {bridge} --redial -- {QUOTED_FOLDER} []"),
            ]
        );
    }

    /// The host's answer to the two calls of a dial.
    fn greet() -> String {
        let info = serde_json::to_string(&HostInfo::default()).unwrap();
        GREET.replace(INFO_PLACEHOLDER, &info)
    }

    /// Each ssh does the next of `acts`, and every later one the last.
    fn in_turn(acts: &[&str]) -> String {
        let (last, first) = acts.split_last().unwrap();
        let first = first.iter().enumerate();
        let first =
            first.map(|(nth, act)| format!("if [ ! -e {nth} ]; then : >{nth}; {act}; fi\n"));
        first.chain([(*last).to_owned()]).collect()
    }

    /// What each ssh had maki do on the host, and whether it had a terminal there.
    fn commands(fake: &FakeSsh) -> Vec<String> {
        let calls = fake.calls().into_iter();
        let options = SSH_ARGS.join(" ");
        calls
            .map(|call| {
                let call = call.replace(&format!(" {options}"), "");
                let call = call.replace(&format!(" -- {HOST} {RUNS_MAKI}"), "");
                call.replace(&format!(" -- {QUOTED_FOLDER} [{USER_ASKPASS}]"), "")
            })
            .collect()
    }

    /// The host starts nothing before its folder has an answer, and that comes from the
    /// plain terminal.
    #[tokio::test]
    async fn an_open_trust_question_is_asked_before_the_second_dial() {
        let fake = FakeSsh::new();
        let up = format!("{}\nread -r _", greet());
        fake.acts(&in_turn(&[ASKS, "exit 0", &up]));

        let _host = connected(true).await.expect(NOT_CONNECTED);

        let question = format!("-t {} trust ask", QUESTION_ARGS.join(" "));
        assert_eq!(
            commands(&fake),
            ["-T attach --stdio --ask", &question, "-T attach --stdio",]
        );
    }

    /// However it goes wrong, no session starts, and nobody is asked over and over.
    #[test_case(&[ASKS, "exit 1"], true, 2 ; "the_question_failed")]
    #[test_case(&[ASKS, "exit 255"], true, 2 ; "ssh_failed_at_the_question")]
    #[test_case(&[ASKS, "exit 0", ASKS], true, 3 ; "a_host_that_asks_forever")]
    #[test_case(&[ASKS], false, 1 ; "a_host_that_asks_uninvited")]
    #[tokio::test]
    async fn a_question_without_an_answer_opens_nothing(
        acts: &[&str],
        can_answer: bool,
        dials: usize,
    ) {
        let fake = FakeSsh::new();
        fake.acts(&in_turn(acts));

        assert!(connected(can_answer).await.is_err(), "{REACHED}");

        let commands = commands(&fake);
        assert_eq!(commands.len(), dials, "{commands:?}");
        assert_eq!(commands[0].ends_with(ASK), can_answer, "{commands:?}");
    }

    /// As when a redial runs out of time while its `ProxyJump` hangs, or maki
    /// exits meanwhile, which runs no destructor. The child of the fake ssh
    /// holds a fifo open, whose reader reads the end once nothing holds it any
    /// more.
    #[test_case(false ; "let_go")]
    #[test_case(true ; "maki_exits")]
    #[tokio::test]
    async fn a_hung_redial_takes_its_children_along(exits: bool) {
        let fake = FakeSsh::new();
        let ssh = dialer();
        let (up, all_gone) = watched(fake.fifo(ALIVE));
        fake.fifo(NEVER);
        fake.acts(&format!(
            "(exec 9>{ALIVE}; read -r _ <{NEVER}) &\nread -r _ <{NEVER}"
        ));
        let dialed = ssh.dial(true).await.expect(NOT_DIALED);
        timeout(GUARD, up).await.expect(NOT_DIALED).unwrap();

        match exits {
            true => hang_up(),
            false => drop(dialed.0),
        }

        let all_gone = timeout(GUARD, all_gone).await;
        assert!(matches!(all_gone, Ok(Ok(true))), "{OUTLIVED}");
    }

    #[test_case(false, "box: no such identity\n" ; "while_it_dials")]
    #[test_case(true, "" ; "never_under_a_drawn_screen")]
    #[tokio::test]
    async fn the_first_ssh_speaks_on_the_terminal(hushed: bool, shown: &str) {
        let mut words = Words {
            host: HOST.to_owned(),
            terminal: Some(Vec::new()),
            hushed: Arc::new(AtomicBool::new(hushed)),
            logged_in: false,
            refusal: None,
            last: None,
        };

        words.listen(&b"\x1b[2Jno such identity\r\n"[..]).await;

        assert_eq!(words.terminal.as_deref(), Some(shown.as_bytes()));
    }

    /// Each line as he types it, whatever the folder is called.
    #[test_case("/srv/app", [
        "ssh -t box '{maki} update'",
        "maki update",
        "ssh -t box '{maki} --remote local:/srv/app'",
        "ssh box '{maki} serve stop /srv/app'",
    ] ; "a_plain_folder")]
    #[test_case("/srv/my app", [
        "ssh -t box '{maki} update'",
        "maki update",
        r"ssh -t box '{maki} --remote '\''local:/srv/my app'\'''",
        r"ssh box '{maki} serve stop '\''/srv/my app'\'''",
    ] ; "a_folder_two_shells_would_split")]
    fn a_host_of_another_wire_names_the_ways_out(folder: &str, commands: [&str; 4]) {
        let said = dialer_by(Way::Ssh(HOST.into()), folder).ways_out();
        let typed = said.lines().filter_map(|line| line.strip_prefix("  "));
        let commands = commands.map(|command| command.replace(THERE_PLACEHOLDER, MAKI_THERE));
        assert_eq!(typed.collect::<Vec<_>>(), commands, "{said}");
    }

    #[test_case(127, "ssh box 'curl -fsSL https://maki.sh/install.sh | sh'" ; "a_host_without_maki_names_the_install_command")]
    #[test_case(126, "ssh box 'curl -fsSL https://maki.sh/install.sh | sh'" ; "one_that_does_not_run")]
    #[test_case(2, "ssh -t box '{maki} update'" ; "one_from_before_the_bridge")]
    #[tokio::test]
    async fn a_host_without_the_bridge_names_the_one_command(code: i32, command: &str) {
        let fake = FakeSsh::new();
        fake.acts(&says(&[NOT_FOUND], code));

        let failed = connected(true).await.err().expect(REACHED).to_string();

        let typed = failed.lines().filter_map(|line| line.strip_prefix("  "));
        let command = command.replace(THERE_PLACEHOLDER, MAKI_THERE);
        assert_eq!(typed.collect::<Vec<_>>(), [command], "{failed}");
        assert_eq!(fake.calls().len(), 1, "{KNOCKED_AGAIN}");
    }

    /// `docker exec` runs no shell, so quotes would be part of the name.
    #[test_case(Engine::Docker ; "docker")]
    #[test_case(Engine::Podman ; "podman")]
    #[tokio::test]
    async fn a_container_gets_the_folder_as_one_argument(engine: Engine) {
        let fake = FakeSsh::new();
        fake.acts("exit 0");
        let dialer = dialer_by(into_container(engine), FOLDER);

        for is_redial in [false, true] {
            run_out(&dialer, is_redial).await;
        }

        let bridge = format!(
            "<{}><exec><-i>{RUNS_IN_BOX}<attach><--stdio>",
            engine.name()
        );
        assert_eq!(
            fake.calls(),
            [
                format!("{bridge}<--ask><--><{FOLDER}>"),
                format!("{bridge}<--redial><--><{FOLDER}>"),
            ]
        );
    }

    #[tokio::test]
    async fn a_container_asks_about_trust_on_a_terminal() {
        let fake = FakeSsh::new();
        let up = format!("{}\nread -r _", greet());
        fake.acts(&in_turn(&[ASKS, "exit 0", &up]));

        let _host = connected_to(CONTAINER, true).await.expect(NOT_CONNECTED);

        let run = |terminal: &str, args: &str| {
            format!("<docker><exec><{terminal}>{RUNS_IN_BOX}{args}<--><{FOLDER}>")
        };
        assert_eq!(
            fake.calls(),
            [
                run("-i", "<attach><--stdio><--ask>"),
                run("-it", "<trust><ask>"),
                run("-i", "<attach><--stdio>"),
            ]
        );
    }

    /// As while it restarts. No login is refused there, whatever its maki says, and podman exits with the code of a failed ssh.
    #[test_case(&says(&[NOT_RUNNING], 1) ; "stopped")]
    #[test_case(&says(&[REFUSED], SSH_FAILED) ; "with_the_words_and_the_code_of_ssh")]
    #[test_case(&says(&[NOT_FOUND], 127) ; "made_anew_without_maki")]
    #[tokio::test]
    async fn a_container_is_dialed_for_as_long_as_it_is_away(act: &str) {
        let fake = FakeSsh::new();
        fake.acts(act);

        let away = run_out(&dialer_by(into_container(Engine::Docker), FOLDER), true).await;

        assert!(
            matches!(away, Some(Unreached::Lost(_))),
            "{TAKEN_FOR_REFUSED}: {away:?}"
        );
    }

    #[test_case(127 ; "one_without_maki")]
    #[test_case(126 ; "one_that_does_not_run")]
    #[test_case(2 ; "one_from_before_the_bridge")]
    #[tokio::test]
    async fn a_container_without_the_bridge_names_how_to_install_it(code: i32) {
        let fake = FakeSsh::new();
        let on_stdout = format!("printf '%s\\r\\n' '{EXEC_FAILED}'\n");
        fake.acts(&(on_stdout + &says(&[], code)));

        let failed = connected_to(CONTAINER, true).await;

        let failed = failed.err().expect(REACHED).to_string();
        let install = into_container(Engine::Docker).install();
        assert!(
            failed.lines().any(|line| line.trim() == install),
            "{failed}"
        );
        assert_eq!(fake.calls().len(), 1, "{KNOCKED_AGAIN}");
    }

    #[test]
    fn a_container_of_another_wire_names_the_ways_out() {
        let way = into_container(Engine::Podman);
        let install = way.install();
        let said = dialer_by(way, "/srv/my app").ways_out();
        let typed = said.lines().filter_map(|line| line.strip_prefix("  "));
        assert_eq!(
            typed.collect::<Vec<_>>(),
            [
                install.as_str(),
                "maki update",
                "podman exec -it box maki --remote 'local:/srv/my app'",
                "podman exec box maki serve stop '/srv/my app'",
            ],
            "{said}"
        );
    }

    #[test_case(HOST, SSH ; "ssh")]
    #[test_case(CONTAINER, "docker" ; "docker")]
    #[tokio::test]
    async fn a_program_that_is_not_installed_is_named(target: &str, program: &str) {
        let fake = FakeSsh::new();
        fs::remove_file(fake.dir.path().join(program)).expect(SETUP_FAILED);

        let failed = connected_to(target, true).await.err().expect(REACHED);

        let failed = format!("{failed:#}");
        assert!(
            failed.contains(&format!("{NOT_STARTED} {program}")),
            "{failed}"
        );
    }

    async fn client() -> Client {
        Client {
            launcher: Launcher::new(PathBuf::new(), []),
            settings: serve::client_settings(true).await.unwrap(),
        }
    }

    /// A TUI whose user can answer a question, or cannot.
    async fn connected(can_answer: bool) -> Result<RemoteHost> {
        connected_to(HOST, can_answer).await
    }

    async fn connected_to(target: &str, can_answer: bool) -> Result<RemoteHost> {
        let (client, target) = (client().await, target.parse::<Target>()?);
        let folder = Path::new(FOLDER);
        client.connect_to_stay(&target, folder, can_answer).await
    }

    /// What a TUI sees: the link that was up is gone for good at the first
    /// refusal, and says why. Nothing any ssh says once it was up reaches
    /// the terminal, where the TUI draws by then.
    #[tokio::test]
    async fn a_client_that_stays_hears_why_ssh_was_refused() {
        let fake = FakeSsh::new();
        let terminal = fake.dir.path().join(TERMINAL);
        dup2_stderr(File::create(&terminal).unwrap()).unwrap();
        let drop_link = fake.fifo(DROP_LINK);
        let greet = greet();
        let refuse = says(&[REFUSED], SSH_FAILED);
        let lost = says(&[LINK_LOST], SSH_FAILED);
        fake.acts(&format!(
            "if [ -e up ]; then {refuse}; fi\n: >up\n{greet}\nread -r _ <{DROP_LINK}\n{lost}"
        ));

        let host = connected(true).await.expect(NOT_CONNECTED);
        let mut link = host.link();
        fs::write(drop_link, "\n").unwrap();
        let gone = timeout(
            GUARD,
            link.wait_for(|link| matches!(link, LinkState::Gone(_))),
        )
        .await;

        let gone = gone.expect(NEVER_GONE).expect(NEVER_GONE).clone();
        let LinkState::Gone(reason) = gone else {
            panic!("{NEVER_GONE}");
        };
        assert!(reason.to_string().contains(REFUSED), "{reason}");
        let shown = fs::read_to_string(terminal).unwrap();
        assert_eq!(shown, "", "{DRAWN_OVER}");
        assert_eq!(fake.calls().len(), 2, "{KNOCKED_AGAIN}");
    }

    #[tokio::test]
    async fn a_first_dial_that_fails_names_the_host() {
        let fake = FakeSsh::new();
        fake.acts(&says(&[TIMED_OUT], SSH_FAILED));

        let failed = connected(true).await;

        let failed = failed.err().expect(REACHED).to_string();
        assert_eq!(failed, format!("{UNREACHABLE} {HOST}"));
        assert_eq!(fake.calls().len(), 1, "{KNOCKED_AGAIN}");
    }
}
