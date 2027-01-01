//! What outlives the hosts of a process: the files, and the one writer of them all.

use std::fs;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;

use futures::FutureExt;
use maki_server::testing::sessions::{Held, block, copy_dir, log_in, state_dir, tear, unblock};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use tempfile::TempDir;
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::yield_now;

use crate::AppSession;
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

    /// The writer wrote all it was given. It works elsewhere, and if all here only waited for
    /// it, the clock would run on to whatever comes next.
    pub(super) async fn flush(&self) {
        let mut flushed = pin!(self.writer.flush());
        while flushed.as_mut().now_or_never().is_none() {
            yield_now().await;
        }
    }

    fn log(&self, id: MakiId) -> PathBuf {
        log_in(self.state.path(), id)
    }

    /// The file of the session as it is.
    pub(super) fn file(&self, id: MakiId) -> Option<Vec<u8>> {
        fs::read(self.log(id)).ok()
    }

    /// The session as whoever opens it next gets it: from the writer as long as that owes it
    /// to the disk, else from its file.
    pub(super) fn document(&self, id: MakiId) -> Option<Arc<AppSession>> {
        let owed = self.writer.unsaved(id).map(|(session, _)| session);
        owed.or_else(|| Some(Arc::new(self.stored(id)?)))
    }

    pub(super) fn stored(&self, id: MakiId) -> Option<AppSession> {
        AppSession::read_only(id, &self.storage).ok()
    }

    /// What the file of the session, its archive and the writer have between them.
    pub(super) fn held(&self, id: MakiId) -> Held {
        let stored = self.stored(id);
        let held = stored.map(|stored| Held::of(&stored, &self.storage));
        let mut held = held.and_then(Result::ok).unwrap_or_default();
        if let Some(had) = self.document(id) {
            held.add(&had);
        }
        for cut in self.writer.owed_archives(id) {
            held.add(&cut);
        }
        held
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
