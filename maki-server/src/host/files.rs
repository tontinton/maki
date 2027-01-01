//! The files of a session's folder, for the file picker of its clients and the popup at their
//! caret, where the sources of plugins add rows. The files come from the walk that the plugins
//! of this process share, so they follow `.gitignore` and rank as they do there.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures::future::join;
use maki_agent::{FileQuery, file_index};
use maki_protocol::{ApiError, FileSearch, FoundFiles, Offers, RejectCode};
use tokio::time::{Instant, sleep, timeout};

use super::{LocalHost, blocking, internal, rejected};

/// More rows than a screen has, in a few KB.
const MAX_FOUND: usize = 100;
/// How long the first walk of a folder may take to find the first file.
const WALK_WAIT: Duration = Duration::from_secs(1);
const WALK_POLL: Duration = Duration::from_millis(5);
/// A picker that opens gets the tree as it is, and asks again until the walk for that is over.
/// A walk this young is that one.
const WALK_FRESH: Duration = Duration::from_secs(1);
/// What opens the popup of files.
const FILES: char = '@';
/// The rows of a popup without the plugin that has an option for it.
const MAX_ITEMS: usize = 10;
/// Files come without the plugins if those hang.
const PLUGINS_WAIT: Duration = Duration::from_secs(1);
const UNREADABLE: &str = "cannot list the folder";
const WALKER_CRASHED: &str = "the file scanner crashed";
static NEVER: AtomicBool = AtomicBool::new(false);

impl LocalHost {
    /// What the walk has by now, so the first rows of a large tree show at once. Holds no reader
    /// of the walk between two calls, since the last one to go stops it, and the next call would
    /// start it over.
    async fn ranked(cwd: PathBuf, query: String) -> Result<FoundFiles, ApiError> {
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
            offers: None,
        })
    }

    pub(super) async fn find_files(&self, mut search: FileSearch) -> Result<FoundFiles, ApiError> {
        search.cwd = self.in_folder(search.cwd).await?;
        let files = Self::ranked(search.cwd.clone(), search.query.clone());
        let Some(mention) = &search.mention else {
            return files.await;
        };
        if mention.trigger != FILES {
            let offers = self.offers(&search).await;
            return Ok(FoundFiles {
                offers,
                complete: true,
                ..FoundFiles::default()
            });
        }
        let (found, offers) = join(files, self.offers(&search)).await;
        Ok(FoundFiles { offers, ..found? })
    }

    /// Files complete without any plugin, unless the user switched that one off.
    async fn offers(&self, search: &FileSearch) -> Option<Offers> {
        let plain = (search.mention.as_ref()?.trigger == FILES).then(|| Offers {
            max_items: MAX_ITEMS,
            rows: Vec::new(),
            complete: true,
        });
        let Some(lua) = &self.params.lua else {
            return plain;
        };
        timeout(PLUGINS_WAIT, lua.offers(search))
            .await
            .unwrap_or(plain)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use maki_config::PluginsConfig;
    use maki_lua::{Interaction, PluginHost};
    use maki_protocol::{Mention, SessionApi, SessionId};
    use maki_storage::StateDir;
    use maki_storage::id::MakiId;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::host::{HostParams, HostSettings};
    use crate::lua::LuaHost;
    use crate::testing::{ScriptedProvider, ScriptedStack, local_host};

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
                mention: None,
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
            mention: None,
        };
        let refused = host.files(search).await.map_err(|error| error.to_string());
        assert!(refused.unwrap_err().contains(UNREADABLE));
    }

    const SOURCES: &str = r##"
maki.api.set_slot("completion.sources", function(prev, sources)
  table.insert(sources, {
    trigger = "#",
    name = "slow",
    complete = function(query, ctx)
      maki.async.sleep(50)
      return { { text = "#" .. query, label = ctx.cwd } }
    end,
  })
  table.insert(sources, {
    trigger = "@",
    name = "people",
    complete = function() return { { text = "@ann", score = 1 } } end,
  })
  return prev(sources)
end)
"##;
    const LAYER: &str = "layer";
    const COMPLETION: &str = "completion";

    /// What the popup gets for `query` behind `trigger`, once all of it is there.
    async fn offered(host: &LocalHost, cwd: &Path, trigger: char, query: &str) -> FoundFiles {
        let mention = Mention {
            session: SessionId(MakiId::generate().to_string()),
            client: LAYER.into(),
            nth: u32::from(trigger),
            trigger,
            start: 0,
        };
        let search = FileSearch {
            cwd: cwd.to_path_buf(),
            query: query.into(),
            mention: Some(mention),
        };
        loop {
            let found = host.files(search.clone()).await.unwrap();
            if found.complete && found.offers.as_ref().is_none_or(|it| it.complete) {
                return found;
            }
            sleep(WALK_POLL).await;
        }
    }

    fn texts(found: &FoundFiles) -> Vec<&str> {
        let offers = found.offers.as_ref().unwrap();
        offers.rows.iter().map(|row| row.text.as_str()).collect()
    }

    #[test_case(true ; "switched_on")]
    #[test_case(false ; "switched_off")]
    #[tokio::test]
    async fn the_popup_has_the_files_and_what_plugins_offer(is_on: bool) {
        let (folder, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::write(folder.path().join(MAIN), "").unwrap();
        let mut plugins = PluginHost::start(Arc::default(), Interaction::Clients, true).unwrap();
        if is_on {
            let completion = PluginsConfig {
                enabled: true,
                names: vec![COMPLETION.into()],
                ..PluginsConfig::default()
            };
            plugins.load_builtins(&completion).unwrap();
            plugins.load_source(LAYER, SOURCES).unwrap();
        }
        let stack = ScriptedStack::new(ScriptedProvider::new(Vec::new()));
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = LocalHost::new(HostParams {
            lua: Some(LuaHost::shared(plugins.event_handle())),
            ..HostParams::new(Arc::new(stack), storage)
        });

        let files = offered(&host, folder.path(), '@', "main").await;
        let issues = offered(&host, folder.path(), '#', "12").await;
        assert_eq!(files.paths, [MAIN]);
        assert!(issues.paths.is_empty());
        assert!(
            offered(&host, folder.path(), '$', "")
                .await
                .offers
                .is_none()
        );
        if !is_on {
            assert!(files.offers.is_none() && issues.offers.is_none());
            return;
        }
        assert_eq!(texts(&files), ["@ann"]);
        assert_eq!(texts(&issues), ["#12"]);
        let label = issues.offers.unwrap().rows[0].label.clone();
        assert_eq!(label, Some(folder.path().display().to_string()));
    }

    #[tokio::test]
    async fn a_host_without_plugins_completes_files() {
        let (folder, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::write(folder.path().join(MAIN), "").unwrap();
        let host = host_of(&folder, &state);
        let found = offered(&host, folder.path(), FILES, "").await;
        assert_eq!(found.paths, [MAIN]);
        assert_eq!(found.offers.unwrap().max_items, MAX_ITEMS);
        assert!(
            offered(&host, folder.path(), '#', "")
                .await
                .offers
                .is_none()
        );
    }

    #[tokio::test]
    async fn another_folder_is_refused() {
        let dirs = [(); 3].map(|()| TempDir::new().unwrap());
        let [folder, state, other] = &dirs;
        let search = FileSearch {
            cwd: other.path().to_path_buf(),
            query: String::new(),
            mention: None,
        };
        let refused = host_of(folder, state).files(search).await;
        let is_refused = matches!(refused, Err(ApiError::Rejected { .. }));
        assert!(is_refused, "{LISTED}");
    }
}
