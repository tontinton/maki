//! What runs the maki of another machine or container: ssh, docker or podman. How each is
//! started, and what a person types to do the same.

use std::env;
use std::io;
use std::path::Path;
use std::process::Stdio;

use maki_acp::router::quoted;
use rustix::process::setsid;
use tokio::process::{Child, Command};

use crate::remote::{Engine, MAKI, MAKI_THERE};

pub(super) const SSH: &str = "ssh";
/// The wire passes untouched.
const WITHOUT_TERMINAL: &str = "-T";
/// For the trust question, which is asked there.
const WITH_TERMINAL: &str = "-t";
/// Keepalives, so a dead link is noticed and dialed again rather than waited on for
/// good. No X11 or port forwarding, which the host would inherit. Whether the agent goes
/// along is for `~/.ssh/config` to say, where it does not by default. Compressed, since
/// a transcript is text and opening a long one waits for the link. Only a network past some
/// 200 Mbit/s is faster than that, by a second or so for 40 MiB.
pub(super) const SSH_ARGS: [&str; 11] = [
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
pub(super) const REDIAL_ARGS: [&str; 8] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPersist=no",
    "-o",
    "LogLevel=VERBOSE",
];
/// The ssh of a question is killed if the user leaves in the middle of it, and nobody else may be
/// on it then. The first dial came before, so a `ControlPersist` of the user has its master by now.
pub(super) const QUESTION_ARGS: [&str; 2] = ["-o", "ControlMaster=no"];
/// Names no program, so no window asks in place of the terminal either. The
/// ssh of a `ProxyJump` reads it too, which gets none of the options, and so does
/// the one that docker runs for a `DOCKER_HOST` on another machine.
pub(super) const NO_ASKPASS: (&str, &str) = ("SSH_ASKPASS", "");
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
/// Ends the options, so no host name or folder reads as one.
pub(super) const END_OF_OPTIONS: &str = "--";
/// What maki does there: the bridge to the host of the folder, which it starts.
pub(super) const BRIDGE_ARGS: [&str; 2] = ["attach", "--stdio"];
/// Has the bridge exit with [`OPEN_QUESTION_EXIT_CODE`] and start nothing while the
/// folder waits for an answer.
pub(super) const ASK: &str = "--ask";
/// Has the bridge end no host of another wire. Only the first dial may, or two clients of two
/// makis would end each other's in turn, for as long as both run.
pub(super) const REDIAL: &str = "--redial";
pub(super) const ASK_ARGS: [&str; 2] = ["trust", "ask"];
/// What `env`, docker and podman exit with when they cannot run maki, or find none.
const NO_MAKI_EXIT_CODES: [i32; 2] = [126, 127];
/// How a maki from before [`BRIDGE_ARGS`] refuses them.
const USAGE_EXIT_CODE: i32 = 2;
/// Goes on with the shell that runs it.
const INSTALLER: &str = "curl -fsSL https://maki.sh/install.sh |";
pub(super) const NOT_STARTED: &str = "could not start";

/// What a command there is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Errand {
    /// The trust question, which needs a terminal there.
    Question,
    /// The bridge, by a command that still has the terminal of this process.
    FirstDial,
    Redial,
}

/// A program that runs the maki of another machine or container, and all that is about that
/// program alone.
#[derive(Clone)]
pub(super) enum Way {
    /// To this destination.
    Ssh(String),
    /// Into the container of this name.
    Exec(Engine, String),
}

impl Way {
    pub(super) fn program(&self) -> &'static str {
        match self {
            Self::Ssh(_) => SSH,
            Self::Exec(engine, _) => engine.name(),
        }
    }

    pub(super) fn host(&self) -> &str {
        let (Self::Ssh(host) | Self::Exec(_, host)) = self;
        host
    }

    /// Runs the maki there on `args` and `folder`. The stdio of a dial is piped.
    pub(super) fn start(&self, errand: Errand, args: &[&str], folder: &Path) -> io::Result<Child> {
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
                match errand {
                    Errand::Question => command.args(QUESTION_ARGS),
                    Errand::FirstDial => &mut command,
                    Errand::Redial => command.args(REDIAL_ARGS),
                };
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
        // Whoever has a dial says himself how it ends.
        command.kill_on_drop(is_question);
        prepare(&mut command, is_redial);
        let named =
            |e: io::Error| io::Error::new(e.kind(), format!("{NOT_STARTED} {program}: {e}"));
        command.spawn().map_err(named)
    }

    /// What a person types here to run the maki there on `args`, `with_terminal` if that
    /// draws or asks.
    pub(super) fn typed(&self, with_terminal: bool, args: &[&str]) -> String {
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
    pub(super) fn install(&self) -> String {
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
    pub(super) fn update(&self) -> String {
        match self {
            Self::Ssh(_) => self.typed(true, &["update"]),
            Self::Exec(..) => self.install(),
        }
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
pub(super) fn without_a_bridge(way: &Way, code: i32) -> Option<String> {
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

/// What a person types here to run the maki of `host` on `args`: one shell reads them there,
/// and the one here reads what is typed.
fn on_host(ssh: &str, host: &str, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|arg| quoted(arg)).collect();
    let command = format!("{MAKI_THERE} {}", args.join(" "));
    format!("{ssh} {} {}", quoted(host), quoted(&command))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command as StdCommand;

    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const HOST: &str = "box";
    const FOLDER: &str = "/srv/it's; reboot #";
    const PATH_VAR: &str = "PATH";
    const HOME_VAR: &str = "HOME";
    const BIN: &str = "bin";
    const INSTALLED: &str = ".local/bin";
    const TOOLS: [&str; 2] = ["/bin/sh", "/usr/bin/env"];
    const SAYS_ITS_ARGS: &str = "#!/bin/sh\necho \"$@\"\n";
    const QUOTE_BEHIND_BACKSLASH: &str = r"/srv/ \'; reboot #";
    const EXECUTABLE_MODE: u32 = 0o755;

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

    #[test_case(Some("/opt/my bin/maki"), "docker cp '/opt/my bin/maki' box:/usr/local/bin/maki" ; "by_a_copy_of_this_one")]
    #[test_case(None, "docker exec -u 0 box sh -c 'curl -fsSL https://maki.sh/install.sh | MAKI_INSTALL_DIR=/usr/local/bin sh'" ; "by_the_installer")]
    fn maki_gets_into_a_container(own: Option<&str>, expected: &str) {
        let install = install_into(Engine::Docker, HOST, own.map(Path::new));
        assert_eq!(install, expected);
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
}
