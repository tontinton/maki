//! What outlives a tab and its host: the files, and the writer of the process.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::permissions::PermissionManager;
use maki_agent::{AgentConfig, HostPrompt, ToolOutputLines};
use maki_config::project::{self, TrustMode, TrustState};
use maki_config::{PermissionsConfig, SessionDefaults};
use maki_providers::Timeouts;
use maki_server::testing::sessions::{block, copy_dir, log_in, state_dir, tear, unblock};
use maki_server::{AttachedStack, AttachingHost};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use tempfile::TempDir;
use tokio::sync::mpsc::unbounded_channel;

use super::Feed;
use super::world::CWD;
use crate::app::tests::enter_runtime;
use crate::storage_writer::StorageWriter;

pub(super) struct Disk {
    pub(super) storage: StateDir,
    pub(super) writer: Arc<StorageWriter>,
    pub(super) state: TempDir,
    /// The session whose file nobody can rewrite.
    blocked: Option<MakiId>,
}

impl Disk {
    pub(super) fn new() -> Self {
        Self::on(state_dir())
    }

    /// Writes to disk run elsewhere, so they neither hold up the clock nor take a turn
    /// between the tasks under test.
    fn on(state: TempDir) -> Self {
        let _elsewhere = enter_runtime();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let writer = StorageWriter::new(storage.clone(), unbounded_channel().0);
        Self {
            storage,
            writer: Arc::new(writer),
            state,
            blocked: None,
        }
    }

    pub(super) fn host(&self, feed: Feed, tail: u32) -> Arc<AttachingHost> {
        let permissions = Arc::new(PermissionManager::new(
            PermissionsConfig {
                yolo: true,
                ..PermissionsConfig::default()
            },
            PathBuf::from(CWD),
            project::resolve_noninteractive(CWD.as_ref(), TrustMode::Session).project_config,
            Arc::default(),
        ));
        let stack = AttachedStack {
            config: AgentConfig {
                compaction_keep_recent: tail,
                ..AgentConfig::default()
            },
            tool_output_lines: ToolOutputLines::default(),
            permissions,
            trust: TrustState::Inert,
            mcp: None,
            mcp_error: None,
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            defaults: SessionDefaults::default(),
            host_prompt: HostPrompt::default(),
            commands: Arc::default(),
        };
        let host = AttachingHost::new(feed.params(self.storage.clone()), stack);
        host.save_through(&self.writer);
        Arc::new(host)
    }

    fn log(&self, id: MakiId) -> PathBuf {
        log_in(self.state.path(), id)
    }

    /// The file of the session as it is.
    pub(super) fn file(&self, id: MakiId) -> Option<Vec<u8>> {
        fs::read(self.log(id)).ok()
    }

    /// Every rewrite of the file of `id` fails.
    pub(super) fn block(&mut self, id: MakiId) {
        self.unblock();
        self.blocked = Some(id).filter(|id| block(&self.log(*id)));
    }

    pub(super) fn unblock(&mut self) {
        if let Some(id) = self.blocked.take() {
            unblock(&self.log(id));
        }
    }

    /// Whether every file has all it was given.
    pub(super) fn is_well(&self) -> bool {
        self.blocked.is_none()
    }

    /// The disk of the next process, once the power went, with the last append of `id` cut
    /// short unless it was `flushed`.
    pub(super) fn crashed(&self, id: MakiId, cut: Option<u16>, flushed: &[u8]) -> Self {
        let state = state_dir();
        copy_dir(self.state.path(), state.path());
        let log = log_in(state.path(), id);
        // A listing can miss a file that is just replaced.
        if !log.exists() {
            let _ = fs::copy(self.log(id), &log);
        }
        tear(&log, flushed, cut);
        Self::on(state)
    }
}
