//! A subagent's conversation kept on disk while it runs, so a process that
//! dies mid-task leaves the next one something to continue from.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use maki_agent::{HistorySnapshot, SharedMessages};
use maki_providers::Message;
use maki_storage::atomic_write;
use maki_storage::frame::StoredFrame;
use serde::{Deserialize, Serialize};
use tokio::fs::create_dir_all;
use tokio::sync::watch;
use tokio::task::{JoinHandle, spawn_blocking};
use tracing::warn;

const EMPTY_CHECKPOINT: &str = "checkpoint holds no messages";

#[derive(Serialize, Deserialize)]
struct StoredCheckpoint {
    messages: Arc<Vec<Message>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frame: Option<Arc<StoredFrame>>,
}

pub(super) fn load(path: &Path) -> Result<HistorySnapshot, String> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let stored: StoredCheckpoint =
        serde_json::from_slice(&data).map_err(|e| format!("{}: {e}", path.display()))?;
    if stored.messages.is_empty() {
        return Err(format!("{}: {EMPTY_CHECKPOINT}", path.display()));
    }
    let mut snapshot = HistorySnapshot::new(Arc::unwrap_or_clone(stored.messages));
    snapshot.frame = stored.frame;
    Ok(snapshot)
}

fn save(path: &Path, snapshot: &HistorySnapshot) -> Result<(), String> {
    let stored = StoredCheckpoint {
        messages: Arc::clone(&snapshot.messages),
        frame: snapshot.frame.clone(),
    };
    let data = serde_json::to_vec(&stored).map_err(|e| e.to_string())?;
    atomic_write(path, &data).map_err(|e| e.to_string())
}

/// One writer per session, and it always writes the newest transcript: a
/// round that ends while the last one is still being written is folded into
/// the next write instead of queueing behind it.
#[derive(Default)]
pub(super) struct CheckpointFile(Mutex<Option<Writer>>);

struct Writer {
    nudge: watch::Sender<()>,
    task: JoinHandle<()>,
}

impl CheckpointFile {
    /// Returns once what the transcript already holds is written: the caller
    /// of a session opened from a checkpoint may drop the old file next.
    /// A failed first write does not stop the later ones.
    ///
    /// Only this creates the directory. A chat deleted while its subagent
    /// unwinds takes the directory along, and a later write must not bring it
    /// back.
    pub(super) async fn keep(
        &self,
        path: PathBuf,
        transcript: SharedMessages,
    ) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            create_dir_all(dir)
                .await
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        self.finish().await;
        let mut rounds = Rounds {
            path,
            transcript,
            written: None,
        };
        let first = rounds.write().await;
        let (nudge, mut nudges) = watch::channel(());
        let task = tokio::spawn(async move {
            while nudges.changed().await.is_ok() {
                rounds.write_or_warn().await;
            }
            rounds.write_or_warn().await;
        });
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Writer { nudge, task });
        first
    }

    pub(super) fn nudge(&self) {
        if let Some(writer) = &*self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            writer.nudge.send_replace(());
        }
    }

    pub(super) fn is_kept(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Writes the transcript as it is now and stops. The caller must still
    /// hold the full transcript, which is why a session runs this before it
    /// hands its history upstream and clears it.
    pub(super) async fn finish(&self) {
        let writer = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(Writer { nudge, task }) = writer {
            drop(nudge);
            let _ = task.await;
        }
    }
}

struct Rounds {
    path: PathBuf,
    transcript: SharedMessages,
    /// Epoch and length of the newest transcript on disk.
    written: Option<(u64, usize)>,
}

impl Rounds {
    async fn write(&mut self) -> Result<(), String> {
        let snapshot = self.transcript.load_full();
        let mark = (snapshot.epoch, snapshot.messages.len());
        if snapshot.messages.is_empty() || self.written == Some(mark) {
            return Ok(());
        }
        let target = self.path.clone();
        spawn_blocking(move || save(&target, &snapshot))
            .await
            .map_err(|e| e.to_string())??;
        self.written = Some(mark);
        Ok(())
    }

    async fn write_or_warn(&mut self) {
        if let Err(error) = self.write().await {
            warn!(path = %self.path.display(), %error, "failed to save subagent checkpoint");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use arc_swap::ArcSwap;
    use tempfile::TempDir;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use super::*;

    const FIRST: &str = "find the bug";
    const SECOND: &str = "it is in parser.rs";
    const THIRD: &str = "fixed";
    const FILE: &str = "sub/toolu_1.json";
    const OTHER_FILE: &str = "sub/toolu_2.json";
    const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

    fn transcript(texts: &[&str]) -> HistorySnapshot {
        HistorySnapshot::new(texts.iter().map(|t| Message::user((*t).into())).collect())
    }

    fn texts(snapshot: &HistorySnapshot) -> Vec<String> {
        snapshot
            .messages
            .iter()
            .filter_map(|m| m.first_text_content().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn each_nudge_and_the_finish_write_the_transcript_as_it_is_then() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(FILE);
        let shared: SharedMessages = Arc::new(ArcSwap::from_pointee(transcript(&[FIRST])));
        let file = CheckpointFile::default();
        file.keep(path.clone(), Arc::clone(&shared)).await.unwrap();

        shared.store(Arc::new(transcript(&[FIRST, SECOND])));
        file.nudge();
        timeout(WRITE_TIMEOUT, async {
            while !load(&path).is_ok_and(|saved| texts(&saved) == [FIRST, SECOND]) {
                yield_now().await;
            }
        })
        .await
        .expect("a nudge alone writes");

        shared.store(Arc::new(transcript(&[FIRST, SECOND, THIRD])));
        file.finish().await;
        assert_eq!(texts(&load(&path).unwrap()), [FIRST, SECOND, THIRD]);
    }

    #[tokio::test]
    async fn keeping_again_finishes_the_earlier_file_first() {
        let tmp = TempDir::new().unwrap();
        let (earlier, later) = (tmp.path().join(FILE), tmp.path().join(OTHER_FILE));
        let shared: SharedMessages = Arc::new(ArcSwap::from_pointee(transcript(&[FIRST])));
        let file = CheckpointFile::default();
        file.keep(earlier.clone(), Arc::clone(&shared))
            .await
            .unwrap();

        shared.store(Arc::new(transcript(&[FIRST, SECOND])));
        file.keep(later.clone(), Arc::clone(&shared)).await.unwrap();
        assert_eq!(texts(&load(&earlier).unwrap()), [FIRST, SECOND]);

        shared.store(Arc::new(transcript(&[FIRST, SECOND, THIRD])));
        file.finish().await;
        assert_eq!(texts(&load(&earlier).unwrap()), [FIRST, SECOND]);
        assert_eq!(texts(&load(&later).unwrap()), [FIRST, SECOND, THIRD]);
    }

    #[tokio::test]
    async fn a_directory_removed_after_keep_stays_gone() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(FILE);
        let dir = path.parent().unwrap();
        let shared: SharedMessages = Arc::new(ArcSwap::from_pointee(transcript(&[FIRST])));
        let file = CheckpointFile::default();
        file.keep(path.clone(), Arc::clone(&shared)).await.unwrap();
        fs::remove_dir_all(dir).unwrap();

        shared.store(Arc::new(transcript(&[FIRST, SECOND])));
        file.nudge();
        file.finish().await;

        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn a_restored_transcript_is_on_disk_once_keep_returns() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(FILE);
        let shared: SharedMessages = Arc::new(ArcSwap::from_pointee(transcript(&[FIRST])));

        CheckpointFile::default()
            .keep(path.clone(), shared)
            .await
            .unwrap();

        assert_eq!(texts(&load(&path).unwrap()), [FIRST]);
    }

    #[tokio::test]
    async fn an_empty_transcript_makes_the_directory_but_no_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(FILE);
        let file = CheckpointFile::default();
        file.keep(path.clone(), Arc::default()).await.unwrap();
        file.nudge();
        file.finish().await;

        assert!(path.parent().unwrap().is_dir());
        assert!(!path.exists());
        assert!(load(&path).is_err());
    }
}
