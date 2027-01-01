//! The host's side of `--remote`, with the real binary on both ends. A fake
//! `ssh` first on `PATH` runs the host's `maki attach --stdio` on this
//! machine, under the sandbox's home, behind two `cat`s that stand in for the
//! network, which a test kills to drop the link. Only the TUI goes there
//! ([`crate::remote_tui`]). An editor reaches the same hosts without it
//! ([`crate::hosts`]).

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
const INSTEAD: &str = "`ssh box 'env PATH=";
const CONTAINER: &str = "docker://box/srv/app";
const INSTEAD_IN_A_CONTAINER: &str = "`docker exec -i -w /srv/app box maki -p`";

/// ssh as `maki --remote` runs it: its options, `--` and the host are
/// dropped, and the rest runs in the home through the login shell, as sshd runs
/// it, whose exit code is ssh's. With `-t` it gets the terminal. Else the command's stdio
/// goes through two `cat`s, the link, whose pids `relay` names, and its stderr
/// to a log of the link, so nothing left of one holds a pipe the test reads to
/// its end.
const FAKE_SSH: &str = r#"#!/bin/sh
set -eu
echo "@BANNER@" >&2
#GATE#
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
cd "$HOME"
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
/// `docker exec`, or that of podman: into a container that is this machine under the home of
/// the sandbox, with one folder of it for a `WORKDIR` and an env that names a shell.
const FAKE_ENGINE: &str = r#"#!/bin/sh
set -eu
[ "$1" = exec ]
shift
while [ "$#" -gt 0 ]; do
    case "$1" in
        -e) export "$2"; shift 2 ;;
        -*) shift ;;
        *) break ;;
    esac
done
[ "$1" = box ]
shift
cd "@WORKDIR@"
exec "$@"
"#;
const ENGINES: [&str; 2] = ["docker", "podman"];
const WORKDIR_PLACEHOLDER: &str = "@WORKDIR@";
/// An ssh that waits for a password, as it does with the echo of the terminal off.
const ASKING_SSH: &str = r#"#!/bin/sh
stty -echo </dev/tty
echo "@ASKS@" >/dev/tty
exec sleep 1000
"#;
const ASKS_PLACEHOLDER: &str = "@ASKS@";
/// What [`FAKE_SSH`] does at its gate to log in by a password, and to refuse a login that
/// nobody is there for.
const TAKES_A_PASSWORD: &str = r#"stty -echo </dev/tty
echo "@ASKS@" >/dev/tty
read -r _ </dev/tty
stty echo </dev/tty"#;
const REFUSES: &str = "echo 'me@box: Permission denied (publickey,password).' >&2; exit 255";
const NEW_EXTENSION: &str = "new";
const LINKS_PLACEHOLDER: &str = "@LINKS@";
const BANNER_PLACEHOLDER: &str = "@BANNER@";
const GATE_PLACEHOLDER: &str = "#GATE#";
const GATE_FILE: &str = "gate";
const MKFIFO: &str = "mkfifo";
pub const BANNER: &str = "Welcome to box";
pub const SSH: &str = "ssh";
const MAKI: &str = "maki";
const BIN_DIR: &str = "bin";
const LINKS_DIR: &str = "links";
const RELAY_FILE: &str = "relay";
const SHELL_VAR: &str = "SHELL";
const LOGIN_SHELL: &str = "/bin/sh";
const PROFILE_FILE: &str = ".profile";
const QUOTE: &str = "'";
const ESCAPED_QUOTE: &str = r"'\''";
const EXECUTABLE_MODE: u32 = 0o755;
/// The socket its start names and its folder follow.
const HOST_ARG: &str = "host";
const STOP_ARGS: [&str; 2] = ["serve", "stop"];

const PROC: &str = "/proc";
const ENVIRON: &str = "environ";
const CMDLINE: &str = "cmdline";
const NUL: u8 = 0;
/// Whether a process ended is the one thing no event announces, so it is polled.
const PROCESS_POLL: Duration = Duration::from_millis(10);
const HOST_STOP_DEADLINE: Duration = Duration::from_secs(30);

const SETUP_FAILED: &str = "cannot build the fake ssh";
const RELAY_UNREADABLE: &str = "the fake ssh named no relay pids";
const HOST_STAYED: &str = "a host that was told to stop runs on";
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

/// The host's side: the fake ssh first on `PATH`, `maki` beside it, and a
/// `.profile` that gives the hosts the provider env through their login shell,
/// as a user's would. Dropping it stops the hosts and kills whatever the run
/// left behind, even when a test failed.
pub struct Remote {
    dir: TempDir,
    home: PathBuf,
    path: OsString,
    stop: Command,
}

impl Remote {
    pub fn new(sandbox: &Sandbox, provider: &ScriptedProvider) -> Self {
        let dir = TempDir::new().expect(SETUP_FAILED);
        let [bin, links] = [BIN_DIR, LINKS_DIR].map(|name| dir.path().join(name));
        for path in [&bin, &links] {
            fs::create_dir(path).expect(SETUP_FAILED);
        }
        put_ssh(dir.path(), GATE_PLACEHOLDER);
        symlink(BINARY, bin.join(MAKI)).expect(SETUP_FAILED);
        let inherited = env::var_os(PATH_VAR).unwrap_or_default();
        let path = env::join_paths(iter::once(bin).chain(env::split_paths(&inherited)))
            .expect(SETUP_FAILED);
        let profile: String = provider_env(provider)
            .into_iter()
            .chain([(PATH_VAR, path.to_str().expect(SETUP_FAILED))])
            .map(|(var, value)| format!("export {var}={}\n", shell_quoted(value)))
            .collect();
        fs::write(sandbox.home().join(PROFILE_FILE), profile).expect(SETUP_FAILED);
        let mut stop = sandbox.command(provider);
        stop.env(PATH_VAR, &path)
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
    /// ssh, whose `maki attach --stdio` inherits this env. The host it starts
    /// takes only the base env of it, under the login env.
    pub fn command(&self, sandbox: &Sandbox, provider: &ScriptedProvider) -> Command {
        let mut command = sandbox.command(provider);
        command
            .env(PATH_VAR, &self.path)
            .env(SHELL_VAR, LOGIN_SHELL);
        command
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

    /// From the next dial on, as for a key that is gone while the link was up.
    pub fn refuses_each_login(&self) {
        put_ssh(self.dir.path(), REFUSES);
    }

    /// The next ssh `asks` on the terminal, and takes whatever is typed.
    pub fn takes_a_password(&self, asks: &str) {
        let gate = TAKES_A_PASSWORD.replace(ASKS_PLACEHOLDER, asks);
        put_ssh(self.dir.path(), &gate);
    }

    /// ssh goes no further than its banner until somebody writes a line to what this returns.
    pub fn waits_at_the_banner(&self) -> PathBuf {
        let gate = self.dir.path().join(GATE_FILE);
        let made = Command::new(MKFIFO).arg(&gate).status();
        assert!(made.expect(SETUP_FAILED).success(), "{SETUP_FAILED}");
        let ssh = self.dir.path().join(BIN_DIR).join(SSH);
        let script = fs::read_to_string(&ssh).expect(SETUP_FAILED);
        let waits = format!("read -r _ <'{}'", gate.display());
        fs::write(ssh, script.replace(GATE_PLACEHOLDER, &waits)).expect(SETUP_FAILED);
        gate
    }

    /// The machine as a container, with no login that has the provider env.
    pub fn is_a_container(&self, workdir: &Path) {
        let script = FAKE_ENGINE.replace(WORKDIR_PLACEHOLDER, &workdir.display().to_string());
        for engine in ENGINES {
            let engine = self.dir.path().join(BIN_DIR).join(engine);
            fs::write(&engine, &script).expect(SETUP_FAILED);
            fs::set_permissions(&engine, Permissions::from_mode(EXECUTABLE_MODE))
                .expect(SETUP_FAILED);
        }
        fs::remove_file(self.home.join(PROFILE_FILE)).expect(SETUP_FAILED);
    }

    pub fn hosts(&self) -> Vec<Pid> {
        processes_under(&self.home)
            .into_iter()
            .filter(|(_, args)| args.get(1).is_some_and(|arg| arg == HOST_ARG))
            .map(|(pid, _)| pid)
            .collect()
    }

    /// Waits until none of `hosts` runs any more.
    pub fn outlives(&self, hosts: &[Pid]) {
        let is_gone = || self.hosts().iter().all(|host| !hosts.contains(host));
        assert!(poll(HOST_STOP_DEADLINE, is_gone), "{HOST_STAYED}");
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        if let Ok(mut stop) = self.stop.spawn() {
            poll(HOST_STOP_DEADLINE, || !matches!(stop.try_wait(), Ok(None)));
            let _ = stop.kill();
            let _ = stop.wait();
        }
        for (pid, _) in processes_under(&self.home) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}

/// The fake ssh, with what it does ahead of its login. In place of the one before in one step,
/// as the shell of a link that is up still reads that.
fn put_ssh(dir: &Path, gate: &str) {
    let script = FAKE_SSH
        .replace(
            LINKS_PLACEHOLDER,
            &dir.join(LINKS_DIR).display().to_string(),
        )
        .replace(BANNER_PLACEHOLDER, BANNER)
        .replace(GATE_PLACEHOLDER, gate);
    let ssh = dir.join(BIN_DIR).join(SSH);
    let new = ssh.with_extension(NEW_EXTENSION);
    fs::write(&new, script).expect(SETUP_FAILED);
    fs::set_permissions(&new, Permissions::from_mode(EXECUTABLE_MODE)).expect(SETUP_FAILED);
    fs::rename(new, ssh).expect(SETUP_FAILED);
}

fn shell_quoted(value: &str) -> String {
    format!("{QUOTE}{}{QUOTE}", value.replace(QUOTE, ESCAPED_QUOTE))
}

/// Whether `done` held within `deadline`.
pub fn poll(deadline: Duration, mut done: impl FnMut() -> bool) -> bool {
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
/// client, the fake ssh's, and the hosts.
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
#[test_case(&["-p", PROMPT], HOST, INSTEAD ; "print")]
#[test_case(&["-p", PROMPT], CONTAINER, INSTEAD_IN_A_CONTAINER ; "print_in_a_container")]
#[test_case(&SDK_ARGS, HOST, INSTEAD ; "sdk")]
fn a_headless_run_is_refused_before_it_dials(args: &[&str], target: &str, instead: &str) {
    let sandbox = Sandbox::new();
    let provider = ScriptedProvider::start(Vec::new());
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args(args).args([REMOTE_FLAG, target]);

    let run = Peer::spawn(command).finish();

    let told = run.stderr();
    assert_eq!(run.exit_code(), Some(1), "{NOT_REFUSED}: {told}");
    assert!(told.contains(instead), "{NOT_TOLD_HOW}: {told}");
    assert!(!told.contains(BANNER), "{DIALED}: {told}");
}
