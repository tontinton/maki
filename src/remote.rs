//! Where `--remote` reaches the host of a folder: on this machine, or over ssh, which runs
//! `maki attach --stdio` there.

use std::fmt;
#[cfg(any(unix, test))]
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;

use shell_words::quote;
use thiserror::Error;

/// An ssh host of this name is still reached as `me@local`.
const LOCAL: &str = "local";
const FOLDER_SEPARATOR: char = ':';
const SCRIPT: &str = "maki -p";

/// A machine that keeps sessions running, and a folder of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `host[:folder]`. `host` is anything `ssh` takes as a destination, like
    /// `me@box` or a `Host` alias of `~/.ssh/config`. `folder` is where the
    /// session works on the host, else the folder it runs in here.
    Ssh {
        host: String,
        folder: Option<PathBuf>,
    },
    /// `local[:folder]`: this machine.
    Local { folder: Option<PathBuf> },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TargetError {
    #[error("name a host, like `box` or `box:/home/me/app`")]
    NoHost,
    #[error(
        "the folder after `{0}:` must be an absolute path on the host, like `{0}:/home/me/app`"
    )]
    RelativeFolder(String),
}

#[cfg(any(unix, test))]
impl Target {
    /// The folder the session works in on the host: the one named, else
    /// `here`, which a host of this machine shares.
    pub fn folder(&self, here: &Path) -> PathBuf {
        match self {
            Self::Ssh { folder, .. } | Self::Local { folder } => {
                folder.clone().unwrap_or_else(|| here.to_path_buf())
            }
        }
    }

    /// The command that opens `session` in the TUI again, which it prints as
    /// it exits. It names the `folder` of the session, or a shell in another
    /// one would move it there.
    pub fn resume_command(&self, session: &str, folder: &Path) -> String {
        let mut target = self.clone();
        if folder.is_absolute() {
            let (Self::Ssh { folder: named, .. } | Self::Local { folder: named }) = &mut target;
            *named = Some(folder.to_owned());
        }
        format!("maki --remote {} -r {session}", quote(&target.to_string()))
    }
}

#[cfg(unix)]
impl Target {
    /// The host in the status bar, in front of the folder.
    pub fn host(&self) -> &str {
        match self {
            Self::Ssh { host, .. } => host,
            Self::Local { .. } => LOCAL,
        }
    }
}

impl Target {
    /// What a script runs instead of `--remote`.
    pub fn script_command(&self) -> String {
        let (Self::Ssh { folder, .. } | Self::Local { folder }) = self;
        let script = folder.as_ref().map_or_else(
            || SCRIPT.to_owned(),
            |folder| format!("cd {} && {SCRIPT}", quote(&folder.to_string_lossy())),
        );
        match (self, folder) {
            (Self::Local { .. }, _) => script,
            (Self::Ssh { host, .. }, None) => format!("ssh {} {script}", quote(host)),
            (Self::Ssh { host, .. }, Some(_)) => format!("ssh {} {}", quote(host), quote(&script)),
        }
    }
}

impl FromStr for Target {
    type Err = TargetError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (host, folder) = match raw.split_once(FOLDER_SEPARATOR) {
            Some((host, folder)) => (host, Some(folder).filter(|folder| !folder.is_empty())),
            None => (raw, None),
        };
        if host.is_empty() {
            return Err(TargetError::NoHost);
        }
        let folder = folder.map(PathBuf::from);
        if folder.as_ref().is_some_and(|folder| !folder.is_absolute()) {
            return Err(TargetError::RelativeFolder(host.to_owned()));
        }
        Ok(match host {
            LOCAL => Self::Local { folder },
            host => Self::Ssh {
                host: host.to_owned(),
                folder,
            },
        })
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (host, folder) = match self {
            Self::Ssh { host, folder } => (host.as_str(), folder),
            Self::Local { folder } => (LOCAL, folder),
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
    const SESSION: &str = "01965087-4c71-7f00-8000-000000000000";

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

    #[test_case("box", ssh("box", None) ; "a_host")]
    #[test_case("me@box", ssh("me@box", None) ; "a_user_at_a_host")]
    #[test_case("box:", ssh("box", None) ; "an_empty_folder")]
    #[test_case("box:/srv/app", ssh("box", Some("/srv/app")) ; "a_host_and_folder")]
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
    #[test_case("box:app", TargetError::RelativeFolder("box".into()) ; "a_relative_folder")]
    #[test_case("local:app", TargetError::RelativeFolder("local".into()) ; "a_relative_folder_of_this_machine")]
    fn a_bad_target_says_what_to_write(raw: &str, expected: TargetError) {
        assert_eq!(raw.parse::<Target>(), Err(expected));
    }

    #[test_case(ssh("box", Some("/srv/app")), "/srv/app" ; "the_named_folder")]
    #[test_case(ssh("box", None), HERE ; "this_folder_without_one")]
    #[test_case(local(None), HERE ; "this_folder_on_this_machine")]
    #[test_case(local(Some("/srv/app")), "/srv/app" ; "the_named_folder_on_this_machine")]
    fn the_session_works_in(target: Target, expected: &str) {
        assert_eq!(target.folder(Path::new(HERE)), Path::new(expected));
    }

    #[test_case("box", "/srv/app", "maki --remote box:/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "a_host")]
    #[test_case("me@box:/srv/app", "/srv/app", "maki --remote me@box:/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "a_host_and_folder")]
    #[test_case("box:/srv/app", "/srv/moved", "maki --remote box:/srv/moved -r 01965087-4c71-7f00-8000-000000000000" ; "a_session_that_works_elsewhere")]
    #[test_case("box", "/srv/my app;x", "maki --remote 'box:/srv/my app;x' -r 01965087-4c71-7f00-8000-000000000000" ; "a_folder_the_shell_would_split")]
    #[test_case("box", "not absolute", "maki --remote box -r 01965087-4c71-7f00-8000-000000000000" ; "a_folder_no_target_takes")]
    #[test_case("local", "/srv/app", "maki --remote local:/srv/app -r 01965087-4c71-7f00-8000-000000000000" ; "this_machine")]
    fn a_session_is_opened_again_with(target: &str, folder: &str, expected: &str) {
        let target: Target = target.parse().unwrap();
        assert_eq!(target.resume_command(SESSION, Path::new(folder)), expected);
    }

    #[test_case("me@box", "ssh me@box maki -p" ; "a_host")]
    #[test_case("box:/srv/app", "ssh box 'cd /srv/app && maki -p'" ; "a_host_and_folder")]
    #[test_case("local", "maki -p" ; "this_machine")]
    #[test_case("local:/srv/app", "cd /srv/app && maki -p" ; "a_folder_of_this_machine")]
    fn a_script_runs(target: &str, expected: &str) {
        assert_eq!(target.parse::<Target>().unwrap().script_command(), expected);
    }
}
