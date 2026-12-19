//! `maki attach`, and how every client of a `maki serve` reaches it: this
//! machine's daemon on its socket, started if need be, another socket of
//! this user, or a host over ssh, which runs `maki attach --stdio` there.

use std::env;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use async_trait::async_trait;
use color_eyre::Result;
use color_eyre::eyre::{Context, Report, eyre};
use maki_acp::daemon::{self, SocketDialer};
use maki_acp::remote_host::{DialedReader, DialedWriter};
use maki_acp::{AttachParams, Dialer, RemoteHost};
use maki_protocol::{ListFilter, SessionApi};
use maki_server::HostSettings;
use tokio::io::{AsyncRead, ReadBuf, join, stdin, stdout};
use tokio::process::{Child, ChildStdout, Command};

use super::serve::{self, ServeSettings};
use super::session;
use crate::claude_stream::{Headless, Host};
use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::remote::Target;
use crate::{print, sdk_mode, setup};

const SSH: &str = "ssh";
/// No tty, so the wire passes untouched, and keepalives, so a dead link is
/// noticed and dialed again rather than waited on for good. No agent, X11
/// or port forwarding, which the daemon and its workers would inherit.
const SSH_ARGS: [&str; 9] = [
    "-T",
    "-a",
    "-x",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];
/// The dial includes the login, which may wait on a password, a second
/// factor or a key touch, and the host's daemon starting cold.
const SSH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Ends ssh's options, so no host name reads as one.
const END_OF_OPTIONS: &str = "--";
/// What runs on the host: the bridge to its daemon, which it starts.
const REMOTE_COMMAND: [&str; 3] = ["maki", "attach", "--stdio"];
const NO_PIPES: &str = "ssh started without its pipes";
const UNREACHABLE: &str = "reach maki serve on";
const THIS_MACHINE: &str = "this machine";
const CWD_GONE: &str = "read the current directory";

/// What a client of `maki serve` starts from.
struct Client {
    /// The env this process started with, before any config could add to
    /// it, which a daemon it starts gets, as `maki serve` does.
    launch_env: Vec<(OsString, OsString)>,
    settings: ServeSettings,
}

impl Client {
    async fn load(no_jit: bool) -> Result<Self> {
        let launch_env = env::vars_os().collect();
        let settings = serve::serve_config(no_jit).await?;
        Ok(Self {
            launch_env,
            settings,
        })
    }

    /// A client that runs a session logs as a session of `here` does.
    fn log_to(&self, here: &Path) {
        setup::init_logging(&self.settings.storage, here);
        setup::init_telemetry(&self.settings.telemetry);
        setup::install_panic_log_hook();
    }

    /// This machine's daemon, started if it is not running.
    async fn local_socket(&self) -> Result<PathBuf> {
        let socket = daemon::socket_path(self.settings.serve.socket.as_deref())?;
        serve::ensure_running(&socket, &self.launch_env).await?;
        Ok(socket)
    }

    /// `None` is this machine's daemon. A socket named by `unix:` is never
    /// started: whoever chose it runs its daemon.
    async fn connect(&self, target: Option<&Target>) -> Result<RemoteHost> {
        let dialer: Arc<dyn Dialer> = match target {
            None => Arc::new(SocketDialer(self.local_socket().await?)),
            Some(Target::Socket(socket)) => Arc::new(SocketDialer(socket.clone())),
            Some(Target::Ssh { host, .. }) => Arc::new(Ssh(host.clone())),
        };
        RemoteHost::connect(dialer, HostSettings::default().feed_capacity)
            .await
            .map_err(|e| {
                let place = target.map_or_else(|| THIS_MACHINE.to_owned(), ToString::to_string);
                Report::new(e).wrap_err(format!("{UNREACHABLE} {place}"))
            })
    }
}

/// `maki attach`: every session the daemon keeps, live or stored. With
/// `--stdio`, the bridge `--remote` runs over ssh, which prints nothing
/// but the wire.
pub async fn run(target: Option<Target>, stdio: bool, json: bool, no_jit: bool) -> Result<()> {
    let client = Client::load(no_jit).await?;
    if stdio {
        let socket = client.local_socket().await?;
        return daemon::bridge(&socket, join(stdin(), stdout())).await;
    }
    let host = client.connect(target.as_ref()).await?;
    let cwd = match target {
        Some(Target::Ssh { folder, .. }) => folder,
        _ => None,
    };
    let filter = ListFilter {
        cwd,
        live_only: false,
    };
    let sessions = host
        .list(filter)
        .await
        .map_err(|e| eyre!(e.describe(&host.info())))?;
    session::list_remote(sessions, json)
}

/// `-p` and the SDK with `--remote`. The host runs the session on its own
/// config, so no local stack is built. `false` when the run ends on an
/// error result.
pub async fn headless(cli: Cli, target: Target) -> Result<bool> {
    let client = Client::load(cli.no_jit).await?;
    let here = env::current_dir().context(CWD_GONE)?;
    client.log_to(&here);
    let interrupt = Interrupt::install();
    // ssh ignores Ctrl+C, so a stop during its login ends the dial here.
    let Ok(host) = interrupt.stop().race(client.connect(Some(&target))).await else {
        interrupt.exit_if_caught();
        return Ok(false);
    };
    let host = host?;
    let cwd = target.folder(&here);
    let run = Headless {
        cli: &cli,
        cwd: &cwd,
        stop: interrupt.stop(),
        host: Host::Remote(Arc::new(host)),
    };
    let answered = match cli.is_sdk_mode() {
        true => sdk_mode::run(&run).await.context("run sdk mode")?,
        false => print::run(&run).await.context("run print mode")?,
    };
    interrupt.exit_if_caught();
    Ok(answered)
}

/// `maki acp --attach`: the editor's sessions run in this machine's `maki
/// serve`, started if need be, so they outlive the editor.
pub async fn acp(cli: Cli) -> Result<()> {
    let client = Client::load(cli.no_jit).await?;
    let here = env::current_dir().context(CWD_GONE)?;
    client.log_to(&here);
    let interrupt = Interrupt::install();
    let host = client.connect(None).await?;
    maki_acp::attach(AttachParams {
        host: Arc::new(host),
        launch_dir: here.canonicalize().unwrap_or(here),
        background: cli.background_wait().is_some(),
        stop: interrupt.stop(),
    })
    .await?;
    interrupt.exit_if_caught();
    Ok(())
}

/// Runs `maki attach --stdio` on a host over ssh, once per dial. What ssh
/// and the host's maki say goes to this process's stderr. ssh shares the
/// terminal, so a password prompt reaches the user, and ignores Ctrl+C, so
/// the link stays up to carry the cancel the signal makes this process send.
struct Ssh(String);

#[async_trait]
impl Dialer for Ssh {
    async fn dial(&self) -> io::Result<(DialedReader, DialedWriter)> {
        let mut command = Command::new(SSH);
        command
            .args(SSH_ARGS)
            .arg(END_OF_OPTIONS)
            .arg(&self.0)
            .args(REMOTE_COMMAND)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        // SAFETY: signal is async-signal-safe, so it is sound in pre_exec.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other(NO_PIPES));
        };
        let reader = SshOutput {
            output,
            _ssh: child,
        };
        Ok((Box::new(reader), Box::new(input)))
    }

    fn handshake_timeout(&self) -> Duration {
        SSH_HANDSHAKE_TIMEOUT
    }
}

/// ssh's output, which holds ssh: once the connection lets go of it, ssh
/// is killed, so a link given up on never leaves one running.
struct SshOutput {
    output: ChildStdout,
    _ssh: Child,
}

impl AsyncRead for SshOutput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.output).poll_read(cx, buf)
    }
}
