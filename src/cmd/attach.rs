//! How the clients of a host reach it: on this machine, by ssh, docker or podman, which run
//! `maki attach --stdio` there, or on a port, whose listener does (`port.rs`). The host of a
//! folder is started when none runs.

use std::env;
use std::fs::File;
use std::io::{self, IsTerminal as _, Write as _};
use std::mem;
use std::path::{self, Path, PathBuf};
use std::pin::{Pin, pin};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use async_trait::async_trait;
use color_eyre::Result;
use color_eyre::eyre::{Context, Report, bail, eyre};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared, try_join_all};
use maki_acp::daemon::{self, HostDialer, Launcher, Place, canonical};
use maki_acp::remote_host::{DialedReader, DialedWriter};
use maki_acp::router::{plain_line, plain_text, quoted};
use maki_acp::{AttachParams, Dialer, RELAYED_ENV, RemoteHost};
use maki_agent::child_guard::sigkill_process_group;
use maki_agent::{CancelToken, UiWaker};
use maki_protocol::{
    ApiError, LinkState, ListFilter, LiveState, SessionApi, SessionId, StartConfig,
};
use maki_server::persist::StorageWriter;
use maki_storage::id::MakiId;
use maki_storage::last_remote::{persist_last_remote, read_last_remote};
use maki_storage::{StateDir, paths};
use maki_ui::{EventLoopParams, Exit, LeftUi, TypedAhead};
use rustix::process::{Pid, Signal, kill_process, setsid};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
    stderr, stdin, stdout,
};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::info;

use super::serve::{self, ClientSettings};
use super::tui::{QUIT_WAIT, read_initial_prompt};
use super::{knock, port};
use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::remote::{Engine, MAKI, MAKI_THERE, Target};
use crate::{project_trust, resume, setup};

const SSH: &str = "ssh";
/// The wire passes untouched.
const WITHOUT_TERMINAL: &str = "-T";
/// For the trust question, which is asked there.
const WITH_TERMINAL: &str = "-t";
/// Keepalives, so a dead link is noticed and dialed again rather than waited on for
/// good. No X11 or port forwarding, which the host would inherit. Whether the agent goes
/// along is for `~/.ssh/config` to say, where it does not by default. Compressed, since
/// a transcript is text and opening a long one waits for the link. Only a network past some
/// 200 Mbit/s is faster than that, by a second or so for 40 MiB.
const SSH_ARGS: [&str; 11] = [
    "-x",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "Compression=yes",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    SSH_CONNECT_TIMEOUT,
];
/// Bounds the TCP connect alone, so a host that drops packets fails a
/// redial in seconds rather than at the handshake deadline.
const SSH_CONNECT_TIMEOUT: &str = "ConnectTimeout=30";
/// A redial comes while the terminal may show a drawn screen, so it asks
/// nothing: `BatchMode` refuses what ssh would have asked, a new host key
/// included, and logs in with no password. It goes through a
/// `ControlMaster` that runs already, and never becomes one: other sessions
/// on it would die with this link. `ControlPersist` would also hide what a
/// `ProxyJump` host says. `VERBOSE` has ssh tell once it is logged in, and
/// keeps a `LogLevel QUIET` of the user from hiding a refusal.
const REDIAL_ARGS: [&str; 8] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPersist=no",
    "-o",
    "LogLevel=VERBOSE",
];
/// Names no program, so no window asks in place of the terminal either. The
/// ssh of a `ProxyJump` reads it too, which gets none of the options, and so does
/// the one that docker runs for a `DOCKER_HOST` on another machine.
const NO_ASKPASS: (&str, &str) = ("SSH_ASKPASS", "");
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
/// The command of docker and podman, and its options for the wire and for a question.
const EXEC: &str = "exec";
const EXEC_STDIO: &str = "-i";
const EXEC_TERMINAL: &str = "-it";
/// A container has no login. What it was started with is all the env there is, and a host
/// takes that whole where no shell is named. One from the image would start over with the
/// `PATH` of `/etc/profile`, without the keys of `docker run -e`.
const NO_LOGIN_SHELL: [&str; 2] = ["-e", "SHELL="];
/// On the `PATH` of about any image, which `~/.local/bin` is not.
const BIN_THERE: &str = "/usr/local/bin";
/// Whether a copy of this maki runs in any container, whatever libc that has. Each release
/// for Linux does.
const IS_STATIC: bool = cfg!(all(target_os = "linux", target_env = "musl"));
/// What ssh says of its own as it goes, which tells nobody why it went.
const PARTING_WORDS: [&str; 2] = ["Transferred: ", "Bytes per second: "];
/// For the last lines of a command that ended, in case something it left behind
/// holds its stderr open.
const LAST_WORDS_TIMEOUT: Duration = Duration::from_secs(1);
const LOGIN_REFUSED: &str = "and by itself maki never asks for a password or a host key. ssh said";
/// A login the host takes and then refuses, as for a locked account, reads like a lost
/// link. This many in a row are no bad luck, and a host may ban who goes on knocking. A
/// host that just started can refuse a few, and the dials are seconds apart by then.
const SHUT_OUT_MAX: u32 = 5;
const SHUT_OUT: &str = "takes the login and hangs up at once";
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
/// Ends the options, so no host name or folder reads as one.
const END_OF_OPTIONS: &str = "--";
/// What maki does there: the bridge to the host of the folder, which it starts.
const BRIDGE_ARGS: [&str; 2] = ["attach", "--stdio"];
/// Has the bridge exit with [`OPEN_QUESTION_EXIT_CODE`] and start nothing while the
/// folder waits for an answer.
const ASK: &str = "--ask";
/// Has the bridge end no host of another wire. Only the first dial may, or two clients of two
/// makis would end each other's in turn, for as long as both run.
const REDIAL: &str = "--redial";
const ASK_ARGS: [&str; 2] = ["trust", "ask"];
/// `EX_CONFIG`, which no shell, ssh, docker or podman exits with by itself.
const OPEN_QUESTION_EXIT_CODE: i32 = 78;
/// What `env`, docker and podman exit with when they cannot run maki, or find none.
const NO_MAKI_EXIT_CODES: [i32; 2] = [126, 127];
/// How a maki from before [`BRIDGE_ARGS`] refuses them.
const USAGE_EXIT_CODE: i32 = 2;
/// Goes on with the shell that runs it.
const INSTALLER: &str = "curl -fsSL https://maki.sh/install.sh |";
/// Ctrl+C at the question, which ends a local maki the same way.
const INTERRUPTED_EXIT_CODE: i32 = 130;
pub(super) const TTY: &str = "/dev/tty";
const OPEN_FAILED: &str = "open the session on";
const RESUME_WITH: &str = "\
    The session goes on there. Results of its background tasks go on to the model and\n\
    cost money. `maki serve stop` on that machine ends it. Resume it:\n\n";
const NO_LAST_TARGET: &str =
    "no session was opened with --remote yet. Name a host, like `maki --remote box`";
const NOT_ASKED: &str = "ask whether to trust the folder on";
const NO_PIPES: &str = "the command of the link started without its pipes";
const NOT_STARTED: &str = "could not start";
const UNREACHABLE: &str = "reach the maki host on";
const NO_EXECUTABLE: &str = "find the maki executable";
const NO_FOLDER: &str =
    "the session has no folder to work in. Name one behind the host, like `box:src/app`";
const NO_STATE_DIR: &str = "resolve state directory";
const NO_HOME: &str = "maki does not know the home of a container, name the folder in full";
const WORKS_AGAIN: &str = "the session works again, so it stays in its folder";
const CWD_GONE: &str = "read the current directory";
/// The process group of a redial the host did not answer yet, 0 for none.
static LOGGING_IN: AtomicI32 = AtomicI32::new(0);
/// The command that runs, 0 for none.
static LINK_PID: AtomicI32 = AtomicI32::new(0);

/// For a process that is about to exit, which runs no destructor. A command the
/// host answered ends with its input, but an ssh that still logs in has no
/// terminal to hang up on it and would try on by itself.
pub fn stop_login() {
    let group = LOGGING_IN.swap(0, Ordering::AcqRel).cast_unsigned();
    if group != 0 {
        sigkill_process_group(group);
    }
}

/// For the TUI as it exits, which said all it had to. An ssh whose network is gone would
/// stay until it noticed that itself.
fn hang_up() {
    if let Some(command) = Pid::from_raw(LINK_PID.swap(0, Ordering::AcqRel)) {
        kill_link(command);
    }
}

/// The terminal as maki found it. An ssh that is killed while it asks for a password
/// leaves it without an echo.
struct TerminalModes(Option<(File, Termios)>);

impl TerminalModes {
    fn now() -> Self {
        let terminal = File::open(TTY).ok();
        Self(terminal.and_then(|terminal| {
            let modes = tcgetattr(&terminal).ok()?;
            Some((terminal, modes))
        }))
    }

    fn restore(self) {
        if let Some((terminal, modes)) = self.0 {
            let _ = tcsetattr(terminal, OptionalActions::Now, &modes);
        }
    }
}

/// A redial leads a group of its own, with the ssh of a `ProxyJump` in it. No group has
/// the pid of the first command.
fn kill_link(command: Pid) {
    sigkill_process_group(command.as_raw_nonzero().get().cast_unsigned());
    let _ = kill_process(command, Signal::KILL);
}

/// What a client of a host starts from.
struct Client {
    launcher: Launcher,
    settings: ClientSettings,
}

impl Client {
    async fn load(no_jit: bool) -> Result<Self> {
        // Before any config could add to the env.
        let launcher = launcher()?;
        let settings = serve::client_settings(no_jit).await?;
        Ok(Self { launcher, settings })
    }

    /// A client that runs a session logs as a session of `here` does.
    fn log_to(&self, here: &Path) {
        setup::init_logging(&self.settings.storage, here);
        setup::init_telemetry(&self.settings.telemetry);
        setup::install_panic_log_hook();
    }

    /// `folder` is canonical.
    fn local_dialer(&self, storage: &StateDir, folder: PathBuf) -> Result<Arc<dyn Dialer>> {
        let place = Place::of(storage, &folder)?;
        let dialer = HostDialer::new(self.launcher.clone(), place, folder);
        Ok(Arc::new(dialer))
    }

    /// For the TUI, which goes on without its host. The command has the terminal until this
    /// returns, so a password prompt of ssh reaches the user, and so does the trust question
    /// of `folder` if he `can_answer`. Nothing it says after that does, so the screen may be
    /// drawn from then on.
    async fn connect_to_stay(
        &self,
        target: &Target,
        folder: &Path,
        can_answer: bool,
    ) -> Result<RemoteHost> {
        let way = match target {
            Target::Local { .. } => {
                let folder = canonical(folder)?;
                let storage = StateDir::resolve().context(NO_STATE_DIR)?;
                if can_answer {
                    self.ask_here(&storage, &folder).await?;
                }
                let dialer = self.local_dialer(&storage, folder)?;
                return reached(target, RemoteHost::connect_to_stay(dialer).await);
            }
            Target::Ssh { host, .. } => Way::Ssh(host.clone()),
            Target::Container { engine, name, .. } => Way::Exec(*engine, name.clone()),
            // It asks no trust question, as it has no terminal there. The chat names the
            // files that stay out.
            Target::Port { address, .. } => {
                let state = StateDir::resolve().context(NO_STATE_DIR)?;
                let dialer = port::open(&state, address, folder).await;
                let dialer = dialer.with_context(|| format!("{UNREACHABLE} {target}"))?;
                return reached(target, RemoteHost::connect_to_stay(Arc::new(dialer)).await);
            }
        };
        let hushed = Arc::new(AtomicBool::new(false));
        let dialer = |asks| {
            let session = SessionFolder {
                path: folder.to_owned(),
                asks,
            };
            let hushed = Arc::clone(&hushed);
            Arc::new(CommandDialer::new(way.clone(), session, hushed))
        };
        let first = dialer(can_answer);
        let dials = Arc::clone(&first);
        let mut connected = RemoteHost::connect_to_stay(dials).await;
        if connected.is_err()
            && let Some(code) = first.unheard().await
        {
            if can_answer && code == OPEN_QUESTION_EXIT_CODE {
                ask_there(&way, folder).await?;
                connected = RemoteHost::connect_to_stay(dialer(false)).await;
            } else if let Some(way_out) = without_a_bridge(&way, code) {
                bail!(way_out);
            }
        }
        let connected = reached(target, connected)?;
        hushed.store(true, Ordering::Release);
        Ok(connected)
    }

    async fn ask_here(&self, storage: &StateDir, folder: &Path) -> Result<()> {
        if project_trust::has_open_question(storage, folder, &self.settings.trust)
            && let Some(root) = project_trust::ask(storage, folder)?
        {
            serve::renew_under(storage, &root).await;
        }
        Ok(())
    }
}

fn launcher() -> Result<Launcher> {
    let executable = env::current_exe().context(NO_EXECUTABLE)?;
    Ok(Launcher::new(executable, env::vars_os()))
}

/// What a command there is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Errand {
    /// The trust question, which needs a terminal there.
    Question,
    /// The bridge, by a command that still has the terminal of this process.
    FirstDial,
    Redial,
}

/// A program that runs the maki of another machine or container, and all that is about that
/// program alone.
#[derive(Clone)]
enum Way {
    /// To this destination.
    Ssh(String),
    /// Into the container of this name.
    Exec(Engine, String),
}

impl Way {
    fn program(&self) -> &'static str {
        match self {
            Self::Ssh(_) => SSH,
            Self::Exec(engine, _) => engine.name(),
        }
    }

    fn host(&self) -> &str {
        let (Self::Ssh(host) | Self::Exec(_, host)) = self;
        host
    }

    /// Runs the maki there on `args` and `folder`. The stdio of a dial is piped.
    fn start(&self, errand: Errand, args: &[&str], folder: &Path) -> io::Result<Child> {
        let program = self.program();
        let is_question = errand == Errand::Question;
        let is_redial = errand == Errand::Redial;
        let mut command = Command::new(program);
        match self {
            Self::Ssh(host) => {
                let terminal = match is_question {
                    true => WITH_TERMINAL,
                    false => WITHOUT_TERMINAL,
                };
                command.arg(terminal).args(SSH_ARGS);
                if is_redial {
                    command.args(REDIAL_ARGS);
                }
                run_maki_of(host, &mut command)
                    .args(args)
                    .args([END_OF_OPTIONS, &quoted(&folder.to_string_lossy())]);
            }
            // No shell reads any of it, so nothing is quoted.
            Self::Exec(_, name) => {
                let terminal = match is_question {
                    true => EXEC_TERMINAL,
                    false => EXEC_STDIO,
                };
                command
                    .args([EXEC, terminal])
                    .args(NO_LOGIN_SHELL)
                    .args([name.as_str(), MAKI])
                    .args(args)
                    .arg(END_OF_OPTIONS)
                    .arg(folder);
            }
        }
        if is_redial {
            let (var, nothing) = NO_ASKPASS;
            command.env(var, nothing);
        }
        if !is_question {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        command.kill_on_drop(true);
        prepare(&mut command, is_redial);
        let named =
            |e: io::Error| io::Error::new(e.kind(), format!("{NOT_STARTED} {program}: {e}"));
        command.spawn().map_err(named)
    }

    /// What a person types here to run the maki there on `args`, `with_terminal` if that
    /// draws or asks.
    fn typed(&self, with_terminal: bool, args: &[&str]) -> String {
        match self {
            Self::Ssh(host) => {
                let asking = asking_ssh();
                let ssh = if with_terminal { asking.as_str() } else { SSH };
                on_host(ssh, host, args)
            }
            Self::Exec(engine, name) => {
                let engine = engine.name();
                let terminal = match with_terminal {
                    true => format!("{EXEC_TERMINAL} "),
                    false => String::new(),
                };
                let args: Vec<String> = args.iter().map(|arg| quoted(arg)).collect();
                let args = args.join(" ");
                format!("{engine} {EXEC} {terminal}{name} {MAKI} {args}")
            }
        }
    }

    /// The command that installs a maki there.
    fn install(&self) -> String {
        match self {
            Self::Ssh(host) => {
                let install = format!("{INSTALLER} sh");
                format!("{SSH} {} {}", quoted(host), quoted(&install))
            }
            Self::Exec(engine, name) => {
                let own = IS_STATIC.then(env::current_exe).and_then(Result::ok);
                install_into(*engine, name, own.as_deref())
            }
        }
    }

    /// A container gets the maki of this side again, as an update needs a network there.
    fn update(&self) -> String {
        match self {
            Self::Ssh(_) => self.typed(true, &["update"]),
            Self::Exec(..) => self.install(),
        }
    }
}

/// Puts a maki into a container, as root. A copy of the `own` one needs no curl, network or
/// shell there, and has the wire of this one.
fn install_into(engine: Engine, name: &str, own: Option<&Path>) -> String {
    let engine = engine.name();
    match own {
        Some(own) => {
            let own = quoted(&own.to_string_lossy());
            format!("{engine} cp {own} {name}:{BIN_THERE}/{MAKI}")
        }
        None => {
            let install = format!("{INSTALLER} MAKI_INSTALL_DIR={BIN_THERE} sh");
            format!("{engine} {EXEC} -u 0 {name} sh -c {}", quoted(&install))
        }
    }
}

/// What to do about a host whose maki ended with `code` before it said a word, if that is
/// for want of a maki that has the bridge.
fn without_a_bridge(way: &Way, code: i32) -> Option<String> {
    let (wrong, command) = match code {
        USAGE_EXIT_CODE => (
            "has a maki that is too old for this one. Update it",
            way.update(),
        ),
        code if NO_MAKI_EXIT_CODES.contains(&code) => {
            ("has no maki that runs. Install it", way.install())
        }
        _ => return None,
    };
    let host = way.host();
    Some(format!(
        "{host} {wrong}:\n  {command}\nThen start maki again"
    ))
}

fn asking_ssh() -> String {
    format!("{SSH} {WITH_TERMINAL}")
}

/// Has `ssh` run the maki of `host` on the arguments that follow. `sh` looks for it, since
/// some login shells cannot read [`MAKI_THERE`], and each takes words in single quotes.
fn run_maki_of<'a>(host: &str, ssh: &'a mut Command) -> &'a mut Command {
    let script = quoted(&format!(r#"exec {MAKI_THERE} "$@""#));
    ssh.args([END_OF_OPTIONS, host, "sh", "-c", &script, MAKI])
}

fn reached(target: &Target, connected: Result<RemoteHost, ApiError>) -> Result<RemoteHost> {
    connected.map_err(|e| Report::new(e).wrap_err(format!("{UNREACHABLE} {target}")))
}

/// The trust question on the plain terminal, by the maki there, before any session
/// starts there. What it answered stands in the store of that host, and only there is it
/// read, so this side has no word to pass on that could be taken for a yes.
async fn ask_there(way: &Way, folder: &Path) -> Result<()> {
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

/// `maki attach --stdio`, the bridge `--remote` runs there, which prints nothing but the
/// wire. If it `asks`, it starts nothing while the folder waits for a trust answer, and
/// only says so by its exit code: it has no terminal to ask on. A host of another wire
/// without work is replaced, but not on a `redial`.
pub async fn bridge(folder: &Path, asks: bool, redial: bool, no_jit: bool) -> Result<()> {
    let launcher = launcher()?;
    // In full ahead of any error, since the client may not know the home here.
    let folder = canonical(&path::absolute(folder)?).context(NO_FOLDER)?;
    let storage = StateDir::resolve().context(NO_STATE_DIR)?;
    if asks {
        let policy = serve::client_settings(no_jit).await?.trust;
        if project_trust::has_open_question(&storage, &folder, &policy) {
            crate::exit(OPEN_QUESTION_EXIT_CODE).await;
        }
    }
    let place = Place::of(&storage, &folder)?;
    let _agent = launcher.lend_agent(&place);
    let host = launcher.reach(&place, &folder, !redial).await?;
    let mut output = stdout();
    // For a listener, which has no other way to know. A client that is gone ends the bridge.
    let _ = output.write_all(&[knock::REACHED]).await;
    let _ = output.flush().await;
    daemon::bridge(host, stdin(), output).await;
    Ok(())
}

/// `--remote`: the TUI on a session of `target`, or of the last one. However it ends, the
/// session and its run go on there. It comes up again as often as the user dials anew from it
/// or moves it to another folder.
pub async fn tui(mut cli: Cli, target: Option<Target>) -> Result<()> {
    let target = match target {
        Some(target) => target,
        None => last_target()?,
    };
    // A refused open names it.
    cli.remote = Some(Some(target.clone()));
    let mut prompt = read_initial_prompt(cli.initial_prompt.take())?;
    let client = Client::load(cli.no_jit).await?;
    let here = env::current_dir().context(CWD_GONE)?;
    client.log_to(&here);
    let interrupt = Interrupt::for_tui();
    let modes = TerminalModes::now();
    let mut rounds = Rounds {
        target,
        host: None,
        moves: None,
        left: None,
    };
    let result = loop {
        // ssh ignores Ctrl+C, so a stop during its login ends the dial here.
        let opening = rounds.open(&client, &cli, &here, interrupt.stop());
        let params = match interrupt.stop().race(opening).await {
            Ok(Ok(params)) => params,
            Ok(Err(error)) => break Err(error),
            Err(_) => {
                rounds.hang_up();
                modes.restore();
                break Ok(());
            }
        };
        let writer = Arc::clone(&params.storage_writer);
        let left = maki_ui::run(params, prompt.take(), typed_ahead(&rounds.target)).await;
        // Of no session, which it would return.
        let _ = writer.shutdown(QUIT_WAIT).await;
        match left.map(|left| rounds.follow(left)) {
            Ok(Ok(Exit::Redial(_))) => {}
            Ok(exit) => break exit.map(drop),
            Err(error) => break Err(error),
        }
    };
    rounds.hang_up();
    if let Some(left) = &rounds.left {
        say(&farewell(&rounds.target, left));
    }
    interrupt.exit_if_caught().await;
    result
}

/// What goes on from one TUI of this process to the next.
struct Rounds {
    target: Target,
    /// The way to the host of `target`. `None` if it takes a dial with the plain terminal.
    host: Option<Arc<RemoteHost>>,
    /// Where `/cd` goes next, as the user typed it.
    moves: Option<String>,
    /// The last TUI, which still has all that the user has to hear if no other one comes up.
    left: Option<LeftUi>,
}

impl Rounds {
    /// The client goes first, or it would dial again as its command ends.
    fn hang_up(&mut self) {
        self.host = None;
        hang_up();
    }

    /// Takes in how a TUI `left`, and returns why. One that never came up changes nothing.
    fn follow(&mut self, mut left: LeftUi) -> Result<Exit> {
        let mut exit = mem::replace(&mut left.exit, Ok(Exit::Quit(0)));
        if !left.tabs.is_empty() {
            self.left = Some(left);
        }
        if let Ok(Exit::Redial(folder)) = &mut exit {
            self.moves = folder.take();
        }
        exit
    }

    async fn open(
        &mut self,
        client: &Client,
        cli: &Cli,
        here: &Path,
        stop: CancelToken,
    ) -> Result<EventLoopParams> {
        let is_first = self.left.is_none();
        let mut alerts = Vec::new();
        if let Some(folder) = self.moves.take()
            && let Err(error) = self.move_to(client, &folder).await
        {
            alerts.push(plain_line(&format!("/cd {folder}: {error:#}")));
        }
        // One that is gone is for good. Any other one is kept over a `/cd` that failed.
        let is_gone = |host: &Arc<RemoteHost>| matches!(*host.link().borrow(), LinkState::Gone(_));
        let host = match self.host.take().filter(|host| !is_gone(host)) {
            Some(host) => host,
            None => self.dial(client, here).await?,
        };
        self.host = Some(Arc::clone(&host));
        let host_name = self.target.host().to_owned();
        let failed = || format!("{OPEN_FAILED} {host_name}");
        let cwd = host.folder().await.with_context(failed)?;
        let (tabs, focused) = match &self.left {
            Some(left) => {
                let tabs = left.tabs.iter();
                let opening = tabs.map(|tab| resume::reopen(&*host, tab, host.open(tab.resume())));
                let opened = try_join_all(opening).await.with_context(failed)?;
                let (tabs, lost): (Vec<_>, Vec<_>) = opened.into_iter().unzip();
                alerts.extend(left.unsent.iter().cloned());
                alerts.extend(lost.into_iter().flatten());
                (tabs, left.focused)
            }
            None => {
                let config = StartConfig {
                    model: cli.model.clone(),
                    yolo: cli.yolo.then_some(true),
                    ..StartConfig::default()
                };
                let opened = resume::open(&*host, cli, &cwd, maki_ui::tab_policy(), config);
                let opened = opened.await.with_context(failed)?;
                alerts.extend(opened.notice);
                (vec![opened.info.into()], 0)
            }
        };
        self.target = self.target.at(&cwd);
        let state = StateDir::resolve().context(NO_STATE_DIR)?;
        persist_last_remote(&state, &self.target.to_string());
        let ClientSettings { storage, ui, .. } = &client.settings;
        // For what is of no session, as no file of one is here.
        let writer = StorageWriter::new(state.clone(), unbounded_channel().0);
        Ok(EventLoopParams {
            link: Arc::clone(&host) as _,
            host,
            host_name: Some(host_name),
            own_host: None,
            asks: unbounded_channel().1,
            waker: UiWaker::default(),
            tabs,
            focused,
            needs_login: false,
            pick_session: is_first && matches!(cli.resume, Some(None)),
            exit_on_done: false,
            background_wait: None,
            asked_yolo: is_first && cli.yolo,
            asked_model: cli.model.clone().filter(|_| is_first),
            startup_warnings: Vec::new(),
            startup_notice: None,
            startup_alert: alerts
                .into_iter()
                .reduce(|shown, next| format!("{shown}\n\n{next}")),
            storage: state,
            storage_writer: Arc::new(writer),
            ui_config: ui.clone(),
            input_history_size: storage.input_history_size,
            max_log_bytes: storage.max_log_bytes,
            stop,
        })
    }

    async fn dial(&self, client: &Client, here: &Path) -> Result<Arc<RemoteHost>> {
        if self.left.is_some() {
            let target = plain_line(&self.target.to_string());
            say(&format!("{MAKI}: connecting to {target} again\n"));
        }
        // `here` has its links resolved, so the home needs that too.
        let home = paths::home().and_then(|home| canonical(&home).ok());
        let folder = self.target.folder(here, home.as_deref());
        let host = client.connect_to_stay(&self.target, &folder, can_answer());
        Ok(Arc::new(host.await?))
    }

    /// `/cd`, which the UI lets through with one tab only. The host of the other folder has to
    /// answer before the one here lets go of the session, so on an error nothing changed.
    async fn move_to(&mut self, client: &Client, folder: &str) -> Result<()> {
        let tab = self.left.as_mut().and_then(|left| left.tabs.first_mut());
        let (Some(tab), Some(host)) = (tab, &self.host) else {
            return Ok(());
        };
        let there = self.target.moved(&tab.cwd, folder);
        let there = there.ok_or_else(|| eyre!(NO_HOME))?;
        let named = there.folder(&tab.cwd, None);
        let next = client.connect_to_stay(&there, &named, can_answer()).await?;
        let cwd = next.folder().await?;
        if cwd == tab.cwd {
            return Ok(());
        }
        let live = ListFilter {
            live_only: true,
            ..ListFilter::default()
        };
        let mut live = host.list(live).await?.into_iter();
        let is_it = |id: &SessionId| id.0.parse::<MakiId>().is_ok_and(|id| id == tab.id);
        if let Some(session) = live.find(|session| is_it(&session.id)) {
            // Another client had the time for it, as the login can take long.
            if session.state.is_some_and(|state| state != LiveState::Idle) {
                bail!(WORKS_AGAIN);
            }
            host.close(session.id).await?;
        }
        tab.cwd.clone_from(&cwd);
        self.target = there.at(&cwd);
        self.host = Some(Arc::new(next));
        Ok(())
    }
}

/// Whether the trust question can be asked, where a local start would ask it.
fn can_answer() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// A host of this machine has no word on the plain terminal. Any other one can ask for a
/// password there, by the banner of ssh, the stderr of a container or what a port warns of, and
/// in the input it would get the answer. A kept login or secret does not change that.
fn typed_ahead(target: &Target) -> TypedAhead {
    match target {
        Target::Local { .. } => TypedAhead::Keep,
        Target::Ssh { .. } | Target::Container { .. } | Target::Port { .. } => TypedAhead::Forget,
    }
}

/// Says which one it is, as the user did not.
fn last_target() -> Result<Target> {
    let state = StateDir::resolve().context(NO_STATE_DIR)?;
    let last = read_last_remote(&state).and_then(|target| target.parse::<Target>().ok());
    let Some(target) = last else {
        bail!(NO_LAST_TARGET);
    };
    // The host named the folder.
    let opening = plain_line(&target.to_string());
    say(&format!("{MAKI}: opening {opening}\n"));
    Ok(target)
}

/// What the user reads once the screen is his again.
fn farewell(target: &Target, left: &LeftUi) -> String {
    let mut said: String = left.untold().map(|untold| said_by(MAKI, &untold)).collect();
    let commands = left.worth_a_return().map(|tab| {
        let command = target.resume_command(&tab.id.to_string(), &tab.cwd);
        format!("  {command}\n")
    });
    let commands: String = commands.collect();
    if !commands.is_empty() {
        said += RESUME_WITH;
        said += &commands;
    }
    said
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

/// `maki acp --attach`: the editor's sessions run in the host of their folder, so they
/// outlive the editor.
pub async fn acp(cli: Cli) -> Result<()> {
    // Taken before any `.env` loads, as for `maki acp` without a host.
    let child_env = env::vars_os().collect();
    let client = Client::load(cli.no_jit).await?;
    let here = canonical(&env::current_dir().context(CWD_GONE)?)?;
    client.log_to(&here);
    let interrupt = Interrupt::install();
    let storage = StateDir::resolve().context(NO_STATE_DIR)?;
    maki_acp::attach(AttachParams {
        dialer: client.local_dialer(&storage, here.clone())?,
        launch_dir: here,
        child_env,
        relay: env::var_os(RELAYED_ENV).is_none(),
        background: cli.background_wait().is_some(),
        stop: interrupt.stop(),
    })
    .await?;
    interrupt.exit_if_caught().await;
    Ok(())
}

/// Runs `maki attach --stdio` there by a command, once per dial.
///
/// The first dial is the user's: the command shares the terminal, so a password
/// prompt of ssh reaches them, and what it and the host's maki say goes to this
/// process's stderr, as plain text. It ignores Ctrl+C, which is for this
/// process to act on.
///
/// Every later dial has no terminal at all, and what it says goes to the
/// log. The login of ssh is over only after [`Dialer::dial`] returned, so a
/// refused one fails the next dial, and every one after it, without another ssh.
struct CommandDialer {
    way: Way,
    session: SessionFolder,
    /// Set once the terminal is no longer the first command's to write to.
    hushed: Arc<AtomicBool>,
    /// How the last command ended, once it did. `None` before the first dial.
    last: Mutex<Option<Shared<BoxFuture<'static, Heard>>>>,
    /// How often in a row the host took the login and hung up.
    shut_out: AtomicU32,
}

struct SessionFolder {
    path: PathBuf,
    /// Whether the first dial may end at the trust question of the folder. No other one
    /// does: it has no terminal, so the host goes on without an answer.
    asks: bool,
}

/// How one command ended. What it says of a login counts for ssh alone.
#[derive(Clone, Default)]
struct Heard {
    /// What it exited with, if the host never said a word.
    unheard: Option<i32>,
    /// The refusal of a login that no later try gets through without a person.
    refusal: Option<String>,
    /// The host answered, so the login worked.
    answered: bool,
    /// ssh was logged in, and it was over before the host said a word.
    shut_out: bool,
    last_words: Option<String>,
}

impl CommandDialer {
    fn new(way: Way, session: SessionFolder, hushed: Arc<AtomicBool>) -> Self {
        Self {
            way,
            session,
            hushed,
            last: Mutex::default(),
            shut_out: AtomicU32::new(0),
        }
    }

    /// See [`Heard::unheard`].
    async fn unheard(&self) -> Option<i32> {
        self.last()?.await.unheard
    }

    fn last(&self) -> Option<Shared<BoxFuture<'static, Heard>>> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Why no other dial may follow the command that ended as `heard`. A container has no
    /// login and bans nobody, and one that restarts refuses for as long as that takes.
    fn gives_up_on(&self, heard: Heard) -> Option<String> {
        let Way::Ssh(host) = &self.way else {
            return None;
        };
        if let Some(refusal) = heard.refusal {
            return Some(format!(
                "ssh could not log in to {host} again, {LOGIN_REFUSED}: {refusal}"
            ));
        }
        if heard.answered {
            self.shut_out.store(0, Ordering::Relaxed);
        }
        if !heard.shut_out || self.shut_out.fetch_add(1, Ordering::Relaxed) + 1 < SHUT_OUT_MAX {
            return None;
        }
        let said = heard.last_words.map(|words| format!(". ssh said: {words}"));
        let said = said.unwrap_or_default();
        Some(format!(
            "{host} {SHUT_OUT}, {SHUT_OUT_MAX} times in a row{said}"
        ))
    }
}

/// The command leaves Ctrl+C to this process. A `detached` one gets no terminal: neither it
/// nor the ssh of a `ProxyJump` can prompt on one or read its keys.
fn prepare(command: &mut Command, detached: bool) {
    // SAFETY: signal and setsid are async-signal-safe, so they are sound in pre_exec.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            if detached {
                setsid()?;
            }
            Ok(())
        });
    }
}

#[async_trait]
impl Dialer for CommandDialer {
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
        let last = self.last();
        let redial = last.is_some();
        if let Some(last) = last
            && let Some(why) = self.gives_up_on(last.await)
        {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        }
        let errand = match redial {
            true => Errand::Redial,
            false => Errand::FirstDial,
        };
        let SessionFolder { path, asks } = &self.session;
        let mut args = BRIDGE_ARGS.to_vec();
        args.extend((*asks && !redial).then_some(ASK));
        args.extend(redial.then_some(REDIAL));
        let mut command = self.way.start(errand, &args, path)?;
        let (Some(input), Some(output), Some(errors)) = (
            command.stdin.take(),
            command.stdout.take(),
            command.stderr.take(),
        ) else {
            return Err(io::Error::other(NO_PIPES));
        };
        if let Some(pid) = command.id() {
            LINK_PID.store(pid.cast_signed(), Ordering::Release);
            if redial {
                LOGGING_IN.store(pid.cast_signed(), Ordering::Release);
            }
        }
        let words = Words {
            host: self.way.host().to_owned(),
            terminal: (!redial).then(stderr),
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
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(heard);
        let reader = CommandOutput {
            output,
            answered: false,
            command: Some((command, ended)),
        };
        Ok((Box::new(reader), Box::new(input)))
    }

    fn handshake_timeout(&self) -> Duration {
        match self.last() {
            None => HANDSHAKE_TIMEOUT,
            Some(_) => REDIAL_TIMEOUT,
        }
    }

    fn probe_interval(&self) -> Option<Duration> {
        Some(PROBE_INTERVAL)
    }

    async fn last_words(&self) -> Option<String> {
        self.last()?.await.last_words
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

/// What a person types here to run the maki of `host` on `args`: one shell reads them there,
/// and the one here reads what is typed.
fn on_host(ssh: &str, host: &str, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|arg| quoted(arg)).collect();
    let command = format!("{MAKI_THERE} {}", args.join(" "));
    format!("{ssh} {} {}", quoted(host), quoted(&command))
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
        let Ok(Ended {
            mut command,
            answered,
        }) = end.await
        else {
            return (false, None);
        };
        // `None` for one that was killed.
        let code = command.wait().await.ok().and_then(|status| status.code());
        (answered, code.filter(|_| !answered))
    };
    let (answered, unheard) = {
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
        answered,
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
/// is killed, so a link given up on never leaves one running.
struct CommandOutput {
    output: ChildStdout,
    answered: bool,
    command: Option<(Child, oneshot::Sender<Ended>)>,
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
            LOGGING_IN.store(0, Ordering::Release);
        }
        polled
    }
}

impl Drop for CommandOutput {
    fn drop(&mut self) {
        let Some((mut command, ended)) = self.command.take() else {
            return;
        };
        // Nobody waited on it yet, so its pid is still its own, and one that already
        // ended keeps its exit status.
        if let Some(pid) = command
            .id()
            .and_then(|pid| Pid::from_raw(pid.cast_signed()))
        {
            kill_link(pid);
        }
        let _ = command.start_kill();
        LOGGING_IN.store(0, Ordering::Release);
        if let Some(pid) = command.id() {
            // A later one may run by now.
            let (own, none) = (pid.cast_signed(), 0);
            let _ = LINK_PID.compare_exchange(own, none, Ordering::AcqRel, Ordering::Relaxed);
        }
        let answered = self.answered;
        let _ = ended.send(Ended { command, answered });
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs::{self, File, Permissions};
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command as StdCommand;
    use std::thread;

    use maki_protocol::HostInfo;
    use maki_providers::test_support::isolated_home;
    use maki_server::persist::Draft;
    use maki_ui::TabLeft;
    use rustix::process::getsid;
    use rustix::stdio::dup2_stderr;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const COMPRESSED: &str = "-o Compression=yes";
    const HOST: &str = "box";
    const CONTAINER: &str = "docker://box";
    /// Each argument by itself, with the bridge and its flags in between.
    const RUNS_IN_BOX: &str = "<-e><SHELL=><box><maki>";
    /// How the fake ssh and the fake docker note what they got.
    const NOTES_WORDS: &str = r#"echo "$* [$SSH_ASKPASS]""#;
    const NOTES_ARGS: &str = r#"printf '<%s>' "${0##*/}" "$@"; echo"#;
    /// As the shell of the host gets it, which must read it as one word again.
    const FOLDER: &str = "/srv/it's; reboot #";
    const QUOTE_BEHIND_BACKSLASH: &str = r"/srv/ \'; reboot #";
    const QUOTED_FOLDER: &str = r"'/srv/it'\''s; reboot #'";
    /// What goes in front of the arguments of the maki there.
    const RUNS_MAKI: &str =
        r#"sh -c 'exec env PATH="$PATH"":$HOME/.local/bin:$HOME/.cargo/bin" maki "$@"' maki"#;
    const THERE_PLACEHOLDER: &str = "{maki}";
    const PATH_VAR: &str = "PATH";
    const HOME_VAR: &str = "HOME";
    const BIN: &str = "bin";
    const INSTALLED: &str = ".local/bin";
    const TOOLS: [&str; 2] = ["/bin/sh", "/usr/bin/env"];
    const SAYS_ITS_ARGS: &str = "#!/bin/sh\necho \"$@\"\n";
    const CALLS: &str = "calls";
    const USER_ASKPASS: &str = "window";
    const ACT: &str = "act";
    const ALIVE: &str = "alive";
    const NEVER: &str = "never";
    const MISSING: &str = "no/such/folder";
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
    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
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
    async fn run_out(ssh: &CommandDialer) {
        let (mut reader, _input) = ssh.dial().await.expect(NOT_DIALED);
        let _ = reader.read_to_end(&mut Vec::new()).await;
    }

    fn says(lines: &[&str], code: i32) -> String {
        let said: String = lines
            .iter()
            .map(|line| format!("printf '%s\\r\\n' '{line}' >&2\n"))
            .collect();
        format!("{said}exit {code}")
    }

    /// Once refused, no dial starts another ssh.
    #[test_case(&says(&[REFUSED], SSH_FAILED), REFUSED ; "no_way_to_log_in")]
    #[test_case(&says(&[HOST_KEY], SSH_FAILED), HOST_KEY ; "unknown_or_changed_host_key")]
    #[test_case(&says(&[TOO_MANY], SSH_FAILED), TOO_MANY ; "too_many_keys")]
    #[test_case(&says(&[REFUSED, JUMP_CLOSED], SSH_FAILED), REFUSED ; "a_jump_host_refuses")]
    #[test_case(&says(&[JUMP_LOGGED_IN, REFUSED], SSH_FAILED), REFUSED ; "refused_behind_a_jump_host")]
    #[test_case(&says(&[REFUSED_BY_OLD_SSH], SSH_FAILED), REFUSED_BY_OLD_SSH ; "refused_by_an_old_ssh")]
    #[tokio::test]
    async fn a_refused_redial_is_the_last_one(act: &str, reason: &str) {
        let fake = FakeSsh::new();
        let ssh = dialer();
        fake.acts("exit 0");
        run_out(&ssh).await;
        fake.acts(act);
        run_out(&ssh).await;

        for _ in 0..2 {
            let refused = ssh.dial().await.err().expect(NOT_REFUSED);
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
            assert!(refused.to_string().contains(reason), "{refused}");
        }
        assert_eq!(fake.calls().len(), 2, "{KNOCKED_AGAIN}");
    }

    #[test_case(&says(&[TIMED_OUT], SSH_FAILED) ; "no_route")]
    #[test_case(&says(&[NO_NAME], SSH_FAILED) ; "no_name")]
    #[test_case(&says(&[JUMP_CLOSED], SSH_FAILED) ; "hung_up_on")]
    #[test_case(&says(&[BANNER_KEYS, BANNER_DENIED, TIMED_OUT], SSH_FAILED) ; "lost_after_a_banner")]
    #[test_case(&says(&[LOGGED_IN_LINE, PROFILE_REFUSED, LINK_LOST], SSH_FAILED) ; "lost_after_the_login")]
    #[test_case(&format!("echo; {}", says(&[PROFILE_REFUSED, LINK_LOST], SSH_FAILED)) ; "lost_after_the_host_spoke")]
    #[test_case(&says(&[NOT_RUNNABLE], 126) ; "the_host_cannot_run_maki")]
    #[test_case(&says(&[PROFILE_REFUSED], 127) ; "the_host_has_no_maki")]
    #[tokio::test]
    async fn a_lost_link_is_dialed_again(act: &str) {
        let fake = FakeSsh::new();
        let ssh = dialer();
        fake.acts("exit 0");
        run_out(&ssh).await;
        fake.acts(act);
        run_out(&ssh).await;

        let again = ssh.dial().await;

        assert!(again.is_ok(), "{TAKEN_FOR_REFUSED}: {:?}", again.err());
    }

    /// As when the account is locked after the key, or the host has no maki any more. One the
    /// host answered in between starts the count over, and no route to it counts for nothing.
    #[test_case(&says(&[LOGGED_IN_LINE, CLOSED], SSH_FAILED), CLOSED ; "refused_after_the_login")]
    #[test_case(&says(&[NOT_FOUND], 127), NOT_FOUND ; "without_maki")]
    #[tokio::test]
    async fn a_host_that_hangs_up_on_each_login_is_given_up_on(act: &str, reason: &str) {
        let fake = FakeSsh::new();
        let ssh = dialer();
        fake.acts("echo");
        run_out(&ssh).await;
        fake.acts(act);
        for _ in 1..SHUT_OUT_MAX {
            run_out(&ssh).await;
        }
        fake.acts("echo");
        run_out(&ssh).await;
        fake.acts(&says(&[TIMED_OUT], SSH_FAILED));
        run_out(&ssh).await;
        fake.acts(act);
        for _ in 0..SHUT_OUT_MAX {
            run_out(&ssh).await;
        }
        let dialed = fake.calls().len();

        let refused = ssh.dial().await.err().expect(NOT_REFUSED);

        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert!(refused.to_string().contains(reason), "{refused}");
        assert_eq!(fake.calls().len(), dialed, "{KNOCKED_AGAIN}");
    }

    /// The status bar shows it for as long as the host is away.
    #[test_case(&says(&[TIMED_OUT], SSH_FAILED), Some(TIMED_OUT) ; "its_error")]
    #[test_case(&says(&[LOGGED_IN_LINE, LINK_LOST, PARTED], SSH_FAILED), Some(LINK_LOST) ; "without_its_statistics")]
    #[test_case("exit 0", None ; "nothing_said")]
    #[tokio::test]
    async fn the_last_words_of_ssh_say_what_is_wrong(act: &str, words: Option<&str>) {
        let fake = FakeSsh::new();
        let ssh = dialer();
        fake.acts(act);
        run_out(&ssh).await;
        assert_eq!(ssh.last_words().await.as_deref(), words);
    }

    /// An ssh whose network is gone stays for long after its input ended.
    #[tokio::test]
    async fn no_ssh_outlives_the_tui() {
        let fake = FakeSsh::new();
        let ssh = dialer();
        fake.fifo(NEVER);
        let alive = fake.fifo(ALIVE);
        fake.acts(&format!("exec 9>{ALIVE}; read -r _ <{NEVER}"));
        let (opened, up) = oneshot::channel();
        let (gone, all_gone) = oneshot::channel();
        thread::spawn(move || {
            let mut alive = File::open(alive).expect(SETUP_FAILED);
            let _ = opened.send(());
            gone.send(alive.read_to_end(&mut Vec::new()).is_ok())
        });
        let _dialed = ssh.dial().await.expect(NOT_DIALED);
        timeout(GUARD, up).await.expect(NOT_DIALED).unwrap();

        hang_up();

        let all_gone = timeout(GUARD, all_gone).await;
        assert!(matches!(all_gone, Ok(Ok(true))), "{OUTLIVED}");
    }

    #[test]
    fn the_user_reads_how_to_come_back_and_what_never_left() {
        let left = |is_worth_a_return, unsent: &[&str]| LeftUi {
            tabs: vec![TabLeft {
                id: SESSION.parse().unwrap(),
                cwd: PathBuf::from("/srv/\x1b'; reboot #"),
                config: StartConfig::default(),
                draft: Draft::default(),
                input: None,
                has_messages: is_worth_a_return,
                is_worth_a_return,
            }],
            focused: 0,
            unsent: unsent.iter().map(|&unsent| unsent.to_owned()).collect(),
            exit: Ok(Exit::Quit(0)),
        };
        assert_eq!(farewell(&target(), &left(false, &[])), "");
        let said = farewell(&target(), &left(true, &["Not sent: \x1b[2Jhi"]));
        assert_eq!(
            said,
            format!(
                "maki: Not sent: hi\n{RESUME_WITH}  maki --remote '{HOST}:/srv/; reboot #' -r {SESSION}\n"
            )
        );
    }

    #[test_case("local", TypedAhead::Keep ; "here")]
    #[test_case("local:/srv/app", TypedAhead::Keep ; "here_in_another_folder")]
    #[test_case(HOST, TypedAhead::Forget ; "over_ssh")]
    #[test_case(CONTAINER, TypedAhead::Forget ; "in_a_container")]
    #[test_case("maki://box", TypedAhead::Forget ; "at_a_port")]
    fn another_machine_gets_nothing_typed_ahead(target: &str, expected: TypedAhead) {
        assert_eq!(typed_ahead(&target.parse().unwrap()), expected);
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
        let mut limits = vec![ssh.handshake_timeout()];
        for _ in 0..2 {
            let (reader, _input) = ssh.dial().await.expect(NOT_DIALED);
            // Its drop kills ssh, and macOS tells no session of a dead process.
            let mut output = BufReader::new(reader).lines();
            let said = output.next_line().await;
            let pid = said.ok().flatten().and_then(|pid| pid.parse().ok());
            let pid = pid.and_then(Pid::from_raw).expect(NO_PID);
            sessions.push((pid, getsid(Some(pid)).expect(NO_PID)));
            limits.push(ssh.handshake_timeout());
        }

        let [(_, first), (redial, own)] = sessions[..] else {
            panic!("{NOT_DIALED}");
        };
        assert_eq!(first, getsid(None).unwrap());
        assert_eq!(own, redial);
        assert_eq!(limits, [HANDSHAKE_TIMEOUT, REDIAL_TIMEOUT, REDIAL_TIMEOUT]);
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

    #[test_case(FOLDER ; "a_quote")]
    #[test_case(QUOTE_BEHIND_BACKSLASH ; "a_quote_behind_a_backslash")]
    #[test_case("/srv/$(reboot)`reboot`/a\nb\\" ; "substitutions_and_a_newline")]
    #[test_case("/srv/app" ; "a_plain_one")]
    fn a_folder_reaches_the_host_as_one_word(folder: &str) {
        let command = format!("printf '[%s]' {}", quoted(folder));
        let said = StdCommand::new("/bin/sh").args(["-c", &command]).output();
        let said = String::from_utf8(said.unwrap().stdout).unwrap();
        assert_eq!(said, format!("[{folder}]"));
    }

    /// fish ends no string at a quote behind a backslash, so none may stand in one.
    #[test]
    fn no_backslash_stands_inside_of_quotes() {
        let quoted = quoted(QUOTE_BEHIND_BACKSLASH);
        assert_eq!(quoted, r"'/srv/ '\\''\''; reboot #'");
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
                let call = call.replace(&format!(" {options} -- {HOST} {RUNS_MAKI}"), "");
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

        assert_eq!(
            commands(&fake),
            [
                "-T attach --stdio --ask",
                "-t trust ask",
                "-T attach --stdio",
            ]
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
        fake.acts("exit 0");
        run_out(&ssh).await;
        let alive = fake.fifo(ALIVE);
        fake.fifo(NEVER);
        fake.acts(&format!(
            "(exec 9>{ALIVE}; read -r _ <{NEVER}) &\nread -r _ <{NEVER}"
        ));
        let (opened, up) = oneshot::channel();
        let (gone, all_gone) = oneshot::channel();
        thread::spawn(move || {
            let mut alive = File::open(alive).expect(SETUP_FAILED);
            let _ = opened.send(());
            gone.send(alive.read_to_end(&mut Vec::new()).is_ok())
        });
        let dialed = ssh.dial().await.expect(NOT_DIALED);
        timeout(GUARD, up).await.expect(NOT_DIALED).unwrap();

        match exits {
            true => stop_login(),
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

        run_out(&dialer).await;
        run_out(&dialer).await;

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

    /// As while it restarts. No login is refused there, whatever its maki says and however
    /// often, and podman exits with the code of a failed ssh.
    #[test_case(&says(&[NOT_RUNNING], 1) ; "stopped")]
    #[test_case(&says(&[REFUSED], SSH_FAILED) ; "with_the_words_and_the_code_of_ssh")]
    #[test_case(&says(&[NOT_FOUND], 127) ; "made_anew_without_maki")]
    #[tokio::test]
    async fn a_container_is_dialed_for_as_long_as_it_is_away(act: &str) {
        let fake = FakeSsh::new();
        let dialer = dialer_by(into_container(Engine::Docker), FOLDER);
        fake.acts("echo");
        run_out(&dialer).await;
        fake.acts(act);
        for _ in 0..SHUT_OUT_MAX {
            run_out(&dialer).await;
        }

        let again = dialer.dial().await;

        assert!(again.is_ok(), "{TAKEN_FOR_REFUSED}: {:?}", again.err());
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

    #[test_case(Some("/opt/my bin/maki"), "docker cp '/opt/my bin/maki' box:/usr/local/bin/maki" ; "by_a_copy_of_this_one")]
    #[test_case(None, "docker exec -u 0 box sh -c 'curl -fsSL https://maki.sh/install.sh | MAKI_INSTALL_DIR=/usr/local/bin sh'" ; "by_the_installer")]
    fn maki_gets_into_a_container(own: Option<&str>, expected: &str) {
        let install = install_into(Engine::Docker, HOST, own.map(Path::new));
        assert_eq!(install, expected);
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

    /// Both what a dial runs and what a person types, by the login shell of a host whose
    /// `PATH` has the tools of the system alone. A shell that is not installed is skipped.
    #[test_case("/bin/sh" ; "sh")]
    #[test_case("/usr/bin/zsh" ; "zsh")]
    #[test_case("/usr/bin/fish" ; "fish")]
    #[test_case("/usr/bin/tcsh" ; "tcsh")]
    fn maki_is_found_where_it_gets_installed(shell: &str) {
        if !Path::new(shell).exists() {
            return;
        }
        let home = TempDir::new().unwrap();
        let [bin, installed] = [BIN, INSTALLED].map(|dir| home.path().join(dir));
        fs::create_dir(&bin).unwrap();
        for tool in TOOLS {
            symlink(tool, bin.join(Path::new(tool).file_name().unwrap())).unwrap();
        }
        fs::create_dir_all(&installed).unwrap();
        let maki = installed.join(MAKI);
        fs::write(&maki, SAYS_ITS_ARGS).unwrap();
        fs::set_permissions(&maki, Permissions::from_mode(EXECUTABLE_MODE)).unwrap();
        let mut dial = Command::new(SSH);
        run_maki_of(HOST, &mut dial).args(BRIDGE_ARGS);
        let dialed = dial.as_std().get_args().map(|arg| arg.to_str().unwrap());
        // Behind the `--` and the host.
        let dialed: Vec<&str> = dialed.skip(2).collect();
        let typed = shell_words::split(&on_host(SSH, HOST, &BRIDGE_ARGS)).unwrap();

        for command in [dialed.join(" "), typed[2..].join(" ")] {
            let ran = StdCommand::new(shell)
                .args(["-c", &command])
                .env_clear()
                .env(HOME_VAR, home.path())
                .env(PATH_VAR, &bin)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&ran.stdout);
            assert_eq!(said.trim_end(), BRIDGE_ARGS.join(" "), "{ran:?}");
        }
    }

    #[tokio::test]
    async fn a_folder_that_is_missing_there_is_named_in_full() {
        let missing = env::current_dir().unwrap().join(MISSING);

        let failed = bridge(Path::new(MISSING), false, false, true).await;

        let failed = format!("{:#}", failed.unwrap_err());
        assert!(failed.contains(NO_FOLDER), "{failed}");
        assert!(failed.contains(&*missing.to_string_lossy()), "{failed}");
    }

    async fn client() -> Client {
        Client {
            launcher: Launcher::new(PathBuf::new(), []),
            settings: serve::client_settings(true).await.unwrap(),
        }
    }

    fn target() -> Target {
        HOST.parse().unwrap()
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
