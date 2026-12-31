//! Where a session works, as its clients show it: the folder, and what git has checked out
//! there. A checkout is nothing the session does, so the host watches the disk for it.

use std::fs;
use std::future::pending;
use std::path::{Path, PathBuf};

use maki_protocol::{Location, SessionEvent};
use maki_storage::paths::tilde;
use notify::{Config, Event, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::watch;
use tracing::warn;

use super::log::EventLog;

const GIT: &str = ".git";
const HEAD: &str = "HEAD";
/// How the `.git` file of a worktree names its directory.
const GIT_DIR: &str = "gitdir: ";
/// How `HEAD` names a branch. Without one it is the id of a commit.
const BRANCH: &str = "ref: refs/heads/";
const SHORT_COMMIT: usize = 7;

pub(super) struct Place {
    folder: String,
    branch: watch::Receiver<Option<String>>,
    /// Nobody reads this. Dropping it stops notify's event thread and closes the inotify
    /// fd, so it goes with the session.
    _watcher: Option<RecommendedWatcher>,
}

impl Place {
    /// Reads the disk. Later only the thread of the watcher does, so a slow disk holds up
    /// no session.
    pub(super) fn at(cwd: &Path) -> Self {
        let (told, branch) = watch::channel(None);
        Self {
            folder: tilde(cwd),
            branch,
            _watcher: find_git_dir(cwd).and_then(|git_dir| watch_head(&git_dir, told)),
        }
    }

    /// Waits for good where nothing is watched.
    pub(super) async fn changed(&mut self) {
        if self.branch.changed().await.is_err() {
            pending().await
        }
    }

    /// `HEAD` is written for more than another branch, so one that is as it was told says
    /// nothing.
    pub(super) fn tell(&mut self, log: &mut EventLog) {
        let location = Location {
            folder: self.folder.clone(),
            branch: self.branch.borrow_and_update().clone(),
        };
        if log.view.location.as_ref() != Some(&location) {
            log.publish(None, None, SessionEvent::Location(location));
        }
    }
}

/// Puts into `told` what is checked out, and again on each change while the watcher lives.
///
/// Access events are left out. Reading `HEAD` is one, so a watcher that took them would
/// wake itself with each look, for as long as the session is open.
fn watch_head(git_dir: &Path, told: watch::Sender<Option<String>>) -> Option<RecommendedWatcher> {
    let (changed, dir) = (told.clone(), git_dir.to_path_buf());
    let on_event = move |event: Result<Event, _>| {
        if event.is_ok_and(|event| event.paths.iter().any(|path| path.ends_with(HEAD))) {
            let _ = changed.send(checked_out(&dir));
        }
    };
    let config = Config::default().with_event_kinds(EventKindMask::CORE);
    let watcher = RecommendedWatcher::new(on_event, config).and_then(|mut watcher| {
        watcher.watch(git_dir, RecursiveMode::NonRecursive)?;
        Ok(watcher)
    });
    // Behind the start of the watcher, or nobody would hear of a checkout in between. The
    // look holds the channel, so it is never older than one of the watcher it replaces.
    told.send_modify(|branch| *branch = checked_out(git_dir));
    watcher
        .inspect_err(|error| {
            warn!(%error, git_dir = %git_dir.display(), "git branch watcher unavailable");
        })
        .ok()
}

fn checked_out(git_dir: &Path) -> Option<String> {
    let head = fs::read_to_string(git_dir.join(HEAD)).ok()?;
    let head = head.trim();
    let shown = head
        .strip_prefix(BRANCH)
        .or_else(|| head.get(..SHORT_COMMIT));
    shown.map(str::to_owned)
}

fn find_git_dir(cwd: &Path) -> Option<PathBuf> {
    for dir in cwd.ancestors() {
        let git = dir.join(GIT);
        if git.is_dir() {
            return Some(git);
        }
        if let Ok(link) = fs::read_to_string(&git) {
            // Joining an absolute path gives that path.
            return Some(dir.join(link.trim().strip_prefix(GIT_DIR)?.trim_start()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, ExcludedTools, OpenSession, Policy,
        QuestionMode, SessionApi, StartConfig, Subscriber,
    };
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::host::HostSettings;
    use crate::testing::{ScriptedProvider, Watch, local_host};

    const MAIN: &str = "ref: refs/heads/main\n";
    const FEATURE: &str = "ref: refs/heads/feature/foo\n";
    const DETACHED: &str = "abc1234deadbeef\n";
    const SUBDIR: &str = "sub";
    const WORKTREE: &str = "wt";
    const LOCK: &str = "HEAD.lock";
    const CLIENT: &str = "place-tests";

    /// As git does it.
    fn check_out(git_dir: &Path, head: &str) {
        let lock = git_dir.join(LOCK);
        fs::write(&lock, head).unwrap();
        fs::rename(lock, git_dir.join(HEAD)).unwrap();
    }

    fn repo(head: &str) -> (TempDir, PathBuf) {
        let repo = TempDir::new().unwrap();
        let git_dir = repo.path().join(GIT);
        fs::create_dir(&git_dir).unwrap();
        check_out(&git_dir, head);
        (repo, git_dir)
    }

    fn branch_at(cwd: &Path) -> Option<String> {
        Place::at(cwd).branch.borrow().clone()
    }

    #[test_case(MAIN, "main" ; "a_branch")]
    #[test_case(FEATURE, "feature/foo" ; "a_branch_with_a_slash")]
    #[test_case(DETACHED, "abc1234" ; "a_commit")]
    fn a_folder_of_a_repository_has_its_branch(head: &str, shown: &str) {
        let (repo, _) = repo(head);
        let sub = repo.path().join(SUBDIR);
        fs::create_dir(&sub).unwrap();
        for folder in [repo.path(), &sub] {
            assert_eq!(branch_at(folder).as_deref(), Some(shown));
        }
    }

    #[test]
    fn a_folder_outside_of_a_repository_has_no_branch() {
        assert_eq!(branch_at(TempDir::new().unwrap().path()), None);
    }

    #[test_case(false ; "by_its_whole_path")]
    #[test_case(true ; "from_the_worktree")]
    fn a_worktree_has_a_branch_of_its_own(is_relative: bool) {
        let (repo, git_dir) = repo(MAIN);
        let own = git_dir.join(WORKTREE);
        fs::create_dir(&own).unwrap();
        check_out(&own, FEATURE);
        let worktree = repo.path().join(WORKTREE);
        fs::create_dir(&worktree).unwrap();
        let named = match is_relative {
            true => Path::new("..").join(GIT).join(WORKTREE),
            false => own,
        };
        let link = format!("{GIT_DIR}{}\n", named.display());
        fs::write(worktree.join(GIT), link).unwrap();

        assert_eq!(branch_at(&worktree).as_deref(), Some("feature/foo"));
    }

    /// The first client finds it in its catch-up. A checkout that ends where it began is no
    /// news.
    #[tokio::test]
    async fn clients_hear_of_a_checkout() {
        let (repo, git_dir) = repo(MAIN);
        let state = TempDir::new().unwrap();
        let host = local_host(
            ScriptedProvider::new(Vec::new()),
            StateDir::from_path(state.path().to_path_buf()),
            HostSettings::default(),
        );
        let request = OpenSession::New {
            id: None,
            cwd: repo.path().to_path_buf(),
            policy: Policy {
                background: BackgroundMode::Blocking,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(request).await.unwrap();
        let subscriber = Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        let mut watch = Watch::attach(&host, &session.id, subscriber).await;
        let on = |branch: &str| Location {
            folder: tilde(&session.cwd),
            branch: Some(branch.into()),
        };
        assert_eq!(watch.view.location, Some(on("main")));

        check_out(&git_dir, MAIN);
        check_out(&git_dir, FEATURE);

        let told = watch.find(|told| match &told.event {
            SessionEvent::Location(location) => Some(location.clone()),
            _ => None,
        });
        assert_eq!(told.await, on("feature/foo"));
    }
}
