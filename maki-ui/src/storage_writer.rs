//! Coalescing write-behind cache with incremental JSONL persistence.
//!
//! Apps post session snapshots keyed by session id; the writer task drains
//! the newest snapshot of every session per wake and performs O(delta)
//! appends. Deletes travel through the same per-session slot as saves, so
//! whichever the app asked for last is what reaches disk.
//!
//! Every entry carries the claim it is written under, and the writer holds
//! none of its own. A session stays locked exactly while a tab has it open or
//! a write for it is still queued, so a tab that lets go frees it the moment
//! its last snapshot lands. There is no release message that could overtake
//! that snapshot.
//!
//! Other state files have no session to coalesce under, so they ride the
//! wake itself as one-off jobs and land in the order they were queued.

use std::collections::{HashMap, HashSet};
use std::io;
use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maki_storage::id::MakiId;
use maki_storage::sessions::{SessionClaim, SessionError};
use maki_storage::{StateDir, StorageError, blocking};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::warn;

use crate::AppSession;

const SAVE_FAILED_PREFIX: &str = "Session save failed";
const SAVE_RECOVERED: &str = "Session save recovered";

type Pending = Arc<Mutex<HashMap<MakiId, Entry>>>;

type DeleteCallback = Box<dyn FnOnce(Result<(), SessionError>) + Send>;

type Job = Box<dyn FnOnce(&StateDir) + Send>;

enum Wake {
    Flush,
    Run(Job),
}

/// One slot per session, holding whatever the app asked for last. Deletes
/// used to ride a side channel, where a flush queued before a delete could
/// drain a save enqueued after it, so the delete unlinked a session the app
/// had just saved.
enum Entry {
    /// The newest snapshot of a session and the claim it is written under.
    /// `rewind` is a cut the session's owner already made in memory, which this
    /// save takes the log down to before it writes: the copy and fsync a rewind
    /// costs are too big a bill for a UI thread. It rides a save rather than
    /// travelling on its own, so no flush can drain one without the write that
    /// follows it, and a save that cannot cut its way there starts the file over.
    Save {
        session: Arc<AppSession>,
        claim: SessionClaim,
        rewind: Option<usize>,
    },
    /// The claim when the caller holds one. Acquiring it again here would
    /// conflict with that holder, since a lock is per open file.
    Delete(Option<SessionClaim>, DeleteCallback),
}

pub struct StorageWriter {
    pending: Pending,
    wake: UnboundedSender<Wake>,
    /// Not aborted on drop: a writer let go without [`Self::shutdown`] still
    /// drains what was queued, as long as the runtime lives.
    task: JoinHandle<Vec<MakiId>>,
}

impl StorageWriter {
    /// Spawns the writer task, so it needs a runtime.
    pub fn new(dir: StateDir, warn_tx: UnboundedSender<String>) -> Self {
        let pending: Pending = Arc::default();
        let writer_pending = Arc::clone(&pending);
        let (wake, mut wake_rx) = unbounded_channel::<Wake>();

        let task = tokio::spawn(async move {
            let mut writer = Writer {
                dir,
                warn_tx,
                failing: HashSet::new(),
            };
            while let Some(wake) = wake_rx.recv().await {
                match wake {
                    Wake::Flush => writer = writer.flushed(&writer_pending).await,
                    Wake::Run(job) => {
                        let dir = writer.dir.clone();
                        blocking(move || job(&dir)).await;
                    }
                }
            }
            writer
                .flushed(&writer_pending)
                .await
                .failing
                .into_iter()
                .collect()
        });

        Self {
            pending,
            wake,
            task,
        }
    }

    pub fn send(&self, session: Arc<AppSession>, claim: SessionClaim) {
        self.enqueue(
            session.id,
            Entry::Save {
                session,
                claim,
                rewind: None,
            },
        );
    }

    /// Take a session's log down to a cut its owner already made in memory, before
    /// the next write of it: what a rewind of an open session owes, queued here so
    /// the whole-file copy into the archive and the fsync never run between two
    /// frames. The cut is kept until a write of this session carries it, so the
    /// snapshot posted after it is the one that lands, cut and all.
    pub fn rewind(&self, session: Arc<AppSession>, claim: SessionClaim, keep: usize) {
        self.enqueue(
            session.id,
            Entry::Save {
                session,
                claim,
                rewind: Some(keep),
            },
        );
    }

    /// Delete a session's files on the writer task; `done` fires there, so
    /// callers never block on disk. Deleting a session that was never written
    /// reports success, and a save enqueued afterwards supersedes the delete.
    /// A caller with the session open passes its claim. Any other session is
    /// claimed here and refused if another process has it.
    pub fn delete(
        &self,
        id: MakiId,
        claim: Option<SessionClaim>,
        done: impl FnOnce(Result<(), SessionError>) + Send + 'static,
    ) {
        self.enqueue(id, Entry::Delete(claim, Box::new(done)));
    }

    /// Runs `job` on the writer task after every job queued before it, and
    /// before [`Self::shutdown`] returns.
    pub fn persist(&self, job: impl FnOnce(&StateDir) + Send + 'static) {
        let _ = self.wake.send(Wake::Run(Box::new(job)));
    }

    fn enqueue(&self, id: MakiId, mut entry: Entry) {
        // A rewind rides the next write of its session, and the frame that cut it
        // posts a plain snapshot straight after: that snapshot is the write meant
        // to carry the cut, so it inherits the mark instead of erasing it.
        if let Some(keep) = match lock(&self.pending).get(&id) {
            Some(Entry::Save { rewind, .. }) => *rewind,
            _ => None,
        } && let Entry::Save { rewind, .. } = &mut entry
        {
            rewind.get_or_insert(keep);
        }
        lock(&self.pending).insert(id, entry);
        if self.wake.send(Wake::Flush).is_err()
            && let Some(Entry::Delete(_, done)) = lock(&self.pending).remove(&id)
        {
            done(Err(writer_gone()));
        }
    }

    /// Returns the sessions whose last write never reached disk. The caller
    /// reports them, since the screen is still up here.
    #[must_use]
    pub async fn shutdown(self, limit: Duration) -> Vec<MakiId> {
        drop(self.wake);
        match timeout(limit, self.task).await {
            Ok(Ok(failing)) => failing,
            // The rest of the shutdown still has to run, so a writer that
            // died only loses its own report.
            Ok(Err(error)) => {
                warn!(%error, "storage writer stopped before it drained");
                Vec::new()
            }
            Err(_) => {
                warn!("storage writer did not drain within {limit:?}");
                Vec::new()
            }
        }
    }
}

fn lock(pending: &Pending) -> std::sync::MutexGuard<'_, HashMap<MakiId, Entry>> {
    pending.lock().unwrap_or_else(|e| e.into_inner())
}

fn writer_gone() -> SessionError {
    StorageError::Io(io::Error::other("storage writer unavailable")).into()
}

/// Everything the writer task owns. One flush has it at a time, so nothing
/// here needs a lock.
struct Writer {
    dir: StateDir,
    warn_tx: UnboundedSender<String>,
    /// Sessions whose last write failed, so a sick disk warns once instead of
    /// once per frame.
    /// Whatever is still in here when the task ends never reached disk.
    failing: HashSet<MakiId>,
}

impl Writer {
    /// The session files are written by sync code, so a whole flush is one
    /// hop to the blocking pool.
    async fn flushed(mut self, pending: &Pending) -> Self {
        if lock(pending).is_empty() {
            return self;
        }
        let pending = Arc::clone(pending);
        blocking(move || {
            self.flush(&pending);
            self
        })
        .await
    }

    fn flush(&mut self, pending: &Pending) {
        // Bound first: a `for` head temporary lives for the whole loop, so
        // iterating the guard directly would deadlock the re-insert below.
        let batch = mem::take(&mut *lock(pending));
        for (id, entry) in batch {
            match entry {
                Entry::Save {
                    session,
                    claim,
                    rewind,
                } => {
                    // A rewrite can park finished transcripts in cold storage, so
                    // it wants the session as mutable. This Arc is a snapshot the
                    // app no longer needs, so take it rather than clone it.
                    let mut session = Arc::unwrap_or_clone(session);
                    // The cut moved the transcript on the UI thread; the file
                    // follows it from here. Where it cannot follow by truncation,
                    // the write below starts the file over, as it always did for a
                    // refused rewind.
                    if let Some(keep) = rewind
                        && let Err(e) = claim.rewind_log(&mut session, keep)
                    {
                        warn!(error = %e, %id, keep, "rewinding the log took the rewrite");
                    }
                    let result = claim.persist(&mut session);
                    if result.is_err() {
                        // `checkpoint` never resends an unchanged revision, so
                        // a dropped snapshot would miss disk for good.
                        // `or_insert` lets a newer op win; the shutdown flush
                        // is the last retry. The claim stays queued with it, so
                        // the session stays locked while a write is owed. The cut
                        // does not ride the retry: it either landed, in which case
                        // the cursors say so, or it did not, in which case this
                        // write already took the rewrite. Either way the retry
                        // writes the truncated session.
                        lock(pending).entry(id).or_insert(Entry::Save {
                            session: Arc::new(session),
                            claim,
                            rewind: None,
                        });
                    }
                    self.report(id, result);
                }
                Entry::Delete(claim, done) => {
                    self.failing.remove(&id);
                    done(self.remove(id, claim));
                }
            }
        }
    }

    fn remove(&self, id: MakiId, claim: Option<SessionClaim>) -> Result<(), SessionError> {
        let claim = match claim {
            Some(claim) => claim,
            None => SessionClaim::acquire(id, &self.dir)?,
        };
        match AppSession::delete(&claim, &self.dir) {
            Err(e) if e.is_not_found() => Ok(()),
            result => result,
        }
    }

    fn report(&mut self, id: MakiId, result: Result<(), SessionError>) {
        match result {
            Ok(()) => {
                if self.failing.remove(&id) {
                    let _ = self.warn_tx.send(SAVE_RECOVERED.to_string());
                }
            }
            Err(e) => {
                warn!(error = %e, %id, "session write failed");
                if self.failing.insert(id) {
                    let _ = self.warn_tx.send(format!("{SAVE_FAILED_PREFIX}: {e}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    use maki_storage::model::{persist_model, push_recent, read_model, read_recents};
    use maki_storage::sessions::{SESSIONS_DIR, SealedBy};
    use tempfile::TempDir;
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::oneshot;

    use super::*;
    use crate::OpenSession;

    const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
    const MODEL: &str = "test-model";
    const FIRST_PICK: &str = "test/first";
    const SECOND_PICK: &str = "test/second";
    const CWD: &str = "/tmp/writer";
    const MSG_PREFIX: &str = "msg-";
    const RESUMED_MSG: &str = "resumed";
    const TOOL_ID: &str = "tool-1";
    const TOOL_TEXT: &str = "tool output";
    const TITLE: &str = "renamed after reload";
    const OWED_WRITE_HOLDS: &str = "a session with a write still owed must stay claimed";
    const LANDED_RELEASES: &str = "a session let go is free once its last snapshot landed";
    const NO_WARNING: &str = "the writer never warned";
    const JOB_PANIC: &str = "job panicked";
    const WRITER_GONE: &str = "the writer task ended without warning";
    const ALL_LANDED: &str = "a drain that wrote everything reports nothing unsaved";
    const REPORTED_UNSAVED: &str = "a transcript that never landed must be named on the way out";
    /// The log's message record tag, which is all a test outside the writer of it
    /// can go on when it counts what a cut left behind.
    const MSG_LINE: &[u8] = br#"{"t":"msg""#;
    /// Cold storage, named the way `maki-storage` names it under `sessions/`.
    const ARCHIVE_DIR: &str = "archive";
    /// Turns a rewound session keeps, out of [`FLUSHED_TURNS`].
    const KEPT: usize = 2;
    const FLUSHED_TURNS: usize = 4;
    /// The turn typed after a rewind, so its text says the append followed the cut.
    const LATER_TURN: usize = 9;
    const STRAY_LINE: &[u8] = b"{}\n";

    fn state_dir() -> (TempDir, StateDir) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        (tmp, dir)
    }

    fn writer(dir: &StateDir) -> (StorageWriter, UnboundedReceiver<String>) {
        let (warn_tx, warn_rx) = unbounded_channel();
        (StorageWriter::new(dir.clone(), warn_tx), warn_rx)
    }

    async fn next_warning(warn_rx: &mut UnboundedReceiver<String>) -> String {
        timeout(DRAIN_TIMEOUT, warn_rx.recv())
            .await
            .expect(NO_WARNING)
            .expect(WRITER_GONE)
    }

    async fn drain(writer: StorageWriter) {
        let unsaved = writer.shutdown(DRAIN_TIMEOUT).await;
        assert!(unsaved.is_empty(), "{ALL_LANDED}");
    }

    fn fresh(dir: &StateDir) -> (AppSession, SessionClaim) {
        let OpenSession { session, claim } = OpenSession::fresh(MODEL, CWD, dir);
        (session, claim)
    }

    fn sessions_dir(dir: &StateDir) -> PathBuf {
        dir.path().join(SESSIONS_DIR)
    }

    fn message_texts(session: &AppSession) -> Vec<String> {
        session
            .messages()
            .iter()
            .map(|m| m.user_text().unwrap_or_default().to_string())
            .collect()
    }

    fn msg_text(n: usize) -> String {
        format!("{MSG_PREFIX}{n}")
    }

    fn user_message(n: usize) -> maki_providers::Message {
        maki_providers::Message::user(msg_text(n))
    }

    /// A plain file where the sessions dir should be. `create_dir_all` cannot
    /// turn that into a directory, so every flush fails until it is removed.
    fn block_sessions_dir(dir: &StateDir) {
        std::fs::write(sessions_dir(dir), "").unwrap();
    }

    /// A directory where one session's rewrite puts its temp file, so that
    /// session fails to write while its lock and every other session work.
    fn block_log(dir: &StateDir, id: MakiId) -> PathBuf {
        let blocker = sessions_dir(dir).join(format!("{id}.jsonl.tmp"));
        std::fs::create_dir_all(&blocker).unwrap();
        blocker
    }

    fn log_path(dir: &StateDir, id: MakiId) -> PathBuf {
        sessions_dir(dir).join(format!("{id}.jsonl"))
    }

    /// The file cold storage holds a session's dropped window in, named by the
    /// sequence number the writer gave it.
    fn archive_window(dir: &StateDir, id: MakiId, seq: u64) -> PathBuf {
        sessions_dir(dir)
            .join(ARCHIVE_DIR)
            .join(id.to_string())
            .join(format!("{seq}.jsonl"))
    }

    /// The message records a log holds.
    fn msg_lines(path: &Path) -> usize {
        String::from_utf8_lossy(&fs::read(path).unwrap())
            .lines()
            .filter(|line| line.as_bytes().starts_with(MSG_LINE))
            .count()
    }

    /// The byte the message past `keep` starts at, which is where a rewind cuts.
    fn cut_offset(path: &Path, keep: usize) -> usize {
        let data = fs::read(path).unwrap();
        let mut at = 0usize;
        let mut seen = 0usize;
        for line in data.split_inclusive(|&b| b == b'\n') {
            if line.starts_with(MSG_LINE) {
                if seen == keep {
                    return at;
                }
                seen += 1;
            }
            at += line.len();
        }
        panic!("the log holds no message past {keep}");
    }

    /// A transcript whose turns hold no calls, so a cut has no tool state to take.
    fn no_calls(_: &maki_providers::Message) -> Vec<String> {
        Vec::new()
    }

    /// Runs the writer down to here. Its queue is FIFO and one job at a time, so a
    /// probe posted now lands after every save queued before it: the only clock a
    /// test of a write-behind cache needs, and no sleep in sight.
    async fn landed(writer: &StorageWriter) {
        let (done_tx, done_rx) = oneshot::channel();
        writer.persist(move |_| {
            let _ = done_tx.send(());
        });
        timeout(DRAIN_TIMEOUT, done_rx)
            .await
            .expect("the writer never reached the probe")
            .expect("the probe's receiver was dropped");
    }

    /// Plays the app's half of a rewind: the transcript is cut in memory and the
    /// cut is handed to the writer, which is what the UI thread is left doing.
    fn cut_in_memory(session: &mut AppSession, claim: &SessionClaim, writer: &StorageWriter) {
        session.cut_to(KEPT, no_calls);
        writer.rewind(Arc::new(session.clone()), claim.clone(), KEPT);
    }

    /// A session whose log holds [`FLUSHED_TURNS`] turns, on disk and caught up.
    async fn flushed(dir: &StateDir, writer: &StorageWriter) -> (AppSession, SessionClaim) {
        let (mut session, claim) = fresh(dir);
        for i in 0..FLUSHED_TURNS {
            session.push_message(user_message(i));
        }
        writer.send(Arc::new(session.clone()), claim.clone());
        landed(writer).await;
        (session, claim)
    }

    #[tokio::test]
    async fn persist_jobs_land_in_order_before_shutdown_returns() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        for spec in [FIRST_PICK, SECOND_PICK] {
            writer.persist(move |dir| {
                persist_model(dir, spec);
                push_recent(dir, spec);
            });
        }
        drain(writer).await;

        assert_eq!(read_model(&dir).as_deref(), Some(SECOND_PICK));
        assert_eq!(read_recents(&dir), [SECOND_PICK, FIRST_PICK]);
    }

    #[tokio::test]
    async fn a_writer_that_panicked_lets_shutdown_finish() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        writer.delete(MakiId::generate(), None, |_| panic!("{JOB_PANIC}"));

        assert!(writer.shutdown(DRAIN_TIMEOUT).await.is_empty());
    }

    /// Snapshots must coalesce per session id, not into one `latest` slot:
    /// two racing sessions used to silently drop one.
    #[tokio::test]
    async fn shutdown_drains_newest_snapshot_of_every_session() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (a, a_claim) = fresh(&dir);
        let (mut b, b_claim) = fresh(&dir);
        let (a_id, b_id) = (a.id, b.id);
        writer.send(Arc::new(a), a_claim);
        writer.send(Arc::new(b.clone()), b_claim.clone());
        b.set_title("renamed".into());
        writer.send(Arc::new(b), b_claim);
        drain(writer).await;

        assert!(AppSession::load(a_id, &dir).is_ok());
        assert_eq!(AppSession::load(b_id, &dir).unwrap().title, "renamed");
    }

    #[tokio::test]
    async fn delete_discards_pending_snapshot() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (session, claim) = fresh(&dir);
        let id = session.id;
        writer.send(Arc::new(session), claim.clone());
        let (done_tx, done_rx) = oneshot::channel();
        writer.delete(id, Some(claim), move |res| {
            let _ = done_tx.send(res);
        });
        drain(writer).await;

        assert!(done_rx.await.unwrap().is_ok());
        assert!(AppSession::load(id, &dir).is_err());
    }

    /// A later run over an existing file holds a new claim and so no cursor.
    /// Its first write must start the file over instead of landing on offsets
    /// that describe the session as the earlier run left it.
    #[tokio::test]
    async fn a_new_claim_rewrites_the_file_instead_of_appending() {
        let (_tmp, dir) = state_dir();
        let (mut session, claim) = fresh(&dir);
        let id = session.id;
        for i in 0..5 {
            session.push_message(user_message(i));
        }
        let (first, _first_warn_rx) = writer(&dir);
        first.send(Arc::new(session.clone()), claim);
        drain(first).await;

        session.truncate_messages(2);
        // The resumed turn makes a call, which is what files its output in the
        // log: a record no message names is nothing to render.
        session.push_message(maki_providers::Message {
            role: maki_providers::Role::Assistant,
            content: vec![
                maki_providers::ContentBlock::Text {
                    text: RESUMED_MSG.into(),
                },
                maki_providers::ContentBlock::tool_use(TOOL_ID, "bash", serde_json::json!({})),
            ],
            ..Default::default()
        });
        session.insert_tool_output(
            TOOL_ID.into(),
            None,
            Arc::new(maki_agent::ToolOutput::Plain(TOOL_TEXT.to_string().into())),
        );
        session.set_title(TITLE.into());

        let (second, second_warn_rx) = writer(&dir);
        let claim = SessionClaim::acquire(id, &dir).expect("the first run let go");
        second.send(Arc::new(session.clone()), claim);
        drain(second).await;

        let loaded = AppSession::load(id, &dir).unwrap();
        assert_eq!(
            message_texts(&loaded),
            [msg_text(0), msg_text(1), RESUMED_MSG.to_string()]
        );
        assert_eq!(loaded.title, TITLE);
        match loaded.tool_outputs().get(TOOL_ID).map(Arc::as_ref) {
            Some(maki_agent::ToolOutput::Plain(out)) => assert_eq!(out.text, TOOL_TEXT),
            other => panic!("tool output lost: {other:?}"),
        }
        assert!(second_warn_rx.is_empty());
    }

    /// A disk that keeps failing warns once, not once per frame, and says so
    /// exactly once when writes start working again.
    #[tokio::test]
    async fn failing_flush_warns_once_and_reports_recovery() {
        let (_tmp, dir) = state_dir();
        block_sessions_dir(&dir);
        let (writer, mut warn_rx) = writer(&dir);
        let (session, claim) = fresh(&dir);
        let session = Arc::new(session);
        let id = session.id;

        writer.send(Arc::clone(&session), claim.clone());
        let warning = next_warning(&mut warn_rx).await;
        assert!(warning.starts_with(SAVE_FAILED_PREFIX), "{warning}");

        // The save is enqueued before the delete, so the flush that runs the
        // delete has already drained it; a repeat failure must stay silent.
        writer.send(Arc::clone(&session), claim.clone());
        let (done_tx, done_rx) = oneshot::channel();
        writer.delete(MakiId::generate(), None, move |res| {
            let _ = done_tx.send(res);
        });
        assert!(done_rx.await.unwrap().is_err());
        assert!(warn_rx.is_empty(), "second failure warned again");

        std::fs::remove_file(sessions_dir(&dir)).unwrap();
        writer.send(session, claim);
        let recovered = next_warning(&mut warn_rx).await;
        assert_eq!(recovered, SAVE_RECOVERED);
        drain(writer).await;

        assert!(warn_rx.is_empty());
        assert!(AppSession::load(id, &dir).is_ok());
    }

    /// A tab that swaps its session out drops its claim right after queueing
    /// the last snapshot. The session must stay locked until that snapshot is
    /// on disk and be free right after, without anyone telling the writer.
    #[tokio::test]
    async fn a_session_let_go_stays_claimed_until_its_last_snapshot_lands() {
        let (_tmp, dir) = state_dir();
        let (writer, mut warn_rx) = writer(&dir);
        let (mut session, claim) = fresh(&dir);
        session.push_message(user_message(0));
        let id = session.id;
        let blocker = block_log(&dir, id);

        writer.send(Arc::new(session), claim);
        let warning = next_warning(&mut warn_rx).await;
        assert!(warning.starts_with(SAVE_FAILED_PREFIX), "{warning}");
        assert!(
            SessionClaim::acquire(id, &dir).is_err(),
            "{OWED_WRITE_HOLDS}"
        );

        std::fs::remove_dir(blocker).unwrap();
        drain(writer).await;

        SessionClaim::acquire(id, &dir).expect(LANDED_RELEASES);
        assert_eq!(
            message_texts(&AppSession::load(id, &dir).unwrap()),
            [msg_text(0)]
        );
    }

    /// The final flush runs after the status bar is gone, so the return value
    /// is the only way a lost transcript gets reported.
    #[tokio::test]
    async fn a_transcript_that_never_landed_is_named_at_shutdown() {
        let (_tmp, dir) = state_dir();
        let (mut session, claim) = fresh(&dir);
        session.push_message(user_message(0));
        let id = session.id;
        let _blocker = block_log(&dir, id);

        let (writer, _warn_rx) = writer(&dir);
        writer.send(Arc::new(session), claim);

        assert_eq!(
            writer.shutdown(DRAIN_TIMEOUT).await,
            vec![id],
            "{REPORTED_UNSAVED}"
        );
    }

    /// A save enqueued after a delete must win: clear a draft and retype it
    /// fast enough, and the queued delete used to unlink the file the retype
    /// had just saved.
    #[tokio::test]
    async fn save_enqueued_after_delete_survives() {
        let (_tmp, dir) = state_dir();
        let (writer, warn_rx) = writer(&dir);
        let (mut session, claim) = fresh(&dir);
        let id = session.id;
        session.push_message(user_message(0));
        writer.send(Arc::new(session.clone()), claim.clone());
        writer.delete(id, Some(claim.clone()), |_| {});
        session.push_message(maki_providers::Message::user(RESUMED_MSG.into()));
        writer.send(Arc::new(session), claim);
        drain(writer).await;

        let loaded = AppSession::load(id, &dir).unwrap();
        assert_eq!(
            message_texts(&loaded),
            [msg_text(0), RESUMED_MSG.to_string()]
        );
        assert!(warn_rx.is_empty());
    }

    /// A failed write stays queued: `checkpoint` never resends an unchanged
    /// revision, so the writer owns the retry, and the shutdown flush is the
    /// last one.
    #[tokio::test]
    async fn failed_write_is_retried_by_a_later_flush() {
        let (_tmp, dir) = state_dir();
        block_sessions_dir(&dir);
        let (writer, mut warn_rx) = writer(&dir);
        let (session, claim) = fresh(&dir);
        let id = session.id;

        writer.send(Arc::new(session), claim);
        let warning = next_warning(&mut warn_rx).await;
        assert!(warning.starts_with(SAVE_FAILED_PREFIX), "{warning}");

        std::fs::remove_file(sessions_dir(&dir)).unwrap();
        drain(writer).await;

        assert!(AppSession::load(id, &dir).is_ok());
        assert_eq!(next_warning(&mut warn_rx).await, SAVE_RECOVERED);
    }

    /// After a delete the cursor still holds an open handle to the unlinked
    /// file, which still looks unchanged, so an append would write the session
    /// into nothing. The delete voids the claim's cursor, so the next snapshot
    /// writes a whole file.
    #[tokio::test]
    async fn session_recreated_after_delete_is_written_in_full() {
        let (_tmp, dir) = state_dir();
        let (writer, warn_rx) = writer(&dir);
        let (mut session, claim) = fresh(&dir);
        let id = session.id;
        session.push_message(user_message(0));
        writer.send(Arc::new(session.clone()), claim.clone());

        let (done_tx, done_rx) = oneshot::channel();
        writer.delete(id, Some(claim.clone()), move |res| {
            let _ = done_tx.send(res);
        });
        done_rx.await.unwrap().unwrap();
        assert!(AppSession::load(id, &dir).is_err());

        session.push_message(maki_providers::Message::user(RESUMED_MSG.into()));
        writer.send(Arc::new(session), claim);
        drain(writer).await;

        let loaded = AppSession::load(id, &dir).unwrap();
        assert_eq!(
            message_texts(&loaded),
            [msg_text(0), RESUMED_MSG.to_string()]
        );
        assert!(warn_rx.is_empty());
    }

    /// A rewind of an open session is the writer's disk work: the caller comes back
    /// with a cut transcript and a log that has not been touched yet, and when the
    /// writer does run, the file is cut where the dropped turns started, with the
    /// window the cut dropped parked under `archive/`.
    #[tokio::test]
    async fn a_rewind_reaches_disk_only_when_the_writer_runs() {
        let (_tmp, dir) = state_dir();
        let (writer, warn_rx) = writer(&dir);
        let (mut session, claim) = flushed(&dir, &writer).await;
        let id = session.id;
        let path = log_path(&dir, id);
        let before = fs::read(&path).unwrap();
        let cut = cut_offset(&path, KEPT);

        cut_in_memory(&mut session, &claim, &writer);
        assert_eq!(
            session.messages().len(),
            KEPT,
            "the transcript moves at once, whatever the disk does"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "the copy and fsync a rewind costs are not the caller's bill"
        );

        landed(&writer).await;

        let after = fs::read(&path).unwrap();
        assert_eq!(
            &after[..cut],
            &before[..cut],
            "the retained part is untouched bytes"
        );
        assert_eq!(msg_lines(&path), KEPT, "the dropped turns left the log");
        assert_eq!(
            message_texts(&AppSession::load(id, &dir).unwrap()),
            [msg_text(0), msg_text(1)]
        );
        assert_eq!(
            fs::read(archive_window(&dir, id, 1)).unwrap(),
            before,
            "the whole log the cut replaced is parked whole"
        );
        assert_eq!(
            AppSession::archive_windows(id, &dir)[0].sealed_by,
            SealedBy::Rewind,
            "and says a rewind sealed it"
        );
        assert!(warn_rx.is_empty());
    }

    /// The cut has to reach the file before the turns written after it, or the log
    /// holds the dropped turns again. A plain save posted after the rewind is the
    /// save the cut rides, so it writes the truncation and then its own turns.
    #[tokio::test]
    async fn turns_written_after_a_rewind_land_after_the_cut() {
        let (_tmp, dir) = state_dir();
        let (writer, warn_rx) = writer(&dir);
        let (mut session, claim) = flushed(&dir, &writer).await;
        let id = session.id;
        let path = log_path(&dir, id);
        let before = fs::read(&path).unwrap();
        let cut = cut_offset(&path, KEPT);

        session.cut_to(KEPT, no_calls);
        writer.rewind(Arc::new(session.clone()), claim.clone(), KEPT);
        session.push_message(user_message(LATER_TURN));
        writer.send(Arc::new(session), claim);
        drain(writer).await;

        let after = fs::read(&path).unwrap();
        assert_eq!(
            &after[..cut],
            &before[..cut],
            "the cut took the tail out, byte for byte"
        );
        assert_eq!(
            message_texts(&AppSession::load(id, &dir).unwrap()),
            [msg_text(0), msg_text(1), msg_text(LATER_TURN)],
            "the turn written after the rewind follows the cut instead of the turns it dropped"
        );
        assert_eq!(fs::read(archive_window(&dir, id, 1)).unwrap(), before);
        assert!(warn_rx.is_empty());
    }

    /// A rewind to the first prompt empties a session, and the write that ends the
    /// frame then asks for its files. The delete supersedes the cut, since there is
    /// no log left to take down and no archive to park it in.
    #[tokio::test]
    async fn a_delete_after_a_rewind_supersedes_the_cut() {
        let (_tmp, dir) = state_dir();
        let (writer, warn_rx) = writer(&dir);
        let (mut session, claim) = flushed(&dir, &writer).await;
        let id = session.id;

        session.cut_to(0, no_calls);
        writer.rewind(Arc::new(session), claim.clone(), 0);
        let (done_tx, done_rx) = oneshot::channel();
        writer.delete(id, Some(claim), move |res| {
            let _ = done_tx.send(res);
        });
        drain(writer).await;

        assert!(done_rx.await.unwrap().is_ok());
        assert!(AppSession::load(id, &dir).is_err());
        assert!(warn_rx.is_empty());
    }

    /// A cut the disk refuses is not a lost truncation: the save carrying it starts
    /// the file over, which is what a rewind cost before truncation existed. The
    /// retry does not re-run the cut, nothing is poisoned, and the only thing the
    /// app hears is the writer's ordinary warning for a write that failed.
    #[tokio::test]
    async fn a_rewind_the_disk_refuses_still_lands_the_truncation() {
        let (_tmp, dir) = state_dir();
        let (writer, mut warn_rx) = writer(&dir);
        let (mut session, claim) = flushed(&dir, &writer).await;
        let id = session.id;
        let blocker = block_log(&dir, id);
        // Reach under the cursors: a record nobody wrote leaves them all stale, so
        // neither the cut nor the append that follows it can use the file as it is.
        fs::OpenOptions::new()
            .append(true)
            .open(log_path(&dir, id))
            .unwrap()
            .write_all(STRAY_LINE)
            .unwrap();

        cut_in_memory(&mut session, &claim, &writer);
        let warning = next_warning(&mut warn_rx).await;
        assert!(warning.starts_with(SAVE_FAILED_PREFIX), "{warning}");

        fs::remove_dir(blocker).unwrap();
        drain(writer).await;

        assert_eq!(
            message_texts(&AppSession::load(id, &dir).unwrap()),
            [msg_text(0), msg_text(1)],
            "the refused cut still reached disk as a whole rewrite"
        );
        assert_eq!(next_warning(&mut warn_rx).await, SAVE_RECOVERED);
    }
}
