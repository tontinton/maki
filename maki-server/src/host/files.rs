//! The files of the host's folder, for the file picker of a client on another machine. They
//! come from the walk the pickers on this machine share, so they follow `.gitignore` and
//! rank as they do there.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use maki_agent::{FileQuery, file_index};
use maki_protocol::{ApiError, FileSearch, FoundFiles};
use tokio::time::{Instant, sleep};

use super::{LocalHost, blocking};

/// More rows than a screen has, in a few KB.
const MAX_FOUND: usize = 100;
/// How long the first walk of a folder may hold up an answer.
const WALK_WAIT: Duration = Duration::from_secs(1);
const WALK_POLL: Duration = Duration::from_millis(20);
static NEVER: AtomicBool = AtomicBool::new(false);

impl LocalHost {
    /// Holds no reader of the walk between two calls, since the last one to go stops it, and
    /// the next call would start it over.
    pub(super) async fn find_files(&self, search: FileSearch) -> Result<FoundFiles, ApiError> {
        let FileSearch { cwd, query } = search;
        let cwd = self.in_folder(cwd).await?;
        let index = blocking(move || file_index(&cwd)).await?;
        let gives_up = Instant::now() + WALK_WAIT;
        while !index.corpus().complete && Instant::now() < gives_up {
            sleep(WALK_POLL).await;
        }
        let ranked = blocking(move || {
            let request = FileQuery {
                query: &query,
                limit: MAX_FOUND,
                highlights: false,
            };
            index.query(&request, &NEVER)
        })
        .await?;
        Ok(
            ranked.map_or_else(FoundFiles::default, |ranked| FoundFiles {
                paths: ranked.items.into_iter().map(|item| item.path).collect(),
                complete: ranked.complete,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use maki_protocol::SessionApi;
    use maki_storage::StateDir;
    use tempfile::TempDir;

    use super::*;
    use crate::host::HostSettings;
    use crate::testing::{ScriptedProvider, local_host};

    const MAIN: &str = "main.rs";
    const NOTES: &str = "notes.md";
    const IGNORED: &str = "main.log";
    const IGNORE_FILE: &str = ".gitignore";
    const GIT_DIR: &str = ".git";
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
