//! The files of a session's folder, for the file picker of its clients. They come from the
//! walk that the plugins of this process share, so they follow `.gitignore` and rank as they
//! do there.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use maki_agent::{FileQuery, file_index};
use maki_protocol::{ApiError, FileSearch, FoundFiles, RejectCode};
use tokio::time::{Instant, sleep};

use super::{LocalHost, blocking, internal, rejected};

/// More rows than a screen has, in a few KB.
const MAX_FOUND: usize = 100;
/// How long the first walk of a folder may take to find the first file.
const WALK_WAIT: Duration = Duration::from_secs(1);
const WALK_POLL: Duration = Duration::from_millis(5);
/// A picker that opens gets the tree as it is, and asks again until the walk for that is over.
/// A walk this young is that one.
const WALK_FRESH: Duration = Duration::from_secs(1);
const UNREADABLE: &str = "cannot list the folder";
const WALKER_CRASHED: &str = "the file scanner crashed";
static NEVER: AtomicBool = AtomicBool::new(false);

impl LocalHost {
    /// What the walk has by now, so the first rows of a large tree show at once. Holds no reader
    /// of the walk between two calls, since the last one to go stops it, and the next call would
    /// start it over.
    pub(super) async fn find_files(&self, search: FileSearch) -> Result<FoundFiles, ApiError> {
        let FileSearch { cwd, query } = search;
        let cwd = self.in_folder(cwd).await?;
        // Nothing is typed yet in a picker that opens.
        let is_opened = query.is_empty();
        let index = blocking(move || {
            // An empty folder and one nobody can read leave the same empty list.
            cwd.read_dir().map(|_| {
                let index = file_index(&cwd);
                if is_opened {
                    index.rescan_after(WALK_FRESH);
                }
                index
            })
        })
        .await?
        .map_err(|error| rejected(RejectCode::InvalidValue, &format!("{UNREADABLE}: {error}")))?;
        let gives_up = Instant::now() + WALK_WAIT;
        let is_blank = || {
            let corpus = index.corpus();
            corpus.is_empty() && !corpus.complete
        };
        while is_blank() && Instant::now() < gives_up {
            sleep(WALK_POLL).await;
        }
        let ranked = blocking(move || {
            // Ahead of the query, or a walk that ends in between would pass for read.
            let is_behind = index.is_behind();
            let request = FileQuery {
                query: &query,
                limit: MAX_FOUND,
                highlights: false,
            };
            let ranked = index.query(&request, &NEVER)?;
            Some((ranked, is_behind))
        })
        .await?;
        let Some((ranked, is_behind)) = ranked else {
            return Ok(FoundFiles::default());
        };
        if ranked.crashed && ranked.items.is_empty() {
            return Err(internal(&WALKER_CRASHED));
        }
        Ok(FoundFiles {
            paths: ranked.items.into_iter().map(|item| item.path).collect(),
            complete: ranked.complete && !is_behind,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use maki_protocol::SessionApi;
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use tokio::time::timeout;

    use super::*;
    use crate::host::HostSettings;
    use crate::testing::{ScriptedProvider, local_host};

    const MAIN: &str = "main.rs";
    const NOTES: &str = "notes.md";
    const IGNORED: &str = "main.log";
    const IGNORE_FILE: &str = ".gitignore";
    const GIT_DIR: &str = ".git";
    const TOO_OLD: &str = "the host kept on with the list of the walk before";
    const LISTED: &str = "the host listed a folder that is not its own";

    fn host_of(folder: &TempDir, state: &TempDir) -> LocalHost {
        let settings = HostSettings {
            folder: Some(folder.path().canonicalize().unwrap()),
            ..HostSettings::default()
        };
        let storage = StateDir::from_path(state.path().to_path_buf());
        local_host(ScriptedProvider::new(Vec::new()), storage, settings)
    }

    async fn found(host: &LocalHost, cwd: &Path, query: &str) -> Vec<String> {
        loop {
            let search = FileSearch {
                cwd: cwd.to_path_buf(),
                query: query.into(),
            };
            let found = host.files(search).await.unwrap();
            if found.complete {
                return found.paths;
            }
        }
    }

    #[tokio::test]
    async fn what_git_ignores_is_left_out_and_the_best_match_comes_first() {
        let (folder, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::create_dir(folder.path().join(GIT_DIR)).unwrap();
        fs::write(folder.path().join(IGNORE_FILE), IGNORED).unwrap();
        for file in [MAIN, NOTES, IGNORED] {
            fs::write(folder.path().join(file), "").unwrap();
        }
        let host = host_of(&folder, &state);

        let mut all = found(&host, folder.path(), "").await;
        all.sort();
        assert_eq!(all, [IGNORE_FILE, MAIN, NOTES]);
        assert_eq!(found(&host, folder.path(), "main").await, [MAIN]);
    }

    #[tokio::test]
    async fn an_answer_has_a_limit() {
        let (folder, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        for nth in 0..=MAX_FOUND {
            fs::write(folder.path().join(format!("{nth}.rs")), "").unwrap();
        }
        let host = host_of(&folder, &state);
        assert_eq!(found(&host, folder.path(), "").await.len(), MAX_FOUND);
    }

    /// The picker of a tab in this process walked anew each time it opened, and the walk before
    /// can be so young that nothing else asks for another.
    #[tokio::test]
    async fn a_picker_that_opens_has_a_file_that_just_came() {
        let (folder, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::write(folder.path().join(MAIN), "").unwrap();
        let host = host_of(&folder, &state);
        assert_eq!(found(&host, folder.path(), "").await, [MAIN]);

        fs::write(folder.path().join(NOTES), "").unwrap();
        let has_come = async {
            while found(&host, folder.path(), "").await.len() < 2 {
                sleep(WALK_POLL).await;
            }
        };
        timeout(WALK_WAIT * 10, has_come).await.expect(TOO_OLD);
    }

    #[tokio::test]
    async fn a_folder_that_is_gone_is_no_empty_one() {
        let (folder, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let provider = ScriptedProvider::new(Vec::new());
        let host = local_host(provider, storage, HostSettings::default());
        let search = FileSearch {
            cwd: folder.path().join(NOTES),
            query: String::new(),
        };
        let refused = host.files(search).await.map_err(|error| error.to_string());
        assert!(refused.unwrap_err().contains(UNREADABLE));
    }

    #[tokio::test]
    async fn another_folder_is_refused() {
        let dirs = [(); 3].map(|()| TempDir::new().unwrap());
        let [folder, state, other] = &dirs;
        let search = FileSearch {
            cwd: other.path().to_path_buf(),
            query: String::new(),
        };
        let refused = host_of(folder, state).files(search).await;
        let is_refused = matches!(refused, Err(ApiError::Rejected { .. }));
        assert!(is_refused, "{LISTED}");
    }
}
