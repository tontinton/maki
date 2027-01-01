//! The one folder of a host that serves clients over a wire, see
//! [`HostSettings::folder`]. A session anywhere else would run under the config, `.env`,
//! plugins and trust of this one, so this is checked here and nowhere before.
//!
//! [`HostSettings::folder`]: super::HostSettings::folder

use std::fs;
use std::path::PathBuf;

use maki_protocol::{ApiError, RejectCode};

use super::{LocalHost, blocking, rejected};

const OTHER_FOLDER: &str = "this host only opens sessions in";

impl LocalHost {
    /// `cwd` as a session here gets it, however it is spelled, or the refusal.
    pub(super) async fn in_folder(&self, cwd: PathBuf) -> Result<PathBuf, ApiError> {
        let Some(folder) = self.params.settings.folder.clone() else {
            return Ok(cwd);
        };
        blocking(move || match fs::canonicalize(&cwd) {
            Ok(found) if found == folder => Ok(folder),
            _ => Err(rejected(
                RejectCode::InvalidValue,
                &format!(
                    "{OTHER_FOLDER} {}, not in {}",
                    folder.display(),
                    cwd.display()
                ),
            )),
        })
        .await?
    }

    /// Its sessions are stored under the canonical folder, which a client may not name.
    pub(super) async fn listed_folder(&self, cwd: PathBuf) -> Result<PathBuf, ApiError> {
        match self.params.settings.folder {
            Some(_) => blocking(move || fs::canonicalize(&cwd).unwrap_or(cwd)).await,
            None => Ok(cwd),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use maki_agent::session::{StoredSession, store_new};
    use maki_protocol::{
        BackgroundMode, ExcludedTools, ListFilter, OpenSession, Policy, QuestionMode, SessionApi,
        SessionId, SessionInfo, StartConfig,
    };
    use maki_providers::Message;
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::host::HostSettings;
    use crate::testing::{ScriptedProvider, local_host};

    const MODEL: &str = "scripted/model";
    const SAID: &str = "hi";
    const LINK: &str = "link";
    const TAKEN: &str = "the host opened a session of another folder";

    struct Rig {
        host: LocalHost,
        storage: StateDir,
        /// The host's folder, another one, and a link to the first.
        own: PathBuf,
        other: PathBuf,
        link: PathBuf,
        _dirs: [TempDir; 3],
    }

    impl Rig {
        fn new() -> Self {
            let dirs = [(); 3].map(|()| TempDir::new().unwrap());
            let [state, own, other] = dirs
                .each_ref()
                .map(|dir| dir.path().canonicalize().unwrap());
            let link = state.join(LINK);
            symlink(&own, &link).unwrap();
            let storage = StateDir::from_path(state);
            let settings = HostSettings {
                folder: Some(own.clone()),
                ..HostSettings::default()
            };
            Self {
                host: local_host(ScriptedProvider::new(Vec::new()), storage.clone(), settings),
                storage,
                own,
                other,
                link,
                _dirs: dirs,
            }
        }

        fn stored_in(&self, folder: &Path) -> SessionId {
            let mut session = StoredSession::new(MODEL, &folder.to_string_lossy());
            session.replace_messages(vec![Message::user(SAID.into())]);
            SessionId(store_new(session, &self.storage).unwrap().to_string())
        }

        async fn opens(&self, request: OpenSession) -> Result<SessionInfo, ApiError> {
            self.host.open(request).await
        }
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    fn new(cwd: &Path) -> OpenSession {
        OpenSession::New {
            id: None,
            cwd: cwd.to_path_buf(),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        }
    }

    fn resume(id: SessionId, cwd: Option<&Path>) -> OpenSession {
        OpenSession::Resume {
            id,
            cwd: cwd.map(Path::to_path_buf),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        }
    }

    fn fork(source: SessionId, cwd: Option<&Path>) -> OpenSession {
        OpenSession::Fork {
            source,
            id: None,
            cwd: cwd.map(Path::to_path_buf),
            at: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        }
    }

    #[test_case(|rig| new(&rig.other) ; "a_new_one")]
    #[test_case(|rig| new(&rig.own.join("gone")) ; "a_folder_that_is_not_there")]
    #[test_case(|rig| resume(rig.stored_in(&rig.own), Some(&rig.other)) ; "a_resume_that_moves_away")]
    #[test_case(|rig| resume(rig.stored_in(&rig.other), None) ; "a_resume_where_it_ran")]
    #[test_case(|rig| fork(rig.stored_in(&rig.own), Some(&rig.other)) ; "a_fork")]
    #[tokio::test]
    async fn another_folder_is_refused(request: fn(&Rig) -> OpenSession) {
        let rig = Rig::new();
        let refused = rig.opens(request(&rig)).await.expect_err(TAKEN);
        let is_named = |folder: &Path| refused.to_string().contains(&*folder.to_string_lossy());
        assert!(is_named(&rig.own), "{refused}");
    }

    #[test_case(|rig| new(&rig.link) ; "a_new_one_through_a_link")]
    #[test_case(|rig| resume(rig.stored_in(&rig.own), None) ; "a_resume_where_it_ran")]
    #[test_case(|rig| resume(rig.stored_in(&rig.other), Some(&rig.link)) ; "a_resume_that_moves_here")]
    #[test_case(|rig| fork(rig.stored_in(&rig.other), None) ; "a_fork_that_names_none")]
    #[tokio::test]
    async fn a_session_runs_in_the_folder_of_the_host(request: fn(&Rig) -> OpenSession) {
        let rig = Rig::new();
        let opened = rig.opens(request(&rig)).await.unwrap();
        assert_eq!(opened.cwd, rig.own);
    }

    #[tokio::test]
    async fn a_link_lists_the_sessions_of_its_folder() {
        let rig = Rig::new();
        let stored = rig.stored_in(&rig.own);
        let filter = ListFilter {
            cwd: Some(rig.link.clone()),
            ..ListFilter::default()
        };
        let listed = rig.host.list(filter).await.unwrap();
        let ids: Vec<_> = listed.into_iter().map(|summary| summary.id).collect();
        assert_eq!(ids, [stored]);
    }
}
