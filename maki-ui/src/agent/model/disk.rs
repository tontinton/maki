//! What outlives a tab and its host: the files of both writers, the tab's and next
//! to it the one of the recorder, see [`Shadow`].

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::permissions::PermissionManager;
use maki_agent::{AgentConfig, HostPrompt, ToolOutputLines};
use maki_config::PermissionsConfig;
use maki_config::project::{self, TrustMode};
use maki_providers::Timeouts;
use maki_server::testing::Shadow;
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
    pub(super) shadow: Arc<Shadow>,
    pub(super) state: TempDir,
    shadowed: TempDir,
    /// The session whose file nobody can rewrite.
    blocked: Option<MakiId>,
}

/// Writes to disk run elsewhere, so they neither hold up the clock nor take a turn
/// between the tasks under test.
fn writer_in(state: &TempDir) -> (StateDir, Arc<StorageWriter>) {
    let _elsewhere = enter_runtime();
    let storage = StateDir::from_path(state.path().to_path_buf());
    let writer = StorageWriter::new(storage.clone(), unbounded_channel().0);
    (storage, Arc::new(writer))
}

impl Disk {
    pub(super) fn new() -> Self {
        Self::on(state_dir(), state_dir())
    }

    fn on(state: TempDir, shadowed: TempDir) -> Self {
        let (storage, writer) = writer_in(&state);
        let (apart, shadow_writer) = writer_in(&shadowed);
        Self {
            storage,
            writer,
            shadow: Shadow::new(apart, shadow_writer),
            state,
            shadowed,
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
            mcp: None,
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            host_prompt: HostPrompt::default(),
        };
        let mut host = AttachingHost::new(feed.params(self.storage.clone()), stack);
        host.save_through(&self.writer);
        host.shadow_in(&self.shadow);
        Arc::new(host)
    }

    fn logs(&self, id: MakiId) -> [PathBuf; 2] {
        [&self.state, &self.shadowed].map(|state| log_in(state.path(), id))
    }

    /// The file of the recorder as it is.
    pub(super) fn recorded(&self, id: MakiId) -> Option<Vec<u8>> {
        fs::read(log_in(self.shadowed.path(), id)).ok()
    }

    /// Every rewrite of either file of `id` fails.
    pub(super) fn block(&mut self, id: MakiId) {
        self.unblock();
        let [log, shadowed] = self.logs(id);
        if !block(&log) {
            return;
        }
        if block(&shadowed) {
            self.blocked = Some(id);
        } else {
            unblock(&log);
        }
    }

    pub(super) fn unblock(&mut self) {
        if let Some(id) = self.blocked.take() {
            self.logs(id).iter().for_each(|log| unblock(log));
        }
    }

    /// Whether the file of the recorder has all it was given.
    pub(super) fn is_well(&self) -> bool {
        self.blocked.is_none()
    }

    pub(super) async fn flush(&self) {
        self.writer.flush().await;
        self.shadow.writer().flush().await;
    }

    /// The disk of the next process, once the power went: what the recorder wrote,
    /// with the last append of `id` cut short unless it was `flushed`. The tab opens that
    /// too, as it will once the host saves its sessions.
    pub(super) fn crashed(&self, id: MakiId, cut: Option<u16>, flushed: &[u8]) -> Self {
        let shadowed = state_dir();
        copy_dir(self.shadowed.path(), shadowed.path());
        let log = log_in(shadowed.path(), id);
        // A listing can miss a file that is just replaced.
        if !log.exists() {
            let _ = fs::copy(log_in(self.shadowed.path(), id), &log);
        }
        tear(&log, flushed, cut);
        let state = state_dir();
        copy_dir(shadowed.path(), state.path());
        Self::on(state, shadowed)
    }
}
