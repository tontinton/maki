//! The host's side of `--remote`, with the real binary on both ends. A fake
//! `ssh` first on `PATH` runs the host's `maki attach --stdio` on this
//! machine, under the sandbox's home and a runtime dir of its own, behind two
//! `cat`s that stand in for the network, which a test kills to drop the link.
//! Only the TUI goes there ([`crate::remote_tui`]).

use std::env;
use std::ffi::OsString;
use std::fs::{self, Permissions};
use std::iter;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use tempfile::TempDir;
use test_case::test_case;

use crate::harness::{BINARY, HOME_VAR, PATH_VAR, Peer, Sandbox, provider_env};
use crate::scripted_provider::ScriptedProvider;
use crate::sdk::SDK_ARGS;

pub const HOST: &str = "box";
pub const REMOTE_FLAG: &str = "--remote";
const PROMPT: &str = "Say hi";
const INSTEAD: &str = "`ssh box maki -p`";

/// ssh as `maki --remote` runs it: its options, `--` and the host are
/// dropped, and the rest runs through the login shell, as sshd runs it, whose
/// exit code is ssh's. With `-t` it gets the terminal. Else the command's stdio
/// goes through two `cat`s, the link, whose pids `relay` names, and its stderr
/// to a log of the link, so nothing left of one holds a pipe the test reads to
/// its end.
const FAKE_SSH: &str = r#"#!/bin/sh
set -eu
echo "@BANNER@" >&2
terminal=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --) shift; break ;;
        -t) terminal=yes; shift ;;
        -[BbcDEeFIiJLlmOoPpQRSWw]) shift 2 ;;
        -*) shift ;;
        *) break ;;
    esac
done
shift
[ -z "$terminal" ] || exec sh -c "$*"
link="@LINKS@/$$"
mkdir "$link"
mkfifo "$link/up" "$link/down"
exec 3<&0
sh -c "$*" <"$link/up" >"$link/down" 2>"$link/host.log" 3<&- &
host=$!
cat <&3 >"$link/up" 2>/dev/null &
up=$!
cat <"$link/down" 2>/dev/null 3<&- &
echo "$! $up" >"$link/relay.tmp"
mv "$link/relay.tmp" "$link/relay"
wait "$!" || :
wait "$host"
"#;
/// An ssh that waits for a password, as it does with the echo of the terminal off.
const ASKING_SSH: &str = r#"#!/bin/sh
stty -echo </dev/tty
echo "@ASKS@" >/dev/tty
exec sleep 1000
"#;
const ASKS_PLACEHOLDER: &str = "@ASKS@";
const LINKS_PLACEHOLDER: &str = "@LINKS@";
const BANNER_PLACEHOLDER: &str = "@BANNER@";
const BANNER: &str = "Welcome to box";
pub const SSH: &str = "ssh";
const MAKI: &str = "maki";
const BIN_DIR: &str = "bin";
const LINKS_DIR: &str = "links";
const RUNTIME_DIR: &str = "run";
/// What the login shell names instead, where no client looks.
const LOGIN_RUNTIME_DIR: &str = "login-run";
const SOCKET_FILE: &str = "maki/serve.sock";
const RUNTIME_DIR_VAR: &str = "XDG_RUNTIME_DIR";
const RELAY_FILE: &str = "relay";
const SHELL_VAR: &str = "SHELL";
const LOGIN_SHELL: &str = "/bin/sh";
const PROFILE_FILE: &str = ".profile";
const QUOTE: &str = "'";
const ESCAPED_QUOTE: &str = r"'\''";
const PRIVATE_DIR_MODE: u32 = 0o700;
const EXECUTABLE_MODE: u32 = 0o755;
/// The socket its start names follows.
const DAEMON_ARGS: [&str; 2] = ["serve", "--foreground"];
const STOP_ARGS: [&str; 2] = ["serve", "stop"];

const PROC: &str = "/proc";
const ENVIRON: &str = "environ";
const CMDLINE: &str = "cmdline";
const NUL: u8 = 0;
/// Whether a process ended is the one thing no event announces, so it is polled.
const PROCESS_POLL: Duration = Duration::from_millis(10);
const DAEMON_STOP_DEADLINE: Duration = Duration::from_secs(30);

const SETUP_FAILED: &str = "cannot build the fake ssh";
const RELAY_UNREADABLE: &str = "the fake ssh named no relay pids";
const DAEMON_STAYED: &str = "a maki serve that was told to stop runs on";
const NOT_REFUSED: &str = "a headless run took --remote";
const NOT_TOLD_HOW: &str = "the refusal does not say what works";
const DIALED: &str = "a refused run started ssh";

/// One dial's link: the `cat` toward the client, then the one toward the host.
#[derive(Debug)]
pub struct Link([Pid; 2]);

impl Link {
    fn parse(relay: &str) -> Self {
        let pids: Vec<Pid> = relay
            .split_whitespace()
            .filter_map(|pid| Pid::from_raw(pid.parse().ok()?))
            .collect();
        Self(pids.try_into().expect(RELAY_UNREADABLE))
    }

    pub fn signal(&self, signal: Signal) {
        for pid in self.0 {
            let _ = kill_process(pid, signal);
        }
    }
}

/// The host's side: the fake ssh first on `PATH`, `maki` beside it, a
/// private runtime dir for the host's socket, and a `.profile` that gives
/// the host's daemon the provider env through its login shell, as a user's
/// would. The profile also names another runtime dir, so the daemon is only
/// reached if it binds the socket its start waits on. Dropping it stops the
/// host's daemon and kills whatever the run left behind, even when a test
/// failed.
pub struct Remote {
    dir: TempDir,
    home: PathBuf,
    path: OsString,
    stop: Command,
}

impl Remote {
    pub fn new(sandbox: &Sandbox, provider: &ScriptedProvider) -> Self {
        let dir = TempDir::new().expect(SETUP_FAILED);
        let [bin, links, runtime, login_runtime] =
            [BIN_DIR, LINKS_DIR, RUNTIME_DIR, LOGIN_RUNTIME_DIR].map(|name| dir.path().join(name));
        for path in [&bin, &links, &runtime, &login_runtime] {
            fs::create_dir(path).expect(SETUP_FAILED);
        }
        for path in [&runtime, &login_runtime] {
            fs::set_permissions(path, Permissions::from_mode(PRIVATE_DIR_MODE))
                .expect(SETUP_FAILED);
        }
        let ssh = bin.join(SSH);
        let script = FAKE_SSH
            .replace(LINKS_PLACEHOLDER, &links.display().to_string())
            .replace(BANNER_PLACEHOLDER, BANNER);
        fs::write(&ssh, script).expect(SETUP_FAILED);
        fs::set_permissions(&ssh, Permissions::from_mode(EXECUTABLE_MODE)).expect(SETUP_FAILED);
        symlink(BINARY, bin.join(MAKI)).expect(SETUP_FAILED);
        let inherited = env::var_os(PATH_VAR).unwrap_or_default();
        let path = env::join_paths(iter::once(bin).chain(env::split_paths(&inherited)))
            .expect(SETUP_FAILED);
        let profile: String = provider_env(provider)
            .into_iter()
            .chain([
                (PATH_VAR, path.to_str().expect(SETUP_FAILED)),
                (RUNTIME_DIR_VAR, login_runtime.to_str().expect(SETUP_FAILED)),
            ])
            .map(|(var, value)| format!("export {var}={}\n", shell_quoted(value)))
            .collect();
        fs::write(sandbox.home().join(PROFILE_FILE), profile).expect(SETUP_FAILED);
        let mut stop = sandbox.command(provider);
        stop.env(PATH_VAR, &path)
            .env(RUNTIME_DIR_VAR, &runtime)
            .args(STOP_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Self {
            dir,
            home: sandbox.home().to_owned(),
            path,
            stop,
        }
    }

    /// The binary as `sandbox` runs it, reaching the host through the fake
    /// ssh, whose `maki attach --stdio` inherits this env. The daemon it
    /// starts takes only the base env of it, under the login env.
    pub fn command(&self, sandbox: &Sandbox, provider: &ScriptedProvider) -> Command {
        let mut command = sandbox.command(provider);
        command
            .env(PATH_VAR, &self.path)
            .env(RUNTIME_DIR_VAR, self.dir.path().join(RUNTIME_DIR))
            .env(SHELL_VAR, LOGIN_SHELL);
        command
    }

    /// Where the host's daemon listens.
    pub fn socket(&self) -> PathBuf {
        self.dir.path().join(RUNTIME_DIR).join(SOCKET_FILE)
    }

    /// Every link the fake ssh finished setting up.
    pub fn links(&self) -> Vec<Link> {
        fs::read_dir(self.dir.path().join(LINKS_DIR))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| fs::read_to_string(entry.path().join(RELAY_FILE)).ok())
            .map(|relay| Link::parse(&relay))
            .collect()
    }

    /// ssh `asks` on the terminal, and nobody answers.
    pub fn asks_for_a_password(&self, asks: &str) {
        let ssh = self.dir.path().join(BIN_DIR).join(SSH);
        fs::write(ssh, ASKING_SSH.replace(ASKS_PLACEHOLDER, asks)).expect(SETUP_FAILED);
    }

    pub fn daemons(&self) -> Vec<Pid> {
        processes_under(&self.home)
            .into_iter()
            .filter(|(_, args)| {
                let named = args.iter().skip(1).map(String::as_str);
                named.take(DAEMON_ARGS.len()).eq(DAEMON_ARGS)
            })
            .map(|(pid, _)| pid)
            .collect()
    }

    /// Waits until none of `daemons` runs any more.
    pub fn outlives(&self, daemons: &[Pid]) {
        let is_gone = || {
            self.daemons()
                .iter()
                .all(|daemon| !daemons.contains(daemon))
        };
        assert!(poll(DAEMON_STOP_DEADLINE, is_gone), "{DAEMON_STAYED}");
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        if let Ok(mut stop) = self.stop.spawn() {
            poll(DAEMON_STOP_DEADLINE, || {
                !matches!(stop.try_wait(), Ok(None))
            });
            let _ = stop.kill();
            let _ = stop.wait();
        }
        for (pid, _) in processes_under(&self.home) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}

fn shell_quoted(value: &str) -> String {
    format!("{QUOTE}{}{QUOTE}", value.replace(QUOTE, ESCAPED_QUOTE))
}

/// Whether `done` held within `deadline`.
fn poll(deadline: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + deadline;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(PROCESS_POLL);
    }
    true
}

/// Every process whose env has `home` for `HOME`, with its arguments: the
/// client, the fake ssh's, and the host's daemon and workers.
pub fn processes_under(home: &Path) -> Vec<(Pid, Vec<String>)> {
    let home_var = format!("{HOME_VAR}={}", home.display());
    fs::read_dir(PROC)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid = Pid::from_raw(entry.file_name().to_str()?.parse().ok()?)?;
            let environ = fs::read(entry.path().join(ENVIRON)).ok()?;
            environ
                .split(|&byte| byte == NUL)
                .any(|var| var == home_var.as_bytes())
                .then_some(())?;
            let cmdline = fs::read(entry.path().join(CMDLINE)).ok()?;
            let args = cmdline
                .split(|&byte| byte == NUL)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            Some((pid, args))
        })
        .collect()
}

/// A script runs maki on the host instead.
#[test_case(&["-p", PROMPT] ; "print")]
#[test_case(&SDK_ARGS ; "sdk")]
fn a_headless_run_is_refused_before_it_dials(args: &[&str]) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args(args).args([REMOTE_FLAG, HOST]);

    let run = Peer::spawn(command).finish();

    let told = run.stderr();
    assert_eq!(run.exit_code(), Some(1), "{NOT_REFUSED}: {told}");
    assert!(told.contains(INSTEAD), "{NOT_TOLD_HOW}: {told}");
    assert!(!told.contains(BANNER), "{DIALED}: {told}");
}
