//! `/trust` in a TUI on a host of another process: the yes of a user who typed it. It goes by
//! what the host had told him, so what the project added since is asked about at the next start,
//! as with a `/trust` in a TUI that runs its own sessions.

use maki_config::project::{self, TrustState};
use maki_protocol::{ApiError, SessionId, TrustGrant};

use super::{LocalHost, blocking, internal, not_found, session_ref};

impl LocalHost {
    /// See [`maki_protocol::SessionApi::trust`].
    pub(super) async fn grant_trust(&self, id: &SessionId) -> Result<TrustGrant, ApiError> {
        let live = self.registry.find(session_ref(id)?.id());
        let (_, hosted) = live.ok_or_else(|| not_found(id))?;
        let Some(question) = hosted.trust.grantable().cloned() else {
            return Ok(match *hosted.trust {
                TrustState::Trusted => TrustGrant::AlreadyTrusted,
                _ => TrustGrant::NothingToTrust,
            });
        };
        let (asked, storage) = (question.clone(), self.params.storage.clone());
        let granted = blocking(move || project::grant(&storage, &asked)).await?;
        granted.map_err(|e| internal(&e))?;
        let files = question.present.iter().map(ToString::to_string);
        Ok(TrustGrant::Granted {
            files: files.collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use maki_config::project::{TrustMode, resolve};
    use maki_protocol::{
        BackgroundMode, ExcludedTools, OpenSession, Policy, QuestionMode, SessionApi, StartConfig,
    };
    use maki_storage::StateDir;
    use tempfile::TempDir;

    use super::*;
    use crate::host::HostSettings;
    use crate::testing::{ScriptedProvider, consulting_host};

    const INIT: &str = ".maki/init.lua";
    const MCP: &str = ".maki/mcp.toml";
    const OPENS: &str = "the host opens a session";
    const NOT_ASKED: &str = "a file the user never heard of is trusted";

    struct Rig {
        host: LocalHost,
        storage: StateDir,
        folder: PathBuf,
        _dirs: [TempDir; 2],
    }

    impl Rig {
        fn new() -> Self {
            let dirs = [(); 2].map(|()| TempDir::new().unwrap());
            let [state, folder] = dirs.each_ref().map(TempDir::path);
            let storage = StateDir::from_path(state.to_path_buf());
            let provider = ScriptedProvider::new(Vec::new());
            Self {
                host: consulting_host(provider, storage.clone(), HostSettings::default()),
                storage,
                folder: folder.canonicalize().unwrap(),
                _dirs: dirs,
            }
        }

        fn ships(&self, file: &str) {
            let file = self.folder.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }

        async fn open(&self) -> SessionId {
            let request = OpenSession::New {
                id: None,
                cwd: self.folder.clone(),
                policy: Policy {
                    background: BackgroundMode::Blocking,
                    questions: QuestionMode::Ask,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            self.host.open(request).await.expect(OPENS).id
        }

        fn state(&self) -> TrustState {
            resolve(&self.storage, &self.folder, TrustMode::Consult).state
        }
    }

    /// The next start has the yes, and a session that is open goes on without the files.
    #[tokio::test]
    async fn a_typed_trust_reaches_the_store_of_the_host() {
        let rig = Rig::new();
        rig.ships(INIT);
        let session = rig.open().await;

        let granted = rig.host.trust(session).await;

        let files = vec![INIT.to_owned()];
        assert_eq!(granted, Ok(TrustGrant::Granted { files }));
        assert_eq!(rig.state(), TrustState::Trusted);
    }

    /// Nobody told him of the second file, so nobody may take his word for it.
    #[tokio::test]
    async fn a_trust_leaves_out_what_the_project_added_since() {
        let rig = Rig::new();
        rig.ships(INIT);
        let session = rig.open().await;
        rig.ships(MCP);

        let granted = rig.host.trust(session).await;

        let files = vec![INIT.to_owned()];
        assert_eq!(granted, Ok(TrustGrant::Granted { files }));
        let state = rig.state();
        let asked = state.unanswered().expect(NOT_ASKED);
        let added: Vec<String> = asked.added.iter().map(ToString::to_string).collect();
        assert_eq!(added, [MCP]);
    }

    /// As it is for most folders.
    #[tokio::test]
    async fn a_trusted_folder_is_granted_nothing() {
        let rig = Rig::new();
        let first = rig.open().await;
        let files = Vec::new();
        let granted = rig.host.trust(first).await;
        assert_eq!(granted, Ok(TrustGrant::Granted { files }));

        let second = rig.open().await;

        let granted = rig.host.trust(second).await;
        assert_eq!(granted, Ok(TrustGrant::AlreadyTrusted));
    }
}
