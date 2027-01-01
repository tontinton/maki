//! Where `--remote` reaches the host of a folder: on this machine, by a program that runs
//! `maki attach --stdio` there, which is ssh, docker or podman, or on a port.

use std::fmt;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use maki_acp::router::quoted;
use maki_protocol::plain_line;
use maki_storage::paths::expand_tilde;
use thiserror::Error;

use crate::cli::LISTEN_PORT;

/// An ssh host of this name is still reached as `me@local`.
const LOCAL: &str = "local";
const FOLDER_SEPARATOR: char = ':';
/// Behind the `:` of a scheme. No folder starts with it, so what stands ahead is no ssh host.
const SCHEME_MARK: &str = "//";
const DOCKER: &str = "docker";
const PODMAN: &str = "podman";
/// What the name of a container or a machine has beside letters and digits, but not at its start.
const NAME_SYMBOLS: &str = "_.-";
/// The home there. The quotes around a folder keep the shell there from reading it.
const HOME_MARK: &str = "~";
/// [`HOME_MARK`] in a target whose folder starts with a slash.
const HOME_IN_URL: &str = "/~";
/// What a port target takes for a secret, and how a folder with it is written. The first one
/// is that of the escape itself.
const ESCAPES: [(&str, &str); 3] = [("%", "%25"), ("#", "%23"), ("@", "%40")];
const SAME_FOLDER: &str = ".";
/// Both the program and the scheme of a port.
pub const MAKI: &str = "maki";
/// [`MAKI`] of an ssh host, for whatever shell reads it there. ssh runs no login shell, so
/// the `PATH` often lacks where `install.sh` and `cargo install` put maki. fish knows no
/// `${PATH}`, and tcsh takes a colon right behind a name for a modifier, hence the quotes
/// between the two.
pub const MAKI_THERE: &str = r#"env PATH="$PATH"":$HOME/.local/bin:$HOME/.cargo/bin" maki"#;

/// A program that runs commands in containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Docker,
    Podman,
}

impl Engine {
    /// Both the program and the scheme of its targets.
    pub fn name(self) -> &'static str {
        match self {
            Self::Docker => DOCKER,
            Self::Podman => PODMAN,
        }
    }
}

/// Where a `maki serve --listen` is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    /// A name, or an IP address without brackets.
    pub host: String,
    pub port: u16,
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { host, port } = self;
        match host.contains(':') {
            true => write!(f, "[{host}]")?,
            false => f.write_str(host)?,
        }
        match *port {
            LISTEN_PORT => Ok(()),
            port => write!(f, ":{port}"),
        }
    }
}

/// A machine that keeps sessions running, and a folder of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `host[:folder]`. `host` is anything `ssh` takes as a destination, like
    /// `me@box` or a `Host` alias of `~/.ssh/config`. `folder` is where the
    /// session works on the host, from the home there unless it is absolute.
    Ssh {
        host: String,
        folder: Option<PathBuf>,
    },
    /// `docker://name[/folder]`, or `podman://`. `folder` is absolute, and without one it
    /// is the `WORKDIR` of the container.
    Container {
        engine: Engine,
        name: String,
        folder: Option<PathBuf>,
    },
    /// `maki://host[:port][/folder]`. `folder` is absolute, or from the home there behind
    /// [`HOME_IN_URL`].
    Port {
        address: Address,
        folder: Option<PathBuf>,
    },
    /// `local[:folder]`: this machine, from the folder maki runs in.
    Local { folder: Option<PathBuf> },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TargetError {
    #[error("name a host, like `box` or `box:src/app`")]
    NoHost,
    #[error(
        "a target is `box`, `box:src/app`, `docker://box/srv/app`, `maki://box/srv/app`, or nothing for the last one. A prompt goes ahead of the flag, like `maki \"fix the tests\" --remote`"
    )]
    NotAHost,
    #[error(
        "name a container and maybe a folder in it, like `docker://box` or `docker://box/srv/app`. A name has letters, digits, `_`, `.` and `-`"
    )]
    NotAContainer,
    #[error(
        "name a machine that runs `maki serve --listen`, and maybe a port and a folder, like `maki://box`, `maki://100.64.0.5:7777/srv/app` or `maki://[::1]/~/src/app`"
    )]
    NotAnAddress,
    #[error(
        "leave the secret out, since maki asks for it. One that was typed here is in the history of the shell by now, so run `maki serve secret --new` on that machine. In the name of a folder write `%23` for `#` and `%40` for `@`"
    )]
    HasASecret,
    #[error(
        "for a port write `maki://{host}:{number}`, for a folder of that name `{host}:./{number}`"
    )]
    PortOrFolder { host: String, number: String },
}

impl Target {
    /// The folder the session works in: the one named, else `here`. ssh and a port start in
    /// the home there, so what is under `home` here is the same folder under that one. A container
    /// has a folder of its own to start in.
    #[cfg(any(unix, test))]
    pub fn folder(&self, here: &Path, home: Option<&Path>) -> PathBuf {
        let (Self::Ssh { folder, .. }
        | Self::Container { folder, .. }
        | Self::Port { folder, .. }
        | Self::Local { folder }) = self;
        match (folder, self, home) {
            (Some(folder), _, _) => folder.clone(),
            (None, Self::Ssh { .. } | Self::Port { .. }, Some(home)) => relative_to(home, here),
            (None, Self::Container { .. }, _) => SAME_FOLDER.into(),
            _ => here.to_path_buf(),
        }
    }

    /// The same machine, at the full path `folder`.
    pub fn at(&self, folder: &Path) -> Self {
        match folder.is_absolute() {
            true => self.in_folder(folder.to_owned()),
            false => self.clone(),
        }
    }

    fn in_folder(&self, folder: PathBuf) -> Self {
        let mut target = self.clone();
        let (Self::Ssh { folder: named, .. }
        | Self::Container { folder: named, .. }
        | Self::Port { folder: named, .. }
        | Self::Local { folder: named }) = &mut target;
        *named = Some(folder);
        target
    }

    /// The same machine, in the folder that `cd` gets to from `here` there, which is a full
    /// path. `None` for the home of a container, which nobody here knows.
    #[cfg(any(unix, test))]
    pub fn moved(&self, here: &Path, to: &str) -> Option<Self> {
        let to = Path::new(if to.is_empty() { HOME_MARK } else { to });
        if !to.starts_with(HOME_MARK) {
            return Some(self.in_folder(here.join(to)));
        }
        let folder = match self {
            Self::Container { .. } => return None,
            Self::Local { .. } => expand_tilde(to),
            Self::Ssh { .. } | Self::Port { .. } => relative_to(Path::new(HOME_MARK), to),
        };
        Some(self.in_folder(folder))
    }

    /// The command that opens `session` in the TUI again, which it prints as
    /// it exits. It names the `folder` of the session, or a shell in another
    /// one would move it there. The host names that folder, so it is cleaned, ahead of the
    /// quotes or it could take one away.
    pub fn resume_command(&self, session: &str, folder: &Path) -> String {
        let target = plain_line(&self.at(folder).to_string());
        format!("maki --remote {} -r {session}", quoted(&target))
    }

    /// The host in the status bar, in front of the folder.
    #[cfg(unix)]
    pub fn host(&self) -> &str {
        match self {
            Self::Ssh { host, .. } => host,
            Self::Container { name, .. } => name,
            Self::Port { address, .. } => &address.host,
            Self::Local { .. } => LOCAL,
        }
    }

    /// What a script runs instead of `--remote`. A port carries no script, so for one it is
    /// what runs in a shell there.
    pub fn script_command(&self) -> String {
        let (host, folder, maki) = match self {
            Self::Ssh { host, folder } => (Some(host), folder, MAKI_THERE),
            Self::Port { folder, .. } | Self::Local { folder } => (None, folder, MAKI),
            Self::Container {
                engine,
                name,
                folder,
            } => {
                let place = match folder {
                    Some(folder) => format!("-w {} {name}", quoted(&folder.to_string_lossy())),
                    None => name.clone(),
                };
                return format!("{} exec -i {place} {MAKI} -p", engine.name());
            }
        };
        let script = match folder {
            Some(folder) => format!("cd {} && {maki} -p", quoted(&folder.to_string_lossy())),
            None => format!("{maki} -p"),
        };
        match host {
            Some(host) => format!("ssh {} {}", quoted(host), quoted(&script)),
            None => script,
        }
    }
}

impl FromStr for Target {
    type Err = TargetError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (host, folder) = raw.split_once(FOLDER_SEPARATOR).unwrap_or((raw, ""));
        if let Some(rest) = folder.strip_prefix(SCHEME_MARK) {
            return match host {
                DOCKER => container(Engine::Docker, rest),
                PODMAN => container(Engine::Podman, rest),
                MAKI => port(rest),
                _ => Err(TargetError::NotAHost),
            };
        }
        if host.is_empty() {
            return Err(TargetError::NoHost);
        }
        // Else ssh would look for a host that is called like the start of a prompt or a path.
        let is_text = |symbol: char| symbol.is_whitespace() || symbol == '/';
        if host.contains(is_text) || folder.starts_with(char::is_whitespace) {
            return Err(TargetError::NotAHost);
        }
        let is_number = !folder.is_empty() && folder.chars().all(|c| c.is_ascii_digit());
        if is_number && host != LOCAL {
            return Err(TargetError::PortOrFolder {
                // A port has no users.
                host: host.rsplit('@').next().unwrap_or(host).to_owned(),
                number: folder.to_owned(),
            });
        }
        let folder = (!folder.is_empty()).then(|| Path::new(folder));
        Ok(match host {
            LOCAL => Self::Local {
                folder: folder.map(expand_tilde),
            },
            host => Self::Ssh {
                host: host.to_owned(),
                folder: folder.map(|folder| relative_to(Path::new(HOME_MARK), folder)),
            },
        })
    }
}

/// `name[/folder]`. An odd name is refused here, so none reads as an option of the engine or
/// needs quotes.
fn container(engine: Engine, rest: &str) -> Result<Target, TargetError> {
    let (name, folder) = split_folder(rest);
    if !is_name(name) {
        return Err(TargetError::NotAContainer);
    }
    Ok(Target::Container {
        engine,
        name: name.to_owned(),
        folder: (!folder.is_empty()).then(|| folder.into()),
    })
}

/// `host[:port][/folder]`
fn port(rest: &str) -> Result<Target, TargetError> {
    // No link takes a secret, or it would end up in the history of the shell and in `ps`.
    if rest.contains(['#', '@']) {
        return Err(TargetError::HasASecret);
    }
    let (address, folder) = split_folder(rest);
    let address = parse_address(address).ok_or(TargetError::NotAnAddress)?;
    let folder = (!folder.is_empty()).then(|| {
        let folder = ESCAPES
            .iter()
            .rev()
            .fold(folder.to_owned(), |text, (symbol, escape)| {
                text.replace(escape, symbol)
            });
        relative_to(Path::new(HOME_IN_URL), Path::new(&folder))
    });
    Ok(Target::Port { address, folder })
}

/// One spelling for each machine, as its secret is kept under it.
fn parse_address(text: &str) -> Option<Address> {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (ip, port) = rest.split_once(']')?;
            (ip.parse::<Ipv6Addr>().ok()?.to_string(), port)
        }
        None => {
            let (name, port) = text.split_at(text.find(':').unwrap_or(text.len()));
            is_name(name).then(|| (name.to_ascii_lowercase(), port))?
        }
    };
    let port = match port {
        "" => LISTEN_PORT,
        port => port.strip_prefix(':')?.parse().ok()?,
    };
    Some(Address { host, port })
}

fn split_folder(rest: &str) -> (&str, &str) {
    rest.split_at(rest.find('/').unwrap_or(rest.len()))
}

fn is_name(name: &str) -> bool {
    let is_plain = |symbol: char| symbol.is_ascii_alphanumeric();
    let is_allowed = |symbol: char| is_plain(symbol) || NAME_SYMBOLS.contains(symbol);
    name.starts_with(is_plain) && name.chars().all(is_allowed)
}

/// `path` as it is outside of `home`.
fn relative_to(home: &Path, path: &Path) -> PathBuf {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => SAME_FOLDER.into(),
        Ok(rest) => rest.into(),
        Err(_) => path.into(),
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (host, folder) = match self {
            Self::Ssh { host, folder } => (host.as_str(), folder),
            Self::Local { folder } => (LOCAL, folder),
            Self::Container {
                engine,
                name,
                folder,
            } => {
                let scheme = engine.name();
                write!(f, "{scheme}{FOLDER_SEPARATOR}{SCHEME_MARK}{name}")?;
                return match folder {
                    Some(folder) => write!(f, "{}", folder.display()),
                    None => Ok(()),
                };
            }
            Self::Port { address, folder } => {
                write!(f, "{MAKI}{FOLDER_SEPARATOR}{SCHEME_MARK}{address}")?;
                let Some(folder) = folder else {
                    return Ok(());
                };
                let folder = folder.to_string_lossy().into_owned();
                if !folder.starts_with('/') {
                    write!(f, "{HOME_IN_URL}/")?;
                }
                let folder = ESCAPES.iter().fold(folder, |text, (symbol, escape)| {
                    text.replace(symbol, escape)
                });
                return f.write_str(&folder);
            }
        };
        f.write_str(host)?;
        match folder {
            Some(folder) => write!(f, "{FOLDER_SEPARATOR}{}", folder.display()),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const HERE: &str = "/home/me/here";
    const HOME: &str = "/home/me";
    const SESSION: &str = "01965087-4c71-7f00-8000-000000000000";
    const THERE_PLACEHOLDER: &str = "{maki}";

    fn local(folder: Option<&str>) -> Target {
        Target::Local {
            folder: folder.map(PathBuf::from),
        }
    }

    fn ssh(host: &str, folder: Option<&str>) -> Target {
        Target::Ssh {
            host: host.into(),
            folder: folder.map(PathBuf::from),
        }
    }

    fn docker(folder: Option<&str>) -> Target {
        Target::Container {
            engine: Engine::Docker,
            name: "my_box.1-a".into(),
            folder: folder.map(PathBuf::from),
        }
    }

    fn port(host: &str, port: u16, folder: Option<&str>) -> Target {
        Target::Port {
            address: Address {
                host: host.into(),
                port,
            },
            folder: folder.map(PathBuf::from),
        }
    }

    fn port_or_folder() -> TargetError {
        TargetError::PortOrFolder {
            host: "box".into(),
            number: "7777".into(),
        }
    }

    fn podman(name: &str) -> Target {
        Target::Container {
            engine: Engine::Podman,
            name: name.into(),
            folder: None,
        }
    }

    #[test_case("docker://my_box.1-a", docker(None) ; "a_container")]
    #[test_case("docker://my_box.1-a/srv/my app", docker(Some("/srv/my app")) ; "a_folder_in_a_container")]
    #[test_case("docker://my_box.1-a/", docker(Some("/")) ; "the_root_of_a_container")]
    #[test_case("podman://box", podman("box") ; "a_container_of_podman")]
    #[test_case("maki://box", port("box", LISTEN_PORT, None) ; "a_port")]
    #[test_case("maki://Box.example.com:80/srv/app", port("box.example.com", 80, Some("/srv/app")) ; "a_folder_at_a_port")]
    #[test_case("maki://100.64.0.5:7777/", port("100.64.0.5", LISTEN_PORT, Some("/")) ; "the_root_at_a_port")]
    #[test_case("maki://[::1]", port("::1", LISTEN_PORT, None) ; "an_ipv6_address")]
    #[test_case("maki://[FE80:0::1]:80/srv", port("fe80::1", 80, Some("/srv")) ; "an_ipv6_address_and_a_port")]
    #[test_case("maki://box/~/src/app", port("box", LISTEN_PORT, Some("src/app")) ; "a_folder_in_the_home_at_a_port")]
    #[test_case("maki://box/~", port("box", LISTEN_PORT, Some(".")) ; "the_home_at_a_port")]
    #[test_case("maki://box/~other/app", port("box", LISTEN_PORT, Some("/~other/app")) ; "a_name_with_a_tilde_at_a_port")]
    #[test_case("maki://box/srv/c%23/%40me/%2523", port("box", LISTEN_PORT, Some("/srv/c#/@me/%23")) ; "a_folder_with_the_marks_of_a_secret")]
    #[test_case("maki:/srv/app", ssh("maki", Some("/srv/app")) ; "a_host_named_maki")]
    #[test_case("box:./7777", ssh("box", Some("./7777")) ; "a_folder_that_is_a_number")]
    #[test_case("docker:/srv/app", ssh("docker", Some("/srv/app")) ; "a_host_named_docker")]
    #[test_case("box:/srv/a://b", ssh("box", Some("/srv/a://b")) ; "a_folder_with_the_mark_of_a_scheme")]
    #[test_case("box", ssh("box", None) ; "a_host")]
    #[test_case("me@box", ssh("me@box", None) ; "a_user_at_a_host")]
    #[test_case("box:", ssh("box", None) ; "an_empty_folder")]
    #[test_case("box:/srv/app", ssh("box", Some("/srv/app")) ; "a_host_and_folder")]
    #[test_case("box:src/app", ssh("box", Some("src/app")) ; "a_folder_in_the_home_there")]
    #[test_case("box:~/src/app", ssh("box", Some("src/app")) ; "a_tilde_no_shell_reads")]
    #[test_case("box:~", ssh("box", Some(".")) ; "the_home_there")]
    #[test_case("box:~other/app", ssh("box", Some("~other/app")) ; "a_name_with_a_tilde")]
    #[test_case("local:../lib", local(Some("../lib")) ; "a_folder_from_here")]
    #[test_case("local", local(None) ; "this_machine")]
    #[test_case("local:/srv/app", local(Some("/srv/app")) ; "a_folder_of_this_machine")]
    #[test_case("me@local", ssh("me@local", None) ; "a_host_named_local")]
    fn a_target_parses_and_prints_back(raw: &str, expected: Target) {
        let target: Target = raw.parse().unwrap();
        assert_eq!(target, expected);
        assert_eq!(target.to_string().parse::<Target>().unwrap(), expected);
    }

    #[test_case("", TargetError::NoHost ; "nothing")]
    #[test_case(":/srv/app", TargetError::NoHost ; "no_host")]
    #[test_case("fix it", TargetError::NotAHost ; "a_prompt")]
    #[test_case("fix: the tests", TargetError::NotAHost ; "a_prompt_with_a_colon")]
    #[test_case("src/main.rs:12 panics", TargetError::NotAHost ; "a_prompt_about_a_file")]
    #[test_case("../lib", TargetError::NotAHost ; "a_folder_alone")]
    #[test_case("fix https://example.com/1", TargetError::NotAHost ; "a_prompt_with_a_link")]
    #[test_case("box://srv/app", TargetError::NotAHost ; "an_unknown_scheme")]
    #[test_case("maki://", TargetError::NotAnAddress ; "no_machine")]
    #[test_case("maki:///srv/app", TargetError::NotAnAddress ; "a_folder_without_its_machine")]
    #[test_case("maki://::1", TargetError::NotAnAddress ; "ipv6_without_brackets")]
    #[test_case("maki://[box]", TargetError::NotAnAddress ; "a_name_in_brackets")]
    #[test_case("maki://[::1]80", TargetError::NotAnAddress ; "a_port_without_a_colon")]
    #[test_case("maki://box:", TargetError::NotAnAddress ; "a_colon_without_a_port")]
    #[test_case("maki://box:77777", TargetError::NotAnAddress ; "a_port_too_large")]
    #[test_case("maki://box/srv/app#s3cret", TargetError::HasASecret ; "a_secret_behind_the_folder")]
    #[test_case("maki://box#s3cret", TargetError::HasASecret ; "a_secret_behind_the_machine")]
    #[test_case("maki://s3cret@box", TargetError::HasASecret ; "a_secret_ahead_of_the_machine")]
    #[test_case("me@box:7777", port_or_folder() ; "a_port_over_ssh")]
    #[test_case("docker://", TargetError::NotAContainer ; "no_container")]
    #[test_case("docker:///srv/app", TargetError::NotAContainer ; "a_folder_without_its_container")]
    #[test_case("docker://--privileged/srv", TargetError::NotAContainer ; "an_option_for_a_container")]
    #[test_case("docker://box;reboot", TargetError::NotAContainer ; "a_name_the_shell_would_split")]
    #[test_case("docker://me@box", TargetError::NotAContainer ; "a_user_at_a_container")]
    fn a_bad_target_says_what_to_write(raw: &str, expected: TargetError) {
        assert_eq!(raw.parse::<Target>(), Err(expected));
    }

    #[test]
    fn a_tilde_on_this_machine_is_its_home() {
        let home = expand_tilde(Path::new(HOME_MARK));
        let folder = Some(home.join("app"));
        let target = "local:~/app".parse::<Target>();
        assert_eq!(target, Ok(Target::Local { folder }));
    }

    #[test_case(ssh("box", Some("/srv/app")), HERE, "/srv/app" ; "the_named_folder")]
    #[test_case(ssh("box", Some("src/app")), HERE, "src/app" ; "the_named_folder_in_the_home_there")]
    #[test_case(ssh("box", None), HERE, "here" ; "a_bare_host_means_the_same_folder_under_the_home_there")]
    #[test_case(ssh("box", None), HOME, "." ; "the_home_itself")]
    #[test_case(ssh("box", None), "/srv/app", "/srv/app" ; "a_folder_outside_of_the_home")]
    #[test_case(ssh("box", None), "/home/me2/app", "/home/me2/app" ; "the_home_of_another_user")]
    #[test_case(docker(None), HERE, "." ; "the_workdir_of_a_container")]
    #[test_case(docker(Some("/srv/app")), HERE, "/srv/app" ; "the_named_folder_in_a_container")]
    #[test_case(port("box", 80, None), HERE, "here" ; "the_same_folder_under_the_home_at_a_port")]
    #[test_case(port("box", 80, Some("/srv/app")), HERE, "/srv/app" ; "the_named_folder_at_a_port")]
    #[test_case(local(None), HERE, HERE ; "this_folder_on_this_machine")]
    #[test_case(local(Some("../lib")), HERE, "../lib" ; "the_named_folder_on_this_machine")]
    fn the_session_works_in(target: Target, here: &str, expected: &str) {
        let folder = target.folder(Path::new(here), Some(Path::new(HOME)));
        assert_eq!(folder, Path::new(expected));
    }

    #[test_case("box:/srv/app", "../lib", Some("box:/srv/app/../lib") ; "a_relative_folder_from_the_one_there")]
    #[test_case("box:/srv/app", "/srv/lib", Some("box:/srv/lib") ; "a_full_path")]
    #[test_case("box:/srv/app", "~/src", Some("box:src") ; "the_home_there_and_not_here")]
    #[test_case("box:/srv/app", "", Some("box:.") ; "nothing_is_the_home_there")]
    #[test_case("maki://box/srv/app", "~", Some("maki://box/~/.") ; "the_home_at_a_port")]
    #[test_case("docker://box/srv/app", "lib", Some("docker://box/srv/app/lib") ; "in_a_container")]
    #[test_case("docker://box/srv/app", "~/lib", None ; "a_home_nobody_here_knows")]
    fn cd_goes_from_the_folder_there(target: &str, to: &str, expected: Option<&str>) {
        let moved = target.parse::<Target>().unwrap();
        let moved = moved.moved(Path::new("/srv/app"), to);
        assert_eq!(moved.map(|it| it.to_string()).as_deref(), expected);
    }

    #[test_case("box", "/srv/app", "maki --remote box:/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "a_host")]
    #[test_case("me@box:/srv/app", "/srv/app", "maki --remote me@box:/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "a_host_and_folder")]
    #[test_case("box:/srv/app", "/srv/moved", "maki --remote box:/srv/moved -r 01965087-4c71-7f00-8000-000000000000" ; "a_session_that_works_elsewhere")]
    #[test_case("box", "/srv/my app;x", "maki --remote 'box:/srv/my app;x' -r 01965087-4c71-7f00-8000-000000000000" ; "a_folder_the_shell_would_split")]
    #[test_case("box", "not absolute", "maki --remote box -r 01965087-4c71-7f00-8000-000000000000" ; "a_folder_no_target_takes")]
    #[test_case("docker://box", "/srv/app", "maki --remote docker://box/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "a_container")]
    #[test_case("podman://box/srv/app", "/srv/my app", "maki --remote 'podman://box/srv/my app' -r 01965087-4c71-7f00-8000-000000000000" ; "a_folder_in_a_container_that_the_shell_would_split")]
    #[test_case("maki://box:80", "/srv/app", "maki --remote maki://box:80/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "a_port")]
    #[test_case("box", r"/srv/\'; reboot; #", r"maki --remote box:/srv/\\''\''; reboot; #' -r 01965087-4c71-7f00-8000-000000000000" ; "a_folder_that_fish_would_run")]
    #[test_case("box", "/srv/a\n\n  reboot\n\u{202e}", "maki --remote 'box:/srv/a    reboot ' -r 01965087-4c71-7f00-8000-000000000000" ; "a_folder_of_many_lines")]
    #[test_case("local", "/srv/app", "maki --remote local:/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "this_machine")]
    fn a_session_is_opened_again_with(target: &str, folder: &str, expected: &str) {
        let target: Target = target.parse().unwrap();
        assert_eq!(target.resume_command(SESSION, Path::new(folder)), expected);
    }

    #[test_case("me@box", "ssh me@box '{maki} -p'" ; "a_host")]
    #[test_case("box:/srv/app", "ssh box 'cd /srv/app && {maki} -p'" ; "a_host_and_folder")]
    #[test_case("docker://box", "docker exec -i box maki -p" ; "a_container")]
    #[test_case("podman://box/srv/my app", "podman exec -i -w '/srv/my app' box maki -p" ; "a_folder_in_a_container")]
    #[test_case("maki://box/srv/app", "cd /srv/app && maki -p" ; "a_port")]
    #[test_case("local", "maki -p" ; "this_machine")]
    #[test_case("local:/srv/app", "cd /srv/app && maki -p" ; "a_folder_of_this_machine")]
    fn a_script_runs(target: &str, expected: &str) {
        let expected = expected.replace(THERE_PLACEHOLDER, MAKI_THERE);
        assert_eq!(target.parse::<Target>().unwrap().script_command(), expected);
    }
}
