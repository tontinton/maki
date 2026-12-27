//! `--remote` over an ssh link that drops mid-run, with the real binary on
//! both ends. A fake `ssh` first on `PATH` runs the host's `maki attach
//! --stdio` on this machine, under the sandbox's home and a runtime dir of
//! its own, behind two `cat`s that stand in for the network. The test kills
//! them for a clean drop, or stops them for one neither end sees.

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
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;

use crate::harness::{
    BINARY, HOME_VAR, MODEL, PATH_VAR, Peer, Sandbox, WRITE_TOOL, assert_append_only, provider_env,
};
use crate::scripted_provider::{GateKeeper, ScriptedProvider, Turn, gate};
use crate::sdk::{self, SDK_ARGS};

pub const HOST: &str = "box";
pub const REMOTE_FLAG: &str = "--remote";
const PRINT_ARGS: [&str; 5] = ["-p", "--output-format", "json", "-m", MODEL];
const PROMPT: &str = "Write note.txt, then say so";
const FILE_NAME: &str = "note.txt";
const FILE_CONTENT: &str = "kept\n";
const ANSWER: &str = "Wrote note.txt.";
const TOOL_CALL_ID: &str = "toolu_write";
/// The tool call, then the answer the gate holds.
const MODEL_REQUESTS: usize = 2;
const MESSAGES_FIELD: &str = "messages";
const SUBTYPE_FIELD: &str = "subtype";
const RESULT_FIELD: &str = "result";
const SUCCESS: &str = "success";

/// ssh as `maki --remote` runs it: its options, `--` and the host are
/// dropped, and the rest runs through the login shell, as sshd runs it. The
/// command's stdio goes through two `cat`s, the link, whose pids `relay`
/// names. The command's stderr goes to a log of the link, so no stalled
/// link holds a pipe the test reads to its end. While `refuse` exists only
/// the first login works, and each later try is noted there.
const FAKE_SSH: &str = r#"#!/bin/sh
set -eu
echo "@BANNER@" >&2
if [ -e "@REFUSE@" ] && [ -n "$(ls -A "@LINKS@")" ]; then
    echo try >>"@REFUSE@"
    echo "@REFUSAL@" >&2
    exit 255
fi
while [ "$#" -gt 0 ]; do
    case "$1" in
        --) shift; break ;;
        -[BbcDEeFIiJLlmOoPpQRSWw]) shift 2 ;;
        -*) shift ;;
        *) break ;;
    esac
done
shift
link="@LINKS@/$$"
mkdir "$link"
mkfifo "$link/up" "$link/down"
exec 3<&0
sh -c "$*" <"$link/up" >"$link/down" 2>"$link/host.log" 3<&- &
cat <&3 >"$link/up" 2>/dev/null &
echo "$$ $!" >"$link/relay.tmp"
mv "$link/relay.tmp" "$link/relay"
exec cat <"$link/down" 2>/dev/null 3<&-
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
const REFUSE_PLACEHOLDER: &str = "@REFUSE@";
const REFUSE_FILE: &str = "refuse";
const REFUSAL_PLACEHOLDER: &str = "@REFUSAL@";
const REFUSAL: &str = "me@box: Permission denied (publickey,password).";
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
const STAT: &str = "stat";
const STAT_NAME_END: char = ')';
const STOPPED_STATE: char = 'T';
const NUL: u8 = 0;
/// Process state is the one thing no event announces, so it is polled.
const PROCESS_POLL: Duration = Duration::from_millis(10);
const PROCESS_DEADLINE: Duration = Duration::from_secs(10);
const DAEMON_STOP_DEADLINE: Duration = Duration::from_secs(30);

const SETUP_FAILED: &str = "cannot build the fake ssh";
const RELAY_UNREADABLE: &str = "the fake ssh named no relay pids";
const NOT_ONE_LINK: &str = "the run dialed the host other than once before the drop";
const NOT_ONE_DAEMON: &str = "not exactly one maki serve ran on the host";
const DAEMON_REPLACED: &str = "the redial left other than the first maki serve running";
const DAEMON_STAYED: &str = "a maki serve that was told to stop runs on";
const NEVER_STOPPED: &str = "the link's cats never stopped";
const NOT_REDIALED: &str = "the client never dialed the host again";
const LINK_ENDED: &str = "the stalled link ended, so the client never had to notice it";
const FAILED_EXIT: &str = "the client exited with an error";
const NOT_ONE_RESULT: &str = "the run did not end on exactly one result";
const NOT_SUCCESS: &str = "the run did not succeed through the redial";
const SERIES_BROKEN: &str = "the provider did not see one request series";
const PROMPT_REPEATED: &str = "the prompt reached the model other than once";
const NOT_ONE_BANNER: &str = "ssh spoke on the terminal other than while it first dialed";
const NOT_ENDED: &str = "a refused redial did not end the client with an error";
const NOT_TOLD_WHY: &str = "the client did not say why ssh was refused";
const KNOCKED_AGAIN: &str = "the client tried a refused login again";
const NOT_WRITTEN: &str = "the tool call never ran on the host";

enum Cut {
    /// The link's processes exit, so both ends read the end of input.
    Clean,
    /// The link's processes stop, so neither end reads anything again.
    HalfOpen,
}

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

    fn stopped(&self) -> bool {
        self.0
            .iter()
            .all(|&pid| process_state(pid) == Some(STOPPED_STATE))
    }

    /// The client kills its own ssh, the `cat` toward it, once it gives the
    /// link up. The other one only ends if the link does.
    fn toward_host_stopped(&self) -> bool {
        process_state(self.0[1]) == Some(STOPPED_STATE)
    }
}

/// What the test reads back once the link it cut is replaced.
struct Dropped {
    daemon: Pid,
    link: Link,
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
        let refuse = dir.path().join(REFUSE_FILE);
        let script = FAKE_SSH
            .replace(LINKS_PLACEHOLDER, &links.display().to_string())
            .replace(REFUSE_PLACEHOLDER, &refuse.display().to_string())
            .replace(BANNER_PLACEHOLDER, BANNER)
            .replace(REFUSAL_PLACEHOLDER, REFUSAL);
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

    /// Only the first login works.
    fn refuse_redials(&self) {
        fs::write(self.dir.path().join(REFUSE_FILE), "").expect(SETUP_FAILED);
    }

    fn refused_redials(&self) -> usize {
        let tries = fs::read_to_string(self.dir.path().join(REFUSE_FILE)).expect(SETUP_FAILED);
        tries.lines().count()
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

    /// Waits until the run waits on the model, after its tool call ran on
    /// the host, then cuts the link and lets the model answer.
    fn drop_mid_run(&self, keeper: &GateKeeper, cut: &Cut) -> Dropped {
        keeper.await_request();
        let daemons = self.daemons();
        let [daemon] = daemons[..] else {
            panic!("{NOT_ONE_DAEMON}: {daemons:?}");
        };
        let [link] = <[Link; 1]>::try_from(self.links()).expect(NOT_ONE_LINK);
        match cut {
            Cut::Clean => link.signal(Signal::TERM),
            Cut::HalfOpen => {
                link.signal(Signal::STOP);
                assert!(poll(PROCESS_DEADLINE, || link.stopped()), "{NEVER_STOPPED}");
            }
        }
        keeper.open();
        Dropped { daemon, link }
    }

    fn assert_kept(
        &self,
        sandbox: &Sandbox,
        provider: &ScriptedProvider,
        dropped: &Dropped,
        cut: &Cut,
    ) {
        assert_eq!(self.daemons(), [dropped.daemon], "{DAEMON_REPLACED}");
        assert!(self.links().len() > 1, "{NOT_REDIALED}");
        if let Cut::HalfOpen = cut {
            assert!(dropped.link.toward_host_stopped(), "{LINK_ENDED}");
        }
        let requests = provider.requests();
        assert_eq!(
            requests.len(),
            MODEL_REQUESTS,
            "{SERIES_BROKEN}: {requests:#?}"
        );
        assert_append_only(&requests);
        let prompts = requests
            .last()
            .map(|request| request[MESSAGES_FIELD].to_string().matches(PROMPT).count());
        assert_eq!(prompts, Some(1), "{PROMPT_REPEATED}");
        let written = fs::read_to_string(sandbox.cwd().join(FILE_NAME)).ok();
        assert_eq!(written.as_deref(), Some(FILE_CONTENT), "{NOT_WRITTEN}");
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

/// The state letter of `/proc/<pid>/stat`, after the parenthesized name.
fn process_state(pid: Pid) -> Option<char> {
    let stat = Path::new(PROC)
        .join(pid.as_raw_pid().to_string())
        .join(STAT);
    let stat = fs::read_to_string(stat).ok()?;
    stat.rsplit_once(STAT_NAME_END)?
        .1
        .trim_start()
        .chars()
        .next()
}

/// A write in the project, then the answer, which waits on the gate.
fn gated_script(sandbox: &Sandbox) -> (Vec<Turn>, GateKeeper) {
    let (gate, keeper) = gate();
    let turns = vec![
        Turn::tool(
            TOOL_CALL_ID,
            WRITE_TOOL,
            json!({"path": sandbox.cwd().join(FILE_NAME), "content": FILE_CONTENT}),
        ),
        Turn::Gated {
            gate,
            then: Box::new(Turn::Text(ANSWER)),
        },
    ];
    (turns, keeper)
}

fn assert_one_success<'a>(received: impl Iterator<Item = &'a Value>) {
    let results: Vec<&Value> = received.filter(|message| sdk::is_result(message)).collect();
    let [result] = results[..] else {
        panic!("{NOT_ONE_RESULT}: {results:#?}");
    };
    assert_eq!(result[SUBTYPE_FIELD], SUCCESS, "{NOT_SUCCESS}: {result:#}");
    assert_eq!(result[RESULT_FIELD], ANSWER, "{NOT_SUCCESS}: {result:#}");
}

#[test_case(Cut::Clean ; "clean")]
#[test_case(Cut::HalfOpen ; "half_open")]
fn print_run_outlives_a_dropped_link(cut: Cut) {
    let sandbox = Sandbox::new();
    let (turns, keeper) = gated_script(&sandbox);
    let provider = ScriptedProvider::start(turns);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command
        .args(PRINT_ARGS)
        .args([REMOTE_FLAG, HOST])
        .arg(PROMPT);
    let client = Peer::spawn(command);

    let dropped = remote.drop_mid_run(&keeper, &cut);
    let run = client.finish();

    assert_eq!(run.exit_code(), Some(0), "{FAILED_EXIT}: {}", run.stderr());
    assert_one_success(run.received());
    let banners = run.stderr().matches(BANNER).count();
    assert_eq!(banners, 1, "{NOT_ONE_BANNER}: {}", run.stderr());
    remote.assert_kept(&sandbox, &provider, &dropped, &cut);
}

/// The user would have to log in, which a redial never asks for. The client
/// ends at once, with why and how to go on, and never knocks again.
#[test]
fn a_refused_redial_ends_the_print_run() {
    let sandbox = Sandbox::new();
    let (turns, keeper) = gated_script(&sandbox);
    let provider = ScriptedProvider::start(turns);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command
        .args(PRINT_ARGS)
        .args([REMOTE_FLAG, HOST])
        .arg(PROMPT);
    remote.refuse_redials();
    let client = Peer::spawn(command);

    remote.drop_mid_run(&keeper, &Cut::Clean);
    let run = client.finish();

    assert_eq!(run.exit_code(), Some(1), "{NOT_ENDED}: {}", run.stderr());
    assert!(run.received().any(sdk::is_result), "{NOT_ENDED}");
    assert!(
        run.stderr().contains(REFUSAL),
        "{NOT_TOLD_WHY}: {}",
        run.stderr()
    );
    assert_eq!(remote.refused_redials(), 1, "{KNOCKED_AGAIN}");
}

#[test]
fn sdk_run_outlives_a_dropped_link() {
    let sandbox = Sandbox::new();
    let (turns, keeper) = gated_script(&sandbox);
    let provider = ScriptedProvider::start(turns);
    let remote = Remote::new(&sandbox, &provider);
    let mut command = remote.command(&sandbox, &provider);
    command.args(SDK_ARGS).args([REMOTE_FLAG, HOST]);
    let mut client = sdk::initialized(command);
    client.send(sdk::user(PROMPT));

    let dropped = remote.drop_mid_run(&keeper, &Cut::Clean);
    client.expect("the result after the redial", sdk::is_result);
    let run = client.finish();

    assert_eq!(run.exit_code(), Some(0), "{FAILED_EXIT}: {}", run.stderr());
    assert_one_success(run.received());
    remote.assert_kept(&sandbox, &provider, &dropped, &Cut::Clean);
}
