//! A recorder beside a tab that still saves its own sessions, for a test to compare
//! what both store. It writes for real, into a state directory of its own.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::session::StoredSession;
use maki_providers::Model;
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::sessions::SessionClaim;

use crate::persist::{Keep, Recorder, Recording, StorageWriter, Taken};
use crate::runtime::SessionRuntime;

const BROKEN_FILE: &str = "the recorder wrote a file that does not load";
const STILL_OPEN: &str = "a session has two recorders";

/// The recorders of every session a host attached since
/// [`shadow_in`](crate::AttachingHost::shadow_in), and of the hosts before it.
pub struct Shadow {
    storage: StateDir,
    writer: Arc<StorageWriter>,
    recorders: Mutex<HashMap<MakiId, Recorder>>,
}

impl Shadow {
    pub fn new(storage: StateDir, writer: Arc<StorageWriter>) -> Arc<Self> {
        Arc::new(Self {
            storage,
            writer,
            recorders: Mutex::default(),
        })
    }

    pub fn storage(&self) -> &StateDir {
        &self.storage
    }

    pub fn writer(&self) -> &StorageWriter {
        &self.writer
    }

    /// The session as its recorder has it, ahead of the disk.
    pub fn session(&self, id: MakiId) -> Option<Arc<StoredSession>> {
        self.recorders().get(&id)?.session()
    }

    /// Whoever opens the session next reads it from disk, and not from memory as a
    /// reload does.
    pub fn let_go(&self, id: MakiId) {
        self.recorders().remove(&id);
    }

    /// Goes on from what the last recorder of the session left, so each generation is
    /// the recorder's alone. `stored` is what the tab opened, for the first one.
    pub(crate) fn open(
        &self,
        stored: Option<Arc<StoredSession>>,
        model: Model,
        cwd: PathBuf,
        runtime: &SessionRuntime,
    ) -> Recorder {
        let mut recorders = self.recorders();
        let mailbox = runtime.mailbox().clone();
        let id = mailbox.session_id();
        let taken = recorders.remove(&id).and_then(|last| last.take());
        let (stored, claim, is_on_disk) = match taken {
            Some(Taken {
                session,
                claim,
                is_on_disk,
            }) => (Some(session), claim, is_on_disk),
            None => match StoredSession::claim_and_load(id, &self.storage) {
                Ok((session, claim)) => (Some(Arc::new(session)), claim, true),
                Err(error) => {
                    assert!(error.is_not_found(), "{BROKEN_FILE}: {error}");
                    let claim = SessionClaim::acquire(id, &self.storage).expect(STILL_OPEN);
                    (stored, claim, false)
                }
            },
        };
        let (recorder, _) = Recorder::open(Recording {
            keep: Keep::Tab,
            claim,
            stored,
            is_on_disk,
            cwd,
            model,
            transcript: Arc::clone(runtime.transcript()),
            mailbox,
            permissions: Arc::clone(runtime.permissions()),
            spend: runtime.spend().clone(),
            writer: Arc::downgrade(&self.writer),
        });
        recorders.insert(id, recorder.clone());
        recorder
    }

    fn recorders(&self) -> MutexGuard<'_, HashMap<MakiId, Recorder>> {
        self.recorders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
